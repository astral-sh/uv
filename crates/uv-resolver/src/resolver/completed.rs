//! Share registry decisions across workspace conflict groups.
//!
//! Two different group selections can finish deciding their workspace
//! members with the same constraints on `numpy` and its dependencies.
//! We can finish the second fork with the first fork's registry solution
//! if we can predict the same decisions all the way to completion.
//!
//! Compare the propagated state before the first registry decision or on
//! returning to the registry after a split or direct backjump. At every cut, require
//! all local packages decided and their dependency clauses inactive or
//! entailed. Those clauses stay inactive or entailed on a trail that grows.
//! Allow no learned or non-dependency clauses other than root. Capture
//! the ordered dependency records. They also determine subsequent merges.
//! Two records merge iff they have the same non-self parent and child
//! and the same dependency term. There is at most one such record.
//! After a split or a jump also compare the external decisions, dependency and
//! version caches, and the actual file and metadata selections.
//!
//! Reproduce the rest of the solve by induction. Require identical live
//! registry terms, ordered dependency records and priority comparisons
//! (including the queue's cached keys). Given the same next package and
//! term, selection consults the same preferences, Python requirement,
//! marker domain, registry listings and metadata. A donor finishes without
//! changing that domain, encountering any conflict, splitting the fork or
//! referring back to a workspace member. Its next decision and propagation
//! therefore extend both trails in the same way.
//!
//! Finish building the graph in the new fork. Keep its local edges and
//! allocate new packages in the order they would have been registered.
//! Each restored registry node is already in the output graph: the earlier
//! fork contributed the same version, source and kind. The output builder
//! reads a file pin only on the first insertion of a node. Keep the
//! recipient's own pins for local nodes. To recover the registry source
//! without cloning the file listings, only learn single-index solutions.
//! Node order matters because it determines preference order in later forks.
use std::collections::{BTreeSet, VecDeque};
use std::mem::Discriminant;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use either::Either;
use pubgrub::{Id, State, Term};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use uv_distribution_types::{
    BuiltDist, Dist, IndexUrl, RequirementSource, ResolvedDist, SourceDist,
};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::MarkerTree;
use uv_types::InstalledPackagesProvider;

use super::{ForkState, MetadataResponse, ResolverState};
use crate::dependency_provider::UvDependencyProvider;
use crate::pins::EarlierPins;
use crate::preferences::{Entry, Preferences, observed::Observations};
use crate::pubgrub::{PubGrubPackage, PubGrubPriority};
use crate::python_requirement::PythonRequirement;

type Key = Id<PubGrubPackage>;
type Versions = crate::pubgrub::Range<Version>;

/// Wait until we have seen at least this many workspace regions.
const MIN_FORKS: u8 = 8;
/// Bound memory and the number of comparisons when every region is different.
const MAX_SOLUTIONS: usize = 32;

/// Reuse only a suffix of consecutive registry decisions. Keep the actual
/// package registration order, including undecided proxy targets. New
/// variables must receive the same IDs when finishing a different fork.
#[derive(Default, Debug, Clone)]
pub(super) struct RegistryPhase(Option<Rc<MonotoneTrail>>);

type PackageOrder = indexmap::IndexSet<Key, rustc_hash::FxBuildHasher>;

#[derive(Debug, Clone)]
struct MonotoneTrail {
    in_registry: bool,
    generation: u8,
    order: PackageOrder,
}

impl RegistryPhase {
    pub(super) fn start(&mut self, root: Key) {
        self.0 = Some(Rc::new(MonotoneTrail {
            in_registry: false,
            generation: 0,
            order: std::iter::once(root).collect(),
        }));
    }

    pub(super) fn disable(&mut self) {
        self.0 = None;
    }

    pub(super) fn visit(&mut self, package: &PubGrubPackage, workspace: &BTreeSet<PackageName>) {
        let Some(trail) = &mut self.0 else { return };
        let external = package
            .name_no_root()
            .is_some_and(|name| !workspace.contains(name));
        if external != trail.in_registry {
            if external {
                Rc::make_mut(trail).in_registry = true;
            } else {
                self.disable();
            }
        }
    }

    pub(super) fn proxy(&mut self, proxy: Key, base: Key) {
        if let Some(trail) = &mut self.0 {
            Rc::make_mut(trail).order.extend([proxy, base]);
        }
    }

    pub(super) fn intern(
        &mut self,
        solver: &mut State<UvDependencyProvider>,
        deps: &[crate::pubgrub::PubGrubDependency],
    ) {
        if let Some(trail) = &mut self.0 {
            // Adding the dependency records interns these same packages
            // unconditionally and in this order, before checking any of them.
            Rc::make_mut(trail).order.extend(
                deps.iter()
                    .map(|dep| solver.package_store.alloc(dep.package.clone())),
            );
        }
    }

    /// A split can leave some registry decisions in the partial solution.
    /// Compare the surviving assignments and files when trying to learn
    /// or reuse a solution under the new marker domain.
    pub(super) fn after_split(&mut self) {
        if let Some(trail) = &mut self.0
            && (trail.in_registry || trail.generation != 0)
        {
            // Start counting cuts in this fork. A nonzero generation
            // requires comparing the inherited registry state.
            let trail = Rc::make_mut(trail);
            trail.in_registry = false;
            trail.generation = 1;
        }
    }

    /// A split or a direct conflict ends the current continuation. Try a fresh cut
    /// when we return to the registry. Bound the number of tries per fork.
    pub(super) fn interrupt(&mut self) {
        if let Some(trail) = self.0.as_mut() {
            let trail = Rc::make_mut(trail);
            if trail.generation < 3 {
                trail.generation += 1;
                trail.in_registry = false;
            } else {
                self.disable();
            }
        }
    }

    fn generation(&self) -> Option<u8> {
        self.0.as_ref().map(|trail| trail.generation)
    }

    fn started(&self) -> Option<bool> {
        self.0.as_ref().map(|trail| trail.in_registry)
    }
}
fn variables<'a>(fork: &'a ForkState<'_>) -> Option<impl Iterator<Item = Key> + 'a> {
    Some(fork.phase.0.as_ref()?.order.iter().copied())
}

#[derive(PartialEq, Eq)]
struct Prefix {
    // Ignore watch levels and conflict counters. A continuation never
    // backtracks, learns an incompatibility, or reprioritizes a package.
    decisions: Vec<(PubGrubPackage, Version)>,
    added: FxHashMap<PubGrubPackage, FxHashSet<Version>>,
    selected: FxHashMap<PubGrubPackage, (Versions, Version)>,
    pins: EarlierPins,
}

#[derive(PartialEq, Eq)]
struct RegistryState {
    markers: MarkerTree,
    initial: Arc<[MarkerTree]>,
    python: PythonRequirement,
    next: PubGrubPackage,
    prior: Option<Box<Prefix>>,
    constraints: Vec<PackageConstraints>,
    priorities: Vec<(PubGrubPackage, Discriminant<PubGrubPriority>)>,
    queue: Vec<(PubGrubPackage, Discriminant<PubGrubPriority>)>,
}
#[derive(PartialEq, Eq)]
struct PackageConstraints {
    package: PubGrubPackage,
    term: Option<Term<Versions>>,
    clauses: Vec<(PubGrubPackage, PubGrubPackage, Versions, Option<Versions>)>,
}

impl RegistryState {
    fn read<IP: InstalledPackagesProvider>(
        resolver: &ResolverState<IP>,
        fork: &ForkState<'_>,
        next: Key,
    ) -> Option<Self> {
        let (markers, initial) = fork.env.domain()?;
        let solver = &fork.pubgrub;
        let store = &solver.package_store;
        let trail = &solver.partial_solution;
        let external = |k: Key| resolver.external(store[k].name_no_root());
        let decided = trail.extract_solution().collect::<FxHashMap<_, _>>();
        if !decided.contains_key(&solver.root_package) {
            return None;
        }
        let prior = if fork.phase.generation()? > 0 {
            Some(Box::new(Prefix {
                decisions: trail
                    .extract_solution()
                    .filter(|&(p, _)| external(p))
                    .map(|(p, v)| (store[p].clone(), v))
                    .collect(),
                added: fork
                    .added_dependencies
                    .iter()
                    .filter(|(p, _)| external(**p))
                    .map(|(&p, vs)| (store[p].clone(), vs.clone()))
                    .collect(),
                selected: fork
                    .selected_versions
                    .iter()
                    .filter(|(p, _)| external(**p))
                    .map(|(&p, v)| (store[p].clone(), v.clone()))
                    .collect(),
                pins: fork.pins.earlier(|name| resolver.external(Some(name)))?,
            }))
        } else {
            if decided
                .keys()
                .chain(fork.added_dependencies.keys())
                .chain(fork.selected_versions.keys())
                .any(|&k| external(k))
                || fork.pins.names().any(|name| resolver.external(Some(name)))
            {
                return None;
            }
            None
        };
        let ids = variables(fork)?;
        let mut constraints = Vec::new();
        for id in ids {
            if external(id) {
                let mut clauses = Vec::new();
                for dep in solver.dependencies(id) {
                    if external(dep.dependent) {
                        if !external(dep.dependency) {
                            return None;
                        }
                        clauses.push((
                            store[dep.dependent].clone(),
                            store[dep.dependency].clone(),
                            dep.dependent_versions.clone(),
                            dep.dependency_versions.cloned(),
                        ));
                    }
                }
                constraints.push(PackageConstraints {
                    package: store[id].clone(),
                    term: trail.term_intersection_for_package(id).cloned(),
                    clauses,
                });
            } else {
                // On a trail that only grows, these clauses stay contradicted.
                let version = decided.get(&id)?;
                for dep in solver.dependencies(id).filter(|d| d.dependent == id) {
                    if !dep.dependent_versions.contains(version) {
                        continue;
                    }
                    let Some(Term::Positive(derived)) =
                        trail.term_intersection_for_package(dep.dependency)
                    else {
                        return None;
                    };
                    if !derived.subset_of(dep.dependency_versions?) {
                        return None;
                    }
                }
            }
        }

        let mut pending = trail.undecided_packages().collect::<Vec<_>>();
        if pending.iter().any(|(id, _)| !external(**id)) {
            return None;
        }
        pending.sort_unstable_by(|(_, a), (_, b)| b.cmp(a));
        Some(Self {
            markers,
            initial: initial.clone(),
            python: fork.python_requirement.clone(),
            next: store[next].clone(),
            prior,
            constraints,
            priorities: fork
                .priorities
                .relative_order(|name| resolver.external(Some(name))),
            queue: pending
                .into_iter()
                // The queue may still have a package's older priority class.
                // Its name's rank and its own tiebreaker cannot change on
                // a trail without conflicts (see `relative_order`).
                .map(|(&id, (key, _))| (store[id].clone(), std::mem::discriminant(&key.0)))
                .collect(),
        })
    }
}

impl<IP: InstalledPackagesProvider> ResolverState<IP> {
    fn external(&self, name: Option<&PackageName>) -> bool {
        name.is_some_and(|name| !self.workspace_members.contains(name))
    }

    fn can_reuse_registry_decisions(&self) -> bool {
        self.recorder.is_none()
            && !self.conflicts.is_empty()
            && self
                .conflicts
                .iter()
                .flat_map(uv_pypi_types::ConflictSet::iter)
                .all(|x| !self.external(Some(x.package())))
            && self.env.marker_environment().is_none()
            && self.constraints.requirements().next().is_none()
            && self.modifiers.scoped_overrides().next().is_none()
            && self.modifiers.global_overrides().all(|row| {
                // Applying a global registry version override to a registry
                // requirement can't select a group or introduce a source.
                self.external(Some(&row.name))
                    && row.extras.is_empty()
                    && row.groups.is_empty()
                    && row.marker.is_true()
                    && matches!(
                        &row.source,
                        RequirementSource::Registry {
                            index: None,
                            conflict: None,
                            ..
                        }
                    )
            })
            && self.dependency_mode.is_transitive()
            && self.selector.resolution_strategy().fork_independent()
            && self.selector.prerelease_strategy().fork_independent()
            && self.options.artifact_environments.is_empty()
            && self.options.torch_backend.is_none()
            && self.variants_target.is_none()
    }
}

struct RegistrySolution {
    input: Box<RegistryState>,
    packages: Vec<PubGrubPackage>,
    choices: Vec<(usize, Version)>,
    index: IndexUrl,
    targets: Vec<usize>,
    adjacency: Vec<Range<usize>>,
    reads: Vec<(PackageName, usize)>,
}

fn registry<IP: InstalledPackagesProvider>(
    resolver: &ResolverState<IP>,
    fork: &ForkState<'_>,
    name: &PackageName,
) -> bool {
    // A failed lookup on another index can mask a successful one. Check
    // at learn and restore time for every name whose decisions we'll skip.
    // These names can only use the implicit registry, and we already waited
    // for their responses when choosing the versions we're reusing.
    !resolver.incomplete_packages.pin().contains_key(name)
        && !resolver.unavailable_packages.pin().contains_key(name)
        && fork.fork_indexes.get(name).is_none()
        && fork.fork_urls.get(name).is_none()
        && !resolver.indexes.contains_key(name)
        && !resolver.urls.any_url(name)
}
fn active_dependencies<'a>(
    solver: &'a State<UvDependencyProvider>,
    solution: &'a FxHashMap<Key, Version>,
    package: Key,
    version: &'a Version,
) -> impl Iterator<Item = (Key, &'a Version)> {
    solver.dependencies(package).filter_map(move |dep| {
        if dep.dependent != package || !dep.dependent_versions.contains(version) {
            return None;
        }
        let required_version = solution.get(&dep.dependency)?;
        dep.dependency_versions?
            .contains(required_version)
            .then_some((dep.dependency, required_version))
    })
}

impl RegistrySolution {
    fn learn<IP: InstalledPackagesProvider>(
        resolver: &ResolverState<IP>,
        fork: &ForkState<'_>,
        input: Box<RegistryState>,
        observed: &mut Observations,
        prefs: &Preferences,
    ) -> Option<Self> {
        let solver = &fork.pubgrub;
        let table = &solver.package_store;
        if fork.phase.started() != Some(true)
            || fork.env.domain()?.0 != input.markers
            || fork.python_requirement != input.python
        {
            return None;
        }
        let solution = solver
            .partial_solution
            .extract_solution()
            .collect::<FxHashMap<_, _>>();
        let ids = variables(fork)?
            .filter(|&package| resolver.external(table[package].name_no_root()))
            .collect::<Vec<_>>();
        let packages: Vec<_> = ids.iter().map(|&package| table[package].clone()).collect();
        let positions = ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect::<FxHashMap<_, _>>();
        let mut targets = Vec::new();
        let mut adjacency = Vec::new();
        let mut index = None;
        let mut verified = FxHashSet::default();
        let mut reads = Vec::new();
        let mut names = FxHashSet::default();
        for &id in &ids {
            let name = table[id].name_no_root()?;
            if names.insert(name) {
                if !registry(resolver, fork, name) {
                    return None;
                }
                reads.push((name.clone(), observed.read(prefs, name)?));
            }
            let from = targets.len();
            if let Some(version) = solution.get(&id) {
                if verified.insert((name, version)) {
                    let selected = fork.pins.get(name, version)?;
                    let origin = selected.index()?;
                    if *index.get_or_insert(origin) != origin {
                        return None;
                    }
                    let ResolvedDist::Installable { dist, .. } = selected else {
                        return None;
                    };
                    if !matches!(
                        **dist,
                        Dist::Built(BuiltDist::Registry(_)) | Dist::Source(SourceDist::Registry(_))
                    ) || fork.pins.variants_json(name, version).is_some()
                    {
                        return None;
                    }
                    let response = fork.pins.metadata(name, version)?.0.wait();
                    let MetadataResponse::Found(archive) = &*response else {
                        return None;
                    };
                    let metadata = &archive.metadata;
                    if metadata
                        .requires_dist
                        .iter()
                        .chain(
                            metadata
                                .dependency_groups
                                .values()
                                .flat_map(|solver| solver.iter()),
                        )
                        .any(|row| {
                            resolver.workspace_members.contains(&row.name)
                                || !matches!(row.source, RequirementSource::Registry { .. })
                        })
                    {
                        return None;
                    }
                }
                for (dep, _) in active_dependencies(solver, &solution, id, version) {
                    targets.push(*positions.get(&dep)?);
                }
            }
            adjacency.push(from..targets.len());
        }
        let mut choices: Vec<_> = solver
            .partial_solution
            .extract_solution()
            .filter_map(|(package, version)| Some((*positions.get(&package)?, version)))
            .collect();
        if let Some(cut) = input.prior.as_ref() {
            // Keep the recipient's exact prefix, which may interleave
            // registry choices with choices of its own workspace packages.
            let prefix_length = cut.decisions.len();
            if !choices
                .get(..prefix_length)?
                .iter()
                .zip(&cut.decisions)
                .all(|((i, v), (p, old))| &packages[*i] == p && v == old)
            {
                return None;
            }
            choices.drain(..prefix_length);
        }
        Some(Self {
            input,
            packages,
            choices,
            index: index?.clone(),
            targets,
            adjacency,
            reads,
        })
    }
}

pub(super) struct ReusedDecisions {
    entry: Rc<RegistrySolution>,
    ids: Vec<Key>,
    positions: FxHashMap<Key, usize>,
}

impl ReusedDecisions {
    /// Every restored version has this registry source in the graph.
    pub(super) fn index(&self, key: Key) -> Option<&IndexUrl> {
        self.positions
            .contains_key(&key)
            .then_some(&self.entry.index)
    }

    pub(super) fn choices(this: Option<&Self>) -> impl Iterator<Item = (Key, Version)> + '_ {
        let (ids, choices) = this
            .map(|reused| (reused.ids.as_slice(), reused.entry.choices.as_slice()))
            .unwrap_or_default();
        choices
            .iter()
            .map(move |(package, version)| (ids[*package], version.clone()))
    }

    pub(super) fn dependencies<'a>(
        this: Option<&'a Self>,
        solver: &'a State<UvDependencyProvider>,
        solution: &'a FxHashMap<Key, Version>,
        package: Key,
        version: &'a Version,
    ) -> impl Iterator<Item = (Key, &'a Version)> {
        match this.and_then(|reused| Some((reused, *reused.positions.get(&package)?))) {
            None => Either::Left(active_dependencies(solver, solution, package, version)),
            Some((reused, index)) => Either::Right(
                reused.entry.targets[reused.entry.adjacency[index].clone()]
                    .iter()
                    .map(move |&pos| {
                        let id = reused.ids[pos];
                        (id, &solution[&id])
                    }),
            ),
        }
    }
}

#[derive(Default)]
pub(super) struct RegistrySolutions {
    entries: VecDeque<Rc<RegistrySolution>>,
    observed: Observations,
    warmup: u8,
    pending: Option<(Box<RegistryState>, u8)>,
}
impl RegistrySolutions {
    #[inline(never)]
    pub(super) fn new<IP: InstalledPackagesProvider>(
        resolver: &ResolverState<IP>,
    ) -> Option<Box<Self>> {
        resolver.can_reuse_registry_decisions().then(Box::default)
    }
    pub(super) fn preference_inserted(&mut self, name: &PackageName, entry: &Entry) {
        self.observed.inserted(name, entry);
    }

    pub(super) fn begin(&mut self) {
        self.pending = None;
        self.warmup = self.warmup.saturating_add(1);
    }
    #[inline(never)]
    pub(super) fn restore<IP: InstalledPackagesProvider>(
        &mut self,
        resolver: &ResolverState<IP>,
        fork: &mut ForkState<'_>,
        prefs: &Preferences,
        next: Key,
    ) -> Option<Box<ReusedDecisions>> {
        if fork.phase.started() != Some(false)
            || !resolver.external(fork.pubgrub.package_store[next].name_no_root())
        {
            return None;
        }
        if self.warmup < MIN_FORKS {
            return None;
        }
        let input = RegistryState::read(resolver, fork, next)?;
        let generation = fork.phase.generation()?;
        let entries = &mut self.entries;
        self.pending = None;
        let Some(hit) = entries.iter().rposition(|entry| {
            input == *entry.input
                && entry.reads.iter().all(|(package, observed)| {
                    self.observed.read(prefs, package) == Some(*observed)
                        && registry(resolver, fork, package)
                })
        }) else {
            self.pending = Some((Box::new(input), generation));
            return None;
        };
        let entry = entries.remove(hit).expect("located continuation");
        let ids = entry
            .packages
            .iter()
            .map(|package| fork.pubgrub.package_store.alloc(package.clone()))
            .collect::<Vec<_>>();
        let positions = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        if generation > 0 {
            debug!("Reusing a solution after a backtrack or fork");
        }
        debug!("Reusing {} registry decisions", entry.choices.len());
        entries.push_back(entry.clone());
        Some(Box::new(ReusedDecisions {
            entry,
            ids,
            positions,
        }))
    }
    #[inline(never)]
    pub(super) fn remember<IP: InstalledPackagesProvider>(
        &mut self,
        resolver: &ResolverState<IP>,
        fork: &ForkState<'_>,
        prefs: &Preferences,
    ) {
        if let Some((input, generation)) = self.pending.take()
            && fork.phase.generation() == Some(generation)
            && let Some(entry) =
                RegistrySolution::learn(resolver, fork, input, &mut self.observed, prefs)
        {
            let entries = &mut self.entries;
            if entries.len() == MAX_SOLUTIONS {
                entries.pop_front();
            }
            entries.push_back(Rc::new(entry));
        }
    }
}
