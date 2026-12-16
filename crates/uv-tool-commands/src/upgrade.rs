use crate::common::finalize_tool_install;
use crate::error::ToolError;
use anyhow::{Context, Result};
use owo_colors::OwoColorize;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::str::FromStr;
use tracing::debug;

use uv_cache::Cache;
use uv_cache_key::CanonicalUrl;
use uv_client::BaseClientBuilder;
use uv_configuration::{
    Concurrency, Constraints, DryRun, HashCheckingMode, Modifications, Override, TargetTriple,
};
use uv_dispatch::PlatformState;
use uv_distribution_types::{ExtraBuildRequires, Index, Requirement, RequirementSource};
use uv_errors::{Hinted, Hints};
use uv_fs::{CWD, Simplified};
use uv_installer::SitePackages;
use uv_normalize::PackageName;
use uv_pep440::{Operator, Version};
use uv_preview::{Preview, PreviewFeature};
use uv_python_discovery::PythonInstallation;
use uv_python_interpreter::Interpreter;
use uv_python_types::{
    EnvironmentPreference, PythonArchitecture, PythonDownloads, PythonPreference, PythonRequest,
};
use uv_requirements::RequirementsSpecification;
use uv_settings::{
    Combine, PackageEnvironment, PythonInstallMirrors, ResolverInstallerOptions, ToolOptions,
};
use uv_tool::{InstalledTools, Tool, ToolBuildDefaults};
use uv_types::{HashStrategy, SourceTreeEditablePolicy};
use uv_workspace::WorkspaceCache;

use crate::common::{ToolLock, remove_entrypoints, tool_environment_spec};
use uv_command_support::{ExitStatus, Printer, UvError, conjunction};
use uv_environment_operations::{
    EnvironmentResolution, EnvironmentUpdate, resolve_environment, sync_environment,
    update_environment,
};
use uv_install_operations::loggers::{DefaultInstallLogger, InstallLogger, UpgradeInstallLogger};
use uv_python_discovery::PythonDownloadReporter;
use uv_resolve_operations::loggers::SummaryResolveLogger;
use uv_settings::ResolverInstallerSettings;

/// Upgrade a tool.
pub async fn upgrade(
    names: Vec<String>,
    python: Option<String>,
    python_platform: Option<TargetTriple>,
    install_mirrors: PythonInstallMirrors,
    args: ResolverInstallerOptions,
    filesystem: ResolverInstallerOptions,
    environment: &PackageEnvironment,
    client_builder: BaseClientBuilder<'_>,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    installer_metadata: bool,
    concurrency: Concurrency,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
    preview: Preview,
) -> Result<ExitStatus> {
    let installed_tools = InstalledTools::from_settings()?.init()?;
    let _lock = installed_tools.lock().await?;

    // Collect the tools to upgrade, along with any constraints.
    let names: BTreeMap<PackageName, Vec<Requirement>> = {
        if names.is_empty() {
            installed_tools
                .tools()
                .with_context(|| {
                    format!(
                        "Failed to inspect installed tools in `{}`",
                        installed_tools.root().user_display()
                    )
                })?
                .into_iter()
                .map(|(name, _)| (name, Vec::new()))
                .collect()
        } else {
            let mut map = BTreeMap::new();
            for name in names {
                let requirement = Requirement::from(uv_pep508::Requirement::parse(&name, &*CWD)?);
                map.entry(requirement.name.clone())
                    .or_insert_with(Vec::new)
                    .push(requirement);
            }
            map
        }
    };

    if names.is_empty() {
        writeln!(printer.stderr(), "Nothing to upgrade")?;
        return Ok(ExitStatus::Success);
    }

    let reporter = PythonDownloadReporter::single(printer);

    let python_request = python.as_deref().map(PythonRequest::parse);

    let interpreter = if python_request.is_some() {
        Some(
            PythonInstallation::find_or_download(
                python_request.as_ref(),
                EnvironmentPreference::OnlySystem,
                python_preference,
                python_arch,
                python_downloads,
                &client_builder,
                cache,
                Some(&reporter),
                install_mirrors.mirrors(),
                install_mirrors.python_downloads_json_url.as_deref(),
            )
            .await?
            .into_interpreter(),
        )
    } else {
        None
    };

    // Determine whether we applied any upgrades.
    let mut did_upgrade_tool = vec![];

    // Determine whether we applied any upgrades.
    let mut did_upgrade_environment = vec![];

    // Constraints that caused upgrades to be skipped or altered.
    let mut collected_constraints: Vec<(PackageName, UpgradeConstraint)> = Vec::new();

    let mut errors = Vec::new();
    for (name, constraints) in &names {
        debug!("Upgrading tool: `{name}`");
        let result = Box::pin(upgrade_tool(
            name,
            constraints,
            interpreter.as_ref(),
            python_platform.as_ref(),
            printer,
            &installed_tools,
            &args,
            &client_builder,
            cache,
            workspace_cache,
            &filesystem,
            environment,
            installer_metadata,
            &concurrency,
            preview,
        ))
        .await;

        match result {
            Ok(report) => {
                match report.outcome {
                    UpgradeOutcome::UpgradeEnvironment => {
                        did_upgrade_environment.push(name);
                    }
                    UpgradeOutcome::UpgradeTool | UpgradeOutcome::UpgradeDependencies => {
                        did_upgrade_tool.push(name);
                    }
                    UpgradeOutcome::NoOp => {
                        debug!("Upgrading `{name}` was a no-op");
                    }
                }

                if let Some(constraint) = report.constraint.clone() {
                    collected_constraints.push((name.clone(), constraint));
                }
            }
            Err(err) => {
                errors.push(
                    UvError::from(err).context(format!("Failed to upgrade {}", name.green())),
                );
            }
        }
    }

    UvError::batch(errors)?;

    if did_upgrade_tool.is_empty() && did_upgrade_environment.is_empty() {
        writeln!(printer.stderr(), "Nothing to upgrade")?;
    }

    if let Some(python_request) = python_request {
        if !did_upgrade_environment.is_empty() {
            let tools = did_upgrade_environment
                .iter()
                .map(|name| format!("`{}`", name.cyan()))
                .collect::<Vec<_>>();
            let s = if tools.len() > 1 { "s" } else { "" };
            writeln!(
                printer.stderr(),
                "Upgraded tool environment{s} for {} to {}",
                conjunction(tools),
                python_request.cyan(),
            )?;
        }
    }

    if !collected_constraints.is_empty() {
        writeln!(printer.stderr())?;
    }

    for (name, constraint) in collected_constraints {
        constraint.print(&name, printer)?;
    }

    Ok(ExitStatus::Success)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpgradeOutcome {
    /// The tool itself was upgraded.
    UpgradeTool,
    /// The tool's dependencies were upgraded, but the tool itself was unchanged.
    UpgradeDependencies,
    /// The tool's environment was upgraded.
    UpgradeEnvironment,
    /// The tool was already up-to-date.
    NoOp,
}

impl UpgradeOutcome {
    fn from_changes<'a>(
        name: &PackageName,
        packages: impl Iterator<Item = &'a PackageName>,
    ) -> Self {
        let mut outcome = Self::NoOp;
        for package in packages {
            if package == name {
                return Self::UpgradeTool;
            }
            outcome = Self::UpgradeDependencies;
        }
        outcome
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpgradeConstraint {
    /// The tool remains pinned to an exact version, so an upgrade was skipped.
    PinnedVersion { version: Version },
}

impl UpgradeConstraint {
    fn print(&self, name: &PackageName, printer: Printer) -> Result<()> {
        match self {
            Self::PinnedVersion { version } => {
                let name = name.to_string();
                let reinstall_command = format!("uv tool install {name}@latest");

                writeln!(
                    printer.stderr(),
                    "hint: `{}` is pinned to `{}` (installed with an exact version pin); reinstall with `{}` to upgrade to a new version.",
                    name.cyan(),
                    version.to_string().magenta(),
                    reinstall_command.green(),
                )?;
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpgradeReport {
    outcome: UpgradeOutcome,
    constraint: Option<UpgradeConstraint>,
}

/// An error loading an installed tool for upgrade.
#[derive(Debug, thiserror::Error)]
pub enum ToolUpgradeError {
    #[error("`{name}` is not installed", name = .0.cyan())]
    NotInstalled(PackageName),
    #[error("`{name}` is missing a valid receipt", name = .0.cyan())]
    InvalidReceipt(PackageName),
    #[error("`{name}` is missing a valid environment", name = .0.cyan())]
    InvalidEnvironment(PackageName),
}

impl Hinted for ToolUpgradeError {
    fn hints(&self) -> Hints<'_> {
        Hints::from(match self {
            Self::NotInstalled(name) => format!(
                "To install `{}`, run `{}`.",
                name.cyan(),
                format!("uv tool install {name}").green()
            ),
            Self::InvalidReceipt(name) | Self::InvalidEnvironment(name) => format!(
                "To reinstall `{}`, run `{}`.",
                name.cyan(),
                format!("uv tool install --force {name}").green()
            ),
        })
    }
}

/// Older versions of `uvx` expect the CLI list (or the environment list if
/// omitted), followed by the receipt and configuration. Repeating the same
/// upgrade should not append names to the receipt indefinitely.
fn upgraded_package_list(
    requested: Option<Vec<PackageName>>,
    saved: Option<Vec<PackageName>>,
    configured: Option<Vec<PackageName>>,
) -> Option<Vec<PackageName>> {
    if let Some(names) = &saved
        && requested
            .iter()
            .chain(&configured)
            .flatten()
            .all(|name| names.contains(name))
    {
        return saved;
    }
    requested.combine(saved).combine(configured)
}

/// Upgrade a specific tool.
async fn upgrade_tool(
    name: &PackageName,
    constraints: &[Requirement],
    interpreter: Option<&Interpreter>,
    python_platform: Option<&TargetTriple>,
    printer: Printer,
    installed_tools: &InstalledTools,
    args: &ResolverInstallerOptions,
    client_builder: &BaseClientBuilder<'_>,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    filesystem: &ResolverInstallerOptions,
    environment_options: &PackageEnvironment,
    installer_metadata: bool,
    concurrency: &Concurrency,
    preview: Preview,
) -> Result<UpgradeReport, ToolError> {
    let tool_locks = preview.is_enabled(PreviewFeature::ToolInstallLocks);
    // Ensure the tool is installed.
    let existing_tool_receipt = installed_tools
        .get_tool_receipt(name)
        .map_err(|_| ToolUpgradeError::InvalidReceipt(name.clone()))?
        .ok_or_else(|| ToolUpgradeError::NotInstalled(name.clone()))?;

    let environment = installed_tools
        .get_environment(name, cache)
        .map_err(|_| ToolUpgradeError::InvalidEnvironment(name.clone()))?
        .ok_or_else(|| ToolUpgradeError::NotInstalled(name.clone()))?;

    // Restore credentials from user configuration when the receipt refers to the same index.
    // Receipts intentionally omit credentials, including usernames needed for keyring lookups.
    let mut receipt = ResolverInstallerOptions::from(existing_tool_receipt.options().clone());
    if let (Some(stored), Some(configured)) = (
        receipt.indexes.index_url.as_ref(),
        filesystem.indexes.index_url.as_ref(),
    ) {
        let stored = Index::from(stored.clone());
        let configured = Index::from(configured.clone());

        if stored.raw_url().username().is_empty()
            && stored.raw_url().password().is_none()
            && (!configured.raw_url().username().is_empty()
                || configured.raw_url().password().is_some())
            && CanonicalUrl::new(stored.raw_url().clone())
                == CanonicalUrl::new(configured.raw_url().clone())
        {
            receipt.indexes.index_url = Some(configured.into());
        }
    }

    let saved = existing_tool_receipt.build_defaults();
    let no_build_package = upgraded_package_list(
        args.no_build_package
            .clone()
            .or_else(|| environment_options.no_build_package.clone()),
        saved.build_restrictions.clone(),
        filesystem.no_build_package.clone(),
    );
    let no_binary_package = upgraded_package_list(
        args.no_binary_package
            .clone()
            .or_else(|| environment_options.no_binary_package.clone()),
        saved.wheel_restrictions.clone(),
        filesystem.no_binary_package.clone(),
    );
    receipt.apply_receipt_overrides(&saved.rules.overrides);

    // A reset in the receipt outranks the environment, which outranks file resets.
    // Apply current flags to the receipt so an explicit global ban replaces
    // a saved reset before the environment's package rules take effect.
    receipt.no_build = args.no_build.or(receipt.no_build);
    receipt.no_binary = args.no_binary.or(receipt.no_binary);
    let mut defaults = filesystem.clone();
    defaults.no_build = receipt.no_build.or(defaults.no_build);
    defaults.no_binary = receipt.no_binary.or(defaults.no_binary);

    // A file reset clears names inherited from a previous environment or file.
    // Named CLI restrictions belong to the tool and survive that reset.
    if defaults.no_build == Some(false)
        && let Some(names) = &mut receipt.no_build_package
    {
        names.retain(|name| saved.rules.no_build_package.contains(name));
    }
    if defaults.no_binary == Some(false)
        && let Some(names) = &mut receipt.no_binary_package
    {
        names.retain(|name| saved.rules.no_binary_package.contains(name));
    }
    let mut defaults = defaults.with_build_environment(environment_options);

    // A package list from the environment supersedes a file reset. Only save
    // resets that still apply when the tool's own named rules are added.
    let reset_no_build =
        saved.reset_no_build || receipt.no_build.or(defaults.no_build) == Some(false);
    let reset_no_binary =
        saved.reset_no_binary || receipt.no_binary.or(defaults.no_binary) == Some(false);
    let saved_no_build = receipt.no_build_package.as_deref().unwrap_or_default();
    let saved_no_binary = receipt.no_binary_package.as_deref().unwrap_or_default();
    if (saved.reset_no_build && args.no_build.is_none())
        || (defaults.no_build == Some(false) && !saved_no_build.is_empty())
    {
        defaults.no_build = None;
        defaults.no_build_package = None;
    }
    if (saved.reset_no_binary && args.no_binary.is_none())
        || (defaults.no_binary == Some(false) && !saved_no_binary.is_empty())
    {
        defaults.no_binary = None;
        defaults.no_binary_package = None;
    }

    // Only repeat overrides the user explicitly made. An inherited source-only
    // rule must not silently override a new `UV_NO_BUILD_PACKAGE` restriction.
    // A CLI reset or a switch to the opposite format cancels the saved override.
    let cli_no_build = args.no_build_package.as_deref().unwrap_or_default();
    let cli_no_binary = args.no_binary_package.as_deref().unwrap_or_default();
    let mut build_overrides = saved.rules.overrides.clone();
    build_overrides.retain(|name| {
        (args.no_build != Some(false)
            && saved_no_build.contains(name)
            && !cli_no_binary.contains(name))
            || (args.no_binary != Some(false)
                && saved_no_binary.contains(name)
                && !cli_no_build.contains(name))
    });
    if let Some(packages) = &mut defaults.no_build_package {
        packages.retain(|name| !build_overrides.contains(name));
    }
    if let Some(packages) = &mut defaults.no_binary_package {
        packages.retain(|name| !build_overrides.contains(name));
    }
    // Changing a saved package rule does not grant an exception to a future
    // environment or file restriction. Record only overrides of current settings.
    let mut rules = args.build_rules(&defaults);
    rules.overrides.extend(build_overrides);
    let mut options = args
        .clone()
        .combine_with_defaults(receipt.combine(defaults));
    if options.no_build != Some(false)
        && let Some(names) = &options.no_build_package
    {
        rules.no_build_package.extend(
            names
                .iter()
                .filter(|name| saved.rules.no_build_package.contains(name))
                .cloned(),
        );
    }
    if options.no_binary != Some(false)
        && let Some(names) = &options.no_binary_package
    {
        rules.no_binary_package.extend(
            names
                .iter()
                .filter(|name| saved.rules.no_binary_package.contains(name))
                .cloned(),
        );
    }

    // An explicit global option replaces the reset. Named restrictions leave it
    // in effect for future upgrades without changing what `uvx` compares for reuse.
    let build_defaults = ToolBuildDefaults {
        reset_no_build: reset_no_build && options.no_build.is_none(),
        reset_no_binary: reset_no_binary && options.no_binary.is_none(),
        build_restrictions: no_build_package.clone(),
        wheel_restrictions: no_binary_package.clone(),
        rules,
    };
    build_defaults.apply_new_global_bans(existing_tool_receipt.options(), &mut options);
    let settings = ResolverInstallerSettings::try_from(options.clone())?;
    options.retain_receipt_lists(
        no_build_package,
        no_binary_package,
        &build_defaults.rules.overrides,
    );

    let build_constraints = existing_tool_receipt.build_constraints().to_vec();
    let manifest_constraints = existing_tool_receipt
        .constraints()
        .iter()
        .chain(constraints)
        .cloned()
        .collect::<Vec<_>>();
    let manifest_overrides = existing_tool_receipt.overrides().to_vec();
    let manifest_excludes = existing_tool_receipt.excludes().to_vec();
    let lock_manifest = ToolLock::manifest(
        existing_tool_receipt.requirements(),
        &manifest_constraints,
        manifest_overrides
            .iter()
            .cloned()
            .map(Override::Requirement),
        &manifest_excludes,
        &build_constraints,
        &settings.resolver.dependency_metadata,
    );
    let build_constraints = Constraints::from_specifications(build_constraints);

    // Resolve the requirements.
    let spec = RequirementsSpecification::from_excludes(
        existing_tool_receipt.requirements().to_vec(),
        manifest_constraints,
        manifest_overrides,
        manifest_excludes,
    );
    // Initialize any shared state.
    let state = PlatformState::default();
    // Check if we need to create a new environment — if so, resolve it first, then install the
    // requested tool.
    let requested_interpreter =
        interpreter.filter(|interpreter| !environment.environment().uses(interpreter));
    let tool_dir = installed_tools.tool_dir(name);
    // TODO(zanieb): When updating an existing environment, build it in the cache directory then
    // copy it into the tool directory.
    let (environment, outcome, tool_lock) = if tool_locks {
        let target_interpreter =
            requested_interpreter.unwrap_or_else(|| environment.environment().interpreter());
        let site_packages = SitePackages::from_environment(environment.environment())?;
        let universal_resolution = resolve_environment(
            tool_environment_spec(spec, None, Some(&site_packages)),
            EnvironmentResolution::Universal,
            target_interpreter,
            python_platform,
            SourceTreeEditablePolicy::Tool,
            build_constraints.clone(),
            &settings.resolver,
            client_builder,
            &state,
            Box::new(SummaryResolveLogger),
            concurrency,
            cache,
            workspace_cache,
            printer,
            preview,
        )
        .await?;
        let tool_lock = ToolLock::from_resolution(
            &tool_dir,
            &universal_resolution,
            &lock_manifest,
            &settings.resolver.index_locations,
        )?;
        let resolution = tool_lock.to_resolution(
            Some(name),
            target_interpreter,
            python_platform,
            &settings.resolver.build_options,
        )?;
        let hash_strategy = HashStrategy::from_resolution(&resolution, HashCheckingMode::Verify)?;

        let (environment, site_packages, logger): (_, _, Box<dyn InstallLogger>) =
            if let Some(interpreter) = requested_interpreter {
                (
                    installed_tools.create_environment(name, interpreter.clone())?,
                    None,
                    Box::new(DefaultInstallLogger),
                )
            } else {
                (
                    environment.into_environment(),
                    Some(site_packages),
                    Box::new(UpgradeInstallLogger::new(name.clone())),
                )
            };
        let changelog = sync_environment(
            &environment,
            site_packages,
            &resolution,
            hash_strategy,
            python_platform,
            build_constraints,
            (&settings).into(),
            client_builder,
            &state,
            logger,
            installer_metadata,
            concurrency,
            cache,
            printer,
            preview,
        )
        .await?;
        let outcome = if requested_interpreter.is_some() {
            UpgradeOutcome::UpgradeEnvironment
        } else {
            // Locked tools also refresh their entry points when the same version is reinstalled.
            UpgradeOutcome::from_changes(
                name,
                changelog
                    .changed_packages()
                    .chain(changelog.reinstalled_packages()),
            )
        };
        (environment, outcome, Some(tool_lock))
    } else if let Some(interpreter) = requested_interpreter {
        let resolution = resolve_environment(
            spec.into(),
            EnvironmentResolution::Specific,
            interpreter,
            python_platform,
            SourceTreeEditablePolicy::Tool,
            build_constraints.clone(),
            &settings.resolver,
            client_builder,
            &state,
            Box::new(SummaryResolveLogger),
            concurrency,
            cache,
            workspace_cache,
            printer,
            preview,
        )
        .await?;
        let environment = installed_tools.create_environment(name, interpreter.clone())?;
        sync_environment(
            &environment,
            None,
            &resolution.into(),
            HashStrategy::default(),
            python_platform,
            build_constraints,
            (&settings).into(),
            client_builder,
            &state,
            Box::new(DefaultInstallLogger),
            installer_metadata,
            concurrency,
            cache,
            printer,
            preview,
        )
        .await?;
        (environment, UpgradeOutcome::UpgradeEnvironment, None)
    } else {
        // Otherwise, upgrade the existing environment.
        let EnvironmentUpdate {
            environment,
            changelog,
        } = update_environment(
            environment.into_environment(),
            spec,
            Modifications::Exact,
            python_platform,
            SourceTreeEditablePolicy::Tool,
            build_constraints,
            ExtraBuildRequires::default(),
            &settings,
            client_builder,
            &state,
            Box::new(SummaryResolveLogger),
            Box::new(UpgradeInstallLogger::new(name.clone())),
            installer_metadata,
            concurrency,
            cache,
            workspace_cache,
            DryRun::Disabled,
            printer,
            preview,
        )
        .await?;

        let outcome = UpgradeOutcome::from_changes(name, changelog.changed_packages());
        (environment, outcome, None)
    };

    let options = ToolOptions::from_options(options, &settings.resolver.index_locations);
    if matches!(
        outcome,
        UpgradeOutcome::UpgradeEnvironment | UpgradeOutcome::UpgradeTool
    ) {
        // At this point, we updated the existing environment, so we should remove any of its
        // existing executables.
        remove_entrypoints(&existing_tool_receipt);

        let entrypoints: Vec<_> = existing_tool_receipt
            .entrypoints()
            .iter()
            .filter_map(|entry| PackageName::from_str(entry.from.as_ref()?).ok())
            .collect();

        // If we modified the target tool, reinstall the entrypoints.
        finalize_tool_install(
            &environment,
            name,
            &entrypoints,
            installed_tools,
            &options,
            build_defaults,
            true,
            existing_tool_receipt.python().to_owned(),
            existing_tool_receipt.requirements().to_vec(),
            existing_tool_receipt.constraints().to_vec(),
            existing_tool_receipt.overrides().to_vec(),
            existing_tool_receipt.excludes().to_vec(),
            existing_tool_receipt.build_constraints().to_vec(),
            tool_lock.as_ref(),
            printer,
        )?;
    } else {
        if tool_locks {
            ToolLock::write(&tool_dir, tool_lock.as_ref())?;
        }
        installed_tools.add_tool_receipt(
            name,
            existing_tool_receipt
                .clone()
                .with_options(options, build_defaults),
        )?;
    }

    let constraint = match &outcome {
        UpgradeOutcome::UpgradeDependencies | UpgradeOutcome::NoOp => {
            pinned_requirement_version(&existing_tool_receipt, name)
                .map(|version| UpgradeConstraint::PinnedVersion { version })
        }
        UpgradeOutcome::UpgradeTool | UpgradeOutcome::UpgradeEnvironment => None,
    };

    Ok(UpgradeReport {
        outcome,
        constraint,
    })
}

fn pinned_requirement_version(tool: &Tool, name: &PackageName) -> Option<Version> {
    pinned_version_from(tool.requirements(), name)
        .or_else(|| pinned_version_from(tool.constraints(), name))
}

fn pinned_version_from(requirements: &[Requirement], name: &PackageName) -> Option<Version> {
    requirements
        .iter()
        .filter(|requirement| requirement.name == *name)
        .find_map(|requirement| match &requirement.source {
            RequirementSource::Registry { specifier, .. } => {
                specifier
                    .iter()
                    .find_map(|specifier| match specifier.operator() {
                        Operator::Equal | Operator::ExactEqual => Some(specifier.version().clone()),
                        _ => None,
                    })
            }
            _ => None,
        })
}
