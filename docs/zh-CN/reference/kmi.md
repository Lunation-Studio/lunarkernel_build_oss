# KMI 检查

英文原文：[kmi.md](../../en/reference/kmi.md)，两者不一致时以英文版为准。

KMI 关卡、受保护导出列表与强制加载。

## KMI 关卡

0. **官方参照**：树里的 STG（路径取自 `[kmi] stg`，缺省 `android/abi_gki_aarch64.stg`，6.12 是 `gki/aarch64/abi.stg`；protobuf 文本格式）里每个导出符号有一个 `elf_symbol { name: "…" crc: 0x… }` 块（android14-6.1 的 `2025-06_r17` 有 8466 个），是官方的 CRC。构建结束后用它对照我们的 symvers：两边都有但 CRC 不同 = **失败**（`mismatch`）；STG 里有、vmlinux 没导出 = 只列出（`missing`，多半由 GKI 自带模块导出，也有 `ANDROID_GKI_*` 这类占位符号）。基线构建结束时只做这一项；这份 STG 在构建时复制进 dist / 基线目录，之后 `lunar kmi check` 不再需要源码树。对 ogki 源，树里的 STG 就是 ogki 自己的。
   - **特性声明的 CRC**：特性在 `manifest.toml` 的 `[kmi] crc_overrides` 里写 `符号 = { crc, reason, expires, ... }`（带豁免条目的字段，docs/zh-CN/spec/allow.md），表示这个导出的 CRC 是有意和官方不同的（例如原厂模块需要带额外参数的符号）。官方对照对这个符号只认声明的值：构建导出的 CRC 必须正好等于它，否则失败（没导出也失败）；等于时不算 `mismatch`，记进 `kmi.json` 的 `official.overridden`（符号、官方值、构建值、特性名），CLI 逐条列出。两个特性声明同一个符号是配置错误，构建开始前就报。过期的声明不再生效，回到官方 CRC。构建当天还生效的声明记进 `build.json` 的 `features[].crc_overrides`，`lunar kmi check` 从那里读回。基线对比和厂商符号表检查不受影响。
   - **特性的 binds**：对在 `build.json` 里记了 `[boot] binds` 的每个特性（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)），拿这些 ID 和它 `.ko`（`build.json` 的 `modules`）或 `modules.builtin.modinfo` 里它内建代码的 OF、I2C、SPI alias 比。alias 没写进 `binds` 是 `E-BIND` 错误，记入 `kmi.json` 的 `failures`，`lunar build` 也打印，并让检查失败。ID 没有 alias 记成 `notes` 里的一行 `N-BIND`：设备只按载入列表加载这个模块。`lunar kmi check` 同样重新计算。比不了的（没记模块、`.ko` 或 `modules` 记录读不了、没有 `modules.builtin.modinfo`、内核不记内建代码的 `of:` alias）记成 `notes` 里的一行 `N-UNCHECKED`。
1. 对每个（tag，工具链）先构建一次原版（纯 `gki_defconfig`，不打任何补丁、不接入特性、不改版本串；删受保护导出列表不影响导出符号，所以基线不删），把 `vmlinux.symvers`、`.config`、`build.json`、`kmi.json` 存进 `cache/baselines/<tag>/<工具链哈希前 12 位>/`（`lunar baseline`，已有则跳过，`--force` 重建）。只构建一次，之后复用。目录名不含 `make_vars`，但它们会改变 CRC 和 Rust 符号哈希（例如 `KBUILD_GENDWARFKSYMS_STABLE`、`RUSTC_FORCE_RUSTC_VERSION`），所以 `build.json` 记录 `make_vars`，复用前和源配置比对，不同就当作过期自动重建；没有这个字段的旧基线照常复用。ogki 源的基线来自 ogki 树自己。
2. profile 构建完，与基线对比 `vmlinux.symvers`：CRC 变化、符号消失、导出类型变化（GPL / 非 GPL）→ 失败；新增 → 列出来，不失败。
3. 厂商符号表覆盖检查：`[kmi] symbol_lists` 里的符号应该仍然导出。只编 Image 时，符号表里个别符号由 GKI 自带模块（system_dlkm）导出、不在 vmlinux 里，所以这类只列出、不算失败（`lunar build` 的 `kmi.json` 里每个文件的 `listed` / `missing`）。
   - 符号表文件的格式：以两个空格开头、后跟标识符的行，取第一个词。
   - 对比基线时还检查导出类型（GPL / 非 GPL）。
   - 退出码：官方 CRC 不符、基线对比失败或模块检查失败 → 2；写入 `kmi.json`。`lunar kmi check <build-id> [--baseline <dir>]` 对已有产物重做同样的检查。`kmi.json` 的错误在 `failures`，警告在 `warnings`，提示在 `notes`；被 `--allow`、`LUNAR_ALLOW` 或 `[lints]` 隐藏的发现计入 `suppressed`（每个被隐藏的码和它的数量；没有隐藏时省略）。这些都是一行文字（`<码> <级别> ...`），不是对象。模块构建和 binds 检查里错误级别的发现（`E-STOCK-SYMBOL`、`E-BIND`）也记入 `failures`，所以它们让检查失败，不产出包。`lunar kmi check` 从 `build.json` 的 `warnings` 读回模块构建的错误级别发现。
4. **模块检查**（`dist/<id>/modules/*.ko` 存在时自动运行，模块用 `object` crate 解析 ELF；`kmi.json` 的 `modules` 数组，每个模块一项）：
   - 读取：未定义的全局非弱符号；`__versions` 节（6.1 的布局：每项 64 字节，8 字节小端 CRC 加 56 字节名字）；`.modinfo`（`name`、`vermagic`、`depends`）；文件尾是否有 `~Module signature appended~\n`；模块自己导出的符号（`__ksymtab_<名>` 和绝对符号 `__crc_<名>`）。
   - **失败（退出码 2）**：有未定义符号既不由本次构建的 `vmlinux.symvers` 导出、也不由同一次构建的另一个模块导出；`__versions` 里有 CRC 和本次构建（或另一个模块）的不一致。
   - **分类**：模块用到的全部符号（未定义符号和 `__versions` 里的名字）在原版基线的 `vmlinux.symvers` 里都存在且 CRC 相同 → `gki-compatible`（以后可直接加载到原版 GKI）；有符号只在本次构建里有（例如 lunar 钩子）、或 CRC 与基线不同 → `requires-lunar`，并列出这些符号（`lunar_only`）；没有基线 → `unknown`。同一次构建的另一个模块提供的符号记在 `module_symbols`，不影响分类。
   - **只报告不失败**：vermagic 与 `kernel.release` 是否一致（`vermagic_matches_release`）；没有附加签名（写进 `notes`）。

- 6.12 起 CRC 由 gendwarfksyms 计算，文件格式不变，对比方式不变；前提是 [固定路径、前缀映射和 ccache](build.md#固定路径前缀映射和-ccache) 的固定路径和前缀映射到位。
- CRC 关卡不看 vendor hook 原型和 CFI 回调的类型。替换原厂模块时用 `lunar modules compare`（[替换件比对](validation.md#替换件比对)）核对 arm64 kCFI 的函数前缀哈希和间接调用点。静态检查只是近似：CRC 报告说明的是符号 CRC 一致，不证明 KMI 兼容。

## 受保护导出列表与强制加载

### 删除受保护导出列表

如果不删 `android/abi_gki_protected_exports_*`，从原厂 system_dlkm 加载 Google 签名 GKI 模块的设备上 WiFi 会失效。本项目的配置对所有 profile 启用这一步，包括不使用强制加载的机型；lunar 自身默认关闭（见下）。

- 原因：未签名模块不能导出受保护列表里的符号（`kernel/module/gki_module.c`）。我们自己编的内核签名密钥和 Google 的不同，设备上原厂 system_dlkm 里 Google 签名的 GKI 模块在我们的内核上验签失败，内核都会当成未签名模块；开了强制加载时，内核更是把所有模块都当成未签名（[强制加载（unsafe 键 force_module_load）](#强制加载unsafe-键-force_module_load)）。于是依赖这些导出的 WiFi 等驱动加载失败。
- 实现：prepare 阶段删除（或清空）源配置 `[layout] protected_exports` 列出的文件；源没有配置就跳过。
- 各分支的情况（机制细节未验证）：
  - 6.1、6.6：有 `android/abi_gki_protected_exports_aarch64`，defconfig 开了 `MODULE_SIG_PROTECT`；6.1 的 ogki 树也有；
  - 5.15：defconfig 开了 `MODULE_SIG_PROTECT`，但没有受保护导出列表，只有 `android/abi_gki_modules_protected`（受保护模块列表），5.15 上的保护方式和是否影响我们未验证；
  - 5.10：两者都没有；
  - 6.12、6.18：defconfig 没有 `MODULE_SIG_PROTECT`，`kernel/module/` 下也没有 `gki_module.c`，没有受保护导出列表文件，`android/` 目录都不存在。6.12 里只剩 `scripts/mod/modpost.c` 的 `--protected-modules-list` 选项（由 Bazel 构建传入 `protected_module_names`，用 make 构建不会传，也就不会生成受保护导出）。6.18 未验证。源配置不写 `protected_exports`，`verify static` 对这类构建报告"该分支没有受保护导出列表"。
- 配置：lunar 默认 `[policy] remove_protected_exports = false`，不写 `[policy]` 的项目保留这份列表；我们的配置仓写了 `true`，本项目的 profile 构建都会删。
- 实现：`lunar build` 在挂载前删除 `[layout] protected_exports` 列出的文件并记入 `build.json` 的 `deleted_files`；原版基线构建不删（[KMI 关卡](#kmi-关卡)）。6.1 的 `kernel/module/Makefile` 用 `$(wildcard …)` 引用这个文件，`scripts/gen_gki_modules_headers.sh` 在文件缺失时仍生成合法的头文件。删除列表后，导出符号和 CRC 与基线一致。

### 强制加载（unsafe 键 force_module_load）

6.1 的强制加载补丁和配置一起控制厂商模块的加载。

1. `kernel/module/main.c` 的 `load_module()` 开头无条件加上 `MODULE_INIT_IGNORE_MODVERSIONS | MODULE_INIT_IGNORE_VERMAGIC`，跳过 CRC 和 vermagic 检查；
2. `CONFIG_MODULE_FORCE_LOAD=y`：不开的话 `try_to_force_load()` 直接返回错误，第 1 条白改；
3. 受保护导出列表：`kernel/module/signing.c` 把带上述 flag 的模块都当作"被改动过"，签名不再生效，于是**所有模块都成了未签名模块**；而未签名模块不能导出受保护列表里的符号。这一条已由 [删除受保护导出列表](#删除受保护导出列表) 对所有构建统一处理。

新工具里的做法：
- 做成 unsafe 键 `force_module_load`（[Unsafe 键](plugins.md#unsafe-键)）。在 `lunarkernel_vendor_oss` 里，只含键的插件 `plugins/force-module-load` 注册这个键，特性 `core/force_module_load` 是它的内核一半，只支持 android14-6.1。特性的 `manifest.toml` 里有补丁、`[preset] MODULE_FORCE_LOAD = "y"` 和标记：

  ```toml
  [unsafe]
  effects = [
    "module_versions_ignored",
    "module_signatures_invalid",
  ]
  key = "force_module_load"
  ```

  插件的 `plugin.toml` 注册 `"unsafe.force_module_load"`：后缀 `forceload`、同样两个效果、`selects` 里是这个特性、两行安装器横幅、`doc = "README.md"`。只有这个键能选中这个特性：profile、板级层或别的特性的 `requires` 点名 `core/force_module_load` 都报 `E-UNSAFE-DIRECT`。键开着时，构建把这个特性加在所有特性的最后；特性声明了 `after = ["core/blocklist"]`，所以构建先打黑名单补丁。特性的补丁在 profile 的 `patches` 之前。预设把 `MODULE_FORCE_LOAD=y` 并入断言过的配置片段，最终 `.config` 在键开着时必须有 `CONFIG_MODULE_FORCE_LOAD=y`，键没开时不能有（`E-UNSAFE-CONFIG`）。版本串和包名加 `-forceload` 后缀，`build.json` 的 `unsafe`、`unsafe_effects` 和 `unsafe_keys` 记录这个键，构建开头打印 `WARNING`，结尾的 `warnings` 里再列一次。KMI 检查和模块检查照常运行。
- 补丁（git format-patch 格式，`Signed-off-by: Cloud_Yun`）按 `2025-06_r17` 的 `kernel/module/main.c` 生成：在 `load_module()` 开头 `flags |= MODULE_INIT_IGNORE_MODVERSIONS;` 和 `flags |= MODULE_INIT_IGNORE_VERMAGIC;`，和 legacy 里的调试改动一致。
- 只有 profile 里显式写 `[unsafe] force_module_load = true` 才启用。默认和通用 profile 永远不带；包名和版本串都追加 `-forceload`（写了 `uname = { stock = ... }` 的 profile 不能启用它）；`build.json` 和 AK3 安装器都要标出来，安装器打印 `WARNING: unsafe option force_module_load is enabled.` 和插件的两行横幅。
- 后果要写进报告和发布说明：内核带 `F` 污点；CRC 和 vermagic 检查全部失效，KMI 不兼容会从"加载失败"变成"运行时崩溃"；签名验证实际上关闭。
- KMI 关卡照常执行。这几件事都不改导出符号和结构体，启用这个选项后仍通过 KMI 关卡：导出符号和 CRC 与基线一致。
