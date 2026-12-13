use rustc_hash::FxHashMap;

use uv_distribution_types::RequirementSource;
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::MarkerTree;
use uv_pypi_types::ConflictItem;

use crate::universal_marker::{ConflictMarker, UniversalMarker};
use crate::{DependencyMode, Manifest, ResolverEnvironment};

/// The environments in which an exact pin permits a yanked version.
#[derive(Debug, Default, Clone)]
pub struct AllowedYanks {
    versions: FxHashMap<PackageName, FxHashMap<Version, UniversalMarker>>,
}

impl AllowedYanks {
    pub fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        dependencies: DependencyMode,
    ) -> Self {
        let mut allowed_yanks = Self::default();

        // Allow yanks for any pinned input requirements.
        for (parent, requirement) in
            manifest.candidate_selection_requirements_with_parent(env, dependencies)
        {
            let RequirementSource::Registry {
                specifier,
                conflict,
                ..
            } = &requirement.source
            else {
                continue;
            };
            let [specifier] = specifier.as_ref() else {
                continue;
            };
            if !matches!(
                specifier.operator(),
                uv_pep440::Operator::Equal | uv_pep440::Operator::ExactEqual
            ) {
                continue;
            }

            // Qualify extras by their declaring package. A fork can include an extra or a
            // dependency group while excluding the project's production dependencies.
            let mut marker = requirement.marker.resolve_variants_off();
            let mut scope = requirement.scope.conflict_item();
            if let Some(parent) = parent {
                marker = marker.resolve_extras(parent.extras().iter().map(|extra| {
                    let item = ConflictItem::from((parent.package().clone(), extra.clone()));
                    (
                        extra.clone(),
                        UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(&item),
                        )
                        .combined(),
                    )
                }));
                if scope.is_none() && marker == marker.without_extras() {
                    scope = Some(ConflictItem::from(parent.package().clone()));
                }
            }
            let mut conflicts = ConflictMarker::TRUE;
            for item in scope.iter().chain(conflict) {
                conflicts = conflicts.and(ConflictMarker::from_conflict_item(item));
            }
            allowed_yanks
                .versions
                .entry(requirement.name.clone())
                .or_default()
                .entry(specifier.version().clone())
                .or_insert(UniversalMarker::FALSE)
                .or(UniversalMarker::new(marker, conflicts));
        }

        // A lockfile pin only authorizes the version in the forks where it was locked.
        for (name, preferences) in manifest.preferences.iter() {
            let versions = allowed_yanks.versions.entry(name.clone()).or_default();
            for (marker, _, version) in preferences {
                versions
                    .entry(version.clone())
                    .or_insert(UniversalMarker::FALSE)
                    .or(*marker);
            }
        }

        allowed_yanks
    }

    /// Return the pins for one package when constructing its version map.
    pub(crate) fn for_package(
        &self,
        name: &PackageName,
    ) -> impl Iterator<Item = (&Version, &UniversalMarker)> {
        self.versions.get(name).into_iter().flatten()
    }
}
