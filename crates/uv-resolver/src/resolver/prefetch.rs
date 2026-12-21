use std::cell::RefCell;
use std::rc::Rc;

use futures::{Stream, StreamExt};
use rustc_hash::FxHashMap;

use uv_distribution_types::DistributionId;
use uv_normalize::PackageName;

use super::{InMemoryIndex, Request};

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

/// Record each prefetch as we drain the channel. An older request waiting on the
/// index can wake up before `buffer_unordered` first polls the newer request.
pub(super) fn schedule_requests(
    requests: impl Stream<Item = Request>,
) -> impl Stream<Item = (Request, Option<Prefetch>)> {
    let mut prefetches = FxHashMap::<PackageName, Rc<RefCell<PrefetchState>>>::default();
    requests.map(move |request| {
        let prefetch = if let Request::Prefetch(name, ..) = &request {
            let state = prefetches.entry(name.clone()).or_default();
            let mut current = state.borrow_mut();
            current.latest = current.latest.wrapping_add(1);
            Some(Prefetch {
                generation: current.latest,
                state: Rc::clone(state),
            })
        } else {
            None
        };
        (request, prefetch)
    })
}

impl Prefetch {
    /// Skip obsolete guesses before registration so a solver decision can still
    /// request the archive and wait for its metadata.
    pub(super) fn register_source(self, index: &InMemoryIndex, id: DistributionId) -> bool {
        let mut state = self.state.borrow_mut();
        let skipped = state.skipped.as_ref().filter(|skipped| skipped.id == id);
        if self.generation != state.latest {
            // Repeated guesses in later forks must not reset which request
            // originally superseded this archive.
            if skipped.is_none() {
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
    use futures::{Stream, StreamExt, stream};

    use uv_distribution_types::DistributionId;
    use uv_pep440::Version;

    use super::{InMemoryIndex, Prefetch, Request, schedule_requests};
    use crate::pubgrub::Range;
    use crate::resolver::environment::tests::python_requirement;

    fn leaf_prefetches(
        ranges: impl IntoIterator<Item = Range<Version>>,
    ) -> impl Stream<Item = Prefetch> {
        let requests = stream::iter(ranges).map(|range| {
            Request::Prefetch(
                "leaf".parse().expect("valid name"),
                range,
                python_requirement("3.12"),
            )
        });
        schedule_requests(requests).map(|(_, prefetch)| prefetch.expect("scheduled prefetch"))
    }

    #[tokio::test]
    async fn queued_prefetch_supersedes_waiter_before_first_poll() {
        let index = InMemoryIndex::default();
        let mut requests = leaf_prefetches([
            Range::full(),
            Range::singleton(Version::new([1])),
            Range::full(),
            Range::full(),
        ]);

        // The fetcher drains the channel as the index response wakes the older
        // request. Resume it before the new request has done any work.
        let older = requests.next().await.expect("broad range");
        let newer = requests.next().await.expect("pin");
        let skipped = DistributionId::PathBuf("leaf-2.tar.gz".into());
        assert!(!older.register_source(&index, skipped.clone()));
        assert!(newer.register_source(&index, DistributionId::PathBuf("leaf-1.tar.gz".into())));

        // Neither of two later forks guessing version 2 should restart the
        // download. A solver decision must still be able to request it.
        let first = requests.next().await.expect("first fork");
        let second = requests.next().await.expect("second fork");
        assert!(!first.register_source(&index, skipped.clone()));
        assert!(!second.register_source(&index, skipped.clone()));
        assert!(index.distributions().register(skipped));
    }

    #[tokio::test]
    async fn current_prefetch_keeps_same_source_archive() {
        let index = InMemoryIndex::default();
        let mut requests = leaf_prefetches([Range::full(), Range::singleton(Version::new([2]))]);
        let older = requests.next().await.expect("broad range");
        let newer = requests.next().await.expect("pin");

        // Both ranges select version 2. It should start downloading before
        // the solver asks for the pin's metadata.
        let id = DistributionId::PathBuf("leaf-2.tar.gz".into());
        assert!(!older.register_source(&index, id.clone()));
        assert!(newer.register_source(&index, id));
    }
}
