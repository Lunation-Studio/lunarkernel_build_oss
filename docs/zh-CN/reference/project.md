# 项目与 lunar.toml

英文原文：[project.md](../../en/reference/project.md)，两者不一致时以英文版为准。

项目用到的仓库和目录、运行时目录，以及 `lunar.toml` 里的全局设置。

## 本仓库

把 build 仓和 vendor 仓克隆到同一个父目录，再从父目录运行 `lunar init`，用工具的模板创建 `my-project`。[快速上手](../guide/getting-started.md)

```
lunarkernel_build_oss/
  Cargo.toml / Cargo.lock      Rust workspace（Cargo.lock 入库）
  crates/                      代码（architecture.md「代码结构」）
  templates/project/           新项目的文件，编进 lunar 给 `lunar init` 和 `lunar sources diff` 用（下文「新建项目」）：lunar.toml、trust.toml、toolchains.toml 和 sources/\<id\>.toml，每条 ACK 分支一个（sources.md）
  assets/                      编进 lunar、运行时用的固定文件：隔离构建用的容器镜像的 Containerfile（build.md「隔离的构建环境」），runner 检查、QEMU init、make 包装脚本
  tests/fixtures/              测试数据：各源真实的常量文件、gki_defconfig、manifest（测试不联网），测试项目在 project/
  scripts/env.sh               开发环境：CARGO_HOME、TMPDIR 指到仓库内（architecture.md「代码结构」）
  docs/                        文档（docs/README.md）
  .github/workflows/           CI
```

你自己的项目仓库放配置。项目逐步完善后可以包含这些文件。

```
my-project/
  lunar.toml                   全局设置（project.md「lunar.toml」）
  lunar.lock                   解析结果：tag→commit、各仓库 commit、工具链 commit、下载校验和、lunar 的提交（入库，保证可复现）
  trust.toml                   项目信任的仓库（docs/zh-CN/spec/trust.md）
  toolchains.toml              工具链组件的下载位置（sources.md「toolchains.toml」）
  sources/*.toml               profile 和板级用到的每个源，一个源一个文件，由 lunar 的模板写出，项目不同的地方自己改（sources.md「sources/\<id\>.toml」）
  profiles/*.toml              构建配置（profiles.md「Profile」）；测试用的在 profiles/test/，名字是 test/<名字>
  boards/                      板级描述：SoC 层、OEM 层、OEM 系统大版本层、机型层、原厂固件层（boards.md「板级分层」）
  allow/                       项目的豁免条目（docs/zh-CN/spec/allow.md）
  releases/<线>/<版本>.toml     内部发布记录
  release-notes/<线>/<版本>.md  手写的更新日志
  .github/workflows/           项目的 CI：用 lunar.lock 钉的 lunar 提交跑 lunar check --all，以及 vendor 导出
```


## 树外模块仓库与测试数据仓库

从 `my-project` 用 `../lunarkernel_vendor_oss` 访问公开的 vendor 仓。项目也可以用机型数据仓，仓库里是从原厂固件提取的模块集，应保持私有。

```
lunarkernel_vendor_oss/
  <特性 ID>/                   一个特性一个目录，按用途分类（sched/、mm/、block/ 等类别，见 vendor 的 FEATURES.zh-CN.md），ID 是目录相对仓库根的路径：manifest.toml、config.toml、build.toml、源码（features.md「特性格式」、build.md「特性接入（内建）」）
    patches/<源 id>/            改内核核心代码的补丁，优先按源 id 找
    patches/<分支>/             找不到再按 KMI 分支找
  core/hooks/                  lunar 钩子特性：统一头文件 + 各源码树的调用点补丁（build.md「lunar 钩子」），约定说明在 core/hooks/README.md
  core/info/                   /sys/kernel/lunar/ 版本信息（原创）
  core/blocklist/              内核侧模块黑名单（build.md「内核侧模块黑名单」）
  sched/…、mm/…、block/…、backport/…  其余特性，按类别放
  oems/<品牌>/…                 从该品牌原厂固件逆向还原的特性（`[origin] kind = "reverse"`），品牌目录下用同一套类别，例如 `oems/xiaomi/mm/lb`；只测它们的夹具在 `oems/<品牌>/tests/`
  include/lunar/               可选：所有品牌的特性共用的头文件，构建时装进内核树的 include/lunar/
  <目录>/subsystem.toml         可选：中间目录的标题（缺省是目录名）和说明（features.md「特性（manifest.toml）的检查」）
  plugins/<名>/                 vendor.toml 的 `plugins` 声明的插件，例如 plugins/force-module-load，只含键的插件，注册 unsafe 键 force_module_load（kmi.md「强制加载（unsafe 键 force_module_load）」，plugins.md「Profile 键」）
  publish.toml                 官方 `publish` 插件的公开导出白名单和扫描规则（docs/zh-CN/reference/plugins.md）
  LICENSE                      GPL-2.0

device-data/                  机型数据仓（docs/zh-CN/spec/devices.md）
  devices.toml                  schema、name 和 visibility
  <flavor>/<模块集>/            meta.toml + release.toml（validation.md「提取与保管真机模块」）；模块本体（vendor_boot/、vendor_dlkm/、system_dlkm/）是 Release 附件 modules-<模块集>，不进 git
```

项目的 `lunar.lock` 固定 `lunarkernel_vendor_oss` 的 commit（`vendor` 列表，[lunar.toml](#lunartoml)；格式规范见 `docs/en/spec/vendor.md`）。构建时默认用 `git -C <本地克隆> archive <锁定的 commit> <特性目录…>` 导出锁定 commit 的文件。`lunar build --vendor-dir <目录>` 改为复制那个目录的工作树，并在 `build.json` 里标 `vendor.dirty = true`。特性源码一律复制进工作树，不用符号链接。KernelSU 和 SUSFS 不再集成，也没有“外部来源特性”。

## 运行时目录 LUNAR_HOME

默认是项目根（`lunar.toml` 所在目录，可用 `--project` 指定）下的 `.lunar/`，已加进 `.gitignore`，`lunar.toml` 的 `[general] home` 可以改。优先级：命令行 `--home <dir>` > 环境变量 `LUNAR_HOME` > `[general] home`。运行时的下载、缓存、临时文件和产物只往这里写，会写进仓库的只有要入库的文件（`lunar.lock`、发布记录）。

```
.lunar/
  cache/git/<仓库>.git                          bare 仓库（浅拉，按 tag / commit 增量）
  cache/toolchains/<组件>/<commit 前 12 位>-<子目录>/   解压后的工具链，只读（`.` 记作 root，`/` 换成 `_`）
  cache/downloads/                              下载中间文件（暂存目录，下载完校验后原子改名）
  logs/toolchain-fetch.jsonl                    每次下载一行 JSON（方式、字节数、耗时、速度）
  tmp/                                          lunar 启动的子进程（git、tar）的 TMPDIR
  cache/ak3/<commit 前 12 位>/                    AK3 上游模板（浅拉，不留 .git，只读；内容哈希记在 lunar.lock 的 [ak3]，packaging.md「AnyKernel3 打包」）
  cache/baselines/<tag>/<工具链哈希前 12 位>/       原版构建的 vmlinux.symvers、.config、build.json、kmi.json、logs/、kmi/tree/（树里的 STG，kmi.md「KMI 关卡」）
  cache/ccache/<源 id>/<工具链哈希前 12 位>/        ccache 目录（build.md「固定路径、前缀映射和 ccache」）
  cache/stg/<源 id>/<tag>/                      `lunar verify static --stg` 下载的官方 abi_gki_aarch64.stg 和它的 sha256（validation.md「静态检查（主关卡）」）
  cache/devices/<规整后的 url>/                               机型数据仓的裸仓库，取到锁定提交（docs/zh-CN/spec/devices.md）
  plugin-cache/<project|vendor>/<键>/<名>/                    插件的缓存（`LUNAR_PLUGIN_CACHE`）；vendor 的 `vendor/<键>/_cargo/` 放 Cargo home 和它的 Rust 插件构建出的二进制（plugins.md「构建链插件」）。旧版 lunar 的 `cache/plugin-repos/` 和 `plugin-cache/repo/` 不再使用，可手动删除
  cache/qemu/busybox-<sha256 前 12 位>.deb / busybox-<…>/busybox   busybox-static 包和从中取出的 arm64 静态 busybox（`lunar verify qemu`，validation.md「QEMU」）
  keys/module_signing/                          模块签名密钥（signing_key.pem、x509.genkey、signing_key.pem.cmd，build.md「构建流水线」）；lunar clean 永不删除
  podman/storage、run、tmp                       容器存储、运行时状态、临时目录（podman --root / --runroot / --tmpdir，build.md「容器执行器的实现」）
  podman/conf、xdg                              生成的 containers.conf / storage.conf / registries.conf；XDG_*_HOME 的落点
  hostbin/<摘要>/                               工具符号链接目录（build.md「工具来源与 hostbin」），摘要由链接表计算，内容相同则复用
  work/<build-id>/src                           一次性工作树
  work/<build-id>/vendor                        本次构建用到的特性目录（从锁定 commit 导出，或从 --vendor-dir 复制）
  work/<build-id>/out                           make O= 输出
  work/<build-id>/tmp、home                     TMPDIR、HOME
  dist/<build-id>/                              产物：Image、System.map、.config、kernel.release、vmlinux.symvers（或 Module.symvers）、modules.builtin、modules.builtin.modinfo、kmi.json、build.json、cmdline.txt（层和 params 给原厂命令行新加的参数，boards.md「板级分层」；只在有新加时）、logs/、kmi/tree/、verify/static-<模块集>.json（validation.md「静态检查（主关卡）」）、AK3 包 `<前缀>-<版本>-<源 id>[-<后缀>...].zip`（packaging.md「AnyKernel3 打包」）
  counters/<频道>/<年>-w<周>                     发布频道每个 ISO 周的成功构建次数，`{x}` 用（versions.md「内核版本串（uname -r）」）；lunar clean 不删
  modules/<模块集>/                              本地提取或导入的模块集：vendor_boot/、vendor_dlkm/、system_dlkm/ 和 meta.toml（长期保存放测试数据仓库的 Release 附件，validation.md「提取与保管真机模块」）；lunar clean 不删
```

## 原则

- 格式统一用 TOML。未知字段一律报错，拼错的字段不会被悄悄忽略。
- 配置负责"声明"。能从源码树里读到的值（clang、Rust 版本、KMI 代）可以写 `"tree"`，表示接受树里的值。写死的值是**断言**，和树里读到的不一致就报错（退出码 4）。
- 仓库里的源配置一律写死具体值。同一分支在不同时期可能换工具链版本，写死后上游一变，`lunar sources check` 就能发现，而不是悄悄换掉。
- `[layout]` 里的路径都相对于 `kernel_dir`（内核源码树的根）。
- `lunar.lock` 里除了源、工具链，还有 `vendor` 列表（每项 `id`、`url`、`commit`；源码仓库 vendor（`lunar.toml` 里带 `ref` 的）的项还有 `branch` 和 `ref`，每个 KMI 分支一项，它的模块组在 `group` 列表里，[vendor.md](../spec/vendor.md)）：`lunar vendor lock` 把它设成本地克隆 `main` 分支的 commit（本地工作树有未提交改动时警告，锁里记的仍是已提交的 `main`）。`lunar vendor show` 逐个 vendor 对比锁定的 commit 和本地 HEAD、`main`、工作树状态，并列出本地 `vendor.toml` 的名字、命名空间、可见性和分支。旧格式的 `[vendor]` 表报 `lock.vendor_table`，报错信息给出提交号不变的新写法。不带 `ref` 的条目可以写 `tag`（tag 名：字母、数字、`.`、`_`、`+`、`-` 和 `/`；和 `ref` 同写报 `config.invalid`）：`lunar vendor lock` 改锁本地克隆 `refs/tags/<tag>` 剥到的提交，不对工作树和 `main` 报警告，行上记 `tag`。tag 自上次锁后挪动了（`vendor.tag_moved`），或缓存里的索引把它钉到别的提交（`vendor.index_mismatch`），都拒绝。行的 `tag` 和 `lunar.toml` 不一致时，读 vendor 的地方报 `vendor.lock_mismatch`（[vendor.md](../spec/vendor.md#lunarlock-里的-vendor-列表)）。`lunar vendor lock` 还把 vendor 的 `vendor.toml` 声明的插件锁进 `plugin` 列表（每项 `name`、`from`、`path`、`commit`、`permission`），插件的权限受 `trust.toml` 里 vendor 的 `plugins` 级别限制（[vendor.md](../spec/vendor.md)、[trust.md](../spec/trust.md)）。`lunar.toml` 里不带 `ref` 的 vendor 锁在一个提交上，即本地克隆的 `main`，它的行没有 `branch` 和 `ref`。`lunar` 是有特性的 vendor，其他这样的条目是只带插件的没有特性的 vendor（[vendor.md](../spec/vendor.md#没有特性的-vendor)、[plugins.md](plugins.md)）。`plugin` 条目的 `from` 是 `vendor:<id>`，没有特性的 vendor 声明的插件由同一个 `lunar vendor lock` 锁定。
- `lunar.lock` 的 `[lunar]` 表钉工具：`version`（Cargo 版本）和 `commit`（编 lunar 的 build 仓提交；CLI 的构建脚本把它嵌进去，连同工具文件 `crates/`、`assets/`、`templates/`、`Cargo.toml`、`Cargo.lock` 和它是否一致）。钉了工具就钉了编进去的默认值、模板和文件（[本仓库](#本仓库)、[lunar.toml](#lunartoml)）。可选的 `url` 是所钉 lunar 的 build 仓。`lunar lock --tool` 总是写它（取 `lunar.toml` 的 `[tool] url`，否则是 lunar 自己的仓），表里没有它就表示 lunar 自己的仓，`lunar tool install`、交接和工具钉检查都这样读。只有 `lunar lock --tool` 写这张表，不是在 git 检出里编的、或工具文件有改动的 lunar 会拒绝（`lock.tool_unpinnable`）。fetch 不写它。凡加载项目的命令都拿正在跑的 lunar 和钉的比，提交不同、未知或工具文件有改动就报 `lock.tool_mismatch`。测工具改动时用 `--allow-tool-mismatch` 降为警告，但离开维护者的目标（`external = true`、release 或 beta 的 `--version`）的构建仍拒绝。`build.json` 记 `tool = { version, commit, dirty, mismatch }`。没有这张表时 `lunar check --all` 在 `pins` 一节报 `N-TOOL-PIN`。
- `lunar tool install` 把钉住的 lunar 编进项目的 `.lunar/tool/<commit>/bin/lunar`，并记入 `$XDG_DATA_HOME/lunar/installed.toml`（`lunar tool list` 列出装了什么）。钉的是另一个 lunar、而它已装进本项目时，核对工具钉的命令改为运行装好的二进制，参数、环境、标准流和退出码不变，环境里多一个 `LUNAR_DELEGATED=<commit>`。只运行记录里有、从钉写的仓库编出、且 SHA-256 与记录一致的二进制。lunar 自己以外的仓库仍要在 `trust.toml` 里是 `plugins = "host"`。`lunar lock --tool`、`lunar tool`、`lunar init`、`lunar doctor`、`lunar fmt`、`lunar schema`、`--help`、`--version` 和带 `--allow-tool-mismatch` 的命令从不交接。交接需要 `/proc`，没有时 lunar 警告并且不交接。没有装好的 lunar 时，工具钉检查用 `lock.tool_mismatch` 停下命令（[spec/commands.md](../spec/commands.md)、[spec/trust.md](../spec/trust.md)）。
- Lunar 只读写第 4 版 `lunar.lock`。别的 `version` 在读其余内容之前就是 `lock.invalid`，提示里写了手改第 3 版锁的办法（把 `lunar.toml` 的每个 `[plugins] repos` 条目挪进 `vendor`，删掉 `plugin_repo` 表和每条 `from` 以 `repo:` 开头的 `plugin` 行，设 `version = 4`，再运行 `lunar lock --tool` 和 `lunar vendor lock`，并核对每个插件的新提交；第 1、2 版的锁要先用写第 3 版的 lunar 升级）。插件作用在别的仓库 vendor 上时，它的 `plugin` 行还有 `scope`（见 [plugins.md](plugins.md#作用范围)）。每条 `vendor`、`external` 和 `devices` 带 `from`，即谁声明的（`project`、`vendor:<id>` 或 `addon:<url>`）。目前这几种条目 lunar 只写 `project`。`plugin` 条目的 `from` 是 `vendor:<id>`。`lunar.toml`、lock 和项目自己的文件写到的每个 URL，除了在本角色里的 lunar 默认地址，都必须列在项目根目录的 `trust.toml` 里。每个加载项目的命令都核这一条（`trust.unconfirmed`）。写 `lunar.lock` 的命令在加入或改动来源前，在终端里先问，没有终端时拒绝未列出的来源。构建使用的内容由 lock 里的提交钉住，vendor 的本地克隆提供锁定提交的对象。信任一个 vendor，仍然等于信任它的 Makefile 和脚本在构建里执行。见 `docs/zh-CN/spec/trust.md`。

## 新建项目

`lunar init [DIR]` 用编进 lunar 的模板（本仓的 `templates/project/`）写出新项目的文件：`lunar.toml`、
`trust.toml`（空）、`toolchains.toml`，以及每个 ACK 分支一个 `sources/<id>.toml`，或只写 `--source <id>`
指定的。已存在的文件绝不替换，所以在项目里 `lunar init --source android15-6.6` 只加这个源，别的不动。
不联网，不写 lock。

它写的 `lunar.toml` 里是占位的发布线，`[release] name` 取项目目录名（转小写，`uname -r` 不允许的字符换成 `-`），不指名任何 vendor，项目写上 vendor 才能加载。有索引收这些 vendor 时，用 `lunar vendor add lunar lunar-plugins` 添加。它取回并核对每个发布，信任仓库前先问，写 `trust.toml`、`lunar.lock` 和 `vendor` 条目（[cli.md](../cli.md#添加-vendor)），以后用 `lunar vendor update`、`lunar vendor remove` 改。否则写 `vendor` 条目
（文件里有一份注释），用 `lunar trust add <url> --features` 信任它的 URL（vendor `lunar` 往内核构建里放代码，要 `features = true`），再跑 `lunar vendor lock`。然后跑 `lunar doctor`。
模板里源和工具链的 URL 在各自的角色里不用信任（[docs/zh-CN/spec/trust.md](../spec/trust.md)）。

此后这些文件归项目，加载项目绝不回落到 lunar 的模板。profile 或板级用的源没有 `sources/<id>.toml`
时报 `config.source_missing`，项目没有 `toolchains.toml` 时报 `config.toolchains_missing`。项目不同的地方
（vendor 符号列表、钉死的 clang）像改别的文件一样改。

`lunar sources diff` 把项目的源和 `toolchains.toml` 同 `lunar.lock [lunar]` 钉的 lunar 的模板逐键对比，
所以 `lunar lock --tool` 之后它会显示新 lunar 的模板改了什么。`lunar sources diff --apply` 写入模板的值，
或只写 `--key` 指定的键（比如想保留项目特意钉的 clang）。它保留项目自己的键、数组项、模板是别的类型
而项目是表的键和注释，改动留给 git 审阅（[spec/commands.md](../spec/commands.md)）。

## lunar.toml

`[general]`、`[container]`、`[ak3]`、`[ccache]`、`[qemu]` 整节和其中每个键都可以不写：lunar 的默认值就是下面的值（默认值搬进工具时本仓的值），项目只写不同的。默认值跟 lunar 版本走。源和工具链位置没有默认值，由项目自己写（[新建项目](#新建项目)）。`[policy]` 也可以不写，但它的默认值不是本仓的值：放宽保护的策略一律默认关，项目要用就自己打开（[删除受保护导出列表](kmi.md#删除受保护导出列表)）。`vendor`、`external`、`[allow]`、`[release]` 是项目自己的。`lunar config show --resolved` 列出每个值和来源（`default`、`lunar.toml`、`environment` 即 `LUNAR_HOME`、`command line` 即 `--home` 和 `--runner`）。

```toml
[general]
# LUNAR_HOME 默认值，相对于项目根
home = ".lunar"
# make -j：数字、"half"、"all"（0 也算 all）或 "auto"（CI=true / GITHUB_ACTIONS=true 时用全部核心，否则用一半，至少 1）；--jobs 同样写法
jobs = "auto"
# auto | container | host（build.md「隔离的构建环境」）
runner = "auto"
# 两个生成器开关（原来在 [vendor] 表里），默认 false：
# generate_modinfo 追加 feature 和 origin 标签和 C 模块源码没写的 MODULE_* 行（features.md「模块信息」）；subsystem_menus 把 lunar/Kconfig 按子系统分菜单
generate_modinfo = true

[container]
# auto | podman | docker
engine = "auto"
# 镜像名；完整引用是 localhost/<image>:<Containerfile 的 sha256 前 12 位>
image = "lunar-build-env"
# overlay | vfs，容器存储驱动；overlay 不可用时改 vfs（慢、占空间）
storage_driver = "overlay"

[ak3]
# 分支、tag 或 40 位 commit；`lunar ak3 fetch` 解析成 commit 写进 lunar.lock 的 [ak3]（packaging.md「AnyKernel3 打包」）
ref = "master"
repo = "https://github.com/osm0sis/AnyKernel3"

[policy]
# profile 构建删除受保护导出列表（kmi.md「删除受保护导出列表」）；lunar 默认 false
remove_protected_exports = true

[ccache]
enabled = true
# 每个（源，工具链）缓存目录的上限
max_size = "5G"

[qemu]
# `lunar build` 结束时用 QEMU 启动新的 Image（validation.md「QEMU」）；默认 true，可省略；`--no-qemu` 只关这一次
boot_after_build = true
# .deb 的 sha256，与 trixie 的 Packages 索引一致；下载后必须匹配（validation.md「QEMU」）
busybox_sha256 = "c833be48abfa16bc19c4966ec93e289ff1ce5d2f1476cad3a57bd105378cd15c"
# busybox-static 1:1.37.0-6+b9（trixie，arm64）；snapshot.debian.org 的地址是永久的，deb.debian.org 的 pool 会删旧版本
busybox_url = "https://snapshot.debian.org/file/6d31276d7d9ae8fd1fd27b9b368bef89e7677d62"

# vendor 仓库去哪取（vendor 里有什么由它根目录的 vendor.toml 说，docs/en/spec/vendor.md）。
# 旧格式的 [vendor] 表报 config.vendor_table。
# lunar 放特性；带 ref 的条目是放模块组的源码仓库，按 ref 每个 KMI 分支锁定一次（{branch} 是 KMI 分支）；
# 其他不带 ref 的条目是没有特性的 vendor（只带插件），锁在本地克隆 main 的一个提交上；
# 不带 ref 的条目可写 tag = "<发布 tag>"，改锁本地克隆里这个 tag 剥到的提交
# local：本地克隆，相对项目根，`lunar vendor lock` 和默认构建都读它；url 记进 lunar.lock
vendor = [
  {
    id = "lunar",
    local = "../lunarkernel_vendor_oss",
    url = "https://github.com/Lunation-Studio/lunarkernel_vendor_oss",
  },
  {
    id = "lunar-plugins",
    local = "../lunarkernel_plugins_oss",
    url = "https://github.com/Lunation-Studio/lunarkernel_plugins_oss",
  },
]

# 可省略。机型数据仓：原厂模块集的元数据，归档由 `lunar devices fetch` 下载导入；
# `lunar devices lock` 把 ref 的提交记进 lunar.lock（docs/zh-CN/spec/devices.md）
devices = [
  {
    ref = "main",
    url = "https://git.example.com/device-data",
  },
]

# 可省略。官方索引（`lunar`）之后再搜的索引仓库，按这个顺序。
# name：小写字母、数字和 -，不重复，不是 "lunar"。url：https，不是官方索引，只列一次；
# 每个都要在 trust.toml 里有条目（docs/zh-CN/spec/index.md「读取索引」）
index = [
  {
    name = "example",
    url = "https://git.example.com/lunar-index",
  },
]

# 可省略
[plugins]
# 插件搜索目录，相对项目根；默认就是这个值，不存在的目录跳过（plugins.md「构建链插件」）
paths = ["plugins"]

# 可选。所有构建这个项目的人看到的发现级别（下面的 [lints]）
[lints]
W-DESC = "allow"
W-EXPR = "warn"
notes = "allow"

[release]
# 必填。产品名：频道模板的 `{name}`、`uname = "lunar"` 的 `-<name>` 和构建用户（KBUILD_BUILD_USER）。
# `lunar init` 写目录名
name = "lunar"

# 可选。不写时为 stable、beta（"{name}-<频道>-{yymmdd}.{n}-g{commit}"）和 nightly（versions.md「内核版本串（uname -r）」）
channels = {
  nightly = {
    uname = "{name}-nightly-{yy}w{ww}{x}-g{commit}",
  },
  nova = {
    external = true,
    uname = "{name}-nova-{yymmdd}.{n}-g{commit}",
  },
}

gki = {
  package_prefix = "LunarKernel-GKI",
  public_repo = "Lunation-Studio/lunarkernel_gki_oss",
}

ogki = {
  install_warning = "仅适用于一加/OPPO/realme 的 ogki 设备，刷到普通 GKI 设备会损坏 f2fs 数据，之后只能用 ogki 内核",
  package_prefix = "LunarKernel-OGKI",
  public_repo = "Lunation-Studio/lunarkernel_ogki_oss",
}
```

`[tool]` 可省略。`url` 指定本项目所钉 lunar 的 build 仓，给 fork 用，必须是可接受的仓库 URL。`lunar lock --tool` 把它写进 `lunar.lock` 的 `[lunar] url`，此后以锁文件写的仓库为准。只有锁文件没有钉 lunar 时，`lunar tool install` 才从 `[tool] url` 编译。lunar 自己以外的 build 仓要在 `trust.toml` 里设 `plugins = "host"`。见[来源信任](../spec/trust.md)。

`[tool] local` 是本地 build 仓克隆目录的可选路径，相对项目根目录。命令插件读取 `lunar` 来源时，它提供锁定的提交。用 `--lunar-dir` 可以提供工作树。见[命令插件](plugins.md#命令插件)。

### [lints]

可选的 `[lints]` 表为所有构建这个项目的人设定发现的级别。每个键是一个码（`W-DESC`）、`lints`（所有 lint）或 `notes`（所有提示），每个值是 `"allow"`（隐藏）、`"warn"`（按警告报告）或 `"deny"`（按错误报告）。

- lint 默认是错误，`"warn"` 把它降为警告，`"allow"` 把它隐藏。
- 警告仍是警告，`"deny"` 把它升为错误。对警告写 `"allow"` 会被拒绝。
- 提示可以隐藏（`"allow"`）或升级（`"warn"` 或 `"deny"`）。
- `error` 类的码不接受调整。写了不存在的码、`error` 类的码，或所在类别不接受的值，报 `config.invalid`。
- 表内具体的码优先于 `lints` 或 `notes`。`LUNAR_WARN` 和 `LUNAR_ALLOW` 优先于这张表，`--warn` 和 `--allow` 优先于两者。
- `lunar check --all --strict`，以及环境变量 `CI` 设成了空、`0`、`false` 以外的值时，不管表里怎么写，每个 lint 都是错误。

每个码的类别见 [errors.md](../spec/errors.md)，`lunar explain <code> --kind code` 显示当前级别。
