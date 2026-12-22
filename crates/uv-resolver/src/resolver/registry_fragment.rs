//! Finish a conflict fork with an already solved registry subgraph.
//!
//! At the first registry decision, the workspace and Git decisions are fixed.
//! Compare the propagated ranges, priorities and platform region.
//! The registry packages cannot refer back to any of those sources. Every clause
//! from the local prefix is already contradicted. It stays contradicted
//! through a continuation that never rolls back into that prefix.
//!
//! Reuse only a successful continuation. Require that it made no more
//! environment splits and that its preferences were already present.
//! Inserting any new preference invalidates all cached continuations.
//! Take the current local decisions and their edges. The earlier solve has already
//! registered the pinned artifact for every registry node being restored.
use super::{
    ForkState, FxHashMap, FxHashSet, Id, IndexUrl, InstalledPackagesProvider, MarkerTree,
    MetadataResponse, PackageName, PreviewFeature, PubGrubPackage, Range, Resolution,
    ResolutionDependencyEdge, ResolutionMode, ResolutionNodeId, ResolutionPackage, ResolverState,
    Term, UniversalMarker, Version, debug,
};
use crate::pubgrub::PubGrubPriority;
use uv_distribution_types::RequirementSource;

const MAX_GRAPH_ITEMS: usize = 131_072;

#[derive(PartialEq, Eq, Hash)]
struct RegistryInputs {
    marker: MarkerTree,
    ordered: Vec<RegistryCandidate>,
    fixed_names: Vec<PackageName>,
}

#[derive(PartialEq, Eq, Hash)]
struct RegistryCandidate {
    priority: PubGrubPriority,
    package: PubGrubPackage,
    range: Range<Version>,
}

pub(super) struct RegistryCut {
    depth: usize,
    scope: MarkerTree,
    inputs: RegistryInputs,
}

impl RegistryCut {
    /// All terms satisfied at the cut stay satisfied after a backtrack
    /// strictly above it. Every conflict-resolution step then has its
    /// latest satisfier in the common registry suffix. Resolving with
    /// its cause can't move that satisfier later. So if the final jump
    /// lands in the suffix, no step could have used an earlier local
    /// assignment as its latest or decisive secondary satisfier.
    fn preserved(&self, state: &ForkState<'_>) -> bool {
        state
            .pubgrub
            .partial_solution
            .extract_solution()
            .size_hint()
            .0
            > self.depth
    }
}

pub(super) struct Cache {
    local: FxHashSet<PackageName>,
    budget: usize,
    entries: FxHashMap<RegistryInputs, Fragment>,
}

impl Cache {
    fn registry(&self, pkg: &PubGrubPackage) -> bool {
        pkg.name_no_root().is_some_and(|n| !self.local.contains(n))
    }

    #[inline(never)]
    fn capture(&self, state: &ForkState<'_>, first: Id<PubGrubPackage>) -> Option<RegistryCut> {
        let solution = &state.pubgrub.partial_solution;
        let store = &state.pubgrub.package_store;
        if !state.conflict_tracker.culprit.is_empty() || !state.conflict_tracker.affected.is_empty()
        {
            return None;
        }

        let mut candidates = vec![(state.priorities.get(&store[first]), first)];
        for (&id, &(priority, _)) in solution.undecided_packages() {
            let pkg = &store[id];
            if !self.registry(pkg)
                || priority != state.priorities.get(pkg)
                || candidates.len() == MAX_GRAPH_ITEMS
            {
                return None;
            }
            candidates.push((priority, id));
        }
        // Adding a project extra shifts absolute proxy IDs. Preserve their
        // relative order. Decline the proof if queue order depends on an arena ID.
        candidates.sort_unstable_by_key(|&(priority, _)| std::cmp::Reverse(priority));
        if candidates.first()?.1 != first || candidates.windows(2).any(|xs| xs[0].0 == xs[1].0) {
            return None;
        }
        // No decision about a registry package has happened yet. Check
        // that all outgoing clauses of the fixed prefix are entailed.
        let queued: FxHashSet<_> = candidates.iter().map(|&(_, id)| id).collect();
        let mut depth = 0;
        let mut fixed_names = Vec::new();
        for (id, v) in solution.extract_solution() {
            if id != state.pubgrub.root_package {
                let name = store[id].name_no_root()?;
                if !self.local.contains(name) || !state.fork_urls.contains_key(name) {
                    return None;
                }
                fixed_names.push(name.clone());
            }
            depth += 1;
            for dep in state.pubgrub.dependencies(id).filter(|d| d.dependent == id) {
                if !dep.dependent_versions.contains(&v) {
                    return None;
                }
                if self.registry(&store[dep.dependency]) && !queued.contains(&dep.dependency) {
                    return None;
                }
                let Term::Positive(range) =
                    solution.term_intersection_for_package(dep.dependency)?
                else {
                    return None;
                };
                if !range.subset_of(dep.dependency_versions?) {
                    return None;
                }
            }
        }
        // Priority includes a name's position in discovery order. For
        // future assigned names, keep the same number of local names.
        fixed_names.sort_unstable();
        fixed_names.dedup();
        let ordered = candidates
            .into_iter()
            .map(|((priority, _), id)| {
                let Term::Positive(range) = solution.term_intersection_for_package(id)? else {
                    return None;
                };
                Some(RegistryCandidate {
                    priority,
                    package: store[id].clone(),
                    range: range.clone(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let scope = state
            .env
            .try_universal_markers()
            .unwrap_or(UniversalMarker::TRUE);
        Some(RegistryCut {
            depth,
            scope: scope.combined(),
            inputs: RegistryInputs {
                marker: scope.pep508(),
                ordered,
                fixed_names,
            },
        })
    }
}

type Versions = FxHashMap<PubGrubPackage, Version>;
type Node = (ResolutionPackage, Version);

/// The original solution has already contributed these exact artifacts
/// to the output builder. Only the edge markers need another region.
pub(super) struct Fragment {
    pub(super) nodes: Vec<Node>,
    edges: Vec<ResolutionDependencyEdge>,
    choices: Versions,
    index: IndexUrl,
}

impl Fragment {
    pub(super) fn append_edges(&self, offset: usize, into: &mut Vec<ResolutionDependencyEdge>) {
        into.extend(self.edges.iter().map(|edge| ResolutionDependencyEdge {
            from: edge.from.map(|id| ResolutionNodeId(offset + id.0)),
            to: ResolutionNodeId(offset + edge.to.0),
            marker: edge.marker,
        }));
    }

    pub(super) fn selected(&self, package: &PubGrubPackage) -> Option<(&Version, &IndexUrl)> {
        Some((self.choices.get(package)?, &self.index))
    }

    fn take<I: InstalledPackagesProvider>(
        local: &FxHashSet<PackageName>,
        r: &ResolverState<I>,
        sol: &Resolution<'_>,
        choices: Versions,
    ) -> Option<Self> {
        for (name, m) in sol
            .pins
            .registered()
            .filter(|(name, _)| !local.contains(*name))
        {
            if !r.installed_packages.get_packages(name).is_empty() {
                return None;
            }
            // A release rejected during backtracking could refer to a
            // different project extra even if the final graph doesn't.
            // Decline immediately if a prefetched release is still pending.
            let Some(response) = r.index.distributions().get(m.id()) else {
                debug!("Skipping registry subgraph with pending metadata for {name}");
                return None;
            };
            let MetadataResponse::Found(archive) = &*response else {
                return None;
            };
            if archive.metadata.requires_dist.iter().any(|req| {
                local.contains(&req.name)
                    || !matches!(req.source, RequirementSource::Registry { index: None, .. })
            }) {
                return None;
            }
        }

        let mut slots = Vec::with_capacity(sol.nodes.len());
        let mut nodes = Vec::new();
        let mut index = None;
        for row in &sol.nodes {
            let (node, _) = row;
            if local.contains(&node.name) {
                slots.push(None);
                continue;
            }
            let origin = node.index.as_ref()?;
            if node.url.is_some() || *index.get_or_insert(origin) != origin {
                return None;
            }
            slots.push(Some(ResolutionNodeId(nodes.len())));
            nodes.push(row.clone());
        }
        let mut edges = Vec::new();
        for edge in &sol.edges {
            if let Some(from) = edge.from.and_then(|id| slots[id.0]) {
                edges.push(ResolutionDependencyEdge {
                    from: Some(from),
                    to: slots[edge.to.0]?,
                    marker: edge.marker,
                });
            }
        }
        Some(Self {
            nodes,
            edges,
            choices,
            index: index?.clone(),
        })
    }
}

pub(super) enum Phase {
    Local,
    Registry(Box<RegistryCut>),
    Disabled,
}
impl Phase {
    pub(super) fn local_failure(&mut self) {
        if matches!(self, Self::Local) {
            *self = Self::Disabled;
        }
    }

    pub(super) fn backtracked(&mut self, pending: usize, state: &ForkState<'_>) {
        // Several culprits can cross the threshold in clause iteration
        // order, which can depend on arena IDs.
        match self {
            Self::Local => *self = Self::Disabled,
            Self::Registry(cut) if pending > 1 || !cut.preserved(state) => *self = Self::Disabled,
            Self::Registry(_) | Self::Disabled => {}
        }
    }
}
pub(super) struct Saved(RegistryInputs, Versions);

impl Cache {
    #[inline(never)]
    pub(super) fn new<I: InstalledPackagesProvider>(
        r: &ResolverState<I>,
        count: usize,
    ) -> Option<Box<Self>> {
        if count < 2
            || r.conflicts.is_empty()
            || r.workspace_members.is_empty()
            || !matches!(r.options.resolution_mode, ResolutionMode::Highest)
            // Wheel coverage depends on the paths discovered at the time of
            // selection. Dropping an extra can expose a different path first
            // and require another platform split even for a preferred version.
            || !r.options.artifact_environments.is_empty()
            || r.tags.is_some()
            || r.recorder.is_some()
            || r.variants_target.is_some()
            || r.dependency_mode.is_direct()
            || !r.indexes.is_empty()
            // The local-version flag used by the certificate covers releases
            // from the simple index. Merged find-links releases can also
            // require a platform split.
            || r.locations.flat_indexes().next().is_some()
            || uv_preview::is_enabled(PreviewFeature::WheelVariants)
        {
            return None;
        }
        let local = r.urls.local_sources(&r.workspace_members)?;
        // The solved edges already include constraints and overrides. Allow
        // registry bounds on other names that apply in the same marker region
        // regardless of which conflicting extras are enabled.
        let modifiers = r
            .constraints
            .requirements()
            .chain(r.modifiers.global_overrides())
            .chain(r.modifiers.scoped_overrides());
        for req in modifiers {
            if local.contains(&req.name)
                || !req.extras.is_empty()
                || !req.groups.is_empty()
                || !matches!(
                    req.source,
                    uv_distribution_types::RequirementSource::Registry { index: None, .. }
                )
                || req.marker.without_extras() != req.marker
            {
                return None;
            }
        }
        if r.requirements
            .iter()
            .any(|req| !r.workspace_members.contains(&req.name) || req.marker != MarkerTree::TRUE)
        {
            return None;
        }

        if !r.selector.prerelease_strategy().independent_of_extras()
            || r.conflicts
                .iter()
                .flat_map(uv_pypi_types::ConflictSet::iter)
                .any(|item| !r.workspace_members.contains(item.package()))
        {
            return None;
        }
        Some(Box::new(Self {
            local,
            budget: MAX_GRAPH_ITEMS,
            entries: FxHashMap::default(),
        }))
    }

    pub(super) fn lookup<I: InstalledPackagesProvider>(
        &self,
        r: &ResolverState<I>,
        phase: &mut Phase,
        state: &ForkState<'_>,
        id: Id<PubGrubPackage>,
    ) -> Option<&Fragment> {
        if !matches!(phase, Phase::Local) || !self.registry(&state.pubgrub.package_store[id]) {
            return None;
        }
        *phase = Phase::Disabled;
        if !r.incomplete_packages.pin().is_empty() || !r.unavailable_packages.pin().is_empty() {
            return None;
        }
        // A dependency can pin an index in this fork even if the manifest
        // didn't pin one. The cache key doesn't include these index choices.
        if !state.fork_indexes.is_empty() || state.env.has_external_filters(&r.workspace_members) {
            return None;
        }
        let cut = self.capture(state, id)?;
        if let Some(result) = self.entries.get(&cut.inputs) {
            debug!("Reusing registry subgraph for {}", state.env);
            return Some(result);
        }
        *phase = Phase::Registry(Box::new(cut));
        None
    }

    pub(super) fn snapshot(&self, phase: Phase, state: &ForkState<'_>) -> Option<Saved> {
        let Phase::Registry(cut) = phase else {
            return None;
        };
        if !state.fork_indexes.is_empty() {
            return None;
        }
        if state
            .env
            .try_universal_markers()
            .unwrap_or(UniversalMarker::TRUE)
            .combined()
            != cut.scope
        {
            return None;
        }
        let choices = state
            .pubgrub
            .partial_solution
            .extract_solution()
            .filter_map(|(id, v)| {
                let pkg = &state.pubgrub.package_store[id];
                self.registry(pkg).then(|| (pkg.clone(), v))
            })
            .collect();
        Some(Saved(cut.inputs, choices))
    }

    #[inline(never)]
    pub(super) fn record<I: InstalledPackagesProvider>(
        &mut self,
        r: &ResolverState<I>,
        changed: bool,
        sol: &Resolution<'_>,
        saved: Option<Saved>,
    ) {
        if changed {
            self.entries.clear();
            self.budget = MAX_GRAPH_ITEMS;
            return;
        }
        let Some(Saved(inputs, choices)) = saved else {
            return;
        };
        let cost = inputs.fixed_names.len()
            + inputs.ordered.len()
            + choices.len()
            + sol.nodes.len()
            + sol.edges.len();
        if cost > MAX_GRAPH_ITEMS {
            return;
        }
        let Some(part) = Fragment::take(&self.local, r, sol, choices) else {
            return;
        };
        if cost > self.budget {
            self.entries.clear();
            self.budget = MAX_GRAPH_ITEMS;
        }
        self.entries.insert(inputs, part);
        self.budget -= cost;
    }
}
