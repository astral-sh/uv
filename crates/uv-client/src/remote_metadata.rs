use async_http_range_reader::{AsyncHttpRangeReader, AsyncHttpRangeReaderError};
use futures::io::BufReader;
use http::{HeaderMap, StatusCode};
use http_content_range::ContentRange;
use reqwest::Response;
use tokio_util::compat::TokioAsyncReadCompatExt;

use uv_distribution_filename::WheelFilename;
use uv_extract::ZIP_SUFFIX_SIZE;
use uv_metadata::{WheelMetadata, find_archive_dist_info, read_archive_variant_entry};
use uv_preview::ZipBackend;
use uv_redacted::SafeUrl;

use crate::{Error, ErrorKind, RedirectClientWithMiddleware};

/// Check the advertised wheel size before the range reader starts fetching bytes.
pub(crate) fn check_wheel_length(
    url: &SafeUrl,
    actual: u64,
    limit: Option<u64>,
) -> Result<(), Error> {
    if let Some(expected) = limit
        && actual > expected
    {
        return Err(ErrorKind::MismatchedContentLength {
            url: url.clone(),
            expected,
            actual,
        }
        .into());
    }
    Ok(())
}

/// Seed the range reader with the ZIP directory at the end of the wheel.
pub(crate) async fn reader_from_zip_suffix(
    client: RedirectClientWithMiddleware,
    response: Response,
    url: &SafeUrl,
    mut headers: HeaderMap,
    download_limit: Option<u64>,
) -> Result<AsyncHttpRangeReader, Error> {
    let request_url = url.clone().into_unsafe_url();
    // Follow-up ranges go to the original URL. Retry from HEAD on a cross-origin
    // redirect so we never send the artifact host's ETag to the redirecting host.
    let Some(length) =
        zip_suffix_length(&response).filter(|_| response.url().origin() == request_url.origin())
    else {
        return Err(ErrorKind::AsyncHttpRangeReader(
            url.clone(),
            AsyncHttpRangeReaderError::HttpRangeRequestUnsupported,
        )
        .into());
    };
    check_wheel_length(url, length, download_limit)?;

    // If the wheel changes, the reader rejects the full response and we retry
    // from HEAD with a new directory. If-Range requires a strong ETag.
    if let Some(etag) = response.headers().get(http::header::ETAG)
        && let [b'"', .., b'"'] = etag.as_bytes()
    {
        headers.insert(http::header::IF_RANGE, etag.clone());
    }
    AsyncHttpRangeReader::from_range_response(client, response, request_url, headers)
        .await
        .map_err(|err| ErrorKind::AsyncHttpRangeReader(url.clone(), err).into())
}

/// A suffix GET must identify the complete size and cover the requested end of the file.
fn zip_suffix_length(response: &Response) -> Option<u64> {
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let Some(ContentRange::Bytes(range)) = response
        .headers()
        .get(http::header::CONTENT_RANGE)
        .and_then(|header| header.to_str().ok())
        .and_then(ContentRange::parse)
    else {
        return None;
    };
    (range.first_byte == range.complete_length.saturating_sub(ZIP_SUFFIX_SIZE)
        && range.last_byte.checked_add(1) == Some(range.complete_length))
    .then_some(range.complete_length)
}

/// Read `METADATA` and, for a variant wheel, validate `variant.json` using HTTP range requests.
///
/// This method is derived from `prefix-dev/rip`, which is available under the following BSD-3
/// Clause license:
///
/// ```text
/// BSD 3-Clause License
///
/// Copyright (c) 2023, prefix.dev GmbH
///
/// Redistribution and use in source and binary forms, with or without
/// modification, are permitted provided that the following conditions are met:
///
/// 1. Redistributions of source code must retain the above copyright notice, this
///    list of conditions and the following disclaimer.
///
/// 2. Redistributions in binary form must reproduce the above copyright notice,
///    this list of conditions and the following disclaimer in the documentation
///    and/or other materials provided with the distribution.
///
/// 3. Neither the name of the copyright holder nor the names of its
///    contributors may be used to endorse or promote products derived from
///    this software without specific prior written permission.
///
/// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
/// AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
/// IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
/// DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
/// FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
/// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
/// SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
/// CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
/// OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
/// OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
/// ```
///
/// Additional work and modifications to the originating source are available under the
/// Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
/// or MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>), as per the
/// rest of the crate.
pub(crate) async fn wheel_metadata_from_remote_zip(
    filename: &WheelFilename,
    debug_name: &SafeUrl,
    reader: &mut AsyncHttpRangeReader,
) -> Result<WheelMetadata, Error> {
    const CENTRAL_DIRECTORY_SIZE: u64 = 16384;

    if uv_extract::zip_reader_backend() == ZipBackend::ZipCodec {
        return uv_metadata::read_codec_metadata_with_prefetch(
            filename,
            reader,
            async |reader, record| {
                // Local headers are still unverified. Bound speculative reads of oversized records.
                let end = record.end.min(record.start.saturating_add(1024 * 1024));
                reader.prefetch(record.start..end).await;
            },
        )
        .await
        .map_err(|err| ErrorKind::Metadata(debug_name.to_string(), err).into());
    }

    // Prefetch the typical central directory for the async-zip reader.
    reader
        .prefetch(reader.len().saturating_sub(CENTRAL_DIRECTORY_SIZE)..reader.len())
        .await;

    // Construct a zip reader to uses the stream.
    let buf = BufReader::new(reader.compat());
    let mut reader = async_zip::base::read::seek::ZipFileReader::new(buf)
        .await
        .map_err(|err| ErrorKind::Zip(filename.clone(), err))?;

    let ((metadata_idx, metadata_entry), dist_info_stem) = find_archive_dist_info(
        filename,
        reader
            .file()
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| Some(((idx, e), e.filename().as_str().ok()?))),
    )
    .map_err(|err| ErrorKind::Metadata(debug_name.to_string(), err))?;
    let variant = filename
        .variant()
        .map(|label| (label, format!("{dist_info_stem}.dist-info/variant.json")));

    let offset = metadata_entry.header_offset();

    // The ZIP reader uses a `BufReader`, which reads in chunks of 8192. Round the
    // prefetch size up to the nearest multiple of the buffer size.
    let buffer_size = 8192;
    let end = metadata_entry
        .compressed_size()
        .checked_add(30) // Header size in bytes
        .and_then(|size| size.checked_add(metadata_entry.filename().as_bytes().len() as u64))
        .and_then(|size| size.checked_next_multiple_of(buffer_size))
        .and_then(|size| offset.checked_add(size));

    // Prefetching is optional. The ZIP reader validates the entry range when it is opened.
    if let Some(end) = end {
        reader
            .inner_mut()
            .get_mut()
            .get_mut()
            .prefetch(offset..end)
            .await;
    }

    // Read the contents of the `METADATA` file.
    let mut core = Vec::new();
    reader
        .reader_with_entry(metadata_idx)
        .await
        .map_err(|err| ErrorKind::Zip(filename.clone(), err))?
        .read_to_end_checked(&mut core)
        .await
        .map_err(|err| ErrorKind::Zip(filename.clone(), err))?;

    // Check that `variant.json` describes the variant named in the filename, so the resolver
    // can mark the version unavailable if the wheel is malformed.
    let variant = if let Some((label, path)) = variant {
        let metadata = read_archive_variant_entry(&mut reader, &path, label)
            .await
            .map_err(|err| ErrorKind::Metadata(debug_name.to_string(), err))?;
        Some(Box::new(metadata))
    } else {
        None
    };
    Ok(WheelMetadata { core, variant })
}
