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

## System certificates

On macOS and Windows, uv uses the system certificate store by default. This lets uv trust roots
installed by your organization, such as a certificate for a corporate proxy.

On Linux, uv uses bundled Mozilla root certificates by default. Enable the
[`system-certs-default`](../preview.md#system-certs-default) preview feature
to try system certificates by default. Other platforms use bundled Mozilla roots by default.

!!! warning

    If you enable system certificates on Linux, uv does not fall back to bundled roots when
    the CA store is missing. Set `UV_BUNDLED_CERTS=1` or install `ca-certificates`. See
    [TLS certificates in Docker](../../guides/integration/docker.md#tls-certificates).

To enable system certificates explicitly, use [`--system-certs`](../../reference/cli.md#uv), set
[`UV_SYSTEM_CERTS=true`](../../reference/environment.md#uv_system_certs), or set
[`system-certs = true`](../../reference/settings.md#system-certs) in `uv.toml`. To disable system
certificates, use `--no-system-certs`, set `UV_SYSTEM_CERTS=false`, or set `system-certs = false`.
These settings take precedence over the platform and preview defaults.

When using system certificates, uv relies on
[`rustls-platform-verifier`](https://github.com/rustls/rustls-platform-verifier). On macOS and
Windows, it delegates certificate verification to the operating system. On Linux, it loads the
system roots and verifies certificates with `webpki`.

## Bundled certificates

uv bundles Mozilla's root certificates so it can verify HTTPS connections without a system CA
store. On Linux, uv uses the bundle by default. If you enable
[system certificates](#system-certificates), uv uses the system store instead.

To include bundled roots on other systems, use [`--bundled-certs`](../../reference/cli.md#uv) or set
[`UV_BUNDLED_CERTS=1`](../../reference/environment.md#uv_bundled_certs). For example, use
`--system-certs --bundled-certs` to trust both a corporate CA in the system store and the
public roots in the Mozilla bundle.

!!! warning

    If your organization has removed a root from the system store, enabling bundled roots can
    cause uv to trust it again.

To exclude bundled roots, use `--no-bundled-certs` or set `UV_BUNDLED_CERTS=0`. This leaves the
system certificate setting unchanged. If you disable both sources, uv's built-in HTTP client
trusts no roots by default. [Custom certificates](#custom-certificates) override both sources.

With the [`explicit-bundled-certs`](../preview.md#explicit-bundled-certs) preview feature,
disabling system certificates with `--no-system-certs`, `UV_SYSTEM_CERTS=false`, or
`system-certs = false` no longer enables bundled roots. To trust only bundled roots, use
`--no-system-certs --bundled-certs` or set `UV_SYSTEM_CERTS=0` and `UV_BUNDLED_CERTS=1`.
If you leave both sources unconfigured, uv uses the [platform default](#system-certificates).

Git uses its own CA configuration for HTTPS fetches. Cloud credential providers may use a
separate HTTP client with its own trusted roots to request tokens.

## Custom certificates

To use custom CA certificates, set the
[`SSL_CERT_FILE`](../../reference/environment.md#ssl_cert_file) environment variable to the path of
a PEM-encoded certificate bundle (e.g., `certs.pem`, `ca-bundle.crt`), or set
[`SSL_CERT_DIR`](../../reference/environment.md#ssl_cert_dir) to one or more directories containing
PEM-encoded certificate files. Multiple entries are supported, separated using a platform-specific
delimiter (`:` on Unix, `;` on Windows).

!!! note

    For a single `uv pip` invocation, use [`--cert`](../../reference/cli.md#uv-pip) with the path
    to a PEM-encoded certificate bundle. The bundle replaces uv's default certificate source for
    that invocation.

Certificates are usually stored with `.pem`, `.crt`, or `.cer` extensions, but uv will attempt to
read a certificate from any regular file in the provided `SSL_CERT_DIR`.

Files that cannot be parsed as PEM certificates are ignored. uv resolves symlinks and ignores
dangling symlinks.

DER-encoded files are not supported.

When set to non-empty values, these environment variables **override** the default certificate
source entirely — only the provided certificates will be trusted. If a configured file or directory
does not exist or contains no valid certificates, no default certificates will be trusted.

`SSL_CERT_FILE` can point to a single certificate or a bundle containing multiple certificates.
`SSL_CERT_DIR` can include multiple directory entries; uv will load all valid certificates from each
directory.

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
