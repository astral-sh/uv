//! Universal resolution after a direct dependency changes in a locked project.

extern crate uv_performance_memory_allocator;

use clap::Parser;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use uv::GlobalInitialization;
use uv_cli::Cli;
use uv_command_support::ExitStatus;

fn lock_incremental_requests(c: &mut Criterion) {
    let project = tempfile::tempdir().expect("Failed to create project");
    let cache = project.path().join("cache");
    let pyproject = project.path().join("pyproject.toml");
    let lockfile = project.path().join("uv.lock");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");
    let write_project = |version: &str| {
        fs_err::write(
            &pyproject,
            format!(
                r#"[project]
name = "incremental"
version = "0.1.0"
requires-python = ">=3.11"
dependencies = ["requests=={version}"]
"#
            ),
        )
        .expect("Failed to write project");
    };
    let lock_command = |offline: bool| {
        let mut command = vec![
            "uv",
            "lock",
            "--project",
            project.path().to_str().expect("Invalid project path"),
            "--cache-dir",
            cache.to_str().expect("Invalid cache path"),
            "--no-config",
            "--no-locked",
            "--exclude-newer",
            "2024-09-01",
            "--quiet",
        ];
        if offline {
            command.push("--offline");
        }
        Cli::try_parse_from(command).expect("Invalid lock command")
    };
    let lock = |command, initialization| {
        let status = runtime
            .block_on(uv::run(command, initialization))
            .expect("Failed to lock project");
        assert!(matches!(status, ExitStatus::Success));
    };

    write_project("2.31.0");
    lock(lock_command(false), GlobalInitialization::Initialize);
    let stale = fs_err::read(&lockfile).expect("Failed to read original lockfile");

    write_project("2.32.3");
    lock(lock_command(false), GlobalInitialization::Reuse);
    let updated = fs_err::read(&lockfile).expect("Failed to read updated lockfile");
    assert_ne!(stale, updated);

    // Verify the offline update once outside the timed loop.
    fs_err::write(&lockfile, &stale).expect("Failed to restore lockfile");
    lock(lock_command(true), GlobalInitialization::Reuse);
    assert_eq!(
        fs_err::read(&lockfile).expect("Failed to read offline lockfile"),
        updated
    );

    c.bench_function("lock_incremental_requests", |b| {
        b.iter_batched(
            || {
                // Restore the stale lock so each sample takes the incremental resolver path.
                fs_err::write(&lockfile, &stale).expect("Failed to restore lockfile");
                lock_command(true)
            },
            |command| lock(command, GlobalInitialization::Reuse),
            BatchSize::PerIteration,
        );
    });
}

criterion_group!(benches, lock_incremental_requests);
criterion_main!(benches);
