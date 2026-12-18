//! Materialize a bounded group of validated ZIP entries in the extraction directory.

use std::ops::Range;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use super::LocalHeader;
use crate::archive_path::SanitizedArchivePath;
use crate::dirhash::{BufferedEntry, ExtractedEntry, HashedFile};
use crate::{Error, FileLookup};

/// A flat wheel offers little parallelism. Wait until there are many distinct parents.
pub(super) const MIN_DIRECTORIES: usize = 64;

/// Bound both the metadata and the payload held by each download.
pub(super) const MAX_FILES: usize = 128;
pub(super) const MAX_BYTES: usize = 1024 * 1024;

struct PendingFile {
    offset: u64,
    header: LocalHeader,
    file: HashedFile,
    destination: PathBuf,
    content: Range<usize>,
}

impl PendingFile {
    fn parent(&self) -> &Path {
        self.destination.parent().expect("files have a parent")
    }
}

#[derive(Default)]
pub(super) struct FileBatch {
    files: Vec<PendingFile>,
    bytes: Vec<u8>,
}

impl FileBatch {
    /// Whether another small file fits in this batch.
    pub(super) fn fits(&self, size: u64) -> bool {
        self.files.len() < MAX_FILES && size <= (MAX_BYTES - self.bytes.len()) as u64
    }

    pub(super) fn push(
        &mut self,
        offset: u64,
        header: LocalHeader,
        entry: BufferedEntry<'_>,
        relpath: SanitizedArchivePath,
        destination: PathBuf,
    ) {
        debug_assert!(self.fits(entry.size()));
        let (file, bytes) = entry.into_parts(relpath, false);
        if self.bytes.capacity() == 0 {
            self.bytes.reserve_exact(MAX_BYTES);
        }
        let start = self.bytes.len();
        self.bytes.extend_from_slice(bytes);
        self.files.push(PendingFile {
            offset,
            header,
            file,
            destination,
            content: start..self.bytes.len(),
        });
    }

    /// Files are created exclusively. Run consecutive writes to the same
    /// directory together to avoid contending on its lock.
    pub(super) fn flush(
        &mut self,
        lookup: Option<&FileLookup<'_>>,
        directories: &mut FxHashSet<PathBuf>,
        headers: &mut FxHashMap<u64, (LocalHeader, ExtractedEntry)>,
    ) -> Result<(), Error> {
        let Some(first) = self.files.first() else {
            return Ok(());
        };
        let write = |group: &mut [PendingFile]| {
            let parent = group[0].parent();
            if !directories.contains(parent) {
                fs_err::create_dir_all(parent).map_err(Error::Io)?;
            }
            for pending in group {
                pending.file.materialize(
                    &self.bytes[pending.content.clone()],
                    &pending.destination,
                    lookup,
                )?;
            }
            Ok::<_, Error>(())
        };

        if self
            .files
            .iter()
            .all(|file| file.parent() == first.parent())
        {
            write(&mut self.files)?;
        } else {
            uv_threads::initialize_rayon_once();
            self.files
                .par_chunk_by_mut(|a, b| a.parent() == b.parent())
                .try_for_each(write)?;
        }

        for pending in self.files.drain(..) {
            let parent = pending.parent();
            if !directories.contains(parent) {
                directories.insert(parent.to_path_buf());
            }
            let entry = ExtractedEntry::Hashed(pending.file);
            if let Some((_, previous)) = headers.insert(pending.offset, (pending.header, entry)) {
                return Err(Error::DuplicateLocalFileHeader {
                    path: previous.path().to_path_buf(),
                });
            }
        }
        self.bytes.clear();
        Ok(())
    }
}
