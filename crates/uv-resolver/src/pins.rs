use std::collections::hash_map::Entry;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use uv_distribution_types::{Dist, DistributionId, Identifier, IndexUrl, ResolvedDist};
use uv_normalize::PackageName;
use uv_pep440::Version;

use crate::ResolveError;
use crate::candidate_selector::Candidate;
use crate::prioritized_distribution::CompatibleDist;
use crate::resolver::{RegisteredMetadata, RegisteredVariantsJson};

#[derive(Clone, Debug)]
enum FilePin<'index> {
    Registry {
        /// The concrete distribution chosen for installation and locking.
        dist: ResolvedDist,
        /// The concrete distribution whose metadata is used during resolution.
        metadata: PinMetadata<'index>,
        /// The index-level variant metadata for the selected package version.
        variants_json: Option<RegisteredVariantsJson<'index>>,
    },
    Url(RegisteredMetadata<'index>),
}

#[derive(Clone, Debug)]
enum PinMetadata<'index> {
    /// Proxy selection and direct-only resolution do not require a metadata request.
    Unrequested(DistributionId),
    Registered(RegisteredMetadata<'index>),
}

/// The artifacts and metadata selected for package versions within a fork.
#[derive(Clone, Debug, Default)]
pub(crate) struct FilePins<'index>(FxHashMap<(PackageName, Version), FilePin<'index>>);

impl<'index> FilePins<'index> {
    /// Return the package name for each pinned version.
    pub(crate) fn names(&self) -> impl Iterator<Item = &PackageName> {
        self.0.keys().map(|(name, _)| name)
    }

    /// Capture the registry files already pinned after a split or backjump.
    ///
    /// If we can't compare every pin outside the workspace, we need to resolve
    /// the remaining packages in this fork.
    pub(crate) fn earlier(&self, external: impl Fn(&PackageName) -> bool) -> Option<EarlierPins> {
        let mut pins = FxHashMap::default();
        for ((name, version), pin) in &self.0 {
            if external(name) {
                let file = EarlierFile::from_pin(pin)?;
                pins.insert((name.clone(), version.clone()), file);
            }
        }
        Some(EarlierPins(pins))
    }

    /// Pin a registry candidate, registering its metadata at most once in this fork.
    ///
    /// Within a fork, each `(name, version)` selects the same artifact. Proxy packages may pin it
    /// before its real package is selected; upgrade that pin when metadata is requested.
    pub(crate) fn insert(
        &mut self,
        candidate: &Candidate,
        dist: &CompatibleDist,
        variants_json: Option<RegisteredVariantsJson<'index>>,
        request: Option<impl FnOnce() -> Result<RegisteredMetadata<'index>, ResolveError>>,
    ) -> Result<(), ResolveError> {
        match self
            .0
            .entry((candidate.name().clone(), candidate.version().clone()))
        {
            Entry::Occupied(mut entry) => {
                if let FilePin::Registry {
                    variants_json: pinned_variants_json,
                    ..
                } = entry.get_mut()
                    && pinned_variants_json.is_none()
                {
                    *pinned_variants_json = variants_json;
                }
                if let Some(request) = request
                    && let FilePin::Registry {
                        metadata: metadata @ PinMetadata::Unrequested(_),
                        ..
                    } = entry.get_mut()
                {
                    *metadata = PinMetadata::Registered(request()?);
                }
            }
            Entry::Vacant(entry) => {
                let metadata = if let Some(request) = request {
                    PinMetadata::Registered(request()?)
                } else {
                    PinMetadata::Unrequested(dist.for_resolution().distribution_id())
                };
                entry.insert(FilePin::Registry {
                    dist: dist.for_installation().to_owned(),
                    metadata,
                    variants_json,
                });
            }
        }
        Ok(())
    }

    /// Retain the metadata used to select a URL package's version.
    pub(crate) fn insert_url(
        &mut self,
        name: &PackageName,
        version: &Version,
        metadata: RegisteredMetadata<'index>,
    ) {
        self.0
            .entry((name.clone(), version.clone()))
            .or_insert(FilePin::Url(metadata));
    }

    /// Return the pinned registry artifact, if one exists.
    pub(crate) fn get(&self, name: &PackageName, version: &Version) -> Option<&ResolvedDist> {
        match self.0.get(&(name.clone(), version.clone()))? {
            FilePin::Registry { dist, .. } => Some(dist),
            FilePin::Url(_) => None,
        }
    }

    /// Return the registered metadata and the index that supplied the selected distribution.
    pub(crate) fn metadata(
        &self,
        name: &PackageName,
        version: &Version,
    ) -> Option<(&RegisteredMetadata<'index>, Option<&IndexUrl>)> {
        match self.0.get(&(name.clone(), version.clone()))? {
            FilePin::Registry {
                metadata: PinMetadata::Registered(metadata),
                dist,
                ..
            } => Some((metadata, dist.index())),
            FilePin::Url(metadata) => Some((metadata, None)),
            FilePin::Registry {
                metadata: PinMetadata::Unrequested(_),
                ..
            } => None,
        }
    }

    /// Return the variant metadata registered when selecting this package version.
    pub(crate) fn variants_json(
        &self,
        name: &PackageName,
        version: &Version,
    ) -> Option<&RegisteredVariantsJson<'index>> {
        match self.0.get(&(name.clone(), version.clone()))? {
            FilePin::Registry { variants_json, .. } => variants_json.as_ref(),
            FilePin::Url(_) => None,
        }
    }

    /// Return the pinned registry artifact and its metadata identity in a single lookup.
    pub(crate) fn dist_and_id(
        &self,
        name: &PackageName,
        version: &Version,
    ) -> Option<(&ResolvedDist, &DistributionId)> {
        match self.0.get(&(name.clone(), version.clone()))? {
            FilePin::Registry { dist, metadata, .. } => Some((
                dist,
                match metadata {
                    PinMetadata::Unrequested(id) => id,
                    PinMetadata::Registered(metadata) => metadata.id(),
                },
            )),
            FilePin::Url(_) => None,
        }
    }
}

/// The registry files already pinned when we start comparing forks.
#[derive(PartialEq, Eq)]
pub(crate) struct EarlierPins(FxHashMap<(PackageName, Version), EarlierFile>);

/// The file selected for installation can differ from the one that supplied
/// its metadata, so we compare both when deciding whether to reuse a solution.
#[derive(PartialEq, Eq)]
struct EarlierFile {
    artifact: Arc<Dist>,
    version: Option<Version>,
    metadata_id: DistributionId,
}

impl EarlierFile {
    fn from_pin(pin: &FilePin<'_>) -> Option<Self> {
        // Forks share metadata requests by distribution ID. Skip pins with
        // separate variant metadata, which the distribution ID doesn't cover.
        let FilePin::Registry {
            dist: ResolvedDist::Installable { dist, version },
            metadata: PinMetadata::Registered(metadata),
            variants_json: None,
        } = pin
        else {
            return None;
        };

        Some(Self {
            artifact: dist.clone(),
            version: version.clone(),
            metadata_id: metadata.id().clone(),
        })
    }
}
