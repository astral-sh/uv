use std::collections::Bound;
use std::sync::{Arc, OnceLock};

use jiff::Timestamp;
use pubgrub::Ranges;
use rkyv::primitive::FixedUsize;
use tracing::{instrument, trace};

use uv_client::{OwnedArchive, SimpleDetailMetadata, VersionFiles};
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

use crate::flat_index::{FlatDistributions, FlatVersions};
use crate::prioritized_distribution::{
    HashComparison, IncompatibleSource, IncompatibleWheel, PrioritizedDist, RegistryVariantsJson,
    SourceDistCompatibility, WheelCompatibility,
};
use crate::yanks::AllowedYanks;

/// A map from versions to distributions.
#[derive(Debug)]
pub struct VersionMap {
    map: VersionMapLazyIndex,
    local: bool,
    simple: Option<SimpleVersions>,
    flat: Option<Arc<FlatVersions>>,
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
        simple_metadata: Arc<OwnedArchive<SimpleDetailMetadata>>,
        package_name: &PackageName,
        index_route: IndexRoute,
        tags: Option<Tags>,
        requires_python: RequiresPython,
        allowed_yanks: AllowedYanks,
        hasher: HashStrategy,
        included_version_cutoff: Option<Timestamp>,
        available_version_cutoff: Option<Timestamp>,
        flat: Option<Arc<FlatVersions>>,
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
                source: VersionSource::Simple(
                    FixedUsize::try_from(datum_index).expect("index fits archived vector length"),
                ),
                dist: OnceLock::new(),
            });
        }
        let mut map = VersionMapLazyIndex { entries };
        if let Some(flat) = &flat {
            map = map.merge_flat(flat);
        }
        Self {
            map,
            local,
            flat,
            simple: Some(SimpleVersions {
                package_name: package_name.clone(),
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
            }),
        }
    }

    /// Construct a flat-only map with a resolver-local slot for each version.
    pub(crate) fn from_flat(flat: Arc<FlatVersions>) -> Self {
        let entries = flat
            .versions()
            .cloned()
            .map(VersionMapLazyEntry::flat)
            .collect();
        let map = VersionMapLazyIndex { entries };
        let local = map.keys().any(Version::is_local);
        Self {
            local,
            map,
            simple: None,
            flat: Some(flat),
        }
    }

    /// Return the registry-provided metadata for the given version, if any.
    pub(crate) fn get_metadata(&self, version: &Version) -> Option<ResolutionMetadata> {
        let index = self.map.get(version)?.source.simple()?;
        let archived = self
            .simple
            .as_ref()?
            .simple_metadata
            .datum(index as usize)?
            .metadata
            .as_deref()?;
        Some(
            rkyv::deserialize::<ResolutionMetadata, rkyv::rancor::Error>(archived)
                .expect("archived metadata always deserializes"),
        )
    }

    /// Return the prioritized distribution for the given version, if any.
    pub(crate) fn get(&self, version: &Version) -> Option<&PrioritizedDist> {
        self.get_lazy(self.map.get(version)?)
    }

    /// Materialize only the requested version, merging flat files before registry files.
    fn get_lazy<'p>(&'p self, entry: &'p VersionMapLazyEntry) -> Option<&'p PrioritizedDist> {
        match entry.source {
            VersionSource::Flat => entry
                .dist
                .get_or_init(|| {
                    self.flat
                        .as_ref()
                        .map(|flat| flat.prioritize(&entry.version))
                })
                .as_ref(),
            VersionSource::Simple(index) => self.simple.as_ref()?.get_simple(entry, index, None),
            VersionSource::Both(index) => {
                self.simple
                    .as_ref()?
                    .get_simple(entry, index, self.flat.as_deref())
            }
        }
    }

    /// Return an iterator over the versions in this map.
    pub(crate) fn versions(&self) -> impl DoubleEndedIterator<Item = &Version> {
        self.map.keys()
    }

    /// Returns versions with at least one file not excluded by an upload-time cutoff, in ascending
    /// order.
    ///
    /// Versions unavailable for other reasons remain present so callers receive a conservative
    /// superset of selectable versions. These reasons include yanks, hashes, `requires-python`,
    /// and `--no-binary` or `--no-build` policies. Flat-index versions bypass upload-time cutoffs
    /// because their files do not carry upload times.
    pub(crate) fn included_versions(&self) -> impl DoubleEndedIterator<Item = &Version> {
        self.map.entries.iter().filter_map(move |entry| {
            let included = match entry.source {
                VersionSource::Flat | VersionSource::Both(_) => true,
                VersionSource::Simple(index) => self.simple.as_ref()?.any_file_included(index),
            };
            included.then_some(&entry.version)
        })
    }

    /// Return the index URL where this package came from.
    pub(crate) fn index(&self) -> Option<&IndexUrl> {
        Some(self.simple.as_ref()?.index_route.canonical())
    }

    /// Return an example of a wheel name rejected by this index.
    pub(crate) fn mismatched_wheel_name(&self) -> Option<PackageName> {
        self.simple
            .as_ref()?
            .simple_metadata
            .mismatched_wheel_name()
    }

    /// Return any proxy artifact mapping error encountered during lazy materialization.
    fn proxy_mapping_error(&self) -> Option<ProxyIndexError> {
        self.simple.as_ref()?.proxy_mapping_error.get().cloned()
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
        self.simple.as_ref()?.included_version_cutoff.as_ref()
    }

    /// Iterate over the bounding range without materializing the distributions.
    pub(crate) fn iter(
        &self,
        range: &Ranges<Version>,
    ) -> impl DoubleEndedIterator<Item = (&Version, VersionMapDistHandle<'_>)> {
        let entries = if let Some(version) = range.as_singleton() {
            self.map
                .get(version)
                .map(std::slice::from_ref)
                .unwrap_or_default()
        } else {
            self.map.range(range)
        };
        entries
            .iter()
            .map(|entry| (&entry.version, VersionMapDistHandle { map: self, entry }))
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
        self.iter(range).filter(|(_, dist)| dist.is_included())
    }

    /// Return the [`Hashes`] for the given version, if any.
    pub(crate) fn hashes(&self, version: &Version) -> Option<&[HashDigest]> {
        self.get(version).map(PrioritizedDist::hashes)
    }

    /// Returns the total number of distinct versions in this map, including unusable versions.
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// Returns `true` if the map contains at least one local version (e.g., `2.6.0+cpu`).
    pub(crate) fn local(&self) -> bool {
        self.local
    }
}

impl From<FlatDistributions> for VersionMap {
    fn from(flat_index: FlatDistributions) -> Self {
        let entries = flat_index
            .into_iter()
            .map(|(version, dist)| VersionMapLazyEntry {
                version,
                source: VersionSource::Flat,
                dist: OnceLock::from(Some(dist)),
            })
            .collect();
        let map = VersionMapLazyIndex { entries };
        let local = map.keys().any(Version::is_local);
        Self {
            local,
            map,
            simple: None,
            flat: None,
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
    map: &'a VersionMap,
    entry: &'a VersionMapLazyEntry,
}

impl<'a> VersionMapDistHandle<'a> {
    /// Returns whether this distribution can be considered for selection.
    fn is_included(&self) -> bool {
        match self.entry.source {
            VersionSource::Flat | VersionSource::Both(_) => true,
            VersionSource::Simple(index) => self
                .map
                .simple
                .as_ref()
                .is_some_and(|simple| simple.any_file_materializable(index)),
        }
    }

    /// Returns a prioritized distribution from this handle.
    pub(crate) fn prioritized_dist(&self) -> Option<&'a PrioritizedDist> {
        self.map.get_lazy(self.entry)
    }
}

/// Registry offsets fit in the archived vector length, keeping per-version slots compact.
/// Flat files are indexed by the entry's version.
#[derive(Debug, Clone, Copy)]
enum VersionSource {
    Flat,
    Simple(FixedUsize),
    Both(FixedUsize),
}

impl VersionSource {
    fn simple(self) -> Option<FixedUsize> {
        match self {
            Self::Flat => None,
            Self::Simple(index) | Self::Both(index) => Some(index),
        }
    }
}

/// An entry in the immutable lazy version index.
#[derive(Debug)]
struct VersionMapLazyEntry {
    version: Version,
    source: VersionSource,
    /// Materialization can return `None` if there are no usable files.
    dist: OnceLock<Option<PrioritizedDist>>,
}

impl VersionMapLazyEntry {
    fn flat(version: Version) -> Self {
        Self {
            version,
            source: VersionSource::Flat,
            dist: OnceLock::new(),
        }
    }
}

/// A compact immutable version index, ordered by native PEP 440 versions.
#[derive(Debug)]
struct VersionMapLazyIndex {
    entries: Vec<VersionMapLazyEntry>,
}

impl VersionMapLazyIndex {
    /// Merge the sorted flat index into the sorted simple entries in one pass.
    fn merge_flat(self, flat_index: &FlatVersions) -> Self {
        let mut flat = flat_index.versions().peekable();
        let mut merged = Vec::with_capacity(self.entries.len() + flat.len());
        for mut entry in self.entries {
            while let Some(version) = flat.next_if(|&version| version < &entry.version) {
                merged.push(VersionMapLazyEntry::flat(version.clone()));
            }
            if flat.next_if_eq(&&entry.version).is_some() {
                let index = entry
                    .source
                    .simple()
                    .expect("merging into a registry index");
                entry.source = VersionSource::Both(index);
            }
            merged.push(entry);
        }
        merged.extend(flat.cloned().map(VersionMapLazyEntry::flat));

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

    fn range(&self, range: &Ranges<Version>) -> &[VersionMapLazyEntry] {
        let (min, max) = range
            .bounding_range()
            .unwrap_or((Bound::Unbounded, Bound::Unbounded));
        let start = match min {
            Bound::Included(version) => self
                .entries
                .partition_point(|entry| entry.version < *version),
            Bound::Excluded(version) => self
                .entries
                .partition_point(|entry| entry.version <= *version),
            Bound::Unbounded => 0,
        };
        let end = match max {
            Bound::Included(version) => self
                .entries
                .partition_point(|entry| entry.version <= *version),
            Bound::Excluded(version) => self
                .entries
                .partition_point(|entry| entry.version < *version),
            Bound::Unbounded => self.entries.len(),
        };
        self.entries.get(start..end).unwrap_or_default()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Registry metadata and the current resolver's compatibility policies.
#[derive(Debug)]
struct SimpleVersions {
    /// The normalized package name used to reconstruct cached wheel filenames.
    package_name: PackageName,
    /// The raw simple metadata from which `PrioritizedDist`s should
    /// be constructed.
    simple_metadata: Arc<OwnedArchive<SimpleDetailMetadata>>,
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

impl SimpleVersions {
    /// Returns whether at least one file keeps this version inside the candidate universe.
    ///
    /// This mirrors the per-file cutoff handling in [`Self::get_simple`] without materializing the
    /// distribution, including the two cutoff modes' distinct handling of missing upload times.
    fn any_file_included(&self, datum_index: FixedUsize) -> bool {
        if self.included_version_cutoff.is_none() && self.available_version_cutoff.is_none() {
            return true;
        }
        let Some(datum) = self.simple_metadata.datum(datum_index as usize) else {
            return false;
        };
        let files = &datum.files;
        files
            .wheels
            .iter()
            .chain(files.source_dists.iter())
            .any(|file| {
                let upload_time = file.upload_time_utc_ms();
                let excluded = if let Some(cutoff) = &self.included_version_cutoff {
                    upload_time.is_none_or(|t| t >= cutoff.as_millisecond())
                } else if let Some(cutoff) = &self.available_version_cutoff {
                    upload_time.is_some_and(|t| t >= cutoff.as_millisecond())
                } else {
                    false
                };
                !excluded
            })
    }

    /// Returns whether a version should be materialized during candidate selection.
    ///
    /// Missing upload times are retained here, even for `included_version_cutoff`, since
    /// materializing them is what emits the corresponding `exclude-newer` warning.
    fn any_file_materializable(&self, datum_index: FixedUsize) -> bool {
        let Some(cutoff) = self
            .included_version_cutoff
            .as_ref()
            .or(self.available_version_cutoff.as_ref())
        else {
            return true;
        };
        let Some(datum) = self.simple_metadata.datum(datum_index as usize) else {
            return false;
        };
        datum
            .files
            .wheels
            .iter()
            .chain(datum.files.source_dists.iter())
            .any(|file| {
                file.upload_time_utc_ms()
                    .is_none_or(|upload_time| upload_time < cutoff.as_millisecond())
            })
    }

    /// Merge the registry files into the flat-index distribution, if any.
    fn get_simple<'p>(
        &self,
        entry: &'p VersionMapLazyEntry,
        datum_index: FixedUsize,
        flat: Option<&FlatVersions>,
    ) -> Option<&'p PrioritizedDist> {
        let get_or_init = || {
            let files = rkyv::deserialize::<VersionFiles, rkyv::rancor::Error>(
                &self
                    .simple_metadata
                    .datum(datum_index as usize)
                    .expect("index to lazy dist is correct")
                    .files,
            )
            .expect("archived version files always deserializes");
            let mut priority_dist = flat
                .map(|flat| flat.prioritize(&entry.version))
                .unwrap_or_default();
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

                        if let Some(flat) = flat {
                            return Some(flat.prioritize(&entry.version));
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
        entry.dist.get_or_init(get_or_init).as_ref()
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
