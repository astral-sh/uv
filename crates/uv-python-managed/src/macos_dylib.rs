use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use fs_err as fs;
use uv_fs::Simplified as _;
use uv_preview::PreviewFeature;
use uv_warnings::warn_user;

use crate::managed::ManagedPythonInstallation;

pub(crate) fn patch_dylib_install_name(dylib: PathBuf) -> Result<(), Error> {
    // A repeated `uv python install` also repairs existing installations. Once the linker
    // uses a stub, keep updating it even without preview so we don't invalidate the dylib's
    // code signature on a subsequent install.
    let stub = dylib.with_extension("tbd");
    let has_stub = stub.try_exists()?;
    if has_stub || uv_preview::is_enabled(PreviewFeature::PythonInstallTbd) {
        let template = dylib.with_extension("tbd.in");
        match fs::read_to_string(&template) {
            Ok(contents) => return install_stub(&dylib, &stub, &contents),
            // Older builds ship neither file, so fall back to `install_name_tool` only
            // when both are absent. If a stub exists, report the missing template.
            Err(err) if err.kind() == ErrorKind::NotFound && !has_stub => {}
            Err(err) => return Err(err.into()),
        }
    }

    let output = match std::process::Command::new("install_name_tool")
        .arg("-id")
        .arg(&dylib)
        .arg(&dylib)
        .output()
    {
        Ok(output) => output,
        Err(e) => {
            let e = if e.kind() == ErrorKind::NotFound {
                Error::MissingInstallNameTool
            } else {
                e.into()
            };
            return Err(e);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(Error::RenameError { dylib, stderr });
    }

    Ok(())
}

/// Set the stub's install name to the dylib's absolute path. For flags like `-lpython3.12`,
/// Apple's linker prefers the stub over the adjacent dylib, so it records that path in the
/// executable even when the dylib's own install name starts with `@rpath`.
fn install_stub(dylib: &Path, stub: &Path, template: &str) -> Result<(), Error> {
    let install_name = template
        .lines()
        .find(|line| line.starts_with("install-name:"))
        .ok_or_else(|| Error::MissingInstallName(dylib.with_extension("tbd.in")))?;

    // JSON strings are valid YAML scalars, so we use `serde_json` to quote the dylib path
    // and escape quotes and backslashes in the stub's `install-name` field.
    let path = serde_json::to_string(dylib).map_err(io::Error::other)?;
    let contents = template.replacen(install_name, &format!("install-name: {path}"), 1);
    if fs::read_to_string(stub).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    uv_fs::write_atomic_sync(stub, contents)?;
    Ok(())
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("Missing `install-name` in linker stub template `{}`", .0.user_display())]
    MissingInstallName(PathBuf),
    #[error("`install_name_tool` is not available on this system.
This utility is part of macOS Developer Tools. Please ensure that the Xcode Command Line Tools are installed by running:

    xcode-select --install

For more information, see: https://developer.apple.com/xcode/")]
    MissingInstallNameTool,
    #[error("Failed to update the install name of the Python dynamic library located at `{}`", dylib.user_display())]
    RenameError { dylib: PathBuf, stderr: String },
}

impl Error {
    /// Emit a user-friendly warning about the patching failure.
    pub fn warn_user(&self, installation: &ManagedPythonInstallation) {
        let error = if tracing::enabled!(tracing::Level::DEBUG) {
            format!("\nUnderlying error: {self}")
        } else {
            String::new()
        };
        warn_user!(
            "Failed to patch the install name of the dynamic library for `{}`. This may cause issues when building Python native extensions.{}",
            installation.executable(false).simplified_display(),
            error
        );
    }
}
