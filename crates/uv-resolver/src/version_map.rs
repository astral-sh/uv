use std::collections::BTreeMap;
use std::collections::Bound;
use std::ops::{Range, RangeBounds};
use std::sync::OnceLock;

use jiff::Timestamp;
use pubgrub::Ranges;
use tracing::{instrument, trace};

use uv_client::{FlatIndexEntry, OwnedArchive, SimpleDetailMetadata, VersionFiles};
use uv_configuration::BuildOptions;
use uv_distribution_filename::{DistFilename, SourceDistFilename, WheelFilename};
use uv_distribution_types::{
    IndexEntryFilename, IndexRoute, IndexUrl, MinimumLibcVersion, ProxyIndexError,
    RegistryBuiltWheel, RegistrySourceDist, RequiresPython,
};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_platform_tags::{IncompatibleTag, TagCompatibility, Tags};
use uv_preview::PreviewFeature;
use uv_pypi_types::{HashDigest, ResolutionMetadata, Yanked};
use uv_types::HashStrategy;
use uv_warnings::warn_user_once;

use crate::flat_index::FlatDistributions;
use crate::prioritized_distribution::{
    HashComparison, IncompatibleSource, IncompatibleWheel, PrioritizedDist, RegistryVariantsJson,
    SourceDistCompatibility, WheelCompatibility,
};
use crate::yanks::AllowedYanks;

/// A map from versions to distributions.
#[derive(Debug)]
pub struct VersionMap {
    /// The inner representation of the version map.
    inner: VersionMapInner,
}

impl VersionMap {
    /// Initialize a [`VersionMap`] from the given metadata.
    ///
    /// Note it is possible for files to have a different yank status per PEP 592 but in the official
    /// PyPI warehouse this cannot happen.
    ///
    /// Here, we track if each file is yanked separately. If a release is partially yanked, the
    /// unyanked distributions _can_ be used.
    ///
    /// PEP 592: <https://peps.python.org/pep-0592/#warehouse-pypi-implementation-notes>
    #[instrument(skip_all, fields(package_name))]
    pub(crate) fn from_simple_metadata(
        simple_metadata: OwnedArchive<SimpleDetailMetadata>,
        package_name: &PackageName,
        index_route: IndexRoute,
        tags: Option<Tags>,
        requires_python: RequiresPython,
        allowed_yanks: AllowedYanks,
        hasher: HashStrategy,
        included_version_cutoff: Option<Timestamp>,
        available_version_cutoff: Option<Timestamp>,
        flat_index: Option<FlatDistributions>,
        build_options: &BuildOptions,
        minimum_libc_version: Option<MinimumLibcVersion>,
    ) -> Self {
        let mut local = false;
        let mut entries = Vec::with_capacity(simple_metadata.iter().size_hint().0);
        // Create stubs for each entry in simple metadata. The full conversion
        // from a `VersionFiles` to a PrioritizedDist for each version
        // isn't done until that specific version is requested.
        for (datum_index, datum) in simple_metadata.iter().enumerate() {
            // Index metadata alone does not provide an installable distribution.
            if datum.files.wheels.is_empty() && datum.files.source_dists.is_empty() {
                continue;
            }
            let version = rkyv::deserialize::<Version, rkyv::rancor::Error>(&datum.version)
                .expect("archived version always deserializes");

            local |= version.is_local();
            debug_assert!(
                entries
                    .last()
                    .is_none_or(|entry: &VersionMapLazyEntry| entry.version < version),
                "simple metadata versions must be sorted and unique"
            );
            entries.push(VersionMapLazyEntry {
                version,
                dist: LazyPrioritizedDist {
                    flat: None,
                    simple: Some(SimplePrioritizedDist {
                        datum_index,
                        dist: OnceLock::new(),
                    }),
                },
            });
        }
        let mut map = VersionMapLazyIndex { entries };
        // If a set of flat distributions have been given, linearly merge the
        // already sorted flat entries with the archive-ordered simple vector.
        if let Some(flat_index) = flat_index {
            map = map.merge_flat(flat_index);
        }
        Self {
            inner: VersionMapInner::Lazy(VersionMapLazy {
                package_name: package_name.clone(),
                map,
                local,
                simple_metadata,
                no_binary: build_options.no_binary_package(package_name),
                no_build: build_options.no_build_package(package_name),
                index_route,
                proxy_mapping_error: OnceLock::new(),
                tags,
                allowed_yanks,
                hasher,
                requires_python,
                included_version_cutoff,
                available_version_cutoff,
                minimum_libc_version,
                included: OnceLock::new(),
            }),
        }
    }

    #[instrument(skip_all, fields(package_name))]
    pub(crate) fn from_flat_metadata(
        flat_metadata: Vec<FlatIndexEntry>,
        tags: Option<&Tags>,
        hasher: &HashStrategy,
        build_options: &BuildOptions,
        minimum_libc_version: Option<MinimumLibcVersion>,
    ) -> Self {
        FlatDistributions::from_entries(
            flat_metadata,
            tags,
            hasher,
            build_options,
            minimum_libc_version,
        )
        .into()
    }

    /// Returns whether every registry distribution for this version is yanked.
    pub(crate) fn is_fully_yanked(&self, version: &Version) -> bool {
        let VersionMapInner::Lazy(lazy) = &self.inner else {
            return false;
        };
        let Some(entry) = lazy.map.get(version) else {
            return false;
        };
        if entry.dist.flat.is_some() {
            return false;
        }
        let Some(simple) = &entry.dist.simple else {
            return false;
        };
        let Some(datum) = lazy.simple_metadata.datum(simple.datum_index) else {
            return false;
        };
        let Ok(files) = rkyv::deserialize::<VersionFiles, rkyv::rancor::Error>(&datum.files) else {
            return false;
        };
        let mut files = files.all(&lazy.package_name).peekable();
        files.peek().is_some()
            && files.all(|(_, file)| file.yanked.as_deref().is_some_and(Yanked::is_yanked))
    }

    /// Return the [`ResolutionMetadata`] for the given version, if any.
    pub(crate) fn get_metadata(&self, version: &Version) -> Option<ResolutionMetadata> {
        match self.inner {
            VersionMapInner::Eager(_) => None,
            VersionMapInner::Lazy(ref lazy) => lazy.get_metadata(version),
        }
    }

    /// Return the [`DistFile`] for the given version, if any.
    pub(crate) fn get(&self, version: &Version) -> Option<&PrioritizedDist> {
        match self.inner {
            VersionMapInner::Eager(ref eager) => eager.map.get(version),
            VersionMapInner::Lazy(ref lazy) => lazy.get(version),
        }
    }

    /// Return an iterator over the versions in this map.
    pub(crate) fn versions(&self) -> impl DoubleEndedIterator<Item = &Version> {
        match &self.inner {
            VersionMapInner::Eager(eager) => either::Either::Left(eager.map.keys()),
            VersionMapInner::Lazy(lazy) => either::Either::Right(lazy.map.keys()),
        }
    }

    /// Returns versions with at least one file not excluded by an upload-time cutoff, in ascending
    /// order.
    ///
    /// Versions unavailable for other reasons remain present so callers receive a conservative
    /// superset of selectable versions. These reasons include yanks, hashes, `requires-python`,
    /// and `--no-binary` or `--no-build` policies. Flat-index versions bypass upload-time cutoffs
    /// because their files do not carry upload times.
    pub(crate) fn included_versions(&self) -> impl DoubleEndedIterator<Item = &Version> {
        match &self.inner {
            VersionMapInner::Eager(eager) => either::Either::Left(eager.map.keys()),
            VersionMapInner::Lazy(lazy) => either::Either::Right(lazy.included_versions()),
        }
    }

    /// Return the index URL where this package came from.
    pub(crate) fn index(&self) -> Option<&IndexUrl> {
        match &self.inner {
            VersionMapInner::Eager(_) => None,
            VersionMapInner::Lazy(lazy) => Some(lazy.index_route.canonical()),
        }
    }

    /// Return an example of a wheel name rejected by this index.
    pub(crate) fn mismatched_wheel_name(&self) -> Option<PackageName> {
        match &self.inner {
            VersionMapInner::Eager(_) => None,
            VersionMapInner::Lazy(lazy) => lazy.simple_metadata.mismatched_wheel_name(),
        }
    }

    /// Return any proxy artifact mapping error encountered during lazy materialization.
    fn proxy_mapping_error(&self) -> Option<ProxyIndexError> {
        match &self.inner {
            VersionMapInner::Eager(_) => None,
            VersionMapInner::Lazy(lazy) => lazy.proxy_mapping_error.get().cloned(),
        }
    }

    /// Propagate proxy mapping errors through the existing typed client error chain.
    pub(crate) fn check_proxy_mapping_errors(maps: &[Self]) -> Result<(), uv_client::Error> {
        if let Some(error) = maps.iter().find_map(Self::proxy_mapping_error) {
            return Err(uv_client::ErrorKind::ProxyIndex(error).into());
        }

        Ok(())
    }

    /// Return the included-version cutoff for this version map, if any.
    pub(crate) fn included_version_cutoff(&self) -> Option<&Timestamp> {
        match &self.inner {
            VersionMapInner::Eager(_) => None,
            VersionMapInner::Lazy(lazy) => lazy.included_version_cutoff.as_ref(),
        }
    }

    /// Return an iterator over the versions and distributions.
    ///
    /// Note that the value returned in this iterator is a [`VersionMapDist`],
    /// which can be used to lazily request a [`CompatibleDist`]. This is
    /// useful in cases where one can skip materializing a full distribution
    /// for each version.
    pub(crate) fn iter(
        &self,
        range: &Ranges<Version>,
    ) -> impl DoubleEndedIterator<Item = (&Version, VersionMapDistHandle<'_>)> {
        // Performance optimization: If we only have a single version, return that version directly.
        if let Some(version) = range.as_singleton() {
            either::Either::Left(match self.inner {
                VersionMapInner::Eager(ref eager) => {
                    either::Either::Left(eager.map.get_key_value(version).into_iter().map(
                        move |(version, dist)| {
                            let version_map_dist = VersionMapDistHandle {
                                inner: VersionMapDistHandleInner::Eager(dist),
                            };
                            (version, version_map_dist)
                        },
                    ))
                }
                VersionMapInner::Lazy(ref lazy) => either::Either::Right(
                    lazy.map
                        .get(version)
                        .into_iter()
                        .map(move |entry| lazy.handle(entry)),
                ),
            })
        } else {
            either::Either::Right(match self.inner {
                VersionMapInner::Eager(ref eager) => {
                    either::Either::Left(eager.map.range(BoundingRange::from(range)).map(
                        |(version, dist)| {
                            let version_map_dist = VersionMapDistHandle {
                                inner: VersionMapDistHandleInner::Eager(dist),
                            };
                            (version, version_map_dist)
                        },
                    ))
                }
                VersionMapInner::Lazy(ref lazy) => either::Either::Right(
                    lazy.map
                        .range(BoundingRange::from(range))
                        .iter()
                        .map(move |entry| lazy.handle(entry)),
                ),
            })
        }
    }

    /// Return an iterator over the versions that can be considered for selection.
    ///
    /// Unlike [`Self::iter`], this skips lazy registry versions whose files are all excluded by
    /// an upload-time cutoff without materializing their distributions. Files without an upload
    /// time remain included so that materialization can emit the appropriate warning.
    pub(crate) fn iter_included(
        &self,
        range: &Ranges<Version>,
    ) -> impl DoubleEndedIterator<Item = (&Version, VersionMapDistHandle<'_>)> {
        if range.as_singleton().is_none()
            && let VersionMapInner::Lazy(lazy) = &self.inner
            && let Some(included) = lazy.included.get()
            && let Some(entries) = included.for_selection(&lazy.map, BoundingRange::from(range))
        {
            either::Either::Right(entries.map(move |entry| lazy.handle(entry)))
        } else {
            either::Either::Left(self.iter(range).filter(|(_, dist)| dist.is_included()))
        }
    }

    /// Return the [`Hashes`] for the given version, if any.
    pub(crate) fn hashes(&self, version: &Version) -> Option<&[HashDigest]> {
        match self.inner {
            VersionMapInner::Eager(ref eager) => {
                eager.map.get(version).map(PrioritizedDist::hashes)
            }
            VersionMapInner::Lazy(ref lazy) => lazy.get(version).map(PrioritizedDist::hashes),
        }
    }

    /// Returns the total number of distinct versions in this map.
    ///
    /// Note that this may include versions of distributions that are not
    /// usable in the current environment.
    pub(crate) fn len(&self) -> usize {
        match self.inner {
            VersionMapInner::Eager(VersionMapEager { ref map, .. }) => map.len(),
            VersionMapInner::Lazy(VersionMapLazy { ref map, .. }) => map.len(),
        }
    }

    /// Returns `true` if the map contains at least one local version (e.g., `2.6.0+cpu`).
    pub(crate) fn local(&self) -> bool {
        match self.inner {
            VersionMapInner::Eager(ref map) => map.local,
            VersionMapInner::Lazy(ref map) => map.local,
        }
    }
}

impl From<FlatDistributions> for VersionMap {
    fn from(flat_index: FlatDistributions) -> Self {
        let local = flat_index.iter().any(|(version, _)| version.is_local());
        let map = flat_index.into();
        Self {
            inner: VersionMapInner::Eager(VersionMapEager { map, local }),
        }
    }
}

/// A lazily initialized distribution.
///
/// This permits access to a handle that can be turned into a resolvable
/// distribution when desired. This is coupled with a `Version` in
/// [`VersionMap::iter`] to permit iteration over all items in a map without
/// necessarily constructing a distribution for every version if it isn't
/// needed.
///
/// Note that because of laziness, not all such items can be turned into
/// a valid distribution. For example, if in the process of building a
/// distribution no compatible wheel or source distribution could be found,
/// then building a `CompatibleDist` will fail.
pub(crate) struct VersionMapDistHandle<'a> {
    inner: VersionMapDistHandleInner<'a>,
}

enum VersionMapDistHandleInner<'a> {
    Eager(&'a PrioritizedDist),
    Lazy {
        lazy: &'a VersionMapLazy,
        dist: &'a LazyPrioritizedDist,
    },
}

impl<'a> VersionMapDistHandle<'a> {
    /// Returns whether this distribution can be considered for selection.
    fn is_included(&self) -> bool {
        match self.inner {
            VersionMapDistHandleInner::Eager(_) => true,
            VersionMapDistHandleInner::Lazy { lazy, dist } => match (&dist.flat, &dist.simple) {
                (Some(_), _) => true,
                (None, Some(simple)) => lazy.any_file_materializable(simple),
                (None, None) => false,
            },
        }
    }

    /// Returns a prioritized distribution from this handle.
    pub(crate) fn prioritized_dist(&self) -> Option<&'a PrioritizedDist> {
        match self.inner {
            VersionMapDistHandleInner::Eager(dist) => Some(dist),
            VersionMapDistHandleInner::Lazy { lazy, dist } => Some(lazy.get_lazy(dist)?),
        }
    }
}

/// The kind of internal version map we have.
#[derive(Debug)]
#[expect(clippy::large_enum_variant)]
enum VersionMapInner {
    /// All distributions are fully materialized in memory.
    ///
    /// This usually happens when one needs a `VersionMap` from a
    /// `FlatDistributions`.
    Eager(VersionMapEager),
    /// Some distributions might be fully materialized (i.e., by initializing
    /// a `VersionMap` with a `FlatDistributions`), but some distributions
    /// might still be in their "raw" `SimpleDetailMetadata` format. In this case, a
    /// `PrioritizedDist` isn't actually created in memory until the
    /// specific version has been requested.
    Lazy(VersionMapLazy),
}

/// A map from versions to distributions that are fully materialized in memory.
#[derive(Debug)]
struct VersionMapEager {
    /// A map from version to distribution.
    map: BTreeMap<Version, PrioritizedDist>,
    /// Whether the version map contains at least one local version.
    local: bool,
}

/// An entry in the immutable lazy version index.
#[derive(Debug)]
struct VersionMapLazyEntry {
    version: Version,
    dist: LazyPrioritizedDist,
}

/// A compact immutable version index, ordered by native PEP 440 versions.
#[derive(Debug)]
struct VersionMapLazyIndex {
    entries: Vec<VersionMapLazyEntry>,
}

impl VersionMapLazyIndex {
    /// Merge the sorted flat index into the sorted simple entries in one pass.
    fn merge_flat(self, flat_index: FlatDistributions) -> Self {
        let flat_count = flat_index.iter().size_hint().0;
        let mut merged = Vec::with_capacity(self.entries.len() + flat_count);
        let mut simple = self.entries.into_iter().peekable();
        let mut flat = flat_index.into_iter().peekable();
        let flat_entry = |(version, dist)| VersionMapLazyEntry {
            version,
            dist: LazyPrioritizedDist {
                flat: Some(dist),
                simple: None,
            },
        };
        while let (Some(simple_entry), Some((flat_version, _))) = (simple.peek(), flat.peek()) {
            match simple_entry.version.cmp(flat_version) {
                std::cmp::Ordering::Less => {
                    if let Some(entry) = simple.next() {
                        merged.push(entry);
                    }
                }
                std::cmp::Ordering::Greater => {
                    if let Some(entry) = flat.next() {
                        merged.push(flat_entry(entry));
                    }
                }
                std::cmp::Ordering::Equal => {
                    if let (Some(mut entry), Some((_, dist))) = (simple.next(), flat.next()) {
                        entry.dist.flat = Some(dist);
                        merged.push(entry);
                    }
                }
            }
        }
        merged.extend(simple);
        merged.extend(flat.map(flat_entry));

        Self { entries: merged }
    }

    fn get(&self, version: &Version) -> Option<&VersionMapLazyEntry> {
        let index = self
            .entries
            .binary_search_by(|entry| entry.version.cmp(version))
            .ok()?;
        self.entries.get(index)
    }

    fn keys(&self) -> impl DoubleEndedIterator<Item = &Version> {
        self.entries.iter().map(|entry| &entry.version)
    }

    fn range(&self, range: BoundingRange<'_>) -> &[VersionMapLazyEntry] {
        self.entries.get(self.bounds(range)).unwrap_or_default()
    }

    fn bounds(&self, range: BoundingRange<'_>) -> Range<usize> {
        let start = match range.min {
            Bound::Included(version) => self
                .entries
                .partition_point(|entry| entry.version < *version),
            Bound::Excluded(version) => self
                .entries
                .partition_point(|entry| entry.version <= *version),
            Bound::Unbounded => 0,
        };
        let end = match range.max {
            Bound::Included(version) => self
                .entries
                .partition_point(|entry| entry.version <= *version),
            Bound::Excluded(version) => self
                .entries
                .partition_point(|entry| entry.version < *version),
            Bound::Unbounded => self.entries.len(),
        };
        start..end
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// A map that lazily materializes some prioritized distributions upon access.
///
/// The idea here is that some packages have a lot of versions published, and
/// needing to materialize a full `VersionMap` with all corresponding metadata
/// for every version in memory is expensive. Since a `SimpleDetailMetadata` can be
/// materialized with very little cost (via `rkyv` in the warm cached case),
/// avoiding another conversion step into a fully filled out `VersionMap` can
/// provide substantial savings in some cases.
#[derive(Debug)]
struct VersionMapLazy {
    /// The normalized package name used to reconstruct cached wheel filenames.
    package_name: PackageName,
    /// An immutable archive-order index from version to possibly-initialized distribution.
    map: VersionMapLazyIndex,
    /// Whether the version map contains at least one local version.
    local: bool,
    /// The raw simple metadata from which `PrioritizedDist`s should
    /// be constructed.
    simple_metadata: OwnedArchive<SimpleDetailMetadata>,
    /// When true, wheels aren't allowed.
    no_binary: bool,
    /// When true, source dists aren't allowed.
    no_build: bool,
    /// The validated route from the canonical index to its physical endpoint.
    index_route: IndexRoute,
    /// The first invalid proxy artifact encountered during lazy materialization.
    proxy_mapping_error: OnceLock<ProxyIndexError>,
    /// The set of compatibility tags that determines whether a wheel is usable
    /// in the current environment.
    tags: Option<Tags>,
    /// Files newer than this timestamp are considered excluded, i.e., that they cannot be selected by the
    /// resolver.
    included_version_cutoff: Option<Timestamp>,
    /// Files newer than this timestamp are considered unavailable, i.e., that they do not exist.
    available_version_cutoff: Option<Timestamp>,
    /// Which yanked versions are allowed
    allowed_yanks: AllowedYanks,
    /// The hashes of allowed distributions.
    hasher: HashStrategy,
    /// The `requires-python` constraint for the resolution.
    requires_python: RequiresPython,
    /// The libc baselines required during universal resolution.
    minimum_libc_version: Option<MinimumLibcVersion>,
    /// Populated when widening needs the complete set of included versions.
    included: OnceLock<IncludedReleases>,
}

/// A registry artifact paired with its already-evaluated selection compatibility.
enum RegistryFileCandidate {
    Wheel(WheelFilename, WheelCompatibility),
    Source(SourceDistFilename, SourceDistCompatibility),
}

impl RegistryFileCandidate {
    fn is_compatible(&self) -> bool {
        match self {
            Self::Wheel(_, compatibility) => compatibility.is_compatible(),
            Self::Source(_, compatibility) => compatibility.is_compatible(),
        }
    }
}

/// Which resolver operations can use the positions in [`IncludedReleases`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheUsage {
    /// Selection must still visit an excluded release to warn about an undated file.
    WideningOnly,
    /// Selection can skip all excluded releases without suppressing a warning.
    WideningAndSelection,
}

/// The releases that pass the upload-time cutoff for range widening.
#[derive(Debug)]
enum IncludedReleases {
    /// Every release qualifies, so the version map already contains exactly the releases we need.
    All,
    /// At least one release was excluded. The positions refer to the full version map.
    Filtered {
        positions: Box<[usize]>,
        usage: CacheUsage,
    },
}

impl IncludedReleases {
    /// Return the candidates in the range, or `None` if selection must check for undated files.
    fn for_selection<'a>(
        &'a self,
        map: &'a VersionMapLazyIndex,
        range: BoundingRange<'_>,
    ) -> Option<impl DoubleEndedIterator<Item = &'a VersionMapLazyEntry>> {
        match self {
            Self::All => Some(either::Either::Left(map.range(range).iter())),
            Self::Filtered {
                usage: CacheUsage::WideningOnly,
                ..
            } => None,
            Self::Filtered {
                positions,
                usage: CacheUsage::WideningAndSelection,
            } => {
                let bounds = map.bounds(range);
                let start = positions.partition_point(|i| *i < bounds.start);
                let end = positions.partition_point(|i| *i < bounds.end);
                let selected = positions.get(start..end).unwrap_or_default();
                Some(either::Either::Right(
                    selected.iter().map(|i| &map.entries[*i]),
                ))
            }
        }
    }
}

/// How an upload-time cutoff applies to a single file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileInclusion {
    /// The file predates the cutoff. The availability cutoff also admits undated files.
    Included,
    /// The file was uploaded at or after the cutoff.
    TooNew,
    /// `--exclude-newer` rejects the file because the index omitted its upload time.
    MissingUploadTime,
}

impl VersionMapLazy {
    fn handle<'a>(
        &'a self,
        entry: &'a VersionMapLazyEntry,
    ) -> (&'a Version, VersionMapDistHandle<'a>) {
        let dist = VersionMapDistHandle {
            inner: VersionMapDistHandleInner::Lazy {
                lazy: self,
                dist: &entry.dist,
            },
        };
        (&entry.version, dist)
    }

    /// Returns the registry-provided metadata for the given version, if it exists.
    fn get_metadata(&self, version: &Version) -> Option<ResolutionMetadata> {
        let archived = self
            .map
            .get(version)
            .and_then(|entry| entry.dist.simple.as_ref())
            .and_then(|simple| self.simple_metadata.datum(simple.datum_index))
            .and_then(|datum| datum.metadata.as_deref())?;
        Some(
            rkyv::deserialize::<ResolutionMetadata, rkyv::rancor::Error>(archived)
                .expect("archived metadata always deserializes"),
        )
    }

    /// Returns the distribution for the given version, if it exists.
    fn get(&self, version: &Version) -> Option<&PrioritizedDist> {
        self.get_lazy(&self.map.get(version)?.dist)
    }

    fn upload_time_cutoff_ms(&self) -> Option<i64> {
        self.included_version_cutoff
            .or(self.available_version_cutoff)
            .map(Timestamp::as_millisecond)
    }

    /// Apply the cutoff to each wheel and source distribution without deserializing them.
    fn file_inclusions(
        &self,
        simple: &SimplePrioritizedDist,
        cutoff: i64,
    ) -> impl Iterator<Item = FileInclusion> {
        self.simple_metadata
            .datum(simple.datum_index)
            .into_iter()
            .flat_map(|datum| {
                let files = &datum.files;
                files.wheels.iter().chain(files.source_dists.iter())
            })
            .map(move |file| match file.upload_time_utc_ms() {
                Some(time) if time >= cutoff => FileInclusion::TooNew,
                None if self.included_version_cutoff.is_some() => FileInclusion::MissingUploadTime,
                _ => FileInclusion::Included,
            })
    }

    /// Returns an iterator over the versions with at least one file within the exclude-newer
    /// cutoffs, without materializing the distributions.
    fn included_versions(&self) -> impl DoubleEndedIterator<Item = &Version> {
        let Some(cutoff) = self.upload_time_cutoff_ms() else {
            return either::Either::Left(self.map.keys());
        };
        match self.included.get_or_init(|| self.included_releases(cutoff)) {
            IncludedReleases::All => either::Either::Left(self.map.keys()),
            IncludedReleases::Filtered { positions, .. } => {
                either::Either::Right(positions.iter().map(|i| &self.map.entries[*i].version))
            }
        }
    }

    /// Allocate positions only after the first exclusion. Earlier releases form a contiguous
    /// prefix, so we can recover their positions without rechecking their files.
    fn included_releases(&self, cutoff: i64) -> IncludedReleases {
        let mut usage = CacheUsage::WideningAndSelection;
        let mut is_included = |entry: &VersionMapLazyEntry| {
            // Flat-index files bypass both upload-time cutoffs.
            if entry.dist.flat.is_some() {
                return true;
            }
            let Some(simple) = &entry.dist.simple else {
                return false;
            };
            let mut has_undated_file = false;
            for inclusion in self.file_inclusions(simple, cutoff) {
                match inclusion {
                    FileInclusion::Included => return true,
                    FileInclusion::TooNew => {}
                    FileInclusion::MissingUploadTime => has_undated_file = true,
                }
            }
            if has_undated_file {
                usage = CacheUsage::WideningOnly;
            }
            false
        };

        let mut entries = self.map.entries.iter().enumerate();
        let Some((first_excluded, _)) = entries.find(|(_, entry)| !is_included(entry)) else {
            return IncludedReleases::All;
        };
        let positions = (0..first_excluded)
            .chain(entries.filter_map(|(i, entry)| is_included(entry).then_some(i)))
            .collect();
        IncludedReleases::Filtered { positions, usage }
    }

    /// Returns whether a version should be materialized during candidate selection.
    ///
    /// Missing upload times are retained here, even for `included_version_cutoff`, since
    /// materializing them is what emits the corresponding `exclude-newer` warning.
    fn any_file_materializable(&self, simple: &SimplePrioritizedDist) -> bool {
        let Some(cutoff) = self.upload_time_cutoff_ms() else {
            return true;
        };
        self.file_inclusions(simple, cutoff)
            .any(|inclusion| match inclusion {
                FileInclusion::Included | FileInclusion::MissingUploadTime => true,
                FileInclusion::TooNew => false,
            })
    }

    /// Given a reference to a possibly-initialized distribution that is in
    /// this lazy map, return the corresponding distribution.
    ///
    /// When both a flat and simple distribution are present internally, they
    /// are merged automatically.
    fn get_lazy<'p>(&'p self, lazy_dist: &'p LazyPrioritizedDist) -> Option<&'p PrioritizedDist> {
        match (&lazy_dist.flat, &lazy_dist.simple) {
            (Some(flat), Some(simple)) => self.get_simple(Some(flat), simple),
            (Some(flat), None) => Some(flat),
            (None, Some(simple)) => self.get_simple(None, simple),
            (None, None) => None,
        }
    }

    /// Given an optional starting point, return the final form of the
    /// given simple distribution. If it wasn't initialized yet, then this
    /// initializes it. If the distribution would otherwise be empty, this
    /// returns `None`.
    fn get_simple<'p>(
        &'p self,
        init: Option<&'p PrioritizedDist>,
        simple: &'p SimplePrioritizedDist,
    ) -> Option<&'p PrioritizedDist> {
        let get_or_init = || {
            let files = rkyv::deserialize::<VersionFiles, rkyv::rancor::Error>(
                &self
                    .simple_metadata
                    .datum(simple.datum_index)
                    .expect("index to lazy dist is correct")
                    .files,
            )
            .expect("archived version files always deserializes");
            let mut priority_dist = init.cloned().unwrap_or_default();
            for (filename, file) in files.all_entries(&self.package_name) {
                let filename = match filename {
                    IndexEntryFilename::DistFilename(filename) => filename,
                    IndexEntryFilename::VariantJson(filename) => {
                        if !priority_dist.variants_json().iter().any(|variants_json| {
                            &variants_json.index == self.index_route.canonical()
                        }) {
                            priority_dist.insert_variants_json(RegistryVariantsJson {
                                filename,
                                file,
                                index: self.index_route.canonical().clone(),
                            });
                        }
                        continue;
                    }
                };
                // Support resolving as if it were an earlier timestamp, at least as long files have
                // upload time information.
                let (excluded, upload_time) = if let Some(included_version_cutoff) =
                    &self.included_version_cutoff
                {
                    match file.upload_time_utc_ms.as_ref() {
                        Some(&upload_time)
                            if upload_time >= included_version_cutoff.as_millisecond() =>
                        {
                            trace!(
                                "Excluding `{}` (uploaded {upload_time}) due to exclude-newer ({included_version_cutoff})",
                                file.filename
                            );
                            (true, Some(upload_time))
                        }
                        None => {
                            warn_user_once!(
                                "`{}` is missing an upload date, but user provided: {included_version_cutoff}",
                                file.filename,
                            );
                            (true, None)
                        }
                        _ => (false, None),
                    }
                } else if let Some(available_version_cutoff) = &self.available_version_cutoff {
                    match file.upload_time_utc_ms.as_ref() {
                        Some(&upload_time)
                            if upload_time >= available_version_cutoff.as_millisecond() =>
                        {
                            trace!(
                                "Excluding `{}` (uploaded {upload_time}) due to available version cutoff ({available_version_cutoff})",
                                file.filename
                            );
                            (true, Some(upload_time))
                        }
                        _ => (false, None),
                    }
                } else {
                    (false, None)
                };

                // Prioritize amongst all available files.
                let yanked = file.yanked.as_deref();
                let hashes = file.hashes.clone();
                let candidate = match filename {
                    DistFilename::WheelFilename(filename) => {
                        let compatibility = self.wheel_compatibility(
                            &filename,
                            &filename.name,
                            &filename.version,
                            hashes.as_slice(),
                            yanked,
                            excluded,
                            upload_time,
                        );
                        RegistryFileCandidate::Wheel(filename, compatibility)
                    }
                    DistFilename::SourceDistFilename(filename) => {
                        let compatibility = self.source_dist_compatibility(
                            &filename,
                            hashes.as_slice(),
                            yanked,
                            excluded,
                            upload_time,
                        );
                        RegistryFileCandidate::Source(filename, compatibility)
                    }
                };

                let file = match self.index_route.canonicalize_file(file) {
                    Ok(file) => file,
                    Err(error) => {
                        // Files that cannot be selected do not need a valid proxy artifact URL.
                        if !candidate.is_compatible() {
                            continue;
                        }

                        if let Some(flat) = init {
                            return Some(flat.clone());
                        }

                        let _ = self.proxy_mapping_error.set(error);
                        return None;
                    }
                };

                match candidate {
                    RegistryFileCandidate::Wheel(filename, compatibility) => {
                        let dist = RegistryBuiltWheel {
                            filename,
                            file: Box::new(file),
                            index: self.index_route.canonical().clone(),
                            size_is_authoritative: false,
                        };
                        priority_dist.insert_built(
                            dist,
                            hashes,
                            compatibility,
                            self.minimum_libc_version,
                        );
                    }
                    RegistryFileCandidate::Source(filename, compatibility) => {
                        let dist = RegistrySourceDist {
                            name: filename.name.clone(),
                            version: filename.version.clone(),
                            ext: filename.extension,
                            file: Box::new(file),
                            index: self.index_route.canonical().clone(),
                            wheels: vec![],
                            size_is_authoritative: false,
                        };
                        priority_dist.insert_source(dist, hashes, compatibility);
                    }
                }
            }
            if priority_dist.is_empty() {
                None
            } else {
                Some(priority_dist)
            }
        };
        simple.dist.get_or_init(get_or_init).as_ref()
    }

    fn source_dist_compatibility(
        &self,
        filename: &SourceDistFilename,
        hashes: &[HashDigest],
        yanked: Option<&Yanked>,
        excluded: bool,
        upload_time: Option<i64>,
    ) -> SourceDistCompatibility {
        // Check if after upload time cutoff
        if excluded {
            return SourceDistCompatibility::Incompatible(IncompatibleSource::ExcludeNewer(
                upload_time,
            ));
        }

        // Check if builds are disabled
        if self.no_build {
            return SourceDistCompatibility::Incompatible(IncompatibleSource::NoBuild);
        }

        // Check if yanked
        if let Some(yanked) = yanked {
            if yanked.is_yanked()
                && !self
                    .allowed_yanks
                    .contains(&filename.name, &filename.version)
            {
                return SourceDistCompatibility::Incompatible(IncompatibleSource::Yanked(
                    yanked.clone(),
                ));
            }
        }

        // Check if the filename is PEP 625-compliant.
        // TODO: Strengthen this check more; right now we allow `.zip`
        // (which is not compliant) and we don't strictly
        // enforce the formatting rules for the name or version.
        if !filename.extension.is_pep625_compliant() {
            return SourceDistCompatibility::Incompatible(IncompatibleSource::NotPep625Filename);
        }

        let hash = HashComparison::compare(
            self.hasher
                .hashes_for_package(&filename.name, &filename.version)
                .filter(|hashes| !hashes.is_empty()),
            hashes,
        );

        SourceDistCompatibility::Compatible(hash)
    }

    fn wheel_compatibility(
        &self,
        filename: &WheelFilename,
        name: &PackageName,
        version: &Version,
        hashes: &[HashDigest],
        yanked: Option<&Yanked>,
        excluded: bool,
        upload_time: Option<i64>,
    ) -> WheelCompatibility {
        // Check if after upload time cutoff
        if excluded {
            return WheelCompatibility::Incompatible(IncompatibleWheel::ExcludeNewer(upload_time));
        }

        // Check if binaries are disabled
        if self.no_binary {
            return WheelCompatibility::Incompatible(IncompatibleWheel::NoBinary);
        }

        // Check if yanked
        if let Some(yanked) = yanked {
            if yanked.is_yanked() && !self.allowed_yanks.contains(name, version) {
                return WheelCompatibility::Incompatible(IncompatibleWheel::Yanked(yanked.clone()));
            }
        }

        if filename.variant().is_some() && !uv_preview::is_enabled(PreviewFeature::WheelVariants) {
            return WheelCompatibility::Incompatible(IncompatibleWheel::Tag(
                IncompatibleTag::Variant,
            ));
        }

        // Determine a compatibility for the wheel based on tags.
        let priority = if let Some(tags) = &self.tags {
            match filename.tag_compatibility(tags) {
                TagCompatibility::Incompatible(tag) => {
                    return WheelCompatibility::Incompatible(IncompatibleWheel::Tag(tag));
                }
                TagCompatibility::Compatible(priority) => Some(priority),
            }
        } else {
            // Check if the wheel is compatible with the `requires-python` (i.e., the Python
            // ABI tag is not less than the `requires-python` minimum version).
            if !self.requires_python.matches_wheel_tag(filename) {
                return WheelCompatibility::Incompatible(IncompatibleWheel::Tag(
                    IncompatibleTag::AbiPythonVersion,
                ));
            }
            None
        };

        let hash = HashComparison::compare(
            self.hasher
                .hashes_for_package(name, version)
                .filter(|hashes| !hashes.is_empty()),
            hashes,
        );

        WheelCompatibility::from_tag_priority(filename, hash, priority)
    }
}

/// Represents a possibly initialized [`PrioritizedDist`] for a package version.
#[derive(Debug)]
struct LazyPrioritizedDist {
    /// An eagerly constructed distribution from [`FlatDistributions`], if present.
    flat: Option<PrioritizedDist>,
    /// A lazy index into [`SimpleDetailMetadata`], if present.
    simple: Option<SimplePrioritizedDist>,
}

/// Represents a lazily initialized `PrioritizedDist`.
#[derive(Debug)]
struct SimplePrioritizedDist {
    /// An offset into `SimpleDetailMetadata` corresponding to a `SimpleMetadatum`.
    /// This provides access to a `VersionFiles` that is used to construct a
    /// `PrioritizedDist`.
    datum_index: usize,
    /// A lazily initialized distribution.
    ///
    /// Note that the `Option` does not represent the initialization state.
    /// The `Option` can be `None` even after initialization, for example,
    /// if initialization could not find any usable files from which to
    /// construct a distribution. (One easy way to effect this, at the time
    /// of writing, is to use `--exclude-newer 1900-01-01`.)
    dist: OnceLock<Option<PrioritizedDist>>,
}

/// A range that can be used to iterate over a subset of a [`BTreeMap`].
#[derive(Debug)]
struct BoundingRange<'a> {
    min: Bound<&'a Version>,
    max: Bound<&'a Version>,
}

impl<'a> From<&'a Ranges<Version>> for BoundingRange<'a> {
    fn from(value: &'a Ranges<Version>) -> Self {
        let (min, max) = value
            .bounding_range()
            .unwrap_or((Bound::Unbounded, Bound::Unbounded));
        Self { min, max }
    }
}

impl<'a> RangeBounds<Version> for BoundingRange<'a> {
    fn start_bound(&self) -> Bound<&'a Version> {
        self.min
    }

    fn end_bound(&self) -> Bound<&'a Version> {
        self.max
    }
}
