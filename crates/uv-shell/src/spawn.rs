//! Diagnostics for executables that fail to spawn because the interpreter
//! their shebang refers to no longer exists.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// An error returned when an executable could not be spawned because the
/// interpreter its shebang refers to no longer exists.
///
/// Entry points installed by uv (and pip) are scripts that start with the
/// absolute path of the Python interpreter they were created with. When that
/// interpreter is removed — e.g., a Python version was uninstalled or a cached
/// environment was pruned — spawning the entry point fails with `ENOENT` even
/// though the script itself still exists, which reads like the command itself
/// is missing.
#[derive(Debug, thiserror::Error)]
#[error("Failed to spawn: {executable}")]
pub struct MissingInterpreterError {
    /// The executable that failed to spawn, for display.
    executable: String,
    /// The interpreter the executable refers to.
    interpreter: PathBuf,
    /// The underlying `ENOENT` error from spawning.
    #[source]
    err: std::io::Error,
}

impl MissingInterpreterError {
    pub fn new(
        executable: impl Into<String>,
        interpreter: impl Into<PathBuf>,
        err: std::io::Error,
    ) -> Self {
        Self {
            executable: executable.into(),
            interpreter: interpreter.into(),
            err,
        }
    }
}

impl uv_errors::Hinted for MissingInterpreterError {
    fn hints(&self) -> uv_errors::Hints<'_> {
        uv_errors::Hints::from(
            uv_errors::Hint::new(format!(
                "`{}` uses a Python interpreter at `{}` which no longer exists; the environment that installed it may need to be recreated (e.g., with `uv sync` or `uv tool upgrade --reinstall`)",
                self.executable,
                self.interpreter.display()
            ))
            .with_wrapping(false),
        )
    }
}

/// Diagnose a `NotFound` spawn failure for `program`.
///
/// On Unix, `ENOENT` from spawning `program` can mean either that the program
/// itself does not exist or that it is a script whose shebang refers to an
/// interpreter that no longer exists. If `program` resolves to an existing
/// script whose shebang interpreter is missing, the interpreter path is
/// returned; otherwise, `None` is returned and the failure should be reported
/// as-is.
///
/// `paths` is the `PATH` the program would be resolved against; pass the same
/// value that was set on the command.
pub fn missing_spawn_interpreter(program: &OsStr, paths: &OsStr) -> Option<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let candidate = which::which_in(program, Some(paths), cwd).ok()?;

    let interpreter = shebang_interpreter(&candidate)?;
    if interpreter.exists() {
        None
    } else {
        Some(interpreter)
    }
}

/// Return the interpreter path from the shebang of the script at `path`, if it
/// has one and it uses an absolute interpreter or `/usr/bin/env`.
fn shebang_interpreter(path: &Path) -> Option<PathBuf> {
    let file = fs_err::File::open(path).ok()?;
    let mut first_line = String::new();
    BufReader::new(file).read_line(&mut first_line).ok()?;

    let shebang = first_line.strip_prefix("#!")?;
    let mut arguments = shebang.split_whitespace();

    let interpreter = arguments.next()?;
    if Path::new(interpreter).file_name()?.to_str()? == "env" {
        // `#!/usr/bin/env python3` — skip flags like `-S` before the name and
        // resolve the name through `PATH`. An unresolvable name is itself the
        // missing interpreter.
        let name = arguments.find(|argument| !argument.starts_with('-'))?;
        Some(which::which(name).unwrap_or_else(|_| PathBuf::from(name)))
    } else {
        // Only direct absolute paths and `env` reach `spawn` with `ENOENT` on
        // a missing Python interpreter (`#!/bin/sh` wrappers for relocatable
        // environments spawn `/bin/sh` and exit from the shell instead).
        let interpreter = PathBuf::from(interpreter);
        if interpreter.is_absolute() {
            Some(interpreter)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_script(path: &Path, contents: &str) {
        fs_err::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs_err::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs_err::set_permissions(path, perms).unwrap();
        }
    }

    // The kernel only treats absolute interpreter paths (and `/usr/bin/env`)
    // as shebangs, and on Windows an unrooted path is not absolute, so these
    // cases are Unix-only.
    #[cfg(unix)]
    #[test]
    fn test_missing_interpreter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("entrypoint");
        write_script(&script, "#!/does/not/exist/python\nprint(1)\n");
        assert_eq!(
            missing_spawn_interpreter(script.as_os_str(), temp_dir.path().as_os_str()),
            Some(PathBuf::from("/does/not/exist/python"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_existing_interpreter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let interpreter = temp_dir.path().join("python");
        write_script(&interpreter, "");
        let script = temp_dir.path().join("entrypoint");
        write_script(&script, &format!("#!{}\nprint(1)\n", interpreter.display()));
        assert_eq!(
            missing_spawn_interpreter(script.as_os_str(), temp_dir.path().as_os_str()),
            None
        );
    }

    // `which_in` resolves through `PATHEXT` on Windows, so a script without a
    // Windows extension is not found there at all.
    #[cfg(unix)]
    #[test]
    fn test_env_interpreter_resolved_through_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("entrypoint");
        // `env` exists but the interpreter name does not resolve anywhere.
        write_script(&script, "#!/usr/bin/env definitely-not-a-real-python\n");
        temp_env::with_var("PATH", Some(""), || {
            assert!(
                missing_spawn_interpreter(script.as_os_str(), temp_dir.path().as_os_str())
                    .is_some()
            );
        });
        // With a real `PATH` on CI machines this would resolve; the important
        // part is that a missing name is detected via `PATH`, not the script.
    }

    #[cfg(unix)]
    #[test]
    fn test_env_interpreter_with_flags() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("entrypoint");
        write_script(&script, "#!/usr/bin/env -S definitely-not-a-real-python\n");
        temp_env::with_var("PATH", Some(""), || {
            assert!(
                missing_spawn_interpreter(script.as_os_str(), temp_dir.path().as_os_str())
                    .is_some()
            );
        });
    }

    #[test]
    fn test_no_shebang() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("entrypoint");
        write_script(&script, "print(1)\n");
        assert_eq!(
            missing_spawn_interpreter(script.as_os_str(), temp_dir.path().as_os_str()),
            None
        );
    }

    #[test]
    fn test_missing_script() {
        let temp_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            missing_spawn_interpreter(
                temp_dir.path().join("entrypoint").as_os_str(),
                temp_dir.path().as_os_str()
            ),
            None
        );
    }

    #[test]
    fn test_relative_interpreter_is_ignored() {
        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("entrypoint");
        write_script(&script, "#!./python\n");
        assert_eq!(
            missing_spawn_interpreter(script.as_os_str(), temp_dir.path().as_os_str()),
            None
        );
    }
}
