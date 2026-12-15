//! Local inputs to the source distribution builder.

use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::Path;

use uv_cache::{Cache, CacheBucket, CacheShard, WheelCache};
use uv_cache_info::{CacheInfo, Timestamp};
use uv_distribution_filename::SourceDistExtension;
use uv_distribution_types::{BuildableSource, DirectorySourceUrl, ExpectedHashes};
use uv_redacted::SafeUrl;

use crate::error::Error;

/// A source tree whose install path resolved to a directory.
pub(super) struct LocalSourceTree<'a> {
    source: &'a BuildableSource<'a>,
    resource: &'a DirectorySourceUrl<'a>,
}

impl<'a> LocalSourceTree<'a> {
    pub(super) fn new(
        source: &'a BuildableSource<'a>,
        resource: &'a DirectorySourceUrl<'a>,
        hashes: &ExpectedHashes<'_>,
    ) -> Result<Self, Error> {
        if !hashes.is_empty() {
            return Err(Error::HashesNotSupportedSourceTree(source.to_string()));
        }
        if !source_metadata(resource.install_path, resource.url)?.is_dir() {
            return Err(Error::NotFound(resource.url.clone()));
        }
        Ok(Self { source, resource })
    }

    pub(super) fn source(&self) -> &BuildableSource<'a> {
        self.source
    }

    pub(super) fn path(&self) -> &Path {
        self.resource.install_path
    }

    pub(super) fn editable(&self) -> Option<bool> {
        self.resource.editable
    }

    pub(super) fn cache_shard(&self, cache: &Cache) -> CacheShard {
        let wheel_cache = if self.editable().unwrap_or(false) {
            WheelCache::Editable(self.resource.url)
        } else {
            WheelCache::Path(self.resource.url)
        };
        cache.shard(CacheBucket::SourceDistributions, wheel_cache.root())
    }
}

/// A source archive whose path resolved to a regular file.
pub(super) struct LocalSourceArchive<'a> {
    path: &'a Path,
    ext: SourceDistExtension,
    timestamp: Timestamp,
    size: u64,
}

impl<'a> LocalSourceArchive<'a> {
    pub(super) fn new(
        path: &'a Path,
        url: &SafeUrl,
        ext: SourceDistExtension,
    ) -> Result<Self, Error> {
        let metadata = source_metadata(path, url)?;
        if !metadata.is_file() {
            return Err(Error::NotFound(url.clone()));
        }
        Ok(Self {
            path,
            ext,
            timestamp: Timestamp::from_metadata(&metadata),
            size: metadata.len(),
        })
    }

    pub(super) fn path(&self) -> &Path {
        self.path
    }

    pub(super) fn ext(&self) -> SourceDistExtension {
        self.ext
    }

    pub(super) fn size(&self) -> u64 {
        self.size
    }

    pub(super) fn cache_info(&self) -> CacheInfo {
        CacheInfo::from_timestamp(self.timestamp)
    }
}

fn source_metadata(path: &Path, url: &SafeUrl) -> Result<Metadata, Error> {
    fs_err::metadata(path).map_err(|err| match err.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => Error::NotFound(url.clone()),
        _ => Error::SourceRead(err),
    })
}
