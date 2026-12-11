#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Run the complete TOML formatting pipeline, optionally on disposable copies.
set -eu
if ! command -v python3 >/dev/null 2>&1; then
  printf '%s\n' 'toml-fmt.sh: missing tool: python3' >&2
  exit 127
fi
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
exec python3 "$script_dir/toml_fmt.py" "$@"
