//! Derived from Cargo's `clean` implementation.
//! Cargo is dual-licensed under either Apache 2.0 or MIT, at the user's choice.
//! Source: <https://github.com/rust-lang/cargo/blob/e1ebce1035f9b53bb46a55bd4b0ecf51e24c6458/src/cargo/ops/cargo_clean.rs#L324>

use std::fs::Metadata;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use tracing::debug;
use uv_fs::PhysicalSpaceError;
use uv_fs::cachedir::has_cachedir_tag;

use crate::CleanReporter;

/// How to estimate reclaimed storage when removing cache entries.
#[derive(Debug, Clone, Copy, Default)]
pub enum RemovalAccounting {
    /// Estimate reclaimed storage from ordinary filesystem metadata.
    #[default]
    Coarse,
    /// Inspect filesystem allocation and sharing where supported.
    Fine,
}

/// A builder for a [`Remover`] that can remove files and directories.
#[derive(Default)]
pub(crate) struct Remover {
    reporter: Option<Box<dyn CleanReporter>>,
    removal_accounting: RemovalAccounting,
}

impl Remover {
    /// Create a new [`Remover`] with the given reporter.
    pub(crate) fn new(reporter: Box<dyn CleanReporter>) -> Self {
        Self {
            reporter: Some(reporter),
            ..Self::default()
        }
    }

    /// Set the storage accounting used before each file is removed.
    pub(crate) fn with_removal_accounting(mut self, removal_accounting: RemovalAccounting) -> Self {
        self.removal_accounting = removal_accounting;
        self
    }

    /// Remove a file or directory and all its contents, returning a [`Removal`] with
    /// the number of files and directories removed, along with a total byte count.
    pub(crate) fn rm_rf(
        &self,
        path: impl AsRef<Path>,
        preserve_cache_root: bool,
    ) -> io::Result<Removal> {
        let mut removal = Removal::new(self.removal_accounting);
        removal.rm_rf(path.as_ref(), self.reporter.as_deref(), preserve_cache_root)?;
        Ok(removal)
    }

    /// Estimate the [`Removal`] that [`Remover::rm_rf`] would perform, without removing anything.
    pub(crate) fn measure(&self, path: impl AsRef<Path>) -> io::Result<Removal> {
        let mut removal = Removal::new(self.removal_accounting);
        removal.measure(path.as_ref())?;
        Ok(removal)
    }
}

/// Estimate the storage reclaimed by removing a non-directory entry.
#[cfg(unix)]
fn file_size(metadata: &Metadata) -> u64 {
    if metadata.nlink() == 1 {
        metadata.blocks().saturating_mul(512)
    } else {
        0
    }
}

/// Estimate the storage reclaimed by removing a non-directory entry.
#[cfg(not(unix))]
fn file_size(metadata: &Metadata) -> u64 {
    metadata.len()
}

/// The estimated physical space reclaimed by a cache removal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalBytes {
    /// Physical accounting was disabled or unsupported.
    #[default]
    Unavailable,
    /// Every removed file contributed a measurement.
    Measured(u64),
    /// Some files could not be measured.
    LowerBound(u64),
}

impl PhysicalBytes {
    fn mark_incomplete(&mut self) {
        if let Self::Measured(bytes) = *self {
            *self = Self::LowerBound(bytes);
        }
    }

    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unavailable, _) | (_, Self::Unavailable) => Self::Unavailable,
            (Self::Measured(left), Self::Measured(right)) => {
                Self::Measured(left.saturating_add(right))
            }
            (Self::LowerBound(left), Self::Measured(right) | Self::LowerBound(right))
            | (Self::Measured(left), Self::LowerBound(right)) => {
                Self::LowerBound(left.saturating_add(right))
            }
        }
    }
}

/// A removal operation with statistics on the number of files and directories removed.
#[derive(Debug, Default)]
pub struct Removal {
    /// The number of files removed.
    pub num_files: u64,
    /// The number of directories removed.
    pub num_dirs: u64,
    /// The coarse estimate of the number of bytes occupied by the removed files.
    pub coarse_bytes: u64,
    /// The fine-grained estimate of reclaimed physical file data.
    pub physical_bytes: PhysicalBytes,
}

impl Removal {
    /// Create an empty removal summary with the requested storage accounting.
    pub(crate) fn new(removal_accounting: RemovalAccounting) -> Self {
        Self {
            physical_bytes: match removal_accounting {
                RemovalAccounting::Coarse => PhysicalBytes::Unavailable,
                RemovalAccounting::Fine => PhysicalBytes::Measured(0),
            },
            ..Self::default()
        }
    }

    /// Account for a file while its current sharing state can still be inspected.
    fn add_file(&mut self, path: &Path, metadata: &Metadata) {
        self.coarse_bytes += file_size(metadata);

        if let PhysicalBytes::Measured(total) | PhysicalBytes::LowerBound(total) =
            &mut self.physical_bytes
        {
            match uv_fs::physical_space(path, metadata) {
                Ok(bytes) => {
                    *total = total.saturating_add(bytes);
                }
                Err(PhysicalSpaceError::UnsupportedFilesystem) => {
                    debug!(
                        "Fine-grained space accounting is unsupported for `{}`; falling back to coarse accounting",
                        path.display()
                    );
                    self.physical_bytes = PhysicalBytes::Unavailable;
                }
                Err(PhysicalSpaceError::UnmeasurableFile(error)) => {
                    debug!(
                        "Failed to measure physical space for `{}`: {error}",
                        path.display()
                    );
                    self.physical_bytes.mark_incomplete();
                }
            }
        }
    }

    /// Recursively remove a file or directory and all its contents.
    fn rm_rf(
        &mut self,
        path: &Path,
        reporter: Option<&dyn CleanReporter>,
        preserve_cache_root: bool,
    ) -> io::Result<()> {
        let path = uv_fs::verbatim_path(path);

        let metadata = match fs_err::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };

        if !metadata.is_dir() {
            self.num_files += 1;

            // Remove the file.
            self.add_file(&path, &metadata);
            if metadata.is_symlink() {
                cfg_select! {
                    windows => {
                        use std::os::windows::fs::FileTypeExt;

                        if metadata.file_type().is_symlink_dir() {
                            remove_dir(&path)?;
                        } else {
                            remove_file(&path)?;
                        }
                    }
                    _ => {
                        remove_file(&path)?;
                    }
                }
            } else {
                remove_file(&path)?;
            }

            reporter.map(CleanReporter::on_clean);

            return Ok(());
        }

        for entry in walkdir::WalkDir::new(&path).contents_first(true) {
            // If we hit a directory that lacks read permissions, try to make it readable.
            if let Err(ref err) = entry {
                if err
                    .io_error()
                    .is_some_and(|err| err.kind() == io::ErrorKind::PermissionDenied)
                {
                    if let Some(dir) = err.path() {
                        if set_readable(dir).unwrap_or(false) {
                            // Retry the operation; if we _just_ `self.rm_rf(dir)` and continue,
                            // `walkdir` may give us duplicate entries for the directory.
                            return self.rm_rf(&path, reporter, preserve_cache_root);
                        }
                    }
                }
            }

            let entry = entry?;

            if preserve_cache_root && entry.depth() == 1 {
                // Waiters need the same lock.
                if entry.file_name() == ".lock" {
                    continue;
                }
                // Cache initialization only creates a cache directory tag if it's missing,
                // so we have to remove invalid tags. On I/O errors, leave the tag in place
                // since we can't tell whether it's valid.
                if entry.file_name() == "CACHEDIR.TAG" && has_cachedir_tag(&path).unwrap_or(true) {
                    continue;
                }
            }

            if entry.file_type().is_symlink() && {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::FileTypeExt;
                    entry.file_type().is_symlink_dir()
                }
                #[cfg(not(windows))]
                {
                    false
                }
            } {
                self.num_files += 1;
                remove_dir(entry.path())?;
            } else if entry.file_type().is_dir() {
                // Keep the root directory containing the lock, too.
                if preserve_cache_root && entry.path() == path.as_ref() {
                    continue;
                }

                self.num_dirs += 1;

                // The contents should have been removed by now, but sometimes a race condition is
                // hit where other files have been added by the OS. Fall back to `remove_dir_all`,
                // which will remove the directory robustly across platforms.
                remove_dir_all(entry.path())?;
            } else {
                self.num_files += 1;

                // Remove the file.
                if let Ok(metadata) = entry.metadata() {
                    self.add_file(entry.path(), &metadata);
                } else {
                    self.physical_bytes.mark_incomplete();
                }
                remove_file(entry.path())?;
            }

            reporter.map(CleanReporter::on_clean);
        }

        reporter.map(CleanReporter::on_complete);

        Ok(())
    }

    /// Recursively measure a file or directory and all its contents, without removing it.
    fn measure(&mut self, path: &Path) -> io::Result<()> {
        let path = uv_fs::verbatim_path(path);

        let metadata = match fs_err::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };

        if !metadata.is_dir() {
            self.num_files += 1;
            self.add_file(&path, &metadata);
            return Ok(());
        }

        for entry in walkdir::WalkDir::new(&path).contents_first(true) {
            let entry = entry?;

            if entry.file_type().is_dir() {
                self.num_dirs += 1;
            } else {
                self.num_files += 1;

                if let Ok(metadata) = entry.metadata() {
                    self.add_file(entry.path(), &metadata);
                } else {
                    self.physical_bytes.mark_incomplete();
                }
            }
        }

        Ok(())
    }
}

impl std::ops::AddAssign for Removal {
    fn add_assign(&mut self, other: Self) {
        self.num_files += other.num_files;
        self.num_dirs += other.num_dirs;
        self.coarse_bytes += other.coarse_bytes;
        self.physical_bytes = self.physical_bytes.combine(other.physical_bytes);
    }
}

/// If the directory isn't readable by the current user, change the permissions to make it readable.
#[cfg_attr(windows, allow(unused_variables, clippy::unnecessary_wraps))]
fn set_readable(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs_err::metadata(path)?.permissions();
        if perms.mode() & 0o500 == 0 {
            perms.set_mode(perms.mode() | 0o500);
            fs_err::set_permissions(path, perms)?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// If the file is readonly, change the permissions to make it _not_ readonly.
fn set_not_readonly(path: &Path) -> io::Result<bool> {
    let mut perms = fs_err::metadata(path)?.permissions();
    if !perms.readonly() {
        return Ok(false);
    }

    // We're about to delete the file, so it's fine to set the permissions to world-writable.
    #[expect(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);

    fs_err::set_permissions(path, perms)?;

    Ok(true)
}

/// Like [`fs_err::remove_file`], but attempts to change the permissions to force the file to be
/// deleted (if it is readonly).
fn remove_file(path: &Path) -> io::Result<()> {
    match fs_err::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied
                && set_not_readonly(path).unwrap_or(false) =>
        {
            fs_err::remove_file(path)
        }
        Err(err) => Err(err),
    }
}

/// Like [`fs_err::remove_dir`], but attempts to change the permissions to force the directory to
/// be deleted (if it is readonly).
fn remove_dir(path: &Path) -> io::Result<()> {
    match fs_err::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied
                && set_readable(path).unwrap_or(false) =>
        {
            fs_err::remove_dir(path)
        }
        Err(err) => Err(err),
    }
}

/// Like [`fs_err::remove_dir_all`], but attempts to change the permissions to force the directory
/// to be deleted (if it is readonly).
fn remove_dir_all(path: &Path) -> io::Result<()> {
    match fs_err::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied
                && set_readable(path).unwrap_or(false) =>
        {
            fs_err::remove_dir_all(path)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::PhysicalBytes::{LowerBound, Measured, Unavailable};

    #[test]
    fn combine_physical_bytes() {
        assert_eq!(Measured(2).combine(Measured(3)), Measured(5));
        assert_eq!(LowerBound(2).combine(Measured(3)), LowerBound(5));
        assert_eq!(Measured(2).combine(LowerBound(3)), LowerBound(5));
        assert_eq!(LowerBound(2).combine(LowerBound(3)), LowerBound(5));
        assert_eq!(LowerBound(2).combine(Unavailable), Unavailable);
        assert_eq!(Unavailable.combine(Measured(3)), Unavailable);
    }
}
