# 构建链插件

英文原文：[plugins.md](../../en/reference/plugins.md)，两者不一致时以英文版为准。

在构建完成后运行检查的插件协议 v1。

不是每个构建都要做的检查（第一个是 zram 压力检查，它在官方插件 vendor 里）放在核心之外，做成插件。核心只提供发现、上下文、执行、结果校验，以及插件可以调用的服务命令（目前只有 `lunar qemu run`）。协议类型在 `crates/plugin-api`，核心和 Rust 插件共用。

- **发现**在三个地方找插件：项目的 `[plugins] paths`、各 vendor 声明的插件（vendor 仓库里的各 vendor，以及 `lunar.toml` 里没有特性的 vendor，见下）。lunar 没有自带的插件。`lunar.toml` 的 `[plugins] paths` 可省略，默认 `["plugins"]`，相对项目根。同一个目录出现两次只找一次，不存在的目录跳过。每个路径下一层子目录里有 `plugin.toml` 的算一个插件，`lunar plugin new` 的暂存目录（`.<名>.<pid>.<n>.new`）除外。名字必须等于目录名，匹配 `^[a-z0-9][a-z0-9-]{0,62}$`。两个路径里有同名插件是配置错误（退出码 4），报出两个目录。`plugin.toml` 不许有未知字段：`schema = 1`、`name`、`version`、可选的 `description`、可选的 `permission`（见**权限和沙箱**）、可选的 `timeout`（见**超时**）、可选的 `table` 和 `[keys]`（见 [Profile 键](#profile-键)）、可选的 `hooks`、`data`、`[gates]` 和 `[inspect]`（见 [构建钩子](#构建钩子)）、`[entry]` 里 `bin = "<二进制名>"`（依次在 `lunar` 所在目录和 `PATH` 里找，找不到时提示 `cargo build -p <名>`）、`exec = ["<插件目录内的相对路径>", <固定参数>…]`（不许 `..`、绝对路径，必须可执行）或 `cargo = "<包名>"`（lunar 构建一个 Cargo 包，也就是插件自己的插件目录。只有 vendor 的插件可以用，项目插件写了它，lunar 会拒绝，见 **vendor 的 Rust 插件**），三选一。注册键的插件可以不写 `[entry]`，两者都没有的插件，lunar 会拒绝。可选的 `requires` 写插件需要的插件和特性（见 [Requires](#requires)）。`lunar plugin list --json` 使用 `summary`，`lunar plugin show --json` 的 `manifest` 使用 `schema_version` 和 `summary`。两个命令都显示每个插件的 `permission` 和 `from`（`project` 或 `vendor:<id>`）。`lunar vendor add --global` 给用户装的 vendor 的插件是命令的第四个来源，不用于构建（[全局插件](#全局插件)）。
- **格式和第一个插件**：`lunar schema plugin`、`lunar schema plugin-context` 和 `lunar schema plugin-result` 打印 `plugin.toml`、`context.json` 和 `result.json` 的 JSON Schema（draft 2020-12）。提交的副本是 [plugin.schema.json](../../en/spec/plugin.schema.json)、[plugin-context.schema.json](../../en/spec/plugin-context.schema.json) 和 [plugin-result.schema.json](../../en/spec/plugin-result.schema.json)，由测试保证它们是最新的。`plugin.toml` 的 schema 和 lunar 一样拒绝未知键，另外两个允许未知键，因为协议只会加字段，读取方忽略不认识的字段。schema 表达不了的仍由 lunar 把关：插件名等于它的目录名，`result.json` 写的是上下文里的插件和构建，它的 artifacts 必须存在。`lunar plugin new <名> [--rust]` 用 lunar 的模板（build 仓的 `templates/plugin/`）在 `[plugins] paths` 的第一个目录里写一个项目的新插件（不是插件名的 `name` 是 `cli.argument_invalid`；`[plugins] paths` 为空是 `config.invalid`）：一个 `sandbox` 插件，`timeout = 600`，入口 `run.sh` 从上下文读构建 ID 和 Image，写出带一个检查项的 `result.json`（`build.image`：构建有内核 Image 时通过，否则失败）。加 `--rust` 就是依赖 `lunar-plugin-api` 的 Cargo 包（在 crate 发布之前是对 build 仓的 git 依赖），它的二进制，也就是在它的目录里 `cargo build --release` 之后的 `target/release/<名>`，就是入口（`next` 给出这条命令，带 `--target-dir`，免得 `CARGO_TARGET_DIR` 或 Cargo 配置把二进制放到别处）（`exec`，因为项目插件不能用 `cargo` 入口）。它先把文件写进插件旁边的隐藏目录，再移到位，并且不替换任何东西：插件路径上已有的东西，或 `[plugins] paths` 其他目录里的同名插件，都是 `plugin.exists`（退出码 4）。项目插件和 vendor 的插件同名时，项目插件覆盖它。`--json` 打印 `schema_version` 1、`name`、`dir`（在项目根之下时相对项目根）、`files`（相对 `dir`）、`rust` 和 `next`。[编写你的第一个插件](../guide/plugins.md)带你走一遍。
- **vendor 插件**：vendor 仓库（或下面的没有特性的 vendor）在 `vendor.toml` 的 `plugins` 里声明插件目录（根 vendor 和每个成员各自的，成员的在它自己的目录里），`lunar vendor lock` 把每个插件连同 vendor 的提交、目录和权限锁进 `lunar.lock` 的 `plugin` 表（[vendor.md](../spec/vendor.md)）。发现时排在项目插件之后，从锁定的提交读出，并为这条命令解压到 `$LUNAR_HOME/tmp` 下（命令结束删掉），从不读 vendor 的工作树。和项目插件同名的 vendor 插件不用。项目插件先覆盖它，所以它不解压、不锁定、不需要信任，也不算冲突，`plugin list`、`plugin show` 和 `vendor lock` 打一行 `note:` 写出两边。从锁定提交解压不出来的 vendor 插件（比如目录里有符号链接）不用，打一行 `note:` 说明原因。别的插件照常可用，`plugin show` 或 `plugin run` 点名它时以 `plugin.not_extracted`（退出码 4）失败，信息里带原因。两个 vendor 的插件同名是 `trust.conflict`（退出码 4），发现时和 `lunar vendor lock` 都会报，哪个都不选。vendor 在锁定提交的 `vendor.toml` 里声明了、但 `lunar.lock` 没有以相同提交、目录和权限锁定的插件，列表里 `from` 显示 `vendor:<id> (not locked)`，JSON 里有 `lock_problem`。`plugin run` 在建运行目录之前以 `plugin.not_locked`（退出码 4）拒绝，运行 `lunar vendor lock`。每个锁定插件的权限不能超过 vendor 在 `trust.toml` 里条目的 `plugins` 级别，否则每条命令都以 `trust.unconfirmed` 停下（[trust.md](../spec/trust.md)）。
- **一次运行**（`lunar plugin run <名> <BUILD> [-- <参数>…]`）：先解析插件、入口和构建（找不到都是退出码 4，不建运行目录），再建 `dist/<id>/plugins/<名>/<UTC 时间>/`（重名加 `-2`、`-3`），写 `context.json`，同一份内容从 stdin 传给入口，另设环境变量 `LUNAR_PLUGIN_OUT`（运行目录）、`LUNAR_PLUGIN_CONTEXT`（`context.json` 路径）、`LUNAR_PLUGIN_CACHE`（插件的缓存，lunar 建好，跨运行保留：项目插件是 `$LUNAR_HOME/plugin-cache/project/<键>/<名>`，vendor 插件是 `plugin-cache/vendor/<键>/<名>`，键取项目根目录或规整后的 vendor URL 的 SHA-256 前 16 位十六进制。来源或项目不同的同名插件不共用缓存），工作目录是运行目录。入口不进执行器，按 `permission` 在 bubblewrap 沙箱里或宿主上跑（`--no-sandbox` 生效时在宿主上，见**权限和沙箱**）。要用 QEMU 等东西时调服务命令，服务命令按 `--runner` 走执行器。stdout 和 stderr 都写进 `run.log`，stderr 同时逐行转到终端（终端上除制表符外的控制字符（C0、DEL、C1）和双向覆盖字符都转义成 `\u{1b}` 这样的形式，超过 64 KiB 的行分段显示。`run.log` 保留原始字节。结果的文本形式（summary、检查项、指标、notes、error），`plugin list`、`plugin show` 打出的版本、描述、清单和入口，stderr 上每行 `note:` 和进度，以及 lunar 打出的错误信息和警告（可能引用 vendor 的文件名或插件 `plugin.toml` 的某一行）也同样转义。stderr 上多行信息保留换行。`--json` 文档保留原文）（`--json` 模式下 stdout 只有一份 JSON：`{"run": <run.json>, "result": <result.json 或 null>}`）。入口有超时（见**超时**）。
- **超时**：入口拥有的秒数取 `lunar plugin run` 的 `--timeout`，没有就取 `plugin.toml` 的 `timeout`，再没有取 3600（都必须在 1 到 604800 之间，也就是七天）。入口退出并且关闭了它的 stdout 和 stderr 才算结束。到时还没结束，lunar 杀掉它和它启动的所有进程：先在 `/proc` 里停住入口和它下面的所有进程（每一轮等到停住的进程都真正停下，才去找它们的子进程，这样期间不会再有进程 fork），再用 `SIGKILL` 全部杀掉，最多等 10 秒让它们死透（卡在不可中断系统调用里的进程要等调用返回才死，lunar 不等它，`error` 里写明剩下几个）。不会先给任何进程发 `SIGTERM`，所以会改动设备的插件应该把自己的超时设得比最长运行时间大得多。沙箱里入口的进程都在 bubblewrap 之下，它的 PID 命名空间随它一起结束。在宿主上（`host` 插件，或用 `--no-sandbox` 放到宿主上跑的），环境里 `LUNAR_PLUGIN_OUT` 是这次运行目录的进程也算入口的。入口启动的每个进程都继承它，所以能找到离开了进程树的进程，比如 fork 两次的守护进程，或入口自己退出后仍握着输出的后台进程。既离开进程树又从环境里去掉 `LUNAR_PLUGIN_OUT` 的进程找不到，lunar 查找期间由树外进程 fork 出又离开的进程也找不到。lunar 打出 `plugin <name> did not finish within its timeout of <N> s: lunar killed the entry and every process it started (<count> in all)`，最多再用 2 秒读剩下的输出（树外的进程可能还握着管道，lunar 不等它），并写 `run.json`，其中 `timed_out` 为 `true`，`error` 以 `the plugin did not finish within its timeout of <N> s` 开头（入口没能在沙箱里启动时，末尾再写原因）。不论入口写了什么、怎么退出，结果都是 1。有效的 `result.json` 仍会显示。超时只管入口：不管 `cargo` 入口的构建，也不管等同一插件的另一次运行释放插件缓存。带 `timeout` 的 `plugin.toml` 需要认识这个键的 lunar：旧版本把它当未知字段拒绝。
- **没有特性的 vendor**：只带插件的 vendor 是根目录有 `vendor.toml` 的 git 仓库，这个文件不写 `namespace`（[vendor.md](../spec/vendor.md#没有特性的-vendor)）。它没有自己的特性、模块组和数据目录，插件只走 vendor 插件这一条加载路径。官方插件（`device-bench`、`zram-stress`）在官方的没有特性的 vendor `https://github.com/Lunation-Studio/lunarkernel_plugins_oss` 里，示例里把它叫 `lunar-plugins`。
  - `lunar.toml`：`vendor` 里写一条不带 `ref`、`id` 不是 `lunar` 的条目（`{ id = "lunar-plugins", local = "<克隆>", url = "<url>" }`）。它的 `vendor.toml` 的 `id` 必须相同且没有 `namespace`。有 `namespace` 就是有特性的仓库，lunar 把它和 lunar 的仓库一起锁定、建索引和构建，并从这个仓库读它的插件（[vendor.md](../spec/vendor.md#其他有特性的仓库)）。`url` 是仓库 URL，`trust.toml` 必须列出它（[trust.md](../spec/trust.md)）。写了 `[plugins] repos` 会报 `config.invalid`：把每一项挪到 `vendor`。
  - `lunar vendor lock` 像对 `lunar` 一样，把它锁在本地克隆 `main` 分支的提交上，读它的 `vendor.toml` 和 `plugins` 列出的每个 `plugin.toml`，把它的 `vendor` 行和每个插件的一条 `plugin` 行（`name`、`commit`、`from = "vendor:<id>"`、`path`、`permission`）写进 `lunar.lock`。它的 URL 在 `trust.toml` 里条目的 `plugins` 级别限制每个插件的权限，终端里像别的锁变更一样确认（[trust.md](../spec/trust.md)）。声明了、但项目插件有同名的插件不锁（项目覆盖，打一行 `note:`）。
  - 没有特性的 vendor 的插件从本地克隆里锁定的提交读，从不读工作树：`--vendor-dir` 只收 `lunar` vendor，lunar 会拒绝根 `vendor.toml` 没有 `namespace` 的树（`E-VENDOR`："a vendor without features is not a vendor source; list it in the vendor list of lunar.toml"）。要开发它，在项目里放一个同名插件。
  - 发现顺序：项目插件、`lunar`、然后其余 vendor 按 ID 排序。`lunar.toml` 列了、`lunar.lock` 没锁，而本地克隆 `main` 上列出了插件的没有特性的 vendor，会让每条读锁的命令以 `vendor.not_locked` 停下（`next` 为 `lunar vendor lock`）。`vendor.toml` 声明了、但 `lunar.lock` 没有以相同提交、目录和权限锁定的插件，列表里 `from` 显示 `vendor:<id> (not locked)`，`plugin run` 以 `plugin.not_locked`（退出码 4）拒绝。
  - 来源核对：`lunar vendor lock` 写入权限为 `network` 或 `host` 的插件行时，如果旧锁里没有同 URL、同提交、权限不低于它的同名行（新插件、新提交或新 URL、权限升高、项目覆盖去掉后第一次锁上），lunar 核对锁定的提交在 vendor 的 `url` 的 `main` 分支上：远端分支尖端等于它，或它是尖端的祖先（在临时 bare 仓里判；git 用 `insteadOf` 改写的 URL 查不了）。不在 `main` 上或查不了（比如断网）的提交要在终端确认，没有终端就拒绝（`trust.unconfirmed`："commit X is not on the main branch of <url> (or could not be checked); its network or host plugins would run code that the trusted URL does not have"）；在 `main` 上的只打 note（"on <url> main"）。同一个 URL 的同一个提交一次 `vendor lock` 只核一次，没有变化的行不发网络请求。`lunar plugin run --no-sandbox` 在把 vendor 的插件放到宿主上之前再核一次（见**权限和沙箱**）。
  - 作用范围：没有特性的 vendor 的插件作用在依赖它的 vendor 上（[作用范围](#作用范围)）。
  - 名字：插件名在所有 vendor 之间唯一。
- **vendor 的 Rust 插件**：vendor 插件也可以写 `[entry] cargo = "<包名>"`（字母、数字、`-`、`_`，以字母开头，最长 64 个字符），包里要有同名的 `bin`。`lunar plugin list` 把入口显示为 `cargo:<包名>`，构建好后 FOUND 才是 `yes`。
  - 它的插件目录就是 Cargo 包：必须有 `Cargo.toml`（独立的包，在工作树里，写一个空的 `[workspace]` 表让它不属于外层任何工作区）和 `Cargo.lock`，所以每个 Rust 插件各有一对，否则运行时报 `config.invalid`。`lunar plugin run` 先构建它：`cargo build --release --locked --offline --manifest-path …`。没有 fetch 过就以 `plugin.not_fetched`（退出码 4）失败。
  - 每个 Cargo 输入都留在插件目录里。对目录里的每个 `Cargo.toml`：依赖的 `path`（含 `[target.*.*]` 表和 `[workspace.dependencies]`）、`[patch.*]` 和 `[replace]` 的 `path`、`package.workspace`、`package.build`、`[lib]`、`[[bin]]`、`[[example]]`、`[[test]]`、`[[bench]]` 的 `path`，以及 `[workspace]` 的 `members` 和 `exclude`，都必须指向目录里的位置（超过 4096 字节的 `members` 或 `exclude` 模式，lunar 在展开前就拒绝）。用 `workspace = true` 继承的包需要目录里有一个把它当成员的工作区根。一个插件目录里放一个含多个包的工作区没问题。锁定提交的插件目录里有顶层的 `target` 或 `.git` 条目，lunar 也拒绝，因为内容键不算它们而构建却看得见。`lunar vendor lock` 和发现都以 `config.invalid` 报告，点名文件和键，`next` 为 `lunar vendor lock`。`lunar vendor lock` 检查的是从锁定提交提取出来的插件目录。提取不出来时锁定就停下：导出里有符号链接是 `config.invalid`，点名插件、它的 vendor 和这个链接，提示删掉链接或插件。
  - 构建的隔离就是插件自己的隔离。`host` 插件在宿主上构建。`sandbox` 或 `network` 插件在没有网络的 bubblewrap 沙箱里构建，沙箱只读挂载工具链、Cargo home 和插件目录，只写它自己的 target 目录。宿主没有 bubblewrap 时用 `--no-sandbox`，构建在宿主上不隔离地跑，环境是清理过的。cargo 的工作目录是 `/`，lunar 每次运行前删掉 Cargo home 里的 `config`、`config.toml`、`credentials` 和 `credentials.toml`，所以 vendor、项目和用户的 `.cargo/config.toml` 都读不到。工具链不在 `/usr` 下时，沙箱只挂它的 `cargo`、`rustc`、`lib/rustlib` 和 rustc 加载的共享库，不挂前缀里的其余文件。`_cargo` 只归 lunar 的用户（权限 0700），沙箱构建之后目标目录里不留 set-id 位。工具链是 `rustc --print sysroot`（在 `/` 下运行）指出的那个。没有它时运行以 `plugin.build_unavailable` 失败。构建失败是 `plugin.build_failed`，显示 cargo 输出的末尾。两者退出码都是 1。
  - 缓存：`$LUNAR_HOME/plugin-cache/vendor/<键>/_cargo/` 里有 `home`（Cargo home）、`fetched/<Cargo.lock 的 SHA-256>`、`target/<内容键>/<插件>` 和 `bin/<内容键>/<插件>/<包名>`（构建出的二进制），内容键是插件目录文件的 SHA-256（排好序的相对路径、权限位和内容，不算顶层的 `target` 和 `.git` 目录。同名的文件或链接照算。目录里有 FIFO、套接字或设备文件是错误，不会打开，内容键最多读 256 MiB）。构建沙箱和钩子沙箱用空的只读 tmpfs 盖住这两个目录，所以内容键不算的东西都不是输入。所以文件相同的锁定提交和 vendor 工作树（`--vendor-dir`）共用二进制，Cargo.lock 相同就共用取到的依赖。插件自己的缓存是 `plugin-cache/vendor/<键>/<名>`。
  - `lunar plugin fetch` 只取 Cargo 依赖，不 fetch 任何 git 仓库：在锁定提交上对每个带 `cargo` 入口、已锁定的 vendor 插件跑 `cargo fetch --locked`。`lunar` 的 Rust 插件按各自的权限取：权限是 `host` 时在宿主上（私有 git 依赖要用户的凭据），否则在带网络的沙箱里。没有特性的 vendor 的所有 Rust 插件，在这个 vendor 有一个生效的（项目插件没覆盖的）、`lunar.lock` 按声明锁定的、带 `cargo` 入口的 `host` 插件时，都在宿主上取，否则都在带网络的沙箱里取。`exec` 或 `bin` 入口的 host 插件不算。`lunar.lock` 没有按声明锁定的插件报 `plugin.not_locked`，从锁定提交解压不出来的插件按名字列出并带错误。其余继续，退出码为 1。文本形式列出 PLUGIN、FROM、COMMIT 和 CARGO（`fetched on the host`、`fetched in the network sandbox` 或 `-`）。`--json` 打 `schema_version` 2 和 `vendor_plugins`（`name`、`from`、`path`、`commit`、`cargo`、`error`），没有 `repositories`。`lunar plugin fetch --vendor-dir <目录>` 改为取这棵 vendor 工作树声明的、带钩子的 Rust 插件：就地读取，按它们自己的 `Cargo.lock`，和带 `--vendor-dir` 的构建运行它们的方式一致（权限是 `host` 时在宿主上，否则在带网络的沙箱里）。锁定的插件仍由不带选项的命令取，权限高于 `trust.toml` 给这棵树的仓库的 `plugins` 级别的插件不取（`plugin.not_locked`）。别的命令都不为插件联网：二进制没构建、依赖也没取的运行或钩子以 `plugin.not_fetched` 失败（`next` 是 `lunar plugin fetch`；工作树的插件是 `lunar plugin fetch --vendor-dir <vendor 工作树>`）。
- **权限和沙箱**：`plugin.toml` 的 `permission` 说入口能做什么，不写就是 `sandbox`。不管插件是谁带来的，都按它自己的权限跑。唯一的例外是宿主给不了沙箱时的 `--no-sandbox`（见下）。
  - `sandbox`：入口在 bubblewrap（`bwrap`）里跑，新的 user、mount、PID、IPC、UTS、cgroup 和网络命名空间（`--unshare-all`，另外显式给 `--unshare-user`，因为 bwrap 以 root 运行时 `--unshare-all` 把用户命名空间当作可有可无），不能再建嵌套的用户命名空间（bwrap 认得时加 `--disable-userns`），`--die-with-parent`、`--new-session`，没有任何 capability（`--cap-drop ALL`）。环境变量先清空（`--clearenv`），只留 lunar 环境里的 `PATH`、`LANG`、lunar 自己的其他 `LUNAR_PLUGIN_*` 变量和上面三个变量。只读可见：`/usr` 以及宿主的 `/bin`、`/sbin`、`/lib`、`/lib32`、`/lib64`、`/libx32`（合并 `/usr` 的系统上照样做成链接）；`/etc` 里只有 `ld.so.cache`、`ld.so.conf`、`ld.so.conf.d`、`alternatives`、`localtime`、`passwd`、`group`、`nsswitch.conf`；插件目录；入口程序和 lunar 可执行文件在插件目录和 `/usr` 之外时的那个文件（lunar 旁边的 `bin`）；这次构建的 `dist/<id>`。另给新的 `/proc`（其中 `/proc/sys`、`/proc/sysrq-trigger`、`/proc/irq`、`/proc/bus` 只读）、最小的 `/dev` 和空的 `/tmp`。能写的只有本次运行目录和它在 `$LUNAR_HOME/plugin-cache` 里的缓存。lunar 从调用者那里继承的文件描述符（jobserver 管道、没关的目录）都到不了它：bubblewrap 启动前，lunar 把 stderr 之后的每个描述符都设成 close-on-exec（按 `/proc/self/fd` 列出的，没有 `/proc` 入口就不启动）。每个路径都绑定在原路径上，上下文里的路径照样能用。宿主的其他东西在里面都不存在：没有家目录、SSH agent 套接字、git 凭据、`LUNAR_HOME` 的其余部分和项目。没有网络，连宿主的回环地址也连不上。
  - `network`：同一个沙箱，加宿主的网络（`--share-net`），`/etc` 里再加 `resolv.conf`、`hosts`、`host.conf`、`gai.conf`、`services`、`protocols` 和 CA 证书（`/etc/ssl/certs`、`/etc/ssl/openssl.cnf`、`/etc/ca-certificates/extracted`、`/etc/pki/ca-trust`、`/etc/pki/tls/certs`、`/etc/pki/tls/openssl.cnf`）。从不绑定整个 `/etc/ssl` 或 `/etc/pki`，它们的 `private` 目录放着宿主的私钥。
  - `host`：不隔离，入口带着 lunar 的环境直接在宿主上跑，和有权限之前所有插件一样。要用真机（adb）或回调 lunar 的插件需要它（`--no-sandbox` 让沙箱插件在宿主上跑时也能做这两件事，但这个开关只在宿主给不了沙箱时生效，所以这类插件要声明 `host`）：跑 adb 或回调 `lunar qemu run` 的插件就是这一类。列表里显示为 `host (not isolated)`。
  - lunar 以 root 运行时（容器里、`sudo`），入口是它自己用户命名空间里的 root，它建的文件在宿主上属于 root。只读的 `/proc/sys` 让它改不了内核设置。运行结束后，lunar 清掉运行目录、缓存以及它们下面每个普通文件和目录的 setuid 和 setgid 位，这些位在沙箱的 `nosuid` 挂载之外照样生效。链接、FIFO、套接字和设备不动（它们的这些位没有意义）。清理时每个名字都在它所在目录的描述符下打开，从不跟随链接，所以路径多长都不受限，但每层大约占一个打开的目录，所以比 lunar 的打开文件数上限还深的树走不到底。属主不可读的目录先加上 `u+rwx`。读不了或改不了的不会跳过：`run.json` 记 `set_id_cleared: false`，`error` 写出每个路径，这次运行的结果是 1，lunar 还把运行目录和缓存（经清理用的描述符）改成 `0700`，让别的用户碰不到下面可能留下的 set-ID 文件（清理干净时 `set_id_cleared` 为 `true`，宿主运行为 `null`）。入口运行期间这种文件会存在，所以别让其他用户进 `LUNAR_HOME`（root 的 lunar 家目录通常如此）。
  - 一次运行从入口启动前到清理结束都持有插件缓存的排他锁，所以同一个插件的多次运行轮流来：第二次运行打出 `waiting for another run of plugin <name> to finish with its cache`，等第一次结束再开始。lunar 清理缓存时没有别的运行在写它。
  - 上下文照样写 `lunar.exe` 和 `argv_prefix`，但只有在宿主上跑的插件（`host` 插件，或 `--no-sandbox` 让它在宿主上跑的）能回调 lunar：沙箱里没有项目、`LUNAR_HOME` 和执行器。
  - 挂载规则：每个运行插件代码的沙箱（`lunar plugin run`、各阶段的构建钩子、命令插件、Rust 插件的 `cargo fetch` 和 `cargo build`）在 bubblewrap 启动前都要检查，检查的就是 lunar 传给它的那组参数。每个绑定源（系统目录、`/etc` 的文件、工具链、Cargo home、包或插件目录、入口程序、构建、运行目录）都先顺着所有链接解析。不存在的可选绑定源跳过，还不存在的路径按它最近的已存在祖先（解析后）加上其下的各级名字计。任何绑定源都不能等于、包含或位于 `LUNAR_HOME` 的受保护目录之内。这些目录也同样解析，不管存在与否：`keys`（构建密钥）、`tmp`（lunar 的临时目录，钩子和命令插件的运行目录、为命令插件准备的来源、锁定插件的解出目录都在这里）、`work`（每次构建的源码树和输出树）、`modules`（模块集）和 `cache`（构建反复使用的 Git 仓库、源码、ccache 和工具链）。在 `tmp` 里，沙箱只能绑定 lunar 为它建的目录，每个只能原样绑定、除注明外只读：钩子或命令插件自己的运行目录（可写）、lunar 在运行目录旁为命令插件铺好的源码、锁定 vendor 插件解出的目录（也是它的 Cargo 包）以及其中这个插件的目录（供 `plugin run`）。`tmp` 本身不行，装着别的沙箱目录的目录不行，lunar 原地读取的插件目录（放在 `tmp` 里的 vendor 工作树）也不行。违反规则的沙箱不启动：报 `plugin.sandbox_unsafe`（退出码 4），写明绑定源和受保护目录。常见原因是 `LUNAR_HOME` 放在每个沙箱都绑定的目录（例如 `/usr`）下面，或者放在插件目录里面。把它移出去。各沙箱的网络照旧：Cargo fetch 有宿主网络，构建和钩子没有，`plugin run` 按插件的权限。不在范围内：宿主上把受保护目录挂到另一个路径的绑定挂载（lunar 看到的是两个不相干的路径），以及本机用户在检查和 bubblewrap 启动之间改目录名（这个用户本来就能读密钥）。
  - lunar 在 `PATH` 里找 `bwrap`（转成绝对路径，`bin` 入口也一样，因为入口在运行目录里启动），每次运行对每种沙箱先在那种命名空间里跑 lunar 自己（除 `bwrap` 外不用 `PATH` 里的程序），报告它的用户命名空间（`network` 的试探和插件一样共享宿主网络），这个用户命名空间必须是新的。没有 `bwrap`、它建不了这些命名空间、或者它跑命令时没有自己的用户命名空间，`sandbox` 和 `network` 插件就不跑：报 `plugin.sandbox_unavailable`（退出码 1），不建运行目录。lunar 从不自己改成在宿主上跑它（只有下面的 `--no-sandbox` 会）。两种执行器下都用同一个沙箱，入口从不进构建容器。用户命名空间被禁时（Ubuntu 24.04 用 AppArmor 限制），只给 bwrap 放开：在 `/etc/apparmor.d/bwrap` 写一个 AppArmor 配置，用 `sudo apparmor_parser -r /etc/apparmor.d/bwrap` 加载：

    ```
    abi <abi/4.0>,
    include <tunables/global>
    profile bwrap /usr/bin/bwrap flags=(unconfined) {
      userns,
      include if exists <local/bwrap>
    }
    ```

    实在不行才把 `kernel.apparmor_restrict_unprivileged_userns` 设成 `0`，那会对所有程序放开用户命名空间。
  - `--no-sandbox`：两样都做不到时（Android chroot 里、Docker 默认 seccomp 配置下 bubblewrap 常起不来，没实测），`lunar plugin run --no-sandbox <名> <BUILD>` 让 `sandbox` 或 `network` 插件在宿主上跑。只有上面的试探表明宿主拒绝沙箱时才生效：内核启动不了 `PATH` 里任何一个 `bwrap`（lunar 像 shell 一样按顺序逐个试；`EPERM`、`ENOENT`、`ENOEXEC`、`EACCES`、`ENOTDIR` 或 `EISDIR`）；`bwrap` 第一行讲搭命名空间的消息（`bwrap: …`，试探用 `LC_ALL=C` 跑；建命名空间、uid 或 gid 映射、挂 `/proc` 或新根、`pivot_root`、回环网卡）写着 `Operation not permitted`、`Permission denied`、`Invalid argument` 或 `Function not implemented`，或者说内核不允许或不支持这些命名空间；seccomp 杀掉 `bwrap` 或它的搭建步骤（`SIGSYS`，或退出码 128 + `SIGSYS`）；`user.max_user_namespaces` 是 0 时建命名空间报 `ENOSPC`；或者 `bwrap` 在 lunar 自己的用户命名空间里跑试探。除第一样外，每样都要连续两次试探都这样，和宿主撞上的一次不算。别的失败都不算，插件不跑（`plugin.sandbox_unavailable`，消息以 `which this failure does not show` 结尾）：进程数、内存、描述符或命名空间不够，被别的信号杀掉，绑定宿主文件失败（`Can't bind mount`，宿主恰好卸掉一个挂载也会这样），动态链接器或包装脚本起不来的 `bwrap`（退出码 126 或 127 且没有 `bwrap:` 行，lunar 接着试下一个，这之后只认能用的），以及 `bwrap` 搭好沙箱之后的失败：lunar 在里面死掉、在里面起不来（`bwrap: execvp`，把 lunar 放在沙箱够得着的地方，别放在只有属主能进的目录下面），或者没有 `bwrap:` 行就失败或报不出命名空间。bubblewrap 能用时插件照样在沙箱里跑，lunar 打一行 `note:` 说这个开关不起作用（`host` 插件也一样）。开关只认命令行，不进 `lunar.toml`，也不认环境变量：项目仓是共享的，写进去等于替所有用它的人（包括 CI）关掉沙箱。vendor 带来的插件，只有 `trust.toml` 给它的仓 `plugins = "host"`、且它锁定的提交在 vendor 的 `url` 的 `main` 分支上才能这样跑（lunar 现在再核一次，和 `lunar vendor lock` 一样，对不在 `main` 上或查不了的提交直接拒绝，报 `trust.unconfirmed` 且不问，因为 `plugins = "host"` 信任的是仓库，不是只有本地克隆有的提交）。低于这个级别就拒跑，报 `trust.unconfirmed`（退出码 4，`at` 为 `lunar.lock: plugin <名>`，`next` 为 `lunar trust add '<url>' --plugins host`），不建运行目录。项目自己的插件不查上限。这样跑没有隔离：入口能读写 lunar 的用户能读写的一切，也能上网。沙箱只留下两样：环境变量（`PATH`、`LANG` 和 `LUNAR_PLUGIN_*`，lunar 的其他变量都不给），以及 lunar 继承来的文件描述符一个也到不了入口。跑完不清 setuid/setgid 位（`set_id_cleared` 为 `null`）。每次这样跑，lunar 都往 stderr 打 `warning: plugin <名> is not isolated (--no-sandbox): <原因>`，文字输出写 `host (not isolated: --no-sandbox)`，`run.json`（和 `--json`）记 `isolation` 为 `host` 并带 `sandbox_skipped`。
  - 已知局限：信一个 vendor 仓就等于信它的 Makefile 和脚本在构建里执行，容器执行器隔离构建，宿主执行器不隔离。插件沙箱只保证插件不比构建本身更危险。`network` 插件和宿主共用网络命名空间，能连到监听在宿主回环地址上的服务和抽象 Unix 套接字；桌面上 X11 显示不用 cookie 就接受本地客户端时，这也包括这个显示，往它发的按键就等于用户在操作。`lunar trust add --plugins network`、`trust init` 和锁变化的确认在授予这个级别的地方会写明这一点。沙箱没有 seccomp 过滤：入口能做内核在用户命名空间里允许的任何系统调用。
- **上下文**：`schema_version`、`plugin`（`name`、`version`、`dir`）、`run`（`id`、`dir`、`args`）、`lunar`（`exe`、`argv_prefix`：插件回调 lunar 时必须用的前缀，总是带解析后的 `--home`、`--project`，`--runner` 只在用户显式给了时才带）、`build`（`id`、`dist`、`profile`、`source`、`kernel_release`、`version`、`features`（`build.json` 的 `features[].name`）、`image`、`config`（文件不存在时 `null`）、`build_json`）、`runner`（`host` / `container`）、`jobs`（`general.jobs` 解析后的数）、`requires`（插件 `requires` 判定后的条目，没有条目时不出现；见 [Requires](#requires)）。路径都是绝对路径。插件必须忽略不认识的字段；字段只增不改，改了就升 `schema_version`。不给板级各层和 profile 合并的结果，插件需要时自己调 `lunar profile show --json`。
- **结果**（插件写 `result.json`）：`schema_version`、`plugin`、`plugin_version`、`build_id`、`status`（`passed` / `failed` / `skipped`）、`summary`、`checks`（和核心启动检查同形：`name`、`status` 取 `pass` / `fail` / `skip`、`expected`、`actual`、`note`）、`metrics`（`name`、`value`、`unit`、`better` 取 `higher` / `lower` / `null`）、`artifacts`（相对运行目录，每项必须是运行目录里不经链接就能到达的文件或目录，且不能是 `run.json`、`result.json`、`context.json`、`run.log` 或它们下面的路径，这几个名字归 lunar 自己用）、`notes`。lunar 校验：能解析、`schema_version == 1`、`plugin` 和 `build_id` 与上下文一致、`passed` 时没有 `fail` 检查项、`failed` 时至少一项 `fail`、`artifacts` 都存在。运行目录在沙箱里可写，所以入口退出后，lunar 把里面的东西都当作插件的：`result.json` 只在是不超过 4 MiB 的普通文件时才读（链接、FIFO、设备都算无效结果，从不打开）。检查 artifacts 时不跟随链接（所以答案不透露运行目录之外的路径）。写 `run.json` 前先删掉插件在这个名字上留下的东西，再新建文件。
- **`run.json`**（lunar 写）：`schema_version`、`plugin`、`plugin_version`、`build_id`、`from`（`[plugins] paths` 的是 `project`，锁定的 vendor 插件是 `vendor:<id>`）、`permission`、`isolation`（入口实际怎么跑的：`sandbox`、`network` 或 `host`，只要入口跑了就等于权限，隔离不了的插件不跑，`--no-sandbox` 让它在宿主上跑的除外，记 `host`；入口没有在沙箱里启动时为 `null`）、`sandbox_skipped`（平时为 `null`；`--no-sandbox` 让 `sandbox` 或 `network` 插件在宿主上跑时为 `{"requested": "<它的权限>", "reason": "<试探失败的原因>"}`）、`set_id_cleared`（见上文）、`run_id`、`argv`、`args`、`started`、`seconds`、`timeout`（入口拥有的秒数）、`timed_out`（lunar 是否在超时时杀掉了它）、`exit_code`（被信号杀掉时 `null`，另有 `signal`）、`result`（`valid` / `missing` / `invalid`）、`error`、`outcome`（lunar 的退出码）。
- **退出码**：入口 0 且结果有效、`passed` 或 `skipped` → 0；入口 3 且结果有效、`failed` → 3；入口 4 → 4（插件拒绝参数或上下文，原因在 `run.log`，不要求结果）；其他退出码、被信号杀、超时、结果缺失或无效、退出码和 `status` 不符 → 1。
- **服务命令 `lunar qemu run`** 走 `verify qemu` 在仅启动模式下的启动流程。加载特性模块后、读取声明的 `runtime_checks` 路径前，插入 `--section` 的原始文本，前后各加一个换行。未提供 `--section` 时，init 脚本完全相同。每个 `--file` 指定的文件都复制到 `/plugin/<destination>`，默认目标为文件名。目标必须是相对路径，不能含 `..`，也不能重复。复制时保留可执行权限，并创建父目录。`--cmdline` 追加内核命令行参数。每个 `--defer-module <文件>` 必须是本构建的特性模块：启动检查不加载它、不要它的结果，文件留在 `/lib/modules/<文件>`，让 section 在测试需要的时刻自己加载（例如先核模块不在时特性的表现）；`qemu.json` 的 `deferred_modules` 列出它们。超时为 `--timeout` 加 `--extra-timeout`。为避免意外冲突，用子串匹配检查 `--section`，包含任一核心标记前缀（`LUNAR-BOOT`、`LUNAR-SYSFS`、`LUNAR-EXISTS`、`LUNAR-RESULT`、`LUNAR-DONE`、`LUNAR-PROBE`、`LUNAR-BEGIN`、`LUNAR-MEM`、`LUNAR-REPLAY`、`LUNAR-INSMOD`）就拒绝。插件使用自己的前缀。必须指定 `--out`，服务把 `qemu.json`（启动报告加上 `section`、`files`、`cmdline_extra` 和 `deferred_modules`）和 `qemu.log` 写到这个目录，且从不更新构建记录或其中的 `verify/qemu-boot.*` 报告。
- **边界行为**：
  - `--json` 的 `result` 只要 `result.json` 有效就给出，即使 `outcome` 是 1（例如退出码和 `status` 不符）。
  - 入口退出码 4 时 `run.json` 的 `error` 是 `null`，原因在 `run.log`。
  - `--file` 的一个目标是另一个目标的上级目录时和重复一样拒绝。
  - `[entry] bin` 含 `/` 时拒绝（配置错误）；`[plugins] paths` 可以写绝对路径。
  - `--file <源>=<目标>` 在第一个 `=` 处切开：源路径含 `=` 时必须显式给出目标。
  - 超时后，lunar 最多等 10 秒让它杀的进程死掉，再最多等 2 秒拿入口的退出状态。仍没死的入口（卡在不可中断的系统调用里）拿不到退出状态，`exit_code` 和 `signal` 都是 `null`。
  - 沙箱里 bubblewrap 把被信号 N 杀掉的入口报成退出码 128 + N，入口自己也可能以这个码退出：`run.json` 记这个 `exit_code`、`signal` 为 `null`，lunar 不猜信号。只有 lunar 看到它启动的进程（入口或 bubblewrap）确实死于信号时才记 `signal`。
  - bubblewrap 在沙箱里启动的不是入口，而是作为辅助程序的 lunar 自己。辅助程序通过一根管道告诉 lunar 它已在沙箱里运行，把管道设为 close-on-exec，再 exec 入口；exec 失败时它把原因写进管道。只有 bubblewrap 和辅助程序拿着这根管道，所以入口自己的输出改变不了 lunar 的记录。bubblewrap 建不了沙箱（辅助程序始终没有报告），或入口 exec 不了（例如 shebang 错）时，lunar 退出码 1，写 `run.json`，`isolation` 为 `null`，`error` 说明是哪一种（`bubblewrap could not set up the sandbox, so the entry did not run under … isolation`，附 bubblewrap 的 `bwrap: ` 消息；或 `the entry could not be started in the sandbox, …`，附原因）。入口自己打一行 `bwrap: ` 再以 1 退出，仍算在沙箱里跑过，照此记录。`host` 入口启动失败时退出码 1，运行目录里有 `context.json` 但没有 `run.json`（已知限制）。
- **插件 `device-bench`**是真机性能测量的宿主侧工具，在官方插件 vendor 里；它的命令、原始运行目录、数据库表和指标见那里的 `README.md`。

## Profile 键

插件可以注册 profile 能写的键。lunar 读 profile 的 `[unsafe]` 表和插件认领的其他顶层表，按本次构建的插件检查：没有可用插件注册的键是 `config.invalid` 错误，报出文件和行，绝不忽略。lunar 不读、也没有插件认领的顶层表同样报错，空表也一样。插件在 `plugin.toml` 的 `[keys]` 里注册键，每个键一项，名字写成 `"<表>.<名>"`，并用 `table = "<表>"` 认领 profile 的一张顶层表：

```toml
name = "tuning"
schema = 1
table = "tuning"
version = "1.0.0"

[keys]
"tuning.level" = {
  default = "normal",
  description = "How hard the tuning works",
  since = "1.0.0",
  type = "enum",
  values = [
    "low",
    "normal",
    "high",
  ],
}
```

- 插件可以注册 `[unsafe]` 的键（[Unsafe 键](#unsafe-键)）和它认领的那一张表的键。`table` 以及每个键的表名和键名都是小写字母、数字和 `_`，以字母开头，最长 64 个字符。表至少要有一个键，不能是 lunar 自己读的 profile 键：`cmdline`、`config`、`defconfig`、`device`、`exclude`、`extends`、`features`、`flavor`、`module_groups`、`modules`、`name`、`package`、`patches`、`plugins`、`release`、`source`、`stock`、`tag`、`targets`、`uname` 和 `unsafe`。
- 没有 `[entry]` 的插件只注册键，什么都不运行，所以不需要信任级别：`lunar vendor lock` 把它锁成权限 `none`，列表里显示 `none (registers keys only)`。lunar 会拒绝手写的 `permission = "none"`，没有 `[entry]` 时写 `permission` 和 `timeout` 也会拒绝。既没有 `[entry]` 又没有键的插件同样会拒绝，`lunar plugin run` 也拒绝没有入口的插件。
- 键的字段：

  | 字段 | 含义 |
  | --- | --- |
  | `type` | 必填：`bool`、`int`、`uint`（从 0 起）、`string`（一行）、`enum` 或 `list`（字符串列表）。 |
  | `description` | 必填：一行文字。 |
  | `since` | 必填：加入这个键的插件版本，`N.N.N`；插件的 `version` 也是 `N.N.N` 时，不得比它新。 |
  | `default` | 没有文件写这个键时的值：不写就是 `false`、`0`、`""` 或 `[]`。`enum` 必须写，取 `values` 之一。 |
  | `values` | `enum` 的取值：`enum` 必填，每个一行，不重复。 |
  | `items` | `list` 的条目：`string`（默认，一行文字）、`name`（字母、数字、`_` 和 `-`，不以 `-` 开头）、`module`（模块名，`-` 和 `_` 算相同）或 `feature`（特性 ID）。列表里不能有重复条目。 |
  | `merge` | `extends` 链上的各文件怎样合并这个键：`replace`（最后写它的文件胜出，默认）或 `append`（只用于 `list`，也是 `list` 的默认：按链的顺序收各文件的条目，每个只收一次）。 |
  | `layers` | 可以写这个键的文件，各一次：`profile`（默认），以及板级层 `soc` 和 `oem`（[板级文件里的键](#板级文件里的键)）。`device` 和 `stock` 暂时拒绝。`[unsafe]` 的键只能写在 profile 里。 |
  | `selects` | 键的值不等于默认值时，构建加入的特性 ID；每个都是 vendor 源里的特性。插件 Y 的键不能选写了别的插件 X 的特性（manifest.toml 的 `plugin`，[作用范围](#作用范围)）；没写插件的特性仍可选。 |
  | `doc` | 插件目录里解释这个键的文件，相对路径，不含 `.`、`..` 和控制字符。 |
  | `suffix`、`effects`、`banner` | 只用于 `[unsafe]` 的键。 |

- 本版本里键的来源：项目自己的插件（`[plugins] paths`），以及各 vendor 在各自 `vendor.toml` 的 `plugins` 里声明的插件（vendor 仓库里的根 vendor 和成员，以及 `lunar.toml` 里没有特性的 vendor）。vendor 插件的键 `selects` 只能点名声明它的 vendor 或这个 vendor 依赖的 vendor 的特性。vendor 插件只有在 `lunar.lock` 按 `vendor.toml` 的声明锁定了它（提交、路径和权限都一样）时才算，否则它的键是未知键，错误提示指向 `lunar vendor lock`。用 `--vendor-dir` 时，所有声明的插件都算。项目里同名的插件会替换 vendor 插件，键也一起替换。没有特性的 vendor 的键只能选它不带 `optional` 依赖的 vendor 的特性，它的 unsafe 键不选任何特性。板级文件只能写 `layers` 列出了自己所在层的键。
- 两个插件注册了同一个键或认领了同一张表是 `plugin.key_conflict`（退出码 4），`lunar plugin list`、`lunar plugin show` 会报。vendor 声明了注册键的插件时 `lunar vendor lock` 也报。读写了插件键的 profile 的命令都会报。`lunar vendor check` 和 `lunar check --all` 把同样的行报成 `E-VENDOR` 问题。
- `lunar profile show --resolved` 在 `keys` 里列出 profile 写的键：`key`、`value`、`origins`（写它的每个文件的 `file:line`）、`layers`（`origins` 里每个文件的层：`soc`、`oem` 或 `profile`）、`plugin` 和 `from`。键选中的特性显示层 `key`，`selected_by` 说明是哪个键（[commands.md](../spec/commands.md)）。`lunar plugin list --json` 列出每个插件的 `keys` 和 `table`，`lunar plugin show` 打印它的 `plugin.toml`。

### 板级文件里的键

SoC 文件（`boards/soc/<vendor>/<codename>.toml`）和 OEM 文件（`boards/oem/<brand>/oem.toml`）可以像 profile 一样在顶层写插件认领的表。这类文件写的键，`layers` 必须列出这个文件的层（`soc` 或 `oem`），否则构建以 `config.invalid` 停止，报出文件和行。这些键和 profile 的键一起检查，按合并顺序：profile 所选设备的 SoC 文件、OEM 文件，然后是 profile 的 `extends` 链，基础的在前。`merge` 按这个顺序合并。OS 版本、设备和 stock 文件不能写插件的表。任何板级文件都不能写 `[unsafe]` 或 profile 自己读的表（那里是未知字段）。

## Unsafe 键

unsafe 键是 `[unsafe]` 表里的键。它打开的东西会削弱内核的某项检查，所以构建对它做什么由 lunar 规定，不由插件规定。插件只选后缀、效果、横幅和特性，其余契约是固定的：

- 键是 `bool`，默认 `false`，只在 profile 里写，合并方式是 `replace`。
- `suffix` 必填：1 到 16 个 `a-z` 和 `0-9` 字符，在所有 unsafe 键里唯一（重复时拒绝，不同插件之间是 `plugin.key_conflict`）。
- `effects` 必填：至少一个，取 `module_versions_ignored`（加载模块时跳过 CRC 和 vermagic 检查）和 `module_signatures_invalid`（内核把所有模块签名都当作无效），不重复。lunar 的检查读效果，从不读键名。
- `selects` 至少选一个特性。
- `banner` 可选：最多 3 行，每行 1 到 60 个可打印 ASCII 字符，安装器会打印。
- `doc` 是插件目录里的文件，构建警告以它的路径结尾。
- `since` 必填，和所有键一样。

unsafe 键选中的特性要在 `manifest.toml` 里带标记（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)）：

```toml
[unsafe]
effects = ["module_versions_ignored"]
key = "force_module_load"
```

只有标记里写的那个键能选中这个特性。profile、板级层、别的特性的 `requires` 或 `corequires` 点名它，或插件的 plan 钩子选它，都报 `E-UNSAFE-DIRECT`。选中一个特性的键必须带它的标记，并且声明的效果至少包括标记列出的效果。vendor 的插件可以选自己 vendor 的特性，和自己 vendor 所依赖的 vendor 的特性。vendor 插件的 unsafe 键只能选自己 vendor 的特性。键选别的有特性仓库里的 vendor 的特性时（哪个方向都一样：lunar 仓库的插件选 acme 的特性，或反过来），只有插件在 `lunar.lock` 的锁行 `scope` 记了那个 vendor 才注册（[作用范围](#作用范围)）。

unsafe 键开着（值为 `true`）时：

- 它选中的特性在所有特性里最后加入，排在 profile 的特性和构建加入的提供方之后；它们的补丁仍在 profile 自己的 `patches` 之前。
- `uname -r` 里随构建变的那一段和包名，按键名顺序为每个键以 `-<后缀>` 结尾（[内核版本串（uname -r）](versions.md#内核版本串uname--r)）。写了 `uname = { stock = ... }` 的 profile 不能打开 unsafe 键：原厂串没有位置放后缀，lunar 会拒绝构建。
- `build.json` 记 `unsafe`（键名）、`unsafe_effects`（效果的并集）和 `unsafe_keys`（每个键：`key`、`suffix`、`effects`、`banner`、`selects`、`plugin`、`from`、`commit` 和 `doc`），并加一条以 doc 文件路径结尾的警告。lunar 在构建开头和结尾打印这条警告。
- AnyKernel3 安装器打印 `WARNING: unsafe option <键> is enabled.`，再打印这个键的横幅行（[打包](packaging.md)）。
- lunar 构建的模块组被拒绝，因为 `force_module_load` 的 IGNORE 标志会绕过内嵌的模块。
- `lunar verify` 按效果判断（[验证](validation.md)）。`lunar verify` 和 `lunar package` 用同一套规则查 `build.json` 的这些字段：字段类型不对、`unsafe_effects` 含 lunar 不认识的效果、键开着却为空、不是 `unsafe_keys` 各键效果的并集，或列了键却没有它在 `unsafe_keys` 里的条目（旧版 lunar 就这样写）时，都拒绝这份 `build.json`。
- 最终 `.config` 有 `CONFIG_MODULE_FORCE_LOAD=y`，当且仅当有带 `module_versions_ignored` 效果的键开着；否则构建以 `E-UNSAFE-CONFIG` 失败。

vendor 仓库用这种方式注册 `force_module_load`：只含键的插件 `plugins/force-module-load` 和特性 `core/force_module_load`（[强制加载（unsafe 键 force_module_load）](kmi.md#强制加载unsafe-键-force_module_load)）。

## 构建钩子

协议 v2 让插件参与特性解析。`plugin.toml` 写明入口回应哪些钩子、钩子读哪些数据目录：

```toml
data = ["blocklists"]
hooks = ["plan", "configure"]
permission = "sandbox"
```

- `hooks`：`plan`、`configure`、`embed`、`scan`、`generate`、`inspect` 中的任意几个，各一次。有钩子的插件必须有 `[entry]`，权限为 `sandbox`（缺省）。拒绝 `network` 和 `host`，钩子从不带网络、从不在宿主上跑。没有特性的 vendor 的插件可以有钩子和数据目录，但不能有 `embed`（见[作用范围](#作用范围)）。
- `embed`（[embed 阶段](#embed-阶段)）只给有特性的 vendor 的插件：项目插件写了它会报 `config.invalid`，因为项目不带内核源码。没有特性的 vendor 的插件写了它会报 `E-VENDOR`（"a vendor without features has no kernel features to embed into"）。一个 vendor 可以声明多个带 `embed` 钩子的插件：每个有 `generated` 条目的选中内置特性由它点名的 embed 插件来写。同名项目插件会遮蔽 vendor 插件，连同它的 embed 钩子，这个钩子从不运行。
- `scan`（[scan 阶段](#scan-阶段)）只给提供者点名的那一个插件，且必须是提供者的 vendor 声明的：项目插件写了它会报 `config.invalid`，别的 vendor 插件写了它而不是那个插件，会报 `E-PROV`。它需要 `[gates]`。
- `generate`（[generate 阶段](#generate-阶段)）给的是和 `scan` 同一个插件，这个插件也要写它：项目插件写了 `generate` 会报 `config.invalid`，别的 vendor 插件写了它而不是运行时的插件，会报 `E-PROV`。它没有关卡，所以 `[gates]` 没有 `generate` 键。
- `inspect`（[inspect 阶段](#inspect-阶段)）还是同一个插件，它必须同时写 `scan`、`generate` 和 `inspect`：项目插件写了 `inspect` 会报 `config.invalid`（"hooks lists inspect, which only a vendor's plugin may"），别的 vendor 插件写了它而不是运行时的插件，会报 `E-PROV`。它需要 `[gates] inspect` 和 `[inspect]`。
- `[gates]` 为有关卡的阶段（`scan` 和 `inspect`）列出插件回答的关卡。`scan = [ … ]` 和 `inspect = [ … ]` 都是 `{ id, codes, units }` 的列表：`id` 匹配 `^[a-z][a-z0-9-]{0,31}$` 且在列表里唯一；`codes` 是这个关卡的发现可以带的码，每个都在 lunar 的码表里，同一关卡里属于同一个类别（[类别和级别](../spec/errors.md#类别和级别)），不重复，也不能是 lunar 自己从事实算出的码（`E-BUDGET`、`W-BUDGET-SLACK` 和 `*-ALLOW-*` 码），只报事实的关卡可以为空。`units`：scan 关卡写 `"feature"`，inspect 关卡写 `"built"` 或 `"image"`。inspect 关卡的每个发现都会让构建停止，所以它的码只能是 error 类的码，或命令码 `kmi.kcfi_mismatch` 和 `kmi.signature_mismatch`，不能是 lint、warning 或 note 码；scan 关卡不收命令码。`hooks` 里有 `scan` 才能写 `[gates] scan`，有 `inspect` 才能写 `[gates] inspect`，反过来也一样，列表都不能为空。`[gates]` 里有未知键会报 `config.invalid`，一个阶段也没列也一样。
- `[inspect]` 写明 lunar 在构建的对象和镜像里找什么，以及插件读 DWARF 文本的对象（[inspect 阶段](#inspect-阶段)）。`hooks` 里有 `inspect` 时必须有它，没有时不能有。
- `data`：数据目录名，各一次：小写字母、数字、`_` 和 `-`，字母开头，最多 64 个字符，不能是 `include` 或 `allow`。只有带钩子的插件能写。
- `lunar plugin show` 打印 `hooks:` 和 `data:` 行、`features:` 行（写了正在运行的插件的特性），覆盖了 vendor 插件的项目插件还为它覆盖的每个插件打印一行 `overrides:`（`plugin <名> of vendor <id> (<路径>)`），它的 JSON 有 `features` 和 `overrides`（各含 `vendor` 和 `path`）。`lunar plugin list --json` 和 `lunar plugin show --json` 的 `manifest` 列出 `hooks`、`data` 和 `gates`。

### 作用范围

vendor 插件和它所属 vendor（`vendor.toml` 列出它的那个 vendor，根 vendor 或成员）的特性一样：

- 看得到自己 vendor 以及 `requires` 直接列出这个 vendor 的每个 vendor 的特性和数据。
- 只能写它看得到的特性的选项。
- 只能向下选择：自己 vendor 的特性，或它可以依赖的 vendor 的特性。
- 这些跨有特性的仓库同样成立：别的仓库里 `requires` 它所属 vendor 的 vendor，把自己的特性和数据加进插件看得到的范围；它所属 vendor 依赖的别的仓库的 vendor，把自己的特性加进它能选的范围。插件只按它在 `lunar.lock` 的锁行记的作用到别的仓库的 vendor（见下）。
- 项目插件看得到、也能选择所有特性。

特性在 manifest.toml 里用 `plugin = "<名>"` 绑定插件（[features.md](features.md)）：用构建钩子驱动它的插件，在特性自己 vendor 的 `vendor.toml` 的 `plugins` 里声明。绑定不可行时报 `E-PLUGIN-REF`（见 [errors.md](../spec/errors.md) 里的这个码）。profile 或板级层在 `features` 里列这样的特性会报 `E-PLUGIN-DIRECT`，`relations` 仍可点名它。之后钩子能做什么取决于绑定：

- 写了 `plugin` 的特性只由那个插件选择（`plan` 钩子或键）、配置（`configure` 钩子），有 `generated` 条目时也只由它写（`embed` 钩子）：它的 vendor 在这个目录声明的同名插件，或覆盖它的同名项目插件。别的插件选择或配置它，以 `plugin.hook_failed` 失败（`it selects core/blocklist, which names plugin module-blocklist`）。
- 没写 `plugin` 的特性只由项目的插件和没有特性的 vendor 的插件选择和配置。有特性的 vendor 的插件只作用于写了它的特性（`it sets options of core/x, which names no plugin; a vendor's plugin selects and configures only features that name it`）。
- 覆盖了特性所点名的 vendor 插件的项目插件，自己也必须能驱动这个特性（`E-PLUGIN-REF` 的钩子和选择规则）。lunar 在加载插件时检查，不满足时 `lunar plugin list` 以 `config.invalid` 失败。被遮蔽的插件的 embed 钩子不运行：需要它的构建以 `build.embed_incomplete` 失败。
- 索引只读一次 manifest.toml、build.toml 和每个 plugin.toml，之后一直用这份文本。构建加载的插件的 plugin.toml 与索引的字节不同，或暂存后某个选中的特性、或某个没选中但构建要装它头文件的特性，它的 manifest.toml 或 build.toml 与索引的文本不同，就以 `plugin.hook_failed` 失败（命令运行期间工作树变了）。暂存前删掉的文件会先让暂存失败，错误里写出那个文件。

没有特性的 vendor 没有自己的特性和数据，所以它的插件作用在依赖它的 vendor 上：

- 有特性的 vendor 用 `{ id = "<id>", features = false }` 依赖它（可能缺席时加 `optional = true`；[vendor.md](../spec/vendor.md#没有特性的-vendor)）。插件看得到每个直接列出它的、已加载的有特性 vendor 的特性和数据，只能写这些特性的选项。缺席的可选 vendor 不在，它的插件也不在。
- 它的钩子可以选它依赖的、已加载的有特性 vendor 的特性，不论是否带 `optional`。它的键的 `selects` 只能点名它不带 `optional` 依赖的 vendor 的特性，它的 unsafe 键什么特性都不选。
- 每个仓库的有特性 vendor 都算，lunar 的和别的一样：它们都在它的 `lunar.lock` 锁行记的范围里（见下）。
- 它的钩子只在至少有一个已加载的有特性 vendor 依赖它时才运行。否则钩子不运行，`lunar plugin list` 和 `lunar plugin show` 会说明（"plugin <名> (vendor:<id>) acts on no vendor: no loaded vendor requires <id>; its hooks do not run"）。
- 有两条通道不带 vendor。`plan` 钩子上下文里的模块组 `groups` 只留它看得到的 vendor 的组（分支 vendor 的组永远不给）。结果里写了 `expect`（`modules_not_loaded` 或 `not_loaded_log`）以 `plugin.hook_rejected` 拒绝（"a plugin of a vendor without features cannot declare modules expected not to load"），因为它会压掉任何特性的原厂模块检查和 boot 黑名单检查。`errors` 仍能让构建失败，`record` 仍进 `build.json`。有特性的 vendor 的插件这两条通道不变。
- 它的 `data` 目录读的是它看得到的每个有特性 vendor 的根目录，不是它自己的仓库根。每个插件的数据目录都会检查：目录里有特性、模块组或子系统，或者目录落在另一个 vendor 的目录里（比如成员的目录），报 `E-VENDOR`，`lunar vendor lock`、`lunar vendor check` 和构建都会报。别的仓库里某个 vendor 根下的数据目录按那个 vendor 自己的仓库查，有特性的 vendor 的插件也一样，在各仓库组合之后查（`lunar vendor lock`，以及每个读项目 vendor 的命令）。
- 它没有 `embed` 钩子。

vendor 插件可能作用在别的仓库的 vendor 上，所以锁里记下它能作用的 vendor。`lunar.lock` 的每条 `plugin` 行有 `scope` 数组，写这个插件作用的、不在自己仓库里的有特性的 vendor 的 ID：有会运行的钩子时它看得到的，加上它的钩子或键能选特性的。没有特性的 vendor 没有自己的有特性仓库，所以它作用到的每个有特性 vendor 都算。lunar 仓库的插件算其他有特性仓库的 vendor（acme 依赖 lunar：lunar 的插件看得到 acme 的根 vendor，它们的锁行记 `acme`），这种仓库的插件算 lunar 的和其余仓库的。数组为空时不写：只有 lunar 仓库、也没有无特性 vendor 的项目里，哪一行都没有。`lunar vendor lock` 发现某个插件的作用范围变大（有 vendor 开始依赖它、它新加钩子或键、它所属 vendor 新依赖另一个有特性的 vendor、可选 vendor 从缺席变成加载、插件挪到另一个 vendor），会在那一行写 "now acts on <ids>"，要在终端确认，没有终端就拒绝（`trust.unconfirmed`），这一行同时有别的变化也一样。范围变小只打 note（"no longer acts on <ids>"）。批准不会跟着插件换来源继承，vendor 后来挪到别的仓库或它的仓库换了 URL 也不继承（[trust.md](../spec/trust.md#插件的作用范围)）。锁是批准记录，和 `lunar.lock` 的其余内容一样（[trust.md](../spec/trust.md)）。`lunar vendor check` 和 `lunar check --all` 的 `lock` 节用锁定的提交重新算每一行的范围，和锁行不同（变宽变窄都算）就报 `vendor.lock_mismatch`。构建和 `lunar plugin list`、`show` 也会算，锁定的插件和从 `--vendor-dir` 树就地读的插件一样：插件将作用在它的锁行没有记录的 vendor 上时，这个插件不可用，报 `plugin.not_locked`（"plugin <名> would act on vendor <id>, which lunar.lock does not record for it; run `lunar vendor lock` to confirm"）。范围变小在这里没关系。只算它自己条目、这个条目 URL 下的同名锁行，而且它作用的每个 vendor 现在属于的仓库必须和在 `lunar.lock` 锁定提交上的相同，否则同样不可用。它的钩子不运行，键不注册，所以 profile 写了它的键就以 `config.invalid` 失败，消息的说明里带这段文字。

### 数据目录

对 `data` 里的每个名字，钩子从索引的 vendor 源（lunar.lock 的提交或 `--vendor-dir` 树）读取插件作用范围内每个 vendor 根目录下的 `<名>/`（成员是 `<成员目录>/<名>/`）。索引像 `skip` 一样对待这些目录（[vendor.md](../spec/vendor.md#索引跳过的目录)）：数据目录本身是特性或含特性时报 `E-VENDOR`。

- 只读目录里直接放着的 `*.toml` 文件；子目录、其他文件和链接不读。数据目录本身是链接，或者要经过 vendor 根以下的链接才能到达时，不给任何文件，`--vendor-dir` 树和锁定提交都一样。在 `--vendor-dir` 树里，目录中文件名不是 UTF-8 或者是链接，报 `E-VENDOR`：lunar 不改名、不跟随它读的东西；锁定提交的列表会把链接略过。
- 每个文件按 TOML 解析，以 JSON 放进钩子的 `data`，带上 vendor、数据目录名和相对 vendor 根的路径，先按 vendor 顺序再按路径排序。
- 解析失败报 `config.invalid`，带文件和行号。
- 一次钩子调用最多读 256 个文件，单个不超过 1 MiB，合计不超过 4 MiB；超出报 `config.invalid`。

### 协议 v2

钩子在每个阶段运行一次插件入口，在不带网络的 bubblewrap 里：插件目录只读挂在 `/lunar/plugin`（盖住它顶层的 `target` 和 `.git` 目录），新建的运行目录挂在 `/lunar/run`（工作目录，也是唯一可写的地方，结束后删除；在宿主上它和它在 `$LUNAR_HOME/tmp` 下的父目录权限都是 0700），系统目录只读，宿主的其他东西都不可见。插件目录和 `/usr` 以外的入口程序（构建出的 Rust 插件）只读挂在 `/lunar/entry/<文件>`。环境变量只有 `PATH`、`LANG`、`LUNAR_PLUGIN_OUT`（运行目录）和 `LUNAR_PLUGIN_CONTEXT`（`/lunar/run/context.json`）。

- 上下文写到入口的标准输入和 `context.json`。入口把 `result.json` 写进运行目录并以 0 退出。其他退出码都算钩子失败。
- 超时默认 60 秒，plugin.toml 的 `timeout` 可改。超时后 lunar 杀掉入口和它启动的所有进程。
- 钩子按插件名顺序运行。一条命令之内 lunar 记住结果：同一个插件（名字、来源和目录内容）遇到相同字节的上下文不再运行。磁盘上不缓存。
- 运行不了的钩子插件，对每个运行到它那个阶段的 profile 都是错误：没有可用的 bubblewrap（`plugin.sandbox_unavailable`）、Rust 插件的依赖还没用 `lunar plugin fetch` 取（`plugin.not_fetched`），或 vendor 插件在 lunar.lock 里没有按声明锁定（`plugin.not_locked`；带钩子的插件的锁行还记着它的 `hooks`、`gates`，运行时插件还有 `[inspect]`，锁定提交里的 `plugin.toml` 与它们不同，就不算按声明锁定："lunar.lock locks it with hooks […] and gates {…}, but its plugin.toml at the locked commit declares …; run `lunar vendor lock` and review the change"）。vendor 工作树（`--vendor-dir`）不锁定，插件也没有锁行可比：关卡取自它的 `plugin.toml`，依赖没取的 Rust 插件要 `lunar plugin fetch --vendor-dir <vendor 工作树>`。那里声明的插件只要目录或 `plugin.toml` 要经过链接才能到达、或本身是特殊文件，profile 键和每个钩子阶段都停下。权限高于 `trust.toml` 给 vendor 仓库的 `plugins` 级别的钩子插件不运行。两者也都是 `plugin.not_locked`，提示里给出 `lunar trust add <url> --plugins <级别>`。

上下文（`schema_version` 2）：

```json
{"schema_version": 2, "stage": "plan",
 "plugin": {"name": "module-blocklist", "version": "1.0.0", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "build": {"profile": "gki-android16-6.12", "branch": "android16-6.12", "device": null, "sets": []},
 "keys": {"modules.block": {"value": ["rdbg"], "origins": ["profiles/x.toml:14"]}},
 "features": [{"id": "sched/walt", "vendor": "lunar", "mode": "builtin", "replaces_modules": ["sched_walt"]}],
 "data": [{"vendor": "lunar", "dir": "blocklists", "file": "blocklists/qcom-debug.toml", "value": {"modules": ["rdbg"]}}]}
```

- `plugin.vendor`：带来插件的 vendor；项目自己的插件是 `null`。
- `build.sets`：profile 的设备的 stock 模块集，按设备给出的顺序。
- `groups`（仅 `plan`）：选中的、由 lunar 构建的模块组，每个是 `{"id": …, "vendor": …}`。插件拿到自己所在的有特性仓库的组和源码仓库 vendor 的组。别的有特性仓库的组，只有插件看得到组的 vendor 时才给（[作用范围](#作用范围)）。没有特性的 vendor 的插件只拿到它看得到的 vendor 的组。
- `keys`：插件注册的每个键，带合并后的值（没有文件写时是默认值）和写它的每个文件的 `file:line`。
- `targets`：vendor 源里写了这个插件（正在运行的插件，含项目覆盖）、且在它作用范围内的特性的 ID，已排序。在 `plan`、`configure` 和 `embed` 时给出；不认识这个字段的插件忽略它。
- `features`：插件作用范围内的特性。`plan` 时是 profile、板级层和键点名的特性；`configure` 时是计划好的特性，每个带 `options`：按名字列出它声明的选项，各带 `type`（`bool`、`tristate`、`string`、`int`、`hex` 或 `enum`）。
- `requires`：插件 `requires` 判定后的条目（[Requires](#requires)），没有条目时不出现。
- `data`：数据目录里的文件（[数据目录](#数据目录)）。

结果：

```json
{"schema_version": 2,
 "select": ["core/blocklist"],
 "options": {"core/blocklist": {"names": "a,b"}},
 "expect": {"modules_not_loaded": [{"name": "rdbg", "origin": "list:qcom-debug"}],
            "not_loaded_log": "lunar: module {name} is blocked by the kernel blocklist"},
 "record": {},
 "warnings": [],
 "errors": []}
```

- `plan` 只能回答 `select`、`warnings` 和 `errors`；`configure` 只能回答 `options`、`expect`、`record`、`warnings` 和 `errors`；`embed` 只能回答 `embed`、`record`、`warnings` 和 `errors`。写了别的阶段的字段或 lunar 不认识的字段时，钩子失败。
- `select`：特性 ID，要求 vendor 源里存在、插件可以选（向下）、没有 `[unsafe]` 标记，且所属 vendor 服务本次构建的分支（否则报 `vendor.branch_unsupported`）。
- `options`：插件作用范围内计划特性的已声明选项的值；值要符合类型（`bool`：true 或 false，`tristate`：`"y"`、`"m"` 或 `"n"`，`int`：整数，`hex`：`"0x…"`，`string` 和 `enum`：不含控制字符、`$`、`#`、`"` 或 `\` 的字符串，因为模块形式会把它交给 make）。
- `expect`：构建预期不加载的模块，每个是模块名加来源，以及恰好含一个 `{name}`、最多 200 个字符的内核日志行，它只说明这个插件自己的名字没有加载。
- `record`：构建为插件记录的内容，JSON 最多 64 KiB。
- 限制：`result.json` 最多 1 MiB；警告、错误和来源每条最多 4 KiB，不含控制字符。
- `errors` 以 `plugin.hook_rejected` 停止构建，每行前缀 `plugin <名> (<来源>): `。崩溃、超时、没有结果或结果违反这些规则报 `plugin.hook_failed`。

### embed 阶段

`embed` 钩子写点名它的选中内置特性（manifest.toml 的 `plugin`）的 `generated` 文件（[特性](features.md)）；二进制 blob 由 lunar 写。特性解析从不运行它：`build --plan`、`check --all`、`profile show`、`explain` 和 `lunar device gaps` 都不运行。运行环境和其他阶段用的是同一个沙箱，每次调用都用新的运行目录，不记住结果。

上下文在上面的字段之外加上：

```json
{"schema_version": 2, "stage": "embed", "round": 2,
 "build": {"profile": "p", "branch": "android14-6.1", "device": "aurora", "sets": ["aurora-OS3.0.305.0.WNACNXM"]},
 "features": [{"id": "core/module_swap", "vendor": "lunar", "mode": "builtin",
               "generated": ["blobs/", "generated_blobs.S", "generated_table.h"], "blobs": "blobs/"}],
 "groups": [{"id": "groups/demo/wifi", "name": "wifi", "vendor": "qcom", "members": ["net0"], "providers": ["hwid"]}],
 "modules": [{"name": "net0", "group": "groups/demo/wifi", "raw_sha256": "…", "sha256": "…", "size": 1, "zst_sha256": "…", "zst_size": 1}],
 "facts": "facts.json"}
```

- `round`：1 是第一遍内核构建之前的占位文件，2 是第二遍的文件。
- `features`：恰好是分给这个插件的选中目标（点名它的、有 `generated` 条目的选中内置特性），每个带它的 `generated` 条目和 blob 目录（`blobs`，如果有），两轮都一样。
- `groups`、`modules`、`facts`：只给消费者（有 blob 目录的特性）点名的 embed 插件。第 1 轮给出的组不带 `members` 和 `providers`，也没有 `modules` 和 `facts`。每个组都要和 `plan` 一样落在这个插件的作用范围内：别的有特性仓库里、插件看不到它的 vendor 的组让构建在插件运行前停下（"module group <id> of vendor <v> is outside the scope of embed plugin <name>, which gets the modules of every module group of the build"，`config.invalid`）。

结果回答 `embed`，每个特性一项：

```json
{"schema_version": 2,
 "embed": [{"feature": "core/module_swap", "files": ["generated_blobs.S", "generated_table.h"], "blobs": ["net0"]}],
 "record": {}, "warnings": [], "errors": []}
```

- `files`：特性的 `generated` 条目，每个由插件写在运行目录的 `files/<feature id>/<path>`。
- `blobs`：上下文 `modules` 里的模块，lunar 把它们的 blob 写进特性的 blob 目录。

lunar 怎样跑一轮：

- 只运行每个带 `generated` 条目的选中内置特性所点名的 embed 插件，别的都不运行。点名的插件不存在或被项目插件遮蔽，解析以 `build.embed_incomplete` 失败。`build --plan` 检查同样的事。运行目录里只有 `context.json`，以及第 2 轮里给拿到模块的插件的、lunar 写的 `facts.json`。
- 插件可以在运行目录里留下 `log.json`（JSON，最多 8 MiB）。lunar 把它复制到构建的日志目录，名为 `<plugin>.embed-<round>.json`，钩子失败或被拒绝时也复制，并记下副本的 sha256 供构建记录使用。
- lunar 只读每个文件一次，路径是运行目录下的 `files/<feature id>/<path>`，不跟随链接（`files`、特性 ID 的每一段、文件本身都不行），并在写任何东西之前检查本轮的全部结果。以下情况钩子失败（`plugin.hook_failed`）：某项的特性不是点名这个插件的、有 `generated` 条目的选中内置特性之一，或同一特性列了两次；文件不是这个特性的 `generated` 文件、缺失、不是 UTF-8、含 NUL 或超过 1 MiB（每个特性 4 MiB）；第 1 轮要 blob、往没有 blob 目录的特性要 blob、要的模块不在它的上下文里；第 1 轮回答 `record`。`errors` 是 `plugin.hook_rejected`。
- 文本检查（是检查而不是屏障：vendor 的插件和它的内核源码一样受信任）：每个 `.incbin` 都在绑定了 blob 目录的生成 `.S` 源文件里（[特性](features.md)），并且正好写成用这个宏、这一项所要模块的 `__stringify(<M>/<module>.ko.zst)`；所要的每个模块正好被包含一次；`#include`、`.include` 和 `.incbin` 的路径都不含 `..`，也不从 `/` 开始。
- 跨结果（`build.embed_incomplete`）：每个目标的每个 `generated` 文件正好由一个结果写，第 2 轮里 lunar 签名的每个模块正好被要一次。等于、位于或包含暂存写进特性的文件的条目，也是 `build.embed_incomplete`。
- 写任何东西之前，lunar 检查本轮每个特性的每个目标位置（同样报 `build.embed_incomplete`，每行点出路径、原因、特性和它的 embed 插件）：暂存建的 `lunar/` 和特性 ID 的每一段都还在，是目录而不是链接（缺了也是 `build.embed_incomplete`）。通往生成文件或 blob 目录的路上已有的每个目录都是目录而不是链接（特性目录下面缺的目录不算问题：lunar 写的时候建）。它上一轮写的东西能删掉（它的目录里没有别的东西，名字按字节比较；类型也没变：它写的文件仍是普通文件，不是链接、FIFO、套接字或目录，它建的目录仍是目录）。生成文件的位置上没有东西，链接也不行。不是 lunar 建的 blob 目录里只有 lunar 上一轮写进去的 blob，连目录也没有。所以 `build.embed_incomplete` 之后暂存树保持原样，挡路的东西原样留着。检查过程中的 I/O 错误（比如某个目录不让读）是普通错误，点出路径、特性和它的 embed 插件；这时这一轮同样什么也不写。
- 然后 lunar 从暂存内核树的描述符出发写每个特性，经过 `lunar/` 和特性 ID 的每一段，从不跟随链接：删掉它上一轮在那里写的东西（别的不删），在空位上创建每个文件，创建 blob 目录（第 1 轮为空），再用它签名的模块写 `<module>.ko.zst`。写的是它检查过的字节，那时运行目录已经删掉了。写入过程中的失败（I/O 错误，或检查之后树被改动）是普通错误，这一轮在它之前写下的东西留着。

- 限制：钩子默认运行 60 秒，`plugin.toml` 的 `timeout` 可以改。结果最多 1 MiB，`record`（只在第 2 轮）最多 64 KiB。单个文件最多 1 MiB，一个特性的文件合计最多 4 MiB，`log.json` 最多 8 MiB。`modules` 里的模块名由 1 到 55 个字母、数字或 `_` 组成，且不是 `linux` 或 `unix`。

#### facts.json

第 2 轮里，lunar 在拿到模块的那个 embed 插件的运行目录里写 `facts.json`。里面是 lunar 解析好的内容，所以插件不用读二进制，也看不到主机路径。输入相同，字节相同。

```json
{"schema_version": 1,
 "kernel": {"exports": [["sym", "0x1234abcd"]], "builtin": ["a"],
            "built": [{"file": "foo-bar.ko", "name": "foo_bar", "exports": [["sym", null]]}],
            "not_loaded": ["b"]},
 "groups": [{"id": "groups/demo/wifi", "name": "wifi",
             "members": [{"file": "net0.ko", "module": {"parse": {"ok": {"name": "net0", "vermagic": "…", "undefined": [], "exports": [], "imports": [], "modinfo": [], "signed": false}}, "this_module": {"ok": "net0"}}}],
             "crcs": {"hwid": [["sym", "0x…"]]}, "complete": ["hwid"], "msm": [["sym", "0x…"]]}],
 "sets": [{"name": "aurora-OS3.0.305.0.WNACNXM",
           "files": {"vendor_dlkm/net0.ko": {"sha256": "…", "trailer": "ok", "module": {"parse": {"error": "…"}, "this_module": {"error": "…"}}}},
           "read": [{"name": "net0", "file": "vendor_dlkm/net0.ko"}],
           "stock": [{"key": "net0", "file": "vendor_dlkm/net0.ko"}],
           "scope": {"net0": ["qcom_hwid"]}}]}
```

- `kernel`：`exports` 是 `vmlinux.symvers` 里属于 vmlinux 的行，CRC 已规范化；`builtin` 是 `modules.builtin` 里的名字（没有这个文件就为空）；`built` 是本次构建里模块形态特性的模块，按构建顺序，每个带文件名、规范化后的名字和它的导出（缺 CRC 为 `null`）；`not_loaded` 是 `expect.modules_not_loaded` 的名字。
- `groups`：lunar 构建的每个模块组一项，`members` 是组构建产出的样子（原始模块，未去符号、未签名）。一个模块是 `{"parse", "this_module"}`，两者各自独立地是 `{"ok": …}` 或 `{"error": "<文字>"}`，因为损坏的模块可能一个失败而另一个正常。`parse.ok` 有 `name`（modinfo 的名字，没有就取文件名）、`vermagic`、`undefined`、`exports`、`imports`（符号和它们的 CRC）、`modinfo` 和 `signed`。`crcs` 是 lunar 按源码为组的原厂提供者算出的 CRC，以提供者名为键（`complete` 列出那些表必须覆盖全部原厂导出的提供者），`msm` 是 vendor 内核树的 `Module.symvers`。
- `sets`：`build.sets` 里每个模块集一项，按顺序。`files` 以 `<分区>/<文件>` 这样的标签为键，报错文字里也用它代替主机路径：`sha256` 是去掉签名的镜像，`trailer` 是 `"ok"`、`"none"` 或 `{"bad": "<原因>"}`。`read` 是 `lunar verify static` 加载的那份模块集视图（`meta.toml` 列出的分区里的模块，名字取 modinfo 名），`stock` 是对每个成员名扫描 `vendor_boot`、`vendor_dlkm` 和 `system_dlkm` 找到的镜像，`scope` 是为每个成员名提供符号的原厂模块。

### scan 阶段

用 lunar crate 的特性的源码检查（unsafe 预算和源码规则、内核导入、宏风格、Rust 条目顺序、`lunar_` 前缀）不在 lunar 里。vendor 插件（lunar vendor 的 `lunar-rust`）在 `scan` 阶段回答这些检查：它在沙箱里读源码的副本，报告事实和发现。判定仍在 lunar：每条发现的码和级别、`allow` 条目、预算（`E-BUDGET`、`W-BUDGET-SLACK`）和豁免条目（[allow.md](../spec/allow.md)），所以无论谁读源码，检查打出的内容都一样。同一份回答里还有源码事实，lunar 由它们派生作用范围内特性的定义（[源码事实](#源码事实)），所以凡是读有 Rust 运行时的 vendor 的 vendor 索引的命令都会运行这个阶段：构建及其计划、`lunar profile show --resolved`、`lunar explain`、`lunar check --all`（它的 `vendor` 节）、`lunar vendor check`、`lunar vendor bless`，以及判断 `macro-style` 或 `lunar-kernel-api` 条目是否仍在使用的 `lunar allow` 命令。

用哪个插件：提供者特性的 `[provides] rust_runtime`（[features.md](features.md#特性manifesttoml的检查)）在 `plugin` 里写它的名字。它必须是提供者的 vendor 声明的插件，`hooks` 里有 `scan`、`generate` 和 `inspect`，`[gates]` 里写明各关卡，还有 `[inspect]` 表；别的 vendor 插件写了 `scan`、`generate` 或 `inspect`、提供者的 vendor 没有声明这样的插件、或同名插件的 `hooks` 缺 `generate` 或 `inspect`，都是 `E-PROV`。和运行时插件同名的项目插件不能代替它（`lunar vendor lock` 拒绝写锁，构建拒绝运行，都是 `config.invalid`）。它的权限是 `sandbox`，所以 `trust.toml` 里这个 vendor 条目的 `plugins` 级别至少要是 `sandbox`。

作用范围：提供者所在 vendor 的特性，以及直接 `requires` 它的 vendor 的特性（[作用范围](#作用范围)），每个特性是一个单元，不论它们在哪个有特性的仓库里。插件照旧只读一棵树：lunar 把每个单元从它自己的仓库（构建时是这个仓库的暂存目录）拷进交给插件的同一份输入里；两个仓库的特性一个落在另一个里面时拒绝（`vendor.not_supported`）。提供者必须是 lunar 仓库的特性：由别的有特性的仓库提供 Rust 运行时是 `vendor.not_supported`。别的 vendor 里有 Rust 源码的特性是 `E-VENDOR`（"`<id>` has Rust sources, but vendor `<v>` does not require `<提供者的 vendor>` directly; a vendor that uses the lunar crate requires the provider's vendor directly"），不交给插件；没有提供者时同样的特性是 `E-PROV`。

插件拿到什么：lunar 把每个单元的 `.rs`、`.c` 和 `.h` 文件复制到 `/lunar/in` 下（只读；特性的其他文件只按名字列出），并把 `context.json`（`schema_version` 2，`stage` 为 `scan`）写进运行目录和标准输入：

```json
{"schema_version": 2, "stage": "scan",
 "plugin": {"name": "lunar-rust", "version": "1.0.0", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "view": "full",
 "runtime": {"feature": "rust/lunar", "crates": ["lunar", "lunar_core"]},
 "gates": ["macro-style", "unsafe", "kernel-imports", "rust-order", "lunar-prefix"],
 "units": [{"id": "core/x", "vendor": "lunar", "dir": "src/core/x", "real": "/path/core/x", "files": ["build.toml", "ffi/mod.rs", "main.rs"], "unread": [], "boundaries": {"dirs": ["ffi"], "bindgen": null},
            "rust_roots": [{"path": "main.rs", "glue": true}], "bindgen_types": [], "kernel_types": ["task_struct"]}]}
```

- `view`：`full` 是命令读的 vendor 树（作用范围内的每个特性，用于检查和定义），`staged` 是计划或构建暂存的 vendor 视图，也就是要编译的字节，只含选中的特性。
- `gates`：插件锁行里的关卡（工作树里取自它的 `plugin.toml`），按顺序。`units[].boundaries` 是 lunar 算出的特性 FFI 边界（算不出时为 `null`）。豁免条目从不进上下文。
- `units[].rust_roots`：特性各对象的 Rust 根（对象及其部件的每个 `.rs` 源文件，按对象顺序，每个只出现一次），对象有 `glue = true` 时它的 Rust 叶子带 `glue`。`bindgen_types`：`[rust.bindgen]` 生成的 struct 标签，也就是 golden 里的内核类型加上特性自己头文件里的类型。`kernel_types`：golden `abi/kernel-types.txt` 列出的内核类型，不论有没有 `[rust.bindgen]`。lunar 从单元的 `build.toml` 和 golden 算出它们，这两个文件在复制源码时按同样的规则只读一次。它们不复制给插件，其中有链接、特殊文件或硬链接多于一个的文件时，和源码一样让这个特性不交给插件。
- 入口回答 `result.json`：每个单元，每个关卡一项（`findings`，每条有这个关卡的 `codes` 里的 `code`、单元里的 `file` 和从 1 起的 `line`；或者带 `kind` 和原因链的 `failure`），以及全部 24 种事实，每种是完整的，或不可读并写明原因：关卡读的七种（`unsafe_sites`、`macro_style`、`raw_sites`、`kernel_paths`、`public_kernel_paths`、`unstable_paths` 和 `core_ffi_paths`），加上 17 种源码事实（[源码事实](#源码事实)）。类型在 `crates/plugin-api/src/scan.rs` 和 `crates/plugin-api/src/facts.rs`，vendor 插件原样复制它们。
- 退出码 0 表示结果已写好，4 表示插件读不了上下文（`schema_version` 不同），其他都算钩子失败。超时 600 秒，plugin.toml 的 `timeout` 可改，`result.json` 最大 16 MiB。一条命令之内，lunar 按插件内容、上下文和所复制输入的摘要记住结果。

#### 源码事实

源码事实说的是源码按 lunar 的 Rust 约定写了什么。lunar 由它们做全部判定和派生，自己不读这些源码：

| 事实 | 插件报告什么 |
|---|---|
| `native_exports` | 每个 `.rs` 文件的 `#[lunar::export]` 条目和它的 `lunar::export_var!` 块里的每个条目（`vars`：条目名字所在的 `line` 和条目本身，文件里有条目时才写；条目给出 `symbol`、Rust 类型 `rust`、C 存储类型 `c`、`gpl`、`namespace`、写成 `pin` 的 `crc_pin`，以及作为 C 初始值的 `default` 或 `null`），以及每个 Rust 根定义的名字和在其中推导出的原生导出 |
| `header_refs` | 每个 `.rs` 文件的 `lunar::export_headers!` 列表 |
| `c_data_sites` | 每个 `.c` 文件的 `LUNAR_RUST_EXPORT_VAR*` 定义 |
| `imports` | 每个 `.rs` 文件的 `lunar::import!` 块和裸 `extern` 块 |
| `provider_index` | 每个 `.rs` 文件为从这个单元导入的特性定义了什么 |
| `bindgen_uses` | Rust 源码从 bindgen 输出里用了什么 |
| `kernel_type_roots` | Rust 源码用到的内核类型名 |
| `modules` | 模块宏（`lunar::module!` 和基于它的驱动宏） |
| `params` | `lunar::params!` 声明 |
| `crates` | 每个 Rust 根能到达的文件，根排第一 |
| `glue` | 每个胶水根的胶水宏 |
| `hook_sites` | `.rs`、`.c` 和 `.h` 文件里的 vendor 钩子注册，包括 C 的桥 |
| `abi` | Rust 源码声明的 ABI 面节点，以及 `.rs` 文件里的 ABI 模式 |
| `path_attrs` | `#[path]` 属性 |
| `trace_decls` | `.rs` 文件声明的 trace 系统（`lunar::trace_system!`） |
| `facade_uses` | `.rs` 文件写到的、进入运行时 crate 的路径，带上门控每处使用的 `cfg`，以及从 Rust 根到每个文件经过的门控 |
| `facade_table` | 运行时的每个 crate 根（`lunar` 是 `src/lib.rs`，`lunar_core` 是 `core/lib.rs`）在某个 `cfg` 下暴露了什么；除运行时提供者外的单元都为空 |

它们像 lunar 以前自己的读取器那样喂给特性解析和检查：`relations.requires`（导入，以及对运行时门面的无门控使用，[features.md](features.md#派生值和默认值)）、对象和模块名、`[params]`、原生导出和导出 golden、胶水、bindgen 的 `vars` 和 `functions`、内核类型、ABI 面、受限钩子计数，以及生成的 trace 头文件。构建取 `staged` 扫描的事实，其他命令取 `full` 扫描的事实。值就是插件读到的原文，控制字符也保留；只有消息和失败原因链受下面的控制字符规则约束。违反列出规则的源码事实（列了不是被复制文件的文件、行号为 0、Rust 根不是它到达的第一个文件、trace 系统的名字不是标识符或头文件不是相对路径）算不可读。有不可读源码事实的特性，或 lunar 没交给插件的特性，在检查里是一条 `E-RUST`，其他特性照常检查。需要这个事实的构建失败并写明原因（"cannot read the <kind> facts of the sources: …"）。

输入只复制，从不跟随链接。lunar 只打开 vendor 根一次（那里的链接是用户的选择），其下每个文件和目录都不跟随链接地打开。交给插件的只有扩展名属于被复制类型（`.rs`、`.c`、`.h`）的文件；其他文件只按名字列进 `files`，特殊文件和硬链接多于一个的文件也一样，插件看不到它们的内容。lunar 自己在复制时为扫描上下文打开每个特性里的其中两个文件，两个都不交给插件：`build.toml`（Rust 根和 bindgen 类型）和 `abi/kernel-types.txt`（内核类型）。lunar 按被复制文件的规则读它们，之后不再打开。被复制类型以外的其他文件从不打开。特性里任何位置的符号链接、扩展名属于被复制类型或是这两个文件之一的特殊文件（FIFO、套接字、设备）或硬链接多于一个的文件、不是 UTF-8 或带控制字符的名字、超过 16 MiB 的被复制文件或这两个文件之一都是错误，不会跳过：lunar 不把这个特性交给插件，`unsafe` 检查按 `E-RUST` 报出路径。其他关卡不在它上面跑，它的豁免条目也不按 lunar 没有的事实评判（不为它们出 `W-BUDGET-SLACK` 或 `W-ALLOW-UNUSED`）。符号链接沿用 unsafe 源码扫描的原话（"unsafe source scan does not support symlinks: …"），其余的是 "…; lunar copies only regular files with one link into the plugin sandbox"。被复制的文件加上每个特性的这两个文件合计超过 256 MiB 时整次扫描失败，不只是一个特性。复制时特性里 lunar 看不了、列不出或读不了的任何名字（目录，`patches/` 内外的 `.rs`、`.c` 或 `.h` 文件，或者 lunar 判断不出类型的名字）都使这个特性的每种源码事实不可读，原因是按 lunar 的路径顺序第一个这样的路径的错误（"cannot read <path>: …"）。嵌套特性上方目录里的这种错误也使嵌套特性的事实不可读。不论插件对这个特性怎么回答都是如此，而且先于 "lunar did not hand <ID> to the plugin"。特性目录含有、等于或位于某个 vendor 根的 `allow/` 目录（它的豁免条目）里时，在复制任何东西之前就是 `config.invalid`。

lunar 在采用回答之前先核对，不一致都是 `plugin.hook_failed`（[errors.md](../spec/errors.md)）：`schema_version` 不同或有未知字段；单元缺失、多出或重复，包括 lunar 没交出的单元；关卡缺失、重复或不在锁行里；发现的码不在它关卡的 `codes` 里（码、文件或消息里带控制字符的发现按下面的关卡作废处理，码不在 `codes` 里也不算这一条。每条发现单独判，所以同关卡另一条发现带控制字符时，自身不带控制字符、码却不在 `codes` 里的发现照样让钩子失败）；同一关卡既有发现又有 failure；failure 没有原因链；字符串超过 64 KiB，或发现和源码事实的值以外的字符串带制表符以外的控制字符；崩溃、超时、结果超限。发现指向单元没有的文件、行号为 0，或码、文件、消息里带控制字符（源码能把它带进消息），使这个关卡对这个单元的回答作废（malformed），其他关卡照常判定。诊断里的控制字符转义显示。缺一种事实，这个单元的整个回答就作废，不管有没有判定读这种事实（每个单元都必须有每种事实）：`lunar check --all` 给这个特性报一条 `E-RUST`，构建或 `lunar vendor bless` 报错，`lunar allow list` 和 `lunar check --all` 的 allow 节给这个特性的每条 `macro-style` 和 `lunar-kernel-api` 条目各报一条 `E-RUST`，不判在用与否（从不报 `W-ALLOW-UNUSED`），特性没有这类条目时给特性本身报一条 `E-RUST`（这两处的扫描请求所有特性），其他特性照常判定。事实和所复制的源码对不上（文件不恰好是所复制的 `.rs` 文件、行号为 0）时，用到它的每个判定都作废。`kernel-imports` 的 `W-CORE-FFI` 发现必须是每个用了 `core::ffi` C 类型的源文件恰好一条、在第一个点位、码就是它，否则该关卡作废。不管关卡的 `codes` 写什么，lunar 都按 `W-CORE-FFI` 报。问题按 lunar 的路径顺序报，不管插件按什么顺序列文件。回答作废时检查带 lunar 自己的话失败，从不悄悄通过。

插件只在 lunar 能信赖它时才运行，且在复制任何东西之前核对：宿主能做沙箱（scan 没有 `--no-sandbox`；没有 bubblewrap 是 `plugin.sandbox_unavailable`）；Rust 插件按已取的依赖离线构建，所以即使二进制已经建好，依赖也必须已取（`plugin.not_fetched`；vendor 工作树要 `lunar plugin fetch --vendor-dir <vendor 工作树>`）；锁定构建里 `lunar.lock` 按声明锁定了这个插件，包括 `hooks`、`gates` 和 `inspect`。lunar 在这里取一次插件目录的内容键：记忆和构建记录（工作树的 `revision`）都用它。每次扫描在复制任何东西、查记忆之前，都再核对依赖仍是已取的（`plugin.not_fetched`），且目录没变；目录变了的插件不运行（`plugin.hook_failed`）。每次扫描返回之前，不论是插件跑了还是记忆给了回答，lunar 都再取一次内容键：复制输入或插件运行期间目录变了，这次扫描失败（`plugin.hook_failed`），插件的回答这时既不记进记忆，也不写进记录。`lunar vendor lock` 把 `hooks` 和 `gates` 写进每个带钩子的 vendor 插件的锁行，有 `[inspect]` 表的插件还把它写成 `inspect`（这里只留几个关卡和标记）：

```toml
plugin = [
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
      scan = [
        {
          codes = [],
          id = "macro-style",
          units = "feature",
        },

        {
          codes = [
            "E-RUST",
          ],
          id = "unsafe",
          units = "feature",
        },
      ],

      inspect = [
        {
          codes = [
            "kmi.kcfi_mismatch",
          ],
          id = "hooks",
          units = "built",
        },

        {
          codes = [],
          id = "legacy-list",
          units = "image",
        },

        {
          codes = [],
          id = "export-records",
          units = "built",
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
        objects = {
          sections = [
            ".rodata..lunar_kcfi",
          ],
          symbols = [
            "lunar_rust_vh_",
          ],
        },

        image = {
          symbols = [
            "lunar_rust_vh_",
          ],
        },
      },
    },
  },
]
```

锁定提交里的 `plugin.toml` 的 `hooks`、`gates` 或 `inspect` 与锁行不同时报 `plugin.not_locked`，运行 `lunar vendor lock` 并审阅变更。锁定运行找的标记取自锁行，从不取自工作树。工作树（`--vendor-dir`）没有锁行：关卡取自它的 `plugin.toml`，插件只在 `trust.toml` 给这个 vendor 仓库的 `plugins` 级别以内运行（[trust.md](../spec/trust.md)）。

构建记录：凡是来自 vendor 的构建，都把这次扫描写在 `build.json` 的 `plugins.<插件>.scan`，`<插件>` 是 Rust 运行时的插件。没有暂存 vendor 的构建（空 profile，或计划钩子什么都没选）不写，即使它读过 vendor 索引：

```json
{"schema_version": 1, "runtime": "rust/lunar", "from": "vendor:lunar", "origin": "locked", "revision": "<commit>",
 "gates": ["macro-style", "unsafe", "kernel-imports", "rust-order", "lunar-prefix"],
 "units": ["core/x"], "outside": ["drivers/y"], "covered": 5, "inputs": "<sha256>",
 "findings": {"W-RUST-ORDER": 0}}
```

- `runtime` 是构建的 vendor 里提供 Rust 运行时的特性，不管构建有没有计划它。`units` 是插件扫描过的计划特性，`outside` 是作用范围之外的计划特性。两者不重叠，合起来是全部计划特性。`covered` 是单元数乘以关卡数。`inputs` 是所复制输入的摘要；`findings` 按码统计插件的发现，它各关卡的每个码都有一项。作用范围内没有特性的构建，`units` 为空，没有 `from`、`origin`、`revision` 和 `inputs`。
- vendor 没有 Rust 运行时提供者时，没有可以挂靠的插件，lunar 就写 `plugins.lunar.scan`，`runtime` 为 null，全部计划特性都在 `outside`：

  ```json
  {"schema_version": 1, "runtime": null, "gates": [], "units": [], "outside": ["drivers/y"],
   "covered": 0, "findings": {}}
  ```
- `origin` 是 `locked`（`revision` 是锁定的 vendor 提交）或 `working-tree`（`revision` 是插件目录的内容键）。
- `lunar verify` 和 `lunar package` 拒绝这几种构建（vendor 记录指 `build.json` 里 `vendors` 的 `lunar` 那行）：
  - 有 vendor 记录却没有 scan 记录；
  - `features` 不是每项都带 `name` 的对象列表，或同一特性名出现两次，不论有没有 vendor（lunar 给每个计划特性只写一次、都写上名字，读不出的特性不能当成没有特性，一个扫描单元也不能同时覆盖一个特性的两种模式）；
  - 没有 vendor 记录，却计划了特性、选了 Rust 运行时提供者（`build.json` 的 `capabilities.rust_runtime`）或有 scan 记录。lunar 只从 vendor 计划特性，所以只有不带特性的构建两者都没有；
  - vendor 记录既不是锁定状态（有提交、`dirty` 为 false、没有 `path` 和 `head`）也不是工作树状态（没有提交、`dirty` 为 true、有 `path`）；
  - `origin` 和构建的 vendor 记录对不上；
  - 构建计划了或选了运行时提供者，记录的 `units` 里却没有它（提供者总在运行时的作用范围内）；记录写的提供者和所选的不同；构建计划了记录的 `runtime`，却没把它记成 `capabilities.rust_runtime`（lunar 给每个计划了提供者的构建都记它）；或者构建选了提供者、记录有单元、记录不在 `lunar` 名下，而 `runtime` 却是 null；
  - 集合或计数不自洽（特性或关卡列了两次、`covered` 不等于单元数乘关卡数、`inputs` 不是 sha256、工作树的 `revision` 不是小写十六进制的 sha256、`findings` 里有 lunar 不认识的码）。
- 锁定的构建还会在记录的提交上用本地克隆重新算出运行时提供者、单元、关卡和关卡的码：每个有特性仓库按 `vendors` 里它那一行记录的提交读，像构建那样组合起来，别的仓库里在运行时作用范围内的特性也和构建时一样算。所以记录不能写成别的提供者，也不能声称比这些提交所给的更少的特性或关卡，`findings` 也必须正好数这些关卡的码。克隆里没有某个提交时拒绝并提示去取（`vendor.commit_missing`），`lunar.toml` 没列的仓库那一行也拒绝。工作树在构建后就不在了（别的仓库的工作树也一样），所以它的记录只要自身一致、和 `build.json` 一致就信，打包时标明 vendor 是 dirty 的。

和 scan 阶段之前 lunar 自己跑的检查相比，可能不同的地方（现在没有哪棵树里有这样的源码）：

- 插件按字面、对照 lunar 列出的文件解析 `include!` 和 `#[path]` 的目标，从不查文件系统。经过一个没有文件的目录的目标（`empty/../x.rs`），以前因为目录存在而通过，现在是源码规则的 `E-RUST`。git 树里没有空目录，所以只有 vendor 工作树会碰到。
- 发现消息里的控制字符（比如来自带转义的目标路径）写成它的 `\u{..}` 转义（换行写成 `\u{a}`），不会让扫描失败。
- 运行时作用范围以外的特性没有源码事实：不从它的源码派生任何东西，那里的 C 特性的 `LUNAR_RUST_[R]VH` 桥注册也不计入受限钩子计数和 `lunar device gaps`。现在每个有这种注册的 C 特性都在作用范围内。
- Rust 根定义的名字（原生导出由它推导）也从不是 UTF-8 的文件里读，无效字节被替换。lunar 以前跳过这样的文件。

### generate 阶段

暂存会为用 lunar crate 的特性写出一些源码：原生导出和对象的 C 胶水、胶水辅助函数的 bindgen 头文件、跟踪文件和扩展布局。回答 `scan` 的那个 vendor 插件在 `generate` 阶段渲染它们的文本。判定和所有写入仍在 lunar：lunar 先在暂存的副本里判定每个特性（原生导出及其基线、对象胶水、跟踪声明、扩展布局），只把判定过的请求交给插件，检查整份回答，全部通过才写。

用哪个插件：提供者的 `[provides] rust_runtime` 在 `plugin` 里点名的那个（[scan 阶段](#scan-阶段)）。它的 `hooks` 必须同时有 `scan`、`generate` 和 `inspect`。同名插件缺 `generate` 会报 `E-PROV`，别的 vendor 插件写了 `generate` 也会报。项目插件写了它会报 `config.invalid`。插件可用的条件和 scan 阶段相同：lunar 能建沙箱，插件的依赖已取好，锁定构建里 `lunar.lock` 按声明锁定了它。

何时运行：每个有东西要渲染的暂存遍运行一次。内核树里的内置特性和运行时的扩展布局放在一起，模块构建的模块特性放在一起。没有请求的遍不启动插件，没有东西要生成的特性没有单元。

插件拿到什么：lunar 把 `context.json`（`schema_version` 2，`stage` 为 `generate`）写进运行目录和标准输入。插件没有输入目录，也不读任何文件，因为每个请求都在上下文里。版本 2 给 `native` 加了 `vars`：只认版本 1 的插件会忽略它们、漏掉它们的 C 存储，所以改为拒收上下文（退出码 4）。

```json
{"schema_version": 2, "stage": "generate",
 "plugin": {"name": "lunar-rust", "version": "1", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "runtime": {"feature": "rust/lunar", "crates": ["lunar"]},
 "marker": "@generated by lunar. Do not edit; run \"lunar build\" to regenerate.",
 "mode": "builtin",
 "units": [{"id": "core/x", "vendor": "lunar",
            "request": {"kind": "feature",
                        "objects": [{"name": "x", "sources": ["x.rs"]}],
                        "native": [{"object": "x", "root": "x.rs", "headers": ["linux/sched.h"],
                                    "exports": [{"export": {"name": "x_get", "gpl": true, "namespace": "",
                                                            "pin": "0x12345678", "ret": "int", "params": ["unsigned int"],
                                                            "rust_args": ["u32"], "rust_ret": "i32",
                                                            "signature": {"params": [{"c": null, "rust": "u32"}],
                                                                          "ret": {"c": null, "rust": "i32"}}},
                                                 "args": ["n"]}],
                                    "vars": [{"symbol": "x_ready", "rust": "i32", "c": "int", "gpl": true,
                                              "namespace": "", "pin": "", "default": "-1"}]}],
                        "glue": [], "helper_header": null, "traces": []}}]}
```

- `marker`：每个生成的文件都带的注释文本。
- `mode`：`builtin` 是暂存在内核树里的内置特性，`module` 是为模块构建暂存的模块特性。
- `units`：每个有东西要生成的特性一个，带特性的 `id`、它的 `vendor` 和 `request`。`kind` 为 `feature` 的 `request` 有特性的 `objects`（每个带生成之前的 `sources`）、`native`（每个有导出的对象的原生导出，已推导并对照基线检查，以及它的 `vars`：已批准的 `lunar::export_var!` 条目，对象生成的 C 文件定义它们的 C 存储、导出和 CRC 钉，按符号排序，没有时省略）、`glue`（每个 `glue = true` 的对象的胶水）、`helper_header`（声明胶水辅助函数的 bindgen 头文件，没有则为 `null`）和 `traces`（跟踪系统，各带声明它的文件）。路径相对暂存的特性目录。
- 运行时单元的 `id` 是运行时提供者特性，`request` 的 `kind` 为 `runtime`，要的是构建的扩展布局：`hash`、`totals`（每种区域整体的大小和对齐）、`features`（计划里声明了 `[ext]` 的特性，带已摆好的区域）和 `provider_builtin`（运行时提供者在这次构建里是不是内置特性）。

插件回答什么：`result.json`（`schema_version` 2），每个单元一项，按 `id`。lunar 会拒绝带有它不认识的字段的结果。特性单元有这些字段：

- `files`：要创建的文件，每个有 `path` 和 `text`。
- `append`：lunar 追加到请求点名的暂存源文件末尾的文本（有原生导出的对象的 Rust 根、跟踪系统的文件）。每项只放后缀。
- `members`：创建的 `.gen.c` 文件放进对象 `sources` 的位置，有 `object`、`file` 和 `index`，按顺序应用。
- `flags.local_include_dirs`：创建的文件需要的特性内包含目录。特性还没有列出的，lunar 按顺序加上。
- `failure`：代替以上字段，写 `kind`（请求不是插件能渲染的用 `malformed`，插件自己出错用 `internal`）和从外到内的原因链 `chain`。写了 `failure`，这个阶段以 `plugin.hook_failed` 失败。

运行时单元只有 `runtime`：`ext_layout_h` 是内核树里 `include/lunar/ext_layout.h` 的文本；`ext_layout_rs` 是提供者 `ext_layout` 处布局模块的文本，恰在 `provider_builtin` 为 true 时才写。

写任何东西之前 lunar 检查的内容，失败都是 `plugin.hook_failed`（[errors.md](../spec/errors.md)）：

- 结果对 lunar 要的每个单元各有一项，没有别的单元的项。
- 每段文本是不含 NUL 的 UTF-8，不超过 4 MiB。
- 创建的文件名是 `[A-Za-z0-9_.-]+.gen.c` 或 `.gen.h`，在特性的目录或它某个对象所在的目录里，不在 `contrib/` 或嵌套特性之下，尚不存在，不在特性的 `generated` 列表里，也只列一次。
- 创建的 `.gen.c` 文件不与特性的任何源码同主干（去掉扩展名的路径，含目录），因为两者会编译成同一个对象。每个有原生导出或胶水的对象是否拿到了生成成员，在 lunar 核对 inspect 回答时检查。有辅助函数的特性还要创建它的 bindgen 头文件。
- `append` 点名的是请求点名的、暂存的常规文件，不是生成文件或绑定文件，也不在 `contrib/` 或嵌套特性之下。
- 成员是特性有的对象的、创建的 `.gen.c` 文件，只加一次，应用时它的 `index` 不超过对象当时 `sources` 的末尾。
- 包含目录是 `.`，或由 `[A-Za-z0-9_-]` 组成的普通路径段，并且是特性里的目录。
- 布局文件只随运行时单元出现。`ext_layout_h` 不为空，`ext_layout_rs` 恰在提供者是内置特性时出现，并且替换的是提供者自己暂存源码里的常规文件。

有两项布局检查在插件运行之前做，失败时暂存直接停下，不启动插件：内核树里还不能有 `include/lunar/ext_layout.h`；提供者的 `ext_layout` 必须是它自己暂存源码里的常规文件，不是生成文件或绑定文件，也不在 `contrib/` 或嵌套特性之下。回答还会按第二条再查一次，头文件也只在仍不存在时才创建。

限制：退出码 0 表示结果已写好，4 表示插件读不了上下文（`schema_version` 不同），其他都算钩子失败。超时 600 秒，plugin.toml 的 `timeout` 可改。`result.json` 最大 16 MiB，其中每段文本最大 4 MiB。

lunar 不记住 generate 的结果，生成运行也不在 `build.json` 里加记录。

### inspect 阶段

编译出来的对象的检查也不在 lunar 里。对象生成之后，同一个 vendor 插件 `lunar-rust` 在 `inspect` 阶段回答这些检查：它在沙箱里读对象的副本，报告事实和发现。所有判定仍留在 lunar：批准哪些按值传递的聚合类型、slot 和 `[kmi] slots` 的比对、旧导出名单和声明的比对、导出记录、导出标记和胶水 kCFI 读数和源码声明的比对、哪些特性必须有对象、对象格式和下面的标记，所以不管谁读对象，检查打印的结果都一样。lunar 自己不再读任何 kCFI 记录、DWARF 文本、slot 记录、旧导出名单、导出记录、导出标记或胶水的 kCFI 函数。为这个阶段，它读对象只为了格式和标记；lunar 留在这个阶段之外的检查仍然读对象：C 数据定义及其标记、每个对象的 CRC 钉和 `[abi] kcfi_typeid` 字（见下面判定的第 4 步）。

用哪个插件：提供者的 `[provides] rust_runtime` 在 `plugin` 里点名的那个（[scan 阶段](#scan-阶段)）。它的 `hooks` 必须有 `scan`、`generate` 和 `inspect`，并且有 `[gates] inspect` 和 `[inspect]`。同名插件缺 `inspect` 会报 `E-PROV`，别的 vendor 插件写了 `inspect` 也会报。项目插件写了它会报 `config.invalid`。插件可用的条件和 scan 阶段相同，并且 `lunar.lock` 按声明锁定了它，包括 `inspect`。inspect 关卡是 lunar 判定的封闭集合，共五个，插件回答的恰好是这几个（多一个或少一个都是 `E-PROV`，"… answers inspect gate <id> for <units> units, which lunar does not judge …"）：

| 关卡 | 单元 | 码 | 读什么 | 事实 |
|---|---|---|---|---|
| `signature` | built | `kmi.signature_mismatch` | 每个钩子桥和导出桥的 C 半边和 Rust 半边，取自定义了桥的对象的 DWARF 文本 | `by_value_uses` |
| `hooks` | built | `kmi.kcfi_mismatch` | 每个 Rust 钩子、参数和回调定义以及每个带检查的间接调用的 kCFI 哈希，和对象及 `vmlinux` 里的 C 侧比对 | `kcfi` |
| `slot-records` | built | 无 | 每个对象的 `.rodata.lunar_slots` 记录 | `slot_records` |
| `legacy-list` | image | 无 | `vmlinux` 的旧导出名单 | `legacy` |
| `export-records` | built | 无 | Rust 根的导出记录、生成的 C 单元里的导出标记、生成的胶水的 kCFI；检查每条记录的格式和每个胶水对象的各项检查 | `export_records`、`export_markers`、`glue_kcfi` |

inspect 关卡的每个发现都会让构建停止。关卡读不了给它的东西时报一个带原因链的失败：构建以 `runtime.failed` 和这条链停止。`export-records` 没有码，也从不报发现，只会失败：输入读不了或对象不是 ELF 时是 `unreadable`，读到了但内容不对时（导出记录格式不对，或对象胶水违反下面的某条规则）是 `malformed`。

单元：built 单元是一个有自己目录的计划内特性的对象目录，内置特性是 `out/lunar/<id>`，模块是它的暂存目录，里面所有 `.o` 和 `.ko`（嵌套特性的也算）按路径排序。扩展点的贡献者没有单元：它的对象在宿主的目录里。image 单元是链接出来的 `vmlinux`。单元的 ID 就是特性的 ID，加载了 Rust 运行时时，特性不能叫 `image`（`config.invalid`）。

何时运行：内置特性在第一次链接出 Image 之后运行一次（带 image 单元），作用范围内的每个模块在编完之后、strip 和签名之前各运行一次。只有运行时作用范围内的特性的单元交给插件（[scan 阶段](#scan-阶段)）。没有计划内特性在作用范围内的构建不启动插件，旧导出名单这时是 `absent`。插件的前提条件和 scan 阶段相同，在同一个无网络的沙箱里运行。

插件拿到什么：lunar 把每个单元的对象、镜像和 DWARF 文本复制到 `/lunar/in`（只读），并把 `context.json`（`schema_version` 2，`stage` 为 `inspect`）写到运行目录和 stdin。里面没有 `.config`、symvers 文件，也没有 vendor 源码的副本；每个特性的构建描述由 lunar 解析好放在 context 里。

```json
{"schema_version": 2, "stage": "inspect",
 "plugin": {"name": "lunar-rust", "version": "1.0.0", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "runtime": {"feature": "rust/lunar", "crates": ["lunar", "lunar_core"]},
 "mode": "builtin",
 "gates": ["signature", "hooks", "slot-records", "legacy-list", "export-records"],
 "vmlinux": "kernel/vmlinux",
 "units": [{"id": "core/x", "kind": "built", "dir": "units/0", "provider": false,
            "objects": ["x.o", "y.o"],
            "build": {"objects": [{"name": "x", "sources": ["main.rs"], "generated": ["x_glue.gen.c"],
                                   "glue": true, "exports": false,
                                   "derived_glue": {…}, "params": []}]},
            "dwarf": [{"object": "x.o", "text": "dwarf/0/x.o.txt"}]},
           {"id": "image", "kind": "image", "dir": "", "objects": [], "provider": false, "dwarf": []}]}
```

- `mode`：`builtin`（内置特性和镜像）或 `module`（这一个模块，也是唯一的单元）。`gates` 是插件锁行（工作树里是它的 `plugin.toml`）里的 inspect 关卡，按顺序。`vmlinux` 是镜像的副本，kCFI 检查拿它里面的 C 函数去比对。
- `units[].objects` 是单元的对象，相对它的 `dir`。`build` 是特性的构建描述，镜像是 `null`。每个对象有 `name`、`sources`（Rust 根用暂存后的名字）、`generated`（generate 加给这个对象的 `.gen.c` 文件，相对特性目录，按它回答里的顺序；没有加时为空）、`glue`，以及给 export-records 关卡用的三个字段：`exports`（对象拥有至少一个原生导出时为 true；有胶水对象的特性里一律为 false）、`derived_glue`（lunar 为胶水对象推导出的胶水，其他对象为 `null`）和 `params`（胶水对象的 Rust 源码里声明的、带前缀且没有 `#[cfg]` 的运行时参数，按源码顺序；其他对象为空）。
- `units[].dwarf`：单元里每个定义了 `[inspect] dwarf.symbols` 某个前缀的符号的 `.o`（不含 `.ko`）的 DWARF 文本，由构建钉住的工具链的 `llvm-dwarfdump --debug-info` 打印。lunar 在副本上运行它，从不在原件上运行；构建在容器里时，在构建里一个不与别处共用的目录中再放一份副本。选中的对象不是可读的 ELF 就让构建失败。插件自己从不为 DWARF 运行任何工具。

输入是复制的，从不跟随链接。lunar 把构建写出的目录打开一次，下面的每一级目录都不跟随链接地打开。它先查看每个对象，再重新打开同一个文件来读。对象名的符号链接、特殊文件（FIFO、socket、设备）或硬链接数大于一的文件，以及读不了的对象，都是报路径的错误，不会跳过（指向目录的符号链接不进入）。单个文件最多 2 GiB（带调试信息的镜像有几百 MiB），一次运行的副本和 DWARF 文本合计最多 8 GiB，超过就让构建失败。只有对象会到插件那里。退出码 0 表示结果在，退出码 4 表示插件读不了 context（另一个 `schema_version`），其他都让钩子失败。超时 600 秒，`plugin.toml` 的 `timeout` 可以改，`result.json` 最多 16 MiB。lunar 不记忆 inspect 的结果。

回答：`result.json` 对 context 里的每个单元有一项，包含：

- `gates`：单元种类对应的每个 inspect 关卡一项（`built`：`signature`、`hooks`、`slot-records`、`export-records`；`image`：`legacy-list`），各带 `findings`（`code`、单元里的某个 `object` 或没有、`message`），或带 `failure`（`kind` 为 `unreadable`、`malformed` 或 `internal`，以及原因链）。
- `facts`，每个带 `status`：`complete`（有 `value`）或 `unreadable`（有原因 `chain`）。built 单元有 `kcfi`（`probes`：核对过哈希的定义）、`slot_records`（每个有记录的对象，附每条记录的文本）、`by_value_uses`，以及 `export_records`、`export_markers` 和 `glue_kcfi`（见下）；image 单元有 `legacy`，是 `absent`，或是带 `entries`（`symbol`、`module`）的 `present`，按链接顺序，重复的保留。`by_value_uses` 里的 `objects` 是 signature 关卡读过 DWARF 文本的对象（单元 `dwarf` 里的那些），`uses` 是每处 C 和 Rust 一对按值传递聚合类型的地方：`call`（`direct` 或 `indirect`）、位置 `at`（如 `hook x parameter 2`）、两边各自的 `kind`（`struct`、`union`、`array` 或 `other`）、`name` 和 `bytes`，以及给消息用的 `c_text` 和 `rust_text`。单元需要的某类事实回答里没有，整个回答就是 malformed。
  - `export_records`：`objects` 是构建描述里每个 Rust 根的对象，也就是相对单元目录的 `<根>.o`，按构建顺序（特性有胶水对象时为空）。`records` 是这些对象里的记录，按对象和段的顺序，每条有 `object`、`name`、`gpl`、`namespace`、`pin` 和 `signature`。插件只检查每条记录的格式。重复的只报告，不拒绝。
  - `export_markers`：每个拥有原生导出的对象和每个胶水对象的 `generated` 里的每个文件各一项，先按构建顺序，再按 `generated` 的顺序，带 `object`、它的 `kind`（胶水对象为 `glue`，否则为 `native`）、`file`（`<主干>.c` 文件对应的 `<主干>.o`）和这个文件定义的标记的 `names`（带 `__export_symbol_` 前缀的已定义符号，去掉前缀，排序，每个只出现一次）。一个对象可以有不止一个生成成员（trace 单元加给第一个对象），所以可以有不止一项。lunar 先把同一个对象所有项的名字合在一起再判定。
  - `glue_kcfi`：每个胶水对象一项，按构建顺序，有 `owner`，生成的函数和它点名的原生函数的 `names`（排序），胶水的间接调用 `indirect` 及其目标，插件读到的 `functions`（名字、段、偏移、kCFI 前缀哈希，以及带检查的调用和它们的哈希；先读生成的胶水对象，再读 Rust 对象），以及胶水对象里每个带检查的间接分支 `branches`（段和偏移）。
- `notes`：给构建日志的行，各有 `gate`、`object`（或没有）和 `text`。带 `-v` 时 lunar 打印 `<单元目录>/<object>: <text>`。

类型在 `crates/plugin-api/src/inspect.rs`，vendor 插件逐字复制它。

插件读什么、lunar 判什么：插件读 Rust 根的导出记录（并检查它们的格式）、生成的 C 单元里的标记和生成的胶水的 kCFI；对胶水对象，它还检查对象本身（运行时参数、数据定义、per-CPU 锁、SRCU 和通知链头、直接桥和 Rust 函数）。其余都由 lunar 判：记录和扫描声明的导出（名字、GPL、命名空间、钉和签名）比对，重复记录，哪个根拥有哪条记录，每个对象的标记，最终的 symvers，C 数据导出，每个胶水对象的胶水标记和 symvers；然后是插件的失败；最后是胶水 kCFI 和 `abi/expected-glue.kcfi` 的比对。插件对每个胶水对象按构建顺序做检查，第一个失败就让关卡失败，三种事实仍然完整，所以 lunar 先判标记和 symvers。

lunar 先核对回答。以下情况都报 `plugin.hook_failed`（[errors.md](../spec/errors.md)）。

- **格式和单元。** `schema_version` 不同或有未知字段；单元缺、多或重复。
- **关卡和发现。** 关卡不是锁行里的 inspect 关卡、属于另一种单元、缺或重复；发现的码不在它所属关卡的 `codes` 里，或发现的对象不是单元的对象；同一个关卡既有发现又有失败，或失败的原因链为空。
- **事实。** 事实缺、是这种单元没有的种类，或事实 unreadable 而它的关卡没有失败；`by_value_uses.objects` 和单元 `dwarf` 的对象不完全一致（顺序也要一致，signature 关卡必须读完每一个）；`export_records.objects` 不是单元构建描述里的各个根（顺序也要一致），或记录属于别的对象；任何对象（包括胶水对象）的 Rust 根，它的对象 lunar 没有复制（不管事实怎么说）；`export_markers` 不是对每个有导出的对象和每个胶水对象的 `generated` 里每个文件的对象恰好一项（带这个对象和它的 `kind`，`file` 是单元里以 `.gen.o` 结尾的对象），或还有别的项（有导出或胶水而没有生成成员的对象没有项，因而失败）；`glue_kcfi` 对每个胶水对象不是恰好一项；这三种事实中有 unreadable 的，而 `export-records` 没有失败；slot 记录属于单元没有的对象；note 属于没有为这个单元回答的关卡。
- **大小和运行限制。** 字符串超过 64 KiB，或带制表符以外的控制字符；崩溃、超时、结果超限。

判定按一次调用的顺序：

1. 对象格式：构建编出的每个单元（不论在不在运行时作用范围内）的每个 `.o` 和 `.ko` 都必须是小端 64 位 arm64 ELF 文件，不论插件运行、只扫描标记还是没有加载 Rust 运行时。lunar 读 `vmlinux` 时同样检查它：插件运行时查它的副本，插件不运行时在扫描镜像的标记之前查；没有加载 Rust 运行时时 lunar 不读 `vmlinux`，这里也就不检查它的格式。不符合时构建以 "<path>: kCFI inventory requires little-endian arm64"（或 "… requires native ELF"）失败。这一步在插件运行之前。
2. 标记（见下）。
3. 作用范围内的每个特性：`signature` 的发现是 `kmi.signature_mismatch`（`at` 为特性）。没有发现时 lunar 判定 `by_value_uses`：只放行 `direct` 调用，两边都是结构体、名字和尺寸相同，尺寸是 `cpumask` 的 8 字节，或特性的 `by-value-aggregate` 条目给的（[allow.md](../spec/allow.md)）；其他用法都以 "<位置>: unsupported by-value aggregate: C <类型>, Rust <类型>" 报 `kmi.signature_mismatch`。
4. 接着是 lunar 保留的导出检查、CRC 钉和 `[abi] kcfi_typeid` 的字；然后是对象：必须有对象的特性（有 Rust 对象或子目录的内置特性，以及所有模块）一个也没有，就以 "<feature>: no objects found for Rust kCFI hook gate in <目录>" 失败。
5. `hooks` 的发现是 `kmi.kcfi_mismatch`（`at` 为特性）。
6. slot：lunar 汇总单元里各对象的记录，要求每条都列在特性的 `[kmi] slots` 里，否则以 `E-SLOT-UNDECLARED` 失败（[validation.md](validation.md#替换件比对)）。
7. 内置特性之后，镜像的旧导出名单（`absent` 或各条目）走 lunar 保留的检查：条目和 `[abi] legacy_symbol_get` 的声明比对，查找函数不能在 symvers 里导出。插件没运行时的 `present` 名单不会被读：这样的镜像带着下面的标记，是 `E-PROV`。

进度行的措辞不变（"kCFI hook gate passed (<n> probe definitions)"、"slot gate passed (<n> slots)"、"C/Rust signatures checked in <n> objects"），数字由 lunar 从事实里数出。运行时作用范围外的特性和贡献者不打印这些行。

#### `[inspect]` 表

运行时插件的 `plugin.toml` 在 `hooks` 里有 `inspect` 时必须有 `[inspect]` 表。`lunar vendor lock` 把它抄进插件的锁行，锁定运行用锁行里的，从不用工作树里的：

```toml
[inspect]
dwarf = { symbols = ["__lunar_rs_", "lunar_rust_export_", "lunar_rust_vh_"] }
markers = {
  objects = { sections = [".rodata..lunar_kcfi", ".rodata.lunar_slots"], symbols = ["lunar_hook.", "lunar_param.", "lunar_rust_vh_"] },
  image = { symbols = ["__lunar_rs_", "__start___lunar_symbol_get_allow", "lunar_rust_vh_"] },
}
```

这里是节选：lunar vendor 的插件为对象列了十个段和十二个符号前缀，为镜像列了四个符号。

- `dwarf.symbols`：符号前缀，用来选出 lunar 为 signature 关卡打印 DWARF 文本的对象。它不能为空，每个前缀也要在 `markers.objects.symbols` 里。
- `markers.objects`：只有按运行时 ABI 构建的对象才有的段名（整名匹配）和符号前缀（匹配对象里定义的符号，标签和链接器符号也算）；`sections` 和 `symbols` 合起来不能为空。`markers.image.symbols`：`vmlinux` 的同类标记，不能为空。
- 名字不能为空，只含 `[A-Za-z0-9_.]`，同一个列表里每个只出现一次。表违反规则时，在 `plugin.toml` 里报 `config.invalid`，在锁行里报 `E-PROV`（"its row in lunar.lock breaks a rule of [inspect]: …"）。

#### 标记

标记表示某个对象或镜像用了 lunar crate 的 ABI，而这只有插件能检查。lunar 在自己读的对象里找标记，没有插件检查过的就拒绝：

- 运行时作用范围外的 built 单元里的对象带标记会报 `E-VENDOR`："<特性>: <路径> carries runtime records (section <s>, symbol <y>), but vendor <v> does not require <提供者的 vendor> directly; a vendor that uses the lunar crate requires the provider's vendor directly"。作用范围外的贡献者，如果它的宿主在范围内，同样处理（"<特性>: contributes objects to <宿主>, which is in the Rust runtime's scope, so the provider's plugin reads them, but vendor <v> does not require … directly"）。第一处命中就让构建停止，提示是把提供者的 vendor 加进 `requires`。
- 插件不运行（没有计划内特性在作用范围内）而加载了运行时时，每个 built 单元的每个对象和 `vmlinux` 都会扫描。命中会报 `E-PROV`："<路径> carries runtime records (…), but no planned feature is in the Rust runtime's scope, so its plugin does not read them"。对 `vmlinux`，输出段名出现在 `markers.objects.sections` 里也算（孤立的标记段）。标记取自插件在 `lunar.lock` 里的锁行（锁行和锁定提交里的 `plugin.toml` 不同报 `plugin.not_locked`，锁行或文件没有 `[inspect]` 报 `E-PROV`），vendor 工作树则取自它的 `plugin.toml`。
- 普通的 C 对象和不带运行时构建的内核镜像一个标记也没有。没有加载 Rust 运行时时什么都不扫描，只检查各单元对象文件的格式（不读 `vmlinux`）。

#### 构建记录

运行时插件扫描过特性、并检查过它们的构建，在 `build.json` 里写 `plugins.<插件>.inspect`，与扫描记录并列：

```json
{"schema_version": 1, "origin": "locked", "revision": "<commit>",
 "gates": ["signature", "hooks", "slot-records", "legacy-list", "export-records"],
 "units": ["core/x", "image"], "contributors": ["core/y"],
 "counts": {"core/x": {"probes": 12, "signature_objects": 2, "slots": 1, "legacy_entries": 0},
            "image": {"probes": 0, "signature_objects": 0, "slots": 0, "legacy_entries": 3}},
 "pass": 1}
```

- `origin` 和 `revision` 与扫描记录一致（回答两者的是同一个插件）；`gates` 是插件回答的 inspect 关卡，按顺序。`units` 是作用范围内有自己目录的计划内特性，加上 `image`；`contributors` 是没有自己目录的那些。两者合起来恰是扫描记录的 `units` 加 `image`，没有重复，`counts` 给每个单元一项。`pass` 为 1：关卡失败的构建没有 `build.json`。
- `lunar verify` 和 `lunar package` 拒绝这样的构建：扫描记录有单元而没有 inspect 记录、记录读不了、`schema_version`、`pass`、`origin` 或 `revision` 不对，记录在与扫描记录不同的插件名下，单元、贡献者或关卡重复，有单元没有 counts 或缺 `image`，没有关卡或关卡不是 lunar 判的那五个（记录里只有早先四个关卡的构建也拒绝：重新构建），或者给 `image` 记了 slot、探针或签名对象数、给已编单元记了 legacy 条目数。提前停止（`until`）的构建什么也没编，不需要它，也必须没有它；它如果还记了镜像、镜像大小或模块，同样拒绝。
- 对锁定构建，它们还会从锁定提交的 vendor 克隆重新算出关卡和贡献者：记录里的 `gates` 要等于那里插件 `[gates] inspect` 的关卡，`contributors` 要等于作用范围内贡献给某个宿主的计划内特性。所以记录不能声称比这个提交给出的更少的关卡。工作树的记录只要自洽并与扫描记录一致就信它。

### lunar 强制执行的规则

vendor 的 embed 插件和它的 vendor 的内核源码受同样的信任：那些源码是在构建签名密钥触手可及的情况下编译的，所以插件往自己 vendor 的特性里写文本，并不会得到 vendor 本来没有的权限。因此上面的文本检查是检查，不是屏障：它们能抓住错误，拦不住恶意的 vendor。检查只看照原样写出的 `.incbin`、`.include` 和 `#include` 的操作数，已知的绕过办法有：`#include_next`、`#embed` 和 `#import`；在一个格式正确的 `.incbin` 之前用 `#define` 或 `#undef` 改掉 blob 宏或 `__stringify`；用汇编的 `.macro` 拼出指令。这些都能把内核构建读得到的文件嵌进去，比如 out 树里的 `certs/signing_key.pem`。下面的规则不管哪个插件在跑都成立，保护的是持久的构建密钥（`$LUNAR_HOME/keys/<名>/`，同一源码的每次构建都复用它）、构建记录、别的 vendor 的特性、项目对「换什么」的选择，以及插件有 bug 时的构建。

- 挂载：每个运行插件代码的沙箱都按同一份挂载策略检查，见上面「权限和沙箱」；绑定 `keys`、`tmp`、`work`、`modules`、`cache`，或绑定包含它们、位于它们里面的路径，一律以 `plugin.sandbox_unsafe` 拒绝。
- 签名：lunar 只给本次构建里它按源码构建的模块组的模块签名，用构建的密钥。组构建的每个产物只读一次，在 lunar 新建的目录之下，必须是常规文件而不是链接；facts、签名和名字检查用的都是这些字节，压缩后的 blob 解压后必须正好是这些检查读过的签名后字节，否则构建停止。组构建到签名之间不运行任何钩子。插件或命令行交进来的东西一概不签。签名时列出所有问题再停止构建：模块签名后没有签名、文件名与 `.gnu.linkonce.this_module` 里的名字与 modinfo `name` 不一致、vermagic 与构建的 `.config` 不符。
- blob 与文本：只有 lunar 写 `<blob 目录>/<module>.ko.zst`（对它签过名的模块做 `zstd -19 --no-check`）。插件只写文本，只写 `generated` 里列出的文件，每个最多 1 MiB，每个特性最多 4 MiB（上面的文本检查）。
- 目标：结果只写点名这个插件的选中内置特性，只写它们 `generated` 列表里的路径，blob 只写进特性的 blob 目录。
- 唯一的消费者：设备选了 lunar 构建的模块组时，恰有一个选中的内置特性有 blob 目录（消费者），只有它点名的 embed 插件拿到 `groups`、`modules` 和 `facts`。如果项目遮蔽了带 `generated` 条目的选中特性所点名的 embed 插件，或构建里没有这个插件，解析以 `build.embed_incomplete` 失败。有消费者却没有 lunar 构建的组，或有组却没有消费者，会报 `config.invalid`。
- 记录：`build.json` 在 `embedded` 下列出每个内嵌的 blob（[commands.md](../spec/commands.md#模块组的构建记录)），带插件、来源和修订（锁定的 vendor 提交，或工作树插件的内容摘要）。
- 完整：每一轮里每个 `generated` 路径正好由一个结果写，第 2 轮里每个签名的模块正好被要一次。第二遍内核构建之后，每个 blob 的完整 zstd 帧都必须出现在最终的 `Image` 里（只看是否出现；表是否指向它由 vendor 负责）。
- unsafe 键：有 lunar 构建的模块组时，lunar 会拒绝开着任何 `[unsafe]` 键的构建。
- 遍数：第 2 轮和第二遍内核构建恰在选了这类组时运行；围绕这一遍的签名密钥检查保留。

### 构建怎样用钩子

`lunar build`、`build --plan`、`profile show --resolved` 和 `check --all` 以同样的方式解析特性：

1. 先对 profile、板级层和键点名的特性做计划。有带 `plan` 钩子的插件时，钩子看到这个闭包；它们选的特性插在选择的最前面，每个一次，内建形态，按插件顺序，然后重新计划。放在最前面，排在它后面的特性（`optional`、`after`）都不会因它后移，其余特性的顺序保持原样。plan 钩子选的特性在 `profile show --resolved` 里的层是 `plugin`。
2. `configure` 钩子看到最终计划。它们设的选项进入各自特性的层配置，再带着这些选项计划一次，所以每个值都是所属特性片段里的一行，和其他选项值一样做断言检查。profile 或板级层也设了的选项，或两个插件都设的选项，报 `config.invalid`，并点出两方。
3. `configure` 钩子所报的不加载的模块（名字比较时 `-` 与 `_` 等同）供留在 lunar 里的检查使用：本次构建产出的模块在其中、`E-BOOT-BLOCKLIST`、关系里的原厂模块（`E-REL`）、预检（`E-SLOT-STOCK`）以及作为 facts 的 `not_loaded` 给 embed 插件做模块组检查。`build.json` 在 `expect.modules_not_loaded` 下记录它们（`names`；`sources`，每个来源后跟 `(plugin <名>)`；`logs`，按模块名列出预期它的插件的日志行，QEMU 检查读它们：`{"<名>": ["<行>", …]}`），并在 `plugins.<名>.<阶段>`（`configure`、`embed`）下记录每个钩子的 `record`。
4. `lunar device gaps` 对它的合并结果以同样的方式跑钩子，但不应用选项。钩子跑不了时，由钩子决定的项为 `unchecked` 并写明原因。

`scan` 钩子不选择也不配置任何东西。它为 Rust 运行时作用范围内的特性运行（[scan 阶段](#scan-阶段)）：上面各步由它的源码事实派生这些特性的定义，它的关卡喂给源码检查，构建把这次扫描记在 `build.json` 的 `plugins.<名>.scan`。`generate` 钩子同样不选择也不配置任何东西：它按 lunar 判定过的请求渲染暂存生成的源码（[generate 阶段](#generate-阶段)）。`inspect` 钩子也一样：它读构建为这些特性编译出的对象和镜像，构建把它记在 `build.json` 的 `plugins.<名>.inspect`（[inspect 阶段](#inspect-阶段)）。

我们 vendor 的内核模块黑名单就是这样一个插件（[内核侧模块黑名单](build.md#内核侧模块黑名单)）。

## Requires

插件在 `plugin.toml` 的 `requires` 里写它需要的插件和特性，是一个表数组：

```toml
[[requires]]
plugin = "device-info"

[[requires]]
feature = "oems/acme/mm/zram"
optional = true
enables = "Checks of the acme zram group"
```

- 每个条目只写一个插件（按名字）或一个特性（按 ID），各写一次，不能写插件自己。条目没有版本。
- 硬条目（不带 `optional`）满足了插件才运行。可选条目（`optional = true`）必须带 `enables`：一行，
  最多 200 字节，说插件只在条目满足时才做什么。上下文说条目不满足时，插件自己关掉那部分。硬条目
  不带 `enables`。
- `plugin` 条目满足 = 那个名字的插件（项目有就是项目的）在、能运行（按声明锁定、在信任范围内），
  并且它自己的硬条目都满足。`feature` 条目对一次构建满足 = 特性在这次构建里生效：被选中，最终
  `enable` 开着（`build.json` 的 `features[].active`）。没有构建时（`plugin list`、`plugin show`、
  `vendor check`、命令插件），写 vendor 源码里有的特性的条目要构建时才定：`met` 为 `null`，不让
  插件不可用。项目没加载的可选 vendor 的插件永远不在，没有构建时它的特性也不在。vendor 的插件只在
  vendor 源码里有这个特性、且特性属于它的 vendor 能写的 vendor 时才满足 `feature` 条目，不管旧构建
  记了什么；读不了 vendor 源码时它的 `feature` 条目都不满足。
- 有钩子或注册 profile 键的插件只写插件。它的硬条目写的插件、以及这些插件的硬条目再写的插件，每次
  构建都必须在：是项目的或 vendor 的插件、能运行、没有硬
  `feature` 条目、不成环。否则每次构建、`build --plan`、`profile show` 和 `check --all` 都以
  `plugin.dependency_unmet`（退出码 4）失败，每条链一行。这种插件从不悄悄缺席，被别的插件写到时
  也按这些规则判。什么都不选的 profile 也读 vendor 源码；项目或锁定 vendor 提交里有插件带
  `requires` 时照样检查（用 `--vendor-dir` 时总是检查）。
- vendor 的插件只写本 vendor 和它所依赖的 vendor 的插件和特性（`features = false` 条目让没有特性的 vendor 的插件可以被点名；缺席的可选 vendor 是合法缺席，报 `N-OFF`）。有钩子或键的插件的硬条目只写本
  vendor 或它不带 `optional` 依赖的 vendor 的插件，这些插件再写的也一样。`lunar vendor check` 把
  违反这些的报成 `E-PLUGIN-DEP`，`lunar vendor lock` 以 `plugin.dependency_invalid`（退出码 4）拒绝
  锁定。vendor 插件的 `plugin` 条目只由这些 vendor 声明的那个名字的插件（或项目对它的覆盖）满足；
  项目的插件可以写任何插件。
- 条目不授予任何东西：钩子能看和能改的来自它的[作用范围](#作用范围)，lunar 不在插件之间传数据，
  也不给它们排顺序。vendor 插件的 profile 键只选本插件所在 vendor 或这个 vendor 不带 `optional` 依赖的
  vendor 的特性，别的仓库的 vendor 的特性只在插件的 `lunar.lock` 锁行记了它时才选
  （[作用范围](#作用范围)）。
- lunar 把判定后的条目作为上下文里的 `requires` 交给插件（没有条目时不出现）：每个条目带 `met`
  （`true`、`false`，或要由构建定而手上没有构建时为 `null`），不满足或未定时带 `why`，`plugin` 条目
  满足时带满足它的插件的 `from`（`project` 或 `vendor:<id>`）。钩子的上下文不按构建
  判定，所以不会透露钩子作用范围以外的构建内容。`build.json` 在 `plugins.<名>.requires` 下记录这次
  构建运行了钩子的每个插件的判定。
- `lunar plugin run` 遇到硬条目在这次构建里不满足的插件，在建运行目录之前以
  `plugin.dependency_unmet` 拒绝；插件命令同样拒绝，按没有构建判定。旧版 lunar 记录的构建（特性
  没有 `active`）不满足任何 `feature` 条目：重新构建。
- `plugin list` 和 `plugin show` 给出每个插件判定后的 `requires`、`available`，不可用（硬条目
  不满足，或没有按找到的样子锁定）时给 `unavailable`（原因）。它们以及 `vendor check`、`check --all`、
  `build --plan` 打 `N-OFF` 注记：不满足的可选条目关掉了什么、硬条目不满足的插件，以及没有构建时
  每个要由构建定的条目。

## 命令插件

锁定的 vendor 插件可以通过 `[entry]` 提供顶层命令。在 `plugin.toml` 中设置
`commands = ["<name>"]`，权限用默认的 `permission = "sandbox"`。名字必须匹配
`^[a-z][a-z0-9-]{0,31}$`，各出现一次，且和包括 `help` 在内的内置命令不同。不要用和内置命令相近的
名字。如果 lunar 为这个名字建议了内置命令，即使提供者已正确锁定，lunar 也会在查找提供者之前返回用法错误。
只有 vendor 的插件能声明命令。项目里同名的插件会隐藏锁定的提供者。命令查找要求锁定插件的声明和锁文件一致，且解压后的
插件树可读。同一个命令有两个可用提供者时报 `trust.conflict`。`lunar vendor add --global` 装的插件在项目之外也提供命令（[全局插件](#全局插件)）。`lunar plugin list` 和
`lunar plugin show` 的文本和 JSON 都显示 `commands` 和 `reads`。

全局选项放在命令名之前。命令名之后，lunar 接收 `--json`、`--out <dir>`、`--input <JSON>` 和下列来源选项（`--vendor`、`--vendor-dir`、`--lunar-dir`、`--plugins`、`--plugins-dir`）。带值的选项
也接受 `--option=value`。每个选项在命令名之后可出现一次，`--json` 也可以在命令名之前出现。
lunar 去掉单独的 `--`，原样传递它后面的所有参数。其余不识别的参数也按顺序传入，包括 `--help` 和 `-h`。
要读插件帮助，运行 `lunar <command> --help`。

`--input` 接收一个不超过 64 KiB 的 JSON 对象，例如 `--input='{"id":"core/info"}'`，作为
`command.input` 传给插件。其他值都报 `cli.argument_invalid`。插件没有在 `[mcp.<command>]` 里以可用的输入 schema
提供这条命令时，给了 `--input` 也报这个错。lunar 只检查它是对象，按输入 schema 检查由插件自己做。

`reads` 列出要只读挂载到 `/lunar/src` 的来源，各出现一次。覆盖的来源必须在 `reads` 中。

| 来源 | 锁定输入 | 工作树覆盖 |
| --- | --- | --- |
| `vendor` | 本地克隆中 lunar 仓库的锁定提交，或带 `--vendor <id>` 时那个有特性的仓库的锁定提交 | 所选仓库的 `--vendor-dir [<id>=]<dir>` |
| `lunar` | 本地 build 仓克隆中钉住的 lunar 提交 | `--lunar-dir <dir>` |
| `plugins` | 本地克隆中一个没有特性的 vendor 的锁定提交 | 选中的那个 vendor 可用 `--plugins-dir <dir>` |

`plugins` 来源恰好摆一个没有特性的 vendor。`--plugins <id>` 选它：必须是 `lunar.toml` 里不带 `ref` 的条目、且 `lunar.lock` 锁了它，否则报 `cli.argument_invalid`。不给 `--plugins` 时，锁里只有一个没有特性的 vendor 就用它。有多个（"several vendors without features: name one with --plugins"）或没有（"no vendor without features"，或 "lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`"）时，这个来源不可用，命令照跑，所以不读它的命令（`publish vendor`、`publish lunar`）不用非选一个不可。`--plugins-dir <dir>` 用工作树替换选中 vendor 的锁定提交：没有选中的 vendor 时报 `cli.argument_invalid`，那里根 `vendor.toml` 的 `id` 不是选中的 vendor 或有 `namespace` 也报。lunar 从不按树自己的 `id` 去选。插件的 `reads` 没有 `plugins` 却给了 `--plugins` 或 `--plugins-dir`，同样报 `cli.argument_invalid`。

每个提交都直接读取 Git 对象。在 Git 工作树中，lunar 复制跟踪的文件和没被忽略的未跟踪文件，跳过已删除的
跟踪文件。其他目录就遍历所有文件，跳过顶层 `.git`。列出的文件都必须可读，包含插件随后可能排除的文件。
符号链接、非普通文件、重复路径和非有效 UTF-8 路径都会使布局失败。工作树本身是、包含或位于 `LUNAR_HOME` 的受保护目录之内（见上面的挂载规则，例如 `LUNAR_HOME` 就是项目自己的 `.lunar`）时，复制任何内容之前就以 `plugin.sandbox_unsafe` 拒绝。声明的 `vendor` 来源是必需的。可选
来源不可用时，`dir` 为 null，`unavailable` 里有说明。`plugins` 来源挂载在 `/lunar/src/plugins`，上下文里的 `sources.plugins` 是至多一个元素的列表。

入口在和构建钩子相同的无网络沙箱里运行一次。插件和来源只读，`/lunar/run` 可写，随后删除私有临时目录。
超时默认 600 秒，可在 `plugin.toml` 覆盖。入口从标准输入或 `/lunar/run/context.json` 读取协议 v2 的
`CommandContext`。`stage` 是 `command`，`command` 包含 `name`、`args`、`json`，给了 `--input` 时还有对象 `input`。`out` 为 null，
或给出原始的 `--out` 路径和可写目录 `/lunar/run/out`。声明 `vendor` 时，`vendor_index` 带有 lunar 从
原始来源建立的索引，包括 vendor、特性、可见性、别名、依赖、模块组、子系统、豁免检查范围和来源问题。
`requires` 带插件 `requires` 判定后的条目（[Requires](#requires)），按没有构建判定。
读取端检查上下文和索引的格式版本。

在 `/lunar/run/result.json` 写入不超过 16 MiB 的协议 v2 `CommandResult`，并以状态 0 正常退出。
结果的 `exit` 决定 lunar 的退出状态。0 和 3 需要同时提供 JSON `document` 对象和 `text`。1 需要
`error`。4 接受报告或 `error`。lunar 打印 JSON 文档或转义后的文本。崩溃、超时、缺少结果或无效结果报
`plugin.command_failed`，附带能读到的标准输出和标准错误尾部。

`--out` 必须是空目录或不存在的路径。运行插件前，lunar 检查最近的已存在祖先目录以及目标本身（如果已存在）。
两者都必须是当前用户或 root 拥有的目录。如果所属组或其他用户可写，目录必须设置粘滞位。
lunar 把通过检查的输出复制到目标旁边的私有暂存目录，只保留普通文件
和目录，拒绝链接和特殊文件。上限为 200,000 个条目、64 层和 4 GiB 文件数据。根目录有 `vendor.toml`
时（有 `namespace`）建立 vendor 索引，没有 `namespace` 时检查这个没有特性的 vendor 和它列出的每个插件（`plugin.toml` 有效、`exec` 文件可执行、名字不重复）。lunar 一次改名安装整棵核验后的树，
可替换空目录。失败时目标保持原样。

命令插件可以把部分命令作为只读工具提供给 MCP 客户端，每个命令一张 `[mcp.<command>]` 表：

```toml
commands = ["report"]

[mcp.report]
description = "Lists the features of the vendor tree."
input = "schemas/report.json"
```

每个键都必须是 `commands` 里的名字。`description` 必填，不能为空白，最多 1024 个字符。`input` 可选：
相对插件目录、不含 `..` 的 JSON Schema 文件路径。lunar 读这个文件时不跟随链接。文件内容必须是不超过
64 KiB 的 JSON 对象，且 `type` 是 `"object"`。没有 `input` 时工具接收空对象
（`{"type":"object","properties":{},"additionalProperties":false}`）。

`lunar plugin list --json` 和 `lunar plugin show --json` 给每个插件一个 `mcp` 列表，没有工具时为空，
每个工具带 `command`、`description`、`input_schema`（实际生效的 schema）和 `problem`。schema 文件读不了或
不能用时，这个工具的 `input_schema` 为 null 并带 `problem`，其他工具不受影响。`lunar plugin show` 的文本
每个工具一行 `mcp: <command> - <description>`。[`lunar mcp`](../spec/mcp.md) 把锁定的 sandbox 命令插件的每个工具作为
`plugin_<command>` 提供，并带 `--json` 和 `--input` 运行它。

`lunar publish` 由维护者自用的命令插件提供，这个插件不公开。

## 全局插件

`lunar vendor add --global <id>` 把官方索引里一个 vendor 的命令插件给用户装上（[全局安装](../cli.md#全局安装)）。
它们在每个项目里、也在项目之外都能用，不属于任何项目：不在项目的 `lunar.toml`、`lunar.lock` 或 `trust.toml` 里。

### 哪些插件能做全局插件

能全局安装的 vendor，是官方索引里没有特性、且（在索引行或 `vendor.toml` 里）没有对别的 vendor 的硬
`requires` 的 vendor。lunar 拒绝其他的 vendor，并提示 `install it into a project: lunar vendor add <id>`。
只有项目会加载别的 vendor，而构建结果不能随一台机器上装了什么而变。

这样的 vendor 的插件里，只有纯命令插件会运行：它有 `commands`、权限为 `sandbox`、入口在自己的仓里
（`exec` 或 `cargo`；`bin` 入口是在 lunar 旁边或 `PATH` 里找的程序，不算），没有构建钩子、
`[gates]`、`[inspect]` 表、profile 键、`table` 和数据目录。全局插件不参与任何构建，`lunar plugin run`
会拒绝它。没有 `network` 或 `host` 的全局插件，也没有 `--no-sandbox`；和所有命令插件一样需要能用的
`bwrap`。vendor 的其他插件列为不可用并写明原因，见 `vendor add --global` 和 `plugin list`。

### global.toml

`global.toml` 是 lunar 记录的用户批准了什么。它由 lunar 写，谁也不手改。

```toml
# Written by `lunar vendor add --global`; do not edit.
schema = 1
vendor = [
  {
    id = "acme-tools",
    url = "https://github.com/acme/lunar-tools",
    tag = "v1.2.0",
    commit = "0123456789abcdef0123456789abcdef01234567",
  },
]
plugin = [
  {
    name = "kfmt",
    from = "global:acme-tools",
    path = "plugins/kfmt",
    commit = "0123456789abcdef0123456789abcdef01234567",
    permission = "sandbox",
    commands = [
      "kfmt",
    ],
    reads = [
      "vendor",
    ],
  },
]
```

`vendor` 行是装上的发布。`plugin` 行只给命令插件，记的是用户在终端里看到并确认的内容：名字、`from`
（`global:<id>`）、目录、它的 vendor 的提交、权限（恒为 `sandbox`）、命令和 `reads`。

- 安装 vendor 和删除 vendor 时，lunar 总是在终端里问。更新时，只有插件增加或消失，或插件的名字、
  `from`、路径、权限、命令、`reads` 有变化才再问，并先列出差异。只有 tag 和提交变了，就不问直接写。
  没有终端或带 `--json` 时，需要问的命令以 `trust.unconfirmed` 停下，什么都不写。没有别的东西
  能确认全局插件：项目里的文件和选项都不行。
- 插件只在它在记录的提交上的 `plugin.toml` 给出的行与 `global.toml` 里的行逐字段相等、且 vendor 的
  bare 仓里的 tag 仍指向那个提交时才运行。否则插件不可用并写明原因：行不同、插件从未批准、vendor
  现在要求别的 vendor，是 `trust.unconfirmed`，提示 `lunar vendor update --global <id>`，它会显示变化
  并询问；bare 仓不见了或插件解不出来，是 `config.invalid`。tag 被挪走也是 `trust.unconfirmed`，提示
  同一条命令。这次更新选中的是记录的发布时（没有更新的发布能装，或 `--tag` 点的就是它），它以
  `vendor.index_mismatch` 停下，tag 原样保留。先看清这个 tag 是什么
  （`git -C <仓库> show -s refs/tags/<tag>`）；不是你要留的，就用 `git -C <仓库> tag -d <tag>` 删掉，
  再运行一次更新，它会导入索引核对过的发布。更新换到更新的发布时，它导入那个发布，旧发布被挪走的
  tag 原样留着。
- lunar 完全读不了的 `global.toml`，对全局插件是 `config.invalid`。在项目里它只是一条警告，项目自己的
  命令照常运行。

### 文件放在哪

| 什么 | 在哪 |
| --- | --- |
| `global.toml` | `$XDG_DATA_HOME/lunar/global.toml`（`XDG_DATA_HOME` 不是绝对路径时为 `$HOME/.local/share/lunar/`），与 `lunar tool install` 的记录放在一起 |
| 写入锁 | 旁边的 `global.toml.lock`：写者独占，读者共享 |
| vendor 仓库 | 旁边的 `vendors/<hash>.git`：每个 vendor 一个 bare 仓，有导入的对象和 tag。插件从提交读取，不检出。`vendor remove --global` 留着它并打印路径 |
| 全局 Rust 插件的 Cargo home 和编出的二进制 | `$XDG_CACHE_HOME/lunar/plugin-cache/global`（`$HOME/.cache/lunar/...`），在项目里和项目外是同一个，所以项目外的 `lunar plugin fetch --global` 取的依赖，项目里离线编译时找得到 |
| 为一条命令解出的全局插件 | 全局插件缓存里的 `tmp/<pid>-<时间>`，权限 0700，每次新建（已占用的名字从不沿用），命令结束删掉；从不放在 LUNAR_HOME 下，在项目里那是项目自己的 |
| 项目之外的 LUNAR_HOME | `--home`，否则 `$LUNAR_HOME`，再否则 `$XDG_CACHE_HOME/lunar/home` |

lunar 只在这些目录满足下列条件时才用：目录属于它的用户，别人不能写它和里面的文件；不在 lunar 运行
所在的项目里。lunar 打开每个目录时，最后一级不跟随符号链接。它放在 `$XDG_DATA_HOME` 和
`$XDG_CACHE_HOME` 之下的目录（`--home` 或 `$LUNAR_HOME` 指定的 LUNAR_HOME 除外）每一级都这样打开和
创建，所以那里任何一级是链接，lunar 都会拒绝。更上面的链接（比如 `$XDG_CACHE_HOME`
本身）lunar 会跟随，但上面的每一级目录，按写出的路径和按链接实际指向的路径都算，都必须属于 root 或 lunar
的用户，而且其他人不能写，除非它有粘滞位；所属组可以写。所以只有 `$XDG_CACHE_HOME/lunar` 之上没有
别的用户能写的目录时，别人才改不了 lunar 从缓存里解压、算键、编译和运行的东西：能写这种目录的同组用户
可以在 lunar 检查之后、使用之前，改名换掉路径中的一段。目录里的文件都不跟随链接地打开，缓存里编出的
二进制和取依赖戳从缓存起逐级打开。否则是 `config.invalid`，并说明该改什么（`XDG_DATA_HOME`、
`XDG_CACHE_HOME` 或 `LUNAR_HOME`）。项目写不了这里：只有 `--global` 命令会写，在项目里跑的命令只读
`global.toml`。

### 遮挡

项目永远优先。在项目里，一个命令名先交给项目的插件，再交给项目的 vendor 的插件，最后才交给
全局插件。

- ID 或 URL 和 `lunar.toml` 里某个 vendor 相同的全局 vendor，在这个项目里整个不用，并给一条 note。
- 名字和项目所用插件（项目自己的或 vendor 的）相同的全局插件不用。`plugin list` 显示为
  `shadowed by <来源>`。
- 项目插件提供的命令名运行项目插件，并有一条 note 指出也提供它的全局插件。

内置命令名照旧不能占。项目之外只有全局插件提供命令。

### 来源、Rust 插件和 `requires`

- 在项目里，全局命令插件拿到 `reads` 列出的来源，和别的命令插件一样（[命令插件](#命令插件)）。项目之外
  所有来源都是空的，`reads` 非空的插件在那里不可用：它需要项目（运行它的命令时是 `project.not_found`）。
- 全局 Rust 插件由 `lunar plugin fetch --global` 取依赖，一律在带网络的沙箱里，再在沙箱里离线编译。
  「同一 vendor 有 host 的 Rust 插件就在宿主上取」那条规则不适用。
- 全局插件的 `requires` 不跟构建、只在全局插件之间判定：`plugin` 条目只由能运行的全局插件满足，
  满足不了的硬条目让命令以 `plugin.dependency_unmet` 停下。在项目里，一个插件的 `feature` 条目，连同
  经它的 `plugin` 条目走到的每个插件的 `feature` 条目，只有这个插件自己批准的 `reads` 含 `vendor` 时
  才对照项目的 vendor 源码判：源码不可能有的特性不满足，其余的到构建时才决定。否则这些条目一律到构建时
  才决定（`met` 为 `null`），插件因此得不到项目有哪些特性的信息，经它点名的插件也得不到。所以不读
  vendor 源码的插件，它点名的插件在特性上一律算满足。项目之外没有特性，硬的 `feature` 条目不满足。
