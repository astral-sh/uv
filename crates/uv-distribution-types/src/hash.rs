use std::sync::Arc;

use uv_pypi_types::{HashAlgorithm, HashDigest, HashDigests, Hashes};
use uv_redacted::SafeUrl;

/// Hash checks that an archive must satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedHashes<'a> {
    checks: Arc<[HashCheck<'a>]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashCheck<'a> {
    Any(&'a [HashDigest]),
    Locked(&'a [HashDigest]),
    All(&'a [HashDigest]),
}

impl HashCheck<'_> {
    fn digests(&self) -> &[HashDigest] {
        match self {
            Self::Any(digests) | Self::Locked(digests) | Self::All(digests) => digests,
        }
    }

    fn satisfied_by(&self, predicate: impl Fn(&HashDigest) -> bool) -> bool {
        match self {
            Self::Any(digests) | Self::Locked(digests) => digests.iter().any(predicate),
            Self::All(digests) => !digests.is_empty() && digests.iter().all(predicate),
        }
    }
}

impl<'a> ExpectedHashes<'a> {
    pub fn none() -> Self {
        Self {
            checks: Arc::from([]),
        }
    }

    /// Match any digest. An empty list rejects the archive.
    pub fn any(digests: &'a [HashDigest]) -> Self {
        Self {
            checks: Arc::from([HashCheck::Any(digests)]),
        }
    }

    /// Restrict a registry file to the digests recorded by a previous resolution.
    pub fn locked(digests: &'a [HashDigest]) -> Self {
        Self {
            checks: Arc::from([HashCheck::Locked(digests)]),
        }
    }

    /// A locked digest leaves the index integrity check in effect. Explicit hashes
    /// take precedence except when downloading through a proxy.
    #[must_use]
    pub fn index_requirement(&self, is_proxy: bool, advertised: &'a [HashDigest]) -> Self {
        if is_proxy && advertised.is_empty() {
            // A proxy without index hashes must still pass the caller's checks on cache hits.
            return self.clone();
        }
        if !advertised.is_empty()
            && (is_proxy
                || self
                    .checks
                    .iter()
                    .all(|check| matches!(check, HashCheck::Locked(_))))
        {
            Self::all(advertised)
        } else {
            Self::none()
        }
    }

    /// Check a download or a cached file against every applicable requirement.
    #[must_use]
    pub fn with_index(&self, is_proxy: bool, advertised: &'a [HashDigest]) -> Self {
        self.index_requirement(is_proxy, advertised)
            .and(self.clone())
    }

    /// Match every digest. An empty list rejects the archive.
    pub fn all(digests: &'a [HashDigest]) -> Self {
        Self {
            checks: Arc::from([HashCheck::All(digests)]),
        }
    }

    /// Require both sets of expectations to match the same archive.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let mut checks = self.checks.to_vec();
        for check in other.checks.iter() {
            if !checks.contains(check) {
                checks.push(*check);
            }
        }
        Self {
            checks: checks.into(),
        }
    }

    /// Returns `true` if the archive has no hash checks.
    pub fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = &HashDigest> {
        self.checks.iter().flat_map(HashCheck::digests)
    }

    /// Whether one recorded digest is insufficient to represent these checks.
    pub fn requires_multiple_digests(&self) -> bool {
        self.iter()
            .next()
            .is_some_and(|digest| !self.matches(std::slice::from_ref(digest)))
    }

    /// Return the expected digests used for validation.
    pub fn digests(&self) -> Vec<HashDigest> {
        self.iter().cloned().collect()
    }

    /// Returns `true` if the given hashes pass every check.
    pub fn matches(&self, actual: &[HashDigest]) -> bool {
        self.first_mismatch(actual).is_none()
    }

    /// Return all expected digests from the first check that fails.
    pub fn first_mismatch(&self, actual: &[HashDigest]) -> Option<&[HashDigest]> {
        self.checks
            .iter()
            .find(|check| !check.satisfied_by(|digest| actual.contains(digest)))
            .map(HashCheck::digests)
    }

    /// Returns `true` if the given hashes cover the required algorithms, regardless of digest values.
    pub fn has_algorithms(&self, actual: &[HashDigest]) -> bool {
        self.checks.iter().all(|check| {
            check.satisfied_by(|digest| {
                actual
                    .iter()
                    .any(|hash| hash.algorithm() == digest.algorithm())
            })
        })
    }

    /// Return the algorithms needed for verification and any additional digests, sorted and deduplicated.
    pub fn algorithms_with(
        &self,
        extra: impl IntoIterator<Item = HashAlgorithm>,
    ) -> Vec<HashAlgorithm> {
        let mut algorithms: Vec<_> = self
            .iter()
            .map(HashDigest::algorithm)
            .chain(extra)
            .collect();
        algorithms.sort_unstable();
        algorithms.dedup();
        algorithms
    }
}

/// Archive hashes to collect or validate when fetching distribution metadata.
///
/// For example, `uv pip compile --generate-hashes` requests [`HashOutput::All`] with
/// [`ExpectedHashes::none`]:
///
/// - If the index provides a wheel's hash, metadata lookup uses [`ExpectedHashes::none`].
///   The resolver can record the index-provided hash without hashing the wheel.
/// - If the index provides no hashes, metadata lookup requests a SHA-256 hash of the wheel.
///
/// If source metadata requires a build and `expected` contains expected hashes, the fetcher
/// instead uses [`ExpectedHashes::any`] or [`ExpectedHashes::all`] to check the archive
/// before running the backend. Those expected hashes take precedence over collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveHashOptions<'a> {
    /// Which missing hashes to collect for the resolution.
    pub output: HashOutput,
    /// Expected hashes to validate before source builds. Wheel validation is deferred to installation.
    pub expected: ExpectedHashes<'a>,
}

impl ArchiveHashOptions<'_> {
    /// Return which missing hashes to collect, giving explicit archive checks precedence.
    pub fn output_for_missing_hashes(&self) -> HashOutput {
        if self.expected.is_empty() {
            self.output
        } else {
            HashOutput::None
        }
    }
}

/// Which artifacts need hashes in the resolution output.
///
/// Reuse declared hashes when available; otherwise, compute a SHA-256 hash from the archive.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HashOutput {
    /// Do not collect hashes during resolution.
    #[default]
    None,
    /// Supply hashes for non-registry distributions. Registry hashes come from index metadata.
    Direct,
    /// Also compute missing registry hashes when the index metadata does not provide them.
    All,
}

/// Returns whether the digest's algorithm is accepted by `--require-hashes`.
pub fn satisfies_require_hashes(digest: &HashDigest) -> bool {
    match digest.algorithm() {
        HashAlgorithm::Md5 => false,
        HashAlgorithm::Sha256
        | HashAlgorithm::Sha384
        | HashAlgorithm::Sha512
        | HashAlgorithm::Blake2b256 => true,
    }
}

/// Read a URL's declared hash for resolution, excluding MD5, which `--require-hashes` rejects.
pub fn parse_url_hashes(url: &SafeUrl) -> Option<HashDigests> {
    let hashes = url
        .fragment()?
        .split('&')
        .find_map(|fragment| Hashes::parse_fragment(fragment).ok())?;
    let hashes = HashDigests::from(hashes);
    let allowed = hashes.iter().all(satisfies_require_hashes);
    allowed.then_some(hashes)
}

pub trait Hashed {
    /// Return the [`HashDigest`]s for the archive.
    fn hashes(&self) -> &[HashDigest];

    /// Whether the cached digests include the requested output algorithm.
    fn has_output_hash(&self, algorithm: Option<HashAlgorithm>) -> bool {
        algorithm.is_none_or(|algorithm| {
            self.hashes()
                .iter()
                .any(|hash| hash.algorithm() == algorithm)
        })
    }

    /// Whether the archive passes every expected hash check.
    fn satisfies(&self, expected: &ExpectedHashes<'_>) -> bool {
        expected.matches(self.hashes())
    }
}

impl Hashed for Vec<HashDigest> {
    fn hashes(&self) -> &[HashDigest] {
        self
    }
}

impl Hashed for &[HashDigest] {
    fn hashes(&self) -> &[HashDigest] {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use uv_pypi_types::HashDigest;

    use super::ExpectedHashes;

    #[test]
    fn validate_all_requires_every_digest() {
        let sha256 = HashDigest::from_str(
            "sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
        )
        .unwrap();
        let sha512 = HashDigest::from_str(
            "sha512:f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        )
        .unwrap();
        let wrong_sha512 = HashDigest::from_str(
            "sha512:e30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        )
        .unwrap();

        let expected = [sha256.clone(), sha512.clone()];
        let policy = ExpectedHashes::all(&expected);
        assert!(policy.matches(&[sha256.clone(), sha512]));
        assert!(!policy.matches(std::slice::from_ref(&sha256)));
        assert!(!policy.matches(&[sha256, wrong_sha512]));
    }

    #[test]
    fn validate_any_requires_one_digest() {
        let sha256 = HashDigest::from_str(
            "sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
        )
        .unwrap();
        let sha512 = HashDigest::from_str(
            "sha512:f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        )
        .unwrap();
        let wrong_sha512 = HashDigest::from_str(
            "sha512:e30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        )
        .unwrap();

        let expected = [sha256.clone(), sha512];
        let policy = ExpectedHashes::any(&expected);
        assert!(policy.matches(&[sha256]));
        assert!(!policy.matches(&[wrong_sha512]));
    }
}
