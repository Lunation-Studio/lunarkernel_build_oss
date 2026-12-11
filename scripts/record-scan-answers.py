#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Record the source facts and the generated files that the lunar-rust
plugin answers for the sources and requests of lunar's tests.

The tests take the facts of the kinds core reads from the plugin from
crates/core/tests/fixtures/scan-plugins/lunar-rust-echo/recorded.json, by
the sources they write and the runtime crates they scan with
(crates/core/tests/support/recorded.rs). A test run with
LUNAR_RECORD_FACTS=<dir> writes the sources that have no record to <dir>;
this script builds the plugin from its sources, hands them to the binary
with the scan protocol the sandbox uses, and adds its answers to the table:

    LUNAR_RECORD_FACTS=/tmp/requests cargo test --workspace
    scripts/record-scan-answers.py --source <plugin dir> --requests /tmp/requests

The echo fixture plugin fails a unit without a record and writes its
request to stderr, on a line that starts with `echo: record: `; --stderr
<file> takes the requests from such lines of a saved test log.

--refresh records every entry of the table again (after a plugin change).
The table keeps a hash of the plugin's sources (--source, the plugin
directory of the vendor tree), and the answers come from the binary that
the script built from exactly those sources: it builds in a target
directory of their hash (below --target-dir), so that no binary of other
sources can stand in, and fails when the sources change while it builds.
--check <plugin dir> fails when the table was recorded with other
sources. The plugin reads its input below /lunar/in, so it runs in bwrap
with the input bound there and nothing else changed.

The answers of the generate stage go to recorded-generate.json next to
the table (--generate-table names another file), with the same hash of
the plugin sources. A request is one unit with the fields of the context
it is rendered in (runtime, marker and mode), as
crates/core/tests/support/recorded_generate.rs writes it: a test run
with LUNAR_RECORD_FACTS=<dir> writes `generate-<hash>.json` files there,
and the echo fixture asks on a stderr line that starts with
`echo: record-generate: `. The script renders each request in its own
run, with no input directory. --refresh and --check cover both tables.
--check also compares the plugin's copies of the protocol files with
crates/plugin-api/src (they may differ in their first lines only: the
license line and the comment that names the original).

--prune <dir> keeps only the entries of both tables that a test run
looked up. A run with LUNAR_RECORD_FACTS=<dir> writes every lookup of
the tests there, with a record or without. The echo fixture looks up in
its sandbox, which keeps nothing of a run that passes: a test run on the
pruned tables shows each record it misses on its request line, so prune
the committed tables again with the log of that run (--stderr, which
may be given more than once) until the tests pass:

    LUNAR_RECORD_FACTS=/tmp/requests cargo test --workspace
    scripts/record-scan-answers.py --prune /tmp/requests
    cargo test --workspace 2>&1 | tee /tmp/run1.log
    git checkout <the two tables>
    scripts/record-scan-answers.py --prune /tmp/requests --stderr /tmp/run1.log
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TABLE = os.path.join(
    ROOT, "crates/core/tests/fixtures/scan-plugins/lunar-rust-echo/recorded.json"
)
# The kinds of fact core takes from the plugin for the tests.
KINDS = [
    "native_exports",
    "header_refs",
    "c_data_sites",
    "imports",
    "provider_index",
    "bindgen_uses",
    "kernel_type_roots",
    "modules",
    "params",
    "crates",
    "glue",
    "hook_sites",
    "abi",
    "path_attrs",
    "trace_decls",
    "facade_uses",
    "facade_table",
]
SCAN_SCHEMA_VERSION = 2
INPUT = "/lunar/in"
# The runtime provider and its crates, as the tests name them; a request
# without crates was made with these.
RUNTIME = "rust/lunar"
RUNTIME_CRATES = ["lunar", "lunar_core"]
# The binary of the plugin package.
BINARY = "lunar-rust"
# The prefix of the echo fixture's stderr line that asks for a record.
ECHO_REQUEST = "echo: record: "
# The files and directories of a plugin directory that make its answers.
PLUGIN_SOURCES = ["Cargo.toml", "Cargo.lock", "build.rs", "src"]
# The name of the table of generate answers, next to the scan table.
GENERATE_TABLE = "recorded-generate.json"
GENERATE_SCHEMA_VERSION = 2
# The prefix of the request files of the generate stage in --requests.
GENERATE_REQUEST = "generate-"
# The prefix of the echo fixture's stderr line that asks for a generate
# record.
ECHO_GENERATE_REQUEST = "echo: record-generate: "
# The plugin's verbatim copies of the protocol files of the build
# repository: plugin file, file below crates/plugin-api/src.
PROTOCOL_COPIES = [
    ("src/protocol.rs", "scan.rs"),
    ("src/facts.rs", "facts.rs"),
    ("src/generate_protocol.rs", "generate.rs"),
]


def load(path):
    with open(path) as f:
        return json.load(f)


def crates_of(entry):
    return entry.get("crates", RUNTIME_CRATES)


def key(entry):
    return json.dumps(
        [
            entry["sources"],
            entry["roots"],
            entry.get("bindgen", []),
            entry.get("kernel", []),
            entry.get("provider", False),
            crates_of(entry),
        ],
        sort_keys=True,
    )


def plugin_source(directory):
    """The hash of the sources of the plugin directory `directory`."""
    files = []
    for name in PLUGIN_SOURCES:
        path = os.path.join(directory, name)
        if os.path.isfile(path):
            files.append(name)
        for parent, dirs, names in os.walk(path):
            dirs.sort()
            for file in sorted(names):
                files.append(os.path.relpath(os.path.join(parent, file), directory))
    if "src" not in {f.split(os.sep)[0] for f in files}:
        sys.exit(f"{directory} has no plugin sources (src/)")
    digest = hashlib.sha256()
    for file in sorted(files):
        with open(os.path.join(directory, file), "rb") as f:
            data = f.read()
        digest.update(file.encode())
        digest.update(b"\0")
        digest.update(str(len(data)).encode())
        digest.update(b"\0")
        digest.update(data)
    return digest.hexdigest()


def build(source, target_root):
    """The plugin binary built from the plugin directory `source`, and the
    hash of its sources: built in a target directory of that hash below
    `target_root`, which only ever builds those sources."""
    want = plugin_source(source)
    target = os.path.join(target_root, want)
    command = [
        "cargo",
        "build",
        "--release",
        "--locked",
        "--manifest-path",
        os.path.join(source, "Cargo.toml"),
        "--target-dir",
        target,
    ]
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode != 0:
        sys.exit(f"cannot build the plugin of {source}: {done.stderr}")
    if plugin_source(source) != want:
        sys.exit(f"the sources of {source} changed while they were built; record again")
    return os.path.join(target, "release", BINARY), want


def unit_id(n, entry):
    """The ID of the `n`th unit, the runtime provider's for its entry."""
    if entry.get("provider"):
        return RUNTIME
    return f"recorded/u{n}"


def context(wanted, crates):
    units = []
    for n, entry in enumerate(wanted):
        units.append({
            "id": unit_id(n, entry),
            "vendor": "lunar",
            "dir": f"u{n}",
            "real": f"/recorded/u{n}",
            "files": sorted(entry["sources"]),
            "unread": [],
            "boundaries": None,
            "rust_roots": entry["roots"],
            "bindgen_types": entry.get("bindgen", []),
            "kernel_types": entry.get("kernel", []),
        })
    return {
        "schema_version": SCAN_SCHEMA_VERSION,
        "stage": "scan",
        "plugin": {
            "name": "lunar-rust",
            "version": "1",
            "dir": "/lunar/plugin",
            "vendor": "lunar",
        },
        "run": {"dir": "/lunar/run"},
        "view": "full",
        "runtime": {"feature": RUNTIME, "crates": crates},
        "gates": [],
        "units": units,
    }


def scan(plugin, wanted):
    """The plugin's facts for each entry of `wanted`: the runtime
    provider's entries one run each, the others one run for each list of
    runtime crates."""
    found = []
    lists = []
    for entry in wanted:
        if crates_of(entry) not in lists:
            lists.append(crates_of(entry))
    for crates in lists:
        others = [
            entry for entry in wanted
            if not entry.get("provider") and crates_of(entry) == crates
        ]
        if others:
            found.extend(scan_run(plugin, others, crates))
    for entry in wanted:
        if entry.get("provider"):
            found.extend(scan_run(plugin, [entry], crates_of(entry)))
    return found


def scan_run(plugin, wanted, crates):
    """The plugin's facts for each entry of `wanted`, in order, in one run
    with the runtime crates `crates`; one of them at most is the runtime
    provider."""
    work = tempfile.mkdtemp(prefix="lunar-record-")
    try:
        inp = os.path.join(work, "in")
        run = os.path.join(work, "run")
        os.makedirs(run)
        for n, entry in enumerate(wanted):
            for path, text in entry["sources"].items():
                target = os.path.join(inp, f"u{n}", path)
                os.makedirs(os.path.dirname(target), exist_ok=True)
                with open(target, "w") as f:
                    f.write(text)
        ctx = os.path.join(work, "context.json")
        with open(ctx, "w") as f:
            json.dump(context(wanted, crates), f)
        command = [
            "bwrap",
            "--ro-bind", "/usr", "/usr",
            "--symlink", "usr/lib", "/lib",
            "--symlink", "usr/lib64", "/lib64",
            "--symlink", "usr/bin", "/bin",
            "--dev", "/dev",
            "--proc", "/proc",
            "--ro-bind", plugin, plugin,
            "--ro-bind", ctx, ctx,
            "--ro-bind", inp, INPUT,
            "--bind", run, run,
            "--unshare-net",
            "--setenv", "LUNAR_PLUGIN_CONTEXT", ctx,
            "--setenv", "LUNAR_PLUGIN_OUT", run,
            plugin,
        ]
        done = subprocess.run(command, capture_output=True, text=True)
        if done.returncode != 0:
            sys.exit(f"the plugin failed ({done.returncode}): {done.stderr}")
        result = load(os.path.join(run, "result.json"))
    finally:
        shutil.rmtree(work)
    by_id = {unit["id"]: unit for unit in result["units"]}
    found = []
    for n, entry in enumerate(wanted):
        facts = by_id[unit_id(n, entry)]["facts"]
        record = {
            "sources": entry["sources"],
            "roots": entry["roots"],
            "crates": crates,
            "facts": {kind: facts[kind] for kind in KINDS if kind in facts},
        }
        if entry.get("bindgen"):
            record["bindgen"] = entry["bindgen"]
        if entry.get("kernel"):
            record["kernel"] = entry["kernel"]
        if entry.get("provider"):
            record["provider"] = True
        found.append(record)
    return found


def echo_requests(path, prefix=ECHO_REQUEST):
    """The requests on the lines of the log `path` that start with
    `prefix`, also where the log shows them escaped in a quoted string."""
    with open(path, errors="replace") as f:
        text = f.read()
    decoder = json.JSONDecoder()
    found = []
    for variant in [text, text.replace('\\"', '"').replace("\\\\", "\\")]:
        at = variant.find(prefix)
        while at >= 0:
            start = at + len(prefix)
            try:
                entry, _ = decoder.raw_decode(variant, start)
                found.append(entry)
            except json.JSONDecodeError:
                pass
            at = variant.find(prefix, start)
    return found


def generate_key(entry):
    return json.dumps([entry["context"], entry["unit"]], sort_keys=True)


def generate_context(entry):
    """The context of the generate request `entry`: its unit alone."""
    context = {
        "schema_version": GENERATE_SCHEMA_VERSION,
        "stage": "generate",
        "plugin": {
            "name": "lunar-rust",
            "version": "1",
            "dir": "/lunar/plugin",
            "vendor": "lunar",
        },
        "run": {"dir": "/lunar/run"},
    }
    context.update(entry["context"])
    context["units"] = [entry["unit"]]
    return context


def generate(plugin, wanted):
    """The plugin's answer for each generate request of `wanted`, one run
    each, with no input directory."""
    found = []
    for entry in wanted:
        work = tempfile.mkdtemp(prefix="lunar-record-")
        try:
            run = os.path.join(work, "run")
            os.makedirs(run)
            ctx = os.path.join(work, "context.json")
            with open(ctx, "w") as f:
                json.dump(generate_context(entry), f)
            command = [
                "bwrap",
                "--ro-bind", "/usr", "/usr",
                "--symlink", "usr/lib", "/lib",
                "--symlink", "usr/lib64", "/lib64",
                "--symlink", "usr/bin", "/bin",
                "--dev", "/dev",
                "--proc", "/proc",
                "--ro-bind", plugin, plugin,
                "--ro-bind", ctx, ctx,
                "--bind", run, run,
                "--unshare-net",
                "--setenv", "LUNAR_PLUGIN_CONTEXT", ctx,
                "--setenv", "LUNAR_PLUGIN_OUT", run,
                plugin,
            ]
            done = subprocess.run(command, capture_output=True, text=True)
            if done.returncode != 0:
                sys.exit(f"the plugin failed ({done.returncode}): {done.stderr}")
            result = load(os.path.join(run, "result.json"))
        finally:
            shutil.rmtree(work)
        units = result["units"]
        if len(units) != 1 or units[0]["id"] != entry["unit"]["id"]:
            sys.exit(f"the plugin answered other units: {[u['id'] for u in units]}")
        found.append({"context": entry["context"], "unit": entry["unit"], "result": units[0]})
    return found


def check_copies(directory):
    """Fails when a protocol copy of the plugin directory `directory`
    differs from its original in crates/plugin-api/src, apart from the
    lines before the original's first line after its license line."""
    if not os.path.isfile(os.path.join(directory, PROTOCOL_COPIES[0][0])):
        return
    for copy, original in PROTOCOL_COPIES:
        with open(os.path.join(ROOT, "crates/plugin-api/src", original)) as f:
            want = f.read().split("\n")[1:]
        path = os.path.join(directory, copy)
        if not os.path.isfile(path):
            sys.exit(f"{path} is missing: the plugin keeps a copy of crates/plugin-api/src/{original}")
        with open(path) as f:
            have = f.read().split("\n")
        if len(have) < len(want) or have[len(have) - len(want):] != want or not all(
            line.startswith("//") for line in have[: len(have) - len(want)]
        ):
            sys.exit(
                f"{path} is not a copy of crates/plugin-api/src/{original}: "
                "only the license line and comments before it may differ"
            )
    print(f"the protocol files of {directory} are copies of crates/plugin-api/src")


def check(table, generate_table, directory):
    """Fails when `table` or `generate_table` (when there is one) was not
    recorded with the sources of the plugin directory `directory`, or
    when its protocol files are not copies of lunar's."""
    check_copies(directory)
    want = plugin_source(directory)
    tables = [table] + ([generate_table] if generate_table else [])
    for one in tables:
        if one["plugin_source"] != want:
            sys.exit(
                f"the recorded answers come from plugin sources {one['plugin_source']}, "
                f"but {directory} has {want}; record them again with --refresh"
            )
    print(f"the recorded answers come from the sources of {directory}")


def prune(args, table, generate_table, generate_path):
    """Keeps the entries of `table` and `generate_table` that the requests
    of the directory `args.prune` and the echo fixture's request lines of
    the logs `args.stderr` look up, and writes both tables."""
    used = set()
    used_generate = set()
    for name in sorted(os.listdir(args.prune)):
        entry = load(os.path.join(args.prune, name))
        if name.startswith(GENERATE_REQUEST):
            used_generate.add(generate_key(entry))
        else:
            used.add(key(entry))
    for log in args.stderr:
        used.update(key(entry) for entry in echo_requests(log))
        used_generate.update(
            generate_key(entry) for entry in echo_requests(log, ECHO_GENERATE_REQUEST)
        )
    before = len(table["entries"])
    table["entries"] = [entry for entry in table["entries"] if key(entry) in used]
    with open(args.table, "w") as f:
        json.dump(table, f, indent=1, sort_keys=True)
        f.write("\n")
    counts = f"scan entries {before} -> {len(table['entries'])}"
    if generate_table is not None:
        before = len(generate_table["entries"])
        generate_table["entries"] = [
            entry for entry in generate_table["entries"] if generate_key(entry) in used_generate
        ]
        with open(generate_path, "w") as f:
            json.dump(generate_table, f, indent=1, sort_keys=True)
            f.write("\n")
        counts += f"; generate entries {before} -> {len(generate_table['entries'])}"
    print(f"pruned: {counts}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--source", help="the plugin directory to build and record with")
    parser.add_argument(
        "--target-dir",
        default=os.path.join(tempfile.gettempdir(), "lunar-record-target"),
        help="where the builds go, one directory for each hash of the plugin sources",
    )
    parser.add_argument("--table", default=TABLE, help="the table to record into")
    parser.add_argument(
        "--generate-table",
        help="the table of generate answers (default: recorded-generate.json next to --table)",
    )
    parser.add_argument("--requests", help="the directory of LUNAR_RECORD_FACTS")
    parser.add_argument(
        "--stderr", action="append", default=[], help="a test log with the echo fixture's requests"
    )
    parser.add_argument("--refresh", action="store_true", help="record the tables again")
    parser.add_argument("--check", metavar="DIR", help="compare the tables with a plugin directory")
    parser.add_argument(
        "--prune", metavar="DIR", help="keep the entries a test run looked up (LUNAR_RECORD_FACTS)"
    )
    args = parser.parse_args()
    table = load(args.table)
    generate_path = args.generate_table or os.path.join(
        os.path.dirname(os.path.abspath(args.table)), GENERATE_TABLE
    )
    generate_table = load(generate_path) if os.path.isfile(generate_path) else None
    if args.check:
        check(table, generate_table, args.check)
        return
    if args.prune:
        prune(args, table, generate_table, generate_path)
        return
    if not args.source:
        parser.error("recording needs --source")
    source = plugin_source(args.source)
    entries = table["entries"]
    generate_entries = generate_table["entries"] if generate_table else []
    stale = [t["plugin_source"] for t in [table, generate_table] if t and t["entries"]]
    if any(recorded != source for recorded in stale) and not args.refresh:
        sys.exit("the plugin sources changed since the table was recorded; use --refresh")
    wanted = {}
    wanted_generate = {}
    if args.refresh:
        for entry in entries:
            wanted[key(entry)] = entry
        entries = []
        for entry in generate_entries:
            wanted_generate[generate_key(entry)] = entry
        generate_entries = []
    if args.requests:
        for name in sorted(os.listdir(args.requests)):
            entry = load(os.path.join(args.requests, name))
            if name.startswith(GENERATE_REQUEST):
                wanted_generate[generate_key(entry)] = entry
            else:
                wanted[key(entry)] = entry
    for log in args.stderr:
        for entry in echo_requests(log):
            wanted[key(entry)] = entry
        for entry in echo_requests(log, ECHO_GENERATE_REQUEST):
            wanted_generate[generate_key(entry)] = entry
    known = {key(entry) for entry in entries}
    new = [entry for k, entry in sorted(wanted.items()) if k not in known]
    known_generate = {generate_key(entry) for entry in generate_entries}
    new_generate = [
        entry for k, entry in sorted(wanted_generate.items()) if k not in known_generate
    ]
    if new or new_generate:
        plugin, built = build(os.path.abspath(args.source), os.path.abspath(args.target_dir))
        if built != source:
            sys.exit(f"the sources of {args.source} changed while they were recorded; record again")
        entries.extend(scan(plugin, new))
        generate_entries.extend(generate(plugin, new_generate))
    entries.sort(key=key)
    table = {"plugin_source": source, "entries": entries}
    with open(args.table, "w") as f:
        json.dump(table, f, indent=1, sort_keys=True)
        f.write("\n")
    if generate_table is not None or generate_entries:
        generate_entries.sort(key=generate_key)
        with open(generate_path, "w") as f:
            json.dump({"plugin_source": source, "entries": generate_entries}, f, indent=1, sort_keys=True)
            f.write("\n")
    print(
        f"recorded {len(new)} new scan entries, {len(entries)} in all; "
        f"{len(new_generate)} new generate entries, {len(generate_entries)} in all"
    )


if __name__ == "__main__":
    main()
