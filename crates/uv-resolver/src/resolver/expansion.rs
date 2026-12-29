//! Reuse a package's expanded dependencies across universal resolver forks.
//!
//! For example, Linux and macOS forks can both skip a dependency guarded by
//! `sys_platform == 'win32'`. If they agree on all the other checks too, we can
//! reuse the dependencies without applying overrides, following recursive extras,
//! or converting requirements to PubGrub dependencies again.

use std::cell::RefCell;
use std::sync::{Arc, Weak};

use indexmap::IndexSet;
use rustc_hash::FxHashMap;
use tracing::trace;

use uv_pep440::Version;
use uv_pep508::MarkerTree;
use uv_pypi_types::ConflictItem;

use crate::pubgrub::{PubGrubDependency, PubGrubPackage};
use crate::resolver::MetadataResponse;
use crate::resolver::requirements::RequirementExpander;

/// The last successful expansion of each package and version in this solve.
///
/// Overrides, constraints and declared conflicts are shared by all forks. The
/// selected metadata and the answers to individual requirement checks can vary.
#[derive(Default)]
pub(super) struct ExpansionCache {
    enabled: bool,
    entries: FxHashMap<(PubGrubPackage, Version), Expansion>,
}

struct Expansion {
    /// A different index can serve different metadata for the same release.
    /// A weak reference keeps the allocation's address unique without keeping
    /// the metadata alive.
    metadata: Weak<MetadataResponse>,
    checks: Box<[RequirementCheck]>,
    dependencies: Vec<PubGrubDependency>,
}

impl ExpansionCache {
    /// Start recording when there are multiple forks to solve. The last fork
    /// can still reuse entries even after the queue of pending forks is empty.
    pub(super) fn enable(&mut self) {
        self.enabled = true;
    }

    /// Reuse the previous expansion if this fork makes the same decisions.
    ///
    /// The caller checks the distribution's Python compatibility and adds any
    /// index-specific system dependencies separately on every visit.
    pub(super) fn expand<E>(
        &mut self,
        package: &PubGrubPackage,
        version: &Version,
        metadata: &Arc<MetadataResponse>,
        expander: RequirementExpander<'_>,
        expand: impl FnOnce(&RequirementExpander<'_>) -> Result<Vec<PubGrubDependency>, E>,
    ) -> Result<Vec<PubGrubDependency>, E> {
        if !self.enabled || !expander.is_universal() {
            return expand(&expander);
        }

        let key = (package.clone(), version.clone());
        if let Some(entry) = self.entries.get(&key)
            && entry.metadata.as_ptr() == Arc::as_ptr(metadata)
            && expander.agrees_with(&entry.checks)
        {
            trace!("Reusing dependencies for `{package}@{version}`");
            return Ok(entry.dependencies.clone());
        }

        // Only replace the previous entry after a successful expansion. A later
        // fork can still use it if this fork encounters an unsatisfiable requirement.
        let recorder = CheckRecorder::default();
        let dependencies = expand(&expander.with_recorder(&recorder))?;

        self.entries.insert(
            key,
            Expansion {
                metadata: Arc::downgrade(metadata),
                checks: recorder.finish(),
                dependencies: dependencies.clone(),
            },
        );

        Ok(dependencies)
    }
}

/// The result of a single filter that can vary across forks. We also record
/// failed checks because a dependency skipped in one fork may apply in another.
#[derive(Eq, Hash, PartialEq)]
pub(super) enum RequirementCheck {
    RequiresPython { marker: MarkerTree, included: bool },
    Marker { marker: MarkerTree, included: bool },
    Group { group: ConflictItem, included: bool },
}

/// The distinct checks made while expanding a single dependency list.
///
/// Several lazy iterators borrow the expander at the same time. They record
/// checks as they yield requirements, so we only borrow the set for each insert.
#[derive(Default)]
pub(super) struct CheckRecorder {
    checks: RefCell<IndexSet<RequirementCheck>>,
}

impl CheckRecorder {
    pub(super) fn record(&self, check: RequirementCheck) {
        self.checks.borrow_mut().insert(check);
    }

    /// Keep the order of the first occurrence of each check. We only need
    /// sequential access when replaying them, so we can drop the hash table.
    fn finish(self) -> Box<[RequirementCheck]> {
        self.checks.into_inner().into_iter().collect()
    }
}
