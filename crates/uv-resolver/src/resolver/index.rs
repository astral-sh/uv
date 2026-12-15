use std::hash::BuildHasherDefault;
use std::sync::Arc;

use rustc_hash::FxHasher;

use uv_distribution_types::{IndexUrl, VariantsJsonContent};
use uv_normalize::PackageName;
use uv_once_map::{RegisteredEntry, RegisteredOnceMap};
use uv_resolver_types::DistributionMetadataIndex;

use crate::prioritized_distribution::RegistryVariantsJson;
use crate::resolver::provider::{MetadataUnavailable, VersionsResponse};

/// Distribution metadata and pending requests for one resolution. Input preparation,
/// lookahead and the solver all use the same registrations.
#[derive(Default)]
pub struct InMemoryIndex {
    distributions: Arc<DistributionMetadataIndex>,
}

impl InMemoryIndex {
    /// Returns a reference to the distribution metadata map.
    pub fn distributions(&self) -> &DistributionMetadataIndex {
        &self.distributions
    }
}

pub(crate) type ParsedVariantsJsonResponse = Result<VariantsJsonContent, MetadataUnavailable>;
pub(crate) type FxOnceMap<K, V> = RegisteredOnceMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type FxRegisteredEntry<'a, K, V> =
    RegisteredEntry<'a, K, V, BuildHasherDefault<FxHasher>>;

/// A version map depends on the target's wheel tags, Python requirement and
/// which yanked releases the manifest pins. Only the solver constructs these maps.
pub(crate) struct ResolverIndex {
    distributions: Arc<DistributionMetadataIndex>,
    variants_json: FxOnceMap<RegistryVariantsJson, Arc<ParsedVariantsJsonResponse>>,
    implicit: FxOnceMap<PackageName, Arc<VersionsResponse>>,
    explicit: FxOnceMap<(PackageName, IndexUrl), Arc<VersionsResponse>>,
}

impl ResolverIndex {
    pub(super) fn new(index: &InMemoryIndex) -> Self {
        Self {
            distributions: index.distributions.clone(),
            variants_json: FxOnceMap::default(),
            implicit: FxOnceMap::default(),
            explicit: FxOnceMap::default(),
        }
    }

    /// The package versions fetched from the implicit indexes.
    pub(crate) fn implicit(&self) -> &FxOnceMap<PackageName, Arc<VersionsResponse>> {
        &self.implicit
    }

    /// The package versions fetched from explicitly requested indexes.
    pub(crate) fn explicit(&self) -> &FxOnceMap<(PackageName, IndexUrl), Arc<VersionsResponse>> {
        &self.explicit
    }

    pub(crate) fn distributions(&self) -> &DistributionMetadataIndex {
        &self.distributions
    }

    pub(crate) fn variants_json(
        &self,
    ) -> &FxOnceMap<RegistryVariantsJson, Arc<ParsedVariantsJsonResponse>> {
        &self.variants_json
    }
}
