use assert_cmd::assert::OutputAssertExt;
use assert_fs::fixture::{FileTouch, FileWriteStr, PathChild};
use fs_err::OpenOptions;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env::current_dir;
use std::io::Write;
use std::path::{Path, PathBuf};
use uv_static::EnvVars;
use uv_test::{capture_uv_snapshot, uv_snapshot, venv_bin_path};
use wiremock::matchers::{basic_auth, body_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn test_link(filename: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("test/links")
        .join(filename)
}

fn dummy_wheel() -> PathBuf {
    test_link("ok-1.0.0-py3-none-any.whl")
}

fn basic_app_wheel() -> PathBuf {
    test_link("basic_app-0.1.0-py3-none-any.whl")
}

fn basic_package_sdist() -> PathBuf {
    test_link("basic_package-0.1.0.tar.gz")
}

fn basic_package_wheel() -> PathBuf {
    test_link("basic_package-0.1.0-py3-none-any.whl")
}

/// Read the JSON attestations field from a recorded multipart upload.
fn upload_attestations(request: &Request) -> Option<Value> {
    let body = String::from_utf8_lossy(&request.body);
    let (_, field) = body.split_once("name=\"attestations\"\r\n\r\n")?;
    let (attestations, _) = field
        .split_once("\r\n")
        .expect("Multipart field is terminated");
    Some(serde_json::from_str(attestations).expect("Attestations are JSON"))
}

/// Mock token acquisition and invalidation for the expected number of publishing runs.
async fn mock_trusted_publishing(server: &MockServer, runs: u64) {
    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(runs)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_/oidc/mint-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "token": "apitoken" })))
        .expect(runs)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_/oidc/burn-token"))
        .and(body_json(json!({ "token": "apitoken" })))
        .respond_with(ResponseTemplate::new(202))
        .expect(runs)
        .mount(server)
        .await;
}

fn username_password_error() -> ResponseTemplate {
    ResponseTemplate::new(403).set_body_json(json!({
        "code": "403 Username/Password authentication is no longer supported. Migrate to API Tokens or Trusted Publishers instead. See https://test.pypi.org/help/#apitoken and https://test.pypi.org/help/#trusted-publishers",
    }))
}

#[tokio::test]
async fn username_password_no_longer_supported() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/legacy/"))
        .and(basic_auth("dummy", "dummy"))
        .respond_with(username_password_error())
        .expect(1)
        .mount(&server)
        .await;

    let mut filters = context.filters();
    filters.push((r" See https://[^\n]*", " See [PYPI-DOCS]"));

    uv_snapshot!(filters, context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/legacy/", server.uri()))
        .arg(dummy_wheel()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/legacy/
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/legacy/`
      cause: Server returned status code 403 Forbidden. Server says: 403 Username/Password authentication is no longer supported. Migrate to API Tokens or Trusted Publishers instead. See [PYPI-DOCS]
    "
    );
}

#[tokio::test]
async fn invalid_token() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/legacy/"))
        .and(basic_auth("__token__", "dummy"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "code": "403 Invalid or non-existent authentication information. See https://test.pypi.org/help/#invalid-auth for more information.",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut filters = context.filters();
    filters.push((r" See https://[^\n]*", " See [PYPI-DOCS]"));

    uv_snapshot!(filters, context.publish()
        .arg("-u")
        .arg("__token__")
        .arg("-p")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/legacy/", server.uri()))
        .arg(dummy_wheel()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/legacy/
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/legacy/`
      cause: Server returned status code 403 Forbidden. Server says: 403 Invalid or non-existent authentication information. See [PYPI-DOCS]
    "
    );
}

/// Emulate a missing `permission` `id-token: write` situation.
#[test]
fn mixed_credentials() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.publish()
        .arg("--username")
        .arg("ferris")
        .arg("--password")
        .arg("ZmVycmlz")
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/")
        .arg("--trusted-publishing")
        .arg("always")
        .arg(dummy_wheel())
        // Emulate CI
        .env(EnvVars::GITHUB_ACTIONS, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to https://test.pypi.org/legacy/
    error: a username and a password are not allowed when using trusted publishing
    "
    );
}

/// Emulate a missing `permission` `id-token: write` situation.
#[test]
fn missing_trusted_publishing_permission() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/")
        .arg("--trusted-publishing")
        .arg("always")
        .arg(dummy_wheel())
        // Emulate CI
        .env(EnvVars::GITHUB_ACTIONS, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to https://test.pypi.org/legacy/
    error: Failed to obtain token for trusted publishing
      cause: Failed to obtain OIDC token: is the `id-token: write` permission missing?
      cause: GitHub Actions detection error
      cause: insufficient permissions: missing ACTIONS_ID_TOKEN_REQUEST_URL
    "
    );
}

/// Check the error when there are no credentials provided on GitHub Actions. Is it an incorrect
/// trusted publishing configuration?
#[tokio::test]
async fn no_credentials() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        // Emulate CI
        .env(EnvVars::GITHUB_ACTIONS, "true")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Note: Trusted publishing also failed. To use it, check the error below.
    error: Trusted publishing failed
      cause: Failed to obtain OIDC token: is the `id-token: write` permission missing?
      cause: GitHub Actions detection error
      cause: insufficient permissions: missing ACTIONS_ID_TOKEN_REQUEST_URL
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/upload`
      cause: Failed to send POST request
      cause: Missing credentials for: http://[LOCALHOST]/upload
    "
    );
}

/// An unsuccessful trusted publishing attempt should not report an error if `.netrc` authenticates
/// the upload.
#[tokio::test]
async fn trusted_publishing_falls_back_to_netrc() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    let netrc = context.temp_dir.child(".netrc");
    netrc
        .write_str("machine 127.0.0.1 login user password secret")
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("user", "secret"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITHUB_ACTIONS, "true")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .env(EnvVars::NETRC, netrc.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    ");
}

/// A stored credential can also authenticate the upload after trusted publishing fails.
#[tokio::test]
async fn trusted_publishing_falls_back_to_credential_store() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    context
        .temp_dir
        .child("credentials.toml")
        .write_str(&formatdoc! {r#"
            [[credential]]
            service = "{}"
            username = "user"
            password = "secret"
        "#, server.uri()})
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("user", "secret"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITHUB_ACTIONS, "true")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .env(EnvVars::UV_CREDENTIALS_DIR, context.temp_dir.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    ");
}

/// Report the trusted publishing error if discovered credentials are rejected and no prompt is
/// available.
#[tokio::test]
async fn trusted_publishing_fallback_credentials_rejected() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    let netrc = context.temp_dir.child(".netrc");
    netrc
        .write_str("machine 127.0.0.1 login user password secret")
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("user", "secret"))
        .respond_with(ResponseTemplate::new(403).set_body_string("Invalid credentials"))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITHUB_ACTIONS, "true")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .env(EnvVars::NETRC, netrc.path()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Note: Trusted publishing also failed. To use it, check the error below.
    error: Trusted publishing failed
      cause: Failed to obtain OIDC token: is the `id-token: write` permission missing?
      cause: GitHub Actions detection error
      cause: insufficient permissions: missing ACTIONS_ID_TOKEN_REQUEST_URL
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/upload`
      cause: Server returned status code 403 Forbidden. Server says: Invalid credentials
    ");
}

/// A dry run does not need upload credentials, even if trusted publishing fails.
#[tokio::test]
async fn trusted_publishing_failure_during_dry_run() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITHUB_ACTIONS, "true")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against http://[LOCALHOST]/upload
    Checking ok-1.0.0-py3-none-any.whl ([SIZE]B)
    ");
}

/// A later metadata error should not report a trusted publishing failure after an earlier upload
/// succeeds with a username-only credential.
#[tokio::test]
async fn trusted_publishing_failure_after_successful_upload() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    context
        .temp_dir
        .child("credentials.toml")
        .write_str(&formatdoc! {r#"
            [[credential]]
            service = "{}"
            username = "user"
        "#, server.uri()})
        .unwrap();
    let invalid_wheel = context.temp_dir.child("z-1.0.0-py3-none-any.whl");
    invalid_wheel.touch().unwrap();

    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("user", ""))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .arg(invalid_wheel.path())
        .env(EnvVars::GITHUB_ACTIONS, "true")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .env(EnvVars::UV_CREDENTIALS_DIR, context.temp_dir.path()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Publishing 2 files to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Hashing z-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: z-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    ");
}

/// Hint people that it's not `--skip-existing` but `--check-url`.
#[test]
fn skip_existing_redirect() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context.publish()
        .arg("--skip-existing")
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: `uv publish` does not support `--skip-existing` because there is not a reliable way to identify when an upload fails due to an existing distribution. Instead, use `--check-url` to provide the URL to the simple API for your index. uv will check the index for existing distributions before attempting uploads.
    "
    );
}

#[test]
fn dubious_filenames() {
    let context = uv_test::test_context!("3.12");

    context.temp_dir.child("not-a-wheel.whl").touch().unwrap();
    context.temp_dir.child("data.tar.gz").touch().unwrap();
    context
        .temp_dir
        .child("not-sdist-1-2-3-asdf.zip")
        .touch()
        .unwrap();

    uv_snapshot!(context.filters(), context.publish()
        .current_dir(current_dir().unwrap())
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/")
        .arg(context.temp_dir.join("*")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: Skipping file that looks like a distribution, but is not a valid distribution filename: [TEMP_DIR]/data.tar.gz
    warning: Skipping file that looks like a distribution, but is not a valid distribution filename: [TEMP_DIR]/not-a-wheel.whl
    warning: Skipping file that looks like a distribution, but is not a valid distribution filename: [TEMP_DIR]/not-sdist-1-2-3-asdf.zip
    error: No files found to publish
    "
    );
}

#[tokio::test]
async fn publish_wheels_before_sdist_in_filename_order() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;
    let app_wheel = basic_app_wheel();
    let sdist = basic_package_sdist();
    let package_wheel = basic_package_wheel();

    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(3)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        // Pass the source distribution first and the wheels in reverse filename order.
        .arg(sdist)
        .arg(package_wheel)
        .arg(app_wheel)
        .arg("--username")
        .arg("dummy")
        .arg("--password")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri())), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 3 files to http://[LOCALHOST]/upload
    Hashing basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Uploading basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Hashing basic_package-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Uploading basic_package-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Hashing basic_package-0.1.0.tar.gz ([SIZE]B)
    Uploading basic_package-0.1.0.tar.gz ([SIZE]B)
    "
    );
}

/// Check that we (don't) use the keyring and warn for missing keyring behaviors correctly.
#[tokio::test]
async fn check_keyring_behaviours() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;
    let publish_url = format!("{}/legacy/?ok", server.uri());
    let check_url = format!("{}/simple/", server.uri());

    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"name":"ok","files":[]}"#,
            "application/vnd.pypi.simple.v1+json",
        ))
        .expect(4)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/legacy/"))
        .and(basic_auth("dummy", "dummy"))
        .respond_with(username_password_error())
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/legacy/"))
        .and(basic_auth("dummy", ""))
        .respond_with(username_password_error())
        .expect(1)
        .mount(&server)
        .await;

    let mut filters = context.filters();
    filters.push((r" See https://[^\n]*", " See [PYPI-DOCS]"));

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

    // Ok: The keyring may be used for the index page.
    uv_snapshot!(filters, context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--check-url")
        .arg(&check_url)
        .arg("--publish-url")
        .arg(&publish_url)
        .arg(dummy_wheel())
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/legacy/?ok
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/legacy/?ok`
      cause: Server returned status code 403 Forbidden. Server says: 403 Username/Password authentication is no longer supported. Migrate to API Tokens or Trusted Publishers instead. See [PYPI-DOCS]
    "
    );

    // Warn: The keyring is unused.
    uv_snapshot!(filters, context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--publish-url")
        .arg(&publish_url)
        .arg(dummy_wheel())
        .env(EnvVars::PATH, venv_bin_path(&context.venv)),  @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/legacy/?ok
    warning: Using `--keyring-provider` with a password or token and no check URL has no effect
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/legacy/?ok`
      cause: Server returned status code 403 Forbidden. Server says: 403 Username/Password authentication is no longer supported. Migrate to API Tokens or Trusted Publishers instead. See [PYPI-DOCS]
    "
    );

    // Warn: There is no keyring entry for the user dummy.
    // https://github.com/astral-sh/uv/issues/7963#issuecomment-2453558043
    uv_snapshot!(filters, context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--check-url")
        .arg(&check_url)
        .arg("--publish-url")
        .arg(&publish_url)
        .arg(dummy_wheel())
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/legacy/?ok
    Keyring request for dummy@http://[LOCALHOST]/legacy/?ok
    Keyring request for dummy@[LOCALHOST]
    Keyring request for dummy@http://[LOCALHOST]
    warning: Keyring has no password for URL `http://[LOCALHOST]/legacy/?ok` and username `dummy`
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Keyring request for dummy@http://[LOCALHOST]/legacy/?ok
    Keyring request for dummy@[LOCALHOST]
    Keyring request for dummy@http://[LOCALHOST]
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/legacy/?ok`
      cause: Server returned status code 403 Forbidden. Server says: 403 Username/Password authentication is no longer supported. Migrate to API Tokens or Trusted Publishers instead. See [PYPI-DOCS]
    "
    );

    // Ok: There is a keyring entry for the user dummy.
    // https://github.com/astral-sh/uv/issues/7963#issuecomment-2453558043
    uv_snapshot!(filters, context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg("--publish-url")
        .arg(&publish_url)
        .arg(dummy_wheel())
        .env(EnvVars::KEYRING_TEST_CREDENTIALS, json!({(publish_url): {"dummy": "dummy"}}).to_string())
        .env(EnvVars::PATH, venv_bin_path(&context.venv)), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/legacy/?ok
    Keyring request for dummy@http://[LOCALHOST]/legacy/?ok
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/legacy/?ok`
      cause: Server returned status code 403 Forbidden. Server says: 403 Username/Password authentication is no longer supported. Migrate to API Tokens or Trusted Publishers instead. See [PYPI-DOCS]
    "
    );
}

#[test]
fn invalid_index() {
    let context = uv_test::test_context!("3.12");

    let pyproject_toml = indoc! {r#"
        [project]
        name = "foo"
        version = "0.1.0"

        [[tool.uv.index]]
        explicit = true
        name = "foo"
        url = "https://example.com"

        [[tool.uv.index]]
        name = "internal"
        url = "https://internal.example.org"
    "#};
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(pyproject_toml)
        .unwrap();

    let ok_wheel = current_dir()
        .unwrap()
        .join("../../test/links/ok-1.0.0-py3-none-any.whl");

    // No such index
    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("__token__")
        .arg("-p")
        .arg("dummy")
        .arg("--index")
        .arg("bar")
        .arg(&ok_wheel), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Index not found: `bar`. Found indexes: `foo`, `internal`
    "
    );

    // Index does not have a publish URL
    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("__token__")
        .arg("-p")
        .arg("dummy")
        .arg("--index")
        .arg("foo")
        .arg(&ok_wheel), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Index is missing a publish URL: `foo`
    "
    );
}

/// Ensure that we read index credentials from the environment when publishing.
///
/// <https://github.com/astral-sh/uv/issues/11836#issuecomment-3022735011>
#[tokio::test]
async fn read_index_credential_env_vars_for_check_url() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_sizes()
        .with_filtered_http_retries();

    let server = MockServer::start().await;

    context
        .init()
        .arg("--name")
        .arg("astral-test-private")
        .arg(".")
        .assert()
        .success();

    context.build().arg("--wheel").assert().success();

    let mut file = OpenOptions::new()
        .write(true)
        .append(true)
        .create(false)
        .open(context.temp_dir.join("pyproject.toml"))
        .unwrap();
    file.write_all(
        formatdoc! {
            r#"
            [[tool.uv.index]]
            name = "private-index"
            url = "{index_uri}/simple/"
            publish-url = "{index_uri}/upload"
            "#,
            index_uri = server.uri()
        }
        .as_bytes(),
    )
    .unwrap();

    let filename = "astral_test_private-0.1.0-py3-none-any.whl";
    let wheel = context.temp_dir.join("dist").join(filename);
    let sha256 = hex::encode(Sha256::digest(context.read_bytes(&wheel)));

    let simple_index = json! ({
          "files": [
            {
              "filename": filename,
              "hashes": {
                "sha256": sha256
              },
              "url": format!("{}/{}", server.uri(), filename),
            }
        ]
    });
    Mock::given(method("GET"))
        .and(path("/simple/astral-test-private/"))
        .and(basic_auth("username", "secret"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            simple_index.to_string().into_bytes(),
            "application/vnd.pypi.simple.v1+json",
        ))
        .mount(&server)
        .await;

    // Test that we fail without credentials
    uv_snapshot!(context.filters(), context.publish()
        .arg(&wheel)
        .arg("--index")
        .arg("private-index")
        .arg("--trusted-publishing")
        .arg("never"),
        @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing astral_test_private-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Uploading astral_test_private-0.1.0-py3-none-any.whl ([SIZE]KiB)
    error: Failed to publish `dist/astral_test_private-0.1.0-py3-none-any.whl` to `http://[LOCALHOST]/upload`
      cause: Failed to send POST request
      cause: Missing credentials for: http://[LOCALHOST]/upload
    "
    );
    // Test that it works with credentials
    uv_snapshot!(context.filters(), context.publish()
        .arg(&wheel)
        .arg("--index")
        .arg("private-index")
        .env(EnvVars::index_username("PRIVATE_INDEX"), "username")
        .env(EnvVars::index_password("PRIVATE_INDEX"), "secret")
        .arg("--trusted-publishing")
        .arg("never"),
        @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    File astral_test_private-0.1.0-py3-none-any.whl already exists, skipping
    "
    );
}

/// The index check supplies the username needed by keyring for the upload.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn index_username_used_for_keyring() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;

    context
        .pip_install()
        .arg(
            context
                .workspace_root
                .join("test/packages/keyring_test_plugin"),
        )
        .assert()
        .success();

    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {
            r#"
        [[tool.uv.index]]
        name = "private-index"
        url = "{index_uri}/simple/"
        publish-url = "{index_uri}/upload"
        "#,
            index_uri = server.uri()
        })
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .and(basic_auth("VssSessionToken", "secret"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("VssSessionToken", "secret"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--index")
        .arg("private-index")
        .arg("--trusted-publishing")
        .arg("never")
        .arg("--keyring-provider")
        .arg("subprocess")
        .arg(dummy_wheel())
        .env(EnvVars::PATH, venv_bin_path(&context.venv))
        .env(EnvVars::index_username("PRIVATE_INDEX"), "VssSessionToken")
        .env(EnvVars::KEYRING_TEST_CREDENTIALS, json!({
            format!("{}/simple/", server.uri()): {"VssSessionToken": "secret"},
            format!("{}/upload", server.uri()): {"VssSessionToken": "secret"},
        }).to_string()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Keyring request for VssSessionToken@http://[LOCALHOST]/simple/
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Keyring request for VssSessionToken@http://[LOCALHOST]/upload
    ");
}

#[tokio::test]
async fn check_url_missing_package_ignores_content_type() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_raw("Not found", "text/plain; charset=UTF-8"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--check-url")
        .arg(format!("{}/simple/", server.uri()))
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );
}

#[tokio::test]
async fn check_url_missing_package_follows_redirect() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();

    let gitlab_server = MockServer::start().await;
    let pypi_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/simple/ok/", pypi_server.uri()))
                .set_body_raw("Redirecting", "text/plain"),
        )
        .expect(1)
        .mount(&gitlab_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_raw("Not found", "text/plain; charset=UTF-8"),
        )
        .expect(1)
        .mount(&pypi_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&gitlab_server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--check-url")
        .arg(format!("{}/simple/", gitlab_server.uri()))
        .arg("--publish-url")
        .arg(format!("{}/upload", gitlab_server.uri()))
        .arg(dummy_wheel()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );
}

/// Native GitLab CI trusted publishing using `PYPI_ID_TOKEN` revokes the token after all uploads.
#[tokio::test]
async fn gitlab_trusted_publishing_pypi_id_token() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();

    let server = MockServer::start().await;

    // Audience endpoint (PyPI)
    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{\"audience\":\"pypi\"}", "application/json"),
        )
        .mount(&server)
        .await;

    // Mint token endpoint returns a short-lived API token
    Mock::given(method("POST"))
        .and(path("/_/oidc/mint-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{\"token\":\"apitoken\"}", "application/json"),
        )
        .mount(&server)
        .await;

    // Upload endpoint requires the minted token as Basic auth
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "apitoken"))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/_/oidc/burn-token"))
        .and(body_json(json!({ "token": "apitoken" })))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&server)
        .await;

    // Trusted publishing is detected automatically without an explicit flag.
    uv_snapshot!(context.filters(), context.publish()
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .arg(basic_app_wheel())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 2 files to http://[LOCALHOST]/upload
    Hashing basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Uploading basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );

    let requests = server
        .received_requests()
        .await
        .expect("Request recording is enabled");
    insta::assert_debug_snapshot!(
        requests.iter().map(|request| request.url.path()).collect::<Vec<_>>(),
        @r#"
    [
        "/_/oidc/audience",
        "/_/oidc/mint-token",
        "/upload",
        "/upload",
        "/_/oidc/burn-token",
    ]
    "#
    );
}

/// Native GitLab CI trusted publishing using `TESTPYPI_ID_TOKEN`
#[tokio::test]
async fn gitlab_trusted_publishing_testpypi_id_token() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();

    let server = MockServer::start().await;

    // Audience endpoint (TestPyPI)
    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{\"audience\":\"testpypi\"}", "application/json"),
        )
        .mount(&server)
        .await;

    // Mint token endpoint returns a short-lived API token
    Mock::given(method("POST"))
        .and(path("/_/oidc/mint-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{\"token\":\"apitoken\"}", "application/json"),
        )
        .mount(&server)
        .await;

    // Upload endpoint requires the minted token as Basic auth
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "apitoken"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/_/oidc/burn-token"))
        .and(body_json(json!({ "token": "apitoken" })))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        // Emulate GitLab CI with TESTPYPI_ID_TOKEN present
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::TESTPYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );
}

/// Failure to revoke a token must not change the outcome of publishing.
#[tokio::test]
async fn trusted_publishing_burn_failure() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_sizes()
        .with_filtered_http_retries();
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_/oidc/mint-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "token": "apitoken" })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_/oidc/burn-token"))
        .and(body_json(json!({ "token": "apitoken" })))
        // An index implementing the minting API may not support token revocation yet.
        // Response bodies must not be logged, as they could echo the token.
        .respond_with(ResponseTemplate::new(404).set_body_raw("apitoken", "text/plain"))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "apitoken"))
        .respond_with(ResponseTemplate::new(200))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    warning: Failed to invalidate trusted publishing token. It will expire naturally. Cause: Failed to fetch: http://[LOCALHOST]/_/oidc/burn-token
    "
    );

    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "apitoken"))
        .respond_with(ResponseTemplate::new(400).set_body_raw("Upload failed", "text/plain"))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    warning: Failed to invalidate trusted publishing token. It will expire naturally. Cause: Failed to fetch: http://[LOCALHOST]/_/oidc/burn-token
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/upload`
      cause: Server returned status code 400 Bad Request. Server says: Upload failed
    "
    );
}

/// A token is revoked even if reading distribution metadata fails before the upload.
#[tokio::test]
async fn trusted_publishing_burn_after_prepare_failure() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;
    let wheel = context.temp_dir.child("a-1.0.0-py3-none-any.whl");
    wheel.touch().expect("Failed to create wheel");

    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_/oidc/mint-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "token": "apitoken" })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_/oidc/burn-token"))
        .and(body_json(json!({ "token": "apitoken" })))
        .respond_with(ResponseTemplate::new(202))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "apitoken"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(wheel.path())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing a-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: a-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    "
    );

    // Preparation remains per-file: the valid wheel uploads before a later preparation fails.
    let later_wheel = context.temp_dir.child("z-1.0.0-py3-none-any.whl");
    later_wheel.touch().expect("Failed to create wheel");
    uv_snapshot!(context.filters(), context.publish()
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .arg(later_wheel.path())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Publishing 2 files to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Hashing z-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: z-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    "
    );

    let requests = server
        .received_requests()
        .await
        .expect("Request recording is enabled");
    insta::assert_debug_snapshot!(
        requests.iter().map(|request| request.url.path()).collect::<Vec<_>>(),
        @r#"
    [
        "/_/oidc/audience",
        "/_/oidc/mint-token",
        "/_/oidc/burn-token",
        "/_/oidc/audience",
        "/_/oidc/mint-token",
        "/upload",
        "/_/oidc/burn-token",
    ]
    "#
    );
}

/// Both successful and failed dry runs finalize the session without uploading or signing.
#[tokio::test]
async fn trusted_publishing_dry_run() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;

    mock_trusted_publishing(&server, 2).await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--preview-features")
        .arg("pypi-attestations")
        .arg("--attestations")
        .arg("always")
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against http://[LOCALHOST]/upload
    Checking ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );

    let wheel = context.temp_dir.child("a-1.0.0-py3-none-any.whl");
    wheel.touch().expect("Failed to create wheel");
    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(wheel.path())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Checking 1 file against http://[LOCALHOST]/upload
    Checking a-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: a-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    Found issues with 1 file
    "
    );

    let requests = server
        .received_requests()
        .await
        .expect("Request recording is enabled");
    insta::assert_debug_snapshot!(
        requests.iter().map(|request| request.url.path()).collect::<Vec<_>>(),
        @r#"
    [
        "/_/oidc/audience",
        "/_/oidc/mint-token",
        "/_/oidc/burn-token",
        "/_/oidc/audience",
        "/_/oidc/mint-token",
        "/_/oidc/burn-token",
    ]
    "#
    );
}

/// Skipped files are not prepared, and the session still invalidates its token.
#[tokio::test]
async fn trusted_publishing_all_skipped() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;
    let non_normalized = context.temp_dir.child("ok-1.01.0-py3-none-any.whl");
    non_normalized.touch().expect("Failed to create wheel");
    let attestation = context
        .temp_dir
        .child("ok-1.0.0-py3-none-any.whl.publish.attestation");
    attestation
        .write_str("not JSON")
        .expect("Failed to write attestation");

    mock_trusted_publishing(&server, 1).await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let sha256 = hex::encode(Sha256::digest(context.read_bytes(dummy_wheel())));
    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "files": [{
                        "filename": "ok-1.0.0-py3-none-any.whl",
                        "hashes": { "sha256": sha256 },
                        "url": format!("{}/ok-1.0.0-py3-none-any.whl", server.uri()),
                    }]
                })
                .to_string(),
                "application/vnd.pypi.simple.v1+json",
            ),
        )
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--trusted-publishing")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg("--check-url")
        .arg(format!("{}/simple/", server.uri()))
        .arg(dummy_wheel())
        .arg(attestation.path())
        .arg(non_normalized.path())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 2 files to http://[LOCALHOST]/upload
    File ok-1.0.0-py3-none-any.whl already exists, skipping
    warning: `ok-1.01.0-py3-none-any.whl` has a non-normalized filename (expected `ok-1.1.0-py3-none-any.whl`), skipping
    "
    );

    let requests = server
        .received_requests()
        .await
        .expect("Request recording is enabled");
    insta::assert_debug_snapshot!(
        requests.iter().map(|request| request.url.path()).collect::<Vec<_>>(),
        @r#"
    [
        "/_/oidc/audience",
        "/_/oidc/mint-token",
        "/simple/ok/",
        "/_/oidc/burn-token",
    ]
    "#
    );
}

/// Explicit credentials are not revoked, even in a trusted publishing environment.
#[tokio::test]
async fn trusted_publishing_does_not_burn_explicit_token() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/_/oidc/burn-token"))
        .respond_with(ResponseTemplate::new(202))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "explicit-token"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--token")
        .arg("explicit-token")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITLAB_CI, "true")
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );
}

/// PyPI returns `application/json` errors with a `code` field.
#[tokio::test]
async fn upload_error_pypi_json() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_sizes()
        .with_filtered_http_retries();
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(400).set_body_raw(
            r#"{"message": "Error", "code": "400 Use 'source' as Python version for an sdist.", "title": "Bad Request"}"#,
            "application/json",
        ))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/upload`
      cause: Server returned status code 400 Bad Request. Server says: 400 Use 'source' as Python version for an sdist.
    "
    );
}

/// Handle `application/problem+json` errors with RFC 9457 Problem Details.
#[tokio::test]
async fn upload_error_problem_details() {
    let context = uv_test::test_context!("3.12")
        .with_filtered_sizes()
        .with_filtered_http_retries();
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(400).set_body_raw(
            r#"{"type": "about:blank", "status": 400, "title": "Bad Request", "detail": "Missing required field `name`"}"#,
            "application/problem+json",
        ))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish `[WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl` to `http://[LOCALHOST]/upload`
      cause: Server returned status code 400 Bad Request. Server message: Bad Request, Missing required field `name`
    "
    );
}

/// A dry run checks valid distribution metadata without uploading the file.
#[tokio::test]
async fn dry_run_does_not_upload() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg("--token")
        .arg("dummy")
        .arg(dummy_wheel()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against http://[LOCALHOST]/upload
    Checking ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );
}

/// Python's `tarfile` omits the NUL terminator when a group name fills the 32-byte header field.
#[cfg(feature = "test-python")]
#[test]
fn dry_run_sdist_with_full_group_name() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let sdist = context.temp_dir.child("example-1.0.tar.gz");
    context
        .python_command()
        .arg("-c")
        .arg(indoc! {r#"
            import io
            import sys
            import tarfile

            data = b"Metadata-Version: 2.3\nName: example\nVersion: 1.0\n"
            with tarfile.open(sys.argv[1], "w:gz", format=tarfile.PAX_FORMAT) as archive:
                info = tarfile.TarInfo("example-1.0/PKG-INFO")
                info.size = len(data)
                info.gname = "g" * 32
                archive.addfile(info, io.BytesIO(data))
        "#})
        .arg(sdist.path())
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/")
        .arg("--token")
        .arg("dummy")
        .arg(sdist.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against https://test.pypi.org/legacy/
    Checking example-1.0.tar.gz ([SIZE]B)
    ");
}

/// Only the index under `work` lists the wheel. Both `--check-url` and
/// `UV_PUBLISH_CHECK_URL` must honor `--directory` to skip the upload.
#[test]
fn relative_check_url_with_directory() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    let sha256 = hex::encode(Sha256::digest(context.read_bytes(dummy_wheel())));
    context
        .temp_dir
        .child("work/simple/ok/index.html")
        .write_str(&format!(
            r#"<a href="ok-1.0.0-py3-none-any.whl#sha256={sha256}">ok-1.0.0-py3-none-any.whl</a>"#
        ))?;

    let cli = capture_uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--directory")
        .arg("work")
        .arg("--token")
        .arg("dummy")
        .arg(dummy_wheel())
        .arg("--check-url")
        .arg("./simple"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against https://upload.pypi.org/legacy/
    File ok-1.0.0-py3-none-any.whl already exists, skipping
    ");
    let env = capture_uv_snapshot!(
        context.filters(),
        context
            .publish()
            .arg("--dry-run")
            .arg("--directory")
            .arg("work")
            .arg("--token")
            .arg("dummy")
            .arg(dummy_wheel())
            .env(EnvVars::UV_PUBLISH_CHECK_URL, "./simple")
    );
    assert_eq!(cli, env);
    Ok(())
}

/// A drive-relative path needs Windows to resolve it against the drive's working directory.
#[cfg(windows)]
#[test]
fn drive_relative_check_url() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--check-url")
        .arg("C:missing-index")
        .arg("--token")
        .arg("dummy")
        .arg(dummy_wheel()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Checking 1 file against https://upload.pypi.org/legacy/
    Checking ok-1.0.0-py3-none-any.whl ([SIZE]B)
    ");
}

/// An unavailable check URL takes precedence over a later invalid distribution.
#[tokio::test]
async fn dry_run_mixed_failures() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;
    Mock::given(path("/simple/ok/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let invalid = context.temp_dir.child("z-1.0.0-py3-none-any.whl");
    invalid.touch()?;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg("--check-url")
        .arg(format!("{}/simple", server.uri()))
        .arg("--token")
        .arg("dummy")
        .arg(dummy_wheel())
        .arg(invalid.path())
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Checking 2 files against http://[LOCALHOST]/upload
    error: Failed to query check URL
      cause: Failed to fetch: http://[LOCALHOST]/simple/ok/
      cause: HTTP status server error (503 Service Unavailable) for url (http://[LOCALHOST]/simple/ok/)
    Checking z-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: z-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    Found issues with 2 files
    ");
    Ok(())
}

/// Test that `--dry-run` checks all files and reports all errors instead of
/// stopping at the first failure.
#[test]
fn dry_run_reports_all_errors() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();

    // Create two fake wheel files that will fail metadata reading.
    let wheel_a = context.temp_dir.child("a-1.0.0-py3-none-any.whl");
    wheel_a.touch().unwrap();
    let wheel_b = context.temp_dir.child("b-1.0.0-py3-none-any.whl");
    wheel_b.touch().unwrap();

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/")
        .arg("--token")
        .arg("dummy")
        .arg(wheel_a.path())
        .arg(wheel_b.path()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Checking 2 files against https://test.pypi.org/legacy/
    Checking a-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: a-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    Checking b-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: b-1.0.0-py3-none-any.whl
      cause: Failed to read metadata
      cause: Failed to read from zip file
      cause: unable to locate the end of central directory record
    Found issues with 2 files
    "
    );
}

#[test]
fn required_attestations_with_trusted_publishing_disabled() {
    let context = uv_test::test_context_with_versions!(&[]);
    uv_snapshot!(context.filters(), context.publish()
        .arg("--preview-features")
        .arg("pypi-attestations")
        .arg("--attestations")
        .arg("always")
        .arg("--trusted-publishing")
        .arg("never")
        .arg(dummy_wheel()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to https://upload.pypi.org/legacy/
    error: Cannot generate PyPI Publish attestations because trusted publishing is disabled
    ");
}

/// Requiring signing makes a failure to obtain trusted publishing credentials fatal, even when
/// trusted publishing would normally fall back to another credential source.
#[tokio::test]
async fn required_attestations_report_trusted_publishing_error() {
    let context = uv_test::test_context_with_versions!(&[]);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/_/oidc/audience"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "audience": "pypi" })))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--preview-features")
        .arg("pypi-attestations")
        .arg("--attestations")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITLAB_CI, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    error: Failed to obtain token for trusted publishing
      cause: Failed to discover OIDC token
      cause: GitLab CI detection error
      cause: ID token variable not found: PYPI_ID_TOKEN
    ");
}

/// A PyPI token cannot sign an attestation. If signing fails, revoke the token without uploading.
#[tokio::test]
async fn publish_attestations_missing_sigstore_token() {
    let context = uv_test::test_context_with_versions!(&[]).with_filtered_sizes();
    let server = MockServer::start().await;
    mock_trusted_publishing(&server, 1).await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--preview-features")
        .arg("pypi-attestations")
        .arg("--attestations")
        .arg("always")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(dummy_wheel())
        .env(EnvVars::GITLAB_CI, "true")
        .env_remove(EnvVars::SIGSTORE_ID_TOKEN)
        .env(EnvVars::PYPI_ID_TOKEN, "gitlab-oidc-jwt"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: [WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl
      cause: Failed to sign the PyPI Publish attestation
      cause: Failed to obtain an OIDC token for the `sigstore` audience
      cause: Failed to discover OIDC token
      cause: GitLab CI detection error
      cause: ID token variable not found: SIGSTORE_ID_TOKEN
    ");
}

/// Preparation validates attestations, including during dry runs, unless they are disabled.
#[tokio::test]
async fn publish_invalid_attestations() {
    let context = uv_test::test_context!("3.12").with_filtered_sizes();
    let server = MockServer::start().await;
    let app_attestation = context
        .temp_dir
        .child("basic_app-0.1.0-py3-none-any.whl.publish.attestation");
    app_attestation
        .write_str("{")
        .expect("Failed to write attestation");
    let ok_attestation = context
        .temp_dir
        .child("ok-1.0.0-py3-none-any.whl.publish.attestation");
    ok_attestation
        .write_str("{")
        .expect("Failed to write attestation");

    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "dummy"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .arg("--token")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(basic_app_wheel())
        .arg(app_attestation.path()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Publishing 1 file to http://[LOCALHOST]/upload
    Hashing basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    error: Failed to publish: [WORKSPACE]/test/links/basic_app-0.1.0-py3-none-any.whl
      cause: Invalid PEP 740 attestation (not JSON): [TEMP_DIR]/basic_app-0.1.0-py3-none-any.whl.publish.attestation
      cause: EOF while parsing an object at line 1 column 1
    ");

    uv_snapshot!(context.filters(), context.publish()
        .arg("--dry-run")
        .arg("--token")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(basic_app_wheel())
        .arg(app_attestation.path())
        .arg(dummy_wheel())
        .arg(ok_attestation.path()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Checking 2 files against http://[LOCALHOST]/upload
    Checking basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    error: Failed to publish: [WORKSPACE]/test/links/basic_app-0.1.0-py3-none-any.whl
      cause: Invalid PEP 740 attestation (not JSON): [TEMP_DIR]/basic_app-0.1.0-py3-none-any.whl.publish.attestation
      cause: EOF while parsing an object at line 1 column 1
    Checking ok-1.0.0-py3-none-any.whl ([SIZE]B)
    error: Failed to publish: [WORKSPACE]/test/links/ok-1.0.0-py3-none-any.whl
      cause: Invalid PEP 740 attestation (not JSON): [TEMP_DIR]/ok-1.0.0-py3-none-any.whl.publish.attestation
      cause: EOF while parsing an object at line 1 column 1
    Found issues with 2 files
    ");

    server.verify().await;
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(basic_auth("__token__", "dummy"))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.publish()
        .env(EnvVars::UV_PUBLISH_ATTESTATIONS, "always")
        .arg("--no-attestations")
        .arg("--token")
        .arg("dummy")
        .arg("--publish-url")
        .arg(format!("{}/upload", server.uri()))
        .arg(basic_app_wheel())
        .arg(app_attestation.path())
        .arg(dummy_wheel())
        .arg(ok_attestation.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 2 files to http://[LOCALHOST]/upload
    Hashing basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Uploading basic_app-0.1.0-py3-none-any.whl ([SIZE]KiB)
    Hashing ok-1.0.0-py3-none-any.whl ([SIZE]B)
    Uploading ok-1.0.0-py3-none-any.whl ([SIZE]B)
    "
    );

    let requests = server
        .received_requests()
        .await
        .expect("Request recording is enabled");
    insta::assert_json_snapshot!(
        requests.iter().map(upload_attestations).collect::<Vec<_>>(),
        @r#"
    [
      null,
      null
    ]
    "#
    );
}

/// Skip distributions with non-normalized filenames (e.g., leading zeros in version).
#[test]
fn non_normalized_filename_skip() {
    let context = uv_test::test_context!("3.12");

    // Create wheel and source distribution files with non-normalized versions.
    let wheel = context.temp_dir.child("ok-1.01.0-py3-none-any.whl");
    wheel.touch().unwrap();
    let source_dist = context.temp_dir.child("ok-1.01.0.tar.gz");
    source_dist.touch().unwrap();

    uv_snapshot!(context.filters(), context.publish()
        .arg("-u")
        .arg("dummy")
        .arg("-p")
        .arg("dummy")
        .arg("--publish-url")
        .arg("https://test.pypi.org/legacy/")
        .arg(wheel.path())
        .arg(source_dist.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Publishing 2 files to https://test.pypi.org/legacy/
    warning: `ok-1.01.0-py3-none-any.whl` has a non-normalized filename (expected `ok-1.1.0-py3-none-any.whl`), skipping
    warning: `ok-1.01.0.tar.gz` has a non-normalized filename (expected `ok-1.1.0.tar.gz`), skipping
    "
    );
}
