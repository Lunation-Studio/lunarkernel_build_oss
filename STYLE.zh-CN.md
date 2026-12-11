# 代码与配置格式

英文原文：[STYLE.md](STYLE.md)，两者不一致时以英文版为准。

本仓库的 Rust 和 TOML 都按这里的规则写。新代码一开始就按规则写，不要事后整理。内核侧（vendor 仓库）的 C、Rust、TOML 规则在 `lunarkernel_vendor_oss` 的 `STYLE.md`，TOML 规则两边相同。

```sh
scripts/fmt.sh            # cargo fmt，再跑 TOML 排版（lunar-style fix → tombi format → lunar-style fix）
scripts/fmt.sh --check    # 只检查，CI 跑的就是这个
```

要的工具：stable Rust、`tombi` 1.11.2（`pip install tombi==1.11.2` 或 `pipx install tombi==1.11.2`）。`lunar-style` 由脚本现编。

## Rust（主机工具）

- `cargo fmt`，stable，edition 2024 的默认风格，不加 `rustfmt.toml`；`cargo clippy --all-targets -- -D warnings` 不许有警告。
- 只用 stable 特性，最低 Rust 1.89；不加 `rust-toolchain.toml`。
- 放过某个 lint 只用 `#[expect(<lint>, reason = "...")]`，lint 不再触发时它会报错。clippy 拒绝 `#[allow(...)]` 和不带 `reason` 的 lint 属性（workspace `Cargo.toml` 的 `allow_attributes`、`allow_attributes_without_reason`）。lunar 为内核构建生成的 Rust 文本不在此列。

## TOML

全部按 TOML 1.1 写，配置在仓库根的 `tombi.toml`，`lunar-style`（`crates/style`）补上 tombi 管不了的规则。

- 子表不缩进。等号前后各一个空格，不对齐。
- 表和表之间空一行；表头上方紧贴的注释算这个表的，空行放在注释上面。
- 行宽 100。单行数组方括号里不留空格：`["a", "b"]`，空数组写 `[]`。
- 两项以上的数组一项一行，带尾逗号，逐层递归；`range` 这种数值对例外，放得下就写一行。只有一项的数组写一行，放不下或者里面有注释时才一项一行。
- 顶层是节，节里是内联：
  - 文件开头是顶层标量和数组；数组的项是内联表时也照样留在顶层。值是表的顶层键一律写成 `[键]` 节，不在顶层写 `键 = { ... }`。
  - 节里面，值是表的一律写成展开的内联表，层数不限。内联表一律展开：一项一行，带尾逗号。
  - 不写 `[a.b]` 节头、不写点号键 `a.b = ...`、不写 `[[x]]`。同类的多项写成内联表数组。数组里的内联表，它的非空数组值也一律展开（单项也展开），逐层递归。
  - 键名能不加引号就不加；必须加引号的（含 `.`、`/` 等，如 `"android16-6.12"`、`"core/hooks"`）加双引号。
- 键序：`title`、`name`、`kind`、`kernels`、`pattern` 在前，其余按字母排。`config.toml` 整个文件（只有 `title` 排在每个表最前），以及 `preset`、`defconfig`、`vendor_slots` 下面的表，保持书写顺序（顺序有含义）。节保持书写顺序；`lunar-style` 把从顶层挪出来的表放在第一个节前面。
- 注释写在上一行，不写行尾注释。
- 字符串用双引号；内容里有反斜杠时用单引号字面量。十六进制小写（`0xff`）。
- `authors` 写 `"LunarKernel Developers"`；沿用上游的作者保持原样。

不排版的文件：

- `Cargo.toml`：Cargo 1.94 才读 TOML 1.1，本仓库最低 Rust 1.89。
- `Cargo.lock`：Cargo 生成和维护，格式由 Cargo 决定。

读 TOML 的 Python 脚本，Python 3.15 以下用 `tomli>=2.4`（例如 `scripts/check-profile-plans.py`、`scripts/cloud-cache.py`）。

`lunar` 生成的 TOML（`lunar.lock`、模块集的 `meta.toml`、`sources/<id>.toml`）写出前先过 `lunar-style` 的修正，直接就是本规范的样子。

## 文档语言

- `docs/` 下的文档按语言分目录：`docs/en/X.md` 写英文，中文版是同一路径的 `docs/zh-CN/X.md`。其他地方 `README.md` 以外的 `X.md` 只写英文，中文版是旁边的 `X.zh-CN.md`。英文文档标题下一行链接中文版。中文版内容与英文对应，代码、命令、标识符原样；两者不一致时以英文版为准。改了一份，同一个提交里改另一份。
- `docs/en/`、`docs/zh-CN/` 以外的每个 `README.md` 一份里写中英两种语言，没有 `README.zh-CN.md`。`docs/README.md` 是文档总目录。标题写成 `<英文> · <中文>`。每段英文或每个列表项末尾加 `<br>`，下一行用 `<sub>` 写同样意思的中文，缩进和该项一致。有文字的表格单元格写成 `<英文><br><sub><中文></sub>`。代码块只出现一次，用英文。
- 根目录的 `README.md` 另有两份单语版 `docs/en/README.md` 和 `docs/zh-CN/README.md`，从它生成：英文版留下英文，中文版把每处 `<sub>` 里的中文放到英文的位置。它的语言切换在居中标题块的徽章下面一行，链接这三份。只改根目录的 `README.md`，单语版由 `scripts/fmt.sh` 重写。
- `scripts/fmt.sh` 会跑 `scripts/check-doc-lang.py`：英文文档（`*.md`，不含 `*.zh-CN.md` 和 `docs/zh-CN/` 下的文件）里出现中文字符或全角标点就报错。`README.md` 里中文只能出现在 `<sub>` 里、标题的 ` · ` 后面和根 README 的语言切换里。加 `--check` 时，单语版和根目录 `README.md` 生成的不一样也报错。
