use std::borrow::Cow;
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, RwLock};

use itertools::Either;
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;
use url::ParseError;
use uv_auth::{Index as AuthIndex, RealmRef};
use uv_cache_key::CanonicalUrl;
use uv_normalize::PackageName;
use uv_pep508::{Scheme, VerbatimUrl, VerbatimUrlError, split_scheme};
use uv_pypi_types::HashAlgorithm;
use uv_redacted::SafeUrl;
use uv_redacted::policy::{SerializationPolicy, Stripped};
use uv_warnings::warn_user;

use crate::proxy_index::{build_routes, select_proxy};
use crate::{
    ExcludeNewerOverride, File, Index, IndexName, IndexRequestPolicy, ProxyIndex,
    ProxyIndexConfigError, ProxyIndexUpstream, ProxyRoute, Verbatim,
};

pub static PYPI_URL: LazyLock<SafeUrl> =
    LazyLock::new(|| SafeUrl::parse("https://pypi.org/simple").unwrap());

pub(crate) static PYPI_ARTIFACT_BASE_URL: LazyLock<SafeUrl> = LazyLock::new(|| {
    SafeUrl::parse("https://files.pythonhosted.org/packages/")
        .expect("the PyPI artifact base URL must be valid")
});

static DEFAULT_INDEX: LazyLock<Index> = LazyLock::new(|| {
    Index::from_index_url(IndexUrl::Pypi(Arc::new(VerbatimUrl::from_url(
        PYPI_URL.clone().with_policy(Stripped),
    ))))
});

/// The URL of an index to use for fetching packages (e.g., PyPI).
#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub enum IndexUrl {
    Pypi(Arc<VerbatimUrl<Stripped>>),
    Url(Arc<VerbatimUrl<Stripped>>),
    Path(Arc<VerbatimUrl<Stripped>>),
}

impl IndexUrl {
    /// Parse an [`IndexUrl`] from a string, relative to an optional root directory.
    ///
    /// If no root directory is provided, relative paths are resolved against the current working
    /// directory.
    pub fn parse(path: &str, root_dir: Option<&Path>) -> Result<Self, IndexUrlError> {
        let url = VerbatimUrl::from_url_or_path(path, root_dir)?;
        Ok(Self::from(url))
    }

    /// Return whether this URL and `other` refer to the same package index.
    pub(crate) fn is_same_index(&self, other: &Self) -> bool {
        RealmRef::from(self.url()) == RealmRef::from(other.url())
            && CanonicalUrl::new(self.url().clone()) == CanonicalUrl::new(other.url().clone())
    }

    /// Return whether this URL refers to the default PyPI package index.
    pub(crate) fn is_pypi(&self) -> bool {
        self.is_same_index(DEFAULT_INDEX.url())
    }

    /// Return the root [`SafeUrl`] of the index, if applicable.
    ///
    /// For indexes with a `/simple` endpoint, this is simply the URL with the final segment
    /// removed. This is useful, e.g., for credential propagation to other endpoints on the index.
    pub fn root(&self) -> Option<SafeUrl> {
        let mut segments = self.url().path_segments()?;
        let last = match segments.next_back()? {
            // If the last segment is empty due to a trailing `/`, skip it (as in `pop_if_empty`)
            "" => segments.next_back()?,
            segment => segment,
        };

        // We also handle `/+simple` as it's used in devpi
        if !(last.eq_ignore_ascii_case("simple") || last.eq_ignore_ascii_case("+simple")) {
            return None;
        }

        let mut url = self.url().clone();
        url.path_segments_mut().ok()?.pop_if_empty().pop();
        Some(url)
    }
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for IndexUrl {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("IndexUrl")
    }

    fn json_schema(_generator: &mut schemars::generate::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "The URL of an index to use for fetching packages (e.g., `https://pypi.org/simple`), or a local path."
        })
    }
}

impl IndexUrl {
    #[inline]
    fn inner(&self) -> &VerbatimUrl<Stripped> {
        match self {
            Self::Pypi(url) | Self::Url(url) | Self::Path(url) => url,
        }
    }

    /// Return the raw URL for the index.
    pub fn url(&self) -> &SafeUrl {
        self.inner().raw().as_url()
    }

    /// Convert the index URL into a [`SafeUrl`].
    pub fn into_url(self) -> SafeUrl<Stripped> {
        match self {
            Self::Pypi(url) | Self::Url(url) | Self::Path(url) => {
                Arc::unwrap_or_clone(url).into_url()
            }
        }
    }

    /// Return the redacted URL for the index, omitting any sensitive credentials.
    pub fn without_credentials(&self) -> Cow<'_, SafeUrl> {
        let url = self.url();
        if url.username().is_empty() && url.password().is_none() {
            Cow::Borrowed(url)
        } else {
            let mut url = url.clone();
            let _ = url.set_username("");
            let _ = url.set_password(None);
            Cow::Owned(url)
        }
    }

    /// Warn user if the given URL was provided as an ambiguous relative path.
    ///
    /// This is a temporary warning. Ambiguous values will not be
    /// accepted in the future.
    pub fn warn_on_disambiguated_relative_path(&self) {
        let Self::Path(verbatim_url) = &self else {
            return;
        };

        if let Some(path) = verbatim_url.given()
            && !is_disambiguated_path(path)
        {
            if cfg!(windows) {
                warn_user!(
                    "Relative paths passed to `--index` or `--default-index` should be disambiguated from index names (use `.\\{path}` or `./{path}`). Support for ambiguous values will be removed in the future"
                );
            } else {
                warn_user!(
                    "Relative paths passed to `--index` or `--default-index` should be disambiguated from index names (use `./{path}`). Support for ambiguous values will be removed in the future"
                );
            }
        }
    }
}

impl Display for IndexUrl {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self.inner(), f)
    }
}

impl Verbatim for IndexUrl {
    fn verbatim(&self) -> Cow<'_, str> {
        self.inner().verbatim()
    }
}

/// Checks if a path is disambiguated.
///
/// Disambiguated paths are absolute paths, paths with valid schemes,
/// and paths starting with "./" or "../" on Unix or ".\\", "..\\",
/// "./", or "../" on Windows.
fn is_disambiguated_path(path: &str) -> bool {
    if cfg!(windows) {
        if path.starts_with(".\\") || path.starts_with("..\\") || path.starts_with('/') {
            return true;
        }
    }
    if path.starts_with("./") || path.starts_with("../") || Path::new(path).is_absolute() {
        return true;
    }
    // Check if the path has a scheme (like `file://`)
    if let Some((scheme, _)) = split_scheme(path) {
        return Scheme::parse(scheme).is_some();
    }
    // This is an ambiguous relative path
    false
}

/// An error that can occur when parsing an [`IndexUrl`].
#[derive(Error, Debug)]
pub enum IndexUrlError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Url(#[from] ParseError),
    #[error(transparent)]
    VerbatimUrl(#[from] VerbatimUrlError),
}

impl FromStr for IndexUrl {
    type Err = IndexUrlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s, None)
    }
}

impl serde::ser::Serialize for IndexUrl {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::ser::Serializer,
    {
        self.inner().serialize(serializer)
    }
}

impl<'de> serde::de::Deserialize<'de> for IndexUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = IndexUrl;

            fn expecting(&self, f: &mut Formatter) -> std::fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                IndexUrl::from_str(v).map_err(serde::de::Error::custom)
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

impl<P: SerializationPolicy> From<VerbatimUrl<P>> for IndexUrl {
    fn from(url: VerbatimUrl<P>) -> Self {
        let url = url.with_policy(Stripped);
        if url.scheme() == "file" {
            Self::Path(Arc::new(url))
        } else if *url.raw().as_url() == *PYPI_URL {
            Self::Pypi(Arc::new(url))
        } else {
            Self::Url(Arc::new(url))
        }
    }
}

impl From<IndexUrl> for SafeUrl {
    fn from(index: IndexUrl) -> Self {
        index.into_url().into_url()
    }
}

impl Deref for IndexUrl {
    type Target = SafeUrl;

    fn deref(&self) -> &Self::Target {
        self.url()
    }
}

/// The index locations to use for fetching packages. By default, uses the PyPI index.
///
/// This type merges the legacy `--index-url`, `--extra-index-url`, and `--find-links` options,
/// along with the uv-specific `--index` and `--default-index`.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct IndexLocations {
    indexes: Vec<Index>,
    proxy_indexes: Vec<ProxyIndex>,
    flat_index: Vec<Index>,
    no_index: bool,
    /// Validated routes from upstream indexes to their configured proxies.
    pub(crate) routes: Vec<Arc<ProxyRoute>>,
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "routes are derived from the index configuration"
)]
impl std::fmt::Debug for IndexLocations {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("IndexLocations");
        debug.field("indexes", &self.indexes);
        if !self.proxy_indexes.is_empty() {
            debug.field("proxy_indexes", &self.proxy_indexes);
        }
        debug
            .field("flat_index", &self.flat_index)
            .field("no_index", &self.no_index)
            .finish()
    }
}

/// Two different index names map to the same environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Index names `{first}` and `{second}` use the same environment variable prefix `UV_INDEX_{}_`",
    .first.to_env_var()
)]
pub struct IndexNameConflict {
    first: IndexName,
    second: IndexName,
}

/// Reject distinct index or proxy names that map to the same environment variable prefix.
fn check_index_name_conflicts<'a>(
    indexes: impl Iterator<Item = &'a Index>,
    proxies: &'a [ProxyIndex],
) -> Result<(), IndexNameConflict> {
    let mut names = FxHashMap::default();
    let indexes = indexes.filter_map(|index| index.name.as_ref());
    let proxies = proxies.iter().filter_map(|proxy| proxy.name.as_ref());
    for name in indexes.chain(proxies) {
        if let Some(first) = names.insert(name.to_env_var(), name)
            && first != name
        {
            return Err(IndexNameConflict {
                first: first.clone(),
                second: name.clone(),
            });
        }
    }
    Ok(())
}

/// Return the first declaration of each named index, even when lookups are disabled.
fn declared_indexes<'a>(
    indexes: impl Iterator<Item = &'a Index>,
) -> impl Iterator<Item = &'a Index> {
    let mut seen = FxHashSet::default();
    indexes.filter(move |index| index.name.as_ref().is_none_or(|name| seen.insert(name)))
}

impl IndexLocations {
    /// Replace bare proxy defaults with their upstream in the same priority slot.
    ///
    /// Select the first proxy for each upstream before changing any defaults. Include
    /// shadowed defaults and implicit PyPI here, since the proxy URL can shadow its own
    /// upstream. As in normal proxy resolution, a matching non-default index takes priority.
    pub fn resolve_proxy_defaults<'a>(
        indexes: &mut [Index],
        proxies: impl IntoIterator<Item = &'a ProxyIndex>,
    ) {
        let mut selected = Vec::new();
        for proxy in proxies {
            if let Some(upstream) = declared_indexes(indexes.iter())
                .chain(std::iter::once(&*DEFAULT_INDEX))
                .filter(|index| proxy.proxy_for.matches(index))
                .min_by_key(|index| index.default)
            {
                select_proxy(&mut selected, upstream, proxy);
            }
        }

        let defaults: Vec<_> = selected
            .into_iter()
            .filter(|(upstream, _)| upstream.default)
            .map(|(upstream, proxy)| (&proxy.url, upstream.clone()))
            .collect();
        for index in indexes {
            if index.is_bare_default()
                && let Some((_, upstream)) = defaults
                    .iter()
                    .find(|(url, _)| index.url().is_same_index(url))
            {
                index.clone_from(upstream);
            }
        }
    }

    /// Determine the index URLs to use for fetching packages.
    pub fn new(
        indexes: Vec<Index>,
        proxy_indexes: Vec<ProxyIndex>,
        flat_index: Vec<Index>,
        no_index: bool,
    ) -> Result<Self, ProxyIndexConfigError> {
        check_index_name_conflicts(indexes.iter(), &proxy_indexes)?;
        let mut locations = Self {
            indexes,
            flat_index,
            no_index,
            ..Self::default()
        };
        if proxy_indexes.is_empty() {
            return Ok(locations);
        }
        // Check names before precedence discards shadowed declarations.
        locations.check_names(&proxy_indexes)?;
        if no_index {
            locations.proxy_indexes = proxy_indexes;
            return Ok(locations);
        }

        let selected = locations.select_proxies(proxy_indexes)?;
        let routes = build_routes(&locations, &selected)?;
        locations.proxy_indexes = selected.into_iter().map(|(_, proxy)| proxy).collect();
        locations.routes = routes;
        Ok(locations)
    }

    /// Check workspace or source tree indexes against the indexes and proxies retained by the command.
    pub fn check_additional_indexes<'a>(
        &'a self,
        indexes: impl Iterator<Item = &'a Index>,
    ) -> Result<(), IndexNameConflict> {
        check_index_name_conflicts(self.indexes.iter().chain(indexes), &self.proxy_indexes)
    }

    /// All ordinary index declarations in their original order, including shadowed indexes.
    pub fn index_declarations(&self) -> &[Index] {
        &self.indexes
    }

    /// Remove proxy declarations and routes, keeping the resolved upstream indexes.
    #[must_use]
    pub fn without_proxies(mut self) -> Self {
        self.proxy_indexes.clear();
        self.routes.clear();
        self
    }

    /// Return configured package indexes in declaration order, excluding proxy indexes.
    pub(crate) fn configured_indexes(&self) -> impl Iterator<Item = &Index> {
        declared_indexes(self.indexes.iter()).filter(|_| !self.no_index)
    }

    /// Return the configured proxy indexes in declaration order.
    ///
    /// Proxy indexes are not separate package sources. They provide request URLs and
    /// authentication for their original indexes.
    pub fn proxy_indexes(&self) -> impl Iterator<Item = &Index> {
        self.proxy_routes().map(ProxyRoute::index)
    }

    /// Return the upstream selector for a named proxy index.
    pub fn proxy_target(&self, name: &IndexName) -> Option<&ProxyIndexUpstream> {
        if self.no_index {
            return None;
        }
        self.proxy_indexes
            .iter()
            .find(|proxy| proxy.name.as_ref() == Some(name))
            .map(|proxy| &proxy.proxy_for)
    }

    /// Combine a set of index locations.
    ///
    /// If either the current or the other index locations have `no_index` set, the result will
    /// have `no_index` set.
    ///
    /// If the current index location has an `index` set, it will be preserved.
    pub fn combine(
        mut self,
        indexes: Vec<Index>,
        flat_index: Vec<Index>,
        no_index: bool,
    ) -> Result<Self, ProxyIndexConfigError> {
        self.flat_index.extend(flat_index);
        // Flat indexes cannot be proxy targets.
        if indexes.is_empty() && !no_index {
            return Ok(self);
        }
        self.indexes.extend(indexes);
        Self::new(
            self.indexes,
            self.proxy_indexes,
            self.flat_index,
            self.no_index || no_index,
        )
    }

    /// Whether the user configured package sources. Proxies only change how uv accesses them.
    pub fn has_configured_sources(&self) -> bool {
        self.no_index || !self.indexes.is_empty() || !self.flat_index.is_empty()
    }
}

impl<'a> IndexLocations {
    /// Return the default [`Index`] entry.
    ///
    /// If `--no-index` is set, return `None`.
    ///
    /// If no index is provided, use the `PyPI` index.
    pub fn default_index(&'a self) -> Option<&'a Index> {
        if self.no_index {
            None
        } else {
            self.configured_indexes()
                .find(|index| index.default)
                .or_else(|| Some(&DEFAULT_INDEX))
        }
    }

    /// Return an iterator over the implicit [`Index`] entries.
    ///
    /// Default and explicit indexes are excluded.
    pub fn implicit_indexes(&'a self) -> impl Iterator<Item = &'a Index> + 'a {
        if self.no_index {
            Either::Left(std::iter::empty())
        } else {
            Either::Right(
                self.configured_indexes()
                    .filter(|index| !index.default && !index.explicit),
            )
        }
    }

    /// Return an iterator over the explicit [`Index`] entries.
    ///
    /// Explicit indexes are only used when pinned via `tool.uv.sources`.
    pub fn explicit_indexes(&'a self) -> impl Iterator<Item = &'a Index> + 'a {
        if self.no_index {
            Either::Left(std::iter::empty())
        } else {
            Either::Right(self.configured_indexes().filter(|index| index.explicit))
        }
    }

    /// Return an iterator over all [`Index`] entries in order.
    ///
    /// Explicit indexes are excluded.
    ///
    /// Prioritizes the extra indexes over the default index.
    ///
    /// If `no_index` was enabled, then this always returns an empty
    /// iterator.
    pub fn indexes(&'a self) -> impl Iterator<Item = &'a Index> + 'a {
        self.implicit_indexes()
            .chain(self.default_index())
            .filter(|index| !index.explicit)
    }

    /// Return an iterator over all [`Index`] entries to fetch in order.
    ///
    /// Unlike [`IndexLocations::indexes`], indexes with duplicate raw URLs are excluded.
    pub fn fetch_indexes(&'a self) -> impl Iterator<Item = &'a Index> + 'a {
        let mut seen = FxHashSet::default();
        self.indexes()
            .filter(move |index| seen.insert(index.raw_url()))
    }

    /// Return an iterator over all simple [`Index`] entries in order.
    ///
    /// If `no_index` was enabled, then this always returns an empty iterator.
    pub fn simple_indexes(&'a self) -> impl Iterator<Item = &'a Index> + 'a {
        if self.no_index {
            Either::Left(std::iter::empty())
        } else {
            Either::Right(self.configured_indexes())
        }
    }

    /// Return an iterator over the flat [`Index`] entries.
    pub fn flat_indexes(&'a self) -> impl DoubleEndedIterator<Item = &'a Index> + 'a {
        self.flat_index.iter()
    }

    /// Return the `--no-index` flag.
    pub fn no_index(&self) -> bool {
        self.no_index
    }

    /// Return a vector containing all allowed [`Index`] entries.
    ///
    /// This includes explicit indexes, implicit indexes, flat indexes, and the default index.
    ///
    /// The indexes will be returned in the reverse of the order in which they were defined, such
    /// that the last-defined index is the first item in the vector.
    pub fn allowed_indexes(&'a self) -> Vec<&'a Index> {
        if self.no_index {
            self.flat_indexes().rev().collect()
        } else {
            let mut indexes = vec![];

            let mut seen = FxHashSet::default();
            let mut default = false;
            for index in {
                self.indexes
                    .iter()
                    .chain(self.flat_indexes())
                    .filter(move |index| index.name.as_ref().is_none_or(|name| seen.insert(name)))
            } {
                if index.default {
                    if default {
                        continue;
                    }
                    default = true;
                }
                indexes.push(index);
            }
            if !default {
                indexes.push(&*DEFAULT_INDEX);
            }

            indexes.reverse();
            indexes
        }
    }

    /// Return a vector containing all known [`Index`] entries.
    ///
    /// This includes explicit indexes, implicit indexes, flat indexes, and default indexes;
    /// in short, it includes all defined indexes, even if they're overridden by some other index
    /// definition.
    ///
    /// The indexes will be returned in the reverse of the order in which they were defined, such
    /// that the last-defined index is the first item in the vector.
    pub fn known_indexes(&'a self) -> impl Iterator<Item = &'a Index> {
        if self.no_index {
            Either::Left(self.flat_indexes().rev())
        } else {
            Either::Right(
                std::iter::once(&*DEFAULT_INDEX)
                    .chain(self.flat_indexes().rev())
                    .chain(self.indexes.iter().rev()),
            )
        }
    }

    /// Return an iterator over all user-defined [`Index`] entries in order.
    ///
    /// Prioritizes the `[tool.uv.index]` definitions over the `--extra-index-url` definitions
    /// over the `--index-url` definition.
    ///
    /// Unlike [`IndexLocations::indexes`], this includes explicit indexes and does _not_ insert
    /// PyPI as a fallback default.
    ///
    /// If `no_index` was enabled, then this always returns an empty iterator.
    pub fn defined_indexes(&'a self) -> impl Iterator<Item = &'a Index> + 'a {
        if self.no_index {
            return Either::Left(std::iter::empty());
        }

        let (non_default, default) = self
            .configured_indexes()
            .partition::<Vec<_>, _>(|index| !index.default);

        Either::Right(non_default.into_iter().chain(default))
    }

    /// Return the first ordinary index configured with the given URL.
    pub(super) fn index_for_url(&self, url: &IndexUrl) -> Option<&Index> {
        self.indexes
            .iter()
            .find(|index| index.url().is_same_index(url))
    }

    /// Return the HTTP request policy for an index, or the default for an unconfigured URL.
    ///
    /// A proxied index uses its proxy's policy, whether looked up by its upstream or proxy URL.
    pub fn request_policy(&self, url: &IndexUrl) -> IndexRequestPolicy<'_> {
        self.proxy_route_for(url)
            .map(ProxyRoute::index)
            .or_else(|| self.index_for_url(url))
            .or_else(|| {
                self.proxy_indexes()
                    .find(|proxy| proxy.url().is_same_index(url))
            })
            .map(Index::request_policy)
            .unwrap_or_default()
    }

    /// Return the usable size of a file advertised by this canonical index.
    pub fn file_size(&self, url: &IndexUrl, file: &File) -> Option<u64> {
        // A distribution cannot be empty, so treat zero as an unknown size.
        file.size.filter(|&size| {
            size != 0
                && self
                    .index_for_url(url)
                    .is_none_or(|index| !index.ignore_file_sizes)
        })
    }

    /// Return the hash algorithm required for distributions resolved from a canonical index.
    pub fn hash_algorithm_for(&self, url: &IndexUrl) -> Option<HashAlgorithm> {
        self.index_for_url(url)
            .and_then(|index| index.hash_algorithm.map(HashAlgorithm::from))
    }

    /// Return the `exclude-newer` setting for a package on its canonical index, if configured.
    pub fn exclude_newer_for(
        &self,
        url: &IndexUrl,
        package: &PackageName,
    ) -> Option<&ExcludeNewerOverride> {
        self.index_for_url(url)
            .and_then(|index| index.exclude_newer(package))
    }
}

impl From<&IndexLocations> for uv_auth::Indexes {
    /// Builds the authentication configuration for package indexes and their proxies.
    fn from(index_locations: &IndexLocations) -> Self {
        Self::from_indexes(
            index_locations
                .allowed_indexes()
                .into_iter()
                .chain(index_locations.proxy_indexes())
                .map(|index| {
                    let url = index.raw_url();
                    let mut index = AuthIndex {
                        url: url.clone(),
                        root_url: index.root_url().unwrap_or_else(|| url.clone()),
                        auth_policy: index.authenticate,
                    };
                    // Credential lookups use these URLs with the username supplied separately.
                    // The client caches credentials separately from these lookup URLs.
                    for url in [&mut index.url, &mut index.root_url] {
                        url.set_username("").ok();
                        url.set_password(None).ok();
                    }
                    index
                }),
        )
    }
}

bitflags::bitflags! {
    #[derive(Debug, Copy, Clone)]
    struct Flags: u8 {
        /// Whether the index supports range requests.
        const NO_RANGE_REQUESTS = 1;
        /// Whether the index returned a `401 Unauthorized` status code.
        const UNAUTHORIZED      = 1 << 2;
        /// Whether the index returned a `403 Forbidden` status code.
        const FORBIDDEN         = 1 << 1;
    }
}

/// A map of [`IndexUrl`]s to their capabilities.
///
/// We only store indexes that lack capabilities (i.e., don't support range requests, aren't
/// authorized). The benefit is that the map is almost always empty, so validating capabilities is
/// extremely cheap.
#[derive(Debug, Default, Clone)]
pub struct IndexCapabilities(Arc<RwLock<FxHashMap<IndexUrl, Flags>>>);

impl IndexCapabilities {
    /// Returns `true` if the given [`IndexUrl`] supports range requests.
    pub fn supports_range_requests(&self, index_url: &IndexUrl) -> bool {
        !self
            .0
            .read()
            .unwrap()
            .get(index_url)
            .is_some_and(|flags| flags.intersects(Flags::NO_RANGE_REQUESTS))
    }

    /// Mark an [`IndexUrl`] as not supporting range requests.
    pub fn set_no_range_requests(&self, index_url: IndexUrl) {
        self.0
            .write()
            .unwrap()
            .entry(index_url)
            .or_insert(Flags::empty())
            .insert(Flags::NO_RANGE_REQUESTS);
    }

    /// Returns `true` if the given [`IndexUrl`] returns a `401 Unauthorized` status code.
    pub fn unauthorized(&self, index_url: &IndexUrl) -> bool {
        self.0
            .read()
            .unwrap()
            .get(index_url)
            .is_some_and(|flags| flags.intersects(Flags::UNAUTHORIZED))
    }

    /// Mark an [`IndexUrl`] as returning a `401 Unauthorized` status code.
    pub(crate) fn set_unauthorized(&self, index_url: IndexUrl) {
        self.0
            .write()
            .unwrap()
            .entry(index_url)
            .or_insert(Flags::empty())
            .insert(Flags::UNAUTHORIZED);
    }

    /// Returns `true` if the given [`IndexUrl`] returns a `403 Forbidden` status code.
    pub fn forbidden(&self, index_url: &IndexUrl) -> bool {
        self.0
            .read()
            .unwrap()
            .get(index_url)
            .is_some_and(|flags| flags.intersects(Flags::FORBIDDEN))
    }

    /// Mark an [`IndexUrl`] as returning a `403 Forbidden` status code.
    pub(crate) fn set_forbidden(&self, index_url: IndexUrl) {
        self.0
            .write()
            .unwrap()
            .entry(index_url)
            .or_insert(Flags::empty())
            .insert(Flags::FORBIDDEN);
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use crate::proxy_index::tests::{pypi_index, pypi_proxy};
    use crate::{IndexCacheControl, IndexName, IndexStatusCodeDecision, IndexStatusCodeStrategy};
    use http::{HeaderValue, StatusCode};

    fn index_urls<'a>(indexes: impl IntoIterator<Item = &'a Index>) -> Vec<&'a str> {
        indexes
            .into_iter()
            .map(|index| index.url().url().as_str())
            .collect()
    }

    #[test]
    fn proxy_indexes_are_excluded_from_resolution_iterators() -> Result<(), Box<dyn Error>> {
        let proxy = pypi_proxy()?;
        let physical_url = proxy.url.clone();
        let upstream = pypi_index()?;
        let upstream_url = upstream.raw_url().clone();
        let locations = IndexLocations::new(vec![upstream], vec![proxy], Vec::new(), false)?;

        assert_eq!(locations.configured_indexes().count(), 1);
        assert_eq!(locations.proxy_indexes().count(), 1);
        assert_eq!(
            locations.default_index().map(Index::raw_url),
            Some(&upstream_url)
        );
        assert!(locations.indexes().all(|index| index.url != physical_url));
        assert!(
            locations
                .fetch_indexes()
                .all(|index| index.url != physical_url)
        );
        assert!(
            locations
                .simple_indexes()
                .all(|index| index.url != physical_url)
        );
        assert!(
            locations
                .explicit_indexes()
                .all(|index| index.url != physical_url)
        );
        assert!(
            locations
                .implicit_indexes()
                .all(|index| index.url != physical_url)
        );
        assert!(
            locations
                .defined_indexes()
                .all(|index| index.url != physical_url)
        );
        assert!(
            locations
                .known_indexes()
                .all(|index| index.url != physical_url)
        );
        assert!(
            locations
                .allowed_indexes()
                .iter()
                .all(|index| index.url != physical_url)
        );

        let ordinary = Index::from_str("https://ordinary.example.com/simple/")?;
        let locations = locations.combine(vec![ordinary], Vec::new(), false)?;
        assert_eq!(
            index_urls(locations.simple_indexes()),
            [
                "https://pypi.org/simple/",
                "https://ordinary.example.com/simple/"
            ]
        );
        assert_eq!(
            locations
                .proxy_indexes()
                .map(|proxy| proxy.raw_url().as_str())
                .collect::<Vec<_>>(),
            [physical_url.as_str()]
        );
        assert_eq!(locations.proxy_routes().count(), 1);

        Ok(())
    }

    #[test]
    fn no_index_suppresses_all_proxy_configuration() -> Result<(), Box<dyn Error>> {
        let proxy = pypi_proxy()?;
        let locations = IndexLocations::new(vec![pypi_index()?], vec![proxy], Vec::new(), false)?
            .combine(Vec::new(), Vec::new(), true)?;

        assert!(locations.default_index().is_none());
        assert_eq!(locations.configured_indexes().count(), 0);
        assert_eq!(locations.proxy_indexes().count(), 0);
        assert_eq!(locations.indexes().count(), 0);
        assert_eq!(locations.fetch_indexes().count(), 0);
        assert_eq!(locations.simple_indexes().count(), 0);
        assert!(locations.allowed_indexes().is_empty());

        Ok(())
    }

    #[test]
    fn ordinary_indexes_with_the_same_url_use_the_first_definition() -> Result<(), Box<dyn Error>> {
        let first: Index = toml::from_str(
            r#"
            name = "first"
            url = "https://index.example.com/simple/"
            cache-control = { api = "no-cache" }
            hash-algorithm = "sha256"
            exclude-newer = false
            "#,
        )?;
        let second: Index = toml::from_str(
            r#"
            name = "second"
            url = "https://index.example.com/simple"
            cache-control = { api = "max-age=300" }
            hash-algorithm = "sha512"
            exclude-newer = "7 days"
            "#,
        )?;
        let url = second.url.clone();
        let locations = IndexLocations::new(vec![first, second], Vec::new(), Vec::new(), false)?;

        assert_eq!(
            locations.request_policy(&url).simple_api_cache_control(),
            Some(HeaderValue::from_static("no-cache")),
        );
        assert_eq!(
            locations.hash_algorithm_for(&url),
            Some(HashAlgorithm::Sha256)
        );
        assert_eq!(
            locations.exclude_newer_for(&url, &"demo".parse()?),
            Some(&ExcludeNewerOverride::Disabled),
        );

        Ok(())
    }

    #[test]
    fn test_index_url_parse_valid_paths() {
        // Absolute path
        assert!(is_disambiguated_path("/absolute/path"));
        // Relative path
        assert!(is_disambiguated_path("./relative/path"));
        assert!(is_disambiguated_path("../../relative/path"));
        if cfg!(windows) {
            // Windows absolute path
            assert!(is_disambiguated_path("C:/absolute/path"));
            // Windows relative path
            assert!(is_disambiguated_path(".\\relative\\path"));
            assert!(is_disambiguated_path("..\\..\\relative\\path"));
        }
    }

    #[test]
    fn test_index_url_parse_ambiguous_paths() {
        // Test single-segment ambiguous path
        assert!(!is_disambiguated_path("index"));
        // Test multi-segment ambiguous path
        assert!(!is_disambiguated_path("relative/path"));
    }

    #[test]
    fn test_index_url_parse_with_schemes() {
        assert!(is_disambiguated_path("file:///absolute/path"));
        assert!(is_disambiguated_path("https://registry.com/simple/"));
        assert!(is_disambiguated_path(
            "git+https://github.com/example/repo.git"
        ));
    }

    #[test]
    fn named_indexes_use_first_definition() -> Result<(), Box<dyn Error>> {
        let first = Index::from_str("shared=https://first.example.com/simple")?;
        let mut shadowed = Index::from_str("shared=https://shadowed.example.com/simple")?;
        shadowed.explicit = true;
        let mut explicit = Index::from_str("explicit=https://explicit.example.com/simple")?;
        explicit.explicit = true;
        let shadowed_implicit =
            Index::from_str("explicit=https://shadowed-implicit.example.com/simple")?;
        let mut default = Index::from_str("default=https://default.example.com/simple")?;
        default.default = true;

        let locations = IndexLocations::new(
            vec![first, shadowed, explicit, shadowed_implicit, default],
            vec![],
            vec![],
            false,
        )?;

        assert_eq!(
            index_urls(locations.simple_indexes()),
            [
                "https://first.example.com/simple",
                "https://explicit.example.com/simple",
                "https://default.example.com/simple",
            ]
        );
        assert_eq!(
            index_urls(locations.implicit_indexes()),
            ["https://first.example.com/simple"]
        );
        assert_eq!(
            index_urls(locations.explicit_indexes()),
            ["https://explicit.example.com/simple"]
        );
        assert_eq!(
            index_urls(locations.indexes()),
            [
                "https://first.example.com/simple",
                "https://default.example.com/simple",
            ]
        );
        assert_eq!(
            index_urls(locations.defined_indexes()),
            [
                "https://first.example.com/simple",
                "https://explicit.example.com/simple",
                "https://default.example.com/simple",
            ]
        );

        Ok(())
    }

    #[test]
    fn unnamed_indexes_are_not_deduplicated() -> Result<(), Box<dyn Error>> {
        let first = Index::from_str("https://first.example.com/simple")?;
        let repeated = Index::from_str("https://first.example.com/simple")?;
        let last = Index::from_str("https://last.example.com/simple")?;
        let locations = IndexLocations::new(vec![first, repeated, last], vec![], vec![], false)?;
        let expected = [
            "https://first.example.com/simple",
            "https://first.example.com/simple",
            "https://last.example.com/simple",
        ];

        assert_eq!(index_urls(locations.simple_indexes()), expected);
        assert_eq!(index_urls(locations.implicit_indexes()), expected);
        assert_eq!(index_urls(locations.defined_indexes()), expected);
        assert_eq!(
            index_urls(locations.fetch_indexes()),
            [
                "https://first.example.com/simple",
                "https://last.example.com/simple",
                "https://pypi.org/simple",
            ]
        );

        Ok(())
    }

    #[test]
    fn shadowed_default_falls_back_to_pypi() -> Result<(), Box<dyn Error>> {
        let first = Index::from_str("shared=https://first.example.com/simple")?;
        let mut shadowed = Index::from_str("shared=https://shadowed.example.com/simple")?;
        shadowed.default = true;
        let locations = IndexLocations::new(vec![first, shadowed], vec![], vec![], false)?;

        assert_eq!(
            index_urls(locations.default_index()),
            ["https://pypi.org/simple"]
        );
        assert_eq!(
            index_urls(locations.indexes()),
            [
                "https://first.example.com/simple",
                "https://pypi.org/simple",
            ]
        );

        Ok(())
    }

    #[test]
    fn fetch_indexes_deduplicates_raw_urls() -> Result<(), Box<dyn Error>> {
        let url = IndexUrl::from_str("https://index.example.com/simple").unwrap();
        let mut first = Index::from(url.clone());
        first.name = Some(IndexName::from_str("first").unwrap());
        let mut second = Index::from(url);
        second.name = Some(IndexName::from_str("second").unwrap());
        second.default = true;
        let locations = IndexLocations::new(vec![first, second], Vec::new(), Vec::new(), false)?;

        assert_eq!(locations.indexes().count(), 2);
        assert_eq!(locations.fetch_indexes().count(), 1);
        Ok(())
    }

    #[test]
    fn test_cache_control_lookup() -> Result<(), Box<dyn Error>> {
        let configured = IndexUrl::from_str("https://index1.example.com/simple")?;
        let unconfigured = IndexUrl::from_str("https://index2.example.com/simple")?;
        let locations = IndexLocations::new(
            vec![
                Index {
                    cache_control: Some(IndexCacheControl {
                        api: Some(HeaderValue::from_static("max-age=300")),
                        files: Some(HeaderValue::from_static("max-age=1800")),
                    }),
                    ..Index::from(configured.clone())
                },
                Index::from(unconfigured.clone()),
            ],
            Vec::new(),
            Vec::new(),
            false,
        )?;

        let policy = locations.request_policy(&configured);
        assert_eq!(
            policy.simple_api_cache_control(),
            Some(HeaderValue::from_static("max-age=300"))
        );
        assert_eq!(
            policy.artifact_cache_control(),
            Some(HeaderValue::from_static("max-age=1800"))
        );

        let policy = locations.request_policy(&unconfigured);
        assert_eq!(policy.simple_api_cache_control(), None);
        assert_eq!(policy.artifact_cache_control(), None);

        let unknown = IndexUrl::from_str("https://download.pytorch.org/whl/cu118")?;
        let policy = locations.request_policy(&unknown);
        assert_eq!(policy.simple_api_cache_control(), None);
        assert_eq!(policy.artifact_cache_control(), None);
        assert_eq!(
            policy.status_code_strategy(),
            IndexStatusCodeStrategy::Default
        );
        Ok(())
    }

    #[test]
    fn request_policy_distinguishes_configured_and_builtin_status_codes()
    -> Result<(), Box<dyn Error>> {
        let url = IndexUrl::from_str("https://download.pytorch.org/whl/cu118")?;
        let implicit = IndexLocations::new(vec![Index::from(url.clone())], vec![], vec![], false)?;
        let explicit: Index = toml::from_str(
            r#"url = "https://download.pytorch.org/whl/cu118"
               ignore-error-codes = [403]"#,
        )?;
        let explicit = IndexLocations::new(vec![explicit], vec![], vec![], false)?;
        let implicit_policy = implicit.request_policy(&url);
        let explicit_policy = explicit.request_policy(&url);
        let capabilities = IndexCapabilities::default();
        for policy in [implicit_policy, explicit_policy] {
            assert_eq!(
                policy.status_code_strategy().handle_status_code(
                    StatusCode::FORBIDDEN,
                    &url,
                    &capabilities,
                ),
                IndexStatusCodeDecision::Ignore
            );
        }
        assert!(!implicit_policy.ignores_error_code(StatusCode::FORBIDDEN));
        assert!(explicit_policy.ignores_error_code(StatusCode::FORBIDDEN));
        Ok(())
    }

    #[test]
    fn empty_ignored_status_codes_override_pytorch_default() -> Result<(), Box<dyn Error>> {
        let url = IndexUrl::from_str("https://download.pytorch.org/whl/cu118")?;
        let index: Index = toml::from_str(
            r#"url = "https://download.pytorch.org/whl/cu118"
               ignore-error-codes = []"#,
        )?;
        let locations = IndexLocations::new(vec![index], vec![], vec![], false)?;
        let policy = locations.request_policy(&url);
        let capabilities = IndexCapabilities::default();
        assert_eq!(
            policy.status_code_strategy().handle_status_code(
                StatusCode::FORBIDDEN,
                &url,
                &capabilities,
            ),
            IndexStatusCodeDecision::Fail(StatusCode::FORBIDDEN)
        );
        Ok(())
    }

    #[test]
    fn test_pytorch_default_cache_control() -> Result<(), Box<dyn Error>> {
        let url = IndexUrl::from_str("https://download.pytorch.org/whl/cu118")?;
        let locations = IndexLocations::new(
            vec![Index::from(url.clone())],
            Vec::new(),
            Vec::new(),
            false,
        )?;
        let policy = locations.request_policy(&url);
        assert_eq!(policy.simple_api_cache_control(), None);
        assert_eq!(
            policy.artifact_cache_control(),
            Some(HeaderValue::from_static(
                "max-age=365000000, immutable, public",
            ))
        );
        assert_eq!(policy.configured_files_cache_control(), None);
        Ok(())
    }

    #[test]
    fn test_pytorch_user_override_cache_control() -> Result<(), Box<dyn Error>> {
        let url = IndexUrl::from_str("https://download.pytorch.org/whl/cu118")?;
        let index = Index {
            cache_control: Some(IndexCacheControl {
                api: Some(HeaderValue::from_static("no-cache")),
                files: Some(HeaderValue::from_static("max-age=3600")),
            }),
            ..Index::from(url.clone())
        };
        let locations = IndexLocations::new(vec![index], Vec::new(), Vec::new(), false)?;
        let policy = locations.request_policy(&url);
        assert_eq!(
            policy.simple_api_cache_control(),
            Some(HeaderValue::from_static("no-cache"))
        );
        assert_eq!(
            policy.artifact_cache_control(),
            Some(HeaderValue::from_static("max-age=3600"))
        );
        Ok(())
    }

    #[test]
    fn test_nvidia_default_cache_control() -> Result<(), Box<dyn Error>> {
        let url = IndexUrl::from_str("https://pypi.nvidia.com")?;
        let locations = IndexLocations::new(
            vec![Index::from(url.clone())],
            Vec::new(),
            Vec::new(),
            false,
        )?;
        let policy = locations.request_policy(&url);
        assert_eq!(policy.simple_api_cache_control(), None);
        assert_eq!(
            policy.artifact_cache_control(),
            Some(HeaderValue::from_static(
                "max-age=365000000, immutable, public",
            ))
        );
        Ok(())
    }
}
