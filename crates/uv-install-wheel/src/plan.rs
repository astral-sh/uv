//! Plan wheel installation from the unpacked archive before writing to the environment.

use std::ffi::OsStr;
use std::fs::FileType;
use std::io;
use std::path::{Path, PathBuf};

use fs_err as fs;
use rustc_hash::{FxHashMap, FxHashSet};
use walkdir::WalkDir;

use uv_distribution_filename::WheelFilename;
use uv_fs::link::{LinkAction, LinkOrder, LinkPolicy};
use uv_fs::{Simplified, is_same_file_allow_missing, relative_to};
use uv_normalize::PackageName;

use crate::linker::{InstallState, WheelLinker};
use crate::record::{InstalledRecord, RecordEntry};
use crate::wheel::{
    DistInfoName, ValidatedScript, install_script, validate_data_script_destination,
    write_script_entrypoints,
};
use crate::{Error, FormatError, Layout};

/// The root pass handles ordinary packages. Each list below runs in order,
/// with generated launchers between metadata and the remaining wheel data.
pub(crate) struct InstallPlan<'a> {
    wheel: &'a Path,
    layout: &'a Layout,
    site_packages: &'a Path,
    root: WheelRoot<'a>,
    data_dir: Option<PathBuf>,
    entry_points: &'a [ValidatedScript<'a>],
    library_roots: Vec<PathBuf>,
    libraries: Vec<Step>,
    hooks: Vec<Step>,
    metadata: Vec<Step>,
    remaining: Vec<Step>,
}

/// Each top-level tree is installed as a unit, including customization packages.
enum Phase {
    Library,
    Hook,
    Metadata,
    Data,
}

enum Step {
    Directory(PathBuf),
    Link(PlannedFile),
    CheckManifest(PlannedFile),
    Script(PlannedFile),
    // Root hooks already have rows. Unlisted wheel signatures never get one.
    LinkWithoutRow { source: PathBuf, target: PathBuf },
}

struct PlannedFile {
    source: PathBuf,
    target: PathBuf,
    record: RecordEntry,
}

impl<'a> InstallPlan<'a> {
    pub(crate) fn new(
        wheel: &'a Path,
        layout: &'a Layout,
        site_packages: &'a Path,
        dist_info: &'a DistInfoName,
        name: &PackageName,
        entry_points: &'a [ValidatedScript<'a>],
        record: &mut InstalledRecord,
    ) -> Result<Self, Error> {
        let mut plan = Self {
            wheel,
            layout,
            site_packages,
            entry_points,
            root: WheelRoot {
                dist_info,
                excluded: FxHashSet::default(),
            },
            data_dir: None,
            library_roots: Vec::new(),
            libraries: Vec::new(),
            hooks: Vec::new(),
            metadata: Vec::new(),
            remaining: Vec::new(),
        };
        let data_dir = dist_info.as_path().with_extension("data");
        match fs::symlink_metadata(wheel.join(&data_dir)) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(FormatError::WheelDataNotDirectory(data_dir).into());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(plan),
            Err(err) => return Err(err.into()),
        }

        // Root hooks must precede library hooks, which can import modules
        // from paths added to sys.path by a top-level .pth file.
        let data_dir = plan.plan_root(data_dir)?;
        let metadata = dist_info.as_path();
        let mut pending = record.take_pending(&data_dir, metadata);
        // Spreading .data can overwrite files from the archive's own .dist-info.
        plan.plan_tree(
            &wheel.join(metadata),
            &site_packages.join(metadata),
            &mut pending,
        )?;
        let scheme = &layout.scheme;
        let mut scripts = None;
        for entry in fs::read_dir(wheel.join(&data_dir))? {
            let entry = entry?;
            let source = entry.path();
            if !entry.file_type()?.is_dir() {
                return Err(
                    FormatError::WheelDataNotDirectory(data_dir.join(entry.file_name())).into(),
                );
            }
            let destination = match entry.file_name().to_str() {
                Some("purelib") => scheme.purelib.clone(),
                Some("platlib") => scheme.platlib.clone(),
                Some("data") => scheme.data.clone(),
                Some("headers") => scheme.include.join(name.as_str()),
                Some("scripts") => {
                    scripts = Some(source);
                    continue;
                }
                _ => return Err(FormatError::UnknownWheelDataType(entry.file_name()).into()),
            };
            plan.plan_tree(&source, &destination, &mut pending)?;
        }
        plan.root.excluded.insert(data_dir.clone());
        plan.root.excluded.insert(metadata.to_path_buf());
        plan.data_dir = Some(data_dir);
        plan.check_library_conflicts()?;
        if let Some(scripts) = scripts {
            plan.plan_scripts(&scripts, &mut pending)?;
        }
        Ok(plan)
    }

    /// Visit just the root entries and startup hook subtrees. Use the spelling
    /// of the data directory from the wheel on case-insensitive filesystems.
    fn plan_root(&mut self, expected: PathBuf) -> Result<PathBuf, Error> {
        let mut data_dir = None;
        let mut entries = WalkDir::new(self.wheel)
            .min_depth(1)
            .follow_root_links(true)
            .into_iter();
        while let Some(entry) = entries.next() {
            let entry = entry?;
            let is_dir = entry.file_type().is_dir();
            let relative = entry.path().strip_prefix(self.wheel).expect("wheel entry");
            if entry.depth() == 1 {
                if relative == expected
                    || (data_dir.is_none()
                        && entry.file_name().eq_ignore_ascii_case(expected.as_os_str()))
                {
                    data_dir = Some(relative.to_path_buf());
                }
                if !is_startup_hook(relative, is_dir) {
                    if is_dir {
                        entries.skip_current_dir();
                    }
                    continue;
                }
                self.root.excluded.insert(relative.to_path_buf());
            }
            let target = self.site_packages.join(relative);
            self.hooks.push(if is_dir {
                Step::Directory(target)
            } else {
                Step::LinkWithoutRow {
                    source: entry.into_path(),
                    target,
                }
            });
        }
        Ok(data_dir.unwrap_or(expected))
    }

    /// With --target the data directory itself is importable. A virtual
    /// environment can also expose site-packages through aliases like lib64.
    fn library_root(&self, target: &Path) -> Option<&'a Path> {
        let scheme = &self.layout.scheme;
        // Use the wheel root's spelling when purelib and platlib are aliases.
        // We compare planned destinations by path before the files exist.
        if same_directory(target, self.site_packages) {
            return Some(self.site_packages);
        }
        let other = if self.site_packages == scheme.purelib {
            &scheme.platlib
        } else {
            &scheme.purelib
        };
        (other != self.site_packages && same_directory(target, other)).then_some(other)
    }

    fn plan_tree(
        &mut self,
        source: &Path,
        destination: &Path,
        pending: &mut FxHashMap<PathBuf, RecordEntry>,
    ) -> Result<(), Error> {
        let metadata = self.root.dist_info.as_path();
        let archive_metadata = source == self.wheel.join(metadata);
        let dist_info = self.site_packages.join(metadata);
        let manifest = dist_info.join("RECORD");
        let library = if archive_metadata {
            None
        } else {
            self.library_root(destination)
        };
        let destination = library.unwrap_or(destination);
        if library.is_some() {
            self.library_roots.push(source.to_path_buf());
            check_destination(destination, true)?;
            self.libraries
                .push(Step::Directory(destination.to_path_buf()));
        } else if !archive_metadata {
            self.remaining
                .push(Step::Directory(destination.to_path_buf()));
        }

        let mut phase = Phase::Data;
        let mut missing = None;
        let mut entries = WalkDir::new(source)
            .min_depth(1)
            .follow_root_links(false)
            .into_iter();
        while let Some(entry) = entries.next() {
            let entry = entry?;
            let relative = entry
                .path()
                .strip_prefix(source)
                .expect("walkdir starts with root");
            let target = destination.join(relative);
            let is_dir = entry.file_type().is_dir();
            if !archive_metadata
                && library.is_none()
                && is_dir
                && let Some(root) = self.library_root(&target)
            {
                entries.skip_current_dir();
                self.plan_tree(entry.path(), root, pending)?;
                continue;
            }

            // Even an empty .dist-info directory makes a package visible to installers.
            if entry.depth() == 1 {
                phase = if archive_metadata
                    || target
                        .as_os_str()
                        .eq_ignore_ascii_case(dist_info.as_os_str())
                    || (is_dir && same_directory(&target, &dist_info))
                {
                    Phase::Metadata
                } else if library.is_none() {
                    Phase::Data
                } else if is_startup_hook(relative, is_dir) {
                    Phase::Hook
                } else {
                    Phase::Library
                };
            }

            // Only a file may be superseded by the generated RECORD.
            if target == manifest {
                if is_dir {
                    return Err(FormatError::WheelRecordNotFile(metadata.join("RECORD")).into());
                }
                continue;
            }

            // Check for obstructions before publishing any ordinary modules.
            // Children of a missing directory cannot be obstructed.
            if let Phase::Library = phase
                && missing.is_none_or(|depth| entry.depth() <= depth)
            {
                missing = check_destination(&target, is_dir)?.then_some(entry.depth());
            }

            let step = if is_dir {
                Step::Directory(target)
            } else if archive_metadata
                && matches!(relative.to_str(), Some("RECORD.jws" | "RECORD.p7s"))
                && !pending.contains_key(&metadata.join(relative))
            {
                Step::LinkWithoutRow {
                    source: entry.into_path(),
                    target,
                }
            } else {
                validate_data_script_destination(&target, &self.layout.scheme.scripts)?;
                let file = self.plan_file(entry.into_path(), target, pending)?;
                // A directory symlink or case-insensitive filesystem can give
                // RECORD another name. Check it after publishing the manifest.
                if !archive_metadata && may_alias_record(&file.target, &dist_info, &manifest) {
                    self.remaining.push(Step::CheckManifest(file));
                    continue;
                }
                Step::Link(file)
            };
            match phase {
                Phase::Library => self.libraries.push(step),
                Phase::Hook => self.hooks.push(step),
                Phase::Metadata => self.metadata.push(step),
                Phase::Data => self.remaining.push(step),
            }
        }
        Ok(())
    }

    fn plan_scripts(
        &mut self,
        source: &Path,
        pending: &mut FxHashMap<PathBuf, RecordEntry>,
    ) -> Result<(), Error> {
        let scripts = &self.layout.scheme.scripts;
        let mut create_dir = self.entry_points.is_empty();
        for file in fs::read_dir(source)? {
            let file = file?;
            let path = file.path();
            let name = file.file_name();
            let target = scripts.join(&name);
            validate_data_script_destination(&target, scripts)?;
            let file_type = file.file_type()?;
            if file_type.is_dir() {
                return Err(FormatError::ScriptDirectory(path).into());
            }
            if file_type.is_symlink() {
                let Ok(target) = path.canonicalize() else {
                    return Err(FormatError::BrokenScriptSymlink(path).into());
                };
                if target.is_dir() {
                    return Err(FormatError::ScriptDirectorySymlink { path, target }.into());
                }
            }
            // As in pip, generated launchers supersede bundled scripts.
            let name = name.to_string_lossy();
            let script_name = name
                .strip_suffix(".exe")
                .or_else(|| name.strip_suffix("-script.py"))
                .or_else(|| name.strip_suffix(".pya"))
                .unwrap_or(&name);
            if self
                .entry_points
                .iter()
                .any(|script| script.name() == script_name)
            {
                continue;
            }
            let file = self.plan_file(path, target, pending)?;
            if create_dir {
                self.remaining.push(Step::Directory(scripts.clone()));
                create_dir = false;
            }
            self.remaining.push(Step::Script(file));
        }
        Ok(())
    }

    fn plan_file(
        &self,
        source: PathBuf,
        target: PathBuf,
        pending: &mut FxHashMap<PathBuf, RecordEntry>,
    ) -> Result<PlannedFile, Error> {
        let relative = source
            .strip_prefix(self.wheel)
            .expect("source is a wheel member");
        let mut entry = pending
            .remove(relative)
            .or_else(|| {
                // RECORD retains the ZIP spelling of each directory. A case-insensitive
                // cache can unpack licenses/A and LICENSES/B into one directory.
                let metadata = self.root.dist_info.as_path();
                if !relative.starts_with(metadata) {
                    return None;
                }
                let parent = source.parent()?;
                let (_, entry) = pending
                    .extract_if(|path, _| {
                        path.starts_with(metadata)
                            && path.file_name() == relative.file_name()
                            && path.parent().is_some_and(|other| {
                                same_directory(parent, &self.wheel.join(other))
                            })
                    })
                    .next()?;
                Some(entry)
            })
            .ok_or_else(|| FormatError::RecordFile {
                relative: relative.to_path_buf(),
                absolute: source.clone(),
            })?;
        entry.path = relative_to(&target, self.site_packages)?
            .portable_display()
            .to_string();
        Ok(PlannedFile {
            source,
            target,
            record: entry,
        })
    }

    /// Reject a path that's both a file and a directory before linking the wheel.
    /// Each library tree includes its parent directories, so exact matches suffice.
    fn check_library_conflicts(&self) -> Result<(), Error> {
        if self.library_roots.is_empty() {
            return Ok(());
        }

        let mut targets = FxHashMap::default();
        for step in self.libraries.iter().chain(&self.hooks) {
            let (target, directory) = match step {
                Step::Directory(target) => (target, true),
                Step::LinkWithoutRow { target, .. } => (target, false),
                Step::Link(file) | Step::CheckManifest(file) | Step::Script(file) => {
                    (&file.target, false)
                }
            };
            if let Some(previous) = targets.insert(target.as_path(), directory)
                && previous != directory
            {
                return Err(FormatError::ConflictingWheelPaths(target.clone()).into());
            }
        }

        // Only descend into packages that the wheel also supplies via .data.
        let mut entries = WalkDir::new(self.wheel)
            .min_depth(1)
            .follow_root_links(true)
            .into_iter();
        while let Some(entry) = entries.next() {
            let entry = entry?;
            let relative = entry.path().strip_prefix(self.wheel).expect("wheel entry");
            let target = self.site_packages.join(relative);
            let directory = entry.file_type().is_dir();
            if self.root.includes(relative)
                && let Some(&planned) = targets.get(target.as_path())
            {
                if planned != directory {
                    return Err(FormatError::ConflictingWheelPaths(target).into());
                }
            } else if directory {
                entries.skip_current_dir();
            }
        }
        Ok(())
    }

    /// Only directories that contribute importable files participate in conflict detection.
    pub(crate) fn register(
        &self,
        state: &InstallState,
        filename: &WheelFilename,
    ) -> Result<(), Error> {
        state.register_installed_paths(self.wheel, filename, self.data_dir.as_deref())?;
        for source in &self.library_roots {
            state.register_installed_paths(source, filename, None)?;
        }
        Ok(())
    }

    pub(crate) fn install(
        self,
        linker: &mut WheelLinker<'_>,
        relocatable: bool,
        record: &mut InstalledRecord,
    ) -> Result<(), Error> {
        linker.link_root(self.site_packages, &self.root)?;
        let mut run = |steps: Vec<Step>, record: &mut InstalledRecord| {
            steps
                .into_iter()
                .try_for_each(|step| step.install(self.layout, relocatable, linker, record))
        };
        if self.data_dir.is_some() {
            run(self.libraries, record)?;
            run(self.hooks, record)?;
            record.begin_metadata()?;
            run(self.metadata, record)?;
            record.publish()?;
        }

        if !self.entry_points.is_empty() {
            fs::create_dir_all(&self.layout.scheme.scripts)?;
            write_script_entrypoints(
                self.layout,
                relocatable,
                self.site_packages,
                self.entry_points,
                &mut record.entries,
            )?;
        }
        run(self.remaining, record)
    }
}

impl Step {
    fn install(
        self,
        layout: &Layout,
        relocatable: bool,
        linker: &mut WheelLinker<'_>,
        record: &mut InstalledRecord,
    ) -> Result<(), Error> {
        match self {
            Self::Directory(target) => fs::create_dir_all(target)?,
            Self::LinkWithoutRow { source, target } => linker.link_file(&source, &target)?,
            Self::CheckManifest(ref file) if record.is_manifest(&file.target) => {}
            Self::Link(file) | Self::CheckManifest(file) => {
                linker.link_file(&file.source, &file.target)?;
                record.entries.push(file.record);
            }
            Self::Script(mut file) => {
                install_script(
                    layout,
                    relocatable,
                    &file.source,
                    &file.target,
                    &mut file.record,
                    linker,
                )?;
                record.entries.push(file.record);
            }
        }
        Ok(())
    }
}

/// Check for conflicting destination types and report whether a directory is missing.
/// Follow directory symlinks, but replace symlinks at file destinations.
fn check_destination(path: &Path, directory: bool) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(directory),
        Err(err) => return Err(err),
    };
    if directory && !(metadata.is_dir() || (metadata.is_symlink() && path.is_dir())) {
        return Err(io::Error::other(format!(
            "Expected a directory at `{}`",
            path.user_display()
        )));
    }
    if !directory && metadata.is_dir() {
        return Err(io::Error::other(format!(
            "Expected a file at `{}`",
            path.user_display()
        )));
    }
    Ok(false)
}

fn may_alias_record(target: &Path, dist_info: &Path, manifest: &Path) -> bool {
    let Some(name) = target.file_name() else {
        return false;
    };
    name.eq_ignore_ascii_case("RECORD")
        && (target
            .as_os_str()
            .eq_ignore_ascii_case(manifest.as_os_str())
            || target
                .parent()
                .is_some_and(|parent| same_directory(parent, dist_info)))
}

/// Avoid opening non-directories such as named pipes to check their identity.
fn same_directory(left: &Path, right: &Path) -> bool {
    left == right
        || (left.is_dir()
            && right.is_dir()
            && is_same_file_allow_missing(left, right) == Some(true))
}

/// The directory linker can process ordinary packages in parallel. When there
/// is wheel data, the plan installs hooks, metadata and data at their own destinations.
pub(crate) struct WheelRoot<'a> {
    dist_info: &'a DistInfoName,
    excluded: FxHashSet<PathBuf>,
}

impl WheelRoot<'_> {
    /// The binary hardlink optimization must honor the same exclusions as the directory walk.
    pub(crate) fn includes(&self, relative: &Path) -> bool {
        relative
            .iter()
            .next()
            .is_some_and(|name| !self.excluded.contains(Path::new(name)))
    }
}

impl LinkPolicy for WheelRoot<'_> {
    fn can_clone_root(&self) -> bool {
        self.excluded.is_empty()
    }

    fn order(&self, name: &Path, file_type: FileType) -> LinkOrder {
        if !self.includes(name) {
            LinkOrder::Skip
        } else if is_startup_hook(name, file_type.is_dir()) {
            LinkOrder::Deferred
        } else if name == self.dist_info.as_path() {
            LinkOrder::Last
        } else if !file_type.is_dir()
            || name
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("egg-info"))
        {
            LinkOrder::Serial
        } else {
            LinkOrder::Parallel
        }
    }

    fn action(&self, path: &Path) -> LinkAction {
        // RECORD must be independent of the cache because the installer rewrites it.
        if path.ends_with("RECORD") {
            LinkAction::Copy
        } else {
            LinkAction::Default
        }
    }
}

/// Whether Python runs this entry when it appears directly in site-packages.
fn is_startup_hook(name: &Path, is_dir: bool) -> bool {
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
