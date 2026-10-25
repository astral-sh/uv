pub use crate::credentials::{store_credentials, store_credentials_from_url};
pub use crate::git::{GIT, GitError, OFFLINE_PROTOCOL_ENV};
pub use crate::resolver::{
    GitHttpSettings, GitResolver, GitResolverError, RepositoryReference,
    ResolvedRepositoryReference,
};
pub(crate) use crate::source::GitSource;
pub use crate::source::{Fetch, Reporter, is_partial_checkout};

mod credentials;
mod git;
mod rate_limit;
mod resolver;
mod source;
