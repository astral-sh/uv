//! Prepare the certificate signing request for Fulcio.

use rcgen::{CertificateParams, CertificateSigningRequest, DistinguishedName, KeyPair};
use thiserror::Error;

pub(super) fn create_certificate_signing_request(
    key: &KeyPair,
) -> Result<CertificateSigningRequest, FulcioError> {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params
        .serialize_request(key)
        .map_err(FulcioError::CertificateRequest)
}

/// Failure to obtain a signing certificate from Fulcio for the ephemeral key.
#[derive(Debug, Error)]
pub(super) enum FulcioError {
    #[error("Failed to construct the Fulcio certificate signing request")]
    CertificateRequest(#[source] rcgen::Error),
}
