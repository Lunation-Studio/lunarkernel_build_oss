# 内核源码与工具链

英文原文：[sources.md](../../en/reference/sources.md)，两者不一致时以英文版为准。

`lunar` 怎么描述内核源码和它的工具链、怎么获取它们，包括 ogki 源码。

## sources/\<id\>.toml

一个源一个文件。源 id 在 ACK 上就是分支名；ogki 用 `<品牌>-<SoC>-<KMI 分支>`。

项目的源就是它 `sources/` 目录里的那些：lunar 不回落到自己的源，profile 或板级用的源没有 `sources/<id>.toml` 时报 `config.source_missing`。lunar 带每个 ACK 源的模板，都指向 AOSP kernel/common（build 仓的 `templates/project/sources/<id>.toml`，编进二进制；6.12 之前只带通用的 `android/abi_gki_aarch64` 符号列表）；`lunar init --source <id>` 把一份写进项目，之后像项目自己的文件一样改（vendor 符号列表、另一个 clang）。`lunar sources diff` 把项目的源和正在跑的 lunar 的模板对比，`--apply` 写入模板的值（[新建项目](project.md#新建项目)）。项目源写了模板在同一角色里用的 URL 就不用信任（[docs/zh-CN/spec/trust.md](../spec/trust.md)）。

完整示例（android14-6.1）：

```toml
arch = "arm64"
# gki | ogki
flavor = "gki"
id = "android14-6.1"
kernel = "6.1"

[repo]
# git | manifest | repos
kind = "git"
branch = "android14-6.1"
# 月度发布 tag，例如 android14-6.1-2025-01_r13
tag_glob = "android14-6.1-*"
url = "https://android.googlesource.com/kernel/common"

[layout]
# format: shell | starlark; optional clang_from = "CLANG_PREBUILT_BIN"
constants = {
  file = "build.config.constants",
  format = "shell",
}
defconfig = "arch/arm64/configs/gki_defconfig"
kernel_dir = "."
# optional
kmi_generation_file = {
  file = "build.config.common",
  format = "shell",
}
# optional
protected_exports = ["android/abi_gki_protected_exports_aarch64"]

[kmi]
branch = "android14-6.1"
# integer = assertion; "tree" = accept tree value
generation = 11
# optional, this is the default
stg = "android/abi_gki_aarch64.stg"
# files or directories
symbol_lists = [
  "android/abi_gki_aarch64",
  "android/abi_gki_aarch64_qcom",
  "android/abi_gki_aarch64_xiaomi",
  "android/abi_gki_aarch64_oplus",
]

[toolchain]
# assertion or "tree"
clang = "r487747c"
components = [
  "clang",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
# optional
manifest = {
  branch = "common-android14-6.1",
  url = "https://android.googlesource.com/kernel/manifest",
}
prebuilts_ref = "main-kernel-build-2023"
# "none" | version | "tree"
rust = "none"

[expect]
# CONFIG_GENDWARFKSYMS=y?
gendwarfksyms = false
# CONFIG_RUST=y in defconfig?
rust = false

[build]
image = "arch/arm64/boot/Image"
make_vars = {
  LLVM = "1",
  LLVM_IAS = "1",
}
# optional, this is the default (build.md「构建流水线」)
signing_key = "module_signing"
targets = ["Image"]
```

字段说明：
- `kernel`：内核主次版本，例如 `6.1`；完整版本（`6.1.x`）从检出的树里读。
- `[repo]`：`kind = "git"` 是单个仓库，`tag_glob` 过滤可用的发布 tag。profile 的 tag 恰好匹配一个源的 glob 时，也会选中这个源。见 [Profiles](profiles.md)。
- `[layout]`：
  - `constants`：版本常量所在的文件和格式。`clang_from` 用于没有 `CLANG_VERSION` 的老分支：从指定变量（clang 的路径）里截出版本号。
  - `kmi_generation_file`：`KMI_GENERATION` 不在 constants 里时才写；不写就从 constants 读。
  - `protected_exports`：要删除的受保护导出列表（[删除受保护导出列表](kmi.md#删除受保护导出列表)）；分支没有这个机制就不写。
- `[kmi]`：`branch` 是 KMI 分支名（特性的 `branches`、补丁查找、模块集的 KMI 匹配都用它）；`stg` 是官方 STG 在树里的路径（缺省 `android/abi_gki_aarch64.stg`，6.12 起在 `gki/aarch64/abi.stg`）；`symbol_lists` 是覆盖检查用的厂商符号表（[KMI 关卡](kmi.md#kmi-关卡)），条目可以是文件，也可以是目录（目录里的所有文件都算，6.12 的 `gki/aarch64/symbols`）。
- `[toolchain]`：`prebuilts_ref` 是 kernel manifest 里 prebuilts 跟随的分支，工具链从这个分支取；`manifest` 给出 kernel manifest 的位置，`lunar sources sync` 用它核对 `prebuilts_ref`，ogki 源不写；`components` 是要下载的工具链组件（[toolchains.toml](#toolchainstoml)）；`subdirs` 可选，按组件覆盖 `toolchains.toml` 里的 `subdir`（键必须在 `components` 里，值必须是相对路径，同样展开 `{version}`），用于 prebuilts 分支目录布局变了的源（6.18 的 `kernel-build-tools`）。
- `[expect]`：对 `gki_defconfig` 的断言，`lunar sources check` 核对 Rust 和 gendwarfksyms 是否开启。
- `[build]`：`make_vars` 原样传给 make；`signing_key` 是模块签名密钥目录名（`LUNAR_HOME/keys/<名字>/`，缺省 `module_signing`；Kbuild 生成密钥的命令随分支不同，不同的分支要用不同的名字，见 [构建流水线](build.md#构建流水线)）；`targets` 默认只有 `Image`（[默认只编 Image](build.md#默认只编-image)）；`image` 是打包用的内核镜像路径（相对于输出目录）。

其他 ACK 源只列和 6.1 不同的地方（`id`、`branch`、`tag_glob`、`[kmi] branch`、manifest 分支这些跟着分支名变的字段不再列出）。android13-5.15 和 android15-6.6 只有表里的数值不同，不单独列。

```toml
# android12-5.10：常量和 KMI 代都在 build.config.common，没有 CLANG_VERSION，只有 clang 的路径
[layout]
constants = {
  clang_from = "CLANG_PREBUILT_BIN",
  file = "build.config.common",
  format = "shell",
}

# 不写 kmi_generation_file；没有受保护导出列表，不写 protected_exports
[kmi]
generation = 9

[toolchain]
clang = "r416183b"
prebuilts_ref = "master-kernel-build-2021"

[build]
# 5.15 同样带 CROSS_COMPILE（是否必需未验证）
make_vars = {
  CROSS_COMPILE = "aarch64-linux-gnu-",
  LLVM = "1",
  LLVM_IAS = "1",
}
```

```toml
# android16-6.12：多了 Rust；KMI_GENERATION 在 build.config.constants 里；符号表换了目录
[layout]
# 不写 kmi_generation_file
constants = {
  file = "build.config.constants",
  format = "shell",
}

# 没有受保护导出列表，不写 protected_exports（kmi.md「删除受保护导出列表」）
[kmi]
generation = 6
stg = "gki/aarch64/abi.stg"
# 目录：base、qcom、xiaomi、oplus 等 40 多个文件
symbol_lists = ["gki/aarch64/symbols"]

[build]
# 官方 Kleaf 构建带 --stable，不带 CRC 大面积对不上（build.md「固定路径、前缀映射和 ccache」）；AutoFDO 见 build.md「固定路径、前缀映射和 ccache」
make_vars = {
  CLANG_AUTOFDO_PROFILE = "$(srctree)/gki/aarch64/afdo/kernel.afdo",
  KBUILD_GENDWARFKSYMS_STABLE = "1",
  LLVM = "1",
  LLVM_IAS = "1",
  RUSTC_FORCE_RUSTC_VERSION = "rustc-android",
}
signing_key = "module_signing-android16-6.12"

[toolchain]
clang = "r536225"
components = [
  "clang",
  "clang-tools",
  "rust",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
prebuilts_ref = "main-kernel-2025"
rust = "1.82.0.p2"

[expect]
gendwarfksyms = true
rust = true
```

```toml
# android17-6.18：常量改成 Starlark 文件（KMI_GENERATION 也在里面）；Rust 换了仓库；kernel-build-tools 只剩 musl 版
[layout]
constants = {
  file = "bazel/constants.scl",
  format = "starlark",
}

# 同 6.12：不写 kmi_generation_file、protected_exports
[kmi]
generation = 5
stg = "gki/aarch64/abi.stg"
symbol_lists = ["gki/aarch64/symbols"]

[toolchain]
clang = "r584948c"
components = [
  "clang",
  "clang-tools",
  "rust-toolchain",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
prebuilts_ref = "main-kernel-2026"
rust = "1.91.1.p3"
# sources.md「toolchains.toml」
subdirs = {
  kernel-build-tools = "linux_musl-x86",
}

[expect]
gendwarfksyms = true
rust = true

[build]
# 同 6.12
make_vars = {
  CLANG_AUTOFDO_PROFILE = "$(srctree)/gki/aarch64/afdo/kernel.afdo",
  KBUILD_GENDWARFKSYMS_STABLE = "1",
  LLVM = "1",
  LLVM_IAS = "1",
  RUSTC_FORCE_RUSTC_VERSION = "rustc-android",
}
signing_key = "module_signing-android17-6.18"
```

初始 6 条 ACK 分支：

| id | KMI 代 | clang | Rust | 常量文件 | KMI_GENERATION 所在 | prebuilts 分支 |
| --- | --- | --- | --- | --- | --- | --- |
| android12-5.10 | 9 | r416183b | 无 | build.config.common（路径形式） | build.config.common | master-kernel-build-2021 |
| android13-5.15 | 8 | r450784e | 无 | build.config.constants | build.config.common | master-kernel-build-2022 |
| android14-6.1 | 11 | r487747c | 无 | build.config.constants | build.config.common | main-kernel-build-2023 |
| android15-6.6 | 8 | r510928 | 无（manifest 带 rust，但 defconfig 没开） | build.config.constants | build.config.common | main-kernel-build-2024 |
| android16-6.12 | 6 | r536225 | 1.82.0.p2（platform/prebuilts/rust） | build.config.constants | build.config.constants | main-kernel-2025 |
| android17-6.18 | 5 | r584948c | 1.91.1.p3（platform/prebuilts/rust-toolchain/linux-x86） | bazel/constants.scl | bazel/constants.scl | main-kernel-2026 |

kernel manifest 的分支都是 `common-<id>`。

补充事实：
- prebuilts 的 clang 仓库主分支只剩 r522817、r530567、r536225、r547379，旧版本只在各自的 kernel-build 分支里。`master-kernel-build-2021` 有 r416183b，`main-kernel-build-2023` 有 r487747c，`main-kernel-2026` 有 r584948c；2022、2024、2025 三个分支未验证。所以工具链必须按 prebuilts 分支取，不能只看版本号。
- 6.12、6.18 的 `gki_defconfig`：`RUST=y`、`ANDROID_BINDER_IPC_RUST=m`、`GENDWARFKSYMS=y`、`DEBUG_INFO_DWARF5=y`、`DEBUG_INFO_BTF=y`。
- 6.12、6.18 的树里没有 `android/` 目录，厂商符号表在 `gki/aarch64/symbols/<厂商>`；5.10 到 6.6 在 `android/abi_gki_aarch64_<厂商>`。
- ACK 已经有 android18-7.3。以后加分支，就是加一个 `sources/*.toml`，必要时加一个常量格式解析器。

ogki 源（`kind = "manifest"`）示例，OnePlus 12（sm8650）：

```toml
arch = "arm64"
flavor = "ogki"
id = "oneplus-sm8650-android14-6.1"
# 树里是 6.1.141
kernel = "6.1"

[repo]
kind = "manifest"
branch = "oneplus/sm8650"
file = "oneplus_12_b.xml"
kernel_project = "android_kernel_common_oneplus_sm8650"
projects = [
  "android_kernel_common_oneplus_sm8650",
  "android_kernel_modules_and_devicetree_oneplus_sm8650",
]
# resolve | prune（sources.md「ogki 源码」）
symlinks = "resolve"
url = "https://github.com/OnePlusOSS/kernel_manifest"

[layout]
constants = {
  file = "build.config.constants",
  format = "shell",
}
defconfig = "arch/arm64/configs/gki_defconfig"
kernel_dir = "kernel_platform/common"
kmi_generation_file = {
  file = "build.config.common",
  format = "shell",
}
protected_exports = ["android/abi_gki_protected_exports_aarch64"]

[kmi]
branch = "android14-6.1"
generation = 11
symbol_lists = [
  "android/abi_gki_aarch64",
  "android/abi_gki_aarch64_qcom",
  "android/abi_gki_aarch64_oplus",
]

[toolchain]
clang = "r487747c"
components = [
  "clang",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
prebuilts_ref = "main-kernel-build-2023"
rust = "none"

[expect]
gendwarfksyms = false
rust = false

[build]
image = "arch/arm64/boot/Image"
make_vars = {
  LLVM = "1",
  LLVM_IAS = "1",
}
targets = ["Image"]
```

- `file` 是 manifest 分支里的 xml（每个机型、每个系统版本一个）；`kernel_project` 是内核树所在的项目；`projects` 是要拉的项目，只拉这些，manifest 里其余的项目（msm vendor 树、Bazel、prebuilts 等）一律跳过。
- 这个源只是用来验证 ogki 配置格式的示例。

没有统一 manifest 的厂商（例如 realme 的部分机型）用 `kind = "repos"`，手工列出仓库、版本和路径：

```toml
[repo]
kind = "repos"
symlinks = "prune"

projects = [
  {
    path = "kernel_platform/common",
    revision = "<分支或 commit>",
    url = "https://github.com/<厂商>/<内核仓库>",
  },

  {
    path = ".",
    revision = "<分支或 commit>",
    url = "https://github.com/<厂商>/<模块仓库>",
  },
]
```

## toolchains.toml

描述"组件从哪下载"，版本号和 prebuilts 分支来自源配置。每个项目都要有一份（没有时报 `config.toolchains_missing`）；`lunar init` 用 build 仓的模板 `templates/project/toolchains.toml`（编进 lunar）写出它，`lunar sources diff` 拿它和模板对比。模板如下：

```toml
[component]
clang = {
  repo = "https://android.googlesource.com/platform/prebuilts/clang/host/linux-x86",
  subdir = "clang-{version}",
}

# bindgen 等
clang-tools = {
  repo = "https://android.googlesource.com/platform/prebuilts/clang-tools",
  subdir = "linux-x86",
}

# 6.12
rust = {
  repo = "https://android.googlesource.com/platform/prebuilts/rust",
  subdir = "linux-x86/{version}",
}

# 6.18
rust-toolchain = {
  repo = "https://android.googlesource.com/platform/prebuilts/rust-toolchain/linux-x86",
  subdir = "{version}",
}

# make、bison、flex、m4 等
build-tools = {
  repo = "https://android.googlesource.com/platform/prebuilts/build-tools",
  subdir = "linux-x86",
}

# pahole 等
kernel-build-tools = {
  repo = "https://android.googlesource.com/kernel/prebuilts/build-tools",
  subdir = "linux-x86",
}

# 主机程序用的 glibc 2.17 sysroot，Kleaf 也是这么做的
host-sysroot = {
  repo = "https://android.googlesource.com/platform/prebuilts/gcc/linux-x86/host/x86_64-linux-glibc2.17-4.8",
  subdir = ".",
}
```

- `subdir` 是只下载的子目录（`.` 表示整个仓库），`{version}` 换成源配置里的版本（clang 用 `toolchain.clang`，`rust` / `rust-toolchain` 用 `toolchain.rust`）。`kernel/prebuilts/build-tools` 在 `main-kernel-2026` 分支里没有 `linux-x86` 了（根目录是 `bazel`、`sysroots`、`linux_musl-x86` 等），pahole、stg 和 libelf/libdw/OpenSSL 的头文件与库只剩 musl 版。6.18 的源配置用 `toolchain.subdirs` 取 `linux_musl-x86`。musl 的 pahole v1.27 在 glibc 宿主上能直接运行。musl 的库不能链进 glibc 的主机程序（gendwarfksyms 链了它的 libdw 会段错误），所以 host 执行器遇到 musl 布局（`lib64/libc_musl.so` 存在）不设 `HOSTCFLAGS`/`HOSTLDFLAGS`，改用宿主自己的库（[隔离的构建环境](build.md#隔离的构建环境)）。
- 下载方式（`lunar toolchain fetch <源> [--method auto|archive|sparse]`）：
  - `archive`：gitiles 的 `+archive/<commit>/<subdir>.tar.gz`（`.` 用 `+archive/<commit>.tar.gz`），流式交给系统 `tar` 解压到暂存目录，只拉需要的子目录；
  - `sparse`：`git init` + `fetch --depth=1 --filter=blob:none <commit>` + `sparse-checkout set <subdir>`，取出子目录后删掉 `.git`；
  - `auto`：先 `archive`，失败（HTTP 错误、超时、流被截断）就提示原因并改用 `sparse`；非 googlesource 的仓库直接用 `sparse`。
  - 下载前先用 `?format=JSON` 确认 `<subdir>` 存在；不存在就报配置错误并列出仓库根目录的内容。
- 解压完成后把整棵树改成只读。只读目录删不掉，所以删除一律走 `home::remove_tree`（先恢复写权限）；以后的 `lunar clean` 也用它。
- `lunar.lock` 的 `toolchain` 记录组件、版本、仓库、分支、解析出的 commit、子目录和 `content_sha256`。分支只在第一次（或加 `--update`）时解析，之后复用锁里的 commit。
- `content_sha256` 是解压后文件树的哈希：把所有普通文件和符号链接按相对路径（字节序）排序，每项取（类型 `f` / `x` / `l`，相对路径，文件内容或链接目标的 sha256），其中 `x` 表示属主可执行，权限的其他位、空目录、时间戳都不参与。所以和下载方式、归档的字节布局无关。gitiles 归档本身不需要逐字节稳定。目录已存在时重新计算并和锁比对，不一致就报错，一致就跳过下载。

## 源码获取

- ACK（`kind = "git"`）：一个 bare 仓库 `cache/git/<仓库键>.git`（仓库键由 URL 去掉协议和 `.git`、其余非字母数字字符换成 `_` 得到，例如 `android.googlesource.com_kernel_common`），每次只浅拉需要的 tag：`git fetch --depth=1 <url> refs/tags/<tag>:refs/tags/<tag>`，再 `git worktree add --detach work/<id>/src <commit>`。不同分支、不同 tag 共用一个仓库，工作树用完即删。tag 必须匹配 `repo.tag_glob`。`lunar fetch <源> [--tag <tag>]` 只填充 bare 仓库并把 tag 剥出的 commit 写进锁文件（`source`，已有记录的 commit 不一致就报错），`--worktree <build-id>` / `--remove-worktree <build-id>` 用来测试工作树的创建和删除。
- `tag = "latest"`：用 `git ls-remote --tags` 按 `tag_glob` 过滤，按 `YYYY-MM_rN` 取最新，解析结果写进 `lunar.lock`。
- manifest（`kind = "manifest"`）：读 repo 格式的 manifest（project、path、revision、remote、linkfile），只浅拉 `projects` 里列出的项目，按 manifest 的 path 摆放；每个项目解析到的 commit 写进锁文件。lunar 读 manifest 和单个文件走 raw.githubusercontent.com，不调用 GitHub API。
- repos（`kind = "repos"`）：按列出的 url、revision、path 浅拉。
- 只有 fetch 阶段联网；`--offline` 时只用缓存，缺什么就报错。

## ogki 源码

以 OnePlusOSS 官方仓库为准。调研事实：
- OnePlusOSS 每个 SoC 三个仓库：common（ogki 内核树）、msm vendor 树、模块和设备树。`kernel_manifest` 仓库每个 SoC 一个分支、每个机型和系统版本一个 xml，规定 common 放 `kernel_platform/common`、模块仓库放根目录 `./`。
- 官方 common 分支（例如 sm8650 的 `oneplus/sm8650_b_16.0.0_oneplus12`）里有指向模块仓库的软链接，例如 `drivers/soc/oplus/storage -> ../../../../../vendor/oplus/kernel/storage`、`kernel/locking/oplus_locking.c -> ../../../../vendor/oplus/kernel/synchronize/oplus_locking.c`。
- 同一分支和 ACK 一样有常量文件：`build.config.constants` 里 `BRANCH=android14-6.1`、`CLANG_VERSION=r487747c`，`build.config.common` 里 `KMI_GENERATION=11`；内核 6.1.141。厂商符号表和受保护导出列表也在 `android/` 下。
- manifest 里的 prebuilts（clang、build-tools 等）来自 CodeLinaro，我们不用，工具链按 [toolchains.toml](#toolchainstoml) 从 AOSP 取。

软链接策略（每个源可配）：
- `symlinks = "resolve"`（ogki 默认）：一起浅拉模块仓库，让软链接按官方布局解析，最接近官方构建。
- `symlinks = "prune"`：只拉 common，删掉悬空的 vendor 软链接（第三方构建仓库实际上就是这个效果）。
- 检出后无论哪种策略，都列出所有软链接的处理结果；悬空且没被处理的直接报错。
- 两种策略编出来的内核是否有差别（例如 `oplus_locking.c` 是否编进内核、导出符号是否不同）尚未验证；最终以真机模块的静态检查（[静态检查（主关卡）](validation.md#静态检查主关卡)）为准。

其他规则：
- 工具链从内核树的常量文件读，和 ACK 一样。
- KMI 基线用 ogki 树自己的原版构建；ogki 的模块集只验证 ogki 的构建。
- 树外模块接入方式与 gki 相同；补丁按源 id 存放，找不到再退回到 KMI 分支。
