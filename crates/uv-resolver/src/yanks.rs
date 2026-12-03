use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use uv_distribution_filename::DistFilename;
use uv_distribution_types::{
    IndexEntryFilename, RequirementSource, ResolutionRecorder, VerbatimFile,
};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_preview::PreviewFeature;
use uv_pypi_types::Yanked;

use crate::{DependencyMode, Manifest, ResolverEnvironment};

/// A set of package versions that are permitted, even if they're marked as yanked by the
/// relevant index.
#[derive(Debug, Default, Clone)]
pub struct AllowedYanks {
    versions: Arc<FxHashMap<PackageName, FxHashSet<Version>>>,
    recorder: Option<ResolutionRecorder>,
}

impl AllowedYanks {
    pub fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        dependencies: DependencyMode,
    ) -> Self {
        let mut allowed_yanks = FxHashMap::<PackageName, FxHashSet<Version>>::default();

        // Allow yanks for any pinned input requirements.
        for requirement in manifest.candidate_selection_requirements(env, dependencies) {
            let RequirementSource::Registry { specifier, .. } = &requirement.source else {
                continue;
            };
            let [specifier] = specifier.as_ref() else {
                continue;
            };
            if matches!(
                specifier.operator(),
                uv_pep440::Operator::Equal | uv_pep440::Operator::ExactEqual
            ) {
                allowed_yanks
                    .entry(requirement.name.clone())
                    .or_default()
                    .insert(specifier.version().clone());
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

    /// Whether a yanked variant must be omitted from a universal lock.
    ///
    /// With `--no-binary`, wheel compatibility can be decided before checking for yanks, but
    /// the lock still records wheels. Filter out disallowed variants first because sync
    /// cannot recover yank status from the lock.
    pub(crate) fn excludes_variant(
        &self,
        filename: &IndexEntryFilename,
        file: &VerbatimFile,
    ) -> bool {
        let IndexEntryFilename::DistFilename(DistFilename::WheelFilename(wheel)) = filename else {
            return false;
        };
        wheel.variant().is_some()
            && file.yanked.as_deref().is_some_and(Yanked::is_yanked)
            && uv_preview::is_enabled(PreviewFeature::WheelVariants)
            && !self.contains(&wheel.name, &wheel.version)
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
