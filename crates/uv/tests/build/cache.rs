use std::fmt::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use assert_cmd::prelude::*;
use assert_fs::prelude::*;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use futures::executor::block_on;
use indoc::{formatdoc, indoc};
use insta::assert_snapshot;
use predicates::prelude::predicate;
use sha2::{Digest, Sha256};

use uv_cache::CacheBucket;
#[cfg(unix)]
use uv_fs::create_symlink;
use uv_install_wheel::ArchiveFileMetadata;
use uv_static::EnvVars;
use uv_test::archive::generate_source_archive;
use uv_test::package_server::PackageServer;
use uv_test::packse::WheelBuilder;
use uv_test::{TestContext, apply_filters, get_bin, uv_snapshot};

/// A custom cache directory must configure commands and snapshot filters together.
#[test]
fn cache_dir_uses_configured_test_context_path() {
    let context = uv_test::test_context!("3.12").with_cache_dir("project/cache");

    assert_eq!(
        context.cache_dir.path(),
        context.temp_dir.child("project").child("cache").path()
    );

    uv_snapshot!(context.filters(), context.command().arg("cache").arg("dir"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [CACHE_DIR]/
    ");
}

/// Invalid cache keys in a local dependency must fail instead of falling back to the default keys.
#[test]
fn cache_key_git_sequence() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let project = context.temp_dir.child("project");
    project.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"

        [tool.uv]
        cache-keys = [{ git = [true, false] }]
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install().arg("./project").arg("--offline"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `project @ file://[TEMP_DIR]/project`
      cause: Failed to parse cache keys in `project/pyproject.toml`
      cause: TOML parse error at line 6, column 23
               |
             6 | cache-keys = [{ git = [true, false] }]
               |                       ^^^^^^^^^^^^^
             invalid type: sequence, expected a boolean or a Git cache key table
    ");

    Ok(())
}

/// When the active cache directory is inside an explicit build source, we should warn and continue
/// the build.
#[test]
fn build_warns_cache_inside_source() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_cache_dir("project/.uv-cache");
    let project = context.temp_dir.child("project");

    project.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.5.15,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    project.child("src/project/__init__.py").touch()?;

    uv_snapshot!(context.filters(), context.build().arg("--sdist").arg("project"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The cache directory `project/.uv-cache` is inside the build source directory `project` and may be included in distributions
    Building source distribution...
    Successfully built project/dist/project-0.1.0.tar.gz
    ");

    project
        .child("dist/project-0.1.0.tar.gz")
        .assert(predicate::path::is_file());

    Ok(())
}

/// When the canonical cache directory is inside an explicit build source, we should warn even if
/// the configured cache path itself is outside the source.
#[test]
#[cfg(unix)]
fn build_warns_symlinked_cache_inside_source() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let project = context.temp_dir.child("project");

    project.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.5.15,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    project.child("src/project/__init__.py").touch()?;

    let cache_dir = project.child(".uv-cache");
    cache_dir.create_dir_all()?;
    let cache_link = context.temp_dir.child("cache-link");
    create_symlink(cache_dir.path(), cache_link.path())?;

    let mut command = Command::new(get_bin!());
    command
        .arg("build")
        .arg("--sdist")
        .arg("project")
        .arg("--cache-dir")
        .arg(cache_link.path());
    context.add_shared_env(&mut command, false);
    command.current_dir(context.temp_dir.path());

    uv_snapshot!(context.filters(), command, @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The cache directory `cache-link` is inside the build source directory `project` and may be included in distributions
    Building source distribution...
    Successfully built project/dist/project-0.1.0.tar.gz
    ");

    project
        .child("dist/project-0.1.0.tar.gz")
        .assert(predicate::path::is_file());

    Ok(())
}

/// A cache in the workspace root is allowed when building a member that does not contain it.
#[test]
fn build_allows_cache_outside_selected_source() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_cache_dir("workspace/.uv-cache");
    let workspace = context.temp_dir.child("workspace");
    let member = workspace.child("member");

    workspace.child("pyproject.toml").write_str(
        r#"
        [tool.uv.workspace]
        members = ["member"]
        "#,
    )?;
    member.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "member"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.5.15,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    member.child("src/member/__init__.py").touch()?;

    uv_snapshot!(context.filters(), context.build()
        .arg("--sdist")
        .arg("--package")
        .arg("member")
        .current_dir(&workspace), @"
    exit_code: 0 (success)
    ----- stderr -----
    Building source distribution...
    Successfully built dist/member-0.1.0.tar.gz
    ");

    workspace
        .child("dist/member-0.1.0.tar.gz")
        .assert(predicate::path::is_file());

    Ok(())
}

/// When the project directory defaults to a current directory inside the cache directory, we should
/// error before using the cache.
#[test]
fn cache_current_dir_inside_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.command()
        .arg("cache")
        .arg("dir")
        .current_dir(context.cache_dir.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The project directory `.` is inside the cache directory `.`
    ");

    let child = context.cache_dir.child("child");
    child.create_dir_all()?;

    uv_snapshot!(context.filters(), context.command()
        .arg("cache")
        .arg("dir")
        .current_dir(child.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The project directory `.` is inside the cache directory `[CACHE_DIR]/`
    ");

    Ok(())
}

/// When the project directory is inside a symlinked cache directory, we should error before using
/// the cache.
#[test]
#[cfg(unix)]
fn cache_current_dir_inside_symlinked_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let cache_link = context.temp_dir.child("cache-link");
    create_symlink(context.cache_dir.path(), cache_link.path())?;

    let child = context.cache_dir.child("child");
    child.create_dir_all()?;

    let mut command = Command::new(get_bin!());
    command
        .arg("cache")
        .arg("dir")
        .arg("--cache-dir")
        .arg(cache_link.path());
    context.add_shared_env(&mut command, false);
    command.current_dir(child.path());

    uv_snapshot!(context.filters(), command, @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The project directory `.` is inside the cache directory `[CACHE_DIR]/`
    ");

    Ok(())
}

/// When a workspace is inside the cache directory, we should error before locking the workspace.
#[test]
fn cache_workspace_inside_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let workspace = context.cache_dir.child("workspace");
    workspace.child("pyproject.toml").write_str(
        r#"
        [tool.uv.workspace]
        members = ["member"]
        "#,
    )?;
    workspace
        .child("member")
        .child("pyproject.toml")
        .write_str(
            r#"
        [project]
        name = "member"
        version = "0.1.0"
        requires-python = ">=3.12"
        "#,
        )?;

    uv_snapshot!(context.filters(), context.lock()
        .arg("--project")
        .arg(workspace.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The project directory `[CACHE_DIR]/workspace` is inside the cache directory `[CACHE_DIR]/`
    ");

    Ok(())
}

/// When the cache directory is a non-canonical parent of the project directory, we should still
/// detect that the project is inside the cache.
#[test]
fn cache_project_inside_relative_parent_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let project = context.temp_dir.child("project");
    project.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        "#,
    )?;

    let mut command = Command::new(get_bin!());
    command.arg("lock").arg("--cache-dir").arg("..");
    context.add_shared_env(&mut command, false);
    command.current_dir(project.path());

    uv_snapshot!(context.filters(), command, @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The project directory `.` is inside the cache directory `[TEMP_DIR]/`
    ");

    Ok(())
}

/// When `--no-cache` is enabled, running from a project inside the configured cache directory
/// should not trip the persistent cache guard.
#[test]
fn cache_project_inside_cache_no_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let project = context.cache_dir.child("project");
    project.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        "#,
    )?;

    uv_snapshot!(context.filters(), context.lock().arg("--no-cache").current_dir(&project), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 1 package in [TIME]
    ");

    Ok(())
}

/// When the cache directory cannot be created (e.g., due to permissions), we should show a
/// chained error message that indicates we failed to initialize the cache.
#[test]
#[cfg(unix)]
fn cache_init_failure() -> Result<()> {
    use uv_test::ReadOnlyDirectoryGuard;

    let context = uv_test::test_context!("3.12").with_cache_dir("cache_parent/cache");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    // Create a read-only directory that will serve as the parent of the cache.
    // The guard sets it to read-only and restores original permissions on drop (including panic).
    let cache_parent = context.temp_dir.child("cache_parent");
    fs_err::create_dir(&cache_parent)?;
    let _guard = ReadOnlyDirectoryGuard::new(cache_parent.path())?;

    // Running a command should fail with a chained error about cache initialization
    uv_snapshot!(context.filters(), context.sync(), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to initialize cache at `cache_parent/cache`
      cause: failed to create directory `[CACHE_DIR]/`: Permission denied (os error 13)
    ");

    Ok(())
}

/// Index hashes must be checked before building an sdist or reading its metadata.
#[tokio::test]
async fn index_source_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();
    let name = "ok".parse()?;
    let server = PackageServer::new(&name).await;
    let index_url = server.index_url();
    context
        .temp_dir
        .child("uv.toml")
        .write_str(&formatdoc! {r#"
        [[index]]
        url = "{index_url}"
        default = true
        cache-control = {{ api = "no-cache", files = "max-age=3600, immutable" }}
    "#})?;
    let filename = "ok-1.0.0.tar.gz";
    let marker = context.temp_dir.child("backend-marker");
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("ok==1.0.0")?;

    let archive = generate_source_archive(&name, &"1.0.0".parse()?, "", Some(marker.path()))?;
    let source_hash = hex::encode(Sha256::digest(&archive));
    let wrong_hash = "0".repeat(64);
    let context = context
        .with_filter((source_hash.clone(), "[SOURCE_HASH]"))
        .with_filter((wrong_hash.clone(), "[WRONG_HASH]"));
    server.serve(filename, &archive, Some(&wrong_hash)).await;

    uv_snapshot!(context.filters(), context.pip_sync()
        .arg("requirements.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download and build `ok==1.0.0`
      cause: Hash mismatch for `ok==1.0.0`

             Expected:
               sha256:[WRONG_HASH]

             Computed:
               sha256:[SOURCE_HASH]
    ");
    uv_snapshot!(context.filters(), context.pip_compile()
        .arg("requirements.txt").arg("--no-header").arg("--generate-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `ok==1.0.0`
      cause: Hash mismatch for `ok==1.0.0`

             Expected:
               sha256:[WRONG_HASH]

             Computed:
               sha256:[SOURCE_HASH]
    ");
    marker.assert(predicate::path::missing());

    // The same source is usable once the index supplies its actual hash.
    server.serve(filename, &archive, Some(&source_hash)).await;
    uv_snapshot!(context.filters(), context.pip_sync()
        .arg("requirements.txt").arg("--refresh"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    ");
    marker.assert(predicate::path::is_file());
    context.assert_installed("ok", "1.0.0");

    // The index changes while the source revision and its built wheel are both fresh.
    context.reset_venv();
    fs_err::remove_file(marker.path())?;
    server.serve(filename, &archive, Some(&wrong_hash)).await;

    // New build settings require fresh metadata from the cached source revision.
    uv_snapshot!(context.filters(), context.pip_compile()
        .arg("requirements.txt").arg("--no-header").arg("--generate-hashes")
        .arg("--config-setting").arg("probe=1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `ok==1.0.0`
      cause: Hash mismatch for `ok==1.0.0`

             Expected:
               sha256:[WRONG_HASH]

             Computed:
               sha256:[SOURCE_HASH]
    ");
    marker.assert(predicate::path::missing());

    uv_snapshot!(context.filters(), context.pip_sync().arg("requirements.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download and build `ok==1.0.0`
      cause: Hash mismatch for `ok==1.0.0`

             Expected:
               sha256:[WRONG_HASH]

             Computed:
               sha256:[SOURCE_HASH]
    ");
    marker.assert(predicate::path::missing());
    context.assert_not_installed("ok");
    Ok(())
}

/// A cached build whose sdist hash changed must give way to a published wheel of the same name.
#[test]
fn published_wheel_wins_over_stale_source_build() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let name = "ok".parse()?;
    let version = "1.0.0".parse()?;
    let sdist_filename = "ok-1.0.0.tar.gz";
    let sdist = generate_source_archive(&name, &version, "", None)?;
    let sdist_hash = hex::encode(Sha256::digest(&sdist));
    context
        .temp_dir
        .child(sdist_filename)
        .write_binary(&sdist)?;
    let index = context.temp_dir.child("index.html");
    index.write_str(&format!(
        r#"<a href="{sdist_filename}#sha256={sdist_hash}">{sdist_filename}</a>"#
    ))?;

    context
        .pip_install()
        .args(["--no-index", "--find-links", "index.html", "ok==1.0.0"])
        .assert()
        .success();
    let published_file = context.site_packages().join("ok/published.txt");
    assert!(!published_file.exists());
    context.reset_venv();

    let (wheel_filename, wheel) = WheelBuilder::new(&name, &version)
        .files(&[("ok/published.txt", "published")])
        .build();
    let wheel_hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child(&wheel_filename)
        .write_binary(&wheel)?;
    let wrong_hash = "0".repeat(64);
    index.write_str(&formatdoc! {r#"
        <a href="{sdist_filename}#sha256={wrong_hash}">{sdist_filename}</a>
        <a href="{wheel_filename}#sha256={wheel_hash}">{wheel_filename}</a>
    "#})?;

    context
        .pip_install()
        .args(["--no-index", "--find-links", "index.html", "ok==1.0.0"])
        .assert()
        .success();
    assert_snapshot!(context.read(published_file), @"published");
    Ok(())
}

/// Reject a cached wheel when the `--find-links` listing advertises a different
/// hash for it, even if the file on disk still matches the cached digest.
#[test]
fn cached_index_wheel_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let filename = "ok-1.0.0-py3-none-any.whl";
    let wheel = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    let wheel_hash = hex::encode(Sha256::digest(&wheel));
    let wrong_hash = "0".repeat(64);
    let context = context
        .with_filter((wheel_hash.clone(), "[WHEEL_HASH]"))
        .with_filter((wrong_hash.clone(), "[WRONG_HASH]"));
    context.temp_dir.child(filename).write_binary(&wheel)?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("ok==1.0.0")?;
    let index = context.temp_dir.child("index.html");
    index.write_str(&format!(
        r#"<a href="{filename}#sha256={wheel_hash}">{filename}</a>"#
    ))?;
    uv_snapshot!(context.filters(), context.pip_sync()
        .arg("requirements.txt").arg("--no-index").arg("--find-links").arg("index.html"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    ");

    context.reset_venv();
    index.write_str(&format!(
        r#"<a href="{filename}#sha256={wrong_hash}">{filename}</a>"#
    ))?;
    uv_snapshot!(context.filters(), context.pip_sync()
        .arg("requirements.txt").arg("--no-index").arg("--find-links").arg("index.html"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==1.0.0`
      cause: Hash mismatch for `ok==1.0.0`

             Expected:
               sha256:[WRONG_HASH]

             Computed:
               sha256:[WHEEL_HASH]
    ");
    context.assert_not_installed("ok");
    Ok(())
}

const BINARY_PATHS: [&str; 8] = [
    "binary_payload/native.DLL",
    "binary_payload/native.dylib",
    "binary_payload/native.pyd",
    "binary_payload/native.so",
    "binary_payload/plain.so",
    "binary_payload/tool",
    "binary_payload/versioned.so.1",
    "binary_payload/versioned.so.1.2",
];

#[test]
fn binary_payloads_skip_pure_python_wheels() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_PREVIEW_FEATURES, "hardlink-binaries");
    let (filename, wheel) = WheelBuilder::new(&"pure".parse()?, &"1.0".parse()?)
        .files(&[("pure/module.py", "")])
        .build();
    let path = context.temp_dir.child(filename);
    path.write_binary(&wheel)?;
    context.pip_install().arg(path.path()).assert().success();
    assert!(!context.cache_bucket(CacheBucket::ArchiveMetadata).exists());
    Ok(())
}

#[test]
fn binary_payloads_stay_in_archive_without_zip_validation_local() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = binary_payload_wheel(&context)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .env(EnvVars::UV_INSECURE_NO_ZIP_VALIDATION, "1")
        .arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    assert!(!context.cache_bucket(CacheBucket::Files).exists());
    assert_archive_metadata(&context)?;
    let archive_files = context.cache_files(CacheBucket::Archive)?;
    let archive_binary = archive_files
        .iter()
        .find(|path| path.ends_with("binary_payload/native.so"))
        .context("binary payload is missing from the archive")?;
    assert_eq!(context.read_bytes(archive_binary), BINARY_PAYLOAD_CONTENTS);
    assert_eq!(
        context.read_bytes(context.site_packages().join("binary_payload/native.so")),
        BINARY_PAYLOAD_CONTENTS,
    );
    Ok(())
}

#[tokio::test]
async fn binary_payloads_stay_in_archive_without_zip_validation_streaming() -> Result<()> {
    let server = PackageServer::new(&"binary-payload".parse()?).await;
    let filename = "binary_payload-0.1.0-py3-none-any.whl";
    let context = uv_test::test_context!("3.12");
    let wheel = binary_payload_wheel(&context)?;
    server
        .serve(filename, &context.read_bytes(&wheel), None)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .env(EnvVars::UV_INSECURE_NO_ZIP_VALIDATION, "1")
        .arg(server.file_url(filename)), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from http://[LOCALHOST]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    assert!(!context.cache_bucket(CacheBucket::Files).exists());
    assert_archive_metadata(&context)?;
    let archive_files = context.cache_files(CacheBucket::Archive)?;
    let archive_binary = archive_files
        .iter()
        .find(|path| path.ends_with("binary_payload/native.so"))
        .context("binary payload is missing from the archive")?;
    assert_eq!(context.read_bytes(archive_binary), BINARY_PAYLOAD_CONTENTS);
    assert_eq!(
        context.read_bytes(context.site_packages().join("binary_payload/native.so")),
        BINARY_PAYLOAD_CONTENTS,
    );
    Ok(())
}

/// The archive and file digests include executable bits and must agree across decoders.
#[cfg(feature = "test-python")]
#[test]
fn zip_codec_content_addressed_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = binary_payload_wheel(&context)?;
    let preview = uv_test::test_context!("3.12");
    context.pip_install().arg(&wheel).assert().success();
    preview
        .pip_install()
        .args(["--preview-features", "zip-codec"])
        .arg(&wheel)
        .assert()
        .success();
    for bucket in [CacheBucket::Archive, CacheBucket::Files] {
        let expected = context.cache_files(bucket)?;
        let actual = preview.cache_files(bucket)?;
        assert!(!expected.is_empty());
        assert_eq!(expected.len(), actual.len());
        for (expected, actual) in expected.iter().zip(&actual) {
            assert_eq!(
                expected.strip_prefix(context.cache_dir.path())?,
                actual.strip_prefix(preview.cache_dir.path())?
            );
            assert_eq!(fs_err::read(expected)?, fs_err::read(actual)?);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs_err::metadata(expected)?.permissions().mode(),
                    fs_err::metadata(actual)?.permissions().mode()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn only_payload_files_use_archive_file_store_local_serial() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_concurrent_installs("1");
    let wheel = binary_payload_wheel(&context)?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    let objects = context.cache_files(CacheBucket::Files)?;
    // Identical contents still need separate executable and non-executable objects.
    let mut snapshot = String::new();
    for object in &objects {
        writeln!(snapshot, "{}", object.display())?;
    }
    assert_snapshot!(apply_filters(snapshot, context.filters()), @"
    [CACHE_DIR]/files-[VERSION]/10/10f68be043e443de704e6996792fdf16470115530f3bc499f6dc27b6995e76ae
    [CACHE_DIR]/files-[VERSION]/52/52d121637d6c43b5bf24a8e30067a3eb13542b73d4d583d23de25d33cb61be21
    [CACHE_DIR]/files-[VERSION]/bf/bf13d7b1c373edcb8588b94aae048664a6684f665fa4a7e8cd814360e537a049
    ");
    assert_private_archive_files(&context, &objects)
}

#[test]
fn only_payload_files_use_archive_file_store_local_concurrent() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_concurrent_installs("4");
    let wheel = binary_payload_wheel(&context)?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    let objects = context.cache_files(CacheBucket::Files)?;
    // Identical contents still need separate executable and non-executable objects.
    let mut snapshot = String::new();
    for object in &objects {
        writeln!(snapshot, "{}", object.display())?;
    }
    assert_snapshot!(apply_filters(snapshot, context.filters()), @"
    [CACHE_DIR]/files-[VERSION]/10/10f68be043e443de704e6996792fdf16470115530f3bc499f6dc27b6995e76ae
    [CACHE_DIR]/files-[VERSION]/52/52d121637d6c43b5bf24a8e30067a3eb13542b73d4d583d23de25d33cb61be21
    [CACHE_DIR]/files-[VERSION]/bf/bf13d7b1c373edcb8588b94aae048664a6684f665fa4a7e8cd814360e537a049
    ");
    assert_private_archive_files(&context, &objects)
}

#[tokio::test]
async fn only_payload_files_use_archive_file_store_streaming_serial() -> Result<()> {
    let server = PackageServer::new(&"binary-payload".parse()?).await;
    let filename = "binary_payload-0.1.0-py3-none-any.whl";
    let context = uv_test::test_context!("3.12").with_concurrent_installs("1");
    let wheel = binary_payload_wheel(&context)?;
    server
        .serve(filename, &context.read_bytes(&wheel), None)
        .await;
    uv_snapshot!(context.filters(), context.pip_install().arg(server.file_url(filename)), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from http://[LOCALHOST]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    let objects = context.cache_files(CacheBucket::Files)?;
    // Identical contents still need separate executable and non-executable objects.
    let mut snapshot = String::new();
    for object in &objects {
        writeln!(snapshot, "{}", object.display())?;
    }
    assert_snapshot!(apply_filters(snapshot, context.filters()), @"
    [CACHE_DIR]/files-[VERSION]/10/10f68be043e443de704e6996792fdf16470115530f3bc499f6dc27b6995e76ae
    [CACHE_DIR]/files-[VERSION]/52/52d121637d6c43b5bf24a8e30067a3eb13542b73d4d583d23de25d33cb61be21
    [CACHE_DIR]/files-[VERSION]/bf/bf13d7b1c373edcb8588b94aae048664a6684f665fa4a7e8cd814360e537a049
    ");
    assert_private_archive_files(&context, &objects)
}

#[tokio::test]
async fn only_payload_files_use_archive_file_store_streaming_concurrent() -> Result<()> {
    let server = PackageServer::new(&"binary-payload".parse()?).await;
    let filename = "binary_payload-0.1.0-py3-none-any.whl";
    let context = uv_test::test_context!("3.12").with_concurrent_installs("4");
    let wheel = binary_payload_wheel(&context)?;
    server
        .serve(filename, &context.read_bytes(&wheel), None)
        .await;
    uv_snapshot!(context.filters(), context.pip_install().arg(server.file_url(filename)), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from http://[LOCALHOST]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    let objects = context.cache_files(CacheBucket::Files)?;
    // Identical contents still need separate executable and non-executable objects.
    let mut snapshot = String::new();
    for object in &objects {
        writeln!(snapshot, "{}", object.display())?;
    }
    assert_snapshot!(apply_filters(snapshot, context.filters()), @"
    [CACHE_DIR]/files-[VERSION]/10/10f68be043e443de704e6996792fdf16470115530f3bc499f6dc27b6995e76ae
    [CACHE_DIR]/files-[VERSION]/52/52d121637d6c43b5bf24a8e30067a3eb13542b73d4d583d23de25d33cb61be21
    [CACHE_DIR]/files-[VERSION]/bf/bf13d7b1c373edcb8588b94aae048664a6684f665fa4a7e8cd814360e537a049
    ");
    assert_private_archive_files(&context, &objects)
}

/// A new wheel URL needs a fresh extraction, but a complete archive with the same
/// digest can be reused without repopulating missing objects in the file store.
#[test]
fn reuse_archive_without_relinking_files() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = binary_payload_wheel(&context)?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    context.reset_venv();
    fs_err::remove_dir_all(context.cache_bucket(CacheBucket::Files).path())?;

    let mirror = context
        .temp_dir
        .child("mirror/binary_payload-0.1.0-py3-none-any.whl");
    mirror.write_binary(&context.read_bytes(&wheel))?;
    uv_snapshot!(context.filters(), context.pip_install().arg(mirror.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/mirror/binary_payload-0.1.0-py3-none-any.whl)
    ");
    assert!(!context.cache_bucket(CacheBucket::Files).exists());
    assert_eq!(
        context.read_bytes(context.site_packages().join("binary_payload/native.so")),
        BINARY_PAYLOAD_CONTENTS
    );
    Ok(())
}

/// Installing the same wheel from another path forces a fresh extraction. If the cached
/// archive is missing `RECORD`, use that extraction and leave the shared archive alone.
#[test]
fn skip_archive_missing_record() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = binary_payload_wheel(&context)?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    assert!(!context.cache_bucket(CacheBucket::ArchiveMetadata).exists());
    context.reset_venv();
    let archive = cached_archive(&context)?;
    let record = "binary_payload-0.1.0.dist-info/RECORD";
    fs_err::remove_file(archive.join(record))?;

    let mirror = context
        .temp_dir
        .child("mirror/binary_payload-0.1.0-py3-none-any.whl");
    mirror.write_binary(&context.read_bytes(&wheel))?;
    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .arg(mirror.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/mirror/binary_payload-0.1.0-py3-none-any.whl)
    ");
    assert!(context.site_packages().join(record).is_file());
    assert!(
        archive
            .join("binary_payload-0.1.0.dist-info/WHEEL")
            .is_file()
    );
    assert!(!archive.join(record).exists());
    let replacement = uv_fs::directories(context.cache_bucket(CacheBucket::Archive))?
        .find(|path| path != &archive)
        .context("missing replacement archive")?;
    assert!(archive_metadata_path(&context, &replacement)?.is_file());
    Ok(())
}

/// Swapping the executable bit between two identical files leaves the wheel's paths,
/// file contents, and set of executable file digests unchanged.
#[cfg(unix)]
#[test]
fn archive_cache_distinguishes_executable_bits() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let native = "binary_payload/native.so";
    let plain = "binary_payload/plain.so";
    let wheel = binary_payload_wheel_in(context.temp_dir.path(), native)?;
    let mirror = context.temp_dir.child("mirror");
    mirror.create_dir_all()?;
    let mirrored_wheel = binary_payload_wheel_in(mirror.path(), plain)?;

    context.pip_install().arg(&wheel).assert().success();
    let first = context.site_packages();
    let second = context.temp_dir.join("target");
    context
        .pip_install()
        .arg(&mirrored_wheel)
        .arg("--target")
        .arg(&second)
        .assert()
        .success();

    let executable_bits = |path: PathBuf| {
        fs_err::metadata(path).map(|metadata| metadata.permissions().mode() & 0o111)
    };
    assert_eq!(executable_bits(first.join(native))?, 0o111);
    assert_eq!(executable_bits(first.join(plain))?, 0);
    assert_eq!(executable_bits(second.join(native))?, 0);
    assert_eq!(executable_bits(second.join(plain))?, 0o111);
    Ok(())
}

/// Without copy-on-write support, ordinary Python modules should be hardlinked
/// along with native libraries and executables.
///
/// Requires `UV_INTERNAL__TEST_NOCOW_FS` on macOS and Linux.
#[test]
fn binary_payloads_default_to_hardlinks() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_PREVIEW_FEATURES, "hardlink-binaries");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let context = {
        let Some(context) = context.with_cache_on_nocow_fs()? else {
            return Ok(());
        };
        let Some(context) = context.with_working_dir_on_nocow_fs()? else {
            return Ok(());
        };
        context.venv().assert().success();
        context
    };
    let wheel = binary_payload_wheel(&context)?;
    context.pip_install().arg(&wheel).assert().success();

    let linked = hardlinked_payload_files(&context)?;
    assert!(linked.contains(&PathBuf::from("binary_payload/module.py")));
    assert!(linked.contains(&PathBuf::from("binary_payload/plain.so")));
    assert!(linked.contains(&PathBuf::from("binary_payload/tool")));
    assert!(!linked.contains(&PathBuf::from("binary_payload-0.1.0.dist-info/RECORD")));
    Ok(())
}

/// On a copy-on-write filesystem, only executables and native libraries outside
/// `.dist-info` should share inodes with the cached wheel.
///
/// Requires `UV_INTERNAL__TEST_COW_FS`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn binary_payloads_preview_on_cow_fs() -> Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_cow_fs()? else {
        return Ok(());
    };
    let Some(context) = context.with_working_dir_on_cow_fs()? else {
        return Ok(());
    };
    context.venv().assert().success();
    let wheel = binary_payload_wheel(&context)?;
    context
        .pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .arg(&wheel)
        .assert()
        .success();

    assert_eq!(
        hardlinked_payload_files(&context)?,
        BINARY_PATHS.map(PathBuf::from)
    );

    // Reusing an archive prepared in preview must not opt the next install into hardlinking.
    context.reset_venv();
    context.pip_install().arg(&wheel).assert().success();
    assert!(hardlinked_payload_files(&context)?.is_empty());
    Ok(())
}

/// Explicit clone mode should isolate even binaries from the cache.
///
/// Requires `UV_INTERNAL__TEST_COW_FS`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn binary_payloads_explicit_clone() -> Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_cow_fs()? else {
        return Ok(());
    };
    let Some(context) = context.with_working_dir_on_cow_fs()? else {
        return Ok(());
    };
    context.venv().assert().success();
    let wheel = binary_payload_wheel(&context)?;
    context
        .pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .args(["--link-mode", "clone"])
        .arg(&wheel)
        .assert()
        .success();

    assert!(hardlinked_payload_files(&context)?.is_empty());
    Ok(())
}

#[test]
fn binary_payloads_explicit_hardlink() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = binary_payload_wheel(&context)?;
    context
        .pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .args(["--link-mode", "hardlink"])
        .arg(&wheel)
        .assert()
        .success();

    let linked = hardlinked_payload_files(&context)?;
    assert!(linked.contains(&PathBuf::from("binary_payload/native.so")));
    assert!(linked.contains(&PathBuf::from("binary_payload/module.py")));
    assert!(linked.contains(&PathBuf::from("binary_payload-0.1.0.dist-info/ignored.so")));
    assert!(!linked.contains(&PathBuf::from("binary_payload-0.1.0.dist-info/RECORD")));
    Ok(())
}

#[test]
fn binary_payloads_use_archive_file_store() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_file_counts()
        .with_filtered_sizes_and_units()
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin();
    let wheel = binary_payload_wheel(&context)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "hardlink-binaries"])
        .args(["--link-mode", "copy"])
        .arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    assert!(hardlinked_payload_files(&context)?.is_empty());
    let objects = context.cache_files(CacheBucket::Files)?;
    let archive = cached_archive(&context)?;
    let archive_binary = archive.join("binary_payload/native.so");
    let object = objects
        .iter()
        .find(|object| uv_fs::is_same_file_allow_missing(&archive_binary, object) == Some(true))
        .context("missing shared binary payload")?;

    uv_snapshot!(context.filters(), context.prune(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Pruning cache at: [CACHE_DIR]/
    No unused entries found
    ");
    assert!(object.exists());
    assert_archive_metadata(&context)?;

    // The archive remains complete even if its file-store entry is removed.
    fs_err::remove_file(object)?;
    let target = context.temp_dir.child("retained-target");
    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--link-mode", "copy"])
        .arg("--target")
        .arg(target.path())
        .arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");
    assert_eq!(
        context.read_bytes(target.join("binary_payload/native.so")),
        BINARY_PAYLOAD_CONTENTS
    );
    fs_err::hard_link(&archive_binary, object)?;

    // Links outside the cache also keep objects alive after their archives are removed.
    let retained_binary = context.temp_dir.child("retained-native.so");
    fs_err::hard_link(object, &retained_binary)?;
    uv_snapshot!(context.filters(), context.clean().arg("binary-payload"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Removed [N] files ([SIZE])
    ");
    assert!(!archive.exists());
    assert!(!archive_metadata_path(&context, &archive)?.exists());
    assert_eq!(
        context.cache_files(CacheBucket::Files)?,
        vec![object.clone()]
    );
    assert_eq!(
        context.read_bytes(&retained_binary),
        BINARY_PAYLOAD_CONTENTS
    );

    fs_err::remove_file(&retained_binary)?;
    uv_snapshot!(context.filters(), context.prune(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Pruning cache at: [CACHE_DIR]/
    Removed [N] files ([SIZE])
    ");
    assert!(context.cache_files(CacheBucket::Files)?.is_empty());

    Ok(())
}

/// Requires `UV_INTERNAL__TEST_ALT_FS`.
#[test]
fn binary_payload_copy_fallback_uses_archive_file_store() -> Result<()> {
    let Some(context) = uv_test::test_context!("3.12")
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_cache_on_alt_fs()?
    else {
        return Ok(());
    };
    let wheel = binary_payload_wheel(&context)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    warning: Failed to hardlink files, falling back to a full copy. This may lead to degraded performance.
             If the cache and target directories are on different filesystems, hardlinking may not be supported.
      hint: If this is intentional, set `UV_LINK_MODE=copy` or use `--link-mode=copy` to suppress this warning
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    let archive_files = context.cache_files(CacheBucket::Files)?;
    assert_eq!(archive_files.len(), 3);

    let target = context.temp_dir.child("fallback-target");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--target")
        .arg(target.path())
        .arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    warning: Failed to hardlink files, falling back to a full copy. This may lead to degraded performance.
             If the cache and target directories are on different filesystems, hardlinking may not be supported.
      hint: If this is intentional, set `UV_LINK_MODE=copy` or use `--link-mode=copy` to suppress this warning
    Installed 1 package in [TIME]
     + binary-payload==0.1.0 (from file://[TEMP_DIR]/binary_payload-0.1.0-py3-none-any.whl)
    ");

    assert_eq!(
        context.read_bytes(target.path().join("binary_payload").join("native.so")),
        BINARY_PAYLOAD_CONTENTS,
    );

    Ok(())
}

fn cached_archive(context: &TestContext) -> Result<PathBuf> {
    uv_fs::directories(context.cache_bucket(CacheBucket::Archive))?
        .next()
        .context("missing cached archive")
}

fn archive_metadata_path(context: &TestContext, archive: &Path) -> Result<PathBuf> {
    let id = archive.file_name().context("missing archive ID")?;
    Ok(context.cache_bucket(CacheBucket::ArchiveMetadata).join(id))
}

fn assert_archive_metadata(context: &TestContext) -> Result<()> {
    let path = archive_metadata_path(context, &cached_archive(context)?)?;
    let metadata = ArchiveFileMetadata::read_from(&path)?.context("missing archive metadata")?;
    let mut paths = metadata.binary_paths().collect::<Vec<_>>();
    paths.sort();
    assert_eq!(paths, BINARY_PATHS.map(Path::new));
    Ok(())
}

fn hardlinked_payload_files(context: &TestContext) -> Result<Vec<PathBuf>> {
    let archive = cached_archive(context)?;
    let mut linked = Vec::new();
    for cached in context.cache_files(CacheBucket::Archive)? {
        let relative = cached.strip_prefix(&archive)?;
        let installed = context.site_packages().join(relative);
        assert!(
            fs_err::symlink_metadata(&installed)?.is_file(),
            "expected a regular file at {}",
            installed.display()
        );
        if uv_fs::is_same_file_allow_missing(&cached, &installed) == Some(true) {
            linked.push(relative.to_path_buf());
        }
    }
    Ok(linked)
}

fn assert_private_archive_files(context: &TestContext, objects: &[PathBuf]) -> Result<()> {
    let archive = cached_archive(context)?;
    let private_files = context
        .cache_files(CacheBucket::Archive)?
        .into_iter()
        .filter(|path| {
            !objects
                .iter()
                .any(|object| uv_fs::is_same_file_allow_missing(path, object) == Some(true))
        })
        .collect::<Vec<_>>();
    let mut expected = [
        "binary_payload/__init__.py",
        "binary_payload/module.py",
        "binary_payload-0.1.0.dist-info/METADATA",
        "binary_payload-0.1.0.dist-info/RECORD",
        "binary_payload-0.1.0.dist-info/WHEEL",
        "binary_payload-0.1.0.dist-info/ignored.so",
        "binary_payload-0.1.0.dist-info/licenses/LICENSE",
        "other.DiSt-InFo/record",
    ]
    .map(|path| archive.join(path));
    expected.sort();
    assert_eq!(private_files, expected);
    assert_eq!(
        context.read_bytes(context.site_packages().join("binary_payload/module.py")),
        MODULE_CONTENTS,
    );
    Ok(())
}

// Exercise the file store's 1 KiB threshold on both sides.
const MODULE_CONTENTS: &[u8] = &[b' '; 1023];
const BINARY_PAYLOAD_CONTENTS: &[u8] = &[b'x'; 1024];

fn binary_payload_wheel(context: &TestContext) -> Result<PathBuf> {
    binary_payload_wheel_in(context.temp_dir.path(), "binary_payload/native.so")
}

fn binary_payload_wheel_in(directory: &Path, executable_library: &str) -> Result<PathBuf> {
    const METADATA: &[u8] = indoc! {b"
        Metadata-Version: 2.1
        Name: binary-payload
        Version: 0.1.0
    "};
    const WHEEL: &[u8] = indoc! {b"
        Wheel-Version: 1.0
        Generator: uv-test
        Root-Is-Purelib: true
        Tag: py3-none-any
    "};
    const RECORD: &[u8] = indoc! {b"
        binary_payload/__init__.py,,
        binary_payload/module.py,,
        binary_payload/native.so,,
        binary_payload/plain.so,,
        binary_payload/versioned.so.1,,
        binary_payload/versioned.so.1.2,,
        binary_payload/native.dylib,,
        binary_payload/native.DLL,,
        binary_payload/native.pyd,,
        binary_payload/tool,,
        binary_payload/large.dat,,
        binary_payload/RECORD,,
        binary_payload/nested.dist-info/data,,
        binary_payload-0.1.0.dist-info/ignored.so,,
        binary_payload-0.1.0.dist-info/licenses/LICENSE,,
        other.DiSt-InFo/record,,
        binary_payload-0.1.0.dist-info/METADATA,,
        binary_payload-0.1.0.dist-info/WHEEL,,
        binary_payload-0.1.0.dist-info/RECORD,,
    "};

    let wheel = directory.join("binary_payload-0.1.0-py3-none-any.whl");
    let mut writer = ZipFileWriter::new(Vec::new());
    let large_file = vec![0; 2 * 1024 * 1024];
    for (name, contents) in [
        ("binary_payload/__init__.py", &[][..]),
        ("binary_payload/module.py", MODULE_CONTENTS),
        ("binary_payload/native.so", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/plain.so", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/versioned.so.1", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/versioned.so.1.2", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/native.dylib", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/native.DLL", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/native.pyd", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/tool", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload/large.dat", large_file.as_slice()),
        ("binary_payload/RECORD", BINARY_PAYLOAD_CONTENTS),
        (
            "binary_payload/nested.dist-info/data",
            BINARY_PAYLOAD_CONTENTS,
        ),
        // Give the private files the same bytes as a shared object to test link identity.
        (
            "binary_payload-0.1.0.dist-info/ignored.so",
            BINARY_PAYLOAD_CONTENTS,
        ),
        (
            "binary_payload-0.1.0.dist-info/licenses/LICENSE",
            BINARY_PAYLOAD_CONTENTS,
        ),
        ("other.DiSt-InFo/record", BINARY_PAYLOAD_CONTENTS),
        ("binary_payload-0.1.0.dist-info/METADATA", METADATA),
        ("binary_payload-0.1.0.dist-info/WHEEL", WHEEL),
        ("binary_payload-0.1.0.dist-info/RECORD", RECORD),
    ] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(
            if name == executable_library || name == "binary_payload/tool" {
                0o755
            } else {
                0o644
            },
        );
        block_on(writer.write_entry_whole(entry, contents))?;
    }
    fs_err::write(&wheel, block_on(writer.close())?)?;

    Ok(wheel)
}
