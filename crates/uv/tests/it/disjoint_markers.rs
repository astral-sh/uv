use std::fmt::Write as _;
use std::path::Path;

use assert_cmd::assert::OutputAssertExt;
use assert_fs::prelude::*;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use futures::executor::block_on;
use indoc::{formatdoc, indoc};

fn write_test_wheel(dir: &Path, name: &str, version: &str, requires_dist: &[&str]) {
    let dist = name.replace('-', "_");
    let filename = format!("{dist}-{version}-py3-none-any.whl");
    let mut metadata = formatdoc! {"
        Metadata-Version: 2.1
        Name: {name}
        Version: {version}
        Requires-Python: >=3.10
    "};
    for req in requires_dist {
        writeln!(metadata, "Requires-Dist: {req}").unwrap();
    }
    let wheel = indoc! {"
        Wheel-Version: 1.0
        Generator: uv-test
        Root-Is-Purelib: true
        Tag: py3-none-any
    "};

    let mut writer = ZipFileWriter::new(Vec::new());
    let files = [
        (format!("{dist}/__init__.py"), String::new()),
        (format!("{dist}-{version}.dist-info/METADATA"), metadata),
        (
            format!("{dist}-{version}.dist-info/WHEEL"),
            wheel.to_string(),
        ),
        (format!("{dist}-{version}.dist-info/RECORD"), String::new()),
    ];
    for (name, contents) in files {
        let entry = ZipEntryBuilder::new(name.into(), Compression::Stored);
        block_on(writer.write_entry_whole(entry, contents.as_bytes())).unwrap();
    }
    fs_err::write(dir.join(filename), block_on(writer.close()).unwrap()).unwrap();
}

/// Regression test for #6127: a dependency whose marker is disjoint from its parent's marker
/// must not fail non-forked universal resolution.
#[test]
fn lock_ignores_disjoint_transitive_dependency_in_non_forked_resolution() {
    let context = uv_test::test_context!("3.12");
    let links = context.temp_dir.child("links");
    fs_err::create_dir_all(links.path()).unwrap();

    // `ansible-lint` depends on a non-existent Windows-only package, but is itself only
    // requested on non-Windows platforms.
    write_test_wheel(
        links.path(),
        "ansible-lint",
        "24.2.2",
        &["win-only==0.1.0 ; platform_system == 'Windows'"],
    );

    let project = context.temp_dir.child("project");
    project
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = "case-a"
            version = "0.1.0"
            requires-python = ">=3.11"
            dependencies = [
                "ansible-lint>=24.2.2 ; platform_system != 'Windows'",
            ]
        "#})
        .unwrap();

    context
        .lock()
        .current_dir(project.path())
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .success();

    let lock = fs_err::read_to_string(project.child("uv.lock").path()).unwrap();
    assert!(lock.contains(r#"name = "ansible-lint""#));
    assert!(!lock.contains(r#"name = "win-only""#));

    context
        .lock()
        .current_dir(project.path())
        .arg("--check")
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .success();
}

/// Regression test for #6127: two sibling dependencies with disjoint markers pulling incompatible
/// versions of a shared transitive dependency should split and lock cleanly.
#[test]
fn lock_splits_on_disjoint_sibling_markers_with_incompatible_transitive_dep() {
    let context = uv_test::test_context!("3.12");
    let links = context.temp_dir.child("links");
    fs_err::create_dir_all(links.path()).unwrap();

    write_test_wheel(links.path(), "vllm", "0.30.0", &["torchvision==0.28.0"]);
    write_test_wheel(links.path(), "lmdeploy", "0.18.0", &["torchvision==0.27.0"]);
    write_test_wheel(links.path(), "torchvision", "0.28.0", &[]);
    write_test_wheel(links.path(), "torchvision", "0.27.0", &[]);

    let project = context.temp_dir.child("project");
    project
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = "case-b"
            version = "0.1.0"
            requires-python = ">=3.11"
            dependencies = [
                "vllm==0.30.0 ; sys_platform == 'linux'",
                "lmdeploy==0.18.0 ; sys_platform == 'win32'",
            ]
        "#})
        .unwrap();

    context
        .lock()
        .current_dir(project.path())
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .success();

    let lock = fs_err::read_to_string(project.child("uv.lock").path()).unwrap();
    assert!(lock.contains(r#"version = "0.28.0""#));
    assert!(lock.contains(r#"version = "0.27.0""#));

    context
        .lock()
        .current_dir(project.path())
        .arg("--check")
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .success();
}

/// Regression test for #6127: when an earlier fork narrows `env` after disjoint siblings were
/// already added to PubGrub, re-solving the narrowed fork from a fresh state drops stale
/// pre-fork dependencies cleanly.
#[test]
fn lock_recovers_from_stale_pre_fork_disjoint_markers() {
    let context = uv_test::test_context!("3.12");
    let links = context.temp_dir.child("links");
    fs_err::create_dir_all(links.path()).unwrap();

    write_test_wheel(
        links.path(),
        "torch",
        "2.7.0",
        &[
            "torch-backend==1.0.0 ; sys_platform == 'linux'",
            "torch-backend==2.0.0 ; sys_platform == 'darwin'",
        ],
    );
    write_test_wheel(links.path(), "torch-backend", "1.0.0", &[]);
    write_test_wheel(links.path(), "torch-backend", "2.0.0", &[]);
    write_test_wheel(links.path(), "vllm", "0.30.0", &["torchvision==0.28.0"]);
    write_test_wheel(links.path(), "lmdeploy", "0.18.0", &["torchvision==0.27.0"]);
    write_test_wheel(links.path(), "torchvision", "0.28.0", &[]);
    write_test_wheel(links.path(), "torchvision", "0.27.0", &[]);

    let project = context.temp_dir.child("project");
    project
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = "case-c"
            version = "0.1.0"
            requires-python = ">=3.11"
            dependencies = [
                "torch==2.7.0",
                "vllm==0.30.0 ; sys_platform == 'linux'",
                "lmdeploy==0.18.0 ; sys_platform == 'win32'",
            ]
        "#})
        .unwrap();

    context
        .lock()
        .current_dir(project.path())
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .success();

    context
        .lock()
        .current_dir(project.path())
        .arg("--check")
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .success();
}

/// Control test for #6127: overlapping markers with genuinely incompatible transitive
/// dependencies must still fail resolution.
#[test]
fn lock_still_rejects_overlapping_markers_with_incompatible_transitive_dep() {
    let context = uv_test::test_context!("3.12");
    let links = context.temp_dir.child("links");
    fs_err::create_dir_all(links.path()).unwrap();

    write_test_wheel(links.path(), "vllm", "0.30.0", &["torchvision==0.28.0"]);
    write_test_wheel(links.path(), "lmdeploy", "0.18.0", &["torchvision==0.27.0"]);
    write_test_wheel(links.path(), "torchvision", "0.28.0", &[]);
    write_test_wheel(links.path(), "torchvision", "0.27.0", &[]);

    let project = context.temp_dir.child("project");
    project
        .child("pyproject.toml")
        .write_str(indoc! {r#"
            [project]
            name = "case-d"
            version = "0.1.0"
            requires-python = ">=3.11"
            dependencies = [
                "vllm==0.30.0 ; sys_platform == 'linux'",
                "lmdeploy==0.18.0 ; python_version >= '3.11'",
            ]
        "#})
        .unwrap();

    context
        .lock()
        .current_dir(project.path())
        .arg("--no-index")
        .arg("--find-links")
        .arg(links.path())
        .assert()
        .failure();
}
