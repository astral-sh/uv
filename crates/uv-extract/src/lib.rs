pub use error::{Error, is_transport_error};
use regex::regex;
pub use sync::*;
use uv_preview::ZipBackend;
use uv_static::EnvVars;
use zip_codec::{DecodeError, DecodePolicy, ExtraFieldPolicy, ExtraHeaderId, ZipArchive};

mod archive_path;
pub mod dirhash;
mod error;
pub mod hash;
pub mod stream;
mod sync;
mod vendor;

static REPLACEMENT_CHARACTER: &str = "\u{FFFD}";

/// The decoder searches for the 22-byte end record before a possible ZIP comment.
pub(crate) const ZIP_SUFFIX_SIZE: u64 = 22 + u16::MAX as u64;

/// Select `async-zip` when validation is disabled because `zip-codec` always checks framing.
pub fn zip_reader_backend() -> ZipBackend {
    match ZipBackend::current() {
        ZipBackend::ZipCodec if insecure_no_validate() => ZipBackend::AsyncZip,
        backend => backend,
    }
}

/// Open a ZIP archive with uv's validation policy.
pub async fn open_zip<R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin>(
    reader: R,
) -> Result<ZipArchive<R>, DecodeError> {
    // Info-ZIP includes timestamps and ownership metadata in wheels such as PyTorch's.
    let fields = [
        ExtraHeaderId::ExtendedTimestamp,
        ExtraHeaderId::InfoZipOwnership,
    ];
    let policy =
        DecodePolicy::default().extra_field_policy(ExtraFieldPolicy::AllowListed(fields.into()));
    ZipArchive::open_with_policy(reader, policy).await
}

/// Validate that a given filename (e.g. reported by a ZIP archive's
/// local file entries or central directory entries) is "safe" to use.
///
/// "Safe" in this context doesn't refer to directory traversal
/// risk, but whether we believe that other ZIP implementations
/// handle the name correctly and consistently.
///
/// Specifically, we want to avoid names that:
///
/// - Contain *any* non-printable characters
/// - Are empty
///
/// In the future, we may also want to check for names that contain
/// leading/trailing whitespace, or names that are exceedingly long.
pub(crate) fn validate_archive_member_name(name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::EmptyFilename);
    }

    // Printable ASCII never matches \p{C}, so most wheels don't need the Unicode regex.
    if name.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        return Ok(());
    }

    match regex!(r"\p{C}").replace_all(name, REPLACEMENT_CHARACTER) {
        // No replacements mean no control characters.
        std::borrow::Cow::Borrowed(_) => Ok(()),
        std::borrow::Cow::Owned(sanitized) => Err(Error::UnacceptableFilename {
            filename: sanitized,
        }),
    }
}

/// Returns `true` if ZIP validation is disabled.
pub fn insecure_no_validate() -> bool {
    // TODO(charlie) Parse this in `EnvironmentOptions`.
    let Some(value) = std::env::var_os(EnvVars::UV_INSECURE_NO_ZIP_VALIDATION) else {
        return false;
    };
    let Some(value) = value.to_str() else {
        return false;
    };
    matches!(
        value.to_lowercase().as_str(),
        "y" | "yes" | "t" | "true" | "on" | "1"
    )
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    // Valid cases.
    #[test_case("normal.txt", true; "plain_file")]
    #[test_case("__init__.py", true; "dunder_file")]
    #[test_case("fine i guess.py", true; "spaces")]
    #[test_case("🌈.py", true; "emoji")]
    // Invalid cases.
    #[test_case("", false; "empty")]
    #[test_case("new\nline.py", false; "newline")]
    #[test_case("carriage\rreturn.py", false; "carriage_return")]
    #[test_case("tab\tcharacter.py", false; "tab")]
    #[test_case("null\0byte.py", false; "null")]
    #[test_case("control\x01code.py", false; "start_of_heading")]
    #[test_case("control\x02code.py", false; "start_of_text")]
    #[test_case("control\x03code.py", false; "end_of_text")]
    #[test_case("control\x04code.py", false; "end_of_transmission")]
    #[test_case("backspace\x08code.py", false; "backspace")]
    #[test_case("delete\x7fcode.py", false; "delete")]
    #[test_case("zero\u{200b}width.py", false; "zero_width_space")]
    fn test_validate_archive_member_name(name: &str, valid: bool) {
        assert_eq!(super::validate_archive_member_name(name).is_ok(), valid);
    }

    #[test]
    fn test_unacceptable_filename_error_replaces_control_characters() {
        let err = super::validate_archive_member_name("bad\nname").unwrap_err();
        match err {
            super::Error::UnacceptableFilename { filename } => {
                assert_eq!(filename, "bad�name");
            }
            _ => panic!("expected UnacceptableFilename error"),
        }
    }
}
