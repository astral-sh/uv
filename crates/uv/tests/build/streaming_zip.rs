use std::assert_matches;
use std::io::{Seek, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use assert_cmd::prelude::*;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use indoc::indoc;
use tempfile::tempdir;

#[cfg(unix)]
use uv_extract::dirhash::UnzipOutput;
use uv_extract::{Error, stream, unzip_and_hash};

async fn zip_entries(entries: &[(&str, &str, u16)]) -> anyhow::Result<(Vec<u8>, fs_err::File)> {
    let mut writer = ZipFileWriter::new(Vec::new());
    for &(name, data, mode) in entries {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
        writer.write_entry_whole(entry, data.as_bytes()).await?;
    }
    let bytes = writer.close().await?;
    let mut file = fs_err::File::from_parts(tempfile::tempfile()?, "archive.zip");
    file.write_all(&bytes)?;
    file.rewind()?;
    Ok((bytes, file))
}

/// On a case-sensitive filesystem, make both spellings resolve to the same directory.
#[cfg(unix)]
fn aliased_target() -> std::io::Result<tempfile::TempDir> {
    let target = tempdir()?;
    fs_err::create_dir(target.path().join("pkg"))?;
    let alias = target.path().join("PKG");
    if !alias.try_exists()? {
        fs_err::os::unix::fs::symlink("pkg", alias)?;
    }
    Ok(target)
}

#[tokio::test]
async fn reject_duplicate_output_path() -> anyhow::Result<()> {
    let (bytes, file) = zip_entries(&[("data", "foo", 0o644), ("data", "foo", 0o644)]).await?;
    let local = unzip_and_hash(file, tempdir()?.path());
    let streamed = stream::unzip_and_hash(bytes.as_slice(), tempdir()?).await;
    assert_matches!(local, Err(Error::DuplicateOutputPath { .. }));
    assert_matches!(streamed, Err(Error::DuplicateOutputPath { .. }));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unhashed_output_for_aliased_files() -> anyhow::Result<()> {
    let (bytes, file) =
        zip_entries(&[("pkg/data", "foo", 0o644), ("PKG/data", "foo", 0o644)]).await?;
    let local = aliased_target()?;
    let output = unzip_and_hash(file, local.path())?;
    let (streamed, streamed_output) =
        stream::unzip_and_hash(bytes.as_slice(), aliased_target()?).await?;
    assert_matches!(output, UnzipOutput::Unhashed(_));
    assert_matches!(streamed_output, UnzipOutput::Unhashed(_));
    assert_eq!(fs_err::read(local.path().join("pkg/data"))?, b"foo");
    assert_eq!(fs_err::read(streamed.path().join("pkg/data"))?, b"foo");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn preserve_executable_bit_on_aliased_files() -> anyhow::Result<()> {
    let (bytes, file) = zip_entries(&[
        ("pkg/first", "foo", 0o755),
        ("PKG/first", "foo", 0o644),
        ("pkg/last", "bar", 0o644),
        ("PKG/last", "bar", 0o755),
    ])
    .await?;
    let local = aliased_target()?;
    let output = unzip_and_hash(file, local.path())?;
    let (streamed, streamed_output) =
        stream::unzip_and_hash(bytes.as_slice(), aliased_target()?).await?;
    assert_matches!(output, UnzipOutput::Unhashed(_));
    assert_matches!(streamed_output, UnzipOutput::Unhashed(_));
    let executable_bits = |dir: &tempfile::TempDir, path: &str| {
        fs_err::metadata(dir.path().join(path))
            .map(|metadata| metadata.permissions().mode() & 0o111)
    };
    assert_eq!(executable_bits(&local, "pkg/first")?, 0o111);
    assert_eq!(executable_bits(&local, "pkg/last")?, 0o111);
    assert_eq!(executable_bits(&streamed, "pkg/first")?, 0o111);
    assert_eq!(executable_bits(&streamed, "pkg/last")?, 0o111);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reject_aliased_files_with_different_contents() -> anyhow::Result<()> {
    let (bytes, file) =
        zip_entries(&[("pkg/data", "foo", 0o644), ("PKG/data", "bar", 0o644)]).await?;
    let local = unzip_and_hash(file, aliased_target()?.path());
    let streamed = stream::unzip_and_hash(bytes.as_slice(), aliased_target()?).await;
    assert_matches!(local, Err(Error::DuplicateLocalFileHeader { .. }));
    assert_matches!(streamed, Err(Error::DuplicateLocalFileHeader { .. }));
    Ok(())
}

/// Streaming and seekable readers can extract different bytes even when the sizes and CRC32 agree.
#[tokio::test]
async fn reject_conflicting_compression_methods() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let archive = context
        .python_command()
        .arg("-c")
        .arg(indoc! {r#"
            import io
            import sys
            import zipfile

            buffer = io.BytesIO()
            with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
                # This text and its raw DEFLATE encoding have the same length and CRC32.
                archive.writestr("file.txt", b"aaaaaGFENFEGG")
                # Only the central directory, written on close, will say the entry is stored.
                archive.getinfo("file.txt").compress_type = zipfile.ZIP_STORED
            sys.stdout.buffer.write(buffer.getvalue())
        "#})
        .assert()
        .success();

    let bytes = archive.get_output().stdout.as_slice();
    let error = uv_extract::stream::unzip(bytes, tempfile::tempdir()?)
        .await
        .unwrap_err();
    insta::assert_debug_snapshot!(error, @r#"
    ConflictingCompressionMethods {
        path: "file.txt",
        offset: 0,
        local_method: 8,
        central_directory_method: 0,
    }
    "#);

    let path = context.temp_dir.path().join("archive.zip");
    fs_err::write(&path, bytes)?;
    let error =
        uv_extract::unzip(fs_err::File::open(path)?, tempfile::tempdir()?.path()).unwrap_err();
    insta::assert_debug_snapshot!(error, @r#"
    AsyncZip(
        LocalFileHeaderCompressionMismatch,
    )
    "#);
    Ok(())
}

/// A shorter compressed size in the central directory makes seekable readers truncate the entry.
#[tokio::test]
async fn reject_data_descriptor_conflicting_compressed_size() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let archive = context
        .python_command()
        .arg("-c")
        .arg(indoc! {r#"
            import sys
            import zipfile

            # Python 3.12 can treat a Windows pipe as seekable. Expose only write and flush
            # so zipfile always emits a data descriptor.
            class StreamingOutput:
                def write(self, data):
                    return sys.stdout.buffer.write(data)

                def flush(self):
                    sys.stdout.buffer.flush()

            with zipfile.ZipFile(StreamingOutput(), "w", zipfile.ZIP_DEFLATED) as archive:
                archive.writestr("file.txt", b"hello")
                entry = archive.getinfo("file.txt")
                # Bit 3 indicates that zipfile wrote a data descriptor after the compressed data.
                assert entry.flag_bits & 0x08
                # The descriptor already records 7 bytes. Closing the archive writes the directory.
                entry.compress_size = 1
        "#})
        .assert()
        .success();

    let error =
        uv_extract::stream::unzip(archive.get_output().stdout.as_slice(), tempfile::tempdir()?)
            .await
            .unwrap_err();
    insta::assert_debug_snapshot!(error, @r#"
    ConflictingCompressedSizes {
        path: "file.txt",
        offset: 0,
        local_compressed_size: 7,
        central_directory_compressed_size: 1,
    }
    "#);
    Ok(())
}
