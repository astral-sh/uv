use std::sync::Arc;

use papaya::HashMap;
use tokio::sync::Mutex;

use uv_distribution_types::{
    BuiltDist, CachedDist, DirectUrlBuiltDist, Dist, ExpectedHashes, GitPathBuiltDist,
    IndexLocations, IndexUrl, PathBuiltDist, RegistryBuiltWheel,
};

/// The selected wheel, including its filename, origin, and any recorded size and hashes.
/// An archive digest alone can identify wheels from different indexes or URLs.
#[derive(PartialEq, Eq, Hash)]
enum Wheel {
    Registry(RegistryBuiltWheel, Option<IndexUrl>),
    DirectUrl(DirectUrlBuiltDist),
    Path(PathBuiltDist),
    GitPath(GitPathBuiltDist),
}

type Download = Arc<Mutex<Option<CachedDist>>>;

/// Share successful wheel downloads between installations.
#[derive(Default, Clone)]
pub struct InFlight {
    downloads: Arc<HashMap<Wheel, Download>>,
}

impl InFlight {
    /// Reuse the wheel only when its recorded digests satisfy this request. A failed or
    /// cancelled download leaves the next caller free to try with its own hash requirements.
    pub async fn get_or_download<E>(
        &self,
        dist: &Dist,
        indexes: &IndexLocations,
        expected: &ExpectedHashes<'_>,
        download: impl AsyncFnOnce() -> Result<CachedDist, E>,
    ) -> Result<CachedDist, E> {
        // Source builds depend on the build environment and must check the source before
        // running a backend. The distribution database locks the build cache for each source.
        let Dist::Built(wheel) = dist else {
            return download().await;
        };
        // Variant compatibility depends on the target of each installation.
        if wheel.wheel_filename().variant().is_some() {
            return download().await;
        }

        let (key, index_hashes) = match wheel {
            BuiltDist::Registry(wheels) => {
                let wheel = wheels.best_wheel();
                let proxy = indexes.proxy_route_for(&wheel.index);
                let index_hashes = if proxy.is_some() || expected.requires_index_hashes() {
                    wheel.file.hashes.as_slice()
                } else {
                    &[]
                };
                let proxy = proxy.map(|route| route.effective_url().clone());
                (Wheel::Registry(wheel.clone(), proxy), index_hashes)
            }
            BuiltDist::DirectUrl(wheel) => (Wheel::DirectUrl(wheel.clone()), &[][..]),
            BuiltDist::Path(wheel) => (Wheel::Path(wheel.clone()), &[][..]),
            BuiltDist::GitPath(wheel) => (Wheel::GitPath(wheel.clone()), &[][..]),
        };
        let entry = self
            .downloads
            .pin()
            .get_or_insert_with(key, Arc::default)
            .clone();
        let mut entry = entry.lock().await;
        if let Some(cached) = entry.as_ref() {
            let hashes = match cached {
                CachedDist::Registry(wheel) => wheel.hashes.as_slice(),
                CachedDist::Url(wheel) => wheel.hashes.as_slice(),
            };
            if expected.matches(hashes) && index_hashes.iter().all(|hash| hashes.contains(hash)) {
                return Ok(cached.clone());
            }
        }
        let cached = download().await?;
        *entry = Some(cached.clone());
        Ok(cached)
    }
}
