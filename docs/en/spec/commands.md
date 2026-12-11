# Inspection commands

Status: started; pre-1.0. Chinese copy: [commands.md](../../zh-CN/spec/commands.md).

These commands answer questions about a build without compiling anything. Each prints text by
default and one JSON document with `--json`. Every JSON document is an object whose first field is
`schema_version`; a field is never renamed or given another meaning without raising it. A command
whose result is a list puts it under a named field (`plugin list`: `plugins`; `plugin fetch`: `vendor_plugins`, or `global_plugins` with `--global`;
`devices lock` and `devices show`: `repositories`; `external lock`,
`external fetch` and `external show`: `externals`; `vendor lock`: `vendors`;
`vendor render`: `files`; `profile list`: `profiles`). The JSON Schemas
that `lunar schema` prints are the exception: they are printed as they are. Errors use the codes
in [errors.md](errors.md).

## Levels of findings

Every code of a finding has a class (`error`, `lint`, `warning` or `note`) that gives its default
level ([errors.md](errors.md#classes-and-levels)). The global options `--warn <code|lints>` and
`--allow <code|lints|notes>` (both repeatable), the environment variables `LUNAR_WARN` and
`LUNAR_ALLOW` (comma-separated, same values) and the `[lints]` table of `lunar.toml`
([project.md](../reference/project.md#lints)) adjust it, in that order of precedence. A lowered
lint is printed with level `warning`, a hidden finding is not printed, and the report ends with
summary lines that count both. In every JSON document that lists findings, each finding has
`class` (the class of its code) and `downgraded` (true when an adjustment lowered it), and the
document has `suppressed`: an object that maps each hidden code to the number of findings hidden.
`schema_version` does not change.

## `lunar build --plan`

```sh
lunar build <profile> --plan [[--channel <name>] [--day-number <N>] | --version <v>] [--until <step>] [--vendor-dir [<id>=]<dir>]
```

Prints what `lunar build` would use and do, then stops: no source is fetched and nothing is
compiled. Plan-time errors (feature relations, KMI slots, branch support) are reported the same way
the build reports them, with the same codes. The plan runs the build's preflight, the checks that
need only the project, the vendor sources, `lunar.lock` and the device's stock module set
(`E-PATCH-OVERLAP`, `E-SLOT-STOCK`, `E-REPLACE-STOCK`, `E-MODULE-NAME`,
`E-FLAVOR`, `N-TOOL-PIN`, `W-TOOL-PIN`; [errors.md](errors.md)): a preflight error fails the plan as
it fails the build, before the build fetches a toolchain or a kernel source, with the code, `at`,
`why` and `hint` of the first error and every error in the message. The plan resolves the features
the way the build does, which includes the checks of module groups that lunar builds (one consumer
of the groups, the embed plugins that the selected features name, module sets named, each once), and checks the release
line (`E-FLAVOR`) of every module set of the device that the locked device data repository knows.
It reads no installed module set and clones no source. The stock checks run when the stock status of [devices.md](devices.md#stock-status) is
`checked`, `local` or `partial` (without complete load lists); `E-FLAVOR` reads the release line
of a module set that a fetched data repository provides from its `meta.toml`, installed or not;
otherwise (no device, a data repository not locked or not fetched, a module
set that is not installed or differs from its data repository) they do not run, and with incomplete load lists the checks of loading modules do not;
an `N-UNCHECKED` note says so. `--plan` cannot be combined with `--keep-work` or
`--require-qemu`. `--channel` picks the release channel of `[release] channels` in `lunar.toml`
(`nightly` when left out); `--version` selects the uname format of product versions instead and
cannot be combined with `--channel`. The plan renders the channel's template as the build would,
without taking the weekly count `{x}`, which only a successful build records; `{n}` reads the
release tags of the line's public repository over the network, unless `--day-number <N>` (from 1)
gives it; then nothing is read. `--day-number` cannot be combined with `--version`, and a channel
whose template has no `{n}` refuses it (`release.day_number_unused`). A build for an external channel
or for a release or beta `--version` fails with `release.private_features` when it selects
private features (by each feature's own `visibility`, otherwise its vendor's), and with
`toolchain.system_external` under `--toolchain system`.

The JSON document (`schema_version` 1):

| Field | Meaning |
| --- | --- |
| `profile`, `source`, `branch` | The profile, its kernel source and the source's kernel branch. |
| `device` | The device of the profile, or `null`. |
| `vendors` | The vendors the build uses, those of its features and the vendors they require: `id`, `dir` (`""` for the root vendor), `member_of` (the root vendor's ID, absent for the root), `namespace`, `visibility`, `source` (the commit or working tree read for its repository) and `features` (how many of the build's features belong to it). |
| `features` | The build's features in build order: `id`, `vendor`, `repository` (the entry ID of the repository the feature comes from; left out for lunar's), `mode`, and `layer` (`soc`, `oem`, `os`, `device`, `stock`, `profile`, `key`, `plugin` or `auto`) and `file`, from the first reason it is in the plan. `selected_by` lists every reason, in the order layer, key, plugin hook, auto: `{ "layer", "file", "line" }` (the profile or a board layer), `{ "key", "plugin", "origins" }` (a key whose value is not its default; `origins` are `file:line`), `{ "plugin", "file" }` (a plan hook; `file` is its plugin.toml, as a path in the plugin's vendor repository or in the project for a project plugin) and `{ "auto": true }` (a dependency or a capability provider). `layer` and `file` come from the first reason; a feature that a key selects has the layer `key`, one that a plan hook selects the layer `plugin` (before, both showed `auto` with `<id>/manifest.toml`). |
| `patches` | The kernel patches in the order they apply: `origin` (the feature or layer that adds it), `vendor`, `path` and `files` (the kernel files it touches). |
| `patch_overlaps` | Kernel files that more than one patch touches: `file`, `origins` and `vendors`. Two features of which neither is ordered after the other (`requires`, `optional`, `after` or a layer's `requires`, directly or through other features) are also an `E-PATCH-OVERLAP` finding of `preflight`. |
| `module_groups` | The module groups that lunar builds in this build, by ID: the source repository groups whose `group.toml` has `[msm]` (`builder = "lunar"` in `lunar.lock`) and the groups of the board layers that are directories of the vendor repository. The other source repository groups (`builder = "scripts"`), which the scripts build, are not listed; `lunar profile show --resolved` shows them. |
| `embed_hooks` | The embed plugins a build would run, by name: the embed plugin that each selected builtin feature with `generated` entries names ([The embed stage](../reference/plugins.md#the-embed-stage)). The plan runs none of them. `[]` when there are none. |
| `channel` | The release channel: `name`, `external`, `template` (its `uname` in `lunar.toml`) and `uname` (the rendered template, which is also the build's version; a profile with a stock `uname` keeps the stock string in `uname -r`). `null` with `--version`. |
| `uname_suffix` | `uname -r` after the kernel version, such as `-android16-6-lunar-nightly-26w47a-g1a2b3c4d`. |
| `steps` | The steps the build would run, in order: `step` and, when the step runs only sometimes, `condition`. |
| `preflight` | The preflight's `findings` (warnings and notes; an error fails the plan): `code`, `level`, `class`, `downgraded`, `message`, `at`, `why`, `hint`, warnings first; `unchecked`, the checks that did not run and why; and `stock`, the stock status of [devices.md](devices.md#stock-status) (`status`, `set`, `url`, `commit`, `reason`), which says whether the stock module checks ran and against which locked module set. |
| `warnings` | The warnings the build would print, including preflight findings, `N-UNCHECKED` notes and `N-OFF` when an active built-in feature leaves out an optional target of an absent vendor or an entry of a plugin's `requires` is not met in the plan (`<code> <level> <at>: <message>`). The stock symbol findings of the module build (`E-STOCK-SYMBOL`) come only from `lunar build`, in `build.json`. |
| `suppressed` | The findings that `--allow`, `LUNAR_ALLOW` or `[lints]` hide: each hidden code with its count. |

Step names are stable: `resolve`, `toolchain`, `ak3`, `fetch-source`, `baseline`,
`prepare-tree`, `configure`, `compile`, `module-groups`, `sign`, `embed`, `build-pass2`,
`kmi-check`, `package`, `qemu-boot`. The four steps from `module-groups` to `build-pass2` appear
only when the device selects module groups that lunar builds. `--until` cuts the list where the
build would stop.

The text output of `build --plan`, `profile show --resolved`, `device show --resolved` and
`explain` shares one layout: a line that names the profile, device or subject, its `key: value`
lines indented by two spaces, then sections, each a lowercase heading with an indented table. A
device reads `<device> (branch <branch>)`; a vendor cell holds only the vendor ID, and a
`REPOSITORY` column (the `lunar.toml` entry of the repository, `lunar` for lunar's own) appears when
a feature comes from another repository. `build --plan` and `profile show --resolved` end with a
`findings` section with every finding and its code. With `--json`, `profile show --resolved` still
reports its findings on stderr.

## The build record of module groups

A build with module groups that lunar builds ([Vendor module groups](../reference/build.md#vendor-module-groups-module_groups)) records these fields in `build.json`. Without such groups `embedded` is `[]` and `module_groups` is absent.

| Field | Meaning |
| --- | --- |
| `embedded` | Every blob the embed stage wrote, in order: `feature`, `module`, `group` (`id`, the directory ID, and `name`, the `id` of its `group.toml`), `raw_sha256` (the module as the group build made it), `sha256` and `size` (the signed module, which the kernel decompresses), `zst_sha256` and `zst_size` (the blob), `plugin`, `from`, `revision` and `origin` (`locked` with the vendor commit as `revision`, or `worktree` with the content digest of the plugin directory). |
| `plugins` | By plugin name, an object by hook stage: `configure` and `embed` hold the `record` the plugin gave at that stage, and `log` is the sha256 of the round-2 log that lunar copied to `logs/<plugin>.embed-2.json`. A plugin with nothing to record at any stage has no entry. The plugin of the Rust runtime's `scan` stage has a `scan` object here in every build of a vendor that provides the runtime, with or without module groups: `schema_version`, `from`, `origin` (`locked` or `working-tree`), `revision`, `gates`, `units`, `outside`, `covered`, `inputs` and `findings`, which [The scan stage](../reference/plugins.md#the-scan-stage) describes, and, when it scanned features and the build compiled them, an `inspect` object: `schema_version`, `origin`, `revision`, `gates`, `units` (the scanned features with a directory of their own, and `image`), `contributors`, `counts` by unit (`probes`, `signature_objects`, `slots`, `legacy_entries`) and `pass`, which [The inspect stage](../reference/plugins.md#the-build-record) describes. |
| `module_groups` | The groups the build made, in order: `dir` (the group's ID), for a group of a source repository vendor `vendor`, `branch` and `commit`, `msm` (the msm kernel build the group was built against: `commit`, cache `key`, `cache_hit`, `seconds`, `out`, `out_bytes`) and `members` (the member names). It has no `checks`: the checks of the groups are the embed plugin's, and what they found is in its log. |

`logs/module-groups.json` has the same groups. The top-level `module_swap` of earlier builds is gone. The phases `embed-1` (round 1), `module-groups`, `sign`, `embed` (round 2) and `build-pass2` appear under `phases`, and the embed plugins' logs (`<plugin>.embed-1.json`, `<plugin>.embed-2.json`) are in `logs/`.

## `lunar build --bless`

```sh
lunar build <profile> --bless --vendor-dir [<id>=]<dir>... [<build options>]
```

Builds as `lunar build` does and writes the kernel types it derives into the goldens
`abi/kernel-types.txt` of the vendor working trees instead of failing on a difference: the
goldens of each repository with features go to the tree given for it. The goldens of every batch
(the Image, and each module) are written once, at the end of the build, after it succeeds or
fails. A golden of a repository read from its locked commit that would change makes bless write
no golden at all ("pass --vendor-dir <id>=<dir> to bless <id>"): a build that succeeded then fails
with `vendor.bless_failed`, and a build that failed keeps its own error, with the refusal as a note
([features.md](../reference/features.md#kernel-types-abikernel-typestxt)). It excludes `--plan`
and `--until`. The JSON document of a build that succeeds has one more field, only with
`--bless`; a build that fails prints the files it wrote as notes before its error:

| Field | Meaning |
| --- | --- |
| `blessed` | The goldens written or removed, in order: `file` (relative to the working tree of its repository) and `action` (`written` or `removed`); `[]` when nothing changed. |

## `lunar dev`

```sh
lunar dev start <profile> [<feature>...] [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar dev new <feature> [-m <message>] [-a] [--profile <profile>]
lunar dev status [<profile>]
lunar dev export [<profile>] [--renumber] [--dry-run]
lunar dev remove [<profile>] [--force]
```

`start` uses the profile's source tag and the vendor working tree. It creates an independent Git
repository in `.lunar/dev/` under the project, with `/` in the profile name encoded as `+`.
A session is about one repository with features: lunar's, or the one `--vendor <id>` selects (or
the ID of `--vendor-dir <id>=<dir>`; [Commands of one repository](#commands-of-one-repository)).
It takes the profile's features of that repository; a named feature of another repository is
`cli.argument_invalid`. The patches of the profile's features of another repository are read from
that repository's locked commit and applied in base commits; they are never exported. `export`
writes feature patches only below the features of the session's repository, and the profile's own
patches into the project, as in a session of lunar's repository. The other commands read the
repository from the session.
For the other commands, an explicit profile takes precedence over the current directory, which
takes precedence over the single existing dev tree. `new` passes `-a` and `-m` through to Git and
uses the user's Git configuration. Git's commit output goes to stderr.

Every JSON document starts with `schema_version` (`1`).

| Command | Fields |
| --- | --- |
| `start` | `profile`, `source`, `tag`, `base` (commit), `tree` and `vendor_dir` (absolute paths), `selected` (feature IDs in build order or `null` for all owners), `patches` and `commits` (counts), and `vendor` (the session's repository, left out for lunar's). |
| `new` | `commit`, `feature` (canonical ID), `in_order` (whether the previous commit's owner permits appending the new commit). |
| `status` | `profile`, `source`, `tag`, `base`, `tree`, `vendor_dir`, `dirty` (tracked edits or an unfinished Git operation), `untracked` (paths), `commits`, `removed`, `other_branches`, `problems`. |
| `export` | `profile`, `dry_run`, `written` (modified patches), `added` (new patches), `removed` (dropped patches), `renamed` (`from`, `to`), `unchanged` (count of unchanged individual patches at their original paths), `other_branches`, `commits_rewritten` (count, projected during a dry run). |
| `remove` | `profile`, `removed` (absolute path of the deleted dev tree). |

Each `status` commit has `commit`, `subject`, `owner`, `path` (when it has an existing patch) and
`state` (`unchanged`, `modified`, `new` or `base`). Owners are `feature:<id>`, `profile`
or `base:<id>`. `status.removed` entries have `owner` and `path`. `other_branches`
entries have `owner` and `branches` (other manifest keys). A `problem` has `code`, `message` and
`commit` when applicable. Patch paths are relative to the vendor root, or to the project root for
profile patches. Manifest paths are relative to the vendor root.

`status` reports analysis problems with exit 0. `export` refuses them with exit 3 and the first
problem's code. It verifies that the planned queue reproduces each commit and HEAD, including in a
dry run. A commit message that `git mailinfo` would cut short when the patch is read back (a line
`---`, a diff or a scissors line in the body) is `dev.commit_invalid`. Export leaves manifests
alone, so an export that would change what a feature manifest must say is `dev.commit_invalid`
too: adding the first or removing the last patch of a branch of a feature without objects (its
patch directories are its `support.branches`), or changing the cherry-pick lines of a backport so
that `origin.basis` has no value or a written one repeats them. A written key that the export
only makes redundant is refused while `W-REDUNDANT` is an error. The check runs again under the
export lock, against the other branches' patches as they are then. Files marked
assume-unchanged or skip-worktree count as tracked changes (`dev.dirty`). `remove` refuses
unexported work or an unsafe tree with exit 3 unless `--force` is given. Even with `--force`, it
deletes only a directory that `start` marked as this project's dev tree of the profile
(`.git/lunar-dev.lock` names both); any other directory gives `dev.not_started`. `start` makes the
tree in a hidden directory next to it and renames it into place when it is complete, so a failed
`start` leaves nothing behind; `start` also deletes hidden directories that killed `start` runs
left. Making, renaming and deleting trees wait for the lock `.lunar/dev/.lock`, which projects that
share the directory share too. A command that finds the tree or a directory that an export writes
to locked by another `lunar dev` command fails with `dev.busy`.

While it writes, `export` locks the vendor and project directories, so an export from another dev
tree into the same directories fails instead of interleaving. It first saves the files it replaces
or deletes in `.git/lunar-dev.backup/` of the dev tree, named by their sha256. The next dev command
completes an interrupted export when all its outputs are present and HEAD is unchanged, and
discards it when no file was written. Otherwise it changes nothing and fails with
`dev.vendor_changed`, listing for each file whether the export wrote it and how to undo that (copy
back the saved file or delete it), or `dev.history` when the files are written but HEAD moved or
another branch is checked out. See [Editing patches with lunar dev](../reference/features.md#editing-patches-with-lunar-dev)
and [error codes](errors.md#codes).

## `lunar explain`

```sh
lunar explain <subject> [--kind feature|symbol|module|code] [--profile <name>] [--vendor-dir [<id>=]<dir>]
```

Explains where a subject comes from. The subject is a feature ID or alias, a Kconfig symbol (the
`CONFIG_` prefix is optional) or a module name (`.ko` is optional). When it could be more than one
kind, `--kind` chooses; without it the command fails with `explain.ambiguous`. A subject that
matches nothing fails with `explain.unknown_subject`.

The text output of a feature starts with `vendor:` and `visibility:` lines (and `repository:` for another repository than lunar's), has a `plugin: <name> (vendor <id>)` line when it names a plugin, and lists the features that name it (`named by`) and the layer lines (`layers`) as tables; with `--profile`, the `LAYER` of a feature that a plugin or a key selected is `plugin <name>` or `key <key> (plugin <name>)`.

`lunar explain <code> --kind code` explains the code of a finding (`W-DEP`, `tool.missing`): its class,
its default level, its level now (with the adjustments of this run and the project's `[lints]`),
how to adjust it, and its one-line summary. `--kind code` is never guessed: a subject without it is
a feature, symbol or module. A code that no finding has fails with `explain.unknown_subject`; a
command error has no level to adjust. The JSON document has `code`, `class`, `summary`,
`default_level`, `level` (`null` when hidden), `downgraded`, `strict` and `adjust`.

The JSON document (`schema_version` 1) has `subject`, `kind` and `definition`:

- a feature: `id`, `plugin` (`name` and `vendor`: the plugin the feature names in its manifest.toml, left out when it names none), `repository` (the entry ID of the repository the feature comes from, left out for lunar's; text shows it after the vendor), `vendor` (`id`, `namespace`, `visibility`: the feature's effective visibility, its own or else its vendor's, and `visibility_source`: `feature` or `vendor`), `aliases`, `origin`
  (`kind`, `vendor`: the upstream the code came from, which is not a lunar vendor, and `reference`:
  the implementations an original feature consulted, left out when it names none; text shows one
  `reference` line per entry), `branches`,
  `modes`, `relations` (`requires`, `optional`, `corequires`, `after`, `conflicts`,
  `replaces_modules`: the modules `[stock] replaces` names, with `true` resolved to the feature's
  objects), `off` (messages about relations to absent optional vendors, omitted when empty and
  shown after relations in text), `required_by` (features that name it: `feature`, `vendor`, `relation`) and
  `layers` (layer lines that name it: `file`, `line`, `text`) and `derived`
  ([Derived and default values](../reference/features.md#derived-and-default-values)): `modules`
  (one per object: `name`, `dir`, empty when the root source is at the feature root, `entry`,
  `exports` (`name`, `gpl`) from the export golden `abi/expected-exports.symvers`, `params` (the
  parameter names) and `glue` (the number of entries of each kind)) and `fields` (each derived,
  default or overriding value: `key`, `value`, `origin` (`derived`, `default` or `override`),
  `derived` (the derived value an override replaces) and `from`, `{ file, line }` or `{ rule }`).
  An implicit entry has key `params.<name>` and value `source declaration`, with `from` pointing to
  its first declaration. Derived parameter descriptions are plain text. The text output shows the fields in
  a `derived` section after the layers: one line `<key> <value> ← <origin>` per value, then one
  block per module with its entry, exports, glue and parameters;
- a symbol: `symbol`, `defined_by` (`feature`, `vendor`, `option`) and `mentions` (layer and
  fragment lines that name it);
- a module: `module`, `built_by` (`feature`, `vendor`, `object`) and `replaced_by` (`feature`,
  `vendor` and `relation`, which is `replaces_modules`).

With `--profile`, `in_profile` says whether a build of that profile has the subject: `profile`,
`branch`, `present`, `features` (for a feature: `id`, `vendor`, `repository` (left out for lunar's), `mode`, `role`, the `layer` and
`file` of its first reason and `selected_by`, every reason as in `build --plan`), `config` (for a symbol: the `.config` lines that set it, with their
`fragment`, `layer` and `file`), `excluded_by` (the device layer that excluded it, or `null`) and
`vendor_source`. Without `--profile` it is `null`.

## `lunar profile list`

```sh
lunar profile list
```

Lists the profiles of the project (`profiles/*.toml`, subdirectories included) in name order,
without resolving them. The JSON document (`schema_version` 1) has `profiles`, each with `name`
(the path under `profiles/` without `.toml`, such as `test/sched-base`), `source` (the source ID,
inferred from the tag when no file of the chain writes it), `device` and `extends` (as the profile
writes them, or `null`). The text output is one table.

## `lunar profile show`

```sh
lunar profile show <profile> [--resolved | --origin] [--vendor-dir [<id>=]<dir>]
```

Without a flag, prints the profile as written, or for a profile with `extends` the merged profile.
`source` includes tag inference. `flavor` and `targets` appear when a file in the chain writes them.
`--resolved` resolves it like a build does, without
building: the JSON document (`schema_version` 1) has `profile`, `source`, `device` (`device` and
`branch`, or `null`), for a profile with `extends` `extends` (the files of the chain, the base first)
and `values` (the other values the files write: `key` dotted, `value` as TOML, `layer` and `file`, the
last file writing a scalar and the first file listing an entry of `exclude` or `patches`, one item
per entry), `features` (build order: `id`, `vendor`, `repository` (the entry ID of the repository the feature comes from; left out for lunar's, and shown in text in a `REPOSITORY` column), `name` as written, `mode`, `layer`
and `file`, and when the layers give them, `config` and `params`: `key`, `value`, `layer`, `file`; a feature that no layer writes has the layer `key`, `plugin` or `auto` and a `file` from its first reason),
`selected_by` (every reason the feature is in the plan, in the order layer, key, plugin hook, auto: `{ "layer", "file", "line" }` (the profile or a board layer), `{ "key", "plugin", "origins" }` (a key whose value is not its default; `origins` are `file:line`), `{ "plugin", "file" }` (a plan hook; `file` is its plugin.toml, as a path in the plugin's vendor repository or in the project for a project plugin) and `{ "auto": true }` (a dependency or a capability provider). `layer` and `file` come from the first reason; a feature that a key selects has the layer `key`, one that a plan hook selects the layer `plugin` (before, both showed `auto` with `<id>/manifest.toml`)),
`config` (the fragment lines in build order: `fragment`, `line`, `layer`, `file`; a value a plugin's
configure hook sets is a line of its feature, with the layer `plugin` and the plugin.toml as `file`), `modules_not_loaded` (the sorted names the configure
hooks of plugins report not to load), `modules_not_loaded_sources` (for each of those names the list of `<origin> (plugin <name>)`), `relations`, `keys` (the keys of plugins that the profile and the SoC and OEM files of its device write: `key`, `value`, `origins`, `layers`, `plugin` and `from`, [Profile keys](../reference/plugins.md#profile-keys); left out when it writes none), `cmdline` (the merged kernel command line in order: `key`, `value`,
`source` — `snapshot`, `bootconfig`, a layer or `params` — and `file`, the board file of a layer or
the feature of a parameter; left out when empty; the parameters the stock snapshot does not give with the same value are what a build writes to `dist/<id>/cmdline.txt`, one line, and records as `cmdline` in `build.json`, neither of which exists when nothing is added), `module_groups` (below; left out when empty),
`warnings`, `suppressed` (the hidden findings, as in `build --plan`) and `vendor`. The warnings include the boot checks of a profile with `device`
([Board layers](../reference/boards.md)).

`module_groups` lists the module groups the board layers select, in ID order, each with:

| Field | Meaning |
| --- | --- |
| `id` | The group ID: a directory of the vendor repository, or a group of a source repository vendor (`groups/<vendor>/<directory>`, [group.md](group.md)). |
| `location` | `vendor_dir` for a directory of the vendor repository; for a group of a source repository vendor, as `lunar.lock` records it for the device's KMI branch: `vendor`, `branch`, `path` (the group's directory in the repository) and `commit`. |
| `built_by` | `lunar` (a directory of the vendor repository, or a group of a source repository vendor whose `group.toml` has `[msm]`; `lunar build` builds it) or `scripts` (another group of a source repository vendor, built by the scripts that read this document), as the lock's `builder` says. |
| `config` | One entry per key, in first-seen order: `key` (with `CONFIG_`), `value`, `layer` and `file` (a board layer and its file, or `feature` and the feature's `manifest.toml` for a value of `[integrate] module_group_config`) and `overrides` (the earlier layers it replaces, each `layer` and `file`; left out when none). |
| `exclude_modules` | The modules the group does not build: `module`, `reason`, `layer` and `file`; first the `module_load.skip` entries of the layers, then the modules each selected builtin feature replaces (`[stock] replaces`, `layer` `feature`). |

`--origin` implies `--resolved` and adds the line in `file` to each item that a board file or the
profile writes: `file_line` to a feature, fragment line and block list (a fragment line's `line`
is its text), `line` to a value and a command line parameter, and `mode_origin` (`layer`, `file`,
`file_line`) to a feature whose mode a layer writes; a value of a module group's `config` gets
`line` too. The text output prints `file:line`. Without
`--origin` neither `file_line` nor a numeric `line` is written, so the document keeps its shape.

## `lunar device show`

```sh
lunar device show <device> <branch> [--resolved]
```

Prints the board layers of a device branch as written, or with `--resolved` one merge per stock
file ([Board layers](../reference/boards.md)). It reads neither the stock
snapshot nor the vendor source, so feature names are compared as written and the command line
holds only what the layers give: `lunar profile show --resolved` merges the snapshot's command line
and the features' `params`.

Without `--resolved` the JSON document (`schema_version` 1) has `device`, `branch` and `layers`:
the SoC, OEM and device layers, then the OEM OS version and stock layers of each stock file, each
once. A layer has:

| Field | Meaning |
| --- | --- |
| `layer`, `file` | `soc`, `oem`, `os`, `device` or `stock`, and the board file relative to the project root. |
| `present` | `false` when the file has no table for the branch; the other lists are then empty. |
| `features` | The feature names as written: in written order for an array, in name order for a table. |
| `feature_settings` | The entries that write more than a name: `name`, and when written `mode`, `config` and `params` (lists of `key`, `value` and `line`) and `line`. Left out when empty. |
| `exclude` | Lists of names as written. |
| `defconfig` | In file order: `symbol` (without `CONFIG_`), `value` and `line`. |
| `vendor_slots` | `module` and `slots`; only the device and stock layers write them. |
| `cmdline` | In key order: `key`, `value` (a string, or `true` for a parameter without a value) and `line`. Left out when empty. |
| `module_load` | `first` (module names) and `skip` (module name to reason). Left out when empty. |
| `module_groups` | In ID order: `id`, and `config` (in file order: `key`, `value` and `line`; left out when empty). Left out when empty. |
| `relations` | Feature name to `requires` and `conflicts`. Left out when empty. |
| `notes` | The layer's notes. Left out when it has none. |

`line` is the line in `file` and is left out when lunar cannot tell it.

With `--resolved` the document (`schema_version` 1) is the merge with the first stock file, and
`other_stocks` holds one merge for each further stock file (left out when there is none). A merge
has:

| Field | Meaning |
| --- | --- |
| `device`, `branch`, `source` | The device, the branch and the kernel source of the branch. |
| `stock` | The stock file merged, without `.toml`. Left out for a device without one. |
| `status`, `delivery` | `supported`, `bringup` or `planned`; `full` or `boot-only`. |
| `module_sets` | The module sets of the branch. At the top level those of every stock file; in `other_stocks` its own. |
| `module_groups` | The IDs of the module groups the layers select, in ID order (strings). Left out when empty. |
| `module_group_configs` | The same groups, shaped like `module_groups` of `lunar profile show --resolved`, except that each `config` value always has its `line`, which `profile show` adds only with `--origin`. The command reads no vendor source, so it has only the layers' values and `module_load.skip`, without the features' `module_group_config` values and replaced modules, and no `commit`. Left out when empty. |
| `features` | In build order: `name`, `alias` (the name the layer wrote, when it differs; left out otherwise), `mode`, `layer` and `file` (the layer that listed it) and, when the layers give them, `config` and `params`: `key`, `value`, `layer`, `file`, `line` and `overrides` (the earlier layers it replaces, each `layer` and `file`; left out when none). |
| `excluded` | `name`, `from` and `excluded_by`, each `layer` and `file`. |
| `defconfig` | One entry per symbol, the winning value, in first-seen order: `symbol`, `value`, `layer`, `file`, `line` and `overrides`. |
| `config_files` | Profile `config` entries that name fragment files. |
| `vendor_slots` | `module`, `slots`, `layer`, `file`. |
| `layer_cmdline` | The command line the layers give, in layer order and key order inside a layer: `key`, `value`, `layer`, `file`, `line` and `overrides`. Left out when empty. |
| `module_load` | `first` (`name`, `layer`, `file`) and `skip` (`module`, `reason`, `layer`, `file`). Left out when empty, and each list when it is empty. |
| `relations` | `feature`, `requires`, `conflicts`, `layer`, `file`. Left out when empty. |
| `warnings` | The merge's warnings; the text output prints them on stderr. |

A stock file whose merge fails leaves its merge out; the others are printed and the command then
fails with the first failure's code.

## `lunar device gaps`

```sh
lunar device gaps <device> <branch> [--apply-check] [--strict] [--kernel-dir <dir>] [--profile <name>] [--vendor-dir [<id>=]<dir>]
```

Reports the G-* checks of a device branch, each `ok`, `gap` or `unchecked`
([Board layers](../reference/boards.md) lists them). The boot checks of
`[boot]` run in `lunar check --all`, not here.

The JSON document (`schema_version` 1):

| Field | Meaning |
| --- | --- |
| `device`, `branch`, `source` | The device, the branch and its kernel source. |
| `items` | One item per finding, grouped by check: `code` (`G-…`), `subject` (what the item is about: a feature, a patch, a symbol, a module, a module set), `status` (`ok`, `gap` or `unchecked`), `reason` and `layer` (for an item about a merged entry, the layer it comes from: the one that selected the feature or wrote the vendor slot; left out for the other items). |

Without `--profile` and without a profile that names the device, the board layers are merged once
per stock file: an item every merge gives is listed once, and one that only some give ends its
`reason` with the stock files it comes from. A check whose finding is only a warning or a note
reports `ok` with a `reason` that starts with `warning:` or `note:`. The text output prints one
line per item, `<code> <status> <subject> [<layer>] <reason>`, then a summary line.

Exit status: 4 when an item is `gap` (with `--strict`, also `unchecked`), 1 when lunar itself
fails, 0 otherwise.

## `lunar modules extract`

```sh
lunar modules extract <input>... --name <set> [--device <codename>] [--firmware <version>] [--flavor <line>] [--system-dlkm-release <release>] [--force]
lunar modules extract --ota <url> --name <set> [--refresh] [--device <codename>] [--firmware <version>] [--flavor <line>] [--force]
```

Extracts the stock modules of firmware images or unpacked directories, or of the partitions of an
official OTA package read online, into `LUNAR_HOME/modules/<set>`
([Extracting and storing modules from real devices](../reference/validation.md#extracting-and-storing-modules-from-real-devices)
describes `meta.toml`). The JSON document
(`schema_version` 1):

| Field | Meaning |
| --- | --- |
| `dir` | The module set directory written. |
| `runner` | `host` or `container`, the runner that unpacked an erofs or ext4 image; `null` when none was unpacked. |
| `boot` | What the boot image header says, when a boot.img was given: `header_version`, `kernel_compression` (`none`, `gzip` or `lz4-legacy`), `kernel_size`, `kernel_release` and `kmi` (`branch`, `generation`), each `null` when the kernel does not tell it. `null` without a boot.img. |
| `module_set` | The `meta.toml` written, as JSON: `name`, `flavor`, `extracted_at`, `tool_version`, `sources` (`role`, `kind`, `file`, `sha256`; no `sha256` for a directory) and `partitions` (by partition: `modules`, `load_lines`, `release`, `other_releases`, `flatten_modules`, `module_sha256`, `list_sha256`), and when known `device`, `firmware`, `device_source`, `firmware_source`, `fingerprint`, `fingerprint_source`, `kernel_release`, `kmi`, `stock_kernel` (`banner`, `config_options`, `config_sha256`), `boot` (`cmdline`, `bootconfig`), `dt` (`sources`, `trees`: `source`, `index`, `model`, `compatible`) and `ota` (`url`, `file`). A field that is not known is left out, as in `meta.toml`. |
| `warnings` | Parts of the snapshot left out without failing the extraction: `code` (such as `moduleset.dt_unreadable`), `message`, `hint`. |

With `--ota` the document also has `images` (the partitions read: `name`, `path`, `size`,
`sha256`, `reused` and `download_bytes`), `skipped` (the partitions the OTA does not have) and
`transferred` (`requests` and `bytes` sent over HTTP).

## `lunar doctor`

```sh
lunar doctor
```

Checks the host: the configuration, git, podman or docker, QEMU, `LUNAR_HOME` and its free space,
and the development tools that `lunar check --all` needs (rustfmt, clippy, tombi, clang-format,
perl, Python 3.11 or later and a TOML 1.1 reader for Python). Read-only and offline.

The JSON document (`schema_version` 1) has `home` (the `LUNAR_HOME` directory, or `null`) and
`checks`. Each check has `name`, `status` (`ok`, `warn` or `fail`), `detail` and `hint` (how to fix
a check that is not `ok`, or `null`). A missing development tool is `warn`: builds do not need it.
The text output ends with the hints.

Exit status: 0 when no check is `fail`, 1 otherwise.

## `lunar check --all`

```sh
lunar check --all [--strict] [--offline] [--only <section>]... [--vendor-dir [<id>=]<dir>]...
```

Runs every check that needs no kernel build and reports every problem. The sections run in this order:

| Section | Input | What it checks |
| --- | --- | --- |
| `vendor` | `workdir` (the local vendor clone) or `vendor-dir` | `lunar vendor check`: vendor files, feature manifests, relations, sources; `[boot] binds` of the features of every vendor tree against their place (`E-HW-BINDS`). The source scan of every Rust feature: unsafe and raw binding budgets (`E-BUDGET`, and `W-BUDGET-SLACK` for a raw binding count below its budget), source rules, macro style, kernel paths in features and in lunar's public interface (`E-RUST`), C types from `core::ffi` (`W-CORE-FFI`) and the order of the top-level items (`W-RUST-ORDER`), with the entries of each vendor's `allow/` ([allow.md](allow.md)). A feature's `plugin` line that breaks the rules is `E-PLUGIN-REF` ([errors.md](errors.md)). For every feature, file names and the names of C and Rust sources with a redundant `lunar_` prefix (`W-LUNAR-PREFIX`), and for every Rust feature its file layout and the names of its entry functions (`W-FILE-LAYOUT`, `W-ENTRY-NAME`). |
| `lock` | `locked` | The lock audit: the `scope` of each `plugin` row of `lunar.lock` against what the locked commits give (below). |
| `profiles` | `locked` (the commit in `lunar.lock`) or `vendor-dir` | Every profile resolves (`lunar profile show --resolved`); its warnings and notes (`N-` codes, such as `N-UNCHECKED` and `N-STOCK`; earlier versions left the notes out), with the boot checks of a profile that names a device, including the layer that enables each `hw/` driver (`E-HW-LAYER`) and, with `delivery = "boot-only"`, the replaced stock modules that are not among the modules the build expects not to load (`E-BOOT-BLOCKLIST`); for a profile without a device, a feature that needs `android_arch_task_struct_size` while the profile provides no task vendor area (`E-BOOT-TASK-AREA`). Where a profile or a board layer lists a feature that names a plugin, the section reports `E-PLUGIN-DIRECT` with the file and line of that layer, and `E-PLUGIN-REF` with its own code, file and line from the locked commit. Notes do not fail the section. |
| `devices` | `locked` or `vendor-dir` | Every device branch resolves, once per stock file; its warnings, and the boot checks of the selected features against the merged command line and the stock snapshot (`E-BOOT-*`, `E-STOCK-PROVIDER`, `E-PARAM` errors, `N-UNCHECKED` notes) and the layer that enables each driver under `hw/` (`E-HW-LAYER`). When the vendor source cannot be read, the boot checks are `N-UNCHECKED` notes and the section still passes. |
| `format` | `workdir` or `vendor-dir` | The project's own `scripts/fmt.sh --check` when it has one, else `lunar fmt --check` run by the running lunar itself (the same binary, through `/proc/self/exe`) in the project root; and `scripts/fmt.sh --check` in the vendor tree, with `LUNAR=/proc/<pid>/exe` in its environment so that its TOML step runs this lunar's `lunar fmt --check` (no build repository is needed). Exit 127 makes the section `unavailable` with a `tool.missing` warning; any other exit than 0 (3 for files to format, 1 or another status for an error, or a signal) is `check.script_failed`. |
| `allow` | `workdir` or `vendor-dir` | The exemption entries of the project and of every vendor ([allow.md](allow.md)): format, expiry, use, review. |
| `pins` | `project` | Every commit that `lunar.lock` pins from a ref must still be reachable (below). Needs the network and git. |
| `index` | `locked` | Each vendor of `lunar.toml` with `tag` against the cached indexes (below). Reads the index cache only, never the network. |

`--only` runs the named sections (repeatable). `--offline` skips `pins`.

`--vendor-dir` can be given once per repository with features (no ID: lunar's), as for a build; the
other repositories are read from their local clones. In a project with lunar's repository alone the
output is as before, whatever vendors without features it has. With several repositories, the `vendor` section has one item per repository,
lunar's first, each with `repository` (its entry ID, `lunar` for lunar's), as
`lunar vendor check --vendor <id>` checks it with its Rust sources; then an item named
`repositories` composes the working trees of every repository into one index and checks the
project vendor graph, as the next `lunar vendor lock` would. A repository that cannot be read makes
`repositories` `unavailable`. `--only vendor` runs all of these items. The `format` section checks
the project and lunar's tree as before and runs nothing of another repository: not its scripts, nor
`lunar fmt --check` in its tree (tombi would read that tree's configuration). Each other repository
gets an `N-UNCHECKED` note that its formatter is not run; a note does not make the section fail, not
even with `--strict`. A repository that cannot be listed or read makes the section `unavailable`. The `allow`
section reads the entries of every repository, and `profiles` and `devices` read every repository as a build does. The text output
names an item of another repository `vendor <id>`. With several repositories, a vendor item whose
tree cannot be indexed is `unavailable` with the reason that the Rust source checks did not run, and
an item keeps the `N-UNCHECKED` note that another repository cannot be read at its locked commit;
the notes of kernel symbols, which the section never checks, are left out as before.

An entry without `ref` whose kind cannot be read at its locked commit (a stale clone of a vendor
without features, say) makes none of the `vendor` items, `repositories`, `format` or `allow` fail or
`unavailable` on its own. Beside another repository
with features it gets no `vendor` item: each `vendor` item and the `repositories` item name it in an
`N-UNCHECKED` note, and `repositories` composes the other repositories without the checks that need
every one; the `format` and `allow` sections name it in an `N-UNCHECKED` note too and go on. With
lunar's repository the only one known, the output is as for lunar's repository alone, with no note.
`profiles` and `devices`, which read every repository as a build does, and the `lock` section (below)
still stop on it.

The `index` section reads the index cache of lunar's user ([index.md](index.md#the-cache)) and `lunar.lock`, for each vendor of `lunar.toml` locked at one commit that has `tag` and whose URL a cached index lists with that tag: a lock row of that tag whose commit is not the one the index pins, or indexes that pin the release to different commits, is `E-VENDOR-INDEX` (error); a release that an index yanks is `W-VENDOR-YANKED` (warning, with the index's reason). An error fails the section. Otherwise, when a tagged vendor could not be checked (the cache cannot be read, or no cached index lists its URL or its tag), the section is `unavailable` and `reason` names each such vendor, even when the others were checked; this is the usual case on CI, and it never fails the run, not even with `--strict`. When every tagged vendor was checked, it passes. When no vendor has `tag`, there is nothing to check: the section is `skipped` with that reason, which passes a `--strict` run too.

The `lock` section reads only `lunar.lock` and the locked commits of every repository with features and of the vendors without features, from their local clones, after reading the kind of every locked entry without `ref` at its locked commit (never a working tree or `--vendor-dir`, whatever the `vendor` section is given). It computes the `scope` of each `plugin` row with the vendor that declares its plugin at the locked commit ([trust.md](trust.md#scope-of-a-plugin)) and reports every row whose `scope` differs from the recorded one, wider or narrower, and every row whose plugin the locked commit of its entry does not declare, as a `vendor.lock_mismatch` error (`file` is `lunar.lock`, `subject` is `plugin <name>`, `next` is `lunar vendor lock`). A locked commit that is not in its local clone, or a locked entry whose kind cannot be read there ([vendor.md](vendor.md#the-vendor-list-in-lunarlock)), makes the section `unavailable`, with the reason in `reason`; it is not a failure. The `vendor` section keeps checking the working tree (with the project vendor graph), and the two are reported apart. `lunar vendor check` runs the same audit and reports a locked commit or kind that it cannot read as an `N-UNCHECKED` note instead. The audit proves that the locked commit of an entry declares the plugin of a row for the rows of the vendors without features, and beside another repository with features for every row. With lunar's repository alone, a row from another entry than a vendor without features is not checked against a declaration: it must have an empty `scope` (its plugin acts within lunar's repository), and that is all; with no row of a vendor without features, the audit reads no locked commit beyond the kinds of the entries.

The JSON additions are additive and `schema_version` does not change: `sections` has an entry named `lock` (between `vendor` and `profiles`; `--only lock` selects it), with `input` `locked` and the fields of every section; and each entry of `plugins` in the JSON of `lunar vendor lock` has `scope`, the sorted vendor IDs of other repositories that the plugin acts on, left out when it is empty.

The `pins` section runs in lunar, with no script, on the lock as the project load read it. It checks each `external` from its `ref`, each `vendor` row of one commit (`lunar`, and every vendor without features) from `refs/heads/main` (a `git@github.com:` URL is checked as https); a row of another kind than its `lunar.toml` entry is `vendor.lock_mismatch`. A tag must peel to the commit (`git ls-remote`). A branch tip must be the commit or have it as an ancestor (a treeless fetch into a temporary repository under `LUNAR_HOME/tmp`; the tip is the one the fetch brought). A ref that no longer reaches the commit, or does not exist, is `pins.unreachable` (error); a remote that cannot be read is `pins.remote_unreadable` (error), and the other pins are still checked. Without `lunar.lock` the section is `unavailable` (after the `N-TOOL-PIN` note); without git it is `unavailable` with a `tool.missing` warning; a temporary repository that git cannot set up is `runtime.failed` (error).

Each section has a `status`:

| Status | Meaning |
| --- | --- |
| `pass` | The section ran and found no error. |
| `fail` | The section found an error. With `--strict` (or under CI), a lint is an error too ([below](#--strict)). |
| `skipped` | The section was not run (`reason` says why, for example `--offline`). |
| `unavailable` | The section could not run, or could run only in part, because a script, a tool or the vendor tree is missing (`reason` says which). It does not fail the run, but an error the section did find still fails it, and with `--strict` the section fails. |

The JSON document (`schema_version` 1) has `strict`, `status` (`pass` or `fail`), `sections` and,
when the `allow` section ran, `allow`: the summary of the exemption entries.
Each section has `name`, `status`, `input`, `reason`, `errors`, `warnings` and `problems`, and with several repositories with features every `vendor` item has `repository` (lunar's too). Every
problem has the same shape in every section: `code`, `level` (`error`, `warning`, `note`), `class`, `downgraded`,
`vendor`, `subject`, `file`, `line`, `message`, `hint` and `next`. The document also has `suppressed`. Codes are the check codes and error codes
of [errors.md](errors.md); a `format` script that exits with another status than 0 or 127 is `check.script_failed`, and a tool that a script
needs but cannot find is a `tool.missing` warning whose `hint` says how to install it (`lunar doctor`
lists every development tool).

A script tells lunar that a tool is missing by exiting with status 127 (the shell's status for a
command that is not found) after printing `missing tool: <name>` on a line of its output. Both
repositories' `scripts/fmt.sh` follow this rule, and `lunar fmt` exits with 127 and `missing tool: tombi` when tombi is missing.
A script that skips the checks it lacks a tool for and finds problems in the others exits with its
failure status instead: the section fails, and its `tool.missing` warnings are listed as well.

The `allow` summary has `today` (the UTC date the entries were checked against), `review_after`
(from `lunar.toml [allow]`), `total`, `by_check` (entry count per check), `permanent` (every entry
with `expires = "never"`) and `expiring` (entries that expire within 30 days, soonest first, each with
`days_left`). Entries have the fields of [allow.md](allow.md) plus `kind` (`allow`, `budget` or
`pin`), `vendor` (`null` for the project), `file` and `line`. The `items` values of a `budget`
entry are counts; those of a `pin` entry are CRC strings (`crc-pin`), `{ source, size, crc }`
tables (`c-data-export`) or sizes (`by-value-aggregate`).

The text output prints one line per problem, `<section> <code> <level> <place> <message>`; one line
that counts the permanent entries and names the three checks with the most of them
(`allow permanent: 104 entries in 10 checks (unsafe 43, lunar-kernel-api 32, imported 11, …); lunar
allow list --permanent lists them`; with `-v`, one line per permanent entry); one line per expiring
entry; then one summary line per section and a final `check --all: pass|fail`. Under a problem of
the `vendor` or `allow` section with a file and a line, indented lines quote that line of the file
(`  12 | text`). When four or more problems of a section have the same code, level and message
(digits aside), only the first is printed, followed by `  + <n> more with the same code and message
(-v lists them)`; `-v` prints them all, and `--json` always lists every problem. These extra lines
start with a space, so every problem line still starts with its section.

Exit status: 0 when every section passes or is skipped or (without `--strict`, or the `index` section) unavailable, 4 when
a section fails, 1 when lunar itself fails.

### `--strict`

With `--strict`, every lint is an error, whatever `--warn`, `--allow`, `LUNAR_WARN`, `LUNAR_ALLOW`
and `[lints]` say; a note says so once. The same holds when the environment variable `CI` is set
to anything but empty, `0` or `false`. The class of each code is in [errors.md](errors.md). A code
that a lint adds later is covered without a list to update. `--strict` also fails a section that is
`unavailable`, so a strict run (CI) never passes on checks that did not run (except the `index` section, whose cache belongs to lunar's user, not to the project); a `skipped` section
(`pins` with `--offline`, `index` without a vendor with `tag`) does not fail it, and the sections that `--only` leaves out are not in
the output.

## `lunar allow list`

```sh
lunar allow list [--permanent] [--expiring <days>] [--vendor-dir [<id>=]<dir>]...
```

Lists the exemption entries of the project and of the vendors of every repository with features
(each repository's local clone's working tree, or its `--vendor-dir`, given once per repository), with the problems that the `allow` section of `lunar check --all`
reports. `--permanent` keeps the entries with `expires = "never"`; `--expiring <days>` keeps the
entries that expire within that many days, expired ones included. Read-only.

The JSON document (`schema_version` 2: since 1, `kind` may be `pin` and `items` values may be
strings or tables) has `today`, `review_after`, `vendor_unread` (why the vendor
entries were not read, or `null`), `entries` (each entry as in the `allow` summary above, plus
`days_left`, `null` for a permanent entry) and `problems` (`code`, `level`, `vendor`, `file`,
`line`, `message`).

Exit status: 0, also when entries have problems; 1 when lunar itself fails.

## `lunar allow diff`

```sh
lunar allow diff --base <rev> [--vendor <id>] [--vendor-dir [<id>=]<dir>]
```

Compares the entries of `allow/` in the working tree with git revision `<rev>`: the
project's `allow/`, or with `--vendor` or `--vendor-dir` the `allow/` of every vendor of the
selected repository's tree (the root vendor's and each member's;
[Commands of one repository](#commands-of-one-repository)). Entries pair by kind, `check`, `scope` and `item`. A new entry, a
higher `value` or `items` count, any changed `items` value of a `pin` entry, a new `items` key, a
later `expires` and a change to `never` loosen a check; a removed entry, a lower count, a removed `items` key, an earlier `expires` and a change
from `never` to a date tighten one. The entries are read without the format checks of the `allow`
section, so that a revision with an older format still compares. Read-only.

The text output is Markdown with a `Loosened` and a `Tightened` table, for a CI job summary. The
JSON document (`schema_version` 1) has `repository` (`build` or `vendor`), `base`, `loosened` and
`tightened` (each change with `kind`, `check`, `scope`, `item`, `file`, `change` (`added`,
`removed`, `value`, `items`, `items-added`, `items-removed`, `expires`), `path` (the `items` key),
`from` and `to`), `unreadable` (entry files that do not parse, left out) and `duplicates` (entries
listed more than once in one revision; the first, by file name, is compared). Because the entries
are read leniently, a malformed repeat can be the one compared, while `lunar check --all` reports it
as `E-ALLOW-SCHEMA` and applies the other.

Exit status: 0 whatever the changes; 1 when `<rev>` is not a revision of the repository or lunar
itself fails.

## `lunar vendor bless`

```sh
lunar vendor bless [ID...] [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--renew ID...]
```

Rewrites the goldens that the sources of the selected features (every feature without an ID or
`--renew`) determine, in the vendor working tree (the local clone, or `--vendor-dir`, of lunar's repository or the one
`--vendor` selects; an ID or a `--renew` name of a feature of another repository is `config.invalid`, with the
`--vendor` that blesses it), so that a person reviews their diff: the `unsafe` budget entries in the owning vendor's `allow/`
([allow.md](allow.md)) each feature's CRC pin golden `abi/crc-pins.txt` and its ABI surface golden `abi/surface.txt`
([features.md](../reference/features.md)). `--renew` gives every pin of the named features today as
its review date; those features are blessed too, and with `--renew` and no ID only they are. Every
selected feature is scanned first; nothing is written when a scan is incomplete, an entry needs a
reason that only a person can write, a golden does not
parse as the check reads it, or a file to write lies below a symbolic link (`vendor.bless_failed`). Only files whose text changes are written, each as a new file renamed over the old one, so another hard link of the old file keeps its text; the new file keeps the old file's permissions (a new path gets mode 0644 on Unix) and is only readable to its owner until then; nothing is committed. The tree
must be the top of a git working tree (`vendor.directory_invalid`).

The text output has one line per file, `written <file>` or `removed <file>`, and a summary line. The
JSON document (`schema_version` 1) has `root` (the tree written), `features` (the IDs scanned) and
`changed` (each file with `file`, relative to the vendor root, `kind`, `unsafe`, `crc-pins` or `abi-surface`, and
`action`, `written` or `removed`).

Exit status: 0 when the goldens are written or already current; 4 when it refuses; 1 when lunar
itself fails.

## `lunar index check` and `lunar index bless`

```sh
lunar index check [--base <rev>] [<id>...]
lunar index bless [<id>...]
```

Check an index repository and write its derived files ([index.md](index.md)). They run in the root
directory of the index repository and load no project. The text output is in
[cli.md](../cli.md#lunar-index).

The JSON document of `check` (`schema_version` 1) has `entries` (the number of entries, the files of
`vendors/`), `checked` (the releases read from their remotes, in index order; each has `id`, `tag`
and `commit`) and `problems`. The JSON document of `bless` (`schema_version` 1) has `written` (the
derived files written, from the repository root), `added` (the rows added, each with `id`, `tag` and
`commit`) and `problems`. A problem has the shape that other commands use: `code` (`E-INDEX`,
`E-INDEX-DEP`, `E-INDEX-FROZEN` or `E-INDEX-RELEASE`), `level`, `class`, `downgraded`, `file`
(relative to the index repository; `vendors/<id>.toml`, `derived/<id>.toml`, `index.toml` or a
directory) and `message`. There is no `line`.

```json
{
  "schema_version": 1,
  "entries": 1,
  "checked": [
    {
      "id": "tools",
      "tag": "v1",
      "commit": "0123456789abcdef0123456789abcdef01234567"
    }
  ],
  "problems": [
    {
      "code": "E-INDEX",
      "level": "error",
      "class": "error",
      "downgraded": false,
      "file": "derived/tools.toml",
      "message": "entry tools has no derived file; run `lunar index bless tools`"
    }
  ]
}
```

Exit status: 0 when no problem has the level `error`; 4 when one has, also when a remote could not
be reached (`E-INDEX-RELEASE`) and when the command stops with `index.invalid`, `index.not_found` or
`cli.argument_invalid`; 1 when lunar itself fails. For `bless`, an error problem means that nothing
of that entry was written.

## Commands of one repository

```sh
lunar vendor list|check|bless|render ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar dev start ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar allow diff ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
lunar <command plugin> ... [--vendor <id>] [--vendor-dir [<id>=]<dir>]
```

These commands read one repository with features. `--vendor <id>` selects it: `lunar`, or an entry
of `lunar.toml` without `ref` that `lunar.lock` locks as a repository with features; anything else
is `vendor.unknown`, an entry whose kind cannot be read at its locked commit included (its clone or
the commit is missing, or its root `vendor.toml` does not parse), and an entry that `lunar.lock`
does not lock is `vendor.not_locked`. Without `--vendor`, the ID of `--vendor-dir <id>=<dir>`
selects it, and otherwise lunar's. `--vendor-dir` gives the working tree of the selected
repository; one that names another ID than `--vendor` is `vendor.directory_invalid`, and so is a
tree that is not the selected repository at its locked kind
([vendor.md](vendor.md#several-repositories-with-features)). Without `--vendor-dir`, the vendor
commands and `dev` read the local clone of the selected repository (for another repository its
URL needs `features = true` in `trust.toml`). A missing clone of lunar's repository is
`vendor.directory_invalid`, which `vendor render` reports as the plain `runtime.failed` error it
always did unless `--vendor` or `--vendor-dir <id>=<dir>` names the repository; the kind of another
repository whose clone is missing cannot be read, so selecting it is `vendor.unknown`. A command
plugin's `vendor` source is the selected repository at its locked commit. `allow diff` without
either option compares the project's `allow/`.

Beside another repository with features, the selected repository is always composed with every
other one at the commit `lunar.lock` locks, whether or not it requires one of their vendors: its
`requires` resolve against them, and the rules across repositories (IDs, aliases, namespaces) are
checked with them; the command still lists, renders, blesses or exports only the selected
repository's features. Another repository whose kind is known (lunar's always is; another one is
known when its clone has the commit `lunar.lock` locks and it is a repository with features there)
stops `vendor list`, `vendor render`, `vendor bless`, `allow diff` and command plugins with an error
when it cannot be read at its locked commit: lunar's clone or commit is missing, the repository's
URL lacks `features = true` in `trust.toml`, or its index does not build. `vendor check` instead
reports each such repository as an `N-UNCHECKED` note on `lunar.lock`, leaves out the checks that
need it and goes on. An entry without `ref` whose kind cannot be read at its locked commit (its
clone or the commit is missing, or its root `vendor.toml` does not parse; a stale clone of a vendor
without features, say) stops none of these commands on its own: they read
the repositories whose kind is known, and beside another repository with features `vendor check`
names the entry in an `N-UNCHECKED` note; with lunar's repository the only one known, the output is
as for lunar's repository alone. `dev start` resolves its profile with every repository, as a build
does, so such an entry stops it as it stops a build. A problem that `vendor check`
reports for a plugin of another repository names that repository in its file (`<id>:<file>`).

## Commands that read indexes

```sh
lunar index update
lunar index list
lunar vendor search [<word>...] [--offline]
lunar vendor info <[index/]id> [--offline]
lunar plugin search [<word>...] [--offline]
```

Read the indexes from the cache of lunar's user, in a project or outside one ([index.md](index.md#reading-indexes)).
The text output is in [cli.md](../cli.md#reading-the-indexes). Every document has `schema_version` 1
and `indexes`, one object per index in the order they are read (the official index first):

| Field | Meaning |
| --- | --- |
| `name` | The name of the index: `lunar` for the official one, else the `name` of its `index` entry. |
| `url` | Its URL as written. |
| `state` | `updated` (fetched by this command), `cached` (read from the cache: with `--offline`, or because the fetch failed), `unavailable` (neither fetched nor in the cache) or `invalid` (its `index.toml` is missing or does not load; none of its entries is read). |
| `commit` | The commit read or fetched, `null` when there is none. |
| `fetched` | When the cache was last fetched, UTC (`2026-12-07T06:50:43Z`), or `null`. |
| `entries` | The number of entries read; an entry with a bad file is not counted. |
| `reason` | Why the index was not fetched or not read, in lunar's words; `null` otherwise. When the fetch failed and the cache does not load either, it gives both. |
| `problems` | One problem per bad file of the index, in the shape of `lunar index check` (`file` relative to the index repository); each skips its entry. |

`lunar index update` and `lunar index list` output only `indexes`.

`lunar vendor search` adds `vendors`, the vendors that match, each with:

| Field | Meaning |
| --- | --- |
| `index`, `id` | The index that gives the vendor and its ID there. |
| `url` | The repository, as that index writes it. |
| `tag` | The latest available release ([index.md](index.md#the-latest-available-release)), or `null`. |
| `kind` | `features` or `plugins`, as the release it shows declares: `tag`, or the newest release when `tag` is `null`. |
| `name`, `description` | As that release declares them; `description` may be `null`. |
| `listed` | The ID of the vendor entry of `lunar.toml` with the vendor's URL (whatever its ID), else `null`. |
| `id_taken_by` | The URL of the vendor entry of `lunar.toml` that has the vendor's ID for another repository, else `null`. |

`lunar vendor info` adds:

| Field | Meaning |
| --- | --- |
| `index`, `id`, `url`, `owners` | The vendor, as the first index that lists its URL gives it. |
| `also` | The other indexes that list the URL, each `{ index, id }`. |
| `releases` | Every release, oldest first: `tag`, `commit`, `yanked` (`{ index, reason }` of the first index that yanks it, or `null`), `conflict` (`{ index, commit }` of an index that pins the tag to another commit, or `null`), `needs` (the lunar version it needs when that is newer than this lunar, or `null`), `kind`, `lunar` (the version it declares, or `null`) and `available`. |
| `latest` | The tag of the latest available release, or `null`. |
| `release` | The row of `derived/<id>.toml` for `latest` (for the newest release when `latest` is `null`), as [index.md](index.md#derivedidtoml) describes it. |
| `project` | In a project with a vendor entry of the vendor's URL: `vendor` (the ID of the entry), `commit` (what `lunar.lock` locks, or `null`) and `tag` (the release with that commit, or `null`). Otherwise `null`. |
| `id_taken_by` | As for `vendor search`. |

`lunar plugin search` adds `plugins`, the plugins that match, each with `name`, `permission`,
`summary`, `commands`, `index` and `id` (its vendor), `tag` (the release of the vendor it comes
from) and `listed` (as for `vendor search`).

```json
{
  "schema_version": 1,
  "indexes": [
    {
      "name": "lunar",
      "url": "https://github.com/Lunation-Studio/lunarkernel_index_oss",
      "state": "cached",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "fetched": "2026-12-07T00:00:00Z",
      "entries": 2,
      "reason": null,
      "problems": []
    }
  ],
  "vendors": [
    {
      "index": "lunar",
      "id": "lunar-plugins",
      "url": "https://github.com/lunar-example/plugins",
      "tag": "v0.2.0",
      "kind": "plugins",
      "name": "The lunar-plugins vendor",
      "description": "Official lunar plugins",
      "listed": null,
      "id_taken_by": null
    }
  ]
}
```

Exit status: `lunar index list` 0. `lunar index update`: 0 when every index is `updated`; 4 when one
is `invalid`; 1 when one could not be fetched. The search commands and `vendor info`: 0 when at
least one index was read, also when nothing matches; 1 for `index.unavailable` (no index was read,
or `vendor info` names one that was not); 4 for `index.not_found` and `index.ambiguous`. A project that does not load stops these commands with its
own error, as for every command.

## `lunar vendor add`

```sh
lunar vendor add <[index/]id>[@<tag>]... [--local <dir>] [--allow-yanked]
```

What it does is in [cli.md](../cli.md#adding-vendors). Its document has `schema_version` 1 and:

| Field | Meaning |
| --- | --- |
| `vendors` | The vendors added: those named, then the vendors without features that their hard `requires` needed. Each has `id` (its entry in `lunar.toml`), `index` (the index that gave the release), `url`, `tag`, `commit`, `kind` (`features` or `plugins`), `local` (as written in `lunar.toml`), `requested` (`false` for a vendor added for a requirement), `created` (the clone was created and checked out by this run), and, as the index derived them, `permission` (the highest of its plugins, or `null`), `hooks` and `keys`. |
| `notes` | Notes on the change: an index that could not be fetched, an optional requirement that is not added, a newer release that needs a newer lunar, a vendor whose hooks act on no vendor of the project. |
| `written` | The files written, in order: `trust.toml` (when the trust check added to it), `lunar.lock`, `lunar.toml`. |
| `next` | Commands to run: `git -C <dir> checkout --detach <commit>` for each clone that existed, then `lunar plugin fetch` when an added vendor has a Rust plugin. |

```json
{
  "schema_version": 1,
  "vendors": [
    {
      "id": "lunar",
      "index": "lunar",
      "url": "https://github.com/lunar-example/vendor",
      "tag": "v0.5.0",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "kind": "features",
      "local": "../vendor",
      "requested": true,
      "created": true,
      "permission": null,
      "hooks": false,
      "keys": false
    }
  ],
  "notes": [],
  "written": ["trust.toml", "lunar.lock", "lunar.toml"],
  "next": []
}
```

Exit status: 0; 4 for `cli.argument_invalid`, `index.*`, `vendor.index_mismatch`,
`vendor.dependency_invalid`, `vendor.directory_invalid`, `vendor.lock_mismatch`,
`vendor.manifest_invalid`, `config.edit_refused` and the trust errors; 1 for `network.fetch_failed`,
`index.unavailable` and `vendor.incomplete` (some files were written; the message says which and
how to finish).

## `lunar vendor update`

```sh
lunar vendor update [<id>...] [--tag <tag>] [--allow-yanked]
```

What it does is in [cli.md](../cli.md#updating-and-removing-vendors). Its document has
`schema_version` 1 and:

| Field | Meaning |
| --- | --- |
| `updated` | The entries moved to another release, or whose release was fetched again (a tag of the clone that was missing). Each has `id`, `index`, `url` (as `lunar.toml` writes it), `previous_tag`, `tag`, `previous_commit` (the commit that `lunar.lock` locked for the previous tag, or `null`), `commit`, `local`, `created` (the clone was created and checked out by this run) and `changes`: the differences between the two releases as the index rows give them, one line each, or the line that there are none. |
| `added` | The vendors without features that a new release hard-requires, as the `vendors` of `lunar vendor add` (`requested` is `false`). |
| `current` | The IDs of the entries already at the chosen release, with their lock row and local tag at its commit. |
| `skipped` | The entries that the command does not update, each with `id` and `reason` (no `tag`, a vendor of a source repository, or no index that lists its URL). |
| `notes` | As for `lunar vendor add`, and `nothing to update` when nothing was to be done. |
| `written` | The files written, in order: `trust.toml`, `lunar.lock`, `lunar.toml`; empty when nothing changed. |
| `next` | `git -C <dir> checkout --detach <commit>` for each clone that existed (an updated vendor's clone always), then `lunar plugin fetch` when a vendor of the change has a Rust plugin. |

```json
{
  "schema_version": 1,
  "updated": [
    {
      "id": "lunar-plugins",
      "index": "lunar",
      "url": "https://github.com/lunar-example/lunar-plugins",
      "previous_tag": "v1",
      "tag": "v2",
      "previous_commit": "0123456789abcdef0123456789abcdef01234567",
      "commit": "89abcdef0123456789abcdef0123456789abcdef",
      "local": "../lunar-plugins",
      "created": false,
      "changes": [
        "requires [lunar] -> [lunar, tools (without features)]",
        "plugin probe: permission none -> sandbox"
      ]
    }
  ],
  "added": [
    {
      "id": "tools",
      "index": "lunar",
      "url": "https://github.com/lunar-example/tools",
      "tag": "v1",
      "commit": "fedcba9876543210fedcba9876543210fedcba98",
      "kind": "plugins",
      "local": "../tools",
      "requested": false,
      "created": true,
      "permission": "sandbox",
      "hooks": false,
      "keys": false
    }
  ],
  "current": ["lunar"],
  "skipped": [
    {
      "id": "mine",
      "reason": "it has no tag: `lunar vendor lock` locks it at the main of its local clone"
    }
  ],
  "notes": [],
  "written": ["trust.toml", "lunar.lock", "lunar.toml"],
  "next": ["git -C '/work/lunar-plugins' checkout --detach 89abcdef0123456789abcdef0123456789abcdef"]
}
```

Exit status as for `lunar vendor add`.

## `lunar vendor remove`

```sh
lunar vendor remove <id>
```

What it does is in [cli.md](../cli.md#updating-and-removing-vendors). Its document has
`schema_version` 1 and:

| Field | Meaning |
| --- | --- |
| `id`, `url`, `local` | The entry removed, as `lunar.toml` wrote it; the clone at `local` stays. |
| `unrequired` | The vendors of `lunar.toml` that the removed vendor required and that nothing requires any more; they stay listed. |
| `notes` | A note for each vendor of `unrequired`, and one that the clone and the `trust.toml` entry stay. |
| `written` | The files written, in order: `lunar.lock`, `lunar.toml`. |

```json
{
  "schema_version": 1,
  "id": "extras",
  "url": "https://github.com/lunar-example/extras",
  "local": "../extras",
  "unrequired": ["tools"],
  "notes": [
    "vendor tools stays listed, but nothing requires it any more now that extras is gone: lunar vendor remove tools",
    "the clone /work/extras and the trust.toml entry of https://github.com/lunar-example/extras stay as they are"
  ],
  "written": ["lunar.lock", "lunar.toml"]
}
```

Exit status: 0; 4 for `cli.argument_invalid` (`lunar`, or a vendor that `lunar.toml` does not
list), `vendor.dependency_invalid` (another listed vendor hard-requires it; the message names who),
`vendor.lock_mismatch`, `config.edit_refused` and the trust errors; 1 for `vendor.incomplete`.

## `lunar publish`

```sh
lunar publish <vendor|lunar|plugins> (--out <dir>|--list) [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--lunar-dir <dir>] [--plugins <id>] [--plugins-dir <dir>]
```

The maintainers provide `lunar publish` through an unpublished command plugin for their own releases.
The plugin scans and exports public snapshots. lunar resolves the
provider from the project lock, supplies the locked source trees or working tree overrides, and
installs the verified output only after the plugin reports success. See the
[command plugin protocol](../reference/plugins.md#command-plugins).

The `plugins` source is exactly one vendor without features. `--plugins <id>` selects it: an entry of `lunar.toml` without `ref` other than `lunar` that `lunar.lock` locks and that is a vendor without features at its locked commit, else `cli.argument_invalid`. Without it, the only locked vendor without features is used; with several or none, the source is `unavailable` ("several vendors without features: name one with --plugins", "no vendor without features" or "lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`"), so that `publish vendor` and `publish lunar` still run and `publish plugins` reports the source. `--plugins-dir <dir>` replaces the selected vendor's locked commit with a working tree whose root `vendor.toml` has the selected `id` and no `namespace`; with no vendor selected, or another `id`, or a `namespace`, it is `cli.argument_invalid`. `--plugins` and `--plugins-dir` are also `cli.argument_invalid` for a command plugin that does not read the `plugins` source. The `vendor` source is lunar's repository at its locked commit by default; `--vendor <id>` selects another repository with features at its locked commit, and `--vendor-dir [<id>=]<dir>` a working tree of the selected repository, which must be that repository at its locked kind ([Commands of one repository](#commands-of-one-repository)). In the context `sources.plugins` is a list of at most one source, mounted at `/lunar/src/plugins`.

The plugin defines the export and scan rules, `publish.toml`, and the report.

## `lunar trust`

```sh
lunar trust list
lunar trust add <url> [--plugins none|sandbox|network|host] [--features]
lunar trust init
```

The sources the project trusts, in `trust.toml` ([trust.md](trust.md)). These commands skip the
trust check that every other command that loads the project runs, so they work while it fails.
`list` and `init` still check the tool pin of `lunar.lock [lunar]` (and are handed over to the pinned lunar that `lunar tool install` installed, [`lunar tool`](#lunar-tool-install-and-lunar-tool-list)); `add` only looks for the project
root and does not check the pin; with `--features` it also reads `lunar.toml`, `lunar.lock` and the
local clones, to check the locked commits.

`list` shows every source that needs trust and reads no network. Its JSON document
(`schema_version` 1) has `file` (`trust.toml`), `exists`, `sources` and `trusted`. Each source has
`kind` (`vendor`, `external`, `devices`, `source`, `toolchain`, `ak3`, `busybox`, `plugin`, `tool`), `id` (the plugin name for a plugin, `lunar` for `tool`), `url` (as written; for a plugin, the URL of its vendor),
`normalized` (the form `trust.toml` stores, or `null` for a URL that is not accepted), `from`, `at`
(where it is written, as in the `at` of an error), `trusted` and
`plugins` (the level of its `trust.toml` entry, or `null`) and `permission` (a locked plugin's permission, or `null`). The text table has a `PERMISSION` column, and its `PLUGINS` column adds `, features` for an entry with `features = true`. Each entry of `trusted` has `url`,
`plugins`, `features` (whether the entry has `features = true`) and `used` (whether a source has its URL).

`add` takes a full URL (`https://`, `ssh://` or `user@host:path`) or the stored form
`host[:port]/path`, and stores the normalized URL with `plugins` (default `none`), or gives an entry
that exists the level of `--plugins`; without `--plugins` an existing entry keeps its level. `--features` also writes `features = true`
(an existing entry keeps it without the flag), after it checks each commit that `lunar.lock` locks
for a repository with features at that URL on the `main` branch of the URL ([trust.md](trust.md#repositories-with-features));
a commit that is not there, or cannot be checked, is `trust.unconfirmed` and nothing is written,
and so is a `lunar.lock` whose rows at that URL changed between the check and the write.
Running it is the confirmation. Its JSON document
(`schema_version` 1) has `file`, `url` (normalized), `plugins`, `features` (whether the entry has
`features = true`), `checked` (each commit checked for `--features`, as `vendor` and `commit`) and
`result` (`added`, `updated` or `unchanged`).

`init` writes `trust.toml` with every source that `list` would show, each with `plugins = "none"`, except a repository whose plugins `lunar.lock` locks: it gets the highest permission among them, shown in the `PLUGINS` column of the list. A repository with features at the commit that `lunar.lock` locks gets `features = true`, with a `note:`, once each such commit is checked on the `main` branch of its URL (this needs the network); a commit that is not there or cannot be checked, or a vendor whose kind cannot be read at its locked commit, leaves the flag out, with a `note:` on stderr naming `lunar trust add '<url>' --features`.
It refuses when the file exists (`trust.exists`). In a terminal it lists the sources and asks once,
`[y/N]`; any other answer writes nothing (`trust.declined`). Without a terminal, or with `--json`,
running it is the confirmation: it writes the file and prints the list. Its JSON document
(`schema_version` 1) has `file` and `trusted` (each entry's `url`, `plugins` when it is not `none`,
and `features` when it is `true`), sorted by URL.

Exit status: 0; 4 for `trust.invalid`, `trust.exists`, `trust.declined`, a URL that is not accepted
(`cli.argument_invalid` for `add`, `trust.unconfirmed` for `init`), a locked commit that `add --features`
finds off `main` (`trust.unconfirmed`) or a project that does not load;
1 when lunar itself fails.

## `lunar plugin list`

```sh
lunar plugin list
```

The document has `schema_version` 1, `plugins` (the project's plugins and its vendors', empty outside a project) and `global`, an object for the global plugins ([Global plugins](../reference/plugins.md#global-plugins)):

| Field | Meaning |
| --- | --- |
| `global.plugins` | One object for each plugin of a global vendor, by name: those that can run, then the others. Each has `name`, `version`, `entry`, `entry_found`, `entry_path`, `permission`, `commands`, `reads`, `from` (`global:<id>`), `requires` (judged among the global plugins), `available`, `unavailable` (why not, or `null`), `shadowed_by` (`vendor:<id>` or the label of the project's plugin that shadows it, or `null`), `summary` and `dir`. |
| `global.unavailable` | `null`, or why the global plugins are not used at all (a `global.toml` or a directory that lunar cannot use), with `plugins` empty. |

`plugin show --json` of a global plugin has the fields of a project plugin's document, with `from` `global:<id>`, `available`, `unavailable` and `shadowed_by` as above, `features` and `overrides` empty and `lock_problem` `null`.

## Global install

```sh
lunar vendor add --global <[index/]id>[@<tag>]... [--allow-yanked]
lunar vendor update --global [<id>...] [--tag <tag>] [--allow-yanked]
lunar vendor remove --global <id>
lunar vendor show --global
```

What they do is in [cli.md](../cli.md#global-install). They read no project, and each document has `schema_version` 1. `add` and `update` print one document:

| Field | Meaning |
| --- | --- |
| `vendors` | The vendors named (every global vendor for `update` without IDs), each with `id`, `url` (as the index writes it), `tag`, `commit`, `previous_tag` (the tag before an update; `null` for `add`), `plugins`, `unusable` and `changed` (whether `global.toml` changed for it). |
| `vendors[].plugins` | The plugins that run as global plugins, as the rows of `global.toml`: `name`, `from` (`global:<id>`), `path`, `commit`, `permission` (always `sandbox`), `commands` and `reads`. |
| `vendors[].unusable` | The plugins that do not run, each with `name` and `reason`. |
| `notes` | Notes on the change: an index that could not be fetched, a release that needs a newer lunar, a tag that `update` imported again into the bare repository of a vendor that did not change (`changed` stays `false`), `the global vendors are up to date; nothing was written`, `no global vendor is installed`. |
| `written` | The files written: `global.toml`, or nothing. The bare repositories are not listed. |

```json
{
  "schema_version": 1,
  "vendors": [
    {
      "id": "acme-tools",
      "url": "https://github.com/acme/lunar-tools",
      "tag": "v1.2.0",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "previous_tag": null,
      "plugins": [
        {
          "name": "kfmt",
          "from": "global:acme-tools",
          "path": "plugins/kfmt",
          "commit": "0123456789abcdef0123456789abcdef01234567",
          "permission": "sandbox",
          "commands": ["kfmt"],
          "reads": ["vendor"]
        }
      ],
      "unusable": [
        {
          "name": "gate",
          "reason": "it has build hooks, which act only on a project's build, and no global vendor takes part in one"
        }
      ],
      "changed": true
    }
  ],
  "notes": [],
  "written": ["/work/data/lunar/global.toml"]
}
```

Both commands ask on the terminal, so with `--json` they can only succeed when nothing has to be asked: an `add` always asks and so stops with `trust.unconfirmed`, and an `update` that changes only tags and commits, or nothing, writes its document.

`remove` prints `removed` (the ID), `repository` (the bare repository of the vendor, which stays) and `written`. It always asks, so with `--json` it stops with `trust.unconfirmed`.

```json
{
  "schema_version": 1,
  "removed": "acme-tools",
  "repository": "/work/data/lunar/vendors/0123456789abcdef0123456789abcdef.git",
  "written": ["/work/data/lunar/global.toml"]
}
```

`show` prints `vendors`, each with `id`, `url`, `tag`, `commit`, `plugins` (the names of its approved plugins) and `newer` (the tag of a later release in the index cache that could be installed, or `null`), and `notes`, one of which names `lunar vendor update --global <id>` for each vendor with a `newer`, with `--tag <tag>` when an update without `--tag` would pick another release. An empty `vendors` means that no global vendor is installed.

```json
{
  "schema_version": 1,
  "vendors": [
    {
      "id": "acme-tools",
      "url": "https://github.com/acme/lunar-tools",
      "tag": "v1.2.0",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "plugins": ["kfmt"],
      "newer": "v1.3.0"
    }
  ],
  "notes": [
    "global vendor acme-tools has a newer release v1.3.0: lunar vendor update --global acme-tools"
  ]
}
```

Exit status: 0; 4 for `cli.argument_invalid` (a vendor that is installed already, not installed or not allowed as a global vendor, a name or command another global vendor has, an index other than the official one), `config.invalid`, `trust.unconfirmed` (no terminal, or `global.toml` changed while the terminal asked), `trust.declined`, `project.not_found` (`--project` names no project) and the `index.*` errors; 1 for `network.fetch_failed` and `index.unavailable`.

## `lunar plugin fetch`

```sh
lunar plugin fetch [--vendor-dir [<id>=]<dir>]...
```

Fetches the Cargo dependencies of the Rust plugins (`cargo` entry) that `lunar.lock` locks for the vendors, each at its locked commit (**Vendor Rust plugins** in [Build pipeline plugins](../reference/plugins.md)). It fetches no git repository and writes nothing to the lock; there is no `lunar plugin lock`, since `lunar vendor lock` locks the plugins of every vendor, a vendor without features included.

With `--json` it prints `schema_version` 2 and `vendor_plugins`, one object for each Rust plugin, by name. Each has `name`, `from` (`vendor:<id>`), `path`, `commit`, `cargo` (`host` or `network` for the isolation of `cargo fetch --locked`, `null` for a plugin that failed) and, for a plugin that failed, `error`: `code`, `message`, `hint` (absent when there is none) and `next`, as a failed command reports them ([errors.md](errors.md)). Version 1 had a `repositories` list as well; it is gone. A plugin that is broken at the locked commit (it cannot be extracted, or `lunar.lock` does not lock it as declared) is listed with its error, whatever its entry.

With `--vendor-dir [<id>=]<dir>` (once per repository with features) the command fetches instead the Cargo dependencies of the Rust plugins with hooks (`hooks` in `plugin.toml`) that each vendor working tree given declares, read in place and fetched by their own `Cargo.lock`, as a build with `--vendor-dir` runs them: on the host for permission `host`, otherwise in the network sandbox. Those plugins have no locked commit: `commit` is `""` in the JSON and the text form shows `working-tree`. A plugin above the `plugins` level that `trust.toml` gives the repository of the tree is not fetched, as a build would not run it, and is listed with `plugin.not_locked`. The plugins that `lunar.lock` locks, those of vendors without features included, are left to the command without the option. A plugin with hooks that is not fetched fails a build or a check from that tree with `plugin.not_fetched` and the hint to run this command (the `lunar-rust` plugin of the lunar vendor needs it before `lunar check --all --vendor-dir <dir>`, [Build pipeline plugins](../reference/plugins.md#the-scan-stage)).

A vendor without features that `lunar.toml` lists and `lunar.lock` does not lock stops the command with `vendor.not_locked` before anything is fetched. Where `cargo fetch` runs: a Rust plugin of `lunar` fetches by its own permission (on the host with permission `host`, in the network sandbox otherwise). All the Rust plugins of a vendor without features fetch on the host when that vendor has a host plugin with a `cargo` entry that is effective (no project plugin overrides it) and that `lunar.lock` locks as declared; otherwise they fetch in the network sandbox (an `exec` or `bin` host plugin does not count).

Exit status: 0; 1 when a plugin failed, or when lunar itself fails; 4 when the command stops with `vendor.not_locked`, `trust.unconfirmed`, `trust.conflict` or another configuration error ([errors.md](errors.md)). A project plugin that is not valid (read only when a vendor plugin is to be fetched) or a project that does not load stops it before anything is fetched, with the error document and its exit code (4). An error of one plugin after that, whatever its code (`plugin.not_locked`, `plugin.sandbox_unavailable`, `plugin.build_failed`, ...), is that plugin's `error` and a `warning[<code>]: plugin <name> of <from>: <message>` line on stderr with its `hint:` and `try:` lines; the others are fetched, stdout has the list, and the exit status is 1, not the exit code of the error.

With `--global` the command fetches instead the Cargo dependencies of the global Rust plugins ([Global plugins](../reference/plugins.md#global-plugins)), in a project or outside one; it reads no project and conflicts with `--vendor-dir`. Every plugin is fetched in the network sandbox into the cache of the global plugins. The JSON has `schema_version` 2 and `global_plugins`, one object for each global Rust plugin whose row holds, by name, with the fields of `vendor_plugins` (`from` is `global:<id>`, `cargo` is `network` or `null`, and `error` is there for a plugin that failed). A global plugin that is unavailable and has a next step to take gets a `warning:` line on stderr, and is not listed. The exit status is 0, or 1 when a plugin failed.

## `lunar plugin new`

```sh
lunar plugin new <name> [--rust]
```

Writes a new plugin of the project from lunar's templates into the first directory of
`[plugins] paths` (**Formats and a first plugin** in [Build pipeline plugins](../reference/plugins.md)).
Its JSON document (`schema_version` 1) has `name`, `dir` (the plugin directory, relative to the
project root when it is below it), `files` (the files written, relative to `dir`, in the order
written), `rust` (whether it is the Rust template) and `next` (the commands to run next: with
`--rust` first `cargo build --release --manifest-path=<path>/Cargo.toml --target-dir=<path>/target`,
with the plugin directory relative to the current directory when it is below it and absolute
otherwise, then
`lunar plugin show <name>` and `lunar plugin run <name> <BUILD>`).

Exit status: 0; 4 for a name that is not a plugin name (`cli.argument_invalid`), an empty
`[plugins] paths` (`config.invalid`), `plugin.exists` or a project that does not load; 1 when
lunar itself fails.

## `lunar init`

```sh
lunar init [DIR] [--source <id>]...
```

Writes the files of a new project from the templates compiled into lunar (`templates/project/` in
the build repository) into DIR: `lunar.toml`, `trust.toml`, `toolchains.toml` and
`sources/<id>.toml` for each `--source`, or for every source template without one. DIR defaults to
`--project`, else the current directory, and is created when missing. A file, directory or link
that exists at a path is kept and never replaced or followed, so in a project
`lunar init --source <id>` adds one source. A `sources/` that is a symbolic link is refused
(`config.link`) before anything is written. Each file is written in full next to its place and
then linked there, so a failed or interrupted run leaves no part of a file at its path (at most a
hidden `.<name>.<pid>.<n>.tmp` beside it). It needs no project, reads no network and writes no
lock.

The `lunar.toml` it writes names no vendor: the project loads once it names one and trusts its URL,
with `lunar vendor add lunar lunar-plugins` where an index lists them, or by hand (the file holds
the entry in a comment). The source and toolchain URLs of the templates need no
trust in their role ([trust.md](trust.md)).

Its JSON document (`schema_version` 1) has `root`, `written` and `kept` (paths relative to `root`,
in the order above) and `next` (the steps to take, as text). The text output lists the same.

Exit status: 0; 4 for `source.unknown` (a `--source` lunar has no template of; nothing is written)
or `config.link`; 1 when a file cannot be written.

## `lunar sources diff`

```sh
lunar sources diff [<id>...] [--apply [--key <key>]...]
```

Compares the project's files with the templates of the running lunar, key by key: the sources
named, or `toolchains.toml` and every `sources/*.toml` of the project. Tables are compared key by
key, arrays by their items regardless of order. It reads the files as TOML without loading the
project, so it works when this lunar rejects them, and it checks the tool pin of
`lunar.lock [lunar]` (the templates compared are those of the pinned lunar; a pinned lunar that `lunar tool install` installed takes over the command). It keeps no record of
an earlier template: the comparison is between two documents, and an applied change shows in the
project's git diff.

Each key that differs is one line:

| Mark | Change (JSON `change`) | `--apply` |
| --- | --- | --- |
| `~ key  old → new` | `changed`: the template has another value or type (`project`, `template`) | takes the template's value |
| `+ key = value` | `added`: only the template has the key (`template`) | adds it |
| `~ key  lacks the template's …` | `missing_items`: the project's array lacks items of the template's (`missing`, `extra`) | appends `missing`, keeps the project's items |
| `· key  the project has N more items (kept)` | `more_items`: the project's array has every item of the template's and `extra` more | nothing |
| `· key  only in the project (kept)` | `project_only` | nothing |
| `· key  the project has a table here, the template another value (kept)` | `project_table`: the project has a table where the template has a value of another type | nothing: the table may hold keys of the project's own |

A key is written as TOML writes a dotted key (`toolchain.clang`, `build.make_vars.LLVM`, a quoted
part where TOML needs one); `--key` takes it in that form, may be repeated, and limits `--apply` to
the keys named. A `--key` that names no key `--apply` would change is `sources.key_unknown`, before
any file is written. `--apply` keeps the comments and the layout and leaves the file in the TOML
style; it refuses a change that would drop a comment inside a replaced value (edit that key by hand).
It rewrites every file in memory before it writes any, and writes none unless each rewrite holds
exactly the expected values and each file still has the text compared (`sources.changed`
otherwise: run it again). It then writes each rewrite to a new file next to the project file, checks
every project file again, and renames each new file over its project file with the permissions
that file has then. A file to rewrite that is a symbolic link, or that is in a `sources/` that is
one, is refused (`config.link`). The checks go by path: a change made by another program between
the last check and the rename is not caught. An interrupted run leaves no part of a rewrite in a
project file, at most a hidden `.<name>.<pid>.<n>.tmp` beside it.

Its JSON document (`schema_version` 1) has `files` and `applied`. Each file has `file` (relative to
the project root), `template` (the source id, `toolchains.toml`, or `null`), `status` (`same`,
`differs`, `no_template` for a project source lunar has no template of, `missing` for a named
source or `toolchains.toml` the project lacks) and `keys` (each with `key`, `change` and the fields
of the table above). `files` describes the project before `--apply`. `applied` is `null` without
`--apply`, otherwise one entry per file changed, with `file` and the `keys` changed.

Exit status: 0; 4 for `source.unknown` (an id that is neither a project source nor a template),
`sources.key_unknown`, `config.invalid` (a file that is not valid TOML), `config.link`,
`lock.invalid`, `lock.tool_mismatch` or `project.not_found`; 1 for `sources.changed` or when a file
cannot be rewritten.

## `lunar fmt`

```sh
lunar fmt [--check] [PATH...]
```

Formats TOML files the way `scripts/fmt.sh` of the build repository does: the lunar style fix, then `tombi format --offline`, then the lunar style fix again. The exclusions of `tombi.toml` (`[files] exclude`) and `.lunar-style.toml` apply.

Without PATH it takes the project's TOML files (tracked and untracked, not ignored, found with `git ls-files`) from the project root. The project root must have a `tombi.toml`, else the command fails with `config.invalid` (exit 4). Symbolic links are skipped. With PATHs it takes those files and directories and needs no project. tombi is looked for in the absolute directories of `PATH` (a relative entry is not searched, since tombi runs in another directory).

It never loads the project or its `lunar.lock`: no tool pin check, no trust check and no hand-over. A tree that is no project can be formatted, and a lunar that differs from the pinned one still runs it.

`--check` writes nothing and prints `Would reformat: <absolute path>` for each file that would change. Without `--check` the command prints `Formatted: <path>` for each file it changed.

Its JSON document (`schema_version` 1) has `check` (whether `--check` was given), `files` (the number of files looked at) and `changed` (the paths of the files that would change, or that changed: absolute without PATH, as given or found below a PATH otherwise; a name that is not UTF-8 has its invalid bytes replaced).

Exit status: 0 when nothing needs formatting or the files were formatted; 3 when `--check` finds a file to format; 4 for `config.invalid` (no `tombi.toml`) and for `project.not_found` (no PATH and no project); 127 when tombi or, without PATH, git is missing (`tool.missing`, the message starts with `missing tool: tombi` or `missing tool: git`); 1 for any other error.

## `lunar tool install` and `lunar tool list`

```sh
lunar tool install [--commit <sha>]
lunar tool list
```

`install` builds the lunar that `lunar.lock [lunar]` pins, or the commit of `--commit` (the full 40 hexadecimal digits; a short one is `cli.argument_invalid`), into `<project>/.lunar/tool/<commit>/bin/lunar` and records it in `$XDG_DATA_HOME/lunar/installed.toml` (`~/.local/share/lunar/installed.toml` when `XDG_DATA_HOME` is unset or relative). Without a pin and without `--commit` it fails with `config.invalid` and the next step `lunar lock --tool`.

The source repository is the one the pin names: `lunar.lock [lunar] url`, lunar's own build repository when the pin has no `url` (as the hand-over and the pin check read it). Only without a pin is it `lunar.toml [tool] url`, else lunar's own. A repository other than lunar's own must be in `trust.toml` with `plugins = "host"`, else the command fails with `trust.unconfirmed` and the next step `lunar trust add '<normalized url>' --plugins host`. The commit must be on a branch or tag of the repository; a commit on none is refused with `tool.install_failed`.

Each install starts from scratch in its own working directory `.lunar/tool/.install-<pid>-<ns>` (mode 0700, removed afterwards): new git repositories, a new Cargo home and a new target directory. Nothing is reused from an earlier install, so every run downloads the Rust dependencies and builds from scratch, which takes several minutes. A working directory that an install stopped by a signal left behind is removed by the next install once its process is gone. The project root must be a UTF-8 path. `.lunar` must be a real directory of the user that others may not write (its group may, as other commands make it with the user's umask); `.lunar/tool` must be a real directory of the user that nobody else may write, and is made 0700. Before anything is fetched, the record directory is checked as below. Cargo runs `cargo build --release --locked -p lunar-cli --bin lunar` from `/` with `--manifest-path`, with the toolchain of `rustc --print sysroot` and without the inherited variables that configure cargo, rustc or rustup (`CARGO_*` except `CARGO_HTTP_*` and `CARGO_NET_*`, `RUSTC*`, `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUSTUP_*`), so `~/.cargo`, the project's and the repository's `.cargo/config.toml` are neither read nor written (cargo still reads `/.cargo/config.toml`, the one of its working directory `/`).

The binary is written into a new `<commit>/bin/lunar` in the working directory (directories 0700); while `installed.toml.lock` is held, that directory replaces `.lunar/tool/<commit>` as a whole (whatever was there is removed with the working directory) and the record is written. The record directory is 0700, the file and the lock file 0600; all must belong to the user and be writable by nobody else, and the directory may not be inside the project. The file has `schema = 1` and `installs = [ { binary, commit, project, sha256, url } ]`, where `project` is the canonical project root and `url` the normalized build repository. Records whose binary is gone are dropped at the next install. There is no prune command: remove `.lunar/tool/<commit>` to uninstall.

A failing step of fetching, checking, building or recording is `tool.install_failed` (exit 1); the message names the step and ends with the cause (the end of cargo's output for a failed build). Errors in the files it reads come first, before anything is fetched: `config.invalid` (a `[lunar]` table, `[tool]` table or url that is not valid, or no pin and no `--commit`), `trust.invalid` (a `trust.toml` that does not load, for a repository other than lunar's own) and `trust.unconfirmed`. Progress lines go to stderr (`tool: ...`, then cargo's lines).

The JSON document of `install` (`schema_version` 1) has `url`, `commit`, `binary`, `sha256`, `pinned` (whether `lunar.lock` pins this commit) and `record` (the path of `installed.toml`).

`list` shows every `.lunar/tool/<commit>/bin/lunar` and every record of this project. Its JSON document (`schema_version` 1) has `installs` and `record_problem` (`null`, or why the record could not be read). Each install has `commit`, `binary`, `url` (the normalized build repository of its record, or `null`), `pinned`, `recorded`, `verified` (whether the check of the binary passes) and `problem` (why not, or `null`). The text output is the table `COMMIT PINNED RECORDED VERIFIED PROBLEM`.

Neither command loads the project fully or checks the tool pin, because they exist for a lunar that differs from the pinned one. They read only `[lunar]` of `lunar.lock`, `[tool] url` of `lunar.toml` and, for a repository other than lunar's own, `trust.toml`.

Exit status: 0; 1 for `tool.install_failed`; 4 for `config.invalid`, `cli.argument_invalid`, `trust.invalid`, `trust.unconfirmed` or `project.not_found`.

### Hand-over to the pinned lunar

When `lunar.lock [lunar]` pins another lunar than the running one and `lunar tool install` installed it for this project, the commands that check the pin run the installed binary instead. It gets the same `argv[0]` and arguments, environment, standard streams and exit code, plus `LUNAR_DELEGATED=<commit>` in its environment. The handed-over lunar still checks its own commit and dirty flag and the trust as usual.

The binary runs only when all of this holds: the build repository that the lock pins (`[lunar] url`, lunar's own without it) is lunar's own or is in `trust.toml` at `plugins = "host"` now; the record of the user names this project, this commit and that repository (normalized); its binary is exactly `<project>/.lunar/tool/<commit>/bin/lunar`; `.lunar` belongs to the user and others may not write it (its group may), every directory from `.lunar/tool` down and the file belong to the user and are writable by nobody else (all opened without following links); and the SHA-256 of the opened file equals the record. The opened file itself is executed (`/proc/self/fd/<fd>`), so nothing can replace it between the check and the start. The hand-over needs `/proc`; without it lunar warns and does not hand over.

- No record for this project, commit and repository: no hand-over. The pin check stops the command with `lock.tool_mismatch`, whose hint is `lunar tool install`.
- A repository other than lunar's own that `trust.toml` does not list at `plugins = "host"` (any more): one warning line on stderr, no hand-over, and the pin check stops the command with `lock.tool_mismatch`.
- A binary that differs from its record (changed bytes, another path, a link, writable by others): `lock.tool_mismatch`, saying that the installed lunar is not the one `lunar tool install` recorded; the next steps are `lunar tool install` and `lunar lock --tool`.
- A record that cannot be used (directory or file writable by others, inside the project, unreadable): one warning line on stderr, then the command goes on as if nothing were installed.

A handed-over lunar does not look for a plugin's `bin` entry next to itself, since its directory is inside the project; `PATH` is still searched.

These are never handed over: `lunar lock --tool`, `lunar tool ...`, `lunar init`, `lunar doctor`, `lunar fmt`, `lunar schema`, `--help`, `--version` and any command with `--allow-tool-mismatch` (which still warns). `lunar trust add` does not check the pin either. `lunar version next` and `lunar version uname` load the project and are handed over like other project commands.

A lunar started with `LUNAR_DELEGATED` never hands over again and runs only when the lock pins exactly it. With no lock, no `[lunar]` or another pin it fails with `lock.tool_mismatch`, saying that another lunar handed the command over.
