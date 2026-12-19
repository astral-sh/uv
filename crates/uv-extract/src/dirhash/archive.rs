//! Content-addressed identities for extracted wheel archives.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use async_zip::base::read::{WithEntry, ZipEntryReader};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use super::{DirhashError, DirhashTree};
use crate::Error;
use crate::archive_path::SanitizedArchivePath;

const ARCHIVE_DIGEST_LENGTH: usize = 24;
const BASE36_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const BASE36_RADIX: u16 = 36;

/// Files extracted with or without content hashes.
pub(crate) enum UnzipOutput {
    Unhashed(Vec<UnhashedFile>),
    Hashed {
        files: Vec<HashedFile>,
        tree: DirhashTree,
    },
}

/// A path-safe digest of an extracted wheel's contents and executable bits.
///
/// The digest is formatted as 24 lowercase base-36 characters, providing approximately 124 bits
/// of output entropy. Its alphabet is safe for case-insensitive filesystems.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ArchiveDigest(String);

impl ArchiveDigest {
    /// Combine the portable dirhash with a separate hash of the executable paths.
    pub fn new(dirhash: blake3::Hash, files: &[HashedFile]) -> Self {
        let executables = hash_executable_paths(files);

        // Even a wheel with no executables needs a distinct key, since an archive cached
        // by dirhash alone may contain executable files.
        let mut hasher = blake3::Hasher::new_derive_key("uv wheel archive v1");
        hasher.update(dirhash.as_bytes());
        hasher.update(executables.as_bytes());
        Self(encode_digest(&hasher.finalize()))
    }

    /// Return the complete path-safe digest string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<ArchiveDigest> for String {
    fn from(digest: ArchiveDigest) -> Self {
        digest.0
    }
}

fn is_windows_executable(path: &Path) -> bool {
    cfg!(windows)
        && path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

/// An extracted file without a content hash.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct UnhashedFile {
    path: PathBuf,
    size: u64,
    executable: bool,
}

impl UnhashedFile {
    pub(crate) fn new(path: PathBuf, size: u64, executable: bool) -> Self {
        let executable = executable || is_windows_executable(&path);
        Self {
            path,
            size,
            executable,
        }
    }

    /// Return the path of the extracted file within the archive.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the size of the extracted file in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Return whether the archive marks this file executable, or it is a Windows executable.
    pub fn is_executable(&self) -> bool {
        self.executable
    }
}

/// A file extracted from an archive, along with its content-addressing metadata.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HashedFile {
    path: SanitizedArchivePath,
    size: u64,
    digest: blake3::Hash,
    executable: bool,
    linked: bool,
}

impl HashedFile {
    pub(crate) fn new(
        path: SanitizedArchivePath,
        size: u64,
        digest: blake3::Hash,
        executable: bool,
    ) -> Self {
        let executable = executable || is_windows_executable(path.as_path());
        Self {
            path,
            size,
            digest,
            executable,
            linked: false,
        }
    }

    /// Return the path of the extracted file within the archive.
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// Whether extraction linked this file to an existing shared object.
    pub fn is_linked(&self) -> bool {
        self.linked
    }

    /// Apply the metadata from the central directory before changing any permissions.
    pub(crate) fn finish_streamed(
        mut self,
        target: &Path,
        path: &SanitizedArchivePath,
        executable: bool,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        // A different central path is only accepted with validation (and linking) disabled.
        if self.path != *path {
            debug_assert!(!self.linked);
            return Ok(Self::new(path.clone(), self.size, self.digest, executable));
        }
        if executable && !self.executable {
            self.make_private(target, buffer)?;
            self.executable = true;
        }
        Ok(self)
    }

    /// Break a tentative hardlink before changing its mode or writing to a file fork.
    pub(crate) fn make_private(
        &mut self,
        target: &Path,
        buffer: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if !self.linked {
            return Ok(());
        }
        let path = target.join(self.path());
        // The copy may be published under a different key. Verify it against the
        // bytes from the ZIP and bound the read even if the shared file grew.
        buffer.clear();
        fs_err::File::open(&path)
            .map_err(Error::CachedFileDetach)?
            .take(self.size + 1)
            .read_to_end(buffer)
            .map_err(Error::CachedFileDetach)?;
        if buffer.len() as u64 != self.size || blake3::hash(buffer) != self.digest {
            return Err(Error::CachedFileMismatch {
                path: self.path.to_path_buf(),
            });
        }
        fs_err::remove_file(&path).map_err(Error::CachedFileDetach)?;
        fs_err::File::create_new(&path)
            .map_err(Error::CachedFileDetach)?
            .write_all(buffer)
            .map_err(Error::CachedFileDetach)?;
        self.linked = false;
        Ok(())
    }

    /// Return whether the archive marks this file executable, or it is a Windows executable.
    pub fn is_executable(&self) -> bool {
        self.executable
    }

    /// Return a hex-encoded digest of the file's contents and executable status.
    ///
    /// This identifies shared file objects without changing the content digest used in directory
    /// hashes.
    pub fn object_digest_hex(&self) -> String {
        let mut hasher = blake3::Hasher::new_derive_key("uv archive file v0");
        hasher.update(self.digest.as_bytes());
        hasher.update(&[u8::from(self.is_executable())]);
        hasher.finalize().to_hex().to_string()
    }

    /// Return the size of the extracted file in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// A successfully extracted file, or an explicit directory that can affect the digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtractedEntry {
    Unhashed(UnhashedFile),
    Hashed(HashedFile),
    Directory(SanitizedArchivePath),
}

impl ExtractedEntry {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Unhashed(file) => file.path(),
            Self::Hashed(file) => file.path(),
            Self::Directory(path) => path.as_path(),
        }
    }

    pub(crate) fn size(&self) -> u64 {
        match self {
            Self::Unhashed(file) => file.size(),
            Self::Hashed(file) => file.size(),
            Self::Directory(_) => 0,
        }
    }
}

/// Resolve the immutable object for a file's contents and executable status.
/// Return `None` for private files. The object does not have to exist.
pub type FileLookup<'a> = dyn Fn(&HashedFile) -> Option<PathBuf> + Send + Sync + 'a;

/// Validate the copied size and CRC for a file entry.
pub(super) fn validate_file_entry(
    path: &Path,
    copied: u64,
    expected_size: u64,
    computed_crc32: u32,
    expected_crc32: u32,
) -> Result<(), Error> {
    if copied != expected_size {
        return Err(Error::BadUncompressedSize {
            path: path.to_path_buf(),
            computed: copied,
            expected: expected_size,
        });
    }

    if computed_crc32 != expected_crc32 {
        return Err(Error::BadCrc32 {
            path: path.to_path_buf(),
            computed: computed_crc32,
            expected: expected_crc32,
        });
    }

    Ok(())
}

/// A small ZIP entry whose uncompressed size and CRC have been verified.
pub(crate) struct BufferedEntry<'a> {
    bytes: &'a [u8],
}

impl<'a> BufferedEntry<'a> {
    /// Keep an extra byte to catch a ZIP header that understates the size.
    fn buffer(size: u64, scratch: &'a mut Vec<u8>) -> Option<&'a mut [u8]> {
        let size = usize::try_from(size).ok()?;
        if size >= super::HASH_BUFFER_SIZE {
            return None;
        }
        scratch.resize(super::HASH_BUFFER_SIZE, 0);
        Some(&mut scratch[..=size])
    }

    /// Check the indexed entry before seeking. A large entry will use the
    /// ordinary copy path and should only open its ZIP reader once.
    pub(super) fn try_read_indexed<R: futures::AsyncBufRead + futures::AsyncSeek + Unpin>(
        archive: &mut async_zip::base::read::seek::ZipFileReader<R>,
        index: usize,
        path: &SanitizedArchivePath,
        scratch: &'a mut Vec<u8>,
    ) -> Result<Option<Self>, Error> {
        let size = archive.file().entries()[index].uncompressed_size();
        let Some(buffer) = Self::buffer(size, scratch) else {
            return Ok(None);
        };
        futures::executor::block_on(std::pin::pin!(async move {
            let mut reader = archive.reader_with_entry(index).await?;
            Self::read(&mut reader, path, buffer).await.map(Some)
        }))
    }

    /// Leave a streamed entry untouched if it needs the ordinary copy path.
    pub(crate) async fn try_read<R: futures::AsyncBufRead + Unpin>(
        reader: &mut ZipEntryReader<'_, R, WithEntry<'_>>,
        path: &SanitizedArchivePath,
        scratch: &'a mut Vec<u8>,
    ) -> Result<Option<Self>, Error> {
        // With a data descriptor, the size and checksum can follow the payload.
        if reader.entry().data_descriptor() {
            return Ok(None);
        }
        let Some(buffer) = Self::buffer(reader.entry().uncompressed_size(), scratch) else {
            return Ok(None);
        };
        Self::read(reader, path, buffer).await.map(Some)
    }

    async fn read<R: futures::AsyncBufRead + Unpin>(
        reader: &mut ZipEntryReader<'_, R, WithEntry<'_>>,
        path: &SanitizedArchivePath,
        buffer: &'a mut [u8],
    ) -> Result<Self, Error> {
        let size = reader.entry().uncompressed_size();
        debug_assert_eq!(size, (buffer.len() - 1) as u64);
        let read = super::read_exact_or_eof(std::pin::pin!((&mut *reader).compat()), buffer)
            .await
            .map_err(Error::io_or_zip)?;
        // We stopped one byte past the declared size without measuring the full entry.
        if read == buffer.len() {
            return Err(Error::UncompressedSizeExceeded {
                path: path.to_path_buf(),
                expected: size,
            });
        }
        validate_file_entry(
            path.as_path(),
            read as u64,
            size,
            reader.compute_hash(),
            reader.entry().crc32(),
        )?;
        Ok(Self {
            bytes: &buffer[..read],
        })
    }

    pub(crate) fn size(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// Materialize the validated entry without ever overwriting an existing file.
    pub(crate) fn extract(
        self,
        relpath: SanitizedArchivePath,
        destination: &Path,
        executable: bool,
        lookup: &FileLookup<'_>,
    ) -> Result<HashedFile, Error> {
        let mut file = HashedFile::new(relpath, self.size(), blake3::hash(self.bytes), executable);
        if let Some(source) = lookup(&file)
            && fs_err::hard_link(source, destination).is_ok()
        {
            file.linked = true;
        } else {
            create_new_file(destination, &file.path)?
                .write_all(self.bytes)
                .map_err(Error::Io)?;
            #[cfg(unix)]
            if executable {
                make_executable(destination)?;
            }
        }
        Ok(file)
    }
}

/// Set all executable bits on a private file, as pip does for wheel entries.
/// See <https://github.com/pypa/pip/blob/3898741e29b7279e7bffe044ecfbe20f6a438b1e/src/pip/_internal/utils/unpacking.py#L88-L100>.
#[cfg(unix)]
pub(crate) fn make_executable(path: &Path) -> Result<(), Error> {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    let permissions = fs_err::metadata(path).map_err(Error::Io)?.permissions();
    if permissions.mode() & 0o111 == 0o111 {
        return Ok(());
    }

    fs_err::set_permissions(path, Permissions::from_mode(permissions.mode() | 0o111))
        .map_err(Error::Io)
}

/// Distinct archive paths can refer to the same file on disk. Never overwrite it.
pub(crate) fn create_new_file(
    path: &Path,
    relpath: &SanitizedArchivePath,
) -> Result<fs_err::File, Error> {
    fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| match err.kind() {
            io::ErrorKind::AlreadyExists => Error::DuplicateOutputPath {
                path: relpath.to_path_buf(),
            },
            _ => Error::Io(err),
        })
}

/// Build the shared directory hash tree from extracted file and directory entries.
pub(crate) fn directory_tree_from_extracted<'a>(
    files: &[HashedFile],
    directories: impl IntoIterator<Item = &'a SanitizedArchivePath>,
) -> Result<DirhashTree, DirhashError> {
    let mut tree = DirhashTree::default();

    for directory in directories {
        let path = digest_path(directory);
        if !path.is_empty() {
            tree.add_empty_dir(&path)?;
        }
    }

    for file in files {
        tree.add_file(&digest_path(&file.path), file.digest)?;
    }

    Ok(tree)
}

/// Hash the normalized paths of executable files independently of ZIP entry order.
fn hash_executable_paths(files: &[HashedFile]) -> blake3::Hash {
    let mut paths = files
        .iter()
        .filter(|file| file.is_executable())
        .map(|file| digest_path(&file.path))
        .collect::<Vec<_>>();
    paths.sort_unstable();

    let mut hasher = blake3::Hasher::new();
    for path in paths {
        hasher.update(path.as_bytes());
        hasher.update(&[0xff]); // Cannot occur in a UTF-8 path.
    }
    hasher.finalize()
}

/// Format a sanitized archive path with platform-independent separators.
fn digest_path(path: &SanitizedArchivePath) -> String {
    let mut normalized = String::new();
    for component in path.as_path() {
        if !normalized.is_empty() {
            normalized.push('/');
        }
        normalized.push_str(&component.to_string_lossy());
    }
    normalized
}

fn encode_digest(digest: &blake3::Hash) -> String {
    let mut value = *digest.as_bytes();
    let mut encoded = [b'0'; ARCHIVE_DIGEST_LENGTH];

    for digit in encoded.iter_mut().rev() {
        let mut remainder = 0u16;
        for byte in &mut value {
            let dividend = (remainder << 8) | u16::from(*byte);
            let quotient = dividend / BASE36_RADIX;
            debug_assert!(u8::try_from(quotient).is_ok());
            *byte = quotient.to_le_bytes()[0];
            remainder = dividend % BASE36_RADIX;
        }
        *digit = BASE36_ALPHABET[usize::from(remainder)];
    }

    encoded.into_iter().map(char::from).collect()
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use crate::Error;
    use crate::archive_path::SanitizedArchivePath;

    use super::{
        ARCHIVE_DIGEST_LENGTH, ArchiveDigest, HashedFile, UnhashedFile, digest_path,
        directory_tree_from_extracted, encode_digest, hash_executable_paths,
    };

    #[test]
    fn archive_digest_without_executables_is_distinct_from_dirhash() -> Result<(), Error> {
        let a = SanitizedArchivePath::from_archive_member("a.txt")?.expect("valid path");
        let c = SanitizedArchivePath::from_archive_member("b/c.txt")?.expect("valid path");
        let directory = SanitizedArchivePath::from_archive_member("b/d")?.expect("valid path");

        let files = [
            HashedFile::new(a, 5, blake3::hash(b"hello"), false),
            HashedFile::new(c, 7, blake3::hash(b"goodbye"), false),
        ];
        let dirhash = directory_tree_from_extracted(&files, [&directory])?.hash();
        let digest = ArchiveDigest::new(dirhash, &files);

        let encoded_dirhash = encode_digest(&dirhash);
        assert_eq!(encoded_dirhash, "xhg9bffqlabg1f3sq4i83jfb");
        assert_ne!(digest.as_str(), encoded_dirhash);
        assert_eq!(digest.as_str().len(), ARCHIVE_DIGEST_LENGTH);
        assert!(
            digest
                .as_str()
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        );
        Ok(())
    }

    #[test]
    fn archive_digest_ignores_entry_order() -> Result<(), Error> {
        let a = SanitizedArchivePath::from_archive_member("a")?.expect("valid path");
        let b = SanitizedArchivePath::from_archive_member("bin/b")?.expect("valid path");
        let mut files = [
            HashedFile::new(a, 1, blake3::hash(b"x"), true),
            HashedFile::new(b, 1, blake3::hash(b"y"), true),
        ];
        let dirhash = directory_tree_from_extracted(&files, [])?.hash();
        let digest = ArchiveDigest::new(dirhash, &files);
        files.reverse();
        assert_eq!(ArchiveDigest::new(dirhash, &files), digest);
        Ok(())
    }

    #[test]
    fn archive_digest_includes_file_contents() -> Result<(), Error> {
        let path = SanitizedArchivePath::from_archive_member("bin/tool")?.expect("valid path");
        let original = [HashedFile::new(path.clone(), 1, blake3::hash(b"x"), true)];
        let changed = [HashedFile::new(path, 1, blake3::hash(b"y"), true)];
        let original_tree = directory_tree_from_extracted(&original, [])?;
        let changed_tree = directory_tree_from_extracted(&changed, [])?;

        assert_eq!(
            hash_executable_paths(&original),
            hash_executable_paths(&changed)
        );
        assert_ne!(
            ArchiveDigest::new(original_tree.hash(), &original),
            ArchiveDigest::new(changed_tree.hash(), &changed)
        );
        Ok(())
    }

    #[test_case("tool", true, true; "executable_mode")]
    #[test_case("data", false, false; "non_executable_mode")]
    #[test_case("tool.EXE", false, cfg!(windows); "exe_extension")]
    fn extracted_file_executable_status(
        name: &str,
        executable: bool,
        expected: bool,
    ) -> Result<(), Error> {
        let path = SanitizedArchivePath::from_archive_member(name)?.expect("valid path");
        let unhashed = UnhashedFile::new(path.to_path_buf(), 1, executable);
        assert_eq!(unhashed.is_executable(), expected);
        let file = HashedFile::new(path, 1, blake3::hash(b"x"), executable);
        assert_eq!(file.is_executable(), expected);
        Ok(())
    }

    #[test]
    fn digest_path_uses_normalized_archive_path() -> Result<(), Error> {
        let path = SanitizedArchivePath::from_archive_member("example/../package/./data.txt")?;
        assert_eq!(
            path.as_ref().map(digest_path).as_deref(),
            Some("package/data.txt")
        );
        Ok(())
    }
}
