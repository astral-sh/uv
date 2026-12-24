//! Seek through a sequential wheel download using a bounded, speculative suffix.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;

use fs_err::File;
use futures::future::BoxFuture;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::io::SyncIoBridge;

use crate::dirhash::{UnzipOutput, unzip_codec, unzip_codec_stream};
use crate::{Error, ZIP_SUFFIX_SIZE};

/// Request a bounded interval or discover the archive length from its suffix.
pub enum ZipRange {
    Bytes(Range<u64>),
    Suffix(u64),
}

/// A range of bytes and the length of the complete archive.
pub struct FetchedRange {
    pub length: u64,
    pub bytes: Vec<u8>,
}

type FetchRange = dyn Fn(ZipRange) -> BoxFuture<'static, Option<FetchedRange>> + Send;

/// Optional random access to the same archive as the sequential response.
pub struct ZipRanges {
    pub length: Option<u64>,
    pub fetch: Box<FetchRange>,
}

pub(super) fn extract(
    source: DuplexStream,
    target: TempDir,
    hash_contents: bool,
    ranges: Option<ZipRanges>,
    mut cancelled: oneshot::Receiver<()>,
) -> Result<(TempDir, UnzipOutput), Error> {
    let parent = target
        .path()
        .parent()
        .ok_or_else(|| Error::Io(io::Error::other("missing temporary directory parent")))?;
    let file = tempfile::tempfile_in(parent).map_err(Error::Io)?;
    let mut body = Body {
        runtime: Handle::current(),
        source: BufReader::with_capacity(super::DEFAULT_BUF_SIZE, source),
        file: File::from_parts(file, parent),
        downloaded: 0,
    };

    let probe = match ranges {
        Some(ranges) => body
            .probe(&ranges)
            .map_err(Error::Io)?
            .map(|suffix| (ranges, suffix)),
        None => None,
    };
    let Some((ranges, suffix)) = probe else {
        body.finish().map_err(Error::Io)?;
        let output = unzip_codec(body.file, target.path(), hash_contents)?;
        return Ok((target, output));
    };
    let mut reader = Download {
        body,
        ranges,
        length: suffix.length,
        suffix: suffix.bytes,
        position: 0,
        indexing: true,
    };
    let result = unzip_codec_stream(&mut reader, target.path(), hash_contents);
    // Even an apparent framing error may have come from a stale range response.
    if reader.verify().map_err(Error::Io)? {
        return Ok((target, result?));
    }

    if !matches!(
        cancelled.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        return Err(Error::Io(io::Error::other("ZIP download cancelled")));
    }
    tracing::debug!("ZIP range response differed from download; reopening completed archive");
    let fresh = tempfile::tempdir_in(parent).map_err(Error::Io)?;
    target.close().map_err(Error::Io)?;
    let output = unzip_codec(reader.body.file, fresh.path(), hash_contents)?;
    Ok((fresh, output))
}

/// The authoritative response, hashed upstream and staged in order.
struct Body {
    // The extractor enters its own writer pool. Poll HTTP requests on the download runtime.
    runtime: Handle,
    source: BufReader<DuplexStream>,
    file: File,
    downloaded: u64,
}

impl Body {
    fn probe(&mut self, ranges: &ZipRanges) -> io::Result<Option<FetchedRange>> {
        // Wheels that fit in the download pipe rarely benefit from another round trip.
        let cutoff = super::PIPE_BUFFER_SIZE as u64;
        let request = match ranges.length {
            Some(length) if length <= cutoff => return Ok(None),
            Some(length) => ZipRange::Bytes(length - ZIP_SUFFIX_SIZE..length),
            None if self.stage_through(cutoff)? => ZipRange::Suffix(ZIP_SUFFIX_SIZE),
            None => return Ok(None),
        };
        let response = self.fetch((ranges.fetch)(request))?;
        Ok(response.filter(|suffix| {
            suffix.length > self.downloaded
                && suffix.length > cutoff
                && ranges
                    .length
                    .is_none_or(|expected| expected == suffix.length)
                && suffix.bytes.len() as u64 == ZIP_SUFFIX_SIZE
        }))
    }

    /// Keep draining the pipe while the server prepares a range. Drop the request at EOF.
    fn fetch(
        &mut self,
        mut request: BoxFuture<'static, Option<FetchedRange>>,
    ) -> io::Result<Option<FetchedRange>> {
        self.file.seek(SeekFrom::Start(self.downloaded))?;
        self.runtime.clone().block_on(async {
            loop {
                tokio::select! {
                    response = &mut request => return Ok(response),
                    staged = self.stage() => {
                        if !staged? {
                            return Ok(None);
                        }
                    }
                }
            }
        })
    }

    /// Stage the byte at `offset`, returning false if the response ends first.
    fn stage_through(&mut self, offset: u64) -> io::Result<bool> {
        if offset < self.downloaded {
            return Ok(true);
        }
        self.file.seek(SeekFrom::Start(self.downloaded))?;
        self.runtime.clone().block_on(async {
            while self.downloaded <= offset {
                if !self.stage().await? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// Called on the blocking extraction worker with the cursor at the end of the staged file.
    async fn stage(&mut self) -> io::Result<bool> {
        let bytes = self.source.fill_buf().await?;
        if bytes.is_empty() {
            return Ok(false);
        }
        self.file.write_all(bytes)?;
        let count = bytes.len();
        self.source.consume(count);
        self.downloaded += count as u64;
        Ok(true)
    }

    fn finish(&mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(self.downloaded))?;
        self.downloaded += io::copy(&mut SyncIoBridge::new(&mut self.source), &mut self.file)?;
        Ok(())
    }
}

struct Download {
    body: Body,
    ranges: ZipRanges,
    length: u64,
    suffix: Vec<u8>,
    position: u64,
    indexing: bool,
}

impl Download {
    fn suffix_start(&self) -> u64 {
        self.length - self.suffix.len() as u64
    }

    /// Grow the suffix backwards as the decoder discovers the directory bounds.
    /// Large directories and servers without range support use the sequential file.
    fn extend_suffix(&mut self, needed: u64) -> io::Result<()> {
        const LIMIT: u64 = 8 * 1024 * 1024;
        if needed > LIMIT || needed == self.length {
            return Ok(());
        }
        let length = needed
            .max(ZIP_SUFFIX_SIZE)
            .max(2 * self.suffix.len() as u64)
            .min(LIMIT);
        let start = self.length.saturating_sub(length);
        let end = self.suffix_start();
        let response = self
            .body
            .fetch((self.ranges.fetch)(ZipRange::Bytes(start..end)))?;
        if let Some(mut range) = response
            && range.length == self.length
            && range.bytes.len() as u64 == end - start
        {
            range.bytes.append(&mut self.suffix);
            self.suffix = range.bytes;
        }
        Ok(())
    }

    fn verify(&mut self) -> io::Result<bool> {
        self.body.finish()?;
        if self.body.downloaded != self.length {
            return Ok(false);
        }
        self.body.file.seek(SeekFrom::Start(self.suffix_start()))?;
        let mut buffer = vec![0; super::DEFAULT_BUF_SIZE];
        for expected in self.suffix.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            self.body.file.read_exact(actual)?;
            if actual != expected {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Read for Download {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.position >= self.length {
            return Ok(0);
        }
        // Only extend the speculative suffix while reading the index.
        if self.indexing
            && self.position >= self.body.downloaded
            && self.position < self.suffix_start()
        {
            self.extend_suffix(self.length - self.position)?;
        }
        let count = if self.position >= self.suffix_start() {
            let offset =
                usize::try_from(self.position - self.suffix_start()).map_err(io::Error::other)?;
            (&self.suffix[offset..]).read(buffer)?
        } else {
            self.indexing = false;
            if !self.body.stage_through(self.position)? {
                return Ok(0);
            }
            self.body.file.seek(SeekFrom::Start(self.position))?;
            self.body.file.read(buffer)?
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
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}
