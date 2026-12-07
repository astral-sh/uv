//! Git support is derived from Cargo's implementation.
//! Cargo is dual-licensed under either Apache 2.0 or MIT, at the user's choice.
//! Source: <https://github.com/rust-lang/cargo/blob/23eb492cf920ce051abfc56bbaf838514dc8365c/src/cargo/sources/git/source.rs>

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use tracing::{debug, instrument};

use uv_cache_key::cache_digest;
use uv_git_types::{GitOid, GitUrl};
use uv_preview::PreviewFeature;
use uv_redacted::SafeUrl;

use crate::GitHttpSettings;
use crate::credentials::GIT_STORE;
use crate::git::{GIT_LFS, GitDatabase, GitError, GitRemote, PROMISOR_REMOTE};

const PARTIAL_CACHE: &str = "partial";

/// Whether a checkout returned by the Git resolver is in the partial-fetch cache.
pub fn is_partial_checkout(cache: &Path, checkout: &Path) -> bool {
    checkout
        .strip_prefix(cache)
        .is_ok_and(|path| path.starts_with(PARTIAL_CACHE))
}

/// A remote Git source that can be checked out locally.
pub(crate) struct GitSource {
    /// The Git reference from the manifest file.
    git: GitUrl,
    /// Settings for fetching and checking out the repository.
    settings: GitHttpSettings,
    /// The path to the Git source database.
    cache: PathBuf,
    /// The reporter to use for this source.
    reporter: Option<Arc<dyn Reporter>>,
}

impl GitSource {
    /// Initialize a [`GitSource`] with the given Git URL, cache path, and fetch settings.
    pub(crate) fn new(git: GitUrl, cache: impl Into<PathBuf>, settings: GitHttpSettings) -> Self {
        Self {
            git,
            settings,
            cache: cache.into(),
            reporter: None,
        }
    }

    /// Set the [`Reporter`] to use for the [`GitSource`].
    #[must_use]
    pub(crate) fn with_reporter(self, reporter: Arc<dyn Reporter>) -> Self {
        Self {
            reporter: Some(reporter),
            ..self
        }
    }

    /// Fetch the underlying Git repository at the given revision.
    #[instrument(skip(self), fields(repository = %self.git.url(), rev = ?self.git.precise()))]
    pub(crate) fn fetch(self) -> Result<Fetch> {
        let lfs_requested = self.git.lfs().enabled();

        // Authenticate the URL, if necessary.
        let remote = if let Some(credentials) = GIT_STORE.get(self.git.repository()) {
            Cow::Owned(credentials.apply(self.git.url().clone()))
        } else {
            Cow::Borrowed(self.git.url())
        };

        // Git persists the remote URL for lazy fetches, which may run outside uv.
        // Keep credentials and query parameters out of the repository configuration.
        let partial = self.settings.partial_fetches
            && !self.settings.disable_ssl
            && uv_preview::is_enabled(PreviewFeature::GitPartialFetches)
            && remote.without_credentials().as_str() == remote.as_str()
            && remote.query_pairs().next().is_none();
        let settings = self.settings.with_partial_fetches(partial);
        let (db_path, checkouts) = if partial {
            // Cache by exact URL and promisor name. Normalized URLs can identify different
            // repositories, and the checkout needs a separate local `origin` for Git LFS.
            let cache = self
                .cache
                .join(PARTIAL_CACHE)
                .join(cache_digest(&(PROMISOR_REMOTE, remote.as_ref())));
            let checkouts = if lfs_requested {
                "checkouts-lfs"
            } else {
                "checkouts"
            };
            (cache.join("db"), cache.join(checkouts))
        } else {
            let repository = self.git.repository();
            (
                self.cache.join("db").join(cache_digest(repository)),
                self.cache
                    .join("checkouts")
                    .join(repository.checkout_digest(lfs_requested)),
            )
        };

        // Fetch the commit, if we don't already have it. Wrapping this section in a closure makes
        // it easier to short-circuit this in the cases where we do have the commit.
        let (db, actual_rev, maybe_task) = || -> Result<(GitDatabase, GitOid, Option<usize>)> {
            let git_remote = GitRemote::new(remote.clone().into_owned());
            let maybe_db = git_remote.db_at(&db_path, settings).ok();

            // If we have a locked revision, and we have a pre-existing database which has that
            // revision, then no update needs to happen.
            // When requested, we also check if LFS artifacts have been fetched and validated.
            if let (Some(rev), Some(db)) = (self.git.precise(), &maybe_db) {
                if db.contains(rev) && (!lfs_requested || db.contains_lfs_artifacts(rev)) {
                    debug!("Using existing Git source `{}`", self.git.url());
                    return Ok((
                        maybe_db
                            .unwrap()
                            .with_lfs_ready(lfs_requested.then_some(true)),
                        rev,
                        None,
                    ));
                }
            }

            // ... otherwise, we use this state to update the Git database. Note that we still check
            // for being offline here, for example in the situation that we have a locked revision
            // but the database doesn't have it.
            debug!("Updating Git source `{}`", self.git.url());

            // Report the checkout operation to the reporter.
            let task = self.reporter.as_ref().map(|reporter| {
                reporter.on_checkout_start(git_remote.url(), self.git.reference().as_rev())
            });

            let (db, actual_rev) = git_remote.checkout(
                &db_path,
                maybe_db,
                self.git.reference(),
                self.git.precise(),
                settings,
                lfs_requested,
            )?;

            Ok((db, actual_rev, task))
        }()?;

        // Validate the resolved commit before checking out its contents.
        let git = self.git.clone().with_precise(actual_rev)?;

        // Don’t use the full hash, in order to contribute less to reaching the
        // path length limit on Windows.
        let short_id = db.to_short_id(actual_rev)?;

        let checkout_path = checkouts.join(short_id.as_str());

        // Check out `actual_rev` from the database to a scoped location on the
        // filesystem. This will use hard links and such to ideally make the
        // checkout operation here pretty fast.
        let checkout = db.copy_to(actual_rev, &checkout_path)?;

        // Report the checkout operation to the reporter.
        if let Some(task) = maybe_task {
            if let Some(reporter) = self.reporter.as_ref() {
                reporter.on_checkout_complete(remote.as_ref(), actual_rev.as_str(), task);
            }
        }

        Ok(Fetch {
            git,
            path: checkout_path,
            lfs_ready: checkout.lfs_ready().unwrap_or(false),
        })
    }
}

pub struct Fetch {
    /// The [`GitUrl`] reference that was fetched.
    git: GitUrl,
    /// The path to the checked out repository.
    path: PathBuf,
    /// Git LFS artifacts have been initialized (if requested).
    lfs_ready: bool,
}

impl Fetch {
    pub fn git(&self) -> &GitUrl {
        &self.git
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Check that the checkout contains the requested Git LFS artifacts.
    pub fn check_lfs(&self) -> Result<(), GitError> {
        if !self.git.lfs().enabled() || self.lfs_ready {
            Ok(())
        } else if GIT_LFS.is_err() {
            Err(GitError::GitLfsNotFound)
        } else {
            Err(GitError::GitLfsNotConfigured)
        }
    }
}

pub trait Reporter: Send + Sync {
    /// Callback to invoke when a repository checkout begins.
    fn on_checkout_start(&self, url: &SafeUrl, rev: &str) -> usize;

    /// Callback to invoke when a repository checkout completes.
    fn on_checkout_complete(&self, url: &SafeUrl, rev: &str, index: usize);
}
