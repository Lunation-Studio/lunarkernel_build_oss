// SPDX-License-Identifier: Apache-2.0
//! `manifest.toml` (what a feature is, where it comes from, how it enters the
//! kernel, the values it sets) and `subsystem.toml`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use toml::{Spanned, Value};

use crate::build::capability::Capability;
use crate::build::runtime::Selector;
use crate::build::vendor_manifest::Visibility;
use crate::config::FeatureMode;
use crate::source::version::Date;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    /// The module authors; a module whose sources state their own takes
    /// those ([`super::derive::modinfo`]).
    pub authors: Option<Vec<String>>,
    /// The license of the feature's files. A feature with a module may
    /// leave it out: the SPDX headers of its sources give it
    /// ([`Self::derived_spdx`]).
    pub license: Option<License>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// The plugin whose build hooks drive the feature: only its hooks
    /// select it, set its options and write its `generated` files, and the
    /// profile and the board layers do not name it. A plugin that the
    /// feature's own vendor (root or member) declares in vendor.toml.
    pub plugin: Option<String>,
    /// Who may receive the feature; without it the feature takes the
    /// visibility of its vendor.
    pub visibility: Option<Visibility>,
    pub origin: Origin,
    /// `[support]`; its lists may be left out where the feature's directory
    /// gives them ([`super::derive::directory`]).
    #[serde(default)]
    pub support: Support,
    #[serde(default)]
    pub relations: Relations,
    /// `[stock]`: the stock modules the feature stands in for and the ones
    /// whose exports it uses.
    #[serde(default)]
    pub stock: Stock,
    #[serde(default)]
    pub integrate: Integrate,
    /// Values set when the feature is enabled, in file order after sorting
    /// by span: lower-case keys are this feature's options, upper-case keys
    /// kernel symbols.
    #[serde(default)]
    pub preset: BTreeMap<String, Spanned<Value>>,
    #[serde(default)]
    pub kmi: Kmi,
    #[serde(default)]
    pub abi: Abi,
    /// What the feature needs of the phone's boot environment.
    #[serde(default)]
    pub boot: Boot,
    /// The run-time parameters of the feature's module, by name (without
    /// the module prefix).
    #[serde(default)]
    pub params: BTreeMap<String, Spanned<Param>>,
    #[serde(default)]
    pub test: Test,
    #[serde(default)]
    pub provides: Provides,
    /// `[unsafe]`: the feature weakens a kernel check, and only the
    /// profile key `[unsafe] <key>` that a plugin registers selects it.
    #[serde(default, rename = "unsafe")]
    pub unsafe_marker: Option<UnsafeMarker>,
    /// Extension areas (`task`, `signal`, `rq`), read by
    /// [`crate::build::ext::Ext::parse`] so that its rules report `E-EXT`.
    pub ext: Option<toml::Table>,
    /// The SPDX expression that the sources' headers give when `[license]`
    /// is left out ([`super::derive::modinfo`]).
    #[serde(skip)]
    pub derived_spdx: Option<String>,
}

impl Manifest {
    /// Parse the manifest and report the byte offset of a rejected field.
    pub fn parse(text: &str) -> Result<Self, (String, Option<usize>)> {
        toml::from_str(text).map_err(|err| {
            if let Some(span) = removed_description(text) {
                return (
                    "manifest.toml no longer takes `description`. Write it as the first paragraph of README.md.".into(),
                    Some(span.start),
                );
            }
            (
                err.message().trim_end().to_string(),
                err.span().map(|s| s.start),
            )
        })
    }

    /// Recover an otherwise valid definition for diagnostics after rejecting
    /// its old top-level description.
    pub(super) fn recover_removed_description(text: &str) -> Option<Self> {
        let span = removed_description(text)?;
        let mut stripped = text.to_string();
        let blank: String = text.as_bytes()[span.clone()]
            .iter()
            .map(|&byte| if byte == b'\n' { '\n' } else { ' ' })
            .collect();
        stripped.replace_range(span, &blank);
        toml::from_str(&stripped).ok()
    }

    /// The default SPDX expression of the feature's files: `license.spdx`,
    /// else the one its sources' headers give; `None` when neither is
    /// known.
    pub fn spdx(&self) -> Option<&str> {
        self.license
            .as_ref()
            .map(|l| l.spdx.as_str())
            .or(self.derived_spdx.as_deref())
    }

    /// The SPDX expression that applies to the feature file `path`: the
    /// longest `license.files` key that is the path or a directory (ending
    /// in `/`) above it, else [`Self::spdx`]. Normalized.
    pub fn spdx_of(&self, path: &str) -> Option<String> {
        let files = self.license.as_ref().map(|l| &l.files);
        files
            .into_iter()
            .flatten()
            .filter(|(key, _)| match key.strip_suffix('/') {
                Some(dir) => path.starts_with(&format!("{dir}/")),
                None => *key == path,
            })
            .max_by_key(|(key, _)| key.len())
            .map(|(_, spdx)| spdx.as_str())
            .or(self.spdx())
            .map(normalize_spdx)
    }

    /// The parsed `[ext]` section; `None` without one.
    pub fn ext(&self) -> Option<Result<crate::build::ext::Ext, Vec<String>>> {
        self.ext.as_ref().map(crate::build::ext::Ext::parse)
    }

    /// The `[preset]` entries in the order they are written.
    pub fn preset_in_order(&self) -> Vec<(&String, &Spanned<Value>)> {
        let mut entries: Vec<_> = self.preset.iter().collect();
        entries.sort_by_key(|(_, value)| value.span().start);
        entries
    }
}

/// The span of the old top-level description for the migration diagnostic.
fn removed_description(text: &str) -> Option<std::ops::Range<usize>> {
    let root = toml::de::DeTable::parse(text).ok()?;
    let (key, value) = root.get_ref().get_key_value("description")?;
    Some(key.span().start..value.span().end)
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct License {
    pub spdx: String,
    /// Relative path (a directory when it ends with `/`) to the SPDX
    /// expression of the files that differ from `spdx`.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OriginKind {
    Original,
    Backport,
    Reverse,
    Import,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub kind: OriginKind,
    /// Whose code it is; for non-original code left out where the feature
    /// gives it ([`super::derive::directory`]).
    pub vendor: Option<String>,
    /// What the code is based on; for a backport left out where every
    /// patch names the commit it was cherry-picked from
    /// ([`super::derive::basis`]).
    #[serde(default)]
    pub basis: Vec<String>,
    /// Implementations an original feature consulted for ideas, one entry
    /// each: who wrote it, what it is and where to find it. The code itself
    /// is ours; code rewritten from someone else's is not original.
    #[serde(default)]
    pub reference: Vec<String>,
}

/// `[support]`: the KMI branches and modes of the feature. Left out, the
/// branches are the directories of `patches/` and the modes of a feature
/// without objects are `["builtin"]` ([`super::derive::directory`]).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Support {
    #[serde(default)]
    pub modes: Vec<FeatureMode>,
    #[serde(default)]
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relations {
    #[serde(default)]
    pub requires: Vec<String>,
    /// Optional builtin providers; module sources retain requires membership rules,
    /// except for built-in-only targets that replace no stock module.
    #[serde(default)]
    pub optional: Vec<String>,
    /// Active peers, without Kconfig, ordering or mode constraints.
    #[serde(default)]
    pub corequires: Vec<String>,
    /// Ordering constraints, applied only when the target is selected too.
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
}

/// `[stock]`: how the feature relates to the stock modules of the phone.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stock {
    /// The stock modules the feature stands in for: `true` for the modules
    /// it builds itself, or their names.
    pub replaces: Option<Replaces>,
    /// Stock modules (or SoC modules rebuilt from the SoC tree) whose
    /// exports the feature's module uses.
    #[serde(default)]
    pub uses: Vec<String>,
}

impl Stock {
    /// The stock modules the feature replaces; `objects` are the names of
    /// the objects it builds, which `replaces = true` stands for.
    pub fn replaced<'a>(&self, objects: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        match &self.replaces {
            None | Some(Replaces::Own(false)) => Vec::new(),
            Some(Replaces::Own(true)) => objects.into_iter().map(str::to_string).collect(),
            Some(Replaces::Names(names)) => names.clone(),
        }
    }
}

/// `[stock] replaces`: `true` (or `false`) or a list of module names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replaces {
    /// `true`: every module the feature builds; `false`: none.
    Own(bool),
    Names(Vec<String>),
}

impl<'de> Deserialize<'de> for Replaces {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Replaces;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("true for the modules the feature builds, or an array of module names")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Replaces, E> {
                Ok(Replaces::Own(value))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Replaces, A::Error> {
                let mut names = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    names.push(name);
                }
                Ok(Replaces::Names(names))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `[boot]`: what the feature needs of the boot environment of the phone it
/// runs on, checked against the merged command line and the stock snapshot.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boot {
    /// Kernel command line parameter to its requirement.
    #[serde(default)]
    pub cmdline: BTreeMap<String, Spanned<CmdlineRequirement>>,
    /// Device tree compatible strings, shaped like a `depends` of
    /// config.toml without `expr`.
    pub dt_compatible: Option<Spanned<DtCompatible>>,
    /// The KMI branches of the stock kernel the feature fits.
    #[serde(default)]
    pub stock_branches: Vec<String>,
    /// The stock OS versions the feature fits, as `<brand>/<os>`.
    #[serde(default)]
    pub stock_os: Vec<String>,
    /// The device IDs the driver itself probes, compared with the aliases
    /// of the built module.
    pub binds: Option<Spanned<Binds>>,
}

impl Boot {
    pub fn is_empty(&self) -> bool {
        self.cmdline.is_empty()
            && self.dt_compatible.is_none()
            && self.stock_branches.is_empty()
            && self.stock_os.is_empty()
            && self.binds.is_none()
    }
}

/// `[boot] binds`: the OF compatible strings, I2C and SPI device names a
/// driver probes, or `none` with the reason a feature that only reads
/// hardware information probes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binds {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub of: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub i2c: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spi: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub none: Option<String>,
}

impl Binds {
    /// The buses and their IDs, in the order `of`, `i2c`, `spi`.
    pub fn buses(&self) -> [(&'static str, &[String]); 3] {
        [("of", &self.of), ("i2c", &self.i2c), ("spi", &self.spi)]
    }
}

/// One requirement on a command line parameter: exactly one of the keys.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmdlineRequirement {
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub equals: Option<String>,
    pub present: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DtCompatible {
    #[serde(default)]
    pub all: Vec<String>,
    #[serde(default)]
    pub any: Vec<String>,
    #[serde(default)]
    pub not: Vec<String>,
}

/// The type of a run-time parameter.
pub use lunar_plugin_api::scan::ParamType;

/// The name lunar writes for a [`ParamType`].
pub trait ParamTypeExt {
    fn as_str(&self) -> &'static str;
}

impl ParamTypeExt for ParamType {
    fn as_str(&self) -> &'static str {
        match self {
            ParamType::Bool => "bool",
            ParamType::Int => "int",
            ParamType::Uint => "uint",
            ParamType::String => "string",
            ParamType::Enum => "enum",
        }
    }
}

/// A `[params]` entry: a parameter of the feature's module. `type`, `perm`,
/// `object`, `default` and `description` can be derived from the sources
/// ([`crate::build::manifest::derive::params`]). A declaration with no
/// written entry gets one implicitly.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    #[serde(rename = "type")]
    pub kind: Option<ParamType>,
    /// The values of an `enum`.
    pub values: Option<Vec<String>>,
    /// The value the code uses when the command line does not set one.
    pub default: Option<Value>,
    /// The permission the code declares the parameter with.
    pub perm: Option<i64>,
    /// A device must give a value.
    #[serde(default)]
    pub required: bool,
    /// The user-visible description of the parameter.
    pub description: Option<String>,
    /// A `module_param_array`: the value is a list.
    #[serde(default)]
    pub array: bool,
    /// The build.toml object whose module has the parameter; needed when
    /// the feature builds more than one.
    pub object: Option<String>,
    #[serde(skip)]
    pub(crate) builtin_name: Option<String>,
    /// The first declaration's feature-relative file and line for an implicit entry.
    #[serde(skip)]
    pub(super) implicit: Option<(String, usize)>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Integrate {
    /// Branch to patch paths, relative to the feature directory: the files
    /// of `patches/<branch>/` in name order ([`super::derive::directory`]).
    #[serde(default)]
    pub patches: BTreeMap<String, Vec<String>>,
    /// Kernel tree path to feature path: the written entries and the
    /// headers of `include/` ([`super::derive::directory`]).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Kernel config values (`CONFIG_X` to the text after `=`) that every
    /// module group of the build gets while the feature is selected, in
    /// file order by span.
    #[serde(default)]
    pub module_group_config: BTreeMap<String, Spanned<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kmi {
    #[serde(default)]
    pub slots: Vec<String>,
    /// Exports whose CRC the feature sets on purpose: symbol to CRC and why.
    #[serde(default)]
    pub crc_overrides: BTreeMap<String, CrcOverride>,
}

impl Kmi {
    /// The CRC of each `crc_overrides` symbol whose entry is in force on
    /// `today`, also of one in the old form (which the check rejects). An
    /// expired override declares nothing: the official CRC applies again.
    pub fn override_crcs(&self, today: Date) -> BTreeMap<String, String> {
        self.crc_overrides
            .iter()
            .filter_map(|(symbol, entry)| {
                let crc = match entry {
                    CrcOverride::Bare(crc) => crc,
                    CrcOverride::Entry { crc, fact } => {
                        if !fact.in_force(today) {
                            return None;
                        }
                        crc
                    }
                };
                Some((symbol.clone(), crc.clone()))
            })
            .collect()
    }
}

/// The fields of an exemption entry (docs/en/spec/allow.md) on a fact of
/// `[kmi]`; the check validates them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KmiFact {
    pub reason: String,
    pub expires: String,
    pub permanent_reason: Option<String>,
    pub reviewed: Option<String>,
}

impl KmiFact {
    /// Whether the fact still applies on `today`: `never`, or a date that
    /// has not passed. A malformed date counts as in force; the check
    /// reports it as an error.
    pub fn in_force(&self, today: Date) -> bool {
        self.expires
            .parse::<Date>()
            .map_or(true, |date| date >= today)
    }
}

/// A `crc_overrides` value: `{ crc, reason, expires, permanent_reason?,
/// reviewed? }`. The old form, the CRC string alone, still parses so that
/// the check can name the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrcOverride {
    Bare(String),
    Entry { crc: String, fact: KmiFact },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCrcOverride {
    crc: String,
    reason: String,
    expires: String,
    permanent_reason: Option<String>,
    reviewed: Option<String>,
}

impl<'de> Deserialize<'de> for CrcOverride {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(crc) => Ok(CrcOverride::Bare(crc)),
            value => {
                let raw: RawCrcOverride = value.try_into().map_err(|err: toml::de::Error| {
                    serde::de::Error::custom(err.message().to_string())
                })?;
                Ok(CrcOverride::Entry {
                    crc: raw.crc,
                    fact: KmiFact {
                        reason: raw.reason,
                        expires: raw.expires,
                        permanent_reason: raw.permanent_reason,
                        reviewed: raw.reviewed,
                    },
                })
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Abi {
    #[serde(default)]
    pub sysfs: Vec<String>,
    #[serde(default)]
    pub proc: Vec<String>,
    #[serde(default)]
    pub debugfs: Vec<String>,
    #[serde(default)]
    pub cgroup: Vec<String>,
    #[serde(default)]
    pub ioctl: Vec<Ioctl>,
    #[serde(default)]
    pub dev: Vec<String>,
    #[serde(default)]
    pub module_param: Vec<String>,
    #[serde(default)]
    pub netlink: Vec<String>,
    #[serde(default)]
    pub reexports: Vec<String>,
    /// Module exports that built-in code of the feature lists for the legacy
    /// lookup of `rust/lunar` (`LUNAR_SYMBOL_GET_ALLOW`), as
    /// `<module>:<symbol>`, one per listing in the sources; the check
    /// compares them with the sources and the build with vmlinux.
    #[serde(default)]
    pub legacy_symbol_get: Vec<String>,
    /// Functions of the feature whose kCFI type word the build checks:
    /// function name to the expected word, `0x` and eight hex digits.
    #[serde(default)]
    pub kcfi_typeid: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ioctl {
    pub name: String,
    pub value: String,
    pub on: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Test {
    #[serde(default)]
    pub exists: Vec<String>,
    #[serde(default)]
    pub equals: BTreeMap<String, String>,
    #[serde(default)]
    pub absent: Vec<String>,
    #[serde(default)]
    pub expect: BTreeMap<String, Selector>,
    pub skip_reason: Option<String>,
}

/// `[unsafe]` of a manifest: the name of the `[unsafe]` profile key that
/// selects the feature and the unsafe effects the feature has; a profile, a
/// board layer or another feature's `requires` naming the feature is
/// `E-UNSAFE-DIRECT`, and a key that selects it declares at least these
/// effects.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsafeMarker {
    pub key: String,
    pub effects: Vec<String>,
}

/// Capability payloads are deliberately closed: adding an interface requires
/// agreement from both the build tool and the vendor repository.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provides {
    pub build_info: Option<EmptyProvider>,
    /// The Rust runtime: the lunar crates, the plugin that reads Rust
    /// sources and the configured runtime names
    /// ([`crate::build::rust_runtime`]).
    pub rust_runtime: Option<RustRuntime>,
    /// What older vendors declared instead of `rust_runtime`; read only to
    /// report it (`E-PROV`).
    pub rust_markers: Option<toml::Value>,
    /// Reserves the whole task vendor area after `task_struct` with its
    /// kernel patches, whatever the boot loader passes.
    pub task_vendor_area: Option<EmptyProvider>,
}

impl Provides {
    pub fn contains(&self, capability: Capability) -> bool {
        match capability {
            Capability::BuildInfo => self.build_info.is_some(),
            Capability::RustRuntime => self.rust_runtime.is_some(),
            Capability::TaskVendorArea => self.task_vendor_area.is_some(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyProvider {}

/// `[provides] rust_runtime`: checked by [`crate::build::rust_runtime::of`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustRuntime {
    /// The vendor plugin of the provider's vendor that answers `scan`.
    pub plugin: String,
    /// The runtime's crates; the first is the crate of `ctypes_prefix`.
    pub crates: Vec<String>,
    /// The bindgen `--ctypes-prefix`, such as `::lunar::ffi`.
    pub ctypes_prefix: String,
    /// The C function that looks up a legacy export.
    pub legacy_lookup: String,
    /// The feature that hosts the ext layout.
    pub ext_feature: String,
    /// The Rust layout file of the provider that lunar replaces, relative
    /// to the provider's directory.
    pub ext_layout: String,
}

/// `subsystem.toml` of an intermediate directory: a title and description
/// only, inherited by nothing. The file is optional, and so is `title`: the
/// directory name stands in for it (see [`Subsystem::title_or`]).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subsystem {
    pub title: Option<String>,
    pub description: Option<String>,
}

impl Subsystem {
    /// The title, or the last segment of `dir` when the file gives none.
    pub fn title_or(&self, dir: &str) -> String {
        self.title
            .clone()
            .unwrap_or_else(|| dir.rsplit('/').next().unwrap_or(dir).to_string())
    }

    pub fn parse(text: &str) -> Result<Self, (String, Option<usize>)> {
        toml::from_str(text).map_err(|err| {
            (
                err.message().trim_end().to_string(),
                err.span().map(|s| s.start),
            )
        })
    }
}

/// The `MODULE_LICENSE` string of an accepted `license.spdx` expression
/// (legacy forms such as `GPL-2.0+` normalized first, [`normalize_spdx`]).
pub fn module_license(spdx: &str) -> Option<&'static str> {
    Some(match normalize_spdx(spdx).as_str() {
        "GPL-2.0-only" | "GPL-2.0-or-later" => "GPL",
        "BSD-3-Clause OR GPL-2.0-only"
        | "GPL-2.0-only OR BSD-3-Clause"
        | "BSD-3-Clause OR GPL-2.0-or-later"
        | "GPL-2.0-or-later OR BSD-3-Clause" => "Dual BSD/GPL",
        "MIT OR GPL-2.0-only" | "GPL-2.0-only OR MIT" => "Dual MIT/GPL",
        _ => return None,
    })
}

/// An SPDX expression with the kernel's legacy GPL names replaced by the
/// current ones (`GPL-2.0` → `GPL-2.0-only`, `GPL-2.0+` →
/// `GPL-2.0-or-later`, the same for LGPL) and whitespace collapsed, for
/// comparing a source header with the manifest.
pub fn normalize_spdx(expression: &str) -> String {
    expression
        .split_whitespace()
        .map(|token| {
            let (open, rest) = split_leading(token, '(');
            let (core, close) = split_trailing(rest, ')');
            let core = match core {
                "GPL-1.0" | "GPL-2.0" | "GPL-3.0" | "LGPL-2.0" | "LGPL-2.1" | "LGPL-3.0" => {
                    format!("{core}-only")
                }
                _ => match core.strip_suffix('+') {
                    Some(base) if base.starts_with("GPL-") || base.starts_with("LGPL-") => {
                        format!("{base}-or-later")
                    }
                    _ => core.to_string(),
                },
            };
            format!("{open}{core}{close}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_leading(token: &str, c: char) -> (&str, &str) {
    let n = token.len() - token.trim_start_matches(c).len();
    token.split_at(n)
}

fn split_trailing(token: &str, c: char) -> (&str, &str) {
    let n = token.trim_end_matches(c).len();
    token.split_at(n)
}

/// The SPDX expression in the first three lines of a source file, and its
/// 1-based line.
pub fn spdx_header(text: &str) -> Option<(String, usize)> {
    const TAG: &str = "SPDX-License-Identifier:";
    text.lines().take(3).enumerate().find_map(|(index, line)| {
        let start = line.find(TAG)? + TAG.len();
        let value = line[start..].trim();
        let value = value.strip_suffix("*/").unwrap_or(value).trim();
        Some((value.to_string(), index + 1))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_crc_overrides_declare_nothing() {
        let kmi: Kmi = toml::from_str(concat!(
            "[crc_overrides]\n",
            "kept = { crc = \"0x1\", reason = \"r\", expires = \"2026-12-04\" }\n",
            "gone = { crc = \"0x2\", reason = \"r\", expires = \"2026-12-03\" }\n",
            "lasting = { crc = \"0x3\", reason = \"r\", expires = \"never\", permanent_reason = \"p\", reviewed = \"2026-01-01\" }\n",
        ))
        .unwrap();
        let today: Date = "2026-12-04".parse().unwrap();
        assert_eq!(
            kmi.override_crcs(today),
            BTreeMap::from([
                ("kept".to_string(), "0x1".to_string()),
                ("lasting".to_string(), "0x3".to_string()),
            ])
        );
    }

    #[test]
    fn spdx_expressions_are_normalized_and_mapped() {
        assert_eq!(normalize_spdx("GPL-2.0"), "GPL-2.0-only");
        assert_eq!(
            normalize_spdx("GPL-2.0+  OR BSD-3-Clause"),
            "GPL-2.0-or-later OR BSD-3-Clause"
        );
        assert_eq!(
            normalize_spdx("(LGPL-2.1+ OR MIT)"),
            "(LGPL-2.1-or-later OR MIT)"
        );
        assert_eq!(normalize_spdx("GPL-2.0-only"), "GPL-2.0-only");
        assert_eq!(
            module_license("GPL-2.0+ OR BSD-3-Clause"),
            Some("Dual BSD/GPL")
        );
        assert_eq!(
            module_license("BSD-3-Clause OR GPL-2.0+"),
            Some("Dual BSD/GPL")
        );
        assert_eq!(module_license("GPL-2.0+"), Some("GPL"));
        assert_eq!(module_license("MIT"), None);
        assert_eq!(
            spdx_header("// x\n/* SPDX-License-Identifier: GPL-2.0 */\n"),
            Some(("GPL-2.0".to_string(), 2))
        );
        assert_eq!(
            spdx_header("a\nb\nc\n// SPDX-License-Identifier: MIT\n"),
            None
        );
    }
}
