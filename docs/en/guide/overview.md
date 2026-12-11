# Overview

Chinese copy: [overview.md](../../zh-CN/guide/overview.md).

What `lunar` builds, how a build runs and how the repositories divide the work.

## Goals and non-goals

Goals
- Design first for unattended AI agent use. When trade-offs arise, contract stability takes priority over ease of interaction. Output and exit codes are public interfaces. Change them with the same care as an ABI, and retain human-readable output.
- Build multiple kernel sources in a batch with one command and produce AnyKernel3 (AK3) flashable packages. Start with 6 ACK branches (android12-5.10, android13-5.15, android14-6.1, android15-6.6, android16-6.12, android17-6.18) and the OnePlus / OPPO / realme ogki kernels.
- Keep gki and ogki on separate release lines ([gki and ogki release lines](#gki-and-ogki-release-lines)). Never mix them in a release.
- Maintain a single set of source files for custom features and declare support by branch. Build features as built-ins or out-of-tree modules (`.ko`, [Module mode](../reference/build.md#module-mode)). Flashable module packages (Magisk) for loading at boot come later.
- Define sources, branches, toolchains, and KMI in config files. Keep these values out of the code.
- Fully isolate the toolchain and the entire build environment. Keep all downloads, caches, and artifacts under one directory. Do not install system packages, change global settings, or write to `/tmp`.
- Run KMI checks automatically for each build. Use static checks and QEMU to verify that the kernel boots and can load vendor modules extracted from real devices.
- Use the same commands locally and in GitHub Actions. The build tool provides a command-line interface.
- Automate releases. Only the release process writes to public repositories and keeps internal development workflows private.

Non-goals
- Do not build with Kleaf / Bazel (see [Build details](../reference/build.md#build-details) for the rationale).
- Produce only AK3 packages. Do not generate boot.img.
- Generally, do not build vendor modules. Devices continue to use the modules shipped in their firmware. We only verify that those modules load on our kernels ([Validation](../reference/validation.md)). The exception is the module groups the board layers select with `module_groups` ([Board layers](../reference/boards.md)): a group of the vendor repository ([Vendor module groups (`module_groups`)](../reference/build.md#vendor-module-groups-module_groups), currently WLAN on aurora android14-6.1) is built by lunar, a group of a source repository by the scripts that read `lunar profile show --resolved`. lunar builds the vendor-repository groups from open-source trees and signs them with the build's key; the embed plugin of the vendor checks them against the device's stock modules, and they are built into Image. When flashing only boot, `core/module_swap` replaces the stock image. This does not affect profiles without `device`.
- The flashing script does not identify devices ([AnyKernel3 packaging](../reference/packaging.md)).
- Passing QEMU does not guarantee that a real device can boot ([Limitations](../reference/validation.md#limitations)).

## Workflow overview

```
Config (sources / toolchains / profiles / features)
   │  resolve: tag or manifest → commit, toolchain version → download URL, write lunar.lock
   ▼
fetch: shallow-fetch sources (one ACK repository or multiple ogki repositories), download and verify toolchains      ← Only this step uses the network
   ▼
prepare: create a throwaway work tree → handle symlinks (ogki) → remove the protected exports list
         → apply patches (lunar hooks, features, profile) → integrate features
   ▼
configure: gki_defconfig + config fragments (including the version string) → assert that every required option takes effect
   ▼
build: make Image (isolated environment, no network, fixed paths, ccache)
   ▼
KMI gate: compare vmlinux.symvers against a stock build from the same source with the same toolchain + check vendor symbol list coverage
   ▼
package: generate an AK3 flashable package
   ▼
verify: run static checks on modules from real devices → boot QEMU → load modules from real devices in QEMU
   ▼
report: report.json + human-readable summary (CLI prints it, Actions uploads it)
```

For a release, create a source snapshot from the prepared work tree and build from it.

## gki and ogki release lines

| | gki | ogki |
| --- | --- | --- |
| Source | ACK (android.googlesource.com/kernel/common) | Official OnePlusOSS repositories ([ogki source code](../reference/sources.md#ogki-source-code)) |
| Supported devices | GKI-compliant devices | OnePlus / OPPO / realme devices that use ogki kernels |
| Package prefix | `LunarKernel-GKI` | `LunarKernel-OGKI` |
| Public repository | `lunarkernel_gki_oss` | `lunarkernel_ogki_oss` |

- Each line releases independently and has its own version sequence, changelog, Release page, and public repository. A release never contains both types of package.
- Each source must declare `flavor = "gki"` or `"ogki"`. A profile inherits the source's flavor. If the profile sets `flavor`, it must match the source or the configuration is invalid.
- Create each public repository only when its line first releases publicly. Both lines share `lunarkernel_vendor_oss` for public snapshots of out-of-tree modules.
- Keep KMI baselines and module sets separate by release line. Use a stock build of the ogki tree as the ogki baseline. Use ogki module sets to validate only ogki builds.
- To prevent flashing the wrong package, distinguish the packages by name and warning. The flashing script omits device identification. ogki package names start with `LunarKernel-OGKI-`. The first line printed during installation is the warning (`[release.ogki] install_warning` in `lunar.toml`) "Only for OnePlus/OPPO/realme ogki devices. Flashing on a standard GKI device will corrupt f2fs data. After that, only ogki kernels will work".
- An optional safeguard (off by default) is for ogki packages to abort installation immediately on devices from brands other than OnePlus / OPPO / realme ([AnyKernel3 packaging](../reference/packaging.md)).

## Repositories and directories

### Repositories


| Repository | Visibility | Contents |
| --- | --- | --- |
| `lunarkernel_build_oss` | Public | This repository: the Rust tools, their compiled-in defaults and templates |
| `lunarkernel_vendor_oss` | Public | Out-of-tree modules: the public features, lunar hooks and patches for each source tree |
| `lunarkernel_plugins_oss` | Public | The official `device-bench` plugin |
| `lunarkernel_gki_oss` | Public (created at first release) | Source snapshots and Release for the gki line |
| `lunarkernel_ogki_oss` | Public (created at first release) | Source snapshots and Release for the ogki line |

The maintainers keep their own project, a device data repository (module sets extracted from stock firmware) and the repositories of modified vendor open-source components private.

Clone `lunarkernel_build_oss` and `lunarkernel_vendor_oss` under the same parent and create your own `my-project` directory beside them with `lunar init` ([Getting started](getting-started.md)). lunar finds your project via `--project` or by searching the current directory and its parents. In this repository it stops with `project.not_found`. `LUNAR_HOME` defaults to `.lunar/` in the project ([LUNAR_HOME runtime directory](../reference/project.md#lunar_home-runtime-directory)).
