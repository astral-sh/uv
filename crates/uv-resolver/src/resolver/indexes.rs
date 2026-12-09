use crate::pubgrub::{DependencySource, PubGrubDependency};
use crate::resolver::ForkMap;
use crate::{DependencyMode, Manifest, PythonRequirement, ResolverEnvironment};
use uv_distribution_types::{IndexMetadata, RequirementSource, ResolutionRecorder};
use uv_normalize::PackageName;
use uv_pep508::MarkerTree;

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
    indexes: ForkMap<IndexMetadata>,
    recorder: Option<ResolutionRecorder>,
}

impl Indexes {
    /// Determine the set of explicit, pinned indexes in the [`Manifest`].
    pub(crate) fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        dependencies: DependencyMode,
        python_requirement: &PythonRequirement,
    ) -> Self {
        let mut indexes = ForkMap::default();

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
            indexes.add(requirement.as_ref(), index.clone());
        }

        Self {
            indexes,
            recorder: manifest.recorder.clone(),
        }
    }

    /// Returns `true` if the map contains any indexes for a package.
    pub(crate) fn contains_key(&self, name: &PackageName) -> bool {
        if let Some(recorder) = &self.recorder {
            recorder.source_policy(name);
        }
        self.indexes.contains_key(name)
    }

    /// Return the markers of scoped index pins that this dependency can inherit.
    ///
    /// A base dependency may be visited before the extra or group that pins its index.
    /// Split on these markers before recording the index, since child forks inherit it.
    pub(crate) fn fork_markers(
        &self,
        dependency: &PubGrubDependency,
        env: &ResolverEnvironment,
        python_marker: MarkerTree,
    ) -> impl Iterator<Item = MarkerTree> {
        let name = match dependency.source {
            DependencySource::Unspecified => dependency.package.name(),
            DependencySource::Url(_) | DependencySource::ExplicitIndex(_) => None,
        };
        name.into_iter()
            .flat_map(move |name| self.indexes.scoped_markers(name, env))
            .filter(move |marker| !marker.is_disjoint(python_marker))
    }

    /// Return the explicit index used for a package in the given fork.
    pub(crate) fn get(&self, name: &PackageName, env: &ResolverEnvironment) -> Vec<&IndexMetadata> {
        if let Some(recorder) = &self.recorder {
            recorder.source_policy(name);
        }
        self.indexes.get(name, env)
    }
}
