//! Reuse the registry part of a solution across forks with conflicting workspace extras or groups.
//!
//! For example, one fork can depend on a registry package directly and another
//! through a workspace member. Both can make the same registry decisions, but
//! each needs its own edges from the workspace into the registry.
//!
//! At the first registry decision, [`RegistryCache::lookup`] compares the remaining
//! work with that of previously solved forks. On a hit, the current fork keeps its
//! local decisions and attaches the saved [`RegistryFragment`]. On a miss, we can
//! save the result if the registry search stays independent of the local decisions.

use std::cmp::Reverse;

use pubgrub::{Id, Term};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use uv_distribution_types::{IndexUrl, RequirementSource};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::MarkerTree;
use uv_preview::PreviewFeature;
use uv_pypi_types::ConflictSet;
use uv_types::InstalledPackagesProvider;

use crate::ResolutionMode;
use crate::pubgrub::{PubGrubPackage, PubGrubPriority, Range};
use crate::resolver::{
    ForkState, MetadataResponse, Resolution, ResolutionDependencyEdge, ResolutionNodeId,
    ResolutionPackage, ResolverState,
};
use crate::universal_marker::UniversalMarker;

/// Account for both the lookup keys and the saved graphs. A single fork can
/// contain thousands of packages and edges, so counting entries alone would
/// give a poor estimate of the memory retained by the cache.
const MAX_GRAPH_ITEMS: usize = 131_072;

/// Solved registry graphs shared by the forks of one resolution.
pub(super) struct RegistryCache {
    /// Workspace members and Git packages have to be resolved in each fork.
    local_packages: FxHashSet<PackageName>,
    entries: FxHashMap<RegistryKey, RegistryFragment>,
    remaining_items: usize,
}

/// The parts of the fork that determine which registry versions PubGrub will select.
#[derive(PartialEq, Eq, Hash)]
struct RegistryKey {
    /// Conflicting workspace extras can differ as long as the platform markers agree.
    marker: MarkerTree,
    /// PubGrub can pick different versions if it visits the same packages in a different order.
    candidates: Vec<RegistryCandidate>,
    /// The discovery order of new packages depends on how many names are already assigned.
    fixed_names: Vec<PackageName>,
}

#[derive(PartialEq, Eq, Hash)]
struct RegistryCandidate {
    package: PubGrubPackage,
    range: Range<Version>,
    priority: PubGrubPriority,
}

/// Tracks whether this fork can look up or contribute a registry graph.
pub(super) enum RegistryPhase {
    /// Only local decisions have been made. We can still try a lookup.
    Local,
    /// The lookup missed. Save the starting point while PubGrub solves the registry packages.
    Recording(Box<RegistryStart>),
    /// We cannot reuse or save a graph for the rest of this fork.
    Disabled,
}

/// The state to validate when a fork finishes. Only the key is shared across forks.
pub(super) struct RegistryStart {
    key: RegistryKey,
    local_decisions: usize,
    /// The full marker, including workspace conflicts, lets us detect a split within this fork.
    scope: MarkerTree,
}

impl RegistryPhase {
    /// Only a dependency split before the first registry decision can pass
    /// eligibility on to its children.
    pub(super) fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Reject a local search that has already learned about unavailable versions.
    /// The cache key doesn't describe those incompatibilities.
    pub(super) fn on_unavailable(&mut self) {
        if self.is_local() {
            *self = Self::Disabled;
        }
    }

    /// A backtrack is safe only if it stays above the local decisions. When
    /// several packages lose priority together, their order can also depend
    /// on fork-specific incompatibility IDs.
    ///
    /// As long as the backtrack stays in the registry, PubGrub can resolve each
    /// conflict using the same registry assignments in both forks. A jump back
    /// into local decisions could instead depend on which extra introduced a
    /// requirement.
    pub(super) fn on_backtrack(&mut self, pending_demotions: usize, state: &ForkState<'_>) {
        match self {
            Self::Local => *self = Self::Disabled,
            Self::Recording(start) => {
                // A lower bound suffices. If we can't prove a registry decision
                // remains on the stack, discard this attempt at reuse.
                let (decisions, _) = state
                    .pubgrub
                    .partial_solution
                    .extract_solution()
                    .size_hint();
                if pending_demotions > 1 || decisions <= start.local_decisions {
                    *self = Self::Disabled;
                }
            }
            Self::Disabled => {}
        }
    }
}

/// The selections we need to keep before consuming [`ForkState`] to build the resolution.
pub(super) struct PendingFragment {
    key: RegistryKey,
    versions: FxHashMap<PubGrubPackage, Version>,
}

impl RegistryCache {
    /// Enable reuse for universal workspace resolutions whose registry choices
    /// depend only on the inputs captured in [`RegistryKey`].
    #[inline(never)]
    pub(super) fn new<I: InstalledPackagesProvider>(
        resolver: &ResolverState<I>,
        fork_count: usize,
    ) -> Option<Box<Self>> {
        if fork_count < 2 || resolver.conflicts.is_empty() || resolver.workspace_members.is_empty()
        {
            return None;
        }

        // Only the default registry search is modeled. For instance, wheel coverage
        // and flat indexes can introduce another platform split even if we select
        // the same version in both forks.
        if !matches!(resolver.options.resolution_mode, ResolutionMode::Highest)
            || !resolver.options.artifact_environments.is_empty()
            || resolver.tags.is_some()
            || resolver.recorder.is_some()
            || resolver.variants_target.is_some()
            || resolver.dependency_mode.is_direct()
            || !resolver.indexes.is_empty()
            || resolver.locations.flat_indexes().next().is_some()
            || uv_preview::is_enabled(PreviewFeature::WheelVariants)
        {
            return None;
        }

        let members = &resolver.workspace_members;
        let local_packages = resolver.urls.local_sources(members)?;

        // Workspace extras may change between forks. They must not change which
        // registry requirements or prereleases are eligible in a given marker region.
        if !resolver
            .selector
            .prerelease_strategy()
            .independent_of_extras()
            || resolver
                .conflicts
                .iter()
                .flat_map(ConflictSet::iter)
                .any(|item| !members.contains(item.package()))
            || resolver.requirements.iter().any(|requirement| {
                !members.contains(&requirement.name) || requirement.marker != MarkerTree::TRUE
            })
        {
            return None;
        }

        // The saved edges already include constraints and overrides. Allow simple
        // registry bounds that apply independently of the selected extras.
        let modifiers = resolver
            .constraints
            .requirements()
            .chain(resolver.modifiers.global_overrides())
            .chain(resolver.modifiers.scoped_overrides());
        for requirement in modifiers {
            if local_packages.contains(&requirement.name)
                || !requirement.extras.is_empty()
                || !requirement.groups.is_empty()
                || !matches!(
                    requirement.source,
                    RequirementSource::Registry { index: None, .. }
                )
                || requirement.marker.without_extras() != requirement.marker
            {
                return None;
            }
        }

        Some(Box::new(Self {
            local_packages,
            entries: FxHashMap::default(),
            remaining_items: MAX_GRAPH_ITEMS,
        }))
    }

    fn is_registry_package(&self, package: &PubGrubPackage) -> bool {
        package
            .name_no_root()
            .is_some_and(|name| !self.local_packages.contains(name))
    }

    /// Try exactly once, when PubGrub picks the first registry package.
    ///
    /// If we can't describe the remaining search at this point, a later lookup
    /// would miss decisions already made by the registry solver.
    pub(super) fn lookup<I: InstalledPackagesProvider>(
        &self,
        resolver: &ResolverState<I>,
        phase: &mut RegistryPhase,
        state: &ForkState<'_>,
        first: Id<PubGrubPackage>,
    ) -> Option<&RegistryFragment> {
        if !phase.is_local() || !self.is_registry_package(&state.pubgrub.package_store[first]) {
            return None;
        }

        *phase = RegistryPhase::Disabled;
        if !resolver.incomplete_packages.pin().is_empty()
            || !resolver.unavailable_packages.pin().is_empty()
        {
            return None;
        }

        // A dependency can pin an index in this fork even when the manifest
        // didn't pin one. The key doesn't include those index choices.
        if !state.fork_indexes.is_empty()
            || state.env.has_external_filters(&resolver.workspace_members)
        {
            return None;
        }

        let start = self.capture(state, first)?;
        if let Some(fragment) = self.entries.get(&start.key) {
            debug!("Reusing registry subgraph for {}", state.env);
            return Some(fragment);
        }

        *phase = RegistryPhase::Recording(Box::new(start));
        None
    }

    /// Reconstruct the exact order and version ranges of the remaining registry work.
    #[inline(never)]
    fn capture(&self, state: &ForkState<'_>, first: Id<PubGrubPackage>) -> Option<RegistryStart> {
        if !state.conflict_tracker.culprit.is_empty() || !state.conflict_tracker.affected.is_empty()
        {
            return None;
        }

        // PubGrub has already popped the first package from the priority queue.
        let solution = &state.pubgrub.partial_solution;
        let store = &state.pubgrub.package_store;
        let mut queue = vec![(state.priorities.get(&store[first]), first)];
        for (&id, &(priority, _)) in solution.undecided_packages() {
            let package = &store[id];
            if !self.is_registry_package(package)
                || priority != state.priorities.get(package)
                || queue.len() == MAX_GRAPH_ITEMS
            {
                return None;
            }

            queue.push((priority, id));
        }

        // Workspace extras shift the absolute tiebreakers for virtual packages.
        // Keep their relative order and reject ties that would depend on an arena ID.
        queue.sort_unstable_by_key(|&(priority, _)| Reverse(priority));
        let &(_, next) = queue.first()?;
        if next != first || !queue.is_sorted_by(|(left, _), (right, _)| left > right) {
            return None;
        }

        let queued = queue.iter().map(|&(_, id)| id).collect();
        let (fixed_names, local_decisions) = self.local_decisions(state, &queued)?;

        let mut candidates = Vec::with_capacity(queue.len());
        for ((priority, _), id) in queue {
            let Term::Positive(range) = solution.term_intersection_for_package(id)? else {
                return None;
            };

            candidates.push(RegistryCandidate {
                package: store[id].clone(),
                range: range.clone(),
                priority,
            });
        }

        let markers = state
            .env
            .try_universal_markers()
            .unwrap_or(UniversalMarker::TRUE);
        Some(RegistryStart {
            key: RegistryKey {
                marker: markers.pep508(),
                candidates,
                fixed_names,
            },
            scope: markers.combined(),
            local_decisions,
        })
    }

    /// Check that every local dependency has already propagated into the
    /// remaining ranges. Its incompatibility then stays contradicted until
    /// PubGrub backtracks into the local decisions, which disables recording.
    fn local_decisions(
        &self,
        state: &ForkState<'_>,
        queued: &FxHashSet<Id<PubGrubPackage>>,
    ) -> Option<(Vec<PackageName>, usize)> {
        let solution = &state.pubgrub.partial_solution;
        let store = &state.pubgrub.package_store;
        let mut fixed_names = Vec::new();
        let mut decisions = 0;

        for (id, version) in solution.extract_solution() {
            decisions += 1;
            if id != state.pubgrub.root_package {
                let name = store[id].name_no_root()?;
                if !self.local_packages.contains(name) || !state.fork_urls.contains_key(name) {
                    return None;
                }

                fixed_names.push(name.clone());
            }

            for dependency in state
                .pubgrub
                .dependencies(id)
                .filter(|edge| edge.dependent == id)
            {
                if !dependency.dependent_versions.contains(&version) {
                    return None;
                }

                let target = dependency.dependency;
                if self.is_registry_package(&store[target]) && !queued.contains(&target) {
                    return None;
                }

                let Term::Positive(range) = solution.term_intersection_for_package(target)? else {
                    return None;
                };
                if !range.subset_of(dependency.dependency_versions?) {
                    return None;
                }
            }
        }

        // Several virtual packages can correspond to a single distribution.
        fixed_names.sort_unstable();
        fixed_names.dedup();
        Some((fixed_names, decisions))
    }

    /// Keep the selected registry versions before the solver discards its package
    /// IDs. A later index pin or environment split invalidates the initial lookup.
    pub(super) fn snapshot(
        &self,
        phase: RegistryPhase,
        state: &ForkState<'_>,
    ) -> Option<PendingFragment> {
        let RegistryPhase::Recording(start) = phase else {
            return None;
        };

        let markers = state
            .env
            .try_universal_markers()
            .unwrap_or(UniversalMarker::TRUE);
        if !state.fork_indexes.is_empty() || markers.combined() != start.scope {
            return None;
        }

        let versions = state
            .pubgrub
            .partial_solution
            .extract_solution()
            .filter_map(|(id, version)| {
                let package = &state.pubgrub.package_store[id];
                self.is_registry_package(package)
                    .then(|| (package.clone(), version))
            })
            .collect();

        Some(PendingFragment {
            key: start.key,
            versions,
        })
    }

    /// Finish a fork, including one completed by a cache hit. New preferences
    /// can change version selection for every key, even if this fork has no
    /// graph of its own to save.
    #[inline(never)]
    pub(super) fn record<I: InstalledPackagesProvider>(
        &mut self,
        resolver: &ResolverState<I>,
        preferences_changed: bool,
        resolution: &Resolution<'_>,
        pending: Option<PendingFragment>,
    ) {
        if preferences_changed {
            self.clear();
            return;
        }

        let Some(PendingFragment { key, versions }) = pending else {
            return;
        };

        // Charge for the whole resolution before allocating the smaller registry graph.
        let items = key.fixed_names.len()
            + key.candidates.len()
            + versions.len()
            + resolution.nodes.len()
            + resolution.edges.len();
        if items > MAX_GRAPH_ITEMS {
            return;
        }

        if !self.has_only_registry_dependencies(resolver, resolution) {
            return;
        }

        let Some(fragment) =
            RegistryFragment::from_resolution(&self.local_packages, resolution, versions)
        else {
            return;
        };

        if items > self.remaining_items {
            self.clear();
        }

        self.entries.insert(key, fragment);
        self.remaining_items -= items;
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.remaining_items = MAX_GRAPH_ITEMS;
    }

    /// Check every registry release considered during the search. Even a
    /// backtracked release could depend on an extra of a workspace member and
    /// therefore change the search in another fork.
    fn has_only_registry_dependencies<I: InstalledPackagesProvider>(
        &self,
        resolver: &ResolverState<I>,
        resolution: &Resolution<'_>,
    ) -> bool {
        for (name, metadata) in resolution.pins.registered() {
            if self.local_packages.contains(name) {
                continue;
            }

            if !resolver.installed_packages.get_packages(name).is_empty() {
                return false;
            }

            // Don't wait for prefetched metadata just to populate the cache.
            let Some(response) = resolver.index.distributions().get(metadata.id()) else {
                debug!("Skipping registry subgraph with pending metadata for {name}");
                return false;
            };
            let MetadataResponse::Found(archive) = &*response else {
                return false;
            };

            if archive.metadata.requires_dist.iter().any(|requirement| {
                self.local_packages.contains(&requirement.name)
                    || !matches!(
                        requirement.source,
                        RequirementSource::Registry { index: None, .. }
                    )
            }) {
                return false;
            }
        }

        true
    }
}

/// The part of a completed resolution that another fork can reuse. The original
/// fork has already registered the selected artifacts with the graph builder.
pub(super) struct RegistryFragment {
    pub(super) nodes: Vec<(ResolutionPackage, Version)>,
    edges: Vec<ResolutionDependencyEdge>,
    versions: FxHashMap<PubGrubPackage, Version>,
    index: IndexUrl,
}

impl RegistryFragment {
    /// Copy the nodes from a single registry index and renumber them relative
    /// to the fragment. Each fork builds its own edges from local packages.
    fn from_resolution(
        local_packages: &FxHashSet<PackageName>,
        resolution: &Resolution<'_>,
        versions: FxHashMap<PubGrubPackage, Version>,
    ) -> Option<Self> {
        let mut node_ids = Vec::with_capacity(resolution.nodes.len());
        let mut nodes = Vec::new();
        let mut index = None;

        for (package, version) in &resolution.nodes {
            if local_packages.contains(&package.name) {
                node_ids.push(None);
                continue;
            }

            let origin = package.index.as_ref()?;
            if package.url.is_some() || index.is_some_and(|index| index != origin) {
                return None;
            }
            index = Some(origin);

            node_ids.push(Some(ResolutionNodeId(nodes.len())));
            nodes.push((package.clone(), version.clone()));
        }

        let mut edges = Vec::new();
        for edge in &resolution.edges {
            let Some(from) = edge.from.and_then(|id| node_ids[id.0]) else {
                // The current fork supplies edges from the root and local packages.
                continue;
            };

            // An edge back to a local package would tie the graph to this fork.
            let to = node_ids[edge.to.0]?;
            edges.push(ResolutionDependencyEdge {
                from: Some(from),
                to,
                marker: edge.marker,
            });
        }

        Some(Self {
            nodes,
            edges,
            versions,
            index: index?.clone(),
        })
    }

    /// Resolve a dependency from the current fork to a package in this fragment.
    pub(super) fn selected(&self, package: &PubGrubPackage) -> Option<(&Version, &IndexUrl)> {
        Some((self.versions.get(package)?, &self.index))
    }

    /// Shift the fragment's node IDs past the current fork's local nodes.
    pub(super) fn append_edges(&self, offset: usize, edges: &mut Vec<ResolutionDependencyEdge>) {
        edges.extend(self.edges.iter().map(|edge| ResolutionDependencyEdge {
            from: edge.from.map(|id| ResolutionNodeId(offset + id.0)),
            to: ResolutionNodeId(offset + edge.to.0),
            marker: edge.marker,
        }));
    }
}
