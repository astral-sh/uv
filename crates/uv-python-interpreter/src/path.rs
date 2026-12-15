use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

use same_file::is_same_file;

use crate::InterpreterError;

/// A path to a Python environment directory or interpreter executable that Python and the
/// filesystem resolve consistently.
#[derive(Debug, Clone)]
pub struct PythonEnvironmentPath(PathBuf);

impl PythonEnvironmentPath {
    /// Prefer an existing virtual environment. For a new environment, follow symlinks before
    /// resolving `..` so the destination agrees with other filesystem operations.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, InterpreterError> {
        Self::with_env_var(path.into(), None)
    }

    /// Include the environment variable that selected this path in any disambiguation hint.
    pub fn with_env_var(
        path: PathBuf,
        variable: Option<&'static str>,
    ) -> Result<Self, InterpreterError> {
        if !cfg!(unix) {
            return Ok(Self(path));
        }

        // CPython collapses `..` before looking for `pyvenv.cfg`, while Unix follows symlinks first.
        // Compare only through the last `..` so the environment need not exist and we never follow
        // the final `bin/python` symlink to the base interpreter.
        let Some(prefix) = path.ancestors().find(|prefix| prefix.ends_with("..")) else {
            return Ok(Self(path));
        };
        let mut resolved = PathBuf::new();
        let mut normalized = PathBuf::new();
        for component in std::path::absolute(prefix)?.components() {
            if component == Component::ParentDir {
                // A directory before `..` may itself need to be created. Only a symlink can
                // change which directory we reach when we go up a level.
                if resolved.is_symlink() {
                    resolved = fs_err::canonicalize(&resolved)?;
                }
                resolved.pop();
                normalized.pop();
            } else {
                resolved.push(component);
                normalized.push(component);
            }
        }
        if uv_fs::is_same_file_allow_missing(&resolved, &normalized) == Some(true) {
            return Ok(Self(path));
        }

        let suffix = path.strip_prefix(prefix).expect("ancestor is a prefix");
        let resolved = resolved.join(suffix);
        let normalized = normalized.join(suffix);

        // Compare environment directories, since two distinct environments can link their
        // `bin/python` executables to the same base interpreter.
        match (virtualenv_root(&resolved), virtualenv_root(&normalized)) {
            (Some(left), Some(right)) if !is_same_file(left, right)? => {
                Err(InterpreterError::AmbiguousPath {
                    path,
                    resolved,
                    normalized,
                    variable,
                })
            }
            (None, Some(_)) => Ok(Self(normalized)),
            (Some(_), _) | (None, None) => Ok(Self(resolved)),
        }
    }
}

/// Locate `pyvenv.cfg` for an environment directory or its interpreter without running Python.
fn virtualenv_root(path: &Path) -> Option<&Path> {
    let root = if path.is_file() {
        path.parent()?.parent()?
    } else {
        path
    };
    uv_fs::is_virtualenv_base(root).then_some(root)
}

impl AsRef<Path> for PythonEnvironmentPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Deref for PythonEnvironmentPath {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
