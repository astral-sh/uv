use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use fs_err as fs;
use itertools::Itertools;
use rustc_hash::FxHashMap;
use tracing::{debug, instrument};

use uv_distribution_filename::WheelFilename;
use uv_fs::Simplified;
use uv_fs::link::{CopyLocks, LinkOptions, OnExistingDirectory, link_dir, try_hardlink_atomic};
use uv_preview::{Preview, PreviewFeature};
use uv_warnings::warn_user;

use crate::Error;
use crate::wheel::ValidatedWheel;

pub use uv_fs::link::LinkMode;

/// Top-level names in site-packages mapped to the wheel and source path for each provider.
type InstalledPaths = FxHashMap<PathBuf, BTreeSet<(WheelFilename, PathBuf)>>;

/// Shared state for concurrent wheel installations.
#[derive(Debug, Default)]
pub struct InstallState {
    /// Directory-level locks to prevent concurrent write corruption.
    locks: CopyLocks,
    /// Track installed paths only when module conflict detection is enabled.
    site_packages_paths: Option<Mutex<InstalledPaths>>,
    /// Cached lists of executable and native library paths, keyed by archive ID.
    wheel_binaries: Option<PathBuf>,
}

impl InstallState {
    /// Create a new `InstallState` with the given preview settings.
    pub fn new(preview: Preview) -> Self {
        Self {
            locks: CopyLocks::default(),
            site_packages_paths: preview
                .is_enabled(PreviewFeature::DetectModuleConflicts)
                .then(Mutex::default),
            wheel_binaries: None,
        }
    }

    /// Set the directory containing the binary paths for each cached wheel.
    #[must_use]
    pub fn with_wheel_binaries(mut self, directory: PathBuf) -> Self {
        self.wheel_binaries = Some(directory);
        self
    }

    /// Get the underlying copy locks for use with [`uv_fs::link::link_dir`] functions.
    fn copy_locks(&self) -> &CopyLocks {
        &self.locks
    }

    /// Register top-level paths before linking, as macOS can clone a whole
    /// directory without visiting its contents.
    fn register_installed_paths(
        &self,
        wheel: &Path,
        filename: &WheelFilename,
    ) -> Result<(), Error> {
        let Some(paths) = &self.site_packages_paths else {
            return Ok(());
        };
        debug_assert!(wheel.is_absolute());
        for entry in fs::read_dir(wheel)? {
            let entry = entry?;
            paths
                .lock()
                .unwrap()
                .entry(PathBuf::from(entry.file_name()))
                .or_default()
                .insert((filename.clone(), entry.path()));
        }
        Ok(())
    }

    /// Warn when the same file with different contents exists in multiple packages.
    ///
    /// The intent is to detect different variants of the same package installed over each other,
    /// or different packages using the same top-level module name, which cause non-deterministic
    /// failures only surfacing at runtime. See <https://github.com/astral-sh/uv/pull/13437> for a
    /// list of cases.
    ///
    /// The check has some false negatives. It is rather too lenient than too strict, and includes
    /// support for namespace packages that include the same `__init__.py` file, e.g., gpu-a and
    /// gpu-b both including the same `gpu/__init__.py`.
    ///
    /// We assume that all wheels of a package have the same module(s), so a conflict between
    /// installing two unpacked wheels is a conflict between two packages.
    ///
    /// # Performance
    ///
    /// When there are no namespace packages, this method only iterates over the top-level paths.
    ///
    /// When there are namespace packages, we only traverse into directories shared by at least two
    /// packages. For example, for namespace packages gpu-a, gpu-b, and gpu-c with
    /// `gpu/a/__init__.py`, `gpu/b/__init__.py`, and `gpu/c/__init__.py` respectively, we only
    /// need to read the `gpu` directory. If there is a deeper shared directory, we only recurse
    /// down to this directory. As packages without conflicts generally do not share many
    /// directories, we do not recurse far.
    ///
    /// For each directory, we analyze all packages sharing the directory at the same time, reading
    /// the directory in each unpacked wheel only once. Effectively, we perform a parallel directory
    /// walk with early exit.
    ///
    /// We avoid reading the actual file contents and assume they are the same when their file
    /// length matches. This also excludes the same empty `__init__.py` files being reported as
    /// conflicting.
    pub fn warn_package_conflicts(self) -> Result<(), io::Error> {
        let Some(paths) = self.site_packages_paths else {
            return Ok(());
        };
        let paths = paths.into_inner().unwrap();
        for (relative, wheels) in &paths {
            // Fast path: Only one package is using this module name, no conflicts.
            let mut wheel_iter = wheels.iter();
            let Some(first_wheel) = wheel_iter.next() else {
                debug_assert!(false, "at least one wheel");
                continue;
            };
            if wheel_iter.next().is_none() {
                continue;
            }

            // TODO(konsti): This assumes a path is either a file or a directory in all wheels.
            let file_type = fs_err::metadata(&first_wheel.1)?.file_type();
            if file_type.is_file() {
                // Handle conflicts between files directly in site-packages without a module
                // directory enclosing them.
                let files: BTreeSet<(&WheelFilename, u64)> = wheels
                    .iter()
                    .map(|(wheel, absolute)| Ok((wheel, absolute.metadata()?.len())))
                    .collect::<Result<_, io::Error>>()?;
                Self::warn_file_conflict(relative, &files);
            } else if file_type.is_dir() {
                // Don't early return if the method returns true, so we show warnings for each
                // top-level module.
                Self::warn_directory_conflict(relative, wheels)?;
            } else {
                // We don't expect any other file type, but it's ok if this check has false
                // negatives.
            }
        }

        Ok(())
    }

    /// Analyze a directory for conflicts.
    ///
    /// If there are any non-identical files (checked by size) included in more than one wheel,
    /// report this file and return.
    ///
    /// If there are any directories included in more than one wheel, recurse to analyze whether
    /// the directories contain conflicting files.
    ///
    /// Returns `true` if a warning was emitted.
    fn warn_directory_conflict(
        directory: &Path,
        wheels: &BTreeSet<(WheelFilename, PathBuf)>,
    ) -> Result<bool, io::Error> {
        // The files in the directory, as paths relative to the site-packages, with their origin and
        // size.
        let mut files: BTreeMap<PathBuf, BTreeSet<(&WheelFilename, u64)>> = BTreeMap::default();
        // The directories in the directory, as paths relative to the site-packages, with their
        // origin and absolute path.
        let mut subdirectories: BTreeMap<PathBuf, BTreeSet<(WheelFilename, PathBuf)>> =
            BTreeMap::default();

        // Read the shared directory in each unpacked wheel.
        for (wheel, absolute) in wheels {
            for dir_entry in fs_err::read_dir(absolute)? {
                let dir_entry = dir_entry?;
                let relative = directory.join(dir_entry.file_name());
                let file_type = dir_entry.file_type()?;
                if file_type.is_file() {
                    files
                        .entry(relative)
                        .or_default()
                        .insert((wheel, dir_entry.metadata()?.len()));
                } else if file_type.is_dir() {
                    subdirectories
                        .entry(relative)
                        .or_default()
                        .insert((wheel.clone(), dir_entry.path()));
                } else {
                    // We don't expect any other file type, but it's ok if this check has false
                    // negatives.
                }
            }
        }

        for (file, file_wheels) in files {
            if Self::warn_file_conflict(&file, &file_wheels) {
                return Ok(true);
            }
        }

        for (subdirectory, subdirectory_wheels) in subdirectories {
            if subdirectory_wheels.len() == 1 {
                continue;
            }
            // If there are directories shared between multiple wheels, recurse to check them
            // for shared files.
            if Self::warn_directory_conflict(&subdirectory, &subdirectory_wheels)? {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Check if all files are the same size, if so assume they are identical.
    ///
    /// It's unlikely that two modules overlap with different contents but their files all have
    /// the same length, so we use this heuristic in this performance critical path to avoid
    /// reading potentially large files.
    fn warn_file_conflict(file: &Path, file_wheels: &BTreeSet<(&WheelFilename, u64)>) -> bool {
        let Some((_, file_len)) = file_wheels.first() else {
            debug_assert!(false, "Always at least one element");
            return false;
        };
        if !file_wheels
            .iter()
            .any(|(_, file_len_other)| file_len_other != file_len)
        {
            return false;
        }

        let packages = file_wheels
            .iter()
            .map(|(wheel, _)| format!("- {} ({wheel})", wheel.name))
            .join("\n");
        warn_user!(
            "The file `{}` is provided by more than one package, \
            which causes an install race condition and can result in a broken module. \
            Packages containing the file:\n{}",
            file.user_display(),
            packages
        );

        // Assumption: There is generally two packages that have a conflict. The output is
        // more helpful with a single message that calls out the packages
        // rather than being comprehensive about the conflicting files.
        true
    }
}

/// Extract a wheel by linking all of its files into site packages.
#[instrument(skip_all)]
pub(crate) fn link_wheel_files(
    link_mode: Option<LinkMode>,
    site_packages: impl AsRef<Path>,
    wheel: &ValidatedWheel<'_>,
    state: &InstallState,
    filename: &WheelFilename,
) -> Result<(), Error> {
    let wheel = wheel.as_path();
    let site_packages = site_packages.as_ref();
    state.register_installed_paths(wheel, filename)?;

    // The `RECORD` file is modified during installation, so it needs a real
    // copy rather than a link back to the cache.
    let options = LinkOptions::new(link_mode.unwrap_or_default())
        .with_mutable_copy_filter(|p: &Path| p.ends_with("RECORD"))
        .with_copy_locks(state.copy_locks())
        .with_on_existing_directory(OnExistingDirectory::Merge);
    let used_link_mode = link_dir(wheel, site_packages, &options)?;

    if used_link_mode == LinkMode::Clone {
        // On macOS, clonefile can clone a whole directory in one call. Use the paths
        // recorded at extraction time so we don't have to walk the cloned tree.
        if link_mode.is_none()
            && let Some(directory) = &state.wheel_binaries
            && let Some(id) = wheel.file_name()
        {
            hardlink_binary_files(wheel, site_packages, &directory.join(id))?;
        }

        // The directory mtime is not updated when cloning and the mtime is
        // used by CPython's import mechanisms to determine if it should look
        // for new packages in a directory. Force an update so packages are
        // importable without manual cache invalidation.
        //
        // <https://github.com/python/cpython/blob/8336cb2b6f428246803b02a4e97fce49d0bb1e09/Lib/importlib/_bootstrap_external.py#L1601>
        update_site_packages_mtime(site_packages);
    }

    Ok(())
}

/// Share executable and native-library inodes while leaving ordinary files cloned.
fn hardlink_binary_files(wheel: &Path, site_packages: &Path, manifest: &Path) -> io::Result<()> {
    // Wheels without binaries and older cache entries have no manifest.
    let Ok(bytes) = fs::read(manifest) else {
        return Ok(());
    };
    let Ok(paths) = serde_json::from_slice::<Vec<PathBuf>>(&bytes) else {
        debug!(
            "Ignoring invalid wheel binary paths in `{}`",
            manifest.display()
        );
        return Ok(());
    };

    for relative in paths {
        if !is_payload_path(&relative) {
            continue;
        }
        let source = wheel.join(&relative);
        if !try_hardlink_atomic(&source, &site_packages.join(relative))? {
            debug!(
                "Could not hardlink `{}`, keeping the clone",
                source.display()
            );
        }
    }
    Ok(())
}

/// Whether to record this extracted file for hardlinking after a directory clone.
pub fn is_wheel_binary(path: &Path, executable: bool) -> bool {
    (executable || is_shared_library(path)) && is_payload_path(path)
}

/// Only link relative paths within the wheel, keeping installer metadata private.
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

/// Update the mtime of the site-packages directory to the current time.
fn update_site_packages_mtime(site_packages: &Path) {
    let now = SystemTime::now();
    match fs::File::open(site_packages) {
        Ok(dir) => {
            if let Err(err) = dir.set_modified(now) {
                debug!(
                    "Failed to update mtime for `{}`: {err}",
                    site_packages.display()
                );
            }
        }
        Err(err) => debug!(
            "Failed to open `{}` to update mtime: {err}",
            site_packages.display()
        ),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use anyhow::Result;
    use assert_fs::prelude::*;

    use uv_fs::is_same_file_allow_missing;
    use uv_fs::link::{LinkMode, LinkOptions, link_dir};

    use super::{hardlink_binary_files, is_wheel_binary};

    #[test]
    fn wheel_binary_paths() {
        let binary = |path: &str| is_wheel_binary(Path::new(path), false);
        assert!(binary("pkg/native.so.1.2"));
        assert!(!binary("pkg/native.so.txt"));
        assert!(!binary("pkg/nested.DIST-INFO/ignored.so"));
        assert!(!binary("../escape.so"));
        assert!(!binary("/escape.so"));
    }

    /// Only listed payloads should share inodes, even if other files look like binaries.
    #[test]
    fn hardlink_binaries_after_directory_clone() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let wheel = temp.child("wheel");
        let installed = temp.child("site-packages");
        let library = "pkg/native.so.1.2";
        let unlisted = "pkg/unlisted.so";
        let metadata = "pkg-1.DIST-INFO/ignored.so";
        wheel.child(library).touch()?;
        wheel.child(unlisted).touch()?;
        wheel.child(metadata).touch()?;

        // A copy gives each file a distinct inode even on filesystems without reflinks.
        link_dir(
            wheel.path(),
            installed.path(),
            &LinkOptions::new(LinkMode::Copy),
        )?;
        let shared =
            |path: &str| is_same_file_allow_missing(&wheel.join(path), &installed.join(path));
        // Older cache entries have no manifest.
        let manifest = temp.child("manifest");
        hardlink_binary_files(wheel.path(), installed.path(), manifest.path())?;
        assert_eq!(shared(library), Some(false));

        manifest.write_binary(&serde_json::to_vec(&[library, metadata])?)?;
        hardlink_binary_files(wheel.path(), installed.path(), manifest.path())?;
        assert_eq!(shared(library), Some(true));
        assert_eq!(shared(unlisted), Some(false));
        assert_eq!(shared(metadata), Some(false));
        Ok(())
    }
}
