# Code and config format

Chinese copy: [STYLE.zh-CN.md](STYLE.zh-CN.md).

Follow these rules for Rust and TOML in this repository. Apply them when writing new code to avoid cleanup later. For kernel-side C, Rust, and TOML rules (in the vendor repository), see `STYLE.md` in `lunarkernel_vendor_oss`. Both repositories use the same TOML rules.

```sh
scripts/fmt.sh            # cargo fmt, then format TOML (lunar-style fix → tombi format → lunar-style fix)
scripts/fmt.sh --check    # Check only. CI runs this command.
```

The required tools are stable Rust and `tombi` 1.11.2 (`pip install tombi==1.11.2` or `pipx install tombi==1.11.2`). The script builds `lunar-style` when it runs.

## Rust (host tools)

- Run `cargo fmt` on stable with the default edition 2024 style. Omit `rustfmt.toml`. `cargo clippy --all-targets -- -D warnings` must report zero warnings.
- Use only stable features. The minimum version is Rust 1.89. Omit `rust-toolchain.toml`.
- Accept a lint only with `#[expect(<lint>, reason = "...")]`, which fails once the lint no longer fires. Clippy denies `#[allow(...)]` and lint attributes without a `reason` (`allow_attributes`, `allow_attributes_without_reason` in the workspace `Cargo.toml`). Rust text that lunar generates for kernel builds is not covered.

## TOML

Use TOML 1.1 throughout. The configuration is in `tombi.toml` at the repository root. `lunar-style` (`crates/style`) enforces the rules that tombi cannot handle.

- Leave subtables unindented. Use one space on each side of the equals sign. Leave equals signs unaligned.
- Leave one blank line between tables. Comments immediately above a table header belong to that table. Put the blank line above those comments.
- Use a line width of 100. Leave no spaces just inside the brackets of a single-line array, as in `["a", "b"]`. Write empty arrays as `[]`.
- For arrays with two or more items, put one item per line and use a trailing comma. Apply this rule recursively at each level. Numeric pairs such as `range` are an exception. Keep them on one line if they fit. Keep single-item arrays on one line unless they exceed the line width or contain comments. In those cases, use one item per line.
- Top-level tables are sections; tables inside sections are inline:
  - Start the file with its top-level scalars and arrays. An array stays at the top level even when its items are inline tables. Write every top-level key whose value is a table as a `[key]` section. Do not write `key = { ... }` at the top level.
  - Inside a section, write every value that is a table as an expanded inline table, at any depth. Always expand inline tables to one item per line with a trailing comma.
  - Do not write `[a.b]` headers, dotted keys (`a.b = ...`), or `[[x]]`. Group multiple items of the same kind in an array of inline tables. In inline tables inside arrays, always expand nonempty array values, even single-item arrays. Apply this rule recursively at each level.
  - Leave keys unquoted where TOML allows it. Quote the keys that need quotes, such as keys that contain `.` or `/` (`"android16-6.12"`, `"core/hooks"`), with double quotes.
- Put `title`, `name`, `kind`, `kernels`, and `pattern` first, then sort the remaining keys alphabetically. Preserve the order as written throughout `config.toml`, except that `title` comes first in each table, and in tables under `preset`, `defconfig`, and `vendor_slots`. The order is significant. Sections keep the order in which they are written; `lunar-style` moves a table out of the top level in front of the first section.
- Put comments on the preceding line. Avoid end-of-line comments.
- Use double quotes for strings. Use single-quoted literals when the contents include backslashes. Use lowercase hexadecimal digits (`0xff`).
- Set `authors` to `"LunarKernel Developers"`. Keep author entries inherited from upstream as written.

The following files are exempt from formatting.

- `Cargo.toml` first gained TOML 1.1 read support in Cargo 1.94. This repository's minimum Rust version is 1.89.
- Cargo generates and maintains `Cargo.lock` and determines its format.

For Python scripts that read TOML, use `tomli>=2.4` on versions earlier than Python 3.15 (for example, `scripts/check-profile-plans.py` and `scripts/cloud-cache.py`).

Before writing generated TOML (`lunar.lock`, a module set's `meta.toml`, and `sources/<id>.toml`), `lunar` runs it through `lunar-style` so the output already follows these rules.

## Documentation language

- The documents under `docs/` have a directory per language: `docs/en/X.md` is in English, and its Chinese copy is `docs/zh-CN/X.md`, at the same path. Elsewhere, every `X.md` other than a `README.md` is in English, and its Chinese copy is `X.zh-CN.md` beside it. The line under the title of an English document links to its Chinese copy, which says the same in Chinese and keeps code, commands, and identifiers unchanged. Where the two differ, the English version wins. A commit that changes one updates the other.
- Every `README.md` outside `docs/en/` and `docs/zh-CN/` holds both languages and has no `README.zh-CN.md`. `docs/README.md` is the index of the documents. A heading reads `<English> · <Chinese>`. Each English paragraph or list item ends with `<br>`, and the next line holds the same text in Chinese in `<sub>`, indented like the item. A table cell that has words reads `<English><br><sub><Chinese></sub>`. Code blocks appear once, in English.
- The root `README.md` also has single-language copies, `docs/en/README.md` and `docs/zh-CN/README.md`, made from it: the English copy keeps the English text, and the Chinese copy puts the text of each `<sub>` in place of the English. Its language switcher, a line under the badges of the centered title block, links the three. Edit only the root `README.md`; `scripts/fmt.sh` rewrites the copies.
- `scripts/fmt.sh` runs `scripts/check-doc-lang.py`: any Chinese character or full-width punctuation in an English document (`*.md` except `*.zh-CN.md` and the files under `docs/zh-CN/`) is an error. In a `README.md`, Chinese may stand only inside `<sub>`, after ` · ` in a heading and in the language switcher of the root README. With `--check`, a copy that differs from what the root `README.md` makes is also an error.
