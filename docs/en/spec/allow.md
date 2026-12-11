# Exemption entries (`allow/`)

Status: started; pre-1.0. Chinese copy: [allow.md](../../zh-CN/spec/allow.md).

A check that lets something through on purpose reads the exemption from an entry file, never from
code or a private list. Every entry says what it exempts, why, and until when, and the tools report
an entry that has expired, matches nothing, or needs a new review. Exemptions, budgets and skip
lists of every check share this one format.

## Where entry files live

- The project: `allow/*.toml` in the directory of `lunar.toml`, for the checks of the project's own
  files.
- Each vendor: `allow/*.toml` in the vendor's directory, that is the vendor repository root for the
  root vendor and `<member>/allow/` for a member (for example `oems/xiaomi/allow/`). A vendor's
  entries may only name its own features and files. `allow` is a reserved top-level directory of a
  vendor repository ([vendor.md](vendor.md)).

`lunar allow list` and the `allow` section of `lunar check --all` read the entries of the vendors of
every repository with features of the project, each from its working tree (`--vendor-dir`, once per
repository) or its local clone ([commands.md](commands.md#lunar-allow-list)).

Every `*.toml` file of an `allow/` directory is read, in name order; other files are ignored. One
file per family of checks is the convention (`allow/unsafe.toml`, `allow/format.toml`, ...).

## Entry format

A file holds three arrays of tables: `allow` (each entry lets one finding through), `budget` (each
entry sets a count) and `pin` (each entry approves exact values that the KMI gates compare for one
feature). All three are optional.

```toml
allow = [
  {
    check = "protected-exports",
    expires = "never",
    item = "remove_protected_exports",
    permanent_reason = "stock vendor modules export symbols that the GKI list protects, and they are not rebuilt",
    reason = "builds delete the GKI protected exports list so that vendor modules can export the symbols it protects",
    reviewed = "2026-11-21",
    scope = "lunar.toml",
  },
]
```

| Field | Required | Meaning |
| --- | --- | --- |
| `check` | yes | The check that is exempted. It must be one of the checks below. |
| `scope` | yes | A feature ID, or a path relative to the repository root. Only checks marked as such take a glob; for them `**` alone names every file of the vendor that holds the entry. |
| `item` | per check | The exact item: a symbol, a file, a type. Never a wildcard. |
| `reason` | yes (an `unsafe` entry may leave it out, below) | Why the exemption exists, readable on its own. |
| `expires` | yes | `"YYYY-MM-DD"`, at most 6 months after the day it is checked, or `"never"`. |
| `permanent_reason` | for `never` (an `unsafe` entry may leave it out, below) | The external constraint that keeps the entry: imported upstream code, hardware, a C ABI. Not allowed on dated entries. |
| `reviewed` | for `never` | `"YYYY-MM-DD"`, the day the permanent entry was last reviewed, at most one day after the UTC date (for time zones ahead of UTC). Not allowed on dated entries. |
| `value` or `items` | for `budget` and `pin` | For `budget`, the count, or a table of exact file path to count. For `pin`, only `items`: a table of exact name to approved value ([KMI values](#kmi-values-crc-pin-c-data-export-by-value-aggregate)). Not allowed on `allow` entries. |

Unknown fields are errors. Dates are compared with the UTC date. An entry is still valid on the day
it expires. Something we can fix ourselves gets a date, not `never`.

`lunar.toml` sets when permanent entries need a review:

```toml
[allow]
review_after = "2026-11-21"
```

Each long-term kernel rebase (a new KMI branch, or a device moving to one) sets `review_after` to
that day. A permanent entry whose `reviewed` is earlier must be checked again: set `reviewed` when the
constraint still holds, otherwise give the entry a date or remove it.

## Checks that read entries

A check joins this table together with the code that applies and verifies its entries. An entry for
any other check is an error, so an entry never silently does nothing.

| `check` | Kind | Where | `scope` | `item` | Unused when |
| --- | --- | --- | --- | --- | --- |
| `protected-exports` | `allow` | build | `lunar.toml` | `remove_protected_exports` | `[policy] remove_protected_exports` is off. |
| `unsafe` | `budget`, with `items` (no `value`) | vendor | feature ID | none | The feature does not exist; each `items` key that names no file of the feature is unused. |
| `macro-style` | `allow` | vendor | feature ID | none | The feature does not exist, or follows the macro style without the entry. |
| `raw-outside-ffi` | `budget`, with `items` (no `value`), dated only | vendor | feature ID | none | The feature does not exist; each `items` key that names no file of the feature is unused. |
| `lunar-kernel-api` | `allow` | vendor | the feature that provides `rust_runtime` | a kernel path (`kernel::…`) | No public signature of the lunar crate names the item or a path below it. |
| `imported` | `allow`, `never` only | vendor | path or glob | none | The scope matches no file. |
| `fmt:all` | `allow`, `never` only | vendor | path or glob | none | The scope matches no file. |
| `fmt:checkpatch` | `allow` | vendor | path or glob | none (dated), or a checkpatch type | The scope matches no file; without an item, every file of the scope passes checkpatch; with one, checkpatch reports that type nowhere in the scope. |
| `fmt:clang-format`, `fmt:rustfmt`, `fmt:toml`, `fmt:header-stub`, `fmt:c-extern`, `fmt:include-path`, `fmt:include-guard` | `allow`, dated only | vendor | path or glob | none | The scope matches no file the check reads, or every file of the scope passes it. |
| `fmt:doc-lang` | `allow`, `never` only | build or vendor | path or glob | none | The scope matches no file. |
| `crc-pin` | `pin` | vendor | feature ID | none | The feature does not exist; each `items` key that no `#[crc_pin]` of the feature's native function exports names is unused, and one that names a `lunar::export_var!` entry is an `E-KMI` error that points to `c-data-export`. When the feature has no usable export facts (the pin scan failed, lunar did not hand the feature to the plugin, the answer left it out or its facts are unread), each entry is one `E-RUST` problem that says lunar cannot tell whether it is used, and why, never unused. Only a source whose declarations do not parse leaves the entries unjudged, since the vendor section reports it. |
| `c-data-export` | `pin` | vendor | feature ID | none | The feature does not exist; each `items` key with a `.c` source that is not in the feature's export goldens is unused, and each one with a `.rs` source that no `lunar::export_var!` entry of the feature declares with `crc_pin` is unused. Without usable export facts, the items with a `.rs` source are judged as `crc-pin` entries are. |
| `by-value-aggregate` | `pin` | vendor | feature ID | none | The feature does not exist; each `items` key that no file of the feature names is unused. |

### `unsafe`: source-level unsafe budgets

Before a build compiles a selected Rust feature, and in the vendor section of `lunar check --all`
for every feature, a source scan counts each `unsafe` keyword, each `allow`/`expect` of
`unsafe_code` and each `no_mangle`, `export_name` and `link_section` attribute, ignoring comments
and literals. Each Rust source of the feature has its own budget: `items` maps the path relative to
the feature directory to the count.

```toml
budget = [
  {
    check = "unsafe",
    expires = "never",
    items = {
      "ffi/mod.rs" = 12,
      "ffi/request.rs" = 22,
    },
    reviewed = "2026-11-21",
    scope = "oems/xiaomi/block/cpq",
  },
]
```

The counts are a golden: `lunar vendor bless` writes them from the sources and the change is
reviewed in its diff ([cli.md](../cli.md)). People write the reasons, the dates and the entries of
features without an FFI boundary.

An FFI boundary is a directory named `ffi/` that holds a `mod.rs`, at any depth of the feature
directory (the crate's `ffi/`, a module's `<module>/ffi/`, the shared `common/ffi/`); an `ffi/`
inside a boundary belongs to the outer one, and an `ffi/` without `mod.rs` is an ordinary
directory. The boundaries are derived from the directories: `build.toml` registers nothing, and a
`[rust] ffi` key fails its parse (`E-PARSE`). Whether code is in a boundary still decides nothing
by itself: every file there needs its own count in the entry, which a person reviews.

- An `unsafe` entry may leave out `reason`, and a permanent one also `permanent_reason`. Left out,
  they are the standard sentences of a feature that keeps its unsafe code in its FFI boundaries:
  `reason` is "unsafe code stays in the registered ffi/ files, the boundary to the C kernel
  interfaces; every file there has its own count, files with no unsafe code included", and
  `permanent_reason` is "the feature calls C kernel interfaces, which Rust reaches only through
  unsafe code". An entry that leaves either out for a feature without an FFI boundary is an
  `E-ALLOW-SCHEMA` error, since the sentences would not be true.

- A feature without an entry has budget 0 in every file, and a file that `items` does not list has
  budget 0.
- A feature with an FFI boundary lists every `.rs` file in its boundaries, also one that counts 0,
  and nothing else: a listed file outside them is an `E-ALLOW-SCHEMA` error, and unsafe outside them
  always fails with `E-BUDGET`. Keys stay paths relative to the feature directory
  (`millet_core/ffi/mod.rs`). An entry of a feature without a boundary that lists a file of an
  `ffi/` directory without `mod.rs` is an `E-RUST` error, so removing the `mod.rs` cannot turn the
  boundary back into ordinary budgets.
- Any other feature lists the files that have unsafe sites. A listed `0` says nothing and is an
  `E-ALLOW-SCHEMA` error.
- Every `unsafe` block and `unsafe impl` needs an adjacent `// SAFETY:` comment, in every feature
  (`E-RUST`).
- Feature-local C declarations can come from bindgen through `allowlist_file` in `[rust.bindgen]`.
  Bindgen runs on the `ffi/bindings.h` of a feature with Rust sources. The kernel functions and variables it declares
  come from the names the Rust sources use through the module that includes the bindgen output
  (`generated::<name>`); `functions` and `vars` list only names that this scan cannot see. The build adds
  the names of object glue helpers, callback wrappers and trace bridges that C defines for Rust to
  call. Select indirect callers explicitly. The bindgen input must include the C prototypes.
  Keep C-only declarations outside the allowlist. The generated
  declarations live in the FFI boundary and the feature's unsafe call sites still count there.
- `include!` and `#[path]` must name `.rs` files of the feature, so that every counted line is
  scanned. Only the provider of `rust_runtime` (`rust/lunar` in the lunar vendor), the lunar crate that
  rust/Makefile builds next to the kernel crate, may include the bindgen output that the kernel build generates in `OBJTREE`; that is how it is
  built, not an exemption.

A count that differs from its file's budget is `E-BUDGET`, above or below it, also a file in an FFI
boundary that the entry does not list and unsafe outside the boundaries. It is an error, which `--warn`,
`--allow` and `[lints]` do not lower; its message says to run `lunar vendor bless` and review the
diff. A listed file that does not exist is `W-ALLOW-UNUSED`. `lunar check --all` reports the counts
in its `vendor` section and the entries' own problems in its `allow` section; a build fails on every
error and on `W-ALLOW-UNUSED`. An expired entry no longer applies: what it exempted is reported
again under its own code, and for an expired entry of a selected feature a build also prints
`W-ALLOW-EXPIRED`.

`lunar vendor bless` rewrites the entries of the features it selects in place, in whichever entry
file of the owning vendor's `allow/` they are; the entry of a feature that has none goes to the
vendor's `allow/unsafe.toml`. An entry keeps its `reason`, `permanent_reason`, `reviewed` and
`expires`, except that a reason equal to its standard sentence is left out for a feature with an
FFI boundary; `items` becomes the current counts (every file in its FFI boundaries, with 0;
otherwise the files with unsafe sites). A feature without an FFI boundary and without unsafe
code loses its entry. A new entry is written only for a feature with an FFI boundary: permanent,
reviewed today, reasons left out. A new entry for another feature is refused, because only a
person can give its reason. The entries of features that are not selected stay as they are. The
file keeps its leading comment; entries are sorted by scope, keys alphabetically, with a blank line
between entries, as `lunar fmt --check` wants. An entry file that bless rewrites holds `unsafe`
budgets only.

### Format checks

The vendor's `scripts/fmt.sh` (`scripts/format/check.py`) reads the `imported` and `fmt:*` entries
of every vendor from its `allow/format.toml`, and from no other file: an `imported` or `fmt:*`
entry in another entry file is `E-ALLOW-SCHEMA`. `scripts/format/format.toml` keeps only the tool
settings. The vendor section of `lunar check --all` reads the `imported` entries too.

- `imported`: code imported from upstream or a vendor, kept as it is there so that upstream fixes
  still apply. No format check reads it, and `W-SPDX` does not ask it for a license line.
- `fmt:all`: files that no format check reads for another lasting reason, such as negative test
  inputs or a verbatim copy of a kernel file.
- `fmt:<check>` without an item: legacy files that one check skips until they are cleaned up. The
  entry has a date. The list only shrinks: when every file of the scope passes, the check fails
  until the entry is removed.
- `fmt:checkpatch` with a checkpatch type as item: the type is not reported in the scope. A type
  that does not apply there is `never`; one that we can fix later has a date. A type that does
  not apply to a whole vendor takes the scope `**`; such an entry (`**` and `never`) is a policy of
  the vendor and is never reported as unused, so it stays while no file has the type. For a single
  line, the inline `checkpatch: allow <TYPE>[, <TYPE>] [until YYYY-MM-DD]: <reason>` marker of the
  vendor's `STYLE.md` stays; its date may be at most 6 months away, and after it the marker fails
  the check.
- `fmt:doc-lang`: Markdown files that may be in Chinese only.

Each problem is reported once. `lunar check --all` checks the fields and dates of every entry and
reports, as `W-ALLOW-UNUSED`, a scope that matches no file. `scripts/fmt.sh --check` reports what
only running the tool shows (files that pass now, a checkpatch type that no longer occurs) as a
failure of its own, under the path of the entry file; it does not repeat a scope that matches no
file, with or without an item.

The scope `**` is the one glob that is not checked against the other vendors' directories: in the
root vendor it covers the root vendor's files and not those of its members, and each vendor may
have its own `**` entry for the same check and item.

### `macro-style`

The lunar attributes `#[lunar::hook]`, `#[lunar::export]`, `#[lunar::c_fn]` and
`#[lunar::ioctl_handler]` are written by their full path on a plain function without generics, each
option once, and the `lunar` crate is not renamed (`E-RUST`). The declaration block macros (`sysfs!`, `sysctl!`, `proc!`, `debugfs!`,
`miscdevice!`, `netlink!`, `elevator_attrs!`, `chrdev_ops!`, `of_device_table!`,
`i2c_device_table!`, `ioctl_registrations!`, `indirect_call!` and `impl_has_hr_timer!`) are invoked
by their full path as `lunar::name!`; a `use` that imports or renames one is `E-RUST`. A
`macro-style` entry skips the whole feature. No feature needs one at present.

### Foreign declarations

Bare Rust `extern` blocks in features and test features are `E-RUST`, including blocks inside
functions and under `#[cfg]`. The provider of `rust_runtime` (`rust/lunar`) and generated bindings are exempt. This rule
has no budget or exemption entry.

Declare C-owned symbols in C headers and use the generated bindings in `ffi/`. Use
`lunar::import!` for Rust symbols from feature objects and for symbols from stock modules.
The feature reference describes how these imports are checked. Accessing imported storage
and calling imported functions still require `unsafe` and follow the existing source budgets.
See [Foreign symbol imports](../reference/features.md#foreign-symbol-imports).

### Kernel paths: `raw-outside-ffi`, `lunar-kernel-api`

Features reach the kernel through the lunar crate only, so that a new kernel version changes lunar
and not every feature. A source scan, in the vendor section of `lunar check --all` and before a
build compiles a selected feature, reads which paths each Rust source names, ignoring comments and
literals. The vendor plugin that the Rust runtime provider names does the reading, in the sandbox,
and reports the paths; lunar judges them against the entries and budgets here
([The scan stage](../reference/plugins.md#the-scan-stage)). A use tree counts once per leaf (`use kernel::{sync::Arc, task::Task}` is two paths), a
glob is the path of its module, and an item covers its own path and the paths below it
(`kernel::sync::Arc` covers `kernel::sync::Arc::new`).

- Every path of a feature that starts at the `kernel` crate (`kernel::…`, `::kernel::…`,
  `extern crate kernel`, and `use kernel as k;`, which names the crate itself), in every feature
  except the provider of `rust_runtime` (`rust/lunar`), is an `E-RUST` error. The rule has no budget and takes no entries: a feature
  names the lunar interface, and an interface lunar does not wrap yet is added to lunar first.
  There is no `kernel-imports` budget and no `kernel-import` entry; an entry that names either is
  an unknown check (`E-ALLOW-SCHEMA`).
- **`raw-outside-ffi`**: paths into `lunar::raw` or `lunar::bindings` outside the FFI boundaries
  (in every file of a feature that has none). The budget only goes down; this rule takes no
  `allow` entries. Listing a file in an FFI boundary is an `E-ALLOW-SCHEMA` error.
- **`lunar-kernel-api`**: every kernel path in the signature of an unrestricted `pub` item of
  the provider of `rust_runtime` (`rust/lunar` in the lunar vendor) needs an entry: a use declaration, a function signature up to its body (with its
  generics and where clause), a type alias, the type of a constant or static, a trait's bounds and
  the signatures of its items, an enum's variants, a public field. Private fields, bodies and
  `pub(crate)` items do not count. The scan reads tokens, not names: a kernel type imported
  privately and named without its path in a public signature is not seen. A re-export of a kernel item that has the same interface on every
  branch lunar supports is permanent; a kernel type that lunar still has to replace is dated. A
  missing entry is `E-RUST`.
- Paths into `lunar::unstable` are listed in the build notes; nothing fails.
- C types from Rust's own `core::ffi` (`core::ffi::c_int`, `c_long`, `c_ulong`, `c_void`, ...)
  in any Rust source of a feature or of the provider of `rust_runtime` are `W-CORE-FFI` findings: the kernel's
  `c_long` and `c_ulong` are `isize` and `usize`, `core::ffi`'s are `i64` and `u64`, so code
  names them through `lunar::ffi` or the lunar prelude. `core::ffi::CStr` and other items do not
  count. The rule takes no entries and has no budget; a build prints it. Feature bindgen names its C types through `lunar::ffi` as well.

```toml
budget = [
  {
    check = "raw-outside-ffi",
    expires = "2027-05-20",
    items = {
      "runtime.rs" = 3,
    },
    reason = "raw bindings written before the feature registered an ffi/; the count only goes down",
    scope = "oems/xiaomi/sched/cpu_qos",
  },
]
```

A count above its file's budget is `E-BUDGET`, a count below it `W-BUDGET-SLACK`, a lint: the
count only goes down, so a person lowers the budget in the same change.
The entries of a vendor's features go in its `allow/kernel-imports.toml`, those of the lunar crate in
`allow/lunar-kernel-api.toml`. The `E-BUDGET` and `W-BUDGET-SLACK` messages of `lunar check --all`
name the file and the count that the sources have now: write the number of a `raw-outside-ffi`
budget from them, with the `reason` and `expires` that only a person can give. An entry of
`lunar-kernel-api` is written from the `E-RUST` message that names the kernel path.

The scan covers the features of the provider's vendor and of the vendors that require it directly.
A feature with Rust sources in another vendor is `E-VENDOR` (`E-PROV` when no feature provides
`rust_runtime`), and none of the checks above reads it: a vendor that uses the lunar crate requires
the provider's vendor directly.

### KMI values: `crc-pin`, `c-data-export`, `by-value-aggregate`

The KMI gates of a build compare the exports and the C/Rust bridge signatures of each selected
feature ([features.md](../reference/features.md), [build.md](../reference/build.md)). Where a
feature has to keep a stock value that the build cannot derive, the vendor approves the exact
value in a `pin` entry. The build tool holds no such value of its own, except `cpumask` below.
A build reads the pin entries from the vendors it stages (the locked commits, or the `--vendor-dir`
trees), and an expired pin entry pins nothing.

```toml
pin = [
  {
    check = "crc-pin",
    expires = "never",
    items = {
      demo_get_state = "0x1a2b3c4d",
      demo_set_state = "0x5e6f7a8b",
    },
    permanent_reason = "stock vendor modules import these symbols with the CRCs of the stock kernel",
    reason = "the native exports keep the CRCs that the stock modules were built against",
    reviewed = "2026-12-04",
    scope = "demo",
  },
  {
    check = "by-value-aggregate",
    expires = "never",
    items = { demo_load = 32 },
    permanent_reason = "the stock vendor hook passes struct demo_load by value",
    reason = "the bridge receives struct demo_load by value, as the hook declares it",
    reviewed = "2026-12-04",
    scope = "demo",
  },
]
```

- **`crc-pin`**: `items` maps a native function export (`#[lunar::export]`) to its CRC, a string of
  `0x` and eight lowercase hex digits. An export declared with `#[crc_pin = "<crc>"]` needs the
  same value here, and the export gate checks that the declared pin, the entry, the export golden
  and the final symvers agree. An entry for an export without `#[crc_pin]`, or for a symbol the
  feature does not export, fails the build. An item that names a `lunar::export_var!` entry fails
  the build too: a pinned data object is approved by `c-data-export`.
- **`c-data-export`**: `items` maps a data object that the feature exports with a stock CRC to
  `{ source, size, crc }`: the source relative to the feature directory (no `..`, no empty part),
  the size in bytes and the stock CRC. The stock ABI of the object is GPL without a namespace: the
  row of the export golden must be `EXPORT_SYMBOL_GPL` with an empty namespace and the CRC `crc`,
  and the final CRC must also equal `crc`. The source says what kind of object it is:
  - A `.c` source defines and exports the object in C. The item is checked like a C data export
    that the build derives from a `LUNAR_RUST_EXPORT_VAR*` definition, and takes the place of a
    derived item of the same name. A C data export that the feature pins with
    `ANDROID_KABI_CRC_PIN` keeps a stock CRC, so it needs this entry. Without it, the build gate
    refuses the pin when a C source or header of the feature writes it or the compiled object of
    the source carries a `crc_pin` kABI rule for it, however the sources spell it.
  - A `.rs` source is the Rust file that declares the object with a `lunar::export_var!` entry
    that has `crc_pin`. The build requires `crc` to equal the `crc_pin`, `size` to be the size of
    the entry's type (`bool` 1, `i32` and `u32` 4, `isize` and `usize` 8) and `source` to be the
    file that declares the entry, so that a changed type or a moved declaration needs a new
    approval. An entry with `crc_pin` and no such item, an item for an entry without `crc_pin`,
    and an item with a `.rs` source that no entry of the feature declares fail the build.
- **`by-value-aggregate`**: `items` maps a struct tag to its size in bytes. The signature gate
  rejects a struct passed or returned by value; it accepts this one in a direct call when the C
  and the Rust type have that tag and both are exactly that size. Indirect calls (function
  pointers) are still rejected. `cpumask` (8 bytes) is accepted in every feature and may not be
  listed.

For all three:

- The scope is one feature of the vendor that holds the entry, and the entry applies to that
  feature only. An entry of feature `a` does not approve the same symbol or struct in feature `b`,
  nor in a feature whose ID starts with `a/`.
- The signature gate of a feature also checks the objects of its extension point contributors,
  against the host feature's `by-value-aggregate` entry only: a contributor's own entry does not
  loosen the host's bridges.
- A feature with object glue declares its exports in the glue and takes no `crc-pin` or
  `c-data-export` entry.
- A build reads these entries from the vendor directories it stages at the locked revisions, not
  from the working tree. If an entry of a staged vendor has an error, the build applies none of
  them and stops.
- `lunar check --all` checks the fields and reports unused names. Comparing the values with the
  goldens and the final symvers needs a build.

A `crc-pin` entry approves the CRC of a Rust native function export, and a `c-data-export` item
with a `.rs` source the CRC of a `lunar::export_var!` entry. A pin that a C source writes with
`ANDROID_KABI_CRC_PIN` is in the feature's golden `abi/crc-pins.txt` instead
([features.md](../reference/features.md)).

## Facts with the entry fields

Some facts stay where they belong but carry the fields of an entry: `reason`, `expires`, and for
`expires = "never"` also `permanent_reason` and `reviewed`, with the same rules and the same 6-month
limit. An expired fact is `W-ALLOW-EXPIRED`, a permanent one reviewed before `review_after` is
`W-ALLOW-REVIEW`, and one that matches nothing is `W-ALLOW-UNUSED`.

- `[kmi] crc_overrides` of a feature's `manifest.toml`: an export whose CRC the feature sets on
  purpose. The value is `{ crc, reason, expires, permanent_reason?, reviewed? }`; the bare CRC of the
  old form is an `E-KMI` error that names the new one. The KMI gate already fails when the build does
  not export the symbol with that CRC.

Errors in the fields of a `[kmi]` fact are `E-KMI` and appear in the `vendor` section; a build checks
the selected features the same way.

## Problems

`lunar check --all` reports the entries in its `allow` section ([commands.md](commands.md)).

| Code | Class | When |
| --- | --- | --- |
| `E-ALLOW-SCHEMA` | error | A file does not parse; a field is missing, unknown or empty; the `check` is unknown or belongs to the other repository; `item` has a wildcard; a date is malformed or more than 6 months ahead; `reviewed` is more than one day in the future; a `never` entry lacks `permanent_reason` or `reviewed`; a vendor's entry names another vendor's scope; an entry is listed twice; an `imported` or `fmt:*` entry is in a file other than `allow/format.toml`; an `imported`, `fmt:all` or `fmt:doc-lang` entry is not `never`, or another `fmt:*` entry is `never` (a `fmt:checkpatch` entry with an item may be either). For an `unsafe` entry also: it leaves `reason` or `permanent_reason` out for a feature without an FFI boundary; it gives `value` instead of `items`; an `items` key is not a `.rs` file; it lists a file outside the FFI boundaries for a feature with one; it lists a file with 0 for a feature without one. For a `raw-outside-ffi` entry: the same `items` rules, a file listed with 0, a file in an FFI boundary, and an entry for the feature that provides `rust_runtime` (`rust/lunar` in lunar's tree); for a `lunar-kernel-api` entry: a `scope` that is not the feature that provides `rust_runtime`, or any `scope` when no feature provides it ("check \"lunar-kernel-api\" knows only the feature that provides rust_runtime, and no feature provides rust_runtime"), or an `item` that is not a path into the kernel crate. For a `pin` entry: it gives `item` or `value`, or no `items`, or empty `items`; an `items` key is not a C identifier; a `crc-pin` value is not `0x` and eight lowercase hex digits; a `c-data-export` value is not `{ source, size, crc }` with a relative `.c` path, a positive size and such a CRC; a `by-value-aggregate` value is not a positive integer, or the key is `cpumask`. |
| `W-ALLOW-EXPIRED` | lint | `expires` has passed; the entry no longer applies. |
| `W-ALLOW-UNUSED` | lint | The entry matches nothing: its scope does not exist, or the check no longer finds what it names. |
| `W-ALLOW-REVIEW` | lint | A permanent entry was reviewed before `review_after`. |
| `N-ALLOW-EXPIRING` | note | The entry expires within 30 days; reported in the `allow` section and listed in the summary. |
| `E-BUDGET` | error | A count is above its budget, or an `unsafe` count is below it, reported in the section of the check that counts. |
| `W-BUDGET-SLACK` | lint | A `raw-outside-ffi` count is below its budget; lower the budget in the same change. Reported with the count. |

`W-ALLOW-EXPIRED`, `W-ALLOW-UNUSED`, `W-ALLOW-REVIEW` and `W-BUDGET-SLACK` are lints: errors under
`lunar check --all --strict` or CI, unless `--warn`, `--allow` or `[lints]` lowers them
([errors.md](errors.md#classes-and-levels)). An entry that has expired does not apply, so the
findings it exempted are reported again.

## Changing entries

Adding an entry, raising a budget, adding a `pin` name or changing any `pin` value, moving an
expiry date later or making an entry permanent loosens a check and needs a maintainer's approval,
like a change to a check script; a count that `lunar vendor bless` raises or a file it adds is
such a loosening too. A `pin` value has no direction: a CRC or a size that changes in
either direction is a loosening. Removing an entry or a `pin` name, lowering a budget or moving a
date earlier tightens it.

`lunar allow diff --base <rev>` lists both kinds of changes against a git revision
([commands.md](commands.md)); CI writes it into the job summary of every pull request, in this
repository and in the vendor repository.
