# Vendor repositories

Status: schema 1, pre-1.0 (`0.x` releases may change it; each change comes with a migration path).
Chinese copy: [vendor.md](../../zh-CN/spec/vendor.md).

A *vendor* is a git repository of LunarKernel features, or, as a *vendor without features*, of build pipeline plugins only ([below](#vendors-without-features)). The build project (`lunar.toml`) says
where each vendor is fetched from; the vendor says what it is in a `vendor.toml` at its root.

## `vendor.toml`

```toml
name = "LunarKernel"
branches = ["*"]
description = "LunarKernel's own features, hooks and Rust crate"
id = "lunar"
members = ["oems/xiaomi"]
namespace = ""
schema = 1
skip = [
  "prototype",
  "scripts",
]
visibility = "public"

[license]
spdx = "GPL-2.0-only"
```

| Field | Required | Rule |
| --- | --- | --- |
| `schema` | yes | `1`. Any other value is an error that names the version this lunar reads. |
| `lunar_version` | no | The oldest lunar that reads the file, `X.Y` or `X.Y.Z`. A file that uses a field added after schema 1 was first published sets it, so an older lunar says "needs lunar X.Y or newer" instead of reporting an unknown field. |
| `id` | yes | Lower-case letters, digits and `-`, starting with a letter or digit. Matches the `id` of the vendor's entry in `lunar.toml`. |
| `name` | yes | Human-readable name, not empty, one line without control characters or `$`. The root vendor's name is the title of the generated Kconfig menu. |
| `description` | no | One sentence. |
| `namespace` | yes, with features | The prefix of the vendor's feature IDs. The `lunar` vendor at its repository root owns the root namespace `""`; the root vendor of any other repository with features owns one top-level name (lower-case letters, digits and `_`; not `include`, `allow`, `hw`, `tests` or `lunar`), and its features and members lie below it (`E-VENDOR-NS`). A member vendor's namespace is its directory (see below). A vendor that does not write it has no features ([Vendors without features](#vendors-without-features)).
| `visibility` | yes | `public` or `private`: the default visibility of the vendor's features (whether they may be published), which a feature's `manifest.toml` may override with its own `visibility`. |
| `branches` | yes, with features | `["*"]`, or the kernel branches the vendor serves (for example `android14-6.1`), each once. |
| `skip` | no | Top-level directories that hold no features, each a single directory name not starting with `.`, each once. See below. Root vendor only. |
| `members` | no | Member vendors in the same repository: directories, each holding its own `vendor.toml`, each once. Root vendor only. See below. |
| `requires` | no | Hard vendor IDs, optional dependency tables, and tables for vendors without features. Each vendor ID can appear once, and the vendor cannot list itself. See below. |
| `license` | yes | `{ spdx = "<SPDX expression>" }`, the default license of the vendor's features. It is not a fallback: each feature's license comes from its sources' SPDX headers or its own `[license]` ([Module information](../reference/features.md#module-information)). |
| `plugins` | no | Plugin directories of the repository, relative to its root, each once: names of letters, digits, `.`, `_` and `-` joined by `/`, without `.`, `..` or `.git`. Each holds a `plugin.toml`. A member's lie inside its directory, the root vendor's outside every member's. See [Plugins of a vendor](#plugins-of-a-vendor). |
| `vendors` | no | Where the vendors of `requires` that live in other repositories are fetched from: `{ id, url, ref }` each. lunar reads the format but cannot fetch such vendors yet, so the key is an error whenever it is present, even as `vendors = []`, that says to list the vendors in `lunar.toml` instead. |

Unknown fields are errors, so a typo never passes silently. The file follows the repository's
TOML style (`scripts/fmt.sh`).

Project `external` entries belong in `lunar.toml`. `vendor.toml` rejects this field.

The JSON Schema of this file is [vendor.schema.json](vendor.schema.json), printed by
`lunar schema vendor`. It states the same rules; a test fails when the two drift apart. Editors
that read JSON Schema (for example tombi) can use it to check the file while it is written.

### Directories the index skips

A feature is a directory holding `manifest.toml`; its ID is the
directory's path from the repository root. When lunar indexes a vendor it never descends into:

- the reserved top-level directories `.git`, `include` (headers shared by features) and `allow`
  (exemption entries, [allow.md](allow.md)), which the build gives a meaning by name;
- the top-level directories listed in `skip`;
- the data directories of the vendor's plugins: for a plugin whose plugin.toml says
  `data = ["<name>"]`, the directory `<name>` at the root of its own vendor and of every vendor
  whose `requires` lists that vendor (at `<member dir>/<name>` for a member). Only the plugin's
  hooks read them ([plugins.md](../reference/plugins.md#build-hooks)). A data directory that is or
  holds a feature directory is `E-VENDOR` in `lunar vendor check` and `lunar check --all`; that
  directory is then indexed as usual.

Listing a reserved directory in `skip` is an error, because it would suggest the build treats it
like any other skipped directory. The meaning of the reserved names may become a per-vendor
setting in a later revision.

A tree without `vendor.toml` is indexed with the reserved directories only, so older vendor commits
still build. `lunar vendor check` reports the missing file (`E-VENDOR`). A `vendor.toml` that does
not parse or breaks a rule stops the index (`vendor.manifest_invalid`): the directories it skips
cannot be trusted.

### Member vendors

One repository can hold several vendors. The `vendor.toml` at the root describes the *root vendor*;
its `members` lists directories that belong to other vendors, the *member vendors*, each with a
`vendor.toml` of its own:

```toml
# oems/xiaomi/vendor.toml
name = "LunarKernel Xiaomi features"
branches = [
  "android14-6.1",
  "android16-6.12",
  "android17-6.18",
]
description = "Features restored from Xiaomi stock firmware, and the fixtures that test them"
id = "lunar-xiaomi"
namespace = "oems/xiaomi"
requires = ["lunar"]
schema = 1
visibility = "private"

[license]
spdx = "GPL-2.0-only"
```

A feature belongs to the vendor whose namespace is the longest prefix of its ID (a member's
namespace is its directory); every other feature belongs to the root vendor. Feature IDs stay paths from the repository root, so a feature
keeps its ID when a member is split out or merged back. The rules:

- A member's `namespace` is its directory (`E-VENDOR-NS`). The root vendor's is `""` for `lunar`
  and one top-level name for any other repository, whose members lie below that name (`E-VENDOR-NS`).
- Members cannot be nested, and a member directory cannot be or lie inside a feature
  (`E-VENDOR-NS`). A `vendor.toml` below the root that `members` does not list is an error too
  (`E-VENDOR-NS`), so no directory changes owner silently.
- A member cannot list `members` or `skip`; the root vendor lists the top-level directories to skip
  (`E-VENDOR`). A member may list `plugins`, inside its directory.
- A member directory cannot pass through a `hw/` or `tests/` directory, which hold the hardware
  drivers and test fixtures of the vendor around them (`E-VENDOR`).
- A member's `branches` are a subset of the root vendor's, unless the root lists `"*"`
  (`E-VENDOR`).
- A member cannot be `public` inside a `private` root vendor (`E-VENDOR`).
- Each vendor ID of the repository is used once (`E-VENDOR`).

A member directory that `members` lists but that has no `vendor.toml` is `E-VENDOR`.

### Dependencies between vendors

`requires` lists the vendors whose features this vendor's features may depend on. It is direct
only: if `a` requires `b` and `b` requires `c`, features of `a` may not depend on features of `c`
unless `a` lists `c` too. A string is a hard dependency and must name a loaded vendor with features. A table
with `namespace` is optional and requires exactly `id`, `namespace` and `optional = true`. The namespace follows
the same rules as the vendor's own `namespace` and must match it when the vendor is loaded. A table with `features = false` names a vendor without features ([below](#vendors-without-features)).

```toml
requires = [
  "lunar",
  {
    id = "lunar-beta",
    namespace = "oems/beta",
    optional = true,
  },
]
```

| Dependency | Loaded | Absent |
| --- | --- | --- |
| Hard | Relations and plugin scope work normally. | Indexing fails. |
| Optional | Works like a hard dependency. Unknown feature IDs still fail the usual checks. | The namespace identifies missing targets. Relations to them cannot activate. |

Loaded optional dependencies count in cycle checks. Declarations of the same absent vendor must
agree on its namespace. An absent namespace cannot equal that of another absent or loaded vendor.
An unknown name belongs to the longest matching namespace, with a match at the namespace itself
or below it on a `/` boundary. An existing ID or alias takes precedence. Invalid dependency sets
fail with `E-VENDOR-DEP`.

`lunar vendor check` and `lunar check --all` report `N-OFF` for relations to declared absent vendors
and for references that can only be checked with the vendor loaded. In a build, an absent
`requires`, `corequires`, module-form `optional` target or contribution host fails when needed.
A selected contributor needs its host even when the contributor is disabled. A built-in `optional`
target is left out with `N-OFF`. `after` adds no ordering and `conflicts` never fires for an absent
target. Naming an absent feature in a profile, board or device selection, a layer relation, a plan
hook's `select` or a key's `selects` is an error that names the absent vendor. Board exclusions
that match nothing still warn.

References to an absent vendor's Kconfig symbols, headers and Rust exports cannot be fully checked.
A Kconfig symbol that no loaded feature defines, and whose longest matching vendor prefix is the
absent vendor's, counts as existing and is not reported as a leak.
Guard optional headers with `#if IS_ENABLED(...)` and run vendor CI with and without the optional
vendor. Optional dependencies let an export omit a member and still build its index. Publishing
still reports an exported feature whose `requires` names a feature removed by the export.

For each feature, lunar checks:

- All five relation kinds can name features of the feature's own vendor or a vendor listed in
  `requires`. Other vendors trigger `E-OEM-LEAK`. `requires`, `corequires` and `after` also
  trigger `E-REL`, as do all five relation kinds when naming an undeclared absent vendor.
- `support.branches` is a subset of the vendor's `branches`, unless the vendor lists `"*"`
  (`E-BRANCH`).
- A feature whose `[origin]` says it is reverse engineered cannot live in a `public` vendor
  (`E-ORIGIN`). This rule runs in `lunar vendor check` only, so older locked commits still build.

A build fails with `vendor.branch_unsupported` when it selects a feature of a vendor that does not
serve the profile's kernel branch. Duplicate symbols, capability providers and KMI slots
(`E-SYM-DUP`, `E-PROV`, `E-KMI`) are checked across all vendors; when the repository has more than
one vendor, their messages name the vendor of each feature.

Vendor problems (`E-VENDOR`, `E-VENDOR-NS`, `E-VENDOR-DEP`) stop the index, because features cannot
be attributed to a vendor. The error codes are `vendor.manifest_invalid`,
`vendor.namespace_conflict` and `vendor.dependency_invalid`.

### Vendors without features

A repository that brings only plugins writes no `namespace` in its root `vendor.toml`:

```toml
schema = 1
id = "lunar-plugins"
name = "LunarKernel plugins"
description = "Official lunar plugins: publishing, zram stress checks, device benchmarks"
visibility = "public"
plugins = [
  "device-bench",
  "publish",
  "zram-stress",
]

[license]
spdx = "Apache-2.0"
```

- lunar scans none of its features, module groups, `allow/`, `include/` or data directories: it reads only `vendor.toml` and the directories in `plugins`. `branches`, `members`, `skip` and `vendors` cannot be written (`E-VENDOR`); `schema`, `id`, `name`, `visibility` and `license` are required as before, and `requires` may be written. A repository without a root `vendor.toml` is `E-VENDOR`.
- Its `id` equals its entry in `lunar.toml` (an entry without `ref`, [below](#the-vendor-list-in-lunartoml)), and every loaded vendor's ID (with features, branch or without features) is unique, else `E-VENDOR`.
- It is not a vendor source. Every place that indexes features (build, plan, `vendor check`, bless, allow, `dev`, the `vendor` source of command plugins) refuses a root `vendor.toml` without `namespace` with `E-VENDOR` ("a vendor without features is not a vendor source; list it in the vendor list of lunar.toml"), and `--vendor-dir` also checks that the root `id` is the `lunar` entry's. `lunar vendor show` shows such a clone under the `lunar` entry as an error, and a vendor without features with `namespace` "(without features)" and its plugins.
- Its plugins are locked and read like a vendor's ([Plugins of a vendor](#plugins-of-a-vendor)), from the locked commit only. Their scope is not their own vendor's: they act on the vendors that require it (below, and [plugins.md](../reference/plugins.md#scope)). It has no data directories, so a plugin's `data` is read at the roots of those vendors, and its plugins cannot write `embed` hooks.

A vendor requires it, or another vendor without features, with a table that has `features = false`:

```toml
requires = [
  "lunar",
  {
    id = "lunar-plugins",
    features = false,
  },
  {
    id = "lunar-extra",
    features = false,
    optional = true,
  },
]
```

| Entry | Meaning |
| --- | --- |
| `"lunar"` | Hard dependency on a vendor with features. |
| `{ id, namespace, optional = true }` | Optional dependency on a vendor with features. |
| `{ id, features = false }` | Hard dependency on a vendor without features. |
| `{ id, features = false, optional = true }` | Optional dependency on a vendor without features. Absent from `lunar.toml`, it is a legal absence and its plugins are not there (`N-OFF`). |

`features` can only be `false` (`features = true` says to drop it, since vendors with features are the default), and a table with `features = false` has no `namespace`. `optional = false` is an error: leave it out. A vendor from a branch (`ref`) cannot write such an entry or be named by one.

Checks, all `E-VENDOR-DEP`:

- One repository: a `features = false` entry that names a vendor of the same repository (it has features) fails ("vendor X is in this repository and has features; drop features = false"). Nothing else is checked there: the feature index never reads or depends on a vendor without features, and the indexes built without a project (`allow`, `dev`, command plugins) skip these entries.
- The project: the vendor graph of the loaded vendors with features (from the feature index) and the vendors without features of `lunar.toml` (from their `vendor.toml` at the locked commit). A hard entry must name a vendor without features that `lunar.toml` lists; an optional one that is not listed is absent. A vendor without features may require vendors with features or other vendors without features, hard or optional, never a branch vendor. Optional vendors with features that it names but that are not loaded are checked against the others by namespace, as in [Dependencies between vendors](#dependencies-between-vendors), but only for its own plugins. The whole graph has no cycle.
- The data directories of a vendor without features' plugins: see [plugins.md](../reference/plugins.md#data-directories).

Where the project graph is checked: `lunar vendor lock` checks the candidate lock (all vendor and plugin rows it is about to write), so that the first lock of a vendor without features works; commands that use the lock (build, plan, `profile show`, `plugin list` and `plugin show`, `vendor check`, `check --all`, hooks and keys) check it against the lock, and a vendor without features that has no lock row is `vendor.not_locked` ("run `lunar vendor lock`"). `lunar.toml` loading checks only the format. `lunar lock --tool` and `lunar external lock` run no graph check, so that they work before the new vendor is locked.

### Other repositories with features

An entry without `ref` other than `lunar` is a *repository with features* when the root
`vendor.toml` at its locked commit sets `namespace` to one top-level name:

```toml
schema = 1
id = "acme"
name = "Acme"
description = "Acme's drivers"
namespace = "acme"
visibility = "public"
branches = ["*"]
members = ["acme/oem"]
requires = ["lunar"]

[license]
spdx = "GPL-2.0-only"
```

- The kind is read at the commit in `lunar.lock`, and `lunar vendor lock` reads it at the commit it
  is about to lock; the work tree never decides it. An entry that `lunar.lock` does not lock yet is
  read as a vendor without features until `lunar vendor lock` locks it. A locked entry whose kind
  cannot be read at its locked commit stops the feature index
  ([below](#the-vendor-list-in-lunarlock)). Its root `id` equals its entry in `lunar.toml` (else
  `vendor.manifest_invalid`), and its URL needs `features = true` in `trust.toml` like `lunar`'s
  ([trust.md](trust.md)).
- Its features, module groups and subsystems lie below `<name>/` (feature IDs such as
  `acme/drv/x`), its members below `<name>/` too (`acme/oem`, namespace `acme/oem`), and its headers
  below `include/<name>/`. A read of `<name>/...` or `include/<name>/...` goes to this repository at its
  locked commit; every other path goes to lunar's. Its other root entries (`vendor.toml`, `allow/`,
  plugin and data directories) are not read through the feature index.
- Its features, members, aliases and headers join the project's feature index beside lunar's, so
  `requires`, aliases and the relation rules work across both, and `lunar vendor show` shows its
  `vendor.toml`.

The rules across the repositories with features (`E-VENDOR-NS` unless named otherwise). Each stops
the feature index and `lunar vendor lock`, except the header rule, which the manifest checks report:

- Only lunar's repository has the empty root namespace, root namespaces are distinct, and a root
  namespace is not a top-level entry of lunar's repository.
- Every feature, subsystem and group of the repository lies below its root namespace; an include
  path lies below `include/<name>/`; lunar's repository has nothing in `include/<name>/`.
- A feature of the repository installs headers, written in `integrate.headers` or derived from its
  `include/`, only below `include/<name>/` (a file there, not the directory itself), and never
  `include/lunar/optional_abi.h`; a feature of lunar's repository installs none into
  `include/<name>/`. A destination counts as the file system resolves it: `./include//acme/x.h` is
  `include/acme/x.h`. The manifest checks report it for the features they check, and a build stops
  on it before it stages anything, for the headers of the unselected `optional` and `after` targets
  it installs too.
- Vendor IDs are unique across every repository with features (`E-VENDOR`; `lunar vendor lock` also
  refuses another entry of `lunar.toml` with the ID of a vendor of one of them,
  `vendor.manifest_invalid`), and Kconfig prefixes of vendors of different repositories neither equal
  nor contain each other.
- An optional vendor that is not loaded belongs to the repository that declares it: lunar's
  repository declares none inside the root namespace of another repository, another repository
  declares them only below its own root namespace, and its Kconfig prefix neither equals nor
  contains that of a vendor of another repository.
- An alias is not the ID of a feature of another repository, nor an alias of another repository
  (`E-REL`).
- Vendor dependencies resolve over the vendors of every repository and form no cycle
  (`E-VENDOR-DEP`).
- lunar's repository has a root `vendor.toml` once another repository with features is loaded:
  without one it has no vendor that `requires` can name or that holds its Kconfig prefix
  (`E-VENDOR`).

### Several repositories with features

A build, `build --plan`, `profile show`, `explain` and `device gaps` read every repository with
features of the project:

- Each repository is staged in its own directory, `work/<build>/vendor/<id>/` (`<id>` is its entry
  ID, `lunar` for lunar's), with its features, the header targets of the selected features that it
  owns, its `include/` and the `allow/` of its vendors. A path goes to the repository whose root
  namespace is its first name (or that `include/<namespace>/` it lies in), and to lunar's
  otherwise. In the kernel tree every feature stays at `lunar/<id>/`, since namespaces do not
  overlap; the shared headers of each repository are copied in turn, lunar's first, and a file that
  is already there is an error.
- `build.json` has one row in `vendors` for each repository, lunar's first, then the others in
  the order `lunar.toml` writes the entries in, and each feature records its `repository`
  ([build.md](../reference/build.md)). `build --plan`, `profile show` and `explain` give a feature of
  another repository its entry ID as `repository`; a feature of lunar's repository has none.
- `lunar/Kconfig` keeps lunar's features in the main menu, titled with the `name` of lunar's root
  `vendor.toml`; each other repository that contributes a Kconfig source gets a submenu inside it,
  titled with the `name` of its own root `vendor.toml`, in `lunar.toml` order. A contributor's
  Kconfig goes by the contributor's repository, not by its host's.
- `--vendor-dir [<id>=]<dir>` can be given once per repository (no ID: lunar's); the others are read
  from their locked commits. The same ID twice is `vendor.directory_invalid`. The tree given for
  another repository must be that repository at its locked kind: its root `vendor.toml` has its
  entry ID and a `namespace`, and its lock row is a repository with features (otherwise
  `vendor.directory_invalid`); its URL needs `features = true` in `trust.toml` like a locked commit.
- The vendors of such a repository may list `plugins`, and the root vendor's plugin directories may
  lie anywhere in it outside its members' directories, as in lunar's. lunar reads each plugin, and
  each data directory at a vendor's root, from the repository of the vendor that declares or holds
  it, never by its path: from the tree given for that repository (in place, through directories
  only, up to the `plugins` level that `trust.toml` gives its URL) or from its locked commit (the
  plugin.toml the index read, up to the same level). From a tree, the index reads the root and
  member `vendor.toml` files and every `plugin.toml` through directories only too: a link or a
  special file on the path of a `vendor.toml` stops the index, and a `plugin.toml` behind one is
  left out of the index and refused when the plugin is read (`plugin.not_locked`). A plugin acts on the vendors of another repository
  (lunar's included) only as the `scope` of its lock row records them
  ([trust.md](trust.md#scope-of-a-plugin)). Plugins are found in lunar's repository, then
  in the other repositories in `lunar.toml` order, then in the vendors without features; a plugin
  name is declared once across all of them (`trust.conflict`).
- `build --bless` writes the goldens of each repository into the tree given for it, once, at the end
  of the build. When a golden of a repository read from its locked commit would change, it writes no
  golden of any batch ("pass --vendor-dir <id>=<dir> to bless <id>"): `vendor.bless_failed`, or the
  build's own error when the build failed.
- `#include <ns/...>` of a header of another repository (`ns` its root namespace) follows the
  rules of `E-OEM-LEAK` ([features.md](../reference/features.md)).
- A module group of such a repository (a directory with a `group.toml` below its namespace) is built
  like one of lunar's: its `group.toml` and files are read from that repository, at its locked commit
  or from the tree given for it. A plan hook gets it when the hook's plugin sees the group's vendor
  or belongs to that repository, and the embed plugin that gets the modules must see every group
  of the build ([plugins.md](../reference/plugins.md#build-hooks)).

Current limits, each an error and never ignored:

- The Rust runtime comes from lunar's repository: a runtime that such a repository provides is
  `vendor.not_supported`. The features of such a repository whose vendor requires the runtime's
  vendor directly are in its scope like lunar's: one scan reads them with lunar's, each copied from
  its own repository into the one tree the plugin reads, and the scan record of `build.json` lists
  them ([plugins.md](../reference/plugins.md#the-scan-stage)).

The commands of one repository (`vendor list`, `vendor check`, `vendor bless`, `vendor render`,
`dev start`, `allow diff` and command plugins, `publish` included) work on lunar's repository, or the
one `--vendor <id>` selects, and always read it with the other repositories with features at their
locked commits, whether or not it requires their vendors. Another repository whose kind is known
(lunar's always is) and that cannot be read there (lunar's clone or commit, `features = true` in
`trust.toml`, or its index) is an error, except for `vendor check`, which reports it as an
`N-UNCHECKED` note and goes on; an entry whose kind cannot be read at its locked commit (its clone or
the commit is missing, say) stops none of them on its own except `dev start`, which resolves its
profile as a build does, and selecting it with `--vendor` is `vendor.unknown`
([commands.md](commands.md#commands-of-one-repository)). A `dev` session applies the patches of the
profile's features of another repository from that repository's locked commit and never exports
them.
`check --all`, `allow list` and `plugin fetch` read every repository and take `--vendor-dir` once
per repository.

### Plugins of a vendor

```toml
plugins = ["tools/zram-tune"]
```

A vendor, with or without features, brings build pipeline plugins by listing their directories in `plugins`;
and each member vendor list their own. The paths are relative to the repository root. A member's
plugin directories lie inside its directory and the root vendor's outside every member's
directory (`E-VENDOR`), so the directory says which vendor brings a plugin: the one that the plugin
works with and whose `requires` decide its scope ([plugins.md](../reference/plugins.md)). lunar
reads them at the vendor's locked commit, never from the local clone's working tree:

- `lunar vendor lock` reads the root `vendor.toml`, the members' and each `<path>/plugin.toml` at
  the commit it locks,
  checks each manifest as lunar checks a project plugin, and records each plugin in the `plugin`
  table of `lunar.lock` with that commit, the path and the permission of its `plugin.toml`, and for a plugin with hooks also its `hooks` and `[gates]` (and its `[inspect]` when it has one). A
  listed directory without `plugin.toml`, an invalid manifest or two directories that declare one
  plugin name stop the lock: the last is `trust.conflict` and names both places, and so is a plugin
  name that another vendor locks ([plugins.md](../reference/plugins.md)). A
  plugin with a `cargo` entry is a Cargo package of its own: its directory holds `Cargo.toml` and
  `Cargo.lock` (each Rust plugin has its own pair), every Cargo input stays inside the directory, and `lunar plugin fetch` fetches its dependencies
  ([plugins.md](../reference/plugins.md)). A listed
  directory whose name (its last component) a plugin of the project has is overridden
  first: it is not read, checked or locked, so it needs no trust and is no conflict. The lock prints
  a `note:` line for it (above the changes when it asks in a terminal), and its JSON lists it in
  `overridden`. The project's plugins are read for this only when `vendor.toml`
  lists a plugin; a broken one of them (an invalid manifest, two plugins of one name) then stops the
  lock with an error that says so and names it, and otherwise is no concern of the lock.
- Every plugin of the repository, a member's included, is locked with `from` `vendor:<id>`, the
  vendor ID of `lunar.toml`, and the repository's commit. The permission of every locked plugin
  must be within the `plugins` level of the vendor URL's entry in `trust.toml`
  ([trust.md](trust.md)), the repository's own entry: a member's plugin never borrows the level of
  another vendor. A lock change that needs a higher level asks in a
  terminal, and refuses without one.
- `lunar plugin list`, `plugin show` and `plugin run` find the plugins of the locked
  commit, extracted for the command below `$LUNAR_HOME/tmp` and removed when it ends. A plugin that
  `vendor.toml` declares but `lunar.lock` does not lock with the same commit, path and permission is
  listed as `not locked` and does not run (`plugin.not_locked`); so is a plugin whose `hooks`, `[gates]` or `[inspect]` at the locked commit differ from its row. A plugin of the project with the
  same name wins over a vendor plugin, and the listing says so in a `note:` line.
  A plugin that cannot be extracted (a symbolic link in its directory, say) is left out with a
  `note:` line; the other plugins stay usable.

The plugin manifest and the sandbox are described in
[Build pipeline plugins](../reference/plugins.md).

## The vendor list in `lunar.toml`

```toml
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

  {
    id = "qcom",
    local = "../src-qcom",
    ref = "refs/heads/lunar/{branch}",
    url = "https://git.example.com/src-qcom",
  },
]
```

| Field | Rule |
| --- | --- |
| `id` | The vendor ID, as in its `vendor.toml`; each ID once. |
| `url` | An `https://`, `ssh://` or `git@host:path` URL; each repository once (compared normalized). |
| `local` | The local clone, relative to the project directory; each directory once. |
| `ref` | Only for a vendor other than `lunar`, where it makes a source repository vendor: `refs/heads/` and a branch name with `{branch}` exactly once, for the KMI branch, and no other brace, whitespace or control character. The `lunar` vendor has none; it is locked at the `main` branch of its local clone, and so is every other entry without `ref`, a repository with features or a vendor without features. |
| `tag` | Only on an entry without `ref` (beside `ref` it is `config.invalid`): a tag name of letters, digits, `.`, `_`, `+`, `-` and `/` between names that do not start with `.` or end with `.lock`. The entry is then locked at the commit that `refs/tags/<tag>` of its local clone peels to instead of its `main` ([below](#the-vendor-list-in-lunarlock)). Optional. |

`lunar` is the main vendor repository of the features. Member vendors come with their repository and are
not listed here. An entry without `ref` other than `lunar` is locked at one commit like `lunar`; it is
a [repository with features](#other-repositories-with-features) when its root `vendor.toml` at that
commit sets `namespace`, and a vendor without features otherwise. An entry with `ref` is a source repository locked once per KMI
branch ([Source repository vendors](#source-repository-vendors)). The `[vendor]` table of earlier
lunar versions is an error (`config.vendor_table`) whose message shows the replacement. Its
`generate_modinfo` and `subsystem_menus` switches live in `[general]` now.

### Source repository vendors

A vendor other than `lunar` holds module groups only, for now ([group.md](group.md)). Its
`vendor.toml` (at the root of each of its branches) has:

- `id` equal to its entry in `lunar.toml`, and `branches` that list the KMI branch of the commit
  (or `"*"`);
- a `namespace` under `groups/`, such as `groups/qcom`; the namespaces of two such vendors do not
  overlap (neither is the other or lies in it);
- no `members`, `skip` or `plugins`, and `requires` only of vendors that `lunar.toml` lists. A `features = false` entry is not supported yet in a source repository vendor, and no `features = false` entry can name one.
  Optional dependency tables are not supported yet.

Its repository has no features (no `manifest.toml` anywhere) and no top-level `allow/`. Each of
these limits is an error that says "not supported yet", never ignored. Every `<dir>/group.toml` of
the commit is a module group with the ID `<namespace>/<dir>`; a `group.toml` at the repository root
is an error. A `group.toml` with an `[msm]` table is a group that lunar builds and must pass its
checks ([Vendor module groups](../reference/build.md#vendor-module-groups-module_groups));
any other must be the format of the scripts, with only the keys `id`, `description`, `branches`,
`base_config`, `member`, `amend` and `schema`, `id` equal to the group ID and `branches`, when
written, listing the KMI branch.

`--vendor-dir` reads a working tree for lunar's repository, or with `<id>=` for another repository with features ([Several repositories with features](#several-repositories-with-features)).

## The vendor list in `lunar.lock`

```toml
vendor = [
  {
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "project",
    id = "lunar",
    url = "https://github.com/Lunation-Studio/lunarkernel_vendor_oss",
  },

  {
    branch = "android14-6.1",
    commit = "245bc430dfcd348a8bccc7aedb50e2b881f39219",
    from = "project",
    id = "qcom",
    ref = "refs/heads/lunar/android14-6.1",
    url = "https://git.example.com/src-qcom",
  },
]
```

`lunar vendor lock` sets the commit of the `lunar` vendor, and of every other entry without `ref`, to the `main` branch of its local clone (the row has neither `branch` nor `ref`, and each ID has at most one such row). The commit of `lunar`, and of every other repository with features, must also be on the `main` branch of its URL when its row changes, or while its URL lacks `features = true` ([trust.md](trust.md#plugin-source)). A
build without `--vendor-dir` exports the locked commit. The `[vendor]` table of earlier versions is
an error (`lock.vendor_table`) whose message shows the replacement with the same commit.

The kind of every locked entry without `ref` other than `lunar` is read at its locked commit. When
it cannot be read there (the clone is gone, lacks the commit, or its root `vendor.toml` does not
parse there), the entry may be a repository with features, so the feature index stops with why and the lock audit does not run (an `N-UNCHECKED`
note in `lunar vendor check`, an `unavailable` `lock` section in `lunar check --all`). This holds in
a project whose only repository with features is lunar's too, for a locked vendor without features
whose clone is gone, with or without plugin rows.

An entry with `tag` is locked at the commit that `refs/tags/<tag>` of its local clone peels to, whatever its work tree and branch (no warning about either), and its row records `tag` (`tag = "v1.0.0"`); a row locked per KMI branch never has one (`lock.invalid`), and a lock without tags is written as before, so the lock version stays 4 (a lunar that does not know `tag` cannot read a row with it). A local clone without the tag is `vendor.commit_missing` with `next` `lunar vendor update <id>`. Before it writes, `lunar vendor lock` reads no network for the tag:

1. When the previous lock locks the same ID, URL and `tag` at another commit, the tag was moved: `vendor.tag_moved`, nothing is written. A new `tag` in `lunar.toml` is not a move; its rows, plugin rows included, are locked anew.
2. When a cached index ([index.md](index.md#the-cache)) lists the entry's URL with this tag, the commit must be the one the index pins, and the indexes that list it must agree on it; otherwise `vendor.index_mismatch`, nothing is written. A cache that cannot be read, or no index that lists the URL or the tag, prints a `note:` (not checked against an index).

A build that reads the locked commit records `tag` in the repository's row of `vendors` in `build.json`; one with `--vendor-dir` does not. A row whose `tag` differs from the `lunar.toml` entry (one with and one without included) is `vendor.lock_mismatch` where the vendor is read; `lunar lock --tool` and `lunar external lock` do not check it.

A source repository vendor has one entry per KMI branch: `branch` is the KMI
branch and `ref` the vendor's `ref` with `{branch}` replaced. The KMI branches are the `kmi.branch`
values of the project's `sources/`. For each of them, sorted, `lunar vendor lock` resolves the ref
in the local clone (as it reads the local `main` of `lunar`); a KMI branch whose ref the clone does
not have is skipped with a warning (create the branch with `git branch lunar/<branch>
origin/lunar/<branch>`), and a vendor whose clone has none of them is `vendor.not_locked`. A KMI
branch that the lock already pins but whose ref the clone has lost is `vendor.commit_missing`: a
partial clone never removes a pin. An entry goes only when its KMI branch leaves `sources/` or its
vendor leaves `lunar.toml`; `lunar vendor lock` drops the entries of vendors that `lunar.toml` no
longer lists, with their groups and plugins. An entry whose `url` or `ref` differs from `lunar.toml`
(with the template expanded) is `vendor.lock_mismatch` where it is used, and so is a row of another kind than its `lunar.toml` entry (rows without `branch` and `ref` for an entry with `ref`, or the other way round). Rows of both kinds for one ID are `lock.invalid`. `lunar vendor lock` of an ID first drops all rows of the other kind (with their groups and plugins), so a change of kind leaves no old row. The `lunar` entry and every other entry without `ref` (a repository with features or a vendor without features) have
neither `branch` nor `ref`; every other entry has both, and each vendor and branch is locked once.

The module groups of those commits are recorded in the `group` table,
derived from the commits like the `plugin` table:

```toml
group = [
  {
    branch = "android14-6.1",
    builder = "lunar",
    commit = "245bc430dfcd348a8bccc7aedb50e2b881f39219",
    from = "vendor:qcom",
    id = "groups/demo/wifi",
    path = "wifi",
  },
]
```

`id` is `groups/` and parts of letters, digits, `.`, `_`, `+` and `-`; `path` the group's directory
in the repository; `builder` `lunar` (a `group.toml` with `[msm]`) or `scripts`; `from` names a
vendor locked for the same `branch` at the same `commit`. Each ID is locked once per branch. Any
other entry is `lock.invalid`. lunar reads and writes lock version 4 only: the `version` is read first, and another one is `lock.invalid` before anything else is decoded (the hint says how to move a version 3 lock by hand, see [errors.md](errors.md)).

The plugins that a vendor declares, a vendor without features included, are locked with it, one entry each in the `plugin` table:

```toml
plugin = [
  {
    name = "zram-tune",
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "vendor:lunar",
    path = "tools/zram-tune",
    permission = "sandbox",
  },
  {
    name = "lunar-rust",
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "vendor:lunar",
    hooks = [
      "scan",
      "generate",
      "inspect",
    ],
    path = "plugins/lunar-rust",
    permission = "sandbox",

    gates = {
      inspect = [
        {
          codes = [
            "kmi.kcfi_mismatch",
          ],
          id = "hooks",
          units = "built",
        },
      ],

      scan = [
        {
          codes = [
            "E-RUST",
          ],
          id = "unsafe",
          units = "feature",
        },
      ],
    },

    inspect = {
      dwarf = {
        symbols = [
          "lunar_rust_vh_",
        ],
      },
      markers = {
        image = {
          symbols = [
            "lunar_rust_vh_",
          ],
        },
        objects = {
          sections = [
            ".rodata..lunar_kcfi",
          ],
          symbols = [
            "lunar_rust_vh_",
          ],
        },
      },
    },
  },
]
```

`name` is the plugin name and the last component of `path`. `from` names the vendor that declares the plugin, and `commit` records its locked commit.

`hooks` lists the stages from `plugin.toml`, and `gates` records its `[gates]` table. `inspect` records the `[inspect]` table of markers lunar looks for in objects and the image. Omit fields without a corresponding declaration. `lunar vendor lock` writes `hooks` and `gates` for plugins with hooks and `inspect` for the plugin that answers the `inspect` hook. See [Build hooks](../reference/plugins.md#build-hooks) and [The inspect stage](../reference/plugins.md#the-inspect-stage).

The lock version is 4. Older lunar versions reject rows with these fields. If a hook needs a missing field, its plugin has status `not_locked`. Run `lunar vendor lock` to refresh the row. An entry whose `from` names no vendor of the
lock or a vendor locked per KMI branch, whose commit is not that vendor's commit, or whose `scope` is not a sorted list of vendor IDs, and two entries with one name, are `lock.invalid`. The project's own plugins are
never locked.
A plugin that acts on a vendor of another repository (of a vendor without features, of lunar's repository or of another repository with features) has `scope`, the sorted IDs of those vendors (left out when it is empty; [trust.md](trust.md#scope-of-a-plugin)). `lunar vendor lock` computes it from the locked commits, shows it in the `scope` of the `plugins` entries of its JSON, and asks for a confirmation when it widens. A plugin row is called locked when its name, `from`, `path`, `commit`, `permission`, `hooks`, `gates` and `inspect` match the declaration; `scope` is not part of that comparison, it is checked separately (a plugin that would act on a vendor its row does not list is unavailable, and `lunar vendor check` and the `lock` section of `lunar check --all` report a row whose `scope` differs from the computed one as `vendor.lock_mismatch`).

## Command line

- `lunar vendor lock` locks `lunar` first, then the remaining entries without `ref` in ID order, then the source repository vendors. It also locks each vendor's declared plugins.
- Entries without `ref` use the local clone's `main` unless they specify a `tag`. A dirty work tree or one off `main` triggers a warning.
- Before writing, lunar checks the candidate vendor graph, plugin scopes, sources of `network` and `host` plugin rows, and Rust plugin Cargo inputs. When a feature repository's row changes or its URL lacks `features = true`, lunar also checks the commit source over the network. A failed check leaves the lock untouched.
- Output has one block per vendor. For `lunar` and vendors without features, it lists each plugin with its path and permission and reports overridden plugins. For a source repository vendor, it shows one row per KMI branch with its commit, whether it is new,
  changed, unchanged or not present, and the number of its module groups. The JSON document has
  `schema_version`, `vendors` (the `lunar` vendor first, then the vendors without features in the same shape, with the fields of earlier versions, except that an entry with `tag` has `tag` and no `branch`; then
  each source repository vendor with `id`, `url`, `local`, `ref`, `branches`, `dirty`,
  `dirty_files` and `warnings`) and `removed` (the vendors dropped from the lock).
- `lunar vendor show` lists every vendor: its entry, its lock, the state of the local clone and a
  summary of the local `vendor.toml`, with its `requires` and its member vendors; for a source
  repository vendor its `ref` and each locked KMI branch with its commit, module groups and state.
  Root and member `requires` keep their strings and tables in JSON. Text shows optional entries
  as `lunar-beta (optional, oems/beta)`. A vendor without features shows `namespace` as `(without features)` and its plugins, another repository with features shows its `vendor.toml` like `lunar`'s, and the `lunar` entry shows an error when its clone is a vendor without features. An entry with `tag` has `tag`, `locked_tag` and `local_tag` (the commit its tag peels to in the local clone) in JSON, shows `tag <tag>` in place of `local main`, and its `state` compares the lock with the local tag, never with the local `main` (a clone without `main`, or whose `main` is ahead, is `in sync`); a clone without the tag has a `state` that says how to get it, as `vendor.commit_missing` does but without `lunar vendor lock`, since the lock row already names the release; when a cached index offers a newer available release for its URL, `note` says so with `lunar vendor update <id>`.
- `lunar vendor check` also reads every locked commit of each source repository vendor again from
  its local clone and reports what `lunar vendor lock` would refuse, and groups that differ from the
  `group` table, as `E-VENDOR`; a vendor without its local clone is an `N-UNCHECKED` note. It reads
  nothing over the network. `lunar check --all` does not run this part.
  It also checks the project vendor graph against `lunar.lock` and, as a separate item, audits the lock: it computes the `scope` of each plugin row from the locked commits only (not from a working tree or `--vendor-dir`) and reports every row that differs as `vendor.lock_mismatch`; a locked commit that it cannot read is an `N-UNCHECKED` note there. `lunar check --all` runs the audit as its `lock` section, which is `unavailable` when a locked commit cannot be read, and its `vendor` section keeps checking the working tree ([commands.md](commands.md#lunar-check---all)).
- `--vendor-dir [<id>=]<dir>` (on `build`, `vendor list`, `vendor check`, `vendor bless`, `vendor render`,
  `profile show`, `device gaps`, `explain`, `check --all`, `allow`, `dev start`, `plugin fetch` and command plugins) reads a working tree instead of the locked commit of the `lunar` vendor. The ID
  defaults to `lunar`; the text before the first `=` is taken as an ID only when it is a valid
  vendor ID, so write `./a=b` for a directory named `a=b`. `build`, `profile show`, `device gaps`,
  `explain`, `check --all`, `allow list` and `plugin fetch` take it once per repository with features, with the entry ID of another one
  ([Several repositories with features](#several-repositories-with-features)); an ID that
  `lunar.toml` does not list, or that has a `ref`, fails with `vendor.unknown`. The commands of one
  repository take it once, for the repository that `--vendor <id>` selects (or that its ID selects);
  another ID than `--vendor` fails with `vendor.directory_invalid`. A tree whose root `vendor.toml` has no `namespace`, or another `id` than the `lunar` entry's, is refused before any command reads it.
- `lunar schema vendor` prints the JSON Schema.
- `lunar build --plan`, `lunar explain` and `lunar check --all` show which vendor each feature
  belongs to; see [commands.md](commands.md).

Error codes are listed in [errors.md](errors.md).

## Compatibility

Before the first public release (`0.x`) the format may change; each change comes with a migration
path. After 1.0: adding an optional field keeps `schema` and requires files that use it to set
`lunar_version`; renaming or removing a field or changing its meaning raises `schema`, and lunar
reads the current and the previous schema.
