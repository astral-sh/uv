use std::borrow::Cow;
use std::fmt::Arguments;
use std::io;
use std::path::{Path, PathBuf};

use uv_cache::{Cache, CacheBucket, CacheEntry};
use uv_cache_key::{cache_digest, cache_name};
use uv_preview::PreviewFeature;
use uv_python_interpreter::{Interpreter, PythonEnvironment, virtualenv_python_executable};
use uv_python_managed::{PythonMinorVersionLink, UpgradePolicy};
use uv_python_types::LenientImplementationName;
use uv_warnings::warn_user_once;
use uv_workspace::ProjectEnvironmentSelection;

use crate::Error;

/// Return whether to use centralized project environments for this invocation.
pub fn centralized_environments_enabled(
    selection: &ProjectEnvironmentSelection,
    cache: &Cache,
) -> bool {
    if !selection.is_default() || !cache.centralized_project_envs() {
        return false;
    }
    if cache.is_temporary() {
        warn_user_once!(
            "The `centralized-project-envs` setting has no effect when `--no-cache` is enabled"
        );
        return false;
    }
    if !uv_preview::is_enabled(PreviewFeature::CentralizedProjectEnvs) {
        warn_user_once!(
            "The `centralized-project-envs` setting is experimental and may change without warning. Pass `--preview-features centralized-project-envs` to disable this warning."
        );
    }
    true
}

/// The cache entries for a project's centralized environments.
pub struct ProjectEnvironmentCache<'a> {
    cache: &'a Cache,
    workspace_path: PathBuf,
    name: Option<String>,
}

impl<'a> ProjectEnvironmentCache<'a> {
    /// Identify the cached environments for a project root.
    pub fn new(install_path: &Path, project_name: Option<&str>, cache: &'a Cache) -> Self {
        let workspace_path =
            fs_err::canonicalize(install_path).unwrap_or_else(|_| install_path.to_path_buf());
        let name = project_name
            .and_then(|name| cache_name(name, Some(100)))
            .or_else(|| {
                workspace_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| cache_name(name, Some(100)))
            })
            .map(Cow::into_owned);
        Self {
            cache,
            workspace_path,
            name,
        }
    }

    /// The interpreter-independent reference to the selected project environment.
    pub fn current(&self) -> CacheEntry {
        // A path can first name a script and later a workspace; keep this key distinct from the
        // script's path-only cache key.
        let digest = cache_digest(&("current", &self.workspace_path));
        self.entry(format_args!("current-{digest}"))
    }

    /// Update the cache entry to reference the selected project environment.
    ///
    /// The environment root must be a sibling of the cache entry returned by [`Self::current`].
    ///
    /// On Unix, the reference is a relative symlink. On Windows, it is a file containing the
    /// sibling's name so updating the reference does not require a junction or symlink privileges.
    pub fn set_current(&self, environment: &PythonEnvironment) -> Result<(), Error> {
        let current = self.current();
        let name = environment.root().file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Missing project environment directory name",
            )
        })?;
        if Self::read_current(&current).is_ok_and(|existing| existing.as_os_str() == name) {
            return Ok(());
        }

        if cfg!(unix) {
            uv_fs::replace_symlink(name, current.path())
        } else {
            let name = name.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Cache entry name is not UTF-8")
            })?;
            uv_fs::write_atomic_sync(current.path(), name)
        }
        .map_err(|err| Error::RecordProjectEnvironment(current.into_path_buf(), err))
    }

    /// Resolve the selected environment, ignoring missing or invalid cache entries.
    pub fn resolve_current(&self) -> Option<PathBuf> {
        let current = self.current();
        let target = current.dir().join(Self::read_current(&current).ok()?);
        (uv_fs::is_virtualenv_base(&target) && virtualenv_python_executable(&target).is_file())
            .then_some(target)
    }

    fn read_current(current: &CacheEntry) -> io::Result<PathBuf> {
        if cfg!(unix) {
            fs_err::read_link(current.path())
        } else {
            fs_err::read_to_string(current.path()).map(PathBuf::from)
        }
    }

    /// The environment for the given interpreter.
    pub fn for_interpreter(
        &self,
        interpreter: &Interpreter,
        upgrade_policy: UpgradePolicy,
    ) -> CacheEntry {
        let interpreter_key = interpreter.key();
        // Use the workspace path to isolate projects and the interpreter key to maximize
        // intra-project environment re-use while avoiding clashes with incompatible environments.
        // Ignoring the patch version allows upgradeable managed environments to be re-used after
        // an upgrade.
        let (digest, python_version) = if let Some(link) =
            PythonMinorVersionLink::from_interpreter(interpreter, upgrade_policy)
        {
            (
                cache_digest(&(&self.workspace_path, link.key())),
                interpreter.python_minor_version(),
            )
        } else {
            (
                cache_digest(&(&self.workspace_path, &interpreter_key)),
                interpreter.python_version().clone(),
            )
        };
        let implementation = interpreter_key.implementation();
        let implementation = match implementation.as_ref() {
            LenientImplementationName::Known(implementation) => implementation
                .short_name()
                .unwrap_or_else(|| implementation.long_name()),
            LenientImplementationName::Unknown(implementation) => implementation,
        };
        self.entry(format_args!("{implementation}{python_version}-{digest}"))
    }

    fn entry(&self, suffix: Arguments<'_>) -> CacheEntry {
        // A virtual workspace can be nameless if its directory has no cache-safe characters.
        let name = self
            .name
            .as_ref()
            .map_or_else(|| suffix.to_string(), |name| format!("{name}-{suffix}"));
        CacheEntry::new(self.cache.bucket(CacheBucket::Environments), name)
    }
}
