use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::FileType;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use fs_err as fs;
use itertools::Itertools;
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{debug, instrument};

use uv_distribution_filename::WheelFilename;
use uv_fs::Simplified;
use uv_fs::link::{
    CopyLocks, FileLinker, LinkAction, LinkOptions, LinkOrder, LinkPolicy, OnExistingDirectory,
    link_dir, try_hardlink_atomic,
};
use uv_preview::{Preview, PreviewFeature};
use uv_warnings::warn_user;

use crate::wheel::DistInfoName;
use crate::{ArchiveFileMetadata, Error};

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
    /// Hardlink binary payloads after cloning a wheel in the default link mode.
    hardlink_binaries: bool,
    /// Directory containing optional wheel metadata keyed by archive ID.
    archive_metadata: Option<PathBuf>,
}

impl InstallState {
    /// Create a new `InstallState` with the given preview settings.
    pub fn new(preview: Preview) -> Self {
        Self {
            locks: CopyLocks::default(),
            site_packages_paths: preview
                .is_enabled(PreviewFeature::DetectModuleConflicts)
                .then(Mutex::default),
            hardlink_binaries: preview.is_enabled(PreviewFeature::HardlinkBinaries),
            archive_metadata: None,
        }
    }

    /// Set the directory containing metadata for cached archives.
    #[must_use]
    pub fn with_archive_metadata(mut self, directory: PathBuf) -> Self {
        self.archive_metadata = Some(directory);
        self
    }

    /// Look up the wheel's file metadata by archive ID.
    fn archive_file_metadata(&self, wheel: &Path) -> Option<ArchiveFileMetadata> {
        let path = self.archive_metadata.as_ref()?.join(wheel.file_name()?);
        match ArchiveFileMetadata::read_from(&path) {
            Ok(metadata) => metadata,
            Err(err) => {
                debug!(
                    "Ignoring unreadable archive metadata for `{}`: {err}",
                    wheel.display()
                );
                None
            }
        }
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
        exclude: Option<&Path>,
    ) -> Result<(), Error> {
        let Some(paths) = &self.site_packages_paths else {
            return Ok(());
        };
        debug_assert!(wheel.is_absolute());
        for entry in fs::read_dir(wheel)? {
            let entry = entry?;
            if exclude.is_some_and(|name| name == Path::new(&entry.file_name())) {
                continue;
            }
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
            // A single wheel can provide the same path at its root and in a library directory.
            let mut wheel_iter = wheels.iter();
            let Some((first_wheel, first_path)) = wheel_iter.next() else {
                debug_assert!(false, "at least one wheel");
                continue;
            };
            if wheel_iter.all(|(wheel, _)| wheel == first_wheel) {
                continue;
            }

            // TODO(konsti): This assumes a path is either a file or a directory in all wheels.
            let file_type = fs_err::metadata(first_path)?.file_type();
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

        for (subdirectory, providers) in subdirectories {
            if providers.iter().map(|(wheel, _)| wheel).all_equal() {
                continue;
            }
            // If there are directories shared between multiple wheels, recurse to check them
            // for shared files.
            if Self::warn_directory_conflict(&subdirectory, &providers)? {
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
        if file_wheels.iter().map(|(_, size)| size).all_equal()
            || file_wheels.iter().map(|(wheel, _)| wheel).all_equal()
        {
            return false;
        }

        let packages = file_wheels
            .iter()
            .map(|(wheel, _)| wheel)
            .dedup()
            .map(|wheel| format!("- {} ({wheel})", wheel.name))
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

/// Wheels with a .data directory require a pause between the ordinary files and
/// the startup hooks so the installer can link additional importable modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkPhase<'a> {
    All,
    Ordinary(&'a Path),
    Hooks,
}

struct WheelLinkPolicy<'a> {
    dist_info_name: &'a Path,
    phase: LinkPhase<'a>,
}

/// Whether Python runs this entry when it appears directly in site-packages.
pub(crate) fn is_startup_hook(name: &Path, is_dir: bool) -> bool {
    let is_customization = |module: &OsStr| module == "sitecustomize" || module == "usercustomize";
    if is_dir {
        return is_customization(name.as_os_str());
    }
    match name.extension().and_then(OsStr::to_str) {
        Some("pth" | "start") => true,
        Some(ext) if ext.eq_ignore_ascii_case("py") || ext.eq_ignore_ascii_case("pyc") => {
            name.file_stem().is_some_and(is_customization)
        }
        // Extension modules can carry an ABI tag, e.g. sitecustomize.abi3.so.
        Some(ext) if ext.eq_ignore_ascii_case("so") || ext.eq_ignore_ascii_case("pyd") => {
            name.file_prefix().is_some_and(is_customization)
        }
        _ => false,
    }
}

impl WheelLinkPolicy<'_> {
    fn link_order(&self, name: &Path, is_dir: bool) -> LinkOrder {
        if is_startup_hook(name, is_dir) {
            return match self.phase {
                LinkPhase::Ordinary(_) => LinkOrder::Skip,
                LinkPhase::All => LinkOrder::Deferred,
                LinkPhase::Hooks => LinkOrder::Serial,
            };
        }
        if self.phase == LinkPhase::Hooks {
            return LinkOrder::Skip;
        }
        if !is_dir {
            return LinkOrder::Serial;
        }
        // For a split install the caller handles both trees directly from the cache.
        if let LinkPhase::Ordinary(data_dir) = self.phase
            && (name == data_dir || name == self.dist_info_name)
        {
            LinkOrder::Skip
        } else if name == self.dist_info_name {
            LinkOrder::Last
        } else if name
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("egg-info"))
        {
            LinkOrder::Serial
        } else {
            LinkOrder::Parallel
        }
    }
}

impl LinkPolicy for WheelLinkPolicy<'_> {
    fn can_clone_root(&self) -> bool {
        self.phase == LinkPhase::All
    }

    fn order(&self, name: &Path, file_type: FileType) -> LinkOrder {
        self.link_order(name, file_type.is_dir())
    }

    fn action(&self, path: &Path) -> LinkAction {
        // We rewrite RECORD during installation, so it must be independent of the cache.
        if path.ends_with("RECORD") {
            LinkAction::Copy
        } else {
            LinkAction::Default
        }
    }
}

/// Link the wheel root and files whose destinations are selected by the install scheme.
pub(crate) struct WheelLinker<'a> {
    wheel: &'a Path,
    dist_info: &'a DistInfoName,
    filename: &'a WheelFilename,
    state: &'a InstallState,
    mode: LinkMode,
    files: FileLinker<'a>,
    binaries: FxHashSet<PathBuf>,
}

impl<'a> WheelLinker<'a> {
    pub(crate) fn new(
        wheel: &'a Path,
        dist_info: &'a DistInfoName,
        filename: &'a WheelFilename,
        state: &'a InstallState,
        link_mode: Option<LinkMode>,
    ) -> Self {
        let mode = link_mode.unwrap_or_default();
        let options = LinkOptions::new(mode)
            .with_copy_locks(state.copy_locks())
            .with_on_existing_directory(OnExistingDirectory::Merge);
        // The binary preview is opt-in and only applies to implicit clones. Keep
        // archive paths so files under .data can use their actual destinations.
        let binaries = if mode == LinkMode::Clone
            && link_mode.is_none()
            && state.hardlink_binaries
            && let Some(metadata) = state.archive_file_metadata(wheel)
        {
            metadata.binary_paths().map(Path::to_path_buf).collect()
        } else {
            FxHashSet::default()
        };
        Self {
            wheel,
            dist_info,
            filename,
            state,
            mode,
            files: FileLinker::new(options),
            binaries,
        }
    }

    #[instrument(skip_all)]
    pub(crate) fn link_root(
        &self,
        site_packages: &Path,
        phase: LinkPhase<'_>,
    ) -> Result<(), Error> {
        let policy = WheelLinkPolicy {
            dist_info_name: self.dist_info.as_path(),
            phase,
        };
        let wheel = self.wheel;
        match phase {
            LinkPhase::All => self
                .state
                .register_installed_paths(wheel, self.filename, None)?,
            LinkPhase::Ordinary(data_dir) => {
                self.state
                    .register_installed_paths(wheel, self.filename, Some(data_dir))?;
            }
            LinkPhase::Hooks => {}
        }
        let options = LinkOptions::new(self.mode)
            .with_policy(&policy)
            .with_copy_locks(self.state.copy_locks())
            .with_on_existing_directory(OnExistingDirectory::Merge);
        if link_dir(wheel, site_packages, &options)? == LinkMode::Clone {
            for relative in &self.binaries {
                // A hardlink can create the target even if this pass skipped it.
                let mut components = relative.iter();
                if let Some(name) = components.next()
                    && policy.link_order(Path::new(name), components.next().is_some())
                        != LinkOrder::Skip
                {
                    hardlink_binary(&wheel.join(relative), &site_packages.join(relative));
                }
            }
            // CPython uses directory mtimes to invalidate its import caches.
            update_site_packages_mtime(site_packages);
        }
        Ok(())
    }

    pub(crate) fn register_library(&self, source: &Path) -> Result<(), Error> {
        self.state
            .register_installed_paths(source, self.filename, None)
    }

    pub(crate) fn link_file(&mut self, source: &Path, destination: &Path) -> Result<(), Error> {
        if self.files.link(source, destination)? == LinkMode::Clone
            && !self.binaries.is_empty()
            && let Ok(relative) = source.strip_prefix(self.wheel)
            && self.binaries.contains(relative)
        {
            hardlink_binary(source, destination);
        }
        Ok(())
    }
}

fn hardlink_binary(source: &Path, destination: &Path) {
    match try_hardlink_atomic(source, destination) {
        Ok(true) => {}
        Ok(false) => debug!(
            "Could not hardlink `{}`, keeping the clone",
            source.display()
        ),
        Err(err) => debug!(
            "Could not replace the clone of `{}` with a hardlink: {err}",
            source.display()
        ),
    }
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
