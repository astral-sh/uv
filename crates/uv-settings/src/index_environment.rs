use std::collections::BTreeMap;
use std::env;

use thiserror::Error;
use uv_distribution_types::{
    Index, IndexLocations, IndexName, IndexUrl, Origin, ProxyIndex, ProxyIndexConfigError,
};
use uv_pep508::VerbatimUrl;
use uv_redacted::policy::Stripped;
use uv_redacted::{SafeUrl, SafeUrlError};
use uv_static::{EnvVars, InvalidEnvironmentVariable, parse_boolish_environment_variable};

use crate::{Combine, EnvironmentOptions, IndexOptions};

/// Errors identify the setting without echoing values that may contain credentials.
#[derive(Debug, Error)]
pub enum IndexSettingsError {
    #[error(transparent)]
    Environment(#[from] InvalidEnvironmentVariable),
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
    #[error("Indexes `{0}` and `{1}` share the environment variable `{2}`")]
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

/// Whether a bare default index may name a proxy for its upstream.
pub(crate) fn default_index_is_proxy() -> Result<bool, IndexSettingsError> {
    Ok(parse_boolish_environment_variable(EnvVars::UV_DEFAULT_INDEX_IS_PROXY)? == Some(true))
}

/// Index declarations for pip, which can receive more indexes from requirements files.
#[derive(Clone)]
pub struct PipIndexOptions {
    index_locations: IndexLocations,
    /// A requirements file can change which index a proxy targets. Keep the original
    /// declarations only when a proxy can stand in for a default.
    declarations: Option<IndexOptions>,
}

impl PipIndexOptions {
    /// Resolve the configured indexes together with the lower-priority requirements file entries.
    pub fn with_requirements(
        self,
        index_url: Option<IndexUrl>,
        extra_index_urls: Vec<IndexUrl>,
        find_links: Vec<IndexUrl>,
        no_index: bool,
    ) -> Result<IndexLocations, IndexSettingsError> {
        let indexes: Vec<_> = extra_index_urls
            .into_iter()
            .map(Index::from_extra_index_url)
            .chain(index_url.map(Index::from_index_url))
            .map(|index| index.with_origin(Origin::RequirementsTxt))
            .collect();
        let flat_index = find_links
            .into_iter()
            .map(Index::from_find_links)
            .map(|index| index.with_origin(Origin::RequirementsTxt));
        if !indexes.is_empty()
            && let Some(mut options) = self.declarations
        {
            options
                .find_links
                .get_or_insert_default()
                .extend(flat_index.map(Into::into));
            options.no_index = Some(options.no_index.unwrap_or_default() || no_index);
            return options.into_index_locations(indexes);
        }
        Ok(self
            .index_locations
            .combine(indexes, flat_index.collect(), no_index)?)
    }

    pub fn into_locations(self) -> IndexLocations {
        self.index_locations
    }
}

impl std::fmt::Debug for PipIndexOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.index_locations.fmt(f)
    }
}

impl EnvironmentOptions {
    /// Validate the command settings, retaining the declarations for requirements files.
    pub fn pip_indexes(
        &self,
        indexes: IndexOptions,
    ) -> Result<PipIndexOptions, IndexSettingsError> {
        let options = self.indexes.clone().combine(indexes);
        let declarations = if default_index_is_proxy()? && options.proxy_index.is_some() {
            Some(options.clone())
        } else {
            None
        };
        Ok(PipIndexOptions {
            index_locations: options.try_into()?,
            declarations,
        })
    }

    /// Resolve index locations for commands that do not merge resolver options.
    pub fn resolve_index_locations(
        &self,
        indexes: IndexOptions,
    ) -> Result<IndexLocations, IndexSettingsError> {
        self.indexes.clone().combine(indexes).try_into()
    }
}

pub(crate) fn apply_artifact_base_urls(indexes: &mut [Index]) -> Result<(), IndexSettingsError> {
    let mut overrides = BTreeMap::new();
    for index in indexes {
        let Some(name) = &index.name else {
            continue;
        };
        let env_name = name.to_env_var();
        let key = EnvVars::index_artifact_base_url(&env_name);
        let Some(value) = index_env_var(&key)? else {
            continue;
        };
        if let Some(other) = overrides.insert(env_name, name) {
            // Only the first declaration of an index name is active.
            if other == name {
                continue;
            }
            return Err(IndexSettingsError::AmbiguousName(
                other.clone(),
                name.clone(),
                key,
            ));
        }
        index.artifact_base_url = Some(parse_url(&key, &value)?);
    }
    Ok(())
}

/// Replace bare proxy defaults with their upstream in the same priority slot.
///
/// Resolve `proxy-for` against the original declarations before changing any defaults.
/// Dropping the mirror instead could let a lower-priority project default take precedence.
pub(crate) fn resolve_proxy_defaults<'a>(
    indexes: &mut [Index],
    proxies: impl Iterator<Item = &'a ProxyIndex>,
) {
    let defaults: Vec<_> = proxies
        .filter_map(|proxy| {
            let upstream = proxy.proxy_for.default_index(indexes.iter())?;
            Some((&proxy.url, upstream.clone()))
        })
        .collect();
    for index in indexes {
        if let Some((_, upstream)) = defaults
            .iter()
            .find(|(url, _)| index.is_bare_default_at(url))
        {
            index.clone_from(upstream);
        }
    }
}
