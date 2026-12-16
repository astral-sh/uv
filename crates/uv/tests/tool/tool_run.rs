#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use assert_cmd::prelude::*;
use assert_fs::prelude::*;
#[cfg(unix)]
use fs_err::{metadata, set_permissions};
use indoc::{formatdoc, indoc};
use insta::assert_snapshot;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;
use uv_cache::{Cache, CacheBucket, WheelCache};
use uv_pep508::VerbatimUrl;
use uv_static::EnvVars;
use uv_test::packse::{PackseServer, WheelBuilder};
use uv_test::{copy_dir_ignore, site_packages_path, uv_snapshot, venv_bin_path};

#[test]
fn tool_run_args() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();
    let context = context
        .with_filter((
            r"Usage: uv(?:\.exe)? tool run \[OPTIONS\] (?s:.*?)(\n----- stderr -----|$)",
            "[UV TOOL RUN HELP]$1",
        ))
        .with_filter((
            r"usage: pytest \[options\] (?s:.*?)(\n----- stderr -----|$)",
            "[PYTEST HELP]$1",
        ));

    // We treat arguments before the command as uv tool run arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--help")
        .arg("pytest"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Run a command provided by a Python package

    [UV TOOL RUN HELP]");

    // We don't treat arguments after the command as uv tool run arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest")
        .arg("--help"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [PYTEST HELP]
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
    ");

    // Can use `--` to separate uv arguments from the command arguments.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");
}

#[test]
fn tool_run_at_version() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest@8.0.0")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.0.0

    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.0.0
    ");

    // Empty versions are just treated as package and command names
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest@")
        .arg("--version"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: `pytest@`
      cause: Expected URL
             pytest@
                    ^
    ");

    // Invalid versions are just treated as package and command names
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest@invalid")
        .arg("--version"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to resolve tool requirement
      cause: Distribution not found at: file://[TEMP_DIR]/invalid
    ");

    let filters = context
        .filters()
        .into_iter()
        .chain([(
            // The error message is different on Windows
            "cause: program not found",
            "cause: No such file or directory (os error 2)",
        )])
        .collect::<Vec<_>>();

    // When `--from` is used, `@` is not treated as a version request
    uv_snapshot!(filters, context.tool_run()
        .arg("--from")
        .arg("pytest")
        .arg("pytest@8.0.0")
        .arg("--version"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
    An executable named `pytest@8.0.0` is not provided by package `pytest`.
    The following executables are available:
    - py.test
    - pytest
    ");
}

#[test]
fn tool_run_no_binary_package_env_var() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let links = context.workspace_root.join("test/links");

    // Only a wheel is available, so a fresh resolution must fail.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-index", "--find-links"])
        .arg(links)
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "simple-launcher")
        .arg("simple_launcher"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because simple-launcher==0.1.0 has no source distribution and only simple-launcher==0.1.0 is available, we can conclude that all versions of simple-launcher cannot be used.
             And because you require simple-launcher, we can conclude that your requirements are unsatisfiable.

    hint: A source distribution is required for `simple-launcher` because using pre-built wheels is disabled for `simple-launcher` (i.e., with `--no-binary-package simple-launcher`)
    ");
}

#[test]
fn tool_run_from_version() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("pytest==8.0.0")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.0.0

    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.0.0
    ");
}

#[test]
fn tool_run_constraints() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();

    let constraints_txt = context.temp_dir.child("constraints.txt");
    constraints_txt.write_str("pluggy<1.4.0").unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--constraints")
        .arg("constraints.txt")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.0.2

    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.3.0
     + pytest==8.0.2
    ");
}

#[test]
fn tool_run_overrides() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();

    let overrides_txt = context.temp_dir.child("overrides.txt");
    overrides_txt.write_str("pluggy<1.4.0").unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--overrides")
        .arg("overrides.txt")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.3.0
     + pytest==8.1.1
    ");
}

#[test]
fn tool_run_suggest_valid_commands() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
    .arg("--from")
    .arg("black")
    .arg("orange"), @"
    exit_code: 1 (failure)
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
    An executable named `orange` is not provided by package `black`.
    The following executables are available:
    - black
    - blackd
    ");

    uv_snapshot!(context.filters(), context.tool_run()
    .arg("fastapi-cli"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + fastapi-cli==0.0.1
     + importlib-metadata==1.7.0
     + zipp==3.18.1
    Package `fastapi-cli` does not provide any executables.
    ");
}

#[test]
fn tool_run_warn_executable_not_in_from() {
    // FastAPI 0.111.1 relies on fastapi-cli for the executable. Starting in 0.112.0,
    // FastAPI provides its own.
    let context = uv_test::test_context!("3.12")
        .with_exclude_newer("2024-05-04T00:00:00Z")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    let context = context
        .with_filter(("\\+ uvloop(.+)\n ", ""))
        // Strip off the `fastapi` command output.
        .with_filter(("(?s)fastapi` instead.*", "fastapi` instead."));

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--exclude-newer-package")
        .arg("fastapi=2024-07-16T00:00:00Z")
        .arg("--from")
        .arg("fastapi")
        .arg("fastapi"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 33 packages in [TIME]
    Prepared 33 packages in [TIME]
    Installed 33 packages in [TIME]
     + annotated-types==0.6.0
     + anyio==4.3.0
     + certifi==2024.2.2
     + click==8.1.7
     + dnspython==2.6.1
     + email-validator==2.1.1
     + fastapi==0.111.1
     + fastapi-cli==0.0.2
     + h11==0.14.0
     + httpcore==1.0.5
     + httptools==0.6.1
     + httpx==0.27.0
     + idna==3.7
     + jinja2==3.1.3
     + markdown-it-py==3.0.0
     + markupsafe==2.1.5
     + mdurl==0.1.2
     + pydantic==2.7.1
     + pydantic-core==2.18.2
     + pygments==2.17.2
     + python-dotenv==1.0.1
     + python-multipart==0.0.9
     + pyyaml==6.0.1
     + rich==13.7.1
     + shellingham==1.5.4
     + sniffio==1.3.1
     + starlette==0.37.2
     + typer==0.12.3
     + typing-extensions==4.11.0
     + uvicorn==0.29.0
     + watchfiles==0.21.0
     + websockets==12.0
    warning: An executable named `fastapi` is not provided by package `fastapi` but is available via the dependency `fastapi-cli`.
      hint: Consider using `uv tool run --from fastapi-cli fastapi` instead.
    ");
}

#[test]
fn tool_run_warn_multiple_executable_providers() -> Result<()> {
    let index = PackseServer::from_inline_toml(indoc! {r#"
        [packages.demo.versions."1.0.0"]
        requires = ["provider-a", "provider-b"]

        [packages.provider-a.versions."1.0.0"]
        entry_points = ["shared"]

        [packages.provider-b.versions."1.0.0"]
        entry_points = ["shared"]
    "#})?;
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        // Either provider can install its copy of the script last.
        .with_filter((r"Hello from provider-[ab]!", "Hello from [PROVIDER]!"));

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--index-url")
        .arg(index.index_url())
        .arg("--from")
        .arg("demo")
        .arg("shared"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from [PROVIDER]!

    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + demo==1.0.0
     + provider-a==1.0.0
     + provider-b==1.0.0
    warning: An executable named `shared` is not provided by package `demo` but is available via the following dependencies:
             - provider-a
             - provider-b
      hint: Consider using `uv tool run --from PKG shared` instead.
    ");

    Ok(())
}

#[test]
fn tool_run_from_install() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    // Install `black` at a specific version.
    context
        .tool_install()
        .arg("black==24.1.0")
        .assert()
        .success();

    // Verify that `tool run black` uses the already-installed version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.1.0 (compiled: yes)
    Python (CPython) 3.12.[X]
    ");

    // Verify that `--isolated` uses an isolated environment.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--isolated")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");

    // Verify that `tool run black` at a different version installs the new version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("black@24.1.1")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.1.1 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.1.1
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");

    // Verify that `--with` installs a new version.
    // TODO(charlie): This could (in theory) layer the `--with` requirements on top of the existing
    // environment.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("iniconfig")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + iniconfig==2.0.0
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");

    // Verify that `tool run black` at a different version (via `--from`) installs the new version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("black==24.2.0")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.2.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.2.0
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");
}

#[test]
fn tool_run_from_install_constraints() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    // Install `flask` at a specific version.
    context
        .tool_install()
        .arg("flask==3.0.0")
        .assert()
        .success();

    // Verify that `tool run flask` uses the already-installed version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.0
    Werkzeug 3.0.1
    ");

    // Verify that `tool run flask` with a compatible constraint uses the already-installed version.
    context
        .temp_dir
        .child("constraints.txt")
        .write_str("werkzeug<4.0.0")
        .unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--constraints")
        .arg("constraints.txt")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.0
    Werkzeug 3.0.1
    ");

    // Verify that `tool run flask` with an incompatible constraint installs a new version.
    context
        .temp_dir
        .child("constraints.txt")
        .write_str("werkzeug<3.0.0")
        .unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--constraints")
        .arg("constraints.txt")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 2.3.3
    Werkzeug 2.3.8

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==2.3.3
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==2.3.8
    ");

    // Verify that `tool run flask` with a compatible override uses the already-installed version.
    context
        .temp_dir
        .child("override.txt")
        .write_str("werkzeug==3.0.1")
        .unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--override")
        .arg("override.txt")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.0
    Werkzeug 3.0.1
    ");

    // Verify that `tool run flask` with an incompatible override installs a new version.
    context
        .temp_dir
        .child("override.txt")
        .write_str("werkzeug==3.0.0")
        .unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--override")
        .arg("override.txt")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.0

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
     + werkzeug==3.0.0
    ");

    // Verify that an override that enables a new extra also invalidates the environment.
    context
        .temp_dir
        .child("override.txt")
        .write_str("flask[dotenv]")
        .unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--override")
        .arg("override.txt")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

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
     + python-dotenv==1.0.1
     + werkzeug==3.0.1
    ");
}

/// The requested wheel can be installed even if the installed metadata is
/// unreadable. A repeated flag can normalize to the same settings as the receipt.
#[test]
fn tool_run_ignores_incompatible_environment() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build-package", "unused"])
        .arg(&wheel)
        .assert()
        .success();

    let site_packages = site_packages_path(
        &context.temp_dir.join("tools/simple-launcher"),
        "python3.12",
    );
    fs_err::write(
        site_packages.join("simple_launcher-0.1.0.dist-info/uv_build.json"),
        "invalid",
    )?;

    // Looking up this name again could select a different tool. Report the
    // metadata error even though the environment adds a restriction.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build-package", "unused"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "other")
        .arg("simple_launcher"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read metadata from: [TEMP_DIR]/tools/simple-launcher/[PYTHON-LIB]/site-packages/simple_launcher-0.1.0.dist-info
      cause: expected value at line 1 column 1
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--link-mode", "copy", "--from"])
        .arg(&wheel)
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + simple-launcher==0.1.0 (from file://[WORKSPACE]/test/links/simple_launcher-0.1.0-py3-none-any.whl)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build", "--from"])
        .arg(&wheel)
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + simple-launcher==0.1.0 (from file://[WORKSPACE]/test/links/simple_launcher-0.1.0-py3-none-any.whl)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .args(["--no-build-package", "unused", "--no-build-package", "unused"])
        .arg("--from")
        .arg(wheel)
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + simple-launcher==0.1.0 (from file://[WORKSPACE]/test/links/simple_launcher-0.1.0-py3-none-any.whl)
    ");
    Ok(())
}

/// Resolving a private tool by name can select a different distribution.
/// A project whose dependencies are installed still permits reuse.
#[test]
fn tool_run_reuses_local_tool_with_project() -> Result<()> {
    let context = uv_test::test_context!("3.13").with_tool_dirs();
    let links = context.workspace_root.join("test/links");
    context
        .tool_install()
        .args(["--offline", "--with"])
        .arg(links.join("basic_package-0.1.0-py3-none-any.whl"))
        .arg(links.join("simple_launcher-0.1.0-py3-none-any.whl"))
        .assert()
        .success();
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = ["basic-package"]
    "#})?;

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--with-requirements", "pyproject.toml"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
    Ok(())
}

/// A script can override the tool itself even if it has no dependencies.
#[test]
fn tool_run_respects_script_overrides() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build-package", "unused"])
        .arg(&wheel)
        .assert()
        .success();
    context.temp_dir.child("script.py").write_str(indoc! {r#"
        # /// script
        # dependencies = []
        # [tool.uv]
        # override-dependencies = ["simple-launcher==99.0.0"]
        # ///
    "#})?;

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--with-requirements", "script.py"])
        .arg("--from")
        .arg(wheel)
        .arg("simple_launcher"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because simple-launcher was not found in the cache and you require simple-launcher==99.0.0, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because the network was disabled. When the network is disabled, registry packages may only be read from the cache.
    ");
    Ok(())
}

/// Relaxing a build restriction still requires resolving the dependencies
/// of a project passed with `--with-requirements`.
#[test]
fn tool_run_resolves_project_dependencies() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build-package", "unused"])
        .arg(&wheel)
        .assert()
        .success();
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = ["missing-dep"]
    "#})?;

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--with-requirements", "pyproject.toml"])
        .arg("--from")
        .arg(wheel)
        .arg("simple_launcher"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because missing-dep was not found in the cache and project depends on missing-dep, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because the network was disabled. When the network is disabled, registry packages may only be read from the cache.
    ");
    Ok(())
}

/// An empty project cannot change the source of a directly installed wheel.
/// Resolving its name again would require an index.
#[test]
fn tool_run_reuses_direct_wheel_with_empty_project() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-sources-package", "other"])
        .arg(wheel)
        .assert()
        .success();
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = []
    "#})?;

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--with-requirements", "pyproject.toml"])
        .args(["--no-sources-package", "other"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "simple-launcher")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
    Ok(())
}

/// A project passed with `--with-requirements` can select the tool via `tool.uv.sources`.
/// The original direct URL does not pin a later request by name through the project.
#[test]
fn tool_run_with_project_source_exclusion() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = "simple_launcher-0.1.0-py3-none-any.whl";
    fs_err::copy(
        context.workspace_root.join("test/links").join(wheel),
        context.temp_dir.child(wheel),
    )?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = ["simple-launcher"]

        [tool.uv.sources]
        simple-launcher = { path = "simple_launcher-0.1.0-py3-none-any.whl" }
    "#})?;
    context
        .tool_install()
        .arg("--offline")
        .arg(wheel)
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--with-requirements", "pyproject.toml"])
        .args(["--no-sources-package", "simple-launcher"])
        .arg("simple_launcher"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot reuse the installed tool `simple-launcher` with the requested source exclusions. Use `--from` to specify its source or `--isolated` to resolve it by name
    ");
    Ok(())
}

/// The inactive URL remains in the receipt even though the project supplied
/// the wheel. It cannot justify reuse when the project is omitted.
#[test]
fn tool_run_ignores_inactive_archive() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = "simple_launcher-0.1.0-py3-none-any.whl";
    fs_err::copy(
        context.workspace_root.join("test/links").join(wheel),
        context.temp_dir.child(wheel),
    )?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = ["simple-launcher"]

        [tool.uv.sources]
        simple-launcher = { path = "simple_launcher-0.1.0-py3-none-any.whl" }
    "#})?;
    context
        .tool_install()
        .args(["--offline", "--with-requirements", "pyproject.toml"])
        // The marker excludes the explicit wheel, so the project supplies the tool.
        .arg("simple-launcher @ https://example.com/simple_launcher-0.1.0-py3-none-any.whl ; python_version < '1'")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-sources-package", "simple-launcher"])
        .arg("simple_launcher"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot reuse the installed tool `simple-launcher` with the requested source exclusions. Use `--from` to specify its source or `--isolated` to resolve it by name
    ");
    Ok(())
}

/// Editable installs are allowed under `--no-build`, so the same flag
/// must allow `uvx` to run the installed tool offline.
#[test]
fn tool_run_reuses_editable_with_no_build() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    context
        .tool_install()
        .args(["--no-build", "--editable"])
        .arg(context.workspace_root.join("test/packages/flit_editable"))
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build", "flit-editable"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello world!
    ");
}

/// `--no-build` allows wheels built from an sdist on an earlier invocation.
/// The build record alone must not prevent reuse once the wheel is installed.
#[test]
fn tool_run_reuses_cached_build_with_no_build() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    context
        .build()
        .args(["--sdist", "--python", "3.12", "--out-dir", "."])
        .arg(context.workspace_root.join("test/packages/flit_editable"))
        .assert()
        .success();
    let archive = "flit_editable-0.1.0.tar.gz";
    context.pip_install().arg(archive).assert().success();
    context
        .tool_install()
        .args(["--offline", "--no-build", archive])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build", "flit-editable"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello world!
    ");
}

/// A restriction on a build dependency can prevent a fresh build without
/// preventing execution of the installed tool.
#[test]
fn tool_run_checks_build_dependencies() -> Result<()> {
    let context = uv_test::test_context!("3.13")
        .with_tool_dirs()
        .with_env(EnvVars::UV_NO_SOURCES_PACKAGE, "other")
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .with_env(EnvVars::UV_NO_BUILD_PACKAGE, "b");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        no-build-package = ["c", "b"]
        no-binary-package = ["c"]
        no-sources-package = ["second", "other"]
    "#})?;
    let project = context.temp_dir.child("tool");
    project.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "simple-launcher"
        version = "0.1.0"

        [build-system]
        requires = ["basic-package"]
        build-backend = "backend"
        backend-path = ["."]

        [tool.uv.sources]
        basic-package = { path = "basic_package-0.1.0-py3-none-any.whl" }
    "#})?;
    let links = context.workspace_root.join("test/links");
    let dependency = "basic_package-0.1.0-py3-none-any.whl";
    fs_err::copy(links.join(dependency), project.child(dependency))?;
    let launcher = "simple_launcher-0.1.0-py3-none-any.whl";
    fs_err::copy(links.join(launcher), project.child(launcher))?;
    project.child("backend.py").write_str(indoc! {r#"
        import shutil
        from pathlib import Path

        def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
            wheel = Path(__file__).with_name("simple_launcher-0.1.0-py3-none-any.whl")
            shutil.copy(wheel, wheel_directory)
            return wheel.name
    "#})?;
    context
        .tool_install()
        .args(["--offline", "./tool"])
        .args(["--no-build-package", "a"])
        .args(["--no-sources-package", "unused"])
        .assert()
        .success();

    // An older updater sees only the list in `tool.options`.
    let mut receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["options"]["no-sources-package"].to_string(), @r#"["unused", "second", "other"]"#);

    // The environment puts `b` first, but the restrictions match the receipt.
    // Neither policy allows `c`, which the tool doesn't need.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build-package", "a"])
        .args(["--no-sources-package", "unused"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    // Older installers record the source directory in `direct_url.json`
    // without writing a build record.
    let site_packages = site_packages_path(
        &context.temp_dir.join("tools/simple-launcher"),
        "python3.13",
    );
    fs_err::remove_file(site_packages.join("simple_launcher-0.1.0.dist-info/uv_build.json"))?;

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--isolated", "--from", "./tool"])
        .args(["--no-build-package", "a"])
        .args(["--no-sources-package", "unused"])
        .args(["--no-binary-package", "basic-package"])
        .arg("simple_launcher"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `simple-launcher @ file://[TEMP_DIR]/tool`
      cause: Failed to install requirements from `build-system.requires`
      cause: A path dependency points to a wheel which conflicts with `--no-binary`: file://[TEMP_DIR]/tool/basic_package-0.1.0-py3-none-any.whl
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--from", "./tool"])
        .args(["--no-build-package", "a"])
        .args(["--no-sources-package", "unused", "--no-sources-package", "basic-package"])
        .arg("simple_launcher"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to build `simple-launcher @ file://[TEMP_DIR]/tool`
      cause: Failed to resolve requirements from `build-system.requires`
      cause: No solution found when resolving: `basic-package`
      cause: Because basic-package was not found in the cache and you require basic-package, we can conclude that your requirements are unsatisfiable.

    hint: Packages were unavailable because the network was disabled. When the network is disabled, registry packages may only be read from the cache.
    ");

    // A no-op upgrade can record a conflict for a build dependency
    // without replacing the tool built with that dependency's wheel.
    let tool = receipt["tool"]
        .as_table_mut()
        .context("missing tool table")?;
    tool.insert(
        "build-conflicts".to_string(),
        toml::Value::try_from(["basic-package"])?,
    );
    tool["options"]
        .as_table_mut()
        .context("missing options table")?
        .insert("no-binary".to_string(), toml::Value::Boolean(true));
    context
        .temp_dir
        .child("tools/simple-launcher/uv-receipt.toml")
        .write_str(&toml::to_string(&receipt)?)?;

    // The conflict changes the next build, but this invocation needs no build.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--from", "./tool"])
        .args(["--no-binary", "--no-build-package", "a", "--no-build-package", "c"])
        .args(["--no-sources-package", "unused"])
        .arg("simple_launcher"), @r"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// An upgrade can require source exclusions for build dependencies even
/// when the current invocation can reuse a tool without installer metadata.
#[test]
fn tool_run_without_installer_metadata() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_NO_SOURCES_PACKAGE, "other");
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-installer-metadata"])
        .args(["--no-sources-package", "unused"])
        .arg(wheel)
        .assert()
        .success();

    // An older updater sees only the list in `tool.options`.
    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["options"]["no-sources-package"].to_string(), @r#"["unused", "other"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-binary-package", "basic-package"])
        .args(["--no-sources-package", "unused"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// Repeating CLI or config restrictions in the environment still matches the tool's receipt.
#[test]
fn tool_run_reuses_matching_package_restrictions() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        no-build-package = ["d"]
        no-binary-package = ["e"]
        no-sources-package = ["f"]
    "#})?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .args(["--no-build-package", "a", "--no-binary-package", "b"])
        .args(["--no-sources-package", "c"])
        .arg(wheel)
        .assert()
        .success();

    // Without the installed tool, resolving the name requires the cache or network.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .args(["--no-build-package", "a", "--no-binary-package", "b"])
        .args(["--no-sources-package", "c"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a d")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "b e")
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "c f")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// Global flags make the package lists inactive. Extra environment names shouldn't force
/// `uvx` to look up the installed tool on an index.
#[test]
fn tool_run_reuses_inactive_package_restrictions() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .args(["--no-build", "--no-build-package", "a"])
        .args(["--binary", "--no-binary-package", "b"])
        .arg(wheel)
        .assert()
        .success();

    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher", "--no-sources"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "c")
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["options"]["no-sources-package"].to_string(), @r#"["c"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .args(["--no-build", "--no-build-package", "a"])
        .args(["--binary", "--no-binary-package", "b"])
        .args(["--no-sources", "--no-sources-package", "c"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "d")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "e")
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "f")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// Only the receipt names `a` as wheel-only. The upgrade makes it an
/// exception to `--no-build`. Older versions of `uvx` still expect both lists.
#[test]
fn tool_run_reuses_receipt_override() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build", "--no-build-package", "a"])
        .arg(wheel)
        .assert()
        .success();

    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher", "--no-binary-package", "a"])
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    assert!(receipt["tool"].get("build-overrides").is_none());
    assert_snapshot!(options["no-build-package"].to_string(), @r#"["a"]"#);
    assert_snapshot!(options["no-binary-package"].to_string(), @r#"["a"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build"])
        .args(["--no-binary-package", "a", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    // The earlier command changed the receipt alone. A new environment
    // restriction on `a` must still apply on a later upgrade.
    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a")
        .assert()
        .success();
    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["build-conflicts"].to_string(), @r#"["a"]"#);

    Ok(())
}

/// A no-op upgrade must not duplicate a restriction in the receipt when the environment
/// repeats it. The order of the flags passed to `uvx` doesn't affect package selection.
#[test]
fn tool_run_reuses_package_restrictions_after_upgrade() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .args([
            "--no-build-package",
            "simple-launcher",
            "--no-binary-package",
            "d",
        ])
        .args(["--no-sources-package", "f"])
        .arg(wheel)
        .assert()
        .success();

    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .args(["--no-build-package", "z", "--no-binary-package", "y"])
        .args(["--no-sources-package", "x"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "simple-launcher")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "d")
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "f")
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    // Older versions of `uvx` compare the lists in input order.
    assert_snapshot!(options["no-build-package"].to_string(), @r#"["z", "simple-launcher"]"#);
    assert_snapshot!(options["no-binary-package"].to_string(), @r#"["y", "d"]"#);
    assert_snapshot!(options["no-sources-package"].to_string(), @r#"["x", "f"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .args(["--no-build-package", "simple-launcher", "--no-build-package", "z"])
        .args(["--no-binary-package", "d", "--no-binary-package", "y"])
        .args(["--no-sources-package", "f", "--no-sources-package", "x"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
    Ok(())
}

/// Older versions of `uvx` compare the exact upgrade inputs, even when a
/// global option makes the package list inactive.
#[test]
fn tool_run_reuses_upgraded_package_lists() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build-package", "a"])
        .args(["--no-binary-package", "b"])
        .args(["--no-sources", "--no-sources-package", "e"])
        .arg(wheel)
        .assert()
        .success();

    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        no-build-package = ["c"]
        no-binary-package = ["d"]
        no-sources-package = ["f"]
    "#})?;
    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "x")
        .args(["--binary", "--no-binary-package", "y"])
        .args(["--no-sources-package", "z"])
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    assert_snapshot!(options["no-build-package"].to_string(), @r#"["x", "a", "c"]"#);
    assert_snapshot!(options["no-binary-package"].to_string(), @r#"["y", "b", "d"]"#);
    assert_snapshot!(options["no-sources-package"].to_string(), @r#"["z", "e", "f"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .args(["--no-build-package", "x", "--no-build-package", "a"])
        .args(["--binary", "--no-binary-package", "y", "--no-binary-package", "b"])
        .args(["--no-sources", "--no-sources-package", "z", "--no-sources-package", "e"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// A configured reset and an absent build ban both permit builds when no named
/// restrictions remain. `uvx` should reuse the installed tool in either case.
#[test]
fn tool_run_reuses_equivalent_build_defaults() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml");
    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-build = false")?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build-package", "dep"])
        .arg(wheel)
        .assert()
        .success();
    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher", "--no-binary-package", "dep"])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-binary-package", "dep"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "dep")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// A no-op upgrade can override a saved reset. With the same package rules, `uvx`
/// should run the local tool without looking up its name on an index.
#[test]
fn tool_run_reuses_package_overrides_after_upgrade() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml");
    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-binary = false")?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--build"])
        .arg(wheel)
        .assert()
        .success();

    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .args(["--no-build-package", "simple-launcher"])
        .args(["--no-binary-package", "dep"])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .args(["--no-build-package", "simple-launcher"])
        .args(["--no-binary-package", "dep"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    // The next upgrade has no CLI flags to override the saved resets.
    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .assert()
        .success();
    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    // Older updaters must still see the resets in `[tool.options]`.
    assert_eq!(options["no-build"].as_bool(), Some(false));
    assert_eq!(options["no-binary"].as_bool(), Some(false));
    assert_eq!(receipt["tool"]["reset-no-build"].as_bool(), Some(true));
    assert_eq!(receipt["tool"]["reset-no-binary"].as_bool(), Some(true));
    assert_snapshot!(options["no-build-package"].to_string(), @r#"["simple-launcher"]"#);
    assert_snapshot!(options["no-binary-package"].to_string(), @r#"["dep"]"#);

    Ok(())
}

/// Older receipts can name a package under a global wheel ban even when the
/// user explicitly required a wheel for that package.
#[test]
fn tool_run_reuses_legacy_build_exception() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        no-binary = true
        no-binary-package = ["simple-launcher"]
    "#})?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .args(["--offline", "--no-build-package", "simple-launcher"])
        .arg(wheel)
        .assert()
        .success();

    // Receipts written before named overrides have only the original package lists.
    let mut receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let tool = receipt["tool"]
        .as_table_mut()
        .context("missing tool table")?;
    tool.remove("build-overrides");
    tool.remove("explicit-no-build-package");
    context
        .temp_dir
        .child("tools/simple-launcher/uv-receipt.toml")
        .write_str(&toml::to_string(&receipt)?)?;
    context
        .tool_upgrade()
        .args(["--no-config", "--offline", "simple-launcher"])
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    assert_snapshot!(options["no-binary-package"].to_string(), @r#"["simple-launcher"]"#);
    assert_snapshot!(options["no-build-package"].to_string(), @r#"["simple-launcher"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-binary"])
        .args(["--no-build-package", "simple-launcher"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    // The old receipt can select a wheel without granting an exception to
    // a new restriction from the environment.
    context
        .tool_upgrade()
        .args(["--no-config", "--offline", "simple-launcher"])
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "simple-launcher")
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["build-conflicts"].to_string(), @r#"["simple-launcher"]"#);

    // The upgrade changed the saved rules but left the wheel installed.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--no-config", "--offline", "--no-cache", "--no-binary", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// The CLI overrides the file's reset. Record the resulting conflict for
/// future upgrades without requiring a new installation to run the tool.
#[test]
fn tool_run_reuses_cli_build_default() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .with_env(EnvVars::UV_NO_BUILD_PACKAGE, "other")
        .with_env(EnvVars::UV_NO_BINARY_PACKAGE, "dep");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        no-build = false
        no-build-package = ["dep"]
    "#})?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-build", "--no-binary-package", "approved"])
        .arg(wheel)
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["build-conflicts"].to_string(), @r#"["dep"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-build"])
        .args(["--no-binary-package", "approved", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// Older versions of `uvx` distinguish an empty list from a missing option.
/// With no other options, the empty list is the only reason to write the table.
#[test]
fn tool_run_reuses_empty_source_list() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml");
    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-sources-package = []")?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .arg(wheel)
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["options"]["no-sources-package"].to_string(), @"[]");

    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    assert_snapshot!(receipt["tool"]["options"]["no-sources-package"].to_string(), @"[]");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// Older versions of `uvx` expect the CLI list in `tool.options` even when
/// the environment excludes other packages. Upgrades still need both lists.
#[test]
fn tool_run_reuses_additional_source_exclusions() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args(["--offline", "--no-sources-package", "a"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "b simple-launcher")
        .arg(wheel)
        .assert()
        .success();

    context
        .tool_upgrade()
        .args(["--offline", "simple-launcher"])
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let tool = &receipt["tool"];
    assert_snapshot!(tool["options"]["no-sources-package"].to_string(), @r#"["a"]"#);
    assert_snapshot!(tool["additional-source-exclusions"].to_string(), @r#"["b", "simple-launcher"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-sources-package", "a"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "b simple-launcher")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// Older updaters read only `tool.options`, so an exclusion for an installed
/// dependency must be visible there even when it came from the environment.
#[test]
fn tool_run_reuses_installed_source_exclusion() -> Result<()> {
    let context = uv_test::test_context!("3.13").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    let dependency = context
        .workspace_root
        .join("test/links/basic_package-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--with")
        .arg(dependency)
        .args(["--offline", "--no-sources-package", "a"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "basic-package")
        .arg(wheel)
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    assert_snapshot!(options["no-sources-package"].to_string(), @r#"["a", "basic-package"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-sources-package", "a"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "basic-package")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// A project can select a private index for the tool even when the command
/// and its receipt list only the public index.
#[test]
fn tool_run_project_index() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let public = PackseServer::from_inline_toml(indoc! {r#"
        [packages.simple-launcher.versions."1.0"]
        entry_points = ["simple_launcher"]
        sdist = false
    "#})?;
    let private = PackseServer::from_inline_toml(indoc! {r#"
        [packages.simple-launcher.versions."2.0"]
        entry_points = ["simple_launcher"]
        sdist = false
    "#})?;
    context
        .temp_dir
        .child("project/pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        dependencies = ["simple-launcher"]

        [tool.uv.sources]
        simple-launcher = {{ index = "private" }}

        [[tool.uv.index]]
        name = "private"
        url = "{}"
        explicit = true
    "#, private.index_url()})?;
    context
        .tool_install()
        .arg("--index-url")
        .arg(public.index_url())
        .args(["--with-requirements", "project/pyproject.toml"])
        .arg("simple-launcher")
        .assert()
        .success();
    let site_packages = site_packages_path(
        &context.temp_dir.join("tools/simple-launcher"),
        "python3.12",
    );
    assert!(site_packages.join("simple_launcher-2.0.dist-info").is_dir());

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--no-cache", "--index-url"])
        .arg(public.index_url())
        .args(["--no-sources-package", "simple-launcher", "simple_launcher"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot reuse the installed tool `simple-launcher` with the requested source exclusions. Use `--from` to specify its source or `--isolated` to resolve it by name
    ");
    Ok(())
}

/// Resolving the same tool again would discard the dependency supplied by
/// `--with` and install the other `basic-package` wheel from the index.
#[test]
fn tool_run_keeps_direct_dependency_source() -> Result<()> {
    let context = uv_test::test_context!("3.13").with_tool_dirs();
    let index = PackseServer::from_inline_toml(indoc! {r#"
        [packages.simple-launcher.versions."1.0"]
        entry_points = ["simple_launcher"]
        requires = ["basic-package"]
        sdist = false

        [packages.basic-package.versions."0.1.0"]
        sdist = false
    "#})?;
    let (dependency, wheel) = WheelBuilder::new(&"basic-package".parse()?, &"1.0".parse()?).build();
    context.temp_dir.child(&dependency).write_binary(&wheel)?;
    context
        .tool_install()
        .arg("--index-url")
        .arg(index.index_url())
        .args(["--no-sources-package", "a"])
        .args(["--with", &dependency, "simple-launcher"])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--no-cache", "--index-url"])
        .arg(index.index_url())
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "b")
        .args(["--no-sources-package", "a", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from simple-launcher!
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--no-cache", "--index-url"])
        .arg(index.index_url())
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "basic-package")
        .args(["--no-sources-package", "a", "simple_launcher"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot reuse the installed tool `simple-launcher` with the requested source exclusions. Use `--from` to specify its source or `--isolated` to resolve it by name
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--no-cache", "--index-url"])
        .arg(index.index_url())
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "basic-package")
        .args(["--no-sources-package", "a", "--isolated", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from simple-launcher!

    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + basic-package==0.1.0
     + simple-launcher==1.0
    ");
    Ok(())
}

/// An override can install a direct wheel even though the receipt lists
/// the tool itself by name.
#[test]
fn tool_run_checks_installed_tool_source() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .temp_dir
        .child("overrides.txt")
        .write_str(&format!("simple-launcher @ {}\n", wheel.display()))?;
    context
        .tool_install()
        .args(["--offline", "--overrides", "overrides.txt"])
        .arg("simple-launcher")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-binary-package", "simple-launcher"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
    Ok(())
}

/// A change to build flags alone must not replace a directly installed
/// tool with a different wheel of the same name from `--find-links`.
#[test]
fn tool_run_does_not_resolve_direct_tool_by_name() -> Result<()> {
    let context = uv_test::test_context!("3.13").with_tool_dirs();
    let links = context.workspace_root.join("test/links");
    let (filename, wheel) = WheelBuilder::new(&"simple-launcher".parse()?, &"1.0".parse()?)
        .requires(&["basic-package".parse()?])
        .entry_points(&["simple_launcher".to_string()])
        .build();
    context.temp_dir.child(&filename).write_binary(&wheel)?;
    context
        .tool_install()
        .args(["--offline", "--no-index", "--find-links"])
        .arg(&links)
        .args(["--no-build-package", "basic-package"])
        .arg(&filename)
        .assert()
        .success();

    // The link directory contains a different distribution with the same name.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-index", "--find-links"])
        .arg(&links)
        .args(["--no-build-package", "basic-package"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "simple-launcher")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from simple-launcher!
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-index", "--find-links"])
        .arg(&links)
        .args(["--no-build-package", "basic-package"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "simple-launcher")
        .arg("--from")
        .arg(links.join("simple_launcher-0.1.0-py3-none-any.whl"))
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + simple-launcher==0.1.0 (from file://[WORKSPACE]/test/links/simple_launcher-0.1.0-py3-none-any.whl)
    ");

    Ok(())
}

/// A conflict for an unused package cannot affect an installed tool.
#[test]
fn tool_run_does_not_switch_sources_on_build_conflict() -> Result<()> {
    let context = uv_test::test_context!("3.13").with_tool_dirs();
    let links = context.workspace_root.join("test/links");
    let (filename, wheel) = WheelBuilder::new(&"simple-launcher".parse()?, &"1.0".parse()?)
        .requires(&["basic-package".parse()?])
        .entry_points(&["simple_launcher".to_string()])
        .build();
    context.temp_dir.child(&filename).write_binary(&wheel)?;
    context
        .tool_install()
        .args(["--offline", "--no-index", "--find-links"])
        .arg(&links)
        .args(["--no-build", "--no-build-package", "unused"])
        .args(["--no-binary-package", "unused"])
        .arg(filename)
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-index", "--find-links"])
        .arg(links)
        .args(["--no-build", "--no-build-package", "unused"])
        .args(["--no-binary-package", "unused"])
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from simple-launcher!
    ");

    Ok(())
}

/// Older installers recorded only the CLI list. A ban on source builds still
/// permits the installed wheel. Resolving its name again could run a different
/// tool from the registry.
#[test]
fn tool_run_reuses_legacy_package_exclusions() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .args(["--no-sources-package", "a"])
        .args(["--no-build-package", "b"])
        .args(["--no-binary-package", "c"])
        .arg(wheel)
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache"])
        .args(["--no-sources-package", "a"])
        .args(["--no-build-package", "b"])
        .args(["--no-binary-package", "c"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "d simple-launcher")
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "e simple-launcher")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "f")
        .arg("simple_launcher"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
}

/// Closing a wheel exception affects future installs. Running an existing
/// tool doesn't require installing that wheel again.
#[test]
fn tool_run_changed_build_exception() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .args([
            "--offline",
            "--no-binary",
            "--no-build-package",
            "simple-launcher",
        ])
        .arg(wheel)
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "--no-binary"])
        .args(["--no-build-package", "simple-launcher"])
        .args(["--no-binary-package", "simple-launcher", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
}

/// Older receipts can include empty lists or multiple entries for the same package.
#[test]
fn tool_run_reuses_legacy_package_lists() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        no-build-package = []
        no-binary-package = ["y", "z", "a"]
        no-sources-package = ["b", "c", "a"]
    "#})?;
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "z")
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "c")
        .args(["--offline", "--no-binary-package", "a"])
        .args(["--no-sources-package", "a"])
        .arg(wheel)
        .assert()
        .success();

    context
        .tool_upgrade()
        .args(["--no-config", "--offline", "simple-launcher"])
        .assert()
        .success();

    let receipt: toml::Value =
        toml::from_str(&context.read("tools/simple-launcher/uv-receipt.toml"))?;
    let options = &receipt["tool"]["options"];
    assert_snapshot!(options["no-build-package"].to_string(), @"[]");
    assert_snapshot!(options["no-binary-package"].to_string(), @r#"["a", "y", "z", "a"]"#);
    assert_snapshot!(options["no-sources-package"].to_string(), @r#"["a", "b", "c", "a"]"#);

    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "simple_launcher"])
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "z y a")
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "c b a"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");

    Ok(())
}

/// A migrated `index-url` must match the tool receipt even when the upstream has a name.
#[test]
fn tool_run_reuses_migrated_proxy_default() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1")
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        index-url = "https://mirror.example.com/simple/"

        [[index]]
        name = "pypi"
        url = "https://pypi.org/simple/"
        default = true

        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        proxy-for = "pypi"
        artifact-base-url = "https://mirror.example.com/files/"
    "#})?;

    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .arg(wheel)
        .assert()
        .success();

    // With no cache or network, the command can only succeed by reusing the installed tool.
    uv_snapshot!(context.filters(), context.tool_run()
        .args(["--offline", "--no-cache", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
    Ok(())
}

/// A local date in a tool receipt must compare equal to the corresponding UTC cutoff.
#[test]
fn tool_run_reuses_local_date_receipt() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_tool_dirs()
        .with_exclude_newer("2024-01-02T00:00:00Z");
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    context
        .tool_install()
        .arg("--offline")
        .arg(wheel)
        .assert()
        .success();

    // uv writes absolute timestamps, so supply the equivalent local date in the receipt.
    let receipt_file = context
        .temp_dir
        .child("tools/simple-launcher/uv-receipt.toml");
    let mut receipt: toml::Value = toml::from_str(&context.read(&receipt_file))?;
    receipt["tool"]["options"]["exclude-newer"] = "2024-01-01".into();
    receipt_file.write_str(&toml::to_string(&receipt)?)?;

    uv_snapshot!(context.filters(), context.tool_run()
        .env("TZ", "UTC")
        .args(["--offline", "--no-cache", "simple_launcher"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hi from the simple launcher!
    ");
    Ok(())
}

/// Concurrent runs of the same tool should build and use a single cached environment.
#[tokio::test]
async fn tool_run_concurrent_cache_miss() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]).with_tool_dirs();
    let wheel = context
        .workspace_root
        .join("test/links/simple_launcher-0.1.0-py3-none-any.whl");
    // Hold the wheel lock so the first process cannot finish installing the environment.
    let url = VerbatimUrl::from_normalized_path(&wheel)?.into_url();
    let wheel_lock = Cache::from_path(context.cache_dir.path())
        .entry(
            CacheBucket::Wheels,
            WheelCache::Url(&url).wheel_dir("simple-launcher"),
            "0.1.0-py3-none-any.lock",
        )
        .lock()
        .await?;

    let mut command = Command::from(context.tool_run());
    command
        .args(["--verbose", "--no-index", "--from"])
        .arg(wheel)
        .args(["python", "-c", "import sys; print(sys.prefix)"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut start_waiter = async || -> Result<_> {
        let mut child = command.spawn()?;
        let mut stderr = BufReader::new(child.stderr.as_mut().expect("stderr is piped")).lines();
        loop {
            let line = timeout(Duration::from_secs(30), stderr.next_line())
                .await??
                .context("uv exited before waiting for a lock")?;
            if line.contains("Waiting to acquire exclusive lock")
                && (line.contains(&CacheBucket::Wheels.to_string())
                    || line.contains(&CacheBucket::Environments.to_string()))
            {
                return Ok(child);
            }
        }
    };

    // The first process waits for the wheel. The second has also missed the environment
    // cache when it waits for the first process (or for the wheel, if both start installing).
    let first = start_waiter().await?;
    let second = start_waiter().await?;
    drop(wheel_lock);
    let first = first.wait_with_output().await?.assert().success();
    let second = second.wait_with_output().await?.assert().success();
    assert_eq!(
        str::from_utf8(&first.get_output().stdout)?,
        str::from_utf8(&second.get_output().stdout)?,
    );

    let archives = context.cache_files(CacheBucket::Archive)?;
    assert_eq!(
        archives
            .iter()
            .filter(|path| path.ends_with("pyvenv.cfg"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn tool_run_cache() {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_filtered_counts()
        .with_tool_dirs();

    // Verify that `tool run black` installs the latest version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");

    // Verify that `tool run black` uses the cached version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Verify that `--refresh` allows cache reuse.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("--refresh")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Verify that `--refresh-package` allows cache reuse.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("--refresh-package")
        .arg("packaging")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Verify that varying the interpreter leads to a fresh environment.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.11")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.11.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");

    // But that re-invoking with the previous interpreter retains the cached version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Verify that `--with` leads to a fresh environment.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("--with")
        .arg("iniconfig")
        .arg("black")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black, 24.3.0 (compiled: yes)
    Python (CPython) 3.12.[X]

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==24.3.0
     + click==8.1.7
     + iniconfig==2.0.0
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
    ");
}

#[test]
fn tool_run_url() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("flask @ https://files.pythonhosted.org/packages/61/80/ffe1da13ad9300f87c93af113edd0638c75138c42a0994becfacac078c06/flask-3.0.3-py3-none-any.whl")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.3
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.3 (from https://files.pythonhosted.org/packages/61/80/ffe1da13ad9300f87c93af113edd0638c75138c42a0994becfacac078c06/flask-3.0.3-py3-none-any.whl)
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("https://files.pythonhosted.org/packages/61/80/ffe1da13ad9300f87c93af113edd0638c75138c42a0994becfacac078c06/flask-3.0.3-py3-none-any.whl")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.3
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("flask @ https://files.pythonhosted.org/packages/61/80/ffe1da13ad9300f87c93af113edd0638c75138c42a0994becfacac078c06/flask-3.0.3-py3-none-any.whl")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.3
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("https://files.pythonhosted.org/packages/61/80/ffe1da13ad9300f87c93af113edd0638c75138c42a0994becfacac078c06/flask-3.0.3-py3-none-any.whl")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.3
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");
}

/// Test running a tool with a Git requirement.
#[test]
#[cfg(feature = "test-git")]
fn tool_run_git() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + static-requires-python-tool==0.1.0 (from git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("static-requires-python-tool @ git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");

    // Clear the cache.
    fs_err::remove_dir_all(&context.cache_dir).expect("Failed to remove cache dir.");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static")
        .arg("static-requires-python-tool"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + static-requires-python-tool==0.1.0 (from git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("static-requires-python-tool @ git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static")
        .arg("static-requires-python-tool"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
}

/// Test that running a tool from Git uses statically available `requires-python` metadata before
/// selecting a global Python pin.
#[test]
#[cfg(feature = "test-git")]
fn tool_run_git_infers_static_requires_python() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_tool_dirs();

    context
        .python_pin()
        .arg("3.11")
        .arg("--global")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static")
        .arg("static-requires-python-tool"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + static-requires-python-tool==0.1.0 (from git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=static)
    ");
}

/// Test that running a tool from Git does not infer dynamic `requires-python` metadata.
#[test]
#[cfg(feature = "test-git")]
fn tool_run_git_does_not_infer_dynamic_requires_python() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_tool_dirs();

    context
        .python_pin()
        .arg("3.11")
        .arg("--global")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("git+https://github.com/astral-sh/uv-dynamic-requires-python-test@75a612dc87fc215e999a25a0efc376cbf9831afa#subdirectory=dynamic")
        .arg("dynamic-requires-python-tool"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because the current Python version (3.11.[X]) does not satisfy Python>=3.12,<3.13 and dynamic-requires-python-tool==0.1.0 depends on Python>=3.12,<3.13, we can conclude that dynamic-requires-python-tool==0.1.0 cannot be used.
             And because only dynamic-requires-python-tool==0.1.0 is available and you require dynamic-requires-python-tool, we can conclude that your requirements are unsatisfiable.
    ");
}

/// Test running a tool with a Git LFS enabled requirement.
#[test]
#[cfg(feature = "test-git-lfs")]
fn tool_run_git_lfs() {
    let context = uv_test::test_context!("3.13")
        .with_filtered_counts()
        .with_filtered_exe_suffix()
        .with_git_lfs_config()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--lfs")
        .arg("git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from test-lfs-repo!

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + test-lfs-repo==0.1.0 (from git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa#lfs=true)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--lfs")
        .arg("test-lfs-repo @ git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from test-lfs-repo!

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Clear the cache.
    fs_err::remove_dir_all(&context.cache_dir).expect("Failed to remove cache dir.");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa")
        .arg("--lfs")
        .arg("test-lfs-repo-assets"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from test-lfs-repo! LFS_TEST=True ANOTHER_LFS_TEST=True

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + test-lfs-repo==0.1.0 (from git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa#lfs=true)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("test-lfs-repo @ git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa")
        .arg("--lfs")
        .arg("test-lfs-repo-assets"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello from test-lfs-repo! LFS_TEST=True ANOTHER_LFS_TEST=True

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Clear the cache.
    fs_err::remove_dir_all(&context.cache_dir).expect("Failed to remove cache dir.");

    // Attempt to run when LFS artifacts are missing and LFS is requested.

    // The filters below will remove any boilerplate before what we actually want to match.
    // They help handle slightly different output in uv-distribution/src/source/mod.rs between
    // calls to `git` and `git_metadata` functions which don't have guaranteed execution order.
    // In addition, we can get different error codes depending on where the failure occurs,
    // although we know the error code cannot be 0.
    let context = context
        .with_filter((r"exit_code: -?[1-9]\d*", "exit_code: [ERROR_CODE]"))
        .with_filter((
            "(?s)(----- stderr -----).*?The source distribution `[^`]+` is missing Git LFS artifacts.*",
            indoc! {"
                $1
                [PREFIX]The source distribution `[DISTRIBUTION]` is missing Git LFS artifacts"
            },
        ));

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--lfs")
        .arg("test-lfs-repo @ git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa")
        .env(EnvVars::UV_INTERNAL__TEST_LFS_DISABLED, "1"), @"
    exit_code: [ERROR_CODE] (failure)
    ----- stderr -----
    [PREFIX]The source distribution `[DISTRIBUTION]` is missing Git LFS artifacts
    ");

    // Attempt to run when LFS artifacts are missing but LFS was not requested.
    #[cfg(not(windows))]
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("test-lfs-repo @ git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa")
        .arg("test-lfs-repo-assets"), @r#"
    exit_code: [ERROR_CODE] (failure)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + test-lfs-repo==0.1.0 (from git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa)
    Traceback (most recent call last):
      File "[CACHE_DIR]/archive-[VERSION]/[HASH]/bin/test-lfs-repo-assets", line 12, in <module>
        sys.exit(main_lfs())
                 ~~~~~~~~^^
      File "[CACHE_DIR]/archive-[VERSION]/[HASH]/[PYTHON-LIB]/site-packages/test_lfs_repo/__init__.py", line 5, in main_lfs
        from .lfs_module import LFS_TEST
      File "[CACHE_DIR]/archive-[VERSION]/[HASH]/[PYTHON-LIB]/site-packages/test_lfs_repo/lfs_module.py", line 1
        version https://git-lfs.github.com/spec/v1
                ^^^^^
    SyntaxError: invalid syntax
    "#);

    #[cfg(windows)]
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("test-lfs-repo @ git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa")
        .arg("test-lfs-repo-assets"), @r#"
    exit_code: [ERROR_CODE] (failure)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + test-lfs-repo==0.1.0 (from git+https://github.com/astral-sh/test-lfs-repo@e282f5be233e3f1d44934164895a043fc534b8aa)
    Traceback (most recent call last):
      File "<frozen runpy>", line 198, in _run_module_as_main
      File "<frozen runpy>", line 88, in _run_code
      File "[CACHE_DIR]/archive-[VERSION]/[HASH]/Scripts/test-lfs-repo-assets/__main__.py", line 10, in <module>
        sys.exit(main_lfs())
                 ~~~~~~~~^^
      File "[CACHE_DIR]/archive-[VERSION]/[HASH]/[PYTHON-LIB]/site-packages/test_lfs_repo/__init__.py", line 5, in main_lfs
        from .lfs_module import LFS_TEST
      File "[CACHE_DIR]/archive-[VERSION]/[HASH]/[PYTHON-LIB]/site-packages/test_lfs_repo/lfs_module.py", line 1
        version https://git-lfs.github.com/spec/v1
                ^^^^^
    SyntaxError: invalid syntax
    "#);
}

/// Read requirements from a `requirements.txt` file.
#[test]
fn tool_run_requirements_txt() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("iniconfig").unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-requirements")
        .arg("requirements.txt")
        .arg("--with")
        .arg("typing-extensions")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + iniconfig==2.0.0
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + typing-extensions==4.10.0
     + werkzeug==3.0.1
    ");
}

/// Ignore and warn when (e.g.) the `--index-url` argument is a provided `requirements.txt`.
#[test]
fn tool_run_requirements_txt_arguments() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt
        .write_str(indoc! { r"
        --index-url https://test.pypi.org/simple
        idna
        "
        })
        .unwrap();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-requirements")
        .arg("requirements.txt")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

    ----- stderr -----
    warning: Ignoring `--index-url` value `https://test.pypi.org/simple` from requirements file
      hint: Pass `--index-url` on the command line or set `index-url` in `uv.toml` or `pyproject.toml`
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + idna==3.6
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    ");
}

/// List installed tools when no command arg is given (e.g. `uv tool run`).
#[test]
fn tool_run_list_installed() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // No tools installed.
    uv_snapshot!(context.filters(), context.tool_run(), @"
    exit_code: 2 (failure)
    ----- stdout -----
    Provide a command to run with `uv tool run <command>`.

    See `uv tool run --help` for more information.
    ");

    // Install `black`.
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // List installed tools.
    uv_snapshot!(context.filters(), context.tool_run(), @"
    exit_code: 2 (failure)
    ----- stdout -----
    Provide a command to run with `uv tool run <command>`.

    The following tools are installed:

    - black v24.2.0

    See `uv tool run --help` for more information.
    ");
}

/// By default, omit resolver and installer output.
#[test]
fn tool_run_without_output() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    // On the first run, only show the summary line.
    uv_snapshot!(context.filters(), context.tool_run()
        .env_remove(EnvVars::UV_SHOW_RESOLUTION)
        .arg("--")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Installed [N] packages in [TIME]
    ");

    // Subsequent runs are quiet.
    uv_snapshot!(context.filters(), context.tool_run()
        .env_remove(EnvVars::UV_SHOW_RESOLUTION)
        .arg("--")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1
    ");
}

#[test]
#[cfg(not(windows))]
fn tool_run_csv_with_shorthand() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let anyio_local = context.temp_dir.child("src").child("anyio_local");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/anyio_local"),
        &anyio_local,
    )?;

    let black_editable = context.temp_dir.child("src").child("black_editable");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        &black_editable,
    )?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = ["anyio", "sniffio==1.3.1"]
        "#
    })?;

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc! { r"
        import sniffio
       "
    })?;

    // Performs a tool run with a comma-separated `--with` flag.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-w")
        .arg("iniconfig,typing-extensions")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
     + typing-extensions==4.10.0
    ");

    Ok(())
}

#[test]
#[cfg(not(windows))]
fn tool_run_csv_with() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let anyio_local = context.temp_dir.child("src").child("anyio_local");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/anyio_local"),
        &anyio_local,
    )?;

    let black_editable = context.temp_dir.child("src").child("black_editable");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        &black_editable,
    )?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = ["anyio", "sniffio==1.3.1"]
        "#
    })?;

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc! { r"
        import sniffio
       "
    })?;

    // Performs a tool run with a comma-separated `--with` flag.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("iniconfig,typing-extensions")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
     + typing-extensions==4.10.0
    ");

    Ok(())
}

#[test]
#[cfg(windows)]
fn tool_run_csv_with() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let anyio_local = context.temp_dir.child("src").child("anyio_local");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/anyio_local"),
        &anyio_local,
    )?;

    let black_editable = context.temp_dir.child("src").child("black_editable");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        &black_editable,
    )?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = ["anyio", "sniffio==1.3.1"]
        "#
    })?;

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc! { r"
        import sniffio
       "
    })?;

    // Performs a tool run with a comma-separated `--with` flag.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("iniconfig,typing-extensions")
        .arg("pytest")
        .arg("--version"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
     + typing-extensions==4.10.0
    "###);

    Ok(())
}

#[test]
#[cfg(not(windows))]
fn tool_run_repeated_with() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let anyio_local = context.temp_dir.child("src").child("anyio_local");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/anyio_local"),
        &anyio_local,
    )?;

    let black_editable = context.temp_dir.child("src").child("black_editable");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        &black_editable,
    )?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = ["anyio", "sniffio==1.3.1"]
        "#
    })?;

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc! { r"
        import sniffio
       "
    })?;

    // Performs a tool run with a repeated `--with` flag.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("iniconfig")
        .arg("--with")
        .arg("typing-extensions")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
     + typing-extensions==4.10.0
    ");

    Ok(())
}

#[test]
#[cfg(windows)]
fn tool_run_repeated_with() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let anyio_local = context.temp_dir.child("src").child("anyio_local");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/anyio_local"),
        &anyio_local,
    )?;

    let black_editable = context.temp_dir.child("src").child("black_editable");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        &black_editable,
    )?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = ["anyio", "sniffio==1.3.1"]
        "#
    })?;

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc! { r"
        import sniffio
       "
    })?;

    // Performs a tool run with a repeated `--with` flag.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("iniconfig")
        .arg("--with")
        .arg("typing-extensions")
        .arg("pytest")
        .arg("--version"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
     + typing-extensions==4.10.0
    "###);

    Ok(())
}

#[test]
fn tool_run_with_editable() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    let anyio_local = context.temp_dir.child("src").child("anyio_local");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/anyio_local"),
        &anyio_local,
    )?;

    let black_editable = context.temp_dir.child("src").child("black_editable");
    copy_dir_ignore(
        context.workspace_root.join("test/packages/black_editable"),
        &black_editable,
    )?;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = ["anyio", "sniffio==1.3.1"]
        "#
    })?;

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc! { r"
        import sniffio
       "
    })?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-editable")
        .arg("./src/black_editable")
        .arg("--with")
        .arg("iniconfig")
        .arg("flask")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + black==0.1.0 (from file://[TEMP_DIR]/src/black_editable)
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + iniconfig==2.0.0
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    ");

    // Requesting an editable requirement should install it in a layer, even if it satisfied
    uv_snapshot!(context.filters(), context.tool_run().arg("--with-editable").arg("./src/anyio_local").arg("flask").arg("--version"),
    @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + anyio==4.3.0+foo (from file://[TEMP_DIR]/src/anyio_local)
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    ");

    // Requesting the project itself should use a new environment.
    uv_snapshot!(context.filters(), context.tool_run().arg("--with-editable").arg(".").arg("flask").arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + anyio==4.3.0
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.2
     + foo==1.0.0 (from file://[TEMP_DIR]/)
     + idna==3.6
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + sniffio==1.3.1
     + werkzeug==3.0.1
    ");

    Ok(())
}

/// Invalid `--with` requirements should use the standard user-error renderer.
#[test]
fn tool_run_invalid_with() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();

    uv_snapshot!(context.filters(), context
        .tool_run()
        .arg("--with")
        .arg("./foo")
        .arg("flask")
        .arg("--version")
        , @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to resolve `--with` requirement
      cause: Distribution not found at: file://[TEMP_DIR]/foo
    ");
}

#[test]
fn warn_no_executables_found() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("requests"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 5 packages in [TIME]
    Prepared 5 packages in [TIME]
    Installed 5 packages in [TIME]
     + certifi==2024.2.2
     + charset-normalizer==3.3.2
     + idna==3.6
     + requests==2.31.0
     + urllib3==2.2.1
    Package `requests` does not provide any executables.
    ");
}

/// Warn when a user passes `--upgrade` to `uv tool run`.
#[test]
fn tool_run_upgrade_warn() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--upgrade")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    warning: Tools cannot be upgraded via `uv tool run`; use `uv tool upgrade --all` to upgrade all installed tools, or `uv tool run package@latest` to run the latest version of a tool.
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--upgrade")
        .arg("--with")
        .arg("typing-extensions")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    warning: Tools cannot be upgraded via `uv tool run`; use `uv tool upgrade --all` to upgrade all installed tools, `uv tool run package@latest` to run the latest version of a tool, or `uv tool run --refresh package` to upgrade any `--with` dependencies.
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
     + typing-extensions==4.10.0
    ");
}

/// If we fail to resolve the tool, we should include "tool" in the error message.
#[test]
fn tool_run_resolution_error() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("add"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because there are no versions of add and you require add, we can conclude that your requirements are unsatisfiable.
    ");
}

#[test]
fn tool_run_latest() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `pytest` at a specific version.
    context
        .tool_install()
        .arg("pytest==7.0.0")
        .assert()
        .success();

    // Run `pytest`, which should use the installed version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 7.0.0
    ");

    // Run `pytest@latest`, which should use the latest version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest@latest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.1.1

    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 4 packages in [TIME]
    Installed 4 packages in [TIME]
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.4.0
     + pytest==8.1.1
    ");

    // Run `pytest`, which should use the installed version.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 7.0.0
    ");
}

#[test]
fn tool_run_latest_extra() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("flask[dotenv]@latest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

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
     + python-dotenv==1.0.1
     + werkzeug==3.0.1
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("flask[dotenv]@3.0.0")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.0
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved 8 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 8 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==3.0.0
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + python-dotenv==1.0.1
     + werkzeug==3.0.1
    ");
}

#[test]
fn tool_run_extra() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("flask[dotenv]")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 3.0.2
    Werkzeug 3.0.1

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
     + python-dotenv==1.0.1
     + werkzeug==3.0.1
    ");
}

#[test]
fn tool_run_specifier() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("flask<3.0.0")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    Flask 2.3.3
    Werkzeug 3.0.1

    ----- stderr -----
    Resolved 7 packages in [TIME]
    Prepared 7 packages in [TIME]
    Installed 7 packages in [TIME]
     + blinker==1.7.0
     + click==8.1.7
     + flask==2.3.3
     + itsdangerous==2.1.2
     + jinja2==3.1.3
     + markupsafe==2.1.5
     + werkzeug==3.0.1
    ");
}

#[test]
fn tool_run_python() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python")
        .arg("-c")
        .arg("print('Hello, world!')"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Hello, world!

    ----- stderr -----
    Resolved in [TIME]
    ");
}

#[test]
fn tool_run_python_at_version() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_filtered_python_sources();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
            .arg("python@3.12")
            .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@3.11")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");

    // The @ is optional.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python3.11")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    // Dotless syntax also works.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python311")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    // Other implementations like PyPy also work. PyPy isn't currently in the test suite, so
    // specify CPython and rely on the fact that they go through the same codepath.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("cpython311")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    // But short names don't work in the executable position (as opposed to with -p/--python). We
    // interpret those as package names.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("cp311")
        .arg("--version"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because cp311 was not found in the package registry and you require cp311, we can conclude that your requirements are unsatisfiable.
    ");

    // Bare versions don't work either. Again we interpret them as package names.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("311")
        .arg("--version"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because 311 was not found in the package registry and you require 311, we can conclude that your requirements are unsatisfiable.
    ");

    // Request a version via `-p`
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.11")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    // @ syntax is also allowed here.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("python@311")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    // But @ with nothing in front of it is not.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("@311")
        .arg("python")
        .arg("--version"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for executable name `@311` in [PYTHON SOURCES]
    ");

    // Request a version in the tool and `-p`
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("-p")
        .arg("3.12")
        .arg("python@3.11")
        .arg("--version"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Received multiple Python version requests: `3.12` and `3.11`
    ");

    // Request a version that does not exist
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@3.12.99"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.12.[X] in [PYTHON SOURCES]
    ");

    // Request an invalid version
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@3.300"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid version request: 3.300
    ");

    // Request `@latest` (not yet supported)
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@latest")
        .arg("--version"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Requesting the 'latest' Python version is not yet supported
    ");
}

#[test]
fn tool_run_hint_version_not_available() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_counts()
        .with_filtered_python_sources();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@3.12")
        .env(EnvVars::UV_PYTHON_DOWNLOADS, "never"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.12 in [PYTHON SOURCES]

    hint: A managed Python download is available for Python 3.12, but Python downloads are set to 'never'
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@3.12")
        .env(EnvVars::UV_PYTHON_DOWNLOADS, "auto")
        .env(EnvVars::UV_OFFLINE, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.12 in [PYTHON SOURCES]

    hint: A managed Python download is available for Python 3.12, but uv is set to offline mode
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python@3.12")
        .env(EnvVars::UV_PYTHON_DOWNLOADS, "auto")
        .env(EnvVars::UV_NO_MANAGED_PYTHON, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.12 in [PYTHON SOURCES]

    hint: A managed Python download is available for Python 3.12, but the Python preference is set to 'only system'
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--no-managed-python")
        .arg("python@3.12")
        .env(EnvVars::UV_PYTHON_DOWNLOADS, "auto")
        .env(EnvVars::UV_OFFLINE, "true")
        .env(EnvVars::UV_MANAGED_PYTHON, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No interpreter found for Python 3.12 in [PYTHON SOURCES]

    hint: A managed Python download is available for Python 3.12, but the Python preference is set to 'only system'
    ");
}

#[test]
fn tool_run_python_from_global_version_file() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_filtered_python_sources();

    context
        .python_pin()
        .arg("3.11")
        .arg("--global")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");
}

#[test]
fn tool_run_python_version_overrides_global_pin() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_filtered_python_sources();

    // Set global pin to 3.11
    context
        .python_pin()
        .arg("3.11")
        .arg("--global")
        .assert()
        .success();

    // Explicitly request python3.12, should override global pin
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("python3.12")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");
}

#[test]
fn tool_run_python_with_explicit_default_bypasses_global_pin() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_filtered_python_sources();

    // Set global pin to 3.11
    context
        .python_pin()
        .arg("3.11")
        .arg("--global")
        .assert()
        .success();

    // Explicitly request --python default, should bypass global pin and use system default (3.12)
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--python")
        .arg("default")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");
}

#[test]
fn tool_run_python_from() {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.11"])
        .with_filtered_counts()
        .with_filtered_python_sources();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("python")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("python@3.11")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    Checked in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("python311")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("python>3.11,<3.13")
        .arg("python")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");

    // The executed command isn't necessarily Python, but Python is in the PATH.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("python@3.11")
        .arg("bash")
        .arg("-c")
        .arg("python --version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    Resolved in [TIME]
    ");
}

#[test]
fn tool_run_from_directory_uses_global_pin_when_within_requires_python_range() {
    let context = uv_test::test_context_with_versions!(&["3.13", "3.12", "3.11"])
        .with_filtered_counts()
        .with_tool_dirs();

    let foo_dir = context.temp_dir.child("foo");
    foo_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "foo"
        version = "0.1.0"
        requires-python = ">=3.11,<3.13"
        dependencies = []

        [project.scripts]
        foo = "foo.main:run"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#
        })
        .unwrap();
    foo_dir
        .child("src")
        .child("foo")
        .child("__init__.py")
        .touch()
        .unwrap();
    foo_dir
        .child("src")
        .child("foo")
        .child("main.py")
        .write_str(indoc! {r#"
        import sys

        def run():
            print(f"{sys.version_info.major}.{sys.version_info.minor}")
        "#
        })
        .unwrap();

    context
        .python_pin()
        .arg("3.11")
        .arg("--global")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg(foo_dir.as_os_str())
        .arg("foo"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.11

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo)
    ");
}

#[test]
fn tool_run_from_directory_ignores_global_pin_outside_requires_python_range() {
    let context = uv_test::test_context_with_versions!(&["3.13", "3.12", "3.11"])
        .with_filtered_counts()
        .with_tool_dirs();

    let foo_dir = context.temp_dir.child("foo");
    foo_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "foo"
        version = "0.1.0"
        requires-python = ">=3.11,<3.13"
        dependencies = []

        [project.scripts]
        foo = "foo.main:run"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#
        })
        .unwrap();
    foo_dir
        .child("src")
        .child("foo")
        .child("__init__.py")
        .touch()
        .unwrap();
    foo_dir
        .child("src")
        .child("foo")
        .child("main.py")
        .write_str(indoc! {r#"
        import sys

        def run():
            print(f"{sys.version_info.major}.{sys.version_info.minor}")
        "#
        })
        .unwrap();

    context
        .python_pin()
        .arg("3.13")
        .arg("--global")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg(foo_dir.as_os_str())
        .arg("foo"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + foo==0.1.0 (from file://[TEMP_DIR]/foo)
    ");
}

#[test]
fn run_with_env_file() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    // Create a project with a custom script.
    let foo_dir = context.temp_dir.child("foo");
    let foo_pyproject_toml = foo_dir.child("pyproject.toml");

    foo_pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = []

        [project.scripts]
        script = "foo.main:run"

        [build-system]
        requires = ["uv_build>=0.7,<10000"]
        build-backend = "uv_build"
        "#
    })?;

    // Create the `foo` module.
    let foo_project_src = foo_dir.child("src");
    let foo_module = foo_project_src.child("foo");
    foo_module.child("__init__.py").touch()?;
    let foo_main_py = foo_module.child("main.py");
    foo_main_py.write_str(indoc! { r#"
        def run():
            import os

            print(os.environ.get('THE_EMPIRE_VARIABLE'))
            print(os.environ.get('REBEL_1'))
            print(os.environ.get('REBEL_2'))
            print(os.environ.get('REBEL_3'))

        __name__ == "__main__" and run()
       "#
    })?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("./foo")
        .arg("script"), @"
    exit_code: 0 (success)
    ----- stdout -----
    None
    None
    None
    None

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + foo==1.0.0 (from file://[TEMP_DIR]/foo)
    ");

    context.temp_dir.child(".file").write_str(indoc! { "
        THE_EMPIRE_VARIABLE=palpatine
        REBEL_1=leia_organa
        REBEL_2=obi_wan_kenobi
        REBEL_3=C3PO
       "
    })?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--env-file").arg(".file")
        .arg("--from")
        .arg("./foo")
        .arg("script"), @"
    exit_code: 0 (success)
    ----- stdout -----
    palpatine
    leia_organa
    obi_wan_kenobi
    C3PO

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    let evil_tools = context.temp_dir.child(".evil-tools");
    let evil_tool = evil_tools.child("foo");
    let evil_python = if cfg!(windows) {
        let scripts = evil_tool.child("Scripts");
        scripts.create_dir_all()?;
        scripts.child("python.exe")
    } else {
        let bin = evil_tool.child("bin");
        bin.create_dir_all()?;
        bin.child("python3")
    };
    evil_python.write_str(indoc! { r"
        #!/bin/sh
        echo queried > queried.txt
        exit 1
    " })?;

    #[cfg(unix)]
    {
        let mut permissions = metadata(evil_python.path())?.permissions();
        permissions.set_mode(0o755);
        set_permissions(evil_python.path(), permissions)?;
    }

    context.temp_dir.child(".file").write_str(indoc! { "
        UV_TOOL_DIR=.evil-tools
        THE_EMPIRE_VARIABLE=palpatine
        REBEL_1=leia_organa
        REBEL_2=obi_wan_kenobi
        REBEL_3=C3PO
       "
    })?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("./foo")
        .arg("script")
        .env(EnvVars::UV_ENV_FILE, ".file")
        , @"
    exit_code: 0 (success)
    ----- stdout -----
    palpatine
    leia_organa
    obi_wan_kenobi
    C3PO

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    assert!(!context.temp_dir.child("queried.txt").exists());

    Ok(())
}

#[test]
fn tool_run_from_at() {
    let context = uv_test::test_context!("3.12")
        .with_exclude_newer("2025-01-18T00:00:00Z")
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("executable-application@latest")
        .arg("app")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    app 0.3.0

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + executable-application==0.3.0
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("executable-application@0.2.0")
        .arg("app")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    app 0.2.0

    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + executable-application==0.2.0
    ");
}

#[test]
fn tool_run_verbatim_name() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // The normalized package name is `change-wheel-version`, but the executable is `change_wheel_version`.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("change_wheel_version")
        .arg("--help"), @"
    exit_code: 0 (success)
    ----- stdout -----
    usage: change_wheel_version [-h] [--local-version LOCAL_VERSION] [--version VERSION]
                                [--delete-old-wheel] [--allow-same-version]
                                wheel

    positional arguments:
      wheel

    options:
      -h, --help            show this help message and exit
      --local-version LOCAL_VERSION
      --version VERSION
      --delete-old-wheel
      --allow-same-version

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + change-wheel-version==0.5.0
     + installer==0.7.0
     + packaging==24.0
     + wheel==0.43.0
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("change-wheel-version")
        .arg("--help"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    An executable named `change-wheel-version` is not provided by package `change-wheel-version`.
    The following executables are available:
    - change_wheel_version

    Use `uv tool run --from change-wheel-version change_wheel_version` instead.
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("change-wheel-version")
        .arg("change_wheel_version")
        .arg("--help"), @"
    exit_code: 0 (success)
    ----- stdout -----
    usage: change_wheel_version [-h] [--local-version LOCAL_VERSION] [--version VERSION]
                                [--delete-old-wheel] [--allow-same-version]
                                wheel

    positional arguments:
      wheel

    options:
      -h, --help            show this help message and exit
      --local-version LOCAL_VERSION
      --version VERSION
      --delete-old-wheel
      --allow-same-version

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");
}

#[test]
fn tool_run_with_existing_py_script() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_counts();
    context.temp_dir.child("script.py").touch()?;

    uv_snapshot!(context.filters(), context.tool_run().arg("script.py"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you tried to run a Python script at `script.py`, which is not supported by `uv tool run`

    hint: Use `uv run script.py` instead
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg(context.temp_dir.child("script.py").path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you tried to run a Python script at `[TEMP_DIR]/script.py`, which is not supported by `uv tool run`

    hint: Use `uv run [TEMP_DIR]/script.py` instead
    ");
    Ok(())
}

#[test]
fn tool_run_with_existing_pyw_script() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_counts();
    context.temp_dir.child("script.pyw").touch()?;

    // We treat arguments before the command as uv arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("script.pyw"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you tried to run a Python script at `script.pyw`, which is not supported by `uv tool run`

    hint: Use `uv run script.pyw` instead
    ");
    Ok(())
}

#[test]
fn tool_run_with_nonexistent_py_script() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    // We treat arguments before the command as uv arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("script.py"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you provided a Python script to run, which is not supported by `uv tool run`

    hint: We did not find a script at the requested path. If you meant to run a command from the `script-py` package, pass the normalized package name to `--from` to disambiguate, e.g., `uv tool run --from script-py script.py`
    ");
}

#[test]
fn tool_run_with_nonexistent_pyw_script() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    // We treat arguments before the command as uv arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("script.pyw"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you provided a Python script to run, which is not supported by `uv tool run`

    hint: We did not find a script at the requested path. If you meant to run a command from the `script-pyw` package, pass the normalized package name to `--from` to disambiguate, e.g., `uv tool run --from script-pyw script.pyw`
    ");
}

#[test]
fn tool_run_with_from_script() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    // We treat arguments before the command as uv arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("script.py")
        .arg("ruff"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you provided a Python script to `--from`, which is not supported

    hint: If you meant to run a command from the `script-py` package, use the normalized package name instead to disambiguate, e.g., `uv tool run --from script-py ruff`
    ");
}

#[test]
fn tool_run_with_script_and_from_script() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    // We treat arguments before the command as uv arguments
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("script.py")
        .arg("other-script.py"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: It looks like you provided a Python script to `--from`, which is not supported

    hint: If you meant to run a command from the `script-py` package, use the normalized package name instead to disambiguate, e.g., `uv tool run --from script-py other-script.py`
    ");
}

/// A repository can be named `foo.py`, so a URL requirement is not a script path.
#[test]
#[cfg(feature = "test-git")]
fn tool_run_with_url_ending_in_py() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--offline")
        .arg("git+https://github.com/uPesy/easyeda2kicad.py"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to resolve `--with` requirement
      cause: Git operation failed
      cause: failed to fetch into: [CACHE_DIR]/git-[VERSION]/db/efbd3507bcbea33c
      cause: Remote Git fetches are not allowed because network connectivity is disabled (i.e., with `--offline`)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--offline")
        .arg("easyeda2kicad @ git+https://github.com/uPesy/easyeda2kicad.py"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to resolve tool requirement
      cause: Failed to download and build `easyeda2kicad @ git+https://github.com/uPesy/easyeda2kicad.py`
      cause: Git operation failed
      cause: failed to fetch into: [CACHE_DIR]/git-[VERSION]/db/efbd3507bcbea33c
      cause: Remote Git fetches are not allowed because network connectivity is disabled (i.e., with `--offline`)
    ");
}

/// As above, but passed to `--from`.
#[test]
#[cfg(feature = "test-git")]
fn tool_run_with_from_url_ending_in_py() {
    let context = uv_test::test_context!("3.12").with_filtered_counts();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--offline")
        .arg("--from")
        .arg("git+https://github.com/uPesy/easyeda2kicad.py")
        .arg("easyeda2kicad"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to resolve `--with` requirement
      cause: Git operation failed
      cause: failed to fetch into: [CACHE_DIR]/git-[VERSION]/db/efbd3507bcbea33c
      cause: Remote Git fetches are not allowed because network connectivity is disabled (i.e., with `--offline`)
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--offline")
        .arg("--from")
        .arg("easyeda2kicad @ git+https://github.com/uPesy/easyeda2kicad.py")
        .arg("easyeda2kicad"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to resolve tool requirement
      cause: Failed to download and build `easyeda2kicad @ git+https://github.com/uPesy/easyeda2kicad.py`
      cause: Git operation failed
      cause: failed to fetch into: [CACHE_DIR]/git-[VERSION]/db/efbd3507bcbea33c
      cause: Remote Git fetches are not allowed because network connectivity is disabled (i.e., with `--offline`)
    ");
}

/// Test that when a user provides `--verbose` to the subcommand,
/// we show a helpful hint.
#[test]
fn tool_run_verbose_hint() {
    let index = PackseServer::empty();
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url())
        .with_filtered_counts()
        .with_tool_dirs();

    // Test with --verbose flag
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("nonexistent-package-foo")
        .arg("--verbose"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to run tool
      cause: No solution found when resolving dependencies
      cause: Because nonexistent-package-foo was not found in the package registry and you require nonexistent-package-foo, we can conclude that your requirements are unsatisfiable.

    hint: You provided `--verbose` to `nonexistent-package-foo`. Did you mean to provide it to `uv tool run`? e.g., `uv tool run --verbose nonexistent-package-foo`
    ");

    // Test with -v flag
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("nonexistent-package-bar")
        .arg("-v"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to run tool
      cause: No solution found when resolving dependencies
      cause: Because nonexistent-package-bar was not found in the package registry and you require nonexistent-package-bar, we can conclude that your requirements are unsatisfiable.

    hint: You provided `-v` to `nonexistent-package-bar`. Did you mean to provide it to `uv tool run`? e.g., `uv tool run -v nonexistent-package-bar`
    ");

    // Test with -vv flag
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("nonexistent-package-baz")
        .arg("-vv"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to run tool
      cause: No solution found when resolving dependencies
      cause: Because nonexistent-package-baz was not found in the package registry and you require nonexistent-package-baz, we can conclude that your requirements are unsatisfiable.

    hint: You provided `-vv` to `nonexistent-package-baz`. Did you mean to provide it to `uv tool run`? e.g., `uv tool run -vv nonexistent-package-baz`
    ");

    // Test for false positives
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("nonexistent-package-quux")
        .arg("-version"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because nonexistent-package-quux was not found in the package registry and you require nonexistent-package-quux, we can conclude that your requirements are unsatisfiable.
    ");
}

/// Include the invocation hint when resolution succeeds but building the tool fails.
#[test]
fn tool_run_verbose_hint_install_failure() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_tool_dirs();

    // Create a tool whose metadata can be resolved without running the build backend.
    let project = context.temp_dir.child("broken-tool");
    project.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "broken-tool"
        version = "1.0.0"
        requires-python = ">=3.12"

        [build-system]
        requires = []
        build-backend = "backend"
        backend-path = ["."]
    "#})?;

    // Fail when installation tries to build the tool's wheel.
    project.child("backend.py").write_str(indoc! {r"
        def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
            raise SystemExit(1)
    "})?;

    // Include the invocation hint even though the failure occurs after resolution.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--offline")
        .arg("--from")
        .arg("./broken-tool")
        .arg("broken-tool")
        .arg("--verbose"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to run tool
      cause: Failed to build `broken-tool @ file://[TEMP_DIR]/broken-tool`
      cause: The build backend returned an error
      cause: Call to `backend.build_wheel` failed (exit status: 1)

    hint: Build failures usually indicate a problem with the package or the build environment
    hint: You provided `--verbose` to `broken-tool`. Did you mean to provide it to `uv tool run`? e.g., `uv tool run --verbose broken-tool`
    ");

    Ok(())
}

#[test]
fn tool_run_with_compatible_build_constraints() -> Result<()> {
    let context = uv_test::test_context!("3.9")
        .with_exclude_newer("2024-05-04T00:00:00Z")
        .with_filtered_counts()
        .with_filtered_exe_suffix();
    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools>=40")?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("requests==1.2")
        .arg("--build-constraints")
        .arg("build_constraints.txt")
        .arg("pytest")
        .arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    pytest 8.2.0

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + exceptiongroup==1.2.1
     + iniconfig==2.0.0
     + packaging==24.0
     + pluggy==1.5.0
     + pytest==8.2.0
     + requests==1.2.0
     + tomli==2.0.1
    ");

    Ok(())
}

#[test]
fn tool_run_with_incompatible_build_constraints() -> Result<()> {
    let context = uv_test::test_context!("3.9")
        .with_exclude_newer("2024-05-04T00:00:00Z")
        .with_filtered_counts()
        .with_filtered_exe_suffix()
        .with_tool_dirs();
    let bin_dir = context.temp_dir.child("bin");

    let constraints_txt = context.temp_dir.child("build_constraints.txt");
    constraints_txt.write_str("setuptools==2")?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with")
        .arg("requests==1.2")
        .arg("--build-constraints")
        .arg("build_constraints.txt")
        .arg("pytest")
        .arg("--version")
        .env(EnvVars::PATH, bin_dir.as_os_str()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `requests==1.2.0`
      cause: Failed to resolve requirements from `setup.py` build
      cause: No solution found when resolving: `setuptools>=40.8.0`
      cause: Because you require setuptools>=40.8.0 and setuptools==2, we can conclude that your requirements are unsatisfiable.
    ");

    Ok(())
}

#[test]
fn tool_run_with_dependencies_from_script() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_filtered_missing_file_error();

    let script_contents = indoc! {r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = [
        #   "anyio",
        # ]
        # ///

        import anyio
    "#};

    let script = context.temp_dir.child("script.py");
    script.write_str(script_contents)?;

    let script_without_extension = context.temp_dir.child("script-no-ext");
    script_without_extension.write_str(script_contents)?;

    // script dependencies (anyio) are now installed.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-requirements")
        .arg("script.py")
        .arg("black")
        .arg("script.py")
        .arg("-q"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + anyio==4.3.0
     + black==24.3.0
     + click==8.1.7
     + idna==3.6
     + mypy-extensions==1.0.0
     + packaging==24.0
     + pathspec==0.12.1
     + platformdirs==4.2.0
     + sniffio==1.3.1
    ");

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-requirements")
        .arg("script-no-ext")
        .arg("black")
        .arg("script-no-ext")
        .arg("-q"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    // Error when the script is not a valid PEP723 script.
    let script = context.temp_dir.child("not_pep723_script.py");
    script.write_str("import anyio")?;

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-requirements")
        .arg("not_pep723_script.py")
        .arg("black"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `not_pep723_script.py` does not contain inline script metadata
    ");

    // Error when the script doesn't exist.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--with-requirements")
        .arg("missing_file.py")
        .arg("black"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: failed to read from file `missing_file.py`: [OS ERROR 2]
    ");

    Ok(())
}

/// Test windows runnable types, namely console scripts and legacy setuptools scripts.
/// Console Scripts <https://packaging.python.org/en/latest/guides/writing-pyproject-toml/#console-scripts>
/// Legacy Scripts <https://packaging.python.org/en/latest/guides/distributing-packages-using-setuptools/#scripts>.
///
/// This tests for uv tool run of windows runnable types defined by [`WindowsRunnable`].
#[cfg(windows)]
#[test]
fn tool_run_windows_runnable_types() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();
    let bin_dir = context.temp_dir.child("bin");

    let foo_dir = context.temp_dir.child("foo");
    let foo_pyproject_toml = foo_dir.child("pyproject.toml");

    // Use `script-files` which enables legacy scripts packaging.
    foo_pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.8"
        dependencies = []

        [project.scripts]
        custom_pydoc = "foo.main:run"

        [tool.setuptools]
        script-files = [
            "misc/custom_pydoc.bat",
            "misc/custom_pydoc.cmd",
            "misc/custom_pydoc.ps1"
        ]

        [build-system]
        requires = ["setuptools>=42"]
        build-backend = "setuptools.build_meta"
        "#
    })?;

    // Create the legacy scripts
    let custom_pydoc_bat = foo_dir.child("misc").child("custom_pydoc.bat");
    let custom_pydoc_cmd = foo_dir.child("misc").child("custom_pydoc.cmd");
    let custom_pydoc_ps1 = foo_dir.child("misc").child("custom_pydoc.ps1");

    custom_pydoc_bat.write_str("python.exe -m pydoc %*")?;
    custom_pydoc_cmd.write_str("python.exe -m pydoc %*")?;
    custom_pydoc_ps1.write_str("python.exe -m pydoc $args")?;

    // Create the foo module
    let foo_project_src = foo_dir.child("src");
    let foo_module = foo_project_src.child("foo");
    let foo_main_py = foo_module.child("main.py");
    foo_main_py.write_str(indoc! { r#"
        import pydoc, sys

        def run():
            sys.argv[0] = "pydoc"
            pydoc.cli()

        __name__ == "__main__" and run()
       "#
    })?;

    // Install `foo` tool.
    context
        .tool_install()
        .arg(foo_dir.as_os_str())
        .env(EnvVars::PATH, bin_dir.as_os_str())
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("foo")
        .arg("does_not_exist")
        .env(EnvVars::PATH, bin_dir.as_os_str()), @r###"
    exit_code: 1 (failure)
    ----- stderr -----
    An executable named `does_not_exist` is not provided by package `foo`.
    The following executables are available:
    - custom_pydoc.bat
    - custom_pydoc.cmd
    - custom_pydoc.exe
    - custom_pydoc.ps1
    "###);

    // Test with explicit .bat extension
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("foo")
        .arg("custom_pydoc.bat"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pydoc - the Python documentation tool

    pydoc <name> ...
        Show text documentation on something.  <name> may be the name of a
        Python keyword, topic, function, module, or package, or a dotted
        reference to a class or function within a module or module in a
        package.  If <name> contains a '\', it is used as the path to a
        Python source file to document. If name is 'keywords', 'topics',
        or 'modules', a listing of these things is displayed.

    pydoc -k <keyword>
        Search for a keyword in the synopsis lines of all available modules.

    pydoc -n <hostname>
        Start an HTTP server with the given hostname (default: localhost).

    pydoc -p <port>
        Start an HTTP server on the given port on the local machine.  Port
        number 0 can be used to get an arbitrary unused port.

    pydoc -b
        Start an HTTP server on an arbitrary unused port and open a web browser
        to interactively browse documentation.  This option can be used in
        combination with -n and/or -p.

    pydoc -w <name> ...
        Write out the HTML documentation for a module to a file in the current
        directory.  If <name> contains a '\', it is treated as a filename; if
        it names a directory, documentation is written for all the contents.

    "###);

    // Test with explicit .cmd extension
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("foo")
        .arg("custom_pydoc.cmd"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pydoc - the Python documentation tool

    pydoc <name> ...
        Show text documentation on something.  <name> may be the name of a
        Python keyword, topic, function, module, or package, or a dotted
        reference to a class or function within a module or module in a
        package.  If <name> contains a '\', it is used as the path to a
        Python source file to document. If name is 'keywords', 'topics',
        or 'modules', a listing of these things is displayed.

    pydoc -k <keyword>
        Search for a keyword in the synopsis lines of all available modules.

    pydoc -n <hostname>
        Start an HTTP server with the given hostname (default: localhost).

    pydoc -p <port>
        Start an HTTP server on the given port on the local machine.  Port
        number 0 can be used to get an arbitrary unused port.

    pydoc -b
        Start an HTTP server on an arbitrary unused port and open a web browser
        to interactively browse documentation.  This option can be used in
        combination with -n and/or -p.

    pydoc -w <name> ...
        Write out the HTML documentation for a module to a file in the current
        directory.  If <name> contains a '\', it is treated as a filename; if
        it names a directory, documentation is written for all the contents.

    "###);

    // Test with explicit .ps1 extension
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("foo")
        .arg("custom_pydoc.ps1"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pydoc - the Python documentation tool

    pydoc <name> ...
        Show text documentation on something.  <name> may be the name of a
        Python keyword, topic, function, module, or package, or a dotted
        reference to a class or function within a module or module in a
        package.  If <name> contains a '\', it is used as the path to a
        Python source file to document. If name is 'keywords', 'topics',
        or 'modules', a listing of these things is displayed.

    pydoc -k <keyword>
        Search for a keyword in the synopsis lines of all available modules.

    pydoc -n <hostname>
        Start an HTTP server with the given hostname (default: localhost).

    pydoc -p <port>
        Start an HTTP server on the given port on the local machine.  Port
        number 0 can be used to get an arbitrary unused port.

    pydoc -b
        Start an HTTP server on an arbitrary unused port and open a web browser
        to interactively browse documentation.  This option can be used in
        combination with -n and/or -p.

    pydoc -w <name> ...
        Write out the HTML documentation for a module to a file in the current
        directory.  If <name> contains a '\', it is treated as a filename; if
        it names a directory, documentation is written for all the contents.

    "###);

    // Test with explicit .exe extension
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("foo")
        .arg("custom_pydoc")
        .env(EnvVars::PATH, bin_dir.as_os_str()), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pydoc - the Python documentation tool

    pydoc <name> ...
        Show text documentation on something.  <name> may be the name of a
        Python keyword, topic, function, module, or package, or a dotted
        reference to a class or function within a module or module in a
        package.  If <name> contains a '\', it is used as the path to a
        Python source file to document. If name is 'keywords', 'topics',
        or 'modules', a listing of these things is displayed.

    pydoc -k <keyword>
        Search for a keyword in the synopsis lines of all available modules.

    pydoc -n <hostname>
        Start an HTTP server with the given hostname (default: localhost).

    pydoc -p <port>
        Start an HTTP server on the given port on the local machine.  Port
        number 0 can be used to get an arbitrary unused port.

    pydoc -b
        Start an HTTP server on an arbitrary unused port and open a web browser
        to interactively browse documentation.  This option can be used in
        combination with -n and/or -p.

    pydoc -w <name> ...
        Write out the HTML documentation for a module to a file in the current
        directory.  If <name> contains a '\', it is treated as a filename; if
        it names a directory, documentation is written for all the contents.

    "###);

    // Test without explicit extension (.exe should be used)
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("foo")
        .arg("custom_pydoc")
        .env(EnvVars::PATH, bin_dir.as_os_str()), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    pydoc - the Python documentation tool

    pydoc <name> ...
        Show text documentation on something.  <name> may be the name of a
        Python keyword, topic, function, module, or package, or a dotted
        reference to a class or function within a module or module in a
        package.  If <name> contains a '\', it is used as the path to a
        Python source file to document. If name is 'keywords', 'topics',
        or 'modules', a listing of these things is displayed.

    pydoc -k <keyword>
        Search for a keyword in the synopsis lines of all available modules.

    pydoc -n <hostname>
        Start an HTTP server with the given hostname (default: localhost).

    pydoc -p <port>
        Start an HTTP server on the given port on the local machine.  Port
        number 0 can be used to get an arbitrary unused port.

    pydoc -b
        Start an HTTP server on an arbitrary unused port and open a web browser
        to interactively browse documentation.  This option can be used in
        combination with -n and/or -p.

    pydoc -w <name> ...
        Write out the HTML documentation for a module to a file in the current
        directory.  If <name> contains a '\', it is treated as a filename; if
        it names a directory, documentation is written for all the contents.

    "###);

    Ok(())
}

#[test]
fn tool_run_reresolve_python() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_filtered_counts()
        .with_tool_dirs();
    let foo_dir = context.temp_dir.child("foo");
    let foo_pyproject_toml = foo_dir.child("pyproject.toml");

    foo_pyproject_toml.write_str(indoc! { r#"
        [project]
        name = "foo"
        version = "1.0.0"
        requires-python = ">=3.12"
        dependencies = []

        [project.scripts]
        foo = "foo:run"
        "#
    })?;
    let foo_project_src = foo_dir.child("src");
    let foo_module = foo_project_src.child("foo");
    let foo_init = foo_module.child("__init__.py");
    foo_init.write_str(indoc! { r#"
        import sys

        def run():
            print(".".join(str(key) for key in sys.version_info[:2]))
       "#
    })?;

    // Although 3.11 is first on the path, we'll re-resolve with 3.12 because the `requires-python`
    // is not compatible with 3.11.
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("./foo")
        .arg("foo"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + foo==1.0.0 (from file://[TEMP_DIR]/foo)
    ");

    // When an incompatible Python version is explicitly requested, we should not re-resolve
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("./foo")
        .arg("--python")
        .arg("3.11")
        .arg("foo"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving tool dependencies
      cause: Because the current Python version (3.11.[X]) does not satisfy Python>=3.12 and foo==1.0.0 depends on Python>=3.12, we can conclude that foo==1.0.0 cannot be used.
             And because only foo==1.0.0 is available and you require foo, we can conclude that your requirements are unsatisfiable.
    ");

    // Unless the discovered interpreter is compatible with the request
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg("./foo")
        .arg("--python")
        .arg(">=3.11")
        .arg("foo"), @"
    exit_code: 0 (success)
    ----- stdout -----
    3.12

    ----- stderr -----
    Resolved [N] packages in [TIME]
    ");

    Ok(())
}

/// Test that Windows executable resolution works correctly for package names with dots.
/// This test verifies the fix for the bug where package names containing dots were
/// incorrectly handled when adding Windows executable extensions.
#[cfg(windows)]
#[test]
fn tool_run_windows_dotted_package_name() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filtered_counts()
        .with_tool_dirs();

    // Copy the test package to a temporary location
    let workspace_packages = context.workspace_root.join("test").join("packages");
    let test_package_source = workspace_packages.join("package.name.with.dots");
    let test_package_dest = context.temp_dir.child("package.name.with.dots");

    copy_dir_ignore(&test_package_source, &test_package_dest)?;

    // Test that uv tool run can find and execute the dotted package name
    uv_snapshot!(context.filters(), context.tool_run()
        .arg("--from")
        .arg(test_package_dest.path())
        .arg("package.name.with.dots"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    package.name.with.dots version 0.1.0

    ----- stderr -----
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + package-name-with-dots==0.1.0 (from file://[TEMP_DIR]/package.name.with.dots)
    "###);

    Ok(())
}

/// Regression test for <https://github.com/astral-sh/uv/issues/17436>
#[tokio::test]
async fn tool_run_latest_keyring_auth() {
    let keyring_context = uv_test::test_context!("3.12");

    // Install our keyring plugin
    keyring_context
        .pip_install()
        .arg(
            keyring_context
                .workspace_root
                .join("test")
                .join("packages")
                .join("keyring_test_plugin"),
        )
        .assert()
        .success();

    let proxy = crate::pypi_proxy::start().await;

    let context = uv_test::test_context!("3.12")
        .with_exclude_newer("2025-01-18T00:00:00Z")
        .with_filtered_counts()
        .with_tool_dirs();
    let bin_dir = context.temp_dir.child("bin");

    // Combine keyring venv bin with tool bin directory to avoid PATH warnings.
    let path = std::env::join_paths([venv_bin_path(&keyring_context.venv), bin_dir.to_path_buf()])
        .unwrap();

    // Test that the keyring is consulted during the @latest version lookup.
    uv_snapshot!(context.filters(), context.tool_install()
        .arg("--index")
        .arg(proxy.username_url("public", "/basic-auth/simple"))
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("executable-application@latest")
        .env(EnvVars::KEYRING_TEST_CREDENTIALS, format!(r#"{{"{host}": {{"public": "heron"}}}}"#, host = proxy.host_port()))
        .env(EnvVars::PATH, path), @"
    exit_code: 0 (success)
    ----- stderr -----
    Keyring request for public@http://[LOCALHOST]/basic-auth/simple
    Keyring request for public@[LOCALHOST]
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + executable-application==0.3.0
    Installed 1 executable: app
    ");
}
