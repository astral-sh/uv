# TLS certificates

uv uses TLS to securely communicate with package indexes and other HTTPS servers. TLS certificates
are used to verify the identity of these servers, ensuring that connections are not intercepted.

## TLS backend

uv uses [`rustls`](https://github.com/rustls/rustls), a memory-safe TLS implementation written in
Rust, with [`aws-lc-rs`](https://github.com/aws/aws-lc-rs) as the cryptography provider.

uv supports the following X.509 certificate signature algorithms:

- ECDSA (P-256, P-384, P-521) with SHA-256, SHA-384, or SHA-512
- Ed25519
- RSA PKCS#1 v1.5 (2048–8192 bit) with SHA-256, SHA-384, or SHA-512
- RSA-PSS (2048–8192 bit) with SHA-256, SHA-384, or SHA-512

## Certificate authority stores

A certificate authority (CA) store contains the root certificates that uv trusts when verifying
a server's TLS certificate.

On macOS and Windows, uv uses the system certificate store by default. On Linux, uv uses
bundled Mozilla root certificates by default.

!!! note

    A future release will prefer the system store on Linux. Use the
    [`system-certs-default`](../preview.md#system-certs-default) preview feature to change
    the default now.

To choose which stores uv trusts, use
[`--tls-ca-store`](../../reference/cli.md#uv-sync--tls-ca-store), set
[`UV_TLS_CA_STORE`](../../reference/environment.md#uv_tls_ca_store), or configure
[`tls-ca-store`](../../reference/settings.md#tls-ca-store) in `uv.toml`.

Use `system` to trust the operating system's store, `bundled` to trust Mozilla's roots, or
`system,bundled` to trust both. In `uv.toml`, use a string for one store (`tls-ca-store = "system"`)
or a list for both (`tls-ca-store = ["system", "bundled"]`). The order of the stores does not
matter.

For example, if your organization installs a private CA in the system store for a corporate
proxy, run `uv sync --tls-ca-store system`. You can also select the system store with
[`--system-certs`](../../reference/cli.md#uv-sync--system-certs),
[`UV_SYSTEM_CERTS=true`](../../reference/environment.md#uv_system_certs), or
[`system-certs = true`](../../reference/settings.md#system-certs) in `uv.toml`.

!!! warning

    If your organization has removed a root from the system store, including `bundled` can
    cause uv to trust it again.

Command-line options take precedence over environment variables, which take precedence over
configuration files. Each selection replaces the entire list of stores. For example, if
`UV_TLS_CA_STORE=system,bundled`, use `--tls-ca-store bundled` to select only the bundled roots.
You cannot combine `--tls-ca-store` with `--system-certs` or `--no-system-certs`.
In the environment, `UV_TLS_CA_STORE` takes precedence over `UV_SYSTEM_CERTS`. Within a
configuration file, `tls-ca-store` takes precedence over `system-certs`.
[Custom certificates](#custom-certificates) override the selected stores.

To trust only bundled roots, use `--tls-ca-store bundled`, set `UV_TLS_CA_STORE=bundled`, or
configure `tls-ca-store = "bundled"` in `uv.toml`. The older `--no-system-certs`,
`UV_SYSTEM_CERTS=false`, and `system-certs = false` options have the same effect.

!!! warning

    If you only select `system` on Linux, uv does not fall back to bundled roots when the CA
    store is missing. Install `ca-certificates` or select `bundled`. See
    [TLS certificates in Docker](../../guides/integration/docker.md#tls-certificates).

When using the system store, uv relies on
[`rustls-platform-verifier`](https://github.com/rustls/rustls-platform-verifier). On macOS and
Windows, it delegates certificate verification to the operating system. On Linux, it loads the
system roots and verifies certificates with `webpki`.

!!! note

    `--tls-ca-store` applies to uv's HTTP client. When uv runs `git fetch` over HTTPS, Git uses
    its own certificate settings, such as `http.sslCAInfo`. Cloud credential providers may use
    a separate HTTP client with its own trusted roots to request access tokens.

## Custom certificates

To use custom CA certificates, set the
[`SSL_CERT_FILE`](../../reference/environment.md#ssl_cert_file) environment variable to the path of
a PEM-encoded certificate bundle (e.g., `certs.pem`, `ca-bundle.crt`), or set
[`SSL_CERT_DIR`](../../reference/environment.md#ssl_cert_dir) to one or more directories containing
PEM-encoded certificate files. Multiple entries are supported, separated using a platform-specific
delimiter (`:` on Unix, `;` on Windows).

!!! note

    For a single `uv pip` invocation, pass [`--cert`](../../reference/cli.md#uv-pip) with the path
    to a PEM-encoded certificate bundle. The bundle replaces uv's default certificate source for
    that invocation.

Certificates are usually stored with `.pem`, `.crt`, or `.cer` extensions, but uv will attempt to
read a certificate from any regular file in the provided `SSL_CERT_DIR`.

Files that cannot be parsed as PEM certificates are ignored. uv resolves symlinks and ignores
dangling symlinks.

DER-encoded files are not supported.

`SSL_CERT_FILE` can point to a single certificate or a bundle. `SSL_CERT_DIR` can list multiple
directories. If you set both variables, uv combines the valid certificates from the file and all
listed directories.

A non-empty value for either variable **overrides** the default certificate source. If a path
is missing or contains no valid certificates, uv does not fall back to the default roots.

If client certificate authentication (mTLS) is desired, set the
[`SSL_CLIENT_CERT`](../../reference/environment.md#ssl_client_cert) environment variable to the path
of a PEM formatted file containing the certificate followed by the private key.

## Insecure hosts

If you're using a setup in which you want to trust a self-signed certificate or otherwise disable
certificate verification, you can instruct uv to allow insecure connections to dedicated hosts via
the [`allow-insecure-host`](../../reference/settings.md#allow-insecure-host) configuration option.
For example, adding the following to `pyproject.toml` will allow insecure connections to
`example.com`:

```toml
[tool.uv]
allow-insecure-host = ["example.com"]
```

`allow-insecure-host` expects to receive a hostname (e.g., `localhost`) or hostname-port pair (e.g.,
`localhost:8080`), and is only applicable to HTTPS connections, as HTTP connections are inherently
insecure.

Use `allow-insecure-host` with caution and only in trusted environments, as it can expose you to
security risks due to the lack of certificate verification.
