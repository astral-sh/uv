mod build_requires;
mod metadata10;
mod metadata23;
mod metadata_resolver;
mod pyproject_toml;
mod requires_dist;

use std::borrow::Cow;
use std::convert::Infallible;
use std::fmt::{self, Display};
use std::path::Path;
use std::str::{FromStr, Utf8Error};

use astral_mail_headers::{DecodeError, Message};
use thiserror::Error;

use uv_macros::DebugNoInline;
use uv_normalize::{InvalidNameError, PackageName};
use uv_pep440::{Version, VersionParseError, VersionSpecifiersParseError};
use uv_pep508::{Pep508Error, Pep508Url, Requirement};

use crate::{LenientRequirement, VerbatimParsedUrl};

pub use build_requires::BuildRequires;
pub use metadata_resolver::ResolutionMetadata;
pub use metadata10::Metadata10;
pub use metadata23::{Keywords, Metadata23, ProjectUrls};
pub use pyproject_toml::PyProjectToml;
pub use requires_dist::RequiresDist;

/// <https://github.com/PyO3/python-pkginfo-rs/blob/d719988323a0cfea86d4737116d7917f30e819e2/src/error.rs>
///
/// The error type
#[derive(Error, DebugNoInline)]
pub enum MetadataError {
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error("Invalid `pyproject.toml`")]
    InvalidPyprojectTomlSyntax(#[source] toml_edit::TomlError),
    #[error(transparent)]
    InvalidPyprojectTomlSchema(toml_edit::de::Error),
    #[error(
        "`pyproject.toml` is using the `[project]` table, but the required `project.name` field is not set"
    )]
    MissingName,
    #[error("Metadata field {0} not found")]
    FieldNotFound(&'static str),
    #[error("Invalid version: {0}")]
    Pep440VersionError(VersionParseError),
    #[error(transparent)]
    Pep440Error(#[from] VersionSpecifiersParseError),
    #[error(transparent)]
    Pep508Error(#[from] Box<Pep508Error<VerbatimParsedUrl>>),
    #[error(transparent)]
    InstalledRequirement(#[from] Box<Pep508Error<IgnoredUrl>>),
    #[error(transparent)]
    InvalidName(#[from] InvalidNameError),
    #[error("Invalid `Metadata-Version` field: {0}")]
    InvalidMetadataVersion(String),
    #[error("`Import-Name` and `Import-Namespace` must not both contain `{0}`")]
    DuplicateImportName(String),
    #[error("Reading metadata from `PKG-INFO` requires Metadata 2.2 or later (found: {0})")]
    UnsupportedMetadataVersion(String),
    #[error("The following field was marked as dynamic: {0}")]
    DynamicField(&'static str),
    #[error(
        "The project uses Poetry's syntax to declare its dependencies, despite including a `project` table in `pyproject.toml`"
    )]
    PoetrySyntax,
    #[error("Failed to read `requires.txt` contents")]
    RequiresTxtContents(#[from] std::io::Error),
    #[error("The description is not valid utf-8")]
    DescriptionEncoding(#[source] Utf8Error),
}

impl From<Pep508Error<VerbatimParsedUrl>> for MetadataError {
    fn from(error: Pep508Error<VerbatimParsedUrl>) -> Self {
        Self::Pep508Error(Box::new(error))
    }
}

/// A direct reference whose target is irrelevant to the dependency graph.
#[derive(Debug)]
pub struct IgnoredUrl;

impl Pep508Url for IgnoredUrl {
    type Err = Infallible;

    fn parse_url(_url: &str, _working_dir: Option<&Path>) -> Result<Self, Self::Err> {
        Ok(Self)
    }

    fn displayable_with_credentials(&self) -> impl Display {
        self
    }
}

impl Display for IgnoredUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<ignored>")
    }
}

/// Read the `Requires-Dist` headers, ignoring the targets of direct references.
pub fn parse_requires_dist(
    content: &[u8],
) -> Result<Box<[Requirement<IgnoredUrl>]>, MetadataError> {
    let headers = Headers::parse(content);
    // Distinguish invalid metadata from a distribution with no requirements.
    headers.name_and_version()?;
    headers.requires_dist()
}

/// The headers of a distribution metadata file.
#[derive(Debug)]
struct Headers<'a> {
    message: Message<'a>,
}

impl<'a> Headers<'a> {
    /// Parse the headers from the given metadata file content.
    fn parse(content: &'a [u8]) -> Self {
        Self {
            message: Message::parse(content),
        }
    }

    fn name_and_version(&self) -> Result<(PackageName, Version), MetadataError> {
        let name = PackageName::from_owned(
            self.get_first_value("Name")?
                .ok_or(MetadataError::FieldNotFound("Name"))?,
        )?;
        let version = Version::from_str(
            &self
                .get_first_value("Version")?
                .ok_or(MetadataError::FieldNotFound("Version"))?,
        )
        .map_err(MetadataError::Pep440VersionError)?;
        Ok((name, version))
    }

    fn requires_dist<T: Pep508Url>(&self) -> Result<Box<[Requirement<T>]>, MetadataError>
    where
        MetadataError: From<Box<Pep508Error<T>>>,
    {
        self.get_all_values("Requires-Dist")?
            .map(|value| {
                LenientRequirement::from_str(&value)
                    .map(Requirement::from)
                    .map_err(|err| MetadataError::from(Box::new(err)))
            })
            .collect()
    }

    /// Return the first value associated with the header with the given name.
    fn get_first_value(&self, name: &str) -> Result<Option<String>, DecodeError> {
        self.message
            .first(name)
            .map(|header| header.decoded_value().map(Cow::into_owned))
            .transpose()
            .map(|value| value.filter(|value| value != "UNKNOWN"))
    }

    /// Return all values associated with the header with the given name.
    fn get_all_values(&self, name: &str) -> Result<impl Iterator<Item = String>, DecodeError> {
        let values = self
            .message
            .all(name)
            .map(|header| header.decoded_value().map(Cow::into_owned))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(values.into_iter().filter(|value| value != "UNKNOWN"))
    }
}

/// Parse a `Metadata-Version` field into a (major, minor) tuple.
fn parse_version(metadata_version: &str) -> Result<(u8, u8), MetadataError> {
    let (major, minor) = metadata_version
        .split_once('.')
        .ok_or_else(|| MetadataError::InvalidMetadataVersion(metadata_version.to_string()))?;
    let major = major
        .parse::<u8>()
        .map_err(|_| MetadataError::InvalidMetadataVersion(metadata_version.to_string()))?;
    let minor = minor
        .parse::<u8>()
        .map_err(|_| MetadataError::InvalidMetadataVersion(metadata_version.to_string()))?;
    Ok((major, minor))
}
