use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use owo_colors::OwoColorize;
use rustc_hash::{FxBuildHasher, FxHashMap};
use tracing::{debug, warn};

use uv_cache::Cache;
use uv_cache_key::GitUpstreamUrl;
use uv_client::{BaseClientBuilder, RegistryClientBuilder};
use uv_command_support::{ExitStatus, Printer, UvError};
use uv_configuration::{
    ActiveEnvironment, AddBoundsKind, Concurrency, DependencyGroups, DependencyGroupsWithDefaults,
    DevMode, DryRun, EditableMode, ExtrasSpecification, ExtrasSpecificationWithDefaults,
    GitLfsSetting, InstallOptions, Modifications, NoSources,
};
use uv_dispatch::{BuildDispatch, PlatformState, UniversalState};
use uv_distribution::{DistributionDatabase, LoweredExtraBuildDependencies};
use uv_distribution_types::{
    Identifier, Index, IndexLocations, IndexName, IndexUrl, NameRequirementSpecification,
    Requirement, RequirementSource,
};
use uv_environment_operations::install_target::{InstallTarget, PackageSelection};
use uv_environment_operations::malware::MalwareCheckContext;
use uv_environment_operations::{
    EnvironmentError, LinkErrorReporting, ProjectEnvironment, ProjectEnvironmentPolicy,
    ProjectEnvironmentTarget, ProjectInterpreter, sync_from_lock,
};
use uv_errors::HintOrdering;
use uv_fs::Simplified;
use uv_git::store_credentials;
use uv_install_operations::loggers::DefaultInstallLogger;
use uv_lock_operations::{LockError, LockMode, LockOperation, LockTarget};
use uv_normalize::{DEV_DEPENDENCIES, DefaultExtras, DefaultGroups, ExtraName, PackageName};
use uv_pep508::{MarkerTree, VersionOrUrl};
use uv_preview::Preview;
use uv_project_edit::{ArrayEdit, DependencyTarget, PyProjectTomlMut};
use uv_python_discovery::ConfigDiscovery;
use uv_python_discovery::ProjectPythonRequest;
use uv_python_discovery::PythonDownloadReporter;
use uv_python_discovery::ScriptInterpreter;
use uv_python_discovery::init_script_python_requirement;
use uv_python_interpreter::PythonEnvironment;
use uv_python_types::{PythonArchitecture, PythonDownloads, PythonPreference, PythonRequest};
use uv_redacted::SafeUrl;
use uv_redacted::policy::Raw;
use uv_requirements::{
    NamedRequirementsResolver, RequirementsSource, RequirementsSpecification,
    partition_requirements,
};
use uv_resolve_operations::Error as ResolveError;
use uv_resolve_operations::loggers::{DefaultResolveLogger, SummaryResolveLogger};
use uv_resolver::FlatIndex;
use uv_scripts::Pep723Script;
use uv_settings::{
    FrozenSource, LockCheck, MalwareCheckSettings, PythonInstallMirrors, ResolverInstallerSettings,
    ResolverSettings,
};
use uv_static::is_known_standard_library_package;
use uv_types::{BuildIsolation, HashStrategy, SourceTreeEditablePolicy};
use uv_warnings::warn_user_once;
use uv_workspace::pyproject::{DependencyType, Source, SourceError, Sources, ToolUvSources};
use uv_workspace::{DiscoveryOptions, VirtualProject, WorkspaceCache};

use crate::ProjectError;
use crate::ScriptPath;
use crate::edit::{EditTarget, ProjectEdit, PythonTarget};
use uv_resolve_operations::reporters::ResolverReporter;

/// A failed dependency addition, with `uv add`-specific recovery context.
#[derive(Debug, thiserror::Error)]
#[error("Failed to add dependencies")]
pub struct AddDependencyError {
    #[source]
    cause: anyhow::Error,
    standard_library_package: Option<PackageName>,
}

impl uv_errors::Hinted for AddDependencyError {
    fn hints(&self) -> uv_errors::Hints<'_> {
        let mut hints = uv_errors::Hints::none();
        if let Some(package) = &self.standard_library_package {
            hints.push(format!(
                "The module `{package}` is included in the Python standard library and usually should not be added as a dependency"
            ));
        }
        hints.push(format!(
            "If you want to add the package regardless of the failed resolution, provide the `{}` flag to skip locking and syncing",
            "--frozen".green()
        ));
        hints.with_ordering(HintOrdering::Last)
    }
}

/// Add one or more packages to the project requirements.
#[expect(clippy::fn_params_excessive_bools)]
pub async fn add(
    project_dir: &Path,
    lock_check: LockCheck,
    frozen: Option<FrozenSource>,
    active: ActiveEnvironment,
    no_sync: bool,
    no_install_project: bool,
    only_install_project: bool,
    no_install_workspace: bool,
    only_install_workspace: bool,
    no_install_local: bool,
    only_install_local: bool,
    no_install_package: Vec<PackageName>,
    only_install_package: Vec<PackageName>,
    requirements: Vec<RequirementsSource>,
    constraints: Vec<RequirementsSource>,
    marker: Option<MarkerTree>,
    editable: Option<EditableMode>,
    dependency_type: DependencyType,
    raw: bool,
    bounds: Option<AddBoundsKind>,
    indexes: Vec<Index>,
    rev: Option<String>,
    tag: Option<String>,
    branch: Option<String>,
    lfs: GitLfsSetting,
    extras_of_dependency: Vec<ExtraName>,
    package: Option<PackageName>,
    python: Option<String>,
    workspace: Option<bool>,
    install_mirrors: PythonInstallMirrors,
    settings: ResolverInstallerSettings,
    client_builder: BaseClientBuilder<'_>,
    script: Option<ScriptPath>,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    installer_metadata: bool,
    concurrency: Concurrency,
    config_discovery: ConfigDiscovery,
    cache: &Cache,
    printer: Printer,
    preview: Preview,
    malware_settings: &MalwareCheckSettings,
) -> Result<ExitStatus> {
    for source in &requirements {
        match source {
            RequirementsSource::PyprojectToml(_) => {
                bail!("Adding requirements from a `pyproject.toml` is not supported in `uv add`");
            }
            RequirementsSource::SetupPy(_) => {
                bail!("Adding requirements from a `setup.py` is not supported in `uv add`");
            }
            RequirementsSource::Pep723Script(_) => {
                bail!("Adding requirements from a PEP 723 script is not supported in `uv add`");
            }
            RequirementsSource::SetupCfg(_) => {
                bail!("Adding requirements from a `setup.cfg` is not supported in `uv add`");
            }
            RequirementsSource::PylockToml(_) => {
                bail!("Adding requirements from a `pylock.toml` is not supported in `uv add`");
            }
            RequirementsSource::Package(_)
            | RequirementsSource::Editable(_)
            | RequirementsSource::RequirementsTxt(_)
            | RequirementsSource::Extensionless(_)
            | RequirementsSource::EnvironmentYml(_) => {}
        }
    }

    let reporter = PythonDownloadReporter::single(printer);

    // Determine what defaults/extras we're explicitly enabling
    let (extras, groups) = match &dependency_type {
        DependencyType::Production => {
            let extras = ExtrasSpecification::from_extra(vec![]);
            let groups = DependencyGroups::from_dev_mode(DevMode::Exclude);
            (extras, groups)
        }
        DependencyType::Dev => {
            let extras = ExtrasSpecification::from_extra(vec![]);
            let groups = DependencyGroups::from_dev_mode(DevMode::Include);
            (extras, groups)
        }
        DependencyType::Optional(extra_name) => {
            let extras = ExtrasSpecification::from_extra(vec![extra_name.clone()]);
            let groups = DependencyGroups::from_dev_mode(DevMode::Exclude);
            (extras, groups)
        }
        DependencyType::Group(group_name) => {
            let extras = ExtrasSpecification::from_extra(vec![]);
            let groups = DependencyGroups::from_group(group_name.clone());
            (extras, groups)
        }
    };
    // Default extras currently always disabled
    let defaulted_extras = extras.with_defaults(DefaultExtras::default());
    // Default groups we need the actual project for, interpreter discovery will use this!
    let defaulted_groups;

    let (mut target, python_target) = if let Some(script) = script {
        // If we found a PEP 723 script and the user provided a project-only setting, warn.
        if package.is_some() {
            warn_user_once!(
                "`--package` is a no-op for Python scripts with inline metadata, which always run in isolation"
            );
        }
        if let LockCheck::Enabled(lock_check) = lock_check {
            warn_user_once!(
                "`{lock_check}` is a no-op for Python scripts with inline metadata, which always run in isolation"
            );
        }
        if frozen.is_some() {
            warn_user_once!(
                "`--frozen` is a no-op for Python scripts with inline metadata, which always run in isolation"
            );
        }
        if no_sync {
            warn_user_once!(
                "`--no-sync` is a no-op for Python scripts with inline metadata, which always run in isolation"
            );
        }

        // If we found a script, add to the existing metadata. Otherwise, create a new inline
        // metadata tag.
        let script = match script {
            ScriptPath::Script(script) => script,
            ScriptPath::Path(path) => {
                let requires_python = init_script_python_requirement(
                    python.as_deref(),
                    &install_mirrors,
                    project_dir,
                    false,
                    python_preference,
                    python_arch,
                    python_downloads,
                    config_discovery,
                    &client_builder,
                    cache,
                    &reporter,
                )
                .await?;
                Pep723Script::init(&path, requires_python.specifiers()).await?
            }
        };

        // Scripts don't actually have groups
        defaulted_groups = groups.with_defaults(DefaultGroups::default());

        // Discover the interpreter.
        let interpreter = ScriptInterpreter::discover(
            (&script).into(),
            python.as_deref().map(PythonRequest::parse),
            &client_builder,
            python_preference,
            python_arch,
            python_downloads,
            &install_mirrors,
            false,
            config_discovery,
            active,
            cache,
            printer,
        )
        .await?
        .into_interpreter();

        (
            EditTarget::Script(script),
            PythonTarget::Interpreter(interpreter),
        )
    } else {
        // Find the project in the workspace.
        // No workspace caching since `uv add` changes the workspace definition.
        let project = if let Some(package) = package {
            VirtualProject::discover_with_package(
                project_dir,
                &DiscoveryOptions::default(),
                cache,
                &WorkspaceCache::default(),
                package,
            )
            .await?
        } else {
            VirtualProject::discover(
                project_dir,
                &DiscoveryOptions::default(),
                cache,
                &WorkspaceCache::default(),
            )
            .await?
        };

        // For non-project workspace roots, allow dev dependencies, but nothing else.
        // TODO(charlie): Automatically "upgrade" the project by adding a `[project]` table.
        if project.is_non_project() {
            match dependency_type {
                DependencyType::Production => {
                    bail!(
                        "Project is missing a `[project]` table; add a `[project]` table to use production dependencies, or run `{}` instead",
                        "uv add --dev".green()
                    )
                }
                DependencyType::Optional(_) => {
                    bail!(
                        "Project is missing a `[project]` table; add a `[project]` table to use optional dependencies, or run `{}` instead",
                        "uv add --dev".green()
                    )
                }
                DependencyType::Group(_) => {}
                DependencyType::Dev => (),
            }
        }

        // Enable the default groups of the project
        defaulted_groups = groups.with_defaults(project.default_groups()?);

        if frozen.is_some() || no_sync {
            // Discover the interpreter.
            let project_python = ProjectPythonRequest::from_request(
                python.as_deref().map(PythonRequest::parse),
                Some(project.workspace()),
                &defaulted_groups,
                project_dir,
                config_discovery,
            )
            .await?;
            let interpreter = ProjectInterpreter::discover(
                ProjectEnvironmentTarget::from(project.workspace()),
                project_python,
                &client_builder,
                python_preference,
                python_arch,
                python_downloads,
                &install_mirrors,
                ProjectEnvironmentPolicy::Optional,
                // Suppress warnings about the active environment when we won't modify it.
                active.without_warning(),
                cache,
                printer,
            )
            .await?
            .into_interpreter();

            (
                EditTarget::Project(project),
                PythonTarget::Interpreter(interpreter),
            )
        } else {
            // Discover or create the virtual environment.
            let environment = ProjectEnvironment::get_or_init(
                ProjectEnvironmentTarget::from(project.workspace()),
                None,
                &defaulted_groups,
                python.as_deref().map(PythonRequest::parse),
                &install_mirrors,
                &client_builder,
                python_preference,
                python_arch,
                python_downloads,
                no_sync,
                config_discovery,
                active,
                cache,
                DryRun::Disabled,
                LinkErrorReporting::User,
                printer,
            )
            .await?
            .into_environment()?;

            (
                EditTarget::Project(project),
                PythonTarget::Environment(environment),
            )
        }
    };

    let _lock = python_target
        .interpreter()
        .lock()
        .await
        .inspect_err(|err| {
            warn!("Failed to acquire environment lock: {err}");
        })
        .ok();

    let client_builder = client_builder
        .clone()
        .keyring(settings.resolver.keyring_provider);

    // Read the requirements.
    let RequirementsSpecification {
        requirements,
        constraints,
        config_settings_package,
        ..
    } = RequirementsSpecification::from_sources(
        &requirements,
        &constraints,
        &[],
        &[],
        None,
        &client_builder,
    )
    .await?;

    // `uv add` stores per-requirement build settings in `[tool.uv.config-settings-package]`.
    // Since that table cannot store markers, settings from marked requirements apply everywhere.
    let config_settings_package = config_settings_package.evaluate(None);
    let settings = ResolverInstallerSettings {
        resolver: ResolverSettings {
            config_settings_package: settings
                .resolver
                .config_settings_package
                .merge(config_settings_package.clone()),
            ..settings.resolver
        },
        ..settings
    };

    // Initialize any shared state.
    let state = PlatformState::default();

    // Resolve any unnamed requirements.
    let requirements = {
        let requirements: Vec<_> = requirements
            .into_iter()
            .map(|mut spec| {
                spec.requirement = spec.requirement.augment_requirement(
                    rev.as_deref(),
                    tag.as_deref(),
                    branch.as_deref(),
                    lfs.into(),
                    marker,
                );
                spec
            })
            .collect();
        let (mut requirements, unnamed) = partition_requirements(requirements);

        // Resolve any unnamed requirements.
        if !unnamed.is_empty() {
            let hasher = HashStrategy::default();

            // Initialize the registry client.
            let client = RegistryClientBuilder::new(client_builder.clone(), cache.clone())
                .index_locations(settings.resolver.index_locations.clone())
                .index_strategy(settings.resolver.index_strategy)
                .markers(python_target.interpreter().markers())
                .platform(python_target.interpreter().platform())
                .build()?;

            let build_constraints = LockTarget::from(&target)
                .lower_build_constraints(
                    &settings.resolver.index_locations,
                    &settings.resolver.sources,
                    cache,
                    &WorkspaceCache::default(),
                    client.credentials_cache(),
                )
                .await?;
            let build_hasher = HashStrategy::from_constraints(
                &build_constraints,
                Some(&python_target.interpreter().to_resolver_marker_environment()),
                settings.resolver.build_hash_checking,
            )?;
            // Determine whether to enable build isolation.
            let environment;
            let build_isolation = match &settings.resolver.build_isolation {
                uv_configuration::BuildIsolation::Isolate => BuildIsolation::Isolated,
                uv_configuration::BuildIsolation::Shared => {
                    environment =
                        PythonEnvironment::from_interpreter(python_target.interpreter().clone());
                    BuildIsolation::Shared(&environment)
                }
                uv_configuration::BuildIsolation::SharedPackage(packages) => {
                    environment =
                        PythonEnvironment::from_interpreter(python_target.interpreter().clone());
                    BuildIsolation::SharedPackage(&environment, packages)
                }
            };

            // Resolve the flat indexes from `--find-links`.
            let flat_index =
                FlatIndex::load(&client, cache, &settings.resolver.index_locations).await?;

            // Lower the extra build dependencies, if any.
            let extra_build_requires = if let EditTarget::Project(project) = &target {
                LoweredExtraBuildDependencies::from_workspace(
                    settings.resolver.extra_build_dependencies.clone(),
                    project.workspace(),
                    &settings.resolver.index_locations,
                    &settings.resolver.sources,
                    cache,
                    &WorkspaceCache::default(),
                    client.credentials_cache(),
                )
                .await?
            } else {
                LoweredExtraBuildDependencies::from_non_lowered(
                    settings.resolver.extra_build_dependencies.clone(),
                )
            }
            .into_inner();

            // Create a build dispatch.
            let extra_build_variables = settings.resolver.extra_build_variables.clone();
            let build_dispatch = BuildDispatch::new(
                &client,
                cache,
                &build_constraints,
                python_target.interpreter(),
                settings.resolver.variants_target.as_ref(),
                &settings.resolver.index_locations,
                &flat_index,
                &settings.resolver.dependency_metadata,
                state.clone().into_inner(),
                settings.resolver.index_strategy,
                &settings.resolver.config_setting,
                &settings.resolver.config_settings_package,
                build_isolation,
                &extra_build_requires,
                &extra_build_variables,
                settings.resolver.link_mode,
                &settings.resolver.build_options,
                &build_hasher,
                settings.resolver.exclude_newer.clone(),
                NoSources::None,
                SourceTreeEditablePolicy::Project,
                // No workspace caching since `uv add` changes the workspace definition.
                WorkspaceCache::default(),
                concurrency.clone(),
                preview,
            );

            requirements.extend(
                NamedRequirementsResolver::new(
                    &hasher,
                    state.index(),
                    DistributionDatabase::new(
                        &client,
                        &build_dispatch,
                        concurrency.downloads_semaphore.clone(),
                    ),
                )
                .with_reporter(Arc::new(ResolverReporter::from(printer)))
                .resolve(unnamed.into_iter())
                .await?,
            );
        }

        requirements
    };

    // If any of the requirements are self-dependencies, bail.
    if matches!(dependency_type, DependencyType::Production) {
        if let EditTarget::Project(project) = &target {
            if let Some(project_name) = project.project_name() {
                for requirement in &requirements {
                    if requirement.name == *project_name {
                        bail!(
                            "Requirement name `{}` matches project name `{}`, but self-dependencies are not permitted without the `--dev` or `--optional` flags. If your project name (`{}`) is shadowing that of a third-party dependency, consider renaming the project.",
                            requirement.name.cyan(),
                            project_name.cyan(),
                            project_name.cyan(),
                        );
                    }
                }
            }
        }
    }

    // Store the content prior to any modifications.
    let paths = match &target {
        EditTarget::Script(script) => vec![script.path.clone()],
        EditTarget::Project(project) => vec![
            project.root().join("pyproject.toml"),
            project.workspace().install_path().join("pyproject.toml"),
        ],
    };
    let edit = ProjectEdit::new(
        paths.into_iter().chain(
            frozen
                .is_none()
                .then(|| LockTarget::from(&target).lock_path()),
        ),
    )?;

    // If the user provides a single, named index, pin all requirements to that index.
    let index = indexes
        .first()
        .as_ref()
        .and_then(|index| index.name.as_ref())
        .filter(|_| indexes.len() == 1)
        .inspect(|index| {
            debug!("Pinning all requirements to index: `{index}`");
        });

    // Determine whether to use workspace mode.
    let use_workspace = match workspace {
        Some(workspace) => workspace,
        None => {
            // Check if we're in a project (not a script), and if any requirements are path
            // dependencies within the workspace.
            if let EditTarget::Project(ref project) = target {
                let workspace_root = project.workspace().install_path();
                requirements.iter().any(|req| {
                    if let RequirementSource::Directory { install_path, .. } = &req.source {
                        let absolute_path = if install_path.is_absolute() {
                            install_path.to_path_buf()
                        } else {
                            project.root().join(install_path)
                        };
                        absolute_path.starts_with(workspace_root)
                    } else {
                        false
                    }
                })
            } else {
                false
            }
        }
    };

    // Package-specific build settings are workspace settings and belong in the root project.
    let config_settings_in_workspace = match &target {
        EditTarget::Script(_) => false,
        EditTarget::Project(project) => {
            project.workspace().install_path() != project.root()
                && !config_settings_package.is_empty()
        }
    };

    // Update workspace members and package-specific build settings in the root `pyproject.toml`.
    if use_workspace || config_settings_in_workspace {
        let mut modified = false;
        let EditTarget::Project(project) = target else {
            unreachable!("`--workspace` and `--script` are conflicting options");
        };

        let mut toml = PyProjectTomlMut::from_toml(
            &project.workspace().pyproject_toml().raw,
            DependencyTarget::PyProjectToml,
        )?;

        // Check each requirement to see if it's a path dependency
        for requirement in &requirements {
            if let RequirementSource::Directory { install_path, .. } = &requirement.source {
                let absolute_path = if install_path.is_absolute() {
                    install_path.to_path_buf()
                } else {
                    project.root().join(install_path)
                };

                // Either `--workspace` was provided explicitly, or it was omitted but the path is
                // within the workspace root.
                let use_workspace = workspace.unwrap_or_else(|| {
                    absolute_path.starts_with(project.workspace().install_path())
                });
                if !use_workspace {
                    continue;
                }

                // If the project is already a member of the workspace, skip it.
                if project.workspace().includes(&absolute_path)? {
                    continue;
                }

                let relative_path = absolute_path
                    .strip_prefix(project.workspace().install_path())
                    .unwrap_or(&absolute_path);

                toml.add_workspace(relative_path)?;
                modified |= true;

                writeln!(
                    printer.stderr(),
                    "Added `{}` to workspace members",
                    relative_path.user_display().cyan()
                )?;
            }
        }

        if config_settings_in_workspace {
            for (package, config_settings) in config_settings_package.iter() {
                toml.add_config_settings_package(package, config_settings)?;
            }
            modified = true;
        }

        // If we modified the workspace root, we need to reload it entirely, since this can impact
        // the discovered members, etc.
        target = if modified {
            let workspace_content = toml.to_string();
            fs_err::write(
                project.workspace().install_path().join("pyproject.toml"),
                &workspace_content,
            )?;

            EditTarget::Project(
                VirtualProject::discover(
                    project.root(),
                    &DiscoveryOptions::default(),
                    cache,
                    &WorkspaceCache::default(),
                )
                .await?,
            )
        } else {
            EditTarget::Project(project)
        }
    }

    let mut toml = match &target {
        EditTarget::Script(script) => {
            PyProjectTomlMut::from_toml(&script.metadata.raw, DependencyTarget::Script)
        }
        EditTarget::Project(project) => PyProjectTomlMut::from_toml(
            &project.pyproject_toml().raw,
            DependencyTarget::PyProjectToml,
        ),
    }?;

    let edits = edits(
        requirements,
        &target,
        editable.as_ref(),
        &dependency_type,
        raw,
        rev.as_deref(),
        tag.as_deref(),
        branch.as_deref(),
        lfs,
        &extras_of_dependency,
        index,
        &mut toml,
    )?;

    if !config_settings_in_workspace {
        for (package, config_settings) in config_settings_package.iter() {
            toml.add_config_settings_package(package, config_settings)?;
        }
    }

    // If no requirements were added but a dependency group or optional dependency was specified,
    // ensure the group/extra exists. This handles the case where `uv add -r requirements.txt
    // --group <name>` or `uv add -r requirements.txt --optional <extra>` is called with an empty
    // requirements file.
    if edits.is_empty() {
        match &dependency_type {
            DependencyType::Group(group) => {
                toml.ensure_dependency_group(group)?;
            }
            DependencyType::Optional(extra) => {
                toml.ensure_optional_dependency(extra)?;
            }
            _ => {}
        }
    }

    // Validate any indexes that were provided on the command-line to ensure
    // they point to existing non-empty directories when using path URLs.
    let mut valid_indexes = Vec::with_capacity(indexes.len());
    let resolved = settings.resolver.index_locations.index_declarations();
    for index in indexes {
        // A bare default disappears from the declarations when uv substitutes its upstream.
        // Keep the machine-local proxy out of the project.
        if index.is_bare_default() && !resolved.contains(&index) {
            continue;
        }
        if let IndexUrl::Path(url) = &index.url {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("Invalid file path in index URL: {url}"))?;
            if !path.is_dir() {
                bail!("Directory not found for index: {url}");
            }
            if fs_err::read_dir(&path)?.next().is_none() {
                warn_user_once!("Index directory `{url}` is empty, skipping");
                continue;
            }
        }
        valid_indexes.push(index);
    }
    let indexes = valid_indexes;

    // Add any indexes that were provided on the command-line, in priority order.
    if !raw {
        let root_dir = match &target {
            EditTarget::Script(script) => script.path.parent().expect("script path has no parent"),
            EditTarget::Project(project) => project.root(),
        };
        let locations = IndexLocations::new(indexes, Vec::new(), Vec::new(), false)?;
        let mut indexes = locations.defined_indexes().collect::<Vec<_>>();
        indexes.reverse();
        for index in indexes {
            toml.add_index(index, root_dir)?;
        }
    }

    let content = toml.to_string();

    // Save the modified `pyproject.toml` or script.
    target.write(&content)?;

    // If `--frozen`, exit early. There's no reason to lock and sync, since we don't need a `uv.lock`
    // to exist at all.
    if frozen.is_some() {
        edit.commit();
        return Ok(ExitStatus::Success);
    }

    // If we're modifying a script, and lockfile doesn't exist, avoid creating it. We still need
    // to perform resolution, since we want to use the resolved versions to populate lower bounds
    // in the script.
    let dry_run = if let EditTarget::Script(ref script) = target {
        !LockTarget::from(script).lock_path().is_file()
    } else {
        false
    };

    // Reparse the project or script metadata so resolution sees the added requirements.
    let target = target.update(&content, &WorkspaceCache::default())?;

    // Use separate state for locking and syncing.
    let lock_state = state.fork();
    let sync_state = state;
    let python_minor = python_target.interpreter().python_minor();

    match Box::pin(lock_and_sync(
        target,
        &python_target,
        &mut toml,
        &edits,
        lock_state,
        sync_state,
        lock_check,
        no_install_project,
        only_install_project,
        no_install_workspace,
        only_install_workspace,
        no_install_local,
        only_install_local,
        no_install_package.clone(),
        only_install_package.clone(),
        &defaulted_extras,
        &defaulted_groups,
        raw,
        bounds,
        dry_run,
        constraints,
        &settings,
        &client_builder,
        installer_metadata,
        &concurrency,
        cache,
        printer,
        preview,
        malware_settings,
    ))
    .await
    {
        Ok(()) => {
            edit.commit();
            Ok(ExitStatus::Success)
        }
        Err(err) => {
            let (err, standard_library_package) = match err {
                ProjectError::Environment(EnvironmentError::Resolve(err))
                | ProjectError::Lock(LockError::Resolve(err)) => {
                    let standard_library_package =
                        standard_library_package(&err, &edits, python_minor);
                    (UvError::from(*err), standard_library_package)
                }
                ProjectError::Environment(EnvironmentError::Install(err)) => {
                    (UvError::from(*err), None)
                }
                err => return Err(UvError::from(err).into()),
            };
            Err(err
                .map_user(|cause| {
                    AddDependencyError {
                        cause,
                        standard_library_package,
                    }
                    .into()
                })
                .into())
        }
    }
}

fn standard_library_package(
    operation_error: &ResolveError,
    edits: &[DependencyEdit],
    python_minor: u8,
) -> Option<PackageName> {
    let no_solution_error = operation_error.as_no_solution()?;

    edits.iter().find_map(|edit| {
        if edit
            .source
            .as_ref()
            .is_none_or(|source| matches!(source, Source::Registry { .. }))
            && is_known_standard_library_package(python_minor, edit.requirement.name.as_ref())
            && no_solution_error
                .packages()
                .any(|package| package == &edit.requirement.name)
        {
            Some(edit.requirement.name.clone())
        } else {
            None
        }
    })
}

fn edits(
    requirements: Vec<Requirement>,
    target: &EditTarget,
    editable: Option<&EditableMode>,
    dependency_type: &DependencyType,
    raw: bool,
    rev: Option<&str>,
    tag: Option<&str>,
    branch: Option<&str>,
    lfs: GitLfsSetting,
    extras: &[ExtraName],
    index: Option<&IndexName>,
    toml: &mut PyProjectTomlMut,
) -> Result<Vec<DependencyEdit>> {
    let mut edits = Vec::<DependencyEdit>::with_capacity(requirements.len());
    for mut requirement in requirements {
        let editable = editable.and_then(|editable| editable.for_package(&requirement.name));

        // Add the specified extras.
        let mut ex = requirement.extras.to_vec();
        ex.extend(extras.iter().cloned());
        ex.sort_unstable();
        ex.dedup();
        requirement.extras = ex.into_boxed_slice();

        let (requirement, source) = match target {
            EditTarget::Script(_) | EditTarget::Project(_) if raw => {
                (uv_pep508::Requirement::from(requirement), None)
            }
            EditTarget::Script(script) => {
                let script_path = std::path::absolute(&script.path)?;
                let script_dir = script_path.parent().expect("script path has no parent");

                let existing_sources = Some(script.sources());
                resolve_requirement(
                    requirement,
                    false,
                    editable,
                    index.cloned(),
                    rev.map(ToString::to_string),
                    tag.map(ToString::to_string),
                    branch.map(ToString::to_string),
                    lfs,
                    script_dir,
                    existing_sources,
                )?
            }
            EditTarget::Project(project) => {
                let existing_sources = project
                    .pyproject_toml()
                    .tool
                    .as_ref()
                    .and_then(|tool| tool.uv.as_ref())
                    .and_then(|uv| uv.sources.as_ref())
                    .map(ToolUvSources::inner);
                let is_workspace_member = project
                    .workspace()
                    .packages()
                    .contains_key(&requirement.name);
                resolve_requirement(
                    requirement,
                    is_workspace_member,
                    editable,
                    index.cloned(),
                    rev.map(ToString::to_string),
                    tag.map(ToString::to_string),
                    branch.map(ToString::to_string),
                    lfs,
                    project.root(),
                    existing_sources,
                )?
            }
        };

        // Remove any credentials. By default, we avoid writing sensitive credentials to files that
        // will be checked into version control (e.g., `pyproject.toml` and `uv.lock`). Instead,
        // we store the credentials in a global store, and reuse them during resolution. The
        // expectation is that subsequent resolutions steps will succeed by reading from (e.g.) the
        // user's credentials store, rather than by reading from the `pyproject.toml` file.
        let source = match source {
            Some(Source::Git {
                git,
                subdirectory,
                path,
                rev,
                tag,
                branch,
                lfs,
                marker,
                extra,
                group,
            }) => {
                let mut git = git.into_url();
                let credentials = uv_auth::Credentials::from_url(&git)?;
                if let Some(credentials) = credentials {
                    debug!("Caching credentials for: {git}");
                    store_credentials(GitUpstreamUrl::new(git.clone()), credentials);

                    // Redact the credentials.
                    git.remove_credentials();
                }
                Some(Source::Git {
                    git: git.with_policy(Raw),
                    subdirectory,
                    path,
                    rev,
                    tag,
                    branch,
                    lfs,
                    marker,
                    extra,
                    group,
                })
            }
            _ => source,
        };

        // Determine the dependency type.
        let dependency_type = match &dependency_type {
            DependencyType::Dev => {
                let existing = toml.find_dependency(&requirement.name, None);
                if existing.iter().any(|dependency_type| matches!(dependency_type, DependencyType::Group(group) if group == &*DEV_DEPENDENCIES)) {
                    // If the dependency already exists in `dependency-groups.dev`, use that.
                    DependencyType::Group(DEV_DEPENDENCIES.clone())
                } else if existing.iter().any(|dependency_type| matches!(dependency_type, DependencyType::Dev)) {
                    // If the dependency already exists in `dev-dependencies`, use that.
                    DependencyType::Dev
                } else {
                    // Otherwise, use `dependency-groups.dev`, unless it would introduce a separate table.
                    match (toml.has_dev_dependencies(), toml.has_dependency_group(&DEV_DEPENDENCIES)) {
                        (true, false) => DependencyType::Dev,
                        (false, true) => DependencyType::Group(DEV_DEPENDENCIES.clone()),
                        (true, true) => DependencyType::Group(DEV_DEPENDENCIES.clone()),
                        (false, false) => DependencyType::Group(DEV_DEPENDENCIES.clone()),
                    }
                }
            }
            DependencyType::Group(group) if group == &*DEV_DEPENDENCIES => {
                let existing = toml.find_dependency(&requirement.name, None);
                if existing.iter().any(|dependency_type| matches!(dependency_type, DependencyType::Group(group) if group == &*DEV_DEPENDENCIES)) {
                    // If the dependency already exists in `dependency-groups.dev`, use that.
                    DependencyType::Group(DEV_DEPENDENCIES.clone())
                } else if existing.iter().any(|dependency_type| matches!(dependency_type, DependencyType::Dev)) {
                    // If the dependency already exists in `dev-dependencies`, use that.
                    DependencyType::Dev
                } else {
                    // Otherwise, use `dependency-groups.dev`.
                    DependencyType::Group(DEV_DEPENDENCIES.clone())
                }
            }
            DependencyType::Production => DependencyType::Production,
            DependencyType::Optional(extra) => DependencyType::Optional(extra.clone()),
            DependencyType::Group(group) => DependencyType::Group(group.clone()),
        };

        // Update the `pyproject.toml`.
        let edit = match &dependency_type {
            DependencyType::Production => {
                toml.add_dependency(&requirement, source.as_ref(), raw)?
            }
            DependencyType::Dev => toml.add_dev_dependency(&requirement, source.as_ref(), raw)?,
            DependencyType::Optional(extra) => {
                toml.add_optional_dependency(extra, &requirement, source.as_ref(), raw)?
            }
            DependencyType::Group(group) => {
                toml.add_dependency_group_requirement(group, &requirement, source.as_ref(), raw)?
            }
        };

        // If the edit was inserted before the end of the list, update the existing edits.
        if let ArrayEdit::Add(index) = &edit {
            for edit in &mut edits {
                if edit.dependency_type == dependency_type {
                    match &mut edit.edit {
                        ArrayEdit::Add(existing) => {
                            if *existing >= *index {
                                *existing += 1;
                            }
                        }
                        ArrayEdit::Update(existing) => {
                            if *existing >= *index {
                                *existing += 1;
                            }
                        }
                    }
                }
            }
        }

        edits.push(DependencyEdit {
            dependency_type,
            requirement,
            source,
            edit,
        });
    }
    Ok(edits)
}

/// Re-lock and re-sync the project after a series of edits.
#[expect(clippy::fn_params_excessive_bools)]
async fn lock_and_sync(
    mut target: EditTarget,
    python_target: &PythonTarget,
    toml: &mut PyProjectTomlMut,
    edits: &[DependencyEdit],
    mut lock_state: UniversalState,
    sync_state: PlatformState,
    lock_check: LockCheck,
    no_install_project: bool,
    only_install_project: bool,
    no_install_workspace: bool,
    only_install_workspace: bool,
    no_install_local: bool,
    only_install_local: bool,
    no_install_package: Vec<PackageName>,
    only_install_package: Vec<PackageName>,
    extras: &ExtrasSpecificationWithDefaults,
    groups: &DependencyGroupsWithDefaults,
    raw: bool,
    bound_kind: Option<AddBoundsKind>,
    dry_run: bool,
    constraints: Vec<NameRequirementSpecification>,
    settings: &ResolverInstallerSettings,
    client_builder: &BaseClientBuilder<'_>,
    installer_metadata: bool,
    concurrency: &Concurrency,
    cache: &Cache,
    printer: Printer,
    preview: Preview,
    malware_settings: &MalwareCheckSettings,
) -> Result<(), ProjectError> {
    let install_options = InstallOptions::new(
        no_install_project,
        only_install_project,
        no_install_workspace,
        only_install_workspace,
        no_install_local,
        only_install_local,
        no_install_package,
        only_install_package,
    );
    let first_party_exclusions = match &target {
        EditTarget::Project(project) => {
            PackageSelection::from_args(false, &[], project.project_name()).first_party_exclusions(
                project.workspace(),
                project.project_name(),
                &install_options,
            )
        }
        EditTarget::Script(..) => BTreeSet::new(),
    };
    let mut lock = Box::pin(
        LockOperation::new(
            if let LockCheck::Enabled(lock_check) = lock_check {
                LockMode::Locked(python_target.interpreter(), lock_check)
            } else if dry_run {
                LockMode::DryRun(python_target.interpreter())
            } else {
                LockMode::Write(python_target.interpreter())
            },
            &settings.resolver,
            client_builder,
            &lock_state,
            Box::new(DefaultResolveLogger),
            concurrency,
            cache,
            &WorkspaceCache::default(),
            printer,
            preview,
        )
        .with_constraints(constraints.clone())
        .with_first_party_exclusions(first_party_exclusions.clone())
        .execute((&target).into()),
    )
    .await?
    .into_lock();

    // Avoid modifying the user request further if `--raw-sources` is set.
    if !raw {
        // Extract the minimum-supported version for each dependency.
        let mut minimum_version =
            FxHashMap::with_capacity_and_hasher(lock.packages().len(), FxBuildHasher);
        for dist in lock.packages() {
            let name = dist.name();
            let Some(version) = dist.version() else {
                continue;
            };
            match minimum_version.entry(name) {
                Entry::Vacant(entry) => {
                    entry.insert(version);
                }
                Entry::Occupied(mut entry) => {
                    if version < *entry.get() {
                        entry.insert(version);
                    }
                }
            }
        }

        // If any of the requirements were added without version specifiers, add a lower bound.
        let mut modified = false;
        for edit in edits {
            // Only set a minimum version for newly-added dependencies (as opposed to updates).
            let ArrayEdit::Add(index) = &edit.edit else {
                continue;
            };

            // Only set a minimum version for registry requirements.
            if edit
                .source
                .as_ref()
                .is_some_and(|source| !matches!(source, Source::Registry { .. }))
            {
                continue;
            }

            // Only set a minimum version for registry requirements.
            let is_empty = match edit.requirement.version_or_url.as_ref() {
                Some(VersionOrUrl::VersionSpecifier(version)) => version.is_empty(),
                Some(VersionOrUrl::Url(_)) => false,
                None => true,
            };
            if !is_empty {
                if let Some(bound_kind) = bound_kind {
                    writeln!(
                        printer.stderr(),
                        "{} Using explicit requirement `{}` over bounds preference `{}`",
                        "note:".bold(),
                        edit.requirement,
                        bound_kind
                    )?;
                }
                continue;
            }

            // Set the minimum version.
            let Some(minimum) = minimum_version.get(&edit.requirement.name) else {
                continue;
            };

            // Drop the local version identifier, which isn't permitted in `>=` constraints.
            // For example, convert `1.2.3+local` to `1.2.3`.
            let minimum = (*minimum).clone().without_local();

            toml.set_dependency_bound(
                &edit.dependency_type,
                *index,
                minimum,
                bound_kind.unwrap_or_default(),
            )?;

            modified = true;
        }

        // Save the modified `pyproject.toml`. No need to check for changes in the underlying
        // string content, since the above loop _must_ change an empty specifier to a non-empty
        // specifier.
        if modified {
            let content = toml.to_string();

            // Write the updated `pyproject.toml` to disk.
            target.write(&content)?;

            // Reparse the updated metadata so the second lock includes the new version bounds.
            target = target.update(&content, &WorkspaceCache::default())?;

            // Invalidate any cached project metadata. Reusing a metadata-free lock may not
            // populate the in-memory index.
            if let EditTarget::Project(VirtualProject::Project(ref project)) = target {
                let url = SafeUrl::from_file_path(project.project_root())
                    .expect("project root is a valid URL");
                let distribution_id = url.distribution_id();
                lock_state
                    .index_mut()
                    .distributions_mut()
                    .context("Cannot invalidate project metadata while the cache is in use")?
                    .remove(&distribution_id);
            }

            // If the file was modified, we have to lock again, though the only expected change is
            // the addition of the minimum version specifiers.
            lock = Box::pin(
                LockOperation::new(
                    if let LockCheck::Enabled(lock_check) = lock_check {
                        LockMode::Locked(python_target.interpreter(), lock_check)
                    } else if dry_run {
                        LockMode::DryRun(python_target.interpreter())
                    } else {
                        LockMode::Write(python_target.interpreter())
                    },
                    &settings.resolver,
                    client_builder,
                    &lock_state,
                    Box::new(SummaryResolveLogger),
                    concurrency,
                    cache,
                    &WorkspaceCache::default(),
                    printer,
                    preview,
                )
                .with_constraints(constraints)
                .with_first_party_exclusions(first_party_exclusions)
                .execute((&target).into()),
            )
            .await?
            .into_lock();
        }
    }

    let EditTarget::Project(project) = target else {
        // If we're not adding to a project, exit early.
        return Ok(());
    };

    let PythonTarget::Environment(venv) = python_target else {
        // If we're not syncing, exit early.
        return Ok(());
    };

    // Identify the installation target.
    let target = InstallTarget::from_project(
        &project,
        &lock,
        PackageSelection::from_args(false, &[], project.project_name()),
    );

    sync_from_lock(
        target,
        venv,
        extras,
        groups,
        None,
        install_options,
        Modifications::Sufficient,
        None,
        settings.into(),
        client_builder,
        &sync_state,
        Box::new(DefaultInstallLogger),
        installer_metadata,
        concurrency,
        cache,
        &WorkspaceCache::default(),
        DryRun::Disabled,
        printer,
        preview,
        MalwareCheckContext::from(malware_settings),
    )
    .await?;

    Ok(())
}

/// Resolves the source for a requirement and processes it into a PEP 508 compliant format.
fn resolve_requirement(
    requirement: Requirement,
    workspace: bool,
    editable: Option<bool>,
    index: Option<IndexName>,
    rev: Option<String>,
    tag: Option<String>,
    branch: Option<String>,
    lfs: GitLfsSetting,
    root: &Path,
    existing_sources: Option<&BTreeMap<PackageName, Sources>>,
) -> Result<(uv_pep508::Requirement, Option<Source>), anyhow::Error> {
    let result = Source::from_requirement(
        &requirement.name,
        requirement.source.clone(),
        workspace,
        editable,
        index,
        rev,
        tag,
        branch,
        lfs,
        root,
        existing_sources,
    );

    let source = match result {
        Ok(source) => source,
        Err(SourceError::UnresolvedReference(rev)) => {
            bail!(
                "Cannot resolve Git reference `{rev}` for requirement `{name}`. Specify the reference with one of `--tag`, `--branch`, or `--rev`, or use the `--raw-sources` flag.",
                name = requirement.name
            )
        }
        Err(err) => return Err(err.into()),
    };

    // Ignore the PEP 508 source by clearing the URL.
    let mut processed_requirement = uv_pep508::Requirement::from(requirement);
    processed_requirement.clear_url();

    Ok((processed_requirement, source))
}

#[derive(Debug, Clone)]
struct DependencyEdit {
    dependency_type: DependencyType,
    requirement: uv_pep508::Requirement,
    source: Option<Source>,
    edit: ArrayEdit,
}
