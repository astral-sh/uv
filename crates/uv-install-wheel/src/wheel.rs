use std::collections::BTreeMap;
use std::fmt::Display;
use std::io;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use astral_mail_headers::Message;
use data_encoding::BASE64URL_NOPAD;
use fs_err as fs;
use fs_err::{DirEntry, File};
use itertools::Itertools;
use regex_automata::dfa::{Automaton, dense};
use regex_automata::{Input, util::syntax};
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};
use tracing::{debug, instrument, trace, warn};
use walkdir::WalkDir;

use uv_fs::{PortablePath, Simplified, normalize_path_under, persist_with_retry_sync, relative_to};
use uv_normalize::PackageName;
use uv_pypi_types::DirectUrl;
use uv_shell::escape_posix_for_single_quotes;
use uv_trampoline_builder::windows_script_launcher;
use uv_warnings::warn_user_once;

use crate::record::RecordEntry;
use crate::script::{EntryPoints, Script};
use crate::{Error, FormatError, Layout};

const SHELL_SHEBANG: &str = "#!/bin/sh\n";
const ENTRY_POINT_PREFIX: &str = "# -*- coding: utf-8 -*-\nimport sys\n";

/// A Python source encoding declaration, as defined by <https://peps.python.org/pep-0263/#defining-the-encoding>.
static SCRIPT_ENCODING: LazyLock<dense::DFA<Vec<u32>>> = LazyLock::new(|| {
    dense::Builder::new()
        .syntax(syntax::Config::new().utf8(false))
        .build(r"(?-u)^[ \t\x0c]*#[^\r\n]*?coding[:=][ \t]*([-_.a-zA-Z0-9]+)")
        .expect("valid script encoding regex")
});

/// Find a Python source encoding declaration, restoring the reader's position afterward.
fn find_script_encoding(script: &mut (impl BufRead + Seek)) -> io::Result<Option<Range<u64>>> {
    let dfa = &*SCRIPT_ENCODING;
    let mut state = dfa
        .start_state_forward(&Input::new(b""))
        .expect("valid script encoding start state");
    let script_start = script.stream_position()?;
    let mut position = script_start;
    let mut encoding_start = None;
    for byte in (&mut *script).bytes() {
        let byte = byte?;
        state = dfa.next_state(state, byte);
        // The encoding name is the final part of the pattern. The first matching prefix ends
        // at its first byte, and each subsequent matching prefix extends it by one byte.
        if dfa.is_match_state(dfa.next_eoi_state(state)) {
            encoding_start.get_or_insert(position);
        } else if encoding_start.is_some() || dfa.is_dead_state(state) {
            break;
        }
        position += 1;
    }
    script.seek(SeekFrom::Start(script_start))?;
    Ok(encoding_start.map(|start| start..position))
}

/// Wrapper script template function
///
/// <https://github.com/pypa/pip/blob/7f8a6844037fb7255cfd0d34ff8e8cf44f2598d4/src/pip/_vendor/distlib/scripts.py#L41-L48>
///
/// Script template slightly modified: removed `import re`, allowing scripts that never import `re` to load faster.
fn get_script_launcher(entry_point: &Script, shebang: &str) -> String {
    let Script {
        module, function, ..
    } = entry_point;

    let import_name = entry_point.import_name();

    format!(
        r#"{shebang}
{ENTRY_POINT_PREFIX}from {module} import {import_name}
if __name__ == "__main__":
    if sys.argv[0].endswith("-script.pyw"):
        sys.argv[0] = sys.argv[0][:-11]
    elif sys.argv[0].endswith(".exe"):
        sys.argv[0] = sys.argv[0][:-4]
    sys.exit({function}())
"#
    )
}

/// Shamelessly stolen (and updated for recent sha2)
/// <https://github.com/richo/hashing-copy/blob/d8dd2fdb63c6faf198de0c9e5713d6249cbb5323/src/lib.rs#L10-L52>
/// which in turn got it from std
/// <https://doc.rust-lang.org/1.58.0/src/std/io/copy.rs.html#128-156>
fn copy_and_hash(reader: &mut impl Read, writer: &mut impl Write) -> io::Result<(u64, String)> {
    // TODO: Do we need to support anything besides sha256?
    let mut hasher = Sha256::new();
    // Same buf size as std. Note that this number is important for performance
    let mut buf = vec![0; 8 * 1024];

    let mut written = 0;
    loop {
        let len = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(len) => len,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..len]);
        writer.write_all(&buf[..len])?;
        written += len as u64;
    }
    Ok((
        written,
        format!("sha256={}", BASE64URL_NOPAD.encode(&hasher.finalize())),
    ))
}

/// Format the shebang for a given Python executable.
///
/// Like pip, if a shebang is non-simple (too long or contains spaces), we use `/bin/sh` as the
/// executable.
///
/// See: <https://github.com/pypa/pip/blob/0ad4c94be74cc24874c6feb5bb3c2152c398a18e/src/pip/_vendor/distlib/scripts.py#L136-L165>
fn format_shebang(executable: impl AsRef<Path>, os_name: &str, relocatable: bool) -> String {
    // Convert the executable to a simplified path.
    let executable = executable.as_ref().simplified_display().to_string();

    // Validate the shebang.
    if os_name == "posix" {
        // The length of the full line: the shebang, plus the leading `#` and `!`, and a trailing
        // newline.
        let shebang_length = 2 + executable.len() + 1;

        // If the shebang is too long, or contains spaces, wrap it in `/bin/sh`.
        // Same applies for relocatable scripts (executable is relative to script dir, hence `dirname` trick)
        // (note: the Windows trampoline binaries natively support relative paths to executable)
        if shebang_length > 127 || executable.contains(' ') || relocatable {
            let executable = format!("'{}'", escape_posix_for_single_quotes(&executable));
            return format_shell_shebang(&executable, relocatable);
        }
    }

    format!("#!{executable}")
}

fn format_shell_shebang(executable: &str, relocatable: bool) -> String {
    let prefix = if relocatable {
        r#""$(dirname -- "$(realpath -- "$0")")"/"#
    } else {
        ""
    };
    format!("{SHELL_SHEBANG}'''exec' {prefix}{executable} \"$0\" \"$@\"\n' '''")
}

/// Quote an overlay interpreter whose path would be truncated in a direct shebang.
fn overlay_shell_shebang(executable: &Path) -> Option<String> {
    if !executable.as_os_str().as_encoded_bytes().contains(&b' ') {
        return None;
    }
    // Python parses the command as a string literal, including escapes like `\x`.
    let launcher = if executable.to_str().is_some_and(|path| !path.contains('\\')) {
        format_shebang(executable, "posix", false)
    } else {
        format_shell_shebang(&quote_executable_for_encoded_script(executable), false)
    };
    // The trailing comma makes this a tuple expression, so the shell command
    // doesn't become the script's module docstring.
    Some(format!("{launcher},\n"))
}

/// Rewrite a recognized Python launcher to use the interpreter in a temporary Unix environment.
pub fn rewrite_posix_script(script: &str, previous: &Path, executable: &Path) -> Option<String> {
    static RELOCATABLE: LazyLock<String> =
        LazyLock::new(|| format!("{}\n", format_shebang("python", "posix", true)));
    let strip = |path: &Path| {
        script
            .strip_prefix(&format!("#!{}\n", path.display()))
            // A nested `uv run --with` can copy a launcher from the outer overlay.
            .or_else(|| script.strip_prefix(&overlay_shell_shebang(path)?))
    };
    let body = script
        .strip_prefix(RELOCATABLE.as_str())
        .or_else(|| strip(previous))
        // An environment selected via `python3` may have scripts installed via `python`.
        .or_else(|| strip(Path::new(previous.to_str()?.strip_suffix('3')?)))?;
    // A shell prologue adds a Python statement. The entry point's initial import
    // guarantees there's no module docstring or future import to displace.
    if body.starts_with(ENTRY_POINT_PREFIX)
        && let Some(shebang) = overlay_shell_shebang(executable)
    {
        return Some(format!("{shebang}{body}"));
    }
    Some(format!("#!{}\n{body}", executable.display()))
}

/// Quote a shell executable so its path cannot become Python syntax after source decoding.
fn quote_executable_for_encoded_script(executable: &Path) -> String {
    let path_bytes = executable.as_os_str().as_encoded_bytes();
    // Command substitution removes trailing newlines, so leave them outside the substitution.
    let trailing_newlines = path_bytes
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\n')
        .count();
    // Only octal digits inside the substitution depend on the path. Quote the backslash
    // separately so a source codec such as `unicode_escape` cannot decode the octal sequence.
    let octal = path_bytes[..path_bytes.len() - trailing_newlines]
        .iter()
        .format_with(" ", |byte, formatter| {
            formatter(&format_args!(r"'\'0{byte:03o}"))
        });
    format!("\"$(printf %b {octal}){}\"", "\n".repeat(trailing_newlines))
}

/// Returns a [`PathBuf`] to `python[w].exe` for script execution.
///
/// <https://github.com/pypa/pip/blob/76e82a43f8fb04695e834810df64f2d9a2ff6020/src/pip/_vendor/distlib/scripts.py#L121-L126>
fn get_script_executable(python_executable: &Path, is_gui: bool) -> PathBuf {
    // Only check for `pythonw.exe` on Windows.
    if cfg!(windows) && is_gui {
        python_executable
            .file_name()
            .map(|name| {
                let new_name = name.to_string_lossy().replace("python", "pythonw");
                python_executable.with_file_name(new_name)
            })
            .filter(|path| path.is_file())
            .unwrap_or_else(|| python_executable.to_path_buf())
    } else {
        python_executable.to_path_buf()
    }
}

const RESERVED_SCRIPT_NAMES_ERROR: &[&str; 7] = &[
    "python", "pythonw", "python3", "graalpy", "pypy", "pypy2", "pypy3",
];
const RESERVED_VERSIONED_SCRIPT_NAME_PREFIX_ERROR: &str = "python3.";
const RESERVED_FREE_THREADED_SCRIPT_NAME_PREFIXES_ERROR: &[&str; 2] = &["python3.", "pythonw3."];
const RESERVED_SCRIPT_NAMES_WARN: &[&str; 2] = &["activate", "activate_this.py"];

/// Return the reserved interpreter name if a script would overwrite a Python executable.
///
/// Expects a lowercase string.
pub fn reserved_script_name(name: &str) -> Option<&str> {
    let normalized_name = name.strip_suffix(".py").unwrap_or(name);
    (RESERVED_SCRIPT_NAMES_ERROR.contains(&normalized_name)
        || normalized_name
            .strip_prefix(RESERVED_VERSIONED_SCRIPT_NAME_PREFIX_ERROR)
            .is_some_and(|minor| minor.parse::<u8>().is_ok())
        || RESERVED_FREE_THREADED_SCRIPT_NAME_PREFIXES_ERROR
            .iter()
            .any(|prefix| {
                normalized_name
                    .strip_circumfix(*prefix, 't')
                    .is_some_and(|minor| minor.parse::<u8>().is_ok())
            }))
    .then_some(normalized_name)
}

/// An unpacked wheel whose data directories cannot overwrite a reserved script.
pub(crate) struct ValidatedWheel<'wheel> {
    path: &'wheel Path,
}

impl<'wheel> ValidatedWheel<'wheel> {
    pub(crate) fn new(
        layout: &Layout,
        wheel: &'wheel Path,
        dist_info_prefix: &str,
    ) -> Result<Self, Error> {
        let data_dir = wheel.join(format!("{dist_info_prefix}.data"));
        for (source, destination) in [
            (data_dir.join("scripts"), &layout.scheme.scripts),
            (data_dir.join("data"), &layout.scheme.data),
        ] {
            if !source.is_dir() {
                continue;
            }

            for entry in WalkDir::new(&source).min_depth(1) {
                let entry = entry?;
                if entry.file_type().is_dir() {
                    continue;
                }

                let relative = relative_to(entry.path(), &source)?;
                validate_data_script_destination(
                    &destination.join(relative),
                    &layout.scheme.scripts,
                )?;
            }
        }

        Ok(Self { path: wheel })
    }

    pub(crate) fn as_path(&self) -> &Path {
        self.path
    }
}

fn validate_data_script_destination(target: &Path, scripts: &Path) -> Result<(), FormatError> {
    let Some(name) = target
        .strip_prefix(scripts)
        .ok()
        .filter(|relative| relative.components().count() == 1)
        .and_then(Path::to_str)
    else {
        return Ok(());
    };

    let normalized_name = name.to_ascii_lowercase();
    let normalized_name = normalized_name
        .strip_suffix(".exe")
        .unwrap_or(&normalized_name);
    if let Some(reserved) = reserved_script_name(normalized_name) {
        return Err(FormatError::ReservedScriptName {
            reserved: reserved.to_string(),
            declared: name.to_string(),
        });
    }

    Ok(())
}

/// A form of [`Script`] guaranteed by [`ValidatedScript::try_from_script`] to be constrained to
/// the scripts directory.
struct ValidatedScript<'script> {
    path: PathBuf,
    script: &'script Script,
}

impl<'script> ValidatedScript<'script> {
    fn try_from_script(script: &'script Script, layout: &Layout) -> Result<Self, Error> {
        let Some(path) = normalize_path_under(
            layout.scheme.scripts.join(&script.name),
            &layout.scheme.scripts,
        ) else {
            return Err(FormatError::InvalidScriptPath(script.name.clone()).into());
        };

        let name = relative_to(&path, &layout.scheme.scripts)?
            .to_string_lossy()
            .into_owned();

        if RESERVED_SCRIPT_NAMES_WARN.contains(&name.as_str()) || name.starts_with("activate.") {
            warn_user_once!(
                "The script name `{}` is reserved for virtual environment activation scripts.",
                name
            );
        }

        // Reserve launcher basenames emitted by `uv venv` across supported platforms.
        // Normalize casing before checking so wheel validity is portable.
        let lowercase_name = name.to_ascii_lowercase();
        if let Some(reserved) = reserved_script_name(&lowercase_name) {
            return Err(FormatError::ReservedScriptName {
                reserved: reserved.to_string(),
                declared: script.name.clone(),
            }
            .into());
        }

        let path = if cfg!(windows) {
            // On Windows we actually build an `.exe` wrapper.
            // FIXME: What are the in-reality rules here for name normalization?
            let normalized_name = name.strip_suffix(".py").unwrap_or(name.as_str());
            let name = normalized_name.to_string() + std::env::consts::EXE_SUFFIX;

            layout.scheme.scripts.join(name)
        } else {
            layout.scheme.scripts.join(name)
        };

        Ok(Self { path, script })
    }

    fn as_path(&self) -> &Path {
        &self.path
    }

    fn inner(&self) -> &Script {
        self.script
    }

    /// Return the script destination relative to `site_packages` for use in `RECORD`.
    ///
    /// Entry points are installed in the scripts directory, which may sit outside
    /// `site_packages`, so we use a lexical diff rather than stripping a prefix.
    fn relative_to_site_package(&self, site_packages: &Path) -> Result<PathBuf, Error> {
        pathdiff::diff_paths(self.as_path(), site_packages).ok_or_else(|| {
            Error::Io(io::Error::other(format!(
                "Could not find relative path for: {}",
                self.as_path().simplified_display()
            )))
        })
    }
}

/// Create the wrapper scripts in the bin folder of the venv for launching console scripts.
pub(crate) fn write_script_entrypoints(
    layout: &Layout,
    relocatable: bool,
    site_packages: &Path,
    entrypoints: &[Script],
    record: &mut Vec<RecordEntry>,
    is_gui: bool,
) -> Result<(), Error> {
    for script in entrypoints {
        let script = ValidatedScript::try_from_script(script, layout)?;
        let entrypoint_relative = script.relative_to_site_package(site_packages)?;

        // Generate the launcher script.
        let launcher_executable = get_script_executable(&layout.sys_executable, is_gui);
        let launcher_executable =
            get_relocatable_executable(launcher_executable, layout, relocatable)?;
        let launcher_python_script = get_script_launcher(
            script.inner(),
            &format_shebang(&launcher_executable, &layout.os_name, relocatable),
        );

        // If necessary, wrap the launcher script in a Windows launcher binary.
        if cfg!(windows) {
            write_file_recorded(
                site_packages,
                &entrypoint_relative,
                &windows_script_launcher(&launcher_python_script, is_gui, &launcher_executable)?,
                record,
            )?;
        } else {
            write_file_recorded(
                site_packages,
                &entrypoint_relative,
                &launcher_python_script,
                record,
            )?;

            // Make the launcher executable.
            #[cfg(unix)]
            {
                use std::fs::Permissions;
                use std::os::unix::fs::PermissionsExt;

                let path = script.as_path();
                let permissions = fs::metadata(path)?.permissions();
                if permissions.mode() & 0o111 != 0o111 {
                    fs::set_permissions(path, Permissions::from_mode(permissions.mode() | 0o111))?;
                }
            }
        }
    }
    Ok(())
}

/// A parsed `WHEEL` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WheelFile(FxHashMap<String, Vec<String>>);

impl WheelFile {
    /// Parse `WHEEL` file.
    ///
    /// > {distribution}-{version}.dist-info/WHEEL is metadata about the archive itself in the same
    /// > email message format:
    pub fn parse(wheel_text: &str) -> Result<Self, Error> {
        // {distribution}-{version}.dist-info/WHEEL is metadata about the archive itself in the same email message format:
        let data = parse_email_message_file(&mut wheel_text.as_bytes(), "WHEEL")?;

        // mkl_fft-1.3.6-58-cp310-cp310-manylinux2014_x86_64.whl has multiple Wheel-Version entries, we have to ignore that
        // like pip
        let wheel_version = data
            .get("Wheel-Version")
            .and_then(|wheel_versions| wheel_versions.first());
        let wheel_version = wheel_version
            .and_then(|wheel_version| wheel_version.split_once('.'))
            .ok_or_else(|| FormatError::InvalidWheelVersion(wheel_version.cloned()))?;
        // pip has some test wheels that use that ancient version,
        // and technically we only need to check that the version is not higher
        if wheel_version == ("0", "1") {
            warn!("Ancient wheel version 0.1 (expected is 1.0)");
            return Ok(Self(data));
        }
        // Check that installer is compatible with Wheel-Version. Warn if minor version is greater, abort if major version is greater.
        // Wheel-Version: 1.0
        if wheel_version.0 != "1" {
            return Err(
                FormatError::UnsupportedWheelMajorVersion(wheel_version.0.to_owned()).into(),
            );
        }
        if wheel_version.1 > "0" {
            warn!(
                "Warning: Unsupported wheel minor version (expected {}, got {})",
                0, wheel_version.1
            );
        }
        Ok(Self(data))
    }

    /// Whether the wheel should be installed into the `purelib` or `platlib` directory.
    pub(crate) fn lib_kind(&self) -> LibKind {
        // Determine whether Root-Is-Purelib == ‘true’.
        // If it is, the wheel is pure, and should be installed into purelib.
        let root_is_purelib = self
            .0
            .get("Root-Is-Purelib")
            .and_then(|root_is_purelib| root_is_purelib.first())
            .is_some_and(|root_is_purelib| root_is_purelib == "true");
        if root_is_purelib {
            LibKind::Pure
        } else {
            LibKind::Plat
        }
    }

    /// Return the list of wheel tags.
    pub fn tags(&self) -> Option<&[String]> {
        self.0.get("Tag").map(Vec::as_slice)
    }
}

/// Whether the wheel should be installed into the `purelib` or `platlib` directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LibKind {
    /// Install into the `purelib` directory.
    Pure,
    /// Install into the `platlib` directory.
    Plat,
}

/// Moves the files and folders in src to dest, updating the RECORD in the process
fn move_folder_recorded(
    src_dir: &Path,
    dest_dir: &Path,
    scripts: &Path,
    site_packages: &Path,
    record: &mut [RecordEntry],
) -> Result<(), Error> {
    let mut rename_or_copy = RenameOrCopy::default();
    for entry in WalkDir::new(src_dir) {
        let entry = entry?;
        let src = entry.path();
        // This is the base path for moving to the actual target for the data
        // e.g. for data it's without <..>.data/data/
        let relative_to_data = src
            .strip_prefix(src_dir)
            .expect("walkdir prefix must not change");
        // This is the path stored in RECORD
        // e.g. for data it's with .data/data/
        let relative_to_site_packages = src
            .strip_prefix(site_packages)
            .expect("prefix must not change");
        let target = dest_dir.join(relative_to_data);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry.depth() == 0 {
            // The root maps to the destination directory itself. Copying a file there would
            // stage it in the destination's parent, potentially outside the environment.
            return Err(FormatError::WheelDataNotDirectory(
                relative_to_site_packages.to_path_buf(),
            )
            .into());
        } else {
            validate_data_script_destination(&target, scripts)?;
            rename_or_copy.rename_or_copy(src, &target)?;
            let entry = record
                .iter_mut()
                .find(|entry| Path::new(&entry.path) == relative_to_site_packages)
                .ok_or_else(|| FormatError::RecordFile {
                    relative: relative_to_site_packages.to_path_buf(),
                    absolute: src.to_path_buf(),
                })?;
            entry.path = relative_to(&target, site_packages)?
                .portable_display()
                .to_string();
        }
    }
    Ok(())
}

/// Installs a single script (not an entrypoint).
///
/// Binary files are moved with a copy fallback, while we rewrite scripts' shebangs if applicable.
fn install_script(
    layout: &Layout,
    relocatable: bool,
    site_packages: &Path,
    record: &mut [RecordEntry],
    file: &DirEntry,
    #[allow(unused)] rename_or_copy: &mut RenameOrCopy,
) -> Result<(), Error> {
    let file_type = file.file_type()?;

    if file_type.is_dir() {
        return Err(FormatError::ScriptDirectory(file.path()).into());
    }

    if file_type.is_symlink() {
        let Ok(target) = file.path().canonicalize() else {
            return Err(FormatError::BrokenScriptSymlink(file.path()).into());
        };
        if target.is_dir() {
            return Err(FormatError::ScriptDirectorySymlink {
                path: file.path(),
                target,
            }
            .into());
        }
    }

    let script_absolute = layout.scheme.scripts.join(file.file_name());
    validate_data_script_destination(&script_absolute, &layout.scheme.scripts)?;
    let script_relative =
        pathdiff::diff_paths(&script_absolute, site_packages).ok_or_else(|| {
            Error::Io(io::Error::other(format!(
                "Could not find relative path for: {}",
                script_absolute.simplified_display()
            )))
        })?;

    let path = file.path();
    let mut script = BufReader::new(File::open(&path)?);

    // https://sphinx-locales.github.io/peps/pep-0427/#recommended-installer-features
    // > In wheel, scripts are packaged in {distribution}-{version}.data/scripts/.
    // > If the first line of a file in scripts/ starts with exactly b'#!python',
    // > rewrite to point to the correct interpreter. Unix installers may need to
    // > add the +x bit to these files if the archive was created on Windows.
    //
    // > The b'#!pythonw' convention is allowed. b'#!pythonw' indicates a GUI script
    // > instead of a console script.
    let placeholder_python = b"#!python";
    // scripts might be binaries, so we read an exact number of bytes instead of the first line as string
    let mut start = vec![0; placeholder_python.len()];
    match script.read_exact(&mut start) {
        Ok(()) => {}
        // Ignore scripts shorter than the buffer.
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(err) => return Err(Error::Io(err)),
    }
    let size_and_encoded_hash = if start == placeholder_python {
        // `#!pythonw` denotes a GUI script.
        let is_gui = script.fill_buf()?.first() == Some(&b'w');

        // Read the rest of the first line, one byte at a time, until we hit a newline.
        let mut byte = [0u8; 1];
        loop {
            match script.read_exact(&mut byte) {
                Ok(()) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    if byte[0] == b'\r' {
                        if script.fill_buf()?.first() == Some(&b'\n') {
                            script.consume(1);
                        }
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(Error::Io(err)),
            }
        }

        let executable = get_script_executable(&layout.sys_executable, is_gui);
        let executable = get_relocatable_executable(executable, layout, relocatable)?;
        let mut shebang = format_shebang(&executable, &layout.os_name, relocatable);
        let encoding = if shebang.starts_with(SHELL_SHEBANG) {
            // A multi-line launcher displaces the script's second line. Copy any source
            // encoding declaration into the launcher so Python still recognizes it.
            find_script_encoding(&mut script)?
        } else {
            None
        };

        let mut target = uv_fs::tempfile_in(&layout.scheme.scripts)?;
        let size_and_encoded_hash = if let Some(encoding) = encoding {
            let mut encoding_source = File::open(&path)?;
            encoding_source.seek(SeekFrom::Start(encoding.start))?;
            let executable = quote_executable_for_encoded_script(&executable);
            let shebang = format_shell_shebang(&executable, relocatable);
            let (shebang, launcher) = shebang.split_at(SHELL_SHEBANG.len());
            let mut contents = shebang
                .as_bytes()
                .chain(b"# coding: ".as_slice())
                .chain(encoding_source.take(encoding.end - encoding.start))
                .chain(b"\n".as_slice())
                .chain(launcher.as_bytes())
                .chain(b"\n".as_slice())
                .chain(script);
            copy_and_hash(&mut contents, &mut target)?
        } else {
            // Use appropriate line ending for the platform.
            shebang.push_str(if layout.os_name == "nt" { "\r\n" } else { "\n" });
            copy_and_hash(&mut shebang.as_bytes().chain(script), &mut target)?
        };

        persist_with_retry_sync(target, &script_absolute)?;
        fs::remove_file(&path)?;

        // Make the script executable. We just created the file, so we can set permissions directly.
        #[cfg(unix)]
        {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;

            let permissions = fs::metadata(&script_absolute)?.permissions();
            if permissions.mode() & 0o111 != 0o111 {
                fs::set_permissions(
                    script_absolute,
                    Permissions::from_mode(permissions.mode() | 0o111),
                )?;
            }
        }

        Some(size_and_encoded_hash)
    } else {
        // Reading and writing is slow (especially for large binaries), so we move them instead, if
        // we can. This also retains the file permissions. We _can't_ move (and must copy) if the
        // file permissions need to be changed, since we might not own the file.
        drop(script);

        #[cfg(unix)]
        {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;

            let permissions = fs::metadata(&path)?.permissions();
            if permissions.mode() & 0o111 == 0o111 {
                // If the permissions are already executable, we don't need to change them.
                // We fall back to copy when the file is on another drive.
                rename_or_copy.rename_or_copy(&path, &script_absolute)?;
            } else {
                // If we have to modify the permissions, copy the file, since we might not own it,
                // and we may not be allowed to change permissions on an unowned moved file.
                warn!(
                    "Copying script from `{}` to `{}` (permissions: {:o})",
                    path.simplified_display(),
                    script_absolute.simplified_display(),
                    permissions.mode()
                );

                uv_fs::copy_atomic_sync(&path, &script_absolute)?;

                fs::set_permissions(
                    script_absolute,
                    Permissions::from_mode(permissions.mode() | 0o111),
                )?;
            }
        }

        #[cfg(not(unix))]
        {
            // Retry when security software temporarily blocks the file.
            match uv_fs::with_retry_sync(&path, &script_absolute, "renaming", || {
                fs_err::rename(&path, &script_absolute)
            }) {
                Ok(()) => (),
                Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
                    // Fall back to copy only when the rename crosses devices.
                    debug!("Failed to rename, falling back to copy: {err}");
                    uv_fs::with_retry_sync(&path, &script_absolute, "copying", || {
                        fs_err::copy(&path, &script_absolute)?;
                        Ok(())
                    })?;
                }
                Err(err) => return Err(Error::Io(err)),
            }
        }

        None
    };

    // Find the existing entry in the `RECORD`.
    let relative_to_site_packages = path
        .strip_prefix(site_packages)
        .expect("Prefix must no change");
    let entry = record
        .iter_mut()
        .find(|entry| Path::new(&entry.path) == relative_to_site_packages)
        .ok_or_else(|| {
            // It should not be possible to error at this point, but filesystems and such.
            FormatError::RecordFile {
                relative: relative_to_site_packages.to_path_buf(),
                absolute: path.clone(),
            }
        })?;

    // Update the entry in the `RECORD`.
    entry.path = script_relative.portable_display().to_string();
    if let Some((size, encoded_hash)) = size_and_encoded_hash {
        entry.size = Some(size);
        entry.hash = Some(encoded_hash);
    }
    Ok(())
}

/// Move the files from the .data directory to the right location in the venv
#[instrument(skip_all)]
pub(crate) fn install_data(
    layout: &Layout,
    relocatable: bool,
    site_packages: &Path,
    data_dir: &Path,
    dist_name: &PackageName,
    console_scripts: &[Script],
    gui_scripts: &[Script],
    record: &mut [RecordEntry],
) -> Result<(), Error> {
    for entry in fs::read_dir(data_dir)? {
        let entry = entry?;
        let path = entry.path();

        match path.file_name().and_then(|name| name.to_str()) {
            Some("data") => {
                trace!(
                    ?dist_name,
                    "Installing data/data to `{}`",
                    layout.scheme.data.user_display()
                );
                // Move the content of the folder to the root of the venv
                move_folder_recorded(
                    &path,
                    &layout.scheme.data,
                    &layout.scheme.scripts,
                    site_packages,
                    record,
                )?;
            }
            Some("scripts") => {
                trace!(
                    ?dist_name,
                    "Installing data/scripts to `{}`",
                    layout.scheme.scripts.user_display()
                );
                let mut rename_or_copy = RenameOrCopy::default();
                let mut initialized = false;
                for file in fs::read_dir(path)? {
                    let file = file?;

                    // Couldn't find any docs for this, took it directly from
                    // https://github.com/pypa/pip/blob/b5457dfee47dd9e9f6ec45159d9d410ba44e5ea1/src/pip/_internal/operations/install/wheel.py#L565-L583
                    let name = file.file_name().to_string_lossy().to_string();
                    let match_name = name
                        .strip_suffix(".exe")
                        .or_else(|| name.strip_suffix("-script.py"))
                        .or_else(|| name.strip_suffix(".pya"))
                        .unwrap_or(&name);
                    if console_scripts
                        .iter()
                        .chain(gui_scripts)
                        .any(|script| script.name == match_name)
                    {
                        continue;
                    }

                    // Create the scripts directory, if it doesn't exist.
                    if !initialized {
                        fs::create_dir_all(&layout.scheme.scripts)?;
                        initialized = true;
                    }

                    install_script(
                        layout,
                        relocatable,
                        site_packages,
                        record,
                        &file,
                        &mut rename_or_copy,
                    )?;
                }
            }
            Some("headers") => {
                let target_path = layout.scheme.include.join(dist_name.as_str());
                trace!(
                    ?dist_name,
                    "Installing data/headers to `{}`",
                    target_path.user_display()
                );
                move_folder_recorded(
                    &path,
                    &target_path,
                    &layout.scheme.scripts,
                    site_packages,
                    record,
                )?;
            }
            Some("purelib") => {
                trace!(
                    ?dist_name,
                    "Installing data/purelib to `{}`",
                    layout.scheme.purelib.user_display()
                );
                move_folder_recorded(
                    &path,
                    &layout.scheme.purelib,
                    &layout.scheme.scripts,
                    site_packages,
                    record,
                )?;
            }
            Some("platlib") => {
                trace!(
                    ?dist_name,
                    "Installing data/platlib to `{}`",
                    layout.scheme.platlib.user_display()
                );
                move_folder_recorded(
                    &path,
                    &layout.scheme.platlib,
                    &layout.scheme.scripts,
                    site_packages,
                    record,
                )?;
            }
            _ => {
                return Err(FormatError::UnknownWheelDataType(entry.file_name()).into());
            }
        }
    }
    Ok(())
}

/// Write the content to a file and add the hash to the RECORD list
///
/// We still the path in the absolute path to the site packages and the relative path in the
/// site packages because we must only record the relative path in RECORD
fn write_file_recorded(
    site_packages: &Path,
    relative_path: &Path,
    content: impl AsRef<[u8]>,
    record: &mut Vec<RecordEntry>,
) -> Result<(), Error> {
    debug_assert!(
        !relative_path.is_absolute(),
        "Path must be relative: {}",
        relative_path.display()
    );

    uv_fs::write_atomic_sync(site_packages.join(relative_path), content.as_ref())?;

    let hash = Sha256::new().chain_update(content.as_ref()).finalize();
    let encoded_hash = format!("sha256={}", BASE64URL_NOPAD.encode(&hash));
    record.push(RecordEntry {
        path: relative_path.portable_display().to_string(),
        hash: Some(encoded_hash),
        size: Some(content.as_ref().len() as u64),
    });
    Ok(())
}

/// Adds `INSTALLER`, `REQUESTED` and `direct_url.json` to the .dist-info dir
pub(crate) fn write_installer_metadata<Cache: serde::Serialize, Build: serde::Serialize>(
    site_packages: &Path,
    dist_info_prefix: &str,
    requested: bool,
    direct_url: Option<&DirectUrl>,
    cache_info: Option<&Cache>,
    build_info: Option<&Build>,
    installer: Option<&str>,
    record: &mut Vec<RecordEntry>,
) -> Result<(), Error> {
    let dist_info_dir = PathBuf::from(format!("{dist_info_prefix}.dist-info"));
    if requested {
        write_file_recorded(site_packages, &dist_info_dir.join("REQUESTED"), "", record)?;
    }
    if let Some(direct_url) = direct_url {
        write_file_recorded(
            site_packages,
            &dist_info_dir.join("direct_url.json"),
            serde_json::to_string(direct_url)?.as_bytes(),
            record,
        )?;
    }
    if let Some(cache_info) = cache_info {
        write_file_recorded(
            site_packages,
            &dist_info_dir.join("uv_cache.json"),
            serde_json::to_string(cache_info)?.as_bytes(),
            record,
        )?;
    }
    if let Some(build_info) = build_info {
        write_file_recorded(
            site_packages,
            &dist_info_dir.join("uv_build.json"),
            serde_json::to_string(build_info)?.as_bytes(),
            record,
        )?;
    }
    if let Some(installer) = installer {
        write_file_recorded(
            site_packages,
            &dist_info_dir.join("INSTALLER"),
            installer,
            record,
        )?;
    }
    Ok(())
}

/// Get the path to the Python executable for the [`Layout`], based on whether the wheel should
/// be relocatable.
///
/// Returns `sys.executable` if the wheel is not relocatable; otherwise, returns a path relative
/// to the scripts directory.
fn get_relocatable_executable(
    executable: PathBuf,
    layout: &Layout,
    relocatable: bool,
) -> Result<PathBuf, Error> {
    Ok(if relocatable {
        pathdiff::diff_paths(&executable, &layout.scheme.scripts).ok_or_else(|| {
            Error::Io(io::Error::other(format!(
                "Could not find relative path for: {}",
                executable.simplified_display()
            )))
        })?
    } else {
        executable
    })
}

/// Reads the record file
/// <https://www.python.org/dev/peps/pep-0376/#record>
pub fn read_record_into_iter(
    record: impl Read,
) -> impl Iterator<Item = Result<RecordEntry, Error>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .escape(Some(b'"'))
        .from_reader(record)
        .into_deserialize()
        .map(|entry| {
            let entry: RecordEntry = entry?;
            Ok(RecordEntry {
                // selenium uses absolute paths for some reason
                path: entry.path.trim_start_matches('/').to_string(),
                ..entry
            })
        })
}

pub fn read_record(record: impl Read) -> Result<Vec<RecordEntry>, Error> {
    read_record_into_iter(record).collect()
}

pub(crate) fn write_record(
    site_packages: &Path,
    dist_info_prefix: &str,
    mut record: Vec<RecordEntry>,
) -> Result<(), Error> {
    // A file relocated from `.data` can link the installed RECORD back to the wheel cache.
    // Write a new file in the same directory so we can replace the link atomically.
    let dist_info = site_packages.join(format!("{dist_info_prefix}.dist-info"));
    let temp_file = uv_fs::tempfile_in(&dist_info)?;
    let mut record_writer = csv::WriterBuilder::new()
        .has_headers(false)
        .escape(b'"')
        .from_writer(temp_file);
    record.sort();
    for entry in record {
        record_writer.serialize(entry)?;
    }
    let temp_file = record_writer
        .into_inner()
        .map_err(csv::IntoInnerError::into_error)?;
    persist_with_retry_sync(temp_file, dist_info.join("RECORD"))?;
    Ok(())
}

/// Validate the RECORD and heal missing or invalid RECORD files.
///
/// The [wheel specification] (currently) requires `RECORD` in the `.dist-info` directory.
/// uv accepts wheels that omit it because we can generate it from the list of unpacked files.
/// See the [discussion on deprecating hashes and file sizes in `RECORD`][discussion].
///
/// This ensures that all unpacked wheels have a record that matches the contents, and uninstall can't
/// remove files that don't belong to the wheel.
///
/// This function is given both the location of the unpacked wheel and the list of files from the
/// wheel that were unpacked to avoid a walkdir for this check.
///
/// Returns the relative path to the `RECORD` file if it was created or rewritten.
///
/// [wheel specification]: https://packaging.python.org/en/latest/specifications/binary-distribution-format/#the-dist-info-directory
/// [discussion]: https://discuss.python.org/t/deprecate-hashes-and-file-sizes-in-record/110533
pub fn validate_and_heal_record<'a>(
    wheel_dir: &Path,
    unpacked_wheel: impl IntoIterator<Item = (&'a Path, u64)>,
    dist: impl Display,
) -> Result<Option<PathBuf>, Error> {
    // On the filesystem: The unpacked files of the wheel.
    let mut files: BTreeMap<&Path, u64> = unpacked_wheel.into_iter().collect();

    // In the record: The files we expect in the wheel.
    let dist_info_prefix = find_dist_info(wheel_dir)?;
    let dist_info_dir = format!("{dist_info_prefix}.dist-info");
    let record_path = Path::new(&dist_info_dir).join("RECORD");
    // Generate a missing archive member, but propagate I/O errors opening an extracted file.
    let has_record_file = files.contains_key(record_path.as_path());
    let mut record = if has_record_file {
        read_record(File::open(wheel_dir.join(&record_path))?)?
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(wheel_dir.join(&record_path))?;
        Vec::new()
    };

    // Remove matching files from both collections.
    let mut extra_record_entries = Vec::new();
    record.retain(|entry| {
        let path = Path::new(&entry.path);
        if files.remove(path).is_some() {
            return true;
        }
        // Allow non-canonical spellings such as `./foo`.
        if files.remove(uv_fs::normalize_path(path).as_ref()).is_some() {
            return true;
        }
        extra_record_entries.push(path.to_path_buf());
        false
    });

    if !files.is_empty() {
        // Deprecated, but not listed in RECORD if used.
        files.remove(Path::new(&dist_info_dir).join("RECORD.jws").as_path());
        files.remove(Path::new(&dist_info_dir).join("RECORD.p7s").as_path());
    }

    // If the RECORD was correct, there were no extra entries in the record and no missing entries
    // that weren't removed from files.
    if has_record_file && extra_record_entries.is_empty() && files.is_empty() {
        return Ok(None);
    }

    if !extra_record_entries.is_empty() {
        debug!(
            "Files `{}` are listed in `RECORD` but missing from the wheel archive for `{dist}`",
            extra_record_entries
                .iter()
                .map(Simplified::simplified_display)
                .join("`, `")
        );
    }
    if has_record_file {
        if !files.is_empty() {
            debug!(
                "Files `{}` are in the wheel archive for `{dist}` but missing from `RECORD`",
                files
                    .keys()
                    .map(Simplified::simplified_display)
                    .join("`, `")
            );
        }
        debug!("Rewriting `RECORD` to match actual wheel contents for {dist}");
    } else {
        debug!("Creating missing `RECORD` for {dist}");
        record.push(RecordEntry {
            path: PortablePath::from(record_path.as_path()).to_string(),
            hash: None,
            size: None,
        });
    }

    // We already removed RECORD entries with no matching unpacked file, now add files that
    // were unpacked but not listed in RECORD.
    for (path, size) in files {
        record.push(RecordEntry {
            // RECORD entries always use forward slashes, even on Windows.
            path: PortablePath::from(path).to_string(),
            // We don't heal the hash. It's not validated anyway (pip doesn't), and by rules of
            // the spec the wheel would have been rejected anyway (if the spec would have been
            // enforced).
            hash: None,
            size: Some(size),
        });
    }
    write_record(wheel_dir, &dist_info_prefix, record)?;
    Ok(Some(record_path))
}

/// Parse a file with email message format such as WHEEL and METADATA
fn parse_email_message_file(
    file: impl Read,
    filename: &'static str,
) -> Result<FxHashMap<String, Vec<String>>, Error> {
    let mut data: FxHashMap<String, Vec<String>> = FxHashMap::default();

    let file = BufReader::new(file);
    let content = file.bytes().collect::<Result<Vec<u8>, _>>()?;

    let message = Message::parse(&content);
    for header in message.headers() {
        let name = header.name().to_owned();
        let mut value = header
            .decoded_value()
            .map_err(|error| FormatError::DecodeHeader { filename, error })?
            .into_owned();

        // Trim the value only if needed
        let trimmed_value = value.trim();
        if value != trimmed_value {
            value = trimmed_value.to_string();
        }

        data.entry(name).or_default().push(value);
    }

    Ok(data)
}

/// Find the prefix of the unique `dist-info` directory in an unzipped wheel.
///
/// See: <https://github.com/PyO3/python-pkginfo-rs>
///
/// See: <https://github.com/pypa/pip/blob/36823099a9cdd83261fdbc8c1d2a24fa2eea72ca/src/pip/_internal/utils/wheel.py#L38>
pub(crate) fn find_dist_info(path: impl AsRef<Path>) -> Result<String, Error> {
    // Iterate over `path` to find the `.dist-info` directory. It should be at the top-level,
    // and wheels must contain exactly one.
    let mut dist_info = fs::read_dir(path.as_ref())?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "dist-info") {
                    return Some(path);
                }
            }
            None
        })
        .collect::<Vec<_>>();
    dist_info.sort();

    match dist_info.as_slice() {
        [] => Err(FormatError::MissingDistInfo.into()),
        [path] => {
            let prefix = path.file_stem().ok_or(FormatError::MissingDistInfo)?;
            Ok(prefix.to_string_lossy().into_owned())
        }
        _ => Err(FormatError::MultipleDistInfo(dist_info).into()),
    }
}

/// Read the `dist-info` metadata from a directory.
pub(crate) fn dist_info_metadata(
    dist_info_prefix: &str,
    wheel: impl AsRef<Path>,
) -> Result<Vec<u8>, Error> {
    let metadata_file = wheel
        .as_ref()
        .join(format!("{dist_info_prefix}.dist-info/METADATA"));
    Ok(fs::read(metadata_file)?)
}

/// Parses the `entry_points.txt` entry in the wheel for console scripts
///
/// Returns (`script_name`, module, function)
///
/// Extras declared by an entry point are accepted but ignored.
pub(crate) fn parse_scripts(
    wheel: impl AsRef<Path>,
    dist_info_prefix: &str,
    python_minor: u8,
) -> Result<(Vec<Script>, Vec<Script>), Error> {
    let entry_points_path = wheel
        .as_ref()
        .join(format!("{dist_info_prefix}.dist-info/entry_points.txt"));

    let EntryPoints {
        console_scripts,
        gui_scripts,
    } = EntryPoints::read(entry_points_path, python_minor)?;

    Ok((console_scripts, gui_scripts))
}

/// Rename a file with a fallback to copy that switches over on the first failure.
#[derive(Default, Copy, Clone)]
enum RenameOrCopy {
    #[default]
    Rename,
    Copy,
}

impl RenameOrCopy {
    /// Try to rename, and on failure, copy.
    ///
    /// Usually, source and target are on the same device, so we can rename, but if that fails, we
    /// have to copy. If renaming failed once, we switch to copy permanently.
    fn rename_or_copy(&mut self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        if let Self::Rename = self {
            match fs_err::rename(from.as_ref(), to.as_ref()) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    *self = Self::Copy;
                    debug!("Failed to rename, falling back to copy: {err}");
                }
            }
        }
        // Like rename, replace the destination even if it links to a cached file.
        uv_fs::copy_atomic_sync(from, to)
    }
}

#[cfg(test)]
mod test {
    use std::assert_matches;
    use std::io::{self, BufReader, Cursor, ErrorKind, Seek};
    use std::path::Path;

    use anyhow::Result;
    use assert_fs::prelude::*;
    use indoc::{formatdoc, indoc};

    #[cfg(unix)]
    use super::RenameOrCopy;
    use super::{
        Error, RecordEntry, Script, WheelFile, find_script_encoding, format_shebang,
        get_script_executable, parse_email_message_file, parse_scripts, read_record,
        write_installer_metadata, write_record,
    };

    #[test]
    fn test_write_record_replaces_hardlink() -> Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let cached = dir.child("cached");
        cached.write_str("original")?;
        let dist_info = dir.child("foo-1.0.dist-info");
        dist_info.create_dir_all()?;
        let record = dist_info.child("RECORD");
        fs_err::hard_link(&cached, &record)?;

        let entries = read_record(b"foo.py,,4\n".as_slice())?;
        write_record(dir.path(), "foo-1.0", entries)?;

        cached.assert("original");
        record.assert("foo.py,,4\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_data_copy_replaces_symlink() -> Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let cached = dir.child("cached");
        cached.write_str("original")?;
        let destination = dir.child("destination");
        fs_err::os::unix::fs::symlink(&cached, &destination)?;
        let source = dir.child("source");
        source.write_str("new")?;

        // Start in copy mode to exercise the fallback without a second filesystem.
        RenameOrCopy::Copy.rename_or_copy(&source, &destination)?;

        cached.assert("original");
        destination.assert("new");
        Ok(())
    }

    #[test]
    fn test_parse_email_message_file() {
        let text = indoc! {"
            Wheel-Version: 1.0
            Generator: bdist_wheel (0.37.1)
            Root-Is-Purelib: false
            Tag: cp38-cp38-manylinux_2_17_x86_64
            Tag: cp38-cp38-manylinux2014_x86_64
        "};

        parse_email_message_file(&mut text.as_bytes(), "WHEEL").unwrap();
    }

    #[test]
    fn test_parse_email_message_file_with_trimmed_value() {
        let text = indoc! {"
            Wheel-Version: 1.0
            Generator: bdist_wheel (0.37.1)
            Root-Is-Purelib: false
            Tag:        cp38-cp38-manylinux_2_17_x86_64
        "};

        let wheel = parse_email_message_file(&mut text.as_bytes(), "WHEEL").unwrap();
        let tags = &wheel["Tag"];
        let tag = tags
            .first()
            .expect("Expected one tag inside the WHEEL file");
        assert_eq!(tag, "cp38-cp38-manylinux_2_17_x86_64");
    }

    #[test]
    fn test_parse_email_message_file_is_skipping_keys_with_space() {
        let text = indoc! {"
            Wheel-Version: 1.0
            Generator: bdist_wheel (0.37.1)
            Root-Is-Purelib: false
              Tag  : cp38-cp38-manylinux_2_17_x86_64
        "};

        let wheel = parse_email_message_file(&mut text.as_bytes(), "WHEEL").unwrap();
        assert!(!wheel.contains_key("Tag"));
        assert_eq!(3, wheel.keys().len());
    }

    #[test]
    fn test_parse_email_message_file_with_value_starting_with_linesep_and_two_space() {
        // Check: https://files.pythonhosted.org/packages/0c/b7/ecfdce6368cc3664d301f7f52db4fe1004aa7da7a12c4a9bf1de534ff6ab/ziglang-0.13.0-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl
        let text = indoc! {"
            Wheel-Version: 1.0
            Generator: ziglang make_wheels.py
            Root-Is-Purelib: false
            Tag:
              py3-none-manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_1_aarch64
        "};

        parse_email_message_file(&mut text.as_bytes(), "WHEEL").unwrap();
    }

    #[test]
    fn test_parse_wheel_version() {
        fn wheel_with_version(version: &str) -> String {
            formatdoc! {"
                Wheel-Version: {}
                Generator: bdist_wheel (0.37.0)
                Root-Is-Purelib: true
                Tag: py2-none-any
                Tag: py3-none-any
                ",
                version
            }
        }
        WheelFile::parse(&wheel_with_version("1.0")).unwrap();
        WheelFile::parse(&wheel_with_version("2.0")).unwrap_err();
    }

    #[test]
    fn invalid_utf8_entry_points() -> Result<()> {
        let wheel = assert_fs::TempDir::new()?;
        wheel
            .child("example-1.0.0.dist-info/entry_points.txt")
            .write_binary(&[0xff])?;

        let error = parse_scripts(&wheel, "example-1.0.0", 13)
            .err()
            .ok_or_else(|| anyhow::anyhow!("invalid UTF-8 should fail to parse"))?;

        assert_matches!(
            error,
            Error::Io(err) if err.kind() == ErrorKind::InvalidData
        );

        Ok(())
    }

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

    #[test]
    fn test_script_from_value() {
        assert_eq!(
            Script::from_value("launcher", "foo.bar:main").unwrap(),
            Script {
                name: "launcher".to_string(),
                module: "foo.bar".to_string(),
                function: "main".to_string(),
            }
        );
        assert_eq!(
            Script::from_value("launcher", "foomod:main_bar [bar,baz]").unwrap(),
            Script {
                name: "launcher".to_string(),
                module: "foomod".to_string(),
                function: "main_bar".to_string(),
            }
        );
    }

    #[test]
    fn test_shebang() {
        // By default, use a simple shebang.
        let executable = Path::new("/usr/bin/python3");
        let os_name = "posix";
        assert_eq!(
            format_shebang(executable, os_name, false),
            "#!/usr/bin/python3"
        );

        // If the path contains spaces, we should use the `exec` trick.
        let executable = Path::new("/usr/bin/path to python3");
        let os_name = "posix";
        assert_eq!(
            format_shebang(executable, os_name, false),
            indoc! {r#"
                #!/bin/sh
                '''exec' '/usr/bin/path to python3' "$0" "$@"
                ' '''"#
            }
        );

        // And if we want a relocatable script, we should use the `exec` trick with `dirname`.
        let executable = Path::new("python3");
        let os_name = "posix";
        assert_eq!(
            format_shebang(executable, os_name, true),
            indoc! {r#"
                #!/bin/sh
                '''exec' "$(dirname -- "$(realpath -- "$0")")"/'python3' "$0" "$@"
                ' '''"#
            }
        );

        // Except on Windows...
        let executable = Path::new("/usr/bin/path to python3");
        let os_name = "nt";
        assert_eq!(
            format_shebang(executable, os_name, false),
            "#!/usr/bin/path to python3"
        );

        // Quotes, however, are ok.
        let executable = Path::new("/usr/bin/'python3'");
        let os_name = "posix";
        assert_eq!(
            format_shebang(executable, os_name, false),
            "#!/usr/bin/'python3'"
        );

        // If the path is too long, we should not use the `exec` trick.
        let executable = Path::new(
            "/usr/bin/path/to/a/very/long/executable/executable/executable/executable/executable/executable/executable/executable/name/python3",
        );
        let os_name = "posix";
        assert_eq!(
            format_shebang(executable, os_name, false),
            indoc! {r#"
                #!/bin/sh
                '''exec' '/usr/bin/path/to/a/very/long/executable/executable/executable/executable/executable/executable/executable/executable/name/python3' "$0" "$@"
                ' '''"#
            }
        );
    }

    #[test]
    fn test_script_encoding_across_buffers() -> Result<()> {
        let mut source = vec![b' '; 16_384];
        source.extend_from_slice(b"# \xff coding: ");
        let start = source.len() as u64;
        source.extend_from_slice(b"latin-1\r# coding: ascii\n");
        let mut script = BufReader::with_capacity(2, Cursor::new(source));
        assert_eq!(find_script_encoding(&mut script)?, Some(start..start + 7));
        assert_eq!(script.stream_position()?, 0);
        Ok(())
    }

    #[test]
    fn test_empty_value() -> Result<(), Error> {
        let wheel = indoc! {r"
        Wheel-Version: 1.0
        Generator: custom
        Root-Is-Purelib: false
        Tag:
        Tag: -manylinux_2_17_x86_64
        Tag: -manylinux2014_x86_64
        "
        };
        let reader = Cursor::new(wheel.to_string().into_bytes());
        let wheel_file = parse_email_message_file(reader, "WHEEL")?;
        assert_eq!(
            wheel_file.get("Wheel-Version"),
            Some(&["1.0".to_string()].to_vec())
        );
        assert_eq!(
            wheel_file.get("Tag"),
            Some(
                &[
                    String::new(),
                    "-manylinux_2_17_x86_64".to_string(),
                    "-manylinux2014_x86_64".to_string()
                ]
                .to_vec()
            )
        );
        Ok(())
    }

    #[test]
    fn test_script_executable() -> Result<()> {
        // Test with adjacent pythonw.exe
        let temp_dir = assert_fs::TempDir::new()?;
        let python_exe = temp_dir.child("python.exe");
        let pythonw_exe = temp_dir.child("pythonw.exe");
        python_exe.write_str("")?;
        pythonw_exe.write_str("")?;

        let script_path = get_script_executable(&python_exe, true);
        #[cfg(windows)]
        assert_eq!(script_path, pythonw_exe.to_path_buf());
        #[cfg(not(windows))]
        assert_eq!(script_path, python_exe.to_path_buf());

        let script_path = get_script_executable(&python_exe, false);
        assert_eq!(script_path, python_exe.to_path_buf());

        // Test without adjacent pythonw.exe
        let temp_dir = assert_fs::TempDir::new()?;
        let python_exe = temp_dir.child("python.exe");
        python_exe.write_str("")?;

        let script_path = get_script_executable(&python_exe, true);
        assert_eq!(script_path, python_exe.to_path_buf());

        let script_path = get_script_executable(&python_exe, false);
        assert_eq!(script_path, python_exe.to_path_buf());

        // Test with overridden python.exe and pythonw.exe
        let temp_dir = assert_fs::TempDir::new()?;
        let python_exe = temp_dir.child("python.exe");
        let pythonw_exe = temp_dir.child("pythonw.exe");
        let dot_python_exe = temp_dir.child(".python.exe");
        let dot_pythonw_exe = temp_dir.child(".pythonw.exe");
        python_exe.write_str("")?;
        pythonw_exe.write_str("")?;
        dot_python_exe.write_str("")?;
        dot_pythonw_exe.write_str("")?;

        let script_path = get_script_executable(&dot_python_exe, true);
        #[cfg(windows)]
        assert_eq!(script_path, dot_pythonw_exe.to_path_buf());
        #[cfg(not(windows))]
        assert_eq!(script_path, dot_python_exe.to_path_buf());

        let script_path = get_script_executable(&dot_python_exe, false);
        assert_eq!(script_path, dot_python_exe.to_path_buf());

        Ok(())
    }

    #[test]
    fn test_write_installer_metadata() {
        let temp_dir = assert_fs::TempDir::new().unwrap();
        let site_packages = temp_dir.path();
        let mut record: Vec<RecordEntry> = Vec::new();
        temp_dir
            .child("foo-0.1.0.dist-info")
            .create_dir_all()
            .unwrap();
        write_installer_metadata::<(), ()>(
            site_packages,
            "foo-0.1.0",
            true,
            None,
            None,
            None,
            Some("uv"),
            &mut record,
        )
        .unwrap();
        let expected = [
            "foo-0.1.0.dist-info/REQUESTED",
            "foo-0.1.0.dist-info/INSTALLER",
        ]
        .map(ToString::to_string)
        .to_vec();
        let actual = record
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<String>>();
        assert_eq!(expected, actual);
    }
}
