use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Relative paths recorded when a wheel is extracted into the archive cache.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveMetadata {
    /// Wheel payloads marked executable.
    pub executables: Vec<PathBuf>,
    /// Native libraries, including those marked executable.
    pub shared_libraries: Vec<PathBuf>,
}

impl ArchiveMetadata {
    /// Collect file properties from the ZIP entries without walking the extracted wheel.
    pub fn from_files<'a>(files: impl IntoIterator<Item = (&'a Path, bool)>) -> Self {
        let mut metadata = Self::default();
        for (path, executable) in files {
            let library = is_shared_library(path);
            if !executable && !library {
                continue;
            }
            if !is_payload_path(path) {
                continue;
            }
            if executable {
                metadata.executables.push(path.to_path_buf());
            }
            if library {
                metadata.shared_libraries.push(path.to_path_buf());
            }
        }
        metadata
    }

    /// Return whether the wheel has any metadata to persist.
    pub fn is_empty(&self) -> bool {
        self.executables.is_empty() && self.shared_libraries.is_empty()
    }

    /// Read the metadata stored alongside an extracted wheel.
    pub fn read(archive: &Path) -> io::Result<Self> {
        let bytes = fs_err::read(archive.with_added_extension("metadata"))?;
        rmp_serde::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

/// A payload path must stay within the wheel and outside any `.dist-info` directory.
pub(crate) fn is_payload_path(path: &Path) -> bool {
    path.file_name().is_some()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        && !path.ancestors().skip(1).any(|parent| {
            parent
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dist-info"))
        })
}

/// Recognize native libraries, including versioned Unix shared objects like `libfoo.so.1`.
fn is_shared_library(mut path: &Path) -> bool {
    if path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("dylib")
            || extension.eq_ignore_ascii_case("dll")
            || extension.eq_ignore_ascii_case("pyd")
    }) {
        return true;
    }

    // Strip only numeric version components so that e.g. `lib.so.txt` stays private.
    while let (Some(stem), Some(extension)) = (path.file_stem(), path.extension()) {
        if extension.eq_ignore_ascii_case("so") {
            return true;
        }
        if extension.is_empty() || !extension.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            break;
        }
        path = Path::new(stem);
    }
    false
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{is_payload_path, is_shared_library};

    #[test]
    fn wheel_binary_paths() {
        assert!(is_shared_library(Path::new("pkg/native.so.1.2")));
        assert!(!is_shared_library(Path::new("pkg/native.so.txt")));
        assert!(!is_payload_path(Path::new(
            "pkg/nested.DIST-INFO/ignored.so"
        )));
        assert!(!is_payload_path(Path::new("../escape.so")));
        assert!(!is_payload_path(Path::new("/escape.so")));
    }
}
