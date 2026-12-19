//! An integration test for proxy support in `uv-client`.

use anyhow::Result;
use tokio::net::TcpListener;
use wiremock::matchers::{any, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

use uv_client::{BaseClientBuilder, Certificates};
use uv_configuration::ProxyUrl;
use uv_redacted::SafeUrl;
use uv_static::EnvVars;

use crate::http_util::{generate_self_signed_certs_with_ca, start_https_user_agent_server};

#[tokio::test]
async fn http_proxy() -> Result<()> {
    // Start a mock server to act as the target.
    let target_server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&target_server)
        .await;

    // Start a mock server to act as the proxy.
    let proxy_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&proxy_server)
        .await;

    // Create a client with the proxy.
    let builder =
        BaseClientBuilder::default().http_proxy(Some(proxy_server.uri().parse::<ProxyUrl>()?));
    let client = temp_env::with_vars_unset([EnvVars::NO_PROXY, "no_proxy"], || builder.build())?;

    // Make a request to the target.
    let target_url = SafeUrl::parse_relaxed(&target_server.uri())?;
    let response = client.for_host(&target_url).get(target_url).send().await?;

    assert_eq!(response.status(), 200);

    // Assert that the proxy was called.
    let received_requests = proxy_server.received_requests().await.unwrap();
    assert_eq!(received_requests.len(), 1);

    Ok(())
}

#[tokio::test]
async fn no_proxy() -> Result<()> {
    // Start a mock server to act as the target.
    let target_server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&target_server)
        .await;

    // Start a mock server to act as the proxy.
    let proxy_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&proxy_server)
        .await;

    // The host of the target server should be excluded from proxying.
    let target_host = target_server.address().ip().to_string();

    // Create a client with the proxy.
    let builder = BaseClientBuilder::default()
        .http_proxy(Some(proxy_server.uri().parse::<ProxyUrl>()?))
        .no_proxy(Some(vec![target_host]));
    let client = temp_env::with_vars_unset([EnvVars::NO_PROXY, "no_proxy"], || builder.build())?;

    // Make a request to the target.
    let target_url = SafeUrl::parse_relaxed(&target_server.uri())?;
    let response = client.for_host(&target_url).get(target_url).send().await?;

    assert_eq!(response.status(), 200);

    // Assert that the proxy was NOT called.
    let received_requests = proxy_server.received_requests().await.unwrap();
    assert_eq!(received_requests.len(), 0);

    Ok(())
}

#[tokio::test]
async fn https_proxy_respects_lowercase_no_proxy() -> Result<()> {
    let (ca, server, _) = generate_self_signed_certs_with_ca()?;
    let dir = tempfile::tempdir()?;
    let ca_path = dir.path().join("ca.pem");
    fs_err::write(&ca_path, ca.public.pem())?;
    let (server_task, addr) = start_https_user_agent_server(&server).await?;
    let proxy = TcpListener::bind("127.0.0.1:0").await?;

    let builder = BaseClientBuilder::default()
        .retries(0)
        .custom_certificates(Certificates::from_file(&ca_path)?)
        .https_proxy(Some(format!("http://{}", proxy.local_addr()?).parse()?));
    let client = temp_env::with_vars(
        [(EnvVars::NO_PROXY, None), ("no_proxy", Some("127.0.0.1"))],
        || builder.build(),
    )?;

    let url = SafeUrl::parse_relaxed(&format!("https://{addr}"))?;
    tokio::select! {
        response = client.for_host(&url).get(url).send() => assert_eq!(response?.status(), 200),
        _ = proxy.accept() => anyhow::bail!("HTTPS request unexpectedly reached the proxy"),
    }
    server_task.await??;
    Ok(())
}
