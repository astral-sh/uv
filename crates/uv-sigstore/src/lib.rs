//! Sign in-toto statements with Fulcio and record their DSSE envelopes in Rekor.
//!
//! Fulcio binds the CI identity to an ephemeral public key. The corresponding private key
//! signs the exact statement bytes, and Rekor records the signature and the certificate.
//! Its signed integration time lets a verifier establish when the short-lived certificate
//! was used, even after it expires.

// Exercise the signing steps internally until the complete signing API is available.
#![cfg(test)]

mod dsse;
mod fulcio;
mod http_status;

use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256};
use reqwest_middleware::ClientWithMiddleware;
use rustls_pki_types::CertificateDer;
use thiserror::Error;

use fulcio::{FulcioError, SigstoreToken};

/// Failure to sign a statement or obtain its verification material.
#[derive(Debug, Error)]
enum SigningError {
    #[error("Failed to generate the ephemeral signing key")]
    GenerateKey(#[source] rcgen::Error),
    #[error(transparent)]
    Fulcio(#[from] FulcioError),
    #[error("Failed to sign the DSSE envelope")]
    Sign(#[source] rcgen::Error),
}

async fn sign_with_services(
    client: &ClientWithMiddleware,
    fulcio_url: &str,
    token: SigstoreToken,
    statement: &str,
) -> Result<(dsse::SignedEnvelope, CertificateDer<'static>), SigningError> {
    // Generate a fresh ECDSA P-256 key pair for this statement. The private key stays on the runner.
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(SigningError::GenerateKey)?;

    // Send the JWT and CSR to Fulcio, which binds the CI identity to our public key in a
    // certificate.
    let certificate = fulcio::request_certificate(client, fulcio_url, token, &key).await?;

    // Now that our public key is trusted by Fulcio, use the private key to sign the DSSE PAE
    // with the in-toto statement.
    let envelope = dsse::create_envelope(&key, statement)?;

    Ok((envelope, certificate))
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
    use base64::Engine as _;
    use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
    use rcgen::{CertificateParams, CertificateSigningRequestParams, Issuer, KeyPair};
    use reqwest::Client;
    use reqwest_middleware::{ClientBuilder, RequestBuilder};
    use serde_json::{Value, json};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};
    use x509_parser::parse_x509_certificate;

    use crate::{SigstoreToken, sign_with_services};

    #[tokio::test]
    async fn sign_with_services_signs_a_dsse_envelope() -> Result<(), Box<dyn Error>> {
        let server = MockServer::start().await;
        let issuer = Issuer::new(CertificateParams::default(), KeyPair::generate()?);
        let claims = json!({"aud": "sigstore"});
        let claims = BASE64_URL_SAFE_NO_PAD.encode(claims.to_string());
        let token = format!("header.{claims}.signature");
        Mock::given(method("POST"))
            .and(header("x-test-client", "signer"))
            .and(path("/api/v2/signingCert"))
            .and(header("Authorization", format!("Bearer {token}")))
            .respond_with(move |request: &Request| {
                let request: Value = request.body_json().expect("Fulcio request");
                let csr = BASE64_STANDARD
                    .decode(
                        request["certificateSigningRequest"]
                            .as_str()
                            .expect("Certificate signing request"),
                    )
                    .expect("Base64 CSR");
                let csr = CertificateSigningRequestParams::from_pem(
                    std::str::from_utf8(&csr).expect("PEM CSR"),
                )
                .expect("Valid signed CSR");
                let cert = csr.signed_by(&issuer).expect("Issue the test certificate");
                ResponseTemplate::new(200).set_body_json(json!({
                    "signedCertificateEmbeddedSct": {
                        "chain": {"certificates": [cert.pem()]}
                    }
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
        let statement = serde_json::to_string(&json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [],
            "predicateType": "https://example.com/test",
        }))?;
        let client = ClientBuilder::new(Client::new())
            .with_init(|request: RequestBuilder| request.header("x-test-client", "signer"))
            .build();
        let (envelope, der) = sign_with_services(
            &client,
            &format!("{}/api/v2/signingCert", server.uri()),
            SigstoreToken::parse(&token)?,
            &statement,
        )
        .await?;

        assert_eq!(envelope.statement, statement);
        let [signature] = &envelope.signatures;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "payloadType": "application/vnd.in-toto+json",
                "payload": envelope.payload,
                "signatures": [{"sig": signature.sig}],
            })
        );
        assert_eq!(
            BASE64_STANDARD.decode(envelope.payload)?,
            statement.as_bytes()
        );
        let (_, cert) = parse_x509_certificate(&der)?;
        let signature = BASE64_STANDARD.decode(&signature.sig)?;
        let pae = format!(
            "DSSEv1 28 application/vnd.in-toto+json {} {}",
            statement.len(),
            statement
        );
        UnparsedPublicKey::new(
            &ECDSA_P256_SHA256_ASN1,
            &*cert.public_key().subject_public_key.data,
        )
        .verify(pae.as_bytes(), &signature)
        .expect("valid DSSE signature");
        Ok(())
    }
}
