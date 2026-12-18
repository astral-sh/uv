use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use itertools::Itertools as _;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// Decode the claims of an OIDC token without verifying its signature.
pub fn decode_oidc_token<T: DeserializeOwned>(token: &str) -> Result<T, OidcTokenError> {
    let (_, payload, _) = token
        .split('.')
        .collect_tuple()
        .ok_or(OidcTokenError::Format)?;
    let payload = BASE64_URL_SAFE_NO_PAD.decode(payload)?;
    // Serde errors can quote claim values. Only report the location in the payload.
    serde_json::from_slice(&payload).map_err(|err| OidcTokenError::Claims {
        line: err.line(),
        column: err.column(),
    })
}

/// An error decoding the claims of an OIDC token.
#[derive(Debug, Error)]
pub enum OidcTokenError {
    #[error("Invalid OIDC token: expected three JWT segments")]
    Format,
    #[error("Invalid base64url payload in OIDC token")]
    Encoding(#[from] base64::DecodeError),
    #[error("Invalid OIDC claims at {line}:{column}")]
    Claims { line: usize, column: usize },
}
