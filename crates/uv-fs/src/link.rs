//! Utilities for linking a file or directory with various options and automated fallback (e.g., to
//! copying) when link methods are unsupported.

use std::fs::FileType;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(feature = "rayon")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

use rustc_hash::FxHashMap;
use tracing::debug;
use uv_warnings::warn_user_once;
use walkdir::WalkDir;

/// The method to use when linking.
///
/// Defaults to [`LinkMode::Clone`] on macOS and Linux (which support copy-on-write on
/// APFS and btrfs/xfs/bcachefs respectively), and [`LinkMode::Hardlink`] on other
/// platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(deny_unknown_fields, rename_all = "kebab-case")
)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum LinkMode {
    /// Clone (i.e., copy-on-write) packages from the source into the destination.
    #[cfg_attr(feature = "serde", serde(alias = "reflink"))]
    #[cfg_attr(feature = "clap", value(alias = "reflink"))]
    Clone,
    /// Copy packages from the source into the destination.
    Copy,
    /// Hard link packages from the source into the destination.
    Hardlink,
    /// Symbolically link packages from the source into the destination.
    Symlink,
}

impl Default for LinkMode {
    fn default() -> Self {
        if cfg!(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux"
        )) {
            Self::Clone
        } else {
            Self::Hardlink
        }
    }
}

impl LinkMode {
    /// Returns `true` if the link mode is [`LinkMode::Symlink`].
    pub fn is_symlink(&self) -> bool {
        matches!(self, Self::Symlink)
    }
}

/// Behavior when the destination directory already exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnExistingDirectory {
    /// Fail if the destination directory already exists.
    #[default]
    Fail,
    /// Merge into the existing directory, overwriting files via atomic renames.
    Merge,
}

/// Link a directory tree from `src` to `dst` using the mode in `options`.
///
/// Returns the [`LinkMode`] that was actually used, which may differ from the requested mode if a
/// fallback was needed, e.g., if hard linking was requested but the source and destination are on
/// different filesystems.
pub fn link_dir(src: &Path, dst: &Path, options: &LinkOptions<'_>) -> Result<LinkMode, LinkError> {
    match options.mode {
        LinkMode::Clone => clone_dir(src, dst, options),
        mode => walk_and_link(src, dst, mode, options),
    }
}

/// Link individual files to caller-selected destinations, sharing the fallback
/// strategy across files just as [`link_dir`] does for a directory walk.
pub struct FileLinker {
    state: LinkState,
}

impl FileLinker {
    /// Start with the requested link mode.
    pub fn new(mode: LinkMode) -> Self {
        Self {
            state: LinkState::new(mode),
        }
    }

    /// Link one file, atomically replacing any existing destination, and return
    /// the active link mode. The parent directory must already exist.
    pub fn link(&mut self, src: &Path, dst: &Path) -> Result<LinkMode, LinkError> {
        // A standalone destination can already link to a shared cache entry.
        let options = LinkOptions::new(self.state.mode)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        self.state = crate::retry_file_operation(
            src,
            dst,
            "linking",
            || link_file(src, dst, self.state, &options),
            LinkError::as_io_error,
        )?;
        Ok(self.state.mode)
    }
}

/// Directory-level locks for concurrent copy operations.
///
/// Copying directly to the destination creates a file then writes bytes, so concurrent copies to
/// the same directory can produce corrupted files.
///
/// These locks are used for copies that write directly to their destination. When merging,
/// copies are written to unique temporary files and then published atomically, so they don't
/// require synchronization.
///
/// The intended pattern for usage is to create a [`CopyLocks`] instance then share it across all
/// [`link_dir`] invocations that may conflict via [`LinkOptions::with_copy_locks`].
#[derive(Debug, Default)]
pub struct CopyLocks {
    dir_locks: Mutex<FxHashMap<PathBuf, Arc<Mutex<()>>>>,
}

impl CopyLocks {
    /// Copy a file with directory-level synchronization.
    ///
    /// Acquires a lock on the parent directory before copying to prevent concurrent writes to the
    /// same directory from corrupting files.
    fn synchronized_copy(&self, from: &Path, to: &Path) -> io::Result<()> {
        // Ensure we have a lock for the directory.
        // TODO(zanieb): This unwrap was copied from `uv-install-wheel`; consider propagating the
        // error instead of panicking if `to` has no parent.
        let dir_lock = {
            let mut locks_guard = self.dir_locks.lock().unwrap();
            locks_guard
                .entry(to.parent().unwrap().to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };

        // Acquire a lock on the directory.
        let _dir_guard = dir_lock.lock().unwrap();

        // Copy the file, which will also set its permissions.
        fs_err::copy(from, to)?;

        Ok(())
    }
}

/// How to link a top-level entry and its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkOrder {
    /// Leave the entry and its contents to the caller.
    Skip,
    /// Link the entry on the current thread without splitting its subdirectories.
    Serial,
    /// Allow the entry to be linked alongside other parallel entries.
    Parallel,
    /// Link the entry after the ordinary entries, before [`LinkOrder::Last`].
    Deferred,
    /// Link the entry after all other entries.
    Last,
}

/// How to link an individual file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkAction {
    /// Use the current [`LinkMode`].
    Default,
    /// Copy the file so it can be modified independently of its source.
    Copy,
}

/// Controls traversal and file copying when linking a directory tree.
pub trait LinkPolicy: Sync {
    /// Whether cloning the entire root can bypass the top-level traversal.
    /// Policies that can return [`LinkOrder::Skip`] must visit each entry.
    fn can_clone_root(&self) -> bool {
        false
    }

    /// Choose the order for a top-level entry by its name and file type.
    ///
    /// The order applies to the entire subtree. Nested entries are never classified separately.
    fn order(&self, _name: &Path, _file_type: FileType) -> LinkOrder {
        LinkOrder::Serial
    }

    /// Choose how to link a file given its source path.
    ///
    /// Hardlink and symlink modes call this method for each file, possibly from multiple threads.
    fn action(&self, _path: &Path) -> LinkAction {
        LinkAction::Default
    }
}

struct DefaultLinkPolicy;

impl LinkPolicy for DefaultLinkPolicy {
    fn can_clone_root(&self) -> bool {
        true
    }
}

/// Options for directory link operations.
#[derive(Clone, Copy)]
pub struct LinkOptions<'a> {
    /// The linking strategy to use.
    mode: LinkMode,
    policy: &'a dyn LinkPolicy,
    /// Optional locks for synchronized copying during concurrent operations.
    copy_locks: Option<&'a CopyLocks>,
    /// What to do when the destination directory already exists.
    on_existing_directory: OnExistingDirectory,
}

impl<'a> LinkOptions<'a> {
    /// Create new link options with the given mode.
    pub fn new(mode: LinkMode) -> Self {
        Self {
            mode,
            policy: &DefaultLinkPolicy,
            copy_locks: None,
            on_existing_directory: OnExistingDirectory::default(),
        }
    }

    /// Set the policy for traversal order and mutable copies.
    #[must_use]
    pub fn with_policy(self, policy: &'a dyn LinkPolicy) -> Self {
        Self { policy, ..self }
    }

    /// Set the locks for synchronized copying.
    ///
    /// When provided, copies that write directly to their destination acquire a directory-level
    /// lock before writing. This prevents corruption when multiple installations run concurrently.
    #[must_use]
    pub fn with_copy_locks(self, locks: &'a CopyLocks) -> Self {
        Self {
            copy_locks: Some(locks),
            ..self
        }
    }

    /// Set the behavior when the destination directory already exists.
    #[must_use]
    pub fn with_on_existing_directory(self, on_existing_directory: OnExistingDirectory) -> Self {
        Self {
            on_existing_directory,
            ..self
        }
    }

    /// Copy a file, using synchronized copy if locks are configured.
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        if let Some(copy_locks) = self.copy_locks {
            copy_locks.synchronized_copy(from, to)
        } else {
            fs_err::copy(from, to)?;
            Ok(())
        }
    }
}

/// Whether the current linking strategy has been confirmed to work.
///
/// Some linking strategies (reflink, hardlink, symlink) might not be supported on a given
/// filesystem, but we can't always detect this ahead of time. We try the operation on the
/// first file. If it fails, we switch to the next fallback strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkAttempt {
    /// The strategy has not yet been attempted on any file.
    Initial,
    /// The strategy succeeded for at least one file; continue using it.
    Subsequent,
}

/// Tracks the active linking strategy and whether it has been confirmed to work.
///
/// When the strategy's [`LinkAttempt`] is [`LinkAttempt::Initial`] and the first
/// file operation fails, [`Self::next_mode`] transitions to the next fallback.
/// When merging directories, a symlink can lead to another filesystem. If a
/// later hardlink or reflink crosses devices, we try the next strategy there.
#[derive(Debug, Clone, Copy)]
struct LinkState {
    /// The linking strategy currently in use.
    mode: LinkMode,
    /// Whether the strategy has been confirmed to work.
    attempt: LinkAttempt,
}

impl LinkState {
    /// Create a new state with the given mode, not yet confirmed to work.
    fn new(mode: LinkMode) -> Self {
        Self {
            mode,
            attempt: LinkAttempt::Initial,
        }
    }

    /// Mark the current strategy as confirmed working on this filesystem.
    fn mode_working(self) -> Self {
        Self {
            attempt: LinkAttempt::Subsequent,
            ..self
        }
    }

    /// Whether workers can inherit the current linking strategy.
    #[cfg(feature = "rayon")]
    fn can_split(self) -> bool {
        match self.mode {
            LinkMode::Hardlink => self.attempt == LinkAttempt::Subsequent,
            LinkMode::Copy => true,
            LinkMode::Clone | LinkMode::Symlink => false,
        }
    }

    /// Transition to the next fallback strategy in the chain.
    ///
    /// - [`LinkMode::Clone`] → [`LinkMode::Hardlink`]
    /// - [`LinkMode::Hardlink`] → [`LinkMode::Copy`]
    /// - [`LinkMode::Symlink`] → [`LinkMode::Copy`]
    /// - [`LinkMode::Copy`] → Failure
    fn next_mode(self) -> Self {
        debug_assert!(
            self.mode != LinkMode::Copy,
            "Copy is the terminal fallback strategy and has no next mode"
        );
        Self::new(match self.mode {
            LinkMode::Clone => LinkMode::Hardlink,
            LinkMode::Hardlink | LinkMode::Symlink | LinkMode::Copy => LinkMode::Copy,
        })
    }
}

/// An error encountered while linking a directory tree.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("Link source `{}` is no longer a directory", path.display())]
    SourceNotDirectory { path: PathBuf },
    #[error("Failed to read directory `{}`", path.display())]
    WalkDir {
        path: PathBuf,
        #[source]
        err: walkdir::Error,
    },
    #[error("Failed to copy to `{}`", to.display())]
    Copy {
        to: PathBuf,
        #[source]
        err: io::Error,
    },
    #[error("Failed to create directory `{}`", path.display())]
    CreateDir {
        path: PathBuf,
        #[source]
        err: io::Error,
    },
    #[error("Failed to clone `{}` to `{}`", from.display(), to.display())]
    Reflink {
        from: PathBuf,
        to: PathBuf,
        #[source]
        err: io::Error,
    },
    #[error("Failed to create symlink from `{}` to `{}`", from.display(), to.display())]
    Symlink {
        from: PathBuf,
        to: PathBuf,
        #[source]
        err: io::Error,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl LinkError {
    fn as_io_error(&self) -> Option<&io::Error> {
        match self {
            Self::Io(err)
            | Self::Copy { err, .. }
            | Self::CreateDir { err, .. }
            | Self::Reflink { err, .. }
            | Self::Symlink { err, .. } => Some(err),
            Self::WalkDir { err, .. } => err.io_error(),
            Self::SourceNotDirectory { .. } => None,
        }
    }
}

/// Clone a directory tree using copy-on-write.
///
/// On macOS with APFS, tries to clone the entire directory in a single syscall.
/// On all platforms, falls through to [`walk_and_link`] for per-file linking with
/// automatic fallback.
fn clone_dir(src: &Path, dst: &Path, options: &LinkOptions<'_>) -> Result<LinkMode, LinkError> {
    // On macOS, try to clone the entire directory in one syscall.
    #[cfg(target_os = "macos")]
    {
        let result = if options.policy.can_clone_root() {
            try_clone_dir_recursive(src, dst, options, WalkKind::Root)
        } else {
            // A filtered root has to visit each entry, even on APFS.
            match options.on_existing_directory {
                OnExistingDirectory::Fail => {
                    return walk_and_link(src, dst, LinkMode::Clone, options);
                }
                OnExistingDirectory::Merge => {
                    fs_err::create_dir_all(dst)?;
                    clone_dir_merge(src, dst, options, WalkKind::Root)
                }
            }
        };
        match result {
            Ok(()) => return Ok(LinkMode::Clone),
            Err(e) => {
                debug!(
                    "Failed to clone `{}` to `{}`: {}, falling back to per-file reflink",
                    src.display(),
                    dst.display(),
                    e
                );
            }
        }
    }

    walk_and_link(src, dst, LinkMode::Clone, options)
}

/// Walk a directory tree and link each file using the given starting [`LinkMode`].
///
/// The [`LinkState`] tracks the active strategy and automatically falls back via
/// [`LinkState::next_mode`] as needed.
fn walk_and_link(
    src: &Path,
    dst: &Path,
    mode: LinkMode,
    options: &LinkOptions<'_>,
) -> Result<LinkMode, LinkError> {
    let state = LinkState::new(mode);
    link_entries(src, dst, state, options, WalkKind::Root).map(|state| state.mode)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkKind {
    Root,
    Subtree,
}

/// Link the tree rooted at `src` into `dst` and return the link state for the next entry.
fn link_entries(
    src: &Path,
    dst: &Path,
    mut state: LinkState,
    options: &LinkOptions<'_>,
    kind: WalkKind,
) -> Result<LinkState, LinkError> {
    let root = kind == WalkKind::Root;
    #[cfg(feature = "rayon")]
    let parallel = root
        && options.on_existing_directory == OnExistingDirectory::Merge
        && !options.mode.is_symlink()
        && uv_threads::has_rayon_workers();

    #[cfg(feature = "rayon")]
    let mut pending = Vec::new();
    #[cfg(feature = "rayon")]
    let mut split_directory = false;
    let mut deferred = Vec::new();
    let mut last = Vec::new();
    let mut entries = WalkDir::new(src).follow_root_links(root).into_iter();
    while let Some(entry) = entries
        .next()
        .transpose()
        .map_err(|err| LinkError::WalkDir {
            path: src.to_path_buf(),
            err,
        })?
    {
        let path = entry.path();
        let relative = path.strip_prefix(src).expect("walkdir starts with root");
        let target = dst.join(relative);

        if root && entry.depth() == 1 {
            let order = options.policy.order(relative, entry.file_type());
            #[cfg(feature = "rayon")]
            {
                split_directory = parallel && order == LinkOrder::Parallel;
            }
            let queue = match order {
                LinkOrder::Skip => {
                    if entry.file_type().is_dir() {
                        entries.skip_current_dir();
                    }
                    continue;
                }
                LinkOrder::Serial | LinkOrder::Parallel => None,
                LinkOrder::Deferred => Some(&mut deferred),
                LinkOrder::Last => Some(&mut last),
            };
            if let Some(queue) = queue {
                let file_type = entry.file_type();
                if file_type.is_dir() {
                    entries.skip_current_dir();
                }
                queue.push((entry.into_path(), target, file_type));
                continue;
            }
        }

        if !entry.file_type().is_dir() {
            state = link_file(path, &target, state, options)?;
            continue;
        }

        #[cfg(feature = "rayon")]
        if split_directory || !pending.is_empty() {
            if fs_err::create_dir(&target).is_ok() {
                if split_directory && state.can_split() {
                    pending.push(Subtree {
                        src: entry.into_path(),
                        dst: target,
                    });
                    entries.skip_current_dir();
                }
                continue;
            }
            // An existing directory could alias queued work through a symlink or a
            // case-insensitive name. Finish that work and merge this tree serially.
            state = link_subtrees(&mut pending, state, options)?;
            split_directory = false;
        }
        fs_err::create_dir_all(&target).map_err(|err| LinkError::CreateDir {
            path: target.clone(),
            err,
        })?;
    }

    #[cfg(feature = "rayon")]
    if root {
        state = link_subtrees(&mut pending, state, options)?;
    }
    for (from, to, file_type) in deferred.into_iter().chain(last) {
        state = if file_type.is_dir() {
            link_entries(&from, &to, state, options, WalkKind::Subtree)?
        } else {
            link_file(&from, &to, state, options)?
        };
    }
    Ok(state)
}

/// A source directory and its newly created destination.
#[cfg(feature = "rayon")]
struct Subtree {
    src: PathBuf,
    dst: PathBuf,
}

/// Link the queued subtrees in parallel and wait for all workers to finish.
///
/// Return the first reported error or the updated link state.
#[cfg(feature = "rayon")]
fn link_subtrees(
    pending: &mut Vec<Subtree>,
    state: LinkState,
    options: &LinkOptions<'_>,
) -> Result<LinkState, LinkError> {
    let Some(first) = pending.pop() else {
        return Ok(state);
    };
    let workers = Workers {
        options,
        initial: state,
        error: OnceLock::new(),
        fallback: OnceLock::new(),
    };
    // A single scope lets workers share siblings at any depth without waiting at each level.
    rayon::scope(|scope| workers.link_subtree(scope, first, pending));
    match workers.error.into_inner() {
        Some(err) => Err(err),
        None => Ok(workers.fallback.into_inner().unwrap_or(state)),
    }
}

/// State shared by the workers linking a batch of subtrees.
#[cfg(feature = "rayon")]
struct Workers<'a> {
    options: &'a LinkOptions<'a>,
    initial: LinkState,
    error: OnceLock<LinkError>,
    fallback: OnceLock<LinkState>,
}

#[cfg(feature = "rayon")]
impl Workers<'_> {
    /// Link a subtree, sharing its siblings with other workers.
    fn link_subtree<'scope>(
        &'scope self,
        scope: &rayon::Scope<'scope>,
        mut subtree: Subtree,
        pending: &mut Vec<Subtree>,
    ) {
        while self.error.get().is_none() {
            for sibling in pending.drain(..) {
                scope.spawn(move |scope| self.link_subtree(scope, sibling, &mut Vec::new()));
            }

            let state = self.fallback.get().copied().unwrap_or(self.initial);
            match self.link_children(&subtree, state, pending) {
                Ok(next) if next.mode != state.mode => {
                    let _ = self.fallback.set(next);
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = self.error.set(err);
                    return;
                }
            }
            // Keep one child on this worker and reuse the queue for its children.
            let Some(child) = pending.pop() else {
                return;
            };
            subtree = child;
        }
    }

    /// Link one level of a fresh directory and queue its newly created subdirectories.
    fn link_children(
        &self,
        subtree: &Subtree,
        mut state: LinkState,
        pending: &mut Vec<Subtree>,
    ) -> Result<LinkState, LinkError> {
        let Subtree { src, dst } = subtree;
        // A directory may have been replaced by a symlink while it was queued.
        // Check before calling read_dir, which would follow the symlink.
        if !fs_err::symlink_metadata(src)?.is_dir() {
            return Err(LinkError::SourceNotDirectory { path: src.clone() });
        }
        let mut split = true;
        // WalkDir would open child directories even if we immediately skipped them.
        for entry in fs_err::read_dir(src)? {
            if self.error.get().is_some() {
                break;
            }
            let entry = entry?;
            let from = entry.path();
            let to = dst.join(from.file_name().expect("directory entry has a filename"));
            if !entry.file_type()?.is_dir() {
                state = link_file(&from, &to, state, self.options)?;
            } else if split && fs_err::create_dir(&to).is_ok() {
                pending.push(Subtree { src: from, dst: to });
            } else {
                // The existing directory could alias a queued sibling. Merge in traversal order.
                for Subtree { src, dst } in pending.drain(..) {
                    state = link_entries(&src, &dst, state, self.options, WalkKind::Subtree)?;
                }
                split = false;
                state = link_entries(&from, &to, state, self.options, WalkKind::Subtree)?;
            }
        }
        Ok(state)
    }
}

fn warn_copy_fallback(link: &str) {
    warn_user_once!(
        "Failed to {link} files, falling back to a full copy. This may lead to degraded performance.\n\
         If the cache and target directories are on different filesystems, {link}ing may not be supported.";
        hint: "If this is intentional, set `UV_LINK_MODE=copy` or use `--link-mode=copy` to suppress this warning"
    );
}

/// Dispatch a single file to the appropriate linking strategy based on the current state.
///
/// Returns the (possibly updated) state for the next file. When a strategy fails, it
/// transitions to [`LinkState::next_mode`] and re-dispatches through this function so the
/// fallback chain is followed automatically.
fn link_file(
    path: &Path,
    target: &Path,
    state: LinkState,
    options: &LinkOptions<'_>,
) -> Result<LinkState, LinkError> {
    let mode = match state.mode {
        LinkMode::Hardlink | LinkMode::Symlink => match options.policy.action(path) {
            LinkAction::Default => state.mode,
            LinkAction::Copy => LinkMode::Copy,
        },
        LinkMode::Clone | LinkMode::Copy => state.mode,
    };
    match mode {
        LinkMode::Clone => reflink_file_with_fallback(path, target, state, options),
        LinkMode::Hardlink => hardlink_file_with_fallback(path, target, state, options),
        LinkMode::Symlink => symlink_file_with_fallback(path, target, state, options),
        LinkMode::Copy => {
            copy_file(path, target, options)?;
            Ok(state)
        }
    }
}

/// Reflink a file from `from` to `to`, preserving file permissions.
///
/// On macOS, `clonefile` preserves all file metadata including permissions. On Linux,
/// `ioctl_ficlone` only clones data blocks, so we implement our own reflink that copies
/// permissions via `fchmod` on the open file descriptor, avoiding TOCTOU races.
/// The `rustix` bindings do not expose `ioctl_ficlone` on SPARC.
///
/// See: <https://github.com/astral-sh/uv/issues/18181>
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
))]
fn reflink_with_permissions(from: &Path, to: &Path) -> io::Result<()> {
    use fs_err::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;

    // Open source and read permissions from the file descriptor.
    let src = fs_err::File::open(from)?;
    let mode = src.metadata()?.permissions().mode();

    // Create destination exclusively with the source's permissions.
    let dest = fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(to)?;

    // Clone data blocks from source to destination.
    if let Err(err) = rustix::fs::ioctl_ficlone(&dest, &src) {
        // Clean up the destination file on failure.
        let _ = fs_err::remove_file(to);
        return Err(err.into());
    }

    Ok(())
}

/// Reflink a file from `from` to `to`, preserving file permissions.
///
/// On macOS, `clonefile` preserves all file metadata including permissions natively.
/// On SPARC, `reflink-copy` reports that reflinks are unsupported, triggering the hardlink fallback.
#[cfg(not(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
)))]
fn reflink_with_permissions(from: &Path, to: &Path) -> io::Result<()> {
    reflink_copy::reflink(from, to)
}

/// Attempt to reflink a single file, falling back via [`link_file`] on failure.
fn reflink_file_with_fallback(
    path: &Path,
    target: &Path,
    state: LinkState,
    options: &LinkOptions<'_>,
) -> Result<LinkState, LinkError> {
    match state.attempt {
        LinkAttempt::Initial => match reflink_with_permissions(path, target) {
            Ok(()) => Ok(state.mode_working()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if options.on_existing_directory == OnExistingDirectory::Merge {
                    if let Ok(temp_file) = tempfile::Builder::new().make_in(
                        target.parent().expect("Link path must have a parent"),
                        |temp_path| reflink_with_permissions(path, temp_path),
                    ) {
                        fs_err::rename(temp_file.path(), target)?;
                        Ok(state.mode_working())
                    } else {
                        debug!(
                            "Failed to reflink `{}` to temp location, falling back",
                            path.display()
                        );
                        link_file(path, target, state.next_mode(), options)
                    }
                } else {
                    Err(LinkError::Reflink {
                        from: path.to_path_buf(),
                        to: target.to_path_buf(),
                        err,
                    })
                }
            }
            Err(err) => {
                debug!(
                    "Failed to reflink `{}` to `{}`: {}, falling back",
                    path.display(),
                    target.display(),
                    err
                );
                link_file(path, target, state.next_mode(), options)
            }
        },
        LinkAttempt::Subsequent => match reflink_with_permissions(path, target) {
            Ok(()) => Ok(state),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if options.on_existing_directory == OnExistingDirectory::Merge {
                    let temp_file = match tempfile::Builder::new().make_in(
                        target.parent().expect("Link path must have a parent"),
                        |temp_path| reflink_with_permissions(path, temp_path),
                    ) {
                        Ok(temp_file) => temp_file,
                        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
                            return link_file(path, target, state.next_mode(), options);
                        }
                        Err(err) => {
                            return Err(LinkError::Reflink {
                                from: path.to_path_buf(),
                                to: target.to_path_buf(),
                                err,
                            });
                        }
                    };
                    fs_err::rename(temp_file.path(), target)?;
                    Ok(state)
                } else {
                    Err(LinkError::Reflink {
                        from: path.to_path_buf(),
                        to: target.to_path_buf(),
                        err,
                    })
                }
            }
            // A symlink in an existing directory can lead to a different filesystem.
            Err(err)
                if err.kind() == io::ErrorKind::CrossesDevices
                    && options.on_existing_directory == OnExistingDirectory::Merge =>
            {
                link_file(path, target, state.next_mode(), options)
            }
            Err(err) => Err(LinkError::Reflink {
                from: path.to_path_buf(),
                to: target.to_path_buf(),
                err,
            }),
        },
    }
}

/// Clone a directory, merging into an existing destination if requested.
#[cfg(target_os = "macos")]
fn try_clone_dir_recursive(
    src: &Path,
    dst: &Path,
    options: &LinkOptions<'_>,
    kind: WalkKind,
) -> Result<(), LinkError> {
    match reflink_copy::reflink(src, dst) {
        Ok(()) => {
            if kind == WalkKind::Root {
                debug!(
                    "Cloned directory `{}` to `{}`",
                    src.display(),
                    dst.display()
                );
            }
            Ok(())
        }
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                && options.on_existing_directory == OnExistingDirectory::Merge =>
        {
            clone_dir_merge(src, dst, options, kind)
        }
        Err(err) => Err(LinkError::Reflink {
            from: src.to_path_buf(),
            to: dst.to_path_buf(),
            err,
        }),
    }
}

/// Clone a directory by merging into an existing destination.
#[cfg(target_os = "macos")]
fn clone_dir_merge(
    src: &Path,
    dst: &Path,
    options: &LinkOptions<'_>,
    kind: WalkKind,
) -> Result<(), LinkError> {
    let mut deferred = Vec::new();
    let mut last = Vec::new();
    for entry in fs_err::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let src_path = entry.path();
        let dst_path = dst.join(&name);

        let file_type = entry.file_type()?;
        if kind == WalkKind::Root {
            match options.policy.order(Path::new(&name), file_type) {
                LinkOrder::Skip => continue,
                LinkOrder::Deferred => {
                    deferred.push((src_path, dst_path, file_type));
                    continue;
                }
                LinkOrder::Last => {
                    last.push((src_path, dst_path, file_type));
                    continue;
                }
                LinkOrder::Serial | LinkOrder::Parallel => {}
            }
        }
        if file_type.is_dir() {
            try_clone_dir_recursive(&src_path, &dst_path, options, WalkKind::Subtree)?;
        } else {
            clone_file(&src_path, &dst_path)?;
        }
    }
    for (from, to, file_type) in deferred.into_iter().chain(last) {
        if file_type.is_dir() {
            try_clone_dir_recursive(&from, &to, options, WalkKind::Subtree)?;
        } else {
            clone_file(&from, &to)?;
        }
    }
    Ok(())
}

/// Clone a file, atomically replacing any existing destination.
#[cfg(target_os = "macos")]
fn clone_file(src: &Path, dst: &Path) -> Result<(), LinkError> {
    let reflink_error = |err| LinkError::Reflink {
        from: src.to_path_buf(),
        to: dst.to_path_buf(),
        err,
    };
    match reflink_copy::reflink(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let parent = dst.parent().expect("Link path must have a parent");
            let temp_file = tempfile::Builder::new()
                .make_in(parent, |temp_path| reflink_copy::reflink(src, temp_path))
                .map_err(reflink_error)?;
            fs_err::rename(temp_file.path(), dst)?;
            Ok(())
        }
        Err(err) => Err(reflink_error(err)),
    }
}

/// Attempt to hard link a single file, falling back via [`link_file`] on failure.
fn hardlink_file_with_fallback(
    path: &Path,
    target: &Path,
    state: LinkState,
    options: &LinkOptions<'_>,
) -> Result<LinkState, LinkError> {
    match state.attempt {
        LinkAttempt::Initial => {
            if let Err(err) = try_hardlink_file(path, target) {
                if err.kind() == io::ErrorKind::AlreadyExists
                    && options.on_existing_directory == OnExistingDirectory::Merge
                {
                    atomic_hardlink_overwrite(path, target, state)
                } else {
                    debug!(
                        "Failed to hard link `{}` to `{}`: {}; falling back to copy",
                        path.display(),
                        target.display(),
                        err
                    );
                    warn_copy_fallback("hardlink");
                    link_file(path, target, state.next_mode(), options)
                }
            } else {
                Ok(state.mode_working())
            }
        }
        LinkAttempt::Subsequent => {
            if let Err(err) = try_hardlink_file(path, target) {
                if err.kind() == io::ErrorKind::AlreadyExists
                    && options.on_existing_directory == OnExistingDirectory::Merge
                {
                    atomic_hardlink_overwrite(path, target, state)
                } else if err.kind() == io::ErrorKind::CrossesDevices
                    && options.on_existing_directory == OnExistingDirectory::Merge
                {
                    warn_copy_fallback("hardlink");
                    link_file(path, target, state.next_mode(), options)
                } else {
                    Err(LinkError::Io(err))
                }
            } else {
                Ok(state)
            }
        }
    }
}

/// Attempt to symlink a single file, falling back via [`link_file`] on failure.
fn symlink_file_with_fallback(
    path: &Path,
    target: &Path,
    state: LinkState,
    options: &LinkOptions<'_>,
) -> Result<LinkState, LinkError> {
    // The OS resolves a relative symlink target from the link's parent.
    // Resolve relative sources from the working directory, as for a copy.
    let absolute;
    let path = if path.is_relative() {
        absolute = std::path::absolute(path)?;
        &absolute
    } else {
        path
    };
    match state.attempt {
        LinkAttempt::Initial => {
            if let Err(err) = create_symlink(path, target) {
                if err.kind() == io::ErrorKind::AlreadyExists
                    && options.on_existing_directory == OnExistingDirectory::Merge
                {
                    atomic_symlink_overwrite(path, target, state)
                } else {
                    debug!(
                        "Failed to symlink `{}` to `{}`: {}; falling back to copy",
                        path.display(),
                        target.display(),
                        err
                    );
                    warn_copy_fallback("symlink");
                    link_file(path, target, state.next_mode(), options)
                }
            } else {
                Ok(state.mode_working())
            }
        }
        LinkAttempt::Subsequent => {
            if let Err(err) = create_symlink(path, target) {
                if err.kind() == io::ErrorKind::AlreadyExists
                    && options.on_existing_directory == OnExistingDirectory::Merge
                {
                    atomic_symlink_overwrite(path, target, state)
                } else {
                    Err(LinkError::Symlink {
                        from: path.to_path_buf(),
                        to: target.to_path_buf(),
                        err,
                    })
                }
            } else {
                Ok(state)
            }
        }
    }
}

/// Replace the destination atomically when merging, since it may link to a shared file.
fn copy_file(path: &Path, target: &Path, options: &LinkOptions<'_>) -> Result<(), LinkError> {
    if options.on_existing_directory == OnExistingDirectory::Merge {
        return atomic_copy_overwrite(path, target);
    }

    options
        .copy_file(path, target)
        .map_err(|err| LinkError::Copy {
            to: target.to_path_buf(),
            err,
        })
}

/// Try to create a hard link, handling `TooManyLinks` (EMLINK/`ERROR_TOO_MANY_LINKS`)
/// by copying the source to a fresh inode and retrying.
fn try_hardlink_file(src: &Path, dst: &Path) -> io::Result<()> {
    match fs_err::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::TooManyLinks => {
            debug!(
                "Hit link limit for `{}`, creating a fresh copy",
                src.display()
            );
            let parent = src
                .parent()
                .filter(|parent| !parent.is_empty())
                .unwrap_or(Path::new("."));
            let temp = tempfile::NamedTempFile::new_in(parent)?;
            // This is a benign race. It can effectively lead to the destination being an
            // independent copy.
            fs_err::copy(src, temp.path())?;
            // Linking a copy before renaming avoids the unlikely race where another process could
            // exhaust the fresh inode's links between the rename and our link.
            fs_err::hard_link(temp.path(), dst)?;
            // The destination already links to the copy, even if Windows denies the rename.
            if let Err(err) = fs_err::rename(temp.path(), src) {
                debug!("Failed to replace the source after reaching the hardlink limit: {err}");
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Atomically replace `dst` with a hardlink to `src`. If the link cannot be created,
/// leave `dst` intact and return `false` so the caller can choose a fallback.
pub fn try_hardlink_atomic(src: &Path, dst: &Path) -> io::Result<bool> {
    // Recovering from the link limit would expose a temporary file to concurrent readers
    // of the source directory. Keep the existing destination instead.
    try_hardlink_atomic_with(dst, |path| fs_err::hard_link(src, path))
}

fn try_hardlink_atomic_with(
    dst: &Path,
    hardlink: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<bool> {
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("Missing link parent"))?;
    let Ok(temp_file) = tempfile::Builder::new().make_in(parent, hardlink) else {
        return Ok(false);
    };
    // `persist` resets Windows file attributes, which are shared with the source.
    fs_err::rename(temp_file.path(), dst)?;
    Ok(true)
}

/// Replacing the file that a source symlink resolves to can leave a cycle.
/// A separate destination symlink to the source is safe to replace. Compare
/// canonical paths so distinct hard links to the same file are also allowed.
fn check_link_replacement(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.is_symlink() && !src.is_symlink() {
        return Ok(());
    }
    if src == dst || fs_err::canonicalize(src)? == fs_err::canonicalize(dst)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Cannot replace `{}` with a link to itself", dst.display()),
        ));
    }
    Ok(())
}

/// Atomically overwrite an existing file with a hard link.
fn atomic_hardlink_overwrite(
    src: &Path,
    dst: &Path,
    state: LinkState,
) -> Result<LinkState, LinkError> {
    // On Unix, hard linking a symlink links the symlink itself.
    if src.is_symlink() {
        check_link_replacement(src, dst)?;
    }
    if try_hardlink_atomic_with(dst, |path| try_hardlink_file(src, path))? {
        Ok(state.mode_working())
    } else {
        debug!(
            "Failed to hardlink `{}` to temp location, falling back to copy",
            src.display()
        );
        warn_copy_fallback("hardlink");
        let state = state.next_mode();
        atomic_copy_overwrite(src, dst)?;
        Ok(state)
    }
}

/// Atomically overwrite an existing file with a copy.
fn atomic_copy_overwrite(src: &Path, dst: &Path) -> Result<(), LinkError> {
    crate::copy_atomic_sync(src, dst).map_err(|err| LinkError::Copy {
        to: dst.to_path_buf(),
        err,
    })
}

/// Atomically overwrite an existing file with a symlink.
fn atomic_symlink_overwrite(
    src: &Path,
    dst: &Path,
    state: LinkState,
) -> Result<LinkState, LinkError> {
    check_link_replacement(src, dst)?;
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("Missing link parent"))?;
    if let Ok(temp_file) =
        tempfile::Builder::new().make_in(parent, |temp_path| create_symlink(src, temp_path))
    {
        let result = fs_err::rename(temp_file.path(), dst);
        // TempPath uses `remove_file`, which cannot remove a directory symlink on Windows.
        #[cfg(windows)]
        if result.is_err() {
            let _ = crate::remove_symlink(temp_file.path());
        }
        result?;
        Ok(state.mode_working())
    } else {
        debug!(
            "Failed to symlink `{}` to temp location, falling back to copy",
            src.display()
        );
        warn_copy_fallback("symlink");
        let state = state.next_mode();
        atomic_copy_overwrite(src, dst)?;
        Ok(state)
    }
}

/// Create a symbolic link.
#[cfg(unix)]
fn create_symlink(original: &Path, link: &Path) -> io::Result<()> {
    fs_err::os::unix::fs::symlink(original, link)
}

/// Create a symbolic link.
#[cfg(windows)]
fn create_symlink(original: &Path, link: &Path) -> io::Result<()> {
    if original.is_dir() {
        fs_err::os::windows::fs::symlink_dir(original, link)
    } else {
        fs_err::os::windows::fs::symlink_file(original, link)
    }
}

#[cfg(test)]
#[expect(clippy::print_stderr)]
mod tests {
    use std::assert_matches;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use tempfile::TempDir;
    use test_case::test_case;

    struct CopyRecord;

    impl LinkPolicy for CopyRecord {
        fn action(&self, path: &Path) -> LinkAction {
            if path.ends_with("RECORD") {
                LinkAction::Copy
            } else {
                LinkAction::Default
            }
        }
    }

    #[test_case(LinkMode::Copy; "copy")]
    #[test_case(LinkMode::Hardlink; "hardlink")]
    #[cfg_attr(unix, test_case(LinkMode::Symlink; "symlink"))]
    fn file_linker_replaces_shared_destination(mode: LinkMode) -> Result<(), LinkError> {
        let root = test_tempdir();
        let cached = root.path().join("cached");
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs_err::write(&cached, "original")?;
        fs_err::hard_link(&cached, &target)?;
        fs_err::write(&source, "new")?;

        let mut linker = FileLinker::new(mode);
        assert_eq!(linker.link(&source, &target)?, mode);
        assert_eq!(fs_err::read_to_string(&target)?, "new");
        assert_eq!(fs_err::read_to_string(&cached)?, "original");
        Ok(())
    }

    #[test]
    fn file_linker_keeps_copy_fallback() -> Result<(), LinkError> {
        let Some(alternate) = alt_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_ALT_FS not set");
            return Ok(());
        };
        let root = test_tempdir();
        let source = root.path().join("source");
        let remote = alternate.path().join("remote");
        let local = root.path().join("local");
        fs_err::write(&source, "original")?;

        let mut linker = FileLinker::new(LinkMode::Hardlink);
        assert_eq!(linker.link(&source, &remote)?, LinkMode::Copy);
        // A fresh hardlink attempt would succeed on the source filesystem.
        assert_eq!(linker.link(&source, &local)?, LinkMode::Copy);
        fs_err::write(&source, "changed")?;
        assert_eq!(fs_err::read_to_string(&local)?, "original");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn file_linker_rejects_symlink_to_itself() -> Result<(), LinkError> {
        let root = test_tempdir();
        let source = root.path().join("source");
        fs_err::write(&source, "original")?;

        let mut linker = FileLinker::new(LinkMode::Symlink);
        assert!(linker.link(&source, &source).is_err());

        let alias = root.path().join("alias");
        fs_err::os::unix::fs::symlink(root.path(), &alias)?;
        assert!(linker.link(&source, &alias.join("source")).is_err());
        assert_eq!(fs_err::read_to_string(&source)?, "original");

        // Both a hard link and a symlink to the source can be replaced.
        let target = root.path().join("target");
        fs_err::hard_link(&source, &target)?;
        assert_eq!(linker.link(&source, &target)?, LinkMode::Symlink);
        assert!(target.is_symlink());
        assert_eq!(linker.link(&source, &target)?, LinkMode::Symlink);
        assert_eq!(fs_err::read_to_string(&target)?, "original");
        Ok(())
    }

    #[cfg(unix)]
    #[test_case(LinkMode::Symlink; "symlink")]
    #[test_case(LinkMode::Hardlink; "hardlink")]
    fn file_linker_preserves_source_symlink_target(mode: LinkMode) -> Result<(), LinkError> {
        let root = test_tempdir();
        let payload = root.path().join("payload");
        let alias = root.path().join("alias");
        fs_err::write(&payload, "original")?;
        fs_err::os::unix::fs::symlink(&payload, &alias)?;

        let mut linker = FileLinker::new(mode);
        assert!(linker.link(&alias, &payload).is_err());
        assert_eq!(fs_err::read_to_string(&payload)?, "original");
        assert_eq!(fs_err::read_to_string(&alias)?, "original");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn file_linker_symlinks_relative_source() -> Result<(), LinkError> {
        let root = test_tempdir();
        let source = Path::new("Cargo.toml");
        let target = root.path().join("target");

        let mut linker = FileLinker::new(LinkMode::Symlink);
        assert_eq!(linker.link(source, &target)?, LinkMode::Symlink);
        assert!(target.is_symlink());
        assert_eq!(fs_err::canonicalize(target)?, fs_err::canonicalize(source)?);
        Ok(())
    }

    /// A copy can hit the same temporary lock as a hardlink, but carries
    /// the destination in a different error variant.
    #[cfg(windows)]
    #[test]
    fn retry_locked_file_copy() -> Result<(), LinkError> {
        use std::cell::Cell;

        let locked = Cell::new(true);
        let target = Path::new("target");
        let mode = crate::retry_file_operation(
            Path::new("source"),
            target,
            "linking",
            || {
                if locked.replace(false) {
                    Err(LinkError::Copy {
                        to: target.to_path_buf(),
                        err: io::ErrorKind::PermissionDenied.into(),
                    })
                } else {
                    Ok(LinkMode::Copy)
                }
            },
            LinkError::as_io_error,
        )?;
        assert_eq!(mode, LinkMode::Copy);
        Ok(())
    }

    #[test]
    fn skip_subtree_in_new_destination() -> io::Result<()> {
        struct SkipData;

        impl LinkPolicy for SkipData {
            fn order(&self, name: &Path, _: FileType) -> LinkOrder {
                if name == Path::new("data") {
                    LinkOrder::Skip
                } else {
                    LinkOrder::Serial
                }
            }
        }

        let root = test_tempdir();
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        fs_err::create_dir_all(src.join("data"))?;
        fs_err::write(src.join("data/file"), "")?;
        fs_err::write(src.join("module"), "")?;

        // On APFS an unfiltered clone could copy the whole root in one call.
        let options = LinkOptions::new(LinkMode::Clone)
            .with_policy(&SkipData)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        link_dir(&src, &dst, &options).map_err(io::Error::other)?;
        assert!(dst.join("module").is_file());
        assert!(!dst.join("data").exists());
        Ok(())
    }

    /// Create a temporary directory on the default filesystem.
    fn test_tempdir() -> TempDir {
        TempDir::new().unwrap()
    }

    /// Create a temporary directory on a copy-on-write filesystem.
    ///
    /// Returns `None` if `UV_INTERNAL__TEST_COW_FS` is not set.
    fn cow_tempdir() -> Option<TempDir> {
        let dir = std::env::var(uv_static::EnvVars::UV_INTERNAL__TEST_COW_FS).ok()?;
        fs_err::create_dir_all(&dir).unwrap();
        Some(TempDir::new_in(dir).unwrap())
    }

    /// Create a temporary directory on a filesystem without copy-on-write support.
    ///
    /// Returns `None` if `UV_INTERNAL__TEST_NOCOW_FS` is not set.
    fn nocow_tempdir() -> Option<TempDir> {
        let dir = std::env::var(uv_static::EnvVars::UV_INTERNAL__TEST_NOCOW_FS).ok()?;
        fs_err::create_dir_all(&dir).unwrap();
        Some(TempDir::new_in(dir).unwrap())
    }

    /// Create a temporary directory on an alternative filesystem.
    ///
    /// Returns `None` if `UV_INTERNAL__TEST_ALT_FS` is not set.
    fn alt_tempdir() -> Option<TempDir> {
        let dir = std::env::var(uv_static::EnvVars::UV_INTERNAL__TEST_ALT_FS).ok()?;
        fs_err::create_dir_all(&dir).unwrap();
        Some(TempDir::new_in(dir).unwrap())
    }

    /// Create a test directory structure with some files.
    fn create_test_tree(root: &Path) {
        fs_err::create_dir_all(root.join("subdir")).unwrap();
        fs_err::write(root.join("file1.txt"), "content1").unwrap();
        fs_err::write(root.join("file2.txt"), "content2").unwrap();
        fs_err::write(root.join("subdir/nested.txt"), "nested content").unwrap();
    }

    /// Verify the destination has the expected structure and content.
    fn verify_test_tree(root: &Path) {
        assert!(root.join("file1.txt").exists());
        assert!(root.join("file2.txt").exists());
        assert!(root.join("subdir/nested.txt").exists());
        assert_eq!(
            fs_err::read_to_string(root.join("file1.txt")).unwrap(),
            "content1"
        );
        assert_eq!(
            fs_err::read_to_string(root.join("file2.txt")).unwrap(),
            "content2"
        );
        assert_eq!(
            fs_err::read_to_string(root.join("subdir/nested.txt")).unwrap(),
            "nested content"
        );
    }

    #[test]
    fn test_copy_dir_basic() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Copy);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(result, LinkMode::Copy);
        verify_test_tree(dst_dir.path());
    }

    #[test]
    fn test_hardlink_dir_basic() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Hardlink);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // May fall back to copy on some filesystems
        assert!(result == LinkMode::Hardlink || result == LinkMode::Copy);
        verify_test_tree(dst_dir.path());

        // If hardlink succeeded, verify files share the same inode
        #[cfg(unix)]
        if result == LinkMode::Hardlink {
            use std::os::unix::fs::MetadataExt;
            let src_meta = fs_err::metadata(src_dir.path().join("file1.txt")).unwrap();
            let dst_meta = fs_err::metadata(dst_dir.path().join("file1.txt")).unwrap();
            assert_eq!(src_meta.ino(), dst_meta.ino());
        }
    }

    #[test]
    #[cfg(unix)] // Symlinks require special permissions on Windows
    fn test_symlink_dir_basic() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Symlink);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // May fall back to copy on some filesystems
        assert!(result == LinkMode::Symlink || result == LinkMode::Copy);
        verify_test_tree(dst_dir.path());

        // If symlink succeeded, verify files are symlinks
        if result == LinkMode::Symlink {
            assert!(dst_dir.path().join("file1.txt").is_symlink());
        }
    }

    #[test]
    fn test_clone_dir_basic() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Clone may fall back to hardlink or copy depending on filesystem
        assert!(
            result == LinkMode::Clone || result == LinkMode::Hardlink || result == LinkMode::Copy
        );
        verify_test_tree(dst_dir.path());
    }

    /// Check if reflink is supported by attempting to reflink a test file.
    /// Returns true if reflink is supported on this filesystem.
    fn reflink_supported(dir: &Path) -> bool {
        let src = dir.join("reflink_test_src");
        let dst = dir.join("reflink_test_dst");
        fs_err::write(&src, "test").unwrap();
        let supported = reflink_copy::reflink(&src, &dst).is_ok();
        let _ = fs_err::remove_file(&src);
        let _ = fs_err::remove_file(&dst);
        supported
    }

    #[test]
    fn test_reflink_file_on_reflink_fs() {
        let Some(tmp_dir) = cow_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_COW_FS not set");
            return;
        };

        assert!(
            reflink_supported(tmp_dir.path()),
            "UV_INTERNAL__TEST_COW_FS points to a filesystem that does not support reflink"
        );

        let src = tmp_dir.path().join("src.txt");
        let dst = tmp_dir.path().join("dst.txt");
        fs_err::write(&src, "reflink content").unwrap();

        reflink_copy::reflink(&src, &dst).unwrap();

        assert_eq!(fs_err::read_to_string(&dst).unwrap(), "reflink content");

        // Modifying dst should not affect src (copy-on-write)
        fs_err::write(&dst, "modified").unwrap();
        assert_eq!(fs_err::read_to_string(&src).unwrap(), "reflink content");
        assert_eq!(fs_err::read_to_string(&dst).unwrap(), "modified");
    }

    #[test]
    fn test_clone_dir_reflink_on_reflink_fs() {
        let Some(src_dir) = cow_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_COW_FS not set");
            return;
        };
        let Some(dst_dir) = cow_tempdir() else {
            unreachable!();
        };

        assert!(
            reflink_supported(src_dir.path()),
            "UV_INTERNAL__TEST_COW_FS points to a filesystem that does not support reflink"
        );

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(result, LinkMode::Clone);
        verify_test_tree(dst_dir.path());

        // Verify copy-on-write: modifying dst should not affect src
        fs_err::write(dst_dir.path().join("file1.txt"), "modified").unwrap();
        assert_eq!(
            fs_err::read_to_string(src_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );
    }

    #[test]
    fn test_clone_merge_on_reflink_fs() {
        let Some(src_dir) = cow_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_COW_FS not set");
            return;
        };
        let Some(dst_dir) = cow_tempdir() else {
            unreachable!();
        };

        assert!(
            reflink_supported(src_dir.path()),
            "UV_INTERNAL__TEST_COW_FS points to a filesystem that does not support reflink"
        );

        create_test_tree(src_dir.path());

        // Pre-create destination with some existing content
        fs_err::create_dir_all(dst_dir.path()).unwrap();
        fs_err::write(dst_dir.path().join("file1.txt"), "old content").unwrap();
        fs_err::write(dst_dir.path().join("extra.txt"), "extra").unwrap();

        let options = LinkOptions::new(LinkMode::Clone)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(result, LinkMode::Clone);

        // Source files should overwrite destination
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );
        // Extra file should remain
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("extra.txt")).unwrap(),
            "extra"
        );
    }

    #[test]
    fn test_clone_fallback_on_nocow_fs() {
        let Some(src_dir) = nocow_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_NOCOW_FS not set");
            return;
        };
        let Some(dst_dir) = nocow_tempdir() else {
            unreachable!();
        };

        assert!(
            !reflink_supported(src_dir.path()),
            "UV_INTERNAL__TEST_NOCOW_FS points to a filesystem that supports reflink"
        );

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert!(
            result == LinkMode::Hardlink || result == LinkMode::Copy,
            "Expected fallback to Hardlink or Copy on non-reflink fs, got {result:?}"
        );
        verify_test_tree(dst_dir.path());
    }

    /// Clone across filesystems must fall back to copy.
    #[test]
    fn test_clone_cross_device() {
        let Some(src_dir) = alt_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_ALT_FS not set");
            return;
        };
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // When linking across devices, we must fallback to copy
        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();
        assert_eq!(
            result,
            LinkMode::Copy,
            "Expected fallback to Copy for cross-device clone, got {result:?}"
        );
        verify_test_tree(dst_dir.path());
    }

    /// Hardlink across filesystems must fall back to copy.
    #[test]
    fn test_hardlink_cross_device() {
        let Some(src_dir) = alt_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_ALT_FS not set");
            return;
        };
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // When linking across devices, we must fallback to copy
        let options = LinkOptions::new(LinkMode::Hardlink);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();
        assert_eq!(
            result,
            LinkMode::Copy,
            "Expected fallback to Copy for cross-device hardlink, got {result:?}"
        );
        verify_test_tree(dst_dir.path());
    }

    /// Clone merge across filesystems must fall back to copy.
    #[test]
    fn test_clone_merge_cross_device() {
        let Some(src_dir) = alt_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_ALT_FS not set");
            return;
        };
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Pre-create destination with existing content
        fs_err::create_dir_all(dst_dir.path()).unwrap();
        fs_err::write(dst_dir.path().join("file1.txt"), "old content").unwrap();
        fs_err::write(dst_dir.path().join("extra.txt"), "extra").unwrap();

        let options = LinkOptions::new(LinkMode::Clone)
            .with_on_existing_directory(OnExistingDirectory::Merge);

        // When linking across devices, we must fallback to copy
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();
        assert_eq!(
            result,
            LinkMode::Copy,
            "Expected fallback to Copy for cross-device clone merge, got {result:?}"
        );

        // Source files should overwrite destination
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );
        // Extra file should remain
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("extra.txt")).unwrap(),
            "extra"
        );
    }

    /// Copy mode works across filesystems.
    #[test]
    fn test_copy_cross_device() {
        let Some(src_dir) = alt_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_ALT_FS not set");
            return;
        };
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Copy);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(result, LinkMode::Copy);
        verify_test_tree(dst_dir.path());
    }

    /// Symlink across filesystems should work (symlinks can span devices).
    #[test]
    #[cfg(unix)]
    fn test_symlink_cross_device() {
        let Some(src_dir) = alt_tempdir() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_ALT_FS not set");
            return;
        };
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Symlink);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Symlinks work across devices
        assert_eq!(result, LinkMode::Symlink);
        verify_test_tree(dst_dir.path());
    }

    #[test]
    fn test_reflink_fallback_to_hardlink() {
        // This test verifies the fallback behavior when reflink fails.
        // We can't easily force reflink to fail on a supporting filesystem,
        // so we just verify the clone path works and returns a valid mode.
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Should succeed with one of the valid modes
        assert_matches!(
            result,
            LinkMode::Clone | LinkMode::Hardlink | LinkMode::Copy
        );
        verify_test_tree(dst_dir.path());
    }

    #[test]
    fn test_merge_overwrites_existing_files() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create source
        create_test_tree(src_dir.path());

        // Create destination with different content
        fs_err::create_dir_all(dst_dir.path().join("subdir")).unwrap();
        fs_err::write(dst_dir.path().join("file1.txt"), "old content").unwrap();
        fs_err::write(dst_dir.path().join("existing.txt"), "should remain").unwrap();

        let options =
            LinkOptions::new(LinkMode::Copy).with_on_existing_directory(OnExistingDirectory::Merge);
        link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Verify source files overwrote destination
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );
        // Verify existing file that wasn't in source remains
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("existing.txt")).unwrap(),
            "should remain"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_merge_replaces_symlink_and_preserves_permissions() -> Result<(), LinkError> {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        let source = src_dir.path().join("script");
        fs_err::write(&source, "new content")?;
        fs_err::set_permissions(&source, std::fs::Permissions::from_mode(0o771))?;

        let destination = dst_dir.path().join("script");
        fs_err::write(dst_dir.path().join("original"), "original content")?;
        fs_err::os::unix::fs::symlink("original", &destination)?;

        let locks = CopyLocks::default();
        let options = LinkOptions::new(LinkMode::Copy)
            .with_copy_locks(&locks)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        assert_eq!(
            link_dir(src_dir.path(), dst_dir.path(), &options)?,
            LinkMode::Copy
        );

        assert!(fs_err::symlink_metadata(&destination)?.is_file());
        assert_eq!(fs_err::read_to_string(&destination)?, "new content");
        assert_eq!(
            fs_err::metadata(&destination)?.permissions().mode() & 0o777,
            0o771
        );
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("original"))?,
            "original content"
        );
        assert_eq!(fs_err::read_dir(dst_dir.path())?.count(), 2);

        Ok(())
    }

    // Set up the link directly so this also exercises the collision on case-sensitive filesystems.
    #[cfg_attr(unix, test_case(LinkMode::Symlink; "symlink"))]
    #[test_case(LinkMode::Hardlink; "hardlink")]
    fn test_mutable_copy_merge_replaces_link(mode: LinkMode) -> Result<(), LinkError> {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();
        let original = dst_dir.path().join("original");
        let destination = dst_dir.path().join("RECORD");
        fs_err::write(&original, "original content")?;
        if mode.is_symlink() {
            create_symlink(&original, &destination)?;
        } else {
            fs_err::hard_link(&original, &destination)?;
        }
        fs_err::write(src_dir.path().join("RECORD"), "new content")?;

        let locks = CopyLocks::default();
        let options = LinkOptions::new(mode)
            .with_policy(&CopyRecord)
            .with_copy_locks(&locks)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        link_dir(src_dir.path(), dst_dir.path(), &options)?;

        assert!(fs_err::symlink_metadata(&destination)?.is_file());
        assert_eq!(fs_err::read_to_string(&destination)?, "new content");
        assert_eq!(fs_err::read_to_string(&original)?, "original content");
        Ok(())
    }

    #[test]
    fn test_fail_mode_errors_on_existing_hardlink() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Create conflicting file in destination
        fs_err::write(dst_dir.path().join("file1.txt"), "existing").unwrap();

        // Hardlink mode with Fail should error when target exists
        let options = LinkOptions::new(LinkMode::Hardlink)
            .with_on_existing_directory(OnExistingDirectory::Fail);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        // Should either fail with AlreadyExists error, or fall back to copy
        // (which overwrites). The key is it doesn't do atomic overwrite.
        // On filesystems where hardlink works, this should fail.
        // We can't guarantee the error because hardlink might fall back to copy.
        if result.is_ok() {
            // If it succeeded, hardlink must have fallen back to copy
            // which overwrites the file
            assert_eq!(
                fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
                "content1"
            );
        }
    }

    #[test]
    fn test_copy_mode_overwrites_in_fail_mode() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Create conflicting file in destination
        fs_err::write(dst_dir.path().join("file1.txt"), "existing").unwrap();

        // Copy mode always overwrites, even in Fail mode
        // (Fail mode only affects link operations that naturally fail on AlreadyExists)
        let options =
            LinkOptions::new(LinkMode::Copy).with_on_existing_directory(OnExistingDirectory::Fail);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        assert!(result.is_ok());
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );
    }

    #[test]
    fn test_mutable_copy_policy() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());
        // Add a RECORD file that should be copied, not linked
        fs_err::write(src_dir.path().join("RECORD"), "record content").unwrap();

        let options = LinkOptions::new(LinkMode::Hardlink).with_policy(&CopyRecord);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Verify RECORD exists
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("RECORD")).unwrap(),
            "record content"
        );

        // If hardlink succeeded, RECORD should NOT be a hardlink (different inode)
        if result == LinkMode::Hardlink {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let src_meta = fs_err::metadata(src_dir.path().join("RECORD")).unwrap();
                let dst_meta = fs_err::metadata(dst_dir.path().join("RECORD")).unwrap();
                // RECORD should be copied, not hardlinked
                assert_ne!(src_meta.ino(), dst_meta.ino());

                // But regular files should be hardlinked
                let src_file_meta = fs_err::metadata(src_dir.path().join("file1.txt")).unwrap();
                let dst_file_meta = fs_err::metadata(dst_dir.path().join("file1.txt")).unwrap();
                assert_eq!(src_file_meta.ino(), dst_file_meta.ino());
            }
        }
    }

    #[test]
    fn test_synchronized_copy() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        let locks = CopyLocks::default();
        let options = LinkOptions::new(LinkMode::Copy).with_copy_locks(&locks);

        link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        verify_test_tree(dst_dir.path());
    }

    #[test]
    fn test_empty_directory() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create empty subdirectory
        fs_err::create_dir_all(src_dir.path().join("empty_subdir")).unwrap();

        let options = LinkOptions::new(LinkMode::Copy);
        link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert!(dst_dir.path().join("empty_subdir").is_dir());
    }

    #[test]
    fn test_nested_directories() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create deeply nested structure
        let deep_path = src_dir.path().join("a/b/c/d/e");
        fs_err::create_dir_all(&deep_path).unwrap();
        fs_err::write(deep_path.join("deep.txt"), "deep content").unwrap();

        let options = LinkOptions::new(LinkMode::Copy);
        link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("a/b/c/d/e/deep.txt")).unwrap(),
            "deep content"
        );
    }

    #[test]
    fn test_hardlink_merge_with_existing() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Pre-create destination with existing file
        fs_err::create_dir_all(dst_dir.path()).unwrap();
        fs_err::write(dst_dir.path().join("file1.txt"), "old").unwrap();

        let source = src_dir.path().join("file1.txt");
        let original_permissions = fs_err::metadata(&source).unwrap().permissions();
        let mut permissions = original_permissions.clone();
        permissions.set_readonly(true);
        fs_err::set_permissions(&source, permissions).unwrap();

        let options = LinkOptions::new(LinkMode::Hardlink)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert!(result == LinkMode::Hardlink || result == LinkMode::Copy);

        let source_is_readonly = fs_err::metadata(&source).unwrap().permissions().readonly();
        fs_err::set_permissions(&source, original_permissions).unwrap();
        assert!(source_is_readonly);

        // Content should be overwritten
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );
    }

    #[test]
    fn test_copy_locks_synchronization() {
        use std::sync::Arc;
        use std::thread;

        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create a file to copy
        fs_err::write(src_dir.path().join("file.txt"), "content").unwrap();

        let locks = Arc::new(CopyLocks::default());
        let src = src_dir.path().to_path_buf();
        let dst = dst_dir.path().to_path_buf();

        // Spawn multiple threads that try to copy concurrently
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let locks = Arc::clone(&locks);
                let src = src.clone();
                let dst = dst.clone();
                thread::spawn(move || {
                    let options = LinkOptions::new(LinkMode::Copy)
                        .with_copy_locks(&locks)
                        .with_on_existing_directory(OnExistingDirectory::Merge);
                    link_dir(&src, &dst, &options)
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap().unwrap();
        }

        // Verify file is intact
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file.txt")).unwrap(),
            "content"
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_symlink_merge_with_existing() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Pre-create destination with existing file
        fs_err::create_dir_all(dst_dir.path()).unwrap();
        fs_err::write(dst_dir.path().join("file1.txt"), "old").unwrap();

        let options = LinkOptions::new(LinkMode::Symlink)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert!(result == LinkMode::Symlink || result == LinkMode::Copy);

        // Content should come from source (via symlink or copy)
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
            "content1"
        );

        // If symlink succeeded, verify it's a symlink
        if result == LinkMode::Symlink {
            assert!(dst_dir.path().join("file1.txt").is_symlink());
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_symlink_mutable_copy_policy() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());
        fs_err::write(src_dir.path().join("RECORD"), "record content").unwrap();

        let options = LinkOptions::new(LinkMode::Symlink).with_policy(&CopyRecord);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Verify RECORD exists and has correct content
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("RECORD")).unwrap(),
            "record content"
        );

        // If symlink succeeded, RECORD should NOT be a symlink (it was copied)
        if result == LinkMode::Symlink {
            assert!(!dst_dir.path().join("RECORD").is_symlink());
            // But regular files should be symlinks
            assert!(dst_dir.path().join("file1.txt").is_symlink());
        }
    }

    #[test]
    fn test_source_not_found() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Don't create any files in src_dir, just use a non-existent path
        let nonexistent = src_dir.path().join("nonexistent");

        let options = LinkOptions::new(LinkMode::Copy);
        let result = link_dir(&nonexistent, dst_dir.path(), &options);

        assert!(result.is_err());
    }

    #[test]
    fn test_clone_mutable_copy_policy_ignored() {
        // For clone/copy modes, all files are already mutable (copy-on-write or full copy).
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());
        fs_err::write(src_dir.path().join("RECORD"), "record content").unwrap();

        let options = LinkOptions::new(LinkMode::Clone).with_policy(&CopyRecord);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        assert!(result.is_ok());
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("RECORD")).unwrap(),
            "record content"
        );
    }

    #[test]
    fn test_copy_mutable_copy_policy_ignored() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());
        fs_err::write(src_dir.path().join("RECORD"), "record content").unwrap();

        let options = LinkOptions::new(LinkMode::Copy).with_policy(&CopyRecord);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        assert!(result.is_ok());
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("RECORD")).unwrap(),
            "record content"
        );
    }

    #[test]
    fn test_special_characters_in_filenames() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create files with special characters (that are valid on most filesystems)
        fs_err::write(src_dir.path().join("file with spaces.txt"), "spaces").unwrap();
        fs_err::write(src_dir.path().join("file-with-dashes.txt"), "dashes").unwrap();
        fs_err::write(
            src_dir.path().join("file_with_underscores.txt"),
            "underscores",
        )
        .unwrap();
        fs_err::write(src_dir.path().join("file.multiple.dots.txt"), "dots").unwrap();

        let options = LinkOptions::new(LinkMode::Copy);
        link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file with spaces.txt")).unwrap(),
            "spaces"
        );
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file-with-dashes.txt")).unwrap(),
            "dashes"
        );
    }

    #[test]
    fn test_hidden_files() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create hidden files (dotfiles)
        fs_err::write(src_dir.path().join(".hidden"), "hidden content").unwrap();
        fs_err::write(src_dir.path().join(".gitignore"), "*.pyc").unwrap();
        fs_err::create_dir_all(src_dir.path().join(".hidden_dir")).unwrap();
        fs_err::write(src_dir.path().join(".hidden_dir/file.txt"), "nested hidden").unwrap();

        let options = LinkOptions::new(LinkMode::Copy);
        link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join(".hidden")).unwrap(),
            "hidden content"
        );
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join(".gitignore")).unwrap(),
            "*.pyc"
        );
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join(".hidden_dir/file.txt")).unwrap(),
            "nested hidden"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_clone_directory_recursive() {
        // Test the macOS-specific directory cloning via clonefile
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // On macOS with APFS, this should use clonefile for entire directories
        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // On APFS, should succeed with Clone mode
        assert_eq!(result, LinkMode::Clone);
        verify_test_tree(dst_dir.path());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_clone_dir_merge_nested() {
        // Test the macOS clone_dir_merge with nested directory structure
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create nested structure in source
        fs_err::create_dir_all(src_dir.path().join("a/b/c")).unwrap();
        fs_err::write(src_dir.path().join("a/file1.txt"), "a1").unwrap();
        fs_err::write(src_dir.path().join("a/b/file2.txt"), "b2").unwrap();
        fs_err::write(src_dir.path().join("a/b/c/file3.txt"), "c3").unwrap();

        // Pre-create partial destination structure to force merge
        fs_err::create_dir_all(dst_dir.path().join("a/b")).unwrap();
        fs_err::write(dst_dir.path().join("a/existing.txt"), "existing").unwrap();

        let options = LinkOptions::new(LinkMode::Clone)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(result, LinkMode::Clone);

        // Source files should be cloned
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("a/file1.txt")).unwrap(),
            "a1"
        );
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("a/b/file2.txt")).unwrap(),
            "b2"
        );
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("a/b/c/file3.txt")).unwrap(),
            "c3"
        );
        // Existing file should remain
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("a/existing.txt")).unwrap(),
            "existing"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_clone_merge_overwrites_files() {
        // Test that clone merge properly overwrites existing files on macOS
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        fs_err::write(src_dir.path().join("file.txt"), "new content").unwrap();

        // Create existing file with different content
        fs_err::write(dst_dir.path().join("file.txt"), "old content").unwrap();

        let options = LinkOptions::new(LinkMode::Clone)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert_eq!(result, LinkMode::Clone);
        assert_eq!(
            fs_err::read_to_string(dst_dir.path().join("file.txt")).unwrap(),
            "new content"
        );
    }

    #[test]
    fn test_clone_fail_mode_on_existing() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Pre-create destination with existing file
        fs_err::write(dst_dir.path().join("file1.txt"), "existing").unwrap();

        let options =
            LinkOptions::new(LinkMode::Clone).with_on_existing_directory(OnExistingDirectory::Fail);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        // Clone in Fail mode should error when destination exists
        // (may fall back to hardlink which also fails, or to copy which overwrites)
        // The behavior depends on filesystem support
        if result.is_ok() {
            // If it succeeded, it fell back to copy which overwrites
            assert_eq!(
                fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
                "content1"
            );
        }
        // If it failed, that's the expected Fail mode behavior
    }

    #[test]
    #[cfg(unix)]
    fn test_symlink_fail_mode_on_existing() {
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        create_test_tree(src_dir.path());

        // Pre-create destination with existing file
        fs_err::write(dst_dir.path().join("file1.txt"), "existing").unwrap();

        let options = LinkOptions::new(LinkMode::Symlink)
            .with_on_existing_directory(OnExistingDirectory::Fail);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        // Symlink in Fail mode should error or fall back to copy
        if result.is_ok() {
            // Fell back to copy which overwrites
            assert_eq!(
                fs_err::read_to_string(dst_dir.path().join("file1.txt")).unwrap(),
                "content1"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn test_windows_symlink_file_vs_dir() {
        // Test that Windows correctly uses symlink_file for files and symlink_dir for directories
        let src_dir = test_tempdir();
        let dst_dir = test_tempdir();

        // Create a file and a directory
        fs_err::write(src_dir.path().join("file.txt"), "content").unwrap();
        fs_err::create_dir_all(src_dir.path().join("subdir")).unwrap();
        fs_err::write(src_dir.path().join("subdir/nested.txt"), "nested").unwrap();

        let options = LinkOptions::new(LinkMode::Symlink);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options);

        // Symlinks may require elevated permissions on Windows
        if let Ok(mode) = result {
            if mode == LinkMode::Symlink {
                // Verify the files are accessible through symlinks
                assert_eq!(
                    fs_err::read_to_string(dst_dir.path().join("file.txt")).unwrap(),
                    "content"
                );
                assert_eq!(
                    fs_err::read_to_string(dst_dir.path().join("subdir/nested.txt")).unwrap(),
                    "nested"
                );
            }
        }
        // If symlink failed (permissions), that's expected on Windows without elevation
    }

    #[test]
    fn test_link_state_new() {
        let state = LinkState::new(LinkMode::Clone);
        assert_eq!(state.mode, LinkMode::Clone);
        assert_eq!(state.attempt, LinkAttempt::Initial);
    }

    #[test]
    fn test_link_state_mode_working() {
        let state = LinkState::new(LinkMode::Hardlink).mode_working();
        assert_eq!(state.mode, LinkMode::Hardlink);
        assert_eq!(state.attempt, LinkAttempt::Subsequent);
    }

    #[test]
    fn test_link_state_next_mode_clone_to_hardlink() {
        let state = LinkState::new(LinkMode::Clone).next_mode();
        assert_eq!(state.mode, LinkMode::Hardlink);
        assert_eq!(state.attempt, LinkAttempt::Initial);
    }

    #[test]
    fn test_link_state_next_mode_hardlink_to_copy() {
        let state = LinkState::new(LinkMode::Hardlink).next_mode();
        assert_eq!(state.mode, LinkMode::Copy);
        assert_eq!(state.attempt, LinkAttempt::Initial);
    }

    #[test]
    fn test_link_state_next_mode_symlink_to_copy() {
        let state = LinkState::new(LinkMode::Symlink).next_mode();
        assert_eq!(state.mode, LinkMode::Copy);
        assert_eq!(state.attempt, LinkAttempt::Initial);
    }

    #[test]
    fn test_link_state_full_fallback_chain() {
        // Clone → Hardlink → Copy
        let state = LinkState::new(LinkMode::Clone);
        let state = state.next_mode();
        assert_eq!(state.mode, LinkMode::Hardlink);
        let state = state.next_mode();
        assert_eq!(state.mode, LinkMode::Copy);
    }

    #[test]
    fn test_link_state_mode_working_resets_on_next_mode() {
        // Confirming a mode as working, then transitioning resets to Initial
        let state = LinkState::new(LinkMode::Clone).mode_working();
        assert_eq!(state.attempt, LinkAttempt::Subsequent);
        let state = state.next_mode();
        assert_eq!(state.mode, LinkMode::Hardlink);
        assert_eq!(state.attempt, LinkAttempt::Initial);
    }

    #[test]
    fn test_hardlink_merge_confirms_mode_working() {
        // When hardlink succeeds through the atomic overwrite path during merge,
        // the mode should be confirmed as working
        let src_dir = TempDir::new().unwrap();
        let dst_dir = TempDir::new().unwrap();

        create_test_tree(src_dir.path());

        // Pre-create all destination files so every hardlink hits AlreadyExists
        fs_err::create_dir_all(dst_dir.path().join("subdir")).unwrap();
        fs_err::write(dst_dir.path().join("file1.txt"), "old1").unwrap();
        fs_err::write(dst_dir.path().join("file2.txt"), "old2").unwrap();
        fs_err::write(dst_dir.path().join("subdir/nested.txt"), "old nested").unwrap();

        let options = LinkOptions::new(LinkMode::Hardlink)
            .with_on_existing_directory(OnExistingDirectory::Merge);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        // Should succeed (hardlink or copy fallback)
        assert!(result == LinkMode::Hardlink || result == LinkMode::Copy);
        verify_test_tree(dst_dir.path());
    }

    #[test]
    fn test_clone_mode_returns_hardlink_or_copy_when_reflink_unsupported() {
        let src_dir = TempDir::new().unwrap();
        let dst_dir = TempDir::new().unwrap();

        create_test_tree(src_dir.path());

        if reflink_supported(src_dir.path()) {
            eprintln!("Skipping test: reflink is supported on this filesystem");
            return;
        }

        // When reflink is not supported, clone mode should fall back through
        // hardlink before reaching copy
        let options = LinkOptions::new(LinkMode::Clone);
        let result = link_dir(src_dir.path(), dst_dir.path(), &options).unwrap();

        assert!(
            result == LinkMode::Hardlink || result == LinkMode::Copy,
            "Expected Hardlink or Copy fallback, got {result:?}"
        );
        verify_test_tree(dst_dir.path());
    }
}
