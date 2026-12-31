use assert_cmd::assert::OutputAssertExt;
use assert_fs::prelude::*;
use indoc::{formatdoc, indoc};
use uv_static::EnvVars;
use uv_test::{get_bin, uv_snapshot};

#[test]
fn adjust_open_file_limit() {
    let context = uv_test::test_context!("3.12");
    let python = &context.python_versions[0].1;

    let mut command = context.external_command("sh");
    command
        .arg("-c")
        .arg("ulimit -S -n 128; exec \"$@\"")
        .arg("sh")
        .arg(get_bin!())
        .arg("run")
        .arg("--no-project")
        .arg("--")
        .arg(python)
        .arg("-c")
        .arg("import resource; print(resource.getrlimit(resource.RLIMIT_NOFILE)[0] > 128)")
        .env(EnvVars::UV_CACHE_DIR, context.cache_dir.path());

    uv_snapshot!(context.filters(), command, @r"
    exit_code: 0 (success)
    ----- stdout -----
    True
    ");
}

#[test]
fn run_open_file_limit_override() {
    let context = uv_test::test_context!("3.12");
    let python = &context.python_versions[0].1;

    let mut command = context.run();
    command
        .arg("--no-project")
        .arg("--")
        .arg(python)
        .arg("-c")
        .arg(
            "import resource; soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE); print(soft); print(hard > soft)",
        )
        .env(EnvVars::UV_RUN_RLIMIT_NOFILE, "128");

    uv_snapshot!(context.filters(), command, @r"
    exit_code: 0 (success)
    ----- stdout -----
    128
    True
    ");
}

#[test]
fn run_open_file_limit_override_invalid() {
    let context = uv_test::test_context!("3.12");
    let python = &context.python_versions[0].1;

    let mut command = context.run();
    command
        .arg("--no-project")
        .arg("--")
        .arg(python)
        .arg("-c")
        .arg("pass")
        .env(EnvVars::UV_RUN_RLIMIT_NOFILE, "invalid");

    uv_snapshot!(context.filters(), command, @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse environment variable `UV_RUN_RLIMIT_NOFILE` with invalid value `invalid`: invalid digit found in string
    ");
}

#[test]
fn run_open_file_limit_override_exceeds_hard_limit() {
    let context = uv_test::test_context!("3.12");
    let python = &context.python_versions[0].1;

    let mut command = context.external_command("sh");
    command
        .arg("-c")
        .arg("ulimit -S -n 128; ulimit -H -n 128; exec \"$@\"")
        .arg("sh")
        .arg(get_bin!())
        .arg("run")
        .arg("--no-project")
        .arg("--")
        .arg(python)
        .arg("-c")
        .arg("pass")
        .env(EnvVars::UV_CACHE_DIR, context.cache_dir.path())
        .env(EnvVars::UV_RUN_RLIMIT_NOFILE, "256");

    uv_snapshot!(context.filters(), command, @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to apply `UV_RUN_RLIMIT_NOFILE` value `256`
      cause: requested open file limit (256) exceeds the hard limit (128)
    ");
}

/// Regression test for #17512: syncing a workspace with more editable source members than the hard
/// `RLIMIT_NOFILE` limit must not exhaust file descriptors by opening `.lock` files for queued
/// builds before a build slot is available.
#[test]
#[cfg(unix)]
fn large_workspace_under_low_open_file_limit() {
    let context = uv_test::test_context!("3.12");

    let backend = indoc! {r#"
        import pathlib, zipfile

        def _meta(name):
            return f"Metadata-Version: 2.1\nName: {name}\nVersion: 0.1.0\n"

        def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
            name = pathlib.Path.cwd().name
            dist = name.replace("-", "_")
            whl = pathlib.Path(wheel_directory) / f"{dist}-0.1.0-py3-none-any.whl"
            with zipfile.ZipFile(whl, "w") as zf:
                zf.writestr(f"{dist}/__init__.py", "")
                zf.writestr(f"{dist}-0.1.0.dist-info/METADATA", _meta(name))
                zf.writestr(
                    f"{dist}-0.1.0.dist-info/WHEEL",
                    "Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
                )
                zf.writestr(f"{dist}-0.1.0.dist-info/RECORD", "")
            return whl.name

        def build_editable(wheel_directory, config_settings=None, metadata_directory=None):
            return build_wheel(wheel_directory, config_settings, metadata_directory)

        def prepare_metadata_for_build_editable(metadata_directory, config_settings=None):
            name = pathlib.Path.cwd().name
            dist = name.replace("-", "_")
            di = pathlib.Path(metadata_directory) / f"{dist}-0.1.0.dist-info"
            di.mkdir(parents=True, exist_ok=True)
            (di / "METADATA").write_text(_meta(name))
            return di.name

        def get_requires_for_build_editable(config_settings=None):
            return []

        def get_requires_for_build_wheel(config_settings=None):
            return []
    "#};

    let member_count = 140usize;
    let mut deps = Vec::with_capacity(member_count);
    let mut sources = Vec::with_capacity(member_count);
    for i in 0..member_count {
        let name = format!("member-{i:03}");
        let member = context.temp_dir.child("members").child(&name);
        member.child("_backend.py").write_str(backend).unwrap();
        let member_pyproject = formatdoc! {r#"
            [build-system]
            requires = []
            build-backend = "_backend"
            backend-path = ["."]

            [project]
            name = "{name}"
            dynamic = ["version"]
        "#};
        member
            .child("pyproject.toml")
            .write_str(&member_pyproject)
            .unwrap();
        deps.push(format!(r#""{name}""#));
        sources.push(format!("{name} = {{ workspace = true }}"));
    }

    let root_pyproject = formatdoc! {r#"
        [project]
        name = "big-ws"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = [{deps}]

        [tool.uv.workspace]
        members = ["members/*"]

        [tool.uv.sources]
        {sources}
    "#,
        deps = deps.join(", "),
        sources = sources.join("\n"),
    };
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&root_pyproject)
        .unwrap();

    // Limit both soft and hard NOFILE below the number of workspace members (128 < 140) and
    // cap concurrent builds to 8 so active build subprocesses + pipes also fit comfortably.
    let mut command = context.external_command("sh");
    command
        .current_dir(context.temp_dir.path())
        .arg("-c")
        .arg("ulimit -S -n 128; ulimit -H -n 128; exec \"$@\"")
        .arg("sh")
        .arg(get_bin!())
        .arg("sync")
        .arg("--no-cache")
        .arg("--python")
        .arg("3.12")
        .env(EnvVars::UV_CACHE_DIR, context.cache_dir.path())
        .env(EnvVars::UV_CONCURRENT_BUILDS, "8");

    command.assert().success();
}

/// Regression test for #17512: nested PEP 517 source builds must not deadlock when
/// `UV_CONCURRENT_BUILDS=1` bounds top-level source cache-shard locks to a single permit.
#[test]
fn nested_source_builds_with_single_build_slot() {
    let context = uv_test::test_context!("3.12");

    let backend = indoc! {r#"
        import pathlib, zipfile

        def _meta(name):
            return f"Metadata-Version: 2.1\nName: {name}\nVersion: 0.1.0\n"

        def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
            name = pathlib.Path.cwd().name
            dist = name.replace("-", "_")
            whl = pathlib.Path(wheel_directory) / f"{dist}-0.1.0-py3-none-any.whl"
            with zipfile.ZipFile(whl, "w") as zf:
                zf.writestr(f"{dist}/__init__.py", "")
                zf.writestr(f"{dist}-0.1.0.dist-info/METADATA", _meta(name))
                zf.writestr(
                    f"{dist}-0.1.0.dist-info/WHEEL",
                    "Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
                )
                zf.writestr(f"{dist}-0.1.0.dist-info/RECORD", "")
            return whl.name

        def prepare_metadata_for_build_wheel(metadata_directory, config_settings=None):
            name = pathlib.Path.cwd().name
            dist = name.replace("-", "_")
            di = pathlib.Path(metadata_directory) / f"{dist}-0.1.0.dist-info"
            di.mkdir(parents=True, exist_ok=True)
            (di / "METADATA").write_text(_meta(name))
            return di.name

        def get_requires_for_build_wheel(config_settings=None):
            return []
    "#};

    let depth = 3usize;
    for i in (0..=depth).rev() {
        let pkg = context.temp_dir.child(format!("pkg-{i:02}"));
        pkg.child("_backend.py").write_str(backend).unwrap();
        let requires = if i == depth {
            "[]".to_string()
        } else {
            let next_path = context.temp_dir.child(format!("pkg-{:02}", i + 1));
            let next_url = uv_redacted::SafeUrl::from_file_path(next_path.path()).unwrap();
            format!(r#"["pkg-{:02} @ {next_url}"]"#, i + 1)
        };
        let pyproject = formatdoc! {r#"
            [build-system]
            requires = {requires}
            build-backend = "_backend"
            backend-path = ["."]

            [project]
            name = "pkg-{i:02}"
            dynamic = ["version"]
        "#};
        pkg.child("pyproject.toml").write_str(&pyproject).unwrap();
    }

    let root_pkg = context.temp_dir.child("pkg-00");
    let root_url = uv_redacted::SafeUrl::from_file_path(root_pkg.path()).unwrap();
    let req_in = context.temp_dir.child("requirements.in");
    req_in
        .write_str(&format!("pkg-00 @ {root_url}\n"))
        .unwrap();

    context
        .pip_compile()
        .arg("--no-cache")
        .arg(req_in.path())
        .env(EnvVars::UV_CONCURRENT_BUILDS, "1")
        .assert()
        .success();

    context
        .pip_install()
        .arg("--no-cache")
        .arg("--no-deps")
        .arg(root_pkg.path())
        .env(EnvVars::UV_CONCURRENT_BUILDS, "1")
        .assert()
        .success();
}
