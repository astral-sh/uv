//! Prepare the certificate signing request for Fulcio.

use rcgen::{CertificateParams, DistinguishedName, KeyPair, PublicKeyData as _};
use thiserror::Error;

pub(super) struct CertificateSigningRequest {
    pub(super) pem: String,
    pub(super) public_key: Vec<u8>,
}

pub(super) fn create_certificate_signing_request(
    key: &KeyPair,
) -> Result<CertificateSigningRequest, FulcioError> {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    let pem = params
        .serialize_request(key)
        .and_then(|request| request.pem())
        .map_err(FulcioError::CertificateRequest)?;
    Ok(CertificateSigningRequest {
        pem,
        public_key: key.subject_public_key_info(),
    })
}

/// Failure to obtain a signing certificate from Fulcio for the ephemeral key.
#[derive(Debug, Error)]
pub(super) enum FulcioError {
    #[error("Failed to construct the Fulcio certificate signing request")]
    CertificateRequest(#[source] rcgen::Error),
}
