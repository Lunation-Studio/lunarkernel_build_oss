# Profile

英文原文：[profiles.md](../../en/reference/profiles.md)，两者不一致时以英文版为准。

构建 profile（`profiles/<name>.toml`）的格式。

一次"构建什么"的完整描述。示例（`profiles/gki-android14-6.1.toml`）：

```toml
name = "gki-android14-6.1"
features = [
  "core/hooks",
  "core/info",
]
tag = "android14-6.1-2025-06_r17"

# 可选：插件认领的表（plugins.md「插件」）。我们 vendor 的模块黑名单插件登记了这些键
# （build.md「内核侧模块黑名单」）
[modules]
# 各 vendor 的公共列表 blocklists/<名>.toml
block_lists = ["qcom-debug"]

# 可选，只用于 uname = "lunar"：这个 profile 的发布频道模板里的 {name}，代替 lunar.toml 的 [release] name（versions.md「内核版本串（uname -r）」）
[release]
name = "lunar"

[package]
# 有这一节才打包；kernel_string 必填，只能是可打印 ASCII，不含单引号
ak3 = {
  kernel_string = "LunarKernel",
}
```

明确写出的 `tag` 恰好匹配一个源的 `[repo] tag_glob` 时，由它给出 `source`，省略 `source` 即可。写成另一个源会报 `E-DERIVED`。`tag = "latest"`（默认值）、没有匹配或匹配多个源时，必须由本文件或父 profile 给出 `source`。子 profile 可以写一个匹配其他源的 tag 来切换源。解析出的 tag 写进 `lunar.lock`。

`flavor` 默认取源的值，写出来时必须和源一致。`targets` 默认取源的 `[build] targets`。`uname` 默认 `"lunar"`，也接受 `{ stock = "..." }`（[内核版本串](versions.md)）。`patches` 里的文件相对项目根目录，在特性补丁之后应用。AnyKernel3 的 `image` 默认 `"Image"`，也是唯一支持的镜像类型。

可选字段 `device = "<机型>"` 和 `stock = "<固件>"` 必须一起写（`stock` 是 `boards/device/<机型>/stock/` 下的一个文件，只写一个会报 `E-BOARD`）。这时特性、配置值和板级文件写的插件键改由设备描述的合并结果给出（[板级分层](boards.md)），`source` 选中机型的那个分支，`stock` 选中 stock 层、它的 OEM 系统大版本层和模块集 `<机型>-<固件>`。没写 `device` 的 profile 行为不变。配置仓库里 popsicle 日用 `gki-android16-6.12-xiaomi` 和 `aurora-android17-6.18` 写了 `device`，popsicle 的候选 profile extends 日用 profile。

`features` 数组里的裸名字沿用继承的模式，没有继承值时才是 `builtin`。要编成模块，写 `{ name = "x", mode = "module" }`。要把继承的模块模式改成内建，写 `mode = "builtin"`。见[模块形态](build.md#模块形态)。

`features` 也可以写成以特性 ID 为键的表，和板级各层一样（[板级分层](boards.md)）：

```toml
features = {
  "core/hooks" = {},
  "core/info" = { mode = "module", config = { level = 2 }, params = { depth = 3 } },
}
```

表项只认 `mode`、`config`、`params`。`config` 给特性 `config.toml` 里的选项赋值，逐键覆盖它的 `[preset]`（后面的层胜）。特性没有的选项、类型不符的值，都是配置错误。内建特性的值进 features 片段，模块特性的值进 make 参数。层里写了值的 `module_kconfig` 模块，选项也进片段，三态的 enable 写成 `m`。层里没写值时，片段和 make 参数都和原来一样。`params` 给特性的运行时参数赋值，包括从源码派生的条目（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)），以 `<对象名>.<参数>=<值>` 合并进内核命令行（[板级分层](boards.md)），只做检查和显示。构建把它写进 `dist/<id>/cmdline.txt`，不写进镜像。找不到对应参数，或值不符合参数定义时，报 `E-PARAM` 错误，这一项不进合并后的命令行。表项没有书写顺序：合并时先按 ID 排，再做关系排序（[板级分层](boards.md)）。

`[defconfig]` 设内核符号：键是不带 `CONFIG_` 的符号，值是 `=` 后面的部分（`[defconfig] LOCALVERSION_AUTO = "n"`）。它取代 `config`。非空的 `config` 数组照样生效，但会报 `config.deprecated` 警告。`config` 和 `[defconfig]` 同时写会报错。特性自己的选项写在它的 `features` 表项里，不写进 `[defconfig]`。

`cmdline = { <参数> = "<值>" }` 给合并后的内核命令行（[板级分层](boards.md)）加参数，只做检查和显示。构建把它新加的部分写进 `dist/<id>/cmdline.txt`，不写进镜像。`true` 表示不带值的参数，写 `false` 会报错，不要这个参数就别写。同一张表里的参数按字母顺序输出，也就是格式规则给表键排的顺序。profile 的 `cmdline` 合并在板级各层之后（[板级分层](boards.md)）。

可选字段 `exclude = ["<特性 ID>", …]`：从合并结果里去掉的特性（ID 或别名，和设备层的 `exclude` 一起取并集，[板级分层](boards.md)）。只有写了 `device` 或 `extends` 才有意义，两个都没写时写 `exclude` 是配置错误。条目必须是合法的特性 ID，不能重复。

`[unsafe]` 表和插件认领的其他表放插件注册的键（[Profile 键](plugins.md#profile-键)）。lunar 自己不认识这些键。项目或锁定 vendor 的插件都没有注册的键是配置错误，而且只有 profile（和它 `extends` 的 profile）能写，板级层不能写。`[unsafe]` 里只放 unsafe 键（[Unsafe 键](plugins.md#unsafe-键)），每个键是默认 `false` 的 bool，所以 profile 写 `[unsafe] force_module_load = true` 就打开一个，不写这张表就不开。打开了 unsafe 键的 profile 不能用 `uname = { stock = ... }`。`lunar profile show --resolved` 列出 profile 写的键，以及每个值的插件和文件行（[Profile 键](plugins.md#profile-键)）。

profile 可以放在 `profiles/` 的子目录里，名字就是去掉 `.toml` 的路径（`profiles/test/sched-base.toml` 叫 `test/sched-base`，`name` 也要这么写）。可选字段 `extends = "<profile>"` 让 profile 从另一个（父 profile）开始，父 profile 也可以再 extends：一条链最多五个 profile，成环、父 profile 不存在或链更长都是配置错误。链上每个 profile 各自合并后都要是完整的 profile，`name` 和 `extends` 只属于各自的文件。合并从链底往上，规则和板级层一样（[板级分层](boards.md)），每个文件算一个 profile 层。子写了的标量（`source`、`device`、`stock`、`flavor`、`tag`、`uname`、`targets`）覆盖父的，写成默认值也算。表（`[defconfig]`、`cmdline`、`[release]`、`[unsafe]`、`[package.ak3]`）按键合并，子的值优先，键的位置不变。链上列了 `features` 的文件要写成同一种形式（表或数组），混写是配置错误。表按 ID 合并，数组先是父的条目再接子新加的，同一特性留在第一个列出它的文件的位置并记那个文件为来源，`mode` 以最后写的为准，`config` 和 `params` 按键合并。`patches` 先是父的条目，再接子新加的。插件的键按各键的 `merge` 合并（[插件](plugins.md)）。已弃用的 `config` 数组的行依次接上，同一符号以后面的行为准，和构建时一样。子的 `exclude` 去掉它前面那些 profile 的特性；没有 `device` 时，条目对不上它们的任何特性（按它们书写的名字比）是配置错误。某个文件列了更前面的文件 `exclude` 掉的特性，不管有没有 `device` 都是配置错误（有 `device` 时 `exclude` 写的是别名也算）。有 `device` 时，每个文件的 `exclude` 也作用于设备层。`lunar profile show` 输出合并后的 profile，`--resolved` 给每项标出来自哪个文件。子目录里的 profile 的构建 ID 把 `/` 写成 `+`（`test+sched-base-…`）。

`lunar check --all` 对 profile 里重复写了省略时就会得到的值的键，报 `W-REDUNDANT`。检查覆盖上述标量、空列表、写成 `false` 的 `[unsafe]` 键、`ak3` 字段、明确写出的内建模式和 `[defconfig]`。写出默认值也可能是为了覆盖不同的继承值。检查 `[defconfig]` 时，比较前面的层给出的值，或实际 `lunar-features.config` 片段中的值。默认关闭的 preset 可以在片段里写成 `n`，profile 可能需要写 `y` 来开启特性。

`features` 里的名字可以是嵌套的特性 ID（1～6 段小写 `[a-z0-9_]`，用 `/` 连接），不能是别名：profile 的 `features` 里写别名（旧名）是错误（规格 [源码获取](sources.md#源码获取)）。别名只用于读旧的 `build.json`、`lunar vendor` 命令和设备层（设备层里写别名会打 WARNING）。一个别名可以展开成多个 ID，按 ID 排序。

目录布局上，vendor 仓库的 Rust 样例放在 `tests/rust/<名字>`（ID 不带 `lunar_` 前缀，模块名仍带），小米特性的对拍夹具放在 `oems/xiaomi/tests/<subsystem>/*_harness`，共用脚本放在 `tests/compare/lib/`。vendor 挪过的特性一律不留别名（原来的 `samples/...` ID、迁到 `oems/xiaomi/` 之前的小米特性、按大功能重排之前的 ID）：旧 ID 会被判为未知特性，报错会提示相近的 ID，换了位置但目录名没变的特性也在其中。别名和特性 ID 用相同的 1～6 段语法。特性发现会递归遍历目录，不需要在顶层单独注册。`rust/lunar` 保留原特性 ID，Rust 源码放在 `src/`，C 辅助代码放在 `csrc/`，bindgen 输入放在 `bindgen/`，构建检查放在 `scripts/`。原生编译失败对照用例放在特性目录之外的 `tests/rust/compile_fail/`。生成的 `feature` modinfo 始终包含正式 ID，所以迁移后的夹具会报告新 ID。

特殊机型示例：

```toml
name = "foo-android14-6.1"
source = "android14-6.1"

# 照抄原厂 uname -r 里内核版本之后的部分
[uname]
stock = "android14-11-g0123456789ab"

[package]
ak3 = {
  kernel_string = "LunarKernel",
}
```

一个项目里的 profile 示例：
- `gki-android14-6.1`：`core/hooks` + `core/info`，都内建，`[modules] block_lists = ["qcom-debug"]`（vendor 模块黑名单插件的键；6.1 的 profile 都引用这份列表）；
- `gki-android14-6.1-modules`：**测试 / 演示用**，`features = ["core/hooks", { name = "core/info", mode = "module" }]`，用来验证模块构建、签名和模块静态检查（[模块形态](build.md#模块形态)、[KMI 关卡](kmi.md#kmi-关卡)）；
- `gki-android14-6.1-forceload`：特性和 `gki-android14-6.1` 相同，加 `[unsafe] force_module_load = true`（[强制加载（unsafe 键 force_module_load）](kmi.md#强制加载unsafe-键-force_module_load)），内核版本串和包名以 `-forceload` 结尾。
- `gki-android14-6.1-xiaomi`：小米 6.1 机型（aurora）专用，在 `gki-android14-6.1` 的基础上加特性 `oems/xiaomi/mm/zram/extm`（小米 ExtM zram 连同 zsmalloc 内建，替换原厂的 `zram`、`zsmalloc` 模块，见 vendor 仓库 README）。内存路径的改动只放在这类机型专用的 profile 里，通用 profile 不带。
- `gki-android16-6.12-xiaomi`：在 `gki-android16-6.12` 的基础上为该小米 6.12 机型（popsicle）添加一个小米 zram 特性。

lunar 自己不读 `[modules]`，由登记这些键的插件检查。键的类型检查各条目（`block` 是模块名，`block_lists` 是名字），没有插件登记的键会报错。我们 vendor 的插件还要求引用的每个列表恰好在一个 vendor 里。

计划增加的字段（加入前写了会报未知字段）：`[kmi] mode = "enforce" | "report"`（[KMI 关卡](kmi.md#kmi-关卡)）、`[verify] qemu_boot / module_sets`（[验证](validation.md)）。
