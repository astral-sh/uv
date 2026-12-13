use tracing::debug;

use uv_pep508::MarkerEnvironment;

/// A [`MarkerEnvironment`] with only the release segments of each version, matching
/// the bounds used by the resolver.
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

        // Strip `python_full_version`.
        let python_full_version = value.python_full_version().only_release();
        let value = if python_full_version == **value.python_full_version() {
            value
        } else {
            debug!(
                "Stripping pre-release from `python_full_version`: {}",
                value.python_full_version()
            );
            value.with_python_full_version(python_full_version)
        };

        // Strip `implementation_version`.
        let implementation_version = value.implementation_version().only_release();
        let value = if implementation_version == **value.implementation_version() {
            value
        } else {
            debug!(
                "Stripping pre-release from `implementation_version`: {}",
                value.implementation_version()
            );
            value.with_implementation_version(implementation_version)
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
