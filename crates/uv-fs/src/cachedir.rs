//! Vendored from cachedir 0.3.1 to replace `std::fs` with `fs_err`.

use std::io::{Read, Write};
use std::{io, path};

#[cfg(unix)]
use fs_err::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use rustix::fs::OFlags;

/// The `CACHEDIR.TAG` file header as defined by the [specification](https://bford.info/cachedir/).
const HEADER: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Check whether `CACHEDIR.TAG` is a regular file with the cache directory signature.
pub fn has_cachedir_tag(directory: &path::Path) -> io::Result<bool> {
    let tag = directory.join("CACHEDIR.TAG");
    // Reject known non-regular files before opening them, since opening special files can
    // have side effects. This check alone cannot validate the tag: it may be replaced before
    // we open it.
    match fs_err::symlink_metadata(&tag) {
        Ok(metadata) if !metadata.is_file() => return Ok(false),
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    }

    read_cachedir_tag(&tag)
}

/// Validate the signature on the opened file, which may differ from the directory entry that
/// was inspected before the open.
fn read_cachedir_tag(tag: &path::Path) -> io::Result<bool> {
    let mut options = fs_err::OpenOptions::new();
    options.read(true);
    // The specification excludes symlinks. On Unix, refuse to follow them, even if the
    // tag was replaced after the metadata check. Also avoid blocking on a replacement FIFO.
    #[cfg(unix)]
    {
        let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        #[cfg(not(target_os = "redox"))]
        let flags = flags | OFlags::NOCTTY;
        options.custom_flags(flags.bits().cast_signed());
    }
    let mut file = options.open(tag)?;

    // Validate the file we actually opened, rather than the path.
    if !file.metadata()?.is_file() {
        return Ok(false);
    }

    let mut header = [0; HEADER.len()];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(&header == HEADER),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err),
    }
}

/// Adds a tag to the specified `directory`.
///
/// Will return an error if:
///
/// * The `directory` exists and contains a `CACHEDIR.TAG` file, regardless of its content.
/// * The file can't be created for any reason (the `directory` doesn't exist, permission error,
///   can't write to the file etc.)
fn add_tag<P: AsRef<path::Path>>(directory: P) -> io::Result<()> {
    let directory = directory.as_ref();
    match fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("CACHEDIR.TAG"))
    {
        Ok(mut cachedir_tag) => cachedir_tag.write_all(HEADER),
        Err(e) => Err(e),
    }
}

/// Ensures the tag exists in `directory`.
///
/// This function considers the `CACHEDIR.TAG` file in `directory` existing, regardless of its
/// content, as a success.
///
/// Will return an error if The tag file doesn't exist and can't be created for any reason
/// (the `directory` doesn't exist, permission error, can't write to the file etc.).
pub fn ensure_cachedir_tag<P: AsRef<path::Path>>(directory: P) -> io::Result<()> {
    match add_tag(&directory) {
        Err(e) => match e.kind() {
            io::ErrorKind::AlreadyExists => Ok(()),
            // If it exists, but we can't write to it for some reason don't fail
            io::ErrorKind::PermissionDenied if directory.as_ref().join("CACHEDIR.TAG").exists() => {
                Ok(())
            }
            _ => Err(e),
        },
        other => other,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A symlink may replace the regular tag between the metadata check and the open.
    #[test]
    fn reject_replacement_symlink() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let tag = directory.path().join("CACHEDIR.TAG");
        let target = directory.path().join("valid-tag");
        fs_err::write(&target, HEADER)?;
        fs_err::os::unix::fs::symlink(&target, &tag)?;

        // Exercise the open and validation independently of the initial metadata check.
        assert!(read_cachedir_tag(&tag).is_err());
        Ok(())
    }

    /// A directory may replace the regular tag between the metadata check and the open.
    #[test]
    fn reject_replacement_directory() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let tag = directory.path().join("CACHEDIR.TAG");
        fs_err::create_dir(&tag)?;

        assert!(!read_cachedir_tag(&tag)?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reject_replacement_fifo() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let tag = directory.path().join("CACHEDIR.TAG");
        rustix::fs::mkfifoat(rustix::fs::CWD, &tag, rustix::fs::Mode::RUSR)?;

        // Bound the wait in case the open blocks waiting for a writer.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(read_cachedir_tag(&tag)));
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("Opening a replacement FIFO must not block");
        assert!(!result?);
        Ok(())
    }
}
