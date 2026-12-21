//! Track the preferences consulted by a completed registry solution.

use uv_normalize::PackageName;

use super::{Entry, Preferences};
use crate::FxHashbrownMap;

#[derive(Default)]
pub(crate) struct Observations(FxHashbrownMap<PackageName, Option<Vec<Entry>>>);

impl Observations {
    pub(crate) fn read(&mut self, prefs: &Preferences, name: &PackageName) -> Option<usize> {
        let seen = self.0.entry_ref(name).or_insert_with(|| {
            let mut rows = Vec::new();
            for entry in prefs.0.get(name).into_iter().flatten() {
                record(&mut rows, entry)?;
            }
            Some(rows)
        });
        Some(seen.as_ref()?.len())
    }

    pub(crate) fn inserted(&mut self, name: &PackageName, entry: &Entry) {
        if let Some(seen) = self.0.get_mut(name)
            && let Some(rows) = seen
            && record(rows, entry).is_none()
        {
            *seen = None;
        }
    }
}

fn record(seen: &mut Vec<Entry>, new: &Entry) -> Option<()> {
    // Discovery order breaks ties. A later equivalent pin will never be
    // the first to offer a version. Observe each insertion directly so a
    // new pin counts regardless of its position in the preference list.
    if seen.iter().rev().any(|old| {
        old.pin.version() == new.pin.version()
            && old.pin.version().release().len() == new.pin.version().release().len()
            && old.source == new.source
            && old.index == new.index
            && old.marker.pep508() == new.marker.pep508()
    }) {
        return Some(());
    }

    if seen.len() == 64 {
        return None;
    }
    // Release hashes do not participate in selection.
    seen.push(Entry {
        pin: new.pin.version().clone().into(),
        source: new.source,
        index: new.index.clone(),
        marker: new.marker,
    });
    Some(())
}
