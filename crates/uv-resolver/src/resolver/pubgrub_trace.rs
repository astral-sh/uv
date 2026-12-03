use std::cell::RefCell;
use std::cmp::Reverse;
use std::io::{BufWriter, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use indexmap::IndexSet;
use serde::{Serialize, Serializer};

use uv_pep440::{MIN_VERSION, Version};
use uv_static::EnvVars;

use super::ForkState;
use crate::error::ResolveError;
use crate::pubgrub::{PubGrubPackage, Range};

pub(super) type Package = usize;
pub(super) type Priority = (u8, Reverse<usize>, Reverse<u32>);

/// A branch cursor into the operations shared by a single resolver invocation.
#[derive(Clone)]
pub(super) struct Trace {
    data: Rc<RefCell<TraceData>>,
    last: Option<usize>,
}

#[derive(Serialize)]
struct TraceData {
    format: u8,
    root_version: PepVersion,
    #[serde(serialize_with = "serialize_packages")]
    packages: IndexSet<PubGrubPackage>,
    operations: Vec<(Option<usize>, Operation)>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Propagate(Package),
    Pick(Vec<(Package, Priority)>, Option<Package>),
    Decide(Package, PepVersion),
    AddDependencies(
        Package,
        PepVersion,
        VersionRange,
        Vec<(Package, VersionRange)>,
    ),
    AddDependency(Package, VersionRange, Package, VersionRange),
    Unavailable(Package, VersionRange),
    NoVersions(Package, VersionRange),
    Backtrack(Package, Option<u32>),
    Solution(Vec<(Package, PepVersion)>),
}

impl Trace {
    pub(super) fn start(root: PubGrubPackage) -> Option<(PathBuf, Self)> {
        let directory = PathBuf::from(std::env::var_os(EnvVars::UV_INTERNAL__PUBGRUB_TRACE_DIR)?);
        let trace = Self {
            data: Rc::new(RefCell::new(TraceData {
                format: 1,
                root_version: PepVersion(MIN_VERSION.clone()),
                packages: IndexSet::from([root]),
                operations: Vec::new(),
            })),
            last: None,
        };
        Some((directory, trace))
    }

    pub(super) fn package(&self, package: &PubGrubPackage) -> Package {
        self.data
            .borrow_mut()
            .packages
            .insert_full(package.clone())
            .0
    }

    pub(super) fn push(&mut self, operation: Operation) {
        let mut data = self.data.borrow_mut();
        let index = data.operations.len();
        data.operations.push((self.last, operation));
        self.last = Some(index);
    }

    pub(super) fn write(&self, directory: &Path) -> Result<(), ResolveError> {
        let write = || -> std::io::Result<()> {
            let mut file = tempfile::Builder::new()
                .prefix("solve-")
                .suffix(".json")
                .tempfile_in(directory)?;
            let mut writer = BufWriter::new(file.as_file_mut());
            serde_json::to_writer(&mut writer, &*self.data.borrow())?;
            writer.flush()?;
            drop(writer);
            let (_, path) = file.keep()?;
            tracing::debug!("Wrote PubGrub trace to {}", path.display());
            Ok(())
        };

        write().map_err(|source| ResolveError::PubGrubTrace {
            directory: directory.to_path_buf(),
            source,
        })
    }
}

impl ForkState<'_> {
    pub(super) fn record_solution(&mut self) {
        if let Some(trace) = &mut self.trace {
            let mut solution: Vec<_> = self
                .pubgrub
                .partial_solution
                .extract_solution()
                .map(|(id, version)| {
                    (
                        trace.package(&self.pubgrub.package_store[id]),
                        PepVersion(version),
                    )
                })
                .collect();
            solution.sort_unstable_by_key(|(package, _)| *package);
            trace.push(Operation::Solution(solution));
        }
    }
}

fn serialize_packages<S: Serializer>(
    packages: &IndexSet<PubGrubPackage>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(packages.iter().map(ToString::to_string))
}

pub(super) struct PepVersion(pub(super) Version);

impl Serialize for PepVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let public = self.0.to_string();
        let parsed: Version = public.parse().map_err(serde::ser::Error::custom)?;
        if parsed == self.0 {
            return serializer.serialize_str(&public);
        }

        // A PEP 440 exclusive lower bound can use a sentinel after all post releases of
        // the same release. It has no PEP 440 spelling, so tag the underlying version.
        if !parsed.is_post() && !parsed.is_dev() && parsed.with_max(Some(0)) == self.0 {
            return serializer.serialize_str(&format!("{public}#max"));
        }

        Err(serde::ser::Error::custom(
            "unsupported internal version bound",
        ))
    }
}

#[derive(Serialize)]
pub(super) struct VersionRange(Vec<(Bound<PepVersion>, Bound<PepVersion>)>);

impl From<&Range<Version>> for VersionRange {
    fn from(range: &Range<Version>) -> Self {
        Self(
            range
                .logical_versions()
                .iter()
                .map(|(lower, upper)| {
                    (
                        lower.map(|version| PepVersion(version.clone())),
                        upper.map(|version| PepVersion(version.clone())),
                    )
                })
                .collect(),
        )
    }
}
