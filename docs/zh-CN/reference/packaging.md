# AnyKernel3 打包

英文原文：[packaging.md](../../en/reference/packaging.md)，两者不一致时以英文版为准。

`lunar` 怎么把构建打成 AnyKernel3（AK3）刷机包。

## 上游与固定

- 项目使用官方 osm0sis 上游，不用 fork。`lunar.toml` 的 `[ak3]`：`repo = "https://github.com/osm0sis/AnyKernel3"`、`ref = "master"`（分支名，也可以写 tag 或 40 位 commit）。
- `lunar ak3 fetch [--update]`：
  - 没有 `--update` 且 `lunar.lock` 的 `[ak3]`（`repo`、`ref`、`commit`、`content_sha256`）与 `lunar.toml` 一致时直接用锁里的 commit，不联网解析；否则 `git ls-remote` 解析 `ref`（分支用 `refs/heads/<ref>`）；
  - 目标 `cache/ak3/<commit 前 12 位>/` 不存在时：`git init` + `git fetch --depth=1 <repo> <commit>` + `checkout`，核对 HEAD 等于 commit，删掉 `.git`，算内容哈希（同 `lunar toolchain fetch` 的 `tree_hash`：路径、可执行位、文件哈希），改名并设为只读；
  - 已存在时重新算内容哈希；commit 与锁相同而哈希不同就报错（提示删除目录重取），不悄悄用；
  - 写 `lunar.lock`：`[ak3] repo / ref / commit / content_sha256`。
- 打包前（`lunar package`、`lunar build` 开头）都做一次"锁里有就复用、缺就取"的 `ensure`，并再校验内容哈希。`lunar build` 在编译之前就取 AK3、检查 `image`，缺东西不会等编完才发现。

## 许可证与署名

- AK3 脚本（`anykernel.sh`、`tools/ak3-core.sh`、`META-INF/.../update-binary` 等）：版权 Chris Renshaw（osm0sis）及贡献者，**BSD 式许可（"permitted (subject to the limitations in the disclaimer below)"，三条款加专利免责）**：
  - 二进制再分发要在附带材料里复制版权声明、条件列表和免责声明 → 每个包都带上游的 `LICENSE`；上游 README 也明确写了"The LICENSE file must remain in the final zip to comply with licenses for binary redistribution and the license of the AK3 scripts"；
  - 不得用版权持有人或贡献者的名字为衍生产品背书；不授予任何专利权；
  - 我们生成的 `anykernel.sh` 是按上游模板改写的衍生物，保留上游头注释（"AnyKernel3 Ramdisk Mod Script / osm0sis @ xda-developers"），受同一份许可约束；`update-binary` 安装时自己会打印 "AnyKernel3 by osm0sis @ xda-developers"，保持原样。
- `LICENSE` 里还列了随包二进制各自的许可证：
  - `magiskboot`、`magiskpolicy`（Magisk）：GPLv3+，按它的第 6(d) 条说明是"官方未改动的编译产物"，源码在 https://github.com/topjohnwu/Magisk；
  - `busybox`：GPLv2，自编译的修改版，按第 3(b) 条给出源码地址（git.busybox.net、osm0sis/android-busybox-ndk），**但"pre-patched source tree used to build available upon request"**——预打补丁的源码不是公开的，要靠向上游索取。公开发布时需要在发布说明里写明这一点和 AK3 commit；
  - `lptools_static`、`fec`、`snapshotupdater_static`：Apache 2.0；`httools_static`：MIT。
- 内核本身是 GPLv2。zip 里的内核和这些工具只是并排分发（mere aggregation），互不构成衍生。
- 我们的包里**保留 `LICENSE`**；**不放 `README.md`**（上游自己的打包命令也排除它，署名和许可都不依赖它）、`.git*` 和 `.github/`。

## 生成的 anykernel.sh

模板照上游的 `anykernel.sh`：保留头注释、`properties() { '...'; }` 块、`BLOCK` 等变量块和 `. tools/ak3-core.sh;`（上游标注 DO NOT REMOVE）。GKI 设备只替换 boot 里的内核，所以用上游 README 的"OG AK"方式：`split_boot` 只拆镜像、不解包 ramdisk，`flash_boot` 只重打包、不动 ramdisk。上游示例里 vendor_kernel_boot 也是这样写的。不用任何自己发明的 AK3 函数。

- 属性：`kernel.string=<[package.ak3] kernel_string> <版本>`、`do.devicecheck=0`、`do.modules=0`、`do.systemless=0`、`do.cleanup=1`、`do.cleanuponabort=0`，`device.name1..5`、`supported.*` 留空；
- 变量：`BLOCK=boot`、`IS_SLOT_DEVICE=auto`、`RAMDISK_COMPRESSION=auto`、`PATCH_VBMETA_FLAG=auto`；
- 安装输出（`ui_print`，放在 `. tools/ak3-core.sh;` 之后，因为 `ui_print` 由它提供；上游 `update-binary` 会先打印 `kernel.string` 和自己的署名）：
  1. ogki 包：`[release.ogki] install_warning` 打在最前面（折成单行），后面一个空行；
  2. `<kernel_string> <GKI|OGKI> <版本>`；`Source: <源 id>`；`Kernel release: <uname -r>`；
  3. 构建的每个 unsafe 键，按键名顺序：一个空行和 `WARNING: unsafe option <键> is enabled.`，再打印注册这个键的插件写的横幅行（最多 3 行，每行最多 60 个可打印 ASCII 字符，[Unsafe 键](plugins.md#unsafe-键)）。`force_module_load` 的横幅是 `Modversions and vermagic checks are disabled.` 和 `Use this build only on devices that need it.`。lunar 在记录构建时和打包时都按这些上限检查横幅，并拒绝旧版 lunar 写的 `build.json`；
- 字符串用 shell 单引号转义（`'` → `'\''`）；`kernel_string` 限定可打印 ASCII 且不含单引号（`properties` 块本身是单引号字符串）。
- 没有品牌检查。

## 包内容

- 上游文件，去掉：`.git*`、`.github/`、`README.md`、任何叫 `placeholder` 的文件（上游 `setup_ak` 自己也会删它们）、根目录的 `anykernel.sh`（被我们的替换）、根目录的示例内核文件（`Image*`、`zImage*`，上游目前没有）；其余原样，包括 `META-INF/`、`tools/`、`LICENSE`；
- 我们的 `anykernel.sh` 放在根目录，构建产物的 `Image` 也放在根目录（打包前核对它的 sha256 等于 `build.json` 记的值）。现在只支持 `image = "Image"`，`Image.gz`、`Image.lz4` 会报配置错误（"not supported yet"，退出码 4）。
- 文件名：`<[release.<线>] package_prefix>-<版本>-<源 id>[-<后缀>...].zip`（线取自源的 flavor；构建的每个 unsafe 键按键名顺序加一个 `-<后缀>`，`force_module_load` 是 `-forceload`），放在 `dist/<id>/`，规则见 [文件名和 tag](versions.md#文件名和-tag)。

## 可复现

同样的输入得到逐字节相同的 zip：
- 条目按路径字节序排序，只放文件（不放目录条目）；
- 时间戳取 `build.json` 的 `source_date_epoch`（源 commit 的提交时间，也是 `SOURCE_DATE_EPOCH`），转成 UTC 的 DOS 时间（2 秒精度，早于 1980 年按 1980-01-01 处理）；
- 权限固定：上游里有可执行位的文件（`tools/*` 的二进制和脚本、`update-binary`）和我们的 `anykernel.sh` 为 0755，其余 0644。不写 uid/gid、扩展时间戳等额外字段（zip 的 Unix 属性只含权限）；
- deflate，固定压缩级别 9，`zip` 9.9.0（只开 `deflate-flate2-zlib-rs`，是纯 Rust 实现。`zip` 9.9 要求 Rust 1.89。固定 `=9.9.0`，升级要专门改，9.0.5 以前的版本有已知安全公告）；
- zip 注释只用 `build.json` 里已记录的信息（包括构建时的 lunar 提交，不取当前提交），所以之后重打包（`lunar package <build-id>`）得到同一个文件；
- 同一 `build-id` 重新打包：内容相同就不动，不同要加 `--force`。

zip 注释（纯 ASCII，`unzip -z` 查看）每行一项：`<kernel_string> <GKI|OGKI> <版本>`、`line`、`version`、`source`、`profile`、`tag (<完整 commit>)`、`kernel release`、`features`（带模式）、`unsafe`、`toolchain: clang <版本>`、`vendor`（lunar 的锁定 commit；有特性的仓库来自工作树时是 `dirty (working tree on <HEAD>)`，lunar 以外的仓库加 `of <id>`：`dirty (working tree of <id> on <HEAD>)`）、`ak3`（commit）、`lunar`（提交前 8 位，工作树有改动加 `-dirty`）。

## 命令与记录

- `lunar package <build-id> [--force]`：对 `dist/<id>/` 打包。读 Image 之前，它像 `lunar verify` 一样检查 `build.json` 的 scan 记录（[scan 阶段](plugins.md#scan-阶段)）：来自 vendor 却没有这条记录、记录不自洽、漏了运行时提供者或和 vendor 记录对不上的构建不打包，没有 vendor 却计划了特性、选了 Rust 运行时提供者或有记录的构建不打包，vendor 记录既不是锁定状态也不是工作树状态的构建也不打包。`plugins.<插件>.inspect` 的 inspect 记录（[inspect 阶段](plugins.md#inspect-阶段)）也一样检查：scan 记录有单元而没有 inspect 记录、记录不自洽，或（锁定构建）和锁定提交上插件的关卡、贡献者对不上的构建不打包。工作树构建的包会标明 vendor 是 dirty 的。`lunar build` 在 KMI 检查通过后自动打包（profile 有 `[package.ak3]`）；KMI 检查失败不打包（`warnings` 里写明）。
- `build.json` 的 `package`：`name`、`path`、`sha256`、`size`、`ak3_commit`、`unchanged`；`lunar build` 结束时打印。
- 以后的模块形态：再出一个刷机模块 zip（Magisk 模块格式），里面放 `.ko` 和开机加载的脚本。现在只在 feature 的 `modes` 里留位置。
