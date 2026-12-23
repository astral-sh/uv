//! Write batches of small files while the ZIP reader decompresses subsequent entries.

use std::io::{self, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};

use futures::executor::block_on;
use rayon::Scope;
use tokio::io::AsyncRead;

use crate::Error;
use crate::archive_path::SanitizedArchivePath;
use crate::dirhash::{UnzipOutput, read_exact_or_eof};

// When a wheel puts thousands of files in a few directories, concurrent
// writers contend on the same parents. Keep those wheels on the serial path.
pub(super) const MIN_DIRECTORIES: usize = 128;

// Bound both the bytes and the number of paths, even for wheels full of empty files.
const MAX_FILE_SIZE: usize = 128 * 1024;
const BATCH_SIZE: usize = 512 * 1024;
const MAX_FILES: usize = 64;

pub(super) fn enabled() -> bool {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return false;
    }
    uv_threads::initialize_rayon_once();
    rayon::current_num_threads() > 1
}

/// FAT and some network filesystems allocate short names in creation order.
/// A later ZIP member can use an alias before we even know we need to preserve
/// that order. Only batch on known filesystems that don't allocate such names.
#[cfg(target_os = "linux")]
fn supports_batching(path: &Path) -> bool {
    use nix::sys::statfs::{
        BTRFS_SUPER_MAGIC, EXT4_SUPER_MAGIC, F2FS_SUPER_MAGIC, FsType, OVERLAYFS_SUPER_MAGIC,
        TMPFS_MAGIC, statfs,
    };
    // Defined in linux/magic.h. The nix constant isn't available on musl or OHOS.
    const XFS_SUPER_MAGIC: FsType = FsType(0x5846_5342);

    statfs(path).is_ok_and(|fs| {
        matches!(
            fs.filesystem_type(),
            BTRFS_SUPER_MAGIC
                | EXT4_SUPER_MAGIC
                | F2FS_SUPER_MAGIC
                | OVERLAYFS_SUPER_MAGIC
                | TMPFS_MAGIC
                | XFS_SUPER_MAGIC
        )
    })
}

#[cfg(target_os = "macos")]
fn supports_batching(path: &Path) -> bool {
    // HFS+ can resolve aliases by catalog ID, which depends on creation order.
    nix::sys::statfs::statfs(path).is_ok_and(|fs| fs.filesystem_type_name() == "apfs")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn supports_batching(_: &Path) -> bool {
    false
}

/// Join all writes before releasing the temporary directory, including when
/// validation fails. A write error must wake a reader waiting on the download.
pub(super) fn unzip(reader: impl AsyncRead + Unpin, target: &Path) -> Result<UnzipOutput, Error> {
    unzip_with_support(reader, target, None)
}

fn unzip_with_support(
    reader: impl AsyncRead + Unpin,
    target: &Path,
    supported: Option<bool>,
) -> Result<UnzipOutput, Error> {
    let (failure, mut failed) = tokio::sync::mpsc::channel(1);
    let mut partial = Batch::default();
    let result = rayon::in_place_scope(|scope| {
        let writes = Writes {
            scope,
            target,
            failure: &failure,
            supported,
            current: &mut partial,
            spare: Batch::default(),
            pending: None,
        };
        block_on(Box::pin(async {
            tokio::select! {
                biased;
                Some(err) = failed.recv() => Err(err),
                result = super::unzip_inner(reader, target, super::Extraction::Hashed(Some(writes)), false) => result,
            }
        }))
    });
    // The ZIP reader can fail while a write is still running. After joining
    // the scope, prefer the local error to a streaming error that might retry
    // the same bad write after downloading the wheel again.
    let result = result.map_err(|err| failed.try_recv().unwrap_or(err));
    if let Err(err) = &result
        && !err.is_output_error()
    {
        // A bad header or interrupted read can leave completed files in
        // the partial batch. Surface conflicts there before retrying too.
        partial.write(target)?;
    }
    result
}

#[derive(Default)]
struct Batch {
    files: Vec<(SanitizedArchivePath, Range<usize>)>,
    bytes: Vec<u8>,
}

impl Batch {
    fn len(&self) -> usize {
        self.files.last().map_or(0, |(_, bytes)| bytes.end)
    }

    fn write(mut self, target: &Path) -> Result<Self, Error> {
        for (path, bytes) in self.files.drain(..) {
            super::create_new_file(target, &path)?
                .write_all(&self.bytes[bytes])
                .map_err(|err| Error::write_entry(path.as_path(), err))?;
        }
        Ok(self)
    }
}

/// Alternate between two buffers. While the reader fills one, an
/// install worker writes the other and returns it for reuse.
pub(super) struct Writes<'a, 'scope> {
    scope: &'a Scope<'scope>,
    target: &'scope Path,
    failure: &'scope tokio::sync::mpsc::Sender<Error>,
    /// Check the target filesystem only when the first entry is eligible.
    supported: Option<bool>,
    current: &'a mut Batch,
    /// The second buffer when neither batch is in flight.
    spare: Batch,
    pending: Option<Receiver<Batch>>,
}

impl Writes<'_, '_> {
    /// Return `None` without consuming the reader if this entry won't fit.
    pub(super) async fn try_buffer(
        &mut self,
        reader: impl AsyncRead,
        path: &SanitizedArchivePath,
        size: Option<u64>,
    ) -> Result<Option<blake3::Hash>, Error> {
        let Some(size) = size
            .and_then(|size| usize::try_from(size).ok())
            .filter(|size| *size <= MAX_FILE_SIZE)
        else {
            // A highly compressed entry can keep a synchronous writer busy
            // without yielding. Surface errors before copying it.
            self.flush()?;
            return Ok(None);
        };
        if !*self
            .supported
            .get_or_insert_with(|| supports_batching(self.target))
        {
            return Ok(None);
        }
        if size > BATCH_SIZE - self.current.len() {
            self.submit()?;
        }
        let batch = &mut *self.current;
        let start = batch.len();
        let end = start + size;

        // Leave room for an extra byte to detect an understated size without
        // allocating more memory or trusting the local file header.
        if batch.bytes.is_empty() {
            batch.bytes = vec![0; BATCH_SIZE + 1];
        }
        // Remember the path even if the body is interrupted. On error we
        // can still check for an alias without writing incomplete bytes.
        let index = batch.files.len();
        batch.files.push((path.clone(), start..start));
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

        let digest = blake3::hash(&batch.bytes[start..end]);
        batch.files[index].1.end = end;
        if batch.files.len() == MAX_FILES || end == BATCH_SIZE {
            self.submit()?;
        }
        Ok(Some(digest))
    }

    fn submit(&mut self) -> Result<(), Error> {
        let batch = std::mem::replace(self.current, std::mem::take(&mut self.spare));
        let target = self.target;
        let failure = self.failure;
        let (sender, receiver) = mpsc::channel();
        self.scope.spawn(move |_| match batch.write(target) {
            Ok(batch) => {
                let _ = sender.send(batch);
            }
            Err(err) => {
                let _ = failure.try_send(err);
            }
        });
        // Submit before waiting so a worker can start the next batch immediately.
        if let Some(previous) = self.pending.replace(receiver) {
            *self.current = wait(&previous)?;
        }
        Ok(())
    }

    /// Release both buffers once no more entries can be batched.
    pub(super) fn finish(mut self) -> Result<(), Error> {
        self.flush()?;
        // The caller retains this batch for error handling after the scope joins.
        *self.current = Batch::default();
        Ok(())
    }

    /// Wait before an unbounded read and retain both buffers for later entries.
    pub(super) fn flush(&mut self) -> Result<(), Error> {
        if !self.current.files.is_empty() {
            *self.current = std::mem::take(self.current).write(self.target)?;
        }
        if let Some(receiver) = self.pending.take() {
            self.spare = std::mem::replace(self.current, wait(&receiver)?);
        }
        Ok(())
    }
}

fn wait(receiver: &Receiver<Batch>) -> Result<Batch, Error> {
    receiver
        .recv()
        .map_err(|err| Error::Io(io::Error::other(err)))
}

#[cfg(test)]
mod tests;
