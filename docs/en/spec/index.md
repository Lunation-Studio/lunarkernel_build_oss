# Index repositories

Status: schema 1, pre-1.0 (`0.x` releases may change it; each change comes with a migration path).
Chinese copy: [index.md](../../zh-CN/spec/index.md).

An *index repository* is a git repository that lists vendors and their releases, so that a project
can find a vendor and the commit of each release. It is data only. What a project trusts and what
a plugin may do are read from the locked commits themselves ([trust.md](trust.md),
[vendor.md](vendor.md)), never from the index.

`lunar index check` and `lunar index bless` work on an index repository. Run them in its root
directory, the one with `index.toml`; they load no project. The commands are in
[cli.md](../cli.md#lunar-index), their JSON in [commands.md](commands.md#lunar-index-check-and-lunar-index-bless),
the error codes in [errors.md](errors.md).

## Layout

```
index.toml            what the index allows
vendors/<id>.toml     one entry per vendor, written by people
derived/<id>.toml     what each release declares, written by `lunar index bless`
```

Nothing else is read. `vendors/` and `derived/` hold only regular `<id>.toml` files: a link, a
directory, a file with another name or a name that is not UTF-8 is a problem. `index.toml` must be a
regular file. A file must be UTF-8 text. All three formats have `schema = 1`; a file with another
schema is refused with a message that says which schema this lunar reads, and an unknown key is an
error.

### `index.toml`

```toml
schema = 1
hosts = [
  "github.com",
]
reserved = [
  {
    prefix = "lunar",
    url = "https://github.com/lunar-example/",
  },
]
```

| Key | Required | Rule |
| --- | --- | --- |
| `schema` | yes | `1`. |
| `hosts` | no | The hosts that entry URLs may name, each `host` or `host:port` in lower case, listed once. Without the key every host is allowed. |
| `reserved` | no | Entries `{ prefix, url }`. An entry whose ID is `prefix` or starts with `<prefix>-` must have a URL that starts with `url`. `prefix` is a vendor ID listed once; `url` is an `https://` URL that ends with `/` and holds no user, query or fragment. |

The index has no name of its own; a project names the indexes it uses.

### `vendors/<id>.toml`

```toml
schema = 1
id = "lunar-plugins"
url = "https://github.com/lunar-example/plugins"
owners = [
  "alice",
]
releases = [
  {
    tag = "v0.1.0",
  },
  {
    tag = "v0.2.0",
    yanked = "publish fails on lunar 0.3",
  },
]
```

| Key | Required | Rule |
| --- | --- | --- |
| `schema` | yes | `1`. |
| `id` | yes | A vendor ID: lower-case letters, digits and `-`, starting with a letter or a digit. It must be the file name without `.toml`, and the `id` of the `vendor.toml` at the root of each release. |
| `url` | yes | The repository. Only `https://` URLs, in the form that [trust.md](trust.md) accepts (no user, query or fragment). Its host must be in `hosts` of `index.toml` when that is set, and it must follow `reserved`. After normalization (lower-case host, no trailing `/`, no trailing `.git`) it is unique in the index, compared without regard to case: one repository has one entry. The `id` may not be the ID of a member that another entry's standing release lists. |
| `owners` | yes | At least one name, each one line of at most 200 characters without control characters or bidirectional controls, listed once. They tell the reviewers of the index whom to ask; lunar does nothing else with them. |
| `releases` | yes | At least one release, oldest first. Each is `{ tag }` with an optional `yanked`. |

A `tag` is a git tag name that needs no quoting: names of letters, digits, `.`, `_`, `+` and `-`
joined by `/`, none starting with `.` or ending with `.lock`, no `..`, not ending with `.`, at most
200 characters. A tag is listed once. `yanked` is the reason the release should not be used: one
line of at most 200 characters without control characters or bidirectional controls. A yanked
release stays in the index.

A release is a tag of the URL whose commit is on the `main` branch of that URL.

### `derived/<id>.toml`

`lunar index bless` writes this file; do not edit it. It records, for each release of the entry,
the commit its tag pointed to and what that commit declares, as far as people choose vendors by it.
It never decides trust: `lunar vendor lock` reads the locked commit itself.

```toml
# Written by `lunar index bless`; do not edit.
schema = 1
id = "lunar-plugins"

releases = [
  {
    tag = "v0.1.0",
    commit = "0123456789abcdef0123456789abcdef01234567",
    kind = "plugins",
    name = "Lunar plugins",
    description = "Plugins for lunar",
    license = "Apache-2.0",
    lunar = "0.3",

    requires = [
      {
        id = "other-plugins",
        features = false,
      },
    ],

    plugins = [
      {
        name = "publish",
        version = "1",
        summary = "Publishes a snapshot",
        permission = "host",
        entry = "cargo",
        commands = [
          "publish",
        ],
      },
    ],
  },
]
```

There is one row per release, in the order of `releases` in the entry. A row has these keys, in this
order (a key that is empty is left out):

| Key | Meaning |
| --- | --- |
| `tag` | The release's tag. |
| `commit` | The commit that the tag pointed to: 40 lower-case hexadecimal digits. |
| `kind` | `features` (a repository with features) or `plugins` (a vendor without features). |
| `name`, `description`, `license` | `name`, `description` and `license.spdx` of the root `vendor.toml`. |
| `lunar` | `lunar_version` of the root `vendor.toml`. |
| `namespace` | The root namespace: lower-case letters, digits, `_` and `/`, empty only for the entry `lunar`. Only for `kind = "features"`, which needs it. |
| `branches` | `branches` of the root `vendor.toml`. Only for `kind = "features"`. |
| `requires` | `requires` of the root `vendor.toml`, as written: a vendor ID, an optional table, or a table with `features = false`. |
| `members` | Only for `kind = "features"`: each public member vendor as `{ id, namespace, requires }`, `id` a vendor ID and `namespace` lower-case letters, digits, `_` and `/`, not empty. A private member is not listed. |
| `rust` | Only for `kind = "features"`: `true` when a feature of the release holds a Rust source, a file whose name ends in `.rs` outside the feature's `patches/`. A feature here is a directory with a `manifest.toml` that is not inside another one, outside the top-level directories that the index of the repository skips and the data directories of its plugins ([below](#another-repository-with-features)). A symbolic link or a submodule named `*.rs` counts, as a project lists every path whatever its mode. Left out when it is false; a file that writes `rust = false` is edited by hand. |
| `plugins` | Each plugin the release lists: `name`, `vendor` (the member that lists it; absent for the root vendor's), `version`, `summary`, `permission` (the effective one; `none` for a plugin without an entry), `entry` (`bin`, `exec` or `cargo`), `hooks`, `table`, `keys` (as `<table>.<name>`), `commands`, `reads`, `data` and `requires`. At most 256 per release. |

lunar prints the text of a row, so each field must keep its own grammar, as lunar's parsers take it
from the release: `requires` IDs (of the root and of members) are vendor IDs and the namespace of
an optional one is `""` (lunar's root) or a member directory path, as in `vendor.toml`; a plugin's `name` and the plugins of its `requires` are plugin names,
`vendor` a vendor ID, `table` and both parts of each key lower-case letters, digits and `_`
starting with a letter, `commands` command names, `reads` `vendor`, `lunar` or `plugins`, `data`
data directory names and the features of its `requires` feature IDs; `lunar` is `X.Y` or `X.Y.Z`
and each of `branches` is `*` or a branch name, as in `vendor.toml`; `name` is one line without
control characters or `$`, as in `vendor.toml`, and without bidirectional controls. The free text
(`description`, `license`, a plugin's `version` and `summary`, and `enables`) may hold tabs and line
breaks (`\n`, or `\r\n`), as a multi-line TOML string gives them, but no other control character
and no bidirectional control (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069), so that what lunar prints cannot
hide or reorder text. `hooks`, `permission` and `entry` take only their listed values.

The file must be laid out exactly as `bless` writes it, with fields in the order above and the
header line first. A file that parses but differs from what `bless` would write for it is reported
as edited by hand.

Because fields keep their order, a formatter must not sort the keys of `derived/`. When the index
repository formats its TOML with `lunar-style` (`scripts/fmt.sh`, `lunar fmt`), put this in
`.lunar-style.toml` at its root:

```toml
keep_order_files = ["derived/*.toml"]
```

`keep_order_files` replaces the default list (`**/config.toml`); the list above is enough for an
index repository. To leave the files alone completely, use `exclude = ["derived/**"]` instead. If
the repository uses `tombi`, add `derived/**` to `[files] exclude` of its `tombi.toml`, which
`lunar-style` also reads.

## What is frozen

What a pull request merges stays. With `--base`, `lunar index check` compares the index with the
base commit and reports a change to any of these:

- An entry. It cannot be removed; yank its releases instead.
- The `url` of an entry. A repository that moved is a new entry.
- A release of an entry, and its place. Releases cannot be removed or moved; yank them instead.
- A derived row. A merged row stays exactly as `bless` wrote it, so the commit of a merged tag is
  fixed.
- The root namespace of an entry of kind `features`. Every row of an entry that has a namespace has
  the namespace of the entry's first row that has one; a first release with plugins only sets none.
  This is a structure rule ([below](#namespaces-and-member-ids)), checked on every run:
  since merged rows are frozen, a new release that changes the namespace is found with `--base` and
  without it.

These may change after the merge: `yanked` (added, changed or removed), `owners`, new releases
(appended after the merged ones, with their derived rows), and `index.toml`. A change to
`index.toml` applies from the next change on: a check with `--base` judges `hosts` and `reserved`
by the base's `index.toml`.

## `lunar index check`

```sh
lunar index check [--base <rev>] [<id>...]
```

Checks the index in the current directory. It never builds or runs anything from a vendor: it
reads git objects and TOML only.

1. Structure, every run, without the network. It reads the whole working tree:
   - the layout and limits above, and the format of each file;
   - that each entry's `id` is its file name, its host is allowed by `hosts`, it follows `reserved`,
     and its URL is unique;
   - that each entry has a derived file whose `id` is its file name and whose rows are for exactly
     the entry's tags, in the same order, and that each derived file has an entry;
   - the dependency rules ([below](#dependency-rules));
   - the namespaces and member IDs that the entries share ([below](#namespaces-and-member-ids)).
2. The base, with `--base <rev>`. `<rev>` is a commit of the repository (a branch or a tag that
   names a commit also works) that passed the check. It is read from git objects, without replace
   refs or alternates. The index of the base must load. Then:
   - the policy (`hosts`, `reserved`) is the base's `index.toml`, not the one under check;
   - everything in [What is frozen](#what-is-frozen) is compared with the base.
3. Remote reads. Each release that has to be read is read from its remote ([below](#reading-a-release)),
   and its derived row must equal what lunar reads there. Which releases:
   - with `--base`: the releases the base does not have, of every entry, or only of the entries
     named by `<id>` when there are any;
   - without `--base`: every release of the entries named by `<id>`, and nothing when none is named.

   No remote is asked for an entry whose file does not load, whose `id` is not its file name,
   whose host or `reserved` rule is broken, or whose URL is not unique: its own problem says why.
   An `<id>` that is not an entry is `index.not_found`. When there is no `index.toml` in the
   current directory, or the base's does not load, the command stops with `index.invalid`. A
   `--base` that names no commit stops with `cli.argument_invalid`; in CI, fetch the base commit
   first.

The result is a list of problems. The check exits with 0 when none has the level `error`, and with 4
otherwise. Every problem code is of class `error`:

| Code | When |
| --- | --- |
| `E-INDEX` | A file breaks its format, the layout or a limit, the policy of `index.toml` (host, `reserved`), URL uniqueness, an entry ID that is a member of another entry, `vendors/` and `derived/` disagree (a missing derived file, another set or order of tags, a derived file without an entry, an `id` that is not the file name), or the rows break a rule of [namespaces and member IDs](#namespaces-and-member-ids) (a root namespace that changes between the rows of an entry or that two entries have, a member ID of two entries). |
| `E-INDEX-DEP` | A hard dependency of an entry's standing release cannot be resolved ([below](#dependency-rules)). |
| `E-INDEX-FROZEN` | A change to what the base merged ([What is frozen](#what-is-frozen)). |
| `E-INDEX-RELEASE` | A release could not be read from its remote, breaks a rule of the index (also the layout of [another repository with features](#another-repository-with-features)), or its row is not what lunar reads. |

A row that differs from what lunar reads is reported as `release <tag>: the row is not what lunar
reads at commit <commit> (<keys>); remove the row and run `lunar index bless <id>``, where `<keys>`
lists the keys that differ.

### Reading a release

A release is read in an isolated way, as `lunar vendor lock` checks the provenance of a commit:

1. A new bare temporary repository without templates, and git with a cleaned environment: the
   system git configuration, replace refs, alternates and the `GIT_*` variables of the caller
   (other than those of the transport) do not apply.
2. `git ls-remote --get-url` must give the URL unchanged. A URL that git configuration rewrites
   (`insteadOf`) is refused.
3. The remote must advertise `refs/tags/<tag>`. The tag is fetched with depth 1, without following
   HTTP redirects (whatever the user's git configuration says for the URL), and must point to a
   commit; the fetched commit must be the one the remote
   advertised.
4. The commit must be on the `main` branch of the URL.
5. The root `vendor.toml` is read from the commit, and so are the `vendor.toml` of the members and
   the `plugin.toml` of the plugins, with lunar's own parsers. For a repository with features, the
   commit's tree is listed too: the path and mode of each file, symbolic link and submodule. No
   other file is read.

The session stops with a problem when its temporary repositories together grow beyond 512 MiB,
when it takes more than 5 minutes, or when the listing of the commit's tree (paths, modes and object
IDs) takes more than 64 MiB (git is stopped there). A file read from a release is at most 1 MiB and
must be a regular file (not a link, a directory or a submodule). The temporary repository is
removed afterwards. Messages are lunar's own sentences; what git prints is never shown, since it can
hold a credential.

A release is refused (`E-INDEX-RELEASE`, at `vendors/<id>.toml`, message starting `release <tag>:`)
when:

- the remote cannot be reached, or has no such tag;
- the tag does not point to a commit, changed while it was read, or its commit is not on `main`;
- the commit has no `vendor.toml` at its root, or it does not parse or breaks a rule of
  [vendor.md](vendor.md);
- the `id` of the root `vendor.toml` is not the entry's `id`;
- its `visibility` is not `public`: the index lists only public vendors;
- it is a vendor of a source repository (a namespace under `groups/`), which the index does not take
  yet;
- it has features and breaks one of the tree rules [below](#another-repository-with-features);
- a member's `vendor.toml` is missing or the vendor set is invalid, a plugin directory has no
  `plugin.toml`, a `plugin.toml` does not parse or breaks its rules, or two plugins have one name;
- a vendor without features lists a plugin with the `embed` hook, since it has no kernel features to
  embed into;
- the release has more than 256 plugins.

The row is then built from what was read. A private member and its plugins are not recorded.

### Another repository with features

The root `vendor.toml` decides how a repository with features is read. `id = "lunar"` with
`namespace = ""` is lunar's repository. Any other root with a `namespace` is another repository with
features ([vendor.md](vendor.md)): it owns one top-level name, and its features, subsystems, groups
and members lie below it. lunar lists the paths of the commit, reads no file of a feature, and
refuses the release when a project that composes the repository would refuse it:

- The root namespace is one top-level name of lower-case letters, digits and `_`, neither a name
  that the build gives a meaning nor `lunar`. The empty namespace belongs to `lunar`, and `lunar` has
  no other one.
- Every member lies below `<namespace>/`. Every `vendor.toml` below the root is listed in `members`.
  No member directory is a feature directory or lies inside one.
- Every directory that holds a `manifest.toml`, `subsystem.toml` or `group.toml` lies below
  `<namespace>/`. A definition at the repository root is outside it.
- Every path below the top-level `include/` lies in `include/<namespace>/`.

These rules hold for every repository with features, lunar's own too:

- Every path of the tree is plain: no backslash, and no name that is empty, `.` or `..`. git
  refuses empty, `.` and `..` names; lunar refuses a backslash itself, which git allows on Unix.
  lunar lays out no such path, and the index takes none.
- Every `manifest.toml`, `subsystem.toml` and `group.toml` read as a definition is a regular file,
  not a symbolic link or a submodule.
- At each feature directory, `config.toml`, `build.toml` and `README.md` directly inside it are,
  when present, regular files. Files with these names elsewhere are any other file.
- No data directory of a plugin holds a `manifest.toml`, at its top or below: a project refuses a
  data directory that holds a feature (`<dir>/ is a data directory of plugin <plugin> (vendor
  <owner>) and holds the feature <feature>`).

The two rules on regular files are the index's own rules for publication, not rules of project
composition. A project reads a locked commit from git objects, where a symbolic link is the text of
its target's name, but follows the link in a checked-out tree, so the same release could be read in
two ways. A submodule is refused by both: a project cannot read it as a file.

Each rule of this section gives one problem however many paths break it: the problem names the
first path and says how many more there are (`(and <n> more such paths)`). Every path counts: two
`manifest.toml` in one data directory are two paths.

Definitions are looked for as a project looks for them: not in a top-level directory that the index
of the repository skips (`.git`, `include`, `allow` and the `skip` of the root `vendor.toml`), and
not in a data directory of a plugin, whose other files are left out of the features as a project
leaves them out. A plugin's data directories are each of its valid data names in the directory of
its vendor and of each vendor of the repository that requires that vendor, as a project gives them.
Only the public plugins of the release are known: a data directory of a private member's plugin is
read as any other directory, so there the index can judge a release otherwise than a project does.
A plugin whose directory lies in a skipped top-level directory stays in the row but gives no data
directory: a project finds plugin manifests for its features only outside the skipped directories.
`include/` is read whatever `skip` says. The paths are judged in time linear in the size of the
listing.

Rows list the public members only, so the index checks the public members against other entries
([below](#namespaces-and-member-ids)); a project checks every vendor when it composes its
repositories. A root namespace that is also a top-level directory of lunar's repository is found by
the project too, when it composes: the index does not read lunar's tree for another entry.

## `lunar index bless`

```sh
lunar index bless [<id>...]
```

Writes `derived/<id>.toml` for each entry named (every entry without ids):

- It reads from its remote only the releases of `vendors/<id>.toml` that have no row yet, in the way
  [above](#reading-a-release), and adds a row for each, after the existing ones, in the order of
  `releases`.
- A row that exists is kept byte for byte and is not read again, whatever its tag now points to or
  whether the release is yanked.
- It writes a file only when its text changes, as a new file renamed over the old one, and creates
  `derived/` when it is missing. Nothing else is written.
- It writes nothing for an entry with a problem. If one release cannot be read or is refused, none
  of the entry's rows are written (`E-INDEX-RELEASE`). A new row that breaks a rule of
  [the derived file](#derivedidtoml) (text with an escape character, say), or new rows that make
  the file larger than the [size limit](#limits), refuse their releases in the same way, so that a
  derived file that `bless` writes passes the checks of `check` on that file (the total size of the
  index is checked by `check` only). An entry whose own file breaks a rule, whose
  host or `reserved` rule is broken, or whose derived file does not load (also a derived file that
  is a link, too large or not UTF-8) is left as it is, with its problems reported. A row whose
  release is no longer in `vendors/<id>.toml` is not dropped: the entry is left as it is
  (`E-INDEX`). `bless` adds rows and repairs nothing, and does not run the dependency or
  base checks: run `lunar index check` afterwards.
- With a broken `index.toml` it stops with `index.invalid`; with an `<id>` that is not an entry,
  with `index.not_found`.

It exits with 0 and with 4 as `check` does. Review the diff, then commit.

### Replacing a moved tag

A merged row pins the commit of its tag, and `bless` does not read it again. If a tag is moved on
the remote, `lunar index check <id>` (without `--base`) reads every release of the entry and
reports the row as not what lunar reads. A release is never edited or removed. To publish the fixed
code:

1. Yank the old release: add `yanked = "<reason>"` to it in `vendors/<id>.toml`.
2. Add a new release with a new tag, at the end of `releases`.
3. Run `lunar index bless <id>`. It adds the row of the new tag and leaves the old row as it is.

## Dependency rules

The check resolves the hard dependencies of each entry as the vendor graph of a project resolves
them. A dependency belongs to a *standing release* of its entry:

- The standing release of an entry is its latest release that is not yanked.
- An entry whose releases are all yanked stands by its latest release when it is looked up as a
  dependency, so that yanking cannot make the dependents of an entry fail. Such an entry's own
  dependencies are not checked.

For the `requires` of the standing release of each entry, and of each member it lists:

- A string entry (`"lunar"`) names a vendor with features: the root ID of an entry of kind
  `features`, or the ID of a member of such an entry's standing release. A vendor without features,
  or an ID that no entry provides, is `E-INDEX-DEP`.
- `{ id, features = false }` names a vendor without features: an entry of kind `plugins`. An ID
  that no entry provides, or one that has features, is `E-INDEX-DEP`.
- Optional entries (`optional = true`) are skipped.

The problem is reported at `derived/<id>.toml` with the message `release <tag>: vendor <vendor>
requires ...`. When an entry or its derived file does not load, what it provides is unknown, and a
vendor that no other entry provides is not reported until the file is fixed.

## Namespaces and member IDs

The entries of kind `features` share the namespaces and the vendor IDs of the index. On every run,
without the network, the check reports at `derived/<id>.toml` (`E-INDEX`):

- A row whose `namespace` is not that of the entry's first row that has one: the root namespace of
  an entry stays. A row of kind `plugins` has none and sets none.
- A root namespace that two entries hold. An entry holds the namespace of its first row that has
  one, whatever kind its later releases have and whether they are yanked. It is reported at the
  later entry in ID order, which names the first.
- A member of a standing release whose ID is the ID of a member of another entry's standing release.
  An entry ID that is a member of another entry is reported at `vendors/<id>.toml` (see `id`
  [above](#vendorsidtoml)).

For member IDs an entry whose releases are all yanked stands by its latest release too, so yanking
frees no member ID, as it frees no namespace. A member that moves to an entry of its own leaves its
old repository first, in a new release of that repository.

## Limits

| What | Limit |
| --- | --- |
| Entries (files in `vendors/`) | 2000 |
| Files in `derived/` | 2000 |
| One file | 1 MiB (1048576 bytes) |
| `index.toml`, `vendors/` and `derived/` together | 64 MiB |
| Tag, `yanked` reason or owner | 200 characters |
| Plugins of one release | 256 |
| The temporary repositories of one release | 512 MiB |
| The listing of the tree of one release | 64 MiB |
| Time to read one release | 5 minutes |

A file over the size limit is not read. Past 2000 files, no more files of that directory are read.
When the total is over the limit, the files from there on are not read, with one problem. Each limit is an `E-INDEX` problem (`E-INDEX-RELEASE` for the plugins, the
temporary repository and the names of the paths).

## JSON Schemas

`lunar schema index` prints the JSON Schema of `index.toml` and `lunar schema index-entry` that of
`vendors/<id>.toml`; they are committed as [index.schema.json](index.schema.json) and
[index-entry.schema.json](index-entry.schema.json). The schemas cover the keys and their forms; the
rules between files (unique URLs, `hosts`, `reserved`, the agreement of `vendors/` and `derived/`,
the frozen rules) are the check's. There is no schema for `derived/`, which only `bless` writes.

## Continuous integration

Run the check on every pull request, with the base commit of the pull request, and give the job a
read-only token and no secrets:

```sh
git fetch origin "$BASE_SHA"
git cat-file -e "$BASE_SHA^{commit}"
lunar index check --base "$BASE_SHA"
```

`--base` makes the base's `index.toml` the policy, compares what the pull request changes with what
was merged, and reads from remotes only the releases the pull request adds. A pull request that
changes files other than `vendors/` and `derived/` (the workflow, `index.toml`) needs a closer
review by the maintainers, since it can change what the check judges by.

## Reading indexes

A project reads indexes from a cache of lunar's user. `lunar vendor search`, `lunar vendor info`
and `lunar plugin search` read them, and `lunar index update` and `lunar index list` manage the
cache. These commands work in a project and outside one. The commands are in
[cli.md](../cli.md#lunar-index), their JSON in [commands.md](commands.md#commands-that-read-indexes).

### Which indexes

- The official index, named `lunar`, is `https://github.com/Lunation-Studio/lunarkernel_index_oss`.
  Every project reads it first, and outside a project it is the only index. It needs no entry in
  `trust.toml`.
- The optional `index` key of `lunar.toml` lists more indexes, each `{ name, url }`
  ([project.md](../reference/project.md#lunartoml)). A project reads them after the official one, in
  the order of the list. The `name` is lower-case letters, digits and `-`, unique in the list, and
  not `lunar`. The `url` is an `https://` URL that is not the official index and is not listed
  twice. Each URL needs an entry in `trust.toml` (kind `index`, see [trust.md](trust.md)); a build
  does not record indexes in `build.json`.

An index is read only as data: what a project trusts is read from the locked commits, never from the
index.

### The cache

The cache is shared by every project of lunar's user. Its directory is `lunar/index` below
`$XDG_CACHE_HOME`, or below `$HOME/.cache` when `XDG_CACHE_HOME` is not set or not an absolute path.
When neither is an absolute path there is no cache and the command stops with `index.unavailable`.

```
index/
  lock            held while a cache is written
  <key>/          a bare repository: the main branch of the index at refs/lunar/index
  <key>.toml      the record: schema, url, fetched
```

`<key>` is the first 32 hexadecimal digits of the SHA-256 of the normalized URL ([trust.md](trust.md)),
so one URL has one cache. The record has `schema` (1), `url` (the normalized URL) and `fetched`
(when the last fetch ended, UTC, like `2026-12-07T06:50:43Z`). A record that is missing, does not parse,
has another `schema` or names another URL only leaves `fetched` empty.

lunar uses the cache only when it is safe against other users and against the project:

- The directory `lunar`, the cache directory, each `<key>` directory and each record must belong to
  lunar's user, and the group and others must not be able to write them. A link where one of
  these is expected is refused, and lunar follows no link there.
- Every directory above them, in the path as written and where its links lead, must belong to root
  or to lunar's user, and others must not be able to write it unless it has the sticky bit (its
  group may). Otherwise another user could replace a part of the path.
- The cache is never inside the project: a cache directory that resolves into the project root is
  refused.

A cache that breaks one of these is `index.unavailable` (exit code 1). When it fetches, lunar makes
`lunar` and the cache directory without following a link, and each of them and each `<key>` with
mode `0700` whatever the umask. Nothing is made before the first fetch, and files are read from the
objects of the fetched commit; nothing is checked out.

### A fetch

A fetch brings the `main` branch of an index into a new bare repository and, once it succeeds,
puts that repository in place of `<key>/`, with the commit at `refs/lunar/index`. So the cache holds
one commit, and a failed fetch leaves the cache as it was. The fetch holds the lock file of the cache
directory, so two lunar commands do not write the cache together; a command that finds the lock
held prints a note and waits. Reading the cache takes no lock. A fetch is isolated as the reading
of a release for `lunar index check` is:

- git runs with a cleaned environment, and the bare repository is made without templates.
- `git ls-remote --get-url` must print the URL itself. A URL that git configuration rewrites
  (`insteadOf`) is refused, so a rewrite cannot send lunar to another repository.
- HTTP redirects are not followed.
- Only `main` is fetched, with depth 1 and without tags or submodules. A remote without `main` is
  not fetched, and the commit fetched must be the one the remote advertised for `main`.
- A fetch stops past 512 MiB or after 5 minutes.

A fetch that fails gives one sentence of lunar's own, not what git printed, because that can hold a
credential.

### Which commands fetch

`lunar index update` fetches every index of the project. `lunar vendor search`, `lunar vendor info`
and `lunar plugin search` fetch them first, each time, unless `--offline` is given; with `--offline`
they, and `lunar index list` always, only read the cache. An index that was never fetched is then
`unavailable`.

When a fetch fails, the command reads the cache of that index if there is one and warns on standard
error: the index is `cached` and its `reason` says why it was not fetched. Without a cache the index is
`unavailable`. When the cache that is left does not load either, the index is `invalid` and its
`reason` gives both causes. Only the indexes that were read count: a command that reads no index at all stops with
`index.unavailable` (exit code 1).

### Bad files

A bad file costs only its entry. The index loads as `lunar index check` loads it, and an entry that
breaks a rule (a file that does not parse, `vendors/` and `derived/` that disagree, a URL that is not
accepted) is skipped; each is a problem of the index in `problems` and a warning on standard error. An
index whose `index.toml` is missing or does not load is `invalid`: none of its entries is used. Every
other index is read.

### Several indexes

Indexes are merged by the URL of an entry, normalized and compared without regard to case, not by its
ID:

- The first index that lists a URL gives the vendor, its `id`, owners and releases. Later indexes
  that list the URL only confirm its releases and are listed as `also`.
- A tag that two indexes pin to two different commits is a conflict: neither commit is used. A
  release in conflict is marked, and choosing it is `index.conflict` (exit code 4).
- Any index can yank a release, and a release that one index yanks is yanked for all. A release
  yanked by several indexes shows the first one's reason.
- An ID that is listed by two indexes for two different repositories is ambiguous: a command given
  the ID alone stops with `index.ambiguous` (exit code 4) and lists the candidates. Name the index
  too, `<index>/<id>`, such as `lunar/lunar-plugins`. An unknown index is `index.not_found`, and
  an index that was not read is `index.unavailable`.

### The latest available release

The latest available release of a vendor is the newest release that is not yanked, not in
conflict, and does not need a newer lunar than the running one (the `lunar` it declares, as
`derived/` records it). A release is chosen without a name only when it is available. `lunar vendor
search` shows it as `tag` and `lunar vendor info` as `latest`; when a vendor has none, they describe
its newest release instead and the field is empty. A newer release that only a newer lunar reads is marked
`needs lunar <version>`.

Search takes words, and a vendor matches when every word (any case) is part of one of its IDs
(in any index), its name or description, or the name or a command of one of its plugins, as its
release that is shown declares them.
