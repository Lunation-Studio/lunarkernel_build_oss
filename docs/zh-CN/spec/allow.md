# 豁免条目（`allow/`）

状态：已开始；1.0 之前。英文原文：[allow.md](../../en/spec/allow.md)。

检查有意放行某样东西时，豁免一律写在条目文件里，不写死在代码或私有清单里。每条都写明豁免什么、为什么、到什么时候。条目过期、匹配不到任何东西，或需要重新复核时，工具会报出来。所有检查的豁免、预算、跳过清单共用这一种格式。

## 条目文件放哪

- 项目：`lunar.toml` 所在目录下的 `allow/*.toml`，给检查项目自己文件的检查用。
- 每个 vendor：这个 vendor 目录下的 `allow/*.toml`，也就是根 vendor 的仓库根目录，成员 vendor 的 `<成员目录>/allow/`（例如 `oems/xiaomi/allow/`）。一个 vendor 的条目只能指向它自己的特性和文件。`allow` 是 vendor 仓库保留的顶层目录（[vendor.md](vendor.md)）。

`lunar allow list` 和 `lunar check --all` 的 `allow` 节读项目每个有特性的仓库里各 vendor 的条目。每个仓库读它的工作树（`--vendor-dir`，每个仓库一次）或本地克隆（[commands.md](commands.md#lunar-allow-list)）。

`allow/` 目录里的每个 `*.toml` 按文件名顺序读取，其他文件忽略。约定一类检查用一个文件（`allow/unsafe.toml`、`allow/format.toml`……）。

## 条目格式

文件里有三个表数组：`allow`（每条放行一个发现）、`budget`（每条设一个数量）和 `pin`（每条为一个特性批准 KMI 门禁比对的精确值）。三者都可以省略。

```toml
allow = [
  {
    check = "protected-exports",
    expires = "never",
    item = "remove_protected_exports",
    permanent_reason = "stock vendor modules export symbols that the GKI list protects, and they are not rebuilt",
    reason = "builds delete the GKI protected exports list so that vendor modules can export the symbols it protects",
    reviewed = "2026-11-21",
    scope = "lunar.toml",
  },
]
```

| 字段 | 必填 | 含义 |
| --- | --- | --- |
| `check` | 是 | 要豁免的检查，必须是下文列出的检查之一。 |
| `scope` | 是 | 特性 ID，或相对仓库根目录的路径。只有标明的检查接受 glob。这些检查里单独一个 `**` 指持有条目的 vendor 的全部文件。 |
| `item` | 视检查 | 精确条目：符号、文件、类型。不许通配。 |
| `reason` | 是（`unsafe` 条目可以省，见下文） | 为什么要豁免，单独读也能看懂。 |
| `expires` | 是 | `"YYYY-MM-DD"`，最晚为检查当天之后 6 个月；或 `"never"`。 |
| `permanent_reason` | `never` 时必填（`unsafe` 条目可以省，见下文） | 让条目长期成立的外部约束：导入的上游代码、硬件、C ABI。带日期的条目不能写。 |
| `reviewed` | `never` 时必填 | `"YYYY-MM-DD"`，永久条目最近一次复核的日期，最多比 UTC 日期晚一天（照顾比 UTC 快的时区）。带日期的条目不能写。 |
| `value` 或 `items` | `budget`、`pin` 必填 | `budget`：数量，或「精确文件路径 → 数量」表。`pin`：只用 `items`，「精确名字 → 批准值」表（[KMI 值](#kmi-值crc-pinc-data-exportby-value-aggregate)）。`allow` 条目不许写。 |

写了未知字段会报错。日期按 UTC 日期比较。到期当天条目仍然有效。我们自己能改掉的东西写日期，不写 `never`。

永久条目何时要复核，由 `lunar.toml` 规定：

```toml
[allow]
review_after = "2026-11-21"
```

每次 LTS 换基（新增一个 KMI 分支，或某台设备迁到新分支），都要把 `review_after` 改成当天。`reviewed` 早于它的永久条目要重新核对：约束仍成立就更新 `reviewed`，否则改成带日期的条目，或者删掉。

## 读条目的检查

新增一个检查时，要把应用、核对它的条目的代码一起加进这张表。条目指向其他检查会报错，所以条目不会悄悄失效。

| `check` | 类别 | 放哪 | `scope` | `item` | 何时算未用 |
| --- | --- | --- | --- | --- | --- |
| `protected-exports` | `allow` | build | `lunar.toml` | `remove_protected_exports` | `[policy] remove_protected_exports` 关闭时。 |
| `unsafe` | `budget`，用 `items`（不收 `value`） | vendor | 特性 ID | 无 | 特性不存在；`items` 里指不到特性内文件的键各自算未用。 |
| `macro-style` | `allow` | vendor | 特性 ID | 无 | 特性不存在，或去掉条目后该特性已符合宏写法。 |
| `raw-outside-ffi` | `budget`，用 `items`（不收 `value`），只收日期 | vendor | 特性 ID | 无 | 特性不存在；`items` 里指不到特性内文件的键各自算未用。 |
| `lunar-kernel-api` | `allow` | vendor | 提供 `rust_runtime` 的特性 | 内核路径（`kernel::…`） | lunar crate 的公开签名里不再出现这一项或它下面的路径。 |
| `imported` | `allow`，只能 `never` | vendor | 路径或 glob | 无 | 范围匹配不到文件。 |
| `fmt:all` | `allow`，只能 `never` | vendor | 路径或 glob | 无 | 范围匹配不到文件。 |
| `fmt:checkpatch` | `allow` | vendor | 路径或 glob | 无（带日期），或一个 checkpatch 类型 | 范围匹配不到文件；不带 item 时范围内文件都已通过 checkpatch；带 item 时 checkpatch 在范围内已不报该类型。 |
| `fmt:clang-format`、`fmt:rustfmt`、`fmt:toml`、`fmt:header-stub`、`fmt:c-extern`、`fmt:include-path`、`fmt:include-guard` | `allow`，只能带日期 | vendor | 路径或 glob | 无 | 范围匹配不到该检查读的文件，或范围内文件都已通过。 |
| `fmt:doc-lang` | `allow`，只能 `never` | build 或 vendor | 路径或 glob | 无 | 范围匹配不到文件。 |
| `crc-pin` | `pin` | vendor | 特性 ID | 无 | 特性不存在；`items` 里特性原生函数导出的 `#[crc_pin]` 都没点到的键各自算未用；点到 `lunar::export_var!` 条目的键是 `E-KMI` 错误，提示改用 `c-data-export`。特性没有可用的导出事实时（钉扫描失败、lunar 没把特性交给插件、回答里没有它，或它的事实不可读），每个条目各报一条 `E-RUST`，说 lunar 判断不了是否在用并写明原因，从不算未用。只有声明解析不了的源码让条目不评判，因为 vendor 节会报它。 |
| `c-data-export` | `pin` | vendor | 特性 ID | 无 | 特性不存在；`items` 里 `source` 为 `.c`、又不在特性导出金样中的键各自算未用；`source` 为 `.rs`、特性里没有带 `crc_pin` 的 `lunar::export_var!` 条目声明它的键也各自算未用。没有可用的导出事实时，`.rs` 来源的条目按 `crc-pin` 条目的方式评判。 |
| `by-value-aggregate` | `pin` | vendor | 特性 ID | 无 | 特性不存在；`items` 里特性所有文件都没写到的键各自算未用。 |

### `unsafe`：源码级 unsafe 预算

构建编译所选的 Rust 特性之前，以及 `lunar check --all` 的 vendor 节对每个特性，都会做源码扫描，统计
`unsafe` 关键字、对 `unsafe_code` 的 `allow`/`expect`，以及 `no_mangle`、`export_name`、
`link_section` 属性，忽略注释和字面量。特性的每个 Rust 源文件有自己的预算：`items` 把相对特性目录的
路径映射到数量。

```toml
budget = [
  {
    check = "unsafe",
    expires = "never",
    items = {
      "ffi/mod.rs" = 12,
      "ffi/request.rs" = 22,
    },
    reviewed = "2026-11-21",
    scope = "oems/xiaomi/block/cpq",
  },
]
```

计数是金样：`lunar vendor bless` 按源码写出，改动在 diff 里审（[cli.md](../cli.md)）。理由、日期，以及没有 FFI 边界的特性的条目，都由人写。

FFI 边界是特性目录下任一深度、名为 `ffi/` 且含 `mod.rs` 的目录（crate 的 `ffi/`、模块的 `<模块>/ffi/`、共用的
`common/ffi/`）。套在边界里的 `ffi/` 属于外层，没有 `mod.rs` 的 `ffi/` 是普通目录。边界由目录推导，`build.toml`
不登记，写了 `[rust] ffi` 键就解析失败（`E-PARSE`）。代码在不在边界里本身不放行任何东西：边界里每个文件都要在条目里有自己的计数，
由人审。

- `unsafe` 条目可以省 `reason`，永久条目还可以省 `permanent_reason`。省了就取 unsafe 代码放在 FFI 边界
  里的特性的标准句：`reason` 是 "unsafe code stays in the registered ffi/ files, the boundary to the C kernel
  interfaces; every file there has its own count, files with no unsafe code included"，`permanent_reason` 是
  "the feature calls C kernel interfaces, which Rust reaches only through unsafe code"。没有 FFI 边界的特性的条目
  省了其中任一句都报 `E-ALLOW-SCHEMA`，因为标准句对它不成立。

- 没有条目的特性每个文件预算都是 0；`items` 没列的文件预算是 0。
- 有 FFI 边界的特性列出边界内每个 `.rs` 文件，计数为 0 的也列，别的不列。
  列了边界之外的文件报 `E-ALLOW-SCHEMA`，边界之外出现 unsafe 一律报 `E-BUDGET` 失败。键仍是相对特性目录的路径
  （`millet_core/ffi/mod.rs`）。没有边界的特性，条目里列了没有 `mod.rs` 的 `ffi/` 目录下的文件，就是 `E-RUST` 错误，
  所以删掉 `mod.rs` 不能把边界变回普通预算。
- 其他特性列出有 unsafe 的文件。列一个 `0` 没有意义，报 `E-ALLOW-SCHEMA`。
- 每个 `unsafe` 块和 `unsafe impl` 都要有紧邻的 `// SAFETY:` 注释，所有特性都一样（`E-RUST`）。
- 特性可以通过 `[rust.bindgen]` 的 `allowlist_file` 从自己的 C 头文件生成声明。
  bindgen 读有 Rust 源码的特性的 `ffi/bindings.h`。它声明的内核函数和变量，取自 Rust 源码里经引入 bindgen 输出的模块用到的名字
  （`generated::<名字>`），`functions` 和 `vars` 只列这个扫描看不到的名字。构建会加入由 C 定义、供 Rust 调用的对象胶水辅助函数、回调封装和跟踪桥接函数名。
  间接调用封装必须显式选取。bindgen 的输入必须包含对应的 C 原型。只供 C 使用的声明要排除在名单之外。生成的声明放在 FFI 边界里，特性源码中的
  unsafe 调用点仍在这里计数。
- `include!` 和 `#[path]` 只能指向特性内的 `.rs` 文件，以保证每一行计数都能扫描到。只有 `rust_runtime` 提供者
  （lunar vendor 里的 `rust/lunar`，即 rust/Makefile 在内核 crate 旁边编译的 lunar crate）可以引入内核构建在 `OBJTREE` 里生成的
  bindgen 产物。这是它的构建方式，不是豁免。

文件数量和预算不一致就报 `E-BUDGET`，高了低了都算，FFI 边界内条目没列的文件、边界之外的 unsafe 也是。
它是错误，`--warn`、`--allow` 和 `[lints]` 都不能降级，消息要求运行 `lunar vendor bless` 并审 diff。列了不存在的文件报
`W-ALLOW-UNUSED`。`lunar check --all` 在 `vendor` 节报计数问题，在 `allow` 节报条目本身的问题。构建遇到任何错误和
`W-ALLOW-UNUSED` 都失败。过期的条目不再生效，它豁免过的发现会按各自的代号重新报出。选中特性的条目过期时，构建还会打印 `W-ALLOW-EXPIRED`。

`lunar vendor bless` 原地改写所选特性的条目，条目在所属 vendor `allow/` 下哪个条目文件里，就改哪个文件。没有条目的特性，新条目写进这个
vendor 的 `allow/unsafe.toml`。条目保留 `reason`、`permanent_reason`、`reviewed` 和 `expires`，只是有 FFI 边界的特性
里等于标准句的理由会省掉。`items` 换成当前计数（有 FFI 边界的：边界内每个文件，含 0；其他：有 unsafe 的文件）。没有
FFI 边界又没有 unsafe 代码的特性，条目会删掉。新条目只给有 FFI 边界的特性写：永久、复核日期为今天、省理由。别的特性要新条目时，
bless 拒绝，因为理由只有人能给。没选中的特性的条目原样保留。文件保留开头的注释，条目按 scope 排序，键按字母序，条目之间空一行，
和 `lunar fmt --check` 的要求一致。bless 改写的条目文件只能放 `unsafe` 预算。

### 格式检查

vendor 的 `scripts/fmt.sh`（`scripts/format/check.py`）从各 vendor 的 `allow/format.toml` 读
`imported` 和 `fmt:*` 条目，不读别的文件：写在其他条目文件里的 `imported` 或 `fmt:*` 条目报
`E-ALLOW-SCHEMA`。`scripts/format/format.toml` 只留工具设置。`lunar check --all` 的 vendor
节也读 `imported` 条目。

- `imported`：从上游或厂商导入、保持原样的代码，这样上游的修复还能打上。格式检查都不读它，`W-SPDX`
  也不要求它有许可证行。
- `fmt:all`：因别的长期原因不做任何格式检查的文件，例如反例测试输入、照抄的内核文件。
- 不带 item 的 `fmt:<检查>`：某个检查在整理完之前跳过的遗留文件。条目带日期。清单只减不增：范围内的
  文件都通过后检查会失败，直到删掉条目。
- 以 checkpatch 类型为 item 的 `fmt:checkpatch`：范围内不报该类型。不适用的类型写 `never`，以后能改的
  写日期。对整个 vendor 都不适用的类型，范围写 `**`。这种条目（`**` 且 `never`）是 vendor 的规定，
  从不报为未使用，没有文件出现该类型时也保留。单行的豁免仍用 vendor `STYLE.md` 里的行内标记
  `checkpatch: allow <TYPE>[, <TYPE>] [until YYYY-MM-DD]: <reason>`。日期最多在 6 个月以后，过了日期
  标记本身让检查失败。
- `fmt:doc-lang`：可以只写中文的 Markdown 文件。

每个问题只报一次。`lunar check --all` 检查每个条目的字段和日期，把范围匹配不到文件的条目报为
`W-ALLOW-UNUSED`。只有跑了工具才知道的（文件现在已通过、checkpatch 类型不再出现），由
`scripts/fmt.sh --check` 作为它自己的失败报告，路径写条目文件。范围匹配不到文件的条目（带不带 item
都一样）它不再重复报。

`**` 是唯一不和其他 vendor 目录比对的 glob。在根 vendor 里它覆盖根 vendor 的文件，不含成员的。每个
vendor 可以对同一检查、同一 item 各写一条 `**`。

### `macro-style`

lunar 属性 `#[lunar::hook]`、`#[lunar::export]`、`#[lunar::c_fn]`、`#[lunar::ioctl_handler]`
要用完整路径写在不带泛型的普通函数上，每个选项至多一次，`lunar` crate 不能改名（`E-RUST`）。声明块宏（`sysfs!`、`sysctl!`、
`proc!`、`debugfs!`、`miscdevice!`、`netlink!`、`elevator_attrs!`、`chrdev_ops!`、`of_device_table!`、
`i2c_device_table!`、`ioctl_registrations!`、`indirect_call!` 和 `impl_has_hr_timer!`）要写成
`lunar::名字!` 的全路径调用，用 `use` 导入或改名它们是 `E-RUST`。`macro-style` 条目会跳过整个特性。
目前没有特性需要它。

### 外部声明

特性及测试特性的 Rust 源码里，直接写 `extern` 块报 `E-RUST`，函数体内和 `#[cfg]` 下也一样。
`rust_runtime` 提供者（`rust/lunar`）和生成的绑定不受这条规则约束。这条规则没有预算或豁免条目。

由 C 定义的符号，在 C 头文件里声明，并在 `ffi/` 里使用生成的绑定。特性对象里的 Rust 符号和原厂模块的符号，用 `lunar::import!` 引入。访问引入的存储或调用引入的函数仍然需要 `unsafe`，并遵守既有的源码预算。
核对规则见[外部符号的导入](../reference/features.md#外部符号的导入)。

### 内核路径：`raw-outside-ffi`、`lunar-kernel-api`

特性只经 lunar crate 碰内核，这样换内核版本只改 lunar，不改每个特性。`lunar check --all` 的 vendor
节和构建编译选中特性之前，源码扫描读出每个 Rust 源文件写了哪些路径，注释和字面量不算。读源码的是 Rust 运行时提供者点名的 vendor 插件，它在沙箱里做，只报告路径。按这里的条目和预算判定的是 lunar（[scan 阶段](../reference/plugins.md#scan-阶段)）。use 树按叶子
计（`use kernel::{sync::Arc, task::Task}` 算两条），glob 记成它所在的模块路径。一个条目管它自己的路径
和下面的路径（`kernel::sync::Arc` 管 `kernel::sync::Arc::new`）。

- 特性里从 `kernel` crate 开始的路径（`kernel::…`、`::kernel::…`、`extern crate kernel`，以及给 crate
  本身起别名的 `use kernel as k;`），`rust_runtime` 提供者（`rust/lunar`）以外的所有特性，一律报 `E-RUST` 错误。这条规则没有预算，
  也不收条目：特性写 lunar 接口，lunar 还没包的接口先加进 lunar。没有 `kernel-imports` 预算，也没有
  `kernel-import` 条目，写了这两种 check 的条目按未知检查处理（`E-ALLOW-SCHEMA`）。
- **`raw-outside-ffi`**：FFI 边界之外（没有边界的特性是所有文件）指向 `lunar::raw` 或
  `lunar::bindings` 的路径。预算只能减，这条规则不收 `allow` 条目。列了 FFI 边界内的文件报
  `E-ALLOW-SCHEMA`。
- **`lunar-kernel-api`**：`rust_runtime` 提供者（lunar vendor 里是 `rust/lunar`）里不带限定的 `pub` 项，签名里每个内核路径都要有条目：use 声明、
  函数签名（到函数体为止，含泛型和 where 子句）、类型别名、常量和静态变量的类型、trait 的约束和其中各项的签名、
  enum 的变体、公开字段。私有字段、函数体和 `pub(crate)` 项不算。扫描看的是记号，不是名字：私下 import 的内核类型
  在公开签名里不带路径写出来，扫描看不到。重导出的内核条目，如果在 lunar 支持的每个分支上接口都一样，就写永久条目，lunar 还要换掉
  的内核类型写日期。缺条目报 `E-RUST`。
- 用到 `lunar::unstable` 的路径列在构建说明里，不报错。
- 特性或 `rust_runtime` 提供者的 Rust 源文件里用 Rust 自带 `core::ffi` 的 C 类型（`core::ffi::c_int`、`c_long`、
  `c_ulong`、`c_void` 等）报 `W-CORE-FFI`：内核的 `c_long`、`c_ulong` 是 `isize`、`usize`，`core::ffi`
  的是 `i64`、`u64`，所以代码经 `lunar::ffi` 或 lunar prelude 写这些类型。`core::ffi::CStr` 等别的项不算。
  这条规则没有条目、没有预算，构建只打印。特性 bindgen 也经 `lunar::ffi` 写 C 类型。

```toml
budget = [
  {
    check = "raw-outside-ffi",
    expires = "2027-05-20",
    items = {
      "runtime.rs" = 3,
    },
    reason = "raw bindings written before the feature registered an ffi/; the count only goes down",
    scope = "oems/xiaomi/sched/cpu_qos",
  },
]
```

超过文件预算报 `E-BUDGET`，低于预算报 lint `W-BUDGET-SLACK`：计数只降不升，由人在同一次改动里调低预算。vendor 特性的条目写在这个
vendor 的 `allow/kernel-imports.toml`，lunar crate 的条目写在 `allow/lunar-kernel-api.toml`。
`lunar check --all` 的 `E-BUDGET` 和 `W-BUDGET-SLACK` 消息写明文件和源码现在的计数：`raw-outside-ffi` 预算的数字照它写，`reason` 和 `expires` 只能由人给。`lunar-kernel-api` 的条目照点名内核路径的 `E-RUST` 消息写。

扫描覆盖提供者所在 vendor 的特性，以及直接 `requires` 它的 vendor 的特性。别的 vendor 里带 Rust 源码的特性是 `E-VENDOR`（没有特性提供 `rust_runtime` 时是 `E-PROV`），上面的检查都不读它：用 lunar crate 的 vendor 要直接 `requires` 提供者的 vendor。

### KMI 值：`crc-pin`、`c-data-export`、`by-value-aggregate`

构建的 KMI 门禁比对每个选中特性的导出和 C/Rust 桥接签名（[features.md](../reference/features.md)、[build.md](../reference/build.md)）。特性必须保留构建推不出来的原厂值时，vendor 要在 `pin` 条目里批准这个精确值。构建工具自己不存这类值，只有下文的 `cpumask` 例外。构建从它暂存的 vendor（锁定的提交，或 `--vendor-dir` 的树）读 pin 条目。过期的 pin 条目不批准任何值。

```toml
pin = [
  {
    check = "crc-pin",
    expires = "never",
    items = {
      demo_get_state = "0x1a2b3c4d",
      demo_set_state = "0x5e6f7a8b",
    },
    permanent_reason = "stock vendor modules import these symbols with the CRCs of the stock kernel",
    reason = "the native exports keep the CRCs that the stock modules were built against",
    reviewed = "2026-12-04",
    scope = "demo",
  },
  {
    check = "by-value-aggregate",
    expires = "never",
    items = { demo_load = 32 },
    permanent_reason = "the stock vendor hook passes struct demo_load by value",
    reason = "the bridge receives struct demo_load by value, as the hook declares it",
    reviewed = "2026-12-04",
    scope = "demo",
  },
]
```

- **`crc-pin`**：`items` 把原生函数导出（`#[lunar::export]`）映射到它的 CRC，写成 `0x` 加 8 位小写十六进制的字符串。用 `#[crc_pin = "<crc>"]` 声明的导出要在这里写同一个值；导出门禁核对声明的 pin、条目、导出金样和最终 symvers 四者一致。条目写了没有 `#[crc_pin]` 的导出，或写了特性不导出的符号，构建失败。条目点到 `lunar::export_var!` 条目也构建失败：钉了 CRC 的数据对象由 `c-data-export` 批准。
- **`c-data-export`**：`items` 把特性以原厂 CRC 导出的数据对象映射到 `{ source, size, crc }`：相对特性目录的源文件（不含 `..`，没有空段）、字节数和原厂 CRC。对象的原厂 ABI 是无命名空间的 GPL 导出：导出金样里这一行必须是 `EXPORT_SYMBOL_GPL`、命名空间为空、CRC 为 `crc`，最终 CRC 也必须等于 `crc`。`source` 决定对象的种类：
  - `.c` 来源：对象由 C 定义并导出。核对方式和构建从 `LUNAR_RUST_EXPORT_VAR*` 定义推导出的 C 数据导出相同，条目代替同名的推导条目。特性用 `ANDROID_KABI_CRC_PIN` 钉了 CRC 的 C 数据导出保留的是原厂 CRC，必须写这种条目。没有这条时，特性的 C 源文件或头文件写了这个钉，或者该源文件编出的对象带着针对它的 `crc_pin` kABI 规则（不论源码怎么写出来），构建关卡拒。
  - `.rs` 来源：是用带 `crc_pin` 的 `lunar::export_var!` 条目声明该对象的 Rust 文件。构建要求 `crc` 等于 `crc_pin`，`size` 等于条目类型的大小（`bool` 为 1，`i32`、`u32` 为 4，`isize`、`usize` 为 8），`source` 是声明条目的文件；改了类型或挪了声明都要重新批准。带 `crc_pin` 的条目没有这样的 item、没有 `crc_pin` 的条目有 item，或者 `.rs` 来源的 item 在特性里找不到声明它的条目，构建都失败。
- **`by-value-aggregate`**：`items` 把结构体标签映射到它的字节数。签名门禁拒绝按值传入或返回的结构体；直接调用里 C 和 Rust 类型都是这个标签、大小都正好是这个字节数时放行。间接调用（函数指针）照旧拒绝。`cpumask`（8 字节）对所有特性放行，不许列出。

三者共同的规则：

- 范围是持有条目的 vendor 的一个特性，条目只对这个特性生效。特性 `a` 的条目不批准特性 `b` 里的同名符号或结构体，也不批准 ID 以 `a/` 开头的特性。
- 特性的签名门禁也检查它扩展点贡献者的对象，只按宿主特性的 `by-value-aggregate` 条目查：贡献者自己的条目不放宽宿主的桥。
- 带对象 glue 的特性在 glue 里声明导出，不收 `crc-pin`、`c-data-export` 条目。
- 构建从按锁定版本暂存的 vendor 目录读这些条目，不读工作树。暂存 vendor 的任一条目有错，构建就一条都不用，并停止。
- `lunar check --all` 检查字段并报告未用的名字。值和金样、最终 symvers 的比对要靠构建。

`crc-pin` 条目批准 Rust 原生函数导出的 CRC，`.rs` 来源的 `c-data-export` 条目批准 `lunar::export_var!` 条目的 CRC。C 源文件用 `ANDROID_KABI_CRC_PIN` 写的钉改在特性的金样 `abi/crc-pins.txt` 里（[features.md](../reference/features.md)）。

## 带条目字段的事实

有些事实留在原处，但带条目的字段：`reason`、`expires`，`expires = "never"` 时还有 `permanent_reason`
和 `reviewed`，规则和 6 个月上限都一样。过期报 `W-ALLOW-EXPIRED`，复核日期早于 `review_after` 的永久
事实报 `W-ALLOW-REVIEW`，匹配不到东西报 `W-ALLOW-UNUSED`。

- 特性 `manifest.toml` 的 `[kmi] crc_overrides`：特性有意设定 CRC 的导出。值是
  `{ crc, reason, expires, permanent_reason?, reviewed? }`。旧写法的裸 CRC 报 `E-KMI`，并给出新写法。
  构建导出的 CRC 不是这个值时，KMI 关卡本来就会失败。

`[kmi]` 事实的字段错误报 `E-KMI`，出现在 `vendor` 节；构建对选中特性做同样的检查。

## 问题码

`lunar check --all` 在 `allow` 节报告条目问题（[commands.md](commands.md)）。

| 码 | 类别 | 何时 |
| --- | --- | --- |
| `E-ALLOW-SCHEMA` | error | 文件解析失败；字段缺失、未知或为空；`check` 未知或属于另一个仓库；`item` 带通配；日期格式错或超过 6 个月；`reviewed` 比今天晚一天以上；`never` 条目缺 `permanent_reason` 或 `reviewed`；vendor 的条目指向别的 vendor 的范围；同一条写了两次；`imported` 或 `fmt:*` 条目不在 `allow/format.toml` 里；`imported`、`fmt:all`、`fmt:doc-lang` 条目不是 `never`，或别的 `fmt:*` 条目是 `never`（带 item 的 `fmt:checkpatch` 两者都可）。`unsafe` 条目还有：没有 FFI 边界的特性省了 `reason` 或 `permanent_reason`；写了 `value` 而不是 `items`；`items` 的键不是 `.rs` 文件；有 FFI 边界的特性列了边界之外的文件；没有边界的特性把某文件列为 0。`raw-outside-ffi` 条目：`items` 规则相同，列为 0 的文件，列了 FFI 边界内的文件，以及给提供 `rust_runtime` 的特性（lunar 的树里是 `rust/lunar`）写的条目；`lunar-kernel-api` 条目：`scope` 不是提供 `rust_runtime` 的特性，或没有特性提供它时任何 `scope`（"check \"lunar-kernel-api\" knows only the feature that provides rust_runtime, and no feature provides rust_runtime"），或 `item` 不是内核 crate 里的路径。`pin` 条目：写了 `item` 或 `value`，没写 `items` 或 `items` 为空；`items` 的键不是 C 标识符；`crc-pin` 的值不是 `0x` 加 8 位小写十六进制；`c-data-export` 的值不是 `{ source, size, crc }`，或路径不是相对的 `.c`、大小不是正数、CRC 格式不对；`by-value-aggregate` 的值不是正整数，或键是 `cpumask`。 |
| `W-ALLOW-EXPIRED` | lint | `expires` 已过；条目不再生效。 |
| `W-ALLOW-UNUSED` | lint | 条目匹配不到任何东西：范围不存在，或检查已不再发现它点名的东西。 |
| `W-ALLOW-REVIEW` | lint | 永久条目的复核日期早于 `review_after`。 |
| `N-ALLOW-EXPIRING` | note | 30 天内到期；在 `allow` 节报告，并列在汇总里。 |
| `E-BUDGET` | error | 数量超过预算，或 `unsafe` 计数低于预算，在计数的那个检查所在的节报告。 |
| `W-BUDGET-SLACK` | lint | `raw-outside-ffi` 计数低于预算；同一次改动里调低预算。和计数一起报告。 |

`W-ALLOW-EXPIRED`、`W-ALLOW-UNUSED`、`W-ALLOW-REVIEW` 和 `W-BUDGET-SLACK` 是 lint：在 `lunar check --all --strict` 或 CI 下是错误，除非 `--warn`、`--allow` 或 `[lints]` 把它们降级（[errors.md](errors.md#类别和级别)）。过期的条目不生效，所以它豁免过的发现会重新报出。

## 改条目

新增条目、调高预算、新增 `pin` 名字或改任何 `pin` 值、把到期日往后挪、改成永久，都是放宽检查，和改检查脚本一样要维护者批准。`lunar vendor bless` 调高的计数、新加的文件也是放宽。`pin` 值没有方向：CRC 或字节数往哪边改都算放宽。删条目或 `pin` 名字、调低预算、把日期提前是收紧。

`lunar allow diff --base <rev>` 列出相对某个 git 版本的两类改动（[commands.md](commands.md)）。
CI 在本仓库和 vendor 仓库的每个 pull request 上把它写进 job summary。
