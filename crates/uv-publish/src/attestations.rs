use serde_json::json;

/// Build the in-toto statement for a [PyPI Publish attestation].
///
/// The subject uses the filename and SHA-256 digest sent in the upload. The signing identity
/// on the certificate identifies the Trusted Publisher, so the predicate needs no additional claims.
///
/// [PyPI Publish attestation]: https://docs.pypi.org/attestations/publish/v1/
pub(super) fn publish_statement(filename: &str, sha256: &str) -> String {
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
