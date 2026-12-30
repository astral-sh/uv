use std::collections::BTreeSet;

use crate::resolver::ForkMap;
use crate::{DependencyMode, Manifest, PythonRequirement, ResolverEnvironment};
use uv_distribution_types::{IndexMetadata, RequirementSource, ResolutionRecorder};
use uv_normalize::PackageName;
use uv_pep508::MarkerTree;
use uv_pypi_types::ConflictItem;

/// A map of package names to their explicit index.
///
/// For example, given:
/// ```toml
/// [[tool.uv.index]]
/// name = "pytorch"
/// url = "https://download.pytorch.org/whl/cu130"
///
/// [tool.uv.sources]
/// torch = { index = "pytorch" }
/// ```
///
/// [`Indexes`] would contain a single entry mapping `torch` to `https://download.pytorch.org/whl/cu130`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Indexes {
    pins: ForkMap<IndexMetadata>,
    recorder: Option<ResolutionRecorder>,
    /// Each index pin's marker paired with the unpinned requirement it can affect.
    pub(super) fork_markers: BTreeSet<(MarkerTree, MarkerTree)>,
}

impl Indexes {
    /// Determine the set of explicit, pinned indexes in the [`Manifest`].
    pub(crate) fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        dependencies: DependencyMode,
        python_requirement: &PythonRequirement,
    ) -> Self {
        let mut pins = ForkMap::default();

        for requirement in manifest.requirements(env, dependencies) {
            let RequirementSource::Registry {
                index: Some(index), ..
            } = &requirement.source
            else {
                continue;
            };
            if env.marker_environment().is_none()
                && requirement
                    .marker
                    .is_disjoint(python_requirement.to_marker_tree())
            {
                continue;
            }
            pins.add(requirement.as_ref(), index.clone());
        }

        // Collect how different non-index-pinned requirements will be affected by forking.
        let mut fork_markers = BTreeSet::new();
        // Limit index forks to workspace locks so `uv pip compile --universal`
        // doesn't lose hashes when it merges the same package version from
        // different indexes into one `requirements.txt` entry.
        if env.marker_environment().is_none() && manifest.workspace_members.is_some() {
            // Use the project's Python bounds to check whether the unpinned
            // requirement applies on both sides of the pin. `to_marker_tree`
            // ignores gaps, so a pin for 3.14 alone can still trigger a fork
            // under `>=3.13, !=3.14.*`.
            let python = python_requirement.to_marker_tree();

            // A constraint alone doesn't request a package.
            for requirement in manifest.user_requirements(env, dependencies) {
                let RequirementSource::Registry { index: None, .. } = &requirement.source else {
                    continue;
                };
                let requested = requirement.marker.without_extras().and(python);
                for (marker, _) in pins.matching_entries(&requirement.name, env) {
                    fork_markers.insert((marker.without_extras(), requested));
                }
            }
        }

        Self {
            pins,
            fork_markers,
            recorder: manifest.recorder.clone(),
        }
    }

    /// Returns `true` if the map contains any indexes for a package.
    pub(crate) fn contains_key(&self, name: &PackageName) -> bool {
        if let Some(recorder) = &self.recorder {
            recorder.source_policy(name);
        }
        self.pins.contains_key(name)
    }

    /// Return the explicit index used for a package in the given fork.
    pub(crate) fn get(&self, name: &PackageName, env: &ResolverEnvironment) -> Vec<&IndexMetadata> {
        if let Some(recorder) = &self.recorder {
            recorder.source_policy(name);
        }
        self.pins.get(name, env)
    }

    /// Returns all conflict items referenced as explicit fork selectors on pinned indexes.
    pub(crate) fn conflict_selectors(&self) -> impl Iterator<Item = &ConflictItem> {
        self.pins.conflict_selectors()
    }
}
