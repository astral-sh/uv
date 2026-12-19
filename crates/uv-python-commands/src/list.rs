use serde::Serialize;
use std::collections::BTreeSet;
use std::fmt::Write;
use uv_configuration::PythonListFormat;
use uv_pep440::Version;

use anyhow::Result;
use itertools::Either;
use owo_colors::OwoColorize;
use rustc_hash::FxHashSet;
use uv_cache::Cache;
use uv_client::BaseClientBuilder;
use uv_fs::Simplified;
use uv_platform::Platform;
use uv_python_discovery::find_all_python_installations;
use uv_python_managed::ManagedPythonInstallations;
use uv_python_managed::downloads::{Error as PythonDownloadError, ManagedPythonDownloadList};
use uv_python_types::{
    EnvironmentPreference, PythonArchitecture, PythonDownloadRequest, PythonDownloads,
    PythonPreference, PythonRequest, PythonSource, python_build_versions_from_env,
};
use uv_settings::PythonInstallMirrors;

use uv_command_support::{ExitStatus, Printer, UvError};
use uv_settings::PythonListKinds;

#[derive(Debug, Clone, Eq, PartialEq, PartialOrd, Ord)]
enum Kind {
    Download,
    Managed,
    System,
}

#[derive(Debug, Serialize)]
struct NamedVersionParts {
    major: u64,
    minor: u64,
    patch: u64,
}

#[derive(Debug, Serialize)]
struct PrintData {
    key: String,
    version: Version,
    version_parts: NamedVersionParts,
    path: Option<String>,
    symlink: Option<String>,
    url: Option<String>,
    os: String,
    variant: String,
    implementation: String,
    arch: String,
    libc: String,
}

/// List available Python installations.
#[expect(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
pub async fn list(
    request: Option<String>,
    kinds: PythonListKinds,
    all_versions: bool,
    all_platforms: bool,
    all_arches: bool,
    show_urls: bool,
    output_format: PythonListFormat,
    install_mirrors: PythonInstallMirrors,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    client_builder: &BaseClientBuilder<'_>,
    cache: &Cache,
    printer: Printer,
) -> Result<ExitStatus> {
    let python_arch = if all_platforms || all_arches {
        None
    } else {
        python_arch
    };
    let request = request.as_deref().map(PythonRequest::parse);
    let base_download_request = if python_preference == PythonPreference::OnlySystem {
        None
    } else {
        // Requests that cannot be mapped to a download request cannot match managed installation keys.
        PythonDownloadRequest::from_request(request.as_ref().unwrap_or(&PythonRequest::Any)).map(
            |request| request.with_default_arch(python_arch.map(PythonArchitecture::into_inner)),
        )
    };

    let include_downloads = match kinds {
        PythonListKinds::Installed => false,
        PythonListKinds::Downloads => true,
        PythonListKinds::Default => python_downloads.is_automatic(),
    };
    let managed_request = if let Some(base_download_request) = base_download_request
        && (include_downloads || all_platforms || all_arches)
    {
        let request = if all_platforms {
            base_download_request
        } else if all_arches && base_download_request.arch.is_none() {
            base_download_request.fill_platform()?.with_any_arch()
        } else {
            base_download_request.fill_platform()?
        };
        Some(request.with_prereleases(true))
    } else {
        None
    };

    let mut output = BTreeSet::new();
    if include_downloads && let Some(download_request) = &managed_request {
        let download_list = ManagedPythonDownloadList::new(
            client_builder,
            cache,
            install_mirrors.python_downloads_json_url.as_deref(),
        )
        .await
        .map_err(uv_python_discovery::Error::Download)
        .map_err(UvError::from)?;

        let downloads = download_list
            .iter_matching(download_request)
            // TODO(zanieb): Add a way to show debug downloads, we just hide them for now
            .filter(|download| !download.key().variant().is_debug());

        for download in downloads {
            output.insert((
                download.key().clone(),
                Kind::Download,
                Either::Right(
                    download
                        .download_urls(install_mirrors.mirrors())?
                        .into_iter()
                        .next()
                        .ok_or(PythonDownloadError::NoPythonDownloadUrlFound)?,
                ),
            ));
        }
    }

    let installed = match kinds {
        PythonListKinds::Installed | PythonListKinds::Default => {
            // While usually [`PythonPreference::OnlyManaged`] means we can skip searching the
            // `PATH`, in `uv python list` we want to enumerate links to managed Python
            // interpreters for inspection. Consequently, we widen the preference here and
            // perform post-filtering.
            let discovery_preference = if python_preference == PythonPreference::OnlyManaged {
                PythonPreference::Managed
            } else {
                python_preference
            };
            let mut installations = find_all_python_installations(
                request.as_ref().unwrap_or(&PythonRequest::Any),
                EnvironmentPreference::OnlySystem,
                discovery_preference,
                python_arch,
                cache,
            )?;
            // Apply the original `PythonPreference` to discovered interpreters, since we may
            // have expanded it above.
            installations
                .retain(|installation| installation.satisfies_preference(&python_preference));
            Some(installations)
        }
        PythonListKinds::Downloads => None,
    };

    if let Some(installed) = installed {
        for installation in installed {
            let kind = if matches!(installation.source(), PythonSource::Managed) {
                Kind::Managed
            } else {
                Kind::System
            };
            output.insert((
                installation.key(),
                kind,
                Either::Left(installation.interpreter().real_executable().to_path_buf()),
            ));
        }

        if (all_platforms || all_arches)
            && let Some(request) = &managed_request
        {
            // Discovery only returns interpreters that can run on the host. Foreign managed
            // installations can be identified from their installation keys without running them.
            let host = Platform::from_env()?;
            let build_versions = python_build_versions_from_env()?;
            for installation in ManagedPythonInstallations::from_settings(None)?.find_all()? {
                if host.supports(installation.platform())
                    || !request.satisfied_by_key(installation.key())
                    || build_versions
                        .get(&installation.implementation())
                        .is_some_and(|requested_build| {
                            !installation.matches_build_constraint(requested_build)
                        })
                {
                    continue;
                }
                let executable = installation.executable(false);
                if executable.is_file() {
                    output.insert((
                        installation.key().clone(),
                        Kind::Managed,
                        Either::Left(executable),
                    ));
                }
            }
        }
    }

    let mut seen_minor = FxHashSet::default();
    let mut seen_patch = FxHashSet::default();
    let mut seen_paths = FxHashSet::default();
    let mut include = Vec::new();
    for (key, kind, uri) in output.iter().rev() {
        // Do not show the same path more than once
        if let Either::Left(path) = uri {
            if !seen_paths.insert(path) {
                continue;
            }
        }

        // Only show the latest patch version for each download unless all were requested.
        //
        // We toggle off platforms/arches based unless all_platforms/all_arches because
        // we want to only show the "best" option for each version by default, even
        // if e.g. the x86_32 build would also work on x86_64.
        if !matches!(kind, Kind::System) {
            if let [major, minor, ..] = *key.version().release() {
                if !seen_minor.insert((
                    all_platforms.then_some(*key.os()),
                    major,
                    minor,
                    key.variant(),
                    key.implementation(),
                    all_arches.then_some(*key.arch()),
                    *key.libc(),
                )) {
                    if matches!(kind, Kind::Download) && !all_versions {
                        continue;
                    }
                }
            }
            if let [major, minor, patch] = *key.version().release() {
                if !seen_patch.insert((
                    all_platforms.then_some(*key.os()),
                    major,
                    minor,
                    patch,
                    key.variant(),
                    key.implementation(),
                    all_arches.then_some(*key.arch()),
                    key.libc(),
                )) {
                    if matches!(kind, Kind::Download) {
                        continue;
                    }
                }
            }
        }
        include.push((key, uri));
    }

    match output_format {
        PythonListFormat::Json => {
            let data = include
                .iter()
                .map(|(key, uri)| -> Result<_> {
                    let mut path_or_none: Option<String> = None;
                    let mut symlink_or_none: Option<String> = None;
                    let mut url_or_none: Option<String> = None;
                    match uri {
                        Either::Left(path) => {
                            path_or_none = Some(path.user_display().to_string());

                            let is_symlink = fs_err::symlink_metadata(path)?.is_symlink();
                            if is_symlink {
                                symlink_or_none =
                                    Some(path.read_link()?.user_display().to_string());
                            }
                        }
                        Either::Right(url) => {
                            url_or_none = Some((*url).to_string());
                        }
                    }
                    let version = key.version();
                    let release = version.release();

                    Ok(PrintData {
                        key: key.to_string(),
                        version: version.version().clone(),
                        #[expect(clippy::get_first)]
                        version_parts: NamedVersionParts {
                            major: release.get(0).copied().unwrap_or(0),
                            minor: release.get(1).copied().unwrap_or(0),
                            patch: release.get(2).copied().unwrap_or(0),
                        },
                        path: path_or_none,
                        symlink: symlink_or_none,
                        url: url_or_none,
                        arch: key.arch().to_string(),
                        implementation: key.implementation().to_string(),
                        os: key.os().to_string(),
                        variant: key.variant().to_string(),
                        libc: key.libc().to_string(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            printer.write_json(&serde_json::to_string(&data)?)?;
        }
        PythonListFormat::Text => {
            // Compute the width of the first column.
            let width = include
                .iter()
                .fold(0usize, |acc, (key, _)| acc.max(key.to_string().len()));

            for (key, uri) in include {
                let key = key.to_string();
                match uri {
                    Either::Left(path) => {
                        let is_symlink = fs_err::symlink_metadata(path)?.is_symlink();
                        if is_symlink {
                            writeln!(
                                printer.stdout(),
                                "{key:width$}    {} -> {}",
                                path.user_display().cyan(),
                                path.read_link()?.user_display().cyan()
                            )?;
                        } else {
                            writeln!(
                                printer.stdout(),
                                "{key:width$}    {}",
                                path.user_display().cyan()
                            )?;
                        }
                    }
                    Either::Right(url) => {
                        if show_urls {
                            writeln!(printer.stdout(), "{key:width$}    {}", url.dimmed())?;
                        } else {
                            writeln!(
                                printer.stdout(),
                                "{key:width$}    {}",
                                "<download available>".dimmed()
                            )?;
                        }
                    }
                }
            }
        }
    }

    Ok(ExitStatus::Success)
}
