#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Test plugin of the build hooks (protocol v2). It answers each stage with
# the canned answers/<stage>.json of its directory; a test copies the
# plugin and writes the answers it needs. answers/mode, when present,
# picks a failure instead: crash, sleep or no-result.
here=$(dirname "$0")
cat > /dev/null
if grep -q '"stage": *"plan"' "$LUNAR_PLUGIN_CONTEXT"; then
  stage=plan
else
  stage=configure
fi
mode=$(cat "$here/answers/mode" 2>/dev/null)
case "$mode" in
  crash) echo "hook-fixture: crashing at $stage" >&2; exit 1 ;;
  sleep) sleep 60 ;;
  no-result) exit 0 ;;
esac
cp "$here/answers/$stage.json" "$LUNAR_PLUGIN_OUT/result.json"
