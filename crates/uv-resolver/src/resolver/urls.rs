use std::collections::BTreeSet;

use either::Either;
use rustc_hash::{FxHashMap, FxHashSet};
use same_file::is_same_file;
use tracing::debug;

use uv_cache_key::CanonicalUrl;
use uv_distribution_types::{RequirementSource, ResolutionRecorder};
use uv_git::GitResolver;
use uv_normalize::PackageName;
use uv_pep508::VerbatimUrl;
use uv_pypi_types::{ParsedDirectoryUrl, ParsedUrl, VerbatimParsedUrl};

use crate::resolver::ForkMap;
use crate::{DependencyMode, Manifest, ResolveError, ResolverEnvironment};

/// The URLs that are allowed for packages.
///
/// These are the URLs used in the root package or by other URL dependencies (including path
/// dependencies). They take precedence over requirements by version (except for the special case
/// where we are in a fork that doesn't use any of the URL(s) used in other forks). Each fork may
/// only use a single URL. Workspace members retain their directory source across all forks, even
/// when their root requirement is excluded by a conflict.
///
/// Workspace member sources are validated here. Other source conflicts are checked within each
/// fork by [`crate::fork_urls::ForkUrls`].
#[derive(Debug, Default)]
pub(crate) struct Urls {
    recorder: Option<ResolutionRecorder>,
    /// URL requirements in overrides. An override URL replaces all requirements and constraints
    /// URLs. There can be multiple URLs for the same package as long as they are in different
    /// forks.
    overrides: ForkMap<VerbatimParsedUrl>,
    /// URLs from regular requirements or from constraints. There can be multiple URLs for the same
    /// package as long as they are in different forks.
    regular: FxHashMap<PackageName, Vec<VerbatimParsedUrl>>,
    /// Directory sources that identify workspace members across all resolution forks.
    workspace_members: FxHashMap<PackageName, VerbatimParsedUrl>,
}

impl Urls {
    /// Collect the names resolved separately in each fork before registry lookup.
    /// We can classify a non-workspace name as local only when it has a single
    /// Git source. An override or a choice of URLs could change that classification.
    pub(super) fn local_sources(
        &self,
        members: &BTreeSet<PackageName>,
    ) -> Option<FxHashSet<PackageName>> {
        if !self.overrides.is_empty()
            || self.workspace_members.len() != members.len()
            || members
                .iter()
                .any(|name| !self.workspace_members.contains_key(name))
        {
            return None;
        }

        let mut names = FxHashSet::from_iter(members.iter().cloned());
        for (name, urls) in &self.regular {
            if members.contains(name) {
                continue;
            }

            let [url] = urls.as_slice() else {
                return None;
            };
            if !matches!(url.parsed_url, ParsedUrl::GitDirectory(_)) {
                return None;
            }

            names.insert(name.clone());
        }

        Some(names)
    }

    pub(crate) fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        git: &GitResolver,
        dependencies: DependencyMode,
    ) -> Self {
        let mut regular: FxHashMap<PackageName, Vec<VerbatimParsedUrl>> = FxHashMap::default();
        let mut overrides = ForkMap::default();
        let mut workspace_members = FxHashMap::default();

        // Merge requirement and constraint URLs in their original order. Then replay requirements
        // which aren't forced-relative (user-provided) to allow the URL spelling to take precedence.
        // Partitioning (instead of appending) would impact unrelated merging semantics.
        for (requirement, force_relative) in manifest
            .requirements_no_overrides(env, dependencies)
            .map(|requirement| (requirement, true))
            .chain(
                manifest
                    .requirements_no_overrides(env, dependencies)
                    .filter(|requirement| {
                        matches!(
                            &requirement.source,
                            RequirementSource::Path { url, .. }
                                | RequirementSource::Directory { url, .. }
                                if !url.force_relative()
                        )
                    })
                    .map(|requirement| (requirement, false)),
            )
        {
            let Some(mut url) = requirement.source.to_verbatim_parsed_url() else {
                // Registry requirement
                continue;
            };
            if force_relative
                && matches!(
                    &url.parsed_url,
                    ParsedUrl::Path(_) | ParsedUrl::Directory(_)
                )
            {
                // Force relative paths for the initial merge so replayed user-provided requirements
                // determine the final path preference.
                url.verbatim = url.verbatim.with_force_relative(true);
            }

            let package_urls = regular.entry(requirement.name.clone()).or_default();
            if let Some(package_url) = package_urls
                .iter_mut()
                .find(|package_url| same_resource(&package_url.parsed_url, &url.parsed_url, git))
            {
                // Allow editables to override non-editables.
                let previous_editable = package_url.is_editable();
                // The last specified URL spelling wins.
                *package_url = url;
                if previous_editable {
                    if let VerbatimParsedUrl {
                        parsed_url: ParsedUrl::Directory(ParsedDirectoryUrl { editable, .. }),
                        verbatim: _,
                    } = package_url
                    {
                        if editable.is_none() {
                            debug!("Allowing an editable variant of {}", &package_url.verbatim);
                            *editable = Some(true);
                        }
                    }
                }
            } else {
                package_urls.push(url);
            }
        }

        // Workspace member sources apply even in forks that exclude their root requirements.
        for (name, source) in manifest.workspace_members.iter().flatten() {
            let Some(mut url) = source.to_verbatim_parsed_url() else {
                continue;
            };
            // Retain the user's path spelling without changing the member's source identity.
            if let Some(regular_url) = regular.get(name).and_then(|urls| {
                urls.iter().find(|regular_url| {
                    same_resource(&regular_url.parsed_url, &url.parsed_url, git)
                })
            }) {
                url.verbatim = regular_url.verbatim.clone();
            }
            workspace_members.insert(name.clone(), url);
        }

        // Add all URLs from overrides. If there is an override URL, all other URLs from
        // requirements and constraints are moot and will be removed.
        for requirement in manifest.overrides(env) {
            let Some(url) = requirement.source.to_verbatim_parsed_url() else {
                // Registry requirement
                continue;
            };
            // We only clear for non-URL overrides, since e.g. with an override `anyio==0.0.0` and
            // a requirements.txt entry `./anyio`, we still use the URL. See
            // `allow_recursive_url_local_path_override_constraint`.
            regular.remove(&requirement.name);
            overrides.add(requirement.as_ref(), url);
        }

        Self {
            recorder: manifest.recorder.clone(),
            overrides,
            regular,
            workspace_members,
        }
    }

    /// Return an iterator over the allowed URLs for the given package.
    ///
    /// Workspace members always resolve to their directory source. Effective URL requirements,
    /// after applying overrides, must refer to that source even in forks where the member is excluded.
    ///
    /// For other packages, apply a URL override unconditionally for registry and URL requirements.
    /// Otherwise, there are two case: for a URL requirement (`url` isn't `None`), check that the
    /// URL is allowed and return its canonical form.
    ///
    /// For other registry requirements, we return an empty iterator.
    pub(crate) fn get_url<'a>(
        &'a self,
        env: &'a ResolverEnvironment,
        name: &'a PackageName,
        url: Option<&'a VerbatimParsedUrl>,
        git: &'a GitResolver,
    ) -> Result<impl Iterator<Item = &'a VerbatimParsedUrl>, ResolveError> {
        if let Some(recorder) = &self.recorder {
            recorder.source_policy(name);
        }
        if let Some(member_url) = self.workspace_members.get(name) {
            let overrides = self.overrides.get(name, env);
            for requirement_url in overrides
                .iter()
                .copied()
                .chain(url.filter(|_| overrides.is_empty()))
            {
                if !same_resource(&member_url.parsed_url, &requirement_url.parsed_url, git) {
                    let mut urls = vec![
                        member_url.parsed_url.clone(),
                        requirement_url.parsed_url.clone(),
                    ];
                    urls.sort();
                    return Err(ResolveError::ConflictingUrls {
                        package_name: name.clone(),
                        urls,
                        env: env.clone(),
                    });
                }
            }
            Ok(Either::Left(Either::Right(std::iter::once(member_url))))
        } else if self.overrides.contains_key(name) {
            Ok(Either::Left(Either::Left(
                self.overrides.get(name, env).into_iter(),
            )))
        } else if let Some(url) = url {
            let url =
                self.canonicalize_allowed_url(env, name, git, &url.verbatim, &url.parsed_url)?;
            Ok(Either::Left(Either::Right(std::iter::once(url))))
        } else {
            Ok(Either::Right(std::iter::empty()))
        }
    }

    /// Return `true` if the package has a workspace member, override, or regular requirement URL.
    pub(crate) fn any_url(&self, name: &PackageName) -> bool {
        if let Some(recorder) = &self.recorder {
            recorder.source_policy(name);
        }
        self.workspace_members.contains_key(name)
            || self.overrides.contains_key(name)
            || self.get_regular(name).is_some()
    }

    /// Return the allowed [`VerbatimUrl`]s for given package from regular requirements and
    /// constraints (but not overrides), if any.
    ///
    /// It's more than one more URL if they are in different forks (or conflict after forking).
    fn get_regular(&self, package: &PackageName) -> Option<&[VerbatimParsedUrl]> {
        self.regular.get(package).map(Vec::as_slice)
    }

    /// Check if a URL is allowed (known), and if so, return its canonical form.
    fn canonicalize_allowed_url<'a>(
        &'a self,
        env: &ResolverEnvironment,
        package_name: &'a PackageName,
        git: &'a GitResolver,
        verbatim_url: &'a VerbatimUrl,
        parsed_url: &'a ParsedUrl,
    ) -> Result<&'a VerbatimParsedUrl, ResolveError> {
        let Some(expected) = self.get_regular(package_name) else {
            return Err(ResolveError::DisallowedUrl {
                name: package_name.clone(),
                url: verbatim_url.to_string(),
            });
        };

        let matching_urls: Vec<_> = expected
            .iter()
            .filter(|requirement| same_resource(&requirement.parsed_url, parsed_url, git))
            .collect();

        let [allowed_url] = matching_urls.as_slice() else {
            let mut conflicting_urls: Vec<_> = matching_urls
                .into_iter()
                .map(|parsed_url| parsed_url.parsed_url.clone())
                .chain(std::iter::once(parsed_url.clone()))
                .collect();
            conflicting_urls.sort();
            return Err(ResolveError::ConflictingUrls {
                package_name: package_name.clone(),
                urls: conflicting_urls,
                env: env.clone(),
            });
        };
        Ok(*allowed_url)
    }
}

/// Returns `true` if the [`ParsedUrl`] instances point to the same resource.
fn same_resource(a: &ParsedUrl, b: &ParsedUrl, git: &GitResolver) -> bool {
    match (a, b) {
        (ParsedUrl::Archive(a), ParsedUrl::Archive(b)) => {
            a.subdirectory.as_deref().map(uv_fs::normalize_path)
                == b.subdirectory.as_deref().map(uv_fs::normalize_path)
                && CanonicalUrl::new(a.url.clone()) == CanonicalUrl::new(b.url.clone())
        }
        (ParsedUrl::GitDirectory(a), ParsedUrl::GitDirectory(b)) => {
            a.subdirectory.as_deref().map(uv_fs::normalize_path)
                == b.subdirectory.as_deref().map(uv_fs::normalize_path)
                && git.same_ref(&a.url, &b.url)
        }
        (ParsedUrl::GitPath(a), ParsedUrl::GitPath(b)) => {
            uv_fs::normalize_path(&a.install_path) == uv_fs::normalize_path(&b.install_path)
                && git.same_ref(&a.url, &b.url)
        }
        (ParsedUrl::Path(a), ParsedUrl::Path(b)) => {
            a.install_path == b.install_path
                || is_same_file(&a.install_path, &b.install_path).unwrap_or(false)
        }
        (ParsedUrl::Directory(a), ParsedUrl::Directory(b)) => {
            (a.install_path == b.install_path
                || is_same_file(&a.install_path, &b.install_path).unwrap_or(false))
                && a.editable.is_none_or(|a| b.editable.is_none_or(|b| a == b))
        }
        _ => false,
    }
}
