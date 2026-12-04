//! Failures from lockfile policy, parsing, and resolution.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use owo_colors::OwoColorize;

use uv_client::{ClientBuildError, FlatIndexError};
use uv_command_support::UvError;
use uv_configuration::{ExcludeNewerChange, ForkStrategy, ResolutionMode};
use uv_distribution::{LoweringError, MetadataError};
use uv_distribution_types::{
    ExtraBuildRequiresError, IndexCredentialsError, IndexUrlError, RequiresPython,
};
use uv_errors::{Hinted, Hints};
use uv_lock::{
    Lock, LockError as LockDataError, LockParseError, LockPreviewError, LockSatisfactionError,
};
use uv_macros::DebugNoInline;
use uv_normalize::{GroupName, PackageName};
use uv_pep440::VersionSpecifiers;
use uv_pep508::MarkerTreeContents;
use uv_platform_tags::TagsError;
use uv_python_discovery::PythonSelectionError;
use uv_requirements::ScriptRequirementsError;
use uv_resolve_operations::Error as ResolveError;
use uv_settings::{FrozenSource, LockedSource};
use uv_shell::shlex_posix;
use uv_static::{EnvVars, parse_boolish_environment_variable};
use uv_types::HashStrategyError;
use uv_workspace::dependency_groups::DependencyGroupError;
use uv_workspace::{DefaultGroupsError, WorkspaceError};

use crate::LockTarget;

/// The input and environment restrictions to account for when creating a lockfile.
#[derive(Debug)]
pub struct LockfileCreationHint {
    target: LockfileCreationTarget,
    project_dir: PathBuf,
    locked: bool,
    frozen: bool,
    retry_edit: bool,
}

/// The input to select when creating a missing lockfile.
#[derive(Debug)]
enum LockfileCreationTarget {
    Project,
    Script(PathBuf),
    UnsavedScript,
}

impl LockfileCreationHint {
    /// A script from stdin or a URL has no local lock target until it is saved.
    pub fn new(target: Option<LockTarget<'_>>, project_dir: &Path) -> Self {
        // An absolute path identifies the input even when the command changes directory.
        let absolute =
            |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let project_dir = absolute(project_dir);
        let target = match target {
            Some(LockTarget::Workspace(_)) => LockfileCreationTarget::Project,
            Some(LockTarget::Script(script)) => {
                LockfileCreationTarget::Script(absolute(&script.path))
            }
            None => LockfileCreationTarget::UnsavedScript,
        };
        // A fresh invocation inherits both environment settings, including any shadowed by flags.
        let enabled = |var| matches!(parse_boolish_environment_variable(var), Ok(Some(true)));
        Self {
            target,
            project_dir,
            locked: enabled(EnvVars::UV_LOCKED),
            frozen: enabled(EnvVars::UV_FROZEN),
            retry_edit: false,
        }
    }
}

impl fmt::Display for LockfileCreationHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let locked = if self.locked { " --no-locked" } else { "" };
        let frozen = if self.frozen { " --no-frozen" } else { "" };
        // An edit only writes a script lockfile if one already exists.
        if self.retry_edit && matches!(self.target, LockfileCreationTarget::Script(_)) {
            write!(
                f,
                "To edit the script, rerun the command with `--no-locked{frozen}`. "
            )?;
        } else if self.retry_edit {
            return write!(
                f,
                "To allow this command to create the lockfile with your changes, rerun it with `--no-locked{frozen}`."
            );
        }
        let (script, script_shell) = match &self.target {
            LockfileCreationTarget::Project => (String::new(), None),
            LockfileCreationTarget::Script(path) => {
                let (argument, shell) = uv_shell::quote_path_argument(path);
                (format!(" --script {argument}"), shell)
            }
            LockfileCreationTarget::UnsavedScript => (" --script <path>".to_string(), None),
        };
        // The invoking shell can start elsewhere, including when uv changes directory
        // or discovers configuration beside a script. Select the same discovery root.
        let (project, project_shell) = uv_shell::quote_path_argument(&self.project_dir);
        let unsaved = matches!(self.target, LockfileCreationTarget::UnsavedScript);
        if unsaved {
            f.write_str("Save the script to a local file, then run ")?;
        } else {
            f.write_str("To create the lockfile, run ")?;
        }
        write!(f, "`uv lock{script} --project {project}{locked}{frozen}`")?;
        if let Some(shell) = script_shell.or(project_shell) {
            write!(f, " in {shell}")?;
        }
        f.write_str(" with the same global and resolution options.")?;
        if unsaved {
            f.write_str(" Run the saved file to use its lockfile.")?;
        }
        Ok(())
    }
}

/// The source of a missing lockfile error.
#[derive(Debug, Clone, Copy)]
pub enum MissingLockfileSource {
    /// Frozen mode required an existing lockfile.
    Frozen(FrozenSource),
    /// A lock check required an existing lockfile.
    Locked(LockedSource),
}

impl std::fmt::Display for MissingLockfileSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frozen(source) => write!(f, "`{source}`"),
            Self::Locked(source) => write!(f, "`{source}`"),
        }
    }
}

impl From<LockedSource> for MissingLockfileSource {
    fn from(source: LockedSource) -> Self {
        Self::Locked(source)
    }
}

impl From<FrozenSource> for MissingLockfileSource {
    fn from(source: FrozenSource) -> Self {
        Self::Frozen(source)
    }
}

/// A validation mismatch that can explain a changed lockfile.
#[derive(Debug, thiserror::Error)]
pub enum LockMismatchReason {
    #[error("An upgrade was requested")]
    Upgrade,
    #[error("A refresh was requested")]
    Refresh,
    #[error(
        "Resolution mode changed from `{locked}` to `{requested}`",
        locked = locked.cyan(),
        requested = requested.cyan(),
    )]
    ResolutionMode {
        locked: ResolutionMode,
        requested: ResolutionMode,
    },
    #[error(
        "Fork strategy changed from `{locked}` to `{requested}`",
        locked = locked.cyan(),
        requested = requested.cyan(),
    )]
    ForkStrategy {
        locked: ForkStrategy,
        requested: ForkStrategy,
    },
    #[error("{0}")]
    ExcludeNewer(ExcludeNewerChange),
    #[error("Locked forks do not cover the supported environments")]
    ForkEnvironmentCoverage,
    #[error("Locked forks do not cover the required Python versions")]
    ForkPythonCoverage,
    #[error("Supported environments changed")]
    SupportedEnvironments,
    #[error("Required environments changed")]
    RequiredEnvironments,
    #[error("Minimum libc version changed")]
    MinimumLibcVersion,
    #[error("Configured conflicts changed")]
    Conflicts,
    #[error(
        "Python requirement changed from `{locked}` to `{requested}`",
        locked = locked.cyan(),
        requested = requested.cyan(),
    )]
    RequiresPython {
        locked: RequiresPython,
        requested: RequiresPython,
    },
    #[error("Pre-release policy changed")]
    Prerelease,
    #[error("Required hash algorithms changed")]
    HashAlgorithms,
    #[error(transparent)]
    Satisfaction(Box<LockSatisfactionError>),
}

/// A failure while reading, validating, or resolving a lockfile.
#[derive(thiserror::Error, DebugNoInline)]
pub enum LockError {
    #[error("The lockfile at `{filename}` needs to be updated, but `{lock_source}` was provided.")]
    LockMismatch {
        filename: PathBuf,
        lock_source: LockedSource,
        /// The replacement lock, if resolution completed before reporting the mismatch.
        resolved: Option<Box<Lock>>,
        #[source]
        reason: Option<Box<LockMismatchReason>>,
    },

    #[error(
        "The lockfile at `{0}` has non-canonical formatting at line {1}, but `{2}` was provided."
    )]
    LockFormat(PathBuf, usize, LockedSource),

    #[error("Unable to find lockfile at `{1}`, but {0} was provided.")]
    MissingLockfile(MissingLockfileSource, PathBuf, LockfileCreationHint),

    #[error("{0} requires a local script with a lockfile.")]
    MissingScriptLockfile(MissingLockfileSource, LockfileCreationHint),

    #[error(
        "The lockfile at `uv.lock` needs to be updated, but {1} was provided: Missing workspace member `{0}`."
    )]
    LockWorkspaceMismatch(PackageName, MissingLockfileSource),

    #[error(
        "The lockfile at `uv.lock` uses an unsupported schema version (v{1}, but only v{0} is supported). Downgrade to a compatible uv version, or remove the `uv.lock` prior to running `uv lock` or `uv sync`."
    )]
    UnsupportedLockVersion(u32, u32),

    #[error(
        "The lockfile change would downgrade `{filename}` from revision {existing} to revision {resolved}"
    )]
    RevisionDowngrade {
        filename: PathBuf,
        script: Option<PathBuf>,
        existing: u32,
        resolved: u32,
    },

    #[error(transparent)]
    Preview(#[from] LockPreviewError),

    #[error(
        "Failed to parse `uv.lock`, which uses an unsupported schema version (v{1}, but only v{0} is supported). Downgrade to a compatible uv version, or remove the `uv.lock` prior to running `uv lock` or `uv sync`."
    )]
    UnparsableLockVersion(u32, u32, #[source] toml::de::Error),

    #[error("Failed to serialize `uv.lock`")]
    LockSerialization(#[from] toml_edit::ser::Error),

    #[error(
        "Supported environments must be disjoint, but the following markers overlap: `{0}` and `{1}`"
    )]
    OverlappingMarkers(String, String, String),

    #[error("Environment markers `{0}` don't overlap with Python requirement `{1}`")]
    DisjointEnvironment(MarkerTreeContents, VersionSpecifiers),

    #[error("Environment marker is empty")]
    EmptyEnvironment,

    #[error("Failed to parse `uv.lock`")]
    UvLockParse(#[source] toml::de::Error),

    #[error("Group `{0}` is not defined in the project's `dependency-groups` table")]
    MissingGroupProject(GroupName),

    #[error("Group `{0}` is not defined in any project's `dependency-groups` table")]
    MissingGroupProjects(GroupName),

    #[error("PEP 723 scripts do not support dependency groups, but group `{0}` was specified")]
    MissingGroupScript(GroupName),

    #[error(transparent)]
    ClientBuild(#[from] ClientBuildError),

    #[error(transparent)]
    FlatIndex(#[from] Box<FlatIndexError>),

    #[error(transparent)]
    Lowering(#[from] Box<LoweringError>),

    #[error(transparent)]
    Metadata(#[from] MetadataError),

    #[error(transparent)]
    ExtraBuildRequires(#[from] ExtraBuildRequiresError),

    #[error(transparent)]
    IndexCredentials(#[from] IndexCredentialsError),

    #[error(transparent)]
    IndexUrl(#[from] IndexUrlError),

    #[error(transparent)]
    Lock(#[from] LockDataError),

    #[error(transparent)]
    Tags(#[from] TagsError),

    #[error(transparent)]
    PythonSelection(#[from] Box<PythonSelectionError>),

    #[error(transparent)]
    Resolve(#[from] Box<ResolveError>),

    #[error(transparent)]
    HashStrategy(#[from] HashStrategyError),

    #[error(transparent)]
    DependencyGroup(#[from] DependencyGroupError),

    #[error(transparent)]
    DefaultGroups(#[from] DefaultGroupsError),

    #[error(transparent)]
    Workspace(#[from] WorkspaceError),

    #[error(transparent)]
    Fmt(#[from] fmt::Error),

    #[error(transparent)]
    Io(#[from] io::Error),

    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
}

impl From<LockParseError> for LockError {
    fn from(error: LockParseError) -> Self {
        match error {
            LockParseError::UnsupportedVersion { supported, version } => {
                Self::UnsupportedLockVersion(supported, version)
            }
            LockParseError::UnparsableVersion {
                supported,
                version,
                source,
            } => Self::UnparsableLockVersion(supported, version, source),
            LockParseError::Preview(err) => Self::Preview(err),
            LockParseError::Toml(source) => Self::UvLockParse(source),
        }
    }
}

impl From<LockError> for UvError {
    fn from(error: LockError) -> Self {
        match error {
            error @ (LockError::LockMismatch { .. }
            | LockError::RevisionDowngrade { .. }
            | LockError::Preview(_)
            | LockError::LockFormat(..)
            | LockError::MissingLockfile(..)
            | LockError::MissingScriptLockfile(..)
            | LockError::IndexCredentials(_)
            | LockError::LockWorkspaceMismatch(..)) => Self::user(error),
            LockError::Resolve(error) => Self::from(*error),
            LockError::ClientBuild(error) => Self::from(error),
            LockError::PythonSelection(error) => Self::from(*error),
            error @ (LockError::UnsupportedLockVersion(..)
            | LockError::UnparsableLockVersion(..)
            | LockError::LockSerialization(_)
            | LockError::OverlappingMarkers(..)
            | LockError::DisjointEnvironment(..)
            | LockError::EmptyEnvironment
            | LockError::UvLockParse(_)
            | LockError::MissingGroupProject(_)
            | LockError::MissingGroupProjects(_)
            | LockError::MissingGroupScript(_)
            | LockError::FlatIndex(_)
            | LockError::Lowering(_)
            | LockError::Metadata(_)
            | LockError::ExtraBuildRequires(_)
            | LockError::IndexUrl(_)
            | LockError::Lock(_)
            | LockError::Tags(_)
            | LockError::HashStrategy(_)
            | LockError::DependencyGroup(_)
            | LockError::DefaultGroups(_)
            | LockError::Workspace(_)
            | LockError::Fmt(_)
            | LockError::Io(_)
            | LockError::Anyhow(_)) => Self::unexpected(error.into()),
        }
    }
}

impl LockError {
    /// An edit is rolled back on failure, so creating a lockfile separately would
    /// resolve the manifest without the requested changes.
    #[must_use]
    pub fn for_edit(mut self) -> Self {
        if let Self::MissingLockfile(_, _, hint) = &mut self {
            hint.retry_edit = true;
        }
        self
    }
}

impl Hinted for LockError {
    fn hints(&self) -> Hints<'_> {
        match self {
            Self::LockMismatch { .. } | Self::LockWorkspaceMismatch(..) => {
                Hints::from("To update the lockfile, run `uv lock`.")
            }
            Self::LockFormat(..) => Hints::from(
                "To regenerate the lockfile, run `uv lock --refresh --preview-features lockfile-format-check`.",
            ),
            Self::RevisionDowngrade { script, .. } => {
                let script = script
                    .as_ref()
                    .map_or_default(|path| format!(" --script {}", shlex_posix(path)));
                Hints::from(format!(
                    "Update uv to a newer version, or run `uv lock{script} --refresh` \
                     to allow the downgrade."
                ))
            }
            Self::OverlappingMarkers(_, rhs, replacement) => {
                Hints::from(format!("replace `{rhs}` with `{replacement}`"))
            }
            Self::Preview(error) => error.hints(),
            Self::Lowering(error) => error.hints(),
            Self::Metadata(error) => error.hints(),
            Self::Resolve(error) => error.hints(),
            Self::Lock(error) => error.hints(),
            Self::PythonSelection(error) => error.hints(),
            Self::MissingLockfile(_, _, hint) | Self::MissingScriptLockfile(_, hint) => {
                Hints::from(hint.to_string())
            }
            Self::UnsupportedLockVersion(..)
            | Self::UnparsableLockVersion(..)
            | Self::LockSerialization(_)
            | Self::DisjointEnvironment(..)
            | Self::EmptyEnvironment
            | Self::UvLockParse(_)
            | Self::MissingGroupProject(_)
            | Self::MissingGroupProjects(_)
            | Self::MissingGroupScript(_)
            | Self::ClientBuild(_)
            | Self::FlatIndex(_)
            | Self::ExtraBuildRequires(_)
            | Self::IndexCredentials(_)
            | Self::IndexUrl(_)
            | Self::Tags(_)
            | Self::HashStrategy(_)
            | Self::DependencyGroup(_)
            | Self::DefaultGroups(_)
            | Self::Workspace(_)
            | Self::Fmt(_)
            | Self::Io(_)
            | Self::Anyhow(_) => Hints::none(),
        }
    }
}

impl From<FlatIndexError> for LockError {
    fn from(error: FlatIndexError) -> Self {
        Self::FlatIndex(Box::new(error))
    }
}

impl From<LoweringError> for LockError {
    fn from(error: LoweringError) -> Self {
        Self::Lowering(Box::new(error))
    }
}

impl From<PythonSelectionError> for LockError {
    fn from(error: PythonSelectionError) -> Self {
        Self::PythonSelection(Box::new(error))
    }
}

impl From<ResolveError> for LockError {
    fn from(error: ResolveError) -> Self {
        Self::Resolve(Box::new(error))
    }
}

impl From<ScriptRequirementsError> for LockError {
    fn from(error: ScriptRequirementsError) -> Self {
        match error {
            ScriptRequirementsError::Io(error) => Self::Io(error),
            ScriptRequirementsError::IndexUrl(error) => Self::IndexUrl(error),
            ScriptRequirementsError::Lowering(error) => Self::Lowering(error),
        }
    }
}

impl From<LockValidationError> for LockError {
    fn from(error: LockValidationError) -> Self {
        match error {
            LockValidationError::Lock(error) => Self::Lock(error),
            LockValidationError::Tags(error) => Self::Tags(error),
        }
    }
}

/// A failure while validating an existing lockfile against its requirements.
#[derive(Debug, thiserror::Error)]
pub enum LockValidationError {
    #[error(transparent)]
    Lock(#[from] LockDataError),

    #[error(transparent)]
    Tags(#[from] TagsError),
}
