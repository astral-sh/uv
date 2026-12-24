//! Discover and select Python installations for projects, scripts, and commands.
use std::path::PathBuf;

use thiserror::Error;
use uv_command_support::UvError;
use uv_fs::Simplified;
use uv_python_interpreter::PythonEnvironmentError;
use uv_python_types::PythonRequest;

#[cfg(test)]
use uv_static::EnvVars;

#[cfg(test)]
use crate::discovery::find_python_installations;
pub use discovery::{Error as DiscoveryError, PythonNotFound, find_all_python_installations};
pub use installation::{PythonInstallation, find_environment};
pub use version_files::{
    ConfigDiscovery, DiscoveryOptions as VersionFileDiscoveryOptions,
    FilePreference as VersionFilePreference, PYTHON_VERSION_FILENAME, PYTHON_VERSIONS_FILENAME,
    PythonVersionFile,
};

mod discovery;
mod installation;
#[cfg(windows)]
mod microsoft_store;
#[cfg(all(test, windows))]
mod mock_python;
mod project;
mod project_environment;
mod reporter;
mod script;
mod selection_error;
mod version_files;
mod virtualenv_discovery;
#[cfg(windows)]
mod windows_registry;

pub use project::{
    CompatibleProjectPython, ProjectPythonRequest, ProjectPythonRequirement, PythonRequestSource,
    PythonRequirementConflicts, PythonRequirementSource, find_requires_python,
    format_requires_python_sources,
};
pub use project_environment::ProjectEnvironmentCache;
pub use reporter::{PythonDownloadReporter, report_interpreter};
pub use script::{
    EnvironmentIncompatibilityError, EnvironmentKind, ScriptInterpreter,
    check_environment_compatibility, init_script_python_requirement,
};
pub use selection_error::PythonSelectionError;
pub use virtualenv_discovery::ProjectEnvironmentDiscovery;

#[cfg(not(test))]
fn current_dir() -> Result<std::path::PathBuf, std::io::Error> {
    std::env::current_dir()
}

#[cfg(test)]
fn current_dir() -> Result<std::path::PathBuf, std::io::Error> {
    std::env::var_os(EnvVars::PWD)
        .map(std::path::PathBuf::from)
        .map(Ok)
        .unwrap_or(std::env::current_dir())
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    VirtualEnv(#[from] uv_python_interpreter::VirtualEnvError),

    #[error(transparent)]
    Query(#[from] uv_python_interpreter::InterpreterError),

    #[error(transparent)]
    Discovery(#[from] discovery::Error),

    #[error(transparent)]
    ManagedPython(#[from] uv_python_managed::Error),

    #[error(transparent)]
    Download(#[from] uv_python_managed::downloads::Error),

    #[error(transparent)]
    ClientBuild(#[from] uv_client::ClientBuildError),

    // TODO(zanieb) We might want to ensure this is always wrapped in another type
    #[error(transparent)]
    KeyError(#[from] uv_python_types::PythonInstallationKeyError),

    #[error("{}", .0)]
    MissingPython(PythonNotFound, Option<Box<MissingPythonHint>>),

    #[error(transparent)]
    MissingEnvironment(#[from] uv_python_interpreter::EnvironmentNotFound),

    #[error(transparent)]
    InvalidEnvironment(#[from] uv_python_interpreter::InvalidEnvironment),

    #[error("Failed to record the selected project environment at `{}`", _0.user_display())]
    RecordProjectEnvironment(PathBuf, #[source] std::io::Error),

    #[error(transparent)]
    RetryParsing(#[from] uv_client::RetryParsingError),
}

/// The reason a managed Python download could not be used.
#[derive(Debug)]
pub enum MissingPythonHint {
    /// uv's embedded download metadata may be stale.
    RequiresUpdate,
    /// Downloads are set to `manual`.
    DownloadsManual(PythonRequest),
    /// Downloads are set to `never`.
    DownloadsNever(PythonRequest),
    /// Python preference is set to `only-system`.
    PreferenceOnlySystem(PythonRequest),
    /// uv is in offline mode.
    Offline(PythonRequest),
}

impl MissingPythonHint {
    fn for_request(request: &PythonRequest) -> String {
        match request {
            PythonRequest::Default | PythonRequest::Any => String::new(),
            _ => format!(" for {request}"),
        }
    }
}

impl std::fmt::Display for MissingPythonHint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequiresUpdate => {
                write!(
                    f,
                    "uv embeds available Python downloads and may require an update to install new versions. Consider retrying on a newer version of uv."
                )
            }
            Self::DownloadsManual(request) => {
                write!(
                    f,
                    "A managed Python download is available{}, but Python downloads are set to 'manual', use `uv python install {}` to install the required version",
                    Self::for_request(request),
                    request.to_canonical_string(),
                )
            }
            Self::DownloadsNever(request) => {
                write!(
                    f,
                    "A managed Python download is available{}, but Python downloads are set to 'never'",
                    Self::for_request(request),
                )
            }
            Self::PreferenceOnlySystem(request) => {
                write!(
                    f,
                    "A managed Python download is available{}, but the Python preference is set to 'only system'",
                    Self::for_request(request),
                )
            }
            Self::Offline(request) => {
                write!(
                    f,
                    "A managed Python download is available{}, but uv is set to offline mode",
                    Self::for_request(request),
                )
            }
        }
    }
}

impl uv_errors::Hinted for Error {
    fn hints(&self) -> uv_errors::Hints<'_> {
        match self {
            Self::MissingPython(_, Some(hint)) => uv_errors::Hints::from(hint.to_string()),
            Self::Discovery(err) => err.hints(),
            Self::MissingEnvironment(error) => error.hints(),
            _ => uv_errors::Hints::none(),
        }
    }
}

impl From<Error> for UvError {
    fn from(error: Error) -> Self {
        if error.is_user_failure() {
            Self::user(error)
        } else {
            Self::unexpected(error.into())
        }
    }
}

impl Error {
    /// Return whether this is an expected user-facing failure.
    pub fn is_user_failure(&self) -> bool {
        match self {
            Self::ClientBuild(error) => error.is_user_failure(),
            Self::Download(uv_python_managed::downloads::Error::ClientBuild(error)) => {
                error.is_user_failure()
            }
            Self::Io(_)
            | Self::VirtualEnv(_)
            | Self::Query(_)
            | Self::Discovery(_)
            | Self::ManagedPython(_)
            | Self::Download(_)
            | Self::KeyError(_)
            | Self::MissingPython(..)
            | Self::MissingEnvironment(_)
            | Self::InvalidEnvironment(_)
            | Self::RecordProjectEnvironment(..)
            | Self::RetryParsing(_) => false,
        }
    }

    fn with_hint(self, hint: MissingPythonHint) -> Self {
        match self {
            Self::MissingPython(err, _) => Self::MissingPython(err, Some(Box::new(hint))),
            _ => self,
        }
    }
}

impl From<PythonNotFound> for Error {
    fn from(err: PythonNotFound) -> Self {
        Self::MissingPython(err, None)
    }
}

impl From<uv_python_types::PythonDownloadRequestError> for Error {
    fn from(error: uv_python_types::PythonDownloadRequestError) -> Self {
        Self::Download(error.into())
    }
}

impl From<PythonEnvironmentError> for Error {
    fn from(error: PythonEnvironmentError) -> Self {
        match error {
            PythonEnvironmentError::Io(error) => Self::Io(error),
            PythonEnvironmentError::Query(error) => Self::Query(error),
            PythonEnvironmentError::VirtualEnv(error) => Self::VirtualEnv(error),
            PythonEnvironmentError::MissingEnvironment(error) => Self::MissingEnvironment(error),
            PythonEnvironmentError::InvalidEnvironment(error) => Self::InvalidEnvironment(error),
        }
    }
}

#[cfg(test)]
mod tests {
    fn parse_request(value: &str) -> PythonRequest {
        PythonRequest::parse_with_working_directory(
            value,
            &crate::current_dir().expect("The test working directory must be available"),
        )
    }

    /// The path to the file the mock interpreter at `path` reads its response from.
    ///
    /// On Unix, the mock is a shell script which contains the response. On Windows, the mock is a
    /// real executable which reads the response from a sidecar file next to it.
    fn mock_response_path(path: &Path) -> PathBuf {
        if cfg!(windows) {
            let mut response = path.as_os_str().to_os_string();
            response.push(".json");
            PathBuf::from(response)
        } else {
            path.to_path_buf()
        }
    }

    /// The path to the mock interpreter executable, ensuring it has the executable suffix.
    ///
    /// Callers may provide paths without a suffix (e.g. `bin/python3.12`), which are not valid
    /// executables on Windows.
    fn mock_executable_path(path: &Path) -> PathBuf {
        if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case(env::consts::EXE_EXTENSION))
        {
            path.to_path_buf()
        } else {
            let mut executable = path.as_os_str().to_os_string();
            executable.push(env::consts::EXE_SUFFIX);
            PathBuf::from(executable)
        }
    }

    use std::assert_matches;
    use std::{
        env,
        ffi::{OsStr, OsString},
        path::{Path, PathBuf},
        str::FromStr,
    };
    #[cfg(unix)]
    use std::{fs::Permissions, io, os::unix::fs::PermissionsExt};

    use anyhow::Result;
    use assert_fs::{TempDir, fixture::ChildPath, prelude::*};
    #[cfg(unix)]
    use indoc::formatdoc;
    use indoc::indoc;
    use temp_env::with_vars;
    use test_log::test;
    use uv_client::BaseClientBuilder;
    use uv_preview::PreviewFeature;
    use uv_state::{StateBucket, StateStore};
    use uv_static::EnvVars;

    use uv_cache::Cache;

    use crate::PythonNotFound;
    use crate::discovery;
    use crate::discovery::find_best_python_installation;
    use crate::discovery::find_python_installation;
    use crate::find_all_python_installations;
    use crate::find_python_installations;
    use crate::installation::PythonInstallation;
    use uv_python_interpreter::virtualenv_python_executable;
    use uv_python_managed::ManagedPythonInstallations;
    use uv_python_types::{
        EnvironmentPreference, ImplementationName, PythonArchitecture, PythonDownloadMirrors,
        PythonDownloads, PythonPreference, PythonRequest, PythonSource, PythonVersion,
    };

    struct TestContext {
        tempdir: TempDir,
        cache: Cache,
        installations: ManagedPythonInstallations,
        search_path: Option<Vec<PathBuf>>,
        workdir: ChildPath,
    }

    impl TestContext {
        fn new() -> Result<Self> {
            let tempdir = TempDir::new()?;
            let workdir = tempdir.child("workdir");
            workdir.create_dir_all()?;

            Ok(Self {
                tempdir,
                cache: Cache::temp()?,
                installations: ManagedPythonInstallations::from_settings(Some(
                    StateStore::temp()?.bucket(StateBucket::ManagedPython),
                ))?,
                search_path: None,
                workdir,
            })
        }

        /// Clear the search path.
        fn reset_search_path(&mut self) {
            self.search_path = None;
        }

        /// Add a directory to the search path.
        fn add_to_search_path(&mut self, path: PathBuf) {
            match self.search_path.as_mut() {
                Some(paths) => paths.push(path),
                None => self.search_path = Some(vec![path]),
            }
        }

        /// Create a new directory and add it to the search path.
        fn new_search_path_directory(&mut self, name: impl AsRef<Path>) -> Result<ChildPath> {
            let child = self.tempdir.child(name);
            child.create_dir_all()?;
            self.add_to_search_path(child.to_path_buf());
            Ok(child)
        }

        fn run<F, R>(&self, closure: F) -> R
        where
            F: FnOnce() -> R,
        {
            self.run_with_vars(&[], closure)
        }

        fn run_with_vars<F, R>(&self, vars: &[(&str, Option<&OsStr>)], closure: F) -> R
        where
            F: FnOnce() -> R,
        {
            let path = self
                .search_path
                .as_ref()
                .map(|paths| env::join_paths(paths).unwrap());

            let mut run_vars: Vec<(&str, Option<&OsStr>)> = EnvVars::all_names()
                .iter()
                .copied()
                .map(|name| (name, None))
                .collect();
            run_vars.extend([
                // Keep discovery hermetic by disabling registry-based sources unless a test opts in.
                (EnvVars::UV_PYTHON_NO_REGISTRY, Some(OsStr::new("1"))),
                (EnvVars::PATH, path.as_deref()),
                // Use the temporary python directory
                (
                    EnvVars::UV_PYTHON_INSTALL_DIR,
                    Some(self.installations.root().as_os_str()),
                ),
                // Set a working directory
                (EnvVars::PWD, Some(self.workdir.path().as_os_str())),
            ]);
            run_vars.extend(vars.iter().copied());
            with_vars(&run_vars, closure)
        }

        fn run_with_vars_and_preview<F, R>(
            &self,
            vars: &[(&str, Option<&OsStr>)],
            preview_features: &[PreviewFeature],
            closure: F,
        ) -> R
        where
            F: FnOnce() -> R,
        {
            let _preview = uv_preview::test::with_features(preview_features);
            self.run_with_vars(vars, closure)
        }

        /// Create a fake Python interpreter executable which returns fixed metadata mocking our interpreter
        /// query script output.
        fn create_mock_interpreter(
            path: &Path,
            version: &PythonVersion,
            implementation: ImplementationName,
            system: bool,
            free_threaded: bool,
        ) -> Result<PathBuf> {
            let json = indoc! {r##"
                {
                    "result": "success",
                    "file_inputs": [],
                    "os": {
                        "name": "manylinux",
                        "major": 2,
                        "minor": 38
                    },
                    "arch": "x86_64",
                    "cpu_info": {"unavailable": "Mock interpreter has no CPU data"},
                    "manylinux_compatible": true,
                    "standalone": true,
                    "markers": {
                        "implementation_name": "{IMPLEMENTATION}",
                        "implementation_version": "{FULL_VERSION}",
                        "os_name": "posix",
                        "platform_machine": "x86_64",
                        "platform_python_implementation": "{IMPLEMENTATION}",
                        "platform_release": "6.5.0-13-generic",
                        "platform_system": "Linux",
                        "platform_version": "#13-Ubuntu SMP PREEMPT_DYNAMIC Fri Nov  3 12:16:05 UTC 2023",
                        "python_full_version": "{FULL_VERSION}",
                        "python_version": "{VERSION}",
                        "sys_platform": "linux"
                    },
                    "sys_base_exec_prefix": "/home/ferris/.pyenv/versions/{FULL_VERSION}",
                    "sys_base_prefix": "/home/ferris/.pyenv/versions/{FULL_VERSION}",
                    "sys_prefix": "{PREFIX}",
                    "sys_executable": "{PATH}",
                    "sys_path": [
                        "/home/ferris/.pyenv/versions/{FULL_VERSION}/lib/python{VERSION}/lib/python{VERSION}",
                        "/home/ferris/.pyenv/versions/{FULL_VERSION}/lib/python{VERSION}/site-packages"
                    ],
                    "site_packages": [
                        "/home/ferris/.pyenv/versions/{FULL_VERSION}/lib/python{VERSION}/site-packages"
                    ],
                    "stdlib": "/home/ferris/.pyenv/versions/{FULL_VERSION}/lib/python{VERSION}",
                    "extension_suffixes": [".cpython-{VERSION}-x86_64-linux-gnu.so", ".abi3.so", ".so"],
                    "scheme": {
                        "data": "/home/ferris/.pyenv/versions/{FULL_VERSION}",
                        "include": "/home/ferris/.pyenv/versions/{FULL_VERSION}/include",
                        "platlib": "/home/ferris/.pyenv/versions/{FULL_VERSION}/lib/python{VERSION}/site-packages",
                        "purelib": "/home/ferris/.pyenv/versions/{FULL_VERSION}/lib/python{VERSION}/site-packages",
                        "scripts": "/home/ferris/.pyenv/versions/{FULL_VERSION}/bin"
                    },
                    "virtualenv": {
                        "data": "",
                        "include": "include",
                        "platlib": "lib/python{VERSION}/site-packages",
                        "purelib": "lib/python{VERSION}/site-packages",
                        "scripts": "bin"
                    },
                    "pointer_size": "64",
                    "gil_disabled": {FREE_THREADED},
                    "debug_enabled": false
                }
            "##};

            let json = if system {
                json.replace("{PREFIX}", "/home/ferris/.pyenv/versions/{FULL_VERSION}")
            } else {
                json.replace("{PREFIX}", "/home/ferris/projects/uv/.venv")
            };

            // On Windows, the mock interpreter substitutes its own path for `{PATH}` at runtime, so
            // the response can be reused if the mock is copied to a different location.
            #[cfg(unix)]
            let json = json.replace(
                "{PATH}",
                path.to_str().expect("Path can be represented as string"),
            );

            let json = json
                .replace("{FULL_VERSION}", &version.to_string())
                .replace(
                    "{VERSION}",
                    &format!("{}.{}", version.major(), version.minor()),
                )
                .replace("{FREE_THREADED}", &free_threaded.to_string())
                .replace("{IMPLEMENTATION}", implementation.long_name());

            Self::write_mock_interpreter(path, &json, false)
        }

        fn create_mock_pyodide_interpreter(
            path: &Path,
            version: &PythonVersion,
        ) -> Result<PathBuf> {
            let json = indoc! {r##"
                {
                    "result": "success",
                    "file_inputs": [],
                    "os": {
                        "name": "pyodide",
                        "major": 2025,
                        "minor": 0
                    },
                    "arch": "wasm32",
                    "cpu_info": { "unsupported_architecture": "wasm32" },
                    "manylinux_compatible": false,
                    "standalone": false,
                    "markers": {
                        "implementation_name": "cpython",
                        "implementation_version": "{FULL_VERSION}",
                        "os_name": "posix",
                        "platform_machine": "wasm32",
                        "platform_python_implementation": "CPython",
                        "platform_release": "4.0.9",
                        "platform_system": "Emscripten",
                        "platform_version": "#1",
                        "python_full_version": "{FULL_VERSION}",
                        "python_version": "{VERSION}",
                        "sys_platform": "emscripten"
                    },
                    "sys_base_exec_prefix": "/",
                    "sys_base_prefix": "/",
                    "sys_prefix": "/",
                    "sys_executable": "{PATH}",
                    "sys_path": [
                        "",
                        "/lib/python313.zip",
                        "/lib/python{VERSION}",
                        "/lib/python{VERSION}/lib-dynload",
                        "/lib/python{VERSION}/site-packages"
                    ],
                    "site_packages": [
                        "/lib/python{VERSION}/site-packages"
                    ],
                    "stdlib": "//lib/python{VERSION}",
                    "extension_suffixes": [".cpython-{VERSION}-wasm32-emscripten.so", ".so"],
                    "scheme": {
                        "platlib": "//lib/python{VERSION}/site-packages",
                        "purelib": "//lib/python{VERSION}/site-packages",
                        "include": "//include/python{VERSION}",
                        "scripts": "//bin",
                        "data": "/"
                    },
                    "virtualenv": {
                        "purelib": "lib/python{VERSION}/site-packages",
                        "platlib": "lib/python{VERSION}/site-packages",
                        "include": "include/site/python{VERSION}",
                        "scripts": "bin",
                        "data": ""
                    },
                    "pointer_size": "32",
                    "gil_disabled": false,
                    "debug_enabled": false
                }
            "##};

            #[cfg(unix)]
            let json = json.replace(
                "{PATH}",
                path.to_str().expect("Path can be represented as string"),
            );

            let json = json
                .replace("{FULL_VERSION}", &version.to_string())
                .replace(
                    "{VERSION}",
                    &format!("{}.{}", version.major(), version.minor()),
                );

            Self::write_mock_interpreter(path, &json, false)
        }

        /// Write a mock interpreter executable which responds with the given output.
        ///
        /// On Unix, the mock is a shell script which echoes the output. On Windows, interpreters
        /// must be real executables, so we copy the mock executable built by [`mock_python`] and
        /// write the output to the sidecar file it reads.
        ///
        /// If `to_stderr` is set, the output is written to stderr instead of stdout.
        fn write_mock_interpreter(path: &Path, output: &str, to_stderr: bool) -> Result<PathBuf> {
            let path = mock_executable_path(path);
            fs_err::create_dir_all(
                path.parent()
                    .expect("A mock interpreter path should always have a parent"),
            )?;

            #[cfg(windows)]
            {
                fs_err::copy(crate::mock_python::executable(), &path)?;
                let output = if to_stderr {
                    // The mock interpreter writes responses with this prefix to stderr.
                    format!("stderr:{output}")
                } else {
                    output.to_string()
                };
                fs_err::write(mock_response_path(&path), output)?;
            }

            #[cfg(unix)]
            {
                let redirect = if to_stderr { " 1>&2" } else { "" };
                fs_err::write(
                    &path,
                    formatdoc! {r"
                    #!/bin/sh
                    echo '{output}'{redirect}
                    "},
                )?;
                fs_err::set_permissions(&path, Permissions::from_mode(0o770))?;
            }

            Ok(path)
        }

        /// Create a mock Python 2 interpreter executable which returns a fixed error message mocking
        /// invocation of Python 2 with the `-I` flag as done by our query script.
        fn create_mock_python2_interpreter(path: &Path) -> Result<PathBuf> {
            let output = indoc! { r"
                Unknown option: -I
                usage: /usr/bin/python [option] ... [-c cmd | -m mod | file | -] [arg] ...
                Try `python -h` for more information.
            "};

            Self::write_mock_interpreter(path, output, true)
        }

        /// Create child directories in a temporary directory.
        fn new_search_path_directories(
            &mut self,
            names: &[impl AsRef<Path>],
        ) -> Result<Vec<ChildPath>> {
            let paths = names
                .iter()
                .map(|name| self.new_search_path_directory(name))
                .collect::<Result<Vec<_>>>()?;
            Ok(paths)
        }

        /// Create fake Python interpreters the given Python versions.
        ///
        /// Adds them to the test context search path.
        fn add_python_to_workdir(&self, name: &str, version: &str) -> Result<()> {
            Self::create_mock_interpreter(
                self.workdir.child(name).as_ref(),
                &PythonVersion::from_str(version).expect("Test uses valid version"),
                ImplementationName::default(),
                true,
                false,
            )?;
            Ok(())
        }

        fn add_pyodide_version(&mut self, version: &'static str) -> Result<()> {
            let path = self.new_search_path_directory(format!("pyodide-{version}"))?;
            let python = format!("pyodide{}", env::consts::EXE_SUFFIX);
            Self::create_mock_pyodide_interpreter(
                &path.join(python),
                &PythonVersion::from_str(version).unwrap(),
            )?;
            Ok(())
        }

        /// Create fake Python interpreters the given Python versions.
        ///
        /// Adds them to the test context search path.
        fn add_python_versions(&mut self, versions: &[&'static str]) -> Result<()> {
            let interpreters: Vec<_> = versions
                .iter()
                .map(|version| (true, ImplementationName::default(), "python", *version))
                .collect();
            self.add_python_interpreters(interpreters.as_slice())
        }

        /// Create fake Python interpreters the given Python implementations and versions.
        ///
        /// Adds them to the test context search path.
        fn add_python_interpreters(
            &mut self,
            kinds: &[(bool, ImplementationName, &'static str, &'static str)],
        ) -> Result<()> {
            // Generate a "unique" folder name for each interpreter
            let names: Vec<OsString> = kinds
                .iter()
                .map(|(system, implementation, name, version)| {
                    OsString::from_str(&format!("{system}-{implementation}-{name}-{version}"))
                        .unwrap()
                })
                .collect();
            let paths = self.new_search_path_directories(names.as_slice())?;
            for (path, (system, implementation, executable, version)) in
                itertools::zip_eq(&paths, kinds)
            {
                let python = format!("{executable}{}", env::consts::EXE_SUFFIX);
                Self::create_mock_interpreter(
                    &path.join(python),
                    &PythonVersion::from_str(version).unwrap(),
                    *implementation,
                    *system,
                    false,
                )?;
            }
            Ok(())
        }

        /// Create a mock virtual environment at the given directory
        fn mock_venv(path: impl AsRef<Path>, version: &'static str) -> Result<()> {
            let executable = virtualenv_python_executable(path.as_ref());
            fs_err::create_dir_all(
                executable
                    .parent()
                    .expect("A Python executable path should always have a parent"),
            )?;
            Self::create_mock_interpreter(
                &executable,
                &PythonVersion::from_str(version)
                    .expect("A valid Python version is used for tests"),
                ImplementationName::default(),
                false,
                false,
            )?;
            ChildPath::new(path.as_ref().join("pyvenv.cfg")).touch()?;
            Ok(())
        }

        /// Create a mock conda prefix at the given directory.
        ///
        /// These are like virtual environments but they look like system interpreters because `prefix` and `base_prefix` are equal.
        fn mock_conda_prefix(path: impl AsRef<Path>, version: &'static str) -> Result<()> {
            let executable = virtualenv_python_executable(&path);
            fs_err::create_dir_all(
                executable
                    .parent()
                    .expect("A Python executable path should always have a parent"),
            )?;
            Self::create_mock_interpreter(
                &executable,
                &PythonVersion::from_str(version)
                    .expect("A valid Python version is used for tests"),
                ImplementationName::default(),
                true,
                false,
            )?;
            ChildPath::new(path.as_ref().join("pyvenv.cfg")).touch()?;
            Ok(())
        }
    }

    #[test]
    fn find_python_default_arch() -> Result<()> {
        let mut context = TestContext::new()?;
        let version = PythonVersion::from_str("3.14.1").expect("valid Python version");
        let x86_64 = context
            .new_search_path_directory("x86_64")?
            .join(format!("python3.14{}", env::consts::EXE_SUFFIX));
        let aarch64 = context
            .new_search_path_directory("aarch64")?
            .join(format!("python3.14{}", env::consts::EXE_SUFFIX));
        for executable in [&x86_64, &aarch64] {
            TestContext::create_mock_interpreter(
                executable,
                &version,
                ImplementationName::CPython,
                true,
                false,
            )?;
        }
        let response = mock_response_path(&aarch64);
        let json = fs_err::read_to_string(&response)?;
        fs_err::write(&response, json.replace("x86_64", "aarch64"))?;
        let arch = Some("aarch64".parse()?);

        let installation = context.run(|| {
            find_python_installation(
                &parse_request("3.14"),
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                arch,
                &context.cache,
            )
        })??;
        assert_eq!(installation.interpreter().sys_executable(), aarch64);

        // Relaxing the requested Python version still requires the selected architecture.
        for request in ["3.14.99", "3.99"] {
            let installation = context.run(|| {
                find_best_python_installation_no_download(
                    &parse_request(request),
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    arch,
                    &context.cache,
                )
            })?;
            assert_eq!(installation.interpreter().sys_executable(), aarch64);
        }

        let installations = context.run(|| {
            find_all_python_installations(
                &parse_request("3.14"),
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                arch,
                &context.cache,
            )
        })?;
        assert_eq!(
            installations
                .iter()
                .map(|installation| installation.interpreter().sys_executable())
                .collect::<Vec<_>>(),
            vec![aarch64.as_path()]
        );

        let installation = context.run(|| {
            find_python_installation(
                &parse_request("cpython-3.14-linux-x86_64-gnu"),
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                arch,
                &context.cache,
            )
        })??;
        assert_eq!(installation.interpreter().sys_executable(), x86_64);

        let installation = context.run(|| {
            find_python_installation(
                &PythonRequest::File(x86_64.clone()),
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                arch,
                &context.cache,
            )
        })??;
        assert_eq!(installation.interpreter().sys_executable(), x86_64);
        Ok(())
    }

    #[test]
    fn find_python_empty_path() -> Result<()> {
        let mut context = TestContext::new()?;

        context.search_path = Some(vec![]);
        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        });
        assert_matches!(
            result,
            Ok(Err(PythonNotFound { .. })),
            "With an empty path, no Python installation should be detected got {result:?}"
        );

        context.search_path = None;
        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        });
        assert_matches!(
            result,
            Ok(Err(PythonNotFound { .. })),
            "With an unset path, no Python installation should be detected got {result:?}"
        );

        Ok(())
    }

    // On Unix, an executable file without the executable bit is skipped. On Windows, there is no
    // equivalent: a file named `python.exe` that cannot be spawned is a critical error.
    #[cfg(unix)]
    #[test]
    fn find_python_unexecutable_file() -> Result<()> {
        let mut context = TestContext::new()?;
        context
            .new_search_path_directory("path")?
            .child(format!("python{}", env::consts::EXE_SUFFIX))
            .touch()?;

        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        });
        assert_matches!(
            result,
            Ok(Err(PythonNotFound { .. })),
            "With a non-executable Python, no Python installation should be detected; got {result:?}"
        );

        Ok(())
    }

    #[test]
    fn find_python_valid_executable() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.12.1"])?;

        let interpreter = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        })??;
        assert_matches!(
            interpreter,
            PythonInstallation {
                source: PythonSource::SearchPathFirst,
                interpreter: _
            },
            "We should find the valid executable; got {interpreter:?}"
        );

        Ok(())
    }

    #[test]
    fn find_or_download_skips_download_metadata_when_python_is_found() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.12.1"])?;
        // Pass a missing metadata file to assert that an already-installed Python can
        // be returned without reading the download list.
        let missing_downloads = context.tempdir.child("missing-downloads.json");

        let interpreter = context.run(|| {
            let client_builder = BaseClientBuilder::default();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to build runtime")
                .block_on(PythonInstallation::find_or_download(
                    None,
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    PythonDownloads::Never,
                    &client_builder,
                    &context.cache,
                    None,
                    PythonDownloadMirrors::default(),
                    missing_downloads.path().to_str(),
                ))
        })?;

        assert_matches!(
            interpreter,
            PythonInstallation {
                source: PythonSource::SearchPathFirst,
                interpreter: _
            },
            "We should find the local Python without reading download metadata; got {interpreter:?}"
        );
        assert_eq!(
            &interpreter.interpreter().python_full_version().to_string(),
            "3.12.1",
            "We should find the local interpreter"
        );

        Ok(())
    }

    #[test]
    fn find_python_valid_executable_after_invalid() -> Result<()> {
        let mut context = TestContext::new()?;
        let children = context.new_search_path_directories(&[
            "query-parse-error",
            "not-executable",
            "empty",
            "good",
        ])?;

        // An executable file with a bad response
        TestContext::write_mock_interpreter(
            &children[0].join(format!("python{}", env::consts::EXE_SUFFIX)),
            "foo",
            false,
        )?;

        // A non-executable file
        //
        // On Windows, a file that cannot be executed is a critical error instead of a candidate
        // that is skipped, so this case is only covered on Unix.
        #[cfg(unix)]
        ChildPath::new(children[1].join(format!("python{}", env::consts::EXE_SUFFIX))).touch()?;

        // An empty directory at `children[2]`

        // An good interpreter!
        let python_path = children[3].join(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &python_path,
            &PythonVersion::from_str("3.12.1").unwrap(),
            ImplementationName::default(),
            true,
            false,
        )?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        })??;
        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPath,
                interpreter: _
            },
            "We should skip the bad executables in favor of the good one; got {python:?}"
        );
        assert_eq!(python.interpreter().sys_executable(), python_path);

        Ok(())
    }

    #[test]
    fn find_python_installations_discovers_search_path_lazily() -> Result<()> {
        let context = TestContext::new()?;
        let first_directory = context.tempdir.child("first");
        let second_directory = context.tempdir.child("second");

        let python = first_directory.join(format!("python{}", env::consts::EXE_SUFFIX));
        let second = second_directory.join(format!("python{}", env::consts::EXE_SUFFIX));

        let installation = context.run(|| -> Result<_> {
            let mut installations = find_python_installations(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                None,
                None,
                &context.cache,
            );

            TestContext::create_mock_interpreter(
                &python,
                &PythonVersion::from_str("3.12.1").expect("Test uses a valid Python version"),
                ImplementationName::CPython,
                true,
                false,
            )?;

            let search_path = env::join_paths([first_directory.path(), second_directory.path()])?;
            with_vars(
                [(EnvVars::PATH, Some(search_path.as_os_str()))],
                || -> Result<_> {
                    let installation = installations
                        .next()
                        .expect("Deferred search path should contain an interpreter")??;

                    TestContext::create_mock_interpreter(
                        &second,
                        &PythonVersion::from_str("3.11.9")
                            .expect("Test uses a valid Python version"),
                        ImplementationName::CPython,
                        true,
                        false,
                    )?;
                    let second_installation = installations
                        .next()
                        .expect("Later search path directory should be discovered")??;
                    assert_eq!(second_installation.interpreter().sys_executable(), second);

                    Ok(installation)
                },
            )
        })?;

        assert_eq!(installation.interpreter().sys_executable(), python);

        Ok(())
    }

    // The marker file is written by a shell script that wraps the mock interpreter, which is not
    // possible on Windows.
    #[cfg(unix)]
    #[test]
    fn find_python_installation_queries_lazily() -> Result<()> {
        let mut context = TestContext::new()?;
        let first_directory = context.new_search_path_directory("first")?;
        let second_directory = context.new_search_path_directory("second")?;

        let first = first_directory.join(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &first,
            &PythonVersion::from_str("3.12.1").expect("Test uses a valid Python version"),
            ImplementationName::CPython,
            true,
            false,
        )?;

        let second = second_directory.join(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &second,
            &PythonVersion::from_str("3.11.9").expect("Test uses a valid Python version"),
            ImplementationName::CPython,
            true,
            false,
        )?;
        let second_target =
            second_directory.join(format!("python-real{}", env::consts::EXE_SUFFIX));
        fs_err::rename(&second, &second_target)?;

        let marker = context.tempdir.child("second-was-queried");
        fs_err::write(
            &second,
            formatdoc! {r#"
                #!/bin/sh
                : > "{marker}"
                exec "{target}" "$@"
            "#,
            marker = marker.path().display(),
            target = second_target.display()},
        )?;
        fs_err::set_permissions(&second, std::os::unix::fs::PermissionsExt::from_mode(0o770))?;

        let installation = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_eq!(installation.interpreter().sys_executable(), first);
        assert!(
            !marker.path().exists(),
            "Sequential discovery should not query candidates after finding a match"
        );

        Ok(())
    }

    #[test]
    fn find_all_python_installations_matches_sequential_discovery() -> Result<()> {
        let mut context = TestContext::new()?;
        let sequential_cache = Cache::temp()?;
        let parallel_cache = Cache::temp()?;

        let broken_directory = context.new_search_path_directory("broken")?;
        let broken = broken_directory.join(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::write_mock_interpreter(&broken, "not interpreter metadata", false)?;

        let cpython_311_directory = context.new_search_path_directory("cpython-3.11")?;
        let cpython_311 = cpython_311_directory.join(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &cpython_311,
            &PythonVersion::from_str("3.11.9").expect("Test uses a valid Python version"),
            ImplementationName::CPython,
            true,
            false,
        )?;

        // Delaying one of the queries with a shell script wrapper ensures that the parallel
        // strategy observes a different ordering than the sequential one.
        #[cfg(unix)]
        {
            let cpython_311_target =
                cpython_311_directory.join(format!("python-real{}", env::consts::EXE_SUFFIX));
            fs_err::rename(&cpython_311, &cpython_311_target)?;
            fs_err::write(
                &cpython_311,
                formatdoc! {r#"
                    #!/bin/sh
                    sleep 1
                    exec "{target}" "$@"
                "#,
                target = cpython_311_target.display()},
            )?;
            fs_err::set_permissions(&cpython_311, Permissions::from_mode(0o770))?;
        }

        let cpython_312_directory = context.new_search_path_directory("cpython-3.12")?;
        let cpython_312 = cpython_312_directory.join(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &cpython_312,
            &PythonVersion::from_str("3.12.1").expect("Test uses a valid Python version"),
            ImplementationName::CPython,
            true,
            false,
        )?;

        let pypy_directory = context.new_search_path_directory("pypy-3.10")?;
        let pypy = pypy_directory.join(format!("pypy{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &pypy,
            &PythonVersion::from_str("3.10.14").expect("Test uses a valid Python version"),
            ImplementationName::PyPy,
            true,
            false,
        )?;

        let virtual_environment = context.tempdir.child("virtual-environment");
        TestContext::mock_venv(&virtual_environment, "3.12.1")?;

        let key = context
            .run(|| {
                find_python_installation(
                    &PythonRequest::File(cpython_312.clone()),
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })??
            .key()
            .to_string();
        let key_request = parse_request(&key);
        assert_matches!(
            key_request,
            PythonRequest::Key(_),
            "Expected an installation key request, got {key_request:?}"
        );

        let requests = [
            PythonRequest::Any,
            PythonRequest::Default,
            parse_request("3.12"),
            parse_request("cpython"),
            parse_request("pypy@3.10"),
            PythonRequest::ExecutableName(format!("pypy{}", env::consts::EXE_SUFFIX)),
            PythonRequest::File(cpython_312),
            PythonRequest::Directory(virtual_environment.to_path_buf()),
            key_request,
        ];

        for request in requests {
            let (sequential, parallel) = context.run(|| {
                let mut sequential = Vec::new();
                for result in find_python_installations(
                    &request,
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    None,
                    &sequential_cache,
                ) {
                    match result {
                        Ok(Ok(installation)) => sequential.push(installation),
                        Ok(Err(_)) => {}
                        Err(err) if err.is_critical() => return Err(err),
                        Err(_) => {}
                    }
                }

                let parallel = find_all_python_installations(
                    &request,
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &parallel_cache,
                )?;
                Ok::<_, discovery::Error>((sequential, parallel))
            })?;

            let identifiers = |installations: Vec<PythonInstallation>| {
                installations
                    .into_iter()
                    .map(|installation| {
                        (
                            *installation.source(),
                            installation.interpreter().sys_executable().to_path_buf(),
                            installation.key().to_string(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                identifiers(sequential),
                identifiers(parallel),
                "Sequential and parallel discovery differ for {request}"
            );
        }

        Ok(())
    }

    #[test]
    fn find_python_only_python2_executable() -> Result<()> {
        let mut context = TestContext::new()?;
        let python = context
            .new_search_path_directory("python2")?
            .child(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_python2_interpreter(&python)?;

        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        });
        assert_matches!(
            result,
            Err(discovery::Error::Query(..)),
            "If only Python 2 is available, we should report the interpreter query error; got {result:?}"
        );

        Ok(())
    }

    #[test]
    fn find_python_skip_python2_executable() -> Result<()> {
        let mut context = TestContext::new()?;

        let python2 = context
            .new_search_path_directory("python2")?
            .child(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_python2_interpreter(&python2)?;

        let python3 = context
            .new_search_path_directory("python3")?
            .child(format!("python{}", env::consts::EXE_SUFFIX));
        TestContext::create_mock_interpreter(
            &python3,
            &PythonVersion::from_str("3.12.1").unwrap(),
            ImplementationName::default(),
            true,
            false,
        )?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::default(),
                None,
                &context.cache,
            )
        })??;
        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPath,
                interpreter: _
            },
            "We should skip the Python 2 installation and find the Python 3 interpreter; got {python:?}"
        );
        assert_eq!(python.interpreter().sys_executable(), python3.path());

        Ok(())
    }

    #[test]
    fn find_python_system_python_allowed() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (false, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::CPython, "python", "3.10.1"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "Should find the first interpreter regardless of system"
        );

        // Reverse the order of the virtual environment and system
        context.reset_search_path();
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.1"),
            (false, ImplementationName::CPython, "python", "3.10.0"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "Should find the first interpreter regardless of system"
        );

        Ok(())
    }

    #[test]
    fn find_python_system_python_required() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (false, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::CPython, "python", "3.10.1"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlySystem,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "Should skip the virtual environment"
        );

        Ok(())
    }

    #[test]
    fn find_python_system_python_disallowed() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.0"),
            (false, ImplementationName::CPython, "python", "3.10.1"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "Should skip the system Python"
        );

        Ok(())
    }

    #[test]
    fn find_python_version_minor() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.2", "3.12.3"])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("3.11"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPath,
                interpreter: _
            },
            "We should find a python; got {python:?}"
        );
        assert_eq!(
            &python.interpreter().python_full_version().to_string(),
            "3.11.2",
            "We should find the correct interpreter for the request"
        );

        Ok(())
    }

    #[test]
    fn find_python_version_patch() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.3", "3.11.2", "3.12.3"])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("3.11.2"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPath,
                interpreter: _
            },
            "We should find a python; got {python:?}"
        );
        assert_eq!(
            &python.interpreter().python_full_version().to_string(),
            "3.11.2",
            "We should find the correct interpreter for the request"
        );

        Ok(())
    }

    #[test]
    fn find_python_version_minor_no_match() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.2", "3.12.3"])?;

        let result = context.run(|| {
            find_python_installation(
                &parse_request("3.9"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find a python; got {result:?}"
        );

        Ok(())
    }

    #[test]
    fn find_python_version_patch_no_match() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.2", "3.12.3"])?;

        let result = context.run(|| {
            find_python_installation(
                &parse_request("3.11.9"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find a python; got {result:?}"
        );

        Ok(())
    }

    fn find_best_python_installation_no_download(
        request: &PythonRequest,
        environments: EnvironmentPreference,
        preference: PythonPreference,
        arch: Option<PythonArchitecture>,
        cache: &Cache,
    ) -> Result<PythonInstallation, crate::Error> {
        let client_builder = BaseClientBuilder::default();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Failed to build runtime")
            .block_on(find_best_python_installation(
                request,
                environments,
                preference,
                arch,
                false,
                &client_builder,
                cache,
                None,
                PythonDownloadMirrors::default(),
                None,
            ))
    }

    #[test]
    fn find_best_python_version_patch_exact() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.2", "3.11.4", "3.11.3", "3.12.5"])?;

        let python = context.run(|| {
            find_best_python_installation_no_download(
                &parse_request("3.11.3"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;

        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPath,
                interpreter: _
            },
            "We should find a python; got {python:?}"
        );
        assert_eq!(
            &python.interpreter().python_full_version().to_string(),
            "3.11.3",
            "We should prefer the exact request"
        );

        Ok(())
    }

    #[test]
    fn find_best_python_version_patch_fallback() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.2", "3.11.4", "3.11.3", "3.12.5"])?;

        let python = context.run(|| {
            find_best_python_installation_no_download(
                &parse_request("3.11.11"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;

        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPath,
                interpreter: _
            },
            "We should find a python; got {python:?}"
        );
        assert_eq!(
            &python.interpreter().python_full_version().to_string(),
            "3.11.2",
            "We should fallback to the first matching minor"
        );

        Ok(())
    }

    #[test]
    fn find_best_python_skips_source_without_match() -> Result<()> {
        let mut context = TestContext::new()?;
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&venv, "3.12.0")?;
        context.add_python_versions(&["3.10.1"])?;

        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_best_python_installation_no_download(
                    &parse_request("3.10"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })?;
        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPathFirst,
                interpreter: _
            },
            "We should skip the active environment in favor of the requested version; got {python:?}"
        );

        Ok(())
    }

    #[test]
    fn find_best_python_returns_to_earlier_source_on_fallback() -> Result<()> {
        let mut context = TestContext::new()?;
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&venv, "3.10.1")?;
        context.add_python_versions(&["3.10.3"])?;

        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_best_python_installation_no_download(
                    &parse_request("3.10.2"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })?;
        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::ActiveEnvironment,
                interpreter: _
            },
            "We should prefer the active environment after relaxing; got {python:?}"
        );
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should prefer the active environment"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_active_python() -> Result<()> {
        let context = TestContext::new()?;
        let venv = context.tempdir.child("some-venv");
        TestContext::mock_venv(&venv, "3.12.0")?;

        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should prefer the active environment"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_active_python_prerelease() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.12.0"])?;
        let venv = context.tempdir.child("some-venv");
        TestContext::mock_venv(&venv, "3.13.0rc1")?;

        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.13.0rc1",
            "We should prefer the active environment"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_conda_prefix() -> Result<()> {
        let context = TestContext::new()?;
        let condaenv = context.tempdir.child("condaenv");
        TestContext::mock_conda_prefix(&condaenv, "3.12.0")?;

        let python = context
            .run_with_vars(
                &[(EnvVars::CONDA_PREFIX, Some(condaenv.as_os_str()))],
                || {
                    // Note this python is not treated as a system interpreter
                    find_python_installation(
                        &PythonRequest::Default,
                        EnvironmentPreference::OnlyVirtual,
                        PythonPreference::OnlySystem,
                        None,
                        &context.cache,
                    )
                },
            )?
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should allow the active conda python"
        );

        let baseenv = context.tempdir.child("conda");
        TestContext::mock_conda_prefix(&baseenv, "3.12.1")?;

        // But not if it's a base environment
        let result = context.run_with_vars_and_preview(
            &[
                (EnvVars::CONDA_PREFIX, Some(baseenv.as_os_str())),
                (EnvVars::CONDA_DEFAULT_ENV, Some(&OsString::from("base"))),
                (EnvVars::CONDA_ROOT, None),
            ],
            &[],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlyVirtual,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )?;

        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not allow the non-virtual environment; got {result:?}"
        );

        // Unless, system interpreters are included...
        let python = context
            .run_with_vars_and_preview(
                &[
                    (EnvVars::CONDA_PREFIX, Some(baseenv.as_os_str())),
                    (EnvVars::CONDA_DEFAULT_ENV, Some(&OsString::from("base"))),
                    (EnvVars::CONDA_ROOT, None),
                ],
                &[],
                || {
                    find_python_installation(
                        &PythonRequest::Default,
                        EnvironmentPreference::OnlySystem,
                        PythonPreference::OnlySystem,
                        None,
                        &context.cache,
                    )
                },
            )?
            .unwrap();

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.1",
            "We should find the base conda environment"
        );

        // If the environment name doesn't match the default, we should not treat it as system
        let python = context
            .run_with_vars_and_preview(
                &[
                    (EnvVars::CONDA_PREFIX, Some(condaenv.as_os_str())),
                    (
                        EnvVars::CONDA_DEFAULT_ENV,
                        Some(&OsString::from("condaenv")),
                    ),
                ],
                &[],
                || {
                    find_python_installation(
                        &PythonRequest::Default,
                        EnvironmentPreference::OnlyVirtual,
                        PythonPreference::OnlySystem,
                        None,
                        &context.cache,
                    )
                },
            )?
            .unwrap();

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should find the conda environment when name matches"
        );

        // A special Conda environment name only identifies the base environment when its path
        // does not match the environment name.
        let result = context.run_with_vars_and_preview(
            &[
                (EnvVars::CONDA_PREFIX, Some(condaenv.as_os_str())),
                (EnvVars::CONDA_DEFAULT_ENV, Some(&OsString::from("base"))),
            ],
            &[],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlyVirtual,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )?;

        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not allow the base environment when looking for virtual environments"
        );

        // When the directory name matches a special Conda environment name, it should be treated
        // as a child environment.
        for (name, version) in [("base", "3.12.6"), ("root", "3.12.7")] {
            let environment = context.tempdir.child(name);
            TestContext::mock_conda_prefix(&environment, version)?;
            let python = context
                .run_with_vars(
                    &[
                        (EnvVars::CONDA_PREFIX, Some(environment.as_os_str())),
                        (EnvVars::CONDA_DEFAULT_ENV, Some(&OsString::from(name))),
                        (EnvVars::CONDA_ROOT, None),
                    ],
                    || {
                        find_python_installation(
                            &PythonRequest::Default,
                            EnvironmentPreference::OnlyVirtual,
                            PythonPreference::OnlySystem,
                            None,
                            &context.cache,
                        )
                    },
                )?
                .unwrap();

            assert_eq!(
                python.interpreter().python_full_version().to_string(),
                version,
                "We should find the child Conda environment named {name}"
            );
        }

        // When environment name matches directory name, it should be treated as a child environment
        let myenv_dir = context.tempdir.child("myenv");
        TestContext::mock_conda_prefix(&myenv_dir, "3.12.5")?;
        let python = context
            .run_with_vars_and_preview(
                &[
                    (EnvVars::CONDA_PREFIX, Some(myenv_dir.as_os_str())),
                    (EnvVars::CONDA_DEFAULT_ENV, Some(&OsString::from("myenv"))),
                ],
                &[],
                || {
                    find_python_installation(
                        &PythonRequest::Default,
                        EnvironmentPreference::OnlyVirtual,
                        PythonPreference::OnlySystem,
                        None,
                        &context.cache,
                    )
                },
            )?
            .unwrap();

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.5",
            "We should find the child conda environment"
        );

        // Test _CONDA_ROOT detection of base environment
        let conda_root_env = context.tempdir.child("conda-root");
        TestContext::mock_conda_prefix(&conda_root_env, "3.12.2")?;

        // Set `CONDA_DEFAULT_ENV` to the directory name so that uv must compare `CONDA_PREFIX`
        // with `_CONDA_ROOT` to identify the base environment.
        let result = context.run_with_vars(
            &[
                (EnvVars::CONDA_PREFIX, Some(conda_root_env.as_os_str())),
                (EnvVars::CONDA_ROOT, Some(conda_root_env.as_os_str())),
                (
                    EnvVars::CONDA_DEFAULT_ENV,
                    Some(&OsString::from("conda-root")),
                ),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlyVirtual,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )?;

        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "Base environment detected via _CONDA_ROOT should be excluded from virtual environments; got {result:?}"
        );

        // When _CONDA_ROOT doesn't match CONDA_PREFIX, it should be treated as a regular conda environment
        let other_conda_env = context.tempdir.child("other-conda");
        TestContext::mock_conda_prefix(&other_conda_env, "3.12.3")?;

        let python = context
            .run_with_vars_and_preview(
                &[
                    (EnvVars::CONDA_PREFIX, Some(other_conda_env.as_os_str())),
                    (EnvVars::CONDA_ROOT, Some(conda_root_env.as_os_str())),
                    (
                        EnvVars::CONDA_DEFAULT_ENV,
                        Some(&OsString::from("other-conda")),
                    ),
                ],
                &[],
                || {
                    find_python_installation(
                        &PythonRequest::Default,
                        EnvironmentPreference::OnlyVirtual,
                        PythonPreference::OnlySystem,
                        None,
                        &context.cache,
                    )
                },
            )?
            .unwrap();

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.3",
            "Non-base conda environment should be available for virtual environment preference"
        );

        // When CONDA_PREFIX equals CONDA_DEFAULT_ENV, it should be treated as a virtual environment
        let unnamed_env = context.tempdir.child("my-conda-env");
        TestContext::mock_conda_prefix(&unnamed_env, "3.12.4")?;
        let unnamed_env_path = unnamed_env.to_string_lossy().to_string();

        let python = context.run_with_vars(
            &[
                (EnvVars::CONDA_PREFIX, Some(unnamed_env.as_os_str())),
                (
                    EnvVars::CONDA_DEFAULT_ENV,
                    Some(&OsString::from(&unnamed_env_path)),
                ),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlyVirtual,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.4",
            "We should find the unnamed conda environment"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_conda_prefix_and_virtualenv() -> Result<()> {
        let context = TestContext::new()?;
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&venv, "3.12.0")?;
        let condaenv = context.tempdir.child("condaenv");
        TestContext::mock_conda_prefix(&condaenv, "3.12.1")?;

        let python = context.run_with_vars(
            &[
                (EnvVars::VIRTUAL_ENV, Some(venv.as_os_str())),
                (EnvVars::CONDA_PREFIX, Some(condaenv.as_os_str())),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should prefer the non-conda python"
        );

        // Put a virtual environment in the working directory
        let venv = context.workdir.child(".venv");
        TestContext::mock_venv(venv, "3.12.2")?;
        let python = context.run_with_vars(
            &[(EnvVars::CONDA_PREFIX, Some(condaenv.as_os_str()))],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.1",
            "We should prefer the conda python over inactive virtual environments"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_discovered_python() -> Result<()> {
        let mut context = TestContext::new()?;

        // Create a virtual environment in a parent of the workdir
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(venv, "3.12.0")?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should find the python"
        );

        // Add some system versions to ensure we don't use those
        context.add_python_versions(&["3.12.1", "3.12.2"])?;
        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should prefer the discovered virtual environment over available system versions"
        );

        Ok(())
    }

    #[test]
    fn find_python_skips_broken_active_python() -> Result<()> {
        let context = TestContext::new()?;
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&venv, "3.12.0")?;

        // Delete the pyvenv cfg to break the virtualenv
        fs_err::remove_file(venv.join("pyvenv.cfg"))?;

        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            // TODO(zanieb): We should skip this python, why don't we?
            "We should prefer the active environment"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_parent_interpreter() -> Result<()> {
        let mut context = TestContext::new()?;

        let parent = TestContext::create_mock_interpreter(
            &context.tempdir.child("python"),
            &PythonVersion::from_str("3.12.0").unwrap(),
            ImplementationName::CPython,
            // Note we mark this as a system interpreter instead of a virtual environment
            true,
            false,
        )?;

        let python = context.run_with_vars(
            &[(
                EnvVars::UV_INTERNAL__PARENT_INTERPRETER,
                Some(parent.as_os_str()),
            )],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should find the parent interpreter"
        );

        // Parent interpreters are preferred over virtual environments and system interpreters
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&venv, "3.12.2")?;
        context.add_python_versions(&["3.12.3"])?;
        let python = context.run_with_vars(
            &[
                (
                    EnvVars::UV_INTERNAL__PARENT_INTERPRETER,
                    Some(parent.as_os_str()),
                ),
                (EnvVars::VIRTUAL_ENV, Some(venv.as_os_str())),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should prefer the parent interpreter"
        );

        // Test with `EnvironmentPreference::ExplicitSystem`
        let python = context.run_with_vars(
            &[
                (
                    EnvVars::UV_INTERNAL__PARENT_INTERPRETER,
                    Some(parent.as_os_str()),
                ),
                (EnvVars::VIRTUAL_ENV, Some(venv.as_os_str())),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::ExplicitSystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should prefer the parent interpreter"
        );

        // Test with `EnvironmentPreference::OnlySystem`
        let python = context.run_with_vars(
            &[
                (
                    EnvVars::UV_INTERNAL__PARENT_INTERPRETER,
                    Some(parent.as_os_str()),
                ),
                (EnvVars::VIRTUAL_ENV, Some(venv.as_os_str())),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should prefer the parent interpreter since it's not virtual"
        );

        // Test with `EnvironmentPreference::OnlyVirtual`
        let python = context.run_with_vars(
            &[
                (
                    EnvVars::UV_INTERNAL__PARENT_INTERPRETER,
                    Some(parent.as_os_str()),
                ),
                (EnvVars::VIRTUAL_ENV, Some(venv.as_os_str())),
            ],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlyVirtual,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.2",
            "We find the virtual environment Python because a system is explicitly not allowed"
        );

        Ok(())
    }

    #[test]
    fn find_python_from_parent_interpreter_prerelease() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.12.0"])?;
        let parent = TestContext::create_mock_interpreter(
            &context.tempdir.child("python"),
            &PythonVersion::from_str("3.13.0rc2").unwrap(),
            ImplementationName::CPython,
            // Note we mark this as a system interpreter instead of a virtual environment
            true,
            false,
        )?;

        let python = context.run_with_vars(
            &[(
                EnvVars::UV_INTERNAL__PARENT_INTERPRETER,
                Some(parent.as_os_str()),
            )],
            || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.13.0rc2",
            "We should find the parent interpreter"
        );

        Ok(())
    }

    #[test]
    fn find_python_active_python_skipped_if_system_required() -> Result<()> {
        let mut context = TestContext::new()?;
        let venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&venv, "3.9.0")?;
        context.add_python_versions(&["3.10.0", "3.11.1", "3.12.2"])?;

        // Without a specific request
        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_python_installation(
                    &PythonRequest::Default,
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should skip the active environment"
        );

        // With a requested minor version
        let python =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_python_installation(
                    &parse_request("3.12"),
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.2",
            "We should skip the active environment"
        );

        // With a patch version that cannot be python
        let result =
            context.run_with_vars(&[(EnvVars::VIRTUAL_ENV, Some(venv.as_os_str()))], || {
                find_python_installation(
                    &parse_request("3.12.3"),
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })?;
        assert!(
            result.is_err(),
            "We should not find an python; got {result:?}"
        );

        Ok(())
    }

    #[test]
    fn find_python_fails_if_no_virtualenv_and_system_not_allowed() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_versions(&["3.10.1", "3.11.2"])?;

        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlyVirtual,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find an python; got {result:?}"
        );

        // With an invalid virtual environment variable
        let result = context.run_with_vars(
            &[(EnvVars::VIRTUAL_ENV, Some(context.tempdir.as_os_str()))],
            || {
                find_python_installation(
                    &parse_request("3.12.3"),
                    EnvironmentPreference::OnlySystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find an python; got {result:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn find_python_does_not_traverse_broken_child_virtualenv() -> Result<()> {
        let context = TestContext::new()?;

        let parent_venv = context.tempdir.child(".venv");
        TestContext::mock_venv(&parent_venv, "3.12.0")?;
        let child_venv = context.workdir.child(".venv");
        fs_err::os::unix::fs::symlink(context.workdir.child("missing"), &child_venv)?;

        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlyVirtual,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        });
        assert_matches!(
                &result,
                Err(discovery::Error::VirtualEnv(
                    uv_python_interpreter::VirtualEnvError::MissingPyVenvCfg(path)
                )) if path == child_venv.path()
            ,
            "A broken symlink at `.venv` should be eagerly rejected; got {result:?}"
        );

        Ok(())
    }

    // The error relies on removing the read permission of a directory, which has no effect on
    // Windows.
    #[cfg(unix)]
    #[test]
    fn find_python_propagates_virtualenv_metadata_errors() -> Result<()> {
        let context = TestContext::new()?;

        let permissions = fs_err::metadata(&context.workdir)?.permissions();
        fs_err::set_permissions(&context.workdir, Permissions::from_mode(0o000))?;
        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::OnlyVirtual,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        });
        fs_err::set_permissions(&context.workdir, permissions)?;

        assert_matches!(
                &result,
                Err(discovery::Error::VirtualEnv(uv_python_interpreter::VirtualEnvError::Io(error)))
                    if error.kind() == io::ErrorKind::PermissionDenied
            ,
            "A virtual environment metadata error should not be ignored; got {result:?}"
        );

        Ok(())
    }

    #[test]
    fn find_python_allows_name_in_working_directory() -> Result<()> {
        let context = TestContext::new()?;
        context.add_python_to_workdir("foobar", "3.10.0")?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("foobar"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the named executable"
        );

        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find it without a specific request"
        );

        let result = context.run(|| {
            find_python_installation(
                &parse_request("3.10.0"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find it via a matching version request"
        );

        Ok(())
    }

    #[test]
    fn find_python_allows_relative_file_path() -> Result<()> {
        let mut context = TestContext::new()?;
        let python = context.workdir.child("foo").join("bar");
        TestContext::create_mock_interpreter(
            &python,
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::default(),
            true,
            false,
        )?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("./foo/bar"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the `bar` executable"
        );

        context.add_python_versions(&["3.11.1"])?;
        let python = context.run(|| {
            find_python_installation(
                &parse_request("./foo/bar"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should prefer the `bar` executable over the system and virtualenvs"
        );

        Ok(())
    }

    #[test]
    fn find_python_allows_absolute_file_path() -> Result<()> {
        let mut context = TestContext::new()?;
        let python_path = context.tempdir.child("foo").join("bar");
        TestContext::create_mock_interpreter(
            &python_path,
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::default(),
            true,
            false,
        )?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request(python_path.to_str().unwrap()),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the `bar` executable"
        );

        // With `EnvironmentPreference::ExplicitSystem`
        let python = context.run(|| {
            find_python_installation(
                &parse_request(python_path.to_str().unwrap()),
                EnvironmentPreference::ExplicitSystem,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should allow the `bar` executable with explicit system"
        );

        // With `EnvironmentPreference::OnlyVirtual`
        let python = context.run(|| {
            find_python_installation(
                &parse_request(python_path.to_str().unwrap()),
                EnvironmentPreference::OnlyVirtual,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should allow the `bar` executable and verify it is virtual"
        );

        context.add_python_versions(&["3.11.1"])?;
        let python = context.run(|| {
            find_python_installation(
                &parse_request(python_path.to_str().unwrap()),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should prefer the `bar` executable over the system and virtualenvs"
        );

        Ok(())
    }

    #[test]
    fn find_python_allows_venv_directory_path() -> Result<()> {
        let mut context = TestContext::new()?;

        let venv = context.tempdir.child("foo").child(".venv");
        TestContext::mock_venv(&venv, "3.10.0")?;
        let python = context.run(|| {
            find_python_installation(
                &parse_request("../foo/.venv"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the relative venv path"
        );

        let python = context.run(|| {
            find_python_installation(
                &parse_request(venv.to_str().unwrap()),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the absolute venv path"
        );

        // We should allow it to be a directory that _looks_ like a virtual environment.
        let python_path = context.tempdir.child("bar").join("bin").join("python");
        TestContext::create_mock_interpreter(
            &python_path,
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::default(),
            true,
            false,
        )?;
        let python = context.run(|| {
            find_python_installation(
                &parse_request(context.tempdir.child("bar").to_str().unwrap()),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the executable in the directory"
        );

        let other_venv = context.tempdir.child("foobar").child(".venv");
        TestContext::mock_venv(&other_venv, "3.11.1")?;
        context.add_python_versions(&["3.12.2"])?;
        let python = context.run_with_vars(
            &[(EnvVars::VIRTUAL_ENV, Some(other_venv.as_os_str()))],
            || {
                find_python_installation(
                    &parse_request(venv.to_str().unwrap()),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            },
        )??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should prefer the requested directory over the system and active virtual environments"
        );

        Ok(())
    }

    // Creating a directory symlink requires elevated privileges or Developer Mode on Windows.
    #[cfg(unix)]
    #[test]
    fn find_python_venv_symlink() -> Result<()> {
        let context = TestContext::new()?;

        let venv = context.tempdir.child("target").child("env");
        TestContext::mock_venv(&venv, "3.10.6")?;
        let symlink = context.tempdir.child("proj").child(".venv");
        context.tempdir.child("proj").create_dir_all()?;
        symlink.symlink_to_dir(venv)?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("../proj/.venv"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.6",
            "We should find the symlinked venv"
        );
        Ok(())
    }

    #[test]
    fn find_python_treats_missing_file_path_as_file() -> Result<()> {
        let context = TestContext::new()?;
        context.workdir.child("foo").create_dir_all()?;

        let result = context.run(|| {
            find_python_installation(
                &parse_request("./foo/bar"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find the file; got {result:?}"
        );

        Ok(())
    }

    #[test]
    fn find_python_executable_name_in_search_path() -> Result<()> {
        let mut context = TestContext::new()?;
        let python = context.tempdir.child("foo").join("bar");
        TestContext::create_mock_interpreter(
            &python,
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::default(),
            true,
            false,
        )?;
        context.add_to_search_path(context.tempdir.child("foo").to_path_buf());

        let python = context.run(|| {
            find_python_installation(
                &parse_request("bar"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the `bar` executable"
        );

        // With [`EnvironmentPreference::OnlyVirtual`], we should not allow the interpreter
        let result = context.run(|| {
            find_python_installation(
                &parse_request("bar"),
                EnvironmentPreference::ExplicitSystem,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not allow a system interpreter; got {result:?}"
        );

        // Unless it's a virtual environment interpreter
        let mut context = TestContext::new()?;
        let python = context.tempdir.child("foo").join("bar");
        TestContext::create_mock_interpreter(
            &python,
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::default(),
            false, // Not a system interpreter
            false,
        )?;
        context.add_to_search_path(context.tempdir.child("foo").to_path_buf());

        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("bar"),
                    EnvironmentPreference::ExplicitSystem,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should find the `bar` executable"
        );

        Ok(())
    }

    #[test]
    fn find_python_pypy() -> Result<()> {
        let mut context = TestContext::new()?;

        context.add_python_interpreters(&[(true, ImplementationName::PyPy, "pypy", "3.10.0")])?;
        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not find the pypy interpreter if not named `python` or requested; got {result:?}"
        );

        // But we should find it
        context.reset_search_path();
        context.add_python_interpreters(&[(true, ImplementationName::PyPy, "python", "3.10.1")])?;
        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should find the pypy interpreter if it's the only one"
        );

        let python = context.run(|| {
            find_python_installation(
                &parse_request("pypy"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should find the pypy interpreter if it's requested"
        );

        Ok(())
    }

    #[test]
    fn find_python_pypy_request_ignores_cpython() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::PyPy, "pypy", "3.10.1"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("pypy"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should skip the CPython interpreter"
        );

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should take the first interpreter without a specific request"
        );

        Ok(())
    }

    #[test]
    fn find_python_pypy_request_skips_wrong_versions() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::PyPy, "pypy", "3.9"),
            (true, ImplementationName::PyPy, "pypy", "3.10.1"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("pypy3.10"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should skip the first interpreter"
        );

        Ok(())
    }

    #[test]
    fn find_python_pypy_finds_executable_with_version_name() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::PyPy, "pypy3.9", "3.10.0"), // We don't consider this one because of the executable name
            (true, ImplementationName::PyPy, "pypy3.10", "3.10.1"),
            (true, ImplementationName::PyPy, "pypy", "3.10.2"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("pypy@3.10"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should find the requested interpreter version"
        );

        Ok(())
    }

    #[test]
    fn find_python_all_minors() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::CPython, "python3", "3.10.0"),
            (true, ImplementationName::CPython, "python3.12", "3.12.0"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request(">= 3.11"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0",
            "We should find matching minor version even if they aren't called `python` or `python3`"
        );

        Ok(())
    }

    #[test]
    fn find_python_all_minors_prerelease() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::CPython, "python3", "3.10.0"),
            (true, ImplementationName::CPython, "python3.11", "3.11.0b0"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request(">= 3.11"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.11.0b0",
            "We should find the 3.11 prerelease even though >=3.11 would normally exclude prereleases"
        );

        Ok(())
    }

    #[test]
    fn find_python_all_minors_prerelease_next() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::CPython, "python3", "3.10.0"),
            (true, ImplementationName::CPython, "python3.12", "3.12.0b0"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request(">= 3.11"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.12.0b0",
            "We should find the 3.12 prerelease"
        );

        Ok(())
    }

    #[test]
    fn find_python_graalpy() -> Result<()> {
        let mut context = TestContext::new()?;

        context.add_python_interpreters(&[(
            true,
            ImplementationName::GraalPy,
            "graalpy",
            "3.10.0",
        )])?;
        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert_matches!(
            result,
            Err(PythonNotFound { .. }),
            "We should not the graalpy interpreter if not named `python` or requested; got {result:?}"
        );

        // But we should find it
        context.reset_search_path();
        context.add_python_interpreters(&[(
            true,
            ImplementationName::GraalPy,
            "python",
            "3.10.1",
        )])?;
        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should find the graalpy interpreter if it's the only one"
        );

        let python = context.run(|| {
            find_python_installation(
                &parse_request("graalpy"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should find the graalpy interpreter if it's requested"
        );

        Ok(())
    }

    #[test]
    fn find_python_graalpy_request_ignores_cpython() -> Result<()> {
        let mut context = TestContext::new()?;
        context.add_python_interpreters(&[
            (true, ImplementationName::CPython, "python", "3.10.0"),
            (true, ImplementationName::GraalPy, "graalpy", "3.10.1"),
        ])?;

        let python = context.run(|| {
            find_python_installation(
                &parse_request("graalpy"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should skip the CPython interpreter"
        );

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should take the first interpreter without a specific request"
        );

        Ok(())
    }

    #[test]
    fn find_python_executable_name_preference() -> Result<()> {
        let mut context = TestContext::new()?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("pypy3.10"),
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::PyPy,
            true,
            false,
        )?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("pypy"),
            &PythonVersion::from_str("3.10.1").unwrap(),
            ImplementationName::PyPy,
            true,
            false,
        )?;
        context.add_to_search_path(context.tempdir.to_path_buf());

        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("pypy@3.10"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.0",
            "We should prefer the versioned one when a version is requested"
        );

        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("pypy"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should prefer the generic one when no version is requested"
        );

        let mut context = TestContext::new()?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("python3.10"),
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::PyPy,
            true,
            false,
        )?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("pypy"),
            &PythonVersion::from_str("3.10.1").unwrap(),
            ImplementationName::PyPy,
            true,
            false,
        )?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("python"),
            &PythonVersion::from_str("3.10.2").unwrap(),
            ImplementationName::PyPy,
            true,
            false,
        )?;
        context.add_to_search_path(context.tempdir.to_path_buf());

        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("pypy@3.10"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
            "We should prefer the implementation name over the generic name"
        );

        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("default"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.2",
            "We should prefer the generic name over the implementation name, but not the versioned name"
        );

        // We prefer `python` executables over `graalpy` executables in the same directory
        // if they are both GraalPy
        let mut context = TestContext::new()?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("python"),
            &PythonVersion::from_str("3.10.0").unwrap(),
            ImplementationName::GraalPy,
            true,
            false,
        )?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("graalpy"),
            &PythonVersion::from_str("3.10.1").unwrap(),
            ImplementationName::GraalPy,
            true,
            false,
        )?;
        context.add_to_search_path(context.tempdir.to_path_buf());

        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("graalpy@3.10"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.1",
        );

        // And `python` executables earlier in the search path will take precedence
        context.reset_search_path();
        context.add_python_interpreters(&[
            (true, ImplementationName::GraalPy, "python", "3.10.2"),
            (true, ImplementationName::GraalPy, "graalpy", "3.10.3"),
        ])?;
        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("graalpy@3.10"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.2",
        );

        // And `graalpy` executables earlier in the search path will take precedence
        context.reset_search_path();
        context.add_python_interpreters(&[
            (true, ImplementationName::GraalPy, "graalpy", "3.10.3"),
            (true, ImplementationName::GraalPy, "python", "3.10.2"),
        ])?;
        let python = context
            .run(|| {
                find_python_installation(
                    &parse_request("graalpy@3.10"),
                    EnvironmentPreference::Any,
                    PythonPreference::OnlySystem,
                    None,
                    &context.cache,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.10.3",
        );

        Ok(())
    }

    #[test]
    fn find_python_version_free_threaded() -> Result<()> {
        let mut context = TestContext::new()?;

        TestContext::create_mock_interpreter(
            &context.tempdir.join("python"),
            &PythonVersion::from_str("3.13.1").unwrap(),
            ImplementationName::CPython,
            true,
            false,
        )?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("python3.13t"),
            &PythonVersion::from_str("3.13.0").unwrap(),
            ImplementationName::CPython,
            true,
            true,
        )?;
        context.add_to_search_path(context.tempdir.to_path_buf());

        let python = context.run(|| {
            find_python_installation(
                &parse_request("3.13t"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPathFirst,
                interpreter: _
            },
            "We should find a python; got {python:?}"
        );
        assert_eq!(
            &python.interpreter().python_full_version().to_string(),
            "3.13.0",
            "We should find the correct interpreter for the request"
        );
        assert!(
            &python.interpreter().gil_disabled(),
            "We should find a python without the GIL"
        );

        Ok(())
    }

    #[test]
    fn find_python_version_prefer_non_free_threaded() -> Result<()> {
        let mut context = TestContext::new()?;

        TestContext::create_mock_interpreter(
            &context.tempdir.join("python"),
            &PythonVersion::from_str("3.13.0").unwrap(),
            ImplementationName::CPython,
            true,
            false,
        )?;
        TestContext::create_mock_interpreter(
            &context.tempdir.join("python3.13t"),
            &PythonVersion::from_str("3.13.0").unwrap(),
            ImplementationName::CPython,
            true,
            true,
        )?;
        context.add_to_search_path(context.tempdir.to_path_buf());

        let python = context.run(|| {
            find_python_installation(
                &parse_request("3.13"),
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;

        assert_matches!(
            python,
            PythonInstallation {
                source: PythonSource::SearchPathFirst,
                interpreter: _
            },
            "We should find a python; got {python:?}"
        );
        assert_eq!(
            &python.interpreter().python_full_version().to_string(),
            "3.13.0",
            "We should find the correct interpreter for the request"
        );
        assert!(
            !&python.interpreter().gil_disabled(),
            "We should prefer a python with the GIL"
        );

        Ok(())
    }

    #[test]
    fn find_python_pyodide() -> Result<()> {
        let mut context = TestContext::new()?;

        context.add_pyodide_version("3.13.2")?;

        // We should not find the Pyodide interpreter by default
        let result = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })?;
        assert!(
            result.is_err(),
            "We should not find an python; got {result:?}"
        );

        // With `Any`, it should be discoverable
        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Any,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.13.2"
        );
        assert!(
            python
                .interpreter()
                .matches_request(&PythonRequest::parse("pyodide"), &context.cache)
        );
        assert!(
            python
                .interpreter()
                .matches_request(&PythonRequest::parse("pyodide@3.13"), &context.cache)
        );
        assert!(
            !python
                .interpreter()
                .matches_request(&PythonRequest::parse("pyodide@3.12"), &context.cache)
        );

        // We should prefer the native Python to the Pyodide Python
        context.add_python_versions(&["3.15.7"])?;

        let python = context.run(|| {
            find_python_installation(
                &PythonRequest::Default,
                EnvironmentPreference::Any,
                PythonPreference::OnlySystem,
                None,
                &context.cache,
            )
        })??;
        assert_eq!(
            python.interpreter().python_full_version().to_string(),
            "3.15.7"
        );
        assert!(
            !python
                .interpreter()
                .matches_request(&PythonRequest::parse("pyodide"), &context.cache)
        );
        assert!(
            !python
                .interpreter()
                .matches_request(&PythonRequest::parse("pyodide@3.15"), &context.cache)
        );

        Ok(())
    }
}
