use assert_cmd::prelude::*;
use indoc::indoc;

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

/// The reported tree must describe the files on disk when buffered writes and
/// direct writes populate the same directories.
#[tokio::test]
async fn streamed_tree_matches_written_files() -> anyhow::Result<()> {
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
                for i in range(320):
                    # Visit enough directories to start queuing writes. Then populate
                    # a few new directories from several batches and a direct write.
                    parent = str(i) if i < 128 else f"shared/{i % 5}"
                    # Four full-sized files plus the preceding short files
                    # make one entry spill into the next batch.
                    size = 128 * 1024 if 175 <= i < 179 else i
                    if i == 181:
                        size = 128 * 1024 + 1
                    if i == 182:
                        size = 0
                    name = f"pkg/{parent}/{i}"
                    if i == 319:
                        name = zipfile.ZipInfo(name)
                        name.create_system = 3
                        name.external_attr = 0o100755 << 16
                    archive.writestr(name, bytes([i % 256]) * size)
            sys.stdout.buffer.write(buffer.getvalue())
        "#})
        .assert()
        .success();

    let (target, files, tree) = uv_extract::stream::unzip_and_hash(
        archive.get_output().stdout.as_slice(),
        tempfile::tempdir()?,
    )
    .await?;
    assert_eq!(files.len(), 320);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs_err::metadata(target.path().join("pkg/shared/4/319"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }
    assert_eq!(
        tree.hash(),
        uv_extract::dirhash::dirhash_path(target.path())?
    );
    Ok(())
}
