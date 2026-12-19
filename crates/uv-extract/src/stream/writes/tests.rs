use std::assert_matches;
use std::path::Path;
use std::time::Duration;

use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::{BATCH_SIZE, MAX_FILE_SIZE, MIN_DIRECTORIES};
use crate::Error;
use crate::dirhash::{DirhashError, UnzipOutput};

/// Exercise the writer even when the temp directory is on an unknown filesystem.
fn unzip(reader: impl AsyncRead + Unpin, target: &Path) -> Result<UnzipOutput, Error> {
    super::unzip_with_support(reader, target, Some(true))
}

async fn archive() -> anyhow::Result<ZipFileWriter<Vec<u8>>> {
    let mut zip = ZipFileWriter::new(Vec::new());
    for i in 0..MIN_DIRECTORIES {
        let entry = ZipEntryBuilder::new(format!("d{i}/").into(), Compression::Stored);
        zip.write_entry_whole(entry, b"").await?;
    }
    Ok(zip)
}

#[tokio::test]
async fn reject_understated_size() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let offset = zip.inner_mut().len();
    let entry = ZipEntryBuilder::new("short".into(), Compression::Deflate);
    zip.write_entry_whole(entry, b"abc").await?;
    let mut bytes = zip.close().await?;
    // Advertise two uncompressed bytes in the local file header.
    bytes[offset + 22..offset + 26].copy_from_slice(&2u32.to_le_bytes());

    let target = tempfile::tempdir()?;
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let error = pool.install(|| unzip(bytes.as_slice(), target.path()).err());
    assert_matches!(error, Some(Error::UncompressedSizeExceeded { path, expected: 2 }) if path == Path::new("short"));
    Ok(())
}

/// Stop between entries without sending the central directory. The only
/// way extraction can finish is to detect the conflict before EOF.
async fn stalled_error(
    mut zip: ZipFileWriter<Vec<u8>>,
    target: tempfile::TempDir,
) -> anyhow::Result<Error> {
    let (sender, receiver) = tokio::io::duplex(1);
    let bytes = std::mem::take(zip.inner_mut());
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let extraction = tokio::task::spawn_blocking(move || {
        let reader = bytes.as_slice().chain(receiver);
        pool.install(|| unzip(reader, target.path()).err())
    });
    let result = tokio::time::timeout(Duration::from_secs(10), extraction).await;
    drop(sender);
    Ok(result??.expect("a conflicting file must interrupt extraction"))
}

#[tokio::test]
async fn write_error_interrupts_a_stalled_stream() -> anyhow::Result<()> {
    // Either the byte limit or the file count must submit the batch.
    for (size, count) in [
        (MAX_FILE_SIZE, BATCH_SIZE / MAX_FILE_SIZE),
        (0, super::MAX_FILES),
    ] {
        let mut zip = archive().await?;
        let entry = ZipEntryBuilder::new("conflict".into(), Compression::Deflate);
        let bytes = vec![0; size];
        zip.write_entry_whole(entry, &bytes).await?;
        // Fill the batch without sending the central directory.
        for i in 1..count {
            let entry = ZipEntryBuilder::new(format!("filler{i}").into(), Compression::Deflate);
            zip.write_entry_whole(entry, &bytes).await?;
        }
        let target = tempfile::tempdir()?;
        fs_err::write(target.path().join("conflict"), b"original")?;

        // The reader occupies the only worker, so the single full batch cannot
        // run until after the next header has failed and the scope joins.
        let bytes = zip.inner_mut().as_slice();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build()?;
        let incomplete = tempfile::tempdir()?;
        fs_err::write(incomplete.path().join("conflict"), b"original")?;
        let err = pool.install(|| unzip(bytes.chain(&b"PK\x03\x04"[..]), incomplete.path()).err());
        assert_matches!(err, Some(Error::DuplicateOutputPath { path }) if path == Path::new("conflict"));

        let err = stalled_error(zip, target).await?;
        assert_matches!(err, Error::DuplicateOutputPath { path } if path == Path::new("conflict"));
    }
    Ok(())
}

/// An unsupported header normally causes a download to disk. It must not
/// hide an earlier conflict in a batch that wasn't large enough to submit.
#[tokio::test]
async fn partial_batch_error_prevents_retry() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let small = ZipEntryBuilder::new("conflict".into(), Compression::Stored);
    zip.write_entry_whole(small, b"x").await?;
    let offset = zip.inner_mut().len();
    let unsupported = ZipEntryBuilder::new("unsupported".into(), Compression::Stored);
    zip.write_entry_whole(unsupported, b"x").await?;
    let mut bytes = zip.close().await?;
    // The streaming reader cannot delimit an uncompressed entry with a data descriptor.
    bytes[offset + 6] |= 0x08;

    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let clean = tempfile::tempdir()?;
    let error = pool.install(|| unzip(bytes.as_slice(), clean.path()).err());
    assert_matches!(error, Some(err) if err.is_http_streaming_unsupported());

    let target = tempfile::tempdir()?;
    fs_err::write(target.path().join("conflict"), b"original")?;
    let error = pool.install(|| unzip(bytes.as_slice(), target.path()).err());
    assert_matches!(error, Some(Error::DuplicateOutputPath { path }) if path == Path::new("conflict"));
    Ok(())
}

/// Deliver one complete entry and part of the next, then fail the HTTP body.
async fn interrupted_download(target: tempfile::TempDir) -> anyhow::Result<Error> {
    use futures::TryStreamExt;
    use tokio_util::compat::FuturesAsyncReadCompatExt;

    let mut zip = archive().await?;
    for name in ["complete", "partial"] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        zip.write_entry_whole(entry, b"ab").await?;
    }
    zip.inner_mut().pop();
    let ending = std::io::Error::from(std::io::ErrorKind::TimedOut);
    let body = futures::stream::iter([Ok(zip.inner_mut().as_slice()), Err(ending)])
        .into_async_read()
        .compat();
    Ok(crate::stream::unzip_and_hash(body, target)
        .await
        .unwrap_err())
}

#[tokio::test]
async fn failed_download_preserves_a_local_conflict() -> anyhow::Result<()> {
    let target = tempfile::tempdir()?;
    fs_err::write(target.path().join("complete"), b"original")?;
    let error = interrupted_download(target).await?;
    assert_matches!(error, Error::DuplicateOutputPath { path } if path == Path::new("complete"));
    Ok(())
}

#[tokio::test]
async fn interrupted_buffered_entry_preserves_a_local_conflict() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let entry = ZipEntryBuilder::new("partial".into(), Compression::Stored);
    zip.write_entry_whole(entry, b"ab").await?;
    let bytes = zip.inner_mut();
    bytes.pop();
    let target = tempfile::tempdir()?;
    fs_err::write(target.path().join("partial"), b"original")?;
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let error = pool.install(|| unzip(bytes.as_slice(), target.path()).err());
    assert_matches!(error, Some(Error::DuplicateOutputPath { path }) if path == Path::new("partial"));
    assert_eq!(fs_err::read(target.path().join("partial"))?, b"original");
    Ok(())
}

#[tokio::test]
async fn distinguish_download_and_write_errors() -> anyhow::Result<()> {
    let error = interrupted_download(tempfile::tempdir()?).await?;
    assert_matches!(error, Error::Io(err) if err.kind() == std::io::ErrorKind::TimedOut);

    // A broken output must not be mistaken for a failed download.
    // One byte bypasses the first buffer and only reaches the second on flush.
    for capacity in [0, 2] {
        let (writer, receiver) = tokio::io::duplex(1);
        drop(receiver);
        let mut writer = tokio::io::BufWriter::with_capacity(capacity, writer);
        let mut buffer = Vec::new();
        let errors = [
            crate::dirhash::copy_with_buffer(&b"x"[..], &mut writer, &mut buffer)
                .await
                .unwrap_err(),
            crate::dirhash::blake3_copy_with_buffer(&b"x"[..], &mut writer, &mut buffer)
                .await
                .unwrap_err(),
        ];
        for err in errors {
            let err = err.into_extract_error(Path::new("output"));
            assert!(!err.is_http_streaming_failed());
            assert_matches!(err, Error::WriteEntry { path, source } if path == Path::new("output") && source.kind() == std::io::ErrorKind::BrokenPipe);
        }
    }
    Ok(())
}

/// A partial batch with a conflict followed by an entry too large to buffer.
async fn conflict_before(
    name: &str,
) -> anyhow::Result<(ZipFileWriter<Vec<u8>>, tempfile::TempDir)> {
    let mut zip = archive().await?;
    let small = ZipEntryBuilder::new("conflict".into(), Compression::Stored);
    zip.write_entry_whole(small, b"x").await?;
    let large = ZipEntryBuilder::new(name.into(), Compression::Stored);
    zip.write_entry_whole(large, &vec![0; MAX_FILE_SIZE + 1])
        .await?;
    let target = tempfile::tempdir()?;
    fs_err::write(target.path().join("conflict"), b"original")?;
    Ok((zip, target))
}

#[tokio::test]
async fn flush_before_ready_direct_write() -> anyhow::Result<()> {
    let (zip, target) = conflict_before("large").await?;
    let bytes = zip.close().await?;
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let err = pool.install(|| unzip(bytes.as_slice(), target.path()).err());
    assert_matches!(err, Some(Error::DuplicateOutputPath { path }) if path == Path::new("conflict"));
    assert!(!target.path().join("large").try_exists()?);
    Ok(())
}

#[tokio::test]
async fn flush_before_stalled_non_file_entries() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let entry = ZipEntryBuilder::new("conflict".into(), Compression::Stored);
    zip.write_entry_whole(entry, b"x").await?;
    let directory = ZipEntryBuilder::new("explicit/".into(), Compression::Stored);
    zip.write_entry_whole(directory, b"").await?;
    let target = tempfile::tempdir()?;
    fs_err::write(target.path().join("conflict"), b"original")?;
    let err = stalled_error(zip, target).await?;
    assert_matches!(err, Error::DuplicateOutputPath { path } if path == Path::new("conflict"));

    let (mut zip, target) = conflict_before("../ignored").await?;
    let bytes = zip.inner_mut();
    bytes.truncate(bytes.len() - MAX_FILE_SIZE);
    let err = stalled_error(zip, target).await?;
    assert_matches!(err, Error::DuplicateOutputPath { path } if path == Path::new("conflict"));
    Ok(())
}

/// Even a one-byte file must fail if an earlier entry created its path
/// implicitly, before another header arrives to fill a batch.
#[tokio::test]
async fn implicit_directory_conflict_interrupts_a_stalled_stream() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let nested = ZipEntryBuilder::new("parent/child/file".into(), Compression::Stored);
    zip.write_entry_whole(nested, b"").await?;
    let conflict = ZipEntryBuilder::new("parent".into(), Compression::Stored);
    zip.write_entry_whole(conflict, b"x").await?;

    let err = stalled_error(zip, tempfile::tempdir()?).await?;
    assert_matches!(err, Error::DirectoryHash(DirhashError::FileDirectoryConflict { path }) if path == Path::new("parent"));
    Ok(())
}

#[tokio::test]
async fn first_directory_spelling_wins() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let small = ZipEntryBuilder::new("demo.dist-info/METADATA".into(), Compression::Stored);
    zip.write_entry_whole(small, b"Name: demo").await?;
    // An explicit directory can follow a file that created it implicitly.
    let directory = ZipEntryBuilder::new("demo.dist-info/".into(), Compression::Stored);
    zip.write_entry_whole(directory, b"").await?;
    let large = ZipEntryBuilder::new("demo.DIST-INFO/license".into(), Compression::Deflate);
    zip.write_entry_whole(large, &vec![0; MAX_FILE_SIZE + 1])
        .await?;
    let bytes = zip.close().await?;
    let target = tempfile::tempdir()?;
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    pool.install(|| unzip(bytes.as_slice(), target.path()))?;

    // Check the spelling on disk. Both paths resolve on a case-insensitive volume.
    assert!(
        fs_err::read_dir(target.path())?
            .any(|entry| entry.is_ok_and(|entry| entry.file_name() == "demo.dist-info"))
    );
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_creates_files_in_zip_order() -> anyhow::Result<()> {
    // When 8.3 names are enabled the directory must get the second short
    // name. Otherwise LONGFI~2 simply denotes another directory.
    let mut zip = archive().await?;
    for path in ["LongFileAlpha", "LongFileBeta/file", "LONGFI~2/child"] {
        let entry = ZipEntryBuilder::new(path.into(), Compression::Stored);
        zip.write_entry_whole(entry, path.as_bytes()).await?;
    }
    let bytes = zip.close().await?;
    let (target, _, _) =
        crate::stream::unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?).await?;
    // Probe the same volume in a fresh directory, independent of extraction order.
    let probe = tempfile::tempdir_in(target.path())?;
    fs_err::write(probe.path().join("LongFileAlpha"), b"")?;
    fs_err::create_dir(probe.path().join("LongFileBeta"))?;
    if probe.path().join("LONGFI~2").is_dir() {
        assert_eq!(
            fs_err::read(target.path().join("LongFileBeta/child"))?,
            b"LONGFI~2/child"
        );
    }
    assert_eq!(
        fs_err::read(target.path().join("LONGFI~2/child"))?,
        b"LONGFI~2/child"
    );
    Ok(())
}

/// A file waiting in a partial batch must not become another entry's parent.
#[tokio::test]
async fn buffered_file_cannot_be_a_directory() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let parent = ZipEntryBuilder::new("parent".into(), Compression::Stored);
    zip.write_entry_whole(parent, b"x").await?;
    let nested = ZipEntryBuilder::new("parent/child/file".into(), Compression::Stored);
    zip.write_entry_whole(nested, b"x").await?;

    let err = stalled_error(zip, tempfile::tempdir()?).await?;
    assert_matches!(err, Error::DirectoryHash(DirhashError::FileDirectoryConflict { path }) if path == Path::new("parent"));
    Ok(())
}
