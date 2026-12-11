#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fixture of the module blocklist plugin (build hooks, protocol v2).

plan: select core/blocklist when modules.block or modules.block_lists is
nonempty or a builtin feature replaces stock modules.
configure: merge the names of the builtin features' replaces_modules
(feature:<id>), modules.block (profile) and the block lists
(list:<name>, blocklists/<name>.toml of the vendors), set option names of
core/blocklist to the sorted names joined by ',' and report them as
expect.modules_not_loaded.
"""
import json
import os
import re

PROVIDER = "core/blocklist"
LOG = "lunar: module {name} is blocked by the kernel blocklist"
NAME = re.compile(r"^[A-Za-z0-9_-]+$")


def answer(result):
    result["schema_version"] = 2
    with open(os.path.join(os.environ["LUNAR_PLUGIN_OUT"], "result.json"), "w") as out:
        json.dump(result, out)


def main():
    with open(os.environ["LUNAR_PLUGIN_CONTEXT"]) as f:
        context = json.load(f)
    keys = context["keys"]
    block = keys.get("modules.block", {}).get("value") or []
    lists = keys.get("modules.block_lists", {}).get("value") or []
    builtin = [f for f in context["features"] if f["mode"] == "builtin"]
    if context["stage"] == "plan":
        wanted = block or lists or any(f.get("replaces_modules") for f in builtin)
        answer({"select": [PROVIDER]} if wanted else {})
        return
    errors = []
    sources = {}

    def add(name, origin):
        if isinstance(name, str) and NAME.match(name):
            sources.setdefault(name.replace("-", "_"), set()).add(origin)
        else:
            errors.append(
                f"{origin}: module name {json.dumps(name)} must consist of letters, digits, '_' and '-'"
            )

    for feature in builtin:
        for name in feature.get("replaces_modules", []):
            add(name, "feature:" + feature["id"])
    for name in block:
        add(name, "profile")
    seen = []
    for name in lists:
        if name in seen:
            continue
        seen.append(name)
        path = f"blocklists/{name}.toml"
        found = [d for d in context["data"] if d["dir"] == "blocklists" and d["file"] == path]
        if not found:
            errors.append(
                f"modules.block_lists entry {json.dumps(name)}: no vendor has {path} (is the list in the vendor source?)"
            )
            continue
        if len(found) > 1:
            errors.append(
                f"modules.block_lists entry {json.dumps(name)}: {path} is in vendors "
                + " and ".join(d["vendor"] for d in found)
                + "; a list name names one list"
            )
            continue
        value = found[0]["value"]
        where = f"{found[0]['vendor']}: {path}"
        unknown = sorted(set(value) - {"description", "modules"})
        if unknown:
            errors.append(f"{where}: unknown field {', '.join(unknown)}")
        if not str(value.get("description", "")).strip():
            errors.append(f"{where}: description must not be empty")
        modules = value.get("modules") or []
        if not modules:
            errors.append(f"{where}: modules must not be empty")
        for module in modules:
            add(module, "list:" + name)
    provider = any(f["id"] == PROVIDER for f in context["features"])
    if provider and not sources and not errors:
        errors.append(
            f"feature {PROVIDER} is enabled but the kernel blocklist is empty; remove the feature or add blocked modules"
        )
    if errors:
        answer({"errors": errors})
        return
    names = sorted(sources)
    result = {}
    if names and provider:
        result["options"] = {PROVIDER: {"names": ",".join(names)}}
    if names:
        result["expect"] = {
            "modules_not_loaded": [
                {"name": name, "origin": origin}
                for name in names
                for origin in sorted(sources[name])
            ],
            "not_loaded_log": LOG,
        }
    answer(result)


main()
