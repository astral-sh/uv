#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use futures::AsyncWriteExt;

use super::unzip_and_hash;
use crate::Error;

/// Both entries initially share an inode. Only the executable entry should be
/// detached when its permissions arrive in the central directory.
#[cfg(unix)]
#[tokio::test]
async fn detach_executable_before_chmod() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    for (name, mode) in [("pkg/data", 0o644), ("pkg/script", 0o755)] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
        writer.write_entry_whole(entry, b"shared").await?;
    }
    let bytes = writer.close().await?;
    let (source, files, original) =
        unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, None).await?;
    let data = files
        .iter()
        .find(|file| file.path() == Path::new("pkg/data"))
        .expect("missing data file");
    let digest = data.object_digest_hex();
    let object = source.path().join(data.path());
    let links = Arc::new(AtomicUsize::new(0));
    let (target, files, tree) = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, {
        let object = object.clone();
        let links = Arc::clone(&links);
        Some(Box::new(move |file| {
            assert!(!file.is_executable());
            assert_eq!(file.object_digest_hex(), digest);

            links.fetch_add(1, Ordering::Relaxed);
            Some(object.clone())
        }))
    })
    .await?;

    assert_eq!(links.load(Ordering::Relaxed), 2);
    assert_eq!(tree.hash(), original.hash());
    let cached = fs_err::metadata(&object)?;
    assert_eq!(cached.mode() & 0o111, 0);
    assert_eq!(files.len(), 2);
    for file in files {
        let executable = file.path() == Path::new("pkg/script");
        let path = target.path().join(file.path());
        let metadata = fs_err::metadata(&path)?;
        assert_eq!(file.is_executable(), executable);
        assert_eq!(file.is_linked(), !executable);
        assert_eq!(metadata.ino() == cached.ino(), !executable);
        assert_eq!(metadata.mode() & 0o111, if executable { 0o111 } else { 0 });
        assert_eq!(fs_err::read(path)?, b"shared");
    }
    Ok(())
}

/// A data descriptor supplies the size after the compressed payload.
#[tokio::test]
async fn data_descriptor_bypasses_lookup() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let entry = ZipEntryBuilder::new("pkg/file".into(), Compression::Deflate);
    let mut file = writer.write_entry_stream(entry).await?;
    file.write_all(b"payload").await?;
    file.close().await?;
    let bytes = writer.close().await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (target, files, _) = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, {
        let calls = Arc::clone(&calls);
        Some(Box::new(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            None
        }))
    })
    .await?;
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(files.len(), 1);
    assert!(!files[0].is_linked());
    assert_eq!(fs_err::read(target.path().join("pkg/file"))?, b"payload");
    Ok(())
}

#[tokio::test]
async fn validate_crc_before_linking() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let entry = ZipEntryBuilder::new("pkg/file".into(), Compression::Stored);
    writer.write_entry_whole(entry, b"payload").await?;
    let mut bytes = writer.close().await?;
    let start = bytes
        .windows(7)
        .position(|w| w == b"payload")
        .expect("missing stored payload");
    bytes[start] ^= 1;

    let result = unzip_and_hash(
        bytes.as_slice(),
        tempfile::tempdir()?,
        Some(Box::new(|_| {
            panic!("attempted to link an entry with an invalid CRC")
        })),
    )
    .await;
    assert!(matches!(result, Err(Error::BadCrc32 { .. })));
    Ok(())
}

/// A stream name can alias a different path on disk. Detach all earlier
/// cache hits, including files whose names don't match the apparent base.
#[tokio::test]
async fn late_stream_detaches_links() -> anyhow::Result<()> {
    // Some filesystems reject colons. Check before extraction so an error
    // from the worker or the link callback always fails the test.
    let probe = tempfile::tempdir()?;
    fs_err::write(probe.path().join("file"), b"payload")?;
    if fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(probe.path().join("file:side"))
        .is_err()
    {
        return Ok(());
    }

    let mut writer = ZipFileWriter::new(Vec::new());
    for name in ["pkg/file", "pkg/other"] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        writer.write_entry_whole(entry, b"payload").await?;
    }
    for i in 0..super::batch::MIN_DIRECTORIES {
        let entry = ZipEntryBuilder::new(format!("dir{i}/").into(), Compression::Stored);
        writer.write_entry_whole(entry, b"").await?;
    }
    for name in [
        "pkg/pending",
        "pkg/pending:side",
        "pkg/file:side",
        "pkg/last",
    ] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        writer.write_entry_whole(entry, b"payload").await?;
    }
    let bytes = writer.close().await?;
    let cache = tempfile::tempdir()?;
    let object = cache.path().join("object");
    fs_err::write(&object, b"payload")?;
    let links = Arc::new(AtomicUsize::new(0));
    let result = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, {
        let links = Arc::clone(&links);
        let object = object.clone();
        Some(Box::new(move |file| {
            // A single worker also writes the pending entry immediately.
            if file.path() != Path::new("pkg/pending") {
                let index = links.fetch_add(1, Ordering::Relaxed);
                assert_eq!(file.path(), Path::new(["pkg/file", "pkg/other"][index]));
            }
            Some(object.clone())
        }))
    })
    .await;
    assert_eq!(links.load(Ordering::Relaxed), 2);
    assert!(fs_err::File::open(cache.path().join("object:side")).is_err());
    let (dir, files, _) = result?;
    assert!(files.iter().all(|file| !file.is_linked()));
    for name in ["pkg/file", "pkg/other", "pkg/pending"] {
        let path = dir.path().join(name);
        assert_eq!(fs_err::read(&path)?, b"payload");
        fs_err::write(path, b"private")?;
        assert_eq!(fs_err::read(&object)?, b"payload");
    }
    Ok(())
}

/// A descriptor forces a direct write. Even when the bytes match, the
/// executable alias must not be allowed to change the cached file's mode.
#[tokio::test]
async fn reject_alias_of_linked_file() -> anyhow::Result<()> {
    let cache = tempfile::tempdir()?;
    let object = cache.path().join("object");
    fs_err::write(&object, b"payload")?;
    let target = tempfile::tempdir()?;
    if !cache.path().join("OBJECT").try_exists()? {
        // Simulate the alias on a case-sensitive filesystem.
        fs_err::create_dir(target.path().join("pkg"))?;
        fs_err::hard_link(&object, target.path().join("pkg/NAME"))?;
    }

    let mut writer = ZipFileWriter::new(Vec::new());
    let entry = ZipEntryBuilder::new("pkg/name".into(), Compression::Stored);
    writer.write_entry_whole(entry, b"payload").await?;
    let entry =
        ZipEntryBuilder::new("pkg/NAME".into(), Compression::Deflate).unix_permissions(0o755);
    let mut alias = writer.write_entry_stream(entry).await?;
    alias.write_all(b"payload").await?;
    alias.close().await?;
    let bytes = writer.close().await?;
    let result = unzip_and_hash(bytes.as_slice(), target, {
        let object = object.clone();
        Some(Box::new(move |file| {
            assert_eq!(file.path(), Path::new("pkg/name"));
            Some(object.clone())
        }))
    })
    .await;
    assert!(
        matches!(result, Err(Error::DuplicateOutputPath { path }) if path == Path::new("pkg/NAME"))
    );
    #[cfg(unix)]
    assert_eq!(fs_err::metadata(&object)?.mode() & 0o111, 0);
    assert_eq!(fs_err::read(object)?, b"payload");
    Ok(())
}

/// Bytes that disagree with the ZIP must never be republished under the executable key.
#[tokio::test]
async fn reject_mismatched_object_before_detaching() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let entry =
        ZipEntryBuilder::new("pkg/script".into(), Compression::Stored).unix_permissions(0o755);
    writer.write_entry_whole(entry, b"original").await?;
    let bytes = writer.close().await?;

    let cache = tempfile::tempdir()?;
    let object = cache.path().join("object");
    fs_err::write(&object, b"modified")?;
    let source = object.clone();
    let result = unzip_and_hash(
        bytes.as_slice(),
        tempfile::tempdir()?,
        Some(Box::new(move |_| Some(source.clone()))),
    )
    .await;
    assert!(
        matches!(result, Err(Error::CachedFileMismatch { path }) if path == Path::new("pkg/script"))
    );
    assert_eq!(fs_err::read(&object)?, b"modified");
    #[cfg(unix)]
    assert_eq!(fs_err::metadata(&object)?.mode() & 0o111, 0);
    Ok(())
}

/// Remove the tentative link before the central directory marks it executable.
/// The failed read while detaching must still be identifiable as a cache error.
#[tokio::test]
async fn missing_tentative_link_is_a_cache_error() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let entry =
        ZipEntryBuilder::new("pkg/script".into(), Compression::Stored).unix_permissions(0o755);
    writer.write_entry_whole(entry, b"payload").await?;
    let entry = ZipEntryBuilder::new("pkg/next".into(), Compression::Stored);
    writer.write_entry_whole(entry, b"next").await?;
    let bytes = writer.close().await?;

    let cache = tempfile::tempdir()?;
    let object = cache.path().join("object");
    fs_err::write(&object, b"payload")?;
    let target = tempfile::tempdir()?;
    let link = target.path().join("pkg/script");
    let result = unzip_and_hash(bytes.as_slice(), target, {
        let object = object.clone();
        Some(Box::new(move |file| {
            if file.path() == Path::new("pkg/script") {
                return Some(object.clone());
            }
            fs_err::remove_file(&link).expect("remove tentative link");
            None
        }))
    })
    .await;
    assert!(
        matches!(result, Err(Error::CachedFileDetach(err)) if err.kind() == std::io::ErrorKind::NotFound)
    );
    assert_eq!(fs_err::read(object)?, b"payload");
    Ok(())
}

/// A central name that differs from the local spelling still needs validation.
#[tokio::test]
async fn validate_central_name() -> anyhow::Result<()> {
    let name = "pkg/./a";
    let mut writer = ZipFileWriter::new(Vec::new());
    let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
    writer.write_entry_whole(entry, b"payload").await?;
    let mut bytes = writer.close().await?;
    let offset = bytes
        .windows(name.len())
        .rposition(|window| window == name.as_bytes())
        .expect("missing central filename");

    bytes[offset..offset + name.len()].copy_from_slice(b"pkg///a");
    let (dir, _, _) = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, None).await?;
    assert_eq!(fs_err::read(dir.path().join("pkg/a"))?, b"payload");

    bytes[offset..offset + name.len()].copy_from_slice(b"pkg/./b");
    let result = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, None).await;
    assert!(matches!(result, Err(Error::ConflictingPaths { .. })));

    bytes[offset..offset + name.len()].copy_from_slice(b"../file");
    let result = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, None).await;
    assert!(matches!(
        result,
        Err(Error::MissingCentralDirectoryEntry { .. })
    ));
    Ok(())
}

/// A large entry creates one of the directories that also receives a pending
/// small entry. The central directory still decides which links to detach.
#[tokio::test]
async fn stream_many_directories() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    for i in 0..super::batch::MIN_DIRECTORIES {
        let name = format!("dir{i}/");
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        writer.write_entry_whole(entry, b"").await?;
    }
    let large = vec![42; crate::dirhash::HASH_BUFFER_SIZE];
    for (name, bytes, mode) in [
        ("pkg/a/shared", b"shared".as_slice(), 0o644),
        ("pkg/a/large", large.as_slice(), 0o644),
        ("pkg/b/script", b"shared".as_slice(), 0o755),
    ] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
        writer.write_entry_whole(entry, bytes).await?;
    }
    let bytes = writer.close().await?;
    let (source, _, original) =
        unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, None).await?;
    let object = source.path().join("pkg/a/shared");
    let (target, files, tree) = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, {
        let object = object.clone();
        Some(Box::new(move |_| Some(object.clone())))
    })
    .await?;
    assert_eq!(original.hash(), tree.hash());
    assert_eq!(files.len(), 3);
    for file in files {
        assert_eq!(file.is_linked(), file.path() == Path::new("pkg/a/shared"));
        assert_eq!(
            fs_err::read(source.path().join(file.path()))?,
            fs_err::read(target.path().join(file.path()))?
        );
    }
    #[cfg(unix)]
    assert_eq!(fs_err::metadata(object)?.mode() & 0o111, 0);
    Ok(())
}

/// Fill the first batch by size and the next by file count. Every entry,
/// including the one left over at EOF, must retain its own bytes.
#[tokio::test]
async fn reuse_batch_buffer() -> anyhow::Result<()> {
    let size = crate::dirhash::HASH_BUFFER_SIZE - 1;
    let first_buffered = super::batch::MIN_DIRECTORIES;
    let overflow = first_buffered + super::batch::MAX_BYTES / size;
    let mut writer = ZipFileWriter::new(Vec::new());
    let mut expected = Vec::new();
    for i in 0..=overflow + super::batch::MAX_FILES {
        let path = format!("pkg/dir{i}/file");
        let mut data = i.to_string().into_bytes();
        if (first_buffered..=overflow).contains(&i) {
            data.resize(size, b'.');
        }
        let entry = ZipEntryBuilder::new(path.clone().into(), Compression::Stored);
        writer.write_entry_whole(entry, &data).await?;
        expected.push((path, data));
    }
    let bytes = writer.close().await?;
    let (target, files, _) = unzip_and_hash(bytes.as_slice(), tempfile::tempdir()?, None).await?;
    assert_eq!(files.len(), expected.len());
    for (path, data) in expected {
        assert_eq!(fs_err::read(target.path().join(&path))?, data, "{path}");
    }
    Ok(())
}

/// Without hashing, identical duplicate entries still have to agree on permissions.
#[cfg(unix)]
#[tokio::test]
async fn reject_conflicting_modes_without_hashing() -> anyhow::Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    for mode in [0o644, 0o755] {
        let entry =
            ZipEntryBuilder::new("pkg/file".into(), Compression::Stored).unix_permissions(mode);
        writer.write_entry_whole(entry, b"payload").await?;
    }
    let bytes = writer.close().await?;
    let result = super::unzip(bytes.as_slice(), tempfile::tempdir()?).await;
    assert!(
        matches!(result, Err(Error::DuplicateExecutableFileHeader { path }) if path == Path::new("pkg/file"))
    );
    Ok(())
}
