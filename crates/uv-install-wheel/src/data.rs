//! Plan the installation of wheel data from the unpacked archive. Only the
//! source tree determines which files belong to the wheel.

use std::io;
use std::path::{Path, PathBuf};

use fs_err as fs;
use rustc_hash::FxHashMap;
use tracing::debug;
use walkdir::WalkDir;

use uv_fs::{Simplified, is_same_file_allow_missing, normalize_path, relative_to, verbatim_path};
use uv_normalize::PackageName;

use crate::linker::{LinkPhase, WheelLinker, is_startup_hook};
use crate::record::{RecordEntry, write_record, write_record_entries};
use crate::script::EntryPoints;
use crate::wheel::{DistInfoName, install_script, validate_data_script_destination};
use crate::{Error, FormatError, Layout};

/// A wheel without a data directory can use the whole-directory linker.
/// Otherwise, validate the layout and determine the install order before
/// publishing anything, including the ordinary files at the wheel root.
pub(crate) struct InstallPlan<'a> {
    wheel: &'a Path,
    layout: &'a Layout,
    site_packages: &'a Path,
    dist_info: &'a DistInfoName,
    data_dir: Option<PathBuf>,
    libraries: Vec<Step>,
    hooks: Vec<Step>,
    metadata: Vec<Step>,
    remaining: Vec<Step>,
    scripts: Vec<PlannedFile>,
}

enum Step {
    RegisterLibrary(PathBuf),
    Directory(PathBuf),
    Link(PlannedFile),
    Signature {
        source: PathBuf,
        target: PathBuf,
    },
    CheckManifest {
        file: PlannedFile,
        manifest: PathBuf,
    },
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
        entry_points: &EntryPoints,
        record: &mut Vec<RecordEntry>,
    ) -> Result<Self, Error> {
        let mut plan = Self {
            wheel,
            layout,
            site_packages,
            dist_info,
            data_dir: dist_info.data_dir_name(wheel)?,
            libraries: Vec::new(),
            hooks: Vec::new(),
            metadata: Vec::new(),
            remaining: Vec::new(),
            scripts: Vec::new(),
        };
        let Some(data_dir) = &plan.data_dir else {
            return Ok(plan);
        };

        // Keep the generated RECORD's own row. Add the other rows back at
        // their final paths as each planned write succeeds.
        let metadata = dist_info.as_path();
        let manifest = metadata.join("RECORD");
        let mut pending: FxHashMap<_, _> = record
            .extract_if(.., |entry| {
                let path = normalize_path(Path::new(&entry.path));
                path.starts_with(data_dir) || (path.starts_with(metadata) && path != manifest)
            })
            .map(|entry| (normalize_path(Path::new(&entry.path)).into_owned(), entry))
            .collect();

        let scheme = &layout.scheme;
        for entry in fs::read_dir(wheel.join(data_dir))? {
            let entry = entry?;
            let source = entry.path();
            if !entry.file_type()?.is_dir() {
                return Err(FormatError::WheelDataNotDirectory(
                    source
                        .strip_prefix(wheel)
                        .expect("wheel data member")
                        .to_path_buf(),
                )
                .into());
            }
            let destination = match entry.file_name().to_str() {
                Some("purelib") => scheme.purelib.clone(),
                Some("platlib") => scheme.platlib.clone(),
                Some("data") => scheme.data.clone(),
                Some("headers") => scheme.include.join(name.as_str()),
                Some("scripts") => {
                    plan.plan_scripts(&source, entry_points, &mut pending)?;
                    continue;
                }
                _ => return Err(FormatError::UnknownWheelDataType(entry.file_name()).into()),
            };
            plan.plan_tree(&source, &destination, &mut pending)?;
        }
        plan.plan_tree(
            &wheel.join(metadata),
            &site_packages.join(metadata),
            &mut pending,
        )?;
        Ok(plan)
    }

    /// With --target the data directory itself is importable. A virtual
    /// environment can also expose site-packages through aliases like lib64.
    fn library_root(&self, target: &Path) -> Option<&'a Path> {
        let scheme = &self.layout.scheme;
        if same_directory(target, &scheme.purelib) {
            Some(&scheme.purelib)
        } else if scheme.platlib != scheme.purelib && same_directory(target, &scheme.platlib) {
            Some(&scheme.platlib)
        } else {
            None
        }
    }

    fn plan_tree(
        &mut self,
        source: &Path,
        destination: &Path,
        pending: &mut FxHashMap<PathBuf, RecordEntry>,
    ) -> Result<(), Error> {
        let archive_metadata = source == self.wheel.join(self.dist_info.as_path());
        let library = if archive_metadata {
            None
        } else {
            self.library_root(destination)
        };
        let destination = library.unwrap_or(destination);
        let dist_info = self.site_packages.join(self.dist_info.as_path());
        let manifest = dist_info.join("RECORD");
        if library.is_some() {
            self.libraries
                .push(Step::RegisterLibrary(source.to_path_buf()));
            self.libraries
                .push(Step::Directory(destination.to_path_buf()));
        } else if !archive_metadata {
            self.remaining
                .push(Step::Directory(destination.to_path_buf()));
        }

        let mut metadata = archive_metadata;
        let mut hook = false;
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
            // Skip the exact archive RECORD and any data file mapped there.
            // The adjacent lowercase `record` may be a distinct metadata file.
            if target == manifest {
                if is_dir {
                    return Err(FormatError::WheelRecordNotFile(
                        self.dist_info.as_path().join("RECORD"),
                    )
                    .into());
                }
                continue;
            }
            // Classify the entire subtree by its top-level destination. Even an
            // empty .dist-info directory makes a package visible to installers.
            if entry.depth() == 1 {
                metadata = archive_metadata
                    || target
                        .as_os_str()
                        .eq_ignore_ascii_case(dist_info.as_os_str())
                    || (is_dir && same_directory(&target, &dist_info));
                hook = library.is_some() && is_startup_hook(relative, is_dir);
            }
            let step = if is_dir {
                Step::Directory(target)
            } else if archive_metadata
                && matches!(relative.to_str(), Some("RECORD.jws" | "RECORD.p7s"))
                && !pending.contains_key(&self.dist_info.as_path().join(relative))
            {
                // Signatures can be omitted from RECORD. Keep explicit rows so
                // uninstall owns the files when a wheel does list them.
                Step::Signature {
                    source: entry.into_path(),
                    target,
                }
            } else {
                validate_data_script_destination(&target, &self.layout.scheme.scripts)?;
                // Compare possible aliases only once the generated RECORD exists.
                // A directory symlink can give the manifest a different parent path.
                let check_manifest = !archive_metadata
                    && entry.file_name().eq_ignore_ascii_case("RECORD")
                    && (target
                        .as_os_str()
                        .eq_ignore_ascii_case(manifest.as_os_str())
                        || target
                            .parent()
                            .is_some_and(|parent| same_directory(parent, &dist_info)));
                let file = self.plan_file(entry.into_path(), target, pending)?;
                if check_manifest {
                    self.remaining.push(Step::CheckManifest {
                        file,
                        manifest: manifest.clone(),
                    });
                    continue;
                }
                Step::Link(file)
            };
            if metadata {
                self.metadata.push(step);
            } else if hook {
                self.hooks.push(step);
            } else if library.is_some() {
                self.libraries.push(step);
            } else {
                self.remaining.push(step);
            }
        }
        Ok(())
    }

    fn plan_scripts(
        &mut self,
        source: &Path,
        entry_points: &EntryPoints,
        pending: &mut FxHashMap<PathBuf, RecordEntry>,
    ) -> Result<(), Error> {
        let scripts = &self.layout.scheme.scripts;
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
            if entry_points
                .iter()
                .any(|(script, _)| script.name == script_name)
            {
                continue;
            }
            self.scripts.push(self.plan_file(path, target, pending)?);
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

    pub(crate) fn has_data(&self) -> bool {
        self.data_dir.is_some()
    }

    pub(crate) fn link(
        &mut self,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        let Some(data_dir) = &self.data_dir else {
            return linker.link_root(self.site_packages, LinkPhase::All);
        };
        check_library_destinations(&self.libraries)?;
        linker.link_root(self.site_packages, LinkPhase::Ordinary(data_dir))?;
        linker.install_steps(self.libraries.drain(..), record)?;

        // A library hook can import from a path added by a top-level .pth file.
        linker.link_root(self.site_packages, LinkPhase::Hooks)?;
        linker.install_steps(self.hooks.drain(..), record)?;

        let destination = self.site_packages.join(self.dist_info.as_path());
        fs::create_dir_all(&destination)?;
        if !fs::symlink_metadata(&destination)?.is_dir() {
            return Err(Error::Io(io::Error::other(format!(
                "Expected a directory at `{}`",
                destination.user_display()
            ))));
        }
        if let Err(err) = linker.install_steps(self.metadata.drain(..), record) {
            // A directory blocking a file can contain unrelated files. Keep it
            // out of the partial manifest so uninstall leaves it alone.
            if let Err(recovery) = write_partial_record(&destination, record) {
                debug!("Failed to record a partial wheel installation: {recovery}");
            }
            return Err(err);
        }
        write_record(self.site_packages, self.dist_info, record)
    }

    pub(crate) fn install_remaining(
        self,
        relocatable: bool,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        linker.install_steps(self.remaining, record)?;
        if !self.scripts.is_empty() {
            fs::create_dir_all(&self.layout.scheme.scripts)?;
        }
        for mut script in self.scripts {
            install_script(
                self.layout,
                relocatable,
                &script.source,
                &script.target,
                &mut script.record,
                linker,
            )?;
            record.push(script.record);
        }
        Ok(())
    }
}

impl WheelLinker<'_> {
    fn install_steps(
        &mut self,
        steps: impl IntoIterator<Item = Step>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        for step in steps {
            match step {
                Step::RegisterLibrary(source) => self.register_library(&source)?,
                Step::Directory(target) => fs::create_dir_all(target)?,
                Step::Signature { source, target } => self.link_file(&source, &target)?,
                Step::CheckManifest {
                    ref file,
                    ref manifest,
                } if file
                    .target
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
                    && is_same_file_allow_missing(&file.target, manifest) == Some(true) => {}
                Step::Link(file) | Step::CheckManifest { file, .. } => {
                    self.link_file(&file.source, &file.target)?;
                    record.push(file.record);
                }
            }
        }
        Ok(())
    }
}

/// An obstructed library path must fail before we publish modules at the
/// wheel root. Until the hooks are installed there is no RECORD to uninstall them.
fn check_library_destinations(steps: &[Step]) -> io::Result<()> {
    let mut missing = None;
    for step in steps {
        let (path, directory) = match step {
            Step::Directory(path) => (path, true),
            Step::Link(file) => (&file.target, false),
            Step::RegisterLibrary(_) | Step::Signature { .. } | Step::CheckManifest { .. } => {
                continue;
            }
        };

        // The plan is in traversal order. Once a directory is missing, none
        // of its children can be obstructed by a previous install.
        if missing.is_some_and(|parent: &Path| path.starts_with(parent)) {
            continue;
        }
        missing = None;
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if directory {
                    missing = Some(path.as_path());
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        // Follow symlinks to directories, but replace symlinks at file destinations.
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
    }
    Ok(())
}

/// Avoid opening non-directories such as named pipes to check their identity.
fn same_directory(left: &Path, right: &Path) -> bool {
    left == right
        || (left.is_dir()
            && right.is_dir()
            && is_same_file_allow_missing(left, right) == Some(true))
}

/// A failed metadata merge must leave any existing installation's RECORD intact.
fn write_partial_record(dist_info: &Path, record: &mut [RecordEntry]) -> Result<(), Error> {
    let mut temp_file = uv_fs::tempfile_in(dist_info)?;
    write_record_entries(&mut temp_file, record)?;
    temp_file
        .into_temp_path()
        .persist_noclobber(verbatim_path(&dist_info.join("RECORD")))
        .map_err(|err| err.error)?;
    Ok(())
}
