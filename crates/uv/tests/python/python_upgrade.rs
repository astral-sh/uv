use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;
use assert_cmd::assert::OutputAssertExt;
use assert_fs::fixture::{FileTouch, FileWriteStr};
use assert_fs::prelude::PathChild;
use insta::assert_snapshot;
use uv_python_managed::platform_key_from_env;
use uv_static::EnvVars;
use uv_test::{LATEST_PYTHON_3_12, TestContext, uv_snapshot};

#[test]
fn python_upgrade() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Install an earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Don't accept patch version as argument to upgrade command
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10.17"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: `uv python upgrade` only accepts minor versions, got: 3.10.17
    ");

    // Upgrade an outdated patch even when a reinstall is requested.
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10").arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // Should be a no-op when already upgraded
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Python 3.10 is already on the latest supported patch release
    ");

    // Should reinstall on `--reinstall`
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10").arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     ~ cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // Install an earlier pre-release version
    uv_snapshot!(context.filters(), context.python_install().arg("3.14.0rc2"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.14.0rc2 in [TIME]
     + cpython-3.14.0rc2-[PLATFORM] (python3.14)
    ");

    // Upgrade the pre-release version
    uv_snapshot!(context.filters(), context.python_upgrade(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.14.[LATEST] in [TIME]
     + cpython-3.14.[LATEST]-[PLATFORM] (python3.14)
    ");
}

#[test]
fn python_upgrade_without_version() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Should be a no-op when no versions have been installed
    uv_snapshot!(context.filters(), context.python_upgrade(), @"
    exit_code: 0 (success)
    ----- stderr -----
    There are no installed versions to upgrade
    ");

    // Install earlier patch versions for different minor versions
    uv_snapshot!(context.filters(), context.python_install().arg("3.11.8").arg("3.12.8").arg("3.13.1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed 3 versions in [TIME]
     + cpython-3.11.8-[PLATFORM] (python3.11)
     + cpython-3.12.8-[PLATFORM] (python3.12)
     + cpython-3.13.1-[PLATFORM] (python3.13)
    ");

    // Upgrade one patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.13"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.13.[LATEST] in [TIME]
     + cpython-3.13.[LATEST]-[PLATFORM] (python3.13)
    ");

    // Providing no minor version to `uv python upgrade` should upgrade the rest
    // of the patch versions
    uv_snapshot!(context.filters(), context.python_upgrade(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed 2 versions in [TIME]
     + cpython-3.11.[LATEST]-[PLATFORM] (python3.11)
     + cpython-3.12.[LATEST]-[PLATFORM] (python3.12)
    ");

    // Should be a no-op when every version is already upgraded
    uv_snapshot!(context.filters(), context.python_upgrade(), @"
    exit_code: 0 (success)
    ----- stderr -----
    All versions already on latest supported patch release
    ");

    // Install an earlier free-threaded patch version alongside the upgraded standard version
    uv_snapshot!(context.filters(), context.python_install().arg("3.13.1t"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.13.1 in [TIME]
     + cpython-3.13.1+freethreaded-[PLATFORM] (python3.13t)
    ");

    // `uv python upgrade` without arguments should upgrade the free-threaded version too
    uv_snapshot!(context.filters(), context.python_upgrade(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.13.[LATEST] in [TIME]
     + cpython-3.13.[LATEST]+freethreaded-[PLATFORM] (python3.13t)
    ");
}

#[test]
fn python_upgrade_transparent_from_venv() {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Install an earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Create a virtual environment
    uv_snapshot!(context.filters(), context.venv(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv
    Activate with: source .venv/[BIN]/activate
    ");

    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );

    let second_venv = ".venv2";

    // Create a second virtual environment with minor version request
    uv_snapshot!(context.filters(), context.venv().arg(second_venv).arg("-p").arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv2
    Activate with: source .venv2/[BIN]/activate
    ");

    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version")
        .env(EnvVars::VIRTUAL_ENV, second_venv), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );

    // Upgrade patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // First virtual environment should reflect upgraded patch
    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    "
    );

    // Second virtual environment should reflect upgraded patch
    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version")
        .env(EnvVars::VIRTUAL_ENV, second_venv), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    "
    );
}

#[test]
fn python_upgrade_ignored_with_python_pin() {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Install an earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Create a virtual environment
    uv_snapshot!(context.filters(), context.venv(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv
    Activate with: source .venv/[BIN]/activate
    ");

    // Pin to older patch version
    uv_snapshot!(context.filters(), context.python_pin().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.10.17`
    ");

    // Upgrade patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // Virtual environment should continue to respect pinned patch version
    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );
}

// Virtual environments record patch versions. `uv venv -p 3.x.y` will
// prevent transparent upgrades.
#[test]
fn python_no_transparent_upgrade_with_venv_patch_specification() {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Install an earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Create a virtual environment with a patch version
    uv_snapshot!(context.filters(), context.venv().arg("-p").arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv
    Activate with: source .venv/[BIN]/activate
    ");

    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );

    // Upgrade patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // The virtual environment Python version remains the same.
    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );
}

// Transparent upgrades should work for virtual environments created within
// virtual environments.
#[test]
fn python_transparent_upgrade_venv_venv() {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_filtered_virtualenv_bin()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Install an earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Create an initial virtual environment
    uv_snapshot!(context.filters(), context.venv().arg("-p").arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv
    Activate with: source .venv/[BIN]/activate
    ");

    let venv_python = if cfg!(windows) {
        context.venv.child("Scripts/python.exe")
    } else {
        context.venv.child("bin/python")
    };

    let second_venv = ".venv2";

    // Create a new virtual environment from within a virtual environment
    uv_snapshot!(context.filters(), context.venv()
        .arg(second_venv)
        .arg("-p").arg(venv_python.as_os_str()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17 interpreter at: .venv/[BIN]/python
    Creating virtual environment at: .venv2
    Activate with: source .venv2/[BIN]/activate
    ");

    // Check version from within second virtual environment
    uv_snapshot!(context.filters(), context.run()
        .arg("python").arg("--version")
        .env(EnvVars::VIRTUAL_ENV, second_venv), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );

    // Upgrade patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // Should have transparently upgraded in second virtual environment
    uv_snapshot!(context.filters(), context.run()
        .arg("python").arg("--version")
        .env(EnvVars::VIRTUAL_ENV, second_venv), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    "
    );
}

// Transparent upgrades should work for virtual environments created using
// the `venv` module.
#[test]
fn python_upgrade_transparent_from_venv_module() {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_latest_python_versions();

    let bin_dir = context.temp_dir.child("bin");

    // Install earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.12.9"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.12.9 in [TIME]
     + cpython-3.12.9-[PLATFORM] (python3.12)
    ");

    // Create a virtual environment using venv module
    uv_snapshot!(context.filters(), context.run().arg("python").arg("-m").arg("venv").arg(context.venv.as_os_str()).arg("--without-pip")
        .env(EnvVars::PATH, bin_dir.as_os_str()), @"
    exit_code: 0 (success)
    ");

    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.9
    "
    );

    // Upgrade patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.12.[LATEST] in [TIME]
     + cpython-3.12.[LATEST]-[PLATFORM] (python3.12)
    "
    );

    // Virtual environment should reflect upgraded patch
    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[LATEST]
    "
    );
}

// Transparent Python upgrades should work in environments created using
// the `venv` module within an existing virtual environment.
#[test]
fn python_upgrade_transparent_from_venv_module_in_venv() {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_latest_python_versions();

    let bin_dir = context.temp_dir.child("bin");

    // Install earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Create first virtual environment
    uv_snapshot!(context.filters(), context.venv().arg("-p").arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv
    Activate with: source .venv/[BIN]/activate
    ");

    let second_venv = ".venv2";

    // Create a virtual environment using `venv`` module from within the first virtual environment.
    uv_snapshot!(context.filters(), context.run()
        .arg("python").arg("-m").arg("venv").arg(second_venv).arg("--without-pip")
        .env(EnvVars::PATH, bin_dir.as_os_str()), @"
    exit_code: 0 (success)
    ");

    // Check version within second virtual environment
    uv_snapshot!(context.filters(), context.run()
        .env(EnvVars::VIRTUAL_ENV, second_venv)
        .arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    "
    );

    // Upgrade patch version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    "
    );

    // Second virtual environment should reflect upgraded patch.
    uv_snapshot!(context.filters(), context.run()
        .env(EnvVars::VIRTUAL_ENV, second_venv)
        .arg("python").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    "
    );
}

// Tests that `uv python upgrade 3.12` will warn if trying to install over non-managed
// interpreter.
#[test]
fn python_upgrade_force_install() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_empty_python_install_mirror()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    context
        .bin_dir
        .child(format!("python3.12{}", std::env::consts::EXE_SUFFIX))
        .touch()?;

    // Try to upgrade with a non-managed interpreter installed in `bin`.
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Executable already exists at `[BIN]/python3.12` but is not managed by uv; use `uv python install 3.12 --force` to replace it
    Installed Python 3.12.[LATEST] in [TIME]
     + cpython-3.12.[LATEST]-[PLATFORM]
    ");

    // Force the `bin` install.
    uv_snapshot!(context.filters(), context.python_install().arg("3.12").arg("--force").arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.12.[LATEST] in [TIME]
     + cpython-3.12.[LATEST]-[PLATFORM] (python3.12)
    ");

    Ok(())
}

/// Upgrading a managed Python installation when `UV_PYTHON_INSTALL_DIR` and `UV_PYTHON_BIN_DIR`
/// traverse a symlink (e.g., `/home -> /var/home`) should recognize the existing bin link as
/// managed by uv rather than warning that it is unmanaged.
#[test]
fn python_upgrade_symlink_install_dir() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_filtered_latest_python_versions();

    let real_root = context.temp_dir.child("real");
    let link_root = context.temp_dir.child("link");
    fs_err::create_dir_all(real_root.path())?;
    uv_fs::create_symlink(real_root.path(), link_root.path())?;

    let install_dir = link_root.child("managed");
    let bin_dir = link_root.child("bin");
    fs_err::create_dir_all(bin_dir.path())?;
    let path = std::env::join_paths(
        std::iter::once(bin_dir.path().to_path_buf()).chain(
            std::env::var_os(EnvVars::PATH)
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )?;

    // Install an earlier patch version through the symlinked root.
    uv_snapshot!(
        context.filters(),
        context
            .python_install()
            .env(EnvVars::UV_PYTHON_INSTALL_DIR, install_dir.path())
            .env(EnvVars::UV_PYTHON_BIN_DIR, bin_dir.path())
            .env(EnvVars::UV_PYTHON_DOWNLOADS, "automatic")
            .env(EnvVars::PATH, &path)
            .arg("3.10.17"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    "
    );

    // Upgrade through the symlinked root; the existing bin link must be recognized as uv-managed
    // without warning that it is not managed by uv.
    uv_snapshot!(
        context.filters(),
        context
            .python_upgrade()
            .env(EnvVars::UV_PYTHON_INSTALL_DIR, install_dir.path())
            .env(EnvVars::UV_PYTHON_BIN_DIR, bin_dir.path())
            .env(EnvVars::UV_PYTHON_DOWNLOADS, "automatic")
            .env(EnvVars::PATH, &path)
            .arg("3.10"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    "
    );

    Ok(())
}

#[test]
fn python_upgrade_implementation() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_empty_python_install_mirror()
        .with_managed_python_dirs();

    // Install pypy
    context.python_install().arg("pypy@3.11").assert().success();

    // Run the upgrade, we should not install cpython
    uv_snapshot!(context.filters(), context.python_upgrade(), @"
    exit_code: 0 (success)
    ----- stderr -----
    All versions already on latest supported patch release
    ");
}

#[test]
fn python_upgrade_build_version() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();

    // Install Python 3.12
    uv_snapshot!(context.filters(), context.python_install().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.12.[LATEST] in [TIME]
     + cpython-3.12.[LATEST]-[PLATFORM] (python3.12)
    ");

    // Should be a no-op when already installed at latest version
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Python 3.12 is already on the latest supported patch release
    ");

    // Overwrite the BUILD file with an older build version
    let installation_dir = context.temp_dir.child("managed").child(format!(
        "cpython-{}-{}",
        LATEST_PYTHON_3_12,
        platform_key_from_env().unwrap()
    ));
    let build_file = installation_dir.join("BUILD");
    fs_err::write(&build_file, "19000101").unwrap();
    // A build upgrade retains the Python version and installation key, so set the interpreter's
    // modification time to a known value to detect whether the interpreter is replaced.
    let python_executable = if cfg!(windows) {
        installation_dir.join("python.exe")
    } else {
        installation_dir.join("bin").join("python3.12")
    };
    filetime::set_file_mtime(
        &python_executable,
        filetime::FileTime::from_unix_time(1_700_000_000, 0),
    )
    .unwrap();
    let previous_mtime = filetime::FileTime::from_last_modification_time(
        &fs_err::metadata(&python_executable).unwrap(),
    );

    // Now upgrade should detect the outdated build version and reinstall
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.12.[LATEST] in [TIME]
     ~ cpython-3.12.[LATEST]-[PLATFORM]
    ");

    assert_ne!(
        filetime::FileTime::from_last_modification_time(
            &fs_err::metadata(&python_executable).unwrap()
        ),
        previous_mtime
    );

    // Should be a no-op again after upgrade
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Python 3.12 is already on the latest supported patch release
    ");
}

// A project environment should survive a transparent Python patch upgrade.
#[test]
fn python_sync_transparent_patch_upgrade_reuses_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions()
        .with_pyvenv_cfg_filters();

    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.10"
        "#,
    )?;

    context.python_install().arg("3.10.17").assert().success();
    context
        .sync()
        .arg("--python")
        .arg("3.10")
        .assert()
        .success();

    // The minor-only `version_info` allows compatibility checks to accept a newer patch.
    let pyvenv_cfg = context.read(".venv/pyvenv.cfg");
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(pyvenv_cfg, @r"
        home = [PYTHON_HOME]
        implementation = CPython
        uv = [UV_VERSION]
        version_info = 3.10
        python-version = 3.10
        include-system-site-packages = false
        prompt = project
        ");
    });

    context.python_upgrade().arg("3.10").assert().success();

    // The sync should not report removing or creating the environment.
    uv_snapshot!(context.filters(), context.sync().arg("--python").arg("3.10"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");

    // The reused environment should run the upgraded Python patch.
    uv_snapshot!(context.filters(), context.python_command().arg("--version"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    ");

    Ok(())
}

// Regression test for <https://github.com/astral-sh/uv/issues/19100>.
//
// A virtual environment created by `uv sync` should pin to a patch version
// recorded in `.python-version` rather than symlinking to the mutable
// minor-version directory, which would be silently upgraded by a later
// `uv python install` of a newer patch release.
#[test]
fn python_sync_honors_pinned_patch_version() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions()
        .with_pyvenv_cfg_filters();

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.10"
        "#,
    )?;

    // Install an earlier patch version
    uv_snapshot!(context.filters(), context.python_install().arg("3.10.17"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.17 in [TIME]
     + cpython-3.10.17-[PLATFORM] (python3.10)
    ");

    // Pin the project to the older patch version before the environment exists
    uv_snapshot!(context.filters(), context.python_pin().arg("3.10.17"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.10.17`
    ");

    // Create the environment via `uv sync`
    uv_snapshot!(context.filters(), context.sync(), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.10.17
    Creating virtual environment at: .venv
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");

    // An exact-patch environment must retain the patch in `version_info`.
    let pyvenv_cfg = context.read(".venv/pyvenv.cfg");
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(pyvenv_cfg, @r"
        home = [PYTHON_HOME]
        implementation = CPython
        uv = [UV_VERSION]
        version_info = 3.10.17
        python-version = 3.10
        include-system-site-packages = false
        prompt = project
        ");
    });

    // Install a newer patch version, which moves the mutable `cpython-3.10`
    // minor-version link to the newer release.
    uv_snapshot!(context.filters(), context.python_upgrade().arg("3.10"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Installed Python 3.10.[LATEST] in [TIME]
     + cpython-3.10.[LATEST]-[PLATFORM] (python3.10)
    ");

    // The environment should continue to report the pinned patch version.
    uv_snapshot!(context.filters(), context.run().arg("python").arg("--version"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17

    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");

    Ok(())
}

// A script environment must retain a patch pin discovered from a version file.
#[test]
fn python_script_honors_patch_version_file() -> Result<()> {
    let (context, python) = script_interpreter_after_upgrade(Some("3.10.17"), ">=3.10")?;

    uv_snapshot!(context.filters(), Command::new(python).arg("--version"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    ");

    Ok(())
}

// A script environment must retain an exact patch requirement from its inline metadata.
#[test]
fn python_script_honors_patch_requires_python() -> Result<()> {
    let (context, python) = script_interpreter_after_upgrade(None, "==3.10.17")?;

    uv_snapshot!(context.filters(), Command::new(python).arg("--version"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.17
    ");

    Ok(())
}

// A minor-version request from a version file permits transparent patch upgrades.
#[test]
fn python_script_upgrades_minor_version_file() -> Result<()> {
    let (context, python) = script_interpreter_after_upgrade(Some("3.10"), ">=3.10,<3.11")?;

    uv_snapshot!(context.filters(), Command::new(python).arg("--version"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    ");

    Ok(())
}

// A script's inline metadata can permit transparent patch upgrades without a version file.
#[test]
fn python_script_upgrades_requires_python() -> Result<()> {
    let (context, python) = script_interpreter_after_upgrade(None, ">=3.10,<3.11")?;

    uv_snapshot!(context.filters(), Command::new(python).arg("--version"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.10.[LATEST]
    ");

    Ok(())
}

/// Create a script environment, then upgrade its managed Python installation.
///
/// Return the cached executable so assertions cannot rediscover Python or recreate the environment.
fn script_interpreter_after_upgrade(
    pin: Option<&str>,
    requires_python: &str,
) -> Result<(TestContext, PathBuf)> {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs()
        .with_filtered_latest_python_versions();
    context.python_install().arg("3.10.17").assert().success();
    if let Some(pin) = pin {
        context.temp_dir.child(".python-version").write_str(pin)?;
    }
    context.temp_dir.child("script.py").write_str(&format!(
        r#"# /// script
# requires-python = "{requires_python}"
# dependencies = []
# ///
import sys
print(sys.executable)
"#,
    ))?;
    let output = context.run().arg("script.py").assert().success();
    let python = PathBuf::from(std::str::from_utf8(&output.get_output().stdout)?.trim());

    context.python_upgrade().arg("3.10").assert().success();

    Ok((context, python))
}
