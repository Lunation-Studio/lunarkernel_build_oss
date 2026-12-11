#!/bin/sh
# Entry of the @NAME@ plugin. lunar starts it in its run directory with the
# context on stdin (also in $LUNAR_PLUGIN_CONTEXT), and reads result.json from
# the run directory ($LUNAR_PLUGIN_OUT) when it exits. Exit with 0 for passed
# or skipped, 3 for failed and 4 when the arguments or the context are not
# usable. `lunar schema plugin-context` and `lunar schema plugin-result` print
# both formats.
set -eu

context=$(cat)

# A field of the context's build object, as JSON text. lunar writes the
# context with one key per line; a plugin that reads more of it is better off
# with a JSON parser (jq, Python's json module).
build_field() {
  printf '%s\n' "$context" |
    sed -n "/^  \"build\": {\$/,/^  }/ s/^    \"$1\": \"\(.*\)\",\{0,1\}\$/\1/p"
}

build_id=$(build_field id)
# The path itself: undo the two escapes that a path can need, \" and \\.
image=$(build_field image | sed 's/\\\(["\\]\)/\1/g')
if [ -z "$build_id" ]; then
  echo "@NAME@: the context names no build" >&2
  exit 4
fi

if [ -n "$image" ] && [ -f "$image" ]; then
  status=passed check=pass actual=present code=0
else
  status=failed check=fail actual=missing code=3
fi

cat > "$LUNAR_PLUGIN_OUT/result.json" <<JSON
{
  "schema_version": 1,
  "plugin": "@NAME@",
  "build_id": "$build_id",
  "status": "$status",
  "summary": "kernel Image $actual",
  "checks": [
    { "name": "build.image", "status": "$check", "expected": "present", "actual": "$actual" }
  ]
}
JSON
exit "$code"
