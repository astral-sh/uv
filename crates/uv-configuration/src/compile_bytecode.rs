use std::fmt;

/// Whether to compile Python files to bytecode after installation.
#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct CompileBytecode(bool);

impl CompileBytecode {
    pub const fn is_enabled(self) -> bool {
        self.0
    }
}

impl From<bool> for CompileBytecode {
    fn from(enabled: bool) -> Self {
        Self(enabled)
    }
}

impl fmt::Debug for CompileBytecode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
