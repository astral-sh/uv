use reqwest_middleware::ClientWithMiddleware;
use serde_json::{Value, json};
use thiserror::Error;
use uv_pypi_types::HashDigest;
use uv_sigstore::{SIGSTORE_AUDIENCE, sign_statement};

use crate::trusted_publishing::{TrustedPublishingError, get_oidc_token};

#[derive(Debug, Error)]
pub enum AttestationError {
    #[error("Failed to obtain an OIDC token for the `sigstore` audience")]
    SigningIdentity(#[from] Box<TrustedPublishingError>),
    #[error("There is no OIDC token for the `sigstore` audience")]
    MissingSigningIdentity,
    #[error(transparent)]
    Signing(#[from] uv_sigstore::SigningError),
}

pub(super) async fn generate_attestation(
    client: &ClientWithMiddleware,
    filename: &str,
    sha256: &HashDigest,
) -> Result<Value, AttestationError> {
    let token = get_oidc_token(SIGSTORE_AUDIENCE, client)
        .await
        .map_err(Box::new)?
        .ok_or(AttestationError::MissingSigningIdentity)?;
    let statement = publish_statement(filename, sha256.digest());
    let signed = sign_statement(client, token.reveal(), &statement).await?;
    // https://packaging.python.org/specifications/index-hosted-attestations/#attestation-objects
    Ok(json!({
        "version": 1,
        "verification_material": {
            "certificate": signed.certificate,
            "transparency_entries": [signed.transparency_entry],
        },
        "envelope": {
            "statement": signed.payload,
            "signature": signed.signature,
        },
    }))
}

/// Build the in-toto statement for a [PyPI Publish attestation].
///
/// The subject uses the filename and SHA-256 digest sent in the upload. The signing identity
/// on the certificate identifies the Trusted Publisher, so the predicate needs no additional claims.
///
/// [PyPI Publish attestation]: https://docs.pypi.org/attestations/publish/v1/
fn publish_statement(filename: &str, sha256: &str) -> String {
    json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{ "name": filename, "digest": { "sha256": sha256 } }],
        "predicateType": "https://docs.pypi.org/attestations/publish/v1",
        "predicate": {},
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::publish_statement;

    #[test]
    fn publish_statement_subject() -> Result<(), serde_json::Error> {
        let statement = publish_statement(
            "Example_Pkg-1.0-py3-none-any.whl",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
        let statement: serde_json::Value = serde_json::from_str(&statement)?;
        insta::assert_json_snapshot!(statement, @r#"
        {
          "_type": "https://in-toto.io/Statement/v1",
          "predicate": {},
          "predicateType": "https://docs.pypi.org/attestations/publish/v1",
          "subject": [
            {
              "digest": {
                "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
              },
              "name": "Example_Pkg-1.0-py3-none-any.whl"
            }
          ]
        }
        "#);
        Ok(())
    }
}
