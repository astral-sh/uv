use std::fs::Metadata;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use fs_err::os::windows::fs::OpenOptionsExt;
use windows::Wdk::Storage::FileSystem::{
    FILE_EA_INFORMATION, FileEaInformation, NtQueryInformationFile,
};
use windows::Win32::Foundation::{HANDLE, STATUS_SUCCESS};
use windows::Win32::Security::{
    ATTRIBUTE_SECURITY_INFORMATION, GetKernelObjectSecurity, PSECURITY_DESCRIPTOR,
    SECURITY_DESCRIPTOR_RELATIVE,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_TEMPORARY, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STREAM_INFO, FileStreamInfo,
    GetFileInformationByHandleEx,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;

use crate::{TempPath, verbatim_path};

// For large files, CopyFileExW's higher throughput outweighs the cost of reopening the file.
const NATIVE_COPY_MIN_SIZE: u64 = 1024 * 1024;

pub(super) fn copy_to_tempfile(
    from: &Path,
    parent: &Path,
    size_hint: Option<u64>,
) -> io::Result<TempPath> {
    let (file, path) = tempfile::Builder::new()
        .make_in(verbatim_path(parent), create_new)?
        .into_parts();
    let result = copy_into(from, &file, size_hint);
    // Close the handle before the path guard tries to remove a failed copy.
    drop(file);
    result?;
    Ok(path)
}

fn create_new(path: &Path) -> io::Result<fs_err::File> {
    // CopyFileExW can succeed on a dangling symlink even with COPY_FILE_FAIL_IF_EXISTS.
    // Reserve the name exclusively and deny deletion while the native fallback reopens it.
    fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .attributes(FILE_ATTRIBUTE_TEMPORARY.0)
        .open(path)
}

fn copy_into(from: &Path, file: &fs_err::File, size_hint: Option<u64>) -> io::Result<()> {
    // A stale size can safely select CopyFileExW. Check the open handle before
    // copying the data ourselves, since the file may have changed or be a symlink.
    if size_hint.is_none_or(|size| size < NATIVE_COPY_MIN_SIZE) {
        let source = fs_err::File::open(from)?;
        if let Ok(metadata) = source.metadata()
            && metadata.len() < NATIVE_COPY_MIN_SIZE
            && can_set_write_time(metadata.last_write_time())
            && let Ok(modified) = metadata.modified()
            && can_copy_data(&source, &metadata)
        {
            io::copy(&mut source.file(), &mut file.file())?;
            // CopyFileExW preserves the modification time, but leaves creation and
            // access times to the new file.
            return file.set_modified(modified);
        }
    }

    fs_err::copy(from, file.path())?;
    Ok(())
}

// A filesystem without write times reports zero. Windows also reserves negative
// values for controlling timestamp updates. Leave those cases to CopyFileExW.
fn can_set_write_time(time: u64) -> bool {
    time.cast_signed() > 0
}

/// Only bypass `CopyFileExW` when the unnamed data stream and modification time suffice.
/// Any unsupported query or larger result requires the native copy.
fn can_copy_data(source: &fs_err::File, metadata: &Metadata) -> bool {
    // TempPath::persist resets the file attributes to FILE_ATTRIBUTE_NORMAL.
    let ordinary = FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_READONLY;
    if !metadata.is_file() || metadata.file_attributes() & !ordinary.0 != 0 {
        return false;
    }

    let handle = HANDLE(source.as_raw_handle());
    // Leave room for the variable-length stream name, aligned as FILE_STREAM_INFO.
    let mut streams = [FILE_STREAM_INFO::default(); 2];
    let mut ea = FILE_EA_INFORMATION::default();
    let mut status = IO_STATUS_BLOCK::default();
    let mut security = SECURITY_DESCRIPTOR_RELATIVE::default();
    let mut needed = 0;
    // SAFETY: The source owns a synchronous handle throughout these calls. Each
    // output buffer is aligned for its information class and passed with its size.
    #[expect(unsafe_code)]
    unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStreamInfo,
            streams.as_mut_ptr().cast(),
            u32::try_from(size_of_val(&streams)).expect("buffer size fits in u32"),
        ).is_ok()
            && streams[0].NextEntryOffset == 0
            // The unnamed stream is "::$DATA" in UTF-16. Named streams are longer.
            && streams[0].StreamNameLength == 14
            && NtQueryInformationFile(
                handle,
                &raw mut status,
                (&raw mut ea).cast(),
                u32::try_from(size_of_val(&ea)).expect("buffer size fits in u32"),
                FileEaInformation,
            ) == STATUS_SUCCESS
            && ea.EaSize == 0
            // A resource attribute would require a SACL after the descriptor.
            && GetKernelObjectSecurity(
                handle,
                ATTRIBUTE_SECURITY_INFORMATION.0,
                Some(PSECURITY_DESCRIPTOR((&raw mut security).cast())),
                u32::try_from(size_of_val(&security)).expect("buffer size fits in u32"),
                &raw mut needed,
            ).is_ok()
            && security.Sacl == 0
    }
}

#[cfg(test)]
mod tests {
    use std::io::Seek;
    use std::time::{Duration, SystemTime};

    use test_case::test_case;
    use windows::Wdk::Storage::FileSystem::{NtQueryEaFile, NtSetEaFile};
    use windows::Win32::Foundation::{
        ERROR_PRIVILEGE_NOT_HELD, STATUS_EAS_NOT_SUPPORTED, STATUS_INVALID_DEVICE_REQUEST,
        STATUS_NOT_SUPPORTED,
    };

    use super::*;
    use crate::copy_atomic_sync;

    #[test_case(NATIVE_COPY_MIN_SIZE - 1, None, false; "below cutoff")]
    #[test_case(NATIVE_COPY_MIN_SIZE, None, true; "at cutoff")]
    #[test_case(1, Some(1), false; "small file with traversal size")]
    #[test_case(1, Some(NATIVE_COPY_MIN_SIZE), true; "file shrank")]
    #[test_case(NATIVE_COPY_MIN_SIZE, Some(1), true; "file grew")]
    fn copy_into_selects_native_copy_by_size(
        size: u64,
        size_hint: Option<u64>,
        native: bool,
    ) -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let destination = tempdir.path().join("destination");
        let contents = vec![0xab; usize::try_from(size).expect("test file size fits in usize")];
        fs_err::write(&source, &contents)?;

        // Some filesystems require a native copy even for small files.
        if !native {
            let input = fs_err::File::open(&source)?;
            let Ok(metadata) = input.metadata() else {
                return Ok(());
            };
            if !can_set_write_time(metadata.last_write_time()) || !can_copy_data(&input, &metadata)
            {
                return Ok(());
            }
        }

        let mut file = create_new(&destination)?;
        copy_into(&source, &file, size_hint)?;
        // Only writing through the reserved handle advances its file pointer.
        // CopyFileExW opens a separate handle to the same destination.
        assert_eq!(file.stream_position()?, if native { 0 } else { size });
        drop(file);
        assert_eq!(fs_err::read(&destination)?, contents);
        Ok(())
    }

    #[test]
    fn write_time_must_be_positive() {
        assert!(!can_set_write_time(0));
        assert!(!can_set_write_time(u64::MAX));
        assert!(!can_set_write_time(u64::MAX - 1));
        assert!(can_set_write_time(1));
        assert!(can_set_write_time(i64::MAX.cast_unsigned()));
    }

    #[test]
    fn copy_atomic_sync_normalizes_source_paths() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let dir = dunce::simplified(tempdir.path());
        let destination = dir.join("destination");
        fs_err::write(dir.join("source"), "contents")?;

        // Win32 strips trailing dots and spaces unless the caller opted into a verbatim path.
        copy_atomic_sync(dir.join("source."), &destination)?;
        assert_eq!(fs_err::read_to_string(&destination)?, "contents");
        copy_atomic_sync(dir.join("source "), &destination)?;
        assert_eq!(fs_err::read_to_string(&destination)?, "contents");
        Ok(())
    }

    #[test]
    fn copy_atomic_sync_preserves_modified_time() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let destination = tempdir.path().join("destination");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs_err::write(&source, "contents")?;
        fs_err::OpenOptions::new()
            .write(true)
            .open(&source)?
            .set_modified(modified)?;

        copy_atomic_sync(&source, &destination)?;
        assert_eq!(fs_err::metadata(&destination)?.modified()?, modified);
        Ok(())
    }

    #[test]
    fn copy_atomic_sync_rejects_embedded_nul() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let destination = tempdir.path().join("destination");
        fs_err::write(&source, "contents")?;
        fs_err::write(&destination, "original")?;

        let error =
            copy_atomic_sync(tempdir.path().join("source\0suffix"), &destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs_err::read_to_string(&destination)?, "original");

        let error =
            copy_atomic_sync(&source, tempdir.path().join("destination\0suffix")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs_err::read_to_string(&destination)?, "original");
        Ok(())
    }

    #[test]
    fn create_new_rejects_existing_file() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let candidate = tempdir.path().join("candidate");
        fs_err::write(&candidate, "original")?;

        let error = create_new(&candidate).unwrap_err();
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

        create_new(&link).expect_err("A dangling symlink occupies the candidate path");
        assert!(link.is_symlink());
        assert!(!target.try_exists()?);

        fs_err::write(&target, "contents")?;
        copy_atomic_sync(&link, &file)?;
        assert!(fs_err::symlink_metadata(&file)?.is_file());
        assert_eq!(fs_err::read_to_string(&file)?, "contents");
        Ok(())
    }

    #[test]
    fn copy_atomic_sync_preserves_extended_attributes() -> io::Result<()> {
        let tempdir = tempfile::tempdir()?;
        let source = tempdir.path().join("source");
        let destination = tempdir.path().join("destination");
        fs_err::write(&source, "contents")?;

        // Set an EA without adding a named stream, which would itself force a native copy.
        // FILE_FULL_EA_INFORMATION is DWORD-aligned: next offset, flags, name length,
        // value length, then the NUL-terminated name and the value.
        let attribute = [
            0u32,
            u32::from_le_bytes([0, 2, 1, 0]),
            u32::from_le_bytes(*b"UV\0x"),
        ];
        let file = fs_err::OpenOptions::new().write(true).open(&source)?;
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: The synchronous file and the single, aligned EA record live through the call.
        #[expect(unsafe_code)]
        let result = unsafe {
            NtSetEaFile(
                HANDLE(file.as_raw_handle()),
                &raw mut status,
                attribute.as_ptr().cast(),
                u32::try_from(size_of_val(&attribute)).expect("buffer size fits in u32"),
            )
        };
        if matches!(
            result,
            STATUS_EAS_NOT_SUPPORTED | STATUS_NOT_SUPPORTED | STATUS_INVALID_DEVICE_REQUEST
        ) {
            return Ok(());
        }
        assert_eq!(result, STATUS_SUCCESS);
        drop(file);

        copy_atomic_sync(&source, &destination)?;
        assert_eq!(fs_err::read_to_string(&destination)?, "contents");

        // Query just UV so other attributes on the destination don't affect the result.
        let name = [0u32, u32::from_le_bytes(*b"\x02UV\0")];
        let mut copied = [0u32; 3];
        let file = fs_err::File::open(&destination)?;
        // SAFETY: The synchronous handle, FILE_GET_EA_INFORMATION filter and writable
        // output buffer are valid for the call. Both buffers are DWORD-aligned.
        #[expect(unsafe_code)]
        let result = unsafe {
            NtQueryEaFile(
                HANDLE(file.as_raw_handle()),
                &raw mut status,
                copied.as_mut_ptr().cast(),
                u32::try_from(size_of_val(&copied)).expect("buffer size fits in u32"),
                true,
                Some(name.as_ptr().cast()),
                u32::try_from(size_of_val(&name)).expect("buffer size fits in u32"),
                None,
                true,
            )
        };
        assert_eq!(result, STATUS_SUCCESS);
        assert_eq!(copied, attribute);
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
