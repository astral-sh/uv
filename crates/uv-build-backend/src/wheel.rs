use async_zip::base::write::{EntrySeekableWriter, ZipFileWriter};
use async_zip::{Compression, ZipEntryBuilder};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as base64};
use fs_err::File;
use futures_lite::future::block_on;
use futures_lite::io::{AsyncSeek, AsyncWrite, AsyncWriteExt};
use globset::{GlobSet, GlobSetBuilder};
use itertools::Itertools;
use rustc_hash::FxHashSet;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fmt::{Display, Formatter};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::{io, mem};
use tracing::{debug, trace};
use walkdir::WalkDir;

use tokio_util::compat::{Compat, FuturesAsyncWriteCompatExt};
use uv_distribution_filename::WheelFilename;
use uv_fs::{Simplified, normalize_path};
use uv_globfilter::{GlobDirFilter, PortableGlobParser};
use uv_platform_tags::{AbiTag, LanguageTag, PlatformTag};
use uv_preview::{PreviewFeature, ZipBackend};
use uv_pypi_types::{BuildKind, Metadata23};
use uv_warnings::warn_user_once;
use zip_codec::{ArchiveBuilder, EntryMetadata, FilePayload, ZipEncoder};

use crate::metadata::DEFAULT_EXCLUDES;
use crate::source_dist::SyncReader;
use crate::{
    BuildBackendSettings, DirectoryWriter, Error, FileList, ListWriter, PyProjectToml,
    compare_build_entries, error_on_venv, find_roots, write_directory_once,
    write_file_with_directories,
};

// Files at or below this size are buffered and written with `write_entry_whole`,
// which was fastest in wheel-writer benchmarks because it can write final ZIP
// headers without per-chunk async writes. The 16 MiB limit keeps typical source
// files on that fast path without buffering very large data files wholesale.
const WHOLE_FILE_ZIP_ENTRY_LIMIT: u64 = 16 * 1024 * 1024;
// Buffer size for the large-file streaming fallback. 128 KiB was enough to cut
// down read/write loop overhead compared to the 8 KiB default while remaining a
// small fixed allocation for entries that are too large for `write_entry_whole`.
const ZIP_STREAM_BUFFER_SIZE: usize = 128 * 1024;

/// Build a wheel from the source tree and place it in the output directory.
pub fn build_wheel(
    source_tree: &Path,
    wheel_dir: &Path,
    metadata_directory: Option<&Path>,
    uv_version: &str,
    show_warnings: bool,
) -> Result<WheelFilename, Error> {
    let pyproject_toml = PyProjectToml::parse(&source_tree.join("pyproject.toml"))?;
    pyproject_toml.warn_build_system(uv_version, BuildKind::Wheel);
    crate::check_metadata_directory(source_tree, metadata_directory, &pyproject_toml)?;

    let filename = WheelFilename::new(
        pyproject_toml.name().clone(),
        pyproject_toml.version().clone(),
        LanguageTag::Python {
            major: 3,
            minor: None,
        },
        AbiTag::None,
        PlatformTag::Any,
    );

    let wheel_path = wheel_dir.join(filename.to_string());
    debug!("Writing wheel at `{}`", wheel_path.user_display());

    if wheel_path.exists() {
        fs_err::remove_file(&wheel_path)?;
    }

    let temp_file = uv_fs::tempfile_in(wheel_dir)?;
    let wheel_writer = ZipDirectoryWriter::new_wheel(temp_file.as_file());

    write_wheel(
        source_tree,
        &pyproject_toml,
        &filename,
        uv_version,
        wheel_writer,
        show_warnings,
    )?;

    temp_file
        .persist(&wheel_path)
        .map_err(|err| Error::Persist(wheel_path.clone(), err.error))?;

    Ok(filename)
}

/// List the files that would be included in a source distribution and their origin.
pub fn list_wheel(
    source_tree: &Path,
    uv_version: &str,
    show_warnings: bool,
) -> Result<(WheelFilename, FileList), Error> {
    let pyproject_toml = PyProjectToml::parse(&source_tree.join("pyproject.toml"))?;
    pyproject_toml.warn_build_system(uv_version, BuildKind::Wheel);

    let filename = WheelFilename::new(
        pyproject_toml.name().clone(),
        pyproject_toml.version().clone(),
        LanguageTag::Python {
            major: 3,
            minor: None,
        },
        AbiTag::None,
        PlatformTag::Any,
    );

    let mut files = FileList::new();
    let writer = ListWriter::new(&mut files);
    write_wheel(
        source_tree,
        &pyproject_toml,
        &filename,
        uv_version,
        writer,
        show_warnings,
    )?;
    Ok((filename, files))
}

fn write_wheel(
    source_tree: &Path,
    pyproject_toml: &PyProjectToml,
    filename: &WheelFilename,
    uv_version: &str,
    mut wheel_writer: impl DirectoryWriter,
    show_warnings: bool,
) -> Result<(), Error> {
    let settings = pyproject_toml.settings();

    let exclude_matcher = build_wheel_exclude_matcher(&settings)?;

    debug!("Adding content files to wheel");
    let (src_root, module_relative) = find_roots(
        source_tree,
        pyproject_toml,
        &settings.module_root,
        settings.module_name.as_ref(),
        settings.namespace,
        show_warnings,
    )?;

    let mut files_visited = 0;
    let mut written_directories = FxHashSet::<PathBuf>::default();
    for module_relative in module_relative {
        for entry in WalkDir::new(src_root.join(module_relative))
            .sort_by(compare_build_entries)
            .into_iter()
            .filter_entry(|entry| !exclude_matcher.is_match(entry.path()))
        {
            let entry = entry.map_err(|err| Error::WalkDir {
                root: source_tree.to_path_buf(),
                err,
            })?;

            files_visited += 1;
            if files_visited > 10000 {
                warn_user_once!(
                    "Visited more than 10,000 files for wheel build. \
                Consider using more constrained includes or more excludes."
                );
            }

            // We only want to take the module root, but since excludes start at the source tree root,
            // we strip higher than we iterate.
            let match_path = entry
                .path()
                .strip_prefix(source_tree)
                .expect("walkdir starts with root");
            let entry_path = entry
                .path()
                .strip_prefix(&src_root)
                .expect("walkdir starts with root");
            if exclude_matcher.is_match(match_path) {
                trace!("Excluding from module: {}", match_path.user_display());
                continue;
            }

            error_on_venv(entry.file_name(), entry.path())?;

            if entry.file_type().is_dir() {
                continue;
            }

            debug!("Adding to wheel: {}", entry_path.user_display());
            write_file_with_directories(
                &mut wheel_writer,
                &mut written_directories,
                Path::new(""),
                entry_path,
                entry.path(),
            )?;
        }
    }
    debug!("Visited {files_visited} files for wheel build");

    let metadata = pyproject_toml.to_metadata(source_tree)?;

    // Add the license files validated for the metadata.
    if !metadata.license_files.is_empty() {
        debug!("Adding license files");
        let license_dir = format!(
            "{}-{}.dist-info/licenses/",
            pyproject_toml.name().as_dist_info_name(),
            pyproject_toml.version()
        );

        let license_dir = Path::new(&license_dir);
        write_directory_once(&mut wheel_writer, &mut written_directories, license_dir)?;
        for license_file in &metadata.license_files {
            write_file_with_directories(
                &mut wheel_writer,
                &mut written_directories,
                license_dir,
                Path::new(license_file),
                &source_tree.join(license_file),
            )?;
        }
    }

    write_data_files(
        source_tree,
        pyproject_toml,
        settings.data.iter(),
        &exclude_matcher,
        &mut wheel_writer,
    )?;

    debug!("Adding metadata files to wheel");
    let dist_info_dir = write_dist_info(
        &mut wheel_writer,
        pyproject_toml,
        filename,
        &metadata,
        uv_version,
    )?;
    wheel_writer.close(&dist_info_dir)?;

    Ok(())
}

/// Build a wheel from the source tree and place it in the output directory.
pub fn build_editable(
    source_tree: &Path,
    wheel_dir: &Path,
    metadata_directory: Option<&Path>,
    uv_version: &str,
    show_warnings: bool,
) -> Result<WheelFilename, Error> {
    let pyproject_toml = PyProjectToml::parse(&source_tree.join("pyproject.toml"))?;
    pyproject_toml.warn_build_system(uv_version, BuildKind::Editable);
    let settings = pyproject_toml.settings();
    let exclude_matcher = build_wheel_exclude_matcher(&settings)?;

    crate::check_metadata_directory(source_tree, metadata_directory, &pyproject_toml)?;

    let filename = WheelFilename::new(
        pyproject_toml.name().clone(),
        pyproject_toml.version().clone(),
        LanguageTag::Python {
            major: 3,
            minor: None,
        },
        AbiTag::None,
        PlatformTag::Any,
    );

    let wheel_path = wheel_dir.join(filename.to_string());
    debug!("Writing wheel at `{}`", wheel_path.user_display());

    if wheel_path.exists() {
        fs_err::remove_file(&wheel_path)?;
    }

    let temp_file = uv_fs::tempfile_in(wheel_dir)?;
    let mut wheel_writer = ZipDirectoryWriter::new_editable(temp_file.as_file());

    debug!("Adding pth file to `{}`", wheel_path.user_display());
    // Check that a module root exists in the directory we're linking from the `.pth` file
    let (src_root, _module_relative) = find_roots(
        source_tree,
        &pyproject_toml,
        &settings.module_root,
        settings.module_name.as_ref(),
        settings.namespace,
        show_warnings,
    )?;

    wheel_writer.write_bytes(
        &format!("{}.pth", pyproject_toml.name().as_dist_info_name()),
        src_root.as_os_str().as_encoded_bytes(),
    )?;

    write_data_files(
        source_tree,
        &pyproject_toml,
        settings.data.iter(),
        &exclude_matcher,
        &mut wheel_writer,
    )?;

    debug!("Adding metadata files to: {}", wheel_path.user_display());
    let metadata = pyproject_toml.to_metadata(source_tree)?;
    let dist_info_dir = write_dist_info(
        &mut wheel_writer,
        &pyproject_toml,
        &filename,
        &metadata,
        uv_version,
    )?;
    wheel_writer.close(&dist_info_dir)?;

    temp_file
        .persist(&wheel_path)
        .map_err(|err| Error::Persist(wheel_path.clone(), err.error))?;

    Ok(filename)
}

/// Add files configured via `tool.uv.build-backend.data` to a wheel.
fn write_data_files<'data>(
    source_tree: &Path,
    pyproject_toml: &PyProjectToml,
    data: impl Iterator<Item = (&'static str, &'data Path)>,
    exclude_matcher: &GlobSet,
    wheel_writer: &mut impl DirectoryWriter,
) -> Result<(), Error> {
    let canonical_source_tree = source_tree.simple_canonicalize()?;

    for (name, directory) in data {
        let directory = normalize_path(directory);
        debug!(
            "Adding {name} data files from: {}",
            directory.user_display()
        );
        if directory
            .components()
            .next()
            .is_some_and(|component| !matches!(component, Component::CurDir | Component::Normal(_)))
        {
            return Err(Error::InvalidDataRoot {
                name: name.to_string(),
                path: directory.to_path_buf(),
            });
        }
        let data_root = source_tree.join(directory.as_ref());
        if !data_root
            .simple_canonicalize()?
            .starts_with(&canonical_source_tree)
        {
            return Err(Error::InvalidDataRoot {
                name: name.to_string(),
                path: directory.to_path_buf(),
            });
        }
        let data_dir = format!(
            "{}-{}.data/{}/",
            pyproject_toml.name().as_dist_info_name(),
            pyproject_toml.version(),
            name
        );

        wheel_subdir_from_globs(
            &data_root,
            &data_dir,
            &["**".to_string()],
            wheel_writer,
            &format!("tool.uv.build-backend.data.{name}"),
            Some((exclude_matcher, source_tree)),
        )?;
    }

    Ok(())
}

/// Build a globset matcher for all files that must be excluded from a wheel.
fn build_wheel_exclude_matcher(settings: &BuildBackendSettings) -> Result<GlobSet, Error> {
    let defaults = if settings.default_excludes {
        DEFAULT_EXCLUDES
    } else {
        &[]
    };
    let excludes = defaults.iter().copied().chain(
        settings
            .wheel_exclude
            .iter()
            .chain(&settings.source_exclude)
            .map(String::as_str),
    );
    debug!(
        "Wheel excludes: {:?}",
        excludes.clone().unique().collect::<Vec<_>>()
    );
    build_exclude_matcher(excludes)
}

/// Write the dist-info directory to the output directory without building the wheel.
pub fn metadata(
    source_tree: &Path,
    metadata_directory: &Path,
    uv_version: &str,
) -> Result<String, Error> {
    let pyproject_toml = PyProjectToml::parse(&source_tree.join("pyproject.toml"))?;
    pyproject_toml.warn_build_system(uv_version, BuildKind::Wheel);

    let filename = WheelFilename::new(
        pyproject_toml.name().clone(),
        pyproject_toml.version().clone(),
        LanguageTag::Python {
            major: 3,
            minor: None,
        },
        AbiTag::None,
        PlatformTag::Any,
    );

    debug!(
        "Writing metadata files to `{}`",
        metadata_directory.user_display()
    );
    let mut wheel_writer = FilesystemWriter::new(metadata_directory);
    let metadata = pyproject_toml.to_metadata(source_tree)?;
    let dist_info_dir = write_dist_info(
        &mut wheel_writer,
        &pyproject_toml,
        &filename,
        &metadata,
        uv_version,
    )?;
    wheel_writer.close(&dist_info_dir)?;

    Ok(dist_info_dir)
}

/// An entry in the `RECORD` file.
///
/// <https://packaging.python.org/en/latest/specifications/recording-installed-packages/#the-record-file>
struct RecordEntry {
    /// The path to the file relative to the package root.
    ///
    /// While the spec would allow backslashes, we always use portable paths with forward slashes.
    path: String,
    /// The urlsafe-base64-nopad encoded SHA256 of the files.
    hash: String,
    /// The size of the file in bytes.
    size: u64,
}

/// Read the input file and write it both to the hasher and the target file.
///
/// We're implementing this tee-ing manually since there is no sync `InspectReader` or std tee
/// function.
fn write_hashed(
    path: &str,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
) -> Result<RecordEntry, io::Error> {
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut buffer = vec![0; ZIP_STREAM_BUFFER_SIZE];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if read == 0 {
            // End of file
            break;
        }
        hasher.update(&buffer[..read]);
        writer.write_all(&buffer[..read])?;
        size += read as u64;
    }
    Ok(RecordEntry {
        path: path.to_string(),
        hash: base64.encode(hasher.finalize()),
        size,
    })
}

/// Write the `RECORD` file.
///
/// <https://packaging.python.org/en/latest/specifications/recording-installed-packages/#the-record-file>
fn write_record(
    writer: &mut dyn Write,
    dist_info_dir: &str,
    record: Vec<RecordEntry>,
) -> Result<(), Error> {
    let mut record_writer = csv::Writer::from_writer(writer);
    for entry in record {
        record_writer.write_record(&[
            entry.path,
            format!("sha256={}", entry.hash),
            entry.size.to_string(),
        ])?;
    }

    // We can't compute the hash or size for RECORD without modifying it at the same time.
    record_writer.write_record(&[
        format!("{dist_info_dir}/RECORD"),
        String::new(),
        String::new(),
    ])?;
    record_writer.flush()?;
    Ok(())
}

/// Build a globset matcher for excludes.
pub(crate) fn build_exclude_matcher<'a>(
    excludes: impl IntoIterator<Item = &'a str>,
) -> Result<GlobSet, Error> {
    let mut exclude_builder = GlobSetBuilder::new();
    let mut seen = FxHashSet::default();
    for exclude in excludes {
        if !seen.insert(exclude) {
            continue;
        }

        // Excludes are unanchored
        let exclude = if let Some(exclude) = exclude.strip_prefix("/") {
            Cow::Borrowed(exclude)
        } else {
            Cow::Owned(format!("**/{exclude}"))
        };
        let glob = PortableGlobParser::Uv
            .parse(&exclude)
            .map_err(|err| Error::PortableGlob {
                field: "tool.uv.build-backend.*-exclude".to_string(),
                source: err,
            })?;
        exclude_builder.add(glob);
    }
    drop(seen);
    let exclude_matcher = exclude_builder
        .build()
        .map_err(|err| Error::GlobSetTooLarge {
            field: "tool.uv.build-backend.*-exclude".to_string(),
            source: err,
        })?;
    Ok(exclude_matcher)
}

/// Add the files and directories matching from the source tree matching any of the globs in the
/// wheel subdirectory.
fn wheel_subdir_from_globs(
    src: &Path,
    target: &str,
    globs: impl IntoIterator<Item = impl AsRef<str>>,
    wheel_writer: &mut impl DirectoryWriter,
    // For error messages
    globs_field: &str,
    exclude_matcher: Option<(&GlobSet, &Path)>,
) -> Result<(), Error> {
    let license_files_globs: Vec<_> = globs
        .into_iter()
        .map(|license_files| {
            let license_files = license_files.as_ref();
            trace!(
                "Including {} at `{}` with `{}`",
                globs_field,
                src.user_display(),
                license_files
            );
            PortableGlobParser::Pep639.parse(license_files)
        })
        .collect::<Result<_, _>>()
        .map_err(|err| Error::PortableGlob {
            field: globs_field.to_string(),
            source: err,
        })?;
    let matcher =
        GlobDirFilter::from_globs(license_files_globs).map_err(|err| Error::GlobSetTooLarge {
            field: globs_field.to_string(),
            source: err,
        })?;

    let mut written_directories = FxHashSet::<PathBuf>::default();
    let target = Path::new(target);
    let is_excluded = |path: &Path| {
        exclude_matcher.is_some_and(|(exclude_matcher, source_tree)| {
            if let Ok(relative) = path.strip_prefix(source_tree) {
                exclude_matcher.is_match(relative)
            } else {
                true
            }
        })
    };

    for entry in WalkDir::new(src)
        .sort_by(compare_build_entries)
        .into_iter()
        .filter_entry(|entry| {
            // TODO(konsti): This should be prettier.
            let relative = entry
                .path()
                .strip_prefix(src)
                .expect("walkdir starts with root");

            // Fast path: Don't descend into a directory that can't be included.
            matcher.match_directory(relative) && !is_excluded(entry.path())
        })
    {
        let entry = entry.map_err(|err| Error::WalkDir {
            root: src.to_path_buf(),
            err,
        })?;

        // Skip the root path, which is already included as `target` prior to the loop.
        // (If `entry.path() == src`, then `relative` is empty, and `relative_licenses` is
        // `target`.)
        if entry.path() == src {
            continue;
        }

        // TODO(konsti): This should be prettier.
        let relative = entry
            .path()
            .strip_prefix(src)
            .expect("walkdir starts with root");

        if !matcher.match_path(relative, &entry) || is_excluded(entry.path()) {
            trace!("Excluding {}: {}", globs_field, relative.user_display());
            continue;
        }

        error_on_venv(entry.file_name(), entry.path())?;

        if entry.file_type().is_dir() {
            continue;
        }

        debug!("Adding for {}: {}", globs_field, relative.user_display());
        write_directory_once(wheel_writer, &mut written_directories, target)?;
        write_file_with_directories(
            wheel_writer,
            &mut written_directories,
            target,
            relative,
            entry.path(),
        )?;
    }
    Ok(())
}

/// Add `METADATA` and `entry_points.txt` to the dist-info directory.
///
/// Returns the name of the dist-info directory.
fn write_dist_info(
    writer: &mut dyn DirectoryWriter,
    pyproject_toml: &PyProjectToml,
    filename: &WheelFilename,
    metadata: &Metadata23,
    uv_version: &str,
) -> Result<String, Error> {
    let dist_info_dir = format!(
        "{}-{}.dist-info",
        pyproject_toml.name().as_dist_info_name(),
        pyproject_toml.version()
    );

    writer.write_directory(&dist_info_dir)?;

    // Add `WHEEL` and `WHEEL.json`.
    let wheel_info = WheelInfo::new(filename, uv_version);
    writer.write_bytes(
        &format!("{dist_info_dir}/WHEEL"),
        wheel_info.to_string().as_bytes(),
    )?;
    if uv_preview::is_enabled(PreviewFeature::MetadataJson) {
        writer.write_bytes(
            &format!("{dist_info_dir}/WHEEL.json"),
            &serde_json::to_vec(&wheel_info).map_err(Error::Json)?,
        )?;
    }

    // Add `entry_points.txt`.
    if let Some(entrypoint) = pyproject_toml.to_entry_points()? {
        writer.write_bytes(
            &format!("{dist_info_dir}/entry_points.txt"),
            entrypoint.as_bytes(),
        )?;
    }

    // Add `METADATA` and `METADATA.json`.
    writer.write_bytes(
        &format!("{dist_info_dir}/METADATA"),
        metadata.core_metadata_format().as_bytes(),
    )?;
    if uv_preview::is_enabled(PreviewFeature::MetadataJson) {
        writer.write_bytes(
            &format!("{dist_info_dir}/METADATA.json"),
            &serde_json::to_vec(metadata).map_err(Error::Json)?,
        )?;
    }

    // `RECORD` is added on closing.

    Ok(dist_info_dir)
}

/// The contents of the `WHEEL` and `WHEEL.json` files.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct WheelInfo {
    wheel_version: String,
    generator: String,
    root_is_purelib: bool,
    tags: Vec<String>,
}

impl WheelInfo {
    fn new(filename: &WheelFilename, uv_version: &str) -> Self {
        let mut tags = Vec::new();
        for python_tag in filename.python_tags() {
            for abi_tag in filename.abi_tags() {
                for platform_tag in filename.platform_tags() {
                    tags.push(format!("{python_tag}-{abi_tag}-{platform_tag}"));
                }
            }
        }
        Self {
            wheel_version: "1.0".to_string(),
            generator: format!("uv {uv_version}"),
            root_is_purelib: true,
            tags,
        }
    }
}

impl Display for WheelInfo {
    /// Returns the `WHEEL` file contents in its key-value format.
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Wheel-Version: {}", self.wheel_version)?;
        writeln!(f, "Generator: {}", self.generator)?;
        writeln!(f, "Root-Is-Purelib: {}", self.root_is_purelib)?;
        for tag in &self.tags {
            writeln!(f, "Tag: {tag}")?;
        }
        Ok(())
    }
}

enum WheelWriter<W: AsyncWrite + AsyncSeek + Unpin> {
    AsyncZip(ZipFileWriter<W>),
    Codec(Box<zip_codec::Builder<ZipEncoder<Compat<W>>>>),
}

impl<W: AsyncWrite + AsyncSeek + Unpin> WheelWriter<W> {
    fn new(writer: W, compression: zip_codec::CompressionMethod) -> Self {
        match ZipBackend::current() {
            ZipBackend::AsyncZip => Self::AsyncZip(ZipFileWriter::new(writer)),
            ZipBackend::ZipCodec => Self::Codec(Box::new(
                ZipEncoder::new(writer.compat_write())
                    .with_compression(compression)
                    .builder(),
            )),
        }
    }
}

/// ZIP archive (wheel) writer.
struct ZipDirectoryWriter<W: AsyncWrite + AsyncSeek + Unpin> {
    writer: WheelWriter<W>,
    compression: Compression,
    /// The entries in the `RECORD` file.
    record: Vec<RecordEntry>,
}

impl<W: AsyncWrite + AsyncSeek + Unpin> ZipDirectoryWriter<W> {
    // Include the Unix file type bits because `async_zip` writes this mode
    // directly to the ZIP external attributes. The sync `zip` crate adds
    // those bits internally when starting file and directory entries.
    const REGULAR_FILE_MODE: u16 = 0o100_644;
    const EXECUTABLE_FILE_MODE: u16 = 0o100_755;
    const DIRECTORY_MODE: u16 = 0o040_755;

    fn entry(path: &str, compression: Compression, mode: u16) -> ZipEntryBuilder {
        ZipEntryBuilder::new(path.to_string().into(), compression).unix_permissions(mode)
    }

    fn add_bytes(&mut self, path: &str, bytes: &[u8], mode: u16) -> Result<(), Error> {
        match &mut self.writer {
            WheelWriter::AsyncZip(writer) => {
                let entry = Self::entry(path, self.compression, mode);
                block_on(writer.write_entry_whole(entry, bytes))?;
            }
            WheelWriter::Codec(writer) => {
                block_on(writer.add_file(
                    path,
                    bytes,
                    EntryMetadata::default().executable(mode & 0o111 != 0),
                ))?;
            }
        }
        Ok(())
    }
}

struct SyncWriter<W> {
    writer: W,
}

impl<W> SyncWriter<W> {
    fn new(writer: W) -> Self {
        Self { writer }
    }
}

impl<W: Write + Unpin> AsyncWrite for SyncWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.get_mut().writer.write(buffer))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.get_mut().writer.flush())
    }

    fn poll_close(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(context)
    }
}

impl<W: Seek + Unpin> AsyncSeek for SyncWriter<W> {
    fn poll_seek(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        position: SeekFrom,
    ) -> Poll<io::Result<u64>> {
        Poll::Ready(self.get_mut().writer.seek(position))
    }
}

impl<W: Write + Seek + Unpin> ZipDirectoryWriter<SyncWriter<W>> {
    /// A wheel writer with deflate compression.
    fn new_wheel(writer: W) -> Self {
        Self {
            writer: WheelWriter::new(
                SyncWriter::new(writer),
                zip_codec::CompressionMethod::Deflate,
            ),
            compression: Compression::Deflate,
            record: Vec::new(),
        }
    }

    /// A wheel writer with no (stored) compression.
    ///
    /// Since editables are temporary, we save time be skipping compression and decompression.
    fn new_editable(writer: W) -> Self {
        Self {
            writer: WheelWriter::new(
                SyncWriter::new(writer),
                zip_codec::CompressionMethod::Stored,
            ),
            compression: Compression::Stored,
            record: Vec::new(),
        }
    }
}

struct EntryWriter<'writer, W: AsyncWrite + AsyncSeek + Unpin> {
    writer: Option<EntrySeekableWriter<'writer, W>>,
}

impl<'writer, W: AsyncWrite + AsyncSeek + Unpin> EntryWriter<'writer, W> {
    fn new(writer: EntrySeekableWriter<'writer, W>) -> Self {
        Self {
            writer: Some(writer),
        }
    }

    fn close(mut self) -> Result<(), Error> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        block_on(writer.close())?;
        Ok(())
    }
}

impl<W: AsyncWrite + AsyncSeek + Unpin> Write for EntryWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(io::Error::other(
                "wheel ZIP entry writer was already closed",
            ));
        };
        block_on(writer.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        block_on(writer.flush())
    }
}

impl<W: AsyncWrite + AsyncSeek + Unpin> DirectoryWriter for ZipDirectoryWriter<W> {
    fn write_bytes(&mut self, path: &str, bytes: &[u8]) -> Result<(), Error> {
        trace!("Adding `{}`", path);
        // Set appropriate permissions for metadata files (644 = rw-r--r--)
        self.add_bytes(path, bytes, Self::REGULAR_FILE_MODE)?;

        let hash = base64.encode(Sha256::new().chain_update(bytes).finalize());
        self.record.push(RecordEntry {
            path: path.to_string(),
            hash,
            size: bytes.len() as u64,
        });

        Ok(())
    }

    fn write_file(&mut self, path: &str, file: &Path) -> Result<(), Error> {
        trace!("Adding `{}` from `{}`", path, file.user_display());
        let metadata = file.metadata()?;
        // Preserve the executable bit, especially for scripts
        #[cfg(unix)]
        let executable_bit = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        // Windows has no executable bit
        #[cfg(not(unix))]
        let executable_bit = false;
        let mode = if executable_bit {
            Self::EXECUTABLE_FILE_MODE
        } else {
            Self::REGULAR_FILE_MODE
        };

        if metadata.len() <= WHOLE_FILE_ZIP_ENTRY_LIMIT {
            let bytes = fs_err::read(file)?;
            self.add_bytes(path, &bytes, mode)?;

            let hash = base64.encode(Sha256::new().chain_update(&bytes).finalize());
            self.record.push(RecordEntry {
                path: path.to_string(),
                hash,
                size: bytes.len() as u64,
            });
        } else {
            let mut reader = BufReader::new(File::open(file)?);
            let record = match &mut self.writer {
                WheelWriter::AsyncZip(writer) => {
                    let entry = Self::entry(path, self.compression, mode);
                    let mut writer =
                        EntryWriter::new(block_on(writer.write_entry_seekable(entry))?);
                    let record = write_hashed(path, &mut reader, &mut writer)?;
                    writer.close()?;
                    record
                }
                WheelWriter::Codec(writer) => {
                    let mut hash = Sha256::new();
                    let reader = tokio_util::io::InspectReader::new(
                        SyncReader::new(reader),
                        |bytes: &[u8]| hash.update(bytes),
                    );
                    block_on(writer.add_file(
                        path,
                        FilePayload::new(metadata.len(), reader),
                        EntryMetadata::default().executable(executable_bit),
                    ))?;
                    RecordEntry {
                        path: path.to_owned(),
                        hash: base64.encode(hash.finalize()),
                        size: metadata.len(),
                    }
                }
            };
            self.record.push(record);
        }
        Ok(())
    }

    fn write_directory(&mut self, directory: &str) -> Result<(), Error> {
        trace!("Adding directory `{}`", directory);
        let directory = if directory.ends_with('/') {
            directory.to_string()
        } else {
            format!("{directory}/")
        };
        match &mut self.writer {
            WheelWriter::AsyncZip(writer) => {
                let entry = Self::entry(&directory, Compression::Stored, Self::DIRECTORY_MODE);
                block_on(writer.write_entry_whole(entry, &[]))?;
            }
            WheelWriter::Codec(writer) => block_on(writer.add_directory(directory))?,
        }
        Ok(())
    }

    /// Write the `RECORD` file and the central directory.
    fn close(mut self, dist_info_dir: &str) -> Result<(), Error> {
        let record_path = format!("{dist_info_dir}/RECORD");
        trace!("Adding `{record_path}`");
        let record = mem::take(&mut self.record);
        let mut record_bytes = Vec::new();
        write_record(&mut record_bytes, dist_info_dir, record)?;
        self.add_bytes(&record_path, &record_bytes, Self::REGULAR_FILE_MODE)?;

        trace!("Adding central directory");
        match self.writer {
            WheelWriter::AsyncZip(writer) => {
                block_on(writer.close())?;
            }
            WheelWriter::Codec(writer) => block_on(writer.finish())?,
        }
        Ok(())
    }
}

struct FilesystemWriter {
    /// The virtualenv or metadata directory that add file paths are relative to.
    root: PathBuf,
    /// The entries in the `RECORD` file.
    record: Vec<RecordEntry>,
}

impl FilesystemWriter {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            record: Vec::new(),
        }
    }

    /// Add a file with the given name and return a writer for it.
    fn new_writer<'slf>(&'slf mut self, path: &str) -> Result<Box<dyn Write + 'slf>, Error> {
        trace!("Adding `{}`", path);
        Ok(Box::new(File::create(self.root.join(path))?))
    }
}

/// File system writer.
impl DirectoryWriter for FilesystemWriter {
    fn write_bytes(&mut self, path: &str, bytes: &[u8]) -> Result<(), Error> {
        trace!("Adding `{}`", path);
        let hash = base64.encode(Sha256::new().chain_update(bytes).finalize());
        self.record.push(RecordEntry {
            path: path.to_string(),
            hash,
            size: bytes.len() as u64,
        });

        Ok(fs_err::write(self.root.join(path), bytes)?)
    }
    fn write_file(&mut self, path: &str, file: &Path) -> Result<(), Error> {
        trace!("Adding `{}` from `{}`", path, file.user_display());
        let mut reader = BufReader::new(File::open(file)?);
        let mut writer = self.new_writer(path)?;
        let record = write_hashed(path, &mut reader, &mut writer)?;
        drop(writer);
        self.record.push(record);
        Ok(())
    }

    fn write_directory(&mut self, directory: &str) -> Result<(), Error> {
        trace!("Adding directory `{}`", directory);
        Ok(fs_err::create_dir(self.root.join(directory))?)
    }

    /// Write the `RECORD` file.
    fn close(mut self, dist_info_dir: &str) -> Result<(), Error> {
        let record = mem::take(&mut self.record);
        write_record(
            &mut self.new_writer(&format!("{dist_info_dir}/RECORD"))?,
            dist_info_dir,
            record,
        )?;

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use indoc::indoc;
    use insta::{assert_debug_snapshot, assert_snapshot};
    use std::path::Path;
    use std::str::FromStr;
    use tempfile::TempDir;
    use uv_distribution_filename::WheelFilename;
    use uv_fs::Simplified;
    use uv_normalize::PackageName;
    use uv_pep440::Version;
    use uv_platform_tags::{AbiTag, PlatformTag};
    use walkdir::WalkDir;

    #[test]
    fn test_exclude_matcher_deduplicates() -> Result<(), Error> {
        let matcher = build_exclude_matcher([
            "*.pyc",
            "/src/foo/private.txt",
            r"/src/foo/escaped\[name\].txt",
            "*.pyc",
            "/src/foo/private.txt",
        ])?;
        assert_eq!(matcher.len(), 3);

        assert!(matcher.is_match("src/foo/cache.pyc"));
        assert!(matcher.is_match("src/foo/private.txt"));
        assert!(matcher.is_match("src/foo/escaped[name].txt"));

        assert!(!matcher.is_match("src/foo/nested/private.txt"));
        assert!(!matcher.is_match("src/foo/escapedxnamex.txt"));
        Ok(())
    }

    #[test]
    fn test_wheel_exclude_defaults() -> Result<(), Error> {
        let mut settings = BuildBackendSettings::default();
        assert_eq!(build_wheel_exclude_matcher(&settings)?.len(), 3);

        settings.default_excludes = false;
        assert!(build_wheel_exclude_matcher(&settings)?.is_empty());

        settings.source_exclude = vec!["*.pyc".to_string(), "*.bin".to_string()];
        settings.wheel_exclude = vec!["*.bin".to_string(), "*.log".to_string()];
        assert_eq!(build_wheel_exclude_matcher(&settings)?.len(), 3);

        settings.default_excludes = true;
        let matcher = build_wheel_exclude_matcher(&settings)?;
        assert_eq!(matcher.len(), 5);
        assert!(matcher.is_match("src/foo/data.bin"));
        assert!(matcher.is_match("src/foo/output.log"));
        Ok(())
    }

    #[test]
    fn test_source_and_wheel_excludes() -> Result<(), Error> {
        let _preview = uv_preview::test::with_features(&[]);
        let source = TempDir::new()?;
        fs_err::create_dir_all(source.path().join("src/foo"))?;
        fs_err::write(
            source.path().join("pyproject.toml"),
            indoc! {r#"
                [project]
                name = "foo"
                version = "1.0.0"

                [tool.uv.build-backend]
                source-exclude = ["*.source", "*.source", "*.pyc"]
                wheel-exclude = ["*.wheel", "*.source"]

                [build-system]
                requires = ["uv_build>=0.12,<0.14"]
                build-backend = "uv_build"
            "#},
        )?;
        for name in [
            "__init__.py",
            "keep.txt",
            "omit.source",
            "omit.wheel",
            "cache.pyc",
        ] {
            fs_err::write(source.path().join("src/foo").join(name), "")?;
        }

        let (_, source_files) = crate::list_source_dist(source.path(), "1.0.0+test", false)?;
        let source_names = source_files.into_iter().map(|(name, _)| name).join("\n");
        assert_snapshot!(source_names, @"
        foo-1.0.0/PKG-INFO
        foo-1.0.0/pyproject.toml
        foo-1.0.0/pyproject.toml.orig
        foo-1.0.0/src/foo/__init__.py
        foo-1.0.0/src/foo/keep.txt
        foo-1.0.0/src/foo/omit.wheel
        ");

        let (_, wheel_files) = list_wheel(source.path(), "1.0.0+test", false)?;
        let wheel_names = wheel_files.into_iter().map(|(name, _)| name).join("\n");
        assert_snapshot!(wheel_names, @"
        foo/__init__.py
        foo/keep.txt
        foo-1.0.0.dist-info/WHEEL
        foo-1.0.0.dist-info/METADATA
        ");
        Ok(())
    }

    #[test]
    fn test_wheel_exclude_error_order() {
        let settings = BuildBackendSettings {
            wheel_exclude: vec!["*.pyc".to_string(), "../wheel".to_string()],
            source_exclude: vec!["../source".to_string()],
            ..BuildBackendSettings::default()
        };
        let error = build_wheel_exclude_matcher(&settings).expect_err("invalid wheel exclude");
        assert_debug_snapshot!(error, @r#"
        PortableGlob {
            field: "tool.uv.build-backend.*-exclude",
            source: ParentDirectory {
                glob: "**/../wheel",
                pos: 3,
            },
        }
        "#);
    }

    #[test]
    fn test_wheel() {
        let filename = WheelFilename::new(
            PackageName::from_str("foo").unwrap(),
            Version::from_str("1.2.3").unwrap(),
            LanguageTag::Python {
                major: 3,
                minor: None,
            },
            AbiTag::None,
            PlatformTag::Any,
        );

        assert_snapshot!(WheelInfo::new(&filename, "1.0.0+test").to_string(), @"
        Wheel-Version: 1.0
        Generator: uv 1.0.0+test
        Root-Is-Purelib: true
        Tag: py3-none-any
        ");
    }

    #[test]
    fn test_record() {
        let record = vec![RecordEntry {
            path: "built_by_uv/__init__.py".to_string(),
            hash: "ifhp5To6AGGlLAIz5kQtTXLegKii00BtnqC_05fteGU".to_string(),
            size: 37,
        }];

        let mut writer = Vec::new();
        write_record(&mut writer, "built_by_uv-0.1.0", record).unwrap();
        assert_snapshot!(String::from_utf8(writer).unwrap(), @"
        built_by_uv/__init__.py,sha256=ifhp5To6AGGlLAIz5kQtTXLegKii00BtnqC_05fteGU,37
        built_by_uv-0.1.0/RECORD,,
        ");
    }

    /// Snapshot all files from the prepare metadata hook.
    #[test]
    fn test_prepare_metadata() {
        let _preview = uv_preview::test::with_features(&[]);
        let metadata_dir = TempDir::new().unwrap();
        let built_by_uv = Path::new("../../test/packages/built-by-uv");
        metadata(built_by_uv, metadata_dir.path(), "1.0.0+test").unwrap();

        let mut files: Vec<_> = WalkDir::new(metadata_dir.path())
            .sort_by_file_name()
            .into_iter()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .strip_prefix(metadata_dir.path())
                    .expect("walkdir starts with root")
                    .portable_display()
                    .to_string()
            })
            .filter(|path| !path.is_empty())
            .collect();
        files.sort();
        assert_snapshot!(files.join("\n"), @"
        built_by_uv-0.1.0.dist-info
        built_by_uv-0.1.0.dist-info/METADATA
        built_by_uv-0.1.0.dist-info/RECORD
        built_by_uv-0.1.0.dist-info/WHEEL
        built_by_uv-0.1.0.dist-info/entry_points.txt
        ");

        let metadata_file = metadata_dir
            .path()
            .join("built_by_uv-0.1.0.dist-info/METADATA");
        assert_snapshot!(fs_err::read_to_string(metadata_file).unwrap(), @"
        Metadata-Version: 2.4
        Name: built-by-uv
        Version: 0.1.0
        Summary: A package to be built with the uv build backend that uses all features exposed by the build backend
        License-File: LICENSE-APACHE
        License-File: LICENSE-MIT
        License-File: third-party-licenses/PEP-401.txt
        Requires-Dist: anyio>=4,<5
        Requires-Python: >=3.12
        Description-Content-Type: text/markdown

        # built_by_uv

        A package to be built with the uv build backend that uses all features exposed by the build backend.
        ");

        let record_file = metadata_dir
            .path()
            .join("built_by_uv-0.1.0.dist-info/RECORD");
        assert_snapshot!(fs_err::read_to_string(record_file).unwrap(), @"
        built_by_uv-0.1.0.dist-info/WHEEL,sha256=JBpLtoa_WBz5WPGpRsAUTD4Dz6H0KkkdiKWCkfMSS1U,84
        built_by_uv-0.1.0.dist-info/entry_points.txt,sha256=-IO6yaq6x6HSl-zWH96rZmgYvfyHlH00L5WQoCpz-YI,50
        built_by_uv-0.1.0.dist-info/METADATA,sha256=m6EkVvKrGmqx43b_VR45LHD37IZxPYC0NI6Qx9_UXLE,474
        built_by_uv-0.1.0.dist-info/RECORD,,
        ");

        let wheel_file = metadata_dir
            .path()
            .join("built_by_uv-0.1.0.dist-info/WHEEL");
        assert_snapshot!(fs_err::read_to_string(wheel_file).unwrap(), @"
        Wheel-Version: 1.0
        Generator: uv 1.0.0+test
        Root-Is-Purelib: true
        Tag: py3-none-any
        ");
    }
}
