#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use anyhow::Result;
use assert_cmd::assert::OutputAssertExt;
use assert_fs::prelude::{FileTouch, PathChild};
use assert_fs::{fixture::FileWriteStr, prelude::PathCreateDir};
use indoc::indoc;

use uv_platform::{Arch, Os};
use uv_static::EnvVars;

use uv_test::{uv_snapshot, venv_bin_path};

#[test]
fn python_find_default_arch() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]).with_filtered_python_sources();
    let arch = Arch::from_env().to_string();
    let os = Os::from_env();
    context
        .temp_dir
        .child(".python-version")
        .write_str("3.12\n")?;

    // A version pin uses the architecture specified by the environment variable.
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_ARCH, "wasm32"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for any-3.12-any-wasm32-any in [PYTHON SOURCES]
    ");

    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_ARCH, &arch), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
    // An empty value leaves the architecture unrestricted.
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_ARCH, ""), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_ARCH, "invalid"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse environment variable `UV_PYTHON_ARCH` with invalid value `invalid`: Unknown architecture: invalid
    ");

    // An architecture-qualified request and an explicit interpreter path take precedence.
    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::UV_PYTHON_ARCH, "wasm32")
        .arg(format!("cpython-3.12-{os}-{arch}")), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
    let python = context
        .python_find()
        .env(EnvVars::UV_PYTHON_ARCH, &arch)
        .output()?;
    let python = String::from_utf8(python.stdout)?;
    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::UV_PYTHON_ARCH, "wasm32")
        .arg(python.trim()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    Ok(())
}

#[test]
fn python_default_arch_existing_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]).with_filtered_python_sources();
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "example"
        version = "0.1.0"
        requires-python = ">=3.12"
    "#})?;
    context
        .temp_dir
        .child(".python-version")
        .write_str("3.12\n")?;

    context
        .venv()
        .arg(context.venv.as_os_str())
        .arg("--python")
        .arg("3.12")
        .assert()
        .success();
    uv_snapshot!(context.filters(), context.sync()
        .arg("--offline")
        .env(EnvVars::UV_PYTHON_ARCH, "wasm32"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for any-3.12-any-wasm32-any in [PYTHON SOURCES]
    ");

    Ok(())
}

/// Workspace discovery warnings should retain the parse diagnostic, unless warnings are disabled.
#[test]
fn python_find_warning_chain() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = 42
            version = "0.1.0"
        "#})?;

    // Bypass settings discovery so this exercises the workspace discovery warning.
    uv_snapshot!(context.filters(), context.python_find().arg("--no-config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]

    ----- stderr -----
    warning: Failed to parse: pyproject.toml
      cause: TOML parse error at line 2, column 8
               |
             2 | name = 42
               |        ^^
             invalid type: integer `42`, expected a string
    ");
    uv_snapshot!(context.filters(), context.python_find().arg("--no-config").arg("--quiet"), @"exit_code: 0 (success)");
    Ok(())
}

#[test]
fn python_find() {
    let mut context =
        uv_test::test_context_with_versions!(&["3.11", "3.12"]).with_filtered_python_sources();

    // No interpreters on the path
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, ""), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in [PYTHON SOURCES]
    ");

    // We find the first interpreter on the path
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Request Python 3.12
    uv_snapshot!(context.filters(), context.python_find().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request Python 3.12
    uv_snapshot!(context.filters(), context.python_find().arg("==3.12.*"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request Python 3.11
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Request CPython
    uv_snapshot!(context.filters(), context.python_find().arg("cpython"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Request CPython 3.12
    uv_snapshot!(context.filters(), context.python_find().arg("cpython@3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request CPython 3.12 via partial key syntax
    uv_snapshot!(context.filters(), context.python_find().arg("cpython-3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request Python 3.12 via partial key syntax with placeholders
    uv_snapshot!(context.filters(), context.python_find().arg("any-3.12-any"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request CPython 3.12 for the current platform
    let os = Os::from_env();
    let arch = Arch::from_env();

    uv_snapshot!(context.filters(), context.python_find()
        .arg(format!("cpython-3.12-{os}-{arch}")), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request PyPy (which should be missing)
    uv_snapshot!(context.filters(), context.python_find().arg("pypy"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for PyPy in [PYTHON SOURCES]
    ");

    // Swap the order of the Python versions
    context.python_versions.reverse();

    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request Python 3.11
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");
}

#[test]
fn python_find_skips_download_metadata_when_python_is_found() {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let missing_downloads = context.temp_dir.child("missing-downloads.json");

    uv_snapshot!(context.filters(), context
        .python_find()
        .arg("--python-downloads-json-url")
        .arg(missing_downloads.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
}

#[test]
#[cfg(unix)]
fn python_find_cached_launcher_override() {
    let context = uv_test::test_context!("3.12");
    let other_venv = context.temp_dir.child("other");

    context
        .venv()
        .arg("--python")
        .arg("3.12")
        .arg(other_venv.path())
        .assert()
        .success();

    let requested_python = venv_bin_path(&other_venv).join("python3");
    let override_python = venv_bin_path(&context.venv).join("python3");

    // `PYTHONEXECUTABLE` makes the requested `other` interpreter report `.venv`.
    uv_snapshot!(context.filters(), context.python_find()
        .arg(&requested_python)
        .env(EnvVars::PYTHONEXECUTABLE, &override_python), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python3
    ");

    // Without `PYTHONEXECUTABLE`, this should return `other`, not the cached `.venv`.
    uv_snapshot!(context.filters(), context.python_find()
        .arg(&requested_python)
        .env_remove(EnvVars::PYTHONEXECUTABLE), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/other/bin/python3
    ");
}

/// Removing `pyvenv.cfg` makes a Unix venv executable run as its base interpreter.
#[test]
#[cfg(unix)]
fn python_find_refreshes_interpreter_after_pyvenv_cfg_removal() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_python_sources();
    let bin = venv_bin_path(&context.venv);

    uv_snapshot!(context.filters(), context.python_find()
        .arg("--system")
        .arg("--show-version")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, &bin), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in [PYTHON SOURCES]
    ");

    fs_err::remove_file(context.venv.child("pyvenv.cfg"))?;

    // Exploit Python being unable to tell a system interpreter from a venv without `pyvenv.cfg`.
    // Once a fresh query sees the file is gone, the executable shows up in `uv python find --system`.
    uv_snapshot!(context.filters(), context.python_find()
        .arg("--system")
        .arg("--show-version")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, &bin), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12.[X]
    ");

    Ok(())
}

/// Creating `pyvenv.cfg` makes the same Unix executable report a virtual environment.
#[test]
#[cfg(unix)]
fn python_find_refreshes_interpreter_after_pyvenv_cfg_creation() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_python_sources();
    let bin = venv_bin_path(&context.venv);
    let config = context.venv.child("pyvenv.cfg");
    let saved_config = context.venv.child("pyvenv.cfg.saved");
    fs_err::rename(&config, &saved_config)?;

    uv_snapshot!(context.filters(), context.python_find()
        .arg("--system")
        .arg("--show-version")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, &bin), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12.[X]
    ");

    fs_err::rename(&saved_config, &config)?;

    // The cache entry recorded the config as missing. A fresh query sees the restored config,
    // identifies the executable as a virtual environment, and excludes it from `--system`.
    uv_snapshot!(context.filters(), context.python_find()
        .arg("--system")
        .arg("--show-version")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, &bin), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in [PYTHON SOURCES]
    ");

    Ok(())
}

#[test]
fn python_find_pin() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    // Pin to a version
    uv_snapshot!(context.filters(), context.python_pin().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.12`
    ");

    // We should find the pinned version, not the first on the path
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Unless explicitly requested
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Or `--no-config` is used
    uv_snapshot!(context.filters(), context.python_find().arg("--no-config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    let child_dir = context.temp_dir.child("child");
    child_dir.create_dir_all().unwrap();

    // We should also find pinned versions in the parent directory
    uv_snapshot!(context.filters(), context.python_find().current_dir(&child_dir), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    uv_snapshot!(context.filters(), context.python_pin().arg("3.11").current_dir(&child_dir), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.11`
    ");

    // Unless the child directory also has a pin
    uv_snapshot!(context.filters(), context.python_find().current_dir(&child_dir), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");
}

#[test]
fn python_find_pin_arbitrary_name() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    // Try to pin to an arbitrary name
    uv_snapshot!(context.filters(), context.python_pin().arg("foo"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Requests for arbitrary names (e.g., `foo`) are not supported in version files
    ");

    // Pin to an arbitrary name, bypassing uv
    context
        .temp_dir
        .child(".python-version")
        .write_str("foo")
        .unwrap();

    // The arbitrary name should be ignored
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]

    ----- stderr -----
    warning: Ignoring unsupported Python request `foo` in version file: [TEMP_DIR]/.python-version
    ");

    // The pin should be updatable
    uv_snapshot!(context.filters(), context.python_pin().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.11`

    ----- stderr -----
    warning: Ignoring unsupported Python request `foo` in version file: [TEMP_DIR]/.python-version
    ");

    // Warnings shouldn't appear afterwards...
    uv_snapshot!(context.filters(), context.python_pin().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Updated `.python-version` from `3.11` -> `3.12`
    ");

    // Pin in a sub-directory
    context.temp_dir.child("foo").create_dir_all().unwrap();
    context
        .temp_dir
        .child("foo")
        .child(".python-version")
        .write_str("foo")
        .unwrap();

    // The arbitrary name should be ignored, but we won't walk up to the parent `.python-version`
    // file (which contains 3.12); this behavior is a little questionable but we probably want to
    // ignore all empty version files if we want to change this?
    uv_snapshot!(context.filters(), context.python_find().current_dir(context.temp_dir.child("foo").path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]

    ----- stderr -----
    warning: Ignoring unsupported Python request `foo` in version file: [TEMP_DIR]/foo/.python-version
    ");
}

#[test]
fn python_find_project() {
    let context = uv_test::test_context_with_versions!(&["3.10", "3.11", "3.12"]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = ["anyio==3.7.0"]
    "#})
        .unwrap();

    // We should respect the project's required version, not the first on the path
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Unless explicitly requested
    uv_snapshot!(context.filters(), context.python_find().arg("3.10"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]

    ----- stderr -----
    warning: The requested interpreter resolved to Python 3.10.[X], which is incompatible with the project's Python requirement: `>=3.11` (from `project.requires-python`)
    ");

    // Or `--no-project` is used
    uv_snapshot!(context.filters(), context.python_find().arg("--no-project"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]
    ");

    // But a pin should take precedence
    uv_snapshot!(context.filters(), context.python_pin().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.12`
    ");
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Create a pin that's incompatible with the project
    uv_snapshot!(context.filters(), context.python_pin().arg("3.10").arg("--no-workspace"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Updated `.python-version` from `3.12` -> `3.10`
    ");

    // We should warn on subsequent uses, but respect the pinned version?
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]

    ----- stderr -----
    warning: The Python request from `.python-version` resolved to Python 3.10.[X], which is incompatible with the project's Python requirement: `>=3.11` (from `project.requires-python`)
      hint: Use `uv python pin` to update the `.python-version` file to a compatible version
    ");

    // Unless the pin file is outside the project, in which case we should just ignore it
    let child_dir = context.temp_dir.child("child");
    child_dir.create_dir_all().unwrap();

    let pyproject_toml = child_dir.child("pyproject.toml");
    pyproject_toml
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = ["anyio==3.7.0"]
    "#})
        .unwrap();

    uv_snapshot!(context.filters(), context.python_find().current_dir(&child_dir), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");
}

#[test]
fn virtual_empty() {
    // testing how `uv python find` reacts to a pyproject with no `[project]` and nothing useful to it
    let context = uv_test::test_context_with_versions!(&["3.10", "3.11", "3.12"]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml
        .write_str(indoc! {r#"
        [tool.mycooltool]
        wow = "someconfig"
    "#})
        .unwrap();

    // Ask for the python
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]
    ");

    // Ask for the python (--no-project)
    uv_snapshot!(context.filters(), context.python_find()
        .arg("--no-project"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]
    ");

    // Ask for specific python (3.11)
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Create a pin
    uv_snapshot!(context.filters(), context.python_pin().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.12`
    ");

    // Ask for the python
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Ask for specific python (3.11)
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Ask for the python (--no-project)
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
}

#[test]
fn virtual_dependency_group() {
    // testing basic `uv python find` functionality
    // when the pyproject.toml is fully virtual (no `[project]`, but `[dependency-groups]` defined,
    // which really shouldn't matter)
    let context = uv_test::test_context_with_versions!(&["3.10", "3.11", "3.12"]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml
        .write_str(indoc! {r#"
        [dependency-groups]
        foo = ["sortedcontainers"]
        bar = ["iniconfig"]
        dev = ["sniffio"]
    "#})
        .unwrap();

    // Ask for the python
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]
    ");

    // Ask for the python (--no-project)
    uv_snapshot!(context.filters(), context.python_find()
        .arg("--no-project"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.10]
    ");

    // Ask for specific python (3.11)
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Create a pin
    uv_snapshot!(context.filters(), context.python_pin().arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Pinned `.python-version` to `3.12`
    ");

    // Ask for the python
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Ask for specific python (3.11)
    uv_snapshot!(context.filters(), context.python_find().arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Ask for the python (--no-project)
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
}

/// A workspace member uses the selected interpreter even when both `.venv` paths point elsewhere.
#[test]
fn python_find_centralized_project_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin();
    let workspace = context.temp_dir.child("project");
    let member = workspace.child("member");
    member.create_dir_all()?;
    workspace.child("pyproject.toml").write_str(indoc! {r#"
        [tool.uv.workspace]
        members = ["member"]
    "#})?;
    member.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "member"
        version = "0.1.0"
        requires-python = ">=3.11"
    "#})?;

    context
        .venv()
        .current_dir(&member)
        .args(["--python", "3.11"])
        .assert()
        .success();
    context
        .venv()
        .current_dir(&workspace)
        .args(["--preview-features", "centralized-project-envs"])
        .args(["--python", "3.12"])
        .assert()
        .success();
    uv_fs::replace_symlink(member.child(".venv"), workspace.child(".venv"))?;

    uv_snapshot!(context.filters(), context.python_find()
        .args(["--preview-features", "centralized-project-envs", "--project"])
        .arg(member.path()), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]/[BIN]/[PYTHON]
    "#);
    // An explicit request still filters the selected interpreter.
    uv_snapshot!(context.filters(), context.python_find().current_dir(&workspace)
        .args(["--preview-features", "centralized-project-envs", "3.11"]), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    "#);
    Ok(())
}

#[test]
fn python_find_venv() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        // Enable additional filters for Windows compatibility
        .with_filtered_exe_suffix()
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin();

    // Create a virtual environment
    uv_snapshot!(context.filters(), context.venv().arg("--python").arg("3.12").arg("-q"), @"
    exit_code: 0 (success)
    ");

    // We should find it first
    // TODO(zanieb): On Windows, this has in a different display path for virtual environments which
    // is super annoying and requires some changes to how we represent working directories in the
    // test context to resolve.
    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/[BIN]/[PYTHON]
    ");

    let child_dir = context.temp_dir.child("child");
    child_dir.create_dir_all().unwrap();

    // Unless the system flag is passed
    uv_snapshot!(context.filters(), context.python_find().arg("--system"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PIP_SYSTEM_PYTHON, "1"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_SYSTEM_PYTHON, "1"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]

    ----- stderr -----
    warning: The `UV_SYSTEM_PYTHON` environment variable is deprecated and will be removed in a future release. Use `UV_PIP_SYSTEM_PYTHON` instead.
    ");

    // The legacy value is not parsed when the new variable is set.
    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::UV_SYSTEM_PYTHON, "invalid")
        .env(EnvVars::UV_PIP_SYSTEM_PYTHON, "1"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    uv_snapshot!(context.filters(), context.python_find()
        .args(["--no-system", "--show-version"])
        .env(EnvVars::UV_PIP_SYSTEM_PYTHON, "1"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12.[X]
    ");

    // We should find virtual environments from a child directory
    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.python_find().current_dir(&child_dir), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/[BIN]/[PYTHON]
    ");

    // A virtual environment in the child directory takes precedence over the parent
    uv_snapshot!(context.filters(), context.venv().arg("--python").arg("3.11").arg("-q").current_dir(&child_dir), @"
    exit_code: 0 (success)
    ");

    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.python_find().current_dir(&child_dir), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/.venv/[BIN]/[PYTHON]
    ");

    // But if we delete the parent virtual environment
    fs_err::remove_dir_all(context.temp_dir.child(".venv")).unwrap();

    // And query from there... we should not find the child virtual environment
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Unless, it is requested by path
    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.python_find().arg("child/.venv"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/.venv/[BIN]/[PYTHON]
    ");

    // Or activated via `VIRTUAL_ENV`
    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::VIRTUAL_ENV, child_dir.join(".venv").as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/.venv/[BIN]/[PYTHON]
    ");

    // Or at the front of the PATH
    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, child_dir.join(".venv").join("bin").as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/.venv/[BIN]/[PYTHON]
    ");

    // This holds even if there are other directories before it in the path, as long as they do
    // not contain a Python executable
    #[cfg(not(windows))]
    {
        let path = std::env::join_paths(&[
            context.temp_dir.to_path_buf(),
            child_dir.join(".venv").join("bin"),
        ])
        .unwrap();

        uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, path.as_os_str()), @"
        exit_code: 0 (success)
        ----- stdout -----
        [TEMP_DIR]/child/.venv/[BIN]/[PYTHON]
        ");
    }

    // But, if there's an executable _before_ the virtual environment — we prefer that
    #[cfg(not(windows))]
    {
        let path = std::env::join_paths(
            std::env::split_paths(&context.python_path())
                .chain(std::iter::once(child_dir.join(".venv").join("bin"))),
        )
        .unwrap();

        uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, path.as_os_str()), @"
        exit_code: 0 (success)
        ----- stdout -----
        [PYTHON-3.11]
        ");
    }
}

#[test]
fn python_find_venv_redirect_file() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin();

    context.venv().arg("external").assert().success();
    let redirect = context.temp_dir.child(".venv");
    redirect.write_str("external\r\n")?;

    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/external/[BIN]/[PYTHON]
    ");

    // An explicit system selection overrides the redirect.
    uv_snapshot!(context.filters(), context.python_find()
        .arg("--system"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // `uv pip` uses the same discovery when no virtual environment is activated.
    uv_snapshot!(context.filters(), context.pip_list().env_remove(EnvVars::VIRTUAL_ENV), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using Python 3.12.[X] environment at: external
    ");

    // A redirect in a child directory can point to a sibling environment using `..`.
    let child = context.temp_dir.child("child");
    child.create_dir_all()?;
    context.venv().arg("other").assert().success();
    child.child(".venv").write_str("../other\n")?;
    uv_snapshot!(context.filters(), context.python_find().current_dir(&child), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/other/[BIN]/[PYTHON]
    ");

    // A missing target is ignored when searching for Python.
    redirect.write_str("missing\n")?;
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // A missing target is an error when a virtual environment is required.
    uv_snapshot!(context.filters(), context.pip_install().arg("--no-index").arg("anyio")
        .env_remove(EnvVars::VIRTUAL_ENV), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Broken virtual environment `[TEMP_DIR]/missing`: missing `pyvenv.cfg`
    ");
    Ok(())
}

#[test]
#[cfg(unix)]
fn python_find_venv_executable_precedence() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let python = context.interpreter();
    let python3 = python.with_file_name("python3");

    // Prefer `python` when discovering an environment or requesting it by directory.
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python
    ");

    uv_snapshot!(context.filters(), context.python_find().arg(context.venv.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python
    ");

    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::VIRTUAL_ENV, context.venv.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python
    ");

    // An explicit executable path is still used as given.
    uv_snapshot!(context.filters(), context.python_find().arg(&python3), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python3
    ");

    // Discover environments containing only `python`.
    fs_err::remove_file(&python3)?;
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python
    ");
    uv_snapshot!(context.filters(), context.python_find().arg(context.venv.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python
    ");

    // Discover environments containing only `python3`.
    fs_err::os::unix::fs::symlink(fs_err::canonicalize(&python)?, &python3)?;
    fs_err::remove_file(&python)?;
    uv_snapshot!(context.filters(), context.python_find().arg(context.venv.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python3
    ");
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python3
    ");

    Ok(())
}

#[cfg(unix)]
#[test]
fn python_find_unsupported_version() {
    let context = uv_test::test_context_with_versions!(&["3.12"]);

    // Request a low version
    uv_snapshot!(context.filters(), context.python_find().arg("3.5"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid version request: Python <3.6 is not supported but 3.5 was requested.
    ");

    // Request a low version with a patch
    uv_snapshot!(context.filters(), context.python_find().arg("3.5.9"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid version request: Python <3.6 is not supported but 3.5.9 was requested.
    ");

    // Request a really low version
    uv_snapshot!(context.filters(), context.python_find().arg("2.6"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid version request: Python <3.6 is not supported but 2.6 was requested.
    ");

    // Request a really low version with a patch
    uv_snapshot!(context.filters(), context.python_find().arg("2.6.8"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid version request: Python <3.6 is not supported but 2.6.8 was requested.
    ");

    // Request a future version
    uv_snapshot!(context.filters(), context.python_find().arg("4.2"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 4.2 in virtual environments, managed installations, or search path
    ");

    // Request a low version with a range
    uv_snapshot!(context.filters(), context.python_find().arg("<3.0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python <3.0 in virtual environments, managed installations, or search path
    ");

    // Request free-threaded Python on unsupported version
    uv_snapshot!(context.filters(), context.python_find().arg("3.12t"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid version request: Python <3.13 does not support free-threading but 3.12+freethreaded was requested.
    ");
}

/// Check a redirect's target for `pyvenv.cfg` after resolving `..` in the redirect.
#[test]
#[cfg(unix)]
fn python_find_environment_path_symlink_parent_redirect() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("other/child").create_dir_all()?;
    uv_fs::create_symlink("other/child", context.temp_dir.join("link"))?;
    context.venv().arg("env").assert().success();
    context.temp_dir.child(".venv").write_str("link/../env\n")?;

    uv_snapshot!(context.filters(), context.python_find()
        .env_remove(EnvVars::VIRTUAL_ENV), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/env/bin/python
    ");
    Ok(())
}

/// Both environments use the same base executable, so comparing the executables misses the mismatch.
#[test]
#[cfg(unix)]
fn python_find_environment_path_symlink_parent() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("other/child").create_dir_all()?;
    uv_fs::create_symlink("other/child", context.temp_dir.join("link"))?;
    context.venv().arg("other/.venv").assert().success();

    uv_snapshot!(context.filters(), context.python_find()
        .arg("link/../.venv/bin/python"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to inspect Python interpreter from provided path at `link/../.venv/bin/python`
      cause: The filesystem resolves `link/../.venv/bin/python` to `other/.venv/bin/python`, but CPython would use `.venv/bin/python` because it collapses `..` before following the symlink

    hint: uv found a different virtual environment at each path. Replace `link/../.venv/bin/python` with `[TEMP_DIR]/other/.venv/bin/python` or `[VENV]/bin/python`
    ");

    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::VIRTUAL_ENV, "link/../.venv"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to inspect Python interpreter from active virtual environment at `link/../.venv`
      cause: The filesystem resolves `link/../.venv` to `other/.venv`, but CPython would use `.venv` because it collapses `..` before following the symlink

    hint: uv found a different virtual environment at each path. Set `VIRTUAL_ENV` to `[TEMP_DIR]/other/.venv` or `[VENV]/`
    ");
    Ok(())
}

/// The original path doesn't exist on disk, so the request parses as an executable path.
#[test]
#[cfg(unix)]
fn python_find_environment_path_symlink_parent_directory() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("other/child").create_dir_all()?;
    uv_fs::create_symlink("other/child", context.temp_dir.join("link"))?;

    uv_snapshot!(context.filters(), context.python_find().arg("link/../.venv"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/bin/python
    ");
    Ok(())
}

/// Different parent directories can contain links to the same environment.
#[test]
#[cfg(unix)]
fn python_find_environment_path_symlink_parent_alias() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("other/child").create_dir_all()?;
    uv_fs::create_symlink("other/child", context.temp_dir.join("link"))?;
    uv_fs::create_symlink("../.venv", context.temp_dir.join("other/.venv"))?;

    uv_snapshot!(context.filters(), context.python_find().arg("link/../.venv/bin/python"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/other/.venv/bin/python
    ");
    Ok(())
}

#[test]
fn python_find_venv_invalid() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_filtered_exe_suffix();

    // We find the virtual environment
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::VIRTUAL_ENV, context.venv.as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/[BIN]/[PYTHON]
    ");

    // If the binaries are missing from a virtual environment, we fail
    fs_err::remove_dir_all(venv_bin_path(&context.venv)).unwrap();

    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::VIRTUAL_ENV, context.venv.as_os_str()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to inspect Python interpreter from active virtual environment at `.venv/[BIN]/[PYTHON]`
      cause: Python interpreter not found at `[VENV]/[BIN]/[PYTHON]`
    ");

    // Unless the virtual environment is not active
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // If there's not a `pyvenv.cfg` file, it's also non-fatal, we ignore the environment
    fs_err::remove_file(context.venv.join("pyvenv.cfg")).unwrap();

    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::VIRTUAL_ENV, context.venv.as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
}

#[test]
fn python_find_managed() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_filtered_python_sources()
        .with_versions_as_managed(&["3.12"]);

    // We find the managed interpreter
    uv_snapshot!(context.filters(), context.python_find().arg("--managed-python"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request an interpreter that cannot be satisfied
    uv_snapshot!(context.filters(), context.python_find().arg("--managed-python").arg("3.11"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.11 in virtual environments or managed installations
    ");

    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_filtered_python_sources()
        .with_versions_as_managed(&["3.11"]);

    // We find the unmanaged interpreter with managed Python disabled
    uv_snapshot!(context.filters(), context.python_find().arg("--no-managed-python"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // Request an interpreter that cannot be satisfied
    uv_snapshot!(context.filters(), context.python_find().arg("--no-managed-python").arg("3.11"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.11 in [PYTHON SOURCES]
    ");

    // We find the unmanaged interpreter with system Python preferred
    uv_snapshot!(context.filters(), context.python_find().arg("--python-preference").arg("system"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // But, if no system Python meets the request, we'll use the managed interpreter
    uv_snapshot!(context.filters(), context.python_find().arg("--python-preference").arg("system").arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");
}

/// See: <https://github.com/astral-sh/uv/issues/11825>
///
/// This test will not succeed on macOS if using a Homebrew provided interpreter. The interpreter
/// reports `sys.executable` as the canonicalized path instead of `[TEMP_DIR]/...`. For this reason,
/// it's marked as requiring our `python-managed` feature — but it does not enforce that these are
/// used in the test context.
#[test]
#[cfg(unix)]
#[cfg(feature = "test-python-managed")]
fn python_required_python_major_minor() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    // Find the Python 3.11 executable.
    let path = &context.python_versions.first().unwrap().1;

    // Symlink it to `python3.11`.
    fs_err::create_dir_all(context.temp_dir.child("child")).unwrap();
    fs_err::os::unix::fs::symlink(path, context.temp_dir.child("child").join("python3.11"))
        .unwrap();

    // Find `python3.11`, which is `>=3.11.4`.
    uv_snapshot!(context.filters(), context.python_find().arg(">=3.11.4, <3.12").env(EnvVars::UV_PYTHON_SEARCH_PATH, context.temp_dir.child("child").path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/python3.11
    ");

    // Find `python3.11`, which is `>3.11.4`.
    uv_snapshot!(context.filters(), context.python_find().arg(">3.11.4, <3.12").env(EnvVars::UV_PYTHON_SEARCH_PATH, context.temp_dir.child("child").path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/python3.11
    ");

    // Fail to find any matching Python interpreter.
    uv_snapshot!(context.filters(), context.python_find().arg(">3.11.255, <3.12").env(EnvVars::UV_PYTHON_SEARCH_PATH, context.temp_dir.child("child").path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python >3.11.[X], <3.12 in virtual environments, managed installations, or search path
    ");
}

#[test]
fn python_find_script() {
    let context = uv_test::test_context!("3.13")
        .with_filtered_virtualenv_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    uv_snapshot!(context.filters(), context.init().arg("--script").arg("foo.py"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Initialized script at `foo.py`
    ");

    uv_snapshot!(context.filters(), context.sync().arg("--script").arg("foo.py"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Creating script environment at: [CACHE_DIR]/environments-[VERSION]/foo-[HASH]
    Resolved in [TIME]
    Checked in [TIME]
    ");

    uv_snapshot!(context.filters(), context.python_find().arg("--script").arg("foo.py")
        .env(EnvVars::UV_PIP_SYSTEM_PYTHON, "1"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [CACHE_DIR]/environments-[VERSION]/foo-[HASH]/[BIN]/[PYTHON]
    ");
}

#[test]
fn python_find_script_no_environment() {
    let context = uv_test::test_context!("3.13")
        .with_filtered_virtualenv_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    let script = context.temp_dir.child("foo.py");

    script
        .write_str(indoc! {r"
            # /// script
            # dependencies = []
            # ///
        "})
        .unwrap();

    uv_snapshot!(context.filters(), context.python_find().arg("--script").arg("foo.py"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [VENV]/[BIN]/[PYTHON]
    ");
}

#[test]
fn python_find_script_python_not_found() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_env(EnvVars::UV_PYTHON_PREFERENCE, "only-managed")
        .with_env(EnvVars::UV_INTERNAL__TEST_PYTHON_MANAGED, "");
    context.temp_dir.child(".python-version").touch().unwrap();

    let script = context.temp_dir.child("foo.py");

    script
        .write_str(indoc! {r"
            # /// script
            # dependencies = []
            # ///
        "})
        .unwrap();

    uv_snapshot!(context.filters(), context.python_find().arg("--script").arg("foo.py"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in virtual environments or managed installations

    hint: A managed Python download is available, but Python downloads are set to 'never'
    ");
}

#[cfg(unix)]
#[test]
fn python_find_script_interpreter_error_chain() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    context.temp_dir.child("foo.py").write_str(indoc! {r"
        # /// script
        # dependencies = []
        # ///
    "})?;
    let python = context.temp_dir.child("broken-python");
    python.write_str(indoc! {r"
        #!/bin/sh
        printf 'interpreter probe failed\n' >&2
        exit 42
    "})?;
    fs_err::set_permissions(&python, std::fs::Permissions::from_mode(0o755))?;
    context
        .temp_dir
        .child(".python-version")
        .write_str(python.path().to_str().expect("UTF-8 fixture path"))?;
    uv_snapshot!(context.filters(), context.python_find().arg("--script").arg("foo.py").arg("-q"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to inspect Python interpreter from provided path at `broken-python`
      cause: Querying Python at `[TEMP_DIR]/broken-python` failed with exit status exit status: 42

             [stderr]
             interpreter probe failed
    ");
    Ok(())
}

#[test]
fn python_find_script_no_such_version() {
    let context = uv_test::test_context!("3.13")
        .with_filtered_virtualenv_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix()
        .with_filtered_python_sources();
    let script = context.temp_dir.child("foo.py");
    script
        .write_str(indoc! {r#"
            # /// script
            # requires-python = ">=3.13"
            # dependencies = []
            # ///
        "#})
        .unwrap();

    uv_snapshot!(context.filters(), context.sync().arg("--script").arg("foo.py"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Creating script environment at: [CACHE_DIR]/environments-[VERSION]/foo-[HASH]
    Resolved in [TIME]
    Checked in [TIME]
    ");

    script
        .write_str(indoc! {r#"
            # /// script
            # requires-python = ">=3.16"
            # dependencies = []
            # ///
        "#})
        .unwrap();

    uv_snapshot!(context.filters(), context.python_find().arg("--script").arg("foo.py"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python >=3.16 in [PYTHON SOURCES]
    ");
}

#[test]
fn python_find_show_version() {
    let context =
        uv_test::test_context_with_versions!(&["3.11", "3.12"]).with_filtered_python_sources();

    // No interpreters found
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, "").arg("--show-version"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in [PYTHON SOURCES]
    ");

    // Show the first version found
    uv_snapshot!(context.filters(), context.python_find().arg("--show-version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.11.[X]
    ");

    // Request Python 3.12
    uv_snapshot!(context.filters(), context.python_find().arg("--show-version").arg("3.12"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12.[X]
    ");

    // Request Python 3.11
    uv_snapshot!(context.filters(), context.python_find().arg("--show-version").arg("3.11"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.11.[X]
    ");
}

#[test]
fn python_find_path() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_not_executable();

    context.temp_dir.child("foo").create_dir_all().unwrap();
    context.temp_dir.child("bar").touch().unwrap();

    // No interpreter in a directory
    uv_snapshot!(context.filters(), context.python_find().arg(context.temp_dir.child("foo").as_os_str()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in directory `foo`
    ");

    // No interpreter at a file
    uv_snapshot!(context.filters(), context.python_find().arg(context.temp_dir.child("bar").as_os_str()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to inspect Python interpreter from provided path at `bar`
      cause: Failed to query Python interpreter at `[TEMP_DIR]/bar`
      cause: [PERMISSION DENIED]
    ");

    // No interpreter at a file that does not exist
    uv_snapshot!(context.filters(), context.python_find().arg(context.temp_dir.child("foobar").as_os_str()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found at path `foobar`
    ");
}

#[test]
#[cfg(feature = "test-python-managed")]
fn python_find_freethreaded_313() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_python_sources()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    context
        .python_install()
        .arg("--preview")
        .arg("3.13t")
        .assert()
        .success();

    // Request Python 3.13 (without opt-in)
    uv_snapshot!(context.filters(), context.python_find().arg("3.13"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.13 in [PYTHON SOURCES]
    ");

    // Request Python 3.13t (with explicit opt-in)
    uv_snapshot!(context.filters(), context.python_find().arg("3.13t"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13+freethreaded-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");
}

#[test]
#[cfg(feature = "test-python-managed")]
fn python_find_freethreaded_314() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_python_sources()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    context
        .python_install()
        .arg("--preview")
        .arg("3.14t")
        .assert()
        .success();

    // Request Python 3.14 (without opt-in)
    uv_snapshot!(context.filters(), context.python_find().arg("3.14"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.14+freethreaded-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // Request Python 3.14t (with explicit opt-in)
    uv_snapshot!(context.filters(), context.python_find().arg("3.14t"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.14+freethreaded-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // Request Python 3.14+gil
    uv_snapshot!(context.filters(), context.python_find().arg("3.14+gil"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.14+gil in [PYTHON SOURCES]
    ");

    // Install the non-freethreaded version
    context
        .python_install()
        .arg("--preview")
        .arg("3.14")
        .assert()
        .success();

    // Request Python 3.14
    uv_snapshot!(context.filters(), context.python_find().arg("3.14"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.14-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // Request Python 3.14+gil
    uv_snapshot!(context.filters(), context.python_find().arg("3.14+gil"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.14-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");
}

#[test]
#[cfg(feature = "test-python-managed")]
#[cfg(unix)]
fn python_find_version_range_installation_key_order() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_latest_python_versions()
        .with_filtered_python_sources()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_exe_suffix();

    context.python_install().arg("3.15t").assert().success();
    context.python_install().arg("3.15").assert().success();

    // Managed installations have their own deterministic ordering.
    uv_snapshot!(context.filters(), context.python_find().arg("==3.15.*"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.15-[PLATFORM]/[INSTALL-BIN]/python3.15
    ");

    // Equally preferred search-path executables use the ordering of their queried installation
    // keys, rather than the order returned by the filesystem.
    uv_snapshot!(context.filters(), context.python_find()
        .arg("==3.15.*")
        .arg("--python-preference")
        .arg("system")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, context.bin_dir.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [BIN]/python3.15
    ");

    // Listing installed interpreters exercises the parallel query strategy within the same group.
    uv_snapshot!(context.filters(), context.python_list()
        .arg("==3.15.*")
        .arg("--only-installed")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, context.bin_dir.path())
        .env(EnvVars::UV_PYTHON_INSTALL_DIR, context.temp_dir.child("missing-managed").path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    cpython-3.15.[LATEST]-[PLATFORM]                 [BIN]/python3.15 -> managed/cpython-3.15-[PLATFORM]/[INSTALL-BIN]/python3.15
    cpython-3.15.[LATEST]+freethreaded-[PLATFORM]    [BIN]/python3.15t -> managed/cpython-3.15+freethreaded-[PLATFORM]/[INSTALL-BIN]/python3.15t
    ");

    // Interpreter metadata, rather than the executable name, determines whether a build is
    // free-threaded.
    let misleading_names = context.temp_dir.child("misleading-names");
    misleading_names.create_dir_all().unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.15t"),
        misleading_names.join("python3.15"),
    )
    .unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.15"),
        misleading_names.join("python3.15t"),
    )
    .unwrap();

    uv_snapshot!(context.filters(), context.python_find()
        .arg("==3.15.*")
        .arg("--python-preference")
        .arg("system")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, misleading_names.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/misleading-names/python3.15t
    ");

    context.python_install().arg("3.14").assert().success();

    // Preferred executable names must remain ahead of newer minor-version fallback candidates.
    let preferred_names = context.temp_dir.child("preferred-names");
    preferred_names.create_dir_all().unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.14"),
        preferred_names.join("python3"),
    )
    .unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.15"),
        preferred_names.join("python3.15"),
    )
    .unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.15t"),
        preferred_names.join("python3.15t"),
    )
    .unwrap();

    uv_snapshot!(context.filters(), context.python_find()
        .arg(">=3.14,<3.16")
        .arg("--python-preference")
        .arg("system")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, preferred_names.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/preferred-names/python3
    ");

    // Installation-key ordering must not override the order of directories on the search path.
    let first_directory = context.temp_dir.child("first");
    first_directory.create_dir_all().unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.15t"),
        first_directory.join("python3.15t"),
    )
    .unwrap();

    let second_directory = context.temp_dir.child("second");
    second_directory.create_dir_all().unwrap();
    fs_err::os::unix::fs::symlink(
        context.bin_dir.path().join("python3.15"),
        second_directory.join("python3.15"),
    )
    .unwrap();

    let search_path = std::env::join_paths([first_directory.path(), second_directory.path()])
        .expect("The test directories should form a valid search path");

    uv_snapshot!(context.filters(), context.python_find()
        .arg("==3.15.*")
        .arg("--python-preference")
        .arg("system")
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, search_path), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/first/python3.15t
    ");
}

#[test]
#[cfg(feature = "test-python-managed")]
fn python_find_prerelease_version_specifiers() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_python_sources()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    context.python_install().arg("3.13.0rc2").assert().success();
    context.python_install().arg("3.13.0rc3").assert().success();

    // `>=3.13` should allow pre-release versions
    uv_snapshot!(context.filters(), context.python_find().arg(">=3.13").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0rc3-[PLATFORM]/[INSTALL-BIN]/[PYTHON]

    ----- stderr -----
    warning: You're using a pre-release version of Python (3.13.0rc3) but a stable version is available. Use `uv python upgrade 3.13` to upgrade.
    ");

    // `>3.13.0rc2` should not match rc2
    uv_snapshot!(context.filters(), context.python_find().arg(">3.13.0rc2").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0rc3-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // `>3.13.0rc3` should not match rc3
    uv_snapshot!(context.filters(), context.python_find().arg(">3.13.0rc3"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python >3.13.0rc3 in [PYTHON SOURCES]
    ");

    // `>=3.13.0rc3` should match rc3
    uv_snapshot!(context.filters(), context.python_find().arg(">=3.13.0rc3").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0rc3-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // `<3.13.0rc3` should match rc2
    uv_snapshot!(context.filters(), context.python_find().arg("<3.13.0rc3").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0rc2-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // `<=3.13.0rc3` should match rc3
    uv_snapshot!(context.filters(), context.python_find().arg("<=3.13.0rc3").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0rc3-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // Install the stable version
    context.python_install().arg("3.13.0").assert().success();

    // `>=3.13` should prefer stable
    uv_snapshot!(context.filters(), context.python_find().arg(">=3.13").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");

    // `>3.13.0rc2` should prefer stable
    uv_snapshot!(context.filters(), context.python_find().arg(">3.13.0rc2").arg("--resolve-links"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");
}

#[test]
#[cfg(feature = "test-python-managed")]
fn python_find_prerelease_with_patch_request() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_python_keys()
        .with_filtered_python_sources()
        .with_managed_python_dirs()
        .with_filtered_python_install_bin()
        .with_filtered_python_names()
        .with_filtered_exe_suffix();

    // Install 3.13.0rc3
    context.python_install().arg("3.13.0rc3").assert().success();

    // When no `.0` patch version is included, we'll allow selection of a pre-release
    uv_snapshot!(context.filters(), context.python_find().arg("3.13"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13-[PLATFORM]/[INSTALL-BIN]/[PYTHON]

    ----- stderr -----
    warning: You're using a pre-release version of Python (3.13.0rc3) but a stable version is available. Use `uv python upgrade 3.13` to upgrade.
    ");

    // When `.0` is explicitly included, we will require a stable release
    uv_snapshot!(context.filters(), context.python_find().arg("3.13.0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.13.0 in [PYTHON SOURCES]
    ");

    // Install 3.13.0 stable
    context.python_install().arg("3.13.0").assert().success();

    uv_snapshot!(context.filters(), context.python_find().arg("3.13.0"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/managed/cpython-3.13.0-[PLATFORM]/[INSTALL-BIN]/[PYTHON]
    ");
}

#[test]
fn python_find_equal() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    uv_snapshot!(context.filters(), context.python_find().arg("==3.11"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    "###);

    uv_snapshot!(context.filters(), context.python_find().arg("==3.12"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    "###);
}

/// Test that `UV_PYTHON_SEARCH_PATH` overrides `PATH` for Python discovery.
#[test]
fn python_find_search_path() {
    let context =
        uv_test::test_context_with_versions!(&["3.11", "3.12"]).with_filtered_python_sources();

    // When `UV_PYTHON_SEARCH_PATH` is empty, no interpreters are found
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, ""), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found in [PYTHON SOURCES]
    ");

    // When `UV_PYTHON_SEARCH_PATH` is set, it is used instead of `PATH`
    uv_snapshot!(context.filters(), context.python_find(), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.11]
    ");

    // Expose only the second fixture (Python 3.12). Parent directories may also contain `3.12`.
    let python_3_12_dir = std::env::split_paths(&context.python_path())
        .nth(1)
        .expect("Python 3.12 should be the second fixture");
    let python_path_3_12_only =
        std::env::join_paths([python_3_12_dir]).expect("Expected a valid Python search path");
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, python_path_3_12_only.as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");

    // We can use `UV_PYTHON_SEARCH_PATH` to control the order of Python versions
    let reversed_path = std::env::join_paths(
        std::env::split_paths(&context.python_path())
            .collect::<Vec<_>>()
            .into_iter()
            .rev(),
    )
    .unwrap();
    uv_snapshot!(context.filters(), context.python_find().env(EnvVars::UV_PYTHON_SEARCH_PATH, reversed_path.as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTHON-3.12]
    ");
}

/// When `requires-python` constrains to a minor version, we should find the correct interpreter
/// even when only a version-specific executable (e.g., `python3.12`) is available.
///
/// This is a regression test for <https://github.com/astral-sh/uv/issues/9695>.
#[test]
#[cfg(unix)]
fn python_find_project_requires_python_minor_range() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);

    // Set up a directory where the Python 3.12 executable is named `python3.12` (not `python3`).
    // This simulates the scenario from the original issue where `python3` points to a different
    // version and only `python3.12` is available for the desired version.
    let child = context.temp_dir.child("child");
    child.create_dir_all().unwrap();

    let python_3_12 = &context.python_versions.last().unwrap().1;
    fs_err::os::unix::fs::symlink(python_3_12, child.join("python3.12")).unwrap();

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = "==3.12"
        dependencies = []
    "#})
        .unwrap();

    // Without the `==` special-casing, this would only search for `python3` and `python`,
    // missing the `python3.12` executable entirely.
    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, child.path()), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/python3.12

    ----- stderr -----
    warning: The resolved Python interpreter (Python 3.12.[X]) is incompatible with the project's Python requirement: `==3.12` (from `project.requires-python`)
    "#);

    pyproject_toml
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = "==3.12.*"
        dependencies = []
    "#})
        .unwrap();

    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, child.path()), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/python3.12
    "#);

    pyproject_toml
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = "~=3.12.0"
        dependencies = []
    "#})
        .unwrap();

    uv_snapshot!(context.filters(), context.python_find()
        .env(EnvVars::UV_PYTHON_SEARCH_PATH, child.path()), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [TEMP_DIR]/child/python3.12
    "#);
}
