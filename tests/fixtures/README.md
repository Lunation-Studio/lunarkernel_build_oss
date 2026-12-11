# Test fixtures · 测试夹具

Tests read these unmodified upstream files without accessing the network. The files are
from 2026-10-24 (KST). `FixtureFetcher::for_sources` (crates/core/src/infra/remote.rs) maps them back to
the repositories and refs named in `sources/*.toml`:<br>
<sub>这些上游文件未经修改，于 2026-10-24（KST）一次性拉取，测试直接读这些文件，不访问网络。`FixtureFetcher::for_sources`（crates/core/src/infra/remote.rs）将这些文件映射回`sources/*.toml` 中指定的仓库和引用。对应关系如下。</sub>

- `<source-id>/<path>`: files of the kernel tree, path relative to `layout.kernel_dir`.<br>
  <sub>`<source-id>/<path>` 是内核源码树中的文件，路径相对于 `layout.kernel_dir`。</sub>
- `manifests/<branch>.xml`: `default.xml` of https://android.googlesource.com/kernel/manifest for the `[toolchain].manifest` branch of each ACK source.<br>
  <sub>`manifests/<branch>.xml` 是 https://android.googlesource.com/kernel/manifest 中每个 ACK 源的 `[toolchain].manifest` 分支下的 `default.xml`。</sub>
- `manifests/oneplus_12_b.xml`: the `repo.file` of the OnePlus manifest source.<br>
  <sub>`manifests/oneplus_12_b.xml` 是一加清单源的 `repo.file`。</sub>

Every `<source-id>/Makefile` is truncated to its first 10 lines (enough for VERSION,
PATCHLEVEL and SUBLEVEL). All other files are complete.<br>
<sub>每个 `<source-id>/Makefile` 仅保留前 10 行（足以读取 VERSION、PATCHLEVEL 和 SUBLEVEL）。其余文件均为完整文件。</sub>

## ACK sources · ACK 源

URL pattern (gitiles, response is base64):
`https://android.googlesource.com/kernel/common/+/refs/heads/<branch>/<path>?format=TEXT`<br>
<sub>gitiles 的 URL 格式如下（响应采用 base64 编码）。`https://android.googlesource.com/kernel/common/+/refs/heads/<branch>/<path>?format=TEXT`</sub>

| fixture dir<br><sub>夹具目录</sub> | branch<br><sub>分支</sub> | head commit at fetch time<br><sub>拉取时的分支头提交</sub> | files<br><sub>文件</sub> |
| --- | --- | --- | --- |
| android12-5.10 | android12-5.10 | 8b1cb4277c47f6fae97cd221129bd6eebc964a16 | build.config.common, gki_defconfig, Makefile |
| android13-5.15 | android13-5.15 | 77eff39ff58e94b3455e29e5b05422d06b6e4a49 | build.config.constants, build.config.common, gki_defconfig, Makefile |
| android14-6.1 | android14-6.1 | 09f3b59c734428cf65974adb9ddea8c93d8b619b | build.config.constants, build.config.common, gki_defconfig, Makefile |
| android15-6.6 | android15-6.6 | 60cf931c5a95dacbbd86483d5d0978e80a756ccd | build.config.constants, build.config.common, gki_defconfig, Makefile |
| android16-6.12 | android16-6.12 | e64d278d669fa423e1337ad06c6672336c13bea9 | build.config.constants, gki_defconfig, Makefile |
| android17-6.18 | android17-6.18 | 1c132d615b94090d2788af4407b21c6d319731e2 | bazel/constants.scl, gki_defconfig, Makefile |

`gki_defconfig` is `arch/arm64/configs/gki_defconfig`.<br>
<sub>`gki_defconfig` 即 `arch/arm64/configs/gki_defconfig`。</sub>

### Top-level build files (`<source-id>/top/`) · 顶层构建文件（`<source-id>/top/`）

Unmodified `Kbuild`, `Kconfig` and the complete top-level `Makefile` of each ACK branch head, fetched on
2026-10-24 (KST) with the same gitiles URL pattern (`.../+/refs/heads/<branch>/<file>?format=TEXT`). They
are used by `crates/core/tests/integrate.rs` to test where `lunar/` is hooked into the build
(`Kbuild` `obj-y += kernel/` on 6.1 and later, `core-y += kernel/ ...` in the `Makefile` on 5.10 and 5.15).
The files were verified byte-for-byte against these commits (the branch heads when they were fetched):<br>
<sub>每个 ACK 分支头均保留未经修改的 `Kbuild`、`Kconfig` 和完整的顶层 `Makefile`。这些文件于 2026-10-24（KST）按相同的 gitiles URL 格式（`.../+/refs/heads/<branch>/<file>?format=TEXT`）拉取。`crates/core/tests/integrate.rs` 用这些文件测试 `lunar/` 接入构建的位置（6.1 及更高版本中为 `Kbuild` 的 `obj-y += kernel/`，5.10 和 5.15 中为 `Makefile` 的 `core-y += kernel/ ...`）。这些文件已与下列提交（拉取时的分支头）逐字节比对，确认完全一致。</sub>

| fixture dir<br><sub>夹具目录</sub> | commit<br><sub>提交</sub> |
| --- | --- |
| android12-5.10/top | 8b1cb4277c47f6fae97cd221129bd6eebc964a16 |
| android13-5.15/top | 6373c341601fe19623b34aa28d3591699dd818c7 |
| android14-6.1/top | 04566490b5187559db9638d73aefbd9fa9e953bd |
| android15-6.6/top | 745990bb615d19fb450877b6eb7050f085318f42 |
| android16-6.12/top | 32521e28daaacb02caff14090988d91503e61978 |
| android17-6.18/top | 533c1b80b8a9556fea6728bd85fa3a276bccbd15 |

## Kernel manifests · 内核清单

URL pattern: `https://android.googlesource.com/kernel/manifest/+/refs/heads/<branch>/default.xml?format=TEXT`<br>
<sub>URL 格式为 `https://android.googlesource.com/kernel/manifest/+/refs/heads/<branch>/default.xml?format=TEXT`。</sub>

| fixture<br><sub>夹具</sub> | branch<br><sub>分支</sub> | head commit at fetch time<br><sub>拉取时的分支头提交</sub> |
| --- | --- | --- |
| manifests/common-android12-5.10.xml | common-android12-5.10 | d49bde80eee9eaa27ad83e92a36d27cf08dcfa17 |
| manifests/common-android13-5.15.xml | common-android13-5.15 | 85294008d635da40e774c362a9e5d16a1b21e8fd |
| manifests/common-android14-6.1.xml | common-android14-6.1 | 044de8a1852fcf7cba788c633baf538e440f4f82 |
| manifests/common-android15-6.6.xml | common-android15-6.6 | 1863b57ae47bf254a3a08d21ba6c8c2ac13ff239 |
| manifests/common-android16-6.12.xml | common-android16-6.12 | 1e6983be370c1baf010f37ca80f93abb419ebc39 |
| manifests/common-android17-6.18.xml | common-android17-6.18 | 46a1a5274ff0b40419952c861a8958bba5f28cfc |

## OnePlus (ogki) · 一加（ogki）

- `manifests/oneplus_12_b.xml`: `https://raw.githubusercontent.com/OnePlusOSS/kernel_manifest/refs/heads/oneplus/sm8650/oneplus_12_b.xml` (branch head bf362d8ccad9730190ae038922e886f5c3c7171f).<br>
  <sub>`manifests/oneplus_12_b.xml` 来自`https://raw.githubusercontent.com/OnePlusOSS/kernel_manifest/refs/heads/oneplus/sm8650/oneplus_12_b.xml`（分支头为 bf362d8ccad9730190ae038922e886f5c3c7171f）。</sub>
- `oneplus-sm8650-android14-6.1/`: build.config.constants, build.config.common, gki_defconfig and Makefile from `https://raw.githubusercontent.com/OnePlusOSS/android_kernel_common_oneplus_sm8650/refs/heads/oneplus/sm8650_b_16.0.0_oneplus12/<path>` (branch head ebdd1643cfdbf719fb59c6573ce0abe6e794a5cc; the revision comes from the manifest).<br>
  <sub>`oneplus-sm8650-android14-6.1/` 中的 build.config.constants、build.config.common、gki_defconfig 和 Makefile 来自`https://raw.githubusercontent.com/OnePlusOSS/android_kernel_common_oneplus_sm8650/refs/heads/oneplus/sm8650_b_16.0.0_oneplus12/<path>`（分支头为 ebdd1643cfdbf719fb59c6573ce0abe6e794a5cc，修订版本取自清单）。</sub>

## Plugins (`plugins/`) · 插件（`plugins/`）

Not upstream files: `plugins/fixture` is a shell plugin (`exec` entry) for the `lunar plugin run` tests in
`crates/cli/tests/cli.rs`. Its first argument picks the exit code and the `result.json` it writes; it
copies its stdin to `stdin.json` and prints one line to stdout and one to stderr.<br>
<sub>本地文件 `plugins/fixture` 是一个 shell 插件（`exec` 入口），用于`crates/cli/tests/cli.rs` 中的 `lunar plugin run` 测试。第一个参数决定退出码和要写入的 `result.json`。插件将标准输入复制到 `stdin.json`，并向标准输出和标准错误各打印一行。</sub>

`hook-plugins/hook-fixture` is a shell plugin with build hooks (protocol v2, `hooks = ["plan", "configure"]`,
permission `sandbox`) for the hook tests, kept out of `plugins/` so that the tests listing that directory do not see it. It answers each stage with `answers/<stage>.json` of its directory;
a test copies the plugin and writes the answers it needs. `answers/mode` (`crash`, `sleep` or `no-result`)
picks a failure instead.<br>
<sub>`hook-plugins/hook-fixture` 是带构建钩子的 shell 插件（协议 v2，`hooks = ["plan", "configure"]`，权限 `sandbox`），用于钩子测试，不放在 `plugins/` 里，免得列出该目录的测试看到它。它用自己目录里的 `answers/<阶段>.json` 回应每个阶段；测试复制这个插件，写入需要的回答。有 `answers/mode`（`crash`、`sleep` 或 `no-result`）时改为制造对应的失败。</sub>

`embed/module-swap` is a Python stand-in for the vendor's module-swap plugin (`hooks = ["plan", "embed"]`, permission `sandbox`), so that the tests of module groups need no Cargo build of the real plugin. Its plan hook selects `core/module_swap` when the context names module groups that lunar builds. Its embed hook writes every `generated` file of its features (the empty table and assembly in round 1) and, in round 2, asks for every module.<br>
<sub>`embed/module-swap` 是 vendor 的 module-swap 插件的 Python 替身（`hooks = ["plan", "embed"]`，权限 `sandbox`），模块组的测试因此不必用 Cargo 编真插件。它的 plan 钩子在上下文里有 lunar 构建的模块组时选 `core/module_swap`；embed 钩子写它的特性的每个 `generated` 文件（第 1 轮是空表和空汇编），第 2 轮再为每个模块要 blob。</sub>

`hook-plugins/embed-fixture` is a shell plugin with an `embed` hook for the tests of the embed stage. It copies `answers/round<N>/` of its directory (`result.json`, `files/`, `log.json`) into its run directory, then sources `answers/after.sh` when a test wrote one. A test copies the plugin and writes the answers it needs.<br>
<sub>`hook-plugins/embed-fixture` 是带 `embed` 钩子的 shell 插件，用于 embed 阶段的测试：它把自己目录里 `answers/round<N>/`（`result.json`、`files/`、`log.json`）复制进运行目录，测试写了 `answers/after.sh` 时再 source 它。测试复制这个插件，写入需要的回答。</sub>

## External project (`external-project/`) · 外部项目（`external-project/`）

Not upstream files: the smallest project outside this repository. It writes only `vendor`,
`[policy]` and `[release]` in `lunar.toml`; lunar supplies the sources, the toolchain locations and
the other keys. `lunar.lock` holds the android16-6.12 entries of this repository's lock and the
vendor commit, and the profile `gki-android16-6.12-min` extends `base/android16-6.12` (which names
the locked tag) in a subdirectory of `profiles/`. `crates/cli/tests/cli.rs` loads it with `--project` from another
directory; to build it (the vendor repository next to this one):<br>
<sub>本地文件：放在本仓库之外的最小项目。`lunar.toml` 只写 `vendor`、`[policy]` 和 `[release]`，源、工具链位置和其他键由 lunar 提供；`lunar.lock` 是本仓库锁里 android16-6.12 的条目加上 vendor 的提交；profile `gki-android16-6.12-min` extends `profiles/` 子目录里的 `base/android16-6.12`（它写明锁里的 tag）。`crates/cli/tests/cli.rs` 从别的目录用 `--project` 读它； 编它（vendor 仓在本仓库旁边）：</sub>

```sh
cd /tmp && lunar --project <build repository>/tests/fixtures/external-project \
  build gki-android16-6.12-min --vendor-dir <build repository>/../lunarkernel_vendor_oss
```

`lunar check --all` on it reports the vendor features that use externals this project does not
declare (they live in the project repository's `lunar.toml`).<br>
<sub>对它跑 `lunar check --all` 会报用到 external 的 vendor 特性：这些 external 写在项目仓的 `lunar.toml` 里，这个项目没声明。</sub>

## Test project (`project/`) · 测试项目（`project/`）

This is the project that the tests load. It is a snapshot of the maintainers' project. The vendor's
`local` in `lunar.toml` points to a checkout next to this repository. The snapshot contains only the
ten profiles that the tests name. Tests that count the profiles or the AnyKernel3 packages count
these ten; add a profile here only for a test that needs it.<br>
<sub>本地文件：测试读的项目。这里是维护者项目的一份快照，`lunar.toml` 里的 vendor `local` 指向本仓库旁边的 vendor 仓，profile 只留测试点名的十个。 数 profile 或 AnyKernel3 包个数的测试数的是这十个；只为需要它的测试往这里加 profile。</sub>

## License · 许可证

The repository's Apache-2.0 [LICENSE](../../LICENSE) does not cover the upstream files here. The kernel
tree files (`<source-id>/`, including `top/`) are GPL-2.0-only, as in the trees they come from; the
license text is in [COPYING](COPYING). The manifests (`manifests/`) keep the license of the repositories
they come from. `plugins/fixture`, `hook-plugins/hook-fixture`, `hook-plugins/embed-fixture`, `embed/module-swap`, `external-project/` and `project/` are part of this repository and are Apache-2.0.<br>
<sub>本仓库的 Apache-2.0 [LICENSE](../../LICENSE) 不覆盖这里的上游文件。内核源码树文件（`<source-id>/`，含 `top/`）和来源树一样是 GPL-2.0-only，许可证全文见 [COPYING](COPYING)。清单（`manifests/`）沿用来源仓库的许可证。`plugins/fixture`、`hook-plugins/hook-fixture`、`hook-plugins/embed-fixture`、`embed/module-swap`、`external-project/` 和 `project/` 属于本仓库，是 Apache-2.0。</sub>
