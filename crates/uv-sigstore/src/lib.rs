//! Sign in-toto statements with Fulcio and record their DSSE envelopes in Rekor.
//!
//! Fulcio binds the CI identity to an ephemeral public key. The corresponding private key
//! signs the exact statement bytes, and Rekor records the signature and the certificate.
//! Its signed integration time lets a verifier establish when the short-lived certificate
//! was used, even after it expires.

mod dsse;
mod fulcio;
mod http_status;
mod rekor;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256};
use reqwest_middleware::ClientWithMiddleware;
use serde_json::Value;
use thiserror::Error;

use fulcio::{FulcioError, SigstoreToken};
use rekor::RekorError;

/// The OIDC audience Fulcio accepts when issuing signing certificates.
pub const SIGSTORE_AUDIENCE: &str = "sigstore";

/// Failure to sign a statement or obtain its verification material.
#[derive(Debug, Error)]
pub enum SigningError {
    #[error("Failed to generate the ephemeral signing key")]
    GenerateKey(#[source] rcgen::Error),
    #[error(transparent)]
    Fulcio(#[from] FulcioError),
    #[error("Failed to sign the DSSE envelope")]
    Sign(#[source] rcgen::Error),
    #[error(transparent)]
    Rekor(#[from] RekorError),
}

/// A signed in-toto statement and its Sigstore verification material.
pub struct SignedStatement {
    /// Base64-encoded bytes of the original statement.
    pub payload: String,
    /// Base64-encoded DER ECDSA signature over the DSSE pre-authentication encoding.
    pub signature: String,
    /// Base64-encoded DER of the Fulcio signing certificate.
    pub certificate: String,
    /// Rekor entry in Sigstore protobuf JSON format.
    pub transparency_entry: Value,
}

/// Sign an in-toto statement and record its DSSE envelope in Rekor.
///
/// - `client` is the HTTPS client for requests to Fulcio and Rekor, with redirects disabled.
/// - `token` is the raw OIDC JWT issued by the CI provider for the `sigstore`
///   audience. We send it to Fulcio as a bearer token to obtain a signing certificate.
/// - `statement` is the serialized in-toto statement as UTF-8 JSON. We use its exact bytes
///   as the DSSE payload and handle signing and base64 encoding here.
///
/// We check the certificate's public key and match the logged entry to our submission.
/// Consumers verify the certificate and the Rekor receipt against their own trust roots.
pub async fn sign_statement(
    client: &ClientWithMiddleware,
    token: &str,
    statement: &str,
) -> Result<SignedStatement, SigningError> {
    let token = SigstoreToken::parse(token)?;
    sign_with_services(client, fulcio::URL, rekor::URL, token, statement).await
}

async fn sign_with_services(
    client: &ClientWithMiddleware,
    fulcio_url: &str,
    rekor_url: &str,
    token: SigstoreToken,
    statement: &str,
) -> Result<SignedStatement, SigningError> {
    // Generate a fresh ECDSA P-256 key pair for this statement. The private key stays on the runner.
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(SigningError::GenerateKey)?;

    // Send the JWT and CSR to Fulcio, which binds the CI identity to our public key in a
    // certificate.
    let certificate = fulcio::request_certificate(client, fulcio_url, token, &key).await?;

    // Now that our public key is trusted by Fulcio, use the private key to sign the DSSE PAE
    // with the in-toto statement.
    let envelope = dsse::create_envelope(&key, statement)?;

    // Send Rekor the DSSE envelope and the certificate Fulcio issued for our public key.
    // Check that the returned entry matches our submission.
    let transparency_entry =
        rekor::submit_envelope(client, rekor_url, &envelope, &certificate).await?;

    // Return the signed payload and verification material for the caller to assemble the
    // attestation.
    let [signature] = envelope.signatures;
    Ok(SignedStatement {
        payload: envelope.payload,
        signature: signature.sig,
        certificate: BASE64_STANDARD.encode(certificate),
        transparency_entry,
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::{Arc, OnceLock};

    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
    use base64::Engine as _;
    use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
    use rcgen::{CertificateParams, CertificateSigningRequestParams, Issuer, KeyPair};
    use reqwest::Client;
    use reqwest_middleware::{ClientBuilder, RequestBuilder};
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};
    use x509_parser::parse_x509_certificate;

    use crate::{SigstoreToken, sign_with_services};

    /// Exercise [`sign_with_services`] end to end with local Fulcio and Rekor mocks.
    ///
    /// Fulcio issues a certificate for the key in our CSR. Rekor records our
    /// envelope and returns a conflict so we fetch the receipt by ID. We check the returned
    /// log entry and use the certificate to verify the DSSE signature over the original statement.
    #[tokio::test]
    async fn sign_with_services_end_to_end() -> Result<(), Box<dyn Error>> {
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
        // Model a retried POST: the entry exists, but its receipt must be fetched by ID.
        let stored_entry = Arc::new(OnceLock::<Value>::new());
        let saved_entry = stored_entry.clone();
        Mock::given(method("GET"))
            .and(path("/api/v1/log/entries/abcd"))
            .respond_with(move |_: &Request| {
                ResponseTemplate::new(200).set_body_json(saved_entry.get().expect("entry recorded"))
            })
            .expect(1)
            .mount(&server)
            .await;
        let receipt = stored_entry.clone();
        Mock::given(method("POST"))
            .and(header("x-test-client", "signer"))
            .and(path("/api/v1/log/entries"))
            .respond_with(move |request: &Request| {
                let request: Value = request.body_json().expect("Rekor request");
                let proposed = &request["spec"]["proposedContent"];
                let envelope = proposed["envelope"].as_str().expect("DSSE envelope");
                let parsed: Value = serde_json::from_str(envelope).expect("Valid envelope");
                assert_eq!(parsed["payloadType"], "application/vnd.in-toto+json");
                let statement = BASE64_STANDARD
                    .decode(parsed["payload"].as_str().expect("Signed statement"))
                    .expect("Base64 statement");
                let envelope_hash = hex::encode(Sha256::digest(envelope));
                let payload_hash = hex::encode(Sha256::digest(statement));
                let body = serde_json::to_vec(&json!({
                    "apiVersion": "0.0.1", "kind": "dsse", "spec": {
                        "envelopeHash": {"algorithm": "sha256", "value": envelope_hash},
                        "payloadHash": {"algorithm": "sha256", "value": payload_hash},
                        "signatures": [{
                            "signature": parsed["signatures"][0]["sig"],
                            "verifier": proposed["verifiers"][0],
                        }],
                    }
                }))
                .expect("Canonical entry");
                let entry = json!({
                    "body": BASE64_STANDARD.encode(&body), "integratedTime": 1_700_000_000,
                    "logID": hex::encode([0x12; 32]), "logIndex": 10,
                    "verification": {
                        "signedEntryTimestamp": "c2ln",
                        "inclusionProof": {
                            "rootHash": hex::encode([0x34; 32]), "logIndex": 0, "treeSize": 2,
                            "hashes": [hex::encode([0xab; 32])], "checkpoint": "test checkpoint\n",
                        }
                    }
                });
                stored_entry
                    .set(json!({"abcd": entry}))
                    .expect("single insertion");
                ResponseTemplate::new(409).insert_header("Location", "/api/v1/log/entries/abcd/")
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
        let signed = sign_with_services(
            &client,
            &format!("{}/api/v2/signingCert", server.uri()),
            &format!("{}/api/v1/log/entries", server.uri()),
            SigstoreToken::parse(&token)?,
            &statement,
        )
        .await?;

        // Check that the receipt survives conversion to Sigstore protobuf JSON.
        let entry = &receipt.get().expect("recorded entry")["abcd"];
        assert_eq!(
            signed.transparency_entry,
            json!({
                "canonicalizedBody": entry["body"],
                "inclusionPromise": {"signedEntryTimestamp": "c2ln"},
                "inclusionProof": {
                    "checkpoint": {"envelope": "test checkpoint\n"},
                    "hashes": ["q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s="],
                    "logIndex": "0",
                    "rootHash": BASE64_STANDARD.encode([0x34; 32]),
                    "treeSize": "2",
                },
                "integratedTime": "1700000000",
                "kindVersion": {"kind": "dsse", "version": "0.0.1"},
                "logId": {"keyId": BASE64_STANDARD.encode([0x12; 32])},
                "logIndex": "10",
            })
        );

        assert_eq!(
            BASE64_STANDARD.decode(signed.payload)?,
            statement.as_bytes()
        );
        let der = BASE64_STANDARD.decode(signed.certificate)?;
        let (_, cert) = parse_x509_certificate(&der)?;
        let signature = BASE64_STANDARD.decode(signed.signature)?;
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
