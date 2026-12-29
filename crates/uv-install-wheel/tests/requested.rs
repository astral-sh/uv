use anyhow::{Context, Result};
use assert_fs::prelude::*;
use indoc::formatdoc;

use uv_install_wheel::PreparedRequestedUpdate;

#[test]
fn update_requested_normalized_paths() -> Result<()> {
    let temp_dir = assert_fs::TempDir::new()?;
    let dist_info = temp_dir.child("foo-1.dist-info");
    dist_info.child("REQUESTED").touch()?;
    let record = dist_info.child("RECORD");
    record.write_str(&formatdoc! {"
        ./foo-1.dist-info/REQUESTED,,
        {}/../foo-1.dist-info/REQUESTED,,
        foo-1.dist-info/RECORD,,
        foo/REQUESTED,,
    ", dist_info.display()})?;

    PreparedRequestedUpdate::prepare(dist_info.path(), false)?
        .context("missing demotion")?
        .apply()?;

    assert_eq!(
        fs_err::read_to_string(&record)?,
        "foo-1.dist-info/RECORD,,\nfoo/REQUESTED,,\n"
    );

    Ok(())
}

/// A virtual environment's lib64 symlink can appear in absolute RECORD paths.
#[cfg(unix)]
#[test]
fn update_requested_symlinked_site_packages() -> Result<()> {
    let temp_dir = assert_fs::TempDir::new()?;
    let dist_info = temp_dir.child("lib/foo-1.dist-info");
    let marker = dist_info.child("REQUESTED");
    marker.touch()?;

    let alias = temp_dir.child("lib64");
    alias.symlink_to_dir(temp_dir.child("lib"))?;

    let other = temp_dir.child("other/foo-1.dist-info");
    other.create_dir_all()?;
    fs_err::hard_link(&marker, other.child("REQUESTED"))?;

    let record = dist_info.child("RECORD");
    record.write_str(&formatdoc! {"
        {}/foo-1.dist-info/REQUESTED,,
        ../other/foo-1.dist-info/REQUESTED,,
        foo-1.dist-info/RECORD,,
    ", alias.display()})?;

    PreparedRequestedUpdate::prepare(dist_info.path(), false)?
        .context("missing demotion")?
        .apply()?;

    assert!(!marker.exists());
    assert_eq!(
        fs_err::read_to_string(&record)?,
        "../other/foo-1.dist-info/REQUESTED,,\nfoo-1.dist-info/RECORD,,\n"
    );

    Ok(())
}
