//! Track changes to the preferences used by completed registry solutions.

use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::MarkerTree;

use super::{Entry, PreferenceIndex, PreferenceSource, Preferences};
use crate::FxHashbrownMap;

/// A fork can add preferences but never remove them. The number of distinct
/// preferences for a package therefore serves as its revision.
#[derive(Default)]
pub(crate) struct PreferenceTracker {
    /// A missing package hasn't been read yet. `None` means we stopped tracking it.
    by_package: FxHashbrownMap<PackageName, Option<Vec<ObservedPreference>>>,
}

impl PreferenceTracker {
    /// Return the current revision, starting to track the package on its first read.
    /// If we exceed the limit, we can't reuse a solution that depends on this package.
    pub(crate) fn revision(
        &mut self,
        preferences: &Preferences,
        name: &PackageName,
    ) -> Option<usize> {
        let tracked = self.by_package.entry_ref(name).or_insert_with(|| {
            let mut distinct = Vec::new();
            for entry in preferences.0.get(name).into_iter().flatten() {
                record(&mut distinct, entry)?;
            }
            Some(distinct)
        });

        tracked.as_ref().map(Vec::len)
    }

    /// A new pin can sort ahead of older ones. Record it at insertion time
    /// so we don't have to scan the entire list again on the next read.
    pub(crate) fn inserted(&mut self, name: &PackageName, entry: &Entry) {
        let Some(tracked) = self.by_package.get_mut(name) else {
            return;
        };

        if let Some(distinct) = tracked
            && record(distinct, entry).is_none()
        {
            *tracked = None;
        }
    }
}

/// Candidate selection ignores release hashes and the conflict part of a marker.
struct ObservedPreference {
    version: Version,
    source: PreferenceSource,
    index: PreferenceIndex,
    marker: MarkerTree,
}

impl ObservedPreference {
    fn matches(&self, entry: &Entry) -> bool {
        let version = entry.pin.version();

        // Version equality ignores trailing zeros. Keep `1.0` and `1.0.0` distinct.
        self.version == *version
            && self.version.release().len() == version.release().len()
            && self.source == entry.source
            && self.index == entry.index
            && self.marker == entry.marker.pep508()
    }
}

fn record(distinct: &mut Vec<ObservedPreference>, entry: &Entry) -> Option<()> {
    // Bound the cost of scanning the preferences for a single package.
    const MAX_PREFERENCES: usize = 64;

    // Discovery order breaks ties, so a duplicate can never outrank the original.
    if distinct.iter().rev().any(|seen| seen.matches(entry)) {
        return Some(());
    }

    if distinct.len() == MAX_PREFERENCES {
        return None;
    }

    distinct.push(ObservedPreference {
        version: entry.pin.version().clone(),
        source: entry.source,
        index: entry.index.clone(),
        marker: entry.marker.pep508(),
    });
    Some(())
}
