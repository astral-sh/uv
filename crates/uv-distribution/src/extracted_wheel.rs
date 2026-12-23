use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};

use either::Either;
use tempfile::TempDir;
use tokio::io::AsyncRead;

use uv_cache::{ArchiveFiles, Cache};
use uv_extract::dirhash::{DirhashTree, HashedFile, UnhashedFile, dirhash_path};
use uv_fs::PortablePath;
use uv_install_wheel::{ArchiveFileMetadata, validate_and_heal_record};

use crate::Error;

/// Per-file digests and the hash tree of an extracted wheel.
pub(crate) struct HashedWheel {
    pub(crate) files: Vec<HashedFile>,
    pub(crate) tree: DirhashTree,
    pub(crate) objects: ArchiveFiles,
}

/// A temporary directory and configuration for extracting a wheel.
pub(crate) struct WheelExtractor {
    temp_dir: TempDir,
    objects: Option<ArchiveFiles>,
}

/// An extracted wheel that owns its temporary directory until persistence.
pub(crate) struct ExtractedWheel {
    temp_dir: TempDir,
    files: ExtractedFiles,
}

/// Files extracted from a wheel, with or without content-addressing metadata.
enum ExtractedFiles {
    Unhashed(Vec<UnhashedFile>),
    Hashed(HashedWheel),
}

impl WheelExtractor {
    /// Create a temporary directory under the cache root for extracting a wheel.
    pub(crate) fn new(cache: &Cache, content_addressed: bool) -> io::Result<Self> {
        Self::new_in(
            cache.root(),
            content_addressed.then(|| cache.archive_files()),
        )
    }

    /// Create an extractor from cache paths moved into a blocking task.
    pub(crate) fn new_in(root: &Path, objects: Option<ArchiveFiles>) -> io::Result<Self> {
        Ok(Self {
            temp_dir: tempfile::tempdir_in(root)?,
            objects,
        })
    }

    /// Extract a wheel from a streaming reader, optionally retaining its per-file digests.
    ///
    /// See [`uv_extract::stream::unzip`] for buffering, cleanup, and download hash requirements.
    pub(crate) async fn extract_streaming<R>(
        self,
        reader: R,
    ) -> Result<ExtractedWheel, uv_extract::Error>
    where
        R: AsyncRead + Unpin,
    {
        if let Some(objects) = self.objects {
            // The streaming worker owns its lookup until it finishes reading the wheel.
            let has_store = fs_err::tokio::metadata(objects.root())
                .await
                .is_ok_and(|metadata| metadata.is_dir());
            let lookup: Option<Box<uv_extract::FileLookup<'static>>> = if has_store {
                let objects = objects.clone();
                Some(Box::new(move |file| shared_file_path(&objects, file)))
            } else {
                None
            };
            let (temp_dir, files, tree) =
                uv_extract::stream::unzip_and_hash(reader, self.temp_dir, lookup).await?;
            Ok(ExtractedWheel {
                temp_dir,
                files: ExtractedFiles::Hashed(HashedWheel {
                    files,
                    tree,
                    objects,
                }),
            })
        } else {
            let (temp_dir, files) = uv_extract::stream::unzip(reader, self.temp_dir).await?;
            Ok(ExtractedWheel {
                temp_dir,
                files: ExtractedFiles::Unhashed(files),
            })
        }
    }

    /// Extract a wheel from a seekable file, optionally retaining its per-file digests.
    pub(crate) fn extract_seekable(
        self,
        reader: fs_err::File,
    ) -> Result<ExtractedWheel, uv_extract::Error> {
        if let Some(objects) = self.objects {
            // Drop the temporary hardlinks before releasing the store on error.
            let temp_dir = self.temp_dir;
            // Skip per-file lookups when the cache has no file store yet.
            let lookup = |file: &HashedFile| shared_file_path(&objects, file);
            let (files, tree) = uv_extract::unzip_and_hash(
                reader,
                temp_dir.path(),
                objects.root().is_dir().then_some(&lookup),
            )?;
            Ok(ExtractedWheel {
                temp_dir,
                files: ExtractedFiles::Hashed(HashedWheel {
                    files,
                    tree,
                    objects,
                }),
            })
        } else {
            let files = uv_extract::unzip(reader, self.temp_dir.path())?;
            Ok(ExtractedWheel {
                temp_dir: self.temp_dir,
                files: ExtractedFiles::Unhashed(files),
            })
        }
    }
}

impl ExtractedWheel {
    /// Collect paths from the ZIP entries while we still have their executable bits.
    pub(crate) fn archive_file_metadata(&self) -> ArchiveFileMetadata {
        let files = match &self.files {
            ExtractedFiles::Unhashed(files) => {
                Either::Left(files.iter().map(|file| (file.path(), file.is_executable())))
            }
            ExtractedFiles::Hashed(wheel) => Either::Right(
                wheel
                    .files
                    .iter()
                    .map(|file| (file.path(), file.is_executable())),
            ),
        };
        ArchiveFileMetadata::from_files(files)
    }

    /// Return the temporary directory and optional content hashes for persistence.
    pub(crate) fn into_parts(self) -> (TempDir, Option<HashedWheel>) {
        let hashed_wheel = match self.files {
            ExtractedFiles::Unhashed(_) => None,
            ExtractedFiles::Hashed(wheel) => Some(wheel),
        };
        (self.temp_dir, hashed_wheel)
    }

    /// Heal the wheel's `RECORD` and keep its hash tree consistent with the repaired contents.
    pub(crate) fn validate_and_heal_record(&mut self, dist: impl Display) -> Result<(), Error> {
        let root = self.temp_dir.path();
        let files = match &self.files {
            ExtractedFiles::Unhashed(files) => {
                Either::Left(files.iter().map(|file| (file.path(), file.size())))
            }
            ExtractedFiles::Hashed(wheel) => {
                Either::Right(wheel.files.iter().map(|file| (file.path(), file.size())))
            }
        };
        let Some(record_path) =
            validate_and_heal_record(root, files, dist).map_err(Error::InstallWheelError)?
        else {
            return Ok(());
        };
        let ExtractedFiles::Hashed(hashed_wheel) = &mut self.files else {
            return Ok(());
        };

        let hash = dirhash_path(&root.join(&record_path)).map_err(|err| {
            Error::Extract(
                record_path.display().to_string(),
                uv_extract::Error::from(err),
            )
        })?;
        // Healing replaces `RECORD` with a non-executable file. Discard the original entry
        // so its executable bit doesn't contribute to the archive key.
        hashed_wheel.files.retain(|file| file.path() != record_path);
        let record_path = PortablePath::from(record_path.as_path()).to_string();
        hashed_wheel
            .tree
            .update_file(&record_path, hash)
            .map_err(|err| Error::Extract(record_path, uv_extract::Error::from(err)))
    }
}

/// Return the path in the shared file store for eligible wheel files.
pub(crate) fn shared_file_path(objects: &ArchiveFiles, file: &HashedFile) -> Option<PathBuf> {
    // Sharing tiny files like empty `__init__.py` files saves little space and can
    // exhaust the filesystem's hardlink limit.
    const MIN_FILE_SIZE: u64 = 1024;
    if file.size() < MIN_FILE_SIZE {
        return None;
    }

    // Healing `RECORD` can change the bytes of an alias like `record` after hashing.
    // Keep the wheel's entire `.dist-info` directory private to the archive.
    if file
        .path()
        .parent()
        .and_then(|parent| parent.iter().next())
        .and_then(|root| Path::new(root).extension())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dist-info"))
    {
        return None;
    }

    Some(objects.file(&file.object_digest_hex()))
}
