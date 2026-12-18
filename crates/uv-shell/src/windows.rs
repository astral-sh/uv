//! Windows-specific utilities for manipulating the environment.
//!
//! Based on rustup's Windows implementation: <https://github.com/rust-lang/rustup/commit/bce3ed67d219a2b754857f9e231287794d8c770d>

#![cfg(windows)]

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::path::Path;

use anyhow::Context;
use tracing::debug;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows::core::{HRESULT, w};
use windows_registry::{CURRENT_USER, HSTRING, Key, LOCAL_MACHINE};

use uv_static::EnvVars;

/// The registry key that stores the system-wide environment variables.
const SYSTEM_ENVIRONMENT_KEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

/// The scope of a `PATH` entry in the Windows registry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathScope {
    /// The per-user `PATH`, stored in `HKEY_CURRENT_USER\Environment`.
    User,
    /// The system-wide `PATH`, stored in
    /// `HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`.
    System,
}

impl fmt::Display for PathScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User => write!(f, "user"),
            Self::System => write!(f, "system"),
        }
    }
}

/// The result of adding a directory to `PATH` in the Windows registry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathUpdate {
    /// The directory was added to the user `PATH` in the registry.
    Updated,
    /// The directory is already in both the registry `PATH` and the `PATH` of this process.
    AlreadyInPath,
    /// The directory is configured in the registry `PATH`, but this process does not observe it
    /// because it inherited its environment before the registry was updated.
    RestartRequired(PathScope),
}

/// Add the given [`Path`] to the `PATH` environment variable in the Windows registry.
pub fn prepend_path(path: &Path) -> anyhow::Result<PathUpdate> {
    // Get the existing per-user `PATH` variable from the registry.
    let user_path = get_user_path_var()?;
    let session_path = std::env::var_os(EnvVars::PATH);

    if path_value_contains(&user_path.to_string_lossy(), path) {
        return Ok(configured_path_status(
            PathScope::User,
            path,
            session_path.as_deref(),
        ));
    }

    if let Some(system_path) = get_system_path_var()
        && path_value_contains(&system_path.to_string_lossy(), path)
    {
        return Ok(configured_path_status(
            PathScope::System,
            path,
            session_path.as_deref(),
        ));
    }

    // Add the new path to the existing `PATH` variable.
    let windows_path = prepend_to_path(&user_path, HSTRING::from(path));

    // Set the `PATH` variable in the registry.
    apply_windows_path_var(&windows_path)?;

    Ok(PathUpdate::Updated)
}

/// Determine whether a directory configured in the registry is visible to this process.
fn configured_path_status(
    scope: PathScope,
    path: &Path,
    session_path: Option<&OsStr>,
) -> PathUpdate {
    if session_path
        .is_some_and(|session_path| path_value_contains(&session_path.to_string_lossy(), path))
    {
        PathUpdate::AlreadyInPath
    } else {
        PathUpdate::RestartRequired(scope)
    }
}

/// Set the windows `PATH` variable in the registry.
fn apply_windows_path_var(path: &HSTRING) -> anyhow::Result<()> {
    let environment = CURRENT_USER.create("Environment")?;

    if path.is_empty() {
        environment.remove_value(EnvVars::PATH)?;
    } else {
        environment.set_expand_hstring(EnvVars::PATH, path)?;
    }

    // Notify WM_SETTINGCHANGE listeners
    broadcast_environment_changes();

    Ok(())
}

/// Broadcast `WM_SETTINGCHANGE` to notify listeners about environment changes.
///
/// SAFETY: `SendMessageTimeoutW` is safe to call with these set of parameters.
/// When modifying environment variables we need to broadcast a `WM_SETTINGCHANGE`
/// message with lparam set to the string "Environment" to allow processes such
/// as conhost.exe to pick up the changes made on new sessions.
///
/// See <https://learn.microsoft.com/en-us/windows/win32/procthread/environment-variables>
#[allow(unsafe_code)]
fn broadcast_environment_changes() {
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(w!("Environment").as_ptr() as isize), // null terminated
            SMTO_ABORTIFHUNG,
            5000,
            None,
        );
    }
}

/// Retrieve the per-user `PATH` variable from the registry.
fn get_user_path_var() -> anyhow::Result<HSTRING> {
    let environment = CURRENT_USER
        .open("Environment")
        .context("Failed to open `HKEY_CURRENT_USER\\Environment` key")?;
    get_registry_path(&environment, "HKEY_CURRENT_USER\\Environment\\PATH")
}

/// Retrieve the system-wide `PATH` variable from the registry, if it is readable.
fn get_system_path_var() -> Option<HSTRING> {
    let environment = LOCAL_MACHINE
        .open(SYSTEM_ENVIRONMENT_KEY)
        .inspect_err(|err| debug!("Failed to open the system `Environment` key: {err}"))
        .ok()?;
    get_registry_path(
        &environment,
        "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment\\PATH",
    )
    .inspect_err(|err| debug!("Failed to read the system `PATH`: {err}"))
    .ok()
}

/// Retrieve the `PATH` variable from the given registry key.
///
/// Returns an empty string if the `PATH` variable is missing.
fn get_registry_path(environment: &Key, label: &str) -> anyhow::Result<HSTRING> {
    match environment.get_hstring(EnvVars::PATH) {
        Ok(path) => Ok(path),
        Err(err) if err.code() == HRESULT::from(ERROR_FILE_NOT_FOUND) => Ok(HSTRING::new()),
        Err(err) if err.code() == HRESULT::from(ERROR_INVALID_DATA) => {
            anyhow::bail!("`{label}` is not a string")
        }
        Err(err) => Err(err.into()),
    }
}

/// Prepend a path to the existing `PATH` variable in the Windows registry.
fn prepend_to_path(existing_path: &HSTRING, path: HSTRING) -> HSTRING {
    if existing_path.is_empty() {
        path
    } else {
        let mut new_path = path.to_os_string();
        new_path.push(";");
        new_path.push(existing_path.to_os_string());
        HSTRING::from(new_path)
    }
}

/// Returns `true` if `path` is an entry in the semicolon-separated `PATH` value `value`.
///
/// Entries may be quoted and can reference environment variables (e.g., `%USERPROFILE%`);
/// comparison is case-insensitive and ignores trailing separators.
fn path_value_contains(value: &str, path: &Path) -> bool {
    let path = normalize_path(&path.to_string_lossy());
    value
        .split(';')
        .any(|entry| normalize_path(&expand_env_vars(entry)) == path)
}

/// Normalize a Windows path so that equivalent `PATH` entries compare equal.
fn normalize_path(path: &str) -> String {
    path.trim_matches(|c: char| c.is_whitespace() || c == '"')
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// Expand `%VAR%` references in a Windows environment value using this process's environment.
///
/// References that name unset variables are preserved as-is, matching the behavior of
/// `ExpandEnvironmentStrings`.
fn expand_env_vars(value: &str) -> Cow<'_, str> {
    let mut expanded = String::new();
    let mut rest = value;
    let mut changed = false;
    while let Some((prefix, after_start)) = rest.split_once('%') {
        let Some((name, after_end)) = after_start.split_once('%') else {
            break;
        };
        expanded.push_str(prefix);
        if let Ok(replacement) = std::env::var(name) {
            expanded.push_str(&replacement);
            changed = true;
        } else {
            expanded.push('%');
            expanded.push_str(name);
            expanded.push('%');
        }
        rest = after_end;
    }
    if !changed {
        return Cow::Borrowed(value);
    }
    expanded.push_str(rest);
    Cow::Owned(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_value_contains_normalizes_entries() {
        assert!(path_value_contains(
            r"c:\users\konsti\.local\bin\",
            Path::new(r"C:\Users\Konsti\.local\bin"),
        ));
        assert!(path_value_contains(
            r"C:\Users\Konsti\.local\bin",
            Path::new(r"c:\users\konsti\.local\bin\"),
        ));
        // Windows accepts either separator in `PATH` entries.
        assert!(path_value_contains(
            r"C:/Users/Konsti/.local/bin",
            Path::new(r"C:\Users\Konsti\.local\bin"),
        ));
    }

    #[test]
    fn path_value_contains_ignores_substring_matches() {
        assert!(!path_value_contains(
            r"C:\Users\Konsti\.local\bin2",
            Path::new(r"C:\Users\Konsti\.local\bin"),
        ));
    }

    #[test]
    fn path_value_contains_splits_quoted_entries() {
        assert!(path_value_contains(
            r#"C:\Windows;"C:\Program Files\uv\bin";C:\Users\Konsti\.local\bin"#,
            Path::new(r"C:\Program Files\uv\bin"),
        ));
    }

    #[test]
    fn path_value_contains_expands_environment_variables() {
        temp_env::with_var("UV_SHELL_TEST_PROFILE", Some(r"C:\Users\Konsti"), || {
            assert!(path_value_contains(
                r"%UV_SHELL_TEST_PROFILE%\.local\bin",
                Path::new(r"C:\Users\Konsti\.local\bin"),
            ));
        });
    }

    #[test]
    fn configured_path_requires_restart_when_session_is_stale() {
        let path = Path::new(r"C:\Users\Konsti\.local\bin");
        let session_path = OsStr::new(r"C:\Windows;C:\Windows\System32");

        assert_eq!(
            configured_path_status(PathScope::User, path, Some(session_path)),
            PathUpdate::RestartRequired(PathScope::User),
        );
        assert_eq!(
            configured_path_status(PathScope::System, path, Some(session_path)),
            PathUpdate::RestartRequired(PathScope::System),
        );
        assert_eq!(
            configured_path_status(PathScope::User, path, None),
            PathUpdate::RestartRequired(PathScope::User),
        );
        assert_eq!(
            configured_path_status(
                PathScope::System,
                path,
                Some(OsStr::new(r"C:\Windows;c:\users\konsti\.local\bin\;")),
            ),
            PathUpdate::AlreadyInPath,
        );
    }

    #[test]
    fn expand_env_vars_preserves_unset_variables() {
        temp_env::with_var("UV_SHELL_TEST_UNSET", None::<&str>, || {
            assert_eq!(
                expand_env_vars(r"%UV_SHELL_TEST_UNSET%\.local\bin"),
                r"%UV_SHELL_TEST_UNSET%\.local\bin"
            );
        });
    }
}
