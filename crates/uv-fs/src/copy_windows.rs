use std::io;
use std::path::Path;

use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::Storage::FileSystem::{
    COPY_FILE_COPY_SYMLINK, COPY_FILE_FAIL_IF_EXISTS, CopyFileExW, FILE_ATTRIBUTE_REPARSE_POINT,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
};
use windows::core::HSTRING;

use crate::{TempPath, tempfile_in, verbatim_path};

/// Let Windows create the temporary file as part of the copy, including any NTFS streams.
pub(super) fn copy_to_tempfile(from: &Path, parent: &Path) -> io::Result<TempPath> {
    let source = HSTRING::from(verbatim_path(from).as_ref());
    let copy = tempfile::Builder::new().make_in(verbatim_path(parent), |path| {
        let name = HSTRING::from(path);
        copy_new(&source, &name)?;
        Ok(name)
    });

    // COPY_FILE_COPY_SYMLINK also affects the source. If Windows copied a link or denied
    // permission to create one, follow the source link by copying into a file we own.
    match copy {
        Ok(file) => {
            let (name, path) = file.into_parts();
            // SAFETY: The HSTRING owns a NUL-terminated name for the duration of the call.
            #[expect(unsafe_code)]
            let attributes = unsafe { GetFileAttributesW(&name) };
            if attributes == INVALID_FILE_ATTRIBUTES {
                return Err(io::Error::last_os_error());
            }
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
                return Ok(path);
            }
        }
        Err(error) if !from.is_symlink() => return Err(error),
        Err(_) => {}
    }

    let file = tempfile_in(parent)?;
    fs_err::copy(from, &file)?;
    Ok(file.into_temp_path())
}

fn copy_new(from: &HSTRING, to: &HSTRING) -> io::Result<()> {
    // FAIL_IF_EXISTS alone follows a dangling symlink at the candidate name.
    // SAFETY: Both strings are NUL-terminated and live through the synchronous call.
    #[expect(unsafe_code)]
    unsafe {
        CopyFileExW(
            from,
            to,
            None,
            None,
            None,
            COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_COPY_SYMLINK,
        )
    }
    .map_err(|error| {
        // Convert the HRESULT to a Win32 code so tempfile can retry name collisions.
        match WIN32_ERROR::from_error(&error) {
            Some(code) => io::Error::from_raw_os_error(code.0.cast_signed()),
            None => io::Error::other(error),
        }
    })
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    use super::*;
    use crate::copy_atomic_sync;

    #[test]
    fn copy_atomic_sync_rejects_embedded_nul() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let destination = tempdir.path().join("destination");
        fs_err::write(&source, "contents")?;
        fs_err::write(&destination, "original")?;

        let error =
            copy_atomic_sync(&source, tempdir.path().join("destination\0suffix")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs_err::read_to_string(&destination)?, "original");
        Ok(())
    }

    #[test]
    fn copy_new_rejects_existing_file() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let candidate = tempdir.path().join("candidate");
        fs_err::write(&source, "contents")?;
        fs_err::write(&candidate, "original")?;

        let error = copy_new(
            &HSTRING::from(source.as_path()),
            &HSTRING::from(candidate.as_path()),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs_err::read_to_string(&candidate)?, "original");
        Ok(())
    }

    #[test]
    fn copy_follows_symlinks_only_at_the_source() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let file = tempdir.path().join("file");
        let link = tempdir.path().join("link");
        let target = tempdir.path().join("target");
        fs_err::write(&file, "original")?;
        #[expect(
            clippy::disallowed_methods,
            reason = "fs_err hides the raw Windows error code"
        )]
        if let Err(error) = std::os::windows::fs::symlink_file(&target, &link) {
            if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD.0.cast_signed()) {
                return Ok(());
            }
            return Err(error);
        }

        copy_new(
            &HSTRING::from(file.as_path()),
            &HSTRING::from(link.as_path()),
        )
        .expect_err("A dangling symlink occupies the candidate path");
        assert!(link.is_symlink());
        assert!(!target.try_exists()?);

        fs_err::write(&target, "contents")?;
        copy_atomic_sync(&link, &file)?;
        assert!(fs_err::symlink_metadata(&file)?.is_file());
        assert_eq!(fs_err::read_to_string(&file)?, "contents");
        Ok(())
    }

    #[test]
    fn copy_atomic_sync_preserves_alternate_streams() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let destination = tempdir.path().join("destination");
        fs_err::write(&source, "contents")?;
        // The temporary directory may be on a volume without named streams.
        if let Err(error) = fs_err::write(tempdir.path().join("source:extra"), "stream") {
            return match error.kind() {
                io::ErrorKind::Unsupported
                | io::ErrorKind::InvalidFilename
                | io::ErrorKind::InvalidInput => Ok(()),
                _ => Err(error),
            };
        }

        copy_atomic_sync(&source, &destination)?;
        assert_eq!(fs_err::read_to_string(&destination)?, "contents");
        assert_eq!(
            fs_err::read_to_string(tempdir.path().join("destination:extra"))?,
            "stream"
        );
        Ok(())
    }
}
