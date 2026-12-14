use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use uv_distribution_types::{Requirement, ResolutionRecorder};
use uv_normalize::PackageName;
use uv_pep440::{Operator, Version};

use crate::{DependencyMode, Manifest, ResolverEnvironment};

/// A set of package versions that are permitted, even if they're marked as yanked by the
/// relevant index.
#[derive(Debug, Default, Clone)]
pub struct AllowedYanks {
    versions: Arc<FxHashMap<PackageName, FxHashSet<Version>>>,
    recorder: Option<ResolutionRecorder>,
}

impl AllowedYanks {
    /// Return the version this requirement permits even if it is yanked.
    pub fn pinned_version(requirement: &Requirement) -> Option<&Version> {
        let [specifier] = requirement.source.version_specifiers()?.as_ref() else {
            return None;
        };
        matches!(specifier.operator(), Operator::Equal | Operator::ExactEqual)
            .then(|| specifier.version())
    }

    pub fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        dependencies: DependencyMode,
    ) -> Self {
        let mut allowed_yanks = FxHashMap::<PackageName, FxHashSet<Version>>::default();

        // Allow yanks for any pinned input requirements.
        for requirement in manifest.candidate_selection_requirements(env, dependencies) {
            if let Some(version) = Self::pinned_version(&requirement) {
                allowed_yanks
                    .entry(requirement.name.clone())
                    .or_default()
                    .insert(version.clone());
            }
        }

        // Allow yanks for any packages that are already pinned in the lockfile.
        for (name, preferences) in manifest.preferences.iter() {
            allowed_yanks
                .entry(name.clone())
                .or_default()
                .extend(preferences.map(|(.., version)| version.clone()));
        }

        Self {
            versions: Arc::new(allowed_yanks),
            recorder: manifest.recorder.clone(),
        }
    }

    /// Returns `true` if the package-version is allowed, even if it's marked as yanked.
    pub(crate) fn contains(&self, package_name: &PackageName, version: &Version) -> bool {
        if let Some(recorder) = &self.recorder {
            recorder.candidate_policy(package_name);
        }
        self.versions
            .get(package_name)
            .is_some_and(|versions| versions.contains(version))
    }
}
