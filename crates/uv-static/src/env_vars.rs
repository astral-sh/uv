//! Environment variables used or supported by uv.
//! Used to generate `docs/reference/environment.md`.
use uv_macros::{attr_added_in, attr_env_var_pattern, attr_hidden, attribute_env_vars_metadata};

/// Declares all environment variable used throughout `uv` and its crates.
pub struct EnvVars;

#[attribute_env_vars_metadata]
impl EnvVars {
    /// The path to the binary that was used to invoke uv.
    ///
    /// This is propagated to all subprocesses spawned by uv.
    ///
    /// If the executable was invoked through a symbolic link, some platforms will return the path
    /// of the symbolic link and other platforms will return the path of the symbolic link’s target.
    ///
    /// See <https://doc.rust-lang.org/std/env/fn.current_exe.html#security> for security
    /// considerations.
    #[attr_added_in("0.6.0")]
    pub const UV: &'static str = "UV";

    /// The path to the Ruff binary used by `uv format`.
    #[attr_added_in("0.11.22")]
    pub const RUFF: &'static str = "RUFF";

    /// The path to the ty binary used by `uv check`.
    #[attr_added_in("0.11.22")]
    pub const TY: &'static str = "TY";

    /// Equivalent to the `--offline` command-line argument. If set, uv will disable network access.
    #[attr_added_in("0.5.9")]
    pub const UV_OFFLINE: &'static str = "UV_OFFLINE";

    /// Equivalent to the `--default-index` command-line argument. If set, uv will use
    /// this index as the default index when searching for packages.
    #[attr_added_in("0.4.23")]
    pub const UV_DEFAULT_INDEX: &'static str = "UV_DEFAULT_INDEX";

    /// Equivalent to the `--index` command-line argument. If set, uv will use this
    /// space-separated list of additional indexes when searching for packages.
    #[attr_added_in("0.4.23")]
    pub const UV_INDEX: &'static str = "UV_INDEX";

    /// A whitespace-separated list of named [proxy indexes](../concepts/indexes.md#proxy-indexes)
    /// in the form `name=URL`. For each proxy, set `UV_PROXY_INDEX_{name}_PROXY_FOR` and
    /// `UV_PROXY_INDEX_{name}_ARTIFACT_BASE_URL`.
    #[attr_added_in("0.13.13")]
    pub const UV_PROXY_INDEX: &'static str = "UV_PROXY_INDEX";

    /// If the default index is just the URL of a configured proxy, use its upstream at the
    /// same priority. This lets older clients keep using the proxy URL as their default index
    /// while uv records upstream URLs in lockfiles.
    #[attr_added_in("0.13.13")]
    pub const UV_DEFAULT_INDEX_IS_PROXY: &'static str = "UV_DEFAULT_INDEX_IS_PROXY";

    /// The upstream index name or Simple API URL for a proxy declared in `UV_PROXY_INDEX`.
    /// For a proxy named `my-mirror`, set `UV_PROXY_INDEX_MY_MIRROR_PROXY_FOR`.
    #[attr_added_in("0.13.13")]
    #[attr_env_var_pattern("UV_PROXY_INDEX_{name}_PROXY_FOR")]
    pub fn proxy_index_proxy_for(name: &str) -> String {
        format!("UV_PROXY_INDEX_{name}_PROXY_FOR")
    }

    /// The URL prefix for package downloads from a proxy declared in `UV_PROXY_INDEX`.
    /// For a proxy named `my-mirror`, set `UV_PROXY_INDEX_MY_MIRROR_ARTIFACT_BASE_URL`.
    #[attr_added_in("0.13.13")]
    #[attr_env_var_pattern("UV_PROXY_INDEX_{name}_ARTIFACT_BASE_URL")]
    pub fn proxy_index_artifact_base_url(name: &str) -> String {
        format!("UV_PROXY_INDEX_{name}_ARTIFACT_BASE_URL")
    }

    /// Sets or overrides `artifact-base-url` for a named index.
    /// For an index named `my-index`, set `UV_INDEX_MY_INDEX_ARTIFACT_BASE_URL`.
    #[attr_added_in("0.13.13")]
    #[attr_env_var_pattern("UV_INDEX_{name}_ARTIFACT_BASE_URL")]
    pub fn index_artifact_base_url(name: &str) -> String {
        format!("UV_INDEX_{name}_ARTIFACT_BASE_URL")
    }

    /// Equivalent to the `--index-url` command-line argument. If set, uv will use this
    /// URL as the default index when searching for packages.
    /// (Deprecated: use `UV_DEFAULT_INDEX` instead.)
    #[attr_added_in("0.0.5")]
    pub const UV_INDEX_URL: &'static str = "UV_INDEX_URL";

    /// Equivalent to the `--extra-index-url` command-line argument. If set, uv will
    /// use this space-separated list of URLs as additional indexes when searching for packages.
    /// (Deprecated: use `UV_INDEX` instead.)
    #[attr_added_in("0.1.3")]
    pub const UV_EXTRA_INDEX_URL: &'static str = "UV_EXTRA_INDEX_URL";

    /// Equivalent to the `--find-links` command-line argument. If set, uv will use this
    /// comma-separated list of additional locations to search for packages.
    #[attr_added_in("0.4.19")]
    pub const UV_FIND_LINKS: &'static str = "UV_FIND_LINKS";

    /// Equivalent to the `--no-sources` command-line argument. If set, uv will ignore
    /// `[tool.uv.sources]` annotations when resolving dependencies.
    #[attr_added_in("0.9.8")]
    pub const UV_NO_SOURCES: &'static str = "UV_NO_SOURCES";

    /// Equivalent to the `--cache-dir` command-line argument. If set, uv will use this
    /// directory for caching instead of the default cache directory.
    #[attr_added_in("0.0.5")]
    pub const UV_CACHE_DIR: &'static str = "UV_CACHE_DIR";

    /// The directory for storage of credentials when using a plain text backend.
    #[attr_added_in("0.8.15")]
    pub const UV_CREDENTIALS_DIR: &'static str = "UV_CREDENTIALS_DIR";

    /// Equivalent to the `--no-cache` command-line argument. If set, uv will not use the
    /// cache for any operations.
    #[attr_added_in("0.1.2")]
    pub const UV_NO_CACHE: &'static str = "UV_NO_CACHE";

    /// Equivalent to the `--resolution` command-line argument. For example, if set to
    /// `lowest-direct`, uv will install the lowest compatible versions of all direct dependencies.
    #[attr_added_in("0.1.27")]
    pub const UV_RESOLUTION: &'static str = "UV_RESOLUTION";

    /// Equivalent to the `--prerelease` command-line argument. For example, if set to
    /// `allow`, uv will allow pre-release versions for all dependencies.
    #[attr_added_in("0.1.16")]
    pub const UV_PRERELEASE: &'static str = "UV_PRERELEASE";

    /// Equivalent to the `--fork-strategy` argument. Controls version selection during universal
    /// resolution.
    #[attr_added_in("0.5.9")]
    pub const UV_FORK_STRATEGY: &'static str = "UV_FORK_STRATEGY";

    /// Equivalent to the `--system` command-line argument. If set to `true`, uv will
    /// use the first Python interpreter found in the system `PATH`.
    ///
    /// WARNING: `UV_SYSTEM_PYTHON=true` is intended for use in continuous integration (CI)
    /// or containerized environments and should be used with caution, as modifying the system
    /// Python can lead to unexpected behavior.
    #[attr_added_in("0.1.18")]
    pub const UV_SYSTEM_PYTHON: &'static str = "UV_SYSTEM_PYTHON";

    /// Equivalent to the `--python` command-line argument. If set to a path, uv will use
    /// this Python interpreter for all operations.
    #[attr_added_in("0.1.40")]
    pub const UV_PYTHON: &'static str = "UV_PYTHON";

    /// Equivalent to the `--break-system-packages` command-line argument. If set to `true`,
    /// uv will allow the installation of packages that conflict with system-installed packages.
    ///
    /// WARNING: `UV_BREAK_SYSTEM_PACKAGES=true` is intended for use in continuous integration
    /// (CI) or containerized environments and should be used with caution, as modifying the system
    /// Python can lead to unexpected behavior.
    #[attr_added_in("0.1.32")]
    pub const UV_BREAK_SYSTEM_PACKAGES: &'static str = "UV_BREAK_SYSTEM_PACKAGES";

    /// Equivalent to the `--native-tls` command-line argument. If set to `true`, uv will
    /// load TLS certificates from the platform's native certificate store instead of the
    /// bundled Mozilla root certificates.
    ///
    /// This variable is deprecated. Replace `UV_NATIVE_TLS=true` with `UV_TLS_CA_STORE=system`
    /// and `UV_NATIVE_TLS=false` with `UV_TLS_CA_STORE=bundled`.
    #[attr_added_in("0.1.19")]
    pub const UV_NATIVE_TLS: &'static str = "UV_NATIVE_TLS";

    /// Equivalent to the `--system-certs` command-line argument. If set to `true`, uv will
    /// load TLS certificates from the platform's native certificate store instead of the
    /// bundled Mozilla root certificates.
    #[attr_added_in("0.11.0")]
    pub const UV_SYSTEM_CERTS: &'static str = "UV_SYSTEM_CERTS";

    /// Equivalent to the `--tls-ca-store` command-line argument. Set to `system` to use the
    /// system store or `bundled` to use the bundled Mozilla roots. Both `webpki` and `mozilla`
    /// are aliases for `bundled`.
    ///
    /// To trust both stores, set `UV_TLS_CA_STORE=system,bundled`. Use this combination with
    /// caution, as it can restore trust in roots removed from the system store.
    ///
    /// This variable takes precedence over `UV_SYSTEM_CERTS`. Custom CA certificates specified
    /// with `SSL_CERT_FILE` or `SSL_CERT_DIR` override the selected stores.
    #[attr_added_in("0.13.17")]
    pub const UV_TLS_CA_STORE: &'static str = "UV_TLS_CA_STORE";

    /// Equivalent to the `--index-strategy` command-line argument.
    ///
    /// For example, if set to `unsafe-best-match`, uv will consider versions of a given package
    /// available across all index URLs, rather than limiting its search to the first index URL
    /// that contains the package.
    #[attr_added_in("0.1.29")]
    pub const UV_INDEX_STRATEGY: &'static str = "UV_INDEX_STRATEGY";

    /// Equivalent to the `--require-hashes` command-line argument. If set to `true`,
    /// uv will require that all dependencies have a hash specified in the requirements file.
    #[attr_added_in("0.1.34")]
    pub const UV_REQUIRE_HASHES: &'static str = "UV_REQUIRE_HASHES";

    /// Require hashes for build dependencies across project, build, tool, and pip commands.
    #[attr_added_in("0.13.0")]
    pub const UV_REQUIRE_BUILD_HASHES: &'static str = "UV_REQUIRE_BUILD_HASHES";

    /// Require wheel metadata to be fetched with HTTP range requests when separate metadata is
    /// unavailable. If set to `true`, uv will fail instead of downloading the entire wheel.
    #[attr_hidden]
    #[attr_added_in("0.12.8")]
    pub const UV_REQUIRE_METADATA_RANGE_REQUESTS: &'static str =
        "UV_REQUIRE_METADATA_RANGE_REQUESTS";

    /// Equivalent to the `--constraints` command-line argument. If set, uv will use this
    /// file as the constraints file. Uses space-separated list of files.
    #[attr_added_in("0.1.36")]
    pub const UV_CONSTRAINT: &'static str = "UV_CONSTRAINT";

    /// Equivalent to the `--build-constraints` command-line argument. If set, uv will use this file
    /// as constraints for any source distribution builds. Uses space-separated list of files.
    #[attr_added_in("0.2.34")]
    pub const UV_BUILD_CONSTRAINT: &'static str = "UV_BUILD_CONSTRAINT";

    /// Equivalent to the `--overrides` command-line argument. If set, uv will use this file
    /// as the overrides file. Uses space-separated list of files.
    #[attr_added_in("0.2.22")]
    pub const UV_OVERRIDE: &'static str = "UV_OVERRIDE";

    /// Equivalent to the `--excludes` command-line argument. If set, uv will use this
    /// as the excludes file. Uses space-separated list of files.
    #[attr_added_in("0.9.8")]
    pub const UV_EXCLUDE: &'static str = "UV_EXCLUDE";

    /// Equivalent to the `--link-mode` command-line argument. If set, uv will use this as
    /// a link mode.
    #[attr_added_in("0.1.40")]
    pub const UV_LINK_MODE: &'static str = "UV_LINK_MODE";

    /// Equivalent to the `--no-build-isolation` command-line argument. If set, uv will
    /// skip isolation when building source distributions.
    #[attr_added_in("0.1.40")]
    pub const UV_NO_BUILD_ISOLATION: &'static str = "UV_NO_BUILD_ISOLATION";

    /// Equivalent to the `--custom-compile-command` command-line argument.
    ///
    /// Used to override uv in the output header of the `requirements.txt` files generated by
    /// `uv pip compile`. Intended for use-cases in which `uv pip compile` is called from within a wrapper
    /// script, to include the name of the wrapper script in the output file.
    #[attr_added_in("0.1.23")]
    pub const UV_CUSTOM_COMPILE_COMMAND: &'static str = "UV_CUSTOM_COMPILE_COMMAND";

    /// Equivalent to the `--keyring-provider` command-line argument. If set, uv
    /// will use this value as the keyring provider.
    #[attr_added_in("0.1.19")]
    pub const UV_KEYRING_PROVIDER: &'static str = "UV_KEYRING_PROVIDER";

    /// Equivalent to the `--config-file` command-line argument. Expects a path to a
    /// local `uv.toml` file to use as the configuration file.
    #[attr_added_in("0.1.34")]
    pub const UV_CONFIG_FILE: &'static str = "UV_CONFIG_FILE";

    /// Equivalent to the `--no-config` command-line argument. If set, uv will not read
    /// any configuration files from the current directory, parent directories, or user configuration
    /// directories.
    #[attr_added_in("0.2.30")]
    pub const UV_NO_CONFIG: &'static str = "UV_NO_CONFIG";

    /// Set to `1` to make uv exit with an error on unknown settings in `uv.toml` or
    /// `[tool.uv]` in `pyproject.toml`. By default, uv warns and uses the settings it recognizes.
    #[attr_added_in("next release")]
    pub const UV_STRICT_CONFIG: &'static str = "UV_STRICT_CONFIG";

    /// If set, uv will not read system-level configuration files.
    #[attr_added_in("0.11.16")]
    pub const UV_NO_SYSTEM_CONFIG: &'static str = "UV_NO_SYSTEM_CONFIG";

    /// Equivalent to the `--isolated` command-line argument. If set, uv will avoid discovering
    /// a `pyproject.toml` or `uv.toml` file.
    #[attr_added_in("0.8.14")]
    pub const UV_ISOLATED: &'static str = "UV_ISOLATED";

    /// Equivalent to the `--exclude-newer` command-line argument. If set, uv will
    /// exclude distributions published after the specified date. Set to `false` to disable
    /// `exclude-newer`.
    #[attr_added_in("0.2.12")]
    pub const UV_EXCLUDE_NEWER: &'static str = "UV_EXCLUDE_NEWER";

    /// Whether uv should prefer system or managed Python versions.
    #[attr_added_in("0.3.2")]
    pub const UV_PYTHON_PREFERENCE: &'static str = "UV_PYTHON_PREFERENCE";

    /// Selects the architecture for Python requests that do not specify one, e.g., `x86_64`
    /// or `aarch64`. Requests that name an interpreter executable take precedence.
    #[attr_added_in("0.12.22")]
    pub const UV_PYTHON_ARCH: &'static str = "UV_PYTHON_ARCH";

    /// Require use of uv-managed Python versions.
    #[attr_added_in("0.6.8")]
    pub const UV_MANAGED_PYTHON: &'static str = "UV_MANAGED_PYTHON";

    /// Disable use of uv-managed Python versions.
    #[attr_added_in("0.6.8")]
    pub const UV_NO_MANAGED_PYTHON: &'static str = "UV_NO_MANAGED_PYTHON";

    /// Equivalent to the
    /// [`python-downloads`](../reference/settings.md#python-downloads) setting and, when disabled, the
    /// `--no-python-downloads` option. Whether uv should allow Python downloads.
    #[attr_added_in("0.3.2")]
    pub const UV_PYTHON_DOWNLOADS: &'static str = "UV_PYTHON_DOWNLOADS";

    /// Overrides the environment-determined libc on linux systems when filling in the current platform
    /// within Python version requests. Options are: `gnu`, `gnueabi`, `gnueabihf`, `musl`,
    /// `musleabi`, `musleabihf`, and `none`.
    #[attr_added_in("0.7.22")]
    pub const UV_LIBC: &'static str = "UV_LIBC";

    /// Equivalent to the `--compile-bytecode` command-line argument. If set, uv
    /// will compile Python source files to bytecode after installation.
    #[attr_added_in("0.3.3")]
    pub const UV_COMPILE_BYTECODE: &'static str = "UV_COMPILE_BYTECODE";

    /// Timeout (in seconds) for bytecode compilation.
    #[attr_added_in("0.7.22")]
    pub const UV_COMPILE_BYTECODE_TIMEOUT: &'static str = "UV_COMPILE_BYTECODE_TIMEOUT";

    /// Equivalent to the `--no-editable` command-line argument. If set, uv
    /// installs or exports any editable dependencies, including the project and any workspace
    /// members, as non-editable.
    #[attr_added_in("0.6.15")]
    pub const UV_NO_EDITABLE: &'static str = "UV_NO_EDITABLE";

    /// Equivalent to the `--dev` command-line argument. If set, uv will include
    /// development dependencies.
    #[attr_added_in("0.8.7")]
    pub const UV_DEV: &'static str = "UV_DEV";

    /// Equivalent to the `--no-dev` command-line argument. If set, uv will exclude
    /// development dependencies.
    #[attr_added_in("0.8.7")]
    pub const UV_NO_DEV: &'static str = "UV_NO_DEV";

    /// Equivalent to the `--no-group` command-line argument. If set, uv will disable
    /// the specified dependency groups for the given space-delimited list of packages.
    #[attr_added_in("0.9.8")]
    pub const UV_NO_GROUP: &'static str = "UV_NO_GROUP";

    /// Equivalent to the `--no-default-groups` command-line argument. If set, uv will
    /// not select the default dependency groups defined in `tool.uv.default-groups`.
    #[attr_added_in("0.9.9")]
    pub const UV_NO_DEFAULT_GROUPS: &'static str = "UV_NO_DEFAULT_GROUPS";

    /// Equivalent to the `--no-install-project` command-line argument. If set, uv will
    /// install the project's dependencies but not the project itself.
    #[attr_added_in("0.11.20")]
    pub const UV_NO_INSTALL_PROJECT: &'static str = "UV_NO_INSTALL_PROJECT";

    /// Equivalent to the `--no-install-workspace` command-line argument. If set, uv will
    /// install workspace dependencies but not workspace members (including the current
    /// project).
    #[attr_added_in("0.11.20")]
    pub const UV_NO_INSTALL_WORKSPACE: &'static str = "UV_NO_INSTALL_WORKSPACE";

    /// Equivalent to the `--no-install-local` command-line argument. If set, uv will skip
    /// the current project, workspace members, and any other local (path or editable)
    /// packages, installing only remote dependencies.
    #[attr_added_in("0.11.20")]
    pub const UV_NO_INSTALL_LOCAL: &'static str = "UV_NO_INSTALL_LOCAL";

    /// Equivalent to the hidden `--only-install-project` command-line argument.
    #[attr_hidden]
    #[attr_added_in("0.11.20")]
    pub const UV_ONLY_INSTALL_PROJECT: &'static str = "UV_ONLY_INSTALL_PROJECT";

    /// Equivalent to the hidden `--only-install-workspace` command-line argument.
    #[attr_hidden]
    #[attr_added_in("0.11.20")]
    pub const UV_ONLY_INSTALL_WORKSPACE: &'static str = "UV_ONLY_INSTALL_WORKSPACE";

    /// Equivalent to the hidden `--only-install-local` command-line argument.
    #[attr_hidden]
    #[attr_added_in("0.11.20")]
    pub const UV_ONLY_INSTALL_LOCAL: &'static str = "UV_ONLY_INSTALL_LOCAL";

    /// Equivalent to the `--no-binary` command-line argument. If set, uv will install
    /// all packages from source. The resolver will still use pre-built wheels to
    /// extract package metadata, if available.
    #[attr_added_in("0.5.30")]
    pub const UV_NO_BINARY: &'static str = "UV_NO_BINARY";

    /// Equivalent to the `--no-binary-package` command line argument. If set, uv will
    /// not use pre-built wheels for the given space-delimited list of packages.
    #[attr_added_in("0.5.30")]
    pub const UV_NO_BINARY_PACKAGE: &'static str = "UV_NO_BINARY_PACKAGE";

    /// Equivalent to the `--no-build` command-line argument. If set, uv will not build source
    /// distributions. First-party packages, such as projects in the workspace, will still be
    /// built.
    #[attr_added_in("0.1.40")]
    pub const UV_NO_BUILD: &'static str = "UV_NO_BUILD";

    /// Equivalent to the `--no-build-package` command line argument. If set, uv will not build
    /// source distributions for the given space-delimited list of packages. First-party packages,
    /// such as projects in the workspace, will still be built.
    #[attr_added_in("0.6.5")]
    pub const UV_NO_BUILD_PACKAGE: &'static str = "UV_NO_BUILD_PACKAGE";

    /// Equivalent to the `--no-sources-package` command line argument. If set, uv will
    /// ignore the `tool.uv.sources` table for the given space-delimited list of packages.
    #[attr_added_in("0.9.26")]
    pub const UV_NO_SOURCES_PACKAGE: &'static str = "UV_NO_SOURCES_PACKAGE";

    /// Equivalent to the `--publish-url` command-line argument. The URL of the upload
    /// endpoint of the index to use with `uv publish`.
    #[attr_added_in("0.4.16")]
    pub const UV_PUBLISH_URL: &'static str = "UV_PUBLISH_URL";

    /// Equivalent to the `--token` command-line argument in `uv publish`. If set, uv
    /// will use this token (with the username `__token__`) for publishing.
    #[attr_added_in("0.4.16")]
    pub const UV_PUBLISH_TOKEN: &'static str = "UV_PUBLISH_TOKEN";

    /// Equivalent to the `--index` command-line argument in `uv publish`. If
    /// set, uv will use the index with this name in the configuration for publishing.
    #[attr_added_in("0.5.8")]
    pub const UV_PUBLISH_INDEX: &'static str = "UV_PUBLISH_INDEX";

    /// Equivalent to the `--username` command-line argument in `uv publish`. If
    /// set, uv will use this username for publishing.
    #[attr_added_in("0.4.16")]
    pub const UV_PUBLISH_USERNAME: &'static str = "UV_PUBLISH_USERNAME";

    /// Equivalent to the `--password` command-line argument in `uv publish`. If
    /// set, uv will use this password for publishing.
    #[attr_added_in("0.4.16")]
    pub const UV_PUBLISH_PASSWORD: &'static str = "UV_PUBLISH_PASSWORD";

    /// Equivalent to the `--check-url` command-line argument in `uv publish`.
    /// Don't upload a file if it already exists on the index. The value is the URL of the index.
    #[attr_added_in("0.4.30")]
    pub const UV_PUBLISH_CHECK_URL: &'static str = "UV_PUBLISH_CHECK_URL";

    /// Equivalent to the `--attestations` command-line argument in `uv publish`.
    /// Controls when uv generates PEP 740 publish attestations.
    #[attr_added_in("0.13.14")]
    pub const UV_PUBLISH_ATTESTATIONS: &'static str = "UV_PUBLISH_ATTESTATIONS";

    /// Equivalent to the `--no-attestations` command-line argument in `uv publish`. If set,
    /// uv will skip generating and uploading attestations.
    #[attr_added_in("0.9.12")]
    pub const UV_PUBLISH_NO_ATTESTATIONS: &'static str = "UV_PUBLISH_NO_ATTESTATIONS";

    /// Equivalent to the `--no-sync` command-line argument. If set, uv will skip updating
    /// the environment.
    #[attr_added_in("0.4.18")]
    pub const UV_NO_SYNC: &'static str = "UV_NO_SYNC";

    /// Equivalent to the `--locked` command-line argument. If set, uv will assert that the
    /// `uv.lock` remains unchanged.
    #[attr_added_in("0.4.25")]
    pub const UV_LOCKED: &'static str = "UV_LOCKED";

    /// Equivalent to the `--frozen` command-line argument. If set, uv will run without
    /// updating the `uv.lock` file.
    #[attr_added_in("0.4.25")]
    pub const UV_FROZEN: &'static str = "UV_FROZEN";

    /// Equivalent to the `--preview` argument. Enables preview mode.
    #[attr_added_in("0.1.37")]
    pub const UV_PREVIEW: &'static str = "UV_PREVIEW";

    /// Equivalent to the `--preview-features` argument. Enables specific preview features.
    #[attr_added_in("0.8.4")]
    pub const UV_PREVIEW_FEATURES: &'static str = "UV_PREVIEW_FEATURES";

    /// Equivalent to the `--variants-target` argument.
    #[attr_hidden]
    pub const UV_VARIANTS_TARGET: &'static str = "UV_VARIANTS_TARGET";

    /// Equivalent to the `--token` argument for self update. A GitHub token for authentication.
    #[attr_added_in("0.4.10")]
    pub const UV_GITHUB_TOKEN: &'static str = "UV_GITHUB_TOKEN";

    /// Equivalent to the `--no-verify-hashes` argument. Disables hash verification for
    /// `requirements.txt` files.
    #[attr_added_in("0.5.3")]
    pub const UV_NO_VERIFY_HASHES: &'static str = "UV_NO_VERIFY_HASHES";

    /// Equivalent to the `--allow-insecure-host` argument.
    #[attr_added_in("0.3.5")]
    pub const UV_INSECURE_HOST: &'static str = "UV_INSECURE_HOST";

    /// Disable ZIP validation for streamed wheels and ZIP-based source distributions.
    ///
    /// WARNING: Disabling ZIP validation can expose your system to security risks by bypassing
    /// integrity checks and allowing uv to install potentially malicious ZIP files. If uv rejects
    /// a ZIP file due to failing validation, it is likely that the file is malformed; consider
    /// filing an issue with the package maintainer.
    #[attr_added_in("0.8.6")]
    pub const UV_INSECURE_NO_ZIP_VALIDATION: &'static str = "UV_INSECURE_NO_ZIP_VALIDATION";

    /// Use the legacy backend to read and write tar archives.
    /// Set to a true value (e.g., `1`) to enable this compatibility fallback.
    #[attr_added_in("0.13.0")]
    pub const UV_LEGACY_TAR_BACKEND: &'static str = "UV_LEGACY_TAR_BACKEND";

    /// Sets the maximum number of in-flight concurrent downloads that uv will
    /// perform at any given time.
    #[attr_added_in("0.1.43")]
    pub const UV_CONCURRENT_DOWNLOADS: &'static str = "UV_CONCURRENT_DOWNLOADS";

    /// Sets the maximum number of source distributions that uv will build
    /// concurrently at any given time.
    #[attr_added_in("0.1.43")]
    pub const UV_CONCURRENT_BUILDS: &'static str = "UV_CONCURRENT_BUILDS";

    /// Controls the number of threads used when installing and unzipping
    /// packages.
    #[attr_added_in("0.1.45")]
    pub const UV_CONCURRENT_INSTALLS: &'static str = "UV_CONCURRENT_INSTALLS";

    /// Controls the number of threads used to read cached HTTP responses.
    #[attr_added_in("0.11.29")]
    pub const UV_CONCURRENT_CACHE_READS: &'static str = "UV_CONCURRENT_CACHE_READS";

    /// Equivalent to the `--no-progress` command-line argument. Disables all progress output. For
    /// example, spinners and progress bars.
    #[attr_added_in("0.2.28")]
    pub const UV_NO_PROGRESS: &'static str = "UV_NO_PROGRESS";

    /// Specifies the directory where uv stores managed tools.
    #[attr_added_in("0.2.16")]
    pub const UV_TOOL_DIR: &'static str = "UV_TOOL_DIR";

    /// Specifies the "bin" directory for installing tool executables.
    #[attr_added_in("0.3.0")]
    pub const UV_TOOL_BIN_DIR: &'static str = "UV_TOOL_BIN_DIR";

    /// Equivalent to the `--bare` argument for `uv init`. If set, uv will only create a
    /// `pyproject.toml`.
    #[attr_added_in("0.10.7")]
    pub const UV_INIT_BARE: &'static str = "UV_INIT_BARE";

    /// Equivalent to the `--build-backend` argument for `uv init`. Determines the default backend
    /// to use when creating a new project.
    #[attr_added_in("0.8.2")]
    pub const UV_INIT_BUILD_BACKEND: &'static str = "UV_INIT_BUILD_BACKEND";

    /// Specifies the path to the directory to use for a project virtual environment.
    ///
    /// See the [project documentation](../concepts/projects/config.md#project-environment-path)
    /// for more details.
    #[attr_added_in("0.4.4")]
    pub const UV_PROJECT_ENVIRONMENT: &'static str = "UV_PROJECT_ENVIRONMENT";

    /// Specifies the directory to place links to installed, managed Python executables.
    #[attr_added_in("0.4.29")]
    pub const UV_PYTHON_BIN_DIR: &'static str = "UV_PYTHON_BIN_DIR";

    /// Specifies the directory for storing managed Python installations.
    #[attr_added_in("0.2.22")]
    pub const UV_PYTHON_INSTALL_DIR: &'static str = "UV_PYTHON_INSTALL_DIR";

    /// Whether to install the Python executable into the `UV_PYTHON_BIN_DIR` directory.
    #[attr_added_in("0.8.0")]
    pub const UV_PYTHON_INSTALL_BIN: &'static str = "UV_PYTHON_INSTALL_BIN";

    /// Whether to install the Python executable into the Windows registry.
    #[attr_added_in("0.8.0")]
    pub const UV_PYTHON_INSTALL_REGISTRY: &'static str = "UV_PYTHON_INSTALL_REGISTRY";

    /// Disable use of the Windows registry for Python discovery and registration.
    ///
    /// When set, uv will not discover Python interpreters from the Windows registry or Microsoft
    /// Store locations, and managed Python installations will not be registered in the Windows
    /// registry.
    #[attr_added_in("0.11.8")]
    pub const UV_PYTHON_NO_REGISTRY: &'static str = "UV_PYTHON_NO_REGISTRY";

    /// Managed Python installations information is hardcoded in the `uv` binary.
    ///
    /// This variable can be set to a local path or URL pointing to
    /// a JSON list of Python installations to override the hardcoded list.
    ///
    /// This allows customizing the URLs for downloads or using slightly older or newer versions
    /// of Python than the ones hardcoded into this build of `uv`.
    #[attr_added_in("0.6.13")]
    pub const UV_PYTHON_DOWNLOADS_JSON_URL: &'static str = "UV_PYTHON_DOWNLOADS_JSON_URL";

    /// Specifies the directory for caching the archives of managed Python installations before
    /// installation.
    #[attr_added_in("0.7.0")]
    pub const UV_PYTHON_CACHE_DIR: &'static str = "UV_PYTHON_CACHE_DIR";

    /// Managed Python installations are downloaded from the Astral
    /// [`python-build-standalone`](https://github.com/astral-sh/python-build-standalone) project.
    ///
    /// This variable can be set to a mirror URL to use a different source for Python installations.
    /// The provided URL will replace `https://github.com/astral-sh/python-build-standalone/releases/download` in, e.g.,
    /// `https://github.com/astral-sh/python-build-standalone/releases/download/20240713/cpython-3.12.4%2B20240713-aarch64-apple-darwin-install_only.tar.gz`.
    /// Distributions can be read from a local directory by using the `file://` URL scheme.
    ///
    /// This more-specific mirror takes precedence over
    /// [`UV_ASTRAL_MIRROR_URL`](Self::UV_ASTRAL_MIRROR_URL) for CPython downloads.
    #[attr_added_in("0.2.35")]
    pub const UV_PYTHON_INSTALL_MIRROR: &'static str = "UV_PYTHON_INSTALL_MIRROR";

    /// Managed PyPy installations are downloaded from [python.org](https://downloads.python.org/).
    ///
    /// This variable can be set to a mirror URL to use a
    /// different source for PyPy installations. The provided URL will replace
    /// `https://downloads.python.org/pypy` in, e.g.,
    /// `https://downloads.python.org/pypy/pypy3.8-v7.3.7-osx64.tar.bz2`.
    /// Distributions can be read from a local directory by using the `file://` URL scheme.
    #[attr_added_in("0.2.35")]
    pub const UV_PYPY_INSTALL_MIRROR: &'static str = "UV_PYPY_INSTALL_MIRROR";

    /// Managed GraalPy installations are downloaded from [GitHub](https://github.com/oracle/graalpython/releases).
    ///
    /// This variable can be set to a mirror URL to use a different source for GraalPy installations.
    /// The provided URL will replace `https://github.com/oracle/graalpython/releases/download` in, e.g.,
    /// `https://github.com/oracle/graalpython/releases/download/graal-24.2.2/graalpy-24.2.2-macos-aarch64.tar.gz`.
    /// Distributions can be read from a local directory by using the `file://` URL scheme.
    #[attr_added_in("0.12.24")]
    pub const UV_GRAALPY_INSTALL_MIRROR: &'static str = "UV_GRAALPY_INSTALL_MIRROR";

    /// Managed Pyodide installations are downloaded from [GitHub](https://github.com/pyodide/pyodide/releases).
    ///
    /// This variable can be set to a mirror URL to use a different source for Pyodide installations.
    /// The provided URL will replace `https://github.com/pyodide/pyodide/releases/download` in, e.g.,
    /// `https://github.com/pyodide/pyodide/releases/download/0.29.5/xbuildenv-0.29.5.tar.gz`.
    /// Distributions can be read from a local directory by using the `file://` URL scheme.
    #[attr_added_in("0.12.24")]
    pub const UV_PYODIDE_INSTALL_MIRROR: &'static str = "UV_PYODIDE_INSTALL_MIRROR";

    /// Replaces the `https://releases.astral.sh` base URL for all Astral-mirrored
    /// metadata and artifact downloads.
    ///
    /// When set, uv uses only the configured mirror URL and does not fall back to
    /// GitHub or raw GitHub. Path components in the URL are preserved: only
    /// trailing slashes are trimmed before appending the normal path suffix
    /// (e.g., `/github/versions/main/v1/uv.ndjson`).
    ///
    /// This is useful for proxy repositories (e.g., Artifactory, Nexus) that
    /// mirror `releases.astral.sh`.
    ///
    /// More-specific sources take precedence:
    /// [`UV_PYTHON_INSTALL_MIRROR`](Self::UV_PYTHON_INSTALL_MIRROR) and
    /// `python-install-mirror` override this variable for CPython downloads, while
    /// [`UV_INSTALLER_GITHUB_BASE_URL`](Self::UV_INSTALLER_GITHUB_BASE_URL) and
    /// [`UV_INSTALLER_GHE_BASE_URL`](Self::UV_INSTALLER_GHE_BASE_URL) override this
    /// variable for `uv self update`.
    #[attr_added_in("0.11.14")]
    pub(crate) const UV_ASTRAL_MIRROR_URL: &'static str = "UV_ASTRAL_MIRROR_URL";

    /// Pin managed CPython versions to a specific build version.
    ///
    /// For CPython, this should be the build date (e.g., "20250814").
    #[attr_added_in("0.8.14")]
    pub const UV_PYTHON_CPYTHON_BUILD: &'static str = "UV_PYTHON_CPYTHON_BUILD";

    /// Pin managed PyPy versions to a specific build version.
    ///
    /// For PyPy, this should be the PyPy version (e.g., "7.3.20").
    #[attr_added_in("0.8.14")]
    pub const UV_PYTHON_PYPY_BUILD: &'static str = "UV_PYTHON_PYPY_BUILD";

    /// Pin managed GraalPy versions to a specific build version.
    ///
    /// For GraalPy, this should be the GraalPy version (e.g., "24.2.2").
    #[attr_added_in("0.8.14")]
    pub const UV_PYTHON_GRAALPY_BUILD: &'static str = "UV_PYTHON_GRAALPY_BUILD";

    /// Pin managed Pyodide versions to a specific build version.
    ///
    /// For Pyodide, this should be the Pyodide version (e.g., "0.28.1").
    #[attr_added_in("0.8.14")]
    pub const UV_PYTHON_PYODIDE_BUILD: &'static str = "UV_PYTHON_PYODIDE_BUILD";

    /// Equivalent to the `--clear` command-line argument. If set, uv will remove any
    /// existing files or directories at the target path.
    #[attr_added_in("0.8.0")]
    pub const UV_VENV_CLEAR: &'static str = "UV_VENV_CLEAR";

    /// Equivalent to the `--relocatable` command-line argument. If set, the virtual
    /// environment will be relocatable.
    #[attr_added_in("0.10.8")]
    pub const UV_VENV_RELOCATABLE: &'static str = "UV_VENV_RELOCATABLE";

    /// Install seed packages (one or more of: `pip`, `setuptools`, and `wheel`) into the virtual environment
    /// created by `uv venv`.
    ///
    /// Note that `setuptools` and `wheel` are not included in Python 3.12+ environments.
    #[attr_added_in("0.5.21")]
    pub const UV_VENV_SEED: &'static str = "UV_VENV_SEED";

    /// Used to override `PATH` for Python executable discovery.
    ///
    /// When set, uv will search for Python interpreters in the directories specified by this
    /// variable instead of `PATH`.
    #[attr_added_in("0.11.8")]
    pub const UV_PYTHON_SEARCH_PATH: &'static str = "UV_PYTHON_SEARCH_PATH";

    /// Include resolver and installer output related to environment modifications.
    #[attr_hidden]
    #[attr_added_in("0.2.32")]
    pub const UV_SHOW_RESOLUTION: &'static str = "UV_SHOW_RESOLUTION";

    /// Use to update the json schema files.
    #[attr_hidden]
    #[attr_added_in("0.1.34")]
    pub const UV_UPDATE_SCHEMA: &'static str = "UV_UPDATE_SCHEMA";

    /// Use to disable line wrapping for diagnostics.
    #[attr_added_in("0.0.5")]
    pub const UV_NO_WRAP: &'static str = "UV_NO_WRAP";

    /// Set to `1` to enable the automatic malware check that runs after `uv sync`.
    ///
    /// When enabled, uv performs a lightweight check against the OSV database for known
    /// malware advisories after every lockfile sync. Set this variable to `0` to opt out.
    #[attr_added_in("0.11.16")]
    pub const UV_MALWARE_CHECK: &'static str = "UV_MALWARE_CHECK";

    /// Override the vulnerability service URL for the automatic malware check.
    ///
    /// Defaults to the OSV API endpoint (`https://api.osv.dev/`).
    #[attr_added_in("0.11.16")]
    pub const UV_MALWARE_CHECK_URL: &'static str = "UV_MALWARE_CHECK_URL";

    /// Provides the HTTP Basic authentication username for a named index.
    ///
    /// The `name` parameter is the name of the index. For example, given an index named `foo`,
    /// the environment variable key would be `UV_INDEX_FOO_USERNAME`.
    #[attr_added_in("0.4.23")]
    #[attr_env_var_pattern("UV_INDEX_{name}_USERNAME")]
    pub fn index_username(name: &str) -> String {
        format!("UV_INDEX_{name}_USERNAME")
    }

    /// Provides the HTTP Basic authentication password for a named index.
    ///
    /// The `name` parameter is the name of the index. For example, given an index named `foo`,
    /// the environment variable key would be `UV_INDEX_FOO_PASSWORD`.
    #[attr_added_in("0.4.23")]
    #[attr_env_var_pattern("UV_INDEX_{name}_PASSWORD")]
    pub fn index_password(name: &str) -> String {
        format!("UV_INDEX_{name}_PASSWORD")
    }

    /// Used to set the uv commit hash at build time via `build.rs`.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const UV_COMMIT_HASH: &'static str = "UV_COMMIT_HASH";

    /// Used to set the uv commit short hash at build time via `build.rs`.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const UV_COMMIT_SHORT_HASH: &'static str = "UV_COMMIT_SHORT_HASH";

    /// Used to set the uv commit date at build time via `build.rs`.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const UV_COMMIT_DATE: &'static str = "UV_COMMIT_DATE";

    /// Used to set the uv tag at build time via `build.rs`.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const UV_LAST_TAG: &'static str = "UV_LAST_TAG";

    /// Used to set the uv tag distance from head at build time via `build.rs`.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const UV_LAST_TAG_DISTANCE: &'static str = "UV_LAST_TAG_DISTANCE";

    /// Used to set the spawning/parent interpreter when using --system in the test suite.
    #[attr_hidden]
    #[attr_added_in("0.2.0")]
    pub const UV_INTERNAL__PARENT_INTERPRETER: &'static str = "UV_INTERNAL__PARENT_INTERPRETER";

    /// Used to identify the source tree when invoking PEP 517 build hooks.
    #[attr_hidden]
    #[attr_added_in("0.11.22")]
    pub const UV_INTERNAL__BUILD_DIR: &'static str = "UV_INTERNAL__BUILD_DIR";

    /// Set to `1` to include Git metadata in development builds.
    /// Release builds include Git metadata by default.
    #[attr_hidden]
    #[attr_added_in("0.12.16")]
    pub const UV_INTERNAL__BUILD_GIT_INFO: &'static str = "UV_INTERNAL__BUILD_GIT_INFO";

    /// Used to force showing the derivation tree during resolver error reporting.
    #[attr_hidden]
    #[attr_added_in("0.3.0")]
    pub const UV_INTERNAL__SHOW_DERIVATION_TREE: &'static str = "UV_INTERNAL__SHOW_DERIVATION_TREE";

    /// Used to set a temporary directory for some tests.
    #[attr_hidden]
    #[attr_added_in("0.3.4")]
    pub const UV_INTERNAL__TEST_DIR: &'static str = "UV_INTERNAL__TEST_DIR";

    /// Configure `RUST_LOG` for commands spawned by the test suite.
    #[attr_hidden]
    #[attr_added_in("0.12.18")]
    pub const UV_INTERNAL__TEST_RUST_LOG: &'static str = "UV_INTERNAL__TEST_RUST_LOG";

    /// Path to a directory on a filesystem that supports copy-on-write, e.g., btrfs or APFS.
    ///
    /// When populated, uv will run additional tests that require this functionality.
    #[attr_hidden]
    #[attr_added_in("0.10.5")]
    pub const UV_INTERNAL__TEST_COW_FS: &'static str = "UV_INTERNAL__TEST_COW_FS";

    /// Path to a directory on a filesystem that does **not** support copy-on-write.
    ///
    /// When populated, uv will run additional tests that verify fallback behavior
    /// when copy-on-write is unavailable.
    #[attr_hidden]
    #[attr_added_in("0.10.5")]
    pub const UV_INTERNAL__TEST_NOCOW_FS: &'static str = "UV_INTERNAL__TEST_NOCOW_FS";

    /// Path to a directory on an alternative filesystem for testing.
    ///
    /// This filesystem must be a different device than the default for the test suite.
    ///
    /// When populated, uv will run additional tests that cover cross-filesystem linking.
    #[attr_hidden]
    #[attr_added_in("0.10.5")]
    pub const UV_INTERNAL__TEST_ALT_FS: &'static str = "UV_INTERNAL__TEST_ALT_FS";

    /// Network path to a directory on an SMB filesystem for testing.
    ///
    /// When populated, uv will run additional tests that cover SMB-specific filesystem behavior.
    #[attr_hidden]
    #[attr_added_in("0.11.16")]
    pub const UV_INTERNAL__TEST_SMB_FS: &'static str = "UV_INTERNAL__TEST_SMB_FS";

    /// Path to a directory on a filesystem with a low hardlink limit (e.g., minix with ~250).
    ///
    /// When populated, uv will run additional tests that exercise EMLINK recovery.
    #[attr_hidden]
    #[attr_added_in("0.10.9")]
    pub const UV_INTERNAL__TEST_LOWLINKS_FS: &'static str = "UV_INTERNAL__TEST_LOWLINKS_FS";

    /// Used to force treating an interpreter as "managed" during tests.
    #[attr_hidden]
    #[attr_added_in("0.8.0")]
    pub const UV_INTERNAL__TEST_PYTHON_MANAGED: &'static str = "UV_INTERNAL__TEST_PYTHON_MANAGED";

    /// Used to force ignoring Git LFS commands as `git-lfs` detection cannot be overridden via PATH.
    #[attr_hidden]
    #[attr_added_in("0.9.15")]
    pub const UV_INTERNAL__TEST_LFS_DISABLED: &'static str = "UV_INTERNAL__TEST_LFS_DISABLED";

    /// Used to disable delay for HTTP retries in tests.
    #[attr_hidden]
    #[attr_added_in("0.12.18")]
    pub const UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY: &'static str =
        "UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY";

    /// Hide progress messages with non-deterministic order in tests.
    #[attr_hidden]
    #[attr_added_in("0.12.18")]
    pub const UV_INTERNAL__TEST_NO_CLI_PROGRESS: &'static str = "UV_INTERNAL__TEST_NO_CLI_PROGRESS";

    /// Used to mock the current timestamp for relative `--exclude-newer` times in tests.
    /// Should be set to an RFC 3339 timestamp (e.g., `2025-11-21T12:00:00Z`).
    #[attr_hidden]
    #[attr_added_in("0.12.18")]
    pub const UV_INTERNAL__TEST_CURRENT_TIMESTAMP: &'static str =
        "UV_INTERNAL__TEST_CURRENT_TIMESTAMP";

    /// When set to a timestamp, applies an `exclude-newer` filter to the versions
    /// considered available from indexes.
    ///
    /// This is used for reproducible resolver error messages. When `exclude-newer`
    /// is used, we retain information about the available versions to improve error
    /// messages. In contrast, versions published after this cutoff are considered
    /// non-existent.
    ///
    /// Should be set to an RFC 3339 timestamp (e.g., `2024-03-25T00:00:00Z`).
    #[attr_hidden]
    #[attr_added_in("0.12.18")]
    pub const UV_INTERNAL__TEST_AVAILABLE_VERSION_CUTOFF: &'static str =
        "UV_INTERNAL__TEST_AVAILABLE_VERSION_CUTOFF";

    /// Path to system-level configuration directory on Unix systems.
    #[attr_added_in("0.4.26")]
    pub const XDG_CONFIG_DIRS: &'static str = "XDG_CONFIG_DIRS";

    /// Path to system-level configuration directory on Windows systems.
    #[attr_added_in("0.4.26")]
    pub const SYSTEMDRIVE: &'static str = "SYSTEMDRIVE";

    /// Path to user-level configuration directory on Windows systems.
    #[attr_added_in("0.1.42")]
    pub const APPDATA: &'static str = "APPDATA";

    /// Path to root directory of user's profile on Windows systems.
    #[attr_added_in("0.0.5")]
    pub const USERPROFILE: &'static str = "USERPROFILE";

    /// Path to user-level configuration directory on Unix systems.
    #[attr_added_in("0.1.34")]
    pub const XDG_CONFIG_HOME: &'static str = "XDG_CONFIG_HOME";

    /// Path to cache directory on Unix systems.
    #[attr_added_in("0.1.17")]
    pub const XDG_CACHE_HOME: &'static str = "XDG_CACHE_HOME";

    /// Path to directory for storing managed Python installations and tools.
    #[attr_added_in("0.2.16")]
    pub const XDG_DATA_HOME: &'static str = "XDG_DATA_HOME";

    /// Path to directory where executables are installed.
    #[attr_added_in("0.2.16")]
    pub const XDG_BIN_HOME: &'static str = "XDG_BIN_HOME";

    /// Path to a CA certificate bundle file for TLS connections.
    ///
    /// Requires a PEM-encoded certificate file (e.g., `certs.pem`, `ca-bundle.crt`). DER-encoded
    /// files are not supported.
    ///
    /// A non-empty value overrides the default certificate source (bundled Mozilla roots or
    /// system certificates). If `SSL_CERT_DIR` is also set, uv trusts certificates from both
    /// the file and the directories.
    #[attr_added_in("0.1.14")]
    pub const SSL_CERT_FILE: &'static str = "SSL_CERT_FILE";

    /// Path to a directory containing PEM-encoded CA certificate files for TLS connections.
    ///
    /// Multiple entries are supported, separated using a platform-specific delimiter (`:` on Unix,
    /// `;` on Windows).
    ///
    /// Certificates are usually stored with `.pem`, `.crt`, or `.cer` extensions, but uv will
    /// attempt to read a certificate from any regular file in the provided `SSL_CERT_DIR`.
    ///
    /// Files that cannot be parsed as PEM certificates are ignored. uv resolves symlinks and
    /// ignores dangling symlinks.
    ///
    /// Only PEM-encoded files are supported, i.e., DER-encoded files are not supported.
    ///
    /// A non-empty value overrides the default certificate source (bundled Mozilla roots or
    /// system certificates). If `SSL_CERT_FILE` is also set, uv trusts certificates from both
    /// the file and the directories.
    #[attr_added_in("0.9.10")]
    pub const SSL_CERT_DIR: &'static str = "SSL_CERT_DIR";

    /// If set, uv will use this file for mTLS authentication.
    /// This should be a single file containing both the certificate and the private key in PEM format.
    #[attr_added_in("0.2.11")]
    pub const SSL_CLIENT_CERT: &'static str = "SSL_CLIENT_CERT";

    /// Proxy for HTTP requests.
    #[attr_added_in("0.1.38")]
    pub const HTTP_PROXY: &'static str = "HTTP_PROXY";

    /// Proxy for HTTPS requests.
    #[attr_added_in("0.1.38")]
    pub const HTTPS_PROXY: &'static str = "HTTPS_PROXY";

    /// General proxy for all network requests.
    #[attr_added_in("0.1.38")]
    pub const ALL_PROXY: &'static str = "ALL_PROXY";

    /// Comma-separated list of hostnames (e.g., `example.com`) and/or patterns (e.g., `192.168.1.0/24`) that should bypass the proxy.
    #[attr_added_in("0.1.38")]
    pub const NO_PROXY: &'static str = "NO_PROXY";

    /// Timeout (in seconds) for only upload HTTP requests. (default: 900 s)
    #[attr_added_in("0.9.1")]
    pub const UV_UPLOAD_HTTP_TIMEOUT: &'static str = "UV_UPLOAD_HTTP_TIMEOUT";

    /// Timeout (in seconds) for HTTP reads. (default: 30 s)
    #[attr_added_in("0.1.7")]
    pub const UV_HTTP_TIMEOUT: &'static str = "UV_HTTP_TIMEOUT";

    /// Timeout (in seconds) to connect to a server. (default: 10 s)
    ///
    /// If `UV_HTTP_TIMEOUT` is lower than this value, `UV_HTTP_TIMEOUT` will be used instead.
    #[attr_added_in("0.10.0")]
    pub const UV_HTTP_CONNECT_TIMEOUT: &'static str = "UV_HTTP_CONNECT_TIMEOUT";

    /// The number of retries for HTTP requests. (default: 3)
    #[attr_added_in("0.7.21")]
    pub const UV_HTTP_RETRIES: &'static str = "UV_HTTP_RETRIES";

    /// Timeout (in seconds) for HTTP requests. Equivalent to `UV_HTTP_TIMEOUT`.
    #[attr_added_in("0.1.6")]
    pub const UV_REQUEST_TIMEOUT: &'static str = "UV_REQUEST_TIMEOUT";

    /// Timeout (in seconds) for HTTP requests. Equivalent to `UV_HTTP_TIMEOUT`.
    #[attr_added_in("0.1.7")]
    pub const HTTP_TIMEOUT: &'static str = "HTTP_TIMEOUT";

    /// The validation modes to use when run with `--compile`.
    ///
    /// See [`PycInvalidationMode`](https://docs.python.org/3/library/py_compile.html#py_compile.PycInvalidationMode).
    #[attr_added_in("0.1.7")]
    pub const PYC_INVALIDATION_MODE: &'static str = "PYC_INVALIDATION_MODE";

    /// Used to detect an activated virtual environment.
    #[attr_added_in("0.0.5")]
    pub const VIRTUAL_ENV: &'static str = "VIRTUAL_ENV";

    /// Used to detect the path of an active Conda environment.
    #[attr_added_in("0.0.5")]
    pub const CONDA_PREFIX: &'static str = "CONDA_PREFIX";

    /// Used to determine the name of the active Conda environment.
    #[attr_added_in("0.5.0")]
    pub const CONDA_DEFAULT_ENV: &'static str = "CONDA_DEFAULT_ENV";

    /// Used to determine the root install path of Conda.
    #[attr_added_in("0.8.18")]
    pub const CONDA_ROOT: &'static str = "_CONDA_ROOT";

    /// Used to determine if we're running in Dependabot.
    #[attr_added_in("0.9.11")]
    pub const DEPENDABOT: &'static str = "DEPENDABOT";

    /// If set to `1` before a virtual environment is activated, then the
    /// virtual environment name will not be prepended to the terminal prompt.
    #[attr_added_in("0.0.5")]
    pub const VIRTUAL_ENV_DISABLE_PROMPT: &'static str = "VIRTUAL_ENV_DISABLE_PROMPT";

    /// Used to detect the use of the Windows Command Prompt (as opposed to PowerShell).
    #[attr_added_in("0.1.16")]
    pub const PROMPT: &'static str = "PROMPT";

    /// Used to detect `NuShell` usage.
    #[attr_added_in("0.1.16")]
    pub const NU_VERSION: &'static str = "NU_VERSION";

    /// Used to detect Fish shell usage.
    #[attr_added_in("0.1.28")]
    pub const FISH_VERSION: &'static str = "FISH_VERSION";

    /// Used to detect Bash shell usage.
    #[attr_added_in("0.1.28")]
    pub const BASH_VERSION: &'static str = "BASH_VERSION";

    /// Used to detect Zsh shell usage.
    #[attr_added_in("0.1.28")]
    pub const ZSH_VERSION: &'static str = "ZSH_VERSION";

    /// Used to determine which `.zshenv` to use when Zsh is being used.
    #[attr_added_in("0.2.25")]
    pub const ZDOTDIR: &'static str = "ZDOTDIR";

    /// Used to detect Ksh shell usage.
    #[attr_added_in("0.2.33")]
    pub const KSH_VERSION: &'static str = "KSH_VERSION";

    /// Used to detect PowerShell usage (set by PowerShell on all platforms).
    #[attr_added_in("0.10.0")]
    pub const PS_MODULE_PATH: &'static str = "PSModulePath";

    /// Used with `--python-platform macos` and related variants to set the
    /// deployment target (i.e., the minimum supported macOS version).
    ///
    /// Defaults to `13.0`, the least-recent non-EOL macOS version at time of writing.
    #[attr_added_in("0.1.42")]
    pub const MACOSX_DEPLOYMENT_TARGET: &'static str = "MACOSX_DEPLOYMENT_TARGET";

    /// Used with `--python-platform arm64-apple-ios` and related variants to set the
    /// deployment target (i.e., the minimum supported iOS version).
    ///
    /// Defaults to `13.0`.
    #[attr_added_in("0.8.16")]
    pub const IPHONEOS_DEPLOYMENT_TARGET: &'static str = "IPHONEOS_DEPLOYMENT_TARGET";

    /// Used with `--python-platform aarch64-linux-android` and related variants to set the
    /// Android API level. (i.e., the minimum supported Android API level).
    ///
    /// Defaults to `24`.
    #[attr_added_in("0.8.16")]
    pub const ANDROID_API_LEVEL: &'static str = "ANDROID_API_LEVEL";

    /// Disables colored output (takes precedence over `FORCE_COLOR`).
    ///
    /// See [no-color.org](https://no-color.org).
    #[attr_added_in("0.2.7")]
    pub const NO_COLOR: &'static str = "NO_COLOR";

    /// Forces colored output regardless of terminal support.
    ///
    /// See [force-color.org](https://force-color.org).
    #[attr_added_in("0.2.7")]
    pub const FORCE_COLOR: &'static str = "FORCE_COLOR";

    /// Use to control color via `anstyle`.
    #[attr_added_in("0.1.32")]
    pub const CLICOLOR_FORCE: &'static str = "CLICOLOR_FORCE";

    /// The standard `PATH` env var.
    #[attr_added_in("0.0.5")]
    pub const PATH: &'static str = "PATH";

    /// The standard `HOME` env var.
    #[attr_added_in("0.0.5")]
    pub const HOME: &'static str = "HOME";

    /// The standard `SHELL` posix env var.
    #[attr_added_in("0.1.16")]
    pub const SHELL: &'static str = "SHELL";

    /// The standard `PWD` posix env var.
    #[attr_added_in("0.0.5")]
    pub const PWD: &'static str = "PWD";

    /// Used to look for Microsoft Store Pythons installations.
    #[attr_added_in("0.3.3")]
    pub const LOCALAPPDATA: &'static str = "LOCALAPPDATA";

    /// Path to the `.git` directory. Ignored by `uv` when performing fetch.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const GIT_DIR: &'static str = "GIT_DIR";

    /// Path to the git working tree. Ignored by `uv` when performing fetch.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const GIT_WORK_TREE: &'static str = "GIT_WORK_TREE";

    /// Path to the index file for staged changes. Ignored by `uv` when performing fetch.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const GIT_INDEX_FILE: &'static str = "GIT_INDEX_FILE";

    /// Path to where git object files are located. Ignored by `uv` when performing fetch.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const GIT_OBJECT_DIRECTORY: &'static str = "GIT_OBJECT_DIRECTORY";

    /// Alternate locations for git objects. Ignored by `uv` when performing fetch.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const GIT_ALTERNATE_OBJECT_DIRECTORIES: &'static str = "GIT_ALTERNATE_OBJECT_DIRECTORIES";

    /// Disables SSL verification for git operations.
    #[attr_hidden]
    #[attr_added_in("0.5.28")]
    pub const GIT_SSL_NO_VERIFY: &'static str = "GIT_SSL_NO_VERIFY";

    /// Sets allowed protocols for git operations.
    ///
    /// When uv is in "offline" mode, only the "file" protocol is allowed.
    #[attr_hidden]
    #[attr_added_in("0.6.13")]
    pub const GIT_ALLOW_PROTOCOL: &'static str = "GIT_ALLOW_PROTOCOL";

    /// Sets the SSH command used when Git tries to establish a connection using SSH.
    #[attr_hidden]
    #[attr_added_in("0.7.11")]
    pub const GIT_SSH_COMMAND: &'static str = "GIT_SSH_COMMAND";

    /// Disable interactive git prompts in terminals, e.g., for credentials. Does not disable
    /// GUI prompts.
    #[attr_hidden]
    #[attr_added_in("0.6.4")]
    pub const GIT_TERMINAL_PROMPT: &'static str = "GIT_TERMINAL_PROMPT";

    /// Skip Smudge LFS Filter.
    #[attr_hidden]
    #[attr_added_in("0.9.15")]
    pub const GIT_LFS_SKIP_SMUDGE: &'static str = "GIT_LFS_SKIP_SMUDGE";

    /// Used in tests to set the user global git config location.
    #[attr_hidden]
    #[attr_added_in("0.9.15")]
    pub const GIT_CONFIG_GLOBAL: &'static str = "GIT_CONFIG_GLOBAL";

    /// Used in tests for better git isolation.
    ///
    /// For example, we run some tests in ~/.local/share/uv/tests.
    /// And if the user's `$HOME` directory is a git repository,
    /// this will change the behavior of some tests. Setting
    /// `GIT_CEILING_DIRECTORIES=/home/andrew/.local/share/uv/tests` will
    /// prevent git from crawling up the directory tree past that point to find
    /// parent git repositories.
    #[attr_hidden]
    #[attr_added_in("0.4.29")]
    pub const GIT_CEILING_DIRECTORIES: &'static str = "GIT_CEILING_DIRECTORIES";

    /// Cleared for uv's git invocations to ensure git behaves correctly in
    /// spite of an odd environment.
    #[attr_hidden]
    #[attr_added_in("0.11.8")]
    pub const GIT_COMMON_DIR: &'static str = "GIT_COMMON_DIR";

    /// Indicates that the current process is running in GitHub Actions.
    ///
    /// `uv publish` may attempt trusted publishing flows when set
    /// to `true`.
    #[attr_added_in("0.4.16")]
    pub const GITHUB_ACTIONS: &'static str = "GITHUB_ACTIONS";

    /// Indicates that the current process is running in GitLab CI.
    ///
    /// `uv publish` may attempt trusted publishing flows when set
    /// to `true`.
    #[attr_added_in("0.8.18")]
    pub const GITLAB_CI: &'static str = "GITLAB_CI";

    /// Used for testing GitLab CI trusted publishing.
    #[attr_hidden]
    #[attr_added_in("0.8.18")]
    pub const PYPI_ID_TOKEN: &'static str = "PYPI_ID_TOKEN";

    /// The GitLab CI ID token with audience `sigstore` for signing publish attestations.
    #[attr_hidden]
    #[attr_added_in("0.13.14")]
    pub const SIGSTORE_ID_TOKEN: &'static str = "SIGSTORE_ID_TOKEN";

    /// Used for testing GitLab CI trusted publishing.
    #[attr_hidden]
    #[attr_added_in("0.8.18")]
    pub const TESTPYPI_ID_TOKEN: &'static str = "TESTPYPI_ID_TOKEN";

    /// Sets the encoding for standard I/O streams (e.g., PYTHONIOENCODING=utf-8).
    #[attr_hidden]
    #[attr_added_in("0.4.18")]
    pub const PYTHONIOENCODING: &'static str = "PYTHONIOENCODING";

    /// Forces unbuffered I/O streams, equivalent to `-u` in Python.
    #[attr_hidden]
    #[attr_added_in("0.1.15")]
    pub const PYTHONUNBUFFERED: &'static str = "PYTHONUNBUFFERED";

    /// Enables UTF-8 mode for Python, equivalent to `-X utf8`.
    #[attr_hidden]
    #[attr_added_in("0.4.19")]
    pub const PYTHONUTF8: &'static str = "PYTHONUTF8";

    /// Adds directories to Python module search path (e.g., `PYTHONPATH=/path/to/modules`).
    #[attr_added_in("0.1.22")]
    pub const PYTHONPATH: &'static str = "PYTHONPATH";

    /// Used to set the location of Python stdlib when using trampolines.
    #[attr_hidden]
    #[attr_added_in("0.7.13")]
    pub const PYTHONHOME: &'static str = "PYTHONHOME";

    /// Overrides the executable Python uses to determine its environment.
    #[attr_hidden]
    #[attr_added_in("0.12.4")]
    pub const PYTHONEXECUTABLE: &'static str = "PYTHONEXECUTABLE";

    /// Used to correctly detect virtual environments when using trampolines.
    #[attr_hidden]
    #[attr_added_in("0.7.13")]
    pub const PYVENV_LAUNCHER: &'static str = "__PYVENV_LAUNCHER__";

    /// Used in tests to enforce a consistent locale setting.
    #[attr_hidden]
    #[attr_added_in("0.4.28")]
    pub const LC_ALL: &'static str = "LC_ALL";

    /// Typically set by CI runners, used to detect a CI runner.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const CI: &'static str = "CI";

    /// Azure DevOps build identifier, used to detect CI environments.
    #[attr_hidden]
    #[attr_added_in("0.1.22")]
    pub const BUILD_BUILDID: &'static str = "BUILD_BUILDID";

    /// Generic build identifier, used to detect CI environments.
    #[attr_hidden]
    #[attr_added_in("0.1.22")]
    pub const BUILD_ID: &'static str = "BUILD_ID";

    /// Pip environment variable to indicate CI environment.
    #[attr_hidden]
    #[attr_added_in("0.1.22")]
    pub const PIP_IS_CI: &'static str = "PIP_IS_CI";

    /// Use to set the .netrc file location.
    #[attr_added_in("0.1.16")]
    pub const NETRC: &'static str = "NETRC";

    /// The standard `PAGER` posix env var. Used by `uv` to configure the appropriate pager.
    #[attr_added_in("0.4.18")]
    pub const PAGER: &'static str = "PAGER";

    /// Used to detect when running inside a Jupyter notebook.
    #[attr_added_in("0.2.6")]
    pub const JPY_SESSION_NAME: &'static str = "JPY_SESSION_NAME";

    /// Use to create the tracing root directory via the `tracing-durations-export` feature.
    #[attr_hidden]
    #[attr_added_in("0.1.32")]
    pub const TRACING_DURATIONS_TEST_ROOT: &'static str = "TRACING_DURATIONS_TEST_ROOT";

    /// Use to create the tracing durations file via the `tracing-durations-export` feature.
    #[attr_added_in("0.0.5")]
    pub const TRACING_DURATIONS_FILE: &'static str = "TRACING_DURATIONS_FILE";

    /// Used to set `RUST_HOST_TARGET` at build time via `build.rs`.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const TARGET: &'static str = "TARGET";

    /// If set, uv will use this value as the log level for its `--verbose` output. Accepts
    /// any filter compatible with the `tracing_subscriber` crate.
    ///
    /// For example:
    ///
    /// * `RUST_LOG=uv=debug` is the equivalent of adding `--verbose` to the command line
    /// * `RUST_LOG=trace` will enable trace-level logging.
    ///
    /// See the [tracing documentation](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#example-syntax)
    /// for more.
    #[attr_added_in("0.0.5")]
    pub const RUST_LOG: &'static str = "RUST_LOG";

    /// If set, it can be used to display more stack trace details when a panic occurs.
    /// This is used by uv particularly on windows to show more details during a platform exception.
    ///
    /// For example:
    ///
    /// * `RUST_BACKTRACE=1` will print a short backtrace.
    /// * `RUST_BACKTRACE=full` will print a full backtrace.
    ///
    /// See the [Rust backtrace documentation](https://doc.rust-lang.org/std/backtrace/index.html)
    /// for more.
    #[attr_added_in("0.7.22")]
    pub const RUST_BACKTRACE: &'static str = "RUST_BACKTRACE";

    /// Add additional context and structure to log messages.
    ///
    /// If logging is not enabled, e.g., with `RUST_LOG` or `-v`, this has no effect.
    #[attr_added_in("0.6.4")]
    pub const UV_LOG_CONTEXT: &'static str = "UV_LOG_CONTEXT";

    /// Use to set the stack size used by uv.
    ///
    /// The value is in bytes, and if both `UV_STACK_SIZE` are `RUST_MIN_STACK` unset, uv uses a 4MB
    /// (4194304) stack. `UV_STACK_SIZE` takes precedence over `RUST_MIN_STACK`.
    ///
    /// Unlike the normal `RUST_MIN_STACK` semantics, this can affect main thread
    /// stack size, because we actually spawn our own main2 thread to work around
    /// the fact that Windows' real main thread is only 1MB. That thread has size
    /// `max(UV_STACK_SIZE, 1MB)`.
    #[attr_added_in("0.0.5")]
    pub const UV_STACK_SIZE: &'static str = "UV_STACK_SIZE";

    /// Use to set the stack size used by uv.
    ///
    /// The value is in bytes, and if both `UV_STACK_SIZE` are `RUST_MIN_STACK` unset, uv uses a 4MB
    /// (4194304) stack. `UV_STACK_SIZE` takes precedence over `RUST_MIN_STACK`.
    ///
    /// Prefer setting `UV_STACK_SIZE`, since `RUST_MIN_STACK` also affects subprocesses, such as
    /// build backends that use Rust code.
    ///
    /// Unlike the normal `RUST_MIN_STACK` semantics, this can affect main thread
    /// stack size, because we actually spawn our own main2 thread to work around
    /// the fact that Windows' real main thread is only 1MB. That thread has size
    /// `max(RUST_MIN_STACK, 1MB)`.
    #[attr_added_in("0.5.19")]
    pub const RUST_MIN_STACK: &'static str = "RUST_MIN_STACK";

    /// The directory containing the `Cargo.toml` manifest for a package.
    #[attr_hidden]
    #[attr_added_in("0.1.11")]
    pub const CARGO_MANIFEST_DIR: &'static str = "CARGO_MANIFEST_DIR";

    /// The Cargo profile family: `debug` for profiles derived from `dev`, or `release`.
    #[attr_hidden]
    #[attr_added_in("0.12.16")]
    pub const PROFILE: &'static str = "PROFILE";

    /// Specifies the directory where Cargo stores build artifacts (target directory).
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const CARGO_TARGET_DIR: &'static str = "CARGO_TARGET_DIR";

    /// Set by cargo when compiling for Windows-like platforms.
    #[attr_hidden]
    #[attr_added_in("0.0.5")]
    pub const CARGO_CFG_WINDOWS: &'static str = "CARGO_CFG_WINDOWS";

    /// Specifies the directory where Cargo stores intermediate build artifacts.
    #[attr_hidden]
    #[attr_added_in("0.8.25")]
    pub const OUT_DIR: &'static str = "OUT_DIR";

    /// Used in tests for environment substitution testing in `requirements.in`.
    #[attr_hidden]
    #[attr_added_in("0.1.18")]
    pub const URL: &'static str = "URL";

    /// Used in tests for environment substitution testing in `requirements.in`.
    #[attr_hidden]
    #[attr_added_in("0.1.18")]
    pub const FILE_PATH: &'static str = "FILE_PATH";

    /// Used in tests for environment substitution testing in `requirements.in`.
    #[attr_hidden]
    #[attr_added_in("0.1.25")]
    pub const HATCH_PATH: &'static str = "HATCH_PATH";

    /// Used in tests for environment substitution testing in `requirements.in`.
    #[attr_hidden]
    #[attr_added_in("0.1.25")]
    pub const BLACK_PATH: &'static str = "BLACK_PATH";

    /// Used in testing Hatch's root.uri feature
    ///
    /// See: <https://hatch.pypa.io/dev/config/dependency/#local>.
    #[attr_hidden]
    #[attr_added_in("0.1.22")]
    pub const ROOT_PATH: &'static str = "ROOT_PATH";

    /// Used in testing extra build dependencies.
    #[attr_hidden]
    #[attr_added_in("0.8.5")]
    pub const EXPECTED_ANYIO_VERSION: &'static str = "EXPECTED_ANYIO_VERSION";

    /// Used to set test credentials for keyring tests.
    #[attr_hidden]
    #[attr_added_in("0.1.34")]
    pub const KEYRING_TEST_CREDENTIALS: &'static str = "KEYRING_TEST_CREDENTIALS";

    /// Used for testing named indexes in tests.
    #[attr_hidden]
    #[attr_added_in("0.5.21")]
    pub const UV_INDEX_MY_INDEX_USERNAME: &'static str = "UV_INDEX_MY_INDEX_USERNAME";

    /// Used for testing named indexes in tests.
    #[attr_hidden]
    #[attr_added_in("0.5.21")]
    pub const UV_INDEX_MY_INDEX_PASSWORD: &'static str = "UV_INDEX_MY_INDEX_PASSWORD";

    /// Used to set the GitHub fast-path url for tests.
    #[attr_hidden]
    #[attr_added_in("0.7.15")]
    pub const UV_GITHUB_FAST_PATH_URL: &'static str = "UV_GITHUB_FAST_PATH_URL";

    /// `.env` files from which to load environment variables when executing `uv run` commands.
    #[attr_added_in("0.4.30")]
    pub const UV_ENV_FILE: &'static str = "UV_ENV_FILE";

    /// Ignore `.env` files when executing `uv run` commands.
    #[attr_added_in("0.4.30")]
    pub const UV_NO_ENV_FILE: &'static str = "UV_NO_ENV_FILE";

    /// The URL from which to download uv using the standalone installer and `self update` feature,
    /// in lieu of the default GitHub URL.
    ///
    /// This more-specific installer source takes precedence over
    /// [`UV_ASTRAL_MIRROR_URL`](Self::UV_ASTRAL_MIRROR_URL) for `uv self update`.
    #[attr_added_in("0.5.0")]
    pub const UV_INSTALLER_GITHUB_BASE_URL: &'static str = "UV_INSTALLER_GITHUB_BASE_URL";

    /// The URL from which to download uv using the standalone installer and `self update` feature,
    /// in lieu of the default GitHub Enterprise URL.
    ///
    /// This more-specific installer source takes precedence over
    /// [`UV_ASTRAL_MIRROR_URL`](Self::UV_ASTRAL_MIRROR_URL) for `uv self update`.
    #[attr_added_in("0.5.0")]
    pub const UV_INSTALLER_GHE_BASE_URL: &'static str = "UV_INSTALLER_GHE_BASE_URL";

    /// The directory in which to install uv using the standalone installer and `self update` feature.
    /// Defaults to `~/.local/bin`.
    #[attr_added_in("0.5.0")]
    pub const UV_INSTALL_DIR: &'static str = "UV_INSTALL_DIR";

    /// Used ephemeral environments like CI to install uv to a specific path while preventing
    /// the installer from modifying shell profiles or environment variables.
    #[attr_added_in("0.5.0")]
    pub const UV_UNMANAGED_INSTALL: &'static str = "UV_UNMANAGED_INSTALL";

    /// The URL from which to download uv using the standalone installer. By default, installs from
    /// uv's GitHub Releases. `INSTALLER_DOWNLOAD_URL` is also supported as an alias, for backwards
    /// compatibility.
    #[attr_added_in("0.8.4")]
    pub const UV_DOWNLOAD_URL: &'static str = "UV_DOWNLOAD_URL";

    /// Avoid modifying the `PATH` environment variable when installing uv using the standalone
    /// installer and `self update` feature. `INSTALLER_NO_MODIFY_PATH` is also supported as an
    /// alias, for backwards compatibility.
    #[attr_added_in("0.8.4")]
    pub const UV_NO_MODIFY_PATH: &'static str = "UV_NO_MODIFY_PATH";

    /// Skip writing `uv` installer metadata files (e.g., `INSTALLER`, `REQUESTED`, and `direct_url.json`) to site-packages `.dist-info` directories.
    #[attr_added_in("0.5.7")]
    pub const UV_NO_INSTALLER_METADATA: &'static str = "UV_NO_INSTALLER_METADATA";

    /// Enables fetching files stored in Git LFS when installing a package from a Git repository.
    #[attr_added_in("0.5.19")]
    pub const UV_GIT_LFS: &'static str = "UV_GIT_LFS";

    /// Sets the soft open-file descriptor limit for commands executed by `uv run`.
    ///
    /// The limit is applied after uv prepares the environment and immediately before the command
    /// is spawned. The hard open-file descriptor limit remains unchanged. If the limit cannot be
    /// applied, uv exits with an error without running the command. Only supported on Unix.
    #[attr_added_in("0.12.3")]
    pub const UV_RUN_RLIMIT_NOFILE: &'static str = "UV_RUN_RLIMIT_NOFILE";

    /// Number of times that `uv run` has been recursively invoked. Used to guard against infinite
    /// recursion, e.g., when `uv run` is used in a script shebang.
    #[attr_hidden]
    #[attr_added_in("0.5.31")]
    pub const UV_RUN_RECURSION_DEPTH: &'static str = "UV_RUN_RECURSION_DEPTH";

    /// Number of times that `uv run` will allow recursive invocations, before exiting with an
    /// error.
    #[attr_hidden]
    #[attr_added_in("0.5.31")]
    pub const UV_RUN_MAX_RECURSION_DEPTH: &'static str = "UV_RUN_MAX_RECURSION_DEPTH";

    /// Overrides terminal width used for wrapping. This variable is not read by uv directly.
    ///
    /// This is a quasi-standard variable, described, e.g., in `ncurses(3x)`.
    #[attr_added_in("0.6.2")]
    pub const COLUMNS: &'static str = "COLUMNS";

    /// The CUDA driver version to assume when inferring the PyTorch backend (e.g., `550.144.03`).
    #[attr_hidden]
    #[attr_added_in("0.6.9")]
    pub const UV_CUDA_DRIVER_VERSION: &'static str = "UV_CUDA_DRIVER_VERSION";

    // TODO(konsti): Unhide these NVIDIA provider overrides when wheel variants leave preview.
    // TODO(konsti): Adopt clearer override names if the NVIDIA provider defines them upstream.
    /// Override the CUDA user-mode driver version for the NVIDIA wheel variant provider
    /// (e.g., `12.7`).
    #[attr_hidden]
    #[attr_added_in("0.13.6")]
    pub const NV_VARIANT_PROVIDER_FORCE_CUDA_DRIVER_VERSION: &'static str =
        "NV_VARIANT_PROVIDER_FORCE_CUDA_DRIVER_VERSION";

    /// Override the GPU compute capability for the NVIDIA wheel variant provider (e.g., `8.9`).
    #[attr_hidden]
    #[attr_added_in("0.13.6")]
    pub const NV_VARIANT_PROVIDER_FORCE_SM_ARCH: &'static str = "NV_VARIANT_PROVIDER_FORCE_SM_ARCH";

    // TODO(konsti): Unhide this override once wheel variants leave preview and the upstream TPU
    // provider settles on its final name.
    /// Override TPU presence for the TPU wheel variant provider. The upstream provider treats
    /// `true`, `1`, and `yes` (case-insensitive) as present and any other value as absent.
    #[attr_hidden]
    #[attr_added_in("0.13.8")]
    pub const TPU_VARIANT_PROVIDER_FORCE_PRESENT: &'static str =
        "TPU_VARIANT_PROVIDER_FORCE_PRESENT";

    /// The AMD GPU architecture to assume when inferring the PyTorch backend (e.g., `gfx1100`).
    #[attr_hidden]
    #[attr_added_in("0.7.14")]
    pub const UV_AMD_GPU_ARCHITECTURE: &'static str = "UV_AMD_GPU_ARCHITECTURE";

    /// Equivalent to the `--torch-backend` command-line argument (e.g., `cpu`, `cu126`, or `auto`).
    #[attr_added_in("0.6.9")]
    pub const UV_TORCH_BACKEND: &'static str = "UV_TORCH_BACKEND";

    /// Equivalent to the `--project` command-line argument.
    #[attr_added_in("0.4.4")]
    pub const UV_PROJECT: &'static str = "UV_PROJECT";

    /// Equivalent to the `--no-project` command-line argument.
    #[attr_added_in("0.11.8")]
    pub const UV_NO_PROJECT: &'static str = "UV_NO_PROJECT";

    /// Equivalent to the `--directory` command-line argument. `UV_WORKING_DIRECTORY` (added in
    /// v0.9.1) is also supported for backwards compatibility.
    #[attr_added_in("0.9.14")]
    pub const UV_WORKING_DIR: &'static str = "UV_WORKING_DIR";

    /// Equivalent to the `--directory` command-line argument.
    #[attr_hidden]
    #[attr_added_in("0.9.1")]
    pub const UV_WORKING_DIRECTORY: &'static str = "UV_WORKING_DIRECTORY";

    /// Disable GitHub-specific requests that allow uv to skip `git fetch` in some circumstances.
    #[attr_added_in("0.7.13")]
    pub const UV_NO_GITHUB_FAST_PATH: &'static str = "UV_NO_GITHUB_FAST_PATH";

    /// Authentication token for Hugging Face requests. When set, uv will use this token
    /// when making requests to `https://huggingface.co/` and any subdomains.
    #[attr_added_in("0.8.1")]
    pub const HF_TOKEN: &'static str = "HF_TOKEN";

    /// Disable Hugging Face authentication, even if `HF_TOKEN` is set.
    #[attr_added_in("0.8.1")]
    pub const UV_NO_HF_TOKEN: &'static str = "UV_NO_HF_TOKEN";

    /// The URL to treat as an S3-compatible storage endpoint. Requests to this endpoint
    /// will be signed using AWS Signature Version 4 based on the `AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY`, `AWS_PROFILE`, and `AWS_CONFIG_FILE` environment variables.
    #[attr_added_in("0.8.21")]
    pub const UV_S3_ENDPOINT_URL: &'static str = "UV_S3_ENDPOINT_URL";

    /// The URL to treat as a GCS-compatible storage endpoint. Requests to this endpoint
    /// will be signed using Google Cloud authentication based on the `GOOGLE_APPLICATION_CREDENTIALS`
    /// environment variable or Application Default Credentials.
    #[attr_added_in("0.9.26")]
    pub const UV_GCS_ENDPOINT_URL: &'static str = "UV_GCS_ENDPOINT_URL";

    /// The URL to treat as an Azure Blob Storage endpoint. Requests to this endpoint will be signed
    /// using Azure credentials from the default credential chain, including Azure CLI credentials
    /// and workload identity.
    #[attr_added_in("0.11.14")]
    pub const UV_AZURE_ENDPOINT_URL: &'static str = "UV_AZURE_ENDPOINT_URL";

    /// The pyx API key (e.g., `sk-pyx-...`).
    #[attr_added_in("0.8.15")]
    pub const PYX_API_KEY: &'static str = "PYX_API_KEY";

    /// The pyx API key, for backwards compatibility.
    #[attr_hidden]
    #[attr_added_in("0.8.15")]
    pub const UV_API_KEY: &'static str = "UV_API_KEY";

    /// The pyx authentication token (e.g., `eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9...`), as output by `uv auth token`.
    #[attr_added_in("0.8.15")]
    pub const PYX_AUTH_TOKEN: &'static str = "PYX_AUTH_TOKEN";

    /// The pyx authentication token, for backwards compatibility.
    #[attr_hidden]
    #[attr_added_in("0.8.15")]
    pub const UV_AUTH_TOKEN: &'static str = "UV_AUTH_TOKEN";

    /// The AWS region to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_REGION: &'static str = "AWS_REGION";

    /// The default AWS region to use when signing S3 requests, if `AWS_REGION` is not set.
    #[attr_added_in("0.8.21")]
    pub const AWS_DEFAULT_REGION: &'static str = "AWS_DEFAULT_REGION";

    /// The AWS access key ID to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_ACCESS_KEY_ID: &'static str = "AWS_ACCESS_KEY_ID";

    /// The AWS secret access key to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_SECRET_ACCESS_KEY: &'static str = "AWS_SECRET_ACCESS_KEY";

    /// The AWS session token to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_SESSION_TOKEN: &'static str = "AWS_SESSION_TOKEN";

    /// The AWS profile to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_PROFILE: &'static str = "AWS_PROFILE";

    /// The AWS config file to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_CONFIG_FILE: &'static str = "AWS_CONFIG_FILE";

    /// The AWS shared credentials file to use when signing S3 requests.
    #[attr_added_in("0.8.21")]
    pub const AWS_SHARED_CREDENTIALS_FILE: &'static str = "AWS_SHARED_CREDENTIALS_FILE";

    /// Avoid verifying that wheel filenames match their contents when installing wheels. This
    /// is not recommended, as wheels with inconsistent filenames should be considered invalid and
    /// corrected by the relevant package maintainers; however, this option can be used to work
    /// around invalid artifacts in rare cases.
    #[attr_added_in("0.8.23")]
    pub const UV_SKIP_WHEEL_FILENAME_CHECK: &'static str = "UV_SKIP_WHEEL_FILENAME_CHECK";

    /// Suppress output from the build backend when building source distributions, even in the event
    /// of build failures.
    #[attr_added_in("0.9.15")]
    pub const UV_HIDE_BUILD_OUTPUT: &'static str = "UV_HIDE_BUILD_OUTPUT";

    /// The time in seconds uv waits for a file lock to become available.
    ///
    /// Defaults to 300s (5 min).
    #[attr_added_in("0.9.4")]
    pub const UV_LOCK_TIMEOUT: &'static str = "UV_LOCK_TIMEOUT";
}
