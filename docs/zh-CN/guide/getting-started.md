# 快速上手

英文原文：[getting-started.md](../../en/guide/getting-started.md)，两者不一致时以英文版为准。

这一篇从 `lunarkernel_build_oss` 编出 lunar，再用它构建你自己的项目。工具仓、存放特性的 `lunarkernel_vendor_oss` 仓和你的项目目录 `my-project` 放在同一个父目录下。

## 需要的工具

- stable Rust 1.89 或更新，带 rustfmt 和 clippy。代码只用到 stable 特性。
- Git 2.31 或更新。lunar 核对 vendor 提交是否在其 URL 的 `main` 分支上时，靠 `GIT_CONFIG_COUNT` 拒绝 HTTP 重定向，
  更早的 git 会忽略这个设置。
- Python 3.11 或更新。
- tombi 1.11.2（`pipx install tombi==1.11.2`），用来检查 TOML 格式。
- Podman，用于容器构建；host 执行器直接用本机的工具。
- QEMU，用于启动检查。

`lunar doctor` 会列出缺了什么、该怎么装。

## 准备仓库

1. 克隆 build 仓。

   ```sh
   git clone https://github.com/Lunation-Studio/lunarkernel_build_oss
   ```

2. 在 build 仓里设置好环境，编译 lunar。

   ```sh
   cd lunarkernel_build_oss
   source scripts/env.sh
   cargo build
   ```

   `scripts/env.sh` 把 `CARGO_HOME` 设为仓库里的 `.cargo-home/`，把 `TMPDIR` 设为 `.tmp/`，这样依赖缓存和临时文件都留在仓库目录里。每次运行 cargo 命令前先执行它。编译结果是 `target/debug/lunar`。
3. 用 lunar 自带的模板创建 `my-project`。

   ```sh
   target/debug/lunar init ../my-project
   cd ../my-project
   ```

4. 在 `my-project` 里添加存放特性的 vendor 仓 `lunar` 和官方插件 `lunar-plugins`。

   ```sh
   ../lunarkernel_build_oss/target/debug/lunar vendor add lunar lunar-plugins
   ../lunarkernel_build_oss/target/debug/lunar doctor
   ```

   这一步要求 lunar 读取的某个索引收录了这两个 vendor（`lunar vendor search lunar` 可以列出索引收录了哪些，需要联网）。`lunar vendor add` 会选这个 lunar 能用的最新发布，取回它的 tag 并和索引钉住的提交核对，然后把每个 vendor 克隆到项目旁边的 `../<URL 末段>`（这里是 `../lunarkernel_vendor_oss`）。在终端里运行时，它先列出要信任的仓库和插件，只问你一次，确认后写入 `trust.toml`、`lunar.lock` 和 `lunar.toml` 的 `vendor` 列表。没有终端时它什么都不写，只打印需要先运行的 `lunar trust add` 命令，运行完再执行一次即可。之后用 `lunar vendor update` 把 vendor 更新到新的发布。

   如果没有索引收录它们，就手动写条目：把 vendor 仓克隆到项目旁边，在你的 `lunar.toml` 里把下面这个顶层 `vendor` 条目加在 `[release]` 前面，用 `--features` 和 `--plugins sandbox` 信任它的 URL（这个 vendor 会往内核构建里放代码，它的插件要在沙箱里读 Rust 源码），然后锁定 vendor，再取回它的插件的 Cargo 依赖：

   ```sh
   git clone https://github.com/Lunation-Studio/lunarkernel_vendor_oss ../lunarkernel_vendor_oss
   ```

   ```toml
   vendor = [
     {
       id = "lunar",
       local = "../lunarkernel_vendor_oss",
       url = "https://github.com/Lunation-Studio/lunarkernel_vendor_oss",
     },
   ]
   ```

   ```sh
   ../lunarkernel_build_oss/target/debug/lunar trust add https://github.com/Lunation-Studio/lunarkernel_vendor_oss --features --plugins sandbox
   ../lunarkernel_build_oss/target/debug/lunar vendor lock
   ../lunarkernel_build_oss/target/debug/lunar plugin fetch
   ../lunarkernel_build_oss/target/debug/lunar doctor
   ```

   没写 `tag` 的条目锁定在本地克隆的 `main` 上，`lunar vendor update` 会跳过它。

5. 新建 `profiles/` 目录（`lunar init` 不会建），在里面写下第一个 profile `gki-android14-6.1.toml`。

   ```toml
   name = "gki-android14-6.1"
   features = [
     "core/hooks",
     "core/info",
   ]
   source = "android14-6.1"
   ```

lunar 从当前目录往上查找 `lunar.toml`，也可以用 `--project <目录>` 指定。在 build 仓里运行会报 `project.not_found`。项目的 `lunar.lock` 里的 `[lunar]` 钉住检查这个项目要用的 lunar 提交，`lunar lock --tool` 会把它钉到当前运行的 lunar。

## 安装 lunar

不想从源码目录编译的话，也可以用 cargo 安装 lunar：

```sh
cargo install --git https://github.com/Lunation-Studio/lunarkernel_build_oss --locked lunar-cli
```

装好后，在共同的父目录下运行 `lunar init my-project`。后面的命令把 build 仓里那个二进制的路径换成 `lunar` 即可。

要指定提交就加 `--rev <commit>`，cargo 只接受完整的 40 位提交号。装好的 lunar 不会读取编译它的 build 仓，所以装在哪里、在哪里运行都可以。它在编译时记下了自己的提交，所以 `lunar lock --tool` 和工具钉检查照常能用。

项目数据都放在项目里（`.lunar/`）。lunar 在项目之外只保存这些：`$XDG_DATA_HOME/lunar/installed.toml`（`lunar tool install` 的记录）和旁边的锁文件 `installed.toml.lock`；`lunar vendor add --global` 还会在同一目录加上 `global.toml`、它的锁文件和 `vendors/` 里的 bare 仓，并在 `$XDG_CACHE_HOME/lunar/` 下存放全局插件的缓存（[全局插件](../reference/plugins.md#全局插件)）。项目钉住的是另一个 lunar 时，`lunar tool install` 会把那个版本编译进项目，之后这个项目的命令都由它来运行（[项目](../reference/project.md#原则)）。

## 跑检查

格式检查需要项目是 Git 仓库，根目录里还要有 `tombi.toml`；构建也要读项目的提交（发布通道模板里的 `{commit}`）。所以新建的
`my-project` 要先初始化 Git，把格式化工具设为 TOML 1.1，再提交一次。

```sh
git init
printf '%s\n' '.lunar/' >> .gitignore
printf '%s\n' 'toml-version = "v1.1.0"' > tombi.toml
../lunarkernel_build_oss/target/debug/lunar fmt
git add -A
git commit -m "Start the project"
```

在 `my-project` 里运行所有不需要编译内核的检查：

```sh
../lunarkernel_build_oss/target/debug/lunar check --all --offline
```

`--offline` 会跳过需要读取上游仓库的检查。没有任何一节失败时，退出码为 0。

## 编译内核

想先看看一个 profile 的构建会做哪些事、不真正编译，就加上 `--plan`：

```sh
../lunarkernel_build_oss/target/debug/lunar build PROFILE --plan
```

把 *`PROFILE`* 换成 `profiles/` 里的 profile 名，例如 `gki-android14-6.1`。去掉 `--plan` 就会真正编译内核。

`lunar build PROFILE` 默认构建 `nightly` 发布频道。`--channel <名>` 可以选 `lunar.toml` 的 `[release] channels` 里的其他频道，`uname -r` 由频道模板决定（[内核版本串（uname -r）](../reference/versions.md#内核版本串uname--r)）。`--day-number <N>` 直接指定这类模板里的当天构建序号 `{n}`，不去读发布 tag。

## 查看构建内容

想知道一次构建里有什么，大多数问题用 `lunar profile show PROFILE` 和 `lunar explain <特性|符号|模块>` 就能查到。`lunar profile show PROFILE --origin` 还会给出每个特性、取值和内核命令行参数来自板级文件的哪一行。完整的命令参考见 [cli.md](../cli.md)。

## 接入 AI agent

`lunar mcp` 通过 MCP 把查询和检查命令（`project`、`plan`、`explain`、`profile`、`features`、`device`、`check` 等）提供给 AI agent，
也能以 job 的方式构建、启动和打包内核。导出快照、清理、信任仓库和锁定这几类工具在改动任何东西之前都会先问用户。只支持 Linux。把它指向你的配置仓：

```sh
# Claude Code
claude mcp add lunar -- lunar mcp --project <dir>
```

```toml
# Codex: ~/.codex/config.toml
[mcp_servers.lunar]
command = "lunar"
args = ["mcp", "--project", "<dir>"]
```

其他全局选项（如 `--home`、`--runner`）也写在 `mcp` 后面，服务运行的每条命令都会带上它们。工具、参数和返回结果的格式见
[spec/mcp.md](../spec/mcp.md)。

## 修改 lunar 本身

测试用的是 `tests/fixtures/project/` 里的测试项目，不需要配置仓。在 build 仓里运行这些命令：

```sh
cargo build
cargo fmt --all --check
scripts/fmt.sh --check          # 检查 Rust、TOML 和文档
cargo clippy --all-targets -- -D warnings
cargo test                      # 不联网，用 tests/fixtures/ 里的真实上游文件
cargo run -q -p lunar-cli -- --project ../my-project sources check --all
```

运行时目录 `LUNAR_HOME` 默认是项目下的 `.lunar/`，可以用 `--home` 或环境变量 `LUNAR_HOME` 改掉。CI 用 stable Rust 运行这些检查。
