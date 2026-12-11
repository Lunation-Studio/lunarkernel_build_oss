# 代码结构

英文原文：[architecture.md](../../en/contributing/architecture.md)，两者不一致时以英文版为准。

`lunar` 的 Rust 代码怎么组织。

```
crates/
  core/          配置模型与校验、常量解析、manifest 解析、远程读取、源核对、版本号、环境检查、报告与事件流；
                 以后加：锁文件、执行器、各流水线阶段、KMI、ELF 模块解析、镜像解包、QEMU 编排、打包、发布
  cli/           clap 前端，生成二进制 lunar；main.rs 只放参数定义和分发，各子命令的实现在 src/commands/<子命令>.rs
  plugin-api/    插件协议 v1 的类型（上下文、结果、检查项、指标），只依赖 serde；核心和 Rust 插件共用
  style/         tombi 管不了的 TOML 风格检查和修正（二进制 lunar-style），scripts/fmt.sh 调用
  lunar-tui/     ratatui 前端（M7）
```

`crates/` 下的目录名不带 `lunar-` 前缀，包名保留（`lunar-core`、`lunar-cli`、`lunar-plugin-api`、`lunar-style`）。

`lunar-core` 的源文件按职责分在 `src/` 的子目录里（`infra/`、`source/`、`build/`、`kmi/`、`package/`、`image/`、`device/`、`qemu/`、`config/`、`ota/`），`lib.rs` 只声明这些顶层模块。下表第一列是相对 `crates/core/src/` 的路径（`mod` 指这个目录的 `mod.rs`）：

| 模块 | 内容 |
| --- | --- |
| `infra/home` | `LUNAR_HOME`；保证只往这里写 |
| `config/` | `lunar.toml`、sources、toolchains、profiles 的数据模型和校验（写了未知字段会报错，profile 与源的 flavor 必须一致） |
| `config/device` | `boards/` 的模型、读取和校验（ID 由路径推出、每层能写的键），按层合并，`device list / show`，profile 带 `device` 时构建用的合并后 profile（[板级分层](../reference/boards.md)） |
| `source/constants` | 常量文件解析：shell、Starlark、5.10 的 `CLANG_PREBUILT_BIN` 路径形式 |
| `source/manifest` | repo 格式 manifest 解析（project、path、revision、remote、linkfile） |
| `source/kconfig` | 从内核树目录或 git commit 读出全部 `Kconfig*` 里 `config`/`menuconfig` 的名字和有没有依赖 |
| `infra/remote` | 只读获取：gitiles 单文件、raw.githubusercontent.com 单文件、manifest、`git ls-remote` |
| `infra/exec` | 启动子进程，同时写日志文件、可选回显到终端、可选捕获 stdout |
| `infra/container` | podman 隔离参数与环境、镜像引用、`container build / status` |
| `infra/runner` | 执行器（容器 / host）、挂载与视图路径、规范化环境、hostbin 计划 |
| `infra/runner_check` | `runner check` 的脚本和判定 |
| `build/pipeline` | 构建流水线：工作树、签名密钥、configure 与断言、make、内存和 ccache 统计、OOM 重试、收集产物 |
| `build/mod` | `baseline` / `build` / `kmi check` 的编排：就绪检查、工具链哈希、版本串、`build.json` |
| `build/kconfig` | 配置片段和 `.config` 的解析、断言 |
| `build/relations` | 已启用特性的 requires、optional、corequires、conflicts 检查，传递依赖链，模式检查，以及补丁和模块规划共用的 requires、optional、after 稳定排序 |
| `build/show` | `profile show`：照构建的 `resolve_features` 解析特性，列出特性、配置片段行、不加载的模块和来源层 |
| `build/vendor` | `lunar vendor lock / show / list / check`；把 `lunar` 和每个没有特性的 vendor 锁在各自本地克隆的 `main` 上，检查候选锁；把特性目录从锁定 commit（`git archive`）或 `--vendor-dir` 复制到 `work/<build-id>/vendor` |
| `build/vendor_graph` | 项目的 vendor 图：特性索引里有特性的 vendor 和 `lunar.toml` 里没有特性的 vendor（在锁定提交上读），它们之间的 `features = false` 条目、环，以及它们插件的数据目录；把没有特性的 vendor 挂到用锁的命令的索引上 |
| `build/provenance` | 锁定的提交是否在 vendor 的 URL 的 `main` 分支上（`vendor lock` 对 `network` 和 `host` 插件行，`plugin run --no-sandbox`），在新建的 bare 仓里、用干净的 git 环境核对 |
| `build/manifest` | 特性三个文件的解析（`manifest.rs`、`options.rs`、`objects.rs`）、检查（`check.rs`，[特性（manifest.toml）的检查](../reference/features.md#特性manifesttoml的检查)）和生成（`render.rs`，[特性的生成（`build/manifest/render.rs`）](../reference/features.md#特性的生成buildmanifestrenderrs)） |
| `build/facts` | vendor 索引里特性的源码事实：Rust 运行时作用范围内特性的完整扫描（构建用暂存扫描），范围外的特性没有源码事实，按提供者的门面表解析门面使用，以及某种事实为什么没读到（[源码事实](../reference/plugins.md#源码事实)） |
| `build/not_loaded` | 插件 configure 钩子所报的本次构建预期不加载的模块，以及用它们的检查（本次构建产出的模块、`E-BOOT-BLOCKLIST`） |
| `build/embed` | lunar 在 embed 插件前后对模块组成员做的事：每个 DDK 产物只读一次、签名并压缩，给插件的 facts，组的解析检查，以及每个内嵌 blob 的记录（[模块替换（android14-6.1）](../reference/build.md#模块替换android14-61)） |
| `build/inspect` | 构建的对象文件检查：交给 inspect 阶段的 built 单元（特性的对象目录、模块的暂存目录、镜像）、对象格式检查、副本的 DWARF 文本，以及对插件报告的判定（按值聚合类型、hooks、slot 记录和 `[kmi] slots` 的比对、旧导出名单），沿用各关卡原来的信封（[inspect 阶段](../reference/plugins.md#inspect-阶段)） |
| `build/feature` | 特性的模型和校验、特性计划（存在、模式、分支、requires）、版本宏、生成 `lunar/Kconfig` 和 `lunar/Makefile`、顶层接入点（`Kbuild` / `Makefile`）、补丁收集与应用 |
| `kmi/mod` | symvers、STG、符号表的解析，官方 CRC / 基线 / 符号表三项检查，`kmi.json`（并调用 `modcheck`） |
| `kmi/modcheck` | 用 `object` 解析 `.ko`：未定义符号、`__versions`、`.modinfo`、签名尾、导出符号和 CRC（`__crc_*` 的绝对形式和指向 `__kcrctab` 节的形式都支持）；对照 symvers 和基线，分 `gki-compatible` / `requires-lunar` |
| `kmi/markers` | 对象文件或镜像是不是小端 arm64 ELF 文件，以及它带哪些运行时 ABI 的标记（`[inspect]` 里的段名和符号前缀） |
| `kmi/scan` | 用 lunar crate 的特性的源码检查（unsafe 预算和源码规则、内核路径、宏风格、条目顺序、`lunar_` 前缀）的判定，依据 scan 阶段给出的事实和发现；`kmi/unsafe_source` 和 `kmi/kernel_imports` 保留 lunar 自己读的部分（预算条目、FFI 边界、内核路径规则） |
| `image/lz4`、`image/compress`、`image/cpio` | lz4 legacy 块解码（自己实现）；按魔数识别并解压 gzip / lz4 legacy / 未压缩（flate2）；cpio newc 读取 |
| `image/bootimg` | boot 头 v3 / v4（内核、版本串、KMI）；vendor_boot 头 v3 / v4（ramdisk 表、解压、取模块） |
| `device/gaps` | `device gaps`：G-* 检查项，本地源树（目录或锁定 commit）的符号、hook 声明和 `git apply --check` |
| `device/hooks` | 模块集里会加载的模块（`modules.load`、构建钩子预期不加载的模块、替换件）和它们符号表里的 vendor hook；`DECLARE_HOOK`/`DECLARE_RESTRICTED_HOOK` 声明的扫描 |
| `device/modules` | `modules.load` / `modules.dep` / `modules.softdep` / `modules.blocklist` 的解析，依赖按文件名匹配 |
| `image/rootfs` | erofs / ext4 / sparse 识别；通过执行器用 `fsck.erofs` / `debugfs` 解包 |
| `device/moduleset` | `modules extract / list / show`：输入识别、system_dlkm 版本选择、`meta.toml` |
| `ota/` | `ota list / fetch`、`modules extract --ota`：HTTP Range 读取（重连、`Content-Range` 校验）、zip / ZIP64、手写 protobuf、payload manifest、REPLACE / BZ / XZ / ZSTD / ZERO / DISCARD 还原和逐级校验、`LUNAR_HOME/cache/ota/` 缓存、OTA metadata |
| `device/modarchive` | `modules pack / import`：可复现的 ustar + gzip、导入时的路径和大小检查、按 `meta.toml` 校验 |
| `device/verify` | `verify static`：三种对照来源（构建、STG、symvers）、匹配检查、模拟加载、结论、静态视图、报告 |
| `package/ak3` | `lunar ak3 fetch`：解析 `[ak3] ref`（`git ls-remote`）、浅拉到 `cache/ak3/<commit 前 12 位>/`（不留 `.git`）、内容哈希写进 `lunar.lock`、复用时重新校验 |
| `package/mod` | 从 `dist/<id>/build.json` 和 profile 生成 `anykernel.sh`、收集 zip 内容、确定性 zip（排序、固定时间戳和权限、固定压缩级别）、zip 注释、包名、`build.json` 的 `package` 记录 |
| `plugin/` | **发现和声明**<br>`discover`：`[plugins] paths`、`plugin.toml`、入口查找。<br>`vendor`：在锁定提交上读各 vendor（也含没有特性的 vendor）声明的插件，并对照 `lunar.lock` 检查。<br>`cargo`：取 vendor 的 Rust 插件的依赖并构建，`cargo_inputs`：检查这种插件的每个 Cargo 输入都在它自己的目录里。<br>`gates`：读 `plugin.toml` 的 `[gates]`。<br>`keys`：读插件在 `[keys]` 里注册的 profile 键，用项目和 vendor 的插件建出一次构建的注册表，按它检查 profile 的值，并执行 unsafe 键的契约<br>**运行**<br>`hook`：在沙箱里运行各阶段的构建钩子并检查结果。<br>`embed`：运行 embed 阶段的各轮并写生成的文件和 blob（[embed 阶段](../reference/plugins.md#embed-阶段)）。<br>`scan`、`scan_input`、`scan_record`：在沙箱里运行 scan 阶段、不跟随链接地复制它的输入（同时为上下文读每个单元的 `build.toml` 和内核类型 golden）、写并检查 `build.json` 里的记录。<br>`scan_facts` 核对回答里的源码事实（[scan 阶段](../reference/plugins.md#scan-阶段)）。<br>`inspect`、`inspect_input`、`inspect_table`、`inspect_record` 同样地运行 inspect 阶段：不跟随链接地复制 built 单元的对象文件和镜像、读 plugin.toml 或锁行的 `[inspect]` 标记、核对回答、写并检查 `build.json` 里的记录（[inspect 阶段](../reference/plugins.md#inspect-阶段)）。<br>`run`：运行目录、`context.json`、`run.log`、`result.json` 校验、`run.json`、退出码。<br>`sandbox`：`sandbox` 和 `network` 插件的 bubblewrap 命令行，并按 `LUNAR_HOME` 的受保护目录检查它的挂载。<br>[构建链插件](../reference/plugins.md) |
| `qemu/service` | `lunar qemu run`：section 和 `--file` 的检查、`qemu.json` / `qemu.log` 的路径和报告 |
| `infra/utc` | UTC 时间格式（构建标识、`KBUILD_BUILD_TIMESTAMP`） |
| `infra/clean` | `lunar clean` |
| `source/mod` | `sources check / sync / tags` |
| `source/version` | 产品版本的解析、比较、计算下一个；内核版本后缀（lunar / stock 两种，64 字符检查） |
| `infra/doctor` | 环境检查 |
| `infra/report` | 事件和结果；人看的输出与 `--json` 共用一份数据 |

先只拆这三个 crate，等边界稳定了再考虑继续拆。

- workspace 用 resolver 3、edition 2024，`rust-version = "1.89"`，只用 stable 特性；`Cargo.lock` 入库。
- 依赖：clap、serde、toml、serde_json、anyhow、thiserror、ureq（rustls）、base64、quick-xml、object（ELF 解析）、sha2、zip（固定 `=9.9.0`）、flate2（gzip 解压和打包，`default-features = false`、feature `zlib-rs`，纯 Rust，MIT OR Apache-2.0）。lz4 legacy 和 tar 自己实现，没有加依赖，也没有需要 C 库的依赖。以后的候选：xz2 / bzip2 / zstd（只在遇到那种压缩的固件时才加）、ratatui + crossterm。
- git 操作直接调用 `git` 命令（浅拉和 worktree 支持比 libgit2 完整）。
- 测试不联网：用 `tests/fixtures/` 里各源真实的常量文件、`gki_defconfig`、manifest；临时文件用 `CARGO_TARGET_TMPDIR`，不用 `/tmp`。

开发环境同样不影响全局：
- `source scripts/env.sh` 把 `CARGO_HOME` 指到仓库内的 `.cargo-home/`、`TMPDIR` 指到 `.tmp/`，依赖缓存和临时文件都不出仓库目录（两者都在 `.gitignore` 里）。
- 不放 `rust-toolchain.toml`，免得 rustup 往用户目录下载工具链。本地用已有的工具链，CI 用 stable 把关，两者的 clippy 规则有差异时以 CI 为准。
