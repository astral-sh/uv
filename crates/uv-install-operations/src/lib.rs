//! Installation workflows used by uv commands.

use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use owo_colors::OwoColorize;
use serde::Serialize;
use tracing::debug;
use uv_cache::Cache;
use uv_client::RegistryClient;
use uv_command_support::Printer;
use uv_configuration::{BuildOptions, Concurrency, DryRun, Modifications, Reinstall};
use uv_distribution::DistributionDatabase;
use uv_distribution_types::{
    CachedDist, ConfigSettings, DependencyMetadata, Diagnostic, Dist, DistributionMetadata,
    ExtraBuildRequires, ExtraBuildVariables, IndexLocations, InstalledDist, InstalledMetadata,
    InstalledVersion, LocalDist, Name, PackageConfigSettings, Resolution,
    SupportedVariantProperties, VersionOrUrlRef,
};
use uv_fs::{CWD, Simplified, normalize_path_under};
use uv_install_wheel::{
    FormatError, LinkMode, PreparedRequestedUpdate, installed_dist_info_path, read_record_into_iter,
};
use uv_installer::{
    InstallationStrategy, PackageChanges, Plan, Planner, Preparer, RequestedMarkerUpdate,
    RequestedPackages, SitePackages,
};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::VerbatimUrl;
use uv_platform_tags::Tags;
use uv_preview::Preview;
use uv_pypi_types::ResolverMarkerEnvironment;
use uv_python_interpreter::PythonEnvironment;
use uv_types::{BuildContext, HashStrategy, InFlight};
use uv_warnings::warn_user;

use crate::bytecode::{compile_bytecode, compile_bytecode_files};
use crate::loggers::InstallLogger;
use crate::reporters::{InstallReporter, PrepareReporter};

mod bytecode;
pub mod editable;
mod error;
pub mod loggers;
pub mod report;
mod reporters;

pub use error::Error;

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeEventKind {
    /// The package was removed from the environment.
    Uninstalled,
    /// The package was added to the environment.
    Installed,
    /// The package was reinstalled without changing versions.
    Reinstalled,
    /// Only the installer metadata changed. Report the specific action in JSON.
    #[serde(untagged)]
    MetadataUpdated(MetadataChange),
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum MetadataChange {
    RequestedMarkerAdded,
    RequestedMarkerRemoved,
}

#[derive(Debug, Clone)]
struct ChangeEvent {
    dist: ChangedDist,
    kind: ChangeEventKind,
}

/// A distribution which was or would be modified
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChangedDist {
    Local(LocalDist),
    Remote(Arc<Dist>),
}

impl Name for ChangedDist {
    fn name(&self) -> &PackageName {
        match self {
            Self::Local(dist) => dist.name(),
            Self::Remote(dist) => dist.name(),
        }
    }
}

/// The [`Version`] or [`VerbatimUrl`] for a changed dist.
#[derive(Debug, PartialOrd, Ord, PartialEq, Eq, Hash)]
enum ShortSpecifier<'a> {
    Version(&'a Version),
    Url(&'a VerbatimUrl),
}

impl std::fmt::Display for ShortSpecifier<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Version(version) => version.fmt(f),
            Self::Url(url) => write!(f, " @ {url}"),
        }
    }
}

/// The [`InstalledVersion`] or [`VerbatimUrl`] for a changed dist.
#[derive(Debug, PartialOrd, Ord, PartialEq, Eq, Hash)]
enum LongSpecifier<'a> {
    InstalledVersion(InstalledVersion<'a>),
    Url(&'a VerbatimUrl),
}

impl std::fmt::Display for LongSpecifier<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InstalledVersion(version) => version.fmt(f),
            Self::Url(url) => write!(f, " @ {url}"),
        }
    }
}

impl ChangedDist {
    fn short_specifier(&self) -> ShortSpecifier<'_> {
        match self {
            Self::Local(dist) => ShortSpecifier::Version(dist.installed_version().version()),
            Self::Remote(dist) => match dist.version_or_url() {
                VersionOrUrlRef::Version(version) => ShortSpecifier::Version(version),
                VersionOrUrlRef::Url(url) => ShortSpecifier::Url(url),
            },
        }
    }

    fn long_specifier(&self) -> LongSpecifier<'_> {
        match self {
            Self::Local(dist) => LongSpecifier::InstalledVersion(dist.installed_version()),
            Self::Remote(dist) => match dist.version_or_url() {
                VersionOrUrlRef::Version(version) => {
                    LongSpecifier::InstalledVersion(InstalledVersion::Version(version))
                }
                VersionOrUrlRef::Url(url) => LongSpecifier::Url(url),
            },
        }
    }

    fn version(&self) -> Option<&Version> {
        match self {
            Self::Local(dist) => Some(dist.installed_version().version()),
            Self::Remote(dist) => dist.version(),
        }
    }
}

/// A summary of the changes made to the environment during an installation.
#[derive(Debug, Clone, Default)]
pub struct Changelog {
    changes: Vec<ChangeEvent>,
}

impl Changelog {
    /// Create a [`Changelog`] from two iterators of [`ChangedDist`]s.
    fn new<I, U>(installed: I, uninstalled: U) -> Self
    where
        I: IntoIterator<Item = ChangedDist>,
        U: IntoIterator<Item = ChangedDist>,
    {
        let (installed, mut uninstalled): (HashSet<_>, HashSet<_>) = (
            installed.into_iter().collect(),
            uninstalled.into_iter().collect(),
        );

        let mut changes = Vec::with_capacity(installed.len() + uninstalled.len());
        for dist in installed {
            let kind = if uninstalled.remove(&dist) {
                ChangeEventKind::Reinstalled
            } else {
                ChangeEventKind::Installed
            };
            changes.push(ChangeEvent { dist, kind });
        }
        changes.extend(uninstalled.into_iter().map(|dist| ChangeEvent {
            dist,
            kind: ChangeEventKind::Uninstalled,
        }));
        Self { changes }
    }

    /// Create a [`Changelog`] from a list of local distributions.
    fn from_local(installed: Vec<CachedDist>, uninstalled: Vec<InstalledDist>) -> Self {
        Self::new(
            installed
                .into_iter()
                .map(|dist| ChangedDist::Local(dist.into())),
            uninstalled
                .into_iter()
                .map(|dist| ChangedDist::Local(dist.into())),
        )
    }

    /// Create a [`Changelog`] from a list of installed distributions.
    pub fn from_installed(installed: Vec<CachedDist>) -> Self {
        Self::from_local(installed, Vec::new())
    }

    fn with_requested_marker_updates(mut self, updates: Vec<RequestedMarkerUpdate>) -> Self {
        self.changes
            .extend(updates.into_iter().map(|update| ChangeEvent {
                dist: ChangedDist::Local(update.dist.into()),
                kind: ChangeEventKind::MetadataUpdated(if update.requested {
                    MetadataChange::RequestedMarkerAdded
                } else {
                    MetadataChange::RequestedMarkerRemoved
                }),
            }));
        self
    }

    /// Iterate over the names of packages added, removed, or replaced with a different version.
    pub fn changed_packages(&self) -> impl Iterator<Item = &PackageName> {
        self.changes.iter().filter_map(|change| match change.kind {
            ChangeEventKind::Installed | ChangeEventKind::Uninstalled => Some(change.dist.name()),
            ChangeEventKind::Reinstalled | ChangeEventKind::MetadataUpdated(_) => None,
        })
    }

    /// Iterate over the names of packages reinstalled at the same version.
    pub fn reinstalled_packages(&self) -> impl Iterator<Item = &PackageName> {
        self.changes
            .iter()
            .filter(|change| change.kind == ChangeEventKind::Reinstalled)
            .map(|change| change.dist.name())
    }

    /// Return whether any distributions were installed, uninstalled, or reinstalled.
    pub fn has_package_changes(&self) -> bool {
        self.changes
            .iter()
            .any(|change| !matches!(change.kind, ChangeEventKind::MetadataUpdated(_)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BytecodeCompilation {
    /// Compile all Python source files in the environment.
    All,
    /// Compile Python source files installed by this operation.
    Installed,
}

/// An installation plan and the time required to create it.
pub struct InstallationPlan {
    plan: Plan,
    requested: RequestedPackages,
    elapsed: Duration,
}

impl InstallationPlan {
    /// Determine the changes required to make an environment satisfy a resolution.
    pub fn build(
        resolution: &Resolution,
        modifications: Modifications,
        installer_metadata: bool,
        site_packages: SitePackages,
        installation: InstallationStrategy,
        reinstall: &Reinstall,
        build_options: &BuildOptions,
        hasher: &HashStrategy,
        index_locations: &IndexLocations,
        config_settings: &ConfigSettings,
        config_settings_package: &PackageConfigSettings,
        extra_build_requires: &ExtraBuildRequires,
        extra_build_variables: &ExtraBuildVariables,
        cache: &Cache,
        venv: &PythonEnvironment,
        tags: &Tags,
        variants_target: Option<&SupportedVariantProperties>,
    ) -> Result<Self, Error> {
        let start = Instant::now();
        let requested = RequestedPackages::from_resolution(resolution, installer_metadata);
        let plan = Planner::new(resolution, modifications, &requested)
            .build(
                site_packages,
                installation,
                reinstall,
                build_options,
                hasher,
                index_locations,
                config_settings,
                config_settings_package,
                extra_build_requires,
                extra_build_variables,
                cache,
                venv,
                tags,
                variants_target,
            )
            .map_err(Error::Plan)?;

        Ok(Self {
            plan,
            requested,
            elapsed: start.elapsed(),
        })
    }

    /// Return whether only installer metadata needs to be checked or updated.
    pub fn can_finish_locally(
        &self,
        compile: Option<BytecodeCompilation>,
        dry_run: DryRun,
    ) -> bool {
        self.plan.packages.is_empty() && (compile.is_none() || dry_run.enabled())
    }

    /// Finish a check or metadata update without loading package sources.
    pub fn finish_locally(
        self,
        resolution: &Resolution,
        compile: Option<BytecodeCompilation>,
        logger: &dyn InstallLogger,
        dry_run: DryRun,
        printer: Printer,
    ) -> Result<Changelog, Error> {
        debug_assert!(self.can_finish_locally(compile, dry_run));
        finish_satisfied(
            resolution.len(),
            self.start(),
            self.plan.requested_marker_updates,
            logger,
            dry_run,
            printer,
        )
    }

    fn start(&self) -> Instant {
        let now = Instant::now();
        now.checked_sub(self.elapsed).unwrap_or(now)
    }
}

/// Report or apply marker changes when all requirements are already satisfied.
pub fn finish_satisfied(
    count: usize,
    start: Instant,
    requested_marker_updates: Vec<RequestedMarkerUpdate>,
    logger: &dyn InstallLogger,
    dry_run: DryRun,
    printer: Printer,
) -> Result<Changelog, Error> {
    if dry_run.enabled() && !requested_marker_updates.is_empty() {
        let plan = Plan {
            requested_marker_updates,
            ..Plan::default()
        };
        return report_dry_run(dry_run, plan, start, logger, printer);
    }
    update_requested_markers(&requested_marker_updates)?;
    logger.on_check(count, start, printer, dry_run)?;
    Ok(Changelog::default().with_requested_marker_updates(requested_marker_updates))
}

/// Install a set of requirements into the current environment.
///
/// Returns a [`Changelog`] summarizing the changes made to the environment.
pub async fn install(
    resolution: &Resolution,
    site_packages: SitePackages,
    installation: InstallationStrategy,
    modifications: Modifications,
    reinstall: &Reinstall,
    build_options: &BuildOptions,
    link_mode: Option<LinkMode>,
    compile: Option<BytecodeCompilation>,
    hasher: &HashStrategy,
    tags: &Tags,
    client: &RegistryClient,
    in_flight: &InFlight,
    concurrency: &Concurrency,
    build_dispatch: &impl BuildContext,
    cache: &Cache,
    venv: &PythonEnvironment,
    logger: Box<dyn InstallLogger>,
    installer_metadata: bool,
    dry_run: DryRun,
    printer: Printer,
    preview: Preview,
) -> Result<Changelog, Error> {
    let plan = InstallationPlan::build(
        resolution,
        modifications,
        installer_metadata,
        site_packages,
        installation,
        reinstall,
        build_options,
        hasher,
        build_dispatch.locations(),
        build_dispatch.config_settings(),
        build_dispatch.config_settings_package(),
        build_dispatch.extra_build_requires(),
        build_dispatch.extra_build_variables(),
        cache,
        venv,
        tags,
        build_dispatch.variants_target(),
    )?;

    plan.execute(
        resolution,
        build_options,
        link_mode,
        compile,
        hasher,
        tags,
        client,
        in_flight,
        concurrency,
        build_dispatch,
        cache,
        venv,
        logger,
        dry_run,
        printer,
        preview,
    )
    .await
}

impl InstallationPlan {
    /// Execute a previously computed installation plan.
    pub async fn execute(
        self,
        resolution: &Resolution,
        build_options: &BuildOptions,
        link_mode: Option<LinkMode>,
        compile: Option<BytecodeCompilation>,
        hasher: &HashStrategy,
        tags: &Tags,
        client: &RegistryClient,
        in_flight: &InFlight,
        concurrency: &Concurrency,
        build_dispatch: &impl BuildContext,
        cache: &Cache,
        venv: &PythonEnvironment,
        logger: Box<dyn InstallLogger>,
        dry_run: DryRun,
        printer: Printer,
        preview: Preview,
    ) -> Result<Changelog, Error> {
        if self.can_finish_locally(compile, dry_run) {
            return self.finish_locally(resolution, compile, logger.as_ref(), dry_run, printer);
        }
        let start = self.start();
        let Self {
            plan, requested, ..
        } = self;

        if dry_run.enabled() {
            return report_dry_run(dry_run, plan, start, logger.as_ref(), printer);
        }

        // Validate retained packages' records before changing any packages.
        let prepared = PreparedMetadata::prepare(&plan.requested_marker_updates)?;

        // Partition into two sets: those that require build isolation, and those that disable it. This
        // is effectively a heuristic to make `--no-build-isolation` work "more often" by way of giving
        // `--no-build-isolation` packages "access" to the rest of the environment.
        let (isolated_phase, shared_phase) = plan
            .packages
            .partition(|name| build_dispatch.build_isolation().is_isolated(Some(name)));

        let has_isolated_phase = !isolated_phase.is_empty();
        let has_shared_phase = !shared_phase.is_empty();

        let mut installs = vec![];
        let mut uninstalls = vec![];

        // Execute the isolated-build phase.
        if has_isolated_phase {
            let (isolated_installs, isolated_uninstalls) = execute_plan(
                isolated_phase,
                None,
                resolution,
                build_options,
                link_mode,
                hasher,
                tags,
                client,
                in_flight,
                concurrency,
                build_dispatch,
                cache,
                venv,
                logger.as_ref(),
                &requested,
                printer,
                preview,
            )
            .await?;
            installs.extend(isolated_installs);
            uninstalls.extend(isolated_uninstalls);
        }

        if has_shared_phase {
            let (shared_installs, shared_uninstalls) = execute_plan(
                shared_phase,
                if has_isolated_phase {
                    Some(InstallPhase::Shared)
                } else {
                    None
                },
                resolution,
                build_options,
                link_mode,
                hasher,
                tags,
                client,
                in_flight,
                concurrency,
                build_dispatch,
                cache,
                venv,
                logger.as_ref(),
                &requested,
                printer,
                preview,
            )
            .await?;
            installs.extend(shared_installs);
            uninstalls.extend(shared_uninstalls);
        }

        if let Some(compile) = compile {
            match compile {
                BytecodeCompilation::All => {
                    compile_bytecode(venv, concurrency, cache, printer).await?;
                }
                BytecodeCompilation::Installed => {
                    let files = python_source_files_for_installs(venv, &installs);
                    compile_bytecode_files(files, venv, concurrency, cache, printer).await?;
                }
            }
        }

        // Only update retained distributions after both installation phases succeed.
        prepared.apply()?;

        let changelog = Changelog::from_local(installs, uninstalls)
            .with_requested_marker_updates(plan.requested_marker_updates);

        logger.on_complete(&changelog, printer, dry_run)?;

        // Record the packages that the environment references, so that `uv cache prune --unused`
        // can determine which cache entries are still in use.
        if cache.tracking() {
            let site_packages = venv
                .site_packages()
                .map(|site_packages| site_packages.to_path_buf())
                .collect::<Vec<_>>();
            if let Err(err) = cache.track_environment(venv.root(), &site_packages) {
                warn_user!(
                    "Failed to record the environment at `{}` in the cache: {err}",
                    venv.root().display()
                );
            }
        }

        Ok(changelog)
    }
}

type PythonSourceFileIterator = Box<dyn Iterator<Item = anyhow::Result<PathBuf>>>;

/// Return the Python source files owned by the distributions installed by this operation.
fn python_source_files_for_installs<'a>(
    venv: &'a PythonEnvironment,
    installs: &'a [CachedDist],
) -> impl Iterator<Item = anyhow::Result<PathBuf>> + 'a {
    let layout = venv.interpreter().layout();
    let site_packages = [
        CWD.join(&layout.scheme.purelib),
        CWD.join(&layout.scheme.platlib),
    ];
    installs.iter().flat_map(move |install| {
        let dist_info = match installed_dist_info_path(&layout, install.path()).with_context(|| {
            format!("Failed to locate installed distribution for bytecode compilation: {install}")
        }) {
            Ok(dist_info) => dist_info,
            Err(err) => return Box::new(std::iter::once(Err(err))) as PythonSourceFileIterator,
        };
        let Some(record_root) = dist_info.parent().map(|path| CWD.join(path)) else {
            return Box::new(std::iter::once(Err(anyhow!(
                "Invalid installed distribution path: {}",
                dist_info.user_display()
            ))));
        };
        let record_path = dist_info.join("RECORD");
        let record_file = match fs_err::File::open(&record_path) {
            Ok(record_file) => record_file,
            // Another process may have removed the installed distribution.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Box::new(std::iter::empty());
            }
            Err(err) => {
                return Box::new(std::iter::once(Err(err).with_context(|| {
                    format!("Failed to read `{}`", record_path.user_display())
                })));
            }
        };
        let site_packages = site_packages.clone();

        Box::new(read_record_into_iter(record_file).filter_map(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    return Some(Err(err).with_context(|| {
                        format!("Failed to read `{}`", record_path.user_display())
                    }));
                }
            };
            let path = python_source_path_from_record(&record_root, &entry.path, &site_packages)?;
            path.is_file().then_some(Ok(path))
        }))
    })
}

/// Resolve a Python source path from an installed `RECORD` entry.
fn python_source_path_from_record(
    record_root: &Path,
    entry: &str,
    site_packages: &[PathBuf],
) -> Option<PathBuf> {
    let path = Path::new(entry);
    if path.extension().is_none_or(|extension| extension != "py") {
        return None;
    }

    let path = record_root.join(path);
    site_packages
        .iter()
        .find_map(|site_packages| normalize_path_under(&path, site_packages))
}

#[cfg(test)]
mod tests {
    use super::{Error, python_source_path_from_record};
    use insta::assert_snapshot;
    use std::path::{Path, PathBuf};
    use uv_normalize::PackageName;

    #[test]
    fn record_python_sources_stay_in_site_packages() {
        let record_root = Path::new("venv/purelib");
        let site_packages = [PathBuf::from("venv/purelib"), PathBuf::from("venv/platlib")];

        assert_eq!(
            python_source_path_from_record(record_root, "package/__init__.py", &site_packages,),
            Some(PathBuf::from("venv/purelib/package/__init__.py"))
        );
        assert_eq!(
            python_source_path_from_record(
                record_root,
                "../platlib/package/module.py",
                &site_packages,
            ),
            Some(PathBuf::from("venv/platlib/package/module.py"))
        );
        assert_eq!(
            python_source_path_from_record(record_root, "../scripts/tool.py", &site_packages),
            None
        );
        assert_eq!(
            python_source_path_from_record(record_root, "/outside.py", &site_packages),
            None
        );
        assert_eq!(
            python_source_path_from_record(record_root, "package/data.txt", &site_packages),
            None
        );
    }

    #[test]
    fn preparation_errors_are_transparent() -> Result<(), uv_normalize::InvalidNameError> {
        let error = Error::Prepare(uv_installer::PrepareError::NoBuild(
            PackageName::from_owned("demo".to_string())?,
        ));
        assert_snapshot!(error, @"Building source distributions is disabled, but attempted to build `demo`");
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallPhase {
    /// A dedicated phase for building and installing packages with build-isolation disabled.
    Shared,
}

impl InstallPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Shared => "without build isolation",
        }
    }
}

/// Apply marker changes when no packages need to be installed or removed.
pub fn update_requested_markers(updates: &[RequestedMarkerUpdate]) -> Result<(), Error> {
    PreparedMetadata::prepare(updates)?.apply()
}

struct PreparedMetadata<'a>(Vec<(&'a InstalledDist, PreparedRequestedUpdate)>);

impl<'a> PreparedMetadata<'a> {
    fn prepare(updates: &'a [RequestedMarkerUpdate]) -> Result<Self, Error> {
        let mut prepared = Vec::with_capacity(updates.len());
        for update in updates {
            if let Some(record) =
                PreparedRequestedUpdate::prepare(update.dist.install_path(), update.requested)
                    .with_context(|| format!("Failed to update `REQUESTED` for {}", update.dist))?
            {
                prepared.push((&update.dist, record));
            }
        }
        Ok(Self(prepared))
    }

    fn apply(self) -> Result<(), Error> {
        for (dist, record) in self.0 {
            record
                .apply()
                .with_context(|| format!("Failed to update `REQUESTED` for {dist}"))?;
        }
        Ok(())
    }
}

/// Execute one installation phase.
async fn execute_plan(
    plan: PackageChanges,
    phase: Option<InstallPhase>,
    resolution: &Resolution,
    build_options: &BuildOptions,
    link_mode: Option<LinkMode>,
    hasher: &HashStrategy,
    tags: &Tags,
    client: &RegistryClient,
    in_flight: &InFlight,
    concurrency: &Concurrency,
    build_dispatch: &impl BuildContext,
    cache: &Cache,
    venv: &PythonEnvironment,
    logger: &dyn InstallLogger,
    requested: &RequestedPackages,
    printer: Printer,
    preview: Preview,
) -> Result<(Vec<CachedDist>, Vec<InstalledDist>), Error> {
    let PackageChanges {
        cached,
        remote,
        reinstalls,
        extraneous,
    } = plan;

    // Download, build, and unzip any missing distributions.
    let wheels = if remote.is_empty() {
        vec![]
    } else {
        let start = std::time::Instant::now();

        let preparer = Preparer::new(
            cache,
            tags,
            hasher,
            build_options,
            DistributionDatabase::new(
                client,
                build_dispatch,
                concurrency.downloads_semaphore.clone(),
            ),
        )
        .with_reporter(Arc::new(
            PrepareReporter::from(printer).with_length(remote.len() as u64),
        ));

        let wheels = preparer.prepare(remote, in_flight, resolution).await?;

        logger.on_prepare(
            wheels.len(),
            phase.map(InstallPhase::label),
            start,
            printer,
            DryRun::Disabled,
        )?;

        wheels
    };

    // Remove any upgraded or extraneous installations.
    let uninstalls = extraneous.into_iter().chain(reinstalls).collect::<Vec<_>>();
    if !uninstalls.is_empty() {
        let start = std::time::Instant::now();

        let layout = venv.interpreter().layout();
        for dist_info in &uninstalls {
            match uv_installer::uninstall(dist_info, &layout).await {
                Ok(summary) => {
                    debug!(
                        "Uninstalled {} ({} file{}, {} director{})",
                        dist_info.name(),
                        summary.file_count,
                        if summary.file_count == 1 { "" } else { "s" },
                        summary.dir_count,
                        if summary.dir_count == 1 { "y" } else { "ies" },
                    );
                }
                Err(uv_installer::UninstallError::Uninstall(uv_install_wheel::Error::Format(
                    FormatError::MissingRecord(_),
                ))) => {
                    warn_user!(
                        "Failed to uninstall package at `{}` due to missing `RECORD` file. Installation may result in an incomplete environment.",
                        dist_info.install_path().user_display().cyan(),
                    );
                }
                Err(uv_installer::UninstallError::Uninstall(uv_install_wheel::Error::Format(
                    FormatError::MissingTopLevel(_),
                ))) => {
                    warn_user!(
                        "Failed to uninstall package at `{}` due to missing `top_level.txt` file. Installation may result in an incomplete environment.",
                        dist_info.install_path().user_display().cyan(),
                    );
                }
                Err(err) => return Err(err.into()),
            }
        }

        logger.on_uninstall(uninstalls.len(), start, printer, DryRun::Disabled)?;
    }

    // Install the resolved distributions.
    let mut installs = wheels.into_iter().chain(cached).collect::<Vec<_>>();
    if !installs.is_empty() {
        let start = std::time::Instant::now();
        installs = uv_installer::Installer::new(venv, preview)
            .with_link_mode(link_mode)
            .with_cache(cache)
            .with_reporter(Arc::new(
                InstallReporter::from(printer).with_length(installs.len() as u64),
            ))
            // This technically can block the runtime, but we are on the main thread and
            // have no other running tasks at this point, so this lets us avoid spawning a blocking
            // task.
            .install_blocking(installs, requested)?;

        logger.on_install(installs.len(), start, printer, DryRun::Disabled)?;
    }

    Ok((installs, uninstalls))
}

/// Report on the results of a dry-run installation.
fn report_dry_run(
    dry_run: DryRun,
    plan: Plan,
    start: std::time::Instant,
    logger: &dyn InstallLogger,
    printer: Printer,
) -> Result<Changelog, Error> {
    let PackageChanges {
        cached,
        remote,
        reinstalls,
        extraneous,
    } = plan.packages;

    // Download, build, and unzip any missing distributions.
    let wheels = if remote.is_empty() {
        vec![]
    } else {
        logger.on_prepare(remote.len(), None, start, printer, dry_run)?;
        remote
    };

    // Remove any upgraded or extraneous installations.
    let uninstalls = extraneous.len() + reinstalls.len();

    if uninstalls > 0 {
        logger.on_uninstall(uninstalls, start, printer, dry_run)?;
    }

    // Install the resolved distributions.
    let installs = wheels.len() + cached.len();

    if installs > 0 {
        logger.on_install(installs, start, printer, dry_run)?;
    }

    let uninstalled = reinstalls
        .into_iter()
        .chain(extraneous)
        .map(|dist| ChangedDist::Local(dist.into()));
    let installed = wheels.into_iter().map(ChangedDist::Remote).chain(
        cached
            .into_iter()
            .map(|dist| ChangedDist::Local(dist.into())),
    );

    let changelog = Changelog::new(installed, uninstalled)
        .with_requested_marker_updates(plan.requested_marker_updates);

    logger.on_complete(&changelog, printer, dry_run)?;

    if matches!(dry_run, DryRun::Check) && changelog.has_package_changes() {
        return Err(Error::OutdatedEnvironment(Box::new(changelog)));
    }

    Ok(changelog)
}

/// Report any diagnostics on installed distributions in the Python environment.
pub fn diagnose_environment<'a>(
    relevant_packages: impl Iterator<Item = &'a PackageName>,
    venv: &PythonEnvironment,
    markers: &ResolverMarkerEnvironment,
    tags: &Tags,
    dependency_metadata: &DependencyMetadata,
    printer: Printer,
) -> Result<(), Error> {
    let site_packages = SitePackages::from_environment(venv)?;
    diagnose_site_packages(
        relevant_packages,
        &site_packages,
        markers,
        tags,
        dependency_metadata,
        printer,
    )
}

/// Report diagnostics using an existing snapshot of installed distributions.
///
/// Callers must refresh the snapshot after changing the environment.
pub fn diagnose_site_packages<'a>(
    relevant_packages: impl Iterator<Item = &'a PackageName>,
    site_packages: &SitePackages,
    markers: &ResolverMarkerEnvironment,
    tags: &Tags,
    dependency_metadata: &DependencyMetadata,
    printer: Printer,
) -> Result<(), Error> {
    let relevant_packages = relevant_packages.collect::<HashSet<_>>();
    for diagnostic in site_packages.diagnostics(markers, tags, dependency_metadata)? {
        // Only surface diagnostics that are "relevant" to the current resolution.
        if relevant_packages
            .iter()
            .any(|name| diagnostic.includes(name))
        {
            writeln!(
                printer.stderr(),
                "{}{} {}",
                "warning".yellow().bold(),
                ":".bold(),
                diagnostic.message().bold()
            )?;
        }
    }
    Ok(())
}
