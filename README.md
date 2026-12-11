<div align="center">

# LunarKernel

### Build chain · 构建链

**The moon is lovely tonight, and the wind is gentle.**<br>
<sub>今夜月色真美，风也温柔</sub>

![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-7aa2f7?style=flat-square&labelColor=2b2d42)
![Status: in development](https://img.shields.io/badge/status-in%20development-e0af68?style=flat-square&labelColor=2b2d42)
![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-dea584?style=flat-square&labelColor=2b2d42&logo=rust&logoColor=white)

[Bilingual · 双语](README.md) | [English](docs/en/README.md) | [简体中文](docs/zh-CN/README.md)

</div>

> [!NOTE]
> The tool is pre-1.0. The command line, JSON output and error codes follow [the specifications](docs/en/spec/).<br>
> <sub>工具的版本低于 1.0。命令行、JSON 输出和错误码以[规范](docs/zh-CN/spec/)为准。</sub>

## About · 简介

`lunar` is the LunarKernel build tool, written in Rust. It uses one set of configurations to batch-build kernels for GKI branches (android12-5.10 through android17-6.18) and ogki devices. It produces flashable AK3 packages and validates the builds with vendor modules from real devices and with QEMU.<br>
<sub>`lunar` 是 LunarKernel 的构建工具，用 Rust 写成。它用同一套配置批量构建各 GKI 分支（android12-5.10 到 android17-6.18）和 ogki 机型的内核，输出 AK3 刷机包，并用真机厂商模块和 QEMU 验证构建结果。</sub>

## Quick start · 快速开始

lunar builds your *project* with the features of `lunarkernel_vendor_oss`. Clone both repositories under the same parent, build lunar and use it to create `my-project` beside them.<br>
<sub>lunar 用 `lunarkernel_vendor_oss` 的特性构建你自己的*项目*。把两个仓库克隆到同一个父目录，编出 lunar，再用它在旁边创建 `my-project`。</sub>

```sh
git clone https://github.com/Lunation-Studio/lunarkernel_build_oss
git clone https://github.com/Lunation-Studio/lunarkernel_vendor_oss
cd lunarkernel_build_oss
source scripts/env.sh                         # keep caches inside the repository
cargo build                                   # builds target/debug/lunar
target/debug/lunar init ../my-project
cd ../my-project
```

Then name the vendor and add a profile in `my-project`, and run the checks and a build plan there with `../lunarkernel_build_oss/target/debug/lunar`. [Getting started](docs/en/guide/getting-started.md) walks through each step.<br>
<sub>然后在 `my-project` 里写上 vendor、加一个 profile，在那里用 `../lunarkernel_build_oss/target/debug/lunar` 跑检查、看构建计划。每一步见[上手](docs/zh-CN/guide/getting-started.md)。</sub>

### Install · 安装

An installed lunar runs from any directory.<br>
<sub>装好的 lunar 在任何目录都能运行。</sub>

```sh
cargo install --locked lunar-cli \
    --git https://github.com/Lunation-Studio/lunarkernel_build_oss
```

- To install a specific commit, add `--rev <commit>` with the full 40-digit commit.<br>
  <sub>要装指定提交就加 `--rev <commit>`，提交要写完整的 40 位。</sub>
- An installed lunar runs independently of the checkout it was built from. It records its commit for `lunar lock --tool` and the pin check.<br>
  <sub>装好的 lunar 独立于构建它的检出目录，并记有自己的提交，供 `lunar lock --tool` 和工具钉检查使用。</sub>

### Where lunar keeps its files · 文件位置

| Path<br><sub>路径</sub> | Contents<br><sub>内容</sub> |
| --- | --- |
| `.lunar/` in the project<br><sub>项目里的 `.lunar/`</sub> | The state of the project.<br><sub>项目的本地状态。</sub> |
| `$XDG_DATA_HOME/lunar/installed.toml` | The registry of `lunar tool install`, with its lock file `installed.toml.lock` beside it.<br><sub>`lunar tool install` 的记录，锁文件 `installed.toml.lock` 在它旁边。</sub> |
| `$XDG_CACHE_HOME/lunar/index` | The shared index cache (default `~/.cache/lunar/index`).<br><sub>共享索引缓存（默认 `~/.cache/lunar/index`）。</sub> |

[Projects and lunar.toml](docs/en/reference/project.md) describes the files of a project.<br>
<sub>项目里的文件见[项目与 lunar.toml](docs/zh-CN/reference/project.md)。</sub>

## Before a pull request · 提 PR 之前

Run `lunar check --all` in the project before you submit a change.<br>
<sub>提交改动前，在项目里跑 `lunar check --all`。</sub>

- It checks the vendor tree, every profile and device, the format of the project and the vendor repository, and the pinned upstream commits.<br>
  <sub>它检查 vendor 树、每个 profile 和设备、项目和 vendor 仓库的格式，以及钉住的上游提交。</sub>
- Text and JSON output report the same findings, and the default text output groups repeated findings. Tools and agents use `--json`.<br>
  <sub>文本和 JSON 报告相同的问题，默认的文本输出会合并重复问题。工具和 agent 用 `--json`。</sub>
- It exits with 0 when no section fails. A section that needs a missing tool reports `unavailable`, with a `tool.missing` hint on how to install it. `lunar doctor` lists every development tool.<br>
  <sub>没有节失败时退出码为 0。某节缺工具时报 `unavailable`，并附 `tool.missing` 安装提示。全部开发工具见 `lunar doctor`。</sub>

[CONTRIBUTING.md](CONTRIBUTING.md) describes the rest of the workflow, and [STYLE.md](STYLE.md) the code and TOML format.<br>
<sub>其余流程见 [CONTRIBUTING.zh-CN.md](CONTRIBUTING.zh-CN.md)，代码和 TOML 格式见 [STYLE.zh-CN.md](STYLE.zh-CN.md)。</sub>

## Directories · 目录

```
crates/core/          Configuration, checks, builds, KMI and module checks, runners
crates/cli/           Command-line frontend: the lunar binary
crates/mcp/           MCP server behind `lunar mcp`
crates/plugin-api/    Plugin protocol types, shared by the core and Rust plugins
crates/style/         TOML style checker and fixer (lunar-style), used by fmt.sh
templates/project/    Files of a new project, compiled in for `lunar init`
assets/               Compiled-in run-time files: build image, QEMU init, wrappers
scripts/              fmt.sh, check-doc-lang.py and other development scripts
tests/fixtures/       Test data and the fixture project (see its README.md)
docs/                 Documentation, in docs/en/ and docs/zh-CN/
```

## Documentation · 文档

[docs/README.md](docs/README.md) indexes every document. Start with these.<br>
<sub>全部文档的索引见 [docs/README.md](docs/README.md)。可以先读下面几份。</sub>

| Document<br><sub>文档</sub> | Contents<br><sub>内容</sub> |
| --- | --- |
| [Overview](docs/en/guide/overview.md)<br><sub>[概览](docs/zh-CN/guide/overview.md)</sub> | What lunar builds, how a build runs and how the repositories divide the work.<br><sub>lunar 构建什么、一次构建怎么走、各仓库怎么分工。</sub> |
| [Getting started](docs/en/guide/getting-started.md)<br><sub>[上手](docs/zh-CN/guide/getting-started.md)</sub> | Set up the repositories, build lunar and run the first checks and builds.<br><sub>准备仓库、编出 lunar，跑第一次检查和构建。</sub> |
| [Reference](docs/en/reference/)<br><sub>[参考](docs/zh-CN/reference/)</sub> | Project files, feature format, builds, KMI checks, versions, packaging, validation and plugins.<br><sub>项目文件、特性格式、构建、KMI 检查、版本、打包、验证和插件。</sub> |
| [Command reference](docs/en/cli.md)<br><sub>[命令参考](docs/zh-CN/cli.md)</sub> | Every command and its options.<br><sub>全部命令及选项。</sub> |
| [Specifications](docs/en/spec/)<br><sub>[规范](docs/zh-CN/spec/)</sub> | Stable contracts: inspection commands and their JSON, error codes, `vendor.toml`, exemption entries, module groups and source trust (`trust.toml`).<br><sub>稳定契约：查询类命令及其 JSON、错误码、`vendor.toml`、豁免条目、模块组和来源信任（`trust.toml`）。</sub> |
| [Contributing](CONTRIBUTING.md)<br><sub>[参与贡献](CONTRIBUTING.zh-CN.md)</sub> | How to set up, check and submit a change.<br><sub>怎么准备环境、检查和提交改动。</sub> |
| [Code and configuration format](STYLE.md)<br><sub>[代码与配置格式](STYLE.zh-CN.md)</sub> | Rust, TOML and documentation format rules.<br><sub>Rust、TOML 和文档的格式规则。</sub> |

The maintainers provide `lunar publish` through an unpublished command plugin for their own releases.<br>
<sub>`lunar publish` 由维护者自用的命令插件提供，这个插件不公开。</sub>

## Exit codes · 退出码

| Code<br><sub>退出码</sub> | Meaning<br><sub>含义</sub> |
| --- | --- |
| 0 | Success.<br><sub>成功。</sub> |
| 1 | A runtime error, a build failure, or a failure to fetch upstream.<br><sub>运行错误、构建失败或上游取不到。</sub> |
| 2 | A KMI check failure, including module check failures.<br><sub>KMI 检查失败（含模块检查失败）。</sub> |
| 3 | A validation failure.<br><sub>验证失败。</sub> |
| 4 | A configuration or argument error (including incorrect command-line usage), a mismatch between the configuration and the upstream tree, or a failed section of `lunar check --all` ([inspection commands](docs/en/spec/commands.md)).<br><sub>配置或参数错误（含命令行用法错误）、配置与上游树不一致，或 `lunar check --all` 有节失败（[查询类命令](docs/zh-CN/spec/commands.md)）。</sub> |

## License · 许可证

Apache-2.0 ([LICENSE](LICENSE)).
