use std::collections::BTreeMap;
use std::fmt::{self, Debug, Formatter};
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use async_http_range_reader::AsyncHttpRangeReader;
use futures::{FutureExt, StreamExt, TryStreamExt};
use http::{HeaderMap, StatusCode};
use itertools::Either;
use reqwest::{Proxy, Response};
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OnceCell, Semaphore};
use tracing::{Instrument, Span, debug, info_span, instrument, trace, warn};

use uv_auth::{CredentialsCache, Indexes};
use uv_cache::{Archive, Cache, CacheBucket, CacheEntry, WheelCache};
use uv_cache_key::cache_digest;
use uv_configuration::IndexStrategy;
use uv_configuration::KeyringProviderType;
use uv_distribution_filename::{DistFilename, DistFilenameError, WheelFilename};
use uv_distribution_types::{
    BuiltDist, DirectUrlBuiltDist, FileLocation, Index, IndexCapabilities, IndexEntryFilename,
    IndexFormat, IndexLocations, IndexMetadataRef, IndexStatusCodeDecision,
    IndexStatusCodeStrategy, IndexUrl, Name, RegistryBuiltWheel, VariantsJsonContent, VerbatimFile,
};
use uv_extract::hash::Hasher;
use uv_git::{GitHttpSettings, GitResolver, Reporter};
use uv_metadata::{WheelMetadata, read_archive_metadata, read_metadata_async_stream};
use uv_normalize::PackageName;
use uv_pep440::{Version, VersionSpecifiers};
use uv_pep508::MarkerEnvironment;
use uv_platform_tags::Platform;
use uv_preview::PreviewFeature;
use uv_pypi_types::{Digest, HashDigest, HashDigests, ProjectStatus, Yanked};
use uv_pypi_types::{PypiSimpleDetail, PypiSimpleIndex, ResolutionMetadata};
use uv_redacted::SafeUrl;
use uv_small_str::SmallString;
use uv_torch::TorchStrategy;
use uv_warnings::warn_user_once;

use self::registry_wheel_request::RegistryWheelRequest;
use crate::base_client::{BaseClientBuilder, ClientBuildError, ExtraMiddleware, RedirectPolicy};
use crate::cached_client::CacheControl;
use crate::flat_index::{FlatIndexEntry, FlatIndexPackage};
use crate::html::SimpleDetailHTML;
use crate::remote_metadata::wheel_metadata_from_remote_zip;
use crate::rkyvutil::OwnedArchive;
use crate::{
    BaseClient, CachedClient, Error, ErrorKind, FlatIndexClient, RedirectClientWithMiddleware,
    RetryState,
};

mod registry_wheel_request;

/// Cache parsed core metadata and variant requirements from the same wheel.
#[derive(Serialize, Deserialize)]
struct CachedVariantWheelMetadata {
    core: ResolutionMetadata,
    variant: Box<VariantsJsonContent>,
}

impl CachedVariantWheelMetadata {
    fn new(
        core: ResolutionMetadata,
        variant: Option<Box<VariantsJsonContent>>,
    ) -> Result<Self, uv_metadata::Error> {
        let variant = variant.ok_or(uv_metadata::Error::MissingVariantMetadata)?;
        Ok(Self { core, variant })
    }
}

/// A builder for an [`RegistryClient`].
#[derive(Debug, Clone)]
pub struct RegistryClientBuilder<'a> {
    index_locations: IndexLocations,
    index_strategy: IndexStrategy,
    torch_backend: Option<TorchStrategy>,
    cache: Cache,
    base_client_builder: BaseClientBuilder<'a>,
    metadata_range_request: MetadataRangeRequest,
}

impl<'a> RegistryClientBuilder<'a> {
    pub fn new(base_client_builder: BaseClientBuilder<'a>, cache: Cache) -> Self {
        let metadata_range_request = base_client_builder.configured_metadata_range_request();
        Self {
            index_locations: IndexLocations::default(),
            index_strategy: IndexStrategy::default(),
            torch_backend: None,
            cache,
            base_client_builder: base_client_builder.redirect(RedirectPolicy::RetriggerMiddleware),
            metadata_range_request,
        }
    }

    #[must_use]
    pub fn with_reqwest_client(mut self, client: reqwest::Client) -> Self {
        self.base_client_builder = self.base_client_builder.custom_client(client);
        self
    }

    #[must_use]
    pub fn index_locations(mut self, index_locations: IndexLocations) -> Self {
        self.index_locations = index_locations;
        self
    }

    #[must_use]
    pub fn index_strategy(mut self, index_strategy: IndexStrategy) -> Self {
        self.index_strategy = index_strategy;
        self
    }

    #[must_use]
    pub fn torch_backend(mut self, torch_backend: Option<TorchStrategy>) -> Self {
        self.torch_backend = torch_backend;
        self
    }

    #[must_use]
    pub fn keyring(mut self, keyring_type: KeyringProviderType) -> Self {
        self.base_client_builder = self.base_client_builder.keyring(keyring_type);
        self
    }

    #[must_use]
    pub fn cache(mut self, cache: Cache) -> Self {
        self.cache = cache;
        self
    }

    #[must_use]
    pub fn extra_middleware(mut self, middleware: ExtraMiddleware) -> Self {
        self.base_client_builder = self.base_client_builder.extra_middleware(middleware);
        self
    }

    #[must_use]
    pub fn markers(mut self, markers: &'a MarkerEnvironment) -> Self {
        self.base_client_builder = self.base_client_builder.markers(markers);
        self
    }

    #[must_use]
    pub fn platform(mut self, platform: &'a Platform) -> Self {
        self.base_client_builder = self.base_client_builder.platform(platform);
        self
    }

    #[must_use]
    pub fn proxy(mut self, proxy: Proxy) -> Self {
        self.base_client_builder = self.base_client_builder.proxy(proxy);
        self
    }

    /// Allows credentials to be propagated on cross-origin redirects.
    ///
    /// WARNING: This should only be available for tests. In production code, propagating credentials
    /// during cross-origin redirects can lead to security vulnerabilities including credential
    /// leakage to untrusted domains.
    #[cfg(test)]
    #[must_use]
    fn allow_cross_origin_credentials(mut self) -> Self {
        self.base_client_builder = self.base_client_builder.allow_cross_origin_credentials();
        self
    }

    pub fn build(self) -> Result<RegistryClient, ClientBuildError> {
        self.build_inner(None)
    }

    /// Share the underlying client between two different middleware configurations.
    pub fn wrap_existing(self, existing: &BaseClient) -> Result<RegistryClient, ClientBuildError> {
        self.build_inner(Some(existing))
    }

    /// Cache explicitly configured credentials for indexes and proxy artifact hosts.
    fn cache_index_credentials(&self) -> Result<(), ClientBuildError> {
        for index in self
            .index_locations
            .known_indexes()
            .filter(|index| self.index_locations.proxy_route_for(index.url()).is_none())
        {
            self.cache_credentials_for_index(index)?;
        }

        for proxy in self.index_locations.proxy_routes() {
            self.cache_credentials_for_index(proxy.index())?;
            self.base_client_builder
                .store_credentials_from_url(proxy.artifact_base_url())?;
        }

        Ok(())
    }

    fn cache_credentials_for_index(&self, index: &Index) -> Result<(), ClientBuildError> {
        if let Some(credentials) = index.credentials()? {
            trace!(
                "Read credentials for index `{}`",
                index
                    .name
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| index.url().to_string())
            );
            if let Some(root_url) = index.root_url() {
                self.base_client_builder
                    .store_credentials(&root_url, credentials.clone());
            }
            self.base_client_builder
                .store_credentials(index.raw_url(), credentials);
        }
        Ok(())
    }

    fn build_inner(
        self,
        existing: Option<&BaseClient>,
    ) -> Result<RegistryClient, ClientBuildError> {
        if self.index_locations.proxy_indexes().next().is_some()
            && !self
                .base_client_builder
                .preview()
                .is_enabled(PreviewFeature::ProxyIndex)
        {
            warn_user_once!(
                "Proxy indexes are experimental and may change without warning. Pass `--preview-features {}` to disable this warning.",
                PreviewFeature::ProxyIndex
            );
        }

        self.cache_index_credentials()?;

        // Wrap in any relevant middleware and handle connectivity.
        let builder = self
            .base_client_builder
            .indexes(Indexes::from(&self.index_locations));
        let client = if let Some(existing) = existing {
            builder.wrap_existing(existing)
        } else {
            builder.build()?
        };

        let read_timeout = client.read_timeout();
        let connectivity = client.connectivity();

        // Wrap in the cache middleware.
        let client = CachedClient::new(client);

        let simple_metadata = SimpleMetadataCache::new(&self.index_locations, self.index_strategy);
        Ok(RegistryClient {
            indexes: self.index_locations,
            index_strategy: self.index_strategy,
            torch_backend: self.torch_backend,
            cache: self.cache,
            connectivity,
            client,
            read_timeout,
            flat_indexes: Arc::default(),
            simple_metadata: Arc::new(simple_metadata),
            registry_wheels: Arc::default(),
            parse_concurrency: Arc::new(Semaphore::new(
                thread::available_parallelism().map_or(1, |parallelism| parallelism.get().min(4)),
            )),
            parse_memory: Arc::new(Semaphore::new(8 * 1024 * 1024)),
            metadata_range_request: self.metadata_range_request,
        })
    }
}

/// A client for fetching packages from a `PyPI`-compatible index.
#[derive(Debug, Clone)]
pub struct RegistryClient {
    /// The indexes to use for fetching packages.
    indexes: IndexLocations,
    /// The strategy to use when fetching across multiple indexes.
    index_strategy: IndexStrategy,
    /// The strategy to use when selecting a PyTorch backend, if any.
    torch_backend: Option<TorchStrategy>,
    /// The underlying HTTP client.
    client: CachedClient,
    /// Used for the remote wheel METADATA cache.
    cache: Cache,
    /// The connectivity mode to use.
    connectivity: Connectivity,
    /// Client HTTP read timeout.
    read_timeout: Duration,
    /// The flat index entries for each `--find-links`-style index URL, with one slot per index.
    flat_indexes: Arc<Mutex<FlatIndexCache>>,
    /// Successful Simple API listings shared by resolvers using this client.
    simple_metadata: Arc<SimpleMetadataCache>,
    /// Cached and in-flight responses for individual remote registry wheels.
    registry_wheels: Arc<Mutex<RegistryWheelCache>>,
    /// Bound CPU work for large remote index responses independently of network requests.
    parse_concurrency: Arc<Semaphore>,
    /// Limit decoded input bytes held by offloaded parsers, independently of parsed output size.
    parse_memory: Arc<Semaphore>,
    /// The behavior when metadata range requests are unsupported.
    metadata_range_request: MetadataRangeRequest,
}

/// The behavior when wheel metadata cannot be fetched with HTTP range requests.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub enum MetadataRangeRequest {
    /// Download the entire wheel to read the metadata.
    #[default]
    Fallback,
    /// Fail instead of downloading the entire wheel.
    Require,
}

impl From<bool> for MetadataRangeRequest {
    fn from(require: bool) -> Self {
        if require {
            Self::Require
        } else {
            Self::Fallback
        }
    }
}

/// The format of the package metadata returned by querying an index.
#[derive(Debug)]
pub enum MetadataFormat {
    /// The metadata adheres to the Simple Repository API format.
    Simple(Arc<OwnedArchive<SimpleDetailMetadata>>),
    /// The metadata consists of a list of distributions from a "flat" index.
    Flat(Arc<FlatIndexPackage>),
}

impl RegistryClient {
    /// Return the configured package index locations.
    pub fn index_locations(&self) -> &IndexLocations {
        &self.indexes
    }

    /// Return the [`CachedClient`] used by this client.
    pub fn cached_client(&self) -> &CachedClient {
        &self.client
    }

    /// Return the [`BaseClient`] used by this client.
    pub fn uncached_client(&self, url: &SafeUrl) -> &RedirectClientWithMiddleware {
        self.client.uncached().for_host(url)
    }

    /// Return the [`GitHttpSettings`] for fetching from the given URL.
    pub fn git_http_settings(&self, url: &SafeUrl) -> GitHttpSettings {
        self.client.uncached().git_http_settings(url)
    }

    /// Return the [`Connectivity`] mode used by this client.
    pub fn connectivity(&self) -> Connectivity {
        self.connectivity
    }

    /// Return the timeout this client is configured with, in seconds.
    pub fn read_timeout(&self) -> Duration {
        self.read_timeout
    }

    pub fn credentials_cache(&self) -> &CredentialsCache {
        self.client.uncached().credentials_cache()
    }

    /// Return the appropriate index URLs for the given [`PackageName`].
    fn index_urls_for(
        &self,
        package_name: &PackageName,
    ) -> impl Iterator<Item = IndexMetadataRef<'_>> {
        self.torch_backend
            .as_ref()
            .and_then(|torch_backend| {
                torch_backend
                    .applies_to(package_name)
                    .then(|| torch_backend.index_urls())
                    .map(|indexes| indexes.map(IndexMetadataRef::from))
            })
            .map(Either::Left)
            .unwrap_or_else(|| {
                Either::Right(self.indexes.fetch_indexes().map(IndexMetadataRef::from))
            })
    }

    /// Return the appropriate [`IndexStrategy`] for the given [`PackageName`].
    fn index_strategy_for(&self, package_name: &PackageName) -> IndexStrategy {
        self.torch_backend
            .as_ref()
            .and_then(|torch_backend| {
                torch_backend
                    .applies_to(package_name)
                    .then_some(IndexStrategy::UnsafeFirstMatch)
            })
            .unwrap_or(self.index_strategy)
    }

    /// Fetch package metadata from an index.
    ///
    /// Supports both the "Simple" API and `--find-links`-style flat indexes.
    ///
    /// "Simple" here refers to [PEP 503 – Simple Repository API](https://peps.python.org/pep-0503/)
    /// and [PEP 691 – JSON-based Simple API for Python Package Indexes](https://peps.python.org/pep-0691/),
    /// which the PyPI JSON API implements.
    pub async fn simple_detail<'index>(
        &'index self,
        package_name: &PackageName,
        index: Option<IndexMetadataRef<'index>>,
        capabilities: &IndexCapabilities,
        download_concurrency: &Semaphore,
    ) -> Result<Vec<(&'index IndexUrl, MetadataFormat)>, Error> {
        self.simple_detail_inner(
            package_name,
            index,
            capabilities,
            download_concurrency,
            None,
        )
        .await
    }

    /// Fetch package listings once per index for resolutions sharing this client.
    ///
    /// Resolvers share successful listings and the preceding HTTP 404s from a first-index
    /// search. Each resolver ranks the returned artifacts independently.
    pub async fn simple_detail_for_resolution<'index>(
        &'index self,
        package_name: &PackageName,
        index: Option<IndexMetadataRef<'index>>,
        capabilities: &IndexCapabilities,
        download_concurrency: &Semaphore,
    ) -> Result<Vec<(&'index IndexUrl, MetadataFormat)>, Error> {
        self.simple_detail_inner(
            package_name,
            index,
            capabilities,
            download_concurrency,
            Some(&self.simple_metadata),
        )
        .await
    }

    #[instrument(name = "simple_detail", skip_all, fields(package = % package_name))]
    async fn simple_detail_inner<'index>(
        &'index self,
        package_name: &PackageName,
        index: Option<IndexMetadataRef<'index>>,
        capabilities: &IndexCapabilities,
        download_concurrency: &Semaphore,
        cache: Option<&SimpleMetadataCache>,
    ) -> Result<Vec<(&'index IndexUrl, MetadataFormat)>, Error> {
        // If `--no-index` is specified, avoid fetching regardless of whether the index is implicit,
        // explicit, etc.
        if self.indexes.no_index() {
            return Err(ErrorKind::NoIndex(package_name.to_string()).into());
        }

        let indexes = if let Some(index) = index {
            Either::Left(std::iter::once(index))
        } else {
            Either::Right(self.index_urls_for(package_name))
        };

        let mut results = Vec::new();

        match self.index_strategy_for(package_name) {
            // If we're searching for the first index that contains the package, fetch serially.
            IndexStrategy::FirstIndex => {
                // Coalesce implicit searches so concurrent builds don't each probe all the
                // higher-priority indexes before reaching the same listing.
                let mut fallback = if index.is_none()
                    && let Some(fallbacks) = cache.and_then(|cache| cache.fallbacks.as_ref())
                {
                    let slot = fallbacks
                        .lock()
                        .await
                        .entry(package_name.clone())
                        .or_default()
                        .clone();
                    Some(slot.lock_owned().await)
                } else {
                    None
                };
                let first = fallback.as_deref().copied().unwrap_or_default();
                for (position, index) in indexes.enumerate() {
                    // An explicit request may since have found the package at an index
                    // that returned a 404. Honor its priority if we now have a listing.
                    if position < first
                        && let Some(cache) = cache
                    {
                        let url = self.indexes.effective_url(index.url);
                        if !cache
                            .listings
                            .lock()
                            .await
                            .get(&(url.clone(), package_name.clone()))
                            .is_some_and(|slot| slot.initialized())
                        {
                            continue;
                        }
                    }
                    match index.format {
                        IndexFormat::Simple => {
                            let status_code_strategy = self
                                .indexes
                                .request_policy(index.url)
                                .status_code_strategy();
                            match self
                                .simple_detail_single_index(
                                    package_name,
                                    self.indexes.effective_url(index.url),
                                    capabilities,
                                    status_code_strategy,
                                    download_concurrency,
                                    cache,
                                )
                                .await?
                            {
                                SimpleMetadataSearchOutcome::Found(metadata) => {
                                    if let Some(first) = fallback.as_deref_mut() {
                                        *first = position;
                                    }
                                    results.push((index.url, MetadataFormat::Simple(metadata)));
                                    break;
                                }
                                // A 404 can be remembered if a later index contains the package.
                                SimpleMetadataSearchOutcome::NotFound => {}
                                // An ignored status or offline miss must remain retryable.
                                SimpleMetadataSearchOutcome::Unavailable => fallback = None,
                                // The search failed because of an HTTP status code that we don't ignore for
                                // this index. We end our search here.
                                SimpleMetadataSearchOutcome::StatusCodeFailure(status_code) => {
                                    debug!(
                                        "Indexes search failed because of status code failure: {status_code}"
                                    );
                                    break;
                                }
                            }
                        }
                        IndexFormat::Flat => {
                            fallback = None;
                            let _permit = download_concurrency.acquire().await;
                            let entries = self.flat_single_index(package_name, index.url).await?;
                            if entries
                                .entries()
                                .iter()
                                .any(|entry| entry.filename().is_distribution())
                            {
                                results.push((index.url, MetadataFormat::Flat(entries)));
                                break;
                            }
                        }
                    }
                }
            }

            // Otherwise, fetch concurrently.
            IndexStrategy::UnsafeBestMatch | IndexStrategy::UnsafeFirstMatch => {
                results = futures::stream::iter(indexes)
                    .map(async |index| {
                        match index.format {
                            IndexFormat::Simple => {
                                // For unsafe matches, ignore authentication failures.
                                let status_code_strategy =
                                    IndexStatusCodeStrategy::ignore_authentication_error_codes();
                                let metadata = match self
                                    .simple_detail_single_index(
                                        package_name,
                                        self.indexes.effective_url(index.url),
                                        capabilities,
                                        status_code_strategy,
                                        download_concurrency,
                                        cache,
                                    )
                                    .await?
                                {
                                    SimpleMetadataSearchOutcome::Found(metadata) => Some(metadata),
                                    _ => None,
                                };
                                Ok((index.url, metadata.map(MetadataFormat::Simple)))
                            }
                            IndexFormat::Flat => {
                                let _permit = download_concurrency.acquire().await;
                                let entries =
                                    self.flat_single_index(package_name, index.url).await?;
                                Ok((index.url, Some(MetadataFormat::Flat(entries))))
                            }
                        }
                    })
                    .buffered(8)
                    .filter_map(async |result: Result<_, Error>| match result {
                        Ok((index, Some(metadata))) => Some(Ok((index, metadata))),
                        Ok((_, None)) => None,
                        Err(err) => Some(Err(err)),
                    })
                    .try_collect::<Vec<_>>()
                    .await?;
            }
        }

        if results.is_empty() {
            return match self.connectivity {
                Connectivity::Online => {
                    Err(ErrorKind::RemotePackageNotFound(package_name.clone()).into())
                }
                Connectivity::Offline => Err(ErrorKind::Offline(package_name.to_string()).into()),
            };
        }

        Ok(results)
    }

    /// Fetch and combine entries for a package from the configured legacy `--find-links` locations.
    #[instrument(skip_all, fields(package = % package_name))]
    pub async fn find_links_entries(
        &self,
        package_name: &PackageName,
        download_concurrency: &Semaphore,
    ) -> Result<Vec<FlatIndexEntry>, Error> {
        Ok(futures::stream::iter(self.indexes.flat_indexes())
            .map(async |index| {
                let _permit = download_concurrency.acquire().await;
                self.flat_single_index(package_name, index.url()).await
            })
            .buffered(8)
            .try_collect::<Vec<_>>()
            .await?
            .iter()
            .flat_map(|package| package.entries().iter().cloned())
            .collect())
    }

    /// Fetch the [`FlatIndexEntry`] entries for a given package from a single `--find-links` index.
    async fn flat_single_index(
        &self,
        package_name: &PackageName,
        index: &IndexUrl,
    ) -> Result<Arc<FlatIndexPackage>, Error> {
        // Each flat index gets its own slot, so lookups for the same index share a fetch while
        // unrelated indexes can proceed concurrently.
        let flat_index_slot = {
            let mut cache = self.flat_indexes.lock().await;
            cache.get_or_insert(index.clone())
        };
        let mut flat_index = flat_index_slot.lock().await;

        if let Some(entries) = flat_index.as_ref() {
            return Ok(entries.get(package_name).cloned().unwrap_or_default());
        }

        let client = FlatIndexClient::new(self.cached_client(), self.connectivity, &self.cache);

        // Fetch the entries for the index.
        let (entries_by_package, _) = client
            .fetch_index(index)
            .await
            .map_err(ErrorKind::Flat)?
            .into_packages();
        let package_entries = entries_by_package
            .get(package_name)
            .cloned()
            .unwrap_or_default();

        // Write to the cache.
        *flat_index = Some(entries_by_package);

        Ok(package_entries)
    }

    /// Fetch the [`SimpleDetailMetadata`] from a single index for a given package.
    ///
    /// The index can either be a PEP 503-compatible remote repository, or a local directory laid
    /// out in the same format.
    async fn simple_detail_single_index(
        &self,
        package_name: &PackageName,
        index: &IndexUrl,
        capabilities: &IndexCapabilities,
        status_code_strategy: IndexStatusCodeStrategy<'_>,
        download_concurrency: &Semaphore,
        cache: Option<&SimpleMetadataCache>,
    ) -> Result<SimpleMetadataSearchOutcome, Error> {
        let fetch = || async {
            let _permit = download_concurrency.acquire().await;
            self.fetch_simple_detail(package_name, index)
                .await
                .map(Arc::new)
        };
        let result = if let Some(cache) = cache {
            let slot = cache
                .listings
                .lock()
                .await
                .entry((index.clone(), package_name.clone()))
                .or_default()
                .clone();
            // Waiters don't consume download permits. A failed or cancelled fetch
            // leaves the slot empty so another resolver can retry.
            slot.get_or_try_init(fetch).await.cloned()
        } else {
            fetch().await
        };

        match result {
            Ok(metadata) => Ok(SimpleMetadataSearchOutcome::Found(metadata)),
            Err(err) => match err.kind() {
                ErrorKind::WrappedReqwestError(.., reqwest_err) => {
                    let Some(status_code) = reqwest_err.status() else {
                        return Err(err);
                    };
                    let decision =
                        status_code_strategy.handle_status_code(status_code, index, capabilities);
                    match decision {
                        IndexStatusCodeDecision::Ignore if status_code == StatusCode::NOT_FOUND => {
                            Ok(SimpleMetadataSearchOutcome::NotFound)
                        }
                        IndexStatusCodeDecision::Ignore => {
                            Ok(SimpleMetadataSearchOutcome::Unavailable)
                        }
                        IndexStatusCodeDecision::Fail(
                            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                        ) => Ok(SimpleMetadataSearchOutcome::StatusCodeFailure(status_code)),
                        IndexStatusCodeDecision::Fail(_) => Err(err),
                    }
                }

                ErrorKind::Offline(_) | ErrorKind::LocalPackageNotFound(_) => {
                    Ok(SimpleMetadataSearchOutcome::Unavailable)
                }

                _ => Err(err),
            },
        }
    }

    /// Read the unfiltered listing from the effective index URL.
    async fn fetch_simple_detail(
        &self,
        package_name: &PackageName,
        index: &IndexUrl,
    ) -> Result<OwnedArchive<SimpleDetailMetadata>, Error> {
        // Format the URL for PyPI.
        let mut url = index.url().clone();
        url.path_segments_mut()
            .map_err(|()| ErrorKind::CannotBeABase(index.url().clone()))?
            .pop_if_empty()
            .push(package_name.as_ref())
            // The URL *must* end in a trailing slash for proper relative path behavior
            // ref https://github.com/servo/rust-url/issues/333
            .push("");

        trace!("Fetching metadata for `{package_name}` from `{url}`");

        let cache_entry = self.cache.entry(
            CacheBucket::Simple,
            WheelCache::Index(index).root(),
            format!("{package_name}.rkyv"),
        );
        let cache_control = match self.connectivity {
            Connectivity::Online
                if let Some(header) = self
                    .indexes
                    .request_policy(index)
                    .simple_api_cache_control() =>
            {
                CacheControl::Override(header)
            }
            Connectivity::Online => CacheControl::from(
                self.cache
                    .freshness(&cache_entry, Some(package_name), None)
                    .map_err(ErrorKind::Io)?,
            ),
            Connectivity::Offline => CacheControl::AllowStale,
        };

        // Acquire an advisory lock, to guard against concurrent writes.
        #[cfg(windows)]
        let _lock = {
            let lock_entry = cache_entry.with_file(format!("{package_name}.lock"));
            lock_entry.lock().await.map_err(ErrorKind::CacheLock)?
        };

        if matches!(index, IndexUrl::Path(_)) {
            self.fetch_local_simple_detail(package_name, &url).await
        } else {
            self.fetch_remote_simple_detail(package_name, &url, &cache_entry, cache_control)
                .await
        }
    }

    /// Fetch the [`SimpleDetailMetadata`] from a remote URL, using the PEP 503 Simple Repository API.
    async fn fetch_remote_simple_detail(
        &self,
        package_name: &PackageName,
        url: &SafeUrl,
        cache_entry: &CacheEntry,
        cache_control: CacheControl,
    ) -> Result<OwnedArchive<SimpleDetailMetadata>, Error> {
        let simple_request = self
            .uncached_client(url)
            .get(url.clone())
            .header("Accept-Encoding", "gzip, deflate, zstd")
            .header("Accept", MediaType::pypi())
            .build()
            .map_err(|err| {
                ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
            })?;
        let parse_simple_response = |response: Response, _: &mut RetryState| {
            async {
                // Use the response URL, rather than the request URL, as the base for relative URLs.
                // This ensures that we handle redirects and other URL transformations correctly.
                let url = SafeUrl::from_url(response.url().clone());

                let content_type = response
                    .headers()
                    .get("content-type")
                    .ok_or_else(|| Error::from(ErrorKind::MissingContentType(url.clone())))?;
                let content_type = content_type.to_str().map_err(|err| {
                    Error::from(ErrorKind::InvalidContentTypeHeader(url.clone(), err))
                })?;
                let media_type = content_type.split(';').next().unwrap_or(content_type);
                let media_type = MediaType::from_str(media_type).ok_or_else(|| {
                    Error::from(ErrorKind::UnsupportedMediaType(
                        url.clone(),
                        media_type.to_string(),
                    ))
                })?;

                let package_name = package_name.clone();
                match media_type {
                    MediaType::PypiV1Json => {
                        let bytes = response.bytes().await.map_err(|err| {
                            ErrorKind::from_reqwest(
                                url.clone(),
                                err,
                                self.client.certificate_source(),
                            )
                        })?;

                        self.parse_simple_body(bytes.len(), move || {
                            let data: PypiSimpleDetail = serde_json::from_slice(bytes.as_ref())
                                .map_err(|err| Error::from_json_err(err, url.clone()))?;
                            let unarchived = SimpleDetailMetadata::from_pypi_files(
                                data.files,
                                &package_name,
                                data.project_status,
                                &url,
                            );
                            OwnedArchive::from_unarchived(&unarchived)
                        })
                        .await
                    }
                    MediaType::PypiV1Html | MediaType::TextHtml => {
                        let text = response.text().await.map_err(|err| {
                            ErrorKind::from_reqwest(
                                url.clone(),
                                err,
                                self.client.certificate_source(),
                            )
                        })?;
                        self.parse_simple_body(text.len(), move || {
                            let unarchived =
                                SimpleDetailMetadata::from_html(&text, &package_name, &url)?;
                            OwnedArchive::from_unarchived(&unarchived)
                        })
                        .await
                    }
                }
            }
            .boxed_local()
            .instrument(info_span!("parse_simple_api", package = %package_name))
        };
        let simple = self
            .cached_client()
            .get_cacheable_with_retry(
                simple_request,
                cache_entry,
                cache_control,
                parse_simple_response,
            )
            .await?;
        Ok(simple)
    }

    /// Offload large remote index parsing so sibling HTTP futures can make progress.
    ///
    /// `body_size` counts decoded input bytes, excluding allocations produced by parsing. Small
    /// bodies or bodies that cannot fit the shared worker and byte budgets are parsed inline
    /// without waiting. Offloaded work retains both permits until its result is collected or
    /// dropped, even if the caller is cancelled.
    async fn parse_simple_body(
        &self,
        body_size: usize,
        parse: impl FnOnce() -> Result<OwnedArchive<SimpleDetailMetadata>, Error> + Send + 'static,
    ) -> Result<OwnedArchive<SimpleDetailMetadata>, Error> {
        // Small responses are cheaper to parse inline than to dispatch to another thread.
        if body_size < 512 * 1024 {
            return parse();
        }
        // Oversized permit requests are invalid on 32-bit platforms.
        if body_size > Semaphore::MAX_PERMITS {
            return parse();
        }
        let Ok(body_size) = u32::try_from(body_size) else {
            return parse();
        };
        // Fall back to inline parsing instead of retaining completed response bodies in a queue.
        let Ok(permit) = self.parse_concurrency.clone().try_acquire_owned() else {
            return parse();
        };
        let Ok(memory) = self.parse_memory.clone().try_acquire_many_owned(body_size) else {
            drop(permit);
            return parse();
        };
        let span = Span::current();
        let (result, _permits) =
            tokio::task::spawn_blocking(move || (span.in_scope(parse), (permit, memory)))
                .await
                .expect("The task executor is broken, did some other task panic?");
        result
    }

    /// Fetch the [`SimpleDetailMetadata`] from a local file, using a PEP 503-compatible directory
    /// structure.
    async fn fetch_local_simple_detail(
        &self,
        package_name: &PackageName,
        url: &SafeUrl,
    ) -> Result<OwnedArchive<SimpleDetailMetadata>, Error> {
        let path = url
            .to_file_path()
            .map_err(|()| ErrorKind::NonFileUrl(url.clone()))?
            .join("index.html");
        let text = match fs_err::tokio::read_to_string(&path).await {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::from(ErrorKind::LocalPackageNotFound(
                    package_name.clone(),
                )));
            }
            Err(err) => {
                return Err(Error::from(ErrorKind::Io(err)));
            }
        };
        let metadata = SimpleDetailMetadata::from_html(&text, package_name, url)?;
        OwnedArchive::from_unarchived(&metadata)
    }

    /// Fetch the list of projects from a Simple API index at a remote URL.
    ///
    /// This fetches the root of a Simple API index (e.g., `https://pypi.org/simple/`)
    /// which returns a list of all available projects.
    pub async fn fetch_simple_index(
        &self,
        index_url: &IndexUrl,
    ) -> Result<SimpleIndexMetadata, Error> {
        // Format the URL for PyPI.
        let mut url = index_url.url().clone();
        url.path_segments_mut()
            .map_err(|()| ErrorKind::CannotBeABase(index_url.url().clone()))?
            .pop_if_empty()
            // The URL *must* end in a trailing slash for proper relative path behavior
            // ref https://github.com/servo/rust-url/issues/333
            .push("");

        if url.scheme() == "file" {
            let archived = self.fetch_local_simple_index(&url).await?;
            Ok(OwnedArchive::deserialize(&archived))
        } else {
            let archived = self.fetch_remote_simple_index(&url, index_url).await?;
            Ok(OwnedArchive::deserialize(&archived))
        }
    }

    /// Fetch the list of projects from a remote Simple API index.
    async fn fetch_remote_simple_index(
        &self,
        url: &SafeUrl,
        index: &IndexUrl,
    ) -> Result<OwnedArchive<SimpleIndexMetadata>, Error> {
        let cache_entry = self.cache.entry(
            CacheBucket::Simple,
            WheelCache::Index(index).root(),
            "index.html.rkyv",
        );
        let cache_control = match self.connectivity {
            Connectivity::Online
                if let Some(header) = self
                    .indexes
                    .request_policy(index)
                    .simple_api_cache_control() =>
            {
                CacheControl::Override(header)
            }
            Connectivity::Online => CacheControl::from(
                self.cache
                    .freshness(&cache_entry, None, None)
                    .map_err(ErrorKind::Io)?,
            ),
            Connectivity::Offline => CacheControl::AllowStale,
        };

        let parse_simple_response = |response: Response, _: &mut RetryState| {
            async {
                // Use the response URL, rather than the request URL, as the base for relative URLs.
                // This ensures that we handle redirects and other URL transformations correctly.
                let url = SafeUrl::from_url(response.url().clone());

                let content_type = response
                    .headers()
                    .get("content-type")
                    .ok_or_else(|| Error::from(ErrorKind::MissingContentType(url.clone())))?;
                let content_type = content_type.to_str().map_err(|err| {
                    Error::from(ErrorKind::InvalidContentTypeHeader(url.clone(), err))
                })?;
                let media_type = content_type.split(';').next().unwrap_or(content_type);
                let media_type = MediaType::from_str(media_type).ok_or_else(|| {
                    Error::from(ErrorKind::UnsupportedMediaType(
                        url.clone(),
                        media_type.to_string(),
                    ))
                })?;

                let metadata = match media_type {
                    MediaType::PypiV1Json => {
                        let bytes = response.bytes().await.map_err(|err| {
                            ErrorKind::from_reqwest(
                                url.clone(),
                                err,
                                self.client.certificate_source(),
                            )
                        })?;
                        let data: PypiSimpleIndex = serde_json::from_slice(bytes.as_ref())
                            .map_err(|err| Error::from_json_err(err, url.clone()))?;
                        SimpleIndexMetadata::from_pypi_index(data)
                    }
                    MediaType::PypiV1Html | MediaType::TextHtml => {
                        let text = response.text().await.map_err(|err| {
                            ErrorKind::from_reqwest(
                                url.clone(),
                                err,
                                self.client.certificate_source(),
                            )
                        })?;
                        SimpleIndexMetadata::from_html(&text, &url)?
                    }
                };

                OwnedArchive::from_unarchived(&metadata)
            }
        };

        let simple_request = self
            .uncached_client(url)
            .get(url.clone())
            .header("Accept-Encoding", "gzip, deflate, zstd")
            .header("Accept", MediaType::pypi())
            .build()
            .map_err(|err| {
                ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
            })?;

        let index = self
            .cached_client()
            .get_cacheable_with_retry(
                simple_request,
                &cache_entry,
                cache_control,
                parse_simple_response,
            )
            .await?;

        Ok(index)
    }

    /// Fetch the list of projects from a local Simple API index.
    async fn fetch_local_simple_index(
        &self,
        url: &SafeUrl,
    ) -> Result<OwnedArchive<SimpleIndexMetadata>, Error> {
        let path = url
            .to_file_path()
            .map_err(|()| ErrorKind::NonFileUrl(url.clone()))?
            .join("index.html");
        let text = match fs_err::tokio::read_to_string(&path).await {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::from(ErrorKind::LocalIndexNotFound(path)));
            }
            Err(err) => {
                return Err(Error::from(ErrorKind::Io(err)));
            }
        };
        let metadata = SimpleIndexMetadata::from_html(&text, url)?;
        OwnedArchive::from_unarchived(&metadata)
    }

    /// Fetch an index-level variant metadata file from the cache, a URL, or a local path.
    pub async fn fetch_variants_json(
        &self,
        package_name: &PackageName,
        file: &VerbatimFile,
        index: &IndexUrl,
    ) -> Result<Vec<u8>, Error> {
        let url = file.location.to_url().map_err(ErrorKind::InvalidUrl)?;

        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| ErrorKind::NonFileUrl(url.clone()))?;
            let bytes = fs_err::tokio::read(path).await.map_err(ErrorKind::Io)?;
            verify_metadata_hashes(&url, &bytes, &file.hashes)?;
            return Ok(bytes);
        }

        let cache_key = format!(
            "variants-json-{}",
            cache_digest(&(
                url.as_str(),
                file.hashes
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ))
        );
        let cache_entry = self.cache.entry(
            CacheBucket::Wheels,
            WheelCache::Index(self.indexes.effective_url(index)).wheel_dir(package_name.as_ref()),
            format!("{cache_key}.msgpack"),
        );
        // TODO(konsti): Revisit cache freshness once variant metadata mutability is specified.
        let cache_control = match self.connectivity {
            Connectivity::Online
                if let Some(header) = self
                    .indexes
                    .request_policy(index)
                    .configured_files_cache_control() =>
            {
                CacheControl::Override(header)
            }
            Connectivity::Online => CacheControl::from(
                self.cache
                    .freshness(&cache_entry, Some(package_name), None)
                    .map_err(ErrorKind::Io)?,
            ),
            Connectivity::Offline => CacheControl::AllowStale,
        };

        // Acquire an advisory lock, to guard against concurrent writes.
        #[cfg(windows)]
        let _lock = {
            let lock_entry = cache_entry.with_file(format!("{cache_key}.lock"));
            lock_entry.lock().await.map_err(ErrorKind::CacheLock)?
        };

        let response_callback = async |response: Response, _: &mut RetryState| {
            let bytes = response.bytes().await.map_err(|err| {
                ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
            })?;
            verify_metadata_hashes(&url, &bytes, &file.hashes)?;
            Ok::<Vec<u8>, Error>(bytes.to_vec())
        };
        let request = self
            .uncached_client(&url)
            .get(url.clone())
            .build()
            .map_err(|err| {
                ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
            })?;
        Ok(self
            .cached_client()
            .get_serde_with_retry(request, &cache_entry, cache_control, response_callback)
            .await?)
    }

    /// Return the shared entry for an exact wheel within this client's index and proxy routes.
    ///
    /// The key includes the index, location, filename, declared size and hashes of both
    /// the wheel and its metadata. It excludes the other candidates in the resolution.
    pub async fn registry_wheel(&self, wheel: &RegistryBuiltWheel) -> Arc<RegistryWheelEntry> {
        self.registry_wheels
            .lock()
            .await
            .entry_ref(wheel)
            .or_default()
            .clone()
    }

    /// Fetch the metadata for a remote wheel file.
    ///
    /// For a remote wheel, we try the following ways to fetch the metadata:
    /// 1. From a [PEP 658](https://peps.python.org/pep-0658/) data-dist-info-metadata url
    /// 2. From a remote wheel by partial zip reading
    /// 3. From a (temp) download of a remote wheel (this is a fallback, the webserver should support range requests)
    #[instrument(skip_all, fields(% built_dist))]
    pub async fn wheel_metadata(
        &self,
        built_dist: &BuiltDist,
        git: &GitResolver,
        capabilities: &IndexCapabilities,
        reporter: Option<Arc<dyn Reporter>>,
    ) -> Result<ResolutionMetadata, Error> {
        let metadata = match &built_dist {
            BuiltDist::Registry(wheels) => {
                let wheel = wheels.best_wheel();

                let request = RegistryWheelRequest::for_wheel(wheel, &self.indexes)?;
                if request.as_url().scheme() == "file" {
                    let path = request
                        .as_url()
                        .to_file_path()
                        .map_err(|()| ErrorKind::NonFileUrl(request.into_url()))?;
                    Self::wheel_metadata_local(&path, &path, &wheel.filename, built_dist).await?
                } else {
                    self.registry_wheel(wheel)
                        .await
                        .metadata
                        .get_or_try_init(|| {
                            self.wheel_metadata_registry(wheel, request, capabilities)
                        })
                        .await?
                        .clone()
                }
            }
            BuiltDist::DirectUrl(wheel) => {
                if wheel.filename.variant().is_some() {
                    self.direct_url_variant_wheel_metadata(wheel, capabilities)
                        .await?
                        .core
                } else {
                    self.wheel_metadata_no_pep658(&wheel.filename, &wheel.url, None, capabilities)
                        .await?
                }
            }
            BuiltDist::Path(wheel) => {
                Self::wheel_metadata_local(
                    &wheel.install_path,
                    &wheel.install_path,
                    &wheel.filename,
                    built_dist,
                )
                .await?
            }
            BuiltDist::GitPath(wheel) => {
                // Fetch the Git repository.
                let fetch = git
                    .fetch(
                        &wheel.git,
                        self.git_http_settings(wheel.git.url()),
                        self.cache.bucket(CacheBucket::Git),
                        reporter,
                    )
                    .await
                    .map_err(ErrorKind::Git)?;

                fetch.check_lfs().map_err(|error| {
                    ErrorKind::MissingWheelGitLfsArtifacts(wheel.url.to_url(), error)
                })?;

                // Read the metadata.
                Self::wheel_metadata_local(
                    &fetch.path().join(&wheel.install_path),
                    &wheel.install_path,
                    &wheel.filename,
                    built_dist,
                )
                .await?
            }
        };

        if metadata.name != *built_dist.name() {
            return Err(Error::from(ErrorKind::NameMismatch {
                metadata: metadata.name,
                given: built_dist.name().clone(),
            }));
        }

        Ok(metadata)
    }

    /// Read and parse local wheel metadata in one blocking task.
    ///
    /// `metadata_path` identifies the wheel in diagnostics and may be relative to a Git checkout.
    async fn wheel_metadata_local(
        path: &Path,
        metadata_path: &Path,
        filename: &WheelFilename,
        built_dist: &BuiltDist,
    ) -> Result<ResolutionMetadata, Error> {
        let path = path.to_path_buf();
        let metadata_path = metadata_path.to_string_lossy().into_owned();
        let filename = filename.clone();
        let built_dist = built_dist.to_string();
        tokio::task::spawn_blocking(move || {
            let file = fs_err::File::open(path).map_err(ErrorKind::Io)?;
            let contents = read_archive_metadata(&filename, BufReader::new(file))
                .map_err(|err| ErrorKind::Metadata(metadata_path, err))?;
            ResolutionMetadata::parse_metadata(&contents).map_err(|err| {
                ErrorKind::MetadataParseError(filename, built_dist, Box::new(err)).into()
            })
        })
        .await
        .map_err(|err| ErrorKind::Io(err.into()))?
    }

    /// Fetch registry wheel metadata using its prepared URL and effective index.
    async fn wheel_metadata_registry(
        &self,
        wheel: &RegistryBuiltWheel,
        request: RegistryWheelRequest<'_>,
        capabilities: &IndexCapabilities,
    ) -> Result<ResolutionMetadata, Error> {
        let RegistryBuiltWheel { filename, file, .. } = wheel;
        let (url, effective_index) = request.into_parts();

        // If the metadata file is available at its own url (PEP 658), download it from there.
        if let Some(hashes) = &file.dist_info_metadata {
            let mut url = url;
            let path = format!("{}.metadata", url.path());
            url.set_path(&path);

            let cache_entry = self.cache.entry(
                CacheBucket::Wheels,
                WheelCache::Index(effective_index).wheel_dir(filename.name.as_ref()),
                format!("{}.msgpack", filename.cache_key()),
            );
            // Select the sidecar policy through the original index, even if another index shares
            // the proxy's URL. The cache entry itself belongs to the effective endpoint.
            let cache_control = self.wheel_metadata_cache_control(
                &cache_entry,
                &filename.name,
                Some(&wheel.index),
            )?;

            // Acquire an advisory lock, to guard against concurrent writes.
            #[cfg(windows)]
            let _lock = {
                let lock_entry = cache_entry.with_file(format!("{}.lock", filename.cache_key()));
                lock_entry.lock().await.map_err(ErrorKind::CacheLock)?
            };

            let response_callback = async |response: Response, _: &mut RetryState| {
                let bytes = response.bytes().await.map_err(|err| {
                    ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
                })?;

                // Verify the downloaded bytes before parsing or caching the metadata.
                verify_metadata_hashes(&url, &bytes, hashes)?;

                info_span!("parse_metadata21")
                    .in_scope(|| ResolutionMetadata::parse_metadata(bytes.as_ref()))
                    .map_err(|err| {
                        Error::from(ErrorKind::MetadataParseError(
                            filename.clone(),
                            url.to_string(),
                            Box::new(err),
                        ))
                    })
            };
            let req = self
                .uncached_client(&url)
                .get(url.clone())
                .build()
                .map_err(|err| {
                    ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
                })?;
            Ok(self
                .cached_client()
                .get_serde_with_retry(req, &cache_entry, cache_control, response_callback)
                .await?)
        } else {
            // Without PEP 658, read the metadata from the wheel using HTTP range requests.
            // If the server doesn't support range requests, fall back to streaming the wheel.
            self.wheel_metadata_no_pep658(filename, &url, Some(effective_index), capabilities)
                .await
        }
    }

    /// Read the wheel's embedded variant requirements.
    ///
    /// Even with a `dependency-metadata` override, the wheel's `METADATA` must be parseable
    /// because the cache stores the parsed core metadata and `variant.json` together.
    pub async fn direct_url_wheel_variant(
        &self,
        wheel: &DirectUrlBuiltDist,
        capabilities: &IndexCapabilities,
    ) -> Result<VariantsJsonContent, Error> {
        let metadata = self
            .direct_url_variant_wheel_metadata(wheel, capabilities)
            .await?;
        Ok(*metadata.variant)
    }

    /// Read core metadata and variant requirements together from the same direct URL wheel.
    async fn direct_url_variant_wheel_metadata(
        &self,
        wheel: &DirectUrlBuiltDist,
        capabilities: &IndexCapabilities,
    ) -> Result<CachedVariantWheelMetadata, Error> {
        // The caching situation between non-variant and variant wheels is a bit messy. For
        // non-variant wheels, we only need the core metadata, which we store in `<wheel>.msgpack`.
        // Direct URL variant wheels use one `<wheel>.variant.msgpack` entry for both `METADATA`
        // and `variant.json`, cause we're getting them in the same (range) read and need to
        // invalidate them at the same time.
        // Index variants wheels get variant requirements from a separate index file, which has its
        // separate cache entry. Except when the file is missing, in that case (TODO(konsti):
        // implement) the index wheel will use that same case.
        let entry = self.cache.entry(
            CacheBucket::Wheels,
            WheelCache::Url(&wheel.url).wheel_dir(wheel.filename.name.as_ref()),
            format!("{}.variant.msgpack", wheel.filename.cache_key()),
        );
        self.fetch_wheel_metadata(
            &wheel.filename,
            &wheel.url,
            None,
            entry,
            capabilities,
            CachedVariantWheelMetadata::new,
        )
        .await
    }

    /// Read wheel metadata using range requests or by streaming the wheel.
    async fn wheel_metadata_no_pep658(
        &self,
        filename: &WheelFilename,
        url: &SafeUrl,
        effective_index: Option<&IndexUrl>,
        capabilities: &IndexCapabilities,
    ) -> Result<ResolutionMetadata, Error> {
        let cache_shard = effective_index.map_or(WheelCache::Url(url), WheelCache::Index);
        let cache_entry = self.cache.entry(
            CacheBucket::Wheels,
            cache_shard.wheel_dir(filename.name.as_ref()),
            format!("{}.msgpack", filename.cache_key()),
        );
        self.fetch_wheel_metadata(
            filename,
            url,
            effective_index,
            cache_entry,
            capabilities,
            |core, _| Ok(core),
        )
        .await
    }

    async fn fetch_wheel_metadata<T: Serialize + DeserializeOwned + Send + 'static>(
        &self,
        filename: &WheelFilename,
        url: &SafeUrl,
        effective_index: Option<&IndexUrl>,
        cache_entry: CacheEntry,
        capabilities: &IndexCapabilities,
        cache_metadata: impl Fn(
            ResolutionMetadata,
            Option<Box<VariantsJsonContent>>,
        ) -> Result<T, uv_metadata::Error>,
    ) -> Result<T, Error> {
        let prepare_metadata = |metadata: WheelMetadata| {
            let core = ResolutionMetadata::parse_metadata(&metadata.core).map_err(|err| {
                ErrorKind::MetadataParseError(filename.clone(), url.to_string(), Box::new(err))
            })?;
            cache_metadata(core, metadata.variant)
                .map_err(|err| Error::from(ErrorKind::Metadata(url.to_string(), err)))
        };

        let cache_control =
            self.wheel_metadata_cache_control(&cache_entry, &filename.name, effective_index)?;

        // Acquire an advisory lock, to guard against concurrent writes.
        #[cfg(windows)]
        let _lock = {
            let lock_entry = cache_entry.with_file(format!("{}.lock", filename.cache_key()));
            lock_entry.lock().await.map_err(ErrorKind::CacheLock)?
        };

        // Attempt to fetch via a range request.
        if effective_index.is_none_or(|index| capabilities.supports_range_requests(index)) {
            let req = self
                .uncached_client(url)
                .head(url.clone())
                .header(
                    "accept-encoding",
                    http::HeaderValue::from_static("identity"),
                )
                .build()
                .map_err(|err| {
                    ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
                })?;

            // Copy authorization headers from the HEAD request to subsequent requests
            let mut headers = HeaderMap::default();
            if let Some(authorization) = req.headers().get("authorization") {
                headers.append("authorization", authorization.clone());
            }
            // These range requests need the bytes from the wheel archive itself.
            // After `reqwest` moved decompression to tower-http[1], this path could receive
            // transparently decompressed responses. That breaks the byte offsets used by
            // `AsyncHttpRangeReader` and results in us incorrectly trying to double-decompress gzip streams[2].
            // We request with `Accept: identity` so that the range reader always sees the compressed wheel bytes.
            //
            // [1]: https://github.com/seanmonstar/reqwest/pull/2840
            // [2]: https://github.com/astral-sh/async_http_range_reader/pull/3#discussion_r2700194798
            headers.insert(
                reqwest::header::ACCEPT_ENCODING,
                reqwest::header::HeaderValue::from_static("identity"),
            );
            // This response callback is special, we actually make a number of subsequent requests to
            // fetch the file from the remote zip.
            let read_metadata_range_request = |response: Response, _: &mut RetryState| {
                async {
                    let mut reader = AsyncHttpRangeReader::from_head_response(
                        self.uncached_client(url).clone(),
                        response,
                        url.clone().into_unsafe_url(),
                        headers.clone(),
                    )
                    .await
                    .map_err(|err| ErrorKind::AsyncHttpRangeReader(url.clone(), err))?;
                    trace!("Getting metadata for `{filename}` by range request");
                    let metadata =
                        wheel_metadata_from_remote_zip(filename, url, &mut reader).await?;
                    prepare_metadata(metadata)
                }
                .boxed_local()
                .instrument(info_span!("read_metadata_range_request", wheel = %filename))
            };

            let result = self
                .cached_client()
                .get_serde_with_retry(
                    req,
                    &cache_entry,
                    cache_control.clone(),
                    read_metadata_range_request,
                )
                .await
                .map_err(crate::Error::from);

            match result {
                Ok(metadata) => return Ok(metadata),
                Err(err) => {
                    if err.is_http_range_requests_unsupported(url, effective_index) {
                        if self.metadata_range_request == MetadataRangeRequest::Require {
                            return Err(ErrorKind::MetadataRangeRequestsRequired(
                                url.clone(),
                                Box::new(err),
                            )
                            .into());
                        }

                        // The range request version failed. Fall back to streaming the file to search
                        // for the METADATA file.
                        warn!("Range requests not supported for `{filename}`; streaming wheel");

                        // Mark the index as not supporting range requests.
                        if let Some(index) = effective_index {
                            capabilities.set_no_range_requests(index.clone());
                        }
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        // Create a request to stream the file.
        let req = self
            .uncached_client(url)
            .get(url.clone())
            .header(
                // `reqwest` defaults to accepting compressed responses.
                // Specify identity encoding to get consistent .whl downloading
                // behavior from servers. ref: https://github.com/pypa/pip/pull/1688
                "accept-encoding",
                reqwest::header::HeaderValue::from_static("identity"),
            )
            .build()
            .map_err(|err| {
                ErrorKind::from_reqwest(url.clone(), err, self.client.certificate_source())
            })?;

        // Stream the file, searching for the METADATA.
        let read_metadata_stream = |response: Response, _: &mut RetryState| {
            async {
                let reader = response
                    .bytes_stream()
                    .map_err(|err| self.handle_response_errors(err))
                    .into_async_read();

                let metadata = read_metadata_async_stream(filename, reader)
                    .await
                    .map_err(|err| ErrorKind::Metadata(url.to_string(), err))?;
                prepare_metadata(metadata)
            }
            .instrument(info_span!("read_metadata_stream", wheel = %filename))
        };

        self.cached_client()
            .get_serde_with_retry(req, &cache_entry, cache_control, read_metadata_stream)
            .await
            .map_err(crate::Error::from)
    }

    /// Choose the cache policy for a wheel metadata HTTP request.
    fn wheel_metadata_cache_control(
        &self,
        cache_entry: &CacheEntry,
        package_name: &PackageName,
        policy_index: Option<&IndexUrl>,
    ) -> Result<CacheControl, Error> {
        Ok(match self.connectivity {
            Connectivity::Online
                if let Some(index) = policy_index
                    && let Some(header) =
                        self.indexes.request_policy(index).artifact_cache_control() =>
            {
                CacheControl::Override(header)
            }
            Connectivity::Online => CacheControl::from(
                self.cache
                    .freshness(cache_entry, Some(package_name), None)
                    .map_err(ErrorKind::Io)?,
            ),
            Connectivity::Offline => CacheControl::AllowStale,
        })
    }

    /// Handle a specific `reqwest` error, and convert it to [`io::Error`].
    fn handle_response_errors(&self, err: reqwest::Error) -> std::io::Error {
        if err.is_timeout() {
            // Assumption: The connect timeout with the 10s default is not the culprit.
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "Failed to download distribution due to network timeout. Try increasing UV_HTTP_TIMEOUT (current value: {}s).",
                    self.read_timeout().as_secs()
                ),
            )
        } else {
            std::io::Error::other(err)
        }
    }
}

type RegistryWheelCache =
    hashbrown::HashMap<RegistryBuiltWheel, Arc<RegistryWheelEntry>, FxBuildHasher>;

/// Raw metadata and the downloaded archive of a remote registry wheel.
#[derive(Debug, Default)]
pub struct RegistryWheelEntry {
    metadata: OnceCell<ResolutionMetadata>,
    /// Callers must check the archive against their own hash policy before reuse.
    pub archive: Mutex<Option<Archive>>,
}

type SimpleListing = OnceCell<Arc<OwnedArchive<SimpleDetailMetadata>>>;

#[derive(Debug)]
struct SimpleMetadataCache {
    /// Key by the effective index URL to keep requests through different proxies distinct.
    listings: Mutex<FxHashMap<(IndexUrl, PackageName), Arc<SimpleListing>>>,
    /// Leading HTTP 404s from a successful search in this client's fixed implicit index order.
    fallbacks: Option<Mutex<FxHashMap<PackageName, Arc<Mutex<usize>>>>>,
}

impl SimpleMetadataCache {
    fn new(indexes: &IndexLocations, strategy: IndexStrategy) -> Self {
        let multiple_indexes =
            strategy == IndexStrategy::FirstIndex && indexes.fetch_indexes().nth(1).is_some();
        Self {
            listings: Mutex::default(),
            fallbacks: multiple_indexes.then(Mutex::default),
        }
    }
}

#[derive(Debug)]
enum SimpleMetadataSearchOutcome {
    /// Simple metadata was found
    Found(Arc<OwnedArchive<SimpleDetailMetadata>>),
    /// The remote index returned an HTTP 404.
    NotFound,
    /// The search can continue, but this index may succeed on a retry.
    Unavailable,
    /// A status code failure was encountered when searching for
    /// simple metadata and our strategy did not ignore it
    StatusCodeFailure(StatusCode),
}

/// A map from [`IndexUrl`] to [`FlatIndexEntry`] entries found at the given URL, indexed by
/// [`PackageName`].
#[derive(Default, Debug)]
struct FlatIndexCache(FxHashMap<IndexUrl, FlatIndexSlot>);

impl FlatIndexCache {
    /// Return the per-index slot for this flat index, creating it on first access.
    fn get_or_insert(&mut self, index: IndexUrl) -> FlatIndexSlot {
        self.0
            .entry(index)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }
}

/// Verify all hashes advertised for a metadata file.
fn verify_metadata_hashes(url: &SafeUrl, bytes: &[u8], hashes: &HashDigests) -> Result<(), Error> {
    for expected in hashes.iter() {
        let mut hasher = Hasher::from(expected.algorithm());
        hasher.update(bytes);
        let actual = HashDigest::from(hasher);
        if &actual != expected {
            return Err(Error::from(ErrorKind::MetadataHashMismatch {
                url: url.clone(),
                expected: expected.clone(),
                actual,
            }));
        }
    }
    Ok(())
}

type FlatIndexEntriesByPackage = FxHashMap<PackageName, Arc<FlatIndexPackage>>;
type FlatIndexSlot = Arc<Mutex<Option<FlatIndexEntriesByPackage>>>;

#[derive(Default, Debug, rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
#[rkyv(derive(Debug))]
pub struct VersionFiles {
    pub wheels: Vec<CachedFile>,
    pub source_dists: Vec<CachedFile>,
    pub variant_jsons: Vec<CachedFile>,
}

impl VersionFiles {
    fn push(&mut self, filename: &IndexEntryFilename, file: VerbatimFile) {
        let file = CachedFile::from(file);
        match filename {
            IndexEntryFilename::DistFilename(DistFilename::WheelFilename(_)) => {
                self.wheels.push(file);
            }
            IndexEntryFilename::DistFilename(DistFilename::SourceDistFilename(_)) => {
                self.source_dists.push(file);
            }
            IndexEntryFilename::VariantJson(_) => self.variant_jsons.push(file),
        }
    }

    pub fn all(
        self,
        package_name: &PackageName,
    ) -> impl Iterator<Item = (DistFilename, VerbatimFile)> {
        self.source_dists
            .into_iter()
            .chain(self.wheels)
            .filter_map(|file| {
                let file = VerbatimFile::from(file);
                let filename = DistFilename::try_from_filename(&file.filename, package_name)?;
                Some((filename, file))
            })
    }

    pub fn all_entries(
        self,
        package_name: &PackageName,
    ) -> impl Iterator<Item = (IndexEntryFilename, VerbatimFile)> {
        self.source_dists
            .into_iter()
            .chain(self.wheels)
            .chain(self.variant_jsons)
            .filter_map(|file| {
                let file = VerbatimFile::from(file);
                let filename = IndexEntryFilename::try_from_filename(&file.filename, package_name)?;
                Some((filename, file))
            })
    }
}

/// A compact, cache-local representation of a registry file from the Simple API.
///
/// Filenames recoverable from the URL and false `yanked` markers are omitted, while optional
/// scalar values use presence bits. Converting back to [`VerbatimFile`] restores equivalent Simple API
/// metadata.
#[derive(Debug, rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
#[rkyv(derive(Debug))]
pub struct CachedFile {
    size: u64,
    upload_time_utc_ms: i64,
    hashes: CachedHashDigests,
    url: FileLocation,
    requires_python: Option<Arc<VersionSpecifiers>>,
    #[rkyv(with = rkyv::with::Niche)]
    filename: Option<Box<SmallString>>,
    #[rkyv(with = rkyv::with::Niche)]
    yanked: Option<Box<Yanked>>,
    #[rkyv(with = rkyv::with::Niche)]
    metadata_hashes: Option<Box<CachedHashDigests>>,
    dist_info_metadata: bool,
    has_size: bool,
    has_upload_time: bool,
}

impl ArchivedCachedFile {
    /// Returns the upload time in UTC milliseconds, if it was present in the index metadata.
    pub fn upload_time_utc_ms(&self) -> Option<i64> {
        self.has_upload_time
            .then_some(self.upload_time_utc_ms.to_native())
    }
}

impl CachedFile {
    /// Returns the stored filename or reconstructs it from the file URL.
    pub fn filename(&self) -> &str {
        self.filename
            .as_deref()
            .map_or_else(|| self.url.raw_filename(), SmallString::as_ref)
    }

    /// Reconstructs the file's hash digests from their compact cache representation.
    pub fn hashes(&self) -> HashDigests {
        HashDigests::from(&self.hashes)
    }
}

impl From<VerbatimFile> for CachedFile {
    fn from(file: VerbatimFile) -> Self {
        let filename = (file.location.raw_filename() != file.filename.as_ref())
            .then(|| Box::new(file.filename));
        let has_size = file.size.is_some();
        let has_upload_time = file.upload_time_utc_ms.is_some();
        let dist_info_metadata = file.dist_info_metadata.is_some();
        let metadata_hashes = file
            .dist_info_metadata
            .filter(|hashes| !hashes.is_empty())
            .map(CachedHashDigests::from)
            .map(Box::new);
        Self {
            dist_info_metadata,
            metadata_hashes,
            filename,
            hashes: CachedHashDigests::from(file.hashes),
            requires_python: file.requires_python,
            size: file.size.unwrap_or_default(),
            upload_time_utc_ms: file.upload_time_utc_ms.unwrap_or_default(),
            has_size,
            has_upload_time,
            url: file.location,
            yanked: file.yanked.filter(|yanked| yanked.is_yanked()),
        }
    }
}

impl From<CachedFile> for VerbatimFile {
    fn from(file: CachedFile) -> Self {
        let filename = SmallString::from(file.filename());
        let dist_info_metadata = file.dist_info_metadata.then(|| {
            file.metadata_hashes
                .map_or_else(HashDigests::empty, |hashes| HashDigests::from(*hashes))
        });
        Self {
            dist_info_metadata,
            filename,
            hashes: HashDigests::from(file.hashes),
            requires_python: file.requires_python,
            size: file.has_size.then_some(file.size),
            upload_time_utc_ms: file.has_upload_time.then_some(file.upload_time_utc_ms),
            location: file.url,
            yanked: file.yanked,
        }
    }
}

/// A compact representation of a single, canonical hash digest.
///
/// Single validated digests use the packed variants; empty and multiple-hash collections remain
/// in [`Self::Other`]. The larger digests are boxed to keep the common archived layout small.
#[derive(rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
#[rkyv(derive(Debug))]
enum CachedHashDigests {
    Sha256([u8; 32]),
    Md5([u8; 16]),
    Blake2b([u8; 32]),
    Sha384(Box<[u8; 48]>),
    Sha512(Box<[u8; 64]>),
    Other(HashDigests),
}

impl Debug for CachedHashDigests {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let (name, digest) = match self {
            Self::Md5(digest) => ("Md5", digest.as_slice()),
            Self::Sha256(digest) => ("Sha256", digest.as_slice()),
            Self::Blake2b(digest) => ("Blake2b", digest.as_slice()),
            Self::Sha384(digest) => ("Sha384", digest.as_slice()),
            Self::Sha512(digest) => ("Sha512", digest.as_slice()),
            Self::Other(hashes) => return f.debug_tuple("Other").field(hashes).finish(),
        };
        f.debug_tuple(name).field(&hex::encode(digest)).finish()
    }
}

impl From<HashDigests> for CachedHashDigests {
    fn from(hashes: HashDigests) -> Self {
        let [hash] = hashes.as_slice() else {
            return Self::Other(hashes);
        };
        match hash {
            HashDigest::Md5(digest) => Self::Md5(digest.decode()),
            HashDigest::Sha256(digest) => Self::Sha256(digest.decode()),
            HashDigest::Blake2b256(digest) => Self::Blake2b(digest.decode()),
            HashDigest::Sha384(digest) => Self::Sha384(Box::new(digest.decode())),
            HashDigest::Sha512(digest) => Self::Sha512(Box::new(digest.decode())),
        }
    }
}

impl From<CachedHashDigests> for HashDigests {
    fn from(hashes: CachedHashDigests) -> Self {
        match hashes {
            CachedHashDigests::Other(hashes) => hashes,
            hashes => Self::from(&hashes),
        }
    }
}

impl From<&CachedHashDigests> for HashDigests {
    fn from(hashes: &CachedHashDigests) -> Self {
        match hashes {
            CachedHashDigests::Md5(digest) => {
                Self::from(HashDigest::Md5(Digest::from_bytes(*digest)))
            }
            CachedHashDigests::Sha256(digest) => {
                Self::from(HashDigest::Sha256(Digest::from_bytes(*digest)))
            }
            CachedHashDigests::Blake2b(digest) => {
                Self::from(HashDigest::Blake2b256(Digest::from_bytes(*digest)))
            }
            CachedHashDigests::Sha384(digest) => {
                Self::from(HashDigest::Sha384(Digest::from_bytes(**digest)))
            }
            CachedHashDigests::Sha512(digest) => {
                Self::from(HashDigest::Sha512(Digest::from_bytes(**digest)))
            }
            CachedHashDigests::Other(hashes) => hashes.clone(),
        }
    }
}

/// The list of projects available in a Simple API index.
#[derive(Default, Debug, rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
#[rkyv(derive(Debug))]
pub struct SimpleIndexMetadata {
    /// The list of project names available in the index.
    projects: Vec<PackageName>,
}

impl SimpleIndexMetadata {
    /// Iterate over the projects in the index.
    pub fn iter(&self) -> impl Iterator<Item = &PackageName> {
        self.projects.iter()
    }

    /// Create a [`SimpleIndexMetadata`] from a [`PypiSimpleIndex`].
    fn from_pypi_index(index: PypiSimpleIndex) -> Self {
        Self {
            projects: index.into_project_names(),
        }
    }

    /// Create a [`SimpleIndexMetadata`] from HTML content.
    fn from_html(text: &str, url: &SafeUrl) -> Result<Self, Error> {
        let html = crate::html::SimpleIndexHtml::parse(text).map_err(|err| {
            Error::from(ErrorKind::BadHtml {
                source: err,
                url: url.clone(),
            })
        })?;
        Ok(Self {
            projects: html.projects,
        })
    }
}

/// Detail response for a Python package from a Simple API index.
///
/// Abstracts over both HTML and JSON index formats.
#[derive(Default, Debug, rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
#[rkyv(derive(Debug))]
pub struct SimpleDetailMetadata {
    project_status: ProjectStatus,
    versions: Vec<SimpleDetailMetadatum>,
    /// One rejected wheel name, for diagnostics if resolution fails.
    #[rkyv(with = rkyv::with::Niche)]
    mismatched_wheel_name: Option<Box<PackageName>>,
}

#[derive(Debug, rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
#[rkyv(derive(Debug))]
pub struct SimpleDetailMetadatum {
    pub version: Version,
    pub files: VersionFiles,
    #[rkyv(with = rkyv::with::Niche)]
    pub metadata: Option<Box<ResolutionMetadata>>,
}

impl SimpleDetailMetadata {
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &SimpleDetailMetadatum> {
        self.versions.iter()
    }

    fn from_pypi_files(
        files: Vec<uv_pypi_types::PypiFile>,
        package_name: &PackageName,
        project_status: ProjectStatus,
        base: &SafeUrl,
    ) -> Self {
        let mut version_map: BTreeMap<Version, VersionFiles> = BTreeMap::default();
        let mut mismatched_wheel_name: Option<Box<PackageName>> = None;

        // Convert to a reference-counted string.
        let base = SmallString::from(base.as_str());

        // Group the distributions by version and kind
        for file in files {
            let filename = match IndexEntryFilename::try_from_filename_with_reason(
                &file.filename,
                package_name,
            ) {
                Ok(filename) => filename,
                Err(err) => {
                    if let DistFilenameError::WheelNameMismatch { actual, .. } = &err
                        && mismatched_wheel_name
                            .as_deref()
                            .is_none_or(|name| actual < name)
                    {
                        mismatched_wheel_name = Some(Box::new(actual.clone()));
                    }
                    debug!(
                        "Skipping file for {package_name}: {:?} ({err})",
                        file.filename
                    );
                    continue;
                }
            };
            let file = match VerbatimFile::try_from_pypi(file, &base) {
                Ok(file) => file,
                Err(err) => {
                    // Ignore files with unparsable version specifiers.
                    debug!("Skipping file for {package_name}: {err}");
                    continue;
                }
            };
            match version_map.entry(filename.version().clone()) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().push(&filename, file);
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let mut files = VersionFiles::default();
                    files.push(&filename, file);
                    entry.insert(files);
                }
            }
        }

        // Keep file ordering deterministic without sorting the complete Simple API response.
        for files in version_map.values_mut() {
            files
                .wheels
                .sort_unstable_by(|left, right| left.filename().cmp(right.filename()));
            files
                .source_dists
                .sort_unstable_by(|left, right| left.filename().cmp(right.filename()));
            files
                .variant_jsons
                .sort_unstable_by(|left, right| left.filename().cmp(right.filename()));
        }

        Self {
            versions: version_map
                .into_iter()
                .map(|(version, files)| SimpleDetailMetadatum {
                    version,
                    files,
                    metadata: None,
                })
                .collect(),
            project_status,
            mismatched_wheel_name,
        }
    }

    /// Read the [`SimpleDetailMetadata`] from an HTML index.
    fn from_html(text: &str, package_name: &PackageName, url: &SafeUrl) -> Result<Self, Error> {
        let SimpleDetailHTML {
            project_status,
            base,
            files,
        } = SimpleDetailHTML::parse(text, url)
            .map_err(|err| Error::from_html_err(err, url.clone()))?;

        Ok(Self::from_pypi_files(
            files,
            package_name,
            project_status,
            base.as_url(),
        ))
    }
}

impl IntoIterator for SimpleDetailMetadata {
    type Item = SimpleDetailMetadatum;
    type IntoIter = std::vec::IntoIter<SimpleDetailMetadatum>;

    fn into_iter(self) -> Self::IntoIter {
        self.versions.into_iter()
    }
}

impl ArchivedSimpleDetailMetadata {
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &rkyv::Archived<SimpleDetailMetadatum>> {
        self.versions.iter()
    }

    pub fn datum(&self, i: usize) -> Option<&rkyv::Archived<SimpleDetailMetadatum>> {
        self.versions.get(i)
    }

    /// Return an example of a wheel name that did not match the requested project.
    pub fn mismatched_wheel_name(&self) -> Option<PackageName> {
        self.mismatched_wheel_name.as_deref().map(|name| {
            rkyv::deserialize::<PackageName, rkyv::rancor::Error>(name)
                .expect("archived package name always deserializes")
        })
    }

    /// Return the project-level [PEP 792] status marker for this package.
    ///
    /// [PEP 792]: https://peps.python.org/pep-0792/
    pub fn project_status(&self) -> &rkyv::Archived<ProjectStatus> {
        &self.project_status
    }
}

#[derive(Debug)]
enum MediaType {
    PypiV1Json,
    PypiV1Html,
    TextHtml,
}

impl MediaType {
    /// Parse a media type from a string, returning `None` if the media type is not supported.
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "application/vnd.pypi.simple.v1+json" => Some(Self::PypiV1Json),
            "application/vnd.pypi.simple.v1+html" => Some(Self::PypiV1Html),
            "text/html" => Some(Self::TextHtml),
            _ => None,
        }
    }

    /// Return the `Accept` header value for all PyPI media types.
    #[inline]
    const fn pypi() -> &'static str {
        // See: https://peps.python.org/pep-0691/#version-format-selection
        "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01"
    }
}

impl std::fmt::Display for MediaType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PypiV1Json => write!(f, "application/vnd.pypi.simple.v1+json"),
            Self::PypiV1Html => write!(f, "application/vnd.pypi.simple.v1+html"),
            Self::TextHtml => write!(f, "text/html"),
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
pub enum Connectivity {
    /// Allow access to the network.
    #[default]
    Online,

    /// Do not allow access to the network.
    Offline,
}

impl Connectivity {
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Offline)
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::str::FromStr;
    use std::sync::Arc;

    use http::StatusCode;
    use http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
    use insta::{assert_debug_snapshot, assert_snapshot};
    use tokio::sync::Semaphore;
    use uv_auth::AuthPolicy;
    use uv_normalize::PackageName;
    use uv_pypi_types::{HashDigest, HashDigests, PypiSimpleDetail};
    use uv_redacted::SafeUrl;
    use uv_redacted::policy::Stripped;
    use uv_torch::{TorchBackend, TorchStrategy};

    use crate::{
        BaseClientBuilder, Connectivity, MetadataFormat, OwnedArchive, RegistryClient,
        RegistryClientBuilder, SimpleDetailMetadata, SimpleDetailMetadatum, html::SimpleDetailHTML,
    };
    use uv_cache::Cache;
    use uv_distribution_types::{
        CanonicalFileLocation, FileLocation, Index, IndexCapabilities, IndexFormat, IndexLocations,
        IndexMetadataRef, IndexName, IndexUrl, ProxyIndex, ProxyIndexUpstream, ToUrlError,
        VariantsJsonFilename,
    };
    use uv_small_str::SmallString;
    use wiremock::matchers::{basic_auth, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    type Error = Box<dyn std::error::Error>;

    async fn start_test_server(username: &'static str, password: &'static str) -> MockServer {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(basic_auth(username, password))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        server
    }

    fn no_index_client(flat_indexes: Vec<Index>) -> Result<RegistryClient, Error> {
        Ok(
            RegistryClientBuilder::new(BaseClientBuilder::default(), Cache::temp()?)
                .index_locations(IndexLocations::new(vec![], vec![], flat_indexes, true)?)
                .build()?,
        )
    }

    async fn assert_no_index(
        client: &RegistryClient,
        package: &str,
        index: Option<IndexMetadataRef<'_>>,
    ) -> Result<(), Error> {
        let error = client
            .simple_detail(
                &PackageName::from_str(package)?,
                index,
                &IndexCapabilities::default(),
                &Semaphore::new(1),
            )
            .await
            .expect_err("index lookup should be disabled");

        assert_matches!(
            error.kind(),
            crate::ErrorKind::NoIndex(error_package) if error_package == package
        );
        Ok(())
    }

    async fn assert_no_requests(server: &MockServer) {
        assert!(
            server
                .received_requests()
                .await
                .expect("request recording should be enabled")
                .is_empty()
        );
    }

    /// Create [`IndexLocations`] with a default index and a proxy hosted by `proxy_server`.
    ///
    /// The proxy serves package listings from `/simple/` and package files from `/files/`.
    fn proxy_index_locations(
        canonical: &IndexUrl,
        proxy_server: &MockServer,
    ) -> Result<IndexLocations, Error> {
        let canonical_name = IndexName::from_str("canonical")?;

        let canonical_index = Index {
            name: Some(canonical_name.clone()),
            artifact_base_url: Some(canonical.url().join("../files/")?.with_policy(Stripped)),
            ..Index::from_index_url(canonical.clone())
        };
        let proxy_index = ProxyIndex {
            name: Some(IndexName::from_str("proxy")?),
            ..ProxyIndex::new(
                IndexUrl::from_str(&format!("{}/simple/", proxy_server.uri()))?,
                ProxyIndexUpstream::Name(canonical_name),
                SafeUrl::parse(&format!("{}/files/", proxy_server.uri()))?.with_policy(Stripped),
            )
        };

        Ok(IndexLocations::new(
            vec![canonical_index],
            vec![proxy_index],
            vec![],
            false,
        )?)
    }

    fn simple_response(body: impl Into<String>) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_raw(body.into(), "application/vnd.pypi.simple.v1+json")
            .insert_header("cache-control", "max-age=3600")
    }

    #[tokio::test]
    async fn no_index_disables_explicit_simple_index() -> Result<(), Error> {
        let server = MockServer::start().await;
        let explicit_index = IndexUrl::from_str(&format!("{}/simple", server.uri()))?;
        let flat_index = Index::from_find_links(IndexUrl::from_str("https://example.com/flat")?);
        let registry_client = no_index_client(vec![flat_index])?;

        assert_no_index(
            &registry_client,
            "validation",
            Some(IndexMetadataRef {
                url: &explicit_index,
                format: IndexFormat::Simple,
            }),
        )
        .await?;
        assert_no_requests(&server).await;
        Ok(())
    }

    #[tokio::test]
    async fn no_index_disables_explicit_flat_index() -> Result<(), Error> {
        let server = MockServer::start().await;
        let explicit_index = IndexUrl::from_str(&server.uri())?;
        let registry_client = no_index_client(vec![])?;

        assert_no_index(
            &registry_client,
            "validation",
            Some(IndexMetadataRef {
                url: &explicit_index,
                format: IndexFormat::Flat,
            }),
        )
        .await?;
        assert_no_requests(&server).await;
        Ok(())
    }

    #[tokio::test]
    async fn no_index_disables_torch_simple_index() -> Result<(), Error> {
        let flat_index_dir = tempfile::tempdir()?;
        let flat_index = Index::from_find_links(IndexUrl::parse(
            flat_index_dir.path().to_string_lossy().as_ref(),
            None,
        )?);
        let registry_client = RegistryClientBuilder::new(
            BaseClientBuilder::default().connectivity(Connectivity::Offline),
            Cache::temp()?,
        )
        .index_locations(IndexLocations::new(vec![], vec![], vec![flat_index], true)?)
        .torch_backend(Some(TorchStrategy::Backend {
            backend: TorchBackend::Cpu,
        }))
        .build()?;

        assert_no_index(&registry_client, "torch", None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn simple_detail_does_not_fetch_legacy_find_links() -> Result<(), Error> {
        let server = MockServer::start().await;
        let flat_index = Index::from_find_links(IndexUrl::from_str(&server.uri())?);
        let registry_client = no_index_client(vec![flat_index])?;

        assert_no_index(&registry_client, "validation", None).await?;
        assert_no_requests(&server).await;
        Ok(())
    }

    #[tokio::test]
    async fn resolution_shares_simple_metadata_only_for_the_same_index() -> Result<(), Error> {
        let server = MockServer::start().await;
        let index = IndexUrl::from_str(&format!("{}/simple/", server.uri()))?;
        let other = IndexUrl::from_str(&format!("{}/other/", server.uri()))?;
        for endpoint in ["/simple/example/", "/other/example/"] {
            Mock::given(method("GET"))
                .and(path(endpoint))
                .respond_with(simple_response(r#"{"files":[]}"#))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = RegistryClientBuilder::new(BaseClientBuilder::default(), Cache::temp()?)
            .index_locations(IndexLocations::new(
                vec![Index::from_index_url(index.clone())],
                vec![],
                vec![],
                false,
            )?)
            .build()?;
        let name = PackageName::from_str("example")?;
        let capabilities = IndexCapabilities::default();
        let downloads = Semaphore::new(2);
        let fetch =
            |index| client.simple_detail_for_resolution(&name, index, &capabilities, &downloads);

        let (implicit, explicit) = tokio::try_join!(fetch(None), fetch(Some((&index).into())))?;
        assert_matches!(
            (&implicit[0].1, &explicit[0].1),
            (MetadataFormat::Simple(a), MetadataFormat::Simple(b)) if Arc::ptr_eq(a, b)
        );
        let distinct = fetch(Some((&other).into())).await?;
        assert_matches!(
            (&implicit[0].1, &distinct[0].1),
            (MetadataFormat::Simple(a), MetadataFormat::Simple(b)) if !Arc::ptr_eq(a, b)
        );
        Ok(())
    }

    #[tokio::test]
    async fn resolution_shares_successful_first_index_fallback() -> Result<(), Error> {
        let server = MockServer::start().await;
        let private = IndexUrl::from_str(&format!("{}/private/", server.uri()))?;
        let public = IndexUrl::from_str(&format!("{}/public/", server.uri()))?;
        let missing = Mock::given(method("GET"))
            .and(path("/private/example/"))
            .respond_with(ResponseTemplate::new(404).insert_header("cache-control", "no-store"))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/public/example/"))
            .respond_with(simple_response(r#"{"files":[]}"#))
            .expect(1)
            .mount(&server)
            .await;
        let client = RegistryClientBuilder::new(BaseClientBuilder::default(), Cache::temp()?)
            .index_locations(IndexLocations::new(
                vec![
                    Index::from_extra_index_url(private.clone()),
                    Index::from_index_url(public.clone()),
                ],
                vec![],
                vec![],
                false,
            )?)
            .build()?;
        let name = PackageName::from_str("example")?;
        let capabilities = IndexCapabilities::default();
        let downloads = Semaphore::new(2);
        let fetch =
            |index| client.simple_detail_for_resolution(&name, index, &capabilities, &downloads);

        let (first, second) = tokio::try_join!(fetch(None), fetch(None))?;
        assert_eq!(first[0].0, &public);
        assert_eq!(second[0].0, &public);
        drop(missing);

        // An explicit request can discover a newly available higher-priority listing.
        Mock::given(method("GET"))
            .and(path("/private/example/"))
            .respond_with(simple_response(r#"{"files":[]}"#))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(fetch(Some((&private).into())).await?[0].0, &private);
        assert_eq!(fetch(None).await?[0].0, &private);
        Ok(())
    }

    #[tokio::test]
    async fn resolution_retries_missing_simple_metadata() -> Result<(), Error> {
        let server = MockServer::start().await;
        let private = IndexUrl::from_str(&format!("{}/private/", server.uri()))?;
        let public = IndexUrl::from_str(&format!("{}/public/", server.uri()))?;
        let client = RegistryClientBuilder::new(BaseClientBuilder::default(), Cache::temp()?)
            .index_locations(IndexLocations::new(
                vec![
                    Index::from_extra_index_url(private.clone()),
                    Index::from_index_url(public),
                ],
                vec![],
                vec![],
                false,
            )?)
            .build()?;
        let name = PackageName::from_str("example")?;
        let capabilities = IndexCapabilities::default();
        let downloads = Semaphore::new(1);
        let fetch = || client.simple_detail_for_resolution(&name, None, &capabilities, &downloads);

        let error = fetch().await.expect_err("both indexes return 404");
        assert_matches!(error.kind(), crate::ErrorKind::RemotePackageNotFound(_));
        Mock::given(method("GET"))
            .and(path("/private/example/"))
            .respond_with(simple_response(r#"{"files":[]}"#))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(fetch().await?[0].0, &private);
        Ok(())
    }

    #[tokio::test]
    async fn simple_detail_cache_is_keyed_by_proxy_url() -> Result<(), Error> {
        let canonical_server = MockServer::start().await;
        let first_proxy_server = MockServer::start().await;
        let second_proxy_server = MockServer::start().await;
        let canonical = IndexUrl::from_str(&format!("{}/simple/", canonical_server.uri()))?;
        let cache = Cache::temp()?;

        for proxy_server in [&first_proxy_server, &second_proxy_server] {
            Mock::given(method("GET"))
                .and(path("/simple/example/"))
                .respond_with(simple_response(r#"{"files":[]}"#))
                .expect(1)
                .mount(proxy_server)
                .await;

            let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone())
                .index_locations(proxy_index_locations(&canonical, proxy_server)?)
                .build()?;

            let results = client
                .simple_detail(
                    &PackageName::from_str("example")?,
                    None,
                    &IndexCapabilities::default(),
                    &Semaphore::new(1),
                )
                .await?;

            assert_eq!(results.len(), 1);
            assert_eq!(results[0].0, &canonical);
        }

        assert_no_requests(&canonical_server).await;

        Mock::given(method("GET"))
            .and(path("/simple/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"<html><body><a href="example-1.0.0-py3-none-any.whl">example-1.0.0-py3-none-any.whl</a></body></html>"#,
                "text/html",
            ))
            .expect(1)
            .mount(&canonical_server)
            .await;

        let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache)
            .index_locations(proxy_index_locations(&canonical, &first_proxy_server)?)
            .build()?;
        let results = client
            .simple_detail(
                &PackageName::from_str("example")?,
                Some(IndexMetadataRef {
                    url: &canonical,
                    format: IndexFormat::Flat,
                }),
                &IndexCapabilities::default(),
                &Semaphore::new(1),
            )
            .await?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, &canonical);
        for proxy_server in [&first_proxy_server, &second_proxy_server] {
            let requests = proxy_server
                .received_requests()
                .await
                .ok_or("mock server should record requests")?;
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url.path(), "/simple/example/");
        }

        Ok(())
    }

    #[tokio::test]
    async fn proxy_artifact_does_not_retry_with_index_credentials() -> Result<(), Error> {
        let canonical_server = MockServer::start().await;
        let proxy_server = MockServer::start().await;
        let artifact_server = MockServer::start().await;
        let canonical = IndexUrl::from_str(&format!("{}/simple/", canonical_server.uri()))?;
        let canonical_artifacts = SafeUrl::parse(&format!("{}/files/", canonical_server.uri()))?;
        let canonical_artifact = canonical_artifacts.join("example-1.0.0-py3-none-any.whl")?;

        Mock::given(method("GET"))
            .and(path("/files/example-1.0.0-py3-none-any.whl"))
            .respond_with(
                ResponseTemplate::new(StatusCode::UNAUTHORIZED)
                    .insert_header(WWW_AUTHENTICATE, "Basic realm=\"artifact\""),
            )
            .mount(&artifact_server)
            .await;

        let canonical_name = IndexName::from_str("canonical")?;
        let canonical_index = Index {
            name: Some(canonical_name.clone()),
            artifact_base_url: Some(canonical_artifacts.with_policy(Stripped)),
            ..Index::from_index_url(canonical.clone())
        };
        let proxy_index = ProxyIndex {
            name: Some(IndexName::from_str("proxy")?),
            authenticate: AuthPolicy::Always,
            ..ProxyIndex::new(
                IndexUrl::from_str(&format!(
                    "http://proxy-user:proxy-password@{}/simple/",
                    proxy_server.address()
                ))?,
                ProxyIndexUpstream::Name(canonical_name),
                SafeUrl::parse(&format!("{}/files/", artifact_server.uri()))?.with_policy(Stripped),
            )
        };

        let locations =
            IndexLocations::new(vec![canonical_index], vec![proxy_index], vec![], false)?;
        let client = RegistryClientBuilder::new(BaseClientBuilder::default(), Cache::temp()?)
            .index_locations(locations)
            .build()?;
        let route = client
            .index_locations()
            .proxy_route_for(&canonical)
            .ok_or("missing proxy route")?;
        let physical_artifact = route.artifact_url_for_request(
            &CanonicalFileLocation::from_lockfile(canonical_artifact.into()),
        )?;

        let response = client
            .uncached_client(&physical_artifact)
            .get(physical_artifact)
            .send()
            .await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let requests = artifact_server
            .received_requests()
            .await
            .ok_or("artifact server should record requests")?;
        assert_eq!(
            requests.len(),
            1,
            "unexpected artifact requests: {requests:?}"
        );
        assert!(
            !requests[0].headers.contains_key(AUTHORIZATION),
            "artifact request inherited proxy index credentials"
        );

        assert_no_requests(&canonical_server).await;
        assert_no_requests(&proxy_server).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_redirect_to_server_with_credentials() -> Result<(), Error> {
        let username = "user";
        let password = "password";

        let auth_server = start_test_server(username, password).await;
        let auth_base_url = SafeUrl::parse(&auth_server.uri())?;

        let redirect_server = MockServer::start().await;

        // Configure the redirect server to respond with a 302 to the auth server
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", format!("{auth_base_url}")),
            )
            .mount(&redirect_server)
            .await;

        let redirect_server_url = SafeUrl::parse(&redirect_server.uri())?;

        let cache = Cache::temp()?;
        let registry_client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache)
            .allow_cross_origin_credentials()
            .build()
            .expect("failed to build registry client");
        let client = registry_client.cached_client().uncached();

        assert_eq!(
            client
                .for_host(&redirect_server_url)
                .get(redirect_server_url.clone())
                .send()
                .await?
                .status(),
            401,
            "Requests should fail if credentials are missing"
        );

        let mut url = redirect_server_url.clone();
        let _ = url.set_username(username);
        let _ = url.set_password(Some(password));

        assert_eq!(
            client
                .for_host(&redirect_server_url)
                .get(url)
                .send()
                .await?
                .status(),
            200,
            "Requests should succeed if credentials are present"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_redirect_root_relative_url() -> Result<(), Error> {
        let username = "user";
        let password = "password";

        let redirect_server = MockServer::start().await;

        // Configure the redirect server to respond with a 307 with a relative URL.
        Mock::given(method("GET"))
            .and(path_regex("/foo/"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", "/bar/baz/".to_string()),
            )
            .mount(&redirect_server)
            .await;

        Mock::given(method("GET"))
            .and(path_regex("/bar/baz/"))
            .and(basic_auth(username, password))
            .respond_with(ResponseTemplate::new(200))
            .mount(&redirect_server)
            .await;

        let redirect_server_url = SafeUrl::parse(&redirect_server.uri())?.join("foo/")?;

        let cache = Cache::temp()?;
        let registry_client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache)
            .allow_cross_origin_credentials()
            .build()
            .expect("failed to build registry client");
        let client = registry_client.cached_client().uncached();

        let mut url = redirect_server_url.clone();
        let _ = url.set_username(username);
        let _ = url.set_password(Some(password));

        assert_eq!(
            client.for_host(&url).get(url).send().await?.status(),
            200,
            "Requests should succeed for relative URL"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_redirect_relative_url() -> Result<(), Error> {
        let username = "user";
        let password = "password";

        let redirect_server = MockServer::start().await;

        // Configure the redirect server to respond with a 307 with a relative URL.
        Mock::given(method("GET"))
            .and(path_regex("/foo/bar/baz/"))
            .and(basic_auth(username, password))
            .respond_with(ResponseTemplate::new(200))
            .mount(&redirect_server)
            .await;

        Mock::given(method("GET"))
            .and(path_regex("/foo/"))
            .and(basic_auth(username, password))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", "bar/baz/".to_string()),
            )
            .mount(&redirect_server)
            .await;

        let cache = Cache::temp()?;
        let registry_client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache)
            .allow_cross_origin_credentials()
            .build()
            .expect("failed to build registry client");
        let client = registry_client.cached_client().uncached();

        let redirect_server_url = SafeUrl::parse(&redirect_server.uri())?.join("foo/")?;
        let mut url = redirect_server_url.clone();
        let _ = url.set_username(username);
        let _ = url.set_password(Some(password));

        assert_eq!(
            client.for_host(&url).get(url).send().await?.status(),
            200,
            "Requests should succeed for relative URL"
        );

        Ok(())
    }

    #[test]
    fn ignore_failing_files() {
        // 1.7.7 has an invalid requires-python field (double comma), 1.7.8 is valid.
        let response = r#"
    {
        "files": [
        {
            "core-metadata": false,
            "data-dist-info-metadata": false,
            "filename": "pyflyby-1.7.7.tar.gz",
            "hashes": {
            "sha256": "0c4d953f405a7be1300b440dbdbc6917011a07d8401345a97e72cd410d5fb291"
            },
            "requires-python": ">=2.5, !=3.0.*, !=3.1.*, !=3.2.*, !=3.2.*, !=3.3.*, !=3.4.*,, !=3.5.*, !=3.6.*, <4",
            "size": 427200,
            "upload-time": "2022-05-19T09:14:36.591835Z",
            "url": "https://files.pythonhosted.org/packages/61/93/9fec62902d0b4fc2521333eba047bff4adbba41f1723a6382367f84ee522/pyflyby-1.7.7.tar.gz",
            "yanked": false
        },
        {
            "core-metadata": false,
            "data-dist-info-metadata": false,
            "filename": "pyflyby-1.7.8.tar.gz",
            "hashes": {
            "sha256": "1ee37474f6da8f98653dbcc208793f50b7ace1d9066f49e2707750a5ba5d53c6"
            },
            "requires-python": ">=2.5, !=3.0.*, !=3.1.*, !=3.2.*, !=3.2.*, !=3.3.*, !=3.4.*, !=3.5.*, !=3.6.*, <4",
            "size": 424460,
            "upload-time": "2022-08-04T10:42:02.190074Z",
            "url": "https://files.pythonhosted.org/packages/ad/39/17180d9806a1c50197bc63b25d0f1266f745fc3b23f11439fccb3d6baa50/pyflyby-1.7.8.tar.gz",
            "yanked": false
        }
        ]
    }
    "#;
        let data: PypiSimpleDetail = serde_json::from_str(response).unwrap();
        let base = SafeUrl::parse("https://pypi.org/simple/pyflyby/").unwrap();
        let simple_metadata = SimpleDetailMetadata::from_pypi_files(
            data.files,
            &PackageName::from_str("pyflyby").unwrap(),
            data.project_status,
            &base,
        );
        let versions: Vec<String> = simple_metadata
            .iter()
            .map(|SimpleDetailMetadatum { version, .. }| version.to_string())
            .collect();
        assert_eq!(versions, ["1.7.8".to_string()]);
    }

    #[test]
    fn mismatched_project_files() -> Result<(), Error> {
        let expected = PackageName::from_str("example")?;
        let actual = PackageName::from_str("other")?;
        let base = SafeUrl::parse("https://example.com/simple/example/")?;
        let wrong_files = vec![
            serde_json::json!({
                "filename": "zother-1-py3-none-any.whl",
                "url": "/download",
                "hashes": {}
            }),
            serde_json::json!({
                "filename": "other-1-py3-none-any.whl",
                "url": "/download",
                "hashes": {}
            }),
            serde_json::json!({
                "filename": "other-2-py3-none-any.whl",
                "url": "https://example.com/files/other-2-py3-none-any.whl#fragment",
                "hashes": {}
            }),
        ];
        let parse = |files, name: &PackageName| -> Result<SimpleDetailMetadata, Error> {
            let data: PypiSimpleDetail =
                serde_json::from_value(serde_json::json!({ "files": files }))?;
            Ok(SimpleDetailMetadata::from_pypi_files(
                data.files,
                name,
                data.project_status,
                &base,
            ))
        };

        let json = parse(wrong_files.clone(), &expected)?;
        assert_eq!(json.iter().count(), 0);
        assert_eq!(json.mismatched_wheel_name.as_deref(), Some(&actual));
        let archived = super::OwnedArchive::from_unarchived(&json)?;
        assert_eq!(archived.mismatched_wheel_name(), Some(actual.clone()));

        let html = SimpleDetailMetadata::from_html(
            r#"<base href="https://cdn.example.com/files/"><a href="other-1-py3-none-any.whl">other-1-py3-none-any.whl</a>"#,
            &expected,
            &base,
        )?;
        assert_eq!(html.iter().count(), 0);
        assert_eq!(html.mismatched_wheel_name.as_deref(), Some(&actual));

        // Archived files are validated against the requested project when read.
        let mut cached = parse(wrong_files.clone(), &actual)?;
        let archived = super::OwnedArchive::from_unarchived(&cached)?;
        let cached_files = super::OwnedArchive::deserialize(&archived);
        assert_eq!(
            cached_files
                .versions
                .into_iter()
                .flat_map(|datum| datum.files.all(&expected))
                .count(),
            0
        );

        let valid_file = serde_json::json!({
            "filename": "example-3.tar.gz",
            "url": "example-3.tar.gz",
            "hashes": {}
        });
        let mut mixed_files = wrong_files;
        mixed_files.push(valid_file.clone());
        let mixed = parse(mixed_files, &expected)?;
        assert_eq!(mixed.iter().count(), 1);
        assert_eq!(mixed.mismatched_wheel_name.as_deref(), Some(&actual));

        cached
            .versions
            .extend(parse(vec![valid_file], &expected)?.versions);
        let archived = super::OwnedArchive::from_unarchived(&cached)?;
        let cached = super::OwnedArchive::deserialize(&archived);
        let filenames: Vec<_> = cached
            .versions
            .into_iter()
            .flat_map(|datum| datum.files.all(&expected))
            .map(|(filename, _)| filename.to_string())
            .collect();
        assert_eq!(filenames, ["example-3.tar.gz"]);
        Ok(())
    }

    #[test]
    fn distribution_files_round_trip() -> Result<(), Error> {
        let response = r#"
        {
            "files": [
                {
                    "filename": "example_1-1.0.0-py3-none-any.whl",
                    "core-metadata": {
                        "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    },
                    "hashes": {},
                    "url": "https://files.pythonhosted.org/example_1-1.0.0-py3-none-any.whl"
                },
                {
                    "filename": "example-1-1.0.0.tar.gz",
                    "hashes": {},
                    "url": "https://files.pythonhosted.org/example-1-1.0.0.tar.gz"
                }
            ]
        }
        "#;
        let package_name = PackageName::from_str("example-1")?;
        let data: PypiSimpleDetail = serde_json::from_str(response)?;
        let base = SafeUrl::parse("https://pypi.org/simple/example-1/")?;
        let simple_metadata = SimpleDetailMetadata::from_pypi_files(
            data.files,
            &package_name,
            data.project_status,
            &base,
        );
        let archived = OwnedArchive::from_unarchived(&simple_metadata)?;
        let simple_metadata = OwnedArchive::deserialize(&archived);

        let files: Vec<_> = simple_metadata
            .versions
            .into_iter()
            .flat_map(|datum| datum.files.all(&package_name))
            .collect();
        let filenames: Vec<_> = files
            .iter()
            .map(|(filename, _)| filename.to_string())
            .collect();
        assert_eq!(
            filenames,
            ["example_1-1.0.0.tar.gz", "example_1-1.0.0-py3-none-any.whl"]
        );
        assert!(files[0].1.dist_info_metadata.is_none());
        let metadata_hashes = HashDigests::from(HashDigest::from_str(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )?);
        assert_eq!(
            files[1].1.dist_info_metadata.as_ref(),
            Some(&metadata_hashes)
        );

        Ok(())
    }

    #[test]
    fn variants_json_filename() -> Result<(), Error> {
        let filename = VariantsJsonFilename::from_str("some_package-1.21.0-variants.json")?;
        assert_debug_snapshot!(filename, @r#"
        VariantsJsonFilename {
            name: PackageName(
                "some-package",
            ),
            version: "1.21.0",
        }
        "#);
        assert_snapshot!(filename, @"some_package-1.21.0-variants.json");
        let error = VariantsJsonFilename::from_str("some_package-invalid-variants.json")
            .expect_err("invalid version");
        assert_snapshot!(
            error,
            @"Invalid `variants.json` version `invalid`: expected version to start with a number, but no leading ASCII digits were found"
        );
        let error =
            VariantsJsonFilename::from_str("some_package-1.21.0.json").expect_err("invalid suffix");
        assert_snapshot!(error, @"Invalid `variants.json` filename: `some_package-1.21.0.json`");
        let error = VariantsJsonFilename::from_str("some_package-variants.json")
            .expect_err("missing version");
        assert_snapshot!(error, @"Invalid `variants.json` filename: `some_package-variants.json`");
        Ok(())
    }

    #[test]
    fn variant_json_simple_api() -> Result<(), Error> {
        let response = r#"{
            "files": [
                {"filename": "example-1.0-py3-none-any.whl", "hashes": {}, "url": "example-1.0-py3-none-any.whl"},
                {"filename": "example-1.0-variants.json", "hashes": {}, "url": "metadata/1.0"},
                {"filename": "other-2.0-variants.json", "hashes": {}, "url": "other-2.0-variants.json"}
            ]
        }"#;
        let data: PypiSimpleDetail = serde_json::from_str(response)?;
        let package_name = PackageName::from_str("example")?;
        let base = SafeUrl::parse("https://example.com/simple/example/")?;
        let metadata = SimpleDetailMetadata::from_pypi_files(
            data.files,
            &package_name,
            data.project_status,
            &base,
        );
        let archived = OwnedArchive::from_unarchived(&metadata)?;
        let metadata = OwnedArchive::deserialize(&archived);
        let entries: Vec<_> = metadata
            .versions
            .into_iter()
            .flat_map(|datum| datum.files.all_entries(&package_name))
            .collect();

        assert_debug_snapshot!(
            entries
                .iter()
                .map(|(filename, _)| filename.to_string())
                .collect::<Vec<_>>(),
            @r#"
        [
            "example-1.0-py3-none-any.whl",
            "example-1.0-variants.json",
        ]
        "#);
        let sidecar = &entries[1].1;
        assert_snapshot!(
            sidecar.location.to_url()?,
            @"https://example.com/simple/example/metadata/1.0"
        );
        Ok(())
    }

    #[test]
    fn variant_json_html_index() -> Result<(), Error> {
        let html = r#"
            <a href="example-1.0-py3-none-any.whl">example-1.0-py3-none-any.whl</a>
            <a href="example-1.0-variants.json">example-1.0-variants.json</a>
        "#;
        let package_name = PackageName::from_str("example")?;
        let base = SafeUrl::parse("https://example.com/simple/example/")?;
        let metadata = SimpleDetailMetadata::from_html(html, &package_name, &base)?;
        let entries: Vec<_> = metadata
            .versions
            .into_iter()
            .flat_map(|datum| datum.files.all_entries(&package_name))
            .collect();

        assert_debug_snapshot!(
            entries
                .iter()
                .map(|(filename, _)| filename.to_string())
                .collect::<Vec<_>>(),
            @r#"
        [
            "example-1.0-py3-none-any.whl",
            "example-1.0-variants.json",
        ]
        "#);
        let sidecar = &entries[1].1;
        assert_snapshot!(
            sidecar.location.to_url()?,
            @"https://example.com/simple/example/example-1.0-variants.json"
        );
        Ok(())
    }

    /// Test for project statuses from PyPI's JSON detail response.
    #[test]
    fn project_status_pypi_json() {
        // Minimized from https://pypi.org/simple/pepy/
        let json = r#"
        {
          "alternate-locations": [],
          "files": [
            {
              "core-metadata": false,
              "data-dist-info-metadata": false,
              "filename": "pepy-2.1.1.tar.gz",
              "hashes": {
                "sha256": "cec463c444b71d1664229121897b22df753dc91fabb2113d1c89992638c90829"
              },
              "provenance": null,
              "requires-python": ">=3.7",
              "size": 15399,
              "upload-time": "2022-11-14T17:14:53.935145Z",
              "url": "https://files.pythonhosted.org/packages/78/7e/123d89ce0e999e957e53f0b985f734565c93b9a698af53586fc2a1be0dbf/pepy-2.1.1.tar.gz",
              "yanked": false
            }
          ],
          "meta": {
            "_last-serial": 15765070,
            "api-version": "1.4"
          },
          "name": "pepy",
          "project-status": {
            "status": "archived"
          },
          "versions": [
            "2.1.1"
          ]
        }
        "#;

        let data: PypiSimpleDetail = serde_json::from_str(json).unwrap();
        let base = SafeUrl::parse("https://pypi.org/simple/pepy/").unwrap();
        let simple_metadata = SimpleDetailMetadata::from_pypi_files(
            data.files,
            &PackageName::from_str("pepy").unwrap(),
            data.project_status,
            &base,
        );

        assert_debug_snapshot!(simple_metadata, @r#"
        SimpleDetailMetadata {
            project_status: ProjectStatus {
                status: Archived,
                reason: None,
            },
            versions: [
                SimpleDetailMetadatum {
                    version: "2.1.1",
                    files: VersionFiles {
                        wheels: [],
                        source_dists: [
                            CachedFile {
                                size: 15399,
                                upload_time_utc_ms: 1668446093935,
                                hashes: Sha256(
                                    "cec463c444b71d1664229121897b22df753dc91fabb2113d1c89992638c90829",
                                ),
                                url: AbsoluteUrl(
                                    UrlString(
                                        "https://files.pythonhosted.org/packages/78/7e/123d89ce0e999e957e53f0b985f734565c93b9a698af53586fc2a1be0dbf/pepy-2.1.1.tar.gz",
                                    ),
                                    PhantomData<uv_distribution_types::file::provenance::Verbatim>,
                                ),
                                requires_python: Some(
                                    VersionSpecifiers(
                                        [
                                            VersionSpecifier {
                                                operator: GreaterThanEqual,
                                                version: "3.7",
                                            },
                                        ],
                                    ),
                                ),
                                filename: None,
                                yanked: None,
                                metadata_hashes: None,
                                dist_info_metadata: false,
                                has_size: true,
                                has_upload_time: true,
                            },
                        ],
                        variant_jsons: [],
                    },
                    metadata: None,
                },
            ],
            mismatched_wheel_name: None,
        }
        "#);
    }

    /// Test for project statuses from PyPI's HTML detail response.
    #[test]
    fn project_status_pypi_html() {
        // Minimized from https://pypi.org/simple/pepy/
        let html = r#"
        <!DOCTYPE html>
        <html lang="en">
          <head>
            <meta name="pypi:repository-version" content="1.4">
        <meta name="pypi:project-status" content="archived">    <title>Links for pepy</title>
          </head>
          <body>
            <h1>Links for pepy</h1>
        <a href="https://files.pythonhosted.org/packages/78/7e/123d89ce0e999e957e53f0b985f734565c93b9a698af53586fc2a1be0dbf/pepy-2.1.1.tar.gz#sha256=cec463c444b71d1664229121897b22df753dc91fabb2113d1c89992638c90829" data-requires-python="&gt;=3.7" >pepy-2.1.1.tar.gz</a><br />
        </body>
        </html>
        <!--SERIAL 15765070-->
        "#;

        let base = SafeUrl::parse("https://pypi.org/simple/pepy/").unwrap();
        let simple_metadata =
            SimpleDetailMetadata::from_html(html, &PackageName::from_str("pepy").unwrap(), &base)
                .unwrap();
        assert_debug_snapshot!(simple_metadata, @r#"
        SimpleDetailMetadata {
            project_status: ProjectStatus {
                status: Archived,
                reason: None,
            },
            versions: [
                SimpleDetailMetadatum {
                    version: "2.1.1",
                    files: VersionFiles {
                        wheels: [],
                        source_dists: [
                            CachedFile {
                                size: 0,
                                upload_time_utc_ms: 0,
                                hashes: Sha256(
                                    "cec463c444b71d1664229121897b22df753dc91fabb2113d1c89992638c90829",
                                ),
                                url: AbsoluteUrl(
                                    UrlString(
                                        "https://files.pythonhosted.org/packages/78/7e/123d89ce0e999e957e53f0b985f734565c93b9a698af53586fc2a1be0dbf/pepy-2.1.1.tar.gz",
                                    ),
                                    PhantomData<uv_distribution_types::file::provenance::Verbatim>,
                                ),
                                requires_python: Some(
                                    VersionSpecifiers(
                                        [
                                            VersionSpecifier {
                                                operator: GreaterThanEqual,
                                                version: "3.7",
                                            },
                                        ],
                                    ),
                                ),
                                filename: None,
                                yanked: None,
                                metadata_hashes: None,
                                dist_info_metadata: false,
                                has_size: false,
                                has_upload_time: false,
                            },
                        ],
                        variant_jsons: [],
                    },
                    metadata: None,
                },
            ],
            mismatched_wheel_name: None,
        }
        "#);
    }

    /// Test for AWS Code Artifact registry
    ///
    /// See: <https://github.com/astral-sh/uv/issues/1388>
    #[test]
    fn relative_urls_code_artifact() -> Result<(), ToUrlError> {
        let text = r#"
        <!DOCTYPE html>
        <html>
        <head>
            <title>Links for flask</title>
        </head>
        <body>
            <h1>Links for flask</h1>
            <a href="0.1/Flask-0.1.tar.gz#sha256=9da884457e910bf0847d396cb4b778ad9f3c3d17db1c5997cb861937bd284237"  data-gpg-sig="false" >Flask-0.1.tar.gz</a>
            <br/>
            <a href="0.10.1/Flask-0.10.1.tar.gz#sha256=4c83829ff83d408b5e1d4995472265411d2c414112298f2eb4b359d9e4563373"  data-gpg-sig="false" >Flask-0.10.1.tar.gz</a>
            <br/>
            <a href="3.0.1/flask-3.0.1.tar.gz#sha256=6489f51bb3666def6f314e15f19d50a1869a19ae0e8c9a3641ffe66c77d42403" data-requires-python="&gt;=3.8" data-gpg-sig="false" >flask-3.0.1.tar.gz</a>
            <br/>
        </body>
        </html>
    "#;

        // Note the lack of a trailing `/` here is important for coverage of url-join behavior
        let base = SafeUrl::parse("https://account.d.codeartifact.us-west-2.amazonaws.com/pypi/shared-packages-pypi/simple/flask")
            .unwrap();
        let SimpleDetailHTML {
            project_status: _,
            base,
            files,
        } = SimpleDetailHTML::parse(text, &base).unwrap();
        let base = SmallString::from(base.as_str());

        // Test parsing of the file urls
        let urls = files
            .into_iter()
            .map(|file| FileLocation::new(file.url, &base).to_url())
            .collect::<Result<Vec<_>, _>>()?;
        let urls = urls.iter().map(SafeUrl::to_string).collect::<Vec<_>>();
        assert_debug_snapshot!(urls, @r#"
        [
            "https://account.d.codeartifact.us-west-2.amazonaws.com/pypi/shared-packages-pypi/simple/0.1/Flask-0.1.tar.gz",
            "https://account.d.codeartifact.us-west-2.amazonaws.com/pypi/shared-packages-pypi/simple/0.10.1/Flask-0.10.1.tar.gz",
            "https://account.d.codeartifact.us-west-2.amazonaws.com/pypi/shared-packages-pypi/simple/3.0.1/flask-3.0.1.tar.gz",
        ]
        "#);

        Ok(())
    }
}
