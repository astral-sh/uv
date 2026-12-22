//! Update the `REQUESTED` marker and its `RECORD` entry on an installed wheel.

use std::io;
use std::path::{Path, PathBuf};

use fs_err as fs;
use fs_err::File;
use tracing::warn;

use uv_fs::{TempPath, persist_path_with_retry_sync};

use crate::record::{RecordEntry, record_entries, write_record_entries};
use crate::{Error, FormatError};

/// Return whether the installed wheel's `REQUESTED` marker needs to change.
pub fn needs_requested_update(dist_info: &Path, requested: bool) -> Result<bool, Error> {
    let present = match fs::symlink_metadata(dist_info.join("REQUESTED")) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => return Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if present == requested {
        return Ok(false);
    }
    // Avoid modifying linked installations and distributions managed without a RECORD.
    if !fs::symlink_metadata(dist_info)?.is_dir() {
        return Ok(false);
    }
    match fs::symlink_metadata(dist_info.join("RECORD")) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// A staged `RECORD` for an installed wheel. Dropping the update discards the temporary file.
#[derive(Debug)]
pub struct PreparedRequestedUpdate {
    dist_info: PathBuf,
    record: TempPath,
    requested: bool,
}

impl PreparedRequestedUpdate {
    /// Validate and stage the new `RECORD` before making other changes to the environment.
    pub fn prepare(dist_info: &Path, requested: bool) -> Result<Option<Self>, Error> {
        if !needs_requested_update(dist_info, requested)? {
            return Ok(None);
        }
        let (Some(site_packages), Some(name)) = (dist_info.parent(), dist_info.file_name()) else {
            return Err(FormatError::MissingDistInfo.into());
        };
        let relative = Path::new(name).join("REQUESTED");
        // An installed RECORD can contain absolute paths. Keep them intact when rewriting it.
        let file = File::open(dist_info.join("RECORD"))?;
        let permissions = file.metadata()?.permissions();
        let mut record = record_entries(file).collect::<Result<Vec<_>, _>>()?;
        update_requested_entries(&mut record, site_packages, &relative, requested);

        // Replace `RECORD` atomically, as it may be hardlinked.
        let file = uv_fs::tempfile_in_with_permissions(dist_info, Some(permissions.clone()))?;
        write_record_entries(file.as_file(), &mut record)?;
        file.as_file().set_permissions(permissions)?;

        Ok(Some(Self {
            dist_info: dist_info.to_owned(),
            // A sync can stage a RECORD for every installed wheel before applying any of them.
            record: file.into_temp_path(),
            requested,
        }))
    }

    /// Update the marker and replace `RECORD` after installation succeeds.
    pub fn apply(self) -> Result<(), Error> {
        let marker = self.dist_info.join("REQUESTED");
        // A locked marker on Windows can prevent removal. Leave RECORD untouched if
        // either marker operation fails, so uninstall still sees the original entries.
        if self.requested {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)?;
        } else {
            fs::remove_file(&marker)?;
        }
        if let Err(err) = persist_path_with_retry_sync(self.record, self.dist_info.join("RECORD")) {
            let restore = if self.requested {
                fs::remove_file(&marker)
            } else {
                uv_fs::write_atomic_sync(&marker, b"")
            };
            if let Err(restore_err) = restore {
                warn!("Failed to restore `REQUESTED`: {restore_err}");
            }
            return Err(err.into());
        }
        Ok(())
    }
}

/// Replace all entries for this distribution's marker, including absolute paths,
/// with a single relative entry if the marker is present.
pub(crate) fn update_requested_entries(
    record: &mut Vec<RecordEntry>,
    site_packages: &Path,
    relative: &Path,
    requested: bool,
) {
    let marker = uv_fs::normalize_path(site_packages.join(relative));
    record.retain(|entry| {
        if !entry.path.ends_with("REQUESTED") {
            return true;
        }
        // The same site-packages directory can be reached through both lib and lib64.
        // Compare directories because unrelated empty markers can be hardlinked.
        let path = uv_fs::normalize_path(site_packages.join(&entry.path));
        let (Some(parent), Some(dist_info)) = (path.parent(), marker.parent()) else {
            return true;
        };
        !path.ends_with(relative)
            || uv_fs::is_same_file_allow_missing(parent, dist_info) != Some(true)
    });
    if requested {
        record.push(RecordEntry::from_bytes(relative, b""));
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};
    use assert_fs::prelude::*;
    #[cfg(unix)]
    use test_case::test_case;

    use super::PreparedRequestedUpdate;

    /// If the marker cannot be created, the original RECORD must remain intact.
    #[test]
    fn update_requested_failed_promotion() -> Result<()> {
        let temp_dir = assert_fs::TempDir::new()?;
        let dist_info = temp_dir.child("foo-1.dist-info");
        let record = dist_info.child("RECORD");
        let contents = "foo-1.dist-info/RECORD,,\n";
        record.write_str(contents)?;

        let update = PreparedRequestedUpdate::prepare(dist_info.path(), true)?
            .context("missing promotion")?;
        dist_info.child("REQUESTED").create_dir_all()?;

        assert!(update.apply().is_err());
        assert_eq!(fs_err::read_to_string(&record)?, contents);
        assert_eq!(fs_err::read_dir(dist_info.path())?.count(), 2);

        Ok(())
    }

    /// Unlinking the staged file forces the final rename to fail after the marker changes.
    #[cfg(unix)]
    #[test_case(true; "promote")]
    #[test_case(false; "demote")]
    fn update_requested_failed_record_replacement(requested: bool) -> Result<()> {
        let temp_dir = assert_fs::TempDir::new()?;
        let dist_info = temp_dir.child("foo-1.dist-info");
        let marker = dist_info.child("REQUESTED");
        let record = dist_info.child("RECORD");
        let contents = if requested {
            "foo-1.dist-info/RECORD,,\n"
        } else {
            marker.touch()?;
            "foo-1.dist-info/RECORD,,\nfoo-1.dist-info/REQUESTED,,\n"
        };
        record.write_str(contents)?;

        let update = PreparedRequestedUpdate::prepare(dist_info.path(), requested)?
            .context("missing marker update")?;
        fs_err::remove_file(&update.record)?;

        assert!(update.apply().is_err());
        assert_eq!(marker.exists(), !requested);
        assert_eq!(fs_err::read_to_string(&record)?, contents);

        Ok(())
    }
}
