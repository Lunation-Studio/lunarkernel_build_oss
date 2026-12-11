<!-- Generated from the root README.md. Edit that file instead. -->

<div align="center">

# LunarKernel

### Build chain

**The moon is lovely tonight, and the wind is gentle.**

![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-7aa2f7?style=flat-square&labelColor=2b2d42)
![Status: in development](https://img.shields.io/badge/status-in%20development-e0af68?style=flat-square&labelColor=2b2d42)
![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-dea584?style=flat-square&labelColor=2b2d42&logo=rust&logoColor=white)

[Bilingual · 双语](../../README.md) | [English](README.md) | [简体中文](../zh-CN/README.md)

</div>

> [!NOTE]
> The tool is pre-1.0. The command line, JSON output and error codes follow [the specifications](spec/).

## About

`lunar` is the LunarKernel build tool, written in Rust. It uses one set of configurations to batch-build kernels for GKI branches (android12-5.10 through android17-6.18) and ogki devices. It produces flashable AK3 packages and validates the builds with vendor modules from real devices and with QEMU.

## Quick start

lunar builds your *project* with the features of `lunarkernel_vendor_oss`. Clone both repositories under the same parent, build lunar and use it to create `my-project` beside them.

```sh
git clone https://github.com/Lunation-Studio/lunarkernel_build_oss
git clone https://github.com/Lunation-Studio/lunarkernel_vendor_oss
cd lunarkernel_build_oss
source scripts/env.sh                         # keep caches inside the repository
cargo build                                   # builds target/debug/lunar
target/debug/lunar init ../my-project
cd ../my-project
```

Then name the vendor and add a profile in `my-project`, and run the checks and a build plan there with `../lunarkernel_build_oss/target/debug/lunar`. [Getting started](guide/getting-started.md) walks through each step.

### Install

An installed lunar runs from any directory.

```sh
cargo install --locked lunar-cli \
    --git https://github.com/Lunation-Studio/lunarkernel_build_oss
```

- To install a specific commit, add `--rev <commit>` with the full 40-digit commit.
- An installed lunar runs independently of the checkout it was built from. It records its commit for `lunar lock --tool` and the pin check.

### Where lunar keeps its files

| Path | Contents |
| --- | --- |
| `.lunar/` in the project | The state of the project. |
| `$XDG_DATA_HOME/lunar/installed.toml` | The registry of `lunar tool install`, with its lock file `installed.toml.lock` beside it. |
| `$XDG_CACHE_HOME/lunar/index` | The shared index cache (default `~/.cache/lunar/index`). |

[Projects and lunar.toml](reference/project.md) describes the files of a project.

## Before a pull request

Run `lunar check --all` in the project before you submit a change.

- It checks the vendor tree, every profile and device, the format of the project and the vendor repository, and the pinned upstream commits.
- Text and JSON output report the same findings, and the default text output groups repeated findings. Tools and agents use `--json`.
- It exits with 0 when no section fails. A section that needs a missing tool reports `unavailable`, with a `tool.missing` hint on how to install it. `lunar doctor` lists every development tool.

[CONTRIBUTING.md](../../CONTRIBUTING.md) describes the rest of the workflow, and [STYLE.md](../../STYLE.md) the code and TOML format.

## Directories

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

## Documentation

[docs/README.md](../README.md) indexes every document. Start with these.

| Document | Contents |
| --- | --- |
| [Overview](guide/overview.md) | What lunar builds, how a build runs and how the repositories divide the work. |
| [Getting started](guide/getting-started.md) | Set up the repositories, build lunar and run the first checks and builds. |
| [Reference](reference/) | Project files, feature format, builds, KMI checks, versions, packaging, validation and plugins. |
| [Command reference](cli.md) | Every command and its options. |
| [Specifications](spec/) | Stable contracts: inspection commands and their JSON, error codes, `vendor.toml`, exemption entries, module groups and source trust (`trust.toml`). |
| [Contributing](../../CONTRIBUTING.md) | How to set up, check and submit a change. |
| [Code and configuration format](../../STYLE.md) | Rust, TOML and documentation format rules. |

The maintainers provide `lunar publish` through an unpublished command plugin for their own releases.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | A runtime error, a build failure, or a failure to fetch upstream. |
| 2 | A KMI check failure, including module check failures. |
| 3 | A validation failure. |
| 4 | A configuration or argument error (including incorrect command-line usage), a mismatch between the configuration and the upstream tree, or a failed section of `lunar check --all` ([inspection commands](spec/commands.md)). |

## License

Apache-2.0 ([LICENSE](../../LICENSE)).
