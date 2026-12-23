use std::str::FromStr;
use std::sync::Arc;

use either::Either;
use rustc_hash::{FxHashMap, FxHashSet};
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

#[derive(Debug, Clone, PartialEq, Eq)]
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

/// Pinned versions to reuse during resolution when possible.
///
/// Each package's pins are stored in descending version order. For equal versions, we keep
/// the lockfile's pins ahead of any pins added later by sibling forks.
#[derive(Debug, Clone, Default)]
pub struct Preferences(FxHashMap<PackageName, Arc<PackagePreferences>>);

/// The pins for one package, shared by the solver and pending prefetches.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackagePreferences {
    entries: Vec<Entry>,
}

impl Preferences {
    /// Create a map of pinned packages from an iterator of [`Preference`] entries.
    ///
    /// The provided [`ResolverEnvironment`] will be used to filter the preferences
    /// to an applicable subset.
    pub fn from_iter(
        preferences: impl IntoIterator<Item = Preference>,
        env: &ResolverEnvironment,
    ) -> Self {
        let mut map = FxHashMap::<PackageName, Arc<PackagePreferences>>::default();
        for mut preference in preferences {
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
            let entries = &mut Arc::make_mut(map.entry(preference.name).or_default()).entries;
            if preference.fork_markers.is_empty() {
                entries.push(Entry {
                    marker: UniversalMarker::TRUE,
                    index: preference.index,
                    pin: Pin {
                        version: preference.version,
                        hashes: preference.hashes,
                    },
                    source: preference.source,
                });
            } else {
                // Once we've filtered by environment, only the PEP 508 marker affects
                // how we rank this pin. Keep the first occurrence of each marker, even
                // if it appears in several forks with different conflicting extras.
                if preference.fork_markers.len() > 1 {
                    let mut seen = FxHashSet::default();
                    preference
                        .fork_markers
                        .retain(|marker| seen.insert(marker.pep508()));
                }

                for fork_marker in preference.fork_markers {
                    entries.push(Entry {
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

        // Sort once here, since many forks can look up the same package.
        for entries in map.values_mut() {
            Arc::make_mut(entries)
                .entries
                .sort_by(|a, b| b.pin.version().cmp(a.pin.version()));
        }

        Self(map)
    }

    /// Record the version selected by a completed fork for use by later forks.
    ///
    /// Only deduplicate pins from completed forks. A prerelease pinned in the
    /// lockfile can be eligible even when the same version from another fork isn't.
    pub(crate) fn insert_fork(
        &mut self,
        package_name: PackageName,
        index: Option<IndexUrl>,
        marker: UniversalMarker,
        version: &Version,
    ) {
        // Bound the search when many forks pick the same version with different
        // markers. Missing an older duplicate just means we store another copy.
        const LOOKBACK: usize = 32;

        let preferences = self.0.entry(package_name).or_default();
        let entries = &preferences.entries;
        let index = PreferenceIndex::from(index);

        // Insert after ties to preserve discovery order. Within each version, pins
        // from completed forks follow all the initial preferences.
        let end = entries.partition_point(|entry| entry.pin.version() >= version);
        for entry in entries[..end].iter().rev().take(LOOKBACK) {
            if entry.pin.version() != version || entry.source != PreferenceSource::Resolver {
                break;
            }

            // Ranking only considers the PEP 508 marker, so conflicting extras can
            // share a pin. Version equality ignores trailing zeros, but we still
            // want to distinguish `1.0` from `1.0.0`.
            if entry.marker.pep508() == marker.pep508()
                && entry.index == index
                && entry.pin.version.release().len() == version.release().len()
            {
                return;
            }
        }

        Arc::make_mut(preferences).entries.insert(
            end,
            Entry {
                marker,
                index,
                pin: version.clone().into(),
                source: PreferenceSource::Resolver,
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
                    .entries
                    .iter()
                    .map(|entry| (&entry.marker, &entry.index, entry.pin.version())),
            )
        })
    }

    pub(crate) fn get(&self, name: &PackageName) -> Option<&PackagePreferences> {
        self.0.get(name).map(Arc::as_ref)
    }

    /// Capture the pins available to the fork requesting a prefetch.
    ///
    /// The solver can finish a fork while the fetcher waits for the index. If
    /// [`Self::insert_fork`] adds a pin, it copies the shared list so the pending
    /// request still sees the pins it started with.
    pub(crate) fn snapshot(&self, name: &PackageName) -> Option<Arc<PackagePreferences>> {
        self.0.get(name).cloned()
    }

    /// Return the hashes for a package, if the version matches that of the pin.
    pub(crate) fn match_hashes(
        &self,
        package_name: &PackageName,
        version: &Version,
    ) -> Option<&[HashDigest]> {
        self.get(package_name)?
            .entries
            .iter()
            .find(|entry| entry.pin.version() == version)
            .map(|entry| entry.pin.hashes())
    }
}

impl PackagePreferences {
    /// Iterate over pins that satisfy the version range and index, in order of preference.
    ///
    /// Try pins whose markers overlap the current fork first, then fall back to the others.
    /// Within each group, use the requested version order and break ties in discovery order.
    pub(crate) fn ranked<'a>(
        &'a self,
        range: &Range<Version>,
        index: Option<&IndexUrl>,
        env: &ResolverEnvironment,
        use_highest: impl FnOnce() -> bool,
    ) -> impl Iterator<Item = (&'a Version, PreferenceSource)> {
        let entries = &self.entries;

        let ordered = if entries.len() == 1 || use_highest() {
            Either::Left(entries.iter())
        } else {
            // To try lower versions first, reverse the order of the groups. Within each
            // version, the lockfile's pin should still come before a sibling fork's pin.
            Either::Right(
                entries
                    .chunk_by(|a, b| a.pin.version == b.pin.version)
                    .rev()
                    .flatten(),
            )
        };

        let eligible = ordered.filter(move |entry| {
            range.contains(entry.pin.version())
                && index.is_none_or(|index| entry.index.matches(index))
        });

        // Marker checks can be expensive. Skip them when at most one pin matches the
        // index, since there's nothing to rank.
        let multiple_pins = entries.len() > 1
            && index.is_none_or(|index| {
                entries
                    .iter()
                    .filter(|entry| entry.index.matches(index))
                    .nth(1)
                    .is_some()
            });

        // A second pass can check the same marker twice, but we only need it if the
        // caller exhausts the matching pins. Often the first match is enough.
        let ranked = if multiple_pins {
            let matching = eligible
                .clone()
                .filter(move |entry| env.included_by_marker(entry.marker.pep508()));
            let fallbacks =
                eligible.filter(move |entry| !env.included_by_marker(entry.marker.pep508()));

            Either::Right(matching.chain(fallbacks))
        } else {
            Either::Left(eligible)
        };

        ranked.map(|entry| (entry.pin.version(), entry.source))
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

    /// The CPU and GPU forks prefer the same pin on Python 3.12 and later.
    /// Keep the first marker for that range and the separate marker for older Python.
    #[test]
    fn test_deduplicate_fork_markers() -> Result<(), Box<dyn std::error::Error>> {
        let cpu = UniversalMarker::from_combined(
            "python_version >= '3.12' and extra == 'extra-3-app-cpu'".parse()?,
        );
        let gpu = UniversalMarker::from_combined(
            "python_version >= '3.12' and extra == 'extra-3-app-gpu'".parse()?,
        );
        let older = UniversalMarker::from_combined("python_version < '3.12'".parse()?);

        let pin =
            Preference::from_locked("foo".parse()?, "1.0".parse()?, None, vec![cpu, gpu, older]);
        let preferences = Preferences::from_iter([pin], &ResolverEnvironment::universal(vec![]));

        let (_, entries) = preferences.iter().next().expect("one locked package");
        let markers = entries.map(|(marker, ..)| *marker).collect::<Vec<_>>();
        assert_eq!(markers, [cpu, older]);

        Ok(())
    }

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
}
