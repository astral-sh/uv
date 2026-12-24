use std::path::Path;

use anyhow::{Context as _, Result, anyhow};
use assert_fs::prelude::*;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wiremock::matchers::{basic_auth, method, path};
use wiremock::{Match, Mock, MockServer, ResponseTemplate};

use uv_static::EnvVars;
use uv_test::{TestContext, uv_snapshot};

const WHEEL_FILENAME: &str = "basic_package-0.1.0-py3-none-any.whl";
const WHEEL_HASH: &str = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82";
const WHEEL_METADATA: &str = "Metadata-Version: 2.3\nName: basic-package\nVersion: 0.1.0\n";
const SOURCE_FILENAME: &str = "basic_package-0.1.0.tar.gz";

const SOURCE_ZIP_FILENAME: &str = "source_package-1.0.0.zip";

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn fixture(context: &TestContext, filename: &str) -> Result<Vec<u8>> {
    fs_err::read(context.workspace_root.join("test/links").join(filename))
        .with_context(|| format!("failed to read package fixture `{filename}`"))
}

fn advertised_file(filename: &str, url: &str, hash: Option<&str>) -> Value {
    let hashes = hash.map_or_else(|| json!({}), |hash| json!({ "sha256": hash }));
    let mut file = json!({
        "filename": filename,
        "url": url,
        "hashes": hashes,
        "upload-time": "2024-03-24T00:00:00Z",
    });
    if Path::new(filename)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("whl"))
    {
        file["core-metadata"] = json!(true);
    }
    file
}

async fn mount_simple(server: &MockServer, package: &str, files: Vec<Value>, requests: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/simple/{package}/")))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "meta": { "api-version": "1.1" },
                    "name": package,
                    "files": files,
                })
                .to_string(),
                "application/vnd.pypi.simple.v1+json",
            ),
        )
        .expect(requests)
        .mount(server)
        .await;
}

async fn mount_metadata(server: &MockServer, filename: &str, metadata: &str, requests: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/files/{filename}.metadata")))
        .respond_with(ResponseTemplate::new(200).set_body_string(metadata))
        .expect(requests)
        .mount(server)
        .await;
}

async fn mount_artifact(server: &MockServer, filename: &str, artifact: Vec<u8>, requests: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/files/{filename}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(artifact))
        .expect(requests)
        .mount(server)
        .await;
}

async fn assert_no_requests(server: &MockServer, name: &str) -> Result<()> {
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("{name} should record requests"))?;
    assert!(
        requests.is_empty(),
        "{name} unexpectedly received requests: {requests:?}"
    );
    Ok(())
}

async fn assert_requested_once(server: &MockServer, expected: &str) -> Result<()> {
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("server should record requests"))?;
    let count = requests
        .iter()
        .filter(|request| request.url.path() == expected)
        .count();
    assert_eq!(
        count, 1,
        "expected exactly one request to `{expected}`, received: {requests:?}"
    );
    Ok(())
}

async fn assert_authenticated_requests(
    server: &MockServer,
    username: &str,
    password: &str,
) -> Result<()> {
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("server should record requests"))?;

    assert!(
        requests
            .iter()
            .all(|request| basic_auth(username, password).matches(request)),
        "requests did not use the expected credentials: {requests:?}"
    );
    Ok(())
}

fn write_frozen_lock(
    context: &TestContext,
    canonical_index: &MockServer,
    package: &str,
    version: &str,
    artifact: &str,
) -> Result<()> {
    let canonical_index = canonical_index.uri();

    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
            version = 1
            revision = 3
            requires-python = ">=3.12"

            [[package]]
            name = "{package}"
            version = "{version}"
            source = {{ registry = "{canonical_index}/simple/" }}
            {artifact}

            [[package]]
            name = "project"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [
                {{ name = "{package}" }},
            ]

            [package.metadata]
            requires-dist = [{{ name = "{package}", specifier = "=={version}" }}]
            "#,
        })?;
    Ok(())
}

async fn assert_no_origin_requests(
    canonical_index: &MockServer,
    canonical_artifacts: &MockServer,
) -> Result<()> {
    assert_no_requests(canonical_index, "canonical Simple index").await?;
    assert_no_requests(canonical_artifacts, "canonical artifact origin").await
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
async fn proxy_index_project_overrides_user_proxy_for_same_upstream() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let proxy = MockServer::start().await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{url}/simple/"
        artifact-base-url = "{url}/files/"
        proxy-for = "https://pypi.org/simple/"
    "#, url = proxy.uri()})?;

    let user_config_dir = context.user_config_dir.child("uv");
    user_config_dir.create_dir_all()?;
    user_config_dir.child("uv.toml").write_str(indoc! {r#"
        [[proxy-index]]
        name = "user-proxy"
        url = "https://other-proxy.example.com/simple/"
        artifact-base-url = "https://other-proxy.example.com/files/"
        proxy-for = "https://pypi.org/simple"
    "#})?;

    mount_simple(
        &proxy,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", proxy.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    mount_metadata(&proxy, WHEEL_FILENAME, WHEEL_METADATA, 1).await;

    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");
    Ok(())
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
async fn proxy_index_rejects_same_named_package_index_across_configuration_files() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "pypi"
        url = "https://pypi.org/simple"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "pypi"
    "#,
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    let user_config_dir = context.user_config_dir.child("uv");
    user_config_dir.create_dir_all()?;
    user_config_dir
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
            [[index]]
            name = "socket"
            url = "https://ordinary-user:ordinary-secret@ordinary.example.com/simple/"
        "#})?;

    let physical_index_url = physical_index.uri();
    let mut filters = context.filters();
    filters.insert(0, (physical_index_url.as_str(), "[PHYSICAL_INDEX]"));
    uv_snapshot!(filters, context.lock(), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Duplicate index name `socket`: proxy index `[PHYSICAL_INDEX]/simple/` conflicts with index `https://ordinary-user:****@ordinary.example.com/simple/`
    ");

    assert_no_requests(&physical_index, "physical proxy index").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    Ok(())
}

#[test]
fn proxy_index_rejects_url_shared_by_two_proxies() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.index]]
        name = "pypi"
        url = "https://pypi.org/simple"
        default = true

        [[tool.uv.index]]
        name = "private"
        url = "https://private.example.com/simple/"
        artifact-base-url = "https://private.example.com/files/"

        [[tool.uv.proxy-index]]
        name = "pypi-proxy"
        url = "https://proxy.example.com/simple"
        artifact-base-url = "https://proxy.example.com/files/"
        proxy-for = "pypi"
        cache-control = { api = "max-age=3600" }

        [[tool.uv.proxy-index]]
        name = "private-proxy"
        url = "https://user:secret@proxy.example.com/simple/"
        artifact-base-url = "https://proxy.example.com/files/"
        proxy-for = "private"
        cache-control = { api = "no-cache" }
    "#})?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Proxy index URL `https://user:****@proxy.example.com/simple/` is ambiguous: it is configured as a proxy for both `https://pypi.org/simple` and `https://private.example.com/simple/`
    ");

    Ok(())
}

#[test]
fn proxy_index_rejects_url_shared_with_ordinary_index() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.index]]
        name = "pypi"
        url = "https://pypi.org/simple"
        default = true

        [[tool.uv.index]]
        name = "ordinary"
        url = "https://ordinary-user:ordinary-secret@proxy.example.com/simple"

        [[tool.uv.proxy-index]]
        name = "proxy"
        url = "https://proxy-user:proxy-secret@proxy.example.com/simple/"
        artifact-base-url = "https://proxy.example.com/files/"
        proxy-for = "pypi"
    "#})?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Proxy index `https://proxy-user:****@proxy.example.com/simple/` cannot use the same URL as ordinary index `https://ordinary-user:****@proxy.example.com/simple`
    ");

    Ok(())
}

#[test]
fn proxy_index_rejects_named_proxy_in_project_sources() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [tool.uv.sources]
        basic-package = { index = "mirror" }

        [[tool.uv.index]]
        name = "upstream"
        url = "https://upstream.example.com/simple/"
        artifact-base-url = "https://upstream.example.com/files/"

        [[tool.uv.proxy-index]]
        name = "mirror"
        url = "https://mirror.example.com/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
        proxy-for = "upstream"
    "#})?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `project @ file://[TEMP_DIR]/`
      cause: Failed to parse entry: `basic-package`
      cause: Package `basic-package` references proxy index `mirror` in `tool.uv.sources`

    hint: Use its upstream index `upstream` instead
    ");

    Ok(())
}

#[test]
fn proxy_index_rejects_named_proxy_with_url_target_in_project_sources() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [tool.uv.sources]
        basic-package = { index = "mirror" }

        [[tool.uv.proxy-index]]
        name = "mirror"
        url = "https://mirror.example.com/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
        proxy-for = "https://pypi.org/simple/"
    "#})?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to build `project @ file://[TEMP_DIR]/`
      cause: Failed to parse entry: `basic-package`
      cause: Package `basic-package` references proxy index `mirror` in `tool.uv.sources`

    hint: To pin this package, name the upstream index `https://pypi.org/simple/` in `[[tool.uv.index]]` and use that name in `tool.uv.sources`
    ");
    Ok(())
}

/// A URL target matches both implicit PyPI and an unnamed default index.
#[tokio::test]
async fn proxy_index_routes_implicit_and_unnamed_pypi_by_url() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let source = fixture(&context, SOURCE_FILENAME)?;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![
            advertised_file(
                WHEEL_FILENAME,
                &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
                Some(WHEEL_HASH),
            ),
            advertised_file(
                SOURCE_FILENAME,
                &format!("{}/files/{SOURCE_FILENAME}", physical_artifacts.uri()),
                Some(&sha256(&source)),
            ),
        ],
        1,
    )
    .await;
    mount_metadata(&physical_artifacts, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "https://pypi.org/simple/"
    "#,
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    uv_snapshot!(context.filters(), context.lock().arg("--no-preview"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Proxy indexes are experimental and may change without warning. Pass `--preview-features proxy-index` to disable this warning.
    Resolved 2 packages in [TIME]
    ");

    insta::with_settings!({
        filters => [
            (physical_index.uri().as_str(), "[PHYSICAL_INDEX]"),
            (physical_artifacts.uri().as_str(), "[PHYSICAL_ARTIFACTS]"),
        ],
    }, {
        insta::assert_snapshot!(context.read("uv.lock"), @r#"
        version = 1
        revision = 5
        requires-python = ">=3.12"

        [options]
        exclude-newer = "2024-03-25T00:00:00Z"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = { registry = "https://pypi.org/simple" }
        sdist = { url = "https://files.pythonhosted.org/packages/basic_package-0.1.0.tar.gz", hash = "sha256:af478ff91ec60856c99a540b8df13d756513bebb65bc301fb27e0d1f974532b4", upload-time = "2024-03-24T00:00:00Z" }
        wheels = [
            { url = "https://files.pythonhosted.org/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82", upload-time = "2024-03-24T00:00:00Z" },
        ]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [
            { name = "basic-package" },
        ]

        [package.metadata]
        requires-dist = [{ name = "basic-package", specifier = "==0.1.0" }]
        "#);
    });

    uv_snapshot!(context.filters(), context.sync()
        .arg("--frozen")
        .env(EnvVars::UV_DEFAULT_INDEX, "https://pypi.org/simple/"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    Ok(())
}

/// A URL target cannot restore PyPI after the user replaces it as the default.
#[test]
fn proxy_index_url_target_rejects_replaced_default() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[index]]
        name = "pypi"
        url = "https://pypi.org/simple/"
        default = true

        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
        proxy-for = "https://pypi.org/simple/"
    "#})?;

    uv_snapshot!(context.filters(), context.lock()
        .arg("--offline")
        .env(EnvVars::UV_DEFAULT_INDEX, "https://private.example.com/simple/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `https://pypi.org/simple/`, which was not found in your configuration
    ");
    Ok(())
}

/// A raw `UV_DEFAULT_INDEX` replaces the whole index, even when its URL is unchanged.
#[test]
fn proxy_index_url_target_does_not_inherit_replaced_default_artifact_base() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.index]]
        url = "https://private.example.com/simple/"
        artifact-base-url = "https://private.example.com/files/"
        default = true

        [[tool.uv.proxy-index]]
        url = "https://mirror.example.com/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
        proxy-for = "https://private.example.com/simple/"
    "#})?;

    uv_snapshot!(context.filters(), context.lock()
        .arg("--offline")
        .env(EnvVars::UV_DEFAULT_INDEX, "https://private.example.com/simple/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Non-PyPI indexes require an `artifact-base-url` when proxied, but `https://private.example.com/simple/` does not have one configured
    ");
    Ok(())
}

#[test]
fn proxy_index_url_target_rejects_credentials() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
        proxy-for = "https://user@pypi.org/simple/"
    "#})?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 4, column 13
               |
             4 | proxy-for = "https://user@pypi.org/simple/"
               |             ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
             `proxy-for` must be an index name or an absolute HTTP(S) URL without credentials, a query, or a fragment
    "#);
    Ok(())
}

#[test]
fn proxy_index_requires_explicit_upstream() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.proxy-index]]
        name = "proxy"
        url = "https://proxy.example.com/simple/"
        artifact-base-url = "https://proxy.example.com/files/"
        proxy-for = "pypi"
    "#})?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `pypi`, which was not found in your configuration
    ");

    Ok(())
}

/// The proxy's cache policy overrides the cache header on PEP 658 metadata.
#[tokio::test]
async fn proxy_index_sidecar_uses_proxy_cache_policy() -> Result<()> {
    let context = uv_test::test_context!("3.13");
    let server = MockServer::start().await;
    let server_url = server.uri();

    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "pypi"
        url = "https://pypi.org/simple"
        default = true

        [[tool.uv.proxy-index]]
        name = "proxy"
        url = "{server_url}/simple/"
        artifact-base-url = "{server_url}/files/"
        proxy-for = "pypi"
        cache-control = {{ api = "max-age=3600", files = "max-age=3600" }}
    "#})?;
    let wheel = advertised_file(
        WHEEL_FILENAME,
        &format!("{server_url}/files/{WHEEL_FILENAME}"),
        Some(WHEEL_HASH),
    );
    mount_simple(&server, "basic-package", vec![wheel], 1).await;
    Mock::given(method("GET"))
        .and(path(format!("/files/{WHEEL_FILENAME}.metadata")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(WHEEL_METADATA)
                .insert_header("cache-control", "no-store"),
        )
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    // Resolve again without reusing the lockfile; the proxy's policy allows cached metadata.
    fs_err::remove_file(context.temp_dir.join("uv.lock"))?;
    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    server.verify().await;
    Ok(())
}

/// The proxy's cache policy applies to variant metadata on another host.
#[tokio::test]
async fn proxy_index_variant_metadata_uses_advertised_url_and_proxy_cache_policy() -> Result<()> {
    let context = uv_test::test_context!("3.13");
    let server = MockServer::start().await;
    let metadata_server = MockServer::start().await;
    let server_url = server.uri();
    context
        .temp_dir
        .child("requirements.in")
        .write_str("basic-package==0.1.0")?;
    context
        .temp_dir
        .child("uv.toml")
        .write_str(&formatdoc! {r#"
        preview-features = ["proxy-index", "wheel-variants"]

        [[index]]
        name = "pypi"
        url = "https://pypi.org/simple"
        default = true

        [[proxy-index]]
        name = "proxy"
        url = "{server_url}/simple/"
        artifact-base-url = "{server_url}/files/"
        proxy-for = "pypi"
        cache-control = {{ api = "max-age=3600", files = "max-age=3600" }}
    "#})?;
    mount_simple(
        &server,
        "basic-package",
        vec![
            advertised_file(
                WHEEL_FILENAME,
                &format!("{server_url}/files/{WHEEL_FILENAME}"),
                Some(WHEEL_HASH),
            ),
            json!({
                "filename": "basic_package-0.1.0-variants.json",
                "url": format!("{}/metadata/basic_package-0.1.0-variants.json", metadata_server.uri()),
                "hashes": {},
            }),
        ],
        1,
    )
    .await;
    mount_metadata(&server, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    Mock::given(method("GET"))
        .and(path("/metadata/basic_package-0.1.0-variants.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "$schema": "https://variants-schema.wheelnext.dev/peps/825/v0.1.1.json",
                    "default-priorities": { "namespace": ["x86_64"] },
                    "variants": { "null": {} },
                }))
                .insert_header("cache-control", "no-store"),
        )
        .expect(1)
        .mount(&metadata_server)
        .await;

    uv_snapshot!(context.filters(), context.pip_compile()
        .arg("requirements.in")
        .arg("--no-header")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stdout -----
    basic-package==0.1.0
        # via -r requirements.in

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");

    uv_snapshot!(context.filters(), context.pip_compile()
        .arg("requirements.in")
        .arg("--no-header")
        .arg("--offline")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stdout -----
    basic-package==0.1.0
        # via -r requirements.in

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");

    server.verify().await;
    metadata_server.verify().await;
    Ok(())
}

#[test]
fn proxy_index_from_env_rejects_unknown_upstream_in_pip_freeze() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.pip_freeze()
        .env(EnvVars::UV_PROXY_INDEX, "mirror=https://mirror.example.com/simple/")
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "private")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), "https://mirror.example.com/files/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `private`, which was not found in your configuration
    ");
}

#[test]
fn proxy_index_from_env_requires_artifact_url() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.pip_freeze()
        .env(EnvVars::UV_PROXY_INDEX, "my-mirror=https://user:secret@proxy.example.com/simple/")
        .env(EnvVars::proxy_index_proxy_for("MY_MIRROR"), "pypi"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Proxy index `my-mirror` is missing required setting `UV_PROXY_INDEX_MY_MIRROR_ARTIFACT_BASE_URL`
    ");
}

/// A proxy URL with unescaped credentials must fail without exposing the credentials or query string.
#[test]
fn proxy_index_from_env_redacts_ambiguous_url() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.lock()
        .env(EnvVars::UV_PROXY_INDEX, "mirror=https://user/name:password@proxy.example.com/simple/?sig=secret"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Ambiguous URL authority in `UV_PROXY_INDEX`. Percent-encode special characters in the username and password
    ");
}

#[test]
fn proxy_index_from_env_rejects_credentials_in_target() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.lock()
        .env(EnvVars::UV_PROXY_INDEX, "mirror=https://proxy.example.com/simple/")
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "https://user:secret@pypi.org/simple/")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), "https://proxy.example.com/files/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid upstream index in `UV_PROXY_INDEX_MIRROR_PROXY_FOR`
      cause: `proxy-for` must be an index name or an absolute HTTP(S) URL without credentials, a query, or a fragment
    ");
}

#[test]
fn proxy_index_rejects_invalid_artifact_override_without_proxy() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.lock()
        .env(EnvVars::UV_INDEX, "private=https://private.example.com/simple/")
        .env(EnvVars::index_artifact_base_url("PRIVATE"), "invalid"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Invalid URL in `UV_INDEX_PRIVATE_ARTIFACT_BASE_URL`
      cause: relative URL without a base
    ");
}

#[test]
fn proxy_index_rejects_ambiguous_artifact_override_without_proxy() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.lock()
        .env(EnvVars::UV_INDEX, "my-index=https://one.example.com/simple/ my_index=https://two.example.com/simple/")
        .env(EnvVars::index_artifact_base_url("MY_INDEX"), "https://one.example.com/files/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Indexes `my-index` and `my_index` share the environment variable `UV_INDEX_MY_INDEX_ARTIFACT_BASE_URL`
    ");
}

/// The CLI index shadows the project index, so only one index uses the override.
#[test]
fn proxy_index_artifact_override_ignores_shadowed_names() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [[tool.uv.index]]
        name = "my-index"
        url = "https://other.example.com/simple/"
    "#})?;
    uv_snapshot!(context.filters(), context.lock()
        .args(["--index", "my-index=https://private.example.com/simple/"])
        .env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .env(EnvVars::UV_PROXY_INDEX, "mirror=https://proxy.example.com/simple/")
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "https://private.example.com/simple/")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), "https://proxy.example.com/files/")
        .env(EnvVars::index_artifact_base_url("MY_INDEX"), "https://private.example.com/files/"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    Ok(())
}

/// A shadowed proxy must still have a unique name.
#[test]
fn proxy_index_from_env_rejects_duplicate_proxy_name() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[proxy-index]]
        name = "mirror"
        proxy-for = "https://pypi.org/simple/"
        url = "https://old.example.com/simple/"
        artifact-base-url = "https://old.example.com/files/"
    "#})?;
    uv_snapshot!(context.filters(), context.pip_freeze()
        .env(EnvVars::UV_PROXY_INDEX, "mirror=https://user:secret@proxy.example.com/simple/")
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "https://pypi.org/simple/")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), "https://proxy.example.com/files/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Duplicate index name `mirror`: proxy index `https://old.example.com/simple/` conflicts with index `https://user:****@proxy.example.com/simple/`
    ");
    Ok(())
}

#[tokio::test]
async fn proxy_index_from_env_uses_first_proxy_for_upstream() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_simple(
        &first,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", first.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    mount_metadata(&first, WHEEL_FILENAME, WHEEL_METADATA, 1).await;

    uv_snapshot!(context.filters(), context.pip_install().args(["--dry-run", "basic-package"])
        .env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .env(EnvVars::UV_DEFAULT_INDEX, "pypi=https://pypi.org/simple/")
        .env(EnvVars::UV_PROXY_INDEX, format!("first={}/simple/ second={}/simple/", first.uri(), second.uri()))
        .env(EnvVars::proxy_index_proxy_for("FIRST"), "pypi")
        .env(EnvVars::proxy_index_artifact_base_url("FIRST"), format!("{}/files/", first.uri()))
        .env(EnvVars::proxy_index_proxy_for("SECOND"), "https://pypi.org/simple")
        .env(EnvVars::proxy_index_artifact_base_url("SECOND"), format!("{}/files/", second.uri())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Would download 1 package
    Would install 1 package
     + basic-package==0.1.0
    ");
    assert_no_requests(&second, "second proxy").await?;
    Ok(())
}

/// The configured URL matches `alias` first, but both proxies target the same upstream.
#[tokio::test]
async fn proxy_index_from_env_overrides_unnamed_proxy() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let proxy = MockServer::start().await;
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[index]]
        name = "alias"
        url = "https://private.example.com/simple/"
        explicit = true

        [[index]]
        name = "private"
        url = "https://private.example.com/simple/"
        default = true

        [[proxy-index]]
        proxy-for = "https://private.example.com/simple"
        url = "https://other.example.com/simple/"
        artifact-base-url = "https://other.example.com/files/"
    "#})?;
    mount_simple(
        &proxy,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", proxy.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    mount_metadata(&proxy, WHEEL_FILENAME, WHEEL_METADATA, 1).await;

    uv_snapshot!(context.filters(), context.pip_install().args(["--dry-run", "basic-package"])
        .env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::index_artifact_base_url("PRIVATE"), "https://private.example.com/files/")
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "private")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Would download 1 package
    Would install 1 package
     + basic-package==0.1.0
    ");
    Ok(())
}

/// Publishing validates proxy targets even when it won't check the index for existing files.
#[test]
fn proxy_index_publish_without_check_rejects_unknown_upstream() {
    let context = uv_test::test_context!("3.12");
    uv_snapshot!(context.filters(), context.publish()
        .args(["--dry-run", "--publish-url", "https://upload.example.com/"])
        .env(EnvVars::UV_PROXY_INDEX, "mirror=https://mirror.example.com/simple/")
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "private")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), "https://mirror.example.com/files/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `private`, which was not found in your configuration
    ");
}

/// A proxy can hide a newly published file.
/// Check the upstream with its own credentials, even during a dry run.
#[tokio::test]
async fn proxy_index_publish_checks_upstream() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let upstream = MockServer::start().await;
    let proxy = MockServer::start().await;
    context
        .temp_dir
        .child("uv.toml")
        .write_str(&formatdoc! {r#"
        [[index]]
        name = "private"
        url = "{origin}/simple/"
        publish-url = "{origin}/upload"
        artifact-base-url = "{origin}/files/"
    "#, origin = upstream.uri()})?;
    mount_simple(
        &upstream,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", upstream.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;

    uv_snapshot!(context.filters(), context.publish()
        .args(["--dry-run", "--index", "private", "--token", "upload-secret"])
        .arg(context.workspace_root.join("test/links").join(WHEEL_FILENAME))
        .env(EnvVars::index_username("PRIVATE"), "reader")
        .env(EnvVars::index_password("PRIVATE"), "read-secret")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror=http://user:secret@{}/simple/", proxy.address()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "private")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against http://[LOCALHOST]/upload
    File basic_package-0.1.0-py3-none-any.whl already exists, skipping
    ");
    assert_authenticated_requests(&upstream, "reader", "read-secret").await?;
    assert_no_requests(&proxy, "proxy").await?;
    Ok(())
}

/// A concurrent upload can reach the upstream before the proxy lists the file.
/// Both checks must use the explicit check URL, including the check after the conflict.
#[tokio::test]
async fn proxy_index_publish_rechecks_upstream_after_conflict() -> Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let upstream = MockServer::start().await;
    let upload = MockServer::start().await;
    let proxy = MockServer::start().await;
    context
        .temp_dir
        .child("uv.toml")
        .write_str(&formatdoc! {r#"
        [[index]]
        name = "private"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/files/"

        [[proxy-index]]
        proxy-for = "private"
        url = "{proxy}/simple/"
        artifact-base-url = "{proxy}/files/"
    "#, origin = upstream.uri(), proxy = proxy.uri()})?;

    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "upload-secret"))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&upload)
        .await;
    mount_simple(
        &upstream,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", upstream.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", upload.uri()))
        .arg("--check-url")
        .arg(format!("{}/simple/", upstream.uri()))
        .args(["--token", "upload-secret"])
        .arg(context.workspace_root.join("test/links").join(WHEEL_FILENAME))
        .env(EnvVars::index_username("PRIVATE"), "reader")
        .env(EnvVars::index_password("PRIVATE"), "read-secret"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing basic_package-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Uploading basic_package-0.1.0-py3-none-any.whl ([SIZE]KiB)
    File already exists, skipping
    ");
    assert_authenticated_requests(&upstream, "reader", "read-secret").await?;
    assert_no_requests(&proxy, "proxy").await?;
    Ok(())
}

/// A managed default can point at the proxy for older clients. The environment default must
/// keep its priority over the project's default, even when the user config repeats the proxy URL.
#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
async fn proxy_index_migrates_managed_default() -> Result<()> {
    let proxy = MockServer::start().await;
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_DEFAULT_INDEX, format!("{}/simple", proxy.uri()));
    let user_config_dir = context.user_config_dir.child("uv");
    user_config_dir.create_dir_all()?;
    user_config_dir.child("uv.toml").write_str(&formatdoc! {r#"
        index-url = "{proxy}/simple/"
    "#, proxy = proxy.uri()})?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "private"
        url = "https://private.example.com/simple/"
        default = true
    "#})?;
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    mount_simple(
        &proxy,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", proxy.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    mount_metadata(&proxy, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    mount_artifact(&proxy, WHEEL_FILENAME, wheel, 1).await;

    // Start with a lock and cache populated by a client using the proxy as an ordinary index.
    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let context = context
        .with_env(
            EnvVars::UV_PROXY_INDEX,
            format!("mirror={}/simple/", proxy.uri()),
        )
        .with_env(
            EnvVars::proxy_index_proxy_for("MIRROR"),
            "https://pypi.org/simple/",
        )
        .with_env(
            EnvVars::proxy_index_artifact_base_url("MIRROR"),
            format!("{}/files/", proxy.uri()),
        );
    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `https://pypi.org/simple/`, which was not found in your configuration
    ");

    let context = context.with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1");
    let diff = context.diff_lock(|context| {
        let mut lock = context.lock();
        lock.arg("--offline");
        lock
    });
    insta::with_settings!({
        filters => context.filters(),
    }, {
        insta::assert_snapshot!(diff, @r#"
        --- old
        +++ new
        @@ -1,23 +1,23 @@
         version = 1
         revision = 5
         requires-python = ">=3.12"

         [options]
         exclude-newer = "2024-03-25T00:00:00Z"

         [[package]]
         name = "basic-package"
         version = "0.1.0"
        -source = { registry = "http://[LOCALHOST]/simple" }
        +source = { registry = "https://pypi.org/simple" }
         wheels = [
        -    { url = "http://[LOCALHOST]/files/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82", upload-time = "2024-03-24T00:00:00Z" },
        +    { url = "https://files.pythonhosted.org/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82", upload-time = "2024-03-24T00:00:00Z" },
         ]

         [[package]]
         name = "project"
         version = "0.1.0"
         source = { virtual = "." }
         dependencies = [
             { name = "basic-package" },
         ]
        "#);
    });

    uv_snapshot!(context.filters(), context.sync().arg("--frozen"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");
    Ok(())
}

/// Writing the proxy's upstream into the project would shadow the user's index-specific cutoff
/// the next time uv reads the project.
#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
async fn proxy_index_add_preserves_upstream_policy() -> Result<()> {
    let proxy = MockServer::start().await;
    let context = uv_test::test_context!("3.12")
        .with_env(
            EnvVars::UV_PREVIEW_FEATURES,
            "proxy-index,index-exclude-newer",
        )
        .with_env(
            EnvVars::UV_DEFAULT_INDEX,
            format!("{}/simple/", proxy.uri()),
        )
        .with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1");
    let user_config_dir = context.user_config_dir.child("uv");
    user_config_dir.create_dir_all()?;
    user_config_dir.child("uv.toml").write_str(&formatdoc! {r#"
        [[index]]
        name = "pypi"
        url = "https://pypi.org/simple"
        default = true
        exclude-newer = "2020-01-02T00:00:00Z"

        [[proxy-index]]
        url = "{proxy}/simple/"
        artifact-base-url = "{proxy}/files/"
        proxy-for = "https://pypi.org/simple/"
    "#, proxy = proxy.uri()})?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;
    mount_simple(
        &proxy,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", proxy.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;

    // Disabling lookups for the edit must not write the local proxy into the project.
    uv_snapshot!(context.filters(), context.add()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .args(["--no-index", "--frozen", "basic-package==0.1.0"]), @"exit_code: 0 (success)");
    uv_snapshot!(context.filters(), context.lock().env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because there is no version of basic-package==0.1.0 and your project depends on basic-package==0.1.0, we can conclude that your project's requirements are unsatisfiable.
    ");
    insta::assert_snapshot!(context.read("pyproject.toml"), @r#"
    [project]
    name = "project"
    version = "0.1.0"
    requires-python = ">=3.12"
    dependencies = [
        "basic-package==0.1.0",
    ]
    "#);
    Ok(())
}

/// Only the first proxy for an upstream can stand in for the default.
#[test]
fn proxy_index_add_ignores_shadowed_proxy() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[proxy-index]]
        url = "https://first.example.com/simple/"
        proxy-for = "https://pypi.org/simple/"
        artifact-base-url = "https://first.example.com/files/"

        [[proxy-index]]
        url = "https://second.example.com/simple/"
        proxy-for = "https://pypi.org/simple"
        artifact-base-url = "https://second.example.com/files/"
    "#})?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#})?;

    uv_snapshot!(context.filters(), context.add()
        .arg("--frozen")
        .args(["--default-index", "https://second.example.com/simple/"])
        .arg("basic-package==0.1.0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `https://pypi.org/simple/`, which was not found in your configuration
    ");

    uv_snapshot!(context.filters(), context.add()
        .arg("--frozen")
        .args(["--default-index", "https://first.example.com/simple/"])
        .args(["--index", "https://extra.example.com/simple/"])
        .arg("basic-package==0.1.0"), @"exit_code: 0 (success)");
    insta::assert_snapshot!(context.read("pyproject.toml"), @r#"
    [project]
    name = "project"
    version = "0.1.0"
    requires-python = ">=3.12"
    dependencies = [
        "basic-package==0.1.0",
    ]

    [[tool.uv.index]]
    url = "https://extra.example.com/simple/"
    "#);
    Ok(())
}

/// The default in `pip.index-url` takes precedence over the one in the requirements file.
#[test]
fn proxy_index_migrates_pip_default() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        pip.index-url = "https://mirror.example.com/simple/"

        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
        proxy-for = "https://pypi.org/simple/"
    "#})?;
    context
        .temp_dir
        .child("requirements.in")
        .write_str("--index-url https://other.example.com/simple/\n")?;
    uv_snapshot!(context.filters(), context.pip_compile()
        .args(["requirements.in", "--offline", "--no-header", "--emit-index-url"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    --index-url https://pypi.org/simple


    ----- stderr -----
    Resolved in [TIME]
    ");
    Ok(())
}

/// The first default that refers to the proxy can arrive after the proxy routes are built.
#[test]
fn proxy_index_default_from_requirements() -> Result<()> {
    let context =
        uv_test::test_context!("3.12").with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        proxy-for = "https://pypi.org/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
    "#})?;
    context
        .temp_dir
        .child("requirements.in")
        .write_str("--index-url https://mirror.example.com/simple/\n")?;

    uv_snapshot!(context.filters(), context.pip_compile()
        .args(["requirements.in", "--offline", "--no-header", "--emit-index-url"])
        .env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1"), @"
    exit_code: 0 (success)
    ----- stdout -----
    --index-url https://pypi.org/simple


    ----- stderr -----
    Resolved in [TIME]
    ");
    uv_snapshot!(context.filters(), context.pip_compile()
        .args(["requirements.in", "--offline", "--no-header", "--emit-index-url"])
        .env_remove(EnvVars::UV_DEFAULT_INDEX_IS_PROXY), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: The proxy index references package index `https://pypi.org/simple/`, which was not found in your configuration
    ");
    Ok(())
}

/// A PyPI extra index in the same file shadows implicit PyPI when resolving the proxy target.
#[test]
fn proxy_index_extra_from_requirements_is_not_a_default() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        proxy-for = "https://pypi.org/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
    "#})?;
    context
        .temp_dir
        .child("requirements.in")
        .write_str(indoc! {"
        --extra-index-url https://pypi.org/simple/
        --index-url https://mirror.example.com/simple/
    "})?;
    uv_snapshot!(context.filters(), context.pip_compile()
        .args(["requirements.in", "--offline", "--no-header", "--emit-index-url"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Proxy index `https://mirror.example.com/simple/` cannot use the same URL as ordinary index `https://mirror.example.com/simple/`
    ");
    Ok(())
}

/// A requirements-file extra also takes precedence over a matching default declared earlier.
#[test]
fn proxy_index_late_extra_shadows_configured_default() -> Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(
            EnvVars::UV_DEFAULT_INDEX,
            "https://mirror.example.com/simple/",
        )
        .with_env(EnvVars::UV_DEFAULT_INDEX_IS_PROXY, "1");
    context.temp_dir.child("uv.toml").write_str(indoc! {r#"
        [[index]]
        url = "https://pypi.org/simple/"
        default = true

        [[proxy-index]]
        url = "https://mirror.example.com/simple/"
        proxy-for = "https://pypi.org/simple/"
        artifact-base-url = "https://mirror.example.com/files/"
    "#})?;
    context
        .temp_dir
        .child("requirements.in")
        .write_str("--extra-index-url https://pypi.org/simple/\n")?;
    uv_snapshot!(context.filters(), context.pip_compile()
        .args(["requirements.in", "--offline", "--no-header", "--emit-index-url"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Proxy index `https://mirror.example.com/simple/` cannot use the same URL as ordinary index `https://mirror.example.com/simple/`
    ");
    Ok(())
}

/// The proxy and upstream have separate artifact URLs even when their names map to the same suffix.
#[tokio::test]
async fn proxy_index_from_env_locks_and_installs_by_url() -> Result<()> {
    let upstream = MockServer::start().await;
    let proxy = MockServer::start().await;
    let index_url = format!("{}/simple/", upstream.uri());
    let proxy_url = format!("http://user:secret@{}", proxy.address());
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_NO_CONFIG, "1")
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_DEFAULT_INDEX, format!("my_index={index_url}"))
        .with_env(
            EnvVars::index_artifact_base_url("MY_INDEX"),
            format!("{}/packages/", upstream.uri()),
        )
        .with_env(
            EnvVars::UV_PROXY_INDEX,
            format!("my-index={proxy_url}/simple/"),
        )
        .with_env(
            EnvVars::proxy_index_proxy_for("MY_INDEX"),
            index_url.as_str(),
        )
        .with_env(
            EnvVars::proxy_index_artifact_base_url("MY_INDEX"),
            format!("{proxy_url}/files/"),
        );
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]
    "#})?;

    mount_simple(
        &proxy,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", proxy.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    mount_metadata(&proxy, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    mount_artifact(&proxy, WHEEL_FILENAME, wheel, 1).await;

    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let lock: toml::Value = toml::from_str(&context.read("uv.lock"))?;
    let package = &lock["package"][0];
    assert_eq!(
        package["source"]["registry"].as_str(),
        Some(index_url.as_str())
    );
    assert_eq!(
        package["wheels"][0]["url"].as_str(),
        Some(format!("{}/packages/{WHEEL_FILENAME}", upstream.uri()).as_str()),
    );

    uv_snapshot!(context.filters(), context.sync().arg("--frozen"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_authenticated_requests(&proxy, "user", "secret").await?;
    assert_no_requests(&upstream, "upstream").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_locks_canonical_urls_without_origin_requests() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let source = fixture(&context, SOURCE_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![
            advertised_file(
                WHEEL_FILENAME,
                &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
                Some(WHEEL_HASH),
            ),
            advertised_file(
                SOURCE_FILENAME,
                &format!("{}/files/{SOURCE_FILENAME}", physical_artifacts.uri()),
                Some(&sha256(&source)),
            ),
        ],
        1,
    )
    .await;
    mount_metadata(&physical_artifacts, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "{canonical_index_url}/simple"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = format!("http://proxy-user:proxy-password@{}", physical_index.address()),
        physical_artifact_url = format!("http://artifact-user:artifact-password@{}", physical_artifacts.address()),
    })?;

    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    insta::with_settings!({
        filters => [
            (canonical_index.uri().as_str(), "[UPSTREAM_INDEX]"),
            (canonical_artifacts.uri().as_str(), "[UPSTREAM_ARTIFACTS]"),
            (physical_index.uri().as_str(), "[PHYSICAL_INDEX]"),
            (physical_artifacts.uri().as_str(), "[PHYSICAL_ARTIFACTS]"),
        ],
    }, {
        insta::assert_snapshot!(context.read("uv.lock"), @r#"
        version = 1
        revision = 5
        requires-python = ">=3.12"

        [options]
        exclude-newer = "2024-03-25T00:00:00Z"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = { registry = "[UPSTREAM_INDEX]/simple/" }
        sdist = { url = "[UPSTREAM_ARTIFACTS]/packages/basic_package-0.1.0.tar.gz", hash = "sha256:af478ff91ec60856c99a540b8df13d756513bebb65bc301fb27e0d1f974532b4", upload-time = "2024-03-24T00:00:00Z" }
        wheels = [
            { url = "[UPSTREAM_ARTIFACTS]/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82", upload-time = "2024-03-24T00:00:00Z" },
        ]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [
            { name = "basic-package" },
        ]

        [package.metadata]
        requires-dist = [{ name = "basic-package", specifier = "==0.1.0" }]
        "#);
    });

    uv_snapshot!(context.filters(), context.sync().arg("--frozen"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_authenticated_requests(&physical_index, "proxy-user", "proxy-password").await?;
    assert_authenticated_requests(&physical_artifacts, "artifact-user", "artifact-password")
        .await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_reports_unauthorized_proxy_without_origin_requests() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&physical_index)
        .await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    let physical_index_url = physical_index.uri();
    let mut filters = context.filters();
    filters.insert(0, (physical_index_url.as_str(), "[PHYSICAL_INDEX]"));

    let command = context.lock();
    uv_snapshot!(filters, command, @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because basic-package was not found in the package registry and your project depends on basic-package==0.1.0, we can conclude that your project's requirements are unsatisfiable.

    hint: An index URL ([PHYSICAL_INDEX]/simple/) could not be queried due to a lack of valid authentication credentials (401 Unauthorized)
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_reports_forbidden_proxy_without_origin_requests() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&physical_index)
        .await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    let physical_index_url = physical_index.uri();
    let mut filters = context.filters();
    filters.insert(0, (physical_index_url.as_str(), "[PHYSICAL_INDEX]"));

    let command = context.lock();
    uv_snapshot!(filters, command, @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: No solution found when resolving dependencies
      cause: Because basic-package was not found in the package registry and your project depends on basic-package==0.1.0, we can conclude that your project's requirements are unsatisfiable.

    hint: An index ([PHYSICAL_INDEX]/simple/) returned a 403 Forbidden error. Check that the index URL is correct and the credentials are valid.
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_routes_source_through_proxy_and_reuses_offline_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let filename = "source_package-1.0.0.zip";
    let source = fixture(&context, filename)?;
    let source_hash = sha256(&source);
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "source-package",
        vec![
            advertised_file(
                "source_package-1.0.0-cp39-cp39-win_amd64.whl",
                &format!(
                    "{}/packages/source_package-1.0.0-cp39-cp39-win_amd64.whl",
                    canonical_artifacts.uri()
                ),
                Some(&source_hash),
            ),
            advertised_file(
                filename,
                &format!("{}/files/{filename}", physical_artifacts.uri()),
                Some(&source_hash),
            ),
        ],
        1,
    )
    .await;
    mount_artifact(&physical_artifacts, filename, source, 1).await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["source-package==1.0.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "source-package"
        version = "1.0.0"
        requires-dist = []
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let original_lock = context.read("uv.lock");
    assert!(
        original_lock.contains(&format!(
            "{}/packages/{filename}",
            canonical_artifacts.uri()
        )),
        "the source lock must preserve its canonical artifact base: {original_lock}",
    );
    assert!(!original_lock.contains(&physical_index.uri()));
    assert!(!original_lock.contains(&physical_artifacts.uri()));

    uv_snapshot!(context.filters(), context.sync().arg("--frozen"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + source-package==1.0.0
    ");

    uv_snapshot!(context.filters(), context
        .sync()
        .arg("--offline")
        .arg("--frozen")
        .arg("--reinstall"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ source-package==1.0.0
    ");

    assert_eq!(context.read("uv.lock"), original_lock);
    assert_requested_once(&physical_index, "/simple/source-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{filename}")).await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_installs_existing_locked_source_without_simple_requests() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let artifact = fixture(&context, SOURCE_ZIP_FILENAME)?;
    let artifact_hash = sha256(&artifact);
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    let dependency = "source-package==1.0.0";
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;
    write_frozen_lock(
        &context,
        &canonical_index,
        "source-package",
        "1.0.0",
        &format!(
            r#"sdist = {{ url = "{}/packages/{SOURCE_ZIP_FILENAME}", hash = "sha256:{artifact_hash}" }}"#,
            canonical_artifacts.uri()
        ),
    )?;
    let original_lock = context.read("uv.lock");
    mount_artifact(&physical_artifacts, SOURCE_ZIP_FILENAME, artifact, 1).await;

    let mut command = context.sync();
    command.arg("--frozen");
    uv_snapshot!(context.filters(), command, @r"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + source-package==1.0.0
    ");

    assert_eq!(context.read("uv.lock"), original_lock);
    assert_requested_once(
        &physical_artifacts,
        &format!("/files/{SOURCE_ZIP_FILENAME}"),
    )
    .await?;
    assert_no_requests(&physical_index, "physical Simple index").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_redownloads_artifacts_when_proxy_changes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index_a = MockServer::start().await;
    let physical_artifacts_a = MockServer::start().await;
    let physical_index_b = MockServer::start().await;
    let physical_artifacts_b = MockServer::start().await;

    let pyproject = context.temp_dir.child("pyproject.toml");
    let write_pyproject = |index: &MockServer, artifacts: &MockServer| {
        pyproject.write_str(&formatdoc! {r#"
            [project]
            name = "project"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["basic-package==0.1.0"]

            [tool.uv]
            preview-features = ["proxy-index"]

            [[tool.uv.index]]
            name = "canonical"
            url = "{canonical_index_url}/simple/"
            artifact-base-url = "{canonical_artifact_url}/packages/"
            default = true

            [[tool.uv.proxy-index]]
            name = "socket"
            url = "{physical_index_url}/simple/"
            artifact-base-url = "{physical_artifact_url}/files/"
            proxy-for = "canonical"
        "#,
            canonical_index_url = canonical_index.uri(),
            canonical_artifact_url = canonical_artifacts.uri(),
            physical_index_url = index.uri(),
            physical_artifact_url = artifacts.uri(),
        })
    };
    write_pyproject(&physical_index_a, &physical_artifacts_a)?;
    write_frozen_lock(
        &context,
        &canonical_index,
        "basic-package",
        "0.1.0",
        &format!(
            r#"wheels = [{{ url = "{}/packages/{WHEEL_FILENAME}", hash = "sha256:{WHEEL_HASH}" }}]"#,
            canonical_artifacts.uri()
        ),
    )?;
    let original_lock = context.read("uv.lock");
    mount_artifact(&physical_artifacts_a, WHEEL_FILENAME, wheel.clone(), 1).await;

    uv_snapshot!(context.filters(), context.sync().arg("--frozen"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    write_pyproject(&physical_index_b, &physical_artifacts_b)?;
    mount_artifact(&physical_artifacts_b, WHEEL_FILENAME, wheel, 1).await;

    // Recreate the environment while keeping the first proxy's artifacts in the cache.
    context.reset_venv();
    uv_snapshot!(context.filters(), context.sync().arg("--frozen"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_eq!(context.read("uv.lock"), original_lock);
    assert_requested_once(&physical_artifacts_a, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_requested_once(&physical_artifacts_b, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_requests(&physical_index_a, "original physical Simple index").await?;
    assert_no_requests(&physical_index_b, "replacement physical Simple index").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

/// A lock created without the proxy can contain a hashless artifact that export must reject.
#[tokio::test]
async fn proxy_index_export_rejects_missing_hash_in_frozen_lock() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let upstream = MockServer::start().await;
    let proxy = MockServer::start().await;

    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = upstream.uri(),
        canonical_artifact_url = upstream.uri(),
        physical_index_url = proxy.uri(),
        physical_artifact_url = proxy.uri(),
    })?;
    write_frozen_lock(
        &context,
        &upstream,
        "basic-package",
        "0.1.0",
        &format!(
            r#"sdist = {{ url = "{}/packages/{SOURCE_FILENAME}" }}"#,
            upstream.uri()
        ),
    )?;

    uv_snapshot!(context.filters(), context.export().args(["--frozen", "--format", "pylock.toml"]), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Cannot lock `basic_package-0.1.0.tar.gz` for `basic-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported hash
    ");

    assert_no_requests(&upstream, "upstream index").await?;
    assert_no_requests(&proxy, "proxy index").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_pip_compile_pylock_preserves_canonical_artifact_and_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let artifact = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "basic-package"
        version = "0.1.0"
        requires-dist = []
    "#,
        canonical_index_url = format!("http://canonical-user:canonical-password@{}", canonical_index.address()),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("basic-package==0.1.0")?;

    let canonical_index_url = canonical_index.uri();
    let canonical_artifact_url = canonical_artifacts.uri();
    let mut filters = context.filters();
    filters.insert(0, (&canonical_index_url, "[UPSTREAM_INDEX]"));
    filters.insert(0, (&canonical_artifact_url, "[UPSTREAM_ARTIFACTS]"));
    let output = uv_snapshot!(filters, context
        .pip_compile()
        .arg("requirements.txt")
        .arg("--format")
        .arg("pylock.toml")
        .arg("--no-header")
        .arg("-o")
        .arg("pylock.toml"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    lock-version = "1.0"
    created-by = "uv"
    requires-python = ">=3.12.[X]"

    [[packages]]
    name = "basic-package"
    version = "0.1.0"
    index = "[UPSTREAM_INDEX]/simple/"
    wheels = [{ url = "[UPSTREAM_ARTIFACTS]/packages/basic_package-0.1.0-py3-none-any.whl", upload-time = 2024-03-24T00:00:00Z, hashes = { sha256 = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82" } }]

    ----- stderr -----
    Resolved 1 package in [TIME]
    "#);

    let lock = context.read("pylock.toml");
    assert_eq!(lock.as_bytes(), output.stdout);
    assert!(!lock.contains(&physical_index.uri()));
    assert!(!lock.contains(&physical_artifacts.uri()));
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;

    mount_artifact(&physical_artifacts, WHEEL_FILENAME, artifact, 1).await;
    let context = context.with_cache_dir("install-cache");
    uv_snapshot!(context.filters(), context
        .pip_sync()
        .arg("--preview-features")
        .arg("pylock,proxy-index")
        .arg("pylock.toml"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_eq!(context.read("pylock.toml"), lock);
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

/// When no platform matches, both pylock writers select one unyanked wheel with a proxy hash.
#[cfg(feature = "test-universal")]
#[tokio::test]
async fn proxy_index_selects_hashed_fallback_wheels() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical = MockServer::start().await;
    let proxy = MockServer::start().await;
    let file = |filename: &str, hash: Option<&str>| {
        advertised_file(filename, &format!("{}/files/{filename}", proxy.uri()), hash)
    };
    // Pinning the version allows yanked build 10 alongside selected build 20. Its filename
    // sorts before builds 2 and 20, so the fallback must also consider its yanked status.
    let mut yanked = file("demo-1.0-10-py3-none-win32.whl", Some(WHEEL_HASH));
    yanked["yanked"] = json!(true);
    mount_simple(
        &proxy,
        "demo",
        vec![
            file("demo-1.0-1-py3-none-win32.whl", None),
            yanked,
            file("demo-1.0-20-py3-none-win32.whl", Some(WHEEL_HASH)),
            file("demo-1.0-2-py3-none-win32.whl", Some(WHEEL_HASH)),
        ],
        2,
    )
    .await;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["demo==1.0; sys_platform == 'freebsd'"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical}/simple/"
        artifact-base-url = "{canonical}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "proxy"
        url = "{proxy}/simple/"
        artifact-base-url = "{proxy}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "demo"
        version = "1.0"
        requires-dist = []
    "#, canonical = canonical.uri(), proxy = proxy.uri()})?;

    uv_snapshot!(context.filters(), context
        .pip_compile()
        .arg("pyproject.toml")
        .arg("--universal")
        .arg("--format").arg("pylock.toml")
        .arg("--no-header"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    lock-version = "1.0"
    created-by = "uv"
    requires-python = ">=3.12"

    [[packages]]
    name = "demo"
    version = "1.0"
    marker = "sys_platform == 'freebsd'"
    index = "http://[LOCALHOST]/simple/"
    wheels = [{ url = "http://[LOCALHOST]/packages/demo-1.0-2-py3-none-win32.whl", upload-time = 2024-03-24T00:00:00Z, hashes = { sha256 = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82" } }]

    ----- stderr -----
    Resolved 1 package in [TIME]
    "#);

    let context = context.with_cache_dir("export-cache");
    uv_snapshot!(context.filters(), context.lock(), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");
    uv_snapshot!(context.filters(), context
        .export()
        .arg("--frozen")
        .arg("--format").arg("pylock.toml")
        .arg("--no-header"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    lock-version = "1.0"
    created-by = "uv"
    requires-python = ">=3.12"

    [[packages]]
    name = "demo"
    version = "1.0"
    marker = "sys_platform == 'freebsd'"
    index = "http://[LOCALHOST]/simple/"
    wheels = [{ url = "http://[LOCALHOST]/packages/demo-1.0-2-py3-none-win32.whl", upload-time = 2024-03-24T00:00:00Z, hashes = { sha256 = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82" } }]
    "#);

    let requirements = context.export().arg("--frozen").output()?;
    assert!(requirements.status.success());
    let requirements = String::from_utf8(requirements.stdout)?;
    assert!(requirements.contains("demo==1.0"));
    assert!(!requirements.contains(WHEEL_HASH));
    assert_no_requests(&canonical, "canonical index").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_pip_installs_hashless_live_artifact() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
            None,
        )],
        1,
    )
    .await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("basic-package==0.1.0")?;

    uv_snapshot!(context.filters(), context.pip_sync().arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_cached_wheel_when_hash_changes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let artifact = fixture(&context, WHEEL_FILENAME)?;
    let actual_hash = sha256(&artifact);
    let changed_hash = "0000000000000000000000000000000000000000000000000000000000000000";
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let dependency = "basic-package==0.1.0";
    let artifact_url = format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri());

    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "basic-package"
        version = "0.1.0"
        requires-dist = []
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str(dependency)?;

    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "no-cache")
                .set_body_raw(
                    json!({
                        "meta": { "api-version": "1.1" },
                        "name": "basic-package",
                        "files": [advertised_file(WHEEL_FILENAME, &artifact_url, Some(&actual_hash))],
                    })
                    .to_string(),
                    "application/vnd.pypi.simple.v1+json",
                ),
        )
        .expect(1)
        .mount(&physical_index)
        .await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, artifact.clone(), 1).await;

    uv_snapshot!(context.filters(), context.pip_sync().arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    physical_index.verify().await;
    physical_artifacts.verify().await;
    physical_index.reset().await;
    physical_artifacts.reset().await;
    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &artifact_url,
            Some(changed_hash),
        )],
        1,
    )
    .await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, artifact, 1).await;

    context.reset_venv();
    let mut filters = context.filters();
    filters.push((actual_hash.as_str(), "[COMPUTED_HASH]"));
    let mut command = context.pip_sync();
    command.arg("requirements.txt");

    uv_snapshot!(filters, command, @r"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download `basic-package==0.1.0`
      cause: Hash mismatch for `basic-package==0.1.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:[COMPUTED_HASH]
    ");

    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_cached_source_when_hash_changes() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let artifact = fixture(&context, SOURCE_ZIP_FILENAME)?;
    let actual_hash = sha256(&artifact);
    let changed_hash = "0000000000000000000000000000000000000000000000000000000000000000";
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let dependency = "source-package==1.0.0";
    let artifact_url = format!("{}/files/{SOURCE_ZIP_FILENAME}", physical_artifacts.uri());

    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "source-package"
        version = "1.0.0"
        requires-dist = []
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str(dependency)?;

    Mock::given(method("GET"))
        .and(path("/simple/source-package/"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "no-cache")
                .set_body_raw(
                    json!({
                        "meta": { "api-version": "1.1" },
                        "name": "source-package",
                        "files": [advertised_file(SOURCE_ZIP_FILENAME, &artifact_url, Some(&actual_hash))],
                    })
                    .to_string(),
                    "application/vnd.pypi.simple.v1+json",
                ),
        )
        .expect(1)
        .mount(&physical_index)
        .await;
    mount_artifact(
        &physical_artifacts,
        SOURCE_ZIP_FILENAME,
        artifact.clone(),
        1,
    )
    .await;

    uv_snapshot!(context.filters(), context.pip_sync().arg("requirements.txt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + source-package==1.0.0
    ");

    physical_index.verify().await;
    physical_artifacts.verify().await;
    physical_index.reset().await;
    physical_artifacts.reset().await;
    mount_simple(
        &physical_index,
        "source-package",
        vec![advertised_file(
            SOURCE_ZIP_FILENAME,
            &artifact_url,
            Some(changed_hash),
        )],
        1,
    )
    .await;
    mount_artifact(&physical_artifacts, SOURCE_ZIP_FILENAME, artifact, 1).await;

    context.reset_venv();
    let mut filters = context.filters();
    filters.push((actual_hash.as_str(), "[COMPUTED_HASH]"));
    let mut command = context.pip_sync();
    command.arg("requirements.txt");

    uv_snapshot!(filters, command, @r"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    error: Failed to download and build `source-package==1.0.0`
      cause: Hash mismatch for `source-package==1.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:[COMPUTED_HASH]
    ");

    assert_requested_once(
        &physical_artifacts,
        &format!("/files/{SOURCE_ZIP_FILENAME}"),
    )
    .await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_hashless_selected_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let artifact_url = format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri());

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(WHEEL_FILENAME, &artifact_url, None)],
        1,
    )
    .await;
    let dependency = "basic-package==0.1.0";
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "basic-package"
        version = "0.1.0"
        requires-dist = []
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    let command = context.lock();
    uv_snapshot!(context.filters(), command, @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    error: Cannot lock `basic_package-0.1.0-py3-none-any.whl` for `basic-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported hash
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_hashless_selected_source() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let artifact_url = format!("{}/files/{SOURCE_ZIP_FILENAME}", physical_artifacts.uri());

    mount_simple(
        &physical_index,
        "source-package",
        vec![advertised_file(SOURCE_ZIP_FILENAME, &artifact_url, None)],
        1,
    )
    .await;
    let dependency = "source-package==1.0.0";
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"

        [[tool.uv.dependency-metadata]]
        name = "source-package"
        version = "1.0.0"
        requires-dist = []
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    let command = context.lock();
    uv_snapshot!(context.filters(), command, @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    error: Cannot lock `source_package-1.0.0.zip` for `source-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported hash
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_requested_once(&physical_index, "/simple/source-package/").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_unmapped_artifact_without_origin_fallback() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let unmapped_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", unmapped_artifacts.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    let physical_artifact_url = physical_artifacts.uri();
    let unmapped_artifact_url = unmapped_artifacts.uri();
    let mut filters = context.filters();
    filters.insert(0, (physical_artifact_url.as_str(), "[PHYSICAL_ARTIFACTS]"));
    filters.insert(0, (unmapped_artifact_url.as_str(), "[UNMAPPED_ARTIFACTS]"));

    uv_snapshot!(filters, context.lock(), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Artifact URL `[UNMAPPED_ARTIFACTS]/files/basic_package-0.1.0-py3-none-any.whl` does not match the `artifact-base-url` prefix `[PHYSICAL_ARTIFACTS]/files/`
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    assert_no_requests(&physical_artifacts, "configured physical artifact origin").await?;
    assert_no_requests(&unmapped_artifacts, "unmapped physical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_does_not_cache_wheel_with_mismatched_locked_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let artifact = fixture(&context, WHEEL_FILENAME)?;
    let expected_hash = "0000000000000000000000000000000000000000000000000000000000000000";
    let actual_hash = sha256(&artifact);
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let dependency = "basic-package==0.1.0";

    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    write_frozen_lock(
        &context,
        &canonical_index,
        "basic-package",
        "0.1.0",
        &format!(
            r#"wheels = [{{ url = "{}/packages/{WHEEL_FILENAME}", hash = "sha256:{expected_hash}" }}]"#,
            canonical_artifacts.uri()
        ),
    )?;
    let original_lock = context.read("uv.lock");
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, artifact, 2).await;

    let mut filters = context.filters();
    filters.push((actual_hash.as_str(), "[COMPUTED_HASH]"));

    uv_snapshot!(filters, context.sync().arg("--frozen"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `basic-package==0.1.0`
      cause: Hash mismatch for `basic-package==0.1.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:[COMPUTED_HASH]

    hint: `basic-package` (v0.1.0) was included because `project` (v0.1.0) depends on `basic-package`
    ");

    uv_snapshot!(filters, context.sync().arg("--frozen"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `basic-package==0.1.0`
      cause: Hash mismatch for `basic-package==0.1.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:[COMPUTED_HASH]

    hint: `basic-package` (v0.1.0) was included because `project` (v0.1.0) depends on `basic-package`
    ");

    let requests = physical_artifacts
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("physical artifact origin should record requests"))?;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == format!("/files/{WHEEL_FILENAME}"))
            .count(),
        2,
        "an artifact with an incorrect locked digest must not enter the cache",
    );
    assert_eq!(context.read("uv.lock"), original_lock);
    assert_no_requests(&physical_index, "physical Simple index").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_does_not_cache_source_with_mismatched_locked_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let artifact = fixture(&context, SOURCE_ZIP_FILENAME)?;
    let expected_hash = "0000000000000000000000000000000000000000000000000000000000000000";
    let actual_hash = sha256(&artifact);
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let dependency = "source-package==1.0.0";

    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["{dependency}"]

        [tool.uv]
        preview-features = ["proxy-index"]

        [[tool.uv.index]]
        name = "canonical"
        url = "{canonical_index_url}/simple/"
        artifact-base-url = "{canonical_artifact_url}/packages/"
        default = true

        [[tool.uv.proxy-index]]
        name = "socket"
        url = "{physical_index_url}/simple/"
        artifact-base-url = "{physical_artifact_url}/files/"
        proxy-for = "canonical"
    "#,
        canonical_index_url = canonical_index.uri(),
        canonical_artifact_url = canonical_artifacts.uri(),
        physical_index_url = physical_index.uri(),
        physical_artifact_url = physical_artifacts.uri(),
    })?;

    write_frozen_lock(
        &context,
        &canonical_index,
        "source-package",
        "1.0.0",
        &format!(
            r#"sdist = {{ url = "{}/packages/{SOURCE_ZIP_FILENAME}", hash = "sha256:{expected_hash}" }}"#,
            canonical_artifacts.uri()
        ),
    )?;
    let original_lock = context.read("uv.lock");
    mount_artifact(&physical_artifacts, SOURCE_ZIP_FILENAME, artifact, 2).await;

    let mut filters = context.filters();
    filters.push((actual_hash.as_str(), "[COMPUTED_HASH]"));

    uv_snapshot!(filters, context.sync().arg("--frozen"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `source-package==1.0.0`
      cause: Hash mismatch for `source-package==1.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:[COMPUTED_HASH]

    hint: `source-package` (v1.0.0) was included because `project` (v0.1.0) depends on `source-package`
    ");

    uv_snapshot!(filters, context.sync().arg("--frozen"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `source-package==1.0.0`
      cause: Hash mismatch for `source-package==1.0.0`

             Expected:
               sha256:0000000000000000000000000000000000000000000000000000000000000000

             Computed:
               sha256:[COMPUTED_HASH]

    hint: `source-package` (v1.0.0) was included because `project` (v0.1.0) depends on `source-package`
    ");

    let requests = physical_artifacts
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("physical artifact origin should record requests"))?;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == format!("/files/{SOURCE_ZIP_FILENAME}"))
            .count(),
        2,
        "an artifact with an incorrect locked digest must not enter the cache",
    );
    assert_eq!(context.read("uv.lock"), original_lock);
    assert_no_requests(&physical_index, "physical Simple index").await?;
    assert_no_origin_requests(&canonical_index, &canonical_artifacts).await?;
    Ok(())
}
