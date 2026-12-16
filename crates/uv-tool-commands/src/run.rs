use std::ffi::OsString;
use std::fmt::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use uv_dispatch::PlatformState;
use uv_distribution_types::RequirementScope;
use uv_environment_operations::environment::CachedEnvironment;

use anyhow::{Context, bail};
use console::Term;
use itertools::Itertools;
use owo_colors::OwoColorize;
use tokio::process::Command;
use tracing::{debug, warn};

use uv_cache::{Cache, Refresh};
use uv_cache_info::Timestamp;
use uv_client::{BaseClientBuilder, RegistryClientBuilder};
use uv_configuration::{
    Concurrency, Constraints, DependencyMode, GitLfsSetting, TargetTriple, ToolRunCommand,
};
use uv_distribution::LoweredExtraBuildDependencies;
use uv_distribution_types::{
    IndexCapabilities, IndexUrl, InstalledDist, InstalledDistKind, Name,
    NameRequirementSpecification, Requirement, RequirementSource, UnresolvedRequirement,
    UnresolvedRequirementSpecification,
};
use uv_errors::{HintOrdering, Hinted, Hints};
use uv_installer::{InstallationStrategy, SatisfiesResult, SitePackages};
use uv_normalize::PackageName;
use uv_pep440::{VersionSpecifier, VersionSpecifiers};
use uv_pep508::MarkerTree;
use uv_preview::Preview;
use uv_python_discovery::ConfigDiscovery;
use uv_python_discovery::PythonInstallation;
use uv_python_interpreter::PythonEnvironment;
use uv_python_types::{
    EnvironmentPreference, PythonArchitecture, PythonDownloads, PythonPreference, PythonRequest,
};
use uv_requirements::{RequirementsSource, RequirementsSpecification};
use uv_settings::{PythonInstallMirrors, ResolverInstallerOptions, ToolOptions};
use uv_shell::WindowsRunnable;
use uv_static::EnvVars;
use uv_tool::{InstalledTools, Tool, entrypoint_paths};
use uv_warnings::{warn_user_once, warn_user_once_with_chain};
use uv_workspace::WorkspaceCache;

use uv_command_support::{
    ExitStatus, Printer, UvError, child::read_env_files, child::run_to_completion,
};

use crate::common::{ToolPython, matching_packages, refine_interpreter};
use crate::error::ToolError;
use crate::requirements::resolve_requirements;
use crate::{Target, ToolRequest};
use uv_environment_operations::{EnvironmentError, EnvironmentSpecification};
use uv_install_operations::loggers::{DefaultInstallLogger, SummaryInstallLogger};
use uv_python_discovery::PythonDownloadReporter;
use uv_resolve_operations as operations;
use uv_resolve_operations::latest::LatestClient;
use uv_resolve_operations::loggers::{DefaultResolveLogger, SummaryResolveLogger};
use uv_resolve_operations::{resolution_markers, resolution_tags};
use uv_settings::ResolverInstallerSettings;
use uv_settings::ResolverSettings;

/// Context for invocation mistakes that are specific to `uv tool run` and `uvx`.
#[derive(Debug)]
enum ToolRunUsageContext {
    UvxRun {
        arguments: String,
    },
    Verbose {
        verbose_flag: String,
        target: String,
        invocation_source: ToolRunCommand,
    },
}

/// A tool resolution failure with context for correcting a likely invocation mistake.
#[derive(Debug, thiserror::Error)]
#[error("Failed to run tool")]
pub struct ToolRunUsageError {
    #[source]
    cause: anyhow::Error,
    context: ToolRunUsageContext,
}

impl uv_errors::Hinted for ToolRunUsageError {
    fn hints(&self) -> uv_errors::Hints<'_> {
        uv_errors::Hints::from(match &self.context {
            ToolRunUsageContext::UvxRun { arguments } => format!(
                "`{}` invokes the `{}` package. Did you mean `{}`?",
                format!("uvx run {arguments}").green(),
                "run".cyan(),
                format!("uvx {arguments}").green()
            ),
            ToolRunUsageContext::Verbose {
                verbose_flag,
                target,
                invocation_source,
            } => format!(
                "You provided `{}` to `{}`. Did you mean to provide it to `{}`? e.g., `{}`",
                verbose_flag.cyan(),
                target.cyan(),
                invocation_source.to_string().cyan(),
                format!("{invocation_source} {verbose_flag} {target}").green()
            ),
        })
        .with_ordering(HintOrdering::Last)
    }
}

/// Check if the given arguments contain a verbose flag (e.g., `--verbose`, `-v`, `-vv`, etc.)
fn find_verbose_flag(args: &[std::ffi::OsString]) -> Option<&str> {
    args.iter().find_map(|arg| {
        let arg_str = arg.to_str()?;
        if arg_str == "--verbose" {
            Some("--verbose")
        } else if arg_str.starts_with("-v") && arg_str.chars().skip(1).all(|c| c == 'v') {
            Some(arg_str)
        } else {
            None
        }
    })
}

/// Run a command.
#[expect(clippy::fn_params_excessive_bools)]
pub async fn run(
    command: Option<Vec<OsString>>,
    from: Option<String>,
    with: &[RequirementsSource],
    constraints: &[RequirementsSource],
    overrides: &[RequirementsSource],
    build_constraints: &[RequirementsSource],
    show_resolution: bool,
    lfs: GitLfsSetting,
    python: Option<String>,
    python_platform: Option<TargetTriple>,
    install_mirrors: PythonInstallMirrors,
    options: ResolverInstallerOptions,
    settings: ResolverInstallerSettings,
    client_builder: BaseClientBuilder<'_>,
    invocation_source: ToolRunCommand,
    isolated: bool,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    installer_metadata: bool,
    concurrency: Concurrency,
    cache: Cache,
    workspace_cache: WorkspaceCache,
    printer: Printer,
    env_file: Vec<PathBuf>,
    no_env_file: bool,
    preview: Preview,
) -> anyhow::Result<ExitStatus> {
    /// Whether the target looks like a Python script rather than a package source.
    fn is_python_script(target: &str) -> bool {
        let has_script_extension = Path::new(target)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py") || ext.eq_ignore_ascii_case("pyw"));
        if !has_script_extension {
            return false;
        }

        // A package source can end in `.py`, including named and unnamed Git requirements.
        // Bare names like `script.py` remain ambiguous and should still receive the script hint.
        match RequirementsSpecification::parse_package(target) {
            Ok(requirement) => matches!(
                requirement.requirement,
                UnresolvedRequirement::Named(Requirement {
                    source: RequirementSource::Registry { .. },
                    ..
                })
            ),
            Err(_) => true,
        }
    }

    if settings.resolver.torch_backend.is_some() {
        warn_user_once!(
            "The `--torch-backend` option is experimental and may change without warning."
        );
    }

    let env_file_environment = if no_env_file {
        Vec::new()
    } else {
        read_env_files(env_file.as_slice())?
    };

    let Some(command) = command else {
        // When a command isn't provided, we'll show a brief help including available tools
        show_help(invocation_source, &cache, printer).await?;
        // Exit as Clap would after displaying help
        return Ok(ExitStatus::Error);
    };

    let Some((target, args)) = command.split_first() else {
        return Err(anyhow::anyhow!("No tool command provided"));
    };

    let Some(target) = target.to_str() else {
        return Err(anyhow::anyhow!(
            "Tool command could not be parsed as UTF-8 string. Use `--from` to specify the package name"
        ));
    };

    if let Some(ref from) = from {
        if is_python_script(from) {
            let package_name = PackageName::from_str(from)?;
            return Err(ToolRunScriptError::FromScript {
                package_name,
                target: target.to_string(),
                invocation: invocation_source,
            }
            .into());
        }
    } else {
        let target_path = Path::new(target);

        // If the user tries to invoke `uvx script.py`, hint them towards `uv run`.
        if is_python_script(target) {
            return if target_path.try_exists()? {
                Err(ToolRunScriptError::TargetScriptExists {
                    path: target_path.to_path_buf(),
                    invocation: invocation_source,
                }
                .into())
            } else {
                let package_name = PackageName::from_str(target)?;
                Err(ToolRunScriptError::TargetScriptMissing {
                    package_name,
                    target: target.to_string(),
                    invocation: invocation_source,
                }
                .into())
            };
        }
    }

    // If the user tries to invoke `uvx run ruff`, hint them towards `uvx ruff`, but only if
    // the `run` package is guaranteed to come from PyPI.
    let (mut target, mut args) = (target, args);
    if from.is_none()
        && invocation_source == ToolRunCommand::Uvx
        && target == "run"
        && settings
            .resolver
            .index_locations
            .indexes()
            .all(|index| matches!(index.url, IndexUrl::Pypi(..)))
    {
        let term = Term::stderr();
        if term.is_term() {
            let rest = args.iter().map(|s| s.to_string_lossy()).join(" ");
            let prompt = format!(
                "`{}` invokes the `{}` package. Did you mean `{}`?",
                format!("uvx run {rest}").green(),
                "run".cyan(),
                format!("uvx {rest}").green()
            );
            let confirmation = uv_console::confirm(&prompt, &term, true)?;
            if confirmation {
                let Some((next_target, next_args)) = args.split_first() else {
                    return Err(anyhow::anyhow!("No tool command provided"));
                };
                let Some(next_target) = next_target.to_str() else {
                    return Err(anyhow::anyhow!(
                        "Tool command could not be parsed as UTF-8 string. Use `--from` to specify the package name"
                    ));
                };
                target = next_target;
                args = next_args;
            }
        }
    }

    let request = ToolRequest::parse(target, from.as_deref())?;

    // If the user passed, e.g., `ruff@latest`, refresh the cache.
    let cache = if request.is_latest() {
        cache.with_refresh(Refresh::All(Timestamp::now()))
    } else {
        cache
    };

    // Get or create a compatible environment in which to execute the tool.
    let result = Box::pin(get_or_create_environment(
        &request,
        with,
        constraints,
        overrides,
        build_constraints,
        show_resolution,
        python.as_deref(),
        python_platform,
        install_mirrors,
        options,
        &settings,
        &client_builder,
        isolated,
        lfs,
        python_preference,
        python_arch,
        python_downloads,
        installer_metadata,
        &concurrency,
        &cache,
        &workspace_cache,
        printer,
        preview,
    ))
    .await;

    let explicit_from = from.is_some();
    let (from, environment) = match result {
        Ok(resolution) => resolution,
        Err(
            err @ (ToolError::Resolve(_)
            | ToolError::Environment(
                EnvironmentError::Resolve(_) | EnvironmentError::Install(_),
            )),
        ) => {
            let uvx_run =
                from.is_none() && invocation_source == ToolRunCommand::Uvx && target == "run";
            let verbose_flag = find_verbose_flag(args);
            let err = match err {
                ToolError::Resolve(err)
                | ToolError::Environment(EnvironmentError::Resolve(err))
                    if uvx_run || verbose_flag.is_none() =>
                {
                    UvError::from(err.with_resolution_context("tool"))
                }
                err => UvError::from(err),
            };
            // If the user ran `uvx run ...`, the `run` is likely a mistake. Show a dedicated hint.
            if uvx_run {
                let rest = args.iter().map(|s| s.to_string_lossy()).join(" ");
                return Err(err
                    .map_user(|cause| {
                        ToolRunUsageError {
                            cause,
                            context: ToolRunUsageContext::UvxRun { arguments: rest },
                        }
                        .into()
                    })
                    .into());
            }

            if let Some(verbose_flag) = verbose_flag {
                return Err(err
                    .map_user(|cause| {
                        ToolRunUsageError {
                            cause,
                            context: ToolRunUsageContext::Verbose {
                                verbose_flag: verbose_flag.to_string(),
                                target: target.to_string(),
                                invocation_source,
                            },
                        }
                        .into()
                    })
                    .into());
            }

            return Err(err.into());
        }

        Err(
            ToolError::Requirements(err)
            | ToolError::Environment(EnvironmentError::Requirements(err)),
        ) => {
            return Err(UvError::from(
                operations::Error::Requirements(err).with_resolution_context("`--with`"),
            )
            .into());
        }
        Err(err) => return Err(UvError::from(err).into()),
    };

    // TODO(zanieb): Determine the executable command via the package entry points
    let executable = from.executable();
    let site_packages = SitePackages::from_environment(&environment)?;

    // Check if the provided command is not part of the executables for the `from` package,
    // and if it's provided by another package in the environment.
    let provider_hints = match &from {
        ToolRequirement::Python { .. } => None,
        ToolRequirement::Package { requirement, .. } => Some(ExecutableProviderHints::new(
            executable,
            requirement,
            &site_packages,
            invocation_source,
        )),
    };

    if let Some(ref provider_hints) = provider_hints {
        if provider_hints.not_from_any() {
            if !explicit_from {
                // If the user didn't use `--from` and the command isn't in the environment, we're now
                // just invoking an arbitrary executable on the `PATH` and should exit instead.
                writeln!(printer.stderr(), "{provider_hints}")?;
                return Ok(ExitStatus::Failure);
            }
            // In the case where `--from` is used, we'll warn on failure if the command is not found
            // TODO(zanieb): Consider if we should require `--with` instead of `--from` in this case?
            // It'd be a breaking change but would make `uvx` invocations safer.
        } else if !provider_hints.has_expected_provider() {
            // However, if the user used `--from`, we shouldn't fail because they requested that the
            // package and executable be different. We'll warn if the executable comes from another
            // package though, because that could be confusing
            warn_user_once_with_chain!(provider_hints, provider_hints.hints());
        }
    }

    // Construct the command
    let mut process = if cfg!(windows) {
        WindowsRunnable::from_script_path(environment.scripts(), executable.as_ref()).into()
    } else {
        Command::new(executable)
    };

    process.args(args);
    process.envs(env_file_environment);

    // Construct the `PATH` environment variable.
    let new_path = std::env::join_paths(
        std::iter::once(environment.scripts().to_path_buf()).chain(
            std::env::var_os(EnvVars::PATH)
                .as_ref()
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .context("Failed to build new PATH variable")?;
    process.env(EnvVars::PATH, new_path);

    // Spawn and wait for completion
    // Standard input, output, and error streams are all inherited
    let space = if args.is_empty() { "" } else { " " };
    debug!(
        "Running `{}{space}{}`",
        executable,
        args.iter().map(|arg| arg.to_string_lossy()).join(" ")
    );

    let handle = match process.spawn() {
        Ok(handle) => Ok(handle),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(ref provider_hints) = provider_hints {
                if provider_hints.not_from_any() && explicit_from {
                    // We deferred this warning earlier, because `--from` was used and the command
                    // could have come from the `PATH`. Display a more helpful message instead of the
                    // OS error.
                    writeln!(printer.stderr(), "{provider_hints}")?;
                    return Ok(ExitStatus::Failure);
                }
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
    .with_context(|| format!("Failed to spawn: {executable}"))?;

    run_to_completion(handle).await
}

/// Return the entry points for the specified package.
fn get_entrypoints(
    from: &PackageName,
    site_packages: &SitePackages,
) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let installed = site_packages.get_packages(from);
    let Some(installed_dist) = installed.first().copied() else {
        bail!("Expected at least one requirement")
    };

    Ok(entrypoint_paths(
        site_packages,
        installed_dist.name(),
        installed_dist.version(),
    )?)
}

/// Display a list of tools that provide the executable.
///
/// If there is no package providing the executable, we will display a message to how to install a package.
async fn show_help(
    invocation_source: ToolRunCommand,
    cache: &Cache,
    printer: Printer,
) -> anyhow::Result<()> {
    let help = format!(
        "See `{}` for more information.",
        format!("{invocation_source} --help").bold()
    );

    writeln!(
        printer.stdout(),
        "Provide a command to run with `{}`.\n",
        format!("{invocation_source} <command>").bold()
    )?;

    let installed_tools = InstalledTools::from_settings()?;
    let _lock = match installed_tools.lock().await {
        Ok(lock) => lock,
        Err(err)
            if err
                .as_io_error()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            writeln!(printer.stdout(), "{help}")?;
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };

    let tools = installed_tools
        .tools()?
        .into_iter()
        // Skip invalid tools
        .filter_map(|(name, tool)| {
            tool.ok().and_then(|_| {
                installed_tools
                    .get_environment(&name, cache)
                    .ok()
                    .flatten()
                    .and_then(|tool_env| tool_env.version().ok())
                    .map(|version| (name, version))
            })
        })
        .sorted_by(|(name1, ..), (name2, ..)| name1.cmp(name2))
        .collect::<Vec<_>>();

    // No tools installed or they're all malformed
    if tools.is_empty() {
        writeln!(printer.stdout(), "{help}")?;
        return Ok(());
    }

    // Display the tools
    writeln!(printer.stdout(), "The following tools are installed:\n")?;
    for (name, version) in tools {
        writeln!(
            printer.stdout(),
            "- {} v{version}",
            format!("{name}").bold()
        )?;
    }

    writeln!(printer.stdout(), "\n{help}")?;

    Ok(())
}

/// A set of hints about the packages that provide an executable.
#[derive(Debug)]
struct ExecutableProviderHints<'a> {
    /// The requested executable for the command
    executable: &'a str,
    /// The package from which the executable is expected to come from
    from: &'a Requirement,
    /// The packages in the [`PythonEnvironment`] the command will run in
    site_packages: &'a SitePackages,
    /// The packages with matching executable names
    packages: Vec<InstalledDist>,
    /// The source of the invocation, for suggestions to the user
    invocation_source: ToolRunCommand,
}

impl<'a> ExecutableProviderHints<'a> {
    fn new(
        executable: &'a str,
        from: &'a Requirement,
        site_packages: &'a SitePackages,
        invocation_source: ToolRunCommand,
    ) -> Self {
        let packages = matching_packages(executable, site_packages);
        ExecutableProviderHints {
            executable,
            from,
            site_packages,
            packages,
            invocation_source,
        }
    }

    /// Whether the expected package provides the executable.
    fn has_expected_provider(&self) -> bool {
        self.packages
            .iter()
            .any(|package| package.name() == &self.from.name)
    }

    /// If the executable is not provided by any package.
    fn not_from_any(&self) -> bool {
        self.packages.is_empty()
    }
}

impl std::error::Error for ExecutableProviderHints<'_> {}

impl Hinted for ExecutableProviderHints<'_> {
    fn hints(&self) -> Hints<'_> {
        if self.not_from_any() || self.has_expected_provider() {
            return Hints::none();
        }

        let package = match self.packages.as_slice() {
            [package] => package.name().as_str(),
            _ => "PKG",
        };
        let command = format!(
            "{} --from {package} {}",
            self.invocation_source, self.executable
        );
        Hints::from(format!("Consider using `{}` instead.", command.green()))
    }
}

impl std::fmt::Display for ExecutableProviderHints<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            executable,
            from,
            site_packages,
            packages,
            invocation_source,
        } = self;

        match packages.as_slice() {
            [] => {
                let entrypoints = match get_entrypoints(&from.name, site_packages) {
                    Ok(entrypoints) => entrypoints,
                    Err(err) => {
                        warn!("Failed to get entrypoints for `{from}`: {err}");
                        return Ok(());
                    }
                };
                if entrypoints.is_empty() {
                    write!(
                        f,
                        "Package `{}` does not provide any executables.",
                        from.name.red()
                    )?;
                    return Ok(());
                }
                writeln!(
                    f,
                    "An executable named `{}` is not provided by package `{}`.",
                    executable.cyan(),
                    from.name.cyan(),
                )?;
                writeln!(f, "The following executables are available:")?;
                for (name, _) in &entrypoints {
                    writeln!(f, "- {}", name.cyan())?;
                }
                let name = match entrypoints.as_slice() {
                    [entrypoint] => entrypoint.0.as_str(),
                    _ => "<EXECUTABLE-NAME>",
                };
                // If the user didn't use `--from`, suggest it
                if *executable == from.name.as_str() {
                    let suggested_command =
                        format!("{} --from {} {name}", invocation_source, from.name);
                    writeln!(f, "\nUse `{}` instead.", suggested_command.green().bold())?;
                }
            }
            [package] if package.name() == &from.name => {
                write!(
                    f,
                    "An executable named `{}` is provided by package `{}`",
                    executable.cyan(),
                    from.name.cyan(),
                )?;
            }
            [package] => {
                write!(
                    f,
                    "An executable named `{}` is not provided by package `{}` but is available via the dependency `{}`.",
                    executable.cyan(),
                    from.name.cyan(),
                    package.name().cyan(),
                )?;
            }
            packages => {
                let provided_by = packages
                    .iter()
                    .map(|package| format!("- {}", package.name().cyan()))
                    .join("\n");
                if !self.has_expected_provider() {
                    write!(
                        f,
                        "An executable named `{}` is not provided by package `{}` but is available via the following dependencies:\n{provided_by}",
                        executable.cyan(),
                        from.name.cyan(),
                    )?;
                } else {
                    write!(
                        f,
                        "An executable named `{}` is provided by package `{}` but is also available via the following dependencies:\n{provided_by}\nUnexpected behavior may occur.",
                        executable.cyan(),
                        from.name.cyan(),
                    )?;
                }
            }
        }

        Ok(())
    }
}

// Clippy isn't happy about the difference in size between these variants, but
// [`ToolRequirement::Package`] is the more common case and it seems annoying to box it.
#[derive(Debug)]
#[expect(clippy::large_enum_variant)]
enum ToolRequirement {
    Python {
        executable: String,
    },
    Package {
        executable: String,
        requirement: Requirement,
    },
}

impl ToolRequirement {
    fn executable(&self) -> &str {
        match self {
            Self::Python { executable, .. } => executable,
            Self::Package { executable, .. } => executable,
        }
    }
}

impl std::fmt::Display for ToolRequirement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Python { .. } => write!(f, "python"),
            Self::Package { requirement, .. } => write!(f, "{requirement}"),
        }
    }
}

/// Read the installed packages only if the tool's settings permit reuse.
fn reusable_site_packages(
    environment: &PythonEnvironment,
    receipt: &Tool,
    requirement: &Requirement,
    options: ToolOptions,
) -> anyhow::Result<Option<SitePackages>> {
    let (options, build) = options.split_package_options();
    let (saved, saved_build) = receipt.options().clone().split_package_options();
    if options != saved {
        return Ok(None);
    }

    // Resolving a bare name again can select a different distribution. Only
    // fall back to a fresh install on a read error if the caller supplied a source.
    let packages = match SitePackages::from_environment(environment) {
        Ok(packages) => packages,
        Err(err) if matches!(requirement.source, RequirementSource::Registry { .. }) => {
            return Err(err);
        }
        Err(_) => return Ok(None),
    };

    // A no-op upgrade can turn an exception to a global ban into a conflict.
    // We can't inspect isolated build dependencies after installation, so
    // only reuse the build if the request allows both formats for those names.
    let unresolved_conflict = receipt
        .options()
        .overlapping_build_rules()
        .iter()
        .any(|name| build.no_build_package(name) || build.no_binary_package(name));
    let can_reuse_builds = !unresolved_conflict && build.allows_all(&saved_build);

    let compatible = packages.iter().all(|dist| {
        let name = dist.name();
        if dist.is_prebuilt_wheel() {
            return !build.no_binary_package(name);
        }

        if !can_reuse_builds {
            return false;
        }
        if dist.build_info().is_some() {
            // The installer allows editable builds under `--no-build`.
            return dist.is_editable() || !build.no_build_package(name);
        }

        // If neither format was permitted, the receipt cannot tell us which
        // artifact an older installer left in place.
        if saved_build.no_build_package(name) && saved_build.no_binary_package(name) {
            return !build.no_build_package(name) && !build.no_binary_package(name);
        }
        true
    });
    if compatible {
        return Ok(Some(packages));
    }

    if !requirement.source.is_empty() {
        return Ok(None);
    }

    // Resolving a bare name can run an unrelated package. A project source
    // or override can supply a URL even when the receipt names a registry
    // requirement, so check both the receipt and the installed distribution.
    if let Some(requested) = receipt.requirements().first()
        && matches!(requested.source, RequirementSource::Registry { .. })
        && let [installed] = packages.get_packages(&requirement.name).as_slice()
        && matches!(installed.kind, InstalledDistKind::Registry(_))
    {
        return Ok(None);
    }

    bail!(
        "Cannot reuse the installed tool `{}` with the requested package restrictions. Use `--from` to specify its source or `--isolated` to resolve it by name",
        requirement.name
    )
}

/// Get or create a [`PythonEnvironment`] in which to run the specified tools.
///
/// If the target tool is already installed in a compatible environment, returns that
/// [`PythonEnvironment`]. Otherwise, gets or creates a [`CachedEnvironment`].
async fn get_or_create_environment(
    request: &ToolRequest<'_>,
    with: &[RequirementsSource],
    constraints: &[RequirementsSource],
    overrides: &[RequirementsSource],
    build_constraints: &[RequirementsSource],
    show_resolution: bool,
    python: Option<&str>,
    python_platform: Option<TargetTriple>,
    install_mirrors: PythonInstallMirrors,
    options: ResolverInstallerOptions,
    settings: &ResolverInstallerSettings,
    client_builder: &BaseClientBuilder<'_>,
    isolated: bool,
    lfs: GitLfsSetting,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    installer_metadata: bool,
    concurrency: &Concurrency,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
    preview: Preview,
) -> Result<(ToolRequirement, PythonEnvironment), ToolError> {
    let reporter = PythonDownloadReporter::single(printer);

    // Initialize any shared state.
    let state = PlatformState::default();

    let unresolved_target_requirement = match request {
        ToolRequest::Package {
            target: Target::Unspecified(requirement),
            ..
        } => Some(RequirementsSpecification::parse_package(requirement)?),
        _ => None,
    };

    // Determine explicit Python version requests
    let explicit_python_request = python.map(PythonRequest::parse);
    let tool_python_request = match request {
        ToolRequest::Python { request, .. } => Some(request.clone()),
        ToolRequest::Package { .. } => None,
    };

    // Resolve an argument-derived Python request, if any.
    let python_request = match (explicit_python_request, tool_python_request) {
        // e.g., `uvx --python 3.10 python3.12`
        (Some(explicit), Some(tool_request)) if tool_request != PythonRequest::Default => {
            // Conflict: both --python flag and versioned tool name
            return Err(anyhow::anyhow!(
                "Received multiple Python version requests: `{}` and `{}`",
                explicit.to_canonical_string().cyan(),
                tool_request.to_canonical_string().cyan()
            )
            .into());
        }
        // e.g, `uvx --python 3.10 ...`
        (Some(explicit), _) => Some(explicit),
        // e.g., `uvx python` or `uvx <tool>`
        (None, Some(PythonRequest::Default) | None) => None,
        // e.g., `uvx python3.12`
        (None, Some(tool_request)) => Some(tool_request),
    };
    let python_request = ToolPython::from_request(
        python_request,
        unresolved_target_requirement
            .as_ref()
            .map(|requirement| &requirement.requirement),
        ConfigDiscovery::Enabled,
        lfs,
        state.git(),
        client_builder,
        cache,
    )
    .await?
    .python_request;

    // Discover an interpreter.
    let interpreter = PythonInstallation::find_or_download(
        python_request.as_ref(),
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
    .await?
    .into_interpreter();

    let build_constraints = Constraints::from_specifications(
        operations::read_constraints(build_constraints, client_builder).await?,
    );

    let from = match request {
        ToolRequest::Python {
            executable: request_executable,
            ..
        } => ToolRequirement::Python {
            executable: request_executable.unwrap_or("python").to_string(),
        },
        ToolRequest::Package {
            executable: request_executable,
            target,
        } => {
            let (executable, requirement) = match target {
                // Ex) `ruff>=0.6.0`
                Target::Unspecified(requirement) => {
                    let spec = unresolved_target_requirement.clone().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Expected parsed requirement for unresolved target `{requirement}`"
                        )
                    })?;

                    // Extract the verbatim executable name, if possible.
                    let name = match &spec.requirement {
                        UnresolvedRequirement::Named(..) => {
                            // Identify the package name from the PEP 508 specifier.
                            //
                            // For example, given `ruff>=0.6.0`, extract `ruff`, to use as the executable name.
                            let content = requirement.trim();
                            let index = content
                                .find(|c| !matches!(c, 'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.'))
                                .unwrap_or(content.len());
                            Some(&content[..index])
                        }
                        UnresolvedRequirement::Unnamed(..) => None,
                    };

                    let requirement = resolve_requirements(
                        vec![spec],
                        &[],
                        &interpreter,
                        &settings.resolver,
                        &build_constraints,
                        client_builder,
                        &state,
                        concurrency,
                        cache,
                        workspace_cache,
                        printer,
                        preview,
                        lfs,
                    )
                    .await?
                    .requirements
                    .pop()
                    .unwrap();

                    // Prefer, in order:
                    // 1. The verbatim executable provided by the user, independent of the requirement (as in: `uvx --from package executable`).
                    // 2. The verbatim executable provided by the user as a named requirement (as in: `uvx change_wheel_version`).
                    // 3. The resolved package name (as in: `uvx git+https://github.com/pallets/flask`).
                    let executable = request_executable
                        .map(ToString::to_string)
                        .or_else(|| name.map(ToString::to_string))
                        .unwrap_or_else(|| requirement.name.to_string());

                    (executable, requirement)
                }
                // Ex) `ruff@0.6.0`
                Target::Version(executable, name, extras, version) => {
                    let executable = request_executable
                        .map(ToString::to_string)
                        .unwrap_or_else(|| (*executable).to_string());
                    let requirement = Requirement {
                        name: name.clone(),
                        extras: extras.clone(),
                        groups: Box::new([]),
                        marker: MarkerTree::default(),
                        source: RequirementSource::Registry {
                            specifier: VersionSpecifiers::from(VersionSpecifier::equals_version(
                                version.clone(),
                            )),
                            index: None,
                            conflict: None,
                        },
                        scope: RequirementScope::Global,
                        origin: None,
                    };

                    (executable, requirement)
                }
                // Ex) `ruff@latest`
                Target::Latest(executable, name, extras) => {
                    let executable = request_executable
                        .map(ToString::to_string)
                        .unwrap_or_else(|| (*executable).to_string());
                    let requirement = Requirement {
                        name: name.clone(),
                        extras: extras.clone(),
                        groups: Box::new([]),
                        marker: MarkerTree::default(),
                        source: RequirementSource::Registry {
                            specifier: VersionSpecifiers::empty(),
                            index: None,
                            conflict: None,
                        },
                        scope: RequirementScope::Global,
                        origin: None,
                    };

                    (executable, requirement)
                }
            };

            ToolRequirement::Package {
                executable,
                requirement,
            }
        }
    };

    // For `@latest`, fetch the latest version and create a constraint.
    let latest = if let ToolRequest::Package {
        target: Target::Latest(_, name, _),
        ..
    } = &request
    {
        // Build the registry client to fetch the latest version.
        let client = RegistryClientBuilder::new(
            client_builder
                .clone()
                .keyring(settings.resolver.keyring_provider),
            cache.clone(),
        )
        .index_locations(settings.resolver.index_locations.clone())
        .index_strategy(settings.resolver.index_strategy)
        .markers(interpreter.markers())
        .platform(interpreter.platform())
        .build()?;

        // Initialize the capabilities.
        let capabilities = IndexCapabilities::default();
        let download_concurrency = concurrency.downloads_semaphore.clone();

        // Initialize the client to fetch the latest version.
        let latest_client = LatestClient {
            client: &client,
            capabilities: &capabilities,
            prerelease: &settings.resolver.prerelease,
            exclude_newer: &settings.resolver.exclude_newer,
            index_locations: &settings.resolver.index_locations,
            tags: None,
            requires_python: None,
        };

        // Fetch the latest version.
        if let Some(dist_filename) = latest_client
            .find_latest(name, None, &download_concurrency)
            .await?
        {
            let version = dist_filename.version().clone();
            debug!("Resolved `{name}@latest` to `{name}=={version}`");

            // The constraint pins the version during resolution to prevent backtracking.
            Some(Requirement {
                name: name.clone(),
                extras: vec![].into_boxed_slice(),
                groups: Box::new([]),
                marker: MarkerTree::default(),
                source: RequirementSource::Registry {
                    specifier: VersionSpecifiers::from(VersionSpecifier::equals_version(version)),
                    index: None,
                    conflict: None,
                },
                scope: RequirementScope::Global,
                origin: None,
            })
        } else {
            None
        }
    } else {
        None
    };

    // Read the `--with` requirements.
    let spec = RequirementsSpecification::from_sources(
        with,
        constraints,
        overrides,
        &[],
        None,
        client_builder,
    )
    .await?;

    // Resolve the `--from` and `--with` requirements.
    let resolved = resolve_requirements(
        spec.requirements,
        &spec.source_trees,
        &interpreter,
        &settings.resolver,
        &build_constraints,
        client_builder,
        &state,
        concurrency,
        cache,
        workspace_cache,
        printer,
        preview,
        lfs,
    )
    .await?;
    let tool = match &from {
        ToolRequirement::Package { requirement, .. } => Some(requirement.clone()),
        ToolRequirement::Python { .. } => None,
    };

    // Resolve the overrides.
    let overrides = resolve_requirements(
        spec.overrides,
        &[],
        &interpreter,
        &settings.resolver,
        &build_constraints,
        client_builder,
        &state,
        concurrency,
        cache,
        workspace_cache,
        printer,
        preview,
        lfs,
    )
    .await?
    .requirements;

    // Check reuse against the full specification, including script overrides.
    // The resolved requirements already include the source trees' dependencies.
    let spec = RequirementsSpecification {
        project: spec.project.or(resolved.project),
        requirements: tool
            .into_iter()
            .chain(resolved.requirements)
            .map(UnresolvedRequirementSpecification::from)
            .collect(),
        overrides: overrides
            .into_iter()
            .map(UnresolvedRequirementSpecification::from)
            .collect(),
        constraints: spec
            .constraints
            .into_iter()
            .chain(latest.map(NameRequirementSpecification::from))
            .collect(),
        source_trees: Vec::new(),
        ..spec
    };

    if !isolated && !request.is_latest() {
        let installed_tools = InstalledTools::from_settings()?.init()?;
        let _lock = installed_tools.lock().await?;

        if let ToolRequirement::Package { requirement, .. } = &from {
            let existing_environment = installed_tools
                .get_environment(&requirement.name, cache)?
                .filter(|environment| {
                    environment.environment().interpreter().matches_request(
                        &python_request
                            .as_ref()
                            .unwrap_or(&PythonRequest::Any)
                            .with_default_arch(python_arch.map(PythonArchitecture::into_inner)),
                        cache,
                    )
                });

            if let Some(environment) = existing_environment
                && let Ok(Some(receipt)) = installed_tools.get_tool_receipt(&requirement.name)
            {
                let options =
                    ToolOptions::from_options(options, &settings.resolver.index_locations);
                if let Some(site_packages) = reusable_site_packages(
                    environment.environment(),
                    &receipt,
                    requirement,
                    options,
                )? {
                    let ResolverInstallerSettings {
                        resolver:
                            ResolverSettings {
                                config_setting,
                                config_settings_package,
                                dependency_metadata,
                                extra_build_dependencies,
                                extra_build_variables,
                                ..
                            },
                        ..
                    } = settings;

                    // Lower the extra build dependencies, if any.
                    let extra_build_requires = LoweredExtraBuildDependencies::from_non_lowered(
                        extra_build_dependencies.clone(),
                    )
                    .into_inner();

                    // Determine the markers and tags to use for the resolution.
                    let markers = resolution_markers(None, python_platform.as_ref(), &interpreter);
                    let tags = resolution_tags(None, python_platform.as_ref(), &interpreter)?;

                    // Check if the installed packages meet the requirements.
                    if matches!(
                        site_packages.satisfies_spec(
                            &spec.requirements,
                            &spec.constraints,
                            &spec.overrides,
                            &spec.override_dependencies,
                            &spec.excludes,
                            dependency_metadata,
                            DependencyMode::Transitive,
                            InstallationStrategy::Permissive,
                            &markers,
                            &tags,
                            config_setting,
                            config_settings_package,
                            &extra_build_requires,
                            extra_build_variables,
                        ),
                        Ok(SatisfiesResult::Fresh(_))
                    ) {
                        debug!("Using existing tool `{}`", requirement.name);
                        return Ok((from, environment.into_environment()));
                    }
                }
            }
        }
    }

    let spec = EnvironmentSpecification::from(spec);

    // TODO(zanieb): When implementing project-level tools, discover the project and check if it has the tool.
    // TODO(zanieb): Determine if we should layer on top of the project environment if it is present.

    let result = CachedEnvironment::from_spec(
        spec.clone(),
        build_constraints.clone(),
        &interpreter,
        python_platform.as_ref(),
        settings,
        client_builder,
        &state,
        if show_resolution {
            Box::new(DefaultResolveLogger)
        } else {
            Box::new(SummaryResolveLogger)
        },
        if show_resolution {
            Box::new(DefaultInstallLogger)
        } else {
            Box::new(SummaryInstallLogger)
        },
        installer_metadata,
        concurrency,
        cache,
        workspace_cache,
        printer,
        preview,
    )
    .await;

    let environment = match result {
        Ok(environment) => environment,
        Err(err) => match err {
            EnvironmentError::Resolve(err) => {
                let err = *err;
                // If the resolution failed due to the discovered interpreter not satisfying the
                // `requires-python` constraint, we can try to refine the interpreter.
                //
                // For example, if we discovered a Python 3.8 interpreter on the user's machine,
                // but the tool requires Python 3.10 or later, we can try to download a
                // Python 3.10 interpreter and re-resolve.
                let Some(interpreter) = refine_interpreter(
                    &interpreter,
                    python_request.as_ref(),
                    &err,
                    client_builder,
                    &reporter,
                    &install_mirrors,
                    python_preference,
                    python_arch,
                    python_downloads,
                    cache,
                )
                .await
                .ok()
                .flatten() else {
                    return Err(err.into());
                };

                debug!(
                    "Re-resolving with Python {} (`{}`)",
                    interpreter.python_version(),
                    interpreter.sys_executable().display()
                );

                CachedEnvironment::from_spec(
                    spec,
                    build_constraints,
                    &interpreter,
                    python_platform.as_ref(),
                    settings,
                    client_builder,
                    &state,
                    if show_resolution {
                        Box::new(DefaultResolveLogger)
                    } else {
                        Box::new(SummaryResolveLogger)
                    },
                    if show_resolution {
                        Box::new(DefaultInstallLogger)
                    } else {
                        Box::new(SummaryInstallLogger)
                    },
                    installer_metadata,
                    concurrency,
                    cache,
                    workspace_cache,
                    printer,
                    preview,
                )
                .await?
            }
            err => return Err(err.into()),
        },
    };

    Ok((from, environment.into()))
}

/// A Python script was passed to `uvx` / `--from`, which doesn't support scripts.
#[derive(Debug, thiserror::Error)]
pub enum ToolRunScriptError {
    /// Script path passed to `--from`.
    #[error("It looks like you provided a Python script to `--from`, which is not supported")]
    FromScript {
        package_name: PackageName,
        target: String,
        invocation: ToolRunCommand,
    },

    /// Existing script path passed as the target of `uvx`.
    #[error(
        "It looks like you tried to run a Python script at `{path}`, which is not supported by `{invocation}`"
    )]
    TargetScriptExists {
        path: PathBuf,
        invocation: ToolRunCommand,
    },

    /// Non-existing script path passed as the target of `uvx`.
    #[error(
        "It looks like you provided a Python script to run, which is not supported by `{invocation}`"
    )]
    TargetScriptMissing {
        package_name: PackageName,
        target: String,
        invocation: ToolRunCommand,
    },
}

impl uv_errors::Hinted for ToolRunScriptError {
    fn hints(&self) -> uv_errors::Hints<'_> {
        let message = match self {
            Self::FromScript {
                package_name,
                target,
                invocation,
            } => format!(
                "If you meant to run a command from the `{}` package, use the normalized package name instead to disambiguate, e.g., `{}`",
                package_name.cyan(),
                format!("{invocation} --from {} {target}", package_name.cyan()).green(),
            ),
            Self::TargetScriptExists { path, .. } => format!(
                "Use `{}` instead",
                format!("uv run {}", path.display()).green(),
            ),
            Self::TargetScriptMissing {
                package_name,
                target,
                invocation,
            } => format!(
                "We did not find a script at the requested path. If you meant to run a command from the `{}` package, pass the normalized package name to `--from` to disambiguate, e.g., `{}`",
                package_name.cyan(),
                format!("{invocation} --from {package_name} {target}").green(),
            ),
        };
        uv_errors::Hints::from(
            uv_errors::Hint::new(message).with_ordering(uv_errors::HintOrdering::Last),
        )
    }
}
