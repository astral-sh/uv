use std::str::FromStr;

use either::Either;
use rustc_hash::FxHashMap;
use tracing::trace;

use uv_distribution_types::{IndexUrl, InstalledDist, InstalledDistKind};
use uv_normalize::PackageName;
use uv_pep440::{Operator, Version};
use uv_pep508::{MarkerTree, VersionOrUrl};
use uv_pypi_types::{HashDigest, HashDigests, HashError};
use uv_requirements_txt::{RequirementEntry, RequirementsTxtRequirement};

use crate::ResolverEnvironment;
use crate::pubgrub::Range;
use crate::universal_marker::UniversalMarker;

#[derive(thiserror::Error, Debug)]
pub enum PreferenceError {
    #[error(transparent)]
    Hash(#[from] HashError),
}

/// A pinned requirement, as extracted from a `requirements.txt` file.
#[derive(Clone, Debug)]
pub struct Preference {
    name: PackageName,
    version: Version,
    /// The markers on the requirement itself (those after the semicolon).
    marker: MarkerTree,
    /// The index URL of the package, if any.
    index: PreferenceIndex,
    /// If coming from a package with diverging versions, the markers of the forks this preference
    /// is part of, otherwise `None`.
    fork_markers: Vec<UniversalMarker>,
    hashes: HashDigests,
    /// The source of the preference.
    source: PreferenceSource,
}

impl Preference {
    /// Create a [`Preference`] from a [`RequirementEntry`].
    pub fn from_entry(entry: RequirementEntry) -> Result<Option<Self>, PreferenceError> {
        let RequirementsTxtRequirement::Named(requirement) = entry.requirement else {
            return Ok(None);
        };

        let Some(VersionOrUrl::VersionSpecifier(specifier)) = requirement.version_or_url.as_ref()
        else {
            trace!("Excluding {requirement} from preferences due to non-version specifier");
            return Ok(None);
        };

        let [specifier] = specifier.as_ref() else {
            trace!("Excluding {requirement} from preferences due to multiple version specifiers");
            return Ok(None);
        };

        if *specifier.operator() != Operator::Equal {
            trace!("Excluding {requirement} from preferences due to inexact version specifier");
            return Ok(None);
        }

        // A false marker cannot select this pin, even during universal resolution.
        // Resolving a variant alternative can also leave only an unrequested extra.
        // TODO(konsti): Check extras on all output pins. If parsing already simplified
        // a variant expression to an extra-only marker, universal resolution reuses the pin.
        let marker = requirement.marker.resolve_variants_off();
        if marker.is_false()
            || (marker != requirement.marker && !marker.evaluate_optional_environment(None, &[]))
        {
            return Ok(None);
        }

        Ok(Some(Self {
            name: requirement.name,
            version: specifier.version().clone(),
            marker,
            // `requirements.txt` doesn't have fork annotations.
            fork_markers: vec![],
            // `requirements.txt` doesn't allow a requirement to specify an explicit index.
            index: PreferenceIndex::Any,
            hashes: entry
                .hashes
                .iter()
                .map(String::as_str)
                .map(HashDigest::from_str)
                .collect::<Result<_, _>>()?,
            source: PreferenceSource::RequirementsTxt,
        }))
    }

    /// Create a preference for a version recorded in a lockfile.
    pub fn from_locked(
        name: PackageName,
        version: Version,
        index: Option<IndexUrl>,
        fork_markers: Vec<UniversalMarker>,
    ) -> Self {
        Self {
            name,
            version,
            marker: MarkerTree::TRUE,
            index: PreferenceIndex::from(index),
            fork_markers,
            hashes: HashDigests::empty(),
            source: PreferenceSource::Lock,
        }
    }

    /// Create a [`Preference`] from an installed distribution.
    pub fn from_installed(dist: &InstalledDist) -> Option<Self> {
        let InstalledDistKind::Registry(dist) = &dist.kind else {
            return None;
        };
        Some(Self {
            name: dist.name.clone(),
            version: dist.version.clone(),
            marker: MarkerTree::TRUE,
            index: PreferenceIndex::Any,
            fork_markers: vec![],
            hashes: HashDigests::empty(),
            source: PreferenceSource::Environment,
        })
    }

    /// Return the [`PackageName`] of the package for this [`Preference`].
    pub fn name(&self) -> &PackageName {
        &self.name
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PreferenceIndex {
    /// The preference should match to any index.
    Any,
    /// The preference should match to an implicit index.
    Implicit,
    /// The preference should match to a specific index.
    Explicit(IndexUrl),
}

impl PreferenceIndex {
    /// Returns `true` if the preference matches the given explicit [`IndexUrl`].
    fn matches(&self, index: &IndexUrl) -> bool {
        match self {
            Self::Any => true,
            Self::Implicit => false,
            Self::Explicit(preference) => {
                // Preferences are stored in the lockfile without credentials, while the index URL
                // in locations such as `pyproject.toml` may contain credentials.
                *preference.url() == *index.without_credentials()
            }
        }
    }
}

impl From<Option<IndexUrl>> for PreferenceIndex {
    fn from(index: Option<IndexUrl>) -> Self {
        match index {
            Some(index) => Self::Explicit(index),
            None => Self::Implicit,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreferenceSource {
    /// The preference is from an installed package in the environment.
    Environment,
    /// The preference is from a `uv.ock` file.
    Lock,
    /// The preference is from a `requirements.txt` file.
    RequirementsTxt,
    /// The preference is from the current solve.
    Resolver,
}

#[derive(Debug, Clone)]
struct Entry {
    marker: UniversalMarker,
    index: PreferenceIndex,
    pin: Pin,
    source: PreferenceSource,
}

/// A set of pinned packages that should be preserved during resolution, if possible.
///
/// The marker is the marker of the fork that resolved to the pin, if any.
///
/// Preferences should be prioritized first by whether their marker matches and then by the order
/// they are stored, so that a lockfile has higher precedence than sibling forks.
#[derive(Debug, Clone, Default)]
pub struct Preferences(FxHashMap<PackageName, Vec<Entry>>);

impl Preferences {
    /// Create a map of pinned packages from an iterator of [`Preference`] entries.
    ///
    /// The provided [`ResolverEnvironment`] will be used to filter the preferences
    /// to an applicable subset.
    pub fn from_iter(
        preferences: impl IntoIterator<Item = Preference>,
        env: &ResolverEnvironment,
    ) -> Self {
        let mut map = FxHashMap::<PackageName, Vec<_>>::default();
        for preference in preferences {
            // Filter non-matching preferences when resolving for an environment.
            if let Some(markers) = env.marker_environment() {
                if !preference.marker.evaluate(markers, &[]) {
                    trace!("Excluding {preference} from preferences due to unmatched markers");
                    continue;
                }

                if !preference.fork_markers.is_empty() {
                    if !preference
                        .fork_markers
                        .iter()
                        .any(|marker| marker.evaluate_no_extras(markers))
                    {
                        trace!(
                            "Excluding {preference} from preferences due to unmatched fork markers"
                        );
                        continue;
                    }
                }
            }

            // Flatten the list of markers into individual entries.
            if preference.fork_markers.is_empty() {
                map.entry(preference.name).or_default().push(Entry {
                    marker: UniversalMarker::TRUE,
                    index: preference.index,
                    pin: Pin {
                        version: preference.version,
                        hashes: preference.hashes,
                    },
                    source: preference.source,
                });
            } else {
                for fork_marker in preference.fork_markers {
                    map.entry(preference.name.clone()).or_default().push(Entry {
                        marker: fork_marker,
                        index: preference.index.clone(),
                        pin: Pin {
                            version: preference.version.clone(),
                            hashes: preference.hashes.clone(),
                        },
                        source: preference.source,
                    });
                }
            }
        }

        // Keep equal versions in discovery order. Selection normally
        // visits higher versions first, and can stop at the first eligible pin.
        for entries in map.values_mut() {
            entries.sort_by(|a, b| b.pin.version().cmp(a.pin.version()));
        }
        Self(map)
    }

    /// Insert a preference after any entries for the same version.
    pub(crate) fn insert(
        &mut self,
        package_name: PackageName,
        index: Option<IndexUrl>,
        markers: UniversalMarker,
        pin: impl Into<Pin>,
        source: PreferenceSource,
    ) {
        let entries = self.0.entry(package_name).or_default();
        let pin = pin.into();
        let end = entries.partition_point(|e| e.pin.version >= pin.version);
        entries.insert(
            end,
            Entry {
                marker: markers,
                index: PreferenceIndex::from(index),
                pin,
                source,
            },
        );
    }

    /// Returns an iterator over the preferences.
    pub(crate) fn iter(
        &self,
    ) -> impl Iterator<
        Item = (
            &PackageName,
            impl Iterator<Item = (&UniversalMarker, &PreferenceIndex, &Version)>,
        ),
    > {
        self.0.iter().map(|(name, preferences)| {
            (
                name,
                preferences
                    .iter()
                    .map(|entry| (&entry.marker, &entry.index, entry.pin.version())),
            )
        })
    }

    /// Iterate over eligible pins for a package, stopping as soon as the
    /// caller finds one it can use. Matching environments come first, then
    /// the requested version order, then discovery order.
    pub(crate) fn ranked<'a>(
        &'a self,
        package_name: &PackageName,
        range: &Range<Version>,
        index: Option<&IndexUrl>,
        env: &ResolverEnvironment,
        use_highest: impl FnOnce() -> bool,
    ) -> Option<impl Iterator<Item = (&'a Version, PreferenceSource)>> {
        let entries = self.0.get(package_name)?;
        let highest = entries.len() == 1 || use_highest();
        // Only compare markers if at least two pins match the index.
        // Visiting even one marker can be expensive on a deeply forked lock.
        let multiple = entries.len() > 1
            && index.is_none_or(|index| {
                entries
                    .iter()
                    .filter(|entry| entry.index.matches(index))
                    .nth(1)
                    .is_some()
            });
        let tiers: &[bool] = if multiple { &[true, false] } else { &[true] };
        Some(tiers.iter().flat_map(move |&matching| {
            let ordered = if highest {
                Either::Left(entries.iter())
            } else {
                // Reverse version order without reversing ties.
                Either::Right(
                    entries
                        .chunk_by(|a, b| a.pin.version == b.pin.version)
                        .rev()
                        .flatten(),
                )
            };
            ordered
                .filter(move |entry| {
                    range.contains(entry.pin.version())
                        && index.is_none_or(|index| entry.index.matches(index))
                        && (!multiple || matching == env.included_by_marker(entry.marker.pep508()))
                })
                .map(|entry| (entry.pin.version(), entry.source))
        }))
    }

    /// Return the hashes for a package, if the version matches that of the pin.
    pub(crate) fn match_hashes(
        &self,
        package_name: &PackageName,
        version: &Version,
    ) -> Option<&[HashDigest]> {
        self.0
            .get(package_name)
            .into_iter()
            .flatten()
            .find(|entry| entry.pin.version() == version)
            .map(|entry| entry.pin.hashes())
    }
}

impl std::fmt::Display for Preference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}=={}", self.name, self.version)
    }
}

/// The pinned data associated with a package in a locked `requirements.txt` file (e.g., `flask==1.2.3`).
#[derive(Debug, Clone)]
pub(crate) struct Pin {
    version: Version,
    hashes: HashDigests,
}

impl Pin {
    /// Return the version of the pinned package.
    fn version(&self) -> &Version {
        &self.version
    }

    /// Return the hashes of the pinned package.
    fn hashes(&self) -> &[HashDigest] {
        self.hashes.as_slice()
    }
}

impl From<Version> for Pin {
    fn from(version: Version) -> Self {
        Self {
            version,
            hashes: HashDigests::empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    /// Test that [`PreferenceIndex::matches`] correctly ignores credentials when comparing URLs.
    ///
    /// This is relevant for matching lockfile preferences (stored without credentials)
    /// against index URLs from pyproject.toml (which may include usernames for auth).
    #[test]
    fn test_preference_index_matches_ignores_credentials() {
        // URL without credentials (as stored in lockfile)
        let index_without_creds = IndexUrl::from_str("https:/pypi_index.com/simple").unwrap();

        // URL with username (as specified in pyproject.toml)
        let index_with_username =
            IndexUrl::from_str("https://username@pypi_index.com/simple").unwrap();

        let preference = PreferenceIndex::Explicit(index_without_creds.clone());

        assert!(
            preference.matches(&index_with_username),
            "PreferenceIndex should match URLs that differ only in username"
        );
    }

    #[test]
    fn matching_pins_precede_fallbacks_in_both_version_orders() {
        let env = ResolverEnvironment::universal(vec![]);
        let name: PackageName = "example".parse().expect("valid package name");
        let fallback = MarkerTree::FALSE;
        let matching = MarkerTree::TRUE;
        let pin = |(version, marker): (&str, _)| {
            Preference::from_locked(
                name.clone(),
                version.parse().expect("valid version"),
                None,
                vec![UniversalMarker::from_combined(marker)],
            )
        };
        let mut preferences = Preferences::from_iter(
            [
                ("3", fallback),
                ("1", matching),
                ("2", matching),
                ("0", fallback),
            ]
            .map(pin),
            &env,
        );
        // A completed fork supplies another pin equal to the locked version.
        preferences.insert(
            name.clone(),
            None,
            UniversalMarker::TRUE,
            "2.0".parse::<Version>().expect("valid version"),
            PreferenceSource::Resolver,
        );
        let ranked = |highest, range: Range<_>| {
            preferences
                .ranked(&name, &range, None, &env, || highest)
                .expect("pinned package")
                .map(|(v, _)| v.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ranked(true, Range::full()), ["2", "2.0", "1", "3", "0"]);
        assert_eq!(ranked(false, Range::full()), ["1", "2", "2.0", "0", "3"]);
        let only_two = Range::singleton("2".parse::<Version>().expect("valid version"));
        assert_eq!(ranked(false, only_two), ["2", "2.0"]);
    }
}
