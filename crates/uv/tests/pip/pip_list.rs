use anyhow::Result;
use assert_cmd::prelude::*;
use assert_fs::fixture::ChildPath;
use assert_fs::fixture::FileWriteStr;
use assert_fs::fixture::PathChild;
use assert_fs::prelude::*;
use indoc::{formatdoc, indoc};

use uv_static::EnvVars;
#[cfg(feature = "test-python")]
use uv_test::packse::PackseServer;
use uv_test::uv_snapshot;

#[test]
fn list_empty_columns() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_list()
        .arg("--format")
        .arg("columns"), @"
    exit_code: 0 (success)
    "
    );
}

#[test]
fn list_empty_freeze() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_list()
        .arg("--format")
        .arg("freeze"), @"
    exit_code: 0 (success)
    "
    );
}

#[test]
fn list_empty_json() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_list()
        .arg("--format")
        .arg("json"), @"
    exit_code: 0 (success)
    ----- stdout -----
    []
    "
    );
}

#[test]
fn list_editable_non_file_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let dist_info = ChildPath::new(context.site_packages()).child("project-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: project
        Version: 1.0.0
    "})?;
    dist_info
        .child("direct_url.json")
        .write_str(r#"{"url":"https://example.com/project","dir_info":{"editable":true}}"#)?;

    uv_snapshot!(context.pip_list(), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version
    ------- -------
    project 1.0.0
    ");

    uv_snapshot!(context.pip_list().arg("--format=json"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [{"name":"project","version":"1.0.0"}]
    "#);

    Ok(())
}

#[test]
#[cfg(all(unix, feature = "test-python"))]
fn list_json_preserves_editable_path_without_color() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filter((r"\x7f", "[DEL]"));
    let dist_info = ChildPath::new(context.site_packages()).child("project-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: project
        Version: 1.0.0
    "})?;
    dist_info
        .child("direct_url.json")
        .write_str(r#"{"url":"file:///src%7Fcase","dir_info":{"editable":true}}"#)?;
    uv_snapshot!(context.filters(), context.pip_list().args(["--format=json", "--color=never"]), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [{"name":"project","version":"1.0.0","editable_project_location":"/src[DEL]case"}]
    "#);
    Ok(())
}

/// An invalid direct URL emits a warning and leaves the installed distribution usable by version.
#[test]
#[cfg(feature = "test-python")]
fn list_invalid_direct_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let dist_info = ChildPath::new(context.site_packages()).child("project-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: project
        Version: 1.0.0
    "})?;
    dist_info
        .child("direct_url.json")
        .write_str(r#"{"url":"not-a-url","archive_info":{}}"#)?;

    uv_snapshot!(context.pip_list()
        .arg("--format=freeze")
        .env(EnvVars::RUST_LOG, "uv_distribution_types::installed=warn"), @"
    exit_code: 0 (success)
    ----- stdout -----
    project==1.0.0

    ----- stderr -----
    WARN Failed to parse direct URL: relative URL without a base
    ");
    Ok(())
}

/// An ambiguous VCS URL emits a warning with credentials redacted and treats the installed
/// distribution as a registry distribution.
#[test]
#[cfg(feature = "test-python")]
fn list_ambiguous_direct_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let dist_info = ChildPath::new(context.site_packages()).child("project-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: project
        Version: 1.0.0
    "})?;
    dist_info.child("direct_url.json").write_str(
        r#"{"url":"https://user/name:password@example.com/project.git","vcs_info":{"vcs":"git"}}"#,
    )?;

    uv_snapshot!(context.pip_list()
        .arg("--format=freeze")
        .env(EnvVars::RUST_LOG, "uv_distribution_types::installed=warn"), @"
    exit_code: 0 (success)
    ----- stdout -----
    project==1.0.0

    ----- stderr -----
    WARN Failed to parse direct URL: ambiguous user/pass authority in URL (not percent-encoded?): git+https:***@example.com/project.git
    ");
    Ok(())
}

/// Malformed JSON is an error, unlike an invalid URL in otherwise valid metadata.
#[test]
#[cfg(feature = "test-python")]
fn list_invalid_direct_url_json() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let dist_info = ChildPath::new(context.site_packages()).child("project-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: project
        Version: 1.0.0
    "})?;
    dist_info.child("direct_url.json").write_str("{")?;

    uv_snapshot!(context.filters(), context.pip_list().arg("--format=freeze"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read metadata from: [SITE_PACKAGES]/project-1.0.0.dist-info
      cause: EOF while parsing an object at line 1 column 1
    ");
    Ok(())
}

/// A missing metadata discriminator produces a schema error.
#[test]
#[cfg(feature = "test-python")]
fn list_invalid_direct_url_metadata() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let dist_info = ChildPath::new(context.site_packages()).child("project-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: project
        Version: 1.0.0
    "})?;
    dist_info
        .child("direct_url.json")
        .write_str(r#"{"url":"https://example.com/project"}"#)?;

    uv_snapshot!(context.filters(), context.pip_list().arg("--format=freeze"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read metadata from: [SITE_PACKAGES]/project-1.0.0.dist-info
      cause: data did not match any variant of untagged enum DirectUrl
    ");
    Ok(())
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_single_no_editable() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("MarkupSafe==2.1.3")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + markupsafe==2.1.3
    "
    );

    context.assert_command("import markupsafe").success();

    uv_snapshot!(context.pip_list(), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package    Version
    ---------- -------
    markupsafe 2.1.3
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-python")]
fn list_outdated_columns() -> Result<()> {
    let index = PackseServer::new("indexes/default.toml");
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.0.0")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    uv_snapshot!(context.pip_list().arg("--outdated"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version Latest Type
    ------- ------- ------ -----
    anyio   3.0.0   4.3.0  wheel
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-python")]
fn list_outdated_json() -> Result<()> {
    let index = PackseServer::new("indexes/default.toml");
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_DEFAULT_INDEX, index.index_url());

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.0.0")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    uv_snapshot!(context.pip_list().arg("--outdated").arg("--format").arg("json"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [{"name":"anyio","version":"3.0.0","latest_version":"4.3.0","latest_filetype":"wheel"}]
    "#
    );

    Ok(())
}

#[test]
fn list_outdated_find_links() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let links_dir = context.workspace_root.join("test/links");
    let first_links_dir = context.temp_dir.child("first-links");
    first_links_dir.create_dir_all()?;
    fs_err::copy(
        links_dir.join("validation-2.0.0-py3-none-any.whl"),
        first_links_dir
            .child("validation-2.0.0-py3-none-any.whl")
            .path(),
    )?;
    let second_links_dir = context.temp_dir.child("second-links");
    second_links_dir.create_dir_all()?;
    fs_err::copy(
        links_dir.join("validation-3.0.0-py3-none-any.whl"),
        second_links_dir
            .child("validation-3.0.0-py3-none-any.whl")
            .path(),
    )?;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("validation==1.0.0")
        .arg("--find-links")
        .arg(&links_dir)
        .arg("--no-index"), @r###"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + validation==1.0.0
    "###
    );

    uv_snapshot!(context.filters(), context.pip_list()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("--outdated")
        .arg("--find-links")
        .arg(first_links_dir.path())
        .arg("--find-links")
        .arg(second_links_dir.path())
        .arg("--no-index"), @r###"
    exit_code: 0 (success)
    ----- stdout -----
    Package    Version Latest Type
    ---------- ------- ------ -----
    validation 1.0.0   3.0.0  wheel
    "###
    );

    Ok(())
}

#[test]
fn list_outdated_freeze() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.pip_list().arg("--outdated").arg("--format").arg("freeze"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `--outdated` cannot be used with `--format freeze`
    "
    );
}

#[test]
#[cfg(feature = "test-git")]
fn list_outdated_git() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc::indoc! {r"
        iniconfig==1.0.0
        uv-public-pypackage @ git+https://github.com/astral-test/uv-public-pypackage@0.0.1
    "})?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + iniconfig==1.0.0
     + uv-public-pypackage==0.1.0 (from git+https://github.com/astral-test/uv-public-pypackage@0dacfd662c64cb4ceb16e6cf65a157a8b715b979)
    "
    );

    uv_snapshot!(context.pip_list().arg("--outdated"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package   Version Latest Type
    --------- ------- ------ -----
    iniconfig 1.0.0   2.0.0  wheel
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-python")]
fn list_outdated_index() -> Result<()> {
    let index = PackseServer::new("indexes/default.toml");
    let extra_index = PackseServer::new("indexes/extra.toml");
    let context = uv_test::test_context!("3.12").with_env(EnvVars::UV_INDEX_URL, index.index_url());

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str("anyio==3.0.0")?;

    uv_snapshot!(context.pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--strict"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + anyio==3.0.0
     + idna==3.6
     + sniffio==1.3.1
    "
    );

    uv_snapshot!(context.pip_list()
        .arg("--outdated")
        .arg("--index-url")
        .arg(extra_index.index_url()), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version Latest Type
    ------- ------- ------ -----
    anyio   3.0.0   3.5.0  wheel
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_editable() {
    let context = uv_test::test_context!("3.12")
        .with_filter((r"\-\-\-\-\-\-+.*", "[UNDERLINE]"))
        .with_filter(("  +", " "));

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

    uv_snapshot!(context.filters(), context.pip_list(), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version Editable project location
    [UNDERLINE]
    anyio 4.3.0
    idna 3.6
    poetry-editable 0.1.0 [WORKSPACE]/test/packages/poetry_editable
    sniffio 1.3.1
    "
    );
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_editable_only() {
    let context = uv_test::test_context!("3.12")
        .with_filter((r"\-\-\-\-\-\-+.*", "[UNDERLINE]"))
        .with_filter(("  +", " "));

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

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version Editable project location
    [UNDERLINE]
    poetry-editable 0.1.0 [WORKSPACE]/test/packages/poetry_editable
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--exclude-editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version
    [UNDERLINE]
    anyio 4.3.0
    idna 3.6
    sniffio 1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--editable")
        .arg("--exclude-editable"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: the argument '--editable' cannot be used with '--exclude-editable'

    Usage: uv pip list --cache-dir [CACHE_DIR] --editable --exclude-newer <EXCLUDE_NEWER>

    For more information, try '--help'.
    "
    );
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_exclude() {
    let context = uv_test::test_context!("3.12")
        .with_filter((r"\-\-\-\-\-\-+.*", "[UNDERLINE]"))
        .with_filter(("  +", " "));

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

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--exclude")
    .arg("numpy"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version Editable project location
    [UNDERLINE]
    anyio 4.3.0
    idna 3.6
    poetry-editable 0.1.0 [WORKSPACE]/test/packages/poetry_editable
    sniffio 1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--exclude")
    .arg("poetry-editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version
    [UNDERLINE]
    anyio 4.3.0
    idna 3.6
    sniffio 1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--exclude")
    .arg("numpy")
    .arg("--exclude")
    .arg("poetry-editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version
    [UNDERLINE]
    anyio 4.3.0
    idna 3.6
    sniffio 1.3.1
    "
    );
}

#[test]
#[cfg(feature = "test-pypi")]
#[cfg(not(windows))]
fn list_format_json() {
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

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=json"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [{"name":"anyio","version":"4.3.0"},{"name":"idna","version":"3.6"},{"name":"poetry-editable","version":"0.1.0","editable_project_location":"[WORKSPACE]/test/packages/poetry_editable"},{"name":"sniffio","version":"1.3.1"}]
    "#
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=json")
    .arg("--editable"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [{"name":"poetry-editable","version":"0.1.0","editable_project_location":"[WORKSPACE]/test/packages/poetry_editable"}]
    "#
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=json")
    .arg("--exclude-editable"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    [{"name":"anyio","version":"4.3.0"},{"name":"idna","version":"3.6"},{"name":"sniffio","version":"1.3.1"}]
    "#
    );
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_format_freeze() {
    let context = uv_test::test_context!("3.12");

    // Install the editable package.
    uv_snapshot!(context.filters(), context
        .pip_install()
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

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=freeze"), @"
    exit_code: 0 (success)
    ----- stdout -----
    anyio==4.3.0
    idna==3.6
    poetry-editable==0.1.0
    sniffio==1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=freeze")
    .arg("--editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    poetry-editable==0.1.0
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=freeze")
    .arg("--exclude-editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    anyio==4.3.0
    idna==3.6
    sniffio==1.3.1
    "
    );
}

#[test]
fn list_legacy_editable() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_filter((r"\-\-\-\-\-\-+.*", "[UNDERLINE]"))
        .with_filter(("  +", " "));

    let site_packages = ChildPath::new(context.site_packages());

    let target = context.temp_dir.child("zstandard_project");
    target.child("zstd").create_dir_all()?;
    target.child("zstd").child("__init__.py").write_str("")?;

    target.child("zstandard.egg-info").create_dir_all()?;
    target
        .child("zstandard.egg-info")
        .child("PKG-INFO")
        .write_str(
            "Metadata-Version: 2.1
Name: zstandard
Version: 0.22.0
",
        )?;

    site_packages
        .child("zstandard.egg-link")
        .write_str(target.path().to_str().unwrap())?;

    site_packages
        .child("easy-install.pth")
        .write_str(&formatdoc! {"
            something
            {}
            another thing
        ",
            target.path().to_str().unwrap()
        })?;

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--editable"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package Version Editable project location
    [UNDERLINE]
    zstandard 0.22.0 [TEMP_DIR]/zstandard_project
    "
    );

    Ok(())
}

#[test]
fn list_legacy_editable_invalid_version() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filter(("  +", " "));

    let site_packages = ChildPath::new(context.site_packages());

    let target = context.temp_dir.child("paramiko_project");
    target.child("paramiko.egg-info").create_dir_all()?;
    target
        .child("paramiko.egg-info")
        .child("PKG-INFO")
        .write_str(
            "Metadata-Version: 1.0
Name: paramiko
Version: 0.1-bulbasaur
",
        )?;
    site_packages
        .child("paramiko.egg-link")
        .write_str(target.path().to_str().unwrap())?;

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--editable"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read metadata from: [SITE_PACKAGES]/paramiko.egg-link
     cause: after parsing `0.1-b`, found `ulbasaur`, which is not part of a valid version
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_ignores_quiet_flag_format_freeze() {
    let context = uv_test::test_context!("3.12");

    // Install the editable package.
    uv_snapshot!(context.filters(), context
        .pip_install()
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

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=freeze")
    .arg("--quiet"), @"
    exit_code: 0 (success)
    ----- stdout -----
    anyio==4.3.0
    idna==3.6
    poetry-editable==0.1.0
    sniffio==1.3.1
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=freeze")
    .arg("--editable")
    .arg("--quiet"), @"
    exit_code: 0 (success)
    ----- stdout -----
    poetry-editable==0.1.0
    "
    );

    uv_snapshot!(context.filters(), context.pip_list()
    .arg("--format=freeze")
    .arg("--exclude-editable")
    .arg("--quiet"), @"
    exit_code: 0 (success)
    ----- stdout -----
    anyio==4.3.0
    idna==3.6
    sniffio==1.3.1
    "
    );
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_target() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {"
        MarkupSafe==2.1.3
        tomli==2.0.1
    "})?;

    let target = context.temp_dir.child("target");

    // Install packages to a target directory.
    context
        .pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--target")
        .arg(target.path())
        .assert()
        .success();

    // List packages in the target directory.
    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--target")
        .arg(target.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package    Version
    ---------- -------
    markupsafe 2.1.3
    tomli      2.0.1
    "
    );

    // Without --target, the packages should not be visible.
    uv_snapshot!(context.pip_list(), @"
    exit_code: 0 (success)
    "
    );

    Ok(())
}

#[test]
#[cfg(feature = "test-pypi")]
fn list_prefix() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let requirements_txt = context.temp_dir.child("requirements.txt");
    requirements_txt.write_str(indoc! {"
        MarkupSafe==2.1.3
        tomli==2.0.1
    "})?;

    let prefix = context.temp_dir.child("prefix");

    // Install packages to a prefix directory.
    context
        .pip_install()
        .arg("-r")
        .arg("requirements.txt")
        .arg("--prefix")
        .arg(prefix.path())
        .assert()
        .success();

    // List packages in the prefix directory.
    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--prefix")
        .arg(prefix.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package    Version
    ---------- -------
    markupsafe 2.1.3
    tomli      2.0.1
    "
    );

    // Without --prefix, the packages should not be visible.
    uv_snapshot!(context.pip_list(), @"
    exit_code: 0 (success)
    "
    );

    Ok(())
}

/// With `sys-path-discovery`, packages that a `.pth` file adds to `sys.path` are listed, and
/// `sys.path` is read again on every invocation.
#[test]
fn list_sys_path_discovery() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let dist_info = context
        .temp_dir
        .child("layer")
        .child("inherited-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: inherited
        Version: 1.0.0
    "})?;
    let pth = ChildPath::new(context.site_packages()).child("layer.pth");
    pth.write_str(&context.temp_dir.child("layer").path().display().to_string())?;

    uv_snapshot!(context.filters(), context.pip_list(), @"exit_code: 0 (success)");

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--preview-features")
        .arg("sys-path-discovery"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package   Version
    --------- -------
    inherited 1.0.0
    ");

    fs_err::remove_file(pth.path())?;

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--preview-features")
        .arg("sys-path-discovery"), @"exit_code: 0 (success)");

    Ok(())
}

/// With `sys-path-discovery`, packages on `PYTHONPATH` are listed.
#[test]
fn list_sys_path_discovery_pythonpath() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let dist_info = context
        .temp_dir
        .child("layer")
        .child("inherited-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: inherited
        Version: 1.0.0
    "})?;

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--preview-features")
        .arg("sys-path-discovery")
        .env(EnvVars::PYTHONPATH, context.temp_dir.child("layer").path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package   Version
    --------- -------
    inherited 1.0.0
    ");

    Ok(())
}

/// With `sys-path-discovery`, startup output without a trailing newline does not hide packages on
/// `PYTHONPATH`.
#[test]
fn list_sys_path_discovery_startup_output_without_newline() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let layer = context.temp_dir.child("layer");
    let dist_info = layer.child("inherited-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: inherited
        Version: 1.0.0
    "})?;
    layer
        .child("sitecustomize.py")
        .write_str("print('banner', end='')\n")?;

    uv_snapshot!(context.filters(), context.pip_list()
        .arg("--preview-features")
        .arg("sys-path-discovery")
        .env(EnvVars::PYTHONPATH, layer.path()), @"
    exit_code: 0 (success)
    ----- stdout -----
    Package   Version
    --------- -------
    inherited 1.0.0
    ");

    Ok(())
}

/// With `sys-path-discovery`, a failing `sitecustomize` warns and falls back to the environment's
/// own packages instead of failing `uv pip list`.
#[test]
fn list_sys_path_discovery_broken_sitecustomize() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    let layer = context.temp_dir.child("layer");
    layer.create_dir_all()?;
    layer
        .child("sitecustomize.py")
        .write_str("raise SystemExit(1)\n")?;

    let dist_info = ChildPath::new(context.site_packages()).child("envpkg-1.0.0.dist-info");
    dist_info.create_dir_all()?;
    dist_info.child("METADATA").write_str(indoc! {"
        Metadata-Version: 2.1
        Name: envpkg
        Version: 1.0.0
    "})?;

    let output = context
        .pip_list()
        .arg("--preview-features")
        .arg("sys-path-discovery")
        .env(EnvVars::PYTHONPATH, layer.path())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "expected `uv pip list` to succeed:\n{stderr}"
    );
    assert!(
        stderr.contains("Failed to query"),
        "expected a `sys.path` warning:\n{stderr}"
    );
    assert!(
        stdout.contains("envpkg"),
        "expected environment packages:\n{stdout}"
    );

    Ok(())
}
