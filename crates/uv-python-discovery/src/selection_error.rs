//! Python request and compatibility failures.

use uv_command_support::UvError;
use uv_distribution_types::RequiresPython;
use uv_errors::{Hinted, Hints};
use uv_pep440::Version;
use uv_warnings::warn_user_with_chain;
use uv_workspace::{RequiresPythonSources, dependency_groups::DependencyGroupError};

use crate::{PythonRequirementConflicts, format_requires_python_sources};

/// A failure while discovering or validating a project or script interpreter.
#[derive(Debug, thiserror::Error)]
pub enum PythonSelectionError {
    #[error(
        "The requested interpreter resolved to Python {_0}, which is incompatible with the project's Python requirement: `{_1}`{_2}"
    )]
    RequestedPythonProjectIncompatibility(Version, RequiresPython, Box<PythonRequirementConflicts>),

    #[error(
        "The Python request from `{python_request}` resolved to Python {version}, which is incompatible with the project's Python requirement: `{requires_python}`{requires_python_sources}"
    )]
    DotPythonVersionProjectIncompatibility {
        python_request: String,
        version: Version,
        requires_python: RequiresPython,
        requires_python_sources: Box<PythonRequirementConflicts>,
    },

    #[error(
        "The resolved Python interpreter (Python {_0}) is incompatible with the project's Python requirement: `{_1}`{_2}"
    )]
    RequiresPythonProjectIncompatibility(Version, RequiresPython, Box<PythonRequirementConflicts>),

    #[error(
        "The requested interpreter resolved to Python {0}, which is incompatible with the script's Python requirement: `{1}`"
    )]
    RequestedPythonScriptIncompatibility(Version, RequiresPython),

    #[error(
        "The Python request from `{0}` resolved to Python {1}, which is incompatible with the script's Python requirement: `{2}`"
    )]
    DotPythonVersionScriptIncompatibility(String, Version, RequiresPython),

    #[error(
        "The resolved Python interpreter (Python {0}) is incompatible with the script's Python requirement: `{1}`"
    )]
    RequiresPythonScriptIncompatibility(Version, RequiresPython),

    #[error(
        "Found conflicting Python requirements:\n{}",
        format_requires_python_sources(_0)
    )]
    DisjointRequiresPython(RequiresPythonSources),

    #[error(transparent)]
    Python(#[from] crate::Error),

    #[error(transparent)]
    DependencyGroup(#[from] DependencyGroupError),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<PythonSelectionError> for UvError {
    fn from(error: PythonSelectionError) -> Self {
        if error.is_user_failure() {
            Self::user(error)
        } else {
            Self::unexpected(error.into())
        }
    }
}

impl PythonSelectionError {
    /// Return whether this is an expected user-facing failure.
    pub fn is_user_failure(&self) -> bool {
        match self {
            Self::Python(error) => error.is_user_failure(),
            Self::RequestedPythonProjectIncompatibility(..)
            | Self::DotPythonVersionProjectIncompatibility { .. }
            | Self::RequiresPythonProjectIncompatibility(..)
            | Self::RequestedPythonScriptIncompatibility(..)
            | Self::DotPythonVersionScriptIncompatibility(..)
            | Self::RequiresPythonScriptIncompatibility(..)
            | Self::DisjointRequiresPython(..)
            | Self::DependencyGroup(..)
            | Self::Io(..) => false,
        }
    }

    /// Report the error and its hints when the command can continue with the interpreter.
    pub fn warn_user(&self) {
        warn_user_with_chain!(self, self.hints());
    }
}

impl Hinted for PythonSelectionError {
    fn hints(&self) -> Hints<'_> {
        match self {
            Self::Python(error) => error.hints(),
            Self::DotPythonVersionProjectIncompatibility { .. } => Hints::from(
                "Use `uv python pin` to update the `.python-version` file to a compatible version",
            ),
            Self::RequestedPythonProjectIncompatibility(..)
            | Self::RequiresPythonProjectIncompatibility(..)
            | Self::RequestedPythonScriptIncompatibility(..)
            | Self::DotPythonVersionScriptIncompatibility(..)
            | Self::RequiresPythonScriptIncompatibility(..)
            | Self::DisjointRequiresPython(..)
            | Self::DependencyGroup(..)
            | Self::Io(..) => Hints::none(),
        }
    }
}
