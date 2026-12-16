use std::error::Error;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use futures::io::{AsyncRead, AsyncReadExt, Take};

use uv_errors::format_bytes;

/// A reader that fails as soon as it reads past the expected download size.
pub struct BoundedDownload<R> {
    reader: Take<R>,
    expected_size: Option<u64>,
}

impl<R: AsyncRead> BoundedDownload<R> {
    pub fn new(reader: R, expected_size: Option<u64>) -> Self {
        Self::with_offset(reader, expected_size, 0)
    }

    /// Resume after `offset` bytes, keeping the full expected size for diagnostics.
    pub fn with_offset(reader: R, expected_size: Option<u64>, offset: u64) -> Self {
        // Read one extra byte to distinguish an oversized download from an exact fit.
        let expected_size = expected_size.filter(|&size| size < u64::MAX);
        let limit = expected_size.map_or(u64::MAX, |size| size.saturating_sub(offset) + 1);
        // Apply the limit before adapting to Tokio. Tokio's `Take` gives `Compat`
        // an uninitialized buffer, forcing it to zero the buffer on every poll.
        Self {
            reader: reader.take(limit),
            expected_size,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for BoundedDownload<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let n = ready!(Pin::new(&mut this.reader).poll_read(cx, buf))?;
        if let Some(expected) = this.expected_size
            && this.reader.limit() == 0
        {
            // Returning EOF here would make a truncated archive look like a retryable read failure.
            return Poll::Ready(Err(io::Error::other(DownloadTooLarge { expected })));
        }
        Poll::Ready(Ok(n))
    }
}

/// A distribution download exceeded its expected size.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("Size mismatch: expected {}, but downloaded more", format_bytes(*expected))]
pub struct DownloadTooLarge {
    expected: u64,
}

impl DownloadTooLarge {
    /// Recover a size mismatch wrapped by an archive reader or hasher.
    pub fn from_error(err: &dyn Error) -> Option<Self> {
        crate::retry::find_source::<Self>(err).copied()
    }
}
