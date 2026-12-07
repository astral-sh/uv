use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

use owo_colors::OwoColorize;
use tracing::debug;
use uv_cache::Refresh;
use uv_command_support::Printer;
use uv_configuration::{Constraints, ExcludeDependency, Override, Upgrade};
use uv_dispatch::BuildDispatch;
use uv_distribution::DistributionDatabase;
use uv_distribution_types::{
    DependencyMetadata, ExtraBuildRequires, IndexLocations, Requirement, RequiresPython,
};
use uv_lock::{GroupMetadata, Lock, LockSatisfaction};
use uv_normalize::{DefaultGroups, GroupName, PackageName};
use uv_preview::{Preview, PreviewFeature};
use uv_pypi_types::{Conflicts, SupportedEnvironments};
use uv_python_interpreter::Interpreter;
use uv_resolver::{InMemoryIndex, Options};
use uv_types::HashStrategy;
use uv_warnings::warn_user;
use uv_workspace::{Editability, WorkspaceMember};

use crate::{LockMismatchReason, LockValidationError};

/// Whether an existing lockfile can satisfy or guide a new resolution.
#[derive(Debug)]
pub enum ValidatedLock {
    /// An existing lockfile was provided, but its contents should be ignored.
    Unusable(LockMismatchReason),
    /// An existing lockfile was provided, and the locked versions should be preferred if possible,
    /// though the forks should be ignored.
    Versions(LockMismatchReason),
    /// An existing lockfile was provided, and the locked versions and forks should be preferred if
    /// possible, even though the lockfile does not satisfy the workspace requirements.
    Preferable(LockMismatchReason),
    /// An existing lockfile was provided, and it satisfies the workspace requirements.
    Satisfies,
}

impl ValidatedLock {
    /// Validate a [`Lock`] against its requirements and resolution policy.
    pub async fn validate(
        lock: &Lock,
        install_path: &Path,
        packages: &BTreeMap<PackageName, WorkspaceMember>,
        members: &[PackageName],
        required_members: &BTreeMap<PackageName, Editability>,
        requirements: &[Requirement],
        dependency_groups: &BTreeMap<GroupName, Vec<Requirement>>,
        workspace_group_metadata: &BTreeMap<GroupName, GroupMetadata>,
        workspace_default_groups: Option<&DefaultGroups>,
        constraints: &[Requirement],
        overrides: &[Override<Requirement>],
        excludes: &[ExcludeDependency],
        build_constraints: &Constraints,
        conflicts: &Conflicts,
        environments: Option<&SupportedEnvironments>,
        required_environments: Option<&SupportedEnvironments>,
        dependency_metadata: &DependencyMetadata,
        interpreter: &Interpreter,
        requires_python: &RequiresPython,
        index_locations: &IndexLocations,
        upgrade: &Upgrade,
        refresh: Option<&Refresh>,
        options: &Options,
        hasher: &HashStrategy,
        index: &InMemoryIndex,
        database: &DistributionDatabase<'_, BuildDispatch<'_>>,
        builds: Option<(&BuildDispatch<'_>, &ExtraBuildRequires)>,
        preview: Preview,
        printer: Printer,
    ) -> Result<Self, LockValidationError> {
        // Perform checks in a deliberate order, such that the most extreme conditions are tested
        // first (i.e., every check that returns `Self::Unusable`, followed by every check that
        // returns `Self::Versions`, followed by every check that returns `Self::Preferable`, and
        // finally `Self::Satisfies`).
        if lock.resolution_mode() != options.resolution_mode {
            let _ = writeln!(
                printer.stderr(),
                "Ignoring existing lockfile due to change in resolution mode: `{}` vs. `{}`",
                lock.resolution_mode().cyan(),
                options.resolution_mode.cyan()
            );
            let reason = LockMismatchReason::ResolutionMode {
                locked: lock.resolution_mode(),
                requested: options.resolution_mode,
            };
            return Ok(Self::Unusable(reason));
        }
        if lock.fork_strategy() != options.fork_strategy {
            let _ = writeln!(
                printer.stderr(),
                "Ignoring existing lockfile due to change in fork strategy: `{}` vs. `{}`",
                lock.fork_strategy().cyan(),
                options.fork_strategy.cyan()
            );
            let reason = LockMismatchReason::ForkStrategy {
                locked: lock.fork_strategy(),
                requested: options.fork_strategy,
            };
            return Ok(Self::Unusable(reason));
        }
        if let Err(err) = lock.check_preview_features() {
            // Recompute the forks without the preview, preferring compatible locked versions.
            debug!("Regenerating lockfile: {err}");
            return Ok(Self::Versions(LockMismatchReason::Refresh));
        }
        // Stored cutoffs can belong to packages considered during backtracking. New cutoffs for
        // packages outside the lock take effect when another change triggers resolution.
        let exclude_newer = lock.filter_exclude_newer(options.exclude_newer.clone());
        let exclude_newer_change = lock
            .exclude_newer()
            .compare(&exclude_newer, index_locations);
        if let Some(change) = &exclude_newer_change {
            let _ = writeln!(
                printer.stderr(),
                "Resolving despite existing lockfile: {change}",
            );
        }

        if upgrade.is_all() {
            // If the user specified `--upgrade`, then we can't use the existing lockfile.
            //
            // If the user is upgrading a subset of packages, we handle it below, after some checks
            // regarding fork markers. In particular, we'd like to return `Preferable` here, but we
            // shouldn't if the fork markers cannot be reused.
            debug!("Ignoring existing lockfile due to `--upgrade`");
            return Ok(Self::Unusable(LockMismatchReason::Upgrade));
        }

        // NOTE: It's important that this appears before any possible path that
        // returns `Self::Preferable`. In particular, if our fork markers are
        // bunk, then we shouldn't return a result that indicates we should try
        // to re-use the existing fork markers.
        if let Err((fork_markers_union, environments_union)) = lock.check_marker_coverage() {
            warn_user!(
                "Resolving despite existing lockfile due to fork markers not covering the supported environments: `{}` vs `{}`",
                fork_markers_union
                    .try_to_string()
                    .unwrap_or("true".to_string()),
                environments_union
                    .try_to_string()
                    .unwrap_or("true".to_string()),
            );
            return Ok(Self::Versions(LockMismatchReason::ForkEnvironmentCoverage));
        }

        // NOTE: Similarly as above, this should also appear before any
        // possible code path that can return `Self::Preferable`.
        if let Err((fork_markers_union, requires_python_marker)) =
            lock.requires_python_coverage(requires_python)
        {
            warn_user!(
                "Resolving despite existing lockfile due to fork markers being disjoint with `requires-python`: `{}` vs `{}`",
                fork_markers_union
                    .try_to_string()
                    .unwrap_or("true".to_string()),
                requires_python_marker
                    .try_to_string()
                    .unwrap_or("true".to_string()),
            );
            return Ok(Self::Versions(LockMismatchReason::ForkPythonCoverage));
        }

        // If the set of supported environments has changed, we have to perform a clean resolution.
        let expected = lock.simplified_supported_environments();
        let actual = environments
            .map(SupportedEnvironments::as_markers)
            .unwrap_or_default()
            .iter()
            .copied()
            .map(|marker| lock.simplify_environment(marker))
            .collect::<Vec<_>>();
        if expected != actual {
            debug!(
                "Resolving despite existing lockfile due to change in supported environments: `{:?}` vs. `{:?}`",
                expected, actual
            );
            return Ok(Self::Versions(LockMismatchReason::SupportedEnvironments));
        }

        // If the set of required platforms has changed, we have to perform a clean resolution.
        let expected = lock.simplified_required_environments();
        let actual = required_environments
            .map(SupportedEnvironments::as_markers)
            .unwrap_or_default()
            .iter()
            .copied()
            .map(|marker| lock.simplify_environment(marker))
            .collect::<Vec<_>>();
        if expected != actual {
            debug!(
                "Resolving despite existing lockfile due to change in supported environments: `{:?}` vs. `{:?}`",
                expected, actual
            );
            return Ok(Self::Versions(LockMismatchReason::RequiredEnvironments));
        }

        // Different libc requirements can change which versions cover the required platforms.
        if lock.minimum_libc_version() != options.minimum_libc_version {
            debug!(
                "Resolving despite existing lockfile due to change in minimum libc version: {:?} vs. {:?}",
                lock.minimum_libc_version(),
                options.minimum_libc_version,
            );
            return Ok(Self::Versions(LockMismatchReason::MinimumLibcVersion));
        }

        // Older lockfiles list inferred conflicts in hash table iteration order. Only changes
        // to the conflicts themselves require a clean resolution.
        if conflicts.iter().collect::<BTreeSet<_>>()
            != lock.conflicts().iter().collect::<BTreeSet<_>>()
        {
            debug!(
                "Resolving despite existing lockfile due to change in conflicting groups: `{:?}` vs. `{:?}`",
                conflicts,
                lock.conflicts(),
            );
            return Ok(Self::Versions(LockMismatchReason::Conflicts));
        }

        // If the Requires-Python bound has changed, we have to perform a clean resolution, since
        // the set of `resolution-markers` may no longer cover the entire supported Python range.
        if lock.requires_python().range() != requires_python.range() {
            debug!(
                "Resolving despite existing lockfile due to change in Python requirement: `{}` vs. `{}`",
                lock.requires_python(),
                requires_python,
            );
            let reason = LockMismatchReason::RequiresPython {
                locked: lock.requires_python().clone(),
                requested: requires_python.clone(),
            };
            return if lock.fork_markers().is_empty() {
                Ok(Self::Preferable(reason))
            } else {
                Ok(Self::Versions(reason))
            };
        }

        if let Some(change) = exclude_newer_change {
            return Ok(Self::Preferable(LockMismatchReason::ExcludeNewer(change)));
        }

        // If the pre-release mode has changed, we have to re-resolve, but can retain the existing
        // versions and forks.
        if lock.prerelease() != &options.prerelease {
            if lock.prerelease_mode() != options.prerelease.global {
                let _ = writeln!(
                    printer.stderr(),
                    "Resolving despite existing lockfile due to change in pre-release mode: `{}` vs. `{}`",
                    lock.prerelease_mode().cyan(),
                    options.prerelease.global.cyan()
                );
            } else {
                debug!(
                    "Resolving despite existing lockfile due to change in package-specific pre-release modes"
                );
            }
            return Ok(Self::Preferable(LockMismatchReason::Prerelease));
        }

        // If the user specified `--upgrade-package` or `--upgrade-group`, then at best we can
        // prefer some of the existing versions.
        if !(upgrade.is_none() || upgrade.is_all()) {
            debug!(
                "Resolving despite existing lockfile due to `--upgrade-package` or `--upgrade-group`"
            );
            return Ok(Self::Preferable(LockMismatchReason::Upgrade));
        }

        if !lock.satisfies_hash_algorithms(install_path, index_locations)? {
            debug!("Resolving despite existing lockfile due to mismatched hash algorithm");
            return Ok(Self::Preferable(LockMismatchReason::HashAlgorithms));
        }

        // If the user specified `--refresh`, then we have to re-resolve.
        if matches!(refresh, Some(Refresh::All(..) | Refresh::Packages(..))) {
            debug!("Resolving despite existing lockfile due to `--refresh`");
            return Ok(Self::Preferable(LockMismatchReason::Refresh));
        }

        // Only check locked registries against the configured sources if the user specified any.
        // Otherwise, reuse the locked distributions even if a fresh resolution would use PyPI.
        let indexes = index_locations
            .has_configured_sources()
            .then_some(index_locations);

        let build_indexes = if let Some((dispatch, extra)) = builds {
            let Some(indexes) =
                crate::build::validated_build_indexes(lock, install_path, dispatch, extra)
                    .await
                    .map_err(LockValidationError::BuildInputs)?
            else {
                return Ok(Self::Preferable(LockMismatchReason::BuildDependencies));
            };
            indexes
        } else {
            Vec::new()
        };

        // Determine whether the lockfile satisfies the workspace requirements.
        match Box::pin(lock.satisfies(
            install_path,
            packages,
            members,
            required_members,
            requirements,
            constraints,
            overrides,
            excludes,
            build_constraints,
            dependency_groups,
            workspace_group_metadata,
            workspace_default_groups,
            dependency_metadata,
            indexes,
            &build_indexes,
            interpreter.tags()?,
            interpreter.markers(),
            &options.build_options,
            hasher,
            index.distributions(),
            database,
            preview.is_enabled(PreviewFeature::LockWithoutMetadata),
        ))
        .await?
        {
            LockSatisfaction::Satisfied => {
                debug!("Existing `uv.lock` satisfies workspace requirements");
                lock.validate_dynamic_version_scopes(
                    preview.is_enabled(PreviewFeature::RejectDynamicVersionExact),
                )?;
                Ok(Self::Satisfies)
            }
            LockSatisfaction::Mismatch(mismatch) => {
                debug!("Resolving despite existing lockfile: {mismatch}");
                Ok(Self::Preferable(LockMismatchReason::Satisfaction(
                    Box::new(mismatch),
                )))
            }
        }
    }

    /// Return whether the existing lock satisfies the current inputs.
    #[must_use]
    pub fn is_satisfied(&self) -> bool {
        matches!(self, Self::Satisfies)
    }

    /// Return whether the existing lock can provide version preferences.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        !matches!(self, Self::Unusable(..))
    }

    /// Return whether the existing lock can provide fork preferences.
    #[must_use]
    pub(crate) fn can_reuse_forks(&self) -> bool {
        match self {
            Self::Satisfies | Self::Preferable(_) => true,
            Self::Versions(_) | Self::Unusable(_) => false,
        }
    }

    /// Explain why an otherwise readable lockfile could not be used unchanged.
    pub(crate) fn into_mismatch(self) -> Option<LockMismatchReason> {
        match self {
            Self::Unusable(reason) | Self::Preferable(reason) | Self::Versions(reason) => {
                Some(reason)
            }
            Self::Satisfies => None,
        }
    }
}
