//! Reuse registry decisions across forks of a single universal resolution.
//!
//! Two conflicting extras can lead to different workspace graphs but impose the same
//! requirements on every registry package. Once all workspace dependencies have been
//! propagated, we can compare the inputs to the remaining registry decisions.
//!
//! On a miss, keep the inputs until the fork finishes. We can save the result only if
//! each decision extends the partial solution without a split or a backtrack. Then the
//! same inputs lead to the same next decision, and so on until the fork is complete.
//!
//! On a hit, use the saved versions and dependency edges for the registry packages.
//! Each fork still builds its own graph, including its own workspace edges.

use std::collections::VecDeque;
use std::rc::Rc;

use indexmap::IndexSet;
use pubgrub::{Id, State};
use rustc_hash::FxBuildHasher;
use tracing::debug;

use uv_distribution_types::RequirementSource;
use uv_normalize::PackageName;
use uv_pypi_types::ConflictSet;
use uv_types::InstalledPackagesProvider;

use super::{ForkState, ResolverState};
use crate::dependency_provider::UvDependencyProvider;
use crate::preferences::observed::PreferenceTracker;
use crate::preferences::{Entry, Preferences};
use crate::pubgrub::{PubGrubDependency, PubGrubPackage};

use self::solution::RegistrySolution;
pub(super) use self::solution::ReusedDecisions;
use self::state::RegistryState;

mod solution;
mod state;

type PackageId = Id<PubGrubPackage>;
type PackageOrder = IndexSet<PackageId, FxBuildHasher>;

/// Comparing forks rarely pays off for projects with only a few conflicting extras.
const MIN_FORKS: u8 = 8;

/// Bound both the memory used by the cache and the cost of a miss.
const MAX_SOLUTIONS: usize = 32;

/// Limit how often we try again after a conflict within a single fork.
const MAX_RETRIES: u8 = 3;

/// Shared by all forks in a solve. Only one fork runs at a time, so we only need
/// to remember the inputs for the active fork.
#[derive(Default)]
pub(super) struct RegistryCache {
    solutions: VecDeque<Rc<RegistrySolution>>,
    tracker: PreferenceTracker,
    forks: u8,
    pending: Option<PendingSolution>,
}

/// A conflict invalidates the inputs even if we later return to the same package.
struct PendingSolution {
    state: Box<RegistryState>,
    generation: u8,
}

impl RegistryCache {
    #[inline(never)]
    pub(super) fn new<InstalledPackages: InstalledPackagesProvider>(
        resolver: &ResolverState<InstalledPackages>,
        fork: &mut ForkState<'_>,
    ) -> Option<Box<Self>> {
        if !resolver.can_reuse_registry_decisions() {
            return None;
        }

        fork.registry = RegistryTracker::new(fork.pubgrub.root_package);
        Some(Box::default())
    }

    pub(super) fn begin_fork(&mut self, fork: &mut ForkState<'_>) {
        self.pending = None;
        self.forks = self.forks.saturating_add(1);
        fork.registry.after_split();
    }

    pub(super) fn preference_inserted(&mut self, name: &PackageName, entry: &Entry) {
        self.tracker.inserted(name, entry);
    }

    /// Try once when we enter the registry, after propagating workspace dependencies.
    #[inline(never)]
    pub(super) fn lookup<InstalledPackages: InstalledPackagesProvider>(
        &mut self,
        resolver: &ResolverState<InstalledPackages>,
        fork: &mut ForkState<'_>,
        preferences: &Preferences,
        next: PackageId,
    ) -> Option<Box<ReusedDecisions>> {
        let progress = fork.registry.progress()?;
        if self.forks < MIN_FORKS
            || progress.in_registry
            || !resolver.is_external(&fork.pubgrub.package_store[next])
        {
            return None;
        }

        let state = RegistryState::capture(resolver, fork, progress, next)?;
        let generation = progress.generation;
        self.pending = None;

        // Search the most recently used solutions first. A matching solver state
        // is insufficient if another fork has changed which versions we prefer.
        let hit = self.solutions.iter().rposition(|solution| {
            solution.matches(&state, resolver, fork, &mut self.tracker, preferences)
        });
        let Some(hit) = hit else {
            self.pending = Some(PendingSolution {
                state: Box::new(state),
                generation,
            });
            return None;
        };

        // Move the hit to the back so we evict the least recently used solution first.
        let solution = self.solutions.remove(hit)?;
        self.solutions.push_back(Rc::clone(&solution));

        if generation > 0 {
            debug!("Reusing a solution after a backtrack or fork");
        }

        Some(Box::new(ReusedDecisions::new(solution, &mut fork.pubgrub)))
    }

    /// Save a completed solution before recording its pins as preferences for later forks.
    #[inline(never)]
    pub(super) fn remember<InstalledPackages: InstalledPackagesProvider>(
        &mut self,
        resolver: &ResolverState<InstalledPackages>,
        fork: &ForkState<'_>,
        preferences: &Preferences,
    ) {
        let (Some(pending), Some(progress)) = (self.pending.take(), fork.registry.progress())
        else {
            return;
        };

        if progress.generation != pending.generation || !progress.in_registry {
            return;
        }

        let Some(solution) = RegistrySolution::capture(
            pending.state,
            resolver,
            fork,
            progress,
            &mut self.tracker,
            preferences,
        ) else {
            return;
        };

        if self.solutions.len() == MAX_SOLUTIONS {
            self.solutions.pop_front();
        }
        self.solutions.push_back(Rc::new(solution));
    }
}

impl<InstalledPackages: InstalledPackagesProvider> ResolverState<InstalledPackages> {
    fn can_reuse_registry_decisions(&self) -> bool {
        // Only workspace conflicts can differ between forks that share a solution.
        if self.env.marker_environment().is_some()
            || self.conflicts.is_empty()
            || self
                .conflicts
                .iter()
                .flat_map(ConflictSet::iter)
                .any(|item| !self.workspace_members.contains(item.package()))
        {
            return false;
        }

        // We skip candidate selection on a hit. Exclude modes that depend on the
        // selected groups, require individual decision events, or select variants.
        if self.recorder.is_some()
            || !self.dependency_mode.is_transitive()
            || !self.selector.resolution_strategy().is_fork_independent()
            || !self.selector.prerelease_strategy().is_fork_independent()
            || !self.options.artifact_environments.is_empty()
            || self.options.torch_backend.is_some()
            || self.variants_target.is_some()
        {
            return false;
        }

        // A plain global version override applies equally to all forks. Other
        // overrides and constraints could introduce a new source or group.
        self.constraints.requirements().next().is_none()
            && self.modifiers.scoped_overrides().next().is_none()
            && self.modifiers.global_overrides().all(|requirement| {
                !self.workspace_members.contains(&requirement.name)
                    && requirement.extras.is_empty()
                    && requirement.groups.is_empty()
                    && requirement.marker.is_true()
                    && matches!(
                        requirement.source,
                        RequirementSource::Registry {
                            index: None,
                            conflict: None,
                            ..
                        }
                    )
            })
    }

    fn is_external(&self, package: &PubGrubPackage) -> bool {
        package
            .name_no_root()
            .is_some_and(|name| !self.workspace_members.contains(name))
    }
}

/// Track which part of a fork we can reuse. Forks share the registration order
/// until they diverge. Disabled forks don't need to track any packages.
#[derive(Default, Debug, Clone)]
pub(super) struct RegistryTracker(Option<Rc<RegistryProgress>>);

#[derive(Debug, Clone)]
struct RegistryProgress {
    in_registry: bool,
    /// Zero on the first attempt. A new generation invalidates the pending
    /// solution and requires comparing any surviving registry decisions.
    generation: u8,
    /// Includes proxy targets, even those that never receive a version.
    packages: PackageOrder,
}

impl RegistryTracker {
    fn new(root: PackageId) -> Self {
        Self(Some(Rc::new(RegistryProgress {
            in_registry: false,
            generation: 0,
            packages: std::iter::once(root).collect(),
        })))
    }

    fn progress(&self) -> Option<&RegistryProgress> {
        self.0.as_deref()
    }

    /// Stop tracking this fork when we encounter state the cache doesn't compare.
    pub(super) fn disable(&mut self) {
        self.0 = None;
    }

    pub(super) fn visit(
        &mut self,
        resolver: &ResolverState<impl InstalledPackagesProvider>,
        package: &PubGrubPackage,
    ) {
        let Some(progress) = &mut self.0 else {
            return;
        };

        let external = resolver.is_external(package);
        if external && !progress.in_registry {
            Rc::make_mut(progress).in_registry = true;
        } else if !external && progress.in_registry {
            // A registry package led back to the workspace. Its remaining decisions
            // can depend on which extras this fork selected.
            self.disable();
        }
    }

    pub(super) fn record_proxy(&mut self, proxy: PackageId, base: PackageId) {
        if let Some(progress) = &mut self.0 {
            Rc::make_mut(progress).packages.extend([proxy, base]);
        }
    }

    pub(super) fn record_dependencies(
        &mut self,
        solver: &mut State<UvDependencyProvider>,
        dependencies: &[PubGrubDependency],
    ) {
        let Some(progress) = &mut self.0 else {
            return;
        };

        // PubGrub interns all dependencies in this order before checking any of
        // them. Record the same IDs so a cache hit can reproduce that order.
        let packages = &mut Rc::make_mut(progress).packages;
        for dependency in dependencies {
            packages.insert(solver.package_store.alloc(dependency.package.clone()));
        }
    }

    /// Start a new fork with its own retry budget. If the parent reached the
    /// registry, we must compare any assignments inherited from the parent.
    fn after_split(&mut self) {
        if let Some(progress) = &mut self.0
            && (progress.in_registry || progress.generation > 0)
        {
            let progress = Rc::make_mut(progress);
            progress.in_registry = false;
            progress.generation = 1;
        }
    }

    /// Discard the current attempt. After propagation we can try again from
    /// the decisions that survived the backtrack.
    pub(super) fn record_conflict(&mut self) {
        let Some(progress) = &mut self.0 else {
            return;
        };

        if progress.generation >= MAX_RETRIES {
            self.disable();
            return;
        }

        let progress = Rc::make_mut(progress);
        progress.generation += 1;
        progress.in_registry = false;
    }
}
