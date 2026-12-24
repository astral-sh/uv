# pyenv plugin for uv

This directory is a [pyenv](https://github.com/pyenv/pyenv) plugin that runs
`pyenv rehash` after `uv pip install`, `uv pip uninstall`, and `uv pip sync`,
mirroring pyenv's built-in `pip-rehash` hook for `pip`. Without it, console
scripts installed into a pyenv-managed environment with uv do not get pyenv
shims until `pyenv rehash` is run manually.

## Installation

Link or copy this directory into pyenv's plugin directory:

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
