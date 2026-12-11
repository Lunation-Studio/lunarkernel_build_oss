# Source trust (`trust.toml`)

Status: started; pre-1.0. Chinese copy: [trust.md](../../zh-CN/spec/trust.md).

A project lists the repositories it trusts in `trust.toml` at its root. Every repository URL that
`lunar.toml`, `lunar.lock` or the project's own files name must be in it, except lunar's defaults
in their own role. Commands that load the project check this before they do anything else, and a
command that writes `lunar.lock` asks before it adds a source or changes one.

The plugins that `lunar vendor add --global` installs for the user belong to no project and are not in
`trust.toml`: the user confirms them on the terminal, and `global.toml` records what was confirmed
([Global plugins](../reference/plugins.md#global-plugins)).

Trust decides which repositories the project names. What is built from them is pinned by the
commits in `lunar.lock`, so a commit change of a trusted repository is a lock diff to review. A
vendor's local clone (`vendor.local`, of every vendor, also those locked per KMI branch) only
supplies the objects of the locked commits: nothing ties the clone to the vendor URL.

## Format

```toml
# The repositories this project trusts.
schema = 1

trusted = [
  {
    features = true,
    plugins = "host",
    url = "github.com/Lunation-Studio/lunarkernel_vendor_oss",
  },

  {
    url = "git.codelinaro.org/clo/la/kernel/qcom",
  },
]
```

- `schema`: required, `1`.
- `trusted`: one entry per repository. `url` is required and written in the normalized form
  `host[:port]/path` (see below); a full URL such as `https://github.com/Org/Repo.git` is an error
  that names the form to write. `plugins` is the most a plugin that this repository brings may do:
  `none` (the default, which lunar does not write), `sandbox`, `network` or `host`, in that order.
  It caps the permission of each plugin that `lunar.lock` locks from the repository (see
  [Plugin levels](#plugin-levels)). `features = true` lets the repository put code into the kernel
  build, which a repository with features needs (see
  [Repositories with features](#repositories-with-features)); the default `false` is not written,
  so a file without `features` is written back as it was.
- Unknown keys are errors. So are another `schema`, a `url` that is not in the normalized form, an
  unknown level, a `features` that is not `true` or `false`, and two entries with the same URL. Each is `trust.invalid`, with the file and line
  in `at`.
- A project without `trust.toml` trusts nothing.

lunar writes the file the way it writes `lunar.lock`: the entries sorted by URL, laid out by
`lunar-style`, with a short comment at the top. Comments of your own are not kept when lunar writes
the file. lunar writes it through `trust.toml.new`, which it removes first and creates anew, so a
link planted there is not followed.

## Accepted URLs

Every repository URL that needs trust must be one of:

- `https://host[:port]/path`
- `ssh://[user@]host[:port]/path`
- `user@host:path` (scp-like; the path is relative)

A URL with `?`, `#`, `\`, whitespace, control or non-ASCII characters, a user on an `https://` URL, an empty,
`.` or `..` path segment, `http://`, `git://`, `file://` or a local path is rejected where it is
written: `lunar.toml`, `sources/<id>.toml` and `toolchains.toml` fail to load, and `lunar.lock` is
`lock.invalid`. `[ak3] repo`, `[qemu] busybox_url`, `external` URLs of `lunar.toml` and toolchain
component repositories must be `https://`. Git and curl end the host at `?` or `#`, so such a URL
could name one host and connect to another.

URLs are compared normalized, so `git@github.com:Org/Repo.git`, `ssh://git@github.com/Org/Repo` and
`https://GitHub.com/Org/Repo/` are one repository: the scheme and the user are dropped, the host is
lower-cased, and a trailing `/` and one trailing `.git` are removed. The path keeps its case. The
result is `host[:port]/path`, such as `github.com/Org/Repo` or `example.org:2222/a/b`, which is what
`trust.toml` stores. lunar reads the stored form as it is, so a port is never read as an scp path.

## What needs trust

| Source | Where its URL is written | `kind` |
| --- | --- | --- |
| Vendor (a repository with features, or a vendor without features) | `vendor` of `lunar.toml` and of `lunar.lock` | `vendor` |
| External input | `external` of `lunar.toml` and of `lunar.lock` | `external` |
| Device data repository | `devices` of `lunar.toml` and of `lunar.lock` ([devices.md](devices.md)) | `devices` |
| Source of the project | every URL of `sources/<id>.toml`: `repo.url`, each `repo.projects.url`, `toolchain.manifest.url` | `source` |
| Toolchain component | `component.<name>.repo` of the project's own `toolchains.toml`, and `repo` of each `toolchain` entry of `lunar.lock` | `toolchain` |
| AnyKernel3 | `[ak3] repo` of `lunar.toml` and `repo` of `[ak3]` in `lunar.lock` | `ak3` |
| BusyBox for QEMU | `[qemu] busybox_url` of `lunar.toml` | `busybox` |
| Plugin of a vendor | each `plugin` entry of `lunar.lock`, with the URL of the vendor that `from` names (`vendor:<id>`, also for a vendor without features) | `plugin` |
| Build repository of lunar | `[tool] url` of `lunar.toml` and `url` of `[lunar]` in `lunar.lock`, when it is not lunar's own | `tool` (`id` `lunar`) |
| Index repository | `index` of `lunar.toml` ([index.md](index.md#reading-indexes)) | `index` (`id` the index's `name`) |

lunar's defaults need no trust in their own role: the URLs of the source templates
(`templates/project/sources/` of the build repository) for a project source, the toolchain
components of the template `templates/project/toolchains.toml` for a toolchain, the default
AnyKernel3 repository for `[ak3]`, the default BusyBox URL for `[qemu]`, and the official index
for an index (`lunar.toml` cannot list it). They come with the
lunar that `lunar.lock [lunar]` pins. A project's `sources/<id>.toml` and `toolchains.toml` are its
own files (`lunar init` writes them from the templates); a URL in them that is not one of these
needs trust. A vendor,
an external or a device data repository always needs trust, even at a default's URL, and a default URL in another role (an
AnyKernel3 URL as a toolchain repository, say) needs it too.

`lunar trust list` shows every source that needs trust, where it is written, whether
`trust.toml` has it, its `plugins` level (followed by `, features` when the entry has
`features = true`), and for a plugin its `permission`. Its JSON gives each entry of `trust.toml`
with `features`.

The build repository of lunar is the repository that `lunar tool install` builds the pinned lunar from: `[lunar] url` of the lock (lunar's own when the pin has none), or, without a pin, `[tool] url` (a fork). lunar's own build repository needs no entry. Any other needs `plugins = "host"`: `host` also covers building and running a build repository of lunar on the host, which is what `lunar tool install` and the hand-over do. Without it `lunar tool install` stops with `trust.unconfirmed` and the next step `lunar trust add '<normalized url>' --plugins host`. The hand-over checks the entry again each time, before it starts anything: a fork whose entry is removed or lowered below `host` is no longer started, and the pin check stops the command with `lock.tool_mismatch`. It also starts only a lunar whose record names the repository the lock pins now.

## Plugin levels

A vendor that lists plugins in its `vendor.toml` gets them locked in `lunar.lock`, each with its
permission ([vendor.md](vendor.md)); a vendor without features, which brings only plugins, is one of them ([plugins](../reference/plugins.md)).
The vendor must be in `trust.toml` (`kind` `vendor`), and the `plugins` level of its URL's entry is the most such a plugin may do: a `sandbox` plugin needs `sandbox` or more, a `network` plugin
`network` or `host`, a `host` plugin `host`. The default `none` allows no plugin from that
repository. The project's plugins (`[plugins] paths`) need no level: they come with the project
itself. `lunar plugin run --no-sandbox`, which runs a `sandbox` or
`network` plugin on the host where bubblewrap cannot start, runs a plugin of a vendor
only when its repository's level is `host`, whatever the plugin's permission, and only when its locked commit is on the `main` branch of the vendor's URL (checked again then, see [Plugin source](#plugin-source);
[plugins](../reference/plugins.md)).

Where a level is granted (`lunar trust add --plugins`, `lunar trust init` and the confirmation of
a lock change), and in `lunar trust list`, `host` is shown as `host (not isolated)`. Granting
`network` or `host` also prints what it gives: `note: a network plugin shares the host's network:
it reaches services on the host's loopback and its abstract Unix sockets, such as an X11 display
that admits local clients` (keystrokes sent to such a display act as the user), and `note: a host
plugin runs on the host, not isolated`.

## Repositories with features

A repository with features puts code into the kernel build. Here it is a vendor locked at one
commit (an entry of `lunar.toml` without `ref`) that is the `lunar` vendor (with or without a
`vendor.toml`), or whose root `vendor.toml` sets `namespace` at the commit that is read; a commit
whose kind cannot be read (its `vendor.toml` is there but does not parse, or the clone or the
commit is missing) counts as one. Its C sources and patches go into
the kernel tree, and a patch can change the kernel's Makefiles, which run on the build machine. So
its URL's entry needs `features = true` as well as being in `trust.toml`. A vendor without features
(no `namespace`), which brings only plugins, needs no flag. The kind is decided per repository, so
the rules below hold for every repository with features, not only `lunar`.

A vendor of a source repository (an entry with `ref`, locked per KMI branch) needs no flag either,
though its module groups are built into the kernel: its kind is written by hand in `lunar.toml`
(the `ref`), so it cannot change with a commit that `lunar vendor lock` takes, and adding one is a
change to `lunar.toml` that is reviewed with the URL it trusts. The flag guards what a commit can
change: a repository that brought only plugins and becomes one with features, or a repository with
features at another URL.

- Reading a vendor. A command that reads a repository with features stops with
  `trust.unconfirmed` when the URL of its `lunar.toml` entry has no `features = true`: staging the
  vendor for a build, `lunar vendor list` and `lunar vendor check` (from the local clone or from
  `--vendor-dir`, which is read as the vendor `lunar`), reading a locked commit for its
  plugins or the vendor graph (also the declarations and `requires` that `lunar vendor add`,
  `vendor update` and `vendor remove` read there, `lunar`'s included, before anything is fetched
  or confirmed; these check the URL that `lunar.lock` locked the commit from, with `at`
  `lunar.lock: vendor <id>` when `lunar.toml` has another URL now; they report a missing clone or
  locked commit first, with its own error and no flag asked; they take a listed vendor whose kind
  cannot be read at a commit that is there as a repository with features; `vendor update` reads
  nothing of the old commit of a vendor that it moves but a repository with features at the URL
  that `lunar.toml` still has (`lunar`'s only when `lunar.lock` has a plugin row with a `scope`);
  `vendor add` and `vendor update` read nothing of a row that `lunar.lock` still has for a vendor
  they add; and for the vendor that `vendor remove` takes out, a refusal is
  only a `note:`), and reading `lunar`'s clone to check the scan and inspect records of a build
  (`lunar package`, `lunar device verify`). `at` is `lunar.toml: vendor <id>`, the message says
  `<url> puts code into the kernel build, but trust.toml has no features = true for it`, and `next`
  is `lunar trust add '<url>' --features`. Loading the project does not check it, because the
  kind of a repository is in its files. `lunar vendor show` still shows the lock and the clone of
  such a repository, but does not read its `vendor.toml` files: its state says that `trust.toml`
  has no `features = true` for the URL and names that command.
- Writing `lunar.lock`. A row of a repository with features whose URL has no `features = true`
  needs a confirmation ([When lunar writes `lunar.lock`](#when-lunar-writes-lunarlock)), and its
  commit is checked on the `main` branch of its URL when the row changes or the URL lacks the flag
  ([Plugin source](#plugin-source)).
- `lunar trust add <url> --features` writes the flag. First it checks each commit that
  `lunar.lock` locks for a repository with features at that URL (vendors locked at one commit; a
  commit whose `vendor.toml` cannot be read counts as one) on the `main` branch of the URL, the way
  [Plugin source](#plugin-source) describes, because a lock written before the URL had the flag
  was never checked. A commit that is not there, or that cannot be checked, stops the command with
  `trust.unconfirmed` and nothing is written. Each checked commit gets a `note:` ("commit <c> of
  vendor <id> is on <url> main"). A lock without such a row has nothing to check. Right before it
  writes `trust.toml`, it reads `lunar.lock` again: when the rows at that URL are no longer the ones
  it checked (another command wrote the lock meanwhile), it stops with `trust.unconfirmed` and
  writes nothing.
- `lunar trust init` writes `features = true` for the repositories with features at the commits
  that `lunar.lock` locks, once each of those commits is checked on the `main` branch of its URL
  ([`lunar trust init`](#lunar-trust-init)).

Where the flag is granted, lunar prints `note: <url> puts code into the kernel build`.

## When lunar checks

Every command that loads the project checks, after the tool pin of `lunar.lock [lunar]`, that each
source of the table above is in `trust.toml`. A `lunar.lock` that exists but does not parse (an
unsupported version, say) stops the command with `lock.invalid` first, so no check is skipped. A
source that is not trusted stops the command with `trust.unconfirmed`: `at` names where the first
one is written (`lunar.toml: vendor lunar`, `lunar.lock: external qcom-msm-6.1`,
`sources/<id>.toml: repo.url`), the message lists all of them, and `next` has the
`lunar trust add '<url>'` command of each, with the URL quoted for the shell. A locked plugin whose
permission is over the `plugins` level of its repository's entry stops the command the same way
(`at` is `lunar.lock: plugin <name>`, the message says `permission network (from vendor:lunar) is
over plugins = "sandbox" of <url> in trust.toml`), and the command in `next` ends with
`--plugins <level>`, the highest permission of that repository's locked plugins. A locked plugin that
the project's plugin of the same name overrides never runs, so its row stops nothing,
and the next `lunar vendor lock` removes it (when the vendor's plugins cannot be read, the row stands).
There is no flag that skips the check. The check runs the same way in CI. Since `lunar.toml` is checked too, a command
such as `lunar external lock` stops before it contacts a URL that nobody trusted.

`lunar lock --tool` checks trust but not the tool pin, which it writes. `lunar trust list` and
`lunar trust init` check the tool pin but not trust; `lunar trust add` checks neither (with
`--features` it reads `lunar.toml`, `lunar.lock` and the local clones to check the locked commits,
still without either check). They are how you fix the file.

## When lunar writes `lunar.lock`

Before it writes `lunar.lock`, lunar compares the new lock with the one on disk (a lock that is
missing or does not parse counts as empty). It compares the entries whose URL is not one of lunar's
defaults in their role: `vendor` by ID (a vendor locked per KMI branch by ID and branch, shown as
`qcom@android14-6.1`, so a new branch is an added entry), `external` by ID, `devices` by normalized URL, the `source` pins of the project's own
sources (those with a `sources/<id>.toml`) by ID and `ref`, `toolchain` by component, `ref`,
`subdir` and repository, `[ak3]`, `plugin` by name, and `[lunar]` when it names a build repository other than lunar's own. Each change is one of: added, commit
changed, ref changed (an `external`, `devices`, `[ak3]` or per-branch `vendor` entry locked for another `ref`, even at the
same commit), URL changed (the URL as written differs; for a plugin, another vendor, or another URL of it),
path changed (a plugin read from another directory), permission changed (a plugin locked with
another permission), removed. A `[lunar]` row (kind `tool`) appears when the lock moves `[lunar]` to such a repository: added, URL changed, commit changed, or unchanged while the repository's entry is below `plugins = "host"`. It needs confirmation and trust like a plugin, at the level `host`. A plugin row also needs a confirmation when its permission is over the
`plugins` level of its repository's entry, or the repository has no entry. Every plugin of the new
lock is checked this way: a plugin entry that does not change but is over its repository's level
(the level was lowered since) is a row too, marked `!` with its commit as `= <commit>`, so a write
never carries it forward unconfirmed. A locked `ref` with a control character is
`lock.invalid`, and the changes show IDs, refs and `from` with characters other than printable
ASCII escaped, as URLs are.

A plugin row also needs a confirmation, whatever else changes in that row (a new commit, a new permission, or nothing), in two more cases:

- Its commit is not on the `main` branch of its vendor's URL, or that could not be checked ([Plugin source](#plugin-source)).
- Its scope widens: the row's `scope` (the vendors of other repositories that the plugin acts on, [Scope of a plugin](#scope-of-a-plugin)) names a vendor that the previous row for the same plugin, from the same entry (`from`) and vendor URL, did not approve. A previous row from another source counts as having no scope, so an approval is bound to which source acts on which vendor and is not inherited when the source changes. Of the previous scope a vendor stays approved only when it belongs to a repository of the same URL at the commits of the previous lock and at those of the new one: `lunar vendor lock` reads, at each lock's commits in the local clones, every vendor that each repository with features declares (its root `vendor.toml` and its members) and each vendor without features. A vendor moved to another repository (even when both stay listed), a repository whose URL changed, and a previous commit that cannot be read (or an entry whose kind cannot be read there) approve nothing. A lock written without reading the commits (`lunar lock --tool`, say) keeps the previous scope only when every vendor row locked at one commit (ID, URL and commit) is the same in both locks; otherwise the whole scope widens. A scope that shrinks is only a `note:` ("no longer acts on <ids>"); one that widens is listed as "now acts on <ids>".

A `vendor` row of a repository with features (its kind read at the commit the new lock records)
needs a confirmation whenever its URL's entry has no `features = true`, whatever else changes in
the row: a new vendor, a vendor without features that becomes one, another URL, or an entry that
lacks the flag. A row that does not change is a row too, marked `!`. `lunar vendor lock`,
`vendor add`, `vendor update` and `vendor remove` find these rows, so a write by these commands
never carries a repository with features forward without the flag. The other commands that write
the lock (`lunar external lock`, `lunar toolchain fetch`, `lunar lock --tool`, a build that writes
a source pin) do not change vendor rows: they carry them over as they are. When one of the four
commands leaves the lock as it is but such a row lacks the flag, the row still goes through this
check: its commit is checked on the `main` branch of its URL first, a terminal is asked, and `y`
writes `trust.toml` only; without a terminal the command stops with `trust.unconfirmed`.

`features = true` is given only for a row whose commit this run checked on the `main` branch of
the URL the row locks it from; any other row is refused without asking (`trust.unconfirmed`: "was
not checked on the main branch of its URL in this run"; run the command again). The new sources and
plugin levels are written to `trust.toml` before `lunar.lock`, but not over a `trust.toml` that
changed while the terminal asked: the command then writes nothing and stops with
`trust.unconfirmed` ("trust.toml changed while lunar asked"; run the command again), so an entry
removed meanwhile does not come back. `features = true` is written only after `lunar.lock` is in
place, to `trust.toml` as it is then (an entry removed meanwhile is not brought back; a `note:`
names the command that adds it), and only while `lunar.lock`, read again right before, locks the
rows that were checked at the URL; otherwise the flag is not written ("lunar.lock changed while
lunar checked the commits it locks from <url> or asked about them"; run the command again). So a
lock that fails to be written never leaves the flag over the commits of the old lock. When the flag cannot be written after the lock, the command
writes the rest and stops with `vendor.incomplete`: `lunar.lock` written, `trust.toml
(features = true)` not, and `next` is `lunar trust add '<url>' --features`, which checks the locked
commits again; until then the commands that read the vendor stop.

- No change: lunar writes the lock. A build that pins a new tag of a source at a template URL
  writes it without asking.
- In a terminal (stdin and stderr are terminals and `--json` is not given): lunar prints the changes
  to stderr, one row each with the kind, the source with its normalized URL, the URL as written
  (characters other than printable ASCII escaped), the old and new commit (7 characters), `from`,
  the permission of a plugin (`network (upgrade from sandbox)`, `host (not isolated)`; a plugin's
  source also names its directory), and the notes `new source` for a URL that is not in
  `trust.toml`, `needs plugins = "<level>" in trust.toml` for a plugin over its repository's
  level and `puts code into the kernel build: needs features = true in trust.toml` for a
  repository with features whose entry lacks it, followed by the line
  `<url> puts code into the kernel build` for each such URL, and asks once, `[y/N]` (for example
  `Write lunar.lock and add features = true to trust.toml? [y/N]`). `y` writes the lock and adds
  the new sources to `trust.toml` with `plugins = "none"`, or with the level their locked plugins
  need, raises the level of an existing entry to what its plugins need, and adds `features = true`
  to the entry of each such repository with features. Any other answer writes nothing and
  stops the command with `trust.declined`.
- Without a terminal (CI, a cloud session, `--json`): when an added or changed entry has a URL that
  is not in `trust.toml`, a plugin's permission is over its repository's level, or a repository
  with features has no `features = true`, lunar writes nothing and stops with
  `trust.unconfirmed`, with the `lunar trust add '<url>'` command of each source (with
  `--plugins <level>` where plugins need it and `--features` for a repository with features). When every changed URL is trusted (for example
  only the commit of a trusted vendor moved), lunar prints one `note:` line per change to stderr and
  writes the lock. Review the lock diff in the pull request.

A command that locks several entries (`lunar toolchain fetch` with several components) writes the
lock once, at the end, so the changes are confirmed or refused together.

There is no `--yes`. Without a terminal, the explicit `lunar trust` commands are the confirmation:
run `lunar trust add <url>` and commit the change to `trust.toml` with the change to `lunar.lock`.

## `lunar trust init`

`lunar trust init` writes a new `trust.toml` with every source that `lunar trust list` shows, and
refuses when the file exists (`trust.exists`). In a terminal it lists the sources and asks once,
`[y/N]`; any answer but `y` writes nothing (`trust.declined`). A repository whose plugins
`lunar.lock` locks gets `plugins` at the highest permission among them; the list shows that level
in its `PLUGINS` column (`host (not isolated)` for host, with the notes of
[Plugin levels](#plugin-levels)). A repository with features at the commit that `lunar.lock`
locks (`lunar`, or a vendor whose `vendor.toml` there sets `namespace`) gets `features = true`,
with `note: <url> puts code into the kernel build`, once each such commit of its URL is checked on
the `main` branch of the URL, as [Plugin source](#plugin-source) describes (a project without
`trust.toml` has a lock that no trust check saw). That check needs the network. A commit that is not
on that `main`, one that cannot be checked (offline, say), or a vendor whose kind cannot be read at
its locked commit leaves the flag out of its URL's entry, with `note: <url> gets no features = true:
<why>; check the repository, then run `lunar trust add '<url>' --features``; `init` still writes
the file. When `lunar.lock`, read again right before the file is written, no longer locks the
checked rows at a URL that gets the flag, `init` writes nothing and stops with `trust.unconfirmed`
(run it again). Without a lock no entry gets the flag. Without a terminal, or with
`--json`, running it is the confirmation: it writes the file and prints the list.

## `from` in `lunar.lock`

`lunar.lock` gives each `vendor`, `external` and `devices` entry `from`, who declared it,
and requires it. The values are `project` (`lunar.toml`), `vendor:<id>` (a vendor) and
`addon:<url>` (an addon, with its normalized URL). Lunar writes `project` for these entries so far.
Each `plugin` entry has `from` `vendor:<id>`. Lunar reads and writes version 4 only: another `version` is `lock.invalid`,
before anything else is decoded, and for version 3 the hint lists the steps by hand (see [errors.md](errors.md)). A missing required `from`, or any other value, is `lock.invalid`. Entries of lunar's
defaults (`source`, `toolchain`, `[ak3]`) have no `from`.

## In `build.json`

`build.json` records `trust`: the sources the build may use that need trust, as
`{ kind, url, from }`, and for a locked plugin of a used vendor `{ kind = "plugin", url, from, name,
permission }`. These are the vendors, the externals and the device data repositories that
`lunar.toml` lists (an entry still in `lunar.lock` but no longer in `lunar.toml`, or a vendor or
external lock entry whose ID `lunar.toml` now gives another repository, is not used), the
build's own source when the project provides it, the toolchain repositories it used, `[ak3] repo`
and `[qemu] busybox_url`, each unless it is one of lunar's defaults in its role. Each kind and
normalized URL (and plugin name) is listed once, with the URL as `lunar.toml` writes it (or the lock, for a source
only the lock names). The list is empty when the build uses lunar's defaults only. The plugins are
those of each repository with features the build staged (lunar's and every other one), each under
its own repository: `from` is `vendor:<entry ID>` and the URL is that entry's. For a repository
read at its locked commit they are the ones `lunar.lock` locks for it (the lock the command read
once); for a repository given with `--vendor-dir`, the ones its working tree's `vendor.toml` files
declare, with the permission of their `plugin.toml` (a declaration that cannot be read, or whose `vendor.toml` or
`plugin.toml` is reached through a link or is not a regular file, is left out with a warning).
A plugin that the project's plugins override is not listed. The plugins are read
once, when the vendor is staged and before the build runs, so edits of the working tree during a
long build do not change them. A build that stages no vendor, such as a baseline, lists no plugin.
Index repositories are not listed: a build does not read them.

The plugins of a vendor without features are listed only when they took part in the build: a hook of theirs ran, or a layer of the profile wrote one of their keys (the SoC, OEM and board layers and every profile of the chain), also in a build that selects no feature and stages no vendor. Then the vendor row of that vendor is listed too. With `--vendor-dir` they are the plugins that `lunar.lock` locks.

## Plugin source

Trusting a URL says nothing about a commit that only a local clone has. When `lunar vendor lock` writes a plugin row of permission `network` or `host`, and the previous lock has no row of the same name, vendor URL and commit with at least that permission, it checks that the locked commit is on the `main` branch of the URL in `lunar.toml`: the remote `refs/heads/main` equals it, or it is an ancestor of the remote `main` (tested in a new bare repository, with a clean git environment, so that nothing of the clone can forge the history; a URL that git rewrites with `insteadOf` cannot be checked). A commit that is on `main` only gets a `note:` ("on <url> main"). A commit that is not on it, or cannot be checked (offline, say), needs a confirmation at a terminal and is refused without one, with `trust.unconfirmed` ("commit X is not on the main branch of <url> (or could not be checked); its network or host plugins would run code that the trusted URL does not have"); it cannot be confirmed with `lunar trust add`, only at a terminal or by getting the commit onto that `main`. `lunar plugin run --no-sandbox` checks the commit again before it puts a plugin of a vendor on the host and refuses without asking.

Every check refuses HTTP redirects, whatever the user's git configuration says for the URL. So a
URL that redirects, such as the old URL of a renamed repository, cannot be checked, though
`git clone` follows it: the reason says that the repository "could not be reached, or it redirects
to another URL". Write the URL it redirects to in `lunar.toml`, and trust that URL.

The commit of a `vendor` row of a repository with features is checked the same way by
`lunar vendor lock`, `vendor add`, `vendor update` and `vendor remove` (also when they lock only
some vendors), when its row differs from the previous row of that vendor (a new row, another
commit, or another URL at the same commit), or when `trust.toml` has no `features = true` for its
URL, which a confirmation would add (whether the lock changes or not). So these commands need the
network when the commit of `lunar` changes, or while its URL lacks the flag.
A commit that is on `main` gets the `note:`. One that is not, or that cannot be checked, is
refused even in a terminal, with `trust.unconfirmed` ("commit X of vendor <id> is not on the main
branch of <url> (or could not be checked); a repository with features puts code into the kernel
build only at a commit that its trusted URL has") and the hint to push the commit to that `main`
first. When the URL already has `features = true`, the hint also offers to build from the working
tree with `--vendor-dir`; without the flag a working tree is refused too, and the hint offers a lock
at a commit on that `main` with `lunar vendor lock` in a terminal, which asks for the flag. A row
that does not change, and whose URL has the flag, is not checked again and reaches no network.

## Scope of a plugin

A vendor plugin acts on the vendors that require its vendor, and selects features of the vendors its vendor requires; either can be in another repository ([plugins](../reference/plugins.md#scope)). `lunar.lock` records that in the `scope` array of its `plugin` row: the IDs of the vendors with features, outside the plugin's own repository, that the plugin acts on (its hooks run for them, or its keys select their features). A vendor without features has no repository with features of its own, so every vendor with features that its plugin acts on counts; a plugin of lunar's repository or of another repository with features counts the vendors of every other one. Without `scope`, the plugin acts on no other repository; in a project with lunar's repository alone and no vendor without features no row has one. The lock is the approval record: whoever changes `scope` in `lunar.lock` is reviewed like a change to `trust.toml`. `lunar vendor lock` computes `scope` from the locked commits and asks for the confirmation above when it widens; `lunar vendor check` and the `lock` section of `lunar check --all` compute it again from `lunar.lock` and the locked commits (read from the local clones, never from a working tree) and report every row whose `scope` differs, wider or narrower, as `vendor.lock_mismatch`; a locked commit that cannot be read is an `N-UNCHECKED` note in `lunar vendor check` and makes the `lock` section `unavailable` ([commands.md](commands.md#lunar-check---all)). With lunar's repository alone, a row of anything but a vendor without features is not checked against a declaration: it only has to have an empty `scope`. A build and `lunar plugin list` or `show` hold a plugin to its row, whether it is locked or read in place from a `--vendor-dir` tree: one that would act on a vendor of another repository is available only when `lunar.lock` has a row of its name from its own entry (`from`) at its entry's URL, that row lists every such vendor, and each of them belongs now to the repository it belonged to at the commits of `lunar.lock` (read as above, once per command and only when a plugin acts on another repository). With lunar's repository alone (its vendors and vendors without features, none of whose kinds is unknown) no commit is read: each such vendor must be in a repository whose row in `lunar.lock` has the URL that `lunar.toml` gives its entry now. After the URL of a repository changes in `lunar.toml`, such a plugin stays unavailable until `lunar vendor lock` locks the repository at its new URL and the scope is confirmed again. Otherwise it is unavailable (`plugin.not_locked`; its hooks do not run and its keys are not registered, so a profile that writes one of them fails with `config.invalid`, with the `plugin.not_locked` text in its note); a plugin of a working tree never takes the row of another repository's plugin of the same name. A narrower scope is fine there. Plugins of the same repository as the vendor they act on need no confirmation: whoever can change the `requires` of a vendor can change its plugins' code too.

## Known limits

- Trusting a vendor repository means trusting its Makefiles and scripts: they run during the build.
  The container runner isolates the build from the host; the host runner does not.
- Trust is per repository, not per commit. A commit change of a trusted repository goes ahead
  without a terminal, so read the `lunar.lock` diff in review. The commits that lunar writes into
  `lunar.lock` for a repository with features are checked on the `main` branch of its URL, but a
  lock row changed by hand is not checked once its URL has `features = true` (a build reads the
  lock without the network), so review the `lunar.lock` diff for those rows too.
- A vendor of a source repository (an entry with `ref`) puts its module groups into the build on
  the trust of its URL alone: it needs no `features = true`, and its per-branch commits, taken from
  the local clone, are not checked on any branch of the remote.
- The checks of a commit on the `main` branch of its URL have no time limit: a remote that hangs
  holds `lunar vendor lock`, `vendor add`, `vendor update`, `vendor remove`,
  `lunar trust add --features`, `lunar trust init` and `lunar plugin run --no-sandbox` until it
  answers.
- The refusal of HTTP redirects for the checked URL needs git 2.31 or later (`GIT_CONFIG_COUNT`):
  an older git ignores it, and a `http.<url>.followRedirects` of the user's configuration then
  wins.
- A 40-character hexadecimal `ref` is used as a commit. GitHub serves the commits of a whole fork
  network through each repository's URL, so such a ref on a trusted GitHub URL may resolve to a
  commit that only a fork has.
- A vendor's local clone supplies the objects of the locked commit; lunar does not check that the
  clone was fetched from the vendor URL.
- `scripts/module-layer/fetch.py` and `scripts/check-pins.py` (left only for the module layer sources of the build repository, `scripts/module-layer/sources.toml`) run on their own and read the sources without checking `trust.toml`. `lunar check --all` checks the pins of `lunar.lock` itself, after the trust check.
- The `plugins` level is per repository, not per plugin: raising it for one plugin allows every
  plugin of that repository up to the level. A `host` plugin runs unisolated, like the build itself
  on the host runner.
- Trusting a vendor for a level trusts its Rust plugins' build at that level too:
  `lunar plugin run` compiles them, so their build scripts and procedural macros run with the
  plugin's isolation (on the host for `host`). Their Cargo dependencies come from the URLs that the
  plugin's own `Cargo.lock` names; `lunar plugin fetch` reaches them from the network sandbox, or
  from the host when a Rust plugin of the vendor without features that holds them is `host` (for a plugin of `lunar`, when the plugin itself is). Trust covers the vendor,
  not those URLs.
- The hand-over to the pinned lunar runs only binaries that `lunar tool install` recorded outside the project, with a matching SHA-256 ([commands.md](commands.md#hand-over-to-the-pinned-lunar)). A binary that someone puts into the `.lunar/tool/` of a project without an install never runs.
- A stale fork URL in `lunar.lock [lunar] url` blocks `lunar lock --tool`, which checks trust before it writes. Recover with `lunar trust add '<url>' --plugins host`, or edit `[lunar] url` in `lunar.lock` by hand.
- A change to `trust.toml` is a change to security semantics: review it like one.
