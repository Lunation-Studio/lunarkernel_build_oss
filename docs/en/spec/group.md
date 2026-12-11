# Module groups of source repositories (`group.toml`)

Status: started; pre-1.0. Chinese copy: [group.md](../../zh-CN/spec/group.md).

A *module group* is a set of vendor modules that a device builds outside the features: the SoC
modules, or a driver such as a fingerprint sensor. The board layers select groups by ID in
`[kernel."<branch>"] module_groups` ([Board layers](../reference/boards.md)).
A group ID names one of two kinds of group:

- a directory of the vendor repository that holds a `group.toml`, which `lunar build` builds
  ([Vendor module groups (`module_groups`)](../reference/build.md#vendor-module-groups-module_groups));
- `groups/<vendor>/<directory>`, such as `groups/acme/chip-alpha`: a directory of a source
  repository vendor (a `vendor` of `lunar.toml` with `ref`) that holds a `group.toml`, at the
  commit that `lunar.lock` records for the device's KMI branch. A group whose `group.toml` has
  `[msm]` has the format of the vendor repository's groups and `lunar build` builds it; any other
  has the format on this page, and the maintainers' module layer scripts build it
  (`scripts/module-layer`, not part of the public copy of this repository).

This page describes the groups of the source repositories in the format of the scripts. Both
formats name their manifest `group.toml`, but they are different;
[the last section](#comparison-with-the-groups-built-by-lunar) compares them.

## Group IDs

A group of a source repository has the ID `groups/<vendor>/<directory>`: `groups/<vendor>` is the
`namespace` of the vendor's `vendor.toml`, and `<directory>` is the group's directory in that
repository (`chip-alpha`, `rf/tap`, `touch-auth/pad`). Each part has letters, digits,
`.`, `_`, `+` and `-`. The prefix `groups/` keeps these IDs apart from the directories of the
vendor repository.

## `lunar.toml` and `lunar.lock`

The source repository is a vendor of `lunar.toml` locked per KMI branch
([vendor.md](vendor.md#source-repository-vendors)):

```toml
vendor = [
  {
    id = "oplus",
    local = "../src-oplus",
    ref = "refs/heads/lunar/{branch}",
    url = "https://git.example.com/src-oplus",
  },
]
```

`lunar vendor lock` reads every `<directory>/group.toml` of the vendor's commit for each KMI
branch and records it in the `group` table of `lunar.lock`, with the vendor, the directory, the
commit and who builds it:

```toml
group = [
  {
    branch = "android17-6.18",
    builder = "scripts",
    commit = "…",
    from = "vendor:oplus",
    id = "groups/acme/chip-alpha",
    path = "chip-alpha",
  },
]
```

Loading the project checks only that a board layer's ID under `groups/` has this form. Where a
device is merged (`lunar profile show`, `lunar device show --resolved`, `lunar build`, `lunar
check`), a group that the lock does not have for the device's KMI branch is an error: "group X of
vendor V is locked for A, not B" when it has it for other branches, "no vendor locked for B has
module group X; run `lunar vendor lock`" otherwise, and the reason when `lunar.lock` is absent or
does not load. So `lunar vendor lock` still runs on a project whose lock lacks a group that a board
layer selects. `lunar build` does not fetch a group of the scripts; the scripts fetch the commit
that the lock records themselves (`scripts/module-layer/fetch.sh`).

## `group.toml`

The file is at the root of the group's directory in the source repository, without `[msm]`. It
is TOML 1.1 and
follows the format rules of `STYLE.md`. An excerpt of the SoC tree's file (the real `amend` entry
lists the complete deps):

```toml
amend = [
  {
    name = "drivers/soc/qcom/dcvs/bwmon",
    deps = [
      "sched/walt/sched-walt",
      "drivers/soc/qcom/socinfo",
    ],
  },
]
base_config = ["configs/canoe_perf.bzl"]
branches = ["android17-6.18"]
description = "Qualcomm SoC vendor modules from the OnePlus chip-alpha tree"
id = "groups/acme/chip-alpha"
member = [
  {
    name = "drivers/char/xlogchar",
    config = "CONFIG_XLOGCHAR",
    out = "xlogchar.ko",
    srcs = [
      "drivers/char/xlogchar.c",
    ],
  },
]
```

| Key | Required | Meaning |
| --- | --- | --- |
| `id` | yes | The group ID: the vendor's namespace and the group's directory. The scripts find the group's resolved config by this ID: a group the profile does not select is an error. |
| `description` | yes | One line on what the group builds. |
| `branches` | no | The KMI branches the group is for; when written, it lists the KMI branch of the commit. |
| `base_config` | SoC tree | `.bzl` config dictionaries, relative to the directory, applied in order before the group's `config` values from the board layers. The SoC configuration fragment needs at least one. |
| `member` | no | Registrations that the upstream `modules.bzl` files do not have (below). |
| `amend` | no | Upstream registrations whose `deps` are replaced (below). |

Any other key is an error (`lunar vendor lock` refuses the commit and names both formats). `base_config`, `member` and `amend` apply only to a SoC tree, which
`soc_kbuild.py` reads; a techpack group is used only by its `id` (`tp_build.py` ignores the other
keys). A directory whose group takes only config values, such as a techpack
driver, writes `id`, `description` and `branches`.

### `member`

Each entry adds one module registration, with the fields of `registry.register` in the
`modules.bzl` files:

| Field | Meaning |
| --- | --- |
| `name` | The registration name, the module's path in the tree without `.ko` (`drivers/char/xlogchar`). Required. |
| `out` | The module file: a bare file name matching `[\w-]+\.ko`, without a directory (`xlogchar.ko`, not `drivers/char/xlogchar.ko`). Required. |
| `config` | The `CONFIG_` symbol that enables the module, or `y`, `m` or `n`. |
| `srcs` | The source and header files. |
| `conditional_srcs` | `{ CONFIG_X = { true = [...], false = [...] } }`: the sources to add when the symbol is set or not. |
| `deps` | The registrations it depends on, in order; the order sets the order of the `-I` flags of the generated Kbuild. |
| `includes` | Extra include directories. |
| `local_defines` | Extra preprocessor definitions. |
| `copts` | Extra compiler options. |

The list fields are lists of strings and default to empty. An unknown field is an error. A
`name` that a `modules.bzl` file or an earlier member already registers is an error.

### `amend`

Each entry has exactly the keys `name` and `deps`. `name` must be a registration of the upstream
`modules.bzl` files (not a `member`), and `deps` replaces that registration's `deps` as a whole,
in the order written: the list is the complete new list, not an addition. Naming a registration
that does not exist, or the same registration twice, is an error. So start from the upstream
registration's complete `deps` and edit that list: a dependency left out is dropped.

Use `amend` rather than editing `modules.bzl`, so that the upstream files stay as shipped.

## Who builds it

`scripts/module-layer/soc_build.sh` runs `lunar --json profile show <profile> --resolved` and reads
the `module_groups` entries whose `built_by` is `scripts` ([commands.md](commands.md)); their
`location` names the vendor, the branch, the directory and the commit. For each
group it takes the merged `config` values and `exclude_modules` (the layers' `module_load.skip`
and the modules that selected builtin features replace). `soc_kbuild.py` reads the SoC group's
`group.toml`: the configuration fragment is the `base_config` files and then the `config` values,
and the module registry is the upstream `modules.bzl` registrations plus `member` and `amend`.
`tp_build.py` gives each techpack group unit its group's `config` values.

A group that `lunar build` builds has another consumer: lunar signs its members with the build's key and the embed plugin of the vendor checks them and embeds them in the kernel ([Module swap (android14-6.1)](../reference/build.md#module-swap-android14-61)). The format of this page does not change that, and the groups of the scripts are never embedded.

## Comparison with the groups built by lunar

A group with `[msm]`, such as `groups/demo/wifi`, is built by lunar from its own directories and several
externals; a group of the scripts is built from its directory.

| | Group built by lunar (`[msm]`) | Group built by the scripts |
| --- | --- | --- |
| Where | A directory of the vendor repository, or of a source repository vendor | A directory of a source repository vendor |
| ID | The directory (`drivers/...`) or `groups/<vendor>/<directory>`; `id` in the file is the group's name in the kernel table (`wifi`) | `groups/<vendor>/<directory>`, equal to `id` in the file |
| Built by | `lunar build` | The scripts (`scripts/module-layer`) |
| Sources | `externals`, `[sources]`, `[trees]` (directories of its own repository), `[msm]` (the tree the members are built against) | The directory itself |
| Kernel config | `[msm]` `defconfig` and `fragments` | `base_config`, then the board layers' `config` values |
| Replaced stock modules | `replaces` (equal to the member names) | Not written: the SoC scripts build the stock `modules.load` modules that the registry has |
| Stock CRCs | `stock_providers`, `[crc]` | None |
| Edits of upstream build files | None | `amend` |

The `member` fields differ as well:

| `member` of a group built by lunar | `member` of a group of the scripts |
| --- | --- |
| `name`: the module name (`net0`) | `name`: the registration name, a path (`drivers/char/xlogchar`); `out` is the module file |
| `tree`, `kdir`: the source tree and directory | None: paths are relative to the group's directory |
| `sources` | `srcs` |
| `cond`: `{ config, on, off }` entries | `conditional_srcs`: `{ CONFIG_X = { true, false } }` |
| `include_dirs`, `extra_includes` | `includes` |
| `deps` | `deps` (ordered; `amend` replaces an upstream one) |
| `bzl`, `chipset`, `greps` (cld members) | None |
| None | `config`, `local_defines`, `copts` |
