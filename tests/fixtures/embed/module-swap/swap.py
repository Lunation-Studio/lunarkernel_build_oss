#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fixture of the module-swap plugin (build hooks, protocol v2)."""
import json
import os

FEATURE = "core/module_swap"
MACRO = "LUNAR_SWAP_BLOBS"


def write(out, relative, text):
    path = os.path.join(out, relative)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def main():
    with open(os.environ["LUNAR_PLUGIN_CONTEXT"]) as f:
        context = json.load(f)
    out = os.environ["LUNAR_PLUGIN_OUT"]
    result = {"schema_version": 2}
    if context["stage"] == "plan":
        if context.get("groups"):
            result["select"] = [FEATURE]
    else:
        round_ = context["round"]
        modules = [m["name"] for m in context.get("modules", [])]
        entries = []
        for feature in context["features"]:
            files = [g for g in feature["generated"] if not g.endswith("/")]
            blobs = modules if feature.get("blobs") else []
            for name in files:
                if name.endswith(".S"):
                    text = "#include <linux/stringify.h>\n" + "".join(
                        f"\t.incbin __stringify({MACRO}/{m}.ko.zst)\n" for m in blobs
                    )
                else:
                    text = f"/* round {round_}: {len(blobs)} modules */\n"
                write(out, f"files/{feature['id']}/{name}", text)
            entries.append({"feature": feature["id"], "files": files, "blobs": blobs})
        result["embed"] = entries
        if round_ == 2:
            result["record"] = {"modules": len(modules)}
            write(out, "log.json", json.dumps({"round": round_, "modules": modules}))
    write(out, "result.json", json.dumps(result))


main()
