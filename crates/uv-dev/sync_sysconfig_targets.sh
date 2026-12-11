#!/usr/bin/env bash
set -euo pipefail

# GitHub can publish a release before it appears in the download index. Use the
# newest python-build-standalone build selected by fetch-download-metadata.py.
latest_tag=$(jaq -r '
  [
    .[]
    | select(.url | startswith("https://github.com/astral-sh/python-build-standalone/releases/download/"))
    | .build
  ] | max
' ../uv-python-managed/download-metadata.json)

if [[ ! ${latest_tag} =~ ^[0-9]{8}$ ]]; then
  echo "Error: Expected a python-build-standalone build date in download-metadata.json." >&2
  exit 1
fi

# Edit the sysconfig mapping endpoints
sed -i.bak -E "s|refs/tags/[^/]+/cpython-unix|refs/tags/${latest_tag}/cpython-unix|g" src/generate_sysconfig_mappings.rs && rm -f src/generate_sysconfig_mappings.rs.bak
sed -i.bak -E "s|blob/[^/]+/cpython-unix|blob/${latest_tag}/cpython-unix|g" src/generate_sysconfig_mappings.rs && rm -f src/generate_sysconfig_mappings.rs.bak

# Regenerate mappings in case there's any changes
cargo dev generate-sysconfig-metadata
