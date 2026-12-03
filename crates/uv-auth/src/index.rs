use std::cmp::Reverse;
use std::fmt::{self, Display, Formatter};

use rustc_hash::FxHashSet;
use uv_redacted::SafeUrl;

/// When to use authentication.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Hash,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum AuthPolicy {
    /// Authenticate when necessary.
    ///
    /// If credentials are provided, they will be used. Otherwise, an unauthenticated request will
    /// be attempted first. If the request fails, uv will search for credentials. If credentials are
    /// found, an authenticated request will be attempted.
    #[default]
    Auto,
    /// Always authenticate.
    ///
    /// If credentials are not provided, uv will eagerly search for credentials. If credentials
    /// cannot be found, uv will error instead of attempting an unauthenticated request.
    Always,
    /// Never authenticate.
    ///
    /// If credentials are provided, uv will error. uv will not search for credentials.
    Never,
}

impl Display for AuthPolicy {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Always => write!(f, "always"),
            Self::Never => write!(f, "never"),
        }
    }
}

// TODO(john): We are not using `uv_distribution_types::Index` directly
// here because it would cause circular crate dependencies. However, this
// could potentially make sense for a future refactor.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct Index {
    pub url: SafeUrl,
    /// The root endpoint where authentication is applied.
    /// For PEP 503 endpoints, this excludes `/simple`.
    pub root_url: SafeUrl,
    pub auth_policy: AuthPolicy,
}

impl Index {
    fn is_prefix_for(&self, url: &SafeUrl) -> bool {
        if self.root_url.scheme() != url.scheme()
            || self.root_url.host_str() != url.host_str()
            || self.root_url.port_or_known_default() != url.port_or_known_default()
        {
            return false;
        }

        is_path_prefix(self.root_url.path(), url.path())
    }
}

/// Returns `true` if `prefix` is a complete path-segment prefix of `path`.
///
/// This rejects partial segment matches, so `/simple` matches `/simple/anyio` but not
/// `/simpleevil`.
pub(crate) fn is_path_prefix(prefix: &str, path: &str) -> bool {
    strip_path_prefix(prefix, path).is_some()
}

/// Strip a complete path-segment prefix and its separating slash from a URL path.
///
/// A trailing slash in `prefix` serves as the separator. Additional slashes in `path` are retained.
pub fn strip_path_prefix<'a>(prefix: &str, path: &'a str) -> Option<&'a str> {
    if prefix == path {
        return Some("");
    }

    let suffix = path.strip_prefix(prefix)?;
    if prefix.ends_with('/') {
        Some(suffix)
    } else {
        suffix.strip_prefix('/')
    }
}

// TODO(john): Consider a trie to avoid scanning all indexes for each request.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct Indexes(FxHashSet<Index>);

impl Indexes {
    pub fn new() -> Self {
        Self(FxHashSet::default())
    }

    /// Create a new [`Indexes`] instance from an iterator of [`Index`]s.
    pub fn from_indexes(urls: impl IntoIterator<Item = Index>) -> Self {
        let mut index_urls = Self::new();
        for url in urls {
            index_urls.0.insert(url);
        }
        index_urls
    }

    /// Get the index with the longest root path matching the request URL.
    pub(crate) fn index_for(&self, url: &SafeUrl) -> Option<&Index> {
        self.0
            .iter()
            .filter(|index| index.is_prefix_for(url))
            // Keep the first match in iteration order when roots tie.
            .min_by_key(|index| Reverse(index.root_url.path().len()))
    }
}

#[cfg(test)]
mod tests {
    use uv_redacted::SafeUrlError;

    use super::*;

    fn index(root_url: &str, auth_policy: AuthPolicy) -> Index {
        let root_url = SafeUrl::parse(root_url).unwrap();
        Index {
            url: root_url.clone(),
            root_url,
            auth_policy,
        }
    }

    #[test]
    fn test_longest_matching_index_root() -> Result<(), SafeUrlError> {
        let parent = Index {
            url: SafeUrl::parse("https://example.com/simple")?,
            root_url: SafeUrl::parse("https://example.com/")?,
            auth_policy: AuthPolicy::Never,
        };
        let child = Index {
            url: SafeUrl::parse("https://example.com/team/simple")?,
            root_url: SafeUrl::parse("https://example.com/team")?,
            auth_policy: AuthPolicy::Always,
        };
        let indexes = Indexes::from_indexes([parent.clone(), child.clone()]);

        let url = SafeUrl::parse("https://example.com/team/files/wheel.whl")?;
        assert_eq!(indexes.index_for(&url), Some(&child));

        let url = SafeUrl::parse("https://example.com/team-other/files/wheel.whl")?;
        assert_eq!(indexes.index_for(&url), Some(&parent));
        Ok(())
    }

    #[test]
    fn test_index_path_prefix_requires_segment_boundary() {
        let index = index("https://example.com/simple", AuthPolicy::Always);

        for url in [
            "https://example.com/simple",
            "https://example.com/simple/",
            "https://example.com/simple/anyio",
        ] {
            assert!(
                index.is_prefix_for(&SafeUrl::parse(url).unwrap()),
                "Failed to match URL with prefix: {url}"
            );
        }

        for url in [
            "https://example.com/simpleevil",
            "https://example.com/simple-evil",
            "https://example.com/simpl",
        ] {
            assert!(
                !index.is_prefix_for(&SafeUrl::parse(url).unwrap()),
                "Should not match URL with partial path segment: {url}"
            );
        }
    }

    #[test]
    fn test_strip_path_prefix() {
        assert_eq!(strip_path_prefix("/files", "/files"), Some(""));
        assert_eq!(strip_path_prefix("/files/", "/files"), None);
        assert_eq!(
            strip_path_prefix("/files/", "/files//wheel.whl"),
            Some("/wheel.whl")
        );
        assert_eq!(
            strip_path_prefix("/files", "/files//wheel.whl"),
            Some("/wheel.whl")
        );
    }
}
