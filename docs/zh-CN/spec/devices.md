# 机型数据仓（`devices`）

状态：已开始；1.0 之前。英文原文：[devices.md](../../en/spec/devices.md)，两者不一致时以英文版为准。

机型数据仓放原厂模块集的元数据：每个模块集一份 `meta.toml`（`lunar modules extract` 写的那份）和一份
`release.toml`（归档在哪里）。归档本身，也就是从真机固件里提取的厂商模块，是 Release 附件，不进 git。
项目在 `lunar.toml` 里列出数据仓，`lunar.lock` 按提交锁定每个数据仓，`lunar devices fetch` 下载并导入
项目各机型要用的模块集。这样构建就知道，它的原厂模块检查是不是对着某个锁定提交所描述的模块集做的。

## `lunar.toml`

```toml
devices = [
  {
    ref = "main",
    url = "https://git.example.com/device-data",
  },
]
```

- `url`（必填）：一个可接受的仓库 URL（[trust.md](trust.md#接受的-url)），可以是 `https://`、
  `ssh://` 或 `user@host:path`。`file://` 和本地路径不收。规整后 URL 相同的两条会报错。
- `ref`（必填）：`lunar devices lock` 解析的分支、tag 或提交，写法同 `external`（`main`、
  `refs/heads/main`、`refs/tags/<tag>` 或 40 位十六进制；大写的提交按小写锁定，和 `external` 一样）。
- 写了未知键会报错。不写 `devices` 就是项目没有机型数据，构建照旧用 `LUNAR_HOME/modules/` 里装好的模块集。

每个 URL 和 vendor 一样要信任（`kind` 为 `devices`，[trust.md](trust.md#什么要信任)），
也永远不算 lunar 的默认地址。

## `lunar.lock`

```toml
devices = [
  {
    commit = "c4c43ef…",
    from = "project",
    ref = "main",
    url = "https://git.example.com/device-data",
  },
]
```

`devices` 表是 `lunar.lock` 第 2 版新加的（第 1 版的 lock 带它是 `lock.invalid`，`devices = []` 也算）。
每条有 `url`、`ref`、`commit`（40 位十六进制）和 `from`（`lunar.toml` 里的条目写 `project`）。条目按
URL 排序。规整后 URL 相同的两条、不被接受的 URL、提交写错、未知的 `from` 都是 `lock.invalid`。这张表
的改动是 `devices` 类的信任改动，按规整后的 URL 比较：新数据仓要在 `trust.toml` 里（或在终端里确认），
只有已信任的数据仓换提交，才能在没有终端时写入（[trust.md](trust.md#什么时候写-lunarlock)）。

## 仓库格式

```
devices.toml
gki/<模块集>/meta.toml
gki/<模块集>/release.toml
ogki/<模块集>/meta.toml
ogki/<模块集>/release.toml
```

`devices.toml`：

```toml
schema = 1
name = "lunarkernel testdata"
visibility = "private"
```

- `schema`（必填）：`1`。
- `name`（必填）：不能为空；`lunar devices show` 显示它。
- `visibility`（必填）：`private` 或 `public`，决定 Release 附件怎么下载。
- 写了未知键会报错。

`gki/` 或 `ogki/` 下的每个目录是一个模块集，两个文件都要有。`meta.toml` 就是模块集自己的
`meta.toml`：`name` 必须等于目录名，`flavor` 必须等于它所在的目录（`gki` 或 `ogki`）。里面的
`qemu_skip` 就是 `lunar verify qemu --modules` 用的那份（见下）。`release.toml`：

```toml
file = "aurora-OS3.0.305.0.WNACNXM.tar.gz"
module_set = "aurora-OS3.0.305.0.WNACNXM"
packed_with = "lunar 0.1.0"
sha256 = "f83100a9…"
size = 56811601
tag = "modules-aurora-OS3.0.305.0.WNACNXM"
```

- `tag`、`file`（必填）：本仓库的 Release 和其中的附件，即 `lunar modules pack` 写出的归档。只用字母、
  数字、`.`、`_`、`+`、`-`，不以 `.` 或 `-` 开头。
- `sha256`（必填，64 位小写十六进制）和 `size`（必填，字节，不为 0）：归档的。
- `url`（可选）：归档的 `https://` 地址，代替 Release 附件。
- `module_set`（可选）：必须等于目录名。`packed_with`（可选）：仅供参考。
- 写了未知键会报错。

`meta.toml` 的 `partitions` 写了 `lunar modules import` 不读的分区（只认 `vendor_boot`、`vendor_dlkm`、
`system_dlkm`）是 `devices.invalid`，这样数据仓不会列出 lunar 装不上的模块集。目录名按 git 存的原样读，
不带引号，所以不合格的目录名会报出来，不会被跳过。`gki/`、`ogki/` 下不是 UTF-8 的名字也会报。

其他文件和目录（README、`compare/`、`.github/`）不管。lunar 按锁定提交读仓库，从不读工作树，找到的
每个问题都报成 `devices.invalid`，`at` 写 `<规整后的 url>@<提交>:<文件>`。同一个仓库的 `gki/` 和
`ogki/` 里有同名模块集是 `devices.invalid`，`devices` 里两个仓库有同名模块集是 `devices.duplicate_set`。

## `lunar devices`

```sh
lunar devices lock
lunar devices show
lunar devices fetch [--profile <profile>]...
```

`lock` 解析每一条的 `ref`，用结果替换 `lunar.lock` 的整张 `devices` 表，所以从 `lunar.toml` 删掉的
数据仓也会从 lock 里消失。写 lock 要过 [trust.md](trust.md#什么时候写-lunarlock) 的信任检查。
JSON 文档的 `repositories` 是 `{ url, ref, commit, previous_commit }` 的列表。

`fetch` 把每个数据仓的锁定提交浅取（只取元数据）到 `LUNAR_HOME/cache/devices/<url>/` 的裸仓库里，
`<url>` 是规整后的 URL，字母、数字、`.`、`_`、`-` 以外的字符都换成 `_`。lock 里没有按 URL 和 `ref`
锁定的条目时，命令在取任何东西之前以 `devices.not_locked` 停下。取不到的数据仓只是警告，其他照常。然后
对要的每个模块集：有数据仓提供、本机副本缺失或不一致（见下）就安装。归档下到 `LUNAR_HOME/tmp/` 里
新建的专用目录（每次新建、只有属主能进、文件也是新建的），下载超过 `release.toml` 的 `size` 就停。按
`release.toml` 核对大小和 sha256，再照 `lunar modules import` 解开并核对。暂存的模块集名字对、`partitions`
等于数据仓 `meta.toml` 的，才替换本机副本，否则本机装好的什么都不动。下载或导入失败时，在 stderr 上警告、
记一条 `failed`，命令继续，退出码 0：缺机型数据让构建降级，不让它停。失败记在该数据仓裸仓库旁，每个锁定
提交一份（`lunar-failed/<提交>/<模块集>.toml`，带归档的 sha256），之后在这个提交上构建会说下载失败和原因。
取成功只删自己这个提交的记录，别的提交上取不动它。记录本身或它所在的目录是符号链接时，一律不读、不经它写、不删。

- 带 `--profile`：每个 profile 的 `device` 和 `stock` 对应的模块集（`<device>-<stock>`）；profile 没写
  `stock` 时取这个机型的所有模块集。没有机型的 profile 不加任何模块集。
- 不带 `--profile`：项目所有机型的所有模块集（`boards/device/*/stock/` 下的每个 stock 文件）。

`release.toml` 写了 `url` 就走 HTTPS 下载。否则数据仓必须在 github.com 上。`visibility = "public"`
时 lunar 下载 `https://github.com/<owner>/<repo>/releases/download/<tag>/<file>`，`private` 时它先跑
`gh api --hostname github.com repos/<owner>/<repo>/releases/tags/<tag>`，再跑
`gh api --hostname github.com -H 'Accept: application/octet-stream' repos/<owner>/<repo>/releases/assets/<id>`，
所以要装好并登录 GitHub CLI（它自己读 `GH_TOKEN`，`--hostname` 让 `GH_HOST` 改不了请求去的主机）。
HTTPS 下载拒绝重定向到不是 `https://` 的地址。错误、失败原因和 `build.json` 里的下载地址都不带查询串和
片段，因为签名链接的查询串就是凭据。机型数据只有 `fetch` 联网，构建从不联网。

`fetch` 的 JSON 文档有 `repos`（每个 `{ url, commit, network, path, error? }`；提交早已取到时
`network` 为 false）和 `sets`（每个 `{ module_set, action, url?, reason? }`）。`action` 是：

| `action` | 含义 |
| --- | --- |
| `up_to_date` | 早已安装且一致。 |
| `installed` | 下载并导入。 |
| `replaced` | 下载并导入，替换了不一致的副本。 |
| `local` | 不在任何数据仓里；照用本机副本。 |
| `missing` | 不在任何数据仓里，也没装。 |
| `unread` | 不在任何读到的数据仓里，而 `devices` 里有一条没读到（没锁定或没取到）：那个数据仓可能提供它，所以不说 `local` 或 `missing`；`reason` 说是哪一条。 |
| `failed` | 下载或导入失败；`reason` 说明原因。 |

`show` 列出 `devices` 的每一条：`url`、`ref`、`commit`（锁定的提交，没有就是 `null`）、`fetched`、
`path`（裸仓库）、`devices.toml` 的 `name` 和 `visibility`（取到之后才有，否则 `null`）和 `sets`，
每个 `{ name, flavor, state, tag, file, size }`，`state` 为 `matches`、`differs` 或 `missing`。JSON
文档的 `repositories` 就是这个列表。`show` 不联网。

模块集「已安装且一致」指 `LUNAR_HOME/modules/<模块集>/meta.toml` 存在，并且它的 `partitions`（模块和
清单的哈希）等于数据仓 `meta.toml` 里的。`qemu_skip` 和其他字段不算，所以数据仓改 `qemu_skip` 不需要
新归档。

## 原厂模块检查的状态

`lunar build` 和 `lunar build --plan` 的构建前检查决定原厂模块检查（对着原厂模块集的
`E-SLOT-STOCK`、`E-REPLACE-STOCK`、`E-MODULE-NAME`、`E-FLAVOR`）跑不跑。它只读已经取到的数据仓。结果在
`build.json` 里记成 `stock`（基线构建没有），在 `lunar build --plan` 里是 `preflight.stock`：

| 字段 | 含义 |
| --- | --- |
| `status` | `checked`、`local`、`partial` 或 `unchecked`。 |
| `set` | 机型的模块集，profile 有机型时才有。 |
| `url`、`commit` | 提供这个模块集的数据仓（`lunar.toml` 里写的 URL）和它的锁定提交。 |
| `reason` | 检查为什么没跑（`unchecked`）或只跑了一部分（`partial`），或 `local module set, not locked`（`local`）。 |

- `checked`：一个已锁定、已取到的数据仓提供这个模块集，本机副本和它一致。
- `local`：模块集装在本机，但没有数据仓提供它，或者项目没有 `devices`。检查照跑，对着一个没人锁定的
  模块集；构建打印一行 `note:`。
- `partial`：检查和 `checked` 或 `local` 一样跑了，但模块集的载入列表读不全，`E-SLOT-STOCK` 和
  `E-MODULE-NAME` 没跑。`url`、`commit` 保留，`reason` 给出原因（本机模块集时排在
  `local module set, not locked` 后面，构建也照样打印那行 `note:`）。
- `unchecked`：检查不跑，`N-UNCHECKED` 说明 `stock module checks not done: <原因>` 给出下面之一：
  - profile 没有机型；
  - 没有合并到 stock 文件；
  - 没配机型数据（`lunar.toml` 的 `devices`），模块集也没装；
  - 有数据仓没锁定，或锁定的是别的 `ref`（跑 `lunar devices lock`）；
  - 有数据仓没取到锁定提交（跑 `lunar devices fetch`）；这一条在「本机手装的模块集算 `local`」之前判断，
    因为那个数据仓可能就提供它；
  - 模块集不在任何数据仓里，也没装；
  - 数据仓提供这个模块集，但本机没装，或本机副本不一致（跑 `lunar devices fetch --profile <profile>`）；
    上次 `lunar devices fetch` 在锁定提交上取它失败时，原因里写明失败和为什么。

已取到的数据仓提供这个模块集时，`E-FLAVOR` 从数据仓的 `meta.toml` 读发布线，不论本机装没装、一不一致，
本机副本写的 `flavor` 和它不同也不读。

发版 channel 也一样降级：`unchecked` 或 `partial` 从不让构建停下，不论哪个 channel。更新日志用一行说明
状态。数据仓解析不了，或两个数据仓有同名模块集，是错误（`devices.invalid`、`devices.duplicate_set`），不是降级。

## `qemu_skip`

`lunar verify qemu <build> --modules <模块集>` 不加载模块集 `qemu_skip` 列出的模块。已取到的数据仓提供
这个模块集时，用数据仓 `meta.toml` 里的 `qemu_skip` 替换本机副本里的，否则用本机副本的。本机副本的
`meta.toml` 写的是别的模块集名时拒绝（`moduleset.name_mismatch`），所以跑的模块和用的 `qemu_skip` 都是给定
的那个模块集的。每条有
`module`（不带 `.ko` 的模块名）、`reason`（必填）和 `reviewed`（可选，`YYYY-MM-DD`，最近一次对着 QEMU
运行核对这一条的日期；别的写法在任何读这份 `meta.toml` 的地方都报错）。让内核崩溃的模块，会在报告和终端里
给出建议条目，`reviewed` 为运行当天，lunar 从不自动写入。

`lunar modules qemu-skip <模块集> add|remove` 编辑没有数据仓提供的本机模块集。对已取到的数据仓里的模块集
（装没装都一样），它以 `moduleset.data_repo` 报错，并指出要改的那个文件（`<flavor>/<模块集>/meta.toml`）。
`list` 显示数据仓的条目和它们的出处。

## 已知局限

- 构建读已取到数据仓的锁定提交和 `LUNAR_HOME` 里装好的模块集，不再核对归档。
- 不写 `url` 时只认 github.com 的 Release；别的主机要在 `release.toml` 里写 `url`。
