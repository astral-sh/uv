use std::error::Error;

use uv_distribution_types::{FileLocation, Identifier, RegistryBuiltWheel, VerbatimFile};
use uv_pypi_types::{Digest, HashDigest};
use uv_resolver::InMemoryIndex;

/// Universal resolution can select the same wheel from different indexes under
/// disjoint markers. Each index provides its own metadata response.
#[test]
fn registry_metadata_is_scoped_to_the_index() -> Result<(), Box<dyn Error>> {
    let index = InMemoryIndex::default();
    let filename = "demo-1.0-py3-none-any.whl";
    let mut wheel = RegistryBuiltWheel {
        filename: filename.parse()?,
        file: Box::new(
            VerbatimFile {
                dist_info_metadata: Some(HashDigest::Sha256(Digest::from_bytes([1; 32])).into()),
                filename: filename.into(),
                hashes: HashDigest::Sha256(Digest::from_bytes([2; 32])).into(),
                requires_python: None,
                size: None,
                upload_time_utc_ms: None,
                location: FileLocation::new(filename.into(), &"https://example.com/".into()),
                yanked: None,
            }
            .assume_canonical(),
        ),
        index: "https://example.com/first/".parse()?,
        size_is_authoritative: false,
    };
    assert!(index.distributions().register(wheel.distribution_id()));
    assert!(!index.distributions().register(wheel.distribution_id()));
    wheel.index = "https://example.com/second/".parse()?;
    assert!(index.distributions().register(wheel.distribution_id()));
    wheel.file.dist_info_metadata = Some(HashDigest::Sha256(Digest::from_bytes([3; 32])).into());
    assert!(index.distributions().register(wheel.distribution_id()));
    Ok(())
}
