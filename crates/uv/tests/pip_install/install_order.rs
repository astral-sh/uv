use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;

use anyhow::Result;
use assert_cmd::prelude::*;
use assert_fs::prelude::*;
use indoc::indoc;
use predicates::prelude::*;

use uv_static::EnvVars;
use uv_test::packse::WheelBuilder;
use uv_test::{TestContext, make_project, uv_snapshot, venv_bin_path};

/// Each wheel provides the same module and console script, so their contents show which wheel
/// wrote them last.
fn write_wheel(context: &TestContext, name: &str, requires: &[&str]) -> Result<()> {
    let requires = requires
        .iter()
        .map(|requirement| requirement.parse())
        .collect::<Result<Vec<_>, _>>()?;
    let (filename, wheel) = WheelBuilder::new(&name.parse()?, &"1.0.0".parse()?)
        .requires(&requires)
        .entry_points(&["shared-command".to_string()])
        .files(&[("shared/__init__.py", &format!("NAME = '{name}'\n"))])
        .build();
    context.temp_dir.child(filename).write_binary(&wheel)?;
    Ok(())
}

fn assert_winner(context: &TestContext, expected: &str) {
    context
        .assert_command("import shared; print(shared.NAME, end='')")
        .success()
        .stdout(expected.to_owned());
    let script = venv_bin_path(&context.venv).join(format!("shared-command{EXE_SUFFIX}"));
    context
        .external_command(script)
        .assert()
        .success()
        .stdout(predicate::str::diff(format!("Hello from {expected}!")).trim());
}

/// The cached dependency and newly prepared dependent belong to the same installation.
#[test]
fn install_dependencies_before_dependents() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &[])?;
    write_wheel(&context, "alpha", &["zulu"])?;

    context
        .pip_install()
        .args([
            "--no-index",
            "--find-links",
            ".",
            "--target",
            "warm",
            "zulu",
        ])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "alpha"])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 2 packages in [TIME]
     + alpha==1.0.0
     + zulu==1.0.0
    ");
    assert_winner(&context, "alpha");
    Ok(())
}

/// A requirements file lists packages without recording the dependencies between them. Only
/// `zulu` is cached, so without ordering it would overwrite `alpha`. The dependency goes in
/// the opposite direction on the host interpreter.
#[test]
fn pip_sync_orders_listed_wheels_for_the_target_python() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &["alpha; python_version >= '3.12'"])?;
    write_wheel(
        &context,
        "alpha",
        &["zulu; python_version < '3.12'", "unlisted"],
    )?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("alpha==1.0.0\nzulu==1.0.0\n")?;

    context
        .pip_install()
        .args(["--no-index", "--find-links", ".", "--no-deps"])
        .args(["--target", "warm", "zulu"])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_sync()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "requirements.txt"])
        .args(["--python-version", "3.11"])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 2 packages in [TIME]
     + alpha==1.0.0
     + zulu==1.0.0
    ");
    assert_winner(&context, "alpha");
    Ok(())
}

/// The `feature` extra is requested only on `alpha`. Enabling it on `zulu` would create a cycle.
#[test]
fn no_deps_orders_wheels_by_requested_extras() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &["alpha; extra == 'feature'"])?;
    let (filename, wheel) = WheelBuilder::new(&"alpha".parse()?, &"1.0.0".parse()?)
        .extras(&BTreeMap::from([(
            "feature".parse()?,
            vec!["zulu".parse()?, "unlisted".parse()?],
        )]))
        .entry_points(&["shared-command".to_string()])
        .files(&[("shared/__init__.py", "NAME = 'alpha'\n")])
        .build();
    context.temp_dir.child(filename).write_binary(&wheel)?;

    context
        .pip_install()
        .args(["--no-index", "--find-links", "."])
        .args(["--target", "warm", "zulu"])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "--no-deps", "alpha[feature]", "zulu"])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "1"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 2 packages in [TIME]
     + alpha==1.0.0
     + zulu==1.0.0
    ");
    assert_winner(&context, "alpha");
    Ok(())
}

/// The lockfile lists `bridge` without the extra that `alpha` requests. The extra brings in
/// `zulu` and refers back to itself, so it should only be expanded once.
#[test]
fn pylock_orders_wheels_by_transitive_extras() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &[])?;
    write_wheel(&context, "alpha", &["bridge[feature]"])?;
    let (filename, wheel) = WheelBuilder::new(&"bridge".parse()?, &"1.0.0".parse()?)
        .extras(&BTreeMap::from([(
            "feature".parse()?,
            vec!["bridge[feature]".parse()?, "zulu".parse()?],
        )]))
        .build();
    context.temp_dir.child(filename).write_binary(&wheel)?;
    context
        .temp_dir
        .child("requirements.in")
        .write_str("alpha")?;
    context
        .pip_compile()
        .args(["--no-index", "--find-links", ".", "requirements.in"])
        .args(["-o", "pylock.toml"])
        .assert()
        .success();

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "pylock,install-ordered"])
        .args(["--no-index", "-r", "pylock.toml"])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "4"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + alpha==1.0.0
     + bridge==1.0.0
     + zulu==1.0.0
    ");
    assert_winner(&context, "alpha");
    Ok(())
}

#[test]
fn install_cycles_in_name_order_after_their_dependencies() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &[])?;
    write_wheel(&context, "alpha", &["beta", "zulu"])?;
    write_wheel(&context, "beta", &["alpha", "zulu"])?;

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "alpha"])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "4"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 3 packages in [TIME]
    Prepared 3 packages in [TIME]
    Installed 3 packages in [TIME]
     + alpha==1.0.0
     + beta==1.0.0
     + zulu==1.0.0
    ");
    assert_winner(&context, "beta");
    Ok(())
}

#[test]
fn sync_preserves_dependency_paths_through_excluded_packages() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &[])?;
    write_wheel(&context, "bridge", &["zulu"])?;
    write_wheel(&context, "alpha", &["bridge"])?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "1.0.0"
        requires-python = ">=3.12"
        dependencies = ["alpha"]
    "#})?;

    uv_snapshot!(context.filters(), context.sync()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "--no-install-package", "bridge"])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "4"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 4 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + alpha==1.0.0
     + zulu==1.0.0
    ");
    assert_winner(&context, "alpha");
    Ok(())
}

/// The `dev` group requests `alpha`, which depends on the project, `shared`. A false cycle
/// would put `shared` last in name order and let it overwrite `alpha`'s console script.
#[test]
fn sync_group_member_depends_on_project() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    make_project(
        context.temp_dir.path(),
        "shared",
        indoc! {r#"
        [project.scripts]
        shared-command = "shared:main"

        [dependency-groups]
        dev = ["alpha"]
    "#},
    )?;
    write_wheel(&context, "alpha", &["shared"])?;

    uv_snapshot!(context.filters(), context.sync()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "--no-editable"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    Prepared 2 packages in [TIME]
    Installed 2 packages in [TIME]
     + alpha==1.0.0
     + shared==0.1.0 (from file://[TEMP_DIR]/)
    ");
    assert_winner(&context, "alpha");
    Ok(())
}

#[test]
fn install_build_environment_dependencies_in_order() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    write_wheel(&context, "zulu", &[])?;
    write_wheel(&context, "alpha", &["zulu"])?;
    let (filename, wheel) = WheelBuilder::new(&"project".parse()?, &"1.0.0".parse()?).build();
    context.temp_dir.child(filename).write_binary(&wheel)?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [build-system]
        requires = ["alpha"]
        build-backend = "backend"
        backend-path = ["."]
    "#})?;
    context.temp_dir.child("backend.py").write_str(indoc! {r#"
        from pathlib import Path
        import shutil
        import subprocess
        import shared

        def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
            assert shared.NAME == "alpha", shared.NAME
            assert subprocess.check_output(["shared-command"], text=True).strip() == "Hello from alpha!"
            wheel = Path("project-1.0.0-py3-none-any.whl")
            shutil.copyfile(wheel, Path(wheel_directory) / wheel)
            return wheel.name
    "#})?;

    uv_snapshot!(context.filters(), context.pip_install()
        .args(["--preview-features", "install-ordered"])
        .args(["--no-index", "--find-links", ".", "."])
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "4"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + project==1.0.0 (from file://[TEMP_DIR]/)
    ");
    Ok(())
}
