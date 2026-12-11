# 概览

英文原文：[overview.md](../../en/guide/overview.md)，两者不一致时以英文版为准。

这一篇讲 `lunar` 能构建什么、一次构建是怎么跑完的，以及几个仓库各管什么。

## 目标与非目标

目标：
- 优先照顾 agent：主要使用者是无人值守的 AI agent。要取舍时，先保证输出格式稳定，再考虑手动用起来顺不顺手。输出和退出码都是对外接口，改动时要像改 ABI 一样谨慎；给人看的输出也保留。
- 一条命令批量构建多个内核源，产出 AnyKernel3（AK3）刷机包。先支持 6 条 ACK 分支（android12-5.10、android13-5.15、android14-6.1、android15-6.6、android16-6.12、android17-6.18），以及一加 / OPPO / realme 的 ogki 内核。
- gki 和 ogki 是两条独立的发布线（[发布线：gki 和 ogki](#发布线gki-和-ogki)），绝不混在一起发。
- 自定义特性只维护一份源码，由各个特性声明自己支持哪些分支。特性可以编成内建，也可以编成树外模块（`.ko`，[模块形态](../reference/build.md#模块形态)）。开机时加载的刷机模块包（Magisk）以后再做。
- 源码、分支、工具链和 KMI 都写在配置文件里，代码里不写死。
- 工具链和构建环境完全隔离：下载、缓存和产物都放在同一个目录下，不装系统包，不改全局配置，也不写 `/tmp`。
- 每次构建都会自动做 KMI 检查，再用静态检查和 QEMU 验证两件事：内核能不能启动，从真机提取的厂商模块能不能加载。
- 本地和 GitHub Actions 用的是同一套命令，构建工具提供命令行接口。
- 发布流程自动化。公开仓库只由发布流程写入，不会带出内部的开发流程。

非目标
- 不用 Kleaf / Bazel 构建（原因见[构建细节](../reference/build.md#构建细节)）。
- 不生成 boot.img，只出 AK3 包。
- 一般不编译厂商模块。设备继续用固件自带的模块，我们只验证它们能在我们的内核上加载（[验证](../reference/validation.md)）。例外是板级层 `module_groups` 选中的模块组（[板级分层](../reference/boards.md)）：vendor 仓里的组（[厂商模块组（`module_groups`）](../reference/build.md#厂商模块组module_groups)，目前是 aurora android14-6.1 的 WLAN）由 lunar 编译，源码仓里的组由读取 `lunar profile show --resolved` 的脚本编译。vendor 仓里的组由 lunar 从开源树编出来，用本次构建的密钥签名，再由该 vendor 的 embed 插件对照设备的原厂模块检查后编进 Image；只刷 boot 时，由 `core/module_swap` 替换掉原厂镜像里的模块。没有 `device` 的 profile 不受影响。
- 刷机脚本不识别设备（[AnyKernel3 打包](../reference/packaging.md)）。
- QEMU 通过不代表真机一定能开机（[局限](../reference/validation.md#局限)）。

## 总体流程

```
配置（sources / toolchains / profiles / features）
   │  resolve：tag 或 manifest → commit，工具链版本 → 下载地址，写入 lunar.lock
   ▼
fetch：浅拉源码（ACK 单仓库，或 ogki 的多个仓库）；下载并校验工具链      ← 只有这一步联网
   ▼
prepare：建一次性工作树 → 处理软链接（ogki）→ 删除受保护导出列表
         → 打补丁（lunar 钩子、特性、profile）→ 接入特性
   ▼
configure：gki_defconfig + 配置片段（含版本串）→ 断言每个要求的选项都生效
   ▼
build：make Image（隔离环境，断网，固定路径，ccache）
   ▼
KMI 关卡：与同一源码、同一工具链的原版构建对比 vmlinux.symvers + 厂商符号表覆盖检查
   ▼
package：生成 AK3 刷机包
   ▼
verify：静态检查真机模块 → QEMU 启动 → QEMU 里加载真机模块
   ▼
report：report.json + 人看的摘要（CLI 打印，Actions 上传）
```

发布时，在 prepare 之后把工作树打成源码快照，再从这份快照构建。

## 发布线：gki 和 ogki

| | gki | ogki |
| --- | --- | --- |
| 源码 | ACK（android.googlesource.com/kernel/common） | OnePlusOSS 官方仓库（[ogki 源码](../reference/sources.md#ogki-源码)） |
| 适用设备 | 符合 GKI 的设备 | 一加 / OPPO / realme 用 ogki 内核的设备 |
| 包名前缀 | `LunarKernel-GKI` | `LunarKernel-OGKI` |
| 公开仓库 | `lunarkernel_gki_oss` | `lunarkernel_ogki_oss` |

- 两条线分开发版：版本号、更新日志、Release 页面和公开仓库都各用各的，同一次发布里不会同时有两种包。
- 每个源都必须声明 `flavor = "gki"` 或 `"ogki"`。profile 继承源的 flavor；profile 里写了 `flavor`，就必须和源一致，否则算配置错误。
- 两个公开仓库都等到对应的线第一次公开发布时再创建。两条线的树外模块共用一个公开快照仓库 `lunarkernel_vendor_oss`。
- KMI 基线和模块集也按线分开：ogki 的基线来自 ogki 树自己的原版构建，ogki 的模块集只用来验证 ogki 的构建。
- 防止刷错：刷机脚本不识别设备，只靠包名和提示区分。ogki 包名以 `LunarKernel-OGKI-` 开头，安装时第一行打印警告（`lunar.toml` 的 `[release.ogki] install_warning`）："仅适用于一加/OPPO/realme 的 ogki 设备，刷到普通 GKI 设备会损坏 f2fs 数据，之后只能用 ogki 内核"。
- 可选（默认不开）：在品牌不是 OnePlus / OPPO / realme 的设备上，ogki 包直接中止安装（[AnyKernel3 打包](../reference/packaging.md)）。

## 仓库与目录

### 仓库


| 仓库 | 可见性 | 内容 |
| --- | --- | --- |
| `lunarkernel_build_oss` | 公开 | 本仓库：Rust 工具，以及编进工具的默认值和模板 |
| `lunarkernel_vendor_oss` | 公开 | 树外模块：公开的特性、lunar 钩子和各源码树的补丁 |
| `lunarkernel_plugins_oss` | 公开 | 官方插件 `device-bench` |
| `lunarkernel_gki_oss` | 公开（首次发布时创建） | gki 线的源码快照和 Release |
| `lunarkernel_ogki_oss` | 公开（首次发布时创建） | ogki 线的源码快照和 Release |

维护者自己的项目、设备数据仓库（从原厂固件里提取的模块集）和改过的厂商开源组件仓库不公开。

把 `lunarkernel_build_oss` 和 `lunarkernel_vendor_oss` 克隆到同一个父目录下，再用 `lunar init` 在旁边建一个你自己的 `my-project` 目录（[快速上手](getting-started.md)）。lunar 用 `--project` 指定项目，不指定时从当前目录往上找。在本仓库里运行会报 `project.not_found`。`LUNAR_HOME` 默认是项目下的 `.lunar/`（[运行时目录 LUNAR_HOME](../reference/project.md#运行时目录-lunar_home)）。
