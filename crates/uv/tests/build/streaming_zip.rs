use std::assert_matches;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use assert_cmd::prelude::*;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use indoc::indoc;
use tempfile::tempdir;

#[cfg(unix)]
use uv_extract::dirhash::{UnhashedFile, UnzipOutput};
use uv_extract::{Error, stream};

async fn zip_entries(entries: &[(&str, &str, u16)]) -> anyhow::Result<Vec<u8>> {
    let mut writer = ZipFileWriter::new(Vec::new());
    for &(name, data, mode) in entries {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
        writer.write_entry_whole(entry, data.as_bytes()).await?;
    }
    Ok(writer.close().await?)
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

/// A collision during plain extraction must not enable the stricter wheel path checks.
#[tokio::test]
async fn allow_identical_entries_without_hashing() -> anyhow::Result<()> {
    let bytes = zip_entries(&[
        ("first", "foo", 0o644),
        ("first", "foo", 0o644),
        ("second", "bar", 0o644),
        ("second", "bar", 0o644),
    ])
    .await?;
    let (target, files) = stream::unzip(bytes.as_slice(), tempdir()?).await?;
    assert_eq!(files.len(), 4);
    assert_eq!(fs_err::read(target.path().join("second"))?, b"bar");
    Ok(())
}

#[tokio::test]
async fn reject_duplicate_output_path() -> anyhow::Result<()> {
    let bytes = zip_entries(&[("data", "foo", 0o644), ("data", "foo", 0o644)]).await?;
    let result = stream::unzip_and_hash(bytes.as_slice(), tempdir()?).await;
    assert_matches!(result, Err(Error::DuplicateOutputPath { .. }));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reject_duplicate_output_path_after_alias() -> anyhow::Result<()> {
    let bytes = zip_entries(&[
        ("pkg/data", "foo", 0o644),
        ("PKG/data", "foo", 0o644),
        ("pkg/data", "foo", 0o644),
    ])
    .await?;
    let result = stream::unzip_and_hash(bytes.as_slice(), aliased_target()?).await;
    assert_matches!(result, Err(Error::DuplicateOutputPath { .. }));
    Ok(())
}

/// Both spellings refer to one file, so its executable bit can disagree with either entry.
#[cfg(unix)]
#[tokio::test]
async fn skip_hashes_for_aliased_files() -> anyhow::Result<()> {
    let entries = [
        ("before", "a", 0o644),
        ("pkg/first", "foo", 0o755),
        ("PKG/first", "foo", 0o644),
        ("pkg/last", "bar", 0o644),
        ("PKG/last", "bar", 0o755),
        ("after", "b", 0o644),
    ];
    let bytes = zip_entries(&entries).await?;
    let (target, output) = stream::unzip_and_hash(bytes.as_slice(), aliased_target()?).await?;
    let UnzipOutput::Unhashed(files) = output else {
        anyhow::bail!("expected an unhashed archive for aliased files");
    };
    // RECORD validation needs every path, including entries read before the collision.
    let paths = files.iter().map(UnhashedFile::path).collect::<Vec<_>>();
    assert_eq!(paths, entries.map(|(path, _, _)| path));
    let first = fs_err::metadata(target.path().join("pkg/first"))?;
    let last = fs_err::metadata(target.path().join("pkg/last"))?;
    assert_eq!(first.permissions().mode() & 0o111, 0o111);
    assert_eq!(last.permissions().mode() & 0o111, 0o111);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reject_aliased_files_with_different_contents() -> anyhow::Result<()> {
    let bytes = zip_entries(&[("pkg/data", "foo", 0o644), ("PKG/data", "bar", 0o644)]).await?;
    let result = stream::unzip_and_hash(bytes.as_slice(), aliased_target()?).await;
    assert_matches!(result, Err(Error::DuplicateLocalFileHeader { .. }));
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
