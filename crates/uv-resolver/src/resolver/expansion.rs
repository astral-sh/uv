//! Reuse dependency expansions across universal forks.
use std::cell::RefCell;
use std::fmt;
use std::sync::{Arc, Weak};

use rustc_hash::FxHashMap;

use uv_pep440::Version;
use uv_pep508::{MarkerEnvironment, MarkerTree};
use uv_pypi_types::{ConflictItem, ConflictItemRef};

use super::{MetadataResponse, PubGrubDependency, PubGrubPackage, ResolverEnvironment};

// Try a few recent results per package and version, newest first.
const MAX_CASES: usize = 4;

// Long proofs cost more to collect and replay. Bypass caching for such a row.
const MAX_CHECKS: usize = 32;
// Charge a slot per admission, condition and saved dependency, including
// replacements. Discard the history when this working set fills up.
const MAX_SLOTS: usize = 64 * 1024;

#[derive(Eq, PartialEq)]
enum Check {
    Python(MarkerTree),
    Marker(MarkerTree),
    Group(ConflictItem),
}

/// All fork-dependent filters used while expanding requirements. Specific
/// marker environments bypass the cache. In universal mode we can record
/// exactly which tests determined the output, in order.
pub(super) struct Applicability<'a> {
    env: &'a ResolverEnvironment,
    python: MarkerTree,
    record: RefCell<Option<Vec<(Check, bool)>>>,
}

impl<'a> Applicability<'a> {
    pub(super) fn new(env: &'a ResolverEnvironment, python: MarkerTree) -> Self {
        Self {
            env,
            python,
            record: RefCell::default(),
        }
    }

    pub(super) fn marker_environment(&self) -> Option<&MarkerEnvironment> {
        self.env.marker_environment()
    }

    pub(super) fn excluded_by_python(&self, marker: MarkerTree) -> bool {
        self.observe(|| Check::Python(marker), self.python.is_disjoint(marker))
    }

    pub(super) fn included_by_marker(&self, marker: MarkerTree) -> bool {
        self.observe(
            || Check::Marker(marker),
            self.env.included_by_marker(marker),
        )
    }

    pub(super) fn included_by_group(&self, group: ConflictItemRef<'_>) -> bool {
        self.observe(
            || Check::Group(group.to_owned()),
            self.env.included_by_group(group),
        )
    }

    fn observe(&self, check: impl FnOnce() -> Check, answer: bool) -> bool {
        let mut record = self.record.borrow_mut();
        if let Some(checks) = record.as_mut() {
            let pair = (check(), answer);
            if !checks.contains(&pair) {
                if checks.len() == MAX_CHECKS {
                    *record = None;
                } else {
                    checks.push(pair);
                }
            }
        }
        answer
    }

    /// Replay in discovery order. Through the first disagreement, every
    /// check is one that ordinary expansion would also make in this fork.
    fn agrees(&self, checks: &[(Check, bool)]) -> bool {
        checks.iter().all(|(check, answer)| {
            let current = match *check {
                Check::Python(m) => self.excluded_by_python(m),
                Check::Marker(m) => self.included_by_marker(m),
                Check::Group(ref g) => self.included_by_group(g.as_ref()),
            };
            *answer == current
        })
    }
}

impl fmt::Display for Applicability<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.env.fmt(f)
    }
}

struct Expansion {
    // Keep this address reserved even if an index evicts the response.
    metadata: Weak<MetadataResponse>,
    checks: Box<[(Check, bool)]>,
    dependencies: Vec<PubGrubDependency>,
}

/// Constraints, overrides and declared conflicts are fixed for this solve.
/// Begin collecting history only when another fork is pending.
#[derive(Default)]
pub(super) struct ExpansionCache {
    enabled: bool,
    slots: usize,
    recent: FxHashMap<(PubGrubPackage, Version), Vec<Expansion>>,
}

impl ExpansionCache {
    pub(super) fn enable(&mut self) {
        self.enabled = true;
    }

    pub(super) fn expand<E>(
        &mut self,
        package: &PubGrubPackage,
        version: &Version,
        metadata: &Arc<MetadataResponse>,
        env: &Applicability<'_>,
        compute: impl FnOnce() -> Result<Vec<PubGrubDependency>, E>,
    ) -> Result<Vec<PubGrubDependency>, E> {
        if !self.enabled
            || env.marker_environment().is_some()
            || super::requirements::is_tracing_skipped_requirements()
        {
            return compute();
        }
        // The same package and version can come from different indexes.
        // Only a result computed from this metadata allocation is reusable.
        let key = (package.clone(), version.clone());
        if let Some(cases) = self.recent.get(&key) {
            for case in cases.iter().rev() {
                if case.metadata.as_ptr() == Arc::as_ptr(metadata) && env.agrees(&case.checks) {
                    return Ok(case.dependencies.clone());
                }
            }
        }

        // Learn from an actual, successful expansion. Selection, metadata
        // availability, Requires-Python and index-specific system dependencies
        // are still handled by the caller on every visit.
        *env.record.borrow_mut() = Some(Vec::new());
        let dependencies = compute()?;
        if let Some(checks) = env.record.take() {
            let cost = 1 + checks.len() + dependencies.len();
            if cost <= MAX_SLOTS {
                if self.slots + cost > MAX_SLOTS {
                    self.recent.clear();
                    self.slots = 0;
                }
                let cases = self.recent.entry(key).or_default();
                if cases.len() == MAX_CASES {
                    cases.remove(0);
                }
                cases.push(Expansion {
                    metadata: Arc::downgrade(metadata),
                    checks: checks.into(),
                    dependencies: dependencies.clone(),
                });
                self.slots += cost;
            }
        }
        Ok(dependencies)
    }
}
