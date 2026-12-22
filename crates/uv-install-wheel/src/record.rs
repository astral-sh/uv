use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use data_encoding::BASE64URL_NOPAD;
use fs_err as fs;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::debug;

use uv_fs::{Simplified, is_same_file_allow_missing, normalize_path, verbatim_path};

use crate::Error;
use crate::wheel::DistInfoName;

/// Line in a RECORD file
/// <https://www.python.org/dev/peps/pep-0376/#record>
///
/// ```csv
/// tqdm/cli.py,sha256=x_c8nmc4Huc-lKEsAXj78ZiyqSJ9hJ71j7vltY67icw,10509
/// tqdm-4.62.3.dist-info/RECORD,,
/// ```
#[derive(Deserialize, Serialize, PartialOrd, PartialEq, Ord, Eq)]
pub struct RecordEntry {
    pub path: String,
    pub hash: Option<String>,
    #[allow(dead_code)]
    pub size: Option<u64>,
}

impl RecordEntry {
    pub(crate) fn from_bytes(relative_path: &Path, content: &[u8]) -> Self {
        let hash = Sha256::digest(content);
        let encoded_hash = format!("sha256={}", BASE64URL_NOPAD.encode(&hash));
        Self {
            path: relative_path.portable_display().to_string(),
            hash: Some(encoded_hash),
            size: Some(content.len() as u64),
        }
    }
}

/// Read a wheel's `RECORD` entries, normalizing archive paths.
pub fn read_record_into_iter(
    record: impl Read,
) -> impl Iterator<Item = Result<RecordEntry, Error>> {
    record_entries(record).map(|entry| {
        let entry = entry?;
        Ok(RecordEntry {
            // Some wheels list the archive member `pkg/file.py` as `/pkg/file.py` in `RECORD`.
            path: entry.path.trim_start_matches('/').to_string(),
            ..entry
        })
    })
}

/// Read entries as written, preserving absolute paths in installed `RECORD` files.
pub(crate) fn record_entries(
    record: impl Read,
) -> impl Iterator<Item = Result<RecordEntry, csv::Error>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .escape(Some(b'"'))
        .from_reader(record)
        .into_deserialize()
}

pub fn read_record(record: impl Read) -> Result<Vec<RecordEntry>, Error> {
    read_record_into_iter(record).collect()
}

/// Tracks installed paths and owns all writes to the installed RECORD.
pub(crate) struct InstalledRecord {
    pub(crate) entries: Vec<RecordEntry>,
    dist_info: PathBuf,
    recovery: Recovery,
}

enum Recovery {
    /// Leave the environment untouched until the metadata phase. Whole-wheel
    /// links already supply the archive RECORD and need no recovery.
    Preserve,
    /// A failed metadata merge must leave an existing installation's RECORD intact.
    Create,
    /// The installer published the relocated paths. Include subsequent writes.
    Update,
}

impl InstalledRecord {
    pub(crate) fn new(dist_info: PathBuf, entries: Vec<RecordEntry>) -> Self {
        Self {
            entries,
            dist_info,
            recovery: Recovery::Preserve,
        }
    }

    /// Root files and hooks are in place before we publish a manifest. Keep their
    /// rows and RECORD's own row. Other files are recorded as each write succeeds.
    pub(crate) fn take_pending(
        &mut self,
        data: &Path,
        metadata: &Path,
    ) -> FxHashMap<PathBuf, RecordEntry> {
        let manifest = metadata.join("RECORD");
        self.entries
            .extract_if(.., |entry| {
                let path = normalize_path(Path::new(&entry.path));
                path.starts_with(data) || (path.starts_with(metadata) && path != manifest)
            })
            .map(|entry| (normalize_path(Path::new(&entry.path)).into_owned(), entry))
            .collect()
    }

    pub(crate) fn begin_metadata(&mut self) -> Result<(), Error> {
        fs::create_dir_all(&self.dist_info)?;
        if !fs::symlink_metadata(&self.dist_info)?.is_dir() {
            return Err(io::Error::other(format!(
                "Expected a directory at `{}`",
                self.dist_info.user_display()
            ))
            .into());
        }
        self.recovery = Recovery::Create;
        Ok(())
    }

    /// Make the installed paths available to uninstall before writing launchers.
    pub(crate) fn publish(&mut self) -> Result<(), Error> {
        persist_record(&self.dist_info, &mut self.entries, true)?;
        self.recovery = Recovery::Update;
        Ok(())
    }

    /// A symlink at a distinct path should be replaced, even if it points to RECORD.
    pub(crate) fn is_manifest(&self, path: &Path) -> bool {
        path.symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file())
            && is_same_file_allow_missing(path, &self.dist_info.join("RECORD")) == Some(true)
    }

    pub(crate) fn finish(mut self, result: Result<(), Error>) -> Result<(), Error> {
        let Err(error) = result else {
            return self.publish();
        };
        let replace = match self.recovery {
            Recovery::Preserve => return Err(error),
            Recovery::Create => false,
            Recovery::Update => true,
        };
        if let Err(err) = persist_record(&self.dist_info, &mut self.entries, replace) {
            debug!("Failed to record a partial wheel installation: {err}");
        }
        Err(error)
    }
}

pub(crate) fn write_record(
    site_packages: &Path,
    dist_info_name: &DistInfoName,
    record: &mut [RecordEntry],
) -> Result<(), Error> {
    persist_record(&site_packages.join(dist_info_name.as_path()), record, true)
}

fn persist_record(
    dist_info: &Path,
    record: &mut [RecordEntry],
    replace: bool,
) -> Result<(), Error> {
    // An existing RECORD may be hardlinked to another installation or the cache.
    let mut temp_file = uv_fs::tempfile_in(dist_info)?;
    write_record_entries(&mut temp_file, record)?;
    let path = dist_info.join("RECORD");
    if replace {
        uv_fs::persist_with_retry_sync(temp_file, path)?;
    } else {
        temp_file
            .into_temp_path()
            .persist_noclobber(verbatim_path(&path))
            .map_err(|err| err.error)?;
    }
    Ok(())
}

pub(crate) fn write_record_entries(
    file: impl Write,
    record: &mut [RecordEntry],
) -> Result<(), Error> {
    let mut record_writer = csv::WriterBuilder::new()
        .has_headers(false)
        .escape(b'"')
        .from_writer(file);
    record.sort();
    for entry in record {
        record_writer.serialize(entry)?;
    }
    record_writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind};

    use indoc::indoc;

    use super::read_record;
    use crate::Error;

    #[test]
    fn record_io_error_is_unexpected() {
        let error = csv::Error::from(io::Error::from(ErrorKind::PermissionDenied));
        assert!(!Error::RecordCsv(error).is_user_failure());
    }

    #[test]
    fn record_with_absolute_paths() {
        let record: &str = indoc! {"
            /selenium/__init__.py,sha256=l8nEsTP4D2dZVula_p4ZuCe8AGnxOq7MxMeAWNvR0Qc,811
            /selenium/common/exceptions.py,sha256=oZx2PS-g1gYLqJA_oqzE4Rq4ngplqlwwRBZDofiqni0,9309
            selenium-4.1.0.dist-info/METADATA,sha256=jqvBEwtJJ2zh6CljTfTXmpF1aiFs-gvOVikxGbVyX40,6468
            selenium-4.1.0.dist-info/RECORD,,
        "};

        let entries = read_record(&mut record.as_bytes()).unwrap();
        let expected = [
            "selenium/__init__.py",
            "selenium/common/exceptions.py",
            "selenium-4.1.0.dist-info/METADATA",
            "selenium-4.1.0.dist-info/RECORD",
        ]
        .map(ToString::to_string)
        .to_vec();
        let actual = entries
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<String>>();
        assert_eq!(expected, actual);
    }
}
