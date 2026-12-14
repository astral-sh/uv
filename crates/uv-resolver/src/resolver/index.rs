use std::hash::BuildHasherDefault;
use std::sync::Arc;

use papaya::HashMap;
use rustc_hash::FxHasher;
use tokio::sync::{Mutex, OwnedMutexGuard};

use uv_distribution::{DistributionDatabase, Metadata};
use uv_distribution_types::{
    ArchiveHashOptions, BuildableSource, Dist, DistributionId, Identifier, IndexUrl,
    VariantsJsonContent,
};
use uv_normalize::PackageName;
use uv_once_map::{RegisteredEntry, RegisteredOnceMap};
use uv_resolver_types::DistributionMetadataIndex;
use uv_types::BuildContext;

use crate::prioritized_distribution::RegistryVariantsJson;
use crate::resolver::provider::{
    MetadataResponse, MetadataUnavailable, VersionsResponse, WheelMetadataResult,
};

/// Distribution metadata shared during resolution and lockfile validation.
#[derive(Default, Clone)]
pub struct InMemoryIndex {
    metadata: Arc<DistributionIndex>,
}

#[derive(Default)]
struct DistributionIndex {
    /// Completed metadata available to other resolvers using the same build configuration.
    distributions: DistributionMetadataIndex,
    wheel_locks: HashMap<DistributionId, Arc<Mutex<()>>>,
}

pub(crate) type ParsedVariantsJsonResponse = Result<VariantsJsonContent, MetadataUnavailable>;
pub(crate) type FxOnceMap<K, V> = RegisteredOnceMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type FxRegisteredEntry<'a, K, V> =
    RegisteredEntry<'a, K, V, BuildHasherDefault<FxHasher>>;

impl InMemoryIndex {
    /// Returns a reference to the distribution metadata map.
    pub fn distributions(&self) -> &DistributionMetadataIndex {
        &self.metadata.distributions
    }

    /// Return exclusive access to distribution metadata when no cloned index can use it.
    pub fn distributions_mut(&mut self) -> Option<&mut DistributionMetadataIndex> {
        Arc::get_mut(&mut self.metadata).map(|index| &mut index.distributions)
    }

    /// Fetch metadata for a named requirement during input preparation.
    pub async fn get_or_build_wheel_metadata<T>(
        &self,
        dist: &Dist,
        hashes: ArchiveHashOptions<'_>,
        database: &DistributionDatabase<'_, impl BuildContext>,
        extract: impl FnOnce(&Metadata) -> T,
    ) -> Result<T, uv_distribution::Error> {
        let id = dist.distribution_id();
        let _guard = self.lock_wheel(dist, &id).await;
        if let Some(response) = self.distributions().get(&id)
            && let MetadataResponse::Found(archive) = response.as_ref()
            && archive.can_reuse(dist, &hashes)
        {
            return Ok(extract(&archive.metadata));
        }

        let archive = database.get_or_build_wheel_metadata(dist, hashes).await?;
        let result = extract(&archive.metadata);
        self.distributions()
            .done(id, Arc::new(MetadataResponse::Found(archive)));
        Ok(result)
    }

    /// Fetch metadata for a source whose name is still unknown.
    pub async fn build_wheel_metadata<T>(
        &self,
        source: &BuildableSource<'_>,
        hashes: ArchiveHashOptions<'_>,
        database: &DistributionDatabase<'_, impl BuildContext>,
        extract: impl FnOnce(&Metadata) -> T,
    ) -> Result<T, uv_distribution::Error> {
        let id = source.distribution_id();
        if let Some(response) = self.distributions().get(&id)
            && let MetadataResponse::Found(archive) = response.as_ref()
            && archive.can_reuse_source(source, &hashes)
        {
            return Ok(extract(&archive.metadata));
        }

        let archive = database.build_wheel_metadata(source, hashes).await?;
        let result = extract(&archive.metadata);
        self.distributions()
            .done(id, Arc::new(MetadataResponse::Found(archive)));
        Ok(result)
    }

    /// Serialize concurrent requests for the same wheel. The distribution database
    /// already locks sources, which may recursively resolve their build requirements.
    async fn lock_wheel(&self, dist: &Dist, id: &DistributionId) -> Option<OwnedMutexGuard<()>> {
        let Dist::Built(_) = dist else {
            return None;
        };
        let lock = self
            .metadata
            .wheel_locks
            .pin()
            .get_or_insert_with(id.clone(), Arc::default)
            .clone();
        Some(lock.lock_owned().await)
    }

    /// Share successful responses across lookahead and resolution. Each caller checks
    /// its own hash requirements, including hashes discovered during lookahead.
    pub(super) async fn get_or_fetch_metadata(
        &self,
        dist: &Dist,
        hashes: &ArchiveHashOptions<'_>,
        fetch: impl AsyncFnOnce() -> WheelMetadataResult,
    ) -> Result<Arc<MetadataResponse>, uv_distribution::Error> {
        let id = dist.distribution_id();
        let _guard = self.lock_wheel(dist, &id).await;
        if let Some(response) = self.distributions().get(&id)
            && let MetadataResponse::Found(archive) = response.as_ref()
            && archive.can_reuse(dist, hashes)
        {
            return Ok(response);
        }

        let response = Arc::new(fetch().await?);
        if let MetadataResponse::Found(_) = response.as_ref() {
            self.distributions().done(id, response.clone());
        }
        Ok(response)
    }
}

/// The in-memory index for a single resolver.
///
/// A [`VersionsResponse`] depends on the target's wheel tags, Python requirement, and
/// which yanked releases the manifest pins. Each resolver owns its version maps
/// even when it shares an [`InMemoryIndex`] with another resolver.
pub(crate) struct ResolverIndex {
    pub(super) shared: InMemoryIndex,
    // Only this resolver's fetcher can complete these registrations. Cancelled requests
    // and failures must never leave another resolver waiting on a previous fetcher.
    distributions: DistributionMetadataIndex,
    variants_json: FxOnceMap<RegistryVariantsJson, Arc<ParsedVariantsJsonResponse>>,
    implicit: FxOnceMap<PackageName, Arc<VersionsResponse>>,
    explicit: FxOnceMap<(PackageName, IndexUrl), Arc<VersionsResponse>>,
}

impl ResolverIndex {
    pub(super) fn new(index: &InMemoryIndex) -> Self {
        Self {
            shared: index.clone(),
            distributions: DistributionMetadataIndex::default(),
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
