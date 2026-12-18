use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

use same_file::is_same_file;

use crate::InterpreterError;

/// A path to an environment directory or interpreter executable that selects the same
/// environment for uv and Python.
///
/// On Unix, suppose `link` is a symlink to `other/child`. The filesystem follows `link`
/// before resolving `..`, so `link/../env` refers to `other/env`. When invoked as
/// `link/../env/bin/python`, CPython collapses `link/..` first and looks for
/// `env/pyvenv.cfg`. As a result, `uv sync` could create `other/env` and later install
/// packages into `env` based on the interpreter's `sys.prefix`.
///
/// Environment creation and interpreter queries require this type so uv selects the
/// same environment for both operations. If uv creates `other/env`, it invokes the interpreter
/// using the resolved path `other/env/bin/python`. With no `..` left to collapse, CPython
/// finds the environment's configuration at `other/env/pyvenv.cfg`.
#[derive(Debug, Clone)]
pub struct PythonEnvironmentPath(PathBuf);

impl PythonEnvironmentPath {
    /// Resolve `path` to an environment directory or interpreter executable.
    ///
    /// Return `path` unchanged on non-Unix platforms or when the filesystem and CPython
    /// agree through the last `..`. Otherwise, compute both paths without `..` and look
    /// for `pyvenv.cfg` at each environment root without running Python.
    ///
    /// If only one virtual environment exists, return the path to it. If neither exists
    /// or both paths refer to the same environment, return the filesystem path. If the
    /// paths identify distinct environments, return [`InterpreterError::ConflictingEnvironments`].
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, InterpreterError> {
        Self::with_env_var(path.into(), None)
    }

    /// Resolve `path` as in [`Self::new`], optionally naming the variable that supplied it.
    ///
    /// If the paths identify distinct environments, the hint suggests setting `variable`
    /// to an explicit path or replacing `path` directly if `variable` is `None`.
    pub fn with_env_var(
        path: PathBuf,
        variable: Option<&'static str>,
    ) -> Result<Self, InterpreterError> {
        Self::select(path, variable, |path| {
            Ok(virtualenv_root(path).map(Path::to_path_buf))
        })
    }

    /// Compare project environments through their redirects, retaining the selected path
    /// so the caller can distinguish a cache reference from its target.
    pub fn for_project(
        path: PathBuf,
        variable: Option<&'static str>,
    ) -> Result<Self, InterpreterError> {
        Self::select(path, variable, |path| {
            if path.is_file() {
                let target = Self::new(uv_fs::read_venv_redirect(path)?)?;
                Ok(uv_fs::is_virtualenv_base(&target).then_some(target.0))
            } else {
                Ok(uv_fs::is_virtualenv_base(path).then(|| path.to_path_buf()))
            }
        })
    }

    fn select(
        path: PathBuf,
        variable: Option<&'static str>,
        root: impl Fn(&Path) -> Result<Option<PathBuf>, InterpreterError>,
    ) -> Result<Self, InterpreterError> {
        let Some((resolved, normalized)) = Self::divergent_paths(&path)? else {
            return Ok(Self(path));
        };

        // Compare environment directories, since two distinct environments can link their
        // `bin/python` executables to the same base interpreter.
        match (root(&resolved)?, root(&normalized)?) {
            (Some(left), Some(right)) if !is_same_file(&left, &right)? => {
                Err(InterpreterError::ConflictingEnvironments {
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

    /// Resolve a path within a uv-managed store. A virtual environment outside the store
    /// must never take precedence over the path used for locking and removal.
    pub fn from_filesystem(path: impl Into<PathBuf>) -> Result<Self, InterpreterError> {
        let path = path.into();
        match Self::divergent_paths(&path)? {
            Some((resolved, _)) => Ok(Self(resolved)),
            None => Ok(Self(path)),
        }
    }

    /// Return the filesystem and CPython paths if they disagree through the last `..`.
    fn divergent_paths(path: &Path) -> std::io::Result<Option<(PathBuf, PathBuf)>> {
        if !cfg!(unix) {
            return Ok(None);
        }

        // CPython collapses `..` before looking for `pyvenv.cfg`, while Unix follows symlinks first.
        // Compare only through the last `..` so the environment need not exist and we never follow
        // the final `bin/python` symlink to the base interpreter.
        let Some(prefix) = path.ancestors().find(|prefix| prefix.ends_with("..")) else {
            return Ok(None);
        };
        let mut resolved = PathBuf::new();
        let mut normalized = PathBuf::new();
        for component in std::path::absolute(prefix)?.components() {
            if component == Component::ParentDir {
                // Check the traversal before removing the component. A missing directory can
                // be created, but `file/..` must fail even when `file` is a symlink.
                if let Err(err) = fs_err::metadata(resolved.join(".."))
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(err);
                }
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
            return Ok(None);
        }

        let suffix = path.strip_prefix(prefix).expect("ancestor is a prefix");
        let resolved = resolved.join(suffix);
        let normalized = normalized.join(suffix);
        Ok(Some((resolved, normalized)))
    }
}

/// Return the virtual environment root if it contains `pyvenv.cfg`.
///
/// For an executable such as `env/bin/python`, check its grandparent `env`. Following
/// the executable symlink to the base interpreter would lose the environment's location.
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
