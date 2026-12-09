use std::convert::Infallible;
use std::future::ready;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use assert_cmd::assert::OutputAssertExt;
use assert_fs::fixture::{ChildPath, FileWriteStr, PathChild};
use bytes::Bytes;
use http::StatusCode;
use http::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderValue, IF_RANGE, RANGE,
};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use indoc::{formatdoc, indoc};
use insta::{allow_duplicates, assert_snapshot};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_stream::wrappers::ReceiverStream;
#[cfg(feature = "test-python")]
use wiremock::matchers::header;
use wiremock::matchers::{any, method};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[cfg(feature = "test-pypi")]
use uv_redacted::SafeUrl;
use uv_static::EnvVars;
#[cfg(all(feature = "test-python", feature = "test-universal"))]
use uv_test::make_project;
#[cfg(all(feature = "test-python", feature = "test-universal"))]
use uv_test::package_server::PackageServer;
#[cfg(feature = "test-python")]
use uv_test::packse::WheelBuilder;
use uv_test::{TestContext, uv_snapshot};

/// Creates a CONNECT tunnel proxy that forwards connections to the target.
///
/// Returns the proxy address. The proxy runs in a background thread.
fn start_connect_tunnel_proxy() -> std::net::SocketAddr {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Spawn a real OS thread for the proxy server
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut client) = stream else { break };

            // Handle each connection in its own thread
            std::thread::spawn(move || {
                // Read the CONNECT request
                let mut buf = vec![0u8; 4096];
                let mut total_read = 0;
                loop {
                    let n = match client.read(&mut buf[total_read..]) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    total_read += n;
                    if buf[..total_read]
                        .array_windows()
                        .any(|window| window == b"\r\n\r\n")
                    {
                        break;
                    }
                }

                let request = String::from_utf8_lossy(&buf[..total_read]);

                // Parse "CONNECT host:port HTTP/1.1\r\n"
                let Some(target_addr) = request
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("CONNECT "))
                    .and_then(|s| s.split_whitespace().next())
                    .map(ToString::to_string)
                else {
                    return;
                };

                // Connect to the target
                let Ok(mut target) = TcpStream::connect(&target_addr) else {
                    return;
                };

                // Send 200 Connection Established
                if client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .is_err()
                {
                    return;
                }

                // Bidirectionally forward data using two threads
                let mut client_read = client.try_clone().unwrap();
                let mut target_write = target.try_clone().unwrap();

                let c2t =
                    std::thread::spawn(move || std::io::copy(&mut client_read, &mut target_write));

                let _ = std::io::copy(&mut target, &mut client);
                let _ = c2t.join();
            });
        }
    });

    addr
}

/// Creates a mock that serves a Simple API index page for iniconfig.
async fn mock_simple_api(server: &MockServer) {
    // Simple API response for iniconfig pointing to the real PyPI wheel.
    // Uses upload-time before EXCLUDE_NEWER (2024-03-25) so the package is available.
    let body = json!({
        "name": "iniconfig",
        "files": [{
            "filename": "iniconfig-2.0.0-py3-none-any.whl",
            "url": "https://files.pythonhosted.org/packages/ef/a6/62565a6e1cf69e10f5727360368e451d4b7f58beeac6173dc9db836a5b46/iniconfig-2.0.0-py3-none-any.whl",
            "hashes": {
                "sha256": "b6a85871a79d2e3b22d2d1b94ac2824226a63c6b741c88f7ae975f18b6778374"
            },
            "requires-python": ">=3.8",
            "upload-time": "2024-01-01T00:00:00Z"
        }]
    });

    // Serve the simple index for iniconfig - use any() matcher since HTTP proxy
    // requests may have the full URL in the path
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body.to_string(), "application/vnd.pypi.simple.v1+json"),
        )
        .mount(server)
        .await;
}

fn connection_reset(_request: &wiremock::Request) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "Connection reset by peer")
}

/// Returns true if the mock server has received any requests.
async fn has_received_requests(server: &MockServer) -> bool {
    !server.received_requests().await.unwrap().is_empty()
}

/// Answers with a retryable HTTP status 500.
async fn http_error_server() -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(StatusCode::INTERNAL_SERVER_ERROR))
        .mount(&server)
        .await;

    let mock_server_uri = server.uri();
    (server, mock_server_uri)
}

/// Answers with a retryable connection reset IO error.
async fn io_error_server() -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with_err(connection_reset)
        .mount(&server)
        .await;

    let mock_server_uri = server.uri();
    (server, mock_server_uri)
}

/// Answers with a retryable HTTP status 500 for 2 times, then with a retryable connection reset
/// IO error.
///
/// Tests different errors paths inside uv, which retries 3 times by default, for a total for 4
/// requests.
async fn mixed_error_server() -> (MockServer, String) {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .respond_with_err(connection_reset)
        .up_to_n_times(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(StatusCode::INTERNAL_SERVER_ERROR))
        .up_to_n_times(2)
        .mount(&server)
        .await;

    let mock_server_uri = server.uri();
    (server, mock_server_uri)
}

type StreamingResponse = hyper::Response<BoxBody<Bytes, Infallible>>;

/// Emit some bytes, then wait before ending the response body.
fn delayed_body(bytes: Bytes, delay: Duration) -> BoxBody<Bytes, Infallible> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let _ = tx.send(Ok(Frame::data(bytes))).await;
        tokio::time::sleep(delay).await;
    });
    StreamBody::new(ReceiverStream::new(rx)).boxed()
}

fn time_out_response(
    _request: hyper::Request<hyper::body::Incoming>,
) -> Result<StreamingResponse, http::Error> {
    hyper::Response::builder()
        .header("Content-Type", "text/html")
        .body(delayed_body(Bytes::new(), Duration::from_mins(1)))
}

/// Run a streaming HTTP server on its own runtime so test subprocesses cannot starve it.
/// Dropping the guard shuts down the runtime and all connection tasks.
fn streaming_server<F>(handler: F) -> (String, impl Drop)
where
    F: Fn(hyper::Request<hyper::body::Incoming>) -> Result<StreamingResponse, http::Error>
        + Send
        + Sync
        + 'static,
{
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            tokio::select! {
                () = async {
                    while let Ok((stream, _)) = listener.accept().await {
                        let handler = handler.clone();
                        tokio::spawn(async move {
                            let _ = hyper_util::server::conn::auto::Builder::new(
                                hyper_util::rt::TokioExecutor::new(),
                            )
                            .serve_connection(TokioIo::new(stream), service_fn(move |request| {
                                ready(handler(request))
                            }))
                            .await;
                        });
                    }
                } => {}
                _ = shutdown_rx => {}
            }
        });
    });
    (server, shutdown_tx)
}

/// An empty `SSL_CERT_FILE` prevents the Linux verifier from discovering system roots.
#[cfg(all(feature = "test-python", target_os = "linux"))]
#[test]
fn empty_ssl_cert_file_system_certs_preview() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("requirements.in")
        .write_str("tqdm")?;

    uv_snapshot!(context.filters(), context
        .pip_compile()
        .arg("requirements.in")
        .arg("--no-index")
        .args(["--preview-features", "system-certs-default"])
        .env(EnvVars::SSL_CERT_FILE, "")
        .env_remove(EnvVars::SSL_CERT_DIR)
        .env_remove(EnvVars::UV_SYSTEM_CERTS)
        .env_remove(EnvVars::UV_TLS_CA_STORE), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: failed to build HTTP client
      cause: builder error
      cause: unexpected error: No CA certificates were loaded from the system

    hint: `SSL_CERT_FILE` is set to an empty value. Unset it to allow uv to read the system CA store.
    ");
    Ok(())
}

/// With no local interpreter, the first HTTP client is built for the Python download.
#[cfg(all(feature = "test-python-managed", target_os = "linux"))]
#[test]
fn empty_ssl_cert_file_python_download() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[])
        .without_python_download_cache()
        .with_managed_python_dirs();
    context
        .temp_dir
        .child("requirements.in")
        .write_str("tqdm")?;

    uv_snapshot!(context.filters(), context
        .pip_compile()
        .arg("requirements.in")
        .arg("--no-index")
        .args(["--python", "3.12"])
        .args(["--tls-ca-store", "system"])
        .env(EnvVars::SSL_CERT_FILE, "")
        .env_remove(EnvVars::SSL_CERT_DIR)
        .env_remove(EnvVars::UV_SYSTEM_CERTS)
        .env_remove(EnvVars::UV_TLS_CA_STORE), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: failed to build HTTP client
      cause: builder error
      cause: unexpected error: No CA certificates were loaded from the system

    hint: `SSL_CERT_FILE` is set to an empty value. Unset it to allow uv to read the system CA store.
    ");
    Ok(())
}

/// Remote requirements need an HTTP client before the registry client is built.
#[cfg(all(feature = "test-python", target_os = "linux"))]
#[test]
fn empty_ssl_cert_file_remote_requirements() {
    let context = uv_test::test_context!("3.12");

    uv_snapshot!(context.filters(), context
        .pip_compile()
        .arg("https://localhost/requirements.txt")
        .arg("--no-index")
        .args(["--tls-ca-store", "system"])
        .env(EnvVars::SSL_CERT_FILE, "")
        .env_remove(EnvVars::SSL_CERT_DIR)
        .env_remove(EnvVars::UV_SYSTEM_CERTS)
        .env_remove(EnvVars::UV_TLS_CA_STORE), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Error while accessing remote requirements file: https://localhost/requirements.txt
      cause: failed to build HTTP client
      cause: builder error
      cause: unexpected error: No CA certificates were loaded from the system

    hint: `SSL_CERT_FILE` is set to an empty value. Unset it to allow uv to read the system CA store.
    ");
}

/// A missing CA store is a user error even when wrapped in `LockError`.
#[cfg(all(
    feature = "test-python",
    feature = "test-universal",
    target_os = "linux"
))]
#[test]
fn empty_ssl_cert_file_lock() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    make_project(context.temp_dir.path(), "project", "")?;

    uv_snapshot!(context.filters(), context
        .lock()
        .arg("--no-index")
        .args(["--tls-ca-store", "system"])
        .env(EnvVars::SSL_CERT_FILE, "")
        .env_remove(EnvVars::SSL_CERT_DIR)
        .env_remove(EnvVars::UV_SYSTEM_CERTS)
        .env_remove(EnvVars::UV_TLS_CA_STORE), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: failed to build HTTP client
      cause: builder error
      cause: unexpected error: No CA certificates were loaded from the system

    hint: `SSL_CERT_FILE` is set to an empty value. Unset it to allow uv to read the system CA store.
    ");
    Ok(())
}

/// Invalid explicit certificate files disable the default trust roots rather than being ignored.
#[tokio::test]
async fn invalid_ssl_cert_file_warns_default_roots_are_disabled() {
    let context = uv_test::test_context!("3.12");
    let (_server_drop_guard, mock_server_uri) = http_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--index-url")
        .arg(&mock_server_uri)
        .env(EnvVars::SSL_CERT_FILE, context.temp_dir.join("missing.pem"))
        .env_remove(EnvVars::SSL_CERT_DIR)
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: Invalid `SSL_CERT_FILE`. Path does not exist: [TEMP_DIR]/missing.pem. No default certificates will be trusted.
    error: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/tqdm/
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/tqdm/)
    ");
}

/// Invalid explicit certificate directories disable the default trust roots rather than being ignored.
#[tokio::test]
async fn invalid_ssl_cert_dir_warns_default_roots_are_disabled() {
    let context = uv_test::test_context!("3.12");
    let (_server_drop_guard, mock_server_uri) = http_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--index-url")
        .arg(&mock_server_uri)
        .env_remove(EnvVars::SSL_CERT_FILE)
        .env(EnvVars::SSL_CERT_DIR, context.temp_dir.join("missing-certs"))
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: Invalid `SSL_CERT_DIR`. The directory does not exist: [TEMP_DIR]/missing-certs. No default certificates will be trusted.
    error: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/tqdm/
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/tqdm/)
    ");
}

/// Locking reads project index credentials before building the registry client.
#[cfg(all(feature = "test-python", feature = "test-universal"))]
#[test]
fn invalid_index_credentials_lock() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    make_project(
        context.temp_dir.path(),
        "project",
        indoc! {r#"
            [[tool.uv.index]]
            url = "https://user:%FF@example.com/simple"
        "#},
    )?;

    uv_snapshot!(context.filters(), context.lock().arg("--offline"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to parse credentials in index URL: https://user:****@example.com/simple
      cause: URL password contains invalid UTF-8
      cause: invalid utf-8 sequence of 1 bytes from index 0
    ");
    Ok(())
}

/// Frozen sync reads project index credentials without running the lock operation.
#[cfg(all(feature = "test-python", feature = "test-universal"))]
#[test]
fn invalid_index_credentials_sync() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    make_project(context.temp_dir.path(), "project", "")?;
    context.lock().arg("--offline").assert().success();

    make_project(
        context.temp_dir.path(),
        "project",
        indoc! {r#"
            [[tool.uv.index]]
            url = "https://user:%FF@example.com/simple"
        "#},
    )?;

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").arg("--offline"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to parse credentials in index URL: https://user:****@example.com/simple
      cause: URL password contains invalid UTF-8
      cause: invalid utf-8 sequence of 1 bytes from index 0
    ");
    Ok(())
}

/// Check the simple index error message when the server returns HTTP status 500, a retryable error.
#[tokio::test]
async fn simple_http_500() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = http_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--index-url")
        .arg(&mock_server_uri)
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/tqdm/
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/tqdm/)
    ");
}

/// Check the simple index error message when the server returns a retryable IO error.
#[tokio::test]
async fn simple_io_err() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = io_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--index-url")
        .arg(&mock_server_uri)
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/tqdm/
      cause: error sending request for url (http://[LOCALHOST]/tqdm/)
      cause: client error (SendRequest)
      cause: connection closed before message completed
    ");
}

/// Check the find links error message when the server returns HTTP status 500, a retryable error.
#[tokio::test]
async fn find_links_http_500() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = http_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--no-index")
        .arg("--find-links")
        .arg(&mock_server_uri)
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read `--find-links` URL: http://[LOCALHOST]/
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/)
    ");
}

/// Check the find links error message when the server returns a retryable IO error.
#[tokio::test]
async fn find_links_io_error() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = io_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--no-index")
        .arg("--find-links")
        .arg(&mock_server_uri)
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read `--find-links` URL: http://[LOCALHOST]/
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/
      cause: error sending request for url (http://[LOCALHOST]/)
      cause: client error (SendRequest)
      cause: connection closed before message completed
    ");
}

/// Check the error message for a find links index page, a non-streaming request, when the server
/// returns different kinds of retryable errors.
#[tokio::test]
async fn find_links_mixed_error() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = mixed_error_server().await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--no-index")
        .arg("--find-links")
        .arg(&mock_server_uri)
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to read `--find-links` URL: http://[LOCALHOST]/
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/)
    ");
}

/// Check that a missing direct package URL is classified as a user error.
#[tokio::test]
async fn direct_url_http_404() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(StatusCode::NOT_FOUND))
        .mount(&server)
        .await;

    let tqdm_url = format!("{}/tqdm-4.67.1-py3-none-any.whl", server.uri());
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl`
      cause: Failed to fetch: http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl
      cause: HTTP status client error (404 Not Found) for url (http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl)
    ");

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}"))
        .arg("--quiet"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl`
      cause: Failed to fetch: http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl
      cause: HTTP status client error (404 Not Found) for url (http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl)
    ");

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}"))
        .arg("--quiet")
        .arg("--quiet"), @"
    exit_code: 1 (failure)
    ");
}

/// Check the direct package URL error message when the server returns HTTP status 500, a retryable
/// error.
#[tokio::test]
async fn direct_url_http_500() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = http_error_server().await;

    let tqdm_url = format!(
        "{mock_server_uri}/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl"
    );
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}"))
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl`
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl)
    ");
}

/// Check that uv reports HTTP 618 without retrying the download.
#[tokio::test]
async fn direct_url_http_618() {
    let context = uv_test::test_context!("3.12");

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(618))
        .expect(1)
        .mount(&server)
        .await;

    let tqdm_url = format!("{}/tqdm-4.67.1-py3-none-any.whl", server.uri());
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl`
      cause: Failed to fetch: http://[LOCALHOST]/tqdm-4.67.1-py3-none-any.whl
      cause: Invalid HTTP status code 618 from `http://[LOCALHOST]`
    ");
}

/// Check the direct package URL error message when the server returns a retryable IO error.
#[tokio::test]
async fn direct_url_io_error() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = io_error_server().await;

    let tqdm_url = format!(
        "{mock_server_uri}/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl"
    );
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}"))
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl`
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl
      cause: error sending request for url (http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl)
      cause: client error (SendRequest)
      cause: connection closed before message completed
    ");
}

/// Check the error message for direct package URL, a streaming request, when the server returns
/// different kinds of retryable errors.
#[tokio::test]
async fn direct_url_mixed_error() {
    let context = uv_test::test_context!("3.12");

    let (_server_drop_guard, mock_server_uri) = mixed_error_server().await;

    let tqdm_url = format!(
        "{mock_server_uri}/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl"
    );
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}"))
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl`
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/packages/d0/30/dc54f88dd4a2b5dc8a0279bdd7270e735851848b762aeb1c1184ed1f6b14/tqdm-4.67.1-py3-none-any.whl)
    ");
}

fn write_python_downloads_json(context: &TestContext, mock_server_uri: &String) -> ChildPath {
    let python_downloads_json = context.temp_dir.child("python_downloads.json");
    let interpreter = json!({
        "cpython-3.10.0-darwin-aarch64-none": {
            "arch": {
                "family": "aarch64",
                "variant": null
            },
            "libc": "none",
            "major": 3,
            "minor": 10,
            "name": "cpython",
            "os": "darwin",
            "patch": 0,
            "prerelease": "",
            "sha256": null,
            "url": format!("{mock_server_uri}/astral-sh/python-build-standalone/releases/download/20211017/cpython-3.10.0-aarch64-apple-darwin-pgo%2Blto-20211017T1616.tar.zst"),
            "variant": null
        }
    });
    python_downloads_json
        .write_str(&serde_json::to_string(&interpreter).unwrap())
        .unwrap();
    python_downloads_json
}

/// Check the Python install error message when the server returns HTTP status 500, a retryable
/// error.
#[tokio::test]
async fn python_install_http_500() {
    let context = uv_test::test_context!("3.12")
        .without_python_download_cache()
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs();

    let (_server_drop_guard, mock_server_uri) = http_error_server().await;

    let python_downloads_json = write_python_downloads_json(&context, &mock_server_uri);

    uv_snapshot!(context.filters(), context
        .python_install()
        .arg("--quiet")
        .arg("cpython-3.10.0-darwin-aarch64-none")
        .arg("--python-downloads-json-url")
        .arg(python_downloads_json.path())
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to install cpython-3.10.0-[PLATFORM]
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to download `http://[LOCALHOST]/astral-sh/python-build-standalone/releases/download/20211017/cpython-3.10.0-[PLATFORM]-pgo%2Blto-20211017T1616.tar.zst`
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/astral-sh/python-build-standalone/releases/download/20211017/cpython-3.10.0-[PLATFORM]-pgo%2Blto-20211017T1616.tar.zst)
    ");
}

/// Check the Python install error message when the server returns a retryable IO error.
#[tokio::test]
async fn python_install_io_error() {
    let context = uv_test::test_context!("3.12")
        .without_python_download_cache()
        .with_filtered_python_keys()
        .with_filtered_exe_suffix()
        .with_managed_python_dirs();

    let (_server_drop_guard, mock_server_uri) = io_error_server().await;

    let python_downloads_json = write_python_downloads_json(&context, &mock_server_uri);

    uv_snapshot!(context.filters(), context
        .python_install()
        .arg("cpython-3.10.0-darwin-aarch64-none")
        .arg("--python-downloads-json-url")
        .arg(python_downloads_json.path())
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to install cpython-3.10.0-[PLATFORM]
      cause: Request failed after 3 retries in [TIME]
      cause: Failed to download `http://[LOCALHOST]/astral-sh/python-build-standalone/releases/download/20211017/cpython-3.10.0-[PLATFORM]-pgo%2Blto-20211017T1616.tar.zst`
      cause: error sending request for url (http://[LOCALHOST]/astral-sh/python-build-standalone/releases/download/20211017/cpython-3.10.0-[PLATFORM]-pgo%2Blto-20211017T1616.tar.zst)
      cause: client error (SendRequest)
      cause: connection closed before message completed
    ");
}

#[tokio::test]
async fn install_http_retries() {
    let context = uv_test::test_context!("3.12");

    let server = MockServer::start().await;

    // Create a server that always fails, so we can see the number of retries used
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .expect(6)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index")
        .arg(server.uri())
        .env(EnvVars::UV_HTTP_RETRIES, "foo"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse environment variable `UV_HTTP_RETRIES` with invalid value `foo`: invalid digit found in string
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index")
        .arg(server.uri())
        .env(EnvVars::UV_HTTP_RETRIES, "-1"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse environment variable `UV_HTTP_RETRIES` with invalid value `-1`: invalid digit found in string
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index")
        .arg(server.uri())
        .env(EnvVars::UV_HTTP_RETRIES, "999999999999"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse environment variable `UV_HTTP_RETRIES` with invalid value `999999999999`: number too large to fit in target type
    "
    );

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index")
        .arg(server.uri())
        .env(EnvVars::UV_HTTP_RETRIES, "5")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Request failed after 5 retries in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/anyio/
      cause: HTTP status server error (503 Service Unavailable) for url (http://[LOCALHOST]/anyio/)
    "
    );
}

#[tokio::test]
async fn install_http_retry_low_level() {
    let context = uv_test::test_context!("3.12");

    let server = MockServer::start().await;

    // Create a server that fails with a more fundamental error so we trigger
    // earlier error paths
    Mock::given(method("GET"))
        .respond_with_err(|_: &'_ Request| io::Error::new(io::ErrorKind::ConnectionReset, "error"))
        .expect(2)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg("anyio")
        .arg("--index")
        .arg(server.uri())
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Request failed after 1 retry in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/anyio/
      cause: error sending request for url (http://[LOCALHOST]/anyio/)
      cause: client error (SendRequest)
      cause: connection closed before message completed
    "
    );
}

/// Test problem details with a 403 error containing license compliance information
#[tokio::test]
async fn rfc9457_problem_details_license_violation() {
    let context = uv_test::test_context!("3.12").with_filtered_http_retries();

    let server = MockServer::start().await;

    let problem_json = r#"{
        "type": "https://example.com/probs/license-violation",
        "title": "License Compliance Issue",
        "status": 403,
        "detail": "This package version has a license that violates organizational policy."
    }"#;

    // Mock HEAD request to return 200 OK
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(StatusCode::OK))
        .mount(&server)
        .await;

    // Mock GET request to return 403 with problem details
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(StatusCode::FORBIDDEN)
                .set_body_raw(problem_json, "application/problem+json"),
        )
        .mount(&server)
        .await;

    let mock_server_uri = server.uri();
    let tqdm_url = format!("{mock_server_uri}/packages/tqdm-4.67.1-py3-none-any.whl");

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("tqdm @ {tqdm_url}")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/packages/tqdm-4.67.1-py3-none-any.whl`
      cause: Failed to fetch: http://[LOCALHOST]/packages/tqdm-4.67.1-py3-none-any.whl
      cause: Server message: License Compliance Issue, This package version has a license that violates organizational policy.
      cause: HTTP status client error (403 Forbidden) for url (http://[LOCALHOST]/packages/tqdm-4.67.1-py3-none-any.whl)
    ");
}

/// Test that invalid proxy URL in uv.toml produces a helpful error message.
#[tokio::test]
async fn proxy_invalid_url_in_uv_toml() {
    let context = uv_test::test_context!("3.12");

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml
        .write_str(indoc::indoc! {r#"
            http-proxy = "ftp://proxy.example.com:8080"
        "#})
        .unwrap();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig")
        .env_remove(EnvVars::HTTP_PROXY)
        .env_remove(EnvVars::HTTPS_PROXY), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 1, column 14
               |
             1 | http-proxy = "ftp://proxy.example.com:8080"
               |              ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
             invalid proxy URL scheme `ftp` in `ftp://proxy.example.com:8080/`: expected http, https, socks5, or socks5h
    "#);
}

/// Test that invalid proxy URL (not a URL) in uv.toml produces a helpful error message.
#[tokio::test]
async fn proxy_invalid_url_not_a_url_in_uv_toml() {
    let context = uv_test::test_context!("3.12");

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml
        .write_str(indoc::indoc! {r#"
            http-proxy = "not a valid url"
        "#})
        .unwrap();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig")
        .env_remove(EnvVars::HTTP_PROXY)
        .env_remove(EnvVars::HTTPS_PROXY), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 1, column 14
               |
             1 | http-proxy = "not a valid url"
               |              ^^^^^^^^^^^^^^^^^
             invalid proxy URL: invalid international domain name
    "#);
}

/// Test that a SOCKS proxy URL without a host produces a configuration error.
#[test]
fn proxy_url_without_host() -> Result<()> {
    let context = uv_test::test_context!("3.12");

    context
        .temp_dir
        .child("proxy.toml")
        .write_str("http-proxy = \"socks5:foo\"\n")?;
    context.temp_dir.child("requirements.in").write_str("")?;

    uv_snapshot!(context.filters(), context
        .pip_compile()
        .arg("requirements.in")
        .arg("--offline")
        .arg("--config-file")
        .arg("proxy.toml"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: proxy.toml
      cause: TOML parse error at line 1, column 14
               |
             1 | http-proxy = "socks5:foo"
               |              ^^^^^^^^^^^^
             invalid proxy URL: empty host
    "#);

    Ok(())
}

/// Test that valid proxy URL in uv.toml routes requests through the proxy.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn proxy_valid_url_in_uv_toml() {
    let context = uv_test::test_context!("3.12");

    let target_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&target_server)
        .await;

    let proxy_server = MockServer::start().await;
    mock_simple_api(&proxy_server).await;

    let target_uri = target_server.uri();
    let proxy_uri = proxy_server.uri();

    let context = context
        .with_filter((target_uri.clone(), "[TARGET]"))
        .with_filter((proxy_uri.clone(), "[PROXY]"));

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml
        .write_str(&format!(r#"http-proxy = "{proxy_uri}""#))
        .unwrap();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig")
        .arg("--index-url")
        .arg(&target_uri)
        .arg("--config-file")
        .arg(uv_toml.path())
        .env_remove(EnvVars::HTTP_PROXY)
        .env_remove(EnvVars::HTTPS_PROXY)
        .env_remove(EnvVars::ALL_PROXY)
        .env_remove(EnvVars::NO_PROXY), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    assert!(
        has_received_requests(&proxy_server).await,
        "Proxy should have received the request"
    );
    assert!(
        !has_received_requests(&target_server).await,
        "Target should NOT have been called directly when proxy is configured"
    );
}

/// Test that https-proxy in uv.toml routes HTTPS requests through a CONNECT tunnel proxy.
#[cfg(feature = "test-pypi")]
#[test]
fn proxy_https_proxy_in_uv_toml() {
    let context = uv_test::test_context!("3.12");

    let proxy_addr = start_connect_tunnel_proxy();
    let proxy_uri = format!("http://{proxy_addr}");

    let context = context.with_filter((proxy_uri.clone(), "[PROXY]"));

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml
        .write_str(&format!(r#"https-proxy = "{proxy_uri}""#))
        .unwrap();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("--config-file")
        .arg(uv_toml.path())
        .arg("iniconfig")
        .env_remove(EnvVars::HTTP_PROXY)
        .env_remove(EnvVars::HTTPS_PROXY)
        .env_remove(EnvVars::ALL_PROXY)
        .env_remove(EnvVars::NO_PROXY), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");
}

/// Test that no-proxy in uv.toml bypasses the proxy for specified hosts.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn proxy_no_proxy_in_uv_toml() {
    let context = uv_test::test_context!("3.12");

    let target_server = MockServer::start().await;
    mock_simple_api(&target_server).await;

    let proxy_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&proxy_server)
        .await;

    let target_uri = target_server.uri();
    let proxy_uri = proxy_server.uri();

    // `reqwest::NoProxy` matches the host alone, so leave the mock server's port out of
    // the `no-proxy` entry.
    let target_url = SafeUrl::parse(&target_uri).unwrap();
    let target_host = target_url.host_str().unwrap();

    let context = context
        .with_filter((target_uri.clone(), "[TARGET]"))
        .with_filter((proxy_uri.clone(), "[PROXY]"));

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml
        .write_str(&format!(
            r#"
http-proxy = "{proxy_uri}"
no-proxy = ["{target_host}"]
"#
        ))
        .unwrap();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig")
        .arg("--index-url")
        .arg(&target_uri)
        .arg("--config-file")
        .arg(uv_toml.path())
        .env_remove(EnvVars::HTTP_PROXY)
        .env_remove(EnvVars::HTTPS_PROXY)
        .env_remove(EnvVars::ALL_PROXY)
        .env_remove(EnvVars::NO_PROXY), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    assert!(
        has_received_requests(&target_server).await,
        "Target should have received the request directly when in no-proxy list"
    );
    assert!(
        !has_received_requests(&proxy_server).await,
        "Proxy should NOT have received requests when target is in no-proxy list"
    );
}

/// Test that proxy URLs without a scheme in uv.toml default to http://.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn proxy_schemeless_url_in_uv_toml() {
    let context = uv_test::test_context!("3.12");

    let target_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&target_server)
        .await;

    let proxy_server = MockServer::start().await;
    mock_simple_api(&proxy_server).await;

    let target_uri = target_server.uri();
    let proxy_uri = proxy_server.uri();

    // Strip scheme to test schemeless URL handling
    let proxy_host = proxy_uri
        .strip_prefix("http://")
        .unwrap_or(proxy_uri.as_str());

    let context = context
        .with_filter((target_uri.clone(), "[TARGET]"))
        .with_filter((proxy_uri.clone(), "[PROXY]"))
        .with_filter((proxy_host, "[PROXY_HOST]"));

    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml
        .write_str(&format!(r#"http-proxy = "{proxy_host}""#))
        .unwrap();

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("iniconfig")
        .arg("--index-url")
        .arg(&target_uri)
        .arg("--config-file")
        .arg(uv_toml.path())
        .env_remove(EnvVars::HTTP_PROXY)
        .env_remove(EnvVars::HTTPS_PROXY)
        .env_remove(EnvVars::ALL_PROXY)
        .env_remove(EnvVars::NO_PROXY), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    ");

    assert!(
        has_received_requests(&proxy_server).await,
        "Proxy should have received the request even with schemeless URL"
    );
    assert!(
        !has_received_requests(&target_server).await,
        "Target should NOT have been called directly when proxy is configured"
    );
}

#[test]
fn connect_timeout_index() {
    let context = uv_test::test_context!("3.12");

    // Create a server that never responds, causing a timeout for our requests.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = listener.local_addr().unwrap().to_string();

    let start = Instant::now();
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--index-url")
        .arg(format!("https://{server}"))
        .env(EnvVars::UV_HTTP_CONNECT_TIMEOUT, "1")
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to fetch: https://[LOCALHOST]/tqdm/
      cause: error sending request for url (https://[LOCALHOST]/tqdm/)
      cause: client error (Connect)
      cause: operation timed out
    ");

    // Assumption: There's less than 2s overhead for this test and startup.
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "Test with 1s connect timeout took too long"
    );
}

#[test]
fn connect_timeout_stream() {
    let context = uv_test::test_context!("3.12");

    // Create a server that never responds, causing a timeout for our requests.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = listener.local_addr().unwrap().to_string();

    let start = Instant::now();
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("https://{server}/tqdm-0.1-py3-none-any.whl"))
        .env(EnvVars::UV_HTTP_CONNECT_TIMEOUT, "1")
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ https://[LOCALHOST]/tqdm-0.1-py3-none-any.whl`
      cause: Failed to fetch: https://[LOCALHOST]/tqdm-0.1-py3-none-any.whl
      cause: error sending request for url (https://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
      cause: client error (Connect)
      cause: operation timed out
    ");

    // Assumption: There's less than 2s overhead for this test and startup.
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "Test with 1s connect timeout took too long"
    );
}

#[tokio::test]
async fn retry_read_timeout_index() {
    let context = uv_test::test_context!("3.12").with_fast_http_retry();

    let (server, _guard) = streaming_server(time_out_response);

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("tqdm")
        .arg("--index-url")
        .arg(server), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Request failed after 1 retry in [TIME]
      cause: Failed to fetch: http://[LOCALHOST]/tqdm/
      cause: error decoding response body for url (http://[LOCALHOST]/tqdm/)
      cause: request or response body error
      cause: operation timed out
    ");
}

#[tokio::test]
async fn retry_read_timeout_python_downloads_json() {
    let context = uv_test::test_context!("3.12").with_fast_http_retry();

    let (server, _guard) = streaming_server(time_out_response);

    uv_snapshot!(context.filters(), context
        .python_list()
        .env_remove(EnvVars::UV_PYTHON_DOWNLOADS)
        .arg("--python-downloads-json-url")
        .arg(&server), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Error while fetching remote python downloads json from `http://[LOCALHOST]/`
      cause: Request failed after 1 retry in [TIME]
      cause: Failed to download `http://[LOCALHOST]/`
      cause: error decoding response body for url (http://[LOCALHOST]/)
      cause: request or response body error
      cause: operation timed out
    ");
}

/// A timed-out response can surface as an invalid tar file during extraction.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn source_archive_read_timeout() {
    let context = uv_test::test_context!("3.12").with_fast_http_retry();
    let (server, _guard) = streaming_server(time_out_response);

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("demo @ {server}/source.tar.gz"))
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download and build `demo @ http://[LOCALHOST]/source.tar.gz`
      cause: Failed to extract archive: demo @ http://[LOCALHOST]/source.tar.gz
      cause: Invalid tar file
      cause: at byte 0: failed to read tar data
      cause: failed to read tar data
      cause: error decoding response body
      cause: request or response body error
      cause: operation timed out
    ");
}

/// The server sends the full response, but the ZIP header is incomplete.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn truncated_source_zip() {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PK"))
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("demo @ {}/source.zip", server.uri()))
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `demo @ http://[LOCALHOST]/source.zip`
      cause: Failed to extract archive: demo @ http://[LOCALHOST]/source.zip
      cause: Invalid zip file structure
      cause: an upstream reader returned an error: unexpected end of file
      cause: unexpected end of file
    ");
}

/// A failed range request after a successful `HEAD` surfaces as a ZIP read error.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn wheel_metadata_range_server_error() {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .respond_with(
            ResponseTemplate::new(StatusCode::OK)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, "1000000"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::header_exists(RANGE))
        .respond_with(ResponseTemplate::new(StatusCode::INTERNAL_SERVER_ERROR))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("{}/tqdm-0.1-py3-none-any.whl", server.uri()))
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl`
      cause: Failed to unzip wheel: tqdm-0.1-py3-none-any.whl
      cause: an upstream reader returned an error: io error occurred: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
      cause: io error occurred: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
      cause: HTTP status server error (500 Internal Server Error) for url (http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
    ");
}

/// A missing wheel is a user error even when only the range request returns 404.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn wheel_metadata_range_not_found() {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .respond_with(
            ResponseTemplate::new(StatusCode::OK)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, "1000000"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::header_exists(RANGE))
        .respond_with(ResponseTemplate::new(StatusCode::NOT_FOUND))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .arg(format!("{}/tqdm-0.1-py3-none-any.whl", server.uri()))
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl`
      cause: Failed to unzip wheel: tqdm-0.1-py3-none-any.whl
      cause: an upstream reader returned an error: io error occurred: HTTP status client error (404 Not Found) for url (http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
      cause: io error occurred: HTTP status client error (404 Not Found) for url (http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
      cause: HTTP status client error (404 Not Found) for url (http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl)
    ");
}

/// The range reader prefetches the end of the wheel, which can include the entire file.
/// Reject an oversized wheel on HEAD, before requesting any ranges.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn oversized_wheel_metadata_range() {
    let context = uv_test::test_context!("3.12");
    let server = MockServer::start().await;
    let filename = "build_tag-1.0.0-1-py2.py3-none-any.whl";
    let index = format!(r#"<a href="/{filename}" data-size="100">{filename}</a>"#);
    Mock::given(method("GET"))
        .and(wiremock::matchers::path("/build-tag/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(index, "text/html"))
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, "932"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path(format!("/{filename}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("build-tag==1.0.0")
        .arg("--index-url").arg(server.uri()), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Content-Length mismatch for `http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`: expected 100 bytes, but the server advertised 932 bytes
    ");
}

/// A timeout while reading the metadata entry should trigger a retry and abort
/// resolution if it persists, even if uv could skip the index candidate.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn index_wheel_metadata_read_timeout() {
    let context = uv_test::test_context!("3.12").with_fast_http_retry();
    let filename = "build_tag-1.0.0-1-py2.py3-none-any.whl";
    let wheel =
        Bytes::from(context.read_bytes(context.workspace_root.join("test/links").join(filename)));
    // Stall after the ZIP header, while reading the contents of the metadata entry.
    let entry = b"build_tag-1.0.0.dist-info/METADATA";
    let start = wheel
        .windows(entry.len())
        .position(|bytes| bytes == entry)
        .expect("METADATA entry")
        + entry.len();
    let (server, _guard) = streaming_server(move |request| {
        if request.uri().path() == "/build-tag/" {
            let index = format!(r#"<a href="/{filename}">{filename}</a>"#);
            return hyper::Response::builder()
                .header(CONTENT_TYPE, "text/html")
                .body(http_body_util::Full::new(Bytes::from(index)).boxed());
        }
        hyper::Response::builder().body(delayed_body(wheel.slice(..start), Duration::from_mins(1)))
    });

    uv_snapshot!(context.filters(), context
        .pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("build-tag==1.0.0")
        .arg("--index-url")
        .arg(server), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Request failed after 1 retry in [TIME]
      cause: Failed to read metadata: http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl
      cause: Failed to read `build_tag-1.0.0.dist-info/METADATA` from wheel
      cause: Failed to download distribution due to network timeout. Try increasing UV_HTTP_TIMEOUT (current value: [TIME]).
    ");
}

/// Without a metadata sidecar or range support, the resolver streams the wheel to find METADATA.
/// Reject the extra byte even if the server stalls before uv can read the entry.
#[cfg(feature = "test-python")]
#[test]
fn oversized_wheel_metadata_stream() {
    let context = uv_test::test_context!("3.12");
    let filename = "build_tag-1.0.0-1-py2.py3-none-any.whl";
    let wheel =
        Bytes::from(context.read_bytes(context.workspace_root.join("test/links").join(filename)));
    let (server, _guard) = streaming_server(move |request| {
        if request.uri().path() == "/build-tag/" {
            let index = format!(r#"<a href="/{filename}" data-size="100">{filename}</a>"#);
            return hyper::Response::builder()
                .header(CONTENT_TYPE, "text/html")
                .body(http_body_util::Full::new(Bytes::from(index)).boxed());
        }
        hyper::Response::builder().body(delayed_body(wheel.slice(..101), Duration::from_mins(1)))
    });

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("build-tag==1.0.0")
        .arg("--index-url").arg(server)
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to read metadata: http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl
      cause: Size mismatch: expected 100 bytes, but downloaded more
    ");
}

/// METADATA fits in the first 512 bytes. The ZIP reader can buffer more than that
/// when the server sends the whole wheel at once.
#[cfg(all(feature = "test-python", feature = "test-universal"))]
#[tokio::test]
async fn wheel_metadata_stream_read_ahead() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let server = PackageServer::new(&"build-tag".parse()?).await;
    let filename = "build_tag-1.0.0-1-py2.py3-none-any.whl";
    let wheel = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    let hash = hex::encode(Sha256::digest(&wheel));
    server
        .serve_with(filename, &wheel, Some(&hash), json!({ "size": 512 }))
        .await;
    make_project(
        context.temp_dir.path(),
        "project",
        r#"dependencies = ["build-tag==1.0.0"]"#,
    )?;

    uv_snapshot!(context.filters(), context.lock().arg("--index-url").arg(server.index_url()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");
    Ok(())
}

#[tokio::test]
async fn retry_read_timeout_stream() {
    let context = uv_test::test_context!("3.12").with_fast_http_retry();

    let (server, _guard) = streaming_server(time_out_response);

    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("{server}/tqdm-0.1-py3-none-any.whl")), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl`
      cause: Request failed after 1 retry in [TIME]
      cause: Failed to read metadata: http://[LOCALHOST]/tqdm-0.1-py3-none-any.whl
      cause: Failed to read from zip file
      cause: an upstream reader returned an error: Failed to download distribution due to network timeout. Try increasing UV_HTTP_TIMEOUT (current value: [TIME]).
      cause: Failed to download distribution due to network timeout. Try increasing UV_HTTP_TIMEOUT (current value: [TIME]).
    ");
}

#[derive(Clone, Copy)]
enum RangeResponse {
    Supported,
    WeakEtag,
    Limited {
        known_length: bool,
    },
    Interrupted,
    LimitedThenInterrupted,
    Ignored,
    NotAdvertised,
    InvalidContentRange,
    ShortBody,
    #[cfg(feature = "test-python")]
    Oversized,
    Unsatisfiable,
    Forbidden,
}

#[derive(Default)]
struct DownloadRequests {
    full: AtomicUsize,
    resumed: AtomicUsize,
}

/// Serve metadata normally, then truncate full responses until streaming retries are exhausted.
/// Interrupt the first download-to-file response with a timeout.
/// Subsequent requests exercise the configured continuation or full-download fallback.
fn wheel_response(
    request: &hyper::Request<hyper::body::Incoming>,
    wheel: &Bytes,
    range_response: RangeResponse,
    retries: usize,
    requests: &DownloadRequests,
) -> Result<StreamingResponse, http::Error> {
    let etag = if let RangeResponse::WeakEtag = range_response {
        HeaderValue::from_static("W/\"wheel\"")
    } else {
        HeaderValue::from_static("\"wheel\"")
    };
    let streaming_attempts = 1 + retries;
    let resuming = requests.full.load(Ordering::Relaxed) > streaming_attempts;
    let size = wheel.len();
    let mut response = hyper::Response::builder();
    if request.method() == hyper::Method::HEAD {
        return response
            .header(CONTENT_LENGTH, size)
            .header(ACCEPT_RANGES, "bytes")
            .body(http_body_util::Empty::new().boxed());
    }
    if let Some(range) = request.headers().get(RANGE) {
        let (start, end) = range
            .to_str()
            .expect("ASCII range")
            .strip_prefix("bytes=")
            .expect("byte range")
            .split_once('-')
            .expect("range bounds");
        let suffix = start.is_empty();
        let start = if suffix {
            size.saturating_sub(end.parse().expect("suffix length"))
        } else {
            start.parse().expect("range start")
        };
        let mut end = if suffix || end.is_empty() {
            size - 1
        } else {
            end.parse().expect("range end")
        };
        let mut content_range_start = start;
        let mut complete_length = size.to_string();
        let mut body_end = None;
        if resuming {
            let resumed_request = requests.resumed.fetch_add(1, Ordering::Relaxed);
            if request.headers().get(IF_RANGE) != Some(&etag) {
                return response
                    .status(StatusCode::PRECONDITION_FAILED)
                    .body(http_body_util::Empty::new().boxed());
            }
            match range_response {
                RangeResponse::Supported
                | RangeResponse::WeakEtag
                | RangeResponse::NotAdvertised => {}
                RangeResponse::Ignored => {
                    return response
                        .header(CONTENT_LENGTH, size)
                        .body(http_body_util::Full::new(wheel.clone()).boxed());
                }
                RangeResponse::Limited { known_length } => {
                    end = end.min(start + size / 4 - 1);
                    if !known_length {
                        complete_length = "*".to_string();
                    }
                }
                RangeResponse::Interrupted | RangeResponse::LimitedThenInterrupted => {
                    if let RangeResponse::LimitedThenInterrupted = range_response
                        && resumed_request == 0
                    {
                        end = start + size / 8 - 1;
                    } else {
                        return response
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(CONTENT_RANGE, format!("bytes {start}-{end}/{size}"))
                            .header(CONTENT_LENGTH, end - start + 1)
                            .body(delayed_body(
                                wheel.slice(start..start + (end - start).div_ceil(2)),
                                Duration::from_mins(1),
                            ));
                    }
                }
                RangeResponse::InvalidContentRange => content_range_start = 0,
                RangeResponse::ShortBody => body_end = Some(end - 1),
                #[cfg(feature = "test-python")]
                RangeResponse::Oversized => {
                    let mut bytes = wheel.slice(start..).to_vec();
                    bytes.push(0);
                    return response
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(CONTENT_RANGE, format!("bytes {start}-{end}/{size}"))
                        .body(delayed_body(bytes.into(), Duration::from_mins(1)));
                }
                RangeResponse::Forbidden => {
                    let problem_json = r#"{"status": 403, "title": "Forbidden", "detail": "This file is blocked by policy."}"#;
                    return response
                        .status(StatusCode::FORBIDDEN)
                        .header(CONTENT_TYPE, "application/problem+json")
                        .header(CONTENT_LENGTH, problem_json.len())
                        .body(http_body_util::Full::new(Bytes::from(problem_json)).boxed());
                }
                RangeResponse::Unsatisfiable => {
                    assert_eq!(start, size);
                    return response
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(CONTENT_RANGE, format!("bytes */{size}"))
                        .body(http_body_util::Empty::new().boxed());
                }
            }
        }
        let bytes = wheel.slice(start..=body_end.unwrap_or(end));
        return response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                CONTENT_RANGE,
                format!("bytes {content_range_start}-{end}/{complete_length}"),
            )
            .header(CONTENT_LENGTH, bytes.len())
            .body(http_body_util::Full::new(bytes).boxed());
    }
    let full_get = requests.full.fetch_add(1, Ordering::Relaxed);
    if full_get < streaming_attempts {
        // Give Hyper time to flush the partial body before closing short of Content-Length.
        return response.header(CONTENT_LENGTH, size).body(delayed_body(
            wheel.slice(..size / 2),
            Duration::from_millis(50),
        ));
    }
    if full_get > streaming_attempts {
        return response
            .header(CONTENT_LENGTH, size)
            .body(http_body_util::Full::new(wheel.clone()).boxed());
    }
    response = response.header(ETAG, etag);
    if !matches!(range_response, RangeResponse::NotAdvertised) {
        response = response.header(ACCEPT_RANGES, "bytes");
    }
    if let RangeResponse::Unsatisfiable = range_response {
        // Send all wheel bytes, but stall before terminating the chunked response.
        return response.body(delayed_body(wheel.clone(), Duration::from_mins(1)));
    }
    response.header(CONTENT_LENGTH, size).body(delayed_body(
        wheel.slice(..size / 2),
        Duration::from_mins(1),
    ))
}

/// Keep the first module and METADATA outside the suffix containing the central directory.
/// archive-trait flushes buffered files before streaming members larger than 1 MiB,
/// so the server can wait for the first module before sending the rest of the padding.
#[cfg(feature = "test-python")]
fn large_wheel(requires_python: &str) -> Result<Bytes> {
    let padding = "x".repeat(2 * 1024 * 1024);
    let (_, wheel) = WheelBuilder::new(&"build-tag".parse()?, &"1.0.0".parse()?)
        .requires_python(Some(&requires_python.parse()?))
        .files(&[("build_tag/data", &padding)])
        .build();
    Ok(Bytes::from(wheel))
}

/// Withhold the rest of the hashed response until the worker extracts the first module.
/// A retry could see files left by a timed-out attempt, so callers check for a single full GET.
#[cfg(feature = "test-python")]
fn overlapping_body(
    wheel: Bytes,
    cache: std::path::PathBuf,
    prefix: usize,
) -> BoxBody<Bytes, Infallible> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let _ = tx.send(Ok(Frame::data(wheel.slice(..prefix)))).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if fs_err::read_dir(&cache).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    fs_err::read(entry.path().join("build_tag/__init__.py"))
                        .is_ok_and(|bytes| bytes == b"__version__ = \"1.0.0\"\n")
                })
            }) {
                let _ = tx.send(Ok(Frame::data(wheel.slice(prefix..)))).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    StreamBody::new(ReceiverStream::new(rx)).boxed()
}

#[cfg(feature = "test-python")]
#[test]
fn zip_codec_overlaps_download() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let size = wheel.len();
    let cache = context.cache_dir.path().to_owned();
    let downloads = Arc::new(AtomicUsize::new(0));
    let full_gets = downloads.clone();
    let (server, _guard) = streaming_server(move |request| {
        if request.headers().contains_key(RANGE) || request.method() == hyper::Method::HEAD {
            return wheel_response(
                &request,
                &wheel,
                RangeResponse::Supported,
                0,
                &DownloadRequests::default(),
            );
        }
        full_gets.fetch_add(1, Ordering::Relaxed);
        hyper::Response::builder()
            .header(CONTENT_LENGTH, size)
            .body(overlapping_body(wheel.clone(), cache.clone(), 64 * 1024))
    });
    write_wheel_lockfile(&context, &server, size as u64, &hash)?;
    uv_snapshot!(context.filters(), context.pip_sync().args(["--preview-features", "zip-codec,pylock", "pylock.toml"])
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + build-tag==1.0.0 (from http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
    ");
    assert_eq!(downloads.load(Ordering::Relaxed), 1);
    Ok(())
}

/// Discover the length from a suffix request on a chunked download and discard the
/// speculative extraction when the suffix disagrees with the hashed body.
#[cfg(feature = "test-python")]
#[test]
fn zip_codec_stale_range() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let stale = large_wheel(">=3.13")?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let cache = context.cache_dir.path().to_owned();
    let downloads = Arc::new(AtomicUsize::new(0));
    let full_gets = downloads.clone();
    let (server, _guard) = streaming_server(move |request| {
        if request.headers().contains_key(RANGE) {
            assert_eq!(request.headers()[RANGE], "bytes=-65557");
            return wheel_response(
                &request,
                &stale,
                RangeResponse::Supported,
                0,
                &DownloadRequests::default(),
            );
        }
        full_gets.fetch_add(1, Ordering::Relaxed);
        hyper::Response::builder().body(overlapping_body(wheel.clone(), cache.clone(), 384 * 1024))
    });
    write_wheel_lockfile(&context, &server, None, &hash)?;
    uv_snapshot!(context.filters(), context.pip_sync().args(["--preview-features", "zip-codec,pylock", "pylock.toml"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + build-tag==1.0.0 (from http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
    ");
    assert_snapshot!(context.read(context.site_packages().join("build_tag-1.0.0.dist-info/METADATA")), @"
    Metadata-Version: 2.3
    Name: build-tag
    Version: 1.0.0
    Requires-Python: >=3.12
    ");
    assert_eq!(downloads.load(Ordering::Relaxed), 1);
    Ok(())
}

/// The wheel download already holds the only permit. A speculative request must
/// neither bypass the limit nor wait for the download to release its permit.
#[cfg(feature = "test-python")]
#[test]
fn zip_codec_range_download_limit() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let size = wheel.len();
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let (server, _guard) = streaming_server(move |_| {
        requests.fetch_add(1, Ordering::Relaxed);
        hyper::Response::builder().body(delayed_body(wheel.clone(), Duration::from_millis(250)))
    });
    write_wheel_lockfile(&context, &server, size as u64, &hash)?;
    uv_snapshot!(context.filters(), context.pip_sync().args(["--preview-features", "zip-codec,pylock", "pylock.toml"])
        .env(EnvVars::UV_CONCURRENT_DOWNLOADS, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + build-tag==1.0.0 (from http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
    ");
    assert_eq!(count.load(Ordering::Relaxed), 1);
    Ok(())
}

/// Keep the download open long enough for an immediate middleware retry to be
/// observable. A failed speculative range should just use the full response.
#[cfg(feature = "test-python")]
#[test]
fn zip_codec_range_no_retry() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let size = wheel.len();
    let count = Arc::new(AtomicUsize::new(0));
    let ranges = count.clone();
    let (server, _guard) = streaming_server(move |request| {
        if request.headers().contains_key(RANGE) {
            ranges.fetch_add(1, Ordering::Relaxed);
            return hyper::Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(http_body_util::Empty::new().boxed());
        }
        hyper::Response::builder().body(delayed_body(wheel.clone(), Duration::from_secs(1)))
    });
    write_wheel_lockfile(&context, &server, size as u64, &hash)?;
    uv_snapshot!(context.filters(), context.pip_sync().args(["--preview-features", "zip-codec,pylock", "pylock.toml"])
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + build-tag==1.0.0 (from http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
    ");
    assert_eq!(count.load(Ordering::Relaxed), 1);
    Ok(())
}

#[cfg(feature = "test-python")]
#[test]
fn zip_codec_ignored_range() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let size = wheel.len();
    let (server, _guard) = streaming_server(move |_| {
        hyper::Response::builder()
            .header(CONTENT_LENGTH, size)
            .body(http_body_util::Full::new(wheel.clone()).boxed())
    });
    write_wheel_lockfile(&context, &server, size as u64, &hash)?;
    uv_snapshot!(context.filters(), context.pip_sync().args(["--preview-features", "zip-codec,pylock", "pylock.toml"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + build-tag==1.0.0 (from http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
    ");
    Ok(())
}

#[cfg(feature = "test-python")]
#[test]
fn zip_codec_metadata_ranges() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let (server, _guard) = streaming_server(move |request| {
        assert_eq!(request.method(), hyper::Method::GET);
        if requests.fetch_add(1, Ordering::Relaxed) == 0 {
            assert_eq!(request.headers()[RANGE], "bytes=-65557");
            assert!(!request.headers().contains_key(IF_RANGE));
        } else {
            assert_eq!(request.headers()[IF_RANGE], r#""current""#);
        }
        let mut response = wheel_response(
            &request,
            &wheel,
            RangeResponse::Supported,
            0,
            &DownloadRequests::default(),
        )?;
        response.headers_mut().insert(ETAG, r#""current""#.parse()?);
        assert!(
            hyper::body::Body::size_hint(response.body())
                .upper()
                .is_some_and(|size| size < 128 * 1024)
        );
        Ok(response)
    });
    context
        .temp_dir
        .child("requirements.in")
        .write_str(&format!(
            "build-tag @ {server}/build_tag-1.0.0-1-py2.py3-none-any.whl"
        ))?;
    uv_snapshot!(context.filters(), context.pip_compile().args(["--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    // One suffix and one remote METADATA record. The parsed result is complete
    // and reusable offline even though the server responded with partial content.
    assert_eq!(count.load(Ordering::Relaxed), 2);
    uv_snapshot!(context.filters(), context.pip_compile().args(["--offline", "--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    Ok(())
}

/// Only the artifact host knows this `ETag`. The range reader sends subsequent
/// requests to the original URL, so uv must restart there without the validator.
#[cfg(feature = "test-python")]
#[test]
fn zip_codec_metadata_redirected_suffix() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = large_wheel(">=3.12")?;
    let artifact = wheel.clone();
    let (target, _target_guard) = streaming_server(move |request| {
        assert_eq!(request.headers()[RANGE], "bytes=-65557");
        let mut response = wheel_response(
            &request,
            &artifact,
            RangeResponse::Supported,
            0,
            &DownloadRequests::default(),
        )?;
        response.headers_mut().insert(ETAG, r#""private""#.parse()?);
        Ok(response)
    });
    let (source, _source_guard) = streaming_server(move |request| {
        assert!(!request.headers().contains_key(IF_RANGE));
        if request
            .headers()
            .get(RANGE)
            .is_some_and(|range| range == "bytes=-65557")
        {
            return hyper::Response::builder()
                .status(StatusCode::FOUND)
                .header(http::header::LOCATION, &target)
                .body(http_body_util::Empty::new().boxed());
        }
        wheel_response(
            &request,
            &wheel,
            RangeResponse::Supported,
            0,
            &DownloadRequests::default(),
        )
    });
    context
        .temp_dir
        .child("requirements.in")
        .write_str(&format!(
            "build-tag @ {source}/build_tag-1.0.0-1-py2.py3-none-any.whl"
        ))?;
    uv_snapshot!(context.filters(), context.pip_compile().args(["--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    Ok(())
}

/// A failed `If-Range` returns the new wheel in full. Discard the old ZIP
/// directory and start over instead of combining bytes from different wheels.
#[cfg(feature = "test-python")]
#[test]
fn zip_codec_metadata_changed_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let old = large_wheel(">=3.13")?;
    let current = large_wheel(">=3.12")?;
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let (server, _guard) = streaming_server(move |request| {
        let attempt = requests.fetch_add(1, Ordering::Relaxed);
        if attempt == 0 {
            assert_eq!(request.headers()[RANGE], "bytes=-65557");
        } else if attempt == 1 {
            assert_eq!(request.headers()[IF_RANGE], r#""old""#);
            return hyper::Response::builder()
                .header(ETAG, r#""current""#)
                .body(http_body_util::Full::new(current.clone()).boxed());
        } else if attempt == 2 {
            assert_eq!(request.method(), hyper::Method::HEAD);
        }
        assert!(!request.headers().contains_key(IF_RANGE));
        let mut response = wheel_response(
            &request,
            if attempt == 0 { &old } else { &current },
            RangeResponse::Supported,
            0,
            &DownloadRequests::default(),
        )?;
        if attempt == 0 {
            response.headers_mut().insert(ETAG, r#""old""#.parse()?);
        }
        Ok(response)
    });
    context
        .temp_dir
        .child("requirements.in")
        .write_str(&format!(
            "build-tag @ {server}/build_tag-1.0.0-1-py2.py3-none-any.whl"
        ))?;
    uv_snapshot!(context.filters(), context.pip_compile().args(["--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    assert!(count.load(Ordering::Relaxed) > 3);
    Ok(())
}

/// Revalidate metadata from a 206 with the wheel's `ETag`. A 304 makes the parsed
/// metadata fresh again, so the third resolution needs no HTTP requests.
#[cfg(feature = "test-python")]
#[tokio::test]
async fn zip_codec_metadata_revalidation() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let filename = "build_tag-1.0.0-1-py2.py3-none-any.whl";
    let wheel = context.read_bytes(context.workspace_root.join("test/links").join(filename));
    let size = wheel.len();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header("range", "bytes=-65557"))
        .respond_with(
            ResponseTemplate::new(StatusCode::PARTIAL_CONTENT)
                .insert_header("content-range", format!("bytes 0-{}/{size}", size - 1))
                .insert_header("etag", r#""wheel""#)
                .insert_header("cache-control", "no-cache")
                .set_body_bytes(wheel),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(header("range", "bytes=-65557"))
        .and(header("if-none-match", r#""wheel""#))
        .respond_with(
            ResponseTemplate::new(StatusCode::NOT_MODIFIED)
                .insert_header("etag", r#""wheel""#)
                .insert_header("cache-control", "max-age=3600"),
        )
        .expect(1)
        .mount(&server)
        .await;
    context
        .temp_dir
        .child("requirements.in")
        .write_str(&format!("build-tag @ {}/{filename}", server.uri()))?;

    uv_snapshot!(context.filters(), context.pip_compile().args(["--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    uv_snapshot!(context.filters(), context.pip_compile().args(["--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    uv_snapshot!(context.filters(), context.pip_compile().args(["--preview-features", "zip-codec", "--no-header", "--no-annotate", "requirements.in"]), @"
    exit_code: 0 (success)
    ----- stdout -----
    build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl

    ----- stderr -----
    Resolved 1 package in [TIME]
    ");
    Ok(())
}

fn wheel_server(
    context: &TestContext,
    range_response: RangeResponse,
    retries: usize,
) -> (String, impl Drop, Arc<DownloadRequests>, String) {
    let fixtures = context.workspace_root.join("test/links");
    let wheel =
        Bytes::from(context.read_bytes(fixtures.join("build_tag-1.0.0-1-py2.py3-none-any.whl")));
    let hash = hex::encode(Sha256::digest(&wheel));
    let requests = Arc::new(DownloadRequests::default());
    let server_requests = requests.clone();
    let (server, guard) = streaming_server(move |request| {
        wheel_response(&request, &wheel, range_response, retries, &server_requests)
    });
    (server, guard, requests, hash)
}

fn assert_wheel_download(
    range_response: RangeResponse,
    retries: usize,
    full_requests: usize,
    resumed_requests: usize,
) -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, hash) = wheel_server(&context, range_response, retries);
    write_wheel_lockfile(&context, &server, 932, &hash)?;
    allow_duplicates! {
        uv_snapshot!(context.filters(), context
            .pip_sync()
            .arg("--preview")
            .arg("pylock.toml")
            .env(EnvVars::UV_HTTP_RETRIES, retries.to_string())
            .env(EnvVars::UV_HTTP_TIMEOUT, "1")
            .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
            .env(EnvVars::RUST_LOG, "warn"), @"
        exit_code: 0 (success)
        ----- stderr -----
        WARN Streaming failed for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`; downloading wheel to disk (I/O operation failed during extraction)
        Prepared 1 package in [TIME]
        Installed 1 package in [TIME]
         + build-tag==1.0.0 (from http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
        ");
    }
    assert_eq!(requests.full.load(Ordering::Relaxed), full_requests);
    assert_eq!(requests.resumed.load(Ordering::Relaxed), resumed_requests);

    let site_packages = context.site_packages();
    assert_eq!(
        context.read(site_packages.join("build_tag/__init__.py")),
        indoc! {r#"
            def main():
                print("1")
        "#},
    );
    let metadata = context.read(site_packages.join("build_tag-1.0.0.dist-info/METADATA"));
    let wheel = context.read(site_packages.join("build_tag-1.0.0.dist-info/WHEEL"));
    allow_duplicates! {
        assert_snapshot!(metadata, @"
        Metadata-Version: 2.3
        Name: build-tag
        Version: 1.0.0
        ");
        assert_snapshot!(wheel, @"
        Wheel-Version: 1.0
        Generator: hatchling 1.26.3
        Root-Is-Purelib: true
        Tag: py2-none-any
        Tag: py3-none-any
        ");
    }
    Ok(())
}

fn assert_wheel_download_timeout(
    range_response: RangeResponse,
    retries: usize,
    full_requests: usize,
    resumed_requests: usize,
) {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, _) = wheel_server(&context, range_response, retries);

    let wheel_url = format!("{server}/build_tag-1.0.0-1-py2.py3-none-any.whl");
    allow_duplicates! {
        uv_snapshot!(context.filters(), context
            .pip_install()
            .arg(format!("build-tag @ {wheel_url}"))
            .env(EnvVars::UV_HTTP_RETRIES, retries.to_string())
            .env(EnvVars::UV_HTTP_TIMEOUT, "1")
            .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
            .env(EnvVars::RUST_LOG, "warn"), @"
        exit_code: 2 (failure)
        ----- stderr -----
        Resolved 1 package in [TIME]
        WARN Streaming failed for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`; downloading wheel to disk (I/O operation failed during extraction)
        error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
          cause: Failed to write to the distribution cache
          cause: Failed to download distribution due to network timeout. Try increasing UV_HTTP_TIMEOUT (current value: [TIME]).
        ");
    }
    assert_eq!(requests.full.load(Ordering::Relaxed), full_requests);
    assert_eq!(requests.resumed.load(Ordering::Relaxed), resumed_requests);
}

fn write_wheel_lockfile(
    context: &TestContext,
    server: &str,
    size: impl Into<Option<u64>>,
    hash: &str,
) -> Result<()> {
    let size = size
        .into()
        .map(|size| format!("size = {size}, "))
        .unwrap_or_default();
    context.temp_dir.child("pylock.toml").write_str(&formatdoc! {
        r#"
        lock-version = "1.0"
        created-by = "uv"

        [[packages]]
        name = "build-tag"
        version = "1.0.0"
        archive = {{ url = "{server}/build_tag-1.0.0-1-py2.py3-none-any.whl", {size}hashes = {{ sha256 = "{hash}" }} }}
        "#,
    })?;
    Ok(())
}

/// Metadata errors from HTTP range requests must redact URL passwords and `sig` query values.
#[cfg(feature = "test-python")]
#[test]
fn remote_wheel_metadata_error_redacts_url() {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, _, _) = wheel_server(&context, RangeResponse::Supported, 0);
    let server = server.replacen("http://", "http://user:password@", 1);

    // The served wheel contains `build_tag` metadata, which does not match the requested name.
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg("--no-index")
        .arg(format!("tqdm @ {server}/tqdm-1.0.0-py3-none-any.whl?sig=signature&keep=value")), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `tqdm @ http://user:****@[LOCALHOST]/tqdm-1.0.0-py3-none-any.whl?sig=****&keep=value`
      cause: Failed to read metadata: http://user:****@[LOCALHOST]/tqdm-1.0.0-py3-none-any.whl?sig=****&keep=value
      cause: The .dist-info directory `build_tag-1.0.0` does not start with the normalized package name: tqdm
    ");
}

/// The locked hash covers a complete wheel. The server appends a byte and stalls,
/// so uv must check for trailing data without waiting for EOF.
#[cfg(feature = "test-python")]
#[test]
fn oversized_streaming_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let mut wheel = context.read_bytes(
        context
            .workspace_root
            .join("test/links/build_tag-1.0.0-1-py2.py3-none-any.whl"),
    );
    let hash = hex::encode(Sha256::digest(&wheel));
    wheel.push(0);
    let wheel = Bytes::from(wheel);
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let (server, _guard) = streaming_server(move |_| {
        server_requests.fetch_add(1, Ordering::Relaxed);
        hyper::Response::builder().body(delayed_body(wheel.clone(), Duration::from_mins(1)))
    });
    write_wheel_lockfile(&context, &server, 932, &hash)?;

    uv_snapshot!(context.filters(), context.pip_sync()
        .args(["--preview", "pylock.toml"])
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
        .env(EnvVars::RUST_LOG, "warn"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
      cause: Size mismatch: expected 932 bytes, but downloaded more
    ");
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    Ok(())
}

/// Hitting the download limit in the middle of a gzip stream should report the size mismatch.
#[cfg(feature = "test-python")]
#[test]
fn oversized_streaming_sdist() {
    let context = uv_test::test_context!("3.12");
    let filename = "tqdm-999.0.0.tar.gz";
    let sdist =
        Bytes::from(context.read_bytes(context.workspace_root.join("test/links").join(filename)));
    let (server, _guard) = streaming_server(move |request| {
        if request.uri().path() == "/tqdm/" {
            let index = format!(r#"<a href="/{filename}" data-size="100">{filename}</a>"#);
            return hyper::Response::builder()
                .header(CONTENT_TYPE, "text/html")
                .body(http_body_util::Full::new(Bytes::from(index)).boxed());
        }
        hyper::Response::builder().body(delayed_body(sdist.slice(..101), Duration::from_mins(1)))
    });

    uv_snapshot!(context.filters(), context.pip_install()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .arg("tqdm==999.0.0")
        .arg("--index-url").arg(server)
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download and build `tqdm==999.0.0`
      cause: Size mismatch: expected 100 bytes, but downloaded more
    ");
}

/// A hashless wheel is downloaded during export even when no installation is requested.
#[cfg(all(feature = "test-python", feature = "test-universal"))]
#[test]
fn oversized_wheel_during_pylock_export() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (server, _guard) = streaming_server(|_| {
        hyper::Response::builder().body(delayed_body(
            Bytes::from_static(b"ab"),
            Duration::from_mins(1),
        ))
    });
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["example"]
    "#})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 5
        requires-python = ">=3.12"

        [[package]]
        name = "example"
        version = "1.0.0"
        source = {{ registry = "{server}/simple" }}
        wheels = [{{ url = "{server}/example-1.0.0-py3-none-any.whl", size = 1 }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "example" }}]
    "#})?;

    uv_snapshot!(context.filters(), context.export()
        .args(["--frozen", "--format", "pylock.toml"])
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_HTTP_RETRIES, "0"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to download `http://[LOCALHOST]/example-1.0.0-py3-none-any.whl` to compute missing hashes
      cause: Size mismatch: expected 1 byte, but downloaded more
    ");
    Ok(())
}

#[test]
fn direct_url_content_length_mismatch() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, hash) = wheel_server(&context, RangeResponse::NotAdvertised, 1);
    // The server sends half the wheel before disconnecting. Keep the limit above
    // that so uv reaches the Content-Length check on the disk fallback.
    write_wheel_lockfile(&context, &server, 900, &hash)?;

    uv_snapshot!(context.filters(), context
        .pip_sync()
        .arg("--preview")
        .arg("pylock.toml")
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
        .env(EnvVars::RUST_LOG, "warn"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    WARN Streaming failed for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`; downloading wheel to disk (I/O operation failed during extraction)
    error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
      cause: Content-Length mismatch for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`: expected 900 bytes, but the server advertised 932 bytes
    ");
    // The first fallback response fails on its headers without consuming a full-download retry.
    assert_eq!(requests.full.load(Ordering::Relaxed), 3);
    Ok(())
}

#[test]
fn direct_url_range_resume() -> Result<()> {
    assert_wheel_download(RangeResponse::Supported, 1, 3, 1)
}

/// The resumed response is smaller than the full wheel but exceeds the remaining
/// size by one byte. The server stalls so waiting for EOF would time out.
#[cfg(feature = "test-python")]
#[test]
fn oversized_resumed_wheel() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, hash) = wheel_server(&context, RangeResponse::Oversized, 1);
    write_wheel_lockfile(&context, &server, 932, &hash)?;

    uv_snapshot!(context.filters(), context.pip_sync()
        .args(["--preview", "pylock.toml"])
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
      cause: Size mismatch: expected 932 bytes, but downloaded more
    ");
    assert_eq!(requests.full.load(Ordering::Relaxed), 3);
    assert_eq!(requests.resumed.load(Ordering::Relaxed), 1);
    Ok(())
}

/// A weak `ETag` allows the wheel bytes to change, so retry the entire download after a timeout.
#[test]
fn direct_url_weak_etag_retries_in_full() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, hash) = wheel_server(&context, RangeResponse::WeakEtag, 1);
    write_wheel_lockfile(&context, &server, 932, &hash)?;

    context
        .pip_sync()
        .args(["--preview", "pylock.toml"])
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
        .assert()
        .success();
    // Two streaming attempts, one timed-out download to disk, then a full retry.
    assert_eq!(requests.full.load(Ordering::Relaxed), 4);
    assert_eq!(requests.resumed.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn direct_url_partial_range_resume() -> Result<()> {
    assert_wheel_download(RangeResponse::Limited { known_length: true }, 1, 3, 2)
}

#[test]
fn direct_url_partial_range_resume_unknown_length() -> Result<()> {
    assert_wheel_download(
        RangeResponse::Limited {
            known_length: false,
        },
        1,
        3,
        2,
    )
}

#[test]
fn direct_url_ignored_range_resume() -> Result<()> {
    assert_wheel_download(RangeResponse::Ignored, 1, 3, 1)
}

#[test]
fn direct_url_no_range_resume() -> Result<()> {
    assert_wheel_download(RangeResponse::NotAdvertised, 1, 4, 0)
}

#[test]
fn direct_url_unsatisfiable_range_retries_in_full() -> Result<()> {
    assert_wheel_download(RangeResponse::Unsatisfiable, 2, 5, 1)
}

#[test]
fn direct_url_unsatisfiable_range_does_not_bypass_retry() {
    assert_wheel_download_timeout(RangeResponse::Unsatisfiable, 1, 3, 1);
}

/// An invalid continuation response does not bypass regular retry handling.
#[test]
fn direct_url_invalid_range_does_not_bypass_retry() {
    let context = uv_test::test_context!("3.12");

    let (server, _guard, requests, _) =
        wheel_server(&context, RangeResponse::InvalidContentRange, 1);

    let wheel_url = format!("{server}/build_tag-1.0.0-1-py2.py3-none-any.whl");
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("build-tag @ {wheel_url}"))
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
        .env(EnvVars::RUST_LOG, "warn"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    WARN Streaming failed for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`; downloading wheel to disk (I/O operation failed during extraction)
    WARN Invalid range request response from server that declares HTTP range request support, abandoning resumed download: http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl
    error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
      cause: Failed to write to the distribution cache
      cause: Failed to download distribution due to network timeout. Try increasing UV_HTTP_TIMEOUT (current value: [TIME]).
    ");
    assert_eq!(requests.full.load(Ordering::Relaxed), 3);
    assert_eq!(requests.resumed.load(Ordering::Relaxed), 1);
}

/// A complete HTTP body with the wrong range length fails without retrying the full download.
#[test]
fn direct_url_range_size_mismatch() {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, _) = wheel_server(&context, RangeResponse::ShortBody, 1);

    let wheel_url = format!("{server}/build_tag-1.0.0-1-py2.py3-none-any.whl");
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("build-tag @ {wheel_url}"))
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
        .env(EnvVars::RUST_LOG, "warn"), @"
    exit_code: 1 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    WARN Streaming failed for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`; downloading wheel to disk (I/O operation failed during extraction)
    error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
      cause: Range response size mismatch for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`: expected 466 bytes from Content-Range, but received 465 bytes
    ");
    // Two streaming attempts precede the download fallback; the range mismatch ends the attempt.
    assert_eq!(requests.full.load(Ordering::Relaxed), 3);
}

/// A failed resumed download shows the RFC 9457 Problem Details from the range response.
#[test]
fn direct_url_range_resume_problem_details() {
    let context = uv_test::test_context!("3.12");
    let (server, _guard, requests, _) = wheel_server(&context, RangeResponse::Forbidden, 1);

    let wheel_url = format!("{server}/build_tag-1.0.0-1-py2.py3-none-any.whl");
    uv_snapshot!(context.filters(), context
        .pip_install()
        .arg(format!("build-tag @ {wheel_url}"))
        .env(EnvVars::UV_HTTP_RETRIES, "1")
        .env(EnvVars::UV_HTTP_TIMEOUT, "1")
        .env(EnvVars::UV_INTERNAL__TEST_NO_HTTP_RETRY_DELAY, "true")
        .env(EnvVars::RUST_LOG, "warn"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    Resolved 1 package in [TIME]
    WARN Streaming failed for `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`; downloading wheel to disk (I/O operation failed during extraction)
    error: Failed to download `build-tag @ http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl`
      cause: Failed to fetch: http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl
      cause: Server message: Forbidden, This file is blocked by policy.
      cause: HTTP status client error (403 Forbidden) for url (http://[LOCALHOST]/build_tag-1.0.0-1-py2.py3-none-any.whl)
    ");
    assert_eq!(requests.full.load(Ordering::Relaxed), 3);
    assert_eq!(requests.resumed.load(Ordering::Relaxed), 1);
}

#[test]
fn direct_url_range_resume_disabled() {
    assert_wheel_download_timeout(RangeResponse::Supported, 0, 2, 0);
}

#[test]
fn direct_url_range_resume_retry_limit() {
    assert_wheel_download_timeout(RangeResponse::Interrupted, 2, 4, 2);
}

#[test]
fn direct_url_range_resume_success_does_not_reset_retries() {
    assert_wheel_download_timeout(RangeResponse::LimitedThenInterrupted, 1, 3, 2);
}
