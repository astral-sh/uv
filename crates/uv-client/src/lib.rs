pub use base_client::{
    AuthIntegration, BaseClient, BaseClientBuilder, ClientBuildError, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_MAX_REDIRECTS, DEFAULT_READ_TIMEOUT, DEFAULT_READ_TIMEOUT_UPLOAD, DEFAULT_RETRIES,
    ExtraMiddleware, RedirectClientWithMiddleware, RedirectPolicy, RequestBuilder,
    RetryParsingError, TlsCaStores, fetch_with_url_fallback,
};
pub use cached_client::{CacheControl, CachedClient, CachedClientError, DataWithCachePolicy};
pub use download::{BoundedDownload, DownloadTooLarge};
pub use error::{Error, ErrorKind, ProblemDetails, WrappedReqwestError, is_media_type};
pub use file_hash::FileHashError;
pub use flat_index::{FlatIndexClient, FlatIndexEntries, FlatIndexEntry, FlatIndexError};
pub use registry_client::{
    Connectivity, MetadataFormat, MetadataRangeRequest, RegistryClient, RegistryClientBuilder,
    SimpleDetailMetadata, SimpleDetailMetadatum, SimpleIndexMetadata, VersionFiles,
};
pub use resume::{ContentRangeBytes, DownloadResume};
pub(crate) use retry::UvRetryMiddleware;
pub use retry::{RetriableError, RetryState, retryable_on_request_failure};
pub use rkyvutil::OwnedArchive;
pub use tls::{CertificateFileError, Certificates};

mod base_client;
mod cached_client;
mod download;
mod error;
mod file_hash;
mod flat_index;
mod html;
mod httpcache;
mod linehaul;
mod middleware;
mod registry_client;
mod remote_metadata;
mod resume;
mod retry;
mod rkyvutil;
mod tls;
