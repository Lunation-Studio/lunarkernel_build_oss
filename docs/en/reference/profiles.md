# Profiles

Chinese copy: [profiles.md](../../zh-CN/reference/profiles.md).

The format of a build profile, `profiles/<name>.toml`.

A complete description of "what to build" for one build. Example (`profiles/gki-android14-6.1.toml`):

```toml
name = "gki-android14-6.1"
features = [
  "core/hooks",
  "core/info",
]
tag = "android14-6.1-2025-06_r17"

# Optional: a table that a plugin claims (Plugins in plugins.md). Our vendor's module
# blocklist plugin registers these keys (Kernel-side module blocklist in build.md).
[modules]
# Shared lists of the vendors, blocklists/<name>.toml
block_lists = ["qcom-debug"]

# Optional, only with uname = "lunar": {name} of the release channel templates for this profile,
# instead of [release] name in lunar.toml (Kernel version string (uname -r) in versions.md)
[release]
name = "lunar"

[package]
# Package only if this section is present. kernel_string is required and must contain only printable ASCII and no single quotes.
ak3 = {
  kernel_string = "LunarKernel",
}
```

An explicit `tag` that matches exactly one source's `[repo] tag_glob` supplies `source`. Omit `source` in that case. Writing a different source is `E-DERIVED`. With `tag = "latest"` (the default) or with zero or multiple matches, the profile needs a source from its own file or its parent. A child can switch the source by writing a tag that matches a different source. Write the resolved tag to `lunar.lock`.

`flavor` defaults to the source's flavor and must match it when set. `targets` defaults to the source's `[build] targets`. `uname` defaults to `"lunar"` and also accepts `{ stock = "..." }` ([Kernel version string](versions.md)). `patches` names files relative to the project root and applies them after feature patches. AnyKernel3's `image` defaults to `"Image"`, the only supported image type.

With the optional fields `device = "<model>"` and `stock = "<firmware>"`, written together (a file of `boards/device/<model>/stock/`; one without the other is an `E-BOARD` error), the merged device description supplies features, config values, and the keys of plugins that the board files write ([Board layers](boards.md)), `source` selects the branch for that model, and `stock` selects the stock layer, its OEM OS version layer and the module set `<model>-<firmware>`. Profiles without `device` keep their existing behavior. In the configuration repository the popsicle daily `gki-android16-6.12-xiaomi` and `aurora-android17-6.18` set `device`, and the popsicle candidates extend the daily profile.

In a `features` array, a bare name keeps the inherited mode, which defaults to `builtin`. Write `{ name = "x", mode = "module" }` for a module or set `mode = "builtin"` to override an inherited module mode. See [Module mode](build.md#module-mode).

`features` may also be a table keyed by feature ID, the form the board layers use ([Board layers](boards.md)):

```toml
features = {
  "core/hooks" = {},
  "core/info" = { mode = "module", config = { level = 2 }, params = { depth = 3 } },
}
```

An entry accepts `mode`, `config` and `params` only. `config` gives values to options of the feature's `config.toml` and overrides its `[preset]` key by key (a later layer's value wins); an option the feature does not have or a value that does not fit the option's type is a config error. A built-in feature gets the values in the features fragment, a module feature in its make arguments; a `module_kconfig` module with values written in a layer also gets its options in the fragment, with its tristate enable as `m`. Without layer values the fragment and the make arguments are what they were. `params` gives values to the feature's run-time parameters, including entries derived from its sources ([Checking features (manifest.toml)](features.md#checking-features-manifesttoml)); they are merged into the kernel command line as `<object>.<param>=<value>` ([Board layers](boards.md)), which is checked and shown; a build writes them to `dist/<id>/cmdline.txt`, not into an image. An unknown name or a value that does not fit the parameter entry produces `E-PARAM` and stays off the merged command line. The entries of a table have no written order: the merge orders them by ID before the relations sort ([Board layers](boards.md)).

`[defconfig]` sets kernel symbols: keys are symbols without `CONFIG_`, values are what follows `=` (`[defconfig] LOCALVERSION_AUTO = "n"`). It replaces `config`: a non-empty `config` array still works and gives a `config.deprecated` warning, and writing both `config` and `[defconfig]` is an error. A feature's own options go in its `features` entry, not in `[defconfig]`.

`cmdline = { <parameter> = "<value>" }` adds parameters to the merged kernel command line ([Board layers](boards.md)), which is checked and shown; a build writes what it adds to `dist/<id>/cmdline.txt`, not into an image. `true` writes a parameter without a value (`false` is an error: leave the parameter out). The parameters of one table are emitted in alphabetical order, the order the format keeps table keys in. The profile's `cmdline` merges after the board layers' ([Board layers](boards.md)).

The optional field `exclude = ["<feature ID>", ...]` removes features from the merged result. It accepts IDs or aliases and takes the union with the device layer's `exclude` ([Board layers](boards.md)). It applies only when `device` or `extends` is set. Setting `exclude` with neither is a config error. Entries must be valid feature IDs and must be unique.

The `[unsafe]` table and the other tables that plugins claim hold the keys that plugins register ([Profile keys](plugins.md#profile-keys)). lunar does not know these keys itself: a key that no plugin of the project or of the locked vendor registers is a config error, and only a profile (and the profiles it extends) can write them, not the board layers. `[unsafe]` holds unsafe keys only ([Unsafe keys](plugins.md#unsafe-keys)). Each is a bool that defaults to `false`, so a profile writes `[unsafe] force_module_load = true` to turn one on and leaves the table out otherwise. A profile that turns one on cannot use `uname = { stock = ... }`. `lunar profile show --resolved` lists the keys a profile writes, with the plugin and the file and line of each value ([Profile keys](plugins.md#profile-keys)).

A profile can live in a subdirectory of `profiles/`; its name is then the path without `.toml` (`profiles/test/sched-base.toml` is `test/sched-base`, and `name` must say so). The optional field `extends = "<profile>"` starts the profile from another one, its parent, which may itself extend one: a chain has at most five profiles, and a cycle, a missing parent or a longer chain is a config error. Each profile of a chain must be complete after its own merge, and `name` and `extends` stay each file's own. The merge goes from the base of the chain to the profile and follows the board layers ([Board layers](boards.md)), each file being one profile layer: a scalar the child writes (`source`, `device`, `stock`, `flavor`, `tag`, `uname`, `targets`) replaces the parent's, including a value equal to the default; a table (`[defconfig]`, `cmdline`, `[release]`, `[unsafe]`, `[package.ak3]`) merges key by key, the child's value winning and a key keeping its place; every file of the chain that lists `features` writes them the same way, a table or an array (a mix is a config error); a table merges by ID and an array takes the parent's entries and then the child's new ones, a feature keeping the place and origin of the first file that lists it, while the last `mode` written wins and `config` and `params` merge key by key; `patches` takes the parent's entries and then the child's new ones, and the keys of plugins merge as each key's `merge` says ([Plugins](plugins.md)); the lines of the deprecated `config` arrays follow one another, so that a later line for a symbol wins as in a build. The child's `exclude` removes features of the profiles before it; without `device`, an entry that names none of their features (by the name they write) is a config error, and a file listing a feature that an earlier file excludes is a config error with or without `device` (with `device`, also when the `exclude` names it by an alias). With `device`, every file's `exclude` also applies to the device layers. `lunar profile show` prints the merged profile, and `--resolved` gives each item the file it comes from. The build ID of a profile in a subdirectory writes `+` for `/` (`test+sched-base-...`).

`lunar check --all` reports `W-REDUNDANT` at a profile write that repeats the value lunar uses when it is omitted. This covers the scalars above, empty lists, false `[unsafe]` keys, `ak3` fields, explicit builtin modes, and `[defconfig]`. A write of a default value can still be needed to override a different inherited value. For `[defconfig]`, lunar compares with the preceding layers or the actual `lunar-features.config` value. An off preset can put `n` in that fragment, so a profile may need to write `y` to turn a feature on.

Names in `features` can be nested feature IDs (1 to 6 lowercase `[a-z0-9_]` components joined by `/`). Using an alias (an old name) in a profile's `features` is an error (specification [Fetching source code](sources.md#fetching-source-code)). Aliases are only for reading old `build.json` files, `lunar vendor` commands, and the device layer. The device layer emits a WARNING when it encounters an alias. An alias can expand to multiple IDs, sorted by ID.

Directory layout: vendor Rust samples use `tests/rust/<name>` (the IDs have no
`lunar_` prefix; their module names keep it); comparison harnesses for the Xiaomi
features use `oems/xiaomi/tests/<subsystem>/*_harness`, with the shared scripts in
`tests/compare/lib/`. The vendor keeps no aliases for features it moved (the former
`samples/...` IDs, the Xiaomi features before they moved under `oems/xiaomi/`, and
the IDs before the by-function layout): an old ID is an unknown feature, and the
error suggests close IDs, among them a feature that kept its directory name. Aliases accept the same one-to-six-component syntax as IDs.
Feature discovery walks directories recursively and needs no
special top-level registration. `rust/lunar` keeps its feature ID, with Rust
sources in `src/`, C helpers in `csrc/`, bindgen inputs in `bindgen/` and build
checks in `scripts/`. Native compile-fail controls live outside the feature at
`tests/rust/compile_fail/`. Generated `feature` modinfo always
carries the canonical ID, so a moved harness reports its new ID.

Example for a specific device model:

```toml
name = "foo-android14-6.1"
source = "android14-6.1"

# Copy the part of the stock uname -r after the kernel version verbatim
[uname]
stock = "android14-11-g0123456789ab"

[package]
ak3 = {
  kernel_string = "LunarKernel",
}
```

Example profiles in a project:
- `gki-android14-6.1` builds both `core/hooks` and `core/info` in and sets `[modules] block_lists = ["qcom-debug"]`, a key of the vendor's module blocklist plugin. All 6.1 profiles reference this list.
- `gki-android14-6.1-modules` is **for testing / demonstration**. It uses `features = ["core/hooks", { name = "core/info", mode = "module" }]` to verify module builds, signing, and static module checks ([Module mode](build.md#module-mode), [KMI gate](kmi.md#kmi-gate)).
- `gki-android14-6.1-forceload` uses the same features as `gki-android14-6.1` and adds `[unsafe] force_module_load = true` ([Force loading (unsafe key force_module_load)](kmi.md#force-loading-unsafe-key-force_module_load)). The kernel version string and the package name end with `-forceload`.
- `gki-android14-6.1-xiaomi` is specific to the Xiaomi 6.1 model (aurora). It adds `oems/xiaomi/mm/zram/extm` to `gki-android14-6.1` (built-in Xiaomi ExtM zram and zsmalloc replace the stock `zram` and `zsmalloc` modules, see the vendor repository README). Only device-specific profiles like this carry changes to the memory path. Generic profiles omit them.
- `gki-android16-6.12-xiaomi` extends `gki-android16-6.12` with a Xiaomi zram feature for the popsicle model.

lunar does not read `[modules]` itself: the plugin that registers its keys checks them. The keys' types check the entries (`block` holds module names, `block_lists` names), and a key that no plugin registers is an error. Our vendor's plugin also requires each referenced list to be in exactly one vendor.

Planned fields include `[kmi] mode = "enforce" | "report"` ([KMI gate](kmi.md#kmi-gate)) and `[verify] qemu_boot / module_sets` ([Validation](validation.md)). Until then, using any of these fields causes an unknown-field error.
