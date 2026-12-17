# Package indexes

By default, uv uses the [Python Package Index (PyPI)](https://pypi.org) for dependency resolution
and package installation. However, uv can be configured to use other package indexes, including
private indexes, via the `[[tool.uv.index]]` configuration option (and `--index`, the analogous
command-line option).

## Defining an index

To include an additional index when resolving dependencies, add a `[[tool.uv.index]]` entry to your
`pyproject.toml`:

```toml
[[tool.uv.index]]
# Optional name for the index.
name = "pytorch"
# Required URL for the index.
url = "https://download.pytorch.org/whl/cpu"
```

Indexes are prioritized in the order in which they’re defined, such that the first index listed in
the configuration file is the first index consulted when resolving dependencies, with indexes
provided via the command line taking precedence over those in the configuration file.

By default, uv includes the Python Package Index (PyPI) as the "default" index, i.e., the index used
when a package is not found on any other index. To exclude PyPI from the list of indexes, set
`default = true` on another index entry (or use the `--default-index` command-line option):

```toml
[[tool.uv.index]]
name = "pytorch"
url = "https://download.pytorch.org/whl/cpu"
default = true
```

The default index is always treated as lowest priority, regardless of its position in the list of
indexes.

Index names may only contain alphanumeric characters, dashes, underscores, and periods, and must be
valid ASCII.

To look up [credentials](#authentication), uv uppercases the index name and replaces hyphens and
periods with underscores. For example, `my-index`, `my_index`, and `My.Index` all use
`UV_INDEX_MY_INDEX_USERNAME` and `UV_INDEX_MY_INDEX_PASSWORD`. To avoid sending one index's
credentials to another, uv rejects configurations that use more than one of these spellings, even if
neither variable is set. This includes [proxy indexes](#proxy-indexes).

If you need separate indexes, rename one and update its references and environment variables. To
override an ordinary index on the command line, use its exact name.

`uv lock` and `uv sync` check workspace members together. uv handles separate inputs to
`uv pip compile` and external path or Git dependencies individually. When sources are enabled, uv
checks each project's index declarations against the command's configuration, even if no requirement
uses them. Projects checked separately can still use different spellings and read the same
credentials.

When providing an index on the command line (with `--index` or `--default-index`) or through an
environment variable (`UV_INDEX` or `UV_DEFAULT_INDEX`), use its URL, a configured name, or the
`<name>=<url>` syntax:

```shell
# On the command line.
$ uv lock --index pytorch=https://download.pytorch.org/whl/cpu
# Via an environment variable.
$ UV_INDEX=pytorch=https://download.pytorch.org/whl/cpu uv lock
```

With `--preview-features index-by-name`, configured index names take precedence over matching paths.

## Proxy indexes

!!! note

    Proxy indexes are in [preview](./preview.md) and may change in future releases.
    Pass `--preview-features proxy-index` or set
    `preview-features = ["proxy-index"]` in your uv configuration to silence the preview warning.

Proxy indexes route package resolution and downloads through an alternative registry without
changing the upstream index and package download URLs recorded in lockfiles.

This is useful when a local policy requires some contributors to use a registry that excludes newly
published packages, while others use the upstream index directly. Configuring the relationship
between the proxy and upstream index lets both groups share a lockfile without changing its URLs.

To configure a proxy index, add a `[[tool.uv.proxy-index]]` entry with `proxy-for` set to the
upstream index's name or Simple API URL. The proxy's `url` tells uv where to look up packages, and
its `artifact-base-url` tells uv where to download them. In `uv.toml`, use `[[proxy-index]]`
instead.

A URL target selects an existing index, including PyPI when it is the implicit default. It must be
an absolute HTTP(S) URL without credentials, a query, or a fragment. To proxy PyPI across projects
that use it as the default, add this entry to your user-level [`uv.toml`](./configuration-files.md):

```toml title="uv.toml"
[[proxy-index]]
name = "mirror"
url = "https://proxy.example.com/simple/"
artifact-base-url = "https://proxy.example.com/files/"
proxy-for = "https://pypi.org/simple/"
```

!!! note

    PyPI's `artifact-base-url` defaults to `https://files.pythonhosted.org/packages/`.

You can also configure proxy indexes using environment variables. The following settings are
equivalent to the `uv.toml` entry above.

```bash
export UV_PROXY_INDEX=mirror=https://proxy.example.com/simple/
export UV_PROXY_INDEX_MIRROR_PROXY_FOR=https://pypi.org/simple/
export UV_PROXY_INDEX_MIRROR_ARTIFACT_BASE_URL=https://proxy.example.com/files/
```

`UV_PROXY_INDEX` accepts one or more `name=URL` entries separated by whitespace. Each proxy requires
both companion variables. As with [index credentials](#authentication), uppercase the proxy name and
replace hyphens and periods with underscores in the variable names. Set
`UV_PROXY_INDEX_{name}_PROXY_FOR` to the upstream's Simple API URL or its exact name.

For each upstream, uv uses the first matching proxy declaration in full. uv reads proxies in
declaration order within each source, starting with `UV_PROXY_INDEX`, followed by project, user, and
system configuration.

Proxy names must be unique across the environment and configuration files, both as written and
[when converted to environment variables](#defining-an-index). This applies even when one proxy
overrides another.

uv checks indexes it discovers later in workspace members or dependencies against the selected
proxies. These indexes can still read credentials for an overridden proxy if their names share its
prefix. With `--no-index`, uv skips proxy selection and checks all configured proxy names.

For a proxy named `mirror`, use `UV_INDEX_MIRROR_USERNAME` and `UV_INDEX_MIRROR_PASSWORD` for
authentication.

When downloading a file recorded in `uv.lock`, uv rewrites its URL to use the proxy without looking
it up in the proxy's package listing. Hiding the file from the listing does not block the download:
the proxy must reject the download itself. uv can still reuse a cached copy.

When installing from `pylock.toml`, uv can use the proxy only if `packages.index` identifies the
upstream index for that package. Without this field, uv downloads directly from the recorded
artifact URL. `uv pip compile --format pylock.toml` records the upstream URL in `packages.index`
when it selects a file from a proxied index.

To proxy a different index, configure its `artifact-base-url`. Give the upstream a `name` if you
want to select it by name:

```toml title="uv.toml"
[[index]]
name = "private"
url = "https://packages.example.com/simple/"
artifact-base-url = "https://downloads.example.com/packages/"

[[proxy-index]]
name = "private-mirror"
url = "https://proxy.example.com/simple/"
artifact-base-url = "https://proxy.example.com/files/"
proxy-for = "private"
```

For a named upstream, use `UV_INDEX_{name}_ARTIFACT_BASE_URL` to set or override its
`artifact-base-url`. For example, the following environment variables give `uv lock` the same
configuration as the `uv.toml` above.

```bash
export UV_INDEX=private=https://packages.example.com/simple/
export UV_INDEX_PRIVATE_ARTIFACT_BASE_URL=https://downloads.example.com/packages/
export UV_PROXY_INDEX=private-mirror=https://proxy.example.com/simple/
export UV_PROXY_INDEX_PRIVATE_MIRROR_PROXY_FOR=private
export UV_PROXY_INDEX_PRIVATE_MIRROR_ARTIFACT_BASE_URL=https://proxy.example.com/files/
```

Package files must have the same path after each index's `artifact-base-url`. For example,
`https://downloads.example.com/packages/example/package.whl` maps to
`https://proxy.example.com/files/example/package.whl`. Proxies that change package file paths are
not supported. uv does not check the upstream path when locking, so a proxy that changes it can
produce a lockfile that works only through the proxy. To check, try a frozen install without the
proxy in a fresh environment with an empty cache.

uv requires a supported hash for each proxied artifact it writes to `uv.lock` or `pylock.toml`,
including when exporting an existing `uv.lock`. `uv sync --frozen` can install a proxied artifact if
the existing `uv.lock` has no hash for it, but verifies the hash when one is present.

With the `wheel-variants` preview enabled, uv fetches `*-variants.json` metadata from the URL
advertised by the proxy. The `artifact-base-url` mapping does not apply to this metadata.

If artifact downloads require authentication on a different host, configure the credentials on
`artifact-base-url`.

### Sharing a mirror with older versions of uv

If you already set `UV_DEFAULT_INDEX` to your PyPI mirror, you can leave it set and declare the
mirror as a proxy.

```bash
export UV_DEFAULT_INDEX=https://proxy.example.com/simple/
export UV_PROXY_INDEX="mirror=$UV_DEFAULT_INDEX"
export UV_PROXY_INDEX_MIRROR_PROXY_FOR=https://pypi.org/simple/
export UV_PROXY_INDEX_MIRROR_ARTIFACT_BASE_URL=https://proxy.example.com/files/
export UV_DEFAULT_INDEX_IS_PROXY=1
```

Run `uv lock` to replace mirror URLs in `uv.lock` with PyPI and `files.pythonhosted.org` URLs.
If the lockfile already uses those URLs, they stay the same. uv looks up packages and downloads
files through the mirror.

The upstream keeps the priority of the default it replaces, whether you set that default on the
command line, in the environment, or in a file. Here, PyPI still takes precedence over the project's
default.

This works when the default is just the proxy URL and `proxy-for` selects a default index. If
several proxies serve that index, only the first can stand in for it. If you also pass
`--index https://pypi.org/simple/`, the URL matches that extra index first and uv rejects the
configuration. You can declare the proxy in a config file, but keep it in the environment if an
older uv reads the same file and would reject `[[proxy-index]]`.

Before sharing the updated lockfile, check whether older clients can reach
`files.pythonhosted.org`. Versions that ignore `UV_PROXY_INDEX` still resolve against the mirror,
but `uv sync --frozen` downloads from the URLs in the lockfile. If your network blocks direct
downloads, upgrade those clients before migrating the lockfile. On older versions, `uv lock --check`
can also fail and `uv lock` can write the mirror URLs back.

`uv add --default-index <mirror-url>` leaves the mirror out of `pyproject.toml`. Pass the option
again on subsequent commands or keep `UV_DEFAULT_INDEX` set.

## Pinning a package to an index

A package can be pinned to a specific index by specifying the index in its `tool.uv.sources` entry.
To pin a package to a proxied index, use the upstream index's name. For example, to ensure that
`torch` is _always_ installed from the `pytorch` index, add the following to your `pyproject.toml`:

```toml
[tool.uv.sources]
torch = { index = "pytorch" }

[[tool.uv.index]]
name = "pytorch"
url = "https://download.pytorch.org/whl/cpu"
```

Similarly, to pull from a different index based on the platform, you can provide a list of sources
disambiguated by environment markers:

```toml title="pyproject.toml"
[project]
dependencies = ["torch"]

[tool.uv.sources]
torch = [
  { index = "pytorch-cpu", marker = "sys_platform == 'darwin'"},
  { index = "pytorch-cu130", marker = "sys_platform != 'darwin'"},
]

[[tool.uv.index]]
name = "pytorch-cpu"
url = "https://download.pytorch.org/whl/cpu"

[[tool.uv.index]]
name = "pytorch-cu130"
url = "https://download.pytorch.org/whl/cu130"
```

An index can be marked as `explicit = true` to prevent packages from being installed from that index
unless explicitly pinned to it. For example, to ensure that `torch` is installed from the `pytorch`
index, but all other packages are installed from PyPI, add the following to your `pyproject.toml`:

```toml
[tool.uv.sources]
torch = { index = "pytorch" }

[[tool.uv.index]]
name = "pytorch"
url = "https://download.pytorch.org/whl/cpu"
explicit = true
```

Named indexes referenced via `tool.uv.sources` must be defined within the project's `pyproject.toml`
file; indexes provided via the command-line, environment variables, or user-level configuration will
not be recognized.

!!! note

    In a workspace, a member can reference an index defined in its own `pyproject.toml` or in the
    workspace root's `pyproject.toml`. If both define an index with the same name, the member's
    definition takes precedence.

    However, per-index settings such as `cache-control`, `ignore-error-codes`, and
    `ignore-file-sizes` are read from the workspace configuration. To apply these settings, define
    the index at the workspace root, even if only one member uses it.

If an index is marked as both `default = true` and `explicit = true`, it will be treated as an
explicit index (i.e., only usable via `tool.uv.sources`) while also removing PyPI as the default
index.

## Searching across multiple indexes

By default, uv will stop at the first index on which a given package is available, and limit
resolutions to those present on that first index (`first-index`).

For example, if an internal index is specified via `[[tool.uv.index]]`, uv's behavior is such that
if a package exists on that internal index, it will _always_ be installed from that internal index,
and never from PyPI. The intent is to prevent "dependency confusion" attacks, in which an attacker
publishes a malicious package on PyPI with the same name as an internal package, thus causing the
malicious package to be installed instead of the internal package. See, for example,
[the `torchtriton` attack](https://pytorch.org/blog/compromised-nightly-dependency/) from
December 2022.

To opt in to alternate index behaviors, use the `--index-strategy` command-line option, or the
`UV_INDEX_STRATEGY` environment variable, which supports the following values:

- `first-index` (default): Search for each package across all indexes, limiting the candidate
  versions to those present in the first index that contains the package.
- `unsafe-first-match`: Search for each package across all indexes, but prefer the first index with
  a compatible version, even if newer versions are available on other indexes.
- `unsafe-best-match`: Search for each package across all indexes, and select the best version from
  the combined set of candidate versions.

While `unsafe-best-match` is the closest to pip's behavior, it exposes users to the risk of
"dependency confusion" attacks.

## Authentication

Most private package indexes require authentication to access packages, typically via a username and
password (or access token).

!!! tip

    See the dedicated guides for authenticating with specific private index providers:
    [Azure Artifacts](../guides/integration/azure.md),
    [Google Artifact Registry](../guides/integration/google.md),
    [AWS CodeArtifact](../guides/integration/aws.md), and
    [JFrog Artifactory](../guides/integration/jfrog.md).

### Providing credentials directly

Credentials can be provided directly via environment variables or by embedding them in the URL.

For example, given an index named `internal-proxy` that requires a username (`public`) and password
(`koala`), define the index (without credentials) in your `pyproject.toml`:

```toml
[[tool.uv.index]]
name = "internal-proxy"
url = "https://example.com/simple"
```

From there, you can set the `UV_INDEX_INTERNAL_PROXY_USERNAME` and
`UV_INDEX_INTERNAL_PROXY_PASSWORD` environment variables, where `INTERNAL_PROXY` is the uppercase
version of the index name, with non-alphanumeric characters replaced by underscores:

```sh
export UV_INDEX_INTERNAL_PROXY_USERNAME=public
export UV_INDEX_INTERNAL_PROXY_PASSWORD=koala
```

By providing credentials via environment variables, you can avoid storing sensitive information in
the plaintext `pyproject.toml` file.

Alternatively, credentials can be embedded directly in the index definition:

```toml
[[tool.uv.index]]
name = "internal"
url = "https://public:koala@pypi-proxy.corp.dev/simple"
```

For security purposes, credentials are _never_ stored in the `uv.lock` file; as such, uv _must_ have
access to the authenticated URL at installation time.

### Using credential providers

In addition to providing credentials directly, uv supports discovery of credentials from netrc and
keyring. See the [HTTP authentication](./authentication/http.md) documentation for details on
setting up specific credential providers.

By default, uv will attempt an unauthenticated request before querying providers. If the request
fails, uv will search for credentials. If credentials are found, an authenticated request will be
attempted.

!!! note

    If a username is set, uv will search for credentials before making an unauthenticated request.

Some indexes (e.g., GitLab) will forward unauthenticated requests to a public index, like PyPI —
which means that uv will not search for credentials. This behavior can be changed per-index, using
the `authenticate` setting. For example, to always search for credentials:

```toml hl_lines="4"
[[tool.uv.index]]
name = "example"
url = "https://example.com/simple"
authenticate = "always"
```

When `authenticate` is set to `always`, uv will eagerly search for credentials and error if
credentials cannot be found.

### Ignoring error codes

When using the [first-index strategy](#searching-across-multiple-indexes), uv will stop searching
across indexes if an HTTP 401 Unauthorized or HTTP 403 Forbidden status code is encountered. The one
exception is that uv will ignore 403s when searching the `pytorch` index (since this index returns a
403 when a package is not present).

By default, uv will also stop resolution if an HTTP error is encountered when fetching distribution
metadata or an archive from an index. Ignoring that error marks the affected package version as
unavailable, allowing the resolver to try another version.

To configure which error codes are ignored for an index, use the `ignore-error-codes` setting. For
example, to ignore 403s (but not 401s) for a private index:

```toml
[[tool.uv.index]]
name = "private-index"
url = "https://private-index.com/simple"
authenticate = "always"
ignore-error-codes = [403]
```

uv will always continue searching across indexes when it encounters a `404 Not Found`. This cannot
be overridden.

### Disabling authentication

To prevent leaking credentials, authentication can be disabled for an index:

```toml hl_lines="4"
[[tool.uv.index]]
name = "example"
url = "https://example.com/simple"
authenticate = "never"
```

When `authenticate` is set to `never`, uv will never search for credentials for the given index and
will error if credentials are provided directly.

### Customizing cache control headers

By default, uv will respect the cache control headers provided by the index. For example, PyPI
serves package metadata with a `max-age=600` header, thereby allowing uv to cache package metadata
for 10 minutes; and wheels and source distributions with a `max-age=365000000, immutable` header,
thereby allowing uv to cache artifacts indefinitely.

To override the cache control headers for an index, use the `cache-control` setting:

```toml
[[tool.uv.index]]
name = "example"
url = "https://example.com/simple"
cache-control = { api = "max-age=600", files = "max-age=365000000, immutable" }
```

The `cache-control` setting accepts an object with two optional keys:

- `api`: Controls caching for Simple API requests (package metadata).
- `files`: Controls caching for artifact downloads (wheels and source distributions).

The values for these keys are strings that follow the
[HTTP Cache-Control](https://developer.mozilla.org/en-US/docs/Web/HTTP/Headers/Cache-Control)
syntax. For example, to force uv to always revalidate package metadata, set `api = "no-cache"`:

```toml
[[tool.uv.index]]
name = "example"
url = "https://example.com/simple"
cache-control = { api = "no-cache" }
```

This setting is most commonly used to override the default cache control headers for private indexes
that otherwise disable caching, often unintentionally. We typically recommend following PyPI's
approach to caching headers, i.e., setting `api = "max-age=600"` and
`files = "max-age=365000000, immutable"`.

### Ignoring incorrect file sizes

When generating a `pylock.toml` file, uv includes file sizes reported by the index. If an index
reports incorrect sizes, set `ignore-file-sizes = true` to omit them from the generated file.

```toml
[[tool.uv.index]]
name = "internal"
url = "https://internal.example.com/simple"
ignore-file-sizes = true
```

The setting does not affect how uv checks sizes when installing from `pylock.toml`.

### Requiring a hash algorithm

When an index advertises multiple hashes for a distribution, uv selects a single hash to record in
the lockfile. To require a specific algorithm for distributions resolved from an index, use the
`hash-algorithm` setting:

```toml
[tool.uv]
preview-features = ["index-hash-algorithm"]

[[tool.uv.index]]
name = "private-index"
url = "https://private-index.com/simple"
hash-algorithm = "sha256"
```

If a locked distribution does not advertise the required algorithm, uv will fail instead of falling
back to another hash algorithm.

### Configuring `exclude-newer` for an index

If you're using [`exclude-newer`](./resolution.md#reproducible-resolutions), you can configure a
different cutoff for a specific index:

```toml
[[tool.uv.index]]
name = "internal"
url = "https://internal.example.com/simple"
exclude-newer = "7 days"
```

Index-specific values only affect packages served from that index. You can override the cutoff for
individual packages on that index with `exclude-newer-package`:

```toml
[[tool.uv.index]]
name = "internal"
url = "https://internal.example.com/simple"
exclude-newer = "7 days"
exclude-newer-package = { example = false }
```

Package-specific overrides in `[tool.uv.exclude-newer-package]` or on the command line take
precedence over index-specific package overrides.

If an index does not provide `upload-time` metadata, you can disable the cutoff for that index
entirely:

```toml
[[tool.uv.index]]
name = "internal"
url = "https://internal.example.com/simple"
exclude-newer = false
```

## "Flat" indexes

By default, `[[tool.uv.index]]` entries are assumed to be PyPI-style registries that implement the
[PEP 503](https://peps.python.org/pep-0503/) Simple Repository API. However, uv also supports "flat"
indexes, which are local directories or HTML pages that contain flat lists of wheels and source
distributions. In pip, such indexes are specified using the `--find-links` option.

To define a flat index in your `pyproject.toml`, use the `format = "flat"` option:

```toml
[[tool.uv.index]]
name = "example"
url = "/path/to/directory"
format = "flat"
```

Flat indexes support the same feature set as Simple Repository API indexes (e.g.,
`explicit = true`); you can also pin a package to a flat index using `tool.uv.sources`.

## `--index-url` and `--extra-index-url`

In addition to the `[[tool.uv.index]]` configuration option, uv supports pip-style `--index-url` and
`--extra-index-url` command-line options for compatibility, where `--index-url` defines the default
index and `--extra-index-url` defines additional indexes.

These options can be used in conjunction with the `[[tool.uv.index]]` configuration option, and
follow the same prioritization rules:

- The default index is always treated as lowest priority, whether defined via the legacy
  `--index-url` argument, the recommended `--default-index` argument, or a `[[tool.uv.index]]` entry
  with `default = true`.
- Indexes are consulted in the order in which they’re defined, either via the legacy
  `--extra-index-url` argument, the recommended `--index` argument, or `[[tool.uv.index]]` entries.

In effect, `--index-url` and `--extra-index-url` can be thought of as unnamed `[[tool.uv.index]]`
entries, with `default = true` enabled for the former. In that context, `--index-url` maps to
`--default-index`, and `--extra-index-url` maps to `--index`.
