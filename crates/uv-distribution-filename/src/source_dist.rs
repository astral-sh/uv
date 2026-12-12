use std::fmt::{Display, Formatter};
use std::str::FromStr;

use crate::{SourceDistExtension, normalized_package_name_matches};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uv_normalize::{InvalidNameError, PackageName};
use uv_pep440::{Version, VersionParseError};

/// Note that this is a normalized and not an exact representation, keep the original string if you
/// need the latter.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    rkyv::Archive,
    rkyv::Deserialize,
    rkyv::Serialize,
)]
#[rkyv(derive(Debug))]
pub struct SourceDistFilename {
    pub name: PackageName,
    pub version: Version,
    pub extension: SourceDistExtension,
}

impl SourceDistFilename {
    /// No `FromStr` impl since we need to know the package name to be able to reasonable parse
    /// these (consider e.g. `a-1-1.zip`)
    pub fn parse(
        filename: &str,
        extension: SourceDistExtension,
        package_name: &PackageName,
    ) -> Result<Self, SourceDistFilenameError> {
        // Drop the extension (e.g., given `tar.gz`, drop `.tar.gz`).
        if filename.len() <= extension.name().len() + 1 {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Extension,
            });
        }

        let Some(stem) = filename.get(..filename.len() - (extension.name().len() + 1)) else {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Extension,
            });
        };

        let package_name_len = package_name.as_ref().len();
        if stem.len() <= package_name_len + "-".len() {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Filename(package_name.clone()),
            });
        }
        let (Some(actual_package_name), Some(version)) = (
            stem.get(..package_name_len),
            stem.get(package_name_len..)
                .and_then(|suffix| suffix.strip_prefix('-')),
        ) else {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Filename(package_name.clone()),
            });
        };
        if !normalized_package_name_matches(actual_package_name, package_name) {
            PackageName::from_str(actual_package_name).map_err(|err| SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::PackageName(err),
            })?;
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Filename(package_name.clone()),
            });
        }

        let version = Version::from_str(version).map_err(|err| SourceDistFilenameError {
            filename: filename.to_string(),
            kind: SourceDistFilenameErrorKind::Version(err),
        })?;

        Ok(Self {
            name: package_name.clone(),
            version,
            extension,
        })
    }

    /// Like [`SourceDistFilename::parse`], but without knowing the package name.
    ///
    /// Source dist filenames can be ambiguous, e.g. `a-1-1.tar.gz`. Without knowing the package name, we assume that
    /// source dist filename version doesn't contain minus (the version is normalized).
    pub fn parsed_normalized_filename(filename: &str) -> Result<Self, SourceDistFilenameError> {
        let Ok(extension) = SourceDistExtension::from_path(filename) else {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Extension,
            });
        };

        // Drop the extension (e.g., given `tar.gz`, drop `.tar.gz`).
        if filename.len() <= extension.name().len() + 1 {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Extension,
            });
        }

        let stem = &filename[..(filename.len() - (extension.name().len() + 1))];

        let Some((package_name, version)) = stem.rsplit_once('-') else {
            return Err(SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::Minus,
            });
        };
        let package_name =
            PackageName::from_str(package_name).map_err(|err| SourceDistFilenameError {
                filename: filename.to_string(),
                kind: SourceDistFilenameErrorKind::PackageName(err),
            })?;

        // We checked the length above
        let version = Version::from_str(version).map_err(|err| SourceDistFilenameError {
            filename: filename.to_string(),
            kind: SourceDistFilenameErrorKind::Version(err),
        })?;

        Ok(Self {
            name: package_name,
            version,
            extension,
        })
    }
}

impl Display for SourceDistFilename {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}-{}.{}",
            self.name.as_dist_info_name(),
            self.version,
            self.extension
        )
    }
}

#[derive(Error, Debug, Clone)]
pub struct SourceDistFilenameError {
    filename: String,
    kind: SourceDistFilenameErrorKind,
}

impl Display for SourceDistFilenameError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Failed to parse source distribution filename `{}`: {}",
            self.filename, self.kind
        )
    }
}

#[derive(Error, Debug, Clone)]
enum SourceDistFilenameErrorKind {
    #[error("Name doesn't start with package name {0}")]
    Filename(PackageName),
    #[error("File extension is invalid")]
    Extension,
    #[error("Version section is invalid")]
    Version(#[from] VersionParseError),
    #[error(transparent)]
    PackageName(#[from] InvalidNameError),
    #[error("Missing name-version separator")]
    Minus,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use test_case::test_case;

    use uv_normalize::PackageName;

    use crate::{SourceDistExtension, SourceDistFilename, extension::LegacySourceDistExtension};

    /// Only test already normalized names since the parsing is lossy
    ///
    /// <https://packaging.python.org/en/latest/specifications/source-distribution-format/#source-distribution-file-name>
    /// <https://packaging.python.org/en/latest/specifications/binary-distribution-format/#escaping-and-unicode>
    #[test_case("foo_lib-1.2.3.zip"; "zip")]
    #[test_case("foo_lib-1.2.3a3.zip"; "prerelease_zip")]
    #[test_case("foo_lib-1.2.3.tar.gz"; "tar_gz")]
    #[test_case("foo_lib-1.2.3.tar.bz2"; "tar_bz2")]
    #[test_case("foo_lib-1.2.3.tar.zst"; "tar_zst")]
    #[test_case("foo_lib-1.2.3.tar.xz"; "tar_xz")]
    #[test_case("foo_lib-1.2.3.tar.lz"; "tar_lz")]
    #[test_case("foo_lib-1.2.3.tar.lzma"; "tar_lzma")]
    #[test_case("foo_lib-1.2.3.tgz"; "tgz")]
    #[test_case("foo_lib-1.2.3.tbz"; "tbz")]
    #[test_case("foo_lib-1.2.3.tlz"; "tlz")]
    #[test_case("foo_lib-1.2.3.txz"; "txz")]
    fn roundtrip(normalized: &str) {
        let ext = SourceDistExtension::from_path(normalized).unwrap();
        assert_eq!(
            SourceDistFilename::parse(normalized, ext, &PackageName::from_str("foo_lib").unwrap())
                .unwrap()
                .to_string(),
            normalized
        );
    }

    #[test_case("b-1.2.3.zip"; "wrong_name")]
    #[test_case("aX1.2.3.zip"; "missing_separator")]
    #[test_case("a-1.2.3-gamma.3.zip"; "invalid_version")]
    fn errors(invalid: &str) {
        let ext = SourceDistExtension::from_path(invalid).unwrap();
        assert!(
            SourceDistFilename::parse(invalid, ext, &PackageName::from_str("a").unwrap()).is_err()
        );
    }

    #[test_case("é-1.2.3.zip", SourceDistExtension::Legacy(LegacySourceDistExtension::Zip); "non_ascii_name")]
    #[test_case("aé1.2.3.zip", SourceDistExtension::Legacy(LegacySourceDistExtension::Zip); "non_ascii_separator")]
    #[test_case("é-1.zip", SourceDistExtension::TarGz; "extension_mismatch")]
    fn malformed_non_ascii(filename: &str, extension: SourceDistExtension) {
        let package_name = PackageName::from_str("a").unwrap();
        assert!(SourceDistFilename::parse(filename, extension, &package_name).is_err());
    }

    #[test_case("foo-bar-1.2.3.zip"; "dash")]
    #[test_case("foo_bar-1.2.3.zip"; "underscore")]
    #[test_case("foo.bar-1.2.3.zip"; "dot")]
    #[test_case("Foo.Bar-1.2.3.zip"; "uppercase_dot")]
    fn normalized_package_name(filename: &str) {
        let package_name = PackageName::from_str("foo-bar").unwrap();
        assert_eq!(
            SourceDistFilename::parse(
                filename,
                SourceDistExtension::Legacy(LegacySourceDistExtension::Zip),
                &package_name
            )
            .unwrap()
            .name,
            package_name
        );
    }

    #[test]
    fn name_too_long() {
        assert!(
            SourceDistFilename::parse(
                "foo.zip",
                SourceDistExtension::Legacy(LegacySourceDistExtension::Zip),
                &PackageName::from_str("foo-lib").unwrap()
            )
            .is_err()
        );
    }
}
