// SPDX-License-Identifier: Apache-2.0
//! Exemptions, budgets and skip lists in one entry format.
//!
//! Every check that lets something through on purpose reads its entries
//! from `allow/*.toml`: the project's `allow/` and each vendor's
//! `allow/` (the root vendor's and every member's). An entry names the check
//! it exempts, the scope (a feature ID or a path), the exact item, a reason
//! and an expiry date, or `never` with the external constraint that makes it
//! permanent and the date it was last reviewed:
//!
//! ```toml
//! allow = [
//!   {
//!     check = "protected-exports",
//!     expires = "never",
//!     item = "remove_protected_exports",
//!     permanent_reason = "...",
//!     reason = "...",
//!     reviewed = "2026-11-21",
//!     scope = "lunar.toml",
//!   },
//! ]
//! ```
//!
//! An `allow` entry lets one finding through; a `budget` entry sets a count (`value`,
//! or `items` for one count per file); a `pin` entry records exact KMI values that a
//! vendor approves for one of its features (`items`: a CRC, a C data export or the size
//! of a by-value aggregate per name). This module parses and validates the
//! entries, reports expired, unused and overdue ones, and summarizes them for
//! `lunar check --all` and `lunar allow list`. The checks that consume
//! entries are listed in [`CHECKS`]; an entry for any other check is an
//! error, so an entry never silently does nothing.

pub mod diff;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use lunar_style::files::Glob;
use serde::{Deserialize, Serialize, Serializer};
use toml::Spanned;

use crate::build::facts;
use crate::build::index::VendorIndex;
use crate::build::problem::{Problem, codes};
use crate::build::vendor;
use crate::config::Project;
use crate::infra::home::Home;
use crate::kmi::scan::Scanned;
use crate::source::version::Date;

/// The directory that holds the entry files, in the project and in
/// every vendor directory.
pub const ALLOW_DIR: &str = "allow";
/// A dated entry expires at most this many months after the day it is
/// checked, so extending one takes a new change every half year.
pub const MAX_MONTHS: u32 = 6;
/// Entries that expire within this many days are listed as expiring.
pub const EXPIRING_DAYS: i64 = 30;
/// The value of `expires` for a permanent entry.
pub const NEVER: &str = "never";

/// An `allow`, a `budget` or a `pin` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Allow,
    Budget,
    Pin,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Allow => "allow",
            Kind::Budget => "budget",
            Kind::Pin => "pin",
        }
    }
}

/// Where the entries of a check live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The project's `allow/` (the directory of `lunar.toml`).
    Build,
    /// A vendor's `allow/`: the root vendor's or a member's.
    Vendor,
    /// Either: the project's for its own files, a vendor's for the vendor's.
    Either,
}

/// What `scope` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRule {
    /// A path relative to the repository root; a glob when `glob` is set.
    Path { glob: bool },
    /// A feature ID of the vendor that holds the entry.
    Feature,
}

/// Whether `item` is required, optional or not allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemRule {
    Required,
    Optional,
    Forbidden,
}

/// What `expires` may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryRule {
    /// A date or `never`.
    Any,
    /// Only `never`: the entry records an external constraint, such as
    /// imported upstream code.
    Never,
    /// Only a date: what the entry exempts is still to be fixed.
    Dated,
    /// A date when the entry has no `item` (the whole scope is still to be
    /// fixed); either with an item.
    DatedWithoutItem,
}

/// What a budget entry counts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetRule {
    /// Not a budget check.
    None,
    /// One `value` for the whole scope.
    Value,
    /// `items`: one count per file.
    Items,
}

/// What the `items` of a pin entry hold, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinRule {
    /// Not a pin check.
    None,
    /// Export name -> its CRC, `0x` and eight lowercase hex digits.
    Crc,
    /// Symbol name -> `{ source, size, crc }` of a C data export.
    CData,
    /// Struct tag -> its size in bytes.
    Size,
}

/// A check that reads entries.
#[derive(Debug, Clone, Copy)]
pub struct Check {
    pub name: &'static str,
    pub kind: Kind,
    pub owner: Owner,
    pub scope: ScopeRule,
    pub item: ItemRule,
    /// The only `scope` values the check knows; `None`: any scope that
    /// [`ScopeRule`] accepts.
    pub scopes: Option<&'static [&'static str]>,
    /// Whether the only scope the check knows is the feature that provides
    /// the Rust runtime ([`ProviderScope`]).
    pub provider_only: bool,
    /// The only `item` values the check knows; `None`: any exact item.
    pub items: Option<&'static [&'static str]>,
    pub budget: BudgetRule,
    pub pin: PinRule,
    pub expiry: ExpiryRule,
}

/// What the checks that know only the provider of the Rust runtime
/// ([`Check::provider_only`]) can tell of it where entries are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderScope<'a> {
    /// Nothing: no vendor index was read, or its runtime cannot be read,
    /// which the readers of the runtime report. Such scopes are not judged.
    Unknown,
    /// The vendor index was read and no feature provides rust_runtime: no
    /// scope is valid.
    None,
    /// The ID of the feature that provides rust_runtime: the only valid
    /// scope.
    Is(&'a str),
}

impl<'a> ProviderScope<'a> {
    /// The scope of the runtime `runtime` of a vendor index that was read
    /// (`None`: no feature provides rust_runtime).
    pub fn of_runtime(runtime: Option<&'a crate::build::rust_runtime::Runtime>) -> Self {
        match runtime {
            Some(runtime) => ProviderScope::Is(&runtime.feature),
            None => ProviderScope::None,
        }
    }

    /// The scope of the runtime of `index`: unknown when a feature
    /// provides rust_runtime but the index could not read its declaration.
    pub fn of_index(index: &'a VendorIndex) -> Self {
        let declared = index
            .providers
            .get(&crate::build::capability::Capability::RustRuntime)
            .is_some_and(|ids| !ids.is_empty());
        match &index.runtime {
            Some(runtime) => ProviderScope::Is(&runtime.feature),
            None if declared => ProviderScope::Unknown,
            None => ProviderScope::None,
        }
    }
}

/// The checks that read entries. A check joins this list together with the
/// code that consumes its entries and reports the unused ones.
pub const CHECKS: &[Check] = &[
    Check {
        // `lunar.toml [policy] remove_protected_exports = true` lets vendor
        // modules export symbols that GKI protects.
        name: "protected-exports",
        kind: Kind::Allow,
        owner: Owner::Build,
        scope: ScopeRule::Path { glob: false },
        item: ItemRule::Required,
        scopes: Some(&["lunar.toml"]),
        provider_only: false,
        items: Some(&["remove_protected_exports"]),
        budget: BudgetRule::None,
        pin: PinRule::None,
        expiry: ExpiryRule::Any,
    },
    Check {
        // Source-level unsafe count of a Rust feature, one budget per file
        // (`crate::kmi::unsafe_source`).
        name: UNSAFE,
        kind: Kind::Budget,
        owner: Owner::Vendor,
        scope: ScopeRule::Feature,
        item: ItemRule::Forbidden,
        scopes: None,
        provider_only: false,
        items: None,
        budget: BudgetRule::Items,
        pin: PinRule::None,
        expiry: ExpiryRule::Any,
    },
    Check {
        // The inline-body rule for the lunar macros
        // (`crate::kmi::scan`), skipped for the whole feature.
        name: MACRO_STYLE,
        kind: Kind::Allow,
        owner: Owner::Vendor,
        scope: ScopeRule::Feature,
        item: ItemRule::Forbidden,
        scopes: None,
        provider_only: false,
        items: None,
        budget: BudgetRule::None,
        pin: PinRule::None,
        expiry: ExpiryRule::Any,
    },
    Check {
        // `lunar::raw` and `lunar::bindings` outside a feature's FFI boundaries, one count
        // per file that only goes down (`crate::kmi::kernel_imports`). Kernel crate paths in a
        // feature take no entries: they are always `E-RUST`.
        name: RAW_OUTSIDE_FFI,
        kind: Kind::Budget,
        owner: Owner::Vendor,
        scope: ScopeRule::Feature,
        item: ItemRule::Forbidden,
        scopes: None,
        provider_only: false,
        items: None,
        budget: BudgetRule::Items,
        pin: PinRule::None,
        expiry: ExpiryRule::Dated,
    },
    Check {
        // A kernel item in the public interface of the lunar crate: a re-export, or a kernel
        // type in a signature until lunar replaces it.
        name: LUNAR_KERNEL_API,
        kind: Kind::Allow,
        owner: Owner::Vendor,
        scope: ScopeRule::Feature,
        item: ItemRule::Required,
        scopes: None,
        provider_only: true,
        items: None,
        budget: BudgetRule::None,
        pin: PinRule::None,
        expiry: ExpiryRule::Any,
    },
    Check {
        // The stock CRC that a native export of the feature keeps (`#[crc_pin]`), checked
        // against the committed baseline and the final symbol versions
        // (`crate::kmi::export_gate`).
        name: CRC_PIN,
        ..pin_check(PinRule::Crc)
    },
    Check {
        // A C data object that a native-export feature defines (in C) or declares (with a
        // pinned `lunar::export_var!` entry) and exports with its stock CRC, beside the
        // native function exports (`crate::kmi::export_gate`).
        name: C_DATA_EXPORT,
        ..pin_check(PinRule::CData)
    },
    Check {
        // A struct that a Rust bridge of the feature takes or returns by value in a direct
        // call, with its size on both sides (`crate::kmi::signature`).
        name: BY_VALUE_AGGREGATE,
        ..pin_check(PinRule::Size)
    },
    // The format checks of the vendor's `scripts/fmt.sh` (`scripts/format/check.py`). Each
    // takes a path or a glob; the scope `**` alone names every file of the vendor that holds the
    // entry. Here an entry is unused when its scope matches no file; check.py reports an entry
    // whose files all pass, or whose checkpatch type no longer occurs.
    Check {
        // Code imported from upstream or a vendor, kept as it is there: no format check reads
        // it, and W-SPDX does not ask it for a license line.
        name: IMPORTED,
        ..path_check(ItemRule::Forbidden, ExpiryRule::Never)
    },
    Check {
        // Files that no format check reads for another lasting reason: negative test
        // fixtures, verbatim copies of kernel files.
        name: "fmt:all",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Never)
    },
    Check {
        // Without an item: files that checkpatch does not read until they are cleaned up.
        // With an item: a checkpatch type that is not reported in the scope.
        name: "fmt:checkpatch",
        ..path_check(ItemRule::Optional, ExpiryRule::DatedWithoutItem)
    },
    Check {
        name: "fmt:clang-format",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        name: "fmt:rustfmt",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        name: "fmt:toml",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        name: "fmt:header-stub",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        name: "fmt:c-extern",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        name: "fmt:include-path",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        name: "fmt:include-guard",
        ..path_check(ItemRule::Forbidden, ExpiryRule::Dated)
    },
    Check {
        // Markdown that may be written in Chinese only; in the project too
        // (scripts/check-doc-lang.py).
        name: "fmt:doc-lang",
        owner: Owner::Either,
        ..path_check(ItemRule::Forbidden, ExpiryRule::Never)
    },
];

/// A vendor `pin` check of one feature.
const fn pin_check(pin: PinRule) -> Check {
    Check {
        name: "",
        kind: Kind::Pin,
        owner: Owner::Vendor,
        scope: ScopeRule::Feature,
        item: ItemRule::Forbidden,
        scopes: None,
        provider_only: false,
        items: None,
        budget: BudgetRule::None,
        pin,
        expiry: ExpiryRule::Any,
    }
}

/// A vendor `allow` check that takes a path or a glob as its scope.
const fn path_check(item: ItemRule, expiry: ExpiryRule) -> Check {
    Check {
        name: "",
        kind: Kind::Allow,
        owner: Owner::Vendor,
        scope: ScopeRule::Path { glob: true },
        item,
        scopes: None,
        provider_only: false,
        items: None,
        budget: BudgetRule::None,
        pin: PinRule::None,
        expiry,
    }
}

/// The check name of the unsafe budgets.
pub const UNSAFE: &str = "unsafe";
/// The check name of the macro style exemptions.
pub const MACRO_STYLE: &str = "macro-style";
/// The check name of the raw binding budgets outside `ffi/`.
pub const RAW_OUTSIDE_FFI: &str = "raw-outside-ffi";
/// The check name of the kernel items in the lunar crate's public interface.
pub const LUNAR_KERNEL_API: &str = "lunar-kernel-api";
/// The check name of imported code.
pub const IMPORTED: &str = "imported";
/// The CRC pins of a feature's native exports.
pub const CRC_PIN: &str = "crc-pin";
/// The C data exports of a native-export feature.
pub const C_DATA_EXPORT: &str = "c-data-export";
/// The structs a feature's Rust bridges pass by value.
pub const BY_VALUE_AGGREGATE: &str = "by-value-aggregate";
/// The entry file of the format checks: `imported` and the `fmt:*` checks are
/// read from it alone, by the format scripts as well as here.
pub const FORMAT_FILE: &str = "format.toml";
/// The scope that names every file of the vendor (or repository) that holds
/// the entry.
pub const ALL_FILES: &str = "**";

/// The check named `name`.
pub fn check(name: &str) -> Option<&'static Check> {
    CHECKS.iter().find(|c| c.name == name)
}

/// `expires`: a date or `never`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    On(Date),
    Never,
}

impl Serialize for Expiry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Expiry::On(date) => date.serialize(serializer),
            Expiry::Never => serializer.serialize_str(NEVER),
        }
    }
}

/// One validated entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub kind: Kind,
    pub check: String,
    pub scope: String,
    pub item: Option<String>,
    pub reason: String,
    pub expires: Expiry,
    pub permanent_reason: Option<String>,
    pub reviewed: Option<Date>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub items: BTreeMap<String, u64>,
    /// The `items` of a pin entry.
    #[serde(rename = "items", skip_serializing_if = "Option::is_none")]
    pub pins: Option<PinItems>,
    /// The vendor whose `allow/` holds the entry; `None`: the build
    /// repository.
    pub vendor: Option<String>,
    /// The entry file, relative to its repository root.
    pub file: String,
    pub line: Option<usize>,
    /// Which of `reason` and `permanent_reason` were left out and are the standard
    /// sentences of an `unsafe` budget of a feature with an FFI boundary ([`FFI_REASON`],
    /// [`FFI_PERMANENT_REASON`]).
    #[serde(skip)]
    pub standard_reasons: StandardReasons,
}

/// The reasons that an `unsafe` budget entry leaves out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StandardReasons {
    pub reason: bool,
    pub permanent_reason: bool,
}

impl StandardReasons {
    /// Whether the entry leaves out either reason.
    pub fn any(self) -> bool {
        self.reason || self.permanent_reason
    }
}

/// The `reason` of an `unsafe` budget entry that leaves it out: the standard sentence of a
/// feature that keeps its unsafe code in its FFI boundaries, the `ffi/` directories that hold a
/// `mod.rs`.
pub const FFI_REASON: &str = "unsafe code stays in the registered ffi/ files, the boundary to the C kernel interfaces; every file there has its own count, files with no unsafe code included";
/// The `permanent_reason` of a permanent `unsafe` budget entry that leaves it out.
pub const FFI_PERMANENT_REASON: &str =
    "the feature calls C kernel interfaces, which Rust reaches only through unsafe code";

impl Entry {
    pub fn is_permanent(&self) -> bool {
        self.expires == Expiry::Never
    }

    /// `<check> <scope>[ <item>]`, how messages name the entry.
    pub fn label(&self) -> String {
        match &self.item {
            Some(item) => format!("{} {} {item}", self.check, self.scope),
            None => format!("{} {}", self.check, self.scope),
        }
    }

    /// `<file>:<line>`, where the entry is written.
    pub fn place(&self) -> String {
        match self.line {
            Some(line) => format!("{}:{line}", self.file),
            None => self.file.clone(),
        }
    }

    /// Whether the entry still applies on `today`: it is permanent or its
    /// date has not passed. An expired entry exempts nothing; what it
    /// exempted is reported again, besides its `W-ALLOW-EXPIRED`.
    pub fn in_force(&self, today: Date) -> bool {
        !matches!(self.expires, Expiry::On(date) if date < today)
    }

    /// Days from `today` to `expires`; `None` for a permanent entry.
    pub fn days_left(&self, today: Date) -> Option<i64> {
        match self.expires {
            Expiry::On(date) => Some(date.to_days() - today.to_days()),
            Expiry::Never => None,
        }
    }

    /// The fields an entry shares with the facts of a manifest.
    pub fn fact(&self) -> Fact {
        Fact {
            reason: self.reason.clone(),
            expires: self.expires,
            permanent_reason: self.permanent_reason.clone(),
            reviewed: self.reviewed,
        }
    }

    pub(crate) fn problem(&self, code: &'static str, message: String) -> Problem {
        Problem::new(code, None, &self.file, message).at_line(self.line)
    }
}

/// The `items` of a pin entry, typed by its check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PinItems {
    /// `crc-pin`: export name -> CRC.
    Crc(BTreeMap<String, String>),
    /// `c-data-export`: symbol name -> the data object.
    CData(BTreeMap<String, CDataPin>),
    /// `by-value-aggregate`: struct tag -> bytes.
    Size(BTreeMap<String, u64>),
}

impl PinItems {
    /// The names the entry lists.
    pub fn names(&self) -> Vec<&str> {
        match self {
            PinItems::Crc(m) => m.keys().map(String::as_str).collect(),
            PinItems::CData(m) => m.keys().map(String::as_str).collect(),
            PinItems::Size(m) => m.keys().map(String::as_str).collect(),
        }
    }
}

/// One C data export of a `c-data-export` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CDataPin {
    /// The C source that defines it, relative to the feature directory.
    pub source: String,
    /// Its ELF size in bytes.
    pub size: u64,
    /// Its stock CRC.
    pub crc: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    allow: Vec<Spanned<RawEntry>>,
    #[serde(default)]
    budget: Vec<Spanned<RawEntry>>,
    #[serde(default)]
    pin: Vec<Spanned<RawEntry>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    check: String,
    scope: String,
    item: Option<String>,
    reason: Option<String>,
    expires: String,
    permanent_reason: Option<String>,
    reviewed: Option<String>,
    value: Option<u64>,
    items: Option<BTreeMap<String, toml::Value>>,
}

/// The 1-based line of byte `offset` in `text`.
fn line_of(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count() + 1
}

fn has_wildcard(value: &str) -> bool {
    value.contains(['*', '?', '[', ']'])
}

/// A relative, `/`-separated path with no empty, `.` or `..` component.
fn is_relative_path(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\\')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Parses the entry file `file` (relative to its repository root) with text
/// `text`, held by `vendor` (`None`: the project), where `provider` is what
/// is known of the Rust runtime's provider. Entries that break the format
/// are left out and reported as `E-ALLOW-SCHEMA`.
pub fn parse(
    text: &str,
    file: &str,
    vendor: Option<&str>,
    provider: ProviderScope<'_>,
    today: Date,
) -> (Vec<Entry>, Vec<Problem>) {
    let schema = |line: Option<usize>, message: String| {
        Problem::new(codes::E_ALLOW_SCHEMA, None, file, message).at_line(line)
    };
    let raw: RawFile = match toml::from_str(text) {
        Ok(raw) => raw,
        Err(err) => {
            let line = err.span().map(|span| line_of(text, span.start));
            return (Vec::new(), vec![schema(line, err.message().to_string())]);
        }
    };
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    let spanned = raw
        .allow
        .into_iter()
        .map(|e| (Kind::Allow, e))
        .chain(raw.budget.into_iter().map(|e| (Kind::Budget, e)))
        .chain(raw.pin.into_iter().map(|e| (Kind::Pin, e)));
    for (kind, spanned) in spanned {
        let line = Some(line_of(text, spanned.span().start));
        let raw = spanned.into_inner();
        match validate(kind, raw, file, vendor, provider, today) {
            Ok(mut entry) => {
                entry.file = file.to_string();
                entry.line = line;
                entries.push(entry);
            }
            Err(messages) => {
                problems.extend(messages.into_iter().map(|m| schema(line, m)));
            }
        }
    }
    (entries, problems)
}

/// The fields that every entry shares, and that the facts a feature records
/// with the same meaning carry too (`[kmi] crc_overrides` of a manifest, the QEMU
/// skip lists): why, until when, and for a permanent one
/// the external constraint and the day it was last reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub reason: String,
    pub expires: Expiry,
    pub permanent_reason: Option<String>,
    pub reviewed: Option<Date>,
}

/// Checks the shared fields as an entry's (the same messages) and returns
/// the fact, or the errors.
pub fn fact(
    reason: &str,
    expires: &str,
    permanent_reason: Option<&str>,
    reviewed: Option<&str>,
    today: Date,
) -> std::result::Result<Fact, Vec<String>> {
    let mut errors = Vec::new();
    let (parsed, reviewed) = fact_fields(
        reason,
        expires,
        permanent_reason,
        reviewed,
        today,
        &mut errors,
    );
    match (errors.is_empty(), parsed) {
        (true, Some(expires)) => Ok(Fact {
            reason: reason.to_string(),
            expires,
            permanent_reason: permanent_reason.map(str::to_string),
            reviewed,
        }),
        _ => Err(errors),
    }
}

/// `W-ALLOW-EXPIRED` and `W-ALLOW-REVIEW` of a fact named `label`, as code
/// and message.
pub fn fact_dates(
    label: &str,
    fact: &Fact,
    today: Date,
    review_after: Option<Date>,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    match fact.expires {
        Expiry::On(date) if date < today => out.push((
            codes::W_ALLOW_EXPIRED,
            format!(
                "{label}: expired on {date}; fix what it exempts and remove the entry, or extend it (at most {MAX_MONTHS} months)"
            ),
        )),
        Expiry::On(_) => {}
        Expiry::Never => {
            if let (Some(after), Some(reviewed)) = (review_after, fact.reviewed)
                && reviewed < after
            {
                out.push((
                    codes::W_ALLOW_REVIEW,
                    format!(
                        "{label}: permanent entry last reviewed {reviewed}, before review_after {after} in lunar.toml; check that the constraint still holds and set reviewed, or give the entry a date"
                    ),
                ));
            }
        }
    }
    out
}

fn fact_fields(
    reason: &str,
    expires: &str,
    permanent_reason: Option<&str>,
    reviewed: Option<&str>,
    today: Date,
    errors: &mut Vec<String>,
) -> (Option<Expiry>, Option<Date>) {
    if reason.trim().is_empty() {
        errors.push("reason must not be empty".to_string());
    }
    let parsed = if expires == NEVER {
        Some(Expiry::Never)
    } else {
        match expires.parse::<Date>() {
            Ok(date) => {
                let limit = today.add_months(MAX_MONTHS);
                if date > limit {
                    errors.push(format!(
                        "expires {date} is more than {MAX_MONTHS} months away (latest {limit})"
                    ));
                }
                Some(Expiry::On(date))
            }
            Err(_) => {
                errors.push(format!(
                    "expires {expires:?} must be YYYY-MM-DD or {NEVER:?}"
                ));
                None
            }
        }
    };
    let reviewed_date = match reviewed.map(str::parse::<Date>) {
        None => None,
        Some(Ok(date)) => {
            // One day of slack for time zones ahead of UTC.
            if date > today.add_days(1) {
                errors.push(format!("reviewed {date} is in the future"));
            }
            Some(date)
        }
        Some(Err(err)) => {
            errors.push(format!("reviewed: {err}"));
            None
        }
    };
    match parsed {
        Some(Expiry::Never) => {
            if permanent_reason.is_none_or(|r| r.trim().is_empty()) {
                errors.push(format!(
                    "a permanent entry (expires = {NEVER:?}) needs permanent_reason: the external constraint that keeps it"
                ));
            }
            if reviewed.is_none() {
                errors.push(format!(
                    "a permanent entry (expires = {NEVER:?}) needs reviewed = \"YYYY-MM-DD\""
                ));
            }
        }
        Some(Expiry::On(_)) if permanent_reason.is_some() || reviewed.is_some() => {
            errors.push(format!(
                "permanent_reason and reviewed belong to permanent entries (expires = {NEVER:?}) only"
            ));
        }
        Some(Expiry::On(_)) | None => {}
    }
    (parsed, reviewed_date)
}

/// Whether `check` is read by the format scripts, which read only
/// [`FORMAT_FILE`].
fn is_format_check(check: &str) -> bool {
    check == IMPORTED || check.starts_with("fmt:")
}

fn validate(
    kind: Kind,
    mut raw: RawEntry,
    file: &str,
    vendor: Option<&str>,
    provider: ProviderScope<'_>,
    today: Date,
) -> std::result::Result<Entry, Vec<String>> {
    let mut errors = Vec::new();
    // An unsafe budget may leave its reasons out: the standard sentences of a feature with an
    // FFI boundary apply, which the check of the entry's feature holds against its boundaries.
    let unsafe_budget = raw.check == UNSAFE && kind == Kind::Budget;
    let mut standard_reasons = StandardReasons::default();
    if unsafe_budget && raw.reason.is_none() {
        raw.reason = Some(FFI_REASON.to_string());
        standard_reasons.reason = true;
    }
    if unsafe_budget && raw.expires == NEVER && raw.permanent_reason.is_none() {
        raw.permanent_reason = Some(FFI_PERMANENT_REASON.to_string());
        standard_reasons.permanent_reason = true;
    }
    let Some(reason) = raw.reason.clone() else {
        errors.push("missing field `reason`".to_string());
        return Err(errors);
    };
    let table = kind.as_str();
    let known = check(&raw.check);
    match known {
        None => errors.push(format!(
            "{table} entry: check {:?} is not a check that reads entries (known: {})",
            raw.check,
            CHECKS.iter().map(|c| c.name).collect::<Vec<_>>().join(", ")
        )),
        Some(known) => {
            if known.kind != kind {
                errors.push(format!(
                    "check {:?} takes {} entries, not {table} entries",
                    known.name,
                    known.kind.as_str()
                ));
            }
            match (known.owner, vendor) {
                (Owner::Either, _) => {}
                (Owner::Build, Some(_)) => errors.push(format!(
                    "check {:?} belongs in the project's {ALLOW_DIR}/, not a vendor's",
                    known.name
                )),
                (Owner::Vendor, None) => errors.push(format!(
                    "check {:?} belongs in a vendor's {ALLOW_DIR}/, not the project's",
                    known.name
                )),
                _ => {}
            }
            let name = file.rsplit('/').next().unwrap_or(file);
            if is_format_check(known.name) && name != FORMAT_FILE {
                errors.push(format!(
                    "check {:?} belongs in {ALLOW_DIR}/{FORMAT_FILE}, the only entry file the \
                     format scripts read, not in {file}",
                    known.name
                ));
            }
            match known.scope {
                ScopeRule::Path { glob } => {
                    if !is_relative_path(&raw.scope) {
                        errors.push(format!(
                            "scope {:?} must be a path relative to the repository root",
                            raw.scope
                        ));
                    } else if has_wildcard(&raw.scope) && !glob {
                        errors.push(format!(
                            "scope {:?}: check {:?} takes an exact path, not a glob",
                            raw.scope, known.name
                        ));
                    } else if glob && let Err(err) = Glob::parse(&raw.scope) {
                        errors.push(format!("scope {:?}: {err}", raw.scope));
                    }
                }
                ScopeRule::Feature => {
                    // An ID that no feature can have would only ever be unused.
                    if !crate::config::is_feature_id(&raw.scope) {
                        errors.push(format!("scope {:?} must be a feature ID", raw.scope));
                    }
                }
            }
            if let Some(scopes) = known.scopes
                && !scopes.contains(&raw.scope.as_str())
            {
                errors.push(format!(
                    "scope {:?}: check {:?} knows only {}",
                    raw.scope,
                    known.name,
                    scopes.join(", ")
                ));
            }
            if known.provider_only {
                match provider {
                    ProviderScope::Unknown => {}
                    ProviderScope::None => errors.push(format!(
                        "scope {:?}: check {:?} knows only the feature that provides rust_runtime, and no feature provides rust_runtime",
                        raw.scope, known.name
                    )),
                    ProviderScope::Is(id) if id != raw.scope => errors.push(format!(
                        "scope {:?}: check {:?} knows only {id}",
                        raw.scope, known.name
                    )),
                    ProviderScope::Is(_) => {}
                }
            }
            match (known.item, &raw.item) {
                (ItemRule::Required, None) => {
                    errors.push(format!("check {:?} needs an item", known.name));
                }
                (ItemRule::Forbidden, Some(_)) => {
                    errors.push(format!("check {:?} takes no item", known.name));
                }
                _ => {}
            }
            if let (Some(items), Some(item)) = (known.items, &raw.item)
                && !items.contains(&item.as_str())
            {
                errors.push(format!(
                    "item {item:?}: check {:?} knows only {}",
                    known.name,
                    items.join(", ")
                ));
            }
        }
    }
    if let Some(item) = &raw.item
        && (item.trim().is_empty() || has_wildcard(item))
    {
        errors.push(format!(
            "item {item:?} must name one exact item, without wildcards"
        ));
    }
    let (expires, reviewed) = fact_fields(
        &reason,
        &raw.expires,
        raw.permanent_reason.as_deref(),
        raw.reviewed.as_deref(),
        today,
        &mut errors,
    );
    let permanent_reason = raw.permanent_reason.clone();
    if let (Some(known), Some(expires)) = (known, expires) {
        let dated = matches!(expires, Expiry::On(_));
        match known.expiry {
            ExpiryRule::Never if dated => errors.push(format!(
                "check {:?} takes only expires = {NEVER:?}: it records an external constraint",
                known.name
            )),
            ExpiryRule::Dated if !dated => errors.push(format!(
                "check {:?} needs a date in expires: what it exempts is still to be fixed",
                known.name
            )),
            ExpiryRule::DatedWithoutItem if !dated && raw.item.is_none() => {
                errors.push(format!(
                    "check {:?} without an item needs a date in expires: the files are still to be fixed",
                    known.name
                ));
            }
            _ => {}
        }
    }
    let mut items = BTreeMap::new();
    let mut pins = None;
    match kind {
        Kind::Allow => {
            if raw.value.is_some() || raw.items.is_some() {
                errors.push("value and items belong to budget and pin entries".to_string());
            }
        }
        Kind::Budget => match (&raw.value, &raw.items) {
            (Some(_), Some(_)) | (None, None) => {
                errors.push("a budget entry has either value or items".to_string());
            }
            (Some(_), None) if known.is_some_and(|c| c.budget == BudgetRule::Items) => {
                errors.push(format!(
                    "check {:?} counts per file: give items, not value",
                    raw.check
                ));
            }
            (None, Some(_)) if known.is_some_and(|c| c.budget == BudgetRule::Value) => {
                errors.push(format!("check {:?} takes one value, not items", raw.check));
            }
            (None, Some(raw_items)) => {
                if raw_items.is_empty() {
                    errors.push("items must not be empty".to_string());
                }
                for (path, value) in raw_items {
                    if !is_relative_path(path) || has_wildcard(path) {
                        errors.push(format!(
                            "items key {path:?} must be one exact relative path"
                        ));
                    }
                    match value.as_integer().and_then(|v| u64::try_from(v).ok()) {
                        Some(count) => {
                            items.insert(path.clone(), count);
                        }
                        None => errors.push(format!(
                            "items {path:?}: a count is a non-negative integer, not {value}"
                        )),
                    }
                }
            }
            (Some(_), None) => {}
        },
        Kind::Pin => {
            if raw.value.is_some() {
                errors.push("a pin entry takes items, not value".to_string());
            }
            match (&raw.items, known.map(|c| c.pin)) {
                (None, _) => errors.push("a pin entry needs items".to_string()),
                (Some(raw_items), _) if raw_items.is_empty() => {
                    errors.push("items must not be empty".to_string());
                }
                (Some(raw_items), Some(rule)) if rule != PinRule::None => {
                    pins = pin_items(rule, raw_items, &mut errors);
                }
                // The check itself is wrong; reported above.
                (Some(_), _) => {}
            }
        }
    }
    match (errors.is_empty(), expires) {
        (true, Some(expires)) => Ok(Entry {
            kind,
            check: raw.check,
            scope: raw.scope,
            item: raw.item,
            reason,
            expires,
            permanent_reason,
            reviewed,
            value: raw.value,
            items,
            pins,
            vendor: vendor.map(str::to_string),
            file: String::new(),
            line: None,
            standard_reasons,
        }),
        _ => Err(errors),
    }
}

/// A C identifier: a symbol or a struct tag.
fn is_c_ident(name: &str) -> bool {
    name.bytes().next().is_some_and(|c| !c.is_ascii_digit())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// A CRC as the symbol versions write it: `0x` and eight lowercase hex digits.
pub fn is_crc(value: &str) -> bool {
    value.len() == 10
        && value.starts_with("0x")
        && value[2..]
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The source of a C data export, relative to the feature directory: the `.c` file that
/// defines it, or the `.rs` file that declares it with `lunar::export_var!`.
pub fn is_c_data_source(source: &str) -> bool {
    (source.ends_with(".c") || source.ends_with(".rs")) && is_relative_path(source)
}

/// The typed `items` of a pin entry of `rule`; what is wrong goes to `errors`.
fn pin_items(
    rule: PinRule,
    raw: &BTreeMap<String, toml::Value>,
    errors: &mut Vec<String>,
) -> Option<PinItems> {
    let before = errors.len();
    for name in raw.keys() {
        if !is_c_ident(name) {
            errors.push(format!("items key {name:?} must be a C identifier"));
        }
    }
    let items = match rule {
        PinRule::None => return None,
        PinRule::Crc => PinItems::Crc(
            raw.iter()
                .filter_map(|(name, value)| match value.as_str() {
                    Some(crc) if is_crc(crc) => Some((name.clone(), crc.to_string())),
                    _ => {
                        errors.push(format!(
                            "items {name:?}: a CRC is a string of 0x and eight lowercase hex digits, not {value}"
                        ));
                        None
                    }
                })
                .collect(),
        ),
        PinRule::CData => PinItems::CData(
            raw.iter()
                .filter_map(|(name, value)| {
                    let data = match value.clone().try_into::<CDataPin>() {
                        Ok(data) => data,
                        Err(err) => {
                            errors.push(format!(
                                "items {name:?}: a C data export is {{ source, size, crc }}: {}",
                                err.message()
                            ));
                            return None;
                        }
                    };
                    if !is_c_data_source(&data.source) || data.size == 0 || !is_crc(&data.crc) {
                        errors.push(format!(
                            "items {name:?}: source must be a relative .c or .rs path, size positive and crc 0x and eight lowercase hex digits"
                        ));
                        return None;
                    }
                    Some((name.clone(), data))
                })
                .collect(),
        ),
        PinRule::Size => PinItems::Size(
            raw.iter()
                .filter_map(|(name, value)| {
                    if let Some(bytes) = crate::kmi::signature::builtin_aggregate(name) {
                        errors.push(format!(
                            "items {name:?}: lunar already accepts this kernel struct by value ({bytes} bytes); remove the item"
                        ));
                        return None;
                    }
                    match value.as_integer().and_then(|v| u64::try_from(v).ok()) {
                        Some(bytes) if bytes > 0 => Some((name.clone(), bytes)),
                        _ => {
                            errors.push(format!(
                                "items {name:?}: a size is a positive integer, not {value}"
                            ));
                            None
                        }
                    }
                })
                .collect(),
        ),
    };
    (errors.len() == before).then_some(items)
}

/// Reads every `*.toml` of `<root>/<base>/allow/` (`base` relative to
/// `root`, `""` for the root itself), sorted by name, with what `provider`
/// tells of the Rust runtime's provider. A missing directory holds no
/// entries.
pub fn load_dir(
    root: &Path,
    base: &str,
    vendor: Option<&str>,
    provider: ProviderScope<'_>,
    today: Date,
) -> Result<(Vec<Entry>, Vec<Problem>)> {
    let relative = if base.is_empty() {
        ALLOW_DIR.to_string()
    } else {
        format!("{base}/{ALLOW_DIR}")
    };
    let dir = root.join(&relative);
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    if !dir.is_dir() {
        return Ok((entries, problems));
    }
    let mut names: Vec<String> = fs::read_dir(&dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("cannot read {}", dir.display()))?
        .into_iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".toml"))
        .collect();
    names.sort();
    for name in names {
        let file = format!("{relative}/{name}");
        let path = root.join(&file);
        let bytes = fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let Ok(text) = String::from_utf8(bytes) else {
            problems.push(Problem::new(
                codes::E_ALLOW_SCHEMA,
                None,
                &file,
                "not UTF-8",
            ));
            continue;
        };
        let (found, found_problems) = parse(&text, &file, vendor, provider, today);
        entries.extend(found);
        problems.extend(found_problems);
    }
    Ok((entries, problems))
}

/// The files of the tree at `root`, relative to it, without top-level hidden
/// directories (`.git`, caches) and `target` (build outputs). Top-level
/// hidden files (`.rustfmt.toml`) are listed.
fn list_files(root: &Path) -> Result<Vec<String>> {
    fn visit(root: &Path, relative: &str, out: &mut Vec<String>) -> Result<()> {
        let dir = root.join(relative);
        for entry in fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))? {
            let entry = entry.with_context(|| format!("cannot read {}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type()?;
            if relative.is_empty() && kind.is_dir() && (name.starts_with('.') || name == "target") {
                continue;
            }
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if kind.is_dir() {
                visit(root, &path, out)?;
            } else if kind.is_file() {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(root, "", &mut out)?;
    out.sort();
    Ok(out)
}

/// The vendor tree that `lunar check --all` and `lunar allow list` read.
pub struct VendorTree<'a> {
    /// The working tree of the repository `repo`.
    pub root: &'a Path,
    /// Its index, which may compose it with the other repositories with
    /// features ([`vendor::selected_view`]): only the vendors of `repo`
    /// are read.
    pub index: &'a VendorIndex,
    /// The lunar.toml entry ID of the repository.
    pub repo: &'a str,
}

/// Every entry of the project and of the vendor tree, with the
/// problems of the entries themselves (format, scope, duplicates, expiry,
/// review, use).
#[derive(Debug, Default)]
pub struct Collected {
    pub entries: Vec<Entry>,
    /// Each problem with the vendor whose `allow/` it was found in
    /// (`None`: the project).
    pub problems: Vec<(Option<String>, Problem)>,
}

impl Collected {
    fn add(&mut self, vendor: Option<&str>, problems: impl IntoIterator<Item = Problem>) {
        self.problems.extend(
            problems
                .into_iter()
                .map(|p| (vendor.map(str::to_string), p)),
        );
    }
}

/// Reads and checks the entries of `project` and of `vendor` (`None`: the
/// project's only). `today` is the UTC date.
pub fn collect(
    project: &Project,
    vendor: Option<&VendorTree<'_>>,
    today: Date,
    scan: &dyn Fn() -> Result<Scanned>,
) -> Result<Collected> {
    collect_with(project, true, vendor, today, scan)
}

/// [`collect`], with the project's entries only when `with_project`.
fn collect_with(
    project: &Project,
    with_project: bool,
    vendor: Option<&VendorTree<'_>>,
    today: Date,
    scan: &dyn Fn() -> Result<Scanned>,
) -> Result<Collected> {
    let mut collected = Collected::default();
    // The feature that provides the Rust runtime: the lunar crate, whose
    // interface lunar-kernel-api entries check. A runtime that cannot be
    // read is reported where it is read, and judges no scope here.
    let runtime = vendor.map(|tree| crate::build::rust_runtime::of(tree.index));
    let scope = match &runtime {
        Some(Ok(runtime)) => ProviderScope::of_runtime(runtime.as_ref()),
        Some(Err(_)) | None => ProviderScope::Unknown,
    };
    if with_project {
        let (entries, problems) = load_dir(&project.root, "", None, scope, today)?;
        collected.entries.extend(entries);
        collected.add(None, problems);
    }
    let mut vendor_files = None;
    if let Some(tree) = vendor {
        for indexed in repository_vendors(tree.index, tree.repo) {
            let id = Some(indexed.id.as_str());
            let (entries, problems) = load_dir(tree.root, &indexed.dir, id, scope, today)?;
            collected.add(id, problems);
            for entry in entries {
                match scope_owner_problem(&entry, tree.index) {
                    Some(problem) => collected.add(id, [problem]),
                    None => collected.entries.push(entry),
                }
            }
        }
        if collected
            .entries
            .iter()
            .any(|e| e.vendor.is_some() && is_glob_scope(e))
        {
            vendor_files = Some(list_files(tree.root)?);
        }
    }
    let review_after = project.config.allow.review_after_date();
    let (kept, mut found) = without_duplicates(std::mem::take(&mut collected.entries));
    collected.entries = kept;
    found.extend(dates(&collected.entries, today, review_after));
    let runtime = match runtime {
        Some(Ok(Some(runtime))) => Some(runtime),
        _ => None,
    };
    // Whether an entry of these checks is used is what the sources of its
    // feature give: the Rust runtime's plugin reads them.
    let scanned = match vendor {
        Some(_)
            if collected.entries.iter().any(|e| {
                e.vendor.is_some() && (e.check == MACRO_STYLE || e.check == LUNAR_KERNEL_API)
            }) =>
        {
            Some(scan()?)
        }
        _ => None,
    };
    // The CRC pins a feature declares are what the plugin reads from its
    // sources: a scan that fails leaves each CRC pin entry unjudged, with
    // why.
    let pin_scan = match (&scanned, vendor) {
        (None, Some(_))
            if collected
                .entries
                .iter()
                .any(|e| e.check == CRC_PIN || e.check == C_DATA_EXPORT) =>
        {
            Some(scan().map_err(facts::Unread::of_error))
        }
        _ => None,
    };
    let facts_scan = match &scanned {
        Some(scanned) => Some(Ok(scanned)),
        None => pin_scan.as_ref().map(Result::as_ref),
    };
    let mut reported = std::collections::BTreeSet::new();
    for entry in &collected.entries {
        // An answer that left out a kind of fact says nothing about the
        // feature: its entries are reported as not judged, never as unused.
        if let Some(failed) = unjudged(scanned.as_ref(), entry) {
            reported.insert(entry.scope.as_str());
            let err = failed.error();
            found.push((
                entry.vendor.clone(),
                entry.problem(
                    crate::infra::error::explicit_code(&err).unwrap_or(codes::E_RUST),
                    format!(
                        "{}: lunar cannot tell whether it is used: {err:#}",
                        entry.label()
                    ),
                ),
            ));
            continue;
        }
        if in_use(
            project,
            vendor,
            vendor_files.as_deref(),
            scanned.as_ref(),
            entry,
        ) {
            if let Some(tree) = vendor {
                found.extend(
                    entry_problems(tree, runtime.as_ref(), facts_scan, entry)
                        .into_iter()
                        .map(|p| (entry.vendor.clone(), p)),
                );
            }
        } else {
            found.push((
                entry.vendor.clone(),
                entry.problem(
                    codes::W_ALLOW_UNUSED,
                    format!(
                        "{}: matches nothing; remove the entry ({})",
                        entry.label(),
                        unused_reason(entry)
                    ),
                ),
            ));
        }
    }
    // The scan asked for more features than the entries name: an answer
    // for any of them that left out a kind of fact is malformed too, and
    // is reported for its feature rather than taken in silence.
    if let Some(Ok(scanned)) = facts_scan {
        for (id, vendor, failed) in scanned.unit_problems() {
            if reported.contains(id) {
                continue;
            }
            let err = failed.error();
            found.push((
                Some(vendor.to_string()),
                Problem::new(
                    crate::infra::error::explicit_code(&err).unwrap_or(codes::E_RUST),
                    Some(id),
                    id,
                    format!("{id}: lunar cannot judge exemptions on this answer: {err:#}"),
                ),
            ));
        }
    }
    collected.problems.extend(found);
    Ok(collected)
}

/// [`collect`] for the vendor tree that `lunar check --all` reads: the local
/// clone's working tree, or `vendor_dir`. The second value says why the
/// vendor entries could not be read; the project's are read anyway.
pub fn read(
    project: &Project,
    home: &Home,
    vendor_dir: Option<&Path>,
    today: Date,
) -> Result<(Collected, Option<String>)> {
    let none = || -> Result<Scanned> { bail!("no vendor tree to scan") };
    let root = match vendor::tree_to_read(project, vendor_dir) {
        Ok(root) => root,
        Err(err) => {
            return Ok((
                collect(project, None, today, &none)?,
                Some(format!("{err:#}")),
            ));
        }
    };
    match VendorIndex::from_dir_report(&root)? {
        Ok(index) => {
            let tree = VendorTree {
                root: &root,
                index: &index,
                repo: crate::config::LUNAR_VENDOR,
            };
            // The same scan as the vendor section's, which the plugin's memo
            // answers when both run.
            let scan = || {
                crate::kmi::scan::scan_tree(
                    project,
                    home,
                    &root,
                    &index,
                    index.features.keys().map(String::as_str),
                )
            };
            Ok((collect(project, Some(&tree), today, &scan)?, None))
        }
        Err(_) => Ok((
            collect(project, None, today, &none)?,
            Some("the vendor tree cannot be indexed (see lunar vendor check)".to_string()),
        )),
    }
}

/// [`read`] of every repository with features of the project: each read
/// from its working tree of `input` (`--vendor-dir`) or its local clone,
/// as the commands of one repository read it
/// ([`vendor::selected_index`]). A project with lunar's repository alone
/// (whatever vendors without features it has) is [`read`] of its working
/// tree. The second value says why the entries of a repository could not
/// be read, for each such repository.
pub fn read_all(
    project: &Project,
    home: &Home,
    input: &vendor::VendorInput,
    today: Date,
) -> Result<(Collected, Option<String>)> {
    if !vendor::has_other_repositories(project) {
        return read(project, home, input.lunar(), today);
    }
    let repositories = vendor::repositories(project, home, input)?;
    if !repositories.several() {
        // Vendors without features beside lunar's repository alone, and
        // entries whose kind cannot be read.
        return read(project, home, input.lunar(), today);
    }
    let none = || -> Result<Scanned> { bail!("no vendor tree to scan") };
    let mut collected = Collected::default();
    let mut unread = Vec::new();
    let mut with_project = true;
    // An entry whose kind cannot be read is left out with a note: the
    // known repositories are read.
    for (id, why) in repositories.unknown {
        let problem = Problem::new(
            codes::N_UNCHECKED,
            None,
            crate::config::lock::LOCK_FILE,
            format!("the exemption entries of vendor {id} are not read: {why}"),
        );
        collected.problems.push((Some(id), problem));
    }
    for id in repositories.known {
        let read = vendor::select(project, home, input, &id, input.tree(&id))
            .and_then(|selected| {
                let index = vendor::selected_view(project, home, input, &selected)?;
                Ok((selected, index))
            })
            .map_err(|err| format!("{err:#}"));
        let found = match &read {
            Ok((selected, Ok(index))) => {
                let tree = VendorTree {
                    root: &selected.root,
                    index,
                    repo: &id,
                };
                // The features of this repository, in the scope of the Rust
                // runtime's provider wherever it is.
                let ids: Vec<&str> = index
                    .features
                    .keys()
                    .filter(|feature| {
                        index.parts().len() <= 1 || index.repository_of(feature) == id
                    })
                    .map(String::as_str)
                    .collect();
                let scan = || {
                    crate::kmi::scan::scan_composed(
                        project,
                        home,
                        &selected.root,
                        &id,
                        index,
                        ids.iter().copied(),
                    )
                };
                collect_with(project, with_project, Some(&tree), today, &scan)?
            }
            Ok((_, Err(_))) | Err(_) => {
                unread.push(match &read {
                    Err(why) => format!("{id}: {why}"),
                    Ok(_) => format!(
                        "{id}: the vendor tree cannot be indexed (see lunar vendor check --vendor {id})"
                    ),
                });
                collect_with(project, with_project, None, today, &none)?
            }
        };
        with_project = false;
        collected.entries.extend(found.entries);
        collected.problems.extend(found.problems);
    }
    Ok((collected, (!unread.is_empty()).then(|| unread.join("; "))))
}

/// The vendor directory whose `allow/` a build reads, as staged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorAllow {
    /// The vendor ID.
    pub id: String,
    /// The vendor directory, relative to the vendor root (`""` for the root
    /// vendor).
    pub dir: String,
}

/// The entries of the vendors `vendors` under `root` that the checks apply:
/// the valid ones, each vendor naming only its own features, without
/// repeats. The second value holds what is wrong with the entries: their
/// format, scope and repeats (`lunar check --all` reports these in its
/// `allow` section, a build fails on them). `provider` is what the vendor
/// index or the build tells of the Rust runtime's provider.
pub fn vendor_entries(
    root: &Path,
    vendors: &[VendorAllow],
    owner_of: &dyn Fn(&str) -> String,
    provider: ProviderScope<'_>,
    today: Date,
) -> Result<(Vec<Entry>, Vec<Problem>)> {
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    for vendor in vendors {
        let (found, found_problems) =
            load_dir(root, &vendor.dir, Some(&vendor.id), provider, today)?;
        problems.extend(found_problems);
        for entry in found {
            let owner = owner_of(&entry.scope);
            if owner == vendor.id || (entry.scope == ALL_FILES && is_glob_scope(&entry)) {
                entries.push(entry);
            } else {
                problems.push(entry.problem(
                    codes::E_ALLOW_SCHEMA,
                    format!(
                        "{}: scope {:?} belongs to vendor {owner:?}; put the entry in that vendor's {ALLOW_DIR}/",
                        entry.label(),
                        entry.scope
                    ),
                ));
            }
        }
    }
    let (kept, repeats) = without_duplicates(entries);
    problems.extend(repeats.into_iter().map(|(_, p)| p));
    Ok((kept, problems))
}

/// [`vendor_entries`] of a staged vendor view: each repository's
/// directory holds its vendors at their directories, and the owner of a
/// feature is the vendor of that repository with the longest directory it
/// lies in; the vendors of another repository never own it. This is what
/// a build reads, never the local clone's working tree.
pub fn staged_entries(
    view: &crate::build::staged::StagedView,
    provider: ProviderScope<'_>,
    today: Date,
) -> Result<(Vec<Entry>, Vec<Problem>)> {
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    for repo in view.repos() {
        let vendors = &repo.vendors;
        let owner_of = |id: &str| {
            if view.repo_of(id).id != repo.id {
                return String::new();
            }
            vendors
                .iter()
                .filter(|v| {
                    v.dir.is_empty() || v.dir == id || id.starts_with(&format!("{}/", v.dir))
                })
                .max_by_key(|v| v.dir.len())
                .map(|v| v.id.clone())
                .unwrap_or_default()
        };
        let (found, found_problems) =
            vendor_entries(&repo.dir, vendors, &owner_of, provider, today)?;
        entries.extend(found);
        problems.extend(found_problems);
    }
    let (kept, repeats) = without_duplicates(entries);
    problems.extend(repeats.into_iter().map(|(_, p)| p));
    Ok((kept, problems))
}

/// The vendors of the repository `part` of `index` as [`VendorAllow`],
/// at their directories in that repository; lunar's as [`vendors_of`].
pub fn part_vendors(index: &VendorIndex, part: &crate::build::index::RepoPart) -> Vec<VendorAllow> {
    if part.is_main() {
        return vendors_of(index);
    }
    part.vendors
        .iter()
        .filter_map(|id| index.vendor_by_id(id))
        .map(|v| VendorAllow {
            id: v.id().to_string(),
            dir: v.dir.clone(),
        })
        .collect()
}

/// The vendors of the repository `repo` in `index` as [`VendorAllow`]: of
/// its part in an index of several repositories ([`part_vendors`]), every
/// vendor of an index of one ([`vendors_of`]).
pub fn repository_vendors(index: &VendorIndex, repo: &str) -> Vec<VendorAllow> {
    match index.parts().iter().find(|part| part.repo == repo) {
        Some(part) if index.parts().len() > 1 => part_vendors(index, part),
        _ => vendors_of(index),
    }
}

/// The vendors of lunar's repository in `index` as [`VendorAllow`], or of
/// the one repository an index of one repository holds; a repository
/// without `vendor.toml` is the root vendor `lunar`. In an index of
/// several repositories, the vendors of another repository with features
/// are left out: their directories are not in lunar's tree
/// ([`part_vendors`] gives them).
pub fn vendors_of(index: &VendorIndex) -> Vec<VendorAllow> {
    let one = index.parts().len() <= 1;
    let vendors: Vec<VendorAllow> = index
        .vendors
        .iter()
        .filter(|v| one || index.is_main_repository(v.id()))
        .map(|v| VendorAllow {
            id: v.id().to_string(),
            dir: v.dir.clone(),
        })
        .collect();
    if vendors.is_empty() {
        return vec![VendorAllow {
            id: crate::config::LUNAR_VENDOR.to_string(),
            dir: String::new(),
        }];
    }
    vendors
}

/// The entry of check `name` for feature `feature` among `entries`.
pub fn find<'a>(entries: &'a [Entry], name: &str, feature: &str) -> Option<&'a Entry> {
    entries
        .iter()
        .find(|e| e.check == name && e.scope == feature)
}

fn is_glob_scope(entry: &Entry) -> bool {
    matches!(
        check(&entry.check).map(|c| c.scope),
        Some(ScopeRule::Path { glob: true })
    )
}

/// A vendor's entries may only name what that vendor owns.
fn scope_owner_problem(entry: &Entry, index: &VendorIndex) -> Option<Problem> {
    let vendor = entry.vendor.as_deref()?;
    if entry.scope == ALL_FILES && is_glob_scope(entry) {
        // Every file of the vendor that holds the entry, whichever vendor that is.
        return None;
    }
    let fixed: String = entry
        .scope
        .split('/')
        .take_while(|part| !has_wildcard(part))
        .collect::<Vec<_>>()
        .join("/");
    let owner = index.vendor_of(&fixed);
    if owner != vendor {
        return Some(entry.problem(
            codes::E_ALLOW_SCHEMA,
            format!(
                "{}: scope {:?} belongs to vendor {owner:?}; put the entry in that vendor's {ALLOW_DIR}/",
                entry.label(),
                entry.scope
            ),
        ));
    }
    // A glob may reach below its fixed part into the namespace of another
    // vendor: a member's, or the root namespace of another repository.
    let reached = (fixed != entry.scope).then(|| {
        index.vendors.iter().find(|v| {
            let ns = &v.manifest.namespace;
            !ns.is_empty()
                && v.id() != vendor
                && (fixed.is_empty() || *ns == fixed || ns.starts_with(&format!("{fixed}/")))
        })
    });
    reached.flatten().map(|other| {
        entry.problem(
            codes::E_ALLOW_SCHEMA,
            format!(
                "{}: scope {:?} reaches into {}/, which belongs to vendor {:?}; narrow the glob",
                entry.label(),
                entry.scope,
                other.manifest.namespace,
                other.id()
            ),
        )
    })
}

/// The entries without the repeats of an entry listed before (same kind,
/// check, scope and item), and one problem for each repeat.
fn without_duplicates(entries: Vec<Entry>) -> (Vec<Entry>, Vec<(Option<String>, Problem)>) {
    let mut seen: BTreeMap<_, String> = BTreeMap::new();
    let mut kept = Vec::new();
    let mut problems = Vec::new();
    for entry in entries {
        // The scope `**` names the files of the vendor that holds the entry, so
        // each vendor may have its own.
        let key = (
            entry.kind,
            entry.check.clone(),
            entry.scope.clone(),
            entry.item.clone(),
            (entry.scope == ALL_FILES).then(|| entry.vendor.clone()),
        );
        if let Some(first) = seen.get(&key) {
            problems.push((
                entry.vendor.clone(),
                entry.problem(
                    codes::E_ALLOW_SCHEMA,
                    format!(
                        "{}: listed more than once: the entry at {first} is in effect, this repeat at {} is ignored; keep one of them",
                        entry.label(),
                        entry.place()
                    ),
                ),
            ));
        } else {
            seen.insert(key, entry.place());
            kept.push(entry);
        }
    }
    (kept, problems)
}

/// The entries of `entries` that still apply on `today` ([`Entry::in_force`]).
pub fn in_force(mut entries: Vec<Entry>, today: Date) -> Vec<Entry> {
    entries.retain(|e| e.in_force(today));
    entries
}

/// `W-ALLOW-EXPIRED` for each entry of `entries` whose date has passed on
/// `today`; the entry no longer applies ([`in_force`]).
pub fn expired(entries: &[Entry], today: Date) -> Vec<Problem> {
    entries
        .iter()
        .flat_map(|entry| {
            fact_dates(&entry.label(), &entry.fact(), today, None)
                .into_iter()
                .map(|(code, message)| entry.problem(code, message))
        })
        .collect()
}

/// `W-ALLOW-EXPIRED` and `W-ALLOW-REVIEW`.
fn dates(
    entries: &[Entry],
    today: Date,
    review_after: Option<Date>,
) -> Vec<(Option<String>, Problem)> {
    entries
        .iter()
        .flat_map(|entry| {
            fact_dates(&entry.label(), &entry.fact(), today, review_after)
                .into_iter()
                .map(|(code, message)| (entry.vendor.clone(), entry.problem(code, message)))
        })
        .collect()
}

/// Whether the check that `entry` exempts still finds what it names.
/// Why the vendor entry `entry` of a check that the scan decides is not
/// judged: the plugin's answer for its feature left out a kind of fact.
fn unjudged(scanned: Option<&Scanned>, entry: &Entry) -> Option<crate::kmi::scan::Failed> {
    if entry.vendor.is_none() || (entry.check != MACRO_STYLE && entry.check != LUNAR_KERNEL_API) {
        return None;
    }
    scanned?.unit_problem(&entry.scope)
}

fn in_use(
    project: &Project,
    vendor: Option<&VendorTree<'_>>,
    vendor_files: Option<&[String]>,
    scanned: Option<&Scanned>,
    entry: &Entry,
) -> bool {
    let Some(known) = check(&entry.check) else {
        return true;
    };
    if !scope_exists(known, entry, &project.root, vendor, vendor_files) {
        return false;
    }
    match known.name {
        "protected-exports" => project.config.policy.remove_protected_exports,
        // The exemption is used while the feature breaks the rule.
        MACRO_STYLE => scanned.is_some_and(|scanned| scanned.macro_style_in_use(&entry.scope)),
        // An allow entry is used while lunar's interface still names what it lets through.
        LUNAR_KERNEL_API => scanned.is_some_and(|scanned| scanned.api_in_use(entry)),
        _ => true,
    }
}

/// The problems of what a used entry lists, beyond its format: the files of
/// an unsafe budget that do not exist or that it cannot budget. The checks
/// themselves report counts above or below the budget. `scanned` is the scan
/// of the source facts, or why it failed.
fn entry_problems(
    tree: &VendorTree<'_>,
    runtime: Option<&crate::build::rust_runtime::Runtime>,
    scanned: Option<Result<&Scanned, &facts::Unread>>,
    entry: &Entry,
) -> Vec<Problem> {
    let root = tree.root;
    match entry.check.as_str() {
        // A feature whose build.toml cannot be read is reported by the
        // vendor section; its entry is not judged here.
        UNSAFE => crate::kmi::unsafe_source::entry_problems(entry, &root.join(&entry.scope))
            .unwrap_or_default(),
        RAW_OUTSIDE_FFI | LUNAR_KERNEL_API => {
            crate::kmi::kernel_imports::entry_problems(entry, &root.join(&entry.scope), runtime)
        }
        CRC_PIN | C_DATA_EXPORT | BY_VALUE_AGGREGATE => {
            let facts = scanned.map(|scanned| match scanned {
                Ok(scanned) => facts::of_scanned(scanned, tree.index, &entry.scope),
                Err(unread) => facts::FeatureFacts::unread_for(unread),
            });
            crate::kmi::pins::entry_problems(entry, &root.join(&entry.scope), facts.as_ref())
        }
        _ => Vec::new(),
    }
}

/// Whether the scope of `entry` names something that exists: a file of the
/// project (`build_root`) or of the vendor tree, or a feature.
/// `vendor_files` lists the vendor tree's files for glob scopes.
fn scope_exists(
    known: &Check,
    entry: &Entry,
    build_root: &Path,
    vendor: Option<&VendorTree<'_>>,
    vendor_files: Option<&[String]>,
) -> bool {
    match (known.scope, entry.vendor.is_some()) {
        (ScopeRule::Path { glob: false }, false) => build_root.join(&entry.scope).is_file(),
        (ScopeRule::Path { glob: true }, false) => Glob::parse(&entry.scope).is_ok_and(|glob| {
            list_files(build_root)
                .unwrap_or_default()
                .iter()
                .any(|f| glob.matches(f))
        }),
        (ScopeRule::Path { glob: false }, true) => {
            vendor.is_some_and(|tree| tree.root.join(&entry.scope).is_file())
        }
        (ScopeRule::Path { glob: true }, true) => vendor.is_some_and(|tree| {
            let owner_of = |path: &str| tree.index.vendor_of(path).to_string();
            vendor_files
                .unwrap_or_default()
                .iter()
                .any(|f| covers(entry, f, &owner_of))
        }),
        (ScopeRule::Feature, _) => {
            vendor.is_some_and(|tree| tree.index.features.contains_key(&entry.scope))
        }
    }
}

/// Whether the path or glob scope of `entry` takes in `path`, a file
/// relative to the root of the repository that holds the entry. The scope
/// [`ALL_FILES`] of a vendor's entry takes in the files of that vendor only;
/// `owner_of` names the vendor of a path.
pub fn covers(entry: &Entry, path: &str, owner_of: &dyn Fn(&str) -> String) -> bool {
    if entry.scope == ALL_FILES {
        return entry
            .vendor
            .as_deref()
            .is_none_or(|vendor| owner_of(path) == vendor);
    }
    if has_wildcard(&entry.scope) {
        Glob::parse(&entry.scope).is_ok_and(|glob| glob.matches(path))
    } else {
        entry.scope == path
    }
}

fn unused_reason(entry: &Entry) -> String {
    match entry.check.as_str() {
        "protected-exports" => format!(
            "{} does not exist or [policy] remove_protected_exports is off",
            entry.scope
        ),
        MACRO_STYLE => format!(
            "feature {} does not exist or follows the macro style without the exemption",
            entry.scope
        ),
        LUNAR_KERNEL_API => format!(
            "feature {} does not exist or its public interface no longer names {}",
            entry.scope,
            entry.item.as_deref().unwrap_or_default()
        ),
        _ if is_glob_scope(entry) => format!("scope {} matches no file", entry.scope),
        _ => format!("scope {} does not exist", entry.scope),
    }
}

/// An entry with the days left until it expires.
#[derive(Debug, Clone, Serialize)]
pub struct Expiring {
    #[serde(flatten)]
    pub entry: Entry,
    pub days_left: i64,
}

/// What `lunar check --all` reports about the entries besides problems.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    /// The UTC date the entries were checked against.
    pub today: Date,
    pub review_after: Option<Date>,
    pub total: usize,
    /// Entry count by check.
    pub by_check: BTreeMap<String, usize>,
    /// Every permanent entry.
    pub permanent: Vec<Entry>,
    /// Entries that expire within [`EXPIRING_DAYS`] days, soonest first
    /// (`N-ALLOW-EXPIRING`).
    pub expiring: Vec<Expiring>,
}

/// Summarizes `entries` on `today`.
pub fn summary(entries: &[Entry], today: Date, review_after: Option<Date>) -> Summary {
    let mut by_check = BTreeMap::new();
    for entry in entries {
        *by_check.entry(entry.check.clone()).or_insert(0) += 1;
    }
    Summary {
        today,
        review_after,
        total: entries.len(),
        by_check,
        permanent: entries
            .iter()
            .filter(|e| e.is_permanent())
            .cloned()
            .collect(),
        expiring: expiring(entries, today, EXPIRING_DAYS),
    }
}

/// The entries that expire within `days` days of `today` and have not
/// expired yet, soonest first.
pub fn expiring(entries: &[Entry], today: Date, days: i64) -> Vec<Expiring> {
    let mut list: Vec<Expiring> = entries
        .iter()
        .filter_map(|entry| {
            let left = entry.days_left(today)?;
            (0..=days).contains(&left).then(|| Expiring {
                entry: entry.clone(),
                days_left: left,
            })
        })
        .collect();
    list.sort_by_key(|e| e.days_left);
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> Date {
        "2026-11-21".parse().unwrap()
    }

    fn parse_build(text: &str) -> (Vec<Entry>, Vec<Problem>) {
        parse(
            text,
            "allow/build.toml",
            None,
            ProviderScope::Is("rust/lunar"),
            today(),
        )
    }

    const PERMANENT: &str = r#"
[[allow]]
check = "protected-exports"
scope = "lunar.toml"
item = "remove_protected_exports"
reason = "vendor modules export symbols that GKI protects"
expires = "never"
permanent_reason = "stock vendor modules need them"
reviewed = "2026-11-21"
"#;

    #[test]
    fn a_complete_permanent_entry_parses() {
        let (entries, problems) = parse_build(PERMANENT);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(entry.is_permanent());
        assert_eq!(entry.line, Some(2));
        assert_eq!(entry.file, "allow/build.toml");
        assert_eq!(
            entry.label(),
            "protected-exports lunar.toml remove_protected_exports"
        );
        let json = serde_json::to_value(entry).unwrap();
        assert_eq!(json["expires"], "never");
        assert_eq!(json["reviewed"], "2026-11-21");
        assert_eq!(json["kind"], "allow");
    }

    fn schema_messages(text: &str) -> Vec<String> {
        let (entries, problems) = parse_build(text);
        assert!(entries.is_empty(), "{entries:?}");
        assert!(problems.iter().all(|p| p.code == codes::E_ALLOW_SCHEMA));
        problems.into_iter().map(|p| p.message).collect()
    }

    /// A pin entry of `check` for `scope` with the `items` table body `items`.
    fn pin_entry(check: &str, scope: &str, items: &str) -> String {
        format!(
            "[[pin]]\ncheck = \"{check}\"\nscope = \"{scope}\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = {{ {items} }}\n"
        )
    }

    fn parse_vendor(text: &str) -> (Vec<Entry>, Vec<Problem>) {
        parse(
            text,
            "allow/kmi.toml",
            Some("lunar"),
            ProviderScope::Is("rust/lunar"),
            today(),
        )
    }

    #[test]
    fn pin_entries_take_typed_items() {
        let text = [
            pin_entry(
                "crc-pin",
                "core/a",
                "demo = \"0x0badf00d\", other = \"0x00000001\"",
            ),
            pin_entry(
                "c-data-export",
                "core/a",
                "flag = { source = \"src/flag.c\", size = 4, crc = \"0x1a2b3c4d\" }, \
                 ready = { source = \"ffi/ready.rs\", size = 4, crc = \"0x0badf00d\" }",
            ),
            pin_entry("by-value-aggregate", "core/a", "demo_load = 32"),
        ]
        .join("\n");
        let (entries, problems) = parse_vendor(&text);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries.len(), 3);
        assert!(
            entries
                .iter()
                .all(|e| e.kind == Kind::Pin && e.items.is_empty())
        );
        assert_eq!(
            entries[0].pins,
            Some(PinItems::Crc(
                [
                    ("demo".to_string(), "0x0badf00d".to_string()),
                    ("other".to_string(), "0x00000001".to_string())
                ]
                .into()
            ))
        );
        assert_eq!(
            entries[2].pins,
            Some(PinItems::Size([("demo_load".to_string(), 32)].into()))
        );
        // The JSON of `lunar allow list` names them items, as for a budget.
        let json = serde_json::to_value(&entries[1]).unwrap();
        assert_eq!(json["kind"], "pin");
        assert_eq!(json["items"]["flag"]["size"], 4);
        // A Rust source approves a pinned `lunar::export_var!` entry.
        assert_eq!(json["items"]["ready"]["source"], "ffi/ready.rs");
        // Per feature: each pin applies to its scope only.
        let pins = crate::kmi::pins::Pins::from_entries(&entries);
        assert_eq!(pins.feature("core/a").crc.len(), 2);
        assert!(pins.feature("core/b").is_empty());
        assert!(pins.feature("core/a/sub").is_empty());
    }

    #[test]
    fn broken_pin_entries_are_schema_errors() {
        let messages = |text: &str| {
            let (entries, problems) = parse_vendor(text);
            assert!(entries.is_empty(), "{text}: {entries:?}");
            assert!(
                !problems.is_empty() && problems.iter().all(|p| p.code == codes::E_ALLOW_SCHEMA),
                "{text}: {problems:?}"
            );
            problems
                .into_iter()
                .map(|p| p.message)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let crc = pin_entry("crc-pin", "core/a", "demo = \"0x0badf00d\"");
        for (text, expected) in [
            // The value of a CRC: 0x and eight lowercase hex digits, a string.
            (crc.replace("0x0badf00d", "0x0BADF00D"), "a CRC is a string"),
            (crc.replace("0x0badf00d", "0x0badf00"), "a CRC is a string"),
            (crc.replace("\"0x0badf00d\"", "1"), "a CRC is a string"),
            (
                crc.replace("demo =", "\"1demo\" ="),
                "must be a C identifier",
            ),
            // No item, no value, items required and not empty.
            (
                crc.replace("[[pin]]\n", "[[pin]]\nitem = \"x\"\n"),
                "takes no item",
            ),
            (
                crc.replace("[[pin]]\n", "[[pin]]\nvalue = 1\n"),
                "takes items, not value",
            ),
            (
                crc.replace("items = { demo = \"0x0badf00d\" }\n", ""),
                "needs items",
            ),
            (
                crc.replace("demo = \"0x0badf00d\"", ""),
                "must not be empty",
            ),
            // A scope that no feature can have.
            (crc.replace("core/a", "core/A"), "must be a feature ID"),
            // A pin check under another kind, another check under pin.
            (crc.replace("[[pin]]", "[[allow]]"), "takes pin entries"),
            (crc.replace("[[pin]]", "[[budget]]"), "takes pin entries"),
            (crc.replace("crc-pin", "unsafe"), "takes budget entries"),
            // The scope is one feature.
            (crc.replace("core/a", "core/*"), "must be a feature ID"),
            // A C data export is exactly { source, size, crc }.
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"f.c\", size = 4 }",
                ),
                "{ source, size, crc }",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"f.c\", size = 4, crc = \"0x00000001\", kind = \"x\" }",
                ),
                "{ source, size, crc }",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"../f.c\", size = 4, crc = \"0x00000001\" }",
                ),
                "source must be a relative .c or .rs path",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"f.h\", size = 4, crc = \"0x00000001\" }",
                ),
                "source must be a relative .c or .rs path",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"ffi/../f.rs\", size = 4, crc = \"0x00000001\" }",
                ),
                "source must be a relative .c or .rs path",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"ffi//f.rs\", size = 4, crc = \"0x00000001\" }",
                ),
                "source must be a relative .c or .rs path",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"/f.rs\", size = 4, crc = \"0x00000001\" }",
                ),
                "source must be a relative .c or .rs path",
            ),
            (
                pin_entry(
                    "c-data-export",
                    "core/a",
                    "f = { source = \"f.c\", size = 0, crc = \"0x00000001\" }",
                ),
                "size positive",
            ),
            // A size is positive; the built-in kernel structs are not the vendor's to set.
            (
                pin_entry("by-value-aggregate", "core/a", "s = 0"),
                "a size is a positive integer",
            ),
            (
                pin_entry("by-value-aggregate", "core/a", "s = \"32\""),
                "a size is a positive integer",
            ),
            (
                pin_entry("by-value-aggregate", "core/a", "cpumask = 16"),
                "already accepts",
            ),
            (
                pin_entry("by-value-aggregate", "core/a", "cpumask = 8"),
                "already accepts",
            ),
        ] {
            let found = messages(&text);
            assert!(found.contains(expected), "{text}\n=> {found}");
        }
        // Pins belong in a vendor's allow/, not the project's.
        let (_, problems) = parse_build(&crc);
        assert!(
            problems
                .iter()
                .any(|p| p.message.contains("belongs in a vendor's allow/")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_repeated_pin_entry_is_reported() {
        let crc = pin_entry("crc-pin", "core/a", "demo = \"0x0badf00d\"");
        let (entries, problems) = parse_vendor(&format!("{crc}\n{crc}"));
        let (kept, repeats) = without_duplicates(entries);
        assert!(problems.is_empty());
        assert_eq!(kept.len(), 1);
        assert_eq!(repeats.len(), 1);
    }

    #[test]
    fn facts_share_the_entry_fields_and_dates() {
        let dated = fact("r", "2027-01-31", None, None, today()).unwrap();
        assert_eq!(dated.expires, Expiry::On("2027-01-31".parse().unwrap()));
        assert!(fact_dates("x", &dated, today(), None).is_empty());
        let later = "2027-02-01".parse().unwrap();
        let dates = fact_dates("x", &dated, later, None);
        assert_eq!(dates.len(), 1);
        assert_eq!(dates[0].0, codes::W_ALLOW_EXPIRED);
        assert!(
            dates[0].1.starts_with("x: expired on 2027-01-31"),
            "{dates:?}"
        );
        let errors = fact("", "never", None, None, today()).unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
        let errors = fact("r", "2027-01-31", Some("p"), None, today()).unwrap_err();
        assert!(
            errors[0].contains("belong to permanent entries"),
            "{errors:?}"
        );
        let permanent = fact("r", "never", Some("p"), Some("2026-11-01"), today()).unwrap();
        let review = fact_dates("x", &permanent, today(), Some(today()));
        assert_eq!(review[0].0, codes::W_ALLOW_REVIEW);
        assert!(fact("r", "2028-01-01", None, None, today()).is_err());
    }

    #[test]
    fn broken_entries_are_schema_errors() {
        for (from, to, expected) in [
            (
                "expires = \"never\"",
                "expires = \"2026-13-01\"",
                "YYYY-MM-DD",
            ),
            (
                "check = \"protected-exports\"",
                "check = \"K9\"",
                "not a check",
            ),
            ("item = \"remove_protected_exports\"\n", "", "needs an item"),
            (
                "item = \"remove_protected_exports\"",
                "item = \"remove_*\"",
                "without wildcards",
            ),
            ("scope = \"lunar.toml\"", "scope = \"*.toml\"", "not a glob"),
            (
                "scope = \"lunar.toml\"",
                "scope = \"../lunar.toml\"",
                "relative",
            ),
            (
                "scope = \"lunar.toml\"",
                "scope = \"Cargo.toml\"",
                "knows only lunar.toml",
            ),
            (
                "reason = \"vendor modules export symbols that GKI protects\"",
                "reason = \" \"",
                "reason",
            ),
            ("reviewed = \"2026-11-21\"\n", "", "needs reviewed"),
            (
                "permanent_reason = \"stock vendor modules need them\"\n",
                "",
                "needs permanent_reason",
            ),
            (
                "reviewed = \"2026-11-21\"",
                "reviewed = \"2027-01-01\"",
                "future",
            ),
            ("[[allow]]", "[[budget]]", "takes allow entries"),
            ("expires = \"never\"", "expire = \"never\"", "unknown field"),
        ] {
            let text = PERMANENT.replace(from, to);
            assert_ne!(text, PERMANENT, "{from}");
            let messages = schema_messages(&text);
            assert!(
                messages.iter().any(|m| m.contains(expected)),
                "{from} -> {to}: {messages:?}"
            );
        }
    }

    #[test]
    fn dated_entries_have_an_expiry_limit_and_no_permanent_fields() {
        let dated = |date: &str| {
            PERMANENT
                .replace("expires = \"never\"", &format!("expires = \"{date}\""))
                .replace(
                    "permanent_reason = \"stock vendor modules need them\"\n",
                    "",
                )
                .replace("reviewed = \"2026-11-21\"\n", "")
        };
        let (entries, problems) = parse_build(&dated("2027-05-21"));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries[0].days_left(today()), Some(181));
        let messages = schema_messages(&dated("2027-05-22"));
        assert!(messages[0].contains("latest 2027-05-21"), "{messages:?}");
        let messages = schema_messages(&PERMANENT.replace("never", "2027-01-01"));
        assert!(
            messages.iter().any(|m| m.contains("permanent entries")),
            "{messages:?}"
        );
    }

    #[test]
    fn budget_entries_take_a_value_or_items() {
        // The shape errors of any budget check.
        let budget = |body: &str| {
            format!(
                "[[budget]]\ncheck = \"unknown\"\nscope = \"a\"\nreason = \"r\"\nexpires = \"2027-01-01\"\n{body}"
            )
        };
        let messages = schema_messages(&budget(""));
        assert!(
            messages.iter().any(|m| m.contains("either value or items")),
            "{messages:?}"
        );
        let messages = schema_messages(&budget("items = { \"a/*.rs\" = 1 }\n"));
        assert!(
            messages
                .iter()
                .any(|m| m.contains("one exact relative path")),
            "{messages:?}"
        );
        let messages = schema_messages(&budget("value = 3\nitems = { \"a.rs\" = 1 }\n"));
        assert!(
            messages.iter().any(|m| m.contains("either value or items")),
            "{messages:?}"
        );
    }

    #[test]
    fn unsafe_budgets_and_macro_style_exemptions_have_their_own_shape() {
        let entry = |table: &str, check: &str, body: &str| {
            format!(
                "[[{table}]]\ncheck = \"{check}\"\nscope = \"core/a\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\n{body}"
            )
        };
        let vendor = |text: &str| {
            parse(
                text,
                "allow/x.toml",
                Some("lunar"),
                ProviderScope::Is("rust/lunar"),
                today(),
            )
        };
        let items = "items = { \"ffi/mod.rs\" = 1 }\n";
        let (entries, problems) = vendor(&entry("budget", UNSAFE, items));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries[0].items["ffi/mod.rs"], 1);
        let (entries, problems) = vendor(&entry("allow", MACRO_STYLE, ""));
        assert!(problems.is_empty() && entries.len() == 1, "{problems:?}");
        for (text, expected) in [
            (
                entry("budget", UNSAFE, "value = 3\n"),
                "give items, not value",
            ),
            (
                entry("budget", UNSAFE, &format!("{items}item = \"x\"\n")),
                "takes no item",
            ),
            (entry("allow", UNSAFE, ""), "takes budget entries"),
            (entry("budget", MACRO_STYLE, items), "takes allow entries"),
            (
                entry("allow", MACRO_STYLE, "item = \"x\"\n"),
                "takes no item",
            ),
            (
                entry("budget", UNSAFE, items).replace("core/a", "core/*"),
                "must be a feature ID",
            ),
        ] {
            let (entries, problems) = vendor(&text);
            assert!(entries.is_empty(), "{text}");
            assert!(
                problems.iter().any(|p| p.message.contains(expected)),
                "{expected}: {problems:?}"
            );
        }
        // Kernel crate paths in a feature take no entries: the former budget and allow checks
        // are unknown checks.
        for (table, check, body) in [
            ("budget", "kernel-imports", items),
            ("allow", "kernel-import", "item = \"kernel::sync::Arc\"\n"),
        ] {
            let (entries, problems) = vendor(&entry(table, check, body));
            assert!(entries.is_empty(), "{check}");
            assert!(
                problems.iter().any(|p| p.code == codes::E_ALLOW_SCHEMA
                    && p.message.contains(&format!(
                        "check \"{check}\" is not a check that reads entries"
                    ))),
                "{check}: {problems:?}"
            );
        }
        // Vendor checks do not belong in the project.
        let (_, problems) = parse_build(&entry("budget", UNSAFE, items));
        assert!(
            problems[0].message.contains("belongs in a vendor's allow/"),
            "{problems:?}"
        );
    }

    #[test]
    fn build_checks_do_not_belong_in_a_vendor() {
        let (entries, problems) = parse(
            PERMANENT,
            "allow/x.toml",
            Some("lunar"),
            ProviderScope::Is("rust/lunar"),
            today(),
        );
        assert!(entries.is_empty());
        assert!(
            problems[0]
                .message
                .contains("belongs in the project's allow/"),
            "{problems:?}"
        );
    }

    #[test]
    fn expiry_review_and_expiring() {
        let (mut entries, _) = parse_build(PERMANENT);
        let mut dated = entries[0].clone();
        dated.item = Some("other".to_string());
        dated.expires = Expiry::On("2026-12-01".parse().unwrap());
        dated.permanent_reason = None;
        dated.reviewed = None;
        entries.push(dated.clone());
        let problems = dates(&entries, today(), None);
        assert!(problems.is_empty(), "{problems:?}");
        let problems = dates(&entries, "2026-12-02".parse().unwrap(), None);
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].1.code, codes::W_ALLOW_EXPIRED);
        // The day it expires is still fine.
        assert!(dates(&entries, "2026-12-01".parse().unwrap(), None).is_empty());
        let problems = dates(&entries, today(), Some("2026-11-22".parse().unwrap()));
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].1.code, codes::W_ALLOW_REVIEW);
        assert!(dates(&entries, today(), Some(today())).is_empty());

        let soon = expiring(&entries, today(), EXPIRING_DAYS);
        assert_eq!(soon.len(), 1);
        assert_eq!(soon[0].days_left, 10);
        let summary = summary(&entries, today(), None);
        assert_eq!(summary.total, 2);
        assert_eq!(summary.by_check["protected-exports"], 2);
        assert_eq!(summary.permanent.len(), 1);
        assert_eq!(summary.expiring.len(), 1);
        assert!(expiring(&entries, "2026-12-02".parse().unwrap(), 30).is_empty());

        let (kept, problems) = without_duplicates(entries.clone());
        assert!(problems.is_empty());
        assert_eq!(kept, entries);
    }

    #[test]
    fn line_numbers_and_parse_errors() {
        assert_eq!(line_of("a\nb\nc", 4), 3);
        let (_, problems) = parse_build("[[allow]\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].line, Some(1));
        let (entries, problems) = parse_build("");
        assert!(entries.is_empty() && problems.is_empty());
    }

    /// A vendor tree with the root vendor `lunar` (feature `core/a`) and
    /// its member `lunar-x` in `oems/x` (feature `oems/x/b`).
    fn vendor_tree(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("lunar-allow-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}"
            )
        };
        fs::create_dir_all(root.join("oems/x")).unwrap();
        fs::write(
            root.join("vendor.toml"),
            vendor_toml("lunar", "", "members = [\"oems/x\"]\n"),
        )
        .unwrap();
        fs::write(
            root.join("oems/x/vendor.toml"),
            vendor_toml("lunar-x", "oems/x", "requires = [\"lunar\"]\n"),
        )
        .unwrap();
        for id in ["core/a", "oems/x/b"] {
            let dir = root.join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("manifest.toml"), format!(
                "schema = 2\nname = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
            )).unwrap();
            fs::write(
                dir.join("a.c"),
                "// SPDX-License-Identifier: GPL-2.0-only\n",
            )
            .unwrap();
        }
        root
    }

    fn vendor_entry(vendor: &str, scope: &str) -> Entry {
        Entry {
            kind: Kind::Allow,
            check: "some-vendor-check".to_string(),
            scope: scope.to_string(),
            item: None,
            reason: "a reason".to_string(),
            expires: Expiry::On(today()),
            permanent_reason: None,
            reviewed: None,
            value: None,
            items: BTreeMap::new(),
            pins: None,
            vendor: Some(vendor.to_string()),
            file: "allow/x.toml".to_string(),
            line: Some(1),
            standard_reasons: Default::default(),
        }
    }

    #[test]
    fn a_staged_build_reads_the_allow_dirs_of_lunar_alone() {
        let root = vendor_tree("other-repository");
        let mut index = VendorIndex::from_dir(&root).unwrap();
        crate::build::index::test_add_repository(
            &mut index,
            "acme",
            "acme",
            &[("acme-oem", "acme/oem", &["acme"])],
        );
        let ids: Vec<String> = vendors_of(&index).into_iter().map(|v| v.id).collect();
        assert_eq!(ids, ["lunar", "lunar-x"]);
        // lunar's root entry stays lunar's, read once.
        fs::create_dir_all(root.join("allow")).unwrap();
        fs::write(
            root.join("allow/kmi.toml"),
            pin_entry("crc-pin", "core/a", "demo = \"0x0badf00d\""),
        )
        .unwrap();
        let view = crate::build::staged::StagedView::single(&root, vendors_of(&index));
        let (entries, problems) =
            staged_entries(&view, ProviderScope::of_index(&index), today()).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].vendor.as_deref(), Some("lunar"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_glob_may_not_reach_into_another_repository() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[]);
        crate::build::index::test_add_repository(&mut index, "acme", "acme", &[]);
        let found = scope_owner_problem(&vendor_entry("lunar", "**/a.c"), &index).unwrap();
        assert!(
            found
                .message
                .contains("reaches into acme/, which belongs to vendor \"acme\""),
            "{}",
            found.message
        );
    }

    #[test]
    fn vendor_entries_name_only_their_own_vendor() {
        let root = vendor_tree("owner");
        let index = VendorIndex::from_dir(&root).unwrap();
        for (vendor, scope, problem) in [
            ("lunar", "core/a", None),
            ("lunar", "core/*.c", None),
            ("lunar-x", "oems/x/b", None),
            ("lunar-x", "oems/x/**", None),
            ("lunar", "oems/x/b", Some("belongs to vendor \"lunar-x\"")),
            ("lunar-x", "core/a", Some("belongs to vendor \"lunar\"")),
            ("lunar", "oems/*/b/a.c", Some("reaches into oems/x/")),
            ("lunar", "**/a.c", Some("reaches into oems/x/")),
        ] {
            let found = scope_owner_problem(&vendor_entry(vendor, scope), &index);
            match (problem, found) {
                (None, None) => {}
                (Some(expected), Some(found)) => {
                    assert_eq!(found.code, codes::E_ALLOW_SCHEMA);
                    assert!(
                        found.message.contains(expected),
                        "{scope}: {}",
                        found.message
                    );
                }
                (expected, found) => {
                    panic!("{vendor} {scope}: expected {expected:?}, got {found:?}")
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lunar_kernel_api_takes_only_the_provider_as_its_scope() {
        let text = |scope: &str| {
            format!(
                "allow = [\n  {{ check = \"lunar-kernel-api\", scope = \"{scope}\", item = \"kernel::sync\", reason = \"r\", expires = \"2027-01-01\" }},\n]\n"
            )
        };
        let messages = |scope: &str, provider: ProviderScope<'_>| {
            let (entries, problems) = parse(
                &text(scope),
                "allow/lunar-kernel-api.toml",
                Some("lunar"),
                provider,
                today(),
            );
            assert_eq!(entries.len() + problems.len(), 1, "{problems:?}");
            assert!(problems.iter().all(|p| p.code == codes::E_ALLOW_SCHEMA));
            problems.into_iter().map(|p| p.message).collect::<Vec<_>>()
        };
        let lunar = ProviderScope::Is("rust/lunar");
        assert!(messages("rust/lunar", lunar).is_empty());
        assert_eq!(
            messages("core/a", lunar),
            [r#"scope "core/a": check "lunar-kernel-api" knows only rust/lunar"#]
        );
        // Another provider: its own ID is the scope, rust/lunar is not.
        let other = ProviderScope::Is("core/rt");
        assert!(messages("core/rt", other).is_empty());
        assert_eq!(
            messages("rust/lunar", other),
            [r#"scope "rust/lunar": check "lunar-kernel-api" knows only core/rt"#]
        );
        // No provider: no scope.
        assert_eq!(
            messages("rust/lunar", ProviderScope::None),
            [
                r#"scope "rust/lunar": check "lunar-kernel-api" knows only the feature that provides rust_runtime, and no feature provides rust_runtime"#
            ]
        );
        // Without an index the scope is not judged.
        assert!(messages("core/a", ProviderScope::Unknown).is_empty());
    }

    #[test]
    fn vendor_entries_judge_the_kernel_api_scope_by_the_index_provider() {
        let root = vendor_tree("kernel-api-scope");
        let manifest = fs::read_to_string(root.join("core/a/manifest.toml")).unwrap();
        // core/c: a feature of the root vendor that does not provide the runtime.
        fs::create_dir_all(root.join("core/c")).unwrap();
        fs::write(
            root.join("core/c/manifest.toml"),
            manifest.replace("core/a", "core/c"),
        )
        .unwrap();
        let read = |scopes: &[&str]| {
            fs::create_dir_all(root.join("allow")).unwrap();
            let entries: String = scopes
                .iter()
                .map(|scope| format!("  {{ check = \"lunar-kernel-api\", scope = \"{scope}\", item = \"kernel::sync\", reason = \"r\", expires = \"2027-01-01\" }},\n"))
                .collect();
            fs::write(
                root.join("allow/lunar-kernel-api.toml"),
                format!("allow = [\n{entries}]\n"),
            )
            .unwrap();
            let index = VendorIndex::from_dir(&root).unwrap();
            let owner_of = |id: &str| index.vendor_of(id).to_string();
            let (entries, problems) = vendor_entries(
                &root,
                &vendors_of(&index),
                &owner_of,
                ProviderScope::of_index(&index),
                today(),
            )
            .unwrap();
            assert!(problems.iter().all(|p| p.code == codes::E_ALLOW_SCHEMA));
            (
                entries.into_iter().map(|e| e.scope).collect::<Vec<_>>(),
                problems.into_iter().map(|p| p.message).collect::<Vec<_>>(),
            )
        };
        // Without a provider no entry is valid.
        let (kept, problems) = read(&["core/a"]);
        assert!(kept.is_empty());
        assert_eq!(
            problems,
            [
                r#"scope "core/a": check "lunar-kernel-api" knows only the feature that provides rust_runtime, and no feature provides rust_runtime"#
            ]
        );
        // core/a provides the runtime under its own ID: the other feature of
        // the same vendor and rust/lunar are rejected.
        fs::write(
            root.join("core/a/manifest.toml"),
            format!(
                "{manifest}[provides]\nrust_runtime = {{ plugin = \"rt\", crates = [\"rt\"], ctypes_prefix = \"::rt::ffi\", legacy_lookup = \"rt_lookup\", ext_feature = \"core/c\", ext_layout = \"ext_layout.rs\" }}\n"
            ),
        )
        .unwrap();
        let (kept, problems) = read(&["core/a", "core/c", "rust/lunar"]);
        assert_eq!(kept, ["core/a"]);
        assert_eq!(
            problems,
            [
                r#"scope "core/c": check "lunar-kernel-api" knows only core/a"#,
                r#"scope "rust/lunar": check "lunar-kernel-api" knows only core/a"#,
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn vendor_scopes_that_no_longer_exist_are_unused() {
        let root = vendor_tree("exists");
        let index = VendorIndex::from_dir(&root).unwrap();
        let tree = VendorTree {
            root: &root,
            index: &index,
            repo: crate::config::LUNAR_VENDOR,
        };
        let files = list_files(&root).unwrap();
        let check = |scope| Check {
            name: "some-vendor-check",
            kind: Kind::Allow,
            owner: Owner::Vendor,
            scope,
            item: ItemRule::Optional,
            scopes: None,
            provider_only: false,
            items: None,
            budget: BudgetRule::None,
            pin: PinRule::None,
            expiry: ExpiryRule::Any,
        };
        let build_root = Path::new("/nonexistent");
        for (rule, scope, exists) in [
            (ScopeRule::Feature, "core/a", true),
            (ScopeRule::Feature, "core/gone", false),
            (ScopeRule::Path { glob: false }, "oems/x/b/a.c", true),
            (ScopeRule::Path { glob: false }, "oems/x/b/gone.c", false),
            (ScopeRule::Path { glob: true }, "core/**/*.c", true),
            (ScopeRule::Path { glob: true }, "core/**/*.rs", false),
        ] {
            let entry = vendor_entry("lunar", scope);
            assert_eq!(
                scope_exists(&check(rule), &entry, build_root, Some(&tree), Some(&files)),
                exists,
                "{scope}"
            );
        }
        // Without the vendor tree nothing of a vendor's exists.
        let entry = vendor_entry("lunar", "core/a");
        assert!(!scope_exists(
            &check(ScopeRule::Feature),
            &entry,
            build_root,
            None,
            None
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_index_knows_which_vendors_hold_entries() {
        let root = vendor_tree("dirs");
        let index = VendorIndex::from_dir(&root).unwrap();
        assert!(index.allow_dirs.is_empty());
        for dir in ["allow", "oems/x/allow"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("unsafe.toml"), "").unwrap();
        }
        let index = VendorIndex::from_dir(&root).unwrap();
        assert_eq!(index.allow_dirs, ["", "oems/x"]);
        assert_eq!(
            vendors_of(&index),
            [("lunar", ""), ("lunar-x", "oems/x")].map(|(id, dir)| VendorAllow {
                id: id.to_string(),
                dir: dir.to_string(),
            })
        );
        // A locked build reads the index of a commit.
        let tmp = std::env::temp_dir();
        let git = |args: &[&str]| crate::infra::git::run_in(&tmp, &root, args).unwrap();
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "t",
        ]);
        let index = VendorIndex::from_commit(&tmp, &root, "HEAD").unwrap();
        assert_eq!(index.allow_dirs, ["", "oems/x"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_repeated_entry_is_reported_and_counted_once() {
        let (mut entries, problems) = parse_build(PERMANENT);
        assert!(problems.is_empty());
        let mut repeat = entries[0].clone();
        repeat.file = "allow/other.toml".to_string();
        repeat.line = Some(7);
        entries.push(repeat);
        let (kept, problems) = without_duplicates(entries);
        assert_eq!(kept.len(), 1);
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].1.message.contains(
                "listed more than once: the entry at allow/build.toml:2 is in effect, this repeat at allow/other.toml:7 is ignored"
            ),
            "{problems:?}"
        );
    }

    #[test]
    fn format_checks_take_paths_and_their_own_expiry() {
        let entry = |check: &str, scope: &str, item: Option<&str>, expires: &str| {
            let mut text = format!(
                "allow = [\n  {{\n    check = \"{check}\",\n    expires = \"{expires}\",\n"
            );
            if let Some(item) = item {
                text.push_str(&format!("    item = \"{item}\",\n"));
            }
            if expires == NEVER {
                text.push_str("    permanent_reason = \"p\",\n");
            }
            text.push_str("    reason = \"r\",\n");
            if expires == NEVER {
                text.push_str("    reviewed = \"2026-11-21\",\n");
            }
            text.push_str(&format!("    scope = \"{scope}\",\n  }},\n]\n"));
            text
        };
        let vendor = |text: &str| {
            parse(
                text,
                "allow/format.toml",
                Some("lunar"),
                ProviderScope::Is("rust/lunar"),
                today(),
            )
        };
        for (check, scope, item, expires) in [
            (IMPORTED, "kernel/a/*.c", None, NEVER),
            ("fmt:all", "tests/fixtures/**", None, NEVER),
            ("fmt:doc-lang", "oems/**", None, NEVER),
            ("fmt:checkpatch", "core/a/a.c", None, "2027-03-31"),
            (
                "fmt:checkpatch",
                ALL_FILES,
                Some("LINUX_VERSION_CODE"),
                NEVER,
            ),
            (
                "fmt:checkpatch",
                "core/a/a.c",
                Some("SPLIT_STRING"),
                "2027-03-31",
            ),
            ("fmt:clang-format", "core/a/a.h", None, "2027-03-31"),
            ("fmt:rustfmt", "core/a/*.rs", None, "2027-03-31"),
            ("fmt:toml", "core/a/a.toml", None, "2027-03-31"),
            ("fmt:header-stub", "core/a/a.h", None, "2027-03-31"),
            ("fmt:c-extern", "core/a/a.c", None, "2027-03-31"),
            ("fmt:include-path", "core/a/a.c", None, "2027-03-31"),
            ("fmt:include-guard", "core/a/a.h", None, "2027-03-31"),
        ] {
            let (entries, problems) = vendor(&entry(check, scope, item, expires));
            assert!(problems.is_empty(), "{check} {scope}: {problems:?}");
            assert_eq!(entries.len(), 1);
        }
        for (check, scope, item, expires, expected) in [
            (
                IMPORTED,
                "kernel/a/*.c",
                None,
                "2027-03-31",
                "takes only expires = \"never\"",
            ),
            ("fmt:all", "a/**", None, "2027-03-31", "takes only expires"),
            (
                "fmt:doc-lang",
                "oems/**",
                None,
                "2027-03-31",
                "takes only expires",
            ),
            (IMPORTED, "kernel/a/*.c", Some("x"), NEVER, "takes no item"),
            (
                "fmt:checkpatch",
                "core/a/a.c",
                None,
                NEVER,
                "without an item needs a date",
            ),
            (
                "fmt:clang-format",
                "core/a/a.h",
                None,
                NEVER,
                "needs a date",
            ),
            (
                "fmt:c-extern",
                "core/a/a.c",
                Some("x"),
                "2027-03-31",
                "takes no item",
            ),
            (
                "fmt:include-path",
                "core/a/a.c",
                None,
                NEVER,
                "needs a date",
            ),
            (
                "fmt:include-guard",
                "core/a/a.h",
                Some("x"),
                "2027-03-31",
                "takes no item",
            ),
            (
                "fmt:checkpatch",
                "core/a/a.c",
                Some("SPLIT_*"),
                "2027-03-31",
                "without wildcards",
            ),
            ("fmt:all", "../a/**", None, NEVER, "relative"),
            ("fmt:all", "a/[", None, NEVER, "scope"),
        ] {
            let (entries, problems) = vendor(&entry(check, scope, item, expires));
            assert!(entries.is_empty(), "{check} {scope}");
            assert!(
                problems.iter().all(|p| p.code == codes::E_ALLOW_SCHEMA),
                "{problems:?}"
            );
            assert!(
                problems.iter().any(|p| p.message.contains(expected)),
                "{check} {scope}: {expected}: {problems:?}"
            );
        }
        // Only fmt:doc-lang is also a project check.
        let (entries, problems) = parse(
            &entry("fmt:doc-lang", "docs/**", None, NEVER),
            "allow/format.toml",
            None,
            ProviderScope::Is("rust/lunar"),
            today(),
        );
        assert!(problems.is_empty() && entries.len() == 1, "{problems:?}");
        let (_, problems) = parse_build(&entry(IMPORTED, "a/*.c", None, NEVER));
        assert!(
            problems[0].message.contains("belongs in a vendor's allow/"),
            "{problems:?}"
        );
        // The format scripts read only format.toml, so the entries live there.
        for (check, file) in [
            (IMPORTED, "allow/unsafe.toml"),
            ("fmt:all", "oems/x/allow/extra.toml"),
            ("fmt:doc-lang", "allow/format.toml.d/a.toml"),
        ] {
            let (entries, problems) = parse(
                &entry(check, "a/**", None, NEVER),
                file,
                Some("lunar"),
                ProviderScope::Is("rust/lunar"),
                today(),
            );
            assert!(entries.is_empty(), "{check} in {file}");
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].code, codes::E_ALLOW_SCHEMA);
            assert!(
                problems[0].message.contains(&format!(
                    "check {check:?} belongs in allow/format.toml, the only entry file the format scripts read, not in {file}"
                )),
                "{problems:?}"
            );
        }
        let (_, problems) = parse_build(&entry("fmt:doc-lang", "docs/**", None, NEVER));
        assert!(
            problems[0].message.contains("belongs in allow/format.toml"),
            "{problems:?}"
        );
    }

    #[test]
    fn the_all_files_scope_names_the_files_of_the_holding_vendor() {
        let root = vendor_tree("all-files");
        let index = VendorIndex::from_dir(&root).unwrap();
        let owner_of = |path: &str| index.vendor_of(path).to_string();
        let entry = |vendor: &str, scope: &str| Entry {
            check: "fmt:checkpatch".to_string(),
            item: Some("LINUX_VERSION_CODE".to_string()),
            ..vendor_entry(vendor, scope)
        };
        // `**` reaches into no other vendor; any other glob still must not.
        assert!(scope_owner_problem(&entry("lunar", ALL_FILES), &index).is_none());
        assert!(scope_owner_problem(&entry("lunar-x", ALL_FILES), &index).is_none());
        assert!(scope_owner_problem(&entry("lunar", "**/a.c"), &index).is_some());
        for (vendor, path, covered) in [
            ("lunar", "core/a/a.c", true),
            ("lunar", "oems/x/b/a.c", false),
            ("lunar-x", "oems/x/b/a.c", true),
            ("lunar-x", "core/a/a.c", false),
        ] {
            assert_eq!(
                covers(&entry(vendor, ALL_FILES), path, &owner_of),
                covered,
                "{vendor} {path}"
            );
        }
        let mut build = entry("lunar", ALL_FILES);
        build.vendor = None;
        assert!(covers(&build, "oems/x/b/a.c", &owner_of));
        assert!(covers(
            &entry("lunar", "core/*/a.c"),
            "core/a/a.c",
            &owner_of
        ));
        assert!(covers(
            &entry("lunar", "core/a/a.c"),
            "core/a/a.c",
            &owner_of
        ));
        assert!(!covers(
            &entry("lunar", "core/a/a.c"),
            "core/a/b.c",
            &owner_of
        ));

        // A vendor's `**` exists while the vendor has a file; a glob that matches no file
        // is unused.
        let tree = VendorTree {
            root: &root,
            index: &index,
            repo: crate::config::LUNAR_VENDOR,
        };
        let files = list_files(&root).unwrap();
        let known = check("fmt:checkpatch").unwrap();
        let build_root = Path::new("/nonexistent");
        for (vendor, scope, exists) in [
            ("lunar", ALL_FILES, true),
            ("lunar-x", ALL_FILES, true),
            ("lunar", "core/**/*.c", true),
            ("lunar", "core/**/*.rs", false),
            ("lunar-x", "oems/x/**/*.h", false),
        ] {
            assert_eq!(
                scope_exists(
                    known,
                    &entry(vendor, scope),
                    build_root,
                    Some(&tree),
                    Some(&files)
                ),
                exists,
                "{vendor} {scope}"
            );
        }
        // The member's `**` passes the ownership check of the build's reader.
        fs::create_dir_all(root.join("oems/x/allow")).unwrap();
        fs::write(
            root.join("oems/x/allow/format.toml"),
            "allow = [\n  {\n    check = \"fmt:checkpatch\",\n    expires = \"never\",\n    item = \"LINUX_VERSION_CODE\",\n    permanent_reason = \"p\",\n    reason = \"r\",\n    reviewed = \"2026-11-21\",\n    scope = \"**\",\n  },\n]\n",
        )
        .unwrap();
        let (entries, problems) = vendor_entries(
            &root,
            &vendors_of(&index),
            &owner_of,
            ProviderScope::of_index(&index),
            today(),
        )
        .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].vendor.as_deref(), Some("lunar-x"));
        // The root vendor's `**` entry for the same type is another entry, not a repeat.
        fs::create_dir_all(root.join("allow")).unwrap();
        fs::copy(
            root.join("oems/x/allow/format.toml"),
            root.join("allow/format.toml"),
        )
        .unwrap();
        let (entries, problems) = vendor_entries(
            &root,
            &vendors_of(&index),
            &owner_of,
            ProviderScope::of_index(&index),
            today(),
        )
        .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries.len(), 2);
        // Top-level hidden files are files of the tree; hidden directories are not.
        fs::write(root.join(".rustfmt.toml"), "").unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/config"), "").unwrap();
        let files = list_files(&root).unwrap();
        assert!(files.contains(&".rustfmt.toml".to_string()), "{files:?}");
        assert!(!files.iter().any(|f| f.starts_with(".git/")), "{files:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_expired_entry_is_no_longer_in_force() {
        let entry = |expires| Entry {
            expires,
            ..vendor_entry("lunar", "core/a")
        };
        let today: Date = "2026-12-04".parse().unwrap();
        let dated = |d: &str| entry(Expiry::On(d.parse().unwrap()));
        assert!(entry(Expiry::Never).in_force(today));
        assert!(dated("2026-12-04").in_force(today));
        assert!(!dated("2026-12-03").in_force(today));
        let kept = in_force(vec![dated("2026-12-03"), dated("2027-01-01")], today);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].expires, Expiry::On("2027-01-01".parse().unwrap()));
    }
}
