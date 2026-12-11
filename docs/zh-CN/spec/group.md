# 源码仓的模块组（`group.toml`）

状态：已开始；1.0 之前。英文原文：[group.md](../../en/spec/group.md)，两者不一致时以英文版为准。

*模块组*是设备在特性之外编的一组 vendor 模块：SoC 模块，或指纹传感器这类驱动。板级各层在
`[kernel."<branch>"] module_groups` 里按 ID 选组（[板级分层](../reference/boards.md)）。
组 ID 指两种组之一：

- vendor 仓里放了 `group.toml` 的目录，由 `lunar build` 编（[厂商模块组（`module_groups`）](../reference/build.md#厂商模块组module_groups)）；
- `groups/<vendor>/<目录>`，例如 `groups/acme/chip-alpha`：源码仓 vendor（`lunar.toml` 里带 `ref`
  的 `vendor`）里放了 `group.toml` 的目录，取 `lunar.lock` 为设备 KMI 分支记下的提交。`group.toml`
  有 `[msm]` 的组用 vendor 仓组的格式，由 `lunar build` 编；其余的用本页的格式，由维护者的模块层脚本编
  （`scripts/module-layer`，不在本仓库的公开副本里）。

本页讲源码仓里脚本格式的组。两种格式的清单都叫 `group.toml`，格式却不同；[最后一节](#与-lunar-编的组对照)做对照。

## 组 ID

源码仓的组 ID 是 `groups/<vendor>/<目录>`：`groups/<vendor>` 是该 vendor 的 `vendor.toml` 里的
`namespace`，`<目录>` 是组在该仓里的目录（`chip-alpha`、`rf/tap`、`touch-auth/pad`）。每一段
由字母、数字、`.`、`_`、`+` 和 `-` 组成。前缀 `groups/` 把这类 ID 和 vendor 仓的目录分开。

## `lunar.toml` 和 `lunar.lock`

源码仓是 `lunar.toml` 里按 KMI 分支锁定的 vendor（[vendor.md](vendor.md#源码仓库-vendor)）：

```toml
vendor = [
  {
    id = "oplus",
    local = "../src-oplus",
    ref = "refs/heads/lunar/{branch}",
    url = "https://git.example.com/src-oplus",
  },
]
```

`lunar vendor lock` 为每个 KMI 分支读该 vendor 提交里的每个 `<目录>/group.toml`，记进 `lunar.lock`
的 `group` 表，连同 vendor、目录、提交和由谁编：

```toml
group = [
  {
    branch = "android17-6.18",
    builder = "scripts",
    commit = "…",
    from = "vendor:oplus",
    id = "groups/acme/chip-alpha",
    path = "chip-alpha",
  },
]
```

加载项目时只检查板级层 `groups/` 下的 ID 是否是这个形式。在合并设备的地方（`lunar profile show`、
`lunar device show --resolved`、`lunar build`、`lunar check`），锁里没有设备 KMI 分支下这个组，报错：
锁里有别的分支的，报「group X of vendor V is locked for A, not B」；否则报「no vendor locked for B has
module group X; run `lunar vendor lock`」；`lunar.lock` 不存在或加载失败时报出原因。所以板级层选的组
锁里还没有时，`lunar vendor lock` 照样能跑。`lunar build` 不 fetch 脚本编的组；脚本自己取锁里记的
提交（`scripts/module-layer/fetch.sh`）。

## `group.toml`

文件放在源码仓里组目录的根上，没有 `[msm]`，用 TOML 1.1，遵守 `STYLE.md` 的格式规则。下面节选自 SoC 树的文件（真实的 `amend` 项写的是完整的 deps）：

```toml
amend = [
  {
    name = "drivers/soc/qcom/dcvs/bwmon",
    deps = [
      "sched/walt/sched-walt",
      "drivers/soc/qcom/socinfo",
    ],
  },
]
base_config = ["configs/canoe_perf.bzl"]
branches = ["android17-6.18"]
description = "Qualcomm SoC vendor modules from the OnePlus chip-alpha tree"
id = "groups/acme/chip-alpha"
member = [
  {
    name = "drivers/char/xlogchar",
    config = "CONFIG_XLOGCHAR",
    out = "xlogchar.ko",
    srcs = [
      "drivers/char/xlogchar.c",
    ],
  },
]
```

| 键 | 必填 | 含义 |
| --- | --- | --- |
| `id` | 是 | 组 ID：vendor 的 namespace 加组目录。脚本按这个 ID 找组解析后的 config：profile 没选这个组就报错。 |
| `description` | 是 | 一句话说明组编什么。 |
| `branches` | 否 | 组适用的 KMI 分支；写了就要列出该提交的 KMI 分支。 |
| `base_config` | SoC 树 | `.bzl` config 字典，相对组目录，按顺序应用，之后才叠板级层给组的 `config` 值。SoC 配置片段至少要一个。 |
| `member` | 否 | 上游 `modules.bzl` 没有的注册（见下）。 |
| `amend` | 否 | 替换 `deps` 的上游注册（见下）。 |

其他键报错（`lunar vendor lock` 拒收这个提交，并说出两种格式）。`base_config`、`member` 和 `amend` 只对 SoC 树生效，由 `soc_kbuild.py` 读；techpack 组只用到
`id`（`tp_build.py` 不看其他键）。只取 config 值的组目录（例如 techpack 驱动）写 `id`、`description` 和 `branches`。

### `member`

每一项加一条模块注册，字段与 `modules.bzl` 里 `registry.register` 的相同：

| 字段 | 含义 |
| --- | --- |
| `name` | 注册名，模块在树里的路径，不带 `.ko`（`drivers/char/xlogchar`）。必填。 |
| `out` | 模块文件：只写文件名，匹配 `[\w-]+\.ko`，不带目录（写 `xlogchar.ko`，不写 `drivers/char/xlogchar.ko`）。必填。 |
| `config` | 打开这个模块的 `CONFIG_` 符号，或 `y`、`m`、`n`。 |
| `srcs` | 源文件和头文件。 |
| `conditional_srcs` | `{ CONFIG_X = { true = [...], false = [...] } }`：符号设了或没设时加的源文件。 |
| `deps` | 依赖的注册，有序；顺序决定生成的 Kbuild 里 `-I` 参数的顺序。 |
| `includes` | 额外的头文件目录。 |
| `local_defines` | 额外的预处理宏。 |
| `copts` | 额外的编译选项。 |

列表字段都是字符串列表，默认为空。未知字段报错。`name` 已被某个 `modules.bzl` 或前面的 member 注册过，
报错。

### `amend`

每一项恰好有 `name` 和 `deps` 两个键。`name` 必须是上游 `modules.bzl` 的注册（不能是 `member`），
`deps` 整体替换那条注册的 `deps`，保持书写顺序：这个列表是完整的新列表，不是追加。写了不存在的注册，
或同一条注册写两次，报错。所以要从上游那条注册的完整 `deps` 抄起再改：漏写的依赖就没了。

用 `amend`，不改 `modules.bzl`，上游文件就能保持原样。

## 由谁编

`scripts/module-layer/soc_build.sh` 跑 `lunar --json profile show <profile> --resolved`，读 `built_by` 为
`scripts` 的 `module_groups` 项（[commands.md](commands.md)）；其 `location` 写明 vendor、
分支、目录和提交。每个组取合并后的 `config`
值和 `exclude_modules`（各层的 `module_load.skip`，以及选中的内建特性替换的模块）。`soc_kbuild.py` 读
SoC 组的 `group.toml`：配置片段是 `base_config` 文件再叠 `config` 值，模块注册表是上游 `modules.bzl`
的注册加 `member` 和 `amend`。`tp_build.py` 把每个 techpack 组单元所属组的 `config` 值交给它。

`lunar build` 编的组另有消费者：lunar 用构建的密钥给它的成员签名，该 vendor 的 embed 插件检查它们并把它们内嵌进内核（[模块替换（android14-6.1）](../reference/build.md#模块替换android14-61)）。本页的格式不改变这一点，脚本编的组从不内嵌。

## 与 lunar 编的组对照

有 `[msm]` 的组，例如 `groups/demo/wifi`，
由 lunar 从自己仓里的目录和几个 external 编出来；脚本格式的组由脚本从组目录编。

| | lunar 编的组（`[msm]`） | 脚本编的组 |
| --- | --- | --- |
| 位置 | vendor 仓或源码仓 vendor 的目录 | 源码仓 vendor 的目录 |
| ID | 目录（`drivers/...`）或 `groups/<vendor>/<目录>`；文件里的 `id` 是组在内核表里的名字（`wifi`） | `groups/<vendor>/<目录>`，与文件里的 `id` 相同 |
| 谁编 | `lunar build` | 脚本（`scripts/module-layer`） |
| 源码 | `externals`、`[sources]`、`[trees]`（自己仓里的目录）、`[msm]`（成员编译所依的树） | 组目录本身 |
| 内核 config | `[msm]` 的 `defconfig` 和 `fragments` | `base_config`，再叠板级层的 `config` 值 |
| 替换的原厂模块 | `replaces`（与成员名相同） | 不写：SoC 脚本编注册表里有的原厂 `modules.load` 模块 |
| 原厂 CRC | `stock_providers`、`[crc]` | 无 |
| 改上游构建文件 | 无 | `amend` |

`member` 的字段也不同：

| lunar 编的组的 `member` | 脚本编的组的 `member` |
| --- | --- |
| `name`：模块名（`net0`） | `name`：注册名，是路径（`drivers/char/xlogchar`）；模块文件写在 `out` |
| `tree`、`kdir`：源码树和目录 | 无：路径相对组目录 |
| `sources` | `srcs` |
| `cond`：`{ config, on, off }` 项 | `conditional_srcs`：`{ CONFIG_X = { true, false } }` |
| `include_dirs`、`extra_includes` | `includes` |
| `deps` | `deps`（有序；`amend` 可替换上游的） |
| `bzl`、`chipset`、`greps`（cld 成员） | 无 |
| 无 | `config`、`local_defines`、`copts` |
