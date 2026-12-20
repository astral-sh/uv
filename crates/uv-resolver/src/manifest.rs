use std::borrow::Cow;
use std::collections::BTreeMap;

use either::Either;

use uv_configuration::{Constraints, DependencyModifierScope, DependencyModifiers};
use uv_distribution_types::{Requirement, RequirementSource, ResolutionRecorder};
use uv_normalize::PackageName;
use uv_pep508::RequirementOrigin;
use uv_types::RequestedRequirements;

use crate::preferences::Preferences;
use crate::{DependencyMode, Exclusions, ResolverEnvironment};

/// A manifest of requirements, constraints, and preferences.
#[derive(Clone, Debug)]
pub struct Manifest {
    /// Records which settings are consulted after package selection rules are initialized.
    pub(super) recorder: Option<ResolutionRecorder>,

    /// The direct requirements for the project.
    pub(super) requirements: Vec<Requirement>,

    /// The constraints for the project.
    pub(super) constraints: Constraints,

    /// The dependency modifiers for the project.
    pub(super) modifiers: DependencyModifiers,

    /// The preferences for the project.
    ///
    /// These represent "preferred" versions of a given package. For example, they may be the
    /// versions that are already installed in the environment, or already pinned in an existing
    /// lockfile.
    pub(super) preferences: Preferences,

    /// The name of the project.
    pub(super) project: Option<PackageName>,

    /// Member sources for a workspace lock. A workspace containing only dependency
    /// groups has an empty map. Other resolutions have no workspace.
    pub(super) workspace_members: Option<BTreeMap<PackageName, RequirementSource>>,

    /// The installed packages to exclude from consideration during resolution.
    ///
    /// These typically represent packages that are being upgraded or reinstalled
    /// and should be pulled from a remote source like a package index.
    pub(super) exclusions: Exclusions,

    /// The lookahead requirements for the project.
    ///
    /// These represent transitive dependencies that should be incorporated when making
    /// determinations around "allowed" versions (for example, "allowed" URLs or "allowed"
    /// pre-release versions).
    pub(super) lookaheads: Vec<RequestedRequirements>,
}

pub(crate) fn requirement_owner(requirement: &Requirement) -> Option<&PackageName> {
    requirement.origin.as_ref().and_then(|origin| match origin {
        RequirementOrigin::Project(_, package) | RequirementOrigin::Group(_, Some(package), _) => {
            Some(package)
        }
        RequirementOrigin::File(_)
        | RequirementOrigin::Group(_, None, _)
        | RequirementOrigin::Workspace => None,
    })
}

impl Manifest {
    /// Record which settings are consulted during resolution, excluding package selection setup.
    #[must_use]
    pub fn with_recorder(mut self, recorder: Option<ResolutionRecorder>) -> Self {
        self.recorder = recorder;
        self
    }

    pub fn new(
        requirements: Vec<Requirement>,
        constraints: Constraints,
        modifiers: DependencyModifiers,
        preferences: Preferences,
        project: Option<PackageName>,
        workspace_members: Option<BTreeMap<PackageName, RequirementSource>>,
        exclusions: Exclusions,
        lookaheads: Vec<RequestedRequirements>,
    ) -> Self {
        Self {
            recorder: None,
            requirements,
            constraints,
            modifiers,
            preferences,
            project,
            workspace_members,
            exclusions,
            lookaheads: Vec::new(),
        }
        .with_lookaheads(lookaheads)
    }

    pub fn simple(requirements: Vec<Requirement>) -> Self {
        Self {
            recorder: None,
            requirements,
            constraints: Constraints::default(),
            modifiers: DependencyModifiers::default(),
            preferences: Preferences::default(),
            project: None,
            exclusions: Exclusions::default(),
            workspace_members: None,
            lookaheads: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_constraints(mut self, constraints: Constraints) -> Self {
        self.constraints = constraints;
        self
    }

    #[must_use]
    pub fn with_lookaheads(mut self, mut lookaheads: Vec<RequestedRequirements>) -> Self {
        // Package metadata defaults to forced-relative paths. Restore the user's path preference for
        // the current project and workspace members before merging requirement URLs.
        for lookahead in &mut lookaheads {
            if self
                .workspace_members
                .as_ref()
                .is_some_and(|members| members.contains_key(lookahead.package()))
                || self.project.as_ref() == Some(lookahead.package())
            {
                for requirement in lookahead.requirements_mut() {
                    requirement.set_force_relative(false);
                }
            }
        }
        self.lookaheads = lookaheads;
        self
    }

    /// Return an iterator over all requirements, constraints, and overrides, in priority order,
    /// such that requirements come first, followed by constraints, followed by overrides.
    ///
    /// At time of writing, this is used for:
    /// - Determining which requirements should allow yanked versions.
    /// - Determining which requirements should allow pre-release versions (e.g., `torch>=2.2.0a1`).
    /// - Determining which requirements should allow direct URLs (e.g., `torch @ https://...`).
    pub(crate) fn requirements<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        mode: DependencyMode,
    ) -> impl Iterator<Item = Cow<'a, Requirement>> + 'a {
        self.requirements_no_overrides(env, mode)
            .chain(self.overrides(env))
    }

    /// Return all requirements that affect manifest-wide candidate selection policy.
    ///
    /// Scoped overrides are included even when their scope is not selected. Whether a scoped
    /// override applies is only known during resolution, after yanked-version policy has already
    /// been initialized.
    pub(crate) fn candidate_selection_requirements<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        mode: DependencyMode,
    ) -> impl Iterator<Item = Cow<'a, Requirement>> + 'a {
        self.candidate_selection_requirements_with_owner(env, mode)
            .map(|(_, requirement)| requirement)
    }

    /// Return all requirements that affect manifest-wide candidate selection policy, paired with
    /// the owning package when the requirement originates from a package manifest (such as a
    /// lookahead for `[project.optional-dependencies]`).
    pub(crate) fn candidate_selection_requirements_with_owner<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        mode: DependencyMode,
    ) -> impl Iterator<Item = (Option<&'a PackageName>, Cow<'a, Requirement>)> + 'a {
        self.requirements_no_overrides_with_owner(env, mode)
            .chain(self.overrides(env).map(|requirement| (None, requirement)))
            .chain(
                self.modifiers
                    .scoped_overrides()
                    .filter(move |requirement| {
                        requirement.evaluate_markers(env.marker_environment(), &[])
                    })
                    .map(|requirement| (None, Cow::Borrowed(requirement))),
            )
    }

    /// Like [`Self::requirements`], but without the overrides.
    pub(crate) fn requirements_no_overrides<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        mode: DependencyMode,
    ) -> impl Iterator<Item = Cow<'a, Requirement>> + 'a {
        self.requirements_no_overrides_with_owner(env, mode)
            .map(|(_, requirement)| requirement)
    }

    fn requirements_no_overrides_with_owner<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        mode: DependencyMode,
    ) -> impl Iterator<Item = (Option<&'a PackageName>, Cow<'a, Requirement>)> + 'a {
        match mode {
            // Include all direct and transitive requirements, with constraints and overrides applied.
            DependencyMode::Transitive => Either::Left(
                self.lookaheads
                    .iter()
                    .flat_map(move |lookahead| {
                        let owner = lookahead.package();
                        self.modifiers
                            .apply(
                                DependencyModifierScope::Package(owner, lookahead.version()),
                                lookahead.requirements(),
                            )
                            .filter(move |requirement| {
                                requirement
                                    .evaluate_markers(env.marker_environment(), lookahead.extras())
                            })
                            .map(move |requirement| (Some(owner), requirement))
                    })
                    .chain(
                        self.modifiers
                            .apply(DependencyModifierScope::Global, &self.requirements)
                            .filter(move |requirement| {
                                requirement.evaluate_markers(env.marker_environment(), &[])
                            })
                            .map(|requirement| (None, requirement)),
                    )
                    .chain(
                        self.constraints
                            .requirements()
                            .filter(|requirement| !self.modifiers.is_excluded(&requirement.name))
                            .filter(move |requirement| {
                                requirement.evaluate_markers(env.marker_environment(), &[])
                            })
                            .map(|requirement| (None, Cow::Borrowed(requirement))),
                    ),
            ),
            // Include direct requirements, with constraints and overrides applied.
            DependencyMode::Direct => Either::Right(
                self.modifiers
                    .apply(DependencyModifierScope::Global, &self.requirements)
                    .chain(self.constraints.requirements().map(Cow::Borrowed))
                    .filter(|requirement| !self.modifiers.is_excluded(&requirement.name))
                    .filter(move |requirement| {
                        requirement.evaluate_markers(env.marker_environment(), &[])
                    })
                    .map(|requirement| (None, requirement)),
            ),
        }
    }

    /// Only the overrides from [`Self::requirements`].
    pub(crate) fn overrides<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
    ) -> impl Iterator<Item = Cow<'a, Requirement>> + 'a {
        self.modifiers
            .global_overrides()
            .filter(move |requirement| requirement.evaluate_markers(env.marker_environment(), &[]))
            .map(Cow::Borrowed)
    }

    /// Return an iterator over the names of all user-provided requirements.
    ///
    /// This includes:
    /// - Direct requirements
    /// - Dependencies of editable requirements
    /// - Transitive dependencies of local package requirements
    ///
    /// At time of writing, this is used for:
    /// - Determining which packages should use the "lowest-compatible version" of a package, when
    ///   the `lowest-direct` strategy is in use.
    pub(crate) fn user_requirements<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        mode: DependencyMode,
    ) -> impl Iterator<Item = Cow<'a, Requirement>> + 'a {
        match mode {
            // Include direct requirements, dependencies of editables, and transitive dependencies
            // of local packages.
            DependencyMode::Transitive => Either::Left(
                self.lookaheads
                    .iter()
                    .filter(|lookahead| lookahead.direct())
                    .flat_map(move |lookahead| {
                        self.modifiers
                            .apply(
                                DependencyModifierScope::Package(
                                    lookahead.package(),
                                    lookahead.version(),
                                ),
                                lookahead.requirements(),
                            )
                            .filter(move |requirement| {
                                requirement
                                    .evaluate_markers(env.marker_environment(), lookahead.extras())
                            })
                    })
                    .chain(
                        self.modifiers
                            .apply(DependencyModifierScope::Global, &self.requirements)
                            .filter(move |requirement| {
                                requirement.evaluate_markers(env.marker_environment(), &[])
                            }),
                    ),
            ),

            // Restrict to the direct requirements.
            DependencyMode::Direct => Either::Right(
                self.modifiers
                    .apply(DependencyModifierScope::Global, self.requirements.iter())
                    .filter(move |requirement| {
                        requirement.evaluate_markers(env.marker_environment(), &[])
                    }),
            ),
        }
    }

    /// Returns the number of input requirements.
    pub fn num_requirements(&self) -> usize {
        self.requirements.len()
    }
}
