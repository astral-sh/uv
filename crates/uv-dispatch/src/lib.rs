//! Avoid cyclic crate dependencies between [resolver][`uv_resolver`],
//! [installer][`uv_installer`] and [build frontend][`uv_build_frontend`] through [`BuildDispatch`]
//! implementing [`BuildContext`].

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::future::{self, Future};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::Result;
use futures::FutureExt;
use itertools::Itertools;
use rustc_hash::FxHashMap;
use thiserror::Error;
use tracing::{debug, instrument, trace};

use uv_build_backend::{Error as BuildBackendError, check_direct_build};
use uv_build_frontend::{SourceBuild, SourceBuildContext};
use uv_cache::Cache;
use uv_client::RegistryClient;
use uv_configuration::{
    BuildKind, BuildOptions, Constraints, DependencyModifiers, HashCheckingMode, IndexStrategy,
    NoSources, Reinstall,
};
use uv_configuration::{BuildOutput, Concurrency};
use uv_distribution::DistributionDatabase;
use uv_distribution_filename::DistFilename;
use uv_distribution_types::{
    BuildableSource, CachedDist, ConfigSettings, DependencyMetadata, ExtraBuildRequires,
    ExtraBuildVariables, Identifier, IndexCapabilities, IndexLocations, IsBuildBackendError, Name,
    PackageConfigSettings, Requirement, Resolution, SupportedVariantProperties, VersionOrUrlRef,
};
use uv_git::GitResolver;
use uv_installer::{InstallationStrategy, Installer, Plan, Planner, Preparer, SitePackages};
use uv_preview::Preview;
use uv_pypi_types::Conflicts;
use uv_python_interpreter::{Interpreter, PythonEnvironment};
use uv_requirements::LookaheadResolver;
use uv_resolver::{
    ExcludeNewer, FlatIndex, Flexibility, InMemoryIndex, Manifest, OptionsBuilder,
    PythonRequirement, Resolver, ResolverEnvironment,
};
use uv_static::TarBackend;
use uv_types::{
    AnyErrorBuild, BuildArena, BuildContext, BuildIsolation, BuildStack, EmptyInstalledPackages,
    HashStrategy, HashVerification, InFlight, ResolvedRequirements, SourceTreeEditablePolicy,
};
use uv_workspace::WorkspaceCache;

#[derive(Debug, Error)]
pub enum BuildDispatchError {
    #[error(transparent)]
    BuildFrontend(#[from] AnyErrorBuild),

    #[error(transparent)]
    BuildBackend(#[from] BuildBackendError),

    #[error(transparent)]
    Tags(#[from] uv_platform_tags::TagsError),

    #[error(transparent)]
    Resolve(#[from] uv_resolver::ResolveError),

    #[error(
        "No solution found when resolving: {}",
        requirements.iter().format_with(", ", |requirement, f| f(&format_args!("`{requirement}`")))
    )]
    ResolveRequirements {
        requirements: Vec<Requirement>,
        #[source]
        source: uv_resolver::ResolveError,
    },

    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),

    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),

    #[error(transparent)]
    Prepare(#[from] uv_installer::PrepareError),

    #[error("Failed to uninstall build dependencies")]
    UninstallBuildDependencies(#[source] uv_installer::UninstallError),

    #[error("Failed to install build dependencies")]
    InstallBuildDependencies(#[source] uv_installer::InstallError),

    #[error(transparent)]
    Plan(#[from] uv_installer::PlanError),

    #[error(transparent)]
    Lookahead(#[from] uv_requirements::Error),
}

impl uv_errors::Hinted for BuildDispatchError {
    fn hints(&self) -> uv_errors::Hints<'_> {
        match self {
            Self::BuildFrontend(err) => err.hints(),
            Self::Plan(error) => error.hints(),
            Self::Resolve(err) | Self::ResolveRequirements { source: err, .. } => err.hints(),
            Self::BuildBackend(_)
            | Self::Tags(_)
            | Self::Join(_)
            | Self::Anyhow(_)
            | Self::Prepare(_)
            | Self::UninstallBuildDependencies(_)
            | Self::InstallBuildDependencies(_)
            | Self::Lookahead(_) => uv_errors::Hints::none(),
        }
    }
}

impl IsBuildBackendError for BuildDispatchError {
    fn is_user_failure(&self) -> bool {
        match self {
            Self::BuildFrontend(error) => error.is_user_failure(),
            Self::Resolve(error) | Self::ResolveRequirements { source: error, .. } => {
                error.is_user_failure()
            }
            Self::Prepare(error) => error.is_user_failure(),
            Self::InstallBuildDependencies(error) => error.is_user_failure(),
            Self::Lookahead(error) => error.is_user_failure(),
            Self::BuildBackend(_)
            | Self::Tags(_)
            | Self::Join(_)
            | Self::Anyhow(_)
            | Self::UninstallBuildDependencies(_)
            | Self::Plan(_) => false,
        }
    }

    fn is_build_backend_error(&self) -> bool {
        match self {
            Self::BuildBackend(_)
            | Self::Tags(_)
            | Self::Resolve(_)
            | Self::ResolveRequirements { .. }
            | Self::Join(_)
            | Self::Anyhow(_)
            | Self::Prepare(_)
            | Self::UninstallBuildDependencies(_)
            | Self::InstallBuildDependencies(_)
            | Self::Plan(_)
            | Self::Lookahead(_) => false,
            Self::BuildFrontend(err) => err.is_build_backend_error(),
        }
    }
}

/// The main implementation of [`BuildContext`], used by the CLI, see [`BuildContext`]
/// documentation.
#[derive(Clone)]
pub struct BuildDispatch<'a> {
    client: &'a RegistryClient,
    cache: &'a Cache,
    constraints: &'a Constraints,
    interpreter: &'a Interpreter,
    variants_target: Option<&'a SupportedVariantProperties>,
    index_locations: &'a IndexLocations,
    index_strategy: IndexStrategy,
    flat_index: &'a FlatIndex,
    git: GitResolver,
    capabilities: IndexCapabilities,
    state: Arc<BuildState>,
    dependency_metadata: &'a DependencyMetadata,
    build_isolation: BuildIsolation<'a>,
    extra_build_requires: &'a ExtraBuildRequires,
    extra_build_variables: &'a ExtraBuildVariables,
    link_mode: uv_install_wheel::LinkMode,
    build_options: &'a BuildOptions,
    config_settings: &'a ConfigSettings,
    config_settings_package: &'a PackageConfigSettings,
    build_hash_checking: HashCheckingMode,
    exclude_newer: ExcludeNewer,
    source_build_context: SourceBuildContext,
    build_extra_env_vars: FxHashMap<OsString, OsString>,
    sources: NoSources,
    source_tree_editable_policy: SourceTreeEditablePolicy,
    workspace_cache: WorkspaceCache,
    concurrency: Concurrency,
    preview: Preview,
    tar_backend: TarBackend,
}

impl<'a> BuildDispatch<'a> {
    // TODO(charlie): Review call sites and consider if we want to make some of the parameters
    // optional.
    pub fn new(
        client: &'a RegistryClient,
        cache: &'a Cache,
        constraints: &'a Constraints,
        interpreter: &'a Interpreter,
        variants_target: Option<&'a SupportedVariantProperties>,
        index_locations: &'a IndexLocations,
        flat_index: &'a FlatIndex,
        dependency_metadata: &'a DependencyMetadata,
        state: &SharedState,
        index_strategy: IndexStrategy,
        config_settings: &'a ConfigSettings,
        config_settings_package: &'a PackageConfigSettings,
        build_isolation: BuildIsolation<'a>,
        extra_build_requires: &'a ExtraBuildRequires,
        extra_build_variables: &'a ExtraBuildVariables,
        link_mode: uv_install_wheel::LinkMode,
        build_options: &'a BuildOptions,
        hasher: &HashStrategy,
        exclude_newer: ExcludeNewer,
        sources: NoSources,
        source_tree_editable_policy: SourceTreeEditablePolicy,
        workspace_cache: WorkspaceCache,
        concurrency: Concurrency,
        preview: Preview,
    ) -> Self {
        Self {
            client,
            cache,
            constraints,
            interpreter,
            variants_target,
            index_locations,
            flat_index,
            git: state.git.clone(),
            capabilities: state.capabilities.clone(),
            state: state.build_state(hasher),
            dependency_metadata,
            index_strategy,
            config_settings,
            config_settings_package,
            build_isolation,
            extra_build_requires,
            extra_build_variables,
            link_mode,
            build_options,
            build_hash_checking: match hasher.verification() {
                HashVerification::Required(_) => HashCheckingMode::Require,
                HashVerification::Unspecified | HashVerification::IfPresent(_) => {
                    HashCheckingMode::Verify
                }
            },
            exclude_newer,
            source_build_context: SourceBuildContext::new(concurrency.builds_semaphore.clone()),
            build_extra_env_vars: FxHashMap::default(),
            sources,
            source_tree_editable_policy,
            workspace_cache,
            concurrency,
            preview,
            tar_backend: TarBackend::from_env(),
        }
    }

    /// Fork the dispatch with a different hash strategy.
    ///
    /// In-memory resolution, download, and build caches are reset, since they may depend on the
    /// previous policy.
    #[must_use]
    pub fn fork(&self, hasher: &HashStrategy) -> Self {
        Self {
            state: Arc::new(BuildState::new(hasher, BuildArena::default())),
            source_build_context: SourceBuildContext::new(
                self.concurrency.builds_semaphore.clone(),
            ),
            ..self.clone()
        }
    }

    /// Set the environment variables to be used when building a source distribution.
    #[must_use]
    pub fn with_build_extra_env_vars<I, K, V>(mut self, sdist_build_env_variables: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.build_extra_env_vars = sdist_build_env_variables
            .into_iter()
            .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
            .collect();
        self
    }

    /// Set the hash-checking mode for build dependencies.
    ///
    /// When hashes are required, hashes from backend-generated requirements are not trusted.
    #[must_use]
    pub fn with_build_hash_checking(mut self, mode: HashCheckingMode) -> Self {
        self.build_hash_checking = mode;
        self
    }

    fn require_build_hashes(&self) -> bool {
        self.build_hash_checking.is_require()
    }
}

#[allow(refining_impl_trait)]
impl BuildContext for BuildDispatch<'_> {
    type SourceDistBuilder = SourceBuild;

    fn tar_backend(&self) -> TarBackend {
        self.tar_backend
    }

    fn interpreter(&self) -> impl Future<Output = &Interpreter> + '_ {
        future::ready(self.interpreter)
    }

    fn variants_target(&self) -> Option<&SupportedVariantProperties> {
        self.variants_target
    }

    fn cache(&self) -> &Cache {
        self.cache
    }

    fn git(&self) -> &GitResolver {
        &self.git
    }

    fn build_arena(&self) -> &BuildArena<SourceBuild> {
        &self.state.build_arena
    }

    fn build_hasher(&self) -> &HashStrategy {
        &self.state.hasher
    }

    fn capabilities(&self) -> &IndexCapabilities {
        &self.capabilities
    }

    fn dependency_metadata(&self) -> &DependencyMetadata {
        self.dependency_metadata
    }

    fn build_options(&self) -> &BuildOptions {
        self.build_options
    }

    fn build_isolation(&self) -> BuildIsolation<'_> {
        self.build_isolation
    }

    fn config_settings(&self) -> &ConfigSettings {
        self.config_settings
    }

    fn config_settings_package(&self) -> &PackageConfigSettings {
        self.config_settings_package
    }

    fn sources(&self) -> &NoSources {
        &self.sources
    }

    fn source_tree_editable_policy(&self) -> SourceTreeEditablePolicy {
        self.source_tree_editable_policy
    }

    fn locations(&self) -> &IndexLocations {
        self.index_locations
    }

    fn workspace_cache(&self) -> &WorkspaceCache {
        &self.workspace_cache
    }

    fn extra_build_requires(&self) -> &ExtraBuildRequires {
        self.extra_build_requires
    }

    fn extra_build_variables(&self) -> &ExtraBuildVariables {
        self.extra_build_variables
    }

    async fn resolve<'data>(
        &'data self,
        requirements: &'data [Requirement],
        hash_override: Option<&'data HashStrategy>,
        build_stack: &'data BuildStack,
    ) -> Result<ResolvedRequirements, BuildDispatchError> {
        let python_requirement = PythonRequirement::from_interpreter(self.interpreter);
        let marker_env = self.interpreter.to_resolver_marker_environment();
        let resolver_env = ResolverEnvironment::specific(marker_env);
        let tags = self.interpreter.tags()?;

        // The resolver strips prerelease suffixes from Python version markers. Use the same
        // environment here so we collect hashes for the requirements the resolver selects.
        let active_requirements = requirements.iter().filter(|requirement| {
            requirement.evaluate_markers(resolver_env.marker_environment(), &[])
        });
        let previous_hasher = hash_override;
        let hasher = match previous_hasher {
            Some(hasher) if self.require_build_hashes() => hasher
                .clone()
                .augment_with_metadata_requirements(active_requirements),
            previous_hasher => previous_hasher
                .unwrap_or(&self.state.hasher)
                .clone()
                .augment_with_requirements(active_requirements),
        }
        .map_err(uv_requirements::Error::from)?;

        // Discover transitive URLs before the resolver checks its URL allow-list.
        let modifiers = DependencyModifiers::default();
        let (lookaheads, hasher) = LookaheadResolver::new(
            requirements,
            self.constraints,
            &modifiers,
            &hasher,
            DistributionDatabase::new(
                self.client,
                self,
                self.concurrency.downloads_semaphore.clone(),
            )
            .with_build_stack(build_stack),
        )
        .resolve(&resolver_env, |hasher| {
            self.state.caches_for(hasher).index.clone()
        })
        .await?;

        let manifest = Manifest::simple(requirements.to_vec())
            .with_constraints(self.constraints.clone())
            .with_lookaheads(lookaheads);

        // A transitive URL can add hashes during lookahead.
        let caches = self.state.caches_for(&hasher);
        let resolver = Resolver::new(
            manifest,
            OptionsBuilder::new()
                .exclude_newer(self.exclude_newer.clone())
                .index_strategy(self.index_strategy)
                .build_options(self.build_options.clone())
                .flexibility(Flexibility::Fixed)
                .build(),
            &python_requirement,
            resolver_env,
            self.interpreter.markers(),
            // Conflicting groups only make sense when doing universal resolution.
            Conflicts::empty(),
            Some(tags),
            self.flat_index,
            &caches.index,
            &hasher,
            self,
            EmptyInstalledPackages,
            DistributionDatabase::new(
                self.client,
                self,
                self.concurrency.downloads_semaphore.clone(),
            )
            .with_build_stack(build_stack),
        )?;
        let resolution = Resolution::from(resolver.resolve().await.map_err(|source| {
            BuildDispatchError::ResolveRequirements {
                requirements: requirements.to_vec(),
                source,
            }
        })?);
        Ok(ResolvedRequirements::new(resolution, hasher))
    }

    #[instrument(
        skip(self, requirements, venv),
        fields(
            resolution = requirements.resolution().distributions().map(ToString::to_string).join(", "),
            venv = ?venv.root()
        )
    )]
    async fn install<'data>(
        &'data self,
        requirements: &'data ResolvedRequirements,
        venv: &'data PythonEnvironment,
        build_stack: &'data BuildStack,
    ) -> Result<Vec<CachedDist>, BuildDispatchError> {
        let resolution = requirements.resolution();
        let hasher = requirements.hasher();

        debug!(
            "Installing `{}` in `{}`",
            resolution
                .distributions()
                .map(ToString::to_string)
                .join("`, `"),
            venv.root().display(),
        );

        // Determine the current environment markers.
        let tags = self.interpreter.tags()?;

        // Determine the set of installed packages.
        let site_packages = SitePackages::from_environment(venv)?;

        let Plan {
            cached,
            remote,
            reinstalls,
            extraneous: _,
        } = Planner::new(resolution).build(
            site_packages,
            InstallationStrategy::Permissive,
            &Reinstall::default(),
            self.build_options,
            hasher,
            self.index_locations,
            self.config_settings,
            self.config_settings_package,
            self.extra_build_requires(),
            self.extra_build_variables,
            self.cache(),
            venv,
            tags,
            self.variants_target,
        )?;

        // Nothing to do.
        if remote.is_empty() && cached.is_empty() && reinstalls.is_empty() {
            debug!("No build requirements to install for build");
            return Ok(vec![]);
        }

        // Verify that none of the missing distributions are already in the build stack.
        for dist in &remote {
            let id = dist.distribution_id();
            if build_stack.contains(&id) {
                return Err(BuildDispatchError::BuildFrontend(
                    uv_build_frontend::Error::CyclicBuildDependency(dist.name().clone()).into(),
                ));
            }
        }

        // Download any missing distributions.
        let wheels = if remote.is_empty() {
            vec![]
        } else {
            let preparer = Preparer::new(
                self.cache,
                tags,
                hasher,
                self.build_options,
                DistributionDatabase::new(
                    self.client,
                    self,
                    self.concurrency.downloads_semaphore.clone(),
                )
                .with_build_stack(build_stack),
            );

            debug!(
                "Downloading and building requirement{} for build: {}",
                if remote.len() == 1 { "" } else { "s" },
                remote.iter().map(ToString::to_string).join(", ")
            );

            let caches = self.state.caches_for(hasher);
            preparer
                .prepare(remote, &caches.in_flight, resolution)
                .await?
        };

        // Remove any unnecessary packages.
        if !reinstalls.is_empty() {
            let layout = venv.interpreter().layout();
            for dist_info in &reinstalls {
                let summary = uv_installer::uninstall(dist_info, &layout)
                    .await
                    .map_err(BuildDispatchError::UninstallBuildDependencies)?;
                debug!(
                    "Uninstalled {} ({} file{}, {} director{})",
                    dist_info.name(),
                    summary.file_count,
                    if summary.file_count == 1 { "" } else { "s" },
                    summary.dir_count,
                    if summary.dir_count == 1 { "y" } else { "ies" },
                );
            }
        }

        // Install the resolved distributions.
        let mut wheels = wheels.into_iter().chain(cached).collect::<Vec<_>>();
        if !wheels.is_empty() {
            debug!(
                "Installing build requirement{}: {}",
                if wheels.len() == 1 { "" } else { "s" },
                wheels.iter().map(ToString::to_string).join(", ")
            );
            wheels = Installer::new(venv, self.preview)
                .with_link_mode(self.link_mode)
                .with_cache(self.cache)
                .install(wheels)
                .await
                .map_err(BuildDispatchError::InstallBuildDependencies)?;
        }

        Ok(wheels)
    }

    #[instrument(skip_all, fields(version_id = version_id, subdirectory = ?subdirectory))]
    async fn setup_build<'data>(
        &'data self,
        source: &'data Path,
        subdirectory: Option<&'data Path>,
        install_path: &'data Path,
        stop_discovery_at: Option<&'data Path>,
        version_id: Option<&'data str>,
        buildable_source: Option<&'data BuildableSource<'data>>,
        sources: &'data NoSources,
        build_kind: BuildKind,
        build_output: BuildOutput,
        mut build_stack: BuildStack,
    ) -> Result<SourceBuild, uv_build_frontend::Error> {
        let dist = buildable_source.and_then(BuildableSource::as_dist);
        let dist_name = dist.map(uv_distribution_types::Name::name);
        let dist_version = dist
            .map(uv_distribution_types::DistributionMetadata::version_or_url)
            .and_then(|version| match version {
                VersionOrUrlRef::Version(version) => Some(version),
                VersionOrUrlRef::Url(_) => None,
            });

        // Push the current distribution onto the build stack, to prevent cyclic dependencies.
        if let Some(dist) = dist {
            build_stack.insert(dist.distribution_id());
        }

        // Get package-specific config settings if available; otherwise, use global settings.
        let config_settings = if let Some(name) = dist_name {
            if let Some(package_settings) = self.config_settings_package.get(name) {
                package_settings.clone().merge(self.config_settings.clone())
            } else {
                self.config_settings.clone()
            }
        } else {
            self.config_settings.clone()
        };

        // Get package-specific environment variables if available.
        let mut environment_variables = self.build_extra_env_vars.clone();
        if let Some(name) = dist_name {
            if let Some(package_vars) = self.extra_build_variables.get(name) {
                environment_variables.extend(
                    package_vars
                        .iter()
                        .map(|(key, value)| (OsString::from(key), OsString::from(value))),
                );
            }
        }

        let builder = SourceBuild::setup(
            source,
            subdirectory,
            install_path,
            stop_discovery_at,
            dist_name,
            dist_version,
            self.interpreter,
            self,
            self.source_build_context.clone(),
            version_id,
            self.index_locations,
            sources.clone(),
            self.workspace_cache(),
            config_settings,
            self.build_isolation,
            self.extra_build_requires,
            &build_stack,
            build_kind,
            environment_variables,
            build_output,
            self.client.credentials_cache(),
        )
        .boxed_local()
        .await?;
        Ok(builder)
    }

    async fn direct_build<'data>(
        &'data self,
        source: &'data Path,
        subdirectory: Option<&'data Path>,
        output_dir: &'data Path,
        sources: NoSources,
        build_kind: BuildKind,
        version_id: Option<&'data str>,
    ) -> Result<Option<DistFilename>, BuildDispatchError> {
        let source_tree = if let Some(subdir) = subdirectory {
            source.join(subdir)
        } else {
            source.to_path_buf()
        };

        // Only perform the direct build if the backend is uv in a compatible version.
        let source_tree_str = source_tree.display().to_string();
        let identifier = version_id.unwrap_or_else(|| &source_tree_str);
        if let Err(reason) = check_direct_build(
            &source_tree,
            uv_version::version(),
            &self.interpreter.to_resolver_marker_environment(),
            self.constraints.requirements().cloned().map(Into::into),
        ) {
            trace!("Requirements for direct build not matched because {reason}");
            return Ok(None);
        }

        debug!("Performing direct build for {identifier}");

        let output_dir = output_dir.to_path_buf();
        let tar_backend = self.tar_backend;
        let filename = tokio::task::spawn_blocking(move || -> Result<_, BuildBackendError> {
            let filename = match build_kind {
                BuildKind::Wheel => {
                    let wheel = uv_build_backend::build_wheel(
                        &source_tree,
                        &output_dir,
                        None,
                        uv_version::version(),
                        sources.is_none(),
                    )?;
                    DistFilename::WheelFilename(wheel)
                }
                BuildKind::Sdist => {
                    let source_dist = uv_build_backend::build_source_dist(
                        &source_tree,
                        &output_dir,
                        uv_version::version(),
                        sources.is_none(),
                        tar_backend,
                    )?;
                    DistFilename::SourceDistFilename(source_dist)
                }
                BuildKind::Editable => {
                    let wheel = uv_build_backend::build_editable(
                        &source_tree,
                        &output_dir,
                        None,
                        uv_version::version(),
                        sources.is_none(),
                    )?;
                    DistFilename::WheelFilename(wheel)
                }
            };
            Ok(filename)
        })
        .await??;

        Ok(Some(filename))
    }
}

/// Cache entries for the hash policies encountered during a command.
#[derive(Default)]
struct ByHashPolicy<T> {
    /// Most builds use a single policy and never need to acquire the mutex.
    first: OnceLock<(HashStrategy, T)>,
    additional: Mutex<VecDeque<(HashStrategy, T)>>,
}

impl<T: Clone> ByHashPolicy<T> {
    // Each transitive URL can extend the previous hash map. Retaining every
    // intermediate policy would use quadratic space for long dependency chains.
    const MAX_ADDITIONAL_POLICIES: usize = 8;

    fn get_or_init(&self, hasher: &HashStrategy, init: impl Fn() -> T) -> T {
        let (policy, value) = self.first.get_or_init(|| (hasher.clone(), init()));
        if policy == hasher {
            return value.clone();
        }

        let mut entries = self
            .additional
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, value)) = entries.iter().find(|(policy, _)| policy == hasher) {
            return value.clone();
        }

        let value = init();
        entries.push_back((hasher.clone(), value.clone()));
        if entries.len() > Self::MAX_ADDITIONAL_POLICIES {
            // Release the mutex before dropping the evicted caches.
            let evicted = entries.pop_front();
            drop(entries);
            drop(evicted);
        }
        value
    }
}

/// Metadata and wheels prepared under the same hash policy.
#[derive(Default)]
struct BuildCaches {
    index: InMemoryIndex,
    in_flight: InFlight,
}

/// State shared by dispatches with the same initial hash policy.
#[derive(Default)]
struct BuildState {
    hasher: HashStrategy,
    /// Build hooks and transitive URLs can introduce additional hashes.
    caches: ByHashPolicy<Arc<BuildCaches>>,
    build_arena: BuildArena<SourceBuild>,
}

impl BuildState {
    fn new(hasher: &HashStrategy, build_arena: BuildArena<SourceBuild>) -> Self {
        Self {
            hasher: hasher.clone(),
            caches: ByHashPolicy::default(),
            build_arena,
        }
    }

    fn caches_for(&self, hasher: &HashStrategy) -> Arc<BuildCaches> {
        self.caches.get_or_init(hasher, Arc::default)
    }
}

/// Shared state used during resolution and installation.
#[derive(Default, Clone)]
pub struct SharedState {
    /// The resolved Git references.
    git: GitResolver,
    /// The discovered capabilities for each registry index.
    capabilities: IndexCapabilities,
    /// Metadata for the runtime requirements.
    index: InMemoryIndex,
    /// Wheels prepared for the runtime environment.
    in_flight: InFlight,
    /// Keep prepared PEP 517 metadata available across locking and installation.
    build_arena: BuildArena<SourceBuild>,
    /// Build metadata and downloads are private to this resolution scope.
    builds: Arc<ByHashPolicy<Arc<BuildState>>>,
}

impl SharedState {
    fn build_state(&self, hasher: &HashStrategy) -> Arc<BuildState> {
        self.builds.get_or_init(hasher, || {
            Arc::new(BuildState::new(hasher, self.build_arena.clone()))
        })
    }

    /// Fork the [`SharedState`], creating a new in-memory index and in-flight cache.
    ///
    /// State that is universally applicable (like the Git resolver and index capabilities)
    /// are retained.
    #[must_use]
    fn fork(&self) -> Self {
        Self {
            git: self.git.clone(),
            capabilities: self.capabilities.clone(),
            build_arena: self.build_arena.clone(),
            ..Default::default()
        }
    }

    /// Return the [`GitResolver`] used by the [`SharedState`].
    pub fn git(&self) -> &GitResolver {
        &self.git
    }

    /// Return the [`InMemoryIndex`] used by the [`SharedState`].
    pub fn index(&self) -> &InMemoryIndex {
        &self.index
    }

    /// Return mutable access to the index owner. Removing cached entries additionally requires
    /// exclusive access to the index's shared storage.
    fn index_mut(&mut self) -> &mut InMemoryIndex {
        &mut self.index
    }

    /// Return the [`InFlight`] used by the [`SharedState`].
    pub fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }
}

/// A [`SharedState`] instance to use for universal resolution.
#[derive(Default, Clone)]
pub struct UniversalState(SharedState);

impl std::ops::Deref for UniversalState {
    type Target = SharedState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl UniversalState {
    /// Return mutable access to the index owner between lock operations.
    pub fn index_mut(&mut self) -> &mut InMemoryIndex {
        self.0.index_mut()
    }

    /// Fork the [`UniversalState`] to create a [`PlatformState`].
    pub fn fork(&self) -> PlatformState {
        PlatformState(self.0.fork())
    }
}

/// A [`SharedState`] instance to use for platform-specific resolution.
#[derive(Default, Clone)]
pub struct PlatformState(SharedState);

impl std::ops::Deref for PlatformState {
    type Target = SharedState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PlatformState {
    /// A different interpreter can produce different build metadata and wheels.
    #[must_use]
    pub fn fork_for_interpreter(&self) -> Self {
        Self(self.0.fork())
    }

    /// Fork the [`PlatformState`] to create a [`UniversalState`].
    pub fn fork(&self) -> UniversalState {
        UniversalState(self.0.fork())
    }
}
