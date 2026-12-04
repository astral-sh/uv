//! Sign in-toto statements with Fulcio and record their DSSE envelopes in Rekor.
//!
//! Fulcio binds the CI identity to an ephemeral public key. The corresponding private key
//! signs the exact statement bytes, and Rekor records the signature and the certificate.
//! Its signed integration time lets a verifier establish when the short-lived certificate
//! was used, even after it expires.

// Exercise the signing steps internally until the complete signing API is available.
#![cfg(test)]

mod fulcio;

use rcgen::{CertificateSigningRequest, KeyPair, PKCS_ECDSA_P256_SHA256};
use thiserror::Error;

use fulcio::FulcioError;

/// Failure to sign a statement or obtain its verification material.
#[derive(Debug, Error)]
enum SigningError {
    #[error("Failed to generate the ephemeral signing key")]
    GenerateKey(#[source] rcgen::Error),
    #[error(transparent)]
    Fulcio(#[from] FulcioError),
}

fn sign_with_services() -> Result<(KeyPair, CertificateSigningRequest), SigningError> {
    // Generate a fresh ECDSA P-256 key pair for this statement. The private key stays on the runner.
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(SigningError::GenerateKey)?;

    // Put our public key in the Certificate Signing Request (CSR) and sign the request
    // with our private key.
    //
    // Fulcio requires proof that we hold the private key. Signing the CSR provides that proof.
    let csr = fulcio::create_certificate_signing_request(&key)?;

    Ok((key, csr))
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use rcgen::{CertificateSigningRequestParams, PublicKeyData as _};

    use crate::sign_with_services;

    #[test]
    fn sign_with_services_signs_a_certificate_request() -> Result<(), Box<dyn Error>> {
        let (key, csr) = sign_with_services()?;
        let request = CertificateSigningRequestParams::from_der(csr.der())?;
        assert_eq!(
            request.public_key.subject_public_key_info(),
            key.subject_public_key_info()
        );
        Ok(())
    }
}
