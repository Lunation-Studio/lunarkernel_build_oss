#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Test plugin of `lunar plugin run` (crates/cli/tests/cli.rs).
# $1 picks what it does, $2 is the build id it puts into result.json.
cat > stdin.json
echo "fixture stdout line"
echo "fixture stderr line" >&2
mode=$1
build=$2
result() {
  cat > result.json <<JSON
{
  "schema_version": 1,
  "plugin": "fixture",
  "plugin_version": "1",
  "build_id": "$4",
  "status": "$1",
  "summary": "fixture $mode",
  "checks": [{ "name": "fixture.check", "status": "$2", "expected": "x", "actual": "y", "note": null }],
  "metrics": [{ "name": "fixture_seconds", "value": 1.5, "unit": "s", "better": "lower" }],
  "artifacts": [$3],
  "notes": ["fixture note"]
}
JSON
}
case "$mode" in
  passed) result passed pass '"stdin.json"' "$build"; exit 0 ;;
  skipped) result skipped skip '' "$build"; exit 0 ;;
  failed) result failed fail '' "$build"; exit 3 ;;
  reject) echo "fixture: unknown argument $mode" >&2; exit 4 ;;
  crash) result passed pass '' "$build"; exit 1 ;;
  signal) kill -9 $$ ;;
  no-result) exit 0 ;;
  lie-passed) result failed fail '' "$build"; exit 0 ;;
  lie-failed) result passed pass '' "$build"; exit 3 ;;
  missing-artifact) result passed pass '"nope.txt"' "$build"; exit 0 ;;
  wrong-build) result passed pass '' other-build; exit 0 ;;
  wrong-schema) result passed pass '' "$build"; sed -i 's/"schema_version": 1/"schema_version": 2/' result.json; exit 0 ;;
  wrong-plugin) result passed pass '' "$build"; sed -i 's/"plugin": "fixture"/"plugin": "other"/' result.json; exit 0 ;;
  passed-with-fail) result passed fail '' "$build"; exit 0 ;;
  failed-without-fail) result failed pass '' "$build"; exit 3 ;;
  unsafe-artifact) result passed pass "\"../$(basename "$PWD")/stdin.json\"" "$build"; exit 0 ;;
  broken) echo "{" > result.json; exit 0 ;;
esac
exit 2
