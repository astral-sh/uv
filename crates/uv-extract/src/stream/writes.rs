//! Write batches of small files while the ZIP reader decompresses subsequent entries.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use rayon::ScopeFifo;
use rustc_hash::FxHashSet;
use tokio::io::AsyncRead;

use crate::Error;
use crate::archive_path::SanitizedArchivePath;
use crate::dirhash::read_exact_or_eof;

// Overlap writes once creating directories or files accounts for enough work
// to offset dispatching batches. Most wheels stay on the serial path.
pub(super) const MIN_DIRECTORIES: usize = 128;
pub(super) const MIN_ENTRIES: usize = 2048;

// Bound both the bytes and the number of paths, even for wheels full of empty files.
pub(super) const BATCH_SIZE: usize = 128 * 1024;
const MAX_FILES: usize = 16;
const MAX_BATCHES: usize = 8;

struct File {
    path: SanitizedArchivePath,
    bytes: Range<usize>,
    create_parent: bool,
}

#[derive(Default)]
struct Batch {
    files: Vec<File>,
    bytes: Vec<u8>,
}

impl Batch {
    fn len(&self) -> usize {
        self.files.last().map_or(0, |file| file.bytes.end)
    }

    fn write(self, target: &Path) -> Result<Self, Error> {
        for file in &self.files {
            let path = target.join(file.path.as_path());
            if file.create_parent
                && let Some(parent) = path.parent()
            {
                fs_err::create_dir_all(parent).map_err(Error::Io)?;
            }
            super::create_new_file(&path, &file.path)?
                .write_all(&self.bytes[file.bytes.clone()])
                .map_err(Error::Io)?;
        }
        Ok(self)
    }
}

/// A blocking extraction task reads entries in ZIP order and sends full batches
/// to Rayon. Each worker returns its buffer for use by the reader.
pub(super) struct Writes<'a, 'scope> {
    scope: &'a ScopeFifo<'scope>,
    target: &'scope Path,
    current: Batch,
    pending: VecDeque<Receiver<Result<Batch, Error>>>,
}

impl<'a, 'scope> Writes<'a, 'scope> {
    pub(super) fn new(scope: &'a ScopeFifo<'scope>, target: &'scope Path) -> Self {
        Self {
            scope,
            target,
            current: Batch::default(),
            pending: VecDeque::new(),
        }
    }

    pub(super) async fn buffer(
        &mut self,
        reader: impl AsyncRead,
        path: &SanitizedArchivePath,
        size: usize,
        directories: &mut FxHashSet<PathBuf>,
    ) -> Result<blake3::Hash, Error> {
        if self.current.files.len() == MAX_FILES || size > BATCH_SIZE - self.current.len() {
            self.submit(directories)?;
        }
        let batch = &mut self.current;
        let start = batch.len();
        let end = start + size;

        // Leave room for an extra byte to detect an understated size without
        // allocating more memory or trusting the local file header.
        if batch.bytes.is_empty() {
            batch.bytes = vec![0; BATCH_SIZE + 1];
        }
        let read = read_exact_or_eof(std::pin::pin!(reader), &mut batch.bytes[start..=end])
            .await
            .map_err(Error::io_or_zip)?;
        if read > size {
            return Err(Error::UncompressedSizeExceeded {
                path: path.to_path_buf(),
                expected: size as u64,
            });
        }
        if read < size {
            return Err(Error::BadUncompressedSize {
                path: path.to_path_buf(),
                computed: read as u64,
                expected: size as u64,
            });
        }

        let parent = path.as_path().parent();
        let create_parent = batch
            .files
            .last()
            .is_none_or(|prev| prev.path.as_path().parent() != parent)
            && parent.is_some_and(|dir| !directories.contains(dir));
        batch.files.push(File {
            path: path.clone(),
            bytes: start..end,
            create_parent,
        });
        Ok(blake3::hash(&batch.bytes[start..end]))
    }

    fn submit(&mut self, directories: &mut FxHashSet<PathBuf>) -> Result<(), Error> {
        let batch = std::mem::take(&mut self.current);
        let target = self.target;
        let (sender, receiver) = mpsc::channel();
        self.scope.spawn_fifo(move |_| {
            // Validation may fail while a worker is writing.
            let _ = sender.send(batch.write(target));
        });
        self.pending.push_back(receiver);

        if self.pending.len() == MAX_BATCHES
            && let Some(receiver) = self.pending.pop_front()
        {
            self.current = wait(&receiver)?;
            // Until a write completes, another worker must ensure the directory
            // exists too. Only then may subsequent batches skip that check.
            for file in self.current.files.drain(..) {
                if file.create_parent
                    && let Some(parent) = file.path.as_path().parent()
                {
                    directories.insert(parent.to_owned());
                }
            }
        }
        Ok(())
    }

    /// Write the partial batch here and wait for all outstanding writes.
    pub(super) fn finish(self) -> Result<(), Error> {
        self.current.write(self.target)?;
        for receiver in self.pending {
            wait(&receiver)?;
        }
        Ok(())
    }
}

fn wait(receiver: &Receiver<Result<Batch, Error>>) -> Result<Batch, Error> {
    receiver
        .recv()
        .map_err(|err| Error::Io(io::Error::other(err)))?
}
