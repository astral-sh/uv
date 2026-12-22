//! Install wheel data directly from the unpacked archive. The destination can
//! contain files from other installs, so only walk the source tree.

use std::path::{Path, PathBuf};

use fs_err as fs;
use rustc_hash::FxHashMap;
use tracing::debug;
use walkdir::{DirEntry, WalkDir};

use uv_fs::{Simplified, normalize_path, relative_to, verbatim_path};
use uv_normalize::PackageName;

use crate::linker::{LinkPhase, WheelLinker, is_startup_hook};
use crate::record::{RecordEntry, write_record, write_record_entries};
use crate::script::EntryPoints;
use crate::wheel::{
    DistInfoName, ValidatedWheel, install_script, validate_data_script_destination,
};
use crate::{Error, FormatError, Layout};

/// Files that can be installed after the console launchers.
enum RemainingData {
    Tree {
        source: PathBuf,
        destination: PathBuf,
    },
    Scripts(PathBuf),
}

pub(crate) struct WheelData<'a> {
    layout: &'a Layout,
    site_packages: &'a Path,
    wheel: &'a Path,
    dist_info: &'a DistInfoName,
    record_path: PathBuf,
    nested_libraries: &'a [(PathBuf, PathBuf)],
    pending: FxHashMap<PathBuf, RecordEntry>,
    remaining: Vec<RemainingData>,
}

impl<'a> WheelData<'a> {
    pub(crate) fn new(
        layout: &'a Layout,
        site_packages: &'a Path,
        wheel: &'a ValidatedWheel<'_>,
        data_dir: &Path,
        record: &mut Vec<RecordEntry>,
    ) -> Self {
        // Keep entries indexed by archive path until each file has been installed.
        // RECORD itself is generated, so retain its entry in the installed list.
        let data = data_dir
            .strip_prefix(wheel.as_path())
            .expect("wheel data directory");
        let metadata = wheel.dist_info_name().as_path();
        let record_path = metadata.join("RECORD");
        let pending = record
            .extract_if(.., |entry| {
                let path = normalize_path(Path::new(&entry.path));
                path.starts_with(data) || (path.starts_with(metadata) && path != record_path)
            })
            .map(|entry| (normalize_path(Path::new(&entry.path)).into_owned(), entry))
            .collect();
        Self {
            layout,
            site_packages,
            wheel: wheel.as_path(),
            dist_info: wheel.dist_info_name(),
            record_path: site_packages.join(record_path),
            nested_libraries: wheel.nested_libraries(),
            pending,
            remaining: Vec::new(),
        }
    }

    fn take_entry(&mut self, source: &Path) -> Result<RecordEntry, Error> {
        let relative = source
            .strip_prefix(self.wheel)
            .expect("source is a wheel member");
        self.pending.remove(relative).ok_or_else(|| {
            FormatError::RecordFile {
                relative: relative.to_path_buf(),
                absolute: source.to_path_buf(),
            }
            .into()
        })
    }

    pub(crate) fn link_libraries(
        &mut self,
        data_dir: &Path,
        name: &PackageName,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        let scheme = &self.layout.scheme;
        let mut hooks = Vec::new();
        for entry in fs::read_dir(data_dir)? {
            let entry = entry?;
            let source = entry.path();
            if !entry.file_type()?.is_dir() {
                return Err(FormatError::WheelDataNotDirectory(
                    source
                        .strip_prefix(self.wheel)
                        .expect("wheel data directory")
                        .to_path_buf(),
                )
                .into());
            }
            let destination = match entry.file_name().to_str() {
                Some("purelib") => &scheme.purelib,
                Some("platlib") => &scheme.platlib,
                // With --target, data files are also importable Python modules.
                Some("data") if scheme.data == scheme.purelib || scheme.data == scheme.platlib => {
                    &scheme.data
                }
                Some("data") => {
                    self.remaining.push(RemainingData::Tree {
                        source,
                        destination: scheme.data.clone(),
                    });
                    continue;
                }
                Some("headers") => {
                    self.remaining.push(RemainingData::Tree {
                        source,
                        destination: scheme.include.join(name.as_str()),
                    });
                    continue;
                }
                Some("scripts") => {
                    self.remaining.push(RemainingData::Scripts(source));
                    continue;
                }
                _ => return Err(FormatError::UnknownWheelDataType(entry.file_name()).into()),
            };
            linker.register_library(&source)?;
            self.link_tree(&source, destination, Some(&mut hooks), linker, record)?;
        }

        for (source, destination) in self.nested_libraries {
            linker.register_library(source)?;
            self.link_tree(source, destination, Some(&mut hooks), linker, record)?;
        }

        // A library hook can import from a path added by a top-level .pth file.
        linker.link_root(self.site_packages, LinkPhase::Hooks)?;
        for (entry, target) in hooks {
            self.link_entry(&entry, &target, linker, record)?;
        }
        Ok(())
    }

    fn link_tree(
        &mut self,
        source: &Path,
        destination: &Path,
        mut hooks: Option<&mut Vec<(DirEntry, PathBuf)>>,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        fs::create_dir_all(destination)?;
        let mut defer = false;
        let mut entries = WalkDir::new(source)
            .min_depth(1)
            .follow_root_links(false)
            .into_iter();
        while let Some(entry) = entries.next() {
            let entry = entry?;
            // Library subtrees have their own pass, even when nested under .data/data.
            if entry.file_type().is_dir()
                && self
                    .nested_libraries
                    .iter()
                    .any(|(library, _)| entry.path() == library)
            {
                entries.skip_current_dir();
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(source)
                .expect("walkdir starts with root");
            let target = destination.join(relative);
            // The archive RECORD and any .data file mapped to the same location
            // would expose paths that do not belong to this installation.
            if target
                .as_os_str()
                .eq_ignore_ascii_case(self.record_path.as_os_str())
            {
                continue;
            }
            // Defer a customization package together with all of its children.
            if entry.depth() == 1 {
                defer = hooks.is_some() && is_startup_hook(relative, entry.file_type().is_dir());
            }
            if defer && let Some(hooks) = &mut hooks {
                hooks.push((entry, target));
            } else {
                self.link_entry(&entry, &target, linker, record)?;
            }
        }
        Ok(())
    }

    fn link_entry(
        &mut self,
        entry: &DirEntry,
        target: &Path,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        if entry.file_type().is_dir() {
            fs::create_dir_all(target)?;
            return Ok(());
        }
        validate_data_script_destination(target, &self.layout.scheme.scripts)?;
        let source = entry.path();
        // The deprecated wheel signatures are deliberately omitted from RECORD.
        if matches!(
            entry.file_name().to_str(),
            Some("RECORD.jws" | "RECORD.p7s")
        ) && source.parent() == Some(self.wheel.join(self.dist_info.as_path()).as_path())
        {
            linker.link_file(source, target)?;
            return Ok(());
        }
        let mut installed = self.take_entry(source)?;
        installed.path = relative_to(target, self.site_packages)?
            .portable_display()
            .to_string();
        linker.link_file(source, target)?;
        record.push(installed);
        Ok(())
    }

    pub(crate) fn link_metadata(
        &mut self,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        let source = self.wheel.join(self.dist_info.as_path());
        let destination = self.site_packages.join(self.dist_info.as_path());
        fs::create_dir_all(&destination)?;
        if !fs::symlink_metadata(&destination)?.is_dir() {
            return Err(Error::Io(std::io::Error::other(format!(
                "Expected a directory at `{}`",
                destination.user_display()
            ))));
        }

        if let Err(err) = self.link_tree(&source, &destination, None, linker, record) {
            // Only record successful links. A directory blocking a file can
            // contain unrelated files that uninstall must leave alone.
            if let Err(recovery) = write_partial_record(&destination, record) {
                debug!("Failed to record a partial wheel installation: {recovery}");
            }
            return Err(err);
        }
        // Uninstall needs the installed paths even if launcher creation fails.
        write_record(self.site_packages, self.dist_info, record)
    }

    pub(crate) fn install_remaining(
        mut self,
        entry_points: &EntryPoints,
        relocatable: bool,
        linker: &mut WheelLinker<'_>,
        record: &mut Vec<RecordEntry>,
    ) -> Result<(), Error> {
        for entry in std::mem::take(&mut self.remaining) {
            match entry {
                RemainingData::Tree {
                    source,
                    destination,
                } => {
                    self.link_tree(&source, &destination, None, linker, record)?;
                }
                RemainingData::Scripts(source) => {
                    for file in fs::read_dir(source)? {
                        let file = file?;
                        let name = file.file_name().to_string_lossy().into_owned();
                        let script_name = name
                            .strip_suffix(".exe")
                            .or_else(|| name.strip_suffix("-script.py"))
                            .or_else(|| name.strip_suffix(".pya"))
                            .unwrap_or(&name);
                        // As in pip, generated launchers supersede bundled scripts.
                        if entry_points
                            .iter()
                            .any(|(script, _)| script.name == script_name)
                        {
                            continue;
                        }
                        if file.file_type()?.is_dir() {
                            return Err(FormatError::ScriptDirectory(file.path()).into());
                        }
                        let mut entry = self.take_entry(&file.path())?;
                        fs::create_dir_all(&self.layout.scheme.scripts)?;
                        install_script(
                            self.layout,
                            relocatable,
                            self.site_packages,
                            &mut entry,
                            &file,
                            linker,
                        )?;
                        record.push(entry);
                    }
                }
            }
        }
        Ok(())
    }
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
