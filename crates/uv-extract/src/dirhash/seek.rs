//! Directory hashing while extracting seekable ZIP archives.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Mutex;

use crate::vendor::CloneableSeekableReader;
use crate::{Error, insecure_no_validate};
use async_zip::StoredZipEntry;
use async_zip::base::read::seek::ZipFileReader;
use async_zip::error::ZipError;
use futures::executor::block_on;
use futures::io::{AllowStdIo, AsyncReadExt, AsyncWriteExt};
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use tokio_util::compat::{FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};
use tracing::warn;
use uv_preview::ZipBackend;
use uv_threads::initialize_rayon_once;
use zip_codec::{IndexedEntry, Limits, Member, MemberPayload, ZipArchive};

use super::{
    DirhashTree, HashedFile, UnhashedFile, UnzipOutput, blake3_copy, directory_tree_from_extracted,
};
use crate::archive_path::SanitizedArchivePath;

/// A successfully extracted file, or an explicit directory that can affect the digest.
enum ExtractedEntry {
    File {
        path: SanitizedArchivePath,
        size: u64,
        digest: Option<blake3::Hash>,
        executable: bool,
    },
    Directory(SanitizedArchivePath),
}

/// Unzip a `.zip` archive into the target directory.
pub(crate) fn unzip(reader: fs_err::File, target: &Path) -> Result<Vec<UnhashedFile>, Error> {
    let UnzipOutput::Unhashed(files) = unzip_inner(reader, target, false)? else {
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
) -> Result<(Vec<HashedFile>, DirhashTree), Error> {
    let UnzipOutput::Hashed { files, tree } = unzip_inner(reader, target, true)? else {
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
) -> Result<UnzipOutput, Error> {
    if ZipBackend::current() == ZipBackend::ZipCodec {
        return unzip_codec(reader, target, hash_contents);
    }
    // Parse the central directory once, then clone the archive reader per Rayon job so
    // extraction stays parallel for already-downloaded wheels. AllowStdIo adapts synchronous
    // file I/O to async_zip; extraction itself runs on blocking and Rayon threads.
    let archive = block_on(ZipFileReader::new(AllowStdIo::new(
        CloneableSeekableReader::new(reader),
    )))?;
    if hash_contents {
        validate_unique_output_paths(archive.file().entries())?;
    }

    let directories = Mutex::new(FxHashSet::default());
    let skip_validation = insecure_no_validate();
    // Initialize the threadpool with the user settings.
    initialize_rayon_once();
    // Reuse each reader's buffer across entries instead of allocating it for every file.
    let extracted = (0..archive.file().entries().len())
        .into_par_iter()
        .map_init(
            || archive.clone(),
            |archive, file_number| {
                extract_entry(
                    archive,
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
                Ok(Some(ExtractedEntry::File { path, size, .. })) => {
                    Some(Ok(UnhashedFile::new(path.into_path_buf(), size)))
                }
                Ok(Some(ExtractedEntry::Directory(_)) | None) => None,
                Err(err) => Some(Err(err)),
            })
            .collect::<Result<_, Error>>()?;
        return Ok(UnzipOutput::Unhashed(files));
    }

    let extracted = extracted
        // Filter out skipped dangerous paths, then collect files and directory candidates.
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, Error>>()?;

    hashed_output(extracted)
}

fn hashed_output(
    extracted: impl IntoIterator<Item = ExtractedEntry>,
) -> Result<UnzipOutput, Error> {
    let extracted = extracted.into_iter();
    let mut hashed_files = Vec::with_capacity(extracted.size_hint().0);
    let mut digest_directories = FxHashSet::default();
    for extracted in extracted {
        match extracted {
            ExtractedEntry::File {
                path,
                size,
                digest,
                executable,
            } => {
                if let Some(digest) = digest {
                    hashed_files.push(HashedFile::new(path, size, digest, executable));
                }
            }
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

/// Open an independent decoder per worker over the same immutable file.
pub(crate) fn unzip_codec(
    file: fs_err::File,
    target: &Path,
    hash_contents: bool,
) -> Result<UnzipOutput, Error> {
    let length = file.metadata().map_err(Error::Io)?.len();
    let reader = CloneableSeekableReader::new(file);
    let open = || block_on(crate::open_zip(AllowStdIo::new(reader.clone()).compat()));
    let archive = open()?;
    let entries = codec_paths(archive.entries())?;

    // Each decoder accounts for local headers independently. All bytes outside
    // the compressed payloads bound the total metadata. Use a single decoder
    // if that bound exceeds its budget, and limit duplication of large indexes.
    let overhead = archive
        .entries()
        .iter()
        .try_fold(length, |remaining, entry| {
            remaining.checked_sub(entry.directory().compressed_size())
        });
    let budget = Limits::default().metadata_size;
    let copies = (budget / overhead.unwrap_or(budget).max(1)).max(1);
    initialize_rayon_once();
    let workers = rayon::current_num_threads()
        .min(entries.len())
        .min(usize::try_from(copies).unwrap_or(usize::MAX))
        .min(8);

    let directories = Mutex::new(FxHashSet::default());
    let mut extracted: Vec<_> = entries.iter().map(|_| None).collect();
    // Start large libraries first, even when they occur near the end of the
    // wheel. Each entry retains its output slot in physical archive order.
    let mut pending: Vec<_> = entries.into_iter().zip(&mut extracted).collect();
    pending.sort_unstable_by_key(|((index, _), _)| archive.entries()[*index].directory().size());
    let pending = Mutex::new(pending);
    // Rayon can split a parallel iterator into many more jobs than threads.
    // Schedule the decoders explicitly so each parses the directory only once.
    rayon::iter::once(Some(archive))
        .chain((1..workers).into_par_iter().map(|_| None))
        .try_for_each(|mut archive| -> Result<(), Error> {
            let mut buffer = Vec::new();
            loop {
                let next = pending
                    .lock()
                    .map_err(|_| Error::Io(std::io::Error::other("ZIP work queue lock poisoned")))?
                    .pop();
                let Some(((index, path), output)) = next else {
                    return Ok(());
                };
                let archive = match &mut archive {
                    Some(archive) => archive,
                    None => archive.insert(open()?),
                };
                let result = block_on(extract_codec_entry(
                    archive,
                    index,
                    path,
                    target,
                    &directories,
                    &mut buffer,
                    hash_contents,
                ));
                // Stop assigning work after a decoding or filesystem error.
                if result.is_err()
                    && let Ok(mut pending) = pending.lock()
                {
                    pending.clear();
                }
                *output = Some(result?);
            }
        })?;
    codec_output(extracted.into_iter().flatten(), hash_contents)
}

/// Extract in physical order so a sequential download can feed the decoder.
pub(crate) fn unzip_codec_stream(
    reader: impl std::io::Read + std::io::Seek + Unpin,
    target: &Path,
    hash_contents: bool,
) -> Result<UnzipOutput, Error> {
    block_on(async {
        let mut archive = crate::open_zip(AllowStdIo::new(reader).compat()).await?;
        let entries = codec_paths(archive.entries())?;
        let directories = Mutex::new(FxHashSet::default());
        let mut buffer = Vec::new();
        let mut extracted = Vec::with_capacity(entries.len());
        for (index, path) in entries {
            extracted.push(
                extract_codec_entry(
                    &mut archive,
                    index,
                    path,
                    target,
                    &directories,
                    &mut buffer,
                    hash_contents,
                )
                .await?,
            );
        }
        codec_output(extracted.into_iter(), hash_contents)
    })
}

/// Reject duplicate destinations before workers can race to create them.
fn codec_paths(entries: &[IndexedEntry]) -> Result<Vec<(usize, SanitizedArchivePath)>, Error> {
    let mut paths = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let name = entry.directory().path();
        let Some(path) = SanitizedArchivePath::from_archive_member(name)? else {
            warn!("Skipping unsafe file name: {name}");
            continue;
        };
        paths.push((index, path));
    }
    paths.sort_unstable_by_key(|(index, _)| entries[*index].directory().position());
    let mut seen = FxHashSet::default();
    for (_, path) in &paths {
        if !seen.insert(path) {
            return Err(Error::DuplicateOutputPath {
                path: path.as_path().to_path_buf(),
            });
        }
    }
    Ok(paths)
}

fn codec_output(
    entries: impl Iterator<Item = ExtractedEntry>,
    hash_contents: bool,
) -> Result<UnzipOutput, Error> {
    if hash_contents {
        hashed_output(entries)
    } else {
        let files = entries
            .filter_map(|entry| match entry {
                ExtractedEntry::File { path, size, .. } => {
                    Some(UnhashedFile::new(path.into_path_buf(), size))
                }
                ExtractedEntry::Directory(_) => None,
            })
            .collect();
        Ok(UnzipOutput::Unhashed(files))
    }
}

async fn extract_codec_entry<R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin>(
    archive: &mut ZipArchive<R>,
    index: usize,
    path: SanitizedArchivePath,
    target: &Path,
    directories: &Mutex<FxHashSet<PathBuf>>,
    buffer: &mut Vec<u8>,
    hash_contents: bool,
) -> Result<ExtractedEntry, Error> {
    use std::io::Write;

    let output = target.join(path.as_path());
    let Some(member) = archive.member(index).await? else {
        return Err(Error::Io(std::io::Error::other(
            "missing indexed ZIP member",
        )));
    };
    if let Member::Directory { .. } = member {
        create_directory_once(directories, &output)?;
        return Ok(ExtractedEntry::Directory(path));
    }
    if let Some(parent) = output.parent() {
        create_directory_once(directories, parent)?;
    }
    let mut file = fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)
        .map_err(Error::Io)?;
    let mut hash = hash_contents.then(blake3::Hasher::new);
    let size = match member {
        Member::File {
            mut payload, size, ..
        } => {
            while payload.next_chunk(buffer, 128 * 1024).await? {
                file.write_all(buffer).map_err(Error::Io)?;
                if let Some(hash) = &mut hash {
                    hash.update(buffer);
                }
            }
            size
        }
        // Materialize link text as a regular file, as for other ZIP inputs.
        Member::SymbolicLink { target, .. } => {
            file.write_all(target.as_bytes()).map_err(Error::Io)?;
            if let Some(hash) = &mut hash {
                hash.update(target.as_bytes());
            }
            target.len() as u64
        }
        Member::Directory { .. } | Member::HardLink { .. } | Member::Special { .. } => {
            return Err(Error::UnsupportedZipMember(
                path.as_path().display().to_string(),
            ));
        }
    };
    let mode = archive.resolved(index).map(|entry| entry.unix_mode());
    #[cfg(unix)]
    preserve_executable_bit(&output, mode)?;
    Ok(ExtractedEntry::File {
        path,
        size,
        digest: hash.map(|hash| hash.finalize()),
        executable: mode.is_some_and(|mode| mode & 0o111 != 0),
    })
}

/// Reject entries that would write to the same sanitized output path.
///
/// Duplicate paths can otherwise race to determine which contents are persisted or hashed.
fn validate_unique_output_paths(entries: &[StoredZipEntry]) -> Result<(), Error> {
    let mut paths = FxHashSet::default();
    for (file_number, entry) in entries.iter().enumerate() {
        let file_name = entry_file_name(entry, file_number)?;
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
fn extract_entry<R>(
    archive: &mut ZipFileReader<AllowStdIo<R>>,
    file_number: usize,
    target: &Path,
    directories: &Mutex<FxHashSet<PathBuf>>,
    skip_validation: bool,
    hash_contents: bool,
) -> Result<Option<ExtractedEntry>, Error>
where
    R: std::io::BufRead + std::io::Seek + Unpin,
{
    let entry = archive.file().entries()[file_number].clone();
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
        archive,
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
fn extract_file_entry<R>(
    archive: &mut ZipFileReader<AllowStdIo<R>>,
    entry: &StoredZipEntry,
    file_number: usize,
    enclosed_name: SanitizedArchivePath,
    path: &Path,
    skip_validation: bool,
    hash_contents: bool,
) -> Result<ExtractedEntry, Error>
where
    R: std::io::BufRead + std::io::Seek + Unpin,
{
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
            block_on(pin!(copy_and_hash_entry(archive, file_number, writer)))?;
        (copied, computed_crc32, Some(digest))
    } else {
        let (copied, computed_crc32) = block_on(pin!(copy_entry(archive, file_number, writer)))?;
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

    Ok(ExtractedEntry::File {
        path: enclosed_name,
        size,
        digest,
        executable: entry
            .unix_permissions()
            .is_some_and(|mode| mode & 0o111 != 0),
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
async fn copy_entry<R>(
    archive: &mut ZipFileReader<AllowStdIo<R>>,
    file_number: usize,
    writer: std::io::BufWriter<fs_err::File>,
) -> Result<(u64, u32), Error>
where
    R: std::io::BufRead + std::io::Seek + Unpin,
{
    let mut file = archive.reader_with_entry(file_number).await?;
    let mut writer = AllowStdIo::new(writer);

    let mut copied = 0;
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let read = file.read(&mut buffer).await.map_err(Error::io_or_zip)?;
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
async fn copy_and_hash_entry<R>(
    archive: &mut ZipFileReader<AllowStdIo<R>>,
    file_number: usize,
    writer: std::io::BufWriter<fs_err::File>,
) -> Result<(u64, u32, blake3::Hash), Error>
where
    R: std::io::BufRead + std::io::Seek + Unpin,
{
    let mut file = archive.reader_with_entry(file_number).await?;
    let mut writer = AllowStdIo::new(writer);
    let (copied, digest) = blake3_copy((&mut file).compat(), (&mut writer).compat_write())
        .await
        .map_err(Error::io_or_zip)?;
    Ok((copied, file.compute_hash(), digest))
}
