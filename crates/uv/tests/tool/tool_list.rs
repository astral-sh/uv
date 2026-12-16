use anyhow::Result;
use assert_cmd::assert::OutputAssertExt;
use assert_fs::fixture::PathChild;
use fs_err as fs;
use indoc::formatdoc;
use insta::assert_snapshot;
use uv_static::EnvVars;
use uv_test::uv_snapshot;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[test]
fn tool_list() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black`
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_list(), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0
    - black
    - blackd
    ");
}

#[test]
fn tool_list_paths() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black`
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.tool_list().arg("--show-paths"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    ");
}

#[cfg(windows)]
#[test]
fn tool_list_paths_windows() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .clear_filters()
        .with_filtered_windows_temp_dir()
        .with_tool_dirs();

    // Install `black`
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    uv_snapshot!(context.filters_without_standard_filters(), context.tool_list().arg("--show-paths"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 ([TEMP_DIR]\tools\black)
    - black ([TEMP_DIR]\bin\black.exe)
    - blackd ([TEMP_DIR]\bin\blackd.exe)
    "###);
}

#[test]
fn tool_list_empty() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    uv_snapshot!(context.filters(), context.tool_list(), @"
    exit_code: 0 (success)
    ----- stderr -----
    No tools installed
    ");
}

#[test]
fn tool_list_outdated_empty() {
    let context = uv_test::test_context_with_versions!(&[])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // With no tools installed, `--outdated` should produce the same output as the base case.
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--outdated"), @"
    exit_code: 0 (success)
    ----- stderr -----
    No tools installed
    ");
}

#[test]
fn tool_list_outdated() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install an older version of `black`.
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // With `--outdated`, the installed (older) version should be listed with the latest version.
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--outdated"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [latest: 24.3.0]
    - black
    - blackd
    ");
}

#[tokio::test]
async fn tool_list_outdated_respects_configured_index() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/simple/black/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{
                "meta": { "api-version": "1.1" },
                "name": "black",
                "files": [{
                    "filename": "black-99.0.0-py3-none-any.whl",
                    "url": "black-99.0.0-py3-none-any.whl",
                    "hashes": {},
                    "upload-time": "2024-03-24T00:00:00Z"
                }]
            }"#,
            "application/vnd.pypi.simple.v1+json",
        ))
        .expect(1)
        .mount(&server)
        .await;

    fs::write(
        context.temp_dir.child("uv.toml"),
        formatdoc! {r#"
            [[index]]
            name = "ordinary"
            url = "{}/simple"
            default = true
        "#, server.uri()},
    )?;

    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--outdated")
    .arg("--config-file")
    .arg(context.temp_dir.child("uv.toml").as_os_str()), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [latest: 99.0.0]
    - black
    - blackd
    ");

    Ok(())
}

/// If a tool was installed before its proxy was configured, `uv tool list --outdated`
/// must use the new proxy to check for updates.
#[tokio::test]
async fn tool_list_outdated_uses_proxy_index_from_env() {
    let context = uv_test::test_context!("3.12").with_tool_dirs();
    let server = MockServer::start().await;
    context
        .tool_install()
        .arg("--no-config")
        .arg(
            context
                .workspace_root
                .join("test/links/simple_launcher-0.1.0-py3-none-any.whl"),
        )
        .env(
            EnvVars::UV_DEFAULT_INDEX,
            format!("private={}/upstream", server.uri()),
        )
        .assert()
        .success();

    Mock::given(method("GET"))
        .and(path("/upstream/simple-launcher/"))
        .respond_with(ResponseTemplate::new(404))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mirror/simple-launcher/"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.tool_list()
        .arg("--outdated")
        .arg("--no-config")
        .env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/mirror", server.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "private")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", server.uri()))
        .env(EnvVars::index_artifact_base_url("PRIVATE"), format!("{}/packages/", server.uri())), @"
    exit_code: 0 (success)
    ");
}

#[test]
fn tool_list_outdated_respects_exclude_newer() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` with a persisted `exclude-newer` cutoff.
    context
        .tool_install()
        .arg("black")
        .arg("--exclude-newer")
        .arg("2024-03-25T00:00:00Z")
        .assert()
        .success();

    // `--outdated` should respect the stored tool settings and avoid flagging upgrades that
    // `uv tool upgrade` would intentionally skip.
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--outdated"), @"
    exit_code: 0 (success)
    ");
}

#[test]
fn tool_list_outdated_recomputes_relative_exclude_newer() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` with a relative `exclude-newer` cutoff that initially resolves to 2024-03-01.
    context
        .tool_install()
        .arg("black")
        .arg("--exclude-newer")
        .arg("3 weeks")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .env(
            EnvVars::UV_INTERNAL__TEST_CURRENT_TIMESTAMP,
            "2024-03-22T00:00:00Z",
        )
        .assert()
        .success();

    // Recompute the stored span at a later time so `black` is considered outdated.
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--outdated")
    .env_remove(EnvVars::UV_EXCLUDE_NEWER)
    .env(EnvVars::UV_INTERNAL__TEST_CURRENT_TIMESTAMP, "2024-04-15T00:00:00Z"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [latest: 24.3.0]
    - black
    - blackd
    ");
}

#[test]
fn tool_list_outdated_cli_exclude_newer() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install an older version of `black`.
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // `--exclude-newer` should filter out releases newer than the cutoff when determining the
    // latest available tool version.
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--outdated")
    .arg("--exclude-newer")
    .arg("2024-03-01T00:00:00Z"), @"
    exit_code: 0 (success)
    ");
}

#[test]
fn tool_list_missing_receipt() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();
    let tool_dir = context.temp_dir.child("tools");

    // Install `black`
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    fs_err::remove_file(tool_dir.join("black").join("uv-receipt.toml")).unwrap();

    uv_snapshot!(context.filters(), context.tool_list(), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Ignoring malformed tool `black`
      hint: Run `uv tool uninstall black` to remove it.
    ");
}

#[test]
fn tool_list_bad_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_python_names()
        .with_filtered_virtualenv_bin()
        .with_filtered_exe_suffix()
        .with_tool_dirs();
    let tool_dir = context.temp_dir.child("tools");

    // Install `black`
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // Install `ruff`
    context.tool_install().arg("ruff==0.3.4").assert().success();

    let venv_path = uv_test::venv_bin_path(tool_dir.path().join("black"));
    // Remove the python interpreter for black
    fs::remove_dir_all(venv_path.clone())?;

    uv_snapshot!(
        context.filters(),
        context
            .tool_list()

            ,
        @"
    exit_code: 0 (success)
    ----- stdout -----
    ruff v0.3.4
    - ruff

    ----- stderr -----
    warning: Invalid environment at `tools/black`: missing Python executable at `tools/black/[BIN]/[PYTHON]`
      hint: Run `uv tool install black --reinstall` to reinstall it.
    "
    );

    Ok(())
}

#[test]
fn tool_list_deprecated() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();
    let tool_dir = context.temp_dir.child("tools");

    // Install `black`
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // Ensure that we have a modern tool receipt.
    insta::with_settings!({
        filters => context.filters(),
    }, {
        assert_snapshot!(context.read("tools/black/uv-receipt.toml"), @r#"
        [tool]
        requirements = [{ name = "black", specifier = "==24.2.0" }]
        entrypoints = [
            { name = "black", install-path = "[TEMP_DIR]/bin/black", from = "black" },
            { name = "blackd", install-path = "[TEMP_DIR]/bin/blackd", from = "black" },
        ]

        [tool.options]
        exclude-newer = "2024-03-25T00:00:00Z"
        "#);
    });

    // Replace with a legacy receipt.
    fs::write(
        tool_dir.join("black").join("uv-receipt.toml"),
        r#"
        [tool]
        requirements = ["black==24.2.0"]
        entrypoints = [
            { name = "black", install-path = "[TEMP_DIR]/bin/black", from = "black" },
            { name = "blackd", install-path = "[TEMP_DIR]/bin/blackd", from = "black" },
        ]
        "#,
    )?;

    // Ensure that we can still list the tool.
    uv_snapshot!(context.filters(), context.tool_list(), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0
    - black
    - blackd
    ");

    // Replace with an invalid receipt.
    fs::write(
        tool_dir.join("black").join("uv-receipt.toml"),
        r#"
        [tool]
        requirements = ["black<>24.2.0"]
        entrypoints = [
            { name = "black", install-path = "[TEMP_DIR]/bin/black", from = "black" },
            { name = "blackd", install-path = "[TEMP_DIR]/bin/blackd", from = "black" },
        ]
        "#,
    )?;

    // Ensure that listing fails.
    uv_snapshot!(context.filters(), context.tool_list(), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Ignoring malformed tool `black`
      hint: Run `uv tool uninstall black` to remove it.
    ");

    Ok(())
}

#[test]
fn tool_list_show_version_specifiers() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` with a version specifier
    context
        .tool_install()
        .arg("black<24.3.0")
        .assert()
        .success();

    // Install `flask`
    context.tool_install().arg("flask").assert().success();

    uv_snapshot!(context.filters(), context.tool_list().arg("--show-version-specifiers"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: <24.3.0]
    - black
    - blackd
    flask v3.0.2
    - flask
    ");

    // with paths
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-version-specifiers").arg("--show-paths"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: <24.3.0] ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    flask v3.0.2 ([TEMP_DIR]/tools/flask)
    - flask ([TEMP_DIR]/bin/flask)
    ");
}

#[test]
fn tool_list_show_with() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` without additional requirements
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // Install `flask` with additional requirements
    context
        .tool_install()
        .arg("flask")
        .arg("--with")
        .arg("requests")
        .arg("--with")
        .arg("black==24.2.0")
        .assert()
        .success();

    // Install `ruff` with version specifier and additional requirements
    context
        .tool_install()
        .arg("ruff==0.3.4")
        .arg("--with")
        .arg("requests")
        .assert()
        .success();

    // Test with --show-with
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-with"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0
    - black
    - blackd
    flask v3.0.2 [with: requests, black==24.2.0]
    - flask
    ruff v0.3.4 [with: requests]
    - ruff
    ");

    // Test with both --show-with and --show-paths
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-with").arg("--show-paths"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    flask v3.0.2 [with: requests, black==24.2.0] ([TEMP_DIR]/tools/flask)
    - flask ([TEMP_DIR]/bin/flask)
    ruff v0.3.4 [with: requests] ([TEMP_DIR]/tools/ruff)
    - ruff ([TEMP_DIR]/bin/ruff)
    ");

    // Test with both --show-with and --show-version-specifiers
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-with").arg("--show-version-specifiers"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: ==24.2.0]
    - black
    - blackd
    flask v3.0.2 [with: requests, black==24.2.0]
    - flask
    ruff v0.3.4 [required: ==0.3.4] [with: requests]
    - ruff
    ");

    // Test with all flags
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--show-with")
    .arg("--show-version-specifiers")
    .arg("--show-paths"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: ==24.2.0] ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    flask v3.0.2 [with: requests, black==24.2.0] ([TEMP_DIR]/tools/flask)
    - flask ([TEMP_DIR]/bin/flask)
    ruff v0.3.4 [required: ==0.3.4] [with: requests] ([TEMP_DIR]/tools/ruff)
    - ruff ([TEMP_DIR]/bin/ruff)
    ");
}

#[test]
fn tool_list_show_extras() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` without extras
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // Install `flask` with extras and additional requirements
    context
        .tool_install()
        .arg("flask[async,dotenv]")
        .arg("--with")
        .arg("requests")
        .assert()
        .success();

    // Test with --show-extras only
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-extras"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0
    - black
    - blackd
    flask v3.0.2 [extras: async, dotenv]
    - flask
    ");

    // Test with both --show-extras and --show-with
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-extras").arg("--show-with"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0
    - black
    - blackd
    flask v3.0.2 [extras: async, dotenv] [with: requests]
    - flask
    ");

    // Test with --show-extras and --show-paths
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-extras").arg("--show-paths"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    flask v3.0.2 [extras: async, dotenv] ([TEMP_DIR]/tools/flask)
    - flask ([TEMP_DIR]/bin/flask)
    ");

    // Test with --show-extras and --show-version-specifiers
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-extras").arg("--show-version-specifiers"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: ==24.2.0]
    - black
    - blackd
    flask v3.0.2 [extras: async, dotenv]
    - flask
    ");

    // Test with all flags including --show-extras
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--show-extras")
    .arg("--show-with")
    .arg("--show-version-specifiers")
    .arg("--show-paths"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: ==24.2.0] ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    flask v3.0.2 [extras: async, dotenv] [with: requests] ([TEMP_DIR]/tools/flask)
    - flask ([TEMP_DIR]/bin/flask)
    ");
}

#[test]
fn tool_list_show_python() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` with python 3.12
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // Test with --show-python
    uv_snapshot!(context.filters(), context.tool_list().arg("--show-python"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [CPython 3.12.[X]]
    - black
    - blackd
    ");
}

#[test]
fn tool_list_show_all() {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_exe_suffix()
        .with_tool_dirs();

    // Install `black` without extras
    context
        .tool_install()
        .arg("black==24.2.0")
        .assert()
        .success();

    // Install `flask` with extras and additional requirements
    context
        .tool_install()
        .arg("flask[async,dotenv]")
        .arg("--with")
        .arg("requests")
        .assert()
        .success();

    // Test with all flags
    uv_snapshot!(context.filters(), context.tool_list()
    .arg("--show-extras")
    .arg("--show-with")
    .arg("--show-version-specifiers")
    .arg("--show-paths")
    .arg("--show-python"), @"
    exit_code: 0 (success)
    ----- stdout -----
    black v24.2.0 [required: ==24.2.0] [CPython 3.12.[X]] ([TEMP_DIR]/tools/black)
    - black ([TEMP_DIR]/bin/black)
    - blackd ([TEMP_DIR]/bin/blackd)
    flask v3.0.2 [extras: async, dotenv] [with: requests] [CPython 3.12.[X]] ([TEMP_DIR]/tools/flask)
    - flask ([TEMP_DIR]/bin/flask)
    ");
}
