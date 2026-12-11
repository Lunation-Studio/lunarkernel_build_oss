# 命令参考

英文原文：[cli.md](../en/cli.md)，两者不一致时以英文版为准。

`lunar` 的全部命令和选项。检查类命令的 JSON 契约见 [spec/commands.md](spec/commands.md)，
错误码见 [spec/errors.md](spec/errors.md)。

全部命令支持 `--json`（输出单个 JSON 文档）、`--home <dir>`、`--project <dir>`、`--runner container|host`（默认取 `lunar.toml` 的 `[general] runner`）、`--toolchain lock|system`（编译器从哪来：默认 `lock` 挂 `lunar.lock` 钉住的预编译包，`system` 用 PATH 里主版本和钉住的一致的 clang、rustc、bindgen。后者给 AOSP 没有对应版本预编译包的 arm64 宿主用，只能配 host 执行器，`external = true` 的 channel、release 或 beta 的 `--version` 构建拒绝，见 [系统工具链（`--toolchain system`）](reference/build.md#系统工具链--toolchain-system)）、`--allow-tool-mismatch`（`lunar.lock [lunar]` 钉的是别的 lunar 时降为警告继续，也就是 `lock.tool_mismatch`。`external = true` 的 channel 构建仍拒绝）、`--locked`（要写 `lunar.lock` 时以 `lock.locked` 失败而不写，同 cargo 的 `--locked`。不会改动 lock 的命令照常运行）、`--warn <code|lints>` 和 `--allow <code|lints|notes>`（可重复；把 lint 降为警告，或隐藏 lint 或提示。`lints` 指所有 lint，`notes` 指所有提示。对 `error` 类的码，或对警告用 `--allow`，会以 `cli.usage` 拒绝）。环境变量 `LUNAR_WARN` 和 `LUNAR_ALLOW`（逗号分隔，取值相同）作用相同但优先级更低，`lunar.toml` 的 `[lints]` 表为所有构建这个项目的人设定级别（[project.md](reference/project.md#lints)）。带 `--strict`，或环境变量 `CI` 设成了空、`0`、`false` 以外的值时，不管这些怎么写，每个 lint 都是错误。各码的类别见 [spec/errors.md](spec/errors.md#类别和级别)。`lunar tool install` 在本项目里装过钉住的 lunar 时，核对工具钉的命令改为运行那个 lunar，不再警告或停下。`--allow-tool-mismatch` 关掉这一交接（[交给钉住的 lunar](reference/project.md#原则)）。

`--color auto|always|never` 决定文本输出什么时候着色。默认 `auto` 只在输出流是终端时着色，设了非空的 `NO_COLOR` 时一律不着色；`--json` 的输出没有颜色。颜色只加在 lunar 自己的词上（发现的级别、错误的各个标签，配色同 rustc），有没有颜色文本都一样。

进度写到 stderr。在终端上（且没有 `CI`、没有 `--json`），耗时的步骤显示转圈和用时，下面是 make 或 clang 的最后五行；编译步骤显示 `[4/7] Compiling <profile> Image  412/1830 objects  1m02s`（Kbuild 已编译的对象数，对着这个 profile 上次构建的数目）。步骤结束后收成一行，末尾是 `✓` 或 `✗` 和用时（locale 不是 UTF-8 时用 `ok`、`FAIL`）。`lunar build` 列出各阶段（Planning、Fetching、Staging、Compiling、Checking、Packaging、Booting），用 `○` `✱` `✓` `✗` 标状态，最后是一行 `Finished`、产物、按码分的警告数和 ccache 命中率。不在终端上（管道、文件、`CI`）时，每个阶段和步骤开始一行、结束一行带用时，没有转义序列也没有 `\r`。make 失败时仍显示第一个错误和日志末尾。状态行像 cargo 一样把固定的动词（Fetching、Checking、Planning、Staging、Compiling、Packaging、Booting、Skipped、Finished）右对齐在 12 列里。正在跑的步骤的转圈行和计数行超过 60 列时从中间截断（留下来的行保留完整名字），实时区的每一行截到屏幕宽度，宽度取 `COLUMNS`，没有时是 80。`-q`/`--quiet` 只打印错误和结果行；`-v`/`--verbose` 还打印 lunar 运行的每条命令（`$ make ...`）和步骤的细节（URL、缓存键）；`-vv` 打印 make 和其他构建命令的全部输出。

每个加载项目的命令还会核 `trust.toml` 是否列出了 `lunar.toml`、`lunar.lock` 和项目自己的文件写到的每个仓库，在本角色里的 lunar 默认地址除外（`trust.unconfirmed`）。写 `lunar.lock` 的命令加入或改动来源前在终端里先问，没有终端（或给了 `--json`）时拒绝 `trust.toml` 没列的来源（[spec/trust.md](spec/trust.md)）。

| 命令 | 作用 |
| --- | --- |
| `lunar doctor` | 检查 git、podman / docker、qemu、bubblewrap（`bwrap`：找得到，并且建得了插件沙箱的命名空间）、磁盘空间、`LUNAR_HOME` 是否可写，以及 `lunar check --all` 要用的开发工具；每个问题附修法提示（不联网） |
| `lunar init [DIR] [--source <id>]...` | 用编进 lunar 的模板（build 仓的 `templates/project/`）把新项目的文件写进 DIR（默认 `--project`，否则当前目录；不存在就创建）：`lunar.toml`、`trust.toml`、`toolchains.toml`，以及每个 `--source` 的 `sources/<id>.toml`，不给就为每个还没有的源模板写一份。已存在的文件列为 kept，绝不替换，所以在项目里 `lunar init --source <id>` 就是加一个源。不联网、不写 lock、不需要项目（[新建项目](reference/project.md#新建项目)、docs/zh-CN/spec/commands.md） |
| `lunar sources list` | 列出全部源 |
| `lunar sources show <id>` | 解析后的完整配置；manifest 源列出要拉的项目、路径和版本 |
| `lunar sources check <id>\|--all [--tag <tag>]` | 联网读上游树的常量、gki_defconfig、Makefile 和 kernel manifest，与配置对比 |
| `lunar sources sync <id>\|--all` | 打印 kernel manifest 的默认 revision 和建议的 `prebuilts_ref`（不改文件） |
| `lunar sources tags <id>` | 列出发布 tag，按 `YYYY-MM_rN` 从旧到新排序 |
| `lunar sources diff [<id>...] [--apply [--key <key>]...]` | 把项目的 `sources/<id>.toml`（默认全部，加 `toolchains.toml`）和这个 lunar 的模板逐键对比：`~` 值不同，或项目缺数组项；`+` 只有模板有的键；`·` 项目自己的键、多出的数组项，以及模板是别的类型而项目是表的键（保留）。lunar 没有模板的项目源跳过。`--apply` 把模板的值写进文件（给了 `--key` 就只写这些键），保留项目自己的键、数组项、注释和排版，并打印改了的每个键。它不加载项目、直接读文件，所以这个 lunar 拒绝这些文件时也能用，会核工具钉。`lunar lock --tool` 之后跑它，看新 lunar 的模板改了什么（docs/zh-CN/spec/commands.md） |
| `lunar toolchain fetch <id>\|--all [--method auto\|archive\|sparse] [--update]` | 下载工具链组件到 `LUNAR_HOME/cache/toolchains/`，写 `lunar.lock`（archive 流式解压，失败自动改用 sparse checkout） |
| `lunar toolchain list` | 列出已下载的工具链 |
| `lunar fetch <id> [--tag <tag>] [--worktree <build-id>]` | 把 git 源的 tag 浅拉进 bare 仓库，写 `lunar.lock`；`--worktree` 创建工作树，`--remove-worktree` 删除 |
| `lunar dev start <profile> [<feature>...] [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | 拉取 profile 的内核 tag，以 vendor 工作树为输入创建独立 Git 树。指定特性可逐补丁编辑，间隔的补丁合入基础提交。`--vendor <id>` 让会话针对另一个有特性的仓库：取 profile 里这个仓库的特性，只能点名它的特性。其他仓库特性的补丁从各自锁定的提交读取，合入基础提交，从不导出；`dev export` 只把特性补丁写进所选仓库的树，profile 自己的补丁照 lunar 仓库的会话写进项目。 |
| `lunar dev new <feature> [-m <message>] [-a] [--profile <profile>]` | 给选中的特性提交新补丁并写入 `Lunar-Feature` trailer。省略 `-m` 时 Git 打开编辑器。 |
| `lunar dev status [<profile>]` | 列出开发树中的补丁变更、未跟踪文件和校验问题。 |
| `lunar dev export [<profile>] [--renumber] [--dry-run]` | 校验补丁队列并写入 profile 分支的补丁变更，不改清单。`--renumber` 按提交顺序给选中特性的补丁编号。`--dry-run` 预览经校验的导出。 |
| `lunar dev remove [<profile>] [--force]` | 在没有未导出工作的情况下删除开发树。`--force` 丢弃这些工作。 |
| `lunar container build` | 用编进 lunar 的 Containerfile（build 仓 `assets/Containerfile`）构建镜像 `localhost/<image>:<Containerfile 哈希前 12 位>`（podman 状态全部放在 `LUNAR_HOME/podman/`；只有这一步联网） |
| `lunar container status` | 引擎、版本、存储驱动、镜像是否已构建及大小 |
| `lunar runner check [--source <id>]` | 在 `--runner container\|host` 选定的执行器里跑冒烟测试：uid/gid、挂载的 clang、make 等工具、读写权限、断网，以及 chroot 可能缺的：`/proc`、`/dev`、打开文件数上限、`/tmp` 可写、cgroup `memory.peak`、`LUNAR_HOME` 剩余空间。带 `--toolchain system` 时先逐个检查系统工具链的程序和版本是否对得上钉住的，并挂上找到的部分（[`lunar runner check`](reference/build.md#lunar-runner-check)、§6.4）。不是 ok 的行带提示 |
| `lunar baseline <源> [--tag <tag>] [--force] [--jobs <N\|auto\|half\|all>] [--keep-work]` | 原版内核构建（纯 `gki_defconfig`，不改树、不改版本串），存进 `LUNAR_HOME/cache/baselines/<tag>/<工具链哈希前 12 位>/`（`vmlinux.symvers`、`.config`、`build.json`、`kmi.json`）；已存在就跳过。结束时对照官方 CRC（`abi_gki_aarch64.stg`） |
| `lunar external lock [<id>…]` | 解析 `lunar.toml` 中选定的 `external` 条目的 `ref`，把提交写进 `lunar.lock`。带注释的 tag 锁定它指向的提交。URL 和 ref 相同的条目锁到同一个提交。不带 ID 时，删除项目未声明的条目，并在 JSON 的 `removed` 中列出。 |
| `lunar external show` | 列出每个 external、锁定的提交和是否已拉取。 |
| `lunar external fetch [<id>…]` | 把锁定的提交浅拉到 `LUNAR_HOME/cache/external/<id>/`。有 `path` 时只取这个目录。URL 相同的条目共用 `cache/external/@<url>/`。提交不符时报错，锁不变。这三个命令供厂商模块组使用。见[厂商模块组](reference/build.md#厂商模块组module_groups)。 |
| `lunar ak3 fetch [--update]` | 解析 `lunar.toml` `[ak3]` 的 `ref`，浅拉进 `LUNAR_HOME/cache/ak3/<commit 前 12 位>/`（不留 `.git`），写 `lunar.lock` 的 `[ak3]`（commit 和内容哈希）；已有就校验内容哈希后复用，`--update` 重新解析 `ref` |
| `lunar package <build-id> [--force]` | 对 `dist/<id>/` 打 AK3 包：生成 `anykernel.sh`，上游文件（不含 `.git*`、`.github/`、`README.md`、placeholder）加 `Image`，确定性 zip（排序、固定时间戳 / 权限 / 压缩级别），zip 注释写构建信息；同名包内容不同时需要 `--force`。包名 `<package_prefix>-<版本>-<源 id>[-<后缀>...].zip`；`lunar build` 在 KMI 检查通过后对有 `[package.ak3]` 的 profile 自动调用 |
| `lunar vendor lock` | 把 vendor 提交、各分支的模块组和声明的插件写进 `lunar.lock`。删除项目未声明的 vendor。分支和 tag 的选择、插件覆盖和锁定错误见 [vendor 锁定规则](spec/vendor.md#lunarlock-里的-vendor-列表)。远程 `main` 的检查见[来源信任](spec/trust.md#插件来源)。 |
| `lunar vendor show [--global]` | 每个 vendor：本地 `vendor.toml` 摘要、锁定的 commit、本地 HEAD / `main`、工作树状态。写了 `tag` 的条目显示本地 tag 的提交而不是 `main`，拿它和锁比。克隆里没有这个 tag 时，状态里写明取这个发布的办法（缓存里有索引收了它就是 `lunar vendor update <id> --tag <tag>`，索引撤回它时加 `--allow-yanked` 并说明原因，要更新的 lunar 时只说它要哪个 lunar；否则只取这一个 tag 就够了：锁行已经写着这个发布，`lunar vendor lock` 还会顺带挪动每个不写 `tag` 的 vendor）。缓存里的索引有更新的发布时给一条 `note`。URL 在 `trust.toml` 里没有 `features = true` 的有特性仓库不显示 `vendor.toml` 摘要：状态里写明这一点，并给出 `lunar trust add '<url>' --features`。加 `--global` 时改为列出全局 vendor（[全局安装](#全局安装)）。 |
| `lunar schema vendor\|plugin\|plugin-context\|plugin-result\|index\|index-entry` | 打印 `vendor.toml`、插件的 `plugin.toml`、lunar 交给插件的 `context.json`、插件写的 `result.json`、索引仓库的 `index.toml`（`index`）或它的 `vendors/<id>.toml`（`index-entry`）的 JSON Schema。提交的副本是 `docs/en/spec/<name>.schema.json`（[构建链插件](reference/plugins.md)、[索引仓库](spec/index.md)） |
| `lunar index check [--base <rev>] [<id>…]` | 检查当前目录的索引仓库：不联网检查每个文件的格式和策略；带 `--base` 时还检查基线合并过的内容；并从远端读基线没有的发布（不带 `--base` 时是点名条目的每个发布）。[详见下文](#lunar-index)。 |
| `lunar index bless [<id>…]` | 为 `vendors/<id>.toml` 里还没有行的每个发布，在 `derived/<id>.toml` 加一行，从它的远端读。[详见下文](#lunar-index)。 |
| `lunar index update` | 把项目读的每个索引的 main 分支取回 lunar 用户的索引缓存：官方索引 `lunar`，再是 `lunar.toml` 的 `index` 条目；项目外只有官方索引。[详见下文](#读取索引)。 |
| `lunar index list` | 列出项目读的索引，带缓存里的提交和取回时间；不取回任何东西。[详见下文](#读取索引)。 |
| `lunar vendor search [<word>…] [--offline]` | 在索引里搜 vendor；每个词都必须是 vendor 的 ID、名称、描述，或某个插件的名称或命令的一部分。项目外也能用。[详见下文](#读取索引)。 |
| `lunar vendor info <[index/]id> [--offline]` | 显示索引里的一个 vendor：URL、owner、发布，以及最新可用发布的要求和提供的内容。项目外也能用。[详见下文](#读取索引)。 |
| `lunar vendor add <[index/]id>[@<tag>]… [--local <dir>] [--allow-yanked] [--global]` | 从索引添加 vendor：选定每个发布，补上它们硬 `requires` 需要的无特性 vendor，取回每个发布并按索引核对，只锁新 vendor 并经过信任检查，写 `lunar.toml`，检出新克隆。[详见下文](#添加-vendor)。加 `--global` 时改为给 lunar 的用户安装官方索引里 vendor 的命令插件，与 `--local` 冲突（[全局安装](#全局安装)）。 |
| `lunar vendor update [<id>…] [--tag <tag>] [--allow-yanked] [--global]` | 把写了 `tag` 且有索引收的条目换到别的发布：打印插件差异，补上新发布硬 `requires` 需要的 vendor，取回并核对每个发布，只锁改动的 vendor 并经过信任检查，写 `lunar.toml`；已有克隆不检出。[详见下文](#更新和删除-vendor)。加 `--global` 时改为更新全局 vendor（[全局安装](#全局安装)）。 |
| `lunar vendor remove <id> [--global]` | 从 `lunar.toml` 删掉一个 vendor、从 `lunar.lock` 删掉它的行，别的已列 vendor 硬依赖它时拒绝；它的克隆和 `trust.toml` 不动。[详见下文](#更新和删除-vendor)。加 `--global` 时改为删除一个全局 vendor（[全局安装](#全局安装)）。 |
| `lunar plugin search [<word>…] [--offline]` | 在索引里搜 vendor 的插件。项目外也能用。[详见下文](#读取索引)。 |
| `lunar vendor list [--tree] [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | 列出本地克隆工作树（或 `--vendor-dir`）里的全部特性：ID、`modes`、`branches`、别名。`--vendor <id>` 改读 `lunar.toml` 里另一个有特性的仓库（不带 `ref` 的条目），而不是 lunar 的：读它的本地克隆，或 `--vendor-dir`（`<目录>` 或 `<id>=<目录>`）；只给 `--vendor-dir <id>=<目录>` 时也选中 `<id>`（[vendor.md](spec/vendor.md#多个有特性的仓库)）。`--tree` 按目录分组，目录行显示 `subsystem.toml` 的 `title`（文件和 `title` 都可以不写，不写 `title` 时标题就是目录名） |
| `lunar vendor check [ID…] [--source <源>] [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | 检查 lunar 的仓库或 `--vendor` 选中的仓库在本地克隆工作树（或 `--vendor-dir`）里的特性定义。有别的有特性仓库时，总是把它的树和它们的锁定提交合起来查，那里读不了的仓库在 `lunar.lock` 上记一条 `N-UNCHECKED` 提示，检查略过需要它的部分，照常往下。在锁定提交上读不出种类的条目，有别的有特性仓库时也记这样一条提示，已知的只有 lunar 的仓库时什么都不记。不给 ID 查全仓（ID 也可以写别名，只认选中仓库的特性，另一个仓库的特性被拒，提示查它的 `--vendor`。全仓时也查根目录的 `vendor.toml`，问题记 `E-VENDOR`）。每个问题一行 `<代号> <级别> <文件>[:<行>] <说明>`，有行号的问题下面像 rustc 那样引出文件的那一行（`  12 | 原文`，知道列时再加一行 `^` 指到列），引文缩进，每个问题行仍以代号开头。代号、级别和说明（数字除外）都相同的问题达到四条时，文本只打第一条，下面一行 `  + <n> more with the same code and message (-v lists them)`，带 `-v` 全部打出。代号见[特性格式](reference/features.md)。`--source` 时用这个源在 `lunar.lock` 锁定的 commit 核对内核符号（直接读 `lunar fetch` 留在 `LUNAR_HOME/cache/git/` 的 git 对象，不检出、不联网），没有就记 `N-UNCHECKED`。有错误退出码 4，只有警告和提示时 0。`--json` 输出 `{ "schema_version": 1, "features": [{ "id", "problems": [{ "code", "level", "file", "line"?, "message" }] }] }`，不属于任何特性的问题放在 `"id": ""` 下。还检查 requires 成环、手写的 requires/optional/corequires 特性依赖（W-DEP）、特性间依赖写法（W-DEP-DUP、E-SRC-CFGREF、E-OEM-LEAK、W-HDR-XFEAT、W-RUST-XFEAT），并统计 C/Rust 受限钩子注册。 |
| `lunar vendor bless [ID…] [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--renew ID…]` | 在本地克隆工作树（或 `--vendor-dir`）里重写由源码决定的金样，供在 diff 里审：所属 vendor `allow/` 里的 `unsafe` 预算条目、每个特性的 `abi/crc-pins.txt` 和 `abi/surface.txt`。不给 ID 也不给 `--renew` 时是全部特性。点名另一个仓库的特性会被拒，提示 bless 它的 `--vendor`。`--renew` 把所列特性 CRC 钉的复核日期改成今天，并 bless 它们。扫描不完整、有条目要人写理由、金样按检查的读法解析不了或要写的文件在符号链接下面时什么都不写。只写有变化的文件，目标必须是 git 工作树的顶层。见[检查类命令](spec/commands.md#lunar-vendor-bless)。 |
| `lunar vendor render <ID\|别名> [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--mode builtin\|module] [--with <ID>]...` | 打印特性生成的文件（内建：`Kconfig`、`Kbuild`；模块形态：带 `<version macros>` 占位的 `Kbuild`；特性跑 bindgen（有 Rust 源码和 `ffi/bindings.h`）时加 bindgen 头文件所在 FFI 边界里引入 bindgen 产物的 `ffi_bindings.rs`；`[general] generate_modinfo` 时加追加到源文件末尾的 modinfo 段），每个文件前一行 `==> <路径> <==`，追加段是 `==> <路径> (appended) <==`。`build.toml [flags]` 的 `generated`（构建工具写进暂存目录的源文件）和 `kbuild_extra`（原样追加在最后、不能加对象的 Kbuild 行）见 [特性的生成（`build/manifest/render.rs`）](reference/features.md#特性的生成buildmanifestrenderrs)。`--with <ID>`（可重复）让宿主带上向它 contribute 的特性的贡献行，内建形态还打印这个特性在 `lunar/<宿主>/contrib/<ID>/Kconfig` 的 Kconfig。单独 render 贡献方只打印这个 Kconfig，模块形态报错。出错退出码 1，`--with` 的特性不向这个宿主 contribute 也是。`--vendor` 或 `--vendor-dir <id>=<目录>` 点名仓库时选仓库出的错，以及有别的有特性仓库时和它们一起读时出的错，保留自己的代号、提示和下一步命令，配置错误退出码 4。Builtin Kconfig automatically merges and deduplicates requires target enable dependencies and optional `TARGET || !TARGET` guards. |
| `lunar device list [--json]` | 列出全部机型：SoC、OEM、每个分支的状态和源。`--json` 是全局参数，输出带 `schema_version = 1` |
| `lunar device show <机型> <分支> [--resolved] [--json]` | 显示 SoC、OEM、机型三层的原样内容（`boards/`，[板级分层](reference/boards.md)），后面是每个 stock 文件的系统大版本层和 stock 层；`--resolved` 每个 stock 文件各显示一份合并结果（特性按构建顺序并带 `config`、`params` 值，`defconfig`、`vendor_slots`、各层的 `cmdline`、`module_load`、`relations`），每项带来源层，JSON 里第一份在顶层并带 `stock`（顶层的 `module_sets` 仍是全部 stock 的模块集），其余在 `other_stocks`。只有部分合并有的警告带上 stock；某次合并出错时其余照常显示，命令失败退出。这个命令不读 vendor 仓，合并时名字按原样比较（别名不展开），按 ID 合并的结果看 `lunar profile show --resolved` 或 `lunar device gaps`。`--json` 是全局参数，输出带 `schema_version = 1` |
| `lunar device gaps <机型> <分支> [--apply-check] [--strict] [--kernel-dir <dir>] [--vendor-dir [<id>=]<dir>] [--profile <名>] [--json]` | 缺口报告：特性和分支、补丁（`--apply-check` 时 `git apply --check`）、内核符号、vendor hook 声明、模块集、`[stock] replaces`、rvh 回调数上限、保留字段冲突等 G-* 项，每项 `ok` / `gap` / `unchecked`，代号见 [板级分层](reference/boards.md)。本地源树用 `--kernel-dir` 或 `LUNAR_HOME/cache/git/` 里锁定的 commit，模块集读 `LUNAR_HOME/modules/`，缺了就记 `unchecked`。`profiles/` 里写了 `device = "<机型>"`、`source` 等于这个分支的源的 profile 只有一个时，自动作为 profile 层合并进来（它的 `features`、`exclude`、`config` 和插件的键都算，构建钩子像构建时一样读这些键），它的 `stock` 选中的系统大版本层和 stock 层也一起合并。`--profile <名>` 指定一个，它没写这个机型或源对不上就报错。没有（或有几个）时板级各层按机型的每个 stock 文件各合并一次，各配自己的模块集（几次相同的项只报一次，只有部分合并有的项在 reason 末尾带 `(stock <id>)`），`G-PROFILE` 项（状态 `ok`，说明以 `note:` 开头）写明原因。有缺口退出码 4（`--strict` 时 `unchecked` 也算），工具出错 1，否则 0。`--json`（全局参数）输出 `{ "schema_version": 1, "device", "branch", "source", "items": [{ "code", "subject", "status", "reason", "layer"? }] }` |
| `lunar config show [--resolved] [--json]` | 打印 `lunar.toml` 原文。`--resolved` 列出命令实际用的每个值（点分键）和来源：`default`（`lunar.toml` 没写的键用 lunar 的默认值，[lunar.toml](reference/project.md#lunartoml)）、`lunar.toml`、`environment`（`LUNAR_HOME`）、`command line`（`--home`、`--runner`）。表数组（`vendor`、`external`、`devices`）算一个值，文本输出只给条数。`--json` 输出带 `schema_version = 1` |
| `lunar lock --tool [--json]` | 把正在跑的 lunar 钉进 `lunar.lock [lunar]`：Cargo `version`、编它的 build 仓 `commit`（也就钉住了编进去的默认值和模板）和 `url`（build 仓：`lunar.toml` 的 `[tool] url`，否则 lunar 自己的仓）。拒绝钉住不是在 git 检出里编的、或工具文件有改动的 lunar（`lock.tool_unpinnable`）。之后凡加载项目的命令都拿正在跑的 lunar 和钉的比（`lock.tool_mismatch`）。别的命令都不写 `[lunar]`。`--json` 输出 `version`、`commit`、`previous`、`changed`。 |
| `lunar tool install [--commit <sha>]` | 从 build 仓编出 `lunar.lock [lunar]` 钉的 lunar（或完整 40 位的 `--commit`），放进项目的 `.lunar/tool/<commit>/bin/lunar`，并记入 `$XDG_DATA_HOME/lunar/installed.toml`。lunar 自己以外的 build 仓要在 `trust.toml` 里是 `plugins = "host"`。每次都从头编，要几分钟。进度写到 stderr；`--json` 输出 `url`、`commit`、`binary`、`sha256`、`pinned`、`record`。读的文件有错时在拉取之前报（`config.invalid`、`trust.invalid`、`trust.unconfirmed`，退出码 4）。拉取、核对、编译或记录失败是 `tool.install_failed`（退出码 1）。不核对工具钉（[spec/commands.md](spec/commands.md)、[spec/trust.md](spec/trust.md)）。 |
| `lunar tool list [--json]` | 列出本项目装过的 lunar：每个提交给出二进制、它那条记录的 build 仓、`lunar.lock` 是否钉它、记录里有没有、二进制的检查是否通过，不通过时给出原因。文本输出是表 `COMMIT PINNED RECORDED VERIFIED PROBLEM`。不核对工具钉。 |
| `lunar fmt [--check] [PATH...]` | 按 build 仓 `scripts/fmt.sh` 的做法格式化 TOML 文件：lunar 风格修正、`tombi format --offline`、再一次 lunar 风格修正。`tombi.toml` 和 `.lunar-style.toml` 的排除照常生效。不给 PATH 时取项目的 TOML 文件（已跟踪和未跟踪、未被忽略的），项目根要有 `tombi.toml`。给了 PATH 就取这些文件和目录，不需要项目。`--check` 不写文件，对每个会改的文件打印 `Would reformat: <path>`。有文件要改时退出码 3，没有 `tombi.toml` 或不在项目里为 4，缺 `tombi`（或不给 PATH 时缺 git）为 127。它从不加载 `lunar.lock`，也不核对工具钉（[spec/commands.md](spec/commands.md)）。 |
| `lunar trust list [--json]` | 列出每个要信任的来源：`lunar.toml` 和 `lunar.lock` 的 `vendor`、`external`、`devices` 条目，项目自己的 `sources/*.toml` 和 `toolchains.toml` 里的 URL，lock 里的工具链仓库，lunar 自己以外的 build 仓（`[tool] url`、`[lunar] url`），不是 lunar 默认地址时的 `[ak3] repo` 和 `[qemu] busybox_url`，以及 lock 里 vendor 的插件（没有特性的 vendor 也列为 `vendor`）。<br>每个来源给出种类、规整后的 URL、`from`、写在哪、`trust.toml` 里有没有、插件档位（条目有 `features = true` 时后面跟 `, features`）和插件的权限（[spec/trust.md](spec/trust.md)）。`--json` 输出带 `schema_version = 1`，`trust.toml` 的每个条目带 `features`（docs/zh-CN/spec/commands.md）。 |
| `lunar trust add <url> [--plugins none\|sandbox\|network\|host] [--features] [--json]` | 信任一个来源：把规整后的 URL 存进 `trust.toml`（`git@github.com:Org/Repo.git` 存成 `github.com/Org/Repo`），或把已信任条目的档位改成 `--plugins` 给的值（这个仓库带来的插件最多能做的事；默认 `none`）。`--features` 还写入 `features = true`（有特性的仓库，也就是往内核构建里放代码的仓库，需要它），写之前先核 `lunar.lock` 为这个 URL 上的这种仓库锁定的每个提交在 URL 的 `main` 分支上。不在或查不了时以 `trust.unconfirmed` 停下，什么都不写。核过之后、写之前 `lunar.lock` 里这个 URL 的行变了，也一样（[spec/trust.md](spec/trust.md#有特性的仓库)）。跑这个命令本身就是确认。`host` 显示成 `host (not isolated)`，授予 `network` 或 `host` 时打一行 `note:` 说明这个级别能碰到什么。 |
| `lunar trust init [--json]` | 按 `lunar trust list` 列出的来源写出 `trust.toml`：在终端里先列出、问一次 `[y/N]`。没有终端（或给了 `--json`）时直接写并输出清单，命令本身就是确认。`lunar.lock` 锁定了某仓库的插件时，这个仓库取它们需要的档位；在锁定的提交里是有特性仓库的，锁定的提交核过在 URL 的 `main` 分支上之后得到 `features = true`（要联网）。不在那里、查不了，或读不出 vendor 的种类时不写这个标记，并打一行 `note:` 给出 `lunar trust add '<url>' --features`。文件已存在时拒绝（`trust.exists`）。 |
| `lunar profile list [--json]` | 列出项目的 profile（`profiles/*.toml`，含子目录）及各自的源、机型和 extends 的 profile，不解析。JSON：`profiles`（`name`、`source`、`device`、`extends`）；见 docs/en/spec/commands.md。 |
| `lunar profile show <profile> [--resolved] [--origin] [--vendor-dir [<id>=]<dir>] [--json]` | 显示 profile。`--resolved` 显示构建会用的最终特性 ID（合并设备层、解析别名、加上插件 plan 钩子选的特性，按构建顺序）及各层和 configure 钩子给它们的 `config`、`params` 值、配置片段的行、本次构建预期不加载的模块（`modules_not_loaded`）、合并后的内核命令行，以及板级层选中的模块组（`module_groups`：位置、由谁编、合并后的 config 和不编的模块；[板级分层](reference/boards.md)），每项带来源层。`--origin` 隐含 `--resolved`，再给每项加上板级文件的行号（文本 `file:line`；JSON 里是 `file_line`，值和命令行参数是 `line`；docs/en/spec/commands.md）。设备层和 profile 按特性 ID 合并（一层写 ID、另一层写它的别名算同一个特性，`exclude` 写别名也去掉那个 ID），profile 又写了设备层已选的特性时模式按 profile 写的。写了 `device` 的 profile 还可以写 `exclude = ["<特性 ID>", …]`（[Profile](reference/profiles.md)、§5.8）。不构建、不需要内核源码，vendor 照 `lunar build` 读（锁定 commit 或 `--vendor-dir`），lunar 以外仓库的特性标 `repository <id>`（JSON 里是 `repository`）。profile 接入设备描述前后用 `--json`（全局参数，输出带 `schema_version = 1`）对比。Resolved plans validate final enable values and builtin/module relations (E-REL), warn on selected-but-off features (W-OFF), note stock stand-ins (N-STOCK), and stably sort requires + optional + after dependencies. Only active optional targets contribute ordering edges. Builtin sources may omit inactive optional providers; an active builtin consumer still requires an active provider to be builtin, with generated Kconfig `TARGET || !TARGET` guards. A module requires/optional source or either corequires source form may use the stock modules an inactive target replaces; builtin requires still needs an active builtin target. 模块形态源特性的 optional 沿用 requires 的选中规则，因为树外模块保留原厂的强制导入。例外是 `support.modes` 正好是 `["builtin"]` 且不顶替任何原厂模块的目标：没有原厂模块提供它，模块形态的源特性只在它内建时调用它，所以它未生效时模块形态的源特性可以省略它。 OEM and OEM OS version branch relations add requires/conflicts constraints with layer provenance; Xiaomi android16-6.12 requires the four builtin platform providers for builtin WALT. |
| `lunar mcp` | 在 stdin 和 stdout 上通过 MCP 把 lunar 提供给 AI agent（仅 Linux，`mcp` cargo feature，默认开启）：检查工具 `project`、`plan`、`explain`、`profile`、`features`、`feature_check`、`device`、`device_gaps` 和 `render`；作为 job 的 `check`、`build`、`verify_qemu`、`kmi_check` 和 `package`；以及锁定的沙箱插件在 `[mcp.<command>]` 里提供的命令对应的 `plugin_<command>`；还有只给能向用户提问（elicitation）的客户端的 `publish`（只有用户同意之后才导出）、`clean`、`trust_add`（一个 URL，插件级别 `none` 或 `sandbox`）和 `lock`，每个都在用户同意那次调用之后才运行。结果是 lunar JSON 文档的摘要。全局选项会传给它运行的每个 lunar。会写入的工具用 `--locked` 运行它（`lock` 除外），带 `vendor_dir` 的 `check` 会略过 format 部分，因为它会在主机上运行那个工作树的 `scripts/fmt.sh`。没有用户的同意，它不改动项目里任何受版本控制的文件，也从不写 `lunar.lock`；见 docs/zh-CN/spec/mcp.md。 |
| `python3 scripts/check-profile-plans.py --vendor-dir <dir> [--project <dir>] [--lunar <binary>] [--report <file>]` | 用解析后的构建计划检查项目的所有 profile 和适用的设备层，无需编内核（需要 Python 3.11 或更新版本）。`--project` 默认指当前目录。子目录中的 profile 用路径命名（如 `test/<name>`），脚本沿 `extends` 查找源、设备和原厂固件。预期拒绝两组组合：popsicle 和 backport 有 sysfs/SFI 冲突，forceload 和 aurora 不兼容（aurora 的 6.1 设备层替换模块，unsafe 键 `force_module_load` 禁止这样做）。其他失败会使脚本报错。先运行 `source scripts/env.sh` 和 `cargo build --locked -p lunar-cli` 构建 CLI。配置仓的 CI 会运行此脚本。 |
| `lunar build <profile> [[--channel <名>] [--day-number <N>]\|--version <v>] [--keep-work] [--jobs <N\|auto\|half\|all>] [--vendor-dir [<id>=]<dir>] [--no-qemu\|--require-qemu] [--bless]` | 构建一个 profile：工具链和源码按锁文件就绪（源码缺就自动拉，基线缺就先建），profile 有特性时从锁定的 vendor commit（`git archive`）或 `--vendor-dir`（工作树，`build.json` 里这个仓库在 `vendors` 的那行记 `dirty = true`）取特性源码，每个有特性的仓库放在各自的目录，`--vendor-dir` 每个仓库可给一次：lunar 的写 `--vendor-dir <目录>`，其他仓库写 `--vendor-dir <id>=<目录>`（[vendor.md](spec/vendor.md#多个有特性的仓库)），复制进工作树并接入、打补丁，在执行器里 configure、断言配置、编 Image（有模块形态的特性时再编、strip、签名模块）；用 lunar crate 的特性的对象文件在第一次链接出 Image 后、每个模块 strip 之前检查：Rust 运行时的插件在 `inspect` 阶段读它们的副本，lunar 判定它的报告（[inspect 阶段](reference/plugins.md#inspect-阶段)），产物放进 `LUNAR_HOME/dist/<build-id>/`（`Image`、`modules/*.ko`、`vmlinux.symvers`、`System.map`、`.config`、`kernel.release`、`logs/`、`build.json`、`kmi.json`，板级层或特性的 `params` 给原厂内核命令行新加参数时还有 `cmdline.txt`：一行，`build.json` 里同样记作 `cmdline`，供放进 boot 镜像头的命令行，因为构建不把它写进镜像；值含 `' " \ $ ; | &`、反引号或非可打印 ASCII 字符时构建在开编前以 `E-BOOT-CMDLINE` 失败），profile 有 `[package.ak3]` 且 KMI 检查通过时再加 AK3 包，`build.json` 记 `package`，结束时打印）。`--channel <名>` 选 `lunar.toml` `[release] channels` 里的发布频道，由它的模板给出 `uname -r`（默认 `nightly`；`external = true` 的频道和正式版、测试版 `--version` 一样拒绝私有特性；`--version` 改用产品版本格式；频道构建在 `/sys/kernel/lunar/version` 和 `build.json` 里的版本是渲染后的模板，见 [内核版本串（uname -r）](reference/versions.md#内核版本串uname--r)）。`--day-number <N>`（从 1 起）直接给出频道模板的 `{n}`，不读发布 tag，例如读不到公开仓库时用；模板里没有 `{n}` 的频道拒绝它（`release.day_number_unused`）。构建标识 `<profile>-<产品版本>-<UTC 时间>` 和包名用的产品版本默认 `nightly.<今天 UTC>`。结束时自动做 KMI 检查（含模块检查）。profile 打开了 unsafe 键（[unsafe 键](reference/plugins.md#unsafe-键)）时，构建开头和结尾都打印警告，`build.json` 的 `unsafe`、`unsafe_effects` 和 `unsafe_keys` 记录这些键。跑插件的构建钩子（[构建钩子](reference/plugins.md#构建钩子)）：plan 钩子选特性，configure 钩子设它们的选项并报本次构建预期不加载的模块（我们 vendor 的模块黑名单插件选上 `core/blocklist`，让 profile 的 `[modules] block / block_lists` 和内建特性的 `[stock] replaces` 里的模块不加载）。这些模块和每个名字的来源记进 `build.json` 的 `expect.modules_not_loaded`，每个钩子的记录记进 `plugins.<名>.<阶段>`，结束时打印这些模块。profile 写了 `device` 且设备层的 `module_groups` 选了 lunar 编的组（`built_by = lunar`；脚本编的组，也就是 `built_by = scripts`，docs/zh-CN/spec/group.md，`lunar build` 从不拉也不编）时，构建把它们的模块编进 Image，只支持 android14-6.1，有 unsafe 键开着时拒绝。白名单里的原厂镜像取 profile 的机型和 stock 对应的模块集（`<机型>-<stock>`），没有为此设的参数。构建开头规划时按 `lunar.lock` 拉这些组的 external，并要求选中一个接收 blob 的内建特性（`core/module_swap`）和它点名的 embed 插件。第一遍 Image 后编（或从缓存取）msm 树、编组成员，用本次构建的密钥签名并压缩，运行 embed 插件（[embed 阶段](reference/plugins.md#embed-阶段)）：它对着模块集检查成员并写表，然后增量再编一遍 Image，blob 记进 `build.json` 的 `embedded`，组记进 `build.json` 的 `module_groups` 和 `logs/module-groups.json`（[模块替换（android14-6.1）](reference/build.md#模块替换android14-61)、[厂商模块组（`module_groups`）](reference/build.md#厂商模块组module_groups)）。没有 `device` 的 profile 不碰 external。结束时（KMI 检查和打包之后）默认再用 QEMU 启动一次新的 Image，结果记进 `build.json` 的 `qemu_boot`：`--no-qemu` 或 `lunar.toml` 的 `[qemu] boot_after_build = false` 关掉，`--require-qemu` 在检查跑不起来（例如宿主执行器没有 QEMU）时让构建失败。启动检查失败退出码 3（KMI 失败 2 优先），产物和 AK3 包照常生成。make 之后构建派生每个跑 bindgen 的特性的内核类型，和它的 `abi/kernel-types.txt` 不同时以 `E-BINDGEN` 失败。`--bless`（要求 `--vendor-dir` 指向 vendor 工作树的顶层，不能和 `--plan` 同用）改为把派生的行写进那个工作树，在构建结束时一次写完（构建失败后也写，构建自己的错误照旧），并在 `--json` 文档的 `blessed` 下列出这些文件。某个没有工作树的仓库的金样会变时，一个也不写（[内核类型](reference/features.md#内核类型abikernel-typestxt)） |
| `lunar build <profile> --plan [[--channel <名>] [--day-number <N>]\|--version <v>] [--until <step>] [--vendor-dir [<id>=]<dir>]` | 不取源码、不编译，输出构建会用到什么、做什么：vendor 和提交、按构建顺序的特性和它们的 vendor（lunar 以外仓库的特性还有 `repository`）、补丁和它们改动的内核文件（以及多个补丁都改动的文件）、模块组、发布频道和 uname 后缀、步骤。计划阶段的错误和构建本身相同。见 `docs/en/spec/commands.md` |
| `lunar explain <对象> [--kind feature\|symbol\|module\|code] [--profile <name>] [--vendor-dir [<id>=]<dir>]` | 说明特性、Kconfig 符号或模块从哪来（vendor、定义、派生值、关系、提到它的特性和层文件行；lunar 以外仓库的特性还有所在仓库）；带 `--profile` 时说明这个 profile 的构建里有没有它、为什么。`lunar explain <code> --kind code` 说明一个发现的码：类别、默认级别、当前级别和怎么调整。见 `docs/en/spec/commands.md` |
| `lunar check --all [--strict] [--offline] [--only <节>]… [--vendor-dir [<id>=]<dir>]…` | 跑所有不需编译内核的检查（`vendor`、`lock`、`profiles`、`devices`、`format`、`allow`、`pins`、`index` 八节），所有问题同一形状输出，agent 用 `--json`。`--vendor-dir` 每个有特性的仓库可给一次；有多个仓库时，`vendor` 每个仓库一项，另有一项 `repositories` 把它们合起来查。有节失败退出码 4。`--strict` 让每个 lint 都成为错误，也让没跑成的节失败（`index` 除外，它读的是 lunar 用户的索引缓存）。见 `docs/en/spec/commands.md` |
| `lunar allow list [--permanent] [--expiring <天数>] [--vendor-dir [<id>=]<dir>]…` | 列出项目和每个有特性的仓库里各 vendor 的 `allow/` 目录里的豁免、预算、跳过和 KMI 钉值条目（`--vendor-dir` 每个仓库一次），带到期情况和问题（`docs/en/spec/allow.md`）。只读 |
| `lunar allow diff --base <rev> [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | 比较 `allow/` 里的条目（项目的，或带 `--vendor` 或 `--vendor-dir` 时所选仓库每个 vendor 的）和某个 git 版本，用 Markdown 表列出放宽和收紧检查的改动；CI 把它写进 job summary。只读；无论有什么改动退出码都是 0，`<rev>` 不是版本时为 1 |
| `lunar publish <vendor\|lunar\|plugins> (--out <dir>\|--list)` | 扫描并导出公开快照。官方插件读取所选来源的 `publish.toml`。`--list` 只打印导出清单，不写文件。带 `--out` 时，只有导出通过，lunar 才安装输出树。见[官方插件 README](https://github.com/Lunation-Studio/lunarkernel_plugins_oss#readme)。 |
| `lunar kmi check <build-id> [--baseline <dir>]` | 对 `dist/<build-id>/` 重做 KMI 检查（官方 CRC、基线、符号表，以及 `modules/*.ko` 的模块检查），写 `kmi.json`。还拿 `build.json` 记下的 `[boot] binds` 和构建出的模块的 alias 比（alias 没写进 `binds` 是 `E-BIND` 错误，让检查失败；ID 没有 alias 记 `N-BIND` 提示），`build.json` 记下的模块构建错误级别 `E-STOCK-SYMBOL` 同样让检查失败。基线默认取这个构建的 tag 和工具链对应的那份 |
| `lunar modules extract <输入…> --name <模块集> [--device <代号>] [--firmware <版本>] [--flavor gki\|ogki] [--system-dlkm-release <目录名>] [--force]` | 从 boot / vendor_boot / vendor_dlkm / system_dlkm 镜像（按魔数识别）或已解开的目录（另可加 dtbo 镜像）提取原厂模块集，写 `LUNAR_HOME/modules/<模块集>/{vendor_boot,vendor_dlkm,system_dlkm}/` 和 `meta.toml`（内核版本串、KMI、每个来源和每个文件的 sha256、原厂 build fingerprint、内核命令行、bootconfig 和设备树摘要等）；erofs / ext4 在执行器里解开（容器里用 `fsck.erofs` / `debugfs`，宿主执行器要求宿主 PATH 里有）；识别不了的输入用 `<分区>=<路径>` 指定 |
| `lunar modules extract --ota <URL> --name <模块集> [--refresh] [--device <代号>] [--firmware <版本>] …` | 从官方完整 OTA 包在线取 boot / vendor_boot / vendor_dlkm / system_dlkm / dtbo（HTTP Range，只下载这几个分区，缓存在 `LUNAR_HOME/cache/ota/`），再走上面的提取；`--device`、`--firmware` 不给时依次取 dlkm 的 `build.prop`、OTA 文件名里的版本和 OTA metadata（顺序见设计文档 §16.1），`meta.toml` 记录这些值的来源以及 OTA 的 URL 和文件名 |
| `lunar ota list <URL>` / `lunar ota fetch <URL> [<分区>…] [--output <目录>] [--refresh]` | 列出 OTA 里的分区和各自要下载的量（不下载分区数据）/ 下载并还原指定分区（逐个操作和整个分区都校验 sha256），缺省取 boot、vendor_boot、vendor_dlkm、system_dlkm |
| `lunar modules list` / `lunar modules show <模块集>` | 列出本地模块集 / 打印 `meta.toml` 摘要 |
| `lunar modules compare --ours <PATH>… --stock <DIR>… [--replace <NAME,…>] [--symvers <FILE>] [--vendor-base 0x1440]` | 拿替换件（我们的 `.ko`，或内建了替换件的 `vmlinux`）对原厂模块集做静态比对：导出/导入 CRC（双向）、kCFI 类型哈希（函数前缀和间接调用点）、vendor data 偏移（启发式）。CRC 或 kCFI 有不一致时退出码 3；偏移只报告。支持 `--json`，见 [替换件比对](reference/validation.md#替换件比对) |
| `lunar modules pack <模块集> [--output <文件>]` | 打成可复现的 `<模块集>.tar.gz`（条目排序、固定时间戳和权限），输出 sha256 和大小 |
| `lunar modules import <归档> [--sha256 <值>] [--force]` | 核对归档、拒绝路径穿越和链接、按 `meta.toml` 逐个核对文件后解到 `LUNAR_HOME/modules/<模块集>/` |
| `lunar modules qemu-skip <模块集> list\|add <模块> --reason <说明>\|remove <模块>` | 列出 `lunar verify qemu --modules` 用的 `qemu_skip` 条目（带 `reviewed` 和出处）/ 在本机 `meta.toml` 里加一条或删一条。机型数据仓提供的模块集以 `moduleset.data_repo` 报错，并指出数据仓里要改的文件（[spec/devices.md](spec/devices.md#qemu_skip)） |
| `lunar devices lock` / `lunar devices show` / `lunar devices fetch [--profile <profile>]...` | 解析 `lunar.toml` 每条 `devices` 的 `ref`，替换 `lunar.lock` 的整张 `devices` 表（和每次写 lock 一样过信任检查）/ 列出机型数据仓、锁定的提交、取没取到，以及各模块集的 `matches`、`differs` 或 `missing`（不联网）/ 把锁定提交（只取元数据）取进 `LUNAR_HOME/cache/devices/`，再下载、核对并导入指定 profile（不写就是所有机型）缺失或不一致的模块集。下载失败只是警告，JSON 里记 `failed`，退出码 0（[spec/devices.md](spec/devices.md)） |
| `lunar verify static --modules <模块集> <BUILD>\|--stg <源>@<tag>\|--symvers <文件> [--kmi <分支:代>] [--flavor <线>] [--kernel-blocklist <名字,…>] [--ignore-kmi] [--swap [<目录>]]` | 静态检查：按 vendor_boot、system_dlkm、vendor_dlkm 的 `modules.load` 模拟加载。对照 `dist/` 里的构建（build id 或 profile 名）、官方 `abi_gki_aarch64.stg`（下载一次并缓存）或 symvers 文件。构建模式写 `dist/<id>/verify/static-<模块集>.json`，并自动把这个构建预期不加载的模块（它的 `build.json` 的 `expect.modules_not_loaded`）读作内核侧黑名单。`--kernel-blocklist` 在它上面追加（来源标 `cli`）：模块名命中时加载调用成功但什么都没加载，结论 `blocked`，不检查、不提供导出。`--swap` 再用目录里的 `<成员>.ko`（不给目录时用构建 `dist/<id>/module-groups/` 里的组成员）顶替同名模块模拟一遍：替换件名字不在模块集里报错。组内成员有失败或组外模块结论变化时退出码 3（[厂商模块组（`module_groups`）](reference/build.md#厂商模块组module_groups)）。退出码 3 = `modules.load` 里有模块加载失败，4 = flavor / KMI 不匹配 |
| `lunar verify qemu <BUILD> [--modules <模块集> [--all] [--ignore-kmi]] [--timeout <秒>] [--jobs <N\|auto\|half\|all>]` | 在 QEMU（arm64 `virt`，软件模拟）里启动构建出的 Image：busybox init 输出 `uname -r`、`/sys/kernel/lunar/*`（含 `module_blocklist`）和模块形态特性的 insmod 结果（每个模块在它 `depends=` 列出的特性模块之后加载），对照 `build.json`。加 `--modules` 时还按 `verify static` 的顺序 insmod 模块集里的原厂模块，每个模块给出结论（loaded / blocked / rejected / init-failed / crashed / skipped / not-run）并与静态检查对照，崩溃后从下一个模块重启，模块集 `qemu_skip` 列出的模块不加载（有机型数据仓提供这个模块集时用数据仓的，[spec/devices.md](spec/devices.md#qemu_skip)）。默认容器执行器里跑（`--network=none`），宿主执行器要求有 `qemu-system-aarch64`。写 `dist/<id>/verify/qemu-boot.json`（或 `qemu-<模块集>.json`）和对应 `.log`。退出码 3 = 检查失败，4 = 参数错误或找不到构建，1 = QEMU 起不来。默认超时 120 秒。 |
| `lunar plugin list` / `lunar plugin show <名>` | 列出项目的插件（`lunar.toml` 的 `[plugins] paths`，默认 `plugins/`）、各 vendor（也含 `lunar.toml` 里没有特性的 vendor）的 `vendor.toml` 在锁定提交里声明的插件，表格列名字、版本、入口是否找到（`cargo:<包名>` 要构建之后才算）、权限（`sandbox`、`network` 或 `host (not isolated)`）、谁带来的（`from`：`project` 或 `vendor:<id>`；`lunar.lock` 没有按声明锁定时带 `(not locked)`；项目插件覆盖与它同名的 vendor 插件，打一行 `note:`）和 `description`。`--json` 另给入口（`bin:<名>` / `exec:<路径>` / `cargo:<包名>`）、命令、读取的文件和目录（vendor 插件只为这条命令解压，显示它在仓库里的目录和锁定提交：`<目录> at <提交>`）/ 打印 `plugin.toml`（含命令和读取的文件）和它的路径、入口的路径、权限和 `from`。这种插件目录里的入口（`exec` 入口）同样写成 `<目录> at <提交>`。在 lunar 旁边或 `PATH` 里找到的 `bin` 入口、构建好的 Cargo 二进制，以及项目插件的所有路径，都显示真实路径。没有 `[entry]` 的插件只注册 profile 键（[profile 键](reference/plugins.md#profile-键)）：入口是 `-`，是否找到是 `-`，权限显示 `none (registers keys only)`，`lunar plugin run` 拒绝它。`--json` 列出每个插件的 `keys` 和 `table`，`plugin show` 打印存放这些键的 `plugin.toml`。lunar 没有自带的插件（[构建链插件](reference/plugins.md)）。两个命令也涵盖全局插件：`plugin list` 多一节列出它们（项目外只有这一节），`plugin show` 先找项目的插件，再找全局插件（[全局安装](#全局安装)）。 |
| `lunar plugin fetch [--vendor-dir [<id>=]<目录>]… [--global] [--json]` | 对各 vendor 已锁定的 Rust 插件，在它们锁定的提交上运行 `cargo fetch --locked` 取 Cargo 依赖。`lunar` 的 Rust 插件按各自的权限取。没有特性的 vendor 的所有 Rust 插件，在这个 vendor 有一个生效的（项目插件没覆盖它的）、`lunar.lock` 按声明锁定的、带 `cargo` 入口的 `host` 插件时，都在宿主上取，否则都在带网络的沙箱里取。它不 fetch 任何 git 仓库，别的命令也都不为插件联网。加 `--vendor-dir <目录>`（每个有特性的仓库一次）时改为取每棵给出的 vendor 工作树声明的、带钩子的 Rust 插件，按它们自己的 `Cargo.lock`，和带 `--vendor-dir` 的构建运行它们的方式一致（`lunar check --all --vendor-dir <目录>` 之前，`lunar-rust` 需要先这样取）。某个插件失败时（没有按声明锁定、解压不出来，或依赖取不到）给出警告，其余继续，退出码为 1。输出 PLUGIN、FROM、COMMIT 和 CARGO。`--json` 打 `schema_version` 2 和 `vendor_plugins`（`name`、`from`、`path`、`commit`、`cargo`、`error`；[spec/commands.md](spec/commands.md)）。`--global`（与 `--vendor-dir` 冲突）改为给全局 Rust 插件取依赖，一律在带网络的沙箱里（[全局安装](#全局安装)）。 |
| `lunar plugin new <名> [--rust]` | 用 lunar 的模板在 `[plugins] paths` 的第一个目录（默认 `plugins/`）里写一个项目的新插件：沙箱插件，入口 `run.sh` 检查构建里有没有内核 Image；加 `--rust` 就是依赖 `lunar-plugin-api` 的 Cargo 包，它的二进制就是入口（先在它的目录里 `cargo build --release`）。已有的东西一律不替换（`plugin.exists`）。见[编写你的第一个插件](guide/plugins.md)。 |
| `lunar plugin run <名> <BUILD> [--no-sandbox] [--timeout <秒数>] [-- <参数>…]` | 对一个构建跑插件（协议 v1，[构建链插件](reference/plugins.md)）：启动入口，运行目录 `dist/<id>/plugins/<名>/<时间>/`：权限 `sandbox`（默认）和 `network` 在 bubblewrap 沙箱里，`host` 在宿主上。没有能用的 `bwrap` 时沙箱插件不跑（`plugin.sandbox_unavailable`，退出码 1），除非用 `--no-sandbox` 让它在宿主上跑：只在试探确认宿主给不了沙箱时生效、只认命令行，vendor 的插件还要 `trust.toml` 给它的仓 `plugins = "host"`，且它锁定的提交在 vendor 的 `url` 的 `main` 分支上，每次都警告，`run.json` 记 `sandbox_skipped`（[权限和沙箱](reference/plugins.md)）。`bwrap` 能用时这个开关不起作用。上下文经 stdin 和 `context.json` 传入，输出进 `run.log`，校验插件写的 `result.json`，写 `run.json`。退出码 0 = 通过或跳过，3 = 失败，4 = 插件拒绝参数或配置错误，1 = 其他（入口崩溃或超时、结果缺失或无效、退出码与结果不符）。入口最多跑 `--timeout` 秒，没有就取 `plugin.toml` 的 `timeout`，再没有取 3600；超时后 lunar 杀掉它和它启动的所有进程，`run.json` 记 `timed_out`（[超时](reference/plugins.md)）。`bin` 入口要先编译（`cargo build -p <名>`），命令在和 `lunar` 相同的 `target/` 目录或 `PATH` 里找它。vendor 插件的 `cargo` 入口由这次运行自己构建，离线、按插件的隔离方式，用 `lunar plugin fetch` 取好的依赖。模式可选 `swap`、`writeback` 和 `zgroup`（zram 内存 cgroup 写回；宿主需要带 aarch64 目标的 clang 和 `ld.lld`；见 [QEMU](reference/validation.md#qemu)）。全局插件只提供命令，它会拒绝（`cli.argument_invalid`）。 |
| `lunar qemu run <BUILD> --section <文件> [--file <源>[=<目标>]]… [--cmdline <参数>] [--extra-timeout <秒>] [--defer-module <文件>]… [--timeout <秒>] [--jobs <N\|auto\|half\|all>] --out <目录>` | 给插件调用的服务命令：和 `verify qemu`（只启动模式）相同的启动检查，init 在 insmod 特性模块之后、读 `/sys/kernel/lunar/*` 之前插入 section 文件的原文。`--file` 放进 initramfs 的 `/plugin/<目标>`。`--cmdline` 加在内核命令行后面。`--defer-module` 指定的特性模块文件启动检查不加载、也不要它的结果，文件仍在 `/lib/modules/<文件>`，由 section 自己加载。section 里不许出现核心解析用的前缀（`LUNAR-BOOT`、`LUNAR-SYSFS`、`LUNAR-RESULT`、`LUNAR-DONE`、`LUNAR-PROBE`、`LUNAR-BEGIN`、`LUNAR-MEM`、`LUNAR-REPLAY`、`LUNAR-INSMOD`）。报告写 `<目录>/qemu.json`、串口日志写 `<目录>/qemu.log`，从不写 `verify/qemu-boot.*`。退出码同 `verify qemu` |
| `lunar clean [--work] [--dist] [--cache] [--all] [--dry-run]` | 删工作树和临时文件 / 产物 / 缓存（源码、工具链、基线、ccache）/ 全部（含容器存储）。不删 `lunar.lock`，也不删签名密钥 `keys/`。`--dry-run` 只列出会删的路径和大小，什么都不删。`--json` 输出 `dry_run`、`removed`（每项 `path`、`bytes`）、`kept`、`freed_bytes`，dry run 时指会删的。旧版 lunar 把插件仓库缓存在 `$LUNAR_HOME/cache/plugin-repos/` 和 `$LUNAR_HOME/plugin-cache/repo/`，现在没有东西读它们：`--cache` 会连同 `cache/` 的其余部分删掉前者，后者手动删即可 |
| `lunar version next <gki\|ogki> [--channel stable\|beta\|nightly] [--date YYYY-MM-DD]` | 根据 `releases/<线>/` 计算下一个版本号 |
| `lunar version uname <profile> [[--channel <名>] [--day-number <N>]\|--version <v>] [--kernel-version x.y.z] [--build-sha sha]` | 计算某个发布频道（默认 `nightly`，按 `lunar build --plan` 的方式渲染，不记 `{x}`；`{commit}` 取 `--build-sha`，没给取项目仓库的 HEAD）或 `--version` 构建的内核版本串、`CONFIG_LOCALVERSION` 和 make 的 `LOCALVERSION`。JSON 的 `version` 在频道时是渲染后的模板。`channel` 含 `name`、`external`、`template`、`uname`，`--version` 时为 `null`。不跑外发频道的门禁，门禁看 `lunar build --plan`。profile 写了插件注册的键时，命令读锁定提交的 vendor 索引，因为 unsafe 键的后缀来自注册它的插件。命令拒绝写了 `uname = { stock = ... }` 又打开 unsafe 键的 profile。 |

**zram-stress 设置。** 运行 `lunar plugin run zram-stress <BUILD> -- --algorithm zstd` 可测试指定的压缩算法。可选的 `--algorithm <name>` 在设置 `disksize` 之前写入 `/sys/block/zram0/comp_algorithm`。算法名可包含 ASCII 字母、数字、下划线和连字符，开头不能是连字符。

可多次传入 `--param <name>=<value>`，在选择算法和设置 `disksize` 之前写入 `/sys/module/zram/parameters/<name>`。参数名只能包含 ASCII 字母、数字和下划线，参数值不能包含空白字符。同一设置重复指定时，最后一次的值生效。

`--algorithm-params <line>` 在选择算法之后、设置 `disksize` 之前，把一行（例如 `priority=0 level=4`）写入 `/sys/block/zram0/algorithm_params`。这一行可以有空格，不能有换行。`zram.algorithm_params` 检查在 `expected` 中记录这一行；这个属性只能写，所以没有读回值。这些选项只用于 `swap` 和 `writeback` 模式，`zgroup` 模式会拒绝。

`result.json` 中的 `zram.algorithm` 和 `zram.param:<name>` 检查在 `expected` 中记录请求值，在 `actual` 中记录从虚拟机读取的值。算法取写入后 `comp_algorithm` 中方括号内的条目。模块参数在压力测试结束后读取，读不到时 `actual` 为 `null`。写入失败、读不到选中的算法或选中的算法与请求不同时，运行失败。内核可能会规范化参数值，所以参数检查以写入的退出状态为准。

退出码：0 成功；1 运行错误、构建失败或上游取不到；2 KMI 检查失败（含模块检查失败）；3 验证失败；4 配置或参数错误（含命令行用法错误）或配置与上游树不一致。

## `lunar index`

索引仓库的命令（[索引仓库](spec/index.md)）。`check` 和 `bless` 处理一个索引仓库：在它的根目录（有 `index.toml` 的那个）运行。它们不加载项目，也不需要 `lunar.toml`。当前目录没有 `index.toml` 时以 `index.invalid` 停下。`update` 和 `list` 管理 lunar 用户的索引缓存，和搜索索引的命令一起写在[读取索引](#读取索引)。

```sh
lunar index check [--base <rev>] [<id>...]
lunar index bless [<id>...]
```

`check` 每个问题打印一行，`<code> <level> <file> <message>`，再打印一行汇总。它从不构建或运行 vendor 里的任何东西。

- `--base <rev>`：索引仓库里通过了检查的提交，通常是拉取请求的基线。它合并过的内容必须保留，它的 `index.toml` 决定允许哪些 URL，只有它没有的发布才从远端读。`<rev>` 指不到提交时是 `cli.argument_invalid`。在 CI 里先取基线提交。
- `<id>`：要从远端读发布的条目。不带 `--base` 时是这些条目的每个发布，没点名条目就不读；带 `--base` 时只读这些条目的新发布。`<id>` 不是条目时是 `index.not_found`。

文本输出依次是：从远端读过的每个发布一行 `read <id> <tag> <commit>`，每个问题一行，汇总行。

```
read tools v1 0123456789abcdef0123456789abcdef01234567
E-INDEX error derived/stray.toml vendors/stray.toml does not exist; a derived file belongs to an entry
1 entries, 1 release(s) read: 1 error(s)
```

`bless` 从远端读点名条目（默认每个条目）里 `derived/<id>.toml` 还没有行的发布，为每个加一行。已有的行逐字节保留。有问题的条目什么都不写。文本输出是：每加一行一条 `added <id> <tag> <commit>`，每写一个文件一条 `wrote <file>`，每个问题一行，汇总行：

```
added tools v2 89abcdef0123456789abcdef0123456789abcdef
wrote derived/tools.toml
1 file(s) written, 1 row(s) added, 0 error(s); review the diff
```

退出码：没有 error 级别的问题时为 0；有时为 4，远端读不到、`index.invalid`、`index.not_found` 和 `cli.argument_invalid` 也是 4。JSON 文档见 [spec/commands.md](spec/commands.md#lunar-index-check-和-lunar-index-bless)。

### 读取索引

```sh
lunar index update
lunar index list
lunar vendor search [<word>...] [--offline]
lunar vendor info <[index/]id> [--offline]
lunar plugin search [<word>...] [--offline]
```

这些命令从 lunar 用户的缓存读索引（[读取索引](spec/index.md#读取索引)）。在项目里先读官方索引 `lunar`，再按顺序读 `lunar.toml` 的 `index` 条目。项目外只读官方索引。在项目里，`trust.toml` 必须列出每个 `index` 条目的 URL，和其他来源一样。

- `index update` 把每个索引的 `main` 分支取回缓存。每个索引打印一行：名字、URL，以及取到的提交和条目数，或者没取回、没读的原因。退出码：每个索引都取回并读了时为 0；有一个取回了但加载不了（`index.toml` 缺失或有错）时为 4；有一个取不回时为 1。
- `index list` 不取回任何东西。打印表格 `NAME URL COMMIT FETCHED`，没有缓存的索引写 `not fetched`；加载不了的索引每个再打一行 `index <name> is not read: <reason>`。退出码 0。
- `vendor search`、`vendor info` 和 `plugin search` 先取回每个索引，除非给了 `--offline`。取不回的索引读它的缓存，并在 stderr 警告；索引里有坏文件的条目跳过并警告。

`vendor search` 列出匹配所有词的 vendor，不给词时列出全部 vendor。每行是：vendor 写成 `<index>/<id>`，`lunar.toml` 有同 URL 的 vendor 条目（不论 ID）时后跟 `(listed)`，`lunar.toml` 有同 ID 但属于别的仓库的 vendor 条目时后跟 `(ID taken)`；它的最新可用发布；它的种类；它的描述，没有描述时是名称：

```
lunar/lunar          v0.5.0  features  LunarKernel features
lunar/lunar-plugins  v0.2.0  plugins   Official lunar plugins
```

`vendor info` 接受一个 ID。两个索引把同一个 ID 给了不同仓库时写 `<index>/<id>`。它按最新可用发布的声明显示这个 vendor，列出每个发布和让它不被选中的原因（`yanked: <reason>`、索引之间冲突、`needs lunar <version>`），以及那个发布要求什么、带哪些插件。项目里有同 URL 的 vendor 条目时，`project:` 一行写出这个条目和 `lunar.lock` 锁定的提交。别的仓库的条目占了它的 ID 时，这一行写 `ID taken` 和那个条目的 URL。有特性的仓库在 `license` 之后还有 `namespace`（根命名空间；lunar 的写 `(root)`）、`members`（公开成员的 ID，没有成员时省略）和 `rust`（有特性带 Rust 源码时为 `yes`）三行。

```
vendor:      lunar/lunar-plugins
url:         https://github.com/lunar-example/plugins
owners:      someone
kind:        plugins
name:        The lunar-plugins vendor
description: Official lunar plugins
license:     Apache-2.0
latest:      v0.2.0
releases:
  v0.1.0  222222222222  yanked: publish fails
  v0.2.0  333333333333
  v0.3.0  444444444444  needs lunar 999.0
requires (release v0.2.0): lunar
plugins (release v0.2.0):
  publish      host     commands publish  Publishes a release
  zram-stress  sandbox  hooks plan        Stresses zram in QEMU
note: hooks act only on vendors that require it
```

`plugin search` 从 `vendor search` 显示的每个 vendor 的那个发布里，列出名称、摘要或命令匹配所有词的插件。每行是插件名、权限、vendor 和摘要；最后一行列出项目还没列的 vendor：

```
publish      host     lunar/lunar-plugins  Publishes a release
zram-stress  sandbox  lunar/lunar-plugins  Stresses zram in QEMU
add a vendor with: lunar vendor add lunar-plugins
```

vendor 没有可用发布时，搜索命令和 `vendor info` 改为描述它最新的发布。这三个命令的退出码：至少读了一个索引时为 0，什么都没匹配也是 0；一个索引都读不了，或 `vendor info` 点名的索引没读到时为 1（`index.unavailable`）；`vendor info` 找不到这个 vendor 或索引时为 4（`index.not_found`），只给 ID 而它指两个仓库的 vendor 时也是 4（`index.ambiguous`）。JSON 文档见 [spec/commands.md](spec/commands.md#读取索引的命令)。

### 添加 vendor

```sh
lunar vendor add <[index/]id>[@<tag>]... [--local <dir>] [--allow-yanked]
```

把索引列出的 vendor 加进项目，`lunar init` 原样写出的项目也行：那时这条命令必须加 `lunar`，也就是带特性的仓库（`lunar vendor add lunar lunar-plugins`）。不接受 `--vendor-dir`。

1. 每个 vendor 取最新可用发布，或 `@<tag>` 指定的发布。撤回的发布要 `--allow-yanked`，命令拒绝要更新 lunar 的发布。无特性 vendor 都能加。带特性的仓库里，`lunar` 只在 `lunar.toml` 还没有它的条目时能加，别的（根 `vendor.toml` 写了 `namespace`）在 `lunar.toml` 已列出 `lunar` 之后能加。这种仓库和 `lunar` 在同一条命令里点名时被拒（`cli.argument_invalid`）：先用 `lunar vendor add lunar` 加 lunar，再跑 `lunar vendor add <id>`。命令拒绝 `lunar.toml` 已按 URL 列出的 vendor，提示 `lunar vendor update <id>`（点名了发布时带 `--tag <tag>`；条目不写 `tag` 或带 `ref` 时 `vendor update` 不管它，提示 `lunar vendor show`）。别的仓库的条目占了它的 ID 时，提示 `lunar vendor remove <id>`（`lunar` 删不掉：手改 `lunar.toml` 里它的 `url` 和 `tag`、克隆的 origin，再跑 `lunar vendor update lunar --tag <tag>`）。
2. 每个发布（以及 `lunar` 的成员）的硬 `requires` 要按种类满足：不带 `features = false` 的 ID 指带特性的 vendor，须已加载（`lunar.lock` 锁定的任一有特性仓库的 vendor，`lunar` 也算，`lunar.lock` 锁定这个提交时所用的 URL 有 `features = true` 才在锁定提交上读。已列的 vendor 没有克隆或克隆里没有锁定提交时，什么都读不了，命令先以 `vendor.directory_invalid` 或 `vendor.commit_missing` 停下。克隆和提交都在、却读不出种类的，算作有特性的仓库，同样要这个标记。缺这个标记时命令以 `trust.unconfirmed` 停下，提示 `lunar trust add '<url>' --features`）或由本命令添加（成员也算）；带 `features = false` 的 ID 指无特性 vendor，须是 `lunar.toml` 已列的，或索引列出的（一并添加）。种类不对或无处满足，在取任何东西之前就停下。本命令添加或挪动 `lunar` 时，它的索引行只列公开成员，所以别处满足不了的、不带 `features = false` 的 ID 可能是新发布的私有成员：候选锁在所取提交上核对它（第 6 步），索引行说的那个 vendor 的 `vendor.toml` 也必须写了这条依赖，否则报 `vendor.index_mismatch`。「钩子不作用于任何 vendor」的提示也在那里读 lunar 的成员。可选依赖只给一行 `note:`。这些依赖取自索引行。所有发布取完、建任何克隆之前，索引行补进来的 vendor 必须是某个发布在所取提交上的 `vendor.toml` 的硬依赖，否则报 `vendor.index_mismatch`：索引不能凭一面之词给项目加仓库。
3. 每个 vendor 的克隆是 `--local`（只能和一个 vendor 一起用；相对项目目录），否则是 `../<URL 最后一段去掉 .git>`，取自按 `trust.toml` 规范化之后的 URL。这一段必须是只含字母、数字、`.`、`_`、`-` 的普通名字，且不是 `.` 或 `..`；取不出来的 URL 被拒（`cli.argument_invalid`），提示用 `--local <dir>` 自己给目录。`--local` 的路径在目录名之后又出现 `..`（如 `missing/../vendor`，`missing` 建出来之后它指的就是另一个目录）时，在建任何东西之前被拒（`cli.argument_invalid`）；开头的 `../` 没问题。两个克隆落在同一目录，或落在已列 vendor 的目录时被拒。已存在的目录必须是独立的 git 仓库且 `origin` 是这个 vendor 的 URL（主机不分大小写，路径照原样），`remote.origin.url` 只能有一个值。导入前会再查一次，它的工作树一律不动。
4. 对 `lunar.toml` 的改动在取任何东西之前就算好。命令拒绝会丢注释的编辑，并给出要手写的条目。
5. 每个发布完整取进一个临时仓库，隔离方式与 `vendor lock` 的来源核对相同，并且必须在它的 URL 的 `main` 分支上（否则取数以 `network.fetch_failed` 失败，消息里说这个提交不在 `main` 上）、是索引钉住的提交（否则 `vendor.index_mismatch`）。所有发布都取回之后，本命令因索引行的硬 `requires` 而补上的每个 vendor，都必须是某个发布在取回的提交上的 `vendor.toml` 以 `features = false`、且不是 `optional` 的方式要求的：索引不能凭自己的话给项目加仓库（否则 `vendor.index_mismatch`，这时还没有建任何克隆、也没有往克隆里导入）。这之后才把每个发布的对象和 tag 导入它的克隆，克隆不存在时先建一个空的。导入不读系统和全局 git 配置，不跑钩子，不自动 gc。克隆的配置改写了导入来源的路径时拒绝导入。命令绝不替换克隆里指向别处的同名 tag（提示里说明怎样核对后手动删掉它、之后同一条命令即可导入发布，或怎样换一个发布）。
6. 候选锁只挪新 vendor：其余 vendor 留在锁定提交上。它们的行除 `scope` 外会变时（例如锁之后加了项目插件覆盖），命令停下，提示先跑 `lunar vendor lock`。vendor 图、network 和 host 插件的来源核对、信任检查都照 `vendor lock` 跑：在终端里显示计划和改动并确认一次。没有终端时，命令拒绝新来源，并打印要跑的 `lunar trust add` 命令。本命令添加的有特性仓库，它的 URL 要有 `features = true`：信任检查会问（`trust.toml` 已为插件信任这个 URL 时只问这个标记），没有终端时拒绝并打印 `lunar trust add '<url>' --features`。每个有特性仓库的行是新的或变了、或它的 URL 缺 `features = true` 时，它的提交要核在 URL 的 `main` 分支上，这要联网。不在那里就拒绝。有特性的仓库照 `vendor lock` 的方式组合（vendor ID、根命名空间彼此之间以及和 lunar 仓库顶层条目之间、别名、Kconfig 前缀、跨仓库的依赖）；组合不过就什么都不写。和 `vendor lock` 一样，头文件的落点留给清单检查和构建；Kconfig 前缀（`LUNAR_<X>_`）和 lunar 的 `LUNAR_` 嵌套的 `lunar-<x>` 仓库由这道组合拒绝。
7. 依次写 `trust.toml`（回答「是」时：新来源和插件档位）、`lunar.lock`、`trust.toml` 里的 `features = true`（回答「是」时）、`lunar.toml`，然后只检出本次新建的克隆（`git checkout --detach <commit>`）。已存在的克隆由 `next` 给出命令。本次新建的目录只有在它仍是当初建的那个目录（同一设备和 inode，是目录而不是链接）时才检出。否则给一条 `note:` 说明它被换掉了，`next` 给出核对之后要跑的检出命令。某一步失败时说明哪些文件已写、怎样收尾：`lunar.lock` 已写而 `lunar.toml` 没写时，打印要写进 `lunar.toml` 的条目。`next` 先检出本次新建的克隆（期间被换掉的新建目录不当作新克隆给出，提示里点名让人先核对），最后是 `lunar vendor show`，用它核对结果（`lunar vendor lock` 还会把每个不写 `tag` 的 vendor 挪到它克隆的 `main`）。`lunar.lock` 写好后 `features = true` 写不进去时，其余文件照写，命令以 `vendor.incomplete` 结束，`next` 是 `lunar trust add '<url>' --features`。

拒绝或检查不过时什么都不写。取回的内容留在克隆里，重跑同一条命令时这些目录按已存在的目录处理。添加的 vendor 有 Rust 插件时，`next` 最后是 `lunar plugin fetch`。退出码：0；参数、信任、索引和锁的错误为 4；取不回发布或信任检查之后的某一步失败（`vendor.incomplete`）为 1。JSON 文档见 [spec/commands.md](spec/commands.md#lunar-vendor-add)。

### 更新和删除 vendor

```sh
lunar vendor update [<id>...] [--tag <tag>] [--allow-yanked]
lunar vendor remove <id>
```

`lunar vendor update` 把 `lunar.toml` 的条目换到索引里的另一个发布。只更新写了 `tag` 且有索引收它的 URL 的条目。不给 ID 时更新所有这样的条目。点名或列出的其他条目跳过并说明原因（没有 `tag`：`lunar vendor lock` 把它锁在克隆的 `main` 上；没有索引收它的 URL：自己核实新 tag，写进去再跑 `lunar vendor lock`）。`--tag` 只能配一个 vendor，不给时每个条目取最新可用发布。挑发布的规则同 `vendor add`（撤回的要 `--allow-yanked`，要更新 lunar 的被拒）。条目已在选定的发布上、锁行和本地 tag 都在它的提交上时报为 current，别的都没变时什么都不写。每个要更新的条目，新旧发布按索引行的差异（新增或去掉的插件、权限、钩子、profile 键、子命令、`requires`）显示在信任检查的改动上方，并列在 `changes` 里。新发布硬依赖的无特性 vendor 照 `vendor add` 补上，`lunar.toml` 里也写上它们的条目。这些依赖照 `vendor add` 第 2 步读，但要挪的条目声明什么，新发布的索引行已写明（lunar 的私有成员照第 2 步从所取提交读），用不着它的旧提交：要挪的条目没有克隆或克隆里没有锁定提交（导入时重建克隆），或在旧提交上读不出种类时，不为旧提交要 `features = true`。手改 `url` 之后挪 `lunar`，也不为要离开的 URL 要这个标记。这些旧提交都不读。在 `lunar.toml` 现有的 URL 上挪的其他有特性仓库仍要在取任何东西之前有这个标记，因为它的旧提交要读：第 2 步读它的 vendor ID，候选锁读它来判断插件行原有的 `scope`（[spec/trust.md](spec/trust.md#插件的作用范围)）。在这个 URL 上挪 `lunar`，只有 `lunar.lock` 里有带 `scope` 的插件行时才要这个标记，只有这时候选锁才读它的旧提交。候选锁不读的旧提交什么都不批准。之后照 `vendor add` 第 4～7 步：对 `lunar.toml` 的改动（新的 `tag` 和补上的条目）在取任何东西之前算好；取回、核对、导入每个发布；候选锁只挪更新和补上的 vendor，并经过信任检查（权限升高或新来源在终端里确认，没有终端时拒绝）；写 `trust.toml`、`lunar.lock`、`lunar.toml`。已存在的克隆（包括被更新 vendor 自己的）一律不检出：`next` 给出 `git -C <dir> checkout --detach <commit>`。

有索引收这个 vendor 时，`vendor update` 也是 `vendor.tag_moved` 的恢复办法：把条目换到索引核过的发布。如果这个发布正是被挪的 tag，克隆里的同名 tag 指向别处，lunar 不会替换它（`vendor.index_mismatch`）：先核对，按提示用 `git -C <dir> tag -d <tag>` 手动删掉，再跑同一条命令，它会导入索引钉住的发布，或用 `--tag` 换一个发布。

`lunar vendor remove <id>` 从 `lunar.toml` 删掉一个条目，从 `lunar.lock` 删掉它的行（和它的插件的行）。`lunar` 不能删，别的已列 vendor（包括 `lunar` 的成员）在锁定提交上硬依赖它时也不能删，报错会点名是谁。其余 vendor 留在锁定提交上。它们的行除 `scope` 外会变时，命令停下，提示先跑 `lunar vendor lock`。当初为它的 `requires` 补进来的 vendor 不跟着删；没人再依赖的每个都有一行 `note:`。它的本地克隆和 `trust.toml` 条目不动。会丢注释（条目里面的注释）的 `lunar.toml` 编辑在写任何东西之前就让命令停下，并给出要手改的内容。

两条命令在 `lunar.lock` 已写而 `lunar.toml` 没写时都打印要手改的内容。照改之后用 `lunar vendor show` 核对，不要用 `lunar vendor lock`，它还会把每个不写 `tag` 的 vendor 挪到它克隆的 `main`。退出码同 `vendor add`。`vendor remove` 不联网。它在锁定提交上读其余每个有特性仓库的 `requires`（克隆和提交都在、却读不出种类的 vendor 也算），前提是 `lunar.lock` 锁定这个提交时所用的 URL 有 `features = true`，否则以 `trust.unconfirmed` 停下，同 `vendor add` 第 2 步。其余 vendor 没有克隆或克隆里没有锁定提交时，先以 `vendor.directory_invalid` 或 `vendor.commit_missing` 停下。被删 vendor 自己的 `requires` 也这样读，但只用来给出没人再依赖的 vendor 的提示：读不了时（`lunar.lock` 锁定它的提交时所用的 URL 没有这个标记、没有克隆、没有提交）只打一行 `note:`，命令照常往下。JSON 文档见 [spec/commands.md](spec/commands.md#lunar-vendor-update)。

### 全局安装

```sh
lunar vendor add --global <[index/]id>[@<tag>]... [--allow-yanked]
lunar vendor update --global [<id>...] [--tag <tag>] [--allow-yanked]
lunar vendor remove --global <id>
lunar vendor show --global
lunar plugin fetch --global
```

全局 vendor 是官方索引里没有特性的 vendor，由 lunar 装给它的用户，装在任何项目之外。它的命令插件
在每个项目里、也在项目之外都能用（[全局插件](reference/plugins.md#全局插件)）。`--global` 与
`--local` 冲突。

这些命令不加载项目：不读不写 `lunar.toml`、`trust.toml` 和 `lunar.lock`，在任何目录都能跑。
`--project` 指的项目或当前目录所在的项目，lunar 只是把它找出来，好让自己的文件不放进去。`--project`
指不到项目时是 `project.not_found`。lunar 写什么、写在哪，见[全局插件](reference/plugins.md#全局插件)。
JSON 文档见 [spec/commands.md](spec/commands.md#全局安装)。

- `vendor add --global` 接受 `<id>` 或 `<官方索引>/<id>`，都可以带 `@<tag>`；别的索引里的 vendor 是
  `cli.argument_invalid`。发布的选法同 `vendor add`（撤回的发布要 `--allow-yanked`）。只装没有特性、
  也不需要别的 vendor 的 vendor。其他的报错，并写明 `install it into a project: lunar vendor add <id>`。
  发布先取到隔离的仓库里，核对等于索引钉的提交。然后 lunar 打印计划：每个 vendor 的 tag、提交和 URL，
  每个能用的插件的命令和它读的来源，以及每个不能用的插件和原因（入口是 `bin` 的插件就是一例：
  它是在 lunar 旁边或 `PATH` 里找到的程序，批准的提交钉不住它）。它在终端里问一次。回答之前什么都不
  导入、不写：回答「是」之后，它锁住 `global.toml`，重读一遍并再核一遍，把每个发布导入用户自己的 bare 仓，
  然后才写 `global.toml`。没有终端或带 `--json` 时以 `trust.unconfirmed` 停下；回答不是「是」时为
  `trust.declined`，和 `lunar trust add` 一样。两种情况都什么都不导入、不写，也没有别的命令或文件能
  代为确认；错误里给的重跑命令保留 `@<tag>` 和 `--allow-yanked`。同一条命令里，某个导入在别的 vendor
  已经导入之后失败时，那些 bare 仓保留新 tag，`global.toml` 不变，错误会列出这些 tag。失败的这次导入
  自己的 tag 已被 bare 仓收下、但 lunar 确认不了它就是钉住的提交时，错误也列出这个 tag，标上
  `(not confirmed)`，提示让人先核对，不是那个提交就用 `git -C <repo> tag -d <tag>` 删掉。这些 tag 都
  无害：全局插件只凭 `global.toml` 里的行运行。lunar 拒绝已经装了的 vendor（同 ID 或同 URL），并指向
  `lunar vendor update --global <id>`；别的全局 vendor 已有同名插件或同名命令时也拒绝
  （`cli.argument_invalid`）。
- `vendor update --global` 把点名的、或全部全局 vendor 换到这个 lunar 能用的最新发布，或换到 `--tag`
  （只对一个 vendor）。不给 `--tag` 时，vendor 不会退回比已装的更早的发布：官方索引不再列出已装的
  发布时，它在其他发布里排不出位置，命令以 `cli.argument_invalid` 停下，并给出
  `lunar vendor update --global <id> --tag <tag>`。对每个 vendor，它再核一遍名字和命令是否仍然空着、
  这个发布能否做全局 vendor。插件增加或消失，或插件的名字、`from`、路径、权限、命令、`reads` 有变化时，
  它列出差异并在终端里问；没有终端、或回答不是「是」时，和 `add` 一样停下。只有 tag 和提交变了，
  就不问直接写。发布和插件都没变的 vendor 也要在它的 bare 仓里核对：仓或这个发布的 tag 不见了，就不问
  重新导入这个发布（`lunar plugin list` 对这种情况给出的步骤就靠这一点修复全局 vendor）；tag 指向
  别的提交时为 `vendor.index_mismatch`。什么都没变、也没缺什么时就什么都不写，并说明。核对 bare 仓之前
  （所以没事可做时也一样），它锁住 `global.toml` 并重读：这次更新涉及的任一 vendor 自第一次读之后变了，
  就以 `trust.unconfirmed`（"global.toml changed meanwhile"）停下，什么都不问，什么都不写。问完之后
  它再锁住 `global.toml` 重读，同样这样停下。导入在写 `global.toml` 之前，和 `add` 一样；导入失败时，
  错误列出之前写下的 tag，以及这次导入写下却确认不了的 tag（标上 `(not confirmed)`），并给出
  `git tag -d` 的提示。
  官方索引现在把这个 vendor 列在另一个 URL 时拒绝：先删掉再重新添加。
- `vendor remove --global <id>` 显示这个 vendor 和它的插件，在终端里问（没有终端时拒绝，为
  `trust.unconfirmed`；回答不是「是」时为 `trust.declined`），然后把 vendor 和它的插件行从
  `global.toml` 删掉。它的 bare 仓留着，命令打印它的路径。
- `vendor show --global` 列出每个全局 vendor 的 tag、提交和已批准的插件名。索引缓存里有更晚、
  且能装的发布时，用 `note:` 指出，并给出换过去的命令；不带 `--tag` 的更新会选别的发布时（比如更晚的
  发布需要别的 vendor），这条命令会写明 `--tag <tag>`。只有索引以安装时的 ID、在安装时的 URL 下列出的
  vendor 才有这条 note；索引把那个 URL 列在别的 ID 下时，改用一条 note 说明这一点，因为更新跟不过去。
  命令不读网络，也不读项目。
- `plugin fetch --global` 给每个行仍然成立的全局 Rust 插件取 Cargo 依赖，一律在带网络的沙箱里，
  放进全局插件的缓存，在项目里或项目外都行。某个插件失败时给出警告，其余继续，退出码为 1。

`lunar plugin list` 在项目的插件之后用一节打印全局插件，列为 NAME、VERSION、FOUND、FROM（`global:<id>`）、
STATUS 和 SUMMARY。STATUS 是 `available`、`unavailable`（`note:` 给出原因和要跑的命令），或者被项目
遮住的插件的 `shadowed by <来源>`。`plugin list --json` 把这一节放在 `global` 下。`lunar plugin show <名>`
显示项目里这个名字的插件，没有才显示全局的；项目外只在全局插件里找，没有这个名字时是
`cli.argument_invalid`。lunar 读不了 `global.toml` 时，项目里的命令照常运行：lunar 给一条警告，不用全局插件。

全局插件的命令和别的命令插件一样运行（[命令插件](reference/plugins.md#命令插件)）。在项目里，
项目的插件在前，全局插件只提供它们都没有的命令名。项目之外只有全局插件提供命令；没有任何
提供者的命令名是 `cli.command_unknown`，读项目来源的插件是 `project.not_found`。项目之外的
LUNAR_HOME 是 `--home`，否则 `$LUNAR_HOME`，再否则 `$XDG_CACHE_HOME/lunar/home`。对全局插件跑
`lunar plugin run <名>` 是 `cli.argument_invalid`，提示里写着它的命令：`plugin run` 针对项目的一次构建，
全局插件不参与构建。
