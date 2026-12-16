use std::fmt::Display;

use uv_distribution_types::{ExpectedHashes, Hashed};
use uv_pypi_types::{HashAlgorithm, HashDigest};

use crate::Error;

/// Hash algorithms to compute for every HTTP archive.
pub(crate) const HTTP_DEFAULT_HASH_ALGORITHMS: [HashAlgorithm; 1] = [HashAlgorithm::Sha256];

/// Hash requirements for downloading and caching a wheel or source distribution.
#[derive(Debug, Clone)]
pub(crate) struct ArtifactHashPolicy<'a> {
    /// Hash checks requested by the caller.
    required: ExpectedHashes<'a>,
    is_proxy: bool,
}

impl<'a> ArtifactHashPolicy<'a> {
    /// Use the caller's checks with the standard index hash fallback.
    pub(crate) fn required(required: ExpectedHashes<'a>) -> Self {
        Self::for_registry(required, false)
    }

    pub(crate) fn for_registry(required: ExpectedHashes<'a>, is_proxy: bool) -> Self {
        Self { required, is_proxy }
    }

    /// Refresh stale index data or missing algorithms. Report a mismatch against a
    /// caller-supplied digest separately so the user sees which check failed.
    pub(crate) fn can_reuse(&self, artifact: &impl Hashed, index_hashes: &[HashDigest]) -> bool {
        self.required
            .index_requirement(self.is_proxy, index_hashes)
            .matches(artifact.hashes())
            && self.required.has_algorithms(artifact.hashes())
    }

    /// Check the caller's required hashes before using a cached artifact.
    pub(crate) fn verify_required(
        &self,
        artifact: impl Display,
        hashes: &[HashDigest],
    ) -> Result<(), Error> {
        verify_hashes(&self.required, &artifact, hashes)
    }

    pub(crate) fn for_download(&self, index_hashes: &'a [HashDigest]) -> ExpectedHashes<'a> {
        self.required.with_index(self.is_proxy, index_hashes)
    }
}

pub(crate) fn verify_hashes(
    expected: &ExpectedHashes<'_>,
    artifact: impl Display,
    hashes: &[HashDigest],
) -> Result<(), Error> {
    if let Some(expected) = expected.first_mismatch(hashes) {
        return Err(Error::hash_mismatch(artifact.to_string(), expected, hashes));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use uv_pypi_types::Digest;

    use super::*;

    #[test]
    fn cache_reuse_checks_index_hashes_unless_explicit_hashes_take_precedence() {
        let advertised = [HashDigest::Sha256(Digest::from_bytes([0xaa; 32]))];
        let cached_hashes = vec![HashDigest::Sha256(Digest::from_bytes([0xbb; 32]))];
        let direct = ArtifactHashPolicy::required(ExpectedHashes::none());
        assert!(direct.can_reuse(&cached_hashes, &cached_hashes));
        assert!(!direct.can_reuse(&cached_hashes, &advertised));
        assert!(!direct.can_reuse(&Vec::new(), &advertised));

        let locked = ArtifactHashPolicy::required(ExpectedHashes::locked(&advertised));
        assert!(!locked.can_reuse(&cached_hashes, &advertised));
        let explicit =
            ExpectedHashes::any(&cached_hashes).and(ExpectedHashes::locked(&cached_hashes));
        assert!(ArtifactHashPolicy::required(explicit).can_reuse(&cached_hashes, &advertised));

        let caller = ArtifactHashPolicy::required(ExpectedHashes::any(&advertised));
        assert!(caller.can_reuse(&cached_hashes, &advertised));
        assert!(caller.verify_required("archive", &cached_hashes).is_err());

        let proxy = ArtifactHashPolicy::for_registry(ExpectedHashes::any(&cached_hashes), true);
        assert!(proxy.can_reuse(&cached_hashes, &[]));
        assert!(!proxy.can_reuse(&cached_hashes, &advertised));
    }

    /// An index hash must not authorize an archive when the caller requires a hash but has none.
    #[test]
    fn index_hashes_do_not_replace_empty_required_hashes() {
        let advertised = [HashDigest::Sha256(Digest::from_bytes([0xaa; 32]))];
        let required = ArtifactHashPolicy::required(ExpectedHashes::any(&[]));
        assert!(!required.for_download(&advertised).matches(&advertised));

        let required = ArtifactHashPolicy::required(ExpectedHashes::all(&[]));
        assert!(!required.for_download(&advertised).matches(&advertised));
    }

    #[test]
    fn proxy_file_hashes_are_checked_even_when_the_caller_supplies_a_hash() {
        let sha256 = HashDigest::Sha256(Digest::from_bytes([0xaa; 32]));
        let sha512 = HashDigest::Sha512(Digest::from_bytes([0xbb; 64]));
        let file_hashes = [sha256.clone(), sha512];
        let incomplete = [sha256];
        let caller = ExpectedHashes::any(&incomplete);
        let proxy = ArtifactHashPolicy::for_registry(caller, true);
        assert!(!proxy.can_reuse(&incomplete.as_slice(), &file_hashes));
        assert!(verify_hashes(&proxy.for_download(&file_hashes), "archive", &incomplete).is_err());
        assert!(verify_hashes(&proxy.for_download(&file_hashes), "archive", &file_hashes).is_ok());
    }

    #[test]
    fn download_verifier_requires_both_caller_and_cache_hashes() {
        let caller = [HashDigest::Sha256(Digest::from_bytes([0xaa; 32]))];
        let cache = [HashDigest::Sha512(Digest::from_bytes([0xbb; 64]))];
        let verifier = ArtifactHashPolicy::for_registry(ExpectedHashes::all(&caller), true)
            .for_download(&cache);
        assert_eq!(
            verifier.algorithms_with(HTTP_DEFAULT_HASH_ALGORITHMS),
            vec![HashAlgorithm::Sha256, HashAlgorithm::Sha512]
        );

        let matching = [caller[0].clone(), cache[0].clone()];
        assert!(verify_hashes(&verifier, "archive", &matching).is_ok());

        let wrong_caller = [
            HashDigest::Sha256(Digest::from_bytes([0xcc; 32])),
            cache[0].clone(),
        ];
        assert!(matches!(
            verify_hashes(&verifier, "archive", &wrong_caller),
            Err(Error::MismatchedHashes { expected, .. }) if expected.trim() == caller[0].to_string()
        ));

        let wrong_cache = [
            caller[0].clone(),
            HashDigest::Sha512(Digest::from_bytes([0xdd; 64])),
        ];
        assert!(matches!(
            verify_hashes(&verifier, "archive", &wrong_cache),
            Err(Error::MismatchedHashes { expected, .. }) if expected.trim() == cache[0].to_string()
        ));
    }
}
