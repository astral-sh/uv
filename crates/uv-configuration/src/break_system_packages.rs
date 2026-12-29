use std::fmt;

/// Whether uv may modify an externally managed Python installation.
#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(transparent)]
pub struct BreakSystemPackagesRequest(bool);

impl BreakSystemPackagesRequest {
    pub const fn is_enabled(self) -> bool {
        self.0
    }
}

impl From<bool> for BreakSystemPackagesRequest {
    fn from(enabled: bool) -> Self {
        Self(enabled)
    }
}

impl fmt::Debug for BreakSystemPackagesRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
