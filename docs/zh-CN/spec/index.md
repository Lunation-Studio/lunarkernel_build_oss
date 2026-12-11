# 索引仓库

状态：schema 1，1.0 之前（`0.x` 版本可能改动，每次都给迁移办法）。
英文原文：[index.md](../../en/spec/index.md)，两者不一致时以英文版为准。

*索引仓库*是一个 git 仓库，列出 vendor 和它们的发布，让项目找到 vendor 和每个发布的提交。它只是数据。项目信任什么、插件能做什么，都从锁定的提交本身读（[trust.md](trust.md)、[vendor.md](vendor.md)），从不读索引。

`lunar index check` 和 `lunar index bless` 作用在索引仓库上。在它的根目录（有 `index.toml` 的那个）运行。它们不加载项目。命令见 [cli.md](../cli.md#lunar-index)，JSON 见 [commands.md](commands.md#lunar-index-check-和-lunar-index-bless)，错误码见 [errors.md](errors.md)。

## 布局

```
index.toml            索引允许什么
vendors/<id>.toml     每个 vendor 一个条目，人写
derived/<id>.toml     每个发布声明了什么，由 `lunar index bless` 写
```

别的文件都不读。`vendors/` 和 `derived/` 里只放普通的 `<id>.toml` 文件：链接、目录、别的名字的文件、不是 UTF-8 的名字，都是问题。`index.toml` 必须是普通文件。文件必须是 UTF-8 文本。三种格式都写 `schema = 1`。别的 schema 会被拒绝，消息说明这个 lunar 读哪个 schema。未知的键是错误。

### `index.toml`

```toml
schema = 1
hosts = [
  "github.com",
]
reserved = [
  {
    prefix = "lunar",
    url = "https://github.com/lunar-example/",
  },
]
```

| 键 | 必填 | 规则 |
| --- | --- | --- |
| `schema` | 是 | `1`。 |
| `hosts` | 否 | 条目 URL 可以用的主机，每个是小写的 `host` 或 `host:port`，只列一次。不写这个键就不限主机。 |
| `reserved` | 否 | 条目 `{ prefix, url }`。ID 等于 `prefix` 或以 `<prefix>-` 开头的条目，URL 必须以 `url` 开头。`prefix` 是只列一次的 vendor ID；`url` 是以 `/` 结尾的 `https://` URL，不含用户、查询或片段。 |

索引自己没有名字。项目给它用的索引起名。

### `vendors/<id>.toml`

```toml
schema = 1
id = "lunar-plugins"
url = "https://github.com/lunar-example/plugins"
owners = [
  "alice",
]
releases = [
  {
    tag = "v0.1.0",
  },
  {
    tag = "v0.2.0",
    yanked = "publish fails on lunar 0.3",
  },
]
```

| 键 | 必填 | 规则 |
| --- | --- | --- |
| `schema` | 是 | `1`。 |
| `id` | 是 | vendor ID：小写字母、数字和 `-`，以字母或数字开头。必须等于去掉 `.toml` 的文件名，也等于每个发布根目录 `vendor.toml` 的 `id`。 |
| `url` | 是 | 仓库。只收 `https://` URL，写法照 [trust.md](trust.md) 接受的（不含用户、查询、片段）。设了 `hosts` 时主机必须在里面，并且要符合 `reserved`。规范化后（主机小写、去掉结尾的 `/` 和 `.git`）在索引里唯一，比较时不分大小写：一个仓库一个条目。`id` 不能是别的条目的当前发布所列成员的 ID。 |
| `owners` | 是 | 至少一个名字，每个是一行、不超过 200 个字符、不含控制字符和双向控制字符，只列一次。它们告诉索引的审核人该问谁，lunar 不另作他用。 |
| `releases` | 是 | 至少一个发布，旧的在前。每个是 `{ tag }`，可带 `yanked`。 |

`tag` 是不需要加引号的 git 标签名：由字母、数字、`.`、`_`、`+`、`-` 组成的名字用 `/` 连接，任何一段都不以 `.` 开头、不以 `.lock` 结尾，不含 `..`，不以 `.` 结尾，最长 200 个字符。标签只列一次。`yanked` 是不该再使用这个发布的理由：一行，最长 200 个字符，不含控制字符和双向控制字符。撤回的发布仍留在索引里。

发布是 URL 的一个标签，它的提交在这个 URL 的 `main` 分支上。

### `derived/<id>.toml`

这个文件由 `lunar index bless` 写，不要手改。它为条目的每个发布记下标签指向的提交，以及这个提交声明的、人们挑选 vendor 时会看的内容。它从不决定信任：`lunar vendor lock` 读锁定的提交本身。

```toml
# Written by `lunar index bless`; do not edit.
schema = 1
id = "lunar-plugins"

releases = [
  {
    tag = "v0.1.0",
    commit = "0123456789abcdef0123456789abcdef01234567",
    kind = "plugins",
    name = "Lunar plugins",
    description = "Plugins for lunar",
    license = "Apache-2.0",
    lunar = "0.3",

    requires = [
      {
        id = "other-plugins",
        features = false,
      },
    ],

    plugins = [
      {
        name = "publish",
        version = "1",
        summary = "Publishes a snapshot",
        permission = "host",
        entry = "cargo",
        commands = [
          "publish",
        ],
      },
    ],
  },
]
```

每个发布一行，顺序和条目的 `releases` 一致。一行的键按下面的顺序（空的键省略）：

| 键 | 含义 |
| --- | --- |
| `tag` | 发布的标签。 |
| `commit` | 标签指向的提交：40 位小写十六进制。 |
| `kind` | `features`（有特性的仓库）或 `plugins`（没有特性的 vendor）。 |
| `name`、`description`、`license` | 根 `vendor.toml` 的 `name`、`description` 和 `license.spdx`。 |
| `lunar` | 根 `vendor.toml` 的 `lunar_version`。 |
| `namespace` | 根 namespace：小写字母、数字、`_` 和 `/`，只有条目 `lunar` 可以为空。只用于 `kind = "features"`，且它必须有。 |
| `branches` | 根 `vendor.toml` 的 `branches`。只用于 `kind = "features"`。 |
| `requires` | 根 `vendor.toml` 的 `requires`，照原样：vendor ID、可选表，或带 `features = false` 的表。 |
| `members` | 只用于 `kind = "features"`：每个 public 成员 vendor，写成 `{ id, namespace, requires }`，`id` 是 vendor ID，`namespace` 是小写字母、数字、`_` 和 `/`，不为空。private 成员不列。 |
| `rust` | 只用于 `kind = "features"`：发布里有特性带 Rust 源码时为 `true`，也就是这个特性 `patches/` 以外有文件名以 `.rs` 结尾的文件。这里的特性是有 `manifest.toml`、不在别的特性里面的目录，不算这个仓库的索引跳过的顶层目录和它的插件的 data 目录（[见下](#别家特性仓)）。名为 `*.rs` 的符号链接或子模块也算，因为项目列路径时不看模式。为假时省略；写了 `rust = false` 的文件算手改过。 |
| `plugins` | 发布列出的每个插件：`name`、`vendor`（列出它的成员；根 vendor 的插件没有这个键）、`version`、`summary`、`permission`（有效的那个；没有 entry 的插件是 `none`）、`entry`（`bin`、`exec` 或 `cargo`）、`hooks`、`table`、`keys`（写成 `<table>.<name>`）、`commands`、`reads`、`data` 和 `requires`。每个发布最多 256 个。 |

lunar 会打印行里的文字，所以每个字段都要合它自己的语法，和 lunar 的解析器从发布读时一样：`requires` 的 ID（根和成员的）是 vendor ID，可选项的 namespace 是 `""`（lunar 的根）或成员目录路径，和 `vendor.toml` 一样；插件的 `name` 和它 `requires` 里的插件是插件名，`vendor` 是 vendor ID，`table` 和每个键的两段是小写字母、数字和 `_`、以字母开头，`commands` 是命令名，`reads` 是 `vendor`、`lunar` 或 `plugins`，`data` 是 data 目录名，`requires` 里的特性是特性 ID。`lunar` 是 `X.Y` 或 `X.Y.Z`，`branches` 的每项是 `*` 或分支名，和 `vendor.toml` 一样；`name` 是一行，不含控制字符和 `$`，和 `vendor.toml` 一样，也不含双向控制字符。自由文字（`description`、`license`、插件的 `version` 和 `summary`，以及 `enables`）可以有制表符和换行（`\n` 或 `\r\n`，多行 TOML 字符串会带来），但不能有别的控制字符，也不能有双向控制字符（U+061C、U+200E、U+200F、U+202A 到 U+202E、U+2066 到 U+2069），免得 lunar 打印的文字被藏起来或换了顺序。`hooks`、`permission` 和 `entry` 只取列出的值。

文件的排版必须和 `bless` 写的完全一样：字段按上面的顺序，第一行是头注释。能解析但和 `bless` 会写的不同，就报告为手改过。

因为字段保持顺序，格式化工具不能给 `derived/` 的键排序。索引仓库用 `lunar-style`（`scripts/fmt.sh`、`lunar fmt`）格式化 TOML 时，在仓库根的 `.lunar-style.toml` 里写：

```toml
keep_order_files = ["derived/*.toml"]
```

`keep_order_files` 会替换默认的列表（`**/config.toml`）。索引仓库有上面这一行就够了。要让这些文件完全不被碰，改用 `exclude = ["derived/**"]`。仓库用 `tombi` 时，把 `derived/**` 加进 `tombi.toml` 的 `[files] exclude`，`lunar-style` 也读它。

## 合并后不变的内容

合并进去的就留着。带 `--base` 时，`lunar index check` 把索引和基线提交比较，下面任何一项有变动都会报：

- 条目。不能删除；撤回它的发布。
- 条目的 `url`。仓库搬家是新条目。
- 条目的发布和它们的位置。发布不能删除或挪动；撤回它们。
- derived 的行。合并过的行保持 `bless` 写下的样子，所以已合并标签的提交是固定的。
- `features` 类条目的根 namespace。条目里有 namespace 的每一行，都用条目第一个有 namespace 的行的 namespace；第一个发布只有插件时不定 namespace。这是结构规则（[见下](#namespace-和成员-id)），每次运行都查：合并过的行不变，所以新发布改了 namespace，带不带 `--base` 都会查出来。

合并后可以改：`yanked`（加、改、去）、`owners`、新发布（加在已合并的后面，并带 derived 行）、`index.toml`。`index.toml` 的改动从下一次改动起生效：带 `--base` 的检查按基线的 `index.toml` 判断 `hosts` 和 `reserved`。

## `lunar index check`

```sh
lunar index check [--base <rev>] [<id>...]
```

检查当前目录的索引。它从不构建或运行 vendor 里的任何东西：只读 git 对象和 TOML。

1. 结构，每次运行都做，不联网。读整个工作树：
   - 上面的布局、上限和每个文件的格式；
   - 每个条目的 `id` 是它的文件名、主机被 `hosts` 允许、符合 `reserved`、URL 唯一；
   - 每个条目都有 derived 文件，它的 `id` 是文件名，它的行正好对应条目的标签、顺序相同；每个 derived 文件都有条目；
   - 依赖规则（[见下](#依赖规则)）；
   - 条目之间共享的 namespace 和成员 ID（[见下](#namespace-和成员-id)）。
2. 基线，用 `--base <rev>`。`<rev>` 是仓库里通过了检查的提交（能指向提交的分支或标签也行）。它从 git 对象读，不用 replace refs 和 alternates。基线的索引必须能加载。然后：
   - 策略（`hosts`、`reserved`）取基线的 `index.toml`，不取正在检查的那个；
   - [合并后不变的内容](#合并后不变的内容)里的每一项都和基线比较。
3. 读远端。每个要读的发布都从它的远端读（[见下](#读一个发布)），它的 derived 行必须等于 lunar 在那里读到的。读哪些：
   - 带 `--base`：基线没有的发布，所有条目的都读；给了 `<id>` 时只读这些条目的；
   - 不带 `--base`：`<id>` 点名的条目的每个发布；没点名就不读。

   条目的文件加载不了、`id` 不是文件名、主机或 `reserved` 规则不符、URL 不唯一时，不问它的远端：它自己的问题说明原因。`<id>` 不是条目时是 `index.not_found`。当前目录没有 `index.toml`，或基线的加载不了，命令以 `index.invalid` 停下。`--base` 指不到提交时以 `cli.argument_invalid` 停下；在 CI 里先取基线提交。

结果是一组问题。没有 `error` 级别的问题时退出码是 0，否则是 4。每个问题的代码类别都是 `error`：

| 代码 | 何时 |
| --- | --- |
| `E-INDEX` | 文件违反格式、布局或上限，违反 `index.toml` 的策略（主机、`reserved`）、URL 唯一性、条目 ID 是别的条目的成员，`vendors/` 和 `derived/` 不一致（缺 derived 文件、标签集合或顺序不同、derived 文件没有条目、`id` 不是文件名），或各行违反 [namespace 和成员 ID](#namespace-和成员-id) 的规则（条目各行的根 namespace 不同、两个条目同一个根 namespace、一个成员 ID 在两个条目里）。 |
| `E-INDEX-DEP` | 条目当前发布的硬依赖解析不了（[见下](#依赖规则)）。 |
| `E-INDEX-FROZEN` | 改动了基线合并过的内容（[合并后不变的内容](#合并后不变的内容)）。 |
| `E-INDEX-RELEASE` | 发布读不到远端、违反索引的规则（也包括[别家特性仓](#别家特性仓)的布局），或它的行不是 lunar 读到的。 |

行和 lunar 读到的不同时，报告为 `release <tag>: the row is not what lunar reads at commit <commit> (<keys>); remove the row and run `lunar index bless <id>``，`<keys>` 列出不同的键。

### 读一个发布

读发布是隔离的，和 `lunar vendor lock` 检查提交来源的方式一样：

1. 一个新的、没有模板的临时裸仓库，git 用清理过的环境：系统 git 配置、replace refs、alternates 和调用者的 `GIT_*` 变量（传输用的除外）都不生效。
2. `git ls-remote --get-url` 必须原样给出 URL。被 git 配置改写（`insteadOf`）的 URL 被拒绝。
3. 远端必须公布 `refs/tags/<tag>`。标签用深度 1 取，不跟随 HTTP 重定向（不论用户的 git 配置对这个 URL 怎么写），必须指向提交；取到的提交必须等于远端公布的那个。
4. 提交必须在这个 URL 的 `main` 分支上。
5. 从提交读根 `vendor.toml`，也读成员的 `vendor.toml` 和插件的 `plugin.toml`，用 lunar 自己的解析器。有特性的仓库还要列出提交的树：每个文件、符号链接和子模块的路径和模式。别的文件都不读。

临时仓库合计超过 512 MiB、用时超过 5 分钟，或提交的树的列表（路径、模式和对象 ID）超过 64 MiB（git 在那里被停下），就以问题停下。从发布读的文件最大 1 MiB，必须是普通文件（不能是链接、目录或子模块）。临时仓库事后删除。消息是 lunar 自己的句子。git 打印的内容从不显示，因为它可能含凭据。

发布被拒（`E-INDEX-RELEASE`，在 `vendors/<id>.toml`，消息以 `release <tag>:` 开头）的情形：

- 连不上远端，或没有这个标签；
- 标签不指向提交、读的过程中变了，或它的提交不在 `main` 上；
- 提交根目录没有 `vendor.toml`，或它解析不了、违反 [vendor.md](vendor.md) 的规则；
- 根 `vendor.toml` 的 `id` 不是条目的 `id`；
- 它的 `visibility` 不是 `public`：索引只收 public 的 vendor；
- 它是源码仓库的 vendor（namespace 在 `groups/` 下），索引暂时不收；
- 它有特性，且违反[下面](#别家特性仓)的某条树规则；
- 成员的 `vendor.toml` 缺失或 vendor 集合无效、插件目录没有 `plugin.toml`、`plugin.toml` 解析不了或违反规则，或两个插件同名；
- 没有特性的 vendor 列出带 `embed` 钩子的插件，因为它没有可嵌入的内核特性；
- 发布的插件超过 256 个。

然后按读到的内容生成行。private 成员和它的插件不记录。

### 别家特性仓

有特性的仓库怎么读，由根 `vendor.toml` 决定。`id = "lunar"` 且 `namespace = ""` 的是 lunar 的仓库。别的写了 `namespace` 的根都是别家特性仓（[vendor.md](vendor.md)）：它占一个顶层名字，它的特性、subsystem、组和成员都在这个名字下面。lunar 列出提交的路径，不读特性的任何文件。项目组合这个仓库时会拒的情形，发布也一样被拒：

- 根 namespace 是一个顶层名字，由小写字母、数字和 `_` 组成，不是构建赋予了含义的名字，也不是 `lunar`。空 namespace 属于 `lunar`，`lunar` 也没有别的 namespace。
- 每个成员都在 `<namespace>/` 下面。根以下的每个 `vendor.toml` 都列在 `members` 里。成员目录不是特性目录，也不在特性目录里面。
- 每个放着 `manifest.toml`、`subsystem.toml` 或 `group.toml` 的目录都在 `<namespace>/` 下面。仓库根上的定义算在外面。
- 顶层 `include/` 下的每个路径都在 `include/<namespace>/` 里。

下面几条对每个有特性的仓库都成立，lunar 自己的也一样：

- 树里每个路径都是普通路径：没有反斜杠，没有空的、`.` 或 `..` 的名字。git 拒空的、`.` 和 `..` 的名字；反斜杠是 lunar 自己拒的，Unix 上的 git 允许它。lunar 不排出这样的路径，索引一个也不收。
- 定义读的每个 `manifest.toml`、`subsystem.toml` 和 `group.toml` 都是普通文件，不是符号链接或子模块。
- 每个特性目录里直接放着的 `config.toml`、`build.toml` 和 `README.md`，有的话都是普通文件。别处同名的文件和别的文件一样。
- 插件的 data 目录里，顶上和下面都没有 `manifest.toml`：data 目录里有特性，项目会拒（`<dir>/ is a data directory of plugin <plugin> (vendor <owner>) and holds the feature <feature>`）。

这两条普通文件规则是索引自己的发布规则，不是项目组合的规则。项目从 git 对象读锁定的提交时，符号链接读到的是目标名字的文字；在检出的树里却会跟着链接走，同一个发布就可能有两种读法。子模块两边都拒：项目没法把它当文件读。

本节每条规则不管有多少路径违反，都只报一个问题：问题写出第一个路径，再说还有几个（`(and <n> more such paths)`）。每个路径都算：一个 data 目录里的两个 `manifest.toml` 算两个路径。

找定义的方式和项目一样：不找这个仓库的索引跳过的顶层目录（`.git`、`include`、`allow` 和根 `vendor.toml` 的 `skip`），也不找插件的 data 目录；data 目录的其他文件和项目一样不算进特性。插件的 data 目录是它的每个有效 data 名字，放在它的 vendor 的目录里，以及仓库里每个 require 这个 vendor 的 vendor 的目录里，和项目给的一样。只知道发布里的 public 插件：private 成员的插件的 data 目录当普通目录读，所以在那里索引对发布的判断可能和项目不同。插件目录在跳过的顶层目录里时，插件仍写进行里，但不给 data 目录：项目只在跳过的目录之外找特性用的插件清单。`include/` 不管 `skip` 怎么写都读。判断路径的用时和列表大小成线性。

行里只列 public 成员，所以索引只拿 public 成员和别的条目比（[见下](#namespace-和成员-id)）。项目组合仓库时检查每个 vendor。根 namespace 同时是 lunar 仓库的顶层目录，也由项目在组合时查出：索引为别的条目不读 lunar 的树。

## `lunar index bless`

```sh
lunar index bless [<id>...]
```

为每个点名的条目（不给 id 就是每个条目）写 `derived/<id>.toml`：

- 只读 `vendors/<id>.toml` 里还没有行的发布，读法见[上文](#读一个发布)，为每个加一行，放在已有的行后面，顺序同 `releases`。
- 已有的行逐字节保留，不再读，不管标签现在指向哪里，也不管发布是否已撤回。
- 只在文本变了时才写文件，写成新文件再改名覆盖旧的。`derived/` 不存在时创建。别的都不写。
- 条目有问题就什么都不写。一个发布读不了或被拒，这个条目的行一行都不写（`E-INDEX-RELEASE`）。新行违反 [derived 文件](#derivedidtoml) 的规则（比如文字里有转义字符），或新行让文件超过大小上限，它们的发布也这样被拒，所以 `bless` 写下的 derived 文件能过 `check` 对这个文件的检查（整个索引的总大小只有 `check` 查）。条目自己的文件违反规则、主机或 `reserved` 规则不符、或 derived 文件加载不了（包括是链接、太大或不是 UTF-8 的 derived 文件），就原样不动并报告问题。某行的发布已不在 `vendors/<id>.toml` 里时，这行不删：条目原样不动（`E-INDEX`）。`bless` 只加行，不修复，也不做依赖和基线检查：之后运行 `lunar index check`。
- `index.toml` 坏了时以 `index.invalid` 停下。`<id>` 不是条目时是 `index.not_found`。

退出码和 `check` 一样，0 或 4。看过 diff 再提交。

### 替换被挪动的标签

合并过的行钉住标签的提交，`bless` 不再读它。远端的标签被挪动后，`lunar index check <id>`（不带 `--base`）会读这个条目的每个发布，并报告那一行不是 lunar 读到的。发布从不修改或删除。要发布修好的代码：

1. 撤回旧发布：在 `vendors/<id>.toml` 里给它加 `yanked = "<理由>"`。
2. 在 `releases` 末尾加一个新标签的新发布。
3. 运行 `lunar index bless <id>`。它加上新标签的行，旧行保持原样。

## 依赖规则

检查按项目的 vendor 图解析依赖的方式，解析每个条目的硬依赖。依赖属于条目的*当前发布*：

- 条目的当前发布是它最新的、未撤回的发布。
- 所有发布都撤回的条目，被当作依赖查找时以最新的发布为准，这样撤回不会让依赖它的条目通不过检查。这样的条目自己的依赖不检查。

对每个条目当前发布的 `requires`，以及它列出的每个成员的 `requires`：

- 字符串条目（`"lunar"`）指有特性的 vendor：`features` 类条目的根 ID，或这种条目当前发布的某个成员的 ID。指到没有特性的 vendor，或没有条目提供的 ID，是 `E-INDEX-DEP`。
- `{ id, features = false }` 指没有特性的 vendor：`plugins` 类的条目。没有条目提供的 ID，或有特性的 vendor，是 `E-INDEX-DEP`。
- 可选条目（`optional = true`）跳过。

问题报在 `derived/<id>.toml`，消息是 `release <tag>: vendor <vendor> requires ...`。某个条目或它的 derived 文件加载不了时，它提供什么就不知道，没有别的条目提供的 vendor 要等文件修好之后才报。

## namespace 和成员 ID

`features` 类条目共享索引的 namespace 和 vendor ID。每次运行都不联网检查，报在 `derived/<id>.toml`（`E-INDEX`）：

- 某行的 `namespace` 不是条目第一个有 namespace 的行的：条目的根 namespace 不变。`plugins` 类的行没有 namespace，也不定 namespace。
- 两个条目占同一个根 namespace。条目占它第一个有 namespace 的行的 namespace，不管后来的发布是什么类、撤没撤回。报在 ID 顺序靠后的条目上，点名先占的那个。
- 当前发布的某个成员的 ID 是别的条目当前发布的某个成员的 ID。条目 ID 是别的条目的成员，报在 `vendors/<id>.toml`（见[上文](#vendorsidtoml)的 `id`）。

对成员 ID，所有发布都撤回的条目也以最新的发布为准，所以撤回不让出成员 ID，和不让出 namespace 一样。成员要挪成单独的条目，先在旧仓库的新发布里把它移出去。

## 上限

| 项 | 上限 |
| --- | --- |
| 条目（`vendors/` 里的文件） | 2000 |
| `derived/` 里的文件 | 2000 |
| 一个文件 | 1 MiB（1048576 字节） |
| `index.toml`、`vendors/` 和 `derived/` 合计 | 64 MiB |
| 标签、`yanked` 理由或 owner | 200 个字符 |
| 一个发布的插件 | 256 |
| 读一个发布的各临时仓库合计 | 512 MiB |
| 一个发布的树的列表 | 64 MiB |
| 读一个发布的时间 | 5 分钟 |

超过大小上限的文件不读。超过 2000 个文件后，那个目录的其余文件不读。总量超限时，从那里起的文件不读，只报一个问题。每个上限都是 `E-INDEX` 问题（插件数、临时仓库和路径名是 `E-INDEX-RELEASE`）。

## JSON Schema

`lunar schema index` 打印 `index.toml` 的 JSON Schema，`lunar schema index-entry` 打印 `vendors/<id>.toml` 的；已提交为 [index.schema.json](../../en/spec/index.schema.json) 和 [index-entry.schema.json](../../en/spec/index-entry.schema.json)。Schema 管键和它们的形式；文件之间的规则（URL 唯一、`hosts`、`reserved`、`vendors/` 和 `derived/` 一致、不变规则）由检查管。`derived/` 没有 schema，它只由 `bless` 写。

## 持续集成

每个拉取请求都用它的基线提交运行检查，给任务只读令牌且不给 secret：

```sh
git fetch origin "$BASE_SHA"
git cat-file -e "$BASE_SHA^{commit}"
lunar index check --base "$BASE_SHA"
```

`--base` 让基线的 `index.toml` 作为策略，把拉取请求的改动和已合并的内容比较，并且只读取这个拉取请求新加的发布。改动了 `vendors/` 和 `derived/` 以外文件（工作流、`index.toml`）的拉取请求，维护者要更仔细地审，因为这些文件能改变检查的判断依据。

## 读取索引

项目从 lunar 用户的缓存读索引。`lunar vendor search`、`lunar vendor info` 和 `lunar plugin search` 读它们，`lunar index update` 和 `lunar index list` 管理缓存。这些命令在项目里和项目外都能运行。命令见 [cli.md](../cli.md#lunar-index)，JSON 见 [commands.md](commands.md#读取索引的命令)。

### 读哪些索引

- 官方索引名为 `lunar`，是 `https://github.com/Lunation-Studio/lunarkernel_index_oss`。每个项目最先读它，项目外只读它。它在 `trust.toml` 里不需要条目。
- `lunar.toml` 的可选键 `index` 列出更多索引，每项 `{ name, url }`（[project.md](../reference/project.md#lunartoml)）。项目在官方索引之后按列表顺序读它们。`name` 是小写字母、数字和 `-`，在列表里唯一，且不是 `lunar`。`url` 是 `https://` URL，不是官方索引，也不重复列出。每个 URL 都需要 `trust.toml` 条目（kind 为 `index`，见 [trust.md](trust.md)）；构建不在 `build.json` 里记录索引。

索引只当数据读：项目信任什么，从锁定的提交读，从不读索引。

### 缓存

缓存由 lunar 用户的所有项目共用。目录是 `$XDG_CACHE_HOME` 下的 `lunar/index`；`XDG_CACHE_HOME` 没设或不是绝对路径时，是 `$HOME/.cache` 下的 `lunar/index`。两者都不是绝对路径时没有缓存，命令以 `index.unavailable` 停下。

```
index/
  lock            写缓存时持有
  <key>/          裸仓库：索引的 main 分支，在 refs/lunar/index
  <key>.toml      记录：schema、url、fetched
```

`<key>` 是规范化 URL（[trust.md](trust.md)）的 SHA-256 的前 32 位十六进制数字，所以一个 URL 对应一份缓存。记录有 `schema`（1）、`url`（规范化 URL）和 `fetched`（最近一次取回结束的时间，UTC，如 `2026-12-07T06:50:43Z`）。记录缺失、解析不了、`schema` 不同或写的是另一个 URL 时，只是 `fetched` 为空。

只有对其他用户和对项目都安全时，lunar 才用缓存：

- 目录 `lunar`、缓存目录、每个 `<key>` 目录和每个记录都必须属于 lunar 的用户，且组和其他用户不能写。该是目录或文件的地方如果是链接就拒绝，lunar 不跟随那里的链接。
- 它们上面的每个目录（按写下的路径，也按其中链接指向的地方）都必须属于 root 或 lunar 的用户，且其他用户不能写，除非有粘滞位（组可以写）。否则别的用户可能替换路径的一部分。
- 缓存从不在项目里面：解析后落在项目根里的缓存目录被拒绝。

缓存违反其中任何一条都是 `index.unavailable`（退出码 1）。取回时 lunar 不跟随链接地创建 `lunar` 和缓存目录，它们和每个 `<key>` 都以 `0700` 创建，不管 umask 是多少。第一次取回之前什么都不创建，文件从取回的提交的对象里读，不检出任何东西。

### 取回

取回把索引的 `main` 分支取进一个新的裸仓库，成功后用它替换 `<key>/`，提交在 `refs/lunar/index`。所以缓存只存一个提交，取回失败时缓存保持原样。取回持有缓存目录的锁文件，所以两个 lunar 命令不会同时写缓存。发现锁被占用的命令打印一条提示并等待。读缓存不加锁。它的隔离方式和 `lunar index check` 读一个发布时一样：

- git 在清理过的环境里运行，裸仓库不带模板创建。
- `git ls-remote --get-url` 必须打印 URL 本身。被 git 配置改写（`insteadOf`）的 URL 被拒绝，改写不能把 lunar 引到别的仓库。
- 不跟随 HTTP 重定向。
- 只取 `main`，深度为 1，不取标签和子模块。没有 `main` 的远端取不了，取到的提交必须是远端为 `main` 公布的那个。
- 取回超过 512 MiB 或 5 分钟就停止。

取回失败只给 lunar 自己的一句话，不给 git 打印的内容，因为那里可能带凭据。

### 哪些命令取回

`lunar index update` 取回项目的每个索引。`lunar vendor search`、`lunar vendor info` 和 `lunar plugin search` 每次都先取回，除非带 `--offline`；带 `--offline` 时它们只读缓存，`lunar index list` 则始终只读缓存。从未取回过的索引这时是 `unavailable`。

取回失败时，命令读那个索引的缓存（如果有），并在标准错误上警告：索引是 `cached`，`reason` 说明为什么没取回。没有缓存时索引是 `unavailable`。留下的缓存也加载不了时，索引是 `invalid`，`reason` 写出两个原因。只有读到的索引才算：一个索引都没读到的命令以 `index.unavailable`（退出码 1）停下。

### 坏文件

坏文件只让它的条目失效。索引按 `lunar index check` 的方式加载，违反规则的条目（解析不了的文件、不一致的 `vendors/` 和 `derived/`、不被接受的 URL）被跳过。每个都是索引在 `problems` 里的一个问题，也是标准错误上的一条警告。`index.toml` 缺失或加载不了的索引是 `invalid`：它的条目一个都不用。其他索引照常读。

### 多个索引

索引按条目的 URL 合并（规范化后不分大小写比较），不按 ID：

- 第一个列出某 URL 的索引给出这个 vendor，包括它的 `id`、owner 和发布。之后列出这个 URL 的索引只确认它的发布，记在 `also` 里。
- 两个索引把同一个标签钉到两个不同的提交，就是冲突：两个提交都不用。冲突的发布被标出，选它是 `index.conflict`（退出码 4）。
- 任何索引都能撤回（yank）一个发布，一个索引撤回的发布对所有索引都是撤回的。多个索引撤回的发布显示第一个索引的理由。
- 两个索引为两个不同的仓库列出同一个 ID 时，这个 ID 有歧义：只给 ID 的命令以 `index.ambiguous`（退出码 4）停下并列出候选。再写上索引，`<index>/<id>`，如 `lunar/lunar-plugins`。未知的索引是 `index.not_found`，没读到的索引是 `index.unavailable`。

### 最新可用发布

一个 vendor 的最新可用发布，是没被撤回、没有冲突、所需的 lunar 不比当前 lunar 新的发布里最新的一个（按 `derived/` 记录的它声明的 `lunar`）。只有可用的发布才会在不点名时被选中。`lunar vendor search` 把它显示为 `tag`，`lunar vendor info` 显示为 `latest`；vendor 没有可用发布时，它们改为描述最新的发布，这个字段为空。只有更新的 lunar 才读得了的更新发布，标为 `needs lunar <version>`。

搜索接受若干词，每个词（不分大小写）都是 vendor 的某个 ID（任何索引里的）、名称或描述，或某个插件的名称或命令的一部分时，vendor 才匹配；这些由显示的那个发布声明。
