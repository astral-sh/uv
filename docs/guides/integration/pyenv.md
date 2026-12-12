---
title: Using uv with pyenv
description:
  A guide to using uv with pyenv, including a plugin that refreshes pyenv
  shims after installing packages with uv.
---

# Using uv with pyenv

uv can install packages into [pyenv](https://github.com/pyenv/pyenv)-managed
environments, for example with `uv pip install --system <package>` while a
pyenv version is active.

pyenv exposes commands from its environments through shims, which are only
regenerated when `pyenv rehash` runs. pyenv ships a `pip-rehash` hook that
does this automatically after `pip install` and `pip uninstall`, but there is
no equivalent hook for uv, so console scripts installed with uv are not
available through pyenv shims until `pyenv rehash` is run manually.

## Refreshing shims automatically

A pyenv plugin that mirrors `pip-rehash` for uv is included in the uv
repository under
[`scripts/pyenv`](https://github.com/astral-sh/uv/tree/main/scripts/pyenv).
It runs `pyenv rehash` after a successful `uv pip install`,
`uv pip uninstall`, or `uv pip sync`.

From a checkout of the uv repository, link the plugin into pyenv's plugin
directory:

```shell
ln -s "$PWD/scripts/pyenv" "$(pyenv root)/plugins/pyenv-uv-rehash"
```

`pyenv hooks exec` should then list `uv-rehash.bash`.

The hook only fires when `uv` itself resolves through a pyenv shim, so uv must
be installed into the pyenv environment, for example with `pip install uv`.
A standalone uv installation (such as `~/.local/bin/uv` from the installer)
never goes through `pyenv exec`, so the hook never runs for it; in that case,
run `pyenv rehash` manually after installing packages into a pyenv
environment.
