use std::fmt::Write;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use assert_cmd::prelude::*;
use assert_fs::prelude::*;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use fs_err as fs;
use fs_err::File;
#[cfg(unix)]
use fs_err::os::unix::fs::symlink;
#[cfg(windows)]
use fs_err::os::windows::fs::OpenOptionsExt;
use futures::executor::block_on;
use indoc::{formatdoc, indoc};
use insta::{allow_duplicates, assert_snapshot};
use predicates::prelude::predicate;
use serde_json::json;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{basic_auth, method, path},
};

use uv_cache::CacheBucket;
use uv_extract::dirhash::{ArchiveDigest, dirhash_path};
use uv_fs::{PortablePath, Simplified};
use uv_install_wheel::validate_and_heal_record;
use uv_python_interpreter::PyVenvConfiguration;
use uv_redacted::SafeUrl;
use uv_static::EnvVars;
use uv_test::archive::{generate_source_archive, write_tar_gz};
#[cfg(feature = "test-git")]
use uv_test::decode_token;
use uv_test::find_links::FindLinksServer;
use uv_test::package_server::PackageServer;
use uv_test::packse::{PackseServer, WheelBuilder};
use uv_test::{
    DEFAULT_PYTHON_VERSION, TestContext, apply_filters, copy_dir_ignore, download_to_disk, get_bin,
    uv_snapshot, venv_bin_path,
};

fn write_many_files_wheel(path: &Path, source_files: usize) -> Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let mut record = String::new();

    for index in 0..source_files {
        let name = format!("large_wheel/module_{index:05}.py");
        let entry = ZipEntryBuilder::new(name.clone().into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, b"VALUE = 1\n"))?;
        writeln!(record, "{name},,")?;
    }

    let metadata = indoc! {"
        Metadata-Version: 2.1
        Name: large-wheel
        Version: 1.0.0
    "};
    let wheel = indoc! {"
        Wheel-Version: 1.0
        Generator: uv-test
        Root-Is-Purelib: true
        Tag: py3-none-any
    "};
    for (name, contents) in [
        ("large_wheel-1.0.0.dist-info/METADATA", metadata),
        ("large_wheel-1.0.0.dist-info/WHEEL", wheel),
    ] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, contents.as_bytes()))?;
        writeln!(record, "{name},,")?;
    }
    record.push_str("large_wheel-1.0.0.dist-info/RECORD,,\n");
    let entry = ZipEntryBuilder::new(
        "large_wheel-1.0.0.dist-info/RECORD".into(),
        Compression::Stored,
    );
    block_on(writer.write_entry_whole(entry, record.as_bytes()))?;

    fs_err::write(path, block_on(writer.close())?)?;
    Ok(())
}

fn write_crlf_script_wheel(path: &Path) -> Result<()> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let metadata = indoc! {"
        Metadata-Version: 2.1
        Name: encoded-script
        Version: 1.0.0
    "};
    let wheel = indoc! {"
        Wheel-Version: 1.0
        Generator: uv-test
        Root-Is-Purelib: true
        Tag: py3-none-any
    "};
    let entries: [(&str, &[u8]); 4] = [
        ("encoded_script/__init__.py", b"VALUE = 1\n"),
        (
            "encoded_script-1.0.0.dist-info/METADATA",
            metadata.as_bytes(),
        ),
        ("encoded_script-1.0.0.dist-info/WHEEL", wheel.as_bytes()),
        (
            "encoded_script-1.0.0.data/scripts/encoded-script",
            b"#!python\r\n# coding: latin-1\r\nprint('\x63\x61\x66\xe9')\r\n",
        ),
    ];
    let mut record = String::new();
    for (entry_name, contents) in entries {
        let entry = ZipEntryBuilder::new(entry_name.into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, contents))?;
        writeln!(record, "{entry_name},,")?;
    }
    record.push_str("encoded_script-1.0.0.dist-info/RECORD,,\n");
    let entry = ZipEntryBuilder::new(
        "encoded_script-1.0.0.dist-info/RECORD".into(),
        Compression::Stored,
    );
    block_on(writer.write_entry_whole(entry, record.as_bytes()))?;
    fs_err::write(path, block_on(writer.close())?)?;
    Ok(())
}

#[test]
fn install_crlf_wheel_script_preserves_encoding_cookie() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = context
        .temp_dir
        .join("encoded_script-1.0.0-py3-none-any.whl");
    write_crlf_script_wheel(&wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + encoded-script==1.0.0 (from file://[TEMP_DIR]/encoded_script-1.0.0-py3-none-any.whl)
    ");

    let script = venv_bin_path(&context.venv).join("encoded-script");
    uv_snapshot!(context.python_command().arg(script), @"
    exit_code: 0 (success)
    ----- stdout -----
    café
    ");

    Ok(())
}

/// A Python script's encoding declaration must remain on the second line even when its
/// interpreter path requires a multi-line shell launcher.
#[test]
#[cfg(unix)]
fn install_wheel_script_with_shell_launcher_preserves_encoding_cookie() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = context
        .temp_dir
        .join("encoded_script-1.0.0-py3-none-any.whl");
    write_crlf_script_wheel(&wheel)?;

    let venv = context.temp_dir.join("venv with spaces");
    context.venv().arg(&venv).assert().success();

    uv_snapshot!(context.filters(), context.pip_install().arg("--python").arg(&venv).arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.12.[X] environment at: venv with spaces
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + encoded-script==1.0.0 (from file://[TEMP_DIR]/encoded_script-1.0.0-py3-none-any.whl)
    ");

    uv_snapshot!(context.external_command(venv_bin_path(&venv).join("encoded-script")), @"
    exit_code: 0 (success)
    ----- stdout -----
    café
    ");

    Ok(())
}

/// The launcher must be valid in the script's declared encoding, even when the interpreter path
/// contains non-ASCII characters.
#[test]
#[cfg(unix)]
fn install_ascii_wheel_script_in_non_ascii_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let (filename, wheel) = WheelBuilder::new(&"ascii-script".parse()?, &"1.0.0".parse()?)
        .files(&[(
            "ascii_script-1.0.0.data/scripts/ascii-script",
            indoc! {"
                #!python
                # coding: ascii
                print('ok')
            "},
        )])
        .build();
    fs::write(context.temp_dir.join(&filename), wheel)?;

    let venv = context.temp_dir.join("café env");
    context
        .venv()
        .arg("--no-relocatable")
        .arg(&venv)
        .assert()
        .success();
    context
        .pip_install()
        .arg("--python")
        .arg(&venv)
        .arg(&filename)
        .assert()
        .success();

    uv_snapshot!(context.external_command(venv_bin_path(&venv).join("ascii-script")), @"
    exit_code: 0 (success)
    ----- stdout -----
    ok
    ");
    Ok(())
}

/// UTF-7 decodes `+ACcAJwAn-` to three single quotes, so embedding this interpreter path in a
/// triple-quoted Python string would execute code from the path.
#[test]
#[cfg(unix)]
fn install_wheel_script_does_not_execute_decoded_interpreter_path() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let (filename, wheel) = WheelBuilder::new(&"encoded-script".parse()?, &"1.0.0".parse()?)
        .files(&[(
            "encoded_script-1.0.0.data/scripts/encoded-script",
            indoc! {"
                #!python
                # coding: utf-7
                print('ok')
            "},
        )])
        .build();
    fs::write(context.temp_dir.join(&filename), wheel)?;

    let venv = context
        .temp_dir
        .join("+ACcAJwAn-;print(1337);+ACcAJwAn- env");
    context
        .venv()
        .arg("--no-relocatable")
        .arg(&venv)
        .assert()
        .success();
    context
        .pip_install()
        .arg("--python")
        .arg(&venv)
        .arg(&filename)
        .assert()
        .success();

    uv_snapshot!(context.external_command(venv_bin_path(&venv).join("encoded-script")), @"
    exit_code: 0 (success)
    ----- stdout -----
    ok
    ");
    Ok(())
}

/// Hash the entire HTTP response even when extraction stops before trailing bytes.
#[test]
fn install_http_wheel_hashes_trailing_bytes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let filename = "ok-1.0.0-py3-none-any.whl";
    let wheel = context.temp_dir.join(filename);
    let mut bytes = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    // Exceed the pipe capacity so some bytes must be hashed after extraction finishes.
    bytes.resize(bytes.len() + 1024 * 1024, b'x');
    let hash = hex::encode(Sha256::digest(&bytes));
    fs::write(&wheel, bytes)?;
    let server = FindLinksServer::new(context.temp_dir.path());
    let context = context.with_filter((server.url().to_string(), "http://[LOCALHOST]"));
    context
        .temp_dir
        .child("requirements.txt")
        .write_str(&format!(
            "ok @ {}/{filename} --hash=sha256:{hash}\n",
            server.url(),
        ))?;

    // Disable ZIP validation so extraction succeeds without consuming the trailing bytes.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-index")
        .arg("--require-hashes")
        .arg("-r")
        .arg("requirements.txt")
        .env(EnvVars::UV_INSECURE_NO_ZIP_VALIDATION, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0 (from http://[LOCALHOST]/ok-1.0.0-py3-none-any.whl)
    ");
    Ok(())
}

#[test]
fn install_wheel_cache_incompatible_with_older_uv() -> Result<()> {
    allow_duplicates! {
        for version in ["0.11.1", "0.12.0"] {
            let context = uv_test::test_context!("3.12")
                .with_filter((r" \+ uv==0\.(?:11\.1|12\.0)", " + uv==[VERSION]"));
            let wheel = context.temp_dir.join("large_wheel-1.0.0-py3-none-any.whl");
            write_many_files_wheel(&wheel, 1)?;

            context.pip_install().arg(&wheel).assert().success();
            context.venv().arg("--clear").assert().success();

            // New cache entries should not make older uv versions fail; see astral-sh/uv#20949.
            uv_snapshot!(context.filters(), context.tool_run()
                .arg("--from")
                .arg(format!("uv=={version}"))
                .arg("uv")
                .arg("pip")
                .arg("install")
                .arg("--python")
                .arg(context.venv.path())
                .arg(&wheel)
                .arg("--cache-dir")
                .arg(context.cache_dir.path())
                .env_remove(EnvVars::UV_EXCLUDE_NEWER)
                .env_remove(EnvVars::UV_INTERNAL__TEST_AVAILABLE_VERSION_CUTOFF), @"
            exit_code: 0 (success)
            ----- stderr -----
            Resolved 1 package in [TIME]
            Prepared 1 package in [TIME]
            Installed 1 package in [TIME]
             + uv==[VERSION]
            Resolved 1 package in [TIME]
            Prepared 1 package in [TIME]
            Installed 1 package in [TIME]
             + large-wheel==1.0.0 (from file://[TEMP_DIR]/large_wheel-1.0.0-py3-none-any.whl)
            ");
        }
        Ok::<(), anyhow::Error>(())
    }?;

    Ok(())
}

#[test]
fn whitespace_only_requirement() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filter(("\u{a0}", "[WHITESPACE]"))
        .with_filter(("\u{2003}", "[WHITESPACE]"));

    allow_duplicates! {
        for whitespace in ["\u{a0}", "\u{2003}"] {
            uv_snapshot!(context.filters(), context.pip_install()
                .arg(whitespace)
                .arg("--system")
                .arg("--dry-run"), @"
            exit_code: 2 (failure)
            ----- stderr -----
            error: Failed to parse: `[WHITESPACE]`
              cause: Empty field is not allowed for PEP508

                     ^
            ");
        }
    }
}

#[test]
fn missing_requirements_txt() {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: File not found: requirements.txt
    "
    );

    requirements_txt.assert(predicates::path::missing());
}

#[test]
fn empty_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.touch()?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Requirements file `requirements.txt` does not contain any dependencies
    Checked in [TIME]
    "
    );

    Ok(())
}

/// Install using requirement-file options whose explicitly provided paths contain spaces.
#[test]
fn requirement_file_paths_with_spaces() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("requirements.txt").touch()?;

    let requirements_dir = context.temp_dir.child("requirements with spaces");
    requirements_dir.create_dir_all()?;
    let constraints = requirements_dir.child("constraints.txt");
    constraints.write_str("unused-constraint==1")?;
    let overrides = requirements_dir.child("overrides.txt");
    overrides.write_str("unused-override==1")?;
    let excludes = requirements_dir.child("excludes.txt");
    excludes.write_str("unused-exclude")?;
    let build_constraints = requirements_dir.child("build-constraints.txt");
    build_constraints.write_str("unused-build-constraint==1")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--constraint")
        .arg(constraints.path())
        .arg("--override")
        .arg(overrides.path())
        .arg("--exclude")
        .arg(excludes.path())
        .arg("--build-constraint")
        .arg(build_constraints.path())
        .env(EnvVars::UV_CONSTRAINT, "missing-constraint.txt")
        .env(EnvVars::UV_OVERRIDE, "missing-override.txt")
        .env(EnvVars::UV_EXCLUDE, "missing-exclude.txt")
        .env(EnvVars::UV_BUILD_CONSTRAINT, "missing-build-constraint.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Requirements file `requirements.txt` does not contain any dependencies
    Checked in [TIME]
    "
    );

    Ok(())
}

/// Install using whitespace-delimited requirement-file options from the environment.
#[test]
fn requirement_file_paths_from_environment() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("requirements.txt").touch()?;

    for (path, content) in [
        ("constraint-1.txt", "unused-constraint-1==1"),
        ("constraint-2.txt", "unused-constraint-2==1"),
        ("override-1.txt", "unused-override-1==1"),
        ("override-2.txt", "unused-override-2==1"),
        ("exclude-1.txt", "unused-exclude-1"),
        ("exclude-2.txt", "unused-exclude-2"),
        ("build-constraint-1.txt", "unused-build-constraint-1==1"),
        ("build-constraint-2.txt", "unused-build-constraint-2==1"),
    ] {
        context.temp_dir.child(path).write_str(content)?;
    }

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .env(EnvVars::UV_CONSTRAINT, "constraint-1.txt constraint-2.txt")
        .env(EnvVars::UV_OVERRIDE, "override-1.txt override-2.txt")
        .env(EnvVars::UV_EXCLUDE, "exclude-1.txt exclude-2.txt")
        .env(
            EnvVars::UV_BUILD_CONSTRAINT,
            "build-constraint-1.txt build-constraint-2.txt",
        ), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Requirements file `requirements.txt` does not contain any dependencies
    Checked in [TIME]
    "
    );

    Ok(())
}

/// Compile only distributions installed by the current operation.
#[test]
fn compile_bytecode_for_installed_distributions() -> Result<()> {
    const SOURCE_FILES: usize = 16;

    let context = uv_test::test_context!("3.12");
    let wheel = context.temp_dir.join("large_wheel-1.0.0-py3-none-any.whl");
    // This exceeds the one-worker compilation queue capacity, exercising producer backpressure.
    write_many_files_wheel(&wheel, SOURCE_FILES)?;

    uv_snapshot!(context.pip_install()
        .arg("sniffio==1.3.1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + sniffio==1.3.1
    "
    );

    uv_snapshot!(context.pip_install()
        .arg("anyio==3.7.1")
        .arg("--compile-bytecode")
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
    Bytecode compiled 45 files in [TIME]
     + anyio==3.7.1
     + idna==3.6
    "
    );

    assert!(
        context
            .site_packages()
            .join("anyio")
            .join("__pycache__")
            .join("__init__.cpython-312.pyc")
            .exists()
    );
    assert!(
        context
            .site_packages()
            .join("idna")
            .join("__pycache__")
            .join("__init__.cpython-312.pyc")
            .exists()
    );
    assert!(
        !context
            .site_packages()
            .join("sniffio")
            .join("__pycache__")
            .join("__init__.cpython-312.pyc")
            .exists()
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(&wheel)
        .arg("--compile-bytecode")
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
    Bytecode compiled 16 files in [TIME]
     + large-wheel==1.0.0 (from file://[TEMP_DIR]/large_wheel-1.0.0-py3-none-any.whl)
    "
    );

    let compiled = WalkDir::new(context.site_packages().join("large_wheel"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "pyc")
        })
        .count();
    assert_eq!(compiled, SOURCE_FILES);
    assert!(
        !context
            .site_packages()
            .join("sniffio")
            .join("__pycache__")
            .exists()
    );

    uv_snapshot!(context.pip_install()
        .arg("sniffio==1.3.1")
        .arg("--reinstall-package")
        .arg("sniffio")
        .arg("--compile-bytecode"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
    Bytecode compiled 5 files in [TIME]
     ~ sniffio==1.3.1
    "
    );

    assert!(
        context
            .site_packages()
            .join("sniffio")
            .join("__pycache__")
            .join("__init__.cpython-312.pyc")
            .exists()
    );

    Ok(())
}

/// Compile symlinked source files installed by the current operation.
#[test]
#[cfg(unix)]
fn compile_bytecode_with_symlink_link_mode() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("sniffio==1.3.1")
        .arg("--compile-bytecode")
        .arg("--link-mode")
        .arg("symlink"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
    Bytecode compiled 5 files in [TIME]
     + sniffio==1.3.1
    "
    );

    assert!(
        context
            .site_packages()
            .join("sniffio")
            .join("__pycache__")
            .join("__init__.cpython-312.pyc")
            .exists()
    );
}

/// Compile bytecode when installing into a relative `--target` or `--prefix` path.
#[test]
fn compile_bytecode_for_relative_install_root() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_filtered_exe_suffix();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("sniffio==1.3.1")
        .arg("--target")
        .arg("target")
        .arg("--compile-bytecode"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
    Bytecode compiled 5 files in [TIME]
     + sniffio==1.3.1
    "
    );

    assert!(
        context
            .temp_dir
            .join("target")
            .join("sniffio")
            .join("__pycache__")
            .join("__init__.cpython-312.pyc")
            .exists()
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("sniffio==1.3.1")
        .arg("--prefix")
        .arg("prefix")
        .arg("--compile-bytecode"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
    Bytecode compiled 5 files in [TIME]
     + sniffio==1.3.1
    "
    );

    let compiled = WalkDir::new(context.temp_dir.join("prefix"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "pyc")
        })
        .count();
    assert_eq!(compiled, 5);
}

/// Install into the current directory via `--target`.
#[test]
fn install_target_current_directory() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_filtered_exe_suffix();

    // A target of `.` installs into the current directory. See astral-sh/uv#21694.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig==2.0.0")
        .arg("--target")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");
}

#[test]
fn missing_pyproject_toml() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: File not found: pyproject.toml
    "
    );
}

#[test]
fn missing_find_links() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_missing_file_error();
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("flask")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--find-links")
        .arg("./missing")
        .arg("--strict"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read `--find-links` directory: [TEMP_DIR]/missing
      cause: [OS ERROR 2]
    "
    );

    Ok(())
}

#[test]
fn missing_find_links_from_requirements_file() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_missing_file_error();
    let requirements_dir = context.temp_dir.child("requirements");
    requirements_dir.create_dir_all()?;
    requirements_dir
        .child("requirements.txt")
        .write_str(indoc! {r"
            --find-links ./missing
            flask
        "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements/requirements.txt")
        .arg("--strict"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid URL in `requirements/requirements.txt` at position 0: ./missing
      cause: relative URL without a base
    "
    );

    Ok(())
}

#[test]
fn invalid_pyproject_toml_syntax() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str("123 - 456")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: Failed to parse `pyproject.toml` during settings discovery:
      TOML parse error at line 1, column 5
        |
      1 | 123 - 456
        |     ^
      key with no value, expected `=`

    error: Failed to parse: pyproject.toml
      cause: Invalid `pyproject.toml`
      cause: TOML parse error at line 1, column 5
               |
             1 | 123 - 456
               |     ^
             key with no value, expected `=`
    "
    );

    Ok(())
}

#[test]
fn invalid_pyproject_toml_project_schema() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str("[project]")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 1, column 1
               |
             1 | [project]
               | ^^^^^^^^^
             `pyproject.toml` is using the `[project]` table, but the required `project.name` field is not set
    "
    );

    Ok(())
}

#[test]
fn invalid_pyproject_toml_option_schema() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r"
        [tool.uv]
        index-url = true
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("iniconfig"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Failed to parse `pyproject.toml` during settings discovery:
      TOML parse error at line 2, column 13
        |
      2 | index-url = true
        |             ^^^^
      invalid type: boolean `true`, expected a string

    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Report the invalid package cutoff even when another setting fails to parse first.
#[test]
fn invalid_pyproject_toml_exclude_newer_package() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [tool.uv.pip]
        index-url = true
        exclude-newer-package = { iniconfig = "7 dayz" }
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("iniconfig"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 3, column 39
               |
             3 | exclude-newer-package = { iniconfig = "7 dayz" }
               |                                       ^^^^^^^^
             `7 dayz` could not be parsed as a duration: failed to parse input in the "friendly" duration format: parsed value 'P7D', but unparsed input "z" remains (expected no unparsed input)
    "#);

    Ok(())
}

/// An invalid cutoff on a later index must stop settings discovery.
#[test]
fn invalid_pyproject_toml_exclude_newer_index() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [[tool.uv.index]]
        url = "https://pypi.org/simple"
        exclude-newer = false

        [[tool.uv.index]]
        url = "https://example.com/simple"
        exclude-newer = "7 dayz"
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("iniconfig"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 7, column 17
               |
             7 | exclude-newer = "7 dayz"
               |                 ^^^^^^^^
             `7 dayz` could not be parsed as a duration: failed to parse input in the "friendly" duration format: parsed value 'P7D', but unparsed input "z" remains (expected no unparsed input)
    "#);

    Ok(())
}

#[test]
fn pyproject_toml_unknown_setting() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [tool.uv]
        unknown = "field"

        [build-system]
        requires = ["setuptools"]
        build-backend = "setuptools.build_meta"
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Ignoring unknown setting `tool.uv.unknown` in `pyproject.toml`
    Resolved in [TIME]
    Checked in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pyproject_required_version_preempts_unknown_setting_warning() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_filter((uv_version::version(), "[UV_VERSION]"));
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [tool.uv]
        required-version = ">=9999"
        unknown = "field"
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Required uv version `>=9999` does not match the running version `[UV_VERSION]`
    "#
    );

    Ok(())
}

#[test]
fn pyproject_required_version_preempts_settings_discovery_warning() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_filter((uv_version::version(), "[UV_VERSION]"));
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [tool.uv]
        required-version = ">=9999"
        index-url = true
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Required uv version `>=9999` does not match the running version `[UV_VERSION]`
    "#
    );

    Ok(())
}

#[test]
fn uv_toml_required_version_preempts_parse_error() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_filter((uv_version::version(), "[UV_VERSION]"));
    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml.write_str(indoc! {r#"
        required-version = ">=9999"
        index-url = true
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Required uv version `>=9999` does not match the running version `[UV_VERSION]`
    "#
    );

    Ok(())
}

#[test]
fn uv_toml_required_version_preempts_pyproject_only_field() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_filter((uv_version::version(), "[UV_VERSION]"));
    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml.write_str(indoc! {r#"
        required-version = ">=9999"

        [sources]
        iniconfig = { git = "https://example.com/iniconfig" }
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Required uv version `>=9999` does not match the running version `[UV_VERSION]`
    "#
    );

    Ok(())
}

#[test]
fn invalid_toml_filename() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let test_toml = context.temp_dir.child("test.toml");
    test_toml.touch()?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("test.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `test.toml` is not a valid PEP 751 filename: expected `pylock.toml` or `pylock.<name>.toml`, where `<name>` is non-empty and contains no dots
    "
    );

    Ok(())
}

#[test]
fn invalid_pylock_toml_filename() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("pylock..toml").touch()?;
    context.temp_dir.child("pylock.foo.bar.toml").touch()?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("pylock..toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `pylock..toml` is not a valid PEP 751 filename: expected `pylock.toml` or `pylock.<name>.toml`, where `<name>` is non-empty and contains no dots
    "
    );

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("pylock.foo.bar.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `pylock.foo.bar.toml` is not a valid PEP 751 filename: expected `pylock.toml` or `pylock.<name>.toml`, where `<name>` is non-empty and contains no dots
    "
    );

    Ok(())
}

#[test]
fn invalid_uv_toml_option_disallowed_automatic_discovery() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml.write_str(indoc! {r"
        managed = true
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("iniconfig"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse `uv.toml`. The `managed` field is not allowed in a `uv.toml` file. `managed` is only applicable in the context of a project, and should be placed in a `pyproject.toml` file instead.
    "
    );

    Ok(())
}

#[test]
fn invalid_uv_toml_option_disallowed_command_line() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let uv_toml = context.temp_dir.child("foo.toml");
    uv_toml.write_str(indoc! {r"
        managed = true
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("iniconfig")
        .arg("--config-file")
        .arg("foo.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse `foo.toml`. The `managed` field is not allowed in a `uv.toml` file. `managed` is only applicable in the context of a project, and should be placed in a `pyproject.toml` file instead.
    "
    );

    Ok(())
}

#[tokio::test]
async fn cache_uv_toml_credentials() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;
    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml.write_str(&format!(
        indoc::indoc! {r#"
    [pip]
    extra-index-url = ["{}"]
    "#},
        proxy.authenticated_url("public", "heron", "/basic-auth/simple/")
    ))?;

    // Provide an extra index with the same username and URL as in `uv.toml` but
    // no password.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig")
        .arg("--extra-index-url")
        .arg(proxy.username_url("public", "/basic-auth/simple/")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// For indirect, non-user controlled pyproject.toml, we don't enforce correctness.
///
/// If we fail to extract the PEP 621 metadata, we fall back to treating it as a source
/// tree, as there are some cases where the `pyproject.toml` may not be a valid PEP
/// 621 file, but might still resolve under PEP 517. (If the source tree doesn't
/// resolve under PEP 517, we'll catch that later.)
///
/// For example, Hatch's "Context formatting" API is not compliant with PEP 621, as
/// it expects dynamic processing by the build backend for the static metadata
/// fields. See: <https://hatch.pypa.io/latest/config/context/>
#[test]
fn invalid_pyproject_toml_requirement_indirect() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("path_dep/pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
name = "project"
version = "0.1.0"
dependencies = ["flask==1.0.x"]
"#,
    )?;
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("./path_dep")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @r##"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `project @ file://[TEMP_DIR]/path_dep`
      cause: The build backend returned an error
      cause: Call to `setuptools.build_meta:__legacy__.get_requires_for_build_wheel` failed (exit status: 1)

             [stdout]
             configuration error: `project.dependencies[0]` must be pep508
             DESCRIPTION:
                 Project dependency specification according to PEP 508

             GIVEN VALUE:
                 "flask==1.0.x"

             OFFENDING RULE: 'format'

             DEFINITION:
                 {
                     "$id": "#/definitions/dependency",
                     "title": "Dependency",
                     "type": "string",
                     "format": "pep508"
                 }

             [stderr]
             Traceback (most recent call last):
               File "<string>", line 14, in <module>
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 325, in get_requires_for_build_wheel
                 return self._get_build_requires(config_settings, requirements=['wheel'])
                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 295, in _get_build_requires
                 self.run_setup()
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 487, in run_setup
                 super().run_setup(setup_script=setup_script)
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 311, in run_setup
                 exec(code, locals())
               File "<string>", line 1, in <module>
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/__init__.py", line 104, in setup
                 return distutils.core.setup(**attrs)
                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/_distutils/core.py", line 159, in setup
                 dist.parse_config_files()
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/dist.py", line 631, in parse_config_files
                 pyprojecttoml.apply_configuration(self, filename, ignore_option_errors)
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/config/pyprojecttoml.py", line 68, in apply_configuration
                 config = read_configuration(filepath, True, ignore_option_errors, dist)
                          ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/config/pyprojecttoml.py", line 129, in read_configuration
                 validate(subset, filepath)
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/config/pyprojecttoml.py", line 57, in validate
                 raise ValueError(f"{error}/n{summary}") from None
             ValueError: invalid pyproject.toml config: `project.dependencies[0]`.
             configuration error: `project.dependencies[0]` must be pep508

    hint: Build failures usually indicate a problem with the package or the build environment
    "##
    );

    Ok(())
}

#[test]
fn invalid_python_version() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("flask")
        .arg("--python-version")
        .arg("311"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value '311' for '--python-version <PYTHON_VERSION>': Python version `311` has an invalid major version (311)

    For more information, try '--help'.
    "
    );
}

#[test]
fn missing_pip() {
    uv_snapshot!(Command::new(get_bin!()).arg("install"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: unrecognized subcommand 'install'

      tip: a similar subcommand exists: 'uv pip install'

    Usage: uv [OPTIONS] <COMMAND>

    For more information, try '--help'.
    ");
}

#[test]
fn no_solution() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("flask>=3.0.2")
        .arg("WerkZeug<1.0.0")
        .arg("--strict"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because flask>=3.0.2 depends on werkzeug>=3.0.0 and you require flask>=3.0.2, we can conclude that you require werkzeug>=3.0.0.
             And because you require werkzeug<1.0.0, we can conclude that your requirements are unsatisfiable.
    ");
}

/// Install a package from the command line into a virtual environment.
#[test]
fn install_package() {
    let context = uv_test::test_context!("3.12");

    // Install Flask.
    uv_snapshot!(context.pip_install()
        .arg("Flask")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();
}

/// Install a package from a `requirements.txt` into a virtual environment.
#[test]
fn install_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install Flask.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();

    // Install iniconfig (which shouldn't remove other packages).
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("iniconfig")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    context.assert_command("import flask").success();

    Ok(())
}

/// Install a package from a `requirements.txt` passed via `-r -` into a virtual environment.
#[test]
#[expect(clippy::disallowed_types)]
fn install_from_stdin() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install Flask.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("-")
        .arg("--strict").stdin(std::fs::File::open(requirements_txt)?), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();

    Ok(())
}

/// Install a package from a `requirements.txt` passed via `-r /dev/stdin` into a virtual environment.
#[test]
#[cfg(not(windows))]
#[expect(clippy::disallowed_types)]
fn install_from_dev_stdin() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install Flask.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("/dev/stdin")
        .arg("--strict").stdin(std::fs::File::open(requirements_txt)?), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();

    Ok(())
}

/// Install a package from a remote `requirements.txt` into a virtual environment.
#[tokio::test]
async fn install_remote_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    let username = "user";
    let password = "password";
    let requirements_txt = "Flask";

    let server_url = start_requirements_server(username, password, requirements_txt).await;

    let mut requirements_url = SafeUrl::parse(&format!("{server_url}/requirements.txt"))?;

    // Should fail without credentials
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_url.as_str())
        .arg("--strict"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Error while accessing remote requirements file: http://[LOCALHOST]/requirements.txt
    "
    );

    let _ = requirements_url.set_username(username);
    let _ = requirements_url.set_password(Some(password));

    // Should succeed with credentials
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_url.as_str())
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();

    let requirements_txt = "iniconfig";
    // Update the mock server to serve a new requirements.txt
    let server_url = start_requirements_server(username, password, requirements_txt).await;
    let mut requirements_url = SafeUrl::parse(&format!("{server_url}/requirements.txt"))?;
    let _ = requirements_url.set_username(username);
    let _ = requirements_url.set_password(Some(password));

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_url.as_str())
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    context.assert_command("import flask").success();

    Ok(())
}

/// Install a package from a relative include in a remote `requirements.txt`.
#[tokio::test]
async fn install_remote_requirements_txt_with_relative_include() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/nested/requirements.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string("-r child.txt"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/nested/child.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string("iniconfig"))
        .mount(&server)
        .await;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(format!("{}/nested/requirements.txt", server.uri())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    context.assert_command("import iniconfig").success();

    Ok(())
}

/// Avoid exposing expanded environment variables from remote requirements files.
#[tokio::test]
async fn install_remote_requirements_txt_redacts_nested_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/requirements.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                "-r https://user/name:${UV_TEST_SECRET}@example.com/requirements.txt",
            ),
        )
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(format!("{}/requirements.txt", server.uri()))
        .env("UV_TEST_SECRET", "super-secret"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid requirements input in `http://[LOCALHOST]/requirements.txt` at position 0: ambiguous user/pass authority in URL (not percent-encoded?): https:***@example.com/requirements.txt
      cause: ambiguous user/pass authority in URL (not percent-encoded?): https:***@example.com/requirements.txt
    "
    );

    Ok(())
}

async fn start_requirements_server(
    username: &str,
    password: &str,
    requirements_txt: &str,
) -> String {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/requirements.txt"))
        .and(basic_auth(username, password))
        .respond_with(ResponseTemplate::new(200).set_body_string(requirements_txt))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requirements.txt"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    server.uri()
}

/// Warn (but don't fail) when unsupported flags are set in the `requirements.txt`.
#[test]
fn install_unsupported_flag() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        --pre
        --prefer-binary :all:
        iniconfig
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Ignoring unsupported option in `requirements.txt`: `--pre`
      hint: Pass `--pre` on the command line instead
    warning: Ignoring unsupported option in `requirements.txt`: `--prefer-binary`
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Enable `--require-hashes` from the `requirements.txt`.
#[test]
fn install_require_hashes_in_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        --require-hashes
        iniconfig
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have their versions pinned with `==`, but found: iniconfig
    "
    );

    requirements_txt.write_str(indoc! {r"
        --require-hashes
        iniconfig==2.0.0
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-require-hashes")
        .arg("--strict"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Enable `--require-hashes` from a constraints file included by the requirements file.
#[test]
fn install_require_hashes_in_nested_constraints_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        -c constraints.txt
        iniconfig==2.0.0
    "})?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str(indoc! {r"
        --require-hashes
        iniconfig==2.0.0
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Install a requirements file with pins that conflict
///
/// This is likely to occur in the real world when compiled on one platform then installed on another.
#[test]
fn install_requirements_txt_conflicting_pins() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");

    // We pin `click` to a conflicting requirement
    requirements_txt.write_str(
        r"
blinker==1.7.0
click==7.0.0
flask==3.0.2
itsdangerous==2.1.2
jinja2==3.1.3
markupsafe==2.1.5
werkzeug==3.0.1
",
    )?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because flask>=3.0.2 depends on click>=8.1.3 and you require click==7.0.0, we can conclude that your requirements and flask>=3.0.2 are incompatible.
             And because you require flask==3.0.2, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

#[test]
fn install_with_dependencies_from_script() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let script = context.temp_dir.child("script.py");
    script.write_str(indoc! {r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = [
        #   "anyio",
        # ]
        # ///

        import anyio
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("script.py")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Update the script file.
    script.write_str(indoc! {r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = [
        #   "anyio",
        #   "iniconfig",
        # ]
        # ///

        import anyio
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("script.py")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Install a `pyproject.toml` file with a `poetry` section.
#[test]
fn install_pyproject_toml_poetry() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[tool.poetry]
name = "poetry-editable"
version = "0.1.0"
description = ""
authors = ["Astral Software Inc. <hey@astral.sh>"]

[tool.poetry.dependencies]
python = "^3.10"
anyio = "^3"
iniconfig = { version = "*", optional = true }

[tool.poetry.extras]
test = ["iniconfig"]

[build-system]
requires = ["poetry-core"]
build-backend = "poetry.core.masonry.api"
"#,
    )?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("pyproject.toml")
            .arg("--extra")
            .arg("test"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==3.7.1
     + idna==3.6
     + iniconfig==2.0.0
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Respect installed versions when resolving.
#[test]
fn respect_installed_and_reinstall() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install Flask.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask==2.3.2")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==2.3.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();

    // Re-install Flask. We should respect the existing version.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    context.assert_command("import flask").success();

    // Install a newer version of Flask. We should upgrade it.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask==2.3.3")?;

    let context = context.with_filtered_counts();
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     - flask==2.3.2
     + flask==2.3.3
    "
    );

    // Re-install Flask. We should upgrade it.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--reinstall-package")
        .arg("Flask")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     - flask==2.3.3
     + flask==3.0.2
    "
    );

    // Re-install Flask. We should install even though the version is current
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--reinstall-package")
        .arg("Flask")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     ~ flask==3.0.2
    "
    );

    Ok(())
}

/// Respect installed versions when resolving.
#[test]
fn reinstall_extras() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install httpx.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("httpx")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + anyio==4.3.0
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==1.0.4
     + httpx==0.27.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import httpx").success();

    // Re-install httpx, with an extra.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("httpx[http2]")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 10 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + h2==4.1.0
     + hpack==4.0.0
     + hyperframe==6.0.1
    "
    );

    context.assert_command("import httpx").success();

    Ok(())
}

/// Warn, but don't fail, when uninstalling incomplete packages.
#[test]
fn reinstall_incomplete() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install anyio.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.7.0")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Manually remove the `RECORD` file.
    fs_err::remove_file(context.site_packages().join("anyio-3.7.0.dist-info/RECORD"))?;

    // Re-install anyio.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==4.0.0")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    warning: Failed to uninstall package at `[SITE_PACKAGES]/anyio-3.7.0.dist-info` due to missing `RECORD` file. Installation may result in an incomplete environment.
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - anyio==3.7.0
     + anyio==4.0.0
    "
    );

    Ok(())
}

#[test]
fn exact_install_removes_extraneous_packages() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_counts();
    // Install anyio
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.7.0")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--exact")
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + anyio==3.7.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Install flask
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("flask"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    // Install requirements file with exact flag removes flask and flask dependencies.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--exact")
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
     - blinker==1.7.0
     - click==8.1.7
     - flask==3.0.2
     - itsdangerous==2.1.2
     - jinja2==3.1.3
     - markupsafe==2.1.5
     - werkzeug==3.0.1
    "
    );

    // Install flask again
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("flask"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    requirements_txt.write_str(indoc! {r"
        anyio==3.7.0
        flit_core<4.0.0
        "
    })?;

    // Install requirements file with exact flag installs flit_core and removes flask and flask dependencies.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--exact")
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     - blinker==1.7.0
     - click==8.1.7
     - flask==3.0.2
     + flit-core==3.9.0
     - itsdangerous==2.1.2
     - jinja2==3.1.3
     - markupsafe==2.1.5
     - werkzeug==3.0.1
    "
    );

    Ok(())
}

/// Like `pip`, we (unfortunately) allow incompatible environments.
#[test]
fn allow_incompatibilities() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install Flask, which relies on `Werkzeug>=3.0.0`.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    context.assert_command("import flask").success();

    // Install an incompatible version of Jinja2.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("jinja2==2.11.3")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - jinja2==3.1.3
     + jinja2==2.11.3
    warning: The package `flask` requires `jinja2>=3.1.2`, but `2.11.3` is installed
    "
    );

    // This no longer works, since we have an incompatible version of Jinja2.
    context.assert_command("import flask").failure();

    // Repeating the satisfied installation must still surface diagnostics in strict mode.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    warning: The package `flask` requires `jinja2>=3.1.2`, but `2.11.3` is installed
    "
    );

    Ok(())
}

#[test]
fn install_extras() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Request extras for an editable path
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--all-extras")
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/poetry_editable")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Requesting extras requires a `pylock.toml`, `pyproject.toml`, `setup.cfg`, or `setup.py` file

    hint: Use `<dir>[extra]` syntax or `-r <file>` instead
    "
    );

    // Request extras for a source tree
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--all-extras")
        .arg(context.workspace_root.join("test/packages/poetry_editable")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Requesting extras requires a `pylock.toml`, `pyproject.toml`, `setup.cfg`, or `setup.py` file

    hint: Use `package[extra]` syntax instead
    "
    );

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.7.0")?;

    // Request extras for a requirements file
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--all-extras")
        .arg("-r").arg("requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Requesting extras requires a `pylock.toml`, `pyproject.toml`, `setup.cfg`, or `setup.py` file

    hint: Use `package[extra]` syntax instead
    "
    );

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
[project]
name = "project"
version = "0.1.0"
dependencies = ["anyio==3.7.0"]
"#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--all-extras")
        .arg("-r").arg("pyproject.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

#[test]
fn install_editable() {
    let context = uv_test::test_context!("3.12");

    // Install the editable package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/poetry_editable")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + poetry-editable==0.1.0 (from file://[WORKSPACE]/test/packages/poetry_editable)
     + sniffio==1.3.1
    "
    );

    // Install it again.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/poetry_editable")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ poetry-editable==0.1.0 (from file://[WORKSPACE]/test/packages/poetry_editable)
    "
    );

    // Add another, non-editable dependency.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/poetry_editable"))
        .arg("black"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 10 packages in [TIME]
    Prepared 7 packages in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 7 packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
     ~ poetry-editable==0.1.0 (from file://[WORKSPACE]/test/packages/poetry_editable)
    "
    );
}

#[test]
fn install_no_editable() {
    let context = uv_test::test_context!("3.12");
    let package = context.workspace_root.join("test/packages/executable_file");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(&package)
        .arg("--no-editable"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + executable-file==1.0.0 (from file://[WORKSPACE]/test/packages/executable_file)
    "
    );

    let path = context.site_packages().join("executable_file.pth");
    assert!(!path.exists());
}

#[test]
fn install_no_editable_package() {
    let context = uv_test::test_context!("3.12");
    let executable_file = context.workspace_root.join("test/packages/executable_file");
    let black = context.workspace_root.join("test/packages/black_editable");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(&executable_file)
        .arg("-e")
        .arg(&black)
        .arg("--no-editable-package")
        .arg("executable-file"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
     + executable-file==1.0.0 (from file://[WORKSPACE]/test/packages/executable_file)
    "
    );

    assert!(context.site_packages().join("black.pth").is_file());
    assert!(!context.site_packages().join("executable_file.pth").exists());
}

#[test]
fn install_no_editable_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let package = context.workspace_root.join("test/packages/executable_file");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&format!("-e {}", package.simplified_display()))?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-editable"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + executable-file==1.0.0 (from file://[WORKSPACE]/test/packages/executable_file)
    "
    );

    let path = context.site_packages().join("executable_file.pth");
    assert!(!path.exists());

    Ok(())
}

#[test]
fn install_no_editable_env_var() {
    let context = uv_test::test_context!("3.12");
    let package = context.workspace_root.join("test/packages/executable_file");

    uv_snapshot!(context.filters(), context.pip_install()
        .env(EnvVars::UV_NO_EDITABLE, "1")
        .arg("-e")
        .arg(&package), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + executable-file==1.0.0 (from file://[WORKSPACE]/test/packages/executable_file)
    "
    );

    let path = context.site_packages().join("executable_file.pth");
    assert!(!path.exists());
}

#[test]
fn install_editable_and_registry() {
    let context = uv_test::test_context!("3.12");

    // Install the registry-based version of Black.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("black"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 6 packages in [TIME]
    Prepared 6 packages in [TIME]
    Installed 6 packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    "
    );

    // Install the editable version of Black. This should remove the registry-based version.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - black==24.3.0
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    "
    );

    // Re-install the registry-based version of Black. This should be a no-op, since we have a
    // version of Black installed (the editable version) that satisfies the requirements.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("black")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    let context = context.with_filtered_counts();
    // Re-install Black at a specific version. This should replace the editable version.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("black==23.10.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     - black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
     + black==23.10.0
    "
    );
}

#[test]
fn install_editable_no_binary() {
    let context = uv_test::test_context!("3.12");

    // Install the editable package with no-binary enabled
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .arg("--no-binary")
        .arg(":all:"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    "
    );
}

#[test]
fn install_editable_compatible_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("black==0.1.0")?;

    // Install the editable package with a compatible constraint.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .arg("--constraint")
        .arg("constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    "
    );

    Ok(())
}

#[test]
fn install_reject_nested_editable_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-c constraints.txt")?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str(&formatdoc! {r"
        -e black @ file://{workspace_root}/test/packages/black_editable
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Editable requirements are not allowed as constraints in `constraints.txt`
    "
    );

    Ok(())
}

#[test]
fn install_reject_unnamed_nested_editable_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-c constraints.txt")?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str(&formatdoc! {r"
        -e file://{workspace_root}/test/packages/black_editable
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Editable requirements are not allowed as constraints in `constraints.txt`
    "
    );

    Ok(())
}

#[test]
fn install_editable_incompatible_constraint_version() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("black>0.1.0")?;

    // Install the editable package with an incompatible constraint.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .arg("--constraint")
        .arg("constraints.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because only black<=0.1.0 is available and you require black>0.1.0, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

#[test]
fn install_editable_incompatible_constraint_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("black @ https://files.pythonhosted.org/packages/0f/89/294c9a6b6c75a08da55e9d05321d0707e9418735e3062b12ef0f54c33474/black-24.4.2-py3-none-any.whl")?;

    // Install the editable package with an incompatible constraint.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .arg("--constraint")
        .arg("constraints.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Requirements contain conflicting URLs for package `black`:
           - file://[WORKSPACE]/test/packages/black_editable (editable)
           - https://files.pythonhosted.org/packages/0f/89/294c9a6b6c75a08da55e9d05321d0707e9418735e3062b12ef0f54c33474/black-24.4.2-py3-none-any.whl
    "
    );

    Ok(())
}

#[test]
fn install_editable_pep_508_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&indoc::formatdoc! {r"
        -e black[d] @ file://{workspace_root}/test/packages/black_editable
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 8 packages in [TIME]
    Installed 8 packages in [TIME]
     + aiohttp==3.9.3
     + aiosignal==1.3.1
     + attrs==23.2.0
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
     + frozenlist==1.4.1
     + idna==3.6
     + multidict==6.0.5
     + yarl==1.9.4
    "
    );

    requirements_txt.write_str(&indoc::formatdoc! {r"
        --editable black[d] @ file://{workspace_root}/test/packages/black_editable
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    requirements_txt.write_str(&indoc::formatdoc! {r"
        --editable=black[d] @ file://{workspace_root}/test/packages/black_editable
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    requirements_txt.write_str(&indoc::formatdoc! {r"
        --editable= black[d] @ file://{workspace_root}/test/packages/black_editable
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn install_editable_pep_508_cli() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(format!("black[d] @ file://{workspace_root}/test/packages/black_editable", workspace_root = context.workspace_root.simplified_display())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 8 packages in [TIME]
    Installed 8 packages in [TIME]
     + aiohttp==3.9.3
     + aiosignal==1.3.1
     + attrs==23.2.0
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
     + frozenlist==1.4.1
     + idna==3.6
     + multidict==6.0.5
     + yarl==1.9.4
    "
    );
}

#[test]
fn install_editable_bare_cli() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        context.temp_dir.child("black_editable"),
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("black_editable"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[TEMP_DIR]/black_editable)
    "
    );

    Ok(())
}

#[test]
fn install_editable_unnamed_no_build() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let editable_dir = context.temp_dir.child("editable");
    editable_dir.child("setup.py").write_str(indoc! {r#"
        from setuptools import setup

        setup(name="example", version="0.1.0")
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-build")
        .arg("-e")
        .arg("editable"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + example==0.1.0 (from file://[TEMP_DIR]/editable)
    "
    );

    Ok(())
}

#[test]
fn install_editable_bare_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-e black_editable")?;

    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        context.temp_dir.child("black_editable"),
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[TEMP_DIR]/black_editable)
    "
    );

    Ok(())
}

#[test]
fn invalid_editable_no_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-e black==0.1.0")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Unsupported editable requirement in `requirements.txt` at line 1: `black==0.1.0`
      cause: Registry requirements cannot be editable

    hint: Editable requirements must refer to a local directory
    "
    );

    Ok(())
}

#[test]
fn invalid_editable_unnamed_remote_url_requirements_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt
        .write_str("-e http://user:password@example.com/black-1.0.0-py3-none-any.whl")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Unsupported editable requirement in `requirements.txt` at line 1: `http://user:****@example.com/black-1.0.0-py3-none-any.whl`
      cause: Remote archives cannot be editable

    hint: Editable requirements must refer to a local directory
    "
    );

    Ok(())
}

#[test]
fn invalid_editable_unnamed_remote_url_cli() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("http://user:password@example.com/black-1.0.0-py3-none-any.whl"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Unsupported editable requirement: `http://user:****@example.com/black-1.0.0-py3-none-any.whl`
      cause: Remote archives cannot be editable

    hint: Editable requirements must refer to a local directory
    "
    );
}

#[test]
fn invalid_editable_named_https_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {"
        # This requirement is not editable.
        anyio==3.7.0
        -e black @ https://files.pythonhosted.org/packages/0f/89/294c9a6b6c75a08da55e9d05321d0707e9418735e3062b12ef0f54c33474/black-24.4.2-py3-none-any.whl
    "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Unsupported editable requirement in `requirements.txt` at line 3: `black @ https://files.pythonhosted.org/packages/0f/89/294c9a6b6c75a08da55e9d05321d0707e9418735e3062b12ef0f54c33474/black-24.4.2-py3-none-any.whl`
      cause: Remote archives cannot be editable

    hint: Editable requirements must refer to a local directory
    "
    );

    Ok(())
}

/// Install a source distribution that uses the `flit` build system, along with `flit`
/// at the top-level, along with `--reinstall` to force a re-download after resolution, to ensure
/// that the `flit` install and the source distribution build don't conflict.
#[test]
fn reinstall_build_system() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        flit_core<4.0.0
        flask @ https://files.pythonhosted.org/packages/d8/09/c1a7354d3925a3c6c8cfdebf4245bae67d633ffda1ba415add06ffc839c5/flask-3.0.0.tar.gz
        "
    })?;

    uv_snapshot!(context.pip_install()
        .arg("--reinstall")
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 8 packages in [TIME]
    Installed 8 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.0 (from https://files.pythonhosted.org/packages/d8/09/c1a7354d3925a3c6c8cfdebf4245bae67d633ffda1ba415add06ffc839c5/flask-3.0.0.tar.gz)
     + flit-core==3.9.0
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    Ok(())
}

/// The gap for `!=1.0.*` has two `.dev0` bounds, but the requirement requests no pre-releases.
#[test]
fn excluded_wildcard_does_not_request_prereleases() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("excluded/excluded-only-version.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=disallow")
        .arg("a!=1.0.*"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because only a==1.0.0 is available and you require a!=1.0.*, we can conclude that your requirements are unsatisfiable.
    ");
}

/// Install a package without using the remote index
#[test]
fn install_no_index() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("Flask")
        .arg("--no-index"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because flask was not found in the provided package locations and you require flask, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    "
    );

    context.assert_command("import flask").failure();
}

/// Install a package without using the remote index
/// Covers a case where the user requests a version which should be included in the error
#[test]
fn install_no_index_version() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("Flask==3.0.0")
        .arg("--no-index"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because flask was not found in the provided package locations and you require flask==3.0.0, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    "
    );

    context.assert_command("import flask").failure();
}

/// Install a package via --extra-index-url.
///
/// This is a regression test where previously uv would consult test.pypi.org
/// first, and if the package was found there, uv would not look at any other
/// indexes. We fixed this by flipping the priority order of indexes so that
/// test.pypi.org becomes the fallback (in this example) and the extra indexes
/// (regular PyPI) are checked first.
///
/// (Neither approach matches `pip`'s behavior, which considers versions of
/// each package from all indexes. uv stops at the first index it finds a
/// package in.)
///
/// Ref: <https://github.com/astral-sh/uv/issues/1600>
#[test]
fn install_extra_index_url_has_priority() {
    let context = uv_test::test_context!("3.12").with_exclude_newer("2024-03-09T00:00:00Z");

    uv_snapshot!(context.pip_install()
        .arg("--index-url")
        .arg("https://test.pypi.org/simple")
        .arg("--extra-index-url")
        .arg("https://pypi.org/simple")
        // This tests what we want because BOTH of the following
        // are true: `black` is on pypi.org and test.pypi.org, AND
        // `black==24.2.0` is on pypi.org and NOT test.pypi.org. So
        // this would previously check for `black` on test.pypi.org,
        // find it, but then not find a compatible version. After
        // the fix, uv will check pypi.org first since it is given
        // priority via --extra-index-url.
        .arg("black==24.2.0")
        .arg("--no-deps"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==24.2.0
    "
    );

    context.assert_command("import flask").failure();
}

/// Ensure that the index is fetched only once when duplicate indices are specified
#[tokio::test]
async fn install_deduplicated_indices() {
    let context = uv_test::test_context!("3.12");

    let index = PackseServer::new("simple/single-package.toml");
    let redirect_server = MockServer::start().await;

    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}a/", index.index_url())),
        )
        .expect(1)
        .mount(&redirect_server)
        .await;

    uv_snapshot!(context
        .pip_install()
        .arg("a")
        .arg("--index")
        .arg(redirect_server.uri())
        .arg("--default-index")
        .arg(redirect_server.uri())
        .arg("--index-strategy")
        // Any strategy that queries all indexes would expose duplicates as extra requests.
        // With `first-index`, the first hit would stop the search even without deduplication.
        .arg("unsafe-first-match"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==2.0.0
    ");
}

/// Install a package from a public GitHub repository
#[test]
#[cfg(feature = "test-git")]
fn install_git_public_https() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(
        context
        .pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    context.assert_installed("uv_public_pypackage", "0.1.0");
}

/// Install a package from a Git workspace subdirectory with a workspace build requirement.
#[test]
#[cfg(feature = "test-git")]
fn install_git_workspace_build_requirement() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let repository = context.temp_dir.child("repository");
    repository.child("pyproject.toml").write_str(indoc! {r#"
        [tool.uv.workspace]
        members = ["packages/*"]

        [tool.uv.sources]
        uv-test-stop-discovery-at-build-dependency = { workspace = true }
    "#})?;

    repository
        .child("packages/build-dependency/pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "uv-test-stop-discovery-at-build-dependency"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["hatchling"]
        build-backend = "hatchling.build"
    "#})?;
    repository
        .child(
            "packages/build-dependency/src/uv_test_stop_discovery_at_build_dependency/__init__.py",
        )
        .touch()?;

    repository
        .child("packages/project/pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        dynamic = ["version"]
        requires-python = ">=3.12"

        [build-system]
        requires = ["hatchling", "uv-test-stop-discovery-at-build-dependency"]
        build-backend = "hatchling.build"

        [tool.hatch.version]
        path = "src/project/__init__.py"
    "#})?;
    repository
        .child("packages/project/src/project/__init__.py")
        .write_str(r#"__version__ = "0.1.0""#)?;

    Command::new("git")
        .arg("init")
        .arg(repository.path())
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .arg("add")
        .arg(".")
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .arg("-c")
        .arg("user.name=ferris")
        .arg("-c")
        .arg("user.email=ferris@example.com")
        .arg("commit")
        .arg("-m")
        .arg("Initial commit")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .assert()
        .success();

    let repository_url = SafeUrl::from_directory_path(repository.path())
        .map_err(|()| anyhow!("failed to convert repository path to file URL"))?;
    let repository_url = repository_url.as_str().trim_end_matches('/');

    let mut filters = context.filters();
    filters.push((r"@[0-9a-f]{40}", "@[COMMIT]"));
    uv_snapshot!(filters, context
        .pip_install()
        .arg(format!(
            "project @ git+{repository_url}#subdirectory=packages/project"
        )), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + project==0.1.0 (from git+file://[TEMP_DIR]/repository@[COMMIT]#subdirectory=packages/project)
    ");

    context.assert_installed("project", "0.1.0");

    Ok(())
}

/// Install a Git package whose checkout marker is a symlink.
#[test]
#[cfg(all(unix, feature = "test-git"))]
fn install_git_checkout_marker_symlink() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION)
        .with_filters([(r"@[0-9a-f]{40}".to_string(), "@[COMMIT]".to_string())]);

    let victim = context.temp_dir.child("victim");
    victim.write_str("external contents")?;

    let repository = context.temp_dir.child("repository");
    repository.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "example"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    repository
        .child("src/example/__init__.py")
        .write_str(r#"__version__ = "0.1.0""#)?;
    symlink(victim.path(), repository.child(".ok").path())?;

    Command::new("git")
        .arg("init")
        .arg(repository.path())
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["add", "."])
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args([
            "-c",
            "user.name=ferris",
            "-c",
            "user.email=ferris@example.com",
            "commit",
            "-m",
            "Initial commit",
        ])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .assert()
        .success();

    let repository_url = SafeUrl::from_directory_path(repository.path())
        .map_err(|()| anyhow!("failed to convert repository path to file URL"))?;
    let repository_url = repository_url.as_str().trim_end_matches('/');

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("example @ git+{repository_url}")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + example==0.1.0 (from git+file://[TEMP_DIR]/repository@[COMMIT])
    ");

    // A repository-controlled checkout marker must not truncate an external file; see
    // astral-sh/uv#21857.
    assert_snapshot!(context.read("victim"), @"external contents");

    Ok(())
}

/// A full commit revision must not resolve to a branch with the same name.
#[test]
#[cfg(feature = "test-git")]
fn install_git_full_commit_ignores_same_named_branch() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let repository = context.temp_dir.child("repository");
    repository.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "example"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    repository
        .child("src/example/__init__.py")
        .write_str(r#"__version__ = "0.1.0""#)?;

    Command::new("git")
        .arg("init")
        .arg(repository.path())
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["add", "."])
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args([
            "-c",
            "user.name=ferris",
            "-c",
            "user.email=ferris@example.com",
            "commit",
            "-m",
            "Trusted commit",
        ])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .assert()
        .success();

    let trusted_commit = Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["rev-parse", "HEAD"])
        .output()?;
    assert!(trusted_commit.status.success());
    let trusted_commit = String::from_utf8(trusted_commit.stdout)?;
    let trusted_commit = trusted_commit.trim();

    repository.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "example"
        version = "9.9.9"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    repository
        .child("src/example/__init__.py")
        .write_str(r#"__version__ = "9.9.9""#)?;
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["add", "."])
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args([
            "-c",
            "user.name=ferris",
            "-c",
            "user.email=ferris@example.com",
            "commit",
            "-m",
            "Untrusted commit",
        ])
        .env("GIT_AUTHOR_DATE", "2000-01-02T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-02T00:00:00Z")
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .arg("update-ref")
        .arg(format!("refs/heads/{trusted_commit}"))
        .arg("HEAD")
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["update-ref", "refs/heads/20240222", "HEAD"])
        .assert()
        .success();

    let repository_url = SafeUrl::from_directory_path(repository.path())
        .map_err(|()| anyhow!("failed to convert repository path to file URL"))?;
    let repository_url = repository_url.as_str().trim_end_matches('/');

    let mut filters = context.filters();
    filters.push((r"@[0-9a-f]{40}", "@[COMMIT]"));
    uv_snapshot!(filters, context
        .pip_install()
        .arg(format!("example @ git+{repository_url}@{trusted_commit}")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + example==0.1.0 (from git+file://[TEMP_DIR]/repository@[COMMIT])
    ");

    context.assert_installed("example", "0.1.0");

    // Full commit hashes identify the same installed commit regardless of hexadecimal case.
    uv_snapshot!(filters, context
        .pip_install()
        .arg(format!("example @ git+{repository_url}@{}", trusted_commit.to_ascii_uppercase())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    // Short hexadecimal references remain ambiguous and can legitimately name a branch.
    uv_snapshot!(filters, context
        .pip_install()
        .arg(format!("example @ git+{repository_url}@20240222")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - example==0.1.0 (from git+file://[TEMP_DIR]/repository@[COMMIT])
     + example==9.9.9 (from git+file://[TEMP_DIR]/repository@[COMMIT])
    ");

    context.assert_installed("example", "9.9.9");

    Ok(())
}

/// A full commit revision must not identify an annotated tag object, even in the Git cache.
#[test]
#[cfg(feature = "test-git")]
fn install_git_full_commit_rejects_tag_object() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let repository = context.temp_dir.child("repository");
    Command::new("git")
        .arg("init")
        .arg(repository.path())
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args([
            "-c",
            "user.name=ferris",
            "-c",
            "user.email=ferris@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "Commit",
        ])
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args([
            "-c",
            "user.name=ferris",
            "-c",
            "user.email=ferris@example.com",
            "tag",
            "-a",
            "v1",
            "-m",
            "Tag",
        ])
        .assert()
        .success();

    let commit = Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["rev-parse", "HEAD"])
        .output()?;
    assert!(commit.status.success());
    let commit = String::from_utf8(commit.stdout)?;
    let commit = commit.trim();
    let tag = Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .args(["rev-parse", "refs/tags/v1"])
        .output()?;
    assert!(tag.status.success());
    let tag = String::from_utf8(tag.stdout)?;
    let tag = tag.trim();

    let repository_url = SafeUrl::from_directory_path(repository.path())
        .map_err(|()| anyhow!("failed to convert repository path to file URL"))?;
    let repository_url = repository_url.as_str().trim_end_matches('/');
    let mut filters = context.filters();
    filters.push((tag, "[TAG]"));
    filters.push((commit, "[COMMIT]"));

    uv_snapshot!(filters, context.pip_install()
        .arg(format!("example @ git+{repository_url}@{tag}")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `example @ git+file://[TEMP_DIR]/repository@[TAG]`
      cause: Git operation failed
      cause: Exact Git revision `[TAG]` does not match precise commit `[COMMIT]` for `file://[TEMP_DIR]/repository`
    ");

    // The fetched tag object must not become an accepted commit on a subsequent run.
    uv_snapshot!(filters, context.pip_install()
        .arg(format!("example @ git+{repository_url}@{tag}")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `example @ git+file://[TEMP_DIR]/repository@[TAG]`
      cause: Git operation failed
      cause: Exact Git revision `[TAG]` does not match precise commit `[COMMIT]` for `file://[TEMP_DIR]/repository`
    ");

    Ok(())
}

/// Install a package from a public GitHub repository, omitting the `git+` prefix
#[test]
#[cfg(feature = "test-git")]
fn install_implicit_git_public_https() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(
        context
        .pip_install()
        .arg("uv-public-pypackage @ https://github.com/astral-test/uv-public-pypackage.git"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage.git@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    context.assert_installed("uv_public_pypackage", "0.1.0");
}

/// Install a package from a Git ref that contains a percent-encoded `@`.
#[test]
#[cfg(feature = "test-git")]
fn install_git_percent_encoded_ref() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let repository = context.temp_dir.child("repository");
    repository
        .child("packages/example/example")
        .create_dir_all()?;
    repository
        .child("packages/example/example/__init__.py")
        .write_str(r#"__version__ = "0.1.0""#)?;
    repository
        .child("packages/example/pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "example"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv.build-backend]
        module-root = ""
    "#})?;

    Command::new("git")
        .arg("init")
        .arg(repository.path())
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .arg("add")
        .arg(".")
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .arg("-c")
        .arg("user.name=Example")
        .arg("-c")
        .arg("user.email=example@example.com")
        .arg("commit")
        .arg("-m")
        .arg("Initial commit")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .assert()
        .success();
    Command::new("git")
        .arg("-C")
        .arg(repository.path())
        .arg("tag")
        .arg("pkg@1.2.3")
        .assert()
        .success();

    let repository_url = SafeUrl::from_directory_path(repository.path())
        .map_err(|()| anyhow!("failed to convert repository path to file URL"))?;
    let repository_url = repository_url.as_str().trim_end_matches('/');

    let mut filters = context.filters();
    filters.push((r"@[0-9a-f]{40}", "@[COMMIT]"));
    uv_snapshot!(filters, context
        .pip_install()
        .arg(format!(
            "example @ git+{repository_url}@pkg%401.2.3#subdirectory=packages/example"
        )), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + example==0.1.0 (from git+file://[TEMP_DIR]/repository@[COMMIT]#subdirectory=packages/example)
    ");

    context.assert_installed("example", "0.1.0");

    Ok(())
}

/// Reject an ambiguous Git URL when the ref contains an unescaped `@`.
#[test]
fn install_git_unescaped_ref() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("example @ git+https://example.com/repository@pkg@1.2.3"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: `example @ git+https://example.com/repository@pkg@1.2.3`
      cause: Ambiguous Git URL `https://example.com/repository@pkg@1.2.3`: the path contains multiple `@` characters. If the Git revision contains `@`, percent-encode it as `%40`
             example @ git+https://example.com/repository@pkg@1.2.3
                       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
    ");
}

/// Install and update a package from a public GitHub repository
#[test]
#[cfg(feature = "test-git")]
fn update_ref_git_public_https() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(
        context
        .pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@0dacfd662c64cb4ceb16e6cf65a157a8b715b979"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@0dacfd662c64cb4ceb16e6cf65a157a8b715b979)
    ");

    context.assert_installed("uv_public_pypackage", "0.1.0");

    // Update to a newer commit.
    uv_snapshot!(
        context
        .pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389")
        .arg("--refresh"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@0dacfd662c64cb4ceb16e6cf65a157a8b715b979)
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    context.assert_installed("uv_public_pypackage", "0.1.0");
}

/// Install a package from a public GitHub repository at a ref that does not exist
#[test]
#[cfg(feature = "test-git")]
fn install_git_public_https_missing_branch_or_tag() {
    // Windows does not style the command the same as Unix, so we must omit it from the snapshot
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION)
        .with_filter(("`.*/git(.exe)? fetch .*`", "`git fetch [...]`"))
        .with_filter(("exit status", "exit code"));

    uv_snapshot!(context.filters(), context.pip_install()
        // 2.0.0 does not exist
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@2.0.0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@2.0.0`
      cause: Git operation failed
      cause: failed to clone into: [CACHE_DIR]/git-[VERSION]/db/8dab139913c4b566
      cause: failed to fetch branch or tag `2.0.0`
      cause: process didn't exit successfully: `git fetch [...]` (exit code: 128)
             --- stderr
             fatal: couldn't find remote ref refs/tags/2.0.0
    ");
}

#[tokio::test]
#[cfg(feature = "test-git")]
async fn install_git_full_commit_skips_github_api() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.dependency-metadata]]
        name = "uv-public-pypackage"
        version = "0.1.0"
    "#})?;

    let requested_revision = "0dacfd662c64cb4ceb16e6cf65a157a8b715b979";
    let precise = "b270df1a2fb5d012294e9aaf05e7e0bab1e6a389";

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/astral-test/uv-public-pypackage/commits/{requested_revision}"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_string(precise))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("--dry-run")
        .arg("--no-index")
        .arg(format!(
            "uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@{requested_revision}"
        ))
        .env(EnvVars::UV_GITHUB_FAST_PATH_URL, server.uri()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Would download 1 package
    Would install 1 package
     + uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@0dacfd662c64cb4ceb16e6cf65a157a8b715b979
    ");

    Ok(())
}

#[tokio::test]
#[cfg(feature = "test-git")]
async fn install_git_public_github_fast_path_percent_encoded_ref() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.dependency-metadata]]
        name = "uv-public-pypackage"
        version = "0.1.0"
    "#})?;

    let server = MockServer::start().await;

    // An unencoded fragment can select an existing branch with a different commit.
    Mock::given(method("GET"))
        .and(path("/astral-test/uv-public-pypackage/commits/feature/foo"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("0dacfd662c64cb4ceb16e6cf65a157a8b715b979"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/astral-test/uv-public-pypackage/commits/feature/foo%23bar%25baz",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("b270df1a2fb5d012294e9aaf05e7e0bab1e6a389"),
        )
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("--dry-run")
        .arg("--no-index")
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@feature/foo%23bar%25baz")
        .env(EnvVars::UV_GITHUB_FAST_PATH_URL, server.uri()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Would download 1 package
    Would install 1 package
     + uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389
    ");

    Ok(())
}

#[tokio::test]
#[cfg(feature = "test-git")]
async fn install_git_public_rate_limited_by_github_rest_api_403_response() {
    let context = uv_test::test_context!("3.12");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage")
        .env(EnvVars::UV_GITHUB_FAST_PATH_URL, server.uri()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");
}

#[tokio::test]
#[cfg(feature = "test-git")]
async fn install_git_public_rate_limited_by_github_rest_api_429_response() {
    use uv_client::DEFAULT_RETRIES;

    let context = uv_test::test_context!("3.12");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1 + u64::from(DEFAULT_RETRIES)) // Middleware retries on 429 by default
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage")
        .env(EnvVars::UV_GITHUB_FAST_PATH_URL, server.uri())
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");
}

/// Install a package from a public GitHub repository at a ref that does not exist
#[test]
#[cfg(feature = "test-git")]
fn install_git_public_https_missing_commit() {
    // Windows does not style the command the same as Unix, so we must omit it from the snapshot
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION)
        .with_filter(("`.*/git(.exe)? fetch .*`", "`git fetch [...]`"))
        .with_filter(("exit status", "exit code"))
        // There are flakes on Windows where this irrelevant error is appended
        .with_filter((
            "fatal: unable to write response end packet: Broken pipe\n",
            "",
        ));

    uv_snapshot!(context.filters(), context.pip_install()
        // 2.0.0 does not exist
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@79a935a7a1a0ad6d0bdf72dce0e16cb0a24a1b3b")
        , @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@79a935a7a1a0ad6d0bdf72dce0e16cb0a24a1b3b`
      cause: Git operation failed
      cause: failed to clone into: [CACHE_DIR]/git-[VERSION]/db/8dab139913c4b566
      cause: failed to fetch commit `79a935a7a1a0ad6d0bdf72dce0e16cb0a24a1b3b`
      cause: process didn't exit successfully: `git fetch [...]` (exit code: 128)
             --- stderr
             fatal: remote error: upload-pack: not our ref 79a935a7a1a0ad6d0bdf72dce0e16cb0a24a1b3b
    ");
}

#[test]
#[cfg(feature = "test-git")]
fn install_git_public_https_exact_commit() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    // `uv pip install` a Git dependency with an exact commit.
    uv_snapshot!(context.filters(), context.pip_install()
        // Normally Updating/Updated notifications are suppressed in tests (because their order can
        // be nondeterministic), but here that's exactly what we want to test for.
        .env_remove(EnvVars::UV_INTERNAL__TEST_NO_CLI_PROGRESS)
        // Whether fetching happens during resolution or later depends on whether the GitHub fast
        // path is taken, which isn't reliable. Disable it, so that we get a stable order of events
        // here.
        .env(EnvVars::UV_NO_GITHUB_FAST_PATH, "true")
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389")
        , @"
    exit_code: 0 (success)
    ----- stderr -----
       Updating https://github.com/astral-test/uv-public-pypackage (b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
        Updated https://github.com/astral-test/uv-public-pypackage (b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    Resolved 1 package in [TIME]
       Building uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389
          Built uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    // Run the exact same command again, with that commit now in cache.
    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_INTERNAL__TEST_NO_CLI_PROGRESS)
        .env(EnvVars::UV_NO_GITHUB_FAST_PATH, "true")
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389")
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");
}

/// Install a package from a private GitHub repository using a PAT
#[test]
#[cfg(all(not(windows), feature = "test-git"))]
fn install_git_private_https_pat() {
    use uv_test::decode_token;

    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let token = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);
    let package = format!(
        "uv-private-pypackage@ git+https://{token}@github.com/astral-test/uv-private-pypackage"
    );

    uv_snapshot!(context.filters(), context.pip_install().arg(package)
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-private-pypackage==0.1.0 (from git+https://****@github.com/astral-test/uv-private-pypackage@d780faf0ac91257d4d5a4f0c5a0e4509608c0071)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Install a package from a private GitHub repository using a PAT
/// Include a public GitHub repository too, to ensure that the authentication is not erroneously copied over.
#[test]
#[cfg(all(not(windows), feature = "test-git"))]
fn install_git_private_https_pat_mixed_with_public() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let token = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);

    let package = format!(
        "uv-private-pypackage @ git+https://{token}@github.com/astral-test/uv-private-pypackage"
    );

    uv_snapshot!(context.filters(), context.pip_install().arg(package).arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage"),
    @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + uv-private-pypackage==0.1.0 (from git+https://****@github.com/astral-test/uv-private-pypackage@d780faf0ac91257d4d5a4f0c5a0e4509608c0071)
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Install packages from multiple private GitHub repositories with separate PATS
#[test]
#[cfg(all(not(windows), feature = "test-git"))]
fn install_git_private_https_multiple_pat() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let token_1 = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);
    let token_2 = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN_2);

    let package_1 = format!(
        "uv-private-pypackage @ git+https://{token_1}@github.com/astral-test/uv-private-pypackage"
    );
    let package_2 = format!(
        "uv-private-pypackage-2 @ git+https://{token_2}@github.com/astral-test/uv-private-pypackage-2"
    );

    uv_snapshot!(context.filters(), context.pip_install().arg(package_1).arg(package_2)
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + uv-private-pypackage==0.1.0 (from git+https://****@github.com/astral-test/uv-private-pypackage@d780faf0ac91257d4d5a4f0c5a0e4509608c0071)
     + uv-private-pypackage-2==0.1.0 (from git+https://****@github.com/astral-test/uv-private-pypackage-2@45c0bec7365710f09b1f4dbca61c86dde9537e4e)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Install a package from a private GitHub repository at a specific commit using a PAT
#[test]
#[cfg(feature = "test-git")]
fn install_git_private_https_pat_at_ref() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let token = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);

    let mut filters = context.filters();
    filters.push((r"git\+https://", ""));

    // A user is _required_ on Windows
    let user = if cfg!(windows) {
        filters.push((r"git:", ""));
        "git:"
    } else {
        ""
    };

    let package = format!(
        "uv-private-pypackage @ git+https://{user}{token}@github.com/astral-test/uv-private-pypackage@6c09ce9ae81f50670a60abd7d95f30dd416d00ac"
    );
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(package), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-private-pypackage==0.1.0 (from git+https://****@github.com/astral-test/uv-private-pypackage@6c09ce9ae81f50670a60abd7d95f30dd416d00ac)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Install a package from a private GitHub repository using a PAT and username
/// An arbitrary username is supported when using a PAT.
#[test]
#[cfg(feature = "test-git")]
fn install_git_private_https_pat_and_username() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION).with_unset_git_credential_helper();
    let token = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);
    let user = "astral-test-bot";

    uv_snapshot!(context.filters(), context.pip_install().arg(format!("uv-private-pypackage @ git+https://{user}:{token}@github.com/astral-test/uv-private-pypackage"))
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-private-pypackage==0.1.0 (from git+https://astral-test-bot:****@github.com/astral-test/uv-private-pypackage@d780faf0ac91257d4d5a4f0c5a0e4509608c0071)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Install a package from a private GitHub repository using a PAT
#[test]
#[cfg(all(not(windows), feature = "test-git"))]
fn install_git_private_https_pat_not_authorized() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION)
        .with_filter(("`.*/git fetch (.*)`", "`git fetch $1`"));

    // A revoked token
    let token = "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";

    // We provide a username otherwise (since the token is invalid), the git cli will prompt for a password
    // and hang the test
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("uv-private-pypackage @ git+https://git:{token}@github.com/astral-test/uv-private-pypackage"))
        , @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `uv-private-pypackage @ git+https://git:****@github.com/astral-test/uv-private-pypackage`
      cause: Git operation failed
      cause: failed to clone into: [CACHE_DIR]/git-[VERSION]/db/8401f5508e3e612d
      cause: process didn't exit successfully: `git fetch --force --update-head-ok 'https://git:****@github.com/astral-test/uv-private-pypackage' '+HEAD:refs/remotes/origin/HEAD'` (exit status: 128)
             --- stderr
             remote: Invalid username or token. Password authentication is not supported for Git operations.
             fatal: Authentication failed for 'https://github.com/astral-test/uv-private-pypackage/'
    ");
}

/// Install a package from a private GitHub repository using a PAT
/// Does not use `git`, instead installs a distribution artifact.
/// Include a public GitHub repository too, to ensure that the authentication is not erroneously copied over.
#[test]
#[cfg(not(windows))]
fn install_github_artifact_private_https_pat_mixed_with_public() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let token = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);

    let private_package = format!(
        "uv-private-pypackage @ https://{token}@raw.githubusercontent.com/astral-test/uv-private-pypackage/main/dist/uv_private_pypackage-0.1.0-py3-none-any.whl"
    );
    let public_package = "uv-public-pypackage @ https://raw.githubusercontent.com/astral-test/uv-public-pypackage/main/dist/uv_public_pypackage-0.1.0-py3-none-any.whl";

    uv_snapshot!(context.filters(), context.pip_install().arg(private_package).arg(public_package),
    @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + uv-private-pypackage==0.1.0 (from https://****@raw.githubusercontent.com/astral-test/uv-private-pypackage/main/dist/uv_private_pypackage-0.1.0-py3-none-any.whl)
     + uv-public-pypackage==0.1.0 (from https://raw.githubusercontent.com/astral-test/uv-public-pypackage/main/dist/uv_public_pypackage-0.1.0-py3-none-any.whl)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Install packages from multiple private GitHub repositories with separate PATS
/// Does not use `git`, instead installs a distribution artifact.
#[test]
#[cfg(not(windows))]
fn install_github_artifact_private_https_multiple_pat() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);
    let token_1 = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN);
    let token_2 = decode_token(uv_test::READ_ONLY_GITHUB_TOKEN_2);

    let package_1 = format!(
        "uv-private-pypackage @ https://astral-test-bot:{token_1}@raw.githubusercontent.com/astral-test/uv-private-pypackage/main/dist/uv_private_pypackage-0.1.0-py3-none-any.whl"
    );
    let package_2 = format!(
        "uv-private-pypackage-2 @ https://astral-test-bot:{token_2}@raw.githubusercontent.com/astral-test/uv-private-pypackage-2/main/dist/uv_private_pypackage_2-0.1.0-py3-none-any.whl"
    );

    uv_snapshot!(context.filters(), context.pip_install().arg(package_1).arg(package_2)
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + uv-private-pypackage==0.1.0 (from https://astral-test-bot:****@raw.githubusercontent.com/astral-test/uv-private-pypackage/main/dist/uv_private_pypackage-0.1.0-py3-none-any.whl)
     + uv-private-pypackage-2==0.1.0 (from https://astral-test-bot:****@raw.githubusercontent.com/astral-test/uv-private-pypackage-2/main/dist/uv_private_pypackage_2-0.1.0-py3-none-any.whl)
    ");

    context.assert_installed("uv_private_pypackage", "0.1.0");
}

/// Fail to a package from a private GitHub repository using interactive authentication
/// It should fail gracefully, instead of silently hanging forever
/// Regression test for <https://github.com/astral-sh/uv/issues/5107>
#[test]
#[cfg(feature = "test-git")]
fn install_git_private_https_interactive() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let package = "uv-private-pypackage@ git+https://github.com/astral-test/uv-private-pypackage";

    // The path to a git binary may be arbitrary, filter and replace
    // The trailing space is load bearing, as to not match on false positives
    let filters: Vec<_> = [(r"/([^/\s]+/)*git ", "/usr/bin/git ")]
        .into_iter()
        .chain(context.filters())
        .collect();

    uv_snapshot!(filters, context.pip_install().arg(package)
        , @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `uv-private-pypackage @ git+https://github.com/astral-test/uv-private-pypackage`
      cause: Git operation failed
      cause: failed to clone into: [CACHE_DIR]/git-[VERSION]/db/8401f5508e3e612d
      cause: process didn't exit successfully: `/usr/bin/git fetch --force --update-head-ok 'https://github.com/astral-test/uv-private-pypackage' '+HEAD:refs/remotes/origin/HEAD'` (exit status: 128)
             --- stderr
             fatal: could not read Username for 'https://github.com': terminal prompts disabled
    ");
}

/// Install a package without using pre-built wheels.
#[test]
fn reinstall_no_binary() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("simple/single-package.toml");

    // The first installation should use a pre-built wheel
    let mut command = context.pip_install();
    command
        .arg("a")
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--strict");
    uv_snapshot!(
        command,
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==2.0.0
    "
    );

    context.assert_command("import a").success();

    // Running installation again with `--no-binary` should be a no-op
    // The first installation should use a pre-built wheel
    let mut command = context.pip_install();
    command
        .arg("a")
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--no-binary")
        .arg("a")
        .arg("--strict");
    uv_snapshot!(command, @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    context.assert_command("import a").success();

    // With `--reinstall`, `--no-binary` should have an affect
    let context = context.with_filtered_counts();
    let mut command = context.pip_install();
    command
        .arg("a")
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--no-binary")
        .arg("a")
        .arg("--reinstall-package")
        .arg("a")
        .arg("--strict");
    uv_snapshot!(context.filters(), command, @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     ~ a==2.0.0
    "
    );

    context.assert_command("import a").success();
}

/// Overlapping usage of `--no-binary` and `--only-binary`
#[test]
fn install_no_binary_overrides_only_binary_all() {
    let context = uv_test::test_context!("3.12");

    // The specific `--no-binary` should override the less specific `--only-binary`
    let mut command = context.pip_install();
    command
        .arg("anyio")
        .arg("--only-binary")
        .arg(":all:")
        .arg("--no-binary")
        .arg("idna")
        .arg("--strict");
    uv_snapshot!(
        command,
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// Accept comma-separated values for `--no-binary` (pip compatibility)
#[test]
fn install_no_binary_comma_separated() {
    let context = uv_test::test_context!("3.12");

    // Use comma-separated format for `--no-binary`
    let mut command = context.pip_install();
    command
        .arg("anyio")
        .arg("--no-binary=idna,sniffio")
        .arg("--strict");
    uv_snapshot!(
        command,
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// Disable binaries with an environment variable.
#[test]
fn install_no_binary_env() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("wheels/only-wheels.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("a")
        .env(EnvVars::UV_NO_BINARY, "1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because a==1.0.0 has no source distribution and only a==1.0.0 is available, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: A source distribution is required for `a` because using pre-built wheels is disabled for all packages (i.e., with `--no-binary`)
    ");

    context.assert_not_installed("a");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("a")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "a"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because a==1.0.0 has no source distribution and only a==1.0.0 is available, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: A source distribution is required for `a` because using pre-built wheels is disabled for `a` (i.e., with `--no-binary-package a`)
    ");

    context.assert_not_installed("a");
}

/// Disable builds with an environment variable.
#[test]
fn install_no_build_env() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("wheels/no-wheels.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("a")
        .env(EnvVars::UV_NO_BUILD, "1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because a==1.0.0 has no usable wheels and only a==1.0.0 is available, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: Wheels are required for `a` because building from source is disabled for all packages (i.e., with `--no-build`)
    ");

    context.assert_not_installed("a");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("a")
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because a==1.0.0 has no usable wheels and only a==1.0.0 is available, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: Wheels are required for `a` because building from source is disabled for `a` (i.e., with `--no-build-package a`)
    ");

    context.assert_not_installed("a");
}

/// Overlapping usage of `--no-binary` and `--only-binary`
#[test]
fn install_only_binary_overrides_no_binary_all() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("simple/single-package.toml");

    // The specific `--only-binary` should override the less specific `--no-binary`
    let mut command = context.pip_install();
    command
        .arg("a")
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--no-binary")
        .arg(":all:")
        .arg("--only-binary")
        .arg("a")
        .arg("--strict");
    uv_snapshot!(
        command,
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==2.0.0
    "
    );

    context.assert_command("import a").success();
}

/// Accept comma-separated values for `--only-binary` (pip compatibility)
#[test]
fn install_only_binary_comma_separated() {
    let context = uv_test::test_context!("3.12");

    // Use comma-separated format for `--only-binary`
    let mut command = context.pip_install();
    command
        .arg("anyio")
        .arg("--only-binary=idna,sniffio")
        .arg("--strict");
    uv_snapshot!(
        command,
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// Overlapping usage of `--no-binary` and `--only-binary`
// TODO(zanieb): We should have a better error message here
#[test]
fn install_only_binary_all_and_no_binary_all() {
    let context = uv_test::test_context!("3.12");

    // With both as `:all:` we can't install
    let mut command = context.pip_install();
    command
        .arg("anyio")
        .arg("--no-binary")
        .arg(":all:")
        .arg("--only-binary")
        .arg(":all:")
        .arg("--strict");
    uv_snapshot!(
        command,
        @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because all versions of anyio have no usable wheels and you require anyio, we can conclude that your requirements are unsatisfiable.

    hint: Wheels are required for `anyio` because building from source is disabled for all packages (i.e., with `--no-build`)
    "
    );

    context.assert_command("import anyio").failure();
}

/// Cached registry wheels should respect `--no-build` and `--no-binary`.
#[test]
fn install_build_policy_cache() {
    let context = uv_test::test_context!("3.12");

    // Install a binary distribution.
    uv_snapshot!(
        context.pip_install().arg("idna"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    // Re-create the virtual environment.
    context.venv().arg("--clear").assert().success();

    // Re-install. The distribution should be installed from the cache.
    uv_snapshot!(
        context.pip_install().arg("idna"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    // Re-create the virtual environment.
    context.venv().arg("--clear").assert().success();

    // Install with `--no-binary`. The distribution should be built from source, despite a binary
    // distribution being available in the cache.
    uv_snapshot!(
        context.pip_install().arg("idna").arg("--no-binary").arg(":all:"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    // Re-create the virtual environment.
    context.venv().arg("--clear").assert().success();

    // Re-install with `--no-binary`. The locally built wheel should be reused from the source
    // distribution cache, while the downloaded wheel should remain excluded.
    uv_snapshot!(
        context
            .pip_install()
            .arg("idna")
            .arg("--no-binary")
            .arg(":all:")
            .arg("--offline"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    // Re-create the virtual environment.
    context.venv().arg("--clear").assert().success();

    // Re-install with `--no-build`. The downloaded wheel should be reused from the wheel cache,
    // while the locally built wheel should remain excluded.
    uv_snapshot!(
        context
            .pip_install()
            .arg("idna")
            .arg("--no-build")
            .arg("--offline"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );
}

/// A cached wheel uploaded after the cutoff must not replace the source distribution
/// selected by the resolver.
#[cfg(feature = "test-universal")]
#[test]
fn exclude_newer_does_not_reuse_cached_wheel() -> Result<()> {
    let server = PackseServer::from_inline_toml(indoc! {r#"
        [packages.a.versions."1.0.0"]
        sdist = { upload_time = "2024-03-24T00:00:00Z" }
        wheel = { upload_time = "2024-03-24T12:00:00Z" }
    "#})?;
    let context = uv_test::test_context!("3.12");

    // Cache the published wheel, then clear the environment but keep the cache.
    context
        .pip_install()
        .arg("a")
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--only-binary")
        .arg(":all:")
        .assert()
        .success();
    context.reset_venv();

    // The cutoff falls between the two uploads, so we must prepare a wheel from the source.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("a")
        .arg("--index-url").arg(server.index_url())
        .arg("--exclude-newer").arg("2024-03-24T06:00:00Z"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0
    ");

    Ok(())
}

/// Respect `--only-binary` flags in `requirements.txt`
#[test]
fn only_binary_requirements_txt() {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt
        .write_str(indoc! {r"
        django_allauth==0.51.0
        --only-binary django_allauth
        "
        })
        .unwrap();

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because django-allauth==0.51.0 has no usable wheels and you require django-allauth==0.51.0, we can conclude that your requirements are unsatisfiable.

    hint: Wheels are required for `django-allauth` because building from source is disabled for `django-allauth` (i.e., with `--no-build-package django-allauth`)
    "
    );
}

/// `--only-binary` does not apply to editable requirements
#[test]
fn only_binary_editable() {
    let context = uv_test::test_context!("3.12");

    // Install the editable package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--only-binary")
        .arg(":all:")
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/anyio_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.3.0+foo (from file://[WORKSPACE]/test/packages/anyio_local)
    "
    );
}

/// `--only-binary` does not apply to editable requirements that depend on each other
#[test]
fn only_binary_dependent_editables() {
    let context = uv_test::test_context!("3.12");
    let root_path = context
        .workspace_root
        .join("test/packages/dependent_locals");

    // Install the editable package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--only-binary")
        .arg(":all:")
        .arg("-e")
        .arg(root_path.join("first_local"))
        .arg("-e")
        .arg(root_path.join("second_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
     + second-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/second_local)
    "
    );
}

/// `--only-binary` does not apply to editable requirements, with a `setup.py` config
#[test]
fn only_binary_editable_setup_py() {
    let context = uv_test::test_context!("3.12");

    // Install the editable package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--only-binary")
        .arg(":all:")
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/setup_py_editable")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 8 packages in [TIME]
    Installed 8 packages in [TIME]
     + anyio==4.3.0
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==1.0.4
     + httpx==0.27.0
     + idna==3.6
     + setup-py-editable==0.0.1 (from file://[WORKSPACE]/test/packages/setup_py_editable)
     + sniffio==1.3.1
    "
    );
}

/// We should not recommend `--prerelease=allow` in source distribution build failures, since we
/// don't propagate the `--prerelease` flag to the source distribution build regardless.
#[test]
fn no_prerelease_hint_source_builds() -> Result<()> {
    // Use an explicit UTC timestamp so the snapshot is stable across host time zones.
    let context = uv_test::test_context!("3.12").with_exclude_newer("2018-10-09T00:00:00Z");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []

        [build-system]
        requires = ["setuptools>=40.8.0"]
        build-backend = "setuptools.build_meta"
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install().arg("."), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `project @ file://[TEMP_DIR]/`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because only setuptools<=40.4.3 is available and you require setuptools>=40.8.0, we can conclude that your requirements are unsatisfiable.

    hint: `setuptools` was filtered by `exclude-newer` to only include packages uploaded before 2018-10-09T00:00:00Z. The latest version satisfying the requirement is v69.2.0, published at 2024-03-13T11:20:54.103Z. Consider using `exclude-newer-package` to override the cutoff for this package.
    "
    );

    Ok(())
}

#[test]
fn cache_priority() {
    let context = uv_test::test_context!("3.12");

    // Install a specific `idna` version.
    uv_snapshot!(
        context.pip_install().arg("idna==3.6"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    // Install a lower `idna` version.
    uv_snapshot!(
        context.pip_install().arg("idna==3.0"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - idna==3.6
     + idna==3.0
    "
    );

    // Re-create the virtual environment.
    context.venv().arg("--clear").assert().success();

    // Install `idna` without a version specifier.
    uv_snapshot!(
        context.pip_install().arg("idna"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );
}

/// Install a package into a virtual environment, and ensuring that the executable permissions
/// are retained.
///
/// This test uses the default link semantics. (On macOS, this is `clone`.)
#[test]
fn install_executable() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("pylint==3.0.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + astroid==3.0.3
     + dill==0.3.8
     + isort==5.13.2
     + mccabe==0.7.0
     + platformdirs==4.2.0
     + pylint==3.0.0
     + tomlkit==0.12.4
    "
    );

    // Verify that `pylint` is executable.
    let executable = context
        .venv
        .join(if cfg!(windows) { "Scripts" } else { "bin" })
        .join(format!("pylint{}", std::env::consts::EXE_SUFFIX));
    Command::new(executable).arg("--version").assert().success();
}

/// Install a package into a virtual environment using copy semantics, and ensure that the
/// executable permissions are retained.
#[test]
fn install_executable_copy() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("pylint==3.0.0")
        .arg("--link-mode")
        .arg("copy"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + astroid==3.0.3
     + dill==0.3.8
     + isort==5.13.2
     + mccabe==0.7.0
     + platformdirs==4.2.0
     + pylint==3.0.0
     + tomlkit==0.12.4
    "
    );

    // Verify that `pylint` is executable.
    let executable = context
        .venv
        .join(if cfg!(windows) { "Scripts" } else { "bin" })
        .join(format!("pylint{}", std::env::consts::EXE_SUFFIX));
    Command::new(executable).arg("--version").assert().success();
}

/// With `LongPathsEnabled=0`, `uv pip install jupyterlab-widgets==3.0.16` can fail when its nested
/// frontend assets exceed `MAX_PATH` under the virtual environment. See astral-sh/uv#21611.
///
/// Lifting the Win32 path limit requires both the machine-wide registry setting and the process's
/// `longPathAware` manifest declaration. It is not a filesystem or volume option, so a separate
/// drive cannot isolate it. Remove the manifest opt-in from a private copy of `uv.exe` to reproduce
/// the same legacy limit without changing registry state used by concurrent tests.
///
/// Use a small generated wheel for the two relevant path shapes. Force copy mode to exercise the
/// affected installation path regardless of whether the cache and virtual environment can be linked.
#[cfg(windows)]
#[test]
fn install_copy_long_paths() -> Result<()> {
    let bin_dir = tempfile::tempdir()?;
    let uv_bin = bin_dir.path().join("uv.exe");
    let mut bytes = fs::read(get_bin!())?;

    // Limit the change to uv's primary application manifest, leaving the embedded trampoline
    // manifests alone. Replace the element with whitespace to keep the PE resource offsets unchanged.
    let identity = br#"<assemblyIdentity name="uv""#;
    let manifest = bytes
        .windows(identity.len())
        .position(|candidate| candidate == identity)
        .context("uv's application manifest is missing")?;
    let end = bytes[manifest..]
        .windows(b"</assembly>".len())
        .position(|candidate| candidate == b"</assembly>")
        .context("uv's application manifest is incomplete")?;
    let setting = br#"<longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>"#;
    let setting_start = bytes[manifest..manifest + end]
        .windows(setting.len())
        .position(|candidate| candidate == setting)
        .context("uv's long-path opt-in is missing")?
        + manifest;
    bytes[setting_start..setting_start + setting.len()].fill(b' ');
    fs::write(&uv_bin, bytes)?;

    allow_duplicates! {
        for file in [
            format!("long_paths/{}.txt", "a".repeat(220)),
            format!("long_paths/{}/{}/{}/data.txt", "b".repeat(80), "c".repeat(80), "d".repeat(80)),
        ] {
            let context = TestContext::new_with_bin("3.10", uv_bin.clone());
            let destination = context.site_packages().join(&file);
            assert!(destination.as_os_str().encode_wide().count() > 260);
            let (filename, wheel) = WheelBuilder::new(&"long-paths".parse()?, &"1.0.0".parse()?)
                .files(&[(&file, "data")])
                .build();
            fs::write(context.temp_dir.join(&filename), wheel)?;

            // Both the destination and the temporary-file path can exceed MAX_PATH. Neither
            // should require the long-path opt-in; see astral-sh/uv#21611.
            uv_snapshot!(context.filters(), context.pip_install()
                .arg("--no-index")
                .arg("--link-mode")
                .arg("copy")
                .arg(&filename), @"
            exit_code: 0 (success)
            ----- stderr -----
            Resolved 1 package in [TIME]
            Prepared 1 package in [TIME]
            Installed 1 package in [TIME]
             + long-paths==1.0.0 (from file://[TEMP_DIR]/long_paths-1.0.0-py3-none-any.whl)
            ");
            assert_eq!(context.read(&destination), "data");
        }
        Ok::<(), anyhow::Error>(())
    }?;

    Ok(())
}

/// Install a package into a virtual environment using hardlink semantics, and ensure that the
/// executable permissions are retained.
#[test]
fn install_executable_hardlink() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("pylint==3.0.0")
        .arg("--link-mode")
        .arg("hardlink"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + astroid==3.0.3
     + dill==0.3.8
     + isort==5.13.2
     + mccabe==0.7.0
     + platformdirs==4.2.0
     + pylint==3.0.0
     + tomlkit==0.12.4
    "
    );

    // Verify that `pylint` is executable.
    let executable = context
        .venv
        .join(if cfg!(windows) { "Scripts" } else { "bin" })
        .join(format!("pylint{}", std::env::consts::EXE_SUFFIX));
    Command::new(executable).arg("--version").assert().success();
}

/// Install a package into a virtual environment using clone semantics, and ensure that the
/// executable permissions are retained.
///
/// Requires `UV_INTERNAL__TEST_COW_FS`.
///
/// See: <https://github.com/astral-sh/uv/issues/18181>
#[test]
fn install_executable_clone() -> anyhow::Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_cow_fs()? else {
        return Ok(());
    };
    let Some(context) = context.with_working_dir_on_cow_fs()? else {
        return Ok(());
    };
    context.venv().assert().success();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(context.workspace_root.join("test/packages/executable_file"))
        .arg("--link-mode")
        .arg("clone"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + executable-file==1.0.0 (from file://[WORKSPACE]/test/packages/executable_file)
    "
    );

    // Verify that the executable file inside the package retained its execute
    // permission after being cloned. On Linux, `ioctl_ficlone` only clones data
    // blocks without preserving metadata, so permissions must be copied separately.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = context
            .site_packages()
            .join("executable_file")
            .join("bin")
            .join("run.sh");
        let mode = fs_err::metadata(&script)?.permissions().mode();
        assert!(
            mode & 0o111 != 0,
            "Expected executable permissions on {}, got {:o}",
            script.display(),
            mode
        );
    }

    Ok(())
}

/// Install a package from the command line into a virtual environment, ignoring its dependencies.
#[test]
fn no_deps() {
    let context = uv_test::test_context!("3.12");

    // Install Flask.
    uv_snapshot!(context.pip_install()
        .arg("Flask")
        .arg("--no-deps")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + flask==3.0.2
    warning: The package `flask` requires `werkzeug>=3.0.0`, but it's not installed
    warning: The package `flask` requires `jinja2>=3.1.2`, but it's not installed
    warning: The package `flask` requires `itsdangerous>=2.1.2`, but it's not installed
    warning: The package `flask` requires `click>=8.1.3`, but it's not installed
    warning: The package `flask` requires `blinker>=1.6.2`, but it's not installed
    "
    );

    context.assert_command("import flask").failure();
}

/// Ignore unsatisfied dependencies when checking an installed package with `--no-deps`, while
/// retaining diagnostics in strict mode.
#[test]
fn no_deps_installed() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = indoc! {"
        Wheel-Version: 1.0
        Root-Is-Purelib: true
        Tag: py3-none-any
    "};
    let parent = context.site_packages().join("parent-1.0.0.dist-info");
    fs::create_dir_all(&parent)?;
    fs::write(parent.join("WHEEL"), wheel)?;
    fs::write(
        parent.join("METADATA"),
        indoc! {"
            Metadata-Version: 2.1
            Name: parent
            Version: 1.0.0
            Requires-Dist: child>=2
        "},
    )?;

    // The missing dependency should not cause resolution when dependencies are disabled.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("parent")
        .arg("--no-deps")
        .arg("--no-index"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    // Strict mode must still report missing dependencies after the installation check.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("parent")
        .arg("--no-deps")
        .arg("--no-index")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    warning: The package `parent` requires `child>=2`, but it's not installed
    ");

    // Without `--no-deps`, the missing dependency must still trigger resolution.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("parent")
        .arg("--no-index"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because child was not found in the provided package locations and parent==1.0.0 depends on child>=2, we can conclude that parent==1.0.0 cannot be used.
             And because parent was not found in the provided package locations and you require parent, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    ");

    let child = context.site_packages().join("child-1.0.0.dist-info");
    fs::create_dir_all(&child)?;
    fs::write(child.join("WHEEL"), wheel)?;
    fs::write(
        child.join("METADATA"),
        indoc! {"
            Metadata-Version: 2.1
            Name: child
            Version: 1.0.0
        "},
    )?;

    // Incompatible installed dependencies should likewise be diagnosed without resolution.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("parent")
        .arg("--no-deps")
        .arg("--no-index")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    warning: The package `parent` requires `child>=2`, but `1.0.0` is installed
    ");

    // Constraints on direct requirements must still be checked with dependencies disabled.
    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("parent==2.0.0")?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("parent==1.0.0")
        .arg("--no-deps")
        .arg("--no-index")
        .arg("--constraint")
        .arg("constraints.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because you require parent==1.0.0 and parent==2.0.0, we can conclude that your requirements are unsatisfiable.
    ");

    Ok(())
}

/// Install an editable package from the command line into a virtual environment, ignoring its
/// dependencies.
#[test]
fn no_deps_editable() {
    let context = uv_test::test_context!("3.12");

    // Install the editable version of Black. This should remove the registry-based version.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable[dev]")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    "
    );

    context.assert_command("import black").success();
    context.assert_command("import aiohttp").failure();
}

/// Avoid downgrading already-installed packages when `--upgrade` is provided.
#[test]
fn install_no_downgrade() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a local package named `idna`.
    let idna = context.temp_dir.child("idna");
    idna.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "idna"
        version = "1000"
        requires-python = ">=3.12"
        dependencies = []

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    idna.child("src")
        .child("idna")
        .child("__init__.py")
        .touch()?;

    // Install the local `idna`.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("./idna"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==1000 (from file://[TEMP_DIR]/idna)
    "
    );

    // Install `anyio`, which depends on `idna`.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + anyio==4.3.0
     + sniffio==1.3.1
    "
    );

    // Install `anyio` with `--upgrade`, which should retain the local `idna`.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-U")
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Checked 3 packages in [TIME]
    "
    );

    // An unrelated distribution should not be inspected when all resolved packages will be
    // reinstalled.
    let unrelated = context.site_packages().join("unrelated-1.0.0.dist-info");
    fs::create_dir_all(&unrelated)?;
    fs::write(unrelated.join("direct_url.json"), "invalid")?;

    // Install `anyio` with `--reinstall`, which should downgrade `idna`.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--reinstall")
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Uninstalled 3 packages in [TIME]
    Installed 3 packages in [TIME]
     ~ anyio==4.3.0
     - idna==1000 (from file://[TEMP_DIR]/idna)
     + idna==3.6
     ~ sniffio==1.3.1
    "
    );

    Ok(())
}

/// Upgrade a package.
#[test]
fn install_upgrade() {
    let context = uv_test::test_context!("3.12");

    // Install an old version of anyio and httpcore.
    uv_snapshot!(context.pip_install()
        .arg("anyio==3.6.2")
        .arg("httpcore==0.16.3")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 6 packages in [TIME]
    Prepared 6 packages in [TIME]
    Installed 6 packages in [TIME]
     + anyio==3.6.2
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==0.16.3
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();

    // Upgrade anyio.
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--upgrade-package")
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - anyio==3.6.2
     + anyio==4.3.0
    "
    );

    // Upgrade anyio again, should not reinstall.
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--upgrade-package")
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Checked 3 packages in [TIME]
    "
    );

    // Install httpcore, request anyio upgrade should not reinstall
    uv_snapshot!(context.pip_install()
        .arg("httpcore")
        .arg("--upgrade-package")
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 6 packages in [TIME]
    Checked 6 packages in [TIME]
    "
    );

    // Upgrade httpcore with global flag
    uv_snapshot!(context.pip_install()
        .arg("httpcore")
        .arg("--upgrade"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - httpcore==0.16.3
     + httpcore==1.0.4
    "
    );
}

/// `--upgrade` takes precedence over `upgrade-package` in configuration.
#[test]
fn install_upgrade_overrides_configured_upgrade_package() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Install old versions of two packages.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio==3.6.2")
        .arg("httpcore==0.16.3"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 6 packages in [TIME]
    Prepared 6 packages in [TIME]
    Installed 6 packages in [TIME]
     + anyio==3.6.2
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==0.16.3
     + idna==3.6
     + sniffio==1.3.1
    ");

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml.write_str(indoc! {r#"
        [pip]
        upgrade-package = ["anyio"]
    "#})?;

    // Upgrade both packages, including `httpcore`, which is not selected in the configuration.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("httpcore")
        .arg("--upgrade"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 6 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==3.6.2
     + anyio==4.3.0
     - httpcore==0.16.3
     + httpcore==1.0.4
    ");

    Ok(())
}

/// Install a package from a `requirements.txt` file, with a `constraints.txt` file.
#[test]
fn install_constraints_txt() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.7.0")?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("idna<3.4")?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("requirements.txt")
            .arg("--constraint")
            .arg("constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + idna==3.3
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Install a package from a `requirements.txt` file, with a `constraints.txt` file.
#[test]
#[expect(clippy::disallowed_types)]
fn install_constraints_txt_from_stdin() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.7.0")?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("idna<3.4")?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("requirements.txt")
            .arg("--constraint")
            .arg("-")
            .stdin(std::fs::File::open(constraints_txt)?), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + idna==3.3
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Check that `tool.uv.constraint-dependencies` in `pyproject.toml` is respected.
#[test]
fn install_constraints_from_pyproject() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
    name = "example"
    version = "0.0.0"
    dependencies = [
      "anyio==3.7.0"
    ]

    [tool.uv]
    constraint-dependencies = [
      "idna<3.4"
    ]
    "#,
    )?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("pyproject.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + idna==3.3
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Install a package from a `requirements.txt` file, with an inline constraint.
#[test]
fn install_constraints_inline() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirementstxt = context.temp_dir.child("requirements.txt");
    requirementstxt.write_str(indoc! {"
        anyio==3.7.0
        -c constraints.txt
    "})?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("idna<3.4")?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + idna==3.3
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Install a package from a `constraints.txt` file on a remote http server.
#[test]
fn install_constraints_remote() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
            .arg("-c")
            .arg("https://raw.githubusercontent.com/apache/airflow/constraints-2-6/constraints-3.11.txt")
            .arg("typing_extensions>=4.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + typing-extensions==4.7.1
    "
    ); // would yield typing-extensions==4.8.2 without constraint file
}

/// Install a package from a `requirements.txt` file, with an inline constraint, which points
/// to a remote http server.
#[test]
fn install_constraints_inline_remote() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirementstxt = context.temp_dir.child("requirements.txt");
    requirementstxt.write_str(indoc! {"
        typing-extensions>=4.0
        -c https://raw.githubusercontent.com/apache/airflow/constraints-2-6/constraints-3.11.txt
    "})?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + typing-extensions==4.7.1
    " // would yield typing-extensions==4.8.2 without constraint file
    );

    Ok(())
}

/// Constrain a package that's included via an extra.
#[test]
fn install_constraints_extra() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("flask[dotenv]")?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("python-dotenv==1.0.0")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("-c")
        .arg("constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 8 packages in [TIME]
    Installed 8 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + python-dotenv==1.0.0
     + werkzeug==3.0.1
    "
    );

    Ok(())
}

#[test]
fn install_constraints_respects_offline_mode() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
            .arg("--offline")
            .arg("-r")
            .arg("http://example.com/requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Network connectivity is disabled, but a remote requirements file was requested: http://example.com/requirements.txt
    "
    );
}

#[test]
#[cfg(feature = "test-git")]
fn install_git_source_respects_offline_mode() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
            .arg("--offline")
            .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage`
      cause: Git operation failed
      cause: failed to clone into: [CACHE_DIR]/git-[VERSION]/db/8dab139913c4b566
      cause: Remote Git fetches are not allowed because network connectivity is disabled (i.e., with `--offline`)
    "
    );
}

/// Transitive pre-releases should be enabled when resolving isolated build requirements.
#[test]
fn build_transitive_prerelease() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-package-only-prereleases-in-range.toml");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["a", "setuptools"]
        build-backend = "setuptools.build_meta"
    "#})?;

    let mut command = context.pip_install();
    command.arg("--index-url").arg(server.index_url()).arg(".");
    command.env_remove(EnvVars::UV_EXCLUDE_NEWER);

    uv_snapshot!(
        context.filters(),
        command,
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    Ok(())
}

/// `--prerelease=explicit` should not fall back to a pre-release without a direct pre-release
/// specifier.
#[test]
fn explicit_prerelease_does_not_fall_back_if_necessary() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/package-only-prereleases-in-range.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=explicit")
        .arg("a>0.1.0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because only a<=0.1.0 is available and you require a>0.1.0, we can conclude that your requirements are unsatisfiable.

    hint: Pre-releases are available for `a` in the requested range (e.g., 1.0.0a1), but pre-releases weren't enabled (try: `--prerelease=allow`)
    ");
}

/// `--prerelease=explicit` should allow a pre-release for a direct requirement with a pre-release
/// specifier.
#[test]
fn explicit_prerelease_allows_direct_marker() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new(
        "prereleases/package-prerelease-specified-only-prerelease-available.toml",
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=explicit")
        .arg("a>=0.1.0a1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==0.3.0a1
    ");

    context.assert_installed("a", "0.3.0a1");
}

/// `--prerelease=explicit` should prefer a stable release over a newer pre-release for a direct
/// requirement with a pre-release specifier.
#[test]
fn explicit_prerelease_prefers_stable_for_direct_marker() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/package-prerelease-specified-mixed-available.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=explicit")
        .arg("a>=0.1.0a1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==0.3.0
    ");

    context.assert_installed("a", "0.3.0");
}

/// `unsafe-first-match` should prefer a compatible pre-release on the first index over a stable
/// release on a later index, while `unsafe-best-match` should prefer the stable release globally.
#[test]
fn prerelease_index_strategy_ordering() {
    let private = PackseServer::new("prereleases/package-only-prereleases.toml");
    let public = PackseServer::new("prereleases/package-stable-prerelease-candidates.toml");

    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(public.index_url())
        .arg("--extra-index-url")
        .arg(private.index_url())
        .arg("--index-strategy=unsafe-first-match")
        .arg("a>=1.0.0a1,<2"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0a1
    ");
    context.assert_installed("a", "1.0.0a1");

    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(public.index_url())
        .arg("--extra-index-url")
        .arg(private.index_url())
        .arg("--index-strategy=unsafe-best-match")
        .arg("a>=1.0.0a1,<2"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0
    ");
    context.assert_installed("a", "1.0.0");
}

/// `--prerelease=explicit` should not allow a pre-release based only on a transitive pre-release
/// specifier.
#[test]
fn explicit_prerelease_disallows_transitive_marker() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-prerelease-and-stable-dependency.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=explicit")
        .arg("a")
        .arg("b"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of c==2.0.0b1 and all versions of a depend on c==2.0.0b1, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: `c` was requested with a pre-release marker (e.g., c==2.0.0b1), but pre-releases weren't enabled (try: `--prerelease=allow`)
    ");
}

/// Package-specific policies can allow a transitive pre-release while keeping other packages
/// subject to the global policy.
#[test]
fn prerelease_package_allows_transitive_prerelease() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-prerelease-and-stable-dependency.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=disallow")
        .arg("--prerelease-package")
        .arg("c=allow")
        .arg("a")
        .arg("b"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + a==1.0.0
     + b==1.0.0
     + c==2.0.0b1
    ");

    context.assert_installed("c", "2.0.0b1");
}

/// Package-specific policies can tighten a globally permissive pre-release policy.
#[test]
fn prerelease_package_disallows_transitive_prerelease() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-prerelease-and-stable-dependency.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=allow")
        .arg("--prerelease-package")
        .arg("c=disallow")
        .arg("a")
        .arg("b"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of c==2.0.0b1 and all versions of a depend on c==2.0.0b1, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: `c` was requested with a pre-release marker (e.g., c==2.0.0b1), but pre-releases weren't enabled (try: `--prerelease-package c=allow`)
    ");

    context.assert_not_installed("c");
}

/// Command-line package policies merge with top-level configuration, taking precedence for
/// duplicate package names.
#[test]
fn prerelease_package_combines_with_top_level_configuration() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-prerelease-and-stable-dependency.toml");

    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [tool.uv]
        prerelease = "disallow"
        prerelease-package = { a = "disallow", c = "disallow" }
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease-package")
        .arg("c=allow")
        .arg("a")
        .arg("b"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + a==1.0.0
     + b==1.0.0
     + c==2.0.0b1
    ");

    Ok(())
}

/// Package-specific pre-release policies are supported in standalone `uv.toml` files.
#[test]
fn prerelease_package_combines_with_uv_toml() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-prerelease-and-stable-dependency.toml");

    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        prerelease = "disallow"
        prerelease-package = { a = "disallow", c = "disallow" }
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease-package")
        .arg("c=allow")
        .arg("a")
        .arg("b"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + a==1.0.0
     + b==1.0.0
     + c==2.0.0b1
    ");

    Ok(())
}

/// An unsupported `prerelease-package` entry must not disable `prerelease` in `[tool.uv.pip]`.
#[test]
fn prerelease_package_ignored_in_pip_configuration() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/package-only-prereleases-in-range.toml");

    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [tool.uv.pip]
        prerelease-package = { a = "allow" }
        prerelease = "disallow"
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("a>0.1.0"), @r#"
    exit_code: 1 (failure)
    ----- stderr -----
    warning: Ignoring unknown setting `tool.uv.pip.prerelease-package` in `pyproject.toml`
    error: No solution found when resolving dependencies
      cause: Because only a<=0.1.0 is available and you require a>0.1.0, we can conclude that your requirements are unsatisfiable.

    hint: Pre-releases are available for `a` in the requested range (e.g., 1.0.0a1), but pre-releases weren't enabled (try: `--prerelease=allow`)
    "#);

    Ok(())
}

/// Report malformed package-specific pre-release policies at the CLI boundary.
#[test]
fn prerelease_package_invalid_mode() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--prerelease-package")
        .arg("a=invalid")
        .arg("a"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value 'a=invalid' for '--prerelease-package <PRERELEASE_PACKAGE>': Invalid `prerelease-package` mode: expected one of `disallow`, `allow`, `if-necessary`, `explicit`, or `if-necessary-or-explicit`, found `invalid`

    For more information, try '--help'.
    ");
}

/// `--prerelease=if-necessary-or-explicit` should warn and behave like `if-necessary`.
#[test]
fn if_necessary_or_explicit_is_deprecated_alias() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/package-only-prereleases-in-range.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=if-necessary-or-explicit")
        .arg("a>0.1.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The `if-necessary-or-explicit` pre-release mode is deprecated and will be removed in a future release. Use `if-necessary` instead.
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0a1
    ");

    context.assert_installed("a", "1.0.0a1");
}

/// Deprecated package-specific pre-release modes should warn and behave like `if-necessary`.
#[test]
fn prerelease_package_if_necessary_or_explicit_is_deprecated_alias() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/package-only-prereleases-in-range.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=disallow")
        .arg("--prerelease-package")
        .arg("a=if-necessary-or-explicit")
        .arg("a>0.1.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The `if-necessary-or-explicit` pre-release mode is deprecated and will be removed in a future release. Use `if-necessary` instead.
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0a1
    ");

    context.assert_installed("a", "1.0.0a1");
}

/// Expanding `~=1.0.0a1` introduces a synthetic `<1.1.dev0` bound that the hint should omit.
#[test]
fn prerelease_hint_compatible_release() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("--no-index")
        .arg("--find-links")
        .arg(".")
        .arg("--prerelease=disallow")
        .arg("a~=1.0.0a1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because a was not found in the provided package locations and you require a~=1.0.0a1, we can conclude that your requirements are unsatisfiable.

    hint: `a` was requested with a pre-release marker (e.g., a~=1.0.0a1), but pre-releases weren't enabled (try: `--prerelease=allow`)
    ");
}

/// `--prerelease=disallow` should continue to reject explicitly requested transitive
/// pre-releases.
#[test]
fn disallow_transitive_prerelease() {
    let context = uv_test::test_context!("3.12");
    let server = PackseServer::new("prereleases/transitive-prerelease-and-stable-dependency.toml");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--prerelease=disallow")
        .arg("a")
        .arg("b"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of c==2.0.0b1 and all versions of a depend on c==2.0.0b1, we can conclude that all versions of a cannot be used.
             And because you require a, we can conclude that your requirements are unsatisfiable.

    hint: `c` was requested with a pre-release marker (e.g., c==2.0.0b1), but pre-releases weren't enabled (try: `--prerelease=allow`)
    ");

    context.assert_not_installed("a");
    context.assert_not_installed("b");
}

/// Test that constraint markers are respected when validating the current environment (i.e., we
/// skip resolution entirely).
#[test]
fn install_constraints_with_markers() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("pytest")?;

    // Create a constraints file with a marker that is not relevant to the current environment.
    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("pytest==8.0.0; sys_platform == 'nonexistent-platform'")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--constraint")
        .arg("constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
    "
    );

    // We should only see "Audited" here; no need to resolve.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--constraint")
        .arg("constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

/// The invalid dependency in `polars==0.14.0` makes the wheel unusable even when
/// the `pyarrow` extra is not requested.
///
/// See <https://github.com/astral-sh/uv/issues/1477>.
#[test]
fn install_pinned_polars_invalid_metadata() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install().arg("polars==0.14.0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because polars==0.14.0 has invalid metadata and you require polars==0.14.0, we can conclude that your requirements are unsatisfiable.

    hint: Metadata for `polars` (v0.14.0) could not be parsed:
      Operator >= cannot be used with a wildcard version specifier
      pyarrow>=4.0.*; extra == 'pyarrow'
             ^^^^^^^
    ");
}

/// Install a source distribution with `--resolution=lowest-direct`, to ensure that the build
/// requirements aren't resolved at their lowest compatible version.
#[test]
fn install_sdist_resolution_lowest() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio @ https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz")?;

    uv_snapshot!(context.pip_install()
            .arg("-r")
            .arg("requirements.in")
            .arg("--resolution=lowest-direct"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.2.0 (from https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Tests that we can install a package from a zip file that has bunk
/// permissions.
///
/// See: <https://github.com/astral-sh/uv/issues/1453>
#[test]
fn direct_url_zip_file_bunk_permissions() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "opensafely-pipeline @ https://github.com/opensafely-core/pipeline/archive/refs/tags/v2023.11.06.145820.zip",
    )?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 6 packages in [TIME]
    Prepared 5 packages in [TIME]
    Installed 6 packages in [TIME]
     + distro==1.9.0
     + opensafely-pipeline==2023.11.6.145820 (from https://github.com/opensafely-core/pipeline/archive/refs/tags/v2023.11.06.145820.zip)
     + pydantic==1.10.14
     + ruyaml==0.91.0
     + setuptools==69.2.0
     + typing-extensions==4.10.0
    "
    );

    Ok(())
}

#[test]
fn launcher() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let project_root = fs_err::canonicalize(std::env::current_dir()?.join("../.."))?;

    let filters = [
        (r"(\d+m )?(\d+\.)?\d+(ms|s)", "[TIME]"),
        (
            r"simple-launcher==0\.1\.0 \(from .+\.whl\)",
            "simple_launcher.whl",
        ),
    ];

    uv_snapshot!(
        filters,
        context.pip_install()
        .arg(format!("simple_launcher@{}", project_root.join("test/links/simple_launcher-0.1.0-py3-none-any.whl").display()))
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + simple_launcher.whl
    "
    );

    let bin_path = if cfg!(windows) { "Scripts" } else { "bin" };

    uv_snapshot!(Command::new(
        context.venv.join(bin_path).join("simple_launcher")
    ), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

#[test]
fn launcher_with_symlink() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let project_root = fs_err::canonicalize(std::env::current_dir()?.join("../.."))?;

    let filters = [
        (r"(\d+m )?(\d+\.)?\d+(ms|s)", "[TIME]"),
        (
            r"simple-launcher==0\.1\.0 \(from .+\.whl\)",
            "simple_launcher.whl",
        ),
    ];

    uv_snapshot!(filters,
        context.pip_install()
            .arg(format!("simple_launcher@{}", project_root.join("test/links/simple_launcher-0.1.0-py3-none-any.whl").display()))
            .arg("--strict"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + simple_launcher.whl
    "
    );

    #[cfg(windows)]
    if let Err(error) = fs_err::os::windows::fs::symlink_file(
        context.venv.join("Scripts\\simple_launcher.exe"),
        context.temp_dir.join("simple_launcher.exe"),
    ) {
        // Os { code: 1314, kind: Uncategorized, message: "A required privilege is not held by the client." }
        // where `Uncategorized` is unstable.
        if error.raw_os_error() == Some(1314) {
            return Ok(());
        }
        return Err(error.into());
    }

    #[cfg(unix)]
    fs_err::os::unix::fs::symlink(
        context.venv.join("bin/simple_launcher"),
        context.temp_dir.join("simple_launcher"),
    )?;

    // Only support windows or linux
    #[cfg(not(any(windows, unix)))]
    return Ok(());

    uv_snapshot!(Command::new(
        context.temp_dir.join("simple_launcher")
    ), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

#[test]
fn config_settings_registry() {
    let context = uv_test::test_context!("3.12");

    // Install with a `-C` flag. In this case, the flag has no impact on the build, but uv should
    // respect it anyway.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig")
        .arg("--no-binary")
        .arg("iniconfig")
        .arg("-C=global-option=build_ext"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    // Uninstall the package.
    uv_snapshot!(context.filters(), context.pip_uninstall()
        .arg("iniconfig"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - iniconfig==2.0.0
    ");

    // Re-install the package, with the same flag. We should read from the cache.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig")
        .arg("--no-binary")
        .arg("iniconfig")
        .arg("-C=global-option=build_ext"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    // Uninstall the package.
    uv_snapshot!(context.filters(), context.pip_uninstall()
        .arg("iniconfig"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - iniconfig==2.0.0
    ");

    // Re-install the package, without the flag. We should build it from source.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig")
        .arg("--no-binary")
        .arg("iniconfig"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );
}

#[test]
fn config_settings_path() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&format!(
        "-e {}",
        context
            .workspace_root
            .join("test/packages/setuptools_editable")
            .display()
    ))?;

    // Install the editable package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    "
    );

    // When installed without `editable_mode=compat`, the `finder.py` file should be present.
    let finder = context
        .site_packages()
        .join("__editable___setuptools_editable_0_1_0_finder.py");
    assert!(finder.exists());

    // Reinstalling with `editable_mode=compat` should force a reinstall.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("-C")
        .arg("editable_mode=compat")
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    "
    );

    // When installed without `editable_mode=compat`, the `finder.py` file should _not_ be present.
    let finder = context
        .site_packages()
        .join("__editable___setuptools_editable_0_1_0_finder.py");
    assert!(!finder.exists());

    Ok(())
}

/// Reinstall a duplicate package in a virtual environment.
#[test]
fn reinstall_duplicate() -> Result<()> {
    use uv_fs::copy_dir_all;

    // Sync a version of `pip` into a virtual environment.
    let context1 = uv_test::test_context!("3.12");
    let requirements_txt = context1.temp_dir.child("requirements.txt");
    requirements_txt.write_str("pip==21.3.1")?;

    // Run `pip sync`.
    context1
        .pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .assert()
        .success();

    // Sync a different version of `pip` into a virtual environment.
    let context2 = uv_test::test_context!("3.12");
    let requirements_txt = context2.temp_dir.child("requirements.txt");
    requirements_txt.write_str("pip==22.1.1")?;

    // Run `pip sync`.
    context2
        .pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .assert()
        .success();

    // Copy the virtual environment to a new location.
    copy_dir_all(
        context2.site_packages().join("pip-22.1.1.dist-info"),
        context1.site_packages().join("pip-22.1.1.dist-info"),
    )?;

    // Run `pip install`.
    uv_snapshot!(context1.pip_install()
        .arg("pip")
        .arg("--no-deps")
        .arg("--reinstall"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 1 package in [TIME]
     - pip==21.3.1
     - pip==22.1.1
     + pip==24.0
    "
    );

    Ok(())
}

/// Install a package that contains a symlink within the archive.
#[test]
fn install_symlink() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("pgpdump==1.5")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + pgpdump==1.5
    "
    );

    context.assert_command("import pgpdump").success();

    uv_snapshot!(context
        .pip_uninstall()
        .arg("pgpdump"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - pgpdump==1.5
    "
    );
}

#[test]
fn invalidate_editable_on_change() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-e ./editable")?;

    // Create an editable package.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    editable_dir.child("src/example/__init__.py").touch()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = [
  "anyio==4.0.0"
]
requires-python = ">=3.8"

[build-system]
requires = ["uv_build>=0.7,<10000"]
build-backend = "uv_build"
"#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.0.0 (from file://[TEMP_DIR]/editable)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Installing again should be a no-op.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Modify the editable package.
    pyproject_toml.write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = [
  "anyio==3.7.1"
]
requires-python = ">=3.8"

[build-system]
requires = ["uv_build>=0.7,<10000"]
build-backend = "uv_build"
"#,
    )?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==4.0.0
     + anyio==3.7.1
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    Ok(())
}

#[test]
fn editable_dynamic() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-e ./editable")?;

    // Create an editable package with dynamic metadata.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
[project]
name = "example"
version = "0.1.0"
dynamic = ["dependencies"]
requires-python = ">=3.11,<3.13"

[tool.setuptools.dynamic]
dependencies = {file = ["dependencies.txt"]}
"#,
    )?;

    let dependencies_txt = editable_dir.child("dependencies.txt");
    dependencies_txt.write_str("anyio==4.0.0")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.1.0 (from file://[TEMP_DIR]/editable)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Installing again should not re-install, as we don't special-case dynamic metadata.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn invalidate_path_on_change() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("example @ ./editable")?;

    // Create a local package.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    editable_dir.child("src/example/__init__.py").touch()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = [
  "anyio==4.0.0"
]
requires-python = ">=3.8"

[build-system]
requires = ["uv_build>=0.7,<10000"]
build-backend = "uv_build"
"#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.0.0 (from file://[TEMP_DIR]/editable)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Installing again should be a no-op.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Modify the package.
    pyproject_toml.write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = [
  "anyio==3.7.1"
]
requires-python = ">=3.8"

[build-system]
requires = ["uv_build>=0.7,<10000"]
build-backend = "uv_build"
"#,
    )?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==4.0.0
     + anyio==3.7.1
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    Ok(())
}

#[test]
fn invalidate_path_on_cache_key() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("example @ ./editable")?;

    // Create a local package.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    editable_dir.child("src/example/__init__.py").touch()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
        name = "example"
        version = "0.0.0"
        dependencies = ["anyio==4.0.0"]
        requires-python = ">=3.8"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv]
        cache-keys = ["constraints.txt", { file = "overrides.txt" }]
"#,
    )?;

    let overrides_txt = editable_dir.child("overrides.txt");
    overrides_txt.write_str("idna")?;

    let constraints_txt = editable_dir.child("constraints.txt");
    constraints_txt.write_str("idna<3.4")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.0.0 (from file://[TEMP_DIR]/editable)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Installing again should be a no-op.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Modify the constraints file.
    constraints_txt.write_str("idna<3.5")?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    // Modify the requirements file.
    overrides_txt.write_str("flask")?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    // Modify the `pyproject.toml` file (but not in a meaningful way).
    pyproject_toml.write_str(
        r#"[project]
        name = "example"
        version = "0.0.0"
        dependencies = ["anyio==4.0.0"]
        requires-python = ">=3.8"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv]
        cache-keys = [{ file = "overrides.txt" }, "constraints.txt"]
"#,
    )?;

    // Installing again should be a no-op, since `pyproject.toml` was not included as a cache key.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Modify the `pyproject.toml` to use a glob.
    pyproject_toml.write_str(
        r#"[project]
        name = "example"
        version = "0.0.0"
        dependencies = ["anyio==4.0.0"]
        requires-python = ">=3.8"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv]
        cache-keys = [{ file = "**/*.txt" }]
"#,
    )?;

    // Write a new file.
    editable_dir
        .child("resources")
        .child("data.txt")
        .write_str("data")?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    // Write a new file in the current directory.
    editable_dir.child("data.txt").write_str("data")?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    Ok(())
}

#[test]
fn invalidate_path_on_worktree_packed_commit() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("example @ ./editable")?;

    // Create a local package.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;

    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "example"
        version = "0.0.0"
        dependencies = ["anyio==4.0.0"]
        requires-python = ">=3.8"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv]
        cache-keys = [{ git = true }]
        "#,
    )?;
    editable_dir.child("src/example/__init__.py").touch()?;

    // Create a linked worktree with the branch reference in the common Git directory's
    // `packed-refs` file.
    let common_git_dir = context.temp_dir.child("common.git");
    let worktree_git_dir = common_git_dir.child("worktrees").child("editable");
    editable_dir
        .child(".git")
        .write_str(&format!("gitdir: {}\n", worktree_git_dir.path().display()))?;
    worktree_git_dir
        .child("HEAD")
        .write_str("ref: refs/heads/main")?;
    worktree_git_dir
        .child("commondir")
        .write_str(&format!("{}\n", common_git_dir.path().display()))?;
    common_git_dir
        .child("packed-refs")
        .write_str("1b6638fdb424e993d8354e75c55a3e524050c857 refs/heads/main\n")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.0.0 (from file://[TEMP_DIR]/editable)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Installing again should be a no-op.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Change the current commit.
    common_git_dir
        .child("packed-refs")
        .write_str("a1a42cbd10d83bafd8600ba81f72bbef6c579385 refs/heads/main\n")?;

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ example==0.0.0 (from file://[TEMP_DIR]/editable)
    "
    );

    Ok(())
}

#[test]
fn invalidate_path_on_env_var() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(".")?;

    // Create a local package.
    context.temp_dir.child("src/example/__init__.py").touch()?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"[project]
        name = "example"
        version = "0.0.0"
        dependencies = ["anyio==4.0.0"]
        requires-python = ">=3.8"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv]
        cache-keys = [{ env = "FOO" }]
"#,
    )?;

    // Install the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .env_remove("FOO"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.0.0 (from file://[TEMP_DIR]/)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Installing again should be a no-op.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .env_remove("FOO"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Installing again should update the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .env("FOO", "BAR"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ example==0.0.0 (from file://[TEMP_DIR]/)
    "
    );

    Ok(())
}

/// Install from a direct path (wheel) with changed versions in the file name.
#[test]
fn path_name_version_change() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.workspace_root.join("test/links/ok-1.0.0-py3-none-any.whl")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0 (from file://[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl)
    "
    );

    // Installing the same path again should be a no-op
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.workspace_root.join("test/links/ok-1.0.0-py3-none-any.whl")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Reinstalling a direct wheel without dependencies should reinstall the requested package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.workspace_root.join("test/links/ok-1.0.0-py3-none-any.whl"))
        .arg("--no-deps")
        .arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==1.0.0 (from file://[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl)
    "
    );

    // Installing a new path should succeed
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.workspace_root.join("test/links/ok-2.0.0-py3-none-any.whl")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - ok==1.0.0 (from file://[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl)
     + ok==2.0.0 (from file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl)
    "
    );

    // Installing a new path should succeed regardless of which version is "newer"
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.workspace_root.join("test/links/ok-1.0.0-py3-none-any.whl")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - ok==2.0.0 (from file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl)
     + ok==1.0.0 (from file://[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl)
    "
    );
}

/// Install from a direct path (wheel) with the same name at a different path.
#[test]
fn path_changes_with_same_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let wheel = context
        .workspace_root
        .join("test/links/ok-1.0.0-py3-none-any.whl");

    let one = context.temp_dir.child("one");
    one.create_dir_all()?;
    let one_wheel = one.child(wheel.file_name().unwrap());

    let two = context.temp_dir.child("two");
    two.create_dir_all()?;
    let two_wheel = two.child(wheel.file_name().unwrap());

    fs_err::copy(&wheel, &one_wheel)?;
    fs_err::copy(&wheel, &two_wheel)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(one_wheel.as_os_str()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0 (from file://[TEMP_DIR]/one/ok-1.0.0-py3-none-any.whl)
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(two_wheel.as_os_str()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - ok==1.0.0 (from file://[TEMP_DIR]/one/ok-1.0.0-py3-none-any.whl)
     + ok==1.0.0 (from file://[TEMP_DIR]/two/ok-1.0.0-py3-none-any.whl)
    "
    );

    Ok(())
}

/// In a reversed compatible release comparison, Python 3.12.15 supplies
/// `~=3.12.15` for the full version and `~=3.12` for the short version.
#[test]
fn reversed_compatible_release_markers() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-version=3.12.15")
        .arg("--no-index")
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links"))
        .arg("ok==1.0.0 ; '3.9' ~= python_full_version")
        .arg("ok==1.0.0 ; '3.9' ~= python_version")
        .arg("ok==2.0.0 ; '3.12.99' ~= python_full_version"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==2.0.0
    ");
}

/// Ignore a URL dependency with a non-matching marker.
#[test]
fn editable_url_with_marker() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
[project]
name = "example"
version = "0.1.0"
dependencies = [
  "anyio==4.0.0; python_version >= '3.11'",
  "anyio @ https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz ; python_version < '3.11'"
]
requires-python = ">=3.11,<3.13"

[build-system]
requires = ["uv_build>=0.7,<10000"]
build-backend = "uv_build"
"#,
    )?;
    editable_dir.child("src/example/__init__.py").touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--editable")
        .arg(editable_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0
     + example==0.1.0 (from file://[TEMP_DIR]/editable)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Raise an error when an editable's `Requires-Python` constraint is not met.
#[test]
fn requires_python_editable() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create an editable package with a `Requires-Python` constraint that is not met.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = [
  "anyio==4.0.0"
]
requires-python = ">=3.13"
"#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--editable")
        .arg(editable_dir.path()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because the current Python version (3.12.[X]) does not satisfy Python>=3.13 and example==0.0.0 depends on Python>=3.13, we can conclude that example==0.0.0 cannot be used.
             And because only example==0.0.0 is available and you require example, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

/// Resolve successfully when `--python-version` satisfies `Requires-Python` but the installed
/// interpreter does not. The `installed()` check is not applied in the resolver — the resolution
/// target is what matters.
#[test]
fn requires_python_source_dist_installed_incompatible() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a source distribution with `requires-python >= 3.13`.
    let child_dir = context.temp_dir.child("child");
    child_dir.create_dir_all()?;
    child_dir.child("pyproject.toml").write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = []
requires-python = ">=3.13"

[build-system]
requires = ["uv_build>=0.7,<10000"]
build-backend = "uv_build"
"#,
    )?;
    child_dir.child("src").child("example").create_dir_all()?;
    child_dir
        .child("src")
        .child("example")
        .child("__init__.py")
        .touch()?;

    // `--python-version 3.13` satisfies `requires-python >= 3.13`, so resolution succeeds
    // even though the installed interpreter is 3.12.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-version=3.13")
        .arg(child_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + example==0.0.0 (from file://[TEMP_DIR]/child)
    "
    );

    Ok(())
}

/// Like [`requires_python_source_dist_installed_incompatible`], but using a registry package
/// (`iniconfig`) instead of a direct URL, with `--no-binary` to force building from source.
#[test]
fn requires_python_source_dist_installed_incompatible_registry() {
    let context = uv_test::test_context!("3.9").with_exclude_newer("2025-11-01T00:00:00Z");

    // `--python-version 3.10` satisfies `requires-python >= 3.10`, so resolution succeeds
    // even though the installed interpreter is 3.9. This should arguably fail, and some build
    // backends would likely error in this scenario.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-version=3.10")
        .arg("--no-binary")
        .arg("iniconfig")
        .arg("iniconfig==2.3.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.3.0
    "
    );
}

/// Install with `--no-build-isolation`, to disable isolation during PEP 517 builds.
#[test]
fn no_build_isolation() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio @ https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz")?;

    // We expect the build to fail, because `setuptools` is not installed.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.in")
        .arg("--no-build-isolation"), @r#"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `anyio @ https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz`
      cause: The build backend returned an error
      cause: Call to `setuptools.build_meta.prepare_metadata_for_build_wheel` failed (exit status: 1)

             [stderr]
             Traceback (most recent call last):
               File "<string>", line 8, in <module>
             ModuleNotFoundError: No module named 'setuptools'

    hint: This error likely indicates that `anyio` depends on `setuptools`, but doesn't declare it as a build dependency. If `anyio` is a first-party package, consider adding `setuptools` to its `build-system.requires`. Otherwise, either add it to your `pyproject.toml` under:

    [tool.uv.extra-build-dependencies]
    anyio = ["setuptools"]

    or `uv pip install setuptools` into the environment and re-run with `--no-build-isolation`.
    "#
    );

    // Install `setuptools` and `wheel`.
    uv_snapshot!(context.pip_install()
        .arg("setuptools")
        .arg("wheel"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + setuptools==69.2.0
     + wheel==0.43.0
    ");

    // We expect the build to succeed, since `setuptools` is now installed.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.in")
        .arg("--no-build-isolation"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==0.0.0 (from https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Ensure that `UV_NO_BUILD_ISOLATION` env var does the same as the `--no-build-isolation` flag
#[test]
fn respect_no_build_isolation_env_var() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio @ https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz")?;

    // We expect the build to fail, because `setuptools` is not installed.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.in")
        .env(EnvVars::UV_NO_BUILD_ISOLATION, "yes"), @r#"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `anyio @ https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz`
      cause: The build backend returned an error
      cause: Call to `setuptools.build_meta.prepare_metadata_for_build_wheel` failed (exit status: 1)

             [stderr]
             Traceback (most recent call last):
               File "<string>", line 8, in <module>
             ModuleNotFoundError: No module named 'setuptools'

    hint: This error likely indicates that `anyio` depends on `setuptools`, but doesn't declare it as a build dependency. If `anyio` is a first-party package, consider adding `setuptools` to its `build-system.requires`. Otherwise, either add it to your `pyproject.toml` under:

    [tool.uv.extra-build-dependencies]
    anyio = ["setuptools"]

    or `uv pip install setuptools` into the environment and re-run with `--no-build-isolation`.
    "#
    );

    // Install `setuptools` and `wheel`.
    uv_snapshot!(context.pip_install()
        .arg("setuptools")
        .arg("wheel"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + setuptools==69.2.0
     + wheel==0.43.0
    ");

    // We expect the build to succeed, since `setuptools` is now installed.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.in")
        .env(EnvVars::UV_NO_BUILD_ISOLATION, "yes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==0.0.0 (from https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// This tests that uv can read UTF-16LE encoded requirements.txt files.
///
/// Ref: <https://github.com/astral-sh/uv/issues/2276>
#[test]
fn install_utf16le_requirements() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_exclude_newer("2025-01-01T00:00:00Z");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_binary(&utf8_to_utf16_with_bom_le("tomli<=2.0.1"))?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tomli==2.0.1
    "
    );
    Ok(())
}

/// This tests that uv can read UTF-16BE encoded requirements.txt files.
///
/// Ref: <https://github.com/astral-sh/uv/issues/2276>
#[test]
fn install_utf16be_requirements() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_exclude_newer("2025-01-01T00:00:00Z");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_binary(&utf8_to_utf16_with_bom_be("tomli<=2.0.1"))?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tomli==2.0.1
    "
    );
    Ok(())
}

fn utf8_to_utf16_with_bom_le(s: &str) -> Vec<u8> {
    use byteorder::ByteOrder;

    let mut u16s = vec![0xFEFF];
    u16s.extend(s.encode_utf16());
    let mut u8s = vec![0; u16s.len() * 2];
    byteorder::LittleEndian::write_u16_into(&u16s, &mut u8s);
    u8s
}

fn utf8_to_utf16_with_bom_be(s: &str) -> Vec<u8> {
    use byteorder::ByteOrder;

    let mut u16s = vec![0xFEFF];
    u16s.extend(s.encode_utf16());
    let mut u8s = vec![0; u16s.len() * 2];
    byteorder::BigEndian::write_u16_into(&u16s, &mut u8s);
    u8s
}

#[test]
fn dry_run_install() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("httpx==0.25.1")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--dry-run")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Would download 7 packages
    Would install 7 packages
     + anyio==4.3.0
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==1.0.4
     + httpx==0.25.1
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

#[test]
fn check_install() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install().arg("iniconfig==2.0.0").arg("--check"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    ");

    // Checking must leave the environment unchanged.
    uv_snapshot!(context.pip_install().arg("iniconfig==2.0.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    uv_snapshot!(context.pip_install().arg("iniconfig==2.0.0").arg("--check").arg("--offline"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    Would make no changes
    ");

    // Exact installs bypass the fast path and check the resolved plan.
    uv_snapshot!(context.pip_install().arg("iniconfig==2.0.0").arg("--check").arg("--exact"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked 1 package in [TIME]
    Would make no changes
    ");

    uv_snapshot!(context.pip_install().arg("iniconfig==1.1.1").arg("--check"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Would download 1 package
    Would uninstall 1 package
    Would install 1 package
     - iniconfig==2.0.0
     + iniconfig==1.1.1
    ");

    context
        .assert_command(
            "import importlib.metadata; print(importlib.metadata.version('iniconfig'), end='')",
        )
        .success()
        .stdout("2.0.0");
}

#[test]
fn dry_run_install_url_dependency() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio @ https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--dry-run")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Would download 3 packages
    Would install 3 packages
     + anyio @ https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

#[test]
fn dry_run_uninstall_url_dependency() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio @ https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz")?;

    // Install the URL dependency
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.2.0 (from https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Then switch to a registry dependency
    requirements_txt.write_str("anyio")?;
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--upgrade-package")
        .arg("anyio")
        .arg("--dry-run")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Would download 1 package
    Would uninstall 1 package
    Would install 1 package
     - anyio==4.2.0 (from https://files.pythonhosted.org/packages/2d/b8/7333d87d5f03247215d86a86362fd3e324111788c6cdd8d2e6196a6ba833/anyio-4.2.0.tar.gz)
     + anyio==4.3.0
    "
    );

    Ok(())
}

#[test]
fn dry_run_install_already_installed() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("httpx==0.25.1")?;

    // Install the package
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + anyio==4.3.0
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==1.0.4
     + httpx==0.25.1
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Install again with dry run enabled
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--dry-run")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    Would make no changes
    "
    );

    Ok(())
}

#[test]
fn dry_run_install_transitive_dependency_already_installed()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("httpcore==1.0.2")?;

    // Install a dependency of httpx
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==1.0.2
    "
    );

    // Install it httpx with dry run enabled
    requirements_txt.write_str("httpx==0.25.1")?;
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--dry-run")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Would download 4 packages
    Would install 4 packages
     + anyio==4.3.0
     + httpx==0.25.1
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

#[test]
fn dry_run_install_then_upgrade() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("httpx==0.25.0")?;

    // Install the package
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + anyio==4.3.0
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==0.18.0
     + httpx==0.25.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Bump the version and install with dry run enabled
    requirements_txt.write_str("httpx==0.25.1")?;
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--dry-run"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Would download 1 package
    Would uninstall 1 package
    Would install 1 package
     - httpx==0.25.0
     + httpx==0.25.1
    "
    );

    Ok(())
}

/// Raise an error when a direct URL's `Requires-Python` constraint is not met.
#[test]
fn requires_python_direct_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create an editable package with a `Requires-Python` constraint that is not met.
    let editable_dir = context.temp_dir.child("editable");
    editable_dir.create_dir_all()?;
    let pyproject_toml = editable_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
name = "example"
version = "0.0.0"
dependencies = [
  "anyio==4.0.0"
]
requires-python = ">=3.13"
"#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("example @ {}", editable_dir.path().display())), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because the current Python version (3.12.[X]) does not satisfy Python>=3.13 and example==0.0.0 depends on Python>=3.13, we can conclude that example==0.0.0 cannot be used.
             And because only example==0.0.0 is available and you require example, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

/// Install a package from an index that requires authentication
#[tokio::test]
async fn install_package_basic_auth_from_url() {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;
    let index_url = proxy.authenticated_url("public", "heron", "/basic-auth/simple");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(index_url)
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// Reject credentials that are not valid UTF-8.
#[test]
fn install_package_basic_auth_invalid_utf8() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg("https://user:%FF@example.com/simple")
        .arg("--strict"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to parse credentials in index URL: https://user:****@example.com/simple
      cause: URL password contains invalid UTF-8
      cause: invalid utf-8 sequence of 1 bytes from index 0
    ");
}

/// Install a package from an index that requires authentication
#[tokio::test]
async fn install_package_basic_auth_from_netrc_default() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;
    let netrc = context.temp_dir.child(".netrc");
    netrc.write_str("default login public password heron")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.url("/basic-auth/simple"))
        .env(EnvVars::NETRC, netrc.to_str().unwrap())
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();

    Ok(())
}

/// Install a package from an index that requires authentication
#[tokio::test]
async fn install_package_basic_auth_from_netrc() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;
    let netrc = context.temp_dir.child(".netrc");
    netrc.write_str(&format!(
        "machine {} login public password heron",
        proxy.host()
    ))?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.url("/basic-auth/simple"))
        .env(EnvVars::NETRC, netrc.to_str().unwrap())
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();

    Ok(())
}

/// Install a package from an index that requires authentication
/// Define the `--index-url` in the requirements file
#[tokio::test]
async fn install_package_basic_auth_from_netrc_index_in_requirements() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;
    let netrc = context.temp_dir.child(".netrc");
    netrc.write_str(&format!(
        "machine {} login public password heron",
        proxy.host()
    ))?;

    let requirements = context.temp_dir.child("requirements.txt");
    requirements.write_str(&formatdoc! {"

        anyio
        --index-url {}/basic-auth/simple
    ",
        proxy.uri(),
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .env(EnvVars::NETRC, netrc.to_str().unwrap())
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();

    Ok(())
}

/// Install a package from an index that provides relative links
#[tokio::test]
async fn install_index_with_relative_links() {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.url("/relative/simple"))
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// Install a package from an index that requires authentication from the keyring.
#[tokio::test]
async fn install_package_basic_auth_from_keyring() {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;

    // Install our keyring plugin
    context
        .pip_install()
        .arg(
            context
                .workspace_root
                .join("test")
                .join("packages")
                .join("keyring_test_plugin"),
        )
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.username_url("public", "/basic-auth/simple"))
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--strict")
        .env(EnvVars::KEYRING_TEST_CREDENTIALS, format!(r#"{{"{host}": {{"public": "heron"}}}}"#, host = proxy.host_port()))
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 0 (success)
    ----- stderr -----
    Keyring request for public@http://[LOCALHOST]/basic-auth/simple
    Keyring request for public@[LOCALHOST]
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// Keyring passwords can end in whitespace; only the emitted line ending should be removed.
#[tokio::test]
async fn install_requirements_basic_auth_from_keyring_trailing_whitespace() {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/requirements.txt"))
        .and(basic_auth("public", "heron \t"))
        .respond_with(ResponseTemplate::new(200).set_body_string(""))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    context
        .pip_install()
        .arg(
            context
                .workspace_root
                .join("test")
                .join("packages")
                .join("keyring_test_plugin"),
        )
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-index")
        .arg("--requirement")
        .arg(format!("http://public@{}/requirements.txt", server.address()))
        .arg("--keyring-provider")
        .arg("subprocess")
        .env(
            EnvVars::KEYRING_TEST_CREDENTIALS,
            format!(r#"{{"{}": {{"public": "heron \t"}}}}"#, server.address()),
        )
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 0 (success)
    ----- stderr -----
    Keyring request for public@http://[LOCALHOST]/requirements.txt
    Keyring request for public@[LOCALHOST]
    warning: Requirements file `http://****@[LOCALHOST]/requirements.txt` does not contain any dependencies
    Checked in [TIME]
    ");
}

/// Install a package from an index that requires authentication
/// but the keyring has the wrong password
#[tokio::test]
async fn install_package_basic_auth_from_keyring_wrong_password() {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;

    // Install our keyring plugin
    context
        .pip_install()
        .arg(
            context
                .workspace_root
                .join("test")
                .join("packages")
                .join("keyring_test_plugin"),
        )
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.username_url("public", "/basic-auth/simple"))
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--strict")
        .env(EnvVars::KEYRING_TEST_CREDENTIALS, format!(r#"{{"{host}": {{"public": "foobar"}}}}"#, host = proxy.host_port()))
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Keyring request for public@http://[LOCALHOST]/basic-auth/simple
    Keyring request for public@[LOCALHOST]
    error: No solution found when resolving dependencies
      cause: Because anyio was not found in the package registry and you require anyio, we can conclude that your requirements are unsatisfiable.

    hint: An index URL (http://[LOCALHOST]/basic-auth/simple) could not be queried due to a lack of valid authentication credentials (401 Unauthorized)
    "
    );
}

/// Install a package from an index that requires authentication
/// but the keyring has the wrong username
#[tokio::test]
async fn install_package_basic_auth_from_keyring_wrong_username() {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;

    // Install our keyring plugin
    context
        .pip_install()
        .arg(
            context
                .workspace_root
                .join("test")
                .join("packages")
                .join("keyring_test_plugin"),
        )
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.username_url("public", "/basic-auth/simple"))
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--strict")
        .env(EnvVars::KEYRING_TEST_CREDENTIALS, format!(r#"{{"{host}": {{"other": "heron"}}}}"#, host = proxy.host_port()))
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Keyring request for public@http://[LOCALHOST]/basic-auth/simple
    Keyring request for public@[LOCALHOST]
    Keyring request for public@http://[LOCALHOST]
    error: No solution found when resolving dependencies
      cause: Because anyio was not found in the package registry and you require anyio, we can conclude that your requirements are unsatisfiable.

    hint: An index URL (http://[LOCALHOST]/basic-auth/simple) could not be queried due to a lack of valid authentication credentials (401 Unauthorized)
    "
    );
}

/// Install a package from an index that provides relative links and requires authentication
#[tokio::test]
async fn install_index_with_relative_links_authenticated() {
    let context = uv_test::test_context!("3.12");
    let proxy = crate::pypi_proxy::start().await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index-url")
        .arg(proxy.authenticated_url("public", "heron", "/basic-auth/relative/simple"))
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    context.assert_command("import anyio").success();
}

/// The modified time of `site-packages` should change on package installation.
#[cfg(unix)]
#[test]
fn install_site_packages_mtime_updated() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let context = uv_test::test_context!("3.12");

    let site_packages = context.site_packages();

    // `mtime` is only second-resolution so we include the nanoseconds as well
    let metadata = site_packages.metadata()?;
    let pre_mtime = metadata.mtime();
    let pre_mtime_ns = metadata.mtime_nsec();

    // Install a package.
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    let metadata = site_packages.metadata()?;
    let post_mtime = metadata.mtime();
    let post_mtime_ns = metadata.mtime_nsec();

    assert!(
        (post_mtime, post_mtime_ns) > (pre_mtime, pre_mtime_ns),
        "Expected newer mtime than {pre_mtime}.{pre_mtime_ns} but got {post_mtime}.{post_mtime_ns}"
    );

    Ok(())
}

/// We had a bug where maturin would walk up to the top level gitignore of the cache with a `*`
/// entry (because we want to ignore the entire cache from outside), ignoring all python source
/// files.
#[test]
fn deptry_gitignore() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let source_dist_dir = context.temp_dir.child("deptry_reproducer");
    copy_dir_ignore(
        context
            .workspace_root
            .join("test/packages/deptry_reproducer"),
        &source_dist_dir,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("deptry_reproducer @ {}", source_dist_dir.join("deptry_reproducer-0.1.0.tar.gz").simplified_display()))
        .arg("--strict")
        .current_dir(source_dist_dir), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.12.[X] environment at: [VENV]/
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + cffi==1.16.0
     + deptry-reproducer==0.1.0 (from file://[TEMP_DIR]/deptry_reproducer/deptry_reproducer-0.1.0.tar.gz)
     + pycparser==2.21
    "
    );

    // Check that we packed the python source files
    context
        .assert_command("import deptry_reproducer.foo")
        .success();

    Ok(())
}

/// Reinstall an installed package with `--no-index`
#[test]
fn reinstall_no_index() {
    let context = uv_test::test_context!("3.12");

    // Install anyio
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Install anyio again
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--no-index")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Reinstall
    // We should not consider the already installed package as a source and
    // should attempt to pull from the index
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--no-index")
        .arg("--reinstall")
        .arg("--strict"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because anyio was not found in the provided package locations and you require anyio, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    "
    );
}

#[test]
fn already_installed_remote_dependencies() {
    let context = uv_test::test_context!("3.12");

    // Install anyio's dependencies.
    uv_snapshot!(context.pip_install()
        .arg("idna")
        .arg("sniffio")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Install anyio.
    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.3.0
    "
    );
}

/// Install an editable package that depends on a previously installed editable package.
#[test]
fn already_installed_dependent_editable() {
    let context = uv_test::test_context!("3.12");
    let vendor = FindLinksServer::vendor();
    let root_path = context
        .workspace_root
        .join("test/packages/dependent_locals");

    // Install the first editable
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(root_path.join("first_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
    "
    );

    // Install the second editable which depends on the first editable
    // The already installed first editable package should satisfy the requirement
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(root_path.join("second_local"))
        // Disable the index to guard this test against dependency confusion attacks
        .arg("--no-index")
        .arg("--find-links")
        .arg(vendor.url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + second-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/second_local)
    "
    );

    // Request install of the first editable by full path again
    // We should reinstall the package because it was explicitly requested
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(root_path.join("first_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
    "
    );

    // Request reinstallation of the first package during install of the second
    // It's not available on an index and the user has not specified the path so we fail.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(root_path.join("second_local"))
        .arg("--reinstall-package")
        .arg("first-local")
        // Disable the index to guard this test against dependency confusion attacks
        .arg("--no-index")
        .arg("--find-links")
        .arg(vendor.url()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because first-local was not found in the provided package locations and second-local==0.1.0 depends on first-local, we can conclude that second-local==0.1.0 cannot be used.
             And because only second-local==0.1.0 is available and you require second-local, we can conclude that your requirements are unsatisfiable.
    "
    );

    // Request reinstallation of the first package
    // We include it in the install command with a full path so we should succeed
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(root_path.join("first_local"))
        .arg("--reinstall-package")
        .arg("first-local"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
    "
    );
}

/// Install a local package that depends on a previously installed local package.
#[test]
fn already_installed_local_path_dependent() {
    let context = uv_test::test_context!("3.12");
    let vendor = FindLinksServer::vendor();
    let root_path = context
        .workspace_root
        .join("test/packages/dependent_locals");

    // Install the first local
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("first_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
    "
    );

    // Install the second local which depends on the first local
    // The already installed first local package should satisfy the requirement
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("second_local"))
        // Disable the index to guard this test against dependency confusion attacks
        .arg("--no-index")
        .arg("--find-links")
        .arg(vendor.url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + second-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/second_local)
    "
    );

    // Request install of the first local by full path again.
    // We should rebuild and reinstall it.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("first_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
    "
    );

    // Request install of the first local by full path again, along with its name.
    // We should rebuild and reinstall it.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("first-local @ {}", root_path.join("first_local").display())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
    "
    );

    // Request reinstallation of the first package during install of the second
    // It's not available on an index and the user has not specified the path so we fail
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("second_local"))
        .arg("--reinstall-package")
        .arg("first-local")
        // Disable the index to guard this test against dependency confusion attacks
        .arg("--no-index")
        .arg("--find-links")
        .arg(vendor.url()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because first-local was not found in the provided package locations and second-local==0.1.0 depends on first-local, we can conclude that second-local==0.1.0 cannot be used.
             And because only second-local==0.1.0 is available and you require second-local, we can conclude that your requirements are unsatisfiable.
    "
    );

    // Request reinstallation of the first package
    // We include it in the install command with a full path so we succeed
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("second_local"))
        .arg(root_path.join("first_local"))
        .arg("--reinstall-package")
        .arg("first-local"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     ~ first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
     ~ second-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/second_local)
    "
    );

    // Request upgrade of the first package
    // It's not available on an index and the user has not specified the path so we fail
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("second_local"))
        .arg("--upgrade-package")
        .arg("first-local")
        // Disable the index to guard this test against dependency confusion attacks
        .arg("--no-index")
        .arg("--find-links")
        .arg(vendor.url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ second-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/second_local)
    "
    );

    // Request upgrade of the first package
    // A full path is specified and there's nothing to upgrade, but because it was passed
    // explicitly, we reinstall
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("first_local"))
        .arg(root_path.join("second_local"))
        .arg("--upgrade-package")
        .arg("first-local")
        // Disable the index to guard this test against dependency confusion attacks
        .arg("--no-index")
        .arg("--find-links")
        .arg(vendor.url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     ~ first-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/first_local)
     ~ second-local==0.1.0 (from file://[WORKSPACE]/test/packages/dependent_locals/second_local)
    "
    );
}

/// A local version of a package shadowing a remote package is installed.
#[test]
fn already_installed_local_version_of_remote_package() {
    let context = uv_test::test_context!("3.12");
    let root_path = context.workspace_root.join("test/packages");

    // Install the local anyio first
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("anyio_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.3.0+foo (from file://[WORKSPACE]/test/packages/anyio_local)
    "
    );

    // Install again without specifying a local path — this should not pull from the index
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Request install with a different version
    //
    // We should attempt to pull from the index since the installed version does not match
    // but we disable it here to preserve this dependency for future tests
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio==4.2.0")
        .arg("--no-index"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because anyio was not found in the provided package locations and you require anyio==4.2.0, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    "
    );

    // Request reinstallation with the local version segment — this should fail since it is not available
    // in the index and the path was not provided
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio==4.3.0+foo")
        .arg("--reinstall"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of anyio==4.3.0+foo and you require anyio==4.3.0+foo, we can conclude that your requirements are unsatisfiable.
    "
    );

    // Request reinstall with the full path, this should reinstall from the path and not pull from
    // the index (or rebuild).
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("anyio_local"))
        .arg("--reinstall")
        .arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ anyio==4.3.0+foo (from file://[WORKSPACE]/test/packages/anyio_local)
    "
    );

    // Request reinstallation with just the name, this should pull from the index
    // and replace the path dependency
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 3 packages in [TIME]
     - anyio==4.3.0+foo (from file://[WORKSPACE]/test/packages/anyio_local)
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Install the local anyio again so we can test upgrades
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(root_path.join("anyio_local")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     - anyio==4.3.0
     + anyio==4.3.0+foo (from file://[WORKSPACE]/test/packages/anyio_local)
    "
    );

    // Request upgrade with just the name
    // We shouldn't pull from the index because the local version is "newer"
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--upgrade"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked 1 package in [TIME]
    "
    );

    // Install something that depends on anyio
    // We shouldn't overwrite our local version with the remote anyio here
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("httpx"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + certifi==2024.2.2
     + h11==0.14.0
     + httpcore==1.0.4
     + httpx==0.27.0
    "
    );
}

/// Install a package with multiple installed distributions in a virtual environment.
#[test]
#[cfg(unix)]
fn already_installed_multiple_versions() -> Result<()> {
    fn prepare(context: &TestContext) -> Result<()> {
        use uv_fs::copy_dir_all;

        // Install into the base environment
        context.pip_install().arg("anyio==3.7.0").assert().success();

        // Install another version into another environment
        let context_duplicate = uv_test::test_context!("3.12");
        context_duplicate
            .pip_install()
            .arg("anyio==4.0.0")
            .assert()
            .success();

        // Copy the second version into the first environment
        copy_dir_all(
            context_duplicate
                .site_packages()
                .join("anyio-4.0.0.dist-info"),
            context.site_packages().join("anyio-4.0.0.dist-info"),
        )?;

        Ok(())
    }

    let context = uv_test::test_context!("3.12");

    prepare(&context)?;

    // Request the second anyio version again
    // Should remove both previous versions and reinstall the second one
    uv_snapshot!(context.filters(), context.pip_install().arg("anyio==4.0.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 1 package in [TIME]
     - anyio==3.7.0
     ~ anyio==4.0.0
    "
    );

    // Reset the test context
    prepare(&context)?;

    // Request the anyio without a version specifier
    // This is loosely a regression test for the ordering of the installation preferences
    // from existing site-packages
    uv_snapshot!(context.filters(), context.pip_install().arg("anyio"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 1 package in [TIME]
     - anyio==3.7.0
     - anyio==4.0.0
     + anyio==4.3.0
    "
    );

    Ok(())
}

/// Install a package from a remote URL
#[test]
#[cfg(feature = "test-git")]
fn already_installed_remote_url() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    // First, install from the remote URL
    uv_snapshot!(context.filters(), context.pip_install().arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    context.assert_installed("uv_public_pypackage", "0.1.0");

    // Request installation again with a different URL, but the same _canonical_ URL. We should
    // resolve the package (since we installed a specific commit, but are now requesting the default
    // branch), but not reinstall the package.
    uv_snapshot!(context.filters(), context.pip_install().arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage.git"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked 1 package in [TIME]
    ");

    // Request installation again with a different URL, but the same _canonical_ URL and the same
    // commit. We should neither resolve nor reinstall the package, since it's already installed
    // at this precise commit.
    uv_snapshot!(context.filters(), context.pip_install().arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage.git@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    // Request installation again with just the name
    // We should just audit the URL package since it fulfills this requirement
    uv_snapshot!(
        context.pip_install().arg("uv-public-pypackage"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    // Request reinstallation
    // We should fail since the URL was not provided
    uv_snapshot!(
        context.pip_install()
        .arg("uv-public-pypackage")
        .arg("--no-index")
        .arg("--reinstall"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because uv-public-pypackage was not found in the provided package locations and you require uv-public-pypackage, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    ");

    // Request installation again with just the full URL
    // We should just audit the existing package
    uv_snapshot!(
        context.pip_install().arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked 1 package in [TIME]
    ");

    // Request reinstallation with the full URL
    // We should reinstall successfully
    uv_snapshot!(
        context.pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage")
        .arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    // Request installation again with a different version
    // We should attempt to pull from the index since the local version does not match
    uv_snapshot!(
        context.pip_install().arg("uv-public-pypackage==0.2.0").arg("--no-index"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because uv-public-pypackage was not found in the provided package locations and you require uv-public-pypackage==0.2.0, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    ");
}

/// Sync using `--find-links` with a local directory.
#[test]
fn find_links() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links/")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );
}

/// Install from a local `--find-links` HTML file containing a relative wheel URL.
#[test]
fn find_links_local_html() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel_filename = "tqdm-1000.0.0-py3-none-any.whl";

    let links = context.temp_dir.child("links");
    let wheels = links.child("wheels");
    wheels.create_dir_all()?;
    fs::copy(
        context
            .workspace_root
            .join("test/links")
            .join(wheel_filename),
        wheels.child(wheel_filename).path(),
    )?;

    let index = links.child("index.html");
    index.write_str(&format!(
        r#"<a href="wheels/{wheel_filename}">{wheel_filename}</a>"#
    ))?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--no-index")
        .arg("--find-links")
        .arg(index.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [[tool.uv.index]]
        name = "local"
        url = "./links/index.html"
        format = "flat"
        "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm==1000.0.0")
        .arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ tqdm==1000.0.0
    "
    );

    Ok(())
}

/// Install from a requirements-file `--find-links` URL with an uppercase `file` scheme.
#[test]
fn find_links_uppercase_file_url_from_requirements_file() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let links_url = SafeUrl::from_directory_path(context.workspace_root.join("test/links"))
        .map_err(|()| anyhow!("Failed to convert links directory to URL"))?;
    let links_url = links_url.as_str().replacen("file://", "FILE://", 1);
    context
        .temp_dir
        .child("requirements.txt")
        .write_str(&formatdoc! {r"
            --no-index
            --find-links {links_url}
            ok==1.0.0
        "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    "
    );

    Ok(())
}

/// Install from a requirements-file `--find-links` URL with an uppercase `http` scheme.
#[tokio::test]
async fn find_links_uppercase_http_url_from_requirements_file() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    let wheel_filename = "ok-1.0.0-py3-none-any.whl";
    let wheel_url = SafeUrl::from_file_path(
        context
            .workspace_root
            .join("test/links")
            .join(wheel_filename),
    )
    .map_err(|()| anyhow!("Failed to convert wheel path to URL"))?;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("<a href=\"{wheel_url}\">{wheel_filename}</a>"),
            "text/html",
        ))
        .mount(&server)
        .await;

    let links_url = server.uri().replacen("http://", "HTTP://", 1);
    context
        .temp_dir
        .child("requirements.txt")
        .write_str(&formatdoc! {r"
            --no-index
            --find-links {links_url}
            ok==1.0.0
        "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    "
    );

    Ok(())
}

/// Prefer an existing `--find-links` directory even when its name resembles a URL.
#[test]
#[cfg(unix)]
fn find_links_directory_with_url_scheme() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let links_dir = context.temp_dir.child("https:links");
    links_dir.create_dir_all()?;
    fs::copy(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
        links_dir.child("ok-1.0.0-py3-none-any.whl").path(),
    )?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str(indoc! {r"
            --no-index
            --find-links https:links
            ok==1.0.0
        "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--offline"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    "
    );

    Ok(())
}

/// Install from a `--find-links` directory relative to the containing requirements file.
#[test]
fn find_links_relative_to_requirements_file() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_dir = context.temp_dir.child("requirements");
    let links_dir = requirements_dir.child("links");
    links_dir.create_dir_all()?;
    fs::copy(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
        links_dir.child("ok-1.0.0-py3-none-any.whl").path(),
    )?;
    requirements_dir
        .child("requirements.txt")
        .write_str(indoc! {r"
            --no-index
            --find-links ./links
            ok==1.0.0
        "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements/requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    "
    );

    Ok(())
}

/// Install from a `--find-links` directory relative to the working directory.
#[test]
fn find_links_relative_to_working_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_missing_file_error();
    let links_dir = context.temp_dir.child("links");
    links_dir.create_dir_all()?;
    fs::copy(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
        links_dir.child("ok-1.0.0-py3-none-any.whl").path(),
    )?;
    let requirements_dir = context.temp_dir.child("requirements");
    requirements_dir.create_dir_all()?;
    requirements_dir
        .child("requirements.txt")
        .write_str(indoc! {r"
            --no-index
            --find-links ./links
            ok==1.0.0
        "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements/requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid URL in `requirements/requirements.txt` at position 11: ./links
      cause: relative URL without a base
    "
    );

    Ok(())
}

/// Install the latest version across multiple `--find-links` directories.
#[test]
fn find_links_multiple() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let links_dir = context.workspace_root.join("test/links");

    let first_links_dir = context.temp_dir.child("first-links");
    first_links_dir.create_dir_all()?;
    fs::copy(
        links_dir.join("ok-1.0.0-py3-none-any.whl"),
        first_links_dir.child("ok-1.0.0-py3-none-any.whl").path(),
    )?;

    let second_links_dir = context.temp_dir.child("second-links");
    second_links_dir.create_dir_all()?;
    fs::copy(
        links_dir.join("ok-2.0.0-py3-none-any.whl"),
        second_links_dir.child("ok-2.0.0-py3-none-any.whl").path(),
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("ok")
        .arg("--no-index")
        .arg("--find-links")
        .arg(first_links_dir.path())
        .arg("--find-links")
        .arg(second_links_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==2.0.0
    "
    );

    Ok(())
}

/// Install from a `--find-links` HTML page with uppercase tag and attribute names.
#[tokio::test]
async fn find_links_uppercase_html() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    let wheel_filename = "tqdm-1000.0.0-py3-none-any.whl";
    let wheel_url = SafeUrl::from_file_path(
        context
            .workspace_root
            .join("test/links")
            .join(wheel_filename),
    )
    .map_err(|()| anyhow!("Failed to convert wheel path to URL"))?;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                "<!DOCTYPE html><HTML><BODY><A HREF=\"{wheel_url}\">{wheel_filename}</A></BODY></HTML>"
            ),
            "text/html",
        ))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--no-index")
        .arg("--find-links")
        .arg(server.uri()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    Ok(())
}

/// An index can report zero when it doesn't know the wheel's size.
#[tokio::test]
async fn registry_wheel_zero_size() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackageServer::new(&"tqdm".parse()?).await;
    let filename = "tqdm-1000.0.0-py3-none-any.whl";
    let wheel = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    server
        .serve_with(filename, &wheel, None, json!({ "size": 0 }))
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm==1000.0.0")
        .arg("--index-url")
        .arg(server.index_url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    ");
    Ok(())
}

/// A valid wheel may be smaller than the download limit advertised by the index.
#[tokio::test]
async fn registry_wheel_shorter_than_advertised() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackageServer::new(&"tqdm".parse()?).await;
    let filename = "tqdm-1000.0.0-py3-none-any.whl";
    let wheel = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    server
        .serve_with(filename, &wheel, None, json!({ "size": wheel.len() + 1 }))
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm==1000.0.0")
        .arg("--index-url")
        .arg(server.index_url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    ");
    Ok(())
}

/// The index supplies the correct hash and separate metadata, but the wheel has the wrong size.
#[tokio::test]
async fn registry_wheel_size_mismatch() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackageServer::new(&"tqdm".parse()?).await;
    let wheel_filename = "tqdm-1000.0.0-py3-none-any.whl";
    let wheel_path = context
        .workspace_root
        .join("test/links")
        .join(wheel_filename);

    let wheel = context.read_bytes(wheel_path);
    let hash = hex::encode(Sha256::digest(&wheel));
    server
        .serve_with(
            wheel_filename,
            &wheel,
            Some(&hash),
            json!({ "size": 1, "core-metadata": true }),
        )
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/{wheel_filename}.metadata")))
        .respond_with(ResponseTemplate::new(200).set_body_string(indoc! {"
            Metadata-Version: 2.1
            Name: tqdm
            Version: 1000.0.0
        "}))
        .expect(1)
        .mount(server.mock_server())
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm==1000.0.0")
        .arg("--index-url")
        .arg(server.index_url()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `tqdm==1000.0.0`
      cause: Size mismatch: expected 1 byte, but downloaded more
    ");
    context
        .cache_bucket(CacheBucket::Archive)
        .assert(predicate::path::missing());

    Ok(())
}

/// Ignoring an incorrect sdist size still requires the advertised hash to match.
#[tokio::test]
async fn registry_sdist_ignore_file_sizes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackageServer::new(&"tqdm".parse()?).await;
    let filename = "tqdm-999.0.0.tar.gz";
    let sdist = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    server
        .serve_with(
            filename,
            &sdist,
            Some(&"0".repeat(64)),
            json!({ "size": 1 }),
        )
        .await;
    context
        .temp_dir
        .child("uv.toml")
        .write_str(&formatdoc! {r#"
            [[index]]
            url = "{}"
            default = true
            ignore-file-sizes = true
        "#, server.index_url()})?;

    uv_snapshot!(context.filters(), context.pip_install().arg("tqdm==999.0.0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `tqdm==999.0.0`
      cause: Hash mismatch for `tqdm==999.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:89fa05cffa7f457658373b85de302d24d0c205ceda2819a8739e324b75e9430b
    ");
    Ok(())
}

/// A wheel without a RECORD must still track all installed files for uninstallation.
#[test]
fn install_without_record() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = context.temp_dir.child("foo-0.1.0-py3-none-any.whl");
    let mut writer = ZipFileWriter::new(Vec::new());
    for (name, contents) in [
        ("foo/__init__.py", ""),
        (
            "foo-0.1.0.dist-info/METADATA",
            indoc! {"
                Metadata-Version: 2.1
                Name: foo
                Version: 0.1.0
            "},
        ),
        (
            "foo-0.1.0.dist-info/WHEEL",
            indoc! {"
                Wheel-Version: 1.0
                Root-Is-Purelib: true
                Tag: py3-none-any
            "},
        ),
    ] {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, contents.as_bytes()))?;
    }
    wheel.write_binary(&block_on(writer.close())?)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(wheel.path())
        .env(EnvVars::UV_NO_INSTALLER_METADATA, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl)
    ");

    let site_packages = context.site_packages();
    assert_snapshot!(context.read(site_packages.join("foo-0.1.0.dist-info/RECORD")), @"
    foo-0.1.0.dist-info/METADATA,,47
    foo-0.1.0.dist-info/RECORD,,
    foo-0.1.0.dist-info/WHEEL,,59
    foo/__init__.py,,0
    ");

    context.pip_uninstall().arg("foo").assert().success();
    assert!(!site_packages.join("foo").exists());
    assert!(!site_packages.join("foo-0.1.0.dist-info").exists());
    Ok(())
}

/// Reject a wheel with multiple `.dist-info` directories when PEP 658 metadata bypasses
/// reading metadata from the wheel archive.
#[tokio::test]
async fn reject_wheel_with_multiple_dist_info_directories() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();
    let server = PackageServer::new(&"validation".parse()?).await;
    let wheel_filename = "validation-3.0.0-py3-none-any.whl";
    let wheel_path = context
        .workspace_root
        .join("test/links")
        .join(wheel_filename);

    server
        .serve_with(
            wheel_filename,
            &context.read_bytes(wheel_path),
            None,
            json!({ "core-metadata": true }),
        )
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/{wheel_filename}.metadata")))
        .respond_with(ResponseTemplate::new(200).set_body_string(indoc! {"
            Metadata-Version: 2.1
            Name: validation
            Version: 3.0.0
        "}))
        .expect(1)
        .mount(server.mock_server())
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("validation==3.0.0")
        .arg("--index-url")
        .arg(server.index_url()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `validation==3.0.0`
      cause: The wheel is invalid: Multiple .dist-info directories found: validation-2.0.0, validation-3.0.0
    "
    );

    Ok(())
}

/// Install an sdist from a local directory instead of a newer wheel when wheels are disabled.
#[test]
fn find_links_no_binary() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let links = context.temp_dir.child("links");
    links.create_dir_all()?;
    let source = generate_source_archive(&"tqdm".parse()?, &"999.0.0".parse()?, "", None)?;
    links.child("tqdm-999.0.0.tar.gz").write_binary(&source)?;
    fs_err::copy(
        context
            .workspace_root
            .join("test/links/tqdm-1000.0.0-py3-none-any.whl"),
        links.child("tqdm-1000.0.0-py3-none-any.whl"),
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--no-binary")
        .arg(":all:")
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==999.0.0
    "
    );

    Ok(())
}

/// Provide valid hashes for all dependencies with `--require-hashes`.
#[test]
fn require_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        anyio==4.0.0 \
            --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f \
            --hash=sha256:f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a
        idna==3.6 \
            --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
            --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
            # via anyio
        sniffio==1.3.1 \
            --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
            --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
            # via anyio
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Use `--require-hashes` when there are no hashes for build dependencies.
#[test]
fn require_hashes_build_dependencies() -> Result<()> {
    let server = PackseServer::new("simple/single-package.toml");
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        a==1.0.0 \
            --hash=sha256:957f99ff1d65ce0d7883d50f4e67ed8d4b42e76d2c2b5e62384ff0ba538647b5
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("--index-url").arg(server.index_url())
        .arg("--no-binary").arg("a")
        .arg("-r").arg("requirements.txt")
        .arg("--require-hashes")
        .arg("--require-build-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    warning: The `--require-build-hashes` option is experimental and may change without warning. Pass `--preview-features build-dependency-hashes` to disable this warning.
    Resolved 1 package in [TIME]
    error: Failed to download and build `a==1.0.0`
      cause: Failed to resolve requirements from `build-system.requires`
      cause: No solution found when resolving: `hatchling`
      cause: Hash-checking is required, but no trusted hash was provided for: `hatchling`
    ");

    uv_snapshot!(context.pip_install()
        .arg("--index-url").arg(server.index_url())
        .arg("--no-binary").arg("a")
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0
    "
    );

    // Build constraints retain their hashes while ignoring extras during resolution.
    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("hatchling[foo]==1.20.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url").arg(server.index_url())
        .arg("--no-binary").arg("a")
        .arg("-r").arg("requirements.txt")
        .arg("--require-hashes")
        .arg("--build-constraint").arg("build_constraints.txt")
        .arg("--reinstall")
        .arg("--no-cache"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download and build `a==1.0.0`
      cause: Failed to install requirements from `build-system.requires`
      cause: Failed to download `hatchling==1.20.0`
      cause: Hash mismatch for `hatchling==1.20.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:872c63aa7e8aca85e8dba07b05c6a9b28d5a149fe00638f1a47e36930197248f
    ");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url").arg(server.index_url())
        .arg("--no-binary").arg("a")
        .arg("-r").arg("requirements.txt")
        .arg("--no-require-hashes")
        .arg("--build-constraint").arg("build_constraints.txt")
        .arg("--reinstall")
        .arg("--no-cache"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download and build `a==1.0.0`
      cause: Failed to install requirements from `build-system.requires`
      cause: Failed to download `hatchling==1.20.0`
      cause: Hash mismatch for `hatchling==1.20.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:872c63aa7e8aca85e8dba07b05c6a9b28d5a149fe00638f1a47e36930197248f
    ");

    Ok(())
}

/// Omit hashes for dependencies with `--require-hashes`, which is allowed with `--no-deps`.
#[test]
fn require_hashes_no_deps() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        anyio==4.0.0 \
            --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f \
            --hash=sha256:f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-deps")
        .arg("--require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.0.0
    "
    );

    Ok(())
}

/// Provide the wrong hash with `--require-hashes`.
#[test]
fn require_hashes_mismatch() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        anyio==4.0.0 \
            --hash=sha256:afdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f \
            --hash=sha256:a7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a
        idna==3.6 \
            --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
            --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
            # via anyio
        sniffio==1.3.1 \
            --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
            --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
            # via anyio
    "})?;

    // Raise an error.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    error: Failed to download `anyio==4.0.0`
      cause: Hash mismatch for `anyio==4.0.0`

             Expected:
               sha256:afdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f
               sha256:a7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a

             Computed:
               sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f
    "
    );

    Ok(())
}

/// Omit a transitive dependency in `--require-hashes`.
#[test]
fn require_hashes_missing_dependency() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "werkzeug==3.0.0 --hash=sha256:cbb2600f7eabe51dbc0502f58be0b3e1b96b893b05695ea2b35b43d4de2d9962",
    )?;

    // Error on the transitive dependency when `--require-hashes` is passed.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Hash-checking is required, but no trusted hash was provided for: `markupsafe`
    "
    );

    Ok(())
}

/// We disallow `--require-hashes` for editables' dependencies.
#[test]
fn require_hashes_editable() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&indoc::formatdoc! {r"
        -e file://{workspace_root}/test/packages/black_editable[d]
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    // Install the editable packages.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--require-hashes"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: file://[WORKSPACE]/test/packages/black_editable[d]
    "
    );

    Ok(())
}

/// If a hash is only included as a constraint, that's good enough for `--require-hashes`.
#[test]
fn require_hashes_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Include the hash in the constraint file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==4.0.0")?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--no-deps")
        .arg("--require-hashes")
        .arg("-c")
        .arg(constraints_txt.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.0.0
    "
    );

    // Include the hash in the requirements file, but pin the version in the constraint file.
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("anyio==4.0.0")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--no-deps")
        .arg("--require-hashes")
        .arg("-c")
        .arg(constraints_txt.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have their versions pinned with `==`, but found: anyio
    "
    );

    // Include an empty intersection. This should fail.
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio==4.0.0 --hash=sha256:afdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--no-deps")
        .arg("--require-hashes")
        .arg("-c")
        .arg(constraints_txt.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but there were no overlapping hashes between the requirements and constraints for: anyio==4.0.0
    "
    );

    // Include the right hash in both files.
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--no-deps")
        .arg("--require-hashes")
        .arg("-c")
        .arg(constraints_txt.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.0.0
    "
    );

    // Include the right hash in both files, along with an irrelevant, wrong hash.
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f --hash=sha256:afdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--no-deps")
        .arg("--require-hashes")
        .arg("-c")
        .arg(constraints_txt.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + anyio==4.0.0
    "
    );

    Ok(())
}

/// Repeated registry requirements use the last hash list.
#[test]
fn require_hashes_repeated_registry_requirements() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==2.0.0
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==2.0.0
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==2.0.0`
      cause: Hash mismatch for `ok==2.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==2.0.0`
      cause: Hash mismatch for `ok==2.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    ");
    Ok(())
}

/// Constraints apply to every repeated requirement, in either order.
#[test]
fn require_hashes_repeated_requirements_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    let constraints_txt = context.temp_dir.child("constraints.txt");
    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    constraints_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but there were no overlapping hashes between the requirements and constraints for: ok==2.0.0
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--verify-hashes` mode, all requirements must have a hash, but there were no overlapping hashes between the requirements and constraints for: ok==2.0.0
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but there were no overlapping hashes between the requirements and constraints for: ok==2.0.0
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--verify-hashes` mode, all requirements must have a hash, but there were no overlapping hashes between the requirements and constraints for: ok==2.0.0
    ");

    constraints_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==2.0.0
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==2.0.0
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==2.0.0
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==2.0.0
    ");
    Ok(())
}

/// Repeating a hashed requirement does not authorize a hashless requirement.
#[test]
fn require_hashes_repeated_registry_missing_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        ok==2.0.0
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: ok==2.0.0
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok==2.0.0
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: ok==2.0.0
    ");
    Ok(())
}

/// A constraint can supply hashes to hashless requirements without widening earlier hashes.
#[test]
fn require_hashes_repeated_hashless_requirements_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        ok==2.0.0
        ok==2.0.0
    "})?;
    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==2.0.0
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
        ok==2.0.0
    "})?;
    constraints_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==2.0.0`
      cause: Hash mismatch for `ok==2.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    ");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--verify-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==2.0.0`
      cause: Hash mismatch for `ok==2.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==2.0.0`
      cause: Hash mismatch for `ok==2.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    ");

    requirements_txt.write_str(indoc! {r"
        ok==2.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"])
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==2.0.0
    ");
    Ok(())
}

/// Repeated file requirements use the last hash list and always apply the constraint.
#[test]
fn require_hashes_repeated_file_requirements_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = context
        .workspace_root
        .join("test/links/ok-2.0.0-py3-none-any.whl");
    let url = SafeUrl::from_file_path(&wheel).map_err(|()| anyhow!("invalid wheel path"))?;
    let requirements_txt = context.temp_dir.child("requirements.txt");
    let constraints_txt = context.temp_dir.child("constraints.txt");
    requirements_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha512:00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
        ok @ {url} --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    constraints_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==2.0.0 (from file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl)
    ");

    requirements_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok @ {url} --hash=sha512:00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"]), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to read `ok @ file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl`
      cause: Hash mismatch for `ok @ file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl`

             Expected:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
               sha512:00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
               sha512:475807803935b30d42bc7f2f0cb7663f38019ff5337baa6547e029f343396af53dddbe2dfebdbee73d9c80add99de7b351735ace9923c1f8863f5ad8f037176b
    ");

    requirements_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
        ok @ {url} --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;
    constraints_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha512:00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"]), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to read `ok @ file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl`
      cause: Hash mismatch for `ok @ file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl`

             Expected:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
               sha512:00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
               sha512:475807803935b30d42bc7f2f0cb7663f38019ff5337baa6547e029f343396af53dddbe2dfebdbee73d9c80add99de7b351735ace9923c1f8863f5ad8f037176b
    ");

    constraints_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha512:475807803935b30d42bc7f2f0cb7663f38019ff5337baa6547e029f343396af53dddbe2dfebdbee73d9c80add99de7b351735ace9923c1f8863f5ad8f037176b
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ ok==2.0.0 (from file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl)
    ");

    requirements_txt.write_str(&formatdoc! {r"
        ok @ {url} --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000
        ok @ {url}
    "})?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("-c")
        .arg(constraints_txt.path())
        .args(["--no-index", "--no-deps", "--require-hashes", "--reinstall"]), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to read `ok @ file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl`
      cause: Hash mismatch for `ok @ file://[WORKSPACE]/test/links/ok-2.0.0-py3-none-any.whl`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000
               sha512:475807803935b30d42bc7f2f0cb7663f38019ff5337baa6547e029f343396af53dddbe2dfebdbee73d9c80add99de7b351735ace9923c1f8863f5ad8f037176b

             Computed:
               sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
               sha512:475807803935b30d42bc7f2f0cb7663f38019ff5337baa6547e029f343396af53dddbe2dfebdbee73d9c80add99de7b351735ace9923c1f8863f5ad8f037176b
    ");
    Ok(())
}

/// An unnamed source excluded by its marker can be skipped without fetching the archive.
#[tokio::test]
async fn skip_excluded_unnamed_source() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    let requirements = context.temp_dir.child("requirements.txt");
    requirements.write_str(&format!(
        "{}/release.tar.gz#sha256={} ; python_version < '3'\n",
        server.uri(),
        "0".repeat(64),
    ))?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements.path())
        .arg("--no-index"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );

    Ok(())
}

/// We allow `--require-hashes` for unnamed URL dependencies.
#[test]
fn require_hashes_unnamed() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt
        .write_str(indoc::indoc! {r"
            https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f
            idna==3.6 \
                --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
                --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
                # via anyio
            sniffio==1.3.1 \
                --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
                --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
                # via anyio
        "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0 (from https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// We allow `--require-hashes` for unnamed URL dependencies. In this case, the unnamed URL is
/// a repeat of a registered package.
#[test]
fn require_hashes_unnamed_repeated() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Re-run, but duplicate `anyio`.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt
        .write_str(indoc::indoc! {r"
            anyio==4.0.0 \
                --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f \
                --hash=sha256:f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a
            https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f
            idna==3.6 \
                --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
                --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
                # via anyio
            sniffio==1.3.1 \
                --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
                --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
                # via anyio
        "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0 (from https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// If a hash is only included as a override, that's not good enough for `--require-hashes`.
///
/// TODO(charlie): This _should_ be allowed. It's a bug.
#[test]
fn require_hashes_override() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Include the hash in the override file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==4.0.0")?;

    let overrides_txt = context.temp_dir.child("overrides.txt");
    overrides_txt.write_str("anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--require-hashes")
        .arg("--override")
        .arg(overrides_txt.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: anyio==4.0.0
    "
    );

    // Include the hash in the requirements file, but pin the version in the override file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    let overrides_txt = context.temp_dir.child("overrides.txt");
    overrides_txt.write_str("anyio==4.0.0")?;

    // Install the editable packages.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--require-hashes")
        .arg("--override")
        .arg(overrides_txt.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have their versions pinned with `==`, but found: anyio
    "
    );

    Ok(())
}

/// Install with overrides from stdin.
#[test]
#[expect(clippy::disallowed_types)]
fn install_with_overrides_from_stdin() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let overrides_txt = context.temp_dir.child("overrides.txt");
    overrides_txt.write_str("anyio==4.0.0")?;

    uv_snapshot!(context.pip_install()
        .arg("anyio==4.0.1")
        .arg("--override")
        .arg("-")
        .stdin(std::fs::File::open(overrides_txt)?), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Install with a direct exclusion from stdin.
#[test]
#[expect(clippy::disallowed_types)]
fn install_with_excludes_from_stdin() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let excludes_txt = context.temp_dir.child("excludes.txt");
    excludes_txt.write_str("anyio")?;

    uv_snapshot!(context.pip_install()
        .arg("anyio==4.0.1")
        .arg("--exclude")
        .arg("-")
        .stdin(std::fs::File::open(excludes_txt)?), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

/// Provide valid hashes for all dependencies with `--require-hashes` with accompanying markers.
/// Critically, one package (`requests`) depends on another (`urllib3`).
#[test]
fn require_hashes_marker() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_exclude_newer("2025-01-01T00:00:00Z");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        certifi==2024.12.14 ; python_version >= '3.8' \
            --hash=sha256:1275f7a45be9464efc1173084eaa30f866fe2e47d389406136d332ed4967ec56 \
            --hash=sha256:b650d30f370c2b724812bee08008be0c4163b163ddaec3f2546c1caf65f191db
        charset-normalizer==3.4.1 ; python_version >= '3.8' \
            --hash=sha256:0167ddc8ab6508fe81860a57dd472b2ef4060e8d378f0cc555707126830f2537 \
            --hash=sha256:01732659ba9b5b873fc117534143e4feefecf3b2078b0a6a2e925271bb6f4cfa \
            --hash=sha256:01ad647cdd609225c5350561d084b42ddf732f4eeefe6e678765636791e78b9a \
            --hash=sha256:04432ad9479fa40ec0f387795ddad4437a2b50417c69fa275e212933519ff294 \
            --hash=sha256:0907f11d019260cdc3f94fbdb23ff9125f6b5d1039b76003b5b0ac9d6a6c9d5b \
            --hash=sha256:0924e81d3d5e70f8126529951dac65c1010cdf117bb75eb02dd12339b57749dd \
            --hash=sha256:09b26ae6b1abf0d27570633b2b078a2a20419c99d66fb2823173d73f188ce601 \
            --hash=sha256:09b5e6733cbd160dcc09589227187e242a30a49ca5cefa5a7edd3f9d19ed53fd \
            --hash=sha256:0af291f4fe114be0280cdd29d533696a77b5b49cfde5467176ecab32353395c4 \
            --hash=sha256:0f55e69f030f7163dffe9fd0752b32f070566451afe180f99dbeeb81f511ad8d \
            --hash=sha256:1a2bc9f351a75ef49d664206d51f8e5ede9da246602dc2d2726837620ea034b2 \
            --hash=sha256:22e14b5d70560b8dd51ec22863f370d1e595ac3d024cb8ad7d308b4cd95f8313 \
            --hash=sha256:234ac59ea147c59ee4da87a0c0f098e9c8d169f4dc2a159ef720f1a61bbe27cd \
            --hash=sha256:2369eea1ee4a7610a860d88f268eb39b95cb588acd7235e02fd5a5601773d4fa \
            --hash=sha256:237bdbe6159cff53b4f24f397d43c6336c6b0b42affbe857970cefbb620911c8 \
            --hash=sha256:28bf57629c75e810b6ae989f03c0828d64d6b26a5e205535585f96093e405ed1 \
            --hash=sha256:2967f74ad52c3b98de4c3b32e1a44e32975e008a9cd2a8cc8966d6a5218c5cb2 \
            --hash=sha256:2a75d49014d118e4198bcee5ee0a6f25856b29b12dbf7cd012791f8a6cc5c496 \
            --hash=sha256:2bdfe3ac2e1bbe5b59a1a63721eb3b95fc9b6817ae4a46debbb4e11f6232428d \
            --hash=sha256:2d074908e1aecee37a7635990b2c6d504cd4766c7bc9fc86d63f9c09af3fa11b \
            --hash=sha256:2fb9bd477fdea8684f78791a6de97a953c51831ee2981f8e4f583ff3b9d9687e \
            --hash=sha256:311f30128d7d333eebd7896965bfcfbd0065f1716ec92bd5638d7748eb6f936a \
            --hash=sha256:329ce159e82018d646c7ac45b01a430369d526569ec08516081727a20e9e4af4 \
            --hash=sha256:345b0426edd4e18138d6528aed636de7a9ed169b4aaf9d61a8c19e39d26838ca \
            --hash=sha256:363e2f92b0f0174b2f8238240a1a30142e3db7b957a5dd5689b0e75fb717cc78 \
            --hash=sha256:3a3bd0dcd373514dcec91c411ddb9632c0d7d92aed7093b8c3bbb6d69ca74408 \
            --hash=sha256:3bed14e9c89dcb10e8f3a29f9ccac4955aebe93c71ae803af79265c9ca5644c5 \
            --hash=sha256:44251f18cd68a75b56585dd00dae26183e102cd5e0f9f1466e6df5da2ed64ea3 \
            --hash=sha256:44ecbf16649486d4aebafeaa7ec4c9fed8b88101f4dd612dcaf65d5e815f837f \
            --hash=sha256:4532bff1b8421fd0a320463030c7520f56a79c9024a4e88f01c537316019005a \
            --hash=sha256:49402233c892a461407c512a19435d1ce275543138294f7ef013f0b63d5d3765 \
            --hash=sha256:4c0907b1928a36d5a998d72d64d8eaa7244989f7aaaf947500d3a800c83a3fd6 \
            --hash=sha256:4d86f7aff21ee58f26dcf5ae81a9addbd914115cdebcbb2217e4f0ed8982e146 \
            --hash=sha256:5777ee0881f9499ed0f71cc82cf873d9a0ca8af166dfa0af8ec4e675b7df48e6 \
            --hash=sha256:5df196eb874dae23dcfb968c83d4f8fdccb333330fe1fc278ac5ceeb101003a9 \
            --hash=sha256:619a609aa74ae43d90ed2e89bdd784765de0a25ca761b93e196d938b8fd1dbbd \
            --hash=sha256:6e27f48bcd0957c6d4cb9d6fa6b61d192d0b13d5ef563e5f2ae35feafc0d179c \
            --hash=sha256:6ff8a4a60c227ad87030d76e99cd1698345d4491638dfa6673027c48b3cd395f \
            --hash=sha256:73d94b58ec7fecbc7366247d3b0b10a21681004153238750bb67bd9012414545 \
            --hash=sha256:7461baadb4dc00fd9e0acbe254e3d7d2112e7f92ced2adc96e54ef6501c5f176 \
            --hash=sha256:75832c08354f595c760a804588b9357d34ec00ba1c940c15e31e96d902093770 \
            --hash=sha256:7709f51f5f7c853f0fb938bcd3bc59cdfdc5203635ffd18bf354f6967ea0f824 \
            --hash=sha256:78baa6d91634dfb69ec52a463534bc0df05dbd546209b79a3880a34487f4b84f \
            --hash=sha256:7974a0b5ecd505609e3b19742b60cee7aa2aa2fb3151bc917e6e2646d7667dcf \
            --hash=sha256:7a4f97a081603d2050bfaffdefa5b02a9ec823f8348a572e39032caa8404a487 \
            --hash=sha256:7b1bef6280950ee6c177b326508f86cad7ad4dff12454483b51d8b7d673a2c5d \
            --hash=sha256:7d053096f67cd1241601111b698f5cad775f97ab25d81567d3f59219b5f1adbd \
            --hash=sha256:804a4d582ba6e5b747c625bf1255e6b1507465494a40a2130978bda7b932c90b \
            --hash=sha256:807f52c1f798eef6cf26beb819eeb8819b1622ddfeef9d0977a8502d4db6d534 \
            --hash=sha256:80ed5e856eb7f30115aaf94e4a08114ccc8813e6ed1b5efa74f9f82e8509858f \
            --hash=sha256:8417cb1f36cc0bc7eaba8ccb0e04d55f0ee52df06df3ad55259b9a323555fc8b \
            --hash=sha256:8436c508b408b82d87dc5f62496973a1805cd46727c34440b0d29d8a2f50a6c9 \
            --hash=sha256:89149166622f4db9b4b6a449256291dc87a99ee53151c74cbd82a53c8c2f6ccd \
            --hash=sha256:8bfa33f4f2672964266e940dd22a195989ba31669bd84629f05fab3ef4e2d125 \
            --hash=sha256:8c60ca7339acd497a55b0ea5d506b2a2612afb2826560416f6894e8b5770d4a9 \
            --hash=sha256:91b36a978b5ae0ee86c394f5a54d6ef44db1de0815eb43de826d41d21e4af3de \
            --hash=sha256:955f8851919303c92343d2f66165294848d57e9bba6cf6e3625485a70a038d11 \
            --hash=sha256:97f68b8d6831127e4787ad15e6757232e14e12060bec17091b85eb1486b91d8d \
            --hash=sha256:9b23ca7ef998bc739bf6ffc077c2116917eabcc901f88da1b9856b210ef63f35 \
            --hash=sha256:9f0b8b1c6d84c8034a44893aba5e767bf9c7a211e313a9605d9c617d7083829f \
            --hash=sha256:aabfa34badd18f1da5ec1bc2715cadc8dca465868a4e73a0173466b688f29dda \
            --hash=sha256:ab36c8eb7e454e34e60eb55ca5d241a5d18b2c6244f6827a30e451c42410b5f7 \
            --hash=sha256:b010a7a4fd316c3c484d482922d13044979e78d1861f0e0650423144c616a46a \
            --hash=sha256:b1ac5992a838106edb89654e0aebfc24f5848ae2547d22c2c3f66454daa11971 \
            --hash=sha256:b7b2d86dd06bfc2ade3312a83a5c364c7ec2e3498f8734282c6c3d4b07b346b8 \
            --hash=sha256:b97e690a2118911e39b4042088092771b4ae3fc3aa86518f84b8cf6888dbdb41 \
            --hash=sha256:bc2722592d8998c870fa4e290c2eec2c1569b87fe58618e67d38b4665dfa680d \
            --hash=sha256:c0429126cf75e16c4f0ad00ee0eae4242dc652290f940152ca8c75c3a4b6ee8f \
            --hash=sha256:c30197aa96e8eed02200a83fba2657b4c3acd0f0aa4bdc9f6c1af8e8962e0757 \
            --hash=sha256:c4c3e6da02df6fa1410a7680bd3f63d4f710232d3139089536310d027950696a \
            --hash=sha256:c75cb2a3e389853835e84a2d8fb2b81a10645b503eca9bcb98df6b5a43eb8886 \
            --hash=sha256:c96836c97b1238e9c9e3fe90844c947d5afbf4f4c92762679acfe19927d81d77 \
            --hash=sha256:d7f50a1f8c450f3925cb367d011448c39239bb3eb4117c36a6d354794de4ce76 \
            --hash=sha256:d973f03c0cb71c5ed99037b870f2be986c3c05e63622c017ea9816881d2dd247 \
            --hash=sha256:d98b1668f06378c6dbefec3b92299716b931cd4e6061f3c875a71ced1780ab85 \
            --hash=sha256:d9c3cdf5390dcd29aa8056d13e8e99526cda0305acc038b96b30352aff5ff2bb \
            --hash=sha256:dad3e487649f498dd991eeb901125411559b22e8d7ab25d3aeb1af367df5efd7 \
            --hash=sha256:dccbe65bd2f7f7ec22c4ff99ed56faa1e9f785482b9bbd7c717e26fd723a1d1e \
            --hash=sha256:dd78cfcda14a1ef52584dbb008f7ac81c1328c0f58184bf9a84c49c605002da6 \
            --hash=sha256:e218488cd232553829be0664c2292d3af2eeeb94b32bea483cf79ac6a694e037 \
            --hash=sha256:e358e64305fe12299a08e08978f51fc21fac060dcfcddd95453eabe5b93ed0e1 \
            --hash=sha256:ea0d8d539afa5eb2728aa1932a988a9a7af94f18582ffae4bc10b3fbdad0626e \
            --hash=sha256:eab677309cdb30d047996b36d34caeda1dc91149e4fdca0b1a039b3f79d9a807 \
            --hash=sha256:eb8178fe3dba6450a3e024e95ac49ed3400e506fd4e9e5c32d30adda88cbd407 \
            --hash=sha256:ecddf25bee22fe4fe3737a399d0d177d72bc22be6913acfab364b40bce1ba83c \
            --hash=sha256:eea6ee1db730b3483adf394ea72f808b6e18cf3cb6454b4d86e04fa8c4327a12 \
            --hash=sha256:f08ff5e948271dc7e18a35641d2f11a4cd8dfd5634f55228b691e62b37125eb3 \
            --hash=sha256:f30bf9fd9be89ecb2360c7d94a711f00c09b976258846efe40db3d05828e8089 \
            --hash=sha256:fa88b843d6e211393a37219e6a1c1df99d35e8fd90446f1118f4216e307e48cd \
            --hash=sha256:fc54db6c8593ef7d4b2a331b58653356cf04f67c960f584edb7c3d8c97e8f39e \
            --hash=sha256:fd4ec41f914fa74ad1b8304bbc634b3de73d2a0889bd32076342a573e0779e00 \
            --hash=sha256:ffc9202a29ab3920fa812879e95a9e78b2465fd10be7fcbd042899695d75e616
        idna==3.10 ; python_version >= '3.8' \
            --hash=sha256:12f65c9b470abda6dc35cf8e63cc574b1c52b11df2c86030af0ac09b01b13ea9 \
            --hash=sha256:946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3
        requests==2.32.3 ; python_version >= '3.8' \
            --hash=sha256:55365417734eb18255590a9ff9eb97e9e1da868d4ccd6402399eaf68af20a760 \
            --hash=sha256:70761cfe03c773ceb22aa2f671b4757976145175cdfca038c02654d061d6dcc6
        urllib3==2.2.3 ; python_version >= '3.8' \
            --hash=sha256:ca899ca043dcb1bafa3e262d73aa25c465bfb49e0bd9dd5d59f1d0acba2f8fac \
            --hash=sha256:e7d814a81dad81e6caf2ec9fdedb284ecc9c73076b62654547cc64ccdcae26e9
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 5 packages in [TIME]
    Prepared 5 packages in [TIME]
    Installed 5 packages in [TIME]
     + certifi==2024.12.14
     + charset-normalizer==3.4.1
     + idna==3.10
     + requests==2.32.3
     + urllib3==2.2.3
    "
    );

    Ok(())
}

/// Provide valid hashes for all dependencies with `--require-hashes`.
#[test]
fn verify_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        anyio==4.0.0 \
            --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f \
            --hash=sha256:f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a
        idna==3.6 \
            --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
            --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
            # via anyio
        sniffio==1.3.1 \
            --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
            --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
            # via anyio
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--verify-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Omit a pinned version with `--verify-hashes`.
#[test]
fn verify_hashes_missing_version() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        anyio \
            --hash=sha256:afdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f \
            --hash=sha256:a7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a
        idna==3.6 \
            --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
            --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
            # via anyio
        sniffio==1.3.1 \
            --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
            --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
            # via anyio
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--verify-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// An index must not satisfy a hashed requirement with another project's wheel. Require the
/// mismatched wheel's project at another version so that the wheel can reach installation.
#[tokio::test]
async fn registry_wheel_name_mismatch() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {r"
        validation==1.0.0 --hash=sha256:23ee8bda94d44f5480dccca240b37a4de7c823bc4683d00fd8e5eb85cf056ce6
        ok==2.0.0 --hash=sha256:8163cd4f0477f8e93b856ac6a517fe5fa0f29339291fe2807d5376df685f6697
    "})?;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/simple/validation/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            indoc! {r#"
                {
                    "meta": { "api-version": "1.0" },
                    "name": "validation",
                    "files": [{
                        "filename": "ok-1.0.0-py3-none-any.whl",
                        "url": "/files/ok-1.0.0-py3-none-any.whl",
                        "hashes": {}
                    }]
                }
            "#},
            "application/vnd.pypi.simple.v1+json",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            indoc! {r#"
                {
                    "meta": { "api-version": "1.0" },
                    "name": "ok",
                    "files": [{
                        "filename": "ok-2.0.0-py3-none-any.whl",
                        "url": "/files/ok-2.0.0-py3-none-any.whl",
                        "hashes": {}
                    }]
                }
            "#},
            "application/vnd.pypi.simple.v1+json",
        ))
        .mount(&server)
        .await;
    let wheel = fs::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel))
        .mount(&server)
        .await;
    let wheel = fs::read(
        context
            .workspace_root
            .join("test/links/ok-2.0.0-py3-none-any.whl"),
    )?;
    Mock::given(method("GET"))
        .and(path("/files/ok-2.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("--no-deps")
        .arg("-r")
        .arg("requirements.txt")
        .arg("--index-url")
        .arg(format!("{}/simple", server.uri())), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of validation==1.0.0 and you require validation==1.0.0, we can conclude that your requirements are unsatisfiable.

    hint: The index at `http://[LOCALHOST]/simple` listed a wheel for `ok` when queried for `validation`; the wheel was ignored
    ");

    Ok(())
}

/// Ignore a mismatched wheel when another index has a valid wheel.
#[tokio::test]
async fn registry_wheel_name_mismatch_other_index() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/bad/simple/validation/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<a href="/files/ok-1.0.0-py3-none-any.whl">ok-1.0.0-py3-none-any.whl</a>"#,
            "text/html",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/good/simple/validation/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<a href="/files/validation-1.0.0-py3-none-any.whl">validation-1.0.0-py3-none-any.whl</a>"#,
            "text/html",
        ))
        .mount(&server)
        .await;
    let wheel = fs::read(
        context
            .workspace_root
            .join("test/links/validation-1.0.0-py3-none-any.whl"),
    )?;
    Mock::given(method("GET"))
        .and(path("/files/validation-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("--no-deps")
        .arg("validation==1.0.0")
        .arg("--index-url")
        .arg(format!("{}/good/simple", server.uri()))
        .arg("--extra-index-url")
        .arg(format!("{}/bad/simple", server.uri()))
        .arg("--index-strategy=unsafe-best-match"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + validation==1.0.0
    ");

    Ok(())
}

/// The default strategy does not fall through to another index after filtering a mismatched wheel.
/// The rejection remains available for the diagnostic when the cached response is used offline.
#[tokio::test]
async fn registry_wheel_name_mismatch_first_index() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/bad/simple/validation/"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Cache-Control", "public, max-age=3600")
                .set_body_raw(
                    r#"<a href="/files/ok-1.0.0-py3-none-any.whl">ok-1.0.0-py3-none-any.whl</a>"#,
                    "text/html",
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/good/simple/validation/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<a href="/files/validation-1.0.0-py3-none-any.whl">validation-1.0.0-py3-none-any.whl</a>"#,
            "text/html",
        ))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("--no-deps")
        .arg("--dry-run")
        .arg("validation==1.0.0")
        .arg("--index-url")
        .arg(format!("{}/good/simple", server.uri()))
        .arg("--extra-index-url")
        .arg(format!("{}/bad/simple", server.uri())), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of validation==1.0.0 and you require validation==1.0.0, we can conclude that your requirements are unsatisfiable.

    hint: The index at `http://[LOCALHOST]/bad/simple` listed a wheel for `ok` when queried for `validation`; the wheel was ignored
    ");

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("--no-deps")
        .arg("--dry-run")
        .arg("--offline")
        .arg("validation==1.0.0")
        .arg("--index-url")
        .arg(format!("{}/good/simple", server.uri()))
        .arg("--extra-index-url")
        .arg(format!("{}/bad/simple", server.uri())), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of validation==1.0.0 and you require validation==1.0.0, we can conclude that your requirements are unsatisfiable.

    hint: The index at `http://[LOCALHOST]/bad/simple` listed a wheel for `ok` when queried for `validation`; the wheel was ignored
    ");

    Ok(())
}

/// Ignore a mismatched wheel when `--find-links` has a valid wheel.
#[tokio::test]
async fn registry_wheel_name_mismatch_find_links() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/simple/validation/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<a href="/files/ok-1.0.0-py3-none-any.whl">ok-1.0.0-py3-none-any.whl</a>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg("validation==1.0.0")
        .arg("--index-url")
        .arg(format!("{}/simple", server.uri()))
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + validation==1.0.0
    ");

    Ok(())
}

/// Provide the wrong hash with `--verify-hashes`.
#[test]
fn verify_hashes_mismatch() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        idna==3.6 \
            --hash=sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2 \
            --hash=sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc
    "})?;

    // Raise an error.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg("-r")
        .arg("requirements.txt")
        .arg("--verify-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `idna==3.6`
      cause: Hash mismatch for `idna==3.6`

             Expected:
               sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2
               sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc

             Computed:
               sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
    "
    );

    // Disabling required hashes must still reject mismatched hashes when provided.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-require-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `idna==3.6`
      cause: Hash mismatch for `idna==3.6`

             Expected:
               sha256:2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2
               sha256:f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc

             Computed:
               sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
    "
    );

    uv_snapshot!(context.pip_install()
        .arg("--no-deps")
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-verify-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    Ok(())
}

/// Verify hashes on arbitrary-equality pins in both checking modes.
#[test]
fn verify_hashes_exact_equal() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "ok===1.0.0 --hash=sha256:0000000000000000000000000000000000000000000000000000000000000000",
    )?;

    allow_duplicates! {
        for hash_mode in ["--verify-hashes", "--require-hashes"] {
            uv_snapshot!(context.filters(), context.pip_install()
                .arg("-r")
                .arg("requirements.txt")
                .arg("--no-index")
                .arg("--find-links")
                .arg(context.workspace_root.join("test/links/"))
                .arg(hash_mode), @"
            exit_code: 1 (failure)
            ----- stderr -----
            Resolved 1 package in [TIME]
            error: Failed to download `ok==1.0.0`
              cause: Hash mismatch for `ok==1.0.0`

                     Expected:
                       sha256:0000000000000000000000000000000000000000000000000000000000000000

                     Computed:
                       sha256:79f0b33e6ce1e09eaa1784c8eee275dfe84d215d9c65c652f07c18e85fdaac5f
            ");
        }
    }

    Ok(())
}

/// A public version pin's hash must also protect a selected local version.
#[test]
fn verify_hashes_public_pin_local_version() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let name = "hash-probe".parse()?;
    let public_version = "1.0.0".parse()?;
    let local_version = "1.0.0+local".parse()?;
    let (_, public_wheel) = WheelBuilder::new(&name, &public_version).build();
    let (local_wheel_filename, local_wheel) = WheelBuilder::new(&name, &local_version).build();
    let public_hash = hex::encode(Sha256::digest(&public_wheel));
    let local_hash = hex::encode(Sha256::digest(&local_wheel));
    let context = context
        .with_filter((public_hash.clone(), "[PUBLIC_HASH]"))
        .with_filter((local_hash.clone(), "[LOCAL_HASH]"));

    let links = context.temp_dir.child("links");
    links.create_dir_all()?;
    fs::write(links.child(local_wheel_filename).path(), local_wheel)?;
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&format!("hash-probe==1.0.0 --hash=sha256:{public_hash}"))?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .arg("--verify-hashes"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `hash-probe==1.0.0+local`
      cause: Hash mismatch for `hash-probe==1.0.0+local`

             Expected:
               sha256:[PUBLIC_HASH]

             Computed:
               sha256:[LOCAL_HASH]
    ");

    // A hash for `==1.0.0+local` takes precedence over the hash for `==1.0.0`.
    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str(&format!(
        "hash-probe==1.0.0+local --hash=sha256:{local_hash}"
    ))?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("-c")
        .arg("constraints.txt")
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .arg("--verify-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + hash-probe==1.0.0+local
    ");

    Ok(())
}

/// Provide the correct hash with `--verify-hashes`.
#[test]
fn verify_hashes_match() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        idna==3.6 \
            --hash=sha256:9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca \
            --hash=sha256:c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("--no-deps")
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6
    "
    );

    Ok(())
}

/// Allow unhashed transitive dependencies with `--no-require-hashes`.
#[test]
fn verify_hashes_omit_dependency() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write to a requirements file.
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    // Verify the supplied hash without requiring hashes for transitive dependencies.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--verify-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "anyio==4.0.0 --hash=sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
    )?;

    // Verify the supplied hash without requiring hashes for transitive dependencies.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--no-require-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// We allow `--verify-hashes` for editable dependencies.
#[test]
fn verify_hashes_editable() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&indoc::formatdoc! {r"
        -e file://{workspace_root}/test/packages/black_editable[d]
        ",
        workspace_root = context.workspace_root.simplified_display(),
    })?;

    // Install the editable packages.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg(requirements_txt.path())
        .arg("--verify-hashes"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 8 packages in [TIME]
    Installed 8 packages in [TIME]
     + aiohttp==3.9.3
     + aiosignal==1.3.1
     + attrs==23.2.0
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
     + frozenlist==1.4.1
     + idna==3.6
     + multidict==6.0.5
     + yarl==1.9.4
    "
    );

    Ok(())
}

/// Allow arguments within a `requirements.txt` file to be quoted or unquoted, as in the CLI.
#[test]
fn double_quoted_arguments() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_in = context.temp_dir.child("constraints.in");
    constraints_in.write_str(indoc::indoc! {r"
        iniconfig==1.0.0
    "})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str(indoc::indoc! {r#"
       --constraint "./constraints.in"

        iniconfig
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.in"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==1.0.0
    "
    );

    Ok(())
}

/// Allow arguments within a `requirements.txt` file to be quoted or unquoted, as in the CLI.
#[test]
fn single_quoted_arguments() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_in = context.temp_dir.child("constraints.in");
    constraints_in.write_str(indoc::indoc! {r"
        iniconfig==1.0.0
    "})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str(indoc::indoc! {r"
       --constraint './constraints.in'

        iniconfig
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.in"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==1.0.0
    "
    );

    Ok(())
}

/// Allow arguments within a `requirements.txt` file to be quoted or unquoted, as in the CLI.
#[test]
fn unquoted_arguments() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_in = context.temp_dir.child("constraints.in");
    constraints_in.write_str(indoc::indoc! {r"
        iniconfig==1.0.0
    "})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str(indoc::indoc! {r"
       --constraint ./constraints.in

        iniconfig
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.in"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==1.0.0
    "
    );

    Ok(())
}

/// Allow arguments within a `requirements.txt` file to be quoted or unquoted, as in the CLI.
#[test]
fn concatenated_quoted_arguments() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let constraints_in = context.temp_dir.child("constraints.in");
    constraints_in.write_str(indoc::indoc! {r"
        iniconfig==1.0.0
    "})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str(indoc::indoc! {r#"
       --constraint "./constr""aints.in"

        iniconfig
    "#})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.in"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==1.0.0
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-git")]
fn tool_uv_sources() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    // Use a subdir to test path normalization.
    let require_path = "some_dir/pyproject.toml";
    let pyproject_toml = context.temp_dir.child(require_path);
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "foo"
        version = "0.0.0"
        dependencies = [
          "tqdm>4,<=5",
          "packaging @ git+https://github.com/pypa/packaging@32deafe8668a2130a3366b98154914d188f3718e",
          "poetry_editable",
          "urllib3 @ https://files.pythonhosted.org/packages/a2/73/a68704750a7679d0b6d3ad7aa8d4da8e14e151ae82e6fee774e6e0d05ec8/urllib3-2.2.1-py3-none-any.whl",
          # Windows consistency
          "colorama>0.4,<5",
        ]

        [project.optional-dependencies]
        utils = [
            "charset-normalizer==3.4.0"
        ]
        dont_install_me = [
            "broken @ https://example.org/does/not/exist.tar.gz"
        ]

        [tool.uv.sources]
        tqdm = { url = "https://files.pythonhosted.org/packages/a5/d6/502a859bac4ad5e274255576cd3e15ca273cdb91731bc39fb840dd422ee9/tqdm-4.66.0-py3-none-any.whl" }
        charset-normalizer = { git = "https://github.com/jawah/charset_normalizer", rev = "ffdf7f5f08beb0ceb92dc0637e97382ba27cecfa" }
        poetry_editable = { path = "../poetry_editable", editable = true }
    "#})?;

    let project_root = fs_err::canonicalize(std::env::current_dir()?.join("../.."))?;
    fs_err::create_dir_all(context.temp_dir.join("poetry_editable/poetry_editable"))?;
    fs_err::copy(
        project_root.join("test/packages/poetry_editable/pyproject.toml"),
        context.temp_dir.join("poetry_editable/pyproject.toml"),
    )?;
    fs_err::copy(
        project_root.join("test/packages/poetry_editable/poetry_editable/__init__.py"),
        context
            .temp_dir
            .join("poetry_editable/poetry_editable/__init__.py"),
    )?;

    // Install the editable packages.
    uv_snapshot!(context.filters(), windows_filters=false, context.pip_install()
        .arg("-r")
        .arg(require_path)
        .arg("--extra")
        .arg("utils"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 9 packages in [TIME]
    Prepared 9 packages in [TIME]
    Installed 9 packages in [TIME]
     + anyio==4.3.0
     + charset-normalizer==3.4.1 (from git+https://github.com/jawah/charset_normalizer@ffdf7f5f08beb0ceb92dc0637e97382ba27cecfa)
     + colorama==0.4.6
     + idna==3.6
     + packaging==24.1.dev0 (from git+https://github.com/pypa/packaging@32deafe8668a2130a3366b98154914d188f3718e)
     + poetry-editable==0.1.0 (from file://[TEMP_DIR]/poetry_editable)
     + sniffio==1.3.1
     + tqdm==4.66.0 (from https://files.pythonhosted.org/packages/a5/d6/502a859bac4ad5e274255576cd3e15ca273cdb91731bc39fb840dd422ee9/tqdm-4.66.0-py3-none-any.whl)
     + urllib3==2.2.1 (from https://files.pythonhosted.org/packages/a2/73/a68704750a7679d0b6d3ad7aa8d4da8e14e151ae82e6fee774e6e0d05ec8/urllib3-2.2.1-py3-none-any.whl)
    "
    );

    // Re-install the editable packages.
    uv_snapshot!(context.filters(), windows_filters=false, context.pip_install()
        .arg("-r")
        .arg(require_path)
        .arg("--extra")
        .arg("utils"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 9 packages in [TIME]
    Checked 9 packages in [TIME]
    "
    );
    Ok(())
}

#[test]
fn tool_uv_sources_is_in_preview() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "foo"
        version = "0.0.0"
        dependencies = [
          "iniconfig>1,<=2",
        ]

        [tool.uv.sources]
        iniconfig = { url = "https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl" }
    "#})?;

    // Install the editable packages.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0 (from https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl)
    "
    );

    Ok(())
}

/// Allow transitive URLs via recursive extras.
#[test]
fn recursive_extra_transitive_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.0.0"
        dependencies = []

        [project.optional-dependencies]
        all = [
            "project[docs]",
        ]
        docs = [
            "iniconfig @ https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl",
        ]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    context.temp_dir.child("src/project/__init__.py").touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(".[all]"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0 (from https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl)
     + project==0.0.0 (from file://[TEMP_DIR]/)
    ");

    Ok(())
}

/// If a package is requested as both editable and non-editable, always install it as editable.
#[test]
fn prefer_editable() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .arg(context.workspace_root.join("test/packages/black_editable")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    "
    );

    // Validate that `black.pth` was created.
    let path = context.site_packages().join("black.pth");
    assert!(path.is_file());

    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&format!(
        "black @ file://{}/test/packages/black_editable",
        context.workspace_root.simplified_display()
    ))?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    "
    );

    // Validate that `black.pth` was created.
    let path = context.site_packages().join("black.pth");
    assert!(path.is_file());

    Ok(())
}

/// Create a local PEP 503-compatible index containing the `tqdm` test wheel.
fn create_local_index_with_tqdm(context: &TestContext, root: &Path) -> Result<()> {
    let tqdm = root.join("tqdm");
    fs_err::create_dir_all(&tqdm)?;

    let index = tqdm.join("index.html");
    fs_err::write(
        index,
        indoc::formatdoc! {r#"
        <!DOCTYPE html>
        <html>
          <head>
            <meta name="pypi:repository-version" content="1.1" />
          </head>
          <body>
            <h1>Links for tqdm</h1>
            <a
              href="{}/tqdm-1000.0.0-py3-none-any.whl"
              data-requires-python=">=3.8"
            >
              tqdm-1000.0.0-py3-none-any.whl
            </a>
          </body>
        </html>
    "#, SafeUrl::from_directory_path(context.workspace_root.join("test/links/")).unwrap().as_str()},
    )?;
    Ok(())
}

/// Resolve against a local directory laid out as a PEP 503-compatible index.
#[test]
fn local_index_absolute() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let root = context.temp_dir.child("simple-html");
    create_local_index_with_tqdm(&context, root.path())?;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("tqdm")
        .arg("--index-url")
        .arg(SafeUrl::from_directory_path(root).unwrap().as_str()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    Ok(())
}

/// Resolve against a local directory laid out as a PEP 503-compatible index, provided via a
/// relative path on the CLI.
#[test]
fn local_index_relative() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let root = context.temp_dir.child("simple-html");
    create_local_index_with_tqdm(&context, root.path())?;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("tqdm")
        .arg("--index-url")
        .arg("./simple-html"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    Ok(())
}

#[cfg(windows)]
fn drive_letter(path: &Path) -> Result<char> {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Ok(char::from(drive)),
            prefix => anyhow::bail!("expected a disk path, found {prefix:?}"),
        },
        component => anyhow::bail!("expected a Windows path prefix, found {component:?}"),
    }
}

/// A drive-relative wheel requirement uses the working directory on the specified drive.
#[cfg(windows)]
#[test]
fn local_wheel_drive_relative() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let drive = drive_letter(context.temp_dir.path())?;
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"1.0.0".parse()?).build();
    fs::write(context.temp_dir.join(&filename), wheel)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("foo @ {drive}:{filename}")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + foo==1.0.0 (from file://[TEMP_DIR]/foo-1.0.0-py3-none-any.whl)
    ");

    Ok(())
}

/// Resolve a drive-relative index against the working directory selected by `--directory`.
#[cfg(windows)]
#[test]
fn local_index_drive_relative() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let drive = drive_letter(context.temp_dir.path())?;

    let root = context.temp_dir.child("simple-html");
    create_local_index_with_tqdm(&context, root.path())?;

    uv_snapshot!(context.filters(), context.pip_install()
        .current_dir(root.path())
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("tqdm")
        .arg("--directory")
        .arg("..")
        .arg("--index-url")
        .arg(format!("{drive}:simple-html")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    Ok(())
}

/// Resolve against a local directory laid out as a PEP 503-compatible index, provided via a
/// `requirements.txt` file.
#[test]
fn local_index_requirements_txt_absolute() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let root = context.temp_dir.child("simple-html");
    create_local_index_with_tqdm(&context, root.path())?;

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&indoc::formatdoc! {r"
        --index-url {}
        tqdm
    ", SafeUrl::from_directory_path(root).unwrap().as_str()})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    Ok(())
}

/// Resolve against a local directory laid out as a PEP 503-compatible index, provided via a
/// relative path in a `requirements.txt` file.
#[test]
fn local_index_requirements_txt_relative() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let root = context.temp_dir.child("simple-html");
    create_local_index_with_tqdm(&context, root.path())?;

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        r"
        --index-url ./simple-html
        tqdm
    ",
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + tqdm==1000.0.0
    "
    );

    Ok(())
}

/// Resolve against a local directory laid out as a PEP 503-compatible index, falling back to
/// the default index.
#[test]
fn local_index_fallback() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let root = context.temp_dir.child("simple-html");
    fs_err::create_dir_all(&root)?;

    let tqdm = root.child("tqdm");
    fs_err::create_dir_all(&tqdm)?;

    let index = tqdm.child("index.html");
    index.write_str(
        r#"
        <!DOCTYPE html>
        <html>
          <head>
            <meta name="pypi:repository-version" content="1.1" />
          </head>
          <body>
            <h1>Links for tqdm</h1>
          </body>
        </html>
    "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig")
        .arg("--extra-index-url")
        .arg(SafeUrl::from_directory_path(root).unwrap().as_str()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

#[test]
fn accept_existing_prerelease() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_counts();
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("Flask==2.0.0rc1")?;

    // Install a pre-release version of `flask`.
    uv_snapshot!(context.filters(), context.pip_install().arg("Flask==2.0.0rc1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + click==8.1.7
     + flask==2.0.0rc1
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    "
    );

    // Install `flask-login`, without enabling pre-releases. The existing version of `flask` should
    // still be accepted.
    uv_snapshot!(context.filters(), context.pip_install().arg("flask-login==0.6.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + flask-login==0.6.0
    "
    );

    Ok(())
}

/// Allow `pip install` of an unmanaged project.
#[test]
fn unmanaged() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[project]
    name = "example"
    version = "0.0.0"
    dependencies = [
      "anyio==3.7.0"
    ]

    [tool.uv]
    managed = false
    "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install().arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==3.7.0
     + example==0.0.0 (from file://[TEMP_DIR]/)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

#[test]
fn install_relocatable() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Remake the venv as relocatable
    context
        .venv()
        .arg(context.venv.as_os_str())
        .arg("--clear")
        .arg("--python")
        .arg("3.12")
        .arg("--relocatable")
        .assert()
        .success();

    // CPython development builds record a local version in pyvenv.cfg.
    let pyvenv_cfg = context.venv.child("pyvenv.cfg");
    pyvenv_cfg.write_str(&PyVenvConfiguration::set(
        &context.read(&pyvenv_cfg),
        "version_info",
        "3.12.0+dev",
    ))?;

    // Install a package with a hello-world console script entrypoint.
    // (we use black_editable because it's convenient, but we don't actually install it as editable)
    context
        .pip_install()
        .arg(context.workspace_root.join("test/packages/black_editable"))
        .assert()
        .success();

    // Script should run correctly in-situ.
    let script_path = if cfg!(windows) {
        context.venv.child(r"Scripts\black.exe")
    } else {
        context.venv.child("bin/black")
    };
    Command::new(script_path.as_os_str())
        .assert()
        .success()
        .stdout(predicate::str::contains("Hello world!"));

    // Relocate the venv, and see if it still works.
    let new_venv_path = context.venv.with_file_name("relocated");
    fs::rename(context.venv, new_venv_path.clone())?;

    let script_path = if cfg!(windows) {
        new_venv_path.join(r"Scripts\black.exe")
    } else {
        new_venv_path.join("bin/black")
    };
    Command::new(script_path.as_os_str())
        .assert()
        .success()
        .stdout(predicate::str::contains("Hello world!"));

    // Relocatable entrypoint should still be usable even if symlinked.
    // Only testable on POSIX since symlinks require elevated privilege on Windows
    #[cfg(unix)]
    {
        let script_symlink_path = context.temp_dir.join("black");
        fs_err::os::unix::fs::symlink(script_path, script_symlink_path.clone())?;
        Command::new(script_symlink_path.as_os_str())
            .assert()
            .success()
            .stdout(predicate::str::contains("Hello world!"));
    }

    Ok(())
}

#[cfg(unix)]
#[test]
fn install_script_with_symlinked_lib() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let lib = context.venv.join("lib");
    let usr = context.venv.join("usr");
    fs::create_dir_all(&usr)?;
    fs::rename(&lib, usr.join("lib"))?;
    symlink("usr/lib", &lib)?;
    fs::create_dir_all(usr.join("bin"))?;

    // Resolving the RECORD path through lib would install black in usr/bin.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.workspace_root.join("test/packages/black_editable")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + black==0.1.0 (from file://[WORKSPACE]/test/packages/black_editable)
    ");

    let launcher = context.venv.join("bin/black");
    Command::new(&launcher)
        .assert()
        .success()
        .stdout(predicate::str::contains("Hello world!"));
    assert!(!usr.join("bin/black").exists());

    context.pip_uninstall().arg("black").assert().success();
    assert!(!launcher.exists());

    Ok(())
}

/// Resolving `../../../bin/demo` through a shallower site-packages symlink
/// would overwrite or delete a file outside the virtual environment.
#[cfg(unix)]
#[test]
fn install_script_with_symlinked_site_packages() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let site_packages = context.site_packages();
    fs::rename(&site_packages, context.venv.join("lib/packages"))?;
    symlink("../packages", &site_packages)?;
    let outside = context.temp_dir.child("bin/demo");
    outside.write_str("keep")?;

    let wheel = wheel_with_entrypoint(&context, "console_scripts", "demo")?;
    context.pip_install().arg(&wheel).assert().success();
    let launcher = context.venv.join("bin/demo");
    assert!(launcher.is_file());
    assert_eq!(context.read(&outside), "keep");

    context.pip_uninstall().arg("foo").assert().success();
    assert!(!launcher.exists());
    assert_eq!(context.read(&outside), "keep");

    Ok(())
}

/// Install requesting Python 3.12 when the virtual environment uses 3.11
#[test]
fn install_incompatible_python_version() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    // Initialize the virtual environment with 3.11
    context.reset_venv();

    // Request Python 3.12; which should fail
    uv_snapshot!(context.filters(), context.pip_install().arg("-p").arg("3.12")
        .arg("anyio"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No virtual environment found for Python 3.12

    hint: Run `uv venv` to create an environment, or pass `--system` to install into a non-virtual environment
    "
    );
}

/// Install requesting Python 3.12 when the virtual environment uses 3.11, but there's also
/// a broken interpreter in the PATH.
#[test]
#[cfg(unix)]
fn install_incompatible_python_version_interpreter_broken_in_path() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    // Initialize the virtual environment with 3.11
    context.reset_venv();

    // Create a "broken" Python executable in the test context `bin`
    let contents = r"#!/bin/sh
    echo 'error: intentionally broken python executable' >&2
    exit 1";
    let python = context
        .bin_dir
        .join(format!("python3{}", std::env::consts::EXE_SUFFIX));
    fs_err::write(&python, contents)?;

    let mut perms = fs_err::metadata(&python)?.permissions();
    perms.set_mode(0o755);
    fs_err::set_permissions(&python, perms)?;

    // Put the broken interpreter _before_ the other interpreters in the PATH
    let path = std::env::join_paths(
        std::iter::once(context.bin_dir.to_path_buf())
            .chain(std::env::split_paths(&context.python_path())),
    )
    .unwrap();

    // Request Python 3.12, which should fail since the virtual environment does not have a matching
    // version.
    // Since the broken interpreter is at the front of the PATH, this query error should be raised
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-p").arg("3.12")
        .arg("anyio")
        // In tests, we ignore `PATH` during Python discovery so we need to add the context `bin`
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, path.as_os_str()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to inspect Python interpreter from first executable in the search path at `[BIN]/python3`
      cause: Querying Python at `[BIN]/python3` failed with exit status exit status: 1

             [stderr]
             error: intentionally broken python executable
    "
    );

    // Put the broken interpreter _after_ the other interpreters in the PATH
    let path = std::env::join_paths(
        std::env::split_paths(&context.python_path())
            .chain(std::iter::once(context.bin_dir.to_path_buf())),
    )
    .unwrap();

    // Since the broken interpreter is not at the front of the PATH, the query error should not be
    // raised
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-p").arg("3.12")
        .arg("anyio")
        // In tests, we ignore `PATH` during Python discovery so we need to add the context `bin`
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, path.as_os_str()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No virtual environment found for Python 3.12

    hint: Run `uv venv` to create an environment, or pass `--system` to install into a non-virtual environment
    "
    );

    Ok(())
}

/// Emit dedicated error message when installing Conda `environment.yml`
#[test]
fn install_unsupported_environment_yml() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let environment_yml = context.temp_dir.child("environment.yml");
    environment_yml.write_str(indoc! {r"
        name: test-env
        channels:
          - conda-forge
        dependencies:
          - python>=3.12
    "})?;

    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("environment.yml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Conda environment files (i.e., `environment.yml`) are not supported
    ");

    Ok(())
}

/// Include a `build_constraints.txt` file with an incompatible constraint.
#[test]
fn incompatible_build_constraint() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools==1")?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2")
        .arg("--build-constraint")
        .arg("build_constraints.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `requests==1.2.0`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because you require setuptools>=40.8.0 and setuptools==1, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

/// Include a `build_constraints.txt` file with an incompatible constraint from stdin.
#[test]
#[expect(clippy::disallowed_types)]
fn incompatible_build_constraint_from_stdin() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools==1")?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2")
        .arg("--build-constraint")
        .arg("-")
        .stdin(std::fs::File::open(constraints_txt)?), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `requests==1.2.0`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because you require setuptools>=40.8.0 and setuptools==1, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

/// Include a `build_constraints.txt` file with a compatible constraint.
#[test]
fn compatible_build_constraint() -> Result<()> {
    let context = uv_test::test_context!("3.9");

    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools>=40")?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2")
        .arg("--build-constraint")
        .arg("build_constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + requests==1.2.0
    "
    );

    Ok(())
}

/// Include `build-constraint-dependencies` in pyproject.toml with an incompatible constraint.
#[test]
fn incompatible_build_constraint_in_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[tool.uv]
build-constraint-dependencies = [
    "setuptools==1",
]
"#,
    )?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `requests==1.2.0`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because you require setuptools>=40.8.0 and setuptools==1, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

/// Include a `build_constraints.txt` file with a compatible constraint.
#[cfg(feature = "test-python-eol")]
#[test]
fn compatible_build_constraint_in_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context!("3.8");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[tool.uv]
build-constraint-dependencies = [
    "setuptools==40.8.0",
]
"#,
    )?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + requests==1.2.0
    "
    );

    Ok(())
}

/// Merge `build_constraints.txt` with `build-constraint-dependencies` in pyproject.toml with an incompatible constraint.
#[test]
fn incompatible_build_constraint_merged_with_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    // Incompatible setuptools version in pyproject.toml, compatible in build_constraints.txt.
    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools>=40")?;
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[tool.uv]
build-constraint-dependencies = [
    "setuptools==1",
]
"#,
    )?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2")
        .arg("--build-constraint")
        .arg("build_constraints.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `requests==1.2.0`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because you require setuptools>=40 and setuptools==1, we can conclude that your requirements are unsatisfiable.
    "
    );

    // Compatible setuptools version in pyproject.toml, incompatible in build_constraints.txt.
    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools==1")?;
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[tool.uv]
build-constraint-dependencies = [
    "setuptools>=40",
]
"#,
    )?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2")
        .arg("--build-constraint")
        .arg("build_constraints.txt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `requests==1.2.0`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because you require setuptools==1 and setuptools>=40, we can conclude that your requirements are unsatisfiable.
    "
    );

    Ok(())
}

/// Merge `build_constraints.txt` with `build-constraint-dependencies` in pyproject.toml with a compatible constraint.
#[test]
fn compatible_build_constraint_merged_with_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context!("3.9");

    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools>=40")?;
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"[tool.uv]
build-constraint-dependencies = [
    "setuptools>=1",
]
"#,
    )?;

    uv_snapshot!(context.pip_install()
        .arg("requests==1.2")
        .arg("--build-constraint")
        .arg("build_constraints.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + requests==1.2.0
    "
    );
    Ok(())
}

#[test]
fn install_build_isolation_package() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a package.
    let package = context.temp_dir.child("project");
    package.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = [
            "iniconfig @ https://files.pythonhosted.org/packages/d7/4b/cbd8e699e64a6f16ca3a8220661b5f83792b3017d0f79807cb8708d33913/iniconfig-2.0.0.tar.gz",
        ]
        "#,
    )?;

    // Running `uv pip install` should fail for iniconfig.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-build-isolation-package")
        .arg("iniconfig")
        .arg(package.path()), @r#"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `iniconfig @ https://files.pythonhosted.org/packages/d7/4b/cbd8e699e64a6f16ca3a8220661b5f83792b3017d0f79807cb8708d33913/iniconfig-2.0.0.tar.gz`
      cause: The build backend returned an error
      cause: Call to `hatchling.build.prepare_metadata_for_build_wheel` failed (exit status: 1)

             [stderr]
             Traceback (most recent call last):
               File "<string>", line 8, in <module>
             ModuleNotFoundError: No module named 'hatchling'

    hint: This error likely indicates that `iniconfig` depends on `hatchling`, but doesn't declare it as a build dependency. If `iniconfig` is a first-party package, consider adding `hatchling` to its `build-system.requires`. Otherwise, either add it to your `pyproject.toml` under:

    [tool.uv.extra-build-dependencies]
    iniconfig = ["hatchling"]

    or `uv pip install hatchling` into the environment and re-run with `--no-build-isolation`.
    "#
    );

    // Install `hatchinling`, `hatch-vs` for iniconfig
    uv_snapshot!(context.filters(), context.pip_install().arg("hatchling").arg("hatch-vcs"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 9 packages in [TIME]
    Prepared 9 packages in [TIME]
    Installed 9 packages in [TIME]
     + hatch-vcs==0.4.0
     + hatchling==1.22.4
     + packaging==24.0
     + pathspec==0.12.1
     + pluggy==1.4.0
     + setuptools==69.2.0
     + setuptools-scm==8.0.4
     + trove-classifiers==2024.3.3
     + typing-extensions==4.10.0
    ");

    // Running `uv pip install` should succeed.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-build-isolation-package")
        .arg("iniconfig")
        .arg(package.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
    Prepared 1 package without build isolation in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0 (from https://files.pythonhosted.org/packages/d7/4b/cbd8e699e64a6f16ca3a8220661b5f83792b3017d0f79807cb8708d33913/iniconfig-2.0.0.tar.gz)
     + project==0.1.0 (from file://[TEMP_DIR]/project)
    ");

    Ok(())
}

/// Install a package with an unsupported extension.
#[test]
fn invalid_extension() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("ruff @ https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6.tar.baz")
        , @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: `ruff @ https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6.tar.baz`
      cause: Expected direct URL (`https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6.tar.baz`) to end in a supported file extension: `.whl`, `.tar.gz`, `.zip`, `.tar.bz2`, `.tar.lz`, `.tar.lzma`, `.tar.xz`, `.tar.zst`, `.tar`, `.tbz`, `.tgz`, `.tlz`, or `.txz`
             ruff @ https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6.tar.baz
                    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
    ");
}

/// Install a package without unsupported extension.
#[test]
fn no_extension() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("ruff @ https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6")
        , @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: `ruff @ https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6`
      cause: Expected direct URL (`https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6`) to end in a supported file extension: `.whl`, `.tar.gz`, `.zip`, `.tar.bz2`, `.tar.lz`, `.tar.lzma`, `.tar.xz`, `.tar.zst`, `.tar`, `.tbz`, `.tgz`, `.tlz`, or `.txz`
             ruff @ https://files.pythonhosted.org/packages/f7/69/96766da2cdb5605e6a31ef2734aff0be17901cefb385b885c2ab88896d76/ruff-0.5.6
                    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
    ");
}

/// Regression test for: <https://github.com/astral-sh/uv/pull/6646>
#[test]
fn switch_python_version() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("iniconfig ; python_version == '3.12'")?;

    // Install `iniconfig`.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    requirements_txt.write_str(indoc! {"
        iniconfig ; python_version == '3.12'
        anyio ; python_version < '3.12'
    "})?;

    // Add `anyio`, though it's only installed because of `--python-version`.
    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--python-version")
        .arg("3.11"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    ");

    Ok(())
}

/// See: <https://github.com/astral-sh/uv/pull/6714>
#[test]
#[cfg(feature = "test-slow")]
fn stale_egg_info() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a project with dynamic metadata (version).
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        dynamic = ["version"]

        dependencies = ["iniconfig"]
        "#
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + project==0.0.0 (from file://[TEMP_DIR]/)
    "
    );

    // Ensure that `.egg-info` exists.
    let egg_info = context.temp_dir.child("project.egg-info");
    egg_info.assert(predicates::path::is_dir());

    // Change the metadata.
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        dynamic = ["version"]

        dependencies = ["anyio"]
        "#
    })?;

    // Reinstall. Ensure that the metadata is updated.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     ~ project==0.0.0 (from file://[TEMP_DIR]/)
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Avoid using a compatible, cached wheel if there's another, more compatible wheel returned by
/// the resolver.
///
/// See: <https://github.com/astral-sh/uv/issues/12273>
#[test]
fn avoid_cached_wheel() {
    let context = uv_test::test_context_with_versions!(&["3.10", "3.11"]);

    // Create a Python 3.10 environment.
    context
        .venv()
        .arg("--python")
        .arg("3.10")
        .arg(".venv-3.10")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python")
        .arg(".venv-3.10")
        .arg("multiprocess"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.10.[X] environment at: .venv-3.10
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + dill==0.3.8
     + multiprocess==0.70.16
    "
    );

    // Create a Python 3.11 environment.
    context
        .venv()
        .arg("--python")
        .arg("3.11")
        .arg(".venv-3.11")
        .assert()
        .success();

    // `multiprocessing` should be re-downloaded (i.e., we should have a `Prepare` step here).
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python")
        .arg(".venv-3.11")
        .arg("multiprocess"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.11.[X] environment at: .venv-3.11
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 2 packages in [TIME]
     + dill==0.3.8
     + multiprocess==0.70.16
    "
    );
}

/// `suds-community` has an incorrect layout whereby the wheel includes `suds_community.egg-info` at
/// the top-level. We're then under the impression that `suds` is installed twice, but when we go to
/// uninstall the second "version", we can't find the `egg-info` directory.
#[test]
fn missing_top_level() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("suds-community==0.8.5"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + suds-community==0.8.5
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("suds-community==0.8.5"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    warning: Failed to uninstall package at `[SITE_PACKAGES]/suds_community.egg-info` due to missing `top_level.txt` file. Installation may result in an incomplete environment.
    Uninstalled 2 packages in [TIME]
    Installed 1 package in [TIME]
     ~ suds-community==0.8.5
    "
    );
}

/// Show a dedicated error when the user attempts to install `sklearn`.
#[test]
fn sklearn() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install().arg("sklearn"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `sklearn==0.0.post12`
      cause: The build backend returned an error
      cause: Call to `setuptools.build_meta:__legacy__.get_requires_for_build_wheel` failed (exit status: 1)

             [stderr]
             The 'sklearn' PyPI package is deprecated, use 'scikit-learn'
             rather than 'sklearn' for pip commands.

             Here is how to fix this error in the main use cases:
             - use 'pip install scikit-learn' rather than 'pip install sklearn'
             - replace 'sklearn' by 'scikit-learn' in your pip requirements files
               (requirements.txt, setup.py, setup.cfg, Pipfile, etc ...)
             - if the 'sklearn' package is used by one of your dependencies,
               it would be great if you take some time to track which package uses
               'sklearn' instead of 'scikit-learn' and report it to their issue tracker
             - as a last resort, set the environment variable
               SKLEARN_ALLOW_DEPRECATED_SKLEARN_PACKAGE_INSTALL=True to avoid this error

             More information is available at
             https://github.com/scikit-learn/sklearn-pypi-package

    hint: `sklearn` is often confused for `scikit-learn`. Did you mean to install `scikit-learn` instead?
    hint: Build failures usually indicate a problem with the package or the build environment
    "
    );
}

#[test]
fn resolve_derivation_chain() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filter((r"[/\\].*[/\\]src", "/[TMP]/src"));

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["wsgiref"]
        "#
    })?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("."), @r#"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `wsgiref==0.1.2`
      cause: The build backend returned an error
      cause: Call to `setuptools.build_meta:__legacy__.get_requires_for_build_wheel` failed (exit status: 1)

             [stderr]
             Traceback (most recent call last):
               File "<string>", line 14, in <module>
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 325, in get_requires_for_build_wheel
                 return self._get_build_requires(config_settings, requirements=['wheel'])
                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 295, in _get_build_requires
                 self.run_setup()
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 487, in run_setup
                 super().run_setup(setup_script=setup_script)
               File "[CACHE_DIR]/builds-[VERSION]/[TMP]/[PYTHON-LIB]/site-packages/setuptools/build_meta.py", line 311, in run_setup
                 exec(code, locals())
               File "<string>", line 5, in <module>
               File "[CACHE_DIR]/[TMP]/src/ez_setup/__init__.py", line 170
                 print "Setuptools version",version,"or greater has been installed."
                 ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
             SyntaxError: Missing parentheses in call to 'print'. Did you mean print(...)?

    hint: `wsgiref` (v0.1.2) was included because `project` (v0.1.0) depends on `wsgiref`
    hint: Build failures usually indicate a problem with the package or the build environment
    "#
    );

    Ok(())
}

/// An inactive requirement on `idna` leaves it transitive, even though `anyio` installs it.
#[test]
fn requested_metadata() {
    let index = PackseServer::new("indexes/default.toml");
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["anyio==3.0.0", "sniffio", "idna; python_version < '3'"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.0.0
     + idna==3.6
     + sniffio==1.3.1
    ");

    let site_packages = context.site_packages();
    let anyio = site_packages.join("anyio-3.0.0.dist-info");
    let sniffio = site_packages.join("sniffio-1.3.1.dist-info");
    let idna = site_packages.join("idna-3.6.dist-info");

    assert!(anyio.join("REQUESTED").is_file());
    assert!(sniffio.join("REQUESTED").is_file());
    assert!(idna.join("INSTALLER").is_file());
    assert!(!idna.join("REQUESTED").exists());
    assert!(!context.read(idna.join("RECORD")).contains("/REQUESTED,"));
}

/// A direct requirement can already be installed as a transitive dependency.
#[test]
fn requested_metadata_already_installed() -> Result<()> {
    let index = PackseServer::new("indexes/default.toml");
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    context.pip_install().arg("anyio==3.0.0").assert().success();

    let idna = context.site_packages().join("idna-3.6.dist-info");
    let marker = idna.join("REQUESTED");
    let record = idna.join("RECORD");
    assert!(!marker.exists());

    // Updating RECORD should preserve absolute paths and leave hardlinked copies alone.
    let original = "/usr/bin/idna,,\nidna-3.6.dist-info/RECORD,,\n";
    fs::write(&record, original)?;
    let linked = context.temp_dir.child("RECORD");
    fs::hard_link(&record, &linked)?;

    // We still evaluate environment markers when we skip resolution.
    context
        .pip_install()
        .args(["--no-index", "anyio", "idna; python_version < '3'"])
        .assert()
        .success();
    assert!(!marker.exists());

    context
        .pip_install()
        .arg("idna")
        .env(EnvVars::UV_NO_INSTALLER_METADATA, "1")
        .assert()
        .success();
    assert!(!marker.exists());

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--no-index", "--check", "idna"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would update installer metadata
    ");

    assert!(!marker.exists());
    assert_eq!(context.read(&record), original);

    uv_snapshot!(context.filters(), context.pip_install().args(["--no-index", "idna"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    assert!(marker.is_file());
    assert_eq!(context.read(&linked), original);
    assert_snapshot!(context.read(&record), @"
    /usr/bin/idna,,
    idna-3.6.dist-info/RECORD,,
    idna-3.6.dist-info/REQUESTED,sha256=47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU,0
    ");

    Ok(())
}

/// Installing `a` and `c` promotes `c` and preserves the earlier request for `b`.
#[test]
fn requested_metadata_with_new_package() -> Result<()> {
    let index = PackseServer::from_inline_toml(indoc! {r#"
        [packages.a.versions."1.0.0"]
        requires = ["b"]

        [packages.b.versions."1.0.0"]
        requires = ["c"]

        [packages.c.versions."1.0.0"]
    "#})?;
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    context.pip_install().arg("b").assert().success();

    let site_packages = context.site_packages();
    let b = site_packages.join("b-1.0.0.dist-info/REQUESTED");
    let c = site_packages.join("c-1.0.0.dist-info/REQUESTED");

    assert!(b.is_file());
    assert!(!c.exists());

    uv_snapshot!(context.filters(), context.pip_install().args(["a", "c"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0
    ");

    assert!(b.is_file());
    assert!(c.is_file());

    Ok(())
}

/// `pip sync` can promote a dependency that `pip install --exact` later demotes.
#[test]
fn exact_requested_metadata() -> Result<()> {
    let index = PackseServer::new("indexes/default.toml");
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    context.pip_install().arg("cffi").assert().success();

    let pycparser = context.site_packages().join("pycparser-2.21.dist-info");
    let marker = pycparser.join("REQUESTED");
    let record = pycparser.join("RECORD");
    let original = context.read(&record);
    assert!(!marker.exists());

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("cffi\npycparser\n")?;

    context
        .pip_sync()
        .arg("requirements.txt")
        .env(EnvVars::UV_NO_INSTALLER_METADATA, "1")
        .assert()
        .success();
    assert!(!marker.exists());

    uv_snapshot!(context.filters(), context.pip_sync().args(["--check", "requirements.txt"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Would update installer metadata
    ");

    assert!(!marker.exists());
    assert_eq!(context.read(&record), original);

    uv_snapshot!(context.filters(), context.pip_sync().arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Checked 2 packages in [TIME]
    ");

    let promoted = context.read(&record);
    let entry = "pycparser-2.21.dist-info/REQUESTED,";
    assert!(marker.is_file());
    assert_eq!(promoted.matches(entry).count(), 1);

    // `cffi` still requires `pycparser`, so only its metadata should change.
    uv_snapshot!(context.filters(), context.pip_install().args(["--exact", "--dry-run", "cffi"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Would update installer metadata
    ");

    assert!(marker.is_file());
    assert_eq!(context.read(&record), promoted);

    uv_snapshot!(context.filters(), context.pip_install().args(["--exact", "cffi"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Checked 2 packages in [TIME]
    ");

    assert!(!marker.exists());
    assert_eq!(context.read(&record), original);

    Ok(())
}

/// Validate `pycparser`'s `RECORD` before installing `cffi`.
#[test]
fn exact_requested_metadata_invalid_record() -> Result<()> {
    let index = PackseServer::new("indexes/default.toml");
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    context.pip_install().arg("pycparser").assert().success();

    let site_packages = context.site_packages();
    let pycparser = site_packages.join("pycparser-2.21.dist-info");
    let record = pycparser.join("RECORD");
    let malformed = "pycparser.py,,invalid\n";
    fs::write(&record, malformed)?;

    uv_snapshot!(context.filters(), context.pip_install().args(["--exact", "cffi"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    error: Failed to update `REQUESTED` for pycparser==2.21
      cause: `RECORD` file is invalid
      cause: CSV deserialize error: record 0 (line: 1, byte: 0): field 2: invalid digit found in string
    ");

    assert!(!site_packages.join("cffi-1.15.1.dist-info").exists());
    assert!(pycparser.join("REQUESTED").is_file());
    assert_eq!(context.read(&record), malformed);

    Ok(())
}

/// If Windows prevents removal of `REQUESTED`, uninstall must still find it in `RECORD`.
#[cfg(windows)]
#[test]
fn locked_requested_marker() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context
        .pip_install()
        .args(["anyio==4.3.0", "idna==3.6"])
        .assert()
        .success();

    let idna = context.site_packages().join("idna-3.6.dist-info");
    let record = context.read(idna.join("RECORD"));
    let marker = fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ, without FILE_SHARE_DELETE.
        .open(idna.join("REQUESTED"))?;

    uv_snapshot!(context.filters(), context.pip_install().args(["--exact", "anyio==4.3.0"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    error: Failed to update `REQUESTED` for idna==3.6
      cause: failed to remove file `[SITE_PACKAGES]/idna-3.6.dist-info/REQUESTED`: The process cannot access the file because it is being used by another process. (os error 32)
    ");

    drop(marker);
    assert_eq!(context.read(idna.join("RECORD")), record);

    context.pip_uninstall().arg("idna").assert().success();
    assert!(!idna.exists());

    Ok(())
}

/// Ensure that `UV_NO_INSTALLER_METADATA` env var is respected.
#[test]
fn respect_no_installer_metadata_env_var() {
    let context = uv_test::test_context!("3.12");

    // Install urllib3.
    uv_snapshot!(context.pip_install()
        .arg("urllib3==2.2.1")
        .arg("--strict")
        .env(EnvVars::UV_NO_INSTALLER_METADATA, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + urllib3==2.2.1
    "
    );

    context.assert_command("import urllib3").success();

    let dist_info = context.site_packages().join("urllib3-2.2.1.dist-info");
    assert!(dist_info.is_dir());

    assert!(!dist_info.join("INSTALLER").exists());
    assert!(!dist_info.join("REQUESTED").exists());
}

/// Check that we error if a source dist lies about its built wheel version.
#[test]
fn test_dynamic_version_sdist_wrong_version() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write a source dist that has a version in its name, a dynamic version in pyproject.toml,
    // but reports the wrong version when built.
    let pyproject_toml = r#"
    [project]
    name = "foo"
    requires-python = ">=3.9"
    dependencies = []
    dynamic = ["version"]
    "#;

    let setup_py = indoc! {r#"
    from setuptools import setup

    setup(name="foo", version="10.11.12")
    "#};

    let source_dist = context.temp_dir.child("foo-1.2.3.tar.gz");
    // Flush the file after we're done.
    {
        let file = File::create(source_dist.path())?;
        write_tar_gz(
            file,
            &[
                ("foo-1.2.3/pyproject.toml", pyproject_toml),
                ("foo-1.2.3/setup.py", setup_py),
            ],
        )?;
    }

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(source_dist.path()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `foo @ file://[TEMP_DIR]/foo-1.2.3.tar.gz`
      cause: Package metadata version `10.11.12` does not match given version `1.2.3`
    "
    );

    Ok(())
}

/// Install a package with multiple wheels at the same version, differing only in the build tag. We
/// should choose the wheel with the highest build tag.
#[test]
fn build_tag() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("build-tag")
        .arg("--no-index")
        .arg("--find-links")
        .arg(context.workspace_root.join("test/links/")), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + build-tag==1.0.0
    "
    );

    // Ensure that we choose the highest build tag (5).
    uv_snapshot!(context.python_command()
        .arg("-c")
        .arg("import build_tag; build_tag.main()"), @"
    exit_code: 0 (success)
    ----- stdout -----
    5
    ");
}

#[test]
fn missing_git_prefix() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.touch()?;

    uv_snapshot!(context.pip_install()
        .arg("workspace-in-root-test @ https://github.com/astral-sh/workspace-in-root-test"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: `workspace-in-root-test @ https://github.com/astral-sh/workspace-in-root-test`
      cause: Direct URL (`https://github.com/astral-sh/workspace-in-root-test`) references a Git repository, but is missing the `git+` prefix (e.g., `git+https://github.com/astral-sh/workspace-in-root-test`)
             workspace-in-root-test @ https://github.com/astral-sh/workspace-in-root-test
                                      ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-git")]
fn missing_subdirectory_git() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.touch()?;

    uv_snapshot!(context.pip_install()
        .arg("workspace-in-root-test @ git+https://github.com/astral-sh/workspace-in-root-test#subdirectory=missing"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `workspace-in-root-test @ git+https://github.com/astral-sh/workspace-in-root-test#subdirectory=missing`
      cause: The source distribution `git+https://github.com/astral-sh/workspace-in-root-test#subdirectory=missing` has no subdirectory `missing`
    "
    );

    Ok(())
}

#[test]
fn missing_subdirectory_url() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("source-distribution @ https://files.pythonhosted.org/packages/1f/e5/5b016c945d745f8b108e759d428341488a6aee8f51f07c6c4e33498bb91f/source_distribution-0.0.3.tar.gz#subdirectory=missing"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `source-distribution @ https://files.pythonhosted.org/packages/1f/e5/5b016c945d745f8b108e759d428341488a6aee8f51f07c6c4e33498bb91f/source_distribution-0.0.3.tar.gz#subdirectory=missing`
      cause: The source distribution `https://files.pythonhosted.org/packages/1f/e5/5b016c945d745f8b108e759d428341488a6aee8f51f07c6c4e33498bb91f/source_distribution-0.0.3.tar.gz#subdirectory=missing` has no subdirectory `missing`
    "
    );

    Ok(())
}

// This wheel was uploaded with a bad crc32 and we weren't detecting that
// (Could be replaced with a checked-in hand-crafted corrupt wheel?)
#[test]
fn bad_crc32() -> Result<()> {
    let context = uv_test::test_context!("3.11").with_filtered_http_retries();
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg("osqp @ https://files.pythonhosted.org/packages/00/04/5959347582ab970e9b922f27585d34f7c794ed01125dac26fb4e7dd80205/osqp-1.0.2-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 7 packages in [TIME]
    error: Failed to download `osqp @ https://files.pythonhosted.org/packages/00/04/5959347582ab970e9b922f27585d34f7c794ed01125dac26fb4e7dd80205/osqp-1.0.2-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl`
      cause: Failed to extract archive: osqp-1.0.2-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl
      cause: Bad uncompressed size (got 0007b829, expected 0007b828) for file: osqp/ext_builtin.cpython-311-x86_64-linux-gnu.so
    "
    );

    Ok(())
}

#[test]
fn static_metadata_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "example"
        version = "0.0.0"
        dependencies = [
          "anyio==3.7.0"
        ]

        [[tool.uv.dependency-metadata]]
        name = "anyio"
        version = "3.7.0"
        requires-dist = ["typing-extensions"]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + anyio==3.7.0
     + typing-extensions==4.10.0
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--offline")
        .arg("anyio==3.7.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn static_metadata_installed_extra() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig==2.0.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[dependency-metadata]]
        name = "iniconfig"
        version = "2.0.0"
        requires-dist = ["typing-extensions==4.10.0 ; extra == 'typing'"]
        provides-extras = ["typing"]
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig[typing]==2.0.0")
        .arg("--no-deps"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig==2.0.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig[typing]==2.0.0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + typing-extensions==4.10.0
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig[typing]==2.0.0")
        .arg("--offline"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn static_metadata_source_tree() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "example"
        version = "0.0.0"
        dependencies = [
          "anyio==3.7.0"
        ]

        [[tool.uv.dependency-metadata]]
        name = "anyio"
        version = "3.7.0"
        requires-dist = ["typing-extensions"]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.7.0
     + example==0.0.0 (from file://[TEMP_DIR]/)
     + typing-extensions==4.10.0
    "
    );

    Ok(())
}

/// Regression test for: <https://github.com/astral-sh/uv/issues/18778>
#[test]
fn direct_url_hash_source_tree_dependency() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    context.temp_dir.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "pylock"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = [
          "protobug @ https://files.pythonhosted.org/packages/f2/cc/db26b91cddffbcf0c6df7834fd642578f737fe34197635ae8ea64643a35f/protobug-0.3.0-py3-none-any.whl#sha256=ee81583f376bb38e5e7af425d2453e5e8d4b57bfbf45e5dba1a75329c2026520",
        ]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    context
        .temp_dir
        .child("src")
        .child("pylock")
        .child("__init__.py")
        .touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("."), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    error: Failed to download `protobug @ https://files.pythonhosted.org/packages/f2/cc/db26b91cddffbcf0c6df7834fd642578f737fe34197635ae8ea64643a35f/protobug-0.3.0-py3-none-any.whl#sha256=ee81583f376bb38e5e7af425d2453e5e8d4b57bfbf45e5dba1a75329c2026520`
      cause: Hash mismatch for `protobug @ https://files.pythonhosted.org/packages/f2/cc/db26b91cddffbcf0c6df7834fd642578f737fe34197635ae8ea64643a35f/protobug-0.3.0-py3-none-any.whl#sha256=ee81583f376bb38e5e7af425d2453e5e8d4b57bfbf45e5dba1a75329c2026520`

             Expected:
               sha256:ee81583f376bb38e5e7af425d2453e5e8d4b57bfbf45e5dba1a75329c2026520

             Computed:
               sha256:ee81583f376bb38e5e7af425d2453e5e8d4b57bfbf45e5dba1a75329c202652e

    hint: `protobug` (v0.3.0) was included because `pylock` (v0.1.0) depends on `protobug`
    "
    );

    Ok(())
}

#[test]
fn direct_url_hash_source_tree_dependency_conflict() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "pylock"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = [
          "anyio @ https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha256=cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
          "anyio @ https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha256=f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a",
        ]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    context
        .temp_dir
        .child("src")
        .child("pylock")
        .child("__init__.py")
        .touch()?;

    uv_snapshot!(context.pip_install()
        .arg("."), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Conflicting archive URL hashes for `anyio @ https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha256=f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a`: `sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f` conflicts with `sha256:f7ed51751b2c2add651e5747c891b47e26d2a21be5d32d9311dfe9692f3e5d7a`
    "
    );

    Ok(())
}

#[test]
fn direct_url_hash_source_tree_dependency_multiple_hash_algorithms() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "pylock"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = [
          "anyio @ https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha256=cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
          "anyio @ https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha512=f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        ]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    context
        .temp_dir
        .child("src")
        .child("pylock")
        .child("__init__.py")
        .touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.0.0 (from https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha512=f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2)
     + idna==3.6
     + pylock==0.1.0 (from file://[TEMP_DIR]/)
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Regression test for: <https://github.com/astral-sh/uv/issues/10239#issuecomment-2565663046>
#[test]
fn static_metadata_already_installed() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "example"
        version = "0.0.0"
        dependencies = [
          "anyio==3.7.0"
        ]

        [[tool.uv.dependency-metadata]]
        name = "anyio"
        version = "3.7.0"
        requires-dist = ["typing-extensions"]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("pyproject.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + anyio==3.7.0
     + typing-extensions==4.10.0
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + example==0.0.0 (from file://[TEMP_DIR]/)
    "
    );

    Ok(())
}

/// `circular-one` depends on `circular-two` as a build dependency, but `circular-two` depends on
/// `circular-one` as a runtime dependency.
#[test]
fn cyclic_build_dependency() -> Result<()> {
    let context = uv_test::test_context!("3.13");
    let packages = context.temp_dir.child("packages");
    packages.create_dir_all()?;

    let version = "0.2.0".parse()?;
    let (filename, wheel) = WheelBuilder::new(&"circular-one".parse()?, &version).build();
    fs::write(packages.join(filename), wheel)?;
    let (filename, wheel) = WheelBuilder::new(&"circular-two".parse()?, &version)
        .requires(&["circular-one".parse()?])
        .build();
    fs::write(packages.join(filename), wheel)?;

    let pyproject = indoc! {r#"
        [project]
        name = "circular-one"
        version = "0.2.0"

        [build-system]
        requires = ["circular-two"]
        build-backend = "circular_two"
    "#};
    write_tar_gz(
        File::create(packages.join("circular_one-0.2.0.tar.gz"))?,
        &[("circular_one-0.2.0/pyproject.toml", pyproject)],
    )?;
    let links = FindLinksServer::new(packages.path());

    // Installing with `--no-binary circular-one` should fail, since we'll end up in a recursive
    // build.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.url())
        .arg("circular-one")
        .arg("--no-binary")
        .arg("circular-one"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download and build `circular-one==0.2.0`
      cause: Failed to install requirements from `build-system.requires`
      cause: Cyclic build dependency detected for `circular-one`
    "
    );

    // Installing without `--no-binary circular-one` should succeed, since we can use the wheel.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.url())
        .arg("circular-one"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + circular-one==0.2.0
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-git")]
fn direct_url_json_git_preserves_repository_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage.git",
    )?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage.git@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    "
    );

    let direct_url = context.venv.child(if cfg!(windows) {
        "Lib\\site-packages\\uv_public_pypackage-0.1.0.dist-info\\direct_url.json"
    } else {
        "lib/python3.12/site-packages/uv_public_pypackage-0.1.0.dist-info/direct_url.json"
    });
    direct_url.assert(predicates::path::is_file());

    let direct_url_content = context.read(direct_url.path());
    insta::assert_snapshot!(direct_url_content, @r#"{"url":"https://github.com/astral-test/uv-public-pypackage.git","vcs_info":{"vcs":"git","commit_id":"b270df1a2fb5d012294e9aaf05e7e0bab1e6a389"}}"#);

    Ok(())
}

#[test]
#[cfg(feature = "test-git")]
fn direct_url_json_git_tag() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@0.0.1",
    )?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@0dacfd662c64cb4ceb16e6cf65a157a8b715b979)
    "
    );

    let direct_url = context.venv.child(if cfg!(windows) {
        "Lib\\site-packages\\uv_public_pypackage-0.1.0.dist-info\\direct_url.json"
    } else {
        "lib/python3.12/site-packages/uv_public_pypackage-0.1.0.dist-info/direct_url.json"
    });
    direct_url.assert(predicates::path::is_file());

    let direct_url_content = context.read(direct_url.path());
    insta::assert_snapshot!(direct_url_content, @r#"{"url":"https://github.com/astral-test/uv-public-pypackage","vcs_info":{"vcs":"git","commit_id":"0dacfd662c64cb4ceb16e6cf65a157a8b715b979","requested_revision":"0.0.1"}}"#);

    Ok(())
}

#[test]
fn direct_url_json_direct_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
    "source-distribution @ https://files.pythonhosted.org/packages/1f/e5/5b016c945d745f8b108e759d428341488a6aee8f51f07c6c4e33498bb91f/source_distribution-0.0.3.tar.gz",
    )?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + source-distribution==0.0.3 (from https://files.pythonhosted.org/packages/1f/e5/5b016c945d745f8b108e759d428341488a6aee8f51f07c6c4e33498bb91f/source_distribution-0.0.3.tar.gz)
    "
    );

    let direct_url = context.venv.child(if cfg!(windows) {
        "Lib\\site-packages\\source_distribution-0.0.3.dist-info\\direct_url.json"
    } else {
        "lib/python3.12/site-packages/source_distribution-0.0.3.dist-info/direct_url.json"
    });
    direct_url.assert(predicates::path::is_file());

    let direct_url_content = context.read(direct_url.path());
    insta::assert_snapshot!(direct_url_content, @r#"{"url":"https://files.pythonhosted.org/packages/1f/e5/5b016c945d745f8b108e759d428341488a6aee8f51f07c6c4e33498bb91f/source_distribution-0.0.3.tar.gz","archive_info":{}}"#);

    Ok(())
}

#[test]
fn direct_url_json_query() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(
        "six @ https://username:password@files.pythonhosted.org/packages/b7/ce/149a00dd41f10bc29e5921b496af8b574d8413afcd5e30dfa0ed46c2cc5e/six-1.17.0-py2.py3-none-any.whl?st=2026-09-15T16:34:14Z&sig=abc%2Bdef%3D",
    )?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + six==1.17.0 (from https://username:****@files.pythonhosted.org/packages/b7/ce/149a00dd41f10bc29e5921b496af8b574d8413afcd5e30dfa0ed46c2cc5e/six-1.17.0-py2.py3-none-any.whl?st=2026-09-15T16%3A34%3A14Z&sig=****)
    ");

    let direct_url = context.venv.child(if cfg!(windows) {
        "Lib\\site-packages\\six-1.17.0.dist-info\\direct_url.json"
    } else {
        "lib/python3.12/site-packages/six-1.17.0.dist-info/direct_url.json"
    });
    direct_url.assert(predicates::path::is_file());

    let direct_url_content = context.read(direct_url.path());
    insta::assert_snapshot!(direct_url_content, @r#"{"url":"https://files.pythonhosted.org/packages/b7/ce/149a00dd41f10bc29e5921b496af8b574d8413afcd5e30dfa0ed46c2cc5e/six-1.17.0-py2.py3-none-any.whl?st=2026-09-15T16:34:14Z&sig=abc%2Bdef%3D","archive_info":{}}"#);

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--dry-run")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    Would make no changes
    ");

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    Ok(())
}

#[test]
fn dependency_group() -> Result<()> {
    // testing basic `uv pip install --group` functionality
    fn new_context(server: &PackseServer) -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            bar = ["iniconfig"]
            dev = ["sniffio"]
            "#,
        )?;

        context
            .lock()
            .arg("--index-url")
            .arg(server.index_url())
            .assert()
            .success();
        Ok(context)
    }

    fn command(context: &TestContext, server: &PackseServer) -> Command {
        let mut command = context.pip_install();
        command.arg("--index-url").arg(server.index_url());
        command
    }

    let server = PackseServer::new("simple/dependency-groups.toml");
    let mut context;

    // 'bar' using path sugar
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("--group").arg("bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    // 'bar' using path sugar
    // and also pulling in the same pyproject.toml with -r
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("-r").arg("pyproject.toml")
        .arg("--group").arg("bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + typing-extensions==4.10.0
    ");

    // 'bar' with an explicit path
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("--group").arg("pyproject.toml:bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    // 'bar' using explicit path
    // and also pulling in the same pyproject.toml with -r
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("-r").arg("pyproject.toml")
        .arg("--group").arg("pyproject.toml:bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + typing-extensions==4.10.0
    ");

    // 'bar' using path sugar
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + sortedcontainers==2.4.0
    ");

    // 'foo' using path sugar
    // 'bar' using path sugar
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("--group").arg("foo")
        .arg("--group").arg("bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + sortedcontainers==2.4.0
    ");

    // all together now!
    context = new_context(&server)?;
    uv_snapshot!(context.filters(), command(&context, &server)
        .arg("-r").arg("pyproject.toml")
        .arg("--group").arg("foo")
        .arg("--group").arg("bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + iniconfig==2.0.0
     + sortedcontainers==2.4.0
     + typing-extensions==4.10.0
    ");

    Ok(())
}

#[test]
fn recursive_dependency_group() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Test a self-referencing group.
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "myproject"
        version = "0.1.0"
        requires-python = ">=3.12"

        [dependency-groups]
        test = [
            { include-group = "test" },
            "requests"
        ]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("test"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read dependency groups from: [TEMP_DIR]/pyproject.toml
      cause: Project `myproject` has malformed dependency groups
      cause: Detected a cycle in `dependency-groups`: `test` -> `test`
    ");

    // Test mutually recursive groups.
    pyproject_toml.write_str(
        r#"
        [project]
        name = "myproject"
        version = "0.1.0"
        requires-python = ">=3.12"

        [dependency-groups]
        test = [
            { include-group = "dev" },
            "requests"
        ]
        dev = [
            { include-group = "test" },
            "pytest"
        ]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("test"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read dependency groups from: [TEMP_DIR]/pyproject.toml
      cause: Project `myproject` has malformed dependency groups
      cause: Detected a cycle in `dependency-groups`: `dev` -> `test` -> `dev`
    ");

    Ok(())
}

#[test]
fn virtual_dependency_group() -> Result<()> {
    // testing basic `uv pip install --group` functionality
    // when the pyproject.toml is virtual
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [dependency-groups]
            foo = ["sortedcontainers"]
            bar = ["iniconfig"]
            dev = ["sniffio"]
            "#,
        )?;
        Ok(context)
    }

    // 'bar' using path sugar
    let context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    Ok(())
}

#[test]
fn many_pyproject_group() -> Result<()> {
    // `uv pip install --group` tests with multiple projects
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            "#,
        )?;

        let subdir = context.temp_dir.child("subdir");
        subdir.create_dir_all()?;
        let pyproject_toml2 = subdir.child("pyproject.toml");
        pyproject_toml2.write_str(
            r#"
            [project]
            name = "mysubproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            [dependency-groups]
            foo = ["iniconfig"]
            bar = ["sniffio"]
            "#,
        )?;

        context.lock().assert().success();
        Ok(context)
    }

    let mut context;

    // 'foo' from main toml
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + sortedcontainers==2.4.0
    ");

    // 'foo' from subtoml
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("subdir/pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    // 'foo' from main toml
    // 'foo' from sub toml
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("pyproject.toml:foo")
        .arg("--group").arg("subdir/pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + sortedcontainers==2.4.0
    ");

    Ok(())
}

#[test]
fn other_sources_group() -> Result<()> {
    // `uv pip install --group` tests just slamming random other sources like -e and .
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            "#,
        )?;

        Ok(context)
    }

    let mut context;

    // 'foo' from main toml
    // and install '.'
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(".")
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + myproject==0.1.0 (from file://[TEMP_DIR]/)
     + sortedcontainers==2.4.0
     + typing-extensions==4.10.0
    ");

    // 'foo' from main toml
    // and install an editable
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-e").arg(context.workspace_root.join("test/packages/poetry_editable"))
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 5 packages in [TIME]
    Prepared 5 packages in [TIME]
    Installed 5 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + poetry-editable==0.1.0 (from file://[WORKSPACE]/test/packages/poetry_editable)
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    Ok(())
}

#[test]
fn suspicious_group() -> Result<()> {
    // uv pip compile --group tests, where the invocations are suspicious
    // and we might want to add warnings
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            "#,
        )?;

        let subdir = context.temp_dir.child("subdir");
        subdir.create_dir_all()?;
        let pyproject_toml2 = subdir.child("pyproject.toml");
        pyproject_toml2.write_str(
            r#"
            [project]
            name = "mysubproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["iniconfig"]
            bar = ["sniffio"]
            "#,
        )?;

        Ok(context)
    }

    let mut context;

    // Another variant of "both" but with the path sugar applied to the one in cwd
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("foo")
        .arg("--group").arg("subdir/pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + sortedcontainers==2.4.0
    ");

    // Using the path sugar for "foo" but requesting "bar" for the subtoml
    // Although you would be forgiven for thinking "foo" should be used from
    // the subtoml, that's not what should happen.
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("foo")
        .arg("--group").arg("subdir/pyproject.toml:bar"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    // Using the path sugar to request pyproject.toml:foo
    // while also importing subdir/pyproject.toml's dependencies
    // Although you would be forgiven for thinking "foo" should be used from
    // the subtoml, that's not what should happen.
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r").arg("subdir/pyproject.toml")
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sortedcontainers==2.4.0
     + typing-extensions==4.10.0
    ");

    // An inversion of the previous -- this one isn't terribly ambiguous
    // but we should have it in the suite too in case it should be distinguished!
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r").arg("pyproject.toml")
        .arg("--group").arg("subdir/pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + typing-extensions==4.10.0
    ");

    Ok(())
}

#[test]
fn invalid_group() -> Result<()> {
    // uv pip compile --group tests, where the invocations should fail
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            "#,
        )?;

        let subdir = context.temp_dir.child("subdir");
        subdir.create_dir_all()?;
        let pyproject_toml2 = subdir.child("pyproject.toml");
        pyproject_toml2.write_str(
            r#"
            [project]
            name = "mysubproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["iniconfig"]
            bar = ["sniffio"]
            "#,
        )?;

        Ok(context)
    }

    let context = new_context()?;

    // Hey you passed a path and not a group!
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("subdir/"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value 'subdir/' for '--group <GROUP>': Not a valid package or extra name: "subdir/". Names must start and end with a letter or digit and may only contain -, _, ., and alphanumeric characters.

    For more information, try '--help'.
    "#);

    // Hey this path needs to end with "pyproject.toml"!
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("./:foo"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value './:foo' for '--group <GROUP>': The `--group` path is required to end in `pyproject.toml` for compatibility with pip; got: ./

    For more information, try '--help'.
    ");

    // Hey this path needs to end with "pyproject.toml"!
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("subdir/:foo"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value 'subdir/:foo' for '--group <GROUP>': The `--group` path is required to end in `pyproject.toml` for compatibility with pip; got: subdir/

    For more information, try '--help'.
    ");

    // Another invocation that Looks Weird but is asking for bar from two
    // different tomls. In this case the main one doesn't define it and
    // we should error!
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--group").arg("bar")
        .arg("--group").arg("subdir/pyproject.toml:bar"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The dependency group 'bar' was not found in the project: pyproject.toml
    ");

    Ok(())
}

#[test]
fn project_and_group() -> Result<()> {
    // Checking that --project is handled properly with --group
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            "#,
        )?;

        let subdir = context.temp_dir.child("subdir");
        subdir.create_dir_all()?;
        let pyproject_toml2 = subdir.child("pyproject.toml");
        pyproject_toml2.write_str(
            r#"
            [project]
            name = "mysubproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            [dependency-groups]
            foo = ["iniconfig"]
            bar = ["sniffio"]
            "#,
        )?;

        Ok(context)
    }

    let mut context;

    // 'foo' from subtoml, by implicit-sugar + --project
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--project").arg("subdir")
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    // 'foo' from subtoml, by implicit-sugar + --project
    // 'bar' from subtoml, by explicit relpath from cwd
    // (explicit relpaths are not affected by --project)
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--project").arg("subdir")
        .arg("--group").arg("subdir/pyproject.toml:bar")
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + sniffio==1.3.1
    ");

    // 'bar' from subtoml, by implicit-sugar + --project
    // 'foo' from main toml, by explicit relpath from cwd
    // (explicit relpaths are not affected by --project)
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--project").arg("subdir")
        .arg("--group").arg("bar")
        .arg("--group").arg("pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    // 'bar' from subtoml, by explicit relpath from cwd
    // 'foo' from main toml, by explicit relpath from cwd
    // (explicit relpaths are not affected by --project)
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--project").arg("subdir")
        .arg("--group").arg("subdir/pyproject.toml:bar")
        .arg("--group").arg("pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    Ok(())
}

#[test]
fn directory_and_group() -> Result<()> {
    // Checking that --directory is handled properly with --group
    fn new_context() -> Result<TestContext> {
        let context = uv_test::test_context!("3.12");

        let pyproject_toml = context.temp_dir.child("pyproject.toml");
        pyproject_toml.write_str(
            r#"
            [project]
            name = "myproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["typing-extensions"]
            [dependency-groups]
            foo = ["sortedcontainers"]
            "#,
        )?;

        let subdir = context.temp_dir.child("subdir");
        subdir.create_dir_all()?;
        let pyproject_toml2 = subdir.child("pyproject.toml");
        pyproject_toml2.write_str(
            r#"
            [project]
            name = "mysubproject"
            version = "0.1.0"
            requires-python = ">=3.12"
            [dependency-groups]
            foo = ["iniconfig"]
            bar = ["sniffio"]
            "#,
        )?;

        Ok(context)
    }

    let mut context;

    // 'bar' from subtoml, by implicit-sugar + --directory
    // 'foo' from main toml, by explicit relpath from --directory
    // (explicit relpaths ARE affected by --directory)
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--directory").arg("subdir")
        .arg("--group").arg("bar")
        .arg("--group").arg("../pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.12.[X] environment at: [VENV]/
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    // 'bar' from subtoml, by explicit relpath from --directory
    // 'foo' from main toml, by explicit relpath from --directory
    // (explicit relpaths ARE affected by --directory)
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--directory").arg("subdir")
        .arg("--group").arg("pyproject.toml:bar")
        .arg("--group").arg("../pyproject.toml:foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.12.[X] environment at: [VENV]/
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    // 'bar' from subtoml, by explicit relpath from --directory
    // 'foo' from main toml, by implicit path + --project + --directory
    // (explicit relpaths ARE affected by --directory)
    context = new_context()?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--directory").arg("subdir")
        .arg("--project").arg("../")
        .arg("--group").arg("pyproject.toml:bar")
        .arg("--group").arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.12.[X] environment at: [VENV]/
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + sniffio==1.3.1
     + sortedcontainers==2.4.0
    ");

    Ok(())
}

/// Regression test that we don't discover workspaces with `--no-sources` or the `UV_NO_SOURCES`
/// environment variable.
///
/// We have a workspace dependency shadowing a PyPI package and using this package's version to
/// check that by default we respect workspace package, but with `--no-sources` or `UV_NO_SOURCES=true`,
/// we ignore them.
#[test]
fn no_sources_workspace_discovery() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("pyproject.toml").write_str(indoc! {
        r#"
        [project]
        name = "foo"
        version = "1.0.0"
        dependencies = ["anyio"]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv.sources]
        anyio = { workspace = true }

        [tool.uv.workspace]
        members = ["anyio"]
        "#
    })?;
    context
        .temp_dir
        .child("src")
        .child("foo")
        .child("__init__.py")
        .touch()?;

    let anyio = context.temp_dir.child("anyio");
    anyio.child("pyproject.toml").write_str(indoc! {
        r#"
        [project]
        name = "anyio"
        version = "2.0.0"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#
    })?;
    anyio
        .child("src")
        .child("anyio")
        .child("__init__.py")
        .touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + anyio==2.0.0 (from file://[TEMP_DIR]/anyio)
     + foo==1.0.0 (from file://[TEMP_DIR]/)
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--upgrade")
        .arg("--no-sources")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 4 packages in [TIME]
     - anyio==2.0.0 (from file://[TEMP_DIR]/anyio)
     + anyio==4.3.0
     ~ foo==1.0.0 (from file://[TEMP_DIR]/)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    // Reverse direction: Check that we switch back to the workspace package with `--upgrade`.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--upgrade")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==4.3.0
     + anyio==2.0.0 (from file://[TEMP_DIR]/anyio)
     ~ foo==1.0.0 (from file://[TEMP_DIR]/)
    "
    );

    // Test with UV_NO_SOURCES=true environment variable (should behave same as flag)
    uv_snapshot!(context.filters(), context.pip_install()
    .arg("--upgrade")
    .arg(".")
    .env(EnvVars::UV_NO_SOURCES, "true"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==2.0.0 (from file://[TEMP_DIR]/anyio)
     + anyio==4.3.0
     ~ foo==1.0.0 (from file://[TEMP_DIR]/)
    "
    );

    // Test UV_NO_SOURCES=false doesn't activate no-sources
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--upgrade")
        .arg(".")
        .env(EnvVars::UV_NO_SOURCES, "false"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==4.3.0
     + anyio==2.0.0 (from file://[TEMP_DIR]/anyio)
     ~ foo==1.0.0 (from file://[TEMP_DIR]/)
    "
    );

    // Test that CLI flag overrides env var
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--upgrade")
        .arg("--no-sources")
        .arg(".")
        .env(EnvVars::UV_NO_SOURCES, "False"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 2 packages in [TIME]
    Uninstalled 2 packages in [TIME]
    Installed 2 packages in [TIME]
     - anyio==2.0.0 (from file://[TEMP_DIR]/anyio)
     + anyio==4.3.0
     ~ foo==1.0.0 (from file://[TEMP_DIR]/)
    "
    );

    Ok(())
}

/// Test `--no-sources-package` with pip install to selectively disable sources.
#[test]
#[cfg(feature = "test-git")]
fn pip_install_no_sources_package() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("pyproject.toml").write_str(indoc! {
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = ["anyio", "iniconfig"]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv.sources]
        anyio = { git = "https://github.com/agronholm/anyio", tag = "3.7.0" }
        iniconfig = { git = "https://github.com/pytest-dev/iniconfig", tag = "v2.0.0" }
        "#
    })?;
    context
        .temp_dir
        .child("src")
        .child("project")
        .child("__init__.py")
        .touch()?;

    // Install with sources disabled for anyio only
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-sources-package")
        .arg("anyio")
        .arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 5 packages in [TIME]
    Prepared 5 packages in [TIME]
    Installed 5 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + iniconfig==2.0.0 (from git+https://github.com/pytest-dev/iniconfig@93f5930e668c0d1ddf4597e38dd0dea4e2665e7a)
     + project==0.1.0 (from file://[TEMP_DIR]/)
     + sniffio==1.3.1
    ");

    Ok(())
}

/// Certain git environment variables should not be forwarded to git
#[test]
#[cfg(feature = "test-git")]
fn install_git_with_git_envs_set() {
    let context = uv_test::test_context!(DEFAULT_PYTHON_VERSION);

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage")
        .env(EnvVars::GIT_DIR, "/nonexistent")
        .env(EnvVars::GIT_COMMON_DIR, "/nonexistent")
        .env(EnvVars::GIT_WORK_TREE, "/nonexistent")
        .env(EnvVars::GIT_INDEX_FILE, "/nonexistent")
        .env(EnvVars::GIT_OBJECT_DIRECTORY, "/nonexistent")
        .env(EnvVars::GIT_ALTERNATE_OBJECT_DIRECTORIES, "/nonexistent"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@b270df1a2fb5d012294e9aaf05e7e0bab1e6a389)
    ");

    context.assert_installed("uv_public_pypackage", "0.1.0");
}

#[test]
fn unsupported_git_scheme() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("git+fantasy://foo"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: `git+fantasy://foo`
      cause: Unsupported Git URL scheme `fantasy:` in `fantasy://foo` (expected one of `https:`, `ssh:`, or `file:`)
             git+fantasy://foo
             ^^^^^^^^^^^^^^^^^
    "
    );
}

#[test]
#[cfg(unix)]
#[cfg(feature = "test-git")]
fn install_git_submodule_relative_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let temp_dir = &context.temp_dir;
    let utilities_dir = temp_dir.child("utilities");
    utilities_dir.create_dir_all()?;

    // Create and initialize the helper repository
    let helpers_dir = utilities_dir.child("helpers");
    helpers_dir.create_dir_all()?;

    // Initialize helpers as a git repo
    Command::new("git")
        .args(["init"])
        .current_dir(helpers_dir.path())
        .output()?;

    // Create a simple file in helpers
    helpers_dir.child("helper.py").write_str(indoc! {"
        def help():
            return 'I am a helper'
    "})?;

    // Create a nested dependency of the helper repository. This lives outside the parent
    // repository so the helper must resolve it through its own relative submodule URL.
    let grandchild_dir = temp_dir.child("grandchild");
    grandchild_dir.create_dir_all()?;

    Command::new("git")
        .args(["init"])
        .current_dir(grandchild_dir.path())
        .output()?;

    grandchild_dir.child("grandchild.py").write_str(indoc! {"
        def help():
            return 'I am a nested helper'
    "})?;

    Command::new("git")
        .args(["add", "."])
        .current_dir(grandchild_dir.path())
        .output()?;

    Command::new("git")
        .args(["commit", "-m", "Initial nested helpers commit"])
        .current_dir(grandchild_dir.path())
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()?;

    Command::new("git")
        .args(["submodule", "add", "../../grandchild", "nested/grandchild"])
        .env("GIT_ALLOW_PROTOCOL", "file:ext:http:https:ssh")
        .current_dir(helpers_dir.path())
        .assert()
        .success();
    helpers_dir
        .child(".gitmodules")
        .assert(predicate::path::is_file());
    helpers_dir
        .child("nested")
        .child("grandchild")
        .child("grandchild.py")
        .assert(predicate::path::is_file());

    // Add and commit in helpers
    Command::new("git")
        .args(["add", "."])
        .current_dir(helpers_dir.path())
        .output()?;

    Command::new("git")
        .args(["commit", "-m", "Initial helpers commit"])
        .current_dir(helpers_dir.path())
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()?;

    // Create and initialize the main repository
    let mylib_dir = temp_dir.child("mylib");
    mylib_dir.create_dir_all()?;

    // Initialize mylib as a git repo
    Command::new("git")
        .args(["init"])
        .current_dir(mylib_dir.path())
        .output()?;

    // Create a simple setup.py
    mylib_dir.child("setup.py").write_str(
        r#"
from setuptools import setup, find_packages

setup(
    name="mylib",
    version="0.1.0",
    packages=find_packages(),
)
"#,
    )?;

    // Create a simple module file
    let mylib_package = mylib_dir.child("mylib");
    mylib_package.create_dir_all()?;
    mylib_package.child("__init__.py").write_str(
        r#"
from .helpers import helper

def main():
    return f"Hello from mylib, {helper.help()}"
"#,
    )?;

    // Set helper as a submodule
    Command::new("git")
        .args(["submodule", "add", "../utilities/helpers", "mylib/helpers"])
        .env("GIT_ALLOW_PROTOCOL", "file:ext:http:https:ssh")
        .current_dir(mylib_dir.path())
        .assert()
        .success();
    mylib_dir
        .child(".gitmodules")
        .assert(predicate::path::is_file());
    mylib_package
        .child("helpers")
        .child("helper.py")
        .assert(predicate::path::is_file());

    // Add and commit in mylib
    Command::new("git")
        .args(["add", "."])
        .current_dir(mylib_dir.path())
        .output()?;

    Command::new("git")
        .args(["commit", "-m", "Initial mylib commit with submodule"])
        .current_dir(mylib_dir.path())
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()?;

    let mut filters = context.filters();
    filters.push((r"@[0-9a-f]{40}", "@COMMIT_HASH"));

    uv_snapshot!(filters, context.pip_install()
        .arg(format!("git+file://{}", mylib_dir.path().display()))
        // Pass through environment variable to allow file:// URLs in Git subprocesses
        .env("GIT_ALLOW_PROTOCOL", "file:ext:http:https:ssh"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + mylib==0.1.0 (from git+file://[TEMP_DIR]/mylib@COMMIT_HASH)
    ");

    Ok(())
}

#[test]
#[cfg(feature = "test-git")]
fn install_git_submodule_remote() {
    const TEST_REPO: &str = "astral-test/uv-submodule-pypackage.git";
    const TEST_REV: &str = "d2c44b87eef25896dd30a6e55d4689b918180c7b";
    let context = uv_test::test_context!("3.13");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("git+https://github.com/{TEST_REPO}@{TEST_REV}")), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-submodule-pypackage.git@d2c44b87eef25896dd30a6e55d4689b918180c7b)
    ");
}

/// Like `install_git_submodule_remote` but the submodule URL is relative.
/// See: <https://github.com/astral-test/uv-submodule-pypackage/commit/377720a1a7f48279bbfc17988454132f13644e84>
#[test]
#[cfg(feature = "test-git")]
fn install_git_submodule_remote_relative() {
    const TEST_REPO: &str = "astral-test/uv-submodule-pypackage.git";
    const TEST_REV: &str = "377720a1a7f48279bbfc17988454132f13644e84";
    let context = uv_test::test_context!("3.13");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("git+https://github.com/{TEST_REPO}@{TEST_REV}")), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-submodule-pypackage.git@377720a1a7f48279bbfc17988454132f13644e84)
    ");
}

/// Modify a project to use a `src` layout.
#[test]
fn change_layout_src() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-e .")?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]

        [build-system]
        requires = ["hatchling"]
        build-backend = "hatchling.build"
        "#,
    )?;

    context
        .temp_dir
        .child("src")
        .child("project")
        .child("__init__.py")
        .touch()?;

    // Installing should build the package.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    // Reinstalling should have no effect.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Replace the `src` layout with a flat layout.
    fs_err::remove_dir_all(context.temp_dir.child("src").path())?;

    context
        .temp_dir
        .child("project")
        .child("__init__.py")
        .touch()?;

    // Installing should rebuild the package.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    // Reinstalling should have no effect.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

/// Modify a custom directory in the cache keys.
#[test]
fn change_layout_custom_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("-e .")?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv]
        cache-keys = [{ dir = "build" }]
        "#,
    )?;

    context
        .temp_dir
        .child("src")
        .child("project")
        .child("__init__.py")
        .touch()?;

    // Installing should build the package.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    // Reinstalling should have no effect.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Create the `build` directory.
    fs_err::create_dir(context.temp_dir.child("build"))?;

    // Installing should rebuild the package.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    // Reinstalling should have no effect.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    // Remove the `build` directory.
    fs_err::remove_dir(context.temp_dir.child("build"))?;

    // Installing should rebuild the package.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    // Reinstalling should have no effect.
    uv_snapshot!(context.filters(), context.pip_install().arg("-r").arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_registry_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");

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

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    // An unrelated distribution should not be inspected when installing from a `pylock.toml`.
    let unrelated = context.site_packages().join("unrelated-1.0.0.dist-info");
    fs::create_dir_all(&unrelated)?;
    fs::write(unrelated.join("direct_url.json"), "invalid")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_registry_sdist() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_exclude_newer("2025-01-29T00:00:00Z");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["source-distribution"]
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + source-distribution==0.0.3
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_invalid_artifact_urls() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "foo"
        version = "1.0.0"
        wheels = [{ name = "foo-1.0.0-py3-none-any.whl", url = "data:application/octet-stream,ignored", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid artifact URL: data:application/octet-stream,ignored
    "
    );

    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "foo"
        version = "1.0.0"
        sdist = { name = "foo-1.0.0.tar.gz", url = "data:application/octet-stream,ignored", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid artifact URL: data:application/octet-stream,ignored
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_invalid_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pylock_toml = context.temp_dir.child("pylock.toml");

    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "foo"
        version = "1.0.0"
        wheels = [{ name = "foo-1.0.0-py3-none-any.whl", url = "https://example.com/foo-1.0.0-py3-none-any.whl", hashes = { sha256 = "short" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @r###"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Not a valid `pylock.toml` file: pylock.toml
      cause: TOML parse error at line 9, column 123
               |
             9 |         wheels = [{ name = "foo-1.0.0-py3-none-any.whl", url = "https://example.com/foo-1.0.0-py3-none-any.whl", hashes = { sha256 = "short" } }]
               |                                                                                                                           ^^^^^^^^^^^^^^^^^^^^
             Invalid hash digest length (expected 64 hexadecimal characters, found 5)
             in `sha256`
    "###);

    Ok(())
}

#[test]
fn pep_751_install_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a local dependency in a subdirectory.
    let pyproject_toml = context.temp_dir.child("foo").child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "foo"
        version = "1.0.0"
        dependencies = ["anyio"]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    context
        .temp_dir
        .child("foo")
        .child("src")
        .child("foo")
        .child("__init__.py")
        .touch()?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["foo"]

        [tool.uv.sources]
        foo = { path = "foo" }
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + anyio==4.3.0
     + foo==1.0.0 (from file://[TEMP_DIR]/foo)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 4 packages in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_require_hashes_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("foo").child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "foo"
        version = "1.0.0"

        [build-system]
        requires = ["hatchling"]
        build-backend = "hatchling.build"
        "#,
    )?;
    context
        .temp_dir
        .child("foo")
        .child("src")
        .child("foo")
        .child("__init__.py")
        .touch()?;

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "foo"
        version = "1.0.0"
        directory = { path = "foo" }
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("--require-hashes"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: foo
    "
    );

    Ok(())
}

#[test]
#[cfg(all(feature = "test-universal", feature = "test-git"))]
fn pep_751_install_git_rejects_mismatched_exact_revision() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(indoc! {r#"
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "example"
        version = "1.0.0"
        vcs = { type = "git", url = "https://git:secret-token@example.com/pkg.git", requested-revision = "0dacfd662c64cb4ceb16e6cf65a157a8b715b979", commit-id = "b270df1a2fb5d012294e9aaf05e7e0bab1e6a389" }
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Exact Git revision `0dacfd662c64cb4ceb16e6cf65a157a8b715b979` does not match precise commit `b270df1a2fb5d012294e9aaf05e7e0bab1e6a389` for `https://git:****@example.com/pkg.git`
    ");

    context.temp_dir.child("requirements.in").write_str(
        "example @ git+https://git:secret-token@example.com/pkg.git@0dacfd662c64cb4ceb16e6cf65a157a8b715b979\n",
    )?;

    uv_snapshot!(context.filters(), context.pip_compile()
        .arg("requirements.in")
        .arg("--universal")
        .arg("--offline")
        .arg("-o")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Exact Git revision `0dacfd662c64cb4ceb16e6cf65a157a8b715b979` does not match precise commit `b270df1a2fb5d012294e9aaf05e7e0bab1e6a389` for `https://git:****@example.com/pkg.git`
    ");

    Ok(())
}

#[test]
#[cfg(feature = "test-git")]
fn pep_751_install_git() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage.git@0.0.1"]
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage.git@0dacfd662c64cb4ceb16e6cf65a157a8b715b979)
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_url_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["anyio @ https://files.pythonhosted.org/packages/14/fd/2f20c40b45e4fb4324834aea24bd4afdf1143390242c0b33774da0e2e34f/anyio-4.3.0-py3-none-any.whl"]
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 2 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0 (from https://files.pythonhosted.org/packages/14/fd/2f20c40b45e4fb4324834aea24bd4afdf1143390242c0b33774da0e2e34f/anyio-4.3.0-py3-none-any.whl)
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 3 packages in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_url_sdist() -> Result<()> {
    let server = PackseServer::new("simple/single-package.toml");
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(&formatdoc! {
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["a @ {sdist_url}"]
        "#,
        sdist_url = server.file_url("a-1.0.0.tar.gz"),
    })?;

    context
        .export()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + a==1.0.0 (from http://[LOCALHOST]/files/a-1.0.0.tar.gz)
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--index-url")
        .arg(server.index_url())
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_install_path_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Download the source.
    let archive = context.temp_dir.child("iniconfig-2.0.0-py3-none-any.whl");
    download_to_disk(
        "https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl",
        &archive,
    );

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]

        [tool.uv.sources]
        iniconfig = { path = "iniconfig-2.0.0-py3-none-any.whl" }
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    let lock = context.read("pylock.toml");

    insta::with_settings!({
        filters => context.filters(),
    }, {
        insta::assert_snapshot!(
            lock, @r#"
        # This file was autogenerated by uv via the following command:
        #    uv export --cache-dir [CACHE_DIR] -o pylock.toml
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        archive = { path = "iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "b6a85871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374" } }
        "#
        );
    });

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed 1 package in [TIME]
     + iniconfig==2.0.0 (from file://[TEMP_DIR]/iniconfig-2.0.0-py3-none-any.whl)
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_prefers_path_over_url() -> Result<()> {
    let context = uv_test::test_context!("3.13");

    for wheel in [
        "ok-1.0.0-py3-none-any.whl",
        "basic_package-0.1.0-py3-none-any.whl",
    ] {
        fs::copy(
            context.workspace_root.join("test/links").join(wheel),
            context.temp_dir.child(wheel),
        )?;
    }

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "ok"
        version = "1.0.0"
        archive = { path = "ok-1.0.0-py3-none-any.whl", url = "https://example.invalid/ok-1.0.0.tar.gz", hashes = { sha256 = "79f0b33e6ce1e09eaa1784c8eee275dfe84d215d9c65c652f07c18e85fdaac5f" } }

        [[packages]]
        name = "basic-package"
        version = "0.1.0"
        wheels = [{ path = "basic_package-0.1.0-py3-none-any.whl", url = "https://example.invalid/basic_package-0.1.0-py3-none-any.whl", hashes = { sha256 = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--no-build")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + basic-package==0.1.0
     + ok==1.0.0 (from file://[TEMP_DIR]/ok-1.0.0-py3-none-any.whl)
    ");

    Ok(())
}

#[test]
fn pep_751_install_path_sdist() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Download the source.
    let archive = context.temp_dir.child("iniconfig-2.0.0.tar.gz");
    download_to_disk(
        "https://files.pythonhosted.org/packages/d7/4b/cbd8e699e64a6f16ca3a8220661b5f83792b3017d0f79807cb8708d33913/iniconfig-2.0.0.tar.gz",
        &archive,
    );

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]

        [tool.uv.sources]
        iniconfig = { path = "iniconfig-2.0.0.tar.gz" }
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0 (from file://[TEMP_DIR]/iniconfig-2.0.0.tar.gz)
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

#[test]
fn pep_751_empty_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pylock_toml = context.temp_dir.child("pylock.toml");

    allow_duplicates! {
        for (table, filename) in [
            ("[packages.archive]", "iniconfig-2.0.0.tar.gz"),
            ("[packages.sdist]", "iniconfig-2.0.0.tar.gz"),
            ("[[packages.wheels]]", "iniconfig-2.0.0-py3-none-any.whl"),
        ] {
            pylock_toml.write_str(&formatdoc! {r#"
                lock-version = "1.0"
                created-by = "uv"

                [[packages]]
                name = "iniconfig"
                version = "2.0.0"
                {table}
                url = "https://example.com/{filename}"
                hashes = {{}}
            "#})?;

            // Requiring hashes should still reject artifacts with empty hash tables.
            uv_snapshot!(context.filters(), context.pip_install()
                .arg("--preview")
                .arg("--offline")
                .arg("--dry-run")
                .arg("--require-hashes")
                .arg("-r")
                .arg("pylock.toml"), @"
            exit_code: 2 (failure)
            ----- stderr -----
            warning: Empty hash tables in `pylock.toml` will be rejected in a future uv version. Rerun the original `uv export` or `uv pip compile` command to regenerate the file.
            error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: iniconfig
            ");
        }
        Ok::<(), anyhow::Error>(())
    }?;

    Ok(())
}

#[test]
fn pep_751_missing_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("pylock.toml").write_str(indoc! {r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl" }]
    "#})?;

    // Omitting the required hashes field should fail even with verification disabled.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("--no-verify-hashes")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Not a valid `pylock.toml` file: pylock.toml
      cause: TOML parse error at line 7, column 11
               |
             7 | wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl" }]
               |           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
             missing field `hashes`
    "#);

    Ok(())
}

#[test]
fn pep_751_empty_hashes_unselected_artifacts() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    fs::copy(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
        context.temp_dir.child("ok-1.0.0-py3-none-any.whl"),
    )?;
    context.temp_dir.child("pylock.toml").write_str(indoc! {r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "ok"
        version = "1.0.0"
        sdist = { url = "https://example.com/ok-1.0.0.tar.gz", hashes = {} }
        wheels = [
            { url = "https://example.com/ok-1.0.0-cp311-cp311-win32.whl", hashes = { sha3_256 = "0000000000000000000000000000000000000000000000000000000000000000" } },
            { path = "ok-1.0.0-py3-none-any.whl", hashes = { sha256 = "79f0b33e6ce1e09eaa1784c8eee275dfe84d215d9c65c652f07c18e85fdaac5f" } },
        ]

        [[packages]]
        name = "unused"
        version = "1.0.0"
        marker = "python_version < '3'"
        archive = { url = "https://example.com/unused-1.0.0.tar.gz", hashes = {} }
    "#})?;

    // Empty tables on unselected artifacts should warn once without preventing installation.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Empty hash tables in `pylock.toml` will be rejected in a future uv version. Rerun the original `uv export` or `uv pip compile` command to regenerate the file.
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + ok==1.0.0
    ");

    Ok(())
}

#[test]
fn pep_751_unsupported_hashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("pylock.toml").write_str(indoc! {r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha3_256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]
    "#})?;

    // Unsupported algorithms should remain valid when parsing a pylock file.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("--no-verify-hashes")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    ");

    // Requiring hashes should reject artifacts with only unsupported algorithms.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("--require-hashes")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: In `--require-hashes` mode, all requirements must have a hash, but none were provided for: iniconfig
    ");

    Ok(())
}

#[test]
fn pep_751_hash_mismatch() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Download the source.
    let archive = context.temp_dir.child("iniconfig-2.0.0-py3-none-any.whl");
    download_to_disk(
        "https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl",
        &archive,
    );

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(r#"
        # This file was autogenerated by uv via the following command:
        #    uv export --cache-dir [CACHE_DIR] -o pylock.toml
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        archive = { path = "iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "c5185871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374", sha3_256 = "0000000000000000000000000000000000000000000000000000000000000000" } }
    "#)?;

    // An unsupported algorithm should not prevent verification of a supported hash.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to read `iniconfig @ file://[TEMP_DIR]/iniconfig-2.0.0-py3-none-any.whl`
      cause: Hash mismatch for `iniconfig @ file://[TEMP_DIR]/iniconfig-2.0.0-py3-none-any.whl`

             Expected:
               sha256:c5185871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374

             Computed:
               sha256:b6a85871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374
    "
    );

    pylock_toml.write_str(&context.read("pylock.toml").replace(
        "c5185871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374",
        "b6a85871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374",
    ))?;

    // A matching supported hash should permit installation alongside an unsupported algorithm.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0 (from file://[TEMP_DIR]/iniconfig-2.0.0-py3-none-any.whl)
    ");

    Ok(())
}

#[test]
fn pep_751_rejects_mismatched_wheel_identity() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "different"
        version = "2.0.0"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Wheel filename `iniconfig-2.0.0-py3-none-any.whl` does not match package name `different`
    "#);

    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "iniconfig"
        version = "1.0.0"
        archive = { url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Wheel filename `iniconfig-2.0.0-py3-none-any.whl` does not match package version `1.0.0`
    "#);

    // An incompatible wheel must still be validated before falling back to the sdist.
    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        sdist = { url = "https://example.com/iniconfig-2.0.0.tar.gz", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }
        wheels = [{ url = "https://example.com/different-2.0.0-cp39-cp39-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Wheel filename `different-2.0.0-cp39-cp39-any.whl` does not match package name `iniconfig`
    "#);

    // A malformed wheel must not be ignored merely because an sdist is available.
    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        sdist = { url = "https://example.com/iniconfig-2.0.0.tar.gz", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }
        wheels = [{ url = "https://example.com/invalid.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The wheel filename `invalid.whl` is invalid: Must have a version
    "#);

    Ok(())
}

#[test]
fn pep_751_mix() -> Result<()> {
    let context = uv_test::test_context!("3.12");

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

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    context
        .export()
        .arg("-o")
        .arg("pylock.dev.toml")
        .assert()
        .success();

    context.temp_dir.child("requirements.txt").touch()?;
    context.temp_dir.child("constraints.txt").touch()?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("-r")
        .arg("pylock.dev.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Multiple `pylock.toml` files specified: `pylock.toml` vs. `pylock.dev.toml`
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot specify additional requirements alongside a `pylock.toml` file
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("-c")
        .arg("constraints.txt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot specify constraints with a `pylock.toml` file
    "
    );

    Ok(())
}

#[test]
fn pep_751_multiple_sources() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(r#"
        # This file was autogenerated by uv via the following command:
        #    uv export --cache-dir [CACHE_DIR] -o pylock.toml
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        index = "https://pypi.org/simple"
        sdist = { url = "https://files.pythonhosted.org/packages/16/3a/0d26ce356c7465a19c9ea8814b960f8a36c3b0d07c323176620b7b483e44/typing_extensions-4.10.0.tar.gz", size = 77558, hashes = { sha256 = "b0abd7c89e8fb96f98db18d86106ff1d90ab692004eb746cf6eda2682f91b3cb" } }
        wheels = [{ url = "https://files.pythonhosted.org/packages/f9/de/dc04a3ea60b22624b51c703a84bbe0184abcd1d0b9bc8074b5d6b7ab90bb/typing_extensions-4.10.0-py3-none-any.whl", size = 33926, hashes = { sha256 = "69b1a937c3a517342112fb4c6df7e72fc39a38e7891a5730ed4985b5214b5475" } }]
        archive = { path = "iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "c5185871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374" } }
    "#)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Package `typing-extensions` includes both a registry (`packages.wheels`) and an archive source (`packages.archive`)
    "
    );

    Ok(())
}

#[test]
fn pep_751_default_groups() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        default-groups = ["default"]

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        marker = "'default' in dependency_groups"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        marker = "'test' in dependency_groups"
        wheels = [{ url = "https://example.com/typing_extensions-4.10.0-py3-none-any.whl", hashes = { sha256 = "1111111111111111111111111111111111111111111111111111111111111111" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    ");

    Ok(())
}

#[test]
fn pep_751_default_groups_empty_public_groups() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        dependency-groups = []
        default-groups = ["default"]

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        marker = "'default' in dependency_groups"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        marker = "'test' in dependency_groups"
        wheels = [{ url = "https://example.com/typing_extensions-4.10.0-py3-none-any.whl", hashes = { sha256 = "1111111111111111111111111111111111111111111111111111111111111111" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    ");

    Ok(())
}

#[test]
fn pep_751_default_groups_unrelated_public_groups() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        dependency-groups = ["test"]
        default-groups = ["default"]

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        marker = "'default' in dependency_groups"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        marker = "'test' in dependency_groups"
        wheels = [{ url = "https://example.com/typing_extensions-4.10.0-py3-none-any.whl", hashes = { sha256 = "1111111111111111111111111111111111111111111111111111111111111111" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    ");

    Ok(())
}

#[test]
fn pep_751_default_groups_overlapping_public_groups() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        dependency-groups = ["default", "test"]
        default-groups = ["default"]

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        marker = "'default' in dependency_groups"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        marker = "'test' in dependency_groups"
        wheels = [{ url = "https://example.com/typing_extensions-4.10.0-py3-none-any.whl", hashes = { sha256 = "1111111111111111111111111111111111111111111111111111111111111111" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    ");

    Ok(())
}

#[test]
fn pep_751_default_groups_explicit_group() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        dependency-groups = ["test"]
        default-groups = ["default"]

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        marker = "'default' in dependency_groups"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        marker = "'test' in dependency_groups"
        wheels = [{ url = "https://example.com/typing_extensions-4.10.0-py3-none-any.whl", hashes = { sha256 = "1111111111111111111111111111111111111111111111111111111111111111" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml")
        .arg("--group")
        .arg("test"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Would download 1 package
    Would install 1 package
     + typing-extensions==4.10.0
    ");

    Ok(())
}

#[test]
fn pep_751_default_groups_absent() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("pylock.toml").write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"
        dependency-groups = ["default", "test"]

        [[packages]]
        name = "iniconfig"
        version = "2.0.0"
        marker = "'default' in dependency_groups"
        wheels = [{ url = "https://example.com/iniconfig-2.0.0-py3-none-any.whl", hashes = { sha256 = "0000000000000000000000000000000000000000000000000000000000000000" } }]

        [[packages]]
        name = "typing-extensions"
        version = "4.10.0"
        marker = "'test' in dependency_groups"
        wheels = [{ url = "https://example.com/typing_extensions-4.10.0-py3-none-any.whl", hashes = { sha256 = "1111111111111111111111111111111111111111111111111111111111111111" } }]
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("--offline")
        .arg("--dry-run")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked in [TIME]
    Would make no changes
    ");

    Ok(())
}

#[test]
fn pep_751_groups() -> Result<()> {
    let context = uv_test::test_context!("3.13");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(
        r#"
lock-version = "1.0"
requires-python = "==3.13.*"
environments = [
    "python_version == \"3.13\"",
]
extras = ["async", "dev"]
dependency-groups = ["default", "test"]
default-groups = ["default"]
created-by = "pdm"
[[packages]]
name = "anyio"
version = "4.9.0"
requires-python = ">=3.9"
sdist = {name = "anyio-4.9.0.tar.gz", url = "https://files.pythonhosted.org/packages/95/7d/4c1bd541d4dffa1b52bd83fb8527089e097a106fc90b467a7313b105f840/anyio-4.9.0.tar.gz", hashes = {sha256 = "673c0c244e15788651a4ff38710fea9675823028a6f08a5eda409e0c9840a028"}}
wheels = [
    {name = "anyio-4.9.0-py3-none-any.whl",url = "https://files.pythonhosted.org/packages/a1/ee/48ca1a7c89ffec8b6a0c5d02b89c305671d5ffd8d3c94acf8b8c408575bb/anyio-4.9.0-py3-none-any.whl",hashes = {sha256 = "9f76d541cad6e36af7beb62e978876f3b41e3e04f2c1fbf0884604c0a9c4d93c"}},
]
marker = "\"async\" in extras"

[packages.tool.pdm]
dependencies = [
    "exceptiongroup>=1.0.2; python_version < \"3.11\"",
    "idna>=2.8",
    "sniffio>=1.1",
    "typing-extensions>=4.5; python_version < \"3.13\"",
]

[[packages]]
name = "blinker"
version = "1.9.0"
requires-python = ">=3.9"
sdist = {name = "blinker-1.9.0.tar.gz", url = "https://files.pythonhosted.org/packages/21/28/9b3f50ce0e048515135495f198351908d99540d69bfdc8c1d15b73dc55ce/blinker-1.9.0.tar.gz", hashes = {sha256 = "b4ce2265a7abece45e7cc896e98dbebe6cead56bcf805a3d23136d145f5445bf"}}
wheels = [
    {name = "blinker-1.9.0-py3-none-any.whl",url = "https://files.pythonhosted.org/packages/10/cb/f2ad4230dc2eb1a74edf38f1a38b9b52277f75bef262d8908e60d957e13c/blinker-1.9.0-py3-none-any.whl",hashes = {sha256 = "ba0efaa9080b619ff2f3459d1d500c57bddea4a6b424b60a91141db6fd2f08bc"}},
]
marker = "\"dev\" in extras"

[packages.tool.pdm]
dependencies = []

[[packages]]
name = "idna"
version = "3.10"
requires-python = ">=3.6"
sdist = {name = "idna-3.10.tar.gz", url = "https://files.pythonhosted.org/packages/f1/70/7703c29685631f5a7590aa73f1f1d3fa9a380e654b86af429e0934a32f7d/idna-3.10.tar.gz", hashes = {sha256 = "12f65c9b470abda6dc35cf8e63cc574b1c52b11df2c86030af0ac09b01b13ea9"}}
wheels = [
    {name = "idna-3.10-py3-none-any.whl",url = "https://files.pythonhosted.org/packages/76/c6/c88e154df9c4e1a2a66ccf0005a88dfb2650c1dffb6f5ce603dfbd452ce3/idna-3.10-py3-none-any.whl",hashes = {sha256 = "946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3"}},
]
marker = "\"async\" in extras"

[packages.tool.pdm]
dependencies = []

[[packages]]
name = "iniconfig"
version = "2.1.0"
requires-python = ">=3.8"
sdist = {name = "iniconfig-2.1.0.tar.gz", url = "https://files.pythonhosted.org/packages/f2/97/ebf4da567aa6827c909642694d71c9fcf53e5b504f2d96afea02718862f3/iniconfig-2.1.0.tar.gz", hashes = {sha256 = "3abbd2e30b36733fee78f9c7f7308f2d0050e88f0087fd25c2645f63c773e1c7"}}
wheels = [
    {name = "iniconfig-2.1.0-py3-none-any.whl",url = "https://files.pythonhosted.org/packages/2c/e1/e6716421ea10d38022b952c159d5161ca1193197fb744506875fbb87ea7b/iniconfig-2.1.0-py3-none-any.whl",hashes = {sha256 = "9deba5723312380e77435581c6bf4935c94cbfab9b1ed33ef8d238ea168eb760"}},
]
marker = "\"default\" in dependency_groups"

[packages.tool.pdm]
dependencies = []

[[packages]]
name = "pygments"
version = "2.19.2"
requires-python = ">=3.8"
sdist = {name = "pygments-2.19.2.tar.gz", url = "https://files.pythonhosted.org/packages/b0/77/a5b8c569bf593b0140bde72ea885a803b82086995367bf2037de0159d924/pygments-2.19.2.tar.gz", hashes = {sha256 = "636cb2477cec7f8952536970bc533bc43743542f70392ae026374600add5b887"}}
wheels = [
    {name = "pygments-2.19.2-py3-none-any.whl",url = "https://files.pythonhosted.org/packages/c7/21/705964c7812476f378728bdf590ca4b771ec72385c533964653c68e86bdc/pygments-2.19.2-py3-none-any.whl",hashes = {sha256 = "86540386c03d588bb81d44bc3928634ff26449851e99741617ecb9037ee5ec0b"}},
]
marker = "\"test\" in dependency_groups"

[packages.tool.pdm]
dependencies = []

[[packages]]
name = "sniffio"
version = "1.3.1"
requires-python = ">=3.7"
sdist = {name = "sniffio-1.3.1.tar.gz", url = "https://files.pythonhosted.org/packages/a2/87/a6771e1546d97e7e041b6ae58d80074f81b7d5121207425c964ddf5cfdbd/sniffio-1.3.1.tar.gz", hashes = {sha256 = "f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc"}}
wheels = [
    {name = "sniffio-1.3.1-py3-none-any.whl",url = "https://files.pythonhosted.org/packages/e9/44/75a9c9421471a6c4805dbf2356f7c181a29c1879239abab1ea2cc8f38b40/sniffio-1.3.1-py3-none-any.whl",hashes = {sha256 = "2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2"}},
]
marker = "\"async\" in extras"

[packages.tool.pdm]
dependencies = []

[tool.pdm]
hashes = {sha256 = "51795362d337720c28bd6c3a26eb33751f2b69590261f599ffb4172ee2c441c6"}

[[tool.pdm.targets]]
requires_python = "==3.13.*"
        "#,
    )?;

    // By default, only `iniconfig` should be installed, since it's in the default group.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.1.0
    "
    );

    // With `--extra async`, `anyio` should be installed.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("--extra")
        .arg("async"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.9.0
     + idna==3.10
     + sniffio==1.3.1
    "
    );

    // With `--group test`, `pygments` should be installed.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("--group")
        .arg("test"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + pygments==2.19.2
    "
    );

    // With `--all-extras`, `blinker` should be installed.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("--all-extras"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + blinker==1.9.0
    "
    );

    // `--group pylock.toml:test` should be rejected.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml")
        .arg("--group")
        .arg("pylock.toml:test"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value 'pylock.toml:test' for '--group <GROUP>': The `--group` path is required to end in `pyproject.toml` for compatibility with pip; got: pylock.toml

    For more information, try '--help'.
    "
    );

    Ok(())
}

#[test]
fn pep_751_lock_version() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(
        r#"
        lock-version = "2.0"
        created-by = "uv"
        packages = []
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Not a valid `pylock.toml` file: pylock.toml
      cause: TOML parse error at line 2, column 24
               |
             2 |         lock-version = "2.0"
               |                        ^^^^^
             unsupported lock version (`2.0`, but only major version 1 is supported)
    "#
    );

    // Later minor versions are forwards-compatible with the supported major version.
    pylock_toml.write_str(
        r#"
        lock-version = "1.1"
        created-by = "uv"
        packages = []
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Checked in [TIME]
    "#
    );

    Ok(())
}

#[test]
fn pep_751_incompatible_environment() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("pylock.toml").write_str(indoc! {r#"
        lock-version = "1.0"
        created-by = "uv"
        environments = ["python_version < '3.12'"]
        packages = []
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The target environment is not supported by the lockfile
    ");

    Ok(())
}

#[test]
fn pep_751_package_requires_python() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "example"
        marker = "python_version < '3.0'"
        requires-python = ">=99"
        directory = { path = "." }
        "#,
    )?;

    // Skip the Python requirement for packages excluded by their marker.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Checked in [TIME]
    "#
    );

    pylock_toml.write_str(
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "example"
        requires-python = ">=99"
        directory = { path = "." }
        "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Package `example` requires Python >=99, but the target Python version is 3.12.[X]
    "#
    );

    Ok(())
}

#[test]
fn pep_751_requires_python() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.13"]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["iniconfig"]
        "#,
    )?;

    context
        .export()
        .arg("-o")
        .arg("pylock.toml")
        .assert()
        .success();

    context
        .venv()
        .arg("--python")
        .arg("3.12")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The requested interpreter resolved to Python 3.12.[X], which is incompatible with the `pylock.toml`'s Python requirement: `>=3.13`
    "
    );

    Ok(())
}

/// Test that uv doesn't hang if an index returns a distribution for the wrong package.
#[tokio::test]
async fn bogus_redirect() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let redirect_server = MockServer::start().await;

    // Configure a bogus redirect where for all packages, anyio is returned.
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", "https://pypi.org/simple/anyio/"),
        )
        .mount(&redirect_server)
        .await;

    uv_snapshot!(
        context.filters(),
        context
            .pip_install()
            .arg("--default-index")
            .arg(redirect_server.uri())
            .arg("sniffio"),
        @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there are no versions of sniffio and you require sniffio, we can conclude that your requirements are unsatisfiable.

    hint: The index at `http://[LOCALHOST]/` listed a wheel for `anyio` when queried for `sniffio`; the wheel was ignored
    "
    );

    Ok(())
}

#[test]
fn reserved_script_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [project.scripts]
        "activate.bash" = "project:activate"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#,
    )?;

    context
        .temp_dir
        .child("src")
        .child("project")
        .child("__init__.py")
        .touch()?;

    uv_snapshot!(context.filters(), context.pip_install().arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    warning: The script name `activate.bash` is reserved for virtual environment activation scripts.
    Installed 1 package in [TIME]
     + project==0.1.0 (from file://[TEMP_DIR]/)
    "
    );

    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [project.scripts]
        "python" = "project:python"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#,
    )?;

    uv_snapshot!(context.filters(), context.pip_install().arg("."), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    error: Failed to install: project-0.1.0-py3-none-any.whl (project==0.1.0 (from file://[TEMP_DIR]/))
      cause: Scripts must not use the reserved name `python`, got: `python`
    "
    );

    Ok(())
}

/// A wheel without data must leave a matching directory in site-packages untouched.
#[test]
fn wheel_data_preserves_existing_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?).build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    let library = context.site_packages().join("foo-0.1.0.data/purelib");
    fs::create_dir_all(&library)?;
    fs::write(library.join("keep.txt"), "keep")?;

    context.pip_install().arg(&path).assert().success();
    assert_eq!(context.read(library.join("keep.txt")), "keep");
    assert!(!context.site_packages().join("keep.txt").exists());

    Ok(())
}

/// Reject unknown installation schemes before linking the wheel's packages.
#[test]
fn wheel_data_unknown_scheme() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.data/purelib/helper.py", ""),
            ("foo-0.1.0.data/unknown/file", ""),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Unknown wheel data type: unknown
    ");

    assert!(!context.site_packages().join("foo").exists());
    assert!(!context.site_packages().join("helper.py").exists());
    assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());

    Ok(())
}

/// Each entry directly under `.data` must be a directory.
#[test]
fn wheel_data_scheme_is_file() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[("foo-0.1.0.data/purelib", "")])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Expected a directory at `foo-0.1.0.data/purelib`
    ");

    assert!(!context.site_packages().join("foo").exists());
    assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());

    Ok(())
}

/// A relocated directory cannot occupy the path of the generated `RECORD`.
#[test]
fn wheel_data_record_is_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[(
            "foo-0.1.0.data/purelib/foo-0.1.0.dist-info/RECORD/notes",
            "",
        )])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Expected a file at `foo-0.1.0.dist-info/RECORD`
    ");

    assert!(!context.site_packages().join("foo").exists());
    assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());

    Ok(())
}

/// Spreading `.data/purelib` can replace a file in the wheel's own metadata directory.
#[test]
fn wheel_data_overrides_dist_info() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.dist-info/top_level.txt", "original"),
            (
                "foo-0.1.0.data/purelib/foo-0.1.0.dist-info/top_level.txt",
                "relocated",
            ),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    context.pip_install().arg(&path).assert().success();
    let dist_info = context.site_packages().join("foo-0.1.0.dist-info");
    assert_eq!(context.read(dist_info.join("top_level.txt")), "relocated");
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!dist_info.exists());

    Ok(())
}

/// On a case-insensitive filesystem, both files share a directory even though
/// their `RECORD` entries spell its name differently.
#[test]
fn wheel_data_dist_info_directory_case() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.data/purelib/helper.py", ""),
            ("foo-0.1.0.dist-info/licenses/A.txt", "a"),
            ("foo-0.1.0.dist-info/LICENSES/B.txt", "b"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    context.pip_install().arg(&path).assert().success();
    let dist_info = context.site_packages().join("foo-0.1.0.dist-info");
    assert_eq!(context.read(dist_info.join("licenses/A.txt")), "a");
    assert_eq!(context.read(dist_info.join("LICENSES/B.txt")), "b");
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!dist_info.exists());

    Ok(())
}

/// A bundled script can need execute permissions even when its shebang is
/// unchanged. Setting them on a hard link would also change the cached wheel.
#[cfg(unix)]
#[test]
fn wheel_data_script_permissions_hardlink() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let context = uv_test::test_context!("3.12");
    let script = "foo-0.1.0.data/scripts/tool";
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[(script, "#!/bin/sh\nexit 0\n")])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    context
        .pip_install()
        .args(["--link-mode", "hardlink"])
        .arg(&path)
        .assert()
        .success();

    let cached = context
        .cache_files(CacheBucket::Archive)?
        .into_iter()
        .find(|path| path.ends_with(script))
        .context("missing cached script")?;
    let installed = context.venv.join("bin/tool");
    assert_eq!(fs::metadata(cached)?.permissions().mode() & 0o111, 0);
    assert_eq!(
        fs::metadata(&installed)?.permissions().mode() & 0o111,
        0o111
    );
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!installed.exists());

    Ok(())
}

/// Wheels normally omit signatures from `RECORD`. If the wheel lists them,
/// uninstall must remove them along with the other metadata.
#[test]
fn wheel_data_recorded_signatures() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.data/purelib/helper.py", ""),
            ("foo-0.1.0.dist-info/RECORD.jws", "jws"),
            ("foo-0.1.0.dist-info/RECORD.p7s", "p7s"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    context.pip_install().arg(&path).assert().success();
    let dist_info = context.site_packages().join("foo-0.1.0.dist-info");
    assert_eq!(context.read(dist_info.join("RECORD.jws")), "jws");
    assert_eq!(context.read(dist_info.join("RECORD.p7s")), "p7s");
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!dist_info.exists());

    Ok(())
}

/// On a case-sensitive filesystem, `Record` is a distinct destination even
/// when a symlink at that path points to `RECORD`.
#[cfg(target_os = "linux")]
#[test]
fn wheel_data_lowercase_record() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.dist-info/record", "extra metadata"),
            (
                "foo-0.1.0.data/purelib/foo-0.1.0.dist-info/Record",
                "relocated metadata",
            ),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    let dist_info = context.site_packages().join("foo-0.1.0.dist-info");
    fs::create_dir_all(&dist_info)?;
    symlink("RECORD", dist_info.join("Record"))?;

    context.pip_install().arg(&path).assert().success();
    assert!(!dist_info.join("Record").is_symlink());
    assert_eq!(context.read(dist_info.join("record")), "extra metadata");
    assert_eq!(context.read(dist_info.join("Record")), "relocated metadata");
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!dist_info.exists());

    Ok(())
}

/// Both top-level and library hooks must be able to import the wheel's modules
/// even if installing the wheel's metadata fails. Only the initializer from
/// purelib imports the helper that the wheel ships at its root.
#[cfg(unix)]
#[test]
fn wheel_data_before_startup_hooks() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    // uv creates this alias on 64-bit Linux.
    if !context.venv.join("lib64").exists() {
        symlink("lib", context.venv.join("lib64"))?;
    }
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .entry_points(&["foo".to_string()])
        .files(&[
            ("a.pth", "import foo_pure, foo_data\n"),
            ("sitecustomize/__init__.py", ""),
            ("sitecustomize/helper.py", "print('customize')\n"),
            (
                "foo-0.1.0.data/purelib/sitecustomize/__init__.py",
                "from . import helper\n",
            ),
            (
                "foo-0.1.0.data/data/lib/python3.12/site-packages/foo_data.py",
                "print('data')\n",
            ),
            (
                "foo-0.1.0.data/data/lib64/python3.12/site-packages/foo_alias.py",
                "print('alias')\n",
            ),
            (
                "foo-0.1.0.data/purelib/b.pth",
                "import foo_plat, foo_alias\n",
            ),
            ("foo-0.1.0.data/purelib/foo_pure.py", "print('purelib')\n"),
            ("foo-0.1.0.data/platlib/foo_plat.py", "print('platlib')\n"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;
    let script = context.venv.child("bin/foo");
    script.write_str("original command")?;

    // A regular file blocks creation of the metadata directory after the hooks are linked.
    fs::write(context.site_packages().join("foo-0.1.0.dist-info"), "")?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--link-mode")
        .arg("copy")
        .arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: failed to create directory `[SITE_PACKAGES]/foo-0.1.0.dist-info`: File exists (os error 17)
    ");

    script.assert("original command");
    assert!(!context.site_packages().join("foo-0.1.0.data").exists());

    uv_snapshot!(context.python_command().arg("-c").arg("pass"), @"
    exit_code: 0 (success)
    ----- stdout -----
    purelib
    data
    platlib
    alias
    customize
    ");

    Ok(())
}

/// With `--target`, the data directory also serves as an import root.
#[cfg(unix)]
#[test]
fn wheel_data_before_target_startup_hooks() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_filtered_exe_suffix();
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.data/purelib/foo.pth", "import foo_helper\n"),
            ("foo-0.1.0.data/data/foo_helper.py", "print('helper')\n"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    fs::write(context.site_packages().join("foo-0.1.0.dist-info"), "")?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--target")
        .arg(context.site_packages())
        .arg("--link-mode")
        .arg("copy")
        .arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: failed to create directory `[SITE_PACKAGES]/foo-0.1.0.dist-info`: File exists (os error 17)
    ");

    uv_snapshot!(context.python_command().arg("-c").arg("pass"), @"
    exit_code: 0 (success)
    ----- stdout -----
    helper
    ");

    Ok(())
}

/// A failed library install must leave startup hooks inactive. A rebuilt wheel of the
/// same version can omit modules from the wheel root as well as the library directories.
#[cfg(unix)]
#[test]
fn wheel_data_relocation_failure() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo/obsolete.py", ""),
            ("foo.pth", "import foo_plat\n"),
            ("sitecustomize.py", "import foo_plat\n"),
            ("foo-0.1.0.data/purelib/bar.pth", "import foo_plat\n"),
            ("foo-0.1.0.data/platlib/foo_plat/__init__.py", ""),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    // A regular file blocks creation of the package directory.
    fs::write(context.site_packages().join("foo_plat"), "")?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Expected a directory at `[SITE_PACKAGES]/foo_plat`
    ");

    assert!(!context.site_packages().join("foo/obsolete.py").exists());
    assert!(!context.site_packages().join("foo.pth").exists());
    assert!(!context.site_packages().join("sitecustomize.py").exists());
    assert!(!context.site_packages().join("bar.pth").exists());
    assert!(!context.site_packages().join("foo-0.1.0.data").exists());
    assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());

    fs::remove_file(context.site_packages().join("foo_plat"))?;
    let (_, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[("foo-0.1.0.data/platlib/new.py", "")])
        .build();
    fs::write(&path, wheel)?;
    uv_snapshot!(context.filters(), context.pip_install().arg("--reinstall").arg(&path), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl)
    ");

    assert!(context.site_packages().join("new.py").is_file());
    assert!(!context.site_packages().join("foo/obsolete.py").exists());
    assert!(!context.site_packages().join("foo_plat").exists());
    assert!(!context.site_packages().join("bar.pth").exists());

    Ok(())
}

/// Without a `RECORD`, a root file that blocks a library directory would also
/// block a subsequent install of a corrected wheel.
#[test]
fn wheel_data_conflicts_with_root_file() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("assets", ""),
            ("foo-0.1.0.data/purelib/assets/config.json", "{}"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Cannot install `[SITE_PACKAGES]/assets` as both a file and a directory
    ");

    let site_packages = context.site_packages();
    assert!(!site_packages.join("assets").exists());
    assert!(!site_packages.join("foo").exists());

    let (_, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[("foo-0.1.0.data/purelib/assets/config.json", "{}")])
        .build();
    fs::write(&path, wheel)?;
    context
        .pip_install()
        .arg("--reinstall")
        .arg(&path)
        .assert()
        .success();
    assert!(site_packages.join("assets/config.json").is_file());
    Ok(())
}

/// With `--target`, `purelib` and `platlib` share the same destination.
#[test]
fn wheel_data_conflicting_library_trees() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_filtered_exe_suffix();
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.data/purelib/pkg/assets", ""),
            ("foo-0.1.0.data/platlib/pkg/assets/config.json", "{}"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().args(["--target", "target"]).arg(&path), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: .venv/[BIN]/[PYTHON]
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Cannot install `target/pkg/assets` as both a file and a directory
    ");

    assert!(!context.temp_dir.join("target/pkg").exists());
    assert!(!context.temp_dir.join("target/foo").exists());
    Ok(())
}

/// A directory blocking a library file must be detected before any wheel
/// files overwrite modules that are already in site-packages.
#[test]
fn wheel_data_obstructed_library_file() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("existing.py", "new"),
            ("foo-0.1.0.data/purelib/shared/module.py", ""),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    let site_packages = context.site_packages();
    fs::write(site_packages.join("existing.py"), "original")?;
    fs::create_dir_all(site_packages.join("shared/module.py"))?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Expected a file at `[SITE_PACKAGES]/shared/module.py`
    ");

    assert_eq!(context.read(site_packages.join("existing.py")), "original");
    assert!(!site_packages.join("foo").exists());
    assert!(site_packages.join("shared/module.py").is_dir());

    Ok(())
}

/// Uninstall after a partial metadata copy must remove the library hook but leave
/// the directory that blocked the copy intact.
#[cfg(unix)]
#[test]
fn wheel_data_uninstall_after_metadata_failure() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.data/purelib/foo.pth", "import foo\n"),
            // A bundled RECORD must never be used as the installed manifest.
            (
                "foo-0.1.0.data/purelib/foo-0.1.0.dist-info/RECORD",
                "keep.txt,,\n",
            ),
            ("foo-0.1.0.dist-info/extra.txt", "metadata"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    let site_packages = context.site_packages();
    let blocker = site_packages.join("foo-0.1.0.dist-info/extra.txt");
    fs::create_dir_all(&blocker)?;
    fs::write(blocker.join("keep.txt"), "keep")?;
    fs::write(site_packages.join("keep.txt"), "keep")?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--link-mode")
        .arg("copy")
        .arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    warning: Failed to uninstall package at `[SITE_PACKAGES]/foo-0.1.0.dist-info` due to missing `RECORD` file. Installation may result in an incomplete environment.
    Uninstalled 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Failed to copy to `[SITE_PACKAGES]/foo-0.1.0.dist-info/extra.txt`
      cause: failed to rename file from [SITE_PACKAGES]/foo-0.1.0.dist-info/[TMP] to [SITE_PACKAGES]/foo-0.1.0.dist-info/extra.txt: Is a directory (os error 21)
    ");

    assert!(site_packages.join("foo.pth").is_file());
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!site_packages.join("foo").exists());
    assert!(!site_packages.join("foo.pth").exists());
    assert_eq!(context.read(blocker.join("keep.txt")), "keep");
    assert_eq!(context.read(site_packages.join("keep.txt")), "keep");

    Ok(())
}

/// When launcher creation fails, uninstall must remove the library hook and a
/// rebuilt wheel must be able to replace the assets directory with a file.
#[cfg(unix)]
#[test]
fn wheel_data_uninstall_after_launcher_failure() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .entry_points(&["foo".to_string()])
        .files(&[
            ("foo-0.1.0.data/purelib/foo.pth", "import foo\n"),
            ("foo-0.1.0.data/purelib/assets/config.json", "{}"),
            ("foo-0.1.0.data/data/notes", "notes"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    context.venv.child("bin/foo").create_dir_all()?;
    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: failed to rename file from [SITE_PACKAGES]/../../../bin/[TMP] to [SITE_PACKAGES]/../../../bin/foo: Is a directory (os error 21)
    ");

    let site_packages = context.site_packages();
    assert!(site_packages.join("foo.pth").is_file());
    assert!(site_packages.join("assets/config.json").is_file());
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!site_packages.join("foo").exists());
    assert!(!site_packages.join("foo.pth").exists());
    assert!(!site_packages.join("foo-0.1.0.data").exists());

    fs::remove_dir(context.venv.join("bin/foo"))?;
    let (_, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[("foo-0.1.0.data/purelib/assets", "new")])
        .build();
    fs::write(&path, wheel)?;
    context
        .pip_install()
        .arg("--reinstall")
        .arg(&path)
        .assert()
        .success();
    assert_eq!(context.read(site_packages.join("assets")), "new");

    Ok(())
}

/// A later data file can fail after the installer has generated a console script.
#[cfg(unix)]
#[test]
fn wheel_data_uninstall_after_data_failure() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .entry_points(&["foo".to_string()])
        .files(&[("foo-0.1.0.data/data/notes", "notes")])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    let blocker = context.venv.child("notes/keep.txt");
    blocker.write_str("keep")?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--link-mode")
        .arg("copy")
        .arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Failed to copy to `[VENV]/notes`
      cause: failed to rename file from [VENV]/[TMP] to [VENV]/notes: Is a directory (os error 21)
    ");

    assert!(context.venv.join("bin/foo").is_file());
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!context.venv.join("bin/foo").exists());
    blocker.assert("keep");

    Ok(())
}

/// Installing a data file and dropping a transitive dependency's REQUESTED
/// marker can change the paths in RECORD without changing the number of rows.
#[cfg(unix)]
#[test]
fn wheel_data_uninstall_after_installer_failure() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let version = "0.1.0".parse()?;
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &version)
        .files(&[
            ("foo-0.1.0.dist-info/REQUESTED", ""),
            ("foo-0.1.0.data/data/notes", "notes"),
            ("foo-0.1.0.dist-info/INSTALLER/keep.txt", ""),
        ])
        .build();
    fs::write(context.temp_dir.join(filename), wheel)?;
    let (filename, wheel) = WheelBuilder::new(&"bar".parse()?, &version)
        .requires(&["foo".parse()?])
        .build();
    fs::write(context.temp_dir.join(filename), wheel)?;

    // A local wheel would add a uv_cache.json row before writing INSTALLER.
    let links = FindLinksServer::new(context.temp_dir.path());
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.url())
        .arg("bar"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0)
      cause: failed to rename file from [SITE_PACKAGES]/foo-0.1.0.dist-info/[TMP] to [SITE_PACKAGES]/foo-0.1.0.dist-info/INSTALLER: Is a directory (os error 21)
    ");

    let dist_info = context.site_packages().join("foo-0.1.0.dist-info");
    assert!(!dist_info.join("REQUESTED").exists());
    assert!(
        !context
            .read(dist_info.join("RECORD"))
            .contains("/REQUESTED,")
    );
    assert!(context.venv.join("notes").is_file());
    context.pip_uninstall().arg("foo").assert().success();
    assert!(!context.venv.join("notes").exists());

    Ok(())
}

/// Both .pth files and native customization modules can depend on paths added
/// by a top-level .pth file. Even relocated metadata must wait for these hooks,
/// since an empty .dist-info directory makes the package appear installed.
#[cfg(unix)]
#[test]
fn wheel_data_hook_after_top_level_hook() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("a.pth", "extras\n"),
            ("extras/foo_helper.py", ""),
            ("foo-0.1.0.data/purelib/b.pth", "import foo_helper\n"),
            ("foo-0.1.0.data/purelib/foo-0.1.0.dist-info/extra.txt", ""),
            ("foo-0.1.0.data/platlib/sitecustomize.abi3.so", ""),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    let site_packages = context.site_packages();
    let library = site_packages.join("foo-0.1.0.data/purelib");
    fs::create_dir_all(&library)?;
    fs::write(library.join("b.pth"), "keep")?;
    fs::create_dir(site_packages.join("a.pth"))?;
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--link-mode")
        .arg("copy")
        .arg(&path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Failed to copy to `[SITE_PACKAGES]/a.pth`
      cause: failed to rename file from [SITE_PACKAGES]/[TMP] to [SITE_PACKAGES]/a.pth: Is a directory (os error 21)
    ");

    assert_eq!(context.read(library.join("b.pth")), "keep");
    assert!(!site_packages.join("b.pth").exists());
    assert!(!site_packages.join("sitecustomize.abi3.so").exists());
    assert!(!site_packages.join("foo-0.1.0.dist-info").exists());

    Ok(())
}

/// Follow a symlinked parent directory but replace a symlink at the file itself.
#[cfg(unix)]
#[test]
fn install_in_prefix_symlinked_wheel_data_directory() -> Result<()> {
    let context = uv_test::test_context!("3.11");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[("foo-0.1.0.data/data/man/man1/foo.1", "foo manual\n")])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    // Official Python images use an in-prefix symlink for man pages. See astral-sh/uv#21692.
    fs::create_dir_all(context.venv.join("share/man/man1"))?;
    symlink("share/man", context.venv.join("man"))?;
    let original = context.temp_dir.child("original");
    original.write_str("original")?;
    let manual = context.venv.child("share/man/man1/foo.1");
    symlink(original.path(), manual.path())?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--link-mode")
        .arg("copy")
        .arg(&path), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl)
    ");

    original.assert("original");
    assert!(!manual.is_symlink());
    manual.assert("foo manual\n");

    Ok(())
}

#[test]
fn reject_reserved_wheel_data_script_name() -> Result<()> {
    let interpreter = if cfg!(windows) {
        "python.exe"
    } else {
        "python"
    };
    let scripts = if cfg!(windows) { "Scripts" } else { "bin" };

    allow_duplicates! {
        for data_path in ["python", "python.py", "Python.exe", "python.EXE", "Python.PY"]
            .into_iter()
            .flat_map(|executable| {
                [
                    format!("foo-0.1.0.data/scripts/{executable}"),
                    format!("foo-0.1.0.data/data/{scripts}/{executable}"),
                ]
            })
        {
            let context = uv_test::test_context!("3.12").with_filter((
                r"got: `(?:Python\.(?:exe|PY)|python(?:\.EXE|\.py)?)`",
                "got: `python`",
            ));
            let wheel = context.temp_dir.join("foo-0.1.0-py3-none-any.whl");
            let record = formatdoc! {"
                foo/__init__.py,,
                foo-0.1.0.dist-info/METADATA,,
                foo-0.1.0.dist-info/WHEEL,,
                foo-0.1.0.dist-info/RECORD,,
                foo-0.1.0.data/data/harmless.txt,,
                {data_path},,
            "};
            let mut writer = ZipFileWriter::new(Vec::new());
            for (name, contents) in [
                ("foo/__init__.py", ""),
                (
                    "foo-0.1.0.dist-info/METADATA",
                    indoc! {"
                        Metadata-Version: 2.1
                        Name: foo
                        Version: 0.1.0
                    "},
                ),
                (
                    "foo-0.1.0.dist-info/WHEEL",
                    indoc! {"
                        Wheel-Version: 1.0
                        Root-Is-Purelib: true
                        Tag: py3-none-any
                    "},
                ),
                ("foo-0.1.0.dist-info/RECORD", record.as_str()),
                ("foo-0.1.0.data/data/harmless.txt", "this must not be moved"),
                (data_path.as_str(), "this must not replace python"),
            ] {
                let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
                block_on(writer.write_entry_whole(entry, contents.as_bytes()))?;
            }
            fs_err::write(&wheel, block_on(writer.close())?)?;

            uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
        exit_code: 1 (failure)
        ----- stderr -----
        Resolved 1 package in [TIME]
        Prepared 1 package in [TIME]
        error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
          cause: Scripts must not use the reserved name `python`, got: `python`
            ");

            Command::new(venv_bin_path(&context.venv).join(interpreter))
                .arg("--version")
                .assert()
                .success();
            assert!(!context.site_packages().join("foo").exists());
            assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());
            assert!(!context.venv.join("harmless.txt").exists());
        }
        Ok::<(), anyhow::Error>(())
    }?;

    Ok(())
}

/// Supply raw entry points so the installer can see names rejected by build backends.
fn wheel_with_entrypoint(
    context: &TestContext,
    section: &str,
    entrypoint_name: &str,
) -> Result<PathBuf> {
    let entry_points = formatdoc! {"
        [{section}]
        {entrypoint_name} = foo:main
    "};
    wheel_with_entrypoints(context, &entry_points)
}

fn wheel_with_entrypoints(context: &TestContext, entry_points: &str) -> Result<PathBuf> {
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .requires_python(Some(&">=3.12".parse()?))
        .files(&[("foo-0.1.0.dist-info/entry_points.txt", entry_points)])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;
    Ok(path)
}

#[test]
fn reject_wheel_entrypoint_paths() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let escaped_entrypoint = context.temp_dir.child("escaped-entrypoint");
    let wheel = wheel_with_entrypoint(
        &context,
        "console_scripts",
        &escaped_entrypoint.path().portable_display().to_string(),
    )?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Invalid entry point name in [console_scripts]: \"[TEMP_DIR]/escaped-entrypoint\"
    "
    );

    escaped_entrypoint.assert(predicates::path::missing());

    Ok(())
}

#[test]
fn reject_normalized_reserved_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "nested/../python")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Invalid entry point name in [console_scripts]: \"nested/../python\"
    "
    );

    Ok(())
}

#[test]
fn reject_case_variant_reserved_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "Python")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `python`, got: `Python`
    ");

    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "Python.PY")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `python`, got: `Python.PY`
    ");

    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "python.Py")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `python`, got: `python.Py`
    ");

    Ok(())
}

#[test]
fn reject_reserved_gui_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    // A reserved GUI launcher must be rejected before installing any startup hooks
    // or writing the preceding console launcher.
    let entry_points = indoc! {"
        [console_scripts]
        foo = foo:main
        [gui_scripts]
        python = foo:main
    "};
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("foo-0.1.0.dist-info/entry_points.txt", entry_points),
            ("root.pth", "import foo"),
            ("foo-0.1.0.data/purelib/library.pth", "import foo"),
        ])
        .build();
    let path = context.temp_dir.join(filename);
    fs::write(&path, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&path), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `python`, got: `python`
    "
    );

    assert!(!context.site_packages().join("root.pth").exists());
    assert!(!context.site_packages().join("library.pth").exists());
    assert!(!context.site_packages().join("foo-0.1.0.data").exists());
    assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());
    let launcher =
        venv_bin_path(&context.venv).join(format!("foo{}", std::env::consts::EXE_SUFFIX));
    assert!(!launcher.exists());

    Ok(())
}

#[test]
fn reject_free_threaded_python_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "python3.13t")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `python3.13t`, got: `python3.13t`
    "
    );

    Ok(())
}

#[test]
fn reject_windowed_free_threaded_python_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "pythonw3.13t")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `pythonw3.13t`, got: `pythonw3.13t`
    "
    );

    Ok(())
}

#[test]
fn reject_windows_rewritten_python_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "python.py")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `python`, got: `python.py`
    "
    );

    Ok(())
}

#[test]
fn reject_windows_rewritten_free_threaded_python_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "pythonw3.13t.py")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `pythonw3.13t`, got: `pythonw3.13t.py`
    "
    );

    Ok(())
}

#[test]
fn reject_pypy_major_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "pypy3")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `pypy3`, got: `pypy3`
    "
    );

    Ok(())
}

#[test]
fn reject_windows_rewritten_pypy_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "pypy.py")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: Scripts must not use the reserved name `pypy`, got: `pypy.py`
    "
    );

    Ok(())
}

#[test]
fn warn_activation_wheel_entrypoint_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoints(
        &context,
        "[console_scripts]\nactivate.bash = foo:main\nTool_2 = foo:main\n",
    )?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    warning: The script name `activate.bash` is reserved for virtual environment activation scripts.
    Installed 1 package in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl)
    "
    );

    let wrapper =
        venv_bin_path(&context.venv).join(format!("Tool_2{}", std::env::consts::EXE_SUFFIX));
    assert!(wrapper.is_file());

    Ok(())
}

#[test]
fn reject_normalized_gui_wheel_entrypoint_paths() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "gui_scripts", "nested/../normalized-gui")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Invalid entry point name in [gui_scripts]: \"nested/../normalized-gui\"
    "
    );

    let wrapper = venv_bin_path(&context.venv)
        .join(format!("normalized-gui{}", std::env::consts::EXE_SUFFIX));
    assert!(!wrapper.exists());

    Ok(())
}

#[test]
fn reject_normalized_wheel_entrypoint_paths() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoint(&context, "console_scripts", "nested/../normalized-script")?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Invalid entry point name in [console_scripts]: \"nested/../normalized-script\"
    "
    );

    let wrapper = venv_bin_path(&context.venv)
        .join(format!("normalized-script{}", std::env::consts::EXE_SUFFIX));
    assert!(!wrapper.exists());

    Ok(())
}

/// An invalid GUI name must fail before package files or console wrappers are installed.
#[test]
fn reject_invalid_gui_wheel_entrypoint_before_install() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = wheel_with_entrypoints(
        &context,
        "[console_scripts]\nvalid = foo:main\n[gui_scripts]\nfoo+bar = foo:main\n",
    )?;

    uv_snapshot!(context.filters(), context.pip_install().arg(&wheel), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    error: Failed to install: foo-0.1.0-py3-none-any.whl (foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl))
      cause: The wheel is invalid: Invalid entry point name in [gui_scripts]: \"foo+bar\"
    "
    );

    assert!(!context.site_packages().join("foo").exists());
    assert!(!context.site_packages().join("foo-0.1.0.dist-info").exists());
    let wrapper =
        venv_bin_path(&context.venv).join(format!("valid{}", std::env::consts::EXE_SUFFIX));
    assert!(!wrapper.exists());
    Ok(())
}

#[test]
fn pep_751_dependency() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pylock_toml = context.temp_dir.child("pylock.toml");
    pylock_toml.write_str(r#"
        # This file was autogenerated by uv via the following command:
        #    uv export --cache-dir [CACHE_DIR] -o pylock.toml
        lock-version = "1.0"
        created-by = "uv"
        requires-python = ">=3.12"

        [[packages]]
        name = "anyio"
        version = "4.3.0"
        sdist = { url = "https://files.pythonhosted.org/packages/db/4d/3970183622f0330d3c23d9b8a5f52e365e50381fd484d08e3285104333d3/anyio-4.3.0.tar.gz", upload-time = 2024-02-19T08:36:28Z, size = 159642, hashes = { sha256 = "f75253795a87df48568485fd18cdd2a3fa5c4f7c5be8e5e36637733fce06fed6" } }
        wheels = [{ url = "https://files.pythonhosted.org/packages/14/fd/2f20c40b45e4fb4324834aea24bd4afdf1143390242c0b33774da0e2e34f/anyio-4.3.0-py3-none-any.whl", upload-time = 2024-02-19T08:36:26Z, size = 85584, hashes = { sha256 = "048e05d0f6caeed70d731f3db756d35dcc1f35747c8c403364a8332c630441b8" } }]
        dependencies = [
            { name = "idna" },
            { name = "sniffio" },
        ]

        [[packages]]
        name = "idna"
        version = "3.6"
        sdist = { url = "https://files.pythonhosted.org/packages/bf/3f/ea4b9117521a1e9c50344b909be7886dd00a519552724809bb1f486986c2/idna-3.6.tar.gz", upload-time = 2023-11-25T15:40:54Z, size = 175426, hashes = { sha256 = "9ecdbbd083b06798ae1e86adcbfe8ab1479cf864e4ee30fe4e46a003d12491ca" } }
        wheels = [{ url = "https://files.pythonhosted.org/packages/c2/e7/a82b05cf63a603df6e68d59ae6a68bf5064484a0718ea5033660af4b54a9/idna-3.6-py3-none-any.whl", upload-time = 2023-11-25T15:40:52Z, size = 61567, hashes = { sha256 = "c05567e9c24a6b9faaa835c4821bad0590fbb9d5779e7caa6e1cc4978e7eb24f" } }]

        [[packages]]
        name = "sniffio"
        version = "1.3.1"
        sdist = { url = "https://files.pythonhosted.org/packages/a2/87/a6771e1546d97e7e041b6ae58d80074f81b7d5121207425c964ddf5cfdbd/sniffio-1.3.1.tar.gz", upload-time = 2024-02-25T23:20:04Z, size = 20372, hashes = { sha256 = "f4324edc670a0f49750a81b895f35c3adb843cca46f0530f79fc1babb23789dc" } }
        wheels = [{ url = "https://files.pythonhosted.org/packages/e9/44/75a9c9421471a6c4805dbf2356f7c181a29c1879239abab1ea2cc8f38b40/sniffio-1.3.1-py3-none-any.whl", upload-time = 2024-02-25T23:20:01Z, size = 10235, hashes = { sha256 = "2f6da418d1f1e0fddd844478f41680e794e6051915791a034ff65e5f100525a2" } }]
    "#)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview")
        .arg("-r")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    Ok(())
}

/// Test that we show an error instead of panicking for conflicting arguments in different levels,
/// which are not caught by clap.
#[test]
fn conflicting_flags_clap_bug() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.command()
        .arg("pip")
        .arg("--offline")
        .arg("install")
        .arg("--no-offline")
        .arg("tqdm"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `--offline` and `--no-offline` cannot be used together. Boolean flags on different levels are currently not supported (https://github.com/clap-rs/clap/issues/6049)
    "
    );
}

/// Test that conflicting global arguments retain their color styling.
#[test]
fn conflicting_flags_clap_bug_color() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let output = context
        .command()
        .arg("pip")
        .arg("--offline")
        .arg("install")
        .arg("--no-offline")
        .arg("tqdm")
        .arg("--color")
        .arg("always")
        .output()?;

    assert_eq!(output.status.code(), Some(2));
    insta::assert_snapshot!(format!("{:?}", String::from_utf8_lossy(&output.stderr)), @r#""\u{1b}[1m\u{1b}[31merror\u{1b}[39m\u{1b}[0m\u{1b}[1m:\u{1b}[0m `\u{1b}[32m--offline\u{1b}[39m` and `\u{1b}[32m--no-offline\u{1b}[39m` cannot be used together. Boolean flags on different levels are currently not supported (https://github.com/clap-rs/clap/issues/6049)\n""#);

    Ok(())
}

/// Test that `--offline` and `--refresh` conflict.
#[test]
fn offline_refresh_conflict() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--offline")
        .arg("--refresh"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: the argument `--offline` cannot be used with `--refresh`
    "
    );
}

/// Test that conflicting arguments do not emit an internal error chain or backtrace.
#[test]
fn offline_refresh_conflict_verbose() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--offline")
        .arg("--refresh")
        .arg("--verbose")
        .env(EnvVars::RUST_LOG, "uv=trace")
        .env(EnvVars::RUST_BACKTRACE, "1"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    DEBUG Searching for user configuration in: [UV_USER_CONFIG_DIR]/uv.toml
    DEBUG uv [VERSION] ([COMMIT] DATE)
    error: the argument `--offline` cannot be used with `--refresh`
    ");
}

/// Test that conflicting arguments remain visible with `-qq`.
#[test]
fn offline_refresh_conflict_silent() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("tqdm")
        .arg("--offline")
        .arg("--refresh")
        .arg("-qq"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: the argument `--offline` cannot be used with `--refresh`
    ");
}

/// Test that shebang arguments are stripped when installing scripts
#[test]
#[cfg(unix)]
fn strip_shebang_arguments() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let project_dir = context.temp_dir.child("shebang_test");
    project_dir.create_dir_all()?;

    // Create a package with scripts that have shebang arguments.
    let pyproject_toml = project_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "shebang-test"
        version = "0.1.0"

        [build-system]
        requires = ["setuptools>=61.0"]
        build-backend = "setuptools.build_meta"

        [tool.setuptools]
        packages = ["shebang_test"]

        [tool.setuptools.data-files]
        "scripts" = ["scripts/custom_script", "scripts/custom_gui_script"]
    "#})?;

    // Create the package directory.
    let package_dir = project_dir.child("shebang_test");
    package_dir.create_dir_all()?;

    // Create an `__init__.py` file in the package directory.
    let init_file = package_dir.child("__init__.py");
    init_file.touch()?;

    // Create scripts directory with scripts that have shebangs with arguments
    let scripts_dir = project_dir.child("scripts");
    scripts_dir.create_dir_all()?;

    let script_with_args = scripts_dir.child("custom_script");
    script_with_args.write_str(indoc! {r#"
        #!python -E -s
        # This is a test script with shebang arguments
        import sys
        print(f"Hello from {sys.executable}")
        print(f"Arguments: {sys.argv}")
    "#})?;

    let gui_script_with_args = scripts_dir.child("custom_gui_script");
    gui_script_with_args.write_str(indoc! {r#"
        #!pythonw -E
        # This is a test GUI script with shebang arguments
        import sys
        print(f"Hello from GUI script: {sys.executable}")
    "#})?;

    // Create a `setup.py` that explicitly handles scripts.
    let setup_py = project_dir.child("setup.py");
    setup_py.write_str(indoc! {r"
        from setuptools import setup
        setup(scripts=['scripts/custom_script', 'scripts/custom_gui_script'])
    "})?;

    // Install the package.
    uv_snapshot!(context.filters(), context.pip_install().arg(project_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + shebang-test==0.1.0 (from file://[TEMP_DIR]/shebang_test)
    ");

    // Check the installed scripts have their shebangs stripped of arguments.
    let custom_script_path = venv_bin_path(&context.venv).join("custom_script");
    let script_content = context.read(&custom_script_path);

    insta::with_settings!({filters => context.filters()
    }, {
        insta::assert_snapshot!(script_content, @r#"
        #![VENV]/bin/python
        # This is a test script with shebang arguments
        import sys
        print(f"Hello from {sys.executable}")
        print(f"Arguments: {sys.argv}")
        "#);
    });

    let custom_gui_script_path = venv_bin_path(&context.venv).join("custom_gui_script");
    let gui_script_content = context.read(&custom_gui_script_path);

    insta::with_settings!({filters => context.filters()
    }, {
        insta::assert_snapshot!(gui_script_content, @r#"
        #![VENV]/bin/python
        # This is a test GUI script with shebang arguments
        import sys
        print(f"Hello from GUI script: {sys.executable}")
        "#);
    });

    Ok(())
}

#[test]
fn install_python_preference() {
    let context =
        uv_test::test_context_with_versions!(&["3.12", "3.11"]).with_versions_as_managed(&["3.12"]);

    // Create a managed interpreter environment
    uv_snapshot!(context.filters(), context.venv(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X]
    Creating virtual environment at: .venv
    Activate with: source .venv/[BIN]/activate
    ");

    // Install a package, requesting managed Python
    uv_snapshot!(context.filters(), context.pip_install().arg("anyio").arg("--managed-python"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    ");

    // Install a package, requesting unmanaged Python
    // This is allowed, because the virtual environment already exists
    uv_snapshot!(context.filters(), context.pip_install().arg("anyio").arg("--no-managed-python"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");

    // This also works with `VIRTUAL_ENV` unset
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio").arg("--no-managed-python").env_remove(EnvVars::VIRTUAL_ENV), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    ");
}

#[test]
fn config_settings_package() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(&format!(
        "-e {}",
        context
            .workspace_root
            .join("test/packages/setuptools_editable")
            .display()
    ))?;

    // Install the editable package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==2.0.0
     + setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    "
    );

    // When installed without `editable_mode=compat`, the `finder.py` file should be present.
    let finder = context
        .site_packages()
        .join("__editable___setuptools_editable_0_1_0_finder.py");
    assert!(finder.exists());

    // Uninstall the package.
    uv_snapshot!(context.filters(), context.pip_uninstall()
        .arg("setuptools-editable"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    ");

    // Install the editable package with `editable_mode=compat`, scoped to the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--config-settings-package")
        .arg("setuptools-editable:editable_mode=compat"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    "
    );

    // When installed with `editable_mode=compat`, the `finder.py` file should _not_ be present.
    let finder = context
        .site_packages()
        .join("__editable___setuptools_editable_0_1_0_finder.py");
    assert!(!finder.exists());

    // Uninstall the package.
    uv_snapshot!(context.filters(), context.pip_uninstall()
        .arg("setuptools-editable"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    ");

    // Install the editable package with `editable_mode=compat`, by scoped to a different package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--config-settings-package")
        .arg("setuptools:editable_mode=compat")
        , @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Installed 1 package in [TIME]
     + setuptools-editable==0.1.0 (from file://[WORKSPACE]/test/packages/setuptools_editable)
    "
    );

    // When installed without `editable_mode=compat`, the `finder.py` file should be present.
    let finder = context
        .site_packages()
        .join("__editable___setuptools_editable_0_1_0_finder.py");
    assert!(finder.exists());

    Ok(())
}

/// The central directory overstates the compressed size of the first `RECORD` entry,
/// so uv rejects the wheel before it reaches the NUL in the second `RECORD` entry's Unicode Path.
#[test]
fn reject_overstated_central_directory_compressed_size() {
    let context = uv_test::test_context!("3.12")
        .with_exclude_newer("2025-10-07T00:00:00Z")
        .with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("cbwheeldiff2==0.0.1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `cbwheeldiff2==0.0.1`
      cause: Failed to extract archive: cbwheeldiff2-0.0.1-py2.py3-none-any.whl
      cause: ZIP file uses conflicting compressed sizes (got 226, expected 296 from the central-directory record) for: cbwheeldiff2-0.0.1.dist-info/RECORD (387)
    "
    );
}

/// Reject a NUL in the central directory's Unicode Path even when the local filename is valid.
#[test]
fn reject_invalid_archive_member_names() {
    let context = uv_test::test_context!("3.12");
    let filename = "ok-1.0.0-py3-none-any.whl";
    context
        .python_command()
        .arg("-c")
        .arg(indoc! {r#"
            import struct
            import sys
            import zipfile
            import zlib

            with zipfile.ZipFile(sys.argv[1]) as source, zipfile.ZipFile(sys.argv[2], "w") as wheel:
                for entry in source.infolist():
                    wheel.writestr(entry, source.read(entry))

                # The local headers have been written. The central directory is written on close.
                record = wheel.getinfo("ok-1.0.0.dist-info/RECORD")
                name = record.filename.encode()
                unicode_path = struct.pack("<BI", 1, zlib.crc32(name)) + name + b"\0"
                record.extra = struct.pack("<HH", 0x7075, len(unicode_path)) + unicode_path
        "#})
        .arg(context.workspace_root.join("test/links").join(filename))
        .arg(context.temp_dir.join(filename))
        .assert()
        .success();
    let server = FindLinksServer::new(context.temp_dir.path());

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-index")
        .arg("--find-links")
        .arg(server.url())
        .arg("ok==1.0.0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `ok==1.0.0`
      cause: Failed to extract archive: ok-1.0.0-py3-none-any.whl
      cause: Archive contains unacceptable filename: ok-1.0.0.dist-info/RECORD�
    "
    );
}

#[test]
fn reject_invalid_streaming_zip() {
    let context = uv_test::test_context!("3.12")
        .with_exclude_newer("2025-07-10T00:00:00Z")
        .with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("cbwheelstreamtest==0.0.1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `cbwheelstreamtest==0.0.1`
      cause: Failed to extract archive: cbwheelstreamtest-0.0.1-py2.py3-none-any.whl
      cause: ZIP file contains multiple entries for the same output path: cbwheelstreamtest/__init__.py
    "
    );
}

#[test]
fn reject_invalid_double_zip() {
    let context = uv_test::test_context!("3.12")
        .with_exclude_newer("2025-07-10T00:00:00Z")
        .with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("cbwheelziptest==0.0.2"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    error: Failed to download `cbwheelziptest==0.0.2`
      cause: Failed to extract archive: cbwheelziptest-0.0.2-py2.py3-none-any.whl
      cause: ZIP file contains trailing contents after the end-of-central-directory record
    "
    );
}

#[test]
fn reject_invalid_central_directory_offset() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip1/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip1/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to extract archive: attrs-25.3.0-py3-none-any.whl
      cause: Invalid zip file structure
      cause: the central directory size (0x8d3) did not match the observed byte span (0x911)
    "
    );
}

#[test]
fn reject_invalid_crc32_mismatch() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip2/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip2/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to extract archive: attrs-25.3.0-py3-none-any.whl
      cause: Bad uncompressed size (got 0000001b, expected 0000000c) for file: sitecustomize.py
    "
    );
}

#[test]
fn reject_invalid_crc32_non_data_descriptor() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip3/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip3/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to extract archive: attrs-25.3.0-py3-none-any.whl
      cause: Bad uncompressed size (got 0000001b, expected 0000000c) for file: sitecustomize.py
    "
    );
}

#[test]
fn reject_invalid_duplicate_extra_field() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip4/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip4/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to unzip wheel: attrs-25.3.0-py3-none-any.whl
      cause: an extra field with id 0x7075 was duplicated in the header
    "
    );
}

#[test]
fn reject_invalid_short_usize() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip5/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip5/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to extract archive: attrs-25.3.0-py3-none-any.whl
      cause: Bad CRC (got 5100f20e, expected de0ffd6e) for file: attr/_make.py
    "
    );
}

#[test]
fn reject_invalid_chained_extra_field() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip6/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip6/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to unzip wheel: attrs-25.3.0-py3-none-any.whl
      cause: an extra field with id 0x7075 was duplicated in the header
    "
    );
}

#[test]
fn reject_invalid_short_usize_zip64() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip7/attrs-25.3.0-py3-none-any.whl"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `attrs @ https://pub-c6f28d316acd406eae43501e51ad30fa.r2.dev/zip7/attrs-25.3.0-py3-none-any.whl`
      cause: Failed to unzip wheel: attrs-25.3.0-py3-none-any.whl
      cause: zip64 extended information field was too long: expected 16 bytes, but 0 bytes were provided
    "
    );
}

/// Regression test for: <https://github.com/astral-sh/uv/issues/16068>
#[test]
fn already_installed_url_dependency_no_sources() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    context
        .temp_dir
        .child("foo")
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "foo"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    context
        .temp_dir
        .child("foo")
        .child("src")
        .child("foo")
        .child("__init__.py")
        .touch()?;

    context
        .temp_dir
        .child("bar")
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "bar"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["foo"]

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
    "#})?;
    context
        .temp_dir
        .child("bar")
        .child("src")
        .child("bar")
        .child("__init__.py")
        .touch()?;

    // Install `foo`.
    uv_snapshot!(context.filters(), context.pip_install().arg("./foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo)
     + iniconfig==2.0.0
    ");

    // Install `bar` with `--no-sources`.
    uv_snapshot!(context.filters(), context.pip_install().arg("./bar").arg("--no-sources"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + bar==0.1.0 (from file://[TEMP_DIR]/bar)
    ");

    Ok(())
}

/// Test that build dependencies respect locked versions from the resolution.
#[test]
fn pip_install_build_dependencies_respect_locked_versions() -> Result<()> {
    let server =
        PackseServer::new("prereleases/package-prerelease-specified-only-final-available.toml");
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    // Write a test package that arbitrarily requires `a` at build time
    let child = context.temp_dir.child("child");
    child.create_dir_all()?;
    let child_pyproject_toml = child.child("pyproject.toml");
    child_pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "child"
        version = "0.1.0"
        requires-python = ">=3.9"

        [build-system]
        requires = ["hatchling", "a"]
        backend-path = ["."]
        build-backend = "build_backend"
    "#})?;

    // Create a build backend that checks for a specific version of a
    let build_backend = child.child("build_backend.py");
    build_backend.write_str(indoc! {r#"
        import os
        import sys
        from hatchling.build import *

        expected_version = os.environ.get("EXPECTED_A_VERSION", "")
        if not expected_version:
            print("`EXPECTED_A_VERSION` not set", file=sys.stderr)
            sys.exit(1)

        try:
            import a
        except ModuleNotFoundError:
            print("Missing `a` module", file=sys.stderr)
            sys.exit(1)

        from importlib.metadata import version
        a_version = version("a")

        if not a_version.startswith(expected_version):
            print(f"Expected `a` version {expected_version} but got {a_version}", file=sys.stderr)
            sys.exit(1)

        print(f"Found expected `a` version {a_version}", file=sys.stderr)
    "#})?;
    child.child("src/child/__init__.py").touch()?;

    // Create a project that will resolve to a non-latest version of `a`
    let parent = &context.temp_dir;
    let pyproject_toml = parent.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "parent"
        version = "0.1.0"
        requires-python = ">=3.9"
        dependencies = ["a<0.3"]

        [build-system]
        requires = ["hatchling"]
        build-backend = "hatchling.build"
    "#})?;
    context
        .temp_dir
        .child("src")
        .child("parent")
        .child("__init__.py")
        .touch()?;

    // Now add the child dependency.
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "parent"
        version = "0.1.0"
        requires-python = ">=3.9"
        dependencies = ["a<0.3", "child"]

        [tool.uv.sources]
        child = { path = "child" }
    "#})?;

    // Ensure our build backend is checking the version correctly
    uv_snapshot!(context.filters(), context.pip_install().arg("--index-url").arg(server.index_url()).arg(".").env("EXPECTED_A_VERSION", "0.1"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    error: Failed to build `child @ file://[TEMP_DIR]/child`
      cause: The build backend returned an error
      cause: Call to `build_backend.get_requires_for_build_wheel` failed (exit status: 1)

             [stderr]
             Expected `a` version 0.1 but got 0.3.0

    hint: `child` was included because `parent` (v0.1.0) depends on `child`
    hint: Build failures usually indicate a problem with the package or the build environment
    ");

    // Now constrain the `a` build dependency to match the runtime
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "parent"
        version = "0.1.0"
        requires-python = ">=3.9"
        dependencies = ["a<0.3", "child"]

        [tool.uv.sources]
        child = { path = "child" }

        [tool.uv.extra-build-dependencies]
        child = [{ requirement = "a", match-runtime = true }]
    "#})?;

    // The child should be built with a 0.2.
    uv_snapshot!(context.filters(), context.pip_install().arg("--index-url").arg(server.index_url()).arg(".").env("EXPECTED_A_VERSION", "0.2"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + a==0.2.0
     + child==0.1.0 (from file://[TEMP_DIR]/child)
     + parent==0.1.0 (from file://[TEMP_DIR]/)
    ");

    // Change the constraints on a.
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "parent"
        version = "0.1.0"
        requires-python = ">=3.9"
        dependencies = ["a<0.2", "child"]

        [tool.uv.sources]
        child = { path = "child" }

        [tool.uv.extra-build-dependencies]
        child = [{ requirement = "a", match-runtime = true }]
    "#})?;

    // The child should be rebuilt with a 0.1, without `--reinstall`.
    uv_snapshot!(context.filters(), context.pip_install().arg("--index-url").arg(server.index_url()).arg(".")
        .arg("--reinstall-package").arg("child").env("EXPECTED_A_VERSION", "0.2"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    error: Failed to build `child @ file://[TEMP_DIR]/child`
      cause: The build backend returned an error
      cause: Call to `build_backend.get_requires_for_build_wheel` failed (exit status: 1)

             [stderr]
             Expected `a` version 0.2 but got 0.1.0

    hint: `child` was included because `parent` (v0.1.0) depends on `child`
    hint: Build failures usually indicate a problem with the package or the build environment
    ");

    uv_snapshot!(context.filters(), context.pip_install().arg("--index-url").arg(server.index_url()).arg(".")
        .arg("--reinstall-package").arg("child").env("EXPECTED_A_VERSION", "0.1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Uninstalled [N] packages in [TIME]
    Installed [N] packages in [TIME]
     - a==0.2.0
     + a==0.1.0
     ~ child==0.1.0 (from file://[TEMP_DIR]/child)
     ~ parent==0.1.0 (from file://[TEMP_DIR]/)
    ");

    Ok(())
}

/// A wheel can provide the same path in multiple roots. Count it once per conflict.
#[test]
fn wheel_data_module_conflicts() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (filename, wheel) = WheelBuilder::new(&"foo".parse()?, &"0.1.0".parse()?)
        .files(&[
            ("single.py", ""),
            ("foo-0.1.0.data/purelib/single.py", "x = 1"),
            ("shared/internal.py", ""),
            ("foo-0.1.0.data/purelib/shared/internal.py", "x = 1"),
            ("shared/public.py", ""),
            ("foo-0.1.0.data/purelib/shared/public.py", "x = 1"),
        ])
        .build();
    let foo = context.temp_dir.join(filename);
    fs::write(&foo, wheel)?;
    let (filename, wheel) = WheelBuilder::new(&"bar".parse()?, &"0.1.0".parse()?)
        .files(&[("bar-0.1.0.data/purelib/shared/public.py", "x = 100")])
        .build();
    let bar = context.temp_dir.join(filename);
    fs::write(&bar, wheel)?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview-features")
        .arg("detect-module-conflicts")
        .arg(&foo)
        .arg(&bar), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    warning: The file `shared/public.py` is provided by more than one package, which causes an install race condition and can result in a broken module. Packages containing the file:
    - bar (bar-0.1.0-py3-none-any.whl)
    - foo (foo-0.1.0-py3-none-any.whl)
    Installed 2 packages in [TIME]
     + bar==0.1.0 (from file://[TEMP_DIR]/bar-0.1.0-py3-none-any.whl)
     + foo==0.1.0 (from file://[TEMP_DIR]/foo-0.1.0-py3-none-any.whl)
    ");

    assert_eq!(
        context.read(context.site_packages().join("single.py")),
        "x = 1"
    );

    Ok(())
}

/// Check that we warn for overlapping packages but not for correctly overlapping namespace
/// packages.
#[test]
fn overlapping_packages_warning() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let built_by_uv = context.workspace_root.join("test/packages/built-by-uv");

    // Overlaps with `built-by-uv`
    let also_build_by_uv = context.temp_dir.child("also-built-by-uv");
    also_build_by_uv.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "also-built-by-uv"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = "built_by_uv"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    also_build_by_uv
        .child("src")
        .child("built_by_uv")
        .child("__init__.py")
        .touch()?;

    // Check that overlapping packages don't show a warning by default
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg(&built_by_uv)
        .arg(also_build_by_uv.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + also-built-by-uv==0.1.0 (from file://[TEMP_DIR]/also-built-by-uv)
     + built-by-uv==0.1.0 (from file://[WORKSPACE]/test/packages/built-by-uv)
    "
    );

    // Clean up for the next test
    context.venv().arg("--clear").assert().success();

    // Check that overlapping packages show a warning when preview feature is enabled
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg("--preview-features")
        .arg("detect-module-conflicts")
        .arg(&built_by_uv)
        .arg(also_build_by_uv.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    warning: The file `built_by_uv/__init__.py` is provided by more than one package, which causes an install race condition and can result in a broken module. Packages containing the file:
    - also-built-by-uv (also_built_by_uv-0.1.0-py3-none-any.whl)
    - built-by-uv (built_by_uv-0.1.0-py3-none-any.whl)
    Installed 2 packages in [TIME]
     + also-built-by-uv==0.1.0 (from file://[TEMP_DIR]/also-built-by-uv)
     + built-by-uv==0.1.0 (from file://[WORKSPACE]/test/packages/built-by-uv)
    "
    );

    // Check that correctly overlapping namespace packages don't show a warning
    uv_snapshot!(context.pip_install()
        .arg("--no-deps")
        .arg("poetry")
        .arg("poetry-core"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + poetry==1.8.2
     + poetry-core==1.9.0
    "
    );

    // Check that we can uninstall even if the venv is bogus.
    uv_snapshot!(context.filters(), context.pip_uninstall()
        .arg("built_by_uv"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - built-by-uv==0.1.0 (from file://[WORKSPACE]/test/packages/built-by-uv)
    "
    );
    uv_snapshot!(context.filters(), context.pip_uninstall()
        .arg("also_built_by_uv"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Uninstalled 1 package in [TIME]
     - also-built-by-uv==0.1.0 (from file://[TEMP_DIR]/also-built-by-uv)
    "
    );

    // Check that installing one of the packages on their own doesn't warn.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg(built_by_uv), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + built-by-uv==0.1.0 (from file://[WORKSPACE]/test/packages/built-by-uv)
    "
    );
    // Currently, we don't warn if we install them one wheel at a time.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--no-deps")
        .arg(also_build_by_uv.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + also-built-by-uv==0.1.0 (from file://[TEMP_DIR]/also-built-by-uv)
    "
    );

    Ok(())
}

/// Don't warn for improperly built namespace packages with overlapping empty `__init__.py`.
#[test]
fn overlapping_empty_init_py() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let gpu_a = context.temp_dir.child("gpu-a");
    gpu_a.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "gpu-a"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = "gpu"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    gpu_a
        .child("src")
        .child("gpu")
        .child("__init__.py")
        .touch()?;

    gpu_a
        .child("src")
        .child("gpu")
        .child("a")
        .child("__init__.py")
        .write_str("print('a')")?;

    let gpu_b = context.temp_dir.child("gpu-b");
    gpu_b.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "gpu-b"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = "gpu"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    gpu_b
        .child("src")
        .child("gpu")
        .child("__init__.py")
        .touch()?;

    gpu_b
        .child("src")
        .child("gpu")
        .child("b")
        .child("__init__.py")
        .write_str("print('b')")?;

    // Check that overlapping packages don't show a warning by default
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview-features")
        .arg("detect-module-conflicts")
        .arg("./gpu-a")
        .arg("./gpu-b"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + gpu-a==0.1.0 (from file://[TEMP_DIR]/gpu-a)
     + gpu-b==0.1.0 (from file://[TEMP_DIR]/gpu-b)
    "
    );

    Ok(())
}

/// Warn for conflicting files even nested in namespace packages.
#[test]
fn overlapping_nested_files() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let gpu_a = context.temp_dir.child("gpu-a");
    gpu_a.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "gpu-a"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = "gpu"
        namespace = true

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    gpu_a
        .child("src")
        .child("gpu")
        .child("accelerator")
        .child("matrix")
        .child("product.py")
        .write_str("print('Hi!')")?;
    // This file collides too, but we always show the first file.
    gpu_a
        .child("src")
        .child("gpu")
        .child("bccelerator")
        .child("sum.py")
        .write_str("print('Hi!')")?;

    let gpu_b = context.temp_dir.child("gpu-b");
    gpu_b.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "gpu-b"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = "gpu"
        namespace = true

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    gpu_b
        .child("src")
        .child("gpu")
        .child("accelerator")
        .child("matrix")
        .child("product.py")
        .write_str("print('Hello world')")?;
    // This file collides too, but we always show the first file.
    gpu_b
        .child("src")
        .child("gpu")
        .child("bccelerator")
        .child("sum.py")
        .write_str("print('Hi!')")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview-features")
        .arg("detect-module-conflicts")
        .arg("./gpu-a")
        .arg("./gpu-b"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    warning: The file `gpu/accelerator/matrix/product.py` is provided by more than one package, which causes an install race condition and can result in a broken module. Packages containing the file:
    - gpu-a (gpu_a-0.1.0-py3-none-any.whl)
    - gpu-b (gpu_b-0.1.0-py3-none-any.whl)
    Installed 2 packages in [TIME]
     + gpu-a==0.1.0 (from file://[TEMP_DIR]/gpu-a)
     + gpu-b==0.1.0 (from file://[TEMP_DIR]/gpu-b)
    "
    );

    Ok(())
}

/// Warn for conflicting files directly in site-packages without a folder containing them.
///
/// There are some packages which are just a Python file or just a shared library, not contained
/// in a module directory.
#[test]
fn overlapping_file_without_enclosing_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let gpu_a = context.temp_dir.child("gpu-a");
    gpu_a.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "gpu-a"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = ""
        namespace = true

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    gpu_a
        .child("src")
        .child("gpu.abi3.so")
        .write_str("ELF file contents")?;

    let gpu_b = context.temp_dir.child("gpu-b");
    gpu_b.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "gpu-b"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv.build-backend]
        module-name = ""
        namespace = true

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;
    gpu_b
        .child("src")
        .child("gpu.abi3.so")
        .write_str("DT_NEEDED libblas.so")?;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--preview-features")
        .arg("detect-module-conflicts")
        .arg("./gpu-a")
        .arg("./gpu-b"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    warning: The file `gpu.abi3.so` is provided by more than one package, which causes an install race condition and can result in a broken module. Packages containing the file:
    - gpu-a (gpu_a-0.1.0-py3-none-any.whl)
    - gpu-b (gpu_b-0.1.0-py3-none-any.whl)
    Installed 2 packages in [TIME]
     + gpu-a==0.1.0 (from file://[TEMP_DIR]/gpu-a)
     + gpu-b==0.1.0 (from file://[TEMP_DIR]/gpu-b)
    "
    );

    Ok(())
}

/// See: <https://github.com/astral-sh/uv/issues/15386>
#[test]
fn transitive_dependency_config_settings_invalidation() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a local package named `idna`.
    context
        .temp_dir
        .child("idna")
        .child("pyproject.toml")
        .write_str(indoc! {
            r#"
        [project]
        name = "idna"
        version = "3.6"

        [build-system]
        requires = ["hatchling"]
        build-backend = "hatchling.build"
        "#
        })?;
    context
        .temp_dir
        .child("idna")
        .child("src")
        .child("idna")
        .child("__init__.py")
        .touch()?;

    // Install the local `idna` package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg(context.temp_dir.child("idna").path()),  @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + idna==3.6 (from file://[TEMP_DIR]/idna)
    "
    );

    // Install a package that depends on `idna`, with a `--config-settings` value.
    //
    // This "should" rebuild `idna`, but for now, we reuse the "stale" distribution. Prior to
    // https://github.com/astral-sh/uv/pull/15389, this would panic.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--config-settings=foo=bar"),  @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + anyio==4.3.0
     + sniffio==1.3.1
    "
    );

    Ok(())
}

#[test]
fn switch_platform() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("cffi; platform_machine == 'AMD64'")
        .arg("--python-platform")
        .arg("windows"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + cffi==1.16.0
     + pycparser==2.21
    "
    );

    uv_snapshot!(context.pip_check().arg("--python-platform").arg("windows"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 2 packages in [TIME]
    All installed packages are compatible
    "
    );

    uv_snapshot!(context.pip_check().arg("--python-platform").arg("linux"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Checked 2 packages in [TIME]
    Found 1 incompatibility
    The package `cffi` was built for a different platform
    "
    );

    uv_snapshot!(context.pip_install()
        .arg("cffi")
        .arg("--python-platform")
        .arg("linux"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ cffi==1.16.0
    "
    );
}

/// `uv pip install --no-sources` should allow non-registry installations, for compatibility with `pip install`.
///
/// See: <https://github.com/astral-sh/uv/issues/15190>
#[test]
fn pip_install_no_sources_editable_to_registry_switch() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a simple local package.
    let local_pkg = context.temp_dir.child("local_pkg");
    local_pkg.create_dir_all()?;

    local_pkg.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "iniconfig"
        version = "2.0.0"
        description = "Local test package"
        requires-python = ">=3.7"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#,
    )?;

    local_pkg.child("src").child("iniconfig").create_dir_all()?;
    local_pkg
        .child("src")
        .child("iniconfig")
        .child("__init__.py")
        .write_str("__version__ = '2.0.0'")?;

    // Step 1: Install as editable first.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--editable")
        .arg("./local_pkg"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0 (from file://[TEMP_DIR]/local_pkg)
    "
    );

    // Step 2: Use `--no-sources`; we should retain the package.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("iniconfig")
        .arg("--no-sources"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checked 1 package in [TIME]
    "
    );

    Ok(())
}

// TODO(zb): On Windows, this test shows the minor version symlink path instead of the
// actual installation path. The `report_target_environment` fix only handles the "Using Python"
// message but not the "externally managed" error path which uses `env.root()` directly.
#[cfg(all(feature = "test-python-managed", not(windows)))]
#[test]
fn install_with_system_interpreter() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_managed_python_dirs()
        .with_filtered_python_keys()
        .with_filtered_latest_python_versions();

    // We use a managed Python version here to ensure consistent output across systems
    context.python_install().arg("3.12").assert().success();

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--system")
        .arg("anyio"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Using Python 3.12.[LATEST] environment at: managed/cpython-3.12.[LATEST]-[PLATFORM]
    error: The interpreter at `managed/cpython-3.12.[LATEST]-[PLATFORM]` is externally managed, and indicates the following:

             This Python installation is managed by uv and should not be modified.

    hint: Virtual environments were not considered due to the `--system` flag
    "
    );
}

/// Test that a missing Python version is not installed when not using `--target` or `--prefix`.
#[cfg(feature = "test-python-managed")]
#[test]
fn install_missing_python_no_target() {
    // Create a context that only has Python 3.11 available.
    let context = uv_test::test_context!("3.11").with_managed_python_dirs();

    // Request Python 3.12; which should fail
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python").arg("3.12")
        .arg("anyio"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No virtual environment found for Python 3.12

    hint: Run `uv venv` to create an environment, or pass `--system` to install into a non-virtual environment
    "
    );
}

// If there are no python interpreters available, `uv pip install` into a target should install one.
#[cfg(feature = "test-python-managed")]
#[test]
fn install_missing_python_with_target() {
    // Create a context with no installed python interpreters.
    let context = uv_test::test_context_with_versions!(&[])
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    let target_dir = context.temp_dir.child("target-dir");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--target").arg(target_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.15.[LATEST]
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );
}

#[cfg(feature = "test-python-managed")]
#[test]
fn install_missing_python_version_with_target() {
    // Create a context that only has Python 3.11 available.
    let context = uv_test::test_context!("3.11")
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    let target_dir = context.temp_dir.child("target-dir");

    // Request Python 3.12 which is not installed in this context.
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--python").arg("3.12")
        .arg("--target").arg(target_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[LATEST]
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==4.3.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );
}

/// Use a wheel that is only compatible with Python 3.13 with Python 3.12 or Python 3.13 to simulate
/// a wheel build for the wrong platform in a cross-install scenario. Ensure that we catch this case
/// and error accordingly. Additionally, we ensure that for a build dependency, which builds and
/// runs on the host, not the target, we accept wheel platforms for the host.
#[test]
fn build_backend_wrong_wheel_platform() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.13"])
        .with_filter((r" on [^ ]+ [^ ]+\.", " on [ARCH] [OS]."))
        .with_filter((r" on [^ ]+ [^ ]+$", " on [ARCH] [OS]"));

    let py313 = context.temp_dir.child("child");
    py313.create_dir_all()?;
    let py313_pyproject_toml = py313.child("pyproject.toml");
    py313_pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "py313"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["hatchling"]
        backend-path = ["."]
        build-backend = "build_backend"
    "#})?;

    let build_backend = py313.child("build_backend.py");
    build_backend.write_str(indoc! {r#"
        import os

        from hatchling.build import *
        from hatchling.build import build_wheel as build_wheel_original


        def build_wheel(
            wheel_directory: str,
            config_settings: "Mapping[Any, Any] | None" = None,
            metadata_directory: "str | None" = None,
        ) -> str:
            filename = build_wheel_original(
                wheel_directory, config_settings, metadata_directory
            )
            py313_wheel = "py313-0.1.0-py313-none-any.whl"
            os.rename(
                os.path.join(wheel_directory, filename),
                os.path.join(wheel_directory, py313_wheel),
            )
            return py313_wheel
    "#})?;
    py313.child("src/py313/__init__.py").touch()?;

    // Test the matrix of
    // (compatible host, incompatible host) x (compatible target, incompatible target)

    // A Python 3.13 host with a 3.13 implicit target works.
    context
        .venv()
        .arg("--clear")
        .arg("-p")
        .arg("3.13")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.pip_install().arg("./child"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + py313==0.1.0 (from file://[TEMP_DIR]/child)
    ");

    // A Python 3.13 host with a 3.12 explicit target fails.
    context
        .venv()
        .arg("--clear")
        .arg("-p")
        .arg("3.13")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.pip_install().arg("--python-version").arg("3.12").arg("./child"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `py313 @ file://[TEMP_DIR]/child`
      cause: The built wheel `py313-0.1.0-py313-none-any.whl` is not compatible with the target Python 3.12 on [ARCH] [OS]. Consider using `--no-build` to disable building wheels.
    ");

    // A python 3.12 host with a 3.13 explicit target works.
    context
        .venv()
        .arg("--clear")
        .arg("-p")
        .arg("3.13")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.pip_install().arg("--python-version").arg("3.13").arg("./child"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + py313==0.1.0 (from file://[TEMP_DIR]/child)
    ");

    // A Python 3.13 host with a 3.12 explicit target fails.
    context
        .venv()
        .arg("--clear")
        .arg("-p")
        .arg("3.13")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.pip_install().arg("--python-version").arg("3.12").arg("./child"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `py313 @ file://[TEMP_DIR]/child`
      cause: The built wheel `py313-0.1.0-py313-none-any.whl` is not compatible with the target Python 3.12 on [ARCH] [OS]. Consider using `--no-build` to disable building wheels.
    ");

    // Create a project that will resolve to a non-latest version of `anyio`
    let parent = &context.temp_dir;
    let pyproject_toml = parent.child("pyproject.toml");
    pyproject_toml.write_str(&formatdoc! {r#"
        [project]
        name = "parent"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["hatchling", "py313 @ file://{py313}"]
        build-backend = "hatchling.build"
        "#,
        py313 = py313.path().portable_display()
    })?;
    context
        .temp_dir
        .child("src")
        .child("parent")
        .child("__init__.py")
        .touch()?;

    // A build host of 3.13 works.
    context
        .venv()
        .arg("--clear")
        .arg("-p")
        .arg("3.13")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.pip_install().arg("--python-version").arg("3.12").arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + parent==0.1.0 (from file://[TEMP_DIR]/)
    ");

    // A build host of 3.12 fails.
    context
        .venv()
        .arg("--clear")
        .arg("-p")
        .arg("3.12")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.pip_install().arg("--python-version").arg("3.12").arg("."), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `parent @ file://[TEMP_DIR]/`
      cause: Failed to install requirements from `build-system.requires`
      cause: Failed to build `py313 @ file://[TEMP_DIR]/child`
      cause: The built wheel `py313-0.1.0-py313-none-any.whl` is not compatible with the current Python 3.12 on [ARCH] [OS]
    ");

    Ok(())
}

/// Test that `tool.uv.build-backend.data` files are installed for editable builds.
///
/// See <https://github.com/astral-sh/uv/issues/19258>.
#[test]
fn install_editable_uv_build_data() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv.build-backend.data]
        purelib = "purelib"
        platlib = "platlib"
        scripts = "scripts"
        headers = "headers"
        data = "data"
    "#})?;

    context.temp_dir.child("src/project/__init__.py").touch()?;
    context
        .temp_dir
        .child("purelib/project-data.txt")
        .write_str("project data")?;
    context
        .temp_dir
        .child("platlib/project-platform-data.txt")
        .write_str("project platform data")?;
    context
        .temp_dir
        .child("scripts/project-script")
        .write_str(indoc! {r#"
            #!python
            print("Hello from project script")
        "#})?;
    context
        .temp_dir
        .child("headers/project.h")
        .write_str("#include <stdio.h>")?;
    context
        .temp_dir
        .child("data/project-config.txt")
        .write_str("project config")?;
    uv_snapshot!(context.filters(), context.pip_install().arg("-e").arg("."), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + project==0.1.0 (from file://[TEMP_DIR]/)
    ");

    assert_snapshot!(
        context.read(context.site_packages().join("project-data.txt")),
        @"project data"
    );
    assert_snapshot!(
        context.read(context.site_packages().join("project-platform-data.txt")),
        @"project platform data"
    );

    let project_script = context.read(venv_bin_path(&context.venv).join("project-script"));
    let normalized_project_script = if let Some(index) = project_script.find('\n') {
        format!("#![PYTHON]{}", &project_script[index..])
    } else {
        project_script
    };
    assert_snapshot!(
        normalized_project_script,
        @r#"
        #![PYTHON]
        print("Hello from project script")
        "#
    );

    let record = context.read(
        context
            .site_packages()
            .join("project-0.1.0.dist-info")
            .join("RECORD"),
    );
    assert!(record.lines().any(|line| line.contains("/project-script")));
    assert!(record.lines().any(|line| line.contains("/project.h")));
    assert!(
        record
            .lines()
            .any(|line| line.contains("/project-config.txt"))
    );

    Ok(())
}

/// Test that RECORD entries use forward slashes on all platforms.
///
/// See <https://github.com/astral-sh/uv/issues/14446>.
#[test]
fn record_uses_forward_slashes() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    // Create a package with scripts via uv_build data directory.
    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"

        [tool.uv.build-backend.data]
        scripts = "scripts"
        headers = "headers"
    "#})?;

    let module_dir = context.temp_dir.child("src").child("project");
    module_dir.child("__init__.py").touch()?;

    // Create a script that uses the install_script path.
    let scripts_dir = context.temp_dir.child("scripts");
    scripts_dir.child("my_script").write_str(indoc! {r#"
        #!python
        print("Hello from script")
    "#})?;

    let scripts_dir = context.temp_dir.child("headers");
    scripts_dir.child("project.h").write_str(indoc! {r"
        #include <stdio.h>
    "})?;

    context.pip_install().arg(".").assert().success();

    // Read the RECORD file and check that all paths use forward slashes.
    let record_path = context
        .site_packages()
        .join("project-0.1.0.dist-info")
        .join("RECORD");

    let record = context.read(&record_path);
    let record_lines: Vec<_> = record
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert!(record_lines.iter().any(|line| line.contains("/my_script")));
    assert!(record_lines.iter().any(|line| line.contains("/project.h")));
    for line in record_lines {
        // Each RECORD line is: path,hash,size
        let path = line.split(',').next().unwrap();
        assert!(!path.contains('\\'), "{path}");
    }

    Ok(())
}

/// Test ABI compatibility checking on free-threaded Python.
///
/// Free-threaded Python has a different ABI, so wheels must be built specifically for it.
#[test]
fn abi_compatibility_on_freethreaded_python() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    // Install free-threaded Python 3.14
    context
        .python_install()
        .arg("--preview")
        .arg("3.14t")
        .assert()
        .success();

    // Create a virtual environment with the free-threaded Python
    context
        .venv()
        .arg("--python")
        .arg("3.14t")
        .assert()
        .success();

    // An abi3 wheel should fail with a helpful error
    let wheel_path = context
        .workspace_root
        .join("test/links/abi3_package-1.0.0-cp37-abi3-manylinux_2_17_x86_64.whl");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg(wheel_path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to determine installation plan
      cause: A path ([WORKSPACE]/test/links/abi3_package-1.0.0-cp37-abi3-manylinux_2_17_x86_64.whl) dependency is incompatible with the current platform

    hint: You're using free-threaded CPython 3.14 (`cp314t`), but the wheel was built for the stable ABI (`abi3`), which requires a GIL-enabled interpreter
    ");

    // A GIL-enabled wheel for the same Python version should also fail
    let wheel_path = context
        .workspace_root
        .join("test/links/cpython_package-1.0.0-cp314-cp314-manylinux_2_17_x86_64.whl");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg(wheel_path), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to determine installation plan
      cause: A path ([WORKSPACE]/test/links/cpython_package-1.0.0-cp314-cp314-manylinux_2_17_x86_64.whl) dependency is incompatible with the current platform

    hint: You're using free-threaded CPython 3.14 (`cp314t`), but the wheel was built for the CPython 3.14 ABI (`cp314`), which requires a GIL-enabled interpreter
    ");

    // A wheel with both cp314t (compatible) and abi3 (incompatible) should succeed
    let wheel_path = context
        .workspace_root
        .join("test/links/multi_abi_package-1.0.0-cp314-cp314t.abi3-manylinux_2_17_x86_64.whl");

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg(wheel_path), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + multi-abi-package==1.0.0 (from file://[WORKSPACE]/test/links/multi_abi_package-1.0.0-cp314-cp314t.abi3-manylinux_2_17_x86_64.whl)
    ");
}

fn build_debug_wheel(context: &TestContext) -> PathBuf {
    // Build a wheel with debug ABI tag (cp314d).
    let package_dir = context.temp_dir.child("cpython_debug_package");
    package_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = "cpython-debug-package"
            version = "1.0.0"

            [build-system]
            requires = ["hatchling"]
            build-backend = "hatchling.build"

            [tool.hatch.build.hooks.custom]
        "#})
        .unwrap();
    package_dir
        .child("hatch_build.py")
        .write_str(indoc! {r#"
        from hatchling.builders.hooks.plugin.interface import BuildHookInterface

        class CustomBuildHook(BuildHookInterface):
            def initialize(self, version, build_data):
                build_data["tag"] = "cp314-cp314d-manylinux_2_17_x86_64"
                build_data["pure_python"] = False
    "#})
        .unwrap();
    package_dir
        .child("src/cpython_debug_package/__init__.py")
        .write_str("# Test package")
        .unwrap();

    context
        .build()
        .arg("--wheel")
        .current_dir(&package_dir)
        .assert()
        .success();

    package_dir.join("dist/cpython_debug_package-1.0.0-cp314-cp314d-manylinux_2_17_x86_64.whl")
}

/// Since Python 3.8, a debug interpreter accepts both debug (`cp314d`) and non-debug (`cp314`)
/// wheels.
#[test]
#[cfg(feature = "test-python-managed")]
#[cfg(any(target_os = "macos", target_os = "linux"))] // PBS doesn't have debug builds for windows
fn abi_compatibility_on_debug_python() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    // Install debug CPython 3.14.
    context
        .python_install()
        .arg("--preview")
        .arg("3.14+debug")
        .assert()
        .success();

    // Create a virtual environment with the debug Python.
    context
        .venv()
        .arg("--python")
        .arg("3.14+debug")
        .assert()
        .success();

    // Check that non-debug wheels are supported.
    let non_debug_wheel = context
        .workspace_root
        .join("test/links/cpython_package-1.0.0-cp314-cp314-manylinux_2_17_x86_64.whl");
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg(non_debug_wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + cpython-package==1.0.0 (from file://[WORKSPACE]/test/links/cpython_package-1.0.0-cp314-cp314-manylinux_2_17_x86_64.whl)
    ");

    // Check that debug wheels are supported.
    let debug_wheel = build_debug_wheel(&context);
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg(debug_wheel), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + cpython-debug-package==1.0.0 (from file://[TEMP_DIR]/cpython_debug_package/dist/cpython_debug_package-1.0.0-cp314-cp314d-manylinux_2_17_x86_64.whl)
    ");
}

/// Non-debug CPython cannot install wheels tagged `cp314d` — matching pip's behavior where only
/// the debug interpreter adds the non-debug ABI as a fallback, not vice versa.
#[test]
fn abi_compatibility_on_nondebug_python_with_debug_wheel() {
    let context = uv_test::test_context!("3.14");

    // Check that debug wheels are rejected with a helpful error message.
    let debug_wheel = build_debug_wheel(&context);
    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--python-platform").arg("linux")
        .arg(debug_wheel), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to determine installation plan
      cause: A path (cpython_debug_package/dist/cpython_debug_package-1.0.0-cp314-cp314d-manylinux_2_17_x86_64.whl) dependency is incompatible with the current platform

    hint: The wheel is compatible with CPython 3.14 (`cp314d`), but you're using CPython 3.14 (`cp314`)
    ");
}

#[test]
fn fail_on_bz2_wheel() {
    let context = uv_test::test_context!("3.14").with_filtered_http_retries();
    let vendor = FindLinksServer::vendor();

    uv_snapshot!(
        context.filters(),
        context.pip_install()
            .arg(format!("futzed_bz2 @ {}/futzed_bz2-0.1.0-py3-none-any.whl", vendor.url())),
        @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `futzed-bz2 @ http://[LOCALHOST]/futzed_bz2-0.1.0-py3-none-any.whl`
      cause: Failed to read metadata: http://[LOCALHOST]/futzed_bz2-0.1.0-py3-none-any.whl
      cause: Archive contains a file with an unsupported compression method; files must be compressed with 'stored', 'DEFLATE', or 'zstd'
    "
    );
}

#[test]
fn fail_on_lzma_wheel() {
    let context = uv_test::test_context!("3.14").with_filtered_http_retries();
    let vendor = FindLinksServer::vendor();

    uv_snapshot!(
        context.filters(),
        context.pip_install()
            .arg(format!("futzed_lzma @ {}/futzed_lzma-0.1.0-py3-none-any.whl", vendor.url())),
        @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `futzed-lzma @ http://[LOCALHOST]/futzed_lzma-0.1.0-py3-none-any.whl`
      cause: Failed to read metadata: http://[LOCALHOST]/futzed_lzma-0.1.0-py3-none-any.whl
      cause: Archive contains a file with an unsupported compression method; files must be compressed with 'stored', 'DEFLATE', or 'zstd'
    "
    );
}

/// Install a package with the cache on a different filesystem than the venv.
/// This exercises the cross-device fallback path.
///
/// Requires `UV_INTERNAL__TEST_ALT_FS`.
#[test]
fn install_cross_device() -> anyhow::Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_alt_fs()? else {
        return Ok(());
    };

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    warning: Failed to hardlink files, falling back to a full copy. This may lead to degraded performance.
             If the cache and target directories are on different filesystems, hardlinking may not be supported.
      hint: If this is intentional, set `UV_LINK_MODE=copy` or use `--link-mode=copy` to suppress this warning
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Install a package across filesystems with `--link-mode copy`.
/// The warning should not appear since copy mode is explicitly requested.
///
/// Requires `UV_INTERNAL__TEST_ALT_FS`.
#[test]
fn install_cross_device_explicit_copy() -> anyhow::Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_alt_fs()? else {
        return Ok(());
    };

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("--link-mode")
        .arg("copy")
        .arg("iniconfig"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Install a package across filesystems with `--link-mode symlink`.
/// Symlinks work across devices so no fallback warning should appear.
///
/// Requires `UV_INTERNAL__TEST_ALT_FS`.
#[test]
#[cfg(unix)]
fn install_cross_device_symlink() -> anyhow::Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_alt_fs()? else {
        return Ok(());
    };

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("--link-mode")
        .arg("symlink")
        .arg("iniconfig"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Install a package with both cache and venv on a copy-on-write filesystem.
///
/// Requires `UV_INTERNAL__TEST_COW_FS`.
#[test]
fn install_copy_on_write_fs() -> anyhow::Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_cow_fs()? else {
        return Ok(());
    };
    let Some(context) = context.with_working_dir_on_cow_fs()? else {
        return Ok(());
    };
    context.venv().assert().success();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// Install a package with both cache and venv on a filesystem without copy-on-write support.
///
/// Requires `UV_INTERNAL__TEST_NOCOW_FS`.
#[test]
fn install_no_copy_on_write_fs() -> anyhow::Result<()> {
    let Some(context) = uv_test::test_context!("3.12").with_cache_on_nocow_fs()? else {
        return Ok(());
    };
    let Some(context) = context.with_working_dir_on_nocow_fs()? else {
        return Ok(());
    };
    context.venv().assert().success();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "
    );

    Ok(())
}

/// `--upgrade-group` is not supported in pip commands.
#[test]
fn upgrade_group_not_supported() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_install()
        .arg("anyio")
        .arg("--upgrade-group")
        .arg("dev"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `--upgrade-group` is not supported in `uv pip` commands
    ");
}

/// Check that a wheel's incorrect `RECORD` is repaired before installation.
#[test]
fn handle_record_mismatches() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filter((
            regex::escape(r"foo-0.1.0.dist-info/uv_cache.json,sha256=") + ".*",
            r"foo-0.1.0.dist-info/uv_cache.json,sha256=[SHA256],[SIZE]",
        ))
        .with_filter((
            regex::escape(r"foo-0.1.0.dist-info/WHEEL,sha256=") + ".*",
            r"foo-0.1.0.dist-info/WHEEL,sha256=[SHA256],[SIZE]",
        ));

    // Build a small wheel and unpack it for modification.
    context.init().arg("--lib").arg("foo").assert().success();
    context.build().arg("--wheel").arg("foo").assert().success();
    let built_wheel = context.temp_dir.join("foo/dist/foo-0.1.0-py3-none-any.whl");
    let unpacked = context.temp_dir.join("foo-unpacked");
    uv_extract::unzip(File::open(&built_wheel)?, &unpacked)?;

    // Snapshot the current (correct) RECORD.
    let record = unpacked.join("foo-0.1.0.dist-info/RECORD");
    let correct_record = context.read(&record);
    let correct_record = apply_filters(correct_record, context.filters());
    assert_snapshot!(correct_record, @"
    foo/__init__.py,sha256=jv2QBpHSNajIRNeADSmtqOWL9QcdUddyMK277kbp06o,49
    foo/py.typed,sha256=47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU,0
    foo-0.1.0.dist-info/WHEEL,sha256=[SHA256],[SIZE]
    foo-0.1.0.dist-info/METADATA,sha256=d-PGjuBKXweF5NgWUW5yDnAjBY0lg4uFZBqcnmGtNgY,147
    foo-0.1.0.dist-info/RECORD,,
    ");

    // Create a broken RECORD: Remove 2 files, and add a bogus one.
    fs_err::write(
        &record,
        indoc! {"
        foo/py.typed,sha256=47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU,0
        foo-0.1.0.dist-info/WHEEL,sha256=hbX8mDThv1n7VEIpQRy6c2yAFTw4iAQlEC53gDAhHSo,80
        foo-0.1.0.dist-info/RECORD,,
        ../../../../etc/passwd,,0
    "},
    )?;

    // Repack the wheel.
    let repacked_wheel = context.temp_dir.join("foo-0.1.0-py3-none-any.whl");
    let mut writer = ZipFileWriter::new(Vec::new());
    for entry in WalkDir::new(&unpacked) {
        let entry = entry?;
        let path = entry.path();
        let name = path.strip_prefix(&unpacked)?;
        if name.as_os_str().is_empty() {
            continue;
        }
        // Zip entries must use forward slashes, even on Windows.
        let mut name = PortablePath::from(name).to_string();
        if path.is_dir() {
            name.push('/');
            let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
            block_on(writer.write_entry_whole(entry, &[]))?;
        } else {
            // Mark only the original RECORD executable so we can check that healing clears it.
            let mode = if path == record { 0o755 } else { 0o644 };
            let entry =
                ZipEntryBuilder::new(name.into(), Compression::Stored).unix_permissions(mode);
            block_on(writer.write_entry_whole(entry, &context.read_bytes(path)))?;
        }
    }
    fs_err::write(&repacked_wheel, block_on(writer.close())?)?;

    // Healing changes the extracted tree, so the archive ID must reflect the repaired RECORD.
    let extracted = context.temp_dir.join("foo-extracted");
    let (hashed_files, unhealed_tree) =
        uv_extract::unzip_and_hash(File::open(&repacked_wheel)?, &extracted)?;
    let unhealed_digest = ArchiveDigest::new(unhealed_tree.hash(), &hashed_files);
    assert!(
        validate_and_heal_record(
            &extracted,
            hashed_files.iter().map(|file| (file.path(), file.size())),
            "foo",
        )?
        .is_some()
    );
    // The replacement RECORD is a new file, leaving no executables in this wheel.
    let healed_digest = ArchiveDigest::new(dirhash_path(&extracted)?, &[]);
    assert_ne!(unhealed_digest, healed_digest);

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("--find-links")
        .arg(context.temp_dir.as_ref())
        .arg("--offline")
        .args(["--link-mode", "hardlink"])
        .arg("foo"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + foo==0.1.0
    "
    );

    context
        .cache_bucket(CacheBucket::Archive)
        .child(unhealed_digest.as_str())
        .assert(predicate::path::missing());
    context
        .cache_bucket(CacheBucket::Archive)
        .child(healed_digest.as_str())
        .assert(predicate::path::exists());

    // Installation must not mutate the healed RECORD retained in the archive.
    let healed_record = extracted.join("foo-0.1.0.dist-info/RECORD");
    let cached_record = context
        .cache_bucket(CacheBucket::Archive)
        .join(healed_digest.as_str())
        .join("foo-0.1.0.dist-info/RECORD");
    assert_eq!(
        context.read_bytes(cached_record),
        context.read_bytes(healed_record)
    );

    // Read the healed RECORD.
    let installed_record = context.read(context.site_packages().join("foo-0.1.0.dist-info/RECORD"));
    let snapshot = apply_filters(installed_record, context.filters());

    // Ensure that all expected files are present.
    assert_snapshot!(&snapshot, @"
    foo-0.1.0.dist-info/INSTALLER,sha256=5hhM4Q4mYTT9z6QB6PGpUAW81PGNFrYrdXMj4oM_6ak,2
    foo-0.1.0.dist-info/METADATA,,147
    foo-0.1.0.dist-info/RECORD,,
    foo-0.1.0.dist-info/REQUESTED,sha256=47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU,0
    foo-0.1.0.dist-info/WHEEL,sha256=[SHA256],[SIZE]
    foo-0.1.0.dist-info/uv_cache.json,sha256=[SHA256],[SIZE]
    foo/__init__.py,,49
    foo/py.typed,sha256=47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU,0
    ");

    Ok(())
}

/// Compile installed packages without compiling the Python standard library.
#[test]
fn compile_bytecode_excludes_stdlib() -> Result<()> {
    fn count_python_sources(root: &Path) -> Result<usize> {
        let mut count = 0;
        for entry in WalkDir::new(root) {
            let entry = entry?;
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "py")
            {
                count += 1;
            }
        }
        Ok(count)
    }

    let context = uv_test::test_context!("3.12").with_filtered_compiled_file_count();

    let output = uv_snapshot!(context.filters(), context.pip_install()
        .arg("sniffio==1.3.1")
        .arg("--compile-bytecode"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
    Bytecode compiled [COUNT] files in [TIME]
     + sniffio==1.3.1
    ");

    let stderr = String::from_utf8(output.stderr)?;
    let compiled = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Bytecode compiled "))
        .and_then(|line| line.split_whitespace().next())
        .context("Expected a bytecode compilation summary")?
        .parse::<usize>()?;

    let stdlib = context
        .python_command()
        .arg("-c")
        .arg("import sysconfig; print(sysconfig.get_path('stdlib'))")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdlib = PathBuf::from(String::from_utf8(stdlib)?.trim());

    let site_packages_sources = count_python_sources(&context.site_packages())?;
    let stdlib_sources = count_python_sources(&stdlib)?;
    assert!(stdlib_sources > site_packages_sources);
    assert!(compiled <= site_packages_sources);

    Ok(())
}
