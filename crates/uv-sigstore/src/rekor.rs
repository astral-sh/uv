//! Submit a DSSE envelope to Rekor v1 and encode its inclusion evidence as Sigstore protobuf JSON.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use hex::FromHex as _;
use itertools::Itertools as _;
use reqwest::{StatusCode, header::LOCATION};
use reqwest_middleware::ClientWithMiddleware;
use rustls_pki_types::CertificateDer;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::dsse::SignedEnvelope;
use crate::http_status::{HttpStatusError, Service};

// PyPI verifies Rekor v1 entries with an integrated timestamp.
// See <https://github.com/pypi/pypi-attestations/issues/147>.
pub(super) const URL: &str = "https://rekor.sigstore.dev/api/v1/log/entries";

pub(super) async fn submit_envelope(
    client: &ClientWithMiddleware,
    url: &str,
    envelope: &SignedEnvelope,
    certificate: &CertificateDer<'_>,
) -> Result<Value, RekorError> {
    // Send only the validated leaf. The logged verifier must match its canonical PEM bytes.
    let pem = pem_rfc7468::encode_string("CERTIFICATE", pem_rfc7468::LineEnding::LF, certificate)?;
    let envelope_json = serde_json::to_string(envelope).map_err(RekorError::Envelope)?;
    let mut response = client
        .post(url)
        .json(&json!({
            "apiVersion": "0.0.1",
            "kind": "dsse",
            "spec": {"proposedContent": {
                "envelope": envelope_json,
                "verifiers": [BASE64_STANDARD.encode(&pem)],
            }}
        }))
        .send()
        .await
        .map_err(RekorError::Request)?;
    // A retry can race a successful insertion whose response was lost. Use only the entry ID
    // from Location so the lookup stays on our configured Rekor endpoint.
    if response.status() == StatusCode::CONFLICT
        && let Some(id) = response
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .and_then(|location| location.trim_end_matches('/').rsplit('/').next())
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        // Rekor can report a conflict while the entry is still queued. Like sigstore-python,
        // we fetch it once and propagate a 404 if the log has yet to integrate it.
        response = client
            .get(format!("{url}/{id}"))
            .send()
            .await
            .map_err(|source| RekorError::Lookup {
                id: id.to_owned(),
                source,
            })?;
    }
    if !response.status().is_success() {
        return Err(RekorError::Status(
            HttpStatusError::from_response(Service::Rekor, response, None).await,
        ));
    }
    let entries: BTreeMap<String, LogEntry> =
        response.json().await.map_err(RekorError::Response)?;
    let entry = entries
        .into_values()
        .exactly_one()
        .map_err(|entries| RekorError::EntryCount(entries.len()))?;
    // Check that the entry describes our submission. PyPI verifies the signed timestamp,
    // checkpoint, and inclusion proof against its own trust roots before accepting the upload.
    // Repeating that verification here adds no security for PyPI uploads.
    let body = BASE64_STANDARD
        .decode(&entry.body)
        .map_err(|err| RekorError::Base64("body", err))?;
    check_body(&body, envelope, &envelope_json, &pem)?;
    let proof = entry.verification.inclusion_proof;
    let hashes = proof
        .hashes
        .iter()
        .map(|hash| base64_digest(hash))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| RekorError::Hex("verification.inclusionProof.hashes", err))?;
    let log_id = base64_digest(&entry.log_id).map_err(|err| RekorError::Hex("logID", err))?;
    let root_hash = base64_digest(&proof.root_hash)
        .map_err(|err| RekorError::Hex("verification.inclusionProof.rootHash", err))?;

    // The legacy API uses hexadecimal hashes and integer indices. Sigstore's protobuf JSON
    // uses base64 bytes and decimal strings for int64 fields.
    Ok(json!({
        "logIndex": entry.log_index.to_string(),
        "logId": {"keyId": log_id},
        "kindVersion": {"kind": "dsse", "version": "0.0.1"},
        "integratedTime": entry.integrated_time.to_string(),
        "inclusionPromise": {"signedEntryTimestamp": entry.verification.signed_entry_timestamp},
        "inclusionProof": {
            "logIndex": proof.log_index.to_string(),
            "treeSize": proof.tree_size.to_string(),
            "rootHash": root_hash,
            "hashes": hashes,
            "checkpoint": {"envelope": proof.checkpoint},
        },
        "canonicalizedBody": entry.body,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogEntry {
    body: String,
    integrated_time: i64,
    #[serde(rename = "logID")]
    log_id: String,
    log_index: u64,
    verification: Verification,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Verification {
    signed_entry_timestamp: String,
    inclusion_proof: InclusionProof,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InclusionProof {
    log_index: u64,
    tree_size: u64,
    root_hash: String,
    hashes: Vec<String>,
    checkpoint: String,
}

fn base64_digest(digest: &str) -> Result<String, hex::FromHexError> {
    let bytes = <[u8; 32]>::from_hex(digest)?;
    Ok(BASE64_STANDARD.encode(bytes))
}

/// Match the log's canonical entry to the bytes submitted for signing.
fn check_body(
    body: &[u8],
    envelope: &SignedEnvelope,
    envelope_json: &str,
    pem: &str,
) -> Result<(), RekorError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CanonicalEntry {
        kind: String,
        api_version: String,
        spec: DsseSpec,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DsseSpec {
        envelope_hash: EntryHash,
        payload_hash: EntryHash,
        signatures: [LoggedSignature; 1],
    }

    #[derive(Deserialize)]
    struct EntryHash {
        algorithm: String,
        value: String,
    }

    #[derive(Deserialize)]
    struct LoggedSignature {
        signature: String,
        verifier: String,
    }

    let entry: CanonicalEntry = serde_json::from_slice(body).map_err(RekorError::Entry)?;
    check_field("kind", "dsse", &entry.kind)?;
    check_field("apiVersion", "0.0.1", &entry.api_version)?;
    let envelope_hash = entry.spec.envelope_hash;
    check_field(
        "spec.envelopeHash.algorithm",
        "sha256",
        &envelope_hash.algorithm,
    )?;
    check_field(
        "spec.envelopeHash.value",
        &hex::encode(Sha256::digest(envelope_json)),
        &envelope_hash.value,
    )?;
    let payload_hash = entry.spec.payload_hash;
    check_field(
        "spec.payloadHash.algorithm",
        "sha256",
        &payload_hash.algorithm,
    )?;
    check_field(
        "spec.payloadHash.value",
        &hex::encode(Sha256::digest(&envelope.statement)),
        &payload_hash.value,
    )?;
    let [logged] = entry.spec.signatures;
    let verifier = BASE64_STANDARD
        .decode(logged.verifier)
        .map_err(|err| RekorError::Base64("spec.signatures[0].verifier", err))?;
    let [signature] = &envelope.signatures;
    if logged.signature != signature.sig {
        return Err(RekorError::SignatureMismatch);
    }
    if verifier != pem.as_bytes() {
        return Err(RekorError::VerifierMismatch {
            expected: hex::encode(Sha256::digest(pem)),
            actual: hex::encode(Sha256::digest(verifier)),
        });
    }
    Ok(())
}

fn check_field(field: &'static str, expected: &str, actual: &str) -> Result<(), RekorError> {
    if actual != expected {
        return Err(RekorError::Mismatch {
            field,
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        });
    }
    Ok(())
}

/// An error submitting a DSSE envelope to Rekor or processing its receipt.
#[derive(Debug, Error)]
pub enum RekorError {
    #[error("Failed to encode the Fulcio certificate as PEM for Rekor")]
    CertificateEncoding(#[from] pem_rfc7468::Error),
    #[error("Failed to serialize the DSSE envelope")]
    Envelope(#[source] serde_json::Error),
    #[error("Failed to submit entry to Rekor")]
    Request(#[source] reqwest_middleware::Error),
    #[error("Failed to retrieve existing Rekor entry {id}")]
    Lookup {
        id: String,
        #[source]
        source: reqwest_middleware::Error,
    },
    #[error(transparent)]
    Status(HttpStatusError),
    #[error("Invalid Rekor response")]
    Response(#[source] reqwest::Error),
    #[error("Expected one Rekor entry, got {0}")]
    EntryCount(usize),
    #[error("Invalid Rekor DSSE entry")]
    Entry(#[source] serde_json::Error),
    #[error("Invalid hexadecimal digest in `{0}` in Rekor response")]
    Hex(&'static str, #[source] hex::FromHexError),
    #[error("Invalid base64 in `{0}` in Rekor response")]
    Base64(&'static str, #[source] base64::DecodeError),
    #[error("Unexpected `{field}` in Rekor entry: expected {expected:?}, got {actual:?}")]
    Mismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },
    #[error("Rekor returned a different signature in `spec.signatures[0].signature`")]
    SignatureMismatch,
    #[error(
        "Rekor returned a different certificate in `spec.signatures[0].verifier`: \
         expected PEM SHA-256 {expected}, got {actual}"
    )]
    VerifierMismatch { expected: String, actual: String },
}
