# Changelog

## 0.14.0

Released on 2026-12-17.

As uv matures, we're increasingly focused on making its behavior consistent and predictable. Since we released [uv 0.13.0](https://github.com/astral-sh/uv/releases/tag/0.13.0) in October, we've accumulated a number of changes that improve correctness, security, and reproducibility. With this release, we've also realized our long-standing goal of making uv's cache content-addressed, which provides significant space savings at scale.

As in previous releases, we've marked many of these changes as breaking out of an abundance of caution. **We expect most users to be able to upgrade without making changes.**

### Breaking changes

- **Use content-addressed caching by default** ([astral-sh/uv#23819](https://github.com/astral-sh/uv/pull/23819), [astral-sh/uv#23948](https://github.com/astral-sh/uv/pull/23948))

  Previously, uv cached separate copies of the same wheel when installed from different indexes. Now, uv stores a single copy based on the wheel's contents. On filesystems that support hardlinks, uv can also share identical files across wheels, which can significantly reduce disk usage.

  You don't need to clear your cache when upgrading. uv reuses existing entries as-is and only deduplicates newly cached wheels. You can still [share the cache](https://docs.astral.sh/uv/concepts/cache/#cache-versioning) with older versions of uv.

  To ensure that a wheel's contents can be identified unambiguously, uv now rejects wheels containing multiple entries for the same output path, even if their contents are identical. On case-insensitive filesystems, this includes files whose names differ only in case.

  You cannot opt out of this check while ZIP validation is enabled. If you publish an affected wheel, remove or rename the conflicting entries and rebuild it. If a dependency is affected, please report it to the package maintainer and [open an issue](https://github.com/astral-sh/uv/issues/new?template=1_bug_report.yaml) with the package name and version. To opt out temporarily, set `UV_INSECURE_NO_ZIP_VALIDATION=1`.

  This stabilizes the `content-addressed-cache` preview feature.

- **Use system certificates by default on macOS and Windows** ([astral-sh/uv#23655](https://github.com/astral-sh/uv/pull/23655))

  Previously, uv used its bundled copy of Mozilla's root certificates by default on all platforms. On macOS and Windows, uv now uses the [system certificate store](https://docs.astral.sh/uv/concepts/authentication/certificates/#certificate-authority-stores) and benefits from the operating system's checks for revoked certificates.

  This improves uv's default security posture, e.g., when we removed an eMudhra root certificate in [uv 0.13.4](https://github.com/astral-sh/uv/releases/tag/0.13.4), you had to upgrade uv to pick up the change. Now, if a certificate authority is compromised, uv can stop trusting it as soon as your system does, without waiting for a new uv release.

  We also expect this to improve uv's default behavior on corporate networks, especially on Windows. Some organizations require all HTTPS traffic to pass through a proxy that issues its own certificates. If your organization has installed the proxy's root certificate in the system store, you should now be able to download Python and install packages from PyPI without passing `--system-certs`.

  HTTPS requests may now fail if your system doesn't trust a root certificate in uv's bundle. To restore the previous behavior, pass `--tls-ca-store bundled` or set `UV_TLS_CA_STORE=bundled`. For scripts that also run on older versions of uv, set `UV_SYSTEM_CERTS=false`.

  On Linux, uv still uses the bundled roots by default because minimal container images often lack system certificates. However, we are considering changing to the system CA store in the future. You can try that change today with `--preview-features system-certs-default`.

- **Enforce download size limits for package indexes** ([astral-sh/uv#23972](https://github.com/astral-sh/uv/pull/23972), [astral-sh/uv#23971](https://github.com/astral-sh/uv/pull/23971))

  Previously, uv treated file sizes reported by package indexes as advisory. Now, uv uses the size advertised by the index or recorded in `uv.lock` as an upper limit for wheel and source distribution downloads. If an index underreports file sizes, dependency resolution or installation can fail.

  If you maintain an affected index, correct the advertised file sizes.

  If you use an affected index, you can opt out of the size limit by setting [`ignore-file-sizes = true`](https://docs.astral.sh/uv/concepts/indexes/#ignoring-incorrect-file-sizes) in its `[[tool.uv.index]]` entry in `pyproject.toml` or its `[[index]]` entry in `uv.toml`. Without this limit, an index can stall uv by sending data indefinitely. uv still verifies hashes, but it can only do so once the download finishes.

  With this setting enabled, uv omits sizes from that index when generating `pylock.toml`. Sizes already recorded in a `pylock.toml` file must still match exactly when installing from it.

- **Honor build policy environment variables in `uv pip`** ([astral-sh/uv#23794](https://github.com/astral-sh/uv/pull/23794))

  Previously, `uv pip install`, `uv pip sync`, and `uv pip compile` ignored `UV_NO_BUILD` and `UV_NO_BINARY` and their per-package counterparts, `UV_NO_BUILD_PACKAGE` and `UV_NO_BINARY_PACKAGE`. Now, these commands honor the same environment variables as `uv sync` and `uv run`.

  This lets you enforce a build policy in CI even when another tool invokes `uv pip`. For example, jobs with `UV_NO_BUILD=1` will now fail if uv needs to build a source distribution, and jobs with `UV_NO_BINARY=1` will now fail when a dependency is only available as a wheel. Note that uv can still build local editable requirements with `UV_NO_BUILD=1`.

  You can opt out of the restrictions with `--only-binary :none:` to allow source builds or `--no-binary :none:` to allow prebuilt wheels.

  To enforce the same policy in scripts that also run on older versions of uv, use `--only-binary :all:` to disable source builds or `--no-binary :all:` to disable prebuilt wheels. Pass package names in place of `:all:` to restrict specific packages.

- **Combine per-package build restrictions** ([astral-sh/uv#23794](https://github.com/astral-sh/uv/pull/23794), [astral-sh/uv#24025](https://github.com/astral-sh/uv/pull/24025))

  Previously, `--no-build-package` and `--no-binary-package` replaced the package lists from `UV_NO_BUILD_PACKAGE` and `UV_NO_BINARY_PACKAGE`, respectively.

  Now, uv combines package names from the command line, environment, and configuration files. For example, with `UV_NO_BINARY_PACKAGE=numpy`, passing `--no-binary-package scipy` to `uv sync` or `--no-binary scipy` to `uv pip install` requires source distributions for both `numpy` and `scipy`.

  You can opt out of extending a list by passing `:none:` before the package names, e.g., `--no-binary-package :none:,scipy` would only require a source distribution for `scipy` regardless of other entries in the list. This clears the list from the environment, configuration files, and earlier uses of the same flag.

- **Require `--refresh` to downgrade a lockfile revision** ([astral-sh/uv#23607](https://github.com/astral-sh/uv/pull/23607))

  The `version` and `revision` fields at the top of `uv.lock` describe the [lockfile format](https://docs.astral.sh/uv/concepts/resolution/#lockfile-versioning). uv increments the `revision` for backwards-compatible changes to the format. For example, when uv began recording upload times for wheels and source distributions, the `revision` increased from `1` to `2` while the `version` remained at `1`.

  Older versions of uv can read newer revisions of a lockfile format they support by ignoring fields they do not recognize. Previously, an older version of uv could silently discard those fields when rewriting the lockfile. Now, uv refuses to update a project or script lockfile if doing so would lower its revision.

  If you encounter this error, we recommend upgrading uv to a version that supports the newer revision and using a consistent version of uv across your team and CI.

  You can opt out of this behavior by passing `--refresh`, e.g., `uv lock --refresh`. However, the next time a newer version of uv writes the lockfile, it will raise the revision again.

- **Require script lockfiles with `UV_LOCKED` and `UV_FROZEN`** ([astral-sh/uv#23795](https://github.com/astral-sh/uv/pull/23795), [astral-sh/uv#23797](https://github.com/astral-sh/uv/pull/23797))

  Scripts with inline metadata use their own lockfiles, even when run inside a project.

  Previously, if you set `UV_LOCKED=1` or `UV_FROZEN=1` and ran a script with inline metadata but no lockfile, `uv run` warned and ran the script anyway. Now, uv fails before running the script, matching the behavior of providing `--locked` and `--frozen` directly.

  To [lock a script](https://docs.astral.sh/uv/guides/scripts/#locking-dependencies), run `uv lock --script example.py`. If you run the script in CI, commit `example.py.lock` alongside `example.py`.

  You can opt out of this behavior by passing `--no-locked` to override `UV_LOCKED` or `--no-frozen` to override `UV_FROZEN`.

- **Reject invalid `exclude-newer` values in `pyproject.toml`** ([astral-sh/uv#23469](https://github.com/astral-sh/uv/pull/23469))

  Previously, an invalid `exclude-newer` or `exclude-newer-package` value in `pyproject.toml` caused uv to warn and ignore the file's uv settings. As a result, uv could resolve dependencies without the intended cutoff. Now, uv exits with an error.

  You cannot opt out of this behavior. Correct the invalid value, e.g., replace `exclude-newer = "7 dayz"` with [`exclude-newer = "7 days"`](https://docs.astral.sh/uv/concepts/resolution/#dependency-cooldowns).

- **Honor conditional index pins when locking workspaces** ([astral-sh/uv#23937](https://github.com/astral-sh/uv/pull/23937))

  Previously, when a workspace requested the same package with and without a [conditional index pin](https://docs.astral.sh/uv/concepts/projects/dependencies/#multiple-sources), uv could lock it from the wrong index for some environments. Now, uv honors the pin only in environments where its condition is met.

  For example, if a project depends on `torch` and a dependency group pins `torch` to a CPU index on Linux, uv can lock the CPU build on Linux and use the default index elsewhere.

  You cannot opt out of this behavior.

- **Remove the deprecated `native-tls` options** ([astral-sh/uv#23800](https://github.com/astral-sh/uv/pull/23800), [astral-sh/uv#23655](https://github.com/astral-sh/uv/pull/23655))

  Previously, uv accepted `native-tls` as an alias for `system-certs`. The `native-tls` options have been deprecated since [uv 0.11.0](https://github.com/astral-sh/uv/releases/tag/0.11.0). Now, uv rejects `--native-tls` and `--no-native-tls`, ignores `UV_NATIVE_TLS`, and no longer recognizes the `native-tls` setting.

  Replace `--native-tls` with `--tls-ca-store system` and `--no-native-tls` with `--tls-ca-store bundled`. Use the same values for the `UV_TLS_CA_STORE` environment variable and the `tls-ca-store` setting in configuration files.

  While we recommend using `tls-ca-store`, you may want to use `--system-certs` and `--no-system-certs`, `UV_SYSTEM_CERTS`, or the `system-certs` setting for compatibility with versions before [uv 0.13.17](https://github.com/astral-sh/uv/releases/tag/0.13.17).

- **Require a valid cache tag before cleaning or pruning** ([astral-sh/uv#23609](https://github.com/astral-sh/uv/pull/23609), [astral-sh/uv#23944](https://github.com/astral-sh/uv/pull/23944))

  Previously, if you accidentally set [`UV_CACHE_DIR`](https://docs.astral.sh/uv/concepts/cache/#cache-directory) to a directory containing unrelated files, `uv cache clean` or `uv cache prune` could delete files in that directory. Now, both commands check for a valid `CACHEDIR.TAG` file before removing files from a nonempty directory.

  You can opt out of this behavior by passing `--force`, e.g., `uv cache clean --force`. First, check the target directory with `uv cache dir` and ensure the cache is not in use.

- **Reject invalid console and GUI script names in wheels** ([astral-sh/uv#23558](https://github.com/astral-sh/uv/pull/23558))

  Previously, uv could install wheels with console or GUI script names that PyPI rejects, such as `foo+bar`. Now, uv checks script names when installing wheels and `uv_build` checks them when building wheels. Script names can contain only letters, numbers, `.`, `-`, and `_`. Names consisting entirely of periods are invalid.

  You cannot opt out of these checks. Rename the affected scripts, e.g., from `foo+bar` to `foo-bar`, and rebuild the wheel. If the wheel comes from a dependency, please report it to the package maintainer and [open an issue](https://github.com/astral-sh/uv/issues/new?template=1_bug_report.yaml) with the package name and version.

- **Resolve `uv_build` separately for projects that require an older backend** ([astral-sh/uv#24006](https://github.com/astral-sh/uv/pull/24006))

  Previously, uv could use its [bundled build backend](https://docs.astral.sh/uv/concepts/build-backend/#bundled-build-backend) for projects that required an older, compatible version of `uv_build`. With the new script name checks, uv may need to download an older backend for projects that require `uv_build<0.14`, which can cause offline builds to fail.

  To use the bundled backend, update your `[build-system]` table to allow `uv_build` 0.14, e.g., `uv_build>=0.14.0,<0.15`.

- **Write `REQUESTED` only for direct requirements** ([astral-sh/uv#23876](https://github.com/astral-sh/uv/pull/23876), [astral-sh/uv#23877](https://github.com/astral-sh/uv/pull/23877), [astral-sh/uv#23878](https://github.com/astral-sh/uv/pull/23878), [astral-sh/uv#23879](https://github.com/astral-sh/uv/pull/23879), [astral-sh/uv#23880](https://github.com/astral-sh/uv/pull/23880))

  Previously, uv wrote a `REQUESTED` file to the `.dist-info` directory of every package it installed. Now, uv only writes this file for direct requirements. For example, in a fresh environment, `uv pip install requests` marks `requests` but leaves its dependency `urllib3` unmarked.

  When installing from a `requirements.txt` file, uv treats each applicable requirement as a direct requirement.

  If an installed package becomes a direct requirement, uv adds the `REQUESTED` file without reinstalling the package. During an exact install, uv also removes the file from packages that are now only transitive dependencies.

  You cannot opt back into marking every package. You can disable writing `REQUESTED` files entirely (and other installer metadata) by setting [`UV_NO_INSTALLER_METADATA=1`](https://docs.astral.sh/uv/reference/environment/#uv_no_installer_metadata).

- **Remove the deprecated global `--isolated` flag** ([astral-sh/uv#23805](https://github.com/astral-sh/uv/pull/23805))

  Previously, `uv --isolated pip install requests` skipped configuration discovery. Now, uv rejects the global `--isolated` flag, which has been deprecated since [uv 0.2.32](https://github.com/astral-sh/uv/releases/tag/0.2.32).

  You can still use `uv run --isolated` or set `UV_ISOLATED=1` to run a command in a fresh virtual environment without creating or updating the project lockfile.

  To [skip configuration discovery](https://docs.astral.sh/uv/concepts/configuration-files/), use `--no-config`, e.g., `uv --no-config pip install requests`.

- **Remove the legacy tar backend** ([astral-sh/uv#23375](https://github.com/astral-sh/uv/pull/23375))

  Previously, you could set `UV_LEGACY_TAR_BACKEND=1` to use [`astral-tokio-tar`](https://github.com/astral-sh/tokio-tar) instead of [`tar-codec`](https://github.com/astral-sh/astral-codec/tree/main/crates/tar-codec), the default since [uv 0.13.0](https://github.com/astral-sh/uv/releases/tag/0.13.0). Now, uv ignores `UV_LEGACY_TAR_BACKEND` and always uses `tar-codec`, which applies stricter validation when reading archives.

  You can no longer opt out of using `tar-codec`. If uv rejects a source distribution that worked with the legacy backend, please [open an issue](https://github.com/astral-sh/uv/issues/new?template=1_bug_report.yaml) with the package name and version.

- **Resolve relative publish check paths against `--directory`** ([astral-sh/uv#23943](https://github.com/astral-sh/uv/pull/23943))

  Previously, `uv publish` resolved relative local index paths from `--check-url` and `UV_PUBLISH_CHECK_URL` against the original working directory. Now, uv resolves them against the directory selected by `--directory`. This is consistent with the way relative paths are resolved throughout uv.

  For example, `uv publish --directory work --check-url ./simple` previously checked `./simple` and now checks `work/simple`.

  To keep checking the same index across uv versions, pass its absolute path via `--check-url` or `UV_PUBLISH_CHECK_URL`.

- **Reject invalid dependency and Python version specifiers** ([astral-sh/uv#23678](https://github.com/astral-sh/uv/pull/23678))

  Previously, uv repaired some invalid specifiers in package metadata. For example, uv interpreted `torch (>=1.9.*)` in `Requires-Dist` as `torch>=1.9` and `>=3.9.*` in `Requires-Python` as `>=3.9`.

  Like [pip 24.1](https://pip.pypa.io/en/stable/news/#v24-1b1), uv now skips distributions with invalid `Requires-Dist` specifiers during resolution. uv also skips distributions with invalid `Requires-Python` specifiers. As a result, a pinned version that uv previously installed may now be unavailable.

  You cannot opt out of this behavior. If your pin is affected, update it to a version with valid metadata or relax the pin so uv can select another version.

- **Limit nesting in environment markers** ([astral-sh/uv#23654](https://github.com/astral-sh/uv/pull/23654))

  Previously, deeply nested parentheses in a PEP 508 environment marker could cause uv to overflow the stack and crash. Now, uv rejects markers with more than 32 levels of nested parentheses. This limit does not apply to the number of conditions joined by `and` or `or`.

  You cannot opt out of this behavior. Remove redundant parentheses from the marker. If the marker comes from a dependency, please report it to the package maintainer and [open an issue](https://github.com/astral-sh/uv/issues/new?template=1_bug_report.yaml) with the package name and version.

- **Limit nesting in dependency group includes** ([astral-sh/uv#23679](https://github.com/astral-sh/uv/pull/23679))

  Previously, a long chain of [`include-group`](https://docs.astral.sh/uv/concepts/projects/dependencies/#nesting-groups) entries in `[dependency-groups]` could cause uv to overflow the stack. Now, uv limits nesting to 32 levels. A group can still include more than 32 other groups directly.

  You cannot opt out of this behavior. To shorten the chain, replace an `include-group` entry with the requirements and includes from the referenced group.

- **Remove the deprecated `--virtual` flag from `uv init`** ([astral-sh/uv#23804](https://github.com/astral-sh/uv/pull/23804))

  Previously, `uv init --virtual example` created a project without a build system. Now, `uv init` rejects the `--virtual` flag, which has been deprecated since [uv 0.4.0](https://github.com/astral-sh/uv/releases/tag/0.4.0).

  Use [`uv init --no-package`](https://docs.astral.sh/uv/concepts/projects/init/#creating-a-project-without-a-build-system) instead.

- **Remove the deprecated `--system` and `--no-system` flags from `uv venv`** ([astral-sh/uv#23815](https://github.com/astral-sh/uv/pull/23815))

  Previously, `uv venv` accepted `--system` and `--no-system` but warned that they had no effect. Now, `uv venv` rejects both flags, which have been deprecated since [uv 0.2.35](https://github.com/astral-sh/uv/releases/tag/0.2.35).

  Remove these flags from `uv venv` invocations.

- **Remove the deprecated `--python-fetch` option** ([astral-sh/uv#23806](https://github.com/astral-sh/uv/pull/23806))

  Previously, uv accepted `--python-fetch` but ignored its value. Now, uv rejects `--python-fetch`, which has been deprecated since [uv 0.2.35](https://github.com/astral-sh/uv/releases/tag/0.2.35).

  Remove `--python-fetch` and its value. To [disable automatic Python downloads](https://docs.astral.sh/uv/concepts/python-versions/#disabling-automatic-python-downloads), set `UV_PYTHON_DOWNLOADS=manual`. To disable all Python downloads, pass `--no-python-downloads` or set `UV_PYTHON_DOWNLOADS=never`.

### Deprecations

- **Deprecate dates and datetimes without a UTC offset in `exclude-newer` configuration** ([astral-sh/uv#23892](https://github.com/astral-sh/uv/pull/23892))

  Previously, uv interpreted dates and datetimes without a UTC offset in [`exclude-newer`](https://docs.astral.sh/uv/concepts/resolution/#reproducible-resolutions) and `exclude-newer-package` using the system time zone. Now, uv warns about these values in configuration files because the same configuration can produce different cutoffs across time zones. Pass `--preview-features local-date-exclude-newer` to turn the warning into an error.

  Dates passed on the command line or through `UV_EXCLUDE_NEWER` are unaffected and can continue to use localized times.

  To keep the same cutoff, use the timestamp suggested in the warning. A future version of uv will error on these ambiguous values.

- **Deprecate `UV_SYSTEM_PYTHON` in favor of `UV_PIP_SYSTEM_PYTHON`** ([astral-sh/uv#23810](https://github.com/astral-sh/uv/pull/23810), [astral-sh/uv#23917](https://github.com/astral-sh/uv/pull/23917))

  Previously, uv used `UV_SYSTEM_PYTHON` to select the system Python environment for `uv pip` commands and `uv python find` without `--script`. We've renamed the variable to `UV_PIP_SYSTEM_PYTHON`. uv now warns when it uses `UV_SYSTEM_PYTHON`.

  Replace `UV_SYSTEM_PYTHON` with [`UV_PIP_SYSTEM_PYTHON`](https://docs.astral.sh/uv/reference/environment/#uv_pip_system_python). To support older versions of uv, you can set both variables to the same value without triggering a deprecation warning. A future version of uv will ignore `UV_SYSTEM_PYTHON`.

### Enhancements

- Stop streaming and resumable `pylock.toml` downloads as soon as they exceed the locked size ([astral-sh/uv#23961](https://github.com/astral-sh/uv/pull/23961), [astral-sh/uv#23964](https://github.com/astral-sh/uv/pull/23964))
- Suggest recovery steps when the selected system certificate store is unavailable ([astral-sh/uv#23656](https://github.com/astral-sh/uv/pull/23656))
- Show human-readable byte counts in `pylock.toml` size mismatch errors ([astral-sh/uv#23960](https://github.com/astral-sh/uv/pull/23960))

### Performance

- Avoid downloading or building unnamed requirements excluded by their environment markers ([astral-sh/uv#23967](https://github.com/astral-sh/uv/pull/23967))
- Avoid redundant hardlinks when reusing a cached wheel archive ([astral-sh/uv#24015](https://github.com/astral-sh/uv/pull/24015))
- Speed up installation of wheels with many files in their `.data` directory ([astral-sh/uv#24012](https://github.com/astral-sh/uv/pull/24012))
- Speed up validation of wheel `RECORD` entries ([astral-sh/uv#24011](https://github.com/astral-sh/uv/pull/24011))
- Speed up wheel extraction by reusing buffers across ZIP entries ([astral-sh/uv#24013](https://github.com/astral-sh/uv/pull/24013), [astral-sh/uv#24016](https://github.com/astral-sh/uv/pull/24016))

### Bug fixes

- Avoid reusing a cached wheel archive if a partial cache restore left it without a `RECORD` file ([astral-sh/uv#24005](https://github.com/astral-sh/uv/pull/24005))
- Avoid spurious warnings in `uv build` for compatible `uv_build` version ranges ([astral-sh/uv#24003](https://github.com/astral-sh/uv/pull/24003))
- Emit `--only-binary :all:` before per-package `--no-binary` exceptions in `uv pip compile --emit-build-options` ([astral-sh/uv#24009](https://github.com/astral-sh/uv/pull/24009))
- Evaluate markers correctly when `platform_release` is unknown for a targeted macOS environment ([astral-sh/uv#23965](https://github.com/astral-sh/uv/pull/23965))
- Fall back to GitHub when a managed CPython download from the default Astral mirror is interrupted ([astral-sh/uv#23975](https://github.com/astral-sh/uv/pull/23975))
- Preserve executable permissions when caching wheels with otherwise identical contents ([astral-sh/uv#24014](https://github.com/astral-sh/uv/pull/24014))
- Prevent wheel metadata from corrupting the shared file cache on case-insensitive filesystems ([astral-sh/uv#24010](https://github.com/astral-sh/uv/pull/24010))
- Retry timeouts while streaming wheel metadata ([astral-sh/uv#23992](https://github.com/astral-sh/uv/pull/23992))
- Use exit code `1` consistently when the system certificate store has no usable roots or index credentials are malformed ([astral-sh/uv#23997](https://github.com/astral-sh/uv/pull/23997))

## 0.13.17

Released on 2026-12-16.

### Enhancements

- Allow selection of bundled TLS roots, system TLS roots, or both with `--tls-ca-store` ([astral-sh/uv#23895](https://github.com/astral-sh/uv/pull/23895))
- Follow PEP 832 `.venv` redirect files, including when creating environments with `uv venv`, without enabling a preview feature ([astral-sh/uv#23813](https://github.com/astral-sh/uv/pull/23813), [astral-sh/uv#23814](https://github.com/astral-sh/uv/pull/23814))
- Show shell setup commands as hints when installed Python or tool executables are missing from `PATH` ([astral-sh/uv#23913](https://github.com/astral-sh/uv/pull/23913), [astral-sh/uv#23914](https://github.com/astral-sh/uv/pull/23914))
- Suggest `--active` when the active virtual environment does not match the project environment ([astral-sh/uv#23910](https://github.com/astral-sh/uv/pull/23910))
- Suggest passing unsupported requirements-file options on the command line ([astral-sh/uv#23906](https://github.com/astral-sh/uv/pull/23906))
- Show command-line and configuration alternatives as hints when requirements-file settings are ignored ([astral-sh/uv#23912](https://github.com/astral-sh/uv/pull/23912))
- Show removal or reinstall commands as hints for broken tools ([astral-sh/uv#23908](https://github.com/astral-sh/uv/pull/23908))
- Show packaging configuration as a hint when `uv sync` skips entry points ([astral-sh/uv#23909](https://github.com/astral-sh/uv/pull/23909))
- Show how to recover from an outdated `keyring` version as a hint ([astral-sh/uv#23911](https://github.com/astral-sh/uv/pull/23911))
- Show the recommended shebang as a hint when an existing shebang could bypass inline script metadata ([astral-sh/uv#23907](https://github.com/astral-sh/uv/pull/23907))

### Preview features

- Select the correct index across platforms when explicit index pins use markers in metadata-free locks ([astral-sh/uv#23782](https://github.com/astral-sh/uv/pull/23782))
- Reuse centralized project environments even when `.venv` is missing, invalid, or cannot be created ([astral-sh/uv#22901](https://github.com/astral-sh/uv/pull/22901))
- Find interpreters in centralized project environments with `uv python find` ([astral-sh/uv#23701](https://github.com/astral-sh/uv/pull/23701))

### Bug fixes

- Honor declared hashes for local archive URLs during resolution ([astral-sh/uv#23946](https://github.com/astral-sh/uv/pull/23946))
- Prevent wheel and tool installations from modifying cached files through hardlinks or symlinks ([astral-sh/uv#23947](https://github.com/astral-sh/uv/pull/23947), [astral-sh/uv#23949](https://github.com/astral-sh/uv/pull/23949), [astral-sh/uv#23950](https://github.com/astral-sh/uv/pull/23950))
- Reject `--all-extras` for PEP 723 scripts without panicking ([astral-sh/uv#23952](https://github.com/astral-sh/uv/pull/23952))
- Resolve drive-relative local index paths correctly on Windows ([astral-sh/uv#23953](https://github.com/astral-sh/uv/pull/23953))
- Reject wheels whose `.data` scheme entries are files instead of directories ([astral-sh/uv#23947](https://github.com/astral-sh/uv/pull/23947))
- Name ignored `--only-binary` requirements-file settings correctly in warnings ([astral-sh/uv#23912](https://github.com/astral-sh/uv/pull/23912))

### Documentation

- Document that workspace per-index settings must be defined at the workspace root ([astral-sh/uv#23848](https://github.com/astral-sh/uv/pull/23848))
- Document the limits of cache cleaning and pruning across breaking uv releases ([astral-sh/uv#23839](https://github.com/astral-sh/uv/pull/23839))
- Hide the unsupported `--upgrade-group` option from `uv pip install` and `uv pip compile` help ([astral-sh/uv#23951](https://github.com/astral-sh/uv/pull/23951))

## 0.13.16

Released on 2026-12-16.

### Enhancements

- Write the PEP 838 `python-version` field to `pyvenv.cfg` ([astral-sh/uv#20569](https://github.com/astral-sh/uv/pull/20569))
- Install wheels without a `RECORD` file by generating one from the extracted files ([astral-sh/uv#23634](https://github.com/astral-sh/uv/pull/23634))
- Nest hints beneath their warning chains ([astral-sh/uv#22087](https://github.com/astral-sh/uv/pull/22087))
- Show suggested `--from` commands as hints in `uv tool run` provider warnings ([astral-sh/uv#23899](https://github.com/astral-sh/uv/pull/23899))
- Format Python pin advice as a standard diagnostic hint ([astral-sh/uv#22085](https://github.com/astral-sh/uv/pull/22085))
- Use consistent hyphen bullets for package lists in file-conflict warnings ([astral-sh/uv#23896](https://github.com/astral-sh/uv/pull/23896))

### Python

- Add CPython 3.16.0a3 ([astral-sh/uv#23883](https://github.com/astral-sh/uv/pull/23883))

### Preview features

- Configure supported wheel variant properties for target environments with `--variants-target` ([astral-sh/uv#23527](https://github.com/astral-sh/uv/pull/23527))
- Prevent universal tool resolution from selecting build-requirement wheels for another platform with `tool-install-locks` enabled ([astral-sh/uv#23742](https://github.com/astral-sh/uv/pull/23742))

### Performance

- Avoid repeated platform detection when installing binaries for `uv format` and `uv check` ([astral-sh/uv#23738](https://github.com/astral-sh/uv/pull/23738))
- Avoid stalling other operations during slow temporary-file moves on Windows ([astral-sh/uv#23871](https://github.com/astral-sh/uv/pull/23871))

### Bug fixes

- Validate URL hashes for build dependencies selected by Python-version markers on pre-release interpreters ([astral-sh/uv#23745](https://github.com/astral-sh/uv/pull/23745))
- Evaluate reversed compatible-release comparisons in environment markers correctly ([astral-sh/uv#23741](https://github.com/astral-sh/uv/pull/23741))
- Avoid process lookup errors when an `uv run` child exits during Ctrl-C handling on Unix ([astral-sh/uv#23602](https://github.com/astral-sh/uv/pull/23602))
- Wait for `uv run` children to finish after Ctrl+Break on Windows ([astral-sh/uv#23734](https://github.com/astral-sh/uv/pull/23734))
- Accept a trailing comma in PEP 440 version specifiers ([astral-sh/uv#23775](https://github.com/astral-sh/uv/pull/23775))
- Preserve indentation after explicit line breaks in top-level diagnostics ([astral-sh/uv#22084](https://github.com/astral-sh/uv/pull/22084))
- Remove blank lines between consecutive hints in errors and warnings ([astral-sh/uv#23894](https://github.com/astral-sh/uv/pull/23894))
- Remove duplicated bullets from `uv tool run` provider warnings ([astral-sh/uv#23898](https://github.com/astral-sh/uv/pull/23898))

### Documentation

- Clarify how `uv pip` treats the base Conda environment ([astral-sh/uv#23796](https://github.com/astral-sh/uv/pull/23796))
- Document how uv combines `SSL_CERT_FILE` and `SSL_CERT_DIR` ([astral-sh/uv#23864](https://github.com/astral-sh/uv/pull/23864))

## 0.13.15

Released on 2026-12-12.

### Python

- Add CPython 3.14.11 and 3.15.3 ([astral-sh/uv#23535](https://github.com/astral-sh/uv/pull/23535))
- Update the latest managed CPython 3.11 through 3.16 builds to include pip 26.3.1 and use a single copy of OpenSSL on Linux and macOS ([astral-sh/uv#23696](https://github.com/astral-sh/uv/pull/23696))
- Support longer installation paths for managed CPython on macOS ([astral-sh/uv#23707](https://github.com/astral-sh/uv/pull/23707))
- Update PyPy 3.12.15 to build 8.1.1 ([astral-sh/uv#23535](https://github.com/astral-sh/uv/pull/23535))

### Bug fixes

- Apply `--allow-insecure-host` only to matching hosts during trusted publishing and attestation signing in `uv publish` ([astral-sh/uv#23693](https://github.com/astral-sh/uv/pull/23693))
- Use weak ETags to revalidate cached responses without downloading unchanged content again ([astral-sh/uv#23695](https://github.com/astral-sh/uv/pull/23695))
- Restart interrupted wheel downloads from the beginning when the original ETag is weak, missing, or has changed ([astral-sh/uv#23695](https://github.com/astral-sh/uv/pull/23695))

## 0.13.14

Released on 2026-12-10.

### Enhancements

- Suggest `uv init` when a project command cannot find `pyproject.toml` ([astral-sh/uv#23580](https://github.com/astral-sh/uv/pull/23580))
- Suggest the appropriate `uv tool install` command when an upgrade cannot repair a tool ([astral-sh/uv#23594](https://github.com/astral-sh/uv/pull/23594))

### Preview features

- Generate and upload PyPI Publish attestations during trusted publishing with the `pypi-attestations` preview feature ([astral-sh/uv#23422](https://github.com/astral-sh/uv/pull/23422), [astral-sh/uv#23423](https://github.com/astral-sh/uv/pull/23423), [astral-sh/uv#23424](https://github.com/astral-sh/uv/pull/23424), [astral-sh/uv#23425](https://github.com/astral-sh/uv/pull/23425), [astral-sh/uv#23427](https://github.com/astral-sh/uv/pull/23427), [astral-sh/uv#23431](https://github.com/astral-sh/uv/pull/23431))
- Configure when `uv publish` generates attestations ([astral-sh/uv#23428](https://github.com/astral-sh/uv/pull/23428))
- Preserve machine-readable output across color and quiet terminal settings ([astral-sh/uv#23520](https://github.com/astral-sh/uv/pull/23520))
- Check upstream indexes directly when publishing through configured proxy indexes ([astral-sh/uv#23536](https://github.com/astral-sh/uv/pull/23536))
- Use current proxy-index configuration instead of saved proxy settings when upgrading tools ([astral-sh/uv#23544](https://github.com/astral-sh/uv/pull/23544))
- Accurately distinguish lockfile and environment creations, updates, and replacements in `uv sync` reports ([astral-sh/uv#23624](https://github.com/astral-sh/uv/pull/23624), [astral-sh/uv#23627](https://github.com/astral-sh/uv/pull/23627))

### Configuration

- Warn about and skip unknown configuration keys while continuing to apply recognized settings ([astral-sh/uv#23446](https://github.com/astral-sh/uv/pull/23446), [astral-sh/uv#23453](https://github.com/astral-sh/uv/pull/23453))

### Bug fixes

- Respect external constraints when `uv add` resolves again after adding version bounds ([astral-sh/uv#23668](https://github.com/astral-sh/uv/pull/23668))
- Prevent failed Git cache initialization from writing dependency refs into the surrounding project repository ([astral-sh/uv#23595](https://github.com/astral-sh/uv/pull/23595))
- Avoid writing dependencies with impossible markers after resolver forks are merged ([astral-sh/uv#23541](https://github.com/astral-sh/uv/pull/23541))
- Ignore explicit index pins that cannot apply to the project's supported Python versions ([astral-sh/uv#23637](https://github.com/astral-sh/uv/pull/23637))
- Reject overlapping source markers even when the conflicting declarations are not adjacent ([astral-sh/uv#23631](https://github.com/astral-sh/uv/pull/23631))
- Keep inferred dependency-group conflicts in a stable order so unchanged lockfiles remain valid ([astral-sh/uv#23561](https://github.com/astral-sh/uv/pull/23561))
- Report required environment creation or replacement in `uv sync --check` ([astral-sh/uv#23588](https://github.com/astral-sh/uv/pull/23588))
- Report filesystem errors while inspecting local build sources instead of treating the sources as missing ([astral-sh/uv#23628](https://github.com/astral-sh/uv/pull/23628))
- Show server error messages when JSON content types include parameters or a resumed wheel download fails ([astral-sh/uv#23577](https://github.com/astral-sh/uv/pull/23577), [astral-sh/uv#23578](https://github.com/astral-sh/uv/pull/23578))
- Exit with code `2` when a distribution download fails mid-stream ([astral-sh/uv#23657](https://github.com/astral-sh/uv/pull/23657))
- Exit with code `1` for wheel format errors during installation ([astral-sh/uv#23613](https://github.com/astral-sh/uv/pull/23613))
- Return a failure status when removing a managed Python installation fails ([astral-sh/uv#23587](https://github.com/astral-sh/uv/pull/23587))
- Use the interpreter discovery exit code for `uv python find --script` ([astral-sh/uv#23589](https://github.com/astral-sh/uv/pull/23589))
- Exit with code `1` when `--locked` or `--frozen` requires a missing script lockfile ([astral-sh/uv#23591](https://github.com/astral-sh/uv/pull/23591))
- Exit with code `1` when `uv publish` encounters invalid distribution metadata or malformed attestations ([astral-sh/uv#23592](https://github.com/astral-sh/uv/pull/23592))
- Select the `uv build` exit code from the underlying failure ([astral-sh/uv#23590](https://github.com/astral-sh/uv/pull/23590))
- Classify `uv tool upgrade` failures consistently and report every requested tool failure ([astral-sh/uv#23623](https://github.com/astral-sh/uv/pull/23623))
- Classify `uv python install` failures consistently while reporting independent failures together ([astral-sh/uv#23625](https://github.com/astral-sh/uv/pull/23625))
- Show argument errors even with `-qq` ([astral-sh/uv#20626](https://github.com/astral-sh/uv/pull/20626))

### Documentation

- Add the required `conflicts` declaration to the PyTorch optional-dependency example ([astral-sh/uv#23610](https://github.com/astral-sh/uv/pull/23610))
- Document that `uv -V` includes the build commit and date ([astral-sh/uv#23532](https://github.com/astral-sh/uv/pull/23532))

### Other changes

- Reject contiguous-file and directory-like hard-link entries when extracting tar archives ([astral-sh/uv#23673](https://github.com/astral-sh/uv/pull/23673))
- Use Astral's mirror for Ruff and ty downloads selected from version manifests ([astral-sh/uv#23585](https://github.com/astral-sh/uv/pull/23585))

## 0.13.13

Released on 2026-12-04.

### Enhancements

- Add the `wasm32-pyemscripten_2026_0` target triple ([astral-sh/uv#23504](https://github.com/astral-sh/uv/pull/23504))
- Accept `wasm32-pyemscripten_2025_0` as an alias for the Pyodide 2025 target triple ([astral-sh/uv#23505](https://github.com/astral-sh/uv/pull/23505))
- Show the correct inline-metadata hint when a PEP 723 script references an undeclared index ([astral-sh/uv#23484](https://github.com/astral-sh/uv/pull/23484))

### Preview features

- Allow `proxy-for` to select an upstream index by URL instead of requiring a named index ([astral-sh/uv#23449](https://github.com/astral-sh/uv/pull/23449))
- Allow the default index to be a proxy while retaining upstream URLs in `uv.lock` ([astral-sh/uv#23490](https://github.com/astral-sh/uv/pull/23490))
- Configure proxy indexes with environment variables, including `UV_PROXY_INDEX` ([astral-sh/uv#23463](https://github.com/astral-sh/uv/pull/23463))
- Allow `uv tool upgrade` to merge equivalent `proxy-for` values expressed as index names or URLs ([astral-sh/uv#23450](https://github.com/astral-sh/uv/pull/23450))
- Preserve required proxy authentication when `uv tool upgrade` merges saved and configured proxy settings ([astral-sh/uv#23486](https://github.com/astral-sh/uv/pull/23486))
- Resolve relative paths in symlinked PEP 832 redirect files from the redirect file's physical directory ([astral-sh/uv#23538](https://github.com/astral-sh/uv/pull/23538))
- Record the `lock-without-metadata` preview requirement when package metadata is omitted from `uv.lock` ([astral-sh/uv#23385](https://github.com/astral-sh/uv/pull/23385))
- Require the `wheel-variants` preview only when a lockfile contains variant wheels ([astral-sh/uv#23383](https://github.com/astral-sh/uv/pull/23383))

### Bug fixes

- Prevent registries from requesting Sigstore signing credentials during trusted publishing ([astral-sh/uv#23419](https://github.com/astral-sh/uv/pull/23419))
- Redact CloudFront and Google Cloud Storage signing credentials in logs and error messages ([astral-sh/uv#23518](https://github.com/astral-sh/uv/pull/23518))
- Use the most specific matching index path to choose the HTTP authentication policy ([astral-sh/uv#23457](https://github.com/astral-sh/uv/pull/23457))
- Re-resolve platform-specific dependencies when requested environments and an `exclude-newer` cutoff change together ([astral-sh/uv#23510](https://github.com/astral-sh/uv/pull/23510))
- Preserve environment markers when repairing malformed requirement version specifiers ([astral-sh/uv#23454](https://github.com/astral-sh/uv/pull/23454))
- Report invalid HTTP status codes directly instead of processing their response bodies as package files ([astral-sh/uv#23517](https://github.com/astral-sh/uv/pull/23517))
- Detect tighter package cutoffs when validating locks with unchanged relative `exclude-newer-package` overrides ([astral-sh/uv#23512](https://github.com/astral-sh/uv/pull/23512))
- Reuse lockfiles after removing a redundant absolute `exclude-newer-package` override ([astral-sh/uv#23515](https://github.com/astral-sh/uv/pull/23515))

### Documentation

- Correct table headers in generated `uv.toml` examples ([astral-sh/uv#23274](https://github.com/astral-sh/uv/pull/23274))

## 0.13.12

Released on 2026-12-01.

### Python

- Update the latest managed CPython 3.11 through 3.16 builds to include OpenSSL 3.5.10 ([astral-sh/uv#23494](https://github.com/astral-sh/uv/pull/23494))

### Preview features

- Warn when version-scoped overrides or exclusions target dynamic local packages, and reject them with `reject-dynamic-version-exact` enabled ([astral-sh/uv#23380](https://github.com/astral-sh/uv/pull/23380))

### Documentation

- Quote version specifiers in shell commands so shells pass them to uv instead of treating `>` as redirection ([astral-sh/uv#23479](https://github.com/astral-sh/uv/pull/23479))

## 0.13.11

Released on 2026-12-01.

### Preview features

- Require preview features recorded in `uv.lock` to be enabled before using its resolution, including with `--frozen` ([astral-sh/uv#23382](https://github.com/astral-sh/uv/pull/23382))
- Allow `uv check` to select ty 1.x by default when no version is locked or requested ([astral-sh/uv#23482](https://github.com/astral-sh/uv/pull/23482))
- Accept PEP 825 wheel variant dependency markers without applying variant-aware evaluation ([astral-sh/uv#23374](https://github.com/astral-sh/uv/pull/23374))

### Bug fixes

- Select credentials from the most specific matching URL path prefix ([astral-sh/uv#23456](https://github.com/astral-sh/uv/pull/23456))
- Preserve full versions when normalizing wildcard requirements that omit the dot before `*` ([astral-sh/uv#23447](https://github.com/astral-sh/uv/pull/23447))
- Use the owner execute bit to determine whether files extracted from tar archives are executable ([astral-sh/uv#23466](https://github.com/astral-sh/uv/pull/23466))
- Preserve literal template placeholders in virtual environment paths and prompts when rendering activation scripts ([astral-sh/uv#23278](https://github.com/astral-sh/uv/pull/23278))

### Other changes

- Publish the hardened Python 3.15-based uv Docker image as `python3.15-dhi` ([astral-sh/uv#23407](https://github.com/astral-sh/uv/pull/23407))

## 0.13.10

Released on 2026-11-24.

### Enhancements

- Validate that dependency requirements in `uv.lock` match the locked package versions ([astral-sh/uv#23238](https://github.com/astral-sh/uv/pull/23238))
- Explain why `uv.lock` needs to be updated when `--locked` rejects it ([astral-sh/uv#23251](https://github.com/astral-sh/uv/pull/23251))
- Report dependencies whose package entries are missing from `uv.lock` ([astral-sh/uv#23304](https://github.com/astral-sh/uv/pull/23304))

### Python

- Update managed CPython 3.11.18, 3.12.16, 3.13.18, 3.14.10, 3.15.2, and 3.16.0a2 builds ([astral-sh/uv#23240](https://github.com/astral-sh/uv/pull/23240), [astral-sh/uv#23397](https://github.com/astral-sh/uv/pull/23397))
- Update GraalPy 3.13.0 to build 25.6.5 ([astral-sh/uv#23397](https://github.com/astral-sh/uv/pull/23397))

### Preview features

- Use proxy indexes while keeping lockfiles portable to their upstream indexes through reversible artifact URLs ([astral-sh/uv#20790](https://github.com/astral-sh/uv/pull/20790), [astral-sh/uv#23276](https://github.com/astral-sh/uv/pull/23276))

### Bug fixes

- Reject wheels whose ZIP data descriptor and central directory disagree on the compressed size ([astral-sh/uv#23332](https://github.com/astral-sh/uv/pull/23332))
- Refresh cached interpreter information when libc, the macOS version, or `pyvenv.cfg` changes ([astral-sh/uv#23214](https://github.com/astral-sh/uv/pull/23214), [astral-sh/uv#23215](https://github.com/astral-sh/uv/pull/23215), [astral-sh/uv#23216](https://github.com/astral-sh/uv/pull/23216))
- Allow `uv sync --no-install-package` to skip packages without a compatible distribution ([astral-sh/uv#23338](https://github.com/astral-sh/uv/pull/23338))
- Ignore unreachable wheels before requiring hashes for `uv.lock` ([astral-sh/uv#23312](https://github.com/astral-sh/uv/pull/23312))
- Avoid reusing yanked pins with unsatisfiable markers in `uv pip compile --universal` ([astral-sh/uv#23394](https://github.com/astral-sh/uv/pull/23394))

### Documentation

- Cite Minato's original description of the ISOP algorithm ([astral-sh/uv#23303](https://github.com/astral-sh/uv/pull/23303))

### Other changes

- Update the bundled Mozilla root certificates via `webpki-root-certs` 1.0.12 ([astral-sh/uv#23302](https://github.com/astral-sh/uv/pull/23302))

## 0.13.9

Released on 2026-11-17.

### Preview features

- Support PEP 832 `.venv` redirect files for project environments ([#21822](https://github.com/astral-sh/uv/pull/21822))
- Add the `http2-keep-alive` preview feature to close unresponsive HTTP/2 connections with active requests ([#23236](https://github.com/astral-sh/uv/pull/23236))

### Performance

- Reduce lockfile size and speed up reads by factoring repeated conditions in environment markers ([#23184](https://github.com/astral-sh/uv/pull/23184))

### Bug fixes

- Reject wheels advertised by an index under a different package name ([#23261](https://github.com/astral-sh/uv/pull/23261))
- Fix `uv lock --locked` rejecting lockfiles with equivalent platform markers written in different forms ([#23185](https://github.com/astral-sh/uv/pull/23185))
- Correctly quote environment marker values that contain apostrophes ([#23185](https://github.com/astral-sh/uv/pull/23185))
- Report which musl interpreter failed to return a readable version ([#23213](https://github.com/astral-sh/uv/pull/23213))

### Other changes

- Raise the minimum supported Rust version to 1.98 ([#23263](https://github.com/astral-sh/uv/pull/23263))

## 0.13.8

Released on 2026-11-12.

### Python

- Add CPython 3.16.0a2 ([#23211](https://github.com/astral-sh/uv/pull/23211))
- Update managed CPython 3.11, 3.12, 3.13, 3.14, and 3.15 builds to include pip 26.3, zlib 1.4, and Expat 2.10.0 ([#23211](https://github.com/astral-sh/uv/pull/23211))
- Update GraalPy 3.13.0 to build 25.5.5 ([#23088](https://github.com/astral-sh/uv/pull/23088))

### Preview features

- Install wheel variants from local paths, direct URLs, and Git repositories in platform-specific resolutions ([#22720](https://github.com/astral-sh/uv/pull/22720), [#22722](https://github.com/astral-sh/uv/pull/22722), [#22724](https://github.com/astral-sh/uv/pull/22724))
- Detect x86-64 microarchitecture levels and AArch64 architecture versions when selecting wheel variants ([#22832](https://github.com/astral-sh/uv/pull/22832), [#22949](https://github.com/astral-sh/uv/pull/22949))
- Detect Google TPUs up when selecting wheel variants ([#23066](https://github.com/astral-sh/uv/pull/23066), [#23121](https://github.com/astral-sh/uv/pull/23121))
- Fix CPU detection for wheel variants on macOS with GraalPy ([#23089](https://github.com/astral-sh/uv/pull/23089))
- Report quarantined packages in `uv audit` when index URLs differ only in redacted query values ([#23129](https://github.com/astral-sh/uv/pull/23129))

### Performance

- Avoid duplicate environment builds when concurrent `uvx` or `uv run --with` invocations need the same environment ([#23123](https://github.com/astral-sh/uv/pull/23123))

### Bug fixes

- Restrict Unix plaintext credential files to owner-only permissions ([#23209](https://github.com/astral-sh/uv/pull/23209))
- Honor per-index `exclude-newer-package` cutoffs during resolution ([#23122](https://github.com/astral-sh/uv/pull/23122))
- Respect negative extra markers on constraints ([#23144](https://github.com/astral-sh/uv/pull/23144))
- Resolve dependencies of recursive extras from a scoped override ([#23210](https://github.com/astral-sh/uv/pull/23210))
- Fix `activate.bat` for Windows virtual environments whose paths contain apostrophes ([#23152](https://github.com/astral-sh/uv/pull/23152))

### Documentation

- Document the shell requirement for GitLab CI job images ([#23078](https://github.com/astral-sh/uv/pull/23078))

## 0.13.7

Released on 2026-11-03.

### Preview features

- Add `--output-version` to `uv workspace metadata` for requesting a specific schema version ([#22958](https://github.com/astral-sh/uv/pull/22958))
- Report aliased OSV records as a single vulnerability in `uv audit` ([#22990](https://github.com/astral-sh/uv/pull/22990))

### Bug fixes

- Treat workspace member paths added by `uv init` or `uv add` as literals instead of glob patterns ([#23008](https://github.com/astral-sh/uv/pull/23008))
- Prevent uv's Windows trampolines from closing handles they did not inherit ([#22977](https://github.com/astral-sh/uv/pull/22977))
- Allow `uvx` to run tools with CPython builds whose versions contain local identifiers ([#23013](https://github.com/astral-sh/uv/pull/23013))
- Generate valid module names when `uv init` creates packaged projects whose names start with a digit ([#23022](https://github.com/astral-sh/uv/pull/23022))
- Preserve comments around existing inline dependency groups when `uv add` updates a group ([#23017](https://github.com/astral-sh/uv/pull/23017))
- Allow `uv remove` with an empty inline `tool.uv.sources` table ([#23012](https://github.com/astral-sh/uv/pull/23012))

### Documentation

- Correct the `cache-keys` inline table example ([#22984](https://github.com/astral-sh/uv/pull/22984))

## 0.13.6

Released on 2026-10-26.

### Enhancements

- Accept an empty `UV_RUN_RECURSION_DEPTH` as zero and report invalid values consistently ([#22814](https://github.com/astral-sh/uv/pull/22814))
- Explain how to add project metadata when `uv init` finds a `pyproject.toml` without a `[project]` table ([#22916](https://github.com/astral-sh/uv/pull/22916))

### Python

- Add CPython 3.11.18, 3.12.16, 3.13.18, 3.14.10, and 3.15.2 ([#22938](https://github.com/astral-sh/uv/pull/22938))

### Preview features

- Detect NVIDIA GPU capabilities when selecting compatible wheel variants with `wheel-variants` ([#22690](https://github.com/astral-sh/uv/pull/22690))
- Nest each module's owners in an object in `uv workspace metadata` output ([#22638](https://github.com/astral-sh/uv/pull/22638))
- Report the unsupported properties required by an incompatible wheel variant ([#22719](https://github.com/astral-sh/uv/pull/22719))

### Performance

- Reduce peak memory use when resolving large workspaces ([#22860](https://github.com/astral-sh/uv/pull/22860), [#22863](https://github.com/astral-sh/uv/pull/22863), [#22864](https://github.com/astral-sh/uv/pull/22864), [#22866](https://github.com/astral-sh/uv/pull/22866), [#22870](https://github.com/astral-sh/uv/pull/22870))
- Reduce peak memory use when locking or upgrading large projects ([#22833](https://github.com/astral-sh/uv/pull/22833), [#22834](https://github.com/astral-sh/uv/pull/22834))
- Speed up redirected output from `uv export` and `uv pip compile` ([#22840](https://github.com/astral-sh/uv/pull/22840))
- Reuse cached or active environments when running PEP 723 scripts without dependencies ([#21458](https://github.com/astral-sh/uv/pull/21458))
- Reduce parsing overhead for build dependency and build backend settings ([#22848](https://github.com/astral-sh/uv/pull/22848), [#22871](https://github.com/astral-sh/uv/pull/22871), [#22879](https://github.com/astral-sh/uv/pull/22879), [#22884](https://github.com/astral-sh/uv/pull/22884))
- Reduce parsing overhead for project sources and workspace references ([#22880](https://github.com/astral-sh/uv/pull/22880), [#22883](https://github.com/astral-sh/uv/pull/22883))
- Reduce parsing overhead for cache, exclusion, cutoff, and preview settings ([#22876](https://github.com/astral-sh/uv/pull/22876), [#22877](https://github.com/astral-sh/uv/pull/22877), [#22878](https://github.com/astral-sh/uv/pull/22878), [#22887](https://github.com/astral-sh/uv/pull/22887))
- Reduce PyPI metadata parsing overhead ([#22874](https://github.com/astral-sh/uv/pull/22874), [#22875](https://github.com/astral-sh/uv/pull/22875))
- Speed up parsing tool receipt requirements ([#22885](https://github.com/astral-sh/uv/pull/22885))

### Bug fixes

- Prevent `uv run --active --script` and `uv sync --active --script` from deleting non-virtual-environment directories ([#21464](https://github.com/astral-sh/uv/pull/21464))
- Use `AMD64` for `platform_machine` when resolving for x86-64 Windows ([#22935](https://github.com/astral-sh/uv/pull/22935))
- Preserve free-threaded and other non-default variants in `uv python upgrade` ([#22836](https://github.com/astral-sh/uv/pull/22836))
- Allow `uv init --no-package` and `uv init --script` when `UV_INIT_BUILD_BACKEND` is set ([#22907](https://github.com/astral-sh/uv/pull/22907))
- Prevent panics when rendering containment markers with local versions ([#22815](https://github.com/astral-sh/uv/pull/22815))

### Documentation

- Update the Docker guide and reproduction examples to use uv 0.13.5 ([#22867](https://github.com/astral-sh/uv/pull/22867))

## 0.13.5

Released on 2026-10-21.

Following [uv 0.13.4](https://github.com/astral-sh/uv/releases/tag/0.13.4), which removed the affected eMudhra/emSign root from uv's own certificate store, this release updates the latest managed CPython builds for 3.11 and newer to [python-build-standalone 20261021](https://github.com/astral-sh/python-build-standalone/releases/tag/20261021), including the CPython [3.15.1](https://www.python.org/downloads/release/python-3151/), [3.14.9](https://www.python.org/downloads/release/python-3149/), and [3.13.17](https://www.python.org/downloads/release/python-31317/) security patch releases. These builds include [pip 26.2.2](https://pip.pypa.io/en/stable/news/#v26-2-2) both preinstalled in the managed interpreter and bundled with `ensurepip`, which installs pip by default when you run `python -m venv`. Both copies use certifi 2026.10.19, which removes the same affected root. After upgrading uv, run `uv python upgrade` to install the updated builds. Virtual environments pinned to an older Python patch version do not switch to the updated interpreter automatically. Upgrade pip separately in existing virtual environments.

Please note upstream CPython 3.9 and 3.10 still bundle pip releases whose certificate bundles trust the affected eMudhra/emSign root. We recommend migrating off of those versions and will no longer be releasing Docker images with uv installed for EOL Python versions.

### Enhancements

- Report incompatible self-dependencies directly in resolution errors ([#21845](https://github.com/astral-sh/uv/pull/21845))

### Python

- Add CPython 3.15.1, 3.14.9, and 3.13.17 ([#22802](https://github.com/astral-sh/uv/pull/22802))

### Preview features

- Select and rank wheel variants with no required properties or properties from PEP 850 static providers in platform-specific resolutions with `wheel-variants` ([#22535](https://github.com/astral-sh/uv/pull/22535), [#22536](https://github.com/astral-sh/uv/pull/22536), [#22687](https://github.com/astral-sh/uv/pull/22687), [#22688](https://github.com/astral-sh/uv/pull/22688))

### Performance

- Reduce peak memory use when resolving dependencies across multiple environments ([#22769](https://github.com/astral-sh/uv/pull/22769), [#22770](https://github.com/astral-sh/uv/pull/22770), [#22784](https://github.com/astral-sh/uv/pull/22784))
- Speed up exports with complex transitive extras by resolving activation across the dependency graph ([#22751](https://github.com/astral-sh/uv/pull/22751))
- Reduce uv's binary size by keeping additional error formatters out of line ([#22775](https://github.com/astral-sh/uv/pull/22775))
- Reduce overhead when parsing custom build cache keys ([#22749](https://github.com/astral-sh/uv/pull/22749))

### Bug fixes

- Lock packages distributed only as Android wheels without a source distribution ([#22806](https://github.com/astral-sh/uv/pull/22806))
- Export optional dependencies correctly when transitive extras are activated through different or incompatible environment paths ([#22751](https://github.com/astral-sh/uv/pull/22751))
- Reject invalid custom build cache keys instead of silently falling back to the defaults ([#22749](https://github.com/astral-sh/uv/pull/22749))

### Security

- Reject certificate chains containing compromised eMudhra intermediate keys via `rustls-webpki` 0.103.16 ([#22777](https://github.com/astral-sh/uv/pull/22777))
- Stop publishing uv Docker images based on Python 3.9 and 3.10 images that no longer receive upstream updates ([#22773](https://github.com/astral-sh/uv/pull/22773))

## 0.13.4

Released on 2026-10-20.

### Preview features

- Validate PEP 825 variant metadata and treat package versions with invalid metadata as unavailable under `wheel-variants` ([#22512](https://github.com/astral-sh/uv/pull/22512))

### Other changes

- Update the bundled Mozilla root certificates via `webpki-root-certs` 1.0.10 ([#22760](https://github.com/astral-sh/uv/pull/22760))

## 0.13.3

Released on 2026-10-20.

### Performance

- Avoid severe `uv export` slowdowns in dependency graphs with extras ([#22750](https://github.com/astral-sh/uv/pull/22750))

## 0.13.2

Released on 2026-10-19.

### Enhancements

- Report all installed packages in `uv workspace metadata`, including packages outside the selected resolution ([#22395](https://github.com/astral-sh/uv/pull/22395))
- Include supported environment restrictions when exporting `pylock.toml` ([#22596](https://github.com/astral-sh/uv/pull/22596))
- Retry dropped GET and HEAD requests when fetching package and index data ([#22672](https://github.com/astral-sh/uv/pull/22672))
- Preserve encoding declarations in wheel data scripts that require shell launchers ([#22526](https://github.com/astral-sh/uv/pull/22526))
- Show causes and hints when `uv python find --script` cannot discover an interpreter, including with `-q` ([#22549](https://github.com/astral-sh/uv/pull/22549))
- Print valid ksh activation instructions and support non-relocatable environments under OpenBSD-derived ksh ([#22538](https://github.com/astral-sh/uv/pull/22538), [#22572](https://github.com/astral-sh/uv/pull/22572))
- Allow PEP 508 direct URLs, including Mercurial and extensionless archive URLs, in uv-build's `[build-system].requires` validation ([#22577](https://github.com/astral-sh/uv/pull/22577))

### Python

- Add PyPy 3.11.17 and 3.12.15 ([#22578](https://github.com/astral-sh/uv/pull/22578))

### Preview features

- Fetch and parse PEP 825 index-level variant metadata with `wheel-variants` ([#22509](https://github.com/astral-sh/uv/pull/22509), [#22511](https://github.com/astral-sh/uv/pull/22511))

### Performance

- Avoid exponential work when simplifying, traversing, and exporting complex dependency markers ([#22608](https://github.com/astral-sh/uv/pull/22608), [#22615](https://github.com/astral-sh/uv/pull/22615), [#22651](https://github.com/astral-sh/uv/pull/22651), [#22674](https://github.com/astral-sh/uv/pull/22674))
- Reduce the time and memory used to parse and store complex dependency markers ([#22675](https://github.com/astral-sh/uv/pull/22675), [#22676](https://github.com/astral-sh/uv/pull/22676), [#22681](https://github.com/astral-sh/uv/pull/22681))
- Reduce resolver memory use for large dependency graphs, forks, extras, and dependency groups ([#22565](https://github.com/astral-sh/uv/pull/22565), [#22625](https://github.com/astral-sh/uv/pull/22625))
- Speed up project discovery in large workspaces by caching member names ([#22635](https://github.com/astral-sh/uv/pull/22635))
- Reduce uv's binary size and speed up CycloneDX exports ([#22431](https://github.com/astral-sh/uv/pull/22431))
- Reduce `uv-build` binary size, including Linux x86_64 wheels ([#22539](https://github.com/astral-sh/uv/pull/22539), [#22573](https://github.com/astral-sh/uv/pull/22573))
- Reduce allocations when parsing TOML ([#22679](https://github.com/astral-sh/uv/pull/22679))

### Bug fixes

- Respect `--exclude-newer` when a newer wheel for the selected source distribution is already cached ([#22685](https://github.com/astral-sh/uv/pull/22685))
- Prevent URL credentials from leaking through diagnostics or persisted metadata ([#22600](https://github.com/astral-sh/uv/pull/22600), [#22601](https://github.com/astral-sh/uv/pull/22601), [#22617](https://github.com/astral-sh/uv/pull/22617), [#22622](https://github.com/astral-sh/uv/pull/22622), [#22646](https://github.com/astral-sh/uv/pull/22646))
- Keep separate cache entries for signed `--find-links` URLs that differ only in sensitive query values ([#22630](https://github.com/astral-sh/uv/pull/22630))
- Honor PEP 751 environment restrictions when installing or syncing from `pylock.toml` ([#22594](https://github.com/astral-sh/uv/pull/22594))
- Use configured credentials before prompting during `uv publish`, and avoid prompting when no upload occurs ([#22593](https://github.com/astral-sh/uv/pull/22593))
- Match recursive build globs against complete file paths and ignore invalid license symlinks ([#22581](https://github.com/astral-sh/uv/pull/22581), [#22583](https://github.com/astral-sh/uv/pull/22583))
- Return an error for invalid `uv pip compile --python-version` values instead of panicking ([#22727](https://github.com/astral-sh/uv/pull/22727))
- Reject invalid `pylock.toml` output filenames before resolution instead of panicking ([#22725](https://github.com/astral-sh/uv/pull/22725))
- Avoid panicking during repeated resolution conflicts involving fixed-priority packages ([#22589](https://github.com/astral-sh/uv/pull/22589))
- Create version aliases correctly when installing managed Python into a relative directory ([#22547](https://github.com/astral-sh/uv/pull/22547))
- Show incompatibilities from failing `uv pip check` invocations with `-q` ([#22544](https://github.com/astral-sh/uv/pull/22544))
- Treat logically equivalent dependency markers as equal regardless of construction order ([#22680](https://github.com/astral-sh/uv/pull/22680))

### Rust API

- Require the opt-in `unsafe-url` feature to use raw `url::Url` APIs in `uv-pep508` ([#22623](https://github.com/astral-sh/uv/pull/22623))

### Documentation

- Clarify credential lookup, environment synchronization, managed Python, and integration guidance ([#22542](https://github.com/astral-sh/uv/pull/22542))

### Other changes

- Use stable `sh.astral.*` signing identifiers for macOS binaries ([#22648](https://github.com/astral-sh/uv/pull/22648))

## 0.13.1

Released on 2026-10-14.

### Enhancements

- Ignore `Requires-Python` upper bounds in `uv pip check` and `uv pip install --strict`, consistent with resolution ([#22500](https://github.com/astral-sh/uv/pull/22500))
- Support Linux SPARC by falling back when filesystem cloning and detailed cache accounting are unavailable ([#22463](https://github.com/astral-sh/uv/pull/22463))
- Report missing trusted hashes in resolution errors ([#22241](https://github.com/astral-sh/uv/pull/22241))

### Python

- Add CPython 3.16.0a1 ([#22527](https://github.com/astral-sh/uv/pull/22527))

### Preview features

- Allow `uv tool upgrade` to upgrade installed tools when `tool-install-locks` is enabled ([#22498](https://github.com/astral-sh/uv/pull/22498))
- Add preliminary support for parsing PEP 825 variant labels in wheel filenames with `wheel-variants` ([#22039](https://github.com/astral-sh/uv/pull/22039))

### Performance

- Reduce uv's binary size ([#22429](https://github.com/astral-sh/uv/pull/22429), [#22430](https://github.com/astral-sh/uv/pull/22430), [#22432](https://github.com/astral-sh/uv/pull/22432))
- Speed up Simple API parsing ([#22429](https://github.com/astral-sh/uv/pull/22429))
- Reduce package metadata parsing overhead ([#22239](https://github.com/astral-sh/uv/pull/22239))

### Bug fixes

- Prevent tool and managed Python uninstalls from deleting unrelated files beside their storage directories ([#22495](https://github.com/astral-sh/uv/pull/22495))
- Restore support for source distributions containing hard links or full-length tar user or group names ([#22516](https://github.com/astral-sh/uv/pull/22516), [#22522](https://github.com/astral-sh/uv/pull/22522))
- Preserve device files and FIFOs used as `uv pip compile` or `uv export` output destinations ([#22496](https://github.com/astral-sh/uv/pull/22496))
- Fix `sys._base_executable` detection for environments created from symlinked interpreters ([#22520](https://github.com/astral-sh/uv/pull/22520))
- Prevent concurrent readers from observing partially written lockfiles, Python version files, or managed Python sysconfig files ([#22399](https://github.com/astral-sh/uv/pull/22399), [#22402](https://github.com/astral-sh/uv/pull/22402), [#22403](https://github.com/astral-sh/uv/pull/22403))
- Serialize concurrent project commands that reach the same environment through real and symlinked paths ([#22390](https://github.com/astral-sh/uv/pull/22390))
- Prevent installs, syncs, and environment creation from failing when they race with `uv cache clean` ([#22387](https://github.com/astral-sh/uv/pull/22387))
- Prevent concurrent tool installations from corrupting an environment when the last tool is uninstalled ([#22391](https://github.com/astral-sh/uv/pull/22391))
- Persist changed upgrade settings even when `uv tool upgrade` leaves the tool version unchanged ([#22499](https://github.com/astral-sh/uv/pull/22499))
- Reuse environments with installed Git dependencies pinned to full commit hashes without resolving again ([#22464](https://github.com/astral-sh/uv/pull/22464))

### Documentation

- Explain how to select an emulated Python interpreter on Windows ARM64 when native wheels are unavailable ([#22424](https://github.com/astral-sh/uv/pull/22424))
- Fix the `.netrc` format documentation link ([#22514](https://github.com/astral-sh/uv/pull/22514))

### Other changes

- Publish Python 3.15-based uv Docker images under stable tags ([#22503](https://github.com/astral-sh/uv/pull/22503))

## 0.13.0

Released on 2026-10-09.

uv 0.13.0 makes Python 3.15 the default stable Python version. We've also included several breaking changes to improve correctness, performance, and compatibility, described below.

**We expect most users to be able to upgrade without making changes.**

While not a breaking change, this release also updates the format of many of uv's cache entries to improve performance. **uv may download or rebuild dependencies after upgrading**, because some cached entries from earlier versions cannot be reused. Multiple versions of uv can still safely share the same cache directory.

There are no breaking changes to the configuration of the [uv build backend](https://docs.astral.sh/uv/concepts/build-backend/). If your `[build-system]` table includes an upper bound on `uv_build`, update it to allow `uv_build` 0.13, e.g., `uv_build>=0.13.0,<0.14`.

### Breaking changes

- **Use Python 3.15 as the default stable version**

  The default stable Python version has changed from 3.14 to 3.15. This affects Python downloads when no version is requested or pinned, e.g., when running `uv python install`.

  uv continues to use compatible Python installations that are already present. For example, `uv venv` can still use an installed Python 3.14. If no suitable interpreter is installed and automatic downloads are enabled, commands such as `uv venv` and `uvx python` can now download Python 3.15.

  You can opt out of this behavior by requesting Python 3.14 explicitly, e.g., `uv venv --python 3.14`. For projects, use `uv python pin 3.14` to record the version in `.python-version`.
- **Honor `--require-hashes` in included constraints files** ([#22275](https://github.com/astral-sh/uv/pull/22275))

  Previously, uv ignored `--require-hashes` in constraints files included with `-c` from a requirements file. Now, uv honors the directive and requires hashes for all requirements in the installation. Installs that previously succeeded can now fail if a requirement is missing a hash.

  You cannot opt out while the directive is present. Add the missing hashes to your requirements, or remove the `--require-hashes` directive from the included constraints file if hash checking is not intended.
- **Prefer native Python on Windows ARM64** ([#22100](https://github.com/astral-sh/uv/pull/22100))

  Previously, ARM64 builds of uv preferred emulated `x86_64` Python installations because native wheel support was limited. Now, uv prefers native ARM64 (`aarch64`) interpreters across Python versions.

  This follows similar changes in [CPython](https://discuss.python.org/t/python-on-windows-arm64/104524), the official Windows [Python install manager](https://discuss.python.org/t/python-install-manager-26-4/108846), and GitHub's [actions/setup-python](https://github.com/actions/setup-python#supported-architectures).

  When a native interpreter is unavailable, uv continues to fall back to `x86_64`, then 32-bit `x86`.

  You can opt out of this behavior by setting `UV_PYTHON_ARCH=x86_64` or requesting an explicit architecture, e.g., `cpython-3.14-windows-x86_64`. If you are using `setup-uv`, you can set [`python-arch: x86_64`](https://github.com/astral-sh/setup-uv#python-architecture) instead.
- **Reject editable requirements in included constraints files** ([#22282](https://github.com/astral-sh/uv/pull/22282))

  Previously, uv silently ignored editable (`-e`) requirements in constraints files included with `-c` from a requirements file. Now, uv rejects these requirements with an error, matching [pip's behavior](https://pip.pypa.io/en/stable/user_guide/#constraints-files).

  You cannot opt out of this behavior. Move editable requirements to a requirements file passed with `-r`, or pass them directly with `--editable`, instead of including them in a constraints file.
- **Omit the distutils startup patch on Python 3.10 and later** ([#22096](https://github.com/astral-sh/uv/pull/22096))

  Previously, uv installed `_virtualenv.py` and `_virtualenv.pth` into every new virtual environment to prevent distutils configuration from changing installation paths. Now, like [`virtualenv` 21.6.0](https://github.com/pypa/virtualenv/releases/tag/21.6.0), uv omits these files on Python 3.10 and later, which already ignore the affected configuration keys. This reduces Python startup overhead. Python 3.9 and earlier retain the patch.

  You cannot opt out of this behavior. Existing virtual environments are not modified automatically. Recreate an environment with Python 3.10 or later to remove the patch.

  This stabilizes the `no-distutils-patch` preview feature.
- **Treat requirement-file option values as single paths** ([#22290](https://github.com/astral-sh/uv/pull/22290))

  Previously, uv split values passed to `--constraint`, `--override`, `--exclude`, and `--build-constraint` on spaces, even when quoted. Now, each value is treated as a single path, allowing file paths containing spaces.

  You cannot opt out of this behavior. Repeat the option to provide multiple files. For example, replace `-c "a.txt b.txt"` with `-c a.txt -c b.txt`.

  Space-separated lists in `UV_CONSTRAINT`, `UV_OVERRIDE`, `UV_EXCLUDE`, and `UV_BUILD_CONSTRAINT` remain supported.
- **Use `tar-codec` for tar archives by default** ([#22094](https://github.com/astral-sh/uv/pull/22094))

  Previously, uv used `astral-tokio-tar` to extract tar archives, build source distributions with `uv_build`, and read their metadata for `uv publish`. Now, uv uses `tar-codec`, which applies stricter validation when reading archives.

  uv may now reject archives containing hard links or unsupported tar extensions that previous versions accepted. Source distributions created by `uv_build` can also have different archive bytes and hashes.

  You can opt out of this behavior by setting `UV_LEGACY_TAR_BACKEND=1`.

  This stabilizes the `tar-codec` preview feature.
- **Reject `uv build --clear` output directories that contain a build source**
([#22276](https://github.com/astral-sh/uv/pull/22276))

  Previously, `uv build --clear` could delete a project or input source distribution when the
output directory contained the source. Now, uv rejects these output directories, including
equivalent paths reached through symlinks, before clearing any build output.

  Select an output directory that does not contain any build sources, or omit `--clear`.

### Python

- Add CPython 3.15.0 ([#22400](https://github.com/astral-sh/uv/pull/22400))

### Preview features

- Require hashes for build dependencies, including transitive dependencies, with `--require-build-hashes` ([#21411](https://github.com/astral-sh/uv/pull/21411))

### Performance

- Speed up revalidation of cached HTTP responses by avoiding rewrites of unchanged payloads ([#22130](https://github.com/astral-sh/uv/pull/22130))
- Reduce allocations when reading cached HTTP responses ([#22136](https://github.com/astral-sh/uv/pull/22136))
- Reduce cache storage for HTTP policies and package records ([#22135](https://github.com/astral-sh/uv/pull/22135), [#22133](https://github.com/astral-sh/uv/pull/22133))
- Reduce allocations for cached source distribution revisions ([#22131](https://github.com/astral-sh/uv/pull/22131))

### Bug fixes

- Fix incorrect dependency resolution when reusing source metadata with different build settings ([#22404](https://github.com/astral-sh/uv/pull/22404))
- Avoid overlong wheel cache lock filenames on Windows ([#22134](https://github.com/astral-sh/uv/pull/22134))

## 0.12.x

See [changelogs/0.12.x](./changelogs/0.12.x.md)

## 0.11.x

See [changelogs/0.11.x](./changelogs/0.11.x.md)

## 0.10.x

See [changelogs/0.10.x](./changelogs/0.10.x.md)

## 0.9.x

See [changelogs/0.9.x](./changelogs/0.9.x.md)

## 0.8.x

See [changelogs/0.8.x](./changelogs/0.8.x.md)

## 0.7.x

See [changelogs/0.7.x](./changelogs/0.7.x.md)

## 0.6.x

See [changelogs/0.6.x](./changelogs/0.6.x.md)

## 0.5.x

See [changelogs/0.5.x](./changelogs/0.5.x.md)

## 0.4.x

See [changelogs/0.4.x](./changelogs/0.4.x.md)

## 0.3.x

See [changelogs/0.3.x](./changelogs/0.3.x.md)

## 0.2.x

See [changelogs/0.2.x](./changelogs/0.2.x.md)

## 0.1.x

See [changelogs/0.1.x](./changelogs/0.1.x.md)
