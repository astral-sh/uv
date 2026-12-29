//! HTTP status diagnostics shared by Fulcio and Rekor.

use std::fmt;

use reqwest::{Response, StatusCode};
use thiserror::Error;

#[derive(Debug)]
pub(super) enum Service {
    Fulcio,
    Rekor,
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fulcio => f.write_str("Fulcio"),
            Self::Rekor => f.write_str("Rekor"),
        }
    }
}

/// An unsuccessful Sigstore response, including the diagnostic supplied by the service.
#[derive(Debug, Error)]
#[error("{service} returned HTTP {status}{detail}")]
pub struct HttpStatusError {
    service: Service,
    status: StatusCode,
    detail: String,
    #[source]
    source: Option<reqwest::Error>,
}

impl HttpStatusError {
    pub(super) async fn from_response(
        service: Service,
        response: Response,
        bearer_token: Option<&str>,
    ) -> Self {
        let status = response.status();
        let status_error = response.error_for_status_ref().err();
        let (body, source) = match response.text().await {
            Ok(body) => (body, status_error),
            Err(err) => (String::new(), Some(err)),
        };
        // Redacting the body won't hide a token echoed in a redirect URL or HTTP/1 reason
        // phrase. Omit the source error if its message contains the bearer token.
        let source =
            source.filter(|err| bearer_token.is_none_or(|token| !err.to_string().contains(token)));
        let message = body.trim();
        let detail = if message.is_empty() {
            String::new()
        } else if let Some(token) = bearer_token {
            // The response body is untrusted. Redact exact matches of the bearer token before display.
            format!(": {}", message.replace(token, "[REDACTED]"))
        } else {
            format!(": {message}")
        };
        Self {
            service,
            status,
            detail,
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{HttpStatusError, Service};

    #[tokio::test]
    async fn fulcio_rejection_retains_service_diagnostics() -> Result<(), Box<dyn Error>> {
        let response = http::Response::builder()
            .status(reqwest::StatusCode::FORBIDDEN)
            .body("issuer rejected token-secret")?;
        let error =
            HttpStatusError::from_response(Service::Fulcio, response.into(), Some("token-secret"))
                .await;
        insta::assert_snapshot!(error, @"Fulcio returned HTTP 403 Forbidden: issuer rejected [REDACTED]");
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<reqwest::Error>());
        assert_eq!(
            source.and_then(reqwest::Error::status),
            Some(reqwest::StatusCode::FORBIDDEN)
        );
        Ok(())
    }
}
