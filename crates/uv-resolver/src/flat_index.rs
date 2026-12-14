use std::collections::BTreeMap;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tracing::instrument;

use uv_cache::Cache;
use uv_client::{
    FlatIndexClient, FlatIndexEntries, FlatIndexError, FlatIndexPackage, RegistryClient,
};
use uv_configuration::BuildOptions;
use uv_distribution_filename::{DistFilename, SourceDistFilename, WheelFilename};
use uv_distribution_types::{
    Index, IndexEntryFilename, IndexLocations, IndexUrl, MinimumLibcVersion, RegistryBuiltWheel,
    RegistrySourceDist, VerbatimFile,
};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_platform_tags::{IncompatibleTag, TagCompatibility, Tags};
use uv_preview::PreviewFeature;
use uv_pypi_types::HashDigest;
use uv_types::HashStrategy;

use crate::prioritized_distribution::{
    HashComparison, IncompatibleSource, IncompatibleWheel, PrioritizedDist, RegistryVariantsJson,
    SourceDistCompatibility, WheelCompatibility,
};

/// Unfiltered entries from `--find-links`, indexed by [`PackageName`].
#[derive(Debug, Clone, Default)]
pub struct FlatIndex {
    /// Entries are ranked using each resolver's platform and hash policies when requested.
    index: FxHashMap<PackageName, Arc<FlatIndexPackage>>,
    /// Whether any `--find-links` entries could not be resolved due to a lack of network
    /// connectivity.
    offline: bool,
}

impl FlatIndex {
    /// Load the `--find-links` entries from the configured indexes.
    pub async fn load(
        client: &RegistryClient,
        cache: &Cache,
        index_locations: &IndexLocations,
    ) -> Result<Self, FlatIndexError> {
        let client = FlatIndexClient::new(client.cached_client(), client.connectivity(), cache);
        let entries = client
            .fetch_all(index_locations.flat_indexes().map(Index::url))
            .await?;
        Ok(Self::from_entries(entries))
    }

    /// Collect all files from a `--find-links` target into a [`FlatIndex`].
    #[instrument(skip_all)]
    fn from_entries(entries: FlatIndexEntries) -> Self {
        let (index, offline) = entries.into_packages();
        Self { index, offline }
    }

    /// Get the unfiltered entries for the given package name.
    pub(crate) fn get(&self, package_name: &PackageName) -> Option<&Arc<FlatIndexPackage>> {
        self.index.get(package_name)
    }

    /// Whether any `--find-links` entries could not be resolved due to a lack of network
    /// connectivity.
    pub(crate) fn offline(&self) -> bool {
        self.offline
    }
}

/// A set of [`PrioritizedDist`] from a `--find-links` entry for a single package, indexed
/// by [`Version`].
#[derive(Debug, Clone, Default)]
pub struct FlatDistributions(BTreeMap<Version, PrioritizedDist>);

/// The current resolver's policy for ranking a package's flat-index files.
#[derive(Debug)]
pub(crate) struct FlatVersions {
    package: Arc<FlatIndexPackage>,
    tags: Option<Tags>,
    hasher: HashStrategy,
    no_binary: bool,
    no_build: bool,
    minimum_libc_version: Option<MinimumLibcVersion>,
}

impl FlatVersions {
    pub(crate) fn new(
        package: Arc<FlatIndexPackage>,
        name: &PackageName,
        tags: Option<Tags>,
        hasher: HashStrategy,
        build_options: &BuildOptions,
        minimum_libc_version: Option<MinimumLibcVersion>,
    ) -> Self {
        Self {
            package,
            tags,
            hasher,
            no_binary: build_options.no_binary_package(name),
            no_build: build_options.no_build_package(name),
            minimum_libc_version,
        }
    }

    pub(crate) fn versions(&self) -> impl ExactSizeIterator<Item = &Version> {
        self.package.versions()
    }

    /// Rank only the files of the selected version.
    pub(crate) fn prioritize(&self, version: &Version) -> PrioritizedDist {
        let mut dist = PrioritizedDist::default();
        for entry in self.package.files(version) {
            let (filename, file, index) = entry.clone().into_parts();
            match filename {
                IndexEntryFilename::DistFilename(filename) => {
                    self.add_file(&mut dist, file, filename, index);
                }
                IndexEntryFilename::VariantJson(filename) => {
                    dist.insert_variants_json(RegistryVariantsJson {
                        filename,
                        file,
                        index,
                    });
                }
            }
        }
        dist
    }

    fn add_file(
        &self,
        priority_dist: &mut PrioritizedDist,
        file: VerbatimFile,
        filename: DistFilename,
        index: IndexUrl,
    ) {
        let file = file.assume_canonical();

        // No `requires-python` here: for source distributions, we don't have that information;
        // for wheels, we read it lazily only when selected.
        match filename {
            DistFilename::WheelFilename(filename) => {
                let compatibility = self.wheel_compatibility(&filename, file.hashes.as_slice());
                let dist = RegistryBuiltWheel {
                    filename,
                    file: Box::new(file),
                    index,
                    size_is_authoritative: false,
                };
                priority_dist.insert_built(dist, vec![], compatibility, self.minimum_libc_version);
            }
            DistFilename::SourceDistFilename(filename) => {
                let compatibility =
                    self.source_dist_compatibility(&filename, file.hashes.as_slice());
                let dist = RegistrySourceDist {
                    name: filename.name,
                    version: filename.version,
                    ext: filename.extension,
                    file: Box::new(file),
                    index,
                    wheels: vec![],
                    size_is_authoritative: false,
                };
                priority_dist.insert_source(dist, vec![], compatibility);
            }
        }
    }

    fn source_dist_compatibility(
        &self,
        filename: &SourceDistFilename,
        hashes: &[HashDigest],
    ) -> SourceDistCompatibility {
        // Check if source distributions are allowed for this package.
        if self.no_build {
            return SourceDistCompatibility::Incompatible(IncompatibleSource::NoBuild);
        }

        // Check if the filename is PEP 625-compliant.
        // TODO: Strengthen this check more; right now we allow `.zip`
        // (which is not compliant) and we don't strictly
        // enforce the formatting rules for the name or version.
        if !filename.extension.is_pep625_compliant() {
            return SourceDistCompatibility::Incompatible(IncompatibleSource::NotPep625Filename);
        }

        let hash = HashComparison::compare(
            self.hasher
                .hashes_for_package(&filename.name, &filename.version),
            hashes,
        );

        SourceDistCompatibility::Compatible(hash)
    }

    fn wheel_compatibility(
        &self,
        filename: &WheelFilename,
        hashes: &[HashDigest],
    ) -> WheelCompatibility {
        if filename.variant().is_some() && !uv_preview::is_enabled(PreviewFeature::WheelVariants) {
            return WheelCompatibility::Incompatible(IncompatibleWheel::Tag(
                IncompatibleTag::Variant,
            ));
        }
        // Check if binaries are allowed for this package.
        if self.no_binary {
            return WheelCompatibility::Incompatible(IncompatibleWheel::NoBinary);
        }

        // Determine a compatibility for the wheel based on tags.
        let priority = match &self.tags {
            Some(tags) => match filename.tag_compatibility(tags) {
                TagCompatibility::Incompatible(tag) => {
                    return WheelCompatibility::Incompatible(IncompatibleWheel::Tag(tag));
                }
                TagCompatibility::Compatible(priority) => Some(priority),
            },
            None => None,
        };

        let hash = HashComparison::compare(
            self.hasher
                .hashes_for_package(&filename.name, &filename.version),
            hashes,
        );

        WheelCompatibility::from_tag_priority(filename, hash, priority)
    }
}

impl IntoIterator for FlatDistributions {
    type Item = (Version, PrioritizedDist);
    type IntoIter = std::collections::btree_map::IntoIter<Version, PrioritizedDist>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl From<FlatDistributions> for BTreeMap<Version, PrioritizedDist> {
    fn from(distributions: FlatDistributions) -> Self {
        distributions.0
    }
}

impl From<BTreeMap<Version, PrioritizedDist>> for FlatDistributions {
    fn from(distributions: BTreeMap<Version, PrioritizedDist>) -> Self {
        Self(distributions)
    }
}
