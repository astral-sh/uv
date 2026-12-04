//! Sign in-toto statements with Fulcio and record their DSSE envelopes in Rekor.
//!
//! Fulcio binds the CI identity to an ephemeral public key. The corresponding private key
//! signs the exact statement bytes, and Rekor records the signature and the certificate.
//! Its signed integration time lets a verifier establish when the short-lived certificate
//! was used, even after it expires.

// Exercise the signing steps internally until the complete signing API is available.
#![cfg(test)]

use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256};
use thiserror::Error;

/// Failure to sign a statement or obtain its verification material.
#[derive(Debug, Error)]
enum SigningError {
    #[error("Failed to generate the ephemeral signing key")]
    GenerateKey(#[source] rcgen::Error),
}

fn sign_with_services() -> Result<KeyPair, SigningError> {
    // Generate a fresh ECDSA P-256 key pair for this statement. The private key stays on the runner.
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(SigningError::GenerateKey)?;

    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use rcgen::PKCS_ECDSA_P256_SHA256;

    use crate::sign_with_services;

    #[test]
    fn sign_with_services_generates_a_fresh_key() -> Result<(), Box<dyn Error>> {
        let key = sign_with_services()?;
        assert_eq!(key.algorithm(), &PKCS_ECDSA_P256_SHA256);
        assert_ne!(key.public_key_raw(), sign_with_services()?.public_key_raw());
        Ok(())
    }
}
