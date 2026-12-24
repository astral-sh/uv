//! Read metadata from wheels and source distributions.
//!
//! This module reads all fields exhaustively. The fields are defined in the [Core metadata
//! specification](https://packaging.python.org/en/latest/specifications/core-metadata/).

use std::io;
use std::ops::Range;
use std::path::Path;

use async_zip::base::read::seek::ZipFileReader;
use futures::executor::block_on;
use futures::io::{AllowStdIo, AsyncBufRead, AsyncSeek, BufReader};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use zip_codec::{IndexedEntry, Member, ZipArchive};

use uv_distribution_filename::{VariantLabel, WheelFilename};
use uv_distribution_types::{VariantsJsonContent, VariantsJsonParseError};
use uv_normalize::InvalidNameError;
use uv_preview::ZipBackend;
use uv_pypi_types::ResolutionMetadata;

pub use dist_info_stem::DistInfoStem;

mod dist_info_stem;

/// The contents of `METADATA` and any variant requirements read from a remote wheel.
#[derive(Debug)]
pub struct WheelMetadata {
    pub core: Vec<u8>,
    pub variant: Option<Box<VariantsJsonContent>>,
}

/// The caller is responsible for attaching the path or url we failed to read.
#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to decode ZIP archive")]
    ZipCodec(#[from] zip_codec::DecodeError),
    #[error("Failed to stage wheel for metadata extraction")]
    Stage(#[source] io::Error),
    #[error("Failed to read `dist-info` metadata from built wheel")]
    DistInfo,
    #[error("No .dist-info directory found")]
    MissingDistInfo,
    #[error("Multiple .dist-info directories found: {0}")]
    MultipleDistInfo(String),
    #[error(
        "The .dist-info directory does not consist of the normalized package name and version: {0}"
    )]
    MissingDistInfoSegments(String),
    #[error("The .dist-info directory `{0}` does not start with the normalized package name: {1}")]
    MissingDistInfoPackageName(String, String),
    #[error("The .dist-info directory name contains invalid characters")]
    InvalidName(#[from] InvalidNameError),
    #[error("The metadata at `{0}` is invalid")]
    InvalidMetadata(String, Box<uv_pypi_types::MetadataError>),
    #[error("Missing `variant.json` in the wheel's .dist-info directory")]
    MissingVariantMetadata,
    #[error(transparent)]
    InvalidVariantMetadata(#[from] VariantsJsonParseError),
    #[error("Bad CRC (got {computed:08x}, expected {expected:08x}) for file: {path}")]
    BadCrc32 {
        path: String,
        computed: u32,
        expected: u32,
    },
    #[error("Failed to read from zip file")]
    AsyncZip(#[source] async_zip::error::ZipError),
    #[error("Failed to read `{0}` from wheel")]
    ReadEntry(String, #[source] io::Error),
    #[error(
        "Archive contains a file with an unsupported compression method; files must be compressed with 'stored', 'DEFLATE', or 'zstd'"
    )]
    UnsupportedCompression,
    // No `#[from]` to enforce manual review of `io::Error` sources.
    #[error(transparent)]
    Io(io::Error),
}

impl From<async_zip::error::ZipError> for Error {
    fn from(err: async_zip::error::ZipError) -> Self {
        match err {
            async_zip::error::ZipError::CompressionNotSupported(_) => Self::UnsupportedCompression,
            o => Self::AsyncZip(o),
        }
    }
}

/// Find the `.dist-info` directory in a zipped wheel.
///
/// Returns the validated [`DistInfoStem`].
///
/// Reference implementation: <https://github.com/pypa/pip/blob/36823099a9cdd83261fdbc8c1d2a24fa2eea72ca/src/pip/_internal/utils/wheel.py#L38>
pub fn find_archive_dist_info<'a, T: Copy>(
    filename: &WheelFilename,
    files: impl Iterator<Item = (T, &'a str)>,
) -> Result<(T, DistInfoStem<'a>), Error> {
    let metadatas: Vec<_> = files
        .filter_map(|(payload, path)| {
            let (dist_info_dir, file) = path.split_once('/')?;
            if file != "METADATA" {
                return None;
            }
            let dist_info_stem = dist_info_dir.strip_suffix(".dist-info")?;
            Some((payload, dist_info_stem))
        })
        .collect();

    // Like `pip`, assert that there is exactly one `.dist-info` directory.
    let (payload, dist_info_stem) = match metadatas[..] {
        [] => {
            return Err(Error::MissingDistInfo);
        }
        [(payload, path)] => (payload, path),
        _ => {
            return Err(Error::MultipleDistInfo(
                metadatas
                    .into_iter()
                    .map(|(_, dist_info_dir)| dist_info_dir.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }
    };

    Ok((payload, DistInfoStem::new(dist_info_stem, &filename.name)?))
}

/// Return the validated [`DistInfoStem`] if the path is the requested entry.
fn dist_info_entry<'a>(
    path: &'a str,
    filename: &WheelFilename,
    entry_name: &str,
) -> Result<Option<DistInfoStem<'a>>, Error> {
    let Some((dist_info_dir, file)) = path.split_once('/') else {
        return Ok(None);
    };
    if file != entry_name {
        return Ok(None);
    }
    let Some(dist_info_stem) = dist_info_dir.strip_suffix(".dist-info") else {
        return Ok(None);
    };

    DistInfoStem::new(dist_info_stem, &filename.name).map(Some)
}

/// Given an archive, read the `METADATA` from the `.dist-info` directory.
pub fn read_archive_metadata(
    filename: &WheelFilename,
    reader: impl std::io::BufRead + std::io::Seek + Unpin,
) -> Result<Vec<u8>, Error> {
    block_on(async {
        if uv_extract::zip_reader_backend() == ZipBackend::ZipCodec {
            return Ok(
                read_codec_metadata(filename, AllowStdIo::new(reader).compat())
                    .await?
                    .core,
            );
        }
        let mut zip_reader = ZipFileReader::new(AllowStdIo::new(reader)).await?;

        let (metadata_index, dist_info_stem) = find_archive_dist_info(
            filename,
            zip_reader
                .file()
                .entries()
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| Some((index, entry.filename().as_str().ok()?))),
        )?;
        if let Some(label) = filename.variant() {
            let path = format!("{dist_info_stem}.dist-info/variant.json");
            read_archive_variant_entry(&mut zip_reader, &path, label).await?;
        }

        let mut buffer = Vec::new();
        zip_reader
            .reader_with_entry(metadata_index)
            .await?
            .read_to_end_checked(&mut buffer)
            .await?;

        Ok(buffer)
    })
}

fn codec_dist_info<'a>(
    filename: &WheelFilename,
    entries: &'a [IndexedEntry],
) -> Result<(usize, DistInfoStem<'a>), Error> {
    find_archive_dist_info(
        filename,
        entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (index, entry.directory().path())),
    )
}

async fn codec_file<R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin>(
    archive: &mut ZipArchive<R>,
    index: usize,
) -> Result<Vec<u8>, Error> {
    let Some(Member::File { mut payload, .. }) = archive.member(index).await? else {
        return Err(Error::DistInfo);
    };
    let mut contents = Vec::new();
    payload.read_to_end(&mut contents).await?;
    Ok(contents)
}

async fn codec_variant<R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin>(
    archive: &mut ZipArchive<R>,
    path: &str,
    label: &VariantLabel,
) -> Result<VariantsJsonContent, Error> {
    let index = archive
        .entries()
        .iter()
        .position(|entry| entry.directory().path() == path)
        .ok_or(Error::MissingVariantMetadata)?;
    let contents = codec_file(archive, index).await?;
    Ok(VariantsJsonContent::from_wheel(&contents, label)?)
}

/// Read just the metadata members from a seekable wheel, including HTTP range readers.
async fn read_codec_metadata<R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin>(
    filename: &WheelFilename,
    reader: R,
) -> Result<WheelMetadata, Error> {
    read_codec_metadata_with_prefetch(filename, reader, async |_, _| {}).await
}

/// Allow a range reader to prefetch the metadata record after indexing the ZIP.
pub async fn read_codec_metadata_with_prefetch<
    R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin,
>(
    filename: &WheelFilename,
    reader: R,
    prefetch: impl AsyncFnOnce(&mut R, Range<u64>),
) -> Result<WheelMetadata, Error> {
    let mut archive = uv_extract::open_zip(reader).await?;
    let (index, stem) = codec_dist_info(filename, archive.entries())?;
    let variant = filename
        .variant()
        .map(|label| (label, format!("{stem}.dist-info/variant.json")));
    let record = archive.entries()[index].record_range();
    prefetch(archive.reader_mut().await?, record).await;
    let core = codec_file(&mut archive, index).await?;
    let variant = if let Some((label, path)) = variant {
        Some(Box::new(codec_variant(&mut archive, &path, label).await?))
    } else {
        None
    };
    Ok(WheelMetadata { core, variant })
}

/// Read the variant metadata from a wheel archive.
pub async fn read_archive_wheel_variant(
    filename: &WheelFilename,
    path: &Path,
    label: &VariantLabel,
) -> Result<VariantsJsonContent, Error> {
    let file = fs_err::tokio::File::open(path).await.map_err(Error::Io)?;
    if uv_extract::zip_reader_backend() == ZipBackend::ZipCodec {
        let mut archive = uv_extract::open_zip(file).await?;
        let (_, stem) = codec_dist_info(filename, archive.entries())?;
        let path = format!("{stem}.dist-info/variant.json");
        return codec_variant(&mut archive, &path, label).await;
    }
    let mut reader = ZipFileReader::new(BufReader::new(file.compat())).await?;
    let ((), dist_info_stem) = find_archive_dist_info(
        filename,
        reader
            .file()
            .entries()
            .iter()
            .filter_map(|entry| Some(((), entry.filename().as_str().ok()?))),
    )?;
    let path = format!("{dist_info_stem}.dist-info/variant.json");
    read_archive_variant_entry(&mut reader, &path, label).await
}

/// Read and validate the `variant.json` next to the wheel's `METADATA`.
pub async fn read_archive_variant_entry<R: AsyncBufRead + AsyncSeek + Unpin>(
    reader: &mut ZipFileReader<R>,
    path: &str,
    label: &VariantLabel,
) -> Result<VariantsJsonContent, Error> {
    let index = reader
        .file()
        .entries()
        .iter()
        .position(|entry| entry.filename().as_str().ok() == Some(path))
        .ok_or(Error::MissingVariantMetadata)?;
    let mut contents = Vec::new();
    reader
        .reader_with_entry(index)
        .await?
        .read_to_end_checked(&mut contents)
        .await?;
    Ok(VariantsJsonContent::from_wheel(&contents, label)?)
}

/// Find the `.dist-info` directory in an unzipped wheel.
///
/// See: <https://github.com/PyO3/python-pkginfo-rs>
pub fn find_flat_dist_info(
    filename: &WheelFilename,
    path: impl AsRef<Path>,
) -> Result<DistInfoStem<'static>, Error> {
    // Iterate over `path` to find the `.dist-info` directory. It should be at the top-level.
    let Some(dist_info_stem) = fs_err::read_dir(path.as_ref())
        .map_err(Error::Io)?
        .find_map(|entry| {
            let entry = entry.ok()?;
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                let path = entry.path();

                let extension = path.extension()?;
                if extension != "dist-info" {
                    return None;
                }

                let dist_info_stem = path.file_stem()?.to_str()?;
                Some(dist_info_stem.to_string())
            } else {
                None
            }
        })
    else {
        return Err(Error::MissingDistInfo);
    };

    DistInfoStem::new(dist_info_stem, &filename.name)
}

/// Read the wheel `METADATA` metadata from a `.dist-info` directory.
fn read_dist_info_metadata(
    dist_info_stem: &DistInfoStem<'_>,
    wheel: impl AsRef<Path>,
) -> Result<Vec<u8>, Error> {
    let metadata_file = wheel
        .as_ref()
        .join(format!("{dist_info_stem}.dist-info/METADATA"));
    fs_err::read(metadata_file).map_err(Error::Io)
}

/// Read `METADATA` and the embedded `variant.json` in the same pass.
pub async fn read_metadata_async_stream<R: futures::AsyncRead + Unpin>(
    filename: &WheelFilename,
    reader: R,
) -> Result<WheelMetadata, Error> {
    if uv_extract::zip_reader_backend() == ZipBackend::ZipCodec {
        let mut file = fs_err::tokio::File::from_std(fs_err::File::from_parts(
            tempfile::tempfile().map_err(Error::Stage)?,
            std::env::temp_dir(),
        ));
        tokio::io::copy(&mut reader.compat(), &mut file)
            .await
            .map_err(Error::Stage)?;
        tokio::io::AsyncWriteExt::flush(&mut file)
            .await
            .map_err(Error::Stage)?;
        return read_codec_metadata(filename, file).await;
    }
    let reader = futures::io::BufReader::with_capacity(128 * 1024, reader);
    let mut zip = async_zip::base::read::stream::ZipFileReader::new(reader);
    let mut dist_info = None;
    let mut metadata = None;
    let mut pending_variant = filename.variant();
    let mut variant = None;

    while let Some(mut entry) = zip.next_with_entry().await? {
        let path = entry.reader().entry().filename().as_str()?.to_owned();
        let file = if let Some(stem) = dist_info_entry(&path, filename, "METADATA")? {
            Some((stem, None))
        } else if let Some(label) = pending_variant
            && let Some(stem) = dist_info_entry(&path, filename, "variant.json")?
        {
            Some((stem, Some(label)))
        } else {
            None
        };

        if let Some((stem, variant_label)) = file {
            // A variant wheel needs both files from the same directory, in either archive order.
            let dir = dist_info.get_or_insert_with(|| stem.to_string());
            if dir != stem.as_str() {
                return Err(Error::MultipleDistInfo(format!("{dir}, {stem}")));
            }

            let mut reader = entry.reader_mut().compat();
            let mut contents = Vec::new();
            if let Err(err) = reader.read_to_end(&mut contents).await {
                return Err(Error::ReadEntry(path, err));
            }

            // Validate the CRC of any file we unpack
            // (It would be nice if async_zip made it harder to Not do this...)
            let reader = reader.into_inner();
            let computed = reader.compute_hash();
            let expected = reader.entry().crc32();
            if computed != expected {
                let error = Error::BadCrc32 {
                    path,
                    computed,
                    expected,
                };
                // There are some cases where we fail to get a proper CRC.
                // This is probably connected to out-of-line data descriptors
                // which are problematic to access in a streaming context.
                // In those cases the CRC seems to reliably be stubbed inline as 0,
                // so we downgrade this to a (hidden-by-default) warning.
                if expected == 0 {
                    tracing::warn!("presumed missing CRC: {error}");
                } else {
                    return Err(error);
                }
            }

            if let Some(label) = variant_label {
                variant = Some(Box::new(VariantsJsonContent::from_wheel(&contents, label)?));
                pending_variant = None;
            } else {
                metadata = Some(contents);
            }
            if pending_variant.is_none()
                && let Some(metadata) = metadata.take()
            {
                return Ok(WheelMetadata {
                    core: metadata,
                    variant,
                });
            }
        }

        // Close current file to get access to the next one. See docs:
        // https://docs.rs/async_zip/0.0.16/async_zip/base/read/stream/
        (.., zip) = entry.skip().await?;
    }

    if metadata.is_some() {
        Err(Error::MissingVariantMetadata)
    } else {
        Err(Error::MissingDistInfo)
    }
}

/// Read the [`ResolutionMetadata`] from an unzipped wheel.
pub fn read_flat_wheel_metadata(
    filename: &WheelFilename,
    wheel: impl AsRef<Path>,
) -> Result<ResolutionMetadata, Error> {
    let wheel = wheel.as_ref();
    let dist_info_stem = find_flat_dist_info(filename, wheel)?;
    if let Some(label) = filename.variant() {
        let path = wheel.join(format!("{dist_info_stem}.dist-info/variant.json"));
        read_wheel_variant(&path, label)?;
    }
    let metadata = read_dist_info_metadata(&dist_info_stem, wheel)?;
    ResolutionMetadata::parse_metadata(&metadata).map_err(|err| {
        Error::InvalidMetadata(
            format!("{dist_info_stem}.dist-info/METADATA"),
            Box::new(err),
        )
    })
}

/// Read a wheel's `variant.json` and check that it describes the variant named in the filename.
pub fn read_wheel_variant(path: &Path, label: &VariantLabel) -> Result<VariantsJsonContent, Error> {
    let contents = fs_err::read(path).map_err(Error::Io)?;
    Ok(VariantsJsonContent::from_wheel(&contents, label)?)
}

#[cfg(test)]
mod test {
    use std::str::FromStr;

    use test_case::test_case;
    use uv_distribution_filename::WheelFilename;

    use super::{DistInfoStem, dist_info_entry, find_archive_dist_info};

    #[test]
    fn test_dot_in_name() {
        let files = [
            "mastodon/Mastodon.py",
            "mastodon/__init__.py",
            "mastodon/streaming.py",
            "Mastodon.py-1.5.1.dist-info/DESCRIPTION.rst",
            "Mastodon.py-1.5.1.dist-info/metadata.json",
            "Mastodon.py-1.5.1.dist-info/top_level.txt",
            "Mastodon.py-1.5.1.dist-info/WHEEL",
            "Mastodon.py-1.5.1.dist-info/METADATA",
            "Mastodon.py-1.5.1.dist-info/RECORD",
        ];
        let filename = WheelFilename::from_str("Mastodon.py-1.5.1-py2.py3-none-any.whl").unwrap();
        let (_, dist_info_stem) =
            find_archive_dist_info(&filename, files.into_iter().map(|file| (file, file))).unwrap();
        assert_eq!(dist_info_stem.as_str(), "Mastodon.py-1.5.1");
    }

    #[test_case("friendly-bard-1.0"; "hyphenated package")]
    #[test_case("FrIeNdLy-._.-bArD-1.0"; "mixed case and separators")]
    #[test_case("friendly_bard-1.0+local"; "local version")]
    #[test_case("friendly_bard"; "missing version")]
    #[test_case("friendly_bard_extra-2.0"; "extended package name")]
    fn test_dist_info_stem_compatibility(name: &str) {
        let filename = WheelFilename::from_str("friendly_bard-1.0-py3-none-any.whl")
            .expect("valid wheel filename");
        let path = format!("{name}.dist-info/METADATA");
        let ((), archive_name) =
            find_archive_dist_info(&filename, [((), path.as_str())].into_iter())
                .expect("accepted archive directory name");
        let stream_name = dist_info_entry(&path, &filename, "METADATA")
            .expect("accepted streaming directory name")
            .expect("metadata entry");
        let owned_name = DistInfoStem::new(name.to_owned(), &filename.name)
            .expect("accepted owned directory name");

        assert_eq!(archive_name.as_str(), name);
        assert_eq!(stream_name.as_str(), name);
        assert_eq!(owned_name.as_str(), name);
    }

    #[test]
    fn test_dist_info_stem_mismatch() {
        let filename = WheelFilename::from_str("friendly_bard-1.0-py3-none-any.whl")
            .expect("valid wheel filename");
        let name = "other_package-1.0";
        let path = format!("{name}.dist-info/METADATA");
        let expected = "The .dist-info directory `other_package-1.0` does not start with the normalized package name: friendly-bard";

        assert_eq!(
            find_archive_dist_info(&filename, [((), path.as_str())].into_iter())
                .expect_err("mismatched archive directory name")
                .to_string(),
            expected
        );
        assert_eq!(
            dist_info_entry(&path, &filename, "METADATA")
                .expect_err("mismatched streaming directory name")
                .to_string(),
            expected
        );
        assert_eq!(
            DistInfoStem::new(name.to_owned(), &filename.name)
                .expect_err("mismatched owned directory name")
                .to_string(),
            expected
        );

        assert!(
            dist_info_entry("other_package-1.0.dist-info/WHEEL", &filename, "METADATA")
                .expect("non-metadata entry")
                .is_none()
        );
        assert_eq!(
            find_archive_dist_info(
                &filename,
                [
                    ((), path.as_str()),
                    ((), "friendly_bard-1.0.dist-info/METADATA"),
                ]
                .into_iter(),
            )
            .expect_err("multiple metadata directories")
            .to_string(),
            "Multiple .dist-info directories found: other_package-1.0, friendly_bard-1.0"
        );
    }
}
