use std::fmt::{Display, Formatter};
use std::io;
use std::io::Write;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tracing::{debug, warn};

use uv_cache_info::Timestamp;
use uv_errors::{Hinted, Hints};
use uv_fs::cachedir::{ensure_cachedir_tag, has_cachedir_tag};
use uv_fs::{LockedFile, LockedFileError, LockedFileMode, Simplified, directories};
use uv_normalize::PackageName;
use uv_pypi_types::ResolutionMetadata;

#[cfg(feature = "clap")]
pub use crate::cli::CacheArgs;
use crate::removal::Remover;
pub use crate::removal::{PhysicalBytes, Removal, RemovalAccounting};
pub use crate::wheel::WheelCache;
use crate::wheel::WheelCacheKind;
pub use archive::ArchiveId;

mod archive;
#[cfg(feature = "clap")]
mod cli;
mod environments;
mod removal;
mod wheel;

/// The version of the archive bucket.
///
/// Must be kept in-sync with the version in [`CacheBucket::to_str`].
pub const ARCHIVE_VERSION: u8 = 0;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Failed to initialize cache at `{}`", _0.user_display())]
    Init(PathBuf, #[source] io::Error),
    #[error("Could not make the path absolute")]
    Absolute(#[source] io::Error),
    #[error("Could not acquire lock")]
    Acquire(#[from] LockedFileError),
    #[error("The cache at `{}` does not have a valid `CACHEDIR.TAG` file", _0.user_display())]
    InvalidCacheTag(PathBuf),
}

impl Hinted for Error {
    fn hints(&self) -> Hints<'_> {
        match self {
            Self::InvalidCacheTag(_) => Hints::from("Use `--force` to skip the cache tag check"),
            Self::Io(_) | Self::Init(..) | Self::Absolute(_) | Self::Acquire(_) => Hints::none(),
        }
    }
}

/// A [`CacheEntry`] which may or may not exist yet.
#[derive(Debug, Clone)]
pub struct CacheEntry(PathBuf);

impl CacheEntry {
    /// Create a new [`CacheEntry`] from a directory and a file name.
    pub fn new(dir: impl Into<PathBuf>, file: impl AsRef<Path>) -> Self {
        Self(dir.into().join(file))
    }

    /// Create a new [`CacheEntry`] from a path.
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// Return the cache entry's parent directory.
    pub fn shard(&self) -> CacheShard {
        CacheShard(self.dir().to_path_buf())
    }

    /// Convert the [`CacheEntry`] into a [`PathBuf`].
    #[inline]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    /// Return the path to the [`CacheEntry`].
    #[inline]
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Return the cache entry's parent directory.
    #[inline]
    pub fn dir(&self) -> &Path {
        self.0.parent().expect("Cache entry has no parent")
    }

    /// Create a new [`CacheEntry`] with the given file name.
    #[must_use]
    pub fn with_file(&self, file: impl AsRef<Path>) -> Self {
        Self(self.dir().join(file))
    }

    /// Acquire the [`CacheEntry`] as an exclusive lock.
    pub async fn lock(&self) -> Result<LockedFile, Error> {
        fs_err::tokio::create_dir_all(self.dir()).await?;
        Ok(LockedFile::acquire(
            self.path(),
            LockedFileMode::Exclusive,
            self.path().display(),
        )
        .await?)
    }
}

impl AsRef<Path> for CacheEntry {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// A subdirectory within the cache.
#[derive(Debug, Clone)]
pub struct CacheShard(PathBuf);

impl CacheShard {
    /// Return a [`CacheEntry`] within this shard.
    pub fn entry(&self, file: impl AsRef<Path>) -> CacheEntry {
        CacheEntry::new(&self.0, file)
    }

    /// Return a [`CacheShard`] within this shard.
    #[must_use]
    pub fn shard(&self, dir: impl AsRef<Path>) -> Self {
        Self(self.0.join(dir.as_ref()))
    }

    /// Acquire the cache entry as an exclusive lock.
    pub async fn lock(&self) -> Result<LockedFile, Error> {
        fs_err::tokio::create_dir_all(self.as_ref()).await?;
        Ok(LockedFile::acquire(
            self.join(".lock"),
            LockedFileMode::Exclusive,
            self.display(),
        )
        .await?)
    }

    /// Return the [`CacheShard`] as a [`PathBuf`].
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for CacheShard {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Deref for CacheShard {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Shared wheel files, grouped by a prefix of the file digest.
#[derive(Debug, Clone)]
pub struct ArchiveFiles {
    root: PathBuf,
}

impl ArchiveFiles {
    /// Return the path for a hex digest of a file's contents and executable status.
    pub fn file(&self, digest: &str) -> PathBuf {
        let shard = digest.get(..2).unwrap_or(digest);
        let mut path = self.root.join(shard);
        path.push(digest);
        path
    }
}

/// The main cache abstraction.
///
/// While the cache is active, it holds a read (shared) lock that prevents cache cleaning
#[derive(Debug, Clone)]
pub struct Cache {
    /// The cache directory.
    root: PathBuf,
    /// The refresh strategy to use when reading from the cache.
    refresh: Refresh,
    /// Ensure that `uv cache` operations don't remove items from the cache that are used by another
    /// uv process. Drop the lock before a temporary directory so it can be removed on Windows.
    lock_file: Option<Arc<LockedFile>>,
    /// A temporary cache directory, if the user requested `--no-cache`.
    ///
    /// Included to ensure that the temporary directory exists for the length of the operation, but
    /// is dropped at the end as appropriate.
    temp_dir: Option<Arc<tempfile::TempDir>>,
    /// The storage accounting used when removing cache entries.
    removal_accounting: RemovalAccounting,
    /// Whether to record the packages installed into each Python environment, so that
    /// [`Cache::prune_unused`] can identify cache entries that are no longer used.
    tracking: bool,
}

impl Cache {
    /// A persistent cache directory at `root`.
    pub fn from_path(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            refresh: Refresh::None(Timestamp::now()),
            temp_dir: None,
            lock_file: None,
            removal_accounting: RemovalAccounting::Coarse,
            tracking: true,
        }
    }

    /// Create a temporary cache directory.
    pub fn temp() -> Result<Self, io::Error> {
        let temp_dir = tempfile::tempdir()?;
        ensure_cachedir_tag(temp_dir.path())?;
        Ok(Self {
            root: temp_dir.path().to_path_buf(),
            refresh: Refresh::None(Timestamp::now()),
            temp_dir: Some(Arc::new(temp_dir)),
            lock_file: None,
            removal_accounting: RemovalAccounting::Coarse,
            tracking: true,
        })
    }

    /// Set the [`Refresh`] policy for the cache.
    #[must_use]
    pub fn with_refresh(self, refresh: Refresh) -> Self {
        Self { refresh, ..self }
    }

    /// Set the storage accounting used when removing cache entries.
    ///
    /// Falls back to [`RemovalAccounting::Coarse`] when fine-grained accounting is unsupported.
    #[must_use]
    pub fn with_removal_accounting(self, removal_accounting: RemovalAccounting) -> Self {
        let removal_accounting = match removal_accounting {
            RemovalAccounting::Fine if !uv_fs::supports_fine_grained_accounting() => {
                RemovalAccounting::Coarse
            }
            removal_accounting => removal_accounting,
        };
        Self {
            removal_accounting,
            ..self
        }
    }

    /// Set whether to record the packages installed into each Python environment.
    #[must_use]
    fn with_tracking(self, tracking: bool) -> Self {
        Self { tracking, ..self }
    }

    /// Return whether uv records the packages installed into each Python environment.
    pub fn tracking(&self) -> bool {
        self.tracking
    }

    /// Create an empty removal summary using the cache's configured accounting.
    pub fn removal(&self) -> Removal {
        Removal::new(self.removal_accounting)
    }

    /// Acquire a lock that allows removing entries from the cache.
    pub async fn with_exclusive_lock(self) -> Result<Self, LockedFileError> {
        let Self {
            root,
            refresh,
            temp_dir,
            lock_file,
            removal_accounting,
            tracking,
        } = self;

        // Release the existing lock, avoid deadlocks from a cloned cache.
        if let Some(lock_file) = lock_file {
            drop(
                Arc::try_unwrap(lock_file).expect(
                    "cloning the cache before acquiring an exclusive lock causes a deadlock",
                ),
            );
        }
        let lock_file = LockedFile::acquire(
            root.join(".lock"),
            LockedFileMode::Exclusive,
            root.simplified_display(),
        )
        .await?;

        Ok(Self {
            root,
            refresh,
            temp_dir,
            lock_file: Some(Arc::new(lock_file)),
            removal_accounting,
            tracking,
        })
    }

    /// Acquire a lock that allows removing entries from the cache, if available.
    ///
    /// If the lock is not immediately available, returns [`Err`] with self.
    pub fn with_exclusive_lock_no_wait(self) -> Result<Self, Self> {
        let Self {
            root,
            refresh,
            temp_dir,
            lock_file,
            removal_accounting,
            tracking,
        } = self;

        match LockedFile::acquire_no_wait(
            root.join(".lock"),
            LockedFileMode::Exclusive,
            root.simplified_display(),
        ) {
            Some(lock_file) => Ok(Self {
                root,
                refresh,
                temp_dir,
                lock_file: Some(Arc::new(lock_file)),
                removal_accounting,
                tracking,
            }),
            None => Err(Self {
                root,
                refresh,
                lock_file,
                temp_dir,
                removal_accounting,
                tracking,
            }),
        }
    }

    /// Return the root of the cache.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder for a specific cache bucket
    pub fn bucket(&self, cache_bucket: CacheBucket) -> PathBuf {
        self.root.join(cache_bucket.to_str())
    }

    /// Compute an entry in the cache.
    pub fn shard(&self, cache_bucket: CacheBucket, dir: impl AsRef<Path>) -> CacheShard {
        CacheShard(self.bucket(cache_bucket).join(dir.as_ref()))
    }

    /// Compute an entry in the cache.
    pub fn entry(
        &self,
        cache_bucket: CacheBucket,
        dir: impl AsRef<Path>,
        file: impl AsRef<Path>,
    ) -> CacheEntry {
        CacheEntry::new(self.bucket(cache_bucket).join(dir), file)
    }

    /// Return the path to an archive in the cache.
    pub fn archive(&self, id: &ArchiveId) -> PathBuf {
        self.bucket(CacheBucket::Archive).join(id)
    }

    /// Return the shared file store for wheel archives.
    pub fn archive_files(&self) -> ArchiveFiles {
        ArchiveFiles {
            root: self.bucket(CacheBucket::Files),
        }
    }

    /// Create a temporary directory to be used as a Python virtual environment.
    pub fn venv_dir(&self) -> io::Result<tempfile::TempDir> {
        fs_err::create_dir_all(self.bucket(CacheBucket::Builds))?;
        tempfile::tempdir_in(self.bucket(CacheBucket::Builds))
    }

    /// Create a temporary directory to be used for executing PEP 517 source distribution builds.
    pub fn build_dir(&self) -> io::Result<tempfile::TempDir> {
        fs_err::create_dir_all(self.bucket(CacheBucket::Builds))?;
        tempfile::tempdir_in(self.bucket(CacheBucket::Builds))
    }

    /// Returns `true` if a cache entry must be revalidated given the [`Refresh`] policy.
    pub fn must_revalidate_package(&self, package: &PackageName) -> bool {
        match &self.refresh {
            Refresh::None(_) => false,
            Refresh::All(_) => true,
            Refresh::Packages(packages, _, _) => packages.contains(package),
        }
    }

    /// Returns `true` if a cache entry must be revalidated given the [`Refresh`] policy.
    pub fn must_revalidate_path(&self, path: &Path) -> bool {
        match &self.refresh {
            Refresh::None(_) => false,
            Refresh::All(_) => true,
            Refresh::Packages(_, paths, _) => paths
                .iter()
                .any(|target| same_file::is_same_file(path, target).unwrap_or(false)),
        }
    }

    /// Returns the [`Freshness`] for a cache entry, validating it against the [`Refresh`] policy.
    ///
    /// A cache entry is considered fresh if it was created after the cache itself was
    /// initialized, or if the [`Refresh`] policy does not require revalidation.
    pub fn freshness(
        &self,
        entry: &CacheEntry,
        package: Option<&PackageName>,
        path: Option<&Path>,
    ) -> io::Result<Freshness> {
        // Grab the cutoff timestamp, if it's relevant.
        let timestamp = match &self.refresh {
            Refresh::None(_) => return Ok(Freshness::Fresh),
            Refresh::All(timestamp) => timestamp,
            Refresh::Packages(packages, paths, timestamp) => {
                if package.is_none_or(|package| packages.contains(package))
                    || path.is_some_and(|path| {
                        paths
                            .iter()
                            .any(|target| same_file::is_same_file(path, target).unwrap_or(false))
                    })
                {
                    timestamp
                } else {
                    return Ok(Freshness::Fresh);
                }
            }
        };

        match fs_err::metadata(entry.path()) {
            Ok(metadata) => {
                if Timestamp::from_metadata(&metadata) >= *timestamp {
                    Ok(Freshness::Fresh)
                } else {
                    Ok(Freshness::Stale)
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Freshness::Missing),
            Err(err) => Err(err),
        }
    }

    /// Persist a temporary directory to the artifact store, returning its unique ID.
    pub async fn persist(
        &self,
        temp_dir: impl AsRef<Path>,
        path: impl AsRef<Path>,
    ) -> io::Result<ArchiveId> {
        // Create a unique ID for the artifact.
        let id = ArchiveId::new();

        // Move the temporary directory into the directory store.
        let archive_entry = self.entry(CacheBucket::Archive, "", &id);
        fs_err::create_dir_all(archive_entry.dir())?;
        uv_fs::rename_with_retry(temp_dir.as_ref(), archive_entry.path()).await?;

        // Create a symlink to the directory store.
        fs_err::create_dir_all(path.as_ref().parent().expect("Cache entry to have parent"))?;
        self.create_link(&id, path.as_ref())?;

        Ok(id)
    }

    /// Persist a temporary directory to the artifact store under a caller-selected ID.
    ///
    /// The ID must uniquely identify the directory contents. If the ID already exists, reuse the
    /// archive only if `can_reuse` accepts it. Otherwise, persist `temp_dir` under a fresh ID.
    pub async fn persist_with_id(
        &self,
        temp_dir: tempfile::TempDir,
        path: impl AsRef<Path>,
        id: ArchiveId,
        can_reuse: impl FnOnce(&Path) -> bool,
    ) -> io::Result<ArchiveId> {
        // Move the temporary directory into the directory store.
        let archive_entry = self.entry(CacheBucket::Archive, "", &id);
        fs_err::create_dir_all(archive_entry.dir())?;
        if let Err(err) = uv_fs::rename_with_retry(temp_dir.path(), archive_entry.path()).await {
            if !archive_entry.path().is_dir() {
                return Err(err);
            }
            if !can_reuse(archive_entry.path()) {
                // Other cache entries may still reference this directory, so leave it in place.
                return self.persist(temp_dir.path(), path).await;
            }
        }

        // Create a symlink to the directory store.
        fs_err::create_dir_all(path.as_ref().parent().expect("Cache entry to have parent"))?;
        self.create_link(&id, path.as_ref())?;

        Ok(id)
    }

    /// Returns `true` if the [`Cache`] is temporary.
    pub fn is_temporary(&self) -> bool {
        self.temp_dir.is_some()
    }

    /// Populate the cache scaffold.
    fn create_base_files(root: &PathBuf) -> io::Result<()> {
        // Add the CACHEDIR.TAG.
        ensure_cachedir_tag(root)?;

        // Add the .gitignore.
        match fs_err::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join(".gitignore"))
        {
            Ok(mut file) => file.write_all(b"*")?,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(err) => return Err(err),
        }

        // Add an empty .gitignore to the build bucket, to ensure that the cache's own .gitignore
        // doesn't interfere with source distribution builds. Build backends (like hatchling) will
        // traverse upwards to look for .gitignore files.
        fs_err::create_dir_all(root.join(CacheBucket::SourceDistributions.to_str()))?;
        match fs_err::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(
                root.join(CacheBucket::SourceDistributions.to_str())
                    .join(".gitignore"),
            ) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(err) => return Err(err),
        }

        // Add a phony .git, if it doesn't exist, to ensure that the cache isn't considered to be
        // part of a Git repository. (Some packages will include Git metadata (like a hash) in the
        // built version if they're in a Git repository, but the cache should be viewed as an
        // isolated store.).
        // We have to put this below the gitignore. Otherwise, if the build backend uses the rust
        // ignore crate it will walk up to the top level .gitignore and ignore its python source
        // files.
        let phony_git = root
            .join(CacheBucket::SourceDistributions.to_str())
            .join(".git");
        match fs_err::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&phony_git)
        {
            Ok(_) => {}
            // Handle read-only caches including sandboxed environments.
            Err(err) if err.kind() == io::ErrorKind::ReadOnlyFilesystem => {
                if !phony_git.exists() {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }

        Ok(())
    }

    /// Initialize the [`Cache`].
    pub async fn init(self) -> Result<Self, Error> {
        let root = &self.root;

        fs_err::create_dir_all(root).map_err(|err| Error::Init(root.clone(), err))?;

        // Block cache removal operations from interfering.
        let lock_file = match LockedFile::acquire(
            root.join(".lock"),
            LockedFileMode::Shared,
            root.simplified_display(),
        )
        .await
        {
            Ok(lock_file) => Some(Arc::new(lock_file)),
            Err(err)
                if err
                    .as_io_error()
                    .is_some_and(|err| err.kind() == io::ErrorKind::Unsupported) =>
            {
                warn!(
                    "Shared locking is not supported by the current platform or filesystem, \
                        reduced parallel process safety with `uv cache clean` and `uv cache prune`."
                );
                None
            }
            Err(err) => return Err(err.into()),
        };

        Self::create_base_files(root).map_err(|err| Error::Init(root.clone(), err))?;
        Ok(Self {
            root: std::path::absolute(root).map_err(Error::Absolute)?,
            lock_file,
            ..self
        })
    }

    /// Initialize the [`Cache`], assuming that there are no other uv processes running.
    pub fn init_no_wait(self) -> Result<Option<Self>, Error> {
        let root = &self.root;

        fs_err::create_dir_all(root).map_err(|err| Error::Init(root.clone(), err))?;

        // Block cache removal operations from interfering.
        let Some(lock_file) = LockedFile::acquire_no_wait(
            root.join(".lock"),
            LockedFileMode::Shared,
            root.simplified_display(),
        ) else {
            return Ok(None);
        };
        Self::create_base_files(root).map_err(|err| Error::Init(root.clone(), err))?;
        Ok(Some(Self {
            root: std::path::absolute(root).map_err(Error::Absolute)?,
            lock_file: Some(Arc::new(lock_file)),
            ..self
        }))
    }

    /// Prepare for cleanup after attempting to acquire the exclusive lock.
    ///
    /// With `force`, skip the cache tag check even if the lock was acquired.
    pub fn into_cleanup(self, force: bool) -> Result<CacheCleanup, Error> {
        if force || has_cachedir_tag(&self.root)? {
            return Ok(CacheCleanup(self));
        }

        // An empty cache may contain only the lock acquired by the current command.
        let mut entries = fs_err::read_dir(&self.root)?;
        let Some(entry) = entries.next().transpose()? else {
            return Ok(CacheCleanup(self));
        };
        if entry.file_name() == ".lock"
            && entry.file_type()?.is_file()
            && entries.next().transpose()?.is_none()
        {
            return Ok(CacheCleanup(self));
        }

        Err(Error::InvalidCacheTag(self.root))
    }
}

/// A cache prepared for cleanup by [`Cache::into_cleanup`].
pub struct CacheCleanup(Cache);

impl Deref for CacheCleanup {
    type Target = Cache;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl CacheCleanup {
    /// Clear the cache, removing all entries.
    pub fn clear(self, reporter: Box<dyn CleanReporter>) -> Result<Removal, io::Error> {
        // Waiters may have already opened the lock. Retain its path and directory so they acquire
        // the same lock as new uv processes. Resolve only the root: never follow links inside it.
        let root = fs_err::canonicalize(&self.root)?;
        Remover::new(reporter)
            .with_removal_accounting(self.removal_accounting)
            .rm_rf(&root, true)
    }

    /// Remove a package from the cache.
    ///
    /// After removing all requested packages, call [`Self::prune_archive_metadata`] and
    /// [`Self::prune_archive_files`] to clean up unreferenced entries.
    ///
    /// Returns the number of entries removed from the cache.
    pub fn remove(&self, name: &PackageName) -> io::Result<Removal> {
        // Collect the set of referenced archives.
        let references = self.find_archive_references()?;

        // Remove any entries for the package from the cache.
        let mut summary = self.removal();
        for bucket in CacheBucket::iter() {
            summary += bucket.remove(self, name)?;
        }

        if references.is_empty() {
            return Ok(summary);
        }

        // Only remove targets in the archive bucket. Cache entries may contain unexpected links
        // to paths outside the cache.
        let archive_root = fs_err::canonicalize(&self.root)?.join(CacheBucket::Archive.to_str());

        // Remove any archives that are no longer referenced.
        for (target, references) in references {
            if target.starts_with(&archive_root) && references.iter().all(|path| !path.exists()) {
                debug!("Removing dangling cache entry: {}", target.display());
                summary += self.remove_path(target)?;
            }
        }

        Ok(summary)
    }

    /// Remove metadata for archives that no longer exist.
    pub fn prune_archive_metadata(&self) -> Result<Removal, io::Error> {
        let metadata = self.bucket(CacheBucket::ArchiveMetadata);
        if metadata.is_symlink() {
            return Ok(self.removal());
        }

        let mut summary = self.removal();
        let archives = self.bucket(CacheBucket::Archive);
        for path in uv_fs::files(metadata)? {
            if let Some(id) = path.file_name()
                && !archives.join(id).try_exists()?
            {
                summary += self.remove_path(path)?;
            }
        }
        Ok(summary)
    }

    /// Remove file objects with no hardlinks outside the files bucket.
    ///
    /// Archives refer to these objects via hardlinks, independently of the installation link mode.
    /// Installed copies and reflinks remain valid when the cached file is removed, so they do not
    /// need to keep the file object alive.
    pub fn prune_archive_files(&self) -> Result<Removal, io::Error> {
        let root = self.bucket(CacheBucket::Files);
        if !root.exists() {
            return Ok(self.removal());
        }

        let mut summary = self.removal();
        let mut directories = Vec::new();
        let mut entries = walkdir::WalkDir::new(&root).min_depth(1).into_iter();
        while let Some(entry) = entries.next() {
            let entry = entry?;
            if entry.file_type().is_file() {
                match uv_fs::hardlink_count(entry.path()) {
                    Ok(1) => summary += self.remove_path(entry.path())?,
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            } else if entry.file_type().is_dir() {
                if let Some(files) = uv_fs::files_with_one_hardlink(entry.path())? {
                    entries.skip_current_dir();
                    for file in files {
                        summary += self.remove_path(file)?;
                    }
                }
                directories.push(entry.into_path());
            }
        }
        // The walk visits parents first so the bulk path can skip their contents.
        // Remove directories in reverse order so children are removed before parents.
        for directory in directories.into_iter().rev() {
            match fs_err::remove_dir(directory) {
                Ok(()) => {
                    summary.num_dirs += 1;
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
                    ) => {}
                Err(err) => return Err(err),
            }
        }

        Ok(summary)
    }

    /// Prune dangling cache entries and cached environments.
    pub fn prune(&self, ci: bool) -> Result<Removal, io::Error> {
        let mut summary = self.removal();

        // First, remove any top-level directories that are unused. These typically represent
        // outdated cache buckets (e.g., `wheels-v0`, when latest is `wheels-v1`).
        for entry in fs_err::read_dir(&self.root)? {
            let entry = entry?;
            let metadata = entry.metadata()?;

            if entry.file_name() == "CACHEDIR.TAG"
                || entry.file_name() == ".gitignore"
                || entry.file_name() == ".git"
                || entry.file_name() == ".lock"
            {
                continue;
            }

            if metadata.is_dir() {
                // If the directory is not a cache bucket, remove it.
                if CacheBucket::iter().all(|bucket| entry.file_name() != bucket.to_str()) {
                    let path = entry.path();
                    debug!("Removing dangling cache bucket: {}", path.display());
                    summary += self.remove_path(path)?;
                }
            } else {
                // If the file is not a marker file, remove it.
                let path = entry.path();
                debug!("Removing dangling cache bucket: {}", path.display());
                summary += self.remove_path(path)?;
            }
        }

        // Second, remove all cached environments. Centralized project environments can be
        // referenced by `.venv` links, but are recreated when next needed.
        match fs_err::read_dir(self.bucket(CacheBucket::Environments)) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();
                    debug!("Removing cached environment: {}", path.display());
                    summary += self.remove_path(path)?;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }

        // Third, remove all temporary build environments.
        match fs_err::read_dir(self.bucket(CacheBucket::Builds)) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();
                    debug!("Removing temporary build environment: {}", path.display());
                    summary += self.remove_path(path)?;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }

        // Fourth, if enabled, remove all unzipped wheels, leaving only the wheel archives.
        if ci {
            // Remove the entire pre-built wheel cache, since every entry is an unzipped wheel.
            match fs_err::read_dir(self.bucket(CacheBucket::Wheels)) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry?;
                        let path = entry.path();
                        if path.is_dir() {
                            debug!("Removing unzipped wheel entry: {}", path.display());
                            summary += self.remove_path(path)?;
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                Err(err) => return Err(err),
            }

            let source_distributions = self.bucket(CacheBucket::SourceDistributions);
            if source_distributions.try_exists()? {
                for entry in walkdir::WalkDir::new(source_distributions) {
                    let entry = entry?;

                    // If the directory contains a `metadata.msgpack`, then it's a built wheel revision.
                    if !entry.file_type().is_dir() {
                        continue;
                    }

                    if !entry.path().join("metadata.msgpack").exists() {
                        continue;
                    }

                    // Remove everything except the built wheel archive and the metadata.
                    for entry in fs_err::read_dir(entry.path())? {
                        let entry = entry?;
                        let path = entry.path();

                        // Retain the resolved metadata (`metadata.msgpack`).
                        if path
                            .file_name()
                            .is_some_and(|file_name| file_name == "metadata.msgpack")
                        {
                            continue;
                        }

                        // Visit nested build settings shards separately so their metadata survives.
                        if entry.file_name() != "src"
                            && entry.file_type()?.is_dir()
                            && path.join("metadata.msgpack").exists()
                        {
                            continue;
                        }

                        // Retain any built wheel archives.
                        if path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
                        {
                            continue;
                        }

                        debug!("Removing unzipped built wheel entry: {}", path.display());
                        summary += self.remove_path(path)?;
                    }
                }
            }
        }

        // Fifth, remove any unused archives (by searching for archives that are not symlinked).
        let references = self.find_archive_references()?;

        match fs_err::read_dir(self.bucket(CacheBucket::Archive)) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();
                    let target = fs_err::canonicalize(&path)?;
                    if !references.contains_key(&target) {
                        debug!("Removing dangling cache archive: {}", path.display());
                        summary += self.remove_path(path)?;
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }

        summary += self.prune_archive_metadata()?;
        summary += if ci {
            // The wheels we keep in CI live in the source distribution cache. Removing
            // the shared files leaves the hardlinks in installed environments intact.
            self.remove_path(self.bucket(CacheBucket::Files))
        } else {
            self.prune_archive_files()
        }?;

        Ok(summary)
    }

    /// Remove a cache path using the cache's configured storage accounting.
    pub fn remove_path(&self, path: impl AsRef<Path>) -> io::Result<Removal> {
        Remover::default()
            .with_removal_accounting(self.removal_accounting)
            .rm_rf(path, false)
    }
}

    /// Measure a cache path using the cache's configured storage accounting.
    fn measure_path(&self, path: impl AsRef<Path>) -> io::Result<Removal> {
        Remover::default()
            .with_removal_accounting(self.removal_accounting)
            .measure(path)
    }
}

impl Cache {
    /// Find all references to entries in the archive bucket.
    ///
    /// Archive entries are often referenced by symlinks in other cache buckets. This method
    /// searches for all such references.
    ///
    /// Returns a map from archive path to paths that reference it.
    fn find_archive_references(&self) -> Result<FxHashMap<PathBuf, Vec<PathBuf>>, io::Error> {
        let mut references = FxHashMap::<PathBuf, Vec<PathBuf>>::default();
        for bucket in [CacheBucket::SourceDistributions, CacheBucket::Wheels] {
            let bucket_path = self.bucket(bucket);
            if bucket_path.is_dir() {
                let walker = walkdir::WalkDir::new(&bucket_path).into_iter();
                for entry in walker.filter_entry(|entry| {
                    !(
                        // As an optimization, ignore any `.lock`, `.whl`, `.msgpack`, `.rev`, or
                        // `.http` files, along with the `src` directory, which represents the
                        // unpacked source distribution.
                        entry.file_name() == "src"
                            || entry.file_name() == ".lock"
                            || entry.file_name() == ".gitignore"
                            || entry.path().extension().is_some_and(|ext| {
                                ext.eq_ignore_ascii_case("lock")
                                    || ext.eq_ignore_ascii_case("whl")
                                    || ext.eq_ignore_ascii_case("http")
                                    || ext.eq_ignore_ascii_case("rev")
                                    || ext.eq_ignore_ascii_case("msgpack")
                            })
                    )
                }) {
                    let entry = entry?;

                    // On Unix, archive references use symlinks.
                    if cfg!(unix) {
                        if !entry.file_type().is_symlink() {
                            continue;
                        }
                    }

                    // On Windows, archive references are files containing structured data.
                    if cfg!(windows) {
                        if !entry.file_type().is_file() {
                            continue;
                        }
                    }

                    if let Ok(target) = self.resolve_link(entry.path()) {
                        references
                            .entry(target)
                            .or_default()
                            .push(entry.path().to_path_buf());
                    }
                }
            }
        }
        Ok(references)
    }

    /// Create a link to a directory in the archive bucket.
    ///
    /// On Windows, we write structured data ([`Link`]) to a file containing the archive ID and
    /// version. On Unix, we create a symlink to the target directory.
    #[cfg(windows)]
    #[expect(clippy::unused_self)]
    fn create_link(&self, id: &ArchiveId, dst: impl AsRef<Path>) -> io::Result<()> {
        uv_fs::write_new_or_replace(dst, Link::new(id.clone()).to_string())
    }

    /// Resolve an archive link, returning the fully-resolved path.
    ///
    /// Returns an error if the link target does not exist.
    #[cfg(windows)]
    pub fn resolve_link(&self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
        // Deserialize the link.
        let contents = fs_err::read_to_string(path.as_ref())?;
        let link = Link::from_str(&contents)?;

        // Ignore stale links.
        if link.version != ARCHIVE_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The link target does not exist.",
            ));
        }

        // Reconstruct the path.
        let path = self.archive(&link.id);
        path.canonicalize()
    }

    /// Create a link to a directory in the archive bucket.
    ///
    /// On Windows, we write structured data ([`Link`]) to a file containing the archive ID and
    /// version. On Unix, we create a symlink to the target directory.
    #[cfg(unix)]
    fn create_link(&self, id: &ArchiveId, dst: impl AsRef<Path>) -> io::Result<()> {
        let dst = dst.as_ref();
        let dst_parent = dst.parent().expect("Cache entry to have parent");
        // Construct the relative link target.
        let src = uv_fs::relative_to(self.archive(id), dst_parent)?;

        uv_fs::replace_symlink(&src, dst)
    }

    /// Resolve an archive link, returning the fully-resolved path.
    ///
    /// Returns an error if the link target does not exist.
    #[cfg(unix)]
    pub fn resolve_link(&self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
        path.as_ref().canonicalize()
    }
}

/// An archive (unzipped wheel) that exists in the local cache.
#[derive(Debug, Clone)]
#[allow(unused)]
struct Link {
    /// The unique ID of the entry in the archive bucket.
    id: ArchiveId,
    /// The version of the archive bucket.
    version: u8,
}

#[allow(unused)]
impl Link {
    /// Create a new [`Archive`] with the given ID and hashes.
    fn new(id: ArchiveId) -> Self {
        Self {
            id,
            version: ARCHIVE_VERSION,
        }
    }
}

impl Display for Link {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "archive-v{}/{}", self.version, self.id)
    }
}

impl FromStr for Link {
    type Err = io::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(2, '/');
        let version = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing version"))?;
        let id = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing ID"))?;

        // Parse the archive version from `archive-v{version}/{id}`.
        let version = version
            .strip_prefix("archive-v")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing version prefix"))?;
        let version = u8::from_str(version).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse version: {err}"),
            )
        })?;

        // Parse the ID from `archive-v{version}/{id}`.
        let id = ArchiveId::from_str(id).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse ID: {err}"),
            )
        })?;

        Ok(Self { id, version })
    }
}

pub trait CleanReporter: Send + Sync {
    /// Called after one file or directory is removed.
    fn on_clean(&self);

    /// Called after all files and directories are removed.
    fn on_complete(&self);
}

/// The different kinds of data in the cache are stored in different bucket, which in our case
/// are subdirectories of the cache root.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum CacheBucket {
    /// Wheels (excluding built wheels), alongside their metadata and cache policy.
    ///
    /// There are three kinds from cache entries: Wheel metadata and policy as `MsgPack` files, the
    /// wheels themselves, and the unzipped wheel archives. If a wheel file is over an in-memory
    /// size threshold, we first download the zip file into the cache, then unzip it into a
    /// directory with the same name (exclusive of the `.whl` extension).
    ///
    /// Cache structure:
    ///  * `wheel-metadata-v0/pypi/foo/{foo-1.0.0-py3-none-any.msgpack, foo-1.0.0-py3-none-any.whl}`
    ///  * `wheel-metadata-v0/<digest(index-url)>/foo/{foo-1.0.0-py3-none-any.msgpack, foo-1.0.0-py3-none-any.whl}`
    ///  * `wheel-metadata-v0/url/<digest(url)>/foo/{foo-1.0.0-py3-none-any.msgpack, foo-1.0.0-py3-none-any.whl}`
    ///
    /// See `uv_client::RegistryClient::wheel_metadata` for information on how wheel metadata
    /// is fetched.
    ///
    /// # Example
    ///
    /// Consider the following `requirements.in`:
    /// ```text
    /// # pypi wheel
    /// pandas
    /// # url wheel
    /// flask @ https://files.pythonhosted.org/packages/36/42/015c23096649b908c809c69388a805a571a3bea44362fe87e33fc3afa01f/flask-3.0.0-py3-none-any.whl
    /// ```
    ///
    /// When we run `pip compile`, it will only fetch and cache the metadata (and cache policy), it
    /// doesn't need the actual wheels yet:
    /// ```text
    /// wheel-v0
    /// ├── pypi
    /// │   ...
    /// │   ├── pandas
    /// │   │   └── pandas-2.1.3-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.msgpack
    /// │   ...
    /// └── url
    ///     └── 4b8be67c801a7ecb
    ///         └── flask
    ///             └── flask-3.0.0-py3-none-any.msgpack
    /// ```
    ///
    /// We get the following `requirement.txt` from `pip compile`:
    ///
    /// ```text
    /// [...]
    /// flask @ https://files.pythonhosted.org/packages/36/42/015c23096649b908c809c69388a805a571a3bea44362fe87e33fc3afa01f/flask-3.0.0-py3-none-any.whl
    /// [...]
    /// pandas==2.1.3
    /// [...]
    /// ```
    ///
    /// If we run `pip sync` on `requirements.txt` on a different machine, it also fetches the
    /// wheels:
    ///
    /// TODO(konstin): This is still wrong, we need to store the cache policy too!
    /// ```text
    /// wheel-v0
    /// ├── pypi
    /// │   ...
    /// │   ├── pandas
    /// │   │   ├── pandas-2.1.3-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.whl
    /// │   │   ├── pandas-2.1.3-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64
    /// │   ...
    /// └── url
    ///     └── 4b8be67c801a7ecb
    ///         └── flask
    ///             └── flask-3.0.0-py3-none-any.whl
    ///                 ├── flask
    ///                 │   └── ...
    ///                 └── flask-3.0.0.dist-info
    ///                     └── ...
    /// ```
    ///
    /// If we run first `pip compile` and then `pip sync` on the same machine, we get both:
    ///
    /// ```text
    /// wheels-v0
    /// ├── pypi
    /// │   ├── ...
    /// │   ├── pandas
    /// │   │   ├── pandas-2.1.3-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.msgpack
    /// │   │   ├── pandas-2.1.3-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.whl
    /// │   │   └── pandas-2.1.3-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64
    /// │   │       ├── pandas
    /// │   │       │   ├── ...
    /// │   │       ├── pandas-2.1.3.dist-info
    /// │   │       │   ├── ...
    /// │   │       └── pandas.libs
    /// │   ├── ...
    /// └── url
    ///     └── 4b8be67c801a7ecb
    ///         └── flask
    ///             ├── flask-3.0.0-py3-none-any.msgpack
    ///             ├── flask-3.0.0-py3-none-any.msgpack
    ///             └── flask-3.0.0-py3-none-any
    ///                 ├── flask
    ///                 │   └── ...
    ///                 └── flask-3.0.0.dist-info
    ///                     └── ...
    Wheels,
    /// Source distributions, wheels built from source distributions, their extracted metadata, and the
    /// cache policy of the source distribution.
    ///
    /// The structure is similar of that of the `Wheel` bucket, except we have an additional layer
    /// for the source distribution filename and the metadata is at the source distribution-level,
    /// not at the wheel level.
    ///
    /// TODO(konstin): The cache policy should be on the source distribution level, the metadata we
    /// can put next to the wheels as in the `Wheels` bucket.
    ///
    /// The unzipped source distribution is stored in a directory matching the source distribution
    /// archive name.
    ///
    /// Source distributions are built into zipped wheel files (as PEP 517 specifies) and unzipped
    /// lazily before installing. So when resolving, we only build the wheel and store the archive
    /// file in the cache, when installing, we unpack it under the same name (exclusive of the
    /// `.whl` extension). You may find a mix of wheel archive zip files and unzipped wheel
    /// directories in the cache.
    ///
    /// Cache structure:
    ///  * `built-wheels-v0/pypi/foo/34a17436ed1e9669/{manifest.msgpack, metadata.msgpack, foo-1.0.0.zip, foo-1.0.0-py3-none-any.whl, ...other wheels}`
    ///  * `built-wheels-v0/<digest(index-url)>/foo/foo-1.0.0.zip/{manifest.msgpack, metadata.msgpack, foo-1.0.0-py3-none-any.whl, ...other wheels}`
    ///  * `built-wheels-v0/url/<digest(url)>/foo/foo-1.0.0.zip/{manifest.msgpack, metadata.msgpack, foo-1.0.0-py3-none-any.whl, ...other wheels}`
    ///  * `built-wheels-v0/git/<digest(url)>/<git sha>/foo/foo-1.0.0.zip/{metadata.msgpack, foo-1.0.0-py3-none-any.whl, ...other wheels}`
    ///
    /// But the url filename does not need to be a valid source dist filename
    /// (<https://github.com/search?q=path%3A**%2Frequirements.txt+master.zip&type=code>),
    /// so it could also be the following and we have to take any string as filename:
    ///  * `built-wheels-v0/url/<sha256(url)>/master.zip/metadata.msgpack`
    ///
    /// # Example
    ///
    /// The following requirements:
    /// ```text
    /// # git source dist
    /// pydantic-extra-types @ git+https://github.com/pydantic/pydantic-extra-types.git
    /// # pypi source dist
    /// django_allauth==0.51.0
    /// # url source dist
    /// werkzeug @ https://files.pythonhosted.org/packages/0d/cc/ff1904eb5eb4b455e442834dabf9427331ac0fa02853bf83db817a7dd53d/werkzeug-3.0.1.tar.gz
    /// ```
    ///
    /// ...may be cached as:
    /// ```text
    /// built-wheels-v4/
    /// ├── git
    /// │   └── 2122faf3e081fb7a
    /// │       └── 7a2d650a4a7b4d04
    /// │           ├── metadata.msgpack
    /// │           └── pydantic_extra_types-2.9.0-py3-none-any.whl
    /// ├── pypi
    /// │   └── django-allauth
    /// │       └── 0.51.0
    /// │           ├── 0gH-_fwv8tdJ7JwwjJsUc
    /// │           │   ├── django-allauth-0.51.0.tar.gz
    /// │           │   │   └── [UNZIPPED CONTENTS]
    /// │           │   ├── django_allauth-0.51.0-py3-none-any.whl
    /// │           │   └── metadata.msgpack
    /// │           └── revision.http
    /// └── url
    ///     └── 6781bd6440ae72c2
    ///         ├── APYY01rbIfpAo_ij9sCY6
    ///         │   ├── metadata.msgpack
    ///         │   ├── werkzeug-3.0.1-py3-none-any.whl
    ///         │   └── werkzeug-3.0.1.tar.gz
    ///         │       └── [UNZIPPED CONTENTS]
    ///         └── revision.http
    /// ```
    ///
    /// Structurally, the `manifest.msgpack` is empty, and only contains the caching information
    /// needed to invalidate the cache. The `metadata.msgpack` contains the metadata of the source
    /// distribution.
    SourceDistributions,
    /// Flat index responses, a format very similar to the simple metadata API.
    ///
    /// Cache structure:
    ///  * `flat-index-v0/index/<digest(flat_index_url)>.msgpack`
    ///
    /// The response is stored as `Vec<File>`.
    FlatIndex,
    /// Git repositories.
    Git,
    /// Information about an interpreter at a path.
    ///
    /// To avoid caching pyenv shims, bash scripts which may redirect to a new python version
    /// without the shim itself changing, we only cache when the path equals `sys.executable`, i.e.
    /// the path we're running is the python executable itself and not a shim.
    ///
    /// Cache structure: `interpreter-v0/<digest(path)>.msgpack`
    ///
    /// # Example
    ///
    /// The contents of each of the `MsgPack` files has a timestamp field in unix time, the [PEP 508]
    /// markers and some information from the `sys`/`sysconfig` modules.
    ///
    /// ```json
    /// {
    ///   "timestamp": 1698047994491,
    ///   "data": {
    ///     "markers": {
    ///       "implementation_name": "cpython",
    ///       "implementation_version": "3.12.0",
    ///       "os_name": "posix",
    ///       "platform_machine": "x86_64",
    ///       "platform_python_implementation": "CPython",
    ///       "platform_release": "6.5.0-13-generic",
    ///       "platform_system": "Linux",
    ///       "platform_version": "#13-Ubuntu SMP PREEMPT_DYNAMIC Fri Nov  3 12:16:05 UTC 2023",
    ///       "python_full_version": "3.12.0",
    ///       "python_version": "3.12",
    ///       "sys_platform": "linux"
    ///     },
    ///     "base_exec_prefix": "/home/ferris/.pyenv/versions/3.12.0",
    ///     "base_prefix": "/home/ferris/.pyenv/versions/3.12.0",
    ///     "sys_executable": "/home/ferris/projects/uv/.venv/bin/python"
    ///   }
    /// }
    /// ```
    ///
    /// [PEP 508]: https://peps.python.org/pep-0508/#environment-markers
    Interpreter,
    /// Index responses through the simple metadata API.
    ///
    /// Cache structure:
    ///  * `simple-v0/pypi/<package_name>.rkyv`
    ///  * `simple-v0/<digest(index_url)>/<package_name>.rkyv`
    ///
    /// The response is parsed into `uv_client::SimpleDetailMetadata` before storage.
    Simple,
    /// A cache of unzipped wheels, stored as directories. This is used internally within the cache.
    /// When other buckets need to store directories, they should persist them to
    /// [`CacheBucket::Archive`], and then symlink them into the appropriate bucket. This ensures
    /// that cache entries can be atomically replaced and removed, as storing directories in the
    /// other buckets directly would make atomic operations impossible.
    Archive,
    /// Optional metadata for extracted wheels, keyed by archive ID.
    ArchiveMetadata,
    /// Content-addressed files that are hardlinked into cached archives.
    Files,
    /// Ephemeral virtual environments used to execute PEP 517 builds and other operations.
    Builds,
    /// Reusable virtual environments for Python tools and projects.
    Environments,
    /// Records of the Python environments that reference entries in the archive bucket.
    ///
    /// Each record is a `MsgPack` file, named for the root of the environment, that holds the
    /// packages installed into the environment. [`Cache::prune_unused`] uses the records to
    /// determine which archive entries are still referenced by an environment.
    ///
    /// Cache structure:
    ///  * `environment-refs-v0/<digest(environment root)>.msgpack`
    EnvironmentRefs,
    /// Cached Python downloads
    Python,
    /// Downloaded tool binaries (e.g., Ruff).
    Binaries,
    /// Cached vulnerability data from [OSV](https://osv.dev/).
    ///
    /// Cache structure:
    ///  * `osv-v1/vulnerability/<vuln_id>.msgpack` — cached full vulnerability records
    Osv,
}

impl CacheBucket {
    fn to_str(self) -> &'static str {
        match self {
            Self::SourceDistributions => "sdists-v11",
            Self::FlatIndex => "flat-index-v7",
            Self::Git => "git-v2",
            Self::Interpreter => "interpreter-v6",
            Self::Simple => "simple-v28",
            Self::Wheels => "wheels-v8",
            // Note that when bumping this, you'll also need to bump
            // `ARCHIVE_VERSION` in `crates/uv-cache/src/lib.rs`.
            Self::Archive => "archive-v0",
            Self::ArchiveMetadata => "archive-metadata-v0",
            Self::Files => "files-v0",
            Self::Builds => "builds-v0",
            Self::Environments => "environments-v2",
            Self::EnvironmentRefs => "environment-refs-v0",
            Self::Python => "python-v1",
            Self::Binaries => "binaries-v0",
            Self::Osv => "osv-v1",
        }
    }

    /// Remove a package from the cache bucket.
    ///
    /// Returns the number of entries removed from the cache.
    fn remove(self, cache: &CacheCleanup, name: &PackageName) -> Result<Removal, io::Error> {
        /// Returns `true` if the [`Path`] represents a built wheel for the given package.
        fn is_match(path: &Path, name: &PackageName) -> bool {
            // The metadata can be in the revision itself or one shard down, if build settings
            // were used.
            let walker = walkdir::WalkDir::new(path)
                .min_depth(1)
                .max_depth(2)
                .into_iter();
            // Unpacked source contents aren't uv cache entries.
            for entry in walker.filter_entry(|entry| entry.file_name() != "src") {
                let Ok(entry) = entry else {
                    continue;
                };
                if entry.file_name() != "metadata.msgpack" {
                    continue;
                }
                let Ok(metadata) = fs_err::read(entry.path()) else {
                    continue;
                };
                let Ok(metadata) = rmp_serde::from_slice::<ResolutionMetadata>(&metadata) else {
                    continue;
                };
                if metadata.name == *name {
                    return true;
                }
            }
            false
        }

        let mut summary = cache.removal();
        match self {
            Self::Wheels => {
                // For `pypi` wheels, we expect a directory per package (indexed by name).
                let root = cache.bucket(self).join(WheelCacheKind::Pypi);
                summary += cache.remove_path(root.join(name.to_string()))?;

                // For alternate indices, we expect a directory for every index (under an `index`
                // subdirectory), followed by a directory per package (indexed by name).
                let root = cache.bucket(self).join(WheelCacheKind::Index);
                for directory in directories(root)? {
                    summary += cache.remove_path(directory.join(name.to_string()))?;
                }

                // For direct URLs, we expect a directory for every URL, followed by a
                // directory per package (indexed by name).
                let root = cache.bucket(self).join(WheelCacheKind::Url);
                for directory in directories(root)? {
                    summary += cache.remove_path(directory.join(name.to_string()))?;
                }
            }
            Self::SourceDistributions => {
                // For `pypi` wheels, we expect a directory per package (indexed by name).
                let root = cache.bucket(self).join(WheelCacheKind::Pypi);
                summary += cache.remove_path(root.join(name.to_string()))?;

                // For alternate indices, we expect a directory for every index (under an `index`
                // subdirectory), followed by a directory per package (indexed by name).
                let root = cache.bucket(self).join(WheelCacheKind::Index);
                for directory in directories(root)? {
                    summary += cache.remove_path(directory.join(name.to_string()))?;
                }

                // For direct URLs, we expect a directory for every URL, followed by a
                // directory per version. To determine whether the URL is relevant, we need to
                // search for a wheel matching the package name.
                let root = cache.bucket(self).join(WheelCacheKind::Url);
                for url in directories(root)? {
                    if directories(&url)?.any(|version| is_match(&version, name)) {
                        summary += cache.remove_path(url)?;
                    }
                }

                // For local dependencies, we expect a directory for every path, followed by a
                // directory per version. To determine whether the path is relevant, we need to
                // search for a wheel matching the package name.
                let root = cache.bucket(self).join(WheelCacheKind::Path);
                for path in directories(root)? {
                    if directories(&path)?.any(|version| is_match(&version, name)) {
                        summary += cache.remove_path(path)?;
                    }
                }

                // For Git dependencies, we expect a directory for every repository, followed by a
                // directory for every SHA. To determine whether the SHA is relevant, we need to
                // search for a wheel matching the package name.
                let root = cache.bucket(self).join(WheelCacheKind::Git);
                for repository in directories(root)? {
                    for sha in directories(repository)? {
                        if is_match(&sha, name) {
                            summary += cache.remove_path(sha)?;
                        }
                    }
                }
            }
            Self::Simple => {
                // For `pypi` wheels, we expect a rkyv file per package, indexed by name.
                let root = cache.bucket(self).join(WheelCacheKind::Pypi);
                summary += cache.remove_path(root.join(format!("{name}.rkyv")))?;

                // For alternate indices, we expect a directory for every index (under an `index`
                // subdirectory), followed by a directory per package (indexed by name).
                let root = cache.bucket(self).join(WheelCacheKind::Index);
                for directory in directories(root)? {
                    summary += cache.remove_path(directory.join(format!("{name}.rkyv")))?;
                }
            }
            Self::FlatIndex => {
                // We can't know if the flat index includes a package, so we just remove the entire
                // cache entry.
                let root = cache.bucket(self);
                summary += cache.remove_path(root)?;
            }
            Self::Git
            | Self::Interpreter
            | Self::Archive
            | Self::ArchiveMetadata
            | Self::Files
            | Self::Builds
            | Self::Environments
            | Self::EnvironmentRefs
            | Self::Python
            | Self::Binaries
            | Self::Osv => {
                // Nothing to do.
            }
        }
        Ok(summary)
    }

    /// Return an iterator over all cache buckets.
    pub fn iter() -> impl Iterator<Item = Self> {
        [
            Self::Wheels,
            Self::SourceDistributions,
            Self::FlatIndex,
            Self::Git,
            Self::Interpreter,
            Self::Simple,
            Self::Archive,
            Self::ArchiveMetadata,
            Self::Files,
            Self::Builds,
            Self::Environments,
            Self::EnvironmentRefs,
            Self::Python,
            Self::Binaries,
            Self::Osv,
        ]
        .iter()
        .copied()
    }
}

impl Display for CacheBucket {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.to_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// The cache entry is fresh according to the [`Refresh`] policy.
    Fresh,
    /// The cache entry is stale according to the [`Refresh`] policy.
    Stale,
    /// The cache entry does not exist.
    Missing,
}

impl Freshness {
    pub const fn is_fresh(self) -> bool {
        matches!(self, Self::Fresh)
    }
}

/// A refresh policy for cache entries.
#[derive(Debug, Clone)]
pub enum Refresh {
    /// Don't refresh any entries.
    None(Timestamp),
    /// Refresh entries linked to the given packages, if created before the given timestamp.
    Packages(Vec<PackageName>, Vec<Box<Path>>, Timestamp),
    /// Refresh all entries created before the given timestamp.
    All(Timestamp),
}

impl Refresh {
    /// Determine the refresh strategy to use based on the command-line arguments.
    pub fn from_args(refresh: Option<bool>, refresh_package: Vec<PackageName>) -> Self {
        let timestamp = Timestamp::now();
        match refresh {
            Some(true) => Self::All(timestamp),
            Some(false) => Self::None(timestamp),
            None => {
                if refresh_package.is_empty() {
                    Self::None(timestamp)
                } else {
                    Self::Packages(refresh_package, vec![], timestamp)
                }
            }
        }
    }

    /// Combine two [`Refresh`] policies, taking the "max" of the two policies.
    #[must_use]
    pub fn combine(self, other: Self) -> Self {
        match (self, other) {
            // If the policy is `None`, return the existing refresh policy.
            // Take the `max` of the two timestamps.
            (Self::None(t1), Self::None(t2)) => Self::None(t1.max(t2)),
            (Self::None(t1), Self::All(t2)) => Self::All(t1.max(t2)),
            (Self::None(t1), Self::Packages(packages, paths, t2)) => {
                Self::Packages(packages, paths, t1.max(t2))
            }

            // If the policy is `All`, refresh all packages.
            (Self::All(t1), Self::None(t2) | Self::All(t2) | Self::Packages(.., t2)) => {
                Self::All(t1.max(t2))
            }

            // If the policy is `Packages`, take the "max" of the two policies.
            (Self::Packages(packages, paths, t1), Self::None(t2)) => {
                Self::Packages(packages, paths, t1.max(t2))
            }
            (Self::Packages(.., t1), Self::All(t2)) => Self::All(t1.max(t2)),
            (Self::Packages(packages1, paths1, t1), Self::Packages(packages2, paths2, t2)) => {
                Self::Packages(
                    packages1.into_iter().chain(packages2).collect(),
                    paths1.into_iter().chain(paths2).collect(),
                    t1.max(t2),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use crate::ArchiveId;

    #[cfg(unix)]
    use super::CacheBucket;
    use super::{Cache, Link};

    #[test]
    fn test_link_round_trip() {
        let id = ArchiveId::new();
        let link = Link::new(id);
        let s = link.to_string();
        let parsed = Link::from_str(&s).unwrap();
        assert_eq!(link.id, parsed.id);
        assert_eq!(link.version, parsed.version);
    }

    #[test]
    fn test_replace_archive_link() {
        let cache = Cache::temp().unwrap();
        let link = cache.root().join("link");
        for id in [ArchiveId::new(), ArchiveId::new()] {
            let archive = cache.archive(&id);
            fs_err::create_dir_all(&archive).unwrap();
            cache.create_link(&id, &link).unwrap();
            assert_eq!(
                cache.resolve_link(&link).unwrap(),
                archive.canonicalize().unwrap()
            );
        }
    }

    #[test]
    fn test_link_deserialize() {
        assert!(Link::from_str("archive-v0/foo").is_ok());
        assert!(Link::from_str("archive/foo").is_err());
        assert!(Link::from_str("v1/foo").is_err());
        assert!(Link::from_str("archive-v0/").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn prune_does_not_follow_environment_symlinks() {
        let cache = Cache::temp().unwrap();
        let victim_root = tempfile::tempdir().unwrap();
        let environments = cache.bucket(CacheBucket::Environments);
        let victim_dir = victim_root.path().join("victim-dir");

        fs_err::create_dir_all(&environments).unwrap();
        fs_err::create_dir_all(&victim_dir).unwrap();
        fs_err::write(victim_dir.join("payload.txt"), "payload").unwrap();
        fs_err::os::unix::fs::symlink(&victim_dir, environments.join("escape")).unwrap();

        let cache = cache.into_cleanup(false).unwrap();
        let summary = cache.prune(false).unwrap();

        assert_eq!(summary.num_files, 1);
        assert_eq!(summary.num_dirs, 0);
        assert!(victim_dir.is_dir());
        assert!(victim_dir.join("payload.txt").is_file());
        assert!(fs_err::symlink_metadata(environments.join("escape")).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn prune_ci_does_not_follow_wheel_symlinks() {
        let cache = Cache::temp().unwrap();
        let victim_root = tempfile::tempdir().unwrap();
        let wheels = cache.bucket(CacheBucket::Wheels);
        let source_distributions = cache.bucket(CacheBucket::SourceDistributions);
        let victim_dir = victim_root.path().join("victim-dir");
        let symlink = wheels.join("escape");

        fs_err::create_dir_all(&wheels).unwrap();
        fs_err::create_dir_all(&source_distributions).unwrap();
        fs_err::create_dir_all(&victim_dir).unwrap();
        fs_err::write(victim_dir.join("payload.txt"), "payload").unwrap();
        fs_err::os::unix::fs::symlink(&victim_dir, &symlink).unwrap();

        let cache = cache.into_cleanup(false).unwrap();
        let summary = cache.prune(true).unwrap();

        assert_eq!(summary.num_files, 1);
        assert_eq!(summary.num_dirs, 0);
        assert!(victim_dir.is_dir());
        assert!(victim_dir.join("payload.txt").is_file());
        assert!(fs_err::symlink_metadata(symlink).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn prune_does_not_follow_archive_symlinks() {
        let cache = Cache::temp().unwrap();
        let victim_root = tempfile::tempdir().unwrap();
        let archives = cache.bucket(CacheBucket::Archive);
        let victim_dir = victim_root.path().join("victim-dir");
        let symlink = archives.join("escape");

        fs_err::create_dir_all(&archives).unwrap();
        fs_err::create_dir_all(&victim_dir).unwrap();
        fs_err::write(victim_dir.join("payload.txt"), "payload").unwrap();
        fs_err::os::unix::fs::symlink(&victim_dir, &symlink).unwrap();

        let cache = cache.into_cleanup(false).unwrap();
        let summary = cache.prune(false).unwrap();

        assert_eq!(summary.num_files, 1);
        assert_eq!(summary.num_dirs, 0);
        assert!(victim_dir.is_dir());
        assert!(victim_dir.join("payload.txt").is_file());
        assert!(fs_err::symlink_metadata(symlink).is_err());
    }
    #[test]
    #[cfg(unix)]
    fn prune_unused_keeps_referenced_entries() {
        use super::{Cache, CacheBucket};

        let cache_root = tempfile::tempdir().unwrap();
        let environment_root = tempfile::tempdir().unwrap();
        let cache = Cache::from_path(cache_root.path());

        // An environment that installed `foo 1.0.0`.
        let site_packages = environment_root.path().join("site-packages");
        fs_err::create_dir_all(site_packages.join("foo-1.0.0.dist-info")).unwrap();
        cache
            .track_environment(environment_root.path(), &[site_packages])
            .unwrap();

        // Two cached wheels: one installed into the environment, and one that isn't.
        let referenced = cache.bucket(CacheBucket::Archive).join("referenced");
        let unreferenced = cache.bucket(CacheBucket::Archive).join("unreferenced");
        fs_err::create_dir_all(&referenced).unwrap();
        fs_err::create_dir_all(&unreferenced).unwrap();
        let wheels = cache.bucket(CacheBucket::Wheels).join("pypi").join("foo");
        fs_err::create_dir_all(&wheels).unwrap();
        fs_err::os::unix::fs::symlink(&referenced, wheels.join("1.0.0-py3-none-any")).unwrap();
        fs_err::os::unix::fs::symlink(&unreferenced, wheels.join("2.0.0-py3-none-any")).unwrap();

        let summary = cache.prune_unused(&[], false).unwrap();

        assert_eq!(summary.num_files, 1);
        assert_eq!(summary.num_dirs, 1);
        assert!(referenced.is_dir());
        assert!(fs_err::symlink_metadata(&unreferenced).is_err());
        assert!(fs_err::symlink_metadata(wheels.join("1.0.0-py3-none-any")).is_ok());
        assert!(fs_err::symlink_metadata(wheels.join("2.0.0-py3-none-any")).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn prune_unused_removes_entries_without_an_environment() {
        use super::{Cache, CacheBucket};

        let cache_root = tempfile::tempdir().unwrap();
        let cache = Cache::from_path(cache_root.path());

        // A cached wheel that no environment references.
        let archive = cache.bucket(CacheBucket::Archive).join("archive");
        fs_err::create_dir_all(&archive).unwrap();
        let wheels = cache.bucket(CacheBucket::Wheels).join("pypi").join("foo");
        fs_err::create_dir_all(&wheels).unwrap();
        let reference = wheels.join("1.0.0-py3-none-any");
        fs_err::os::unix::fs::symlink(&archive, &reference).unwrap();
        fs_err::write(wheels.join("1.0.0-py3-none-any.msgpack"), "metadata").unwrap();

        // Without a recorded environment, every entry is considered to be unused.
        let summary = cache.prune_unused(&[], false).unwrap();

        assert_eq!(summary.num_files, 0);
        assert_eq!(summary.num_dirs, 0);
        assert!(archive.is_dir());
        assert!(reference.is_symlink());

        // An environment that installed a different version of `foo`.
        let environment_root = tempfile::tempdir().unwrap();
        let site_packages = environment_root.path().join("site-packages");
        fs_err::create_dir_all(site_packages.join("foo-2.0.0.dist-info")).unwrap();
        cache
            .track_environment(environment_root.path(), &[site_packages])
            .unwrap();

        let summary = cache.prune_unused(&[], false).unwrap();

        assert_eq!(summary.num_files, 2);
        assert_eq!(summary.num_dirs, 1);
        assert!(fs_err::symlink_metadata(&archive).is_err());
        assert!(fs_err::symlink_metadata(&reference).is_err());
        assert!(fs_err::symlink_metadata(wheels.join("1.0.0-py3-none-any.msgpack")).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn prune_unused_overwrites_environment_records() {
        use super::{Cache, CacheBucket};

        let cache_root = tempfile::tempdir().unwrap();
        let environment_root = tempfile::tempdir().unwrap();
        let cache = Cache::from_path(cache_root.path());

        let first = environment_root.path().join("first").join("site-packages");
        fs_err::create_dir_all(first.join("foo-1.0.0.dist-info")).unwrap();
        cache
            .track_environment(environment_root.path(), &[first])
            .unwrap();

        let second = environment_root.path().join("second").join("site-packages");
        fs_err::create_dir_all(second.join("foo-2.0.0.dist-info")).unwrap();
        cache
            .track_environment(environment_root.path(), &[second])
            .unwrap();

        // The record is replaced, rather than appended to.
        assert_eq!(
            fs_err::read_dir(cache.bucket(CacheBucket::EnvironmentRefs))
                .unwrap()
                .count(),
            1
        );

        let archive = cache.bucket(CacheBucket::Archive).join("archive");
        fs_err::create_dir_all(&archive).unwrap();
        let wheels = cache.bucket(CacheBucket::Wheels).join("pypi").join("foo");
        fs_err::create_dir_all(&wheels).unwrap();
        fs_err::os::unix::fs::symlink(&archive, wheels.join("1.0.0-py3-none-any")).unwrap();

        // Only the packages in the latest record are kept.
        let summary = cache.prune_unused(&[], false).unwrap();

        assert_eq!(summary.num_dirs, 1);
        assert!(fs_err::symlink_metadata(&archive).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn prune_unused_removes_stale_environment_records() {
        use super::{Cache, CacheBucket};

        let cache_root = tempfile::tempdir().unwrap();
        let environment_root = tempfile::tempdir().unwrap();
        let cache = Cache::from_path(cache_root.path());

        let site_packages = environment_root.path().join("site-packages");
        fs_err::create_dir_all(&site_packages).unwrap();
        cache
            .track_environment(environment_root.path(), &[site_packages])
            .unwrap();

        // The environment is removed after it was recorded.
        fs_err::remove_dir_all(environment_root.path()).unwrap();

        let summary = cache.prune_unused(&[], false).unwrap();

        assert_eq!(summary.num_files, 1);
        assert_eq!(summary.num_dirs, 0);
        assert_eq!(
            fs_err::read_dir(cache.bucket(CacheBucket::EnvironmentRefs))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    #[cfg(unix)]
    fn prune_unused_removes_source_distribution_entries() {
        use super::{Cache, CacheBucket};

        let cache_root = tempfile::tempdir().unwrap();
        let environment_root = tempfile::tempdir().unwrap();
        let cache = Cache::from_path(cache_root.path());

        let site_packages = environment_root.path().join("site-packages");
        fs_err::create_dir_all(site_packages.join("bar-1.0.0.dist-info")).unwrap();
        cache
            .track_environment(environment_root.path(), &[site_packages])
            .unwrap();

        // A cached source distribution, along with the policy of the revision.
        let archive = cache.bucket(CacheBucket::Archive).join("archive");
        fs_err::create_dir_all(&archive).unwrap();
        let revision = cache
            .bucket(CacheBucket::SourceDistributions)
            .join("pypi")
            .join("foo")
            .join("1.0.0")
            .join("revision");
        fs_err::create_dir_all(&revision).unwrap();
        fs_err::os::unix::fs::symlink(&archive, revision.join("foo-1.0.0-py3-none-any")).unwrap();
        fs_err::write(revision.with_extension("http"), "policy").unwrap();

        let summary = cache.prune_unused(&[], false).unwrap();

        assert_eq!(summary.num_files, 2);
        assert_eq!(summary.num_dirs, 2);
        assert!(fs_err::symlink_metadata(&revision).is_err());
        assert!(fs_err::symlink_metadata(revision.with_extension("http")).is_err());
        assert!(fs_err::symlink_metadata(&archive).is_err());
    }

    #[test]
    fn prune_unused_rejects_unknown_environment_records() {
        use std::path::PathBuf;

        use super::{Cache, CacheBucket};

        let cache_root = tempfile::tempdir().unwrap();
        let cache = Cache::from_path(cache_root.path());

        // A record written by a different version of uv.
        let records = cache.bucket(CacheBucket::EnvironmentRefs);
        fs_err::create_dir_all(&records).unwrap();
        let record = records.join("0000000000000000.msgpack");
        let contents =
            rmp_serde::to_vec(&(2_u32, PathBuf::from("/environment"), Vec::<PathBuf>::new()))
                .unwrap();
        fs_err::write(&record, contents).unwrap();

        assert!(cache.prune_unused(&[], false).is_err());
    }
}
