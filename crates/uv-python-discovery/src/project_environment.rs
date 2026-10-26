use std::borrow::Cow;
use std::fmt::Arguments;
use std::path::{Path, PathBuf};

use uv_cache::{Cache, CacheBucket, CacheEntry};
use uv_cache_key::{cache_digest, cache_name};
use uv_python_interpreter::Interpreter;
use uv_python_managed::{PythonMinorVersionLink, UpgradePolicy};
use uv_python_types::LenientImplementationName;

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
