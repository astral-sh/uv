use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::vec;

use anyhow::Result;
use owo_colors::OwoColorize;
use thiserror::Error;
use tracing::warn;

use uv_cache::Cache;
use uv_client::{BaseClientBuilder, RegistryClientBuilder};
use uv_command_support::{ExitStatus, Printer, UvError};
use uv_configuration::{
    BuildOptions, Concurrency, Constraints, DependencyGroups, DryRun, IndexStrategy,
    KeyringProviderType, NoBinary, NoBuild, NoSources,
};
use uv_dispatch::{BuildDispatch, SharedState};
use uv_distribution_types::{
    ConfigSettings, DependencyMetadata, ExtraBuildRequires, IndexLocations, PackageConfigSettings,
    Requirement, SupportedVariantProperties,
};
use uv_fs::Simplified;
use uv_install_wheel::LinkMode;
use uv_normalize::DefaultGroups;
use uv_preview::Preview;
use uv_python_discovery::ConfigDiscovery;
use uv_python_discovery::PythonInstallation;
use uv_python_interpreter::PythonEnvironmentPath;
use uv_python_types::{
    EnvironmentPreference, PythonArchitecture, PythonDownloads, PythonPreference, PythonRequest,
};
use uv_resolver::{ExcludeNewer, FlatIndex};
use uv_settings::PythonInstallMirrors;
use uv_shell::{Shell, shlex_posix, shlex_windows};
use uv_types::{
    AnyErrorBuild, BuildContext, BuildIsolation, BuildStack, HashStrategy, SourceTreeEditablePolicy,
};
use uv_virtualenv::{OnExisting, RemovalReason, Seed, UpgradePolicy};
use uv_warnings::warn_user;
use uv_workspace::{DiscoveryOptions, VirtualProject, WorkspaceCache, WorkspaceErrorKind};

use uv_environment_operations::{
    EnvironmentError, LinkErrorReporting, ProjectEnvironmentRoot, ProjectEnvironmentTarget,
    centralized_environments_enabled, lock_project_environment, resolve_project_env,
    update_project_environment_link,
};
use uv_install_operations::Changelog;
use uv_install_operations::loggers::{DefaultInstallLogger, InstallLogger};
use uv_python_discovery::ProjectPythonRequest;
use uv_python_discovery::PythonDownloadReporter;
use uv_python_discovery::report_interpreter;

#[derive(Error, Debug)]
enum VenvError {
    #[error("Failed to create virtual environment")]
    Creation(#[source] uv_virtualenv::Error),

    #[error("Failed to install seed packages into virtual environment")]
    Seed(#[source] AnyErrorBuild),

    #[error("Failed to resolve `--find-links` entry")]
    FlatIndex(#[source] uv_client::FlatIndexError),
}

/// Create a virtual environment.
pub(crate) async fn venv(
    project_dir: &Path,
    path: Option<PathBuf>,
    python_request: Option<PythonRequest>,
    install_mirrors: PythonInstallMirrors,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    link_mode: Option<LinkMode>,
    index_locations: &IndexLocations,
    index_strategy: IndexStrategy,
    dependency_metadata: DependencyMetadata,
    variants_target: Option<&SupportedVariantProperties>,
    keyring_provider: KeyringProviderType,
    client_builder: &BaseClientBuilder<'_>,
    prompt: uv_virtualenv::Prompt,
    system_site_packages: bool,
    seed: Seed,
    on_existing: OnExisting,
    exclude_newer: ExcludeNewer,
    concurrency: Concurrency,
    no_project: bool,
    config_discovery: ConfigDiscovery,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
    relocatable: bool,
    preview: Preview,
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
                match err.as_ref() {
                    WorkspaceErrorKind::MissingProject(_)
                    | WorkspaceErrorKind::MissingPyprojectToml
                    | WorkspaceErrorKind::NonWorkspace(_) => {}
                    WorkspaceErrorKind::Toml(path, err) => {
                        warn_user!(
                            "Failed to parse `{}` during environment creation:\n{}",
                            path.user_display().cyan(),
                            textwrap::indent(&err.to_string(), "  ")
                        );
                    }
                    _ => warn_user!("{err}"),
                }
                None
            }
        }
    };

    // Only use the project environment path if we're invoked from the root with no explicit path.
    // This isn't strictly necessary and we may want to change it later, but this avoids a breaking
    // change when adding project environment support to `uv venv`.
    let project_environment = project
        .as_ref()
        .map(VirtualProject::workspace)
        .filter(|workspace| path.is_none() && workspace.install_path() == project_dir)
        .map(|workspace| (workspace, workspace.environment_selection()));

    let centralized_workspace = project_environment
        .as_ref()
        .filter(|(_, selection)| centralized_environments_enabled(selection, cache))
        .map(|(workspace, _)| *workspace);

    let reporter = PythonDownloadReporter::single(printer);

    // If the default dependency-groups demand a higher requires-python
    // we should bias an empty venv to that to avoid churn.
    let default_groups = match &project {
        Some(project) => project.default_groups()?,
        None => DefaultGroups::default(),
    };
    let groups = DependencyGroups::default().with_defaults(default_groups);
    let project_python = ProjectPythonRequest::from_request(
        python_request,
        project.as_ref().map(VirtualProject::workspace),
        &groups,
        project_dir,
        config_discovery,
    )
    .await?;

    // Locate the Python interpreter to use in the environment
    let interpreter = {
        let python = PythonInstallation::find_or_download(
            project_python.python_request.as_ref(),
            EnvironmentPreference::OnlySystem,
            python_preference,
            python_arch,
            python_downloads,
            client_builder,
            cache,
            Some(&reporter),
            install_mirrors.mirrors(),
            install_mirrors.python_downloads_json_url.as_deref(),
        )
        .await
        .map_err(UvError::from)?;
        report_interpreter(&python, false, printer)?;
        python.into_interpreter()
    };

    let upgrade_policy = UpgradePolicy::from_request(
        project_python
            .python_request
            .as_ref()
            .unwrap_or(&PythonRequest::Default),
    );

    // Determine the default path.
    let environment_cache = centralized_workspace
        .map(|workspace| ProjectEnvironmentTarget::from(workspace).environment_cache(cache));
    let path = if let Some(environment_cache) = &environment_cache {
        environment_cache
            .for_interpreter(&interpreter, upgrade_policy)
            .into_path_buf()
    } else {
        path.or_else(|| {
            project_environment
                .as_ref()
                .map(|(_, selection)| selection.path(project_dir))
        })
        .unwrap_or_else(|| PathBuf::from(".venv"))
    };

    // Check if the discovered Python version is incompatible with the current workspace
    if let Err(err) = project_python.check(&interpreter) {
        err.warn_user();
    }

    // Both path selection and redirect resolution depend on which environments exist.
    // Wait for any concurrent project command to finish recreating its environment.
    let lock = if let Some((workspace, _)) = project_environment.as_ref() {
        Some(lock_project_environment(ProjectEnvironmentTarget::from(*workspace)).await)
    } else {
        None
    };

    let root = if centralized_workspace.is_some() {
        ProjectEnvironmentRoot::Directory(PythonEnvironmentPath::new(path)?)
    } else if project_environment.is_some() || path.ends_with(".venv") {
        let variable = project_environment
            .as_ref()
            .and_then(|(_, selection)| selection.env_var());
        let path = PythonEnvironmentPath::for_project(path, variable)?;
        match resolve_project_env(path.clone(), cache) {
            Ok(root) => root,
            // Let virtual environment creation report an invalid redirect as an existing file.
            Err(EnvironmentError::InvalidProjectEnvironmentDir(..) | EnvironmentError::Io(_)) => {
                ProjectEnvironmentRoot::Directory(path)
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        // `uv venv --clear <file>` must not clear a directory named in an unrelated file.
        ProjectEnvironmentRoot::from_path(PythonEnvironmentPath::new(path)?, cache)?
    };
    let (path, cache_reference) = match root {
        ProjectEnvironmentRoot::Directory(path) => (path, false),
        ProjectEnvironmentRoot::CacheReference { reference, .. } => (reference, true),
    };

    let with_seed = match seed {
        Seed::Enabled => " with seed packages",
        Seed::Disabled => "",
    };
    if centralized_workspace.is_some() {
        writeln!(
            printer.stderr(),
            "Creating virtual environment `{}`{with_seed}",
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .cyan(),
        )?;
    } else {
        writeln!(
            printer.stderr(),
            "Creating virtual environment{with_seed} at: {}",
            path.user_display().cyan()
        )?;
    }

    if let Some(Err(err)) = &lock {
        warn!("Failed to acquire project environment lock: {err}");
    }

    let on_existing = match on_existing {
        OnExisting::Prompt | OnExisting::Remove(_) if centralized_workspace.is_some() => {
            // Centralized environments are managed by uv, so replace them without prompting.
            OnExisting::Remove(RemovalReason::ManagedEnvironment)
        }
        OnExisting::Prompt | OnExisting::Remove(_) if cache_reference => {
            // Remove `.venv` without following it into the cache.
            uv_fs::remove_virtualenv(&path).map_err(|err| VenvError::Creation(err.into()))?;
            on_existing
        }
        OnExisting::Allow
            if cache_reference
                && fs_err::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) =>
        {
            // Ignore uv-owned path files when creating a local environment.
            uv_fs::remove_virtualenv(&path).map_err(|err| VenvError::Creation(err.into()))?;
            on_existing
        }
        _ => on_existing,
    };

    // Create the virtual environment.
    let venv = uv_virtualenv::create_venv(
        &path,
        interpreter,
        prompt,
        system_site_packages,
        on_existing,
        relocatable,
        seed,
        upgrade_policy,
    )
    .map_err(VenvError::Creation)?;

    // Install seed packages.
    if let Seed::Enabled = seed {
        // Extract the interpreter.
        let interpreter = venv.interpreter();

        // Instantiate a client.
        let client = RegistryClientBuilder::new(client_builder.clone(), cache.clone())
            .index_locations(index_locations.clone())
            .index_strategy(index_strategy)
            .keyring(keyring_provider)
            .markers(interpreter.markers())
            .platform(interpreter.platform())
            .build()
            .map_err(UvError::from)?;

        // Resolve the flat indexes from `--find-links`.
        let flat_index = FlatIndex::load(&client, cache, index_locations)
            .await
            .map_err(VenvError::FlatIndex)?;

        // Initialize any shared state.
        let state = SharedState::default();

        // For seed packages, assume a bunch of default settings are sufficient.
        let build_constraints = Constraints::default();
        let build_hasher = HashStrategy::default();
        let config_settings = ConfigSettings::default();
        let config_settings_package = PackageConfigSettings::default();
        let sources = NoSources::All;

        // Do not allow builds
        let build_options = BuildOptions::new(NoBinary::None, NoBuild::All);
        let extra_build_requires = ExtraBuildRequires::default();
        let extra_build_variables = uv_distribution_types::ExtraBuildVariables::default();
        // Prep the build context.
        let build_dispatch = BuildDispatch::new(
            &client,
            cache,
            &build_constraints,
            interpreter,
            variants_target,
            index_locations,
            &flat_index,
            &dependency_metadata,
            state.clone(),
            index_strategy,
            &config_settings,
            &config_settings_package,
            BuildIsolation::Isolated,
            &extra_build_requires,
            &extra_build_variables,
            link_mode,
            &build_options,
            &build_hasher,
            exclude_newer,
            sources,
            SourceTreeEditablePolicy::Project,
            workspace_cache.clone(),
            concurrency,
            preview,
        );

        // Resolve the seed packages.
        let requirements = if interpreter.python_tuple() >= (3, 12) {
            vec![Requirement::from(
                uv_pep508::Requirement::from_str("pip").unwrap(),
            )]
        } else {
            // Include `setuptools` and `wheel` on Python <3.12.
            vec![
                Requirement::from(uv_pep508::Requirement::from_str("pip").unwrap()),
                Requirement::from(uv_pep508::Requirement::from_str("setuptools").unwrap()),
                Requirement::from(uv_pep508::Requirement::from_str("wheel").unwrap()),
            ]
        };

        let build_stack = BuildStack::default();

        // Resolve and install the requirements.
        //
        // Since the virtual environment is empty, and the set of requirements is trivial (no
        // constraints, no editables, etc.), we can use the build dispatch APIs directly.
        let requirements = build_dispatch
            .resolve(&requirements, None, &build_stack)
            .await
            .map_err(|err| VenvError::Seed(err.into()))?;
        let installed = build_dispatch
            .install(&requirements, &venv, &build_stack)
            .await
            .map_err(|err| VenvError::Seed(err.into()))?;

        let changelog = Changelog::from_installed(installed);
        DefaultInstallLogger.on_complete(&changelog, printer, DryRun::Disabled)?;
    }

    if let Some(environment_cache) = environment_cache {
        environment_cache.set_current(&venv)?;
    }

    // Determine the appropriate environment path.
    let scripts = if let Some(workspace) = centralized_workspace
        && update_project_environment_link(
            &venv,
            ProjectEnvironmentTarget::from(workspace),
            LinkErrorReporting::User,
        )
        && let Ok(suffix) = venv.scripts().strip_prefix(&path)
    {
        workspace.install_path().join(".venv").join(suffix)
    } else {
        venv.scripts().to_path_buf()
    };

    // Determine the appropriate activation command.
    let activation = match Shell::from_env() {
        None => None,
        Some(Shell::Bash | Shell::Zsh) => {
            Some(format!("source {}", shlex_posix(scripts.join("activate"))))
        }
        Some(Shell::Ksh) => Some(format!(". {}", shlex_posix(scripts.join("activate")))),
        Some(Shell::Fish) => Some(format!(
            "source {}",
            shlex_posix(scripts.join("activate.fish"))
        )),
        Some(Shell::Nushell) => Some(format!(
            "overlay use {}",
            shlex_posix(scripts.join("activate.nu"))
        )),
        Some(Shell::Csh) => Some(format!(
            "source {}",
            shlex_posix(scripts.join("activate.csh"))
        )),
        Some(Shell::Powershell) => Some(shlex_windows(scripts.join("activate"), Shell::Powershell)),
        Some(Shell::Cmd) => Some(shlex_windows(scripts.join("activate"), Shell::Cmd)),
    };
    if let Some(act) = activation {
        writeln!(printer.stderr(), "Activate with: {}", act.green())?;
    }

    Ok(ExitStatus::Success)
}
