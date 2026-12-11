use std::sync::Arc;

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use tokio::sync::oneshot;
use tracing::{instrument, warn};

use uv_cache::Cache;
use uv_distribution_types::{CachedDist, Resolution};
use uv_install_wheel::{Layout, LinkMode};
use uv_normalize::PackageName;
use uv_preview::{Preview, PreviewFeature};
use uv_python_interpreter::PythonEnvironment;
use uv_threads::initialize_rayon_once;

use crate::install_order::InstallOrder;

/// A failure while installing wheels into a Python environment.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error(
        "Symlink-based installation is not supported with `--no-cache`. The created environment will be rendered unusable by the removal of the cache."
    )]
    SymlinkWithoutCache,
    #[error("`install_blocking` task panicked")]
    WorkerPanicked,
    #[error("More than one wheel was prepared for `{0}`")]
    DuplicateWheel(PackageName),
    #[error("Prepared wheel for `{0}` is missing from the resolution")]
    MissingFromResolution(PackageName),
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
            Self::SymlinkWithoutCache
            | Self::WorkerPanicked
            | Self::DuplicateWheel(_)
            | Self::MissingFromResolution(_) => false,
        }
    }
}

pub struct Installer<'a> {
    venv: &'a PythonEnvironment,
    link_mode: LinkMode,
    cache: Option<&'a Cache>,
    resolution: Option<&'a Resolution>,
    reporter: Option<Arc<dyn Reporter>>,
    /// The name of the [`Installer`].
    name: Option<String>,
    /// The metadata associated with the [`Installer`].
    metadata: bool,
    /// Preview settings for the installer.
    preview: Preview,
}

impl<'a> Installer<'a> {
    /// Initialize a new installer.
    pub fn new(venv: &'a PythonEnvironment, preview: Preview) -> Self {
        Self {
            venv,
            link_mode: LinkMode::default(),
            cache: None,
            resolution: None,
            reporter: None,
            name: Some("uv".to_string()),
            metadata: true,
            preview,
        }
    }

    /// Set the [`LinkMode`][`uv_install_wheel::LinkMode`] to use for this installer.
    #[must_use]
    pub fn with_link_mode(self, link_mode: LinkMode) -> Self {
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

    /// Use this [`Resolution`] to order wheel installation when `install-ordered` is enabled.
    #[must_use]
    pub fn with_resolution(self, resolution: &'a Resolution) -> Self {
        Self {
            resolution: self
                .preview
                .is_enabled(PreviewFeature::InstallOrdered)
                .then_some(resolution),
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

    /// Set whether to install uv-specifier files in the dist-info directory.
    #[must_use]
    pub fn with_installer_metadata(self, installer_metadata: bool) -> Self {
        Self {
            metadata: installer_metadata,
            ..self
        }
    }

    /// Install a set of wheels into a Python virtual environment.
    #[instrument(skip_all, fields(num_wheels = %wheels.len()))]
    pub async fn install(self, wheels: Vec<CachedDist>) -> Result<Vec<CachedDist>, InstallError> {
        let Self {
            venv,
            cache,
            resolution,
            link_mode,
            reporter,
            name: installer_name,
            metadata: installer_metadata,
            preview,
        } = self;

        if cache.is_some_and(Cache::is_temporary) {
            if link_mode.is_symlink() {
                return Err(InstallError::SymlinkWithoutCache);
            }
        }

        let order = InstallOrder::new(&wheels, resolution)?;
        let (tx, rx) = oneshot::channel();

        let layout = venv.interpreter().layout();
        let relocatable = venv.relocatable();
        // Initialize the threadpool with the user settings.
        initialize_rayon_once();
        rayon::spawn(move || {
            let result = install(
                wheels,
                order,
                &layout,
                installer_name.as_deref(),
                link_mode,
                reporter.as_ref(),
                relocatable,
                installer_metadata,
                preview,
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
    ) -> Result<Vec<CachedDist>, InstallError> {
        if self.cache.is_some_and(Cache::is_temporary) {
            if self.link_mode.is_symlink() {
                return Err(InstallError::SymlinkWithoutCache);
            }
        }

        let order = InstallOrder::new(&wheels, self.resolution)?;
        install(
            wheels,
            order,
            &self.venv.interpreter().layout(),
            self.name.as_deref(),
            self.link_mode,
            self.reporter.as_ref(),
            self.venv.relocatable(),
            self.metadata,
            self.preview,
        )
    }
}

/// Install a set of wheels into a Python virtual environment synchronously.
#[instrument(skip_all, fields(num_wheels = %wheels.len()))]
fn install(
    wheels: Vec<CachedDist>,
    order: Option<InstallOrder>,
    layout: &Layout,
    installer_name: Option<&str>,
    link_mode: LinkMode,
    reporter: Option<&Arc<dyn Reporter>>,
    relocatable: bool,
    installer_metadata: bool,
    preview: Preview,
) -> Result<Vec<CachedDist>, InstallError> {
    // Initialize the threadpool with the user settings.
    initialize_rayon_once();
    let state = uv_install_wheel::InstallState::new(preview).with_parallel_linking(order.is_some());
    let install_wheel = |wheel: &CachedDist| {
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
            installer_metadata,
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
    };
    if let Some(order) = order {
        order.install(|index| install_wheel(&wheels[index]))?;
    } else {
        wheels.par_iter().try_for_each(install_wheel)?;
    }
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
    use uv_distribution_types::Resolution;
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
    fn install_order_is_disabled_by_default() {
        let environment = environment();
        let resolution = Resolution::default();
        let installer =
            Installer::new(&environment, Preview::default()).with_resolution(&resolution);

        assert!(installer.resolution.is_none());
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
