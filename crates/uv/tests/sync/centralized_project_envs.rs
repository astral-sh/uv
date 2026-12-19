use anyhow::Result;
use assert_cmd::prelude::*;
use assert_fs::prelude::*;
use indoc::indoc;
use insta::assert_snapshot;
use predicates::prelude::predicate;
use serde_json::json;
use std::process::Command;

#[cfg(unix)]
use uv_cache::Cache;
use uv_cache::CacheBucket;
use uv_fs::Simplified;
use uv_fs::cachedir::ensure_cachedir_tag;
#[cfg(unix)]
use uv_python_discovery::ProjectEnvironmentCache;
use uv_python_interpreter::virtualenv_python_executable;
use uv_static::EnvVars;
#[cfg(unix)]
use uv_test::ReadOnlyDirectoryGuard;
use uv_test::{TestContext, assert_link_target, assert_path_missing, uv_snapshot};

fn write_project(
    context: &TestContext,
    requires_python: &str,
    dependencies: &[&str],
) -> Result<()> {
    let pyproject_toml = toml::to_string(&json!({
        "project": {
            "name": "project",
            "version": "0.1.0",
            "requires-python": requires_python,
            "dependencies": dependencies,
        }
    }))?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&pyproject_toml)?;
    Ok(())
}

#[test]
fn sync_centralized_env() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filtered_centralized_environment_hashes();
    write_project(&context, ">=3.12", &["iniconfig"])?;

    // Creates the environment in the centralized store.
    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "#);

    let link = context.temp_dir.child(".venv");
    let target = fs_err::read_link(link.path())?;
    // The project link points into the cache.
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(target.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]");
    });

    fs_err::remove_dir_all(link.path())?;

    // The active environment matches the cached selection even without `.venv`.
    uv_snapshot!(context.filters(), context.sync()
        .env(EnvVars::VIRTUAL_ENV, &target)
        .arg("--dry-run")
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Would use project environment at: [CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]
    Resolved 2 packages in [TIME]
    Found up-to-date lockfile at: uv.lock
    Checked 1 package in [TIME]
    Would make no changes
    "#);
    // Only the cached environment remains.
    assert_path_missing(&link);
    assert!(target.is_dir());
    Ok(())
}

/// Neither a project-level opt-out nor an unrelated preview list masks the user setting.
#[test]
fn sync_centralized_env_user_config() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filtered_centralized_environment_hashes();
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"

        [tool.uv]
        centralized-project-envs = false
        preview-features = ["json-output"]
    "#})?;

    uv_snapshot!(context.filters(), context.sync(), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Ignoring `centralized-project-envs` in `pyproject.toml`. Use a user or system `uv.toml`, or select a `uv.toml` with `--config-file`.
    warning: The `centralized-project-envs` setting is experimental and may change without warning. Pass `--preview-features centralized-project-envs` to disable this warning.
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    let target = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    assert!(target.starts_with(context.cache_bucket(CacheBucket::Environments).path()));
    Ok(())
}

/// Honor the setting in a local `uv.toml` only when explicitly selected with `--config-file`.
#[test]
fn sync_centralized_env_local_config() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_filtered_centralized_environment_hashes();
    write_project(&context, ">=3.12", &[])?;
    context
        .temp_dir
        .child("uv.toml")
        .write_str("centralized-project-envs = true")?;

    uv_snapshot!(context.filters(), context.sync().arg("--dry-run"), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Ignoring `centralized-project-envs` in `uv.toml`. Use a user or system `uv.toml`, or select a `uv.toml` with `--config-file`.
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Would create project environment at: .venv
    Resolved 1 package in [TIME]
    Would create lockfile at: uv.lock
    Checked in [TIME]
    Would make no changes
    ");
    uv_snapshot!(context.filters(), context.sync().args(["--config-file", "uv.toml", "--no-preview"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The `centralized-project-envs` setting is experimental and may change without warning. Pass `--preview-features centralized-project-envs` to disable this warning.
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    Ok(())
}

/// The preview feature silences a warning but cannot opt in to cached environments.
#[test]
fn sync_centralized_env_preview_only() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    write_project(&context, ">=3.12", &[])?;

    uv_snapshot!(context.filters(), context.sync()
        .args(["--preview-features", "centralized-project-envs"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment at: .venv
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert_path_missing(context.cache_bucket(CacheBucket::Environments));
    Ok(())
}

#[test]
fn sync_centralized_env_config_opt_out() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = false");
    write_project(&context, ">=3.12", &[])?;

    uv_snapshot!(context.filters(), context.sync()
        .args(["--preview-features", "centralized-project-envs", "--dry-run"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Would create project environment at: .venv
    Resolved 1 package in [TIME]
    Would create lockfile at: uv.lock
    Checked in [TIME]
    Would make no changes
    ");
    Ok(())
}

#[test]
fn sync_centralized_env_switch_python() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.11", &[])?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12")
        .assert()
        .success();
    let link_312 = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(link_312.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]");
    });

    // Without `.venv`, prefer the selected 3.12 over the first Python on PATH (3.11).
    fs_err::remove_dir_all(context.temp_dir.child(".venv"))?;
    context
        .sync()
        .args(["--preview-features", "centralized-project-envs"])
        .assert()
        .success();
    assert_link_target(context.temp_dir.child(".venv"), &link_312);

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.11")
        .assert()
        .success();
    let link_311 = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(link_311.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.11.[X]-[HASH]");
    });

    // Warn when the active environment matches the stale link but differs from the cache selection.
    uv_fs::replace_symlink(&link_312, context.temp_dir.child(".venv"))?;
    uv_snapshot!(context.filters(), context.run()
        .args(["--preview-features", "centralized-project-envs", "python", "--version"])
        .env(EnvVars::VIRTUAL_ENV, &link_312), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]

    ----- stderr -----
    warning: `VIRTUAL_ENV=[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]` does not match the project environment path `[CACHE_DIR]/environments-[VERSION]/project-cp3.11.[X]-[HASH]` and will be ignored
      hint: Use `--active` to target the active environment instead
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);
    assert_link_target(context.temp_dir.child(".venv"), &link_311);

    // The original environment is reused, not recreated.
    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);
    Ok(())
}

#[test]
#[cfg(feature = "test-python-managed")]
fn sync_centralized_env_distinguishes_python_patch() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[])
        .with_user_config("centralized-project-envs = true")
        .with_managed_python_dirs();
    context
        .python_install()
        .arg("3.12.9")
        .arg("3.12.11")
        .assert()
        .success();
    write_project(&context, ">=3.12", &[])?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12.9")
        .assert()
        .success();
    let first = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(first.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.9-[HASH]");
    });

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12.11")
        .assert()
        .success();
    let second = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(second.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.11-[HASH]");
    });
    Ok(())
}

#[test]
#[cfg(feature = "test-python-managed")]
fn sync_centralized_env_survives_python_patch_upgrade() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&[])
        .with_user_config("centralized-project-envs = true")
        .with_managed_python_dirs();
    context.python_install().arg("3.12.9").assert().success();
    write_project(&context, ">=3.12", &[])?;

    // Create an upgradeable environment.
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12")
        .assert()
        .success();
    let first = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(first.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12-[HASH]");
    });

    // The transparent upgrade retargets the environment to a different interpreter.
    let python = if cfg!(windows) {
        first.join("Scripts/python.exe")
    } else {
        first.join("bin/python")
    };
    context.python_install().arg("3.12.11").assert().success();
    uv_snapshot!(context.filters(), Command::new(&python).arg("--version"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.11
    "#);

    // Should reuse the same environment without re-creating after the transparent upgrade.
    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    let second = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    assert_eq!(first, second);
    Ok(())
}

#[test]
fn sync_centralized_env_avoids_project_name_collisions() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    let project_a = context.temp_dir.child("project-a");
    let project_b = context.temp_dir.child("project-b");
    for project in [&project_a, &project_b] {
        project.create_dir_all()?;
        project.child("pyproject.toml").write_str(
            r#"
            [project]
            name = "project"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = []
            "#,
        )?;
    }

    for project in [&project_a, &project_b] {
        context
            .sync()
            .arg("--preview-features")
            .arg("centralized-project-envs")
            .arg("--project")
            .arg(project.path())
            .assert()
            .success();
    }

    let target_a = fs_err::read_link(project_a.child(".venv").path())?;
    let target_b = fs_err::read_link(project_b.child(".venv").path())?;
    // Projects with the same name use different environments.
    assert_ne!(target_a, target_b);
    Ok(())
}

#[test]
#[cfg(unix)]
fn sync_centralized_env_reuses_symlinked_workspace() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    let project = context.temp_dir.child("project");
    project.create_dir_all()?;
    project.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
        "#,
    )?;

    let symlink = context.temp_dir.child("project-link");
    uv_fs::create_symlink(project.path(), symlink.path())?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--project")
        .arg(project.path())
        .assert()
        .success();
    let first = fs_err::read_link(project.child(".venv").path())?;

    fs_err::remove_file(project.child(".venv").path())?;
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--project")
        .arg(symlink.path())
        .assert()
        .success();
    let second = fs_err::read_link(project.child(".venv").path())?;

    assert_eq!(first, second);
    Ok(())
}

#[test]
fn sync_centralized_env_respects_explicit_environments() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.12", &[])?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .env(EnvVars::UV_PROJECT_ENVIRONMENT, "override")
        .assert()
        .success();
    // `UV_PROJECT_ENVIRONMENT` bypasses centralized environments.
    assert!(context.temp_dir.child("override").is_dir());
    assert_path_missing(context.temp_dir.child(".venv"));

    let active = context.temp_dir.child("active");
    context.venv().arg(active.path()).assert().success();
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--active")
        .env_remove(EnvVars::UV_PROJECT_ENVIRONMENT)
        .env(EnvVars::VIRTUAL_ENV, active.path())
        .assert()
        .success();
    // `--active` uses `VIRTUAL_ENV` directly.
    assert!(active.is_dir());
    assert_path_missing(context.temp_dir.child(".venv"));
    Ok(())
}

#[test]
fn sync_centralized_env_respects_active_default_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.12", &[])?;
    let environment = context.temp_dir.child(".venv");
    context.venv().arg(environment.path()).assert().success();

    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--active")
        .env(EnvVars::VIRTUAL_ENV, environment.path()), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    assert!(!context.cache_bucket(CacheBucket::Environments).exists());
    Ok(())
}

#[test]
fn sync_centralized_env_virtual_workspace() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [tool.uv.workspace]
        members = ["member"]
        "#,
    )?;
    let member = context.temp_dir.child("member");
    member.create_dir_all()?;
    member.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "member"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
        "#,
    )?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    let target = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    // The workspace root owns the centralized environment.
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(target.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/temp-cp3.12.[X]-[HASH]");
    });
    // The workspace member does not get its own environment.
    assert_path_missing(member.child(".venv"));

    context
        .sync()
        .arg("--package")
        .arg("member")
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    // Selecting a workspace member still uses the workspace environment.
    assert_link_target(context.temp_dir.child(".venv"), &target);
    assert_path_missing(member.child(".venv"));
    Ok(())
}

#[test]
fn sync_centralized_env_dry_run() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.12", &["iniconfig"])?;

    // Reports the persistent centralized environment path.
    uv_snapshot!(context.filters(), context.sync()
        .arg("--dry-run")
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Would create project environment at: [CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]
    Resolved 2 packages in [TIME]
    Would create lockfile at: uv.lock
    Would download 1 package
    Would install 1 package
     + iniconfig==2.0.0
    "#);
    // Dry-run creates neither the persistent environment nor its project link.
    assert_path_missing(context.temp_dir.child(".venv"));
    assert!(!context.cache_bucket(CacheBucket::Environments).exists());
    Ok(())
}

#[test]
fn cache_prune_removes_and_recreates_centralized_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_cache_dir("cache");
    write_project(&context, ">=3.12", &[])?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();
    let link = context.temp_dir.child(".venv");
    let target = fs_err::read_link(link.path())?;
    assert!(target.starts_with(context.cache_bucket(CacheBucket::Environments).path()));
    assert!(target.is_dir());

    context.prune().assert().success();
    assert!(!target.exists());
    assert_link_target(&link, &target);

    // Without centralization, uv replaces the dangling cache link with a local environment.
    context.sync().arg("--no-config").assert().success();
    link.assert(predicate::path::is_dir());

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();
    // The recreated environment uses the same cache entry.
    assert_link_target(&link, &target);
    // The dangling target is recreated.
    assert!(target.is_dir());
    Ok(())
}

#[test]
fn sync_recovers_incomplete_centralized_environment() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.12", &[])?;
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    let link = context.temp_dir.child(".venv");
    let target = fs_err::read_link(link.path())?;

    // Simulate a mangled environment (e.g., due to interruption).
    uv_fs::remove_virtualenv(link.path())?;
    uv_fs::remove_virtualenv(&target)?;
    fs_err::create_dir(&target)?;
    ensure_cachedir_tag(&target)?;
    fs_err::write(target.join(".gitignore"), "*")?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    assert_link_target(&link, &target);
    assert!(target.join("pyvenv.cfg").is_file());
    Ok(())
}

#[test]
fn sync_centralized_env_no_cache_uses_dot_venv() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filtered_centralized_environment_hashes();
    write_project(&context, ">=3.12", &[])?;

    uv_snapshot!(context.filters(), context.sync()
        .arg("--no-cache")
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The `centralized-project-envs` setting has no effect when `--no-cache` is enabled
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment at: .venv
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    let environment = context.temp_dir.child(".venv");
    environment.assert(predicate::path::is_dir());

    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    let target = fs_err::read_link(environment.path())?;
    // A later cached invocation replaces the local environment with a centralized one.
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(target.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]");
    });

    // With `--no-cache`, uv follows the existing `.venv` link without recreating the environment.
    uv_snapshot!(context.filters(), context.sync()
        .arg("--no-cache")
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    warning: The `centralized-project-envs` setting has no effect when `--no-cache` is enabled
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);
    assert_link_target(&environment, &target);
    Ok(())
}

#[test]
fn sync_centralized_env_replaces_existing_directory_link() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.12", &[])?;
    let environment = context.temp_dir.child(".venv");
    let previous_target = context.temp_dir.child("previous-target");
    previous_target.create_dir_all()?;
    let marker = previous_target.child("marker");
    marker.touch()?;
    uv_fs::create_symlink(previous_target.path(), environment.path())?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    let target = fs_err::read_link(environment.path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(target.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]");
    });
    assert!(marker.is_file());
    Ok(())
}

#[test]
fn sync_centralized_env_with_existing_file() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filtered_centralized_environment_hashes();
    write_project(&context, ">=3.12", &[])?;
    let environment = context.temp_dir.child(".venv");
    environment.write_str("user-data")?;

    let mut command = context.sync();
    command
        .arg("--preview-features")
        .arg("centralized-project-envs");

    uv_snapshot!(context.filters(), command, @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);
    let target = fs_err::read_link(environment.path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(target.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]");
    });
    Ok(())
}

#[test]
fn sync_recovers_from_centralized_environment_path_file() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    write_project(&context, ">=3.12", &[])?;
    let environment = context.temp_dir.child(".venv");

    // An arbitrary `.venv` file is preserved.
    environment.write_str("user-data")?;
    context.sync().assert().failure();
    assert_eq!(context.read(".venv"), "user-data");

    // A centralized path file can be replaced when returning to a local environment.
    let target = context
        .cache_bucket(CacheBucket::Environments)
        .child("project-cp3.12-0123456789abcdef");
    environment.write_str(&target.path().to_string_lossy())?;

    context.sync().assert().success();

    assert!(uv_fs::is_virtualenv_base(environment.path()));
    assert!(!context.cache_bucket(CacheBucket::Environments).exists());
    Ok(())
}

#[test]
fn sync_replaces_cached_venv_redirect_without_removing_target() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.11", &[])?;
    let redirect = context.temp_dir.child(".venv");

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12")
        .assert()
        .success();
    let cached_environment = fs_err::read_link(redirect.path())?;
    uv_fs::remove_virtualenv(redirect.path())?;
    redirect.write_str(&cached_environment.to_string_lossy())?;

    // Selecting an incompatible interpreter leaves the cache entry in place and replaces only
    // uv's pointer to it with a local environment.
    uv_snapshot!(context.filters(), context.sync().args(["--no-config", "--python", "3.11"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.11.[X] interpreter at: [PYTHON-3.11]
    Removed link to project environment at: .venv
    Creating virtual environment at: .venv
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert!(uv_fs::is_virtualenv_base(redirect.path()));
    assert!(uv_fs::is_virtualenv_base(&cached_environment));
    let python = virtualenv_python_executable(&cached_environment);
    uv_snapshot!(context.filters(), Command::new(python).arg("--version"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    "#);
    Ok(())
}

#[test]
fn sync_venv_redirect_file() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);
    write_project(&context, ">=3.11", &[])?;
    context
        .venv()
        .arg("external")
        .arg("--python")
        .arg("3.12")
        .arg("-q")
        .assert()
        .success();
    context.temp_dir.child("external/keep").touch()?;
    let redirect = context.temp_dir.child(".venv");
    redirect.write_str("external\n")?;

    // uv uses the external environment and keeps the other tool's redirect file.
    uv_snapshot!(context.filters(), context.sync(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert_eq!(fs_err::read_to_string(redirect.path())?, "external\n");
    assert!(uv_fs::is_virtualenv_base(
        context.temp_dir.child("external").path()
    ));

    // Activation of the selected environment does not produce a mismatch warning.
    uv_snapshot!(context.filters(), context.sync()
        .env(EnvVars::VIRTUAL_ENV, context.temp_dir.child("external").path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");

    // Changing interpreter rebuilds the target without replacing the redirect file.
    uv_snapshot!(context.filters(), context.sync().arg("--python").arg("3.11"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.11.[X] interpreter at: [PYTHON-3.11]
    Removed virtual environment at: external
    Creating virtual environment at: external
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert_eq!(fs_err::read_to_string(redirect.path())?, "external\n");
    assert_path_missing(context.temp_dir.child("external/keep"));
    let python = if cfg!(windows) {
        context.temp_dir.child("external/Scripts/python.exe")
    } else {
        context.temp_dir.child("external/bin/python")
    };
    uv_snapshot!(context.filters(), Command::new(python.path()).arg("--version"), @"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.11.[X]
    ");
    Ok(())
}

/// When both the symlink and the redirect file have an `env` beside them, sync must rebuild
/// the one beside the redirect file.
#[test]
#[cfg(unix)]
fn sync_symlinked_venv_redirect_file() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"]);
    write_project(&context, ">=3.11", &[])?;
    context
        .venv()
        .args(["env", "--python", "3.12"])
        .assert()
        .success();
    context
        .venv()
        .args(["shared/env", "--python", "3.12"])
        .assert()
        .success();
    let keep = context.temp_dir.child("env/keep");
    keep.touch()?;
    context
        .temp_dir
        .child("shared/redirect")
        .write_str("env\n")?;
    context
        .temp_dir
        .child(".venv")
        .symlink_to_file("shared/redirect")?;

    uv_snapshot!(context.filters(), context.sync().arg("--python").arg("3.11"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.11.[X] interpreter at: [PYTHON-3.11]
    Removed virtual environment at: shared/env
    Creating virtual environment at: shared/env
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert!(keep.is_file());
    Ok(())
}

#[test]
fn sync_venv_redirect_file_override() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.11", &[])?;
    context
        .venv()
        .arg("environments/external")
        .arg("--python")
        .arg("3.12")
        .arg("-q")
        .assert()
        .success();
    let redirect = context.temp_dir.child("environments/redirect");
    redirect.write_str("external\n")?;

    // Resolve the target from the redirect's directory, including when checking activation.
    uv_snapshot!(context.filters(), context.sync()
        .env(EnvVars::UV_PROJECT_ENVIRONMENT, "environments/redirect")
        .env(EnvVars::VIRTUAL_ENV, context.temp_dir.child("environments/external").path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");

    // An explicit override rebuilds its target even when centralized environments are enabled.
    uv_snapshot!(context.filters(), context.sync()
        .env(EnvVars::UV_PROJECT_ENVIRONMENT, "environments/redirect")
        .arg("--preview-features").arg("centralized-project-envs")
        .arg("--python").arg("3.11"), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.11.[X] interpreter at: [PYTHON-3.11]
    Removed virtual environment at: environments/external
    Creating virtual environment at: environments/external
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert_eq!(fs_err::read_to_string(redirect.path())?, "external\n");
    assert!(uv_fs::is_virtualenv_base(
        context.temp_dir.child("environments/external").path()
    ));
    assert_path_missing(context.temp_dir.child(".venv"));
    assert_path_missing(context.cache_dir.child("environments-v2"));
    Ok(())
}

#[test]
fn sync_invalid_venv_redirect_file() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    write_project(&context, ">=3.12", &[])?;
    let redirect = context.temp_dir.child(".venv");

    redirect.write_str("missing\n")?;
    uv_snapshot!(context.filters(), context.lock(), @"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 1 package in [TIME]
    ");

    uv_snapshot!(context.filters(), context.sync(), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Project virtual environment directory `[TEMP_DIR]/missing` cannot be used because no `pyvenv.cfg` file was found
    ");
    assert_eq!(fs_err::read_to_string(redirect.path())?, "missing\n");
    Ok(())
}

#[cfg(windows)]
#[test]
fn sync_centralized_env_replaces_existing_empty_directory() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.12", &[])?;
    context.temp_dir.child(".venv").create_dir_all()?;

    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    let target = fs_err::read_link(context.temp_dir.child(".venv").path())?;
    insta::with_settings!({ filters => context.filters() }, {
        assert_snapshot!(target.portable_display(), @"[CACHE_DIR]/environments-[VERSION]/project-cp3.12.[X]-[HASH]");
    });
    Ok(())
}

#[test]
fn run_and_sync_link_failure_reporting() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filtered_centralized_environment_hashes();
    write_project(&context, ">=3.12", &["iniconfig"])?;
    let environment = context.temp_dir.child(".venv");
    environment.create_dir_all()?;
    environment.child("keep").touch()?;

    // `uv run` uses the centralized environment without reporting a link update failure.
    uv_snapshot!(context.filters(), context.run()
        .current_dir(&context.home_dir)
        .arg("--project")
        .arg(context.temp_dir.path())
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("python")
        .arg("-c")
        .arg("import iniconfig"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    Resolved 2 packages in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + iniconfig==2.0.0
    "#);

    assert!(environment.child("keep").is_file());

    // `uv sync` reports the same link update failure to the user.
    let mut command = context.sync();
    command
        .current_dir(&context.home_dir)
        .arg("--project")
        .arg(context.temp_dir.path())
        .arg("--preview-features")
        .arg("centralized-project-envs");
    cfg_select! {
        unix => {
            uv_snapshot!(context.filters(), command, @r#"
            exit_code: 0 (success)
            ----- stderr -----
            warning: Failed to write the environment path: failed to rename file from [TEMP_DIR]/[TMP] to [VENV]/: Is a directory (os error 21)
            Resolved 2 packages in [TIME]
            Checked 1 package in [TIME]
            "#);
        },
        windows => {
            uv_snapshot!(context.filters(), command, @r#"
            exit_code: 0 (success)
            ----- stderr -----
            warning: Failed to create link to project environment: failed to remove directory `[VENV]/`: The directory is not empty. (os error 145)
            Resolved 2 packages in [TIME]
            Checked 1 package in [TIME]
            "#);
        },
    }

    assert!(environment.child("keep").is_file());
    Ok(())
}

#[cfg(unix)]
#[test]
fn sync_centralized_env_local_environment_removal_failure_is_not_fatal() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filtered_centralized_environment_hashes();
    write_project(&context, ">=3.12", &[])?;
    let environment = context.temp_dir.child(".venv");
    environment.create_dir_all()?;
    let pyvenv_cfg = environment.child("pyvenv.cfg");
    pyvenv_cfg.touch()?;

    // Prevent uv from removing `pyvenv.cfg` while replacing the local environment.
    let _guard = ReadOnlyDirectoryGuard::new(environment.path())?;
    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment `project-cp3.12.[X]-[HASH]`
    warning: Failed to remove existing local virtual environment: failed to remove file `[VENV]/pyvenv.cfg`: Permission denied (os error 13)
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    assert!(pyvenv_cfg.is_file());
    assert!(context.cache_bucket(CacheBucket::Environments).is_dir());
    Ok(())
}

#[cfg(unix)]
#[test]
fn sync_centralized_env_read_only_cache_bucket() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filter((r"-[a-f0-9]{16}\b", "-[HASH]"));
    write_project(&context, ">=3.12", &[])?;
    context
        .sync()
        .args(["--preview-features", "centralized-project-envs"])
        .assert()
        .success();

    let cache = Cache::from_path(context.cache_dir.path());
    let current =
        ProjectEnvironmentCache::new(context.temp_dir.path(), Some("project"), &cache).current();
    fs_err::remove_file(current.path())?;
    let _guard = ReadOnlyDirectoryGuard::new(current.dir())?;
    uv_snapshot!(context.filters(), context.sync()
        .args(["--preview-features", "centralized-project-envs"]), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to record the selected project environment at `[CACHE_DIR]/environments-[VERSION]/project-current-[HASH]`
      cause: failed to symlink file from [CACHE_DIR]/environments-[VERSION]/project-current-[HASH] to project-cp3.12.[X]-[HASH]: Permission denied (os error 13)
    "#);
    assert_path_missing(current.path());
    Ok(())
}

#[cfg(unix)]
#[test]
fn sync_centralized_env_link_creation_failure_preserves_cached_target() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_user_config("centralized-project-envs = true")
        .with_filter((r"\.tmp[a-zA-Z0-9]+", "[TMP]"));
    write_project(&context, ">=3.12", &[])?;
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .assert()
        .success();

    let environment = context.temp_dir.child(".venv");
    // Record the cache target to verify the failed link update leaves it selected.
    let target = fs_err::read_link(environment.path())?;

    let _guard = ReadOnlyDirectoryGuard::new(context.temp_dir.path())?;
    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    warning: Failed to write the environment path: Permission denied (os error 13) at path "[TEMP_DIR]/[TMP]"
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    assert_link_target(&environment, &target);
    assert!(target.join("pyvenv.cfg").is_file());
    Ok(())
}

#[test]
fn sync_replaces_environment_links_without_removing_cached_targets() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.11", "3.12"])
        .with_user_config("centralized-project-envs = true");
    write_project(&context, ">=3.11", &[])?;
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12")
        .assert()
        .success();
    // Record the cache target so the final sync can verify it remains reusable.
    let cache_target = fs_err::read_link(context.temp_dir.child(".venv").path())?;

    // A compatible cache link is reused without enabling centralized environments.
    uv_snapshot!(context.filters(), context.sync().args(["--no-config", "--python", "3.12"]), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    ");
    assert_eq!(
        fs_err::read_link(context.temp_dir.child(".venv").path())?,
        cache_target
    );

    let override_environment = context.temp_dir.child("override");
    uv_fs::create_symlink(&cache_target, override_environment.path())?;
    context
        .sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.11")
        .env(EnvVars::UV_PROJECT_ENVIRONMENT, "override")
        .assert()
        .success();

    // An explicit environment path is local, but replacing it does not remove the cached target.
    override_environment.assert(predicate::path::is_dir());

    let environment = context.temp_dir.child(".venv");
    let intermediate = context.temp_dir.child("intermediate");
    uv_fs::create_symlink(&cache_target, intermediate.path())?;
    uv_fs::replace_symlink(intermediate.path(), environment.path())?;

    uv_snapshot!(context.filters(), context
        .sync()
        .arg("--no-config")
        .arg("--python")
        .arg("3.11"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.11.[X] interpreter at: [PYTHON-3.11]
    Removed link to project environment at: .venv
    Creating virtual environment at: .venv
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    // Without centralization, uv replaces the indirect cache link with a local environment.
    environment.assert(predicate::path::is_dir());

    // uv rebuilds the linked environment without replacing the link.
    let target = context.temp_dir.child("environment");
    fs_err::rename(environment.path(), target.path())?;
    uv_fs::create_symlink(target.path(), environment.path())?;
    uv_snapshot!(context.filters(), context.sync()
        .arg("--no-config")
        .arg("--python")
        .arg("3.12"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Removed virtual environment at: .venv
    Creating virtual environment at: .venv
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);

    assert_link_target(&environment, &target);
    // The link still points to the rebuilt Python 3.12 environment.
    let python = if cfg!(windows) {
        target.join("Scripts/python.exe")
    } else {
        target.join("bin/python")
    };
    uv_snapshot!(context.filters(), Command::new(python).arg("--version"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    Python 3.12.[X]
    "#);

    // uv reuses the cached environment without recreating it.
    uv_snapshot!(context.filters(), context.sync()
        .arg("--preview-features")
        .arg("centralized-project-envs")
        .arg("--python")
        .arg("3.12"), @r#"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Checked in [TIME]
    "#);
    assert_link_target(&environment, &cache_target);
    Ok(())
}
