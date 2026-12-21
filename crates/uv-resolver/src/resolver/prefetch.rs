use std::cell::Cell;
use std::rc::Rc;

use rustc_hash::FxHashMap;
use uv_normalize::PackageName;

#[derive(Default)]
pub(super) struct Prefetches(FxHashMap<PackageName, Rc<Cell<usize>>>);

pub(super) struct Prefetch {
    generation: usize,
    latest: Rc<Cell<usize>>,
}

impl Prefetches {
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
    pub(super) fn is_superseded(&self) -> bool {
        self.generation != self.latest.get()
    }
}

#[cfg(test)]
mod tests {
    use super::Prefetches;

    #[test]
    fn only_latest_prefetch_is_current() {
        let mut prefetches = Prefetches::default();
        let leaf = "leaf".parse().expect("valid name");
        let first = prefetches.schedule(&leaf);
        let other = prefetches.schedule(&"other".parse().expect("valid name"));
        let second = prefetches.schedule(&leaf);
        let third = prefetches.schedule(&leaf);
        assert!(first.is_superseded());
        assert!(second.is_superseded());
        assert!(!third.is_superseded());
        assert!(!other.is_superseded());
    }
}
