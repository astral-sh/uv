//! Directory hashing while extracting seekable ZIP archives.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Mutex;

use crate::vendor::CloneableSeekableReader;
use crate::{Error, LinkExtractedFile, insecure_no_validate};
use async_zip::StoredZipEntry;
use async_zip::base::read::seek::ZipFileReader;
use async_zip::error::ZipError;
use futures::executor::block_on;
use futures::io::{AllowStdIo, AsyncReadExt, AsyncWriteExt};
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use tokio_util::compat::{FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};
use tracing::warn;
use uv_threads::initialize_rayon_once;

use super::{
    DirhashTree, HashedFile, UnhashedFile, UnzipOutput, blake3_copy_with_buffer,
    directory_tree_from_extracted,
};
use crate::archive_path::SanitizedArchivePath;

/// The reader and scratch space reused across ZIP entries in one Rayon job.
struct ExtractionJob<'a> {
    link: Option<&'a LinkExtractedFile<'a>>,
    archive: ZipFileReader<AllowStdIo<CloneableSeekableReader>>,
    buffer: Vec<u8>,
}

/// A successfully extracted file, or an explicit directory that can affect the digest.
enum ExtractedEntry {
    Unhashed(UnhashedFile),
    Hashed(HashedFile),
    Directory(SanitizedArchivePath),
}

/// Unzip a `.zip` archive into the target directory.
pub(crate) fn unzip(reader: fs_err::File, target: &Path) -> Result<Vec<UnhashedFile>, Error> {
    let UnzipOutput::Unhashed(files) = unzip_inner(reader, target, false, None)? else {
        return Err(Error::Io(std::io::Error::other(
            "seekable ZIP hash tree was unexpectedly computed",
        )));
    };
    Ok(files)
}

/// Unzip a `.zip` archive into the target directory while computing a hash tree of the extracted
/// files.
///
/// Returns the list of unpacked files and their sizes, along with a hash tree containing the
/// canonicalized extracted file paths, contents, and empty directories.
pub(crate) fn unzip_and_hash(
    reader: fs_err::File,
    target: &Path,
    link: Option<&LinkExtractedFile<'_>>,
) -> Result<(Vec<HashedFile>, DirhashTree), Error> {
    let UnzipOutput::Hashed { files, tree } = unzip_inner(reader, target, true, link)? else {
        return Err(Error::Io(std::io::Error::other(
            "seekable ZIP hash tree was not computed",
        )));
    };
    Ok((files, tree))
}

fn unzip_inner(
    reader: fs_err::File,
    target: &Path,
    hash_contents: bool,
    link: Option<&LinkExtractedFile<'_>>,
) -> Result<UnzipOutput, Error> {
    // Parse the central directory once, then clone the archive reader per Rayon job so
    // extraction stays parallel for already-downloaded wheels. AllowStdIo adapts synchronous
    // file I/O to async_zip; extraction itself runs on blocking and Rayon threads.
    let archive = block_on(ZipFileReader::new(AllowStdIo::new(
        CloneableSeekableReader::new(reader),
    )))?;
    let mut link = link;
    if hash_contents {
        validate_output_paths(archive.file().entries(), &mut link)?;
    }

    let directories = Mutex::new(FxHashSet::default());
    let skip_validation = insecure_no_validate();
    // Initialize the threadpool with the user settings.
    initialize_rayon_once();
    // Reuse each reader's buffer across entries instead of allocating it for every file.
    let extracted = (0..archive.file().entries().len())
        .into_par_iter()
        .map_init(
            || ExtractionJob {
                archive: archive.clone(),
                link,
                buffer: Vec::new(),
            },
            |job, file_number| {
                extract_entry(
                    job,
                    file_number,
                    target,
                    &directories,
                    skip_validation,
                    hash_contents,
                )
            },
        );

    if !hash_contents {
        let files = extracted
            .filter_map(|result| match result {
                Ok(Some(ExtractedEntry::Unhashed(file))) => Some(Ok(file)),
                Ok(Some(ExtractedEntry::Directory(_)) | None) => None,
                Ok(Some(ExtractedEntry::Hashed(_))) => unreachable!("hashing is disabled"),
                Err(err) => Some(Err(err)),
            })
            .collect::<Result<_, Error>>()?;
        return Ok(UnzipOutput::Unhashed(files));
    }

    let extracted = extracted
        // Filter out skipped dangerous paths, then collect files and directory candidates.
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, Error>>()?;

    let mut hashed_files = Vec::with_capacity(extracted.len());
    let mut digest_directories = FxHashSet::default();
    for extracted in extracted {
        match extracted {
            ExtractedEntry::Unhashed(_) => unreachable!("hashing is enabled"),
            ExtractedEntry::Hashed(file) => hashed_files.push(file),
            ExtractedEntry::Directory(path) => {
                digest_directories.insert(path);
            }
        }
    }
    let tree = directory_tree_from_extracted(&hashed_files, &digest_directories)?;
    Ok(UnzipOutput::Hashed {
        files: hashed_files,
        tree,
    })
}

/// Reject entries that would write to the same sanitized output path.
///
/// Duplicate paths can otherwise race to determine which contents are persisted or hashed.
fn validate_output_paths(
    entries: &[StoredZipEntry],
    link: &mut Option<&LinkExtractedFile<'_>>,
) -> Result<(), Error> {
    let mut paths = FxHashSet::default();
    for (file_number, entry) in entries.iter().enumerate() {
        let file_name = entry_file_name(entry, file_number)?;
        // NTFS streams can also be enabled on Unix mounts. Keep extraction
        // private on every platform if an entry could address a shared fork.
        if link.is_some() && crate::archive_path::may_name_stream(file_name) {
            *link = None;
        }
        let Ok(Some(path)) = SanitizedArchivePath::from_archive_member(file_name) else {
            continue;
        };
        if !paths.insert(path.clone()) {
            return Err(Error::DuplicateOutputPath {
                path: path.into_path_buf(),
            });
        }
    }
    Ok(())
}

/// Extract a single central-directory entry from a seekable ZIP archive.
fn extract_entry(
    job: &mut ExtractionJob<'_>,
    file_number: usize,
    target: &Path,
    directories: &Mutex<FxHashSet<PathBuf>>,
    skip_validation: bool,
    hash_contents: bool,
) -> Result<Option<ExtractedEntry>, Error> {
    let entry = job.archive.file().entries()[file_number].clone();
    let file_name = entry_file_name(&entry, file_number)?;
    let enclosed_name = match SanitizedArchivePath::from_archive_member(file_name) {
        Ok(path) => path,
        Err(_) if skip_validation => None,
        Err(err) => return Err(err),
    };
    let Some(enclosed_name) = enclosed_name else {
        warn!("Skipping unsafe file name: {file_name}");
        return Ok(None);
    };

    let path = target.join(enclosed_name.as_path());
    if entry.dir()? {
        create_directory_once(directories, &path)?;
        if hash_contents {
            validate_directory_entry(&entry, enclosed_name.as_path(), skip_validation)?;
        }
        return Ok(Some(ExtractedEntry::Directory(enclosed_name)));
    }

    if let Some(parent) = path.parent() {
        create_directory_once(directories, parent)?;
    }

    extract_file_entry(
        job,
        &entry,
        file_number,
        enclosed_name,
        &path,
        skip_validation,
        hash_contents,
    )
    .map(Some)
}

/// Return an entry file name from the central directory.
fn entry_file_name(entry: &StoredZipEntry, file_number: usize) -> Result<&str, Error> {
    match entry.filename().as_str() {
        Ok(file_name) => Ok(file_name),
        Err(ZipError::StringNotUtf8) => Err(Error::CentralDirectoryEntryNotUtf8 {
            index: file_number as u64,
        }),
        Err(err) => Err(err.into()),
    }
}

/// Create a directory once across parallel extraction workers.
fn create_directory_once(
    directories: &Mutex<FxHashSet<PathBuf>>,
    path: &Path,
) -> Result<(), Error> {
    let mut directories = directories.lock().map_err(|_| directory_lock_error())?;
    if !directories.contains(path) {
        fs_err::create_dir_all(path).map_err(Error::Io)?;
        directories.insert(path.to_path_buf());
    }

    Ok(())
}

/// Validate the metadata for a directory entry.
fn validate_directory_entry(
    entry: &StoredZipEntry,
    path: &Path,
    skip_validation: bool,
) -> Result<(), Error> {
    if skip_validation {
        return Ok(());
    }

    if entry.crc32() != 0 {
        return Err(Error::BadCrc32 {
            path: path.to_path_buf(),
            computed: 0,
            expected: entry.crc32(),
        });
    }

    if entry.uncompressed_size() != 0 {
        return Err(Error::BadUncompressedSize {
            path: path.to_path_buf(),
            computed: 0,
            expected: entry.uncompressed_size(),
        });
    }

    Ok(())
}

/// Extract a regular file entry and return its digest metadata.
fn extract_file_entry(
    job: &mut ExtractionJob<'_>,
    entry: &StoredZipEntry,
    file_number: usize,
    enclosed_name: SanitizedArchivePath,
    path: &Path,
    skip_validation: bool,
    hash_contents: bool,
) -> Result<ExtractedEntry, Error> {
    let executable = entry
        .unix_permissions()
        .is_some_and(|mode| mode & 0o111 != 0);
    // A small entry fits in the existing copy buffer. Read one extra byte to
    // detect excess output even if a malicious header understates the size.
    if let Some(link) = job.link
        && !skip_validation
        && entry.uncompressed_size() < super::HASH_BUFFER_SIZE as u64
    {
        let size = entry.uncompressed_size();
        let limit = usize::try_from(size + 1).expect("small entry fits in memory");
        job.buffer.resize(super::HASH_BUFFER_SIZE, 0);
        let (copied, crc) = block_on(pin!(async {
            let mut file = job.archive.reader_with_entry(file_number).await?;
            let copied =
                super::read_exact_or_eof(pin!((&mut file).compat()), &mut job.buffer[..limit])
                    .await
                    .map_err(Error::io_or_zip)?;
            Ok::<_, Error>((copied, file.compute_hash()))
        }))?;
        validate_file_entry(
            enclosed_name.as_path(),
            copied as u64,
            size,
            crc,
            entry.crc32(),
            false,
        )?;
        let bytes = &job.buffer[..copied];
        let mut file = HashedFile::new(enclosed_name, size, blake3::hash(bytes), executable);
        if link(&file, path) {
            // The object key already includes executable status. Never change
            // permissions on a shared inode.
            file.mark_linked();
        } else {
            use std::io::Write;

            fs_err::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(Error::Io)?
                .write_all(bytes)
                .map_err(Error::Io)?;
            #[cfg(unix)]
            preserve_executable_bit(path, entry.unix_permissions())?;
        }
        return Ok(ExtractedEntry::Hashed(file));
    }
    let outfile = if hash_contents {
        fs_err::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    } else {
        fs_err::File::create(path)
    }
    .map_err(Error::Io)?;
    let size = entry.uncompressed_size();
    let writer = buffered_file_writer(outfile, size);

    // Keep the hashing state out of ordinary extraction, and pin both futures here to avoid
    // moving their large state into `block_on`.
    let (copied, computed_crc32, digest) = if hash_contents {
        let (copied, computed_crc32, digest) =
            block_on(pin!(copy_and_hash_entry(job, file_number, writer)))?;
        (copied, computed_crc32, Some(digest))
    } else {
        let (copied, computed_crc32) = block_on(pin!(copy_entry(job, file_number, writer)))?;
        (copied, computed_crc32, None)
    };
    validate_file_entry(
        enclosed_name.as_path(),
        copied,
        size,
        computed_crc32,
        entry.crc32(),
        skip_validation,
    )?;
    #[cfg(unix)]
    preserve_executable_bit(path, entry.unix_permissions())?;

    Ok(if let Some(digest) = digest {
        ExtractedEntry::Hashed(HashedFile::new(enclosed_name, size, digest, executable))
    } else {
        ExtractedEntry::Unhashed(UnhashedFile::new(enclosed_name.into_path_buf(), size))
    })
}

/// Build a buffered writer sized for the expected entry contents.
fn buffered_file_writer(file: fs_err::File, size: u64) -> std::io::BufWriter<fs_err::File> {
    if let Ok(size) = usize::try_from(size) {
        std::io::BufWriter::with_capacity(std::cmp::min(size, 1024 * 1024), file)
    } else {
        std::io::BufWriter::new(file)
    }
}

/// Validate the copied size and CRC for a file entry.
fn validate_file_entry(
    path: &Path,
    copied: u64,
    expected_size: u64,
    computed_crc32: u32,
    expected_crc32: u32,
    skip_validation: bool,
) -> Result<(), Error> {
    if skip_validation {
        return Ok(());
    }

    if copied != expected_size {
        return Err(Error::BadUncompressedSize {
            path: path.to_path_buf(),
            computed: copied,
            expected: expected_size,
        });
    }

    if computed_crc32 != expected_crc32 {
        return Err(Error::BadCrc32 {
            path: path.to_path_buf(),
            computed: computed_crc32,
            expected: expected_crc32,
        });
    }

    Ok(())
}

#[cfg(unix)]
/// Preserve executable permissions according to pip's wheel extraction behavior.
fn preserve_executable_bit(path: &Path, unix_permissions: Option<u16>) -> Result<(), Error> {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    let Some(mode) = unix_permissions else {
        return Ok(());
    };

    // https://github.com/pypa/pip/blob/3898741e29b7279e7bffe044ecfbe20f6a438b1e/src/pip/_internal/utils/unpacking.py#L88-L100
    if mode & 0o111 == 0 {
        return Ok(());
    }

    let permissions = fs_err::metadata(path).map_err(Error::Io)?.permissions();
    if permissions.mode() & 0o111 == 0o111 {
        return Ok(());
    }

    fs_err::set_permissions(path, Permissions::from_mode(permissions.mode() | 0o111))
        .map_err(Error::Io)
}

/// Return an error for a poisoned directory memoization lock.
fn directory_lock_error() -> Error {
    Error::Io(std::io::Error::other("directory set lock poisoned"))
}

/// Copy an entry without computing a content digest.
async fn copy_entry(
    job: &mut ExtractionJob<'_>,
    file_number: usize,
    writer: std::io::BufWriter<fs_err::File>,
) -> Result<(u64, u32), Error> {
    let mut file = job.archive.reader_with_entry(file_number).await?;
    let mut writer = AllowStdIo::new(writer);

    let mut copied = 0;
    let buffer = &mut job.buffer;
    buffer.resize(128 * 1024, 0);
    loop {
        let read = file.read(buffer).await.map_err(Error::io_or_zip)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read]).await.map_err(Error::Io)?;
        copied += read as u64;
    }
    writer.flush().await.map_err(Error::Io)?;
    Ok((copied, file.compute_hash()))
}

/// Copy an entry while hashing the same uncompressed bytes written to disk.
async fn copy_and_hash_entry(
    job: &mut ExtractionJob<'_>,
    file_number: usize,
    writer: std::io::BufWriter<fs_err::File>,
) -> Result<(u64, u32, blake3::Hash), Error> {
    let mut file = job.archive.reader_with_entry(file_number).await?;
    let mut writer = AllowStdIo::new(writer);
    let (copied, digest) = blake3_copy_with_buffer(
        (&mut file).compat(),
        (&mut writer).compat_write(),
        &mut job.buffer,
    )
    .await
    .map_err(Error::io_or_zip)?;
    Ok((copied, file.compute_hash(), digest))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_zip::base::write::ZipFileWriter;
    use async_zip::{Compression, ZipEntryBuilder};
    use futures::executor::block_on;

    use crate::{Error, unzip_and_hash, unzip_and_hash_with_links};

    /// Reusing a payload must preserve the directory hash. A declined link still writes
    /// a private file, and large entries bypass the callback.
    #[test]
    fn link_small_entries() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wheel = dir.path().join("wheel.zip");
        let mut writer = ZipFileWriter::new(Vec::new());
        for (name, bytes) in [
            ("pkg/hit", b"shared".as_slice()),
            ("pkg/miss", b"private".as_slice()),
            ("pkg/large", &[0; 65536]),
        ] {
            let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
            block_on(writer.write_entry_whole(entry, bytes))?;
        }
        fs_err::write(&wheel, block_on(writer.close())?)?;

        let source = dir.path().join("source");
        let (files, original) = unzip_and_hash(fs_err::File::open(&wheel)?, &source)?;
        let shared = files
            .iter()
            .find(|file| file.path() == Path::new("pkg/hit"))
            .expect("missing shared file");
        let target = dir.path().join("target");
        let (files, tree) =
            unzip_and_hash_with_links(fs_err::File::open(&wheel)?, &target, &|file, path| {
                assert_ne!(file.path(), Path::new("pkg/large"));
                file.object_digest_hex() == shared.object_digest_hex()
                    && fs_err::hard_link(source.join(shared.path()), path).is_ok()
            })?;
        assert_eq!(tree.hash(), original.hash());
        for file in files {
            assert_eq!(file.is_linked(), file.path() == Path::new("pkg/hit"));
            assert_eq!(
                fs_err::read(target.join(file.path()))?,
                fs_err::read(source.join(file.path()))?
            );
        }
        Ok(())
    }

    /// A cached object cannot bypass validation of the bytes in the ZIP.
    #[test]
    fn validate_before_linking() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wheel = dir.path().join("wheel.zip");
        let mut writer = ZipFileWriter::new(Vec::new());
        let entry = ZipEntryBuilder::new("pkg/file".into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, b"payload"))?;
        let mut bytes = block_on(writer.close())?;
        let start = bytes
            .windows(7)
            .position(|w| w == b"payload")
            .expect("missing stored payload");
        bytes[start] ^= 1;
        fs_err::write(&wheel, bytes)?;

        let called = AtomicBool::new(false);
        let result = unzip_and_hash_with_links(fs_err::File::open(&wheel)?, dir.path(), &|_, _| {
            called.store(true, Ordering::Relaxed);
            false
        });
        assert!(matches!(result, Err(Error::BadCrc32 { .. })));
        assert!(!called.load(Ordering::Relaxed));
        Ok(())
    }

    /// An alternate stream must disable linking even for the base file.
    #[test_case::test_case("pkg/file:stream"; "alternate stream")]
    #[test_case::test_case("pkg/file/..namedfork/rsrc"; "resource fork")]
    fn alternate_stream_disables_linking(stream: &str) -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wheel = dir.path().join("wheel.zip");
        let mut writer = ZipFileWriter::new(Vec::new());
        for name in ["pkg/file", stream] {
            let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
            block_on(writer.write_entry_whole(entry, b"payload"))?;
        }
        fs_err::write(&wheel, block_on(writer.close())?)?;

        // Some filesystems reject the stream. Either way, no entry may be linked.
        let _ = unzip_and_hash_with_links(fs_err::File::open(&wheel)?, dir.path(), &|_, _| {
            panic!("attempted to link an entry in a wheel with an alternate stream")
        });
        Ok(())
    }
}
