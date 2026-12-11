# Kernel sources and toolchains

Chinese copy: [sources.md](../../zh-CN/reference/sources.md).

How `lunar` describes a kernel source and its toolchain, and how it fetches them, including ogki sources.

## sources/\<id\>.toml

Use one file per source. For ACK, the source ID is the branch name. For ogki, use `<brand>-<SoC>-<KMI branch>`.

A project has exactly the sources of its `sources/` directory: lunar does not fall back to sources of its own, and a profile or board on a source without `sources/<id>.toml` fails with `config.source_missing`. lunar comes with a template of each ACK source, all pointing to AOSP kernel/common (`templates/project/sources/<id>.toml` in the build repository, compiled into the binary, with only the generic `android/abi_gki_aarch64` symbol list before 6.12); `lunar init --source <id>` writes one into a project, which then changes it like any file of its own (vendor symbol lists, another clang). `lunar sources diff` compares a project's sources with the templates of the lunar it runs, and `--apply` takes the template's values ([Starting a project](project.md#starting-a-project)). A project source that names the URL of a template in the same role needs no trust ([docs/en/spec/trust.md](../spec/trust.md)).

Complete example (android14-6.1):

```toml
arch = "arm64"
# gki | ogki
flavor = "gki"
id = "android14-6.1"
kernel = "6.1"

[repo]
# git | manifest | repos
kind = "git"
branch = "android14-6.1"
# Monthly release tag, for example android14-6.1-2025-01_r13
tag_glob = "android14-6.1-*"
url = "https://android.googlesource.com/kernel/common"

[layout]
# format: shell | starlark; optional clang_from = "CLANG_PREBUILT_BIN"
constants = {
  file = "build.config.constants",
  format = "shell",
}
defconfig = "arch/arm64/configs/gki_defconfig"
kernel_dir = "."
# optional
kmi_generation_file = {
  file = "build.config.common",
  format = "shell",
}
# optional
protected_exports = ["android/abi_gki_protected_exports_aarch64"]

[kmi]
branch = "android14-6.1"
# integer = assertion; "tree" = accept tree value
generation = 11
# optional, this is the default
stg = "android/abi_gki_aarch64.stg"
# files or directories
symbol_lists = [
  "android/abi_gki_aarch64",
  "android/abi_gki_aarch64_qcom",
  "android/abi_gki_aarch64_xiaomi",
  "android/abi_gki_aarch64_oplus",
]

[toolchain]
# assertion or "tree"
clang = "r487747c"
components = [
  "clang",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
# optional
manifest = {
  branch = "common-android14-6.1",
  url = "https://android.googlesource.com/kernel/manifest",
}
prebuilts_ref = "main-kernel-build-2023"
# "none" | version | "tree"
rust = "none"

[expect]
# CONFIG_GENDWARFKSYMS=y?
gendwarfksyms = false
# CONFIG_RUST=y in defconfig?
rust = false

[build]
image = "arch/arm64/boot/Image"
make_vars = {
  LLVM = "1",
  LLVM_IAS = "1",
}
# optional, this is the default (Build pipeline in build.md)
signing_key = "module_signing"
targets = ["Image"]
```

Field descriptions:
- `kernel` gives the kernel major and minor version, for example `6.1`. Read the full version (`6.1.x`) from the checked-out tree.
- In `[repo]`, `kind = "git"` selects a single repository. `tag_glob` filters the available release tags. A profile tag that matches exactly one source's glob also selects that source. See [Profiles](profiles.md).
- `[layout]` fields:
  - `constants` gives the file containing version constants and its format. On older branches without `CLANG_VERSION`, `clang_from` extracts the version number from the specified variable, which contains the clang path.
  - Set `kmi_generation_file` only if `KMI_GENERATION` is absent from constants. Otherwise, read it from constants.
  - `protected_exports` specifies the protected exports list to remove ([Removing the protected exports list](kmi.md#removing-the-protected-exports-list)). Omit it if the branch lacks this mechanism.
- In `[kmi]`, `branch` is the KMI branch name. Features use it in `branches`, and it also controls patch lookup and module set KMI matching. `stg` is the path to the official STG in the tree (defaults to `android/abi_gki_aarch64.stg`, or `gki/aarch64/abi.stg` starting with 6.12). `symbol_lists` specifies the vendor symbol lists for coverage checks ([KMI gate](kmi.md#kmi-gate)). Each entry can be a file or a directory. A directory includes all its files, as with `gki/aarch64/symbols` in 6.12.
- In `[toolchain]`, `prebuilts_ref` is the branch that prebuilts follow in the kernel manifest. Fetch the toolchain from that branch. `manifest` gives the kernel manifest location, which `lunar sources sync` uses to check `prebuilts_ref`. Omit it for ogki sources. `components` lists the toolchain components to download ([toolchains.toml](#toolchainstoml)). The optional `subdirs` field overrides `subdir` in `toolchains.toml` per component for sources whose prebuilts branch layout has changed, such as `kernel-build-tools` in 6.18. Keys must appear in `components`, values must be relative paths, and `{version}` expands as usual.
- `[expect]` defines assertions about `gki_defconfig`. `lunar sources check` verifies whether Rust and gendwarfksyms are enabled.
- In `[build]`, pass `make_vars` to make as is. `signing_key` names the module signing key directory (`LUNAR_HOME/keys/<name>/`, defaults to `module_signing`). The Kbuild command that generates the key varies by branch, so use a different name for each branch (see [Build pipeline](build.md#build-pipeline)). `targets` defaults to just `Image` ([Build only Image by default](build.md#build-only-image-by-default)). `image` is the kernel image path used for packaging, relative to the output directory.

For the other ACK sources, only differences from 6.1 are shown. Fields that follow the branch name are omitted, including `id`, `branch`, `tag_glob`, `[kmi] branch`, and the manifest branch. For android13-5.15 and android15-6.6, only the values in the table differ, so there are no separate examples.

```toml
# android12-5.10: Both the constants and the KMI generation are in build.config.common. The file provides only the clang path and has no CLANG_VERSION.
[layout]
constants = {
  clang_from = "CLANG_PREBUILT_BIN",
  file = "build.config.common",
  format = "shell",
}

# Omit kmi_generation_file. There is no protected exports list, so omit protected_exports.
[kmi]
generation = 9

[toolchain]
clang = "r416183b"
prebuilts_ref = "master-kernel-build-2021"

[build]
# 5.15 also sets CROSS_COMPILE; whether it is required has not been verified
make_vars = {
  CROSS_COMPILE = "aarch64-linux-gnu-",
  LLVM = "1",
  LLVM_IAS = "1",
}
```

```toml
# android16-6.12: Adds Rust, puts KMI_GENERATION in build.config.constants, and moves the symbol lists to a different directory.
[layout]
# Omit kmi_generation_file
constants = {
  file = "build.config.constants",
  format = "shell",
}

# There is no protected exports list, so omit protected_exports (Removing the protected exports list in kmi.md)
[kmi]
generation = 6
stg = "gki/aarch64/abi.stg"
# Directory with more than 40 files, including base, qcom, xiaomi, and oplus
symbol_lists = ["gki/aarch64/symbols"]

[build]
# The official Kleaf build uses --stable. Without it, CRCs mismatch across much of the tree (Fixed paths, prefix mapping, and ccache in build.md). For AutoFDO, see Fixed paths, prefix mapping, and ccache in build.md.
make_vars = {
  CLANG_AUTOFDO_PROFILE = "$(srctree)/gki/aarch64/afdo/kernel.afdo",
  KBUILD_GENDWARFKSYMS_STABLE = "1",
  LLVM = "1",
  LLVM_IAS = "1",
  RUSTC_FORCE_RUSTC_VERSION = "rustc-android",
}
signing_key = "module_signing-android16-6.12"

[toolchain]
clang = "r536225"
components = [
  "clang",
  "clang-tools",
  "rust",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
prebuilts_ref = "main-kernel-2025"
rust = "1.82.0.p2"

[expect]
gendwarfksyms = true
rust = true
```

```toml
# android17-6.18: Constants move to a Starlark file (including KMI_GENERATION). Rust moves to a different repository. Only the musl version of kernel-build-tools remains.
[layout]
constants = {
  file = "bazel/constants.scl",
  format = "starlark",
}

# As in 6.12, omit kmi_generation_file and protected_exports
[kmi]
generation = 5
stg = "gki/aarch64/abi.stg"
symbol_lists = ["gki/aarch64/symbols"]

[toolchain]
clang = "r584948c"
components = [
  "clang",
  "clang-tools",
  "rust-toolchain",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
prebuilts_ref = "main-kernel-2026"
rust = "1.91.1.p3"
# toolchains.toml in sources.md
subdirs = {
  kernel-build-tools = "linux_musl-x86",
}

[expect]
gendwarfksyms = true
rust = true

[build]
# Same as 6.12
make_vars = {
  CLANG_AUTOFDO_PROFILE = "$(srctree)/gki/aarch64/afdo/kernel.afdo",
  KBUILD_GENDWARFKSYMS_STABLE = "1",
  LLVM = "1",
  LLVM_IAS = "1",
  RUSTC_FORCE_RUSTC_VERSION = "rustc-android",
}
signing_key = "module_signing-android17-6.18"
```

Initial 6 ACK branches:

| id | KMI generation | clang | Rust | Constants file | Location of KMI_GENERATION | prebuilts branch |
| --- | --- | --- | --- | --- | --- | --- |
| android12-5.10 | 9 | r416183b | None | build.config.common (path form) | build.config.common | master-kernel-build-2021 |
| android13-5.15 | 8 | r450784e | None | build.config.constants | build.config.common | master-kernel-build-2022 |
| android14-6.1 | 11 | r487747c | None | build.config.constants | build.config.common | main-kernel-build-2023 |
| android15-6.6 | 8 | r510928 | None (manifest includes rust, but defconfig leaves it disabled) | build.config.constants | build.config.common | main-kernel-build-2024 |
| android16-6.12 | 6 | r536225 | 1.82.0.p2 (platform/prebuilts/rust) | build.config.constants | build.config.constants | main-kernel-2025 |
| android17-6.18 | 5 | r584948c | 1.91.1.p3 (platform/prebuilts/rust-toolchain/linux-x86) | bazel/constants.scl | bazel/constants.scl | main-kernel-2026 |

All kernel manifest branches use `common-<id>`.

Additional facts:
- The main branch of the clang prebuilts repository retains only r522817, r530567, r536225, and r547379. Older versions exist only on their respective kernel-build branches. `master-kernel-build-2021` has r416183b, `main-kernel-build-2023` has r487747c, and `main-kernel-2026` has r584948c. The 2022, 2024, and 2025 branches have not been verified. The toolchain fetch must therefore use the prebuilts branch as well as the version number.
- The 6.12 and 6.18 `gki_defconfig` settings include `RUST=y`, `ANDROID_BINDER_IPC_RUST=m`, `GENDWARFKSYMS=y`, `DEBUG_INFO_DWARF5=y`, and `DEBUG_INFO_BTF=y`.
- The 6.12 and 6.18 trees have no `android/` directory. Their vendor symbol lists are at `gki/aarch64/symbols/<vendor>`. From 5.10 through 6.6, they are at `android/abi_gki_aarch64_<vendor>`.
- ACK already has android18-7.3. To add a branch later, add a `sources/*.toml` file and a parser for the constants format if needed.

Example ogki source (`kind = "manifest"`) for OnePlus 12 (sm8650):

```toml
arch = "arm64"
flavor = "ogki"
id = "oneplus-sm8650-android14-6.1"
# The tree has 6.1.141
kernel = "6.1"

[repo]
kind = "manifest"
branch = "oneplus/sm8650"
file = "oneplus_12_b.xml"
kernel_project = "android_kernel_common_oneplus_sm8650"
projects = [
  "android_kernel_common_oneplus_sm8650",
  "android_kernel_modules_and_devicetree_oneplus_sm8650",
]
# resolve | prune (ogki source code in sources.md)
symlinks = "resolve"
url = "https://github.com/OnePlusOSS/kernel_manifest"

[layout]
constants = {
  file = "build.config.constants",
  format = "shell",
}
defconfig = "arch/arm64/configs/gki_defconfig"
kernel_dir = "kernel_platform/common"
kmi_generation_file = {
  file = "build.config.common",
  format = "shell",
}
protected_exports = ["android/abi_gki_protected_exports_aarch64"]

[kmi]
branch = "android14-6.1"
generation = 11
symbol_lists = [
  "android/abi_gki_aarch64",
  "android/abi_gki_aarch64_qcom",
  "android/abi_gki_aarch64_oplus",
]

[toolchain]
clang = "r487747c"
components = [
  "clang",
  "build-tools",
  "kernel-build-tools",
  "host-sysroot",
]
prebuilts_ref = "main-kernel-build-2023"
rust = "none"

[expect]
gendwarfksyms = false
rust = false

[build]
image = "arch/arm64/boot/Image"
make_vars = {
  LLVM = "1",
  LLVM_IAS = "1",
}
targets = ["Image"]
```

- `file` is the xml file on the manifest branch, one per device model and OS version. `kernel_project` identifies the project containing the kernel tree. `projects` lists the only projects to fetch. Skip all other manifest projects, including the msm vendor tree, Bazel, and prebuilts.
- This source is only an example for validating the ogki config format.

For vendors without a unified manifest, such as realme for some models, use `kind = "repos"` and list the repositories, revisions, and paths manually:

```toml
[repo]
kind = "repos"
symlinks = "prune"

projects = [
  {
    path = "kernel_platform/common",
    revision = "<branch or commit>",
    url = "https://github.com/<vendor>/<kernel repository>",
  },

  {
    path = ".",
    revision = "<branch or commit>",
    url = "https://github.com/<vendor>/<modules repository>",
  },
]
```

## toolchains.toml

Defines "where to download components". The versions and prebuilts branch come from the source config. Every project has one (`config.toolchains_missing` otherwise); `lunar init` writes it from the template `templates/project/toolchains.toml` in the build repository, compiled into lunar, and `lunar sources diff` compares it with that template. The template:

```toml
[component]
clang = {
  repo = "https://android.googlesource.com/platform/prebuilts/clang/host/linux-x86",
  subdir = "clang-{version}",
}

# bindgen and related tools
clang-tools = {
  repo = "https://android.googlesource.com/platform/prebuilts/clang-tools",
  subdir = "linux-x86",
}

# 6.12
rust = {
  repo = "https://android.googlesource.com/platform/prebuilts/rust",
  subdir = "linux-x86/{version}",
}

# 6.18
rust-toolchain = {
  repo = "https://android.googlesource.com/platform/prebuilts/rust-toolchain/linux-x86",
  subdir = "{version}",
}

# make, bison, flex, m4, and related tools
build-tools = {
  repo = "https://android.googlesource.com/platform/prebuilts/build-tools",
  subdir = "linux-x86",
}

# pahole and related tools
kernel-build-tools = {
  repo = "https://android.googlesource.com/kernel/prebuilts/build-tools",
  subdir = "linux-x86",
}

# glibc 2.17 sysroot for host programs, as used by Kleaf
host-sysroot = {
  repo = "https://android.googlesource.com/platform/prebuilts/gcc/linux-x86/host/x86_64-linux-glibc2.17-4.8",
  subdir = ".",
}
```

- `subdir` limits the download to that subdirectory (`.` means the whole repository). Replace `{version}` with the version from the source config (clang uses `toolchain.clang`, and `rust` / `rust-toolchain` use `toolchain.rust`). On the `main-kernel-2026` branch, `kernel/prebuilts/build-tools` no longer has `linux-x86`. The root contains `bazel`, `sysroots`, `linux_musl-x86`, and other entries. Only the musl versions of pahole, stg, and the libelf/libdw/OpenSSL headers and libraries remain. The 6.18 source config uses `toolchain.subdirs` to fetch `linux_musl-x86`. Musl pahole v1.27 runs directly on a glibc host. glibc host programs cannot link against musl libraries (gendwarfksyms segfaults when linked against its libdw). When the host runner detects the musl layout (`lib64/libc_musl.so` exists), it leaves `HOSTCFLAGS`/`HOSTLDFLAGS` unset and uses the host libraries ([Isolated build environment](build.md#isolated-build-environment)).
- Download methods (`lunar toolchain fetch <source> [--method auto|archive|sparse]`):
  - `archive` streams gitiles `+archive/<commit>/<subdir>.tar.gz` (or `+archive/<commit>.tar.gz` for `.`) into the system `tar` to extract it to the staging directory. Fetch only the required subdirectory.
  - `sparse` uses `git init` + `fetch --depth=1 --filter=blob:none <commit>` + `sparse-checkout set <subdir>`. Remove `.git` after checking out the subdirectory.
  - `auto` tries `archive` first. On failure (HTTP error, timeout, or truncated stream), report the reason and fall back to `sparse`. Use `sparse` directly for repositories outside googlesource.
  - Before downloading, use `?format=JSON` to confirm that `<subdir>` exists. If it is missing, report a config error and list the contents of the repository root.
- After extraction, make the entire tree read-only. Read-only directories cannot be removed, so always use `home::remove_tree` to remove them. It restores write permissions first. Future `lunar clean` will also use it.
- The `toolchain` section of `lunar.lock` records the component, version, repository, branch, resolved commit, subdirectory, and `content_sha256`. Resolve the branch only on the first run or with `--update`. Reuse the locked commit on subsequent runs.
- `content_sha256` hashes the extracted file tree. Sort all regular files and symlinks by relative path in byte order. For each entry, use its type (`f` / `x` / `l`), relative path, and the sha256 of the file contents or symlink target. `x` indicates that the owner can execute the file. The other permission bits, empty directories, and timestamps do not affect the hash. This makes the hash independent of the download method and archive byte layout. The gitiles archive itself need not be byte-for-byte stable. If the directory already exists, recompute its hash and compare it against the lock. Report an error on mismatch and skip the download on match.

## Fetching source code

- ACK (`kind = "git"`) uses one bare repository at `cache/git/<repo-key>.git`. To derive the repository key, remove the protocol and `.git` from the URL and replace the remaining nonalphanumeric characters with `_`, as in `android.googlesource.com_kernel_common`. Shallow-fetch only the required tag with `git fetch --depth=1 <url> refs/tags/<tag>:refs/tags/<tag>`, then run `git worktree add --detach work/<id>/src <commit>`. All branches and tags share the repository. Delete the work tree after use. The tag must match `repo.tag_glob`. `lunar fetch <source> [--tag <tag>]` only populates the bare repository and writes the commit peeled from the tag to the lockfile (`source`). It fails if the commit differs from the one already recorded. Use `--worktree <build-id>` / `--remove-worktree <build-id>` to test work tree creation and removal.
- For `tag = "latest"`, use `git ls-remote --tags`, filter by `tag_glob`, and select the latest tag by `YYYY-MM_rN`. Write the resolved result to `lunar.lock`.
- manifest (`kind = "manifest"`) reads a repo-format manifest (project, path, revision, remote, linkfile). Shallow-fetch only the projects listed in `projects` and place them at the paths specified in the manifest. Write each project's resolved commit to the lockfile. lunar reads manifests and individual files from raw.githubusercontent.com without calling the GitHub API.
- repos (`kind = "repos"`) shallow-fetches repositories using the listed url, revision, and path.
- Only the fetch stage accesses the network. With `--offline`, use only the cache and fail if any required entry is missing.

## ogki source code

Use the official OnePlusOSS repositories as the source of truth. Survey findings:
- OnePlusOSS has three repositories per SoC: common (the ogki kernel tree), the msm vendor tree, and modules and device trees. The `kernel_manifest` repository has one branch per SoC and one xml file per device model and system version. It places common at `kernel_platform/common` and the module repository at the root `./`.
- Official common branches such as `oneplus/sm8650_b_16.0.0_oneplus12` for sm8650 contain symlinks to the module repository, including `drivers/soc/oplus/storage -> ../../../../../vendor/oplus/kernel/storage` and `kernel/locking/oplus_locking.c -> ../../../../vendor/oplus/kernel/synchronize/oplus_locking.c`.
- Like ACK, the same branch has constants files. `build.config.constants` contains `BRANCH=android14-6.1` and `CLANG_VERSION=r487747c`, and `build.config.common` contains `KMI_GENERATION=11`. The kernel version is 6.1.141. The vendor symbol lists and protected exports list are also under `android/`.
- The manifest's prebuilts (clang, build-tools, and others) come from CodeLinaro. We leave them unused and get the toolchain from AOSP as described in [toolchains.toml](#toolchainstoml).

Each source can configure its symlink policy:
- `symlinks = "resolve"` (the ogki default) also shallow-fetches the module repository so symlinks resolve under the official layout. This most closely matches the official build.
- `symlinks = "prune"` fetches only common and removes dangling vendor symlinks. Third-party build repositories effectively do this.
- After checkout, report how every symlink was handled under either policy. Fail if any dangling symlink remains unhandled.
- Whether the resulting kernels differ, for example in whether they include `oplus_locking.c` or which symbols they export, has not been verified. The static checks against modules from real devices ([Static checks (main gate)](validation.md#static-checks-main-gate)) are decisive.

Other rules:
- Read the toolchain settings from the kernel tree's constants files, as with ACK.
- Use an unmodified build of the ogki tree as the KMI baseline. Use the ogki module set only to validate ogki builds.
- Integrate out-of-tree modules the same way as for gki. Store patches by source ID and fall back to the KMI branch if none are found.
