# lunar-style · TOML 风格检查工具

Check and rewrite the TOML rules that complement tombi in LunarKernel.
The library exposes `check`, `fix`, and `dotted_key_count`, plus
`check_with_options` and `fix_with_options` for a document's style policy.
The standalone binary supports:<br>
<sub>检查并改写 LunarKernel 中用于补充 tombi 的 TOML 格式。库提供 `check`、`fix` 和 `dotted_key_count`，还提供 `check_with_options` 和 `fix_with_options`，用于指定文档的格式规则。可单独运行以下命令。</sub>

```sh
cargo run --locked -p lunar-style -- check tests/fixtures profiles
cargo run --locked -p lunar-style -- fix /tmp/ls-dry
cargo run --locked -p lunar-style -- check --json /tmp/ls-dry
```

Paths can be files or directories. Omitting paths checks the current directory.
Directory traversal finds `.toml` files, skips `.git`, excluded directories and
symbolic links, and deduplicates canonical paths. Explicit file arguments also honor
exclusions. Diagnostics use absolute paths and one-based Unicode line/column
positions. JSON output is an array with `path`, `line`, `column`, `rule`, and
`message`. Fix reports the original findings and returns 0 on success.<br>
<sub>路径可以是文件或目录。省略路径时检查当前目录。遍历目录时查找 `.toml` 文件，跳过 `.git`、被排除的目录和符号链接，并按规范化路径去重。直接指定的文件也遵循排除规则。诊断使用绝对路径，行号和列号从 1 开始，列按 Unicode 字符计数。JSON 输出为数组，每项包含 `path`、`line`、`column`、`rule` 和 `message`。`fix` 报告修复前发现的问题，成功时返回 0。</sub>

Exit codes are 0 for success, 3 for check findings, 1 for input/output or TOML
errors, and 4 for usage or configuration errors. A failed file does not stop
independent files from being processed.<br>
<sub>成功时退出码为 0，检查发现问题时为 3，输入输出或 TOML 出错时为 1，用法或配置出错时为 4。单个文件处理失败不影响其他独立文件的处理。</sub>

The repository root is the nearest ancestor containing `.git`. Its optional
`.lunar-style.toml` accepts these settings:<br>
<sub>仓库根目录是包含 `.git` 的最近上级目录。根目录可放置 `.lunar-style.toml`，支持以下设置。</sub>

```toml
exclude = ["generated/**", "**/testdata/*.toml"]
keep_order_files = ["**/config.toml"]
keep_order_keys = ["preset", "defconfig", "vendor_slots"]
inline_array_keys = ["range"]
align_max_padding = 0
```

Without `.git`, the nearest ancestor containing that configuration is used.
Globs are relative to the root and support `*`, `?`, `**`, `**/`, character
classes/ranges, and backslash escapes. Brace expansion and negation of whole
patterns are not supported. The root configuration itself is always excluded.<br>
<sub>找不到 `.git` 时，使用包含该配置文件的最近上级目录作为根目录。Glob 模式相对于根目录，支持 `*`、`?`、`**`、`**/`、字符类、字符范围和反斜杠转义。不支持花括号展开或对整个模式取反。根目录的配置文件始终排除。</sub>

The globs of `[files] exclude` in the root `tombi.toml` are excluded too, so the
TOML files that neither tombi nor lunar-style formats are listed once (this
repository and the vendor repository list `**/Cargo.toml` and `target/**`).
When that list is given, it is the only one; a directory that an exclusion
`<directory>/**` covers is not traversed. Without `tombi.toml` or without a
`[files] exclude` in it, the built-in exclusions apply: `**/Cargo.toml`, and
`target` directories at any depth.<br>
<sub>根目录 `tombi.toml` 的 `[files] exclude` 里的 glob 也排除，tombi 和 lunar-style 都不排版的 TOML 文件因此只写一处（本仓库和 vendor 仓库写的是 `**/Cargo.toml` 和 `target/**`）。有这份清单时只用它，排除规则 `<目录>/**` 覆盖的目录不进入遍历。没有 `tombi.toml` 或其中没有 `[files] exclude` 时用内置排除：`**/Cargo.toml`，以及任意深度的 `target` 目录。</sub>

The ordering and inline array exceptions shown above are the defaults. Each configured exception
list replaces its default; an empty list disables that exception. A matching
file keeps written order at every level, except that a `title` key moves to the
front of its group in each table (no reader takes meaning from its position). A
table under a matching decoded key,
at any depth, keeps written order throughout its descendants, including tables
inside arrays. These exceptions protect the file order consumed by lunar-core
for configuration options, presets, defconfig, and vendor slots. They affect
only R7; other checks and rewrites still apply. `keep_order_files` uses the same
root-relative globs as `exclude`; `keep_order_keys` contains literal key names.
`inline_array_keys` contains literal, decoded names matched against the final
component of a key, including dotted keys. It affects only R9.
`files::discover_with_options` resolves these settings per input. The source-only
`check` and `fix` APIs use the default key exceptions; callers use `Options` for
file exceptions or custom key names.<br>
<sub>以上是保留键顺序和允许内联数组的默认例外配置。配置中的每个例外列表都会替换对应的默认列表，空列表会禁用对应的例外。匹配的文件在各层级都保留原有顺序，只有 `title` 键移到所在表中它那一组的最前面（没有读取方依赖它的位置）。无论位于哪一层，解码后键名匹配的表都会保留其下所有层级的原有顺序，包括数组中的表。这些例外保留 lunar-core 读取配置选项、预设、defconfig 和厂商槽位时所依赖的文件顺序。它们只影响 R7，其他检查和改写照常执行。`keep_order_files` 和 `exclude` 一样使用相对于根目录的 glob 模式，`keep_order_keys` 则填写字面键名。`inline_array_keys` 填写解码后的字面键名，用于匹配键的最后一段，对点分键也适用。它只影响 R9。`files::discover_with_options` 为每项输入确定适用的设置。只接收源码文本的 `check` 和 `fix` API 使用默认的键名例外。调用方可通过 `Options` 指定文件例外或自定义键名。</sub>

The checks fall into three groups.<br>
<sub>检查分三组：</sub>

- **Tables and arrays** cover expanded nonempty inline tables (R1), arrays of inline tables (R1b), nonempty arrays in array inline tables (R1c), array tables (R2), nested headers (R3), other array layouts (R9), and root tables (R11).<br>
  <sub>表和数组：展开非空内联表（R1）、包含内联表的数组（R1b）及数组内联表中的非空数组（R1c）。检查表数组（R2）、嵌套表头（R3）、其他数组的布局（R9）和根上的表（R11）。</sub>
- **Keys and values** cover safe quotes on single-line strings (R5), lowercase hexadecimal digits (R6), key order (R7), and dotted keys (R12).<br>
  <sub>键和值：检查单行字符串的引号（R5）、十六进制小写字母（R6）、键顺序（R7）和点分键（R12）。</sub>
- **Comments and whitespace** cover trailing comments (R4), equals-sign spacing and optional alignment (R8), and a blank line above table headers away from the start of the file (R10).<br>
  <sub>注释和空白：检查行尾注释（R4）、等号两侧的空格和可选对齐（R8），以及非文件开头的表头上方的空行（R10）。</sub>

R11 writes every root key whose value is a table as a `[key]` section: the root
holds only scalars and arrays. Fix moves such a table, with the comments directly
above it, in front of the first existing section, in written order; the entries
of the table become the section's entries and its nested tables stay inline.
Existing sections never move, so the result is a fixed point. R12 writes a dotted
key `a.b = 1` as nested inline tables `a = { b = 1 }`, at the root, in sections
and inside inline tables. Assignments that share a first key part merge where the
first of them was written, in written order, and the comments above a later one
move with it; a dotted key at the root then becomes a section by R11. Quoted keys
that contain dots (`"a.b" = 1`) are single keys and stay as they are.<br>
<sub>R11 把值是表的根键一律写成 `[键]` 节：根上只放标量和数组。`fix` 把这样的表连同紧贴其上方的注释移到第一个已有的节前面，按书写顺序排列；表里的项成为节里的项，其中嵌套的表仍写成内联。已有的节从不移动，所以结果是不动点。R12 把点分键 `a.b = 1` 写成嵌套内联表 `a = { b = 1 }`，在根上、节里和内联表里都一样。第一段键名相同的赋值合并到其中第一个所在的位置，按书写顺序排列，后面那些上方的注释随之移动；根上的点分键随后由 R11 改成节。含点的带引号键（`"a.b" = 1`）是单个键，保持不变。</sub>

R1c expands every nonempty array inside an inline table that is an array
element, with one element per line and a trailing comma, even for a single
element. This applies recursively throughout that table's descendants, including
nested tables and arrays. Empty arrays stay empty. For example:<br>
<sub>R1c 展开作为数组元素的内联表中的所有非空数组，每行一个元素，末项也加逗号，即使只有一个元素也一样。此规则递归应用到该表下的所有层级，包括嵌套的表和数组。空数组保持为空。见以下示例。</sub>

```toml
cond = [
  {
    config = "X",
    on = [
      "a.c",
      "b.c",
    ],
  },
]
```

R7 orders `title`, `name`, `kind`, `kernels`, and `pattern` first, in that order, followed
by all other keys in ascending byte order of their decoded, unquoted text. It sorts
root entries, header table entries, and inline tables at every depth, including
inside arrays. Blank lines divide independent groups: entries never cross a
blank line or table header, and header tables themselves stay in place.
Consecutive comment lines directly above an entry move with it; comments
followed by a blank line stay at the group boundary.<br>
<sub>R7 依次将 `title`、`name`、`kind`、`kernels` 和 `pattern` 排在最前面，其余键按解码后不带引号的文本的字节顺序升序排列。它对根级条目、有表头的表中的条目以及任意层级的内联表排序，包括数组中的内联表。空行划分出独立的组。条目不会跨越空行或表头，有表头的表本身也留在原处。紧贴条目上方的连续注释行随条目移动，后接空行的注释留在组的边界处。</sub>

R8 groups consecutive key-value lines in a table body or a multiline inline
table. Blank lines and table headers end a group; comment-only lines and
multiline values do not. Nested inline tables have independent groups. Key
width is the number of characters exactly as written, including quotes, dots,
and escapes. Within a group, keys are clustered by width, not by position:
sorted by width, a key joins the current cluster if it is at most
`align_max_padding` (a nonnegative integer, default 0) wider than the
cluster's narrowest key; otherwise it starts a new cluster. Each cluster is a
run and aligns on its own column, so one long key stands alone while its
neighbours still align. Zero disables alignment and gives every key a single
space before `=`.<br>
<sub>R8 将表体或多行内联表中连续的键值行划为一组。空行和表头结束当前组，纯注释行和多行值不分组。嵌套内联表各自独立分组。键宽按原文的字符数计算，包括引号、点和转义。组内只按键宽划分对齐组。按宽度排序后，如果某个键比当前对齐组中最窄的键宽出的字符数不超过 `align_max_padding`（非负整数，默认值为 0），就加入当前对齐组，否则另起一组。各对齐组分别在自己的列上对齐，因此一个很长的键可以单独成组，旁边的键仍可对齐。设为 0 时禁用对齐，每个键与 `=` 之间只有一个空格。</sub>

Runs of two or more keys align `=` one space beyond the widest key; single-key
runs use `key = value`. There is always exactly one space after `=`. Check
reports R8 at the first key (in source order) of each run with incorrect spacing. Fix changes
only separator whitespace, preserving written keys and value bytes. R8 applies
under every R7 ordering exception and runs after R7, using the resulting order.
Alignment may push lines beyond 100 characters; those lines are left as-is.<br>
<sub>对齐组有两个或更多键时，`=` 对齐到最宽的键加一个空格的位置。只有一个键时使用 `key = value`。`=` 后始终恰好有一个空格。每个间距有误的对齐组，`check` 都在其源码顺序中的第一个键处报告 R8。`fix` 只修改分隔处的空白，保留键的原始写法和值的原始字节。R8 在 R7 的所有顺序例外下仍适用，并在 R7 之后按其结果执行。对齐可能使行长超过 100 个字符，这些行保持原样。</sub>

R9 writes arrays other than those governed by R1b and R1c with one element
per line and a trailing comma at any depth. Empty arrays without comments are
`[]`. A comment-free singleton stays or becomes compact, e.g. `extern = ["lunar"]`,
if it fits in 100 columns. Arrays under `inline_array_keys` can also stay compact
with multiple elements, provided they fit and their nested arrays can be compact.
Width includes indentation, the key and a trailing comma if applicable, but not
optional R8 padding. Arrays containing comments never collapse. Check reports R9
at the opening bracket; fix preserves the values and comments.<br>
<sub>对于不受 R1b 和 R1c 约束的数组，R9 在任意层级都按每行一个元素的格式写入，末项也加逗号。无注释的空数组写作 `[]`。无注释的单元素数组如果能放进 100 列，就保留或改成紧凑写法，例如 `extern = ["lunar"]`。匹配 `inline_array_keys` 的数组即使有多个元素，只要能放进 100 列，且其中嵌套的数组也能采用紧凑写法，就可以保持紧凑。计算宽度时计入缩进、键以及适用时的行尾逗号，可选的 R8 对齐空格不计入。含注释的数组一律不折叠。`check` 在左方括号处报告 R9，`fix` 保留值和注释。</sub>

R10 treats comment lines directly above a header as part of that table, so the
blank line goes above the comments. Check reports R10 at the first of those lines;
fix inserts the blank line.<br>
<sub>R10 将紧贴表头上方的注释行视为表的一部分，因此空行放在注释上方。`check` 在这些行的第一行报告 R10，`fix` 插入空行。</sub>

`toml_parser::parser::parse_document` sends lossless spans through an
`EventReceiver`. The rewriter moves comments, resolves table headers into a
physical table tree, appends moved blocks to their parent, and splices container
punctuation and scalar replacements into the original text. It never serializes
TOML values.<br>
<sub>`toml_parser::parser::parse_document` 通过 `EventReceiver` 传出无损的文本区间。改写器移动注释，根据表头构建实际的表树，将移动的块追加到父表，并在原文中插入或替换容器标点和标量。它从不序列化 TOML 值。</sub>

Before returning writable output, it verifies parsed value equality,
the complete multiset of comment texts, and zero remaining style findings.
Multiline string contents are retained.<br>
<sub>返回可写入的结果前，它验证解析后的值相等、全部注释的文本及各自出现次数一致，并确认没有遗留的格式问题。多行字符串的内容保持不变。</sub>

R7 sorts entries generated by table
moves with their destination group, then R8 aligns the resulting runs.<br>
<sub>R7 将移动表所产生的条目与目标组的条目一起排序，随后 R8 对齐各组。</sub>

Run `lunar-style fix`, `tombi format`, then `lunar-style fix`. Tombi 1.11.2 must
have alignment disabled, TOML 1.1 enabled, and a line width of 100:<br>
<sub>依次运行 `lunar-style fix`、`tombi format` 和 `lunar-style fix`。Tombi 1.11.2 必须关闭对齐、启用 TOML 1.1，并将行宽设为 100。</sub>

```toml
toml-version = "v1.1.0"

[format.rules]
array-bracket-space-width = 0
key-value-equals-sign-alignment = false
line-width = 100
```

Tombi reads configuration from its working directory. Lunar-style expands
arrays that must wrap and writes their trailing commas directly.
Leave schema key sorting disabled: tombi 1.11.2 can attach a comment to the wrong
inline-table entry while sorting. Lunar-style handles order and comment movement;
tombi handles wrapping and general spacing. The final fix restores R8 alignment.<br>
<sub>Tombi 从工作目录读取配置。Lunar-style 展开必须换行的数组，并直接写入末项后的逗号。请保持按 schema 排序键的功能关闭。tombi 1.11.2 排序时可能把注释归到错误的内联表条目上。Lunar-style 负责排序和移动注释，tombi 负责换行和常规间距。最后一次 `fix` 恢复 R8 对齐。</sub>

Use the pipeline wrapper for both local formatting and future CI checks:<br>
<sub>本地格式化和今后的 CI 检查都使用流水线封装。</sub>

```sh
cargo build --locked -p lunar-style
crates/style/scripts/toml-fmt.sh profiles tests/fixtures
crates/style/scripts/toml-fmt.sh --check --tombi /path/to/tombi profiles
```

The wrapper requires Bash and Python 3 (standard library only). It uses
`lunar-style` from `PATH`, falling back to this checkout's `target/debug/lunar-style`;
set `LUNAR_STYLE=/path/to/lunar-style` to override it. `--tombi BIN` selects tombi
(default `tombi` from `PATH`); formatting uses `--offline`. Run from the directory
whose tombi configuration should apply. Paths may be files or directories.
Without `--check`, the three stages run in place. With `--check`, they run on
temporary copies preserving TOML paths, ancestor configurations, and repository
boundaries, then compare bytes. It lists changed files and exits 3 if any would
change, 0 if clean, 127 when lunar-style or tombi is missing (stderr says
`missing tool: <name>`), or 1 on other tool/input/configuration errors. Originals are untouched
in check mode. Use this instead of `tombi format --check`: tombi alone removes
R8's padding, while the complete pipeline has a fixed point.<br>
<sub>封装需要 Bash 和 Python 3（仅用标准库）。它优先使用 `PATH` 中的 `lunar-style`，找不到时使用当前检出目录下的 `target/debug/lunar-style`。可设置 `LUNAR_STYLE=/path/to/lunar-style` 覆盖这一选择。`--tombi BIN` 指定 tombi 可执行文件（默认使用 `PATH` 中的 `tombi`），格式化时使用 `--offline`。在要采用其 tombi 配置的目录中运行。路径可以是文件或目录。不带 `--check` 时，三个阶段直接处理原文件。带 `--check` 时，三个阶段在保留 TOML 路径、上级目录配置和仓库边界的临时副本上运行，再逐字节比较。它列出会发生变化的文件，有改动时退出码为 3，无改动时为 0，缺 lunar-style 或 tombi 时为 127（stderr 写 `missing tool: <name>`），其他工具、输入或配置出错时为 1。检查模式不改动原文件。用这个封装代替 `tombi format --check`。单独运行 tombi 会移除 R8 的对齐空格，完整流水线则有不动点。</sub>

Tests cover each rule, comments and blank groups, key order, array-table nesting,
root tables, dotted-key nesting and collisions, CRLF/BOM, NaN, value guards, idempotence, CLI errors and
exclusions, and all repository fixtures/profiles. Integration tests check the
fix/tombi/fix/check fixed point, recursive R1c arrays, R7 priority keys, R8 runs, R9 layout,
the wrapper's check/error behavior, and comment attachments with tombi 1.11.2.
They skip the external-tool checks when that version is unavailable.<br>
<sub>测试覆盖每条规则、注释和空行分组、键顺序、表数组嵌套、根上的表、点分键的嵌套和冲突、CRLF/BOM、NaN、值保护、幂等性、CLI 错误和排除规则，以及仓库中的所有夹具和 profile。集成测试验证 `fix`、tombi、`fix`、`check` 流程的不动点、R1c 的递归数组处理、R7 的优先键、R8 的对齐组、R9 的布局、封装的检查和错误处理行为，以及 tombi 1.11.2 对注释归属的处理。该版本不可用时，会跳过涉及外部工具的检查。</sub>
