#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Test plugin of the embed stage. It copies answers/round<N>/ of its
# directory (result.json, files/, log.json) into the run directory, then
# sources answers/after.sh when a test wrote one (to leave links, to crash,
# or to record what the run directory held).
here=$(dirname "$0")
cat > /dev/null
round=$(grep -o '"round":[0-9]*' "$LUNAR_PLUGIN_CONTEXT" | grep -o '[0-9]*$')
seen=$(ls "$LUNAR_PLUGIN_OUT" | tr '\n' ' ')
if [ -d "$here/answers/round$round" ]; then
  cp -R "$here/answers/round$round/." "$LUNAR_PLUGIN_OUT/"
fi
if [ -f "$here/answers/after.sh" ]; then
  . "$here/answers/after.sh"
fi
