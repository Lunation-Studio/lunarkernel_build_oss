#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Fixture of the lunar-rust plugin's scan stage (protocol v2, scan) and
generate stage (generate protocol 1).

For every unit of the context it answers every gate of the context with no
findings and every kind of fact as complete with nothing found: each kind
lists the copied files and the Rust roots its listing rule names (the
unit's files of the kind's extension, without its unread ones), empty.
It reads each copied source below /lunar/in, so a copy that is missing
fails the run. The source facts of a unit are the ones the real plugin
answered for its sources (its copied .rs, .c and .h files outside
patches/, with their text), Rust roots, bindgen types, kernel types,
whether it is the runtime provider and the crates of the runtime, as
recorded in recorded.json
(scripts/record-scan-answers.py records them). A unit with sources but
no record fails the run, unless knobs.json opts in to empty facts for
it. A line that holds `ECHO_UNSAFE` is reported as an unsafe site
(`unsafe`) of its file, so that a change of bytes shows in the answer.

Files of the plugin directory change the answer:
- answers/<id>.json (the unit ID with `/` written `__`):
  {"gates": {"<gate>": {"findings": [...]} or {"failure": {...}}},
   "facts": {"<kind>": <fact> or null}}; a gate replaces the default entry
  of that gate, a fact replaces the default fact, null removes it.
- knobs.json: {"crash": true} exits 1; {"sleep": <seconds>} sleeps first;
  {"drop_unit": "<id>"}, {"extra_unit": "<id>"}, {"drop_gate": "<gate>"},
  {"drop_fact": "<kind>"}, {"schema_version": <n>}, {"huge": true} (a
  result over 16 MiB) and {"extra_field": true} make a bad result;
  {"unrecorded": true} gives a unit without a record complete empty
  source facts instead of failing the run.

At the generate stage it answers each unit with the plugin's answer for
the same unit in the same context (its runtime, marker and mode), as
recorded in recorded-generate.json (scripts/record-scan-answers.py
records them). A unit without a record fails the run and is written to
stderr on a line that starts with `echo: record-generate: `, unless
knobs.json has {"unrecorded": true}, which answers it with nothing to
write. knobs.json makes the result bad the same way as at the scan stage
(crash, sleep, drop_unit, extra_unit, schema_version, huge,
extra_field), and {"generate": {"<id>": <unit result>}} replaces the
answer of a unit (its "id" is filled in).

At the inspect stage it answers each unit with every gate of the context
of the unit's kind and no findings, and every kind of fact of the unit's
kind empty: no probes, no slot records, no by-value uses, no legacy list,
and the export facts of the unit's build description with nothing read:
the objects of its Rust roots (none when an object has glue) without
records, no markers in each generated member of each object with
native exports and each glue object, and empty kCFI readings of each
glue object. An object that the export facts name and the unit does not have
makes them unreadable and fails gate export-records, as the plugin does.
It reads every copied object, the image and every DWARF text, so a copy
that is missing fails the run. knobs.json makes the result bad as at the
scan stage (crash, sleep, drop_unit, extra_unit, drop_gate, drop_fact,
schema_version, huge, extra_field), and {"inspect": {"<id>": <unit
result>}} replaces the answer of a unit (its "id" is filled in). Three
knobs make the export facts disagree with the build description:
{"drop_record_object": true} leaves the first object out of
export_records, {"extra_marker": "<object>"} adds native markers of the
object <object> in <object>_exports.gen.o, and {"drop_glue_owner": true}
leaves the first glue object out of glue_kcfi.
"""
import json
import os
import sys
import time

IN = "/lunar/in"
# The prefix of the stderr line that asks for a unit to be recorded.
REQUEST = "echo: record: "
# The prefix of the stderr line that asks for a generate unit to be
# recorded.
GENERATE_REQUEST = "echo: record-generate: "
GENERATE_SCHEMA_VERSION = 2
INSPECT_SCHEMA_VERSION = 2
INSPECT_GATES = {
    "signature": "built",
    "hooks": "built",
    "slot-records": "built",
    "legacy-list": "image",
    "export-records": "built",
}
# The extensions of the sources that key the recorded facts.
RECORDED_SOURCES = [".rs", ".c", ".h"]
PATHS = [
    "raw_sites",
    "kernel_paths",
    "public_kernel_paths",
    "unstable_paths",
    "core_ffi_paths",
]


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return None


def complete(value):
    return {"status": "complete", "value": value}


def copied(unit, extensions):
    unread = set(unit.get("unread", []))
    return [
        f for f in unit["files"]
        if os.path.splitext(f)[1] in extensions and f not in unread
    ]


def source_facts(unit):
    """The facts of the plugin's own reading with nothing found."""
    rust = copied(unit, [".rs"])
    visible = [f for f in rust if not any(p.startswith(".") for p in f.split("/"))]
    roots = [r["path"] for r in unit.get("rust_roots", [])]
    glue = [r["path"] for r in unit.get("rust_roots", []) if r.get("glue")]
    names = {"structs": [], "aliases": {}, "uses": {}}
    sets = ["rust_values", "rust_types", "include_modules", "scope", "prefixes", "paths"]
    kernel = {k: [] for k in sets}
    kernel["files"] = [
        {"path": f, "types": [], "any": [], "import_only": []} for f in visible
    ]
    return {
        "native_exports": complete({
            "files": [{"path": f, "items": [], "bridges": []} for f in rust],
            "roots": [{"root": r, "names": names, "exports": []} for r in roots],
        }),
        "header_refs": complete({
            "files": [
                {"path": f, "lists": {"status": "ok", "value": []}} for f in rust
            ],
        }),
        "c_data_sites": complete({
            "files": [{"path": f, "sites": []} for f in copied(unit, [".c"])],
        }),
        "imports": complete({
            "files": [{"path": f, "bare_externs": [], "imports": []} for f in rust],
        }),
        "provider_index": complete({
            "files": [{"path": f, "defined": [], "exports": []} for f in rust],
        }),
        "bindgen_uses": complete({"names": {}, "types": [], "defined": [], "modules": []}),
        "kernel_type_roots": complete(kernel),
        "modules": complete({"files": []}),
        "params": complete({"files": []}),
        "crates": complete({"roots": [{"root": r, "files": []} for r in roots]}),
        "glue": complete({
            "roots": [
                {
                    "root": r,
                    "definitions": {},
                    "bridges": [],
                    "callbacks": [],
                    "indirect": [],
                    "storage": [],
                    "traces": {},
                    "problems": [],
                }
                for r in glue
            ],
            "unqualified": [],
        }),
        "hook_sites": complete({"files": []}),
        "abi": complete({"files": []}),
        "path_attrs": complete({"files": []}),
        "trace_decls": complete({"files": []}),
        "facade_uses": complete({"files": []}),
        "facade_table": complete({"items": []}),
    }


def recorded_facts(unit, provider, crates, recorded, unrecorded):
    """The recorded facts of `unit`, the runtime provider when `provider`,
    in a scan of the runtime crates `crates`; {} for a unit without
    sources, or without a record when `unrecorded`."""
    sources = {}
    for path in copied(unit, RECORDED_SOURCES):
        if path.startswith("patches/"):
            continue
        with open(os.path.join(IN, unit["dir"], path), "rb") as f:
            sources[path] = f.read().decode("utf-8", "replace")
    roots = unit.get("rust_roots", [])
    bindgen = unit.get("bindgen_types", [])
    kernel = unit.get("kernel_types", [])
    for entry in recorded:
        if (
            entry["sources"] == sources
            and entry["roots"] == roots
            and entry.get("bindgen", []) == bindgen
            and entry.get("kernel", []) == kernel
            and entry.get("provider", False) == provider
            and entry["crates"] == crates
        ):
            return entry["facts"]
    if not sources or unrecorded:
        return {}
    request = {
        "sources": sources,
        "roots": roots,
        "bindgen": bindgen,
        "kernel": kernel,
        "provider": provider,
        "crates": crates,
        "facts": {},
    }
    print(
        f"echo: no recorded plugin answer for the sources of {unit['id']}; "
        "record them (scripts/record-scan-answers.py --stderr) or set "
        '{"unrecorded": true} in knobs.json',
        file=sys.stderr,
    )
    print(REQUEST + json.dumps(request, sort_keys=True), file=sys.stderr)
    sys.exit(5)


def unit_result(unit, context, here, recorded, unrecorded):
    rust = copied(unit, [".rs"])
    unsafe_files = []
    for path in rust:
        with open(os.path.join(IN, unit["dir"], path), "rb") as f:
            lines = f.read().decode("utf-8", "replace").split("\n")
        sites = [
            {"line": i + 1, "token": "unsafe"}
            for i, line in enumerate(lines)
            if "ECHO_UNSAFE" in line
        ]
        unsafe_files.append({"path": path, "sites": sites, "undocumented": []})
    facts = source_facts(unit)
    provider = unit["id"] == context["runtime"]["feature"]
    crates = context["runtime"]["crates"]
    facts.update(recorded_facts(unit, provider, crates, recorded, unrecorded))
    facts["unsafe_sites"] = complete({"files": unsafe_files, "stopped": None})
    facts["macro_style"] = complete({"violations": []})
    for kind in PATHS:
        facts[kind] = complete({"files": [{"path": f, "sites": []} for f in rust]})
    entries = [{"gate": gate, "findings": []} for gate in context["gates"]]
    answer = load(os.path.join(here, "answers", unit["id"].replace("/", "__") + ".json"))
    if answer:
        for gate, value in answer.get("gates", {}).items():
            entry = {"gate": gate}
            entry.update(value)
            entries = [entry if e["gate"] == gate else e for e in entries]
        for kind, value in answer.get("facts", {}).items():
            if value is None:
                facts.pop(kind, None)
            else:
                facts[kind] = value
    return {"id": unit["id"], "gates": entries, "facts": facts}


def generate_unit(unit, key, recorded, knobs):
    """The answer for the generate unit `unit` in the context fields
    `key`."""
    override = knobs.get("generate", {}).get(unit["id"])
    if override is not None:
        answer = dict(override)
        answer["id"] = unit["id"]
        return answer
    for entry in recorded:
        if entry["context"] == key and entry["unit"] == unit:
            return entry["result"]
    if knobs.get("unrecorded"):
        return {"id": unit["id"], "files": [], "append": [], "members": [], "flags": {"local_include_dirs": []}}
    print(
        f"echo: no recorded plugin answer for the generate unit {unit['id']}; "
        "record it (scripts/record-scan-answers.py --stderr) or set "
        '{"unrecorded": true} in knobs.json',
        file=sys.stderr,
    )
    print(
        GENERATE_REQUEST + json.dumps({"context": key, "unit": unit}, sort_keys=True),
        file=sys.stderr,
    )
    sys.exit(5)


def export_facts(unit, knobs):
    """The export facts of the built unit `unit` with nothing read, and
    the failure of gate export-records when an object they name is not one
    of the unit's."""
    objects = (unit.get("build") or {}).get("objects", [])
    if any(o.get("glue") for o in objects):
        roots = []
    else:
        roots = [
            os.path.splitext(source)[0] + ".o"
            for o in objects
            for source in o["sources"]
            if source.endswith(".rs")
        ]
    markers = []
    for o in objects:
        if not (o.get("glue") or o.get("exports")):
            continue
        kind = "glue" if o.get("glue") else "native"
        for member in o.get("generated", []):
            file = os.path.splitext(member)[0] + ".o"
            markers.append({"object": o["name"], "kind": kind, "file": file, "names": []})
    owners = [
        {"owner": o["name"], "names": [], "indirect": [], "functions": [], "branches": []}
        for o in objects
        if o.get("glue")
    ]
    present = set(unit.get("objects", []))
    missing = [f for f in roots + [m["file"] for m in markers] if f not in present]
    if missing:
        chain = [f"cannot read {missing[0]}: it is not an object of the unit"]
        unreadable = {"status": "unreadable", "chain": chain}
        facts = {k: unreadable for k in ["export_records", "export_markers", "glue_kcfi"]}
        return facts, {"kind": "unreadable", "chain": chain}
    if knobs.get("drop_record_object"):
        roots = roots[1:]
    if "extra_marker" in knobs:
        name = knobs["extra_marker"]
        markers.append(
            {"object": name, "kind": "native", "file": name + "_exports.gen.o", "names": []}
        )
    if knobs.get("drop_glue_owner"):
        owners = owners[1:]
    facts = {
        "export_records": complete({"objects": roots, "records": []}),
        "export_markers": complete({"objects": markers}),
        "glue_kcfi": complete({"owners": owners}),
    }
    return facts, None


def inspect_unit(unit, context, knobs):
    """The answer for one inspect unit: nothing found, every fact empty."""
    if unit["id"] in knobs.get("inspect", {}):
        return dict(knobs["inspect"][unit["id"]], id=unit["id"])
    for name in unit.get("objects", []):
        with open(os.path.join(IN, unit["dir"], name), "rb") as f:
            f.read()
    for dwarf in unit.get("dwarf", []):
        with open(os.path.join(IN, dwarf["text"]), "rb") as f:
            f.read()
    kind = unit["kind"]
    gates = [
        {"gate": g, "findings": []}
        for g in context["gates"]
        if INSPECT_GATES.get(g, kind) == kind
    ]
    if kind == "built":
        facts = {
            "kcfi": complete({"probes": []}),
            "slot_records": complete({"objects": []}),
            "by_value_uses": complete(
                {"objects": [d["object"] for d in unit.get("dwarf", [])], "uses": []}
            ),
        }
        exports, failure = export_facts(unit, knobs)
        facts.update(exports)
        if failure:
            gates = [
                dict(g, failure=failure, findings=[]) if g["gate"] == "export-records" else g
                for g in gates
            ]
    else:
        facts = {"legacy": complete({"list": "absent"})}
    return {"id": unit["id"], "gates": gates, "facts": facts, "notes": []}


def finish(units, knobs, version):
    """Writes the result of `units`, made bad as knobs.json asks."""
    if "drop_unit" in knobs:
        units = [u for u in units if u["id"] != knobs["drop_unit"]]
    if "extra_unit" in knobs and units:
        extra = json.loads(json.dumps(units[0]))
        extra["id"] = knobs["extra_unit"]
        units.append(extra)
    result = {"schema_version": knobs.get("schema_version", version), "units": units}
    if knobs.get("extra_field"):
        result["later"] = True
    text = json.dumps(result, indent=1, sort_keys=True)
    if knobs.get("huge"):
        text += " " * (17 << 20)
    with open(os.path.join(os.environ["LUNAR_PLUGIN_OUT"], "result.json"), "w") as out:
        out.write(text)


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    with open(os.environ["LUNAR_PLUGIN_CONTEXT"]) as f:
        context = json.load(f)
    stage = context.get("stage")
    version = {
        "scan": 2,
        "generate": GENERATE_SCHEMA_VERSION,
        "inspect": INSPECT_SCHEMA_VERSION,
    }.get(stage)
    if version is None or context.get("schema_version") != version:
        sys.exit(4)
    knobs = load(os.path.join(here, "knobs.json")) or {}
    if knobs.get("crash"):
        print("echo: crashing as knobs.json asks", file=sys.stderr)
        sys.exit(1)
    if knobs.get("sleep"):
        time.sleep(knobs["sleep"])
    if stage == "generate":
        recorded = load(os.path.join(here, "recorded-generate.json"))["entries"]
        key = {k: context[k] for k in ["runtime", "marker", "mode"]}
        units = [generate_unit(u, key, recorded, knobs) for u in context["units"]]
        finish(units, knobs, version)
        return
    if stage == "inspect":
        with open(os.path.join(IN, context["vmlinux"]), "rb") as f:
            f.read()
        units = [inspect_unit(u, context, knobs) for u in context["units"]]
        if "drop_gate" in knobs:
            for u in units:
                u["gates"] = [g for g in u["gates"] if g["gate"] != knobs["drop_gate"]]
        if "drop_fact" in knobs:
            for u in units:
                u["facts"].pop(knobs["drop_fact"], None)
        finish(units, knobs, version)
        return
    recorded = load(os.path.join(here, "recorded.json"))["entries"]
    unrecorded = knobs.get("unrecorded", False)
    units = [
        unit_result(u, context, here, recorded, unrecorded) for u in context["units"]
    ]
    if "drop_gate" in knobs:
        for u in units:
            u["gates"] = [g for g in u["gates"] if g["gate"] != knobs["drop_gate"]]
    if "drop_fact" in knobs:
        for u in units:
            u["facts"].pop(knobs["drop_fact"], None)
    finish(units, knobs, version)


main()
