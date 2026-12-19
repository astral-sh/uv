use std::assert_matches;
use std::path::Path;
use std::time::Duration;

use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use tokio::io::AsyncReadExt;

use super::{BATCH_SIZE, MIN_DIRECTORIES, unzip};
use crate::Error;

async fn archive() -> anyhow::Result<ZipFileWriter<Vec<u8>>> {
    let mut zip = ZipFileWriter::new(Vec::new());
    for i in 0..MIN_DIRECTORIES {
        let entry = ZipEntryBuilder::new(format!("d{i}/file").into(), Compression::Stored);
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

#[tokio::test]
async fn write_error_interrupts_a_stalled_stream() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let entry = ZipEntryBuilder::new("conflict".into(), Compression::Deflate);
    zip.write_entry_whole(entry, &vec![0; BATCH_SIZE]).await?;
    let (sender, receiver) = tokio::io::duplex(1);
    let target = tempfile::tempdir()?;
    fs_err::write(target.path().join("conflict"), b"original")?;

    // Never send the central directory. Only the worker can detect the conflict.
    let bytes = std::mem::take(zip.inner_mut());
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let extraction = tokio::task::spawn_blocking(move || {
        let reader = bytes.as_slice().chain(receiver);
        pool.install(|| unzip(reader, target.path()).err())
    });
    let result = tokio::time::timeout(Duration::from_secs(10), extraction).await;
    drop(sender);
    assert_matches!(result??, Some(Error::DuplicateOutputPath { path }) if path == Path::new("conflict"));
    Ok(())
}

#[tokio::test]
async fn first_directory_spelling_wins() -> anyhow::Result<()> {
    let mut zip = archive().await?;
    let small = ZipEntryBuilder::new("demo.dist-info/METADATA".into(), Compression::Stored);
    zip.write_entry_whole(small, b"Name: demo").await?;
    let large = ZipEntryBuilder::new("demo.DIST-INFO/license".into(), Compression::Deflate);
    zip.write_entry_whole(large, &vec![0; BATCH_SIZE + 1])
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
