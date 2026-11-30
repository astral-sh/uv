use std::collections::{BTreeMap, BTreeSet};
use std::env;

use thiserror::Error;
use uv_distribution_types::{IndexLocations, IndexName, ProxyIndex, ProxyIndexConfigError};
use uv_pep508::VerbatimUrl;
use uv_redacted::policy::Stripped;
use uv_redacted::{SafeUrl, SafeUrlError};
use uv_static::EnvVars;

use crate::{Combine, EnvironmentOptions, IndexOptions, ResolverInstallerOptions};

/// Errors identify the setting without echoing values that may contain credentials.
#[derive(Debug, Error)]
pub enum IndexSettingsError {
    #[error(transparent)]
    Proxy(#[from] ProxyIndexConfigError),
    #[error("`{0}` must be valid UTF-8")]
    NotUnicode(String),
    #[error("Expected `name=URL` in `UV_PROXY_INDEX`")]
    InvalidProxy,
    #[error("Expected a valid proxy name in `UV_PROXY_INDEX`")]
    InvalidName,
    #[error("Invalid upstream index in `{0}`")]
    InvalidTarget(String, #[source] ProxyIndexConfigError),
    #[error("Proxy index `{0}` is missing required setting `{1}`")]
    MissingSetting(IndexName, String),
    #[error("Invalid URL in `{0}`")]
    InvalidUrl(String, #[source] SafeUrlError),
    #[error(
        "Ambiguous URL authority in `{0}`. Percent-encode special characters in the username and password"
    )]
    AmbiguousAuthority(String),
    #[error("Upstream indexes `{0}` and `{1}` share the environment variable `{2}`")]
    AmbiguousName(IndexName, IndexName, String),
}

fn index_env_var(key: &str) -> Result<Option<String>, IndexSettingsError> {
    match env::var(key) {
        Ok(value) => Ok((!value.is_empty()).then_some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(IndexSettingsError::NotUnicode(key.to_owned())),
    }
}

fn parse_url(key: &str, value: &str) -> Result<SafeUrl<Stripped>, IndexSettingsError> {
    let url = SafeUrl::parse(value).map_err(|err| match err {
        SafeUrlError::Url(_) => IndexSettingsError::InvalidUrl(key.to_owned(), err),
        SafeUrlError::AmbiguousAuthority(_) => {
            IndexSettingsError::AmbiguousAuthority(key.to_owned())
        }
    })?;
    Ok(url.with_policy(Stripped))
}

/// Parse proxy declarations and their companions before upstream indexes are known.
pub(super) fn proxy_indexes_from_env() -> Result<Option<Vec<ProxyIndex>>, IndexSettingsError> {
    let Some(value) = index_env_var(EnvVars::UV_PROXY_INDEX)? else {
        return Ok(None);
    };
    let mut proxies = Vec::new();
    for entry in value.split_whitespace() {
        let (name, url) = entry
            .split_once('=')
            .filter(|(name, url)| !name.is_empty() && !url.is_empty())
            .ok_or(IndexSettingsError::InvalidProxy)?;
        let name: IndexName = name.parse().map_err(|_| IndexSettingsError::InvalidName)?;
        let url = VerbatimUrl::from_url(parse_url(EnvVars::UV_PROXY_INDEX, url)?);

        let env_name = name.to_env_var();
        let required = |key: &str| {
            index_env_var(key)?
                .ok_or_else(|| IndexSettingsError::MissingSetting(name.clone(), key.to_owned()))
        };
        let key = EnvVars::proxy_index_proxy_for(&env_name);
        let proxy_for = required(&key)?
            .parse()
            .map_err(|err| IndexSettingsError::InvalidTarget(key, err))?;
        let key = EnvVars::proxy_index_artifact_base_url(&env_name);
        let artifact_base_url = parse_url(&key, &required(&key)?)?;

        let mut proxy = ProxyIndex::new(url.into(), proxy_for, artifact_base_url);
        proxy.name = Some(name);
        proxies.push(proxy);
    }
    Ok(Some(proxies))
}

impl EnvironmentOptions {
    /// Resolve index locations for commands that do not merge resolver options.
    pub fn resolve_index_locations(
        &self,
        indexes: IndexOptions,
    ) -> Result<IndexLocations, IndexSettingsError> {
        let indexes = self.indexes.clone().combine(indexes);
        Ok(indexes.with_artifact_base_urls()?.try_into()?)
    }
}

impl ResolverInstallerOptions {
    /// Merge CLI options with the current configuration and any saved tool receipt.
    ///
    /// Apply upstream URLs to the merged options so tool receipts retain the same URLs as
    /// the resolved settings.
    pub fn combine_with_configured(self, configured: Self) -> Result<Self, IndexSettingsError> {
        let options = self.combine(configured);
        Ok(Self {
            indexes: options.indexes.with_artifact_base_urls()?,
            ..options
        })
    }
}

impl IndexOptions {
    /// Apply upstream artifact URLs after combining indexes from all configuration sources.
    fn with_artifact_base_urls(mut self) -> Result<Self, IndexSettingsError> {
        let (Some(indexes), Some(proxies)) = (&mut self.index, &self.proxy_index) else {
            return Ok(self);
        };
        if self.no_index == Some(true) {
            return Ok(self);
        }
        let mut seen = BTreeSet::new();
        let mut overrides = BTreeMap::new();
        for index in indexes {
            let Some(name) = &index.name else {
                continue;
            };
            if !seen.insert(name) {
                continue;
            }
            if !proxies.iter().any(|proxy| proxy.proxy_for.matches(index)) {
                continue;
            }
            let env_name = name.to_env_var();
            let key = EnvVars::index_artifact_base_url(&env_name);
            let Some(value) = index_env_var(&key)? else {
                continue;
            };
            if let Some(other) = overrides.insert(env_name, name) {
                return Err(IndexSettingsError::AmbiguousName(
                    other.clone(),
                    name.clone(),
                    key,
                ));
            }
            index.artifact_base_url = Some(parse_url(&key, &value)?);
        }
        Ok(self)
    }
}
