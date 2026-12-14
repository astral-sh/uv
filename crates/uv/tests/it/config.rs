use anyhow::Result;
use assert_fs::prelude::*;
use indoc::indoc;
use uv_static::EnvVars;
use uv_test::uv_snapshot;

#[test]
fn config_dir() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("dir")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    [UV_USER_CONFIG_DIR]/
    ");

    Ok(())
}

#[test]
fn config_files_and_precedence() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let user_uv_toml = context.user_config_dir.child("uv").child("uv.toml");
    user_uv_toml.write_str(indoc! {r#"
        python-preference = "only-managed"
        exclude-newer = "2025-01-01T00:00:00Z"
        [pip]
        index-url = "https://user.example.com/simple"
    "#})?;

    let project_uv_toml = context.temp_dir.child("uv.toml");
    project_uv_toml.write_str(indoc! {r#"
        exclude-newer = "2026-01-01T00:00:00Z"
        [pip]
        extra-index-url = ["https://project-extra.example.com/simple"]
    "#})?;

    let mut filters = context.filters();
    filters.push((r"\tsystem\t.*", "\tsystem\t[SYSTEM_CONFIG]"));

    uv_snapshot!(filters, context.command()
        .arg("config")
        .arg("files")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    project	[TEMP_DIR]/uv.toml	(exists)
    user	[UV_USER_CONFIG_DIR]/uv.toml	(exists)
    ");

    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("list")
        .arg("--show-origin")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    project:[TEMP_DIR]/uv.toml	exclude-newer = \"2026-01-01T00:00:00Z\"
    project:[TEMP_DIR]/uv.toml	pip.extra-index-url = [\"https://project-extra.example.com/simple\"]
    user:[UV_USER_CONFIG_DIR]/uv.toml	pip.index-url = \"https://user.example.com/simple\"
    user:[UV_USER_CONFIG_DIR]/uv.toml	python-preference = \"only-managed\"
    ");

    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("get")
        .arg("exclude-newer")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    2026-01-01T00:00:00Z
    ");

    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("get")
        .arg("pip.index-url")
        .arg("--output-format")
        .arg("json")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    \"https://user.example.com/simple\"
    ");

    Ok(())
}

#[test]
fn config_get_unset_and_unknown() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    // Valid key that is not configured exits with failure (1).
    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("get")
        .arg("exclude-newer")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 1 (failure)
    ");

    // Unknown key returns a clear error.
    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("get")
        .arg("not-a-real-setting")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Unknown configuration key `not-a-real-setting`
    ");

    Ok(())
}

#[test]
fn config_pyproject_and_no_config() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc! {r#"
        [project]
        name = "demo"
        version = "0.1.0"

        [tool.uv]
        compile-bytecode = true
    "#})?;

    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("get")
        .arg("compile-bytecode")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ----- stdout -----
    true
    ");

    uv_snapshot!(context.filters(), context.command()
        .arg("config")
        .arg("list")
        .arg("--no-config")
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1")
        .env(EnvVars::UV_PREVIEW_FEATURES, "config"), @"
    exit_code: 0 (success)
    ");

    Ok(())
}
