use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=src/mock_python.rs");

    // On Windows, mocked Python interpreters must be real executables, so we provide a minimal one
    // which prints a mock response read from a sidecar file. Elsewhere, tests use shell scripts.
    if !cfg!(windows) {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR")
            .expect("The `CARGO_MANIFEST_DIR` environment variable is always set by Cargo"),
    );
    let out_dir = PathBuf::from(
        env::var("OUT_DIR").expect("The `OUT_DIR` environment variable is always set by Cargo"),
    );
    let rustc = env::var("RUSTC").expect("The `RUSTC` environment variable is always set by Cargo");

    let source = manifest_dir.join("src").join("mock_python.rs");
    let executable = out_dir.join("uv-mock-python.exe");

    let output = Command::new(rustc)
        .arg("--edition=2024")
        .arg("--crate-name=uv_mock_python")
        .arg("--deny=warnings")
        .arg("-o")
        .arg(&executable)
        .arg(&source)
        .output()
        .expect("Failed to invoke `rustc` to build the mock Python interpreter");

    assert!(
        output.status.success(),
        "Failed to build the mock Python interpreter:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    println!(
        "cargo:rustc-env=UV_TEST_MOCK_PYTHON={}",
        executable.display()
    );
}
