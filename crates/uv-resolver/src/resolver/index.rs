use std::hash::BuildHasherDefault;
use std::sync::Arc;

use papaya::HashMap;
use rustc_hash::FxHasher;
use tokio::sync::OnceCell;

use uv_client::MetadataFormat;
use uv_distribution_types::{IndexMetadata, IndexUrl, VariantsJsonContent};
use uv_normalize::PackageName;
use uv_once_map::{RegisteredEntry, RegisteredOnceMap};
use uv_resolver_types::DistributionMetadataIndex;

use crate::prioritized_distribution::RegistryVariantsJson;
use crate::resolver::provider::{MetadataUnavailable, VersionsResponse};

/// Metadata shared by resolvers using the same registry configuration.
#[derive(Default, Clone)]
pub struct InMemoryIndex {
    pub(super) registry: Arc<RegistryIndex>,
    metadata: Arc<DistributionIndex>,
}

type PackageListings = Vec<(IndexUrl, MetadataFormat)>;

/// Package listings before applying the resolver's selection policies.
#[derive(Default)]
pub(super) struct RegistryIndex {
    listings: HashMap<(PackageName, Option<IndexMetadata>), Arc<OnceCell<PackageListings>>>,
}

impl RegistryIndex {
    /// Concurrent resolvers can wait for the same request. If the request fails or is
    /// cancelled, the next caller can initialize the cell.
    pub(super) fn entry(
        &self,
        name: &PackageName,
        index: Option<&IndexMetadata>,
    ) -> Arc<OnceCell<PackageListings>> {
        self.listings
            .pin()
            .get_or_insert_with((name.clone(), index.cloned()), Arc::default)
            .clone()
    }
}

#[derive(Default)]
struct DistributionIndex {
    /// A map from a concrete distribution to its metadata.
    distributions: DistributionMetadataIndex,

    /// A map from an index variant metadata file to its parsed contents.
    variants_json: FxOnceMap<RegistryVariantsJson, Arc<ParsedVariantsJsonResponse>>,
}

pub(crate) type ParsedVariantsJsonResponse = Result<VariantsJsonContent, MetadataUnavailable>;
pub(crate) type FxOnceMap<K, V> = RegisteredOnceMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type FxRegisteredEntry<'a, K, V> =
    RegisteredEntry<'a, K, V, BuildHasherDefault<FxHasher>>;

impl InMemoryIndex {
    /// Reuse registry listings while fetching distribution metadata under a new hash policy.
    #[must_use]
    pub fn with_fresh_metadata(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            metadata: Arc::default(),
        }
    }

    /// Returns a reference to the distribution metadata map.
    pub fn distributions(&self) -> &DistributionMetadataIndex {
        &self.metadata.distributions
    }

    /// Return exclusive access to distribution metadata when no cloned index can use it.
    pub fn distributions_mut(&mut self) -> Option<&mut DistributionMetadataIndex> {
        Arc::get_mut(&mut self.metadata).map(|index| &mut index.distributions)
    }
}

/// The in-memory index for a single resolver.
///
/// A [`VersionsResponse`] depends on the target's wheel tags, Python requirement, and
/// which yanked releases the manifest pins. Each resolver owns its version maps
/// even when it shares an [`InMemoryIndex`] with another resolver.
pub(crate) struct ResolverIndex {
    metadata: Arc<DistributionIndex>,
    implicit: FxOnceMap<PackageName, Arc<VersionsResponse>>,
    explicit: FxOnceMap<(PackageName, IndexUrl), Arc<VersionsResponse>>,
}

impl ResolverIndex {
    pub(super) fn new(index: &InMemoryIndex) -> Self {
        Self {
            metadata: index.metadata.clone(),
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
        &self.metadata.distributions
    }

    pub(crate) fn variants_json(
        &self,
    ) -> &FxOnceMap<RegistryVariantsJson, Arc<ParsedVariantsJsonResponse>> {
        &self.metadata.variants_json
    }
}
