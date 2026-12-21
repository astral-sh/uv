//! Compare forks just before the next registry decision.
//!
//! PubGrub IDs are local to a fork. Compare packages by value and keep the order
//! in which PubGrub will visit them, even when the workspace packages differ.

use std::mem::{Discriminant, discriminant};
use std::sync::Arc;

use pubgrub::{State, Term};
use rustc_hash::{FxHashMap, FxHashSet};

use uv_pep440::Version;
use uv_pep508::MarkerTree;
use uv_types::InstalledPackagesProvider;

use super::{PackageId, RegistryProgress};
use crate::dependency_provider::UvDependencyProvider;
use crate::pins::EarlierPins;
use crate::pubgrub::{PubGrubPackage, PubGrubPriority, Range};
use crate::python_requirement::PythonRequirement;
use crate::resolver::{ForkState, ResolverState};

type PriorityOrder = Vec<(PubGrubPackage, Discriminant<PubGrubPriority>)>;

/// The inputs to candidate selection and propagation that can vary between forks.
/// We check preferences separately because we only know which packages to check
/// once we have a completed solution.
#[derive(PartialEq, Eq)]
pub(super) struct RegistryState {
    markers: MarkerTree,
    initial_forks: Arc<[MarkerTree]>,
    python: PythonRequirement,
    next: PubGrubPackage,
    prior: Option<Box<PriorDecisions>>,
    constraints: Vec<PackageConstraints>,
    priorities: PriorityOrder,
    queue: PriorityOrder,
}

/// Registry decisions that survived a split or backtrack. The solver can consult
/// previously fetched dependencies, candidates and files even after backtracking.
#[derive(PartialEq, Eq)]
struct PriorDecisions {
    decisions: Vec<(PubGrubPackage, Version)>,
    added_dependencies: FxHashMap<PubGrubPackage, FxHashSet<Version>>,
    selected_versions: FxHashMap<PubGrubPackage, (Range<Version>, Version)>,
    pins: EarlierPins,
}

#[derive(PartialEq, Eq)]
struct PackageConstraints {
    package: PubGrubPackage,
    term: Option<Term<Range<Version>>>,
    dependencies: Vec<DependencyEdge>,
}

/// Keep both sides of each dependency. PubGrub can merge later requirements
/// with an existing dependency on the same package and version range.
#[derive(PartialEq, Eq)]
struct DependencyEdge {
    dependent: PubGrubPackage,
    dependent_versions: Range<Version>,
    dependency: PubGrubPackage,
    dependency_versions: Option<Range<Version>>,
}

impl RegistryState {
    pub(super) fn capture<InstalledPackages: InstalledPackagesProvider>(
        resolver: &ResolverState<InstalledPackages>,
        fork: &ForkState<'_>,
        progress: &RegistryProgress,
        next: PackageId,
    ) -> Option<Self> {
        let solver = &fork.pubgrub;
        let packages = &solver.package_store;
        let solution = &solver.partial_solution;
        let decisions = solution.extract_solution().collect::<FxHashMap<_, _>>();
        if !decisions.contains_key(&solver.root_package) {
            return None;
        }

        // On the first attempt we expect only workspace decisions. After a
        // split or a backtrack, compare the registry decisions as well.
        let prior = if progress.generation > 0 {
            Some(Box::new(PriorDecisions::capture(resolver, fork)?))
        } else {
            let has_external_package = decisions
                .keys()
                .chain(fork.added_dependencies.keys())
                .chain(fork.selected_versions.keys())
                .any(|&id| resolver.is_external(&packages[id]));
            let has_external_pin = fork
                .pins
                .names()
                .any(|name| !resolver.workspace_members.contains(name));
            if has_external_package || has_external_pin {
                return None;
            }

            None
        };

        let mut constraints = Vec::new();
        for &id in &progress.packages {
            if resolver.is_external(&packages[id]) {
                constraints.push(PackageConstraints::capture(resolver, solver, id)?);
            } else {
                check_workspace_dependencies(solver, id, decisions.get(&id)?)?;
            }
        }

        // Even when the current priorities match, the queue can still hold an
        // older priority for a package. Compare both in their respective orders.
        let priorities = fork
            .priorities
            .relative_order(|name| !resolver.workspace_members.contains(name));

        let mut pending = solution.undecided_packages().collect::<Vec<_>>();
        if pending
            .iter()
            .any(|(id, _)| !resolver.is_external(&packages[**id]))
        {
            return None;
        }

        pending.sort_unstable_by(|(_, left), (_, right)| right.cmp(left));
        let queue = pending
            .into_iter()
            .map(|(&id, ((priority, _), _))| (packages[id].clone(), discriminant(priority)))
            .collect();

        Some(Self {
            markers: fork.env.fork_markers()?,
            initial_forks: Arc::clone(fork.env.initial_forks()?),
            python: fork.python_requirement.clone(),
            next: packages[next].clone(),
            prior,
            constraints,
            priorities,
            queue,
        })
    }

    pub(super) fn same_environment(&self, fork: &ForkState<'_>) -> bool {
        fork.env.fork_markers() == Some(self.markers) && fork.python_requirement == self.python
    }

    pub(super) fn prior_decisions(&self) -> &[(PubGrubPackage, Version)] {
        self.prior.as_ref().map_or(&[], |prior| &prior.decisions)
    }
}

impl PriorDecisions {
    fn capture<InstalledPackages: InstalledPackagesProvider>(
        resolver: &ResolverState<InstalledPackages>,
        fork: &ForkState<'_>,
    ) -> Option<Self> {
        let packages = &fork.pubgrub.package_store;
        let external = |id: PackageId| resolver.is_external(&packages[id]);

        // Keep decision order. A later fork can have different workspace
        // decisions interleaved with the same sequence of registry decisions.
        let decisions = fork
            .pubgrub
            .partial_solution
            .extract_solution()
            .filter(|&(id, _)| external(id))
            .map(|(id, version)| (packages[id].clone(), version))
            .collect();

        let added_dependencies = fork
            .added_dependencies
            .iter()
            .filter(|(id, _)| external(**id))
            .map(|(&id, versions)| (packages[id].clone(), versions.clone()))
            .collect();

        let selected_versions = fork
            .selected_versions
            .iter()
            .filter(|(id, _)| external(**id))
            .map(|(&id, selection)| (packages[id].clone(), selection.clone()))
            .collect();

        let pins = fork
            .pins
            .earlier(|name| !resolver.workspace_members.contains(name))?;

        Some(Self {
            decisions,
            added_dependencies,
            selected_versions,
            pins,
        })
    }
}

impl PackageConstraints {
    fn capture<InstalledPackages: InstalledPackagesProvider>(
        resolver: &ResolverState<InstalledPackages>,
        solver: &State<UvDependencyProvider>,
        id: PackageId,
    ) -> Option<Self> {
        let packages = &solver.package_store;
        let mut dependencies = Vec::new();

        // Keep PubGrub's order for both incoming and outgoing edges.
        // Workspace requirements are already reflected in the package's term.
        for dependency in solver.dependencies(id) {
            if !resolver.is_external(&packages[dependency.dependent]) {
                continue;
            }
            if !resolver.is_external(&packages[dependency.dependency]) {
                return None;
            }

            dependencies.push(DependencyEdge {
                dependent: packages[dependency.dependent].clone(),
                dependent_versions: dependency.dependent_versions.clone(),
                dependency: packages[dependency.dependency].clone(),
                dependency_versions: dependency.dependency_versions.cloned(),
            });
        }

        Some(Self {
            package: packages[id].clone(),
            term: solver
                .partial_solution
                .term_intersection_for_package(id)
                .cloned(),
            dependencies,
        })
    }
}

/// Once the workspace package has a version, each requirement must either be
/// inactive or already satisfied by every remaining candidate. Narrowing the
/// candidates further can't change that, so we can omit the workspace edges.
fn check_workspace_dependencies(
    solver: &State<UvDependencyProvider>,
    package: PackageId,
    version: &Version,
) -> Option<()> {
    for dependency in solver.dependencies(package) {
        if dependency.dependent != package || !dependency.dependent_versions.contains(version) {
            continue;
        }

        let term = solver
            .partial_solution
            .term_intersection_for_package(dependency.dependency);
        let Some(Term::Positive(remaining)) = term else {
            return None;
        };
        if !remaining.subset_of(dependency.dependency_versions?) {
            return None;
        }
    }

    Some(())
}
