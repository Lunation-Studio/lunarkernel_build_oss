# 板级分层

英文原文：[boards.md](../../en/reference/boards.md)，两者不一致时以英文版为准。

`boards/` 下的 SoC、OEM、OS 版本、设备和原厂固件分层。

一台机器的特性、配置值、插件的键（比如我们 vendor 模块黑名单插件的黑名单列表）和原厂模块占用的保留字段，分写在 `boards/` 下的各板级层里，按 KMI 分支分表，profile 只写构建和打包的事。没有 `boards/` 就是没有设备。所有表写了未知字段都会报错（`config/device.rs`）。

```
boards/
  soc/<厂商>/<平台代号>.toml          SoC <厂商>/<平台代号>，例如 boards/soc/qcom/pineapple.toml
  oem/<品牌>/oem.toml                 OEM <品牌>
  oem/<品牌>/os/<大版本>.toml          该 OEM 的系统大版本，例如 hyperos3
  device/<代号>/device.toml           机型 <代号>
  device/<代号>/stock/<固件>.toml      该机型的一个原厂固件，例如 OS3.0.305.0.WNACNXM
```

lunar 从文件路径推导 ID。机型用 `<厂商>/<平台代号>` 指 SoC，用品牌名指 OEM。每个要支持的原厂固件写一个文件，用 `os` 写它跑的系统大版本，这个文件必须在机型所属 OEM 下。每个 stock 文件的文件名，就是模块集名称 `<代号>-<固件>` 中的 `<固件>`。

| 层 | 顶层键 | `[kernel."<分支>"]` 的键 |
|---|---|---|
| soc | `name`、`arch`、插件的表 | `features`、`exclude`、`defconfig`、`cmdline`、`module_groups`、`notes` |
| oem | `name`、插件的表 | 同 soc，加 `relations` |
| oem 系统大版本 | `name` | 同 soc，加 `relations` |
| device | `name`、`soc`、`oem` | 同 soc，加 `status`（`supported` / `bringup` / `planned`）、`source`（缺省等于分支名，必须在 `sources/` 里且 KMI 分支等于表名）、`delivery`（`full` 缺省 / `boot-only`；构建不用它，profile 的检查读它，见下）、`vendor_slots`、`module_load` |
| stock | `os`（必填） | 同 soc，加 `vendor_slots`、`module_load` |

写了别的层的键报 `E-BOARD`。下面这些情况也报 `E-BOARD`：`module_groups` 写成数组（旧写法，报错里给出替换它的表）、板级文件放错位置、`soc`/`oem`/`os` 指向的文件不存在、stock 文件没写 `os`、仓里还有旧布局的文件（`socs/`、`oems/*.toml`、`devices/`，报错里给出新路径）。哪层都没有的键是解析错误。

- SoC 或 OEM 文件可以在顶层写插件认领的表，但只能写 `layers` 列出了 `soc` 或 `oem` 的键。这些键和 profile 的键一起检查，顺序是先 SoC 文件、再 OEM 文件、再 profile 的 `extends` 链（[板级文件里的键](plugins.md#板级文件里的键)）。其他层不能写插件的表，任何板级文件都不能写 `[unsafe]`。
- `features` 是以特性 ID 或别名为键的表，每项 `{ mode, config, params }`，和 profile 一样（[Profile](profiles.md)），也可以是名字数组；`exclude` 是特性 ID 或别名。`defconfig` 是大写内核符号（不带 `CONFIG_`）到值的表，和 profile 的 `[defconfig]` 同义。`cmdline` 给合并后的内核命令行加参数，和 profile 一样（[Profile](profiles.md)），只做检查和显示。构建把它新加的部分写进 `dist/<id>/cmdline.txt`，不写进镜像。`module_load = { first = ["<模块>", …], skip = { "<模块>" = "<原因>" } }` 写先加载的模块和不加载的模块及原因，只做检查和显示，加载表暂不使用。`vendor_slots` 是模块名到它占用的保留字段（`<结构体>.<字段>[<下标>]`，同特性 `[kmi] slots`）的表，要手写，并注明依据。
- `module_groups` 是以组 ID 为键的表，每项 `{ config = { CONFIG_X = "<值>" } }`；各板级层都能写，profile 不能写（`E-BOARD`）。组 ID 要么是 vendor 仓里带 `group.toml` 的目录（`drivers/...`），由 `lunar build` 编（[厂商模块组（`module_groups`）](build.md#厂商模块组module_groups)），要么是 `groups/<vendor>/<目录>`，即 `lunar.lock` 为本表 KMI 分支记下的源码仓 vendor 的组（`lunar vendor lock`）。`group.toml` 有 `[msm]` 的（`groups/demo/wifi`）由 `lunar build` 编，其余由脚本（`scripts/module-layer`）编（它们的 `group.toml` 格式见 `docs/zh-CN/spec/group.md`）。加载项目只检查 ID 的形式。合并设备时（`profile show`、`device show --resolved`、`build`、`check`），锁里没有该分支下的组会报错，并说出锁里有的分支或提示 `lunar vendor lock`。`config` 的键是 `CONFIG_` 加大写字母、数字和 `_`，值是不含控制字符的字符串，和 `.bzl` 的 config 字典一样。任一层列出，这个组就算选中（没有去掉某组的写法）。`config` 按层序逐键合并，后面层胜，并记下被覆盖的层。选中的特性把它们的 `[integrate] module_group_config` 值并进每个组（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)），选中的内建特性再把它们替代的模块（`[stock] replaces`）加进每个组不编的模块。`lunar profile show --resolved` 输出各组的位置、由谁编、合并后的配置和不编的模块（`module_groups`）；`lunar device show --resolved` 输出层的部分（`module_group_configs`，旁边的 `module_groups` 仍是 ID 列表）。只有 lunar 编的组进构建计划（`lunar build --plan` 的 `module_groups` 和 `module-groups` 步骤），脚本编的组构建既不计划也不拉取。
- profile 的 `device` 和 `stock` 要么都写，要么都不写（否则 `E-BOARD`）。profile 不能单独写 SoC、OEM、系统大版本：SoC 和 OEM 由机型选，系统大版本由 stock 文件选。profile 合并它写的 stock 层和这个 stock 的系统大版本层，模块集是 `<机型>-<stock>`。没有 profile 时（`lunar device show --resolved`、没有匹配 profile 的 `lunar device gaps`、`lunar check --all` 的 devices 段），对机型的每个 stock 文件各合并一次，每次带这个 stock 的两层和它的模块集。不带 `--resolved` 的 `lunar device show` 在机型层后面列出每个 stock 文件的系统大版本层和 stock 层（几个 stock 共用的系统大版本层只列一次）。`--resolved` 每个 stock 输出一份合并结果（JSON 里第一份在顶层并带 `stock`，其余在 `other_stocks`；顶层的 `module_sets` 仍是全部 stock 的模块集）。每次合并都有的项或警告只报一次，只有部分合并有的，写明是哪些 stock：gaps 在 reason 末尾加 `(stock <id>)`，`check --all` 的 subject 写成 `<机型>/<分支>/<stock>`，`device show --resolved` 在警告后面带上 stock。一次合并出错不影响其他合并：`device show --resolved` 照常输出成功的合并，再带着错误失败退出，`check --all` 逐个 stock 报错。（会出错的 stock 文件加载时就会被拦下，这里管的是加载看不到的错误。）
- 合并 `(机型, 分支)`：先把每层 `features` 和 `exclude` 里的名字经 vendor 索引解析成特性 ID（别名展开成它代表的 ID，原地展开，一个别名可以是多个 ID，各打一条别名警告）。然后合并列表先放所有写成表的层的特性，按 ID 排，再接写成数组的层（现在只剩 profile）的特性，按层序和书写顺序，后面重复的 ID 去掉（一层写 ID、另一层写它的别名也算重复），同一层里重复（包括 ID 和它的别名）报错。最后去掉各层 `exclude`（profile 的 `exclude` 也在内）的并集，`exclude` 写别名会去掉它代表的 ID，解析后哪层都没有的 `exclude` 才报警告。特性的来源层是最早列出它的层。后面层写的 `mode` 胜，没写 `mode` 的表项沿用前面层的模式（都没写就是内建）：profile 的 `{ name = "x", mode = "module" }` 或 `"x" = { mode = "module" }` 能把设备层的内建改成模块，和 `[defconfig]` 覆盖 `defconfig` 一样。`config`、`params` 的值按层序逐键合并，后面层胜，`cmdline` 同样合并。`module_load` 的 `first` 按层序合并（每个模块一次），`skip` 按模块合并，stock 层的原因胜。`defconfig` 按 SoC → OEM → OEM 系统大版本 → 机型 → stock → profile（profile 的 `[defconfig]`，或已弃用的 `config`，含行内的 `CONFIG_` 行和片段文件）逐个符号覆盖。`vendor_slots` 先机型、后 stock，同名模块 stock 覆盖。每一项都记下来自哪一层哪个文件。
- 构建、`lunar profile show`、`lunar device gaps` 合并前都先读 vendor 索引（写了 `device` 的 profile，构建一开始就读索引，之后的特性解析复用它）。加载项目时的校验和 `lunar device show` 不读 vendor 仓，名字按原样比较（ID 和别名算两个特性）。
- profile 写了 `device` 时，构建用合并后的 profile：特性换成合并结果（已经是 ID），soc、oem 文件写的插件键经检查后与 profile 的合并（[插件](plugins.md)），设备层里 profile 没设的符号以行内 `CONFIG_` 行追加在 profile 自己的 `config` 后面（profile 片段文件的编号不变）。合并后的特性列表再按 `requires`、目标已启用的 `optional` 和 `after` 做稳定排序（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)）。排序结果决定 `lunar/Kconfig` 的 `source` 顺序、内建特性的链接顺序、补丁顺序和模块构建顺序。在接入设备描述前后分别运行 `lunar profile show <p> --resolved --json`，对比结果。
- 现有数据：`aurora`（SoC `qcom/pineapple`，android14-6.1 和 android17-6.18，原厂固件 `OS3.0.305.0.WNACNXM`，跑 `hyperos3`）、`popsicle`（SoC `qcom/canoe`，android16-6.12，原厂固件 `OS4.0.0.44.XPBCNXM`，跑 `hyperos4`）。各层把特性写成表，所以合并结果里的特性和模式与 `gki-android14-6.1-xiaomi`、`gki-android17-6.18-aurora-walt` 和原来平铺的 `gki-android16-6.12-xiaomi` 相同，只是按 ID 排，不按 profile 的顺序。popsicle 日用 profile `gki-android16-6.12-xiaomi` 现在从 popsicle 各层构建（`device = "popsicle"`），候选 profile extends 它。aurora 的 android17-6.18 分支（`delivery = "boot-only"`、`status = "bringup"`）在 features 表里写了 `gki-android17-6.18-aurora-walt` 的选项值，它的 stock 文件在 `cmdline` 里写了 `android_arch_task_struct_size=1024`，由 profile `aurora-android17-6.18` 构建。合并和检查看得到这个值，这个 profile 的构建把它写进 `dist/<id>/cmdline.txt`，但不写进 boot 镜像。这一行不放进 boot 镜像头的命令行，内核就照样用原厂命令行启动，而原厂命令行里没有它（检查记一条 `N-UNCHECKED`）。最终配置值和 `gki-android17-6.18-aurora-walt` 相同，只差本机的 `CONFIG_INITRAMFS_*` 行和内核黑名单：和 `gki-android17-6.18-aurora-walt` 不同，它还屏蔽 SoC 的 `qcom-debug` 列表里的模块，因为 SoC 层的 `[modules] block_lists`（我们 vendor 的模块黑名单插件的键）对所有分支生效。SoC 文件按平台代号命名，不用芯片型号（`canoe` 是模块集里 `gcc-canoe.ko` 等驱动的平台代号，`pineapple` 同理）。小米 6.12 的 fs、mm、blk 本该写在 OEM 层，现在仍在机型层，要另做一次改动挪过去。两个系统大版本文件目前只有 `name`。

`lunar check --all`（devices 段对每个 stock 文件、profiles 段对写了 `device` 的 profile）和 `lunar profile show --resolved` 会按选中特性的 `[boot]`、`[params]`、`[stock] uses`（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)）检查一次合并的启动环境。合并后的内核命令行依次是：原厂快照的命令行（`modules/<集>/meta.toml [boot]` 里 vendor_boot 和 boot 镜像头的），它 bootconfig 里的 `kernel.*` 行，SoC 到 profile 各层的 `cmdline`，然后是每个选中特性的 `params`，写成 `<对象名>.<参数>=<值>`（源码用 `core_param` 声明的参数照内核的读法不带 `<对象名>.` 前缀；bool 写 `1` 或 `0`，数组用逗号连接，含空白的值加引号）。同一个键后来的值替换前面的，位置留在第一次出现处，同一层的键按字母顺序。`profile show --resolved` 输出它（`cmdline`），`device show --resolved` 只输出各层那部分（`layer_cmdline`），因为它不读快照也不读 vendor 源码。检查项：`[boot] cmdline` 对合并后的命令行（`E-BOOT-CMDLINE`）；`dt_compatible` 对 bootloader 可能选中的每一棵设备树，即每棵 vendor_boot 树配每个 dtbo overlay，因为快照没记下实际启动哪一棵（`E-BOOT-DT`）；`stock_branches` 对快照的 `kmi`，`stock_os` 对 stock 文件的 `<oem>/<os>`（`E-BOOT-STOCK`）；`[stock] uses` 对模块集（`E-STOCK-PROVIDER`）；`params` 的值对 `[params]`（`E-PARAM`）；对 `hw/` 下的驱动，查打开它的是哪一层（`E-HW-LAYER`）；`delivery = "boot-only"` 时（只查 profile：`profile show --resolved`、`build --plan` 和 `check --all` 的 profiles 段）查选中特性替换的模块（`E-BOOT-BLOCKLIST`）。boot-only 只换 boot 镜像，vendor_boot 和 vendor_dlkm 里的原厂模块留在手机上，内核黑名单不列就会载入。选中特性替换的每个名字（`-` 与 `_` 视为相同）在以下情况通过：它在插件所报的本次构建预期不加载的模块里（用我们 vendor 的模块黑名单插件时，内建特性的名字总在）；特性以模块形态自己编同名模块，没法按名字挡住它（会挡住自己的模块）；原厂 vendor_boot 和 vendor_dlkm 没有它。否则报错误，提示把名字加进插件所报的不加载的模块（用我们 vendor 的插件时：`[modules] block` 或黑名单列表）。同名模块：内核同一个名字只载一份（第二次载入返回 `-EEXIST`）；原厂内核与构建不在同一 KMI 分支时，原厂模块过不了版本和 CRC 检查、载不进，不报。在同一分支时原厂那份可能先载入，只有真机看得出（记一条 `N-UNCHECKED` 提示）。快照或 vendor 源码回答不了的记 `N-UNCHECKED` 提示，这一段照样通过。没写 `device` 的 profile 也合并并检查它自己的 `cmdline` 和 `params`，不查 `[boot]`，也不查 `hw/` 驱动由哪一层打开（`E-HW-LAYER`）：它只有这一层，没有机型层或 SoC 层可挪。只有一条 `[boot]` 要求照查：要求 `android_arch_task_struct_size` 的特性用 `task_struct` 后面的任务厂商区，GKI 只在 bootloader 传了这个参数时才分配它，而没写机型的 profile 没有 bootloader 命令行（QEMU 启动不带这个参数）。profile 既没以内建形态选提供 `task_vendor_area` 的特性（我们的 vendor 里是 `sched/task_vendor_area`，不靠这个参数就留出整块区），`cmdline` 里也没给满足要求的值时，这个特性记一条 `E-BOOT-TASK-AREA` 错误。构建不把层的 `cmdline` 或特性的 `params` 写进镜像（lunar 打的是 AnyKernel3 包，保留手机 boot 镜像头的命令行，不生成 boot 镜像；AnyKernel3 脚本暂不改命令行）。构建改为把它们新加的部分写进 `dist/<id>/cmdline.txt`，一行，按合并顺序，内容是合并后命令行里原厂快照没有、或值不同的每个参数（`build.json` 以 `cmdline` 记下这一行；什么都没加时既没有这个文件也没有这个字段）。打 boot 镜像的人把这一行放进镜像头的命令行。`delivery = "boot-only"` 时，这一行里某个参数的键原厂镜像已给了别的值（在快照命令行里、bootconfig 的 `kernel.*` 行里，或两处都有），记一条 `N-UNCHECKED` 提示：原厂 vendor_boot 留在设备上，内核用哪个值取决于 bootloader 怎么拼各个头和这个参数本身，要在真机上核。这一行装不下的值，即含 `' " \ $ ; | &`、反引号或非可打印 ASCII 字符的值，在检查里报 `E-BOOT-CMDLINE` 错误，构建则在开编前失败，因为值里没法安全地带上这些字符：内核命令行解析器没有办法转义值里的双引号，而这一行自己就照内核的读法给含空白的值加双引号。所以只有这类值满足的 `[boot] cmdline` 要求记 `N-UNCHECKED` 提示，不算通过：提示说明这一行在 `cmdline.txt` 里，须放进 boot 镜像头。

OEM 和 OEM 系统大版本的分支表可以为规范特性 ID 添加关系。下面用小米特性 ID 举例，说明怎么声明平台依赖。

```toml
[kernel]
"android16-6.12" = {
  relations = {
    "sched/walt" = {
      requires = [
  "oems/xiaomi/sched/plat_base",
  "oems/xiaomi/sched/perf_actuator",
  "oems/xiaomi/sched/group_boost",
  "oems/xiaomi/sched/prio_boost",
],
    },
  },
}
```

只接受 `requires` 和 `conflicts`。两层的关系可以叠加，每层的关系只在这一层参与规划且源特性已启用时生效。`requires` 沿用清单对目标启用状态、模式、传递闭包、排序、环和原厂模块替代件的规则，不增加 Kconfig 依赖，特性的 Kconfig 仍与设备无关。无效 ID 或指向自身的 ID 都是配置错误。源或目标 ID 未知时，规划报 `E-REL`，即使源特性未选中也一样。诊断和两个显示解析结果的 `show` 命令都保留关系所在层的文件。`lunar device show` 不读 vendor 索引，只显示约束，不检查 ID 是否存在于仓库。

在这个例子里，小米 android16-6.12 层要求 WALT 依赖四个平台提供方。小米原厂模块要求 WALT 绑定这套平台实现，其中包括通过 `os_cpu_qi` 形成的显示和 GPU 依赖。内建 WALT 只绑定我们自己的内建提供方。因此，popsicle 只选内建 WALT 时，规划阶段会拒绝。通用内建 WALT 不依赖这套平台实现也有效，模块形态的 WALT 仍可使用原厂模块替代件。

`lunar device gaps <机型> <分支>` 的检查项（代号是稳定标识，只加不改。状态有 `ok`、`gap`、`unchecked`，缺数据就是 `unchecked`。只算警告、提示的项状态记 `ok`，说明以 `warning:` / `note:` 开头）：

| 代号 | 内容 | 需要 |
|---|---|---|
| G-PROFILE | 合并了哪个 profile 作为 profile 层（见下）；没合并时说明以 `note:` 开头写原因。状态总是 `ok` | 项目 |
| G-SOURCE | `sources/<id>.toml` 存在，`lunar.lock` 锁了这个源 | 项目 |
| G-FEATURE | 合并结果（和构建用的同一份按 ID 合并的列表）里的特性在 vendor 索引里，`branches` 覆盖目标分支；写了插件的特性（manifest.toml 的 `plugin`）是缺口，有无 profile 都一样，后面的层用 `exclude` 把它从合并结果里去掉时也是（`E-PLUGIN-DIRECT`：只有那个插件能选它）；合并的警告（别名、没匹配的 `exclude`）以 `subject = "merge"`、状态 `ok`、说明以 `warning:` 开头列出 | vendor 仓 |
| G-PATCH | 特性在别的分支有补丁、这个分支没有 | vendor 仓 |
| G-APPLY | `--apply-check` 时，选中特性在这个分支的补丁按特性顺序连成一串 `git apply --check`；本地树是 `--kernel-dir`，或 `LUNAR_HOME/cache/git/` 里锁定的 commit（读进临时索引后 `--cached` 检查，不检出） | 本地源树 |
| G-SYMBOL | 特性 `depends`/`select`/`[preset]` 等引用的大写符号（清单检查器收集的引用）在目标源的 `Kconfig*` 里 | 本地源树 |
| G-HOOK | 共享的 C/Rust 注册扫描器（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)）找到的钩子必须在目标源码的 include/trace/hooks/ 中有声明。选中特性的补丁和安装的钩子头文件添加的声明也算 | 本地源树 |
| G-MODSET | 机型这个分支有模块集；模块集 `meta.toml` 的 `kmi` 的分支部分等于源的 KMI 分支 | 解开的模块集 |
| G-REPLACE | `[stock] replaces` 的模块在模块集里 | 解开的模块集 |
| G-KMI-SLOT | 选中特性之间没有 `[kmi]` 槽冲突 | vendor 仓 |
| G-RVH-LIMIT | 每个 rvh：选中特性的注册次数（源码扫描）+ 会加载的模块数（每个模块按 1 次算，符号表里有未定义的 `__tracepoint_android_rvh_<x>` 就算，没有反汇编）不超过 2 | 解开的模块集 |
| G-RVH-DUP | 警告：同一个特性对同一个 rvh 注册两次以上 | vendor 仓 |
| G-RVH-DATA | 要反汇编模块对 `android_rvh_probe_register` 的调用，没做，永远 `unchecked` | — |
| G-SLOT | 选中特性的 `[kmi] slots` 和会加载的模块的 `vendor_slots` 撞了 | 解开的模块集 |
| G-HOOK-UNUSED | 提示：会加载的模块用了、目标源却没声明的钩子 | 模块集和本地源树 |

「会加载的模块」要同时满足：在本分区 `modules.load` 里，不在本分区 `modules.blocklist` 里（system_dlkm 的模块也不在 `system_dlkm.modules.blocklist` 里），不被内建特性的 `[stock] replaces` 替换，不在插件构建钩子预期不加载的模块里（`lunar device gaps` 像构建一样对合并结果跑 plan 和 configure 钩子；用我们 vendor 的插件时，就是合并后 `[modules] block_lists` 的列表和 profile 的 `[modules] block`），同名模块只算先出现的那个。钩子跑不了（没有 bubblewrap、钩子出错）时，由钩子决定的项（`G-RVH-LIMIT`、`G-SLOT`、`G-HOOK-UNUSED`）为 `unchecked`，说明里写明原因。模块集从 `LUNAR_HOME/modules/<名>` 读，没解开就是 `unchecked`。读 vendor 仓本身出错（git、I/O）是工具错误，退出码 1，不算缺口。

profile 层：`profiles/` 里写了 `device = "<机型>"` 且 `source` 等于这个分支的源的 profile 只有一个时，`lunar device gaps` 自动把它作为 profile 层合并，它的 `stock` 选中的系统大版本层和 stock 层也一起合并；`--profile <名>` 指定一个（它没写这个机型，或源对不上，就报错）。一个都没有或有几个时，板级各层按机型的每个 stock 文件各合并一次，`G-PROFILE` 写明原因。合并了 profile 时，它的键也交给钩子，所以它也决定哪些模块会加载、钩子选上哪些特性。

已知局限：G-HOOK 和我们特性的 rvh 用法是源码扫描，识别直接写出的 C 调用、Rust 钩子声明和 LUNAR_RUST_[R]VH[_AS]，其他宏拼出的注册可能不全。G-RVH-DUP 只查我们的特性，原厂模块要反汇编才知道注册了几次。G-RVH-LIMIT 把每个会加载的模块按它符号表算 1 次注册。[ogki 源码](sources.md#ogki-源码) 要求的构建时记进 `build.json` 的 `hooks` 还没做。状态集合是固定的（`ok` / `gap` / `unchecked`），所以警告和提示记 `ok`，说明以 `warning:` / `note:` 开头。
