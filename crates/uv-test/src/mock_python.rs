//! A minimal mock Python interpreter for tests.
//!
//! This file is intentionally not part of the `uv-test` crate; it is compiled into a standalone
//! executable by the crate's build script (see `build.rs` and `mock_python_executable`).
//!
//! On Windows, interpreters must be real executables, so tests cannot use a shell script that
//! prints the interpreter query response. Instead, the mock prints the contents of a sidecar file
//! named after the executable, e.g. `python3.12.exe.json`. The path of the executable itself is
//! substituted for the `{PATH}` placeholder so that the response always refers to the running
//! interpreter, even if the mock is copied elsewhere.
//!
//! A response starting with `stderr:` is written to stderr instead of stdout, which allows tests to
//! mock interpreters that fail with a message on stderr (e.g. Python 2, which does not support the
//! `-I` flag).

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

/// Marks a mock response that must be written to stderr instead of stdout.
const STDERR_PREFIX: &str = "stderr:";

fn main() -> ExitCode {
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(err) => {
            eprintln!("mock python: failed to determine the executable path: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut sidecar = executable.clone().into_os_string();
    sidecar.push(".json");
    let sidecar = PathBuf::from(sidecar);

    let response = match std::fs::read_to_string(&sidecar) {
        Ok(response) => response,
        Err(err) => {
            eprintln!(
                "mock python: failed to read `{}`: {err}",
                sidecar.display()
            );
            return ExitCode::FAILURE;
        }
    };

    // Windows paths contain backslashes, which must be escaped to keep the JSON response valid.
    let path = executable.to_string_lossy().replace('\\', "\\\\");
    let response = response.replace("{PATH}", &path);

    if let Some(response) = response.strip_prefix(STDERR_PREFIX) {
        let mut stderr = std::io::stderr().lock();
        if let Err(err) = stderr
            .write_all(response.as_bytes())
            .and_then(|()| stderr.flush())
        {
            eprintln!("mock python: failed to write the mock response: {err}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let mut stdout = std::io::stdout().lock();
    if let Err(err) = stdout
        .write_all(response.as_bytes())
        .and_then(|()| stdout.flush())
    {
        eprintln!("mock python: failed to write the mock response: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
