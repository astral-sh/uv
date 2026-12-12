# The package installer

## Installation order

By default, uv installs wheels concurrently without guaranteeing their order.

With the [`install-ordered` preview feature](../concepts/preview.md#install-ordered), uv installs
each package after its direct and transitive dependencies within each batch of wheels. This includes
dependencies from selected extras and also applies in isolated build environments. Dependency
groups select additional packages to install. Group membership alone imposes no order between a
package and the project.

For example, if `app` depends on `lib`, the following command installs `lib` first even though both
packages are explicitly requested.

```console
$ uv pip install --preview-features install-ordered app lib
```

If both packages provide the same console script, the script from `app` takes precedence. The same
applies to shared files. Unrelated packages can install concurrently, so either package can
overwrite the other's files or scripts. Uninstalling a package can also remove files shared with
another package. To warn about overlapping modules, enable the
[`detect-module-conflicts` preview feature](../concepts/preview.md#detect-module-conflicts).

When packages form a cycle, uv installs their dependencies outside the cycle first, then installs
the packages in the cycle in alphabetical order by normalized name.

uv can only order packages by the dependencies recorded in the resolution. Those relationships may
be missing with `uv pip sync` from a requirements file, `uv pip install --no-deps`, or
`pylock.toml`. When you disable build isolation for specific packages with
`--no-build-isolation-package`, uv installs them in a separate batch after the other packages.
