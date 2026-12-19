use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use async_zip::base::read::cd::Entry;
use async_zip::error::ZipError;
use futures::AsyncReadExt;
use futures::executor::block_on;
use futures::io::AllowStdIo;
use rustc_hash::{FxHashMap, FxHashSet};
use tar_codec::extract::{ExtractPolicy, LinkPolicy, SymlinkPolicy};
use tar_codec::{
    Archive, DecodePolicy, Member, PaxDecodePolicy, PaxVendorExtensionPolicy, TarArchive,
};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt as TokioAsyncReadExt, AsyncWriteExt};
use tokio_util::compat::{
    FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt, TokioAsyncReadCompatExt,
};
use tracing::{debug, warn};

use uv_distribution_filename::{LegacySourceDistExtension, SourceDistExtension};

use crate::archive_path::SanitizedArchivePath;
use crate::dirhash::{
    CopyError, DirhashError, DirhashTree, HashedFile, UnhashedFile, UnzipOutput,
    blake3_copy_with_buffer, directory_tree_from_extracted,
};
use crate::{Error, insecure_no_validate};

mod writes;

/// Default buffer size for streaming archive reads and file copies.
const DEFAULT_BUF_SIZE: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalHeaderEntry {
    /// The relative path of the entry, as computed from the local file header.
    relpath: SanitizedArchivePath,
    /// Whether the local file header identifies the entry as a directory.
    is_dir: bool,
    /// The compression method from the local file header.
    compression_method: u16,
    /// The computed CRC32 checksum of the entry.
    crc32: u32,
    /// The compressed size from the data descriptor or local file header.
    compressed_size: u64,
    /// The computed uncompressed size of the entry.
    uncompressed_size: u64,
    /// The digest of the extracted file contents.
    digest: Option<blake3::Hash>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComputedEntry {
    /// The computed CRC32 checksum of the entry.
    crc32: u32,
    /// The computed uncompressed size of the entry.
    uncompressed_size: u64,
    /// The computed compressed size of the entry.
    compressed_size: u64,
    /// The digest of the extracted file contents.
    digest: Option<blake3::Hash>,
}

/// Unpack a `.zip` archive into the target directory, without requiring `Seek`.
///
/// This is useful for unzipping files as they're being downloaded. If the archive
/// is already fully on disk, consider using [`crate::unzip`], which can use multiple
/// threads to work faster in that case.
///
/// Returns the temporary directory and the list of unpacked files and their sizes.
/// Filesystem operations run in a blocking task, fed through a bounded buffer. Dropping the future
/// closes the pipe; the worker owns cleanup, which can be interrupted by process shutdown.
///
/// Extraction can leave unread bytes when ZIP validation is disabled. Callers must drain the
/// reader before finalizing download hashes.
pub async fn unzip<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    target: TempDir,
) -> Result<(TempDir, Vec<UnhashedFile>), Error> {
    let (target, UnzipOutput::Unhashed(files)) =
        unzip_streaming_inner(reader, target, false).await?
    else {
        return Err(Error::Io(std::io::Error::other(
            "streaming ZIP hash tree was unexpectedly computed",
        )));
    };
    Ok((target, files))
}

/// Extract a streaming ZIP archive and compute a hash tree of the extracted files.
///
/// The tree includes regular-file paths, contents, and empty directories. ZIP entries are never
/// followed as symlinks; non-directory entries are materialized and hashed as regular files.
///
/// See [`unzip`] for details on buffering, cleanup, and finalizing download hashes.
pub async fn unzip_and_hash<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    target: TempDir,
) -> Result<(TempDir, Vec<HashedFile>, DirhashTree), Error> {
    let (target, UnzipOutput::Hashed { files, tree }) =
        unzip_streaming_inner(reader, target, true).await?
    else {
        return Err(Error::Io(std::io::Error::other(
            "streaming ZIP hash tree was not computed",
        )));
    };
    Ok((target, files, tree))
}

/// Feed a borrowed archive reader to an extraction worker that owns the temporary directory.
async fn unzip_streaming_inner<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    target: TempDir,
    hash_contents: bool,
) -> Result<(TempDir, UnzipOutput), Error> {
    const PIPE_BUFFER_SIZE: usize = 2 * DEFAULT_BUF_SIZE;

    // Allow the download to get ahead while the worker decompresses and writes files.
    let (sender, receiver) = tokio::io::duplex(PIPE_BUFFER_SIZE);
    let mut extraction = tokio::task::spawn_blocking(move || {
        let extracted = if hash_contents && !insecure_no_validate() && writes::enabled() {
            writes::unzip(receiver, target.path())
        } else {
            let mode = if hash_contents {
                Extraction::Hashed(None)
            } else {
                Extraction::Unhashed
            };
            block_on(Box::pin(unzip_inner(receiver, target.path(), mode)))
        }?;
        Ok::<_, Error>((target, extracted))
    });
    let download = async {
        // Own the write end so EOF, errors and cancellation all close the pipe.
        let mut sender = sender;
        let mut buffer = vec![0; DEFAULT_BUF_SIZE];
        loop {
            let read = reader.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            if let Err(err) = sender.write_all(&buffer[..read]).await {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    // The worker either rejected the archive or finished early because ZIP
                    // validation is disabled. The caller drains the download in the latter case.
                    break;
                }
                return Err(err);
            }
        }
        Ok::<_, io::Error>(())
    };
    let (download, extraction) = tokio::select! {
        biased;
        // The pipe is closed. Join the worker even on error so that a failed
        // write in the last partial batch doesn't trigger another download.
        download = download => (download, extraction.await),
        // Stop reading even if the server stalls after sending an invalid ZIP entry.
        extraction = &mut extraction => (Ok(()), extraction),
    };
    let result = extraction.map_err(|err| Error::Io(io::Error::other(err)))?;
    if let Err(err) = download
        && !matches!(&result, Err(err) if err.is_output_error())
    {
        // A truncated ZIP can be a consequence of the original transport error.
        return Err(Error::Io(err));
    }
    result
}

enum Extraction<'a, 'scope> {
    Unhashed,
    Hashed(Option<writes::Writes<'a, 'scope>>),
}

async fn unzip_inner<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    target: &Path,
    mode: Extraction<'_, '_>,
) -> Result<UnzipOutput, Error> {
    let (hash_contents, mut writes) = match mode {
        Extraction::Unhashed => (false, None),
        Extraction::Hashed(writes) => (true, writes),
    };

    // Determine whether ZIP validation is disabled.
    let skip_validation = insecure_no_validate();

    let mut reader = futures::io::BufReader::with_capacity(DEFAULT_BUF_SIZE, reader.compat());
    let mut zip = async_zip::base::read::stream::ZipFileReader::new(&mut reader);

    let mut local_headers = FxHashMap::default();
    let mut output_paths = OutputPaths::new(hash_contents);
    let mut files = Vec::new();
    let mut hashed_files = Vec::new();
    let mut digest_directories = FxHashSet::default();
    // Reuse the copy buffer across files, whether or not their contents are hashed.
    let mut copy_buffer = Vec::new();
    let mut offset = 0;

    while let Some(mut entry) = zip.next_with_entry().await? {
        let zip_entry = entry.reader().entry();

        // Construct the (expected) path to the file on-disk.
        let path = match zip_entry.filename().as_str() {
            Ok(path) => path,
            Err(ZipError::StringNotUtf8) => return Err(Error::LocalHeaderNotUtf8 { offset }),
            Err(err) => return Err(err.into()),
        };

        // Validate and sanitize the file name to prevent directory traversal attacks.
        let relpath = match SanitizedArchivePath::from_archive_member(path) {
            Ok(path) => path,
            Err(_) if skip_validation => None,
            Err(err) => return Err(err),
        };
        let Some(relpath) = relpath else {
            warn!("Skipping unsafe file name: {path}");

            // Close current file prior to proceeding, as per:
            // https://docs.rs/async_zip/0.0.16/async_zip/base/read/stream/
            (.., zip) = entry.skip().await?;

            // Store the current offset.
            offset = zip.offset();

            continue;
        };
        // Drain earlier writes before handling paths that can alias other entries.
        if writes.is_some()
            && crate::archive_path::requires_ordered_writes(path)
            && let Some(writes) = writes.take()
        {
            writes.finish()?;
        }

        let file_offset = zip_entry.file_offset();
        let compression_method = u16::from(zip_entry.compression());
        let expected_compressed_size = zip_entry.compressed_size();
        let expected_uncompressed_size = zip_entry.uncompressed_size();
        let expected_data_descriptor = zip_entry.data_descriptor();

        // Either create the directory or write the file to disk.
        let is_dir = zip_entry.dir()?;
        output_paths.prepare(target, &relpath, is_dir)?;
        let computed = if is_dir {
            // If this is a directory, we expect the CRC32 to be 0.
            if zip_entry.crc32() != 0 {
                if !skip_validation {
                    return Err(Error::BadCrc32 {
                        path: relpath.to_path_buf(),
                        computed: 0,
                        expected: zip_entry.crc32(),
                    });
                }
            }

            // If this is a directory, we expect the uncompressed size to be 0.
            if zip_entry.uncompressed_size() != 0 {
                if !skip_validation {
                    return Err(Error::BadUncompressedSize {
                        path: relpath.to_path_buf(),
                        computed: 0,
                        expected: zip_entry.uncompressed_size(),
                    });
                }
            }

            ComputedEntry {
                crc32: 0,
                uncompressed_size: 0,
                compressed_size: 0,
                digest: None,
            }
        } else {
            let buffered = if let Some(writes) = &mut writes
                && output_paths.directories.len() >= writes::MIN_DIRECTORIES
            {
                writes
                    .try_buffer(
                        entry.reader_mut().compat(),
                        &relpath,
                        (!expected_data_descriptor).then_some(expected_uncompressed_size),
                    )
                    .await?
            } else {
                None
            };
            let (actual_uncompressed_size, digest) = if let Some(digest) = buffered {
                (expected_uncompressed_size, Some(digest))
            } else {
                write_entry(
                    entry.reader_mut(),
                    target,
                    &relpath,
                    expected_uncompressed_size,
                    hash_contents,
                    skip_validation,
                    &mut copy_buffer,
                )
                .await?
            };

            // Validate the uncompressed size.
            if actual_uncompressed_size != expected_uncompressed_size {
                if !(expected_compressed_size == 0 && expected_data_descriptor) {
                    if !skip_validation {
                        return Err(Error::BadUncompressedSize {
                            path: relpath.to_path_buf(),
                            computed: actual_uncompressed_size,
                            expected: expected_uncompressed_size,
                        });
                    }
                }
            }

            // Validate the compressed size.
            let reader = entry.reader_mut();
            let actual_compressed_size = reader.bytes_read();
            if actual_compressed_size != expected_compressed_size {
                if !(expected_compressed_size == 0 && expected_data_descriptor) {
                    if !skip_validation {
                        return Err(Error::BadCompressedSize {
                            path: relpath.to_path_buf(),
                            computed: actual_compressed_size,
                            expected: expected_compressed_size,
                        });
                    }
                }
            }

            // Validate the CRC of any file we unpack
            // (It would be nice if async_zip made it harder to Not do this...)
            let actual_crc32 = reader.compute_hash();
            let expected_crc32 = reader.entry().crc32();
            if actual_crc32 != expected_crc32 {
                if !(expected_crc32 == 0 && expected_data_descriptor) {
                    if !skip_validation {
                        return Err(Error::BadCrc32 {
                            path: relpath.to_path_buf(),
                            computed: actual_crc32,
                            expected: expected_crc32,
                        });
                    }
                }
            }

            ComputedEntry {
                crc32: actual_crc32,
                uncompressed_size: actual_uncompressed_size,
                compressed_size: actual_compressed_size,
                digest,
            }
        };

        // Close current file prior to proceeding, as per:
        // https://docs.rs/async_zip/0.0.16/async_zip/base/read/stream/
        let (descriptor, next) = entry.skip().await?;

        // Verify that the data descriptor field is consistent with the presence (or absence) of a
        // data descriptor in the local file header.
        if expected_data_descriptor && descriptor.is_none() {
            if !skip_validation {
                return Err(Error::MissingDataDescriptor {
                    path: relpath.to_path_buf(),
                });
            }
        }
        if !expected_data_descriptor && descriptor.is_some() {
            if !skip_validation {
                return Err(Error::UnexpectedDataDescriptor {
                    path: relpath.to_path_buf(),
                });
            }
        }

        // If we have a data descriptor, validate it.
        let compressed_size = if let Some(descriptor) = descriptor {
            if descriptor.crc != computed.crc32 {
                if !skip_validation {
                    return Err(Error::BadCrc32 {
                        path: relpath.to_path_buf(),
                        computed: computed.crc32,
                        expected: descriptor.crc,
                    });
                }
            }
            if descriptor.uncompressed_size != computed.uncompressed_size {
                if !skip_validation {
                    return Err(Error::BadUncompressedSize {
                        path: relpath.to_path_buf(),
                        computed: computed.uncompressed_size,
                        expected: descriptor.uncompressed_size,
                    });
                }
            }
            if descriptor.compressed_size != computed.compressed_size {
                if !skip_validation {
                    return Err(Error::BadCompressedSize {
                        path: relpath.to_path_buf(),
                        computed: computed.compressed_size,
                        expected: descriptor.compressed_size,
                    });
                }
            }
            descriptor.compressed_size
        } else {
            expected_compressed_size
        };

        // Store the offset, for validation, and error if we see a duplicate file.
        match local_headers.entry(file_offset) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(LocalHeaderEntry {
                    relpath,
                    is_dir,
                    compression_method,
                    crc32: computed.crc32,
                    uncompressed_size: computed.uncompressed_size,
                    compressed_size,
                    digest: computed.digest,
                });
            }
            std::collections::hash_map::Entry::Occupied(..) => {
                if !skip_validation {
                    return Err(Error::DuplicateLocalFileHeader {
                        path: relpath.to_path_buf(),
                    });
                }
            }
        }

        // Advance the reader to the next entry.
        zip = next;

        // Store the current offset.
        offset = zip.offset();
    }

    drop(output_paths);

    // The central directory sets permissions on the extracted files.
    if let Some(writes) = writes {
        writes.finish()?;
    }

    // Record the actual number of entries in the central directory.
    let mut num_entries = 0;

    // Track the file modes on Unix, to ensure that they're consistent across duplicates.
    #[cfg(unix)]
    let mut modes =
        FxHashMap::with_capacity_and_hasher(local_headers.len(), rustc_hash::FxBuildHasher);

    let mut directory = async_zip::base::read::cd::CentralDirectoryReader::new(&mut reader, offset);
    loop {
        let entry = match directory.next().await {
            Ok(entry) => entry,
            // Trailing validation happens after all directory entries. Leave the remainder for
            // callers to drain when finalizing download hashes.
            Err(ZipError::TrailingContents) if skip_validation => break,
            Err(error) => return Err(error.into()),
        };
        match entry {
            Entry::CentralDirectoryEntry(entry) => {
                // Count the number of entries in the central directory.
                num_entries += 1;

                // Construct the (expected) path to the file on-disk.
                let path = match entry.filename().as_str() {
                    Ok(path) => path,
                    Err(ZipError::StringNotUtf8) => {
                        return Err(Error::CentralDirectoryEntryNotUtf8 {
                            index: num_entries - 1,
                        });
                    }
                    Err(err) => return Err(err.into()),
                };

                // Validate and sanitize the file name to prevent directory traversal attacks.
                let relpath = match SanitizedArchivePath::from_archive_member(path) {
                    Ok(path) => path,
                    Err(_) if skip_validation => None,
                    Err(err) => return Err(err),
                };
                let Some(relpath) = relpath else {
                    continue;
                };
                let is_dir = entry.dir()?;

                // Validate that various fields are consistent between the local file header and the
                // central directory entry.
                match local_headers.remove(&entry.file_offset()) {
                    Some(local_header) => {
                        if local_header.relpath != relpath {
                            if !skip_validation {
                                return Err(Error::ConflictingPaths {
                                    offset: entry.file_offset(),
                                    local_path: local_header.relpath.to_path_buf(),
                                    central_directory_path: relpath.to_path_buf(),
                                });
                            }
                        }
                        if local_header.is_dir != is_dir {
                            if !skip_validation {
                                return Err(Error::ConflictingEntryTypes {
                                    path: relpath.to_path_buf(),
                                    offset: entry.file_offset(),
                                });
                            }
                        }
                        if local_header.compression_method != entry.compression_method()
                            && !skip_validation
                        {
                            return Err(Error::ConflictingCompressionMethods {
                                path: relpath.to_path_buf(),
                                offset: entry.file_offset(),
                                local_method: local_header.compression_method,
                                central_directory_method: entry.compression_method(),
                            });
                        }
                        if local_header.crc32 != entry.crc32() {
                            if !skip_validation {
                                return Err(Error::ConflictingChecksums {
                                    path: relpath.to_path_buf(),
                                    offset: entry.file_offset(),
                                    local_crc32: local_header.crc32,
                                    central_directory_crc32: entry.crc32(),
                                });
                            }
                        }
                        if local_header.uncompressed_size != entry.uncompressed_size() {
                            if !skip_validation {
                                return Err(Error::ConflictingUncompressedSizes {
                                    path: relpath.to_path_buf(),
                                    offset: entry.file_offset(),
                                    local_uncompressed_size: local_header.uncompressed_size,
                                    central_directory_uncompressed_size: entry.uncompressed_size(),
                                });
                            }
                        }
                        if local_header.compressed_size != entry.compressed_size()
                            && !skip_validation
                        {
                            return Err(Error::ConflictingCompressedSizes {
                                path: relpath.to_path_buf(),
                                offset: entry.file_offset(),
                                local_compressed_size: local_header.compressed_size,
                                central_directory_compressed_size: entry.compressed_size(),
                            });
                        }
                        let executable = entry
                            .unix_permissions()
                            .is_some_and(|mode| mode & 0o111 != 0);
                        if is_dir {
                            if hash_contents {
                                digest_directories.insert(relpath.clone());
                            }
                        } else if let Some(digest) = local_header.digest {
                            hashed_files.push(HashedFile::new(
                                relpath.clone(),
                                local_header.uncompressed_size,
                                digest,
                                executable,
                            ));
                        } else {
                            files.push(UnhashedFile::new(
                                relpath.to_path_buf(),
                                local_header.uncompressed_size,
                                executable,
                            ));
                        }
                    }
                    None => {
                        if !skip_validation {
                            return Err(Error::MissingLocalFileHeader {
                                path: relpath.to_path_buf(),
                                offset: entry.file_offset(),
                            });
                        }
                    }
                }

                // On Unix, we need to set file permissions, which are stored in the central directory, at the
                // end of the archive. The `ZipFileReader` reads until it sees a central directory signature,
                // which indicates the first entry in the central directory. So we continue reading from there.
                #[cfg(unix)]
                {
                    use std::fs::Permissions;
                    use std::os::unix::fs::PermissionsExt;

                    if is_dir {
                        continue;
                    }

                    let Some(mode) = entry.unix_permissions() else {
                        continue;
                    };

                    // If the file is included multiple times, ensure that the mode is consistent.
                    match modes.entry(relpath.clone()) {
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(mode);
                        }
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            if mode != *entry.get() {
                                if !skip_validation {
                                    return Err(Error::DuplicateExecutableFileHeader {
                                        path: relpath.to_path_buf(),
                                    });
                                }
                            }
                        }
                    }

                    // The executable bit is the only permission we preserve, otherwise we use the OS defaults.
                    // https://github.com/pypa/pip/blob/3898741e29b7279e7bffe044ecfbe20f6a438b1e/src/pip/_internal/utils/unpacking.py#L88-L100
                    let has_any_executable_bit = mode & 0o111;
                    if has_any_executable_bit != 0 {
                        let path = target.join(relpath.as_path());
                        let permissions = fs_err::metadata(&path)
                            .map_err(|err| write_error(&relpath, err))?
                            .permissions();
                        if permissions.mode() & 0o111 != 0o111 {
                            fs_err::set_permissions(
                                &path,
                                Permissions::from_mode(permissions.mode() | 0o111),
                            )
                            .map_err(|err| write_error(&relpath, err))?;
                        }
                    }
                }
            }
            Entry::EndOfCentralDirectoryRecord {
                record,
                comment,
                extensible,
            } => {
                // Reject ZIP64 end-of-central-directory records with extensible data, as the safety
                // tradeoffs don't outweigh the usefulness. We don't ever expect to encounter wheels
                // that leverage this feature anyway.
                if extensible {
                    if !skip_validation {
                        return Err(Error::ExtensibleData);
                    }
                }

                // Sanitize the comment by rejecting bytes `01` to `08`. If the comment contains an
                // embedded ZIP file, it _must_ contain one of these bytes, which are otherwise
                // very rare (non-printing) characters.
                if comment.as_bytes().iter().any(|&b| (1..=8).contains(&b)) {
                    if !skip_validation {
                        return Err(Error::ZipInZip);
                    }
                }

                // Validate that the reported number of entries match what we experienced while
                // reading the local file headers.
                if record.num_entries() != num_entries {
                    if !skip_validation {
                        return Err(Error::ConflictingNumberOfEntries {
                            expected: num_entries,
                            actual: record.num_entries(),
                        });
                    }
                }

                break;
            }
        }
    }

    // If we didn't see the file in the central directory, it means it was not present in the
    // archive.
    if !skip_validation {
        if let Some((key, value)) = local_headers.iter().next() {
            return Err(Error::MissingCentralDirectoryEntry {
                offset: *key,
                path: value.relpath.to_path_buf(),
            });
        }
    }

    // Determine whether the reader is exhausted, but allow trailing null bytes, which some zip
    // implementations incorrectly include.
    if !skip_validation {
        let mut has_trailing_bytes = false;
        let mut buf = [0u8; 256];
        loop {
            let n = reader.read(&mut buf).await.map_err(Error::Io)?;
            if n == 0 {
                if has_trailing_bytes {
                    warn!("Ignoring trailing null bytes in ZIP archive");
                }
                break;
            }
            for &b in &buf[..n] {
                if b == 0 {
                    has_trailing_bytes = true;
                } else {
                    return Err(Error::TrailingContents);
                }
            }
        }
    }

    if hash_contents {
        let tree = directory_tree_from_extracted(&hashed_files, &digest_directories)?;
        Ok(UnzipOutput::Hashed {
            files: hashed_files,
            tree,
        })
    } else {
        Ok(UnzipOutput::Unhashed(files))
    }
}

/// A file can be waiting to be written. A directory can exist without
/// a ZIP entry if it was created as another entry's parent.
enum OutputPath {
    File,
    Directory(usize),
}

#[derive(Default)]
struct OutputDirectory {
    explicit: bool,
    entries: FxHashMap<OsString, OutputPath>,
}

/// Track each path component once, including implicit directories. Use indices
/// so deeply nested paths don't require recursion or a copy of every prefix.
struct OutputPaths {
    directories: Vec<OutputDirectory>,
    reject_duplicates: bool,
}

impl OutputPaths {
    fn new(reject_duplicates: bool) -> Self {
        Self {
            directories: vec![OutputDirectory::default()],
            reject_duplicates,
        }
    }

    fn prepare(
        &mut self,
        target: &Path,
        relpath: &SanitizedArchivePath,
        is_dir: bool,
    ) -> Result<(), Error> {
        let path = relpath.as_path();
        let dir = if is_dir {
            path
        } else {
            path.parent().unwrap_or(Path::new(""))
        };
        let mut current = 0;
        let count = self.directories.len();
        for (depth, name) in dir.iter().enumerate() {
            match self.directories[current].entries.get(name) {
                Some(OutputPath::File) => {
                    return Err(DirhashError::FileDirectoryConflict {
                        path: dir.iter().take(depth + 1).collect(),
                    }
                    .into());
                }
                Some(OutputPath::Directory(index)) => current = *index,
                None => {
                    let index = self.directories.len();
                    self.directories[current]
                        .entries
                        .insert(name.to_owned(), OutputPath::Directory(index));
                    self.directories.push(OutputDirectory::default());
                    current = index;
                }
            }
        }
        if self.directories.len() != count {
            // The first entry determines the spelling on a case-insensitive volume.
            fs_err::create_dir_all(target.join(dir)).map_err(|source| Error::WriteEntry {
                path: dir.to_owned(),
                source,
            })?;
        }

        if self.reject_duplicates {
            let directory = &mut self.directories[current];
            let duplicate = if is_dir {
                // An explicit directory entry may follow a file in that directory.
                std::mem::replace(&mut directory.explicit, true)
            } else if let Some(name) = path.file_name() {
                match directory.entries.insert(name.to_owned(), OutputPath::File) {
                    Some(OutputPath::Directory(_)) => {
                        return Err(DirhashError::FileDirectoryConflict {
                            path: path.to_owned(),
                        }
                        .into());
                    }
                    Some(OutputPath::File) => true,
                    None => false,
                }
            } else {
                // An empty normalized path already names the output directory.
                true
            };
            if duplicate {
                return Err(Error::DuplicateOutputPath {
                    path: path.to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// Write an entry directly to disk while reading it from the stream.
async fn write_entry(
    reader: &mut (impl futures::AsyncRead + Unpin),
    target: &Path,
    relpath: &SanitizedArchivePath,
    size: u64,
    hash_contents: bool,
    skip_validation: bool,
    copy_buffer: &mut Vec<u8>,
) -> Result<(u64, Option<blake3::Hash>), Error> {
    let file = match create_new_file(target, relpath) {
        Ok(file) => file,
        // Only unhashed extraction accepts duplicates. Even when their bytes match,
        // two entries may disagree on the executable bit.
        Err(Error::DuplicateOutputPath { .. }) if !hash_contents => {
            debug!(
                "Found duplicate local file header for: {}",
                relpath.as_path().display()
            );
            let existing = fs_err::read(target.join(relpath.as_path()))
                .map_err(|err| write_error(relpath, err))?;
            let mut bytes = Vec::with_capacity(existing.len());
            reader
                .read_to_end(&mut bytes)
                .await
                .map_err(Error::io_or_zip)?;
            if !skip_validation && existing != bytes {
                return Err(Error::DuplicateLocalFileHeader {
                    path: relpath.to_path_buf(),
                });
            }
            return Ok((bytes.len() as u64, None));
        }
        Err(err) => return Err(err),
    };

    let file = AllowStdIo::new(file).compat_write();
    let mut writer = if let Ok(size) = usize::try_from(size) {
        tokio::io::BufWriter::with_capacity(std::cmp::min(size, 1024 * 1024), file)
    } else {
        tokio::io::BufWriter::new(file)
    };
    let mut reader = reader.compat();
    let write_error = |source| write_error(relpath, source);
    if hash_contents {
        let (size, digest) = blake3_copy_with_buffer(&mut reader, &mut writer, copy_buffer)
            .await
            .map_err(|err| match err {
                CopyError::Read(err) => Error::io_or_zip(err),
                CopyError::Write(err) => write_error(err),
            })?;
        return Ok((size, Some(digest)));
    }
    let mut bytes_read = 0;
    copy_buffer.resize(DEFAULT_BUF_SIZE, 0);
    loop {
        let read = reader.read(copy_buffer).await.map_err(Error::io_or_zip)?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&copy_buffer[..read])
            .await
            .map_err(write_error)?;
        bytes_read += read as u64;
    }
    writer.flush().await.map_err(write_error)?;
    Ok((bytes_read, None))
}

fn create_new_file(target: &Path, relpath: &SanitizedArchivePath) -> Result<fs_err::File, Error> {
    fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target.join(relpath.as_path()))
        .map_err(|err| match err.kind() {
            io::ErrorKind::AlreadyExists => Error::DuplicateOutputPath {
                path: relpath.to_path_buf(),
            },
            _ => write_error(relpath, err),
        })
}

fn write_error(path: &SanitizedArchivePath, source: io::Error) -> Error {
    Error::WriteEntry {
        path: path.to_path_buf(),
        source,
    }
}

/// The tar decoding policy for archive extraction and source distribution metadata reads.
pub fn tar_decode_policy() -> DecodePolicy {
    DecodePolicy::default()
        // NOTE: Some encoders (notably CPython's `tarfile`) will pack a 32-byte uname/gname
        // directly into the member header, despite pax saying that the uname/gname should
        // always be NUL terminated and therefore 31 bytes at the most.
        .allow_header_uname_and_gname_without_terminator(true)
        .pax_policy(
            PaxDecodePolicy::default()
                // NOTE: We intentionally allow (ignore) `SCHILY.*` and `LIBARCHIVE.*`
                // pax extensions here, but continue to forbid others.
                // The rationale here is that we know these vendor namespaces don't affect framing in
                // any way, whereas others (like GNU sparse extensions) can.
                .vendor_extension_policy(PaxVendorExtensionPolicy::ignore(["SCHILY", "LIBARCHIVE"]))
                // NOTE: We allow pax records to contain non-UTF-8 values.
                // This is a violation of the pax spec, but is prevalent in the
                // wild thanks to both GNU tar and libarchive encoding `SCHILY.xattr`
                // as raw binary.
                .allow_non_utf8_pax_vendor_values(true),
        )
}

/// Unpack the given tar archive into the destination directory.
///
/// Returns the list of unpacked files and their sizes.
async fn untar_in<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    dst: &Path,
) -> Result<Vec<UnhashedFile>, Error> {
    let archive = TarArchive::new(reader).with_policy(tar_decode_policy());

    let mut files = Vec::new();
    RecordingArchive::new(archive, &mut files)
        .extract_in(dst, tar_extract_policy())
        .await?;
    Ok(files)
}

/// An archive adapter that records file metadata as members are extracted.
///
/// Keeping this observation inside the lending archive cursor avoids a second filesystem walk and
/// preserves the paths and declared sizes from the archive itself.
struct RecordingArchive<'files, A> {
    archive: A,
    files: &'files mut Vec<UnhashedFile>,
}

impl<'files, A> RecordingArchive<'files, A> {
    fn new(archive: A, files: &'files mut Vec<UnhashedFile>) -> Self {
        Self { archive, files }
    }
}

impl<A: Archive> Archive for RecordingArchive<'_, A> {
    type Error = A::Error;
    type Payload<'archive>
        = A::Payload<'archive>
    where
        Self: 'archive;

    async fn next_member(&mut self) -> Result<Option<Member<Self::Payload<'_>>>, Self::Error> {
        let Self { archive, files } = self;
        let member = archive.next_member().await?;
        #[cfg(windows)]
        if let Some(Member::SymbolicLink { metadata, .. }) = &member {
            warn!("Skipping symlink in tar archive: {}", metadata.path);
        }
        if let Some(Member::File {
            metadata,
            size,
            executable,
            ..
        }) = &member
        {
            files.push(UnhashedFile::new(
                PathBuf::from(&metadata.path),
                *size,
                *executable,
            ));
        }
        Ok(member)
    }
}

fn tar_extract_policy() -> ExtractPolicy {
    // NOTE(ww): We tweak tar-codec's defaults slightly.
    //
    // For one, we allow hard-links. These really shouldn't occur in sdists, but they can in practice,
    // especially with older (pre-standard) sdists. See `pybabel-json==0.2.0` for an example of this.
    // In the future, we may want to disable hard-link extraction again.
    //
    // On Windows, we additionally skip i.e. ignore symbolic link members since Windows lacks
    // an unprivileged symbolic linking mechanism.
    let link_policy = LinkPolicy::default().allow_hard_links(true);
    if cfg!(windows) {
        ExtractPolicy::default().link_policy(link_policy.symlink_policy(SymlinkPolicy::Skip))
    } else {
        ExtractPolicy::default().link_policy(link_policy)
    }
}

/// Unpack a `.tar.gz` archive into the target directory, without requiring `Seek`.
///
/// This is useful for unpacking files as they're being downloaded.
///
/// Returns the list of unpacked files and their sizes.
async fn untar_gz<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    target: impl AsRef<Path>,
) -> Result<Vec<UnhashedFile>, Error> {
    let reader = tokio::io::BufReader::with_capacity(DEFAULT_BUF_SIZE, reader);
    let decompressed_bytes = async_compression::tokio::bufread::GzipDecoder::new(reader);
    untar_in(decompressed_bytes, target.as_ref()).await
}

/// Unpack a `.tar.zst` archive into the target directory, without requiring `Seek`.
///
/// This is useful for unpacking files as they're being downloaded.
///
/// Returns the list of unpacked files and their sizes.
async fn untar_zst<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    target: impl AsRef<Path>,
) -> Result<Vec<UnhashedFile>, Error> {
    let reader = tokio::io::BufReader::with_capacity(DEFAULT_BUF_SIZE, reader);
    let decompressed_bytes = async_compression::tokio::bufread::ZstdDecoder::new(reader);
    untar_in(decompressed_bytes, target.as_ref()).await
}

/// Unpack a `.tar` archive into the target directory, without requiring `Seek`.
///
/// This is useful for unpacking files as they're being downloaded.
///
/// Returns the list of unpacked files and their sizes.
async fn untar<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    target: impl AsRef<Path>,
) -> Result<Vec<UnhashedFile>, Error> {
    let reader = tokio::io::BufReader::with_capacity(DEFAULT_BUF_SIZE, reader);
    untar_in(reader, target.as_ref()).await
}

/// Unpack a `.zip`, `.tar.gz`, or `.tar.zst` archive into the target directory,
/// without requiring `Seek`.
///
/// Returns the temporary directory and the list of unpacked files and their sizes.
/// ZIP extraction transfers ownership of the directory to a blocking worker; see [`unzip`].
pub async fn archive(
    // Share dispatch and decompression across file, network, and hashing reader adapters.
    reader: &mut (dyn AsyncRead + Unpin),
    ext: SourceDistExtension,
    target: TempDir,
) -> Result<(TempDir, Vec<UnhashedFile>), Error> {
    let files = match ext {
        SourceDistExtension::Legacy(LegacySourceDistExtension::Zip) => {
            return unzip(reader, target).await;
        }
        SourceDistExtension::Legacy(LegacySourceDistExtension::Tar) => {
            untar(reader, target.path()).await
        }
        SourceDistExtension::Legacy(LegacySourceDistExtension::Tgz)
        | SourceDistExtension::TarGz => untar_gz(reader, target.path()).await,
        SourceDistExtension::Legacy(LegacySourceDistExtension::TarZst) => {
            untar_zst(reader, target.path()).await
        }
        SourceDistExtension::Legacy(_) => Err(Error::UnsupportedCompression),
    }?;
    Ok((target, files))
}
