use anyhow::Result;
use assert_cmd::assert::OutputAssertExt;
use assert_fs::prelude::*;
use indoc::indoc;
use insta::assert_snapshot;

use uv_static::EnvVars;
use uv_test::uv_snapshot;

/// The workspace discovered while resolving settings is reused by `uv format`.
#[test]
fn format_reuses_settings_workspace_discovery() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = "root"
            version = "0.1.0"
            requires-python = ">=3.12"

            [tool.uv.workspace]
            members = ["member"]
        "#})?;
    let member = context.temp_dir.child("member");
    member.create_dir_all()?;
    member.child("pyproject.toml").write_str(indoc! {r#"
        [project]
        name = "member"
        version = "0.1.0"
    "#})?;
    context.temp_dir.child("main.py").write_str("x = 1\n")?;

    uv_snapshot!(context.filters(), context.format()
        .arg("--check")
        .env(EnvVars::RUST_LOG, "uv_workspace=trace"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file already formatted

    ----- stderr -----
    DEBUG Found workspace root: [TEMP_DIR]/
    TRACE Discovering workspace members for: [TEMP_DIR]/
    DEBUG Adding root workspace member: [TEMP_DIR]/
    TRACE Processing workspace member: member
    DEBUG Adding discovered workspace member: [TEMP_DIR]/member
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    DEBUG Found project root: [TEMP_DIR]/
    ");

    Ok(())
}

#[test]
fn format_project() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format(), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the file was formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x = 1");

    Ok(())
}

#[test]
#[cfg(feature = "test-pypi")]
fn format_uses_ruff_from_environment() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let tool_dir = context.root.child("tools");
    let bin_dir = context.root.child("tool-bin");

    context
        .tool_install()
        .arg("ruff==0.3.4")
        .env(EnvVars::UV_TOOL_DIR, tool_dir.as_os_str())
        .env(EnvVars::XDG_BIN_HOME, bin_dir.as_os_str())
        .assert()
        .success();

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str("x    = 1")?;
    let ruff = bin_dir.child(format!("ruff{}", std::env::consts::EXE_SUFFIX));

    uv_snapshot!(
        context.filters(),
        context
            .format()
            .arg("--version")
            .arg(">=999.0.0")
            .arg("--show-version")
            .env(EnvVars::RUFF, ruff.as_os_str()),
        @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ruff 0.3.4
    "
    );

    assert_snapshot!(context.read("main.py"), @"x = 1");

    Ok(())
}

#[test]
fn format_missing_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format(), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the file was formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x = 1");

    Ok(())
}

#[test]
fn format_missing_project_in_pyproject_toml() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    // Create an empty pyproject.toml with no [project] section
    context.temp_dir.child("pyproject.toml");

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format(), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the file was formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x = 1");

    Ok(())
}

#[test]
fn format_unmanaged_project() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []

        [tool.uv]
        managed = false
    "#})?;

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format(), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the file was formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x = 1");

    Ok(())
}

#[test]
fn format_from_project_root() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    let subdir = context.temp_dir.child("subdir");
    fs_err::create_dir_all(&subdir)?;

    // Using format from a subdirectory should still run in the project root
    uv_snapshot!(context.filters(), context.format().current_dir(&subdir), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the file was formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x = 1");

    Ok(())
}

#[test]
fn format_no_project() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format().arg("--no-project"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the file was formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x = 1");

    Ok(())
}

#[test]
fn format_relative_project() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("project").child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create an unformatted Python file in the relative project
    let relative_project_main_py = context.temp_dir.child("project").child("main.py");
    relative_project_main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    // Create another unformatted Python file in the root directory
    let root_main_py = context.temp_dir.child("main.py");
    root_main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format().arg("--project").arg("project"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the relative project file was formatted
    let relative_project_content = context.read("project/main.py");
    assert_snapshot!(relative_project_content, @"x = 1");

    // Check that the root file was not formatted
    let root_content = context.read("main.py");
    assert_snapshot!(root_content, @"x    = 1");

    Ok(())
}

#[test]
fn format_fails_malformed_pyproject() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str("malformed pyproject.toml")?;

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format(), @"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: Failed to parse `pyproject.toml` during settings discovery:
      TOML parse error at line 1, column 11
        |
      1 | malformed pyproject.toml
        |           ^
      key with no value, expected `=`

    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 1, column 11
               |
             1 | malformed pyproject.toml
               |           ^
             key with no value, expected `=`
    ");

    // Check that the file is not formatted
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @"x    = 1");

    Ok(())
}

#[test]
fn format_check() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format().arg("--check"), @"
    exit_code: 1 (failure)
    ----- stdout -----
    Would reformat: main.py
    1 file would be reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Verify the file wasn't modified
    let content = context.read("main.py");
    assert_snapshot!(content, @"x    = 1");

    Ok(())
}

#[test]
fn format_diff() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create an unformatted Python file
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format().arg("--diff"), @"
    exit_code: 1 (failure)
    ----- stdout -----
    --- main.py
    +++ main.py
    @@ -1 +1 @@
    -x    = 1
    +x = 1


    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    1 file would be reformatted
    ");

    // Verify the file wasn't modified
    let content = context.read("main.py");
    assert_snapshot!(content, @"x    = 1");

    Ok(())
}

#[test]
fn format_with_ruff_args() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create a Python file with a long line
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r#"
        def hello():
            print("This is a very long line that should normally be wrapped by the formatter but we will configure it to have a longer line length")
    "#})?;

    // Run format with custom line length
    uv_snapshot!(context.filters(), context.format().arg("--").arg("main.py").arg("--line-length").arg("200"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file left unchanged

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Check that the line wasn't wrapped (since we set a long line length)
    let formatted_content = context.read("main.py");
    assert_snapshot!(formatted_content, @r#"
    def hello():
        print("This is a very long line that should normally be wrapped by the formatter but we will configure it to have a longer line length")
    "#);

    Ok(())
}

#[test]
fn format_specific_files() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    // Create multiple unformatted Python files
    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    let utils_py = context.temp_dir.child("utils.py");
    utils_py.write_str(indoc! {r"
        x    = 1
    "})?;

    uv_snapshot!(context.filters(), context.format().arg("--").arg("main.py"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    let main_content = context.read("main.py");
    assert_snapshot!(main_content, @"x = 1");

    // Unchanged
    let utils_content = context.read("utils.py");
    assert_snapshot!(utils_content, @"x    = 1");

    Ok(())
}

#[test]
fn format_version_option() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = []
    "#})?;

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    // Run format with specific Ruff version
    // TODO(zanieb): It'd be nice to assert on the version used here somehow? Maybe we should emit
    // the version we're using to stderr? Alas there's not a way to get the Ruff version from the
    // format command :)
    uv_snapshot!(context.filters(), context.format().arg("--version").arg("0.8.2"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    // Building an HTTP client logs its timeouts, even offline. A cached pin should skip that setup.
    uv_snapshot!(context.filters(), context.format()
        .arg("--version").arg("0.8.2")
        .arg("--offline")
        .arg("--check")
        .env(EnvVars::RUST_LOG, "uv_client::base_client=debug"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file already formatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ");

    Ok(())
}

#[test]
fn format_version_constraints() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = []
    "#})?;

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    // Run format with version constraints - should find the latest version matching >=0.8.0
    uv_snapshot!(context.filters(), context.format().arg("--version").arg(">=0.8.0").arg("--show-version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ruff 0.15.1
    ");

    Ok(())
}

#[test]
fn format_version_latest() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = []
    "#})?;

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    // Run format with --version latest - should fetch the latest version from the manifest
    uv_snapshot!(context.filters(), context.format().arg("--version").arg("latest").arg("--show-version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ruff 0.15.1
    ");

    Ok(())
}

#[test]
fn format_exclude_newer() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = []
    "#})?;

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    // Run format with a different --exclude-newer value than the default (2025-01-01)
    // This verifies that the flag is respected for version resolution
    uv_snapshot!(context.filters(), context.format().arg("--exclude-newer").arg("2026-01-01").arg("--version").arg("latest").arg("--show-version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    1 file reformatted

    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    ruff 0.14.10
    ");

    Ok(())
}

#[test]
fn format_no_matching_version() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]).with_filter((
        r"\b[a-z0-9_]+-(?:apple|pc|unknown)-[a-z0-9_]+(?:-[a-z0-9_]+)?\b",
        "[PLATFORM]",
    ));

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.11"
        dependencies = []
    "#})?;

    let main_py = context.temp_dir.child("main.py");
    main_py.write_str(indoc! {r"
        x    = 1
    "})?;

    // Run format with impossible version constraints - should fail
    uv_snapshot!(context.filters(), context.format().arg("--version").arg(">=999.0.0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: `uv format` is experimental and may change without warning. Pass `--preview-features format-command` to disable this warning.
    error: Failed to find ruff version matching: >=999.0.0
      cause: No version of ruff found matching `>=999.0.0` for platform `[PLATFORM]`
    ");

    Ok(())
}
