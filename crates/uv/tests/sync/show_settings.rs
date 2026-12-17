use std::process::Command;

use assert_cmd::assert::OutputAssertExt;
use assert_fs::prelude::*;
use test_case::test_case;
use uv_redacted::SafeUrl;
use uv_static::EnvVars;

use uv_test::{TestContext, capture_uv_snapshot, diff_uv_snapshot, get_bin, uv_snapshot};

/// Add shared arguments to a command.
///
/// In particular, remove any user-defined environment variables and set any machine-specific
/// environment variables to static values.
fn add_shared_args(mut command: Command) -> Command {
    command
        .env(EnvVars::UV_LINK_MODE, "clone")
        .env(EnvVars::UV_CONCURRENT_DOWNLOADS, "50")
        .env(EnvVars::UV_CONCURRENT_BUILDS, "16")
        .env(EnvVars::UV_CONCURRENT_INSTALLS, "8")
        .env(EnvVars::UV_CONCURRENT_CACHE_READS, "2")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER)
        .env_remove(EnvVars::UV_SYSTEM_CERTS)
        .env_remove(EnvVars::UV_TLS_CA_STORE)
        .env_remove(EnvVars::UV_PYTHON_DOWNLOADS);

    if cfg!(unix) {
        // Avoid locale issues in tests
        command.env(EnvVars::LC_ALL, "C");
    }
    command
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn show_settings_returns_before_running_commands() {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(context.filters(), add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"]), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    "#);

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.cache_size())
        .arg("--show-settings"), @"
    ...
             \"[CACHE_DIR]/\",
         ),
     }
    +SizeArgs {
    +    output_format: Auto,
    +    human: false,
    +}
    ...
    ");

    add_shared_args(context.pip_tree())
        .arg("--python")
        .arg("does-not-exist")
        .arg("--show-settings")
        .assert()
        .success();

    add_shared_args(context.python_find())
        .arg("does-not-exist")
        .arg("--show-settings")
        .assert()
        .success();

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.python_pin())
        .arg("--no-project")
        .arg("--show-settings")
        .arg("3.12"), @r#"
    ...
             "[CACHE_DIR]/",
         ),
     }
    +PythonPinSettings {
    +    request: Some(
    +        "3.12",
    +    ),
    +    resolved: false,
    +    no_project: true,
    +    global: false,
    +    rm: false,
    +    install_mirrors: PythonInstallMirrors {
    +        python_install_mirror: None,
    +        pypy_install_mirror: None,
    +        graalpy_install_mirror: None,
    +        pyodide_install_mirror: None,
    +        python_downloads_json_url: None,
    +    },
    +}
    ...
    "#);

    assert!(!context.temp_dir.child(".python-version").exists());

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.workspace_dir())
        .arg("--show-settings"), @"
    ...
             \"[CACHE_DIR]/\",
         ),
     }
    +WorkspaceDirArgs {
    +    package: None,
    +}
    ...
    ");

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.workspace_list())
        .arg("--show-settings"), @"
    ...
             \"[CACHE_DIR]/\",
         ),
     }
    +WorkspaceListArgs {
    +    paths: false,
    +    scripts: false,
    +}
    ...
    ");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn pip_compile_baseline() {
    let context = uv_test::test_context!("3.12");

    capture_uv_snapshot!(context.filters(), add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    PipCompileSettings {
        format: None,
        src_file: [
            Local(
                "requirements.in",
            ),
        ],
        constraints: [],
        overrides: [],
        excludes: [],
        build_constraints: [],
        build_hash_checking: Verify,
        constraints_from_workspace: [],
        overrides_from_workspace: [],
        excludes_from_workspace: [],
        build_constraints_from_workspace: [],
        environments: SupportedEnvironments(
            [],
        ),
        required_environments: SupportedEnvironments(
            [],
        ),
        minimum_libc_version: None,
        refresh: None(
            Timestamp(
                SystemTime {
                    tv_sec: [TIME],
                    tv_nsec: [TIME],
                },
            ),
        ),
        settings: PipSettings {
            index_options: IndexLocations {
                indexes: [],
                flat_index: [],
                no_index: false,
            },
            python: None,
            install_mirrors: PythonInstallMirrors {
                python_install_mirror: None,
                pypy_install_mirror: None,
                graalpy_install_mirror: None,
                pyodide_install_mirror: None,
                python_downloads_json_url: None,
            },
            system: false,
            extras: ExtrasSpecification(
                ExtrasSpecificationInner {
                    include: Some(
                        [],
                    ),
                    exclude: [],
                    only_extras: false,
                    history: ExtrasSpecificationHistory {
                        extra: [],
                        only_extra: [],
                        no_extra: [],
                        all_extras: false,
                        no_default_extras: false,
                        defaults: List(
                            [],
                        ),
                    },
                },
            ),
            groups: [],
            break_system_packages: false,
            target: None,
            prefix: None,
            index_strategy: FirstIndex,
            keyring_provider: Disabled,
            torch_backend: None,
            cuda_driver_version: None,
            amd_gpu_architecture: None,
            build_isolation: Isolate,
            extra_build_dependencies: ExtraBuildDependencies(
                {},
            ),
            extra_build_variables: ExtraBuildVariables(
                {},
            ),
            build_options: BuildOptions {
                no_binary: NoBinary {
                    all: false,
                    packages: [],
                },
                no_build: NoBuild {
                    all: false,
                    packages: [],
                },
            },
            allow_empty_requirements: false,
            strict: false,
            dependency_mode: Transitive,
            resolution: Highest,
            prerelease: Prerelease {
                global: IfNecessary,
                package: PrereleasePackage(
                    {},
                ),
            },
            fork_strategy: RequiresPython,
            variants_target: None,
            dependency_metadata: DependencyMetadata(
                {},
            ),
            output_file: None,
            no_strip_extras: false,
            no_strip_markers: false,
            no_annotate: false,
            no_header: false,
            custom_compile_command: None,
            generate_hashes: false,
            config_setting: ConfigSettings(
                {},
            ),
            config_settings_package: PackageConfigSettings(
                {},
            ),
            python_version: None,
            python_platform: None,
            universal: false,
            exclude_newer: ExcludeNewer {
                global: None,
                package: ExcludeNewerPackage(
                    {},
                ),
            },
            no_emit_package: [],
            emit_index_url: false,
            emit_find_links: false,
            emit_build_options: false,
            emit_marker_expression: false,
            emit_index_annotation: false,
            annotation_style: Split,
            link_mode: Clone,
            compile_bytecode: false,
            sources: None,
            hash_checking: Some(
                Verify,
            ),
            upgrade: Upgrade {
                strategy: None,
                constraints: {},
            },
            reinstall: None,
        },
    }
    "#);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn publish_resolved_settings() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    context
        .temp_dir
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
        publish-url = "https://test.pypi.org/legacy/"
        trusted-publishing = "never"
        preview-features = ["pypi-attestations"]
        attestations = "always"
        check-url = "https://check-user:check-secret@test.pypi.org/simple/"
        keyring-provider = "subprocess"

        [[index]]
        name = "private"
        url = "https://index-user:index-secret@test.pypi.org/simple/"
    "#})?;

    let configured = capture_uv_snapshot!(context.filters(), add_shared_args(context.publish())
        .arg("--show-settings")
        .env(EnvVars::UV_PUBLISH_TOKEN, "publish-secret-token"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [
                PypiAttestations,
            ],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    PublishSettings {
        files: [
            "dist/*",
        ],
        username: Some(
            "__token__",
        ),
        password: Some(
            "****",
        ),
        index: None,
        dry_run: false,
        no_attestations: false,
        publish_url: SafeUrl {
            scheme: "https",
            cannot_be_a_base: false,
            username: "",
            password: None,
            host: Some(
                Domain(
                    "test.pypi.org",
                ),
            ),
            port: None,
            path: "/legacy/",
            query: None,
            fragment: None,
        },
        trusted_publishing: Never,
        attestations: Always,
        keyring_provider: Subprocess,
        check_url: Some(
            Url(
                VerbatimUrl {
                    url: SafeUrl {
                        scheme: "https",
                        cannot_be_a_base: false,
                        username: "check-user",
                        password: Some(
                            "****",
                        ),
                        host: Some(
                            Domain(
                                "test.pypi.org",
                            ),
                        ),
                        port: None,
                        path: "/simple/",
                        query: None,
                        fragment: None,
                    },
                    given: Some(
                        "https://check-user:****@test.pypi.org/simple/",
                    ),
                    expanded: false,
                    force_relative: false,
                },
            ),
        ),
        index_locations: IndexLocations {
            indexes: [
                Index {
                    name: Some(
                        IndexName(
                            "private",
                        ),
                    ),
                    url: Url(
                        VerbatimUrl {
                            url: SafeUrl {
                                scheme: "https",
                                cannot_be_a_base: false,
                                username: "index-user",
                                password: Some(
                                    "****",
                                ),
                                host: Some(
                                    Domain(
                                        "test.pypi.org",
                                    ),
                                ),
                                port: None,
                                path: "/simple/",
                                query: None,
                                fragment: None,
                            },
                            given: Some(
                                "https://index-user:****@test.pypi.org/simple/",
                            ),
                            expanded: false,
                            force_relative: false,
                        },
                    ),
                    artifact_base_url: None,
                    explicit: false,
                    default: false,
                    origin: Some(
                        Project,
                    ),
                    format: Simple,
                    publish_url: None,
                    authenticate: Auto,
                    ignore_error_codes: None,
                    cache_control: None,
                    hash_algorithm: None,
                    exclude_newer: None,
                    exclude_newer_package: {},
                },
            ],
            flat_index: [],
            no_index: false,
        },
    }
    "#);

    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.publish())
        .arg("--show-settings")
        .arg("--trusted-publishing")
        .arg("always")
        .args(["--attestations", "automatic"])
        .env(EnvVars::UV_PUBLISH_TOKEN, "publish-secret-token"), @"
    ...
             query: None,
             fragment: None,
         },
    -    trusted_publishing: Never,
    -    attestations: Always,
    +    trusted_publishing: Always,
    +    attestations: Automatic,
         keyring_provider: Subprocess,
         check_url: Some(
             Url(
    ...
    ");

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn pip_install_baseline() {
    let context = uv_test::test_context!("3.12");

    capture_uv_snapshot!(context.filters(), add_shared_args(context.pip_install())
        .arg("--show-settings")
        .arg("-r")
        .arg("requirements.in"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    PipInstallSettings {
        package: [],
        requirements: [
            Local(
                "requirements.in",
            ),
        ],
        editables: [],
        editable: None,
        constraints: [],
        overrides: [],
        excludes: [],
        build_constraints: [],
        build_hash_checking: Verify,
        dry_run: Disabled,
        output_format: Text,
        constraints_from_workspace: [],
        overrides_from_workspace: [],
        excludes_from_workspace: [],
        build_constraints_from_workspace: [],
        modifications: Sufficient,
        refresh: None(
            Timestamp(
                SystemTime {
                    tv_sec: [TIME],
                    tv_nsec: [TIME],
                },
            ),
        ),
        settings: PipSettings {
            index_options: IndexLocations {
                indexes: [],
                flat_index: [],
                no_index: false,
            },
            python: None,
            install_mirrors: PythonInstallMirrors {
                python_install_mirror: None,
                pypy_install_mirror: None,
                graalpy_install_mirror: None,
                pyodide_install_mirror: None,
                python_downloads_json_url: None,
            },
            system: false,
            extras: ExtrasSpecification(
                ExtrasSpecificationInner {
                    include: Some(
                        [],
                    ),
                    exclude: [],
                    only_extras: false,
                    history: ExtrasSpecificationHistory {
                        extra: [],
                        only_extra: [],
                        no_extra: [],
                        all_extras: false,
                        no_default_extras: false,
                        defaults: List(
                            [],
                        ),
                    },
                },
            ),
            groups: [],
            break_system_packages: false,
            target: None,
            prefix: None,
            index_strategy: FirstIndex,
            keyring_provider: Disabled,
            torch_backend: None,
            cuda_driver_version: None,
            amd_gpu_architecture: None,
            build_isolation: Isolate,
            extra_build_dependencies: ExtraBuildDependencies(
                {},
            ),
            extra_build_variables: ExtraBuildVariables(
                {},
            ),
            build_options: BuildOptions {
                no_binary: NoBinary {
                    all: false,
                    packages: [],
                },
                no_build: NoBuild {
                    all: false,
                    packages: [],
                },
            },
            allow_empty_requirements: false,
            strict: false,
            dependency_mode: Transitive,
            resolution: Highest,
            prerelease: Prerelease {
                global: IfNecessary,
                package: PrereleasePackage(
                    {},
                ),
            },
            fork_strategy: RequiresPython,
            variants_target: None,
            dependency_metadata: DependencyMetadata(
                {},
            ),
            output_file: None,
            no_strip_extras: false,
            no_strip_markers: false,
            no_annotate: false,
            no_header: false,
            custom_compile_command: None,
            generate_hashes: false,
            config_setting: ConfigSettings(
                {},
            ),
            config_settings_package: PackageConfigSettings(
                {},
            ),
            python_version: None,
            python_platform: None,
            universal: false,
            exclude_newer: ExcludeNewer {
                global: None,
                package: ExcludeNewerPackage(
                    {},
                ),
            },
            no_emit_package: [],
            emit_index_url: false,
            emit_find_links: false,
            emit_build_options: false,
            emit_marker_expression: false,
            emit_index_annotation: false,
            annotation_style: Split,
            link_mode: Clone,
            compile_bytecode: false,
            sources: None,
            hash_checking: Some(
                Verify,
            ),
            upgrade: Upgrade {
                strategy: None,
                constraints: {},
            },
            reinstall: None,
        },
    }
    "#);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn lock_baseline() {
    let context = uv_test::test_context!("3.12");

    capture_uv_snapshot!(context.filters(), add_shared_args(context.lock())
        .arg("--show-settings"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    LockSettings {
        lock_check: Disabled,
        frozen: None,
        dry_run: Disabled,
        script: None,
        python: None,
        install_mirrors: PythonInstallMirrors {
            python_install_mirror: None,
            pypy_install_mirror: None,
            graalpy_install_mirror: None,
            pyodide_install_mirror: None,
            python_downloads_json_url: None,
        },
        refresh: None(
            Timestamp(
                SystemTime {
                    tv_sec: [TIME],
                    tv_nsec: [TIME],
                },
            ),
        ),
        settings: ResolverSettings {
            build_options: BuildOptions {
                no_binary: NoBinary {
                    all: false,
                    packages: [],
                },
                no_build: NoBuild {
                    all: false,
                    packages: [],
                },
            },
            config_setting: ConfigSettings(
                {},
            ),
            config_settings_package: PackageConfigSettings(
                {},
            ),
            variants_target: None,
            dependency_metadata: DependencyMetadata(
                {},
            ),
            exclude_newer: ExcludeNewer {
                global: None,
                package: ExcludeNewerPackage(
                    {},
                ),
            },
            fork_strategy: RequiresPython,
            index_locations: IndexLocations {
                indexes: [],
                flat_index: [],
                no_index: false,
            },
            index_strategy: FirstIndex,
            keyring_provider: Disabled,
            link_mode: Clone,
            build_hash_checking: Verify,
            build_isolation: Isolate,
            extra_build_dependencies: ExtraBuildDependencies(
                {},
            ),
            extra_build_variables: ExtraBuildVariables(
                {},
            ),
            prerelease: Prerelease {
                global: IfNecessary,
                package: PrereleasePackage(
                    {},
                ),
            },
            resolution: Highest,
            sources: None,
            torch_backend: None,
            cuda_driver_version: None,
            amd_gpu_architecture: None,
            upgrade: Upgrade {
                strategy: None,
                constraints: {},
            },
        },
    }
    "#);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn version_baseline() {
    let context = uv_test::test_context!("3.12");

    capture_uv_snapshot!(context.filters(), add_shared_args(context.version())
        .arg("--show-settings"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    VersionSettings {
        value: None,
        bump: [],
        short: false,
        output_format: Text,
        dry_run: false,
        lock_check: Disabled,
        frozen: None,
        active: Warn,
        no_sync: false,
        package: None,
        python: None,
        install_mirrors: PythonInstallMirrors {
            python_install_mirror: None,
            pypy_install_mirror: None,
            graalpy_install_mirror: None,
            pyodide_install_mirror: None,
            python_downloads_json_url: None,
        },
        refresh: None(
            Timestamp(
                SystemTime {
                    tv_sec: [TIME],
                    tv_nsec: [TIME],
                },
            ),
        ),
        settings: ResolverInstallerSettings {
            resolver: ResolverSettings {
                build_options: BuildOptions {
                    no_binary: NoBinary {
                        all: false,
                        packages: [],
                    },
                    no_build: NoBuild {
                        all: false,
                        packages: [],
                    },
                },
                config_setting: ConfigSettings(
                    {},
                ),
                config_settings_package: PackageConfigSettings(
                    {},
                ),
                variants_target: None,
                dependency_metadata: DependencyMetadata(
                    {},
                ),
                exclude_newer: ExcludeNewer {
                    global: None,
                    package: ExcludeNewerPackage(
                        {},
                    ),
                },
                fork_strategy: RequiresPython,
                index_locations: IndexLocations {
                    indexes: [],
                    flat_index: [],
                    no_index: false,
                },
                index_strategy: FirstIndex,
                keyring_provider: Disabled,
                link_mode: Clone,
                build_hash_checking: Verify,
                build_isolation: Isolate,
                extra_build_dependencies: ExtraBuildDependencies(
                    {},
                ),
                extra_build_variables: ExtraBuildVariables(
                    {},
                ),
                prerelease: Prerelease {
                    global: IfNecessary,
                    package: PrereleasePackage(
                        {},
                    ),
                },
                resolution: Highest,
                sources: None,
                torch_backend: None,
                cuda_driver_version: None,
                amd_gpu_architecture: None,
                upgrade: Upgrade {
                    strategy: None,
                    constraints: {},
                },
            },
            compile_bytecode: false,
            reinstall: None,
        },
        malware_settings: MalwareCheckSettings {
            enabled: false,
            malware_check_url: None,
        },
    }
    "#);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn tool_install_baseline() {
    let context = uv_test::test_context!("3.12");

    capture_uv_snapshot!(context.filters(), add_shared_args(context.tool_install())
        .arg("--show-settings")
        .arg("anyio"), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    GlobalSettings {
        required_version: None,
        quiet: 0,
        verbose: 0,
        color: Auto,
        network_settings: NetworkSettings {
            connectivity: Online,
            offline: Disabled,
            certificates: CertificateSettings {
                custom: [CERTIFICATES],
                stores: Bundled,
            },
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            allow_insecure_host: [],
            read_timeout: [TIME],
            connect_timeout: [TIME],
            retries: 3,
            metadata_range_request: Fallback,
        },
        concurrency: Concurrency {
            downloads: 50,
            builds: 16,
            installs: 8,
            cache_reads: 2,
        },
        show_settings: true,
        preview: Preview {
            flags: [],
        },
        python_preference: Managed,
        python_arch: None,
        python_downloads: Automatic,
        no_progress: false,
        installer_metadata: true,
    }
    CacheSettings {
        no_cache: false,
        cache_dir: Some(
            "[CACHE_DIR]/",
        ),
    }
    ToolInstallSettings {
        package: "anyio",
        from: None,
        with: [],
        with_requirements: [],
        with_executables_from: [],
        with_editable: [],
        constraints: [],
        overrides: [],
        excludes: [],
        build_constraints: [],
        lfs: Disabled,
        python: None,
        python_platform: None,
        refresh: None(
            Timestamp(
                SystemTime {
                    tv_sec: [TIME],
                    tv_nsec: [TIME],
                },
            ),
        ),
        options: ResolverInstallerOptions {
            variants_target: None,
            indexes: IndexOptions {
                index: None,
                proxy_index: None,
                index_url: None,
                extra_index_url: None,
                no_index: None,
                find_links: None,
            },
            index_strategy: None,
            keyring_provider: None,
            resolution: None,
            prerelease: None,
            prerelease_package: None,
            fork_strategy: None,
            dependency_metadata: None,
            config_settings: None,
            config_settings_package: None,
            require_build_hashes: None,
            build_isolation: None,
            extra_build_dependencies: None,
            extra_build_variables: None,
            exclude_newer: None,
            exclude_newer_package: None,
            link_mode: Some(
                Clone,
            ),
            torch_backend: None,
            compile_bytecode: None,
            no_sources: None,
            no_sources_package: None,
            upgrade: None,
            reinstall: None,
            no_build: None,
            no_build_package: None,
            no_binary: None,
            no_binary_package: None,
        },
        settings: ResolverInstallerSettings {
            resolver: ResolverSettings {
                build_options: BuildOptions {
                    no_binary: NoBinary {
                        all: false,
                        packages: [],
                    },
                    no_build: NoBuild {
                        all: false,
                        packages: [],
                    },
                },
                config_setting: ConfigSettings(
                    {},
                ),
                config_settings_package: PackageConfigSettings(
                    {},
                ),
                variants_target: None,
                dependency_metadata: DependencyMetadata(
                    {},
                ),
                exclude_newer: ExcludeNewer {
                    global: None,
                    package: ExcludeNewerPackage(
                        {},
                    ),
                },
                fork_strategy: RequiresPython,
                index_locations: IndexLocations {
                    indexes: [],
                    flat_index: [],
                    no_index: false,
                },
                index_strategy: FirstIndex,
                keyring_provider: Disabled,
                link_mode: Clone,
                build_hash_checking: Verify,
                build_isolation: Isolate,
                extra_build_dependencies: ExtraBuildDependencies(
                    {},
                ),
                extra_build_variables: ExtraBuildVariables(
                    {},
                ),
                prerelease: Prerelease {
                    global: IfNecessary,
                    package: PrereleasePackage(
                        {},
                    ),
                },
                resolution: Highest,
                sources: None,
                torch_backend: None,
                cuda_driver_version: None,
                amd_gpu_architecture: None,
                upgrade: Upgrade {
                    strategy: None,
                    constraints: {},
                },
            },
            compile_bytecode: false,
            reinstall: None,
        },
        build_defaults: ToolBuildDefaults {
            reset_no_build: false,
            reset_no_binary: false,
            rules: ToolBuildRules {
                no_build_package: {},
                no_binary_package: {},
                overrides: {},
            },
            receipt_lists: ToolReceiptLists {
                build_restrictions: None,
                wheel_restrictions: None,
                source_exclusions: None,
            },
        },
        force: false,
        editable: false,
        install_mirrors: PythonInstallMirrors {
            python_install_mirror: None,
            pypy_install_mirror: None,
            graalpy_install_mirror: None,
            pyodide_install_mirror: None,
            python_downloads_json_url: None,
        },
    }
    "#);
}

/// The receipt keeps the configured build restriction for older versions of
/// `uvx`, but the CLI selects a source build for `a` in the resolver options.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn tool_install_package_override() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.tool_install()).args([
            "--show-settings",
            "--no-build",
            "--no-binary-package",
            "a",
            "anyio"
        ])
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        no-build = true
        no-build-package = ["a"]
    "#})?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.tool_install())
        .arg("--config-file")
        .arg(config.path())
        .args(["--show-settings", "--no-binary-package", "a", "anyio"]), @r#"
    ...
                         "a",
                     ),
                 },
    -            overrides: {},
    +            overrides: {
    +                PackageName(
    +                    "a",
    +                ),
    +            },
             },
             receipt_lists: ToolReceiptLists {
    -            build_restrictions: None,
    +            build_restrictions: Some(
    +                [
    +                    PackageName(
    +                        "a",
    +                    ),
    +                ],
    +            ),
                 wheel_restrictions: Some(
                     [
                         PackageName(
    ...
    "#);

    Ok(())
}

/// Read from a `uv.toml` file in the current directory.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_uv_toml() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    // Resolution should use the lowest direct version, and generate hashes.
    let configured = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Pypi(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: Some(
    +                        Project,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: false,
    +        generate_hashes: true,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
    "#
    );

    // Resolution should use the highest version, and generate hashes.
    // Compare against output of the same command without `--resolution=highest`.
    let highest_resolution = diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .arg("--resolution=highest"), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: LowestDirect,
    +        resolution: Highest,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    "
    );

    // Resolution should use the highest version, and omit hashes.
    // Compare against output of the same command without `--no-generate-hashes`.
    diff_uv_snapshot!(context.filters(), &highest_resolution, add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .arg("--resolution=highest")
            .arg("--no-generate-hashes"), @"
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: true,
    +        generate_hashes: false,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
    "
    );

    Ok(())
}

/// Read from a `pyproject.toml` file in the current directory.
///
/// We prefer `uv.toml` when both are present, but respect `pyproject.toml` otherwise.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_pyproject_toml() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    // Write a `pyproject.toml` file to the directory.
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    // Resolution should use the lowest direct version, and generate hashes.
    let uv_toml = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Pypi(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: Some(
    +                        Project,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: false,
    +        generate_hashes: true,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
    "#
    );

    // Remove the `uv.toml` file.
    fs_err::remove_file(config.path())?;

    // Resolution should use the highest version, and omit hashes.
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @"");

    // Add configuration to the `pyproject.toml` file.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv.pip]
        python-platform = "x86_64-unknown-linux-gnu"
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    // Resolution should use the lowest direct version, and generate hashes.
    // Compare against output of the same command before replacing `uv.toml` with `pyproject.toml`.
    diff_uv_snapshot!(context.filters(), &uv_toml, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @"
    ...
                         artifact_base_url: None,
                         explicit: false,
                         default: true,
    -                    origin: Some(
    -                        Project,
    -                    ),
    +                    origin: None,
                         format: Simple,
                         publish_url: None,
                         authenticate: Auto,
    ...
                 {},
             ),
             python_version: None,
    -        python_platform: None,
    +        python_platform: Some(
    +            X8664UnknownLinuxGnu,
    +        ),
             universal: false,
             exclude_newer: ExcludeNewer {
                 global: None,
    ...
    "
    );

    Ok(())
}

/// Merge index URLs across configuration.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_index_url() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `pyproject.toml` file to the directory.
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv.pip]
        index-url = "https://test.pypi.org/simple"
        extra-index-url = ["https://pypi.org/simple"]
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    let configured = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Pypi(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: false,
    +                    origin: None,
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +                Index {
    +                    name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "test.pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://test.pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: None,
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
    "#
    );

    // Providing an additional index URL on the command-line should be merged with the
    // configuration file.
    // Compare against output of the same command without `--extra-index-url`.
    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .arg("--extra-index-url")
        .arg("https://test.pypi.org/simple"), @r#"
    ...
                 indexes: [
                     Index {
                         name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "test.pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://test.pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: false,
    +                    origin: Some(
    +                        Cli,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +                Index {
    +                    name: None,
                         url: Pypi(
                             VerbatimUrl {
                                 url: SafeUrl {
    ...
    "#
    );

    Ok(())
}

/// Allow `--find-links` in configuration files.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_find_links() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `pyproject.toml` file to the directory.
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv.pip]
        no-index = true
        find-links = ["https://download.pytorch.org/whl/torch_stable.html"]
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("tqdm")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         settings: PipSettings {
             index_options: IndexLocations {
                 indexes: [],
    -            flat_index: [],
    -            no_index: false,
    +            flat_index: [
    +                Index {
    +                    name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "download.pytorch.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/whl/torch_stable.html",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://download.pytorch.org/whl/torch_stable.html",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: false,
    +                    origin: None,
    +                    format: Flat,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
    +            no_index: true,
             },
             python: None,
             install_mirrors: PythonInstallMirrors {
    ...
    "#
    );

    Ok(())
}

/// Merge configuration between the top-level `tool.uv` and the more specific `tool.uv.pip`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_top_level() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write out to the top-level (`tool.uv`, rather than `tool.uv.pip`).
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv]
        resolution = "lowest-direct"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    "
    );

    // Write out to both the top-level (`tool.uv`) and the pip section (`tool.uv.pip`). The
    // `tool.uv.pip` section should take precedence when combining.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv]
        resolution = "lowest-direct"
        extra-index-url = ["https://test.pypi.org/simple"]

        [tool.uv.pip]
        resolution = "highest"
        extra-index-url = ["https://download.pytorch.org/whl"]
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    let combined = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "download.pytorch.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/whl",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://download.pytorch.org/whl",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: false,
    +                    origin: None,
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +                Index {
    +                    name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "test.pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://test.pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: false,
    +                    origin: None,
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
    "#
    );

    // But the command-line should take precedence over both.
    // Compare against output of the same command without `--resolution=lowest-direct`.
    diff_uv_snapshot!(context.filters(), &combined, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .arg("--resolution=lowest-direct"), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    "
    );

    Ok(())
}

/// Verify that user configuration is respected.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_user_configuration() -> anyhow::Result<()> {
    let xdg = assert_fs::TempDir::new().expect("Failed to create temp dir");
    let uv = xdg.child("uv");
    let config = uv.child("uv.toml");
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .env(EnvVars::XDG_CONFIG_HOME, xdg.path())
    );

    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    // Resolution should use the lowest direct version.
    let user_configuration = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_HOME, xdg.path()), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    "
    );

    // Add a local configuration to generate hashes.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r"
        [pip]
        generate-hashes = true
    "})?;

    // Resolution should use the lowest direct version and generate hashes.
    // Compare against output of the same command without the local `generate-hashes = true` setting.
    diff_uv_snapshot!(context.filters(), &user_configuration, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_HOME, xdg.path()), @"
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: false,
    +        generate_hashes: true,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
    "
    );

    // Add a local configuration to override the user configuration.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "highest"
    "#})?;

    // Resolution should use the highest version.
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_HOME, xdg.path()), @"");

    // However, the user-level `tool.uv.pip` settings override the project-level `tool.uv` settings.
    // This is awkward, but we merge the user configuration into the workspace configuration, so
    // the resulting configuration has both `tool.uv.pip.resolution` (from the user configuration)
    // and `tool.uv.resolution` (from the workspace settings), so we choose the former.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        resolution = "highest"
    "#})?;

    // Resolution should use the lowest direct version.
    // Compare against output of the same command without the local top-level
    // `resolution = "highest"` setting.
    diff_uv_snapshot!(context.filters(), &user_configuration, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_HOME, xdg.path()), @""
    );

    Ok(())
}

/// The project overrides the user's `no-build = false`. The system's rule for
/// `foo` still matters because `--no-binary foo` in a requirements file can
/// override a global build ban.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_pip_no_build_across_files() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-build = true")?;
    let system = assert_fs::TempDir::new()?;
    system
        .child("uv/uv.toml")
        .write_str(r#"no-build-package = ["foo"]"#)?;

    let configured = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_DIRS, system.path())
        .env_remove(EnvVars::UV_NO_SYSTEM_CONFIG), @r#"
    ...
                     packages: [],
                 },
                 no_build: NoBuild {
    -                all: false,
    -                packages: [],
    +                all: true,
    +                packages: [
    +                    PackageName(
    +                        "foo",
    +                    ),
    +                ],
                 },
             },
             allow_empty_requirements: false,
    ...
    "#);

    context
        .user_config_dir
        .child("uv/uv.toml")
        .write_str("no-build = false")?;
    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_DIRS, system.path())
        .env_remove(EnvVars::UV_NO_SYSTEM_CONFIG), @"");
    Ok(())
}

/// A user-level `no-binary = false` cannot clear the system's named wheel ban
/// when the project sets `no-binary = true`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_pip_no_binary_across_files() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-binary = true")?;
    let system = assert_fs::TempDir::new()?;
    system
        .child("uv/uv.toml")
        .write_str(r#"no-binary-package = ["foo"]"#)?;

    let configured = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_DIRS, system.path())
        .env_remove(EnvVars::UV_NO_SYSTEM_CONFIG), @r#"
    ...
             ),
             build_options: BuildOptions {
                 no_binary: NoBinary {
    -                all: false,
    -                packages: [],
    +                all: true,
    +                packages: [
    +                    PackageName(
    +                        "foo",
    +                    ),
    +                ],
                 },
                 no_build: NoBuild {
                     all: false,
    ...
    "#);

    context
        .user_config_dir
        .child("uv/uv.toml")
        .write_str("no-binary = false")?;
    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_DIRS, system.path())
        .env_remove(EnvVars::UV_NO_SYSTEM_CONFIG), @"");
    Ok(())
}

/// Verify that system configuration can be disabled with `UV_NO_SYSTEM_CONFIG`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_system_configuration_can_be_disabled() -> anyhow::Result<()> {
    let xdg = assert_fs::TempDir::new().expect("Failed to create temp dir");
    let uv = xdg.child("uv");
    let config = uv.child("uv.toml");
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .env(EnvVars::XDG_CONFIG_DIRS, xdg.path())
    );

    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_DIRS, xdg.path())
        .env_remove(EnvVars::UV_NO_SYSTEM_CONFIG), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    ");

    diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_DIRS, xdg.path())
        .env(EnvVars::UV_NO_SYSTEM_CONFIG, "1"),
        @""
    );

    Ok(())
}

/// When running a user-level command (like `uv tool install`), we should read user configuration,
/// but ignore project-local configuration.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_tool() -> anyhow::Result<()> {
    // Create a temporary directory to store the user configuration.
    let xdg = assert_fs::TempDir::new().expect("Failed to create temp dir");
    let uv = xdg.child("uv");
    let config = uv.child("uv.toml");
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.tool_install())
            .arg("--show-settings")
            .arg("requirements.in")
            .env(EnvVars::XDG_CONFIG_HOME, xdg.path())
    );

    config.write_str(indoc::indoc! {r#"
        resolution = "lowest-direct"
    "#})?;

    // Add a local configuration to disable build isolation.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r"
        no-build-isolation = true
    "})?;

    // If we're running a user-level command, like `uv tool install`, we should use lowest direct,
    // but retain build isolation (since we ignore the local configuration).
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.tool_install())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::XDG_CONFIG_HOME, xdg.path()), @"
    ...
             },
             index_strategy: None,
             keyring_provider: None,
    -        resolution: None,
    +        resolution: Some(
    +            LowestDirect,
    +        ),
             prerelease: None,
             prerelease_package: None,
             fork_strategy: None,
    ...
                         {},
                     ),
                 },
    -            resolution: Highest,
    +            resolution: LowestDirect,
                 sources: None,
                 torch_backend: None,
                 cuda_driver_version: None,
    ...
    "
    );

    Ok(())
}

/// Read from a `pyproject.toml` file in the current directory. In this case, the `pyproject.toml`
/// file uses the Poetry schema.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_poetry_toml() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("pyproject.toml");
    config.write_str(indoc::indoc! {r#"
        [tool.poetry]
        name = "project"
        version = "0.1.0"

        [tool.poetry.dependencies]
        python = "^3.10"
        rich = "^13.7.1"

        [build-system]
        requires = ["poetry-core"]
        build-backend = "poetry.core.masonry.api"

        [tool.uv.pip]
        resolution = "lowest-direct"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    // Resolution should use the lowest direct version, and generate hashes.
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    "
    );

    Ok(())
}

/// Read from both a `uv.toml` and `pyproject.toml` file in the current directory.
///
/// Some fields in `[tool.uv]` are masked by `uv.toml` being defined, and should be warned about.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_both() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    // Write a `pyproject.toml` file to the directory
    let config = context.temp_dir.child("pyproject.toml");
    config.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv]
        offline = true
        dev-dependencies = ["pytest"]

        [tool.uv.pip]
        resolution = "highest"
        extra-index-url = ["https://test.pypi.org/simple"]
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    // Resolution should succeed, but warn that the `pip` section in `pyproject.toml` is ignored.
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Pypi(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: Some(
    +                        Project,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: false,
    +        generate_hashes: true,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
             reinstall: None,
         },
     }
    +
    +----- stderr -----
    +warning: The `tool.uv.dev-dependencies` field (used in `pyproject.toml`) is deprecated and will be removed in a future release; use `dependency-groups.dev` instead
    +warning: Found both a `uv.toml` file and a `[tool.uv]` section in an adjacent `pyproject.toml`. The following fields from `[tool.uv]` will be ignored in favor of the `uv.toml` file:
    +- offline
    +- pip
    ...
    "#
    );

    Ok(())
}

/// Read from both a `uv.toml` and `pyproject.toml` file in the current directory.
///
/// But the fields `[tool.uv]` defines aren't allowed in `uv.toml` so there's no warning.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_both_special_fields() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    // Write a `pyproject.toml` file to the directory
    let config = context.temp_dir.child("pyproject.toml");
    config.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [dependency-groups]
        dev = ["pytest"]
        mygroup = ["iniconfig"]

        [tool.uv.dependency-groups]
        mygroup = {requires-python = ">=3.12"}
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Pypi(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: Some(
    +                        Project,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: false,
    +        generate_hashes: true,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
    "#
    );

    Ok(())
}

/// Read preview settings from both a `uv.toml` and `pyproject.toml` file in the current directory.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_both_preview() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let uv_config = context.temp_dir.child("uv.toml");
    let pyproject = context.temp_dir.child("pyproject.toml");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    pyproject.write_str(indoc::indoc! {r"
        [tool.uv]
        preview = true
    "})?;
    uv_config.write_str(r#"preview-features = ["pylock"]"#)?;

    // The warning should name the ignored `preview` setting.
    // Compare against the baseline.
    let preview_masked = diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            Pylock,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Found both a `uv.toml` file and a `[tool.uv]` section in an adjacent `pyproject.toml`. The following fields from `[tool.uv]` will be ignored in favor of the `uv.toml` file:
    +- preview
    ...
    "
    );

    pyproject.write_str(indoc::indoc! {r#"
        [tool.uv]
        preview-features = ["unknown-preview-feature"]
    "#})?;
    uv_config.write_str("preview = false")?;

    // The warning should name the ignored `preview-features` setting without warning about its
    // unknown feature name.
    // Compare against the inverse spelling combination.
    diff_uv_snapshot!(
        context.filters(),
        &preview_masked,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [
    -            Pylock,
    -        ],
    +        flags: [],
         },
         python_preference: Managed,
         python_arch: None,
    ...

     ----- stderr -----
     warning: Found both a `uv.toml` file and a `[tool.uv]` section in an adjacent `pyproject.toml`. The following fields from `[tool.uv]` will be ignored in favor of the `uv.toml` file:
    -- preview
    +- preview-features
    ...
    "
    );

    Ok(())
}

/// Tests that errors when parsing `conflicts` are reported.
#[test]
fn invalid_conflicts() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let pyproject = context.temp_dir.child("pyproject.toml");

    // Write in `pyproject.toml` schema and test the singleton case.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"
        requires-python = ">=3.12"

        [tool.uv]
        conflicts = [
            [{extra = "dev"}],
        ]
    "#})?;

    // The file should be rejected for violating the schema.
    uv_snapshot!(context.filters(), add_shared_args(context.lock()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 7, column 13
               |
             7 | conflicts = [
               |             ^
             Each set of conflicts must have at least two entries, but found only one
    "
    );

    // Now test the empty case.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"
        requires-python = ">=3.12"

        [tool.uv]
        conflicts = [[]]
    "#})?;

    // The file should be rejected for violating the schema.
    uv_snapshot!(context.filters(), add_shared_args(context.lock()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 7, column 13
               |
             7 | conflicts = [[]]
               |             ^^^^
             Each set of conflicts must have at least two entries, but found none
    "
    );

    // Now test the duplicate case.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"
        requires-python = ">=3.12"

        [tool.uv]
        conflicts = [
            [{extra = "dev"}, {extra = "dev"}],
        ]
    "#})?;

    // The file should be rejected for violating the schema.
    uv_snapshot!(context.filters(), add_shared_args(context.lock()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: pyproject.toml
      cause: TOML parse error at line 7, column 13
               |
             7 | conflicts = [
               |             ^
             Each set of conflicts must have at least two entries, but found only one
    "
    );

    // Now test entries that duplicate after applying the default package.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"
        requires-python = ">=3.12"

        [tool.uv]
        conflicts = [
            [{extra = "dev"}, {package = "example", extra = "dev"}],
        ]
    "#})?;

    // The file should be rejected for violating the schema.
    uv_snapshot!(context.filters(), add_shared_args(context.lock()), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Each set of conflicts must have at least two entries, but found only one
    "
    );

    Ok(())
}

/// Tests that valid `conflicts` are parsed okay.
#[test]
fn valid_conflicts() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let xdg = assert_fs::TempDir::new().expect("Failed to create temp dir");
    let pyproject = context.temp_dir.child("pyproject.toml");

    // Write in `pyproject.toml` schema.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"
        requires-python = ">=3.12"

        [tool.uv]
        conflicts = [
            [{extra = "x1"}, {extra = "x2"}],
        ]
    "#})?;
    uv_snapshot!(context.filters(), add_shared_args(context.lock())
        .env(EnvVars::XDG_CONFIG_HOME, xdg.path()), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    "
    );

    Ok(())
}

/// Unknown settings must not discard other settings from the same project.
#[test]
fn unknown_pyproject_setting() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc::indoc! {r#"
            [tool.ruff]
            line-length = 100

            [tool.uv]
            unknown = "field"
            "unknown.field" = true
            cache-dir = "configured-cache"
            package = false
        "#})?;

    // The usual test command passes `--cache-dir`, which takes precedence over the file.
    uv_snapshot!(context.filters(), context.external_command(get_bin!())
        .args(["cache", "dir"]), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    configured-cache

    ----- stderr -----
    warning: Ignoring unknown setting `tool.uv.unknown` in `pyproject.toml`
    warning: Ignoring unknown setting `tool.uv."unknown.field"` in `pyproject.toml`
    "#);

    Ok(())
}

/// Distinguish a literal dotted key from the supported nested key of the same spelling.
#[test]
fn unknown_uv_toml_settings() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    context
        .temp_dir
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
            cache-dir = "configured-cache"
            "pip.index-url" = "https://example.com/simple"

            [audit]
            unknown = true

            [future]
            nested = { enabled = true }

            [pip]
            index-url = "https://example.org/simple"
            unknown = true
            "unknown\"\\.field\u202E" = true
        "#})?;

    // The standard filters rewrite backslashes as path separators.
    let filters: &[(&str, &str)] = &[];
    uv_snapshot!(filters, context.external_command(get_bin!())
        .args(["cache", "dir"]), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    configured-cache

    ----- stderr -----
    warning: Ignoring unknown setting `"pip.index-url"` in `uv.toml`
    warning: Ignoring unknown setting `audit.unknown` in `uv.toml`
    warning: Ignoring unknown setting `future` in `uv.toml`
    warning: Ignoring unknown setting `pip.unknown` in `uv.toml`
    warning: Ignoring unknown setting `pip."unknown\"\\.field\u202E"` in `uv.toml`
    "#);

    Ok(())
}

/// Read from a `--config-file` command line argument.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_config_file() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    // Write a `uv.toml` to a temporary location. (Use the cache directory for convenience, since
    // it's already obfuscated in the fixtures.)
    let config_dir = &context.cache_dir;
    let config = config_dir.child("uv.toml");
    config.write_str("")?;

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("--config-file")
            .arg(config.path())
            .arg("requirements.in")
    );

    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("--config-file")
        .arg(config.path())
        .arg("requirements.in"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Pypi(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: None,
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
             no_annotate: false,
             no_header: false,
             custom_compile_command: None,
    -        generate_hashes: false,
    +        generate_hashes: true,
             config_setting: ConfigSettings(
                 {},
             ),
    ...
    "#
    );

    // Write in `pyproject.toml` schema.
    config.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv.pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
    "#})?;

    // The file should be rejected for violating the schema.
    uv_snapshot!(context.filters(), add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("--config-file")
        .arg(config.path())
        .arg("requirements.in"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse `[CACHE_DIR]/uv.toml`. The `project` field is not allowed in a `uv.toml` file. `project` is only applicable in the context of a project, and should be placed in a `pyproject.toml` file instead.
    "
    );

    // Write an _actual_ `pyproject.toml`.
    let config = config_dir.child("pyproject.toml");
    config.write_str(indoc::indoc! {r#"
        [project]
        name = "example"
        version = "0.0.0"

        [tool.uv.pip]
        resolution = "lowest-direct"
        generate-hashes = true
        index-url = "https://pypi.org/simple"
        """#
    })?;

    // The file should be rejected for violating the schema, with a custom warning.
    uv_snapshot!(context.filters(), add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("--config-file")
        .arg(config.path())
        .arg("requirements.in"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    warning: The `--config-file` argument expects to receive a `uv.toml` file, not a `pyproject.toml`. If you're trying to run a command from another project, use the `--project` argument instead.
    error: Failed to parse: [CACHE_DIR]/pyproject.toml
      cause: TOML parse error at line 9, column 3
               |
             9 | ""
               |   ^
             key with no value, expected `=`
    "#
    );

    Ok(())
}

/// Ignore empty `pyproject.toml` files when discovering configuration.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_skip_empty() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let child = context.temp_dir.child("child");
    fs_err::create_dir(&child)?;

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .current_dir(&child)
    );

    // Set `lowest-direct` in a `uv.toml`.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [pip]
        resolution = "lowest-direct"
    "#})?;

    // Create an empty in a `pyproject.toml`.
    let pyproject = child.child("pyproject.toml");
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "child"
        dependencies = [
          "httpx",
        ]
    "#})?;

    // Resolution in `child` should use lowest-direct, skipping the `pyproject.toml`, which lacks a
    // `tool.uv`.
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .current_dir(&child), @"
    ...
             allow_empty_requirements: false,
             strict: false,
             dependency_mode: Transitive,
    -        resolution: Highest,
    +        resolution: LowestDirect,
             prerelease: Prerelease {
                 global: IfNecessary,
                 package: PrereleasePackage(
    ...
    "
    );

    // Adding a `tool.uv` section should cause us to ignore the `uv.toml`.
    pyproject.write_str(indoc::indoc! {r#"
        [project]
        name = "child"
        dependencies = [
          "httpx",
        ]

        [tool.uv]
    "#})?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .current_dir(&child), @"");

    Ok(())
}

/// Deserialize an insecure host.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn allow_insecure_host() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        allow-insecure-host = ["google.com", { host = "example.com" }]
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
             http_proxy: None,
             https_proxy: None,
             no_proxy: None,
    -        allow_insecure_host: [],
    +        allow_insecure_host: [
    +            Host {
    +                scheme: None,
    +                host: "google.com",
    +                port: None,
    +            },
    +            Host {
    +                scheme: None,
    +                host: "example.com",
    +                port: None,
    +            },
    +        ],
             read_timeout: [TIME],
             connect_timeout: [TIME],
             retries: 3,
    ...
    "#
    );

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn allow_insecure_host_invalid_fields() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let config = context.temp_dir.child("uv.toml");

    config.write_str(r#"allow-insecure-host = [{ scheme = "https" }]"#)?;
    uv_snapshot!(context.filters(),
        add_shared_args(context.version()).arg("--show-settings"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 1, column 24
               |
             1 | allow-insecure-host = [{ scheme = "https" }]
               |                        ^^^^^^^^^^^^^^^^^^^^
             missing field `host`
    "#);

    config.write_str(r#"allow-insecure-host = [{ host = "example.com", port = "bad" }]"#)?;
    uv_snapshot!(context.filters(),
        add_shared_args(context.version()).arg("--show-settings"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 1, column 55
               |
             1 | allow-insecure-host = [{ host = "example.com", port = "bad" }]
               |                                                       ^^^^^
             invalid type: string "bad", expected u16
    "#);

    Ok(())
}

/// Resolve relative CLI indexes and find-links against the directory selected by `--directory`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn resolve_relative_indexes_with_directory() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("project").create_dir_all()?;

    // Add a configured index to ensure `--directory` does not rebase it.
    let config_directory = context.temp_dir.child("configuration");
    config_directory.create_dir_all()?;
    let config_file = config_directory.child("uv.toml");
    config_file.write_str(indoc::indoc! {r#"
        [[index]]
        name = "configured"
        url = "./configured-index"
    "#})?;

    let absolute_index = context.temp_dir.child("absolute-index");
    let absolute_find_links = context.temp_dir.child("absolute-find-links");
    let file_url =
        SafeUrl::from_directory_path(context.temp_dir.child("file-index").path()).unwrap();

    let show_settings = || {
        let mut command = add_shared_args(context.pip_install());
        command
            .arg("tqdm")
            .arg("--offline")
            .arg("--config-file")
            .arg(config_file.path())
            .arg("--show-settings")
            .arg("--index=index")
            .arg("--index=local=./named-index")
            .arg("--default-index=./default-index")
            .arg("--index-url=./legacy-index")
            .arg("--extra-index-url=./extra-index")
            .arg("--find-links=./find-links")
            .arg("--find-links")
            .arg(absolute_find_links.path())
            .arg("--index=https://test.pypi.org/simple")
            .arg("--index")
            .arg(absolute_index.path())
            .arg("--index")
            .arg(file_url.as_str());
        command
    };

    // Capture CLI index paths before changing directories.
    let original_directory = capture_uv_snapshot!(context.filters(), show_settings());

    // Only relative CLI indexes and find-links should move into `project`.
    diff_uv_snapshot!(context.filters(), &original_directory, show_settings()
        .arg("--directory")
        .arg("project"), @r#"
    ...
                                     password: None,
                                     host: None,
                                     port: None,
    -                                path: "[TEMP_DIR]/default-index",
    +                                path: "[TEMP_DIR]/project/default-index",
                                     query: None,
                                     fragment: None,
                                 },
    ...
                                     password: None,
                                     host: None,
                                     port: None,
    -                                path: "[TEMP_DIR]/index",
    +                                path: "[TEMP_DIR]/project/index",
                                     query: None,
                                     fragment: None,
                                 },
    ...
                                     password: None,
                                     host: None,
                                     port: None,
    -                                path: "[TEMP_DIR]/named-index",
    +                                path: "[TEMP_DIR]/project/named-index",
                                     query: None,
                                     fragment: None,
                                 },
    ...
                                     password: None,
                                     host: None,
                                     port: None,
    -                                path: "[TEMP_DIR]/extra-index",
    +                                path: "[TEMP_DIR]/project/extra-index",
                                     query: None,
                                     fragment: None,
                                 },
    ...
                                     password: None,
                                     host: None,
                                     port: None,
    -                                path: "[TEMP_DIR]/legacy-index",
    +                                path: "[TEMP_DIR]/project/legacy-index",
                                     query: None,
                                     fragment: None,
                                 },
    ...
                                     password: None,
                                     host: None,
                                     port: None,
    -                                path: "[TEMP_DIR]/find-links",
    +                                path: "[TEMP_DIR]/project/find-links",
                                     query: None,
                                     fragment: None,
                                 },
    ...
    "#);

    let show_project_settings = || {
        let mut command = add_shared_args(context.add());
        command
            .arg("tqdm")
            .arg("--offline")
            .arg("--config-file")
            .arg(config_file.path())
            .arg("--show-settings")
            .arg("--index=local=./project-index");
        command
    };

    let original_directory = capture_uv_snapshot!(context.filters(), show_project_settings());

    // Project commands rebase indexes through a separate settings path.
    diff_uv_snapshot!(context.filters(), &original_directory, show_project_settings()
        .arg("--directory")
        .arg("project"), @r#"
    ...
                             password: None,
                             host: None,
                             port: None,
    -                        path: "[TEMP_DIR]/project-index",
    +                        path: "[TEMP_DIR]/project/project-index",
                             query: None,
                             fragment: None,
                         },
    ...
                                         password: None,
                                         host: None,
                                         port: None,
    -                                    path: "[TEMP_DIR]/project-index",
    +                                    path: "[TEMP_DIR]/project/project-index",
                                         query: None,
                                         fragment: None,
                                     },
    ...
    "#);

    Ok(())
}

/// Prioritize indexes defined across multiple configuration sources.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn index_priority() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [[index]]
        url = "https://file.pypi.org/simple"
    "#})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    let index_url = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--show-settings")
        .arg("--index-url")
        .arg("https://cli.pypi.org/simple"), @r#"
    ...
         ),
         settings: PipSettings {
             index_options: IndexLocations {
    -            indexes: [],
    +            indexes: [
    +                Index {
    +                    name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "cli.pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://cli.pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: true,
    +                    origin: Some(
    +                        Cli,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +                Index {
    +                    name: None,
    +                    url: Url(
    +                        VerbatimUrl {
    +                            url: SafeUrl {
    +                                scheme: "https",
    +                                cannot_be_a_base: false,
    +                                username: "",
    +                                password: None,
    +                                host: Some(
    +                                    Domain(
    +                                        "file.pypi.org",
    +                                    ),
    +                                ),
    +                                port: None,
    +                                path: "/simple",
    +                                query: None,
    +                                fragment: None,
    +                            },
    +                            given: Some(
    +                                "https://file.pypi.org/simple",
    +                            ),
    +                            expanded: false,
    +                            force_relative: false,
    +                        },
    +                    ),
    +                    artifact_base_url: None,
    +                    explicit: false,
    +                    default: false,
    +                    origin: Some(
    +                        Project,
    +                    ),
    +                    format: Simple,
    +                    publish_url: None,
    +                    authenticate: Auto,
    +                    ignore_error_codes: None,
    +                    cache_control: None,
    +                    hash_algorithm: None,
    +                    exclude_newer: None,
    +                    exclude_newer_package: {},
    +                },
    +            ],
                 flat_index: [],
                 no_index: false,
             },
    ...
    "#
    );

    // Compare against output of the same command with `--index-url` instead of `--default-index`.
    diff_uv_snapshot!(context.filters(), &index_url, add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--show-settings")
        .arg("--default-index")
        .arg("https://cli.pypi.org/simple"), @""
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        index-url = "https://file.pypi.org/simple"
    "#})?;

    // Prefer the `--default-index` from the CLI, and treat it as the default.
    // Compare against output with `[[index]]` in the config and `--index-url` on the CLI.
    let default_index = diff_uv_snapshot!(context.filters(), &index_url, add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--show-settings")
        .arg("--default-index")
        .arg("https://cli.pypi.org/simple"), @"
    ...
                         ),
                         artifact_base_url: None,
                         explicit: false,
    -                    default: false,
    +                    default: true,
                         origin: Some(
                             Project,
                         ),
    ...
    "
    );

    // Prefer the `--index` from the CLI, but treat the index from the file as the default.
    // Compare against output of the same command with `--default-index` instead of `--index`.
    diff_uv_snapshot!(context.filters(), &default_index, add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--show-settings")
        .arg("--index")
        .arg("https://cli.pypi.org/simple"), @"
    ...
                         ),
                         artifact_base_url: None,
                         explicit: false,
    -                    default: true,
    +                    default: false,
                         origin: Some(
                             Cli,
                         ),
    ...
    "
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        [[index]]
        url = "https://file.pypi.org/simple"
        default = true
    "#})?;

    // Prefer the `--index-url` from the CLI, and treat it as the default.
    // Compare against output with legacy `index-url` in the config and `--default-index` on the CLI.
    let index_url = diff_uv_snapshot!(context.filters(), &default_index, add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--show-settings")
        .arg("--index-url")
        .arg("https://cli.pypi.org/simple"), @""
    );

    // Prefer the `--extra-index-url` from the CLI, but not as the default.
    // Compare against output of the same command with `--index-url` instead of `--extra-index-url`.
    diff_uv_snapshot!(context.filters(), &index_url, add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--show-settings")
        .arg("--extra-index-url")
        .arg("https://cli.pypi.org/simple"), @"
    ...
                         ),
                         artifact_base_url: None,
                         explicit: false,
    -                    default: true,
    +                    default: false,
                         origin: Some(
                             Cli,
                         ),
    ...
    "
    );

    Ok(())
}

// Combining `explicit` and `default` lets the CLI role override both settings.
const EXPLICIT_DEFAULT_INDEX_CONFIG: &str = indoc::indoc! {r#"
    [[index]]
    name = "internal"
    url = "https://example.invalid/simple"
    explicit = true
    default = true
"#};

/// Selecting a name must match spelling out its URL with the same CLI role.
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
#[test_case(TestContext::pip_compile, &["requirements.in"], "--index"; "pip_compile_index")]
#[test_case(TestContext::pip_compile, &["requirements.in"], "--default-index"; "pip_compile_default_index")]
#[test_case(TestContext::lock, &[], "--index"; "lock_index")]
#[test_case(TestContext::lock, &[], "--default-index"; "lock_default_index")]
#[test_case(TestContext::sync, &[], "--index"; "sync_index")]
#[test_case(TestContext::sync, &[], "--default-index"; "sync_default_index")]
#[test_case(TestContext::upgrade, &[], "--index"; "upgrade_index")]
#[test_case(TestContext::upgrade, &[], "--default-index"; "upgrade_default_index")]
#[test_case(TestContext::venv, &[], "--index"; "venv_index")]
#[test_case(TestContext::venv, &[], "--default-index"; "venv_default_index")]
#[test_case(TestContext::pip_list, &[], "--index"; "pip_list_index")]
#[test_case(TestContext::pip_list, &[], "--default-index"; "pip_list_default_index")]
fn index_by_name(
    new_command: fn(&TestContext) -> Command,
    command_args: &[&str],
    argument: &str,
) -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("uv.toml")
        .write_str(EXPLICIT_DEFAULT_INDEX_CONFIG)?;

    let show_settings = || {
        let mut command = add_shared_args(new_command(&context));
        command
            .args(command_args)
            .arg("--show-settings")
            .arg("--preview-features")
            .arg("index-by-name");
        command
    };

    let named = capture_uv_snapshot!(
        context.filters(),
        show_settings().arg(argument).arg("internal")
    );
    let explicit = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg(argument)
            .arg("internal=https://example.invalid/simple")
    );
    assert_eq!(named, explicit);

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn index_by_name_preview() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("uv.toml")
        .write_str(EXPLICIT_DEFAULT_INDEX_CONFIG)?;

    let show_settings = || {
        let mut command = add_shared_args(context.pip_compile());
        command.arg("requirements.in").arg("--show-settings");
        command
    };

    let explicit = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg("--index")
            .arg("internal=https://example.invalid/simple")
    );

    // Without preview, configured names resolve identically but produce a preview warning.
    diff_uv_snapshot!(context.filters(), &explicit, show_settings()
        .arg("--index")
        .arg("internal"), @"
    ...
             reinstall: None,
         },
     }
    +
    +----- stderr -----
    +warning: Referencing an index by name is experimental and may change without warning. Pass `--preview-features index-by-name` to disable this warning.
    ...
    ");

    // With preview, an unknown name is reported as an index rather than a missing path.
    uv_snapshot!(context.filters(), add_shared_args(context.pip_compile())
        .arg("requirements.in")
        .arg("--index")
        .arg("missing")
        .arg("--preview-features")
        .arg("index-by-name"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Could not find an index named `missing`
    ");

    Ok(())
}

/// Preview determines whether a named index or matching directory takes precedence.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn index_by_name_with_matching_path() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    context
        .temp_dir
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
        [[index]]
        name = "internal"
        url = "https://example.invalid/simple"
    "#})?;

    let show_settings = || {
        let mut command = add_shared_args(context.pip_compile());
        command.arg("requirements.in").arg("--show-settings");
        command
    };
    context.temp_dir.child("internal").create_dir_all()?;

    let path = capture_uv_snapshot!(
        context.filters(),
        show_settings().arg("--index").arg("./internal")
    );

    // Without preview, an existing path takes precedence and produces a disambiguation warning.
    diff_uv_snapshot!(context.filters(), &path, show_settings()
        .arg("--index")
        .arg("internal"), @"
    ...
                                     fragment: None,
                                 },
                                 given: Some(
    -                                \"./internal\",
    +                                \"internal\",
                                 ),
                                 expanded: false,
                                 force_relative: false,
    ...
             reinstall: None,
         },
     }
    +
    +----- stderr -----
    +warning: Relative paths passed to `--index` or `--default-index` should be disambiguated from index names (use `./internal`). Support for ambiguous values will be removed in the future
    ...
    ");

    let named = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg("--index")
            .arg("internal")
            .arg("--preview-features")
            .arg("index-by-name")
    );
    let explicit = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg("--index")
            .arg("internal=https://example.invalid/simple")
            .arg("--preview-features")
            .arg("index-by-name")
    );

    // With preview, the configured name takes precedence over the existing path.
    assert_eq!(named, explicit);

    Ok(())
}

/// User-configured named indexes retain settings that cannot be expressed on the CLI.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn index_by_name_from_user_configuration() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let user_configuration = context.user_config_dir.child("uv");
    user_configuration.create_dir_all()?;
    user_configuration
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
        [[index]]
        name = "internal"
        url = "https://example.invalid/simple"
        authenticate = "always"
    "#})?;

    let show_settings = || {
        let mut command = add_shared_args(context.pip_compile());
        command.arg("requirements.in").arg("--show-settings");
        command
    };

    let index = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg("--index")
            .arg("internal=https://example.invalid/simple")
            .arg("--preview-features")
            .arg("index-by-name")
    );

    // User-configured names must preserve index settings that the CLI cannot express.
    diff_uv_snapshot!(context.filters(), &index, show_settings()
        .arg("--index")
        .arg("internal")
        .arg("--preview-features")
        .arg("index-by-name"), @"
    ...
                         ),
                         format: Simple,
                         publish_url: None,
    -                    authenticate: Auto,
    +                    authenticate: Always,
                         ignore_error_codes: None,
                         cache_control: None,
                         hash_algorithm: None,
    ...
    ");

    Ok(())
}

/// Tool commands resolve configured indexes by name.
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
#[test_case(TestContext::tool_run, "--index"; "tool_run_index")]
#[test_case(TestContext::tool_run, "--default-index"; "tool_run_default_index")]
#[test_case(TestContext::tool_install, "--index"; "tool_install_index")]
#[test_case(TestContext::tool_install, "--default-index"; "tool_install_default_index")]
#[test_case(TestContext::tool_upgrade, "--index"; "tool_upgrade_index")]
#[test_case(TestContext::tool_upgrade, "--default-index"; "tool_upgrade_default_index")]
fn tool_index_by_name(
    new_command: fn(&TestContext) -> Command,
    argument: &str,
) -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let configuration = context.temp_dir.child("uv.toml");
    configuration.write_str(EXPLICIT_DEFAULT_INDEX_CONFIG)?;

    let show_settings = || {
        let mut command = add_shared_args(new_command(&context));
        command
            .arg("--show-settings")
            .arg("--config-file")
            .arg(configuration.path())
            .arg("--preview-features")
            .arg("index-by-name");
        command
    };

    let named = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg(argument)
            .arg("internal")
            .arg("iniconfig")
    );
    let explicit = capture_uv_snapshot!(
        context.filters(),
        show_settings()
            .arg(argument)
            .arg("internal=https://example.invalid/simple")
            .arg("iniconfig")
    );
    assert_eq!(named, explicit);

    Ok(())
}

/// Named relative indexes remain relative to their configuration under `--directory`.
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
#[test_case("--index"; "index")]
#[test_case("--default-index"; "default_index")]
fn index_by_name_with_directory(argument: &str) -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12").with_filter((
        r#"given: Some\(\s+"file://[^"]+/configuration/configured-index",\s+\)"#,
        "given: None",
    ));
    let configuration_directory = context.temp_dir.child("configuration");
    configuration_directory.create_dir_all()?;
    let configuration_file = configuration_directory.child("uv.toml");
    configuration_file.write_str(indoc::indoc! {r#"
        [[index]]
        name = "internal"
        url = "./configured-index"
    "#})?;

    let project_directory = context.temp_dir.child("project");
    project_directory.create_dir_all()?;

    let show_settings = || {
        let mut command = add_shared_args(context.pip_compile());
        command
            .arg("requirements.in")
            .arg("--show-settings")
            .arg("--config-file")
            .arg(configuration_file.path())
            .arg("--directory")
            .arg("project")
            .arg("--preview-features")
            .arg("index-by-name");
        command
    };

    let configured_index = configuration_directory.child("configured-index");
    let configured_index = SafeUrl::from_file_path(configured_index.path()).map_err(|()| {
        anyhow::anyhow!("Failed to convert the configured index path to a file URL")
    })?;
    let configured_index = format!("internal={configured_index}");

    let named = capture_uv_snapshot!(
        context.filters(),
        show_settings().arg(argument).arg("internal")
    );
    let explicit = capture_uv_snapshot!(
        context.filters(),
        show_settings().arg(argument).arg(&configured_index)
    );

    // Resolving the configured name must preserve its original configuration directory.
    assert_eq!(named, explicit);

    Ok(())
}

/// Verify hashes by default.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn verify_hashes() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_install())
            .arg("--show-settings")
            .arg("-r")
            .arg("requirements.in")
    );

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    let default = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_install())
        .arg("-r")
        .arg("requirements.in")
        .arg("--show-settings"), @"");

    // Compare against output of the same command without `--no-verify-hashes`.
    diff_uv_snapshot!(context.filters(), &default, add_shared_args(context.pip_install())
            .arg("-r")
            .arg("requirements.in")
            .arg("--no-verify-hashes")
            .arg("--show-settings"), @"
    ...
             link_mode: Clone,
             compile_bytecode: false,
             sources: None,
    -        hash_checking: Some(
    -            Verify,
    -        ),
    +        hash_checking: None,
             upgrade: Upgrade {
                 strategy: None,
                 constraints: {},
    ...
    "
    );

    // Compare against output of the same command without `--require-hashes`.
    diff_uv_snapshot!(context.filters(), &default, add_shared_args(context.pip_install())
            .arg("-r")
            .arg("requirements.in")
            .arg("--require-hashes")
            .arg("--show-settings"), @"
    ...
             compile_bytecode: false,
             sources: None,
             hash_checking: Some(
    -            Verify,
    +            Require,
             ),
             upgrade: Upgrade {
                 strategy: None,
    ...
    "
    );

    // Compare against output of the same command without `--no-require-hashes`.
    diff_uv_snapshot!(context.filters(), &default, add_shared_args(context.pip_install())
            .arg("-r")
            .arg("requirements.in")
            .arg("--no-require-hashes")
            .arg("--show-settings"), @""
    );

    // Compare against output of the same command without `UV_NO_VERIFY_HASHES=1`.
    diff_uv_snapshot!(context.filters(), &default, add_shared_args(context.pip_install())
            .arg("-r")
            .arg("requirements.in")
            .env(EnvVars::UV_NO_VERIFY_HASHES, "1")
            .arg("--show-settings"), @"
    ...
             link_mode: Clone,
             compile_bytecode: false,
             sources: None,
    -        hash_checking: Some(
    -            Verify,
    -        ),
    +        hash_checking: None,
             upgrade: Upgrade {
                 strategy: None,
                 constraints: {},
    ...
    "
    );

    // Compare against output without `--verify-hashes` and `--no-require-hashes`.
    diff_uv_snapshot!(
        context.filters(),
        &default,
        add_shared_args(context.pip_install())
            .arg("-r")
            .arg("requirements.in")
            .arg("--verify-hashes")
            .arg("--no-require-hashes")
            .arg("--show-settings"),
        @""
    );

    // Explicitly configuring the default must also retain verification.
    context.temp_dir.child("uv.toml").write_str(
        r"
        [pip]
        require-hashes = false
        ",
    )?;
    diff_uv_snapshot!(context.filters(), &default, add_shared_args(context.pip_install())
        .arg("-r")
        .arg("requirements.in")
        .arg("--show-settings"), @"");

    Ok(())
}

/// Test preview feature flagging.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn preview_features() {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    let preview = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.version()).arg("--show-settings").arg("--preview"), @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            PythonInstallDefault,
    +            JsonOutput,
    +            Pylock,
    +            AddBounds,
    +            PackageConflicts,
    +            ExtraBuildDependencies,
    +            DetectModuleConflicts,
    +            FormatCommand,
    +            NativeAuth,
    +            S3Endpoint,
    +            CacheSize,
    +            CachePhysicalSpace,
    +            InitProjectFlag,
    +            WorkspaceMetadata,
    +            WorkspaceDir,
    +            WorkspaceList,
    +            SbomExport,
    +            AuthHelper,
    +            TargetWorkspaceDiscovery,
    +            MetadataJson,
    +            GcsEndpoint,
    +            AdjustUlimit,
    +            SpecialCondaEnvNames,
    +            RelocatableEnvsDefault,
    +            PublishRequireNormalized,
    +            AuditCommand,
    +            ProjectDirectoryMustExist,
    +            IndexExcludeNewer,
    +            AzureEndpoint,
    +            TomlBackwardsCompatibility,
    +            MalwareCheck,
    +            VenvSafeClear,
    +            CheckCommand,
    +            PackagedInit,
    +            CentralizedProjectEnvs,
    +            ToolInstallLocks,
    +            WorkspaceListScripts,
    +            IndexHashAlgorithm,
    +            LockfileFormatCheck,
    +            LockfileNormalization,
    +            LockWithoutMetadata,
    +            RejectDynamicVersionExact,
    +            IndexByName,
    +            ArtifactHashFiltering,
    +            MissingExcludeNewerPackageLock,
    +            ResolutionInputs,
    +            BatchExport,
    +            FrozenLockfile,
    +            MinimumLibcVersion,
    +            BuildDependencyCheck,
    +            BuildLazyImports,
    +            BuildDependencyHashes,
    +            WheelVariants,
    +            Http2KeepAlive,
    +            ProxyIndex,
    +            PypiAttestations,
    +            LocalDateExcludeNewer,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.version()).arg("--show-settings").arg("--preview").arg("--no-preview"),
        @""
    );

    // Compare against output of `--preview` alone.
    diff_uv_snapshot!(context.filters(), &preview, add_shared_args(context.version()).arg("--show-settings").arg("--preview").arg("--preview-features").arg("python-install-default"), @""
    );

    let preview_features = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.version()).arg("--show-settings").arg("--preview-features").arg("python-install-default,json-output"), @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            PythonInstallDefault,
    +            JsonOutput,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    let canonical_command_features = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version())
            .arg("--show-settings")
            .arg("--preview-features")
            .arg("format-command,audit-command,check-command")
    );

    // Preview feature aliases select the same settings as their canonical names.
    diff_uv_snapshot!(
        context.filters(),
        &canonical_command_features,
        add_shared_args(context.version())
            .arg("--show-settings")
            .arg("--preview-features")
            .arg("format,audit,check"),
        @""
    );

    diff_uv_snapshot!(
        context.filters(),
        &preview_features,
        add_shared_args(context.version())
            .arg("--show-settings")
            .arg("--preview-features")
            .arg("python-install-default,unknown-preview-feature,json-output"),
        @"
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Unknown preview feature: `unknown-preview-feature`
    ...
    "
    );

    diff_uv_snapshot!(
        context.filters(),
        &preview_features,
        add_shared_args(context.version())
            .arg("--show-settings")
            .env(
                EnvVars::UV_PREVIEW_FEATURES,
                "python-install-default,unknown-preview-feature,json-output",
            ),
        @"
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Unknown preview feature: `unknown-preview-feature`
    ...
    "
    );

    // Compare against output with both features passed to one `--preview-features` option.
    diff_uv_snapshot!(context.filters(), &preview_features, add_shared_args(context.version()).arg("--show-settings").arg("--preview-features").arg("python-install-default").arg("--preview-feature").arg("json-output"), @""
    );

    diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.version()).arg("--show-settings")
        .arg("--preview-features").arg("python-install-default").arg("--preview-feature").arg("json-output")
        .arg("--no-preview"),
        @""
    );

    uv_snapshot!(
        context.filters(),
        add_shared_args(context.version())
            .arg("--show-settings")
            .arg("--preview-features")
            .arg("python-install-default,,json-output"),
        @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value '' for '--preview-features <PREVIEW_FEATURES>': preview feature name cannot be empty

    For more information, try '--help'.
    "
    );

    uv_snapshot!(
        context.filters(),
        add_shared_args(context.version())
            .arg("--show-settings")
            .env(
                EnvVars::UV_PREVIEW_FEATURES,
                "python-install-default,,json-output",
            ),
        @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid value '' for '--preview-features <PREVIEW_FEATURES>': preview feature name cannot be empty

    For more information, try '--help'.
    "
    );
}

/// Test preview precedence across configuration, environment, and CLI settings.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn preview_precedence() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let show_settings = || {
        let mut cmd = context.version();
        cmd.arg("--show-settings");
        add_shared_args(cmd)
    };

    let disabled = capture_uv_snapshot!(context.filters(), show_settings());

    let enabled = capture_uv_snapshot!(context.filters(), show_settings().arg("--preview"));

    let user_config_dir = context.user_config_dir.child("uv");
    user_config_dir.create_dir_all()?;
    let user_config = user_config_dir.child("uv.toml");
    user_config.write_str("preview = true")?;

    // `preview = true` in user `uv.toml` should be the same as passing `--preview`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings(),
        @""
    );

    let project_config = context.temp_dir.child("pyproject.toml");
    project_config.write_str(indoc::indoc! {r"
        [tool.uv]
        preview = false
    "})?;

    // `preview = false` in `pyproject.toml` should mask user `uv.toml`.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        show_settings(),
        @""
    );

    // `--preview-features` should mask `preview = false` in a config file.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        show_settings().arg("--preview-features").arg("pylock"),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            Pylock,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    user_config.write_str("preview = false")?;

    project_config.write_str(indoc::indoc! {r"
        [tool.uv]
        preview = true
    "})?;

    // `preview = true` in a config file should mask `--preview-features`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings().arg("--preview-features").arg("pylock"),
        @""
    );

    // `UV_PREVIEW=false` should fall through to configuration.
    // Compare against `--preview`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings().env(EnvVars::UV_PREVIEW, "0"),
        @""
    );

    project_config.write_str("")?;
    user_config.write_str("")?;

    // `UV_PREVIEW=true` should override any explicit CLI feature list.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings()
            .arg("--preview-features")
            .arg("pylock")
            .env(EnvVars::UV_PREVIEW, "1"),
        @""
    );

    // `--no-preview` should override `UV_PREVIEW=true`.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        show_settings()
            .arg("--no-preview")
            .env(EnvVars::UV_PREVIEW, "1"),
        @""
    );

    user_config.write_str("preview = true")?;
    project_config.write_str(indoc::indoc! {r#"
        [tool.uv]
        preview-features = ["format-command"]
    "#})?;

    // The project setting atomically overrides the differently-spelled user setting.
    // Compare against the disabled baseline.
    let project = diff_uv_snapshot!(
        context.filters(),
        &disabled,
        show_settings(),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            FormatCommand,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    user_config.write_str(r#"preview-features = ["unknown-preview-feature"]"#)?;

    // An unknown lower-priority setting is masked without warning.
    // Compare against the recognized project setting.
    diff_uv_snapshot!(
        context.filters(),
        &project,
        show_settings(),
        @""
    );

    user_config.write_str("preview = true")?;
    project_config.write_str(indoc::indoc! {r"
        [tool.uv]
        preview-features = false
    "})?;

    // An explicit disabled project setting atomically overrides the enabled user setting.
    // Compare against the disabled baseline.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        show_settings(),
        @""
    );

    project_config.write_str(indoc::indoc! {r#"
        [tool.uv]
        preview-features = ["format-command"]
    "#})?;

    // An explicit CLI feature list should override the project feature list.
    // Compare against the project feature list.
    let cli_features = diff_uv_snapshot!(
        context.filters(),
        &project,
        show_settings().arg("--preview-features").arg("pylock"),
        @"
    ...
         show_settings: true,
         preview: Preview {
             flags: [
    -            FormatCommand,
    +            Pylock,
             ],
         },
         python_preference: Managed,
    ...
    "
    );

    project_config.write_str(indoc::indoc! {r"
        [tool.uv]
        preview-features = false
    "})?;

    // An explicit CLI feature list should override the disabled project setting.
    // Compare against the explicit CLI feature list.
    diff_uv_snapshot!(
        context.filters(),
        &cli_features,
        show_settings().arg("--preview-features").arg("pylock"),
        @""
    );

    project_config.write_str(indoc::indoc! {r#"
        [tool.uv]
        preview-features = ["unknown-preview-feature"]
    "#})?;

    // An unknown-only project setting atomically overrides the enabled user setting.
    // Compare against the disabled baseline.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        show_settings(),
        @"
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Unknown preview feature: `unknown-preview-feature`
    ...
    "
    );

    // An explicit CLI setting masks the unknown project setting without warning.
    // Compare against the explicit CLI feature list.
    diff_uv_snapshot!(
        context.filters(),
        &cli_features,
        show_settings().arg("--preview-features").arg("pylock"),
        @""
    );

    // `--preview` masks the unknown project setting without warning.
    // Compare against `--preview`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings().arg("--preview"),
        @""
    );

    project_config.write_str(indoc::indoc! {r"
        [tool.uv]
        preview-features = true
    "})?;

    // Both enable-all spellings have the same precedence.
    // Compare against `--preview`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings().arg("--preview-features").arg("pylock"),
        @""
    );

    Ok(())
}

/// Test `preview` and `preview-features` parsing in `uv.toml`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn preview_features_uv_toml() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let config = context.temp_dir.child("uv.toml");

    let enabled = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version())
            .arg("--show-settings")
            .arg("--preview")
    );

    let disabled = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    config.write_str(r#"preview-features = ["format-command"]"#)?;

    // A feature list should enable only the named preview features.
    // Compare against the disabled baseline.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            FormatCommand,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    config.write_str("preview-features = true")?;

    // `preview-features = true` should enable all preview features.
    // Compare against `--preview`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        add_shared_args(context.version()).arg("--show-settings"),
        @""
    );

    config.write_str("preview-features = false")?;

    // `preview-features = false` should be equivalent to `preview = false`.
    // Compare against the disabled baseline.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        add_shared_args(context.version()).arg("--show-settings"),
        @""
    );

    config.write_str("preview-features = []")?;

    // An empty feature list should not enable any preview features.
    // Compare against the disabled baseline.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        add_shared_args(context.version()).arg("--show-settings"),
        @""
    );

    config.write_str(indoc::indoc! {r#"
        preview = true
        preview-features = ["format-command"]
    "#})?;

    // The two settings should be rejected when used together.
    uv_snapshot!(context.filters(), add_shared_args(context.version()).arg("--show-settings"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: cannot specify both `preview` and `preview-features`
    ");

    config.write_str(r#"preview-features = ["unknown-preview-feature"]"#)?;

    // Unknown names should warn without enabling any recognized preview features.
    // Compare against the disabled baseline.
    diff_uv_snapshot!(
        context.filters(),
        &disabled,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Unknown preview feature: `unknown-preview-feature`
    ...
    "
    );

    config.write_str(r#"preview-features = ["  "]"#)?;

    // Empty preview feature names should be rejected.
    uv_snapshot!(context.filters(), add_shared_args(context.version()).arg("--show-settings"), @r#"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 1, column 20
               |
             1 | preview-features = ["  "]
               |                    ^^^^^^
             preview feature name cannot be empty
    "#);

    config.write_str("preview-features = 123")?;

    // Invalid preview feature types should be rejected.
    uv_snapshot!(context.filters(), add_shared_args(context.version()).arg("--show-settings"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: TOML parse error at line 1, column 20
               |
             1 | preview-features = 123
               |                    ^^^
             invalid type: integer `123`, expected a boolean or a list of preview feature names
    ");

    Ok(())
}

/// Test preview setting discovery and diagnostics in `pyproject.toml`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn preview_features_pyproject_toml() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let pyproject = context.temp_dir.child("pyproject.toml");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    pyproject.write_str(indoc::indoc! {r#"
        [tool.uv]
        preview-features = ["format-command"]
    "#})?;

    // A feature list should enable only the named preview features.
    // Compare against the baseline.
    diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            FormatCommand,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    pyproject.write_str(indoc::indoc! {r#"
        [tool.uv]
        preview = true
        preview-features = ["format-command"]
    "#})?;

    // Conflicting preview settings should be ignored during settings discovery with a warning.
    // Compare against the baseline.
    diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Failed to parse `pyproject.toml` during settings discovery:
    +  TOML parse error at line 1, column 1
    +    |
    +  1 | [tool.uv]
    +    | ^^^^^^^^^
    +  cannot specify both `preview` and `preview-features`
    +
    ...
    "
    );

    pyproject.write_str(indoc::indoc! {r"
        [tool.uv]
        preview-features = 123
    "})?;

    // Invalid preview feature types should be ignored during settings discovery with a warning.
    // Compare against the baseline.
    diff_uv_snapshot!(
        context.filters(),
        &baseline,
        add_shared_args(context.version()).arg("--show-settings"),
        @"
    ...
             malware_check_url: None,
         },
     }
    +
    +----- stderr -----
    +warning: Failed to parse `pyproject.toml` during settings discovery:
    +  TOML parse error at line 2, column 20
    +    |
    +  2 | preview-features = 123
    +    |                    ^^^
    +  invalid type: integer `123`, expected a boolean or a list of preview feature names
    +
    ...
    "
    );

    Ok(())
}

/// Test PEP 723-specific preview parsing, precedence, and diagnostics.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn run_pep723_script_preview_features() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let show_settings = || {
        let mut cmd = context.run();
        cmd.arg("--show-settings").arg("main.py");
        cmd
    };

    let test_script = context.temp_dir.child("main.py");
    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        # ///

        print("hello")
       "#
    })?;

    let baseline = capture_uv_snapshot!(context.filters(), show_settings());

    let enabled = capture_uv_snapshot!(
        context.filters(),
        context
            .run()
            .arg("--show-settings")
            .arg("--preview")
            .arg("main.py")
    );

    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        #
        # [tool.uv]
        # preview-features = ["format-command"]
        # ///

        print("hello")
       "#
    })?;

    let preview_features = diff_uv_snapshot!(
        context.filters(),
        &baseline,
        show_settings(),
        @"
    ...
         },
         show_settings: true,
         preview: Preview {
    -        flags: [],
    +        flags: [
    +            FormatCommand,
    +        ],
         },
         python_preference: Managed,
         python_arch: None,
    ...
    "
    );

    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        #
        # [tool.uv]
        # preview-features = ["format-command", "unknown-preview-feature"]
        # ///

        print("hello")
       "#
    })?;

    // Unknown names should warn without changing the recognized feature set.
    // Compare against the recognized feature list to isolate the warning.
    diff_uv_snapshot!(
        context.filters(),
        &preview_features,
        show_settings(),
        @"
    ...
         },
         run_rlimit_nofile: None,
     }
    +
    +----- stderr -----
    +warning: Unknown preview feature: `unknown-preview-feature`
    ...
    "
    );

    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        #
        # [tool.uv]
        # preview = true
        # ///

        print("hello")
       "#
    })?;

    // The legacy `preview = true` setting should enable all preview features.
    // Compare against `--preview`.
    diff_uv_snapshot!(
        context.filters(),
        &enabled,
        show_settings(),
        @""
    );

    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        #
        # [tool.uv]
        # preview-features = [123]
        # ///

        print("hello")
       "#
    })?;

    // The diagnostic should reject a non-string preview feature name.
    uv_snapshot!(context.filters(), show_settings(), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: TOML parse error at line 4, column 1
             |
           4 | [tool.uv]
             | ^^^^^^^^^
           invalid type: integer `123`, expected a string
    ");

    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(indoc::indoc! {r"
            [tool.uv]
            preview = true
        "})?;
    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        #
        # [tool.uv]
        # preview-features = false
        # ///

        print("hello")
       "#
    })?;

    // The script setting should atomically override the project setting.
    assert_eq!(
        baseline,
        capture_uv_snapshot!(context.filters(), show_settings())
    );

    test_script.write_str(indoc::indoc! { r#"
        # /// script
        # requires-python = ">=3.11"
        # dependencies = []
        #
        # [tool.uv]
        # preview = true
        # preview-features = ["format-command"]
        # ///

        print("hello")
       "#
    })?;

    // The two settings should be rejected when used together.
    uv_snapshot!(context.filters(), show_settings(), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: TOML parse error at line 4, column 1
             |
           4 | [tool.uv]
             | ^^^^^^^^^
           cannot specify both `preview` and `preview-features`
    ");

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn offline_env_false_overrides_config() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str("offline = true\n")?;

    assert_eq!(
        baseline,
        capture_uv_snapshot!(
            context.filters(),
            add_shared_args(context.version())
                .arg("--show-settings")
                .env(EnvVars::UV_OFFLINE, "0")
        )
    );

    Ok(())
}

/// `uv lock` shares resolver settings with `uv sync` but never installs packages.
#[test]
fn lock_ignores_compile_bytecode() {
    let context = uv_test::test_context_with_versions!(&[]);
    context
        .lock()
        .arg("--show-settings")
        .env(EnvVars::UV_COMPILE_BYTECODE, "invalid")
        .assert()
        .success();
}

#[test]
fn system_certs_cli_overrides_env() {
    let context = uv_test::test_context_with_versions!(&[]);

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.command())
            .args(["cache", "dir", "--show-settings"])
            .env(EnvVars::UV_SYSTEM_CERTS, "0")
    );

    assert_eq!(
        baseline,
        capture_uv_snapshot!(
            context.filters(),
            add_shared_args(context.command())
                .args(["cache", "dir", "--show-settings"])
                .arg("--no-system-certs")
                .env(EnvVars::UV_SYSTEM_CERTS, "1")
        )
    );
}

#[test]
fn native_tls_flag_is_removed() {
    let context = uv_test::test_context_with_versions!(&[]);

    uv_snapshot!(context.filters(), context.external_command(get_bin!())
        .arg("--native-tls"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: unexpected argument '--native-tls' found

    Usage: uv [OPTIONS] <COMMAND>

    For more information, try '--help'.
    ");
}

#[test]
fn native_tls_env_is_ignored() {
    let context = uv_test::test_context_with_versions!(&[]);

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.command())
            .args(["cache", "dir", "--show-settings"])
            .env_remove(EnvVars::UV_SYSTEM_CERTS)
            .env_remove("UV_NATIVE_TLS")
    );

    assert_eq!(
        baseline,
        capture_uv_snapshot!(
            context.filters(),
            add_shared_args(context.command())
                .args(["cache", "dir", "--show-settings"])
                .env_remove(EnvVars::UV_SYSTEM_CERTS)
                .env("UV_NATIVE_TLS", "1")
        )
    );
}

#[test]
fn native_tls_config_is_unknown() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    context
        .temp_dir
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
            cache-dir = "configured-cache"
            native-tls = true
        "#})?;

    uv_snapshot!(context.filters(), context.external_command(get_bin!())
        .args(["cache", "dir"]), @r"
    exit_code: 0 (success)
    ----- stdout -----
    configured-cache

    ----- stderr -----
    warning: Ignoring unknown setting `native-tls` in `uv.toml`
    ");

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn system_certs_env_overrides_config() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.command())
            .args(["cache", "dir", "--show-settings"])
            .env_remove(EnvVars::UV_SYSTEM_CERTS)
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str("system-certs = true\n")?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .env_remove(EnvVars::UV_SYSTEM_CERTS), @"
    ...
             offline: Disabled,
             certificates: CertificateSettings {
                 custom: [CERTIFICATES],
    -            stores: Bundled,
    +            stores: System,
             },
             http_proxy: None,
             https_proxy: None,
    ...
    "
    );

    assert_eq!(
        baseline,
        capture_uv_snapshot!(
            context.filters(),
            add_shared_args(context.command())
                .args(["cache", "dir", "--show-settings"])
                .env(EnvVars::UV_SYSTEM_CERTS, "0")
        )
    );

    Ok(())
}

#[test]
fn tls_ca_store() {
    let context = uv_test::test_context_with_versions!(&[]);
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.command()).args(["cache", "dir", "--show-settings"])
    );

    let both = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .args(["--tls-ca-store", "system,bundled"]), @"
    ...
             offline: Disabled,
             certificates: CertificateSettings {
                 custom: [CERTIFICATES],
    -            stores: Bundled,
    +            stores: SystemAndBundled,
             },
             http_proxy: None,
             https_proxy: None,
    ...
    ");

    diff_uv_snapshot!(context.filters(), &both, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .env(EnvVars::UV_TLS_CA_STORE, "webpki,system")
        .env(EnvVars::UV_SYSTEM_CERTS, "1"), @"");

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .args(["--tls-ca-store", "mozilla"])
        .env(EnvVars::UV_TLS_CA_STORE, "system"), @"");
}

#[test]
fn tls_ca_store_config_precedence() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        tls-ca-store = ["system", "bundled"]
        system-certs = true
    "#})?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.version())
        .arg("--show-settings"), @"
    ...
             offline: Disabled,
             certificates: CertificateSettings {
                 custom: [CERTIFICATES],
    -            stores: Bundled,
    +            stores: SystemAndBundled,
             },
             http_proxy: None,
             https_proxy: None,
    ...
    ");

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.version())
        .arg("--show-settings")
        .env(EnvVars::UV_SYSTEM_CERTS, "0"), @"");

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.version())
        .arg("--show-settings")
        .args(["--tls-ca-store", "bundled"]), @"");

    Ok(())
}

/// A project selecting a single store must not inherit additional roots from the user.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn tls_ca_store_project_replaces_user_selection() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    let system = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).args(["--show-settings", "--system-certs"])
    );

    let user_config = context.user_config_dir.child("uv").child("uv.toml");
    user_config.write_str(r#"tls-ca-store = ["mozilla", "system"]"#)?;
    diff_uv_snapshot!(context.filters(), &system, add_shared_args(context.version())
        .arg("--show-settings"), @"
    ...
             offline: Disabled,
             certificates: CertificateSettings {
                 custom: [CERTIFICATES],
    -            stores: System,
    +            stores: SystemAndBundled,
             },
             http_proxy: None,
             https_proxy: None,
    ...
    ");

    let project_config = context.temp_dir.child("pyproject.toml");
    project_config.write_str(indoc::indoc! {r#"
        [tool.uv]
        tls-ca-store = "system"
    "#})?;
    diff_uv_snapshot!(context.filters(), &system, add_shared_args(context.version())
        .arg("--show-settings"), @"");

    project_config.write_str(indoc::indoc! {r"
        [tool.uv]
        system-certs = true
    "})?;
    diff_uv_snapshot!(context.filters(), &system, add_shared_args(context.version())
        .arg("--show-settings"), @"");

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn tls_ca_store_precedence_across_three_files() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    let bundled = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.version()).arg("--show-settings")
    );

    let project = context.temp_dir.child("uv.toml");
    let user = context.user_config_dir.child("uv").child("uv.toml");
    let system_dir = context.root.child("system");
    let system = system_dir.child("uv").child("uv.toml");
    project.write_str("system-certs = true")?;
    user.write_str(r#"tls-ca-store = "webpki""#)?;

    let project_selection = diff_uv_snapshot!(context.filters(), &bundled, add_shared_args(context.version())
        .arg("--show-settings"), @r#"
    ...
             offline: Disabled,
             certificates: CertificateSettings {
                 custom: [CERTIFICATES],
    -            stores: Bundled,
    +            stores: System,
             },
             http_proxy: None,
             https_proxy: None,
    ...
    "#);

    system.write_str("system-certs = false")?;
    let mut command = add_shared_args(context.version());
    command
        .arg("--show-settings")
        .env(EnvVars::XDG_CONFIG_DIRS, system_dir.path())
        .env_remove(EnvVars::UV_NO_SYSTEM_CONFIG);
    diff_uv_snapshot!(context.filters(), &project_selection, &mut command, @"");

    // The project selection also takes precedence over the same key in the user file.
    user.write_str("system-certs = false")?;
    diff_uv_snapshot!(context.filters(), &project_selection, &mut command, @"");

    // The project must still win if the last file is the first to set `tls-ca-store`.
    system.write_str(r#"tls-ca-store = "bundled""#)?;
    diff_uv_snapshot!(context.filters(), &project_selection, &mut command, @"");

    Ok(())
}

#[test]
fn tls_ca_store_empty_config_list() -> anyhow::Result<()> {
    let context = uv_test::test_context_with_versions!(&[]);
    context
        .temp_dir
        .child("uv.toml")
        .write_str("tls-ca-store = []")?;

    uv_snapshot!(context.filters(), add_shared_args(context.version()).arg("--show-settings"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse: uv.toml
      cause: `tls-ca-store` must contain at least one CA store
    ");

    Ok(())
}

#[test]
fn tls_ca_store_cli_overrides_environment() {
    let context = uv_test::test_context_with_versions!(&[]);
    let system = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.command())
            .args(["cache", "dir", "--show-settings"])
            .arg("--system-certs")
    );

    diff_uv_snapshot!(context.filters(), &system, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .args(["--tls-ca-store", "system"])
        .env(EnvVars::UV_TLS_CA_STORE, "system,bundled"), @"");

    diff_uv_snapshot!(context.filters(), &system, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .arg("--system-certs")
        .env(EnvVars::UV_TLS_CA_STORE, "bundled"), @"");

    diff_uv_snapshot!(context.filters(), &system, add_shared_args(context.command())
        .args(["cache", "dir", "--show-settings"])
        .args(["--tls-ca-store", "system"])
        .env(EnvVars::UV_TLS_CA_STORE, "unknown"), @"");
}

#[test]
fn tls_ca_store_conflicts_with_system_certs_across_subcommands() {
    let context = uv_test::test_context_with_versions!(&[]);

    uv_snapshot!(context.filters(), add_shared_args(context.command())
        .args(["--no-system-certs", "cache", "dir", "--tls-ca-store", "system"]), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: the argument `--tls-ca-store` cannot be used with `--no-system-certs`
    ");
}

#[test]
fn tls_ca_store_invalid_env_store() {
    let context = uv_test::test_context_with_versions!(&[]);

    uv_snapshot!(context.filters(), context.command()
        .args(["cache", "dir"])
        .env(EnvVars::UV_TLS_CA_STORE, "system,unknown"), @"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Failed to parse environment variable `UV_TLS_CA_STORE` with invalid value `system,unknown`: unknown CA store `unknown`, expected `system` or `bundled` (aliases `webpki` and `mozilla`)
    ");
}

#[test]
fn pip_no_sources_package_cli_and_environment() {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_install())
            .args(["--show-settings", "a", "b"])
            .args(["--no-sources-package", "a", "--no-sources-package", "b"])
    );

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_install())
        .args(["--show-settings", "a", "b"])
        .args(["--no-sources-package", "a"])
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "a b"), @"");
}

#[test]
fn sync_build_packages_combine_cli_and_environment() {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.sync())
            .arg("--show-settings")
            .args(["--no-binary-package", "a", "--no-binary-package", "b"])
            .args(["--no-build-package", "c", "--no-build-package", "d"])
    );

    // The CLI decides the format for `a` and `c`. The environment still supplies `b` and `d`.
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.sync())
        .arg("--show-settings")
        .args(["--no-binary-package", "a"])
        .args(["--no-build-package", "c"])
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "a b c")
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a c d"), @"");
}

/// `--show-settings` runs before the upgrade reads each tool's receipt.
#[test]
fn tool_upgrade_package_environment() {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.tool_upgrade()).args(["--show-settings", "demo"])
    );

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.tool_upgrade())
        .args(["--show-settings", "demo"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "b")
        .env(EnvVars::UV_NO_SOURCES_PACKAGE, "c"), @r#"
    ...
             no_binary_package: None,
         },
         environment: PackageEnvironment {
    -        no_binary_package: None,
    -        no_build_package: None,
    -        no_sources_package: None,
    +        no_binary_package: Some(
    +            [
    +                PackageName(
    +                    "b",
    +                ),
    +            ],
    +        ),
    +        no_build_package: Some(
    +            [
    +                PackageName(
    +                    "a",
    +                ),
    +            ],
    +        ),
    +        no_sources_package: Some(
    +            [
    +                PackageName(
    +                    "c",
    +                ),
    +            ],
    +        ),
         },
     }
    ...
    "#);
}

/// With `--no-build` on the CLI, a file reset cannot turn the wheel ban
/// for `dep` into permission to build it from source.
#[test]
fn tool_run_cli_build_default() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12")
        .with_env(EnvVars::UV_CONFIG_FILE, "uv.toml")
        .with_env(EnvVars::UV_NO_BUILD_PACKAGE, "other")
        .with_env(EnvVars::UV_NO_BINARY_PACKAGE, "dep");
    let config = context.temp_dir.child("uv.toml");
    config.write_str(r#"no-build-package = ["dep"]"#)?;
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.tool_run()).args(["--show-settings", "--no-build", "anyio"])
    );

    config.write_str(indoc::indoc! {r#"
        no-build = false
        no-build-package = ["dep"]
    "#})?;
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.tool_run())
        .args(["--show-settings", "--no-build", "anyio"]), @"");

    Ok(())
}

/// An explicit `--binary` clears the CLI package list, while a lower-priority setting cannot.
#[test]
fn sync_cleared_no_binary_package() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.sync())
            .arg("--show-settings")
            .args(["--no-build-package", "a"])
    );

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.sync())
        .args(["--show-settings", "--binary", "--no-binary-package", "a"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a"), @"");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.sync())
            .arg("--show-settings")
            .args(["--no-binary-package", "a", "--no-build-package", "b"])
    );

    context
        .temp_dir
        .child("uv.toml")
        .write_str(indoc::indoc! {r#"
        no-binary = false
        no-binary-package = ["c"]
        no-build-package = ["a", "b"]
    "#})?;
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.sync())
        .args(["--show-settings", "--no-binary-package", "a"])
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a"), @"");

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn pip_build_env_false_overrides_config() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_sync()).args(["--show-settings", "requirements.txt"])
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        no-binary = true
        no-build = true

        [pip]
        no-binary = [":all:"]
        only-binary = [":all:"]
    "#})?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_sync())
        .args(["--show-settings", "requirements.txt"])
        .env(EnvVars::UV_NO_BINARY, "0")
        .env(EnvVars::UV_NO_BINARY_PACKAGE, "a")
        .env(EnvVars::UV_NO_BUILD, "0")
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "b"), @"");

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn pip_build_cli_overrides_environment() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_install()).args(["--show-settings", "-r", "requirements.in"])
    );

    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r#"
        no-binary-package = ["a"]

        [pip]
        only-binary = ["b"]
    "#})?;

    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_install())
        .args(["--show-settings", "-r", "requirements.in"])
        .args(["--no-binary", ":none:", "--only-binary", ":none:"])
        .env(EnvVars::UV_NO_BINARY, "1")
        .env(EnvVars::UV_NO_BUILD, "1"), @"");

    config.write_str("[pip]\nno-build = true\n")?;
    diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_install())
        .args(["--show-settings", "-r", "requirements.in", "--build"])
        .env(EnvVars::UV_NO_BUILD, "invalid")
        .env(EnvVars::UV_NO_BUILD_PACKAGE, "a"), @"");

    Ok(())
}

/// Track the interactions between `upgrade` and `upgrade-package` across the `uv pip` CLI and a
/// configuration file.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn upgrade_pip_cli_config_interaction() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
    );

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("anyio>3.0.0")?;

    // `--upgrade-package` takes precedence over `--no-upgrade`.
    let upgrade_package = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--no-upgrade")
        .arg("--upgrade-package")
        .arg("sniffio")
        .arg("--show-settings")
        .arg("requirements.in"), @r#"
    ...
                 Verify,
             ),
             upgrade: Upgrade {
    -            strategy: None,
    +            strategy: Some(
    +                {
    +                    PackageName(
    +                        "sniffio",
    +                    ),
    +                },
    +                {},
    +            ),
                 constraints: {},
             },
             reinstall: None,
    ...
    "#
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r"
        [pip]
        upgrade = false
    "})?;

    // Despite `upgrade = false` in the configuration file, we should mark `idna` for upgrade.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(
        context.filters(),
        &upgrade_package,
        add_shared_args(context.pip_compile())
            .arg("--upgrade-package")
            .arg("idna")
            .arg("--show-settings")
            .arg("requirements.in"),
        @r#"
    ...
                 strategy: Some(
                     {
                         PackageName(
    -                        "sniffio",
    +                        "idna",
                         ),
                     },
                     {},
    ...
    "#
    );

    // Write a `uv.toml` file to the directory.
    let config = context.temp_dir.child("uv.toml");
    config.write_str(indoc::indoc! {r"
        [pip]
        upgrade = true
    "})?;

    // Despite `--upgrade-package idna` in the command line, we should upgrade all packages.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.pip_compile())
            .arg("--upgrade-package")
            .arg("idna")
            .arg("--show-settings")
            .arg("requirements.in"), @r#"
    ...
                 Verify,
             ),
             upgrade: Upgrade {
    -            strategy: Some(
    -                {
    -                    PackageName(
    -                        "sniffio",
    -                    ),
    -                },
    +            strategy: All(
                     {},
                 ),
                 constraints: {},
    ...
    "#
    );

    // Write a `uv.toml` file to the directory.
    config.write_str(indoc::indoc! {r#"
        [pip]
        upgrade-package = ["idna"]
    "#})?;

    // Despite `upgrade-package = ["idna"]` in the configuration file, we should disable upgrades.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.pip_compile())
            .arg("--no-upgrade")
            .arg("--show-settings")
            .arg("requirements.in"), @r#"
    ...
                 Verify,
             ),
             upgrade: Upgrade {
    -            strategy: Some(
    -                {
    -                    PackageName(
    -                        "sniffio",
    -                    ),
    -                },
    -                {},
    -            ),
    +            strategy: None,
                 constraints: {},
             },
             reinstall: None,
    ...
    "#
    );

    // Despite `upgrade-package = ["idna"]` in the configuration file, we should enable all upgrades.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.pip_compile())
            .arg("--upgrade")
            .arg("--show-settings")
            .arg("requirements.in"), @r#"
    ...
                 Verify,
             ),
             upgrade: Upgrade {
    -            strategy: Some(
    -                {
    -                    PackageName(
    -                        "sniffio",
    -                    ),
    -                },
    +            strategy: All(
                     {},
                 ),
                 constraints: {},
    ...
    "#
    );

    // Mark both `sniffio` and `idna` for upgrade.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.pip_compile())
            .arg("--upgrade-package")
            .arg("sniffio")
            .arg("--show-settings")
            .arg("requirements.in"), @r#"
    ...
                         PackageName(
                             "sniffio",
                         ),
    +                    PackageName(
    +                        "idna",
    +                    ),
                     },
                     {},
                 ),
    ...
    "#
    );

    Ok(())
}

/// Track the interactions between `upgrade` and `upgrade-package` across the project CLI and a
/// configuration file.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn upgrade_project_cli_config_interaction() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.lock()).arg("--show-settings")
    );

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(indoc::indoc! {r#"
        [project]
        name = "foo"
        version = "0.0.0"
        dependencies = ["anyio>3.0.0"]
    "#})?;

    // `--upgrade-package` takes precedence over `--no-upgrade`.
    let upgrade_package = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.lock())
        .arg("--no-upgrade")
        .arg("--upgrade-package")
        .arg("sniffio")
        .arg("--show-settings"), @r#"
    ...
             cuda_driver_version: None,
             amd_gpu_architecture: None,
             upgrade: Upgrade {
    -            strategy: None,
    +            strategy: Some(
    +                {
    +                    PackageName(
    +                        "sniffio",
    +                    ),
    +                },
    +                {},
    +            ),
                 constraints: {},
             },
         },
    ...
    "#
    );

    // Add `upgrade = false` to the configuration file.
    pyproject_toml.write_str(indoc::indoc! {r#"
        [project]
        name = "foo"
        version = "0.0.0"
        dependencies = ["anyio>3.0.0"]

        [tool.uv]
        upgrade = false
    "#})?;

    // Despite `upgrade = false` in the configuration file, we should mark `idna` for upgrade.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(
        context.filters(),
        &upgrade_package,
        add_shared_args(context.lock())
            .arg("--upgrade-package")
            .arg("idna")
            .arg("--show-settings"),
        @r#"
    ...
                 strategy: Some(
                     {
                         PackageName(
    -                        "sniffio",
    +                        "idna",
                         ),
                     },
                     {},
    ...
    "#
    );

    // Add `upgrade = true` to the configuration file.
    pyproject_toml.write_str(indoc::indoc! {r#"
        [project]
        name = "foo"
        version = "0.0.0"
        dependencies = ["anyio>3.0.0"]

        [tool.uv]
        upgrade = true
    "#})?;

    // Despite `--upgrade-package idna` on the CLI, we should upgrade all packages.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.lock())
            .arg("--upgrade-package")
            .arg("idna")
            .arg("--show-settings"), @r#"
    ...
             cuda_driver_version: None,
             amd_gpu_architecture: None,
             upgrade: Upgrade {
    -            strategy: Some(
    -                {
    -                    PackageName(
    -                        "sniffio",
    -                    ),
    -                },
    +            strategy: All(
                     {},
                 ),
                 constraints: {},
    ...
    "#
    );

    pyproject_toml.write_str(indoc::indoc! {r#"
        [project]
        name = "foo"
        version = "0.0.0"
        dependencies = ["anyio>3.0.0"]

        [tool.uv]
        upgrade-package = ["idna"]
    "#})?;

    // Despite `upgrade-package = ["idna"]` in the configuration file, we should disable upgrades.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.lock())
            .arg("--no-upgrade")
            .arg("--show-settings"), @r#"
    ...
             cuda_driver_version: None,
             amd_gpu_architecture: None,
             upgrade: Upgrade {
    -            strategy: Some(
    -                {
    -                    PackageName(
    -                        "sniffio",
    -                    ),
    -                },
    -                {},
    -            ),
    +            strategy: None,
                 constraints: {},
             },
         },
    ...
    "#
    );

    // Despite `upgrade-package = ["idna"]` in the configuration file, we should enable all upgrades.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.lock())
            .arg("--upgrade")
            .arg("--show-settings"), @r#"
    ...
             cuda_driver_version: None,
             amd_gpu_architecture: None,
             upgrade: Upgrade {
    -            strategy: Some(
    -                {
    -                    PackageName(
    -                        "sniffio",
    -                    ),
    -                },
    +            strategy: All(
                     {},
                 ),
                 constraints: {},
    ...
    "#
    );

    // Mark both `sniffio` and `idna` for upgrade.
    // Compare against the CLI `--no-upgrade --upgrade-package sniffio` baseline.
    diff_uv_snapshot!(context.filters(), &upgrade_package, add_shared_args(context.lock())
            .arg("--upgrade-package")
            .arg("sniffio")
            .arg("--show-settings"), @r#"
    ...
                         PackageName(
                             "sniffio",
                         ),
    +                    PackageName(
    +                        "idna",
    +                    ),
                     },
                     {},
                 ),
    ...
    "#
    );

    Ok(())
}

/// Test that setting `build-isolation = true` in pyproject.toml followed by
/// `--no-build-isolation-package numpy` on the CLI disables build isolation for `numpy`.
#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn build_isolation_override() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");

    let baseline = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .arg("--no-build-isolation-package")
            .arg("numpy")
    );

    // Write a `uv.toml` file to disable build isolation.
    let uv_toml = context.temp_dir.child("uv.toml");
    uv_toml.write_str(indoc::indoc! {r"
        no-build-isolation = true
    "})?;

    let requirements_in = context.temp_dir.child("requirements.in");
    requirements_in.write_str("numpy")?;

    let shared = diff_uv_snapshot!(context.filters(), &baseline, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .arg("--no-build-isolation-package").arg("numpy"), @r#"
    ...
             torch_backend: None,
             cuda_driver_version: None,
             amd_gpu_architecture: None,
    -        build_isolation: SharedPackage(
    -            [
    -                PackageName(
    -                    "numpy",
    -                ),
    -            ],
    -        ),
    +        build_isolation: Shared,
             extra_build_dependencies: ExtraBuildDependencies(
                 {},
             ),
    ...
    "#);

    // Now enable build isolation for all packages except `numpy`.
    uv_toml.write_str(indoc::indoc! {r"
        no-build-isolation = false
    "})?;

    // Compare against output before changing `no-build-isolation` from `true` to `false`.
    diff_uv_snapshot!(context.filters(), &shared, add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .arg("--no-build-isolation-package").arg("numpy"), @r#"
    ...
             torch_backend: None,
             cuda_driver_version: None,
             amd_gpu_architecture: None,
    -        build_isolation: Shared,
    +        build_isolation: SharedPackage(
    +            [
    +                PackageName(
    +                    "numpy",
    +                ),
    +            ],
    +        ),
             extra_build_dependencies: ExtraBuildDependencies(
                 {},
             ),
    ...
    "#);

    Ok(())
}

#[test]
#[cfg_attr(
    windows,
    ignore = "Configuration tests are not yet supported on Windows"
)]
fn no_cache_env_override() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12");
    context.temp_dir.child("requirements.in").write_str("")?;
    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-cache = true")?;

    let configured = capture_uv_snapshot!(
        context.filters(),
        add_shared_args(context.pip_compile())
            .arg("--show-settings")
            .arg("requirements.in")
            .env_remove(EnvVars::UV_NO_CACHE)
    );

    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::UV_NO_CACHE, "false"), @"
    ...
         installer_metadata: true,
     }
     CacheSettings {
    -    no_cache: true,
    +    no_cache: false,
         cache_dir: Some(
             \"[CACHE_DIR]/\",
         ),
    ...
    ");

    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .arg("--no-cache")
        .env(EnvVars::UV_NO_CACHE, "false"), @"");

    context
        .temp_dir
        .child("uv.toml")
        .write_str("no-cache = false")?;
    diff_uv_snapshot!(context.filters(), &configured, add_shared_args(context.pip_compile())
        .arg("--show-settings")
        .arg("requirements.in")
        .env(EnvVars::UV_NO_CACHE, "true"), @"");

    Ok(())
}
