use std::collections::{BTreeMap, hash_map::Entry};
use std::sync::Arc;

use pubgrub::Ranges;
use rustc_hash::FxHashMap;

use uv_distribution_types::{Dist, DistributionId, Identifier, IndexUrl, ResolvedDist};
use uv_normalize::PackageName;
use uv_pep440::Version;

use crate::ResolveError;
use crate::candidate_selector::Candidate;
use crate::prioritized_distribution::{CompatibleDist, RegistryVariantsJson};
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
pub(crate) struct FilePins<'index> {
    files: FxHashMap<(PackageName, Version), FilePin<'index>>,
    pub(crate) wheels: FxHashMap<(PackageName, Version), BTreeMap<Version, WheelChoice<'index>>>,
}

/// One range per required ABI dependency, with alternatives for that dependency combined.
pub(crate) type AbiRequirements = Vec<(PackageName, Ranges<Version>)>;

/// One possible installation artifact of a release with ABI-dependent wheels.
#[derive(Clone, Debug)]
pub(crate) struct WheelChoice<'index> {
    pub(crate) dist: Arc<Dist>,
    pub(crate) abi: AbiRequirements,
    pub(crate) variants_json: Option<RegistryVariantsJson>,
    pub(crate) metadata: Option<RegisteredMetadata<'index>>,
}

impl WheelChoice<'_> {
    pub(crate) fn new(dist: Arc<Dist>, abi: AbiRequirements) -> Self {
        Self {
            dist,
            abi,
            metadata: None,
            variants_json: None,
        }
    }
}

impl<'index> FilePins<'index> {
    /// Pin the solver's final wheel decision, including the metadata read for that wheel.
    pub(crate) fn pin_wheel(&mut self, name: &PackageName, release: &Version, rank: &Version) {
        let key = (name.clone(), release.clone());
        let choice = &self.wheels[&key][rank];
        self.files.insert(
            key,
            FilePin::Registry {
                dist: ResolvedDist::Installable {
                    dist: choice.dist.clone(),
                    version: Some(release.clone()),
                },
                metadata: choice.metadata.clone().map_or_else(
                    || PinMetadata::Unrequested(choice.dist.distribution_id()),
                    PinMetadata::Registered,
                ),
                variants_json: None,
            },
        );
    }

    /// Pin a registry candidate, registering its metadata at most once in this fork.
    ///
    /// A proxy may select a wheel before the runtime version is known. The first metadata
    /// request pins the artifact and its sidecar for that package version within the fork.
    pub(crate) fn insert(
        &mut self,
        candidate: &Candidate,
        dist: &CompatibleDist,
        variants_json: Option<RegisteredVariantsJson<'index>>,
        request: Option<impl FnOnce() -> Result<RegisteredMetadata<'index>, ResolveError>>,
    ) -> Result<(), ResolveError> {
        match self
            .files
            .entry((candidate.name().clone(), candidate.version().clone()))
        {
            Entry::Occupied(mut entry) => {
                if let Some(request) = request
                    && let FilePin::Registry {
                        metadata: PinMetadata::Unrequested(_),
                        ..
                    } = entry.get()
                {
                    entry.insert(FilePin::Registry {
                        dist: dist.for_installation().to_owned(),
                        metadata: PinMetadata::Registered(request()?),
                        variants_json,
                    });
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
        self.files
            .entry((name.clone(), version.clone()))
            .or_insert(FilePin::Url(metadata));
    }

    /// Return the pinned registry artifact, if one exists.
    pub(crate) fn get(&self, name: &PackageName, version: &Version) -> Option<&ResolvedDist> {
        match self.files.get(&(name.clone(), version.clone()))? {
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
        match self.files.get(&(name.clone(), version.clone()))? {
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
        match self.files.get(&(name.clone(), version.clone()))? {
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
        match self.files.get(&(name.clone(), version.clone()))? {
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
