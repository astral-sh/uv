use anyhow::Result;
use assert_cmd::assert::OutputAssertExt;
use assert_fs::prelude::*;
use indoc::formatdoc;

use uv_test::packse::PackseServer;

/// Resolve four regions. Each visits twin==1 and bridge==1. The indexes
/// serve different metadata for twin, while bridge has the same metadata
/// and different applicable dependencies.
#[test]
fn dependencies_vary_with_python_and_index() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let left = PackseServer::from_inline_toml(
        r#"
        [packages]
        axis.versions = { "1" = {}, "2" = {} }
        twin.versions."1".requires = ["linux-leaf"]
        bridge.versions."1".requires = [
            "py-leaf; python_version >= '3.13'",
            "windows-leaf; sys_platform == 'win32'",
        ]
        linux-leaf.versions."1" = {}
        other-leaf.versions."1" = {}
        py-leaf.versions."1" = {}
        windows-leaf.versions."1" = {}
    "#,
    )?;
    let right = PackseServer::from_inline_toml(
        r#"
        [packages.twin.versions."1"]
        requires = ["other-leaf"]
    "#,
    )?;
    let left_url = left.index_url();
    let right_url = right.index_url();
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "app"
        version = "1"
        requires-python = ">=3.12"
        dependencies = [
            "twin", "bridge",
            "axis==1; python_version < '3.13'",
            "axis==2; python_version >= '3.13'",
        ]

        [tool.uv.sources]
        twin = [
            {{ index = "linux", marker = "sys_platform == 'linux'" }},
            {{ index = "other", marker = "sys_platform != 'linux'" }},
        ]

        [[tool.uv.index]]
        name = "linux"
        url = "{left_url}"
        default = true

        [[tool.uv.index]]
        name = "other"
        url = "{right_url}"
        explicit = true
    "#})?;
    context.lock().assert().success();
    let exported = context
        .export()
        .args([
            "--frozen",
            "--no-hashes",
            "--no-header",
            "--no-annotate",
            "--no-emit-project",
        ])
        .assert()
        .success();
    // The two index URLs contain ephemeral ports that affect the order of the twin rows.
    let mut lines: Vec<_> = std::str::from_utf8(&exported.get_output().stdout)?
        .lines()
        .collect();
    lines.sort_unstable();
    insta::assert_snapshot!(lines.join("\n"), @r"
    axis==1 ; python_full_version < '3.13'
    axis==2 ; python_full_version >= '3.13'
    bridge==1
    linux-leaf==1 ; sys_platform == 'linux'
    other-leaf==1 ; sys_platform != 'linux'
    py-leaf==1 ; python_full_version >= '3.13'
    twin==1 ; sys_platform != 'linux'
    twin==1 ; sys_platform == 'linux'
    windows-leaf==1 ; sys_platform == 'win32'
    ");
    Ok(())
}
