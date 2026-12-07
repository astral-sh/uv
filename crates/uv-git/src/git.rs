//! Git support is derived from Cargo's implementation.
//! Cargo is dual-licensed under either Apache 2.0 or MIT, at the user's choice.
//! Source: <https://github.com/rust-lang/cargo/blob/23eb492cf920ce051abfc56bbaf838514dc8365c/src/cargo/sources/git/utils.rs>
use std::path::{Path, PathBuf};
use std::str::{self};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, ensure};
use cargo_util::{ProcessBuilder, ProcessError, paths};
use owo_colors::OwoColorize;
use tracing::{debug, instrument, warn};

use uv_fs::Simplified;
use uv_git_types::{GitOid, GitReference};
use uv_redacted::SafeUrl;
use uv_static::EnvVars;
use uv_warnings::warn_user_once;

use crate::GitHttpSettings;

/// Extension for the marker beside a completed checkout.
/// See [`GitCheckout::reset`] for why we need this.
const CHECKOUT_READY_EXTENSION: &str = "ok";

/// Protocol v0 can reject requests for unadvertised tree and blob IDs.
const PARTIAL_CLONE_PROTOCOL: &str = "protocol.version=2";
const PARTIAL_CLONE_FILTER: &str = "tree:0";
const CHECKOUT_REMOTE: &str = "origin";

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("Git executable not found. Ensure that Git is installed and available.")]
    GitNotFound,
    #[error("Git LFS extension not found. Ensure that Git LFS is installed and available.")]
    GitLfsNotFound,
    #[error("Is Git LFS configured? Run `{}` to initialize Git LFS.", "git lfs install".green())]
    GitLfsNotConfigured,
    #[error(transparent)]
    Other(#[from] which::Error),
    #[error(
        "Remote Git fetches are not allowed because network connectivity is disabled (i.e., with `--offline`)"
    )]
    TransportNotAllowed,
}

/// The environment setting that limits Git to local repositories in offline mode.
pub const OFFLINE_PROTOCOL_ENV: (&str, &str) = (EnvVars::GIT_ALLOW_PROTOCOL, "file");

/// A global cache of the result of `which git` as a command
///
/// Caching the command allows us to avoid needing to remove environment
/// variables everywhere.
pub static GIT: LazyLock<Result<ProcessBuilder, GitError>> = LazyLock::new(|| {
    let path = which::which("git").map_err(|err| match err {
        which::Error::CannotFindBinaryPath => GitError::GitNotFound,
        err => GitError::Other(err),
    })?;

    let mut cmd = ProcessBuilder::new(path);

    // Certain git environment variables never make sense to inherit because
    // they affect what the current command will act on.

    // This can cause problems if for example uv is ran by git (for example, the
    // `exec` command in `git rebase`), the GIT_DIR is set by git and will point
    // to the wrong location (this takes precedence over the cwd).
    cmd.env_remove(EnvVars::GIT_DIR)
        .env_remove(EnvVars::GIT_WORK_TREE)
        .env_remove(EnvVars::GIT_INDEX_FILE)
        .env_remove(EnvVars::GIT_OBJECT_DIRECTORY)
        .env_remove(EnvVars::GIT_ALTERNATE_OBJECT_DIRECTORIES)
        .env_remove(EnvVars::GIT_COMMON_DIR);

    Ok(cmd)
});

/// Strategy when fetching refspecs for a [`GitReference`]
enum RefspecStrategy {
    /// All refspecs should be fetched, if any fail then the fetch will fail.
    All,
    /// Stop after the first successful fetch, if none succeed then the fetch will fail.
    First,
}

/// A remote repository. It gets cloned into a local [`GitDatabase`].
#[derive(PartialEq, Clone, Debug)]
pub(crate) struct GitRemote {
    /// URL to a remote repository.
    url: SafeUrl,
}

/// How the database was opened for this fetch.
enum DatabaseState {
    New,
    Cached,
}

/// A local clone of a remote repository's database. Multiple [`GitCheckout`]s
/// can be cloned from a single [`GitDatabase`].
pub(crate) struct GitDatabase {
    /// The remote repository where this database is fetched from.
    remote: GitRemote,
    state: DatabaseState,
    /// Underlying Git repository instance for this database.
    repo: GitRepository,
    /// Git LFS artifacts have been initialized (if requested).
    lfs_ready: Option<bool>,
}

/// A local checkout of a particular revision from a [`GitRepository`].
pub(crate) struct GitCheckout {
    /// The git revision this checkout is for.
    revision: GitOid,
    /// Underlying Git repository instance for this checkout.
    repo: GitRepository,
    /// Git LFS artifacts have been initialized (if requested).
    lfs_ready: Option<bool>,
}

/// A local Git repository.
pub(crate) struct GitRepository {
    /// Path to the underlying Git repository on the local filesystem.
    path: PathBuf,
    settings: GitHttpSettings,
}

impl GitRepository {
    /// Opens an existing Git repository at `path`.
    fn open(path: &Path, settings: GitHttpSettings) -> Result<Self> {
        // Make sure there is a Git repository at the specified path.
        GIT.as_ref()
            .cloned()?
            // An incomplete cache entry can be inside a project with its own `.git` directory.
            .arg("--git-dir=.git")
            .arg("rev-parse")
            .cwd(path)
            .exec_with_output()?;

        Ok(Self {
            path: path.to_path_buf(),
            settings,
        })
    }

    /// Initializes a Git repository at `path`.
    fn init(path: &Path, settings: GitHttpSettings) -> Result<Self> {
        // TODO(ibraheem): see if this still necessary now that we no longer use libgit2
        // Skip anything related to templates, they just call all sorts of issues as
        // we really don't want to use them yet they insist on being used. See #6240
        // for an example issue that comes up.
        // opts.external_template(false);

        // Initialize the repository.
        GIT.as_ref()
            .cloned()?
            .arg("init")
            .cwd(path)
            .exec_with_output()?;

        Ok(Self {
            path: path.to_path_buf(),
            settings,
        })
    }

    /// Resolve a [`GitReference`] using the objects already in this repository.
    fn resolve(&self, reference: &GitReference) -> Result<GitOid> {
        let result = match reference {
            // `^0` peels tags and verifies that the object refers to a commit.
            GitReference::Tag(tag) => self.rev_parse(&format!("refs/remotes/origin/tags/{tag}^0")),
            GitReference::Branch(branch) => self.rev_parse(&format!("origin/{branch}^0")),
            GitReference::BranchOrTag(reference) => self
                .rev_parse(&format!("origin/{reference}^0"))
                .or_else(|_| self.rev_parse(&format!("refs/remotes/origin/tags/{reference}^0"))),
            GitReference::BranchOrTagOrCommit(reference) => self
                .rev_parse(&format!("origin/{reference}^0"))
                .or_else(|_| self.rev_parse(&format!("refs/remotes/origin/tags/{reference}^0")))
                .or_else(|_| self.rev_parse(&format!("{reference}^0"))),
            GitReference::DefaultBranch => self.rev_parse("refs/remotes/origin/HEAD"),
            GitReference::NamedRef(reference) => self.rev_parse(&format!("{reference}^0")),
            GitReference::Commit(commit) => self.rev_parse(&format!("{commit}^0")),
        };

        result.with_context(|| format!("failed to find {} `{reference}`", reference.kind_str()))
    }

    fn set_remote_url(&self, url: &SafeUrl) -> Result<()> {
        GIT.as_ref()
            .cloned()?
            .arg("--git-dir=.git")
            .arg("config")
            .arg("--local")
            .arg(format!("remote.{CHECKOUT_REMOTE}.url"))
            .arg(url.without_credentials().as_str())
            .cwd(&self.path)
            .exec_with_output()?;
        Ok(())
    }

    /// Configure a command to inspect only locally available objects.
    fn local_command(&self, mut command: ProcessBuilder) -> ProcessBuilder {
        command.cwd(&self.path);
        if self.settings.partial_fetches {
            // A probe should report missing objects so uv can decide whether to fetch them.
            // Git versions that ignore `GIT_NO_LAZY_FETCH` still honor the empty protocol list.
            command
                .env(EnvVars::GIT_NO_LAZY_FETCH, "1")
                .env(EnvVars::GIT_ALLOW_PROTOCOL, "");
        }
        command
    }

    /// Find trees and blobs missing from this revision without walking its parents.
    fn missing_objects(&self, revision: &GitOid) -> Result<Vec<GitOid>> {
        let output = self
            .local_command(GIT.as_ref().cloned()?)
            .args(&[
                "rev-list",
                "--objects",
                "--no-object-names",
                "--missing=print",
                "--no-walk",
            ])
            .arg(revision.as_str())
            .exec_with_output()?;
        let mut missing = str::from_utf8(&output.stdout)?
            .lines()
            .filter_map(|line| line.strip_prefix('?'))
            .map(str::parse::<GitOid>)
            .collect::<Result<Vec<_>, _>>()?;
        missing.sort_unstable();
        Ok(missing)
    }

    /// Parses the object ID of the given `refname`.
    fn rev_parse(&self, refname: &str) -> Result<GitOid> {
        let result = self
            .local_command(GIT.as_ref().cloned()?)
            .arg("rev-parse")
            .arg(refname)
            .exec_with_output()?;

        let mut result = String::from_utf8(result.stdout)?;
        result.truncate(result.trim_end().len());
        Ok(result.parse()?)
    }

    /// Verifies LFS artifacts have been initialized for a given `refname`.
    #[instrument(skip_all, fields(path = %self.path.user_display(), refname = %refname))]
    fn lfs_fsck_objects(&self, refname: &str) -> bool {
        let mut cmd = if let Ok(lfs) = GIT_LFS.as_ref() {
            self.local_command(lfs.clone())
        } else {
            warn!("Git LFS is not available, skipping LFS fetch");
            return false;
        };

        // Requires Git LFS 3.x (2021 release)
        let result = cmd
            .arg("fsck")
            .arg("--objects")
            .arg(refname)
            .exec_with_output();

        match result {
            Ok(_) => true,
            Err(err) => {
                let lfs_error = err.to_string();
                if lfs_error.contains("unknown flag: --objects") {
                    warn_user_once!(
                        "Skipping Git LFS validation as Git LFS extension is outdated. \
                        Upgrade to `git-lfs>=3.0.2` or manually verify git-lfs objects were \
                        properly fetched after the current operation finishes."
                    );
                    true
                } else {
                    debug!("Git LFS validation failed: {err}");
                    false
                }
            }
        }
    }
}

impl GitRemote {
    /// Creates an instance for a remote repository URL.
    pub(crate) fn new(url: SafeUrl) -> Self {
        Self { url }
    }

    /// Gets the remote repository URL.
    pub(crate) fn url(&self) -> &SafeUrl {
        &self.url
    }

    /// Fetches and checkouts to a reference or a revision from this remote
    /// into a local path.
    ///
    /// This ensures that it gets the up-to-date commit when a named reference
    /// is given (tag, branch, refs/*). Thus, network connection is involved.
    ///
    /// When `locked_rev` is provided, it takes precedence over `reference`.
    ///
    /// If we have a previous instance of [`GitDatabase`] then fetch into that
    /// if we can. If that can successfully load our revision then we've
    /// populated the database with the latest version of `reference`, so
    /// return that database and the rev we resolve to.
    pub(crate) fn checkout(
        self,
        into: &Path,
        db: Option<GitDatabase>,
        reference: &GitReference,
        locked_rev: Option<GitOid>,
        settings: GitHttpSettings,
        with_lfs: bool,
    ) -> Result<(GitDatabase, GitOid)> {
        let locked_reference = locked_rev.map(GitReference::Commit);
        let reference = locked_reference.as_ref().unwrap_or(reference);
        if let Some(db) = db {
            fetch(&db.repo, &self.url, reference)
                .with_context(|| format!("failed to fetch into: {}", into.user_display()))?;

            if let Ok(rev) = db.repo.resolve(reference) {
                return db.prepare(rev, with_lfs);
            }
        }

        // Otherwise start from scratch to handle corrupt git repositories.
        // After our fetch (which is interpreted as a clone now) we do the same
        // resolution to figure out what we cloned.
        match fs_err::remove_dir_all(into) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        fs_err::create_dir_all(into)?;
        let repo = GitRepository::init(into, settings)?;
        fetch(&repo, &self.url, reference)
            .with_context(|| format!("failed to clone into: {}", into.user_display()))?;
        let rev = repo.resolve(reference)?;
        GitDatabase {
            remote: self,
            state: DatabaseState::New,
            repo,
            lfs_ready: None,
        }
        .prepare(rev, with_lfs)
    }

    /// Creates a [`GitDatabase`] of this remote at `db_path`.
    pub(crate) fn db_at(&self, db_path: &Path, settings: GitHttpSettings) -> Result<GitDatabase> {
        let repo = GitRepository::open(db_path, settings)?;
        Ok(GitDatabase {
            remote: self.clone(),
            state: DatabaseState::Cached,
            repo,
            lfs_ready: None,
        })
    }
}

impl GitDatabase {
    fn prepare(mut self, revision: GitOid, with_lfs: bool) -> Result<(Self, GitOid)> {
        if with_lfs {
            self.lfs_ready = Some(
                fetch_lfs(&self, &revision)
                    .with_context(|| format!("failed to fetch LFS objects at {revision}"))?,
            );
        }
        Ok((self, revision))
    }

    /// Populate the database with the files needed for this checkout.
    fn fetch_checkout_objects(&self, revision: &GitOid) -> Result<()> {
        // A missing tree hides its children from `rev-list`. After fetching a tree,
        // walk the revision again to find any blobs that are still missing.
        let mut missing = self.repo.missing_objects(revision)?;
        while !missing.is_empty() {
            self.fetch_objects(&missing)
                .map_err(|err| git_fetch_error(err, self.remote.url(), self.repo.settings))?;
            let next = self.repo.missing_objects(revision)?;
            ensure!(
                next != missing,
                "Git did not provide the objects required by {revision}"
            );
            missing = next;
        }
        Ok(())
    }

    fn fetch_objects(&self, objects: &[GitOid]) -> Result<()> {
        let filter = match self.state {
            // Fetch each tree with all of its blobs in one round trip.
            DatabaseState::New => "--no-filter",
            // Some blobs may be cached. Fetch trees first so the next pass requests
            // only the blobs that are missing.
            DatabaseState::Cached => "--filter=blob:none",
        };
        let mut fetch = fetch_command(self.repo.settings)?;
        fetch
            .cwd(&self.repo.path)
            .args(&["-c", PARTIAL_CLONE_PROTOCOL]);
        let ids = objects.iter().map(GitOid::as_str).collect::<Vec<_>>();
        let result = fetch
            .clone()
            // Negotiation would tell the server we have commits whose files are still missing.
            .args(&["-c", "fetch.negotiationAlgorithm=noop"])
            .args(&[
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                filter,
                "--stdin",
                CHECKOUT_REMOTE,
            ])
            .stdin(ids.join("\n"))
            .exec_with_output();
        match result {
            Ok(_) => Ok(()),
            Err(err) if fetch_stdin_unsupported(&err) => fetch_objects_with_args(fetch, &ids),
            Err(err) => Err(err),
        }
    }

    /// Checkouts to a revision at `destination` from this database.
    pub(crate) fn copy_to(&self, rev: GitOid, destination: &Path) -> Result<GitCheckout> {
        // If the existing checkout exists, and it is fresh, use it.
        // A non-fresh checkout can happen if the checkout operation was
        // interrupted. In that case, the checkout gets deleted and a new
        // clone is created.
        let checkout = match GitRepository::open(destination, self.repo.settings)
            .ok()
            .map(|repo| GitCheckout::new(rev, repo))
            .filter(GitCheckout::is_fresh)
        {
            Some(co) => co.with_lfs_ready(self.lfs_ready),
            None => GitCheckout::clone_into(destination, self, rev)?,
        };
        Ok(checkout)
    }

    /// Get a short OID for a `revision`, usually 7 chars or more if ambiguous.
    pub(crate) fn to_short_id(&self, revision: GitOid) -> Result<String> {
        let output = GIT
            .as_ref()
            .cloned()?
            .arg("rev-parse")
            .arg("--short")
            .arg(revision.as_str())
            .cwd(&self.repo.path)
            .exec_with_output()?;

        let mut result = String::from_utf8(output.stdout)?;
        result.truncate(result.trim_end().len());
        Ok(result)
    }

    /// Checks if `oid` identifies a commit object in this database.
    pub(crate) fn contains(&self, oid: GitOid) -> bool {
        self.repo
            .rev_parse(&format!("{oid}^0"))
            .is_ok_and(|commit| commit == oid)
    }

    /// Checks if `oid` contains necessary LFS artifacts in this database.
    pub(crate) fn contains_lfs_artifacts(&self, oid: GitOid) -> bool {
        self.repo.lfs_fsck_objects(&format!("{oid}^0"))
    }

    /// Set the Git LFS validation state (if any).
    #[must_use]
    pub(crate) fn with_lfs_ready(mut self, lfs: Option<bool>) -> Self {
        self.lfs_ready = lfs;
        self
    }
}

impl GitCheckout {
    /// Creates an instance of [`GitCheckout`]. This doesn't imply the checkout
    /// is done. Use [`GitCheckout::is_fresh`] to check.
    ///
    /// * The `repo` will be the checked out Git repository.
    fn new(revision: GitOid, repo: GitRepository) -> Self {
        Self {
            revision,
            repo,
            lfs_ready: None,
        }
    }

    /// Clone a repo for a `revision` into a local path from a `database`.
    /// This is a filesystem-to-filesystem clone.
    fn clone_into(into: &Path, database: &GitDatabase, revision: GitOid) -> Result<Self> {
        // Invalidate readiness before replacing the checkout, including an interrupted clone.
        match fs_err::remove_file(into.with_extension(CHECKOUT_READY_EXTENSION)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let dirname = into.parent().unwrap();
        fs_err::create_dir_all(dirname)?;
        match fs_err::remove_dir_all(into) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        // Perform a local clone of the repository, which will attempt to use
        // hardlinks to set up the repository. This should speed up the clone operation
        // quite a bit if it works.
        let mut clone = GIT.as_ref().cloned()?;
        clone.arg("clone");
        let settings = database.repo.settings;
        if settings.partial_fetches {
            clone.arg("--no-checkout");
            // Cache this revision's trees and blobs for local clones, including offline reuse.
            database.fetch_checkout_objects(&revision)?;
            // Persist protocol v2 for lazy fetches launched by build tools.
            clone
                .arg("--config")
                .arg(PARTIAL_CLONE_PROTOCOL)
                .arg("--config")
                .arg(format!("remote.{CHECKOUT_REMOTE}.promisor=true"))
                .arg("--config")
                .arg(format!(
                    "remote.{CHECKOUT_REMOTE}.partialclonefilter={PARTIAL_CLONE_FILTER}"
                ));
        }
        let res = clone
            .clone()
            .arg("--local")
            // Make sure to pass the local file path and not a file://... url. If given a url,
            // Git treats the repository as a remote origin and gets confused because we don't
            // have a HEAD checked out.
            .arg(database.repo.path.simplified_display().to_string())
            .arg(into.simplified_display().to_string())
            .exec_with_output();

        if let Err(e) = res {
            debug!("Cloning git repo with --local failed, retrying without hardlinks: {e}");

            clone
                .arg("--no-hardlinks")
                .arg(database.repo.path.simplified_display().to_string())
                .arg(into.simplified_display().to_string())
                .exec_with_output()?;
        }

        let checkout = Self::new(revision, GitRepository::open(into, settings)?);
        let lfs_ready = checkout.reset(database)?;
        Ok(checkout.with_lfs_ready(lfs_ready))
    }

    /// Checks if the `HEAD` of this checkout points to the expected revision.
    fn is_fresh(&self) -> bool {
        match self.repo.rev_parse("HEAD") {
            Ok(id) if id == self.revision => {
                // See comments in reset() for why we check this
                self.repo
                    .path
                    .with_extension(CHECKOUT_READY_EXTENSION)
                    .exists()
            }
            _ => false,
        }
    }

    /// Indicates Git LFS artifacts have been initialized (when requested).
    pub(crate) fn lfs_ready(&self) -> Option<bool> {
        self.lfs_ready
    }

    /// Set the Git LFS validation state (if any).
    #[must_use]
    fn with_lfs_ready(mut self, lfs: Option<bool>) -> Self {
        self.lfs_ready = lfs;
        self
    }

    /// This performs `git reset --hard` to the revision of this checkout and updates submodules,
    /// with additional interrupt protection by a marker file.
    ///
    /// If we're interrupted while performing any of the processes in this method (e.g., we die
    /// because of a signal) uv needs to be sure to try to check out this
    /// repo again on the next go-round.
    ///
    /// The marker sits beside the checkout with an [`.ok` extension], so tracked files cannot
    /// collide with it. It is removed before cloning and created only after preparation succeeds.
    /// For a checkout at `<path>`, the marker is `<path>.ok`.
    ///
    /// [`.ok` extension]: CHECKOUT_READY_EXTENSION
    fn reset(&self, database: &GitDatabase) -> Result<Option<bool>> {
        let with_lfs = database.lfs_ready;
        let original_remote_url = database.remote.url();

        // We want to skip smudge if lfs was disabled for the repository
        // as smudge filters can trigger on a reset even if lfs artifacts
        // were not originally "fetched".
        let lfs_skip_smudge = if with_lfs == Some(true) { "0" } else { "1" };

        debug!("Reset `{}` to {}", self.repo.path.display(), self.revision);

        // Perform the hard reset.
        GIT.as_ref()
            .cloned()?
            .arg("reset")
            .arg("--hard")
            .arg(self.revision.as_str())
            .env(EnvVars::GIT_LFS_SKIP_SMUDGE, lfs_skip_smudge)
            .cwd(&self.repo.path)
            .exec_with_output()?;

        // A local clone leaves the LFS payloads in the database. With the default LFS
        // endpoint, `reset` retrieves them from the database via `origin`. Once the files
        // are in place, Git needs the upstream URL to fetch objects from other revisions.
        if database.repo.settings.partial_fetches {
            self.repo.set_remote_url(original_remote_url)?;
        }

        // Resolve relative submodule URLs against the upstream even when the checkout's origin
        // is the local database. Git persists the resolved URLs, so keep credentials transient.
        //
        // Do not use `--recursive` here: command-local `remote.origin.url` config is inherited by
        // Git commands run inside submodules, which would make nested relative URLs resolve against
        // the top-level remote instead of their immediate parent submodule.
        let mut submodule_update = GIT.as_ref().cloned()?;
        for config in submodule_update_config(original_remote_url) {
            submodule_update.arg("-c").arg(config);
        }

        submodule_update
            .arg("submodule")
            .arg("update")
            .arg("--init")
            .env(EnvVars::GIT_LFS_SKIP_SMUDGE, lfs_skip_smudge)
            .cwd(&self.repo.path)
            .exec_with_output()
            .map_err(|err| redact_git_error(err, original_remote_url))
            .map(drop)?;

        // Recursively update nested submodules without overriding `remote.origin.url`, so each
        // nested relative URL resolves against its immediate parent submodule. The transient
        // credential rewrite is still safe to inherit because it only affects transport.
        let mut submodule_update = GIT.as_ref().cloned()?;
        for config in submodule_auth_config(original_remote_url) {
            submodule_update.arg("-c").arg(config);
        }

        submodule_update
            .arg("submodule")
            .arg("update")
            .arg("--recursive")
            .arg("--init")
            .env(EnvVars::GIT_LFS_SKIP_SMUDGE, lfs_skip_smudge)
            .cwd(&self.repo.path)
            .exec_with_output()
            .map_err(|err| redact_git_error(err, original_remote_url))
            .map(drop)?;

        // Validate Git LFS objects (if needed) after the reset.
        // See `fetch_lfs` why we do this.
        let lfs_validation = match with_lfs {
            None => None,
            Some(false) => Some(false),
            Some(true) => Some(self.repo.lfs_fsck_objects(self.revision.as_str())),
        };

        // The .ok file should be written when the reset is successful.
        // When Git LFS is enabled, the objects must also be fetched and
        // validated successfully as part of the corresponding db.
        if with_lfs.is_none() || lfs_validation == Some(true) {
            paths::create(self.repo.path.with_extension(CHECKOUT_READY_EXTENSION))?;
        }

        Ok(lfs_validation)
    }
}

/// Return command-local Git configuration for initializing direct submodules in a checkout.
///
/// Relative submodule URLs are resolved from `remote.origin.url`, but writing the original remote
/// URL into checkout configuration can persist credentials in the parent repository or submodule
/// remotes. Instead, callers pass these values via `git -c`, using a credential-stripped origin URL
/// for resolution and a transient `url.*.insteadOf` rewrite when credentials are needed for
/// transport.
fn submodule_update_config(original_remote_url: &SafeUrl) -> Vec<String> {
    let remote_url = original_remote_url.without_credentials();
    let mut config = vec![format!("remote.origin.url={}", remote_url.as_str())];

    config.extend(submodule_auth_config(original_remote_url));
    config
}

/// Return command-local Git authentication configuration for updating submodules.
///
/// Unlike `remote.origin.url`, these rewrites are safe to inherit during recursive submodule
/// updates: they rewrite transport URLs for authentication, but do not change the base URL that Git
/// uses to resolve nested relative submodule URLs.
fn submodule_auth_config(original_remote_url: &SafeUrl) -> Vec<String> {
    let remote_url = original_remote_url.without_credentials();
    let mut config = Vec::new();

    if remote_url.as_str() != original_remote_url.as_str() {
        let safe_root = remote_url_root(remote_url.into_owned());
        let credentialed_root = remote_url_root(original_remote_url.clone());

        if safe_root.as_str() != credentialed_root.as_str() {
            config.push(format!(
                "url.{}.insteadOf={}",
                credentialed_root.as_str(),
                safe_root.as_str()
            ));
        }
    }

    config
}

/// Return the scheme, authority, and root path of a remote URL.
///
/// This is used as the rewrite prefix for `url.*.insteadOf`, so a credentialed parent URL can
/// authenticate sibling submodule URLs without making the credentials part of any persisted
/// submodule URL.
fn remote_url_root(mut url: SafeUrl) -> SafeUrl {
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// Attempts to fetch the given git `reference` for a Git repository.
///
/// This is the main entry for git clone/fetch. It does the following:
///
/// * Turns [`GitReference`] into refspecs accordingly.
/// * Dispatches `git fetch` using the git CLI.
///
/// The `remote_url` argument is the git remote URL where we want to fetch from.
fn fetch(repo: &GitRepository, remote_url: &SafeUrl, reference: &GitReference) -> Result<()> {
    if let GitReference::Commit(commit) = reference
        && repo
            .resolve(reference)
            .is_ok_and(|local_commit| *commit == local_commit)
    {
        return Ok(());
    }

    // Translate the reference desired here into an actual list of refspecs
    // which need to get fetched. Additionally record if we're fetching tags.
    let mut refspecs = Vec::new();
    let mut tags = false;
    let mut refspec_strategy = RefspecStrategy::All;
    // The `+` permits non-fast-forward updates after an upstream force push.
    match reference {
        // For branches and tags we can fetch simply one reference and copy it
        // locally, no need to fetch other branches/tags.
        GitReference::Branch(branch) => {
            refspecs.push(format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"));
        }

        GitReference::Tag(tag) => {
            refspecs.push(format!("+refs/tags/{tag}:refs/remotes/origin/tags/{tag}"));
        }

        GitReference::BranchOrTag(branch_or_tag) => {
            refspecs.push(format!(
                "+refs/heads/{branch_or_tag}:refs/remotes/origin/{branch_or_tag}"
            ));
            refspecs.push(format!(
                "+refs/tags/{branch_or_tag}:refs/remotes/origin/tags/{branch_or_tag}"
            ));
            refspec_strategy = RefspecStrategy::First;
        }

        // Fetch all branches and tags so ambiguous references can resolve to either a named
        // reference or a short commit hash.
        GitReference::BranchOrTagOrCommit(_) => {
            refspecs.push(String::from("+refs/heads/*:refs/remotes/origin/*"));
            refspecs.push(String::from("+HEAD:refs/remotes/origin/HEAD"));
            tags = true;
        }

        GitReference::DefaultBranch => {
            refspecs.push(String::from("+HEAD:refs/remotes/origin/HEAD"));
        }

        GitReference::NamedRef(rev) => {
            refspecs.push(format!("+{rev}:{rev}"));
        }

        GitReference::Commit(rev) => {
            refspecs.push(format!("+{rev}:refs/commit/{rev}"));
        }
    }

    debug!("Performing a Git fetch for: {remote_url}");
    let result = match refspec_strategy {
        RefspecStrategy::All => fetch_with_cli(repo, remote_url, refspecs.as_slice(), tags),
        RefspecStrategy::First => {
            // Try each refspec
            let mut errors = refspecs
                .iter()
                .map_while(|refspec| {
                    let fetch_result =
                        fetch_with_cli(repo, remote_url, std::slice::from_ref(refspec), tags);

                    // Stop after the first success and log failures
                    match fetch_result {
                        Err(ref err) => {
                            debug!("Failed to fetch refspec `{refspec}`: {err}");
                            Some(fetch_result)
                        }
                        Ok(()) => None,
                    }
                })
                .collect::<Vec<_>>();

            if errors.len() == refspecs.len() {
                if let Some(result) = errors.pop() {
                    // Use the last error for the message
                    result
                } else {
                    // Can only occur if there were no refspecs to fetch
                    Ok(())
                }
            } else {
                Ok(())
            }
        }
    };
    match reference {
        // With the default branch, adding context is confusing
        GitReference::DefaultBranch => result,
        GitReference::Commit(_)
        | GitReference::Branch(_)
        | GitReference::Tag(_)
        | GitReference::BranchOrTag(_)
        | GitReference::BranchOrTagOrCommit(_)
        | GitReference::NamedRef(_) => result.with_context(|| {
            format!(
                "failed to fetch {} `{}`",
                reference.kind_str(),
                reference.as_rev()
            )
        }),
    }
}

/// Prepare a Git command with the transport settings for this fetch.
fn fetch_command(settings: GitHttpSettings) -> Result<ProcessBuilder> {
    let mut cmd = GIT.as_ref().cloned()?;
    // Disable interactive prompts in the terminal, as they'll be erased by the progress bar
    // animation and the process will "hang". Interactive prompts via the GUI like `SSH_ASKPASS`
    // are still usable.
    cmd.env(EnvVars::GIT_TERMINAL_PROMPT, "0");

    if settings.disable_ssl {
        debug!("Disabling SSL verification for Git fetch via `GIT_SSL_NO_VERIFY`");
        cmd.env(EnvVars::GIT_SSL_NO_VERIFY, "true");
    }
    if settings.offline {
        debug!("Disabling remote protocols for Git fetch via `GIT_ALLOW_PROTOCOL=file`");
        let (key, value) = OFFLINE_PROTOCOL_ENV;
        cmd.env(key, value);
    }
    Ok(cmd)
}

/// Attempts to use `git` CLI installed on the system to fetch the given refspecs from a remote repository.
fn fetch_with_cli(
    repo: &GitRepository,
    url: &SafeUrl,
    refspecs: &[String],
    tags: bool,
) -> Result<()> {
    let settings = repo.settings;
    if settings.partial_fetches {
        // A named remote lets Git record the promisor and default filter.
        repo.set_remote_url(url)?;
    }
    let mut cmd = fetch_command(settings)?;

    cmd.arg("fetch");
    if tags {
        cmd.arg("--tags");
    }
    cmd.arg("--force") // handle force pushes
        .arg("--update-head-ok"); // see discussion in #2078
    if settings.partial_fetches {
        // Build tools can require full commit history, while trees and blobs are fetched as needed.
        cmd.arg(format!("--filter={PARTIAL_CLONE_FILTER}"))
            .arg(CHECKOUT_REMOTE);
    } else {
        cmd.arg(url.as_str());
    }
    cmd.args(refspecs).cwd(&repo.path);

    // We capture the output to avoid streaming it to the user's console during clones.
    // The required `on...line` callbacks currently do nothing.
    // The output appears to be included in error messages by default.
    cmd.exec_with_output()
        .map_err(|err| git_fetch_error(err, url, settings))?;

    Ok(())
}

fn git_fetch_error(
    error: anyhow::Error,
    url: &SafeUrl,
    settings: GitHttpSettings,
) -> anyhow::Error {
    if settings.offline {
        let message = error.to_string();
        if message.contains("transport '") && message.contains("' not allowed") {
            return GitError::TransportNotAllowed.into();
        }
    }
    redact_git_error(error, url)
}

/// A global cache of the `git lfs` command.
///
/// Returns an error if Git LFS isn't available.
/// Caching the command allows us to only check if LFS is installed once.
///
/// We also support a helper private environment variable to allow
/// controlling the LFS extension from being loaded for testing purposes.
/// Once installed, Git will always load `git-lfs` as a built-in alias
/// which takes priority over loading from `PATH` which prevents us
/// from shadowing the extension with other means.
pub(crate) static GIT_LFS: LazyLock<Result<ProcessBuilder>> = LazyLock::new(|| {
    if std::env::var_os(EnvVars::UV_INTERNAL__TEST_LFS_DISABLED).is_some() {
        return Err(anyhow!("Git LFS extension has been forcefully disabled."));
    }

    let mut cmd = GIT.as_ref()?.clone();
    cmd.arg("lfs");

    // Run a simple command to verify LFS is installed
    cmd.clone().arg("version").exec_with_output()?;
    Ok(cmd)
});

/// Git before 2.29 rejects `fetch --stdin` with a usage error. If Git exits
/// while uv is still writing the object IDs, the write can fail first.
fn fetch_stdin_unsupported(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ProcessError>()
        .and_then(|err| err.code)
        == Some(129)
        || error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|err| err.kind() == std::io::ErrorKind::BrokenPipe)
}

fn fetch_objects_with_args(mut fetch: ProcessBuilder, ids: &[&str]) -> Result<()> {
    // Git before 2.29 also lacks the `noop` negotiator. No ref can contain
    // `..`, so this glob prevents Git from advertising any local commits.
    fetch.args(&[
        "fetch",
        "--no-tags",
        "--no-recurse-submodules",
        "--negotiation-tip=refs/*..*",
        "--no-filter",
        CHECKOUT_REMOTE,
    ]);
    for chunk in ids.chunks(256) {
        fetch.clone().args(chunk).exec_with_output()?;
    }
    Ok(())
}

/// Fetch the LFS objects referenced by this revision.
fn fetch_lfs(database: &GitDatabase, revision: &GitOid) -> Result<bool> {
    let repo = &database.repo;
    let url = database.remote.url();
    let settings = repo.settings;
    let mut cmd = if let Ok(lfs) = GIT_LFS.as_ref() {
        debug!("Fetching Git LFS objects");
        lfs.clone()
    } else {
        // Since this feature is opt-in, warn if not available
        warn!("Git LFS is not available, skipping LFS fetch");
        return Ok(false);
    };

    if settings.partial_fetches {
        // Git LFS reads the trees and pointer files to identify the payloads.
        database.fetch_checkout_objects(revision)?;
    }
    if settings.disable_ssl {
        debug!("Disabling SSL verification for Git LFS");
        cmd.env(EnvVars::GIT_SSL_NO_VERIFY, "true");
    }

    cmd.arg("fetch")
        .arg(url.as_str())
        .arg(revision.as_str())
        // We should not support requesting LFS artifacts with skip smudge being set.
        // While this may not be necessary, it's added to avoid any potential future issues.
        .env_remove(EnvVars::GIT_LFS_SKIP_SMUDGE)
        .cwd(&repo.path);

    cmd.exec_with_output()
        .map_err(|err| redact_git_error(err, url))?;

    // We now validate the Git LFS objects explicitly (if supported). This is
    // needed to avoid issues with Git LFS not being installed or configured
    // on the system and giving the wrong impression to the user that Git LFS
    // objects were initialized correctly when installation finishes.
    // We may want to allow the user to skip validation in the future via
    // UV_GIT_LFS_NO_VALIDATION environment variable on rare cases where
    // validation costs outweigh the benefit.
    let validation_result = repo.lfs_fsck_objects(revision.as_str());

    Ok(validation_result)
}

/// Redact a credentialed remote URL from a Git process error.
fn redact_git_error(mut error: anyhow::Error, url: &SafeUrl) -> anyhow::Error {
    let credentialed_root = remote_url_root(url.clone());
    let redact = |message: &str| credentialed_root.redact_in(&url.redact_in(message));

    if let Some(process_error) = error.downcast_mut::<ProcessError>() {
        process_error.desc = redact(&process_error.desc);
        return error;
    }

    anyhow!("{}", redact(&error.to_string()))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use test_case::test_case;

    use super::*;

    #[test]
    fn submodule_update_config_strips_credentials_from_origin_override() {
        let url = SafeUrl::parse("https://user:password@example.com/org/repo.git").unwrap();

        assert_eq!(
            submodule_update_config(&url),
            vec![
                "remote.origin.url=https://example.com/org/repo.git".to_string(),
                "url.https://user:password@example.com/.insteadOf=https://example.com/".to_string(),
            ]
        );
    }

    #[test]
    fn submodule_update_config_preserves_git_ssh_user() {
        let url = SafeUrl::parse("ssh://git@example.com/org/repo.git").unwrap();

        assert_eq!(
            submodule_update_config(&url),
            vec!["remote.origin.url=ssh://git@example.com/org/repo.git".to_string()]
        );
    }

    #[test]
    fn git_process_error_redacts_credentials() -> Result<()> {
        let url = SafeUrl::parse("https://git:secret-token@example.com/org/repo.git")?;
        let stderr = format!("fatal: Authentication failed for '{}'", url.as_str());
        let error = ProcessError::new_raw(
            &format!(
                "process didn't exit successfully: `git fetch --force '{}' '+HEAD:refs/remotes/origin/HEAD'`",
                url.as_str()
            ),
            Some(128),
            "exit status: 128",
            Some(b"git output"),
            Some(stderr.as_bytes()),
        )
        .into();

        let error = redact_git_error(error, &url);
        let process_error = error
            .downcast_ref::<ProcessError>()
            .context("expected Git process error")?;

        assert_eq!(
            error.to_string(),
            indoc! {"
                process didn't exit successfully: `git fetch --force 'https://git:****@example.com/org/repo.git' '+HEAD:refs/remotes/origin/HEAD'` (exit status: 128)
                --- stdout
                git output
                --- stderr
                fatal: Authentication failed for 'https://git:****@example.com/org/repo.git'"
            }
        );
        assert_eq!(process_error.code, Some(128));
        assert_eq!(
            process_error.stdout.as_deref(),
            Some(b"git output".as_slice())
        );
        assert_eq!(process_error.stderr.as_deref(), Some(stderr.as_bytes()));

        Ok(())
    }

    #[test_case("--init"; "initial update")]
    #[test_case("--recursive --init"; "recursive update")]
    fn git_submodule_process_error_redacts_credentials(args: &str) -> Result<()> {
        let url = SafeUrl::parse("https://git:secret-token@example.com/org/repo.git")?;

        let error = anyhow!(
            "process didn't exit successfully: `git -c 'url.https://git:secret-token@example.com/.insteadOf=https://example.com/' submodule update {args}` (exit status: 128)"
        );
        let redacted = redact_git_error(error, &url).to_string();

        assert!(!redacted.contains("secret-token"));
        assert_eq!(
            redacted,
            format!(
                "process didn't exit successfully: `git -c 'url.https://git:****@example.com/.insteadOf=https://example.com/' submodule update {args}` (exit status: 128)"
            )
        );

        Ok(())
    }
}
