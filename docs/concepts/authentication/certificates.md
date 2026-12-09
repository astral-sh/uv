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

By default, uv uses bundled Mozilla root certificates for TLS verification. In some cases, you may
want to use the platform's native certificate store instead — for example, if you're relying on a
corporate trust root (e.g., for a mandatory proxy) that's included in your system's certificate
store.

To use system certificates, pass the [`--system-certs`](../../reference/cli.md#uv) flag, set the
[`UV_SYSTEM_CERTS`](../../reference/environment.md#uv_system_certs) environment variable to `true`,
or set [`system-certs = true`](../../reference/settings.md#system-certs) in `uv.toml`.

To enable system certificates by default, enable the
[`system-certs-default`](../preview.md#available-preview-features) preview feature.

When using system certificates, certificate verification is performed by
[`rustls-platform-verifier`](https://github.com/rustls/rustls-platform-verifier), which delegates to
the operating system's certificate verifier.

On Linux, the preview feature falls back to bundled Mozilla roots when all known system CA
locations are absent, as in a minimal container. An empty, invalid, or inaccessible store does
not trigger fallback.

By default, explicitly enabling system certificates requires a system trust store even with the
preview feature enabled. Use `--no-system-certs` to select bundled roots.

## Bundled certificates

Set [`UV_BUNDLED_CERTS`](../../reference/environment.md#uv_bundled_certs) to `1` to trust bundled
Mozilla roots even when system certificates are enabled. For example, setting both
`UV_SYSTEM_CERTS=1` and `UV_BUNDLED_CERTS=1` lets uv trust a corporate root from the system
store and public roots from the bundle. This can restore trust in roots removed from the system
store. uv does not modify the system store.

Set `UV_BUNDLED_CERTS=0` to disable bundled roots, including automatic fallback on Linux.
This does not enable system certificates. If both sources are disabled, uv trusts no roots by
default. [Custom certificates](#custom-certificates) override both sources.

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
