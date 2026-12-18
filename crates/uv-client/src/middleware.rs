use std::fmt::Debug;

use anyhow::anyhow;
use http::Extensions;
use reqwest::header::HeaderValue;
use reqwest::{Request, Response};
use reqwest_middleware::{Middleware, Next};

use uv_auth::AzureEndpointProvider;
use uv_preview::Preview;
use uv_redacted::SafeUrl;

/// Reject invalid HTTP status codes ([RFC 9110 §15](https://www.rfc-editor.org/rfc/rfc9110.html#section-15)).
///
/// [`http::StatusCode`] accepts codes up to 999, but [`Response::error_for_status`] only
/// rejects 4xx and 5xx responses.
pub(crate) struct StatusCodeMiddleware;

#[async_trait::async_trait]
impl Middleware for StatusCodeMiddleware {
    async fn handle(
        &self,
        request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        let response = next.run(request, extensions).await?;
        let status = response.status().as_u16();
        if status >= 600 {
            // Redirect targets can contain credentials in the path or query, so report only the
            // final URL's origin.
            return Err(reqwest_middleware::Error::Middleware(anyhow!(
                "Invalid HTTP status code {status} from `{}`",
                response.url().origin().ascii_serialization()
            )));
        }
        Ok(response)
    }
}

pub(crate) struct AzureStorageMiddleware {
    pub(crate) preview: Preview,
}

#[async_trait::async_trait]
impl Middleware for AzureStorageMiddleware {
    async fn handle(
        &self,
        mut request: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        if AzureEndpointProvider::is_azure_endpoint(SafeUrl::ref_cast(request.url()), self.preview)?
        {
            // Anonymous requests need 2019-12-12 or later to return a 401
            // bearer challenge instead of 409 when account-level public access
            // is disabled. Use the earliest such version supported by Azure
            // Stack Hub (2301 and later).
            //
            // https://learn.microsoft.com/en-us/rest/api/storageservices/authorize-with-azure-active-directory#bearer-challenge
            // https://learn.microsoft.com/en-us/azure-stack/user/azure-stack-acs-differences#api-version
            request
                .headers_mut()
                .entry("x-ms-version")
                .or_insert(HeaderValue::from_static("2020-10-02"));
        }

        next.run(request, extensions).await
    }
}

/// A custom error type for the offline middleware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfflineError {
    url: SafeUrl,
}

impl OfflineError {
    /// Returns the URL that caused the error.
    pub(crate) fn url(&self) -> &SafeUrl {
        &self.url
    }
}

impl std::fmt::Display for OfflineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Network connectivity is disabled, but the requested data wasn't found in the cache: {}",
            self.url
        )
    }
}

impl std::error::Error for OfflineError {}

/// A middleware that always returns an error indicating that the client is offline.
pub(crate) struct OfflineMiddleware;

#[async_trait::async_trait]
impl Middleware for OfflineMiddleware {
    async fn handle(
        &self,
        req: Request,
        _extensions: &mut Extensions,
        _next: Next<'_>,
    ) -> reqwest_middleware::Result<Response> {
        Err(reqwest_middleware::Error::Middleware(
            OfflineError {
                url: SafeUrl::from_url(req.url().clone()),
            }
            .into(),
        ))
    }
}
