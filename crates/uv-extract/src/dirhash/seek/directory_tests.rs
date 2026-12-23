use std::sync::Mutex;

use rustc_hash::FxHashSet;

use super::create_directory_once;

#[test]
fn retry_directory_creation_after_failure() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pkg");
    let directories = Mutex::new(FxHashSet::default());

    fs_err::write(&path, b"file")?;
    assert!(create_directory_once(&directories, &path).is_err());
    fs_err::remove_file(&path)?;

    create_directory_once(&directories, &path)?;
    assert!(path.is_dir());
    Ok(())
}
