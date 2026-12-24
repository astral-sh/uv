//! Wall-time measurements on pinned, DEFLATE-compressed PyPI wheels.

use std::cell::LazyCell;
use std::convert::Infallible;
use std::hint::black_box;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use criterion::{BatchSize, BenchmarkId, Criterion};
use futures::stream;
use http_body_util::StreamBody;
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::time::{Instant, sleep, sleep_until};

use uv_cache::Cache;
use uv_client::{BaseClientBuilder, RegistryClient, RegistryClientBuilder};
use uv_configuration::ExcludeNewer;
use uv_distribution::DistributionDatabase;
use uv_distribution_filename::WheelFilename;
use uv_distribution_types::{
    ArchiveHashOptions, BuiltDist, DirectUrlBuiltDist, Dist, ExpectedHashes, HashOutput,
};
use uv_extract::hash::Hasher;
use uv_pep508::VerbatimUrl;
use uv_pypi_types::{HashAlgorithm, HashDigest};
use uv_python_interpreter::PythonEnvironment;

use super::is_codspeed_simulation;
use super::resolver::BuildSettings;

// Two small wheels straddling the 64 KiB ZIP end-record search window,
// a vendored Python tree, and a native package.
const WHEELS: &[(&str, &str)] = &[
    (
        "https://files.pythonhosted.org/packages/1e/db/4254e3eabe8020b458f1a747140d32277ec7a271daf1d235b70dc0b4e6e3/requests-2.32.5-py3-none-any.whl",
        "2462f94637a34fd532264295e186976db0f5d453d1cdd31473c85a6a161affb6",
    ),
    (
        "https://files.pythonhosted.org/packages/2a/39/e50c7c3a983047577ee07d2a9e53faf5a69493943ec3f6a384bdc792deb2/httpx-0.28.1-py3-none-any.whl",
        "d909fcccc110f8c7faf814ca82a9a4d816bc5a6dbfea25d6591d6985b8ba59ad",
    ),
    (
        "https://files.pythonhosted.org/packages/b7/3f/945ef7ab14dc4f9d7f40288d2df998d1837ee0888ec3659c813487572faa/pip-25.2-py3-none-any.whl",
        "6d67a2b4e7f14d8b31b8b52648866fa717f45a1eb70e83002f4331d07e953717",
    ),
    (
        "https://files.pythonhosted.org/packages/1d/0f/571b2c7a3833ae419fe69ff7b479a78d313581785203cc70a8db90121b9a/numpy-2.3.2-cp313-cp313-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
        "938065908d1d869c7d75d8ec45f735a034771c6ea07088867f713d1cd3bbbe4f",
    ),
];

fn fresh_client() -> (Cache, RegistryClient) {
    let cache = Cache::temp()
        .expect("temporary cache")
        .init_no_wait()
        .expect("initialize cache")
        .expect("exclusive cache");
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone())
        .build()
        .expect("registry client");
    (cache, client)
}

async fn fixture(
    client: &RegistryClient,
    url: &str,
    filename: &str,
    digest: &HashDigest,
) -> Result<(PathBuf, Bytes)> {
    let root = Path::new("../../.cache/bench-wheels");
    let path = root.join(filename);
    let cached = path.try_exists()?;
    let bytes = if cached {
        Bytes::from(fs_err::read(&path)?)
    } else {
        let url = VerbatimUrl::parse_url(url)?;
        client
            .uncached_client(url.raw())
            .get(url.raw().clone())
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?
    };
    let mut hasher = Hasher::from(HashAlgorithm::Sha256);
    hasher.update(&bytes);
    ensure!(
        &HashDigest::from(hasher) == digest,
        "Invalid SHA-256 for {filename}"
    );
    if !cached {
        fs_err::create_dir_all(root)?;
        let file = tempfile::NamedTempFile::new_in(root)?;
        fs_err::write(file.path(), &bytes)?;
        file.persist(&path)?;
    }
    Ok((path, bytes))
}

/// Repack pip's vendored sources with uv's build backend.
fn pip_source(wheel: &Path) -> Result<tempfile::TempDir> {
    let source = tempfile::tempdir()?;
    let src = source.path().join("src");
    fs_err::create_dir(&src)?;
    uv_extract::unzip(fs_err::File::open(wheel)?, &src)?;
    fs_err::write(
        source.path().join("pyproject.toml"),
        "[build-system]\nrequires = ['uv_build']\nbuild-backend = 'uv_build'\n\n\
         [project]\nname = 'pip'\nversion = '25.2'\n",
    )?;
    Ok(source)
}

/// Serve the same bytes for full and partial GETs. Paced responses model 20 ms
/// per request and 64 MiB/s per connection, independent of client backpressure.
async fn serve(bytes: Bytes) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let address = listener.local_addr().expect("loopback address");
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.expect("accept connection");
            socket.set_nodelay(true).expect("disable Nagle");
            let bytes = bytes.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| respond(request, bytes.clone()));
                // uv can drop the full response when the server ignores a range.
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(socket), service)
                    .await;
            });
        }
    });
    format!("http://{address}")
}

async fn respond(
    request: Request<Incoming>,
    mut bytes: Bytes,
) -> Result<Response<impl hyper::body::Body<Data = Bytes, Error = Infallible>>, Infallible> {
    let path = request.uri().path();
    let paced = path.contains("paced");
    let mut response = Response::builder();
    if !path.contains("ignored") {
        response = response.header(header::ACCEPT_RANGES, "bytes");
        if let Some(range) = request.headers().get(header::RANGE) {
            let (first, last) = range
                .to_str()
                .expect("ASCII range")
                .strip_prefix("bytes=")
                .expect("byte range")
                .split_once('-')
                .expect("range endpoints");
            let last: usize = last.parse().expect("range end");
            let (first, last) = if first.is_empty() {
                (bytes.len().saturating_sub(last), bytes.len() - 1)
            } else {
                (
                    first.parse().expect("range start"),
                    last.min(bytes.len() - 1),
                )
            };
            response = response.status(StatusCode::PARTIAL_CONTENT).header(
                header::CONTENT_RANGE,
                format!("bytes {first}-{last}/{}", bytes.len()),
            );
            bytes = bytes.slice(first..=last);
        }
    }
    if paced {
        sleep(Duration::from_millis(20)).await;
    }
    let length = bytes.len();
    let start = Instant::now();
    let chunks = stream::unfold(bytes, move |mut bytes| async move {
        if bytes.is_empty() {
            return None;
        }
        let chunk = bytes.split_to(bytes.len().min(128 * 1024));
        if paced {
            let elapsed = Duration::from_secs((length - bytes.len()) as u64) / (64 * 1024 * 1024);
            sleep_until(start + elapsed).await;
        }
        Some((Ok::<_, Infallible>(Frame::data(chunk)), bytes))
    });
    if !path.contains("chunked") {
        response = response.header(header::CONTENT_LENGTH, length);
    }
    Ok(response
        .body(StreamBody::new(chunks))
        .expect("wheel response"))
}

pub(super) fn wheel_archives(c: &mut Criterion) {
    if is_codspeed_simulation() {
        return;
    }

    let runtime = LazyCell::new(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Tokio runtime")
    });
    let fixture_client = LazyCell::new(fresh_client);
    let interpreter = LazyCell::new(|| {
        let (cache, _) = LazyCell::force(&fixture_client);
        PythonEnvironment::from_root("../../.venv", cache)
            .expect("benchmark interpreter")
            .into_interpreter()
    });
    let mut group = c.benchmark_group("wheel");
    group
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    for &(url, sha256) in WHEELS {
        let digest = HashDigest::new(HashAlgorithm::Sha256, sha256).expect("fixture digest");
        let basename = url.rsplit('/').next().expect("wheel name");
        let filename: WheelFilename = basename.parse().expect("wheel filename");
        let name = filename.name.as_str();
        // Criterion filters benchmarks before invoking their callbacks. Share each
        // selected fixture across warmup and samples, outside the timed loops.
        let wheel = LazyCell::new(|| {
            let (_, client) = LazyCell::force(&fixture_client);
            runtime
                .block_on(fixture(client, url, basename, &digest))
                .expect("Failed to prepare wheel fixture")
        });
        let open = |path: &Path| fs_err::File::open(path).expect("open wheel");
        let tempdir = || tempfile::tempdir().expect("output directory");

        group.bench_function(BenchmarkId::new("unzip", name), |b| {
            let (path, _) = LazyCell::force(&wheel);
            b.iter_batched(
                || (open(path), tempdir()),
                |(file, output)| {
                    let files = uv_extract::unzip(file, output.path()).expect("extract wheel");
                    (files, output)
                },
                BatchSize::PerIteration,
            );
        });
        group.bench_function(BenchmarkId::new("unzip_and_hash", name), |b| {
            let (path, _) = LazyCell::force(&wheel);
            b.iter_batched(
                || (open(path), tempdir()),
                |(file, output)| {
                    let files = uv_extract::unzip_and_hash(file, output.path())
                        .expect("hash wheel contents");
                    (files, output)
                },
                BatchSize::PerIteration,
            );
        });
        group.bench_function(BenchmarkId::new("metadata", name), |b| {
            let (path, _) = LazyCell::force(&wheel);
            b.iter(|| {
                uv_metadata::read_archive_metadata(&filename, BufReader::new(open(path)))
                    .expect("read metadata")
            });
        });

        if name == "pip" {
            let source = LazyCell::new(|| {
                let (path, _) = LazyCell::force(&wheel);
                pip_source(path).expect("Failed to prepare pip sources")
            });
            group.bench_function(BenchmarkId::new("build", name), |b| {
                let source = LazyCell::force(&source);
                b.iter_batched_ref(
                    tempdir,
                    |output| {
                        uv_build_backend::build_wheel(
                            source.path(),
                            output.path(),
                            None,
                            "0.0.0",
                            false,
                        )
                        .expect("build wheel")
                    },
                    BatchSize::PerIteration,
                );
            });
        }

        let origin = LazyCell::new(|| {
            let (_, bytes) = LazyCell::force(&wheel);
            runtime.block_on(serve(bytes.clone()))
        });
        for case in [
            "stream",
            "stream_ignored",
            "stream_paced",
            "stream_paced_ignored",
            "stream_paced_chunked",
            "metadata_http",
            "metadata_http_paced",
            "metadata_http_ignored",
        ] {
            group.bench_function(BenchmarkId::new(case, name), |b| {
                let runtime = LazyCell::force(&runtime);
                let origin = LazyCell::force(&origin);
                let interpreter = LazyCell::force(&interpreter);
                let tags = interpreter.tags().expect("platform tags");
                let url = VerbatimUrl::parse_url(format!("{origin}/{case}/{filename}"))
                    .expect("loopback URL");
                let dist = Dist::Built(BuiltDist::DirectUrl(DirectUrlBuiltDist {
                    filename: filename.clone(),
                    location: Box::new(url.raw().clone()),
                    url,
                    size: None,
                }));
                let settings = BuildSettings::default();
                b.iter_batched_ref(
                    fresh_client,
                    |(cache, client)| {
                        let context =
                            settings.context(client, cache, interpreter, ExcludeNewer::default());
                        let database = DistributionDatabase::new(
                            client,
                            &context,
                            settings.concurrency.downloads_semaphore.clone(),
                        );
                        if case.starts_with("metadata") {
                            let hashes = ArchiveHashOptions {
                                output: HashOutput::None,
                                expected: ExpectedHashes::none(),
                            };
                            let metadata = runtime
                                .block_on(database.get_or_build_wheel_metadata(&dist, hashes))
                                .expect("fetch metadata");
                            black_box(metadata);
                        } else {
                            let hashes = ExpectedHashes::all(std::slice::from_ref(&digest));
                            let wheel = runtime
                                .block_on(database.get_or_build_wheel(&dist, tags, hashes))
                                .expect("stream wheel");
                            black_box(wheel);
                        }
                    },
                    BatchSize::PerIteration,
                );
            });
        }
    }
    group.finish();
}
