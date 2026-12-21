//! Save the registry part of a completed fork and restore it in a different fork.
//!
//! Each fork has its own PubGrub IDs. Store decisions and edges by position in
//! the list of registry packages, then translate those positions to local IDs
//! when building the new fork's graph.

use std::ops::Range;
use std::rc::Rc;

use pubgrub::State;
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use uv_distribution_types::{IndexUrl, RequirementSource};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_types::InstalledPackagesProvider;

use super::{PackageId, PackageOrder, RegistryProgress, RegistryState};
use crate::dependency_provider::UvDependencyProvider;
use crate::preferences::Preferences;
use crate::preferences::observed::PreferenceTracker;
use crate::pubgrub::PubGrubPackage;
use crate::resolver::{ForkState, MetadataResponse, ResolverState};

pub(super) struct RegistrySolution {
    state: Box<RegistryState>,
    preferences: Vec<(PackageName, usize)>,
    index: IndexUrl,
    packages: Vec<RegistryPackage>,
    decisions: Vec<(usize, Version)>,
    /// Store all edges together to avoid allocating a vector for every package.
    dependencies: Vec<usize>,
}

struct RegistryPackage {
    package: PubGrubPackage,
    /// The slice of `RegistrySolution::dependencies` for this package.
    dependencies: Range<usize>,
}

impl RegistrySolution {
    pub(super) fn matches<InstalledPackages: InstalledPackagesProvider>(
        &self,
        state: &RegistryState,
        resolver: &ResolverState<InstalledPackages>,
        fork: &ForkState<'_>,
        tracker: &mut PreferenceTracker,
        preferences: &Preferences,
    ) -> bool {
        self.state.as_ref() == state
            && self.preferences.iter().all(|(name, revision)| {
                tracker.revision(preferences, name) == Some(*revision)
                    && resolver.uses_implicit_registry(fork, name)
            })
    }

    pub(super) fn capture<InstalledPackages: InstalledPackagesProvider>(
        state: Box<RegistryState>,
        resolver: &ResolverState<InstalledPackages>,
        fork: &ForkState<'_>,
        progress: &RegistryProgress,
        tracker: &mut PreferenceTracker,
        preferences: &Preferences,
    ) -> Option<Self> {
        if !state.same_environment(fork) {
            return None;
        }

        let solver = &fork.pubgrub;
        let solution = solver
            .partial_solution
            .extract_solution()
            .collect::<FxHashMap<_, _>>();
        let ids: PackageOrder = progress
            .packages
            .iter()
            .copied()
            .filter(|&id| resolver.is_external(&solver.package_store[id]))
            .collect();

        let mut packages = Vec::with_capacity(ids.len());
        let mut dependencies = Vec::new();
        let mut revisions = Vec::new();
        let mut index = None;

        // A package can have several proxies. Check preferences once per name
        // and the selected file once per version, but keep each proxy's edges.
        let mut names = FxHashSet::default();
        let mut checked = FxHashSet::default();
        for &id in &ids {
            let package = &solver.package_store[id];
            let name = package.name_no_root()?;
            if names.insert(name) {
                if !resolver.uses_implicit_registry(fork, name) {
                    return None;
                }
                revisions.push((name.clone(), tracker.revision(preferences, name)?));
            }

            let start = dependencies.len();
            if let Some(version) = solution.get(&id) {
                if checked.insert((name, version)) {
                    resolver.check_registry_pin(fork, name, version, &mut index)?;
                }

                for (dependency, _) in fork.active_dependencies(&solution, id, version) {
                    dependencies.push(ids.get_index_of(&dependency)?);
                }
            }

            packages.push(RegistryPackage {
                package: package.clone(),
                dependencies: start..dependencies.len(),
            });
        }

        // Keep the new fork's existing decisions in place. Its workspace
        // packages may be interleaved with earlier registry decisions.
        let mut decisions =
            solver
                .partial_solution
                .extract_solution()
                .filter_map(|(id, version)| {
                    let position = ids.get_index_of(&id)?;
                    Some((position, version))
                });

        for (package, version) in state.prior_decisions() {
            let (position, selected) = decisions.next()?;
            if packages[position].package != *package || selected != *version {
                return None;
            }
        }

        Some(Self {
            state,
            preferences: revisions,
            index: index?.clone(),
            packages,
            decisions: decisions.collect(),
            dependencies,
        })
    }
}

impl<InstalledPackages: InstalledPackagesProvider> ResolverState<InstalledPackages> {
    /// Check each name both when saving and when reusing a solution. An explicit
    /// source can vary by fork, and a failed request can change index selection.
    fn uses_implicit_registry(&self, fork: &ForkState<'_>, name: &PackageName) -> bool {
        !self.incomplete_packages.pin().contains_key(name)
            && !self.unavailable_packages.pin().contains_key(name)
            && fork.fork_indexes.get(name).is_none()
            && fork.fork_urls.get(name).is_none()
            && !self.indexes.contains_key(name)
            && !self.urls.any_url(name)
    }

    /// By the time another fork reuses these pins, the files will already be in
    /// the output graph. We only store one index for the entire solution, so
    /// reject mixed sources and dependencies that lead back to the workspace.
    fn check_registry_pin<'a>(
        &self,
        fork: &'a ForkState<'_>,
        name: &PackageName,
        version: &Version,
        index: &mut Option<&'a IndexUrl>,
    ) -> Option<()> {
        // Only installable registry distributions have an index.
        let (metadata, Some(origin)) = fork.pins.metadata(name, version)? else {
            return None;
        };

        let expected = index.get_or_insert(origin);
        if *expected != origin || fork.pins.variants_json(name, version).is_some() {
            return None;
        }

        let response = metadata.wait();
        let MetadataResponse::Found(archive) = &*response else {
            return None;
        };

        let metadata = &archive.metadata;
        let groups = metadata.dependency_groups.values().flatten();
        for requirement in metadata.requires_dist.iter().chain(groups) {
            if self.workspace_members.contains(&requirement.name)
                || !matches!(requirement.source, RequirementSource::Registry { .. })
            {
                return None;
            }
        }

        Some(())
    }
}

/// A cached solution with package IDs from the fork that will use it.
pub(in crate::resolver) struct ReusedDecisions {
    solution: Rc<RegistrySolution>,
    ids: PackageOrder,
}

impl ReusedDecisions {
    pub(super) fn new(
        solution: Rc<RegistrySolution>,
        solver: &mut State<UvDependencyProvider>,
    ) -> Self {
        // Reproduce registration order, including undecided proxy targets.
        // IDs affect graph order and thus the order of preferences in later forks.
        let ids = solution
            .packages
            .iter()
            .map(|entry| solver.package_store.alloc(entry.package.clone()))
            .collect();

        debug!("Reusing {} registry decisions", solution.decisions.len());
        Self { solution, ids }
    }

    pub(in crate::resolver) fn index(&self, id: PackageId) -> Option<&IndexUrl> {
        self.ids.contains(&id).then_some(&self.solution.index)
    }

    pub(in crate::resolver) fn decisions(&self) -> impl Iterator<Item = (PackageId, Version)> + '_ {
        self.solution
            .decisions
            .iter()
            .map(|(position, version)| (self.ids[*position], version.clone()))
    }

    /// Return `None` for workspace packages, which keep their own dependency edges.
    pub(in crate::resolver) fn dependencies(
        &self,
        id: PackageId,
    ) -> Option<impl Iterator<Item = PackageId> + '_> {
        let position = self.ids.get_index_of(&id)?;
        let range = self.solution.packages[position].dependencies.clone();
        let dependencies = &self.solution.dependencies[range];
        Some(dependencies.iter().map(|&position| self.ids[position]))
    }
}
