# 查询类命令

状态：起头，1.0 之前。英文原文：[commands.md](../../en/spec/commands.md)，两者不一致时以英文版为准。

这些命令回答关于构建的问题，不编译任何东西。默认输出文本，带 `--json` 时输出一份 JSON 文档。每份 JSON
文档都是一个对象，第一个字段是 `schema_version`；字段改名或改含义必须升这个版本。结果是列表的命令把列表放在
一个具名字段下（`plugin list`：`plugins`；`plugin fetch`：`vendor_plugins`，带 `--global` 时是 `global_plugins`；`devices lock`、`devices show`：`repositories`；
`external lock`、`external fetch`、`external show`：`externals`；`vendor lock`：`vendors`；`vendor render`：`files`；`profile list`：`profiles`）。`lunar schema`
打印的 JSON Schema 例外，原样打印。错误码见
[errors.md](errors.md)。

## 发现的级别

每个发现的码都有类别（`error`、`lint`、`warning` 或 `note`），类别给出默认级别（[errors.md](errors.md#类别和级别)）。
全局选项 `--warn <code|lints>` 和 `--allow <code|lints|notes>`（都可重复）、环境变量 `LUNAR_WARN` 和 `LUNAR_ALLOW`
（逗号分隔，取值相同）以及 `lunar.toml` 的 `[lints]` 表（[project.md](../reference/project.md#lints)）
按这个优先级调整它。降级的 lint 以 `warning` 级别打印，隐藏的发现不打印，报告末尾有汇总行统计两者。
凡是列出发现的 JSON 文档，每条发现都有 `class`（它的码的类别）和 `downgraded`（被调整降级时为 true），
文档里还有 `suppressed`，把每个被隐藏的码对应到被隐藏的数量。`schema_version` 不变。

## `lunar build --plan`

```sh
lunar build <profile> --plan [[--channel <name>] [--day-number <N>] | --version <v>] [--until <step>] [--vendor-dir [<id>=]<dir>]
```

输出 `lunar build` 会用到什么、会做什么，然后停下：不取源码，不编译。计划阶段的错误（特性关系、KMI 槽、
分支支持）和真正构建时报法相同，码也相同。计划会跑构建的预检，也就是只靠项目、vendor 源码、`lunar.lock` 和设备
原厂模块集就能做的检查（`E-PATCH-OVERLAP`、`E-SLOT-STOCK`、`E-REPLACE-STOCK`、
`E-MODULE-NAME`、`E-FLAVOR`、`N-TOOL-PIN`、`W-TOOL-PIN`；见 [errors.md](errors.md)）。预检出错会让计划失败，
和让构建失败一样，发生在构建取工具链和内核源码之前。报的是第一条错误的码、`at`、`why`、`hint`，消息里列出全部错误。
计划解析特性的方式和构建一样，包括对 lunar 构建的模块组的检查（组只有一个消费者、选中的特性点名的 embed 插件在、模块集都写了且各写一次），并对设备的每个模块集中、已锁定的设备数据仓知道发布线的那些查 `E-FLAVOR`。它不读已安装的模块集，也不克隆源码。
原厂模块类检查只在 [devices.md](devices.md#原厂模块检查的状态) 的状态为 `checked`、`local` 或 `partial`（载入列表不全）时才做。已取到的数据仓提供的模块集，`E-FLAVOR` 从数据仓的 `meta.toml` 读发布线，装没装都一样。没有设备、数据仓没锁定或没取到、模块集没装或和数据仓不一致时不做。载入列表不全时，会载入模块的检查不做。这些没做的检查都用 `N-UNCHECKED` 提示说明。`--plan` 不能和 `--keep-work`、`--require-qemu` 一起用。
`--channel` 选 `lunar.toml` `[release] channels` 里的发布频道（不写为 `nightly`）。`--version` 改用产品版本的
uname 格式，不能和 `--channel` 一起用。计划按构建的方式渲染频道模板，但不占用每周计数 `{x}`（只有构建成功才记）。
`{n}` 要联网读发布线公开仓库的发布 tag，除非用 `--day-number <N>`（从 1 起）直接给出，这时什么都不读。`--day-number`
不能和 `--version` 一起用，模板里没有 `{n}` 的频道会拒绝它（`release.day_number_unused`）。外发频道或正式版、测试版 `--version` 的构建选中私有特性（按特性自己的 `visibility`，没写就按所在 vendor 的）时报
`release.private_features`，加了 `--toolchain system` 时报 `toolchain.system_external`。

JSON 文档（`schema_version` 1）：

| 字段 | 含义 |
| --- | --- |
| `profile`、`source`、`branch` | profile、它的内核源码、源码的内核分支。 |
| `device` | profile 的设备，或 `null`。 |
| `vendors` | 构建用到的 vendor，也就是特性所属的 vendor 和它们依赖的 vendor：`id`、`dir`（根 vendor 为 `""`）、`member_of`（根 vendor 的 ID，根 vendor 自己没有）、`namespace`、`visibility`、`source`（它所在仓库读的是哪个提交或工作树）、`features`（本次构建有几个特性属于它）。 |
| `features` | 按构建顺序排列的特性：`id`、`vendor`、`repository`（特性所在仓库的条目 ID；lunar 的仓库省略）、`mode`，以及 `layer`（`soc`、`oem`、`os`、`device`、`stock`、`profile`、`key`、`plugin` 或 `auto`）和 `file`，取自它进入计划的第一个原因。`selected_by` 列出全部原因，顺序为层、键、插件钩子、auto：`{ "layer", "file", "line" }`（profile 或板级层）、`{ "key", "plugin", "origins" }`（值不等于默认值的键，`origins` 是 `file:line`）、`{ "plugin", "file" }`（plan 钩子，`file` 是它的 plugin.toml，在插件所属 vendor 仓库里的路径，项目插件就是在项目里的路径）和 `{ "auto": true }`（依赖或能力提供者）。`layer` 和 `file` 取自第一个原因。键选中的特性层为 `key`，plan 钩子选中的层为 `plugin`（以前两者都显示 `auto` 和 `<id>/manifest.toml`）。 |
| `patches` | 按应用顺序排列的内核补丁：`origin`（加它的特性或层）、`vendor`、`path`、`files`（它改动的内核文件）。 |
| `patch_overlaps` | 有不止一个补丁改动的内核文件：`file`、`origins`、`vendors`。两个特性谁也没排在谁后面（`requires`、`optional`、`after` 或某层的 `requires`，直接或经其他特性）时，`preflight` 里另有一条 `E-PATCH-OVERLAP`。 |
| `module_groups` | 本次构建里由 lunar 编的模块组，按 ID：`group.toml` 带 `[msm]` 的源码仓组（`lunar.lock` 里 `builder = "lunar"`），以及板级层选中的、vendor 仓目录形式的组。其余源码仓组（`builder = "scripts"`）由脚本编，不在这里列出；`lunar profile show --resolved` 里有。 |
| `embed_hooks` | 构建会运行的 embed 插件，按名字：每个带 `generated` 条目的选中内置特性所点名的 embed 插件（[embed 阶段](../reference/plugins.md#embed-阶段)）。计划本身一个也不运行。没有就是 `[]`。 |
| `channel` | 发布频道：`name`、`external`、`template`（`lunar.toml` 里它的 `uname`）、`uname`（渲染后的模板，也是这次构建的版本；profile 用原厂 `uname` 时 `uname -r` 仍是原厂串）。带 `--version` 时为 `null`。 |
| `uname_suffix` | `uname -r` 中内核版本之后的部分，如 `-android16-6-lunar-nightly-26w47a-g1a2b3c4d`。 |
| `steps` | 构建会按顺序执行的步骤：`step`，只在部分情况下执行的步骤还有 `condition`。 |
| `preflight` | 预检的 `findings`（警告和提示，有错误时计划失败）：`code`、`level`、`class`、`downgraded`、`message`、`at`、`why`、`hint`，警告在前。`unchecked` 是没做的检查和原因；`stock` 是 [devices.md](devices.md#原厂模块检查的状态) 的原厂模块检查状态（`status`、`set`、`url`、`commit`、`reason`），说明原厂模块检查跑没跑、对着哪个锁定的模块集。 |
| `warnings` | 构建会输出的警告，包括预检的发现、`N-UNCHECKED` 提示，以及生效的内建特性跳过缺席 vendor 的可选目标、或插件 `requires` 的条目在这次计划里不满足时的 `N-OFF`（`<code> <level> <at>: <message>`）。模块构建的原厂符号发现（`E-STOCK-SYMBOL`）只由 `lunar build` 报，记在 `build.json` 里。 |
| `suppressed` | `--allow`、`LUNAR_ALLOW` 或 `[lints]` 隐藏的发现：每个被隐藏的码和它的数量。 |

步骤名是稳定的：`resolve`、`toolchain`、`ak3`、`fetch-source`、`baseline`、`prepare-tree`、
`configure`、`compile`、`module-groups`、`sign`、`embed`、`build-pass2`、`kmi-check`、`package`、
`qemu-boot`。从 `module-groups` 到 `build-pass2` 的四步只在设备选了 lunar 构建的模块组时出现。
`--until` 在构建会停下的地方截断列表。

`build --plan`、`profile show --resolved`、`device show --resolved` 和 `explain` 的文本输出排法相同：先一行点出
profile、设备或对象，下面是缩进两格的 `键: 值` 行，再往下是分段，每段一个小写小标题加一张缩进的表。设备写作
`<设备> (branch <分支>)`。vendor 格只写 vendor ID，有特性来自别的仓库时多一列 `REPOSITORY`（仓库在 `lunar.toml`
的条目，lunar 自己的写 `lunar`）。`build --plan` 和 `profile show --resolved` 最后是 `findings` 段，列出每条发现
和它的码。带 `--json` 时 `profile show --resolved` 仍在 stderr 报发现。

## 模块组的构建记录

构建了 lunar 构建的模块组（[厂商模块组](../reference/build.md#厂商模块组module_groups)）时，`build.json` 记录下面这些字段。没有这类组时 `embedded` 为 `[]`，`module_groups` 不出现。

| 字段 | 含义 |
| --- | --- |
| `embedded` | embed 阶段写下的每个 blob，按顺序：`feature`、`module`、`group`（`id` 是目录 ID，`name` 是它 `group.toml` 的 `id`）、`raw_sha256`（组构建产出的模块）、`sha256` 和 `size`（签名后的模块，内核解压出来的那份）、`zst_sha256` 和 `zst_size`（blob）、`plugin`、`from`、`revision` 和 `origin`（`locked`，`revision` 是 vendor 的锁定提交；或 `worktree`，`revision` 是插件目录的内容摘要）。 |
| `plugins` | 按插件名，值是按钩子阶段分的对象：`configure` 和 `embed` 是插件在这个阶段给的 `record`，`log` 是 lunar 复制到 `logs/<plugin>.embed-2.json` 的第 2 轮日志的 sha256。任何阶段都没有可记的插件没有这一项。Rust 运行时 `scan` 阶段的插件，在 vendor 提供这个运行时的每次构建里都有一个 `scan` 对象（不论有没有模块组）：`schema_version`、`from`、`origin`（`locked` 或 `working-tree`）、`revision`、`gates`、`units`、`outside`、`covered`、`inputs` 和 `findings`，见 [scan 阶段](../reference/plugins.md#scan-阶段)。扫描过特性且构建编出了它们时，还有一个 `inspect` 对象：`schema_version`、`origin`、`revision`、`gates`、`units`（有自己目录的已扫描特性，加 `image`）、`contributors`、按单元的 `counts`（`probes`、`signature_objects`、`slots`、`legacy_entries`）和 `pass`，见 [inspect 阶段](../reference/plugins.md#构建记录)。 |
| `module_groups` | 构建编出的组，按顺序：`dir`（组 ID）、源码仓 vendor 的组另有 `vendor`、`branch`、`commit`，`msm`（组所对着的 msm 内核构建：`commit`、缓存 `key`、`cache_hit`、`seconds`、`out`、`out_bytes`）和 `members`（成员名）。没有 `checks`：组的检查由 embed 插件做，发现了什么在它的日志里。 |

`logs/module-groups.json` 里是同样的组。早先构建里顶层的 `module_swap` 没有了。阶段 `embed-1`（第 1 轮）、`module-groups`、`sign`、`embed`（第 2 轮）和 `build-pass2` 出现在 `phases` 下，embed 插件的日志（`<plugin>.embed-1.json`、`<plugin>.embed-2.json`）在 `logs/` 里。

## `lunar build --bless`

```sh
lunar build <profile> --bless --vendor-dir [<id>=]<dir>... [<构建选项>]
```

照 `lunar build` 构建，遇到不同时不失败，而是把派生的内核类型写进 vendor 工作树里的金样
`abi/kernel-types.txt`。每个有特性的仓库的金样，写进给它的那个树。所有批（Image 和每个模块）的金样在构建结束时
一次写完，构建成功或失败都一样。读锁定提交的仓库有金样要改时，bless 一个金样都不写（"pass --vendor-dir <id>=<dir> to bless <id>"）。
成功的构建因此以 `vendor.bless_failed` 失败，失败的构建保留自己的错误，拒绝写入的情况作为 note 打出（[features.md](../reference/features.md#内核类型abikernel-typestxt)）。
不能和 `--plan`、`--until` 同用。成功的构建的 JSON 文档多一个字段，只在 `--bless` 时有。失败的构建在
错误之前把写了的文件作为 note 打出：

| 字段 | 含义 |
| --- | --- |
| `blessed` | 写入或删除的金样，按顺序：`file`（相对它所在仓库的工作树）和 `action`（`written` 或 `removed`）；什么都没变时是 `[]`。 |

## `lunar dev`

```sh
lunar dev start <profile> [<feature>...] [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar dev new <feature> [-m <message>] [-a] [--profile <profile>]
lunar dev status [<profile>]
lunar dev export [<profile>] [--renumber] [--dry-run]
lunar dev remove [<profile>] [--force]
```

`start` 使用 profile 的源码 tag 和 vendor 工作树，在项目的 `.lunar/dev/` 下创建独立的 Git
仓库，profile 名里的 `/` 转成 `+`。一个会话针对一个有特性的仓库：lunar 的，或 `--vendor <id>` 选中的（或
`--vendor-dir <id>=<dir>` 的 ID；[只读一个仓库的命令](#只读一个仓库的命令)）。它取 profile 里这个仓库的特性，点名另一个仓库的特性是
`cli.argument_invalid`。profile 里另一个仓库的特性的补丁，从那个仓库的锁定提交读出，放进基底提交，从不导出。`export`
只把特性补丁写进会话仓库的特性下面，profile 自己的补丁照 lunar 仓库的会话写进项目。其余命令从会话读出仓库。其余命令依次按显式指定的 profile、当前目录所在的开发树、
唯一已有的开发树选择。`new` 把 `-a` 和 `-m` 传给 Git，使用用户的 Git 配置。Git 的提交输出写到 stderr。

每个 JSON 文档的第一项都是 `schema_version`（`1`）。

| 命令 | 字段 |
| --- | --- |
| `start` | `profile`、`source`、`tag`、`base`（提交）、`tree` 和 `vendor_dir`（绝对路径）、`selected`（按构建顺序的特性 ID，全部所有者为 `null`）、`patches` 和 `commits`（数量）、`vendor`（会话的仓库，lunar 的省略）。 |
| `new` | `commit`、`feature`（规范 ID）、`in_order`（前一提交的所有者是否允许追加此提交）。 |
| `status` | `profile`、`source`、`tag`、`base`、`tree`、`vendor_dir`、`dirty`（有已跟踪文件变更或未结束的 Git 操作）、`untracked`（路径）、`commits`、`removed`、`other_branches`、`problems`。 |
| `export` | `profile`、`dry_run`、`written`（修改的补丁）、`added`（新增的补丁）、`removed`（丢弃的补丁）、`renamed`（`from`、`to`）、`unchanged`（在原路径、未变更的独立补丁数）、`other_branches`、`commits_rewritten`（数量，预演时为预计值）。 |
| `remove` | `profile`、`removed`（已删除的开发树的绝对路径）。 |

`status` 的每个提交有 `commit`、`subject`、`owner`、`path`（已有补丁时）和 `state`
（`unchanged`、`modified`、`new` 或 `base`）。所有者是 `feature:<id>`、`profile`
或 `base:<id>`。`status.removed` 项有 `owner` 和 `path`。`other_branches`
项有 `owner` 和 `branches`（清单的其他键）。问题包含 `code`、`message`，适用时包含
`commit`。补丁路径相对于 vendor 根目录，profile 补丁路径相对于项目根目录。清单路径相对于 vendor 根目录。

`status` 报告分析问题时仍以 0 退出。`export` 遇到这些问题以 3 退出，并返回第一个问题的错误码。
它校验计划的队列能重现每个提交和 HEAD，预演也会校验。补丁读回时 `git mailinfo` 会截断的提交信息
（正文里有一行 `---`、diff 或剪刀线）给出 `dev.commit_invalid`。导出不改清单，所以会改变特性清单
该写什么的导出也给出 `dev.commit_invalid`：给无对象特性的某个分支加第一个补丁或删最后一个补丁
（它的补丁目录就是 `support.branches`），或改了 backport 的 cherry-pick 行，让 `origin.basis`
没有值或和写了的重复。只是让写了的键变冗余的，在 `W-REDUNDANT` 是错误时才拒绝。拿到导出锁后
按其他分支当时的补丁再查一遍。标了 assume-unchanged 或
skip-worktree 的文件算作已跟踪的改动（`dev.dirty`）。`remove` 遇到未导出的工作或不安全的树时
以 3 退出，除非给了 `--force`。即使给了 `--force`，它也只删 `start` 标记为开发树的目录
（`.git/lunar-dev.lock` 里写明项目和 profile），其他目录给出 `dev.not_started`。`start` 先在旁边的
隐藏目录里建树，建完再改名到位，所以失败的 `start` 不留东西。`start` 也会删掉被杀掉的 `start` 留下的
隐藏目录。建树、改名、删树都要等 `.lunar/dev/.lock` 这把锁，共用这个目录的项目也共用这把锁。开发树或
另一个 `lunar dev` 命令锁着导出要写的目录时给出 `dev.busy`。

`export` 写入期间锁住 vendor 和项目目录，另一棵开发树同时往这些目录导出会失败，不会交错写入。
写入前，它把要替换或删除的文件按 sha256 命名存进开发树的 `.git/lunar-dev.backup/`。下一个 dev
命令发现中断的导出时，分三种情况。所有输出都已写入且 HEAD 没变，就完成导出。一个文件都没写，就丢弃这次导出。
其他情况什么都不改，给出 `dev.vendor_changed`，逐个文件写明导出有没有写过它、怎么撤（拷回存下的
文件或删掉）。文件都已写入但 HEAD 移动了或切到了别的分支，给出 `dev.history`。见[用 lunar dev 编辑补丁](../reference/features.md#用-lunar-dev-编辑补丁)和[错误码](errors.md#码)。

## `lunar explain`

```sh
lunar explain <subject> [--kind feature|symbol|module|code] [--profile <name>] [--vendor-dir [<id>=]<dir>]
```

说明一个对象从哪来。对象可以是特性 ID 或别名、Kconfig 符号（`CONFIG_` 前缀可省）或模块名（`.ko` 可省）。
可能不止一种时用 `--kind` 指定；不指定就报 `explain.ambiguous`。什么都匹配不上报 `explain.unknown_subject`。

特性的文本输出先是 `vendor:`、`visibility:` 两行（来自 lunar 以外的仓库时再加 `repository:`），写了插件的特性有一行 `plugin: <名> (vendor <id>)`，点名它的特性（`named by`）和层里的行（`layers`）各列成一张表；带 `--profile` 时，由插件或键选中的特性的 `LAYER` 是 `plugin <名>` 或 `key <键> (plugin <名>)`。

`lunar explain <code> --kind code` 说明一个发现的码（`W-DEP`、`tool.missing`）：它的类别、默认级别、当前级别（计入本次运行的调整和项目的 `[lints]`）、怎么调整，以及一句话说明。`--kind code` 不会被猜出来：不带它时对象只会是特性、符号或模块。没有任何发现用这个码时报 `explain.unknown_subject`。命令错误没有可调的级别。JSON 文档有 `code`、`class`、`summary`、`default_level`、`level`（被隐藏时为 `null`）、`downgraded`、`strict` 和 `adjust`。

JSON 文档（`schema_version` 1）有 `subject`、`kind`、`definition`：

- 特性：`id`、`plugin`（`name` 和 `vendor`：特性在 manifest.toml 里点名的插件，没写时省略）、`repository`（特性所在仓库的条目 ID，lunar 的仓库省略；文本写在 vendor 后面）、`vendor`（`id`、`namespace`、`visibility`：特性的有效可见性，自己的或所在 vendor 的；`visibility_source`：`feature` 或 `vendor`）、`aliases`、`origin`（`kind`；
  `vendor`：代码来自的上游，不是 lunar 的 vendor；`reference`：original 特性参考过的实现，没写时省略，
  文本每项一行 `reference`）、`branches`、`modes`、`relations`（`requires`、
  `optional`、`corequires`、`after`、`conflicts`、`replaces_modules`：`[stock] replaces` 所列的模块，`true` 展开为特性的对象）、`off`（指向缺席可选 vendor 的关系提示，为空时省略，文本中显示在关系之后）、`required_by`（提到它的特性：
  `feature`、`vendor`、`relation`）、`layers`（提到它的层文件行：`file`、`line`、`text`），另有 `derived`
  （[派生值和默认值](../reference/features.md#派生值和默认值)）：`modules`
  （每个对象一项：`name`、`dir`（根源文件在特性根下时为空）、`entry`、取自导出基线
  `abi/expected-exports.symvers` 的 `exports`（`name`、`gpl`）、`params`（参数名）和 `glue`（各类条目的个数））和 `fields`
  （每个派生值、默认值或覆盖值：`key`、`value`、`origin`（`derived`、`default` 或 `override`）、
  `derived`（覆盖所替换的派生值）和 `from`，即 `{ file, line }` 或 `{ rule }`）。
  隐式条目的键是 `params.<name>`，值为 `source declaration`，`from` 指向首处声明。派生的
  参数说明使用纯文本。文本输出在层之后用 `derived` 一节显示：每个值一行
  `<键> <值> ← <来源>`，再按模块各一块，列出入口、导出、glue 和参数；
- 符号：`symbol`、`defined_by`（`feature`、`vendor`、`option`）、`mentions`（提到它的层和片段行）；
- 模块：`module`、`built_by`（`feature`、`vendor`、`object`）、`replaced_by`（`feature`、`vendor`、`relation`，值为 `replaces_modules`）。

带 `--profile` 时，`in_profile` 说明这个 profile 的构建里有没有这个对象：`profile`、`branch`、`present`、
`features`（特性：`id`、`vendor`、`repository`（lunar 的仓库省略）、`mode`、`role`，第一个原因的 `layer` 和 `file`，以及 `selected_by`，每个原因同 `build --plan`）、`config`（符号：设置它的
`.config` 行，带 `fragment`、`layer`、`file`）、`excluded_by`（排除它的设备层，或 `null`）、`vendor_source`。
不带 `--profile` 时为 `null`。

## `lunar profile list`

```sh
lunar profile list
```

按名字顺序列出项目的 profile（`profiles/*.toml`，含子目录），不解析。JSON 文档（`schema_version` 1）有
`profiles`，每项有 `name`（`profiles/` 下去掉 `.toml` 的路径，如 `test/sched-base`）、`source`（源 ID，
链上没有文件写它时从 tag 推出）、`device` 和 `extends`（profile 写的值，没写是 `null`）。文本输出是一张表。

## `lunar profile show`

```sh
lunar profile show <profile> [--resolved | --origin] [--vendor-dir [<id>=]<dir>]
```

不带参数时输出直接读取的 profile，写了 `extends` 时输出合并后的 profile。`source` 包括从 tag 推导的值。链上的文件写出 `flavor` 或 `targets` 时才显示对应字段。
`--resolved` 照构建的方式解析它，但不构建。JSON 文档（`schema_version` 1）有
`profile`、`source`、`device`（`device` 和 `branch`，或 `null`）、写了 `extends` 时的 `extends`（链上的文件，链底在前）和
`values`（各文件写的其他值：点分的 `key`、TOML 写法的 `value`、`layer`、`file`；标量记最后写它的文件，`exclude`、
`patches` 的条目逐条记第一个列出它的文件）、`features`（构建顺序：`id`、`vendor`、`repository`（特性所在仓库的条目 ID；lunar 的仓库省略，文本里放在 `REPOSITORY` 列）、书写时的
`name`、`mode`、`layer`、`file`，层给了值时还有 `config` 和 `params`：`key`、`value`、`layer`、`file`。没有层写的特性，`layer` 是 `key`、`plugin` 或 `auto`，`file` 取自它的第一个原因）、`selected_by`（特性进入计划的每个原因：顺序为层、键、插件钩子、auto：`{ "layer", "file", "line" }`（profile 或板级层）、`{ "key", "plugin", "origins" }`（值不等于默认值的键，`origins` 是 `file:line`）、`{ "plugin", "file" }`（plan 钩子，`file` 是它的 plugin.toml，在插件所属 vendor 仓库里的路径，项目插件就是在项目里的路径）和 `{ "auto": true }`（依赖或能力提供者）。`layer` 和 `file` 取自第一个原因。键选中的特性层为 `key`，plan 钩子选中的层为 `plugin`（以前两者都显示 `auto` 和 `<id>/manifest.toml`））、
`config`（按构建顺序的片段行：`fragment`、`line`、`layer`、`file`。插件 configure 钩子设的值是所属特性的一行，层为 `plugin`，`file` 是这个插件的 plugin.toml）、
`modules_not_loaded`（插件 configure 钩子所报不加载的模块名，排好序）、`modules_not_loaded_sources`（对其中每个名字，列出 `<来源> (plugin <名>)`）、`relations`、`keys`（profile 及其设备的 SoC、OEM 文件写的插件键：`key`、`value`、`origins`、`layers`、`plugin` 和 `from`，见 [Profile 键](../reference/plugins.md#profile-键)。没写时省略）、`cmdline`（合并后的内核命令行，按顺序：`key`、`value`、`source`——`snapshot`、`bootconfig`、某一层或
`params`——以及 `file`，层的板级文件或参数所属的特性。为空时省略。其中原厂快照没有、或值不同的参数就是构建写进 `dist/<id>/cmdline.txt`（一行）并在 `build.json` 里记作 `cmdline` 的内容，什么都没加时两者都没有）、`module_groups`（见下，为空时省略）、
`warnings`、`suppressed`（隐藏的发现，同 `build --plan`）和 `vendor`。写了 `device` 的 profile，警告里包括启动检查（[板级分层](../reference/boards.md)）。

`module_groups` 按 ID 顺序列出板级层选中的模块组，每项有：

| 字段 | 含义 |
| --- | --- |
| `id` | 组 ID：vendor 仓的一个目录，或源码仓 vendor 的组（`groups/<vendor>/<目录>`，[group.md](group.md)）。 |
| `location` | vendor 仓目录形式的组写 `vendor_dir`；源码仓 vendor 的组按 `lunar.lock` 为设备 KMI 分支记下的写 `vendor`、`branch`、`path`（组在仓里的目录）和 `commit`。 |
| `built_by` | 按锁里的 `builder`：`lunar`（vendor 仓目录形式的组，或 `group.toml` 有 `[msm]` 的源码仓 vendor 组，由 `lunar build` 编）或 `scripts`（源码仓 vendor 的其他组，由读这份文档的脚本编）。 |
| `config` | 每个键一项，按首次出现的顺序：`key`（带 `CONFIG_`）、`value`、`layer` 和 `file`（板级层和它的文件，值来自 `[integrate] module_group_config` 时是 `feature` 和这个特性的 `manifest.toml`）、`overrides`（它覆盖的前面各层，每项 `layer` 和 `file`。没有时省略）。 |
| `exclude_modules` | 组不编的模块：`module`、`reason`、`layer`、`file`；先是各层的 `module_load.skip`，再是每个选中的内建特性替代的模块（`[stock] replaces`，`layer` 为 `feature`）。 |

`--origin` 隐含 `--resolved`，给板级文件或 profile 写的每一项加上它在 `file` 里的行号：特性、片段行和 block list
加 `file_line`（片段行的 `line` 是它的文本），值和命令行参数加 `line`，层写了模式的特性加上 `mode_origin`
（`layer`、`file`、`file_line`），模块组 `config` 的值也加 `line`。文本输出写成 `file:line`。不带 `--origin` 时既不写 `file_line` 也不写数字的
`line`，文档形状不变。

## `lunar device show`

```sh
lunar device show <device> <branch> [--resolved]
```

输出机型一个分支的板级各层原文，带 `--resolved` 时每个 stock 文件输出一份合并结果
（[板级分层](../reference/boards.md)）。它不读原厂快照，也不读 vendor 源码，所以特性名按原文比较，
命令行只有各层给的部分。快照的命令行和特性的 `params` 由 `lunar profile show --resolved` 合并。

不带 `--resolved` 时 JSON 文档（`schema_version` 1）有 `device`、`branch` 和 `layers`：SoC、OEM、机型三层，然后是每个
stock 文件的 OEM 系统大版本层和 stock 层，每层一次。每层有：

| 字段 | 含义 |
| --- | --- |
| `layer`、`file` | `soc`、`oem`、`os`、`device` 或 `stock`，以及相对项目根目录的板级文件。 |
| `present` | 文件里没有这个分支的表时为 `false`，其余列表都为空。 |
| `features` | 原文写的特性名：数组按书写顺序，表按名字顺序。 |
| `feature_settings` | 不只写了名字的条目：`name`，写了的话还有 `mode`、`config` 和 `params`（`key`、`value`、`line` 的列表）和 `line`。为空时不出现。 |
| `exclude` | 原文写的名字列表。 |
| `defconfig` | 按文件顺序：`symbol`（不带 `CONFIG_`）、`value`、`line`。 |
| `vendor_slots` | `module` 和 `slots`；只有机型层和 stock 层写。 |
| `cmdline` | 按键顺序：`key`、`value`（字符串，不带值的参数为 `true`）、`line`。为空时不出现。 |
| `module_load` | `first`（模块名）和 `skip`（模块名到原因）。为空时不出现。 |
| `module_groups` | 按 ID 顺序：`id`，以及 `config`（按文件顺序：`key`、`value`、`line`；为空时不出现）。为空时不出现。 |
| `relations` | 特性名到 `requires` 和 `conflicts`。为空时不出现。 |
| `notes` | 这一层的说明。没有时不出现。 |

`line` 是 `file` 里的行号，lunar 说不出时不出现。

带 `--resolved` 时文档（`schema_version` 1）就是和第一个 stock 文件的合并，`other_stocks` 里每个其余 stock 文件一份
合并（没有时不出现）。每份合并有：

| 字段 | 含义 |
| --- | --- |
| `device`、`branch`、`source` | 机型、分支和这个分支的内核源。 |
| `stock` | 合并的 stock 文件，不带 `.toml`。机型没有 stock 文件时不出现。 |
| `status`、`delivery` | `supported`、`bringup` 或 `planned`；`full` 或 `boot-only`。 |
| `module_sets` | 分支的模块集。顶层是所有 stock 文件的，`other_stocks` 里是各自的。 |
| `module_groups` | 各层选中的模块组 ID，按 ID 顺序（字符串）。为空时不出现。 |
| `module_group_configs` | 同样这些组，形状同 `lunar profile show --resolved` 的 `module_groups`，只是每个 `config` 值总带 `line`，而 `profile show` 只在 `--origin` 时带。这条命令不读 vendor 源码，所以只有各层的值和 `module_load.skip`，没有特性的 `module_group_config` 值和被替代的模块，也没有 `commit`。为空时不出现。 |
| `features` | 按构建顺序：`name`、`alias`（层里写的名字和 `name` 不同时才有）、`mode`、`layer` 和 `file`（列出它的那一层），层给了的话还有 `config` 和 `params`：`key`、`value`、`layer`、`file`、`line` 和 `overrides`（它替换的前面各层，每项 `layer` 和 `file`。没有时不出现）。 |
| `excluded` | `name`、`from` 和 `excluded_by`，后两项各有 `layer` 和 `file`。 |
| `defconfig` | 每个符号一项，取胜出的值，按首次出现顺序：`symbol`、`value`、`layer`、`file`、`line`、`overrides`。 |
| `config_files` | profile `config` 里指向片段文件的条目。 |
| `vendor_slots` | `module`、`slots`、`layer`、`file`。 |
| `layer_cmdline` | 各层给的命令行，按层顺序、层内按键顺序：`key`、`value`、`layer`、`file`、`line`、`overrides`。为空时不出现。 |
| `module_load` | `first`（`name`、`layer`、`file`）和 `skip`（`module`、`reason`、`layer`、`file`）。为空时不出现，其中为空的列表也不出现。 |
| `relations` | `feature`、`requires`、`conflicts`、`layer`、`file`。为空时不出现。 |
| `warnings` | 这份合并的警告；文本输出打印在 stderr。 |

某个 stock 文件合并失败时不输出它那一份，其余照样输出，然后命令以第一个失败的代号失败。

## `lunar device gaps`

```sh
lunar device gaps <device> <branch> [--apply-check] [--strict] [--kernel-dir <dir>] [--profile <name>] [--vendor-dir [<id>=]<dir>]
```

报告机型一个分支的 G-* 检查项，每项 `ok`、`gap` 或 `unchecked`（列表见
[板级分层](../reference/boards.md)）。`[boot]` 的启动检查在 `lunar check --all` 里跑，不在这里。

JSON 文档（`schema_version` 1）：

| 字段 | 含义 |
| --- | --- |
| `device`、`branch`、`source` | 机型、分支和它的内核源。 |
| `items` | 每个发现一项，按检查分组：`code`（`G-…`）、`subject`（这一项说的对象：特性、补丁、符号、模块、模块集）、`status`（`ok`、`gap` 或 `unchecked`）、`reason`，以及 `layer`（关于合并结果里某一条的项才有：选中这个特性或写了这个 vendor slot 的那一层）。 |

不带 `--profile`、也没有 profile 指向这个机型时，板级各层按每个 stock 文件各合并一次：每次合并都给出的项只列一次，
只有部分合并给出的项在 `reason` 末尾写明来自哪些 stock 文件。只算警告或提示的检查报 `ok`，`reason` 以 `warning:` 或
`note:` 开头。文本输出每项一行 `<code> <status> <subject> [<layer>] <reason>`，最后一行汇总。

退出码：有 `gap` 项为 4（`--strict` 时 `unchecked` 也算），lunar 自身出错为 1，否则为 0。

## `lunar modules extract`

```sh
lunar modules extract <input>... --name <set> [--device <codename>] [--firmware <version>] [--flavor <line>] [--system-dlkm-release <release>] [--force]
lunar modules extract --ota <url> --name <set> [--refresh] [--device <codename>] [--firmware <version>] [--flavor <line>] [--force]
```

把固件镜像或解开的目录里、或在线读取的官方 OTA 包分区里的原厂模块提取到 `LUNAR_HOME/modules/<set>`
（`meta.toml` 见 [提取与保管真机模块](../reference/validation.md#提取与保管真机模块)）。JSON 文档
（`schema_version` 1）：

| 字段 | 含义 |
| --- | --- |
| `dir` | 写入的模块集目录。 |
| `runner` | 解开 erofs 或 ext4 镜像用的 runner，`host` 或 `container`；没解开镜像时为 `null`。 |
| `boot` | 给了 boot.img 时，boot 镜像头的信息：`header_version`、`kernel_compression`（`none`、`gzip` 或 `lz4-legacy`）、`kernel_size`、`kernel_release` 和 `kmi`（`branch`、`generation`），内核说不出的为 `null`。没给 boot.img 时为 `null`。 |
| `module_set` | 写下的 `meta.toml` 的 JSON 形式：`name`、`flavor`、`extracted_at`、`tool_version`、`sources`（`role`、`kind`、`file`、`sha256`；目录没有 `sha256`）和 `partitions`（按分区：`modules`、`load_lines`、`release`、`other_releases`、`flatten_modules`、`module_sha256`、`list_sha256`），知道的话还有 `device`、`firmware`、`device_source`、`firmware_source`、`fingerprint`、`fingerprint_source`、`kernel_release`、`kmi`、`stock_kernel`（`banner`、`config_options`、`config_sha256`）、`boot`（`cmdline`、`bootconfig`）、`dt`（`sources`、`trees`：`source`、`index`、`model`、`compatible`）和 `ota`（`url`、`file`）。不知道的字段不出现，同 `meta.toml`。 |
| `warnings` | 快照里漏掉、但不让提取失败的部分：`code`（如 `moduleset.dt_unreadable`）、`message`、`hint`。 |

带 `--ota` 时文档还有 `images`（读到的分区：`name`、`path`、`size`、`sha256`、`reused`、`download_bytes`）、`skipped`
（OTA 里没有的分区）和 `transferred`（HTTP 的 `requests` 和 `bytes`）。

## `lunar doctor`

```sh
lunar doctor
```

检查本机：配置、git、podman 或 docker、QEMU、`LUNAR_HOME` 和剩余空间，以及 `lunar check --all` 要用的开发工具
（rustfmt、clippy、tombi、clang-format、perl、Python 3.11 及以上、Python 的 TOML 1.1 读取库）。只读，不联网。

JSON 文档（`schema_version` 1）有 `home`（`LUNAR_HOME` 目录或 `null`）和 `checks`。每项有 `name`、`status`
（`ok`、`warn` 或 `fail`）、`detail` 和 `hint`（不是 `ok` 时怎么修，否则 `null`）。缺开发工具算 `warn`，因为构建用不到它们。
文本输出最后列出这些提示。

退出码：没有 `fail` 时为 0，否则为 1。

## `lunar check --all`

```sh
lunar check --all [--strict] [--offline] [--only <section>]... [--vendor-dir [<id>=]<dir>]...
```

跑所有不需要编译内核的检查，报出全部问题。各节按这个顺序跑：

| 节 | 输入 | 检查什么 |
| --- | --- | --- |
| `vendor` | `workdir`（本地 vendor 克隆）或 `vendor-dir` | `lunar vendor check`：vendor 文件、特性清单、关系、源文件；按每个 vendor 树里特性的位置查 `[boot] binds`（`E-HW-BINDS`）。每个 Rust 特性的源码扫描：unsafe 和 raw 绑定预算（`E-BUDGET`；raw 绑定计数低于预算时 `W-BUDGET-SLACK`）、源码规则、宏写法、特性里和 lunar 公开接口里的内核路径（`E-RUST`）、`core::ffi` 的 C 类型（`W-CORE-FFI`）和顶层条目的顺序（`W-RUST-ORDER`），用各 vendor `allow/` 里的条目（[allow.md](allow.md)）。特性的 `plugin` 行违反规则报 `E-PLUGIN-REF`（[errors.md](errors.md)）。每个特性的文件名、C 和 Rust 源文件里多余的 `lunar_` 前缀（`W-LUNAR-PREFIX`），以及每个 Rust 特性的文件布局和入口函数的名字（`W-FILE-LAYOUT`、`W-ENTRY-NAME`）。 |
| `lock` | `locked` | 锁审计：`lunar.lock` 每条 `plugin` 行的 `scope` 对照锁定的提交算出来的结果（见下）。 |
| `profiles` | `locked`（`lunar.lock` 里的提交）或 `vendor-dir` | 每个 profile 都能解析（`lunar profile show --resolved`），以及它的警告和提示（`N-` 开头的代码，如 `N-UNCHECKED`、`N-STOCK`。早先的版本不显示提示）。写了机型的 profile 还有启动检查，包括每个 `hw/` 驱动由哪一层打开（`E-HW-LAYER`），`delivery = "boot-only"` 时还有不在本次构建预期不加载的模块里的被替换原厂模块（`E-BOOT-BLOCKLIST`）。没写机型的 profile 选了要 `android_arch_task_struct_size` 的特性、自己却没提供任务厂商区时也报（`E-BOOT-TASK-AREA`）。profile 或板级层列了写了插件的特性时，这一段报 `E-PLUGIN-DIRECT`（文件和行是那一层的），并以自己的码、文件和行（取自锁定提交）报 `E-PLUGIN-REF`。提示不会让这一段失败。 |
| `devices` | `locked` 或 `vendor-dir` | 每个设备分支按每个 stock 文件都能解析，以及它的警告；还有选中特性对合并后命令行和原厂快照的启动检查（`E-BOOT-*`、`E-STOCK-PROVIDER`、`E-PARAM` 错误，`N-UNCHECKED` 提示）；对 `hw/` 下的每个驱动，还查它由哪一层打开（`E-HW-LAYER`）。读不了 vendor 源码时，启动检查记 `N-UNCHECKED` 提示，这一段照样通过。 |
| `format` | `workdir` 或 `vendor-dir` | 项目有自己的 `scripts/fmt.sh` 就跑 `scripts/fmt.sh --check`，没有就由正在跑的 lunar 自己（同一个二进制，经 `/proc/self/exe`）在项目根目录跑 `lunar fmt --check`。vendor 树跑 `scripts/fmt.sh --check`，环境里设 `LUNAR=/proc/<pid>/exe`，让它的 TOML 一步运行这个 lunar 的 `lunar fmt --check`（不需要 build 仓）。退出码 127 让这节 `unavailable`，并给 `tool.missing` 警告。0 以外的其他退出（3 表示有文件要格式化，1 或其他码表示出错，或被信号终止）都是 `check.script_failed`。 |
| `allow` | `workdir` 或 `vendor-dir` | 项目和每个 vendor 的豁免条目（[allow.md](allow.md)）：格式、到期、是否用上、复核。 |
| `pins` | `project` | `lunar.lock` 从 ref 钉住的每个提交仍须可达（见下）。需要联网和 git。 |
| `index` | `locked` | `lunar.toml` 里每个写了 `tag` 的 vendor 和缓存里的索引核对（见下）。只读索引缓存，不联网。 |

`--only` 只跑指定的节（可重复）。`--offline` 跳过 `pins`。

`--vendor-dir` 和构建一样，每个有特性的仓库可给一次（不带 ID 是 lunar 的）；其他仓库读本地克隆。只有 lunar
仓库的项目输出不变，不论它有哪些没有特性的 vendor。有多个仓库时，`vendor` 节每个仓库一项，lunar 的在前，各带 `repository`（条目 ID；lunar
的是 `lunar`），照 `lunar vendor check --vendor <id>` 连同 Rust 源码一起查；之后一项名为 `repositories`，把每个仓库的
工作树合成一个索引，照下一次 `lunar vendor lock` 的做法查项目 vendor 图。有仓库读不了时 `repositories` 是
`unavailable`。`--only vendor` 跑这些所有项。`format` 节照旧查项目和 lunar 的树，另一个仓库的东西一概不跑：
不跑它的脚本，也不在它的树里跑 `lunar fmt --check`（tombi 会读那棵树的配置）。其他每个仓库得到一条
`N-UNCHECKED` 说明，说它的格式化没跑；说明不让这节失败，带 `--strict` 也不会。有仓库列不出或读不了时这节是 `unavailable`。`allow` 节
读每个仓库的条目，`profiles` 和 `devices` 照构建读每个仓库。文本输出把另一个仓库的项写成 `vendor <id>`。有多
个仓库时，树建不了索引的 vendor 项是 `unavailable`，理由是 Rust 源码检查没跑。另一个仓库在锁定提交上读不了的
`N-UNCHECKED` 说明留在项里。这节从不检查内核符号，它们的说明照旧不列。

不带 `ref`、在锁定提交上读不出种类的条目（比如没有特性的 vendor 的旧克隆）本身不让 `vendor` 各项、`repositories`、`format`
或 `allow` 失败或 `unavailable`。
有别的有特性仓库时它没有 `vendor` 项：每个 `vendor` 项和 `repositories` 项用一条 `N-UNCHECKED` 说明点名它，
`repositories` 合成其他仓库，略过需要全部仓库的检查；`format` 和 `allow` 节也用一条 `N-UNCHECKED` 说明点名它，照常往下。
已知的只有 lunar 的仓库时，输出和只有 lunar 仓库时一样，没有说明。照构建读每个仓库的 `profiles` 和 `devices`，以及
`lock` 节（见下），仍然在它上面停下。

`index` 节读 lunar 用户的索引缓存（[index.md](index.md#缓存)）和 `lunar.lock`，查 `lunar.toml` 里每个锁在一个提交上、写了 `tag`、且缓存里有索引收了它的 URL 和这个 tag 的 vendor：这个 tag 的锁行提交不是索引钉的，或几个索引把这个发布钉到不同提交，报 `E-VENDOR-INDEX`（error）。有索引撤回了这个发布报 `W-VENDOR-YANKED`（warning，带索引给的理由）。有 error 时这节失败。否则只要有写了 tag 的 vendor 没能核对（缓存读不了，或缓存里没有索引收它的 URL 或这个 tag），这节就是 `unavailable`，`reason` 逐个点名这些 vendor，哪怕别的已经核过。CI 上一般如此，它从不让整体失败，带 `--strict` 也不会。写了 tag 的 vendor 全部核过时这节通过。没有 vendor 写 `tag` 时没什么可查：这节 `skipped` 并给出这个原因，带 `--strict` 也算通过。

`lock` 节先在锁定提交上读每个已锁、不写 `ref` 的条目的种类，然后只读 `lunar.lock` 和每个有特性的仓库、没有特性的 vendor 在本地克隆里的锁定提交（不读工作树，也不读 `--vendor-dir`，`vendor` 节怎么给都一样）。它按在锁定提交上声明插件的 vendor 算每条 `plugin` 行的 `scope`（[trust.md](trust.md#插件的作用范围)），和锁里记的不同的行（变宽变窄都算），以及它条目的锁定提交没有声明插件的行，都报 `vendor.lock_mismatch` 错误（`file` 是 `lunar.lock`，`subject` 是 `plugin <名>`，`next` 是 `lunar vendor lock`）。锁定的提交不在它的本地克隆里，或某个已锁条目的种类在那里读不出（[vendor.md](vendor.md#lunarlock-里的-vendor-列表)）时，这一节为 `unavailable`，原因写在 `reason`，不算失败。`vendor` 一节仍检查工作树（带项目 vendor 图），两者分开报。`lunar vendor check` 跑同一个审计，读不到锁定的提交或种类时给 `N-UNCHECKED` 提示。审计证明条目的锁定提交声明了行里的插件，只对没有特性的 vendor 的行这样做，有别的有特性仓库时对每一行都这样做。只有 lunar 的仓库时，不是没有特性的 vendor 的条目来的行不对照声明检查：它的 `scope` 必须为空（它的插件只作用在 lunar 的仓库里），只查这一点。没有没有特性的 vendor 的行时，审计除了条目的种类不读任何锁定提交。

JSON 的新增都是加字段，`schema_version` 不变：`sections` 里多一项 `lock`（在 `vendor` 和 `profiles` 之间，`--only lock` 选它），`input` 为 `locked`，字段和每一节相同。`lunar vendor lock` 的 JSON 里每个 `plugins` 项有 `scope`，也就是这个插件作用的、别的仓库的 vendor ID，排好序，为空时不写。

`pins` 节在 lunar 里跑，不用脚本，按项目加载时读到的 lock 检查。每个 `external` 从它的 `ref` 查，每个锁在一个提交上的 `vendor` 行（`lunar` 和每个没有特性的 vendor）从 `refs/heads/main` 查（`git@github.com:` 的 URL 按 https 查）。种类和 `lunar.toml` 条目不符的行是 `vendor.lock_mismatch`。tag 必须剥到这个提交（`git ls-remote`）。分支尖必须就是这个提交或以它为祖先（无树 fetch 到 `LUNAR_HOME/tmp` 下的临时仓库，分支尖取 fetch 拿到的那个）。ref 不再到达这个提交或不存在是 `pins.unreachable`（error）。远端读不了是 `pins.remote_unreadable`（error），其余的钉照查。没有 `lunar.lock` 时这节 `unavailable`（在 `N-TOOL-PIN` 注记之后）。没有 git 时 `unavailable`，并给 `tool.missing` 警告。git 建不起临时仓库是 `runtime.failed`（error）。

每节有一个 `status`：

| 状态 | 含义 |
| --- | --- |
| `pass` | 跑了，没有错误。 |
| `fail` | 发现错误。带 `--strict`（或在 CI 下）时，lint 也算错误（[见下](#--strict)）。 |
| `skipped` | 没跑（`reason` 说明原因，如 `--offline`）。 |
| `unavailable` | 因为缺脚本、工具或 vendor 树跑不了，或只跑了一部分（`reason` 说明缺什么）。不会让整体失败，但这节已经查出的错误照样让它失败；带 `--strict` 时这节失败。 |

JSON 文档（`schema_version` 1）有 `strict`、`status`（`pass` 或 `fail`）、`sections`，`allow` 节跑过时还有
`allow`：豁免条目的汇总。每节有 `name`、
`status`、`input`、`reason`、`errors`、`warnings`、`problems`，有多个有特性的仓库时每个 `vendor` 项还有 `repository`（lunar 的也有）。每个问题在各节形状相同：`code`、`level`
（`error`、`warning`、`note`）、`class`、`downgraded`、`vendor`、`subject`、`file`、`line`、`message`、`hint`、`next`。文档另有 `suppressed`。代号是
[errors.md](errors.md) 里的检查代号和错误码；`format` 节的脚本以 0 和 127 以外的码退出是 `check.script_failed`，脚本要用但找不到的
工具是 `tool.missing` 警告，`hint` 说怎么装（全部开发工具见 `lunar doctor`）。

脚本告诉 lunar 缺工具的办法：输出里有一行 `missing tool: <名字>`，并以 127 退出（shell 找不到命令时的退出码）。
两个仓库的 `scripts/fmt.sh` 都照这个约定，缺 tombi 时 `lunar fmt` 也以 127 退出并输出 `missing tool: tombi`。脚本跳过缺工具的那几项、
在其余几项里查出问题时，改用它的失败退出码：这节失败，同时照样列出 `tool.missing` 警告。

`allow` 汇总有 `today`（检查条目所用的 UTC 日期）、`review_after`（取自 `lunar.toml [allow]`）、`total`、
`by_check`（每个检查的条目数）、`permanent`（所有 `expires = "never"` 的条目）、`expiring`（30 天内到期的条目，
最早到期的在前，各带 `days_left`）。条目字段同 [allow.md](allow.md)，另加 `kind`（`allow`、
`budget` 或 `pin`）、`vendor`（项目为 `null`）、`file`、`line`。`budget` 条目 `items` 的值是数量；`pin` 条目的值是
CRC 字符串（`crc-pin`）、`{ source, size, crc }` 表（`c-data-export`）或字节数（`by-value-aggregate`）。

文本输出每个问题一行：`<节> <代号> <级别> <位置> <说明>`。永久条目按检查计数，只打一行（`allow permanent: 104 entries in 10 checks
(unsafe 43, lunar-kernel-api 32, imported 11, …); lunar allow list --permanent lists them`，只列条目最多的三个检查；带 `-v` 时每个永久条目一行）。每个快到期条目一行。然后每节一行汇总，
最后一行 `check --all: pass|fail`。`vendor`、`allow` 节有文件和行号的问题下面，缩进的几行引出文件的那一行
（`  12 | 原文`）。同一节里代号、级别和说明（数字除外）都相同的问题达到四条时，只打第一条，下面一行
`  + <n> more with the same code and message (-v lists them)`；带 `-v` 全部打出，`--json` 始终列出全部问题。
这些附加行以空格开头，每个问题行仍以节名开头。

退出码：每节都通过、跳过或（不带 `--strict` 时，或 `index` 节）不可用时为 0；有节失败为 4；lunar 自身出错为 1。

### `--strict`

带 `--strict` 时，不管 `--warn`、`--allow`、`LUNAR_WARN`、`LUNAR_ALLOW` 和 `[lints]` 怎么写，每个 lint 都是错误，
并打印一次提示说明这一点。环境变量 `CI` 设成了空、`0`、`false` 以外的值时同样如此。各码的类别见 [errors.md](errors.md)，
以后新增的 lint 自动算在内，不用再维护名单。`--strict` 还让 `unavailable` 的节失败，所以严格运行（CI）
不会在没跑的检查上通过（`index` 节除外，它的缓存属于 lunar 用户而不是项目）；`skipped` 的节（`--offline` 下的 `pins`、没有 vendor 写 `tag` 时的 `index`）不算失败，`--only` 没选的节不出现在输出里。

## `lunar allow list`

```sh
lunar allow list [--permanent] [--expiring <days>] [--vendor-dir [<id>=]<dir>]...
```

列出项目和每个有特性的仓库里各 vendor 的豁免条目（每个仓库读本地克隆的工作树，或它的 `--vendor-dir`，每个仓库给一次），以及 `lunar check --all` 的 `allow`
节会报的问题。`--permanent` 只留 `expires = "never"` 的条目。`--expiring <days>` 只留这么多天内到期的条目，
已过期的也算。只读。

JSON 文档（`schema_version` 2：相对 1，`kind` 可以是 `pin`，`items` 的值可以是字符串或表）有 `today`、`review_after`、`vendor_unread`（vendor 条目没读成的原因，或
`null`）、`entries`（每条同上文 `allow` 汇总里的条目，另加 `days_left`，永久条目为 `null`）、`problems`
（`code`、`level`、`vendor`、`file`、`line`、`message`）。

退出码：0，条目有问题时也是 0；lunar 自身出错为 1。

## `lunar allow diff`

```sh
lunar allow diff --base <rev> [--vendor <id>] [--vendor-dir [<id>=]<dir>]
```

比较工作树里 `allow/` 的条目和 git 版本 `<rev>` 的条目：项目的 `allow/`，或者带 `--vendor` 或 `--vendor-dir` 时
所选仓库那棵树里每个 vendor（根 vendor 和每个成员）的 `allow/`（[只读一个仓库的命令](#只读一个仓库的命令)）。条目按种类、`check`、`scope`、`item` 配对。新增条目、调高
`value` 或 `items` 里的数、改 `pin` 条目 `items` 里的任何值、新增 `items` 键、推后 `expires`、改成 `never`，这些是放宽。删条目、调低数、删 `items` 键、
提前 `expires`、把 `never` 改成日期，这些是收紧。读条目时不做 `allow` 节的格式检查，旧格式的版本也能比较。只读。

文本输出是 Markdown，有「Loosened」和「Tightened」两张表，供 CI 的 job summary 用。JSON 文档（`schema_version` 1）有
`repository`（`build` 或 `vendor`）、`base`、`loosened`、`tightened`（每项改动带 `kind`、`check`、`scope`、
`item`、`file`、`change`（`added`、`removed`、`value`、`items`、`items-added`、`items-removed`、`expires`）、
`path`（`items` 键）、`from`、`to`）、`unreadable`（解析失败而略过的条目文件）和 `duplicates`（同一版本里写了不止一次的条目，按文件名取第一条比较）。读条目时不做格式检查，所以重复里格式不对的那条可能正是被比较的那条，而 `lunar check --all` 把它报成 `E-ALLOW-SCHEMA`，用的是另一条。

退出码：无论有什么改动都是 0。`<rev>` 不是这个仓库的版本或 lunar 自身出错时为 1。

## `lunar vendor bless`

```sh
lunar vendor bless [ID...] [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--renew ID...]
```

在 lunar 的仓库或 `--vendor` 选中的仓库的 vendor 工作树（本地克隆或 `--vendor-dir`；ID 或 `--renew` 点名另一个仓库的特性是 `config.invalid`，提示 bless 它的 `--vendor`）里重写由所选特性（不给 ID 也不给 `--renew` 时是全部特性）的源码决定的金样，让人审 diff：所属
vendor `allow/` 里的 `unsafe` 预算条目（[allow.md](allow.md)）、每个特性的 CRC 钉金样 `abi/crc-pins.txt` 和 ABI 面金样 `abi/surface.txt`
（[features.md](../reference/features.md)）。`--renew` 把所列特性所有钉的复核日期改成今天，这些特性也一并 bless；只给 `--renew` 不给 ID 时只 bless 这些特性。
先扫描全部选中特性。有扫描不完整、有条目需要只有人能写的理由、金样按检查的读法解析不了、或要写的文件在符号链接下面时，
什么都不写（`vendor.bless_failed`）。只写内容有变化的文件，每个都先写成新文件再改名盖过旧文件，所以旧文件的其他硬链接内容不变。新文件沿用旧文件的权限（新路径在 Unix 上为 0644），在此之前只有属主可读。
不提交。目标必须是 git 工作树的顶层（`vendor.directory_invalid`）。

文本输出每个文件一行，`written <file>` 或 `removed <file>`，最后一行汇总。JSON 文档（`schema_version` 1）有 `root`（写入的树）、
`features`（扫描的 ID）和 `changed`（每个文件有 `file`，相对 vendor 根目录；`kind`，`unsafe`、`crc-pins` 或 `abi-surface`；`action`，
`written` 或 `removed`）。

退出码：金样已写入或本来就是最新时为 0，拒绝时为 4，lunar 自身出错时为 1。

## `lunar index check` 和 `lunar index bless`

```sh
lunar index check [--base <rev>] [<id>...]
lunar index bless [<id>...]
```

检查索引仓库，并写它的 derived 文件（[index.md](index.md)）。它们在索引仓库的根目录运行，不加载项目。文本输出见 [cli.md](../cli.md#lunar-index)。

`check` 的 JSON 文档（`schema_version` 1）有 `entries`（条目数，也就是 `vendors/` 里的文件数）、`checked`（从远端读过的发布，按索引顺序。每项有 `id`、`tag` 和 `commit`）和 `problems`。`bless` 的 JSON 文档（`schema_version` 1）有 `written`（写下的 derived 文件，从仓库根算起）、`added`（加的行，每项有 `id`、`tag` 和 `commit`）和 `problems`。问题的形状和别的命令一样：`code`（`E-INDEX`、`E-INDEX-DEP`、`E-INDEX-FROZEN` 或 `E-INDEX-RELEASE`）、`level`、`class`、`downgraded`、`file`（相对索引仓库；`vendors/<id>.toml`、`derived/<id>.toml`、`index.toml` 或一个目录）和 `message`。没有 `line`。

```json
{
  "schema_version": 1,
  "entries": 1,
  "checked": [
    {
      "id": "tools",
      "tag": "v1",
      "commit": "0123456789abcdef0123456789abcdef01234567"
    }
  ],
  "problems": [
    {
      "code": "E-INDEX",
      "level": "error",
      "class": "error",
      "downgraded": false,
      "file": "derived/tools.toml",
      "message": "entry tools has no derived file; run `lunar index bless tools`"
    }
  ]
}
```

退出码：没有问题是 `error` 级别时为 0。有时为 4，远端读不到（`E-INDEX-RELEASE`）也一样，命令以 `index.invalid`、`index.not_found` 或 `cli.argument_invalid` 停下时也一样。lunar 自己出错时为 1。对 `bless`，有 error 级别的问题表示那个条目什么都没写。

## 只读一个仓库的命令

```sh
lunar vendor list|check|bless|render ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar dev start ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar allow diff ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar <命令插件> ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
```

这些命令读一个有特性的仓库。`--vendor <id>` 选它：`lunar`，或 `lunar.toml` 里不带 `ref`、`lunar.lock` 把它锁成
有特性的仓库的条目。其他都是 `vendor.unknown`，在锁定提交上读不出种类的条目（克隆或提交不在，或根 `vendor.toml`
解析不了）也是。`lunar.lock` 没锁的条目是 `vendor.not_locked`。不给 `--vendor` 时由 `--vendor-dir <id>=<dir>` 的
ID 选，再不然是 lunar 的。`--vendor-dir` 给所选仓库的工作树。ID 和 `--vendor` 不同是 `vendor.directory_invalid`，
树不是所选仓库、或不是它锁定时的种类也是（[vendor.md](vendor.md#多个有特性的仓库)）。不给
`--vendor-dir` 时，vendor 命令和 `dev` 读所选仓库的本地克隆（另一个仓库的 URL 要在 `trust.toml` 里有
`features = true`）。lunar 仓库的克隆不存在是 `vendor.directory_invalid`，`vendor render` 没用 `--vendor` 或
`--vendor-dir <id>=<dir>` 点名仓库时照旧报成纯文本的 `runtime.failed`；另一个仓库的克隆不存在时读不出它的种类，
选它是 `vendor.unknown`。命令插件的 `vendor` 来源是所选仓库的锁定提交。两个选项都不给时，`allow diff` 比较项目的
`allow/`。

有别的有特性仓库时，所选仓库总是和其他每个仓库在 `lunar.lock` 锁定的提交合起来读，不论它 requires 不 requires
它们的 vendor：它的 `requires` 对着它们解析，跨仓库的规则（ID、别名、命名空间）和它们一起检查；命令仍然只列出、
渲染、bless 或导出所选仓库的特性。种类已知的另一个仓库（lunar 的总是已知；别的仓库克隆里有 `lunar.lock` 锁定的
提交、在那里是有特性的仓库时已知）在锁定提交上读不了时（lunar 的克隆或提交不在，仓库的 URL 在 `trust.toml` 里没有
`features = true`，或它的索引建不起来），`vendor list`、`vendor render`、`vendor bless`、`allow diff` 和命令插件
报错停下，而 `vendor check` 把每个这样的仓库记为 `lunar.lock` 上的 `N-UNCHECKED` 提示，略过需要它的检查，照常往下。
不带 `ref`、在锁定提交上读不出种类的条目（克隆或提交不在，或根 `vendor.toml` 解析不了；比如没有特性的 vendor 的
旧克隆）本身不让这些命令停下：它们读种类已知的
仓库，有别的有特性仓库时 `vendor check` 用一条 `N-UNCHECKED` 提示点名这个条目；已知的只有 lunar 的仓库时，输出和
只有 lunar 仓库时一样。`dev start` 照构建用每个仓库解析 profile，所以这种条目像让构建停下一样让它停下。`vendor check` 给另一个仓库的插件报的问题，文件里带上那个仓库（`<id>:<文件>`）。

## 读取索引的命令

```sh
lunar index update
lunar index list
lunar vendor search [<word>...] [--offline]
lunar vendor info <[index/]id> [--offline]
lunar plugin search [<word>...] [--offline]
```

从 lunar 用户的缓存读索引，在项目里或项目外都行（[index.md](index.md#读取索引)）。文本输出见 [cli.md](../cli.md#读取索引)。每个文档都有 `schema_version` 1 和 `indexes`，按读的顺序（官方索引在前）每个索引一个对象：

| 字段 | 含义 |
| --- | --- |
| `name` | 索引的名字：官方索引是 `lunar`，其他是它的 `index` 条目的 `name`。 |
| `url` | 它写下的 URL。 |
| `state` | `updated`（本命令取回的）、`cached`（从缓存读的：给了 `--offline`，或取回失败）、`unavailable`（没取回，缓存里也没有）或 `invalid`（它的 `index.toml` 缺失或加载不了；它的条目一个都不读）。 |
| `commit` | 读到或取回的提交，没有时为 `null`。 |
| `fetched` | 缓存上次取回的时间，UTC（`2026-12-07T06:50:43Z`），或 `null`。 |
| `entries` | 读到的条目数；文件有错的条目不算。 |
| `reason` | 没取回或没读的原因，lunar 自己的话；其他时候为 `null`。取回失败且缓存也加载不了时写出两个原因。 |
| `problems` | 索引里每个坏文件一个问题，形状同 `lunar index check`（`file` 相对索引仓库）；每个都让它的条目被跳过。 |

`lunar index update` 和 `lunar index list` 只输出 `indexes`。

`lunar vendor search` 另有 `vendors`，也就是匹配的 vendor，每项有：

| 字段 | 含义 |
| --- | --- |
| `index`、`id` | 给出这个 vendor 的索引，以及它在那里的 ID。 |
| `url` | 仓库，按那个索引写的。 |
| `tag` | 最新可用发布（[index.md](index.md#最新可用发布)），或 `null`。 |
| `kind` | `features` 或 `plugins`，按它显示的那个发布的声明：`tag`，`tag` 为 `null` 时是最新的发布。 |
| `name`、`description` | 按那个发布的声明；`description` 可以是 `null`。 |
| `listed` | `lunar.toml` 里与这个 vendor 同 URL 的 vendor 条目（不论 ID）的 ID，否则为 `null`。 |
| `id_taken_by` | `lunar.toml` 里占了这个 vendor 的 ID、却属于别的仓库的 vendor 条目的 URL，否则为 `null`。 |

`lunar vendor info` 另有：

| 字段 | 含义 |
| --- | --- |
| `index`、`id`、`url`、`owners` | 这个 vendor，按第一个列出它的 URL 的索引给出的。 |
| `also` | 也列出这个 URL 的其他索引，每项 `{ index, id }`。 |
| `releases` | 每个发布，从旧到新：`tag`、`commit`、`yanked`（第一个撤回它的索引的 `{ index, reason }`，或 `null`）、`conflict`（把这个 tag 钉到另一个提交的索引的 `{ index, commit }`，或 `null`）、`needs`（它要的 lunar 版本比当前 lunar 新时是那个版本，否则 `null`）、`kind`、`lunar`（它声明的版本，或 `null`）和 `available`。 |
| `latest` | 最新可用发布的 tag，或 `null`。 |
| `release` | `latest` 在 `derived/<id>.toml` 里的那一行（`latest` 为 `null` 时是最新发布的那一行），格式见 [index.md](index.md#derivedidtoml)。 |
| `project` | 在有这个 vendor 同 URL 的 vendor 条目的项目里：`vendor`（条目的 ID）、`commit`（`lunar.lock` 锁定的提交，或 `null`）和 `tag`（有这个提交的发布，或 `null`）。否则为 `null`。 |
| `id_taken_by` | 同 `vendor search`。 |

`lunar plugin search` 另有 `plugins`，也就是匹配的插件，每项有 `name`、`permission`、`summary`、`commands`、`index` 和 `id`（它的 vendor）、`tag`（它来自 vendor 的哪个发布）和 `listed`（同 `vendor search`）。

```json
{
  "schema_version": 1,
  "indexes": [
    {
      "name": "lunar",
      "url": "https://github.com/Lunation-Studio/lunarkernel_index_oss",
      "state": "cached",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "fetched": "2026-12-07T00:00:00Z",
      "entries": 2,
      "reason": null,
      "problems": []
    }
  ],
  "vendors": [
    {
      "index": "lunar",
      "id": "lunar-plugins",
      "url": "https://github.com/lunar-example/plugins",
      "tag": "v0.2.0",
      "kind": "plugins",
      "name": "The lunar-plugins vendor",
      "description": "Official lunar plugins",
      "listed": null,
      "id_taken_by": null
    }
  ]
}
```

退出码：`lunar index list` 为 0。`lunar index update`：每个索引都是 `updated` 时为 0，有一个 `invalid` 时为 4，有一个取不回时为 1。搜索命令和 `vendor info`：至少读了一个索引时为 0，什么都没匹配也是 0。`index.unavailable`（一个索引都没读到，或 `vendor info` 点名的索引没读到）为 1，`index.not_found` 和 `index.ambiguous` 为 4。项目加载不了时，这些命令和其他命令一样以项目的错误停下。

## `lunar vendor add`

```sh
lunar vendor add <[index/]id>[@<tag>]... [--local <dir>] [--allow-yanked]
```

它做什么见 [cli.md](../cli.md#添加-vendor)。文档有 `schema_version` 1 和：

| 字段 | 含义 |
| --- | --- |
| `vendors` | 添加的 vendor：先是点名的，再是它们硬 `requires` 需要的无特性 vendor。每项有 `id`（它在 `lunar.toml` 里的条目）、`index`（给出这个发布的索引）、`url`、`tag`、`commit`、`kind`（`features` 或 `plugins`）、`local`（照 `lunar.toml` 里写的）、`requested`（因依赖而加的为 `false`）、`created`（克隆由本次新建并检出），以及按索引推出的 `permission`（插件里最高的权限，或 `null`）、`hooks` 和 `keys`。 |
| `notes` | 关于这次改动的说明：取不回的索引、没有添加的可选依赖、要更新 lunar 的更新发布、钩子不作用于项目里任何 vendor 的 vendor。 |
| `written` | 写了的文件，按写入顺序：`trust.toml`（信任检查往里加了内容时）、`lunar.lock`、`lunar.toml`。 |
| `next` | 要跑的命令：每个原本就存在的克隆一条 `git -C <dir> checkout --detach <commit>`，添加的 vendor 有 Rust 插件时再加 `lunar plugin fetch`。 |

```json
{
  "schema_version": 1,
  "vendors": [
    {
      "id": "lunar",
      "index": "lunar",
      "url": "https://github.com/lunar-example/vendor",
      "tag": "v0.5.0",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "kind": "features",
      "local": "../vendor",
      "requested": true,
      "created": true,
      "permission": null,
      "hooks": false,
      "keys": false
    }
  ],
  "notes": [],
  "written": ["trust.toml", "lunar.lock", "lunar.toml"],
  "next": []
}
```

退出码：0；`cli.argument_invalid`、`index.*`、`vendor.index_mismatch`、`vendor.dependency_invalid`、`vendor.directory_invalid`、`vendor.lock_mismatch`、`vendor.manifest_invalid`、`config.edit_refused` 和信任错误为 4；`network.fetch_failed`、`index.unavailable` 和 `vendor.incomplete`（部分文件已写；消息说明哪些、怎样收尾）为 1。

## `lunar vendor update`

```sh
lunar vendor update [<id>...] [--tag <tag>] [--allow-yanked]
```

做什么见 [cli.md](../cli.md#更新和删除-vendor)。它的文档 `schema_version` 为 1，字段：

| 字段 | 含义 |
| --- | --- |
| `updated` | 换到别的发布的条目，或重新取回了发布的条目（克隆里缺这个 tag）。每项有 `id`、`index`、`url`（照 `lunar.toml` 的写法）、`previous_tag`、`tag`、`previous_commit`（`lunar.lock` 为旧 tag 锁的提交，或 `null`）、`commit`、`local`、`created`（本次新建并检出了克隆）和 `changes`：按索引行比出的两个发布的差异，一行一条，没有差异时是说明没有差异的一行。 |
| `added` | 新发布硬依赖的无特性 vendor，格式同 `lunar vendor add` 的 `vendors`（`requested` 为 `false`）。 |
| `current` | 已在选定发布上、锁行和本地 tag 都在它的提交上的条目 ID。 |
| `skipped` | 命令不更新的条目，每项有 `id` 和 `reason`（没有 `tag`、源码仓库 vendor，或没有索引收它的 URL）。 |
| `notes` | 同 `lunar vendor add`；无事可做时有 `nothing to update`。 |
| `written` | 按顺序写了的文件：`trust.toml`、`lunar.lock`、`lunar.toml`；什么都没变时为空。 |
| `next` | 每个已存在的克隆（被更新 vendor 的克隆总是）一条 `git -C <dir> checkout --detach <commit>`，改动中的 vendor 有 Rust 插件时最后是 `lunar plugin fetch`。 |

```json
{
  "schema_version": 1,
  "updated": [
    {
      "id": "lunar-plugins",
      "index": "lunar",
      "url": "https://github.com/lunar-example/lunar-plugins",
      "previous_tag": "v1",
      "tag": "v2",
      "previous_commit": "0123456789abcdef0123456789abcdef01234567",
      "commit": "89abcdef0123456789abcdef0123456789abcdef",
      "local": "../lunar-plugins",
      "created": false,
      "changes": [
        "requires [lunar] -> [lunar, tools (without features)]",
        "plugin probe: permission none -> sandbox"
      ]
    }
  ],
  "added": [
    {
      "id": "tools",
      "index": "lunar",
      "url": "https://github.com/lunar-example/tools",
      "tag": "v1",
      "commit": "fedcba9876543210fedcba9876543210fedcba98",
      "kind": "plugins",
      "local": "../tools",
      "requested": false,
      "created": true,
      "permission": "sandbox",
      "hooks": false,
      "keys": false
    }
  ],
  "current": ["lunar"],
  "skipped": [
    {
      "id": "mine",
      "reason": "it has no tag: `lunar vendor lock` locks it at the main of its local clone"
    }
  ],
  "notes": [],
  "written": ["trust.toml", "lunar.lock", "lunar.toml"],
  "next": ["git -C '/work/lunar-plugins' checkout --detach 89abcdef0123456789abcdef0123456789abcdef"]
}
```

退出码同 `lunar vendor add`。

## `lunar vendor remove`

```sh
lunar vendor remove <id>
```

做什么见 [cli.md](../cli.md#更新和删除-vendor)。它的文档 `schema_version` 为 1，字段：

| 字段 | 含义 |
| --- | --- |
| `id`、`url`、`local` | 删掉的条目，照 `lunar.toml` 的写法；`local` 处的克隆保留。 |
| `unrequired` | 被删 vendor 依赖过、现在没人再依赖的 `lunar.toml` vendor。它们仍然列着。 |
| `notes` | `unrequired` 里每个 vendor 一条，再加一条说明克隆和 `trust.toml` 条目保留。 |
| `written` | 按顺序写了的文件：`lunar.lock`、`lunar.toml`。 |

```json
{
  "schema_version": 1,
  "id": "extras",
  "url": "https://github.com/lunar-example/extras",
  "local": "../extras",
  "unrequired": ["tools"],
  "notes": [
    "vendor tools stays listed, but nothing requires it any more now that extras is gone: lunar vendor remove tools",
    "the clone /work/extras and the trust.toml entry of https://github.com/lunar-example/extras stay as they are"
  ],
  "written": ["lunar.lock", "lunar.toml"]
}
```

退出码：成功为 0。`cli.argument_invalid`（`lunar`，或 `lunar.toml` 没列的 vendor）、`vendor.dependency_invalid`（别的已列 vendor 硬依赖它，消息点名是谁）、`vendor.lock_mismatch`、`config.edit_refused` 和信任错误为 4，`vendor.incomplete` 为 1。

## `lunar publish`

```sh
lunar publish <vendor|lunar|plugins> (--out <dir>|--list) [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--lunar-dir <dir>] [--plugins <id>] [--plugins-dir <dir>]
```

`lunar publish` 由维护者自用的命令插件提供，这个插件不公开。插件扫描并导出公开快照。lunar 从项目锁文件解析提供者，提供锁定的来源树或工作树覆盖，并在插件报告成功后安装核验过的输出。见[命令插件协议](../reference/plugins.md#命令插件)。

`plugins` 来源恰好是一个没有特性的 vendor。`--plugins <id>` 选它：必须是 `lunar.toml` 里不带 `ref`、不是 `lunar` 的条目，`lunar.lock` 锁了它，且它在锁定提交上是没有特性的 vendor，否则 `cli.argument_invalid`。不给时，锁里只有一个没有特性的 vendor 就用它，有多个或没有时这个来源是 `unavailable`（"several vendors without features: name one with --plugins"、"no vendor without features" 或 "lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`"），所以 `publish vendor` 和 `publish lunar` 仍能跑，`publish plugins` 报这个来源。`--plugins-dir <dir>` 用工作树替换选中 vendor 的锁定提交，那里根 `vendor.toml` 的 `id` 必须是选中的 vendor 且没有 `namespace`。没有选中的 vendor、`id` 不同或有 `namespace` 都是 `cli.argument_invalid`。给不读 `plugins` 来源的命令插件传 `--plugins` 或 `--plugins-dir` 也是 `cli.argument_invalid`。`vendor` 来源默认是 lunar 仓库的锁定提交。`--vendor <id>` 改选另一个有特性的仓库的锁定提交，`--vendor-dir [<id>=]<dir>` 给所选仓库的工作树，它必须是这个仓库、且是锁定时的种类（[只读一个仓库的命令](#只读一个仓库的命令)）。上下文里的 `sources.plugins` 是至多一个来源的列表，挂载在 `/lunar/src/plugins`。

导出和扫描规则、`publish.toml` 和报告格式都由插件定义。

## `lunar trust`

```sh
lunar trust list
lunar trust add <url> [--plugins none|sandbox|network|host] [--features]
lunar trust init
```

项目信任的来源，记在 `trust.toml` 里（[trust.md](trust.md)）。别的加载项目的命令都会
核信任，这几个命令不核，所以信任核不过时照样能用。`list` 和 `init` 仍核 `lunar.lock [lunar]` 的工具钉（并交给 `lunar tool install` 装好的钉住的 lunar，见 [`lunar tool`](#lunar-tool-install-和-lunar-tool-list)）；
`add` 只找项目根目录，不核工具钉。带 `--features` 时它还读 `lunar.toml`、`lunar.lock` 和本地克隆，用来核锁定的提交。

`list` 列出每个要信任的来源，不联网。JSON 文档（`schema_version` 1）有 `file`（`trust.toml`）、
`exists`、`sources` 和 `trusted`。每个来源有 `kind`（`vendor`、`external`、`devices`、`source`、
`toolchain`、`ak3`、`busybox`、`plugin`、`tool`）、`id`（插件是插件名，`tool` 是 `lunar`）、`url`（原样；插件是它的 vendor 的 URL）、`normalized`（`trust.toml` 存的形式，URL 不被接受时为
`null`）、`from`、`at`（写在哪，和错误里的 `at` 一样）、
`trusted`、`plugins`（它在 `trust.toml` 里那条的档位，没有就是 `null`）和 `permission`（锁定插件的权限，其他为 `null`）。文本表格有 `PERMISSION` 列，条目有 `features = true` 时 `PLUGINS` 列后面加 `, features`。`trusted` 的每条有
`url`、`plugins`、`features`（条目有没有 `features = true`）和 `used`（是否有来源用到这个 URL）。

`add` 接受完整 URL（`https://`、`ssh://` 或 `user@host:path`）或存的形式 `host[:port]/path`，以
`plugins`（默认 `none`）存入规整后的 URL，或把已有条目的档位改成 `--plugins` 给的值；不给
`--plugins` 时已有条目保持原档位。`--features` 还写入 `features = true`（不给时已有条目保持原样），写之前先核
`lunar.lock` 为这个 URL 上的有特性仓库锁定的每个提交在 URL 的 `main` 分支上（[trust.md](trust.md#有特性的仓库)）。
不在或查不了报 `trust.unconfirmed`，什么都不写。核过之后、写之前 `lunar.lock` 里这个 URL 的行变了也一样。跑这个命令本身就是确认。JSON 文档（`schema_version` 1）有 `file`、`url`（规整后）、
`plugins`、`features`（条目有没有 `features = true`）、`checked`（为 `--features` 核过的每个提交，写成 `vendor` 和 `commit`）和
`result`（`added`、`updated` 或 `unchanged`）。

`init` 写出 `trust.toml`，内容是 `list` 会列出的每个来源，档位是 `plugins = "none"`。`lunar.lock` 锁定了某仓库的插件时，这个仓库取这些插件里最高的权限，清单的 `PLUGINS` 列写出它。在 `lunar.lock` 锁定的提交里是有特性仓库的，每个这样的提交核过在 URL 的 `main` 分支上之后得到 `features = true`，并打一行 `note:`（要联网）。不在那里、查不了，或在锁定提交里读不出 vendor 的种类时不写这个标记，并往 stderr 打一行 `note:` 给出 `lunar trust add '<url>' --features`。文件已存在时
拒绝（`trust.exists`）。在终端里它先列出这些来源，问一次 `[y/N]`，答别的就什么都不写
（`trust.declined`）。没有终端或给了 `--json` 时，跑这个命令本身就是确认：它写文件，并打印清单。
JSON 文档（`schema_version` 1）有 `file` 和 `trusted`（每条的 `url`、不是 `none` 时的
`plugins` 和为 `true` 时的 `features`），按 URL 排序。

退出码：成功为 0。`trust.invalid`、`trust.exists`、`trust.declined`、不被接受的 URL（`add` 报
`cli.argument_invalid`，`init` 报 `trust.unconfirmed`）、`add --features` 发现锁定的提交不在 `main` 上（`trust.unconfirmed`）或项目加载失败为 4。lunar 自身出错为 1。

## `lunar plugin list`

```sh
lunar plugin list
```

文档有 `schema_version` 1、`plugins`（项目的插件和它的 vendor 的插件，项目之外为空）和 `global`，一个关于全局插件的对象（[全局插件](../reference/plugins.md#全局插件)）：

| 字段 | 含义 |
| --- | --- |
| `global.plugins` | 每个全局 vendor 的插件一个对象，按名字排序：先是能运行的，再是其余的。每个对象有 `name`、`version`、`entry`、`entry_found`、`entry_path`、`permission`、`commands`、`reads`、`from`（`global:<id>`）、`requires`（在全局插件之间判定）、`available`、`unavailable`（不可用的原因，否则 `null`）、`shadowed_by`（`vendor:<id>`，或遮住它的项目插件的标签，否则 `null`）、`summary` 和 `dir`。 |
| `global.unavailable` | `null`，或全局插件整个不用的原因（lunar 用不了的 `global.toml` 或目录），此时 `plugins` 为空。 |

全局插件的 `plugin show --json` 有项目插件文档的字段：`from` 是 `global:<id>`，`available`、`unavailable` 和 `shadowed_by` 同上，`features` 和 `overrides` 为空，`lock_problem` 为 `null`。

## 全局安装

```sh
lunar vendor add --global <[index/]id>[@<tag>]... [--allow-yanked]
lunar vendor update --global [<id>...] [--tag <tag>] [--allow-yanked]
lunar vendor remove --global <id>
lunar vendor show --global
```

它们做什么见 [cli.md](../cli.md#全局安装)。它们不读项目，每个文档的 `schema_version` 都是 1。`add` 和 `update` 输出同一种文档：

| 字段 | 含义 |
| --- | --- |
| `vendors` | 点名的 vendor（`update` 不给 ID 时是每个全局 vendor），每个有 `id`、`url`（按索引的写法）、`tag`、`commit`、`previous_tag`（更新前的 tag；`add` 为 `null`）、`plugins`、`unusable` 和 `changed`（`global.toml` 对它是否有变化）。 |
| `vendors[].plugins` | 作为全局插件运行的插件，也就是 `global.toml` 的行：`name`、`from`（`global:<id>`）、`path`、`commit`、`permission`（恒为 `sandbox`）、`commands` 和 `reads`。 |
| `vendors[].unusable` | 不运行的插件，每个有 `name` 和 `reason`。 |
| `notes` | 关于这次变更的 note：取不到的索引、需要更新 lunar 的发布、`update` 给没变的 vendor 重新导入进 bare 仓的 tag（`changed` 仍为 `false`）、`the global vendors are up to date; nothing was written`、`no global vendor is installed`。 |
| `written` | 写了的文件：`global.toml`，或什么都没写。不列 bare 仓。 |

```json
{
  "schema_version": 1,
  "vendors": [
    {
      "id": "acme-tools",
      "url": "https://github.com/acme/lunar-tools",
      "tag": "v1.2.0",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "previous_tag": null,
      "plugins": [
        {
          "name": "kfmt",
          "from": "global:acme-tools",
          "path": "plugins/kfmt",
          "commit": "0123456789abcdef0123456789abcdef01234567",
          "permission": "sandbox",
          "commands": ["kfmt"],
          "reads": ["vendor"]
        }
      ],
      "unusable": [
        {
          "name": "gate",
          "reason": "it has build hooks, which act only on a project's build, and no global vendor takes part in one"
        }
      ],
      "changed": true
    }
  ],
  "notes": [],
  "written": ["/work/data/lunar/global.toml"]
}
```

两个命令都在终端里问，所以带 `--json` 时只有不需要问才能成功：`add` 总要问，因此以 `trust.unconfirmed` 停下。只改 tag 和提交、或什么都没改的 `update` 会输出文档。

`remove` 输出 `removed`（ID）、`repository`（这个 vendor 的 bare 仓，留着）和 `written`。它总要问，所以带 `--json` 时以 `trust.unconfirmed` 停下。

```json
{
  "schema_version": 1,
  "removed": "acme-tools",
  "repository": "/work/data/lunar/vendors/0123456789abcdef0123456789abcdef.git",
  "written": ["/work/data/lunar/global.toml"]
}
```

`show` 输出 `vendors`，每个有 `id`、`url`、`tag`、`commit`、`plugins`（已批准的插件名）和 `newer`（索引缓存里更晚且能装的发布的 tag，否则 `null`），以及 `notes`，有 `newer` 的每个 vendor 一条，写明 `lunar vendor update --global <id>`，不带 `--tag` 的更新会选别的发布时还带上 `--tag <tag>`。`vendors` 为空表示没有装全局 vendor。

```json
{
  "schema_version": 1,
  "vendors": [
    {
      "id": "acme-tools",
      "url": "https://github.com/acme/lunar-tools",
      "tag": "v1.2.0",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "plugins": ["kfmt"],
      "newer": "v1.3.0"
    }
  ],
  "notes": [
    "global vendor acme-tools has a newer release v1.3.0: lunar vendor update --global acme-tools"
  ]
}
```

退出码：成功为 0。4 用于 `cli.argument_invalid`（vendor 已装、没装、不能做全局 vendor，别的全局 vendor 已有的名字或命令，官方以外的索引）、`config.invalid`、`trust.unconfirmed`（没有终端，或询问期间 `global.toml` 变了）、`trust.declined`、`project.not_found`（`--project` 指不到项目）和 `index.*` 错误。1 用于 `network.fetch_failed` 和 `index.unavailable`。

## `lunar plugin fetch`

```sh
lunar plugin fetch [--vendor-dir [<id>=]<目录>]...
```

对 `lunar.lock` 为各 vendor 锁定的 Rust 插件（`cargo` 入口），在它们锁定的提交上取 Cargo 依赖（见[构建链插件](../reference/plugins.md)的 **vendor 的 Rust 插件**）。它不 fetch 任何 git 仓库，也不写 lock。没有 `lunar plugin lock`，因为 `lunar vendor lock` 锁每个 vendor 的插件，没有特性的 vendor 也一样。

加 `--json` 输出 `schema_version` 2 和 `vendor_plugins`，每个 Rust 插件一个对象，按名字排序。每个对象有 `name`、`from`（`vendor:<id>`）、`path`、`commit`、`cargo`（`cargo fetch --locked` 的隔离方式：`host` 或 `network`；插件失败时为 `null`），插件失败时还有 `error`：`code`、`message`、`hint`（没有时不出现）和 `next`，和命令失败时报的一样（[errors.md](errors.md)）。版本 1 还有 `repositories` 列表，现在没有了。锁定提交里有问题的插件（解压不出来，或 `lunar.lock` 没有按声明锁定它）不论入口是什么，都带着它的错误列出来。

加 `--vendor-dir [<id>=]<目录>`（每个有特性的仓库一次）时，命令改为取每棵给出的 vendor 工作树声明的、带钩子（`plugin.toml` 的 `hooks`）的 Rust 插件的 Cargo 依赖：就地读取，按它们自己的 `Cargo.lock` 取，和带 `--vendor-dir` 的构建运行它们的方式一致。权限是 `host` 时在宿主上取，否则在带网络的沙箱里。这些插件没有锁定的提交：JSON 里 `commit` 是 `""`，文本形式显示 `working-tree`。权限高于 `trust.toml` 给这棵树的仓库的 `plugins` 级别的插件不取（构建也不会运行它），带 `plugin.not_locked` 列出。`lunar.lock` 锁定的插件（含没有特性的 vendor 的）仍由不带选项的命令取。带钩子的插件没取，从这棵树构建或检查就以 `plugin.not_fetched` 失败，并提示运行这条命令（lunar vendor 的 `lunar-rust` 插件在 `lunar check --all --vendor-dir <目录>` 之前需要它，见[构建链插件](../reference/plugins.md#scan-阶段)）。

`lunar.toml` 列了、`lunar.lock` 没有锁的没有特性的 vendor，让命令在取任何东西之前以 `vendor.not_locked` 停下。`cargo fetch` 在哪跑：`lunar` 的 Rust 插件按各自的权限取（权限是 `host` 时在宿主上，否则在带网络的沙箱里）。没有特性的 vendor 的所有 Rust 插件，在这个 vendor 有一个生效的（没被项目插件覆盖的）、`lunar.lock` 按声明锁定的、带 `cargo` 入口的 `host` 插件时，都在宿主上取。否则都在带网络的沙箱里取（`exec` 或 `bin` 入口的 host 插件不算）。

退出码：成功为 0。有插件失败时为 1，lunar 自身出错也是 1。命令以 `vendor.not_locked`、`trust.unconfirmed`、`trust.conflict` 或别的配置错误停下时为 4（[errors.md](errors.md)）。项目插件无效（只在有 vendor 插件要取时才读）或项目加载不了时，它在取任何东西之前停下，打错误文档，退出码是错误自己的（4）。此后单个插件的错误，不论代码是什么（`plugin.not_locked`、`plugin.sandbox_unavailable`、`plugin.build_failed` 等），都是那个插件的 `error`，加上 stderr 上的一行 `warning[<码>]: plugin <名> of <from>: <消息>` 及它的 `hint:` 和 `try:` 行；其余插件照常取，stdout 打列表，退出码是 1，而不是错误自己的退出码。

带 `--global` 时，命令改为取全局 Rust 插件的 Cargo 依赖（[全局插件](../reference/plugins.md#全局插件)），在项目里或项目外都行；它不读项目，与 `--vendor-dir` 冲突。每个插件都在带网络的沙箱里取，放进全局插件的缓存。JSON 有 `schema_version` 2 和 `global_plugins`，每个行仍然成立的全局 Rust 插件一个对象，按名字排序，字段同 `vendor_plugins`（`from` 是 `global:<id>`，`cargo` 是 `network` 或 `null`，失败的插件有 `error`）。不可用且有下一步可做的全局插件在 stderr 得到一行 `warning:`，不列出。退出码为 0，有插件失败时为 1。

## `lunar plugin new`

```sh
lunar plugin new <name> [--rust]
```

用 lunar 的模板在 `[plugins] paths` 的第一个目录里写一个项目的新插件（[构建链插件](../reference/plugins.md)的**格式和第一个插件**）。
它的 JSON 文档（`schema_version` 1）有 `name`、`dir`（插件目录，在项目根之下时相对项目根）、`files`（写出的文件，相对
`dir`，按写入顺序）、`rust`（是否是 Rust 模板）和 `next`（接下来要运行的命令：加 `--rust` 时先是
`cargo build --release --manifest-path=<path>/Cargo.toml --target-dir=<path>/target`（插件目录在当前目录之下时相对当前目录，否则是绝对路径），然后是
`lunar plugin show <name>` 和 `lunar plugin run <name> <BUILD>`）。

退出码：成功为 0。名字不是插件名（`cli.argument_invalid`）、`[plugins] paths` 为空（`config.invalid`）、`plugin.exists`
或项目加载不了时为 4。lunar 自身出错为 1。

## `lunar init`

```sh
lunar init [DIR] [--source <id>]...
```

用编进 lunar 的模板（build 仓的 `templates/project/`）把新项目的文件写进 DIR：`lunar.toml`、
`trust.toml`、`toolchains.toml`，以及每个 `--source` 的 `sources/<id>.toml`，不给则为每个还没有的
源模板写一份。DIR 默认 `--project`，否则当前目录，不存在则创建。路径上已有的文件、目录或链接
都保留，绝不替换也不跟随，所以在项目里 `lunar init --source <id>` 就是加一个源。`sources/` 是符号链接时
拒绝（`config.link`），什么都不写。每个文件先在旁边写完整再链接到位，所以失败或中断不会在路径上
留下半个文件（至多旁边一个隐藏的 `.<name>.<pid>.<n>.tmp`）。不需要项目，不联网，不写 lock。

它写的 `lunar.toml` 不指名 vendor：项目写上 vendor 并信任它的 URL 才能加载。索引列出它们时用 `lunar vendor add lunar lunar-plugins`，否则手写（文件里有一份注释）。
模板里源和工具链的 URL 在各自的角色里不用信任（[trust.md](trust.md)）。

JSON 文档（`schema_version` 1）有 `root`、`written` 和 `kept`（相对 `root` 的路径，按上面的顺序）
以及 `next`（接下来的步骤，文本）。文本输出列出同样的内容。

退出码：成功为 0。`source.unknown`（`--source` 给了 lunar 没有模板的源，什么都不写）或 `config.link` 为 4。
文件写不进去为 1。

## `lunar sources diff`

```sh
lunar sources diff [<id>...] [--apply [--key <key>]...]
```

把项目的文件和正在跑的 lunar 的模板逐键对比：给定的源，或 `toolchains.toml` 和项目每个
`sources/*.toml`。表按键比，数组按其中的项比，不分顺序。它把文件当 TOML 读、不加载项目，所以这个
lunar 拒绝这些文件时也能用，并核 `lunar.lock [lunar]` 的工具钉（对比的是钉住的那个 lunar 的模板；`lunar tool install` 装好了钉住的 lunar 时由它接手命令）。
它不记以前的模板：比的是两份文档，应用了的改动在项目的 git diff 里看。

每个有差异的键一行：

| 标记 | 变化（JSON `change`） | `--apply` |
| --- | --- | --- |
| `~ key  old → new` | `changed`：模板的值或类型不同（`project`、`template`） | 取模板的值 |
| `+ key = value` | `added`：只有模板有这个键（`template`） | 加上 |
| `~ key  lacks the template's …` | `missing_items`：项目的数组缺模板的几项（`missing`、`extra`） | 追加 `missing`，保留项目的项 |
| `· key  the project has N more items (kept)` | `more_items`：项目的数组含模板的每一项，另多 `extra` | 不动 |
| `· key  only in the project (kept)` | `project_only` | 不动 |
| `· key  the project has a table here, the template another value (kept)` | `project_table`：项目在这里是表，模板是别的类型的值 | 不动：表里可能有项目自己的键 |

键按 TOML 的点分键写法写（`toolchain.clang`、`build.make_vars.LLVM`，TOML 要引号的部分加引号）；
`--key` 用同样的写法，可重复，把 `--apply` 限制在这些键上。`--key` 给的键不是 `--apply` 会改的键，
报 `sources.key_unknown`，且在写任何文件之前。`--apply` 保留注释和排版，文件保持 TOML 风格。改动会
丢掉被替换的值里的注释时拒绝（那个键手工改）。它先在内存里改写所有文件再写，只有每份改写都恰好是预期的值、
每个文件也都还是对比时的内容，才会写（否则报 `sources.changed`，重跑即可）。写时先把改写都写进项目文件旁边
的新文件，再把所有项目文件核一遍，然后把每个新文件带上原文件这时的权限、改名盖过原文件。要改写的文件
是符号链接、或所在的 `sources/` 是符号链接时拒绝（`config.link`）。核对按路径做：别的程序在最后一次
核对和改名之间改的，核不出来。中断不会把半份改写留在项目文件里，至多旁边一个隐藏的
`.<name>.<pid>.<n>.tmp`。

JSON 文档（`schema_version` 1）有 `files` 和 `applied`。每个 file 有 `file`（相对项目根）、`template`
（源 id、`toolchains.toml` 或 `null`）、`status`（`same`、`differs`、lunar 没有模板的项目源为
`no_template`、给定的源或 `toolchains.toml` 项目没有为 `missing`）和 `keys`（每个有 `key`、`change`
和上表的字段）。`files` 描述 `--apply` 之前的项目。不带 `--apply` 时 `applied` 为 `null`，否则每个
改了的文件一项，有 `file` 和改了的 `keys`。

退出码：成功为 0。`source.unknown`（既不是项目的源也不是模板的 id）、`sources.key_unknown`、`config.invalid`
（不是有效 TOML 的文件）、`config.link`、`lock.invalid`、`lock.tool_mismatch` 或 `project.not_found`
为 4。`sources.changed` 或文件改写失败为 1。

## `lunar fmt`

```sh
lunar fmt [--check] [PATH...]
```

按 build 仓 `scripts/fmt.sh` 的做法格式化 TOML 文件：先做 lunar 风格修正，再 `tombi format --offline`，再做一次 lunar 风格修正。`tombi.toml`（`[files] exclude`）和 `.lunar-style.toml` 的排除照常生效。

不给 PATH 时，取项目的 TOML 文件（已跟踪和未跟踪、未被忽略的，用 `git ls-files` 找），从项目根目录起。项目根要有 `tombi.toml`，否则报 `config.invalid`（退出码 4）。符号链接跳过。给了 PATH 就取这些文件和目录，不需要项目。tombi 只在 `PATH` 的绝对目录里找（相对的条目不找，因为 tombi 在别的目录里跑）。

它从不加载项目或它的 `lunar.lock`：不核工具钉、不核信任、也不交接。不是项目的目录树也能格式化，和钉住的不同的 lunar 也能运行它。

`--check` 不写文件，对每个会改的文件打印 `Would reformat: <绝对路径>`。不带 `--check` 时，对每个改了的文件打印 `Formatted: <路径>`。

它的 JSON 文档（`schema_version` 1）有 `check`（是否给了 `--check`）、`files`（看过的文件数）和 `changed`（会改或已改的文件的路径：不给 PATH 时是绝对路径，否则是给的或在 PATH 下找到的路径。不是 UTF-8 的名字里，无效字节被替换）。

退出码：无需格式化或已格式化为 0。`--check` 发现有文件要格式化为 3。`config.invalid`（没有 `tombi.toml`）和 `project.not_found`（没给 PATH 又不在项目里）为 4。缺 tombi，或不给 PATH 时缺 git，为 127（`tool.missing`，消息以 `missing tool: tombi` 或 `missing tool: git` 开头）。其他错误为 1。

## `lunar tool install` 和 `lunar tool list`

```sh
lunar tool install [--commit <sha>]
lunar tool list
```

`install` 编出 `lunar.lock [lunar]` 钉的 lunar，或 `--commit` 给的提交（完整 40 位十六进制；短的是 `cli.argument_invalid`），放进 `<项目>/.lunar/tool/<commit>/bin/lunar`，并记入 `$XDG_DATA_HOME/lunar/installed.toml`（`XDG_DATA_HOME` 未设或是相对路径时为 `~/.local/share/lunar/installed.toml`）。没有钉也没有 `--commit` 时报 `config.invalid`，下一步是 `lunar lock --tool`。

源仓库是钉写的那个：`lunar.lock [lunar] url`，钉里没有 `url` 时是 lunar 自己的 build 仓（交接和工具钉检查也这样读）。只有没有钉时才用 `lunar.toml [tool] url`，否则 lunar 自己的。lunar 自己以外的仓库必须在 `trust.toml` 里是 `plugins = "host"`，否则报 `trust.unconfirmed`，下一步是 `lunar trust add '<规整后的 url>' --plugins host`。提交必须在这个仓库的某个分支或 tag 上，不在任何分支或 tag 上的提交以 `tool.install_failed` 拒绝。

每次安装都从头开始，在自己的工作目录 `.lunar/tool/.install-<pid>-<ns>` 里做（权限 0700，事后删除）：新的 git 仓库、新的 Cargo home 和 target 目录。不复用以前安装的任何东西，所以每次都要下载 Rust 依赖并从头编，要几分钟。被信号打断的安装留下的工作目录，等它的进程不在了，由下一次安装删掉。项目根必须是 UTF-8 路径。`.lunar` 必须是本用户的真目录、其他人不能写（组可以写：别的命令按用户的 umask 建它）；`.lunar/tool` 必须是本用户的真目录、别人不能写，建成 0700。拉取任何东西之前，先按下文核对记录目录。cargo 在 `/` 下用 `--manifest-path` 跑 `cargo build --release --locked -p lunar-cli --bin lunar`，工具链取 `rustc --print sysroot` 的，并去掉继承来的、配置 cargo、rustc 或 rustup 的环境变量（`CARGO_*`，`CARGO_HTTP_*` 和 `CARGO_NET_*` 除外；`RUSTC*`、`RUSTFLAGS`、`RUSTDOCFLAGS`、`RUSTUP_*`），所以 `~/.cargo`、项目和这个仓库的 `.cargo/config.toml` 都不读也不写（cargo 仍读它工作目录 `/` 的 `/.cargo/config.toml`）。

二进制先写进工作目录里新建的 `<commit>/bin/lunar`（目录 0700）。持有 `installed.toml.lock` 时，这个目录整个替换 `.lunar/tool/<commit>`（原来那里的东西随工作目录一起删掉），然后写记录。记录目录是 0700，记录文件和锁文件是 0600。它们都必须属于本用户、别人不能写，目录也不能在项目里面。文件有 `schema = 1` 和 `installs = [ { binary, commit, project, sha256, url } ]`，`project` 是规范化的项目根，`url` 是规整后的 build 仓地址。二进制已不在的记录在下次安装时丢掉。没有清理命令：删除 `.lunar/tool/<commit>` 就是卸载。

拉取、核对、编译或记录的任何一步失败都是 `tool.install_failed`（退出码 1）。消息说明是哪一步，并以原因结尾（构建失败时是 cargo 输出的末尾）。它读的文件有错时，在拉取任何东西之前先报：`config.invalid`（`[lunar]` 表、`[tool]` 表或 url 不合规，或没有钉也没有 `--commit`）、`trust.invalid`（lunar 自己以外的仓库时，`trust.toml` 加载不了）和 `trust.unconfirmed`。进度行写到 stderr（`tool: ...`，然后是 cargo 的输出行）。

`install` 的 JSON 文档（`schema_version` 1）有 `url`、`commit`、`binary`、`sha256`、`pinned`（`lunar.lock` 是否钉这个提交）和 `record`（`installed.toml` 的路径）。

`list` 列出本项目每个 `.lunar/tool/<commit>/bin/lunar` 和每条记录。它的 JSON 文档（`schema_version` 1）有 `installs` 和 `record_problem`（`null`，或记录读不了的原因）。每个安装有 `commit`、`binary`、`url`（它那条记录里规整后的 build 仓地址，或 `null`）、`pinned`、`recorded`、`verified`（二进制的检查是否通过）和 `problem`（不通过的原因，或 `null`）。文本输出是表 `COMMIT PINNED RECORDED VERIFIED PROBLEM`。

两个命令都不完整加载项目，也不核工具钉，因为它们就是给和钉住的不同的 lunar 用的。它们只读 `lunar.lock` 的 `[lunar]`、`lunar.toml` 的 `[tool] url`，以及 lunar 自己以外的仓库时的 `trust.toml`。

退出码：成功为 0。`tool.install_failed` 为 1。`config.invalid`、`cli.argument_invalid`、`trust.invalid`、`trust.unconfirmed` 或 `project.not_found` 为 4。

### 交给钉住的 lunar

`lunar.lock [lunar]` 钉的是和正在跑的不同的 lunar，而 `lunar tool install` 已为本项目装好它时，核对工具钉的命令改为运行装好的二进制。它得到相同的 `argv[0]` 和参数、环境、标准流和退出码，环境里多一个 `LUNAR_DELEGATED=<commit>`。接手的 lunar 照常核对自己的提交、dirty 标志和信任。

只有下面各条都成立才运行。lock 钉的 build 仓（`[lunar] url`，没有时是 lunar 自己的）是 lunar 自己的，或此刻在 `trust.toml` 里是 `plugins = "host"`。本用户的记录写着本项目、这个提交和这个仓库（规整后）。它的二进制恰好是 `<项目>/.lunar/tool/<commit>/bin/lunar`。`.lunar` 属于本用户、其他人不能写（组可以），从 `.lunar/tool` 往下的每个目录和这个文件都属于本用户、别人不能写（都不跟随链接打开）。打开的文件的 SHA-256 等于记录。执行的是打开的那个文件本身（`/proc/self/fd/<fd>`），所以检查和启动之间没人能替换它。交接需要 `/proc`，没有时 lunar 警告并且不交接。

- 没有本项目、这个提交和这个仓库的记录：不交接。工具钉检查用 `lock.tool_mismatch` 停下命令，提示是 `lunar tool install`。
- lunar 自己以外的仓库，而 `trust.toml` 没有（或不再）以 `plugins = "host"` 列它：stderr 一行警告，不交接，工具钉检查用 `lock.tool_mismatch` 停下命令。
- 二进制和记录不符（字节变了、路径不同、是链接、别人可写）：`lock.tool_mismatch`，说明装好的 lunar 不是 `lunar tool install` 记录的那个，下一步是 `lunar tool install` 和 `lunar lock --tool`。
- 记录用不了（目录或文件别人可写、在项目里面、读不了）：stderr 一行警告，然后命令照常继续，就当什么都没装。

接手的 lunar 不在自己旁边找插件的 `bin` 入口，因为它的目录在项目里；`PATH` 照常找。

下面这些从不交接：`lunar lock --tool`、`lunar tool ...`、`lunar init`、`lunar doctor`、`lunar fmt`、`lunar schema`、`--help`、`--version`，以及任何带 `--allow-tool-mismatch` 的命令（它照旧警告）。`lunar trust add` 也不核工具钉。`lunar version next` 和 `lunar version uname` 会加载项目，和其他项目命令一样交接。

带 `LUNAR_DELEGATED` 启动的 lunar 不再交接，只在 lock 恰好钉它时运行。没有 lock、没有 `[lunar]` 或钉的是别的 lunar 时，报 `lock.tool_mismatch`，说明是另一个 lunar 交来的命令。
