use std::cell::Cell;
use std::rc::Rc;

use rustc_hash::FxHashMap;
use uv_normalize::PackageName;

/// Tracks the latest prefetch for each package in the current resolver fork.
#[derive(Default)]
pub(super) struct Prefetches(FxHashMap<PackageName, Rc<Cell<usize>>>);

/// A prefetch tracks its own generation and the latest one for the same package.
pub(super) struct Prefetch {
    generation: usize,
    latest: Rc<Cell<usize>>,
}

impl Prefetches {
    /// Start a new fork without superseding pending prefetches from the previous fork.
    ///
    /// A sibling fork may still need a version chosen before the split. Pending
    /// prefetches keep their own references to the previous fork's counters.
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// Supersede earlier prefetches for `name` as soon as the fetcher receives this request.
    ///
    /// Waiting until the fetcher first polls the new request would let an older
    /// prefetch wake up and start a source download in the meantime.
    pub(super) fn schedule(&mut self, name: &PackageName) -> Prefetch {
        let latest = self.0.entry(name.clone()).or_default();
        let generation = latest.get().wrapping_add(1);
        latest.set(generation);
        Prefetch {
            generation,
            latest: Rc::clone(latest),
        }
    }
}

impl Prefetch {
    /// Return whether the fetcher has received a newer prefetch for this package in the same fork.
    ///
    /// Only source downloads use this check. For example, if the solver narrows
    /// `leaf>=1` to `leaf==1` before the index responds, the first prefetch can
    /// skip downloading `leaf-2.tar.gz`.
    pub(super) fn is_superseded(&self) -> bool {
        self.generation != self.latest.get()
    }
}
