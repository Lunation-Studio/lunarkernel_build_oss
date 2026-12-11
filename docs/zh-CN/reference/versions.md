# 版本

英文原文：[versions.md](../../en/reference/versions.md)，两者不一致时以英文版为准。

产品版本、内核版本串（`uname -r`）、文件名和 tag。

## 产品版本

每条发布线各自计数，用日历版本号（CalVer）：

- 正式版 `YYYY.MM.N`：月份补零，N 每月从 1 开始，按发布月份算。例：`2026.10.1`。
- 测试版 `YYYY.MM.N-beta.M`。顺序：`2026.10.1-beta.1 < 2026.10.1-beta.2 < 2026.10.1 < 2026.10.2`。
- 内部每日构建 `nightly.YYYYMMDD`，永不公开。
- `lunar version next <gki|ogki> [--channel stable|beta|nightly]` 根据 `releases/<线>/` 里的发布记录算出下一个版本号，不用手工改文件。两条线互不影响。

## 内核版本串（uname -r）

**发布频道**：一次构建属于 `lunar.toml` `[release] channels` 里的一个频道：`lunar build <profile> --channel <名>`，不写时是 `nightly`，同一个 profile 能出任何频道。频道的 `uname` 模板给出 `uname -r` 里 KMI 前缀之后的部分，KMI 前缀由工具固定：`<内核版本>-<androidNN>-<KMI 代>-<模板>[-<后缀>...]`，例如 `6.18.21-android17-5-lunar-nightly-26w47a-g1a2b3c4d`。

- 占位符：`{name}`（profile 的 `[release] name`，没写取 `lunar.toml` 的，ogki 构建后接 `-ogki`）、`{yy}` 和 `{ww}`（ISO 8601 周年和周号，各两位：2027-01-01 是 `26w53`）、`{x}`（本 ISO 周这个频道第几次构建：`a` 到 `z`，之后 `aa`、`ab`…）、`{yymmdd}`（UTC 日期）、`{n}`（当天这个频道第几次构建，从 1 起）、`{commit}`（项目仓库 HEAD 的前 8 位十六进制，即 `lunar.toml` 所在的 git 工作树；lunar 自己的提交另记在 `build.json` 的 `tool`）。未知占位符是配置错误。
- `{x}` 取自 `LUNAR_HOME/counters/<频道>/<年>-w<周>` 里的计数。构建取下一个值，Image 编出来之后才记下，所以失败的构建、`--until configure` 和 `--plan` 都不占号；计数只增不减。
- `{n}` 是这条发布线 `public_repo`（`https://github.com/<public_repo>`，用 `git ls-remote --tags` 读）的发布 tag 在渲染后模板同一位置上的最大数字加 1。发布 tag 命名为 `<uname -r 里 KMI 前缀之后的部分>/<源码 id>`，例如 `lunar-nova-261122.1-g1a2b3c4d/android17-6.18`，所以 tag 必须以模板在 `{n}` 之前渲染出的文本开头，数字后面要接模板的下一段文本。所有源码的 tag 都算，`{n}` 数的是这个频道当天的构建。读不到 tag 时构建报 `release.tags_unreachable` 失败，不退回 1。`--day-number <N>`（从 1 起，不能和 `--version` 同用）直接给出 `{n}`，这时不读 tag；模板里没有 `{n}` 的频道拒绝它（`release.day_number_unused`）。
- 没写 `[release] channels` 时，工具内置 `stable`、`beta`（`{name}-<频道>-{yymmdd}.{n}-g{commit}`，`external = true`）和 `nightly`（`{name}-nightly-{yy}w{ww}{x}-g{commit}`，内部）。
- 外发的构建拒绝私有特性（`release.private_features`，列出这些特性）：`manifest.toml` 写了 `visibility = "private"` 的，以及没写 `visibility` 而所在 vendor（或成员 vendor）为 `visibility = "private"` 的（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)）。`--plan` 也一样，范围是：`external = true`（默认 `false`）的频道，以及正式版、测试版（`--version 2026.10.1`；`nightly.YYYYMMDD` 仍算内部）。构建先在取任何东西、渲染 uname 之前查 profile 和设备层写到的特性，暂存后再对规划出的特性查一次。
- 渲染后的模板只能含字母、数字、`.`、`_`、`+`、`-`（`release.uname_invalid`），并受下面的 64 字符上限约束。模板以字母、数字或占位符开头，`{n}` 后面要么是文本要么是结尾；`channels` 表里必须有 `nightly`。
- 频道构建的版本就是渲染后的模板：`LUNAR_PRODUCT_VERSION`（即 `/sys/kernel/lunar/version`）和 `build.json` 的 `version`。构建标识和包名仍用产品版本（`nightly.YYYYMMDD`），`build.json` 记为 `package_version`。
- 整个模板进 make 的 `LOCALVERSION`；`CONFIG_LOCALVERSION` 只放 `-<androidNN>-<KMI 代>`。
- `--version <v>` 保留下面的产品版本格式，没有频道，不能和 `--channel` 一起用。`uname = { stock = "..." }` 的 profile 在任何频道都保留原厂串。渲染后的模板仍是它的版本，所以这样的构建照样从计数里取 `{x}`，模板里有 `{n}` 时（`lunar.toml` 的外发频道）照样联网读发布 tag，除非用 `--day-number` 给出 `{n}`。
- 插件上下文的 `build.version` 也用渲染后的版本。频道构建和 `--version` 构建用不同的 `CONFIG_LOCALVERSION` 前缀，切换时会影响 ccache 命中率。
- 已知边界：设备层的 vendor 模块组的模块（lunar 把它们内嵌进 Image）不在门禁范围内；目前它们都不是私有的。profile 不能覆盖频道模板，只能覆盖 `{name}`：profile 的 `[release]` 表只有 `name`，规则同 `lunar.toml` 的 `[release] name`，对这个 profile 代替它（board 各层没有这张表）。它不能和换掉整串的 `uname = { stock = ... }` 同时写。`--version` 构建用同一个名字。

**产品版本**（`--version <v>`）用下面的格式。

每个 profile 用 `uname` 自选：

- `uname = "lunar"`（默认；这是格式名）：`<内核版本>-<androidNN>-<KMI 代>-<name>[-ogki]-<产品版本>[-<后缀>...]`，`<name>` 是生效的 `[release] name`（下面的例子是 `lunar`）。
  - 例：`6.1.118-android14-11-lunar-2026.10.1`；ogki：`6.1.141-android14-11-lunar-ogki-2026.10.1`；
  - 每日构建：`6.1.118-android14-11-lunar-nightly.20261023-g1a2b3c4d`，末尾的短哈希由调用方给出（`--build-sha`），用来区分同一天的多次构建。每日构建不公开，所以这里可以用内部哈希。
- `uname = { stock = "..." }`：内核版本后面接原厂串，照抄原厂格式。原厂串没有位置放 unsafe 键的后缀，所以用这种格式的 profile 不能打开 unsafe 键，lunar 会拒绝，这样的 profile 要用 `uname = "lunar"`。例如 `{ stock = "android15-8-g29d86c5fc9dd-abogki428889875-4k" }` 得到 `6.6.89-android15-8-g29d86c5fc9dd-abogki428889875-4k`。用于担心有系统组件校验 uname 的机型；这时我们的版本号体现在包名、安装输出和 Release 说明里。
- 两种都检查总长不超过 64 个字符（`uname -r` 的上限），超过就是配置错误。
- 用 `--version` 时，公开发布（测试版、正式版）的版本串不带任何提交哈希；二进制和源码的对应关系靠 tag（[文件名和 tag](#文件名和-tag)）和发布记录。发布频道的模板带 `-g{commit}`。

实现（对照 6.1 的 `scripts/setlocalversion` 核对过；其他分支未验证）：
- 后缀分两段：不随构建变的前半（频道构建为 `-<androidNN>-<代>`，`--version` 为 `-<androidNN>-<代>-<name>[-ogki]`，stock 格式是整串）写进配置片段 `CONFIG_LOCALVERSION="<前半>"`，同时 `CONFIG_LOCALVERSION_AUTO=n`，和其他选项一样在 `.config` 里断言。每次构建都变的后半（频道构建为 `-<渲染后的模板>`，`--version` 为 `-<版本>` 或 `-nightly.<日期>-g<提交>`，每个打开的 unsafe 键按键名顺序加 `-<后缀>`）作为 make 的 `LOCALVERSION=<后半>` 传给主树的每次 make（stock 格式为空值 `LOCALVERSION=`），记进 `build.json` 的 `make_vars`。内核把两段按顺序拼起来，`uname -r` 和以前一样；构建结束时照旧核对 `kernel.release`。
- 后缀分成两段：`.config` 会变成 `autoconf.h`，每个目标文件的预处理输入都带着它，后缀里一有提交号和日期，换一个提交 ccache 就几乎全不命中；make 的 `LOCALVERSION` 只进 `include/config/kernel.release` 和 `utsrelease.h`，只有少数文件和各模块的 `.mod.c` 跟着重编。树外模块（`make M=`）不重新生成 `kernel.release`，不受影响。
- 原因：
  - 关掉 `LOCALVERSION_AUTO` 后，`setlocalversion` 不再输出 `-android14-11`（这部分由脚本的 `scm_version` 输出，只在 `LOCALVERSION_AUTO=y` 时调用），所以由我们自己写进后缀；
  - 工作树是 git 仓库，`LOCALVERSION` 没设置时脚本会在末尾加一个 `+`，设了（含空值）就不加；
  - 环境里有 `BUILD_NUMBER` 时末尾会多出 `-abNNN`，所以执行器不设它（[隔离的构建环境](build.md#隔离的构建环境)）。
- 不改 `setlocalversion` 脚本：6.6、6.12 的脚本结构和 6.1 不同，靠改脚本在那两个版本上不起作用。
- 前半随 `.config` 公开，后半写在源码快照的复现说明和 `build.json` 里，别人用纯 make（带同样的 `LOCALVERSION=<后半>`）也能得到同样的版本串。
- 改版本串不影响厂商模块加载：开了 MODVERSIONS 时，vermagic 只比较版本串之后的部分（见 6.1 `kernel/module/version.c` 的 `same_magic()`）。
- `lunar version uname <profile> [[--channel <name>] [--day-number <N>] | --version <v>] [--kernel-version <x.y.z>] [--build-sha <sha>]` 打印某个发布频道（`--channel` 和 `--version` 都不写时为 `nightly`）或 `--version` 构建的完整版本串、`CONFIG_LOCALVERSION` 和 make `LOCALVERSION` 的值。频道模板按 `lunar build --plan` 的方式渲染：`{x}` 取本周下一次构建，不记账；`{n}` 读发布 tag，除非用 `--day-number` 给出；`{commit}` 取 `--build-sha`，没给取项目仓库的 HEAD。这时 JSON 的 `version` 是渲染后的模板，`channel` 是频道（`name`、`external`、`template`、`uname`），`--version` 时为 `null`。它不解析 profile 的特性，所以不跑外发频道的门禁，门禁看 `lunar build <profile> --plan`。内核版本默认从缓存的源码树读，可以用 `--kernel-version` 指定。profile 写了插件注册的键时，它读锁定提交的 vendor 索引，因为 unsafe 键的后缀来自注册它的插件。

## 文件名和 tag

- AK3 包：`LunarKernel-<GKI|OGKI>-<版本>-<源 id>[-<后缀>...].zip`（前缀来自 `[release.<线>] package_prefix`），例如 `LunarKernel-GKI-2026.10.1-android14-6.1.zip`、`LunarKernel-OGKI-2026.10.1-oneplus-sm8650-android14-6.1.zip`。同一个 `dist/<id>/` 里包名必须唯一：同名文件已存在且内容不同就报错（`lunar package --force` 才覆盖），内容相同就不动（`unchanged`）。每个打开的 unsafe 键按键名顺序追加自己的后缀，后缀由注册这个键的插件决定（[Unsafe 键](plugins.md#unsafe-键)），`force_module_load` 是 `-forceload`。每个 Release 附 `SHA256SUMS`。
- zip 注释（`unzip -z`）写入构建信息：发布线、版本、源 id、profile、ACK tag 和 commit、内核版本、启用的特性（带模式）、unsafe 键、clang 版本、vendor commit（或 dirty）、AK3 commit、lunar 仓库提交。纯 ASCII，不解压就能看到，细节见 [AnyKernel3 打包](packaging.md)。
- 公开仓库的 tag：
  - `2026.10.1`：打在更新 CHANGELOG 的提交上，GitHub Release 挂在这里，附件是这一版的全部包；
  - `2026.10.1/<源 id>`（例如 `2026.10.1/android14-6.1`）：每个源一个，指向这个源的完整源码快照。
  - Release 说明逐个列出包和对应的源码 tag。
