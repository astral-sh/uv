use std::path::{Component, Path, PathBuf};

use crate::{Error, validate_archive_member_name};

/// A normalized, relative path that is safe to extract from an archive.
#[derive(Debug, Clone, Eq, Hash, PartialEq)]
pub(crate) struct SanitizedArchivePath(PathBuf);

impl SanitizedArchivePath {
    /// Normalize an archive member name and ensure that it cannot escape the extraction root.
    ///
    /// Invalid filenames return an error; paths that escape the extraction root return `None`.
    ///
    /// See: <https://docs.rs/zip/latest/zip/read/struct.ZipFile.html#method.enclosed_name>
    pub(crate) fn from_archive_member(file_name: &str) -> Result<Option<Self>, Error> {
        validate_archive_member_name(file_name)?;

        let source = Path::new(file_name);
        // Avoid rebuilding paths that are already normalized. Counting separators also detects
        // repeated separators and `.` components that `components()` would otherwise skip.
        let normalized_length = source.components().try_fold(0, |length, component| {
            if let Component::Normal(component) = component {
                Some(length + component.len() + 1)
            } else {
                None
            }
        });
        if normalized_length == Some(file_name.len() + 1) {
            return Ok(Some(Self(source.to_path_buf())));
        }

        let mut path = PathBuf::with_capacity(file_name.len());
        for component in source.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => return Ok(None),
                Component::ParentDir => {
                    if !path.pop() {
                        return Ok(None);
                    }
                }
                Component::Normal(component) => path.push(component),
                Component::CurDir => (),
            }
        }

        // Rebuilding can turn a normal component like `C:module.py` into a Windows prefix.
        if let Some(Component::Prefix(_) | Component::RootDir) = path.components().next() {
            return Ok(None);
        }

        Ok(Some(Self(path)))
    }

    /// Resource forks and alternate streams can modify another entry.
    /// On volumes with DOS short names, a literal 8.3 alias can affect which
    /// name is assigned to a later entry, even on a Unix host.
    pub(crate) fn requires_ordered_writes(&self) -> bool {
        let path = self.0.to_string_lossy();
        if path.contains(':') {
            return true;
        }
        if !path.contains('~') && !path.contains("..") {
            return false;
        }
        self.0.iter().any(|component| {
            let name = component.to_string_lossy();
            let dos_name = name.trim_end_matches([' ', '.']);
            let (stem, extension) = dos_name.split_once('.').unwrap_or((dos_name, ""));
            name.eq_ignore_ascii_case("..namedfork")
                || (stem.contains('~')
                    && stem.chars().count() <= 8
                    && extension.chars().count() <= 3)
        })
    }

    /// Return the normalized path.
    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }

    /// Return the normalized path as a [`PathBuf`].
    pub(crate) fn to_path_buf(&self) -> PathBuf {
        self.0.clone()
    }

    /// Return the normalized path as an owned [`PathBuf`].
    pub(crate) fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use std::path::MAIN_SEPARATOR;

    use crate::Error;

    use super::SanitizedArchivePath;

    #[test_case("module.py", "module.py"; "file")]
    #[test_case("package/module.py", "package/module.py"; "nested_file")]
    #[test_case("package/../module.py", "module.py"; "parent_directory")]
    #[test_case("package/./subdir//module.py", "package/subdir/module.py"; "dot_and_double_separator")]
    #[test_case("./package/module.py", "package/module.py"; "leading_dot")]
    #[test_case("package//subdir/", "package/subdir"; "directory_with_extra_separators")]
    #[test_case("package/module.py/.", "package/module.py"; "trailing_dot")]
    fn archive_member_path_normalizes_safe_paths(
        file_name: &str,
        expected: &str,
    ) -> Result<(), Error> {
        let path = SanitizedArchivePath::from_archive_member(file_name)?.expect("valid path");
        assert_eq!(
            path.as_path()
                .to_string_lossy()
                .replace(MAIN_SEPARATOR, "/"),
            expected
        );
        Ok(())
    }

    #[test_case("../module.py"; "leading_parent")]
    #[test_case("package/../../module.py"; "nested_parent")]
    #[test_case("/module.py"; "absolute_path")]
    fn archive_member_path_rejects_paths_outside_root(file_name: &str) -> Result<(), Error> {
        assert_eq!(SanitizedArchivePath::from_archive_member(file_name)?, None);
        Ok(())
    }

    #[cfg(windows)]
    #[test_case("C:module.py"; "drive_relative")]
    #[test_case("C:/module.py"; "drive_absolute")]
    #[test_case(r"\module.py"; "rooted")]
    #[test_case(r"\\server\share\module.py"; "unc")]
    #[test_case(r"\\?\C:\module.py"; "verbatim")]
    #[test_case("package/../C:module.py"; "drive_after_parent")]
    #[test_case("package/../c:module.py"; "lowercase_drive_after_parent")]
    #[test_case("package/../C:subdir/module.py"; "drive_subdirectory_after_parent")]
    #[test_case("package/../C:../module.py"; "drive_parent_after_parent")]
    #[test_case("./C:module.py"; "drive_after_leading_dot")]
    #[test_case("package/./C:module.py"; "drive_after_nested_dot")]
    #[test_case("package//C:module.py"; "drive_after_double_separator")]
    #[test_case("package/C:module.py/."; "drive_before_dot")]
    #[test_case(r"package\..\C:module.py"; "drive_after_parent_with_backslashes")]
    fn archive_member_path_rejects_windows_prefixes(file_name: &str) -> Result<(), Error> {
        assert_eq!(SanitizedArchivePath::from_archive_member(file_name)?, None);
        Ok(())
    }

    #[test_case(""; "empty")]
    #[test_case("module\0.py"; "null")]
    #[test_case("module\n.py"; "newline")]
    #[test_case("module\t.py"; "tab")]
    fn archive_member_path_rejects_invalid_names(file_name: &str) {
        assert!(SanitizedArchivePath::from_archive_member(file_name).is_err());
    }
}
