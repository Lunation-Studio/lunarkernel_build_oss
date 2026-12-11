# vendor 仓库

状态：schema 1，1.0 之前（`0.x` 版本可能改动，每次都给迁移办法）。
英文原文：[vendor.md](../../en/spec/vendor.md)，两者不一致时以英文版为准。

*vendor* 是放 LunarKernel 特性的 git 仓库，也可以是*没有特性的 vendor*，只放构建流水线插件（[见下](#没有特性的-vendor)）。构建项目（`lunar.toml`）只写每个 vendor 去哪取；
vendor 自己在根目录的 `vendor.toml` 里说明自己是什么。

## `vendor.toml`

```toml
name = "LunarKernel"
branches = ["*"]
description = "LunarKernel's own features, hooks and Rust crate"
id = "lunar"
members = ["oems/xiaomi"]
namespace = ""
schema = 1
skip = [
  "prototype",
  "scripts",
]
visibility = "public"

[license]
spdx = "GPL-2.0-only"
```

| 字段 | 必填 | 规则 |
| --- | --- | --- |
| `schema` | 是 | `1`。其他值报错，并说明本 lunar 读哪个版本。 |
| `lunar_version` | 否 | 能读这个文件的最低 lunar 版本，`X.Y` 或 `X.Y.Z`。用了 schema 1 首次发布之后才加的字段时要写，旧 lunar 会提示「需要 lunar X.Y 或更新」，而不是报未知字段。 |
| `id` | 是 | 小写字母、数字和 `-`，以字母或数字开头；和 `lunar.toml` 里这个 vendor 条目的 `id` 一致。 |
| `name` | 是 | 给人看的名字，不能为空，只能一行，不含控制字符和 `$`。根 vendor 的名字是生成的 Kconfig 菜单标题。 |
| `description` | 否 | 一句话说明。 |
| `namespace` | 有特性时必写 | 本 vendor 特性 ID 的前缀。`lunar` 仓库根的 vendor 占根命名空间 `""`；其他有特性的仓库，根 vendor 占一个顶层名字（小写字母、数字和 `_`；不能是 `include`、`allow`、`hw`、`tests` 或 `lunar`），它的特性和成员都在这个名字之下（`E-VENDOR-NS`）。成员 vendor 的命名空间就是它的目录（见下文）。不写它的 vendor 没有特性（[没有特性的 vendor](#没有特性的-vendor)）。 |
| `visibility` | 是 | `public` 或 `private`：本 vendor 特性的默认可见性（能否公开），特性可在 `manifest.toml` 里用自己的 `visibility` 覆盖。 |
| `branches` | 有特性时必写 | `["*"]`，或本 vendor 服务的内核分支（如 `android14-6.1`），不重复。 |
| `skip` | 否 | 不放特性的顶层目录，每项是一个不以 `.` 开头的目录名，不重复。见下文。只有根 vendor 能写。 |
| `members` | 否 | 同仓的成员 vendor：目录，每个目录有自己的 `vendor.toml`，不重复。只有根 vendor 能写。见下文。 |
| `requires` | 否 | 硬依赖的 vendor ID、可选依赖表，以及没有特性的 vendor 的表。每个 vendor ID 只能出现一次，不能写自己。见下文。 |
| `license` | 是 | `{ spdx = "<SPDX 表达式>" }`，特性的默认许可。它不是兜底：每个特性的许可来自源文件的 SPDX 头或特性自己的 `[license]`（[模块信息](../reference/features.md#模块信息)）。 |
| `plugins` | 否 | 本仓库的插件目录，相对仓库根，不重复：由字母、数字、`.`、`_`、`-` 组成的名字用 `/` 连起来，不含 `.`、`..`、`.git`。每个目录里有 `plugin.toml`。成员的插件目录在它自己的目录里，根 vendor 的在所有成员目录之外。见 [vendor 的插件](#vendor-的插件)。 |
| `vendors` | 否 | `requires` 里在别的仓库的 vendor 从哪里取，每项 `{ id, url, ref }`。lunar 读这个格式，但还不能取这种 vendor，所以只要写了这个键就报错（`vendors = []` 也一样），提示改把 vendor 写进 `lunar.toml`。 |

未知字段一律报错，拼错不会悄悄通过。文件照仓库的 TOML 排版规则（`scripts/fmt.sh`）。

项目的 `external` 条目写在 `lunar.toml` 中。`vendor.toml` 不接受这个字段。

这个文件的 JSON Schema 是 [vendor.schema.json](../../en/spec/vendor.schema.json)，由 `lunar schema vendor`
输出，规则和上表相同，两者不一致时测试会失败。支持 JSON Schema 的编辑器（如 tombi）可以用它在编写时校验。

### 索引跳过的目录

特性是含 `manifest.toml`的目录，ID 是它相对仓库根的路径。lunar 索引
vendor 时不进入：

- 保留的顶层目录 `.git`、`include`（特性共用的头文件）和 `allow`（豁免条目，[allow.md](allow.md)），构建工具按名字赋予含义；
- `skip` 列出的顶层目录；
- vendor 插件的数据目录：plugin.toml 写了 `data = ["<名>"]` 的插件，在它自己的 vendor 以及 `requires` 列出该 vendor 的每个 vendor 的根目录下的 `<名>` 目录（成员是 `<成员目录>/<名>`）。只有这个插件的钩子读它们（[plugins.md](../reference/plugins.md#构建钩子)）。数据目录本身是特性目录或含特性目录时，`lunar vendor check` 和 `lunar check --all` 报 `E-VENDOR`，这个目录照常索引。

把保留目录写进 `skip` 会报错，因为那会让人以为构建工具把它当普通跳过目录处理。保留名的含义以后可能改成按 vendor 设置。

没有 `vendor.toml` 的树只跳过保留目录，所以旧的 vendor 提交照样能构建；`lunar vendor check`
会报缺文件（`E-VENDOR`）。`vendor.toml` 解析失败或违反规则时索引直接停止（`vendor.manifest_invalid`）：
它跳过哪些目录已经不可信。

### 成员 vendor

一个仓库可以放多个 vendor。根目录的 `vendor.toml` 描述*根 vendor*。它的 `members` 列出属于其他 vendor
的目录，也就是*成员 vendor*，每个都有自己的 `vendor.toml`：

```toml
# oems/xiaomi/vendor.toml
name = "LunarKernel Xiaomi features"
branches = [
  "android14-6.1",
  "android16-6.12",
  "android17-6.18",
]
description = "Features restored from Xiaomi stock firmware, and the fixtures that test them"
id = "lunar-xiaomi"
namespace = "oems/xiaomi"
requires = ["lunar"]
schema = 1
visibility = "private"

[license]
spdx = "GPL-2.0-only"
```

特性属于命名空间是它的 ID 最长前缀的那个 vendor（成员的命名空间就是它的目录），其余特性属于根 vendor。特性 ID 仍然是相对仓库根的路径，
所以成员拆出去或并回来时特性 ID 不变。规则：

- 成员的 `namespace` 就是它的目录（`E-VENDOR-NS`）；根 vendor 的，`lunar` 是 `""`，其他仓库是一个顶层名字，
  它的成员都在这个名字之下（`E-VENDOR-NS`）。
- 成员不能嵌套，成员目录不能是特性或位于特性内（`E-VENDOR-NS`）。根以下没被 `members` 列出的
  `vendor.toml` 也报错（`E-VENDOR-NS`），目录不会悄悄换主人。
- 成员不能写 `members` 或 `skip`，跳过哪些顶层目录由根 vendor 写（`E-VENDOR`）。成员可以写 `plugins`，目录在它自己的目录里。
- 成员目录不能经过 `hw/` 或 `tests/` 目录，它们放外层 vendor 的硬件驱动和测试夹具（`E-VENDOR`）。
- 成员的 `branches` 必须是根 vendor 的子集，根 vendor 写 `"*"` 时除外（`E-VENDOR`）。
- 私有根 vendor 里的成员不能是 `public`（`E-VENDOR`）。
- 仓库里每个 vendor ID 只能用一次（`E-VENDOR`）。

`members` 列了但没有 `vendor.toml` 的目录报 `E-VENDOR`。

### vendor 之间的依赖

`requires` 列出本 vendor 的特性可以依赖哪些 vendor 的特性。只算直接依赖：`a` 依赖 `b`、`b` 依赖 `c` 时，
`a` 的特性不能依赖 `c` 的特性，除非 `a` 也写上 `c`。字符串是硬依赖，必须指向已加载的有特性的 vendor。
带 `namespace` 的表是可选依赖，必须且只能有 `id`、`namespace` 和 `optional = true`。namespace 遵守 vendor 自身的
`namespace` 规则，加载这个 vendor 时两者必须一致。带 `features = false` 的表指没有特性的 vendor（[见下](#没有特性的-vendor)）。

```toml
requires = [
  "lunar",
  {
    id = "lunar-beta",
    namespace = "oems/beta",
    optional = true,
  },
]
```

| 依赖 | 已加载 | 缺席 |
| --- | --- | --- |
| 硬依赖 | 关系和插件作用域照常生效。 | 索引失败。 |
| 可选依赖 | 与硬依赖相同，未知的特性 ID 仍按原规则报错。 | 按 namespace 识别缺失的目标，指向它们的关系无法生效。 |

成环检查包括已加载的可选依赖。一个缺席 vendor 的各处声明必须使用相同的 namespace，且不能与其他缺席或已加载
vendor 的 namespace 相同。未知名称归入匹配的最长 namespace，名称可以等于 namespace，也可以在它的 `/` 下。
已存在的 ID 或别名优先。依赖集合无效时报 `E-VENDOR-DEP`。

`lunar vendor check` 和 `lunar check --all` 对指向已声明缺席 vendor 的关系以及只能在加载时检查的引用报告 `N-OFF`。
构建需要缺席的 `requires`、`corequires`、模块形态的 `optional` 目标或贡献宿主时失败。选中的贡献方即使未启用也需要宿主。
内建形态的 `optional` 跳过目标并报告 `N-OFF`。缺席目标的 `after` 不参与排序，`conflicts` 不会触发。
profile、板级或机型选择、层关系、计划钩子的 `select` 或键的 `selects` 点名缺席特性时，报错会指出缺席 vendor。
板级排除项匹配不到特性时仍然警告。

缺席 vendor 的 Kconfig 符号、头文件和 Rust 导出无法完整检查：没有已加载特性定义、匹配的最长 vendor 前缀属于它的 Kconfig 符号算存在，也不报泄漏。用 `#if IS_ENABLED(...)` 保护可选头文件，
并在加载和不加载该 vendor 时各运行一次 vendor CI。可选依赖允许导出省略成员，索引仍可建立。
如果导出的特性在 `requires` 中引用了被删除的特性，发布仍会报告。

lunar 对每个特性检查：

- 五种关系都只能指向本特性自己的 vendor 或 `requires` 已列出的 vendor。指向其他 vendor 报 `E-OEM-LEAK`。
  `requires`、`corequires` 和 `after` 还报 `E-REL`；五种关系指向未声明的缺席 vendor 时也报 `E-REL`。
- `support.branches` 是 vendor `branches` 的子集，vendor 写 `"*"` 时除外（`E-BRANCH`）。
- `[origin]` 说明是逆向得来的特性不能放在 `public` vendor 里（`E-ORIGIN`）。这条只在 `lunar vendor check`
  里查，旧的锁定提交照样能构建。

构建选中了不服务 profile 内核分支的 vendor 的特性时，报 `vendor.branch_unsupported`。重复的符号、能力提供者、
KMI 槽（`E-SYM-DUP`、`E-PROV`、`E-KMI`）跨所有 vendor 检查。仓库里不止一个 vendor 时，报错信息会写出每个特性的 vendor。

vendor 问题（`E-VENDOR`、`E-VENDOR-NS`、`E-VENDOR-DEP`）会让索引停止，因为特性无法归属到 vendor。对应的错误码是
`vendor.manifest_invalid`、`vendor.namespace_conflict`、`vendor.dependency_invalid`。

### 没有特性的 vendor

只带插件的仓库，在根 `vendor.toml` 里不写 `namespace`：

```toml
schema = 1
id = "lunar-plugins"
name = "LunarKernel plugins"
description = "Official lunar plugins: publishing, zram stress checks, device benchmarks"
visibility = "public"
plugins = [
  "device-bench",
  "publish",
  "zram-stress",
]

[license]
spdx = "Apache-2.0"
```

- lunar 不扫描它的特性、模块组、`allow/`、`include/` 和数据目录，只读 `vendor.toml` 和 `plugins` 列出的目录。不能写 `branches`、`members`、`skip`、`vendors`（`E-VENDOR`）。`schema`、`id`、`name`、`visibility`、`license` 照旧必填，`requires` 可以写。仓库根没有 `vendor.toml` 是 `E-VENDOR`。
- 它的 `id` 等于 `lunar.toml` 里的条目（不写 `ref` 的条目，[见下](#lunartoml-里的-vendor-列表)），所有已加载 vendor 的 ID（有特性的、分支的、没有特性的）全局唯一，否则 `E-VENDOR`。
- 它不是 vendor 源。每个建特性索引的地方（构建、plan、`vendor check`、bless、allow、`dev`、命令插件的 `vendor` 来源）遇到没有 `namespace` 的根 `vendor.toml` 都以 `E-VENDOR` 拒绝（"a vendor without features is not a vendor source; list it in the vendor list of lunar.toml"），`--vendor-dir` 还核对根 `id` 等于 `lunar` 条目的。`lunar vendor show` 对 `lunar` 条目的克隆是没有特性的 vendor 时显示错误，对没有特性的 vendor 显示 "(without features)" 和它的插件。
- 它的插件和 vendor 的插件一样锁定、读取（[vendor 的插件](#vendor-的插件)），只从锁定的提交读。它们的作用范围不是自己 vendor 的，而是依赖它的 vendor（见下，以及 [plugins.md](../reference/plugins.md#作用范围)）。它没有数据目录，所以插件的 `data` 读的是那些 vendor 的根目录，插件也不能写 `embed` 钩子。

有特性的 vendor 或别的没有特性的 vendor 用带 `features = false` 的表依赖它：

```toml
requires = [
  "lunar",
  {
    id = "lunar-plugins",
    features = false,
  },
  {
    id = "lunar-extra",
    features = false,
    optional = true,
  },
]
```

| 条目 | 意思 |
| --- | --- |
| `"lunar"` | 硬依赖，有特性的 vendor。 |
| `{ id, namespace, optional = true }` | 可选依赖，有特性的 vendor。 |
| `{ id, features = false }` | 硬依赖，没有特性的 vendor。 |
| `{ id, features = false, optional = true }` | 可选依赖，没有特性的 vendor。`lunar.toml` 里没有它时是合法缺席，它的插件不在（`N-OFF`）。 |

`features` 只能写 `false`（写 `true` 会提示去掉，因为有特性的 vendor 是默认），写了 `features = false` 就不许写 `namespace`。`optional = false` 是错误，不写即可。分支（`ref`）vendor 不能写这种条目，也不能被它点名。

检查（都是 `E-VENDOR-DEP`）：

- 单个仓库：`features = false` 条目点名了本仓的 vendor（它有特性）就报错（"vendor X is in this repository and has features; drop features = false"）。别的在这里都不查：特性索引不读、也不依赖任何没有特性的 vendor。没有项目时建的索引（`allow`、`dev`、命令插件）跳过这些条目。
- 项目：已加载的有特性的 vendor（来自特性索引）和 `lunar.toml` 里没有特性的 vendor（来自锁定提交的 `vendor.toml`）组成的 vendor 图。硬条目必须点名 `lunar.toml` 里列出的没有特性的 vendor；没列出的可选条目算缺席。没有特性的 vendor 可以依赖有特性的或别的没有特性的 vendor，硬的或可选的，但不能依赖分支 vendor。它点名的、没加载的可选有特性 vendor，按 [vendor 之间的依赖](#vendor-之间的依赖)的命名空间规则和别的缺席 vendor 一起核对，只给它自己的插件用。整张图不许有环。
- 没有特性的 vendor 的插件的数据目录：见 [plugins.md](../reference/plugins.md#数据目录)。

在哪查：`lunar vendor lock` 查候选锁（它要写的全部 vendor 行和插件行），所以第一次锁没有特性的 vendor 能成功。用锁的命令（构建、plan、`profile show`、`plugin list` 和 `plugin show`、`vendor check`、`check --all`、钩子和键）按锁查，没有锁行的没有特性的 vendor 是 `vendor.not_locked`（"run `lunar vendor lock`"）。读 `lunar.toml` 只查格式。`lunar lock --tool` 和 `lunar external lock` 不跑图检查，所以新 vendor 还没锁时它们照样能用。

### 其他有特性的仓库

`lunar` 以外不写 `ref` 的条目，锁定提交的根 `vendor.toml` 把 `namespace` 设成一个顶层名字时，就是*有特性的仓库*：

```toml
schema = 1
id = "acme"
name = "Acme"
description = "Acme's drivers"
namespace = "acme"
visibility = "public"
branches = ["*"]
members = ["acme/oem"]
requires = ["lunar"]

[license]
spdx = "GPL-2.0-only"
```

- 种类按 `lunar.lock` 里的提交读，`lunar vendor lock` 按它要锁的提交读。工作树从不决定种类。`lunar.lock`
  还没锁的条目，在 `lunar vendor lock` 锁上它之前按没有特性的 vendor 读。已锁的条目在锁定提交上读不出种类时，
  特性索引停下（[见下文](#lunarlock-里的-vendor-列表)）。它的根 `id` 等于它在 `lunar.toml`
  里的条目（否则 `vendor.manifest_invalid`），它的 URL 和 `lunar` 的一样要在 `trust.toml` 里有
  `features = true`（[trust.md](trust.md)）。
- 它的特性、模块组和子系统都在 `<name>/` 之下（特性 ID 如 `acme/drv/x`），成员也在 `<name>/` 之下
  （`acme/oem`，命名空间 `acme/oem`），头文件在 `include/<name>/` 之下。读 `<name>/...` 或
  `include/<name>/...` 读的是这个仓库的锁定提交，其他路径读 lunar 的仓库。它根上的其他条目（`vendor.toml`、
  `allow/`、插件和数据目录）不经特性索引读。
- 它的特性、成员、别名和头文件和 lunar 的一起进项目的特性索引，所以 `requires`、别名和关系规则都跨两个仓库生效，
  `lunar vendor show` 显示它的 `vendor.toml`。

有特性的仓库之间的规则（没另说的都是 `E-VENDOR-NS`）。除头文件规则外，每条都让特性索引和 `lunar vendor lock`
停下；头文件规则由清单检查报：

- 只有 lunar 的仓库占空的根命名空间；各仓库的根命名空间互不相同，也不能是 lunar 仓库的顶层条目。
- 仓库的每个特性、子系统和组都在它的根命名空间之下；include 路径在 `include/<name>/` 之下；lunar 的仓库在
  `include/<name>/` 里什么都不放。
- 这个仓库的特性安装的头文件，不管是 `integrate.headers` 写的还是从它的 `include/` 推出的，都只落在
  `include/<name>/` 之下（是其中的文件，不是这个目录本身），也从不写 `include/lunar/optional_abi.h`；lunar
  仓库的特性不往 `include/<name>/` 里装头文件。落点按文件系统解析的结果算：`./include//acme/x.h` 就是
  `include/acme/x.h`。清单检查对它查的特性报这些问题；构建在放置任何东西之前就停在这里，它为没选中的
  `optional` 和 `after` 目标安装的头文件也算。
- vendor ID 在所有有特性的仓库里唯一（`E-VENDOR`；`lunar vendor lock` 还拒绝 `lunar.toml` 里 ID 和这些仓库的某个
  vendor 相同的其他条目，报 `vendor.manifest_invalid`）。不同仓库的 vendor 的 Kconfig 前缀既不相等也不互相包含。
- 没有载入的可选 vendor 归声明它的仓库：lunar 的仓库不在别的仓库的根命名空间里声明可选 vendor，别的仓库只在自己的根
  命名空间之下声明；它的 Kconfig 前缀和别的仓库的 vendor 的前缀既不相等也不互相包含。
- 别名不能是另一个仓库的特性 ID，也不能是另一个仓库的别名（`E-REL`）。
- vendor 依赖在所有仓库的 vendor 上解析，且不成环（`E-VENDOR-DEP`）。
- 项目载入了别的有特性的仓库时，lunar 的仓库必须有根 `vendor.toml`：没有它，lunar 就没有能让 `requires`
  指名、也没有占住它 Kconfig 前缀的 vendor（`E-VENDOR`）。

### 多个有特性的仓库

构建、`build --plan`、`profile show`、`explain` 和 `device gaps` 读项目里每个有特性的仓库：

- 每个仓库放在自己的目录 `work/<build>/vendor/<id>/`（`<id>` 是它的条目 ID，lunar 的仓库是 `lunar`），
  里面是它的特性、选中特性的头文件目标里归它的那些、它的 `include/` 和它各 vendor 的 `allow/`。路径的
  第一段是哪个仓库的根命名空间（或落在哪个仓库的 `include/<命名空间>/` 下）就归哪个仓库，否则归 lunar
  的仓库。命名空间互不重叠，所以内核树里每个特性仍在 `lunar/<id>/`；各仓库的共享头文件依次拷，lunar
  的在前，文件已经存在就报错。
- `build.json` 的 `vendors` 每个仓库一行，lunar 的在前，其余按 `lunar.toml` 书写条目的顺序，每个
  特性记 `repository`（[build.md](../reference/build.md)）。`build --plan`、`profile show` 和
  `explain` 给其他仓库的特性标上它的条目 ID（`repository`）；lunar 仓库的特性不标。
- `lunar/Kconfig` 里 lunar 的特性在主菜单，标题是 lunar 根 `vendor.toml` 的 `name`；其他仓库只要贡献了
  Kconfig 源，就在主菜单里按 `lunar.toml` 的顺序各得一个子菜单，标题是它自己根 `vendor.toml` 的 `name`。
  贡献者的 Kconfig 归贡献者所在的仓库，不归宿主的。
- `--vendor-dir [<id>=]<目录>` 每个仓库可给一次（不写 ID 指 lunar 的仓库），其余读锁定提交。同一个 ID
  给两次报 `vendor.directory_invalid`。给其他仓库的树必须是这个仓库、种类与锁定时相同：根
  `vendor.toml` 写着它的条目 ID 和 `namespace`，锁行是有特性的仓库（否则 `vendor.directory_invalid`）；
  它的 URL 和读锁定提交时一样要在 `trust.toml` 里有 `features = true`。
- 这种仓库的 vendor 可以写 `plugins`，根 vendor 的插件目录和 lunar 的一样，可以放在仓库里成员目录以外的任何地方。
  lunar 从声明插件的 vendor 所在的仓库读每个插件，也从 vendor 所在的仓库读它根下的每个数据目录，从不按路径找：
  读给这个仓库的树（就地读，只经目录，最多到 `trust.toml` 给它 URL 的 `plugins` 级别），或读它的锁定提交
  （索引读到的 plugin.toml，最多到同一级别）。读树时，索引读根和成员的 `vendor.toml` 以及每个 `plugin.toml`
  也只经目录：`vendor.toml` 的路径上有链接或特殊文件，索引就停下；链接或特殊文件后面的 `plugin.toml`
  不进索引，读这个插件时拒绝（`plugin.not_locked`）。插件作用到别的仓库（包括 lunar 的仓库）的 vendor，
  只按它锁行的 `scope` 记的来（[trust.md](trust.md#插件的作用范围)）。找插件的顺序是 lunar 的仓库，然后按 `lunar.toml` 的顺序找其他仓库，
  最后是没有特性的 vendor；一个插件名在所有这些里只能声明一次（`trust.conflict`）。
- `build --bless` 在构建结束时把每个仓库的金样一次写进给它的树。读锁定提交的仓库有金样要改时，所有批
  一个金样都不写（"pass --vendor-dir <id>=<dir> to bless <id>"）：报 `vendor.bless_failed`，构建失败时则保留
  构建自己的错误。
- `#include <ns/...>` 引用其他仓库（根命名空间 `ns`）的头文件，按 `E-OEM-LEAK` 的规则查
  （[features.md](../reference/features.md)）。
- 这种仓库的模块组（命名空间下带 `group.toml` 的目录）和 lunar 的一样构建：`group.toml` 和文件从这个仓库读，
  读它的锁定提交或给它的工作树。插件看得到组的 vendor、或插件就在该仓库里时，plan 钩子拿到这个组；拿模块的
  embed 插件必须看得到构建的每个组（[plugins.md](../reference/plugins.md#构建钩子)）。

目前有这些限制，都会报错，从不忽略：

- Rust 运行时来自 lunar 的仓库：由这种仓库提供运行时是 `vendor.not_supported`。这种仓库里 vendor
  直接 `requires` 运行时所在 vendor 的特性和 lunar 的一样在作用范围内：一次扫描和 lunar 的一起读，每个
  从自己的仓库拷进插件读的同一棵树，`build.json` 的扫描记录列出它们
  （[plugins.md](../reference/plugins.md#scan-阶段)）。

只读一个仓库的命令（`vendor list`、`vendor check`、`vendor bless`、`vendor render`、`dev start`、`allow diff`
和命令插件，含 `publish`）针对 lunar 的仓库或 `--vendor <id>` 选中的仓库，总是连同其他有特性仓库的锁定提交一起读，
不论它 requires 不 requires 它们的 vendor。种类已知的另一个仓库（lunar 的总是已知）在那里读不了（lunar 的克隆或
提交、`trust.toml` 里的 `features = true` 或它的索引）是错误，只有 `vendor check` 把它记为 `N-UNCHECKED` 提示并照常
往下。在锁定提交上读不出种类的条目（比如克隆或提交不在）本身不让其中任何一个停下，只有 `dev start` 例外，它照构建
解析 profile（[commands.md](commands.md#只读一个仓库的命令)），用 `--vendor` 选它是 `vendor.unknown`。`dev` 会话从另一个仓库的锁定提交读出
profile 里那个仓库的特性的补丁并应用，从不导出。
`check --all`、`allow list` 和 `plugin fetch` 读每个仓库，`--vendor-dir` 每个仓库可给一次。

### vendor 的插件

```toml
plugins = ["tools/zram-tune"]
```

vendor（有特性或没有特性）在 `plugins` 里列出目录，带来构建流水线插件；根 vendor 和每个成员 vendor 各列各的。路径相对仓库根。
成员的插件目录在它自己的目录里，根 vendor 的在所有成员目录之外（`E-VENDOR`），所以从目录就知道插件由哪个 vendor
带来：插件配合的就是这个 vendor，它的 `requires` 决定插件的作用域（[plugins.md](../reference/plugins.md)）。
lunar 从 vendor 锁定的提交读它们，从不读本地克隆的工作树：

- `lunar vendor lock` 在要锁的提交上读根 `vendor.toml`、各成员的 `vendor.toml` 和每个 `<目录>/plugin.toml`，按检查项目插件的方式检查每份清单，
  把每个插件连同这个提交、目录和 `plugin.toml` 里的权限记进 `lunar.lock` 的 `plugin` 表，带钩子的插件还记它的 `hooks` 和 `[gates]`（有 `[inspect]` 表时也记）。列出的目录没有 `plugin.toml`、
  清单无效、两个目录声明同一个插件名，都会让锁定停下；最后一种是 `trust.conflict`，写出两处位置。别的 vendor 锁定的插件名也一样（[plugins.md](../reference/plugins.md)）。带
  `cargo` 入口的插件是一个独立的 Cargo 包：它的目录里有 `Cargo.toml` 和 `Cargo.lock`（每个 Rust 插件各有一对），所有 Cargo 输入都在目录里，依赖由 `lunar plugin fetch` 取（[plugins.md](../reference/plugins.md)）。列出的目录名（最后一段）
  和项目插件同名时先被覆盖：不读、不检查、不锁定，所以不需要信任，也不算冲突。锁定时为它打一行 `note:`
  （在终端里询问时打在变化表上面），JSON 在 `overridden` 里列出它。只有 `vendor.toml` 列了插件时，lunar 才为此读项目插件。
  这时其中有坏的（清单无效、两个插件同名）会让锁定停下，错误里说明原因并写出是哪个；否则锁定不管它们。
- 仓库里每个插件（包括成员的）都以 `from` `vendor:<id>`（`lunar.toml` 的 vendor ID）和仓库的提交锁定。
  每个锁定插件的权限不能超过 `trust.toml` 里 vendor URL 条目的 `plugins` 级别（[trust.md](trust.md)），
  也就是仓库自己的条目：成员的插件从不借用别的 vendor 的级别。
  需要更高级别的锁变化在终端里会询问，没有终端就拒绝。
- `lunar plugin list`、`plugin show`、`plugin run` 找的是锁定提交里的插件，为这条命令解压到 `$LUNAR_HOME/tmp` 下，
  命令结束删掉。`vendor.toml` 声明了、但 `lunar.lock` 没有以相同提交、目录和权限锁定的插件，列为 `not locked`，不运行
  （`plugin.not_locked`）；锁定提交里的 `hooks`、`[gates]` 或 `[inspect]` 和锁行不同的插件也一样。项目插件与 vendor 插件同名时用前者，列表用一行 `note:` 说明。
  解压不出来的插件（比如目录里有符号链接）不用，打一行 `note:`；别的插件照常可用。

插件清单和沙箱见[构建流水线插件](../reference/plugins.md)。

## `lunar.toml` 里的 vendor 列表

```toml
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

  {
    id = "qcom",
    local = "../src-qcom",
    ref = "refs/heads/lunar/{branch}",
    url = "https://git.example.com/src-qcom",
  },
]
```

| 字段 | 规则 |
| --- | --- |
| `id` | vendor ID，和它的 `vendor.toml` 一致；不重复。 |
| `url` | `https://`、`ssh://` 或 `git@host:path` 地址；每个仓库只出现一次（按规整后的形式比较）。 |
| `local` | 本地克隆，相对项目目录；每个目录只出现一次。 |
| `ref` | 只给 `lunar` 以外的 vendor 写，写了就是源码仓库 vendor：`refs/heads/` 加分支名，其中恰好一个 `{branch}` 代表 KMI 分支，不能有别的花括号、空白或控制字符。`lunar` vendor 不写，它锁定本地克隆的 `main` 分支；`lunar` 以外不写 `ref` 的条目，不论是有特性的仓库还是没有特性的 vendor，同样锁在本地克隆的 `main` 上。 |
| `tag` | 只给不带 `ref` 的条目写（和 `ref` 同写报 `config.invalid`）：tag 名，由字母、数字、`.`、`_`、`+`、`-` 组成、用 `/` 隔开，每段不以 `.` 开头、不以 `.lock` 结尾。写了就改锁本地克隆 `refs/tags/<tag>` 剥到的提交，不锁 `main`（[下文](#lunarlock-里的-vendor-列表)）。可选。 |

`lunar` 是放特性的主 vendor 仓库。成员 vendor 随仓库一起来，不写在这里。`lunar` 以外不写 `ref` 的条目像 `lunar` 一样锁在一个提交上。这个提交的根 `vendor.toml` 写了 `namespace` 时它是[有特性的仓库](#其他有特性的仓库)，否则是没有特性的 vendor。写了 `ref` 的条目是源码仓库，
每个 KMI 分支锁定一次（[源码仓库 vendor](#源码仓库-vendor)）。旧版本的 `[vendor]` 表报错（`config.vendor_table`），
报错信息里给出替换写法。它原来的 `generate_modinfo`、`subsystem_menus` 开关挪到了 `[general]`。

### 源码仓库 vendor

`lunar` 以外的 vendor 目前只放模块组（[group.md](group.md)）。它每个分支根目录的 `vendor.toml`：

- `id` 等于 `lunar.toml` 里的条目，`branches` 列出这个提交的 KMI 分支（或 `"*"`）；
- `namespace` 在 `groups/` 之下，比如 `groups/qcom`；两个这样的 vendor 的命名空间不能重叠（不能相同，也不能一个在另一个里面）；
- 不写 `members`、`skip`、`plugins`；`requires` 只能写 `lunar.toml` 列出的 vendor。暂不支持可选依赖表，也暂不支持 `features = false` 条目，没有 `features = false` 条目能点名它。

它的仓库里没有特性（任何位置都没有 `manifest.toml`），也没有顶层 `allow/`。违反任何一条都报错，说明“暂不支持”，不会被忽略。
提交里每个 `<目录>/group.toml` 是一个模块组，ID 为 `<namespace>/<目录>`；仓库根目录的 `group.toml` 报错。带 `[msm]` 表的
`group.toml` 是 lunar 构建的组，必须通过它的检查（[vendor 模块组](../reference/build.md#厂商模块组module_groups)）；
其他的必须是脚本的格式：只能有 `id`、`description`、`branches`、`base_config`、`member`、`amend`、`schema` 这些键，`id` 等于组 ID，
写了 `branches` 时要列出这个 KMI 分支。

`--vendor-dir` 给 lunar 的仓库读工作树，写 `<id>=` 时给其他有特性的仓库读（[多个有特性的仓库](#多个有特性的仓库)）。

## `lunar.lock` 里的 vendor 列表

```toml
vendor = [
  {
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "project",
    id = "lunar",
    url = "https://github.com/Lunation-Studio/lunarkernel_vendor_oss",
  },

  {
    branch = "android14-6.1",
    commit = "245bc430dfcd348a8bccc7aedb50e2b881f39219",
    from = "project",
    id = "qcom",
    ref = "refs/heads/lunar/android14-6.1",
    url = "https://git.example.com/src-qcom",
  },
]
```

`lunar vendor lock` 把 `lunar` vendor 和其他每个不写 `ref` 的条目的提交设成各自本地克隆 `main` 分支的提交（这样的行没有 `branch` 也没有 `ref`，每个 ID 至多一行）。`lunar` 和其他有特性的仓库的行变了，或它的 URL 缺 `features = true` 时，这个提交还必须在它 URL 的 `main` 分支上（[trust.md](trust.md#插件来源)）。不带 `--vendor-dir` 的构建导出锁定的提交。
旧版本的 `[vendor]` 表报错（`lock.vendor_table`），报错信息里给出提交号不变的替换写法。

除 `lunar` 外，每个已锁、不写 `ref` 的条目的种类都在它的锁定提交上读。读不出时（克隆不在了、克隆里没有这个提交，或那里的根 `vendor.toml` 解析不了），
这个条目可能是有特性的仓库，所以特性索引停下并说明原因，锁审计也不跑（`lunar vendor check` 里是一条 `N-UNCHECKED`
提示，`lunar check --all` 的 `lock` 节是 `unavailable`）。只有 lunar 一个有特性的仓库的项目也一样：已锁的没有特性的
vendor 克隆不在了，不管有没有插件行都是这样。

写了 `tag` 的条目锁在本地克隆 `refs/tags/<tag>` 剥到的提交上，不管工作树和所在分支（都不警告），行上记 `tag`（`tag = "v1.0.0"`）；按 KMI 分支锁的行不许有（`lock.invalid`）。不写 tag 的锁照旧写出，锁版本仍是 4（不认识 `tag` 的 lunar 读不了带它的行）。本地克隆没有这个 tag 报 `vendor.commit_missing`，`next` 是 `lunar vendor update <id>`。写之前 `lunar vendor lock` 不为 tag 联网：

1. 上一份锁把同一 ID、URL、`tag` 锁在别的提交上，就是 tag 被挪了：`vendor.tag_moved`，什么都不写。`lunar.toml` 里换了 `tag` 不算挪，它的行（包括插件行）重新锁。
2. 缓存里有索引（[index.md](index.md#缓存)）收了条目的 URL 和这个 tag 时，提交必须等于索引钉的，收它的索引之间也必须一致，否则 `vendor.index_mismatch`，什么都不写。缓存读不了、没有索引收这个 URL 或这个 tag，打一行 `note:`（没有和索引核对）。

读锁定提交的构建在 `build.json` 里这个仓库在 `vendors` 的那行记 `tag`，用 `--vendor-dir` 的不记。行的 `tag` 和 `lunar.toml` 的条目不一致（一边有一边没有也算）时，读 vendor 的地方报 `vendor.lock_mismatch`；`lunar lock --tool` 和 `lunar external lock` 不查。

源码仓库 vendor 每个 KMI 分支一项：`branch` 是 KMI 分支，`ref` 是把 vendor 的 `ref` 里的 `{branch}` 替换后的结果。
KMI 分支取项目 `sources/` 里各个 `kmi.branch` 的值。`lunar vendor lock` 按顺序对每个 KMI 分支在本地克隆里解析 ref
（和读取 `lunar` 的本地 `main` 一样）；克隆里没有这个 ref 的 KMI 分支跳过并给出警告（用 `git branch lunar/<branch>
origin/lunar/<branch>` 建分支），一个都没有的 vendor 报 `vendor.not_locked`。锁里已经钉住、但克隆里已经没有对应 ref 的 KMI 分支报
`vendor.commit_missing`：不完整的克隆不会删掉钉住的提交。只有 KMI 分支离开 `sources/`，或 vendor 离开 `lunar.toml` 时，对应项才会删除。
`lunar vendor lock` 会删掉 `lunar.toml` 已不再列出的 vendor 的项，连同它们的组和插件。`url` 或 `ref` 与 `lunar.toml`（模板展开后）
不一致的项，在用到时报 `vendor.lock_mismatch`；行的种类和它在 `lunar.toml` 里的条目不符（条目写了 `ref` 而行没有 `branch` 和 `ref`，或反过来）也一样。同一个 ID 两种行都有是 `lock.invalid`。`lunar vendor lock` 锁某个 ID 时先删掉它另一种的全部行（连同组和插件行），所以换种类不留旧行。`lunar` 项和其他每个不写 `ref` 的条目（有特性的仓库或没有特性的 vendor）的项既没有 `branch` 也没有 `ref`；其他项两者都有，每个 vendor 的每个分支只锁定一次。

这些提交里的模块组记在 `group` 表里，和 `plugin` 表一样由提交推导出来：

```toml
group = [
  {
    branch = "android14-6.1",
    builder = "lunar",
    commit = "245bc430dfcd348a8bccc7aedb50e2b881f39219",
    from = "vendor:qcom",
    id = "groups/demo/wifi",
    path = "wifi",
  },
]
```

`id` 是 `groups/` 加若干段，每段由字母、数字、`.`、`_`、`+`、`-` 组成；`path` 是组在仓库里的目录，`builder` 是 `lunar`（带 `[msm]`
的 `group.toml`）或 `scripts`，`from` 指向同一 `branch`、同一 `commit` 锁定的 vendor。每个 ID 每个分支只锁定一次。
其他写法都是 `lock.invalid`。lunar 只读写锁版本 4：先读 `version`，别的版本在解码其他内容之前就是 `lock.invalid`（提示写了手改第 3 版锁的办法，见 [errors.md](errors.md)）。

vendor 声明的插件（没有特性的 vendor 也算）随它一起锁定，`plugin` 表里每个插件一项：

```toml
plugin = [
  {
    name = "zram-tune",
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "vendor:lunar",
    path = "tools/zram-tune",
    permission = "sandbox",
  },
  {
    name = "lunar-rust",
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "vendor:lunar",
    hooks = [
      "scan",
      "generate",
      "inspect",
    ],
    path = "plugins/lunar-rust",
    permission = "sandbox",

    gates = {
      inspect = [
        {
          codes = [
            "kmi.kcfi_mismatch",
          ],
          id = "hooks",
          units = "built",
        },
      ],

      scan = [
        {
          codes = [
            "E-RUST",
          ],
          id = "unsafe",
          units = "feature",
        },
      ],
    },

    inspect = {
      dwarf = {
        symbols = [
          "lunar_rust_vh_",
        ],
      },
      markers = {
        image = {
          symbols = [
            "lunar_rust_vh_",
          ],
        },
        objects = {
          sections = [
            ".rodata..lunar_kcfi",
          ],
          symbols = [
            "lunar_rust_vh_",
          ],
        },
      },
    },
  },
]
```

`name` 是插件名，也是 `path` 的最后一段。`from` 指声明这个插件的 vendor，`commit` 是这个 vendor 的锁定提交。

`hooks` 列出 `plugin.toml` 的钩子阶段，`gates` 取它的 `[gates]` 表。`inspect` 取 `[inspect]` 表，列出 lunar 在对象文件和镜像里找的标记。没有相应声明时省略。`lunar vendor lock` 为带钩子的插件锁定 `hooks` 和 `gates`，为回答 `inspect` 钩子的插件锁定 `inspect`。见[构建钩子](../reference/plugins.md#构建钩子)和 [inspect 阶段](../reference/plugins.md#inspect-阶段)。

锁版本是 4。旧版 lunar 拒绝含新增字段的行。钩子所需的字段缺失时，插件的状态为 `not_locked`。运行 `lunar vendor lock` 补齐。`from`
指向锁里没有的 vendor 或按 KMI 分支锁定的 vendor、提交不等于那个 vendor 的提交、`scope` 不是排好序的 vendor ID 列表，或者两项同名，都是 `lock.invalid`。
项目自己的插件从不锁定。
作用在别的仓库的 vendor 上的插件（没有特性的 vendor 的、lunar 仓库的或别的有特性仓库的）有 `scope`，也就是这些 vendor 排好序的 ID（为空时不写；[trust.md](trust.md#插件的作用范围)）。`lunar vendor lock` 用锁定的提交算它，写进它的 JSON 里 `plugins` 各项的 `scope`，变宽时要确认。判一个插件行「锁上了」比的是 `name`、`from`、`path`、`commit`、`permission`、`hooks`、`gates` 和 `inspect`，不比 `scope`；`scope` 另外检查（将作用在锁行没有记录的 vendor 上的插件不可用，`lunar vendor check` 和 `lunar check --all` 的 `lock` 节把 `scope` 和现算结果不同的行报成 `vendor.lock_mismatch`）。

## 命令行

- `lunar vendor lock` 先锁 `lunar`，再按 ID 锁其他不写 `ref` 的条目，最后锁源码仓库 vendor。每个 vendor 的声明插件也一并锁定。
- 不写 `ref` 的条目用本地克隆的 `main`。有 `tag` 时用 tag。工作树有改动或不在 `main` 上时发出警告。
- 写入前检查候选锁中的项目 vendor 图、插件 `scope`、`network` 或 `host` 插件行的来源和 Rust 插件的每个 Cargo 输入。有特性仓库的锁行变化或 URL 缺 `features = true` 时，还联网核对提交来源。任一检查失败就不写锁。
- 每个 vendor 打一块。`lunar` 和没有特性的 vendor 每个插件一行，带目录和权限。被覆盖的插件也各打一行。
  源码仓库 vendor 每个 KMI 分支一行，带提交、新增/变更/未变/不存在，以及模块组的个数。JSON 文档有 `schema_version`、`vendors`
  （先是 `lunar` vendor，然后是形状相同的没有特性的 vendor，字段和以前一样，只是写了 `tag` 的条目有 `tag`、没有 `branch`；然后是每个源码仓库 vendor，带 `id`、`url`、`local`、`ref`、`branches`、`dirty`、
  `dirty_files`、`warnings`）和 `removed`（从锁里删掉的 vendor）。
- `lunar vendor show` 列出每个 vendor：条目、锁、本地克隆的状态、本地 `vendor.toml` 摘要，包括它的 `requires` 和成员 vendor。
  根和成员的 `requires` 在 JSON 中保留字符串和表，文本中将可选项显示为 `lunar-beta (optional, oems/beta)`。没有特性的 vendor 的 `namespace` 显示为 `(without features)`，并列出它的插件；其他有特性的仓库像 `lunar` 一样显示它的 `vendor.toml`。`lunar` 条目的克隆是没有特性的 vendor 时显示错误。写了 `tag` 的条目在 JSON 里有 `tag`、`locked_tag`、`local_tag`（本地克隆里 tag 剥到的提交），文本里用 `tag <tag>` 代替 `local main`，`state` 拿锁和本地 tag 比，从不和本地 `main` 比（克隆没有 `main`、或 `main` 领先，都是 `in sync`）；克隆里没有这个 tag 时，`state` 说怎样取回，和 `vendor.commit_missing` 一样但不带 `lunar vendor lock`，因为锁行已经写着这个发布；缓存里的索引给它的 URL 提供了更新的可用发布时，`note` 带 `lunar vendor update <id>` 说明。
  源码仓库 vendor 还列出 `ref` 和每个锁定的 KMI 分支的提交、模块组和状态。
- `lunar vendor check` 还会从本地克隆重新读取每个源码仓库 vendor 锁定的每个提交，把 `lunar vendor lock` 会拒绝的问题、以及和 `group`
  表不一致的组报为 `E-VENDOR`。没有本地克隆的 vendor 给出 `N-UNCHECKED` 提示。它不访问网络。`lunar check --all` 不跑这一部分。
  它还按 `lunar.lock` 检查项目 vendor 图，并另作一项锁审计：只用锁定的提交（不用工作树和 `--vendor-dir`）算每条插件行的 `scope`，不同的行都报 `vendor.lock_mismatch`；读不到锁定的提交时，这里给 `N-UNCHECKED` 提示。`lunar check --all` 把审计作为它的 `lock` 节来跑，锁定的提交读不到时这一节为 `unavailable`，它的 `vendor` 节仍检查工作树（[commands.md](commands.md#lunar-check---all)）。
- `--vendor-dir [<id>=]<目录>`（`build`、`vendor list`、`vendor check`、`vendor bless`、`vendor render`、
  `profile show`、`device gaps`、`explain`、`check --all`、`allow`、`dev start`、`plugin fetch` 和命令插件）读工作树而不是 `lunar` vendor 锁定的提交。不写 ID 时指 `lunar`。第一个 `=`
  之前是合法 vendor ID 才当 ID，目录名本身带 `=` 时写成 `./a=b`。`build`、`profile show`、`device gaps`、
  `explain`、`check --all`、`allow list` 和 `plugin fetch` 每个有特性的仓库可给一次，其他仓库写它的条目 ID（[多个有特性的仓库](#多个有特性的仓库)）；
  `lunar.toml` 里没有或写了 `ref` 的 ID 报 `vendor.unknown`。只读一个仓库的命令只给一次，给 `--vendor <id>`
  选中的（或由它的 ID 选中的）仓库；ID 和 `--vendor` 不同报 `vendor.directory_invalid`。根 `vendor.toml` 没有 `namespace`、或 `id` 不是 `lunar` 条目的树，在任何命令读它之前就被拒绝。
- `lunar schema vendor` 输出 JSON Schema。
- `lunar build --plan`、`lunar explain`、`lunar check --all` 会写出每个特性属于哪个 vendor，见 [commands.md](commands.md)。

错误码见 [errors.md](errors.md)。

## 兼容

第一次公开发布前（`0.x`）格式可能改，每次都给迁移办法。1.0 之后：只加可选字段时 `schema`
不变，用了新字段的文件要写 `lunar_version`；改名、删字段、改语义升 `schema`，lunar 能读当前和上一个 schema。
