# 写第一个插件

英文原文：[plugins.md](../../en/guide/plugins.md)，两者不一致时以英文版为准。

插件是 lunar 对已完成的构建运行的程序：不必每个构建都做的检查，比如压力测试或基准测试。lunar 通过 `context.json` 把构建交给它，再从 `result.json` 读它的结论。本页写一个插件、运行它，并说明可以改什么。完整参考见[构建链插件](../reference/plugins.md)。

## 创建

在项目（配置仓库）里运行：

```sh
lunar plugin new demo
```

lunar 在 `lunar.toml` 的 `[plugins] paths` 的第一个目录（默认 `plugins/`）里写两个文件：

- `plugins/demo/plugin.toml`，清单：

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

  `name` 必须等于目录名。`permission = "sandbox"` 让入口在没有网络的 bubblewrap 沙箱里运行：构建和插件目录只读，只有运行目录和插件的缓存可写。`timeout` 是入口最多能跑多少秒，超过后 lunar 杀掉它和它启动的所有进程（不写时是 3600）。`[entry] exec` 是要启动的程序，相对插件目录。
- `plugins/demo/run.sh`，入口：一个 shell 脚本，从上下文读构建 ID 和内核 Image，写出带一个检查项的 `result.json`。

现在 `lunar plugin list` 会列出 `demo`，`lunar plugin show demo` 会显示它的清单和入口。

## 运行

插件对 `$LUNAR_HOME/dist/` 里的一个构建运行。传构建 ID，或者传 profile 名，表示它最新的构建：

```sh
lunar build <profile>              # if there is no build yet
lunar plugin run demo <profile>
```

构建里有内核 Image 时插件通过。lunar 打出结果和运行目录 `dist/<build-id>/plugins/demo/<UTC 时间>/`，里面有：

- `context.json`，lunar 告诉插件的内容；
- `run.log`，入口写到 stdout 和 stderr 的全部内容（stderr 也逐行转到你的终端）；
- `result.json`，插件写的结果；
- `run.json`，lunar 记录的内容：权限和入口怎么跑的、退出码、超时、结果是否有效，以及 lunar 的退出码（`outcome`）。

加 `--json` 时，lunar 打出 `{"run": <run.json>, "result": <result.json or null>}`，不再打文本。

## 入口拿到什么

lunar 在运行目录里启动入口，给它：

- stdin 上的上下文，内容和 `context.json` 相同：插件（`name`、`version`、`dir`）、运行（`id`、`dir`、`args`）、构建（`id`、`dist`、`profile`、`source`、`kernel_release`、`version`、`features`、`image`、`config`、`build_json`）、执行器和并行任务数。所有路径都是绝对路径。`lunar schema plugin-context` 打印它的 JSON Schema。不认识的字段要忽略：以后的 lunar 版本可能加字段。
- `LUNAR_PLUGIN_OUT`（运行目录）、`LUNAR_PLUGIN_CONTEXT`（`context.json` 的路径）和 `LUNAR_PLUGIN_CACHE`（lunar 为插件在多次运行之间保留的目录）。
- `lunar plugin run` 里 `--` 之后的参数，接在 `exec` 的固定参数之后：`lunar plugin run demo <BUILD> -- --quick` 传入 `--quick`。

沙箱里的环境只有 `PATH`、`LANG`、上面这些变量，以及 lunar 环境里其他的 `LUNAR_PLUGIN_*` 变量。

## 它写什么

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

`plugin` 和 `build_id` 必须和上下文里的一致。`status` 是 `passed`、`failed` 或 `skipped`；`passed` 没有状态为 `fail` 的检查项，`failed` 至少有一个。结果还可以列出 `metrics`（`name`、`value`、`unit`、`better`）、`artifacts`（运行目录里要保留的文件，比如报告）和 `notes`。`lunar schema plugin-result` 打印它的 JSON Schema。

退出码必须和结果一致：

| 退出码 | 含义 | lunar 的退出码 |
| --- | --- | --- |
| 0 | `status` 是 `passed` 或 `skipped`。 | 0 |
| 3 | `status` 是 `failed`。 | 3 |
| 4 | 插件无法使用它的参数或上下文；不要求结果。在 stderr 上说明原因。 | 4 |
| 其他 | 出错。 | 1 |

除此之外，结果缺失或无效、退出码和 `status` 不符、崩溃或超时，都会让 lunar 以 1 退出，`run.json` 的 `error` 说明原因。退出码 4 不需要结果。

## 改成你自己的

- 用 `jq` 或 Python 的 `json` 模块读上下文。
- 选插件需要的权限。`network` 是带宿主网络的沙箱。`host` 以你的用户在宿主上运行入口，不隔离；插件要用 `adb` 连真机，或者回调 lunar（比如 `lunar qemu run`，用上下文里 `lunar.argv_prefix` 的命令行），就需要它。
- 把 `timeout` 设得比你预期的最长运行时间更大。超时时 lunar 不打招呼就杀掉插件，所以改动设备的插件没有机会撤销它的改动。
- 把下载的文件或其他数据放在 `LUNAR_PLUGIN_CACHE` 里，在多次运行之间保留。
- 用 schema 检查你的文件：`lunar schema plugin`、`lunar schema plugin-context` 和 `lunar schema plugin-result` 会打印它们，build 仓的 `docs/en/spec/` 里有副本。JSON Schema 校验器可以检查 `result.json`，支持 JSON Schema 的 TOML 编辑器可以检查 `plugin.toml`。

## 用 Rust 写

```sh
lunar plugin new demo-rs --rust
cargo build --release --manifest-path plugins/demo-rs/Cargo.toml --target-dir plugins/demo-rs/target
lunar plugin run demo-rs <BUILD>
```

Rust 模板是一个 Cargo 包，用 `lunar-plugin-api` crate 的协议类型（`Context`、`PluginResult`、`Check` 和退出码）。Cargo 从 build 仓取这个 crate。入口是 `cargo build --release` 生成的二进制，即插件目录里的 `target/release/demo-rs`（`CARGO_TARGET_DIR` 或 Cargo 配置指向别的目录时，`--target-dir` 让它仍在这里）。每次改动后要重新构建。模板的 `.gitignore` 忽略 `target/`。把 `Cargo.lock` 和插件一起提交。

## 分享

项目 `plugins/` 里的插件是项目自己的。要和其他项目分享，把它放进 vendor（`vendor.toml` 的 `plugins`）。只带插件的仓库是没有特性的 vendor：它的 `vendor.toml` 不写 `namespace`，`lunar.toml` 的 `vendor` 里列出它、不写 `ref`。两种都由 `lunar vendor lock` 把插件锁进 `lunar.lock`，`trust.toml` 限定它的权限。vendor 的插件还可以有 `cargo` 入口，由 lunar 用插件自己的 `Cargo.toml` 和 `Cargo.lock` 构建。两者见[构建链插件](../reference/plugins.md)。
