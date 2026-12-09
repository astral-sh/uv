//! Extract ZIP members with archive-trait while recording the files for uv's cache.

use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::{io, iter, mem};

use futures::executor::block_on;
use futures::io::AllowStdIo;
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use tokio::io::{AsyncRead, AsyncSeek};
use tokio::runtime::{Builder, Runtime};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tracing::warn;
use uv_threads::{initialize_rayon_once, min_stack_size};
use zip_codec::extract::{ExtractPolicy, SymlinkPolicy};
use zip_codec::{
    Archive, DecodeError, IndexedEntry, Member, MemberPayload, ZipArchive, ZipMemberPayload,
};

use super::archive::digest_path;
use super::{HashedFile, UnhashedFile, UnzipOutput, directory_tree_from_extracted};
use crate::Error;
use crate::archive_path::SanitizedArchivePath;
use crate::vendor::CloneableSeekableReader;

/// Each reader fills in its own entries. Keep them in physical order for the file inventory.
struct Entry {
    index: usize,
    path: SanitizedArchivePath,
    file: Option<ExtractedFile>,
}

struct ExtractedFile {
    size: u64,
    digest: Option<blake3::Hash>,
    executable: bool,
}

/// Share the central directory across workers with independent file cursors.
pub(crate) fn unzip_codec(
    file: fs_err::File,
    target: &Path,
    hash_contents: bool,
) -> Result<UnzipOutput, Error> {
    let reader = CloneableSeekableReader::new(file);
    let archive = block_on(crate::open_zip(AllowStdIo::new(reader.clone()).compat()))?;
    let mut entries = plan(archive.entries())?;
    initialize_rayon_once();
    let workers = rayon::current_num_threads().min(8);

    // Keep adjacent small files together so a reader can reuse open parent directories.
    // Split small wheels across the available workers and schedule large libraries
    // individually so they can start first, even near the end of the archive.
    let batch_size = entries.len().div_ceil(workers).clamp(1, 64);
    let size = |entry: &Entry| archive.entries()[entry.index].directory().size();
    let small = |entry: &Entry| size(entry) <= 1024 * 1024;
    let mut batches: Vec<_> = entries
        .chunk_by_mut(|a, b| small(a) && small(b))
        .flat_map(|batch| batch.chunks_mut(batch_size))
        .map(|batch| (batch.iter().map(size).sum::<u64>(), batch))
        .collect();
    batches.sort_unstable_by_key(|(size, _)| *size);

    // Clone before resolving any entries. If local records could exceed the
    // metadata budget, the codec requires a single decoder to account for them.
    let workers = workers.min(batches.len());
    let mut archives = Vec::with_capacity(workers);
    for _ in 1..workers {
        let Some(worker) =
            archive.try_clone_with_reader(AllowStdIo::new(reader.clone()).compat())?
        else {
            break;
        };
        archives.push(worker);
    }
    archives.push(archive);

    let pending = Mutex::new(batches);
    archives.into_par_iter().try_for_each(|archive| {
        let work = iter::from_fn(|| pending.lock().expect("ZIP work queue poisoned").pop())
            .flat_map(|(_, batch)| batch);
        let result = extract(archive, work, target, hash_contents);
        if result.is_err() {
            pending.lock().expect("ZIP work queue poisoned").clear();
        }
        result
    })?;
    output(entries, target, hash_contents)
}

/// Extract in physical order so a sequential download can feed the decoder.
pub(crate) fn unzip_codec_stream(
    reader: impl io::Read + io::Seek + Unpin,
    target: &Path,
    hash_contents: bool,
) -> Result<UnzipOutput, Error> {
    let archive = block_on(crate::open_zip(AllowStdIo::new(reader).compat()))?;
    let mut entries = plan(archive.entries())?;
    extract(archive, entries.iter_mut(), target, hash_contents)?;
    output(entries, target, hash_contents)
}

/// Reject duplicate destinations after normalization, before assigning work to readers.
fn plan(directory: &[IndexedEntry]) -> Result<Vec<Entry>, Error> {
    let mut entries = Vec::with_capacity(directory.len());
    for (index, entry) in directory.iter().enumerate() {
        let name = entry.directory().path();
        let Some(path) = SanitizedArchivePath::from_archive_member(name)? else {
            warn!("Skipping unsafe file name: {name}");
            continue;
        };
        entries.push(Entry {
            index,
            path,
            file: None,
        });
    }
    entries.sort_unstable_by_key(|entry| directory[entry.index].directory().position());
    let mut seen = FxHashSet::default();
    for entry in &entries {
        if !seen.insert(&entry.path) {
            return Err(Error::DuplicateOutputPath {
                path: entry.path.to_path_buf(),
            });
        }
    }
    Ok(entries)
}

fn extract<'a, R: AsyncRead + AsyncSeek + Unpin>(
    archive: ZipArchive<R>,
    entries: impl Iterator<Item = &'a mut Entry>,
    target: &Path,
    hash_contents: bool,
) -> Result<(), Error> {
    // archive-trait offloads writes to Tokio. Rayon threads have no runtime, and
    // downloads can already occupy the caller's blocking pool while waiting for writes.
    static WRITERS: LazyLock<Runtime> = LazyLock::new(|| {
        Builder::new_current_thread()
            .thread_name("uv-zip-write")
            .thread_stack_size(min_stack_size())
            .build()
            .expect("failed to initialize ZIP writer pool")
    });
    let _guard = WRITERS.enter();
    // All readers share a private tree. They can reuse directories, but must never
    // replace an existing path or create a link. Exclusive creation catches aliases
    // that only the filesystem recognizes, such as case-insensitive collisions.
    let policy = ExtractPolicy::default()
        .allow_overwrites(false)
        .symlink_policy(SymlinkPolicy::Reject);
    let reader = WheelArchive {
        archive,
        entries,
        previous: None,
        hash: hash_contents.then(blake3::Hasher::new),
    };
    block_on(reader.extract_in(target, policy))?;
    Ok(())
}

/// Present one worker's scheduled entries as a sequential archive.
struct WheelArchive<'a, R, I> {
    archive: ZipArchive<R>,
    entries: I,
    previous: Option<(&'a mut Entry, u64)>,
    hash: Option<blake3::Hasher>,
}

impl<'a, R, I> Archive for WheelArchive<'a, R, I>
where
    R: AsyncRead + AsyncSeek + Unpin,
    I: Iterator<Item = &'a mut Entry>,
{
    type Error = DecodeError;
    type Payload<'b>
        = WheelPayload<'b, R>
    where
        Self: 'b;

    async fn next_member(&mut self) -> Result<Option<Member<Self::Payload<'_>>>, DecodeError> {
        // The payload borrows the decoder. Once extraction advances, we can
        // inspect the resolved Unix mode and finalize the hash of the preceding file.
        if let Some((entry, size)) = self.previous.take() {
            let executable = self
                .archive
                .resolved(entry.index)
                .is_some_and(|entry| entry.unix_mode() & 0o111 != 0);
            let digest = self.hash.as_mut().map(|hash| {
                let digest = hash.finalize();
                hash.reset();
                digest
            });
            entry.file = Some(ExtractedFile {
                size,
                digest,
                executable,
            });
        }
        let Some(entry) = self.entries.next() else {
            return Ok(None);
        };
        let member = self
            .archive
            .member(entry.index)
            .await?
            .ok_or_else(|| io::Error::other("missing indexed ZIP member"))?;
        let (mut metadata, size, contents) = match member {
            Member::File {
                metadata,
                size,
                payload,
                ..
            } => (metadata, size, Contents::File(payload)),
            // Wheel installers write the target bytes as an ordinary file.
            Member::SymbolicLink { metadata, target } => {
                (metadata, target.len() as u64, Contents::Link(target))
            }
            Member::Directory { mut metadata } => {
                metadata.path = digest_path(&entry.path);
                return Ok(Some(Member::Directory { metadata }));
            }
            Member::HardLink { metadata, .. } | Member::Special { metadata, .. } => {
                return Err(DecodeError::Unsupported {
                    position: metadata.position,
                    feature: "member type",
                });
            }
        };
        if entry.path.as_path().as_os_str() != metadata.path.as_str() {
            metadata.path = digest_path(&entry.path);
        }
        self.previous = Some((entry, size));
        Ok(Some(Member::File {
            metadata,
            size,
            // uv applies all execute bits after the buffered writes finish.
            executable: false,
            payload: WheelPayload {
                contents,
                hash: self.hash.as_mut(),
            },
        }))
    }
}

enum Contents<'a, R> {
    File(ZipMemberPayload<'a, R>),
    Link(String),
}

struct WheelPayload<'a, R> {
    contents: Contents<'a, R>,
    hash: Option<&'a mut blake3::Hasher>,
}

impl<R: AsyncRead + AsyncSeek + Unpin> MemberPayload for WheelPayload<'_, R> {
    type Error = DecodeError;

    async fn next_chunk(
        &mut self,
        buffer: &mut Vec<u8>,
        target_len: usize,
    ) -> Result<bool, DecodeError> {
        match &mut self.contents {
            Contents::File(payload) => {
                if !payload.next_chunk(buffer, target_len).await? {
                    return Ok(false);
                }
            }
            Contents::Link(target) => {
                if target.is_empty() {
                    return Ok(false);
                }
                *buffer = mem::take(target).into_bytes();
            }
        }
        if let Some(hash) = &mut self.hash {
            hash.update(buffer);
        }
        Ok(true)
    }

    async fn skip(self) -> Result<(), DecodeError> {
        match self.contents {
            Contents::File(payload) => payload.skip().await,
            Contents::Link(_) => Ok(()),
        }
    }
}

fn output(entries: Vec<Entry>, _target: &Path, hash_contents: bool) -> Result<UnzipOutput, Error> {
    let mut files = Vec::new();
    let mut hashed = Vec::new();
    let mut directories = Vec::new();
    for Entry { path, file, .. } in entries {
        let Some(file) = file else {
            directories.push(path);
            continue;
        };
        // Wheels use any archived execute bit, even if the umask clears it on creation.
        #[cfg(unix)]
        if file.executable {
            super::make_executable(&_target.join(path.as_path()))?;
        }
        if let Some(digest) = file.digest {
            hashed.push(HashedFile::new(path, file.size, digest, file.executable));
        } else {
            files.push(UnhashedFile::new(
                path.into_path_buf(),
                file.size,
                file.executable,
            ));
        }
    }
    if hash_contents {
        let tree = directory_tree_from_extracted(&hashed, &directories)?;
        Ok(UnzipOutput::Hashed {
            files: hashed,
            tree,
        })
    } else {
        Ok(UnzipOutput::Unhashed(files))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use anyhow::{Result, bail};
    use async_zip::base::write::ZipFileWriter;
    use async_zip::{Compression, ZipEntryBuilder};
    #[cfg(unix)]
    use fs_err::os::unix::fs::symlink;
    use futures::executor::block_on;

    use super::unzip_codec;
    use crate::Error;
    use crate::dirhash::{UnzipOutput, dirhash_path};

    /// Only the filesystem can tell whether these names refer to the same file.
    #[test]
    fn zip_codec_case_collisions() -> Result<()> {
        let mut writer = ZipFileWriter::new(Vec::new());
        for (name, contents) in [("pkg/FILE", b"upper"), ("pkg/file", b"lower")] {
            let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
            block_on(writer.write_entry_whole(entry, contents))?;
        }
        let root = tempfile::tempdir()?;
        let archive = root.path().join("test.zip");
        fs_err::write(&archive, block_on(writer.close())?)?;
        let target = tempfile::tempdir_in(root.path())?;
        let result = unzip_codec(fs_err::File::open(archive)?, target.path(), true);
        let upper = fs_err::read(target.path().join("pkg/FILE"))?;
        if root.path().join("TEST.ZIP").try_exists()? {
            assert!(matches!(result, Err(Error::DuplicateOutputPath { .. })));
            // Either worker can win, but the other cannot overwrite its output.
            assert!(upper == b"upper" || upper == b"lower");
        } else {
            result?;
            assert_eq!(upper, b"upper");
            assert_eq!(fs_err::read(target.path().join("pkg/file"))?, b"lower");
        }
        Ok(())
    }

    /// A symlink already on disk must not redirect a member outside the destination.
    #[cfg(unix)]
    #[test]
    fn zip_codec_symlink_parent() -> Result<()> {
        let mut writer = ZipFileWriter::new(Vec::new());
        let entry = ZipEntryBuilder::new("pkg/file".into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, b"payload"))?;
        let archive = tempfile::NamedTempFile::new()?;
        fs_err::write(archive.path(), block_on(writer.close())?)?;
        let target = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        symlink(outside.path(), target.path().join("pkg"))?;

        let result = unzip_codec(fs_err::File::open(archive.path())?, target.path(), false);
        assert!(matches!(result, Err(Error::DuplicateOutputPath { .. })));
        assert!(!outside.path().join("file").try_exists()?);
        Ok(())
    }

    /// Wheel links contain ordinary file data. Any execute bit counts, including
    /// the group bit on a file whose owner execute bit is clear.
    #[test]
    fn zip_codec_file_metadata() -> Result<()> {
        let mut writer = ZipFileWriter::new(Vec::new());
        for (name, mode, contents) in [
            ("pkg/empty/", 0o040_755, b"".as_slice()),
            ("pkg/link", 0o120_777, b"../../outside"),
            ("pkg/subdir/../tool", 0o100_654, b"executable payload"),
        ] {
            let entry =
                ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
            block_on(writer.write_entry_whole(entry, contents))?;
        }
        let archive = tempfile::NamedTempFile::new()?;
        fs_err::write(archive.path(), block_on(writer.close())?)?;
        let target = tempfile::tempdir()?;
        let output = unzip_codec(fs_err::File::open(archive.path())?, target.path(), true)?;
        let UnzipOutput::Hashed { files, tree } = output else {
            bail!("expected hashed files");
        };
        let [link, tool] = files.as_slice() else {
            bail!("expected two files");
        };
        assert_eq!(link.path(), Path::new("pkg/link"));
        assert!(link.is_executable());
        assert_eq!(
            fs_err::read(target.path().join(link.path()))?,
            b"../../outside"
        );
        assert_eq!(tool.path(), Path::new("pkg/tool"));
        assert!(tool.is_executable());
        assert!(target.path().join("pkg/empty").is_dir());
        assert_eq!(tree.hash(), dirhash_path(target.path())?);
        Ok(())
    }
}
