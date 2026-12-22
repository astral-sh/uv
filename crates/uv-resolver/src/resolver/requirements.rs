//! Expand requirements before lowering them into PubGrub dependencies.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::{iter, slice};

use either::Either;
use indexmap::IndexSet;
use rustc_hash::FxHashSet;
use tracing::trace;

use uv_configuration::{Constraints, DependencyModifierScope, DependencyModifiers};
use uv_distribution_types::Requirement;
use uv_normalize::{ExtraName, PackageName};
use uv_pep440::Version;
use uv_pep508::MarkerTree;
use uv_pypi_types::{ConflictItem, ConflictItemRef};

use crate::python_requirement::PythonRequirement;
use crate::resolver::environment::ResolverEnvironment;

/// The dependency scope whose requirements are being expanded.
#[derive(Clone, Copy)]
pub(super) enum RequirementContext<'a> {
    Root,
    Package {
        name: &'a PackageName,
        version: &'a Version,
    },
    Extra {
        name: &'a PackageName,
        version: &'a Version,
        extra: &'a ExtraName,
    },
    /// Groups use global overrides and package-scoped exclusions, and may depend on the project.
    Group {
        name: &'a PackageName,
        version: &'a Version,
    },
}

impl<'a> RequirementContext<'a> {
    fn modifier_scope(self) -> DependencyModifierScope<'a> {
        match self {
            Self::Root => DependencyModifierScope::Global,
            Self::Package { name, version } | Self::Extra { name, version, .. } => {
                DependencyModifierScope::Package(name, version)
            }
            Self::Group { name, version } => {
                DependencyModifierScope::DependencyGroup(name, version)
            }
        }
    }

    fn extra(self) -> Option<&'a ExtraName> {
        match self {
            Self::Extra { extra, .. } => Some(extra),
            Self::Root | Self::Package { .. } | Self::Group { .. } => None,
        }
    }
}

/// A question whose answer can change when we expand the same requirement in
/// another fork. A skipped requirement matters just as much as an included one.
#[derive(Eq, Hash, PartialEq)]
pub(super) enum RequirementCheck {
    RequiresPython { marker: MarkerTree, excluded: bool },
    Marker { marker: MarkerTree, included: bool },
    Group { group: ConflictItem, included: bool },
}

/// The distinct checks made while expanding a single dependency list.
///
/// Several lazy iterators borrow the expander at the same time. They record
/// checks as they yield requirements, so we only borrow the set for each insert.
#[derive(Default)]
pub(super) struct CheckRecorder {
    checks: RefCell<IndexSet<RequirementCheck>>,
}

impl CheckRecorder {
    fn record(&self, check: RequirementCheck) {
        self.checks.borrow_mut().insert(check);
    }

    /// Keep the order of the first occurrence of each check. We only need
    /// sequential access when replaying them, so we can drop the hash table.
    pub(super) fn finish(self) -> Box<[RequirementCheck]> {
        self.checks.into_inner().into_iter().collect()
    }
}

/// Applies overrides, exclusions, extra activation, and constraints within a resolver fork.
pub(super) struct RequirementExpander<'a> {
    constraints: &'a Constraints,
    modifiers: &'a DependencyModifiers,
    env: &'a ResolverEnvironment,
    python_requirement: &'a PythonRequirement,
    recorder: Option<&'a CheckRecorder>,
}

impl<'a> RequirementExpander<'a> {
    pub(super) fn new(
        constraints: &'a Constraints,
        modifiers: &'a DependencyModifiers,
        env: &'a ResolverEnvironment,
        python_requirement: &'a PythonRequirement,
    ) -> Self {
        Self {
            constraints,
            modifiers,
            env,
            python_requirement,
            recorder: None,
        }
    }

    pub(super) fn with_recorder(self, recorder: &'a CheckRecorder) -> Self {
        Self {
            recorder: Some(recorder),
            ..self
        }
    }

    /// In a platform-specific resolution we evaluate markers against a concrete
    /// environment. Those evaluations aren't among the checks we record.
    pub(super) fn is_universal(&self) -> bool {
        self.env.marker_environment().is_none()
    }

    /// Does this fork make the same decisions as the fork that recorded these checks?
    ///
    /// Stop at the first disagreement. Subsequent checks may depend on an extra
    /// that this fork would never activate.
    pub(super) fn agrees_with(&self, checks: &[RequirementCheck]) -> bool {
        checks.iter().all(|check| match *check {
            RequirementCheck::RequiresPython { marker, excluded } => {
                self.excluded_by_python(marker) == excluded
            }
            RequirementCheck::Marker { marker, included } => {
                self.included_by_marker(marker) == included
            }
            RequirementCheck::Group {
                ref group,
                included,
            } => self.included_by_group(group.as_ref()) == included,
        })
    }

    fn excluded_by_python(&self, marker: MarkerTree) -> bool {
        let excluded = self.python_requirement.to_marker_tree().is_disjoint(marker);

        if let Some(recorder) = self.recorder {
            recorder.record(RequirementCheck::RequiresPython { marker, excluded });
        }

        excluded
    }

    fn included_by_marker(&self, marker: MarkerTree) -> bool {
        let included = self.env.included_by_marker(marker);

        if let Some(recorder) = self.recorder {
            recorder.record(RequirementCheck::Marker { marker, included });
        }

        included
    }

    fn included_by_group(&self, group: ConflictItemRef<'_>) -> bool {
        let included = self.env.included_by_group(group);

        if let Some(recorder) = self.recorder {
            recorder.record(RequirementCheck::Group {
                group: group.to_owned(),
                included,
            });
        }

        included
    }

    /// Expand applicable dependencies, including recursively activated extras and constraints.
    pub(super) fn expand<'data>(
        &'data self,
        dependencies: &'data [Requirement],
        context: RequirementContext<'data>,
    ) -> impl Iterator<Item = Cow<'data, Requirement>> {
        let requirements = self.requirements_for_context(dependencies, context);
        let (name, version) = match context {
            // Dependency groups can include the project itself, so they do not flatten recursive
            // dependencies.
            RequirementContext::Root | RequirementContext::Group { .. } => {
                return Either::Left(requirements);
            }
            RequirementContext::Package { name, version }
            | RequirementContext::Extra { name, version, .. } => (name, version),
        };
        if !dependencies
            .iter()
            .chain(self.modifiers.scoped_overrides_for(name, version))
            .any(|requirement| name == &requirement.name && !requirement.extras.is_empty())
        {
            // If the project doesn't define any recursive dependencies, take the fast path.
            return Either::Left(requirements);
        }

        let mut requirements = requirements.collect::<Vec<_>>();

        // Transitively process all extras that are recursively included, starting with the current
        // extra.
        let mut seen = FxHashSet::<(ExtraName, MarkerTree)>::default();
        let mut queue: VecDeque<_> = requirements
            .iter()
            .filter(|req| name == &req.name)
            .flat_map(|req| req.extras.iter().cloned().map(|extra| (extra, req.marker)))
            .collect();
        while let Some((extra, marker)) = queue.pop_front() {
            if !seen.insert((extra.clone(), marker)) {
                continue;
            }
            for requirement in self.requirements_for_context(
                dependencies,
                RequirementContext::Extra {
                    name,
                    version,
                    extra: &extra,
                },
            ) {
                let requirement = match requirement {
                    Cow::Owned(mut requirement) => {
                        requirement.marker = requirement.marker.and(marker);
                        requirement
                    }
                    Cow::Borrowed(requirement) => {
                        let mut marker = marker;
                        marker = marker.and(requirement.marker);
                        Requirement {
                            name: requirement.name.clone(),
                            extras: requirement.extras.clone(),
                            groups: requirement.groups.clone(),
                            source: requirement.source.clone(),
                            scope: requirement.scope.clone(),
                            origin: requirement.origin.clone(),
                            marker: marker.simplify_extras(slice::from_ref(&extra)),
                        }
                    }
                };
                // Filter out unreachable unsatisfiable requirements before they reach the
                // unsatisfiability check.
                let applicable_marker = requirement
                    .marker
                    .simplify_extras(slice::from_ref(&extra))
                    .simplify_not_extras_with(|candidate| candidate != &extra);
                if self.excluded_by_python(applicable_marker)
                    || !self.included_by_marker(applicable_marker)
                {
                    continue;
                }
                if name == &requirement.name {
                    // Add each transitively included extra.
                    queue.extend(
                        requirement
                            .extras
                            .iter()
                            .cloned()
                            .map(|extra| (extra, requirement.marker)),
                    );
                }

                // Retain the requirement, including any recursively reached self-constraint.
                requirements.push(Cow::Owned(requirement));
            }
        }

        // Retain any self-constraints for that extra, e.g., if `project[foo]` includes
        // `project[bar]>1.0`, as a dependency, we need to propagate `project>1.0`, in addition to
        // transitively expanding `project[bar]`.
        let mut self_constraints = vec![];
        for req in &requirements {
            if name == &req.name && !req.extras.is_empty() && !req.source.is_empty() {
                self_constraints.push(Requirement {
                    name: req.name.clone(),
                    extras: Box::new([]),
                    groups: req.groups.clone(),
                    source: req.source.clone(),
                    scope: req.scope.clone(),
                    origin: req.origin.clone(),
                    marker: req.marker,
                });
            }
        }

        // Drop all the self-requirements now that we flattened them out.
        requirements.retain(|req| name != &req.name || req.extras.is_empty());
        requirements.extend(self_constraints.into_iter().map(Cow::Owned));

        Either::Right(requirements.into_iter())
    }

    /// The set of the regular and dev dependencies, filtered by Python version,
    /// the markers of this fork and the requested extra.
    fn requirements_for_context<'data, 'parameters>(
        &'data self,
        dependencies: impl IntoIterator<Item = &'data Requirement> + 'parameters,
        context: RequirementContext<'parameters>,
    ) -> impl Iterator<Item = Cow<'data, Requirement>> + 'parameters
    where
        'data: 'parameters,
    {
        let extra = context.extra();
        self.modifiers
            .apply(context.modifier_scope(), dependencies)
            .map(move |mut requirement| {
                let marker = requirement.marker.for_dependency_extra(extra);

                if requirement.marker != marker {
                    requirement.to_mut().marker = marker;
                }

                requirement
            })
            .filter(move |requirement| self.is_requirement_applicable(requirement, extra))
            .flat_map(move |requirement| {
                iter::once(requirement.clone())
                    .chain(self.constraints_for_requirement(requirement, extra))
            })
    }

    /// Whether a requirement is applicable for the Python version, the markers of this fork and the
    /// requested extra.
    fn is_requirement_applicable(
        &self,
        requirement: &Requirement,
        extra: Option<&ExtraName>,
    ) -> bool {
        let env = self.env;
        let python_requirement = self.python_requirement;

        // If the requirement isn't relevant for the current platform, skip it.
        let extras = extra.map_or(&[][..], slice::from_ref);
        if !requirement.evaluate_markers(env.marker_environment(), extras) {
            return false;
        }
        if let Some(source_extra) = extra
            && !self.included_by_group(ConflictItemRef::from((&requirement.name, source_extra)))
        {
            return false;
        }

        // If the requirement would not be selected with any Python version
        // supported by the root, skip it.
        if self.excluded_by_python(requirement.marker) {
            trace!(
                "Skipping {requirement} because of Requires-Python: {requires_python}",
                requires_python = python_requirement.target(),
            );
            return false;
        }

        // If we're in a fork in universal mode, ignore any dependency that isn't part of
        // this fork (but will be part of another fork).
        if !self.included_by_marker(requirement.marker) {
            trace!("Skipping {requirement} because of {env}");
            return false;
        }

        true
    }

    /// The constraints applicable to the requirement, filtered by Python version, the markers of
    /// this fork and the requested extra.
    fn constraints_for_requirement<'data, 'parameters>(
        &'data self,
        requirement: Cow<'data, Requirement>,
        extra: Option<&'parameters ExtraName>,
    ) -> impl Iterator<Item = Cow<'data, Requirement>> + 'parameters
    where
        'data: 'parameters,
    {
        self.constraints
            .get(&requirement.name)
            .into_iter()
            .flatten()
            .filter_map(move |constraint| {
                let marker = requirement
                    .marker
                    .and(constraint.marker.for_constraint_extra(extra));
                if marker.is_false() {
                    trace!("Skipping {constraint} because it does not overlap {requirement}");
                    return None;
                }

                let mut constraint = Cow::Borrowed(constraint);
                if marker != constraint.marker {
                    constraint.to_mut().marker = marker;
                }
                if self.is_requirement_applicable(&constraint, extra) {
                    Some(constraint)
                } else {
                    None
                }
            })
    }
}
