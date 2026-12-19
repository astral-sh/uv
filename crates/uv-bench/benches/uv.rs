// Don't optimize the alloc crate away due to it being otherwise unused.
// https://github.com/rust-lang/rust/issues/64402
extern crate uv_performance_memory_allocator;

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
    BatchSize, Bencher, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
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
use uv_cache::{ArchiveFiles, Cache};
use uv_client::{BaseClientBuilder, Connectivity, RegistryClientBuilder};
use uv_distribution_filename::{SourceDistExtension, WheelFilename};
use uv_distribution_types::Requirement;
use uv_extract::FileLookup;
use uv_extract::dirhash::{HashedFile, UnhashedFile};
use uv_extract::hash::{HashReader, Hasher};
use uv_install_wheel::{InstallState, InstallerMetadata, Layout, LinkMode};
use uv_preview::Preview;
use uv_pypi_types::{HashAlgorithm, Scheme};
use uv_python_interpreter::PythonEnvironment;
use uv_resolver::Manifest;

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
    fs_err::write(archive.path(), finish_wheel(writer, record))
        .expect("Failed to write temporary archive");
    archive
}

/// Model a package that ships a pair of small translation files for each locale.
fn create_nested_wheel() -> Vec<u8> {
    let mut writer = ZipFileWriter::new(Vec::new());
    let mut record = String::new();
    let mut random = Rng::with_seed(0);
    for locale in 0..256 {
        for name in ["messages.mo", "messages.po"] {
            let path = format!("manyfiles/locale/{locale}/LC_MESSAGES/{name}");
            // Distinct file hashes and a mix of compressible and incompressible bytes.
            let mut contents = [0; 2048];
            random.fill(&mut contents[..512]);
            let entry = ZipEntryBuilder::new(path.as_str().into(), Compression::Deflate);
            block_on(writer.write_entry_whole(entry, &contents))
                .expect("Failed to write ZIP entry");
            writeln!(record, "{path},,{}", contents.len())
                .expect("Writing to a string cannot fail");
        }
    }
    finish_wheel(writer, record)
}

fn finish_wheel(mut writer: ZipFileWriter<Vec<u8>>, mut record: String) -> Vec<u8> {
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
    block_on(writer.close()).expect("Failed to finish ZIP archive")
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
        return;
    }

    let archive = create_many_files_wheel();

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
        bench_install(b, extracted_wheel.path(), &filename, None, None);
    });
}

/// Time streaming and installation separately. Reuse the payload from an earlier
/// extraction to measure hardlink hits without any network or publication work.
fn nested_wheel(c: &mut Criterion<WallTime>) {
    if is_codspeed_simulation() {
        return;
    }

    // Criterion calls this function even when its filter selects another
    // benchmark. Build each fixture once, before the first timed iteration.
    let extract = LazyCell::new(|| {
        let wheel = create_nested_wheel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("Failed to create Tokio runtime");
        move |target, lookup| {
            runtime
                .block_on(uv_extract::stream::unzip_and_hash(
                    hash_reader_stream(&wheel, 16 * 1024),
                    target,
                    lookup,
                ))
                .expect("Failed to extract wheel")
        }
    });
    let directory = || tempfile::tempdir().expect("Failed to create wheel extraction directory");
    let source = LazyCell::new(|| extract(directory(), None));
    let lookup = |objects: &ArchiveFiles| -> Box<FileLookup<'static>> {
        let objects = objects.clone();
        Box::new(move |file: &HashedFile| {
            file.path()
                .starts_with("manyfiles")
                .then(|| objects.file(&file.object_digest_hex()))
        })
    };
    let cached = LazyCell::new(|| {
        // Use the persistent store layout in a disposable directory.
        let root = directory();
        let objects = Cache::from_path(root.path()).archive_files();
        let (wheel, files, _) = LazyCell::force(&source);
        for file in files
            .iter()
            .filter(|file| file.path().starts_with("manyfiles"))
        {
            let object = objects.file(&file.object_digest_hex());
            fs_err::create_dir_all(object.parent().expect("Missing cache shard"))
                .expect("Failed to create cache shard");
            fs_err::hard_link(wheel.path().join(file.path()), &object)
                .expect("Failed to seed cached wheel files");
        }
        // Extraction silently falls back to private files if linking fails.
        let (_, files, _) = extract(directory(), Some(lookup(&objects)));
        let hits = files
            .iter()
            .filter(|file| file.path().starts_with("manyfiles") && file.is_linked())
            .count();
        assert_eq!(
            hits, 512,
            "The cached streaming benchmark requires working hardlinks and ZIP validation"
        );
        (objects, root)
    });

    for (name, use_cache) in [
        ("stream_nested_wheel", false),
        ("stream_nested_wheel_cached_files", true),
    ] {
        c.bench_function(name, |b| {
            let extract = LazyCell::force(&extract);
            let objects = use_cache.then(|| &LazyCell::force(&cached).0);
            b.iter_batched(
                || (directory(), objects.map(lookup)),
                |(target, lookup)| black_box(extract(target, lookup)),
                BatchSize::PerIteration,
            );
        });
    }

    let installer = LazyCell::new(|| {
        let filename =
            WheelFilename::from_str(MANY_FILES_WHEEL_FILENAME).expect("Invalid wheel filename");
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("Failed to create install workers");
        (filename, pool)
    });
    c.bench_function("install_nested_wheel", |b| {
        let (wheel, _, _) = LazyCell::force(&source);
        let (filename, pool) = LazyCell::force(&installer);
        bench_install(
            b,
            wheel.path(),
            filename,
            Some(LinkMode::Hardlink),
            Some(pool),
        );
    });
}

fn bench_install(
    b: &mut Bencher<'_>,
    wheel: &Path,
    filename: &WheelFilename,
    link_mode: Option<LinkMode>,
    pool: Option<&rayon::ThreadPool>,
) {
    b.iter_batched(
        || {
            let environment = tempfile::tempdir().expect("Failed to create installation directory");
            let layout = layout(environment.path());
            fs_err::create_dir_all(&layout.scheme.purelib)
                .expect("Failed to create site-packages directory");
            (environment, layout)
        },
        |(environment, layout)| {
            let state = InstallState::new(Preview::default());
            let install = || {
                uv_install_wheel::install_wheel(
                    &layout,
                    false,
                    wheel,
                    filename,
                    None,
                    None::<&()>,
                    None::<&()>,
                    Some("uv"),
                    InstallerMetadata::Direct,
                    link_mode,
                    &state,
                )
            };
            if let Some(pool) = pool {
                pool.install(install)
            } else {
                install()
            }
            .expect("Failed to install wheel");
            state
                .warn_package_conflicts()
                .expect("Failed to check for package conflicts");
            black_box((environment, layout))
        },
        BatchSize::SmallInput,
    );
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
    bench_resolution(c, "resolve_warm_jupyter", manifest, false);
}

fn resolve_warm_jupyter_universal(c: &mut Criterion<WallTime>) {
    let manifest = Manifest::simple(vec![Requirement::from(
        uv_pep508::Requirement::from_str("jupyter==1.0.0").unwrap(),
    )]);
    bench_resolution(c, "resolve_warm_jupyter_universal", manifest, true);
}

fn resolve_warm_airflow(c: &mut Criterion<WallTime>) {
    let manifest = Manifest::simple(vec![
        Requirement::from(uv_pep508::Requirement::from_str("apache-airflow[all]==2.9.3").unwrap()),
        Requirement::from(
            uv_pep508::Requirement::from_str("apache-airflow-providers-apache-beam>3.0.0").unwrap(),
        ),
    ]);
    bench_resolution(c, "resolve_warm_airflow", manifest, false);
}

// This takes >5m to run in CodSpeed.
// fn resolve_warm_airflow_universal(c: &mut Criterion<WallTime>) {
//     let manifest = Manifest::simple(vec![
//         Requirement::from(uv_pep508::Requirement::from_str("apache-airflow[all]").unwrap()),
//         Requirement::from(
//             uv_pep508::Requirement::from_str("apache-airflow-providers-apache-beam>3.0.0").unwrap(),
//         ),
//     ]);
//     bench_resolution(c, "resolve_warm_airflow_universal", manifest, true);
// }

fn bench_resolution(c: &mut Criterion<WallTime>, name: &str, manifest: Manifest, universal: bool) {
    // Warm the cache once, outside the timer. Filtering on a wheel benchmark
    // should work offline without fetching packages for the resolver.
    let run = LazyCell::new(|| setup(manifest, universal));
    c.bench_function(name, |b| b.iter(LazyCell::force(&run)));
}

fn criterion_with_preview() -> Criterion<WallTime> {
    uv_preview::set(Preview::default())
        .expect("Global preview features should not have been initialized already");
    uv_preview::finalize().expect("Failed to finalize preview features");

    Criterion::default()
}

criterion_group! {
    name = uv;
    config = criterion_with_preview();
    targets =
        hash_sha256,
        hash_reader,
        unpack_sdist_many_files,
        unzip_wheel_many_files,
        prepare_wheel_many_files,
        install_wheel_many_files,
        nested_wheel,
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
        let build_isolation = BuildIsolation::default();
        let extra_build_requires = ExtraBuildRequires::default();
        let extra_build_variables = ExtraBuildVariables::default();
        let build_options = BuildOptions::default();
        let concurrency = Concurrency::default();
        let config_settings = ConfigSettings::default();
        let config_settings_package = PackageConfigSettings::default();
        let exclude_newer = ExcludeNewer::global(
            jiff::civil::date(2024, 9, 1)
                .to_zoned(jiff::tz::TimeZone::UTC)
                .unwrap()
                .timestamp()
                .into(),
        );
        let build_constraints = Constraints::default();
        let flat_index = FlatIndex::default();
        let hashes = HashStrategy::default();
        let state = SharedState::default();
        let index = InMemoryIndex::default();
        let index_locations = IndexLocations::default();
        let installed_packages = EmptyInstalledPackages;
        let options = OptionsBuilder::new()
            .exclude_newer(exclude_newer.clone())
            .build();
        let sources = NoSources::default();
        let dependency_metadata = DependencyMetadata::default();
        let conflicts = Conflicts::empty();
        let workspace_cache = WorkspaceCache::default();

        let python_requirement = if universal {
            PythonRequirement::from_requires_python(
                interpreter,
                RequiresPython::greater_than_equal_version(&Version::new([3, 11])),
            )
        } else {
            PythonRequirement::from_interpreter(interpreter)
        };

        let build_context = BuildDispatch::new(
            client,
            &cache,
            &build_constraints,
            interpreter,
            None,
            &index_locations,
            &flat_index,
            &dependency_metadata,
            state,
            IndexStrategy::default(),
            &config_settings,
            &config_settings_package,
            build_isolation,
            &extra_build_requires,
            &extra_build_variables,
            None,
            &build_options,
            &hashes,
            exclude_newer,
            sources,
            SourceTreeEditablePolicy::Project,
            workspace_cache,
            concurrency.clone(),
            Preview::default(),
        );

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
            &flat_index,
            &index,
            &hashes,
            &build_context,
            installed_packages,
            DistributionDatabase::new(
                client,
                &build_context,
                concurrency.downloads_semaphore.clone(),
            ),
        )?;

        Ok(resolver.resolve().await?)
    }
}
