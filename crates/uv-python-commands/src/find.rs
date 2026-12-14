use anyhow::{Result, bail};
use std::fmt::Write;
use std::path::Path;

use uv_cache::Cache;
use uv_client::BaseClientBuilder;
use uv_configuration::{ActiveEnvironment, DependencyGroupsWithDefaults};
use uv_fs::Simplified;
use uv_python_discovery::{
    ConfigDiscovery, ProjectPythonRequest, PythonInstallation, PythonRequestSource,
    ScriptInterpreter,
};
use uv_python_types::{
    EnvironmentPreference, PythonArchitecture, PythonDownloads, PythonPreference, PythonRequest,
};
use uv_scripts::Pep723ItemRef;
use uv_settings::PythonInstallMirrors;
use uv_warnings::{warn_user, warn_user_once_with_chain};
use uv_workspace::{DiscoveryOptions, VirtualProject, WorkspaceCache, WorkspaceErrorKind};

use uv_command_support::ExitStatus;
use uv_command_support::Printer;

/// Find a Python interpreter.
pub async fn find(
    project_dir: &Path,
    request: Option<String>,
    show_version: bool,
    resolve_links: bool,
    no_project: bool,
    environment_preference: EnvironmentPreference,
    config_discovery: ConfigDiscovery,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads_json_url: Option<&str>,
    client_builder: &BaseClientBuilder<'_>,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
) -> Result<ExitStatus> {
    let project = if no_project {
        None
    } else {
        match VirtualProject::discover(
            project_dir,
            &DiscoveryOptions::default(),
            cache,
            workspace_cache,
        )
        .await
        {
            Ok(project) => Some(project),
            Err(err) => {
                // Ignore missing or unmanaged workspaces in Python discovery.
                if !matches!(
                    err.as_ref(),
                    WorkspaceErrorKind::MissingProject(_)
                        | WorkspaceErrorKind::MissingPyprojectToml
                        | WorkspaceErrorKind::NonWorkspace(_)
                ) {
                    warn_user_once_with_chain!(&err);
                }
                None
            }
        }
    };

    // Don't enable the requires-python settings on groups
    let groups = DependencyGroupsWithDefaults::none();
    let project_python = ProjectPythonRequest::from_request(
        request.map(|request| PythonRequest::parse(&request)),
        project.as_ref().map(VirtualProject::workspace),
        &groups,
        project_dir,
        config_discovery,
    )
    .await?;

    let python_request = project_python
        .python_request
        .as_ref()
        .unwrap_or(&PythonRequest::Default);
    let python = PythonInstallation::find_existing(
        python_request,
        environment_preference,
        python_preference,
        python_arch,
        cache,
    )?;

    // Path requests bypass discovery filters, so check the interpreter itself for `--virtual`.
    // For compatibility, `--system` allows an explicit path to a virtual environment.
    if python_request.is_explicit_system() {
        let is_virtual = python.interpreter().is_virtualenv();
        if environment_preference == EnvironmentPreference::OnlyVirtual && !is_virtual {
            if let PythonRequestSource::DotPythonVersion(file) = project_python.source() {
                bail!(
                    "The interpreter pinned by `{}` is not in a virtual environment",
                    file.path().user_display()
                );
            }
            bail!(
                "The interpreter at `{}` is not in a virtual environment",
                python.interpreter().sys_executable().user_display()
            );
        }
        if environment_preference == EnvironmentPreference::OnlySystem
            && is_virtual
            && let PythonRequestSource::DotPythonVersion(file) = project_python.source()
        {
            bail!(
                "The interpreter pinned by `{}` is in a virtual environment",
                file.path().user_display()
            );
        }
    }

    python
        .download_and_warn_if_outdated_prerelease(
            python_request,
            client_builder,
            cache,
            python_downloads_json_url,
        )
        .await?;

    // Warn if the discovered Python version is incompatible with the current workspace
    if let Err(err) = project_python.check(python.interpreter()) {
        warn_user!("{err}");
    }

    if show_version {
        writeln!(
            printer.stdout(),
            "{}",
            python.interpreter().python_version()
        )?;
    } else {
        let path = if resolve_links {
            dunce::canonicalize(python.interpreter().sys_executable())?
        } else {
            std::path::absolute(python.interpreter().sys_executable())?
        };
        writeln!(printer.stdout(), "{}", path.simplified_display())?;
    }

    Ok(ExitStatus::Success)
}

pub async fn find_script(
    script: Pep723ItemRef<'_>,
    show_version: bool,
    resolve_links: bool,
    client_builder: &BaseClientBuilder<'_>,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    config_discovery: ConfigDiscovery,
    cache: &Cache,
    printer: Printer,
) -> Result<ExitStatus> {
    let interpreter = ScriptInterpreter::discover(
        script,
        None,
        client_builder,
        python_preference,
        python_arch,
        python_downloads,
        &PythonInstallMirrors::default(),
        false,
        config_discovery,
        ActiveEnvironment::Ignore,
        cache,
        printer,
    )
    .await?
    .into_interpreter();

    if show_version {
        writeln!(printer.stdout(), "{}", interpreter.python_version())?;
    } else {
        let path = if resolve_links {
            dunce::canonicalize(interpreter.sys_executable())?
        } else {
            std::path::absolute(interpreter.sys_executable())?
        };
        writeln!(printer.stdout(), "{}", path.simplified_display())?;
    }

    Ok(ExitStatus::Success)
}
