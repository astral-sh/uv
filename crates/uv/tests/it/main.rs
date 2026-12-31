//! Miscellaneous integration tests for uv.

use uv_test::pypi_proxy;

mod auth;

mod disjoint_markers;

#[cfg(all(feature = "test-pypi", feature = "test-universal"))]
mod branching_urls;

#[cfg(all(
    feature = "test-python",
    feature = "test-pypi",
    feature = "test-ecosystem"
))]
mod ecosystem;

mod help;

mod network;

#[cfg(feature = "test-python")]
mod proxy_index;

#[cfg(feature = "test-pypi")]
mod publish;

mod requirements;

#[cfg(unix)]
mod resource_limits;

#[cfg(feature = "self-update")]
mod self_update;

#[cfg(not(windows))]
mod update_shell;

mod upgrade;

mod version;
