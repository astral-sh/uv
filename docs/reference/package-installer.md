# The package installer

## Installation order

Within each batch of wheels, uv installs each package after its direct and transitive dependencies,
including those from selected extras. Dependency groups select additional packages to install.
Group membership alone imposes no order between a package and the project.

For example, if `app` depends on `lib`, `uv pip install app lib` installs `lib` first. If both
provide the same console script, the script from `app` takes precedence. The same applies to shared
files. Unrelated packages can install concurrently, so either package can overwrite the other's
files or scripts. Uninstalling a package can also remove files shared with another package. Use
`--preview-features detect-module-conflicts` to help identify overlapping modules.

When packages form a cycle, uv installs their dependencies outside the cycle first, then installs
the packages in the cycle in alphabetical order by normalized name.

uv can only order packages by the dependencies recorded in the resolution. Those relationships may
be missing with `uv pip sync` from a requirements file, `uv pip install --no-deps`, or
`pylock.toml`. When you disable build isolation for specific packages with
`--no-build-isolation-package`, uv installs them in a separate batch after the other packages.
