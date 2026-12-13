use tracing::debug;

use uv_pep508::MarkerEnvironment;

/// A marker environment for resolution. Keep the full Python version so the
/// marker tree can distinguish individual prereleases at a compatible-release cutoff.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ResolverMarkerEnvironment(MarkerEnvironment);

impl ResolverMarkerEnvironment {
    /// Returns the underlying [`MarkerEnvironment`].
    pub fn markers(&self) -> &MarkerEnvironment {
        &self.0
    }
}

impl From<MarkerEnvironment> for ResolverMarkerEnvironment {
    fn from(value: MarkerEnvironment) -> Self {
        // Strip `python_version`.
        let python_version = value.python_version().only_release();
        let value = if python_version == **value.python_version() {
            value
        } else {
            debug!(
                "Stripping pre-release from `python_version`: {}",
                value.python_version()
            );
            value.with_python_version(python_version)
        };

        Self(value)
    }
}

impl std::ops::Deref for ResolverMarkerEnvironment {
    type Target = MarkerEnvironment;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
