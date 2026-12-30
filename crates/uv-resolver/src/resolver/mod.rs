//! Given a set of requirements, find a set of compatible packages.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::ops::Bound;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;
use std::{mem, thread};

use either::Either;
use futures::{FutureExt, StreamExt};
use itertools::Itertools;
use papaya::{HashMap, ResizeMode};
use pubgrub::{ConflictId, Id, IncompatibilityArena, Ranges, State, Term};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::mpsc::{self, Receiver};
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{Level, debug, info, instrument, trace, warn};

use uv_configuration::{Constraints, DependencyModifiers, IndexStrategy};
use uv_distribution::{
    ArchiveMetadata, DistributionDatabase, Metadata, supported_variant_properties,
};
use uv_distribution_types::{
    BuiltDist, DerivationChain, DirectorySourceDist, Dist, DistErrorKind, Identifier,
    IndexCapabilities, IndexLocations, IndexMetadata, IndexUrl, InstalledDist, Name, RemoteSource,
    RequestedDist, Requirement, RequiresPython, ResolutionRecorder, ResolvedDist, SourceDist,
    SupportedVariantProperties, VariantsJsonContent, VersionOrUrlRef,
};
use uv_git::GitResolver;
use uv_normalize::PackageName;
use uv_pep440::{MIN_VERSION, Version, VersionSpecifiers, release_specifiers_to_ranges};
use uv_pep508::{
    MarkerEnvironment, MarkerExpression, MarkerOperator, MarkerTree, MarkerValueString,
};
use uv_platform_tags::{IncompatibleTag, TagCompatibility, Tags};
use uv_preview::PreviewFeature;
use uv_pypi_types::{
    ConflictItem, ConflictItemRef, ConflictKind, ConflictKindRef, Conflicts, ParsedUrl,
    VerbatimParsedUrl,
};
use uv_resolver_types::{PackageNodeKind, VariantsJsonMetadataError};
use uv_static::EnvVars;
use uv_torch::TorchStrategy;
use uv_types::{BuildContext, HashStrategy, InstalledPackagesProvider};
use uv_warnings::warn_user_once;

use crate::candidate_selector::{Candidate, CandidateDist, CandidateSelector};
use crate::dependency_provider::UvDependencyProvider;
use crate::error::{NoSolutionError, ResolveError, derivation_tree_packages};
use crate::fork_indexes::ForkIndexes;
use crate::fork_urls::ForkUrls;
use crate::manifest::Manifest;
use crate::pins::FilePins;
use crate::preferences::{PackagePreferences, Preferences};
use crate::prioritized_distribution::{
    CompatibleDist, IncompatibleDist, IncompatibleSource, IncompatibleWheel, PrioritizedDist,
    PythonRequirementKind, RegistryVariantsJson, implied_markers,
};
use crate::pubgrub::{
    DependencySource, PubGrubDependency, PubGrubPackage, PubGrubPackageInner, PubGrubPriorities,
    PubGrubPython, Range,
};
use crate::python_requirement::PythonRequirement;
use crate::resolution::{ResolutionGraphBuilder, ResolverOutput};
use crate::resolution_mode::ResolutionStrategy;
use crate::resolved::ResolvedDistRef;
pub(crate) use crate::resolver::availability::{
    ResolverVersion, UnavailablePackage, UnavailableReason, UnavailableVersion,
    UnsatisfiableRequirement,
};
use crate::resolver::batch_prefetch::BatchPrefetcher;
use crate::resolver::derivation::DerivationChainBuilder;
pub use crate::resolver::environment::ResolverEnvironment;
use crate::resolver::environment::{fork_by_marker, fork_version_by_python_requirement};
use crate::resolver::expansion::ExpansionCache;
pub(crate) use crate::resolver::fork_map::{ForkMap, ForkSet};
pub use crate::resolver::index::InMemoryIndex;
use crate::resolver::index::ParsedVariantsJsonResponse;
use crate::resolver::indexes::Indexes;
use crate::resolver::package_source::PackageSource;
use crate::resolver::prefetch::{Prefetch, Prefetches};
pub use crate::resolver::provider::{
    DefaultResolverProvider, MetadataResponse, PackageVersionsResult, ResolverProvider,
    VariantsJsonResponse, VersionsResponse, WheelMetadataResult,
};
use crate::resolver::provider::{classify_metadata_error, classify_wheel_metadata_error};
pub use crate::resolver::reporter::Reporter;
use crate::resolver::requests::{MetadataRequest, MetadataRequests};
pub(crate) use crate::resolver::requests::{RegisteredMetadata, RegisteredVariantsJson};
use crate::resolver::requirements::{RequirementContext, RequirementExpander};
use crate::resolver::system::SystemDependency;
pub(crate) use crate::resolver::urls::Urls;
use crate::universal_marker::UniversalMarker;
use crate::yanks::AllowedYanks;
use crate::{DependencyMode, Exclusions, FlatIndex, Options, ResolutionMode, VersionMap, marker};
pub(crate) use provider::MetadataUnavailable;
pub(crate) use resolution::{
    Resolution, ResolutionDependencyEdge, ResolutionNode, ResolutionNodeId, ResolutionPackage,
    SelectedDistribution,
};
use uv_configuration::ForkStrategy;

mod availability;
mod batch_prefetch;
mod derivation;
mod environment;
mod expansion;
mod fork_map;
mod index;
mod indexes;
mod package_source;
mod prefetch;
mod provider;
mod reporter;
mod requests;
mod requirements;
mod resolution;
mod system;
mod urls;

/// The number of conflicts a package may accumulate before we re-prioritize and backtrack.
const CONFLICT_THRESHOLD: usize = 5;

pub struct Resolver<Provider: ResolverProvider, InstalledPackages: InstalledPackagesProvider> {
    state: ResolverState<InstalledPackages>,
    provider: Provider,
}

/// State that is shared between the prefetcher and the PubGrub solver during
/// resolution, across all forks.
struct ResolverState<InstalledPackages: InstalledPackagesProvider> {
    recorder: Option<ResolutionRecorder>,
    project: Option<PackageName>,
    requirements: Vec<Requirement>,
    constraints: Constraints,
    modifiers: DependencyModifiers,
    preferences: Preferences,
    git: GitResolver,
    capabilities: IndexCapabilities,
    locations: IndexLocations,
    exclusions: Exclusions,
    urls: Urls,
    indexes: Indexes,
    dependency_mode: DependencyMode,
    hasher: HashStrategy,
    env: ResolverEnvironment,
    // The environment of the current Python interpreter.
    current_environment: MarkerEnvironment,
    tags: Option<Tags>,
    variants_target: Option<SupportedVariantProperties>,
    python_requirement: PythonRequirement,
    conflicts: Conflicts,
    workspace_members: BTreeSet<PackageName>,
    selector: CandidateSelector,
    index: InMemoryIndex,
    installed_packages: InstalledPackages,
    // Papaya's maps are large on Windows, so box them to keep resolver futures small.
    /// Incompatibilities for packages that are entirely unavailable.
    unavailable_packages: Box<HashMap<PackageName, UnavailablePackage>>,
    /// Incompatibilities for packages that are unavailable at specific versions.
    incomplete_packages: Box<HashMap<PackageName, HashMap<Version, MetadataUnavailable>>>,
    /// The options that were used to configure this resolver.
    options: Options,
    /// The reporter to use for this resolver.
    reporter: Option<Arc<dyn Reporter>>,
}

/// The result of checking a candidate version's wheel variants.
#[derive(Default)]
struct WheelVariantSelection<'a> {
    /// The first distribution we can use, with variant compatibility applied.
    distribution: Option<Cow<'a, PrioritizedDist>>,
    /// Why we couldn't check all the variants, even if we found a usable distribution.
    unavailable: Option<MetadataUnavailable>,
}

impl<'a, Context: BuildContext, InstalledPackages: InstalledPackagesProvider>
    Resolver<DefaultResolverProvider<'a, Context>, InstalledPackages>
{
    /// Initialize a new resolver using the default backend doing real requests.
    ///
    /// Reads the flat index entries.
    ///
    /// # Marker environment
    ///
    /// The marker environment is optional.
    ///
    /// When a marker environment is not provided, the resolver is said to be
    /// in "universal" mode. When in universal mode, the resolution produced
    /// may contain multiple versions of the same package. And thus, in order
    /// to use the resulting resolution, there must be a "universal"-aware
    /// reader of the resolution that knows to exclude distributions that can't
    /// be used in the current environment.
    ///
    /// When a marker environment is provided, the resolver is in
    /// "non-universal" mode, which corresponds to standard `pip` behavior that
    /// works only for a specific marker environment.
    pub fn new(
        manifest: Manifest,
        options: Options,
        python_requirement: &'a PythonRequirement,
        env: ResolverEnvironment,
        current_environment: &MarkerEnvironment,
        conflicts: Conflicts,
        tags: Option<&'a Tags>,
        flat_index: &'a FlatIndex,
        index: &'a InMemoryIndex,
        hasher: &'a HashStrategy,
        build_context: &'a Context,
        installed_packages: InstalledPackages,
        database: DistributionDatabase<'a, Context>,
    ) -> Result<Self, ResolveError> {
        let provider = DefaultResolverProvider::new(
            database,
            flat_index,
            tags,
            python_requirement.target(),
            AllowedYanks::from_manifest(&manifest, &env, options.dependency_mode),
            hasher,
            options.exclude_newer.clone(),
            build_context.locations(),
            build_context.build_options(),
            build_context.capabilities(),
            options.minimum_libc_version,
        );

        Ok(Self::new_custom_io(
            manifest,
            options,
            hasher,
            env,
            current_environment,
            tags.cloned(),
            build_context.variants_target().cloned(),
            python_requirement,
            conflicts,
            index,
            build_context.git(),
            build_context.capabilities(),
            build_context.locations(),
            provider,
            installed_packages,
        ))
    }
}

impl<Provider: ResolverProvider, InstalledPackages: InstalledPackagesProvider>
    Resolver<Provider, InstalledPackages>
{
    /// Initialize a new resolver using a user provided backend.
    pub fn new_custom_io(
        manifest: Manifest,
        options: Options,
        hasher: &HashStrategy,
        env: ResolverEnvironment,
        current_environment: &MarkerEnvironment,
        tags: Option<Tags>,
        variants_target: Option<SupportedVariantProperties>,
        python_requirement: &PythonRequirement,
        conflicts: Conflicts,
        index: &InMemoryIndex,
        git: &GitResolver,
        capabilities: &IndexCapabilities,
        locations: &IndexLocations,
        provider: Provider,
        installed_packages: InstalledPackages,
    ) -> Self {
        let state = ResolverState {
            index: index.clone(),
            git: git.clone(),
            capabilities: capabilities.clone(),
            selector: CandidateSelector::for_resolution(&options, &manifest, &env),
            dependency_mode: options.dependency_mode,
            urls: Urls::from_manifest(&manifest, &env, git, options.dependency_mode),
            indexes: Indexes::from_manifest(
                &manifest,
                &env,
                options.dependency_mode,
                python_requirement,
            ),
            recorder: manifest.recorder.clone(),
            project: manifest.project,
            workspace_members: manifest
                .workspace_members
                .unwrap_or_default()
                .into_keys()
                .collect(),
            requirements: manifest.requirements,
            constraints: manifest
                .constraints
                .with_recorder(manifest.recorder.clone()),
            modifiers: manifest.modifiers.with_recorder(manifest.recorder.clone()),
            preferences: manifest.preferences,
            exclusions: manifest.exclusions,
            hasher: hasher.clone(),
            locations: locations.clone(),
            env,
            current_environment: current_environment.clone(),
            tags,
            variants_target,
            python_requirement: python_requirement.clone(),
            conflicts,
            installed_packages,
            unavailable_packages: Box::default(),
            incomplete_packages: Box::default(),
            options,
            reporter: None,
        };
        Self { state, provider }
    }

    /// Set the [`Reporter`] to use for this installer.
    #[must_use]
    pub fn with_reporter(self, reporter: Arc<dyn Reporter>) -> Self {
        Self {
            state: ResolverState {
                reporter: Some(reporter.clone()),
                ..self.state
            },
            provider: self
                .provider
                .with_reporter(reporter.into_distribution_reporter()),
        }
    }

    /// Resolve a set of requirements into a set of pinned versions.
    pub async fn resolve(self) -> Result<ResolverOutput, ResolveError> {
        let state = Arc::new(self.state);
        let provider = Arc::new(self.provider);

        // A channel to fetch package metadata (e.g., given `flask`, fetch all versions) and version
        // metadata (e.g., given `flask==1.0.0`, fetch the metadata for that version).
        // Channel size is set large to accommodate batch prefetching.
        let (request_sink, request_stream) = mpsc::channel(300);
        let requests =
            MetadataRequests::new(state.index.clone(), request_sink, state.recorder.clone());

        // Run the fetcher.
        let requests_fut = state.clone().fetch(provider.clone(), request_stream).fuse();

        // Spawn the PubGrub solver on a dedicated thread.
        let solver = state.clone();
        let (tx, rx) = oneshot::channel();
        thread::Builder::new()
            .name("uv-resolver".into())
            .spawn(move || {
                let result = solver.solve(&requests);

                // This may fail if the main thread returned early due to an error.
                let _ = tx.send(result);
            })
            .unwrap();

        let resolve_fut = async move { rx.await.map_err(|_| ResolveError::ChannelClosed) };

        // Wait for both to complete.
        let ((), resolution) = tokio::try_join!(requests_fut, resolve_fut)?;

        state.on_complete();
        resolution
    }
}

impl<InstalledPackages: InstalledPackagesProvider> ResolverState<InstalledPackages> {
    #[instrument(skip_all)]
    fn solve(self: Arc<Self>, requests: &MetadataRequests) -> Result<ResolverOutput, ResolveError> {
        debug!(
            "Solving with installed Python version: {}",
            self.python_requirement.exact()
        );
        debug!(
            "Solving with target Python version: {}",
            self.python_requirement.target()
        );
        if !self.options.exclude_newer.is_empty() {
            debug!("Solving with exclude-newer: {}", self.options.exclude_newer);
        }

        if self.env.marker_environment().is_some() || self.conflicts.is_empty() {
            let (resolutions, _) = match self.solve_attempt(&self.conflicts, false, requests) {
                Ok(result) => result,
                Err(SolveAttemptError::Fatal(err)) => return Err(err),
                Err(SolveAttemptError::Promote(_)) => unreachable!(),
            };
            if resolutions.num_forks() > 1 {
                info!(
                    "Solved your requirements for {} environments",
                    resolutions.num_forks()
                );
            }
            return resolutions.finish(
                self.requirements.clone(),
                self.constraints.clone(),
                self.modifiers.clone(),
                self.python_requirement.target().clone(),
                &self.conflicts,
                self.selector.resolution_strategy(),
                self.options.clone(),
            );
        }

        // Start with only the conflict sets that cannot be deferred: project-level conflicts,
        // conflict sets already split in initial lockfile forks, and conflict sets referenced as
        // explicit URL/index fork selectors. All remaining conflict sets are tried unsplit first
        // and promoted only if resolution fails on them or verification shows they could affect
        // any selected package's version, source, or fork structure.
        let mut active = self.initial_active_conflicts()?;

        loop {
            let active_conflicts = self.active_conflicts_from_mask(&active);
            let has_skipped = active.iter().any(|&is_active| !is_active);
            match self.solve_attempt(&active_conflicts, has_skipped, requests) {
                Ok((resolutions, evidence)) => {
                    if has_skipped {
                        let promoted = self.verify_skipped_conflicts(&active, &evidence);
                        if !promoted.is_empty() {
                            debug!(
                                "Promoting {} conflict set(s) after verifying unsplit resolution",
                                promoted.len()
                            );
                            for idx in promoted {
                                active[idx] = true;
                            }
                            close_conflict_components(&self.conflicts, &mut active);
                            continue;
                        }
                        debug!(
                            "Verified {} skipped conflict set(s) do not affect resolution",
                            active.iter().filter(|&&is_active| !is_active).count()
                        );
                    }

                    if resolutions.num_forks() > 1 {
                        info!(
                            "Solved your requirements for {} environments",
                            resolutions.num_forks()
                        );
                    }
                    return resolutions.finish(
                        self.requirements.clone(),
                        self.constraints.clone(),
                        self.modifiers.clone(),
                        self.python_requirement.target().clone(),
                        &active_conflicts,
                        self.selector.resolution_strategy(),
                        self.options.clone(),
                    );
                }
                Err(SolveAttemptError::Promote(promoted)) => {
                    debug!(
                        "Promoting {} conflict set(s) after unsplit conflict",
                        promoted.len()
                    );
                    for idx in promoted {
                        active[idx] = true;
                    }
                    close_conflict_components(&self.conflicts, &mut active);
                }
                Err(SolveAttemptError::Fatal(err)) => return Err(err),
            }
        }
    }

    /// Run one full solver attempt with the given subset of active conflict sets.
    fn solve_attempt(
        &self,
        active_conflicts: &Conflicts,
        collect_evidence: bool,
        requests: &MetadataRequests,
    ) -> Result<(ResolutionGraphBuilder<'_>, Vec<ForkConflictEvidence>), SolveAttemptError> {
        let mut visited = FxHashSet::default();

        let root = PubGrubPackage::from(PubGrubPackageInner::Root(self.project.clone()));
        let pubgrub = State::init(root.clone(), MIN_VERSION.clone());
        let prefetcher = BatchPrefetcher::new(self.capabilities.clone(), requests.clone());
        let mut state = ForkState::new(
            pubgrub,
            self.env.clone(),
            self.python_requirement.clone(),
            prefetcher,
        );
        // Pending forks keep solver checkpoints; the active branch exclusively owns the arena.
        let mut incompatibility_arena = state.pubgrub.take_incompatibility_arena();
        let mut preferences = self.preferences.clone();
        let mut forked_states = self.env.initial_forked_states(state)?;

        // Fork before choosing an index, but only if the unpinned requirement spans
        // both sides of the pin in this environment. The lock can supply initial
        // forks from a previous resolution even after the pin changes.
        //
        // As with dependency forks, marker overlap can overestimate reachability.
        // For example, `sys_platform == 'linux'` and `sys_platform not in 'linux,darwin'`
        // can appear compatible. A parent and its dependency can also each overlap
        // the fork without overlapping each other. Either can cause a default-index
        // lookup for a package that's only needed on a different index.
        for &(marker, requested) in &self.indexes.fork_markers {
            for state in std::mem::take(&mut forked_states) {
                if let Some((with, without)) = fork_by_marker(&state.env, marker)
                    && with.included_by_marker(requested)
                    && without.included_by_marker(requested)
                {
                    forked_states.push(state.clone().with_env(without));
                    forked_states.push(state.with_env(with));
                } else {
                    forked_states.push(state);
                }
            }
        }

        // Apply the same Python-bound scheduling used for dependency-created forks. Since states
        // are popped from the end of the stack, sort lower Python bounds last for `fewest` and
        // higher Python bounds last for `requires-python`. There's no `cmp_upper_bounds` tiebreak
        // here: it counts upper-bounded specifiers among a fork's dependencies, which an initial
        // state doesn't have yet.
        match (self.options.fork_strategy, self.options.resolution_mode) {
            (ForkStrategy::Fewest, _) | (_, ResolutionMode::Lowest) => {
                forked_states.sort_by(|a, b| cmp_requires_python(&a.env, &b.env).reverse());
            }
            (ForkStrategy::RequiresPython, _) => {
                forked_states.sort_by(|a, b| cmp_requires_python(&a.env, &b.env));
            }
        }
        let mut forked_states: Vec<_> = forked_states
            .into_iter()
            .map(|state| PendingFork {
                state: Rc::new(state),
                action: ForkAction::Initial,
            })
            .collect();
        let mut resolutions = ResolutionGraphBuilder::new(
            self.project.as_ref(),
            &self.workspace_members,
            &self.preferences,
            &self.hasher,
            &self.index,
            &self.git,
        );
        let mut evidence = Vec::new();

        let mut expansions = ExpansionCache::default();
        'FORK: while let Some(fork) = forked_states.pop() {
            requests.fork()?;
            if !forked_states.is_empty() {
                expansions.enable();
            }

            let mut directories = SelectedDirectories::default();
            let mut state = match self.materialize_fork(
                fork,
                incompatibility_arena,
                requests,
                collect_evidence,
            ) {
                Ok(state) => state,
                Err(err) => {
                    if collect_evidence && is_conflict_recoverable_error(&err) {
                        let promoted =
                            self.skipped_conflict_sets_for_error(&err, active_conflicts, None);
                        if !promoted.is_empty() {
                            return Err(SolveAttemptError::Promote(promoted));
                        }
                    }
                    return Err(SolveAttemptError::Fatal(err));
                }
            };
            if let Some(split) = state.env.end_user_fork_display() {
                let requires_python = state.python_requirement.target();
                debug!("Solving {split} (requires-python: {requires_python:?})");
            }
            let start = Instant::now();
            loop {
                let continuation = mem::take(&mut state.continuation);
                let (highest_priority_pkg, initial_version) = match continuation {
                    ForkContinuation::SelectVersion { package } => (package, None),
                    ForkContinuation::UseVersion { package, version } => (package, Some(version)),
                    ForkContinuation::Propagate => {
                        // Run unit propagation.
                        let result = state.pubgrub.unit_propagation(state.next);
                        match result {
                            Err(err) => {
                                if collect_evidence {
                                    let promoted = self.skipped_conflict_sets_for_no_solution(
                                        &err,
                                        &state,
                                        active_conflicts,
                                    );
                                    if !promoted.is_empty() {
                                        return Err(SolveAttemptError::Promote(promoted));
                                    }
                                }
                                // If unit propagation failed, there is no solution.
                                return Err(SolveAttemptError::Fatal(self.convert_no_solution_err(
                                    err,
                                    state.fork_urls,
                                    state.fork_indexes,
                                    &state.known_versions.0,
                                    state.env,
                                    self.current_environment.clone(),
                                    &visited,
                                )));
                            }
                            Ok(conflicts) => {
                                for (affected, incompatibility) in conflicts {
                                    // Conflict tracking: If there was a conflict, track affected and
                                    // culprit for all root cause incompatibilities
                                    state.record_conflict(
                                        affected,
                                        None,
                                        &incompatibility,
                                        collect_evidence,
                                    );
                                }
                            }
                        }

                        // Pre-visit all candidate packages, to allow metadata to be fetched in parallel.
                        if self.dependency_mode.is_transitive() {
                            self.pre_visit(&mut state, &preferences, requests)?;
                        }

                        state.reprioritize_conflicts();

                        trace!(
                            "Assigned packages: {}",
                            state
                                .pubgrub
                                .partial_solution
                                .extract_solution()
                                .filter(|(p, _)| !state.pubgrub.package_store[*p].is_proxy())
                                .map(|(p, v)| format!("{}=={}", state.pubgrub.package_store[p], v))
                                .join(", ")
                        );
                        // Choose a package.
                        // We aren't allowed to use the term intersection as it would extend the
                        // mutable borrow of `state`.
                        let Some((highest_priority_pkg, _)) =
                            state.pubgrub.partial_solution.pick_highest_priority_pkg(
                                |id, _range| state.priorities.get(&state.pubgrub.package_store[id]),
                            )
                        else {
                            // All packages have been assigned, the fork has been successfully resolved
                            if tracing::enabled!(Level::DEBUG) {
                                state.prefetcher.log_tried_versions();
                            }
                            debug!(
                                "{} resolution took {:.3}s",
                                state.env,
                                start.elapsed().as_secs_f32()
                            );

                            let (resolution, fork_evidence, mut arena) =
                                state.into_resolution(collect_evidence);
                            if let Some(fork_evidence) = fork_evidence {
                                evidence.push(fork_evidence);
                            }
                            if let Some(next) = forked_states.last() {
                                arena.rewind_to(&next.state.pubgrub);
                            } else {
                                // Release the final arena before merging the completed graph.
                                arena = IncompatibilityArena::default();
                            }
                            incompatibility_arena = arena;

                            // Let later forks reuse these versions, giving pins from the lockfile
                            // precedence when the preferences would otherwise tie.
                            //
                            // With `lowest-direct`, a transitive dependency in this fork could be a
                            // direct dependency in the next, where we'd prefer the lowest version.
                            if !forked_states.is_empty()
                                && matches!(
                                    self.options.resolution_mode,
                                    ResolutionMode::Lowest | ResolutionMode::Highest
                                )
                            {
                                let marker = resolution
                                    .env
                                    .try_universal_markers()
                                    .unwrap_or(UniversalMarker::TRUE);
                                for (package, version) in &resolution.nodes {
                                    preferences.insert_fork(
                                        package.name.clone(),
                                        package.index.clone(),
                                        marker,
                                        version,
                                    );
                                }
                            }

                            if tracing::enabled!(Level::DEBUG)
                                && let Some(env) = resolution.env.end_user_fork_display()
                            {
                                let packages: FxHashSet<_> = resolution
                                    .nodes
                                    .iter()
                                    .map(|(package, _)| &package.name)
                                    .collect();
                                debug!(
                                    "Distinct solution for {env} with {} package(s)",
                                    packages.len()
                                );
                            }
                            resolution.trace_resolution();
                            resolutions.push(resolution)?;
                            continue 'FORK;
                        };
                        trace!(
                            "Chose package for decision: {}. remaining choices: {}",
                            state.pubgrub.package_store[highest_priority_pkg],
                            state
                                .pubgrub
                                .partial_solution
                                .undecided_packages()
                                .filter(|(p, _)| !state.pubgrub.package_store[**p].is_proxy())
                                .map(|(p, _)| state.pubgrub.package_store[*p].to_string())
                                .join(", ")
                        );

                        (highest_priority_pkg, None)
                    }
                };

                state.next = highest_priority_pkg;

                // TODO(charlie): Remove as many usages of `next_package` as we can.
                let next_id = state.next;
                let next_package = &state.pubgrub.package_store[state.next];

                let source =
                    PackageSource::from_fork(next_package, &state.fork_urls, &state.fork_indexes);

                // Consider:
                // ```toml
                // dependencies = [
                //   "iniconfig == 1.1.1 ; python_version < '3.12'",
                //   "iniconfig @ https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl ; python_version >= '3.12'",
                // ]
                // ```
                // In the `python_version < '3.12'` case, we haven't pre-visited `iniconfig` yet,
                // since we weren't sure whether it might also be a URL requirement when
                // transforming the requirements. For that case, we do another request here
                // (idempotent due to caching).
                self.request_package(next_package, source, Some(&directories), requests)?;

                let version = if let Some(version) = initial_version {
                    version
                } else {
                    let range = state
                        .pubgrub
                        .partial_solution
                        .term_intersection_for_package(next_id)
                        .and_then(|term| match term {
                            Term::Positive(range) => Some(range),
                            Term::Negative(_) => None,
                        })
                        .expect("a package was chosen but we don't have a positive term");

                    // Within a fixed resolver environment, an implicit registry candidate is
                    // stable for a given range and pre-release policy. Avoid repeating candidate
                    // selection when PubGrub revisits an identical decision after backtracking.
                    let cache_selected_version = match source {
                        PackageSource::Registry(None) => true,
                        PackageSource::Url(_) | PackageSource::Registry(Some(_)) => false,
                    };
                    let decision = if cache_selected_version
                        && let Some((selected_range, version)) =
                            state.selected_versions.get(&next_id)
                        && selected_range == range
                    {
                        Some(ResolverVersion::Unforked(version.clone()))
                    } else {
                        let decision = self.choose_version(
                            next_package,
                            next_id,
                            source,
                            range,
                            &mut state.pins,
                            &mut directories,
                            &preferences,
                            &state.env,
                            &state.python_requirement,
                            &state.pubgrub,
                            &mut visited,
                            requests,
                        )?;

                        if cache_selected_version
                            && let Some(ResolverVersion::Unforked(version)) = &decision
                        {
                            state
                                .selected_versions
                                .insert(next_id, (range.clone(), version.clone()));
                        }

                        decision
                    };

                    // Pick the next compatible version.
                    let Some(version) = decision else {
                        debug!("No compatible version found for: {next_package}");

                        if let PubGrubPackageInner::Package { name, .. } = &**next_package {
                            if collect_evidence {
                                state.conflicted_packages.insert(name.clone());
                            }
                            // Check if the decision was due to the package being unavailable
                            if let Some(reason) = self.unavailable_packages.pin().get(name) {
                                state.pubgrub.add_unavailable(
                                    next_id,
                                    range.clone(),
                                    UnavailableReason::Package(reason.clone()),
                                );
                                continue;
                            }
                        }

                        if collect_evidence {
                            if let Some(name) = next_package.name_no_root() {
                                state.conflicted_packages.insert(name.clone());
                            }
                        }
                        state.pubgrub.add_no_versions(next_id, range.clone());
                        continue;
                    };

                    let version = match version {
                        ResolverVersion::Unforked(version) => version,
                        ResolverVersion::Forked(forks) => {
                            if collect_evidence
                                && let PubGrubPackageInner::Package { name, kind, .. } =
                                    &**next_package
                            {
                                state
                                    .forked_packages
                                    .insert((name.clone(), kind.clone()));
                            }
                            incompatibility_arena = state.pubgrub.take_incompatibility_arena();
                            forked_states.extend(Self::version_forks_to_fork_states(state, forks));
                            continue 'FORK;
                        }
                        ResolverVersion::Unavailable(version, reason) => {
                            if collect_evidence {
                                if let Some(name) = next_package.name_no_root() {
                                    state.conflicted_packages.insert(name.clone());
                                }
                            }
                            state.add_unavailable_version(
                                version,
                                reason,
                                &self.index,
                                &self.installed_packages,
                            );
                            continue;
                        }
                    };

                    // Only consider registry packages for prefetch.
                    if let PackageSource::Registry(index) = source {
                        state.prefetcher.prefetch_batches(
                            next_package,
                            index,
                            &version,
                            range,
                            state
                                .pubgrub
                                .partial_solution
                                .unchanging_term_for_package(next_id),
                            &state.python_requirement,
                            &self.selector,
                            &state.env,
                        )?;
                    }

                    version
                };

                state.prefetcher.version_tried(next_package, &version);

                self.on_progress(next_package, &version);

                if state
                    .added_dependencies
                    .get(&next_id)
                    .is_some_and(|versions| versions.contains(&version))
                {
                    // `dep_incompats` are already in `incompatibilities` so we know there are not satisfied
                    // terms and can add the decision directly.
                    state
                        .pubgrub
                        .partial_solution
                        .add_decision(next_id, version);
                    continue;
                }

                // Retrieve that package dependencies.
                let forked_deps = self.get_dependencies_forking(
                    &mut expansions,
                    next_id,
                    next_package,
                    &version,
                    &state.pins,
                    &state.env,
                    &state.python_requirement,
                    &state.pubgrub,
                    active_conflicts,
                )?;

                match forked_deps {
                    ForkedDependencies::Unavailable(reason) => {
                        if collect_evidence {
                            if let Some(name) = next_package.name_no_root() {
                                state.conflicted_packages.insert(name.clone());
                            }
                        }
                        // Then here, if we get a reason that we consider unrecoverable, we should
                        // show the derivation chain.
                        let versions = state.widen_version_to_gap(
                            &version,
                            &self.index,
                            &self.installed_packages,
                        );
                        state.pubgrub.add_unavailable(
                            next_id,
                            versions,
                            UnavailableReason::Version(reason),
                        );
                    }
                    ForkedDependencies::Unforked(dependencies) => {
                        state
                            .added_dependencies
                            .entry(next_id)
                            .or_default()
                            .insert(version.clone());

                        // Enrich the state with any URLs, etc.
                        if let Err(err) = state
                            .visit_package_version_dependencies(
                                next_id,
                                &version,
                                &self.urls,
                                &self.indexes,
                                &dependencies,
                                &self.git,
                                &self.workspace_members,
                                self.selector.resolution_strategy(),
                                collect_evidence,
                            )
                            .map_err(|err| {
                                enrich_dependency_error(err, next_id, &version, &state.pubgrub)
                            })
                        {
                            if collect_evidence && is_conflict_recoverable_error(&err) {
                                let promoted = self.skipped_conflict_sets_for_error(
                                    &err,
                                    active_conflicts,
                                    Some((&state, next_id)),
                                );
                                if !promoted.is_empty() {
                                    return Err(SolveAttemptError::Promote(promoted));
                                }
                            }
                            return Err(SolveAttemptError::Fatal(err));
                        }

                        // Emit a request to fetch the metadata for each registry package.
                        if let Err(err) = self
                            .visit_dependencies(
                                &dependencies,
                                &state.fork_urls,
                                &state.fork_indexes,
                                requests,
                            )
                            .map_err(|err| {
                                enrich_dependency_error(err, next_id, &version, &state.pubgrub)
                            })
                        {
                            if collect_evidence && is_conflict_recoverable_error(&err) {
                                let promoted = self.skipped_conflict_sets_for_error(
                                    &err,
                                    active_conflicts,
                                    Some((&state, next_id)),
                                );
                                if !promoted.is_empty() {
                                    return Err(SolveAttemptError::Promote(promoted));
                                }
                            }
                            return Err(SolveAttemptError::Fatal(err));
                        }

                        // Add the dependencies to the state.
                        state.add_package_version_dependencies(
                            next_id,
                            &version,
                            dependencies,
                            &self.index,
                            &self.installed_packages,
                            collect_evidence,
                        );
                    }
                    ForkedDependencies::Forked {
                        mut forks,
                        diverging_packages,
                    } => {
                        if collect_evidence
                            && let PubGrubPackageInner::Package { name, kind, .. } =
                                &**next_package
                        {
                            state
                                .forked_packages
                                .insert((name.clone(), kind.clone()));
                        }
                        state
                            .added_dependencies
                            .entry(next_id)
                            .or_default()
                            .insert(version.clone());

                        debug!(
                            "Pre-fork {} took {:.3}s",
                            state.env,
                            start.elapsed().as_secs_f32()
                        );

                        // Prioritize the forks.
                        match (self.options.fork_strategy, self.options.resolution_mode) {
                            (ForkStrategy::Fewest, _) | (_, ResolutionMode::Lowest) => {
                                // Prefer solving forks with lower Python bounds, since they're more
                                // likely to produce solutions that work for forks with higher
                                // Python bounds (whereas the inverse is not true).
                                forks.sort_by(|a, b| {
                                    a.cmp_requires_python(b)
                                        .reverse()
                                        .then_with(|| a.cmp_upper_bounds(b))
                                });
                            }
                            (ForkStrategy::RequiresPython, _) => {
                                // Otherwise, prefer solving forks with higher Python bounds, since
                                // we want to prioritize choosing the latest-compatible package
                                // version for each Python version.
                                forks.sort_by(|a, b| {
                                    a.cmp_requires_python(b).then_with(|| a.cmp_upper_bounds(b))
                                });
                            }
                        }

                        if let Err(err) = self
                            .prefetch_forks(&state, &forks, requests)
                            .map_err(|err| {
                                enrich_dependency_error(err, next_id, &version, &state.pubgrub)
                            })
                        {
                            if collect_evidence && is_conflict_recoverable_error(&err) {
                                let promoted = self.skipped_conflict_sets_for_error(
                                    &err,
                                    active_conflicts,
                                    Some((&state, next_id)),
                                );
                                if !promoted.is_empty() {
                                    return Err(SolveAttemptError::Promote(promoted));
                                }
                            }
                            return Err(SolveAttemptError::Fatal(err));
                        }
                        incompatibility_arena = state.pubgrub.take_incompatibility_arena();
                        forked_states.extend(Self::forks_to_fork_states(
                            state,
                            &version,
                            forks,
                            &diverging_packages,
                        ));
                        continue 'FORK;
                    }
                    ForkedDependencies::RequiresPython(requires_python) => {
                        if matches!(self.options.fork_strategy, ForkStrategy::RequiresPython)
                            && state.env.marker_environment().is_none()
                        {
                            let forks = fork_version_by_python_requirement(
                                &requires_python,
                                &state.python_requirement,
                                &state.env,
                            );
                            if !forks.is_empty() {
                                if collect_evidence
                                    && let PubGrubPackageInner::Package { name, kind, .. } =
                                        &**next_package
                                {
                                    state
                                        .forked_packages
                                        .insert((name.clone(), kind.clone()));
                                }
                                debug!(
                                    "Forking Python requirement `{}` on `{}` for {}=={} ({})",
                                    state.python_requirement.target(),
                                    &requires_python,
                                    next_package,
                                    version,
                                    forks
                                        .iter()
                                        .map(ToString::to_string)
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                );

                                // Revisit the version in each fork so its dependencies are added
                                // under the narrowed Python requirement.
                                let forks = forks
                                    .into_iter()
                                    .map(|env| VersionFork {
                                        env,
                                        id: next_id,
                                        version: None,
                                    })
                                    .collect();
                                incompatibility_arena = state.pubgrub.take_incompatibility_arena();
                                forked_states
                                    .extend(Self::version_forks_to_fork_states(state, forks));
                                continue 'FORK;
                            }
                        }

                        if collect_evidence {
                            if let Some(name) = next_package.name_no_root() {
                                state.conflicted_packages.insert(name.clone());
                            }
                        }
                        let versions = state.widen_version_to_gap(
                            &version,
                            &self.index,
                            &self.installed_packages,
                        );
                        state.pubgrub.add_unavailable(
                            next_id,
                            versions,
                            UnavailableReason::Version(UnavailableVersion::RequiresPython(
                                requires_python,
                            )),
                        );
                    }
                }
            }
        }
        drop(incompatibility_arena);

        Ok((resolutions, evidence))
    }

    /// Determine which conflict sets must be active from the outset (cannot be tried unsplit).
    fn initial_active_conflicts(&self) -> Result<Vec<bool>, ResolveError> {
        let initial_fork_items = self.env.initial_fork_conflict_items()?;
        let mut selector_items: crate::FxHashbrownSet<&ConflictItem> =
            self.urls.conflict_selectors().collect();
        selector_items.extend(self.indexes.conflict_selectors());

        let mut active: Vec<bool> = self
            .conflicts
            .iter()
            .map(|set| {
                set.iter().any(|item| {
                    matches!(item.kind(), ConflictKind::Project)
                        || initial_fork_items.contains(item)
                        || selector_items.contains(item)
                })
            })
            .collect();
        close_conflict_components(&self.conflicts, &mut active);
        Ok(active)
    }

    /// Materialize the subset of `self.conflicts` selected by `active`.
    fn active_conflicts_from_mask(&self, active: &[bool]) -> Conflicts {
        let mut conflicts = Conflicts::empty();
        for (set, &is_active) in self.conflicts.iter().zip(active) {
            if is_active {
                conflicts.push(set.clone());
            }
        }
        conflicts
    }

    /// Identify skipped conflict sets implicated by a PubGrub `NoSolution` derivation tree.
    fn skipped_conflict_sets_for_no_solution(
        &self,
        err: &pubgrub::NoSolutionError<UvDependencyProvider>,
        state: &ForkState<'_>,
        active_conflicts: &Conflicts,
    ) -> Vec<usize> {
        let mut implicated_items = crate::FxHashbrownSet::default();
        let mut implicated_names = FxHashSet::default();
        for package in derivation_tree_packages(err) {
            if let Some(item) = package.conflicting_item() {
                implicated_items.insert(item.to_owned());
            }
            if let Some(name) = package.name_no_root() {
                implicated_names.insert(name.clone());
            }
        }

        // Also walk backwards in the current fork's dependency graph from any implicated package
        // name so skipped conflict items reaching a conflicting package are always caught.
        for item in self.ancestor_conflict_items(state, &implicated_names, None) {
            implicated_items.insert(item);
        }

        self.skipped_sets_matching_items(&implicated_items, active_conflicts)
    }

    /// Identify skipped conflict sets implicated by a non-`NoSolution` conflict error (e.g.
    /// conflicting URLs or indexes).
    fn skipped_conflict_sets_for_error(
        &self,
        err: &ResolveError,
        active_conflicts: &Conflicts,
        failing_state: Option<(&ForkState<'_>, Id<PubGrubPackage>)>,
    ) -> Vec<usize> {
        let Some((state, next_id)) = failing_state else {
            // Error occurred while materializing a pending fork; promote all remaining skipped sets.
            return self
                .conflicts
                .iter()
                .enumerate()
                .filter_map(|(idx, set)| {
                    (!active_conflicts.iter().any(|active| active == set)).then_some(idx)
                })
                .collect();
        };

        let mut implicated_items = crate::FxHashbrownSet::default();
        if let Some(pkg_name) = conflict_error_package_name(err) {
            let mut target_names = FxHashSet::default();
            target_names.insert(pkg_name.clone());
            for item in self.ancestor_conflict_items(state, &target_names, Some(next_id)) {
                implicated_items.insert(item);
            }
        }
        let promoted = self.skipped_sets_matching_items(&implicated_items, active_conflicts);
        if !promoted.is_empty() {
            return promoted;
        }

        // Conservative fallback: promote any skipped conflict set whose items were visited in the
        // failing fork.
        let mut visited_items = crate::FxHashbrownSet::default();
        for &pkg_id in state
            .added_dependencies
            .keys()
            .chain(std::iter::once(&next_id))
        {
            if let Some(item) = state.pubgrub.package_store[pkg_id].conflicting_item() {
                visited_items.insert(item.to_owned());
            }
        }
        self.skipped_sets_matching_items(&visited_items, active_conflicts)
    }

    /// Walk backwards through the current fork's PubGrub dependencies from `target_names` to find
    /// all ancestor conflict items.
    fn ancestor_conflict_items(
        &self,
        state: &ForkState<'_>,
        target_names: &FxHashSet<PackageName>,
        extra_parent: Option<Id<PubGrubPackage>>,
    ) -> Vec<ConflictItem> {
        let mut reverse_edges: FxHashMap<PackageName, Vec<Id<PubGrubPackage>>> =
            FxHashMap::default();
        for &parent_id in state.added_dependencies.keys() {
            for dep in state.pubgrub.dependencies(parent_id) {
                if dep.dependent != parent_id {
                    continue;
                }
                if let Some(dep_name) = state.pubgrub.package_store[dep.dependency].name_no_root() {
                    reverse_edges
                        .entry(dep_name.clone())
                        .or_default()
                        .push(parent_id);
                }
            }
        }

        let mut visited_names: FxHashSet<PackageName> = target_names.clone();
        let mut queue: VecDeque<PackageName> = target_names.iter().cloned().collect();
        let mut items = Vec::new();
        if let Some(parent_id) = extra_parent {
            if let Some(item) = state.pubgrub.package_store[parent_id].conflicting_item() {
                items.push(item.to_owned());
            }
            if let Some(name) = state.pubgrub.package_store[parent_id].name_no_root()
                && visited_names.insert(name.clone())
            {
                queue.push_back(name.clone());
            }
        }

        while let Some(name) = queue.pop_front() {
            let Some(parents) = reverse_edges.get(&name) else {
                continue;
            };
            for &parent_id in parents {
                let parent_pkg = &state.pubgrub.package_store[parent_id];
                if let Some(item) = parent_pkg.conflicting_item() {
                    items.push(item.to_owned());
                }
                if let Some(parent_name) = parent_pkg.name_no_root()
                    && visited_names.insert(parent_name.clone())
                {
                    queue.push_back(parent_name.clone());
                }
            }
        }
        items
    }

    /// Return indices of skipped conflict sets containing any item in `items`.
    fn skipped_sets_matching_items(
        &self,
        items: &crate::FxHashbrownSet<ConflictItem>,
        active_conflicts: &Conflicts,
    ) -> Vec<usize> {
        self.conflicts
            .iter()
            .enumerate()
            .filter_map(|(idx, set)| {
                if active_conflicts.iter().any(|active| active == set) {
                    return None;
                }
                set.iter()
                    .any(|item| items.contains(item))
                    .then_some(idx)
            })
            .collect()
    }

    /// Verify that every skipped conflict set cannot affect any selected package version, source,
    /// or fork structure. Returns the indices of any skipped conflict sets that must be promoted.
    fn verify_skipped_conflicts(
        &self,
        active: &[bool],
        evidence: &[ForkConflictEvidence],
    ) -> Vec<usize> {
        // Any package resolved to multiple distinct versions/sources across forks must not be
        // reachable from a skipped conflict item.
        let mut versions_by_pkg: FxHashMap<
            &PackageName,
            FxHashSet<(&Version, Option<&VerbatimParsedUrl>, Option<&IndexUrl>)>,
        > = FxHashMap::default();
        for fork in evidence {
            for (pkg, ver) in &fork.nodes {
                versions_by_pkg.entry(&pkg.name).or_default().insert((
                    ver,
                    pkg.url.as_deref(),
                    pkg.index.as_ref(),
                ));
            }
        }
        let multi_version_packages: FxHashSet<&PackageName> = versions_by_pkg
            .into_iter()
            .filter_map(|(name, versions)| (versions.len() > 1).then_some(name))
            .collect();

        let active_conflict_items: crate::FxHashbrownSet<ConflictItemRef<'_>> = self
            .conflicts
            .iter()
            .zip(active)
            .filter(|&(_, &is_active)| is_active)
            .flat_map(|(set, _)| set.iter().map(ConflictItem::as_ref))
            .collect();

        let mut promoted = Vec::new();
        let mut promoted_mask = vec![false; active.len()];

        for fork in evidence {
            let n = fork.nodes.len();
            let mut outgoing: Vec<Vec<(usize, &Range<Version>)>> = vec![Vec::new(); n];
            let mut incoming_by_name: FxHashMap<&PackageName, Vec<(Option<usize>, &Range<Version>)>> =
                FxHashMap::default();
            let mut has_incoming = vec![false; n];
            let mut root_targets = Vec::new();

            for (from, to, range) in &fork.edges_with_ranges {
                let to_idx = to.0;
                has_incoming[to_idx] = true;
                let from_idx = from.map(|id| id.0);
                if let Some(u) = from_idx {
                    outgoing[u].push((to_idx, range));
                } else {
                    root_targets.push(to_idx);
                }
                incoming_by_name
                    .entry(&fork.nodes[to_idx].0.name)
                    .or_default()
                    .push((from_idx, range));
            }
            for (idx, &has_in) in has_incoming.iter().enumerate() {
                if !has_in {
                    root_targets.push(idx);
                }
            }

            let is_direct_parent = |u: usize| {
                let name = &fork.nodes[u].0.name;
                self.workspace_members.contains(name) || self.project.as_ref() == Some(name)
            };

            let mut unconstrained_cache: FxHashMap<&PackageName, bool> = FxHashMap::default();

            for (set_idx, (set, &is_active)) in self.conflicts.iter().zip(active).enumerate() {
                if is_active || promoted_mask[set_idx] {
                    continue;
                }

                let mut needs_promotion = false;
                'ITEM: for item in set.iter() {
                    let start_nodes: Vec<usize> = fork
                        .nodes
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, (pkg, _))| {
                            node_matches_conflict_item(pkg, item).then_some(idx)
                        })
                        .collect();
                    if start_nodes.is_empty() {
                        continue;
                    }

                    let mut is_start = vec![false; n];
                    for &s in &start_nodes {
                        is_start[s] = true;
                    }

                    // Forward reachability from `item`.
                    let mut reach = vec![false; n];
                    let mut queue = VecDeque::new();
                    for &s in &start_nodes {
                        reach[s] = true;
                        queue.push_back(s);
                    }
                    while let Some(u) = queue.pop_front() {
                        for &(v, _) in &outgoing[u] {
                            if !reach[v] {
                                reach[v] = true;
                                queue.push_back(v);
                            }
                        }
                    }

                    // Reachability from roots when `item` is excluded.
                    let mut without = vec![false; n];
                    for &r in &root_targets {
                        if !is_start[r] && !without[r] {
                            without[r] = true;
                            queue.push_back(r);
                        }
                    }
                    while let Some(u) = queue.pop_front() {
                        for &(v, _) in &outgoing[u] {
                            if !is_start[v] && !without[v] {
                                without[v] = true;
                                queue.push_back(v);
                            }
                        }
                    }

                    // Check 3a: no multi-version package, sibling conflict item, or active conflict
                    // item is reachable from `item`.
                    for u in 0..n {
                        if !reach[u] {
                            continue;
                        }
                        let pkg = &fork.nodes[u].0;
                        if multi_version_packages.contains(&pkg.name) {
                            needs_promotion = true;
                            break 'ITEM;
                        }
                        if !is_start[u] {
                            if set
                                .iter()
                                .any(|other| other != item && node_matches_conflict_item(pkg, other))
                                || node_conflict_item(pkg)
                                    .is_some_and(|ci| active_conflict_items.contains(&ci))
                            {
                                needs_promotion = true;
                                break 'ITEM;
                            }
                        }
                    }

                    // Check 3b: no node exclusive to `item` triggered a fork or participated in a
                    // PubGrub conflict/backtrack.
                    for u in 0..n {
                        if !(reach[u] && !without[u]) {
                            continue;
                        }
                        let pkg = &fork.nodes[u].0;
                        if fork.conflicted_packages.contains(&pkg.name)
                            || fork
                                .forked_packages
                                .contains(&(pkg.name.clone(), pkg.kind.clone()))
                        {
                            needs_promotion = true;
                            break 'ITEM;
                        }
                    }

                    // Check 3c: every boundary edge `(u -> v)` where `u` is exclusive to `item` and
                    // `v` survives without `item` cannot alter `v`'s selected version or source.
                    for u in 0..n {
                        if !(reach[u] && !without[u]) {
                            continue;
                        }
                        for &(v, drop_range) in &outgoing[u] {
                            if !without[v] {
                                continue;
                            }
                            let (target_pkg, target_ver) = &fork.nodes[v];
                            if self.workspace_members.contains(&target_pkg.name) {
                                continue;
                            }
                            let has_ambiguous_source = self.indexes.contains_key(&target_pkg.name)
                                || (target_pkg.url.is_some()
                                    && (!self.urls.has_single_regular_url(&target_pkg.name)
                                        || fork
                                            .registry_requested_packages
                                            .contains(&target_pkg.name)));
                            if fork.conflicted_packages.contains(&target_pkg.name)
                                || has_ambiguous_source
                            {
                                needs_promotion = true;
                                break 'ITEM;
                            }

                            let Some(all_incoming) = incoming_by_name.get(&target_pkg.name) else {
                                needs_promotion = true;
                                break 'ITEM;
                            };

                            if matches!(
                                self.options.resolution_mode,
                                ResolutionMode::LowestDirect
                            ) && is_direct_parent(u)
                            {
                                let has_surviving_direct = all_incoming.iter().any(|&(w, _)| {
                                    w.is_none_or(|w_idx| without[w_idx] && is_direct_parent(w_idx))
                                });
                                if !has_surviving_direct {
                                    needs_promotion = true;
                                    break 'ITEM;
                                }
                            }

                            // Condition (2b): every surviving incoming edge into `target_pkg.name`
                            // has a range subsumed by `drop_range`, so dropping `drop_range` cannot
                            // widen the version range for any surviving subset of parents.
                            let mut has_surviving = false;
                            let mut all_subsumed = true;
                            for &(w, surv_range) in all_incoming {
                                if w.is_none_or(|w_idx| without[w_idx]) {
                                    has_surviving = true;
                                    if !surv_range.subset_of(drop_range) {
                                        all_subsumed = false;
                                        break;
                                    }
                                }
                            }
                            if !has_surviving {
                                needs_promotion = true;
                                break 'ITEM;
                            }
                            if all_subsumed {
                                continue;
                            }

                            // Condition (2a): under `ResolutionMode::Highest`, if `target_ver` is
                            // already the highest compatible candidate for `Range::full()`, no
                            // wider range can select a different version.
                            let is_unconstrained_top = *unconstrained_cache
                                .entry(&target_pkg.name)
                                .or_insert_with(|| {
                                    self.is_unconstrained_highest_candidate(
                                        &target_pkg.name,
                                        target_ver,
                                        &fork.env,
                                    )
                                });
                            if !is_unconstrained_top {
                                needs_promotion = true;
                                break 'ITEM;
                            }
                        }
                    }
                }

                if needs_promotion {
                    promoted_mask[set_idx] = true;
                    promoted.push(set_idx);
                }
            }
        }

        promoted
    }

    /// Returns `true` if `selected_version` is already the top candidate for `name` under
    /// `ResolutionMode::Highest` with an unconstrained `Range::full()`.
    fn is_unconstrained_highest_candidate(
        &self,
        name: &PackageName,
        selected_version: &Version,
        env: &ResolverEnvironment,
    ) -> bool {
        if !matches!(self.options.resolution_mode, ResolutionMode::Highest) {
            return false;
        }
        let Some(response) = self.index.implicit().get(name) else {
            return false;
        };
        let VersionsResponse::Found(ref version_maps) = *response else {
            return false;
        };
        let Some(candidate) = self.selector.select(
            name,
            &Range::full(),
            version_maps,
            self.preferences.get(name),
            &self.installed_packages,
            &self.exclusions,
            None,
            env,
            self.tags.as_ref(),
        ) else {
            return false;
        };
        candidate.version() == selected_version
    }

    /// Queue dependency forks against one immutable checkpoint.
    fn forks_to_fork_states<'index>(
        current_state: ForkState<'index>,
        version: &Version,
        forks: Vec<Fork>,
        diverging_packages: &BTreeSet<PackageName>,
    ) -> impl Iterator<Item = PendingFork<'index>> {
        debug!(
            "Splitting resolution on {}=={} over {} into {} resolution{} with separate markers",
            current_state.pubgrub.package_store[current_state.next],
            version,
            diverging_packages
                .iter()
                .map(ToString::to_string)
                .join(", "),
            forks.len(),
            if forks.len() == 1 { "" } else { "s" }
        );
        assert!(forks.len() >= 2);
        let state = Rc::new(current_state);
        let version = version.clone();
        forks.into_iter().map(move |fork| PendingFork {
            state: Rc::clone(&state),
            action: ForkAction::Dependencies {
                fork,
                version: version.clone(),
            },
        })
    }

    /// Queue version forks against one immutable checkpoint.
    fn version_forks_to_fork_states(
        current_state: ForkState<'_>,
        forks: Vec<VersionFork>,
    ) -> impl Iterator<Item = PendingFork<'_>> {
        let state = Rc::new(current_state);
        forks.into_iter().map(move |fork| PendingFork {
            state: Rc::clone(&state),
            action: ForkAction::Version(fork),
        })
    }

    /// Materialize only the next fork, taking ownership of the checkpoint for its last sibling.
    fn materialize_fork<'index>(
        &self,
        pending: PendingFork<'index>,
        incompatibility_arena: IncompatibilityArena<UvDependencyProvider>,
        requests: &MetadataRequests,
        collect_evidence: bool,
    ) -> Result<ForkState<'index>, ResolveError> {
        let mut state = Rc::unwrap_or_clone(pending.state);
        state
            .pubgrub
            .restore_incompatibility_arena(incompatibility_arena);
        match pending.action {
            ForkAction::Initial => Ok(state),
            ForkAction::Version(fork) => {
                let continuation = match fork.version {
                    Some(version) => ForkContinuation::UseVersion {
                        package: fork.id,
                        version,
                    },
                    None => ForkContinuation::SelectVersion { package: fork.id },
                };
                Ok(state.with_env(fork.env).with_continuation(continuation))
            }
            ForkAction::Dependencies { fork, version } => {
                let mut state = state.with_env(fork.env);
                let package = state.next;

                // Enrich the state with any URLs, etc.
                state
                    .visit_package_version_dependencies(
                        package,
                        &version,
                        &self.urls,
                        &self.indexes,
                        &fork.dependencies,
                        &self.git,
                        &self.workspace_members,
                        self.selector.resolution_strategy(),
                        collect_evidence,
                    )
                    .map_err(|err| {
                        enrich_dependency_error(err, package, &version, &state.pubgrub)
                    })?;

                // Emit a request to fetch the metadata for each registry package.
                self.visit_dependencies(
                    &fork.dependencies,
                    &state.fork_urls,
                    &state.fork_indexes,
                    requests,
                )
                .map_err(|err| enrich_dependency_error(err, package, &version, &state.pubgrub))?;

                state.add_package_version_dependencies(
                    package,
                    &version,
                    fork.dependencies,
                    &self.index,
                    &self.installed_packages,
                    collect_evidence,
                );
                Ok(state)
            }
        }
    }

    /// Prefetch every sibling's dependencies without copying its solver state.
    fn prefetch_forks(
        &self,
        state: &ForkState,
        forks: &[Fork],
        requests: &MetadataRequests,
    ) -> Result<(), ResolveError> {
        for fork in forks {
            // Only source constraints are needed to schedule metadata requests. Discard these
            // temporary maps before preparing the next sibling.
            let mut fork_urls = state.fork_urls.clone();
            let mut fork_indexes = state.fork_indexes.clone();
            for dependency in &fork.dependencies {
                apply_dependency_source(
                    dependency,
                    &fork.env,
                    &mut fork_urls,
                    &mut fork_indexes,
                    &self.urls,
                    &self.indexes,
                    &self.git,
                )?;
            }
            self.visit_dependencies(&fork.dependencies, &fork_urls, &fork_indexes, requests)?;
        }
        Ok(())
    }

    /// Visit a set of [`PubGrubDependency`] entities prior to selection.
    fn visit_dependencies(
        &self,
        dependencies: &[PubGrubDependency],
        fork_urls: &ForkUrls,
        fork_indexes: &ForkIndexes,
        requests: &MetadataRequests,
    ) -> Result<(), ResolveError> {
        for dependency in dependencies {
            let PubGrubDependency {
                package,
                version: _,
                parent: _,
                source: _,
            } = dependency;
            let Some(source) =
                PackageSource::for_prefetch(package, fork_urls, fork_indexes, &self.urls)
            else {
                continue;
            };
            self.request_package(package, source, None, requests)?;
        }
        Ok(())
    }

    fn request_package(
        &self,
        package: &PubGrubPackage,
        source: PackageSource<'_>,
        directories: Option<&SelectedDirectories>,
        requests: &MetadataRequests,
    ) -> Result<(), ResolveError> {
        // Only request real packages.
        let Some(name) = package.name_no_root() else {
            return Ok(());
        };

        match source {
            PackageSource::Url(url) => {
                // Verify that the package is allowed under the hash-checking policy.
                if !self.hasher.allows_url(&url.verbatim) {
                    return Err(ResolveError::UnhashedPackage(name.clone()));
                }

                if let Some(selected) = directories.and_then(|dirs| dirs.get(name)) {
                    selected.directory.ensure_exists()?;
                    return Ok(());
                }

                // Emit a request to fetch the metadata for this distribution.
                let dist = Dist::from_url(name.clone(), url.clone())?;
                requests.enqueue_metadata(MetadataRequest::Dist(dist))?;
            }
            PackageSource::Registry(index) => {
                requests.enqueue_package(name, index)?;
            }
        }
        Ok(())
    }

    /// Visit the set of [`PubGrubPackage`] candidates prior to selection. This allows us to fetch
    /// metadata for all packages in parallel.
    fn pre_visit(
        &self,
        state: &mut ForkState<'_>,
        preferences: &Preferences,
        requests: &MetadataRequests,
    ) -> Result<(), ResolveError> {
        // Iterate over the potential packages, and fetch file metadata for any of them. These
        // represent our current best guesses for the versions that we _might_ select.
        for (id, range) in state.pubgrub.partial_solution.prioritized_packages() {
            let package = &state.pubgrub.package_store[id];
            let PubGrubPackageInner::Package {
                name,
                kind: PackageNodeKind::Base,
                marker: MarkerTree::TRUE,
            } = &**package
            else {
                continue;
            };
            // Avoid pre-visiting packages that have any URLs in any fork. At this point we can't
            // tell whether they are registry distributions or which url they use.
            if self.urls.any_url(name) {
                continue;
            }
            // Avoid visiting packages that may use an explicit index.
            if self.indexes.contains_key(name) {
                continue;
            }
            // Unit propagation often leaves a package's range unchanged. Although prefetching the
            // same package and range is idempotent, selecting its candidate is not free.
            if state.pre_visited.get(&id) == Some(range) {
                continue;
            }
            state.pre_visited.insert(id, range.clone());
            requests.prefetch(
                name,
                range,
                &state.python_requirement,
                preferences.get(name).cloned(),
                &state.env,
            )?;
        }
        Ok(())
    }

    /// Given a candidate package, choose the next version in range to try.
    ///
    /// Returns `None` when there are no versions in the given range, rejecting the current partial
    /// solution.
    // TODO(konsti): re-enable tracing. This trace is crucial to understanding the
    // tracing-durations-export diagrams, but it took ~5% resolver thread runtime for apache-airflow
    // when I last measured.
    #[cfg_attr(feature = "tracing-durations-export", instrument(skip_all, fields(%package)))]
    fn choose_version<'index>(
        &self,
        package: &PubGrubPackage,
        id: Id<PubGrubPackage>,
        source: PackageSource<'_>,
        range: &Range<Version>,
        pins: &mut FilePins<'index>,
        directories: &mut SelectedDirectories,
        preferences: &Preferences,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        pubgrub: &State<UvDependencyProvider>,
        visited: &mut FxHashSet<PackageName>,
        requests: &'index MetadataRequests,
    ) -> Result<Option<ResolverVersion>, ResolveError> {
        match &**package {
            PubGrubPackageInner::Root(_) => {
                Ok(Some(ResolverVersion::Unforked(MIN_VERSION.clone())))
            }

            PubGrubPackageInner::Python(_) => {
                // Dependencies on Python are only added when a package is incompatible; as such,
                // we don't need to do anything here.
                Ok(None)
            }

            PubGrubPackageInner::System(_) => {
                // We don't care what the actual version is here, just that it's consistent across
                // the dependency graph.
                let Some(version) = range.as_singleton() else {
                    return Ok(None);
                };
                Ok(Some(ResolverVersion::Unforked(version.clone())))
            }

            PubGrubPackageInner::Marker { name, .. }
            | PubGrubPackageInner::Extra { name, .. }
            | PubGrubPackageInner::Group { name, .. }
            | PubGrubPackageInner::Package { name, .. } => match source {
                PackageSource::Url(url) => self.choose_version_url(
                    id,
                    name,
                    range,
                    url,
                    env,
                    python_requirement,
                    pubgrub,
                    pins,
                    directories,
                    requests,
                ),
                PackageSource::Registry(index) => self.choose_version_registry(
                    package,
                    id,
                    name,
                    index,
                    range,
                    preferences,
                    env,
                    python_requirement,
                    pubgrub,
                    pins,
                    visited,
                    requests,
                ),
            },
        }
    }

    /// Select a version for a URL requirement. Since there is only one version per URL, we return
    /// that version if it is in range and `None` otherwise.
    fn choose_version_url<'index>(
        &self,
        id: Id<PubGrubPackage>,
        name: &PackageName,
        range: &Range<Version>,
        url: &VerbatimParsedUrl,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        pubgrub: &State<UvDependencyProvider>,
        pins: &mut FilePins<'index>,
        directories: &mut SelectedDirectories,
        requests: &'index MetadataRequests,
    ) -> Result<Option<ResolverVersion>, ResolveError> {
        debug!(
            "Searching for a compatible version of {name} @ `{}` ({range})",
            url.verbatim
        );

        if let Some(selected) = directories.get(name) {
            selected.directory.ensure_exists()?;
            return Ok(range
                .contains(&selected.version)
                .then(|| ResolverVersion::Unforked(selected.version.clone())));
        }

        let dist = Dist::from_url(name.clone(), url.clone())?;
        let registered = requests.metadata(&dist)?;
        let response = registered.wait();

        // If we failed to fetch the metadata for a URL, we can't proceed.
        let metadata = match &*response {
            MetadataResponse::Found(archive) => &archive.metadata,
            MetadataResponse::Unavailable(reason) => {
                self.unavailable_packages
                    .pin()
                    .insert(name.clone(), reason.into());
                return Ok(None);
            }
            // TODO(charlie): Add derivation chain for URL dependencies. In practice, this isn't
            // critical since we fetch URL dependencies _prior_ to invoking the resolver.
            MetadataResponse::Error(dist, err) => {
                return Err(ResolveError::Dist(
                    DistErrorKind::from_requested_dist(dist, &**err),
                    dist.clone(),
                    DerivationChain::default(),
                    err.clone(),
                ));
            }
        };

        let version = &metadata.version;
        validate_metadata_name(name, metadata).map_err(|err| {
            let chain =
                DerivationChainBuilder::from_state(id, version, pubgrub).unwrap_or_default();
            ResolveError::Dist(
                DistErrorKind::from_dist(&dist, &err),
                Box::new(RequestedDist::Installable(dist.clone())),
                chain,
                Arc::new(err),
            )
        })?;

        // The version is incompatible with the requirement.
        if !range.contains(version) {
            return Ok(None);
        }

        // Check whether a wheel at a direct URL is compatible with the target environment.
        if let Dist::Built(dist) = &dist {
            let filename = dist.wheel_filename();

            // If the wheel does not cover a required environment, it is incompatible.
            if env.marker_environment().is_none() && !self.options.artifact_environments.is_empty()
            {
                let wheel_marker = implied_markers(filename, self.options.minimum_libc_version);
                // If the caller marked an environment as requiring artifact coverage, ensure it
                // has coverage.
                for environment_marker in self.options.artifact_environments.iter().copied() {
                    // If the platform is part of the current environment...
                    if env.included_by_marker(environment_marker)
                        && env.included_by_marker(
                            find_environments(id, pubgrub).and(environment_marker),
                        )
                    {
                        // ...but the wheel doesn't support it in this fork, it's incompatible.
                        if !env.included_by_marker(wheel_marker.and(environment_marker)) {
                            return Ok(Some(ResolverVersion::Unavailable(
                                version.clone(),
                                UnavailableVersion::IncompatibleDist(IncompatibleDist::Wheel(
                                    IncompatibleWheel::MissingPlatform(environment_marker),
                                )),
                            )));
                        }
                    }
                }
            }

            let incompatible_tag = if filename.variant().is_some()
                && (!uv_preview::is_enabled(PreviewFeature::WheelVariants)
                    || env.marker_environment().is_none())
            {
                // Universal lockfiles cannot yet record wheel variants.
                Some(IncompatibleTag::Variant)
            } else if !python_requirement.target().matches_wheel_tag(filename) {
                Some(IncompatibleTag::AbiPythonVersion)
            } else if filename.variant().is_some()
                && let Some(tags) = &self.tags
                && let TagCompatibility::Incompatible(tag) = filename.tag_compatibility(tags)
            {
                Some(tag)
            } else {
                None
            };
            if let Some(tag) = incompatible_tag {
                return Ok(Some(ResolverVersion::Unavailable(
                    filename.version.clone(),
                    UnavailableVersion::IncompatibleDist(IncompatibleDist::Wheel(
                        IncompatibleWheel::Tag(tag),
                    )),
                )));
            }
        }

        // The version is incompatible due to its `Requires-Python` requirement.
        if let Some(requires_python) = metadata.requires_python.as_ref() {
            if !python_requirement.target().is_contained_by(requires_python) {
                let kind = if python_requirement.installed() == python_requirement.target() {
                    PythonRequirementKind::Installed
                } else {
                    PythonRequirementKind::Target
                };
                return Ok(Some(ResolverVersion::Unavailable(
                    version.clone(),
                    UnavailableVersion::IncompatibleDist(IncompatibleDist::Source(
                        IncompatibleSource::RequiresPython(requires_python.clone(), kind),
                    )),
                )));
            }
        }

        if let Dist::Source(SourceDist::Directory(directory)) = dist {
            if matches!(&url.parsed_url, ParsedUrl::Directory(source) if source.install_path.is_absolute())
            {
                directories.insert(
                    name.clone(),
                    SelectedDirectory {
                        directory,
                        version: version.clone(),
                    },
                );
            }
        } else if let Dist::Built(wheel) = dist
            && let Some(label) = wheel.wheel_filename().variant().cloned()
            && let Some(tags) = &self.tags
            && let Some(variant) = requests.read_wheel_variant(wheel)?
        {
            let unavailable = match variant {
                Ok(variant) => {
                    let supported = supported_variant_properties(
                        &variant,
                        tags.python_platform(),
                        self.variants_target.as_ref(),
                    );
                    // TODO(konsti): Include the unsupported properties in the resolver error.
                    variant
                        .unsupported_variant_properties(&label, &supported)
                        .map(|_| {
                            UnavailableVersion::IncompatibleDist(IncompatibleDist::Wheel(
                                IncompatibleWheel::Tag(IncompatibleTag::Variant),
                            ))
                        })
                }
                Err(reason) => Some(self.record_unavailable_metadata(name, version, &reason)),
            };
            if let Some(reason) = unavailable {
                return Ok(Some(ResolverVersion::Unavailable(version.clone(), reason)));
            }
        }

        pins.insert_url(name, version, registered);
        Ok(Some(ResolverVersion::Unforked(version.clone())))
    }

    /// Given a candidate registry requirement, choose the next version in range to try, or `None`
    /// if there is no version in this range.
    fn choose_version_registry<'index>(
        &self,
        package: &PubGrubPackage,
        id: Id<PubGrubPackage>,
        name: &PackageName,
        index: Option<&IndexMetadata>,
        range: &Range<Version>,
        preferences: &Preferences,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        pubgrub: &State<UvDependencyProvider>,
        pins: &mut FilePins<'index>,
        visited: &mut FxHashSet<PackageName>,
        requests: &'index MetadataRequests,
    ) -> Result<Option<ResolverVersion>, ResolveError> {
        // Wait for the metadata to be available.
        let versions_response = requests.request_package(name, index)?.wait();
        let index = index.map(IndexMetadata::url);
        visited.insert(name.clone());

        let version_maps = match *versions_response {
            VersionsResponse::Found(ref version_maps) => version_maps.as_slice(),
            VersionsResponse::NoIndex => {
                self.unavailable_packages
                    .pin()
                    .insert(name.clone(), UnavailablePackage::NoIndex);
                &[]
            }
            VersionsResponse::Offline => {
                self.unavailable_packages
                    .pin()
                    .insert(name.clone(), UnavailablePackage::Offline);
                &[]
            }
            VersionsResponse::NotFound => {
                self.unavailable_packages
                    .pin()
                    .insert(name.clone(), UnavailablePackage::NotFound);
                &[]
            }
        };

        debug!("Searching for a compatible version of {package} ({range})");

        // Find a version.
        let candidate = self.selector.select(
            name,
            range,
            version_maps,
            preferences.get(name),
            &self.installed_packages,
            &self.exclusions,
            index,
            env,
            self.tags.as_ref(),
        );

        VersionMap::check_proxy_mapping_errors(version_maps)?;

        let Some(candidate) = candidate else {
            // Short circuit: we couldn't find _any_ versions for a package.
            return Ok(None);
        };

        // Select a variant only for a specific environment and an installable candidate.
        // TODO(konsti): Check variant compatibility before reusing an installed candidate.
        let variant = if env.marker_environment().is_some()
            && uv_preview::is_enabled(PreviewFeature::WheelVariants)
            && let Some(prioritized) = candidate.prioritized()
        {
            self.select_wheel_variant(candidate.version(), prioritized, version_maps, requests)?
        } else {
            WheelVariantSelection::default()
        };
        let candidate = if let Some(prioritized) = &variant.distribution {
            candidate.with_prioritized_dist(prioritized)
        } else if let Some(reason) = &variant.unavailable {
            return Ok(Some(ResolverVersion::Unavailable(
                candidate.version().clone(),
                self.record_unavailable_metadata(name, candidate.version(), reason),
            )));
        } else {
            candidate
        };

        let dist = match candidate.dist() {
            CandidateDist::Compatible(dist) => dist,
            CandidateDist::Incompatible {
                incompatible_dist: incompatibility,
                prioritized_dist: _,
            } => {
                // If the version is incompatible because no distributions are compatible, exit early.
                return Ok(Some(ResolverVersion::Unavailable(
                    candidate.version().clone(),
                    // TODO(charlie): We can avoid this clone; the candidate is dropped here and
                    // owns the incompatibility.
                    UnavailableVersion::IncompatibleDist(incompatibility.clone()),
                )));
            }
        };

        // Check whether the version is incompatible due to its Python requirement.
        if let Some((requires_python, incompatibility)) =
            Self::check_requires_python(dist, python_requirement)
        {
            if matches!(self.options.fork_strategy, ForkStrategy::RequiresPython) {
                if env.marker_environment().is_none() {
                    let forks = fork_version_by_python_requirement(
                        requires_python,
                        python_requirement,
                        env,
                    );
                    if !forks.is_empty() {
                        debug!(
                            "Forking Python requirement `{}` on `{}` for {}=={} ({})",
                            python_requirement.target(),
                            requires_python,
                            name,
                            candidate.version(),
                            forks
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        let forks = forks
                            .into_iter()
                            .map(|env| VersionFork {
                                env,
                                id,
                                version: None,
                            })
                            .collect();
                        return Ok(Some(ResolverVersion::Forked(forks)));
                    }
                }
            }

            return Ok(Some(ResolverVersion::Unavailable(
                candidate.version().clone(),
                UnavailableVersion::IncompatibleDist(incompatibility),
            )));
        }

        // A fork can introduce a stricter Python upper bound, excluding every compatible wheel.
        // Only recheck that upper bound: missing wheels for newer Python versions do not establish
        // an upper bound on the release's Python support.
        if env.marker_environment().is_none()
            && let Some(upper_bound) = python_requirement.target().range().upper().specifier()
            && !dist
                .matches_python_requirement(&RequiresPython::from_specifiers(upper_bound.into()))
        {
            return Ok(Some(ResolverVersion::Unavailable(
                candidate.version().clone(),
                UnavailableVersion::IncompatibleDist(IncompatibleDist::Wheel(
                    IncompatibleWheel::Tag(IncompatibleTag::AbiPythonVersion),
                )),
            )));
        }

        // Check whether this version covers all supported platforms; and, if not, generate a fork.
        if let Some(forked) = self.fork_version_registry(
            &candidate,
            dist,
            version_maps,
            package,
            id,
            name,
            index,
            range,
            preferences,
            env,
            pubgrub,
            pins,
            requests,
        )? {
            return Ok(Some(forked));
        }

        let filename = match dist.for_installation() {
            ResolvedDistRef::InstallableRegistrySourceDist { sdist, .. } => sdist
                .filename()
                .unwrap_or(Cow::Borrowed("unknown filename")),
            ResolvedDistRef::InstallableRegistryBuiltDist { wheel, .. } => wheel
                .filename()
                .unwrap_or(Cow::Borrowed("unknown filename")),
            ResolvedDistRef::Installed { .. } => Cow::Borrowed("installed"),
        };

        debug!(
            "Selecting: {}=={} [{}] ({})",
            name,
            candidate.version(),
            candidate.choice_kind(),
            filename,
        );
        self.visit_candidate(&candidate, dist, package, name, pins, requests)?;

        let version = candidate.version().clone();
        Ok(Some(ResolverVersion::Unforked(version)))
    }

    /// Select a wheel using only the variant metadata from the index that supplied it.
    fn select_wheel_variant<'a>(
        &self,
        version: &Version,
        prioritized: &'a PrioritizedDist,
        version_maps: &'a [VersionMap],
        requests: &MetadataRequests,
    ) -> Result<WheelVariantSelection<'a>, ResolveError> {
        let Some(tags) = &self.tags else {
            return Ok(WheelVariantSelection::default());
        };
        // With unsafe-best-match we know the version, but not necessarily the index: a wheel
        // we passed over can become compatible once we know its variant properties. Revisit the
        // indexes in order, stopping as soon as one has a distribution we can use.
        let candidates = if self.selector.index_strategy() == &IndexStrategy::UnsafeBestMatch {
            Either::Left(version_maps.iter().filter_map(|map| map.get(version)))
        } else {
            Either::Right(std::iter::once(prioritized))
        };

        let platform = tags.python_platform();
        let mut selection = WheelVariantSelection::default();
        for dist in candidates {
            // Queue all metadata requests for this candidate before waiting for any of them.
            // A flat index can combine wheels from several sources, so keep each response
            // paired with its source: the same variant label can mean different things on each.
            // TODO(konsti): Prefetch `variants.json` alongside other candidate metadata so it
            // is likely to be ready by the time we select a wheel.
            let mut pending = Vec::new();
            for variants_json in dist.variants_json_for_selection() {
                let request = requests.request_variants_json(variants_json)?;
                pending.push((&variants_json.index, request));
            }
            let responses: Vec<_> = pending
                .into_iter()
                .map(|(index, request)| (index, request.wait()))
                .collect();
            let mut metadata = Vec::with_capacity(responses.len());
            for (index, response) in &responses {
                match response.as_ref() {
                    Ok(content) => {
                        let supported = supported_variant_properties(
                            content,
                            platform,
                            self.variants_target.as_ref(),
                        );
                        metadata.push((*index, content, supported));
                    }
                    Err(reason) => {
                        // Keep the first error to report if no distribution works.
                        selection.unavailable.get_or_insert_with(|| reason.clone());
                    }
                }
            }
            // Try this index's variants, then its ordinary wheel or sdist, before moving on
            // to the next index.
            if !metadata.is_empty()
                && let Some((_, index)) = dist.scored_variants(&metadata).max()
                && let Some(selected) = dist.select_variant(index)
            {
                selection.distribution = Some(Cow::Owned(selected));
                break;
            }
            if dist.get().is_some() {
                selection.distribution = Some(Cow::Borrowed(dist));
                break;
            }
        }
        Ok(selection)
    }

    /// Determine whether a candidate covers all supported platforms; and, if not, generate a fork.
    ///
    /// This only ever applies to versions that lack source distributions And, for now, we only
    /// apply it in two cases:
    ///
    /// 1. Local versions, where the non-local version has greater platform coverage. The intent is
    ///    such that, if we're resolving PyTorch, and we choose `torch==2.5.2+cpu`, we want to
    ///    fork so that we can select `torch==2.5.2` on macOS (since the `+cpu` variant doesn't
    ///    include any macOS wheels).
    /// 2. Platforms that the user explicitly marks as "required" (opt-in). For example, the user
    ///    might require that the generated resolution always includes wheels for x86 macOS, and
    ///    fails entirely if the platform is unsupported.
    fn fork_version_registry<'index>(
        &self,
        candidate: &Candidate,
        dist: &CompatibleDist,
        version_maps: &[VersionMap],
        package: &PubGrubPackage,
        id: Id<PubGrubPackage>,
        name: &PackageName,
        index: Option<&IndexUrl>,
        range: &Range<Version>,
        preferences: &Preferences,
        env: &ResolverEnvironment,
        pubgrub: &State<UvDependencyProvider>,
        pins: &mut FilePins<'index>,
        requests: &'index MetadataRequests,
    ) -> Result<Option<ResolverVersion>, ResolveError> {
        // This only applies to universal resolutions.
        let Some(fork_markers) = env.fork_markers() else {
            return Ok(None);
        };

        let artifact_markers = dist.implied_markers();
        if artifact_markers.is_true() {
            return Ok(None);
        }

        // If the caller marked an environment as requiring artifact coverage, ensure it has
        // coverage.
        for marker in self.options.artifact_environments.iter().copied() {
            // If the platform is part of the current environment...
            if env.included_by_marker(marker) {
                // But isn't supported by the distribution in this fork...
                if !env.included_by_marker(artifact_markers.and(marker))
                    && env.included_by_marker(find_environments(id, pubgrub).and(marker))
                {
                    // Separate the required environment from the candidate's wheel coverage in
                    // this fork, allowing environments in neither set to fall on either side.
                    // For example, Darwin == 24 becomes Darwin < 25 when the wheels require
                    // Darwin >= 25. This avoids introducing forks for unrelated wheel tags.
                    let coverage = dist.implied_markers().and(fork_markers);
                    let split = marker.restrict(marker.or(coverage));
                    let Some((left, right)) = fork_by_marker(env, split) else {
                        return Ok(Some(ResolverVersion::Unavailable(
                            candidate.version().clone(),
                            UnavailableVersion::IncompatibleDist(IncompatibleDist::Wheel(
                                IncompatibleWheel::MissingPlatform(marker),
                            )),
                        )));
                    };

                    debug!(
                        "Forking on required platform `{}` for {}=={} ({})",
                        marker.try_to_string().unwrap_or_else(|| "true".to_string()),
                        name,
                        candidate.version(),
                        [&left, &right]
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    let forks = vec![
                        VersionFork {
                            env: left,
                            id,
                            version: None,
                        },
                        VersionFork {
                            env: right,
                            id,
                            version: None,
                        },
                    ];
                    return Ok(Some(ResolverVersion::Forked(forks)));
                }
            }
        }

        // For now, we only apply this to local versions.
        if !candidate.version().is_local() {
            return Ok(None);
        }

        debug!(
            "Looking at local version: {}=={}",
            name,
            candidate.version()
        );

        // If there's a non-local version...
        let range = range.clone().intersection(&Range::singleton(
            candidate.version().clone().without_local(),
        ));

        let base_candidate = self.selector.select(
            name,
            &range,
            version_maps,
            preferences.get(name),
            &self.installed_packages,
            &self.exclusions,
            index,
            env,
            self.tags.as_ref(),
        );
        VersionMap::check_proxy_mapping_errors(version_maps)?;

        let Some(base_candidate) = base_candidate else {
            return Ok(None);
        };
        let CandidateDist::Compatible(base_dist) = base_candidate.dist() else {
            return Ok(None);
        };

        // ...and the non-local version has greater platform support...
        let mut remainder = {
            let mut remainder = base_dist.implied_markers();
            remainder = remainder.and(artifact_markers.negate());
            remainder
        };
        if remainder.is_false() {
            return Ok(None);
        }

        // If the remainder isn't relevant to the current environment, there's no need to fork.
        // For example, if we're solving for `sys_platform == 'darwin'` but the remainder is
        // `sys_platform == 'linux'`, we don't need to fork.
        if !env.included_by_marker(remainder) {
            return Ok(None);
        }

        // Similarly, if the local distribution is incompatible with the current environment, then
        // use the base distribution instead (but don't fork).
        if !env.included_by_marker(artifact_markers) {
            let filename = match dist.for_installation() {
                ResolvedDistRef::InstallableRegistrySourceDist { sdist, .. } => sdist
                    .filename()
                    .unwrap_or(Cow::Borrowed("unknown filename")),
                ResolvedDistRef::InstallableRegistryBuiltDist { wheel, .. } => wheel
                    .filename()
                    .unwrap_or(Cow::Borrowed("unknown filename")),
                ResolvedDistRef::Installed { .. } => Cow::Borrowed("installed"),
            };

            debug!(
                "Preferring non-local candidate: {}=={} [{}] ({})",
                name,
                base_candidate.version(),
                base_candidate.choice_kind(),
                filename,
            );
            self.visit_candidate(&base_candidate, base_dist, package, name, pins, requests)?;

            return Ok(Some(ResolverVersion::Unforked(
                base_candidate.version().clone(),
            )));
        }

        // If the implied markers includes _some_ macOS environments, but the remainder doesn't,
        // then we can extend the implied markers to include _all_ macOS environments. Same goes for
        // Linux and Windows.
        //
        // The idea here is that the base version could support (e.g.) ARM macOS, but not Intel
        // macOS. But if _neither_ version supports Intel macOS, we'd rather use `sys_platform == 'darwin'`
        // instead of `sys_platform == 'darwin' and platform_machine == 'arm64'`, since it's much
        // simpler, and _neither_ version will succeed with Intel macOS anyway.
        for value in [
            arcstr::literal!("darwin"),
            arcstr::literal!("linux"),
            arcstr::literal!("win32"),
        ] {
            let sys_platform = MarkerTree::expression(MarkerExpression::String {
                key: MarkerValueString::SysPlatform,
                operator: MarkerOperator::Equal,
                value,
            });
            if artifact_markers.is_disjoint(sys_platform) && !remainder.is_disjoint(sys_platform) {
                remainder = remainder.or(sys_platform);
            }
        }

        // Otherwise, we need to fork.
        let Some((base_env, local_env)) = fork_by_marker(env, remainder) else {
            return Ok(None);
        };

        debug!(
            "Forking platform for {}=={} ({})",
            name,
            candidate.version(),
            [&base_env, &local_env]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.visit_candidate(candidate, dist, package, name, pins, requests)?;
        self.visit_candidate(&base_candidate, base_dist, package, name, pins, requests)?;

        let forks = vec![
            VersionFork {
                env: base_env.clone(),
                id,
                version: Some(base_candidate.version().clone()),
            },
            VersionFork {
                env: local_env.clone(),
                id,
                version: Some(candidate.version().clone()),
            },
        ];
        Ok(Some(ResolverVersion::Forked(forks)))
    }

    /// Visit a selected candidate.
    fn visit_candidate<'index>(
        &self,
        candidate: &Candidate,
        dist: &CompatibleDist,
        package: &PubGrubPackage,
        name: &PackageName,
        pins: &mut FilePins<'index>,
        requests: &'index MetadataRequests,
    ) -> Result<(), ResolveError> {
        let index = match dist {
            CompatibleDist::InstalledDist(_) => None,
            CompatibleDist::SourceDist { sdist, .. }
            | CompatibleDist::IncompatibleWheel { sdist, .. } => Some(&sdist.index),
            CompatibleDist::CompatibleWheel { wheel, .. } => Some(&wheel.index),
        };
        let variants_json = if uv_preview::is_enabled(PreviewFeature::WheelVariants)
            && let Some(index) = index
            && let Some(variants_json) = candidate.prioritized().and_then(|prioritized| {
                prioritized
                    .variants_json()
                    .iter()
                    .find(|variants_json| &variants_json.index == index)
            }) {
            Some(requests.request_variants_json(variants_json)?)
        } else {
            None
        };

        let request = if matches!(&**package, PubGrubPackageInner::Package { .. })
            && self.dependency_mode.is_transitive()
        {
            Some(|| {
                requests.request_metadata(
                    MetadataRequest::Resolved(dist.for_resolution()),
                    |request| {
                        if name != request.name() {
                            return Err(ResolveError::MismatchedPackageName {
                                request: "distribution",
                                expected: name.clone(),
                                actual: request.name().clone(),
                            });
                        }
                        // Verify that the package is allowed under the hash-checking policy.
                        if !self
                            .hasher
                            .allows_package(candidate.name(), candidate.version())
                        {
                            return Err(ResolveError::UnhashedPackage(candidate.name().clone()));
                        }
                        Ok(())
                    },
                )
            })
        } else {
            None
        };
        pins.insert(candidate, dist, variants_json, request)
    }

    /// Check if the distribution is incompatible with the Python requirement, and if so, return
    /// the incompatibility.
    fn check_requires_python<'dist>(
        dist: &'dist CompatibleDist,
        python_requirement: &PythonRequirement,
    ) -> Option<(&'dist VersionSpecifiers, IncompatibleDist)> {
        let requires_python = dist.requires_python()?;
        if python_requirement.target().is_contained_by(requires_python) {
            None
        } else {
            let incompatibility = if matches!(dist, CompatibleDist::CompatibleWheel { .. }) {
                IncompatibleDist::Wheel(IncompatibleWheel::RequiresPython(
                    requires_python.clone(),
                    if python_requirement.installed() == python_requirement.target() {
                        PythonRequirementKind::Installed
                    } else {
                        PythonRequirementKind::Target
                    },
                ))
            } else {
                IncompatibleDist::Source(IncompatibleSource::RequiresPython(
                    requires_python.clone(),
                    if python_requirement.installed() == python_requirement.target() {
                        PythonRequirementKind::Installed
                    } else {
                        PythonRequirementKind::Target
                    },
                ))
            };
            Some((requires_python, incompatibility))
        }
    }

    /// Given a candidate package and version, return its dependencies.
    fn get_dependencies_forking(
        &self,
        expansions: &mut ExpansionCache,
        id: Id<PubGrubPackage>,
        package: &PubGrubPackage,
        version: &Version,
        pins: &FilePins,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        pubgrub: &State<UvDependencyProvider>,
        conflicts: &Conflicts,
    ) -> Result<ForkedDependencies, ResolveError> {
        let dependencies = self.get_dependencies(
            expansions,
            id,
            package,
            version,
            pins,
            env,
            python_requirement,
            pubgrub,
            conflicts,
        )?;
        if env.marker_environment().is_some() {
            Ok(ForkedDependencies::from_dependencies_platform_specific(
                dependencies,
            ))
        } else {
            Ok(ForkedDependencies::from_dependencies_universal(
                dependencies,
                env,
                python_requirement,
                conflicts,
            ))
        }
    }

    /// Given a candidate package and version, return its dependencies.
    #[instrument(skip_all, fields(%package, %version))]
    fn get_dependencies(
        &self,
        expansions: &mut ExpansionCache,
        id: Id<PubGrubPackage>,
        package: &PubGrubPackage,
        version: &Version,
        pins: &FilePins,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        pubgrub: &State<UvDependencyProvider>,
        conflicts: &Conflicts,
    ) -> Result<Dependencies, ResolveError> {
        let dependencies = match &**package {
            PubGrubPackageInner::Root(_) => {
                let expander = RequirementExpander::new(
                    &self.constraints,
                    &self.modifiers,
                    env,
                    python_requirement,
                );
                let requirements = expander.expand(&self.requirements, RequirementContext::Root);

                PubGrubDependency::from_requirements(conflicts, requirements, None, Some(package))
            }

            PubGrubPackageInner::Package {
                name,
                kind,
                marker: _,
            } => {
                if uv_preview::is_enabled(PreviewFeature::WheelVariants)
                    && let Some(variants_json) = pins.variants_json(name, version)
                    && let Err(reason) = &*variants_json.wait()
                {
                    return Ok(Dependencies::Unavailable(
                        self.record_unavailable_metadata(name, version, reason),
                    ));
                }

                // If we're excluding transitive dependencies, short-circuit.
                if self.dependency_mode.is_direct() {
                    return Ok(Dependencies::Unforkable(Vec::default()));
                }

                let (registered, index) = pins
                    .metadata(name, version)
                    .ok_or_else(|| ResolveError::UnregisteredTask(format!("{name}=={version}")))?;

                // If the package does not exist in the registry or locally, we cannot fetch its dependencies.
                // A miss is recorded by name, so it can mask a successful lookup
                // on another index in a different fork.
                if self.dependency_mode.is_transitive()
                    && self.unavailable_packages.pin().contains_key(name)
                    && self.installed_packages.get_packages(name).is_empty()
                {
                    debug_assert!(
                        false,
                        "Dependencies were requested for a package that is not available"
                    );
                    return Err(ResolveError::PackageUnavailable(name.clone()));
                }

                let response = registered.wait();

                let metadata = match &*response {
                    MetadataResponse::Found(archive) => &archive.metadata,
                    MetadataResponse::Unavailable(reason) => {
                        return Ok(Dependencies::Unavailable(
                            self.record_unavailable_metadata(name, version, reason),
                        ));
                    }
                    MetadataResponse::Error(dist, err) => {
                        let chain = DerivationChainBuilder::from_state(id, version, pubgrub)
                            .unwrap_or_default();
                        return Err(ResolveError::Dist(
                            DistErrorKind::from_requested_dist(dist, &**err),
                            dist.clone(),
                            chain,
                            err.clone(),
                        ));
                    }
                };

                validate_metadata_name(name, metadata)?;

                return Ok(self.dependencies_from_metadata(
                    expansions,
                    &response,
                    package,
                    name,
                    version,
                    kind,
                    metadata,
                    index,
                    env,
                    python_requirement,
                    conflicts,
                ));
            }

            PubGrubPackageInner::Python(_) => return Ok(Dependencies::Unforkable(Vec::default())),

            PubGrubPackageInner::System(_) => return Ok(Dependencies::Unforkable(Vec::default())),

            // Add a dependency on both the marker and base package.
            PubGrubPackageInner::Marker { name, marker } => {
                return Ok(Dependencies::Unforkable(
                    [MarkerTree::TRUE, *marker]
                        .into_iter()
                        .map(move |marker| PubGrubDependency {
                            package: PubGrubPackage::from(PubGrubPackageInner::Package {
                                name: name.clone(),
                                kind: PackageNodeKind::Base,
                                marker,
                            }),
                            version: Range::singleton(version.clone()),
                            parent: None,
                            source: DependencySource::Unspecified,
                        })
                        .collect(),
                ));
            }

            // Add a dependency on both the extra and base package, with and without the marker.
            PubGrubPackageInner::Extra {
                name,
                extra,
                marker,
            } => {
                return Ok(Dependencies::Unforkable(
                    [MarkerTree::TRUE, *marker]
                        .into_iter()
                        .dedup()
                        .flat_map(move |marker| {
                            [None, Some(extra)]
                                .into_iter()
                                .map(move |extra| PubGrubDependency {
                                    package: PubGrubPackage::from(PubGrubPackageInner::Package {
                                        name: name.clone(),
                                        kind: extra
                                            .cloned()
                                            .map_or(PackageNodeKind::Base, PackageNodeKind::Extra),
                                        marker,
                                    }),
                                    version: Range::singleton(version.clone()),
                                    parent: None,
                                    source: DependencySource::Unspecified,
                                })
                        })
                        .collect(),
                ));
            }

            // Add a dependency on the dependency group, with and without the marker.
            PubGrubPackageInner::Group {
                name,
                group,
                marker,
            } => {
                return Ok(Dependencies::Unforkable(
                    [MarkerTree::TRUE, *marker]
                        .into_iter()
                        .dedup()
                        .map(|marker| PubGrubDependency {
                            package: PubGrubPackage::from(PubGrubPackageInner::Package {
                                name: name.clone(),
                                kind: PackageNodeKind::Group(group.clone()),
                                marker,
                            }),
                            version: Range::singleton(version.clone()),
                            parent: None,
                            source: DependencySource::Unspecified,
                        })
                        .collect(),
                ));
            }
        };
        Ok(Dependencies::from_requirements(dependencies))
    }

    /// Expand the selected distribution's metadata for the requested package, extra, or group.
    fn dependencies_from_metadata(
        &self,
        expansions: &mut ExpansionCache,
        response: &Arc<MetadataResponse>,
        package: &PubGrubPackage,
        name: &PackageName,
        version: &Version,
        kind: &PackageNodeKind,
        metadata: &Metadata,
        index: Option<&IndexUrl>,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        conflicts: &Conflicts,
    ) -> Dependencies {
        // If there was no requires-python on the index page, we may have an incompatible
        // distribution or need to fork.
        if let Some(requires_python) = &metadata.requires_python
            && !python_requirement.target().is_contained_by(requires_python)
        {
            return Dependencies::RequiresPython(requires_python.clone());
        }

        // Identify any system dependencies based on the index URL.
        let system_dependencies = self
            .options
            .torch_backend
            .as_ref()
            .filter(|torch_backend| matches!(torch_backend, TorchStrategy::Cuda { .. }))
            .filter(|torch_backend| torch_backend.has_system_dependency(name))
            .and(index)
            .map(IndexUrl::url)
            .and_then(SystemDependency::from_index)
            .into_iter()
            .inspect(|system_dependency| {
                debug!(
                    "Adding system dependency `{}` for `{package}@{version}`",
                    system_dependency
                );
            })
            .map(PubGrubDependency::from);

        let (requirements, context) = match kind {
            PackageNodeKind::Group(group) => (
                metadata
                    .dependency_groups
                    .get(group)
                    .map_or(&[][..], AsRef::as_ref),
                RequirementContext::Group { name, version },
            ),
            PackageNodeKind::Extra(extra) => (
                metadata.requires_dist.as_ref(),
                RequirementContext::Extra {
                    name,
                    version,
                    extra,
                },
            ),
            PackageNodeKind::Base => (
                metadata.requires_dist.as_ref(),
                RequirementContext::Package { name, version },
            ),
        };

        let expander =
            RequirementExpander::new(&self.constraints, &self.modifiers, env, python_requirement);
        let dependencies = expansions.expand(package, version, response, expander, |expander| {
            let requirements = expander.expand(requirements, context);
            PubGrubDependency::from_requirements(
                conflicts,
                requirements,
                kind.group(),
                Some(package),
            )
        });

        // System dependencies depend on the selected index, which can vary across forks.
        let dependencies = dependencies.map(|mut dependencies| {
            dependencies.extend(system_dependencies);
            dependencies
        });

        Dependencies::from_requirements(dependencies)
    }

    fn record_unavailable_metadata(
        &self,
        name: &PackageName,
        version: &Version,
        reason: &MetadataUnavailable,
    ) -> UnavailableVersion {
        let unavailable_version = UnavailableVersion::from(reason);
        let message = unavailable_version.singular_message();
        if let Some(error) = reason.source() {
            warn!("{name} {message}: {error}");
        } else {
            warn!("{name} {message}");
        }
        let incomplete_packages = self.incomplete_packages.pin();
        let versions = incomplete_packages.get_or_insert(
            name.clone(),
            HashMap::builder().resize_mode(ResizeMode::Blocking).build(),
        );
        versions.pin().insert(version.clone(), reason.clone());
        unavailable_version
    }

    /// Fetch the metadata for a stream of packages and versions.
    async fn fetch<Provider: ResolverProvider>(
        self: Arc<Self>,
        provider: Arc<Provider>,
        request_stream: Receiver<Request>,
    ) -> Result<(), ResolveError> {
        let mut prefetches = Prefetches::default();
        let mut response_stream = ReceiverStream::new(request_stream)
            .map(|request| {
                // Process fork boundaries and prefetches in channel order before
                // `buffer_unordered` polls the requests.
                let prefetch = match &request {
                    Request::Fork => {
                        prefetches.clear();
                        None
                    }
                    Request::Prefetch(name, ..) => Some(prefetches.schedule(name)),
                    Request::Package(..)
                    | Request::Dist(_)
                    | Request::Installed(_)
                    | Request::VariantsJson(_)
                    | Request::WheelVariant { .. } => None,
                };
                self.process_request(request, &*provider, prefetch)
                    .boxed_local()
            })
            // Allow as many futures as possible to start in the background.
            // Backpressure is provided by at a more granular level by `DistributionDatabase`
            // and `SourceDispatch`, as well as the bounded request channel.
            .buffer_unordered(usize::MAX);

        while let Some(response) = response_stream.next().await {
            match response? {
                Some(Response::Package(name, index, version_map)) => {
                    trace!("Received package metadata for: {name}");
                    if let Some(index) = index {
                        self.index
                            .explicit()
                            .done((name, index), Arc::new(version_map));
                    } else {
                        self.index.implicit().done(name, Arc::new(version_map));
                    }
                }
                Some(Response::Installed { dist, metadata }) => {
                    trace!("Received installed distribution metadata for: {dist}");
                    self.index
                        .distributions()
                        .done(dist.distribution_id(), Arc::new(metadata));
                }
                Some(Response::Dist { dist, metadata }) => {
                    let dist_kind = match dist {
                        Dist::Built(_) => "built",
                        Dist::Source(_) => "source",
                    };
                    trace!("Received {dist_kind} distribution metadata for: {dist}");
                    if let MetadataResponse::Unavailable(reason) = &metadata {
                        let message = UnavailableVersion::from(reason).singular_message();
                        if let Some(err) = reason.source() {
                            // Show the detailed error for metadata parse errors.
                            warn!("`{dist}` {message}: {err}");
                        } else {
                            warn!("`{dist}` {message}");
                        }
                    }
                    self.index
                        .distributions()
                        .done(dist.distribution_id(), Arc::new(metadata));
                }
                Some(Response::VariantsJson {
                    variants_json,
                    response,
                }) => {
                    trace!("Received variant metadata for: {}", variants_json.filename);
                    self.index
                        .variants_json()
                        .done(variants_json, Arc::new(response));
                }
                None => {}
            }
        }

        Ok::<(), ResolveError>(())
    }

    #[instrument(skip_all, fields(%request))]
    async fn process_request<Provider: ResolverProvider>(
        &self,
        request: Request,
        provider: &Provider,
        prefetch: Option<Prefetch>,
    ) -> Result<Option<Response>, ResolveError> {
        match request {
            // The fetcher already handled the fork boundary when it received the request.
            Request::Fork => Ok(None),
            // TODO(konsti): This read stands in for a request to evaluate arbitrary providers
            // off the resolver thread.
            Request::WheelVariant { wheel, response } => {
                let result = match provider
                    .get_wheel_variant_metadata(&wheel)
                    .boxed_local()
                    .await
                {
                    Ok(metadata) => Ok(metadata.map(Ok)),
                    Err(uv_distribution::Error::WheelMetadata(_, err)) => {
                        Ok(Some(Err(classify_wheel_metadata_error(*err))))
                    }
                    Err(uv_distribution::Error::Client(err)) => classify_metadata_error(err)
                        .map(|reason| Some(Err(reason)))
                        .map_err(uv_distribution::Error::from),
                    Err(err) => Err(err),
                }
                .map_err(|err| {
                    let dist = Box::new(RequestedDist::Installable(Dist::Built(wheel)));
                    ResolveError::Dist(
                        DistErrorKind::from_requested_dist(&dist, &err),
                        dist,
                        DerivationChain::default(),
                        Arc::new(err),
                    )
                })?;
                let _ = response.send(result);
                Ok(None)
            }
            Request::VariantsJson(variants_json) => {
                let response = provider
                    .fetch_variants_json(
                        &variants_json.filename.name,
                        &variants_json.file,
                        &variants_json.index,
                    )
                    .boxed_local()
                    .await
                    .map_err(ResolveError::Client)?;
                let response = match response {
                    VariantsJsonResponse::Found(contents) => {
                        VariantsJsonContent::from_slice(&contents).map_err(|source| {
                            MetadataUnavailable::InvalidVariantMetadata(Arc::new(
                                VariantsJsonMetadataError::Index {
                                    filename: variants_json.filename.clone(),
                                    source,
                                },
                            ))
                        })
                    }
                    VariantsJsonResponse::Unavailable(reason) => Err(reason),
                };
                Ok(Some(Response::VariantsJson {
                    variants_json,
                    response,
                }))
            }
            // Fetch package metadata from the registry.
            Request::Package(package_name, index) => {
                let package_versions = provider
                    .get_package_versions(&package_name, index.as_ref())
                    .boxed_local()
                    .await
                    .map_err(ResolveError::Client)?;

                Ok(Some(Response::Package(
                    package_name,
                    index.map(IndexMetadata::into_url),
                    package_versions,
                )))
            }

            // Fetch distribution metadata from the distribution database.
            Request::Dist(dist) => {
                if let Some(version) = dist.version() {
                    if let Some(index) = dist.index() {
                        // Check the implicit indexes for pre-provided metadata.
                        let versions_response = self.index.implicit().get(dist.name());
                        if let Some(VersionsResponse::Found(version_maps)) =
                            versions_response.as_deref()
                        {
                            for version_map in version_maps {
                                if version_map.index() == Some(index) {
                                    let Some(metadata) = version_map.get_metadata(version) else {
                                        continue;
                                    };
                                    debug!("Found registry-provided metadata for: {dist}");
                                    return Ok(Some(Response::Dist {
                                        dist,
                                        metadata: MetadataResponse::Found(
                                            ArchiveMetadata::from_metadata23(metadata),
                                        ),
                                    }));
                                }
                            }
                        }

                        // Check the explicit indexes for pre-provided metadata.
                        let versions_response = self
                            .index
                            .explicit()
                            .get(&(dist.name().clone(), index.clone()));
                        if let Some(VersionsResponse::Found(version_maps)) =
                            versions_response.as_deref()
                        {
                            for version_map in version_maps {
                                let Some(metadata) = version_map.get_metadata(version) else {
                                    continue;
                                };
                                debug!("Found registry-provided metadata for: {dist}");
                                return Ok(Some(Response::Dist {
                                    dist,
                                    metadata: MetadataResponse::Found(
                                        ArchiveMetadata::from_metadata23(metadata),
                                    ),
                                }));
                            }
                        }
                    }
                }

                let metadata = provider
                    .get_or_build_wheel_metadata(&dist)
                    .boxed_local()
                    .await?;

                Ok(Some(Response::Dist { dist, metadata }))
            }

            Request::Installed(dist) => {
                let metadata = provider.get_installed_metadata(&dist).boxed_local().await?;

                Ok(Some(Response::Installed { dist, metadata }))
            }

            // Pre-fetch the package and distribution metadata.
            Request::Prefetch(package_name, range, python_requirement, preferences, env) => {
                // Wait for the package metadata to become available.
                let versions_response = self
                    .index
                    .implicit()
                    .get_registered(package_name.clone())
                    .ok_or_else(|| ResolveError::UnregisteredTask(package_name.to_string()))?
                    .wait()
                    .await;

                let version_map = match *versions_response {
                    VersionsResponse::Found(ref version_map) => version_map,
                    // Short-circuit if we did not find any versions for the package
                    VersionsResponse::NoIndex => {
                        self.unavailable_packages
                            .pin()
                            .insert(package_name.clone(), UnavailablePackage::NoIndex);

                        return Ok(None);
                    }
                    VersionsResponse::Offline => {
                        self.unavailable_packages
                            .pin()
                            .insert(package_name.clone(), UnavailablePackage::Offline);

                        return Ok(None);
                    }
                    VersionsResponse::NotFound => {
                        self.unavailable_packages
                            .pin()
                            .insert(package_name.clone(), UnavailablePackage::NotFound);

                        return Ok(None);
                    }
                };

                // Try to find a compatible version. If there aren't any compatible versions,
                // short-circuit.
                let candidate = self.selector.select(
                    &package_name,
                    &range,
                    version_map,
                    preferences.as_ref(),
                    &self.installed_packages,
                    &self.exclusions,
                    None,
                    &env,
                    self.tags.as_ref(),
                );
                VersionMap::check_proxy_mapping_errors(version_map)?;

                let Some(candidate) = candidate else {
                    return Ok(None);
                };

                // If there is not a compatible distribution, short-circuit.
                let Some(dist) = candidate.compatible() else {
                    return Ok(None);
                };

                // If the registry provided metadata for this distribution, use it.
                for version_map in version_map {
                    if let Some(metadata) = version_map.get_metadata(candidate.version()) {
                        let dist = dist.for_resolution();
                        if version_map.index() == dist.index() {
                            debug!("Found registry-provided metadata for: {dist}");

                            let metadata =
                                MetadataResponse::Found(ArchiveMetadata::from_metadata23(metadata));

                            let dist = dist.to_owned();
                            if &package_name != dist.name() {
                                return Err(ResolveError::MismatchedPackageName {
                                    request: "distribution",
                                    expected: package_name,
                                    actual: dist.name().clone(),
                                });
                            }

                            let response = match dist {
                                ResolvedDist::Installable { dist, .. } => Response::Dist {
                                    dist: (*dist).clone(),
                                    metadata,
                                },
                                ResolvedDist::Installed { dist } => Response::Installed {
                                    dist: (*dist).clone(),
                                    metadata,
                                },
                            };

                            return Ok(Some(response));
                        }
                    }
                }

                // Avoid prefetching source distributions with unbounded lower-bound ranges. This
                // often leads to failed attempts to build legacy versions of packages that are
                // incompatible with modern build tools.
                if dist.wheel().is_none() {
                    if !self.selector.use_highest_version(&package_name, &env) {
                        if let Some((lower, _)) = range.iter().next() {
                            if lower == Bound::Unbounded {
                                debug!(
                                    "Skipping prefetch for unbounded minimum-version range: {package_name} ({range})"
                                );
                                return Ok(None);
                            }
                        }
                    }
                }

                // Validate the Python requirement.
                if let Some(requires_python) = dist.requires_python() {
                    if !python_requirement.target().is_contained_by(requires_python) {
                        return Ok(None);
                    }
                }

                // Verify that the package is allowed under the hash-checking policy.
                if !self
                    .hasher
                    .allows_package(candidate.name(), candidate.version())
                {
                    return Ok(None);
                }

                // Emit a request to fetch the metadata for this version.
                let dist = dist.for_resolution();
                // A later range in this fork can supersede a guess while the index request is pending.
                // Leave the archive unregistered so a solver decision can still fetch it.
                if matches!(dist, ResolvedDistRef::InstallableRegistrySourceDist { .. })
                    && prefetch.is_some_and(|prefetch| prefetch.is_superseded())
                {
                    return Ok(None);
                }
                if self.index.distributions().register(dist.distribution_id()) {
                    let dist = dist.to_owned();

                    // Release the snapshot so later forks can update their pins in place.
                    drop(preferences);

                    if &package_name != dist.name() {
                        return Err(ResolveError::MismatchedPackageName {
                            request: "distribution",
                            expected: package_name,
                            actual: dist.name().clone(),
                        });
                    }

                    let response = match dist {
                        ResolvedDist::Installable { dist, .. } => {
                            let metadata = provider
                                .get_or_build_wheel_metadata(&dist)
                                .boxed_local()
                                .await?;

                            Response::Dist {
                                dist: (*dist).clone(),
                                metadata,
                            }
                        }
                        ResolvedDist::Installed { dist } => {
                            let metadata =
                                provider.get_installed_metadata(&dist).boxed_local().await?;

                            Response::Installed {
                                dist: (*dist).clone(),
                                metadata,
                            }
                        }
                    };

                    Ok(Some(response))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn convert_no_solution_err(
        &self,
        mut err: pubgrub::NoSolutionError<UvDependencyProvider>,
        fork_urls: ForkUrls,
        fork_indexes: ForkIndexes,
        known_versions: &FxHashMap<PackageName, Arc<[Version]>>,
        env: ResolverEnvironment,
        current_environment: MarkerEnvironment,
        visited: &FxHashSet<PackageName>,
    ) -> ResolveError {
        err = NoSolutionError::collapse_local_version_segments(NoSolutionError::collapse_proxies(
            err,
        ));
        err = NoSolutionError::narrow_widened_sets(err, known_versions);

        let mut unavailable_packages = FxHashMap::default();
        for package in derivation_tree_packages(&err) {
            if let PubGrubPackageInner::Package { name, .. } = &**package {
                if let Some(reason) = self.unavailable_packages.pin().get(name) {
                    unavailable_packages.insert(name.clone(), reason.clone());
                }
            }
        }

        let mut incomplete_packages = FxHashMap::default();
        let incomplete_packages_cache = self.incomplete_packages.pin();
        for package in derivation_tree_packages(&err) {
            if let PubGrubPackageInner::Package { name, .. } = &**package
                && let Some(versions) = incomplete_packages_cache.get(name)
            {
                for (version, reason) in &versions.pin() {
                    incomplete_packages
                        .entry(name.clone())
                        .or_insert_with(BTreeMap::default)
                        .insert(version.clone(), reason.clone());
                }
            }
        }

        let mut available_indexes = FxHashMap::default();
        let mut included_versions = FxHashMap::default();
        let mut available_versions = FxHashMap::default();

        let available_version_cutoff: Option<jiff::Timestamp> =
            std::env::var(EnvVars::UV_INTERNAL__TEST_AVAILABLE_VERSION_CUTOFF)
                .ok()
                .and_then(|s| s.parse().ok());

        for package in derivation_tree_packages(&err) {
            let Some(name) = package.name() else { continue };
            if !visited.contains(name) {
                // Avoid including version data for packages that exist in the derivation
                // tree, but were never visited during resolution. We _may_ have metadata for
                // these packages, but it's non-deterministic, and omitting them ensures that
                // we represent the state of the resolver at the time of failure.
                continue;
            }
            let versions_response = if let Some(index) = fork_indexes.get(name) {
                self.index
                    .explicit()
                    .get(&(name.clone(), index.url().clone()))
            } else {
                self.index.implicit().get(name)
            };
            if let Some(response) = versions_response {
                if let VersionsResponse::Found(ref version_maps) = *response {
                    // Track included and available versions, across all indexes.
                    for version_map in version_maps {
                        let package_included_versions = included_versions
                            .entry(name.clone())
                            .or_insert_with(BTreeSet::new);
                        let package_available_versions = available_versions
                            .entry(name.clone())
                            .or_insert_with(BTreeSet::new);

                        for (version, dists) in version_map.iter(&Ranges::full()) {
                            // Included versions are those that survive the effective
                            // `exclude-newer` filter used during resolution. Files with
                            // missing upload times are treated as excluded (matching
                            // the resolution behavior in `version_map.rs`).
                            let excluded_from_included = || {
                                let Some(included_version_cutoff) =
                                    version_map.included_version_cutoff()
                                else {
                                    return false;
                                };
                                let Some(prioritized_dist) = dists.prioritized_dist() else {
                                    return true;
                                };
                                prioritized_dist.files().all(|file| {
                                    file.upload_time_utc_ms.is_none_or(|upload_time| {
                                        upload_time >= included_version_cutoff.as_millisecond()
                                    })
                                })
                            };

                            if !excluded_from_included() {
                                package_included_versions.insert(version.clone());
                            }

                            // Available versions are used in resolver error reporting,
                            // and can be bounded by a test-only cutoff for deterministic
                            // snapshots. Files with missing upload times are *not*
                            // excluded, since we only filter versions we can confirm
                            // were published after the cutoff.
                            let excluded_from_available = || {
                                let Some(ref exclude_newer) = available_version_cutoff else {
                                    return false;
                                };
                                let Some(prioritized_dist) = dists.prioritized_dist() else {
                                    return false;
                                };
                                prioritized_dist.files().all(|file| {
                                    file.upload_time_utc_ms.is_some_and(|upload_time| {
                                        upload_time >= exclude_newer.as_millisecond()
                                    })
                                })
                            };

                            if !excluded_from_available() {
                                package_available_versions.insert(version.clone());
                            }
                        }
                    }

                    // Track the indexes in which the package is available.
                    available_indexes
                        .entry(name.clone())
                        .or_insert(BTreeSet::new())
                        .extend(
                            version_maps
                                .iter()
                                .filter_map(|version_map| version_map.index().cloned()),
                        );
                }
            }
        }

        ResolveError::NoSolution(Box::new(NoSolutionError::new(
            err,
            self.index.clone(),
            included_versions,
            available_versions,
            available_indexes,
            self.selector.clone(),
            self.python_requirement.clone(),
            self.locations.clone(),
            self.capabilities.clone(),
            unavailable_packages,
            incomplete_packages,
            fork_urls,
            fork_indexes,
            env,
            current_environment,
            self.tags.clone(),
            self.workspace_members.clone(),
            self.options.clone(),
        )))
    }

    fn on_progress(&self, package: &PubGrubPackage, version: &Version) {
        if let Some(reporter) = self.reporter.as_ref() {
            match &**package {
                PubGrubPackageInner::Root(_) => {}
                PubGrubPackageInner::Python(_) => {}
                PubGrubPackageInner::System(_) => {}
                PubGrubPackageInner::Marker { .. } => {}
                PubGrubPackageInner::Extra { .. } => {}
                PubGrubPackageInner::Group { .. } => {}
                PubGrubPackageInner::Package { name, .. } => {
                    reporter.on_progress(name, &VersionOrUrlRef::Version(version));
                }
            }
        }
    }

    fn on_complete(&self) {
        if let Some(reporter) = self.reporter.as_ref() {
            reporter.on_complete();
        }
    }
}

type SelectedDirectories = FxHashMap<PackageName, SelectedDirectory>;

/// All extras, groups, and markers for a name in a fork use the same URL and
/// Python requirement. A successful selection pins the metadata for that URL.
struct SelectedDirectory {
    directory: DirectorySourceDist,
    version: Version,
}

/// All known versions for each package, from the version maps and the installed packages,
/// used to keep the version sets in the partial solution minimal.
#[derive(Clone, Default)]
struct KnownVersions(FxHashMap<PackageName, Arc<[Version]>>);

impl KnownVersions {
    /// Returns the sorted, deduplicated candidate universe used to widen version sets.
    ///
    /// Results are cached on the first call per package.
    ///
    /// Every selectable version must be present: omitting one could extend an incompatibility
    /// across it, while including an unselectable version only prevents a possible simplification.
    /// The result is therefore conservative, including yanked and otherwise unavailable versions
    /// from every index plus installed versions missing from the indexes. Versions past the
    /// exclude-newer cutoff are omitted because resolution treats them as nonexistent.
    ///
    /// Non-blocking: Returns `None` if the version map hasn't been fetched yet, or if the
    /// package is not a registry package.
    fn get_or_update<'a, InstalledPackages: InstalledPackagesProvider>(
        &'a mut self,
        index: &InMemoryIndex,
        installed_packages: &InstalledPackages,
        source: PackageSource<'_>,
        package: &PubGrubPackage,
    ) -> Option<&'a [Version]> {
        let name = package.name_no_root()?;
        // Versions of packages from a URL or the workspace are not registry versions.
        let PackageSource::Registry(index_metadata) = source else {
            return None;
        };
        if !self.0.contains_key(name) {
            let response = if let Some(index_metadata) = index_metadata {
                index
                    .explicit()
                    .get(&(name.clone(), index_metadata.url().clone()))?
            } else {
                index.implicit().get(name)?
            };
            let VersionsResponse::Found(ref version_maps) = *response else {
                return None;
            };
            let mut versions: Vec<Version> = version_maps
                .iter()
                .flat_map(|version_map| version_map.included_versions().cloned())
                .chain(
                    installed_packages
                        .get_packages(name)
                        .iter()
                        .map(|dist| dist.version().clone()),
                )
                .collect();
            versions.sort_unstable();
            versions.dedup();
            self.0.insert(name.clone(), versions.into());
        }
        Some(&self.0[name][..])
    }
}

/// The operation to resume after creating a fork.
#[derive(Clone, Default)]
enum ForkContinuation {
    /// Run unit propagation and choose the next package.
    #[default]
    Propagate,
    /// Select a version for a package whose constraints have already been propagated.
    SelectVersion { package: Id<PubGrubPackage> },
    /// Use the version selected for this package by the fork operation.
    UseVersion {
        package: Id<PubGrubPackage>,
        version: Version,
    },
}

/// A pending fork shares its parent's checkpoint until it is selected for resolution.
///
/// Forks run sequentially. Keeping only their changes here avoids copying the incompatibility
/// arena and assignment history for every sibling while those siblings are still waiting.
struct PendingFork<'index> {
    state: Rc<ForkState<'index>>,
    action: ForkAction,
}

enum ForkAction {
    Initial,
    Dependencies { fork: Fork, version: Version },
    Version(VersionFork),
}

/// State that is used during unit propagation in the resolver, one instance per fork.
#[derive(Clone)]
pub(crate) struct ForkState<'index> {
    /// The internal state used by the resolver.
    ///
    /// Note that not all parts of this state are strictly internal. For
    /// example, the edges in the dependency graph generated as part of the
    /// output of resolution are derived from the "incompatibilities" tracked
    /// in this state. We also ultimately retrieve the final set of version
    /// assignments (to packages) from this state's "partial solution."
    pubgrub: State<UvDependencyProvider>,
    /// The operation to resume when this fork is next visited.
    continuation: ForkContinuation,
    /// The next package on which to run unit propagation.
    next: Id<PubGrubPackage>,
    /// The set of pinned versions we accrue throughout resolution.
    ///
    /// The key of this map is a package name, and each package name maps to
    /// a set of versions for that package. Each version in turn is mapped
    /// to the concrete distribution selected for installation, along with the
    /// concrete distribution whose metadata was used during resolution.
    /// After resolution is finished, this map is consulted to recover both the
    /// locked artifact and the metadata backing the resolved dependency edges.
    pins: FilePins<'index>,
    /// Ensure we don't have duplicate URLs in any branch.
    ///
    /// Unlike [`Urls`], we add only the URLs we have seen in this branch, and there can be only
    /// one URL per package. By prioritizing direct URL dependencies over registry dependencies,
    /// this map is populated for all direct URL packages before we look at any registry packages.
    fork_urls: ForkUrls,
    /// Ensure we don't have duplicate indexes in any branch.
    ///
    /// Unlike [`Indexes`], we add only the indexes we have seen in this branch, and there can be
    /// only one index per package.
    fork_indexes: ForkIndexes,
    /// When dependencies for a package are retrieved, this map of priorities
    /// is updated based on how each dependency was specified. Certain types
    /// of dependencies have more "priority" than others (like direct URL
    /// dependencies). These priorities help determine which package to
    /// consider next during resolution.
    priorities: PubGrubPriorities,
    /// This keeps track of the set of versions for each package that we've
    /// already visited during resolution. This avoids doing redundant work.
    added_dependencies: FxHashMap<Id<PubGrubPackage>, FxHashSet<Version>>,
    /// The last range scheduled for prefetch for each undecided package.
    pre_visited: FxHashMap<Id<PubGrubPackage>, Range<Version>>,
    /// The last version selected for each package and range in a specific environment.
    selected_versions: FxHashMap<Id<PubGrubPackage>, (Range<Version>, Version)>,
    /// A cache for parsed version maps.
    ///
    /// Per fork, since the index for a package can differ between forks.
    known_versions: KnownVersions,
    /// The marker expression that created this state.
    ///
    /// The root state always corresponds to a marker expression that is always
    /// `true` for every `MarkerEnvironment`.
    ///
    /// In non-universal mode, forking never occurs and so this marker
    /// expression is always `true`.
    ///
    /// Whenever dependencies are fetched, all requirement specifications
    /// are checked for disjointness with the marker expression of the fork
    /// in which those dependencies were fetched. If a requirement has a
    /// completely disjoint marker expression (i.e., it can never be true given
    /// that the marker expression that provoked the fork is true), then that
    /// dependency is completely ignored.
    env: ResolverEnvironment,
    /// The Python requirement for this fork. Defaults to the Python requirement for
    /// the resolution, but may be narrowed if a `python_version` marker is present
    /// in a given fork.
    ///
    /// For example, in:
    /// ```text
    /// numpy >=1.26 ; python_version >= "3.9"
    /// numpy <1.26 ; python_version < "3.9"
    /// ```
    ///
    /// The top fork has a narrower Python compatibility range, and thus can find a
    /// solution that omits Python 3.8 support.
    python_requirement: PythonRequirement,
    conflict_tracker: ConflictTracker,
    /// Prefetch package versions for packages with many rejected versions.
    ///
    /// Tracked on the fork state to avoid counting each identical version between forks as new try.
    prefetcher: BatchPrefetcher,
    /// Packages involved in any PubGrub conflict or rejection in this fork (populated only when
    /// verifying skipped declared conflicts).
    conflicted_packages: FxHashSet<PackageName>,
    /// Non-root packages that triggered a fork in this branch (populated only when verifying
    /// skipped declared conflicts).
    forked_packages: FxHashSet<(PackageName, PackageNodeKind)>,
    /// Packages requested via a non-URL (registry) dependency edge in this branch (populated only
    /// when verifying skipped declared conflicts).
    registry_requested_packages: FxHashSet<PackageName>,
}

impl<'index> ForkState<'index> {
    fn new(
        pubgrub: State<UvDependencyProvider>,
        env: ResolverEnvironment,
        python_requirement: PythonRequirement,
        prefetcher: BatchPrefetcher,
    ) -> Self {
        Self {
            continuation: ForkContinuation::Propagate,
            next: pubgrub.root_package,
            pubgrub,
            pins: FilePins::default(),
            fork_urls: ForkUrls::default(),
            fork_indexes: ForkIndexes::default(),
            priorities: PubGrubPriorities::default(),
            added_dependencies: FxHashMap::default(),
            pre_visited: FxHashMap::default(),
            selected_versions: FxHashMap::default(),
            known_versions: KnownVersions::default(),
            env,
            python_requirement,
            conflict_tracker: ConflictTracker::default(),
            prefetcher,
            conflicted_packages: FxHashSet::default(),
            forked_packages: FxHashSet::default(),
            registry_requested_packages: FxHashSet::default(),
        }
    }

    /// Visit the dependencies for the selected version of the current package, incorporating any
    /// relevant URLs and pinned indexes into the [`ForkState`].
    fn visit_package_version_dependencies(
        &mut self,
        for_package: Id<PubGrubPackage>,
        for_version: &Version,
        urls: &Urls,
        indexes: &Indexes,
        dependencies: &[PubGrubDependency],
        git: &GitResolver,
        workspace_members: &BTreeSet<PackageName>,
        resolution_strategy: &ResolutionStrategy,
        collect_evidence: bool,
    ) -> Result<(), ResolveError> {
        for dependency in dependencies {
            let PubGrubDependency {
                package,
                version,
                parent: _,
                source: _,
            } = dependency;

            let has_url = apply_dependency_source(
                dependency,
                &self.env,
                &mut self.fork_urls,
                &mut self.fork_indexes,
                urls,
                indexes,
                git,
            )?;

            if collect_evidence && !has_url {
                if let Some(name) = package.name_no_root() {
                    self.registry_requested_packages.insert(name.clone());
                }
            }

            if let Some(name) = self.pubgrub.package_store[for_package]
                .name_no_root()
                .filter(|name| !workspace_members.contains(name))
            {
                debug!(
                    "Adding transitive dependency for {name}=={for_version}: {package}{version}"
                );
            } else {
                // A dependency from the root package or `requirements.txt`.
                debug!("Adding direct dependency: {package}{version}");

                // Warn the user if a direct dependency lacks a lower bound in `--lowest` resolution.
                let missing_lower_bound = version
                    .bounding_range()
                    .is_none_or(|(lowest, _highest)| lowest == Bound::Unbounded);
                let strategy_lowest = matches!(
                    resolution_strategy,
                    ResolutionStrategy::Lowest | ResolutionStrategy::LowestDirect(..)
                );

                if !has_url && missing_lower_bound && strategy_lowest {
                    let name = package.name_no_root().unwrap();
                    // Handle cases where a package is listed both without and with a lower bound.
                    // Example:
                    // ```
                    // "coverage[toml] ; python_version < '3.11'",
                    // "coverage >= 7.10.0",
                    // ```
                    let bound_on_other_package = dependencies.iter().any(|other| {
                        Some(name) == other.package.name()
                            && !other
                                .version
                                .bounding_range()
                                .is_none_or(|(lowest, _highest)| lowest == Bound::Unbounded)
                    });

                    if !bound_on_other_package {
                        warn_user_once!(
                            "The direct dependency `{name}` is unpinned. \
                            Consider setting a lower bound when using `--resolution lowest` \
                            or `--resolution lowest-direct` to avoid using outdated versions.",
                        );
                    }
                }
            }

            // Update the package priorities.
            self.priorities.insert(package, version, &self.fork_urls);
            // As we're adding an incompatibility from the proxy package to the base package,
            // we need to register the base package.
            if let Some(base_package) = package.base_package() {
                self.priorities
                    .insert(&base_package, version, &self.fork_urls);
            }
        }

        Ok(())
    }

    /// Adds the dependencies for the selected version of the current package.
    ///
    /// For registry packages, the depending version is widened across gaps containing no other
    /// known version before its incompatibilities are added. Packages without a complete registry
    /// version map retain the selected version's singleton range.
    fn add_package_version_dependencies<InstalledPackages: InstalledPackagesProvider>(
        &mut self,
        for_package: Id<PubGrubPackage>,
        for_version: &Version,
        dependencies: Vec<PubGrubDependency>,
        index: &InMemoryIndex,
        installed_packages: &InstalledPackages,
        collect_evidence: bool,
    ) {
        for dependency in &dependencies {
            let PubGrubDependency {
                package,
                version,
                parent: _,
                source: _,
            } = dependency;

            let Some(base_package) = package.base_package() else {
                continue;
            };

            let proxy_package = self.pubgrub.package_store.alloc(package.clone());
            let base_package_id = self.pubgrub.package_store.alloc(base_package.clone());
            // Constrain the proxy and base to the same version range so conflicts reject the
            // whole range without enumerating each proxy version.
            self.pubgrub.add_dependency(
                proxy_package,
                version.clone(),
                (base_package_id, version.clone()),
            );
        }

        // Widen across gaps so rejected adjacent versions merge into contiguous ranges rather
        // than leaving one hole per version.
        let versions = self.widen_version_to_gap(for_version, index, installed_packages);
        let conflict = self.pubgrub.add_package_version_dependencies(
            self.next,
            for_version.clone(),
            versions,
            dependencies.into_iter().map(|dependency| {
                let PubGrubDependency {
                    package,
                    version,
                    parent: _,
                    source: _,
                } = dependency;
                (package, version)
            }),
        );

        // Conflict tracking: If the version was rejected due to its dependencies, record culprit
        // and affected.
        if let Some(incompatibility) = conflict {
            self.record_conflict(for_package, Some(for_version), &incompatibility, collect_evidence);
        }
    }

    /// Widens a version of the current package to the gap around it in the known versions.
    fn widen_version_to_gap<InstalledPackages: InstalledPackagesProvider>(
        &mut self,
        version: &Version,
        index: &InMemoryIndex,
        installed_packages: &InstalledPackages,
    ) -> Range<Version> {
        widen_to_gap(
            version,
            self.known_versions.get_or_update(
                index,
                installed_packages,
                PackageSource::from_fork(
                    &self.pubgrub.package_store[self.next],
                    &self.fork_urls,
                    &self.fork_indexes,
                ),
                &self.pubgrub.package_store[self.next],
            ),
        )
    }

    fn record_conflict(
        &mut self,
        affected: Id<PubGrubPackage>,
        version: Option<&Version>,
        conflict: &ConflictId<UvDependencyProvider>,
        collect_evidence: bool,
    ) {
        let mut culprit_is_real = false;
        for incompatible in self.pubgrub.conflict_packages(conflict) {
            if incompatible == affected {
                continue;
            }
            if self.pubgrub.package_store[affected].name()
                == self.pubgrub.package_store[incompatible].name()
            {
                // Don't track conflicts between a marker package and the main package, when the
                // marker is "copying" the obligations from the main package through conflicts.
                continue;
            }
            culprit_is_real = true;
            if collect_evidence {
                if let Some(name) = self.pubgrub.package_store[incompatible].name_no_root() {
                    self.conflicted_packages.insert(name.clone());
                }
            }
            let culprit_count = self
                .conflict_tracker
                .culprit
                .entry(incompatible)
                .or_default();
            *culprit_count += 1;
            if *culprit_count == CONFLICT_THRESHOLD {
                self.conflict_tracker.deprioritize.push(incompatible);
            }
        }
        // Don't track conflicts between a marker package and the main package, when the
        // marker is "copying" the obligations from the main package through conflicts.
        if culprit_is_real {
            if collect_evidence {
                if let Some(name) = self.pubgrub.package_store[affected].name_no_root() {
                    self.conflicted_packages.insert(name.clone());
                }
            }
            if tracing::enabled!(Level::DEBUG) {
                let incompatibility = self
                    .pubgrub
                    .conflict_packages(conflict)
                    .map(|package| &self.pubgrub.package_store[package])
                    .join(", ");
                if let Some(version) = version {
                    debug!(
                        "Recording dependency conflict of {}=={} from incompatibility of ({})",
                        self.pubgrub.package_store[affected], version, incompatibility
                    );
                } else {
                    debug!(
                        "Recording unit propagation conflict of {} from incompatibility of ({})",
                        self.pubgrub.package_store[affected], incompatibility
                    );
                }
            }

            let affected_count = self.conflict_tracker.affected.entry(self.next).or_default();
            *affected_count += 1;
            if *affected_count == CONFLICT_THRESHOLD {
                self.conflict_tracker.prioritize.push(self.next);
            }
        }
    }

    /// Change the priority of often conflicting packages and backtrack.
    ///
    /// To be called after unit propagation.
    fn reprioritize_conflicts(&mut self) {
        for package in self.conflict_tracker.prioritize.drain(..) {
            let changed = self
                .priorities
                .mark_conflict_early(&self.pubgrub.package_store[package]);
            if changed {
                debug!(
                    "Package {} has too many conflicts (affected), prioritizing",
                    &self.pubgrub.package_store[package]
                );
            } else {
                debug!(
                    "Package {} has too many conflicts (affected), already {:?}",
                    self.pubgrub.package_store[package],
                    self.priorities.get(&self.pubgrub.package_store[package])
                );
            }
        }

        for package in self.conflict_tracker.deprioritize.drain(..) {
            let changed = self
                .priorities
                .mark_conflict_late(&self.pubgrub.package_store[package]);
            if changed {
                debug!(
                    "Package {} has too many conflicts (culprit), deprioritizing and backtracking",
                    self.pubgrub.package_store[package],
                );
                let backtrack_level = self.pubgrub.backtrack_package(package);
                if let Some(backtrack_level) = backtrack_level {
                    debug!("Backtracked {backtrack_level} decisions");
                } else {
                    debug!(
                        "Package {} is not decided, cannot backtrack",
                        self.pubgrub.package_store[package]
                    );
                }
            } else {
                debug!(
                    "Package {} has too many conflicts (culprit), already {:?}",
                    self.pubgrub.package_store[package],
                    self.priorities.get(&self.pubgrub.package_store[package])
                );
            }
        }
    }

    /// Records that a version cannot be used.
    ///
    /// The rejected version is widened to the gap around it, so that a run of rejected versions
    /// excludes one contiguous range. The gap holds no known version but the rejected one, and
    /// none at all when that version is itself unknown: `--exclude-newer` drops a version whose
    /// files carry no upload time from [`KnownVersions::get_or_update`], but every one of its
    /// distributions is incompatible, so it cannot be selected either.
    fn add_unavailable_version<InstalledPackages: InstalledPackagesProvider>(
        &mut self,
        version: Version,
        reason: UnavailableVersion,
        index: &InMemoryIndex,
        installed_packages: &InstalledPackages,
    ) {
        let versions = self.widen_version_to_gap(&version, index, installed_packages);

        // Incompatible requires-python versions are special in that we track
        // them as incompatible dependencies instead of marking the package version
        // as unavailable directly.
        if let UnavailableVersion::IncompatibleDist(
            IncompatibleDist::Source(IncompatibleSource::RequiresPython(requires_python, kind))
            | IncompatibleDist::Wheel(IncompatibleWheel::RequiresPython(requires_python, kind)),
        ) = reason
        {
            let package = &self.next;
            let python = self.pubgrub.package_store.alloc(PubGrubPackage::from(
                PubGrubPackageInner::Python(match kind {
                    PythonRequirementKind::Installed => PubGrubPython::Installed,
                    PythonRequirementKind::Target => PubGrubPython::Target,
                }),
            ));
            self.pubgrub.add_dependency(
                *package,
                versions,
                (
                    python,
                    Range::from_versions(release_specifiers_to_ranges(requires_python)),
                ),
            );
            self.pubgrub
                .partial_solution
                .add_decision(self.next, version);
            return;
        }
        self.pubgrub
            .add_unavailable(self.next, versions, UnavailableReason::Version(reason));
    }

    fn with_continuation(mut self, continuation: ForkContinuation) -> Self {
        self.continuation = continuation;
        self
    }

    /// Narrow the environment and Python requirement, invalidating candidates from the parent fork.
    fn with_env(mut self, env: ResolverEnvironment) -> Self {
        self.selected_versions.clear();
        self.env = env;
        // If the fork contains a narrowed Python requirement, apply it.
        if let Some(req) = self.env.narrow_python_requirement(&self.python_requirement) {
            debug!("Narrowed `requires-python` bound to: {}", req.target());
            self.python_requirement = req;
        }
        self
    }

    /// Returns the URL or index for a package and version.
    ///
    /// In practice, exactly one of the returned values will be `Some`.
    fn source(
        &self,
        name: &PackageName,
        version: &Version,
    ) -> (Option<&Arc<VerbatimParsedUrl>>, Option<&IndexUrl>) {
        let url = self.fork_urls.get(name);
        let index = url
            .is_none()
            .then(|| {
                self.pins
                    .get(name, version)
                    .expect("Every package should be pinned")
                    .index()
            })
            .flatten();
        (url, index)
    }

    fn into_resolution(
        mut self,
        collect_evidence: bool,
    ) -> (
        Resolution<'index>,
        Option<ForkConflictEvidence>,
        IncompatibilityArena<UvDependencyProvider>,
    ) {
        let solution: FxHashMap<_, _> = self.pubgrub.partial_solution.extract_solution().collect();
        // Node order can affect diagnostic order and which artifact hashes `requirements.txt`
        // emits when it merges the same package version from different sources.
        let nodes: FxHashMap<_, _> = solution
            .iter()
            .filter_map(|(&package, version)| {
                if let PubGrubPackageInner::Package {
                    name,
                    kind,
                    marker: MarkerTree::TRUE,
                } = &*self.pubgrub.package_store[package]
                {
                    let (url, index) = self.source(name, version);
                    Some((
                        ResolutionPackage {
                            name: name.clone(),
                            kind: kind.clone(),
                            url: url.cloned(),
                            index: index.cloned(),
                        },
                        version.clone(),
                    ))
                } else {
                    None
                }
            })
            .collect();
        let nodes: Vec<_> = nodes.into_iter().collect();
        let node_indices: FxHashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(index, (package, version))| {
                (
                    (
                        &package.name,
                        &package.kind,
                        package.url.as_ref(),
                        package.index.as_ref(),
                        version,
                    ),
                    ResolutionNodeId(index),
                )
            })
            .collect();

        let edge_count: usize = solution
            .keys()
            .filter_map(|package| self.pubgrub.dependencies(*package).size_hint().1)
            .sum();
        let mut edges: Vec<ResolutionDependencyEdge> = Vec::with_capacity(edge_count);
        let mut edges_with_ranges: Vec<(Option<ResolutionNodeId>, ResolutionNodeId, Range<Version>)> =
            if collect_evidence {
                Vec::with_capacity(edge_count)
            } else {
                Vec::new()
            };
        for (package, self_version) in &solution {
            let (self_name, self_kind) = match &*self.pubgrub.package_store[*package] {
                PubGrubPackageInner::Package { name, kind, .. } => (Some(name), kind),
                PubGrubPackageInner::Root(_) => (None, &PackageNodeKind::Base),
                PubGrubPackageInner::Python(_)
                | PubGrubPackageInner::System(_)
                | PubGrubPackageInner::Marker { .. }
                | PubGrubPackageInner::Extra { .. }
                | PubGrubPackageInner::Group { .. } => continue,
            };
            let from = self_name.map(|name| {
                let (url, index) = self.source(name, self_version);
                node_indices[&(name, self_kind, url, index, self_version)]
            });
            for dependency in self.pubgrub.dependencies(*package) {
                if *package != dependency.dependent {
                    continue;
                }
                if !dependency.dependent_versions.contains(self_version) {
                    continue;
                }
                let Some(dependency_range) = dependency.dependency_versions else {
                    continue;
                };
                let Some(dependency_version) = solution.get(&dependency.dependency) else {
                    continue;
                };
                if !dependency_range.contains(dependency_version) {
                    continue;
                }

                let dependency_package = &self.pubgrub.package_store[dependency.dependency];

                let (name, kind, marker) = match &**dependency_package {
                    PubGrubPackageInner::Package { name, kind, marker } => {
                        debug_assert!(kind.is_base(), "Packages should depend on a variant proxy");

                        // Ignore self-dependencies (e.g., `tensorflow-macos` depends on `tensorflow-macos`),
                        // but allow groups to depend on other groups, or on the package itself.
                        if self_kind.group().is_none() && self_name == Some(name) {
                            continue;
                        }
                        (name, kind.clone(), *marker)
                    }
                    PubGrubPackageInner::Marker { name, marker } => {
                        if self_kind.group().is_none() && self_name == Some(name) {
                            continue;
                        }
                        (name, PackageNodeKind::Base, *marker)
                    }
                    PubGrubPackageInner::Extra {
                        name,
                        extra,
                        marker,
                    } => {
                        if self_kind.group().is_none() {
                            debug_assert!(self_name != Some(name), "Extras should be flattened");
                        }
                        (name, PackageNodeKind::Extra(extra.clone()), *marker)
                    }
                    PubGrubPackageInner::Group {
                        name,
                        group,
                        marker,
                    } => {
                        debug_assert!(self_name != Some(name), "Groups should be flattened");
                        (name, PackageNodeKind::Group(group.clone()), *marker)
                    }
                    PubGrubPackageInner::Root(_)
                    | PubGrubPackageInner::Python(_)
                    | PubGrubPackageInner::System(_) => continue,
                };
                let (url, index) = self.source(name, dependency_version);
                let to = node_indices[&(name, &kind, url, index, dependency_version)];
                edges.push(ResolutionDependencyEdge { from, to, marker });
                if collect_evidence {
                    edges_with_ranges.push((from, to, dependency_range.clone()));
                }

                // An extra proxy requires both the extra and its base package. A group proxy
                // only requires the group itself.
                if let PubGrubPackageInner::Extra { .. } = &**dependency_package {
                    let base_to = node_indices
                        [&(name, &PackageNodeKind::Base, url, index, dependency_version)];
                    edges.push(ResolutionDependencyEdge {
                        from,
                        to: base_to,
                        marker,
                    });
                    if collect_evidence {
                        edges_with_ranges.push((from, base_to, dependency_range.clone()));
                    }
                }
            }
        }

        let evidence = collect_evidence.then(|| ForkConflictEvidence {
            nodes: nodes.clone(),
            edges_with_ranges,
            conflicted_packages: self.conflicted_packages,
            forked_packages: self.forked_packages,
            registry_requested_packages: self.registry_requested_packages,
            env: self.env.clone(),
        });

        // The owned result contains no solver IDs or borrowed incompatibility records.
        let arena = self.pubgrub.take_incompatibility_arena();
        (
            Resolution {
                nodes,
                edges,
                pins: self.pins,
                env: self.env,
            },
            evidence,
            arena,
        )
    }
}

/// Outcome of a single `solve_attempt` when selective conflict forking is enabled.
enum SolveAttemptError {
    /// One or more skipped conflict sets were implicated and should be promoted for a retry.
    Promote(Vec<usize>),
    /// Unrecoverable error to return to the caller.
    Fatal(ResolveError),
}

impl From<ResolveError> for SolveAttemptError {
    fn from(err: ResolveError) -> Self {
        Self::Fatal(err)
    }
}

/// Lightweight per-fork resolution summary used to verify that skipped declared conflict sets
/// cannot alter any selected package version, source, or fork structure.
struct ForkConflictEvidence {
    nodes: Vec<(ResolutionPackage, Version)>,
    edges_with_ranges: Vec<(Option<ResolutionNodeId>, ResolutionNodeId, Range<Version>)>,
    conflicted_packages: FxHashSet<PackageName>,
    forked_packages: FxHashSet<(PackageName, PackageNodeKind)>,
    registry_requested_packages: FxHashSet<PackageName>,
    env: ResolverEnvironment,
}

/// Close `active` under connected components of shared [`ConflictItem`]s so conflict sets that
/// share an item are always split together.
fn close_conflict_components(conflicts: &Conflicts, active: &mut [bool]) {
    let mut active_items: crate::FxHashbrownSet<&ConflictItem> = conflicts
        .iter()
        .zip(active.iter())
        .filter(|(_, is_active)| **is_active)
        .flat_map(|(set, _)| set.iter())
        .collect();
    loop {
        let mut changed = false;
        for (set, is_active) in conflicts.iter().zip(active.iter_mut()) {
            if *is_active {
                continue;
            }
            if set.iter().any(|item| active_items.contains(item)) {
                *is_active = true;
                active_items.extend(set.iter());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

fn node_matches_conflict_item(package: &ResolutionPackage, item: &ConflictItem) -> bool {
    if &package.name != item.package() {
        return false;
    }
    match (item.kind(), &package.kind) {
        (ConflictKind::Extra(extra), PackageNodeKind::Extra(pkg_extra)) => extra == pkg_extra,
        (ConflictKind::Group(group), PackageNodeKind::Group(pkg_group)) => group == pkg_group,
        (ConflictKind::Project, PackageNodeKind::Base) => true,
        _ => false,
    }
}

fn node_conflict_item(package: &ResolutionPackage) -> Option<ConflictItemRef<'_>> {
    match &package.kind {
        PackageNodeKind::Base => Some(ConflictItemRef::from(&package.name)),
        PackageNodeKind::Extra(extra) => Some(ConflictItemRef::from((&package.name, extra))),
        PackageNodeKind::Group(group) => Some(ConflictItemRef::from((&package.name, group))),
    }
}

fn is_conflict_recoverable_error(err: &ResolveError) -> bool {
    match err {
        ResolveError::Dependencies(inner, ..) => is_conflict_recoverable_error(inner),
        ResolveError::ConflictingUrls { .. }
        | ResolveError::ConflictingIndexesForEnvironment { .. }
        | ResolveError::ConflictingIndexes(..)
        | ResolveError::DisallowedUrl { .. }
        | ResolveError::UnhashedPackage(_)
        | ResolveError::PackageUnavailable(_) => true,
        _ => false,
    }
}

fn conflict_error_package_name(err: &ResolveError) -> Option<&PackageName> {
    match err {
        ResolveError::Dependencies(inner, ..) => conflict_error_package_name(inner),
        ResolveError::ConflictingUrls { package_name, .. }
        | ResolveError::ConflictingIndexesForEnvironment { package_name, .. }
        | ResolveError::ConflictingIndexes(package_name, ..)
        | ResolveError::DisallowedUrl {
            name: package_name, ..
        }
        | ResolveError::UnhashedPackage(package_name)
        | ResolveError::PackageUnavailable(package_name) => Some(package_name),
        _ => None,
    }
}

/// Apply one dependency's canonical URL and explicit index constraints to a fork.
///
/// Returns whether the dependency supplies a URL, for lower-bound diagnostics.
fn apply_dependency_source(
    dependency: &PubGrubDependency,
    env: &ResolverEnvironment,
    fork_urls: &mut ForkUrls,
    fork_indexes: &mut ForkIndexes,
    urls: &Urls,
    indexes: &Indexes,
    git: &GitResolver,
) -> Result<bool, ResolveError> {
    let Some(name) = dependency.package.name() else {
        return Ok(false);
    };
    let mut has_url = false;
    // Apply URL canonicalization and overrides before checking for conflicting sources.
    for url in urls.get_url(env, name, dependency.source.verbatim_url(), git)? {
        fork_urls.insert(name, url, env)?;
        has_url = true;
    }
    if let Some(index) = dependency.source.explicit_index() {
        fork_indexes.insert(name, index, env)?;
    }
    for index in indexes.get(name, env) {
        fork_indexes.insert(name, index, env)?;
    }
    Ok(has_url)
}

/// Widens a single version to the largest interval that contains no other known version
/// ([`Ranges::widen_versions`]).
///
/// The interval adds only versions the registry does not list, which can never be selected, so an
/// incompatibility recorded for it holds for the same selectable versions.
///
/// Returns the singleton range when the known versions are unavailable, as for a URL or workspace
/// package, and for an empty list, which would otherwise widen to the full range.
fn widen_to_gap(version: &Version, known_versions: Option<&[Version]>) -> Range<Version> {
    let versions = Range::singleton(version.clone());
    match known_versions {
        Some(known_versions) if !known_versions.is_empty() => {
            versions.widen_versions(known_versions)
        }
        _ => versions,
    }
}

/// A message from the solver to the metadata fetcher.
#[derive(Debug)]
pub(crate) enum Request {
    /// Start a new resolver fork with an independent set of prefetches.
    Fork,
    /// A request to fetch the metadata for a package.
    Package(PackageName, Option<IndexMetadata>),
    /// A request to fetch the metadata for a built or source distribution.
    Dist(Dist),
    /// A request to fetch the metadata from an already-installed distribution.
    Installed(InstalledDist),
    /// A request to fetch variant metadata for a selected version.
    VariantsJson(RegistryVariantsJson),
    /// A request to read embedded variant metadata from a wheel.
    WheelVariant {
        wheel: BuiltDist,
        response: oneshot::Sender<Option<ParsedVariantsJsonResponse>>,
    },
    /// Prefetch metadata for the candidate favored by the requesting fork's environment and pins.
    Prefetch(
        PackageName,
        Range<Version>,
        PythonRequirement,
        Option<PackagePreferences>,
        ResolverEnvironment,
    ),
}

impl<'a> From<ResolvedDistRef<'a>> for Request {
    fn from(dist: ResolvedDistRef<'a>) -> Self {
        // N.B. This is almost identical to `ResolvedDistRef::to_owned`, but
        // creates a `Request` instead of a `ResolvedDist`. There's probably
        // some room for DRYing this up a bit. The obvious way would be to
        // add a method to create a `Dist`, but a `Dist` cannot be represented
        // as an installed dist.
        match dist {
            ResolvedDistRef::InstallableRegistrySourceDist { sdist, prioritized } => {
                // This is okay because we're only here if the prioritized dist
                // has an sdist, so this always succeeds.
                let source = prioritized.source_dist().expect("a source distribution");
                assert_eq!(
                    (&sdist.name, &sdist.version),
                    (&source.name, &source.version),
                    "expected chosen sdist to match prioritized sdist"
                );
                Self::Dist(Dist::Source(SourceDist::Registry(source)))
            }
            ResolvedDistRef::InstallableRegistryBuiltDist {
                wheel, prioritized, ..
            } => {
                assert_eq!(
                    Some(&wheel.filename),
                    prioritized.best_wheel().map(|(wheel, _)| &wheel.filename),
                    "expected chosen wheel to match best wheel"
                );
                // This is okay because we're only here if the prioritized dist
                // has at least one wheel, so this always succeeds.
                let built = prioritized.built_dist().expect("at least one wheel");
                Self::Dist(Dist::Built(BuiltDist::Registry(built)))
            }
            ResolvedDistRef::Installed { dist } => Self::Installed(dist.clone()),
        }
    }
}

impl Display for Request {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fork => f.write_str("Fork"),
            Self::Package(package_name, _) => {
                write!(f, "Versions {package_name}")
            }
            Self::Dist(dist) => {
                write!(f, "Metadata `{dist}`")
            }
            Self::Installed(dist) => {
                write!(f, "Installed metadata `{dist}`")
            }
            Self::VariantsJson(variants_json) => {
                write!(f, "Variant metadata `{}`", variants_json.filename)
            }
            Self::WheelVariant { wheel, .. } => {
                write!(f, "Variant metadata `{}`", wheel.wheel_filename())
            }
            Self::Prefetch(package_name, range, ..) => {
                write!(f, "Prefetch {package_name} {range}")
            }
        }
    }
}

#[derive(Debug)]
#[expect(clippy::large_enum_variant)]
enum Response {
    /// The returned metadata for a package hosted on a registry.
    Package(PackageName, Option<IndexUrl>, VersionsResponse),
    /// The returned metadata for a distribution.
    Dist {
        dist: Dist,
        metadata: MetadataResponse,
    },
    /// The returned metadata for an already-installed distribution.
    Installed {
        dist: InstalledDist,
        metadata: MetadataResponse,
    },
    /// The response to a variant metadata request.
    VariantsJson {
        variants_json: RegistryVariantsJson,
        response: ParsedVariantsJsonResponse,
    },
}

/// Information about the dependencies for a particular package.
///
/// This effectively distills the dependency metadata of a package down into
/// its pubgrub specific constituent parts: each dependency package has a range
/// of possible versions.
enum Dependencies {
    /// Package dependencies are not available.
    Unavailable(UnavailableVersion),
    /// Container for all available package versions.
    ///
    /// Note that in universal mode, it is possible and allowed for multiple
    /// `PubGrubPackage` values in this list to have the same package name.
    /// These conflicts are resolved via [`ForkedDependencies::from_dependencies_universal`].
    Available(Vec<PubGrubDependency>),
    /// Package metadata has a `Requires-Python` specifier that is incompatible with the target.
    RequiresPython(VersionSpecifiers),
    /// Dependencies that should never result in a fork.
    ///
    /// For example, the dependencies of a `Marker` package will have the
    /// same name and version, but differ according to marker expressions.
    /// But we never want this to result in a fork.
    Unforkable(Vec<PubGrubDependency>),
}

impl Dependencies {
    fn from_requirements(
        dependencies: Result<Vec<PubGrubDependency>, UnsatisfiableRequirement>,
    ) -> Self {
        match dependencies {
            Ok(dependencies) => Self::Available(dependencies),
            Err(requirement) => {
                Self::Unavailable(UnavailableVersion::UnsatisfiableDependency(requirement))
            }
        }
    }
}

/// A package's [`Dependencies`], possibly split by requirement markers or declared conflicts.
#[derive(Debug)]
enum ForkedDependencies {
    /// Package dependencies are not available.
    Unavailable(UnavailableVersion),
    /// No forking occurred.
    ///
    /// This is the same as `Dependencies::Available`.
    Unforked(Vec<PubGrubDependency>),
    /// Two or more forks for this package version.
    Forked {
        forks: Vec<Fork>,
        /// Packages whose requirements or conflicts were considered for splitting.
        diverging_packages: BTreeSet<PackageName>,
    },
    /// Package metadata has a `Requires-Python` specifier that is incompatible with the target.
    RequiresPython(VersionSpecifiers),
}

impl ForkedDependencies {
    /// Turn a flat list of dependencies into a potential set of forked
    /// groups of dependencies.
    fn from_dependencies_universal(
        dependencies: Dependencies,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        conflicts: &Conflicts,
    ) -> Self {
        let deps = match dependencies {
            Dependencies::Available(deps) => deps,
            Dependencies::Unforkable(deps) => return Self::Unforked(deps),
            Dependencies::RequiresPython(requires_python) => {
                return Self::RequiresPython(requires_python);
            }
            Dependencies::Unavailable(err) => return Self::Unavailable(err),
        };
        let mut name_to_deps: BTreeMap<PackageName, Vec<PubGrubDependency>> = BTreeMap::new();
        for dep in deps {
            let name = dep
                .package
                .name()
                .expect("dependency always has a name")
                .clone();
            name_to_deps.entry(name).or_default().push(dep);
        }
        let (mut forks, diverging_packages) =
            Self::fork(name_to_deps, env, python_requirement, conflicts);
        if forks.is_empty() {
            Self::Unforked(vec![])
        } else if forks.len() == 1 {
            Self::Unforked(forks.pop().unwrap().dependencies)
        } else {
            Self::Forked {
                forks,
                diverging_packages,
            }
        }
    }

    /// Noop companion to [`ForkedDependencies::from_dependencies_universal`] for non-universal
    /// resolutions with a fixed marker environment.
    fn from_dependencies_platform_specific(dependencies: Dependencies) -> Self {
        match dependencies {
            Dependencies::Available(deps) | Dependencies::Unforkable(deps) => Self::Unforked(deps),
            Dependencies::RequiresPython(requires_python) => Self::RequiresPython(requires_python),
            Dependencies::Unavailable(err) => Self::Unavailable(err),
        }
    }

    /// Build a list of forks determined from the dependencies of a single package.
    ///
    /// Any time a marker expression is seen that is not true for all possible
    /// marker environments, it is possible for it to introduce a new fork.
    ///
    /// Returns the forks and the package names to report in split diagnostics.
    fn fork(
        name_to_deps: BTreeMap<PackageName, Vec<PubGrubDependency>>,
        env: &ResolverEnvironment,
        python_requirement: &PythonRequirement,
        conflicts: &Conflicts,
    ) -> (Vec<Fork>, BTreeSet<PackageName>) {
        let python_marker = python_requirement.to_marker_tree();

        let mut forks = vec![Fork::new(env.clone())];
        let mut diverging_packages = BTreeSet::new();
        for (name, deps) in name_to_deps {
            // Fork when sibling requirements have different markers. Keeping a single
            // solution otherwise limits the number of forks, but can miss conflicts
            // between requirements from different parents.
            //
            // Also fork when the marker raises the Python lower bound. For example, a
            // project supporting Python 3.10 can select a version requiring Python 3.11
            // if the dependency is conditional on `python_version >= '3.11'`.
            let first_marker = deps[0].package.marker();
            let fork_on_requirements = deps.iter().any(|dep| dep.package.marker() != first_marker)
                || marker::requires_python(first_marker)
                    .is_some_and(|bound| python_requirement.raises(&bound));

            for dep in deps {
                let dependency_marker = dep.package.marker();
                if fork_on_requirements && !dependency_marker.is_true() {
                    if !env.included_by_marker(dependency_marker) {
                        continue;
                    }
                    diverging_packages.insert(name.clone());
                    let mut new = Vec::new();
                    for fork in std::mem::take(&mut forks) {
                        let Some((with, without)) = fork_by_marker(&fork.env, dependency_marker)
                        else {
                            // Forking on wheel availability can produce a fork outside
                            // Requires-Python even if the dependency applies to the entire fork.
                            if fork.env.included_by_marker(python_marker) {
                                new.push(fork);
                            }
                            continue;
                        };
                        // Push the matching fork last so it's solved first when priorities tie.
                        for env in [without, with] {
                            if env.included_by_marker(python_marker) {
                                let mut fork = fork.clone();
                                fork.set_env(env);
                                new.push(fork);
                            }
                        }
                    }
                    forks = new;
                }

                for fork in &mut forks {
                    if fork.env.included_by_marker(dependency_marker) {
                        fork.add_dependency(dep.clone());
                    }
                }
            }
        }
        // When there is a conflicting group configuration, we need
        // to potentially add more forks. Each fork added contains an
        // exclusion list of conflicting groups where dependencies with
        // the corresponding package and extra name are forcefully
        // excluded from that group.
        //
        // We specifically iterate on conflicting groups and
        // potentially re-generate all forks for each one. We do it
        // this way in case there are multiple sets of conflicting
        // groups that impact the forks here.
        //
        // For example, if we have conflicting groups {x1, x2} and {x3,
        // x4}, we need to make sure the forks generated from one set
        // also account for the other set.
        for set in conflicts.iter() {
            let mut new = vec![];
            for fork in std::mem::take(&mut forks) {
                // Check if this conflict set is relevant to this fork. We need two conditions:
                //
                // 1. At least one item has dependencies in this fork (otherwise there's nothing to
                //    fork on).
                // 2. At least two items are not already excluded in this fork's environment
                //    (otherwise the conflict constraint is already satisfied and no fork is
                //    needed).
                let mut has_conflicting_dependency = false;
                for item in set.iter() {
                    if fork.contains_conflicting_item(item.as_ref()) {
                        has_conflicting_dependency = true;
                        diverging_packages.insert(item.package().clone());
                        break;
                    }
                }
                if !has_conflicting_dependency {
                    new.push(fork);
                    continue;
                }

                // If fewer than two items in this conflict set are still possible (not already
                // excluded) in this fork, the conflict constraint is already satisfied by prior
                // forking. We can skip the full N+1 fork split if the single remaining non-excluded
                // item doesn't appear in any other conflict set (since it would never need its own
                // "excluded" variant).
                let non_excluded: Vec<_> = set
                    .iter()
                    .filter(|item| fork.env.included_by_group(item.as_ref()))
                    .collect();
                if non_excluded.len() < 2 {
                    // Check if any non-excluded item still has a live conflict in another set —
                    // i.e., another set where this item AND at least one other non-excluded item
                    // both appear. If so, we still need to fork to create the "excluded" variant
                    // for that item.
                    let dominated = non_excluded.iter().all(|item| {
                        !conflicts.iter().any(|other_set| {
                            !std::ptr::eq(set, other_set)
                                && other_set.contains(item.package(), item.kind().as_ref())
                                && other_set
                                    .iter()
                                    .filter(|other_item| {
                                        other_item.package() != item.package()
                                            || other_item.kind() != item.kind()
                                    })
                                    .any(|other_item| {
                                        fork.env.included_by_group(other_item.as_ref())
                                    })
                        })
                    });
                    if dominated {
                        // When dependencies are added to forks, we check `included_by_marker` but
                        // not on whether the dependency's conflict item is included by the fork's
                        // environment so there may be extraneous dependencies and we need to filter
                        // the fork to clean up dependencies gated on already-excluded extras.
                        let rules: Vec<_> = set
                            .iter()
                            .filter(|item| !fork.env.included_by_group(item.as_ref()))
                            .cloned()
                            .map(Err)
                            .collect();
                        if let Some(filtered) = fork.filter(rules) {
                            new.push(filtered);
                        }
                        continue;
                    }
                }

                // Create a fork that excludes ALL conflicts.
                if let Some(fork_none) = fork.clone().filter(set.iter().cloned().map(Err)) {
                    new.push(fork_none);
                }

                // Now create a fork for each conflicting group, where
                // that fork excludes every *other* conflicting group.
                //
                // So if we have conflicting extras foo, bar and baz,
                // then this creates three forks: one that excludes
                // {foo, bar}, one that excludes {foo, baz} and one
                // that excludes {bar, baz}.
                for (i, _) in set.iter().enumerate() {
                    let fork_allows_group = fork.clone().filter(
                        set.iter()
                            .cloned()
                            .enumerate()
                            .map(|(j, group)| if i == j { Ok(group) } else { Err(group) }),
                    );
                    if let Some(fork_allows_group) = fork_allows_group {
                        new.push(fork_allows_group);
                    }
                }
            }
            forks = new;
        }
        (forks, diverging_packages)
    }
}

/// A single fork in a list of dependencies.
///
/// A fork corresponds to the full list of dependencies for a package,
/// but with any conflicting dependency specifications omitted. For
/// example, if we have `a<2 ; sys_platform == 'foo'` and `a>=2 ;
/// sys_platform == 'bar'`, then because the dependency specifications
/// have the same name and because the marker expressions are disjoint,
/// a fork occurs. One fork will contain `a<2` but not `a>=2`, while
/// the other fork will contain `a>=2` but not `a<2`.
#[derive(Clone, Debug)]
struct Fork {
    /// The list of dependencies for this fork, guaranteed to be conflict
    /// free. (i.e., There are no two packages with the same name with
    /// non-overlapping marker expressions.)
    ///
    /// Note that callers shouldn't mutate this sequence directly. Instead,
    /// they should use `add_forked_package` or `add_nonfork_package`. Namely,
    /// it should be impossible for a package with a marker expression that is
    /// disjoint from the marker expression on this fork to be added.
    dependencies: Vec<PubGrubDependency>,
    /// The conflicting groups in this fork.
    ///
    /// This exists to make some access patterns more efficient. Namely,
    /// it makes it easy to check whether there's a dependency with a
    /// particular conflicting group in this fork.
    conflicts: crate::FxHashbrownSet<ConflictItem>,
    /// The resolver environment for this fork.
    ///
    /// Principally, this corresponds to the markers in this for. So in the
    /// example above, the `a<2` fork would have `sys_platform == 'foo'`, while
    /// the `a>=2` fork would have `sys_platform == 'bar'`.
    ///
    /// If this fork was generated from another fork, then this *includes*
    /// the criteria from its parent. i.e., Its marker expression represents
    /// the intersection of the marker expression from its parent and any
    /// additional marker expression generated by addition forking based on
    /// conflicting dependency specifications.
    env: ResolverEnvironment,
}

impl Fork {
    /// Create a new fork with no dependencies with the given resolver
    /// environment.
    fn new(env: ResolverEnvironment) -> Self {
        Self {
            dependencies: vec![],
            conflicts: crate::FxHashbrownSet::default(),
            env,
        }
    }

    /// Add a dependency to this fork.
    fn add_dependency(&mut self, dep: PubGrubDependency) {
        if let Some(conflicting_item) = dep.conflicting_item() {
            self.conflicts.insert(conflicting_item.to_owned());
        }
        self.dependencies.push(dep);
    }

    /// Sets the resolver environment to the one given.
    ///
    /// Any dependency in this fork that does not satisfy the given environment
    /// is removed.
    fn set_env(&mut self, env: ResolverEnvironment) {
        self.env = env;
        self.dependencies.retain(|dep| {
            let marker = dep.package.marker();
            if self.env.included_by_marker(marker) {
                return true;
            }
            if let Some(conflicting_item) = dep.conflicting_item() {
                self.conflicts.remove(&conflicting_item);
            }
            false
        });
    }

    /// Returns true if any of the dependencies in this fork contain a
    /// dependency with the given package and extra values.
    fn contains_conflicting_item(&self, item: ConflictItemRef<'_>) -> bool {
        self.conflicts.contains(&item)
    }

    /// Include or Exclude the given groups from this fork.
    ///
    /// This removes all dependencies matching the given conflicting groups.
    ///
    /// If the exclusion rules would result in a fork with an unsatisfiable
    /// resolver environment, then this returns `None`.
    fn filter(
        mut self,
        rules: impl IntoIterator<Item = Result<ConflictItem, ConflictItem>>,
    ) -> Option<Self> {
        self.env = self.env.filter_by_group(rules)?;
        self.dependencies.retain(|dep| {
            let Some(conflicting_item) = dep.conflicting_item() else {
                return true;
            };
            if self.env.included_by_group(conflicting_item) {
                return true;
            }
            match conflicting_item.kind() {
                // We should not filter entire projects unless they're a top-level dependency
                // Otherwise, we'll fail to solve for children of the project, like extras
                ConflictKindRef::Project => {
                    if dep.parent.is_some() {
                        return true;
                    }
                }
                ConflictKindRef::Group(_) => {}
                ConflictKindRef::Extra(_) => {}
            }
            self.conflicts.remove(&conflicting_item);
            false
        });
        Some(self)
    }

    /// Compare forks by their lower `requires-python` bounds.
    fn cmp_requires_python(&self, other: &Self) -> Ordering {
        cmp_requires_python(&self.env, &other.env)
    }

    /// Compare forks, preferring forks with upper bounds.
    fn cmp_upper_bounds(&self, other: &Self) -> Ordering {
        // We'd prefer to solve `numpy <= 2` before solving `numpy >= 1`, since the resolution
        // produced by the former might work for the latter, but the inverse is unlikely to be true
        // due to maximum version selection. (Selecting `numpy==2.0.0` would satisfy both forks, but
        // selecting the latest `numpy` would not.)
        let self_upper_bounds = self
            .dependencies
            .iter()
            .filter(|dep| {
                dep.version
                    .bounding_range()
                    .is_some_and(|(_, upper)| !matches!(upper, Bound::Unbounded))
            })
            .count();
        let other_upper_bounds = other
            .dependencies
            .iter()
            .filter(|dep| {
                dep.version
                    .bounding_range()
                    .is_some_and(|(_, upper)| !matches!(upper, Bound::Unbounded))
            })
            .count();

        self_upper_bounds.cmp(&other_upper_bounds)
    }
}

/// Compare resolver environments by their lower Python bounds.
fn cmp_requires_python(
    self_env: &ResolverEnvironment,
    other_env: &ResolverEnvironment,
) -> Ordering {
    // A higher `requires-python` requirement indicates a _higher-priority_ fork.
    //
    // This ordering ensures that we prefer choosing the highest version for each fork based on
    // its `requires-python` requirement.
    //
    // The reverse would prefer choosing fewer versions, at the cost of using older package
    // versions on newer Python versions. For example, if reversed, we'd prefer to solve `<3.7
    // before solving `>=3.7`, since the resolution produced by the former might work for the
    // latter, but the inverse is unlikely to be true.
    let self_bound = self_env.requires_python().unwrap_or_default();
    let other_bound = other_env.requires_python().unwrap_or_default();
    self_bound.lower().cmp(other_bound.lower())
}

impl Eq for Fork {}

impl PartialEq for Fork {
    fn eq(&self, other: &Self) -> bool {
        self.dependencies == other.dependencies && self.env == other.env
    }
}

#[derive(Debug, Clone)]
pub(crate) struct VersionFork {
    /// The environment to use in the fork.
    env: ResolverEnvironment,
    /// The initial package to select in the fork.
    id: Id<PubGrubPackage>,
    /// The initial version to set for the selected package in the fork.
    version: Option<Version>,
}

/// Verify that the metadata belongs to the selected package.
///
/// A prefetch or another requirement for the same URL may have registered the metadata
/// before the solver selected this package.
fn validate_metadata_name(
    name: &PackageName,
    metadata: &Metadata,
) -> Result<(), uv_distribution::Error> {
    if &metadata.name != name {
        return Err(uv_distribution::Error::WheelMetadataNameMismatch {
            given: name.clone(),
            metadata: metadata.name.clone(),
        });
    }
    Ok(())
}

/// Enrich a [`ResolveError`] with additional information about why a given package was included.
fn enrich_dependency_error(
    error: ResolveError,
    id: Id<PubGrubPackage>,
    version: &Version,
    pubgrub: &State<UvDependencyProvider>,
) -> ResolveError {
    let Some(name) = pubgrub.package_store[id].name_no_root() else {
        return error;
    };
    let chain = DerivationChainBuilder::from_state(id, version, pubgrub).unwrap_or_default();
    ResolveError::Dependencies(Box::new(error), name.clone(), version.clone(), chain)
}

/// Compute the set of markers for which a package is known to be relevant.
fn find_environments(id: Id<PubGrubPackage>, state: &State<UvDependencyProvider>) -> MarkerTree {
    let package = &state.package_store[id];
    if package.is_root() {
        return MarkerTree::TRUE;
    }

    // First, collect the reverse-dependency closure for the package. We limit the propagation
    // below to this subgraph so cycles in unrelated packages don't matter here.
    let mut ancestors = FxHashSet::default();
    let mut stack = vec![id];
    let mut root = None;
    ancestors.insert(id);

    while let Some(current) = stack.pop() {
        for dependency in state.dependencies(current) {
            let parent = dependency.dependent;
            if current != dependency.dependency {
                continue;
            }
            if ancestors.insert(parent) {
                if state.package_store[parent].is_root() {
                    root = Some(parent);
                }
                stack.push(parent);
            }
        }
    }

    let Some(root) = root else {
        return MarkerTree::FALSE;
    };

    // Propagate markers forward from the root through the collected subgraph. This reaches a
    // fixpoint even in the presence of cycles, unlike the recursive reverse walk above.
    let mut environments = FxHashMap::default();
    let mut queue = VecDeque::from([root]);
    environments.insert(root, MarkerTree::TRUE);

    while let Some(current) = queue.pop_front() {
        let Some(current_environment) = environments.get(&current).copied() else {
            continue;
        };
        for dependency in state.dependencies(current) {
            let parent = dependency.dependent;
            let child = dependency.dependency;
            if current != parent || !ancestors.contains(&child) {
                continue;
            }

            let mut next_environment = state.package_store[child].marker();
            next_environment = next_environment.and(current_environment);

            let entry = environments.entry(child).or_insert(MarkerTree::FALSE);
            let mut combined = *entry;
            combined = combined.or(next_environment);
            if combined != *entry {
                *entry = combined;
                queue.push_back(child);
            }
        }
    }

    environments.remove(&id).unwrap_or(MarkerTree::FALSE)
}

#[derive(Debug, Default, Clone)]
struct ConflictTracker {
    /// How often a decision on the package was discarded due to another package decided earlier.
    affected: FxHashMap<Id<PubGrubPackage>, usize>,
    /// Package(s) to be prioritized after the next unit propagation
    ///
    /// Distilled from `affected` for fast checking in the hot loop.
    prioritize: Vec<Id<PubGrubPackage>>,
    /// How often a package was decided earlier and caused another package to be discarded.
    culprit: FxHashMap<Id<PubGrubPackage>, usize>,
    /// Package(s) to be de-prioritized after the next unit propagation
    ///
    /// Distilled from `culprit` for fast checking in the hot loop.
    deprioritize: Vec<Id<PubGrubPackage>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions(versions: &[&str]) -> Vec<Version> {
        versions
            .iter()
            .map(|version| version.parse().expect("valid version"))
            .collect()
    }

    #[test]
    fn widens_a_version_to_its_gap() {
        let known_versions = versions(&["1.0", "2.0", "3.0"]);
        let version: Version = "2.0".parse().expect("valid version");

        // A version between two others widens to the open interval between them.
        assert_eq!(
            widen_to_gap(&version, Some(&known_versions)).to_string(),
            ">1.0, <3.0"
        );

        // At the ends of the listing the interval is unbounded.
        let version: Version = "1.0".parse().expect("valid version");
        assert_eq!(
            widen_to_gap(&version, Some(&known_versions)).to_string(),
            "<2.0"
        );
        let version: Version = "3.0".parse().expect("valid version");
        assert_eq!(
            widen_to_gap(&version, Some(&known_versions)).to_string(),
            ">2.0"
        );
    }

    #[test]
    fn widens_a_version_without_known_versions_to_itself() {
        let version: Version = "2.0".parse().expect("valid version");

        // A URL or workspace package has no registry version map to widen against.
        assert_eq!(
            widen_to_gap(&version, None),
            Range::singleton(version.clone())
        );

        // An empty list would otherwise widen to the full range.
        assert_eq!(widen_to_gap(&version, Some(&[])), Range::singleton(version));
    }
}
