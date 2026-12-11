#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check where Chinese text appears in Markdown documents.

`README.md` is bilingual, with Chinese inside `<sub>` or after ` · ` in a
heading. Other `X.md` files are English, and so is every document under docs/en/.
Their Chinese copies are not checked: `X.zh-CN.md` beside the file, or for
docs/en/X.md the same path under docs/zh-CN/. Link targets may name Chinese
anchors. The `fmt:doc-lang` entries of
`allow/format.toml` name documents that may be in Chinese only
(docs/en/spec/allow.md).

The root README.md also has single-language copies, docs/en/README.md and
docs/zh-CN/README.md, made from it: its language switcher line links the three,
and a copy that differs from what README.md makes is a finding. --write
rewrites the copies first (scripts/fmt.sh without --check passes it). Usage:
scripts/check-doc-lang.py [--write | --self-test]. Exit status: 0 clean, 2 a
bad entry file, 3 findings.
"""

import posixpath
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENTRIES = Path("allow/format.toml")
CHECK = "fmt:doc-lang"
# Chinese characters and the CJK and full-width punctuation used with them.
CHINESE = re.compile("[　-〿㐀-䶿一-鿿豈-﫿"
                     "＀-￯\U00020000-\U0002ffff]")
SHOWN = 5
LINK_TARGET = re.compile(r"\]\([^)\s]*\)")
SUB = re.compile(r"<sub>.*?</sub>")
HEADING = re.compile(r"^(#{1,6} .*?) · .*$")

# The single-language copies of the root README.md. They are written from it and
# compared with it, so that the three files keep the same text.
COPIES = {"en": "docs/en/README.md", "zh-CN": "docs/zh-CN/README.md"}
# The documents directory has a directory per language, with the same paths in each.
ENGLISH_DOCS = "docs/en/"
CHINESE_DOCS = "docs/zh-CN/"
COPY_NOTE = "<!-- Generated from the root README.md. Edit that file instead. -->"
# The language switcher: links to README files separated by " | ". In the root README its link
# texts may be in either language.
SWITCHER = re.compile(r"\[[^\]]+\]\([^)\s]*README\.md\)(?: \| \[[^\]]+\]\([^)\s]*README\.md\))+")
FENCE = re.compile(r"\s*(`{3,}|~{3,})")
SUB_LINE = re.compile(r"((?:\s*>)*\s*)<sub>(.*)</sub>\s*")
ITEM = re.compile(r"(?:\s*>)*\s*(?:[-*+]|\d+[.)]) ")
PREFIX = re.compile(r"((?:\s*>)*\s*(?:(?:[-*+]|\d+[.)]) (?:\[[ xX]\] )?)?)(.*)")
HEADING_PAIR = re.compile(r"(#{1,6} )(.*?) · (.*)")
CELL_PAIR = re.compile(r"(\s*)(.*?)<br><sub>(.*)</sub>(\s*)")
LINK = re.compile(r"(\]\()([^)\s]+)((?:\s+(?:\"[^\"]*\"|'[^']*'|\([^)]*\)))?\))")
REFERENCE = re.compile(r"(\s*\[(?!\^)[^\]]+\]:\s+)(\S+)")
HTML_LINK = re.compile(r"((?:href|src)=[\"'])([^\"']+)([\"'])")
CODE_SPAN = re.compile(r"(`+[^`]*`+)")
SCHEME = re.compile(r"[A-Za-z][A-Za-z0-9+.-]*:")


def has_switcher(text):
    """Whether the root README links both copies from a language switcher line."""
    return any(SWITCHER.fullmatch(line.strip()) and all(f"]({copy})" in line for copy in COPIES.values())
               for line in text.splitlines())


def cells(row):
    """The cells of a table row split at `|` outside code spans and escapes, with the outer
    empty parts kept, so that "|".join() gives the row back."""
    parts, start, code, i = [], 0, False, 0
    while i < len(row):
        if row[i] == "\\":
            i += 2
            continue
        if row[i] == "`":
            code = not code
        elif row[i] == "|" and not code:
            parts.append(row[start:i])
            start = i + 1
        i += 1
    parts.append(row[start:])
    return parts


def relocated(target, directory):
    """A link target of the root README as seen from `directory`; None for an in-page anchor,
    whose heading has another name in each copy."""
    if SCHEME.match(target) or target.startswith("/"):
        return target
    path, mark, fragment = target.partition("#")
    if not path:
        return None
    moved = posixpath.relpath(posixpath.normpath(path), directory)
    if path.endswith("/"):
        moved += "/"
    return moved + mark + fragment


def single_language(text, lang):
    """The copy of the bilingual root README `text` in `lang` (a key of COPIES) and a list of
    `line N: problem` strings. English drops the <sub> lines, the <br> before them, the Chinese
    of the table cells and the part of a heading after ` · `; Chinese puts that text in place
    of the English. Code blocks and lines without Chinese stay as they are. Relative link
    targets are rewritten for the directory of the copy, except inside code."""
    chinese = lang != "en"
    text = text.replace("\r\n", "\n")
    out = []  # (line, inside a code block, source line number)
    problems = []
    fence = None
    floor = 0  # the first output line that may still belong to the current paragraph
    for number, line in enumerate(text.split("\n"), 1):
        if fence:
            out.append((line, True, number))
            if re.fullmatch(r"\s*" + re.escape(fence) + re.escape(fence[0]) + r"*\s*", line):
                fence = None
                floor = len(out)
            continue
        if match := FENCE.match(line):
            fence = match.group(1)
            out.append((line, True, number))
            continue
        sub = SUB_LINE.fullmatch(line)
        if sub and "<sub>" not in sub.group(2):
            if len(out) <= floor or not out[-1][0].rstrip().endswith("<br>"):
                problems.append(f"line {number}: a <sub> line must follow English text that ends with <br>")
                continue
            if chinese:
                start = len(out) - 1
                # English text over several lines: plain lines only, not an HTML tag, an image
                # or the [!NOTE] line of an alert before it.
                while (start > floor and not ITEM.match(out[start][0])
                       and not PREFIX.fullmatch(out[start - 1][0]).group(2).startswith(("[!", "<", "!["))):
                    start -= 1
                prefix = PREFIX.fullmatch(out[start][0]).group(1)
                english = " ".join(PREFIX.fullmatch(old)[2] for old, _, _ in out[start:])
                english = english.rstrip().removesuffix("<br>").rstrip()
                words = sub.group(2).strip()
                # English that is one emphasized span keeps the emphasis.
                for mark in ("**", "*"):
                    inner = english[len(mark):-len(mark)]
                    if (english.startswith(mark) and english.endswith(mark) and inner
                            and mark[0] not in inner and not words.startswith(mark[0])):
                        words = mark + words + mark
                        break
                del out[start:]
                out.append((prefix + words, False, number))
            else:
                last, _, at = out[-1]
                out[-1] = (last.rstrip().removesuffix("<br>").rstrip(), False, at)
            floor = len(out)
            continue
        if not line.strip():
            out.append((line, False, number))
            floor = len(out)
            continue
        if heading := HEADING_PAIR.fullmatch(line):
            line = heading.group(1) + heading.group(3 if chinese else 2)
            out.append((line, False, number))
            floor = len(out)
            continue
        if line.lstrip().startswith("|"):
            parts = []
            for cell in cells(line):
                if pair := CELL_PAIR.fullmatch(cell):
                    cell = pair.group(1) + pair.group(3 if chinese else 2) + pair.group(4)
                parts.append(cell)
            out.append(("|".join(parts), False, number))
            floor = len(out)
            continue
        out.append((line, False, number))
    directory = posixpath.dirname(COPIES[lang])

    def move(match, target_group, at):
        target = relocated(match.group(target_group), directory)
        if target is None:
            problems.append(f"line {at}: the in-page link {match.group(target_group)} has no target "
                            "in the single-language copies; link another file")
            return match.group(0)
        return match.group(target_group - 1) + target + "".join(match.groups()[target_group:])

    lines = []
    for line, code, at in out:
        if not code:
            parts = CODE_SPAN.split(line)
            for i in range(0, len(parts), 2):
                part = LINK.sub(lambda m: move(m, 2, at), parts[i])
                part = HTML_LINK.sub(lambda m: move(m, 2, at), part)
                if i == 0 and REFERENCE.match(part):
                    part = REFERENCE.sub(lambda m: move(m, 2, at), part, count=1)
                parts[i] = part
            line = "".join(parts)
        lines.append(line)
    if fence:
        problems.append("the last code block is not closed")
    return COPY_NOTE + "\n\n" + "\n".join(lines), problems


def findings(text, path):
    """Return a finding per line with Chinese text outside the allowed regions."""
    filename = Path(path).name
    readme = filename == "README.md" and not path.startswith(ENGLISH_DOCS)
    if readme:
        where = "outside <sub> in a README (end the English text with <br> and put the Chinese in <sub>)"
    else:
        if path.startswith(ENGLISH_DOCS):
            copy = CHINESE_DOCS + path.removeprefix(ENGLISH_DOCS)
        else:
            copy = filename.removesuffix(".md") + ".zh-CN.md"
        where = f"in an English document (Chinese goes in {copy})"
    switcher = path == "README.md"
    lines = []
    for number, line in enumerate(text.splitlines(), 1):
        if switcher and SWITCHER.fullmatch(line.strip()):
            continue
        line = LINK_TARGET.sub("]()", line)
        if readme:
            line = HEADING.sub(r"\1", SUB.sub("", line))
        if CHINESE.search(line):
            lines.append(number)
    out = [f"{path}:{number}: Chinese text {where}" for number in lines[:SHOWN]]
    if len(lines) > SHOWN:
        out.append(f"{path}: {len(lines) - SHOWN} more lines with Chinese text")
    return out


def glob_match(path, pattern):
    """Match a repository-relative path with the globs of lunar: `*` and `?` stay within one
    component, `**` spans directories, `[a-z]` and `[!a-z]` are character classes and a
    backslash escapes the next character."""
    regex = ""
    i = 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            regex += "(?:.*/)?"
            i += 3
        elif pattern.startswith("**", i):
            regex += ".*"
            i += 2
        elif pattern[i] == "[" and (end := pattern.find("]", i + 2)) != -1:
            negated = pattern[i + 1] in "!^"
            body = pattern[i + 1 + negated:end]
            regex += "[" + ("^" if negated else "") + body.replace("\\", "\\\\").replace("^", "\\^") + "]"
            i = end + 1
        elif pattern[i] == "\\" and i + 1 < len(pattern):
            regex += re.escape(pattern[i + 1])
            i += 2
        else:
            c = pattern[i]
            regex += "[^/]*" if c == "*" else "[^/]" if c == "?" else re.escape(c)
            i += 1
    return re.fullmatch(regex, path) is not None


def toml_reader():
    """A TOML 1.1 reader (entries are multi-line inline tables): tomllib from Python 3.15 on,
    tomli >= 2.4 before; None without one."""
    if sys.version_info >= (3, 15):
        return tomllib
    try:
        import tomli
        tomli.loads("t = {\n  a = 1,\n}\n")
    except (ImportError, tomllib.TOMLDecodeError, ValueError):
        return None
    return tomli


def skipped_scopes(text):
    """The scopes of the fmt:doc-lang entries in the text of an entry file. lunar check --all
    checks the fields of every entry; only the scope matters here."""
    reader = toml_reader()
    if reader is None:
        print(f"doc-lang: reading {ENTRIES} (TOML 1.1) on Python < 3.15 needs tomli >= 2.4 "
              "for the system Python (fmt.sh runs python3 -I): "
              "python3 -m pip install \"tomli>=2.4\"", file=sys.stderr)
        sys.exit(2)
    try:
        data = reader.loads(text)
    except ValueError as error:
        print(f"doc-lang: {ENTRIES}: {error}", file=sys.stderr)
        sys.exit(2)
    entries = data.get("allow", [])
    return [e["scope"] for e in entries
            if isinstance(e, dict) and e.get("check") == CHECK and isinstance(e.get("scope"), str)]


def skipped(path, scopes):
    return any(scope == "**" or glob_match(path, scope) for scope in scopes)


def documents():
    out = subprocess.run(
        ["git", "-C", str(ROOT), "ls-files", "-z", "--cached", "--others", "--exclude-standard",
         "--", "*.md"],
        capture_output=True, check=True,
    ).stdout
    return sorted(p for p in out.decode().split("\0")
                  if p and not p.endswith(".zh-CN.md") and not p.startswith(CHINESE_DOCS)
                  and p not in COPIES.values()
                  and (ROOT / p).is_file())


def readme_copies(write=False):
    """Findings for the single-language copies of the root README.md, which are compared
    with what it makes instead of being checked for Chinese text. With `write`, the copies
    that differ are rewritten first."""
    source = ROOT / "README.md"
    if not source.is_file():
        return []
    text = source.read_bytes().decode("utf-8")
    out = []
    if not has_switcher(text):
        out.append("README.md: no language switcher (a line of links to README.md, "
                   + " and ".join(COPIES.values()) + ", separated by \" | \")")
    problems = []
    for lang, copy in COPIES.items():
        made, found = single_language(text, lang)
        problems += [p for p in found if p not in problems]
        if found:
            continue
        path = ROOT / copy
        if path.is_file() and path.read_bytes().replace(b"\r\n", b"\n") == made.encode("utf-8"):
            continue
        if write:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(made.encode("utf-8"))
            print(f"doc-lang: wrote {copy}", file=sys.stderr)
        else:
            out.append(f"{copy}: differs from what README.md makes "
                       "(run scripts/check-doc-lang.py --write)")
    return [f"README.md: {p}" for p in problems] + out


def self_test():
    cases = [
        ("# Title\n\nPlain English -> arrows, — dashes, é accents.\n", 0),
        ("# Title\n\n中文\n", 1),
        ("Comma，\n", 1),
        ("Quote 「X」\n", 1),
        ("```\n# 注释\n```\n", 1),
        ("".join(f"中 {n}\n" for n in range(7)), SHOWN + 1),
    ]
    readme_cases = [
        ("## About · 简介\n\nText.<br>\n<sub>中文</sub>\n", 0),
        ("| Path<br><sub>路径</sub> |\n", 0),
        ("- Item.<br>\n  <sub>中文</sub>\n", 0),
        ("See [x](a/README.md#x--中文).\n", 0),
        ("Text 中文<br>\n", 1),
        ("# Title 中文\n", 1),
        ("<sub>中</sub> 文\n", 1),
        ("```\n# 注释\n```\n", 1),
    ]
    for text, expected in cases:
        found = findings(text, "dir/GUIDE.md")
        assert len(found) == expected, (text, found)
    for text, expected in readme_cases:
        found = findings(text, "dir/README.md")
        assert len(found) == expected, (text, found)
    assert findings("## A · 中\n", "dir/GUIDE.md")
    assert "GUIDE.zh-CN.md" in findings("中\n", "dir/GUIDE.md")[0]
    assert "docs/zh-CN/a/GUIDE.md)" in findings("中\n", "docs/en/a/GUIDE.md")[0]
    assert findings("<sub>中</sub>\n", "docs/en/a/README.md")
    assert "<sub>" in findings("中\n", "dir/README.md")[0]
    if toml_reader() is not None:
        scopes = skipped_scopes(
            'allow = [\n  {\n    check = "fmt:doc-lang",\n    scope = "notes/**/*.md",\n  },\n'
            '  {\n    check = "fmt:all",\n    scope = "README.md",\n  },\n]\n')
        assert scopes == ["notes/**/*.md"], scopes
        assert skipped("notes/a/b.md", scopes) and skipped("notes/b.md", scopes)
        assert not skipped("README.md", scopes) and not skipped("docs/notes/b.md", scopes)
    assert glob_match("a/b.md", "a/[!d].md") and not glob_match("a/d.md", "a/[!d].md")
    switcher = "[Bilingual · 双语](README.md) | [English](docs/en/README.md) | [简体中文](docs/zh-CN/README.md)\n"
    assert not findings(switcher, "README.md") and findings(switcher, "dir/README.md")
    assert has_switcher(switcher) and not has_switcher("[English](docs/en/README.md)\n")
    bilingual = (switcher + "\n# Name · 名字\n\n**Tagline.**<br>\n<sub>标语</sub>\n\n"
                 "> [!NOTE]\n> Note.<br>\n> <sub>注意</sub>\n\n"
                 "First line,\nsecond line.<br>\n<sub>第一行</sub>\n\n"
                 "- Item [a](docs/a.md).<br>\n  <sub>条目 [a](docs/a.zh-CN.md)</sub>\n"
                 "- Plain item.\n\n"
                 "| Key<br><sub>键</sub> | `a|b` |\n| --- | --- |\n\n"
                 "```sh\n# keep<br>\n<sub>x</sub>\n```\n\n"
                 "![badge](https://x/y.svg) [L](LICENSE#top) [d](docs/ref/) <img src=\"a.png\">\n")
    en, problems = single_language(bilingual, "en")
    assert not problems, problems
    assert en == (COPY_NOTE + "\n\n"
                  "[Bilingual · 双语](../../README.md) | [English](README.md) | [简体中文](../zh-CN/README.md)\n"
                  "\n# Name\n\n**Tagline.**\n\n> [!NOTE]\n> Note.\n\nFirst line,\nsecond line.\n\n"
                  "- Item [a](../a.md).\n- Plain item.\n\n| Key | `a|b` |\n| --- | --- |\n\n"
                  "```sh\n# keep<br>\n<sub>x</sub>\n```\n\n"
                  "![badge](https://x/y.svg) [L](../../LICENSE#top) [d](../ref/) <img src=\"../../a.png\">\n"), en
    zh, problems = single_language(bilingual, "zh-CN")
    assert not problems, problems
    assert zh == (COPY_NOTE + "\n\n"
                  "[Bilingual · 双语](../../README.md) | [English](../en/README.md) | [简体中文](README.md)\n"
                  "\n# 名字\n\n**标语**\n\n> [!NOTE]\n> 注意\n\n第一行\n\n"
                  "- 条目 [a](../a.zh-CN.md)\n- Plain item.\n\n| 键 | `a|b` |\n| --- | --- |\n\n"
                  "```sh\n# keep<br>\n<sub>x</sub>\n```\n\n"
                  "![badge](https://x/y.svg) [L](../../LICENSE#top) [d](../ref/) <img src=\"../../a.png\">\n"), zh
    more = [
        ("<p>\nTag.<br>\n<sub>标</sub>\n</p>\n", "<p>\n标\n</p>\n"),
        ("![b](x.svg)\nTag.<br>\n<sub>标</sub>\n", "![b](../../x.svg)\n标\n"),
        ("**Tag.**<br>\n<sub>**标**</sub>\n", "**标**\n"),
        ("**Note:** read *this*<br>\n<sub>注意</sub>\n", "注意\n"),
        ("- [ ] Do it.<br>\n  <sub>做</sub>\n", "- [ ] 做\n"),
        ("# A · 中\r\nT.<br>\r\n<sub>文</sub>\r\n", "# 中\n文\n"),
        ("````\n```\n<sub>x</sub>\n````\n", "````\n```\n<sub>x</sub>\n````\n"),
        ("[^1]: See it.\n[r]: docs/r.md\n", "[^1]: See it.\n[r]: ../r.md\n"),
        ("[a](docs/a.md 'T') [b](b.md (T)) <img src='a.png'> `[c](c.md)`\n",
         "[a](../a.md 'T') [b](../../b.md (T)) <img src='../../a.png'> `[c](c.md)`\n"),
    ]
    for text, expected in more:
        made, problems = single_language(text, "zh-CN")
        assert not problems and made == COPY_NOTE + "\n\n" + expected, (text, made, problems)
    for text, problem in [("Text.\n<sub>中</sub>\n", "line 2: a <sub> line"),
                          ("\n<sub>中</sub>\n", "line 2: a <sub> line"),
                          ("See [below](#license).\n", "line 1: the in-page link #license"),
                          ("```\ncode\n", "not closed")]:
        _, problems = single_language(text, "en")
        assert len(problems) == 1 and problem in problems[0], (text, problems)
    print(f"doc-lang: {len(cases) + len(readme_cases)} self-tests passed")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    if sys.argv[1:] not in ([], ["--write"]):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    entries = ROOT / ENTRIES
    scopes = skipped_scopes(entries.read_text(encoding="utf-8")) if entries.is_file() else []
    docs = [p for p in documents() if not skipped(p, scopes)]
    problems = 0
    for path in docs:
        for line in findings((ROOT / path).read_bytes().decode("utf-8"), path):
            print(line)
            problems += 1
    for line in readme_copies(write=sys.argv[1:] == ["--write"]):
        print(line)
        problems += 1
    print(f"doc-lang: {len(docs)} checked, {problems} findings", file=sys.stderr)
    return 3 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
