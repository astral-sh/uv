use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use reqwest_middleware::ClientWithMiddleware;
use serde_json::{Value, json};
use thiserror::Error;
use uv_pypi_types::HashDigest;
use uv_sigstore::{SIGSTORE_AUDIENCE, sign_statement};

use crate::trusted_publishing::{TrustedPublishingError, get_oidc_token};

const PYPI_PUBLISH_V1: &str = "https://docs.pypi.org/attestations/publish/v1";

#[derive(Debug, Error)]
pub enum AttestationError {
    #[error("Failed to obtain an OIDC token for the `sigstore` audience")]
    SigningIdentity(#[from] Box<TrustedPublishingError>),
    #[error("There is no OIDC token for the `sigstore` audience")]
    MissingSigningIdentity,
    #[error(transparent)]
    Signing(#[from] uv_sigstore::SigningError),
}

/// Warehouse accepts at most one attestation per predicate type. Leave validation to the index.
pub(super) fn is_publish_attestation(attestation: &Value) -> bool {
    let Some(encoded) = attestation
        .pointer("/envelope/statement")
        .and_then(Value::as_str)
    else {
        return false;
    };
    // gh-action-pypi-publish v1.10.0 used Pydantic 2.7.1, which wrapped base64 at 76 columns.
    // https://github.com/pypa/gh-action-pypi-publish/blob/v1.10.0/requirements/runtime.txt#L76
    let encoded: String = encoded.split_ascii_whitespace().collect();
    let Ok(statement) = BASE64_STANDARD.decode(encoded) else {
        return false;
    };
    serde_json::from_slice::<Value>(&statement)
        .is_ok_and(|statement| statement["predicateType"] == PYPI_PUBLISH_V1)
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
        "predicateType": PYPI_PUBLISH_V1,
        "predicate": {},
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::prelude::BASE64_STANDARD;
    use serde_json::json;

    use super::{is_publish_attestation, publish_statement};

    #[test]
    fn recognizes_existing_publish_attestation() {
        let publish = BASE64_STANDARD
            .encode(br#"{"predicateType":"https://docs.pypi.org/attestations/publish/v1"}"#);
        // Some sidecars wrap the base64 statement at 76 columns.
        let (first, rest) = publish.split_at(76);
        assert!(is_publish_attestation(&json!({"envelope": {
            "statement": format!("{first}\n{rest}\n")
        }})));

        let slsa = BASE64_STANDARD.encode(br#"{"predicateType":"https://slsa.dev/provenance/v1"}"#);
        assert!(!is_publish_attestation(
            &json!({"envelope": {"statement": slsa}})
        ));
    }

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
