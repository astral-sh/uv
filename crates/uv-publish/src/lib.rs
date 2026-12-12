mod attestations;
mod trusted_publishing;

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::fmt::Display;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, io};

use fs_err::tokio::File;
use futures::TryStreamExt;
use glob::{GlobError, PatternError, glob};
use itertools::Itertools;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, InvalidHeaderValue, LOCATION, ToStrError,
};
use reqwest::multipart::{Form, Part};
use reqwest::{Body, Response, StatusCode};
use reqwest_middleware::ClientWithMiddleware;
use reqwest_retry::RetryError;
use reqwest_retry::policies::ExponentialBackoff;
use rustc_hash::FxHashMap;
use serde::Deserialize;
use tar_codec::{Archive as _, Member, MemberPayload as _, TarArchive};
use thiserror::Error;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;
use tracing::{Level, debug, enabled, trace, warn};

use uv_auth::{Credentials, CredentialsPrompt, CredentialsPromptError, Realm};
use uv_cache::{Cache, Refresh};
use uv_client::{
    BaseClient, ClientBuildError, DEFAULT_MAX_REDIRECTS, MetadataFormat, OwnedArchive,
    ProblemDetails, RegistryClientBuilder, RequestBuilder, RetryParsingError, RetryState,
    is_media_type,
};
use uv_configuration::{Attestations, KeyringProviderType, TrustedPublishing};
use uv_distribution_filename::{DistFilename, SourceDistExtension, SourceDistFilename};
use uv_distribution_types::{IndexCapabilities, IndexUrl};
use uv_errors::{Diagnostic, Info};
use uv_extract::hash::Hasher;
use uv_fs::{ProgressReader, Simplified};
use uv_metadata::read_archive_metadata;
use uv_pypi_types::{HashAlgorithm, HashDigest, Metadata23, MetadataError};
use uv_redacted::{SafeUrl, SafeUrlError};
use uv_static::TarBackend;
use uv_warnings::warn_user;

use crate::trusted_publishing::TrustedPublishingService;
use crate::trusted_publishing::pypi::PyPIPublishingService;
pub use crate::trusted_publishing::{TrustedPublishingError, TrustedPublishingToken};

#[derive(Error, Debug)]
pub enum PublishError {
    #[error("The publish path `{0}` is not a valid glob pattern")]
    Pattern(String, #[source] PatternError),
    /// [`GlobError`] is a wrapped io error.
    #[error(transparent)]
    Glob(#[from] GlobError),
    #[error("Path patterns didn't match any wheels or source distributions")]
    NoFiles,
    #[error(transparent)]
    Fmt(#[from] fmt::Error),
    #[error("File is neither a wheel nor a source distribution: {}", _0.user_display())]
    InvalidFilename(PathBuf),
    #[error("Failed to publish: {}", _0.user_display())]
    PublishPrepare(PathBuf, #[source] Box<PublishPrepareError>),
    #[error("Failed to publish `{}` to `{}`", _0.user_display(), _1)]
    PublishSend(PathBuf, Box<SafeUrl>, #[source] Box<PublishSendError>),
    #[error("Failed to obtain token for trusted publishing")]
    TrustedPublishing(#[from] Box<TrustedPublishingError>),
    #[error("Cannot generate PyPI Publish attestations because trusted publishing is disabled")]
    AttestationsWithTrustedPublishingDisabled,
    #[error("{0} are not allowed when using trusted publishing")]
    MixedCredentials(String),
    #[error("Failed to query check URL")]
    CheckUrlIndex(#[source] uv_client::Error),
    #[error(transparent)]
    ClientBuild(#[from] ClientBuildError),
    #[error(
        "Local file and index file do not match for `{filename}`. \
        Local: {hash_algorithm}={local}, Remote: {hash_algorithm}={remote}"
    )]
    HashMismatch {
        filename: Box<DistFilename>,
        hash_algorithm: HashAlgorithm,
        local: String,
        remote: String,
    },
    #[error("Hash is missing in index for `{0}`")]
    MissingHash(Box<DistFilename>),
    #[error(transparent)]
    RetryParsing(#[from] RetryParsingError),
    #[error(transparent)]
    CredentialsPrompt(#[from] CredentialsPromptError),
}

/// Failure to get the metadata for a specific file.
#[derive(Error, Debug)]
pub enum PublishPrepareError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Invalid authorization header")]
    InvalidHeaderValue(#[from] InvalidHeaderValue),
    #[error("Failed to read metadata")]
    Metadata(#[from] uv_metadata::Error),
    #[error("Failed to read metadata")]
    Metadata23(#[from] MetadataError),
    #[error("Only files ending in `.tar.gz` are valid source distributions: {0}")]
    InvalidExtension(SourceDistFilename),
    #[error("No `PKG-INFO` file found")]
    MissingPkgInfo,
    #[error("Multiple `PKG-INFO` files found: {}", .0.iter().map(|path| format!("`{path}`")).join(", "))]
    MultiplePkgInfo(Vec<String>),
    #[error("Failed to decode source distribution")]
    Decode(#[source] tar_codec::DecodeError),
    #[error("Failed to read: {0}")]
    Read(String, #[source] tar_codec::DecodeError),
    #[error(transparent)]
    TokioTar(io::Error),
    #[error("Failed to read: {0}")]
    TokioTarRead(String, #[source] io::Error),
    #[error("Invalid PEP 740 attestation (not JSON): {0}")]
    InvalidAttestation(PathBuf, #[source] serde_json::Error),
    #[error("Failed to sign the PyPI Publish attestation")]
    Signing(#[from] attestations::AttestationError),
}

impl PublishPrepareError {
    /// Whether preparation failed because the distribution or its attestation is invalid.
    pub fn is_validation_failure(&self) -> bool {
        match self {
            Self::Metadata23(_)
            | Self::InvalidExtension(_)
            | Self::MissingPkgInfo
            | Self::MultiplePkgInfo(_)
            | Self::InvalidAttestation(..) => true,
            Self::Metadata(uv_metadata::Error::Io(err))
            | Self::TokioTar(err)
            | Self::TokioTarRead(_, err) => is_archive_validation_failure(err),
            Self::Metadata(err) => is_archive_validation_failure(err),
            Self::Decode(err) | Self::Read(_, err) => is_archive_validation_failure(err),
            Self::Io(err) => err.kind() == io::ErrorKind::InvalidData,
            Self::InvalidHeaderValue(_) | Self::Signing(_) => false,
        }
    }
}

/// Archive decoders can wrap both malformed input and failures reading from disk.
fn is_archive_validation_failure(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if let Some(err) = error.downcast_ref::<io::Error>() {
            // `Take::seek` returns a bare `InvalidInput` for out-of-bounds offsets.
            // A seek error from `fs_err::File` carries the underlying filesystem error.
            if err.kind() == io::ErrorKind::InvalidInput {
                return err.raw_os_error().is_none() && err.get_ref().is_none();
            }
            // The tar and DEFLATE decoders also use `Other` for malformed data.
            if err.raw_os_error().is_some()
                || !matches!(
                    err.kind(),
                    io::ErrorKind::InvalidData
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::Other
                )
            {
                return false;
            }
            if let Some(inner) = err.get_ref() {
                error = inner;
                continue;
            }
        }
        let Some(source) = error.source() else {
            return true;
        };
        error = source;
    }
}

/// Failure in or after (HTTP) transport for a specific file.
#[derive(Error, Debug)]
pub enum PublishSendError {
    #[error("Failed to send POST request")]
    ReqwestMiddleware(#[source] reqwest_middleware::Error),
    #[error("Server returned status code {0}")]
    StatusNoBody(StatusCode, #[source] reqwest::Error),
    #[error("Server returned status code {0}. Server says: {1}")]
    Status(StatusCode, String),
    #[error("Server returned status code {0}. {description}", description = .1.description().unwrap_or_default())]
    StatusProblemDetails(StatusCode, ProblemDetails),
    #[error(
        "POST requests are not supported by the endpoint, are you using the simple index URL instead of the upload URL?"
    )]
    MethodNotAllowedNoBody,
    #[error(
        "POST requests are not supported by the endpoint, are you using the simple index URL instead of the upload URL? Server says: {0}"
    )]
    MethodNotAllowed(String),
    /// The registry returned a "403 Forbidden".
    #[error("Permission denied (status code {0}): {1}")]
    PermissionDenied(StatusCode, String),
    #[error("Too many redirects, only {0} redirects are allowed")]
    TooManyRedirects(u32),
    #[error("Redirected URL is not in the same realm. Redirected to: {0}")]
    RedirectRealmMismatch(String),
    #[error("Request was redirected, but no location header was provided")]
    RedirectNoLocation,
    #[error("Request was redirected, but location header is not a UTF-8 string")]
    RedirectLocationInvalidStr(#[source] ToStrError),
    #[error("Request was redirected, but location header is not a URL")]
    RedirectInvalidLocation(#[source] SafeUrlError),
}

/// Resolve user-facing context for a publishing error in a source chain.
pub fn diagnostic_for_error<'a>(error: &'a (dyn StdError + 'static)) -> Option<Diagnostic<'a>> {
    error
        .downcast_ref::<PublishSendError>()
        .or_else(|| {
            error
                .downcast_ref::<Box<PublishSendError>>()
                .map(AsRef::as_ref)
        })?
        .diagnostic()
}

pub trait Reporter: Send + Sync + 'static {
    fn on_validation_start(&self, _name: &DistFilename, _size: u64) -> Result<(), fmt::Error> {
        Ok(())
    }
    fn on_upload_ready(&self, _name: &DistFilename, _size: u64) -> Result<(), fmt::Error> {
        Ok(())
    }
    fn on_progress(&self, name: &str, id: usize);
    fn on_upload_start(&self, name: &str, size: Option<u64>) -> usize;
    fn on_upload_progress(&self, id: usize, inc: u64);
    fn on_upload_complete(&self, id: usize);
    fn on_hash_start(&self, name: &DistFilename, size: Option<u64>) -> usize;
    fn on_hash_progress(&self, id: usize, inc: u64);
    fn on_hash_complete(&self, id: usize);
}

/// Credentials for publishing, including whether they require revocation after use.
pub enum PublishingCredentials {
    /// Credentials supplied by the user or resolved by the authentication middleware.
    Supplied(Credentials),
    /// A short-lived token obtained through trusted publishing.
    TrustedPublishing(TrustedPublishingToken),
}

impl PublishingCredentials {
    /// Return the HTTP credentials to use for uploads.
    pub fn as_credentials(&self) -> Cow<'_, Credentials> {
        match self {
            Self::Supplied(credentials) => Cow::Borrowed(credentials),
            Self::TrustedPublishing(token) => Cow::Owned(Credentials::basic(
                Some("__token__".to_string()),
                Some(token.to_string()),
            )),
        }
    }
}

/// The result of uploading a prepared distribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadOutcome {
    /// The registry accepted the upload.
    Uploaded,
    /// An identical file already exists on the registry.
    AlreadyExists,
}

/// The outcome of preparation and uploads, before finalizing the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    /// All files were uploaded or skipped because they did not require uploading.
    Success,
    /// Preparation or uploading failed.
    Failed,
    /// Validation succeeded without uploading any files.
    DryRun,
}

impl Display for PublishOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Success => write!(f, "success"),
            Self::Failed => write!(f, "failed"),
            Self::DryRun => write!(f, "dry-run"),
        }
    }
}

/// A failure while finalizing a publishing session.
#[derive(Debug, Error)]
pub enum PublishFinalizeError {
    /// Token invalidation is best effort and must not change the publishing result.
    #[error("Failed to invalidate trusted publishing token")]
    TokenInvalidation(#[source] TrustedPublishingError),
}

/// A distribution and its associated attestation paths, collected by [`PublishSession::prepare`].
///
/// File contents are read and hashed when [`PublishSession::upload`] or
/// [`PublishSession::dry_run`] is called, so files can be processed one at a time.
#[derive(Debug)]
pub struct PreparedDistribution {
    file: PathBuf,
    raw_filename: String,
    filename: DistFilename,
    attestations: Vec<PathBuf>,
}

impl PreparedDistribution {
    /// The parsed distribution filename.
    pub fn filename(&self) -> &DistFilename {
        &self.filename
    }

    /// The original filename, before normalization.
    pub fn raw_filename(&self) -> &str {
        &self.raw_filename
    }

    /// Read the upload metadata once, for reuse across retries and redirects.
    async fn read_metadata(
        &self,
        reporter: Arc<impl Reporter>,
        tar_backend: TarBackend,
        signing_client: Option<&ClientWithMiddleware>,
    ) -> Result<(FormMetadata, Option<String>, u64), PublishError> {
        let size = fs_err::tokio::metadata(&self.file)
            .await
            .map_err(|err| {
                PublishError::PublishPrepare(
                    self.file.clone(),
                    Box::new(PublishPrepareError::Io(err)),
                )
            })?
            .len();
        reporter.on_validation_start(&self.filename, size)?;

        let metadata: Result<_, PublishPrepareError> = async {
            let [sha256, blake2b] = hash_file(
                &self.file,
                &self.filename,
                [
                    Hasher::from(HashAlgorithm::Sha256),
                    Hasher::from(HashAlgorithm::Blake2b256),
                ],
                reporter,
            )
            .await?;
            let metadata = metadata(&self.file, &self.filename, tar_backend).await?;
            let form_metadata =
                FormMetadata::from_metadata(metadata, &self.filename, &sha256, &blake2b);
            let mut attestations = Vec::with_capacity(self.attestations.len());
            for attestation_path in &self.attestations {
                let contents = fs_err::tokio::read_to_string(attestation_path).await?;
                let attestation =
                    serde_json::from_str::<serde_json::Value>(&contents).map_err(|err| {
                        PublishPrepareError::InvalidAttestation(attestation_path.clone(), err)
                    })?;
                attestations.push(attestation);
            }
            // Warehouse accepts only one attestation per predicate type. We use the filename
            // to avoid duplicates and expect the index to validate the supplied attestation.
            if let Some(client) = signing_client
                && !self.attestations.iter().any(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".publish.attestation"))
                })
            {
                let attestation =
                    attestations::generate_attestation(client, &self.raw_filename, &sha256).await?;
                attestations.push(attestation);
            }
            // PEP 740 specifies the `attestations` field as a JSON array of attestation objects.
            let attestations = if attestations.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(attestations).to_string())
            };
            Ok((form_metadata, attestations, size))
        }
        .await;
        metadata.map_err(|err| PublishError::PublishPrepare(self.file.clone(), Box::new(err)))
    }
}

/// Context for using a fresh registry client for check URL requests.
struct CheckUrlClient<'a> {
    index_url: IndexUrl,
    registry_client_builder: RegistryClientBuilder<'a>,
    index_capabilities: IndexCapabilities,
    cache: &'a Cache,
}

/// Shared state for preparing, uploading, and finalizing a set of distributions.
///
/// Collect distributions with [`Self::prepare`], then pass each one to [`Self::upload`].
/// Hashes, metadata, and attestations are read immediately before each upload. Call
/// [`Self::finalize`] after processing the files, including after validation or upload errors
/// and after a dry run. Finalization is explicit and asynchronous; dropping a session does not
/// perform cleanup.
#[must_use = "publishing sessions must be finalized after use"]
pub struct PublishSession<'a> {
    publish_url: SafeUrl,
    credentials: PublishingCredentials,
    credentials_prompt: Option<CredentialsPrompt>,
    upload_client: &'a BaseClient,
    oidc_client: &'a BaseClient,
    retry_policy: ExponentialBackoff,
    tar_backend: TarBackend,
    signing_client: Option<ClientWithMiddleware>,
    check_url_client: Option<CheckUrlClient<'a>>,
    download_concurrency: Semaphore,
}

impl PublishSendError {
    /// Separate the server's response from the transport failure.
    fn diagnostic(&self) -> Option<Diagnostic<'_>> {
        let (message, details) = match self {
            Self::Status(status, body) => (
                format!("Server returned status code {status}"),
                Cow::Borrowed(body.as_str()),
            ),
            Self::StatusProblemDetails(status, problem) => (
                format!("Server returned status code {status}"),
                problem.message()?,
            ),
            Self::MethodNotAllowed(body) => (
                Self::MethodNotAllowedNoBody.to_string(),
                Cow::Borrowed(body.as_str()),
            ),
            Self::PermissionDenied(status, body) => (
                format!("Permission denied (status code {status})"),
                Cow::Borrowed(body.as_str()),
            ),
            Self::ReqwestMiddleware(_)
            | Self::StatusNoBody(..)
            | Self::MethodNotAllowedNoBody
            | Self::TooManyRedirects(_)
            | Self::RedirectRealmMismatch(_)
            | Self::RedirectNoLocation
            | Self::RedirectLocationInvalidStr(_)
            | Self::RedirectInvalidLocation(_) => return None,
        };
        let diagnostic = Diagnostic::new(message);
        if details.trim().is_empty() {
            Some(diagnostic)
        } else {
            Some(diagnostic.with_info(
                Info::new("The server included the following context:").with_details(details),
            ))
        }
    }

    /// Extract `code` from the PyPI json error response, if any.
    ///
    /// The error response from PyPI contains crucial context, such as the difference between
    /// "Invalid or non-existent authentication information" and "The user 'konstin' isn't allowed
    /// to upload to project 'dummy'".
    ///
    /// Twine uses the HTTP status reason for its error messages. In HTTP 2.0 and onward this field
    /// is abolished, so reqwest doesn't expose it, see
    /// <https://docs.rs/reqwest/0.12.7/reqwest/struct.StatusCode.html#method.canonical_reason>.
    /// PyPI does respect the content type for error responses and can return an error display as
    /// HTML, JSON and plain. Since HTML and plain text are both overly verbose, we show the JSON
    /// response. Examples are shown below, line breaks were inserted for readability. Of those,
    /// the `code` seems to be the most helpful message, so we return it. If the response isn't a
    /// JSON document with `code` we return the regular body.
    ///
    /// ```json
    /// {"message": "The server could not comply with the request since it is either malformed or
    /// otherwise incorrect.\n\n\nError: Use 'source' as Python version for an sdist.\n\n",
    /// "code": "400 Error: Use 'source' as Python version for an sdist.",
    /// "title": "Bad Request"}
    /// ```
    ///
    /// ```json
    /// {"message": "Access was denied to this resource.\n\n\nInvalid or non-existent authentication
    /// information. See https://test.pypi.org/help/#invalid-auth for more information.\n\n",
    /// "code": "403 Invalid or non-existent authentication information. See
    /// https://test.pypi.org/help/#invalid-auth for more information.",
    /// "title": "Forbidden"}
    /// ```
    /// ```json
    /// {"message": "Access was denied to this resource.\n\n\n\n\n",
    /// "code": "403 Username/Password authentication is no longer supported. Migrate to API
    /// Tokens or Trusted Publishers instead. See https://test.pypi.org/help/#apitoken and
    /// https://test.pypi.org/help/#trusted-publishers",
    /// "title": "Forbidden"}
    /// ```
    ///
    /// For context, for the last case twine shows:
    /// ```text
    /// WARNING  Error during upload. Retry with the --verbose option for more details.
    /// ERROR    HTTPError: 403 Forbidden from https://test.pypi.org/legacy/
    ///          Username/Password authentication is no longer supported. Migrate to API
    ///          Tokens or Trusted Publishers instead. See
    ///          https://test.pypi.org/help/#apitoken and
    ///          https://test.pypi.org/help/#trusted-publishers
    /// ```
    ///
    /// ```text
    /// INFO     Response from https://test.pypi.org/legacy/:
    ///          403 Username/Password authentication is no longer supported. Migrate to
    ///          API Tokens or Trusted Publishers instead. See
    ///          https://test.pypi.org/help/#apitoken and
    ///          https://test.pypi.org/help/#trusted-publishers
    /// INFO     <html>
    ///           <head>
    ///            <title>403 Username/Password authentication is no longer supported.
    ///          Migrate to API Tokens or Trusted Publishers instead. See
    ///          https://test.pypi.org/help/#apitoken and
    ///          https://test.pypi.org/help/#trusted-publishers</title>
    ///           </head>
    ///          <body>
    ///           <h1>403 Username/Password authentication is no longer supported.
    ///         Migrate to API Tokens or Trusted Publishers instead. See
    ///          https://test.pypi.org/help/#apitoken and
    ///          https://test.pypi.org/help/#trusted-publishers</h1>
    ///            Access was denied to this resource.<br/><br/>
    /// ```
    ///
    /// The user-facing diagnostic separates the status from this context (line-wrapped here):
    ///
    /// ```text
    /// error: Failed to publish `dist/astral_test_1-0.1.0-py3-none-any.whl` to `https://test.pypi.org/legacy/`
    ///   cause: Server returned status code 403 Forbidden
    ///   info: The server included the following context:
    ///     |
    ///     | 403 Username/Password authentication is no longer supported. Migrate to API Tokens
    ///     | or Trusted Publishers instead. See https://test.pypi.org/help/#apitoken and
    ///     | https://test.pypi.org/help/#trusted-publishers
    ///     |
    /// ```
    fn extract_error_message(body: String, content_type: Option<&str>) -> String {
        if content_type.is_some_and(|content_type| is_media_type(content_type, "application/json"))
        {
            #[derive(Deserialize)]
            struct ErrorBody {
                code: String,
            }

            if let Ok(structured) = serde_json::from_str::<ErrorBody>(&body) {
                structured.code
            } else {
                body
            }
        } else {
            body
        }
    }
}

/// Given a list of paths (which may contain globs), unroll them into
/// a flat, unique list of files. Files are returned in a stable
/// but unspecified order.
fn unroll_paths(paths: Vec<String>) -> Result<Vec<PathBuf>, PublishError> {
    let mut files = BTreeSet::default();
    for path in paths {
        for file in glob(&path).map_err(|err| PublishError::Pattern(path.clone(), err))? {
            let file = file?;
            if !file.is_file() {
                continue;
            }

            files.insert(file);
        }
    }

    Ok(files.into_iter().collect())
}

/// Given a flat list of input files, merge them into a list of [`PreparedDistribution`]s.
fn group_files(files: Vec<PathBuf>, no_attestations: bool) -> Vec<PreparedDistribution> {
    let mut groups = FxHashMap::default();
    let mut attestations_by_dist = FxHashMap::default();
    for file in files {
        let Some(filename) = file
            .file_name()
            .and_then(|filename| filename.to_str())
            .map(ToString::to_string)
        else {
            continue;
        };

        // Attestations are named as `<dist>.<type>.attestation`, e.g.
        // `foo-1.2.3.tar.gz.publish.attestation`.
        // We use this to build up a map of `dist -> [attestations]`
        // for subsequent merging.
        let mut filename_parts = filename.rsplitn(3, '.');
        if filename_parts.next() == Some("attestation")
            && let Some(_) = filename_parts.next()
            && let Some(dist_name) = filename_parts.next()
        {
            debug!(
                "Found attestation for distribution: `{}` -> `{}`",
                file.user_display(),
                dist_name
            );

            attestations_by_dist
                .entry(dist_name.to_string())
                .or_insert_with(Vec::new)
                .push(file);
        } else {
            let Some(dist_filename) = DistFilename::try_from_normalized_filename(&filename) else {
                debug!("Not a distribution filename: {filename}");
                // I've never seen these in upper case
                #[expect(clippy::case_sensitive_file_extension_comparisons)]
                if filename.ends_with(".whl")
                    || filename.ends_with(".zip")
                    // Catch all compressed tar variants, e.g., `.tar.gz`
                    || filename
                        .split_once(".tar.")
                        .is_some_and(|(_, ext)| ext.chars().all(char::is_alphanumeric))
                {
                    warn_user!(
                        "Skipping file that looks like a distribution, \
                        but is not a valid distribution filename: {}",
                        file.user_display()
                    );
                }
                continue;
            };

            groups.insert(
                filename.clone(),
                PreparedDistribution {
                    file,
                    raw_filename: filename,
                    filename: dist_filename,
                    attestations: Vec::new(),
                },
            );
        }
    }

    if no_attestations {
        debug!("Not merging attestations with distributions per user request");
    } else {
        // Merge attestations into their respective upload groups.
        for (dist_name, attestations) in attestations_by_dist {
            if let Some(group) = groups.get_mut(&dist_name) {
                group.attestations = attestations;
                group.attestations.sort();
            }
        }
    }

    groups.into_values().collect()
}

pub enum TrustedPublishResult {
    /// We didn't check for trusted publishing.
    Skipped,
    /// We checked for trusted publishing and found a token.
    Configured(TrustedPublishingToken),
    /// We checked for optional trusted publishing, but it didn't succeed.
    Ignored(TrustedPublishingError),
}

/// If applicable, attempt obtaining a token for trusted publishing.
pub async fn check_trusted_publishing(
    username: Option<&str>,
    password: Option<&str>,
    keyring_provider: KeyringProviderType,
    trusted_publishing: TrustedPublishing,
    registry: &SafeUrl,
    client: &BaseClient,
) -> Result<TrustedPublishResult, PublishError> {
    match trusted_publishing {
        TrustedPublishing::Automatic => {
            // If the user provided credentials, use those.
            if username.is_some()
                || password.is_some()
                || keyring_provider != KeyringProviderType::Disabled
            {
                return Ok(TrustedPublishResult::Skipped);
            }

            debug!("Attempting to get a token for trusted publishing");

            // Attempt to get a token for trusted publishing.
            let token = PyPIPublishingService::new(registry, client)
                .get_token()
                .await;

            match token {
                // Success: we have a token for trusted publishing.
                Ok(Some(token)) => Ok(TrustedPublishResult::Configured(token)),
                // Failed to discover an ambient OIDC token.
                Ok(None) => Ok(TrustedPublishResult::Ignored(
                    TrustedPublishingError::NoToken,
                )),
                // Hard failure during OIDC discovery or token exchange.
                Err(err) => Ok(TrustedPublishResult::Ignored(err)),
            }
        }
        TrustedPublishing::Always => {
            debug!("Using trusted publishing for GitHub Actions");

            let mut conflicts = Vec::new();
            if username.is_some() {
                conflicts.push("a username");
            }
            if password.is_some() {
                conflicts.push("a password");
            }
            if keyring_provider != KeyringProviderType::Disabled {
                conflicts.push("the keyring");
            }
            if !conflicts.is_empty() {
                return Err(PublishError::MixedCredentials(conflicts.join(" and ")));
            }

            // Attempt to get a token for trusted publishing.
            let token = PyPIPublishingService::new(registry, client)
                .get_token()
                .await
                .map_err(Box::new)?;

            let Some(token) = token else {
                return Err(PublishError::TrustedPublishing(
                    TrustedPublishingError::NoToken.into(),
                ));
            };

            Ok(TrustedPublishResult::Configured(token))
        }
        TrustedPublishing::Never => Ok(TrustedPublishResult::Skipped),
    }
}

/// Whether the destination is one of PyPI's public upload services.
fn is_public_pypi(url: &SafeUrl) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && matches!(url.host_str(), Some("upload.pypi.org" | "test.pypi.org"))
}

impl<'a> PublishSession<'a> {
    /// Start a session with resolved credentials and configured HTTP clients.
    ///
    /// The retry policy applies to streaming uploads, whose client must have automatic retries
    /// and redirects disabled. The OIDC client uses its own retry and timeout settings.
    pub fn new(
        publish_url: SafeUrl,
        credentials: PublishingCredentials,
        upload_client: &'a BaseClient,
        oidc_client: &'a BaseClient,
        retry_policy: ExponentialBackoff,
        tar_backend: TarBackend,
    ) -> Self {
        Self {
            publish_url,
            credentials,
            credentials_prompt: None,
            upload_client,
            oidc_client,
            retry_policy,
            tar_backend,
            signing_client: None,
            check_url_client: None,
            // Check URL requests are made one at a time against a single index.
            download_concurrency: Semaphore::new(1),
        }
    }

    /// Configure an interactive fallback for rejected credentials discovered by the middleware.
    ///
    /// Share the upload client's [`CredentialsPrompt`] to reuse entered credentials and avoid
    /// prompting again if they are rejected. Explicit publishing credentials are never replaced.
    pub fn with_credentials_prompt(mut self, prompt: CredentialsPrompt) -> Self {
        self.credentials_prompt = Some(prompt);
        self
    }

    /// Configure signing after resolving the upload credentials. Warehouse verifies attestations
    /// against the Trusted Publisher that minted those credentials. For other indexes, require
    /// explicit opt-in before sending potentially private distribution details to Sigstore.
    pub fn configure_attestations(&mut self, mode: Attestations) -> Result<(), PublishError> {
        let trusted = matches!(
            self.credentials,
            PublishingCredentials::TrustedPublishing(_)
        );
        let sign = match mode {
            Attestations::Never => false,
            Attestations::Automatic => trusted && is_public_pypi(&self.publish_url),
            Attestations::Always if !trusted => {
                return Err(PublishError::AttestationsWithTrustedPublishingDisabled);
            }
            Attestations::Always => true,
        };
        self.signing_client = sign.then(|| self.oidc_client.for_all_hosts());
        Ok(())
    }

    /// Configure the index used to skip existing distributions and detect raced uploads.
    pub fn with_check_url(
        mut self,
        index_url: IndexUrl,
        registry_client_builder: RegistryClientBuilder<'a>,
        cache: &'a Cache,
    ) -> Self {
        self.check_url_client = Some(CheckUrlClient {
            index_url,
            registry_client_builder,
            index_capabilities: IndexCapabilities::default(),
            cache,
        });
        self
    }

    /// Expand input globs, associate attestations, and order distributions for publishing.
    ///
    /// This only collects paths. Hashing and content validation happen in [`Self::upload`]
    /// or [`Self::dry_run`], after the caller has checked whether the file can be skipped.
    pub fn prepare(
        paths: Vec<String>,
        no_attestations: bool,
    ) -> Result<Vec<PreparedDistribution>, PublishError> {
        let mut distributions = group_files(unroll_paths(paths)?, no_attestations);
        // Preserve filename order within each type, with wheels before source distributions.
        distributions.sort_by(|left, right| left.raw_filename.cmp(&right.raw_filename));
        distributions.sort_by_key(|distribution| match &distribution.filename {
            DistFilename::WheelFilename(_) => false,
            DistFilename::SourceDistFilename(_) => true,
        });
        Ok(distributions)
    }

    /// Validate a distribution's metadata and attestations without uploading it.
    ///
    /// Used for dry runs. [`Self::upload`] performs the same validation before sending a file.
    pub async fn dry_run(
        &self,
        prepared: &PreparedDistribution,
        reporter: Arc<impl Reporter>,
    ) -> Result<(), PublishError> {
        // Never write to the public transparency log during a dry run.
        prepared
            .read_metadata(reporter, self.tar_backend, None)
            .await?;
        Ok(())
    }

    /// Hash, validate, and upload a collected distribution.
    ///
    /// Metadata and attestations are read once and reused across attempts.
    ///
    /// Implements a custom retry and redirect flow since streaming requests cannot be cloned.
    pub async fn upload(
        &mut self,
        prepared: PreparedDistribution,
        reporter: Arc<impl Reporter>,
    ) -> Result<UploadOutcome, PublishError> {
        let (form_metadata, attestations, size) = prepared
            .read_metadata(
                reporter.clone(),
                self.tar_backend,
                self.signing_client.as_ref(),
            )
            .await?;
        reporter.on_upload_ready(&prepared.filename, size)?;

        let mut n_past_redirections = 0;
        let max_redirects = DEFAULT_MAX_REDIRECTS;
        let mut current_registry = self.publish_url.clone();
        let mut retry_state = RetryState::start(self.retry_policy, self.publish_url.clone());

        loop {
            let (request, idx) = self
                .build_upload_request(
                    &prepared,
                    &form_metadata,
                    attestations.as_deref(),
                    &current_registry,
                    reporter.clone(),
                )
                .await
                .map_err(|err| {
                    PublishError::PublishPrepare(prepared.file.clone(), Box::new(err))
                })?;

            let result = request.send().await;

            // Keep credentials entered by the middleware for retries and subsequent files.
            if let PublishingCredentials::Supplied(credentials) = &mut self.credentials
                && credentials.is_empty()
                && let Some(prompted) = self
                    .credentials_prompt
                    .as_ref()
                    .and_then(CredentialsPrompt::credentials)
            {
                *credentials = prompted.clone();
            }

            let response = match result {
                Ok(response) => {
                    // When the user accidentally uses https://test.pypi.org/legacy (no slash) as publish URL, we
                    // get a redirect to https://test.pypi.org/legacy/ (the canonical index URL).
                    // In the above case we get 308, where reqwest or `RedirectClientWithMiddleware` would try
                    // cloning the streaming body, which is not possible.
                    // For https://test.pypi.org/simple (no slash), we get 301, which means we should make a GET request:
                    // https://fetch.spec.whatwg.org/#http-redirect-fetch).
                    // Reqwest doesn't support redirect policies conditional on the HTTP
                    // method (https://github.com/seanmonstar/reqwest/issues/1777#issuecomment-2303386160), so we're
                    // implementing our custom redirection logic.
                    if response.status().is_redirection() {
                        if n_past_redirections >= max_redirects {
                            return Err(PublishError::PublishSend(
                                prepared.file.clone(),
                                current_registry.clone().into(),
                                PublishSendError::TooManyRedirects(n_past_redirections).into(),
                            ));
                        }
                        let location = response
                            .headers()
                            .get(LOCATION)
                            .ok_or_else(|| {
                                PublishError::PublishSend(
                                    prepared.file.clone(),
                                    current_registry.clone().into(),
                                    PublishSendError::RedirectNoLocation.into(),
                                )
                            })?
                            .to_str()
                            .map_err(|err| {
                                PublishError::PublishSend(
                                    prepared.file.clone(),
                                    current_registry.clone().into(),
                                    PublishSendError::RedirectLocationInvalidStr(err).into(),
                                )
                            })?;
                        current_registry = SafeUrl::parse(location).map_err(|err| {
                            PublishError::PublishSend(
                                prepared.file.clone(),
                                current_registry.clone().into(),
                                PublishSendError::RedirectInvalidLocation(err).into(),
                            )
                        })?;
                        if Realm::from(&current_registry) != Realm::from(&self.publish_url) {
                            return Err(PublishError::PublishSend(
                                prepared.file.clone(),
                                current_registry.clone().into(),
                                PublishSendError::RedirectRealmMismatch(
                                    current_registry.to_string(),
                                )
                                .into(),
                            ));
                        }
                        debug!("Redirecting the request to: {}", current_registry);
                        n_past_redirections += 1;
                        continue;
                    }
                    reporter.on_upload_complete(idx);
                    response
                }
                Err(err) => {
                    let middleware_retries =
                        if let Some(RetryError::WithRetries { retries, .. }) =
                            (&err as &dyn std::error::Error).downcast_ref::<RetryError>()
                        {
                            *retries
                        } else {
                            0
                        };
                    if let Some(backoff) = retry_state.should_retry(&err, middleware_retries) {
                        retry_state.sleep_backoff(backoff).await;
                        continue;
                    }
                    return Err(PublishError::PublishSend(
                        prepared.file.clone(),
                        current_registry.clone().into(),
                        PublishSendError::ReqwestMiddleware(err).into(),
                    ));
                }
            };

            if matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ) && let PublishingCredentials::Supplied(credentials) = &mut self.credentials
                && credentials.is_empty()
                && let Some(prompt) = &self.credentials_prompt
                && prompt.credentials().is_none()
                && let Some(prompted) = prompt.prompt().await?
            {
                // Reopen the streaming body, reusing the metadata and hashes already computed.
                *credentials = prompted;
                continue;
            }

            return match Self::handle_response(&current_registry, response).await {
                Ok(()) => {
                    // Upload successful; for PyPI this can also mean a hash match in a raced upload
                    // (but it doesn't tell us), for other registries it should mean a fresh upload.
                    Ok(UploadOutcome::Uploaded)
                }
                Err(err) => {
                    match &err {
                        PublishSendError::Status(..) | PublishSendError::StatusNoBody(..) => {
                            if self.check_existing(&prepared, reporter.clone()).await? {
                                // A concurrent upload succeeded, so the right file now exists.
                                return Ok(UploadOutcome::AlreadyExists);
                            }
                        }
                        PublishSendError::ReqwestMiddleware(_)
                        | PublishSendError::StatusProblemDetails(..)
                        | PublishSendError::MethodNotAllowedNoBody
                        | PublishSendError::MethodNotAllowed(_)
                        | PublishSendError::PermissionDenied(..)
                        | PublishSendError::TooManyRedirects(_)
                        | PublishSendError::RedirectRealmMismatch(_)
                        | PublishSendError::RedirectNoLocation
                        | PublishSendError::RedirectLocationInvalidStr(_)
                        | PublishSendError::RedirectInvalidLocation(_) => {}
                    }
                    Err(PublishError::PublishSend(
                        prepared.file.clone(),
                        current_registry.clone().into(),
                        err.into(),
                    ))
                }
            };
        }
    }

    /// Check whether an identical distribution already exists at the check URL, if configured.
    pub async fn check_existing(
        &self,
        prepared: &PreparedDistribution,
        reporter: Arc<impl Reporter>,
    ) -> Result<bool, PublishError> {
        let file = &prepared.file;
        let filename = &prepared.filename;
        let Some(CheckUrlClient {
            index_url,
            registry_client_builder,
            index_capabilities,
            cache,
        }) = &self.check_url_client
        else {
            return Ok(false);
        };

        // Avoid using the PyPI 10min default cache.
        let cache_refresh = (*cache)
            .clone()
            .with_refresh(Refresh::from_args(None, vec![filename.name().clone()]));
        let registry_client = registry_client_builder
            .clone()
            .cache(cache_refresh)
            .wrap_existing(self.upload_client)?;

        debug!("Checking for `{filename}` in the registry");
        let response = match registry_client
            .simple_detail(
                filename.name(),
                Some(index_url.into()),
                index_capabilities,
                &self.download_concurrency,
            )
            .await
        {
            Ok(response) => response,
            Err(err) => {
                return match err.kind() {
                    uv_client::ErrorKind::RemotePackageNotFound(_) => {
                        // The package doesn't exist, so we can't have uploaded it.
                        warn!(
                            "Package not found in the registry; skipping upload check for `{filename}`"
                        );
                        Ok(false)
                    }
                    _ => Err(PublishError::CheckUrlIndex(err)),
                };
            }
        };
        let [(_, MetadataFormat::Simple(simple_metadata))] = response.as_slice() else {
            unreachable!("We queried a single index, we must get a single response");
        };
        let simple_metadata = OwnedArchive::deserialize(simple_metadata);
        let Some(metadatum) = simple_metadata
            .iter()
            .find(|metadatum| &metadatum.version == filename.version())
        else {
            return Ok(false);
        };

        let archived_files = match filename {
            DistFilename::SourceDistFilename(_) => &metadatum.files.source_dists,
            DistFilename::WheelFilename(_) => &metadatum.files.wheels,
        };
        let archived_file = archived_files.iter().find(|file| {
            DistFilename::try_from_filename(file.filename(), filename.name())
                .is_some_and(|candidate| &candidate == filename)
        });
        let Some(archived_file) = archived_file else {
            return Ok(false);
        };

        // TODO(konsti): Do we have a preference for a hash here?
        if let Some(remote_hash) = archived_file.hashes().first() {
            // We accept the risk for TOCTOU errors here, since we already read the file once before the
            // streaming upload to compute the hash for the form metadata.
            let [local_hash] = hash_file(
                file,
                filename,
                [Hasher::from(remote_hash.algorithm())],
                reporter,
            )
            .await
            .map_err(|err| {
                PublishError::PublishPrepare(file.clone(), Box::new(PublishPrepareError::Io(err)))
            })?;
            if &local_hash == remote_hash {
                debug!(
                    "Found `{filename}` in the registry with matching hash {}",
                    remote_hash.digest()
                );
                Ok(true)
            } else {
                Err(PublishError::HashMismatch {
                    filename: Box::new(filename.clone()),
                    hash_algorithm: remote_hash.algorithm(),
                    local: local_hash.digest().to_string(),
                    remote: remote_hash.digest().to_string(),
                })
            }
        } else {
            Err(PublishError::MissingHash(Box::new(filename.clone())))
        }
    }

    /// Finish the session and request invalidation of any trusted publishing token.
    ///
    /// Currently, finalization only invalidates credentials, regardless of the outcome. A future
    /// upload protocol may publish staged files atomically on [`PublishOutcome::Success`]; failed
    /// runs and dry runs must only clean up, without publishing staged files.
    ///
    /// A successful invalidation request does not guarantee that the token was revoked.
    pub async fn finalize(self, outcome: PublishOutcome) -> Result<(), PublishFinalizeError> {
        debug!("Finalizing publishing session: {outcome}");
        match self.credentials {
            PublishingCredentials::Supplied(_) => Ok(()),
            PublishingCredentials::TrustedPublishing(token) => {
                PyPIPublishingService::new(&self.publish_url, self.oidc_client)
                    .burn_token(&token)
                    .await
                    .map_err(PublishFinalizeError::TokenInvalidation)
            }
        }
    }
}

/// Calculate the requested hashes of a file.
async fn hash_file<const COUNT: usize>(
    path: impl AsRef<Path>,
    filename: &DistFilename,
    hashers: [Hasher; COUNT],
    reporter: Arc<impl Reporter>,
) -> Result<[HashDigest; COUNT], io::Error> {
    let path = path.as_ref().to_path_buf();
    debug!("Hashing `{}`", path.user_display());
    let filename = filename.clone();

    // Read and hash the file in one blocking task, instead of dispatching each read separately.
    tokio::task::spawn_blocking(move || {
        let mut file = fs_err::File::open(path)?;
        let file_size = file.metadata()?.len();
        let index = reporter.on_hash_start(&filename, Some(file_size));
        let mut hashers = hashers;
        let mut buffer = vec![0; 64 * 1024];

        let result = loop {
            let read = match file.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(read) => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => break Err(err),
            };
            reporter.on_hash_progress(index, read as u64);
            for hasher in &mut hashers {
                hasher.update(&buffer[..read]);
            }
        };
        reporter.on_hash_complete(index);
        result?;

        Ok(hashers.map(HashDigest::from))
    })
    .await?
}

// Not in `uv-metadata` because we only support tar files here.
async fn source_dist_pkg_info(
    file: &Path,
    tar_backend: TarBackend,
) -> Result<Vec<u8>, PublishPrepareError> {
    match tar_backend {
        TarBackend::TarCodec => source_dist_pkg_info_tar_codec(file).await,
        TarBackend::TokioTar => source_dist_pkg_info_tokio_tar(file).await,
    }
}

async fn source_dist_pkg_info_tokio_tar(file: &Path) -> Result<Vec<u8>, PublishPrepareError> {
    let reader = BufReader::new(File::open(&file).await?);
    let decoded = async_compression::tokio::bufread::GzipDecoder::new(reader);
    let mut archive = tokio_tar::Archive::new(decoded);
    let mut pkg_infos: Vec<(PathBuf, Vec<u8>)> = archive
        .entries()
        .map_err(PublishPrepareError::TokioTar)?
        .map_err(PublishPrepareError::TokioTar)
        .try_filter_map(async |mut entry| {
            let path = entry
                .path()
                .map_err(PublishPrepareError::TokioTar)?
                .to_path_buf();
            let mut components = path.components();
            let Some(_top_level) = components.next() else {
                return Ok(None);
            };
            let Some(pkg_info) = components.next() else {
                return Ok(None);
            };
            if components.next().is_some() || pkg_info.as_os_str() != "PKG-INFO" {
                return Ok(None);
            }
            let mut buffer = Vec::new();
            // We have to read while iterating or the entry is empty as we're beyond it in the file.
            entry.read_to_end(&mut buffer).await.map_err(|err| {
                PublishPrepareError::TokioTarRead(path.to_string_lossy().to_string(), err)
            })?;
            Ok(Some((path, buffer)))
        })
        .try_collect()
        .await?;
    match pkg_infos.len() {
        0 => Err(PublishPrepareError::MissingPkgInfo),
        1 => Ok(pkg_infos.remove(0).1),
        _ => Err(PublishPrepareError::MultiplePkgInfo(
            pkg_infos
                .iter()
                .map(|(path, _buffer)| path.to_string_lossy().into_owned())
                .collect(),
        )),
    }
}

async fn source_dist_pkg_info_tar_codec(file: &Path) -> Result<Vec<u8>, PublishPrepareError> {
    let reader = BufReader::new(File::open(&file).await?);
    let decoded = async_compression::tokio::bufread::GzipDecoder::new(reader);
    // TODO(ww): Consider allowing vendor pax extensions while parsing here?
    // We shouldn't encounter those with any normal Python build backend, but users
    // can supply arbitrary dists so we may have to loosen here until PyPI itself
    // restricts further.
    let mut members = TarArchive::new(decoded).members();
    let mut pkg_infos = Vec::new();

    while let Some(member) = members.next().await.map_err(PublishPrepareError::Decode)? {
        let path = member.metadata().path.clone();
        let mut components = Path::new(&path).components();
        let Some(_top_level) = components.next() else {
            continue;
        };
        let Some(pkg_info) = components.next() else {
            continue;
        };
        if components.next().is_some() || pkg_info.as_os_str() != "PKG-INFO" {
            continue;
        }

        let mut buffer = Vec::new();
        if let Member::File { mut payload, .. } | Member::HardLink { mut payload, .. } = member {
            let mut chunk = Vec::new();
            while payload
                .next_chunk(&mut chunk, 8 * 1024)
                .await
                .map_err(|err| PublishPrepareError::Read(path.clone(), err))?
            {
                buffer.extend_from_slice(&chunk);
            }
        }
        pkg_infos.push((path, buffer));
    }

    match pkg_infos.len() {
        0 => Err(PublishPrepareError::MissingPkgInfo),
        1 => Ok(pkg_infos.remove(0).1),
        _ => Err(PublishPrepareError::MultiplePkgInfo(
            pkg_infos.into_iter().map(|(path, _buffer)| path).collect(),
        )),
    }
}

async fn metadata(
    file: &Path,
    filename: &DistFilename,
    tar_backend: TarBackend,
) -> Result<Metadata23, PublishPrepareError> {
    let contents = match filename {
        DistFilename::SourceDistFilename(source_dist) => {
            if source_dist.extension != SourceDistExtension::TarGz {
                // See PEP 625. While we support installing legacy source distributions, we don't
                // support creating and uploading them.
                return Err(PublishPrepareError::InvalidExtension(source_dist.clone()));
            }
            source_dist_pkg_info(file, tar_backend).await?
        }
        DistFilename::WheelFilename(wheel) => {
            let file = file.to_path_buf();
            let wheel = wheel.clone();
            return tokio::task::spawn_blocking(move || {
                let file = fs_err::File::open(file)?;
                let size = file.metadata()?.len();
                // Reject invalid ZIP offsets before seeking on the underlying file.
                let reader = io::BufReader::new(file).take(size);
                let contents = read_archive_metadata(&wheel, reader)?;
                Ok(Metadata23::parse(&contents)?)
            })
            .await
            .map_err(io::Error::from)?;
        }
    };
    Ok(Metadata23::parse(&contents)?)
}

#[derive(Debug, Clone)]
struct FormMetadata(Vec<(&'static str, String)>);

impl FormMetadata {
    fn from_metadata(
        metadata: Metadata23,
        filename: &DistFilename,
        sha256_hash: &HashDigest,
        blake2b_hash: &HashDigest,
    ) -> Self {
        let Metadata23 {
            metadata_version,
            name,
            version,
            platforms,
            // Not used by PyPI legacy upload
            supported_platforms: _,
            summary,
            description,
            description_content_type,
            keywords,
            home_page,
            download_url,
            author,
            author_email,
            maintainer,
            maintainer_email,
            license,
            license_expression,
            license_files,
            classifiers,
            requires_dist,
            provides_dist,
            obsoletes_dist,
            requires_python,
            requires_external,
            project_urls,
            provides_extra,
            import_names,
            import_namespaces,
            dynamic,
        } = metadata;

        let mut form_metadata = vec![
            (":action", "file_upload".to_string()),
            ("sha256_digest", sha256_hash.digest().to_string()),
            ("blake2_256_digest", blake2b_hash.digest().to_string()),
            ("protocol_version", "1".to_string()),
            ("metadata_version", metadata_version),
            // Twine transforms the name with `re.sub("[^A-Za-z0-9.]+", "-", name)`
            // * <https://github.com/pypa/twine/issues/743>
            // * <https://github.com/pypa/twine/blob/5bf3f38ff3d8b2de47b7baa7b652c697d7a64776/twine/package.py#L57-L65>
            // warehouse seems to call `packaging.utils.canonicalize_name` nowadays and has a separate
            // `normalized_name`, so we'll start with this and we'll readjust if there are user reports.
            ("name", name),
            ("version", version),
            ("filetype", filename.filetype().to_string()),
        ];

        if let DistFilename::WheelFilename(wheel) = filename {
            form_metadata.push(("pyversion", wheel.python_tags().iter().join(".")));
        } else {
            form_metadata.push(("pyversion", "source".to_string()));
        }

        let mut add_option = |name, value: Option<String>| {
            if let Some(some) = value {
                form_metadata.push((name, some));
            }
        };

        add_option("author", author);
        add_option("author_email", author_email);
        add_option("description", description);
        add_option("description_content_type", description_content_type);
        add_option("download_url", download_url);
        add_option("home_page", home_page);
        add_option("keywords", keywords.map(|keywords| keywords.as_metadata()));
        add_option("license", license);
        add_option("license_expression", license_expression);
        add_option("maintainer", maintainer);
        add_option("maintainer_email", maintainer_email);
        add_option("summary", summary);

        // The GitLab PyPI repository API implementation requires this metadata field and twine always
        // includes it in the request, even when it's empty.
        form_metadata.push(("requires_python", requires_python.unwrap_or(String::new())));

        let mut add_vec = |name, values: Vec<String>| {
            for value in values {
                form_metadata.push((name, value));
            }
        };

        add_vec("classifiers", classifiers);
        add_vec("dynamic", dynamic);
        add_vec("license_file", license_files);
        add_vec("obsoletes_dist", obsoletes_dist);
        add_vec("platform", platforms);
        add_vec("project_urls", project_urls.to_vec_str());
        add_vec("provides_dist", provides_dist);
        add_vec("provides_extra", provides_extra);
        add_vec("import_names", import_names);
        add_vec("import_namespaces", import_namespaces);
        add_vec("requires_dist", requires_dist);
        add_vec("requires_external", requires_external);

        Self(form_metadata)
    }

    /// Returns an iterator over the metadata fields.
    fn iter(&self) -> std::slice::Iter<'_, (&'static str, String)> {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a FormMetadata {
    type Item = &'a (&'a str, String);
    type IntoIter = std::slice::Iter<'a, (&'a str, String)>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PublishSession<'_> {
    /// Build the upload request.
    ///
    /// Returns the [`RequestBuilder`] and the reporter progress bar ID.
    async fn build_upload_request(
        &self,
        prepared: &PreparedDistribution,
        form_metadata: &FormMetadata,
        attestations: Option<&str>,
        registry: &SafeUrl,
        reporter: Arc<impl Reporter>,
    ) -> Result<(RequestBuilder<'_>, usize), PublishPrepareError> {
        let credentials = self.credentials.as_credentials();
        let mut form = Form::new();
        for (key, value) in form_metadata.iter() {
            form = form.text(*key, value.clone());
        }

        let file = File::open(&prepared.file).await?;
        let file_size = file.metadata().await?.len();
        let idx = reporter.on_upload_start(&prepared.filename.to_string(), Some(file_size));
        let reader = ProgressReader::new(file, move |read| {
            reporter.on_upload_progress(idx, read as u64);
        });
        // Stream wrapping puts a static lifetime requirement on the reader (so the request doesn't have
        // a lifetime) -> callback needs to be static -> reporter reference needs to be Arc'd.
        let file_reader = Body::wrap_stream(ReaderStream::new(reader));
        // Preserve the original filename in the upload form for registry compatibility.
        // See <https://github.com/astral-sh/uv/issues/8030>.
        let part = Part::stream_with_length(file_reader, file_size)
            .file_name(prepared.raw_filename.clone());
        form = form.part("content", part);

        if let Some(attestations) = attestations {
            form = form.text("attestations", attestations.to_string());
        }

        // If we have a username but no password, attach the username to the URL so the authentication
        // middleware can find the matching password.
        let url = if let Some(username) = credentials
            .username()
            .filter(|_| credentials.password().is_none())
        {
            let mut url = registry.clone();
            let _ = url.set_username(username);
            url
        } else {
            registry.clone()
        };

        let mut request = self
            .upload_client
            .for_host(&url)
            .post(url)
            .multipart(form)
            // Ask PyPI for a structured error messages instead of HTML-markup error messages.
            // For other registries, we ask them to return plain text over HTML. See
            // [`PublishSendError::extract_error_message`].
            .header(
                ACCEPT,
                "application/json;q=0.9, text/plain;q=0.8, text/html;q=0.7",
            );

        match credentials.as_ref() {
            Credentials::Basic { password, .. } => {
                if password.is_some() {
                    debug!("Using HTTP Basic authentication");
                    request = request.header(AUTHORIZATION, credentials.to_header_value()?);
                }
            }
            Credentials::Bearer { .. } => {
                debug!("Using Bearer token authentication");
                request = request.header(AUTHORIZATION, credentials.to_header_value()?);
            }
        }

        Ok((request, idx))
    }

    /// Log response information and map response to an error variant if not successful.
    async fn handle_response(
        registry: &SafeUrl,
        response: Response,
    ) -> Result<(), PublishSendError> {
        let status_code = response.status();
        debug!("Response code for {registry}: {status_code}");
        trace!("Response headers for {registry}: {response:?}");

        if status_code.is_success() {
            if enabled!(Level::TRACE) {
                match response.text().await {
                    Ok(response_content) => {
                        trace!("Response content for {registry}: {response_content}");
                    }
                    Err(err) => {
                        trace!("Failed to read response content for {registry}: {err}");
                    }
                }
            }
            return Ok(());
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|content_type| content_type.to_str().ok())
            .map(ToString::to_string);
        let upload_error = response.bytes().await.map_err(|err| {
            if status_code == StatusCode::METHOD_NOT_ALLOWED {
                PublishSendError::MethodNotAllowedNoBody
            } else {
                PublishSendError::StatusNoBody(status_code, err)
            }
        })?;
        let upload_error = String::from_utf8_lossy(&upload_error);

        trace!("Response content for non-200 response for {registry}: {upload_error}");

        debug!("Upload error response: {upload_error}");

        // That's most likely the simple index URL, not the upload URL.
        if status_code == StatusCode::METHOD_NOT_ALLOWED {
            return Err(PublishSendError::MethodNotAllowed(
                PublishSendError::extract_error_message(
                    upload_error.to_string(),
                    content_type.as_deref(),
                ),
            ));
        }

        // Try to parse as RFC 9457 Problem Details.
        if content_type
            .as_deref()
            .is_some_and(|content_type| is_media_type(content_type, ProblemDetails::CONTENT_TYPE))
            && let Some(problem) = ProblemDetails::try_from_response_body(upload_error.as_bytes())
            && problem.message().is_some()
        {
            return Err(PublishSendError::StatusProblemDetails(status_code, problem));
        }

        // Raced uploads of the same file are handled by the caller.
        Err(PublishSendError::Status(
            status_code,
            PublishSendError::extract_error_message(
                upload_error.to_string(),
                content_type.as_deref(),
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;

    use async_compression::tokio::write::GzipEncoder;
    use insta::{allow_duplicates, assert_debug_snapshot, assert_snapshot};
    use itertools::Itertools;
    use reqwest::StatusCode;
    use tar_codec::{ArchiveBuilder as _, EntryMetadata, TarEncoder};
    use tempfile::NamedTempFile;
    use test_case::test_case;
    use tokio::io::AsyncWriteExt as _;
    use uv_auth::{Credentials, CredentialsPrompt, CredentialsPromptError};
    use uv_client::{AuthIntegration, BaseClient, BaseClientBuilder, RedirectPolicy};
    use uv_distribution_filename::DistFilename;
    use uv_metadata::read_archive_metadata;
    use uv_pypi_types::{HashDigest, Metadata23};
    use uv_redacted::SafeUrl;
    use uv_static::TarBackend;

    use crate::{
        FormMetadata, PublishError, PublishOutcome, PublishPrepareError, PublishSendError,
        PublishSession, PublishingCredentials, Reporter, UploadOutcome, diagnostic_for_error,
        group_files, source_dist_pkg_info,
    };
    use uv_errors::{ErrorOptions, Hints, write_error_chain_with_options};
    use wiremock::matchers::{basic_auth, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct DummyReporter;

    impl Reporter for DummyReporter {
        fn on_progress(&self, _name: &str, _id: usize) {}
        fn on_upload_start(&self, _name: &str, _size: Option<u64>) -> usize {
            0
        }
        fn on_upload_progress(&self, _id: usize, _inc: u64) {}
        fn on_upload_complete(&self, _id: usize) {}
        fn on_hash_start(&self, _name: &DistFilename, _size: Option<u64>) -> usize {
            0
        }
        fn on_hash_progress(&self, _id: usize, _inc: u64) {}
        fn on_hash_complete(&self, _id: usize) {}
    }

    /// A write-only file makes the ZIP reader wrap a filesystem error during metadata discovery.
    #[test]
    fn wheel_metadata_read_error() -> Result<(), Box<dyn std::error::Error>> {
        let file = NamedTempFile::new()?;
        file.as_file().set_len(64)?;
        let write_only = fs_err::OpenOptions::new().write(true).open(file.path())?;
        let filename = "example-1.0-py3-none-any.whl".parse()?;
        let err = read_archive_metadata(&filename, io::BufReader::new(write_only))
            .expect_err("reading a write-only file should fail");
        assert!(!PublishPrepareError::from(err).is_validation_failure());
        Ok(())
    }

    /// A corrupt ZIP64 locator can request a seek beyond the filesystem's offset range.
    #[tokio::test]
    async fn wheel_invalid_zip64_offset() -> io::Result<()> {
        // A 20-byte ZIP64 locator followed by a 22-byte end-of-central-directory record.
        let mut archive = [0u8; 42];
        archive[..4].copy_from_slice(b"PK\x06\x07");
        archive[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        archive[16..20].copy_from_slice(&1u32.to_le_bytes());
        archive[20..24].copy_from_slice(b"PK\x05\x06");

        let file = NamedTempFile::new()?;
        fs_err::write(file.path(), archive)?;
        let filename =
            DistFilename::try_from_normalized_filename("example-1.0-py3-none-any.whl").unwrap();
        let err = super::metadata(file.path(), &filename, TarBackend::default())
            .await
            .expect_err("the ZIP64 offset is outside the archive");
        assert!(err.is_validation_failure(), "{err:?}");
        Ok(())
    }

    async fn source_dist(entries: &[(&str, &[u8])]) -> NamedTempFile {
        let mut bytes = Vec::new();
        {
            let mut gzip = GzipEncoder::new(&mut bytes);
            {
                let mut archive = TarEncoder::new(&mut gzip).builder();
                for (path, contents) in entries {
                    archive
                        .add_file(path, *contents, EntryMetadata::default())
                        .await
                        .expect("test archive entry should be added");
                }
                archive.finish().await.expect("test archive should finish");
            }
            gzip.shutdown().await.expect("gzip stream should finish");
        }

        let file = NamedTempFile::new().expect("temporary file should be created");
        fs_err::write(file.path(), bytes).expect("test archive should be written");
        file
    }

    #[test_case(TarBackend::TarCodec; "tar codec")]
    #[test_case(TarBackend::TokioTar; "tokio tar")]
    #[tokio::test]
    async fn source_dist_pkg_info_reads_single_top_level_file(backend: TarBackend) {
        let expected = b"Metadata-Version: 2.3\nName: example\nVersion: 1.0\n";
        let file = source_dist(&[
            ("example-1.0/nested/PKG-INFO", b"ignored"),
            ("example-1.0/PKG-INFO", expected),
            ("example-1.0/README", b"also ignored"),
        ])
        .await;

        assert_eq!(
            source_dist_pkg_info(file.path(), backend)
                .await
                .expect("top-level PKG-INFO should be read"),
            expected
        );
    }

    #[test_case(TarBackend::TarCodec; "tar codec")]
    #[test_case(TarBackend::TokioTar; "tokio tar")]
    #[tokio::test]
    async fn source_dist_pkg_info_requires_a_file(backend: TarBackend) {
        let file = source_dist(&[("example-1.0/nested/PKG-INFO", b"ignored")]).await;

        assert_matches!(
            source_dist_pkg_info(file.path(), backend).await,
            Err(PublishPrepareError::MissingPkgInfo)
        );
    }

    #[test_case(TarBackend::TarCodec; "tar codec")]
    #[test_case(TarBackend::TokioTar; "tokio tar")]
    #[tokio::test]
    async fn source_dist_pkg_info_rejects_duplicates(backend: TarBackend) {
        let file = source_dist(&[
            ("example-1.0/PKG-INFO", b"first"),
            ("other-1.0/PKG-INFO", b"second"),
        ])
        .await;

        assert_matches!(
            source_dist_pkg_info(file.path(), backend).await,
            Err(PublishPrepareError::MultiplePkgInfo(paths))
                if paths == ["example-1.0/PKG-INFO", "other-1.0/PKG-INFO"]
        );
    }

    fn test_session(registry: SafeUrl, client: &BaseClient) -> PublishSession<'_> {
        PublishSession::new(
            registry,
            PublishingCredentials::Supplied(Credentials::basic(
                Some("ferris".to_string()),
                Some("F3RR!S".to_string()),
            )),
            client,
            client,
            client.retry_policy(),
            TarBackend::default(),
        )
    }

    async fn mock_server_upload(mock_server: &MockServer) -> Result<UploadOutcome, PublishError> {
        let raw_filename = "tqdm-4.66.1-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl";
        let file = PathBuf::from("../../test/links/").join(raw_filename);
        let mut preparation =
            PublishSession::prepare(vec![file.to_string_lossy().into_owned()], false)?;

        let client = BaseClientBuilder::default()
            .redirect(RedirectPolicy::NoRedirect)
            .retries(0)
            .auth_integration(AuthIntegration::NoAuthMiddleware)
            .build()
            .expect("failed to build base client");

        let registry =
            SafeUrl::parse(&format!("{}/final", mock_server.uri())).expect("Valid registry URL");
        let mut session = test_session(registry, &client);
        let prepared = preparation.pop().expect("Distribution should be found");
        let result = session.upload(prepared, Arc::new(DummyReporter)).await;
        let outcome = match &result {
            Ok(UploadOutcome::Uploaded | UploadOutcome::AlreadyExists) => PublishOutcome::Success,
            Err(_) => PublishOutcome::Failed,
        };
        session
            .finalize(outcome)
            .await
            .expect("Finalization failed");
        result
    }

    #[test]
    fn test_group_files() {
        // Fisher-Yates shuffle.
        fn shuffle<T>(vec: &mut [T]) {
            let n: usize = vec.len();
            for i in 0..(n - 1) {
                let j = (fastrand::usize(..)) % (n - i) + i;
                vec.swap(i, j);
            }
        }

        let valid_sdist = "dist/acme-1.2.3.tar.gz";
        let valid_sdist_publish_attestation = format!("{valid_sdist}.publish.attestation");
        let valid_sdist_build_attestation = format!("{valid_sdist}.build.attestation");
        let valid_sdist_frob_attestation = format!("{valid_sdist}.frob.attestation");

        let valid_wheel = "dist/acme-1.2.3-py3-none-any.whl";
        let valid_wheel_publish_attestation = format!("{valid_wheel}.publish.attestation");
        let valid_wheel_build_attestation = format!("{valid_wheel}.build.attestation");
        let valid_wheel_frob_attestation = format!("{valid_wheel}.frob.attestation");

        let invalid_sdist = "dist/nudnik.tar.gz";
        let invalid_wheel = "dist/nudnik.whl";
        let valid_sdist_invalid_attestation = format!("{valid_sdist}.attestation");
        let invalid_attestation = "dist/nudnik.attestation";

        // Valid sdists/wheels without attestations
        {
            let dists = [valid_sdist, valid_wheel];

            let mut groups = group_files(dists.iter().map(PathBuf::from).collect(), false);
            groups.sort_by_key(|group| group.raw_filename.clone());

            assert_debug_snapshot!(groups, @r#"
            [
                PreparedDistribution {
                    file: "dist/acme-1.2.3-py3-none-any.whl",
                    raw_filename: "acme-1.2.3-py3-none-any.whl",
                    filename: WheelFilename(
                        WheelFilename {
                            name: PackageName(
                                "acme",
                            ),
                            version: "1.2.3",
                            tags: Small {
                                small: WheelTagSmall {
                                    python_tag: Python {
                                        major: 3,
                                        minor: None,
                                    },
                                    abi_tag: None,
                                    platform_tag: Any,
                                },
                            },
                        },
                    ),
                    attestations: [],
                },
                PreparedDistribution {
                    file: "dist/acme-1.2.3.tar.gz",
                    raw_filename: "acme-1.2.3.tar.gz",
                    filename: SourceDistFilename(
                        SourceDistFilename {
                            name: PackageName(
                                "acme",
                            ),
                            version: "1.2.3",
                            extension: TarGz,
                        },
                    ),
                    attestations: [],
                },
            ]
            "#);
        }

        // Valid sdists/wheels with attestations in various orders.
        {
            let mut dists = vec![
                valid_sdist,
                &valid_sdist_publish_attestation,
                &valid_sdist_build_attestation,
                &valid_sdist_frob_attestation,
                valid_wheel,
                &valid_wheel_build_attestation,
                &valid_wheel_publish_attestation,
                &valid_wheel_frob_attestation,
            ];

            allow_duplicates! {
                for _ in 0..5 {
                    shuffle(&mut dists);

                    let mut groups =
                        group_files(dists.iter().map(PathBuf::from).collect(), false);
                    groups.sort_by_key(|group| group.raw_filename.clone());

                    assert_debug_snapshot!(groups, @r#"
                    [
                        PreparedDistribution {
                            file: "dist/acme-1.2.3-py3-none-any.whl",
                            raw_filename: "acme-1.2.3-py3-none-any.whl",
                            filename: WheelFilename(
                                WheelFilename {
                                    name: PackageName(
                                        "acme",
                                    ),
                                    version: "1.2.3",
                                    tags: Small {
                                        small: WheelTagSmall {
                                            python_tag: Python {
                                                major: 3,
                                                minor: None,
                                            },
                                            abi_tag: None,
                                            platform_tag: Any,
                                        },
                                    },
                                },
                            ),
                            attestations: [
                                "dist/acme-1.2.3-py3-none-any.whl.build.attestation",
                                "dist/acme-1.2.3-py3-none-any.whl.frob.attestation",
                                "dist/acme-1.2.3-py3-none-any.whl.publish.attestation",
                            ],
                        },
                        PreparedDistribution {
                            file: "dist/acme-1.2.3.tar.gz",
                            raw_filename: "acme-1.2.3.tar.gz",
                            filename: SourceDistFilename(
                                SourceDistFilename {
                                    name: PackageName(
                                        "acme",
                                    ),
                                    version: "1.2.3",
                                    extension: TarGz,
                                },
                            ),
                            attestations: [
                                "dist/acme-1.2.3.tar.gz.build.attestation",
                                "dist/acme-1.2.3.tar.gz.frob.attestation",
                                "dist/acme-1.2.3.tar.gz.publish.attestation",
                            ],
                        },
                    ]
                    "#);
                }
            }
        }

        // Valid sdists/wheels with attestations in various orders, but
        // attestations are disabled while grouping.
        {
            let mut dists = vec![
                valid_sdist,
                &valid_sdist_publish_attestation,
                &valid_sdist_build_attestation,
                &valid_sdist_frob_attestation,
                valid_wheel,
                &valid_wheel_build_attestation,
                &valid_wheel_publish_attestation,
                &valid_wheel_frob_attestation,
            ];

            allow_duplicates! {
                for _ in 0..5 {
                    shuffle(&mut dists);

                    let mut groups =
                        group_files(dists.iter().map(PathBuf::from).collect(), true);
                    groups.sort_by_key(|group| group.raw_filename.clone());

                    assert_debug_snapshot!(groups, @r#"
                    [
                        PreparedDistribution {
                            file: "dist/acme-1.2.3-py3-none-any.whl",
                            raw_filename: "acme-1.2.3-py3-none-any.whl",
                            filename: WheelFilename(
                                WheelFilename {
                                    name: PackageName(
                                        "acme",
                                    ),
                                    version: "1.2.3",
                                    tags: Small {
                                        small: WheelTagSmall {
                                            python_tag: Python {
                                                major: 3,
                                                minor: None,
                                            },
                                            abi_tag: None,
                                            platform_tag: Any,
                                        },
                                    },
                                },
                            ),
                            attestations: [],
                        },
                        PreparedDistribution {
                            file: "dist/acme-1.2.3.tar.gz",
                            raw_filename: "acme-1.2.3.tar.gz",
                            filename: SourceDistFilename(
                                SourceDistFilename {
                                    name: PackageName(
                                        "acme",
                                    ),
                                    version: "1.2.3",
                                    extension: TarGz,
                                },
                            ),
                            attestations: [],
                        },
                    ]
                    "#);
                }
            }
        }

        // Invalid dist/attestation filenames get ignored.
        {
            let dists = [
                valid_sdist,
                &valid_sdist_frob_attestation,
                valid_wheel,
                &valid_wheel_build_attestation,
                invalid_sdist,
                invalid_wheel,
                &valid_sdist_invalid_attestation,
                invalid_attestation,
            ];

            let groups = group_files(dists.iter().map(PathBuf::from).collect(), false);
            assert_debug_snapshot!(groups, @r#"
            [
                PreparedDistribution {
                    file: "dist/acme-1.2.3-py3-none-any.whl",
                    raw_filename: "acme-1.2.3-py3-none-any.whl",
                    filename: WheelFilename(
                        WheelFilename {
                            name: PackageName(
                                "acme",
                            ),
                            version: "1.2.3",
                            tags: Small {
                                small: WheelTagSmall {
                                    python_tag: Python {
                                        major: 3,
                                        minor: None,
                                    },
                                    abi_tag: None,
                                    platform_tag: Any,
                                },
                            },
                        },
                    ),
                    attestations: [
                        "dist/acme-1.2.3-py3-none-any.whl.build.attestation",
                    ],
                },
                PreparedDistribution {
                    file: "dist/acme-1.2.3.tar.gz",
                    raw_filename: "acme-1.2.3.tar.gz",
                    filename: SourceDistFilename(
                        SourceDistFilename {
                            name: PackageName(
                                "acme",
                            ),
                            version: "1.2.3",
                            extension: TarGz,
                        },
                    ),
                    attestations: [
                        "dist/acme-1.2.3.tar.gz.frob.attestation",
                    ],
                },
            ]
            "#);
        }
    }

    #[test]
    fn form_metadata_import_names() {
        let filename = DistFilename::try_from_normalized_filename("pkg-1.0.0.tar.gz").unwrap();
        let sha256_hash: HashDigest =
            "sha256:0123012301230123012301230123012301230123012301230123012301230123"
                .parse()
                .unwrap();
        let blake2b_hash: HashDigest =
            "blake2b:4567456745674567456745674567456745674567456745674567456745674567"
                .parse()
                .unwrap();
        let metadata = Metadata23 {
            metadata_version: "2.5".to_string(),
            name: "pkg".to_string(),
            version: "1.0.0".to_string(),
            requires_python: Some(">=3.12".to_string()),
            import_names: vec!["spam".to_string(), "spam.eggs; private".to_string()],
            import_namespaces: vec!["zope".to_string()],
            ..Default::default()
        };

        let form_metadata =
            FormMetadata::from_metadata(metadata, &filename, &sha256_hash, &blake2b_hash);
        let formatted_metadata = form_metadata
            .iter()
            .map(|(key, value)| format!("{key}: {value}"))
            .join("\n");

        assert_snapshot!(formatted_metadata, @r###"
        :action: file_upload
        sha256_digest: 0123012301230123012301230123012301230123012301230123012301230123
        blake2_256_digest: 4567456745674567456745674567456745674567456745674567456745674567
        protocol_version: 1
        metadata_version: 2.5
        name: pkg
        version: 1.0.0
        filetype: sdist
        pyversion: source
        requires_python: >=3.12
        import_names: spam
        import_names: spam.eggs; private
        import_namespaces: zope
        "###);
    }
    /// Snapshot the data we send for an upload request for a source distribution.
    #[tokio::test]
    async fn upload_request_source_dist() {
        let _preview = uv_preview::test::with_features(&[]);
        let raw_filename = "tqdm-999.0.0.tar.gz";
        let file = PathBuf::from("../../test/links/").join(raw_filename);
        let mut preparation =
            PublishSession::prepare(vec![file.to_string_lossy().into_owned()], false)
                .expect("Distribution inputs should be collected");

        let client = BaseClientBuilder::default()
            .redirect(RedirectPolicy::NoRedirect)
            .retries(0)
            .build()
            .expect("Failed to build client");
        let registry = SafeUrl::parse("https://example.org/upload").expect("Valid registry URL");
        let session = test_session(registry, &client);
        let prepared = preparation.pop().expect("Distribution should be found");
        let (form_metadata, attestations, _) = prepared
            .read_metadata(Arc::new(DummyReporter), TarBackend::default(), None)
            .await
            .expect("Failed to read upload metadata");

        let formatted_metadata = form_metadata
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .join("\n");
        assert_snapshot!(&formatted_metadata, @"
        :action: file_upload
        sha256_digest: 89fa05cffa7f457658373b85de302d24d0c205ceda2819a8739e324b75e9430b
        blake2_256_digest: 40ab79b48c4e289e4990f7e689177adae4096c07a634034eb1d10c0b6700e4d2
        protocol_version: 1
        metadata_version: 2.3
        name: tqdm
        version: 999.0.0
        filetype: sdist
        pyversion: source
        author_email: Charlie Marsh <charlie.r.marsh@gmail.com>
        description: # tqdm

        [![PyPI - Version](https://img.shields.io/pypi/v/tqdm.svg)](https://pypi.org/project/tqdm)
        [![PyPI - Python Version](https://img.shields.io/pypi/pyversions/tqdm.svg)](https://pypi.org/project/tqdm)

        -----

        **Table of Contents**

        - [Installation](#installation)
        - [License](#license)

        ## Installation

        ```console
        pip install tqdm
        ```

        ## License

        `tqdm` is distributed under the terms of the [MIT](https://spdx.org/licenses/MIT.html) license.

        description_content_type: text/markdown
        license_expression: MIT
        requires_python: >=3.8
        classifiers: Development Status :: 4 - Beta
        classifiers: Programming Language :: Python
        classifiers: Programming Language :: Python :: 3.8
        classifiers: Programming Language :: Python :: 3.9
        classifiers: Programming Language :: Python :: 3.10
        classifiers: Programming Language :: Python :: 3.11
        classifiers: Programming Language :: Python :: 3.12
        classifiers: Programming Language :: Python :: Implementation :: CPython
        classifiers: Programming Language :: Python :: Implementation :: PyPy
        license_file: LICENSE.txt
        project_urls: Documentation, https://github.com/unknown/tqdm#readme
        project_urls: Issues, https://github.com/unknown/tqdm/issues
        project_urls: Source, https://github.com/unknown/tqdm
        ");

        let (request, _) = session
            .build_upload_request(
                &prepared,
                &form_metadata,
                attestations.as_deref(),
                &session.publish_url,
                Arc::new(DummyReporter),
            )
            .await
            .unwrap();

        insta::with_settings!({
            filters => [("boundary=[0-9a-f-]+", "boundary=[...]")],
        }, {
            assert_debug_snapshot!(&request.raw_builder(), @r#"
            RequestBuilder {
                inner: RequestBuilder {
                    method: POST,
                    url: Url {
                        scheme: "https",
                        cannot_be_a_base: false,
                        username: "",
                        password: None,
                        host: Some(
                            Domain(
                                "example.org",
                            ),
                        ),
                        port: None,
                        path: "/upload",
                        query: None,
                        fragment: None,
                    },
                    headers: {
                        "content-type": "multipart/form-data; boundary=[...]",
                        "content-length": "7000",
                        "accept": "application/json;q=0.9, text/plain;q=0.8, text/html;q=0.7",
                        "authorization": Sensitive,
                    },
                },
                ..
            }
            "#);
        });
        drop(request);
        session
            .finalize(PublishOutcome::DryRun)
            .await
            .expect("Finalization failed");
    }

    /// Snapshot the data we send for an upload request for a wheel.
    #[tokio::test]
    async fn upload_request_wheel() {
        let raw_filename = "tqdm-4.66.1-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl";
        let file = PathBuf::from("../../test/links/").join(raw_filename);
        let mut preparation =
            PublishSession::prepare(vec![file.to_string_lossy().into_owned()], false)
                .expect("Distribution inputs should be collected");

        let client = BaseClientBuilder::default()
            .redirect(RedirectPolicy::NoRedirect)
            .retries(0)
            .build()
            .expect("Failed to build client");
        let registry = SafeUrl::parse("https://example.org/upload").expect("Valid registry URL");
        let session = test_session(registry, &client);
        let prepared = preparation.pop().expect("Distribution should be found");
        let (form_metadata, attestations, _) = prepared
            .read_metadata(Arc::new(DummyReporter), TarBackend::default(), None)
            .await
            .expect("Failed to read upload metadata");

        let formatted_metadata = form_metadata
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .join("\n");
        assert_snapshot!(&formatted_metadata, @r#"
        :action: file_upload
        sha256_digest: 0d88ca657bc6b64995ca416e0c59c71af85cc10015d940fa446c42a8b485ee1c
        blake2_256_digest: 33d4e92517a16e3fa0c0893de0c7e4d46a2c38adab148dd2ff66eb47481d19cd
        protocol_version: 1
        metadata_version: 2.1
        name: tqdm
        version: 4.66.1
        filetype: bdist_wheel
        pyversion: py3
        description_content_type: text/x-rst
        keywords: progressbar,progressmeter,progress,bar,meter,rate,eta,console,terminal,time
        license: MPL-2.0 AND MIT
        maintainer_email: tqdm developers <devs@tqdm.ml>
        summary: Fast, Extensible Progress Meter
        requires_python: >=3.7
        classifiers: Development Status :: 5 - Production/Stable
        classifiers: Environment :: Console
        classifiers: Environment :: MacOS X
        classifiers: Environment :: Other Environment
        classifiers: Environment :: Win32 (MS Windows)
        classifiers: Environment :: X11 Applications
        classifiers: Framework :: IPython
        classifiers: Framework :: Jupyter
        classifiers: Intended Audience :: Developers
        classifiers: Intended Audience :: Education
        classifiers: Intended Audience :: End Users/Desktop
        classifiers: Intended Audience :: Other Audience
        classifiers: Intended Audience :: System Administrators
        classifiers: License :: OSI Approved :: MIT License
        classifiers: License :: OSI Approved :: Mozilla Public License 2.0 (MPL 2.0)
        classifiers: Operating System :: MacOS
        classifiers: Operating System :: MacOS :: MacOS X
        classifiers: Operating System :: Microsoft
        classifiers: Operating System :: Microsoft :: MS-DOS
        classifiers: Operating System :: Microsoft :: Windows
        classifiers: Operating System :: POSIX
        classifiers: Operating System :: POSIX :: BSD
        classifiers: Operating System :: POSIX :: BSD :: FreeBSD
        classifiers: Operating System :: POSIX :: Linux
        classifiers: Operating System :: POSIX :: SunOS/Solaris
        classifiers: Operating System :: Unix
        classifiers: Programming Language :: Python
        classifiers: Programming Language :: Python :: 3
        classifiers: Programming Language :: Python :: 3.7
        classifiers: Programming Language :: Python :: 3.8
        classifiers: Programming Language :: Python :: 3.9
        classifiers: Programming Language :: Python :: 3.10
        classifiers: Programming Language :: Python :: 3.11
        classifiers: Programming Language :: Python :: 3 :: Only
        classifiers: Programming Language :: Python :: Implementation
        classifiers: Programming Language :: Python :: Implementation :: IronPython
        classifiers: Programming Language :: Python :: Implementation :: PyPy
        classifiers: Programming Language :: Unix Shell
        classifiers: Topic :: Desktop Environment
        classifiers: Topic :: Education :: Computer Aided Instruction (CAI)
        classifiers: Topic :: Education :: Testing
        classifiers: Topic :: Office/Business
        classifiers: Topic :: Other/Nonlisted Topic
        classifiers: Topic :: Software Development :: Build Tools
        classifiers: Topic :: Software Development :: Libraries
        classifiers: Topic :: Software Development :: Libraries :: Python Modules
        classifiers: Topic :: Software Development :: Pre-processors
        classifiers: Topic :: Software Development :: User Interfaces
        classifiers: Topic :: System :: Installation/Setup
        classifiers: Topic :: System :: Logging
        classifiers: Topic :: System :: Monitoring
        classifiers: Topic :: System :: Shells
        classifiers: Topic :: Terminals
        classifiers: Topic :: Utilities
        license_file: LICENCE
        project_urls: homepage, https://tqdm.github.io
        project_urls: repository, https://github.com/tqdm/tqdm
        project_urls: changelog, https://tqdm.github.io/releases
        project_urls: wiki, https://github.com/tqdm/tqdm/wiki
        provides_extra: dev
        provides_extra: notebook
        provides_extra: slack
        provides_extra: telegram
        requires_dist: colorama ; platform_system == "Windows"
        requires_dist: pytest >=6 ; extra == 'dev'
        requires_dist: pytest-cov ; extra == 'dev'
        requires_dist: pytest-timeout ; extra == 'dev'
        requires_dist: pytest-xdist ; extra == 'dev'
        requires_dist: ipywidgets >=6 ; extra == 'notebook'
        requires_dist: slack-sdk ; extra == 'slack'
        requires_dist: requests ; extra == 'telegram'
        "#);

        let (request, _) = session
            .build_upload_request(
                &prepared,
                &form_metadata,
                attestations.as_deref(),
                &session.publish_url,
                Arc::new(DummyReporter),
            )
            .await
            .unwrap();

        insta::with_settings!({
            filters => [("boundary=[0-9a-f-]+", "boundary=[...]")],
        }, {
            assert_debug_snapshot!(&request.raw_builder(), @r#"
            RequestBuilder {
                inner: RequestBuilder {
                    method: POST,
                    url: Url {
                        scheme: "https",
                        cannot_be_a_base: false,
                        username: "",
                        password: None,
                        host: Some(
                            Domain(
                                "example.org",
                            ),
                        ),
                        port: None,
                        path: "/upload",
                        query: None,
                        fragment: None,
                    },
                    headers: {
                        "content-type": "multipart/form-data; boundary=[...]",
                        "content-length": "19527",
                        "accept": "application/json;q=0.9, text/plain;q=0.8, text/html;q=0.7",
                        "authorization": Sensitive,
                    },
                },
                ..
            }
            "#);
        });
        drop(request);
        session
            .finalize(PublishOutcome::DryRun)
            .await
            .expect("Finalization failed");
    }

    /// Entered credentials must survive cache updates for subsequent files. If they are rejected,
    /// the upload must terminate without another authentication retry.
    #[tokio::test]
    async fn upload_rejected_prompt_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(basic_auth("reader", "read-password"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(basic_auth("writer", "secret"))
            .respond_with(ResponseTemplate::new(200))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(basic_auth("writer", "secret"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;

        let registry = SafeUrl::parse(&server.uri()).expect("Valid registry URL");
        let prompt = CredentialsPrompt::new(|| {
            Ok(Some(Credentials::basic(
                Some("writer".to_string()),
                Some("secret".to_string()),
            )))
        });
        let client_builder = BaseClientBuilder::default()
            .auth_integration(AuthIntegration::OnlyAuthenticated)
            .credentials_prompt(prompt.clone())
            .retries(0);
        client_builder.store_credentials(
            &registry,
            Credentials::basic(
                Some("reader".to_string()),
                Some("read-password".to_string()),
            ),
        );
        let client = client_builder.build().expect("Client should build");
        let mut session = PublishSession::new(
            registry,
            PublishingCredentials::Supplied(Credentials::basic(None, None)),
            &client,
            &client,
            client.retry_policy(),
            TarBackend::default(),
        )
        .with_credentials_prompt(prompt);
        let prepared = PublishSession::prepare(
            vec!["../../test/links/ok-1.0.0-py3-none-any.whl".to_string()],
            false,
        )
        .expect("Distribution should be found")
        .pop()
        .expect("One distribution");

        assert_matches!(
            session
                .upload(prepared, Arc::new(DummyReporter))
                .await
                .expect("Prompted credentials should authenticate the upload"),
            UploadOutcome::Uploaded
        );

        // The next file's index check can reload read credentials into the shared cache.
        client_builder.store_credentials(
            &SafeUrl::parse(&server.uri()).expect("Valid registry URL"),
            Credentials::basic(
                Some("reader".to_string()),
                Some("read-password".to_string()),
            ),
        );
        let prepared = PublishSession::prepare(
            vec!["../../test/links/ok-2.0.0-py3-none-any.whl".to_string()],
            false,
        )
        .expect("Distribution should be found")
        .pop()
        .expect("One distribution");

        let err = session
            .upload(prepared, Arc::new(DummyReporter))
            .await
            .expect_err("Prompted credentials should be rejected");
        assert_matches!(err, PublishError::PublishSend(_, _, err)
            if matches!(*err, PublishSendError::Status(StatusCode::UNAUTHORIZED, _)));
        assert_eq!(
            server
                .received_requests()
                .await
                .expect("Recorded requests")
                .len(),
            3
        );
        session
            .finalize(PublishOutcome::Failed)
            .await
            .expect("Finalization should succeed");
    }

    /// Supplying a username explicitly must not allow an interactive replacement on rejection.
    #[tokio::test]
    async fn upload_rejected_explicit_username() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(basic_auth("writer", ""))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;

        let registry = SafeUrl::parse(&server.uri()).expect("Valid registry URL");
        let prompt = CredentialsPrompt::new(|| {
            Err(CredentialsPromptError::ReadUsername(io::Error::other(
                "Unexpected prompt",
            )))
        });
        let client = BaseClientBuilder::default()
            .auth_integration(AuthIntegration::OnlyAuthenticated)
            .credentials_prompt(prompt.clone())
            .retries(0)
            .build()
            .expect("Client should build");
        let mut session = PublishSession::new(
            registry,
            PublishingCredentials::Supplied(Credentials::basic(Some("writer".to_string()), None)),
            &client,
            &client,
            client.retry_policy(),
            TarBackend::default(),
        )
        .with_credentials_prompt(prompt);
        let prepared = PublishSession::prepare(
            vec!["../../test/links/ok-1.0.0-py3-none-any.whl".to_string()],
            false,
        )
        .expect("Distribution should be found")
        .pop()
        .expect("One distribution");

        let err = session
            .upload(prepared, Arc::new(DummyReporter))
            .await
            .expect_err("Explicit username should be rejected");
        assert_matches!(err, PublishError::PublishSend(_, _, err)
            if matches!(*err, PublishSendError::Status(StatusCode::UNAUTHORIZED, _)));
        assert_eq!(
            server
                .received_requests()
                .await
                .expect("Recorded requests")
                .len(),
            1
        );
        session
            .finalize(PublishOutcome::Failed)
            .await
            .expect("Finalization should succeed");
    }

    #[tokio::test]
    async fn upload_redirect_308() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/final"))
            .respond_with(
                ResponseTemplate::new(308)
                    .insert_header("Location", format!("{}/final/", mock_server.uri())),
            )
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/final/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        assert_eq!(
            mock_server_upload(&mock_server)
                .await
                .expect("Upload failed"),
            UploadOutcome::Uploaded
        );
    }

    #[tokio::test]
    async fn upload_infinite_redirects() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/final"))
            .respond_with(
                ResponseTemplate::new(308)
                    .insert_header("Location", format!("{}/final/", mock_server.uri())),
            )
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/final/"))
            .respond_with(
                ResponseTemplate::new(308)
                    .insert_header("Location", format!("{}/final", mock_server.uri())),
            )
            .mount(&mock_server)
            .await;

        let err = mock_server_upload(&mock_server).await.unwrap_err();

        let mut capture = String::new();
        write_error_chain_with_options(
            &err,
            &Hints::none(),
            ErrorOptions::default()
                .with_diagnostic(diagnostic_for_error)
                .with_stream(&mut capture),
        )
        .unwrap();

        let capture = capture.replace(&mock_server.uri(), "[SERVER]");
        let capture = capture.replace('\\', "/");
        let capture = anstream::adapter::strip_str(&capture);
        assert_snapshot!(
            &capture,
            @"
        error: Failed to publish `../../test/links/tqdm-4.66.1-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl` to `[SERVER]/final`
          cause: Too many redirects, only 10 redirects are allowed
        "
        );
    }

    #[tokio::test]
    async fn upload_redirect_different_realm() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/final"))
            .respond_with(
                ResponseTemplate::new(308)
                    .insert_header("Location", "https://different.auth.tld/final/"),
            )
            .mount(&mock_server)
            .await;

        let err = mock_server_upload(&mock_server).await.unwrap_err();

        let mut capture = String::new();
        write_error_chain_with_options(
            &err,
            &Hints::none(),
            ErrorOptions::default()
                .with_diagnostic(diagnostic_for_error)
                .with_stream(&mut capture),
        )
        .unwrap();

        let capture = capture.replace(&mock_server.uri(), "[SERVER]");
        let capture = capture.replace('\\', "/");
        let capture = anstream::adapter::strip_str(&capture);
        assert_snapshot!(
            &capture,
            @"
        error: Failed to publish `../../test/links/tqdm-4.66.1-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl` to `https://different.auth.tld/final/`
          cause: Redirected URL is not in the same realm. Redirected to: https://different.auth.tld/final/
        "
        );
    }

    /// PyPI returns `application/json` with a `code` field.
    #[tokio::test]
    async fn upload_error_pypi_json() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/final"))
            .respond_with(
                ResponseTemplate::new(400)
                    .insert_header("content-type", "application/json")
                    .set_body_raw(
                        r#"{"message": "The server could not comply with the request since it is either malformed or otherwise incorrect.\n\n\nError: Use 'source' as Python version for an sdist.\n\n", "code": "400 Error: Use 'source' as Python version for an sdist.", "title": "Bad Request"}"#,
                        "application/json",
                    ),
            )
            .mount(&mock_server)
            .await;

        let err = mock_server_upload(&mock_server).await.unwrap_err();

        let mut capture = String::new();
        write_error_chain_with_options(
            &err,
            &Hints::none(),
            ErrorOptions::default()
                .with_diagnostic(diagnostic_for_error)
                .with_stream(&mut capture),
        )
        .unwrap();

        let capture = capture.replace(&mock_server.uri(), "[SERVER]");
        let capture = capture.replace('\\', "/");
        let capture = anstream::adapter::strip_str(&capture);
        assert_snapshot!(
            &capture,
            @"
        error: Failed to publish `../../test/links/tqdm-4.66.1-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl` to `[SERVER]/final`
          cause: Server returned status code 400 Bad Request
          info: The server included the following context:
            |
            | 400 Error: Use 'source' as Python version for an sdist.
            |
        "
        );
    }

    /// Handle `application/problem+json` errors with RFC 9457 Problem Details.
    #[tokio::test]
    async fn upload_error_problem_details() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/final"))
            .respond_with(
                ResponseTemplate::new(400)
                    .insert_header(
                        "content-type",
                        uv_client::ProblemDetails::CONTENT_TYPE,
                    )
                    .set_body_raw(
                        r#"{"type": "about:blank", "status": 400, "title": "Bad Request", "detail": "Missing required field `name`"}"#,
                        uv_client::ProblemDetails::CONTENT_TYPE,
                    ),
            )
            .mount(&mock_server)
            .await;

        let err = mock_server_upload(&mock_server).await.unwrap_err();

        let mut capture = String::new();
        write_error_chain_with_options(
            &err,
            &Hints::none(),
            ErrorOptions::default()
                .with_diagnostic(diagnostic_for_error)
                .with_stream(&mut capture),
        )
        .unwrap();

        let capture = capture.replace(&mock_server.uri(), "[SERVER]");
        let capture = capture.replace('\\', "/");
        let capture = anstream::adapter::strip_str(&capture);
        assert_snapshot!(
            &capture,
            @"
        error: Failed to publish `../../test/links/tqdm-4.66.1-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl` to `[SERVER]/final`
          cause: Server returned status code 400 Bad Request
          info: The server included the following context:
            |
            | Bad Request, Missing required field `name`
            |
        "
        );
    }
}
