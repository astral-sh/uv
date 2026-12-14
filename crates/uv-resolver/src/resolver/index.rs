use std::hash::BuildHasherDefault;
use std::sync::Arc;

use rustc_hash::FxHasher;
use uv_distribution_types::{IndexUrl, VariantsJsonContent};
use uv_normalize::PackageName;
use uv_once_map::{RegisteredEntry, RegisteredOnceMap};
use uv_resolver_types::DistributionMetadataIndex;

use crate::prioritized_distribution::RegistryVariantsJson;
use crate::resolver::provider::{MetadataUnavailable, VersionsResponse};

/// An in-memory cache of metadata for concrete distributions and variant files.
#[derive(Default, Clone)]
pub struct InMemoryIndex(Arc<SharedInMemoryIndex>);

#[derive(Default)]
struct SharedInMemoryIndex {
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
    /// Returns a reference to the distribution metadata map.
    pub fn distributions(&self) -> &DistributionMetadataIndex {
        &self.0.distributions
    }

    /// Return exclusive access to distribution metadata when no cloned index can use it.
    pub fn distributions_mut(&mut self) -> Option<&mut DistributionMetadataIndex> {
        Arc::get_mut(&mut self.0).map(|index| &mut index.distributions)
    }
}

/// The in-memory index for a single resolver.
///
/// A [`VersionsResponse`] depends on the target's wheel tags, Python requirement, and
/// which yanked releases the manifest pins. Each resolver owns its version maps
/// even when it shares an [`InMemoryIndex`] with another resolver.
pub(crate) struct ResolverIndex {
    metadata: InMemoryIndex,
    implicit: FxOnceMap<PackageName, Arc<VersionsResponse>>,
    explicit: FxOnceMap<(PackageName, IndexUrl), Arc<VersionsResponse>>,
}

impl ResolverIndex {
    pub(super) fn new(metadata: InMemoryIndex) -> Self {
        Self {
            metadata,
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
        self.metadata.distributions()
    }

    pub(crate) fn variants_json(
        &self,
    ) -> &FxOnceMap<RegistryVariantsJson, Arc<ParsedVariantsJsonResponse>> {
        &self.metadata.0.variants_json
    }
}
