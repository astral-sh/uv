//! Sign the in-toto statement and encode it in a DSSE envelope.

use base64::{Engine as _, prelude::BASE64_STANDARD};
use rcgen::{KeyPair, SigningKey as _};
use serde::Serialize;

use crate::SigningError;

/// Keep the receipt checks tied to the exact DSSE envelope submitted to Rekor.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SignedEnvelope {
    #[serde(skip)]
    pub(super) statement: String,
    pub(super) payload: String,
    pub(super) payload_type: &'static str,
    pub(super) signatures: [Signature; 1],
}

#[derive(Serialize)]
pub(super) struct Signature {
    pub(super) sig: String,
}

pub(super) fn create_envelope(
    key: &KeyPair,
    statement: &str,
) -> Result<SignedEnvelope, SigningError> {
    // DSSE signs the payload type and the exact payload bytes, each prefixed with its byte length.
    let pae = format!(
        "DSSEv1 28 application/vnd.in-toto+json {} {}",
        statement.len(),
        statement
    );
    let signed = key.sign(pae.as_bytes()).map_err(SigningError::Sign)?;
    let signature = BASE64_STANDARD.encode(signed);
    let payload = BASE64_STANDARD.encode(statement);
    Ok(SignedEnvelope {
        statement: statement.to_owned(),
        payload,
        payload_type: "application/vnd.in-toto+json",
        signatures: [Signature { sig: signature }],
    })
}
