//! Takes a wheel and installs it into a venv.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use itertools::Itertools;
use owo_colors::OwoColorize;
use thiserror::Error;

use uv_fs::Simplified;
use uv_macros::DebugNoInline;
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pypi_types::{MetadataError, Scheme};

pub use archive::ArchiveFileMetadata;
pub use install::{InstallerMetadata, install_wheel, installed_dist_info_path};
pub use linker::{InstallState, LinkMode};
pub use record::{RecordEntry, read_record, read_record_into_iter};
pub use requested::{PreparedRequestedUpdate, needs_requested_update};
pub use uninstall::{Uninstall, uninstall_egg, uninstall_legacy_editable, uninstall_wheel};
pub use wheel::{WheelFile, reserved_script_name, validate_and_heal_record};

mod archive;
mod install;
mod linker;
mod plan;
mod record;
mod requested;
mod script;
mod uninstall;
mod wheel;

/// The layout of the target environment into which a wheel can be installed.
#[derive(Debug, Clone)]
pub struct Layout {
    /// The Python interpreter, as returned by `sys.executable`.
    pub sys_executable: PathBuf,
    /// The Python version, as returned by `sys.version_info`.
    pub python_version: (u8, u8),
    /// The `os.name` value for the current platform.
    pub os_name: String,
    /// The [`Scheme`] paths for the interpreter.
    pub scheme: Scheme,
}

/// Note: The caller is responsible for adding the path of the wheel we're installing.
#[derive(Error, DebugNoInline)]
pub enum Error {
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Failed to make script `{}` executable", path.simplified_display())]
    ScriptPermissions { path: PathBuf, source: io::Error },
    #[error("Failed to install wheel files")]
    WalkDir(#[from] walkdir::Error),
    #[error("`RECORD` file is invalid")]
    RecordCsv(#[from] csv::Error),
    #[error("Broken virtual environment: {0}")]
    BrokenVenv(String),
    #[error(
        "Unable to create Windows launcher for: {0} (only x86_64, x86, and arm64 are supported)"
    )]
    UnsupportedWindowsArch(&'static str),
    #[error("Unable to create Windows launcher on non-Windows platform")]
    NotWindows,
    #[error("Invalid `direct_url.json`")]
    DirectUrlJson(#[from] serde_json::Error),
    #[error(transparent)]
    LauncherError(#[from] uv_trampoline_builder::Error),
    #[error(transparent)]
    Copy(#[from] uv_fs::link::LinkError),
}

impl Error {
    /// Return whether this is an expected user-facing failure.
    pub fn is_user_failure(&self) -> bool {
        match self {
            Self::Format(_) => true,
            Self::RecordCsv(error) => matches!(
                error.kind(),
                csv::ErrorKind::Utf8 { .. }
                    | csv::ErrorKind::UnequalLengths { .. }
                    | csv::ErrorKind::Deserialize { .. }
            ),
            Self::UnsupportedWindowsArch(_)
            | Self::DirectUrlJson(_)
            | Self::Io(_)
            | Self::ScriptPermissions { .. }
            | Self::WalkDir(_)
            | Self::BrokenVenv(_)
            | Self::NotWindows
            | Self::LauncherError(_)
            | Self::Copy(_) => false,
        }
    }
}

/// An error in the format of a wheel or an installed distribution.
#[derive(Error, DebugNoInline)]
pub enum FormatError {
    #[error("The wheel is invalid: Missing .dist-info directory")]
    MissingDistInfo,
    #[error(
        "The wheel is invalid: Multiple .dist-info directories found: {}",
        .0.iter()
            .filter_map(|path| path.file_stem())
            .map(|prefix| prefix.to_string_lossy())
            .format(", ")
    )]
    MultipleDistInfo(Vec<PathBuf>),
    #[error("The wheel is invalid: {0}")]
    InvalidMetadata(Box<MetadataError>),
    #[error("The wheel is invalid: Failed to decode `{filename}` file: {error}")]
    DecodeHeader {
        filename: &'static str,
        error: astral_mail_headers::DecodeError,
    },
    #[error("The wheel is invalid: Invalid Wheel-Version in `WHEEL` file: {0:?}")]
    InvalidWheelVersion(Option<String>),
    #[error("The wheel is invalid: Unsupported wheel major version (expected 1, got {0})")]
    UnsupportedWheelMajorVersion(String),
    #[error("The wheel is invalid: Unknown wheel data type: {}", .0.display())]
    UnknownWheelDataType(OsString),
    #[error("The wheel is invalid: Expected a directory at `{}`", .0.display())]
    WheelDataNotDirectory(PathBuf),
    #[error("The wheel is invalid: Expected a file at `{}`", .0.display())]
    WheelRecordNotFile(PathBuf),
    #[error("The wheel is invalid: Cannot install `{}` as both a file and a directory", .0.user_display())]
    ConflictingWheelPaths(PathBuf),
    #[error("The wheel is invalid: `entry_points.txt` is invalid: {0}")]
    InvalidEntryPoints(astral_ini::Error),
    #[error("The wheel is invalid: Invalid entry point name in [{section}]: {name:?}")]
    InvalidEntryPointName { section: &'static str, name: String },
    #[error("The wheel is invalid: invalid console script: '{0}'")]
    InvalidConsoleScript(String),
    #[error(
        "The wheel is invalid: Script path must resolve to a file within the scripts directory: {0}"
    )]
    InvalidScriptPath(String),
    #[error(
        "The wheel is invalid: Wheel contains an invalid entry \
         (directory) in the `scripts` directory: {}",
        .0.simplified_display()
    )]
    ScriptDirectory(PathBuf),
    #[error(
        "The wheel is invalid: Wheel contains an invalid entry \
         (broken symlink) in the `scripts` directory: {}",
        .0.simplified_display()
    )]
    BrokenScriptSymlink(PathBuf),
    #[error(
        "The wheel is invalid: Wheel contains an invalid entry \
         (directory symlink) in the `scripts` directory: {} ({})",
        path.simplified_display(),
        target.simplified_display()
    )]
    ScriptDirectorySymlink { path: PathBuf, target: PathBuf },
    // This shouldn't be possible anymore, we keep it for better error reporting.
    #[error(
        "`RECORD` file doesn't match wheel contents, could not find entry for `{}` (`{}`)",
        relative.simplified_display(),
        absolute.simplified_display()
    )]
    RecordFile {
        relative: PathBuf,
        absolute: PathBuf,
    },
    #[error("Non-UTF8 path in {0}: {1:?}")]
    NonUtf8WheelPath(String, PathBuf),
    #[error("Cannot uninstall package; `RECORD` file not found at: {}", _0.user_display())]
    MissingRecord(PathBuf),
    #[error("Cannot uninstall package; `top_level.txt` file not found at: {}", _0.user_display())]
    MissingTopLevel(PathBuf),
    #[error("Invalid package version")]
    InvalidVersion(#[from] uv_pep440::VersionParseError),
    #[error("Wheel package name does not match filename ({0} != {1}), which indicates a malformed wheel. If this is intentional, set `{env_var}`.", env_var = "UV_SKIP_WHEEL_FILENAME_CHECK=1".green())]
    MismatchedName(PackageName, PackageName),
    #[error("Wheel version does not match filename ({0} != {1}), which indicates a malformed wheel. If this is intentional, set `{env_var}`.", env_var = "UV_SKIP_WHEEL_FILENAME_CHECK=1".green())]
    MismatchedVersion(Version, Version),
    #[error("Invalid egg-link")]
    InvalidEggLink(PathBuf),
    #[error("Scripts must not use the reserved name `{reserved}`, got: `{declared}`")]
    ReservedScriptName { reserved: String, declared: String },
}
