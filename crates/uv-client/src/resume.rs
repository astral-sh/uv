use http::StatusCode;
use http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_RANGE, ETAG, HeaderValue, IF_RANGE, RANGE,
};
use http_content_range::ContentRange;
pub use http_content_range::ContentRangeBytes;
use reqwest::Response;
use tracing::warn;

use uv_redacted::SafeUrl;

use crate::RequestBuilder;

/// Tracks the `ETag` and expected file size across range requests.
pub struct DownloadResume {
    etag: HeaderValue,
    size: Option<u64>,
}

impl DownloadResume {
    /// A weak `ETag` can stay the same even if the bytes change. Without a strong `ETag` for
    /// `If-Range`, the caller must retry the entire download.
    pub fn new(response: &Response, size: Option<u64>) -> Option<Self> {
        if response.status() != StatusCode::PARTIAL_CONTENT
            && response
                .headers()
                .get(ACCEPT_RANGES)
                .is_none_or(|value| value != "bytes")
        {
            return None;
        }
        let etag = response.headers().get(ETAG)?;
        if etag.as_bytes().starts_with(b"W/") {
            return None;
        }
        Some(Self {
            etag: etag.clone(),
            size,
        })
    }

    /// Ask for the remaining bytes, or the entire file if the representation changed.
    pub fn request<'a>(&self, request: RequestBuilder<'a>, offset: u64) -> RequestBuilder<'a> {
        request
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, format!("bytes={offset}-"))
            .header(IF_RANGE, &self.etag)
    }

    /// Returns the byte range if the response continues the download at `offset`, or `None` otherwise.
    ///
    /// On success, records the total file size for subsequent range requests.
    pub fn content_range(
        &mut self,
        url: &SafeUrl,
        response: &Response,
        offset: u64,
    ) -> Option<ContentRangeBytes> {
        if response.status() != StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .get_all(ETAG)
                .iter()
                .any(|value| value != self.etag)
        {
            return None;
        }

        let Some(range) = self.parse_content_range(response, offset) else {
            warn!(
                "Invalid range request response from server that declares HTTP range \
                 request support, abandoning resumed download: {url}"
            );
            return None;
        };
        self.size = Some(range.complete_length);
        Some(range)
    }

    fn parse_content_range(&self, response: &Response, offset: u64) -> Option<ContentRangeBytes> {
        let range = ContentRange::parse(response.headers().get(CONTENT_RANGE)?.to_str().ok()?)?;
        let range = match range {
            ContentRange::Bytes(range) => range,
            ContentRange::UnboundBytes(range) => ContentRangeBytes {
                first_byte: range.first_byte,
                last_byte: range.last_byte,
                complete_length: self.size?,
            },
            ContentRange::Unsatisfied(_) => return None,
        };
        if range.first_byte != offset
            || range.last_byte >= range.complete_length
            || self.size.is_some_and(|size| size != range.complete_length)
        {
            return None;
        }
        Some(range)
    }
}
