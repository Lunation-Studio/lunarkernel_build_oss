# Device data repositories (`devices`)

Status: started; pre-1.0. Chinese copy: [devices.md](../../zh-CN/spec/devices.md).

A device data repository holds the metadata of stock module sets: for each module set its
`meta.toml` (what `lunar modules extract` wrote) and `release.toml` (where its archive is). The
archives themselves, the vendor modules extracted from real firmware, are release assets, not git
files. A project names its data repositories in `lunar.toml`, `lunar.lock` locks each by commit,
and `lunar devices fetch` downloads and imports the module sets the project's devices use. A build
then knows whether its stock module checks ran against a module set that a locked commit describes.

## `lunar.toml`

```toml
devices = [
  {
    ref = "main",
    url = "https://git.example.com/device-data",
  },
]
```

- `url` (required): an accepted repository URL ([trust.md](trust.md#accepted-urls)): `https://`,
  `ssh://` or `user@host:path`. `file://` and local paths are rejected. Two entries with the same
  normalized URL are an error.
- `ref` (required): the branch, tag or commit that `lunar devices lock` resolves, written as for
  `external` (`main`, `refs/heads/main`, `refs/tags/<tag>` or 40 hexadecimal digits; a commit in
  upper case is locked in lower case, as for `external`).
- Unknown keys are errors. Without `devices` the project has no device data, and builds use the
  module sets installed in `LUNAR_HOME/modules/` as before.

Each URL needs trust like a vendor (`kind` `devices`, [trust.md](trust.md#what-needs-trust)); it is
never one of lunar's defaults.

## `lunar.lock`

```toml
devices = [
  {
    commit = "c4c43ef…",
    from = "project",
    ref = "main",
    url = "https://git.example.com/device-data",
  },
]
```

The `devices` table is new in version 2 of `lunar.lock` (a version 1 lock with it, even
`devices = []`, is `lock.invalid`). Every entry has `url`, `ref`, `commit` (40 hexadecimal digits) and `from`
(`project` for an entry of `lunar.toml`). The entries are sorted by URL; two entries with the same
normalized URL, a URL that is not accepted, a bad commit or an unknown `from` are `lock.invalid`. A
change of the table is a trust change of kind `devices`, compared by normalized URL: a new
repository needs `trust.toml` (or the confirmation in a terminal), and only a commit change of a
trusted repository is written without a terminal ([trust.md](trust.md#when-lunar-writes-lunarlock)).

## Repository format

```
devices.toml
gki/<module set>/meta.toml
gki/<module set>/release.toml
ogki/<module set>/meta.toml
ogki/<module set>/release.toml
```

`devices.toml`:

```toml
schema = 1
name = "lunarkernel testdata"
visibility = "private"
```

- `schema` (required): `1`.
- `name` (required): not empty; shown by `lunar devices show`.
- `visibility` (required): `private` or `public`. It decides how release assets are downloaded.
- Unknown keys are errors.

Each directory under `gki/` or `ogki/` is one module set and holds both files. `meta.toml` is the
module set's own `meta.toml`: its `name` must be the directory name and its `flavor` the directory
it is in (`gki` or `ogki`). Its `qemu_skip` entries are the ones `lunar verify qemu --modules` uses
(below). `release.toml`:

```toml
file = "aurora-OS3.0.305.0.WNACNXM.tar.gz"
module_set = "aurora-OS3.0.305.0.WNACNXM"
packed_with = "lunar 0.1.0"
sha256 = "f83100a9…"
size = 56811601
tag = "modules-aurora-OS3.0.305.0.WNACNXM"
```

- `tag`, `file` (required): the release of this repository and its asset, the archive
  `lunar modules pack` wrote. Letters, digits, `.`, `_`, `+` and `-`, not starting with `.` or `-`.
- `sha256` (required, 64 lower-case hexadecimal digits) and `size` (required, bytes, not 0): the
  archive.
- `url` (optional): an `https://` URL of the archive, used instead of the release asset.
- `module_set` (optional): must be the directory name. `packed_with` (optional): informational.
- Unknown keys are errors.

A `meta.toml` whose `partitions` name a partition that `lunar modules import` does not read
(`vendor_boot`, `vendor_dlkm`, `system_dlkm`) is `devices.invalid`, so that the repository never
offers a module set lunar cannot install. Directory names are read as git stores them, never
quoted, so an invalid one is reported rather than skipped; a name under `gki/` or `ogki/` that is not
UTF-8 is reported too.

Other files and directories (a README, `compare/`, `.github/`) are ignored. lunar reads the
repository at its locked commit, never a working tree, and reports every problem it finds as
`devices.invalid`, with `at` naming `<normalized url>@<commit>:<file>`. The same module set name in
`gki/` and `ogki/` of one repository is `devices.invalid`; the same name in two repositories of
`devices` is `devices.duplicate_set`.

## `lunar devices`

```sh
lunar devices lock
lunar devices show
lunar devices fetch [--profile <profile>]...
```

`lock` resolves the `ref` of every entry and replaces the `devices` table of `lunar.lock` with
them, so a repository removed from `lunar.toml` leaves the lock too. Writing the lock goes through
the trust check of [trust.md](trust.md#when-lunar-writes-lunarlock). Its JSON document has
`repositories`, a list of `{ url, ref, commit, previous_commit }`.

`fetch` fetches the locked commit of each repository (shallow, metadata only) into a bare
repository in `LUNAR_HOME/cache/devices/<url>/`, where `<url>` is the normalized URL with every
character other than a letter, digit, `.`, `_` or `-` replaced by `_`. An entry that the lock does
not lock for its URL and `ref` stops the command with `devices.not_locked` before anything is
fetched; a repository that cannot be fetched is a warning, and the others go on. Then, for each
module set it is asked for, it installs the module set when a data repository provides it and the
installed copy is missing or differs (below). It downloads the archive into a new directory of its
own in `LUNAR_HOME/tmp/` (created afresh, open to its owner only, the file created new), and stops a
download that grows past the `size` of `release.toml`. It checks the size and sha256 against
`release.toml` and unpacks and verifies the archive as `lunar modules import` does. Only when the
staged module set has the expected name and the `partitions` of the data repository's `meta.toml`
does it replace an installed copy; otherwise nothing installed changes. A download or import that
fails is a warning on stderr and a `failed` entry, and the command goes on and exits 0: missing
device data degrades the build, it does not stop it. The failure is kept next to the repository's
bare repository, one record per locked commit (`lunar-failed/<commit>/<module set>.toml`, with the
archive's sha256), so that a later build at that commit says the download failed and why. A
successful fetch removes the record of its own commit only; a fetch at another commit leaves it. A
record, or a directory it is in, that is a symbolic link is never read, written through or removed.

- With `--profile`: the module set of each profile's `device` and `stock`
  (`<device>-<stock>`), or every module set of a device whose profile names no `stock`. A profile
  without a device adds none.
- Without `--profile`: every module set of every device of the project (every stock file under
  `boards/device/*/stock/`).

The archive comes from `url` of `release.toml` over HTTPS when it is given. Otherwise the data
repository must be on github.com: for `visibility = "public"` lunar downloads
`https://github.com/<owner>/<repo>/releases/download/<tag>/<file>`; for `private` it runs
`gh api --hostname github.com repos/<owner>/<repo>/releases/tags/<tag>` and then
`gh api --hostname github.com -H 'Accept: application/octet-stream' repos/<owner>/<repo>/releases/assets/<id>`,
so the GitHub CLI must be installed and signed in (it reads `GH_TOKEN` itself; `--hostname` keeps
`GH_HOST` from sending the requests elsewhere). An HTTPS download refuses a redirect to a URL that
is not `https://`. Errors, failure reasons and `build.json` show a download URL without its query
or fragment, which in a signed link is a credential. Only `fetch` uses the
network for device data; builds never do.

The JSON document of `fetch` has `repos` (each `{ url, commit, network, path, error? }`; `network`
is false when the commit was already fetched) and `sets` (each `{ module_set, action, url?,
reason? }`). `action` is one of:

| `action` | Meaning |
| --- | --- |
| `up_to_date` | Installed and matching already. |
| `installed` | Downloaded and imported. |
| `replaced` | Downloaded and imported over a copy that differed. |
| `local` | In no data repository; the installed copy is used as it is. |
| `missing` | In no data repository and not installed. |
| `unread` | In no data repository that was read, while an entry of `devices` was not read (not locked, or not fetched): that repository might provide it, so lunar does not call it `local` or `missing`; `reason` says which. |
| `failed` | The download or the import failed; `reason` says why. |

`show` lists each entry of `devices`: `url`, `ref`, `commit` (the locked one, or `null`), `fetched`,
`path` (the bare repository), `name` and `visibility` of `devices.toml` (once fetched, otherwise
`null`) and `sets`, each `{ name, flavor, state, tag, file, size }` with `state` `matches`,
`differs` or `missing`. Its JSON document has that list as `repositories`. `show` reads no network.

A module set is installed and matching when `LUNAR_HOME/modules/<module set>/meta.toml` exists and
its `partitions` (the module and list hashes) equal those of the data repository's `meta.toml`.
`qemu_skip` and the other fields do not count, so a data repository can change `qemu_skip` without
a new archive.

## Stock status

The preflight of `lunar build` and `lunar build --plan` decides whether the stock module checks
(`E-SLOT-STOCK`, `E-REPLACE-STOCK`, `E-MODULE-NAME`, `E-FLAVOR` against the stock module set) run.
It reads the fetched repositories only. `build.json` records the result as `stock` (absent for a
baseline), and `lunar build --plan` as `preflight.stock`:

| Field | Meaning |
| --- | --- |
| `status` | `checked`, `local`, `partial` or `unchecked`. |
| `set` | The device's module set, when the profile has one. |
| `url`, `commit` | The data repository (its URL as written in `lunar.toml`) and its locked commit, when one provides the module set. |
| `reason` | Why the checks did not run (`unchecked`) or ran only partly (`partial`), or `local module set, not locked` (`local`). |

- `checked`: a locked, fetched data repository provides the module set, and the installed copy
  matches it.
- `local`: the module set is installed but no data repository provides it, or the project has no
  `devices`. The checks run, against a module set nothing locks; the build prints a `note:` line.
- `partial`: the checks ran as for `checked` or `local`, but the load lists of the module set
  cannot be read completely, so `E-SLOT-STOCK` and `E-MODULE-NAME` did not run. `url` and `commit`
  stay; `reason` gives the caveat (after `local module set, not locked` for a local set, whose
  build prints the `note:` line too).
- `unchecked`: the checks do not run, and the `N-UNCHECKED` note
  `stock module checks not done: <reason>` gives one of these reasons:
  - the profile names no device;
  - no stock file is merged;
  - no device data is configured (`devices` in `lunar.toml`) and the module set is not installed;
  - a data repository is not locked, or locked for another `ref` (run `lunar devices lock`);
  - a data repository is not fetched at its locked commit (run `lunar devices fetch`); this is
    decided before a module set installed by hand counts as `local`, because the repository might
    provide it;
  - the module set is in no data repository and is not installed;
  - a data repository provides the module set but it is not installed, or the installed copy
    differs (run `lunar devices fetch --profile <profile>`); when the last `lunar devices fetch`
    of it failed at the locked commit, the reason says so and why.

`E-FLAVOR` reads the release line from the data repository's `meta.toml` whenever a fetched data
repository provides the module set: installed or not, matching or not. An installed copy that says
another `flavor` is not read for it.

A release channel degrades the same way: an `unchecked` or `partial` status never stops a build,
whatever its channel. Release notes record the status in one line. A data repository that does not parse, or a module set in
two of them, is an error (`devices.invalid`, `devices.duplicate_set`), not a degraded build.

## `qemu_skip`

`lunar verify qemu <build> --modules <module set>` does not load the modules that the module set's
`qemu_skip` names. When a fetched data repository provides the module set, the `qemu_skip` of its
`meta.toml` replaces the one of the installed copy; otherwise the installed copy's applies. An
installed copy whose `meta.toml` names another module set is refused (`moduleset.name_mismatch`),
so the modules run and the `qemu_skip` used are always those of the set given. Each
entry has `module` (the module name without `.ko`), `reason` (required) and `reviewed` (optional,
`YYYY-MM-DD`, the day the entry was last checked against a QEMU run; another format is an error
wherever the `meta.toml` is read). A module that crashes the kernel gets a suggested entry, with
`reviewed` set to the day of the run, in the report and the terminal; lunar never writes it.

`lunar modules qemu-skip <module set> add|remove` edits an installed module set that no data
repository provides. For a module set of a fetched data repository, installed or not, it fails with
`moduleset.data_repo`, naming the file to edit there (`<flavor>/<module set>/meta.toml`); `list`
shows the data repository's entries and where they come from.

## Known limits

- The build reads the locked commit of the fetched repository and the installed module set in
  `LUNAR_HOME`; it does not check the archive again.
- Only github.com releases are found without `url`; any other host needs `url` in
  `release.toml`.
