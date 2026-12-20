use std::{io::Write, process::Stdio};
use tokio::process::Command;
use tracing::{debug, instrument, trace, warn};
use uv_redacted::SafeUrl;
use uv_warnings::{warn_user_once, warn_user_once_with_chain};

use crate::credentials::Credentials;

/// Service name prefix for storing credentials in a keyring.
static UV_SERVICE_PREFIX: &str = "uv:";

/// A backend for retrieving credentials from a keyring.
///
/// See pip's implementation for reference
/// <https://github.com/pypa/pip/blob/ae5fff36b0aad6e5e0037884927eaa29163c0611/src/pip/_internal/network/auth.py#L102>
#[derive(Debug)]
pub struct KeyringProvider {
    backend: KeyringProviderBackend,
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Keyring(#[from] uv_keyring::Error),

    #[error("The '{0}' keyring provider does not support storing credentials")]
    StoreUnsupported(&'static str),

    #[error("The '{0}' keyring provider does not support removing credentials")]
    RemoveUnsupported(&'static str),
}

#[derive(Debug)]
enum KeyringProviderBackend {
    /// Use a native system keyring integration for credentials.
    Native,
    /// Use the external `keyring` command for credentials.
    Subprocess,
    #[cfg(test)]
    Dummy(Vec<(String, &'static str, &'static str)>),
}

impl KeyringProviderBackend {
    fn name(&self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Subprocess => "subprocess",
            #[cfg(test)]
            Self::Dummy(_) => "dummy",
        }
    }
}

impl std::fmt::Display for KeyringProviderBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl KeyringProvider {
    /// Create a new [`KeyringProvider::Native`].
    pub(crate) fn native() -> Self {
        Self {
            backend: KeyringProviderBackend::Native,
        }
    }

    /// Create a new [`KeyringProvider::Subprocess`].
    pub fn subprocess() -> Self {
        Self {
            backend: KeyringProviderBackend::Subprocess,
        }
    }

    /// Store credentials for the given [`SafeUrl`] to the keyring.
    ///
    /// Only the native keyring provider is supported at this time.
    #[instrument(skip_all, fields(url = % url.to_string(), username))]
    pub async fn store(&self, url: &SafeUrl, credentials: &Credentials) -> Result<bool, Error> {
        let Some(username) = credentials.username() else {
            trace!("Unable to store credentials in keyring for `{url}` due to missing username");
            return Ok(false);
        };
        let Some(password) = credentials.password() else {
            trace!("Unable to store credentials in keyring for `{url}` due to missing password");
            return Ok(false);
        };

        // Ensure we strip credentials from the URL before storing
        let url = url.without_credentials();

        // If there's no path, we'll perform a host-level login
        let target = if let Some(host) = url.host_str().filter(|_| !url.path().is_empty()) {
            let mut target = String::new();
            if url.scheme() != "https" {
                target.push_str(url.scheme());
                target.push_str("://");
            }
            target.push_str(host);
            if let Some(port) = url.port() {
                target.push(':');
                target.push_str(&port.to_string());
            }
            target
        } else {
            url.as_str().to_owned()
        };

        match &self.backend {
            KeyringProviderBackend::Native => {
                self.store_native(&target, username, password).await?;
                Ok(true)
            }
            KeyringProviderBackend::Subprocess => Err(Error::StoreUnsupported(self.backend.name())),
            #[cfg(test)]
            KeyringProviderBackend::Dummy(_) => Err(Error::StoreUnsupported(self.backend.name())),
        }
    }

    /// Store credentials to the system keyring.
    #[instrument(skip_all, fields(service = ?service, username = ?username))]
    async fn store_native(
        &self,
        service: &str,
        username: &str,
        password: &str,
    ) -> Result<(), Error> {
        let prefixed_service = format!("{UV_SERVICE_PREFIX}{service}");
        let entry = uv_keyring::Entry::new(&prefixed_service, username)?;
        entry.set_password(password).await?;
        Ok(())
    }

    /// Remove credentials for the given [`SafeUrl`] and username from the keyring.
    ///
    /// Only the native keyring provider is supported at this time.
    #[instrument(skip_all, fields(url = % url.to_string(), username))]
    pub async fn remove(&self, url: &SafeUrl, username: &str) -> Result<(), Error> {
        // Ensure we strip credentials from the URL before storing
        let url = url.without_credentials();

        // If there's no path, we'll perform a host-level login
        let target = if let Some(host) = url.host_str().filter(|_| !url.path().is_empty()) {
            let mut target = String::new();
            if url.scheme() != "https" {
                target.push_str(url.scheme());
                target.push_str("://");
            }
            target.push_str(host);
            if let Some(port) = url.port() {
                target.push(':');
                target.push_str(&port.to_string());
            }
            target
        } else {
            url.as_str().to_owned()
        };

        match &self.backend {
            KeyringProviderBackend::Native => {
                self.remove_native(&target, username).await?;
                Ok(())
            }
            KeyringProviderBackend::Subprocess => {
                Err(Error::RemoveUnsupported(self.backend.name()))
            }
            #[cfg(test)]
            KeyringProviderBackend::Dummy(_) => Err(Error::RemoveUnsupported(self.backend.name())),
        }
    }

    /// Remove credentials from the system keyring for the given `service_name`/`username`
    /// pair.
    #[instrument(skip(self))]
    async fn remove_native(
        &self,
        service_name: &str,
        username: &str,
    ) -> Result<(), uv_keyring::Error> {
        let prefixed_service = format!("{UV_SERVICE_PREFIX}{service_name}");
        let entry = uv_keyring::Entry::new(&prefixed_service, username)?;
        entry.delete_credential().await?;
        trace!("Removed credentials for {username}@{service_name} from system keyring");
        Ok(())
    }

    /// Fetch credentials for the given [`SafeUrl`] from the keyring.
    ///
    /// Returns [`None`] if no password was found for the username or if any errors
    /// are encountered in the keyring backend.
    #[instrument(skip_all, fields(url = % url.to_string(), username))]
    pub async fn fetch(&self, url: &SafeUrl, username: Option<&str>) -> Option<Credentials> {
        // Validate the request
        debug_assert!(
            url.host_str().is_some(),
            "Should only use keyring for URLs with host"
        );
        debug_assert!(
            url.password().is_none(),
            "Should only use keyring for URLs without a password"
        );
        debug_assert!(
            username.is_none_or(|username| !username.is_empty()),
            "Should only use keyring with a non-empty username"
        );

        // Check the full URL first
        // <https://github.com/pypa/pip/blob/ae5fff36b0aad6e5e0037884927eaa29163c0611/src/pip/_internal/network/auth.py#L376C1-L379C14>
        trace!("Checking keyring for URL `{url}`");
        let mut credentials = match self.backend {
            KeyringProviderBackend::Native => self.fetch_native(url.as_str(), username).await,
            KeyringProviderBackend::Subprocess => {
                self.fetch_subprocess(url.as_str(), username).await
            }
            #[cfg(test)]
            KeyringProviderBackend::Dummy(ref store) => {
                Self::fetch_dummy(store, url.as_str(), username)
            }
        };
        // And fallback to a check for the host
        if credentials.is_none() {
            let host = if let Some(port) = url.port() {
                format!("{}:{}", url.host_str()?, port)
            } else {
                url.host_str()?.to_string()
            };

            // For non-HTTPS URLs, `store` includes the scheme in the service name
            // (e.g., `http://host:port`) to avoid leaking credentials across schemes.
            // Check `scheme://host:port` before any bare-host fallback so explicit
            // non-HTTPS entries take precedence over HTTPS bare-host entries.
            if url.scheme() != "https" {
                let scheme_host = format!("{}://{host}", url.scheme());
                trace!("Checking keyring for scheme+host {scheme_host}");
                credentials = match self.backend {
                    KeyringProviderBackend::Native => {
                        self.fetch_native(&scheme_host, username).await
                    }
                    KeyringProviderBackend::Subprocess => {
                        self.fetch_subprocess(&scheme_host, username).await
                    }
                    #[cfg(test)]
                    KeyringProviderBackend::Dummy(ref store) => {
                        Self::fetch_dummy(store, &scheme_host, username)
                    }
                };
            }

            // Bare-host keyring entries (e.g., `example.com`) represent HTTPS credentials;
            // do not match them for non-HTTPS URLs on non-local hosts to avoid leaking HTTPS
            // credentials over plaintext HTTP on scheme downgrade. Retain bare-host lookup for
            // loopback HTTP hosts (`localhost`, `127.0.0.1`, `[::1]`) consistent with
            // `Service::check_scheme`.
            let allow_bare_host = url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")));
            if credentials.is_none() && allow_bare_host {
                trace!("Checking keyring for host {host}");
                credentials = match self.backend {
                    KeyringProviderBackend::Native => self.fetch_native(&host, username).await,
                    KeyringProviderBackend::Subprocess => {
                        self.fetch_subprocess(&host, username).await
                    }
                    #[cfg(test)]
                    KeyringProviderBackend::Dummy(ref store) => {
                        Self::fetch_dummy(store, &host, username)
                    }
                };
            }
        }

        credentials.map(|(username, password)| Credentials::basic(Some(username), Some(password)))
    }

    #[instrument(skip(self))]
    async fn fetch_subprocess(
        &self,
        service_name: &str,
        username: Option<&str>,
    ) -> Option<(String, String)> {
        // https://github.com/pypa/pip/blob/24.0/src/pip/_internal/network/auth.py#L136-L141
        let mut command = Command::new("keyring");
        command.arg("get").arg(service_name);

        if let Some(username) = username {
            command.arg(username);
        } else {
            command.arg("--mode").arg("creds");
        }

        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // If we're using `--mode creds`, we need to capture the output in order to avoid
            // showing users an "unrecognized arguments: --mode" error; otherwise, we stream stderr
            // so the user has visibility into keyring's behavior if it's doing something slow
            .stderr(if username.is_some() {
                Stdio::inherit()
            } else {
                Stdio::piped()
            })
            .spawn()
            .inspect_err(|err| warn!("Failure running `keyring` command: {err}"))
            .ok()?;

        let output = child
            .wait_with_output()
            .await
            .inspect_err(|err| warn!("Failed to wait for `keyring` output: {err}"))
            .ok()?;

        if output.status.success() {
            // If we captured stderr, display it in case it's helpful to the user
            // TODO(zanieb): This was done when we added `--mode creds` support for parity with the
            // existing behavior, but it might be a better UX to hide this on success? It also
            // might be problematic that we're not streaming it. We could change this given some
            // user feedback.
            std::io::stderr().write_all(&output.stderr).ok();

            // On success, parse the newline terminated credentials
            let output = String::from_utf8(output.stdout)
                .inspect_err(|err| warn!("Failed to parse response from `keyring` command: {err}"))
                .ok()?;

            let (username, password) = if let Some(username) = username {
                // `keyring get` prints the password with a trailing newline.
                let password = output
                    .strip_suffix("\r\n")
                    .or_else(|| output.strip_suffix('\n'))
                    .unwrap_or(&output);
                (username, password)
            } else {
                // We're expecting a username and password
                let mut lines = output.lines();
                let username = lines.next()?;
                let Some(password) = lines.next() else {
                    warn!(
                        "Got username without password for `{service_name}` from `keyring` command"
                    );
                    return None;
                };
                (username, password)
            };

            if password.is_empty() {
                // We allow this for backwards compatibility, but it might be better to return
                // `None` instead if there's confusion from users — we haven't seen this in practice
                // yet.
                warn!("Got empty password for `{username}@{service_name}` from `keyring` command");
            }

            Some((username.to_string(), password.to_string()))
        } else {
            // On failure, no password was available
            let stderr = std::str::from_utf8(&output.stderr).ok()?;
            if stderr.contains("unrecognized arguments: --mode") {
                // N.B. We do not show the `service_name` here because we'll show the warning twice
                //      otherwise, once for the URL and once for the realm.
                warn_user_once!(
                    "Attempted to fetch credentials using the `keyring` command, but it does not support `--mode creds`";
                    hint: "Upgrade to `keyring>=v25.2.1` or provide a username",
                );
            } else if username.is_none() {
                // If we captured stderr, display it in case it's helpful to the user
                std::io::stderr().write_all(&output.stderr).ok();
            }
            None
        }
    }

    #[instrument(skip(self))]
    async fn fetch_native(
        &self,
        service: &str,
        username: Option<&str>,
    ) -> Option<(String, String)> {
        let prefixed_service = format!("{UV_SERVICE_PREFIX}{service}");
        let username = username?;
        let Ok(entry) = uv_keyring::Entry::new(&prefixed_service, username) else {
            return None;
        };
        match entry.get_password().await {
            Ok(password) => return Some((username.to_string(), password)),
            Err(uv_keyring::Error::NoEntry) => {
                debug!("No entry found in system keyring for {service}");
            }
            Err(err) => {
                warn_user_once_with_chain!(
                    anyhow::Error::from(err)
                        .context(format!(
                            "Unable to fetch credentials for {service} from system keyring"
                        ))
                        .as_ref()
                );
            }
        }
        None
    }

    #[cfg(test)]
    fn fetch_dummy(
        store: &Vec<(String, &'static str, &'static str)>,
        service_name: &str,
        username: Option<&str>,
    ) -> Option<(String, String)> {
        store.iter().find_map(|(service, user, password)| {
            if service == service_name && username.is_none_or(|username| username == *user) {
                Some(((*user).to_string(), (*password).to_string()))
            } else {
                None
            }
        })
    }

    /// Create a new provider with [`KeyringProviderBackend::Dummy`].
    #[cfg(test)]
    pub(crate) fn dummy<
        S: Into<String>,
        T: IntoIterator<Item = (S, &'static str, &'static str)>,
    >(
        iter: T,
    ) -> Self {
        Self {
            backend: KeyringProviderBackend::Dummy(
                iter.into_iter()
                    .map(|(service, username, password)| (service.into(), username, password))
                    .collect(),
            ),
        }
    }

    /// Create a new provider with no credentials available.
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            backend: KeyringProviderBackend::Dummy(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "Should only use keyring for URLs with host")
    )]
    async fn fetch_url_no_host() {
        let url = SafeUrl::parse("file:/etc/bin/").unwrap();
        let keyring = KeyringProvider::empty();
        // Panics due to debug assertion; returns `None` in production
        assert_eq!(keyring.fetch(&url, Some("user")).await, None);
    }

    #[tokio::test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "Should only use keyring for URLs without a password")
    )]
    async fn fetch_url_with_password() {
        let url = SafeUrl::parse("https://user:password@example.com").unwrap();
        let keyring = KeyringProvider::empty();
        // Panics due to debug assertion; returns `None` in production
        assert_eq!(keyring.fetch(&url, Some(url.username())).await, None);
    }

    #[tokio::test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "Should only use keyring with a non-empty username")
    )]
    async fn fetch_url_with_empty_username() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::empty();
        // Panics due to debug assertion; returns `None` in production
        assert_eq!(keyring.fetch(&url, Some(url.username())).await, None);
    }

    #[tokio::test]
    async fn fetch_url_no_auth() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::empty();
        let credentials = keyring.fetch(&url, Some("user"));
        assert!(credentials.await.is_none());
    }

    #[tokio::test]
    async fn fetch_url() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::dummy([(url.host_str().unwrap(), "user", "password")]);
        assert_eq!(
            keyring.fetch(&url, Some("user")).await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("password".to_string())
            ))
        );
        assert_eq!(
            keyring
                .fetch(&url.join("test").unwrap(), Some("user"))
                .await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_url_no_match() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::dummy([("other.com", "user", "password")]);
        let credentials = keyring.fetch(&url, Some("user")).await;
        assert_eq!(credentials, None);
    }

    #[tokio::test]
    async fn fetch_url_prefers_url_to_host() {
        let url = SafeUrl::parse("https://example.com/").unwrap();
        let keyring = KeyringProvider::dummy([
            (url.join("foo").unwrap().as_str(), "user", "password"),
            (url.host_str().unwrap(), "user", "other-password"),
        ]);
        assert_eq!(
            keyring.fetch(&url.join("foo").unwrap(), Some("user")).await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("password".to_string())
            ))
        );
        assert_eq!(
            keyring.fetch(&url, Some("user")).await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("other-password".to_string())
            ))
        );
        assert_eq!(
            keyring.fetch(&url.join("bar").unwrap(), Some("user")).await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("other-password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_url_username() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::dummy([(url.host_str().unwrap(), "user", "password")]);
        let credentials = keyring.fetch(&url, Some("user")).await;
        assert_eq!(
            credentials,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_url_no_username() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::dummy([(url.host_str().unwrap(), "user", "password")]);
        let credentials = keyring.fetch(&url, None).await;
        assert_eq!(
            credentials,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_url_username_no_match() {
        let url = SafeUrl::parse("https://example.com").unwrap();
        let keyring = KeyringProvider::dummy([(url.host_str().unwrap(), "foo", "password")]);
        let credentials = keyring.fetch(&url, Some("bar")).await;
        assert_eq!(credentials, None);

        // Still fails if we have `foo` in the URL itself
        let url = SafeUrl::parse("https://foo@example.com").unwrap();
        let credentials = keyring.fetch(&url, Some("bar")).await;
        assert_eq!(credentials, None);
    }

    #[tokio::test]
    async fn fetch_http_scheme_host_fallback() {
        // When credentials are stored with scheme included (e.g., `http://host:port`),
        // the fetch should find them via the `scheme://host:port` fallback.
        let url = SafeUrl::parse("http://127.0.0.1:8080/basic-auth/simple/anyio/").unwrap();
        let keyring = KeyringProvider::dummy([("http://127.0.0.1:8080", "user", "password")]);
        let credentials = keyring.fetch(&url, Some("user")).await;
        assert_eq!(
            credentials,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_http_scheme_host_no_cross_scheme() {
        // Credentials stored under `http://` should not be returned for `https://` requests.
        let url = SafeUrl::parse("https://127.0.0.1:8080/basic-auth/simple/anyio/").unwrap();
        let keyring = KeyringProvider::dummy([("http://127.0.0.1:8080", "user", "password")]);
        let credentials = keyring.fetch(&url, Some("user")).await;
        assert_eq!(credentials, None);
    }

    #[tokio::test]
    async fn fetch_https_host_not_leaked_to_http() {
        // Bare-host entries represent HTTPS credentials and must not be returned for
        // non-local plaintext `http://` requests (scheme downgrade protection).
        let keyring = KeyringProvider::dummy([
            ("example.com", "user", "https-password"),
            ("example.com:8080", "user", "https-port-password"),
        ]);

        let http_url = SafeUrl::parse("http://example.com/simple/").unwrap();
        assert_eq!(keyring.fetch(&http_url, Some("user")).await, None);

        let http_port_url = SafeUrl::parse("http://example.com:8080/simple/").unwrap();
        assert_eq!(keyring.fetch(&http_port_url, Some("user")).await, None);

        let ftp_url = SafeUrl::parse("ftp://example.com/simple/").unwrap();
        assert_eq!(keyring.fetch(&ftp_url, Some("user")).await, None);

        // HTTPS requests still match the bare-host entries.
        let https_url = SafeUrl::parse("https://example.com/simple/").unwrap();
        assert_eq!(
            keyring.fetch(&https_url, Some("user")).await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("https-password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_http_non_local_uses_scheme_host_over_bare_host() {
        // When both bare-host (HTTPS) and `http://` entries exist for a non-local host,
        // an `http://` request must match only the `http://` entry.
        let keyring = KeyringProvider::dummy([
            ("example.com", "user", "https-password"),
            ("http://example.com", "user", "http-password"),
        ]);

        let http_url = SafeUrl::parse("http://example.com/simple/").unwrap();
        assert_eq!(
            keyring.fetch(&http_url, Some("user")).await,
            Some(Credentials::basic(
                Some("user".to_string()),
                Some("http-password".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn fetch_http_localhost_allows_bare_host() {
        // Loopback HTTP hosts retain bare-host fallback for local development and tests.
        let keyring = KeyringProvider::dummy([
            ("localhost:8080", "user", "local-password"),
            ("127.0.0.1:8080", "user", "ipv4-password"),
            ("[::1]:8080", "user", "ipv6-password"),
        ]);

        for (raw_url, expected_password) in [
            ("http://localhost:8080/simple/", "local-password"),
            ("http://127.0.0.1:8080/simple/", "ipv4-password"),
            ("http://[::1]:8080/simple/", "ipv6-password"),
        ] {
            let url = SafeUrl::parse(raw_url).unwrap();
            assert_eq!(
                keyring.fetch(&url, Some("user")).await,
                Some(Credentials::basic(
                    Some("user".to_string()),
                    Some(expected_password.to_string())
                ))
            );
        }
    }

    #[tokio::test]
    async fn fetch_http_localhost_prefers_scheme_host_over_bare_host() {
        // On loopback `http://`, an explicit `http://host[:port]` entry takes precedence
        // over a bare-host entry (which may hold HTTPS credentials).
        let keyring = KeyringProvider::dummy([
            ("localhost:8080", "user", "https-local-password"),
            ("http://localhost:8080", "user", "http-local-password"),
            ("127.0.0.1:8080", "user", "https-ipv4-password"),
            ("http://127.0.0.1:8080", "user", "http-ipv4-password"),
            ("[::1]:8080", "user", "https-ipv6-password"),
            ("http://[::1]:8080", "user", "http-ipv6-password"),
        ]);

        for (raw_url, expected_password) in [
            ("http://localhost:8080/simple/", "http-local-password"),
            ("https://localhost:8080/simple/", "https-local-password"),
            ("http://127.0.0.1:8080/simple/", "http-ipv4-password"),
            ("https://127.0.0.1:8080/simple/", "https-ipv4-password"),
            ("http://[::1]:8080/simple/", "http-ipv6-password"),
            ("https://[::1]:8080/simple/", "https-ipv6-password"),
        ] {
            let url = SafeUrl::parse(raw_url).unwrap();
            assert_eq!(
                keyring.fetch(&url, Some("user")).await,
                Some(Credentials::basic(
                    Some("user".to_string()),
                    Some(expected_password.to_string())
                ))
            );
        }
    }
}
