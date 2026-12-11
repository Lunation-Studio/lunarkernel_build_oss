#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Format (default) or check (--check) the Rust and TOML sources, and check that the
# English Markdown documents contain no Chinese text and that the single-language copies of
# README.md match it (written from it without --check); see STYLE.md.
# With --project DIR, format or check only the TOML files of that project (its git-tracked and
# untracked, not ignored, files) with the project's tombi.toml; `lunar check --all` runs this for
# a project that has no scripts/fmt.sh of its own.
set -eu
check=
project=
while [ $# -gt 0 ]; do
  case $1 in
  --check) check=--check; shift ;;
  --project)
    [ $# -ge 2 ] || { echo "fmt.sh: --project needs a directory" >&2; exit 2; }
    project=$(cd -- "$2" && pwd); shift 2 ;;
  *) echo "usage: fmt.sh [--check] [--project DIR]" >&2; exit 2 ;;
  esac
done
cd "$(dirname -- "$0")/.."
# Report every missing tool at once; exit 127 so that `lunar check --all`
# reports the section as unavailable instead of failed.
missing=
command -v cargo >/dev/null 2>&1 || missing="$missing cargo"
if [ -z "$project" ] && [ -z "$missing" ] && ! cargo fmt --version >/dev/null 2>&1; then
  missing="$missing rustfmt"
fi
command -v python3 >/dev/null 2>&1 || missing="$missing python3"
command -v tombi >/dev/null 2>&1 || missing="$missing tombi"
if [ -n "$missing" ]; then
  for tool in $missing; do
    echo "fmt.sh: missing tool: $tool (see STYLE.md; lunar doctor shows how to install it)" >&2
  done
  exit 127
fi
mkdir -p .tmp
if [ -n "$project" ]; then
  tool=$PWD
  style=${LUNAR_STYLE:-}
  if [ -z "$style" ]; then
    cargo build --locked --quiet -p lunar-style
    style=$tool/target/debug/lunar-style
  fi
  list=$tool/.tmp/fmt-project-toml-files
  cd "$project"
  if [ ! -f tombi.toml ]; then
    echo "fmt.sh: $PWD/tombi.toml does not exist; copy the one of the build repository" >&2
    exit 1
  fi
  git ls-files -z --cached --others --exclude-standard -- '*.toml' > "$list"
  LUNAR_STYLE=$style xargs -0 -r python3 -I "$tool/crates/style/scripts/toml_fmt.py" $check < "$list"
  exit 0
fi
cargo fmt --all ${check:+--check}
cargo build --locked --quiet -p lunar-style
# lunar-style and tombi both skip the files that [files] exclude in tombi.toml lists
# (Cargo.toml, target/), so every TOML file goes to them.
git ls-files -z --cached --others --exclude-standard -- '*.toml' \
  > .tmp/fmt-toml-files
LUNAR_STYLE=${LUNAR_STYLE:-target/debug/lunar-style} \
  xargs -0 python3 -I crates/style/scripts/toml_fmt.py $check < .tmp/fmt-toml-files
# Without --check, the check also writes the single-language copies of README.md.
if [ -n "$check" ]; then
  python3 -I scripts/check-doc-lang.py --self-test
  python3 -I scripts/check-doc-lang.py
else
  python3 -I scripts/check-doc-lang.py --write
fi
