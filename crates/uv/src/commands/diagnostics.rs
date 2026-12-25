use std::fmt;

use tracing::trace;

use crate::commands::pip::install::ExternallyManagedError;
use crate::commands::project::ProjectError;
use crate::commands::project::add::AddDependencyError;
use crate::commands::project::remove::DependencyNotFoundError;
use crate::commands::project::run::RecursionLimitError;
use crate::commands::python::install::InvalidUpgradeRequestError;
use crate::commands::tool::run::{ToolRunScriptError, ToolRunUsageError};
use crate::commands::tool::upgrade::ToolUpgradeError;
use crate::commands::tool::{ExecutableConflictError, NoExecutablesError};
use uv_build_commands::Error as BuildError;
use uv_command_support::UvError;
use uv_errors::{Hinted, Hints};

/// Render the diagnostic and hints for each independent failure.
/// Argument errors remain visible in silent mode.
pub(crate) fn write_command_error(
    error: &UvError,
    stream: &mut impl fmt::Write,
    silent: bool,
) -> fmt::Result {
    let err = match error {
        UvError::User(err) => err,
        UvError::Argument(err) => return write_error_chain(err, stream),
        UvError::Unexpected(err) => {
            trace!(
                "Error chain:\n{}",
                uv_errors::debug_error_chain(err.as_ref())
            );
            if err.backtrace().status() == std::backtrace::BacktraceStatus::Captured {
                trace!("Error backtrace:\n{}", err.backtrace());
            }
            err
        }
        UvError::Batch(errors) => {
            for error in errors {
                write_command_error(error, stream, silent)?;
            }
            return Ok(());
        }
    };
    if !silent {
        write_error_chain(err, stream)?;
    }
    Ok(())
}

/// Format an error chain with the default user-facing hints and output settings.
fn write_error_chain(err: &anyhow::Error, stream: impl fmt::Write) -> fmt::Result {
    uv_errors::write_error_chain_with_options(
        err.as_ref(),
        &hints_for_error(err),
        uv_errors::ErrorOptions::default().with_stream(stream),
    )
}

/// Walk an error chain and collect hint strings from all known error types.
///
/// This is the central "hint for error" function. It walks the full error chain
/// (via `anyhow::Error::chain`) and tries to downcast each error to known types
/// that implement [`Hinted`]. All hint rendering logic should be consolidated here.
pub(crate) fn hints_for_error(err: &anyhow::Error) -> Hints<'static> {
    let mut hints = Hints::none();
    for cause in err.chain() {
        collect_hint::<AddDependencyError>(cause, &mut hints);
        collect_hint::<ToolRunUsageError>(cause, &mut hints);
        collect_hint::<ToolUpgradeError>(cause, &mut hints);
        collect_hint::<Box<uv_resolver::NoSolutionError>>(cause, &mut hints);
        collect_hint::<uv_resolver::NoSolutionError>(cause, &mut hints);
        collect_hint::<uv_resolver::ResolveError>(cause, &mut hints);
        collect_hint::<uv_lock::LockError>(cause, &mut hints);
        collect_hint::<uv_lock_operations::LockError>(cause, &mut hints);
        collect_hint::<uv_resolve_operations::Error>(cause, &mut hints);
        collect_hint::<uv_install_operations::Error>(cause, &mut hints);
        collect_hint::<ToolRunScriptError>(cause, &mut hints);
        collect_hint::<RecursionLimitError>(cause, &mut hints);
        collect_hint::<DependencyNotFoundError>(cause, &mut hints);
        collect_hint::<ProjectError>(cause, &mut hints);
        collect_hint::<uv_environment_operations::EnvironmentError>(cause, &mut hints);
        collect_hint::<uv_python_discovery::PythonSelectionError>(cause, &mut hints);
        collect_hint::<NoExecutablesError>(cause, &mut hints);
        collect_hint::<ExecutableConflictError>(cause, &mut hints);
        collect_hint::<ExternallyManagedError>(cause, &mut hints);
        collect_hint::<InvalidUpgradeRequestError>(cause, &mut hints);
        collect_hint::<BuildError>(cause, &mut hints);
        collect_hint::<uv_build_backend::Error>(cause, &mut hints);
        collect_hint::<uv_build_frontend::Error>(cause, &mut hints);
        collect_hint::<uv_python_discovery::Error>(cause, &mut hints);
        collect_hint::<uv_installer::IncompatibleWheelError>(cause, &mut hints);
        collect_hint::<uv_installer::PlanError>(cause, &mut hints);
        collect_hint::<uv_distribution::Error>(cause, &mut hints);
        collect_hint::<uv_distribution_types::MissingExcludeNewerOffset>(cause, &mut hints);
        collect_hint::<uv_python_interpreter::BrokenLink>(cause, &mut hints);
        collect_hint::<uv_lock::PylockTomlError>(cause, &mut hints);
        collect_hint::<uv_pip_commands::PylockResolutionError>(cause, &mut hints);
        collect_hint::<uv_requirements_txt::MakeEditableError>(cause, &mut hints);
        collect_hint::<uv_requirements::ScriptRequirementsError>(cause, &mut hints);
        collect_hint::<uv_python_interpreter::InterpreterError>(cause, &mut hints);
        collect_hint::<uv_workspace::pyproject::SourceError>(cause, &mut hints);
        collect_hint::<uv_workspace::WorkspaceError>(cause, &mut hints);
        collect_hint::<uv_distribution::LoweringError>(cause, &mut hints);
        collect_hint::<uv_virtualenv::Error>(cause, &mut hints);
        collect_hint::<uv_cache::Error>(cause, &mut hints);
        collect_hint::<uv_client::Error>(cause, &mut hints);
        collect_hint::<uv_client::NoSystemCertificates>(cause, &mut hints);
        #[cfg(not(feature = "self-update"))]
        collect_hint::<crate::ExternallyInstalledError>(cause, &mut hints);
    }
    hints
}

/// If `cause` can be downcast to `T`, collect its hints.
fn collect_hint<T: Hinted + std::error::Error + 'static>(
    cause: &(dyn std::error::Error + 'static),
    hints: &mut Hints<'static>,
) {
    if let Some(inner) = cause.downcast_ref::<T>() {
        hints.extend(inner.hints());
    }
}

#[cfg(test)]
mod tests {
    use insta::{assert_debug_snapshot, assert_snapshot};

    use uv_command_support::UvError;
    use uv_lock_operations::LockError;
    use uv_project_commands::ProjectError;
    use uv_settings::{LockedFlag, LockedSource};
    use uv_workspace::pyproject::{PyprojectTomlError, SourceError};

    use super::{ToolUpgradeError, hints_for_error, write_command_error};

    #[test]
    fn reports_nested_failures_with_context_and_hints_in_order() -> anyhow::Result<()> {
        let error = UvError::Batch(vec![
            UvError::user(ToolUpgradeError::NotInstalled("ruff".parse()?)),
            UvError::Batch(vec![
                UvError::unexpected(anyhow::anyhow!("index unavailable")),
                UvError::user(ToolUpgradeError::InvalidReceipt("black".parse()?)),
            ]),
        ])
        .context("Failed to upgrade tools".to_string());

        let mut output = String::new();
        write_command_error(&error, &mut output, false)?;
        assert_snapshot!(anstream::adapter::strip_str(&output), @"
        error: Failed to upgrade tools
          cause: `ruff` is not installed

        hint: To install `ruff`, run `uv tool install ruff`.
        error: Failed to upgrade tools
          cause: index unavailable
        error: Failed to upgrade tools
          cause: `black` is missing a valid receipt

        hint: To reinstall `black`, run `uv tool install --force black`.
        ");
        Ok(())
    }

    #[test]
    fn reports_only_argument_errors_in_silent_batches() -> anyhow::Result<()> {
        let error = UvError::Batch(vec![
            UvError::user(anyhow::anyhow!("invalid input")),
            UvError::Batch(vec![
                UvError::argument(anyhow::anyhow!("invalid argument")),
                UvError::unexpected(anyhow::anyhow!("index unavailable")),
            ]),
        ]);

        let mut output = String::new();
        write_command_error(&error, &mut output, true)?;
        assert_snapshot!(anstream::adapter::strip_str(&output), @"error: invalid argument");
        Ok(())
    }

    #[test]
    fn collects_source_hints_through_pyproject_errors() {
        let err = anyhow::Error::new(PyprojectTomlError::Source(SourceError::OverlappingMarkers(
            "sys_platform == 'win32'".to_string(),
            "python_version == '3.12'".to_string(),
            "python_version != '3.12'".to_string(),
        )));

        let hints = hints_for_error(&err);
        assert_debug_snapshot!(hints.iter().collect::<Vec<_>>(), @r#"
        [
            "replace `python_version == '3.12'` with `python_version != '3.12'`",
        ]
        "#);
    }

    #[test]
    fn collects_workspace_hint_for_missing_pyproject() {
        let error = anyhow::Error::new(uv_workspace::WorkspaceError::from(
            uv_workspace::WorkspaceErrorKind::MissingPyprojectToml,
        ));

        let hints = hints_for_error(&error);
        assert_debug_snapshot!(hints.iter().collect::<Vec<_>>(), @r#"
        [
            "To create a project, run `uv init`.",
        ]
        "#);
    }

    #[test]
    fn collects_lock_hints_through_context() {
        let error =
            LockError::LockFormat("uv.lock".into(), 3, LockedSource::Cli(LockedFlag::Check));

        // Command context retains the lockfile's regeneration hint.
        let error = anyhow::Error::new(error).context("Failed to check the lockfile");

        let hints = hints_for_error(&error);
        assert_debug_snapshot!(hints.iter().collect::<Vec<_>>(), @r#"
        [
            "To regenerate the lockfile, run `uv lock --refresh --preview-features lockfile-format-check`.",
        ]
        "#);
    }

    #[test]
    fn collects_lock_hints_through_project_errors() {
        let error =
            LockError::LockFormat("uv.lock".into(), 3, LockedSource::Cli(LockedFlag::Check));

        // Project and command context retain the lockfile's regeneration hint.
        let error =
            anyhow::Error::new(ProjectError::from(error)).context("Failed to check the lockfile");

        let hints = hints_for_error(&error);
        assert_debug_snapshot!(hints.iter().collect::<Vec<_>>(), @r#"
        [
            "To regenerate the lockfile, run `uv lock --refresh --preview-features lockfile-format-check`.",
        ]
        "#);
    }
}
