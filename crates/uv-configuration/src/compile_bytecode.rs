use std::fmt;

/// Whether to compile Python files to bytecode after installation.
#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct CompileBytecodeRequest(bool);

impl CompileBytecodeRequest {
    pub const fn is_enabled(self) -> bool {
        self.0
    }
}

impl From<bool> for CompileBytecodeRequest {
    fn from(enabled: bool) -> Self {
        Self(enabled)
    }
}

impl fmt::Debug for CompileBytecodeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
