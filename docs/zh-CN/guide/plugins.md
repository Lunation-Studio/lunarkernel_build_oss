# 编写你的第一个插件

英文原文：[plugins.md](../../en/guide/plugins.md)，两者不一致时以英文版为准。

插件是 lunar 在构建完成之后运行的程序，适合放那些不必每次构建都跑的检查，比如压力测试或基准测试。lunar 通过 `context.json` 把构建交给插件，再从 `result.json` 读取它的结论。这一篇先创建一个插件并运行它，再讲怎么改成你自己的。完整参考见[构建链插件](../reference/plugins.md)。

## 创建插件

在项目（配置仓库）里运行：

```sh
lunar plugin new demo
```

lunar 会在 `lunar.toml` 中 `[plugins] paths` 的第一个目录（默认是 `plugins/`）下生成两个文件：

- `plugins/demo/plugin.toml` 是清单：

  ```toml
  name = "demo"
  description = "A first plugin: check that the build has a kernel Image"
  permission = "sandbox"
  schema = 1
  timeout = 600
  version = "0.1.0"

  [entry]
  exec = ["run.sh"]
  ```

  `name` 必须和目录名相同。`permission = "sandbox"` 表示入口在没有网络的 bubblewrap 沙箱里运行，构建和插件目录只读，只有运行目录和插件的缓存可写。`timeout` 是入口最多能运行的秒数，超时后 lunar 会结束它和它启动的所有进程（不写时是 3600）。`[entry] exec` 是要启动的程序，路径相对于插件目录。
- `plugins/demo/run.sh` 是入口，一个 shell 脚本：从上下文读出构建 ID 和内核 Image，写出只有一个检查项的 `result.json`。

这时 `lunar plugin list` 就能列出 `demo`，`lunar plugin show demo` 会显示它的清单和入口。

## 运行插件

插件针对 `$LUNAR_HOME/dist/` 里的某个构建运行。可以传构建 ID，也可以传 profile 名，表示这个 profile 最新的一次构建：

```sh
lunar build <profile>              # if there is no build yet
lunar plugin run demo <profile>
```

构建里有内核 Image，插件就通过。lunar 会打印结果和运行目录 `dist/<build-id>/plugins/demo/<UTC 时间>/`，目录里有：

- `context.json`：lunar 交给插件的内容；
- `run.log`：入口写到 stdout 和 stderr 的所有输出（stderr 也会逐行转到你的终端）；
- `result.json`：插件写出的结果；
- `run.json`：lunar 自己的记录，包括权限、入口是怎么运行的、退出码、是否超时、结果是否有效，以及 lunar 的退出码（`outcome`）。

加上 `--json` 时，lunar 不再打印文本，改为输出 `{"run": <run.json>, "result": <result.json or null>}`。

## 入口能拿到什么

lunar 在运行目录里启动入口，并提供：

- 从 stdin 传入的上下文，和 `context.json` 的内容相同：插件（`name`、`version`、`dir`）、本次运行（`id`、`dir`、`args`）、构建（`id`、`dist`、`profile`、`source`、`kernel_release`、`version`、`features`、`image`、`config`、`build_json`）、执行器和并行任务数。所有路径都是绝对路径。`lunar schema plugin-context` 会打印它的 JSON Schema。遇到不认识的字段直接忽略，以后的 lunar 版本可能会加字段。
- 环境变量 `LUNAR_PLUGIN_OUT`（运行目录）、`LUNAR_PLUGIN_CONTEXT`（`context.json` 的路径）和 `LUNAR_PLUGIN_CACHE`（lunar 为插件保留的目录，多次运行之间不会清空）。
- `lunar plugin run` 命令里 `--` 后面的参数，接在 `exec` 的固定参数后面：`lunar plugin run demo <BUILD> -- --quick` 会把 `--quick` 传给入口。

沙箱里的环境变量只有 `PATH`、`LANG`、上面这几个，以及 lunar 环境里其他的 `LUNAR_PLUGIN_*` 变量。

## 插件要写出什么

入口把 `result.json` 写进运行目录，然后退出：

```json
{
  "schema_version": 1,
  "plugin": "demo",
  "build_id": "gki-android16-6.12-nightly.2026-12-04-20261204T010203",
  "status": "passed",
  "summary": "kernel Image present",
  "checks": [
    { "name": "build.image", "status": "pass", "expected": "present", "actual": "present" }
  ]
}
```

`plugin` 和 `build_id` 必须和上下文里的一致。`status` 可以是 `passed`、`failed` 或 `skipped`：`passed` 时不能有状态为 `fail` 的检查项，`failed` 时至少要有一个。结果里还可以写 `metrics`（`name`、`value`、`unit`、`better`）、`artifacts`（运行目录里需要保留的文件，比如报告）和 `notes`。`lunar schema plugin-result` 会打印它的 JSON Schema。

退出码要和结果对得上：

| 退出码 | 含义 | lunar 的退出码 |
| --- | --- | --- |
| 0 | `status` 是 `passed` 或 `skipped`。 | 0 |
| 3 | `status` 是 `failed`。 | 3 |
| 4 | 插件无法使用它的参数或上下文；不要求结果。在 stderr 上说明原因。 | 4 |
| 其他 | 出错。 | 1 |

另外，结果缺失或无效、退出码和 `status` 对不上、程序崩溃或超时，lunar 都会以 1 退出，原因写在 `run.json` 的 `error` 里。退出码为 4 时不需要结果。

## 改成你自己的插件

- 读上下文可以用 `jq` 或 Python 的 `json` 模块。
- 按插件的需要选权限。`network` 是能访问宿主网络的沙箱。`host` 以你的用户身份直接在宿主上运行入口，没有隔离；插件要用 `adb` 连接真机，或者要回头调用 lunar（比如 `lunar qemu run`，命令行用上下文里的 `lunar.argv_prefix`）时才需要它。
- `timeout` 要比你预计的最长运行时间更长。超时时 lunar 直接结束插件，不会先通知它，所以修改了设备的插件没有机会撤销改动。
- 下载的文件和其他数据放在 `LUNAR_PLUGIN_CACHE` 里，多次运行之间会保留。
- 用 schema 检查你的文件：`lunar schema plugin`、`lunar schema plugin-context` 和 `lunar schema plugin-result` 会打印它们，build 仓的 `docs/en/spec/` 里也有一份。JSON Schema 校验器可以检查 `result.json`，支持 JSON Schema 的 TOML 编辑器可以检查 `plugin.toml`。

## 用 Rust 编写

```sh
lunar plugin new demo-rs --rust
cargo build --release --manifest-path plugins/demo-rs/Cargo.toml --target-dir plugins/demo-rs/target
lunar plugin run demo-rs <BUILD>
```

Rust 模板是一个 Cargo 包，使用 `lunar-plugin-api` crate 里的协议类型（`Context`、`PluginResult`、`Check` 和退出码）。Cargo 会从 build 仓拉取这个 crate。入口是 `cargo build --release` 编出来的二进制，也就是插件目录里的 `target/release/demo-rs`（`CARGO_TARGET_DIR` 或 Cargo 配置指向别的目录时，`--target-dir` 保证它仍然在这里）。每次改完都要重新编译。模板的 `.gitignore` 已经忽略了 `target/`。`Cargo.lock` 要和插件一起提交。

## 分享插件

项目 `plugins/` 目录下的插件只属于这个项目。想给其他项目用，就把它放进 vendor（写在 `vendor.toml` 的 `plugins` 里）。只放插件的仓库就是一个没有特性的 vendor：它的 `vendor.toml` 不写 `namespace`，在 `lunar.toml` 的 `vendor` 里列出它时也不写 `ref`。这两种做法都由 `lunar vendor lock` 把插件锁进 `lunar.lock`，由 `trust.toml` 限定它的权限。vendor 里的插件还可以用 `cargo` 入口，lunar 会用插件自己的 `Cargo.toml` 和 `Cargo.lock` 来编译。这两种做法的细节见[构建链插件](../reference/plugins.md)。
