use std::cell::RefCell;
use std::rc::Rc;

use rustc_hash::FxHashMap;

use uv_distribution_types::DistributionId;
use uv_normalize::PackageName;

use super::InMemoryIndex;

/// Prefetches for the same package share this state across resolver forks.
#[derive(Default)]
struct PrefetchState {
    latest: usize,
    // Most packages have wheels, so only allocate space for an ID when we skip an archive.
    skipped: Option<Box<SkippedSource>>,
}

struct SkippedSource {
    id: DistributionId,
    superseded_by: usize,
}

pub(super) struct Prefetch {
    generation: usize,
    state: Rc<RefCell<PrefetchState>>,
}

#[derive(Default)]
pub(super) struct Prefetches(FxHashMap<PackageName, Rc<RefCell<PrefetchState>>>);

impl Prefetches {
    pub(super) fn schedule(&mut self, name: &PackageName) -> Prefetch {
        let state = self.0.entry(name.clone()).or_default();
        let mut current = state.borrow_mut();
        current.latest = current.latest.wrapping_add(1);
        Prefetch {
            generation: current.latest,
            state: Rc::clone(state),
        }
    }
}

impl Prefetch {
    /// Skip obsolete guesses before registration so a solver decision can still
    /// request the archive and wait for its metadata.
    pub(super) fn register_source(self, index: &InMemoryIndex, id: DistributionId) -> bool {
        let mut state = self.state.borrow_mut();
        let skipped = state.skipped.as_ref().filter(|skipped| skipped.id == id);
        if self.generation != state.latest {
            // A repeated guess or an already registered archive would not start
            // a download. Keep the last archive we actually avoided fetching.
            if skipped.is_none() && index.distributions().get_registered(id.clone()).is_none() {
                state.skipped = Some(Box::new(SkippedSource {
                    id,
                    superseded_by: state.latest,
                }));
            }
            return false;
        }

        // The request that narrowed the range can still select the same archive.
        if skipped.is_some_and(|skipped| skipped.superseded_by != self.generation) {
            return false;
        }

        index.distributions().register(id)
    }
}

#[cfg(test)]
mod tests {
    use uv_distribution_types::DistributionId;
    use uv_normalize::PackageName;

    use super::{InMemoryIndex, Prefetches};

    #[test]
    fn queued_prefetch_supersedes_waiter_before_first_poll() {
        let index = InMemoryIndex::default();
        let mut prefetches = Prefetches::default();
        let leaf: PackageName = "leaf".parse().expect("valid name");
        let skipped = DistributionId::PathBuf("leaf-2.tar.gz".into());

        // Resume the older request after receiving the pin, before the pin
        // has had a chance to select an archive.
        let older = prefetches.schedule(&leaf);
        let newer = prefetches.schedule(&leaf);
        assert!(!older.register_source(&index, skipped.clone()));
        assert!(newer.register_source(&index, DistributionId::PathBuf("leaf-1.tar.gz".into())));

        // Neither of two later forks guessing version 2 should restart the
        // download. A solver decision must still be able to request it.
        let first = prefetches.schedule(&leaf);
        let second = prefetches.schedule(&leaf);
        assert!(!first.register_source(&index, skipped.clone()));
        assert!(!second.register_source(&index, skipped.clone()));
        assert!(index.distributions().register(skipped));
    }

    #[test]
    fn registered_source_does_not_replace_skipped_archive() {
        let index = InMemoryIndex::default();
        let mut prefetches = Prefetches::default();
        let leaf: PackageName = "leaf".parse().expect("valid name");
        let skipped = DistributionId::PathBuf("leaf-2.tar.gz".into());
        let pinned = DistributionId::PathBuf("leaf-1.tar.gz".into());

        let older = prefetches.schedule(&leaf);
        let newer = prefetches.schedule(&leaf);
        assert!(!older.register_source(&index, skipped.clone()));
        assert!(newer.register_source(&index, pinned.clone()));

        // Two more forks are queued together. The first already has a request
        // for version 1, so it should not displace version 2 as the skipped archive.
        let pin = prefetches.schedule(&leaf);
        let broad = prefetches.schedule(&leaf);
        assert!(!pin.register_source(&index, pinned));
        assert!(!broad.register_source(&index, skipped));
    }

    #[test]
    fn current_prefetch_keeps_same_source_archive() {
        let index = InMemoryIndex::default();
        let mut prefetches = Prefetches::default();
        let leaf: PackageName = "leaf".parse().expect("valid name");
        let older = prefetches.schedule(&leaf);
        let newer = prefetches.schedule(&leaf);

        // Both ranges select version 2. It should start downloading before
        // the solver asks for the pin's metadata.
        let id = DistributionId::PathBuf("leaf-2.tar.gz".into());
        assert!(!older.register_source(&index, id.clone()));
        assert!(newer.register_source(&index, id));
    }
}
