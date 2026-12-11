# 参与贡献

英文原文：[CONTRIBUTING.md](CONTRIBUTING.md)，两者不一致时以英文版为准。

感谢你帮 LunarKernel 出力。本仓库是构建工具 `lunar`；内核侧特性在 vendor 仓库里，那边有自己的 CONTRIBUTING.md。

## 搭环境

1. 装 stable Rust（1.89 及以上，带 rustfmt 和 clippy）、Python 3.11 及以上、tombi 1.11.2
   （`pipx install tombi==1.11.2`）。用容器 runner 编内核要 podman（`--runner host` 直接在本机编）；启动检查要
   QEMU。插件沙箱和它的测试要 bubblewrap（`bwrap`）。
2. 把本仓库和 vendor 仓库 `lunarkernel_vendor_oss` 克隆在同一个目录下，和 lunar 构建的项目（这里是
   `../my-project`）放在一起。项目的 `lunar.toml` 写明 vendor 树的位置，例如 `../lunarkernel_vendor_oss`；
   `lunar init` 能写出一个新项目（[新建项目](docs/zh-CN/reference/project.md#新建项目)）。
3. 在本仓库里：

   ```sh
   source scripts/env.sh
   cargo build
   ./target/debug/lunar --project ../my-project doctor
   ```

   `lunar doctor` 会列出缺什么、怎么装。

## 改代码

- 先读 [STYLE.zh-CN.md](STYLE.zh-CN.md)，新代码从一开始就照它写。
- 一个 PR 一个主题；功能改动和清理分成不同的提交。
- 改了行为，同一个 PR 里更新描述它的文档：契约在 [docs/zh-CN/spec/](docs/zh-CN/spec/)，命令在
  [docs/zh-CN/cli.md](docs/zh-CN/cli.md)，改了哪份英文文档就同步它的中文副本（`docs/en/` 下文档的中文副本在 `docs/zh-CN/`，其他地方是 `X.zh-CN.md`）。README.md 一份里写中英两种语言。
  根目录 README.md 在 `docs/en/`、`docs/zh-CN/` 下的单语版由 `scripts/fmt.sh` 重写。
- 提交信息用英文：标题 `<模块>: <做了什么>`，正文写为什么。

改下面这些之前，先开 issue 商量做法：

- 内核的行为；
- 命令行选项、JSON 输出、错误码或文件格式；
- 签名或其他安全相关行为；
- KMI；
- 依赖或工具版本；
- CI 或检查脚本；
- 放宽检查的豁免：`allow/` 里新增或改成永久的条目、推迟到期日、调高预算（见 [docs/zh-CN/spec/allow.md](docs/zh-CN/spec/allow.md)）。

## 检查

```sh
scripts/fmt.sh                              # 排版 Rust 和 TOML
cargo clippy --all-targets -- -D warnings
cargo test                                  # 用 tests/fixtures/project/ 里的测试项目
./target/debug/lunar --project ../my-project check --all   # 所有不需要编内核的检查
```

`lunar check --all` 最后一行必须是 `check --all: pass`。标 `unavailable` 的节没跑，通常是缺工具
（输出会说缺哪个、怎么装）。有些检查要用只有维护者才有的数据：`pins` 节要读私有源码仓（没有就加
`--offline`），`verify static --modules` 和 `verify qemu --modules` 要真机的原厂模块集。改了内核的构建方式，还要对受影响的 profile 跑一次 `lunar build <profile>`。

插件沙箱的测试（`crates/cli/tests/plugins.rs`）要 bubblewrap，没有就失败。`LUNAR_TEST_SKIP_SANDBOX=1`
跳过它们；设了就在报告里写明。CI 的测试任务会装 bubblewrap，并用[插件参考](docs/zh-CN/reference/plugins.md)里的 AppArmor 配置只给 bwrap 放开用户命名空间。

## 提交

推一个分支、开 PR。模板要你写：改了什么、为什么，`lunar check --all` 的输出，以及「未跑」清单：
没跑的每一项检查和原因。漏写比没跑更糟。

CI 在 PR 标为可审（ready for review）后才跑，草稿 PR 不跑，草稿期间请自己跑上面的检查。标为可审后，
等 CI 通过再合并。main 有变动时 CI 每晚在 main 上跑一次，也可以在 Actions 页手动触发。项目检查（`lunar check --all` 和 profile 计划）在配置仓库的 CI 里跑。
