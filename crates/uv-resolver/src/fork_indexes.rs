use std::collections::hash_map::Entry;

use rustc_hash::FxHashMap;
use uv_distribution_types::IndexMetadata;
use uv_normalize::PackageName;

use crate::ResolveError;
use crate::resolver::ResolverEnvironment;

/// See [`crate::resolver::ForkState`].
#[derive(Default, Debug, Clone)]
pub(crate) struct ForkIndexes(FxHashMap<PackageName, IndexMetadata>);

impl ForkIndexes {
    /// Get the [`Index`] previously used for a package in this fork.
    pub(crate) fn get(&self, package_name: &PackageName) -> Option<&IndexMetadata> {
        self.0.get(package_name)
    }

    /// Check that this is the only [`Index`] used for this package in this fork.
    pub(crate) fn insert(
        &mut self,
        package_name: &PackageName,
        index: &IndexMetadata,
        env: &ResolverEnvironment,
    ) -> Result<(), ResolveError> {
        match self.0.entry(package_name.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(index.clone());
            }
            Entry::Occupied(mut entry) => {
                let previous = entry.get();
                if previous == index {
                    return Ok(());
                }
                if previous.format == index.format && previous.url.is_same_index(&index.url) {
                    if index.url.credential_specificity() > previous.url.credential_specificity() {
                        entry.insert(index.clone());
                    }
                    return Ok(());
                }
                let mut conflicts = vec![previous.url.clone(), index.url.clone()];
                conflicts.sort();
                return Err(ResolveError::ConflictingIndexesForEnvironment {
                    package_name: package_name.clone(),
                    indexes: conflicts,
                    env: env.clone(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use uv_distribution_types::{IndexFormat, IndexMetadata, IndexUrl};
    use uv_normalize::PackageName;

    use super::ForkIndexes;
    use crate::ResolverEnvironment;

    #[test]
    fn deduplicates_same_endpoint_with_different_credentials() {
        let mut fork_indexes = ForkIndexes::default();
        let pkg = PackageName::from_str("foo").unwrap();
        let env = ResolverEnvironment::universal(vec![]);

        let with_creds = IndexMetadata {
            url: IndexUrl::from_str("https://aws:secret@example.com/simple/").unwrap(),
            format: IndexFormat::Simple,
        };
        let without_creds = IndexMetadata {
            url: IndexUrl::from_str("https://example.com/simple/").unwrap(),
            format: IndexFormat::Simple,
        };
        let username_only = IndexMetadata {
            url: IndexUrl::from_str("https://aws@example.com/simple/").unwrap(),
            format: IndexFormat::Simple,
        };

        fork_indexes.insert(&pkg, &without_creds, &env).unwrap();
        fork_indexes.insert(&pkg, &username_only, &env).unwrap();
        fork_indexes.insert(&pkg, &with_creds, &env).unwrap();
        fork_indexes.insert(&pkg, &without_creds, &env).unwrap();

        let kept = fork_indexes.get(&pkg).unwrap();
        assert_eq!(kept.url.url().username(), "aws");
        assert_eq!(kept.url.url().password(), Some("secret"));
    }

    #[test]
    fn rejects_distinct_endpoints_or_formats() {
        let mut fork_indexes = ForkIndexes::default();
        let pkg = PackageName::from_str("foo").unwrap();
        let env = ResolverEnvironment::universal(vec![]);

        let first = IndexMetadata {
            url: IndexUrl::from_str("https://aws:secret@a.example.com/simple/").unwrap(),
            format: IndexFormat::Simple,
        };
        let second = IndexMetadata {
            url: IndexUrl::from_str("https://aws:secret@b.example.com/simple/").unwrap(),
            format: IndexFormat::Simple,
        };
        let flat = IndexMetadata {
            url: IndexUrl::from_str("https://aws:secret@a.example.com/simple/").unwrap(),
            format: IndexFormat::Flat,
        };

        fork_indexes.insert(&pkg, &first, &env).unwrap();
        assert!(fork_indexes.insert(&pkg, &second, &env).is_err());
        assert!(fork_indexes.insert(&pkg, &flat, &env).is_err());
    }
}
