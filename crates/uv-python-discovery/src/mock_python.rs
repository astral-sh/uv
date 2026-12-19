//! A mock Python interpreter executable for the Windows unit tests.
//!
//! Windows interpreters must be real executables, so the tests cannot use a shell script that
//! prints the interpreter query response. Instead, the tests compile the program below with
//! `rustc` and copy it into place. The program prints the contents of a sidecar file named after
//! the executable, e.g. `python3.12.exe.json`, and substitutes its own path for the `{PATH}`
//! placeholder.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// The source of the mock interpreter, compiled on first use.
///
/// A response starting with `stderr:` is written to stderr instead of stdout, which allows tests
/// to mock interpreters that fail with a message on stderr (e.g. Python 2, which does not support
/// the `-I` flag).
const SOURCE: &str = r#"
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
"#;

/// Return the path to the mock interpreter executable, building it on first use.
pub(crate) fn executable() -> &'static Path {
    static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

    EXECUTABLE.get_or_init(|| {
        let directory = std::env::temp_dir().join(format!("uv-mock-python-{}", std::process::id()));
        let source = directory.join("mock_python.rs");
        let executable = directory.join("uv-mock-python.exe");

        fs_err::create_dir_all(&directory)
            .expect("The mock interpreter directory should be creatable");
        fs_err::write(&source, SOURCE).expect("The mock interpreter source should be writable");

        let output = Command::new(rustc())
            .arg("--edition=2024")
            .arg("--crate-name=uv_mock_python")
            .arg("--deny=warnings")
            .arg("-o")
            .arg(&executable)
            .arg(&source)
            .output()
            .expect("`rustc` should be available to build the mock interpreter");

        assert!(
            output.status.success(),
            "Failed to build the mock interpreter:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );

        executable
    })
}

/// The `rustc` used to build the mock interpreter.
fn rustc() -> std::ffi::OsString {
    // Prefer an explicit `RUSTC`, but only if it points at a real file: some CI environments
    // leave it unset.
    if let Some(rustc) = std::env::var_os("RUSTC").filter(|rustc| Path::new(rustc).is_file()) {
        return rustc;
    }

    // Cargo sets `CARGO` when it runs the tests. With rustup, `rustc` is a sibling of `cargo` in
    // `$CARGO_HOME/bin`, which is not necessarily on `PATH` for the test process.
    if let Some(cargo) = std::env::var_os("CARGO") {
        let rustc =
            Path::new(&cargo).with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" });
        if rustc.is_file() {
            return rustc.into_os_string();
        }
    }

    "rustc".into()
}
