use std::sync::Arc;

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::FxHashSet;
use tokio::sync::oneshot;
use tracing::{instrument, warn};

use uv_cache::{Cache, CacheBucket};
use uv_distribution_types::{CachedDist, Name, Resolution};
use uv_install_wheel::{InstallState, InstallerMetadata, Layout, LinkMode};
use uv_normalize::PackageName;
use uv_preview::Preview;
use uv_python_interpreter::PythonEnvironment;
use uv_threads::initialize_rayon_once;

/// A failure while installing wheels into a Python environment.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error(
        "Symlink-based installation is not supported with `--no-cache`. The created environment will be rendered unusable by the removal of the cache."
    )]
    SymlinkWithoutCache,
    #[error("`install_blocking` task panicked")]
    WorkerPanicked,
    #[error("Failed to install: {} ({wheel})", wheel.filename())]
    Wheel {
        wheel: Box<CachedDist>,
        #[source]
        source: uv_install_wheel::Error,
    },
}

impl InstallError {
    /// Return whether this is an expected user-facing failure.
    pub fn is_user_failure(&self) -> bool {
        match self {
            Self::Wheel { source, .. } => source.is_user_failure(),
            Self::SymlinkWithoutCache | Self::WorkerPanicked => false,
        }
    }
}

/// The packages to mark as `REQUESTED` when installing wheels.
#[derive(Debug)]
pub enum RequestedPackages {
    /// Skip writing installer metadata.
    Disabled,
    /// Mark only the direct requirements of the resolution.
    Direct(FxHashSet<PackageName>),
}

impl RequestedPackages {
    /// Determine which packages to mark when installing a resolution.
    pub fn from_resolution(resolution: &Resolution, installer_metadata: bool) -> Self {
        if installer_metadata {
            Self::Direct(
                resolution
                    .direct_dependencies()
                    .map(|dist| dist.name().clone())
                    .collect(),
            )
        } else {
            Self::Disabled
        }
    }

    /// Return the installer metadata to write for a package.
    pub(crate) fn metadata_for(&self, name: &PackageName) -> InstallerMetadata {
        match self {
            Self::Disabled => InstallerMetadata::Disabled,
            Self::Direct(names) if names.contains(name) => InstallerMetadata::Direct,
            Self::Direct(_) => InstallerMetadata::Transitive,
        }
    }
}

pub struct Installer<'a> {
    venv: &'a PythonEnvironment,
    link_mode: Option<LinkMode>,
    cache: Option<&'a Cache>,
    reporter: Option<Arc<dyn Reporter>>,
    /// The name of the [`Installer`].
    name: Option<String>,
    /// Preview settings for the installer.
    preview: Preview,
}

impl<'a> Installer<'a> {
    /// Initialize a new installer.
    pub fn new(venv: &'a PythonEnvironment, preview: Preview) -> Self {
        Self {
            venv,
            link_mode: None,
            cache: None,
            reporter: None,
            name: Some("uv".to_string()),
            preview,
        }
    }

    /// Set the [`LinkMode`], or let the wheel installer choose if unset.
    #[must_use]
    pub fn with_link_mode(self, link_mode: Option<LinkMode>) -> Self {
        Self { link_mode, ..self }
    }

    /// Set the [`Cache`] to use for this installer.
    #[must_use]
    pub fn with_cache(self, cache: &'a Cache) -> Self {
        Self {
            cache: Some(cache),
            ..self
        }
    }

    /// Set the [`Reporter`] to use for this installer.
    #[must_use]
    pub fn with_reporter(self, reporter: Arc<dyn Reporter>) -> Self {
        Self {
            reporter: Some(reporter),
            ..self
        }
    }

    /// Set the `installer_name` to something other than `"uv"`.
    #[must_use]
    pub fn with_installer_name(self, installer_name: Option<String>) -> Self {
        Self {
            name: installer_name,
            ..self
        }
    }

    fn install_state(&self) -> InstallState {
        let state = InstallState::new(self.preview);
        if let Some(cache) = self.cache {
            state.with_wheel_binaries(cache.bucket(CacheBucket::WheelBinaries))
        } else {
            state
        }
    }

    /// Install a set of wheels into a Python virtual environment.
    #[instrument(skip_all, fields(num_wheels = %wheels.len()))]
    pub async fn install(
        self,
        wheels: Vec<CachedDist>,
        requested: RequestedPackages,
    ) -> Result<Vec<CachedDist>, InstallError> {
        let state = self.install_state();
        let Self {
            venv,
            cache,
            link_mode,
            reporter,
            name: installer_name,
            ..
        } = self;

        if cache.is_some_and(Cache::is_temporary)
            && link_mode.as_ref().is_some_and(LinkMode::is_symlink)
        {
            return Err(InstallError::SymlinkWithoutCache);
        }

        let (tx, rx) = oneshot::channel();

        let layout = venv.interpreter().layout();
        let relocatable = venv.relocatable();
        // Initialize the threadpool with the user settings.
        initialize_rayon_once();
        rayon::spawn(move || {
            let result = install(
                wheels,
                &requested,
                &layout,
                installer_name.as_deref(),
                link_mode,
                reporter.as_ref(),
                relocatable,
                state,
            );

            // This may fail if the main task was cancelled.
            let _ = tx.send(result);
        });

        rx.await.map_err(|_| InstallError::WorkerPanicked)?
    }

    /// Install a set of wheels into a Python virtual environment synchronously.
    #[instrument(skip_all, fields(num_wheels = %wheels.len()))]
    pub fn install_blocking(
        self,
        wheels: Vec<CachedDist>,
        requested: &RequestedPackages,
    ) -> Result<Vec<CachedDist>, InstallError> {
        if self.cache.is_some_and(Cache::is_temporary)
            && self.link_mode.as_ref().is_some_and(LinkMode::is_symlink)
        {
            return Err(InstallError::SymlinkWithoutCache);
        }

        install(
            wheels,
            requested,
            &self.venv.interpreter().layout(),
            self.name.as_deref(),
            self.link_mode,
            self.reporter.as_ref(),
            self.venv.relocatable(),
            self.install_state(),
        )
    }
}

/// Install a set of wheels into a Python virtual environment synchronously.
#[instrument(skip_all, fields(num_wheels = %wheels.len()))]
fn install(
    wheels: Vec<CachedDist>,
    requested: &RequestedPackages,
    layout: &Layout,
    installer_name: Option<&str>,
    link_mode: Option<LinkMode>,
    reporter: Option<&Arc<dyn Reporter>>,
    relocatable: bool,
    state: InstallState,
) -> Result<Vec<CachedDist>, InstallError> {
    // Initialize the threadpool with the user settings.
    initialize_rayon_once();
    wheels.par_iter().try_for_each(|wheel| {
        uv_install_wheel::install_wheel(
            layout,
            relocatable,
            wheel.path(),
            wheel.filename(),
            wheel
                .parsed_url()
                .map(uv_pypi_types::DirectUrl::from)
                .as_ref(),
            if wheel.cache_info().is_empty() {
                None
            } else {
                Some(wheel.cache_info())
            },
            wheel.build_info(),
            installer_name,
            requested.metadata_for(wheel.name()),
            link_mode,
            &state,
        )
        .map_err(|source| InstallError::Wheel {
            wheel: Box::new(wheel.clone()),
            source,
        })?;

        if let Some(reporter) = reporter.as_ref() {
            reporter.on_install_progress(wheel);
        }

        Ok::<(), InstallError>(())
    })?;
    if let Err(err) = state.warn_package_conflicts() {
        warn!("Checking for conflicts between packages failed: {err}");
    }

    Ok(wheels)
}

pub trait Reporter: Send + Sync {
    /// Callback to invoke when a dependency is installed.
    fn on_install_progress(&self, wheel: &CachedDist);

    /// Callback to invoke when the resolution is complete.
    fn on_install_complete(&self);
}

#[cfg(test)]
mod tests {
    use uv_cache::Cache;
    use uv_preview::Preview;
    use uv_python_discovery::find_environment;
    use uv_python_interpreter::PythonEnvironment;
    use uv_python_types::{EnvironmentPreference, PythonPreference, PythonRequest};

    use super::Installer;

    fn environment() -> PythonEnvironment {
        let _preview = uv_preview::test::with_features(&[]);
        let cache = Cache::temp().expect("cache should be available");
        find_environment(
            &PythonRequest::Any,
            EnvironmentPreference::Any,
            PythonPreference::System,
            None,
            &cache,
        )
        .expect("Python environment should be available")
    }

    #[test]
    fn default_installer_name() {
        let environment = environment();

        let installer = Installer::new(&environment, Preview::default());

        assert_eq!(installer.name.as_deref(), Some("uv"));
    }

    #[test]
    fn custom_installer_name() {
        let environment = environment();

        let installer = Installer::new(&environment, Preview::default())
            .with_installer_name(Some("client".to_string()));

        assert_eq!(installer.name.as_deref(), Some("client"));
    }

    #[test]
    fn disabled_installer_name() {
        let environment = environment();

        let installer = Installer::new(&environment, Preview::default()).with_installer_name(None);

        assert_eq!(installer.name, None);
    }
}
