# 上手

英文原文：[getting-started.md](../../en/guide/getting-started.md)，两者不一致时以英文版为准。

从 `lunarkernel_build_oss` 编出 lunar，用它构建你自己的项目。把工具仓、存放特性的 `lunarkernel_vendor_oss` 仓和 `my-project` 项目目录并排放好。

## 需要的工具

需要下面这些工具：

- stable Rust 1.89 或更新，带 rustfmt 和 clippy。代码只用 stable 特性。
- Git 2.31 或更新。核对 vendor 提交在其 URL 的 `main` 分支上时，靠 `GIT_CONFIG_COUNT` 拒绝 HTTP 重定向，
  更早的 git 会忽略它。
- Python 3.11 或更新。
- tombi 1.11.2（`pipx install tombi==1.11.2`），TOML 格式检查用。
- 容器构建用 Podman。host 执行器用本机工具。
- QEMU，启动检查用。

缺什么、怎么装，`lunar doctor` 会列出来。

## 准备仓库

1. 克隆 build 仓。

   ```sh
   git clone https://github.com/Lunation-Studio/lunarkernel_build_oss
   ```

2. 在 build 仓里设好环境，编出 lunar。

   ```sh
   cd lunarkernel_build_oss
   source scripts/env.sh
   cargo build
   ```

   `scripts/env.sh` 把 `CARGO_HOME` 设到仓库内的 `.cargo-home/`、`TMPDIR` 设到 `.tmp/`，依赖缓存和临时文件都不出仓库目录。所有 cargo 命令之前先执行它。编出的是 `target/debug/lunar`。
3. 用 lunar 的模板创建 `my-project`。

   ```sh
   target/debug/lunar init ../my-project
   cd ../my-project
   ```

4. 在 `my-project` 里加入存放特性的 vendor 仓 `lunar` 和官方插件 `lunar-plugins`。

   ```sh
   ../lunarkernel_build_oss/target/debug/lunar vendor add lunar lunar-plugins
   ../lunarkernel_build_oss/target/debug/lunar doctor
   ```

   前提是 lunar 读的某个索引收了这两个 vendor（`lunar vendor search lunar` 列出索引收了什么，要联网）。`lunar vendor add` 取这个 lunar 能用的最新发布，取回它的 tag，与索引钉的提交核对，把每个 vendor 克隆到项目旁边的 `../<URL 末段>`（这里是 `../lunarkernel_vendor_oss`）。在终端里它列出要信任的仓库和插件，问一次；之后写 `trust.toml`、`lunar.lock` 和 `lunar.toml` 的 `vendor` 列表。没有终端时什么都不写，打印要先运行的 `lunar trust add` 命令，运行后再执行一次即可。以后用 `lunar vendor update` 把 vendor 换到更新的发布。

   没有索引收它们时，改为手写条目：把 vendor 仓克隆到项目旁边，在你自己的 `lunar.toml` 里把下面的顶层 `vendor` 条目加在 `[release]` 前面，用 `--features` 和 `--plugins sandbox` 信任它的 URL（这个 vendor 往内核构建里放代码，它的插件在沙箱里读 Rust 源码），再锁定 vendor，取它的插件的 Cargo 依赖：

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

   不写 `tag` 的条目锁在本地克隆的 `main` 上，`lunar vendor update` 会跳过它。

5. 建目录 `profiles/`（`lunar init` 不建），在里面写第一个 profile `gki-android14-6.1.toml`。

   ```toml
   name = "gki-android14-6.1"
   features = [
     "core/hooks",
     "core/info",
   ]
   source = "android14-6.1"
   ```

lunar 从当前目录往上找 `lunar.toml`，也可以用 `--project <目录>` 指定；在 build 仓里运行会报 `project.not_found`。项目的 `lunar.lock` 钉住检查它用的 lunar 提交（`[lunar]`）；`lunar lock --tool` 钉住当前运行的 lunar。

## 安装 lunar

不从检出编译时，也可以用 cargo 安装 lunar：

```sh
cargo install --git https://github.com/Lunation-Studio/lunarkernel_build_oss --locked lunar-cli
```

装好后，在共同的父目录下运行 `lunar init my-project`。其余命令把 build 仓里的二进制路径换成 `lunar`。

要指定提交就加 `--rev <commit>`；cargo 要完整的 40 位提交，不接受短的。装好的 lunar 不读编它的 build 仓里的任何东西，所以装在哪、在哪运行都行。它仍知道自己的提交（构建时嵌入），所以 `lunar lock --tool` 和工具钉检查照常可用。

项目数据都留在项目里（`.lunar/`）。lunar 在项目之外保存的有 `$XDG_DATA_HOME/lunar/installed.toml`（`lunar tool install` 的记录）和它旁边的锁文件 `installed.toml.lock`；`lunar vendor add --global` 另在它们旁边加 `global.toml`、它的锁文件和 `vendors/` 里的 bare 仓，并在 `$XDG_CACHE_HOME/lunar/` 下加全局插件的缓存（[全局插件](../reference/plugins.md#全局插件)）。项目钉的是另一个 lunar 时，`lunar tool install` 把它编进项目，之后项目的命令就运行它（[项目](../reference/project.md#原则)）。

## 跑检查

格式检查需要 Git 仓库，项目根目录也要有 `tombi.toml`；构建要读项目的提交（发布通道模板里的 `{commit}`）。新建的
`my-project` 先初始化 Git，把格式化工具设为使用 TOML 1.1，再提交一次。

```sh
git init
printf '%s\n' '.lunar/' >> .gitignore
printf '%s\n' 'toml-version = "v1.1.0"' > tombi.toml
../lunarkernel_build_oss/target/debug/lunar fmt
git add -A
git commit -m "Start the project"
```

在 `my-project` 里跑所有不需要编内核的检查：

```sh
../lunarkernel_build_oss/target/debug/lunar check --all --offline
```

`--offline` 跳过读取钉住的上游仓库的检查。没有节失败时退出码为 0。

## 编内核

想看一个 profile 的构建会做什么而不真编，加 `--plan`：

```sh
../lunarkernel_build_oss/target/debug/lunar build PROFILE --plan
```

把 *`PROFILE`* 换成 `profiles/` 里的 profile 名，例如 `gki-android14-6.1`。不加 `--plan` 就真的编内核。

`lunar build PROFILE` 构建 `nightly` 发布频道；`--channel <名>` 选 `lunar.toml` `[release] channels` 里的其他频道，由频道模板决定 `uname -r`（[内核版本串（uname -r）](../reference/versions.md#内核版本串uname--r)）；`--day-number <N>` 直接给出这类模板里当天第几次构建 `{n}`，不读发布 tag。

## 查看构建内容

想知道一次构建里有什么，多数问题用 `lunar profile show PROFILE` 和 `lunar explain <特性|符号|模块>` 就能回答；`lunar profile show PROFILE --origin` 还给出每个特性、值和内核命令行参数在板级文件里的行号。完整命令参考见 [cli.md](../cli.md)。

## 接入 AI agent

`lunar mcp` 通过 MCP 把检查命令（`project`、`plan`、`explain`、`profile`、`features`、`device`、`check` 等）提供给 AI agent，
也以 job 方式构建、启动和打包内核。导出快照、清理、信任仓库和锁定的工具在改动任何东西之前先问用户。仅支持 Linux。让它指向配置仓：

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

其他全局选项（如 `--home`、`--runner`）同样写在 `mcp` 之后，会传给服务运行的每条命令。工具、参数和结果的形状见
[spec/mcp.md](../spec/mcp.md)。

## 改工具本身

测试用 `tests/fixtures/project/` 里的测试项目，不用配置仓。在 build 仓里跑下面这些命令：

```sh
cargo build
cargo fmt --all --check
scripts/fmt.sh --check          # 检查 Rust、TOML 和文档
cargo clippy --all-targets -- -D warnings
cargo test                      # 不联网，用 tests/fixtures/ 里的真实上游文件
cargo run -q -p lunar-cli -- --project ../my-project sources check --all
```

运行时目录 `LUNAR_HOME` 默认是项目下的 `.lunar/`，可用 `--home` 或环境变量 `LUNAR_HOME` 修改。CI 用 stable Rust 跑这些检查。
