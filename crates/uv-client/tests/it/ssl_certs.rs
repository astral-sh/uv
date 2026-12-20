use std::assert_matches;
#[cfg(target_os = "linux")]
use std::error::Error as _;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::Result;
use indoc::{formatdoc, indoc};
use rcgen::CustomExtension;
use temp_env::async_with_vars;
use tempfile::{NamedTempFile, TempDir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use uv_cache::Cache;
use uv_client::{
    BaseClientBuilder, Certificates, RedirectPolicy, RegistryClientBuilder, TlsCaStores,
};
#[cfg(target_os = "linux")]
use uv_client::{Connectivity, NoSystemCertificates};
use uv_distribution_types::IndexUrl;
use uv_errors::{ErrorOptions, Hinted, write_error_chain_with_options};
use uv_redacted::SafeUrl;
use uv_static::EnvVars;

use crate::http_util::{
    SelfSigned, generate_expired_self_signed_certs_with_ca, generate_self_signed_certs_with_ca,
    generate_self_signed_certs_with_ca_custom_extensions, start_https_mtls_user_agent_server,
    start_https_redirect_server, start_https_user_agent_server, test_cert_dir,
};

/// A self-signed CA together with a server certificate and a client certificate
/// it has issued.  Every [`TestCertificate`] is an independent trust domain.
struct TestCertificate {
    _temp_dir: TempDir,
    /// The CA certificate (root of trust).
    ca: SelfSigned,
    /// A server certificate signed by [`ca`](Self::ca).
    server: SelfSigned,
    /// Path to the CA public cert PEM — the file you put in `SSL_CERT_FILE` to
    /// trust this certificate family.
    trust_path: PathBuf,
    /// Path to the combined client cert + key PEM — the file you put in
    /// `SSL_CLIENT_CERT` for mTLS.
    client_cert_path: PathBuf,
}

impl TestCertificate {
    /// Generate a fresh CA, server cert, and client cert, persisting the
    /// relevant PEM files to a temporary directory.
    fn new() -> Result<Self> {
        let (ca, server, client) = generate_self_signed_certs_with_ca()?;
        Self::persist(ca, server, &client)
    }

    /// Generate a fresh certificate set whose server certificate is expired.
    fn new_expired() -> Result<Self> {
        let (ca, server, client) = generate_expired_self_signed_certs_with_ca()?;
        Self::persist(ca, server, &client)
    }

    /// Generate a fresh certificate set whose CA contains a duplicate
    /// `basicConstraints` extension, which webpki rejects as an invalid trust
    /// anchor.
    fn new_with_duplicate_basic_constraints_ca_extension() -> Result<Self> {
        let duplicate_basic_constraints =
            CustomExtension::from_oid_content(&[2, 5, 29, 19], vec![0x30, 0x00]);

        let (ca, server, client) = generate_self_signed_certs_with_ca_custom_extensions(vec![
            duplicate_basic_constraints,
        ])?;
        Self::persist(ca, server, &client)
    }

    fn persist(ca: SelfSigned, server: SelfSigned, client: &SelfSigned) -> Result<Self> {
        let cert_dir = test_cert_dir();
        fs_err::create_dir_all(&cert_dir)?;
        let temp_dir = TempDir::new_in(cert_dir)?;

        let trust_path = temp_dir.path().join("ca.pem");
        fs_err::write(&trust_path, ca.public.pem())?;

        let client_cert_path = temp_dir.path().join("client.pem");
        fs_err::write(
            &client_cert_path,
            formatdoc! {"
                {}
                {}
            ",
                client.public.pem(),
                client.private.serialize_pem()
            },
        )?;

        Ok(Self {
            _temp_dir: temp_dir,
            ca,
            server,
            trust_path,
            client_cert_path,
        })
    }

    /// Write a CA + server PEM bundle to a [`NamedTempFile`].
    fn write_bundle_pem(&self) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        write!(
            file,
            indoc! {"
                {}
                {}
            "},
            self.ca.public.pem(),
            self.server.public.pem()
        )
        .unwrap();
        file
    }

    /// Write the CA public PEM into a fresh temporary directory, returning it.
    fn ca_pem_dir(&self) -> TempDir {
        self.ca_pem_dir_as("ca.pem")
    }

    /// Write the CA public PEM with a custom filename into a fresh temporary
    /// directory, returning it.
    fn ca_pem_dir_as(&self, filename: &str) -> TempDir {
        let dir = TempDir::new().unwrap();
        fs_err::write(dir.path().join(filename), self.ca.public.pem()).unwrap();
        dir
    }

    /// Write a CA + server PEM bundle into a fresh temporary directory,
    /// returning it.
    fn bundle_pem_dir(&self) -> TempDir {
        let dir = TempDir::new().unwrap();
        fs_err::write(
            dir.path().join("bundle.pem"),
            formatdoc! {"
                {}
                {}
            ",
                self.ca.public.pem(),
                self.server.public.pem()
            },
        )
        .unwrap();
        dir
    }
}

/// Client-side configuration builder.  Collects environment variable overrides
/// and provides terminal assertion methods that start a server, send a request,
/// and verify the outcome.
struct TestClient {
    overrides: Vec<(&'static str, String)>,
    system_certs: bool,
    custom_client: bool,
    cert: Option<PathBuf>,
}

/// Create a [`TestClient`] with no environment overrides.
fn client() -> TestClient {
    TestClient {
        overrides: Vec::new(),
        system_certs: false,
        custom_client: false,
        cert: None,
    }
}

impl TestClient {
    /// Set the explicit certificate file used to construct [`Certificates`].
    fn cert(mut self, path: &Path) -> Self {
        self.cert = Some(path.to_path_buf());
        self
    }

    /// Enable or disable system certificate loading.
    fn system_certs(mut self, enabled: bool) -> Self {
        self.system_certs = enabled;
        self
    }

    /// Use an externally constructed HTTP client.
    fn custom_client(mut self) -> Self {
        self.custom_client = true;
        self
    }

    /// Set `SSL_CERT_FILE` to `path`.
    fn ssl_cert_file(self, path: &Path) -> Self {
        self.with_env(EnvVars::SSL_CERT_FILE, path.to_str().unwrap())
    }

    /// Set `SSL_CERT_DIR` to a single directory.
    fn ssl_cert_dir(self, path: &Path) -> Self {
        self.with_env(EnvVars::SSL_CERT_DIR, path.to_str().unwrap())
    }

    /// Set `SSL_CERT_DIR` to multiple directories joined with the
    /// platform-specific path separator.
    fn ssl_cert_dirs(self, paths: &[&Path]) -> Self {
        let joined = std::env::join_paths(paths).unwrap();
        self.with_env(EnvVars::SSL_CERT_DIR, joined.to_str().unwrap())
    }

    /// Set `SSL_CLIENT_CERT` to `path`.
    fn ssl_client_cert(self, path: &Path) -> Self {
        self.with_env(EnvVars::SSL_CLIENT_CERT, path.to_str().unwrap())
    }

    /// Set an arbitrary environment variable.
    fn with_env(mut self, key: &'static str, value: &str) -> Self {
        self.overrides.push((key, value.to_string()));
        self
    }

    /// Assert that an HTTPS connection to `cert`'s server succeeds.
    async fn expect_https_connect_succeeds(&self, cert: &TestCertificate) {
        self.run_https(cert, |response, server_task| async move {
            assert!(
                response.is_ok(),
                "expected successful response, got: {:?}",
                response.err()
            );
            server_task.await.unwrap().unwrap();
        })
        .await;
    }

    /// Assert that an HTTPS connection to `cert`'s server fails with a TLS
    /// error on the client side.
    async fn expect_https_connect_fails(&self, cert: &TestCertificate) {
        self.run_https(cert, |response, server_task| async move {
            assert_fatal_reqwest_error(&response);
            // Server may or may not have errored — just ensure no panic.
            let _ = server_task.await;
        })
        .await;
    }

    /// Assert whether a client TLS failure suggests enabling system certificate roots.
    async fn expect_index_fetch_system_certs_hint(
        &self,
        cert: &TestCertificate,
        expected_hint: bool,
    ) {
        let vars = self.ssl_vars();
        let system_certs = self.system_certs;
        let custom_client = self.custom_client;
        async_with_vars(vars, async {
            let (server_task, addr) = start_https_user_agent_server(&cert.server).await.unwrap();
            let cache = Cache::temp().unwrap().init().await.unwrap();
            let base = BaseClientBuilder::default()
                .retries(0)
                .no_retry_delay(true)
                .with_tls_ca_stores(TlsCaStores::from_system_certs(system_certs));
            let base = if let Some(certificates) = Certificates::from_env() {
                base.custom_certificates(certificates)
            } else {
                base
            };
            let client = RegistryClientBuilder::new(base, cache);
            let client = if custom_client {
                client.with_reqwest_client(reqwest::Client::new())
            } else {
                client
            };
            let client = client.build().unwrap();
            let index = IndexUrl::from_str(&format!("https://{addr}/simple")).unwrap();
            let error = client
                .fetch_simple_index(&index)
                .await
                .expect_err("self-signed certificate should fail");
            let mut rendered = String::new();
            write_error_chain_with_options(
                &error,
                &error.hints(),
                ErrorOptions::default().with_stream(&mut rendered),
            )
            .unwrap();
            assert_eq!(
                rendered.contains("--tls-ca-store system"),
                expected_hint,
                "unexpected system certificate hint in {rendered:?} for {error:?}"
            );
            let _ = server_task.await;
        })
        .await;
    }

    /// Assert that an mTLS connection to `cert`'s server succeeds.
    async fn expect_mtls_connect_succeeds(&self, cert: &TestCertificate) {
        self.run_mtls(cert, |response, server_task| async move {
            assert!(
                response.is_ok(),
                "expected successful response, got: {:?}",
                response.err()
            );
            server_task.await.unwrap().unwrap();
        })
        .await;
    }

    /// Assert that an mTLS connection to `cert`'s server fails and the server
    /// reports a specific TLS error.
    async fn expect_mtls_connect_fails_with_server_tls_error<F>(
        &self,
        cert: &TestCertificate,
        assert_tls_error: F,
    ) where
        F: FnOnce(&rustls::Error),
    {
        self.run_mtls(cert, |response, server_task| async move {
            assert!(
                response.is_err(),
                "expected request error, got: {response:?}"
            );

            let server_res = server_task.await.expect("server task panicked");
            let Err(anyhow_err) = server_res else {
                panic!("expected server error, got Ok");
            };
            let Some(io_err) = anyhow_err.downcast_ref::<std::io::Error>() else {
                panic!("expected io::Error, got: {anyhow_err}");
            };
            let Some(wrapped_err) = io_err.get_ref() else {
                panic!("expected wrapped error in io::Error, got: {io_err}");
            };
            let Some(tls_err) = wrapped_err.downcast_ref::<rustls::Error>() else {
                panic!("expected rustls::Error, got: {wrapped_err}");
            };
            assert_tls_error(tls_err);
        })
        .await;
    }

    /// Assert that an mTLS connection to `cert`'s server fails because no
    /// valid client certificate was presented.
    async fn expect_mtls_connect_fails(&self, cert: &TestCertificate) {
        self.expect_mtls_connect_fails_with_server_tls_error(cert, |server_tls_err| {
            assert_matches!(
                server_tls_err,
                rustls::Error::NoCertificatesPresented,
                "expected NoCertificatesPresented, got: {server_tls_err}"
            );
        })
        .await;
    }

    /// Build the full environment variable list: clear all SSL-related
    /// variables, then apply the accumulated overrides.
    fn ssl_vars(&self) -> Vec<(&'static str, Option<&str>)> {
        let mut vars: Vec<(&'static str, Option<&str>)> = vec![
            (EnvVars::UV_SYSTEM_CERTS, None),
            (EnvVars::UV_TLS_CA_STORE, None),
            (EnvVars::SSL_CERT_FILE, None),
            (EnvVars::SSL_CERT_DIR, None),
            (EnvVars::SSL_CLIENT_CERT, None),
        ];
        vars.extend(self.overrides.iter().map(|(k, v)| (*k, Some(v.as_str()))));
        vars
    }

    /// Assert that an HTTPS connection to a public host succeeds.
    #[cfg(feature = "test-pypi")]
    async fn expect_https_connect_succeeds_for_host(&self, host: &str) {
        let url = SafeUrl::from_str(&format!("https://{host}/")).unwrap();
        let vars = self.ssl_vars();
        let system_certs = self.system_certs;
        async_with_vars(vars, async {
            let response = send_request_to(&url, system_certs).await;
            assert!(
                response.is_ok(),
                "expected successful response to {host}, got: {:?}",
                response.err()
            );
        })
        .await;
    }

    /// Assert that an HTTPS connection to a public host fails with a TLS
    /// error on the client side.
    #[cfg(feature = "test-pypi")]
    async fn expect_https_connect_fails_for_host(&self, host: &str) {
        let url = SafeUrl::from_str(&format!("https://{host}/")).unwrap();
        let vars = self.ssl_vars();
        let system_certs = self.system_certs;
        async_with_vars(vars, async {
            let response = send_request_to(&url, system_certs).await;
            assert_fatal_reqwest_error(&response);
        })
        .await;
    }

    /// Start an HTTPS server, send a request inside `async_with_vars`, and
    /// hand the response + server task to `check`.
    async fn run_https<F, Fut>(&self, cert: &TestCertificate, check: F)
    where
        F: FnOnce(
            Result<reqwest::Response, reqwest_middleware::Error>,
            tokio::task::JoinHandle<Result<()>>,
        ) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let vars = self.ssl_vars();
        let system_certs = self.system_certs;
        async_with_vars(vars, async {
            let (server_task, addr) = start_https_user_agent_server(&cert.server).await.unwrap();
            let response = send_request(addr, system_certs, self.cert.as_deref(), 3).await;
            check(response, server_task).await;
        })
        .await;
    }

    /// Start an mTLS server, send a request inside `async_with_vars`, and
    /// hand the response + server task to `check`.
    async fn run_mtls<F, Fut>(&self, cert: &TestCertificate, check: F)
    where
        F: FnOnce(
            Result<reqwest::Response, reqwest_middleware::Error>,
            tokio::task::JoinHandle<Result<()>>,
        ) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let vars = self.ssl_vars();
        let system_certs = self.system_certs;
        async_with_vars(vars, async {
            let (server_task, addr) = start_https_mtls_user_agent_server(&cert.ca, &cert.server)
                .await
                .unwrap();
            // The server accepts one connection; retries would connect to a closed port.
            let response = send_request(addr, system_certs, self.cert.as_deref(), 0).await;
            check(response, server_task).await;
        })
        .await;
    }
}

/// Send a GET request to the given server address using a fresh registry client.
async fn send_request(
    addr: SocketAddr,
    system_certs: bool,
    cert: Option<&Path>,
    retries: u32,
) -> Result<reqwest::Response, reqwest_middleware::Error> {
    let url = SafeUrl::from_str(&format!("https://{addr}")).unwrap();
    send_request_to_with_cert(&url, system_certs, cert, retries).await
}

/// Send a GET request to an arbitrary URL using a fresh registry client.
#[cfg(feature = "test-pypi")]
async fn send_request_to(
    url: &SafeUrl,
    system_certs: bool,
) -> Result<reqwest::Response, reqwest_middleware::Error> {
    send_request_to_with_cert(url, system_certs, None, 3).await
}

async fn send_request_to_with_cert(
    url: &SafeUrl,
    system_certs: bool,
    cert: Option<&Path>,
    retries: u32,
) -> Result<reqwest::Response, reqwest_middleware::Error> {
    let cache = Cache::temp().unwrap().init().await.unwrap();
    let custom_certificates = if let Some(cert) = cert {
        Some(Certificates::from_file(cert).expect("failed to load certificate file"))
    } else {
        Certificates::from_env()
    };
    let base = BaseClientBuilder::default()
        .retries(retries)
        .no_retry_delay(true)
        .with_tls_ca_stores(TlsCaStores::from_system_certs(system_certs));
    let base = if let Some(certificates) = custom_certificates {
        base.custom_certificates(certificates)
    } else {
        base
    };
    let client = RegistryClientBuilder::new(base, cache)
        .build()
        .expect("failed to build registry client");
    client
        .cached_client()
        .uncached()
        .for_host(url)
        .get(url.clone())
        .send()
        .await
}

/// Assert that a request failed with a reqwest error without being retried.
fn assert_fatal_reqwest_error(res: &Result<reqwest::Response, reqwest_middleware::Error>) {
    let Some(reqwest_middleware::Error::Middleware(middleware_error)) = res.as_ref().err() else {
        panic!("expected middleware error, got: {res:?}");
    };
    let Some(reqwest_retry::RetryError::Error(reqwest_middleware::Error::Reqwest(_))) =
        middleware_error.downcast_ref::<reqwest_retry::RetryError>()
    else {
        panic!("expected fatal reqwest error without retries, got: {middleware_error:?}");
    };
}

/// Read the client's complete TLS record before sending a fatal alert.
async fn send_tls_alert(stream: &mut TcpStream, alert_description: u8) -> Result<()> {
    let mut client_hello_header = [0; 5];
    stream.read_exact(&mut client_hello_header).await?;
    let client_hello_length = usize::from(u16::from_be_bytes([
        client_hello_header[3],
        client_hello_header[4],
    ]));
    let mut client_hello = vec![0; client_hello_length];
    stream.read_exact(&mut client_hello).await?;
    stream
        .write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, alert_description])
        .await?;
    Ok(())
}

/// A self-signed server certificate is rejected when no custom certs are
/// configured — the bundled webpki roots don't include our test CA.
#[tokio::test]
async fn test_no_custom_certs_rejects_self_signed() -> Result<()> {
    let cert = TestCertificate::new()?;
    client().expect_https_connect_fails(&cert).await;
    Ok(())
}

/// A client shared by a registry and a signing service must check each destination separately.
#[tokio::test]
async fn test_insecure_host_is_scoped_to_each_request() -> Result<()> {
    let cert = TestCertificate::new()?;
    let (registry_task, registry) = start_https_user_agent_server(&cert.server).await?;
    let (signer_task, signer) = start_https_user_agent_server(&cert.server).await?;
    let client = BaseClientBuilder::default()
        .allow_insecure_host(vec![registry.to_string().parse()?])
        .build()?
        .for_all_hosts();

    client
        .get(format!("https://{registry}"))
        .send()
        .await?
        .error_for_status()?;
    registry_task.await??;

    let response = client.get(format!("https://{signer}")).send().await;
    assert_fatal_reqwest_error(&response);
    let _ = signer_task.await;
    Ok(())
}

/// Redirecting from an `--allow-insecure-host` host to a non-allowlisted host under
/// `RedirectPolicy::RetriggerMiddleware` must re-enable TLS verification and reject untrusted certs.
#[tokio::test]
async fn test_insecure_host_redirect_retrigger_rejects_untrusted_target() -> Result<()> {
    let cert = TestCertificate::new()?;
    let (target_task, target) = start_https_user_agent_server(&cert.server).await?;
    let (source_task, source) =
        start_https_redirect_server(&cert.server, format!("https://{target}/pkg")).await?;

    let client = BaseClientBuilder::default()
        .redirect(RedirectPolicy::RetriggerMiddleware)
        .allow_insecure_host(vec![source.to_string().parse()?])
        .build()?;

    let source_url = SafeUrl::parse(&format!("https://{source}"))?;
    let response = client.for_host(&source_url).get(source_url).send().await;
    assert_fatal_reqwest_error(&response);
    source_task.await??;
    target_task.abort();
    Ok(())
}

/// Redirecting from an `--allow-insecure-host` host to a non-allowlisted host with a valid
/// certificate under `RedirectPolicy::RetriggerMiddleware` must succeed with TLS verification.
#[tokio::test]
async fn test_insecure_host_redirect_retrigger_allows_trusted_target() -> Result<()> {
    let untrusted_cert = TestCertificate::new()?;
    let trusted_cert = TestCertificate::new()?;
    let (target_task, target) = start_https_user_agent_server(&trusted_cert.server).await?;
    let (source_task, source) =
        start_https_redirect_server(&untrusted_cert.server, format!("https://{target}/pkg"))
            .await?;

    let client = BaseClientBuilder::default()
        .redirect(RedirectPolicy::RetriggerMiddleware)
        .custom_certificates(Certificates::from_file(&trusted_cert.trust_path)?)
        .allow_insecure_host(vec![source.to_string().parse()?])
        .build()?;

    let source_url = SafeUrl::parse(&format!("https://{source}"))?;
    client
        .for_host(&source_url)
        .get(source_url)
        .send()
        .await?
        .error_for_status()?;
    source_task.await??;
    target_task.await??;
    Ok(())
}

/// Redirecting between two hosts that are both in `--allow-insecure-host` succeeds under
/// `RedirectPolicy::RetriggerMiddleware`.
#[tokio::test]
async fn test_insecure_host_redirect_retrigger_allows_allowlisted_target() -> Result<()> {
    let cert = TestCertificate::new()?;
    let (target_task, target) = start_https_user_agent_server(&cert.server).await?;
    let (source_task, source) =
        start_https_redirect_server(&cert.server, format!("https://{target}/pkg")).await?;

    let client = BaseClientBuilder::default()
        .redirect(RedirectPolicy::RetriggerMiddleware)
        .allow_insecure_host(vec![
            source.to_string().parse()?,
            target.to_string().parse()?,
        ])
        .build()?;

    let source_url = SafeUrl::parse(&format!("https://{source}"))?;
    client
        .for_host(&source_url)
        .get(source_url)
        .send()
        .await?
        .error_for_status()?;
    source_task.await??;
    target_task.await??;
    Ok(())
}

/// Redirecting from an `--allow-insecure-host` host to a non-allowlisted HTTPS host under
/// `RedirectPolicy::BypassMiddleware` (including `for_all_hosts`) must be refused rather than
/// bypassing TLS verification for the target host.
#[tokio::test]
async fn test_insecure_host_redirect_bypass_middleware_blocks_non_allowlisted_target() -> Result<()>
{
    let cert = TestCertificate::new()?;
    let (target_task, target) = start_https_user_agent_server(&cert.server).await?;
    let (source_task_1, source_1) =
        start_https_redirect_server(&cert.server, format!("https://{target}/pkg")).await?;
    let (source_task_2, source_2) =
        start_https_redirect_server(&cert.server, format!("https://{target}/pkg")).await?;

    let base_client = BaseClientBuilder::default()
        .allow_insecure_host(vec![
            source_1.to_string().parse()?,
            source_2.to_string().parse()?,
        ])
        .build()?;

    let source_url_1 = SafeUrl::parse(&format!("https://{source_1}"))?;
    let response_1 = base_client
        .for_host(&source_url_1)
        .get(source_url_1)
        .send()
        .await;
    assert_fatal_reqwest_error(&response_1);
    source_task_1.await??;

    let response_2 = base_client
        .for_all_hosts()
        .get(format!("https://{source_2}"))
        .send()
        .await;
    assert_fatal_reqwest_error(&response_2);
    source_task_2.await??;

    target_task.abort();
    Ok(())
}

/// Redirecting between two hosts that are both in `--allow-insecure-host` succeeds under
/// `RedirectPolicy::BypassMiddleware`.
#[tokio::test]
async fn test_insecure_host_redirect_bypass_middleware_allows_allowlisted_target() -> Result<()> {
    let cert = TestCertificate::new()?;
    let (target_task, target) = start_https_user_agent_server(&cert.server).await?;
    let (source_task, source) =
        start_https_redirect_server(&cert.server, format!("https://{target}/pkg")).await?;

    let client = BaseClientBuilder::default()
        .allow_insecure_host(vec![
            source.to_string().parse()?,
            target.to_string().parse()?,
        ])
        .build()?;

    let source_url = SafeUrl::parse(&format!("https://{source}"))?;
    client
        .for_host(&source_url)
        .get(source_url)
        .send()
        .await?
        .error_for_status()?;
    source_task.await??;
    target_task.await??;
    Ok(())
}

/// TLS certificate failures are fatal instead of being retried against the single-use server.
#[tokio::test]
async fn test_tls_certificate_errors_are_not_retried() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .run_https(&cert, |response, server_task| async move {
            assert_fatal_reqwest_error(&response);
            let _ = server_task.await;
        })
        .await;
    Ok(())
}

/// Certificate TLS alerts are fatal instead of being retried.
#[tokio::test]
async fn test_certificate_tls_alerts_are_not_retried() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        // A fatal TLS `unknown_ca` alert.
        send_tls_alert(&mut stream, 0x30).await?;
        Ok::<_, anyhow::Error>(())
    });

    let response = send_request(addr, false, None, 3).await;
    assert_fatal_reqwest_error(&response);
    server_task.await??;
    Ok(())
}

/// An expired server certificate is rejected without retries.
#[tokio::test]
async fn test_expired_cert_rejected() -> Result<()> {
    let cert = TestCertificate::new_expired()?;
    client()
        .ssl_cert_file(&cert.trust_path)
        .expect_https_connect_fails(&cert)
        .await;
    Ok(())
}

/// TLS protocol failures that are not certificate errors remain retryable.
#[tokio::test]
async fn test_non_certificate_tls_errors_are_retried() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().await?;
            // A fatal TLS `internal_error` alert.
            send_tls_alert(&mut stream, 0x50).await?;
        }
        Ok::<_, anyhow::Error>(())
    });

    let response = send_request(addr, false, None, 3).await;
    let Err(reqwest_middleware::Error::Middleware(middleware_error)) = response else {
        panic!("expected middleware error, got: {response:?}");
    };
    let Some(reqwest_retry::RetryError::WithRetries { retries, .. }) =
        middleware_error.downcast_ref::<reqwest_retry::RetryError>()
    else {
        panic!("expected retries after a non-certificate TLS error, got: {middleware_error:?}");
    };
    assert_eq!(*retries, 3);
    server_task.await??;
    Ok(())
}

#[tokio::test]
async fn test_tls_failure_suggests_system_certs_only_for_bundled_roots() -> Result<()> {
    let cert = TestCertificate::new()?;
    let custom_cert = TestCertificate::new()?;
    client()
        .expect_index_fetch_system_certs_hint(&cert, true)
        .await;
    client()
        .system_certs(true)
        .expect_index_fetch_system_certs_hint(&cert, false)
        .await;
    client()
        .ssl_cert_file(&custom_cert.trust_path)
        .expect_index_fetch_system_certs_hint(&cert, false)
        .await;
    client()
        .custom_client()
        .expect_index_fetch_system_certs_hint(&cert, false)
        .await;
    Ok(())
}

/// Trusting cert A does not let you connect to a server presenting cert B.
#[tokio::test]
async fn test_ssl_cert_file_wrong_cert_rejected() -> Result<()> {
    let cert_a = TestCertificate::new()?;
    let cert_b = TestCertificate::new()?;
    client()
        .ssl_cert_file(&cert_a.trust_path)
        .expect_https_connect_fails(&cert_b)
        .await;
    Ok(())
}

/// A nonexistent `SSL_CERT_FILE` replaces the default roots with an empty trust store.
#[tokio::test]
async fn test_ssl_cert_file_nonexistent_overrides_default_roots() -> Result<()> {
    let cert = TestCertificate::new()?;
    let dir = TempDir::new()?;
    let missing = dir.path().join("missing.pem");
    client()
        .ssl_cert_file(&missing)
        .expect_https_connect_fails(&cert)
        .await;
    client()
        .ssl_cert_file(&missing)
        .expect_index_fetch_system_certs_hint(&cert, false)
        .await;
    Ok(())
}

/// A nonexistent `SSL_CERT_DIR` replaces the default roots with an empty trust store.
#[tokio::test]
async fn test_ssl_cert_dir_nonexistent_overrides_default_roots() -> Result<()> {
    let cert = TestCertificate::new()?;
    let dir = TempDir::new()?;
    let missing = dir.path().join("missing-certs");
    client()
        .ssl_cert_dir(&missing)
        .expect_https_connect_fails(&cert)
        .await;
    client()
        .ssl_cert_dir(&missing)
        .expect_index_fetch_system_certs_hint(&cert, false)
        .await;
    Ok(())
}

/// A valid `SSL_CERT_FILE` pointing to the server's CA cert is trusted.
#[tokio::test]
async fn test_ssl_cert_file_valid() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .ssl_cert_file(&cert.trust_path)
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// An explicit certificate file pointing to the server's CA cert is trusted.
#[tokio::test]
async fn test_cli_cert_valid() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .cert(&cert.trust_path)
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// An explicit certificate file overrides the environment certificate sources.
#[tokio::test]
async fn test_cli_cert_overrides_environment() -> Result<()> {
    let cert = TestCertificate::new()?;
    let wrong_cert = TestCertificate::new()?;
    client()
        .ssl_cert_file(&wrong_cert.trust_path)
        .cert(&cert.trust_path)
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// If `SSL_CERT_FILE` contains only an invalid trust anchor, the invalid
/// certificate is ignored and the client falls back to webpki roots.
#[tokio::test]
async fn test_ssl_cert_file_invalid_trust_anchor_falls_back() -> Result<()> {
    let cert = TestCertificate::new_with_duplicate_basic_constraints_ca_extension()?;
    client()
        .ssl_cert_file(&cert.trust_path)
        .expect_https_connect_fails(&cert)
        .await;
    Ok(())
}

/// A PEM bundle containing multiple certificates in `SSL_CERT_FILE` is loaded.
#[tokio::test]
async fn test_ssl_cert_file_bundle() -> Result<()> {
    let cert = TestCertificate::new()?;
    let bundle = cert.write_bundle_pem();
    client()
        .ssl_cert_file(bundle.path())
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// Invalid certificates in `SSL_CERT_FILE` are ignored when valid
/// certificates are also present, and the valid certificates remain trusted.
#[tokio::test]
async fn test_ssl_cert_file_bundle_ignores_invalid_trust_anchor() -> Result<()> {
    let valid_cert = TestCertificate::new()?;
    let invalid_cert = TestCertificate::new_with_duplicate_basic_constraints_ca_extension()?;

    let mut bundle = NamedTempFile::new()?;
    write!(
        bundle,
        indoc! {"
            {}
            {}
        "},
        invalid_cert.ca.public.pem(),
        valid_cert.ca.public.pem()
    )?;

    client()
        .ssl_cert_file(bundle.path())
        .expect_https_connect_succeeds(&valid_cert)
        .await;
    Ok(())
}

/// Certificates from both `SSL_CERT_FILE` and `SSL_CERT_DIR` are trusted.
#[tokio::test]
async fn test_ssl_cert_file_and_dir_combined() -> Result<()> {
    let cert_a = TestCertificate::new()?;
    let cert_b = TestCertificate::new()?;

    let dir = cert_b.ca_pem_dir();
    let c = client()
        .ssl_cert_file(&cert_a.trust_path)
        .ssl_cert_dir(dir.path());
    c.expect_https_connect_succeeds(&cert_a).await;
    c.expect_https_connect_succeeds(&cert_b).await;
    Ok(())
}

/// PEM bundles inside `SSL_CERT_DIR` are loaded correctly.
#[tokio::test]
async fn test_ssl_cert_dir_bundle_files() -> Result<()> {
    let cert = TestCertificate::new()?;
    let dir = cert.bundle_pem_dir();
    client()
        .ssl_cert_dir(dir.path())
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// Invalid certificates in `SSL_CERT_DIR` are ignored when valid
/// certificates are also present, and the valid certificates remain trusted.
#[tokio::test]
async fn test_ssl_cert_dir_ignores_invalid_trust_anchor() -> Result<()> {
    let valid_cert = TestCertificate::new()?;
    let invalid_cert = TestCertificate::new_with_duplicate_basic_constraints_ca_extension()?;

    let dir = TempDir::new()?;
    fs_err::write(dir.path().join("valid.pem"), valid_cert.ca.public.pem())?;
    fs_err::write(dir.path().join("invalid.pem"), invalid_cert.ca.public.pem())?;

    client()
        .ssl_cert_dir(dir.path())
        .expect_https_connect_succeeds(&valid_cert)
        .await;
    Ok(())
}

/// OpenSSL hash-based filenames in `SSL_CERT_DIR` are loaded correctly.
///
/// The filename `5d30f3c5.3` is not the actual OpenSSL hash of the CA cert —
/// it's an arbitrary name matching the `[hex].[digit]` pattern to verify that
/// such files are loaded from the directory.
#[tokio::test]
async fn test_ssl_cert_dir_hash_named_files() -> Result<()> {
    let cert = TestCertificate::new()?;
    let dir = cert.ca_pem_dir_as("5d30f3c5.3");
    client()
        .ssl_cert_dir(dir.path())
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// `SSL_CERT_DIR` supports multiple platform-separated directories. Certs are
/// split across two directories; each only has one cert, but both are trusted.
#[tokio::test]
async fn test_ssl_cert_dir_multiple_directories() -> Result<()> {
    let cert_a = TestCertificate::new()?;
    let cert_b = TestCertificate::new()?;

    let dir_a = cert_a.ca_pem_dir();
    let dir_b = cert_b.ca_pem_dir();
    let c = client().ssl_cert_dirs(&[dir_a.path(), dir_b.path()]);
    c.expect_https_connect_succeeds(&cert_a).await;
    c.expect_https_connect_succeeds(&cert_b).await;
    Ok(())
}

/// Missing entries in `SSL_CERT_DIR` do not prevent valid directories from
/// being loaded.
#[tokio::test]
async fn test_ssl_cert_dir_multiple_directories_with_missing_entry() -> Result<()> {
    let cert = TestCertificate::new()?;

    let dir = cert.ca_pem_dir();
    let scratch = TempDir::new()?;
    let missing = scratch.path().join("missing-certs");

    client()
        .ssl_cert_dirs(&[&missing, dir.path()])
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// `SSL_CLIENT_CERT` with invalid content is ignored and the mTLS server
/// rejects the connection.
#[tokio::test]
async fn test_mtls_with_invalid_client_cert() -> Result<()> {
    let cert = TestCertificate::new()?;

    let mut invalid = NamedTempFile::new()?;
    write!(invalid, "not a valid certificate or key")?;

    client()
        .ssl_cert_file(&cert.trust_path)
        .ssl_client_cert(invalid.path())
        .expect_mtls_connect_fails(&cert)
        .await;
    Ok(())
}

/// mTLS succeeds when `SSL_CLIENT_CERT` contains a valid client certificate
/// and key.
#[tokio::test]
async fn test_mtls_with_client_cert() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .ssl_cert_file(&cert.trust_path)
        .ssl_client_cert(&cert.client_cert_path)
        .expect_mtls_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// mTLS rejects a syntactically valid client certificate from the wrong trust
/// domain.
#[tokio::test]
async fn test_mtls_with_wrong_client_cert() -> Result<()> {
    let server_cert = TestCertificate::new()?;
    let other_cert = TestCertificate::new()?;
    client()
        .ssl_cert_file(&server_cert.trust_path)
        .ssl_client_cert(&other_cert.client_cert_path)
        .expect_mtls_connect_fails_with_server_tls_error(&server_cert, |server_tls_err| {
            assert_matches!(
                server_tls_err,
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::BadSignature
                        | rustls::CertificateError::UnknownIssuer
                ),
                "expected InvalidCertificate(BadSignature | UnknownIssuer), got: {server_tls_err}"
            );
        })
        .await;
    Ok(())
}

/// mTLS rejects connections when no client certificate is presented.
#[tokio::test]
async fn test_mtls_without_client_cert() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .ssl_cert_file(&cert.trust_path)
        .expect_mtls_connect_fails(&cert)
        .await;
    Ok(())
}

/// Resolving local packages offline must work in Linux images without a CA bundle.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_offline_without_system_roots() -> Result<()> {
    let bundle = NamedTempFile::new()?;
    let settings = client().ssl_cert_file(bundle.path());
    async_with_vars(settings.ssl_vars(), async {
        BaseClientBuilder::default()
            .connectivity(Connectivity::Offline)
            .with_tls_ca_stores(TlsCaStores::System)
            .build()?;
        Ok(())
    })
    .await
}

/// When `system_certs` is enabled, `SSL_CERT_FILE` still overrides the
/// certificate source — a valid cert connects successfully.
#[tokio::test]
async fn test_system_certs_with_ssl_cert_file_valid() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .system_certs(true)
        .ssl_cert_file(&cert.trust_path)
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// When `system_certs` is enabled, `SSL_CERT_DIR` still overrides the
/// certificate source.
#[tokio::test]
async fn test_system_certs_with_ssl_cert_dir_valid() -> Result<()> {
    let cert = TestCertificate::new()?;
    let dir = cert.ca_pem_dir();
    client()
        .system_certs(true)
        .ssl_cert_dir(dir.path())
        .expect_https_connect_succeeds(&cert)
        .await;
    Ok(())
}

/// An empty native CA bundle reproduces a Linux image without usable system roots.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_empty_system_certs_hint() -> Result<()> {
    let bundle = NamedTempFile::new()?;
    let settings = client().ssl_cert_file(bundle.path());

    async_with_vars(settings.ssl_vars(), async {
        let builder = BaseClientBuilder::default().with_tls_ca_stores(TlsCaStores::System);
        let error = builder
            .build()
            .expect_err("system trust requires usable system roots");
        assert!(error.is_user_failure());

        let Some(cause) = error
            .source()
            .and_then(|cause| cause.downcast_ref::<NoSystemCertificates>())
        else {
            anyhow::bail!("expected a system certificate cause, got {error:?}");
        };
        let hints = cause.hints();
        let hints = hints.iter().collect::<Vec<_>>();
        let [hint] = hints.as_slice() else {
            anyhow::bail!("expected one system certificate hint, got {hints:?}");
        };
        // The package installation advice depends on the test host's os-release file.
        assert!(
            hint.ends_with("To use bundled Mozilla roots instead, use `--tls-ca-store bundled`."),
            "missing the bundled certificate alternative in {hint:?}"
        );

        // `--tls-ca-store bundled` must work without a system CA store.
        builder.with_tls_ca_stores(TlsCaStores::Bundled).build()?;
        Ok(())
    })
    .await
}

/// Webpki roots include the CA for pypi.org, so a connection succeeds without
/// any custom configuration.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn test_webpki_roots_trusts_pypi() -> Result<()> {
    client()
        .expect_https_connect_succeeds_for_host("pypi.org")
        .await;
    Ok(())
}

/// System certificate roots include the CA for pypi.org, so a connection
/// succeeds when `system_certs` is enabled.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn test_system_certs_trusts_pypi() -> Result<()> {
    client()
        .system_certs(true)
        .expect_https_connect_succeeds_for_host("pypi.org")
        .await;
    Ok(())
}

/// When `system_certs` is enabled and `SSL_CERT_FILE` is set to a self-signed
/// CA, a public host (whose CA is in the system store but not in the override
/// file) is rejected — proving that `SSL_CERT_FILE` replaces rather than
/// supplements the system roots.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn test_system_certs_with_ssl_cert_file_replaces_system_roots() -> Result<()> {
    let cert = TestCertificate::new()?;
    client()
        .system_certs(true)
        .ssl_cert_file(&cert.trust_path)
        .expect_https_connect_fails_for_host("pypi.org")
        .await;
    Ok(())
}

/// When `system_certs` is enabled and `SSL_CERT_DIR` points to a directory
/// with only a self-signed CA, a public host (whose CA is in the system store
/// but not in the override directory) is rejected — proving that `SSL_CERT_DIR`
/// replaces rather than supplements the system roots.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn test_system_certs_with_ssl_cert_dir_replaces_system_roots() -> Result<()> {
    let cert = TestCertificate::new()?;
    let dir = cert.ca_pem_dir();
    client()
        .system_certs(true)
        .ssl_cert_dir(dir.path())
        .expect_https_connect_fails_for_host("pypi.org")
        .await;
    Ok(())
}

/// Point Linux's platform verifier at a private CA. Constructing the client directly
/// bypasses uv's custom certificate override, so only the bundled roots can verify PyPI.
#[cfg(all(target_os = "linux", feature = "test-pypi"))]
#[tokio::test]
async fn test_system_and_bundled_certs() -> Result<()> {
    let cert = TestCertificate::new()?;
    let settings = client().ssl_cert_file(&cert.trust_path);
    async_with_vars(settings.ssl_vars(), async {
        let builder = BaseClientBuilder::default().with_tls_ca_stores(TlsCaStores::System);
        let pypi = SafeUrl::from_str("https://pypi.org/")?;
        let system = builder.build()?;
        assert_fatal_reqwest_error(&system.for_host(&pypi).get(pypi.clone()).send().await);

        let client = builder
            .with_tls_ca_stores(TlsCaStores::SystemAndBundled)
            .build()?;
        let (server_task, addr) = start_https_user_agent_server(&cert.server).await?;
        let url = SafeUrl::from_str(&format!("https://{addr}"))?;
        client.for_host(&url).get(url.clone()).send().await?;
        server_task.await??;

        client.for_host(&pypi).get(pypi.clone()).send().await?;
        Ok(())
    })
    .await
}

/// A custom CA replaces both sources even when they are explicitly enabled.
#[cfg(feature = "test-pypi")]
#[tokio::test]
async fn test_custom_certs_replace_system_and_bundled_certs() -> Result<()> {
    let cert = TestCertificate::new()?;
    let client = BaseClientBuilder::default()
        .with_tls_ca_stores(TlsCaStores::SystemAndBundled)
        .custom_certificates(Certificates::from_file(&cert.trust_path)?)
        .build()?;
    let url = SafeUrl::from_str("https://pypi.org/")?;
    assert_fatal_reqwest_error(&client.for_host(&url).get(url.clone()).send().await);
    Ok(())
}
