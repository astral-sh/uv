use std::sync::Arc;

use rustc_hash::FxHashMap;
use tokio::sync::{Mutex, OnceCell};

use uv_distribution_types::IndexUrl;
use uv_normalize::PackageName;

use super::SimpleMetadataSearchOutcome;
use crate::Error;

type SimpleIndexEntry = Arc<OnceCell<SimpleMetadataSearchOutcome>>;

/// Store individual Simple API responses so an unsuccessful lookup on a higher-priority
/// index can be retried even when a lower-priority index supplied the package.
#[derive(Debug, Default)]
pub(super) struct SimpleIndexCache {
    entries: Mutex<FxHashMap<(PackageName, IndexUrl), SimpleIndexEntry>>,
}

impl SimpleIndexCache {
    pub(super) async fn get_or_fetch(
        &self,
        name: &PackageName,
        index: &IndexUrl,
        fetch: impl AsyncFnOnce() -> Result<SimpleMetadataSearchOutcome, Error>,
    ) -> Result<SimpleMetadataSearchOutcome, Error> {
        let entry = self
            .entries
            .lock()
            .await
            .entry((name.clone(), index.clone()))
            .or_default()
            .clone();
        entry
            .get_or_try_init(|| async {
                let outcome = fetch().await?;
                // Missing credentials can make a package appear unavailable. Only callers
                // already waiting on this cell should share a miss.
                if !matches!(outcome, SimpleMetadataSearchOutcome::Found(_)) {
                    self.entries
                        .lock()
                        .await
                        .remove(&(name.clone(), index.clone()));
                }
                Ok(outcome)
            })
            .await
            .cloned()
    }
}
