//! Seek through a sequential wheel download using a bounded, speculative suffix.

use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;

use fs_err::File;
use futures::future::BoxFuture;
use tempfile::TempDir;
use tokio::io::DuplexStream;
use tokio::sync::oneshot;
use tokio_util::io::SyncIoBridge;

use crate::Error;
use crate::dirhash::{UnzipOutput, unzip_codec, unzip_codec_stream};

/// The decoder searches for the 22-byte end record before a possible ZIP comment.
const INITIAL_SUFFIX: u64 = 22 + u16::MAX as u64;

type FetchRange = dyn Fn(Range<u64>) -> BoxFuture<'static, Option<Vec<u8>>> + Send;

/// Optional random access to the same archive as the sequential response.
pub struct ZipRanges {
    pub length: u64,
    pub fetch: Box<FetchRange>,
}

pub(super) fn extract(
    source: DuplexStream,
    target: TempDir,
    hash_contents: bool,
    ranges: Option<ZipRanges>,
    cancelled: oneshot::Receiver<()>,
) -> Result<(TempDir, UnzipOutput), Error> {
    let mut source = BufReader::with_capacity(super::DEFAULT_BUF_SIZE, SyncIoBridge::new(source));
    let parent = target
        .path()
        .parent()
        .ok_or_else(|| Error::Io(io::Error::other("missing temporary directory parent")))?;
    let file = tempfile::tempfile_in(parent).map_err(Error::Io)?;
    let mut file = File::from_parts(file, parent);
    let Some(ranges) = ranges.filter(|ranges| ranges.length > INITIAL_SUFFIX) else {
        io::copy(&mut source, &mut file).map_err(Error::Io)?;
        let output = unzip_codec(file, target.path(), hash_contents)?;
        return Ok((target, output));
    };

    let mut reader = Download {
        source,
        file,
        ranges,
        cancelled,
        suffix: Vec::new(),
        downloaded: 0,
        position: 0,
    };
    reader.extend_suffix(INITIAL_SUFFIX);
    if reader.suffix.is_empty() {
        // Without the index, finish the download and extract in parallel.
        io::copy(&mut reader.source, &mut reader.file).map_err(Error::Io)?;
        let output = unzip_codec(reader.file, target.path(), hash_contents)?;
        return Ok((target, output));
    }
    let result = unzip_codec_stream(&mut reader, target.path(), hash_contents);
    // Even an apparent framing error may have come from a stale range response.
    if reader.verify().map_err(Error::Io)? {
        return Ok((target, result?));
    }

    if !matches!(
        reader.cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        return Err(Error::Io(io::Error::other("ZIP download cancelled")));
    }
    tracing::debug!("ZIP range response differed from download; reopening completed archive");
    let fresh = tempfile::tempdir_in(parent).map_err(Error::Io)?;
    target.close().map_err(Error::Io)?;
    let output = unzip_codec(reader.file, fresh.path(), hash_contents)?;
    Ok((fresh, output))
}

struct Download {
    source: BufReader<SyncIoBridge<DuplexStream>>,
    file: File,
    ranges: ZipRanges,
    cancelled: oneshot::Receiver<()>,
    suffix: Vec<u8>,
    downloaded: u64,
    position: u64,
}

impl Download {
    fn suffix_start(&self) -> u64 {
        self.ranges.length - self.suffix.len() as u64
    }

    /// Grow the suffix backwards as the decoder discovers the directory bounds.
    /// Large directories and servers without range support use the sequential file.
    fn extend_suffix(&mut self, needed: u64) {
        const LIMIT: u64 = 8 * 1024 * 1024;
        if needed > LIMIT || needed == self.ranges.length {
            return;
        }
        let length = needed
            .max(INITIAL_SUFFIX)
            .max(2 * self.suffix.len() as u64)
            .min(LIMIT);
        let start = self.ranges.length.saturating_sub(length);
        let end = self.suffix_start();
        let bytes = tokio::runtime::Handle::current().block_on(async {
            tokio::select! {
                bytes = (self.ranges.fetch)(start..end) => bytes,
                _ = &mut self.cancelled => None,
            }
        });
        if let Some(mut bytes) = bytes
            && bytes.len() as u64 == end - start
        {
            bytes.append(&mut self.suffix);
            self.suffix = bytes;
        }
    }

    fn verify(&mut self) -> io::Result<bool> {
        self.file.seek(SeekFrom::Start(self.downloaded))?;
        self.downloaded += io::copy(&mut self.source, &mut self.file)?;
        if self.downloaded != self.ranges.length {
            return Ok(false);
        }
        self.file.seek(SeekFrom::Start(self.suffix_start()))?;
        let mut buffer = vec![0; super::DEFAULT_BUF_SIZE];
        for expected in self.suffix.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            self.file.read_exact(actual)?;
            if actual != expected {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Read for Download {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.position >= self.ranges.length {
            return Ok(0);
        }
        // Once we start staging the sequential response, all further reads can wait for it.
        if self.downloaded == 0 && self.position < self.suffix_start() {
            self.extend_suffix(self.ranges.length - self.position);
        }
        let count = if self.position >= self.suffix_start() {
            let offset =
                usize::try_from(self.position - self.suffix_start()).map_err(io::Error::other)?;
            (&self.suffix[offset..]).read(buffer)?
        } else {
            if self.position >= self.downloaded {
                self.file.seek(SeekFrom::Start(self.downloaded))?;
                while self.position >= self.downloaded {
                    let bytes = self.source.fill_buf()?;
                    if bytes.is_empty() {
                        return Ok(0);
                    }
                    self.file.write_all(bytes)?;
                    let count = bytes.len();
                    self.source.consume(count);
                    self.downloaded += count as u64;
                }
            }
            self.file.seek(SeekFrom::Start(self.position))?;
            self.file.read(buffer)?
        };
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for Download {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.ranges.length.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}
