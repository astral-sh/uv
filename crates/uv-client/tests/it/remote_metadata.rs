use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use async_zip::base::read::mem::ZipFileReader;
use async_zip::base::write::ZipFileWriter;
use async_zip::error::ZipError;
use async_zip::{Compression, ZipEntryBuilder};
use reqwest::header::{
    ACCEPT_RANGES, AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, HeaderName, LOCATION, RANGE,
};
use serde_json::json;
use wiremock::matchers::{basic_auth, header, header_exists, header_regex, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

use uv_cache::{Cache, CacheBucket, Refresh, WheelCache};
use uv_cache_key::cache_digest;
use uv_client::{
    BaseClientBuilder, Connectivity, ErrorKind, MetadataRangeRequest, RegistryClientBuilder,
};
use uv_distribution_filename::WheelFilename;
use uv_distribution_types::{
    BuiltDist, DirectUrlBuiltDist, IndexCapabilities, IndexLocations, IndexUrl, RegistryBuiltDist,
    RegistryBuiltWheel, VerbatimFile,
};
use uv_git::GitResolver;
use uv_pep508::VerbatimUrl;
use uv_redacted::SafeUrl;

#[tokio::test]
async fn remote_metadata_with_and_without_cache() -> Result<()> {
    let server = MockServer::start().await;
    let wheel = fs_err::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    Mock::given(method("GET"))
        .and(path("/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(wheel, "application/octet-stream"))
        .mount(&server)
        .await;

    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache).build()?;

    // The first run is without cache (the tempdir is empty), the second has the cache from the
    // first run.
    for _ in 0..2 {
        let url = format!("{}/ok-1.0.0-py3-none-any.whl", server.uri());
        let filename = WheelFilename::from_str("ok-1.0.0-py3-none-any.whl")?;
        let dist = BuiltDist::DirectUrl(DirectUrlBuiltDist {
            filename,
            location: Box::new(SafeUrl::parse(&url)?),
            url: VerbatimUrl::from_str(&url)?,
            size: None,
        });
        let resolver = GitResolver::default();
        let capabilities = IndexCapabilities::default();
        let metadata = client
            .wheel_metadata(&dist, &resolver, &capabilities, None)
            .await?;
        assert_eq!(metadata.version.to_string(), "1.0.0");
    }

    Ok(())
}

const EXAMPLE_SHA256: &str = "d7e80efb1f8ac03853ceeae46ac39510a7e8f53d885a576d41f37f9ac878bb70";
const EXAMPLE_METADATA: &str = "Metadata-Version: 2.1\nName: example\nVersion: 1.0\n\n";

/// A wheel filename can remain the same when an index moves its artifact URL.
#[tokio::test]
async fn stale_wheel_metadata_revalidates_each_url() -> Result<()> {
    let server = MockServer::start().await;
    let filename = "example-1.0-py3-none-any.whl";
    for (path_prefix, etag) in [("a", "\"a\""), ("b", "\"b\"")] {
        let metadata_path = format!("/{path_prefix}/{filename}.metadata");
        Mock::given(method("GET"))
            .and(path(metadata_path.clone()))
            .and(header("if-none-match", etag))
            .respond_with(
                ResponseTemplate::new(304)
                    .insert_header("cache-control", "max-age=0")
                    .insert_header("etag", etag),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(metadata_path))
            .and(|request: &Request| !request.headers.contains_key("if-none-match"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "max-age=0")
                    .insert_header("etag", etag)
                    .set_body_string(EXAMPLE_METADATA),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache).build()?;
    let git = GitResolver::default();
    let capabilities = IndexCapabilities::default();
    let first = registry_wheel_at(
        &server,
        filename,
        &format!("a/{filename}"),
        Some(EXAMPLE_SHA256),
    )?;
    let second = registry_wheel_at(
        &server,
        filename,
        &format!("b/{filename}"),
        Some(EXAMPLE_SHA256),
    )?;

    client
        .wheel_metadata(&first, &git, &capabilities, None)
        .await?;
    client
        .wheel_metadata(&second, &git, &capabilities, None)
        .await?;
    client
        .wheel_metadata(&first, &git, &capabilities, None)
        .await?;
    client
        .wheel_metadata(&second, &git, &capabilities, None)
        .await?;

    server.verify().await;

    Ok(())
}

/// Refreshing reused metadata fetches it from the selected wheel's URL.
#[tokio::test]
async fn refresh_does_not_use_cached_peer() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/example-1.0-py3-none-manylinux_2_17_x86_64.whl.metadata",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "max-age=3600, immutable")
                .insert_header("etag", "\"linux\"")
                .set_body_string(EXAMPLE_METADATA),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/example-1.0-py3-none-win_amd64.whl.metadata"))
        .respond_with(|request: &Request| {
            assert!(!request.headers.contains_key("if-none-match"));
            ResponseTemplate::new(200).set_body_string(EXAMPLE_METADATA)
        })
        .expect(1)
        .mount(&server)
        .await;

    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone()).build()?;
    let git = GitResolver::default();
    let capabilities = IndexCapabilities::default();

    let linux = registry_wheel(
        &server,
        "example-1.0-py3-none-manylinux_2_17_x86_64.whl",
        Some(EXAMPLE_SHA256),
    )?;
    client
        .wheel_metadata(&linux, &git, &capabilities, None)
        .await?;

    let windows = registry_wheel(
        &server,
        "example-1.0-py3-none-win_amd64.whl",
        Some(EXAMPLE_SHA256),
    )?;
    client
        .wheel_metadata(&windows, &git, &capabilities, None)
        .await?;

    let client = RegistryClientBuilder::new(
        BaseClientBuilder::default(),
        cache.with_refresh(Refresh::from_args(Some(true), Vec::new())),
    )
    .build()?;
    let metadata = client
        .wheel_metadata(&windows, &git, &capabilities, None)
        .await?;

    assert_eq!(metadata.version.to_string(), "1.0");
    server.verify().await;
    Ok(())
}

/// Wheels with the same metadata hash need only one download, including on a later offline run.
#[tokio::test]
async fn reuse_cached_wheel_metadata() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "max-age=3600")
                .set_body_string(EXAMPLE_METADATA),
        )
        .expect(1)
        .mount(&server)
        .await;

    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone()).build()?;
    let git = GitResolver::default();
    let capabilities = IndexCapabilities::default();
    let linux_filename = "example-1.0-py3-none-manylinux_2_17_x86_64.whl";
    let linux = registry_wheel(&server, linux_filename, Some(EXAMPLE_SHA256))?;
    let windows = registry_wheel(
        &server,
        "example-1.0-py3-none-win_amd64.whl",
        Some(EXAMPLE_SHA256),
    )?;

    client
        .wheel_metadata(&linux, &git, &capabilities, None)
        .await?;
    let metadata = client
        .wheel_metadata(&windows, &git, &capabilities, None)
        .await?;
    assert_eq!(metadata.version.to_string(), "1.0");

    // The reused entry remains usable after removing the wheel that supplied it.
    let index = IndexUrl::from_str(&format!("{}/", server.uri()))?;
    let url = SafeUrl::parse(&format!("{}/{linux_filename}.metadata", server.uri()))?;
    let linux_entry = cache.entry(
        CacheBucket::Wheels,
        WheelCache::Index(&index)
            .wheel_dir("example")
            .join(format!("metadata-sha256-{EXAMPLE_SHA256}")),
        format!("{}.msgpack", cache_digest(&url)),
    );
    fs_err::remove_file(linux_entry.path())?;

    let offline = RegistryClientBuilder::new(
        BaseClientBuilder::default().connectivity(Connectivity::Offline),
        cache,
    )
    .build()?;
    let metadata = offline
        .wheel_metadata(&windows, &git, &capabilities, None)
        .await?;
    assert_eq!(metadata.version.to_string(), "1.0");
    server.verify().await;
    Ok(())
}

/// Offline runs can still use a filename-keyed sidecar cached by an older uv.
#[tokio::test]
async fn offline_reuses_filename_keyed_wheel_metadata() -> Result<()> {
    let server = MockServer::start().await;
    let filename = "example-1.0-py3-none-any.whl";
    Mock::given(method("GET"))
        .and(path("/example-1.0-py3-none-any.whl.metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_string(EXAMPLE_METADATA))
        .expect(1)
        .mount(&server)
        .await;

    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone()).build()?;
    let git = GitResolver::default();
    let capabilities = IndexCapabilities::default();

    // Without a hash, uv writes the same cache entry as older versions.
    let wheel = registry_wheel(&server, filename, None)?;
    client
        .wheel_metadata(&wheel, &git, &capabilities, None)
        .await?;

    let offline = RegistryClientBuilder::new(
        BaseClientBuilder::default().connectivity(Connectivity::Offline),
        cache,
    )
    .build()?;
    let wheel = registry_wheel(&server, filename, Some(EXAMPLE_SHA256))?;
    let metadata = offline
        .wheel_metadata(&wheel, &git, &capabilities, None)
        .await?;

    assert_eq!(metadata.version.to_string(), "1.0");
    server.verify().await;
    Ok(())
}

/// The same URL must be fetched and verified again if the index advertises a new digest.
#[tokio::test]
async fn changed_wheel_metadata_digest_misses_the_cache() -> Result<()> {
    let server = MockServer::start().await;
    let filename = "example-1.0-py3-none-any.whl";
    Mock::given(method("GET"))
        .and(path("/example-1.0-py3-none-any.whl.metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "max-age=3600")
                .set_body_string(EXAMPLE_METADATA),
        )
        .expect(2)
        .mount(&server)
        .await;

    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache).build()?;
    let git = GitResolver::default();
    let capabilities = IndexCapabilities::default();

    let wheel = registry_wheel(&server, filename, Some(EXAMPLE_SHA256))?;
    client
        .wheel_metadata(&wheel, &git, &capabilities, None)
        .await?;

    let wheel = registry_wheel(
        &server,
        filename,
        Some("2f2a4dd66fb9bfe5fb6a2f2e366ae85a730c75c5bfe5325167d0b86f820d8d00"),
    )?;
    let error = client
        .wheel_metadata(&wheel, &git, &capabilities, None)
        .await
        .expect_err("the server still serves the previous metadata");

    assert!(matches!(
        error.kind(),
        ErrorKind::MetadataHashMismatch { .. }
    ));
    server.verify().await;
    Ok(())
}

/// An offline client can be configured differently from the client that populated its cache.
#[tokio::test]
async fn offline_reuses_digest_entry_after_cache_override() -> Result<()> {
    let server = MockServer::start().await;
    let filename = "example-1.0-py3-none-any.whl";
    Mock::given(method("GET"))
        .and(path("/example-1.0-py3-none-any.whl.metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "max-age=3600")
                .set_body_string(EXAMPLE_METADATA),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache.clone()).build()?;
    let git = GitResolver::default();
    let capabilities = IndexCapabilities::default();
    let wheel = registry_wheel(&server, filename, Some(EXAMPLE_SHA256))?;
    client
        .wheel_metadata(&wheel, &git, &capabilities, None)
        .await?;

    let index = serde_json::from_value(json!({
        "url": format!("{}/", server.uri()),
        "cache-control": {"files": "max-age=0"},
    }))?;
    let locations = IndexLocations::new(vec![index], Vec::new(), Vec::new(), false)?;
    let offline = RegistryClientBuilder::new(
        BaseClientBuilder::default().connectivity(Connectivity::Offline),
        cache,
    )
    .index_locations(locations)
    .build()?;
    let metadata = offline
        .wheel_metadata(&wheel, &git, &capabilities, None)
        .await?;

    assert_eq!(metadata.version.to_string(), "1.0");
    server.verify().await;

    Ok(())
}

fn registry_wheel(
    server: &MockServer,
    filename: &str,
    metadata_sha256: Option<&str>,
) -> Result<BuiltDist> {
    registry_wheel_at(server, filename, filename, metadata_sha256)
}

fn registry_wheel_at(
    server: &MockServer,
    filename: &str,
    location: &str,
    metadata_sha256: Option<&str>,
) -> Result<BuiltDist> {
    let base = format!("{}/", server.uri());
    let core_metadata = match metadata_sha256 {
        Some(sha256) => json!({"sha256": sha256}),
        None => json!(true),
    };
    let file = serde_json::from_value(json!({
        "filename": filename,
        "url": location,
        "hashes": {},
        "core-metadata": core_metadata,
    }))?;
    let wheel = RegistryBuiltWheel {
        filename: WheelFilename::from_str(filename)?,
        index: IndexUrl::from_str(&base)?,
        file: Box::new(VerbatimFile::try_from_pypi(file, &base.into())?.assume_canonical()),
        size_is_authoritative: false,
    };
    Ok(BuiltDist::Registry(RegistryBuiltDist {
        wheels: vec![wheel],
        best_wheel_index: 0,
        sdist: None,
    }))
}

#[tokio::test]
async fn remote_metadata_requires_range_requests() -> Result<()> {
    let server = MockServer::start().await;
    let wheel = fs_err::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    Mock::given(method("GET"))
        .and(path("/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(wheel, "application/octet-stream"))
        .mount(&server)
        .await;

    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(
        BaseClientBuilder::default().metadata_range_request(MetadataRangeRequest::Require),
        cache,
    )
    .build()?;

    let url = format!("{}/ok-1.0.0-py3-none-any.whl", server.uri());
    let filename = WheelFilename::from_str("ok-1.0.0-py3-none-any.whl")?;
    let dist = BuiltDist::DirectUrl(DirectUrlBuiltDist {
        filename,
        location: Box::new(SafeUrl::parse(&url)?),
        url: VerbatimUrl::from_str(&url)?,
        size: None,
    });
    let resolver = GitResolver::default();
    let capabilities = IndexCapabilities::default();
    let error = client
        .wheel_metadata(&dist, &resolver, &capabilities, None)
        .await
        .expect_err("range requests should be required");

    insta::assert_snapshot!(
        error.to_string().replace(&server.uri(), "[HOST]"),
        @"Wheel metadata range requests are required, but not supported for: [HOST]/ok-1.0.0-py3-none-any.whl"
    );

    Ok(())
}

/// Covers same-origin redirect semantics and credential propagation.
#[tokio::test]
async fn remote_metadata_redirect_same_origin() -> Result<()> {
    let server = MockServer::start().await;
    let wheel = wheel()?;
    let wheel_len = wheel.len();

    // The initial metadata probe should authenticate to the source and receive a redirect.
    Mock::given(method("HEAD"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .respond_with(
            ResponseTemplate::new(303)
                .insert_header(LOCATION, format!("{}/head-wheel", server.uri())),
        )
        .expect(1)
        .named("HEAD request to the redirecting wheel URL")
        .mount(&server)
        .await;
    // The range reader should retry the source with an authenticated range request.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(
            ResponseTemplate::new(303)
                .insert_header(LOCATION, format!("{}/head-wheel", server.uri())),
        )
        .expect(1)
        .named("ranged GET request to the redirecting wheel URL")
        .mount(&server)
        .await;
    // A streaming retry should be sent to the source when the range request cannot be used.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_missing(RANGE))
        .respond_with(
            ResponseTemplate::new(303)
                .insert_header(LOCATION, format!("{}/head-wheel", server.uri())),
        )
        .expect(1)
        .named("streaming fallback GET request to the redirecting wheel URL")
        .mount(&server)
        .await;
    // The redirected `HEAD` request should retain credentials on the same origin.
    Mock::given(method("HEAD"))
        .and(path("/head-wheel"))
        .and(basic_auth("source-user", "source-password"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, wheel_len.to_string()),
        )
        .expect(1)
        .named("HEAD request to the same-origin redirect target")
        .mount(&server)
        .await;
    let ranged_wheel = wheel.clone();
    // The range request should not be sent to the redirect target.
    Mock::given(method("GET"))
        .and(path("/head-wheel"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(move |request: &Request| wheel_range_response(request, &ranged_wheel))
        .expect(0)
        .named("ranged GET request to the same-origin redirect target")
        .mount(&server)
        .await;
    // The streaming retry should follow the redirect with the source credentials intact.
    Mock::given(method("GET"))
        .and(path("/head-wheel"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(200).set_body_raw(wheel, "application/octet-stream"))
        .expect(1)
        .named("streaming GET request to the same-origin redirect target")
        .mount(&server)
        .await;

    assert_wheel_metadata_readable(&server).await?;

    Ok(())
}

/// Models registries that redirect wheels to another artifact origin, such as Azure Artifacts
/// redirecting to `vsblob.vsassets.io` or Gemfury and pypicloud redirecting to Amazon S3. The source
/// `Authorization` header must not be forwarded to the artifact host.
#[tokio::test]
async fn remote_metadata_redirect_cross_origin() -> Result<()> {
    let source_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    let wheel = wheel()?;
    let wheel_len = wheel.len();
    let target = format!("{}/head-wheel", target_server.uri());

    // The initial metadata probe should authenticate to the source and receive a redirect.
    Mock::given(method("HEAD"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, target.clone()))
        .expect(1)
        .named("HEAD request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // The range reader should retry the source with an authenticated range request.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, target.clone()))
        .expect(1)
        .named("ranged GET request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // A streaming retry should be sent to the source when the range request cannot be used.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, target))
        .expect(1)
        .named("streaming fallback GET request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // The redirected `HEAD` request should omit the source credentials on the new origin.
    Mock::given(method("HEAD"))
        .and(path("/head-wheel"))
        .and(header_missing(AUTHORIZATION))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, wheel_len.to_string()),
        )
        .expect(1)
        .named("unauthenticated HEAD request to the cross-origin redirect target")
        .mount(&target_server)
        .await;
    let ranged_wheel = wheel.clone();
    // The range request should not be sent to the cross-origin redirect target.
    Mock::given(method("GET"))
        .and(path("/head-wheel"))
        .and(header_missing(AUTHORIZATION))
        .and(header_exists(RANGE.as_str()))
        .respond_with(move |request: &Request| wheel_range_response(request, &ranged_wheel))
        .expect(0)
        .named("unauthenticated ranged GET request to the cross-origin redirect target")
        .mount(&target_server)
        .await;
    // The streaming retry should follow the redirect without forwarding source credentials.
    Mock::given(method("GET"))
        .and(path("/head-wheel"))
        .and(header_missing(AUTHORIZATION))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(200).set_body_raw(wheel, "application/octet-stream"))
        .expect(1)
        .named("unauthenticated streaming GET request to the cross-origin redirect target")
        .mount(&target_server)
        .await;

    assert_wheel_metadata_readable(&source_server).await?;

    Ok(())
}

/// Models registries that issue method-specific signed redirects, such as Gemfury and pypicloud
/// backed by Amazon S3 (astral-sh/uv#2025 and astral-sh/uv#3255) and the public Microsoft package
/// feed backed by Azure Artifacts (astral-sh/uv#21347).
#[tokio::test]
async fn remote_metadata_redirect_method_specific_target() -> Result<()> {
    let source_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    // Separate the metadata from the central directory so reading it requires multiple ranges.
    let mut writer = ZipFileWriter::new(Vec::new());
    writer
        .write_entry_whole(
            ZipEntryBuilder::new("ok-1.0.0.dist-info/METADATA".into(), Compression::Stored),
            b"Metadata-Version: 2.1\nName: ok\nVersion: 1.0.0\n",
        )
        .await?;
    writer
        .write_entry_whole(
            ZipEntryBuilder::new("padding".into(), Compression::Stored),
            &[0; 32_768],
        )
        .await?;
    let wheel = writer.close().await?;
    let wheel_len = wheel.len();
    let head_target = authenticated_url(
        &target_server.uri(),
        "/head-wheel",
        "head-user",
        "head-password",
    )?;
    let get_target = authenticated_url(
        &target_server.uri(),
        "/get-wheel",
        "get-user",
        "get-password",
    )?;

    // The initial authenticated probe should receive the signed `HEAD` target.
    Mock::given(method("HEAD"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, head_target))
        .expect(1)
        .named("HEAD request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // The authenticated range request should receive the distinct signed `GET` target.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, get_target.clone()))
        .expect(1)
        .named("ranged GET request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // The streaming retry should receive the same signed `GET` target.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, get_target))
        .expect(1)
        .named("streaming fallback GET request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // The redirected probe should use the credentials embedded in the signed `HEAD` target.
    Mock::given(method("HEAD"))
        .and(path("/head-wheel"))
        .and(basic_auth("head-user", "head-password"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, wheel_len.to_string()),
        )
        .expect(1)
        .named("HEAD request to the method-specific HEAD redirect target")
        .mount(&target_server)
        .await;
    let ranged_wheel = wheel.clone();
    // The range request should not be sent to the signed `GET` target.
    Mock::given(method("GET"))
        .and(path("/get-wheel"))
        .and(basic_auth("get-user", "get-password"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(move |request: &Request| wheel_range_response(request, &ranged_wheel))
        .expect(0)
        .named("ranged GET request to the method-specific GET redirect target")
        .mount(&target_server)
        .await;
    // The streaming retry should use the credentials embedded in the signed `GET` target.
    Mock::given(method("GET"))
        .and(path("/get-wheel"))
        .and(basic_auth("get-user", "get-password"))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(200).set_body_raw(wheel, "application/octet-stream"))
        .expect(1)
        .named("streaming GET request to the method-specific GET redirect target")
        .mount(&target_server)
        .await;
    // A `GET` request should not reuse the signed `HEAD` target.
    Mock::given(method("GET"))
        .and(path("/head-wheel"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .named("GET request must not reuse the HEAD redirect target")
        .mount(&target_server)
        .await;
    // A `HEAD` request should not reuse the signed `GET` target.
    Mock::given(method("HEAD"))
        .and(path("/get-wheel"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .named("HEAD request must not reuse the GET redirect target")
        .mount(&target_server)
        .await;

    assert_wheel_metadata_readable(&source_server).await?;

    Ok(())
}

/// Some servers support bounded ranges but reject suffix ranges. Wheel metadata should be read with
/// a bounded range request, without attempting a suffix range or streaming fallback.
#[tokio::test]
async fn remote_metadata_bounded_ranges() -> Result<()> {
    let server = MockServer::start().await;
    let wheel = wheel()?;
    // The initial `HEAD` response should advertise bounded range support and the artifact length.
    Mock::given(method("HEAD"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, wheel.len().to_string()),
        )
        .expect(1)
        .mount(&server)
        .await;
    // The metadata should be read with a bounded range request.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_regex(RANGE.as_str(), "^bytes=[0-9]+-[0-9]+$"))
        .respond_with(move |request: &Request| wheel_range_response(request, &wheel))
        .expect(1)
        .named("bounded range request")
        .mount(&server)
        .await;
    // A suffix range request should not be sent when bounded ranges are supported.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(header_regex(RANGE.as_str(), "^bytes=-"))
        .respond_with(ResponseTemplate::new(416))
        .expect(0)
        .named("unsupported suffix range request")
        .mount(&server)
        .await;
    // A streaming fallback should not be needed when the bounded range request succeeds.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .named("unnecessary streaming fallback")
        .mount(&server)
        .await;

    assert_wheel_metadata_readable(&server).await
}

#[tokio::test]
async fn remote_metadata_rejects_overflowing_zip64_size() -> Result<()> {
    let metadata_path = "ok-1.0.0.dist-info/METADATA";
    let mut writer = ZipFileWriter::new(Vec::new());
    writer
        .write_entry_whole(
            ZipEntryBuilder::new(metadata_path.into(), Compression::Stored),
            b"Metadata-Version: 2.1\nName: ok\nVersion: 1.0.0\n",
        )
        .await?;
    let mut wheel = writer.close().await?;

    // Add a ZIP64 compressed size to the central directory, leaving the real local header intact.
    let end = wheel.len() - 22;
    assert_eq!(&wheel[end..end + 4], b"PK\x05\x06");
    let directory = u32::from_le_bytes(wheel[end + 16..end + 20].try_into()?) as usize;
    let directory_size = u32::from_le_bytes(wheel[end + 12..end + 16].try_into()?);
    let extra = directory + 46 + metadata_path.len();
    assert_eq!(&wheel[directory..directory + 4], b"PK\x01\x02");
    assert_eq!(&wheel[directory + 30..directory + 32], &[0, 0]);
    assert_eq!(&wheel[directory + 46..extra], metadata_path.as_bytes());
    wheel[directory + 20..directory + 24].copy_from_slice(&u32::MAX.to_le_bytes());
    wheel[directory + 30..directory + 32].copy_from_slice(&12u16.to_le_bytes());
    wheel.splice(
        extra..extra,
        [1, 0, 8, 0].into_iter().chain(u64::MAX.to_le_bytes()),
    );
    let end = end + 12;
    wheel[end + 12..end + 16].copy_from_slice(&(directory_size + 12).to_le_bytes());

    let archive = ZipFileReader::new(wheel.clone()).await?;
    assert_eq!(archive.file().entries().len(), 1);
    assert_eq!(archive.file().entries()[0].compressed_size(), u64::MAX);

    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/artifact"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, wheel.len().to_string()),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(move |request: &Request| wheel_range_response(request, &wheel))
        .expect(1)
        .mount(&server)
        .await;

    let error = assert_wheel_metadata_readable(&server)
        .await
        .expect_err("the overflowing entry size should be rejected");
    let Some(ZipError::InvalidEntryDataRange) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ZipError>())
    else {
        return Err(error.context("expected an invalid ZIP entry data range"));
    };
    Ok(())
}

/// A redirect target may reject range requests while allowing a full download. The range request
/// should not reach the target; metadata should be read after retrying the source without a `Range`
/// header.
#[tokio::test]
async fn remote_metadata_redirect_range_forbidden() -> Result<()> {
    let source_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    let wheel = wheel()?;
    let target = format!("{}/wheel", target_server.uri());
    // The initial metadata probe should authenticate to the source and receive a redirect.
    Mock::given(method("HEAD"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, target.clone()))
        .expect(1)
        .mount(&source_server)
        .await;
    // The range reader should retry the source with an authenticated range request.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_exists(RANGE.as_str()))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, target.clone()))
        .expect(1)
        .named("ranged GET request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // A streaming retry should be sent to the source when the range request cannot be used.
    Mock::given(method("GET"))
        .and(path("/artifact"))
        .and(basic_auth("source-user", "source-password"))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(303).insert_header(LOCATION, target))
        .expect(1)
        .named("streaming fallback GET request to the redirecting wheel URL")
        .mount(&source_server)
        .await;
    // The redirected `HEAD` request should omit the source credentials, and its response should
    // advertise range support.
    Mock::given(method("HEAD"))
        .and(path("/wheel"))
        .and(header_missing(AUTHORIZATION))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(ACCEPT_RANGES, "bytes")
                .insert_header(CONTENT_LENGTH, wheel.len().to_string()),
        )
        .expect(1)
        .mount(&target_server)
        .await;
    // The range request should not be sent to the redirect target.
    Mock::given(method("GET"))
        .and(path("/wheel"))
        .and(header_missing(AUTHORIZATION))
        .and(header_exists(RANGE.as_str()))
        .respond_with(ResponseTemplate::new(403))
        .expect(0)
        .named("forbidden range request to the redirect target")
        .mount(&target_server)
        .await;
    // The streaming retry should follow the redirect without forwarding source credentials.
    Mock::given(method("GET"))
        .and(path("/wheel"))
        .and(header_missing(AUTHORIZATION))
        .and(header_missing(RANGE))
        .respond_with(ResponseTemplate::new(200).set_body_raw(wheel, "application/octet-stream"))
        .expect(1)
        .named("streaming GET request to the redirect target")
        .mount(&target_server)
        .await;

    assert_wheel_metadata_readable(&source_server).await
}

#[derive(Debug)]
struct HeaderMissing(HeaderName);

impl Match for HeaderMissing {
    fn matches(&self, request: &Request) -> bool {
        !request.headers.contains_key(&self.0)
    }
}

/// Matches requests that omit a header, complementing Wiremock's `header_exists` matcher.
fn header_missing(header: HeaderName) -> HeaderMissing {
    HeaderMissing(header)
}

/// Loads the wheel fixture served by each redirect target.
fn wheel() -> Result<Vec<u8>> {
    Ok(fs_err::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/links/ok-1.0.0-py3-none-any.whl"),
    )?)
}

/// Reads wheel metadata through the authenticated source URL shared by each redirect scenario.
async fn assert_wheel_metadata_readable(source_server: &MockServer) -> Result<()> {
    let cache = Cache::temp()?.init().await?;
    let client = RegistryClientBuilder::new(BaseClientBuilder::default(), cache).build()?;
    let url = authenticated_url(
        &source_server.uri(),
        "/artifact",
        "source-user",
        "source-password",
    )?;
    let dist = BuiltDist::DirectUrl(DirectUrlBuiltDist {
        filename: WheelFilename::from_str("ok-1.0.0-py3-none-any.whl")?,
        location: Box::new(SafeUrl::parse(&url)?),
        url: VerbatimUrl::from_str(&url)?,
        size: None,
    });
    let metadata = client
        .wheel_metadata(
            &dist,
            &GitResolver::default(),
            &IndexCapabilities::default(),
            None,
        )
        .await?;
    assert_eq!(metadata.version.to_string(), "1.0.0");
    Ok(())
}

/// Adds Basic authentication credentials to a Wiremock server URL.
fn authenticated_url(base: &str, path: &str, username: &str, password: &str) -> Result<String> {
    Ok(format!(
        "http://{username}:{password}@{}{path}",
        base.strip_prefix("http://")
            .context("mock server URL should use HTTP")?
    ))
}

/// Serves a byte range from the wheel fixture, as an artifact host would.
fn wheel_range_response(request: &Request, wheel: &[u8]) -> ResponseTemplate {
    let Some((start, end)) = request
        .headers
        .get(RANGE)
        .and_then(|range| range.to_str().ok())
        .and_then(|range| parse_byte_range(range, wheel.len()))
    else {
        return ResponseTemplate::new(416)
            .insert_header(ACCEPT_RANGES, "bytes")
            .insert_header(CONTENT_RANGE, format!("bytes */{}", wheel.len()));
    };
    ResponseTemplate::new(206)
        .insert_header(ACCEPT_RANGES, "bytes")
        .insert_header(
            CONTENT_RANGE,
            format!("bytes {start}-{end}/{}", wheel.len()),
        )
        .set_body_raw(wheel[start..=end].to_vec(), "application/octet-stream")
}

/// Parses the single byte-range forms emitted by the range reader.
fn parse_byte_range(range: &str, length: usize) -> Option<(usize, usize)> {
    let range = range.strip_prefix("bytes=")?;
    let (start, end) = range.split_once('-')?;

    if start.is_empty() {
        let suffix = end.parse::<usize>().ok()?;
        return (suffix > 0 && length > 0).then(|| (length.saturating_sub(suffix), length - 1));
    }

    let start = start.parse::<usize>().ok()?;
    if start >= length {
        return None;
    }
    let end = if end.is_empty() {
        length - 1
    } else {
        end.parse::<usize>().ok()?.min(length - 1)
    };
    (start <= end).then_some((start, end))
}
