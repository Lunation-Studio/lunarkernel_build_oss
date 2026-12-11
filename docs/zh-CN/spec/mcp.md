# MCP 服务

状态：起头，1.0 之前。英文原文：[mcp.md](../../en/spec/mcp.md)，两者不一致时以英文版为准。

`lunar mcp` 通过 Model Context Protocol（MCP）把 lunar 提供给 AI agent：检查命令、构建内核、在 QEMU 里启动、做 KMI 检查和打包内核的命令，
项目里锁定的命令插件提供的只读命令，以及在用户同意每一次调用之后才运行的发布、清理、信任仓库和锁定的命令。每个工具运行一条带 `--json` 的 lunar 命令并返回它的文档，文档会先摘要，以便放进模型的上下文。工具就是下面这份封闭的清单加上插件工具，
没有能运行任意 lunar 命令的工具。错误用 [errors.md](errors.md) 里的错误码；工具返回的 JSON 文档就是
[commands.md](commands.md) 和 [cli.md](../cli.md) 里各命令的文档。

它不做的事：不碰设备（不跑 `adb`、`fastboot`），也没有任何工具会在不先问用户的情况下写项目里受版本控制的文件或 `lunar.lock`。`build`、`verify_qemu`、`kmi_check` 和 `package` 用 `--locked` 运行 lunar，会在 `LUNAR_HOME` 下新增构建、报告和包，和在终端里运行同样的命令一样。
`publish`、`clean`、`trust_add` 和 `lock` 会写项目的 `trust.toml` 和 `lunar.lock`、删除 `LUNAR_HOME` 里的树，或导出一份快照，而且只在用户同意了这一次调用之后才运行（[先问用户的工具](#先问用户的工具)）。没有对应 `trust init`、`trust add --features` 或 `network` 和 `host` 插件级别的工具。
服务自己只在项目的 `.lunar/mcp/` 下写。它自己不读项目或 vendor 的任何文件，lunar 的文档里有什么，它就知道什么。

## 启动服务

```sh
lunar mcp [--project <dir>] [--home <dir>] [--runner container|host] [--toolchain lock|system]
          [--warn <code>] [--allow <code>] [--allow-tool-mismatch]
```

服务在 stdin 和 stdout 上说 MCP，直到客户端关闭 stdin。只支持 Linux，属于 `lunar` crate 的 `mcp` cargo
feature，默认开启；不带它的构建里 `mcp` 仍是保留的命令字。两个 MCP 协议版本都能用：`2025-11-25`，以及无状态的
`2026-07-28`。

全局选项 `--project`、`--home`、`--runner`、`--toolchain`、`--warn`、`--allow` 和 `--allow-tool-mismatch`
会传给服务运行的每一个 lunar（[cli.md](../cli.md)）。`--project` 传的是服务找到的项目根，`--home`
传绝对路径。服务本身不会交给 `lunar.lock` 钉住的 lunar，但它运行的每个子进程会，和任何 lunar 命令一样
（[commands.md](commands.md#交给钉住的-lunar)）：工具清单来自提供服务的 lunar，结果来自钉住的 lunar。
钉住的 lunar 比 `--locked` 旧时会拒绝它（`cli.usage`），所以在 `lunar.lock` 钉上认得它的 lunar 之前，`build`、`verify_qemu`、`kmi_check` 和 `package` 都会失败。同样，在 `lunar.lock` 钉上带 `clean --dry-run` 的 lunar 之前，`clean` 会失败。带 `vendor_dir` 的 `check` 会在 `--only` 里逐个写出各节，在 `lunar.lock` 钉上认得其中每一节的 lunar 之前也会失败。

没有项目时（当前目录和父目录里没有，也没有 `--project`）服务照样启动。此时它不保存文档，隐藏作为 job 运行的工具（`check`、`build`、`verify_qemu`、`kmi_check`、`package`、`publish`、`clean`、`lock`）、`trust_add` 和 job 工具，也不提供插件工具。
需要项目的工具返回 lunar 的 `project.not_found`。

## 工具

每个工具接收一个对象，拒绝未知参数（`cli.argument_invalid`，退出码 4）。数组参数最多 256 项。`vendor_dir` 是代替锁定提交来读取的 vendor 工作树，格式 `[ID=]DIR`（`ID` 指带 feature 的仓库，默认 `lunar`；相对的 `DIR` 从项目根算起）。它是字符串，除 `feature_check` 外也可以是这类字符串的数组，每项对应一个 `--vendor-dir`。lunar 在这样的工作树里就地读取的钩子插件，和每个钩子插件一样在沙箱里运行（[plugins.md](../reference/plugins.md)）。`check --all` 的 format 部分会在主机上运行 lunar 工作树的 `scripts/fmt.sh`，所以带 `vendor_dir` 的 `check` 运行除 `format` 外的每个部分，并拒绝 `only: ["format"]`。工作树的格式请在终端里检查。工作树里的 feature 源码和在终端里一样，在 runner 里构建。

| 工具 | 运行 | 参数（必填的加粗） |
| --- | --- | --- |
| `project` | 六条命令，各是文档的一部分：`config show --resolved`、`vendor show`、`device list`、`sources list`、`profile list`、`doctor` | 无 |
| `plan` | `build <profile> --plan` | **`profile`**；`channel` 或 `version`（二选一）；`day_number`（从 1 起）；`until`（`configure`）；`vendor_dir` |
| `explain` | `explain <subject>` | **`subject`**；`kind`（`feature`、`symbol`、`module`、`code`）；`profile`；`vendor_dir` |
| `profile` | `profile show <profile> --resolved` | **`profile`**；`origin`（`--origin`）；`vendor_dir` |
| `features` | `vendor list` | `query`（ID 或别名的子串，不分大小写）；`prefix`（目录）；`branch`；`mode`（`builtin` 或 `module`）；`vendor`。过滤作用在结果上 |
| `feature_check` | `vendor check [ids...]` | `ids`；`source`；`vendor_dir`；`min_level`（`error`、`warning`（默认）、`note`） |
| `device` | `device show <device> <branch>` | **`device`**、**`branch`**；`resolved`（默认 true：`--resolved`） |
| `device_gaps` | `device gaps <device> <branch>` | **`device`**、**`branch`**；`profile`；`strict`；`vendor_dir`；`include_ok` |
| `render` | `vendor render <id>` | **`id`**；`mode`（`builtin` 或 `module`）；`with`（feature ID，各传一个 `--with`）；`paths` |
| `check` | `check --all` | `offline`（默认 true：`--offline`）；`only`（`vendor`、`lock`、`profiles`、`devices`、`format`、`allow`、`pins`、`index`；带 `vendor_dir` 时是除 `format` 外的每个部分，各对应一个 `--only`）；`strict`；`vendor_dir`；job 参数 |
| `build` | `--locked build <profile>` | **`profile`**；`channel` 或 `version`（二选一）；`day_number`（从 1 起）；`jobs`；`vendor_dir`；`qemu`（`auto`（默认）、`skip`：`--no-qemu`、`require`：`--require-qemu`）；`until`（`configure`）；job 参数 |
| `verify_qemu` | `--locked verify qemu <build>` | **`build`**（构建 ID，或 profile 名，取它最新的构建）；`modules`（模块集）；`all`、`ignore_kmi`（只与 `modules` 一起用）；`qemu_timeout`（秒，1 到 86400：`--timeout`）；`jobs`；job 参数 |
| `kmi_check` | `--locked kmi check <build_id>` | **`build_id`**；`baseline`（目录）；job 参数 |
| `package` | `--locked package <build_id>` | **`build_id`**；job 参数 |
| `publish` | `--locked publish vendor --list`，或在用户同意后 `--locked publish vendor --out=<root>/.lunar/mcp/publish/<id>` | `list`（默认 true；false 为导出）；job 参数 |
| `clean` | 在用户同意后，`--locked clean` 加 `--work`、`--dist`、`--cache`、`--all` | `work`、`dist`、`cache`、`all` 至少一个（各为 true 或 false）；job 参数 |
| `trust_add` | 在用户同意后，`--locked trust add <url>` | **`url`**（`https://host/path`、`ssh://host/path`、`user@host:path` 或 `host/path`）；`plugins`（`none` 或 `sandbox`：`--plugins`） |
| `lock` | 在用户同意后，`lock --tool`、`vendor lock`、`devices lock` 或 `external lock [ids...]` | **`kind`**（`tool`、`vendor`、`devices`、`external`）；`ids`（只与 `external` 一起用）；job 参数 |
| `job_status`、`job_result`、`job_cancel` | 不运行命令，读某个 job | **`job_id`** |

`jobs` 是从 1 起的数字，或 `auto`、`half`、`all`（`--jobs`）。job 参数是 `wait_seconds`（0 到 50，默认 25）和 `timeout_minutes`（1 到 360；默认值见 [Job](#job)）。
除 `job_status` 和 `job_cancel` 外，每个工具还接收 `view`、`sections`、`offset` 和 `limit`（见[结果的形状](#结果的形状)）。

用 `--locked` 运行 lunar 的工具，在命令会改动 `lunar.lock` 时以 lunar 的 `lock.locked` 失败。这时请在终端里运行那条命令（或 `lunar lock`），检查并提交 lock，再调用工具。
没有 `--bless`、`--keep-work`、`--plan` 和 `package --force` 对应的参数。

单个工具的说明：

- `project` 是第一个该调的。它的文档有 `project`（项目根）、`tool_mismatch`（`lock.tool_mismatch` 的消息，某个部分碰到时只说一次），
  以及每个部分一个键：`config`、`vendor`、`devices`、`sources`、`profiles`（只有 profile 名）和 `doctor`（不是 `ok` 的主机检查）。
  每个部分是去掉 `schema_version` 的 lunar 文档；失败的部分是 `{"error": {"code", "message"}}`，不影响其他部分。
  `mcp.exit_code` 是各部分里第一个非零的退出码。
- `plan` 和 `build` 在频道模板含 `{n}` 时读取该线公开仓库的发布 tag，除非 `day_number` 给出了它。`build` 还会拉取缺少的源码和工具链，`package` 拉取钉住的 AnyKernel3。
  `check` 只在 `pins` 一节用网络，`offline` 会跳过它。这四个工具标为 open-world。
- `feature_check` 列出有 `min_level` 及以上问题的 feature；按级别和错误码的计数覆盖全部问题。
- `render` 给出各文件的路径、大小和 `appended` 标记；`paths` 里点名的文件带完整文本，放不下时是 `{"truncated": true, "bytes": N}`。
  `paths` 必须是相对路径。
- `device_gaps` 列出 `gap` 和 `unchecked` 条目；`ok` 条目只计数，除非给 `include_ok`。
- job 工具只给不支持 tasks 扩展的客户端（见 [Job](#job)）。
- `publish` 对 vendor 仓库的锁定提交运行项目的 `publish` 命令（一个命令插件，[cli.md](../cli.md)）。带 `list` 时什么都不写。导出写到项目里新建的目录 `.lunar/mcp/publish/<id>/`，`<id>` 的格式同 job ID，由服务命名，客户端不能传别的路径。导出会一直保留，直到被删除。
- `clean` 先用同样的标志运行 `lunar clean --dry-run`，最多 5 分钟（它要计算每棵树的大小；没跑完时是 `mcp.timeout`）。什么都不会删时，它的文档就是结果，和任何工具的结果一样保存，不问用户。否则问题里列出路径和大小（最多 20 个路径，再给还有多少），说明 job 删除的是那些种类的树在它启动时所含的东西，并点明 `work` 和 `all` 的 worktree 清理，以及 `all` 可能执行的 `podman system reset`。
- `trust_add` 每次调用处理一个 URL，传的是规范化之后的，和 `trust.toml` 存的一样。存储形式 lunar 不会接受回来的 URL 是 `cli.argument_invalid`，消息里不复述这个值，因为它的任何位置都可能带着密钥。不带 `plugins` 时，`trust.toml` 已有的条目保持原来的级别，新条目得到 `none`。它同步运行，每个服务同一时间只处理一个调用。
- `lock` 是唯一不带 `--locked` 运行 lunar 的工具。`kind: "tool"` 钉住服务用来启动命令的 lunar 二进制（`lunar lock --tool`，它从不交给别的 lunar）。问题里会写出那个文件，因为服务启动之后重新构建可能已经替换了它。`trust.toml` 没有列出的来源，或高于仓库级别的插件，会以 lunar 的 `trust.unconfirmed` 失败，这时先调用 `trust_add`。`plan` 和 `lock` 可能用网络。

## 插件工具

`lunar.lock` 按声明锁定、要求已满足且权限为 `sandbox` 的 vendor 插件，会把它在 `plugin.toml` 的 `[mcp.<command>]` 里列出的每条命令
（[plugins.md](../reference/plugins.md)）提供为工具 `plugin_<command>`。服务从 `lunar plugin list` 得知这些命令：客户端列出工具时运行一次，
每次调用插件工具之前再运行一次，所以调用只会运行当前清单里有的工具。不提供的有：项目插件的命令、权限为 `network` 或 `host` 的插件的命令、
有 lock 或要求问题的插件的命令、输入 schema 不可用的命令，以及不止一个插件提供的命令（不管是哪种插件，lunar 这时都拒绝这条命令）。

- 工具的输入 schema 是插件的 schema 文件（JSON 对象 schema），没有时是不接收参数的对象。服务不按它检查参数，由插件检查。
- 调用同步运行 `lunar <command> --input=<参数的 JSON>`（最多 64 KiB），和其他工具一样（[其他工具](#其他工具)）。插件在沙箱里运行，没有网络，
  只能只读地看到源码。结果是命令的文档，按通用规则摘要。lunar 会对它实际运行的插件再查一次：插件要在 `[mcp.<command>]` 里提供了这条命令，
  而且输入 schema 可用；否则拒绝 `--input`（`cli.argument_invalid`）。
- 描述以插件名和 vendor 开头，其余是插件自己的文字。
- 服务把全部参数交给插件，自己不加任何参数，所以插件工具没有 `view`、`sections`、`offset` 和 `limit`。它的完整文档和其他文档一样保存。
- 插件工具标为只读、非破坏性、非 open-world。

## 先问用户的工具

`publish`（导出时）、`clean`、`trust_add` 和 `lock` 在运行前用 elicitation 表单询问用户：一段只读文字和一个布尔字段 `confirm`（标题 "Confirm"，默认 false）。文字说明将运行什么（导出目录；`clean` 会删除的路径和大小；`trust_add` 规范化后的 URL 和插件级别；`lock` 会写什么）、项目根，以及 lunar 命令行，其中可打印 ASCII 以外的每个字符都会转义。它不带任何凭据和文件内容。

- 只有声明了带 `form` 的 `elicitation` 能力的客户端才会列出这些工具（协议 `2025-06-18` 的客户端那样声明时不带 `form` 和 `url`，也算）。别的客户端调用它们会以 `mcp.not_exposed` 失败，什么都不运行。
- 只有用户接受表单且 `confirm` 为 true 时工具才运行。用户拒绝、关掉表单、接受但 `confirm` 为 false、服务读不懂回答，或客户端无法提问，都以 `mcp.declined` 失败，什么都不写入。
- 在协议 `2026-07-28` 上，第一次调用回答 `input_required`，表单放在 `inputRequests` 的键 `confirm` 下，句柄作为 `requestState`。客户端询问用户，再用 `inputResponses` 里的回答和同一个 `requestState` 再次调用该工具。句柄是 128 位随机数。服务把展示过的命令行按句柄保存 15 分钟，同时最多保存 32 个问题，最旧的先丢，句柄只能用一次。只有重试是同一次调用时，服务才运行问题里展示的内容：同一个工具、服务自己追加之前的同一条命令行、同一个时限。其他重试，或未知、已用过、已过期的句柄，都重新询问。
- 在协议 `2025-11-25` 上，服务发送 `elicitation/create`，在调用内等待回答；取消调用就是拒绝。
- `publish`、`clean` 和 `lock` 作为 job 运行（[Job](#job)），所以从不与项目的另一个 job 同时运行。已有 job 在运行时，它们在询问用户之前就以 `mcp.job_busy` 失败。终端里的构建或同步工具仍可能与它们同时运行。
- 提问不会往项目里写任何东西：服务只有在用户同意之后，才创建它的 job 目录，导出时还会创建 `.lunar/mcp/publish/`。
- lunar 用 `--json` 运行，自己不问任何问题。需要信任的来源只有在 `trust.toml` 列出时才会接受，所以 `lock` 只写用户信任过的东西。`trust_add` 最多授予 `sandbox`，不提供 `features = true`。

这个提问不是安全边界：客户端可以不经人回答它（客户端的钩子、脚本）。它防的是模型误写，和终端里 lunar 的 `[y/N]` 一样。确认针对的是命令行，不是它读的文件：提问和运行之间对 `lunar.toml` 或 `trust.toml` 的改动会生效，和在终端里一样。

## 结果

结果是 lunar 的 JSON 文档，放在 `structuredContent` 里。当且仅当文档有 `error` 键（`code`、`message`、`at`、`why`、`hint`、`next`、
`exit_code`，同 [errors.md](errors.md)）时，它才是错误（`isError: true`）。服务自己的失败是同样形状的错误文档。第一个键不是
`schema_version` 的文档，或者根本没有文档，都按 `mcp.child_failed` 处理，stderr 的末尾放在 `why` 里。

服务在最后加一个键 `mcp`：

| 字段 | 含义 |
| --- | --- |
| `exit_code` | 运行的 lunar 的退出码（没有退出码或服务自身的错误时为 `null`） |
| `stderr` | 它 stderr 里的 `warning:` 和 `note:` 行：最多 20 行、合计最多 4 KB，每行截到 300 个字符，去掉控制字符，去重 |
| `full_document` | 已保存的完整文档的路径（保存了的话） |

返回了文档的调用还会给出指向它的资源链接（`lunar://out/<name>`）。

## 结果的形状

默认结果是**摘要**：第一个键是 `schema_version`，然后是 `view: "summary"`、`omitted`（每个截断了的列表的键路径及其长度）、
工具自己的键和 `mcp`。摘要最多 16 KB 紧凑 JSON，含 `mcp`。错误文档始终原样给出。

| 工具 | 摘要 |
| --- | --- |
| `plan` | `features` 给数量、按层的计数和 ID；`patches` 和 `warnings` 给计数；`patch_overlaps` 给数量和前几个文件；`preflight.findings` 给数量、按错误码的计数和前几条发现（先错误后警告），带 `code`、`level`、`at`、`file`、`line` 和 `message` |
| `profile` | `features` 只留 `id`、`mode` 和 `layer`；`config`、`values` 和 `cmdline` 给计数 |
| `features` | `total`、`matched` 和一页匹配的 feature；`prefix` 对应的 subsystem，或它们的数量 |
| `feature_check` | 按级别和错误码的 `counts`、`total`、`matched`，以及一页有 `min_level` 及以上问题的 feature 和它们的问题 |
| `device_gaps` | 按状态的 `counts`、`matched` 和一页条目 |
| `render` | 如上的文件列表 |
| `check` | 每一节的 `name`、`status`、`errors`、`warnings` 和 `reason`；error 和 warning 级的问题（先 30 条，错误在前）带所属的节，note 只计数；`allow` 给 `total`、`permanent` 和 `expiring` |
| `build` | `build` 给 `build_id`、`profile`、`version`、`kernel_release`、`runner`、`jobs_used`、`total_seconds`、`image_bytes`、各阶段的 `name` 和 `seconds`、`ccache`（`hits`、`misses`、`hit_rate`）、前 10 条警告、作为计数的 `features` 和 `modules`，以及 `suppressed`；`kmi` 给 `passed` 和前 10 条失败与警告 |
| 其他工具 | 下面的通用规则 |

通用规则适用于上面没点名的每个键，所以 lunar 新增的字段不用改这里就能摘要：不超过 2 KB 的数组和不超过 4 KB 的对象保持原样，更大的数组变成
`{"count", "first"}`，更大的对象逐键摘要，字符串截到 500 个字符。规则找不到它期望的字段时（钉住的 lunar 较旧，或 `schema_version`
不同），退回通用规则。

摘要超限时，规则用更小的样本（10、3、然后没有）、更小的页（最小到页的六十四分之一）和更短的字符串（200 个字符）重来，再然后把每个大数组或大对象换成它的数量。
最后是顶层各键的数量。连这个也放不下时，结果是 `{"view": "summary", "truncated": true, "bytes": N}`。

分页的工具（`features`、`feature_check`、`device_gaps`）从 `offset` 起列出 `limit` 条（`limit` 默认依次为 50、50 和 100，最大 10000）。
页里有 `offset`，还有剩余条目时有 `next_offset`。

| 参数 | 效果 |
| --- | --- |
| `view: "full"` | 完整文档加 `mcp`，不超过 64 KB 时给出；否则是 `{"view": "full", "truncated": true, "bytes": N}` |
| `sections` | 不给摘要，而是原样给出这些键路径上的值：`{"view": "sections", "sections": {...}, "missing": [...], "mcp": ...}`。路径用点号分隔，数组下标也算（`preflight.findings`、`sections.0.problems`）。最多 64 KB，否则 `{"view": "sections", "truncated": true, "bytes": N}`；`sections` 优先于 `view` |
| `offset`、`limit` | 给分页工具的列表分页；对不分页的工具，它们给 `sections` 点名的数组分页，形如 `{"count", "offset", "items", "next_offset"}`。分页工具只在调用方给了 `limit` 时才切 `sections` 里的数组 |

回答是 `truncated` 时，可以请求更小的 `sections`、翻页，或读取已保存的完整文档。

## 已保存的文档

成功调用的每份文档在整形之前，先完整保存到 `.lunar/mcp/out/<tool>-<UTC 时间戳>-<4 位十六进制>.json`（例如
`plan-20261206T101500Z-3fa9.json`），`mcp.full_document` 是它的路径。文档保留 24 小时，最多保留最新的 50 份。可以作为资源
`lunar://out/<name>` 读取。job 的结果只保存一份，名为 `<tool>-<job ID>.json`，读几次都一样。错误文档不保存。它的 message 和 `why` 截到
2000 字节，其他字符串截到 500 字节，`next` 最多 10 条、每条 300 字节，截完仍超过 16 KB 的错误去掉 `why` 和 `next`。保存失败时，
`mcp.stderr` 里有一行 `note:` 说明。

`.lunar/mcp/` 以 0700 创建，带一个忽略其中全部内容的 `.gitignore`。服务打开项目下的每一级目录时都不跟随链接，并要求目录属于 lunar 的用户，
创建文件时用排他方式。它在那里读的文件必须是属于 lunar 用户、只有一个名字的普通文件，链接、硬链接、FIFO 和设备文件都拒绝。不满足这些的
`.lunar/mcp` 会以 `runtime.failed` 失败。

## Job

`check`、`build`、`verify_qemu`、`kmi_check` 和 `package` 要几分钟到一个小时，所以各自作为 job 运行，比发起它的调用活得久。`publish`、`clean` 和 `lock` 也作为 job 运行，这样它们从不与项目的另一个 job 同时运行。job 在项目的 `.lunar/mcp/jobs/<id>/` 里，ID 是
`<UTC 时间戳>-<4 位十六进制>`。

- 每个项目同时只运行一个 job，不论是哪个工具。已有 job 在运行时用相同参数（同一条 lunar 命令行，含服务的全局选项；`view`、`sections`、`wait_seconds`
  和 `timeout_minutes` 不算）调用正在运行的 job 的工具，返回的是那个 job。其他情况以 `mcp.job_busy` 失败，会提问用户的工具也一样，它在提问之前先查有没有正在运行的 job。
- 支持 tasks 扩展的客户端得到一个 task，task ID 就是 job ID。用 `tasks/get` 读结果（没有 `tasks/result`），用 `tasks/cancel` 停止。
  结果按发起 job 的那次调用要求的形状给出（`view`、`sections`、`offset`、`limit`）。轮询间隔是 10 秒，保留时间一天。这些客户端看不到 job 工具。
- 其他客户端最多等 `wait_seconds`（默认 25，最大 50）。已完成的 job 像其他工具一样回答，仍在运行的 job 回答它的状态：`job_id`、`tool`、
  `status`、`started`、`seconds` 和 `poll_after_seconds`（10）。之后轮询 `job_status`，用 `job_result` 读结果，它像发起 job 的工具一样整形结果
  （`view`、`sections`、`offset`、`limit`）。
- `status` 的取值：`running`、`succeeded`、`failed`、`cancelled`、`lost`。`job_cancel` 请 job 的监督进程停止它，等它停下或等满 5 秒后回答状态。
  取消了的 job，结果是它的状态，不是文档。
- job 运行 `timeout_minutes` 后会被结束，报 `mcp.timeout`（默认 `build` 90 分钟，`verify_qemu` 60 分钟，其余 30 分钟；最大 360）。lunar 在 stdout 或 stderr 上输出超过 64 MiB 时也会被结束（`mcp.child_failed`）。job 比服务活得久，
  同一项目之后的服务能找到它们。job 保留一天，最多保留最新的 20 个，已经不在的 ID 是 `mcp.job_unknown`。
- 只有监督进程会停止 lunar：取消、超时或输出过多时，它杀掉 lunar 和 lunar 启动的所有进程，包括已经离开 lunar 进程树的（它们的环境变量里带
  `LUNAR_MCP_JOB`，值每次运行都不同；同时清空了环境变量的进程找不到）。lunar 把这个变量留在运行器给构建的环境里，
  所以 make、编译器、QEMU 和容器里的进程也带着它。lunar 正常结束后留下的进程会继续运行，但不会让项目一直忙，因为锁只归监督进程持有。
- 监督进程在记下结束之前就消失的 job（被外部杀掉，或机器重启）读作 `lost`，结果是 `mcp.child_failed`，监督进程打印过的内容放在 `why` 里。
  lunar 随监督进程一起结束（内核的父进程退出信号），但 lunar 启动的进程可能继续运行，直到下一个 job 启动。启动之前，服务会杀掉所有带着某个没有记下结束的 job 的标记的进程。每个 job 目录的 `marker` 里存着它的标记，以及 job 目录和 jobs 目录各自的设备号、inode，
  所以从别的项目拷来或挪来的 job 目录（job 运行时做的备份）不会指向那个项目的进程。带标记的进程被杀 10 秒后还没死（卡在不可中断的系统调用里）时，
  新 job 不启动，报 `mcp.job_busy`。启动过程在找这些进程时，锁里不写任何 job，另一个启动会等待或以 `mcp.job_busy` 失败。
- 取消正在等待的客户端的 `tools/call` 只会停止等待，不会停止 job。

job 运行的 lunar 命令和服务自己运行的一样，由工具表构造：监督进程会重新检查保存的参数，从不运行 job 目录里的命令行。

## 其他工具

其他工具同步运行：

- 同时最多运行 4 个子进程；更多的调用等待空位。
- 子进程从启动算起运行超过 30 秒就会被杀，报 `mcp.timeout`。`clean` 提问前运行的 dry run 有 5 分钟。
- 每个子进程在自己的进程组里运行，标准输入是 `/dev/null`，不经过 shell。超时、调用被取消或被丢弃时，整个进程组一起被杀。
- 子进程在 stdout 或 stderr 上输出超过 64 MiB 时立刻被杀，报 `mcp.child_failed`。

## 资源和 skill

| URI | 内容 |
| --- | --- |
| `lunar://skills/lunar/SKILL.md` | 工具的使用方法。作为名为 `lunar` 的 MCP skill（skills 扩展）和资源提供 |
| `lunar://docs/errors.md` | [errors.md](errors.md)，编进这个 lunar 的版本 |
| `lunar://docs/commands.md` | [commands.md](commands.md)，编进这个 lunar 的版本 |
| `lunar://out/<name>` | 已保存的完整文档；`application/json` |

## 工具注解

`build`、`verify_qemu`、`kmi_check`、`package`、`publish`、`clean`、`trust_add` 和 `lock` 是 `readOnlyHint: false` 和 `idempotentHint: false`。其他每个工具（含插件工具）是
`readOnlyHint: true` 和 `idempotentHint: true`。`clean`、`trust_add` 和 `lock` 是 `destructiveHint: true`：它们会删除 `LUNAR_HOME` 里的树，可能降低 `trust.toml` 某个条目的插件级别，并替换和删除 `lunar.lock` 的条目。
其他工具是 `destructiveHint: false`：`build`、`verify_qemu`、`kmi_check` 和 `package` 替换的只是它们自己的输出，
比如同一个构建上一次 `verify_qemu` 或 `kmi_check` 的报告，`publish` 的导出写到新目录。`openWorldHint` 对可能用网络的 `plan`、`check`、`build`、
`package` 和 `lock` 为 true，其余为 false。

## 服务新增的错误码

| 错误码 | 退出码 | 何时 |
| --- | --- | --- |
| `mcp.timeout` | 1 | 子进程运行超过 30 秒（`clean` 的 dry run：5 分钟），或 job 超过它的时限 |
| `mcp.child_failed` | 1 | lunar 没有打印 JSON 文档，或输出超过 64 MiB；它没有启动；调用被取消；job 丢失或没能保存结果 |
| `mcp.job_unknown` | 4 | 这个项目里没有这个 job |
| `mcp.job_busy` | 1 | 有别的 job 在运行或正在启动，或丢失的 job 的进程没有死 |
| `mcp.not_exposed` | 4 | 先问用户的工具被没有声明 form elicitation 的客户端调用 |
| `mcp.declined` | 4 | 用户没有同意某个先问的工具，或无法被询问；什么都没有写入 |

工具运行的 lunar 命令的错误带着它们自己的错误码原样传回，包括 `lock.locked`。被拒绝的参数是 `cli.argument_invalid`。没有项目的服务不列出作为 job 运行的工具、`trust_add`、job 工具和插件工具，
调用它们是协议错误（未知工具），调用当前插件清单里已经没有的插件工具也是。
