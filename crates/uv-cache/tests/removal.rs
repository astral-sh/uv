#![cfg(unix)]

use std::fs::{Metadata, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use fs_err::{File, OpenOptions};
use uv_cache::{Cache, Error};

/// Return the file's metadata after syncing its allocated blocks.
fn synced_metadata(path: &Path) -> io::Result<Metadata> {
    let file = OpenOptions::new().write(true).open(path)?;
    // Sync the file so the reported block count is accurate.
    file.sync_all()?;
    file.metadata()
}

#[test]
fn remove_path_allocated_blocks() -> Result<(), Error> {
    let cache = Cache::temp()?;
    let path = cache.root().join("cached.bin");
    fs_err::write(&path, [0])?;
    // Some filesystems store small files inline without allocating a block.
    if synced_metadata(&path)?.blocks() == 0 {
        return Ok(());
    }

    let cache = cache.into_cleanup(false)?;
    let summary = cache.remove_path(&path)?;
    assert_eq!(summary.num_files, 1);
    // File-length accounting would report one byte instead.
    assert!(summary.coarse_bytes >= 512);
    assert!(!path.exists());

    Ok(())
}

#[test]
fn prune_sparse_file() -> Result<(), Error> {
    let cache = Cache::temp()?;
    // Prune treats unknown top-level directories as stale cache buckets.
    let stale = cache.root().join("stale-v0");
    let nested = stale.join("nested");
    fs_err::create_dir_all(&nested)?;

    let cached = stale.join("cached.bin");
    fs_err::write(&cached, [0])?;
    synced_metadata(&cached)?;

    let sparse = nested.join("sparse.bin");
    File::create(&sparse)?.set_len(1024 * 1024)?;
    let sparse_metadata = synced_metadata(&sparse)?;
    // Some filesystems, including HFS+, allocate the entire extended file.
    if sparse_metadata.blocks() >= sparse_metadata.len() / 512 {
        return Ok(());
    }

    // File-length accounting would include the hole and report 1 MiB plus one byte.
    let cache = cache.into_cleanup(false)?;
    let summary = cache.prune(false)?;
    assert_eq!(summary.num_files, 2);
    assert_eq!(summary.num_dirs, 2);
    assert!(summary.coarse_bytes < 1024 * 1024);
    assert!(!stale.exists());
    assert!(cache.root().is_dir());

    Ok(())
}

#[test]
fn remove_path_retained_hardlink() -> Result<(), Error> {
    let root = tempfile::tempdir()?;
    let cache = Cache::temp()?;

    let retained = root.path().join("retained.bin");
    fs_err::write(&retained, vec![0; 1024 * 1024])?;
    assert!(synced_metadata(&retained)?.blocks() > 0);
    let cached = cache.root().join("cached.bin");
    fs_err::hard_link(&retained, &cached)?;

    // Ignoring the remaining hardlink would report the file's allocated bytes instead of zero.
    let cache = cache.into_cleanup(false)?;
    let summary = cache.remove_path(&cached)?;
    assert_eq!(summary.num_files, 1);
    assert_eq!(summary.coarse_bytes, 0);
    assert!(!cached.exists());
    assert!(retained.is_file());

    Ok(())
}

/// Failed unlinks must leave files outside the cache read-only, even through links.
#[test]
fn remove_path_preserves_linked_file_permissions() -> Result<(), Error> {
    let root = tempfile::tempdir()?;
    let cache = Cache::temp()?.into_cleanup(false)?;
    let retained = root.path().join("retained.bin");
    File::create(&retained)?;
    let symlink = cache.root().join("symlink");
    let hardlink = cache.root().join("hardlink");
    fs_err::os::unix::fs::symlink(&retained, &symlink)?;
    fs_err::hard_link(&retained, &hardlink)?;
    fs_err::set_permissions(&retained, Permissions::from_mode(0o400))?;

    let permissions = fs_err::metadata(cache.root())?.permissions();
    fs_err::set_permissions(cache.root(), Permissions::from_mode(0o500))?;
    let remove_symlink = cache.remove_path(&symlink);
    let remove_hardlink = cache.remove_path(&hardlink);
    fs_err::set_permissions(cache.root(), permissions)?;

    // Privileged users can unlink both entries even in a read-only directory.
    if let Err(err) = remove_symlink {
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
    if let Err(err) = remove_hardlink {
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
    assert_eq!(fs_err::metadata(&retained)?.mode() & 0o777, 0o400);

    Ok(())
}

#[test]
fn prune_hardlinks_once() -> Result<(), Error> {
    let cache = Cache::temp()?;
    let first = cache.root().join("stale-v0");
    let second = cache.root().join("stale-v1");
    fs_err::create_dir(&first)?;
    fs_err::create_dir(&second)?;

    let original = first.join("cached.bin");
    fs_err::write(&original, vec![0; 1024 * 1024])?;
    let metadata = synced_metadata(&original)?;
    // Filesystems that compress the file cannot satisfy the uncompressed size bounds.
    if metadata.blocks() < metadata.len() / 512 {
        return Ok(());
    }
    fs_err::hard_link(&original, second.join("cached.bin"))?;

    // Counting each path separately would report at least 2 MiB.
    let cache = cache.into_cleanup(false)?;
    let summary = cache.prune(false)?;
    assert_eq!(summary.num_files, 2);
    assert_eq!(summary.num_dirs, 2);
    assert!((1024 * 1024..2 * 1024 * 1024).contains(&summary.coarse_bytes));
    assert!(!first.exists());
    assert!(!second.exists());

    Ok(())
}
