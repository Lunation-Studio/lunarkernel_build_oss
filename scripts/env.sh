# SPDX-License-Identifier: Apache-2.0
# Usage: source scripts/env.sh
# Keeps cargo downloads and temporary files inside the repository.

if [ -n "${BASH_SOURCE[0]:-}" ]; then
    _lunar_env_script="${BASH_SOURCE[0]}"
elif [ -n "${ZSH_VERSION:-}" ]; then
    _lunar_env_script="${(%):-%x}"
else
    _lunar_env_script="$0"
fi

LUNAR_REPO="$(cd "$(dirname "$_lunar_env_script")/.." && pwd)"
export LUNAR_REPO
export CARGO_HOME="$LUNAR_REPO/.cargo-home"
export TMPDIR="$LUNAR_REPO/.tmp"
mkdir -p "$CARGO_HOME" "$TMPDIR"
unset _lunar_env_script
