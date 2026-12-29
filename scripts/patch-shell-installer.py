#!/usr/bin/env python3
"""Patch cargo-dist's shell installer to normalize the `$XDG_DATA_HOME/../bin` path.

cargo-dist renders `install-path` entries verbatim. When `XDG_DATA_HOME` is set,
the installer compares the unnormalized `$XDG_DATA_HOME/../bin` path against the
resolved paths in `$PATH` and `command -v` output, producing a false shadowed-bin
warning and rewriting shell profiles even when the directory is already on PATH.

This is a temporary workaround for https://github.com/astral-sh/uv/issues/21837.
Remove it once cargo-dist includes the fix from
https://github.com/axodotdev/cargo-dist/pull/2599.
"""

from __future__ import annotations

import argparse
from pathlib import Path

XDG_DATA_HOME_INSTALL = """        if [ -n "${XDG_DATA_HOME:-}" ]; then
            _install_dir="$XDG_DATA_HOME/../bin"
            _lib_install_dir="$_install_dir"
            _receipt_install_dir="$_install_dir"
            _env_script_path="$XDG_DATA_HOME/../bin/env"
"""

XDG_DATA_HOME_INSTALL_FIXED = """        if [ -n "${XDG_DATA_HOME:-}" ]; then
            _install_dir="$(cd "$XDG_DATA_HOME/.." 2>/dev/null && pwd || printf '%s' "$XDG_DATA_HOME/..")/bin"
            _lib_install_dir="$_install_dir"
            _receipt_install_dir="$_install_dir"
            _env_script_path="$_install_dir/env"
"""


def replace_once(contents: str, old: str, new: str, description: str) -> str:
    count = contents.count(old)
    if count != 1:
        raise SystemExit(f"expected exactly one {description} match, found {count}")
    return contents.replace(old, new)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("installer", type=Path)
    args = parser.parse_args()

    contents = args.installer.read_text(encoding="utf-8")
    contents = replace_once(
        contents,
        XDG_DATA_HOME_INSTALL,
        XDG_DATA_HOME_INSTALL_FIXED,
        "XDG_DATA_HOME install path",
    )
    args.installer.write_text(contents, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
