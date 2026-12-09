// Don't optimize the alloc crate away due to it being otherwise unused.
// https://github.com/rust-lang/rust/issues/64402
extern crate uv_performance_memory_allocator;

mod wheels;

use std::cell::LazyCell;
use std::env;
use std::fmt::Write;
use std::hint::black_box;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::task::Poll;

use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use criterion::{
    BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use fastrand::Rng;
use flate2::write::GzEncoder;
use futures::TryStreamExt;
use futures::executor::block_on;
use futures::io::AllowStdIo;
use futures::stream;
use sha2::{Digest, Sha256};
use tar_codec::{ArchiveBuilder as _, EntryMetadata, TarEncoder};
use tokio::io::AsyncRead;
use tokio_util::compat::{FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};
use uv_cache::Cache;
use uv_client::{BaseClientBuilder, Connectivity, RegistryClientBuilder};
use uv_distribution_filename::{SourceDistExtension, WheelFilename};
use uv_distribution_types::Requirement;
use uv_extract::dirhash::UnhashedFile;
use uv_extract::hash::{HashReader, Hasher};
use uv_install_wheel::{InstallState, Layout, LinkMode};
use uv_preview::{MaybePreviewFeature, Preview, PreviewFeature};
use uv_pypi_types::{HashAlgorithm, Scheme};
use uv_python_interpreter::PythonEnvironment;
use uv_resolver::Manifest;
use uv_static::TarBackend;

use wheels::wheel_archives;

const MANY_FILES_WHEEL_FILENAME: &str = "manyfiles-0.0.0-py3-none-any.whl";
const MANY_FILES_WHEEL_FILE_COUNT: usize = 10_000;
const MANY_FILES_SDIST_TOP_LEVEL: &str = "manyfiles-0.0.0";
const MANY_FILES_SDIST_FILE_COUNT: usize = 10_000;
const SHA256_BENCHMARK_SIZE: usize = 1024 * 1024;

fn is_codspeed_simulation() -> bool {
    // CodSpeed reports Simulation as `instrumentation` in current versions.
    matches!(
        env::var("CODSPEED_RUNNER_MODE").as_deref(),
        Ok("instrumentation" | "simulation")
    )
}

fn hash_sha256(c: &mut Criterion<WallTime>) {
    let bytes = vec![0_u8; SHA256_BENCHMARK_SIZE];

    c.bench_function("hash_sha256", |b| {
        b.iter(|| black_box(Sha256::digest(black_box(&bytes))));
    });
}

fn hash_reader(criterion: &mut Criterion<WallTime>) {
    if !is_codspeed_simulation() {
        return;
    }

    // Rounded PyPI wheel size deciles (10th through 90th), with a second median-sized wheel,
    // followed by a representative 33 MiB Python standalone archive.
    let inputs = [7, 12, 20, 32, 55, 55, 98, 220, 589, 3154, 33 * 1024]
        .map(|kibibytes| vec![0_u8; kibibytes * 1024]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("Failed to create Tokio runtime");
    let mut group = criterion.benchmark_group("hash_reader");
    group.throughput(Throughput::Bytes(
        inputs.iter().map(|bytes| bytes.len() as u64).sum(),
    ));

    for (case, algorithms) in [
        ("none", &[][..]),
        ("sha256", &[HashAlgorithm::Sha256][..]),
        ("sha384", &[HashAlgorithm::Sha384][..]),
        ("sha512", &[HashAlgorithm::Sha512][..]),
        ("blake2b", &[HashAlgorithm::Blake2b256][..]),
        (
            "combined",
            &[
                HashAlgorithm::Sha256,
                HashAlgorithm::Sha384,
                HashAlgorithm::Sha512,
                HashAlgorithm::Blake2b256,
            ][..],
        ),
    ] {
        // Exercise chunks both smaller and larger than the reader's drain buffer.
        for chunk_size in [4 * 1024, 64 * 1024] {
            group.bench_with_input(
                BenchmarkId::new(format!("finish_{case}"), chunk_size),
                algorithms,
                |benchmark, algorithms| {
                    // Use the same sequence of shuffled inputs for each benchmark.
                    let mut random = Rng::with_seed(0);
                    benchmark.iter_batched(
                        || {
                            let mut inputs = inputs
                                .iter()
                                .map(|bytes| {
                                    let hashers = algorithms
                                        .iter()
                                        .copied()
                                        .map(Hasher::from)
                                        .collect::<Vec<_>>();
                                    (bytes, hashers)
                                })
                                .collect::<Vec<_>>();
                            random.shuffle(&mut inputs);
                            inputs
                        },
                        |mut inputs| {
                            runtime.block_on(async {
                                for (bytes, hashers) in &mut inputs {
                                    let stream =
                                        hash_reader_stream(black_box(bytes.as_slice()), chunk_size);
                                    let mut reader = HashReader::new(stream, hashers);
                                    reader
                                        .finish()
                                        .await
                                        .expect("Failed to read benchmark input");
                                    black_box(reader.bytes_read());
                                }
                            });
                            black_box(inputs);
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }

    group.finish();
}

/// Simulate chunked delivery through the same stream adapter as HTTP downloads.
fn hash_reader_stream(bytes: &[u8], chunk_size: usize) -> impl AsyncRead + Unpin + '_ {
    let mut chunks = bytes.chunks(chunk_size);
    let mut pending = true;
    stream::poll_fn(move |context| {
        // Yield before each chunk to include wakeup overhead without network timing noise.
        if pending {
            pending = false;
            context.waker().wake_by_ref();
            Poll::Pending
        } else {
            pending = true;
            Poll::Ready(chunks.next().map(Ok::<_, io::Error>))
        }
    })
    .into_async_read()
    .compat()
}

fn create_many_files_wheel() -> tempfile::NamedTempFile {
    let archive = tempfile::NamedTempFile::new().expect("Failed to create temporary archive");
    let mut writer = ZipFileWriter::new(Vec::new());
    let mut record = String::new();
    for index in 0..MANY_FILES_WHEEL_FILE_COUNT {
        let path = format!("manyfiles/{index}.txt");
        write_zip_entry(&mut writer, &path, b"");
        writeln!(record, "{path},,0").expect("Writing to a string cannot fail");
    }
    write_zip_entry(
        &mut writer,
        "manyfiles-0.0.0.dist-info/METADATA",
        b"Metadata-Version: 2.1\nName: manyfiles\nVersion: 0.0.0\n",
    );
    write_zip_entry(
        &mut writer,
        "manyfiles-0.0.0.dist-info/WHEEL",
        b"Wheel-Version: 1.0\nGenerator: uv-bench\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
    );
    record.push_str("manyfiles-0.0.0.dist-info/METADATA,,\n");
    record.push_str("manyfiles-0.0.0.dist-info/WHEEL,,\n");
    record.push_str("manyfiles-0.0.0.dist-info/RECORD,,\n");
    write_zip_entry(
        &mut writer,
        "manyfiles-0.0.0.dist-info/RECORD",
        record.as_bytes(),
    );
    fs_err::write(
        archive.path(),
        block_on(writer.close()).expect("Failed to finish ZIP archive"),
    )
    .expect("Failed to write temporary archive");
    archive
}

fn create_many_files_sdist() -> tempfile::NamedTempFile {
    let archive = tempfile::NamedTempFile::new().expect("Failed to create temporary archive");
    let mut encoder = GzEncoder::new(archive.as_file(), flate2::Compression::default());
    let mut writer = TarEncoder::new(AllowStdIo::new(&mut encoder).compat_write()).builder();
    for index in 0..MANY_FILES_SDIST_FILE_COUNT {
        write_tar_entry(
            &mut writer,
            &format!("{MANY_FILES_SDIST_TOP_LEVEL}/manyfiles/{index}.txt"),
            b"",
        );
    }
    write_tar_entry(
        &mut writer,
        &format!("{MANY_FILES_SDIST_TOP_LEVEL}/PKG-INFO"),
        b"Metadata-Version: 2.1\nName: manyfiles\nVersion: 0.0.0\n",
    );
    write_tar_entry(
        &mut writer,
        &format!("{MANY_FILES_SDIST_TOP_LEVEL}/pyproject.toml"),
        b"[project]\nname = \"manyfiles\"\nversion = \"0.0.0\"\n",
    );
    block_on(writer.finish()).expect("Failed to finish tar archive");
    encoder.finish().expect("Failed to finish gzip archive");
    archive
}

fn create_sdist_extraction_directory() -> tempfile::TempDir {
    #[cfg(target_os = "linux")]
    if let Ok(directory) = tempfile::tempdir_in("/dev/shm") {
        return directory;
    }

    tempfile::tempdir().expect("Failed to create sdist extraction directory")
}

fn unpack_sdist_many_files(c: &mut Criterion<WallTime>) {
    let archive = create_many_files_sdist();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");

    c.bench_function("unpack_sdist_many_files", |b| {
        b.iter_batched(
            || {
                (
                    runtime
                        .block_on(fs_err::tokio::File::open(archive.path()))
                        .expect("Failed to open temporary archive"),
                    create_sdist_extraction_directory(),
                )
            },
            |(mut archive, extracted_sdist)| {
                let (extracted_sdist, files) = runtime
                    .block_on(uv_extract::stream::archive(
                        &mut archive,
                        SourceDistExtension::TarGz,
                        extracted_sdist,
                        TarBackend::default(),
                    ))
                    .expect("Failed to unpack sdist");
                drop(archive);
                let source_tree = uv_extract::strip_component(extracted_sdist.path())
                    .expect("Failed to strip top-level sdist directory");
                black_box((files, extracted_sdist, source_tree))
            },
            BatchSize::PerIteration,
        );
    });
}

fn unzip_wheel_many_files(c: &mut Criterion<WallTime>) {
    if is_codspeed_simulation() {
        uv_preview::finalize().expect("Failed to finalize preview features");
        return;
    }

    let archive = create_many_files_wheel();
    let features = [MaybePreviewFeature::Known(PreviewFeature::ZipCodec)];
    uv_preview::set(Preview::from_feature_names(&features))
        .expect("Failed to enable zip-codec for wheel extraction benchmarks");

    c.bench_function("unzip_wheel_many_files", |b| {
        b.iter_batched(
            || {
                (
                    fs_err::File::open(archive.path()).expect("Failed to open temporary archive"),
                    tempfile::tempdir().expect("Failed to create wheel extraction directory"),
                )
            },
            |(archive, extracted_wheel)| {
                let files = uv_extract::unzip(archive, extracted_wheel.path())
                    .expect("Failed to extract wheel");
                black_box((files, extracted_wheel))
            },
            BatchSize::SmallInput,
        );
    });
}

fn prepare_wheel_many_files(c: &mut Criterion<WallTime>) {
    if is_codspeed_simulation() {
        return;
    }

    let archive = create_many_files_wheel();
    let filename =
        WheelFilename::from_str(MANY_FILES_WHEEL_FILENAME).expect("Invalid wheel filename");

    c.bench_function("prepare_wheel_many_files", |b| {
        b.iter_batched(
            || {
                (
                    fs_err::File::open(archive.path()).expect("Failed to open temporary archive"),
                    tempfile::tempdir().expect("Failed to create wheel extraction directory"),
                )
            },
            |(archive, extracted_wheel)| {
                let files = prepare_wheel(archive, extracted_wheel.path(), &filename);
                black_box((files, extracted_wheel))
            },
            BatchSize::SmallInput,
        );
    });

    uv_preview::set(Preview::default())
        .expect("Failed to restore default preview features after wheel extraction benchmarks");
    uv_preview::finalize().expect("Failed to finalize preview features");
}

fn install_wheel_many_files(c: &mut Criterion<WallTime>) {
    let archive = create_many_files_wheel();
    let filename =
        WheelFilename::from_str(MANY_FILES_WHEEL_FILENAME).expect("Invalid wheel filename");
    let extracted_wheel = tempfile::tempdir().expect("Failed to create wheel extraction directory");
    prepare_wheel(
        fs_err::File::open(archive.path()).expect("Failed to open temporary archive"),
        extracted_wheel.path(),
        &filename,
    );

    c.bench_function("install_wheel_many_files", |b| {
        b.iter_batched(
            || {
                let environment =
                    tempfile::tempdir().expect("Failed to create installation directory");
                let layout = layout(environment.path());
                fs_err::create_dir_all(&layout.scheme.purelib)
                    .expect("Failed to create site-packages directory");
                (environment, layout)
            },
            |(environment, layout)| {
                let state = InstallState::new(Preview::default());
                uv_install_wheel::install_wheel(
                    &layout,
                    false,
                    extracted_wheel.path(),
                    &filename,
                    None,
                    None::<&()>,
                    None::<&()>,
                    Some("uv"),
                    true,
                    LinkMode::default(),
                    &state,
                )
                .expect("Failed to install wheel");
                state
                    .warn_package_conflicts()
                    .expect("Failed to check for package conflicts");
                black_box((environment, layout))
            },
            BatchSize::SmallInput,
        );
    });
}

fn prepare_wheel(
    archive: fs_err::File,
    extracted_wheel: &Path,
    filename: &WheelFilename,
) -> Vec<UnhashedFile> {
    let files = uv_extract::unzip(archive, extracted_wheel).expect("Failed to extract wheel");
    uv_install_wheel::validate_and_heal_record(
        extracted_wheel,
        files.iter().map(|file| (file.path(), file.size())),
        filename,
    )
    .expect("Failed to validate wheel");
    files
}

fn write_zip_entry(writer: &mut ZipFileWriter<Vec<u8>>, path: &str, contents: &[u8]) {
    let entry = ZipEntryBuilder::new(path.into(), Compression::Stored);
    block_on(writer.write_entry_whole(entry, contents)).expect("Failed to write ZIP entry");
}

fn write_tar_entry<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut tar_codec::Builder<TarEncoder<W>>,
    path: &str,
    contents: &[u8],
) {
    block_on(writer.add_file(path, contents, EntryMetadata::default()))
        .expect("Failed to write tar entry");
}

fn layout(root: &Path) -> Layout {
    let site_packages = root.join("site-packages");
    Layout {
        sys_executable: root.join("bin/python"),
        python_version: (3, 11),
        os_name: "posix".to_string(),
        scheme: Scheme {
            purelib: site_packages.clone(),
            platlib: site_packages,
            scripts: root.join("bin"),
            data: root.to_path_buf(),
            include: root.join("include"),
        },
    }
}

fn resolve_warm_jupyter(c: &mut Criterion<WallTime>) {
    let manifest = Manifest::simple(vec![Requirement::from(
        uv_pep508::Requirement::from_str("jupyter==1.0.0").unwrap(),
    )]);
    let run = LazyCell::new(|| setup(manifest, false));
    c.bench_function("resolve_warm_jupyter", |b| b.iter(LazyCell::force(&run)));
}

fn resolve_warm_jupyter_universal(c: &mut Criterion<WallTime>) {
    let manifest = Manifest::simple(vec![Requirement::from(
        uv_pep508::Requirement::from_str("jupyter==1.0.0").unwrap(),
    )]);
    let run = LazyCell::new(|| setup(manifest, true));
    c.bench_function("resolve_warm_jupyter_universal", |b| {
        b.iter(LazyCell::force(&run));
    });
}

fn resolve_warm_airflow(c: &mut Criterion<WallTime>) {
    let manifest = Manifest::simple(vec![
        Requirement::from(uv_pep508::Requirement::from_str("apache-airflow[all]==2.9.3").unwrap()),
        Requirement::from(
            uv_pep508::Requirement::from_str("apache-airflow-providers-apache-beam>3.0.0").unwrap(),
        ),
    ]);
    let run = LazyCell::new(|| setup(manifest, false));
    c.bench_function("resolve_warm_airflow", |b| b.iter(LazyCell::force(&run)));
}

// This takes >5m to run in CodSpeed.
// fn resolve_warm_airflow_universal(c: &mut Criterion<WallTime>) {
//     let manifest = Manifest::simple(vec![
//         Requirement::from(uv_pep508::Requirement::from_str("apache-airflow[all]").unwrap()),
//         Requirement::from(
//             uv_pep508::Requirement::from_str("apache-airflow-providers-apache-beam>3.0.0").unwrap(),
//         ),
//     ]);
//     let run = setup(manifest, true);
//     c.bench_function("resolve_warm_airflow_universal", |b| b.iter(&run));
// }

fn criterion_with_preview() -> Criterion<WallTime> {
    uv_preview::set(Preview::default())
        .expect("Global preview features should not have been initialized already");

    Criterion::default()
}

criterion_group! {
    name = uv;
    config = criterion_with_preview();
    targets =
        hash_sha256,
        hash_reader,
        unpack_sdist_many_files,
        // Keep these three targets together. The first enables zip-codec and
        // the last restores the default preview features before installation.
        unzip_wheel_many_files,
        wheel_archives,
        prepare_wheel_many_files,
        install_wheel_many_files,
        resolve_warm_jupyter,
        resolve_warm_jupyter_universal,
        resolve_warm_airflow
}
criterion_main!(uv);

fn setup(manifest: Manifest, universal: bool) -> impl Fn() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        // CodSpeed limits the total number of threads to 500
        .max_blocking_threads(256)
        .enable_all()
        .build()
        .unwrap();

    let cache = Cache::from_path("../../.cache")
        .init_no_wait()
        .expect("No cache contention when running benchmarks")
        .unwrap();
    let interpreter = PythonEnvironment::from_root("../../.venv", &cache)
        .unwrap()
        .into_interpreter();
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone())
        .build()
        .expect("failed to build registry client");

    // Prime the cache: First run for performance the network operation, the second run primes
    // reading from the cache from the first run. If they are already primed, we only lose ~1s for
    // the large airflow benchmark.
    for _ in 0..2 {
        runtime
            .block_on(resolver::resolve(
                black_box(manifest.clone()),
                black_box(cache.clone()),
                black_box(&client),
                &interpreter,
                universal,
            ))
            .unwrap();
    }

    // No matter how long the benchmarks run, never do fresh network requests
    let client = RegistryClientBuilder::new(
        BaseClientBuilder::default().connectivity(Connectivity::Offline),
        cache.clone(),
    )
    .build()
    .expect("failed to build registry client");

    move || {
        runtime
            .block_on(resolver::resolve(
                black_box(manifest.clone()),
                black_box(cache.clone()),
                black_box(&client),
                &interpreter,
                universal,
            ))
            .unwrap();
    }
}

mod resolver {
    use std::sync::LazyLock;

    use anyhow::Result;

    use uv_cache::Cache;
    use uv_client::RegistryClient;
    use uv_configuration::{BuildOptions, Concurrency, Constraints, IndexStrategy, NoSources};
    use uv_dispatch::{BuildDispatch, SharedState};
    use uv_distribution::DistributionDatabase;
    use uv_distribution_types::{
        ConfigSettings, DependencyMetadata, ExtraBuildRequires, ExtraBuildVariables,
        IndexLocations, PackageConfigSettings, RequiresPython,
    };
    use uv_install_wheel::LinkMode;
    use uv_pep440::Version;
    use uv_pep508::{MarkerEnvironment, MarkerEnvironmentBuilder};
    use uv_platform_tags::{Arch, Os, Platform, Tags, TagsOptions};
    use uv_preview::Preview;
    use uv_pypi_types::{Conflicts, ResolverMarkerEnvironment};
    use uv_python_interpreter::Interpreter;
    use uv_resolver::{
        ExcludeNewer, FlatIndex, InMemoryIndex, Manifest, OptionsBuilder, PythonRequirement,
        Resolver, ResolverEnvironment, ResolverOutput,
    };
    use uv_types::{
        BuildIsolation, EmptyInstalledPackages, HashStrategy, SourceTreeEditablePolicy,
    };
    use uv_workspace::WorkspaceCache;

    #[derive(Default)]
    pub(super) struct BuildSettings {
        build_constraints: Constraints,
        index_locations: IndexLocations,
        flat_index: FlatIndex,
        dependency_metadata: DependencyMetadata,
        config_settings: ConfigSettings,
        config_settings_package: PackageConfigSettings,
        extra_build_requires: ExtraBuildRequires,
        extra_build_variables: ExtraBuildVariables,
        build_options: BuildOptions,
        hashes: HashStrategy,
        pub(super) concurrency: Concurrency,
    }

    impl BuildSettings {
        pub(super) fn context<'a>(
            &'a self,
            client: &'a RegistryClient,
            cache: &'a Cache,
            interpreter: &'a Interpreter,
            exclude_newer: ExcludeNewer,
        ) -> BuildDispatch<'a> {
            BuildDispatch::new(
                client,
                cache,
                &self.build_constraints,
                interpreter,
                &self.index_locations,
                &self.flat_index,
                &self.dependency_metadata,
                SharedState::default(),
                IndexStrategy::default(),
                &self.config_settings,
                &self.config_settings_package,
                BuildIsolation::default(),
                &self.extra_build_requires,
                &self.extra_build_variables,
                LinkMode::default(),
                &self.build_options,
                &self.hashes,
                exclude_newer,
                NoSources::default(),
                SourceTreeEditablePolicy::Project,
                WorkspaceCache::default(),
                self.concurrency.clone(),
                Preview::default(),
            )
        }
    }

    static MARKERS: LazyLock<MarkerEnvironment> = LazyLock::new(|| {
        MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
            implementation_name: "cpython",
            implementation_version: "3.11.5",
            os_name: "posix",
            platform_machine: "arm64",
            platform_python_implementation: "CPython",
            platform_release: "21.6.0",
            platform_system: "Darwin",
            platform_version: "Darwin Kernel Version 21.6.0: Mon Aug 22 20:19:52 PDT 2022; root:xnu-8020.140.49~2/RELEASE_ARM64_T6000",
            python_full_version: "3.11.5",
            python_version: "3.11",
            sys_platform: "darwin",
        }).unwrap()
    });

    static PLATFORM: Platform = Platform::new(
        Os::Macos {
            major: 21,
            minor: 6,
        },
        Arch::Aarch64,
    );

    static TAGS: LazyLock<Tags> = LazyLock::new(|| {
        Tags::from_env(
            PLATFORM.clone(),
            (3, 11),
            "cpython",
            (3, 11),
            TagsOptions::default(),
        )
        .unwrap()
    });

    pub(crate) async fn resolve(
        manifest: Manifest,
        cache: Cache,
        client: &RegistryClient,
        interpreter: &Interpreter,
        universal: bool,
    ) -> Result<ResolverOutput> {
        let settings = BuildSettings::default();
        let exclude_newer = ExcludeNewer::global(
            jiff::civil::date(2024, 9, 1)
                .to_zoned(jiff::tz::TimeZone::UTC)
                .unwrap()
                .timestamp()
                .into(),
        );
        let index = InMemoryIndex::default();
        let installed_packages = EmptyInstalledPackages;
        let options = OptionsBuilder::new()
            .exclude_newer(exclude_newer.clone())
            .build();
        let conflicts = Conflicts::empty();

        let python_requirement = if universal {
            PythonRequirement::from_requires_python(
                interpreter,
                RequiresPython::greater_than_equal_version(&Version::new([3, 11])),
            )
        } else {
            PythonRequirement::from_interpreter(interpreter)
        };

        let build_context = settings.context(client, &cache, interpreter, exclude_newer);

        let markers = if universal {
            ResolverEnvironment::universal(vec![])
        } else {
            ResolverEnvironment::specific(ResolverMarkerEnvironment::from(MARKERS.clone()))
        };

        let resolver = Resolver::new(
            manifest,
            options,
            &python_requirement,
            markers,
            interpreter.markers(),
            conflicts,
            Some(&TAGS),
            &settings.flat_index,
            &index,
            &settings.hashes,
            &build_context,
            installed_packages,
            DistributionDatabase::new(
                client,
                &build_context,
                settings.concurrency.downloads_semaphore.clone(),
            ),
        )?;

        Ok(resolver.resolve().await?)
    }
}
