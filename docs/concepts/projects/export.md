---
title: Exporting a lockfile
description: Exporting a lockfile to different formats
---

# Exporting a lockfile

uv can export a lockfile to different formats for integration with other tools and workflows. The
`uv export` command supports multiple output formats, each suited to different use cases.

For more details on lockfiles and how they're created, see the [project layout](./layout.md) and
[locking and syncing](./sync.md) documentation.

## Overview of export formats

uv supports three export formats:

- `requirements.txt`: The traditional pip-compatible
  [requirements file format](https://pip.pypa.io/en/stable/reference/requirements-file-format/).
- `pylock.toml`: The standardized Python lockfile format defined in
  [PEP 751](https://peps.python.org/pep-0751/).
- `CycloneDX`: An industry-standard [Software Bill of Materials (SBOM)](https://cyclonedx.org/)
  format.

The format can be specified with the `--format` flag:

```console
$ uv export --format requirements.txt
$ uv export --format pylock.toml
$ uv export --format cyclonedx1.5
```

!!! tip

    By default, `uv export` prints to stdout. Use `--output-file` to write to a file for any format:

    ```console
    $ uv export --format requirements.txt --output-file requirements.txt
    $ uv export --format pylock.toml --output-file pylock.toml
    $ uv export --format cyclonedx1.5 --output-file sbom.json
    ```

## `requirements.txt` format

The `requirements.txt` format is the most widely supported format for Python dependencies. It can be
used with `pip` and other Python package managers.

### Basic usage

```console
$ uv export --format requirements.txt
```

The generated `requirements.txt` file can then be installed via `uv pip install`, or with other
tools like `pip`.

!!! note

    In general, we recommend against using both a `uv.lock` and a `requirements.txt` file. The
    `uv.lock` format is more powerful and includes features that cannot be expressed in
    `requirements.txt`. If you find yourself exporting a `uv.lock` file, consider opening an issue
    to discuss your use case.

## `pylock.toml` format

[PEP 751](https://peps.python.org/pep-0751/) defines a TOML-based lockfile format for Python
dependencies. uv can export your project's dependency lockfile to this format.

### Basic usage

To write a `pylock.toml`, use `-o`. uv infers the format from the filename.

```console
$ uv export -o pylock.toml
```

Relative local paths are written relative to the output file's directory. When writing to stdout,
they are relative to the current working directory. Use `--output-file` when writing a `pylock.toml`
in another directory.

### Selecting extras and groups at install time

By default, uv exports a **multi-use** `pylock.toml`. You can install different combinations of
extras and dependency groups from the same file.

The following project has a `pdf` extra and two dependency groups. Only `dev` is enabled by default.

```toml title="pyproject.toml"
[project]
name = "example"
version = "0.1.0"
requires-python = ">=3.12"
dependencies = ["click"]

[project.optional-dependencies]
pdf = ["pypdf"]

[dependency-groups]
dev = ["pytest"]
docs = ["mkdocs"]
```

Run `uv export -o pylock.toml` once. Each of the following commands installs `click` along with the
dependencies of the selected extras and groups.

| Command                                | Extras | Groups |
| -------------------------------------- | ------ | ------ |
| `uv pip sync pylock.toml`              | None   | `dev`  |
| `uv pip sync pylock.toml --extra pdf`  | `pdf`  | `dev`  |
| `uv pip sync pylock.toml --group docs` | None   | `docs` |

With `uv pip sync`, `--group` replaces the lockfile's default groups. To include both `dev` and
`docs`, pass `--group dev --group docs`.

To replace the project's default groups for a multi-use export, pass `--default-group` once for each
group you want to enable by default.

```console
$ uv export --default-group docs -o pylock.toml
```

Now a plain `uv pip sync pylock.toml` includes `docs` and omits `dev`. All extras and groups remain
selectable at install time. You can't combine `--default-group` with `--single-use` or with options
that imply it, such as `--extra`, `--group`, or `--no-default-groups`.

Installing from `pylock.toml` with uv is in [preview](../preview.md).

### Selecting extras and groups at export time

Use `--single-use` to fix the selection at export time. On its own, it includes the project's
[default groups](./dependencies.md#default-groups) and no extras. Options that include or exclude
extras or groups imply `--single-use`. The resulting file has no selectable extras or groups.

With `uv export`, `--group` adds to the project's default groups. To include `docs` without `dev`,
also pass `--no-default-groups`.

| Command                                                          | Extras | Groups        |
| ---------------------------------------------------------------- | ------ | ------------- |
| `uv export --single-use -o pylock.toml`                          | None   | `dev`         |
| `uv export --extra pdf -o pylock.pdf.toml`                       | `pdf`  | `dev`         |
| `uv export --group docs -o pylock.docs.toml`                     | None   | `dev`, `docs` |
| `uv export --no-default-groups --group docs -o pylock.docs.toml` | None   | `docs`        |

Install the resulting file without selection flags, for example, `uv pip sync pylock.docs.toml`.

### When to use multi-use versus single-use?

Use a single-use lockfile when every installation should use the same extras and dependency groups.
uv also rejects multi-use exports in the following cases because the lockfile cannot enforce the
project's constraints at install time.

- Two selections declared as conflicting could be active in the same environment.
- A selectable group excludes a Python version that the lockfile supports. For example, the lockfile
  allows Python 3.12, but the `docs` group requires Python 3.13 or later.

In either case, choose a compatible set of extras and groups at export time. The single-use
lockfile's top-level `requires-python` includes the Python requirements of all selected groups.

Otherwise, we recommend exporting a multi-use lockfile so users can choose extras and groups at
install time.

## CycloneDX SBOM format

uv can export your project's dependency lockfile as a Software Bill of Materials (SBOM) in CycloneDX
format. SBOMs provide a comprehensive inventory of all software components in your application,
which is useful for security auditing, compliance, and supply chain transparency.

!!! important

    Support for exporting to CycloneDX is in [preview](../preview.md), and may change in any future
    release.

### What is CycloneDX?

[CycloneDX](https://cyclonedx.org/) is an industry-standard format for creating Software Bill of
Materials. CycloneDX is machine readable and widely supported by security scanning tools,
vulnerability databases, and Software Composition Analysis (SCA) platforms.

### Basic usage

To export your project's lockfile as a CycloneDX SBOM:

```console
$ uv export --format cyclonedx1.5
```

This will generate a JSON-encoded CycloneDX v1.5 document containing your project and all of its
dependencies.

### SBOM Structure

The generated SBOM follows the
[CycloneDX specification](https://cyclonedx.org/specification/overview/). uv also includes the
following custom properties on components:

- `uv:package:marker`: Environment markers (e.g., `python_version >= "3.8"`)
- `uv:workspace:path`: Relative path for workspace members

## Next steps

To learn more about lockfiles and exporting, see the [locking and syncing](./sync.md) documentation
and the [command reference](../../reference/cli.md#uv-export).

Or, read on to learn how to
[build and publish your project to a package index](../../guides/package.md).
