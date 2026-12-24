use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

#[cfg(target_os = "linux")]
use std::time::{Duration, UNIX_EPOCH};

#[cfg(feature = "tokio")]
use std::io::Read;

#[cfg(feature = "tokio")]
use encoding_rs_io::DecodeReaderBytes;
#[cfg(target_os = "linux")]
use rustix::fs::{AtFlags, CWD as RUSTIX_CWD, StatxFlags, statx};
pub use tempfile::TempPath;
#[cfg(feature = "tokio")]
use tokio::io::AsyncWriteExt;
use tracing::{debug, warn};
#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

pub use crate::locked_file::*;
pub use crate::named_temp_file::{
    NamedTempFile, PersistError, tempfile_in, tempfile_in_with_permissions,
};
pub use crate::path::*;
pub use crate::read::ValidatedReader;
pub use crate::space::{PhysicalSpaceError, physical_space, supports_fine_grained_accounting};

pub mod cachedir;
#[cfg(target_os = "macos")]
mod hardlink_macos;
pub mod link;
mod locked_file;
mod named_temp_file;
mod path;
mod read;
mod space;
pub mod which;

/// Return the number of hardlinks to a file.
#[cfg(unix)]
pub fn hardlink_count(path: &Path) -> io::Result<u64> {
    Ok(fs_err::metadata(path)?.nlink())
}

/// Return the number of hardlinks to a file.
#[cfg(windows)]
#[expect(unsafe_code)]
pub fn hardlink_count(path: &Path) -> io::Result<u64> {
    let file = fs_err::File::open(path)?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The file handle remains open for the duration of the call, and `information`
    // points to a valid, writable structure of the type expected by the Windows API.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &raw mut information) }?;
    Ok(u64::from(information.nNumberOfLinks))
}

/// Return an error on platforms that cannot report hardlink counts.
#[cfg(not(any(unix, windows)))]
pub fn hardlink_count(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "hardlink counts are not supported on this platform",
    ))
}

/// Collect regular files whose only hardlink is their entry in this directory.
///
/// Ignores symlink entries and uses bulk metadata reads on macOS. Returns `None` when the fast path
/// is unavailable, required attributes are missing, or subdirectories need a recursive walk.
/// No candidates are returned unless the entire directory can use the fast path.
///
/// Callers deleting these files must prevent concurrent changes to the directory and hardlink
/// counts throughout both the scan and deletion.
pub fn files_with_one_hardlink(path: &Path) -> io::Result<Option<Vec<PathBuf>>> {
    #[cfg(target_os = "macos")]
    {
        hardlink_macos::files_with_one_hardlink(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Return a path's creation time, including on Linux targets where [`std::fs::Metadata::created`]
/// does not expose the filesystem birth time.
pub fn created_time(path: &Path, metadata: &std::fs::Metadata) -> io::Result<SystemTime> {
    #[cfg(target_os = "linux")]
    {
        let _ = metadata;

        let metadata = statx(
            RUSTIX_CWD,
            path,
            AtFlags::empty(),
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )?;

        if metadata.stx_mask & StatxFlags::BTIME.bits() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "creation time is not available for the filesystem",
            ));
        }

        let birth_time = metadata.stx_btime;
        let seconds = Duration::from_secs(birth_time.tv_sec.unsigned_abs());
        let created = if birth_time.tv_sec < 0 {
            UNIX_EPOCH.checked_sub(seconds)
        } else {
            UNIX_EPOCH.checked_add(seconds)
        };

        created
            .filter(|_| birth_time.tv_nsec < 1_000_000_000)
            .and_then(|created| {
                created.checked_add(Duration::from_nanos(u64::from(birth_time.tv_nsec)))
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid creation time"))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        metadata.created()
    }
}

/// Attempt to check if the two paths refer to the same file.
///
/// Returns `Some(true)` if the files are missing, but would be the same if they existed.
pub fn is_same_file_allow_missing(left: &Path, right: &Path) -> Option<bool> {
    // First, check an exact path comparison.
    if left == right {
        return Some(true);
    }

    // Second, check the files directly.
    if let Ok(value) = same_file::is_same_file(left, right) {
        return Some(value);
    }

    // Often, one of the directories won't exist yet so perform the comparison up a level.
    if let (Some(left_parent), Some(right_parent), Some(left_name), Some(right_name)) = (
        left.parent(),
        right.parent(),
        left.file_name(),
        right.file_name(),
    ) {
        match same_file::is_same_file(left_parent, right_parent) {
            Ok(true) => return Some(left_name == right_name),
            Ok(false) => return Some(false),
            _ => (),
        }
    }

    // We couldn't determine if they're the same.
    None
}

/// Reads data from the path and requires that it be valid UTF-8 or UTF-16.
///
/// This uses BOM sniffing to determine if the data should be transcoded from UTF-16 to Rust's
/// `String` type (which uses UTF-8).
///
/// This should generally only be used when one specifically wants to support reading UTF-16
/// transparently.
#[cfg(feature = "tokio")]
pub async fn read_to_string_transcode(path: impl AsRef<Path>) -> std::io::Result<String> {
    let path = path.as_ref();
    let raw = fs_err::tokio::read(path).await?;
    transcode_to_string(&raw, &format!("file `{}`", path.display()))
}

/// Reads data from stdin and requires that it be valid UTF-8 or UTF-16.
///
/// This uses BOM sniffing to determine if the data should be transcoded from UTF-16 to Rust's
/// `String` type (which uses UTF-8).
#[cfg(feature = "tokio")]
pub fn read_stdin_to_string_transcode() -> std::io::Result<String> {
    let mut raw = Vec::with_capacity(1024);
    std::io::stdin().read_to_end(&mut raw)?;
    transcode_to_string(&raw, "stdin")
}

#[cfg(feature = "tokio")]
fn transcode_to_string(raw: &[u8], source: &str) -> std::io::Result<String> {
    // The decoder needs three bytes to detect a BOM, so handle empty UTF-16 files explicitly.
    if raw == [0xff, 0xfe] || raw == [0xfe, 0xff] {
        return Ok(String::new());
    }
    let mut buf = String::with_capacity(1024);
    DecodeReaderBytes::new(raw)
        .read_to_string(&mut buf)
        .map_err(|err| std::io::Error::other(format!("failed to decode {source}: {err}")))?;
    Ok(buf)
}

/// Create a junction at `path` pointing to `target`.
///
/// Junctions can be silently broken when involving network paths or non-NTFS filesystems.
///
/// If creation fails but leaves behind an empty directory, it is cleaned up and the original
/// creation error is propagated.
#[cfg(windows)]
fn create_junction(target: &Path, path: &Path) -> std::io::Result<()> {
    use windows::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER,
        ERROR_INVALID_REPARSE_DATA, ERROR_NOT_A_REPARSE_POINT, WIN32_ERROR,
    };

    let create_result = junction::create(target, path);

    match path.metadata() {
        Ok(_) if create_result.is_ok() => Ok(()),
        Ok(_) => {
            // Creation failed but left behind an empty directory. Only clean
            // it up if the directory wasn't already there before we tried.
            if let Err(ref create_err) = create_result {
                if !matches!(
                    create_err
                        .raw_os_error()
                        .map(|err| WIN32_ERROR(err.cast_unsigned())),
                    Some(ERROR_ALREADY_EXISTS)
                ) {
                    // Not a junction (metadata succeeded normally), just
                    // an empty directory left behind by junction::create.
                    let _ = fs_err::remove_dir(path);
                }
            }
            create_result
        }
        Err(err)
            if matches!(
                err.raw_os_error()
                    .map(|err| WIN32_ERROR(err.cast_unsigned())),
                Some(
                    ERROR_INVALID_PARAMETER
                        | ERROR_INVALID_NAME
                        | ERROR_NOT_A_REPARSE_POINT
                        | ERROR_INVALID_REPARSE_DATA
                )
            ) =>
        {
            // Broken reparse point.
            let _ = fs_err::remove_dir(path);
            Err(create_result.err().unwrap_or(err))
        }
        Err(err) => Err(create_result.err().unwrap_or(err)),
    }
}

/// Create a directory link at `dst` pointing to `src`, replacing any existing link.
///
/// On Windows, this normally creates an NTFS junction, since junctions don't
/// require elevated privileges. When running under Wine, which doesn't implement
/// the reparse-point ioctl that junction creation depends on, this transparently
/// creates a Windows directory symbolic link instead via `CreateSymbolicLinkW`
/// (Wine maps that to a Unix symlink, so it succeeds without privileges).
///
/// The operation is _not_ atomic: any existing entry at `dst` is removed first,
/// then the new link is created at the same path.
///
/// Note that the source must be a directory.
///
/// Changes to this function should be reflected in [`create_symlink`].
#[cfg(windows)]
pub fn replace_symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    let src = src.as_ref();
    let dst = dst.as_ref();

    if src.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Cannot create a directory link for `{}`: is not a directory",
                src.display()
            ),
        ));
    }

    if uv_windows::is_wine() {
        replace_with_symlink_dir(src, dst)
    } else {
        replace_with_junction(src, dst)
    }
}

#[cfg(windows)]
fn replace_with_junction(src: &Path, dst: &Path) -> std::io::Result<()> {
    // Remove the existing junction, if any.
    match fs_err::remove_dir(dst) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // Replace it with a new junction.
    create_junction(src, dst)
}

#[cfg(windows)]
fn replace_with_symlink_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    // Best-effort removal of any existing entry. The destination may be a
    // directory, file, or symlink, so try the directory removal first and
    // fall back to file removal if that fails.
    match fs_err::remove_dir_all(dst) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => match fs_err::remove_file(dst) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        },
    }

    fs_err::os::windows::fs::symlink_dir(dunce::simplified(src), dunce::simplified(dst))
}

/// Create a symlink at `dst` pointing to `src`, replacing any existing symlink if necessary.
///
/// On Unix, this method creates a temporary file, then moves it into place.
#[cfg(unix)]
pub fn replace_symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    match fs_err::os::unix::fs::symlink(src.as_ref(), dst.as_ref()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let temp_file = tempfile::Builder::new().make_in(
                dst.as_ref()
                    .parent()
                    .expect("Symlink path must have a parent"),
                |path| fs_err::os::unix::fs::symlink(src.as_ref(), path),
            )?;
            fs_err::rename(temp_file.path(), dst.as_ref())?;

            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Create a directory link at `dst` pointing to `src`.
///
/// On Windows, this normally creates an NTFS junction, falling back to a Windows
/// directory symbolic link when running under Wine. See [`replace_symlink`] for
/// the rationale.
///
/// Note that the source must be a directory.
///
/// Changes to this function should be reflected in [`replace_symlink`].
#[cfg(windows)]
pub fn create_symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    let src = src.as_ref();
    let dst = dst.as_ref();

    if src.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Cannot create a directory link for `{}`: is not a directory",
                src.display()
            ),
        ));
    }

    if uv_windows::is_wine() {
        fs_err::os::windows::fs::symlink_dir(dunce::simplified(src), dunce::simplified(dst))
    } else {
        create_junction(src, dst)
    }
}

/// Create a symlink at `dst` pointing to `src`.
#[cfg(unix)]
pub fn create_symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    fs_err::os::unix::fs::symlink(src.as_ref(), dst.as_ref())
}

/// Remove a symbolic link at `path` without following its target.
pub fn remove_symlink(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();

    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;

        if fs_err::symlink_metadata(path)?.file_type().is_symlink_dir() {
            return fs_err::remove_dir(path);
        }
    }

    fs_err::remove_file(path)
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::assert_matches;
    use std::os::windows::ffi::OsStrExt;

    use super::*;

    #[test]
    fn fs_err_read_link_reads_created_directory_link() -> std::io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let target = tempdir.path().join("target");
        fs_err::create_dir(&target)?;
        let link = tempdir.path().join("link");

        create_symlink(&target, &link)?;

        assert_eq!(
            verbatim_path(&fs_err::read_link(&link)?),
            verbatim_path(&target)
        );
        Ok(())
    }

    #[test]
    fn fs_err_read_link_reads_long_junction_target() -> std::io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let mut target = tempdir.path().join("target");
        while target.as_os_str().encode_wide().count() < 257 {
            target.push("long-path-component");
        }
        fs_err::create_dir_all(&target)?;
        let link = tempdir.path().join("link");

        create_symlink(&target, &link)?;

        let link_target = fs_err::read_link(&link)?;
        assert_eq!(verbatim_path(&link_target), verbatim_path(&target));
        Ok(())
    }

    #[test]
    fn create_junction_from_smb_failure_removes_directory() -> std::io::Result<()> {
        #[expect(clippy::print_stderr)]
        let Some(smb_fs) = std::env::var(uv_static::EnvVars::UV_INTERNAL__TEST_SMB_FS).ok() else {
            eprintln!("Skipping: UV_INTERNAL__TEST_SMB_FS not set");
            return Ok(());
        };
        fs_err::create_dir_all(&smb_fs)?;
        let alt_tempdir = tempfile::tempdir_in(smb_fs)?;
        let tempdir = tempfile::tempdir()?;
        let link = tempdir.path().join("link");
        let target = alt_tempdir.path().join("target");
        fs_err::create_dir(&target)?;

        let err = create_junction(&target, &link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidFilename);
        assert_matches!(
            fs_err::symlink_metadata(&link),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        );
        Ok(())
    }
}

/// Create a symlink at `dst` pointing to `src` on Unix or copy `src` to `dst` on Windows
///
/// This does not replace an existing symlink or file at `dst`.
///
/// This does not fallback to copying on Unix.
///
/// This function should only be used for files. If targeting a directory, use [`replace_symlink`]
/// instead; it will use a junction on Windows, which is more performant.
pub fn symlink_or_copy_file(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    cfg_select! {
        windows => {
            fs_err::copy(src.as_ref(), dst.as_ref())?;
        },
        unix => {
            fs_err::os::unix::fs::symlink(src.as_ref(), dst.as_ref())?;
        },
    }

    Ok(())
}

/// Write `data` to `path` atomically using a temporary file and atomic rename.
#[cfg(feature = "tokio")]
pub async fn write_atomic(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    let temp_file = tempfile_in(
        path.as_ref()
            .parent()
            .expect("Write path must have a parent"),
    )?;
    fs_err::tokio::write(&temp_file, &data).await?;
    persist_with_retry(temp_file, path.as_ref()).await
}

/// Atomically write a user-managed file, preserving symlinks and the target's permissions.
///
/// Replacement requires write access to the target directory, even if the file itself is
/// writable. A missing symlink target is created when its parent directory exists.
/// Existing targets must be regular files.
#[cfg(feature = "tokio")]
pub async fn write_atomic_preserve(
    path: impl AsRef<Path>,
    data: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    write_atomic_with_permissions(path.as_ref(), data.as_ref(), None).await
}

/// Like [`write_atomic_preserve`], but refuses to follow a symlink whose target
/// resolves outside `root`.
#[cfg(feature = "tokio")]
pub async fn write_atomic_preserve_within(
    path: impl AsRef<Path>,
    root: impl AsRef<Path>,
    data: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    let path = path.as_ref();
    let root = root.as_ref();
    if let Ok(metadata) = fs_err::tokio::symlink_metadata(path).await
        && metadata.file_type().is_symlink()
    {
        let canonical_root = fs_err::tokio::canonicalize(root).await?;
        let resolved_target = match fs_err::tokio::canonicalize(path).await {
            Ok(target) => target,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let raw_target = fs_err::tokio::read_link(path).await?;
                let joined = path
                    .parent()
                    .expect("Write path must have a parent")
                    .join(raw_target);
                let target_parent = joined.parent().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Refusing to write through symlink `{}` without a parent directory",
                            path.display()
                        ),
                    )
                })?;
                let file_name = joined.file_name().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Refusing to write through symlink `{}` without a target file name",
                            path.display()
                        ),
                    )
                })?;
                fs_err::tokio::canonicalize(target_parent)
                    .await?
                    .join(file_name)
            }
            Err(err) => return Err(err),
        };
        if !resolved_target.starts_with(&canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Refusing to write through symlink `{}` pointing outside `{}`",
                    path.display(),
                    root.display()
                ),
            ));
        }
    }
    write_atomic_with_permissions(path, data.as_ref(), None).await
}

/// Like [`write_atomic_preserve`], with optional permissions that override the target's mode.
#[cfg(feature = "tokio")]
pub async fn write_atomic_with_permissions(
    path: &Path,
    data: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> io::Result<()> {
    let mut path = path.to_path_buf();
    let existing_permissions = loop {
        match fs_err::tokio::symlink_metadata(&path).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                path = match fs_err::tokio::canonicalize(&path).await {
                    Ok(target) => target,
                    // Canonicalization resolves live links and catches cycles. For a dangling
                    // chain, follow its next link and let the OS check the remaining path.
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        let target = fs_err::tokio::read_link(&path).await?;
                        path.parent()
                            .expect("Write path must have a parent")
                            .join(target)
                    }
                    Err(err) => return Err(err),
                };
            }
            Ok(metadata) if metadata.is_file() => break Some(metadata.permissions()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Cannot atomically replace `{}`: not a regular file",
                        path.display()
                    ),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break None,
            Err(err) => return Err(err),
        }
    };
    let parent = path.parent().expect("Write path must have a parent");
    let permissions = permissions.or(existing_permissions);
    let temp_file = tempfile_in_with_permissions(parent, permissions.clone())?;
    // Write through the open handle: the umask may prevent reopening the temporary file.
    let mut file = fs_err::tokio::File::from_std(fs_err::File::from_parts(
        temp_file.as_file().try_clone()?,
        temp_file.as_ref(),
    ));
    file.write_all(data).await?;
    file.flush().await?;
    if let Some(permissions) = permissions {
        temp_file.as_file().set_permissions(permissions)?;
    }
    persist_with_retry(temp_file, path).await
}

/// Write `data` to `path` without writing through existing links.
///
/// Only replacement is atomic. New files are written directly, so readers can see partial contents.
pub fn write_new_or_replace(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    match fs_err::File::create_new(path.as_ref()) {
        Ok(mut file) => file.write_all(data.as_ref()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => write_atomic_sync(path, data),
        Err(err) => Err(err),
    }
}

/// Write `data` to `path` atomically using a temporary file and atomic rename.
pub fn write_atomic_sync(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    let mut temp_file = tempfile_in(
        path.as_ref()
            .parent()
            .expect("Write path must have a parent"),
    )?;
    temp_file.write_all(data.as_ref())?;
    persist_with_retry_sync(temp_file, path.as_ref())
}

/// Copy `from` to `to` atomically using a temporary file and atomic rename.
pub fn copy_atomic_sync(from: impl AsRef<Path>, to: impl AsRef<Path>) -> std::io::Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    let parent = to.parent().expect("Write path must have a parent");

    // On Linux, Android and FreeBSD, `fs::copy` delegates to `io::copy` after opening the destination.
    // Pass the open files directly so Linux and Android can still use `copy_file_range`.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    let temp_file = copy_to_tempfile(from, parent).map_err(|source| {
        #[derive(Debug, thiserror::Error)]
        #[error("failed to copy file from {} to {}", from.display(), to.display())]
        struct CopyError {
            from: PathBuf,
            to: PathBuf,
            source: io::Error,
        }

        io::Error::new(
            source.kind(),
            CopyError {
                from: from.to_owned(),
                to: to.to_owned(),
                source,
            },
        )
    })?;

    // Keep `fs::copy` for native operations like `fcopyfile` on macOS and `CopyFileEx` on Windows.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    let temp_file = {
        let temp_file = tempfile_in(parent)?;
        fs_err::copy(from, &temp_file)?;
        temp_file
    };

    persist_with_retry_sync(temp_file, to)
}

/// Copy a regular file into a new temporary file in `parent` with the source permissions.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn copy_to_tempfile(from: &Path, parent: &Path) -> io::Result<NamedTempFile> {
    let source = fs_err::File::open(from)?;
    let metadata = source.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }

    let temp_file = tempfile_in_with_permissions(parent, Some(metadata.permissions()))?;
    let mut target = temp_file.as_file();
    // Match fs::copy even when the umask restricts the initial permissions.
    target.set_permissions(metadata.permissions())?;
    io::copy(&mut source.file(), &mut target)?;
    Ok(temp_file)
}

#[cfg(windows)]
fn backoff_file_move() -> backon::ExponentialBackoff {
    use backon::BackoffBuilder;
    // This amounts to 10 total seconds of trying the operation.
    // We retry 10 times, starting at 10*(2^0) milliseconds for the first retry, doubling with each
    // retry, so the last (10th) one will take about 10*(2^9) milliseconds ~= 5 seconds. All other
    // attempts combined should equal the length of the last attempt (because it's a sum of powers
    // of 2), so 10 seconds overall.
    backon::ExponentialBuilder::default()
        .with_min_delay(std::time::Duration::from_millis(10))
        .with_max_times(10)
        .build()
}

/// Returns whether the current process is running under WSL1.
///
/// WSL1 reports a kernel release like `4.4.0-20348-Microsoft`, while WSL2 reports
/// a release like `6.18.58.1-microsoft-standard-WSL2`.
#[cfg(all(target_os = "linux", feature = "tokio"))]
fn is_wsl1() -> bool {
    rustix::system::uname()
        .release()
        .to_bytes()
        .ends_with(b"-Microsoft")
}

/// Rename a file or directory, retrying transient errors on Windows and WSL1.
#[cfg(feature = "tokio")]
pub async fn rename_with_retry(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    {
        use backon::Retryable;
        // On Windows, antivirus software can lock files temporarily, making them inaccessible.
        // This is most common for DLLs, and the common suggestion is to retry the operation with
        // some backoff.
        //
        // See: <https://github.com/astral-sh/uv/issues/1491> & <https://github.com/astral-sh/uv/issues/9531>
        let from = from.as_ref();
        let to = to.as_ref();

        let rename = || fs_err::tokio::rename(from, to);

        rename
            .retry(backoff_file_move())
            .sleep(tokio::time::sleep)
            .when(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            .notify(|err, _dur| {
                warn!(
                    "Retrying rename from `{}` to `{}` due to transient error: {}",
                    from.display(),
                    to.display(),
                    err
                );
            })
            .await
    }
    #[cfg(target_os = "linux")]
    {
        let result = fs_err::tokio::rename(&from, &to).await;

        // When we hardlink a file out of a directory, WSL1 can keep a handle open on
        // that file. Windows then refuses to rename the directory. We suspect the first
        // failed rename releases the cached handle, since one immediate retry succeeds
        // even when waiting before the first attempt doesn't help.
        //
        // See <https://github.com/microsoft/WSL/issues/1420#issuecomment-264733385>.
        if let Err(err) = &result
            && err.kind() == io::ErrorKind::PermissionDenied
            && is_wsl1()
        {
            return fs_err::tokio::rename(&from, &to).await;
        }
        result
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        fs_err::tokio::rename(from, to).await
    }
}

// TODO(zanieb): Look into reusing this code?
/// Wrap an arbitrary operation on two files, e.g., copying, with retries on transient operating
/// system errors.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn with_retry_sync(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    operation_name: &str,
    operation: impl Fn() -> Result<(), std::io::Error>,
) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    {
        use backon::BlockingRetryable;
        // On Windows, antivirus software can lock files temporarily, making them inaccessible.
        // This is most common for DLLs, and the common suggestion is to retry the operation with
        // some backoff.
        //
        // See: <https://github.com/astral-sh/uv/issues/1491> & <https://github.com/astral-sh/uv/issues/9531>
        let from = from.as_ref();
        let to = to.as_ref();

        operation
            .retry(backoff_file_move())
            .sleep(std::thread::sleep)
            .when(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
            .notify(|err, _dur| {
                warn!(
                    "Retrying {} from `{}` to `{}` due to transient error: {}",
                    operation_name,
                    from.display(),
                    to.display(),
                    err
                );
            })
            .call()
            .map_err(|err| {
                std::io::Error::new(
                    err.kind(),
                    format!(
                        "Failed {} `{}` to `{}`: {}",
                        operation_name,
                        from.display(),
                        to.display(),
                        err
                    ),
                )
            })
    }
    #[cfg(not(windows))]
    {
        operation()
    }
}

/// Why a file persist failed
#[cfg(windows)]
enum PersistRetryError {
    /// Something went wrong while persisting, maybe retry (contains error message)
    Persist(String),
    /// Something went wrong trying to retrieve the file to persist, we must bail
    LostState,
}

/// Persist a `NamedTempFile`, retrying (on Windows) if it fails due to transient operating system
/// errors.
#[cfg(feature = "tokio")]
async fn persist_with_retry(
    from: NamedTempFile,
    to: impl AsRef<Path>,
) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    {
        // On Windows, antivirus software can lock files temporarily, making them inaccessible.
        // This is most common for DLLs, and the common suggestion is to retry the operation with
        // some backoff.
        //
        // See: <https://github.com/astral-sh/uv/issues/1491> & <https://github.com/astral-sh/uv/issues/9531>
        let to = to.as_ref();
        let mut file = from;
        let mut backoff = backoff_file_move();

        // `persist` takes ownership of the file and returns it on failure so we can retry.
        loop {
            let path = to.to_owned();
            let persist = tokio::task::spawn_blocking(move || file.persist(path).map(drop));
            let Err(err) = persist.await? else {
                return Ok(());
            };

            let Some(delay) = backoff.next() else {
                return Err(io::Error::other(format!(
                    "Failed to persist temporary file to `{}`: {err}",
                    to.display(),
                )));
            };
            warn!(
                "Retrying to persist temporary file to `{}`: {err}",
                to.display(),
            );
            file = err.file;
            tokio::time::sleep(delay).await;
        }
    }
    #[cfg(not(windows))]
    {
        fs_err::tokio::rename(from, to).await
    }
}

/// Persist a `NamedTempFile`, retrying (on Windows) if it fails due to transient operating system
/// errors.
///
/// This is a synchronous implementation of [`persist_with_retry`].
pub fn persist_with_retry_sync(
    from: NamedTempFile,
    to: impl AsRef<Path>,
) -> Result<(), std::io::Error> {
    persist_path_with_retry_sync(from.into_temp_path(), to)
}

/// Persist a closed temporary file, retrying transient errors on Windows.
pub fn persist_path_with_retry_sync(
    from: TempPath,
    to: impl AsRef<Path>,
) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    {
        use backon::BlockingRetryable;
        // On Windows, antivirus software can lock files temporarily, making them inaccessible.
        // This is most common for DLLs, and the common suggestion is to retry the operation with
        // some backoff.
        //
        // See: <https://github.com/astral-sh/uv/issues/1491> & <https://github.com/astral-sh/uv/issues/9531>
        let to = verbatim_path(to.as_ref());

        // `persist` consumes the path and returns it on failure so we can retry.
        let mut from = Some(from);
        let persist = || {
            if let Some(path) = from.take() {
                path.persist(&to).map_err(|err| {
                    let error_message = err.to_string();
                    from = Some(err.path);
                    PersistRetryError::Persist(error_message)
                })
            } else {
                Err(PersistRetryError::LostState)
            }
        };

        let persisted = persist
            .retry(backoff_file_move())
            .sleep(std::thread::sleep)
            .when(|err| matches!(err, PersistRetryError::Persist(_)))
            .notify(|err, _dur| {
                if let PersistRetryError::Persist(error_message) = err {
                    warn!(
                        "Retrying to persist temporary file to `{}`: {}",
                        to.display(),
                        error_message,
                    );
                }
            })
            .call();

        match persisted {
            Ok(()) => Ok(()),
            Err(PersistRetryError::Persist(error_message)) => Err(std::io::Error::other(format!(
                "Failed to persist temporary file to `{}`: {}",
                to.display(),
                error_message,
            ))),
            Err(PersistRetryError::LostState) => Err(std::io::Error::other(format!(
                "Failed to retrieve temporary file while trying to persist to `{}`",
                to.display()
            ))),
        }
    }
    #[cfg(not(windows))]
    {
        fs_err::rename(from, to)
    }
}

/// Iterate over the subdirectories of a directory.
///
/// If the directory does not exist, returns an empty iterator.
pub fn directories(
    path: impl AsRef<Path>,
) -> Result<impl Iterator<Item = PathBuf>, std::io::Error> {
    let entries = match path.as_ref().read_dir() {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    Ok(entries
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Ok(entry) => Some(entry),
            Err(err) => {
                warn!("Failed to read entry: {err}");
                None
            }
        })
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_dir()))
        .map(|entry| entry.path()))
}

/// Iterate over the entries in a directory.
///
/// If the directory does not exist, returns an empty iterator.
pub fn entries(path: impl AsRef<Path>) -> Result<impl Iterator<Item = PathBuf>, std::io::Error> {
    let entries = match path.as_ref().read_dir() {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    Ok(entries
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Ok(entry) => Some(entry),
            Err(err) => {
                warn!("Failed to read entry: {err}");
                None
            }
        })
        .map(|entry| entry.path()))
}

/// Iterate over the files in a directory.
///
/// If the directory does not exist, returns an empty iterator.
pub fn files(path: impl AsRef<Path>) -> Result<impl Iterator<Item = PathBuf>, std::io::Error> {
    let entries = match path.as_ref().read_dir() {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    Ok(entries
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Ok(entry) => Some(entry),
            Err(err) => {
                warn!("Failed to read entry: {err}");
                None
            }
        })
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_file()))
        .map(|entry| entry.path()))
}

/// Returns `true` if a path is a temporary file or directory.
pub fn is_temporary(path: impl AsRef<Path>) -> bool {
    path.as_ref()
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".tmp"))
}

/// Checks if the grandparent directory of the given executable is the base
/// of a virtual environment.
///
/// The procedure described in PEP 405 includes checking both the parent and
/// grandparent directory of an executable, but in practice we've found this to
/// be unnecessary.
pub fn is_virtualenv_executable(executable: impl AsRef<Path>) -> bool {
    executable
        .as_ref()
        .parent()
        .and_then(Path::parent)
        .is_some_and(is_virtualenv_base)
}

/// Returns `true` if a path is the base path of a virtual environment,
/// indicated by the presence of a `pyvenv.cfg` file.
///
/// The procedure described in PEP 405 includes scanning `pyvenv.cfg`
/// for a `home` key, but in practice we've found this to be
/// unnecessary.
pub fn is_virtualenv_base(path: impl AsRef<Path>) -> bool {
    path.as_ref().join("pyvenv.cfg").is_file()
}

/// Read a `.venv` redirect file (PEP 832), resolving relative paths from its physical parent.
pub fn read_venv_redirect(path: &Path) -> io::Result<PathBuf> {
    // Canonicalize now, without checking, to ensure that if we succeed then we avoid a TOCTOU
    // when reading. Canonicalisation can fail if the result is too long, so we only require it
    // to succeed when we need it to resolve a relative path.
    let physical_path = fs_err::canonicalize(path);
    let contents = fs_err::read_to_string(physical_path.as_deref().unwrap_or(path))?;
    let line = contents
        .strip_suffix("\r\n")
        .or_else(|| contents.strip_suffix('\n'))
        .unwrap_or(&contents);

    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Virtual environment redirect file at `{}` is empty",
                path.user_display()
            ),
        ));
    }

    let target = Path::new(line);
    if target.is_absolute() {
        return Ok(target.to_path_buf());
    }

    let mut physical_path = physical_path?;
    physical_path.pop();
    Ok(physical_path.simplified().join(target))
}

/// Whether the error is due to a lock being held.
#[cfg(feature = "tokio")]
fn is_known_already_locked_error(err: &std::fs::TryLockError) -> bool {
    match err {
        std::fs::TryLockError::WouldBlock => true,
        std::fs::TryLockError::Error(err) => {
            // On Windows, we've seen: Os { code: 33, kind: Uncategorized, message: "The process cannot access the file because another process has locked a portion of the file." }
            cfg!(windows) && err.raw_os_error() == Some(33)
        }
    }
}

/// An asynchronous reader that reports progress as bytes are read.
#[cfg(feature = "tokio")]
pub struct ProgressReader<Reader: tokio::io::AsyncRead + Unpin, Callback: Fn(usize) + Unpin> {
    reader: Reader,
    callback: Callback,
}

#[cfg(feature = "tokio")]
impl<Reader: tokio::io::AsyncRead + Unpin, Callback: Fn(usize) + Unpin>
    ProgressReader<Reader, Callback>
{
    /// Create a new [`ProgressReader`] that wraps another reader.
    pub fn new(reader: Reader, callback: Callback) -> Self {
        Self { reader, callback }
    }
}

#[cfg(feature = "tokio")]
impl<Reader: tokio::io::AsyncRead + Unpin, Callback: Fn(usize) + Unpin> tokio::io::AsyncRead
    for ProgressReader<Reader, Callback>
{
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.as_mut().reader)
            .poll_read(cx, buf)
            .map_ok(|()| {
                (self.callback)(buf.filled().len());
            })
    }
}

/// Recursively copy a directory and its contents.
pub fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    fs_err::create_dir_all(&dst)?;
    for entry in fs_err::read_dir(src.as_ref())? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
        } else {
            fs_err::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Perform a safe removal of a virtual environment.
///
/// The link or file at `location` is removed without following it.
pub fn remove_virtualenv(location: &Path) -> io::Result<()> {
    if !fs_err::symlink_metadata(location)?.is_dir() {
        return remove_symlink(location);
    }

    // On Windows, if the current executable is in the directory, defer self-deletion since Windows
    // won't let you unlink a running executable.
    #[cfg(windows)]
    if let Ok(itself) = std::env::current_exe() {
        let target = std::path::absolute(location)?;
        if itself.starts_with(&target) {
            debug!("Detected self-delete of executable: {}", itself.display());
            self_replace::self_delete_outside_path(location)?;
        }
    }

    // We defer removal of the `pyvenv.cfg` until the end, so if we fail to remove the environment,
    // uv can still identify it as a Python virtual environment that can be deleted.
    for entry in fs_err::read_dir(location)? {
        let entry = entry?;
        let path = entry.path();
        if path == location.join("pyvenv.cfg") {
            continue;
        }
        if path.is_dir() {
            fs_err::remove_dir_all(&path)?;
        } else {
            fs_err::remove_file(&path)?;
        }
    }

    match fs_err::remove_file(location.join("pyvenv.cfg")) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // Remove the virtual environment directory itself
    match fs_err::remove_dir_all(location) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        // If the virtual environment is a mounted file system, e.g., in a Docker container, we
        // cannot delete it — but that doesn't need to be a fatal error
        Err(err) if err.kind() == io::ErrorKind::ResourceBusy => {
            debug!(
                "Skipping removal of `{}` directory due to {err}",
                location.display(),
            );
        }
        Err(err) => return Err(err),
    }

    Ok(())
}

/// Prepare an empty virtual environment directory, resolving links when possible.
///
/// Returns whether an existing entry was found.
pub fn clear_virtualenv(location: &Path) -> io::Result<bool> {
    let location = location
        .canonicalize()
        .unwrap_or_else(|_| location.to_path_buf());
    let cleared = match remove_virtualenv(&location) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    fs_err::create_dir_all(location)?;
    Ok(cleared)
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    #[cfg(all(unix, feature = "tokio"))]
    use std::os::unix::fs::FileTypeExt;
    #[cfg(all(unix, feature = "tokio"))]
    use std::os::unix::net::UnixListener;

    use test_case::test_case;

    use super::*;

    #[cfg(all(unix, feature = "tokio"))]
    #[tokio::test]
    async fn write_atomic_preserve_rejects_special_file() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let path = tempdir.path().join("socket");
        let _listener = UnixListener::bind(&path)?;

        let error = write_atomic_preserve(&path, "contents")
            .await
            .expect_err("A socket cannot be atomically replaced");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(fs_err::metadata(&path)?.file_type().is_socket());
        Ok(())
    }

    #[test_case("other environment"; "no_line_ending")]
    #[test_case("other environment\n"; "lf")]
    #[test_case("other environment\r\n"; "crlf")]
    fn read_venv_redirect_file(contents: &str) -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let directory = tempdir.path().simple_canonicalize()?;
        let path = directory.join(".venv");
        fs_err::write(&path, contents)?;
        assert_eq!(
            read_venv_redirect(&path)?,
            directory.join("other environment")
        );
        Ok(())
    }

    #[test]
    fn read_venv_redirect_absolute_path() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let path = tempdir.path().join(".venv");
        let target = tempdir.path().join("environments/default");
        fs_err::write(&path, format!("{}\n", target.display()))?;
        assert_eq!(read_venv_redirect(&path)?, target);
        Ok(())
    }

    #[test_case(""; "empty")]
    #[test_case("\n"; "lf")]
    #[test_case("\r\n"; "crlf")]
    fn read_venv_redirect_rejects_empty_path(contents: &str) -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let path = tempdir.path().join(".venv");
        fs_err::write(&path, contents)?;
        let error = read_venv_redirect(&path).expect_err("A redirect must contain a path");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        Ok(())
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn transcodes_bom_marked_input() -> io::Result<()> {
        // Include a surrogate pair and an interior BOM that must remain part of the text.
        let contents = "# café 🐍\u{feff} end\r\npackage==1.0\n";
        let utf8 = contents.as_bytes().to_vec();
        let utf8_bom = [b"\xef\xbb\xbf".as_slice(), contents.as_bytes()].concat();
        let utf16_le = [0xff, 0xfe]
            .into_iter()
            .chain(contents.encode_utf16().flat_map(u16::to_le_bytes))
            .collect::<Vec<_>>();
        let utf16_be = [0xfe, 0xff]
            .into_iter()
            .chain(contents.encode_utf16().flat_map(u16::to_be_bytes))
            .collect::<Vec<_>>();

        for (source, encoded, expected) in [
            ("utf8", utf8, contents),
            ("utf8-bom", utf8_bom, contents),
            ("utf16-le", utf16_le, contents),
            ("utf16-be", utf16_be, contents),
            ("empty", vec![], ""),
            ("utf8-bom-only", b"\xef\xbb\xbf".to_vec(), ""),
            ("utf16-le-bom-only", b"\xff\xfe".to_vec(), ""),
            ("utf16-be-bom-only", b"\xfe\xff".to_vec(), ""),
        ] {
            assert_eq!(transcode_to_string(&encoded, source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn with_retry_sync_preserves_not_found() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("missing");
        let destination = tempdir.path().join("destination");
        let error = with_retry_sync(&source, &destination, "renaming", || {
            fs_err::rename(&source, &destination)
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        Ok(())
    }

    /// Requires `UV_INTERNAL__TEST_ALT_FS` on a different device from the default temp directory.
    #[test]
    fn with_retry_sync_preserves_cross_device_error() -> io::Result<()> {
        let Some(alternate) = std::env::var_os(uv_static::EnvVars::UV_INTERNAL__TEST_ALT_FS) else {
            return Ok(());
        };
        fs_err::create_dir_all(&alternate)?;
        let tempdir = tempfile::tempdir()?;
        let alternate = tempfile::tempdir_in(alternate)?;
        let source = tempdir.path().join("source");
        let destination = alternate.path().join("destination");
        fs_err::write(&source, "contents")?;

        let error = with_retry_sync(&source, &destination, "renaming", || {
            fs_err::rename(&source, &destination)
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::CrossesDevices);
        Ok(())
    }

    #[test]
    fn remove_symlink_removes_directory_link_without_removing_target() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let target = tempdir.path().join("target");
        fs_err::create_dir(&target)?;
        fs_err::write(target.join("file"), "content")?;
        let link = tempdir.path().join("link");

        create_symlink(&target, &link)?;
        remove_symlink(&link)?;

        assert_matches!(
            fs_err::symlink_metadata(&link),
            Err(err) if err.kind() == io::ErrorKind::NotFound
        );
        assert_eq!(fs_err::read_to_string(target.join("file"))?, "content");
        Ok(())
    }

    #[test]
    fn remove_virtualenv_removes_directory_link_without_removing_target() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let target = tempdir.path().join("target");
        fs_err::create_dir(&target)?;
        let marker = target.join("marker");
        fs_err::write(&marker, "")?;
        let environment = tempdir.path().join("environment");
        create_symlink(&target, &environment)?;

        remove_virtualenv(&environment)?;

        assert_matches!(
            fs_err::symlink_metadata(environment),
            Err(err) if err.kind() == io::ErrorKind::NotFound
        );
        assert!(marker.is_file());
        Ok(())
    }

    #[test]
    fn clear_virtualenv_recreates_missing_directory() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let environment = tempdir.path().join("environment");

        assert!(!clear_virtualenv(&environment)?);
        assert!(environment.is_dir());
        Ok(())
    }
}
