# Documentation · 文档

The documents of the build repository, in reading order.<br>
<sub>build 仓的文档，按阅读顺序排列。</sub>

## Guide · 指南

- [Overview](en/guide/overview.md): what lunar builds, how a build runs and how the repositories divide the work.<br>
  <sub>[概览](zh-CN/guide/overview.md)：lunar 能构建什么、一次构建是怎么跑完的，以及几个仓库各管什么。</sub>
- [Getting started](en/guide/getting-started.md): set up the repositories, build lunar and run the first checks and builds.<br>
  <sub>[快速上手](zh-CN/guide/getting-started.md)：准备好仓库，编译 lunar，跑通第一次检查和构建。</sub>
- [Writing your first plugin](en/guide/plugins.md): a check that runs on a finished build, from `lunar plugin new` to `result.json`.<br>
  <sub>[编写你的第一个插件](zh-CN/guide/plugins.md)：给已完成的构建加一项检查，从 `lunar plugin new` 一直讲到 `result.json`。</sub>

## Reference · 参考

- [Projects and lunar.toml](en/reference/project.md)<br>
  <sub>[项目与 lunar.toml](zh-CN/reference/project.md)</sub>
- [Kernel sources and toolchains](en/reference/sources.md)<br>
  <sub>[内核源码与工具链](zh-CN/reference/sources.md)</sub>
- [Profiles](en/reference/profiles.md)<br>
  <sub>[Profile](zh-CN/reference/profiles.md)</sub>
- [Board layers](en/reference/boards.md)<br>
  <sub>[板级分层](zh-CN/reference/boards.md)</sub>
- [Feature format](en/reference/features.md)<br>
  <sub>[特性格式](zh-CN/reference/features.md)</sub>
- [Build](en/reference/build.md)<br>
  <sub>[构建](zh-CN/reference/build.md)</sub>
- [KMI checks](en/reference/kmi.md)<br>
  <sub>[KMI 检查](zh-CN/reference/kmi.md)</sub>
- [Versions](en/reference/versions.md)<br>
  <sub>[版本](zh-CN/reference/versions.md)</sub>
- [AnyKernel3 packaging](en/reference/packaging.md)<br>
  <sub>[AnyKernel3 打包](zh-CN/reference/packaging.md)</sub>
- [Validation](en/reference/validation.md)<br>
  <sub>[验证](zh-CN/reference/validation.md)</sub>
- [Build pipeline plugins](en/reference/plugins.md)<br>
  <sub>[构建链插件](zh-CN/reference/plugins.md)</sub>
- [Command reference](en/cli.md)<br>
  <sub>[命令参考](zh-CN/cli.md)</sub>

## Specifications · 规范

The stable contracts. Keep them true when you change behavior.<br>
<sub>这些约定保持稳定，改动行为时要同步更新它们。</sub>

- [Inspection commands](en/spec/commands.md): `build --plan`, `explain`, `doctor`, `check --all` and their JSON.<br>
  <sub>[查询类命令](zh-CN/spec/commands.md)：`build --plan`、`explain`、`doctor`、`check --all` 以及它们的 JSON 输出。</sub>
- [Error codes](en/spec/errors.md)<br>
  <sub>[错误码](zh-CN/spec/errors.md)</sub>
- [Index repositories](en/spec/index.md): `index.toml`, `vendors/`, `derived/`, `lunar index check` and `bless` ([index.toml schema](en/spec/index.schema.json), [entry schema](en/spec/index-entry.schema.json)).<br>
  <sub>[索引仓库](zh-CN/spec/index.md)：`index.toml`、`vendors/`、`derived/`，以及 `lunar index check` 和 `bless`（[index.toml 的 schema](en/spec/index.schema.json)、[条目的 schema](en/spec/index-entry.schema.json)）。</sub>
- [MCP server](en/spec/mcp.md): `lunar mcp`, its tools and the shape of their results.<br>
  <sub>[MCP 服务](zh-CN/spec/mcp.md)：`lunar mcp`、它提供的工具，以及工具返回结果的格式。</sub>
- [Vendor repositories](en/spec/vendor.md): the vendor list and `vendor.toml` ([JSON Schema](en/spec/vendor.schema.json)).<br>
  <sub>[vendor 仓库](zh-CN/spec/vendor.md)：vendor 列表和 `vendor.toml`（[JSON Schema](en/spec/vendor.schema.json)）。</sub>
- Plugin files: JSON Schemas of [plugin.toml](en/spec/plugin.schema.json), [context.json](en/spec/plugin-context.schema.json) and [result.json](en/spec/plugin-result.schema.json) ([Build pipeline plugins](en/reference/plugins.md)).<br>
  <sub>插件文件：[plugin.toml](en/spec/plugin.schema.json)、[context.json](en/spec/plugin-context.schema.json) 和 [result.json](en/spec/plugin-result.schema.json) 的 JSON Schema（[构建链插件](zh-CN/reference/plugins.md)）。</sub>
- [Exemption entries](en/spec/allow.md)<br>
  <sub>[豁免条目](zh-CN/spec/allow.md)</sub>
- [Module groups of source repositories](en/spec/group.md)<br>
  <sub>[源码仓的模块组](zh-CN/spec/group.md)</sub>
- The maintainers provide `lunar publish` through an unpublished command plugin for their own releases.<br>
  <sub>`lunar publish` 由维护者自用的命令插件提供，这个插件不公开。</sub>
- [Source trust](en/spec/trust.md): `trust.toml`, when lunar checks it, and `from` in `lunar.lock`.<br>
  <sub>[来源信任](zh-CN/spec/trust.md)：`trust.toml`、lunar 什么时候检查它，以及 `lunar.lock` 里的 `from`。</sub>
- [Device data repositories](en/spec/devices.md): `devices` in `lunar.toml`, the repository format, `lunar devices` and the stock status of a build.<br>
  <sub>[机型数据仓](zh-CN/spec/devices.md)：`lunar.toml` 的 `devices`、仓库格式、`lunar devices` 和构建的原厂模块检查状态。</sub>

## Contributing · 参与贡献

- [Contributing](../CONTRIBUTING.md)<br>
  <sub>[参与贡献](../CONTRIBUTING.md)（英文）</sub>
- [Code and configuration format](../STYLE.md)<br>
  <sub>[代码与配置格式](../STYLE.md)（英文）</sub>
- [Code structure](en/contributing/architecture.md)<br>
  <sub>[代码结构](zh-CN/contributing/architecture.md)</sub>
- [lunar-style](../crates/style/README.md): the TOML style checker.<br>
  <sub>[lunar-style](../crates/style/README.md)：TOML 风格检查工具。</sub>
