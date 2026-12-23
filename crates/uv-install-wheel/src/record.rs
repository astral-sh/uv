use std::io::{Read, Write};
use std::path::Path;

use data_encoding::BASE64URL_NOPAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use uv_fs::Simplified;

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
        let mut entry = entry?;
        // Some wheels list the archive member `pkg/file.py` as `/pkg/file.py` in `RECORD`.
        if entry.path.starts_with('/') {
            entry.path = entry.path.trim_start_matches('/').to_owned();
        }
        Ok(entry)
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

pub(crate) fn write_record(
    site_packages: &Path,
    dist_info_name: &DistInfoName,
    record: Vec<RecordEntry>,
) -> Result<(), Error> {
    // A file relocated from `.data` can link the installed RECORD back to the wheel cache.
    // Write a new file in the same directory so we can replace the link atomically.
    let dist_info = site_packages.join(dist_info_name.as_path());
    let mut temp_file = uv_fs::tempfile_in(&dist_info)?;
    write_record_entries(&mut temp_file, record)?;
    uv_fs::persist_with_retry_sync(temp_file, dist_info.join("RECORD"))?;
    Ok(())
}

pub(crate) fn write_record_entries(
    file: impl Write,
    mut record: Vec<RecordEntry>,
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
            //selenium/common/exceptions.py,sha256=oZx2PS-g1gYLqJA_oqzE4Rq4ngplqlwwRBZDofiqni0,9309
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
