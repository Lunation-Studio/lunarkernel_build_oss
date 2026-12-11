#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check every profile and applicable device layer without building a kernel.

The vendor checkout is read-only. Profile variants live in a temporary project;
all planning goes through `lunar profile show --resolved`, just like a build.
Profiles are every profiles/**/*.toml of the project (--project, default: the
current directory); a profile's device and stock may come from the profiles it
extends, and its source is the one lunar resolves (written in the chain or taken
from the tag).
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

# Profile and device layer pairs that planning must reject, with a label and
# the words the error message must hold.
EXPECTED_REJECTIONS = {
    # The backport profile's sysfs and SFI patches overlap popsicle's.
    ("test/gki-android16-6.12-backport", "popsicle"): (
        "E-REL", ("E-REL", "sysfs_limits_lock", "sfi_tag_limit"),
    ),
    # aurora's 6.1 layer swaps the WLAN modules, which a build with the unsafe
    # force_module_load key never does.
    ("gki-android14-6.1-forceload", "aurora"): (
        "UNSAFE-SWAP", ("swapping modules cannot be combined with the unsafe key", "force_module_load"),
    ),
}

# The device files are TOML 1.1, which tomllib reads only from Python 3.15.
if sys.version_info >= (3, 15):
    import tomllib
else:
    try:
        import tomli as tomllib
    except ImportError:
        sys.exit("check-profile-plans.py: Python < 3.15 needs tomli >= 2.4 (pip install 'tomli>=2.4')")


def read_toml(path):
    with path.open("rb") as stream:
        return tomllib.load(stream)


def inherited(profiles, name, key):
    """`key` of profile `name` or of the nearest profile of its extends chain."""
    seen = set()
    while name in profiles and name not in seen:
        seen.add(name)
        if key in profiles[name]:
            return profiles[name][key]
        name = profiles[name].get("extends")
    return None


def resolved_source(lunar, project, home, name):
    """The source lunar resolves for profile `name`, or None when it cannot."""
    command = [str(lunar), "--project", str(project), "--home", str(home), "--json", "profile", "show", name]
    result = subprocess.run(command, text=True, capture_output=True, timeout=120)
    try:
        return json.loads(result.stdout)["profile"]["source"] or None
    except (json.JSONDecodeError, KeyError, TypeError):
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    root = Path(__file__).resolve().parents[1]
    parser.add_argument("--project", type=Path, default=Path.cwd())
    parser.add_argument("--vendor-dir", type=Path, required=True)
    parser.add_argument("--lunar", type=Path, default=root / "target/debug/lunar")
    parser.add_argument("--report", type=Path, help="Save per-combination JSON evidence")
    args = parser.parse_args()
    project = args.project.resolve()
    vendor = args.vendor_dir.resolve(strict=True)
    lunar = args.lunar.resolve(strict=True)
    # boards/device/<id>/device.toml; the ID is the directory name, and each
    # stock/<firmware>.toml of the device is one variant. Names starting
    # with a dot (editor locks, AppleDouble files) are skipped, as lunar
    # skips them.
    devices = []
    for path in sorted((project / "boards" / "device").glob("*/device.toml")):
        if path.parent.name.startswith("."):
            continue
        data = read_toml(path)
        data["id"] = path.parent.name
        data["stock"] = sorted(
            p.stem
            for p in (path.parent / "stock").glob("*.toml")
            if not p.name.startswith(".")
        )
        devices.append(data)
    records = []
    failures = 0
    scratch_root = project / ".tmp"
    scratch_root.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="profile-plans-", dir=scratch_root) as scratch:
        scratch = Path(scratch)
        for entry in project.iterdir():
            if not entry.name.startswith(".") and entry.name not in {"profiles", "target"}:
                (scratch / entry.name).symlink_to(entry, target_is_directory=entry.is_dir())
        shutil.copytree(project / "profiles", scratch / "profiles")
        # The plugins that `lunar plugin fetch` fetched for the project: the plan
        # hooks of vendor plugins run while the profiles are planned.
        plugin_cache = Path(os.environ.get("LUNAR_HOME") or project / ".lunar") / "plugin-cache"
        if plugin_cache.is_dir():
            (scratch / ".lunar").mkdir()
            (scratch / ".lunar" / "plugin-cache").symlink_to(plugin_cache.resolve(), target_is_directory=True)
        # profiles/<name>.toml, where a name may hold directories (test/<name>).
        paths = {
            path.relative_to(project / "profiles").with_suffix("").as_posix(): path
            for path in sorted((project / "profiles").rglob("*.toml"))
            if not any(part.startswith(".") for part in path.relative_to(project / "profiles").parts)
        }
        profiles = {name: read_toml(path) for name, path in paths.items()}
        for name, profile_path in paths.items():
            profile = dict(profiles[name], name=name)
            source = resolved_source(lunar, scratch, scratch / ".lunar", profile["name"])
            device = inherited(profiles, name, "device")
            stock = inherited(profiles, name, "stock")
            variants = [None] + [
                (d["id"], s)
                for d in devices
                if any(data.get("source", branch) == source for branch, data in d["kernel"].items())
                for s in d["stock"]
                if (d["id"], s) != (device, stock)
            ]
            original = profile_path.read_text()
            target = scratch / "profiles" / profile_path.relative_to(project / "profiles")
            for variant in variants:
                text = original
                layer_device = layer_stock = None
                if variant is not None:
                    layer_device, layer_stock = variant
                    text = re.sub(r"^(device|stock)\s*=.*\n", "", text, flags=re.MULTILINE)
                    text = f"device = {json.dumps(layer_device)}\nstock = {json.dumps(layer_stock)}\n{text}"
                target.write_text(text)
                command = [
                    str(lunar), "--project", str(scratch), "--home", str(scratch / ".lunar"),
                    "--json", "profile", "show", profile["name"], "--resolved",
                    "--vendor-dir", str(vendor),
                ]
                result = subprocess.run(command, text=True, capture_output=True, timeout=120)
                # <device>/<stock>, so the stock files of one device stay apart.
                if layer_device is None and device:
                    layer_device, layer_stock = device, stock
                layer = f"{layer_device}/{layer_stock}" if layer_device else "standalone"
                # These deliberate negative cases must keep being rejected for
                # their reason; any other failure is fatal.
                expected = EXPECTED_REJECTIONS.get((name, layer_device))
                output = result.stdout + result.stderr
                try:
                    message = json.loads(result.stdout).get("error", {}).get("message", "")
                except json.JSONDecodeError:
                    message = ""
                rejected = (
                    expected is not None
                    and result.returncode == 4
                    and "configuration problems" not in message
                    and all(token in message for token in expected[1])
                )
                ok = rejected if expected else result.returncode == 0
                status = f"EXPECTED {expected[0]}" if expected and ok else "PASS" if ok else "FAIL"
                print(f"{status}: {profile['name']} / {layer}", flush=True)
                if not ok:
                    failures += 1
                    print(output.strip(), flush=True)
                records.append({
                    "profile": profile["name"], "device": layer, "status": status,
                    "exit_code": result.returncode, "stdout": result.stdout, "stderr": result.stderr,
                })
            target.write_text(original)
    if args.report:
        args.report.write_text(json.dumps(records, indent=2) + "\n")
    passed = sum(r["status"] == "PASS" for r in records)
    rejected = sum(r["status"].startswith("EXPECTED ") for r in records)
    print(f"Profile plans: {passed} passed, {rejected} expected rejections, {failures} failed")
    return int(failures != 0)


if __name__ == "__main__":
    raise SystemExit(main())
