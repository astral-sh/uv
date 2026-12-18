//! Directory hashing while extracting seekable ZIP archives.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Mutex;

use crate::vendor::CloneableSeekableReader;
use crate::{Error, FileLookup, insecure_no_validate};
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
    BufferedEntry, BufferedSize, DirhashTree, ExtractedEntry, HashedFile, UnhashedFile,
    UnzipOutput, blake3_copy_with_buffer, directory_tree_from_extracted,
};
use crate::archive_path::SanitizedArchivePath;

/// The reader and scratch space reused across ZIP entries in one Rayon job.
struct ExtractionJob<'a> {
    hash_contents: bool,
    skip_validation: bool,
    lookup: Option<&'a FileLookup<'a>>,
    archive: ZipFileReader<AllowStdIo<CloneableSeekableReader>>,
    buffer: Vec<u8>,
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
    lookup: Option<&FileLookup<'_>>,
) -> Result<(Vec<HashedFile>, DirhashTree), Error> {
    let UnzipOutput::Hashed { files, tree } = unzip_inner(reader, target, true, lookup)? else {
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
    lookup: Option<&FileLookup<'_>>,
) -> Result<UnzipOutput, Error> {
    // Parse the central directory once, then clone the archive reader per Rayon job so
    // extraction stays parallel for already-downloaded wheels. AllowStdIo adapts synchronous
    // file I/O to async_zip; extraction itself runs on blocking and Rayon threads.
    let archive = block_on(ZipFileReader::new(AllowStdIo::new(
        CloneableSeekableReader::new(reader),
    )))?;
    let skip_validation = insecure_no_validate();
    let can_link = hash_contents && validate_output_paths(archive.file().entries())?;
    let lookup = lookup.filter(|_| can_link && !skip_validation);
    let directories = Mutex::new(FxHashSet::default());
    // Initialize the threadpool with the user settings.
    initialize_rayon_once();
    // Reuse each reader's buffer across entries instead of allocating it for every file.
    let extracted = (0..archive.file().entries().len())
        .into_par_iter()
        .map_init(
            || ExtractionJob {
                archive: archive.clone(),
                hash_contents,
                skip_validation,
                lookup,
                buffer: Vec::new(),
            },
            |job, file_number| extract_entry(job, file_number, target, &directories),
        );

    if !hash_contents {
        let files = extracted
            .filter_map(|result| match result {
                Ok(Some(ExtractedEntry::Unhashed(path, size))) => {
                    Some(Ok(UnhashedFile::new(path.into_path_buf(), size)))
                }
                Ok(Some(ExtractedEntry::Directory(_)) | None) => None,
                Ok(Some(ExtractedEntry::Hashed(_))) => Some(Err(Error::Io(std::io::Error::other(
                    "seekable ZIP entry was unexpectedly hashed",
                )))),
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
            ExtractedEntry::Unhashed(..) => {
                return Err(Error::Io(std::io::Error::other(
                    "seekable ZIP entry was not hashed",
                )));
            }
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
/// Return whether the paths are safe for hardlinking.
fn validate_output_paths(entries: &[StoredZipEntry]) -> Result<bool, Error> {
    let mut can_link = true;
    let mut paths = FxHashSet::default();
    for (file_number, entry) in entries.iter().enumerate() {
        let file_name = entry_file_name(entry, file_number)?;
        // NTFS streams can also be enabled on Unix mounts. Keep extraction
        // private on every platform if an entry could address a shared fork.
        if crate::archive_path::may_name_stream(file_name) {
            can_link = false;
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
    Ok(can_link)
}

/// Extract a single central-directory entry from a seekable ZIP archive.
fn extract_entry(
    job: &mut ExtractionJob<'_>,
    file_number: usize,
    target: &Path,
    directories: &Mutex<FxHashSet<PathBuf>>,
) -> Result<Option<ExtractedEntry>, Error> {
    let entry = job.archive.file().entries()[file_number].clone();
    let file_name = entry_file_name(&entry, file_number)?;
    let enclosed_name = match SanitizedArchivePath::from_archive_member(file_name) {
        Ok(path) => path,
        Err(_) if job.skip_validation => None,
        Err(err) => return Err(err),
    };
    let Some(enclosed_name) = enclosed_name else {
        warn!("Skipping unsafe file name: {file_name}");
        return Ok(None);
    };

    let path = target.join(enclosed_name.as_path());
    if entry.dir()? {
        create_directory_once(directories, &path)?;
        if job.hash_contents {
            validate_directory_entry(&entry, enclosed_name.as_path(), job.skip_validation)?;
        }
        return Ok(Some(ExtractedEntry::Directory(enclosed_name)));
    }

    if let Some(parent) = path.parent() {
        create_directory_once(directories, parent)?;
    }

    extract_file_entry(job, &entry, file_number, enclosed_name, &path).map(Some)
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
    if directories.insert(path.to_path_buf()) {
        fs_err::create_dir_all(path).map_err(Error::Io)?;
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
) -> Result<ExtractedEntry, Error> {
    let executable = entry
        .unix_permissions()
        .is_some_and(|mode| mode & 0o111 != 0);
    let size = entry.uncompressed_size();
    if let Some(lookup) = job.lookup
        && let Some(size) = BufferedSize::new(size)
    {
        let buffered = block_on(pin!(read_buffered_entry(
            job,
            file_number,
            &enclosed_name,
            size,
        )))?;
        let file = buffered.extract(enclosed_name, path, executable, lookup)?;
        return Ok(ExtractedEntry::Hashed(file));
    }

    let outfile = if job.hash_contents {
        super::archive::create_new_file(path, &enclosed_name)?
    } else {
        fs_err::File::create(path).map_err(Error::Io)?
    };
    let writer = buffered_file_writer(outfile, size);

    // Keep the hashing state out of ordinary extraction, and pin both futures here to avoid
    // moving their large state into `block_on`.
    let (copied, computed_crc32, digest) = if job.hash_contents {
        let (copied, computed_crc32, digest) =
            block_on(pin!(copy_and_hash_entry(job, file_number, writer)))?;
        (copied, computed_crc32, Some(digest))
    } else {
        let (copied, computed_crc32) = block_on(pin!(copy_entry(job, file_number, writer)))?;
        (copied, computed_crc32, None)
    };
    if !job.skip_validation {
        super::archive::validate_file_entry(
            enclosed_name.as_path(),
            copied,
            size,
            computed_crc32,
            entry.crc32(),
        )?;
    }
    #[cfg(unix)]
    if executable {
        super::make_executable(path)?;
    }

    Ok(if let Some(digest) = digest {
        ExtractedEntry::Hashed(HashedFile::new(enclosed_name, size, digest, executable))
    } else {
        ExtractedEntry::Unhashed(enclosed_name, size)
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

/// Return an error for a poisoned directory memoization lock.
fn directory_lock_error() -> Error {
    Error::Io(std::io::Error::other("directory set lock poisoned"))
}

/// Read and validate a small file before looking for a shared copy.
async fn read_buffered_entry<'a>(
    job: &'a mut ExtractionJob<'_>,
    file_number: usize,
    relpath: &SanitizedArchivePath,
    size: BufferedSize,
) -> Result<BufferedEntry<'a>, Error> {
    let mut reader = job.archive.reader_with_entry(file_number).await?;
    BufferedEntry::read(&mut reader, relpath, &mut job.buffer, size).await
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

    use async_zip::base::read::seek::ZipFileReader;
    use async_zip::base::write::ZipFileWriter;
    use async_zip::{Compression, ZipEntryBuilder};
    use futures::executor::block_on;

    use crate::{Error, unzip_and_hash};

    /// Reusing a payload must preserve the directory hash. A failed link still writes
    /// a private file, and large entries bypass the callback.
    #[test]
    fn link_small_entries() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wheel = dir.path().join("wheel.zip");
        let mut writer = ZipFileWriter::new(Vec::new());
        for (name, bytes, mode) in [
            ("pkg/hit", b"shared".as_slice(), 0o644),
            ("pkg/miss", b"private".as_slice(), 0o755),
            ("pkg/large", &[0; 65536], 0o644),
        ] {
            let entry =
                ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
            block_on(writer.write_entry_whole(entry, bytes))?;
        }
        fs_err::write(&wheel, block_on(writer.close())?)?;

        let source = dir.path().join("source");
        let (files, original) = unzip_and_hash(fs_err::File::open(&wheel)?, &source, None)?;
        let shared = files
            .iter()
            .find(|file| file.path() == Path::new("pkg/hit"))
            .expect("missing shared file");
        let target = dir.path().join("target");
        let (files, tree) = unzip_and_hash(
            fs_err::File::open(&wheel)?,
            &target,
            Some(&|file| {
                assert_ne!(file.path(), Path::new("pkg/large"));
                Some(if file.object_digest_hex() == shared.object_digest_hex() {
                    source.join(shared.path())
                } else {
                    source.join("missing")
                })
            }),
        )?;
        assert_eq!(tree.hash(), original.hash());
        for file in files {
            let hit = file.path() == Path::new("pkg/hit");
            assert_eq!(file.is_linked(), hit);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;

                let src = fs_err::metadata(source.join(file.path()))?;
                let dst = fs_err::metadata(target.join(file.path()))?;
                assert_eq!((src.dev(), src.ino()) == (dst.dev(), dst.ino()), hit);
                let executable = file.path() == Path::new("pkg/miss");
                assert_eq!(file.is_executable(), executable);
                assert_eq!(dst.mode() & 0o111, if executable { 0o111 } else { 0 });
            }
            assert_eq!(
                fs_err::read(target.join(file.path()))?,
                fs_err::read(source.join(file.path()))?
            );
        }
        Ok(())
    }

    /// Pre-create the destination to simulate an alias that passed the path checks.
    #[test_case::test_case(1024; "buffered")]
    #[test_case::test_case(crate::dirhash::HASH_BUFFER_SIZE; "direct")]
    fn reject_existing_output(size: usize) -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wheel = dir.path().join("wheel.zip");
        let mut writer = ZipFileWriter::new(Vec::new());
        let entry = ZipEntryBuilder::new("module.py".into(), Compression::Stored);
        let payload = vec![0; size];
        block_on(writer.write_entry_whole(entry, &payload))?;
        fs_err::write(&wheel, block_on(writer.close())?)?;
        let cached = dir.path().join("cached");
        fs_err::write(&cached, &payload)?;

        let existing = dir.path().join("module.py");
        fs_err::write(&existing, b"original")?;
        let looked_up = AtomicBool::new(false);
        let result = unzip_and_hash(
            fs_err::File::open(&wheel)?,
            dir.path(),
            Some(&|_| {
                looked_up.store(true, Ordering::Relaxed);
                Some(cached.clone())
            }),
        );
        assert_eq!(
            looked_up.load(Ordering::Relaxed),
            size < crate::dirhash::HASH_BUFFER_SIZE
        );
        assert_eq!(fs_err::read(cached)?, payload);
        assert!(
            matches!(result, Err(Error::DuplicateOutputPath { path }) if path == Path::new("module.py"))
        );
        assert_eq!(fs_err::read(existing)?, b"original");
        Ok(())
    }

    /// A bounded read can detect an overflow without knowing the exact size.
    #[test]
    fn reject_understated_size_before_linking() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wheel = dir.path().join("wheel.zip");
        let mut writer = ZipFileWriter::new(Vec::new());
        let entry = ZipEntryBuilder::new("pkg/file".into(), Compression::Deflate);
        block_on(writer.write_entry_whole(entry, b"payload"))?;
        let mut bytes = block_on(writer.close())?;
        // Understate the size in both headers, leaving the compressed bytes intact.
        let central = bytes
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("missing central header");
        bytes[22..26].copy_from_slice(&2u32.to_le_bytes());
        bytes[central + 24..central + 28].copy_from_slice(&2u32.to_le_bytes());
        fs_err::write(&wheel, bytes)?;

        let result = unzip_and_hash(fs_err::File::open(&wheel)?, dir.path(), Some(&|_| None));
        assert!(
            matches!(result, Err(Error::UncompressedSizeExceeded { path, expected: 2 }) if path == Path::new("pkg/file"))
        );
        assert!(!dir.path().join("pkg/file").exists());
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
        let result = unzip_and_hash(
            fs_err::File::open(&wheel)?,
            dir.path(),
            Some(&|_| {
                called.store(true, Ordering::Relaxed);
                None
            }),
        );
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
        let bytes = block_on(writer.close())?;
        let archive = block_on(ZipFileReader::new(futures::io::Cursor::new(&bytes)))?;
        assert!(!super::validate_output_paths(archive.file().entries())?);
        fs_err::write(&wheel, &bytes)?;

        // Some filesystems reject the stream. Either way, no entry may be linked.
        let _ = unzip_and_hash(
            fs_err::File::open(&wheel)?,
            dir.path(),
            Some(&|_| panic!("attempted to link an entry in a wheel with an alternate stream")),
        );
        Ok(())
    }
}
