use std::fmt;
use std::iter;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use clap::ValueEnum;
use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer};
use serde_ignored::Path as IgnoredPath;
use toml::de::DeTable;
use toml_writer::{TomlKeyBuilder, TomlWrite};
use tracing::info_span;
use uv_client::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT, DEFAULT_READ_TIMEOUT_UPLOAD, TlsCaStores,
};
use uv_configuration::{
    ExcludeNewerPackage, ProjectBuildBackend, RequiredVersion, RequirementsInput,
    RequirementsInputError,
};
use uv_dirs::{system_config_file, user_config_dir};
use uv_distribution_types::{
    ExcludeNewerOverride, IndexUrlError, MissingExcludeNewerOffset, Origin,
    SupportedVariantProperties,
};
use uv_flags::EnvironmentFlags;
use uv_fs::Simplified;
use uv_normalize::{GroupName, PackageName};
use uv_pep440::Version;
use uv_preview::{Preview, PreviewFeature};
use uv_python_types::PythonArchitecture;
use uv_redacted::SafeUrl;
use uv_static::{EnvVars, InvalidEnvironmentVariable, parse_boolish_environment_variable};
use uv_torch::AmdGpuArchitecture;
use uv_warnings::warn_user;

pub use crate::combine::*;
pub use crate::index_environment::{IndexSettingsError, PipIndexOptions};
pub use crate::resolved::*;
pub use crate::settings::*;

mod combine;
mod index_environment;
mod resolved;
mod settings;

/// Settings and unrecognized option names from a single configuration file.
#[derive(Debug, Clone)]
struct ParsedOptions {
    options: Options,
    unknown: Vec<UnknownSetting>,
}

/// An unrecognized key and its enclosing settings table, if any.
#[derive(Debug, Clone)]
struct UnknownSetting {
    group: Option<&'static str>,
    key: String,
}

impl UnknownSetting {
    /// Render the key as a TOML path under the given prefix.
    fn display(&self, prefix: &[&str]) -> impl fmt::Display {
        fmt::from_fn(move |formatter| {
            let mut writer = DiagnosticKeyWriter(formatter);
            let components = prefix
                .iter()
                .copied()
                .chain(self.group)
                .chain(iter::once(self.key.as_str()));
            for (index, component) in components.enumerate() {
                if index > 0 {
                    writer.key_sep()?;
                }
                let key = TomlKeyBuilder::new(component);
                writer.key(key.as_unquoted().unwrap_or_else(|| key.as_basic()))?;
            }
            Ok(())
        })
    }
}

/// Escape nonprinting Unicode that the TOML writer can include verbatim.
///
/// Quoted keys must use basic strings so TOML interprets the emitted `\u` and `\U`
/// sequences as Unicode escapes. Literal strings preserve them as text.
struct DiagnosticKeyWriter<W>(W);

impl<W: fmt::Write> fmt::Write for DiagnosticKeyWriter<W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            if !character.is_ascii() && character.escape_debug().next() != Some(character) {
                let codepoint = u32::from(character);
                if codepoint <= 0xFFFF {
                    write!(self.0, "\\u{codepoint:04X}")?;
                } else {
                    write!(self.0, "\\U{codepoint:08X}")?;
                }
            } else {
                self.0.write_char(character)?;
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for ParsedOptions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut unknown = Vec::new();
        let options =
            serde_ignored::deserialize(deserializer, Self::collect_unknown(&mut unknown))?;
        Ok(Self { options, unknown })
    }
}

impl ParsedOptions {
    fn collect_unknown(unknown: &mut Vec<UnknownSetting>) -> impl FnMut(IgnoredPath<'_>) {
        move |path| {
            // We only want to collect unknown settings, but `serde_ignored` also reports
            // settings we recognize and parse elsewhere. For example, if `[tool.uv]`
            // contains `unknown` and `sources`, we get these paths.
            //
            //     Root → Map("unknown")
            //     Root → Map("sources") → Some
            //
            // Serde skips `unknown` at the map key. We parse `sources` in `uv-workspace`,
            // so `OptionsWire` declares it as `Option<IgnoredAny>` and Serde skips the
            // value inside `Some`. Matching on `Map` lets us pick out just `unknown`.
            let IgnoredPath::Map { parent, key } = path else {
                return;
            };
            if let IgnoredPath::Root = parent {
                unknown.push(UnknownSetting { group: None, key });
            } else if let IgnoredPath::Some { parent } = parent
                && let IgnoredPath::Map {
                    parent: IgnoredPath::Root,
                    key: group,
                } = parent
            {
                let group = match group.as_str() {
                    "pip" => "pip",
                    "audit" => "audit",
                    _ => return,
                };
                unknown.push(UnknownSetting {
                    group: Some(group),
                    key,
                });
            }
        }
    }

    fn warn_unknown(&self, path: &Path, prefix: &[&str]) {
        for key in &self.unknown {
            warn_user!(
                "Ignoring unknown setting `{}` in `{}`",
                key.display(prefix),
                path.user_display().cyan()
            );
        }
    }
}

/// The [`Options`] as loaded from a configuration file on disk.
#[derive(Debug, Clone)]
pub struct FilesystemOptions(Options);

impl FilesystemOptions {
    /// Convert the [`FilesystemOptions`] into [`Options`].
    pub fn into_options(self) -> Options {
        self.0
    }

    /// Validate the configured cutoffs before command-line and environment overrides are applied.
    pub fn validate_exclude_newer(
        &mut self,
        preview: Preview,
    ) -> Result<(), MissingExcludeNewerOffset> {
        let require_offset = preview.is_enabled(PreviewFeature::LocalDateExcludeNewer);
        let options = &mut self.0.top_level;
        let top_level = (
            &mut options.exclude_newer,
            options.exclude_newer_package.as_deref_mut(),
        );
        let pip = self.0.pip.as_mut().map(|pip| {
            (
                &mut pip.exclude_newer,
                pip.exclude_newer_package.as_deref_mut(),
            )
        });
        let indexes = options.index.iter_mut().flatten().map(|index| {
            (
                &mut index.exclude_newer,
                Some(&mut index.exclude_newer_package),
            )
        });

        for (global, packages) in iter::once(top_level).chain(pip).chain(indexes) {
            if let Some(global) = global {
                global.validate_offset(require_offset)?;
            }
            if let Some(packages) = packages {
                for cutoff in packages.values_mut() {
                    cutoff.validate_offset(require_offset)?;
                }
            }
        }
        Ok(())
    }

    /// Resolve the [`FilesystemOptions`] relative to the given root directory.
    pub fn relative_to(self, root_dir: &Path) -> Result<Self, IndexUrlError> {
        Ok(Self(self.0.relative_to(root_dir)?))
    }
}

impl Deref for FilesystemOptions {
    type Target = Options;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl FilesystemOptions {
    /// Load the user [`FilesystemOptions`].
    pub fn user() -> Result<Option<Self>, Error> {
        let Some(dir) = user_config_dir() else {
            return Ok(None);
        };
        let root = dir.join("uv");
        let file = root.join("uv.toml");

        tracing::debug!("Searching for user configuration in: {}", file.display());
        match read_file(&file) {
            Ok(parsed) => {
                tracing::debug!("Found user configuration in: {}", file.display());
                let options = validate_uv_toml(&file, parsed)?;
                Ok(Some(Self(options.with_origin(Origin::User))))
            }
            Err(Error::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::NotADirectory
                        | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    pub fn system() -> Result<Option<Self>, Error> {
        if parse_boolish_environment_variable(EnvVars::UV_NO_SYSTEM_CONFIG)? == Some(true) {
            return Ok(None);
        }

        let Some(file) = system_config_file() else {
            return Ok(None);
        };

        tracing::debug!("Found system configuration in: {}", file.display());
        let options = validate_uv_toml(&file, read_file(&file)?)?;
        Ok(Some(Self(options.with_origin(Origin::System))))
    }

    /// Find the [`FilesystemOptions`] for the given path.
    ///
    /// The search starts at the given path and goes up the directory tree until a `uv.toml` file or
    /// `pyproject.toml` file is found.
    pub fn find(path: &Path) -> Result<Option<Self>, Error> {
        for ancestor in path.ancestors() {
            match Self::from_directory(ancestor) {
                Ok(Some(options)) => {
                    return Ok(Some(options));
                }
                Ok(None) => {
                    // Continue traversing the directory tree.
                }
                Err(Error::PyprojectToml(path, err)) => {
                    // If we see an invalid `pyproject.toml`, warn but continue.
                    warn_user!(
                        "Failed to parse `{}` during settings discovery:\n{}",
                        path.user_display().cyan(),
                        textwrap::indent(&err.to_string(), "  ")
                    );
                }
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }

    /// Load a [`FilesystemOptions`] from a directory, preferring a `uv.toml` file over a
    /// `pyproject.toml` file.
    fn from_directory(dir: &Path) -> Result<Option<Self>, Error> {
        // Read a `uv.toml` file in the current directory.
        let path = dir.join("uv.toml");
        match read_file(&path) {
            Ok(parsed) => {
                // If the directory also contains a `[tool.uv]` table in a `pyproject.toml` file,
                // warn.
                let pyproject = dir.join("pyproject.toml");
                if let Ok(content) = fs_err::read_to_string(&pyproject) {
                    let result = info_span!("toml::from_str filesystem options pyproject.toml", path = %pyproject.display())
                        .in_scope(|| toml::from_str::<PyProjectToml>(&content)).ok();
                    if let Some(masked) =
                        result.and_then(|pyproject| pyproject.tool.and_then(|tool| tool.uv))
                    {
                        warn_uv_toml_masked_fields(&masked.options);
                    }
                }

                tracing::debug!("Found workspace configuration at `{}`", path.display());
                let options = validate_uv_toml(&path, parsed)?;
                return Ok(Some(Self(options.with_origin(Origin::Project))));
            }
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        // Read a `pyproject.toml` file in the current directory.
        let path = dir.join("pyproject.toml");
        match fs_err::read_to_string(&path) {
            Ok(content) => {
                // Parse, but skip any `pyproject.toml` that doesn't have a `[tool.uv]` section.
                let pyproject =
                    info_span!("toml::from_str filesystem options pyproject.toml", path = %path.display())
                        .in_scope(|| toml::from_str::<PyProjectToml>(&content))
                        .map_err(|err| pyproject_parse_error(&path, &content, err))?;
                let Some(tool) = pyproject.tool else {
                    tracing::debug!(
                        "Skipping `pyproject.toml` in `{}` (no `[tool]` section)",
                        dir.display()
                    );
                    return Ok(None);
                };
                let Some(parsed) = tool.uv else {
                    tracing::debug!(
                        "Skipping `pyproject.toml` in `{}` (no `[tool.uv]` section)",
                        dir.display()
                    );
                    return Ok(None);
                };

                // A version mismatch takes precedence over warnings about newer settings.
                if !parsed.unknown.is_empty()
                    && let Some(err) =
                        required_version_mismatch(parsed.options.globals.required_version.clone())
                {
                    return Err(err);
                }
                parsed.warn_unknown(&path, &["tool", "uv"]);
                let options = parsed.options.relative_to(&std::path::absolute(dir)?)?;

                tracing::debug!("Found workspace configuration at `{}`", path.display());
                return Ok(Some(Self(options)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        Ok(None)
    }

    /// Load a [`FilesystemOptions`] from a `uv.toml` file.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        tracing::debug!("Reading user configuration from: {}", path.display());

        let options = validate_uv_toml(path, read_file(path)?)?;
        Ok(Self(options))
    }
}

impl From<Options> for FilesystemOptions {
    fn from(options: Options) -> Self {
        Self(options)
    }
}

/// Parse a `uv.toml` file and resolve paths relative to its directory.
fn read_file(path: &Path) -> Result<ParsedOptions, Error> {
    let content = fs_err::read_to_string(path)?;
    let mut parsed =
        info_span!("toml::from_str filesystem options uv.toml", path = %path.display())
            .in_scope(|| toml::from_str::<ParsedOptions>(&content))
            .map_err(|err| {
                check_uv_toml_required_version(
                    path,
                    &content,
                    Error::UvToml(path.to_path_buf(), Box::new(err)),
                )
            })?;
    if let Some(parent) = std::path::absolute(path)?.parent() {
        parsed.options = parsed.options.relative_to(parent)?;
    }
    Ok(parsed)
}

/// If `required_version` is set and incompatible with the running uv, return the corresponding
/// [`Error::RequiredVersion`].
fn required_version_mismatch(required_version: Option<RequiredVersion>) -> Option<Error> {
    let required_version = required_version?;
    let package_version = Version::from_str(uv_version::version())
        .expect("uv crate version to be a valid PEP 440 version");
    if required_version.contains(&package_version) {
        None
    } else {
        Some(Error::RequiredVersion {
            required_version,
            package_version,
        })
    }
}

/// Validate cutoffs independently so another invalid setting cannot mask a malformed cutoff.
fn validate_exclude_newer_syntax(options: &DeTable<'_>) -> Result<(), toml::de::Error> {
    let pip = options.get("pip").and_then(|pip| pip.get_ref().as_table());
    let indexes = options
        .get("index")
        .and_then(|value| value.get_ref().as_array())
        .into_iter()
        .flatten()
        .filter_map(|index| index.get_ref().as_table());

    for table in iter::once(options).chain(pip).chain(indexes) {
        if let Some(value) = table.get("exclude-newer") {
            ExcludeNewerOverride::deserialize(value.clone().into_deserializer())?;
        }
        if let Some(value) = table.get("exclude-newer-package") {
            ExcludeNewerPackage::deserialize(value.clone().into_deserializer())?;
        }
    }
    Ok(())
}

/// A version mismatch or invalid cutoff takes precedence over other settings errors.
fn pyproject_parse_error(path: &Path, content: &str, source: toml::de::Error) -> Error {
    let pyproject = info_span!("toml::de::DeTable::parse pyproject.toml", path = %path.display())
        .in_scope(|| DeTable::parse(content));
    if let Ok(pyproject) = pyproject
        && let Some(options) = pyproject
            .get_ref()
            .get("tool")
            .and_then(|tool| tool.get_ref().get("uv"))
            .and_then(|uv| uv.get_ref().as_table())
    {
        let required_version = options
            .get("required-version")
            .and_then(|value| RequiredVersion::deserialize(value.clone().into_deserializer()).ok());
        if let Some(err) = required_version_mismatch(required_version) {
            return err;
        }

        if let Err(mut err) = validate_exclude_newer_syntax(options) {
            err.set_input(Some(content));
            return Error::FatalPyprojectToml(path.to_path_buf(), Box::new(err));
        }
    }

    Error::PyprojectToml(path.to_path_buf(), Box::new(source))
}

/// On a `uv.toml` settings parse or schema error, check whether top-level `required-version`
/// should take precedence over that error.
fn check_uv_toml_required_version(path: &Path, content: &str, source: Error) -> Error {
    let Ok(uv_toml) = info_span!(
        "toml::from_str filesystem required-version uv.toml",
        path = %path.display()
    )
    .in_scope(|| toml::from_str::<UvRequiredVersionToml>(content)) else {
        return source;
    };
    required_version_mismatch(uv_toml.required_version).unwrap_or(source)
}

/// Validate that an [`Options`] schema is compatible with `uv.toml`.
fn validate_uv_toml(path: &Path, parsed: ParsedOptions) -> Result<Options, Error> {
    let options = &parsed.options;
    // A `required-version` mismatch takes precedence over a schema error.
    if let Some(err) = required_version_mismatch(options.globals.required_version.clone()) {
        return Err(err);
    }
    // Reject `pyproject.toml` tables even if the file has a different name.
    for field in ["project", "tool", "build-system"] {
        if parsed
            .unknown
            .iter()
            .any(|setting| setting.group.is_none() && setting.key == field)
        {
            return Err(Error::PyprojectOnlyField(path.to_path_buf(), field));
        }
    }
    let Options {
        globals: _,
        top_level: _,
        install_mirrors: _,
        publish: _,
        add: _,
        audit: _,
        pip: _,
        cache_keys: _,
        override_dependencies: _,
        exclude_dependencies: _,
        constraint_dependencies: _,
        build_constraint_dependencies: _,
        environments,
        required_environments,
        minimum_libc_version,
        conflicts,
        workspace,
        sources,
        dev_dependencies,
        default_groups,
        dependency_groups,
        managed,
        package,
        build_backend,
    } = options;
    // The `uv.toml` format is not allowed to include any of the following, which are
    // permitted by the schema since they _can_ be included in `pyproject.toml` files.
    if conflicts.is_some() {
        return Err(Error::PyprojectOnlyField(path.to_path_buf(), "conflicts"));
    }
    if workspace.is_some() {
        return Err(Error::PyprojectOnlyField(path.to_path_buf(), "workspace"));
    }
    if sources.is_some() {
        return Err(Error::PyprojectOnlyField(path.to_path_buf(), "sources"));
    }
    if dev_dependencies.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "dev-dependencies",
        ));
    }
    if default_groups.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "default-groups",
        ));
    }
    if dependency_groups.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "dependency-groups",
        ));
    }
    if managed.is_some() {
        return Err(Error::PyprojectOnlyField(path.to_path_buf(), "managed"));
    }
    if package.is_some() {
        return Err(Error::PyprojectOnlyField(path.to_path_buf(), "package"));
    }
    if build_backend.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "build-backend",
        ));
    }
    if environments.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "environments",
        ));
    }
    if required_environments.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "required-environments",
        ));
    }
    if minimum_libc_version.is_some() {
        return Err(Error::PyprojectOnlyField(
            path.to_path_buf(),
            "minimum-libc-version",
        ));
    }
    parsed.warn_unknown(path, &[]);
    Ok(parsed.options)
}

/// Validate that an [`Options`] contains no fields that `uv.toml` would mask
///
/// This is essentially the inverse of [`validate_uv_toml`].
fn warn_uv_toml_masked_fields(options: &Options) {
    let Options {
        globals:
            GlobalOptions {
                required_version,
                tls:
                    TlsOptions {
                        tls_ca_store,
                        system_certs,
                    },
                offline,
                no_cache,
                cache_dir,
                preview,
                python_preference,
                python_downloads,
                concurrent_downloads,
                concurrent_builds,
                concurrent_installs,
                allow_insecure_host,
                http_proxy,
                https_proxy,
                no_proxy,
            },
        top_level:
            ResolverInstallerSchema {
                index,
                proxy_index,
                index_url,
                extra_index_url,
                no_index,
                find_links,
                index_strategy,
                keyring_provider,
                resolution,
                prerelease,
                prerelease_package,
                fork_strategy,
                dependency_metadata,
                config_settings,
                config_settings_package,
                no_build_isolation,
                no_build_isolation_package,
                extra_build_dependencies,
                extra_build_variables,
                exclude_newer,
                exclude_newer_package,
                link_mode,
                compile_bytecode,
                no_sources,
                no_sources_package: _,
                require_build_hashes: _,
                upgrade,
                upgrade_package,
                reinstall,
                reinstall_package,
                no_build,
                no_build_package,
                no_binary,
                no_binary_package,
                torch_backend,
            },
        install_mirrors:
            PythonInstallMirrors {
                python_install_mirror,
                pypy_install_mirror,
                graalpy_install_mirror,
                pyodide_install_mirror,
                python_downloads_json_url,
            },
        publish:
            PublishOptions {
                publish_url,
                trusted_publishing,
                attestations,
                check_url,
            },
        add: AddOptions { add_bounds },
        audit: _,
        pip,
        cache_keys,
        override_dependencies,
        exclude_dependencies,
        constraint_dependencies,
        build_constraint_dependencies,
        environments: _,
        required_environments: _,
        minimum_libc_version: _,
        conflicts: _,
        workspace: _,
        sources: _,
        dev_dependencies: _,
        default_groups: _,
        dependency_groups: _,
        managed: _,
        package: _,
        build_backend: _,
    } = options;

    let mut masked_fields = vec![];

    if required_version.is_some() {
        masked_fields.push("required-version");
    }
    if tls_ca_store.is_some() {
        masked_fields.push("tls-ca-store");
    }
    if system_certs.is_some() {
        masked_fields.push("system-certs");
    }
    if offline.is_some() {
        masked_fields.push("offline");
    }
    if no_cache.is_some() {
        masked_fields.push("no-cache");
    }
    if cache_dir.is_some() {
        masked_fields.push("cache-dir");
    }
    match preview {
        Some(PreviewOption::Preview(_)) => masked_fields.push("preview"),
        Some(PreviewOption::PreviewFeatures(_)) => masked_fields.push("preview-features"),
        None => (),
    }
    if python_preference.is_some() {
        masked_fields.push("python-preference");
    }
    if python_downloads.is_some() {
        masked_fields.push("python-downloads");
    }
    if concurrent_downloads.is_some() {
        masked_fields.push("concurrent-downloads");
    }
    if concurrent_builds.is_some() {
        masked_fields.push("concurrent-builds");
    }
    if concurrent_installs.is_some() {
        masked_fields.push("concurrent-installs");
    }
    if allow_insecure_host.is_some() {
        masked_fields.push("allow-insecure-host");
    }
    if http_proxy.is_some() {
        masked_fields.push("http-proxy");
    }
    if https_proxy.is_some() {
        masked_fields.push("https-proxy");
    }
    if no_proxy.is_some() {
        masked_fields.push("no-proxy");
    }
    if index.is_some() {
        masked_fields.push("index");
    }
    if proxy_index.is_some() {
        masked_fields.push("proxy-index");
    }
    if index_url.is_some() {
        masked_fields.push("index-url");
    }
    if extra_index_url.is_some() {
        masked_fields.push("extra-index-url");
    }
    if no_index.is_some() {
        masked_fields.push("no-index");
    }
    if find_links.is_some() {
        masked_fields.push("find-links");
    }
    if index_strategy.is_some() {
        masked_fields.push("index-strategy");
    }
    if keyring_provider.is_some() {
        masked_fields.push("keyring-provider");
    }
    if resolution.is_some() {
        masked_fields.push("resolution");
    }
    if prerelease.is_some() {
        masked_fields.push("prerelease");
    }
    if prerelease_package.is_some() {
        masked_fields.push("prerelease-package");
    }
    if fork_strategy.is_some() {
        masked_fields.push("fork-strategy");
    }
    if dependency_metadata.is_some() {
        masked_fields.push("dependency-metadata");
    }
    if config_settings.is_some() {
        masked_fields.push("config-settings");
    }
    if config_settings_package.is_some() {
        masked_fields.push("config-settings-package");
    }
    if no_build_isolation.is_some() {
        masked_fields.push("no-build-isolation");
    }
    if no_build_isolation_package.is_some() {
        masked_fields.push("no-build-isolation-package");
    }
    if extra_build_dependencies.is_some() {
        masked_fields.push("extra-build-dependencies");
    }
    if extra_build_variables.is_some() {
        masked_fields.push("extra-build-variables");
    }
    if exclude_newer.is_some() {
        masked_fields.push("exclude-newer");
    }
    if exclude_newer_package.is_some() {
        masked_fields.push("exclude-newer-package");
    }
    if link_mode.is_some() {
        masked_fields.push("link-mode");
    }
    if compile_bytecode.is_some() {
        masked_fields.push("compile-bytecode");
    }
    if no_sources.is_some() {
        masked_fields.push("no-sources");
    }
    if upgrade.is_some() {
        masked_fields.push("upgrade");
    }
    if upgrade_package.is_some() {
        masked_fields.push("upgrade-package");
    }
    if reinstall.is_some() {
        masked_fields.push("reinstall");
    }
    if reinstall_package.is_some() {
        masked_fields.push("reinstall-package");
    }
    if no_build.is_some() {
        masked_fields.push("no-build");
    }
    if no_build_package.is_some() {
        masked_fields.push("no-build-package");
    }
    if no_binary.is_some() {
        masked_fields.push("no-binary");
    }
    if no_binary_package.is_some() {
        masked_fields.push("no-binary-package");
    }
    if torch_backend.is_some() {
        masked_fields.push("torch-backend");
    }
    if python_install_mirror.is_some() {
        masked_fields.push("python-install-mirror");
    }
    if pypy_install_mirror.is_some() {
        masked_fields.push("pypy-install-mirror");
    }
    if graalpy_install_mirror.is_some() {
        masked_fields.push("graalpy-install-mirror");
    }
    if pyodide_install_mirror.is_some() {
        masked_fields.push("pyodide-install-mirror");
    }
    if python_downloads_json_url.is_some() {
        masked_fields.push("python-downloads-json-url");
    }
    if publish_url.is_some() {
        masked_fields.push("publish-url");
    }
    if trusted_publishing.is_some() {
        masked_fields.push("trusted-publishing");
    }
    if attestations.is_some() {
        masked_fields.push("attestations");
    }
    if check_url.is_some() {
        masked_fields.push("check-url");
    }
    if add_bounds.is_some() {
        masked_fields.push("add-bounds");
    }
    if pip.is_some() {
        masked_fields.push("pip");
    }
    if cache_keys.is_some() {
        masked_fields.push("cache_keys");
    }
    if override_dependencies.is_some() {
        masked_fields.push("override-dependencies");
    }
    if exclude_dependencies.is_some() {
        masked_fields.push("exclude-dependencies");
    }
    if constraint_dependencies.is_some() {
        masked_fields.push("constraint-dependencies");
    }
    if build_constraint_dependencies.is_some() {
        masked_fields.push("build-constraint-dependencies");
    }
    if !masked_fields.is_empty() {
        let field_listing = masked_fields.join("\n- ");
        warn_user!(
            "Found both a `uv.toml` file and a `[tool.uv]` section in an adjacent `pyproject.toml`. The following fields from `[tool.uv]` will be ignored in favor of the `uv.toml` file:\n- {}",
            field_listing,
        );
    }
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Index(#[from] uv_distribution_types::IndexUrlError),

    #[error(transparent)]
    IndexSettings(#[from] IndexSettingsError),

    #[error("Failed to parse: {}", _0.user_display())]
    PyprojectToml(PathBuf, #[source] Box<toml::de::Error>),

    /// A `pyproject.toml` parse error that stops settings discovery.
    #[error("Failed to parse: {}", _0.user_display())]
    FatalPyprojectToml(PathBuf, #[source] Box<toml::de::Error>),

    #[error("Failed to parse: {}", _0.user_display())]
    UvToml(PathBuf, #[source] Box<toml::de::Error>),

    #[error("Failed to parse `{}`. The `{}` field is not allowed in a `uv.toml` file. `{}` is only applicable in the context of a project, and should be placed in a `pyproject.toml` file instead.", _0.user_display(), _1, _1
    )]
    PyprojectOnlyField(PathBuf, &'static str),

    #[error(
        "Required uv version `{required_version}` does not match the running version `{package_version}`"
    )]
    RequiredVersion {
        required_version: RequiredVersion,
        package_version: Version,
    },

    #[error(transparent)]
    InvalidEnvironmentVariable(#[from] InvalidEnvironmentVariable),
}

#[derive(Copy, Clone, Debug)]
pub struct Concurrency {
    pub downloads: Option<NonZeroUsize>,
    pub builds: Option<NonZeroUsize>,
    pub installs: Option<NonZeroUsize>,
    pub cache_reads: Option<NonZeroUsize>,
}

/// A boolean flag parsed from an environment variable.
///
/// Stores both the value and the environment variable name for use in error messages.
#[derive(Debug, Clone, Copy)]
pub struct EnvFlag {
    pub value: Option<bool>,
    pub env_var: &'static str,
}

impl EnvFlag {
    /// Create a new [`EnvFlag`] by parsing the given environment variable.
    fn new(env_var: &'static str) -> Result<Self, Error> {
        Ok(Self {
            value: parse_boolish_environment_variable(env_var)?,
            env_var,
        })
    }
}

/// A CA store used to verify TLS certificates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum TlsCaStore {
    /// The operating system's certificate store.
    System,
    /// Mozilla roots bundled with uv.
    #[serde(alias = "webpki", alias = "mozilla")]
    #[value(alias = "webpki", alias = "mozilla")]
    Bundled,
}

impl TlsCaStore {
    /// Store order and repeated entries have no effect on which roots are trusted.
    pub fn resolve(stores: &[Self]) -> TlsCaStores {
        match (
            stores.contains(&Self::System),
            stores.contains(&Self::Bundled),
        ) {
            (true, true) => TlsCaStores::SystemAndBundled,
            (true, false) => TlsCaStores::System,
            (false, _) => TlsCaStores::Bundled,
        }
    }
}

/// Options loaded from environment variables.
///
/// This is currently a subset of all respected environment variables, most are parsed via Clap at
/// the CLI level, however there are limited semantics in that context.
#[derive(Debug, Clone)]
pub struct EnvironmentOptions {
    pub indexes: IndexOptions,
    pub ruff_path: Option<PathBuf>,
    pub ty_path: Option<PathBuf>,
    pub skip_wheel_filename_check: Option<bool>,
    pub require_metadata_range_requests: Option<bool>,
    pub hide_build_output: Option<bool>,
    pub python_arch: Option<PythonArchitecture>,
    pub require_build_hashes: Option<bool>,
    pub python_install_bin: Option<bool>,
    pub python_install_registry: Option<bool>,
    pub python_no_registry: EnvFlag,
    pub install_mirrors: PythonInstallMirrors,
    pub log_context: Option<bool>,
    pub lfs: Option<bool>,
    pub variants_target: Option<SupportedVariantProperties>,
    pub cuda_driver_version: Option<Version>,
    pub amd_gpu_architecture: Option<AmdGpuArchitecture>,
    pub http_connect_timeout: Duration,
    pub http_read_timeout: Duration,
    pub compile_bytecode_timeout: Option<Duration>,
    /// There's no upload timeout in reqwest, instead we have to use a read timeout as upload
    /// timeout.
    pub http_read_timeout_upload: Duration,
    pub http_retries: u32,
    pub concurrency: Concurrency,
    #[cfg(feature = "tracing-durations-export")]
    pub tracing_durations_file: Option<PathBuf>,
    pub frozen: EnvFlag,
    pub locked: EnvFlag,
    pub offline: EnvFlag,
    pub no_cache: EnvFlag,
    pub no_sync: EnvFlag,
    pub managed_python: EnvFlag,
    pub no_managed_python: EnvFlag,
    pub system_certs: Option<bool>,
    pub tls_ca_store: Option<String>,
    pub preview: EnvFlag,
    pub isolated: EnvFlag,
    pub no_progress: EnvFlag,
    pub no_installer_metadata: EnvFlag,
    pub dev: EnvFlag,
    pub no_dev: EnvFlag,
    pub show_resolution: EnvFlag,
    pub no_editable: EnvFlag,
    pub no_install_project: EnvFlag,
    pub no_install_workspace: EnvFlag,
    pub no_install_local: EnvFlag,
    pub only_install_project: EnvFlag,
    pub only_install_workspace: EnvFlag,
    pub only_install_local: EnvFlag,
    pub no_env_file: EnvFlag,
    pub no_group: Option<Vec<GroupName>>,
    pub constraints: Option<Vec<RequirementsInput>>,
    pub overrides: Option<Vec<RequirementsInput>>,
    pub excludes: Option<Vec<RequirementsInput>>,
    pub build_constraints: Option<Vec<RequirementsInput>>,
    pub no_binary_package: Option<Vec<PackageName>>,
    pub no_build_package: Option<Vec<PackageName>>,
    pub no_sources_package: Option<Vec<PackageName>>,
    pub venv_seed: EnvFlag,
    pub venv_clear: EnvFlag,
    pub venv_relocatable: EnvFlag,
    pub init_bare: EnvFlag,
    pub init_build_backend: Option<ProjectBuildBackend>,
    pub malware_check: EnvFlag,
    pub malware_check_url: Option<SafeUrl>,
    pub run_recursion_depth: Option<u32>,
    #[cfg(unix)]
    pub run_rlimit_nofile: Option<u32>,
}

impl EnvironmentOptions {
    /// Create a new [`EnvironmentOptions`] from environment variables.
    pub fn new() -> Result<Self, Error> {
        // Timeout options, matching https://doc.rust-lang.org/nightly/cargo/reference/config.html#httptimeout
        // `UV_REQUEST_TIMEOUT` is provided for backwards compatibility with v0.1.6
        let http_read_timeout = parse_integer_environment_variable(
            EnvVars::UV_HTTP_TIMEOUT,
            Some("value should be an integer number of seconds"),
        )?
        .or(parse_integer_environment_variable(
            EnvVars::UV_REQUEST_TIMEOUT,
            Some("value should be an integer number of seconds"),
        )?)
        .or(parse_integer_environment_variable(
            EnvVars::HTTP_TIMEOUT,
            Some("value should be an integer number of seconds"),
        )?)
        .map(Duration::from_secs);

        let compile_bytecode_timeout = parse_integer_environment_variable::<u64>(
            EnvVars::UV_COMPILE_BYTECODE_TIMEOUT,
            Some("value should be an integer number of seconds"),
        )?
        .map(|seconds| {
            if seconds == 0 {
                None
            } else {
                Some(Duration::from_secs(seconds))
            }
        })
        .unwrap_or(Some(Duration::from_secs(60)));
        // Ignore a malformed `UV_SYSTEM_CERTS` when `UV_TLS_CA_STORE` takes precedence.
        let tls_ca_store = parse_string_environment_variable(EnvVars::UV_TLS_CA_STORE)?;
        let system_certs = if tls_ca_store.is_none() {
            parse_boolish_environment_variable(EnvVars::UV_SYSTEM_CERTS)?
        } else {
            None
        };

        Ok(Self {
            indexes: IndexOptions {
                proxy_index: index_environment::proxy_indexes_from_env()?,
                ..IndexOptions::default()
            },
            require_build_hashes: parse_boolish_environment_variable(
                EnvVars::UV_REQUIRE_BUILD_HASHES,
            )?,
            ruff_path: parse_path_environment_variable(EnvVars::RUFF),
            ty_path: parse_path_environment_variable(EnvVars::TY),
            skip_wheel_filename_check: parse_boolish_environment_variable(
                EnvVars::UV_SKIP_WHEEL_FILENAME_CHECK,
            )?,
            require_metadata_range_requests: parse_boolish_environment_variable(
                EnvVars::UV_REQUIRE_METADATA_RANGE_REQUESTS,
            )?,
            hide_build_output: parse_boolish_environment_variable(EnvVars::UV_HIDE_BUILD_OUTPUT)?,
            python_arch: parse_typed_environment_variable(EnvVars::UV_PYTHON_ARCH, None)?,
            python_install_bin: parse_boolish_environment_variable(EnvVars::UV_PYTHON_INSTALL_BIN)?,
            python_install_registry: parse_boolish_environment_variable(
                EnvVars::UV_PYTHON_INSTALL_REGISTRY,
            )?,
            python_no_registry: EnvFlag::new(EnvVars::UV_PYTHON_NO_REGISTRY)?,
            concurrency: Concurrency {
                downloads: parse_integer_environment_variable(
                    EnvVars::UV_CONCURRENT_DOWNLOADS,
                    None,
                )?,
                builds: parse_integer_environment_variable(EnvVars::UV_CONCURRENT_BUILDS, None)?,
                installs: parse_integer_environment_variable(
                    EnvVars::UV_CONCURRENT_INSTALLS,
                    None,
                )?,
                cache_reads: parse_integer_environment_variable(
                    EnvVars::UV_CONCURRENT_CACHE_READS,
                    None,
                )?,
            },
            install_mirrors: PythonInstallMirrors {
                python_install_mirror: parse_string_environment_variable(
                    EnvVars::UV_PYTHON_INSTALL_MIRROR,
                )?,
                pypy_install_mirror: parse_string_environment_variable(
                    EnvVars::UV_PYPY_INSTALL_MIRROR,
                )?,
                graalpy_install_mirror: parse_string_environment_variable(
                    EnvVars::UV_GRAALPY_INSTALL_MIRROR,
                )?,
                pyodide_install_mirror: parse_string_environment_variable(
                    EnvVars::UV_PYODIDE_INSTALL_MIRROR,
                )?,
                python_downloads_json_url: parse_string_environment_variable(
                    EnvVars::UV_PYTHON_DOWNLOADS_JSON_URL,
                )?,
            },
            log_context: parse_boolish_environment_variable(EnvVars::UV_LOG_CONTEXT)?,
            lfs: parse_boolish_environment_variable(EnvVars::UV_GIT_LFS)?,
            variants_target: None,
            cuda_driver_version: parse_typed_environment_variable(
                EnvVars::UV_CUDA_DRIVER_VERSION,
                None,
            )?,
            amd_gpu_architecture: parse_typed_environment_variable(
                EnvVars::UV_AMD_GPU_ARCHITECTURE,
                None,
            )?,
            http_read_timeout_upload: parse_integer_environment_variable(
                EnvVars::UV_UPLOAD_HTTP_TIMEOUT,
                Some("value should be an integer number of seconds"),
            )?
            .map(Duration::from_secs)
            .or(http_read_timeout)
            .unwrap_or(DEFAULT_READ_TIMEOUT_UPLOAD),
            http_read_timeout: http_read_timeout.unwrap_or(DEFAULT_READ_TIMEOUT),
            compile_bytecode_timeout,
            http_connect_timeout: parse_integer_environment_variable(
                EnvVars::UV_HTTP_CONNECT_TIMEOUT,
                Some("value should be an integer number of seconds"),
            )?
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            http_retries: parse_integer_environment_variable(EnvVars::UV_HTTP_RETRIES, None)?
                .unwrap_or(uv_client::DEFAULT_RETRIES),
            #[cfg(feature = "tracing-durations-export")]
            tracing_durations_file: parse_path_environment_variable(
                EnvVars::TRACING_DURATIONS_FILE,
            ),
            frozen: EnvFlag::new(EnvVars::UV_FROZEN)?,
            locked: EnvFlag::new(EnvVars::UV_LOCKED)?,
            offline: EnvFlag::new(EnvVars::UV_OFFLINE)?,
            no_cache: EnvFlag::new(EnvVars::UV_NO_CACHE)?,
            no_sync: EnvFlag::new(EnvVars::UV_NO_SYNC)?,
            managed_python: EnvFlag::new(EnvVars::UV_MANAGED_PYTHON)?,
            no_managed_python: EnvFlag::new(EnvVars::UV_NO_MANAGED_PYTHON)?,
            system_certs,
            tls_ca_store,
            preview: EnvFlag::new(EnvVars::UV_PREVIEW)?,
            isolated: EnvFlag::new(EnvVars::UV_ISOLATED)?,
            no_progress: EnvFlag::new(EnvVars::UV_NO_PROGRESS)?,
            no_installer_metadata: EnvFlag::new(EnvVars::UV_NO_INSTALLER_METADATA)?,
            dev: EnvFlag::new(EnvVars::UV_DEV)?,
            no_dev: EnvFlag::new(EnvVars::UV_NO_DEV)?,
            show_resolution: EnvFlag::new(EnvVars::UV_SHOW_RESOLUTION)?,
            no_editable: EnvFlag::new(EnvVars::UV_NO_EDITABLE)?,
            no_install_project: EnvFlag::new(EnvVars::UV_NO_INSTALL_PROJECT)?,
            no_install_workspace: EnvFlag::new(EnvVars::UV_NO_INSTALL_WORKSPACE)?,
            no_install_local: EnvFlag::new(EnvVars::UV_NO_INSTALL_LOCAL)?,
            only_install_project: EnvFlag::new(EnvVars::UV_ONLY_INSTALL_PROJECT)?,
            only_install_workspace: EnvFlag::new(EnvVars::UV_ONLY_INSTALL_WORKSPACE)?,
            only_install_local: EnvFlag::new(EnvVars::UV_ONLY_INSTALL_LOCAL)?,
            no_env_file: EnvFlag::new(EnvVars::UV_NO_ENV_FILE)?,
            no_group: parse_name_list_environment_variable(EnvVars::UV_NO_GROUP)?,
            constraints: parse_path_list_environment_variable(EnvVars::UV_CONSTRAINT)?,
            overrides: parse_path_list_environment_variable(EnvVars::UV_OVERRIDE)?,
            excludes: parse_path_list_environment_variable(EnvVars::UV_EXCLUDE)?,
            build_constraints: parse_path_list_environment_variable(EnvVars::UV_BUILD_CONSTRAINT)?,
            no_binary_package: parse_name_list_environment_variable(EnvVars::UV_NO_BINARY_PACKAGE)?,
            no_build_package: parse_name_list_environment_variable(EnvVars::UV_NO_BUILD_PACKAGE)?,
            no_sources_package: parse_name_list_environment_variable(
                EnvVars::UV_NO_SOURCES_PACKAGE,
            )?,
            venv_seed: EnvFlag::new(EnvVars::UV_VENV_SEED)?,
            venv_clear: EnvFlag::new(EnvVars::UV_VENV_CLEAR)?,
            venv_relocatable: EnvFlag::new(EnvVars::UV_VENV_RELOCATABLE)?,
            init_bare: EnvFlag::new(EnvVars::UV_INIT_BARE)?,
            init_build_backend: parse_string_environment_variable(EnvVars::UV_INIT_BUILD_BACKEND)?
                .map(|value| {
                    ProjectBuildBackend::from_str(&value, false).map_err(|err| {
                        InvalidEnvironmentVariable {
                            name: EnvVars::UV_INIT_BUILD_BACKEND.to_string(),
                            value,
                            err,
                        }
                    })
                })
                .transpose()?,
            malware_check: EnvFlag::new(EnvVars::UV_MALWARE_CHECK)?,
            malware_check_url: parse_string_environment_variable(EnvVars::UV_MALWARE_CHECK_URL)?
                .map(|value| {
                    value.parse::<SafeUrl>().map_err(|err| {
                        Error::InvalidEnvironmentVariable(InvalidEnvironmentVariable {
                            name: EnvVars::UV_MALWARE_CHECK_URL.to_string(),
                            value,
                            err: err.to_string(),
                        })
                    })
                })
                .transpose()?,
            run_recursion_depth: parse_integer_environment_variable(
                EnvVars::UV_RUN_RECURSION_DEPTH,
                None,
            )?,
            #[cfg(unix)]
            run_rlimit_nofile: parse_integer_environment_variable(
                EnvVars::UV_RUN_RLIMIT_NOFILE,
                None,
            )?,
        })
    }

    /// Resolve the environment's CA stores only when the command line does not select a store.
    pub fn tls_ca_stores(&self) -> Result<Option<TlsCaStores>, Error> {
        let Some(value) = &self.tls_ca_store else {
            return Ok(self.system_certs.map(TlsCaStores::from_system_certs));
        };
        let stores = value
            .split(',')
            .map(|store| {
                TlsCaStore::from_str(store, false).map_err(|_| InvalidEnvironmentVariable {
                    name: EnvVars::UV_TLS_CA_STORE.to_string(),
                    value: value.clone(),
                    err: format!(
                        "unknown CA store `{store}`, expected `system` or `bundled` \
                         (aliases `webpki` and `mozilla`)"
                    ),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(TlsCaStore::resolve(&stores)))
    }
}

/// Parse a string environment variable.
fn parse_string_environment_variable(name: &'static str) -> Result<Option<String>, Error> {
    match std::env::var(name) {
        Ok(v) => {
            if v.is_empty() {
                Ok(None)
            } else {
                Ok(Some(v))
            }
        }
        Err(e) => match e {
            std::env::VarError::NotPresent => Ok(None),
            std::env::VarError::NotUnicode(err) => Err(Error::InvalidEnvironmentVariable(
                InvalidEnvironmentVariable {
                    name: name.to_string(),
                    value: err.to_string_lossy().to_string(),
                    err: "expected a valid UTF-8 string".to_string(),
                },
            )),
        },
    }
}

/// Parse an environment variable containing a whitespace-delimited list of names.
fn parse_name_list_environment_variable<T>(name: &'static str) -> Result<Option<Vec<T>>, Error>
where
    T: FromStr,
    <T as FromStr>::Err: std::fmt::Display,
{
    let Some(value) = parse_string_environment_variable(name)? else {
        return Ok(None);
    };

    let names = value
        .split_whitespace()
        .map(|entry| {
            entry.parse::<T>().map_err(|err| {
                Error::InvalidEnvironmentVariable(InvalidEnvironmentVariable {
                    name: name.to_string(),
                    value: value.clone(),
                    err: err.to_string(),
                })
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    if names.is_empty() {
        Ok(None)
    } else {
        Ok(Some(names))
    }
}

/// Parse an environment variable containing a whitespace-delimited list of requirements inputs.
fn parse_path_list_environment_variable(
    name: &'static str,
) -> Result<Option<Vec<RequirementsInput>>, Error> {
    let Some(value) = parse_string_environment_variable(name)? else {
        return Ok(None);
    };

    let inputs = value
        .split_whitespace()
        .map(|entry| {
            entry.parse().map_err(|err: RequirementsInputError| {
                Error::InvalidEnvironmentVariable(InvalidEnvironmentVariable {
                    name: name.to_string(),
                    value: value.clone(),
                    err: err.to_string(),
                })
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    if inputs.is_empty() {
        Ok(None)
    } else {
        Ok(Some(inputs))
    }
}

fn parse_typed_environment_variable<T>(
    name: &'static str,
    help: Option<&str>,
) -> Result<Option<T>, Error>
where
    T: std::str::FromStr,
    <T as std::str::FromStr>::Err: std::fmt::Display,
{
    let value = match std::env::var(name) {
        Ok(v) => v,
        Err(e) => {
            return match e {
                std::env::VarError::NotPresent => Ok(None),
                std::env::VarError::NotUnicode(err) => Err(Error::InvalidEnvironmentVariable(
                    InvalidEnvironmentVariable {
                        name: name.to_string(),
                        value: err.to_string_lossy().to_string(),
                        err: "expected a valid UTF-8 string".to_string(),
                    },
                )),
            };
        }
    };
    if value.is_empty() {
        return Ok(None);
    }

    match value.parse::<T>() {
        Ok(v) => Ok(Some(v)),
        Err(err) => Err(Error::InvalidEnvironmentVariable(
            InvalidEnvironmentVariable {
                name: name.to_string(),
                value,
                err: if let Some(help) = help {
                    format!("{err}; {help}")
                } else {
                    err.to_string()
                },
            },
        )),
    }
}

fn parse_integer_environment_variable<T>(
    name: &'static str,
    help: Option<&str>,
) -> Result<Option<T>, Error>
where
    T: std::str::FromStr + Copy,
    <T as std::str::FromStr>::Err: std::fmt::Display,
{
    let value = match std::env::var(name) {
        Ok(v) => v,
        Err(e) => {
            return match e {
                std::env::VarError::NotPresent => Ok(None),
                std::env::VarError::NotUnicode(err) => Err(Error::InvalidEnvironmentVariable(
                    InvalidEnvironmentVariable {
                        name: name.to_string(),
                        value: err.to_string_lossy().to_string(),
                        err: "expected a valid UTF-8 string".to_string(),
                    },
                )),
            };
        }
    };
    if value.is_empty() {
        return Ok(None);
    }

    match value.parse::<T>() {
        Ok(v) => Ok(Some(v)),
        Err(err) => Err(Error::InvalidEnvironmentVariable(
            InvalidEnvironmentVariable {
                name: name.to_string(),
                value,
                err: if let Some(help) = help {
                    format!("{err}; {help}")
                } else {
                    err.to_string()
                },
            },
        )),
    }
}

/// Parse a path environment variable.
fn parse_path_environment_variable(name: &'static str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;

    if value.is_empty() {
        return None;
    }

    Some(PathBuf::from(value))
}

/// Populate the [`EnvironmentFlags`] from the given [`EnvironmentOptions`].
impl From<&EnvironmentOptions> for EnvironmentFlags {
    fn from(options: &EnvironmentOptions) -> Self {
        let mut flags = Self::empty();
        if options.skip_wheel_filename_check == Some(true) {
            flags.insert(Self::SKIP_WHEEL_FILENAME_CHECK);
        }
        if options.hide_build_output == Some(true) {
            flags.insert(Self::HIDE_BUILD_OUTPUT);
        }
        flags
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use uv_static::EnvVars;

    use crate::{EnvironmentOptions, Error};

    #[test]
    fn compile_bytecode_timeout_unset_defaults_to_60s() -> Result<(), Error> {
        let options = temp_env::with_var(
            EnvVars::UV_COMPILE_BYTECODE_TIMEOUT,
            None::<&str>,
            EnvironmentOptions::new,
        )?;
        assert_eq!(
            options.compile_bytecode_timeout,
            Some(Duration::from_secs(60))
        );
        Ok(())
    }

    #[test]
    fn compile_bytecode_timeout_zero_disables_timeout() -> Result<(), Error> {
        let options = temp_env::with_var(
            EnvVars::UV_COMPILE_BYTECODE_TIMEOUT,
            Some("0"),
            EnvironmentOptions::new,
        )?;
        assert_eq!(options.compile_bytecode_timeout, None);
        Ok(())
    }

    #[test]
    fn compile_bytecode_timeout_positive_value() -> Result<(), Error> {
        let options = temp_env::with_var(
            EnvVars::UV_COMPILE_BYTECODE_TIMEOUT,
            Some("120"),
            EnvironmentOptions::new,
        )?;
        assert_eq!(
            options.compile_bytecode_timeout,
            Some(Duration::from_secs(120))
        );
        Ok(())
    }

    #[test]
    fn compile_bytecode_timeout_invalid_value_returns_error() {
        let result = temp_env::with_var(
            EnvVars::UV_COMPILE_BYTECODE_TIMEOUT,
            Some("abc"),
            EnvironmentOptions::new,
        );
        let err = match result {
            Err(Error::InvalidEnvironmentVariable(err)) => Some(err),
            Err(_) | Ok(_) => None,
        };
        assert!(err.is_some(), "expected InvalidEnvironmentVariable error");
        if let Some(err) = err {
            assert_eq!(err.name, EnvVars::UV_COMPILE_BYTECODE_TIMEOUT);
            assert_eq!(err.value, "abc");
            assert!(
                err.err
                    .contains("value should be an integer number of seconds"),
                "unexpected error message: {}",
                err.err
            );
        }
    }
}
