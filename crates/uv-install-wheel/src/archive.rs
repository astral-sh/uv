use std::io;
use std::path::{Component, Path, PathBuf};

use itertools::Itertools;
use serde::{Deserialize, Serialize};

use uv_fs::write_atomic;

/// Relative paths recorded when a wheel is extracted into the archive cache.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveFileMetadata {
    /// Wheel payloads marked executable.
    executables: Vec<PathBuf>,
    /// Native libraries, including those marked executable.
    shared_libraries: Vec<PathBuf>,
}

impl ArchiveFileMetadata {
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

    /// Return each binary payload once, even if a shared library is executable.
    pub fn binary_paths(&self) -> impl Iterator<Item = &Path> {
        self.executables
            .iter()
            .chain(&self.shared_libraries)
            .map(PathBuf::as_path)
            .filter(|path| is_payload_path(path))
            .unique()
    }

    /// Read the cached metadata, if present. Older entries and wheels without binaries omit it.
    pub fn read_from(path: &Path) -> io::Result<Option<Self>> {
        match fs_err::read(path) {
            Ok(bytes) => rmp_serde::from_slice(&bytes)
                .map(Some)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Write the file metadata for an extracted wheel to the cache.
    pub async fn write_to(&self, path: &Path) -> io::Result<()> {
        let bytes = rmp_serde::to_vec_named(self)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        write_atomic(path, bytes).await
    }
}

/// A payload path must stay within the wheel and outside any `.dist-info` directory.
fn is_payload_path(path: &Path) -> bool {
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
    use std::path::{Path, PathBuf};

    use super::ArchiveFileMetadata;

    #[test]
    fn cached_binary_paths() {
        let metadata = ArchiveFileMetadata {
            executables: vec!["pkg/tool".into(), "pkg/native.so".into()],
            shared_libraries: vec![
                "pkg/native.so".into(),
                "pkg/plain.so".into(),
                "../escape.so".into(),
                "/escape.so".into(),
                "pkg.dist-info/ignored.so".into(),
            ],
        };
        assert_eq!(
            metadata.binary_paths().collect::<Vec<_>>(),
            ["pkg/tool", "pkg/native.so", "pkg/plain.so"].map(Path::new)
        );
    }

    #[test]
    fn wheel_binary_paths() {
        let metadata = ArchiveFileMetadata::from_files([
            (Path::new("pkg/tool"), true),
            (Path::new("pkg/native.so.1.2"), true),
            (Path::new("pkg/plain.so"), false),
            (Path::new("pkg/native.so.txt"), false),
            (Path::new("pkg/nested.DIST-INFO/ignored.so"), true),
        ]);
        assert_eq!(
            metadata.executables,
            ["pkg/tool", "pkg/native.so.1.2"].map(PathBuf::from)
        );
        assert_eq!(
            metadata.shared_libraries,
            ["pkg/native.so.1.2", "pkg/plain.so"].map(PathBuf::from)
        );
    }
}
