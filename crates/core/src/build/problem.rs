// SPDX-License-Identifier: Apache-2.0
//! Problems found in a vendor repository.
//!
//! The vendor index reports layout, relation and parse problems with this
//! type, and the per-feature checks of `lunar vendor check` use it too, so a
//! problem reads the same wherever it is found. `code` is a stable identifier
//! (`E-LAYOUT`, `E-REL`, `E-PARSE`, ...) that scripts may match on; the
//! message is for people and may change.
//!
//! Every code has a class in [`CODE_TABLE`] (`docs/en/spec/errors.md`, column
//! Class), and the level of a problem follows from it and from the
//! adjustments of [`crate::build::levels`]: a call site names the code, never
//! the level.

use std::fmt;

use serde::Serialize;

use crate::build::levels;

/// What a code is, and so how its level may be changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// A hard error: always deny, never lowered.
    Error,
    /// Deny by default; `--warn` lowers it to a warning and `--allow` hides
    /// it, except under `--strict` and CI.
    Lint,
    /// Always a warning: a state of the environment or one the user chose,
    /// not a mistake in the input. `[lints]` may raise it.
    Warning,
    /// Information; `--allow` hides it and `[lints]` may raise it.
    Note,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Error => "error",
            Class::Lint => "lint",
            Class::Warning => "warning",
            Class::Note => "note",
        }
    }

    /// The level of a code of this class without adjustments.
    pub fn default_level(self) -> Level {
        match self {
            Class::Error | Class::Lint => Level::Error,
            Class::Warning => Level::Warning,
            Class::Note => Level::Note,
        }
    }
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One code, its class and what it reports in one sentence
/// (`lunar explain <code> --kind code`; `docs/en/spec/errors.md` has the
/// rest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CodeInfo {
    pub code: &'static str,
    pub class: Class,
    pub summary: &'static str,
}

const fn code(code: &'static str, class: Class, summary: &'static str) -> CodeInfo {
    CodeInfo {
        code,
        class,
        summary,
    }
}

/// The entry of `code` in [`CODE_TABLE`].
pub fn code_info(code: &str) -> Option<&'static CodeInfo> {
    CODE_TABLE.iter().find(|c| c.code == code)
}

/// Every code a finding can have: the check codes (`E-`, `W-`, `N-`) of
/// every command that reports findings, and the dotted codes that the
/// sections of `lunar check --all` report as findings. The other dotted
/// codes are command errors, which stop the command and have no level to
/// adjust. `docs/en/spec/errors.md` gives each code the same class.
pub const CODE_TABLE: &[CodeInfo] = &[
    // Errors: format and structure.
    code(
        "E-PARSE",
        Class::Error,
        "A file that is not valid TOML, not UTF-8, or has unknown fields or wrong types.",
    ),
    code(
        "E-DOC",
        Class::Error,
        "A feature has no README.md or no prose paragraph after its title.",
    ),
    code(
        "E-LAYOUT",
        Class::Error,
        "Directory layout: ID characters and depth, nested features, both formats in one directory, misplaced `subsystem.toml`.",
    ),
    code(
        "E-TYPE",
        Class::Error,
        "A `default`, `range` or `[preset]` value that does not fit the option's type, or a default outside the range.",
    ),
    code(
        "E-ENUM",
        Class::Error,
        "An enum without `title`, `default` or `values`, colliding member suffixes, or a default that is not one of the values.",
    ),
    code(
        "E-REF",
        Class::Error,
        "A reference to an option key, value or kernel symbol that does not exist (`depends`, `select`, `default.if`, `when`, `[preset]`).",
    ),
    code(
        "E-REL",
        Class::Error,
        "A relation between features is malformed, missing, inactive, of an incompatible mode, an active conflict or a cycle.",
    ),
    code(
        "E-BRANCH",
        Class::Error,
        "A branch list is empty or malformed, or names a branch that `support.branches` does not support.",
    ),
    code(
        "E-MODE",
        Class::Error,
        "Module mode rules (`when` must be tristate, object names have no '/') and malformed `support.modes`.",
    ),
    code(
        "E-SRC",
        Class::Error,
        "Files named by the feature that do not exist or are used twice: sources, `[[subdir]]` Makefiles, patches, headers, include dirs.",
    ),
    code(
        "E-RUST",
        Class::Error,
        "Rust extern crate names, a Rust table without Rust objects, per-file C flags applied to Rust sources, or a rule of the Rust source scan, such as a kernel crate path in a feature.",
    ),
    code(
        "E-EXT",
        Class::Error,
        "The `[ext]` section of a manifest breaks a rule of the task extension area.",
    ),
    code(
        "E-PREFIX",
        Class::Error,
        "Invalid symbol prefix, or a prefix check on Rust objects or parts.",
    ),
    code(
        "E-SYM-DUP",
        Class::Error,
        "Kconfig symbols defined twice in the repository (enum members included), or a feature symbol that the target kernel also defines.",
    ),
    code(
        "E-BUILTIN-TRISTATE-M",
        Class::Error,
        "A feature resolved builtin whose own tristate enable preset is m.",
    ),
    code(
        "E-MODINFO",
        Class::Error,
        "Module information that lunar cannot read reliably (a `MODULE_*` line inside `#if` or another macro's arguments, behind a macro, in a part or in a C file that no object compiles, or a license or description stated twice), a `#define` or `#undef` of a `MODULE_*` macro in the file the generated block is appended to, `MODULE_*` in a contributed source, or `modinfo_into` on a Rust object.",
    ),
    code(
        "E-UNSAFE-DIRECT",
        Class::Error,
        "A feature marked `[unsafe] key` that a profile, a board layer or another feature's `requires` or `corequires` selects instead of its unsafe key, or an unsafe key whose `selects` names a feature without a marker for that key.",
    ),
    code(
        "E-PLUGIN-REF",
        Class::Error,
        "A feature's `plugin` that names no plugin its own vendor declares, a plugin without a plan, configure or embed hook, without a way to select the feature, or without the embed hook that its `generated` entries need; `generated` without `plugin`; `plugin` beside `[unsafe]`.",
    ),
    code(
        "E-PLUGIN-DIRECT",
        Class::Error,
        "A profile or a board layer names a feature whose manifest names a plugin: only that plugin selects it.",
    ),
    code(
        "E-UNSAFE-CONFIG",
        Class::Error,
        "The final `.config` sets `CONFIG_MODULE_FORCE_LOAD=y` while no unsafe key with the effect `module_versions_ignored` is on, or such a key is on and the `.config` does not set it.",
    ),
    code(
        "E-PROV",
        Class::Error,
        "Missing, duplicate or invalid capability providers and contradictory tests.",
    ),
    code(
        "E-BOARD",
        Class::Error,
        "A board file is in the wrong place, names a layer that does not exist or writes a key of another layer.",
    ),
    code(
        "E-VENDOR",
        Class::Error,
        "A `vendor.toml` is missing, does not parse or breaks a field or member rule.",
    ),
    code(
        "E-VENDOR-NS",
        Class::Error,
        "A vendor namespace does not match its directory, or a member is nested or unlisted.",
    ),
    code(
        "E-VENDOR-DEP",
        Class::Error,
        "A required vendor is not loaded, optional vendor namespaces disagree or clash, or vendors depend on each other in a cycle.",
    ),
    code(
        "E-INDEX",
        Class::Error,
        "A file of an index repository breaks its format, the policy of `index.toml` or a limit of the index, or `vendors/` and `derived/` disagree.",
    ),
    code(
        "E-INDEX-DEP",
        Class::Error,
        "A hard dependency of the latest release of an index entry names a vendor that no entry provides, or one of the other kind.",
    ),
    code(
        "E-INDEX-FROZEN",
        Class::Error,
        "A change to an index repository removes or changes what its base merged: an entry, its URL, a release or its place, or a derived row.",
    ),
    code(
        "E-INDEX-RELEASE",
        Class::Error,
        "A new release of an index entry cannot be read from its remote, breaks a rule of the index, or its derived row is not what lunar reads at the tag's commit.",
    ),
    code(
        "E-PLUGIN-DEP",
        Class::Error,
        "A vendor's plugin names in `requires` a plugin or feature of a vendor that its vendor does not require, or one that does not exist, or a plugin with hooks or keys needs a plugin that is not there at every build, or hard plugin entries form a cycle.",
    ),
    code(
        "E-ALLOW-SCHEMA",
        Class::Error,
        "An exemption or budget entry (`allow/*.toml`) breaks the entry format.",
    ),
    code(
        "E-DERIVED",
        Class::Error,
        "A feature key or a profile's source disagrees with the value lunar derives.",
    ),
    // Errors: the KMI, linking and booting.
    code(
        "E-KMI",
        Class::Error,
        "Two features of one build claim the same `[kmi]` slot (plan time), a malformed slot or CRC override, or CRC pins that differ from the golden `abi/crc-pins.txt`.",
    ),
    code(
        "E-ABI",
        Class::Error,
        "The interface nodes that a feature's sources create differ from its golden `abi/surface.txt`, or a hand-written `[abi]` entry names a leaf or ioctl value that no source or patch of the feature writes.",
    ),
    code(
        "E-BINDGEN",
        Class::Error,
        "The kernel types that a build derives for a feature that runs bindgen (one with Rust sources and `ffi/bindings.h`, with or without a `[rust.bindgen]` table) differ from its golden `abi/kernel-types.txt`, or the golden is not laid out as `lunar build --bless` writes it, or a feature that runs no bindgen has one.",
    ),
    code(
        "E-SLOT-UNDECLARED",
        Class::Error,
        "A built object of a feature records a slot that the feature's `[kmi] slots` does not list, or a malformed slot record.",
    ),
    code(
        "E-SLOT-STOCK",
        Class::Error,
        "A selected feature claims a `[kmi]` slot that a device or stock layer names in `vendor_slots` for a stock module that loads, and the build's kernel blocklist does not block it.",
    ),
    code(
        "E-REPLACE-STOCK",
        Class::Error,
        "A feature's `[stock] replaces` names a module the device's stock module set does not have.",
    ),
    code(
        "E-FLAVOR",
        Class::Error,
        "The source's flavor (`gki` or `ogki`) differs from the flavor of a module set that the device selects; the two release lines are never mixed.",
    ),
    code(
        "E-RVH",
        Class::Error,
        "Cross-feature restricted vendor hook capacity: at most two sites, both with explicit NULL C data.",
    ),
    code(
        "E-LEGACY-GET",
        Class::Error,
        "The legacy export list of the Rust runtime and its declaration in `[abi] legacy_symbol_get` disagree.",
    ),
    code(
        "E-PARAM",
        Class::Error,
        "An invalid or incomplete parameter, a layer value that does not fit the parameter, or a manifest still writing `[abi] module_param`.",
    ),
    code(
        "E-DECL",
        Class::Error,
        "The object glue of a feature cannot be derived from its Rust sources and C headers: a needed declaration is missing, declared twice differently or together with other names, or not of the needed form.",
    ),
    code(
        "E-BOOT-CMDLINE",
        Class::Error,
        "A `[boot] cmdline` requirement the merged command line of a device does not meet.",
    ),
    code(
        "E-BOOT-DT",
        Class::Error,
        "A `[boot] dt_compatible` requirement that the device trees of a stock snapshot do not meet.",
    ),
    code(
        "E-BOOT-STOCK",
        Class::Error,
        "A feature selected for a device whose stock kernel branch or OS version `[boot] stock_branches` or `stock_os` does not list.",
    ),
    code(
        "E-BOOT-BLOCKLIST",
        Class::Error,
        "With `delivery = \"boot-only\"`, a stock module that a feature replaces stays on the phone and loads.",
    ),
    code(
        "E-BOOT-TASK-AREA",
        Class::Error,
        "A profile without a device selects a feature that needs `android_arch_task_struct_size` but neither reserves the area nor gives the value.",
    ),
    code(
        "E-STOCK-PROVIDER",
        Class::Error,
        "A `[stock] uses` module the stock snapshot does not have, or one the feature also replaces.",
    ),
    code(
        "E-STOCK-SYMBOL",
        Class::Error,
        "A module uses a symbol, or a symbol CRC, that neither the kernel, the build's modules nor its stock providers export.",
    ),
    code(
        "E-BIND",
        Class::Error,
        "An OF, I2C or SPI alias of a built module that `[boot] binds` does not list.",
    ),
    code(
        "E-HW-BINDS",
        Class::Error,
        "A feature under the `hw/` directory of its vendor without `[boot] binds`, or one outside writing it.",
    ),
    code(
        "E-HW-LAYER",
        Class::Error,
        "A driver under the `hw/` directory of its vendor enabled by an OEM, OEM OS version or profile layer instead of a device or SoC layer.",
    ),
    code(
        "E-SRC-CFGREF",
        Class::Error,
        "A source names another feature's `CONFIG_<prefix>*` symbol (the Kconfig prefix of a vendor of the repository), and neither feature lists the other in a relation (the other feature's `requires` naming this one counts).",
    ),
    code(
        "E-MODULE-NAME",
        Class::Error,
        "A feature built as a module builds a module with the name of a stock module that loads, and does not list it in `[stock] replaces`.",
    ),
    // Errors: security semantics.
    code(
        "E-ORIGIN",
        Class::Error,
        "`[origin]` without `vendor`/`basis` for non-original code, or malformed `decisions`.",
    ),
    code(
        "E-VISIBILITY",
        Class::Error,
        "A public feature (by its effective visibility) whose `relations.requires` or `relations.corequires` names a private one.",
    ),
    code(
        "E-OEM-LEAK",
        Class::Error,
        "A feature names a feature of a vendor that its own vendor does not require: a relation, a Kconfig symbol, an exported symbol, an installed header or a `<lunar/<seg>/...>` header of that vendor.",
    ),
    code(
        "E-LIC",
        Class::Error,
        "A license not in the `MODULE_LICENSE` table where a generated `MODULE_LICENSE` needs it, a module license that the source's SPDX expression does not allow, `[license]` left out where no single SPDX header gives it, a source whose SPDX header differs from the manifest, or a missing `license.files` entry.",
    ),
    code(
        "E-BUDGET",
        Class::Error,
        "A count is above its budget, or the unsafe source count of a Rust feature differs from it.",
    ),
    // Errors that a section of `lunar check --all` reports as a finding.
    code(
        "check.script_failed",
        Class::Error,
        "A script of the `format` section of `lunar check --all` (or `lunar fmt --check`) exited with another status than 0 and 127.",
    ),
    code(
        "pins.unreachable",
        Class::Error,
        "A commit that `lunar.lock` pins from a ref is no longer reached by that ref, or the ref is gone.",
    ),
    code(
        "pins.remote_unreadable",
        Class::Error,
        "The remote of a source that `lunar.lock` pins could not be read.",
    ),
    code(
        "E-VENDOR-INDEX",
        Class::Error,
        "`lunar check --all`: the locked commit of a vendor's tag is not the commit that a cached index pins the release to, or two indexes pin it to different commits.",
    ),
    // Lints next to security: budgets, exemptions, SPDX, `core::ffi`.
    code(
        "W-BUDGET-SLACK",
        Class::Lint,
        "A raw binding count below its budget: the budget must shrink to the count.",
    ),
    code(
        "W-ALLOW-EXPIRED",
        Class::Lint,
        "An exemption whose `expires` date has passed.",
    ),
    code(
        "W-ALLOW-REVIEW",
        Class::Lint,
        "A permanent exemption reviewed before `lunar.toml [allow] review_after`.",
    ),
    code(
        "W-ALLOW-UNUSED",
        Class::Lint,
        "An exemption that matches nothing: its scope no longer exists, or the check it exempts no longer finds what it names.",
    ),
    code(
        "W-SPDX",
        Class::Lint,
        "A source file has no SPDX-License-Identifier in its first three lines.",
    ),
    code(
        "W-CORE-FFI",
        Class::Lint,
        "A Rust source names a C type of Rust's own `core::ffi` instead of the kernel's, which the Rust runtime provides.",
    ),
    // Lints: how a feature is written.
    code(
        "W-DESC",
        Class::Lint,
        "A sub-option with a `title` but no `description`.",
    ),
    code(
        "W-DEP",
        Class::Lint,
        "A handwritten dependency names another feature's enable symbol without declaring that feature in `requires`, `optional` or `corequires`.",
    ),
    code(
        "W-DEP-DUP",
        Class::Lint,
        "A handwritten `depends` repeats the enable symbol of a `requires` target, which lunar already adds.",
    ),
    code(
        "W-SELECT",
        Class::Lint,
        "`select` of a kernel symbol that has dependencies.",
    ),
    code(
        "W-OFF",
        Class::Lint,
        "A selected feature's final requested enable value is n.",
    ),
    code(
        "W-SRC",
        Class::Lint,
        "A `.c` file that no object uses and `not_built` does not list.",
    ),
    code(
        "W-ABI",
        Class::Lint,
        "The sources create a sysfs, proc, debugfs or ioctl interface of a kind that neither `abi/surface.txt` nor the hand-written `[abi]` list declares.",
    ),
    code(
        "W-RVH",
        Class::Lint,
        "A restricted vendor hook registered twice in one feature, or used by more than two features of the repository.",
    ),
    code(
        "W-HDR-XFEAT",
        Class::Lint,
        "A feature uses another feature's header without a relation to it.",
    ),
    code(
        "W-RUST-XFEAT",
        Class::Lint,
        "Rust declares another feature's exported symbol in an `extern \"C\"` block, or a feature builds its own `symbol_get`.",
    ),
    code(
        "W-RUST-ORDER",
        Class::Lint,
        "A top-level item of a feature's Rust source comes after an item that it must precede (mod, use, definitions, types, statics, functions, module type, module macro, tests).",
    ),
    code(
        "W-FILE-LAYOUT",
        Class::Lint,
        "A file of a Rust feature breaks the feature directory template: a mod.rs outside ffi/ and common/, a #[path] that renames a module, a file named with the feature's name or a topic prefix, or a file of an FFI boundary named neither after a topic nor with a fixed name.",
    ),
    code(
        "W-ENTRY-NAME",
        Class::Lint,
        "A #[lunar::export], #[lunar::hook] or #[lunar::c_fn] function is not named as lunar derives it: an export after its symbol without `symbol =`, a hook handler after the hook without android_vh_ or android_rvh_ (with a suffix where one file has several handlers of it), a c_fn as `<C name>_rust`.",
    ),
    code(
        "W-LUNAR-PREFIX",
        Class::Lint,
        "A name local to a feature starts with `lunar_`: a file name, a static name, tag or macro of a `.c` file, or an item of a feature's Rust source.",
    ),
    code(
        "W-EXPR",
        Class::Lint,
        "An option uses `depends.expr`, a raw Kconfig expression, where `all`, `any` and `not` can express it.",
    ),
    code(
        "W-REDUNDANT",
        Class::Lint,
        "A feature or profile key repeats the value lunar would use if it were left out, or `[params]` has an empty entry for a declared parameter.",
    ),
    // Lints: format.
    code(
        "W-FMT",
        Class::Lint,
        "A format check script of `lunar check --all` found sources that are not formatted.",
    ),
    // Warnings.
    code(
        "W-TOOL-PIN",
        Class::Warning,
        "`lunar.lock [lunar]` pins another lunar and `--allow-tool-mismatch` let the command go ahead.",
    ),
    code(
        "W-VENDOR-YANKED",
        Class::Warning,
        "`lunar check --all`: a cached index yanks the release that a vendor's tag names.",
    ),
    code(
        "E-PATCH-OVERLAP",
        Class::Warning,
        "Two selected features patch the same kernel file and neither is ordered after the other.",
    ),
    code(
        "tool.missing",
        Class::Warning,
        "A script of `lunar check --all` needs a tool that is not installed, so its section is unavailable.",
    ),
    code(
        "moduleset.dt_unreadable",
        Class::Warning,
        "`lunar modules extract` could not read the device trees, so `meta.toml` gets no `[dt]`.",
    ),
    code(
        "device.warning",
        Class::Warning,
        "`lunar check --all`: the devices section passes on a warning of reading the board files.",
    ),
    code(
        "profile.warning",
        Class::Warning,
        "`lunar check --all`: the profiles section passes on a warning of resolving a profile.",
    ),
    code(
        "config.deprecated",
        Class::Warning,
        "A project file uses a form that still works but is going away.",
    ),
    // Notes.
    code(
        "N-UNCHECKED",
        Class::Note,
        "A check did not run, for example kernel symbols without a local tree; the message says why.",
    ),
    code(
        "N-BIND",
        Class::Note,
        "A device ID `[boot] binds` lists that the built module carries no alias for, so the device loads it only from a load list.",
    ),
    code(
        "N-STOCK",
        Class::Note,
        "An inactive relation target is supplied by its stock replacement modules.",
    ),
    code(
        "N-OFF",
        Class::Note,
        "An optional vendor or a plugin is not there, so some relations, references or plugin parts are off or cannot be checked; or the build decides a plugin's feature entry.",
    ),
    code(
        "N-TOOL-PIN",
        Class::Note,
        "`lunar.lock` has no `[lunar]` table, so any lunar runs the project with its own defaults (`lunar lock --tool` pins one).",
    ),
    code(
        "N-ALLOW-EXPIRING",
        Class::Note,
        "An exemption that expires within 30 days (summary only).",
    ),
    code(
        "N-MISC-CROWDED",
        Class::Note,
        "A vendor's `misc/` holds more than five features.",
    ),
];

/// The class of `code`; `None` for a code that is not a finding's.
pub fn class_of(code: &str) -> Option<Class> {
    CODE_TABLE.iter().find(|c| c.code == code).map(|c| c.class)
}

/// Stable problem codes; their classes are in [`CODE_TABLE`].
pub mod codes {
    /// Directory layout: ID characters and depth, nested features, both
    /// formats in one directory, misplaced `subsystem.toml`.
    pub const E_LAYOUT: &str = "E-LAYOUT";
    /// A `vendor.toml` (the root's or a member's) that is missing, does not
    /// parse, breaks a field rule, names another vendor than lunar.toml, or
    /// breaks a member rule (members of members, `skip`, branches outside
    /// the parent's, more visible than the parent, a duplicate ID).
    pub const E_VENDOR: &str = "E-VENDOR";
    /// Vendor namespaces: a member's namespace that is not its directory,
    /// nested members, a member directory that is or lies in a feature, a
    /// root vendor with a prefix, or a `vendor.toml` that `members` does
    /// not list.
    pub const E_VENDOR_NS: &str = "E-VENDOR-NS";
    /// A missing hard dependency, conflicting optional namespace or vendor cycle.
    pub const E_VENDOR_DEP: &str = "E-VENDOR-DEP";
    /// A file of an index repository that breaks its format, the policy of
    /// `index.toml` or a limit; `vendors/` and `derived/` that disagree.
    pub const E_INDEX: &str = "E-INDEX";
    /// A hard dependency of an index entry that no entry provides.
    pub const E_INDEX_DEP: &str = "E-INDEX-DEP";
    /// A change to what the base of an index merged.
    pub const E_INDEX_FROZEN: &str = "E-INDEX-FROZEN";
    /// A new release that cannot be read, breaks a rule, or whose derived
    /// row differs from what lunar reads.
    pub const E_INDEX_RELEASE: &str = "E-INDEX-RELEASE";
    /// A plugin's `requires` that breaks the rules of a vendor's plugins.
    pub const E_PLUGIN_DEP: &str = "E-PLUGIN-DEP";
    /// Relations between features: an alias equal to an existing ID, an
    /// alias listed twice in one manifest, malformed relation targets or
    /// replacement names, missing/inactive requirements, incompatible modes,
    /// active conflicts and cycles in `requires`, `optional` or `after`. Several features
    /// may declare the same alias; it expands to all of them.
    pub const E_REL: &str = "E-REL";
    /// A file that is not valid TOML, not UTF-8, or has unknown fields or
    /// wrong types.
    pub const E_PARSE: &str = "E-PARSE";
    /// A feature has no README or no introductory paragraph.
    pub const E_DOC: &str = "E-DOC";
    /// Missing, duplicate or invalid capability providers and contradictory tests.
    pub const E_PROV: &str = "E-PROV";
    /// Kconfig symbols defined twice in the repository (enum members
    /// included), or a feature symbol that the target kernel also defines.
    pub const E_SYM_DUP: &str = "E-SYM-DUP";
    /// A reference to an option key, value or kernel symbol that does not
    /// exist (`depends`, `select`, `default.if`, `when`, `[preset]`).
    pub const E_REF: &str = "E-REF";
    /// A `default`, `range` or `[preset]` value that does not fit the
    /// option's type, or a default outside the range.
    pub const E_TYPE: &str = "E-TYPE";
    /// An enum without `title`, `default` or `values`, colliding member
    /// suffixes, or a default that is not one of the values.
    pub const E_ENUM: &str = "E-ENUM";
    /// Branch lists: `integrate.patches` keys outside `support.branches`,
    /// empty or malformed `support.branches`, or object/part branches that
    /// are unsupported, malformed or have indistinguishable kernel versions.
    pub const E_BRANCH: &str = "E-BRANCH";
    /// Files named by the feature that do not exist or are used twice:
    /// sources, `[[subdir]]` Makefiles, patches, headers, include dirs.
    pub const E_SRC: &str = "E-SRC";
    /// Module mode rules (`when` must be tristate, object names have no '/') and
    /// malformed `support.modes`.
    pub const E_MODE: &str = "E-MODE";
    /// A feature planned builtin whose own tristate `enable` is preset `m`.
    pub const E_BUILTIN_TRISTATE_M: &str = "E-BUILTIN-TRISTATE-M";
    /// A license not in the `MODULE_LICENSE` table where a generated
    /// `MODULE_LICENSE` needs it, a module license that the source's SPDX
    /// expression does not allow, `[license]` left out where no single SPDX
    /// header gives it, a source whose SPDX header differs from the
    /// manifest, or a missing `license.files` entry.
    pub const E_LIC: &str = "E-LIC";
    /// `[origin]` without `vendor`/`basis` for non-original code, or
    /// malformed `decisions`.
    pub const E_ORIGIN: &str = "E-ORIGIN";
    /// A public feature (by its effective visibility) whose
    /// `relations.requires` or `relations.corequires` names a private one.
    pub const E_VISIBILITY: &str = "E-VISIBILITY";
    /// Two features of one build claim the same `[kmi]` slot (plan time),
    /// a malformed slot or CRC override, or CRC pins that differ from the
    /// golden `abi/crc-pins.txt`.
    pub const E_KMI: &str = "E-KMI";
    /// The interface nodes that a feature's sources create differ from its
    /// golden `abi/surface.txt`, or a hand-written `[abi]` entry names a leaf
    /// or ioctl value that no source or patch of the feature writes.
    pub const E_ABI: &str = "E-ABI";
    /// The kernel types that a build derives for a feature with
    /// `[rust.bindgen]` differ from its golden `abi/kernel-types.txt`, the
    /// golden is not laid out as `lunar build --bless` writes it, or a
    /// feature without `[rust.bindgen]` has one.
    pub const E_BINDGEN: &str = "E-BINDGEN";
    /// A built object of a feature records a slot that the feature's
    /// `[kmi] slots` does not list, or a malformed slot record. Checked by a
    /// build.
    pub const E_SLOT_UNDECLARED: &str = "E-SLOT-UNDECLARED";
    /// Module information that lunar cannot read reliably (a `MODULE_*`
    /// line inside `#if` or another macro's arguments, behind a macro, in a
    /// part or in a C file that no object compiles, or a license or
    /// description stated twice), a `#define` or `#undef` of a
    /// `MODULE_*` macro in the file the generated block is appended to,
    /// `MODULE_*` in a contributed source, or `modinfo_into` on a Rust
    /// object.
    pub const E_MODINFO: &str = "E-MODINFO";
    /// A feature marked `[unsafe] key` selected by anything but its unsafe
    /// key: a profile, a board layer, or another feature's `requires` or
    /// `corequires`; or an unsafe key's `selects` naming a feature without
    /// a marker for that key.
    pub const E_UNSAFE_DIRECT: &str = "E-UNSAFE-DIRECT";
    /// A feature's `plugin` that cannot drive it: a name that is not a
    /// plugin name, a plugin that the feature's own vendor (root or
    /// member) does not declare or whose plugin.toml does not parse, a
    /// plugin without a plan, configure or embed hook, one that has no
    /// plan hook and no key that selects the feature with a value other
    /// than its default, or no embed hook for a feature with `generated`;
    /// `generated` without `plugin`; `plugin` beside `[unsafe]`.
    pub const E_PLUGIN_REF: &str = "E-PLUGIN-REF";
    /// A profile or a board layer names a feature whose manifest names a
    /// plugin: only that plugin selects it.
    pub const E_PLUGIN_DIRECT: &str = "E-PLUGIN-DIRECT";
    /// `lunar check --all` `index`: a vendor's locked tag commit and the
    /// cached indexes disagree.
    pub const E_VENDOR_INDEX: &str = "E-VENDOR-INDEX";
    /// `lunar check --all` `index`: a cached index yanks a vendor's tag.
    pub const W_VENDOR_YANKED: &str = "W-VENDOR-YANKED";
    /// The final `.config` and the unsafe keys disagree about
    /// `CONFIG_MODULE_FORCE_LOAD`: set without a key that has the effect
    /// `module_versions_ignored`, or such a key on without it.
    pub const E_UNSAFE_CONFIG: &str = "E-UNSAFE-CONFIG";
    /// Rust extern crate names, a Rust table without Rust objects,
    /// per-file C flags applied to Rust sources, or a rule of the Rust
    /// source scan, such as a kernel crate path in a feature.
    pub const E_RUST: &str = "E-RUST";
    /// The `[ext]` section of a manifest: unknown keys, wrong types, a size
    /// outside 1 to 256, an alignment that is not a power of two from 1 to
    /// 64, a missing `core/ext` in `requires`, callbacks without builtin-only
    /// support, a declaration by `core/ext` itself or by a contributor.
    pub const E_EXT: &str = "E-EXT";
    /// Invalid symbol prefix, or a prefix check on Rust objects or parts.
    pub const E_PREFIX: &str = "E-PREFIX";
    /// Cross-feature restricted vendor hook capacity: at most two sites,
    /// both with explicit NULL C data. Includes C and Rust registrations;
    /// same-feature repeats are left to W-RVH.
    pub const E_RVH: &str = "E-RVH";
    /// A source names another feature's `CONFIG_<prefix>*` symbol (the
    /// Kconfig prefix of a vendor of the repository), and
    /// neither feature lists the other in a relation (the other feature's
    /// `requires` naming this one counts).
    pub const E_SRC_CFGREF: &str = "E-SRC-CFGREF";
    /// A feature names a feature of a vendor that its own vendor does not
    /// require (an OEM is a member vendor): a relation, a Kconfig symbol, an
    /// exported symbol, an installed header or a `<lunar/<seg>/...>` header
    /// of that vendor.
    pub const E_OEM_LEAK: &str = "E-OEM-LEAK";
    /// The legacy export list of `rust/lunar`: a `LUNAR_SYMBOL_GET_ALLOW` or
    /// `LUNAR_LATE_SYMBOL_LEGACY` listing of the sources that `[abi]
    /// legacy_symbol_get` does not declare, a declaration without a listing,
    /// a malformed entry or listing, or the list's section or entry names
    /// written outside `rust/lunar`'s header and patches.
    pub const E_LEGACY_GET: &str = "E-LEGACY-GET";
    /// A `[boot] cmdline` requirement the merged command line of a device
    /// does not meet.
    pub const E_BOOT_CMDLINE: &str = "E-BOOT-CMDLINE";
    /// A `[boot] dt_compatible` requirement that the device trees of a
    /// stock snapshot do not meet.
    pub const E_BOOT_DT: &str = "E-BOOT-DT";
    /// A feature selected for a device whose stock kernel branch or OS
    /// version `[boot] stock_branches` or `stock_os` does not list.
    pub const E_BOOT_STOCK: &str = "E-BOOT-STOCK";
    /// A run-time parameter: `[params]` against the sources' declarations,
    /// a value a layer gives against `[params]`, a manifest still writing
    /// `[abi] module_param`.
    pub const E_PARAM: &str = "E-PARAM";
    /// The object glue of a feature cannot be derived from its Rust sources
    /// and C headers: a declaration it needs is missing, declared twice
    /// differently or together with other names, or not of the needed form.
    pub const E_DECL: &str = "E-DECL";
    /// A `[stock] uses` module the stock snapshot does not have, or one
    /// the feature also replaces.
    pub const E_STOCK_PROVIDER: &str = "E-STOCK-PROVIDER";
    /// A module feature's `[stock] uses` module whose symbol versions no
    /// earlier module of the build and no stock module set on the build's
    /// branch gives, or a symbol of the built module that the kernel, the
    /// modules of the build and the providers do not export with the CRC
    /// the module was built against. Checked by a build.
    pub const E_STOCK_SYMBOL: &str = "E-STOCK-SYMBOL";
    /// With `delivery = "boot-only"`, a module a selected feature replaces
    /// that the stock vendor_boot or vendor_dlkm has, that the kernel
    /// blocklist does not name and that the feature does not build under
    /// the same name: the stock module stays on the phone and loads.
    pub const E_BOOT_BLOCKLIST: &str = "E-BOOT-BLOCKLIST";
    /// A feature of a profile without `device` whose `[boot] cmdline`
    /// requires `android_arch_task_struct_size`, while the profile neither
    /// selects the feature that provides `task_vendor_area` built in nor
    /// gives the parameter a value that meets the requirement in its
    /// `cmdline`.
    pub const E_BOOT_TASK_AREA: &str = "E-BOOT-TASK-AREA";
    /// An OF, I2C or SPI alias of a built module that `[boot] binds` does
    /// not list. Checked by the KMI check of a build.
    pub const E_BIND: &str = "E-BIND";
    /// A feature under the `hw/` directory of its vendor without `[boot]
    /// binds`, or one outside writing it.
    pub const E_HW_BINDS: &str = "E-HW-BINDS";
    /// A driver under the `hw/` directory of its vendor enabled by an OEM,
    /// OEM OS version or profile layer instead of a device or SoC layer.
    pub const E_HW_LAYER: &str = "E-HW-LAYER";
    /// A selected feature's final requested enable value is n.
    pub const W_OFF: &str = "W-OFF";
    /// A handwritten dependency names another feature's enable symbol
    /// without declaring that feature in `requires`, `optional` or `corequires`.
    pub const W_DEP: &str = "W-DEP";
    /// A handwritten `depends` repeats the enable symbol of a `requires`
    /// target, which lunar already adds.
    pub const W_DEP_DUP: &str = "W-DEP-DUP";
    /// A header of another feature reached by a relative `#include` path or
    /// an `include_dirs` entry, or an installed header (`#include <...>`,
    /// `lunar::export_headers!`) used without a relation to its provider.
    pub const W_HDR_XFEAT: &str = "W-HDR-XFEAT";
    /// Rust declares another feature's exported symbol in an `extern "C"`
    /// block, or a feature builds its own `symbol_get`.
    pub const W_RUST_XFEAT: &str = "W-RUST-XFEAT";
    /// A top-level item of a feature's Rust source that comes after an item
    /// it must precede, as the Rust runtime's plugin reports it ([`crate::kmi::scan`]).
    pub const W_RUST_ORDER: &str = "W-RUST-ORDER";
    /// A name local to a feature that starts with `lunar_`
    /// ([`crate::kmi::scan`]).
    pub const W_LUNAR_PREFIX: &str = "W-LUNAR-PREFIX";
    /// A file of a Rust feature that breaks the feature directory template, as
    /// the Rust runtime's plugin reports it.
    pub const W_FILE_LAYOUT: &str = "W-FILE-LAYOUT";
    /// A `#[lunar::export]`, `#[lunar::hook]` or `#[lunar::c_fn]` function not
    /// named as lunar derives it, as the Rust runtime's plugin reports it.
    pub const W_ENTRY_NAME: &str = "W-ENTRY-NAME";
    /// A `.c` file that no object uses and `not_built` does not list.
    pub const W_SRC: &str = "W-SRC";
    /// A sub-option with a `title` but no `description`.
    pub const W_DESC: &str = "W-DESC";
    /// `select` of a kernel symbol that has dependencies.
    pub const W_SELECT: &str = "W-SELECT";
    /// `depends.expr` is used (a note, not a warning).
    pub const W_EXPR: &str = "W-EXPR";
    /// The sources create an interface of a kind that neither the golden
    /// `abi/surface.txt` nor the hand-written `[abi]` list declares.
    pub const W_ABI: &str = "W-ABI";
    /// A restricted vendor hook registered twice in one feature, or used by
    /// more than two features of the repository.
    pub const W_RVH: &str = "W-RVH";
    /// A source file without an SPDX header.
    pub const W_SPDX: &str = "W-SPDX";
    /// An exemption or budget entry (`allow/*.toml`)
    /// that breaks the entry format: a missing or unknown field, an unknown
    /// `check`, a wildcard `item`, a bad date, a date past the expiry limit,
    /// a permanent entry without `permanent_reason` or `reviewed`, a scope
    /// outside its vendor, or a duplicate.
    pub const E_ALLOW_SCHEMA: &str = "E-ALLOW-SCHEMA";
    /// An exemption whose `expires` date has passed.
    pub const W_ALLOW_EXPIRED: &str = "W-ALLOW-EXPIRED";
    /// An exemption that matches nothing: its scope no longer exists, or
    /// the check it exempts no longer finds what it names.
    pub const W_ALLOW_UNUSED: &str = "W-ALLOW-UNUSED";
    /// A permanent exemption reviewed before `lunar.toml [allow]
    /// review_after`.
    pub const W_ALLOW_REVIEW: &str = "W-ALLOW-REVIEW";
    /// An exemption that expires within 30 days (summary only).
    pub const N_ALLOW_EXPIRING: &str = "N-ALLOW-EXPIRING";
    /// A count above its budget, or an unsafe count that differs from it.
    pub const E_BUDGET: &str = "E-BUDGET";
    /// A raw binding count below its budget: the budget must shrink to the count.
    pub const W_BUDGET_SLACK: &str = "W-BUDGET-SLACK";
    /// A Rust source names a C type of Rust's own `core::ffi` instead of
    /// the kernel's (`lunar::ffi`).
    pub const W_CORE_FFI: &str = "W-CORE-FFI";
    /// A format check script of `lunar check --all` found sources that are
    /// not formatted.
    pub const W_FMT: &str = "W-FMT";
    /// A key of a feature's definition written with the value lunar derives
    /// from the sources, the directory or another key, or with its default.
    pub const W_REDUNDANT: &str = "W-REDUNDANT";
    /// A key of a feature's definition written with another value than the
    /// one lunar derives, where only the derived value is allowed.
    pub const E_DERIVED: &str = "E-DERIVED";
    /// An inactive relation target is supplied by its stock replacement modules.
    pub const N_STOCK: &str = "N-STOCK";
    /// A feature, or part of one, cannot be used because a relation target
    /// belongs to an optional vendor that the project does not load.
    pub const N_OFF: &str = "N-OFF";
    /// A vendor's `misc/` holds more than five features.
    pub const N_MISC_CROWDED: &str = "N-MISC-CROWDED";
    /// A device ID `[boot] binds` lists that the built module carries no
    /// alias for: the device loads the module only from a load list.
    pub const N_BIND: &str = "N-BIND";
    /// Kernel symbols were not checked: no local tree of the target source.
    pub const N_UNCHECKED: &str = "N-UNCHECKED";
    /// `lunar.lock` has no `[lunar]` table, so any lunar runs the project
    /// with its own defaults (`lunar lock --tool` pins one).
    pub const N_TOOL_PIN: &str = "N-TOOL-PIN";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warning,
    Note,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warning => "warning",
            Level::Note => "note",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub code: &'static str,
    /// The level after the adjustments ([`levels::verdict`]); a problem
    /// that `--allow` hides is a note here, and the commands that report
    /// leave it out ([`levels::hidden`]).
    pub level: Level,
    /// The class of `code` ([`CODE_TABLE`]).
    pub class: Class,
    /// A lint lowered to a warning by `--warn`, `LUNAR_WARN` or `[lints]`.
    pub downgraded: bool,
    /// The ID of the feature the problem belongs to; `None` for a problem of
    /// the repository as a whole (for example a `subsystem.toml` at the root).
    #[serde(skip)]
    pub feature: Option<String>,
    /// The file, relative to its vendor or project repository root.
    pub file: String,
    /// The 1-based line in `file`, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The 1-based column in `line` where the problem starts, when known
    /// (for the source line that the terminal output quotes).
    #[serde(skip)]
    pub column: Option<usize>,
    pub message: String,
}

impl Problem {
    /// A problem with code `code`, at the level its class and the
    /// adjustments give it.
    pub fn new(
        code: &'static str,
        feature: Option<&str>,
        file: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let verdict = levels::verdict(code);
        Self {
            code,
            level: verdict.level.unwrap_or(Level::Note),
            class: verdict.class,
            downgraded: verdict.downgraded.is_some(),
            feature: feature.map(str::to_string),
            file: file.into(),
            line: None,
            column: None,
            message: message.into(),
        }
    }

    pub fn at_line(mut self, line: Option<usize>) -> Self {
        self.line = line;
        self
    }

    pub fn at_column(mut self, column: Option<usize>) -> Self {
        self.column = column;
        self
    }

    pub fn is_error(&self) -> bool {
        self.level == Level::Error
    }
}

/// `<code> <level> <file>[:<line>] <message>`, the one-line form of
/// `lunar vendor check`.
impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.code, self.level, self.file)?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        write!(f, " {}", self.message)
    }
}

/// The level of a formatted problem in a plan's or a merge's `warnings`
/// list: the word after the code (`<code> <level> ...`), which the problem
/// was formatted with. Unstructured warnings, such as alias notices, and a
/// code without a level word keep the level of the code's class, else
/// warning.
pub fn diagnostic_level(message: &str) -> Level {
    let mut fields = message.split_whitespace();
    let code = fields.next().unwrap_or_default().trim_end_matches(':');
    match fields.next() {
        Some("error") => return Level::Error,
        Some("warning") => return Level::Warning,
        Some("note") => return Level::Note,
        _ => {}
    }
    match class_of(code) {
        Some(_) => levels::verdict(code).level.unwrap_or(Level::Note),
        None => Level::Warning,
    }
}

/// The 1-based column of byte offset `offset` in `text`, counted in
/// characters.
pub fn column_of(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    let start = text[..end].rfind('\n').map_or(0, |i| i + 1);
    text[start..end].chars().count() + 1
}

/// The 1-based line of byte offset `offset` in `text`.
pub fn line_of(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    text.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_render_on_one_line_and_serialize_without_the_feature() {
        let problem = Problem::new(
            codes::E_PARSE,
            Some("core/info"),
            "core/info/manifest.toml",
            "bad",
        )
        .at_line(Some(3));
        assert_eq!(
            problem.to_string(),
            "E-PARSE error core/info/manifest.toml:3 bad"
        );
        assert_eq!(
            serde_json::to_string(&problem).unwrap(),
            r#"{"code":"E-PARSE","level":"error","class":"error","downgraded":false,"file":"core/info/manifest.toml","line":3,"message":"bad"}"#
        );
        let plain = Problem::new(codes::N_STOCK, None, "x", "y");
        assert_eq!(plain.to_string(), "N-STOCK note x y");
        assert!(!plain.is_error());
        assert_eq!(line_of("a\nb\nc", 2), 2);
        assert_eq!(line_of("a", 99), 1);
        assert_eq!(column_of("ab\ncd", 4), 2);
        assert_eq!(column_of("é=1", 2), 2);
    }

    #[test]
    fn a_lint_is_an_error_until_it_is_lowered() {
        let lint = Problem::new(codes::W_DEP, None, "x", "y");
        assert_eq!((lint.class, lint.level), (Class::Lint, Level::Error));
        assert_eq!(lint.to_string(), "W-DEP error x y");
        assert_eq!(diagnostic_level("W-DEP warning x y"), Level::Warning);
        assert_eq!(diagnostic_level("E-PARAM f: no level word"), Level::Error);
        assert_eq!(
            diagnostic_level("profiles/p.toml: an alias"),
            Level::Warning
        );
    }

    #[test]
    fn every_code_has_one_class() {
        let mut seen = std::collections::BTreeSet::new();
        for info in CODE_TABLE {
            assert!(seen.insert(info.code), "{} twice", info.code);
            // A check code's first letter agrees with its class.
            let letter = match info.class {
                Class::Error => "E-",
                Class::Lint | Class::Warning => "W-",
                Class::Note => "N-",
            };
            if info.code.contains('-') && !info.code.contains('.') {
                assert!(
                    info.code.starts_with(letter)
                        // Unordered patch overlaps warn by default.
                        || (info.code == "E-PATCH-OVERLAP" && info.class == Class::Warning),
                    "{} is {:?}",
                    info.code,
                    info.class
                );
            }
        }
    }

    #[test]
    fn bindgen_runs_for_rust_sources_with_ffi_bindings_h_in_the_code_table() {
        let summary = code_info(codes::E_BINDGEN).unwrap().summary;
        assert!(
            summary.contains("one with Rust sources and `ffi/bindings.h`"),
            "{summary}"
        );
    }

    /// The rows of the code table of `docs/<language>/spec/errors.md`: code and class.
    fn documented(file: &str) -> Vec<(String, String)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs")
            .join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        text.lines()
            .filter_map(|line| {
                let mut cells = line.strip_prefix("| `")?.split(" | ");
                let code = cells.next()?.strip_suffix('`')?;
                let class = cells.next()?.trim();
                Some((code.to_string(), class.to_string()))
            })
            .collect()
    }

    #[test]
    fn the_code_table_and_errors_md_agree() {
        for file in ["en/spec/errors.md", "zh-CN/spec/errors.md"] {
            let rows = documented(file);
            let mut seen = std::collections::BTreeSet::new();
            for (code, class) in &rows {
                assert!(seen.insert(code.clone()), "{file}: {code} twice");
                match code_info(code) {
                    Some(info) => assert_eq!(class, info.class.as_str(), "{file}: {code}"),
                    None => assert_eq!(class, "command", "{file}: {code} is not in CODE_TABLE"),
                }
            }
            for info in CODE_TABLE {
                assert!(
                    seen.contains(info.code),
                    "{file} has no row for {}",
                    info.code
                );
            }
        }
    }

    #[test]
    fn every_code_constant_is_in_the_table() {
        for source in [include_str!("problem.rs"), include_str!("preflight.rs")] {
            for line in source.lines() {
                let Some(rest) = line.trim().strip_prefix("pub const ") else {
                    continue;
                };
                let Some((_, value)) = rest.split_once(": &str = \"") else {
                    continue;
                };
                let code = value.trim_end_matches("\";");
                let check =
                    code.starts_with("E-") || code.starts_with("W-") || code.starts_with("N-");
                if check {
                    assert!(code_info(code).is_some(), "{code} is not in CODE_TABLE");
                }
            }
        }
    }
}
