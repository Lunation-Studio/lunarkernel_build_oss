# SPDX-License-Identifier: Apache-2.0
"""Implementation of toml-fmt.sh; requires only Python's standard library."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


class MissingTool(Exception):
    """A tool the pipeline needs is not installed (exit 127)."""


def executable(name):
    found = shutil.which(str(name))
    if found is None:
        raise MissingTool(f"missing tool: {Path(str(name)).name} (executable not found: {name})")
    # Relative executable paths must also work from the temporary directory.
    return str(Path(found).resolve())


def pipeline(lunar_style, tombi, paths, cwd, quiet):
    for command in (
        [lunar_style, "fix", *paths],
        [tombi, "format", "--offline", *paths],
        [lunar_style, "fix", *paths],
    ):
        result = subprocess.run(command, cwd=cwd, capture_output=quiet, check=False)
        if result.returncode:
            if quiet:
                sys.stdout.buffer.write(result.stdout)
                sys.stderr.buffer.write(result.stderr)
            raise OSError(f"{Path(command[0]).name} {command[1]} exited {result.returncode}")


def check_copies(lunar_style, tombi, paths, cwd):
    with tempfile.TemporaryDirectory(prefix="lunar-toml-fmt-") as directory:
        tree = Path(directory) / "tree"
        copies = {}

        def mirror(path):
            return tree.joinpath(*path.parts[1:])

        def copy_file(path):
            if path not in copies:
                target = mirror(path)
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(path, target)
                copies[path] = target

        def copy_directory(path):
            def walk_error(error):
                raise error

            for root, directories, files in os.walk(path, onerror=walk_error):
                root = Path(root)
                directories[:] = sorted(
                    name for name in directories
                    if name not in (".git", "target") and not (root / name).is_symlink()
                )
                mirror(root).mkdir(parents=True, exist_ok=True)
                for name in sorted(files):
                    source = root / name
                    if name.endswith(".toml") and not source.is_symlink():
                        copy_file(source)

        # Preserve absolute directory relationships, ancestor configurations,
        # and repository boundaries so relative exclusion/keep-order globs have
        # exactly the same meaning when invoked from a nested working directory.
        for path in [cwd, *paths]:
            start = path if path.is_dir() else path.parent
            for parent in [start, *start.parents]:
                mirror(parent).mkdir(parents=True, exist_ok=True)
                if (parent / ".git").exists():
                    (mirror(parent) / ".git").mkdir(exist_ok=True)
                for name in (".lunar-style.toml", "tombi.toml", ".tombi.toml"):
                    config = parent / name
                    if config.is_file():
                        copy_file(config)
        for path in paths:
            if path.is_dir():
                copy_directory(path)
            else:
                copy_file(path)
        pipeline(lunar_style, tombi, [str(mirror(p)) for p in paths], mirror(cwd), True)
        changed = sorted(path for path, copy in copies.items() if path.read_bytes() != copy.read_bytes())
        for path in changed:
            print(f"Would reformat: {path}")
        return 3 if changed else 0


def main():
    parser = argparse.ArgumentParser(
        prog="toml-fmt.sh", description="Run lunar-style fix, tombi format, lunar-style fix."
    )
    parser.add_argument("--check", action="store_true", help="check temporary copies; exit 3 if changed")
    parser.add_argument("--tombi", default="tombi", metavar="BIN", help="tombi executable")
    parser.add_argument("paths", metavar="PATH", nargs="+")
    args = parser.parse_args()
    try:
        default = shutil.which("lunar-style")
        if default is None:
            default = Path(__file__).resolve().parents[3] / "target/debug/lunar-style"
        lunar_style = executable(os.environ.get("LUNAR_STYLE", default))
        tombi = executable(args.tombi)
        paths = list(dict.fromkeys(Path(path).resolve(strict=True) for path in args.paths))
        cwd = Path.cwd()
        if args.check:
            return check_copies(lunar_style, tombi, paths, cwd)
        pipeline(lunar_style, tombi, [str(path) for path in paths], cwd, False)
        return 0
    except MissingTool as error:
        print(f"toml-fmt.sh: {error}", file=sys.stderr)
        return 127
    except (OSError, ValueError) as error:
        print(f"toml-fmt.sh: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    # argparse's usage errors use exit 2; a missing tool exits 127, other wrapper/tool errors 1.
    try:
        sys.exit(main())
    except SystemExit as error:
        sys.exit(1 if error.code == 2 else error.code)
