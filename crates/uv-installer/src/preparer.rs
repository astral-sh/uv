use std::cmp::Reverse;
use std::sync::Arc;

use futures::{FutureExt, Stream, TryStreamExt, stream::FuturesUnordered};
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex, OnceCell};
use tracing::{debug, instrument};

use uv_cache::Cache;
use uv_configuration::BuildOptions;
use uv_distribution::DistributionDatabase;
use uv_distribution_types::{
    BuildableSource, BuiltDist, CachedDist, DerivationChain, Dist, DistErrorKind, ExpectedHashes,
    Hashed, Name, RemoteSource, Resolution,
};
use uv_normalize::PackageName;
use uv_platform_tags::Tags;
use uv_redacted::SafeUrl;
use uv_types::{BuildContext, HashStrategy};

/// Prepared build requirements for a single build dispatch and its host interpreter.
#[derive(Default)]
pub struct InFlight {
    wheels: Mutex<FxHashMap<Arc<Dist>, Arc<OnceCell<CachedDist>>>>,
}

/// Prepare distributions for installation.
///
/// Downloads, builds, and unzips a set of distributions.
pub struct Preparer<'a, Context: BuildContext> {
    tags: &'a Tags,
    cache: &'a Cache,
    hashes: &'a HashStrategy,
    build_options: &'a BuildOptions,
    database: DistributionDatabase<'a, Context>,
    in_flight: Option<&'a InFlight>,
    reporter: Option<Arc<dyn Reporter>>,
}

impl<'a, Context: BuildContext> Preparer<'a, Context> {
    pub fn new(
        cache: &'a Cache,
        tags: &'a Tags,
        hashes: &'a HashStrategy,
        build_options: &'a BuildOptions,
        database: DistributionDatabase<'a, Context>,
    ) -> Self {
        Self {
            tags,
            cache,
            hashes,
            build_options,
            database,
            in_flight: None,
            reporter: None,
        }
    }

    /// Set the [`Reporter`] to use for operations.
    #[must_use]
    pub fn with_reporter(self, reporter: Arc<dyn Reporter>) -> Self {
        Self {
            in_flight: self.in_flight,
            tags: self.tags,
            cache: self.cache,
            hashes: self.hashes,
            build_options: self.build_options,
            database: self
                .database
                .with_reporter(reporter.clone().into_distribution_reporter()),
            reporter: Some(reporter),
        }
    }

    /// Coalesce preparations for build environments using the same interpreter and settings.
    #[must_use]
    pub fn with_in_flight(mut self, in_flight: &'a InFlight) -> Self {
        self.in_flight = Some(in_flight);
        self
    }

    /// Fetch, build, and unzip the distributions in parallel.
    fn prepare_stream<'stream>(
        &'stream self,
        distributions: Vec<Arc<Dist>>,
        resolution: &'stream Resolution,
    ) -> impl Stream<Item = Result<CachedDist, Error>> + 'stream {
        distributions
            .into_iter()
            .map(async |dist| {
                let wheel = self.get_wheel(dist, resolution).boxed_local().await?;
                if let Some(reporter) = self.reporter.as_ref() {
                    reporter.on_progress(&wheel);
                }
                Ok::<CachedDist, Error>(wheel)
            })
            .collect::<FuturesUnordered<_>>()
    }

    /// Download, build, and unzip a set of distributions.
    #[instrument(skip_all, fields(total = distributions.len()))]
    pub async fn prepare(
        &self,
        mut distributions: Vec<Arc<Dist>>,
        resolution: &Resolution,
    ) -> Result<Vec<CachedDist>, Error> {
        // Sort the distributions by size.
        distributions
            .sort_unstable_by_key(|distribution| Reverse(distribution.size().unwrap_or(u64::MAX)));

        let wheels = self
            .prepare_stream(distributions, resolution)
            .try_collect()
            .await?;

        if let Some(reporter) = self.reporter.as_ref() {
            reporter.on_complete();
        }

        Ok(wheels)
    }
    /// Download, build, and unzip a single wheel.
    #[instrument(skip_all, fields(name = % dist, size = ? dist.size(), url = dist.file().map(| file | file.location.to_string()).unwrap_or_default()))]
    async fn get_wheel(
        &self,
        dist: Arc<Dist>,
        resolution: &Resolution,
    ) -> Result<CachedDist, Error> {
        // Validate that the distribution is compatible with the build options.
        match &*dist {
            Dist::Built(dist) => {
                if self.build_options.no_binary_package(dist.name()) {
                    return Err(Error::NoBinary(dist.name().clone()));
                }
            }
            Dist::Source(dist) => {
                if self.build_options.no_build_package(dist.name()) {
                    if dist.is_editable() || dist.is_first_party() {
                        debug!(
                            "Allowing build for first-party or editable source distribution: {dist}"
                        );
                    } else {
                        return Err(Error::NoBuild(dist.name().clone()));
                    }
                }
            }
        }

        let expected = self.hashes.expected_for(dist.as_ref());

        // The database shares remote wheel downloads and checks variant compatibility.
        // Source archives are shared there too, before selecting a compatible built wheel.
        // Explicit hash requirements can vary even between nested build environments.
        if let Some(in_flight) = self.in_flight
            && !matches!(
                &*dist,
                Dist::Built(BuiltDist::Registry(_) | BuiltDist::DirectUrl(_))
            )
            && expected.is_empty()
        {
            // Share only identical distributions. For example, two requirements for the same
            // path may disagree on the package name or whether to build an editable wheel.
            let entry = in_flight
                .wheels
                .lock()
                .await
                .entry(dist.clone())
                .or_default()
                .clone();
            return entry
                .get_or_try_init(|| self.prepare_wheel(&dist, expected, resolution))
                .await
                .cloned();
        }

        self.prepare_wheel(&dist, expected, resolution).await
    }

    async fn prepare_wheel(
        &self,
        dist: &Dist,
        expected: ExpectedHashes<'_>,
        resolution: &Resolution,
    ) -> Result<CachedDist, Error> {
        let wheel = self
            .database
            .get_or_build_wheel(dist, self.tags, expected.clone())
            .boxed_local()
            .await
            .map_err(|err| Error::from_dist(dist.clone(), err, resolution))?;
        if let Some(digests) = expected.first_mismatch(wheel.hashes()) {
            let err =
                uv_distribution::Error::hash_mismatch(dist.to_string(), digests, wheel.hashes());
            return Err(Error::from_dist(dist.clone(), err, resolution));
        }
        Ok(CachedDist::from(wheel))
    }
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Building source distributions is disabled, but attempted to build `{0}`")]
    NoBuild(PackageName),
    #[error("Using pre-built wheels is disabled, but attempted to use `{0}`")]
    NoBinary(PackageName),
    #[error("{0} `{1}`")]
    Dist(
        DistErrorKind,
        Box<Dist>,
        DerivationChain,
        #[source] Box<uv_distribution::Error>,
    ),
    #[error("Cyclic build dependency detected for `{0}`")]
    CyclicBuildDependency(PackageName),
}

impl Error {
    /// Return whether this is an expected user-facing failure.
    pub fn is_user_failure(&self) -> bool {
        match self {
            Self::NoBuild(_) | Self::NoBinary(_) | Self::CyclicBuildDependency(_) => true,
            Self::Dist(_, _, _, error) => error.is_user_failure(),
        }
    }

    /// Create an [`Error`] from a distribution error.
    fn from_dist(dist: Dist, err: uv_distribution::Error, resolution: &Resolution) -> Self {
        let chain =
            DerivationChain::from_resolution(resolution, (&dist).into()).unwrap_or_default();
        Self::Dist(
            DistErrorKind::from_dist(&dist, &err),
            Box::new(dist),
            chain,
            Box::new(err),
        )
    }
}

pub trait Reporter: Send + Sync {
    /// Callback to invoke when a wheel is unzipped. This implies that the wheel was downloaded and,
    /// if necessary, built.
    fn on_progress(&self, dist: &CachedDist);

    /// Callback to invoke when the operation is complete.
    fn on_complete(&self);

    /// Callback to invoke when a download is kicked off.
    fn on_download_start(&self, name: &PackageName, size: Option<u64>) -> usize;

    /// Callback to invoke when a download makes progress (i.e. some number of bytes are
    /// downloaded).
    fn on_download_progress(&self, index: usize, bytes: u64);

    /// Callback to invoke when a download is complete.
    fn on_download_complete(&self, name: &PackageName, index: usize);

    /// Callback to invoke when a source distribution build is kicked off.
    fn on_build_start(&self, source: &BuildableSource) -> usize;

    /// Callback to invoke when a source distribution build is complete.
    fn on_build_complete(&self, source: &BuildableSource, id: usize);

    /// Callback to invoke when a repository checkout begins.
    fn on_checkout_start(&self, url: &SafeUrl, rev: &str) -> usize;

    /// Callback to invoke when a repository checkout completes.
    fn on_checkout_complete(&self, url: &SafeUrl, rev: &str, index: usize);
}

impl dyn Reporter {
    /// Converts this reporter to a [`uv_distribution::Reporter`].
    fn into_distribution_reporter(self: Arc<dyn Reporter>) -> Arc<dyn uv_distribution::Reporter> {
        Arc::new(Facade {
            reporter: self.clone(),
        })
    }
}

/// A facade for converting from [`Reporter`] to [`uv_distribution::Reporter`].
struct Facade {
    reporter: Arc<dyn Reporter>,
}

impl uv_distribution::Reporter for Facade {
    fn on_build_start(&self, source: &BuildableSource) -> usize {
        self.reporter.on_build_start(source)
    }

    fn on_build_complete(&self, source: &BuildableSource, id: usize) {
        self.reporter.on_build_complete(source, id);
    }

    fn on_checkout_start(&self, url: &SafeUrl, rev: &str) -> usize {
        self.reporter.on_checkout_start(url, rev)
    }

    fn on_checkout_complete(&self, url: &SafeUrl, rev: &str, index: usize) {
        self.reporter.on_checkout_complete(url, rev, index);
    }

    fn on_download_start(&self, name: &PackageName, size: Option<u64>) -> usize {
        self.reporter.on_download_start(name, size)
    }

    fn on_download_progress(&self, index: usize, inc: u64) {
        self.reporter.on_download_progress(index, inc);
    }

    fn on_download_complete(&self, name: &PackageName, index: usize) {
        self.reporter.on_download_complete(name, index);
    }
}
