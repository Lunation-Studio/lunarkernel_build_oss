# Projects and lunar.toml

Chinese copy: [project.md](../../zh-CN/reference/project.md).

The repositories and directories that a project uses, the runtime directory and the global settings in `lunar.toml`.

## This repository

Clone the build and vendor repositories under the same parent, then run `lunar init` from that
parent to create `my-project` from the tool's templates. [Getting started](../guide/getting-started.md)

```
lunarkernel_build_oss/
  Cargo.toml / Cargo.lock       Rust workspace (Cargo.lock is tracked)
  crates/                      Code (Code structure in architecture.md)
  templates/project/           The files of a new project, compiled into lunar for `lunar init` and `lunar sources diff` (Starting a project below): lunar.toml, trust.toml, toolchains.toml and sources/\<id\>.toml, one per ACK branch (sources.md)
  assets/                      Fixed files compiled into lunar that it uses at run time: the Containerfile of the container image for isolated builds (Isolated build environment in build.md) and the runner check, QEMU init and make wrapper scripts
  tests/fixtures/              Test data: actual constants files, gki_defconfig, and manifest for each source (tests run offline), and the fixture project in project/
  scripts/env.sh               Development environment: points CARGO_HOME and TMPDIR inside the repository (Code structure in architecture.md)
  docs/                        Documentation (docs/README.md)
  .github/workflows/           CI
```

Your project repository holds the configuration. A project can grow to include these files.

```
my-project/
  lunar.toml                   Global settings (lunar.toml in project.md)
  lunar.lock                   Resolution results: tag→commit, repository commits, toolchain commits, download checksums and the lunar commit (tracked for reproducibility)
  trust.toml                   The repositories the project trusts (docs/en/spec/trust.md)
  toolchains.toml              Download locations of the toolchain components (toolchains.toml in sources.md)
  sources/*.toml               Every source the profiles and boards use, one file each, written from lunar's templates and changed where the project differs (sources/\<id\>.toml in sources.md)
  profiles/*.toml              Build profiles (Profiles in profiles.md); profiles/test/ holds the test profiles, named test/<name>
  boards/                      Board descriptions: SoC, OEM, OEM OS version, device and stock firmware layers (Board layers in boards.md)
  allow/                       The project's exemption entries (docs/en/spec/allow.md)
  releases/<line>/<version>.toml     Internal release records
  release-notes/<line>/<version>.md  Handwritten changelogs
  .github/workflows/           The project's CI: lunar check --all with the lunar commit that lunar.lock pins, and the vendor export
```


## Out-of-tree module and test data repositories

Use the public vendor checkout at `../lunarkernel_vendor_oss` relative to `my-project`. A project
can also use a device data repository. Keep it private because it holds module sets extracted
from stock firmware.

```
lunarkernel_vendor_oss/
  <feature ID>/                 One directory per feature, grouped by what the feature does (categories such as sched/, mm/, block/; vendor FEATURES.md lists them). The ID is the path relative to the repository root. Contains manifest.toml, config.toml, build.toml, and source code (Feature format in features.md, Feature integration (built-in) in build.md)
    patches/<source ID>/        Patches to core kernel code. Look up by source ID first
    patches/<branch>/           Fall back to the KMI branch
  core/hooks/                   lunar hooks feature: shared header + call-site patches for each source tree (lunar hooks in build.md). See core/hooks/README.md for conventions
  core/info/                    /sys/kernel/lunar/ version information (original code)
  core/blocklist/               Kernel-side module blocklist (Kernel-side module blocklist in build.md)
  sched/..., mm/..., block/..., backport/...  Other features, by category
  oems/<brand>/...              Features restored by reverse engineering the brand's stock firmware (`[origin] kind = "reverse"`). The brand directory uses the same categories, for example `oems/xiaomi/mm/lb`. Fixtures specific to these features are in `oems/<brand>/tests/`
  include/lunar/                Optional: headers that the features of every brand share, installed in include/lunar/ in the kernel tree at build time
  <directory>/subsystem.toml    Optional title (default: the directory name) and description for an intermediate directory (Checking features (manifest.toml) in features.md)
  plugins/<name>/               Plugins that `plugins` in vendor.toml declares, for example plugins/force-module-load, a key-only plugin that registers the unsafe key force_module_load (Force loading (unsafe key force_module_load) in kmi.md, Profile keys in plugins.md)
  publish.toml                  Public export allowlist and scan rules for the official `publish` plugin (docs/en/reference/plugins.md)
  LICENSE                       GPL-2.0

device-data/                  A device data repository (docs/en/spec/devices.md)
  devices.toml                  schema, name and visibility
  <flavor>/<module set>/        meta.toml + release.toml (Extracting and storing modules from real devices in validation.md). The modules themselves (vendor_boot/, vendor_dlkm/, system_dlkm/) are stored outside git in the Release attachment modules-<module set>
```

The project's `lunar.lock` pins the `lunarkernel_vendor_oss` commit (the `vendor` list, [lunar.toml](#lunartoml). See `docs/en/spec/vendor.md` for the format specification). By default, builds use `git -C <local clone> archive <locked commit> <feature directories...>` to export files from the locked commit. `lunar build --vendor-dir <directory>` copies that directory's work tree and sets `vendor.dirty = true` in `build.json`. Always copy feature source code into the work tree without using symlinks. KernelSU and SUSFS are no longer integrated, and there are no "external-source features".

## LUNAR_HOME runtime directory

The default is `.lunar/` under the project root (the directory containing `lunar.toml`, which `--project` can specify). `.gitignore` already includes this directory. Change the default with `[general] home` in `lunar.toml`. The command-line option `--home <dir>` takes precedence over the `LUNAR_HOME` environment variable, which takes precedence over `[general] home`. Write runtime downloads, caches, temporary files, and artifacts only to this directory. Only files meant to be tracked (`lunar.lock` and release records) are written to the repository.

```
.lunar/
  cache/git/<repository>.git                                 bare repository (shallow fetch, incremental by tag / commit)
  cache/toolchains/<component>/<first 12 characters of commit>-<subdirectory>/   Extracted toolchain, read-only (`.` becomes root and `/` becomes `_`)
  cache/downloads/                                           Partial downloads (staging directory. Rename atomically after the download passes verification)
  logs/toolchain-fetch.jsonl                                 One JSON line per download (method, byte count, elapsed time, and speed)
  tmp/                                                       TMPDIR for subprocesses launched by lunar (git, tar)
  cache/ak3/<first 12 characters of commit>/                  AK3 upstream template (shallow fetch, discard .git, read-only. Record the content hash in [ak3] in lunar.lock, AnyKernel3 packaging in packaging.md)
  cache/baselines/<tag>/<first 12 characters of toolchain hash>/   vmlinux.symvers, .config, build.json, kmi.json, logs/, and kmi/tree/ (STG from the tree, KMI gate in kmi.md) from a stock build
  cache/ccache/<source ID>/<first 12 characters of toolchain hash>/   ccache directory (Fixed paths, prefix mapping, and ccache in build.md)
  cache/stg/<source ID>/<tag>/                                Official abi_gki_aarch64.stg downloaded by `lunar verify static --stg` and its sha256 (Static checks (main gate) in validation.md)
  cache/devices/<normalized url>/                             bare repository of a device data repository, fetched at its locked commit (docs/en/spec/devices.md)
  plugin-cache/<project|vendor>/<key>/<name>/                  The cache of a plugin (`LUNAR_PLUGIN_CACHE`); for a vendor `vendor/<key>/_cargo/` holds the Cargo home and the built binaries of its Rust plugins (Build pipeline plugins in plugins.md). `cache/plugin-repos/` and `plugin-cache/repo/` of older lunars are not used any more and can be deleted by hand
  cache/qemu/busybox-<first 12 characters of sha256>.deb / busybox-<...>/busybox   busybox-static package and the static arm64 busybox extracted from it (`lunar verify qemu`, QEMU in validation.md)
  keys/module_signing/                                       Module signing keys (signing_key.pem, x509.genkey, signing_key.pem.cmd, Build pipeline in build.md). lunar clean never deletes them
  podman/storage, run, tmp                                   Container storage, runtime state, and temporary directories (podman --root / --runroot / --tmpdir, Container runner implementation in build.md)
  podman/conf, xdg                                           Generated containers.conf / storage.conf / registries.conf and locations for XDG_*_HOME
  hostbin/<digest>/                                          Tool symlink directory (Tool sources and hostbin in build.md). Compute the digest from the link table and reuse the directory if the contents match
  work/<build-id>/src                                        Throwaway work tree
  work/<build-id>/vendor                                     Feature directories used for this build (exported from the locked commit or copied from --vendor-dir)
  work/<build-id>/out                                        make O= output
  work/<build-id>/tmp, home                                  TMPDIR, HOME
  dist/<build-id>/                                           Artifacts: Image, System.map, .config, kernel.release, vmlinux.symvers (or Module.symvers), modules.builtin, modules.builtin.modinfo, kmi.json, build.json, cmdline.txt (what the layers and params add to the stock command line, Board layers in boards.md; only when they add something), logs/, kmi/tree/, verify/static-<module set>.json (Static checks (main gate) in validation.md), and AK3 package `<prefix>-<version>-<source ID>[-<suffix>...].zip` (AnyKernel3 packaging in packaging.md)
  counters/<channel>/<year>-w<week>                          Successful builds of a release channel in one ISO week, for `{x}` (Kernel version string (uname -r) in versions.md). lunar clean does not delete them
  modules/<module set>/                                      Locally extracted or imported module sets: vendor_boot/, vendor_dlkm/, system_dlkm/, and meta.toml (store as Release attachments in the test data repository for long-term retention, Extracting and storing modules from real devices in validation.md). lunar clean does not delete them
```

## Principles

- Use TOML throughout. Reject all unknown fields so misspelled fields never pass unnoticed.
- Configuration is "declarative". For values available from the source tree (clang and Rust versions and KMI generation), set `"tree"` to accept the value from the tree. An explicit value is an **assertion**. If it differs from the value in the tree, report an error (exit code 4).
- Set explicit values in all source configs in the repository. A branch's toolchain version can change over time. Pinning it lets `lunar sources check` flag upstream changes before they silently change the toolchain.
- All paths in `[layout]` are relative to `kernel_dir` (the root of the kernel source tree).
- In addition to sources and toolchains, `lunar.lock` contains a `vendor` list (each entry has `id`, `url`, and `commit`; an entry of a source repository vendor (one with `ref` in `lunar.toml`) also has `branch` and `ref`, one per KMI branch, and its module groups are in a `group` list, [vendor.md](../spec/vendor.md)). `lunar vendor lock` sets the commit to the local clone's `main` branch commit (it warns if the local work tree has uncommitted changes and still records the committed `main`). For each vendor, `lunar vendor show` compares the locked commit with local HEAD, `main`, and the work tree status and lists the name, namespace, visibility, and branch from the local `vendor.toml`. The old `[vendor]` table format triggers `lock.vendor_table`. The error shows the new syntax with the same commit hash. An entry without `ref` may write `tag` (a tag name: letters, digits, `.`, `_`, `+`, `-` and `/`; `tag` beside `ref` is `config.invalid`): `lunar vendor lock` then locks the commit that `refs/tags/<tag>` of the local clone peels to, without warnings about the work tree or `main`, records `tag` on the row, and refuses a tag that moved since the last lock (`vendor.tag_moved`) or that a cached index pins to another commit (`vendor.index_mismatch`). A row whose `tag` differs from `lunar.toml` is `vendor.lock_mismatch` where the vendor is read ([vendor.md](../spec/vendor.md#the-vendor-list-in-lunarlock)). `lunar vendor lock` also locks the plugins that the vendor's `vendor.toml` declares in a `plugin` list (each entry has `name`, `from`, `path`, `commit` and `permission`), whose permission the vendor's `plugins` level in `trust.toml` caps ([vendor.md](../spec/vendor.md), [trust.md](../spec/trust.md)). A vendor of `lunar.toml` without `ref` is locked at one commit, the `main` of its local clone, and its row has no `branch` or `ref`: `lunar` is the vendor with features, any other such entry a vendor without features that brings only plugins ([vendor.md](../spec/vendor.md#vendors-without-features), [plugins.md](plugins.md)); a `plugin` entry's `from` is `vendor:<id>`, and the plugins a vendor without features declares are locked by the same `lunar vendor lock`.
- The `[lunar]` table of `lunar.lock` pins the tool: `version` (the Cargo version) and `commit` (the build repository commit lunar was compiled from; the CLI's build script embeds it, with whether the tool files `crates/`, `assets/`, `templates/`, `Cargo.toml` and `Cargo.lock` differ from it). Pinning the tool pins the defaults, templates and files compiled into it ([This repository](#this-repository), [lunar.toml](#lunartoml)). The optional `url` names the build repository of the pinned lunar; `lunar lock --tool` always writes it (from `[tool] url` in `lunar.toml`, else lunar's own repository), and a table without it means lunar's own, for `lunar tool install`, the hand-over and the pin check alike. Only `lunar lock --tool` writes the table; it refuses a lunar compiled outside a git checkout or from modified tool files (`lock.tool_unpinnable`). A fetch does not write it. Every command that loads the project compares the running lunar with the pin and fails with `lock.tool_mismatch` on another commit, an unknown one or modified tool files. `--allow-tool-mismatch` turns the error into a warning for testing a tool change; a build for a target that leaves the maintainers (`external = true`, release or beta `--version`) still refuses. `build.json` records `tool = { version, commit, dirty, mismatch }`. Without the table, `lunar check --all` reports `N-TOOL-PIN` in its `pins` section.
- `lunar tool install` builds the pinned lunar into `.lunar/tool/<commit>/bin/lunar` of the project and records it in `$XDG_DATA_HOME/lunar/installed.toml` (`lunar tool list` shows what is installed). When the pin names another lunar than the running one and that lunar is installed for this project, the commands that check the pin run the installed binary instead, with the same arguments, environment, standard streams and exit code, and `LUNAR_DELEGATED=<commit>` in its environment. Only a binary that the record names, built from the repository that the pin names, and whose SHA-256 matches the record is run; a repository other than lunar's own must still be in `trust.toml` at `plugins = "host"`. `lunar lock --tool`, `lunar tool`, `lunar init`, `lunar doctor`, `lunar fmt`, `lunar schema`, `--help`, `--version` and any command with `--allow-tool-mismatch` are never handed over. The hand-over needs `/proc`; without it lunar warns and does not hand over. Without an installed lunar the pin check stops the command with `lock.tool_mismatch` ([spec/commands.md](../spec/commands.md), [spec/trust.md](../spec/trust.md)).
- Lunar reads and writes `lunar.lock` version 4 only: any other `version` is `lock.invalid` before the rest is read, and the hint says how to move a version 3 lock by hand (move each `[plugins] repos` entry of `lunar.toml` into `vendor`, delete the `plugin_repo` table and every `plugin` row whose `from` starts with `repo:`, set `version = 4`, then run `lunar lock --tool` and `lunar vendor lock` and check each plugin's new commit; a version 1 or 2 lock needs a lunar that writes version 3 first). A `plugin` row also has `scope` when its plugin acts on vendors of other repositories (see [plugins.md](plugins.md#scope)). Each `vendor`, `external` and `devices` entry has `from`, who declared it (`project`, `vendor:<id>` or `addon:<url>`). Lunar writes only `project` for those entries so far. A `plugin` entry's `from` is `vendor:<id>`. Every URL that `lunar.toml`, the lock or the project's own files name must be in `trust.toml` at the project root, except for lunar's defaults in their own role. Every command that loads the project checks that (`trust.unconfirmed`). Before it adds or changes a source, a command that writes `lunar.lock` asks in a terminal or refuses an unlisted source without a terminal. The lock's commits pin what the build uses, and a vendor's local clone supplies the objects of the locked commit. Trusting a vendor still means trusting its Makefiles and scripts during the build. See `docs/en/spec/trust.md`.

## Starting a project

`lunar init [DIR]` writes the files of a new project from the templates compiled into lunar
(`templates/project/` of this repository): `lunar.toml`, `trust.toml` (empty), `toolchains.toml`
and one `sources/<id>.toml` per ACK branch, or only the ones named with `--source <id>`. It never
replaces a file that exists, so `lunar init --source android15-6.6` in a project adds that source
and nothing else. It needs no network and writes no lock.

The `lunar.toml` it writes holds placeholder release lines, names the release after the project directory
(`[release] name`, lowercased, characters `uname -r` does not allow turned into `-`) and names no vendor; the project loads
once it names one. Where an index lists the vendors, `lunar vendor add lunar lunar-plugins` adds
them: it fetches and checks each release, asks before it trusts a repository and writes
`trust.toml`, `lunar.lock` and the `vendor` entries ([cli.md](../cli.md#adding-vendors));
`lunar vendor update` and `lunar vendor remove` change them later. Otherwise write the `vendor`
entry (the file holds it in a comment), trust its URL with `lunar trust add <url> --features` (the vendor
`lunar` puts code into the kernel build, which needs `features = true`), then run
`lunar vendor lock`. Then run `lunar doctor`. The source and toolchain URLs of
the templates need no trust in their role ([docs/en/spec/trust.md](../spec/trust.md)).

From then on the files are the project's: loading a project never falls back to lunar's templates.
A profile or board on a source without `sources/<id>.toml` fails with `config.source_missing`, a
project without `toolchains.toml` with `config.toolchains_missing`. Change a source where the
project differs (vendor symbol lists, a pinned clang) like any other file.

`lunar sources diff` compares the project's sources and `toolchains.toml` with the templates of the
lunar that `lunar.lock [lunar]` pins, key by key, so after `lunar lock --tool` it shows what the new
lunar's templates change. `lunar sources diff --apply` takes the template's values, or only those
of the keys named with `--key` (to keep a clang the project pins on purpose, say), keeps the
project's own keys, array items, tables where the template has another type, and comments, and
leaves the change to review in git
([spec/commands.md](../spec/commands.md)).

## lunar.toml

`[general]`, `[container]`, `[ak3]`, `[ccache]` and `[qemu]`, and each of their keys, may be left out: lunar's defaults are the values below (this repository's values when the defaults moved into the tool), so a project writes only what differs. The defaults belong to the lunar version. Sources and toolchain locations have no defaults: a project writes them ([Starting a project](#starting-a-project)). `[policy]` may be left out as well, but its defaults are not this repository's values: each policy that relaxes a protection is off until the project turns it on ([Removing the protected exports list](kmi.md#removing-the-protected-exports-list)). `vendor`, `external`, `[allow]` and `[release]` are the project's own. `lunar config show --resolved` lists every value with where it comes from (`default`, `lunar.toml`, `environment` for `LUNAR_HOME`, or `command line` for `--home` and `--runner`).

```toml
[general]
# Default LUNAR_HOME, relative to the project root
home = ".lunar"
# make -j accepts a number, "half", "all" (0 also means all), or "auto" (all cores when CI=true / GITHUB_ACTIONS=true, otherwise half, with a minimum of 1). --jobs uses the same syntax
jobs = "auto"
# auto | container | host (Isolated build environment in build.md)
runner = "auto"
# Both generator switches (formerly in the [vendor] table) default to false
# generate_modinfo appends the feature and origin tags and the MODULE_* lines that a C module's sources leave out (Module information in features.md). subsystem_menus splits lunar/Kconfig into menus by subsystem
generate_modinfo = true

[container]
# auto | podman | docker
engine = "auto"
# Image name. The full reference is localhost/<image>:<first 12 characters of the Containerfile sha256>
image = "lunar-build-env"
# Container storage driver (overlay | vfs). Use vfs (slower and uses more space) if overlay is unavailable
storage_driver = "overlay"

[ak3]
# Branch, tag, or 40-character commit. `lunar ak3 fetch` resolves it to a commit and writes it to [ak3] in lunar.lock (AnyKernel3 packaging in packaging.md)
ref = "master"
repo = "https://github.com/osm0sis/AnyKernel3"

[policy]
# Delete the protected exports list in profile builds (Removing the protected exports list in kmi.md); lunar's default is false
remove_protected_exports = true

[ccache]
enabled = true
# Size limit for each cache directory per source and toolchain
max_size = "5G"

[qemu]
# Boot the new Image in QEMU at the end of `lunar build` (QEMU in validation.md). Defaults to true and may be omitted. `--no-qemu` disables it only for this run
boot_after_build = true
# sha256 of the .deb, as listed in the trixie Packages index. The download must match (QEMU in validation.md)
busybox_sha256 = "c833be48abfa16bc19c4966ec93e289ff1ce5d2f1476cad3a57bd105378cd15c"
# busybox-static 1:1.37.0-6+b9 (trixie, arm64). The snapshot.debian.org URL is permanent. The deb.debian.org pool removes old versions
busybox_url = "https://snapshot.debian.org/file/6d31276d7d9ae8fd1fd27b9b368bef89e7677d62"

# Where to get vendor repositories. The vendor.toml at the root of each vendor repository describes its contents (docs/en/spec/vendor.md).
# lunar holds the features; an entry with ref is a source repository with module groups, locked
# once per KMI branch from ref ({branch} is the KMI branch); any other entry without ref is a vendor
# without features (plugins only), locked at one commit, the main of its local clone. An entry without ref may
# write tag = "<release tag>" to lock the commit that the tag peels to in its local clone instead. The old [vendor] table triggers
# config.vendor_table.
# local specifies the local clone relative to the project root. `lunar vendor lock` and default builds read it. Record url in lunar.lock
vendor = [
  {
    id = "lunar",
    local = "../lunarkernel_vendor_oss",
    url = "https://github.com/Lunation-Studio/lunarkernel_vendor_oss",
  },
  {
    id = "lunar-plugins",
    local = "../lunarkernel_plugins_oss",
    url = "https://github.com/Lunation-Studio/lunarkernel_plugins_oss",
  },
]

# Optional. Device data repositories: the metadata of stock module sets, whose archives `lunar devices fetch`
# downloads and imports. `lunar devices lock` records the commit of ref in lunar.lock (docs/en/spec/devices.md)
devices = [
  {
    ref = "main",
    url = "https://git.example.com/device-data",
  },
]

# Optional. More index repositories to search after the official one (`lunar`), in this order.
# name: lower-case letters, digits and -, unique, not "lunar". url: https, not the official index,
# listed once; each needs an entry in trust.toml (Reading indexes in docs/en/spec/index.md)
index = [
  {
    name = "example",
    url = "https://git.example.com/lunar-index",
  },
]

# Optional
[plugins]
# Plugin search directories relative to the project root. This is the default. Skip directories that do not exist (Build pipeline plugins in plugins.md)
paths = ["plugins"]

# Optional. Levels of findings for everyone who builds the project ([lints] below)
[lints]
W-DESC = "allow"
W-EXPR = "warn"
notes = "allow"

[release]
# Required. The product name: `{name}` of the channel templates, `-<name>` of `uname = "lunar"` and the build
# user (KBUILD_BUILD_USER). `lunar init` writes the directory name
name = "lunar"

# Optional. Without it: stable and beta ("{name}-<channel>-{yymmdd}.{n}-g{commit}") and nightly (Kernel version string (uname -r) in versions.md)
channels = {
  nightly = {
    uname = "{name}-nightly-{yy}w{ww}{x}-g{commit}",
  },
  nova = {
    external = true,
    uname = "{name}-nova-{yymmdd}.{n}-g{commit}",
  },
}

gki = {
  package_prefix = "LunarKernel-GKI",
  public_repo = "Lunation-Studio/lunarkernel_gki_oss",
}

ogki = {
  install_warning = "Only for OnePlus/OPPO/realme ogki devices. Flashing on a standard GKI device will corrupt f2fs data. After that, only ogki kernels will work",
  package_prefix = "LunarKernel-OGKI",
  public_repo = "Lunation-Studio/lunarkernel_ogki_oss",
}
```

`[tool]` is optional. Its `url` names the build repository of the lunar this project pins, for a fork. It must be an accepted repository URL. `lunar lock --tool` writes it to `[lunar] url` in `lunar.lock`, and from then on the lock names the repository. `lunar tool install` builds from `[tool] url` only when the lock pins no lunar. A build repository other than lunar's own needs `plugins = "host"` in `trust.toml`. See [source trust](../spec/trust.md).

`[tool] local` is an optional path to a local build repository clone, relative to the project root. It supplies the locked commit when a command plugin reads the `lunar` source. Use `--lunar-dir` to supply a working tree. See [Command plugins](plugins.md#command-plugins).

### [lints]

The optional `[lints]` table sets the level of findings for everyone who builds the project. Each key is a code (`W-DESC`), `lints` (every lint) or `notes` (every note); each value is `"allow"` (hide), `"warn"` (report as a warning) or `"deny"` (report as an error).

- A lint is an error by default: `"warn"` lowers it and `"allow"` hides it.
- A warning stays a warning; `"deny"` raises it to an error. `"allow"` of a warning is refused.
- A note can be hidden (`"allow"`) or raised (`"warn"` or `"deny"`).
- An error-class code takes no adjustment. A code that does not exist, an error-class code or a value that its class does not take is `config.invalid`.
- Within the table, a code beats `lints` or `notes`. `LUNAR_WARN` and `LUNAR_ALLOW` beat the table, and `--warn` and `--allow` beat both.
- `lunar check --all --strict` and a `CI` environment variable that is set to anything but empty, `0` or `false` keep every lint an error whatever the table says.

The class of each code is in [errors.md](../spec/errors.md); `lunar explain <code> --kind code` shows the level now.
