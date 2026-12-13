//! An integration test for proxy support in `uv-client`.

use anyhow::Result;
use wiremock::matchers::{any, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

use uv_cache::Cache;
use uv_client::{BaseClientBuilder, RedirectPolicy, RegistryClientBuilder};
use uv_configuration::ProxyUrl;
use uv_redacted::SafeUrl;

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
    let client = BaseClientBuilder::default()
        .http_proxy(Some(proxy_server.uri().parse::<ProxyUrl>()?))
        .build()?;

    // Make a request to the target.
    let target_url = SafeUrl::parse_relaxed(&target_server.uri())?;
    let response = client.for_host(&target_url).get(target_url).send().await?;

    assert_eq!(response.status(), 200);

    // Assert that the proxy was called.
    let received_requests = proxy_server.received_requests().await.unwrap();
    assert_eq!(received_requests.len(), 1);

    Ok(())
}

#[test]
fn client_debug_omits_proxy_credentials() -> Result<()> {
    let proxy = "http://proxy-user:proxy-password@proxy.example.com".parse()?;
    let client = BaseClientBuilder::default()
        .http_proxy(Some(proxy))
        .build()?;

    let debug = format!("{client:?}");
    assert!(!debug.contains("proxy-user"));
    assert!(!debug.contains("proxy-password"));
    Ok(())
}

/// A registry adding the first TLS exception must still use the original proxy and redirect policy.
#[tokio::test]
async fn wrapped_client_uses_original_proxy_and_redirect_policy() -> Result<()> {
    let target = MockServer::start().await;
    let proxy = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/redirect"))
        .expect(1)
        .mount(&proxy)
        .await;

    let existing = BaseClientBuilder::default()
        .http_proxy(Some(proxy.uri().parse()?))
        .redirect(RedirectPolicy::NoRedirect)
        .build()?;
    let builder = BaseClientBuilder::default()
        .allow_insecure_host(vec![target.address().to_string().parse()?]);
    let client = RegistryClientBuilder::new(builder, Cache::temp()?).wrap_existing(&existing)?;

    let url = SafeUrl::parse_relaxed(&target.uri())?;
    // The registry handles redirects itself. Check that reqwest leaves the redirect to it.
    let response = client
        .uncached_client(&url)
        .raw_client()
        .get(target.uri())
        .send()
        .await?;
    assert_eq!(response.status(), 302);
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
    let client = BaseClientBuilder::default()
        .http_proxy(Some(proxy_server.uri().parse::<ProxyUrl>()?))
        .no_proxy(Some(vec![target_host]))
        .build()?;

    // Make a request to the target.
    let target_url = SafeUrl::parse_relaxed(&target_server.uri())?;
    let response = client.for_host(&target_url).get(target_url).send().await?;

    assert_eq!(response.status(), 200);

    // Assert that the proxy was NOT called.
    let received_requests = proxy_server.received_requests().await.unwrap();
    assert_eq!(received_requests.len(), 0);

    Ok(())
}
