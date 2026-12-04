//! Obtain a Fulcio certificate binding the CI identity to the ephemeral signing key.

use base64::Engine as _;
use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
use itertools::Itertools as _;
use rcgen::{
    CertificateParams, CertificateSigningRequest, DistinguishedName, KeyPair, PublicKeyData as _,
};
use reqwest_middleware::ClientWithMiddleware;
use rustls_pki_types::CertificateDer;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use x509_parser::{error::X509Error, nom, parse_x509_certificate};

use uv_macros::DeserializeUntagged;

use crate::http_status::{HttpStatusError, Service};

/// A token whose audience includes Sigstore. Fulcio validates its signature and expiry.
pub(super) struct SigstoreToken(SecretString);

impl SigstoreToken {
    pub(super) fn parse(token: &str) -> Result<Self, FulcioError> {
        #[derive(Deserialize)]
        struct Claims {
            aud: Audience,
        }

        #[derive(DeserializeUntagged)]
        #[serde(untagged)]
        enum Audience {
            #[untagged(string)]
            One(String),
            #[untagged(seq)]
            Many(Vec<String>),
        }

        // HTTP trims surrounding whitespace, so use the same token for sending and redaction.
        let token = token.trim();
        // Check the intended audience before sending the token. Fulcio authenticates the identity.
        let (_, payload, _) = token
            .split('.')
            .collect_tuple()
            .ok_or(FulcioError::TokenFormat)?;
        let payload = BASE64_URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(FulcioError::TokenEncoding)?;
        // A Serde type error can quote a claim value. Report its location without logging token data.
        let claims: Claims =
            serde_json::from_slice(&payload).map_err(|err| FulcioError::TokenClaims {
                line: err.line(),
                column: err.column(),
            })?;
        let for_sigstore = match claims.aud {
            Audience::One(audience) => audience == "sigstore",
            Audience::Many(audiences) => audiences.iter().any(|audience| audience == "sigstore"),
        };
        if !for_sigstore {
            return Err(FulcioError::TokenAudience);
        }
        Ok(Self(token.into()))
    }
}

fn create_certificate_signing_request(
    key: &KeyPair,
) -> Result<CertificateSigningRequest, FulcioError> {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params
        .serialize_request(key)
        .map_err(FulcioError::CertificateRequest)
}

pub(super) async fn request_certificate(
    client: &ClientWithMiddleware,
    url: &str,
    SigstoreToken(token): SigstoreToken,
    key: &KeyPair,
) -> Result<CertificateDer<'static>, FulcioError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CertificateResponse {
        signed_certificate_embedded_sct: SignedCertificate,
    }
    #[derive(Deserialize)]
    struct SignedCertificate {
        chain: Chain,
    }
    #[derive(Deserialize)]
    struct Chain {
        certificates: Vec<String>,
    }

    // This CSR gives Fulcio a proof-of-possession for our private key.
    let csr = create_certificate_signing_request(key)?;
    let pem = csr.pem().map_err(FulcioError::CertificateRequest)?;
    let response = client
        .post(url)
        .bearer_auth(token.expose_secret())
        .json(&json!({"certificateSigningRequest": BASE64_STANDARD.encode(pem)}))
        .send()
        .await
        .map_err(FulcioError::Request)?;
    if !response.status().is_success() {
        return Err(FulcioError::Status(
            HttpStatusError::from_response(Service::Fulcio, response, Some(token.expose_secret()))
                .await,
        ));
    }
    let body = response
        .bytes()
        .await
        .map_err(|err| FulcioError::Response(err.without_url()))?;
    // Serde type errors can quote response values, including a reflected bearer token.
    let response: CertificateResponse =
        serde_json::from_slice(&body).map_err(|err| FulcioError::Json {
            line: err.line(),
            column: err.column(),
        })?;
    let certificates = response.signed_certificate_embedded_sct.chain.certificates;
    let leaf = certificates
        .first()
        .ok_or(FulcioError::EmptyCertificateChain)?;
    // Decode the leaf without exposing response bytes in PEM errors.
    let (label, der) = pem_rfc7468::decode_vec(leaf.as_bytes())?;
    if label != "CERTIFICATE" {
        return Err(pem_rfc7468::Error::Label.into());
    }
    let (remaining, cert) = parse_x509_certificate(&der)?;
    if !remaining.is_empty() {
        return Err(FulcioError::TrailingCertificateData(remaining.len()));
    }
    let public_key = key.subject_public_key_info();
    if cert.public_key().raw != public_key {
        return Err(FulcioError::KeyMismatch {
            expected: hex::encode(Sha256::digest(public_key)),
            actual: hex::encode(Sha256::digest(cert.public_key().raw)),
        });
    }

    Ok(der.into())
}

/// Failure to obtain a signing certificate from Fulcio for the ephemeral key.
#[derive(Debug, Error)]
pub(super) enum FulcioError {
    #[error("Invalid Sigstore identity token: expected three JWT segments")]
    TokenFormat,
    #[error("Invalid base64url payload in Sigstore identity token")]
    TokenEncoding(#[source] base64::DecodeError),
    #[error(
        "Invalid OIDC claims at {line}:{column}: expected a string or array of strings in `aud`"
    )]
    TokenClaims { line: usize, column: usize },
    #[error("The OIDC token must include `sigstore` in its audience")]
    TokenAudience,
    #[error("Failed to construct the Fulcio certificate signing request")]
    CertificateRequest(#[source] rcgen::Error),
    #[error("Failed to obtain a signing certificate from Fulcio")]
    Request(#[source] reqwest_middleware::Error),
    #[error(transparent)]
    Status(HttpStatusError),
    #[error("Failed to read the Fulcio certificate response")]
    Response(#[source] reqwest::Error),
    #[error("Invalid Fulcio certificate response at {line}:{column}")]
    Json { line: usize, column: usize },
    #[error("Fulcio returned an empty certificate chain")]
    EmptyCertificateChain,
    #[error("Invalid Fulcio signing certificate PEM")]
    CertificatePem(#[from] pem_rfc7468::Error),
    #[error("Invalid Fulcio signing certificate")]
    CertificateDer(#[from] nom::Err<X509Error>),
    #[error("Unexpected trailing data after the Fulcio signing certificate ({0} bytes)")]
    TrailingCertificateData(usize),
    #[error("Fulcio returned a different public key: expected SHA-256 {expected}, got {actual}")]
    KeyMismatch { expected: String, actual: String },
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use rcgen::KeyPair;
    use reqwest::Client;
    use reqwest_middleware::ClientBuilder;
    use serde_json::json;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn malformed_fulcio_response_does_not_expose_the_token() -> Result<(), Box<dyn Error>> {
        let server = MockServer::start().await;
        let token = "synthetic-token";
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "signedCertificateEmbeddedSct": token,
            })))
            .mount(&server)
            .await;
        let client = ClientBuilder::new(Client::new()).build();
        let key = KeyPair::generate()?;
        let token = super::SigstoreToken(token.into());
        let error = super::request_certificate(&client, &server.uri(), token, &key)
            .await
            .expect_err("invalid certificate response");
        insta::assert_snapshot!(error, @"Invalid Fulcio certificate response at 1:49");
        assert!(error.source().is_none());
        Ok(())
    }
}
