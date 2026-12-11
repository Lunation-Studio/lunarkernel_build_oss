// SPDX-License-Identifier: Apache-2.0
//! Board descriptions under `boards/` and their merge for one device and KMI
//! branch:
//!
//! - `boards/soc/<vendor>/<codename>.toml`, the SoC `<vendor>/<codename>`;
//! - `boards/oem/<brand>/oem.toml`, the OEM `<brand>`, and
//!   `boards/oem/<brand>/os/<os>.toml`, its OS version `<os>`;
//! - `boards/device/<codename>/device.toml`, the device `<codename>`, and
//!   `boards/device/<codename>/stock/<firmware>.toml`, one stock firmware of
//!   it. The device's module sets are `<codename>-<firmware>`, one per stock
//!   file.
//!
//! IDs come from the paths; the files do not repeat them. Each file has
//! `[kernel."<branch>"]` tables keyed by KMI branch name, and each layer may
//! only write the keys of [`BRANCH_KEYS`]. For a `(device, branch)` the
//! layers are merged in the order SoC, OEM, OEM OS version, device, stock,
//! profile. The stock layer is the stock file a profile names; without a
//! profile (`lunar device show --resolved`, `lunar device gaps`, the devices
//! section of `lunar check --all`) each stock file of the device is merged in
//! turn. A stock file names its OEM OS version with `os`. A layer writes its
//! features as a table keyed by ID (`{ mode, config, params }` each) or as
//! an array of names. The merged list starts with the features of every
//! table layer in ID order, followed by those of the array layers in layer
//! and written order (a feature already listed keeps its place; a duplicate
//! inside one layer is an error). A later layer's `mode` wins, an entry
//! without one keeps the earlier layers' mode (builtin without any), and
//! `config` and `params` values override per key. The union of the
//! `exclude` lists is removed; `defconfig` values override per
//! symbol, the profile's `config` last; block lists are the union of the SoC,
//! OEM and profile lists in first-seen order; `vendor_slots` come from the
//! device, then the stock layer, which wins per module; `relations` from the
//! OEM and its OS version.
//! Every merged item records its layer. Build planning then stably orders
//! selected features by `requires`, active `optional` targets and `after`;
//! this merge preserves tie-breaking positions.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::Spanned;

use super::features::{
    Cmdline, CmdlineValue, FeatureEntry, FeatureSet, Lines, ModuleLoad, Setting, validate_cmdline,
    validate_settings,
};
use super::module_groups::{self, LayerGroup, ModuleGroups, ResolvedGroup, SourceGroups};
use super::{FeatureMode, FeatureRef, MAX_FEATURE_ID_DEPTH, Problems, Profile, Source};
use super::{is_feature_id, is_identifier};
use crate::build::feature::validate_config;
use crate::build::kconfig;
use crate::build::manifest::check::is_slot;
use crate::build::not_loaded;
use crate::device::moduleset;
use crate::infra::error::ConfigError;
use crate::plugin::keys::{KeyLayer, LayerKeys, RESERVED_TABLES, WrittenTables};

/// The directory of the board descriptions.
pub const BOARDS_DIR: &str = "boards";
/// SoC files: `<vendor>/<codename>.toml`.
pub const SOC_DIR: &str = "boards/soc";
/// OEM directories: `<brand>/oem.toml` and `<brand>/os/<os>.toml`.
pub const OEM_DIR: &str = "boards/oem";
/// Device directories: `<codename>/device.toml` and
/// `<codename>/stock/<firmware>.toml`.
pub const DEVICE_DIR: &str = "boards/device";
pub const DEVICE_SCHEMA_VERSION: u32 = 1;

/// The error code of a board file in the wrong place, a reference to a board
/// file that does not exist, a key a layer may not write, a profile with only
/// one of `device` and `stock`, and the directories of the old layout.
pub const E_BOARD: &str = "E-BOARD";

/// The `[kernel."<branch>"]` keys each layer may write. A key of another
/// layer is an `E-BOARD` error; any other key is a parse error.
pub const BRANCH_KEYS: &[(Layer, &[&str])] = &[
    (
        Layer::Soc,
        &[
            "cmdline",
            "defconfig",
            "exclude",
            "features",
            "module_groups",
            "notes",
        ],
    ),
    (
        Layer::Oem,
        &[
            "cmdline",
            "defconfig",
            "exclude",
            "features",
            "module_groups",
            "notes",
            "relations",
        ],
    ),
    (
        Layer::Os,
        &[
            "cmdline",
            "defconfig",
            "exclude",
            "features",
            "module_groups",
            "notes",
            "relations",
        ],
    ),
    (
        Layer::Device,
        &[
            "cmdline",
            "defconfig",
            "delivery",
            "exclude",
            "features",
            "module_groups",
            "module_load",
            "notes",
            "source",
            "status",
            "vendor_slots",
        ],
    ),
    (
        Layer::Stock,
        &[
            "cmdline",
            "defconfig",
            "exclude",
            "features",
            "module_groups",
            "module_load",
            "notes",
            "vendor_slots",
        ],
    ),
];

/// The top-level keys each layer may write, besides `kernel`.
const TOP_KEYS: &[(Layer, &[&str])] = &[
    (Layer::Soc, &["arch", "name"]),
    (Layer::Oem, &["name"]),
    (Layer::Os, &["name"]),
    (Layer::Device, &["name", "oem", "soc"]),
    (Layer::Stock, &["os"]),
];

/// Keys some layer writes, or wrote in the old layout: written in a layer
/// that may not, they are `E-BOARD` errors rather than unknown keys.
const KNOWN_TOP_KEYS: &[&str] = &[
    "arch", "codename", "id", "name", "oem", "os", "soc", "vendor",
];
const KNOWN_BRANCH_KEYS: &[&str] = &[
    "cmdline",
    "defconfig",
    "delivery",
    "exclude",
    "features",
    "module_groups",
    "module_load",
    "module_sets",
    "notes",
    "relations",
    "source",
    "status",
    "vendor_slots",
];

/// Kernel symbol (without `CONFIG_`) to value, in file order by span.
pub type Defconfig = BTreeMap<String, Spanned<String>>;
/// Module name to the reserved fields it uses (`<struct>.<field>[<index>]`).
pub type VendorSlots = BTreeMap<String, Spanned<Vec<String>>>;

/// Additional plan relations for canonical feature IDs in an OEM or OEM OS
/// version layer.
pub type LayerRelations = BTreeMap<String, FeatureRelations>;

/// Device-dependent constraints; these never change a feature's Kconfig.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureRelations {
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
}

/// Maps a feature name (an ID or an alias) to the IDs it stands for, in
/// order; `None` when the name is unknown, which keeps it as written (the
/// build then reports it). Callers with a vendor index pass
/// [`VendorIndex::ids_of`](crate::build::index::VendorIndex::ids_of);
/// callers without one pass [`names_as_written`].
pub type FeatureIds<'a> = dyn Fn(&str) -> Option<Vec<String>> + 'a;

/// A [`FeatureIds`] that resolves nothing: names are compared as written.
/// Only for callers that have no vendor index (loading the project,
/// `lunar device show`), where an ID and its alias count as two features.
pub fn names_as_written(_: &str) -> Option<Vec<String>> {
    None
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Soc {
    pub name: Option<String>,
    pub arch: Option<String>,
    #[serde(default)]
    pub kernel: BTreeMap<String, SocBranch>,
    /// The top-level tables lunar does not read itself, as written: the
    /// tables of plugins, checked against them with the profile's keys.
    #[serde(skip)]
    pub keys: WrittenTables,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocBranch {
    #[serde(default)]
    pub features: FeatureSet,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub defconfig: Defconfig,
    #[serde(default)]
    pub cmdline: Cmdline,
    #[serde(default)]
    pub module_groups: ModuleGroups,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oem {
    pub name: Option<String>,
    #[serde(default)]
    pub kernel: BTreeMap<String, OemBranch>,
    /// `os/<id>.toml` of the OEM's directory, by ID.
    #[serde(skip)]
    pub os: BTreeMap<String, Os>,
    /// The top-level tables lunar does not read itself, as written: the
    /// tables of plugins, checked against them with the profile's keys.
    #[serde(skip)]
    pub keys: WrittenTables,
}

/// An OS version of an OEM (`boards/oem/<brand>/os/<id>.toml`), selected by
/// the `os` of a stock file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Os {
    pub name: Option<String>,
    #[serde(default)]
    pub kernel: BTreeMap<String, OsBranch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OsBranch {
    #[serde(default)]
    pub features: FeatureSet,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub defconfig: Defconfig,
    #[serde(default)]
    pub cmdline: Cmdline,
    #[serde(default)]
    pub module_groups: ModuleGroups,
    pub notes: Option<String>,
    #[serde(default)]
    pub relations: LayerRelations,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OemBranch {
    #[serde(default)]
    pub features: FeatureSet,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub defconfig: Defconfig,
    #[serde(default)]
    pub cmdline: Cmdline,
    #[serde(default)]
    pub module_groups: ModuleGroups,
    pub notes: Option<String>,
    #[serde(default)]
    pub relations: LayerRelations,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub name: Option<String>,
    /// SoC ID, `<vendor>/<codename>`.
    pub soc: String,
    pub oem: String,
    #[serde(default)]
    pub kernel: BTreeMap<String, DeviceBranch>,
    /// `stock/<id>.toml` of the device's directory, by ID.
    #[serde(skip)]
    pub stock: BTreeMap<String, Stock>,
}

impl Device {
    /// The module sets of the device `id`: `<id>-<stock>` for each stock
    /// file, in name order.
    pub fn module_sets(&self, id: &str) -> Vec<String> {
        self.stock
            .keys()
            .map(|stock| module_set_name(id, stock))
            .collect()
    }
}

/// The module set of stock firmware `stock` of device `device`.
pub fn module_set_name(device: &str, stock: &str) -> String {
    format!("{device}-{stock}")
}

/// A stock firmware of a device (`boards/device/<codename>/stock/<id>.toml`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stock {
    /// OS version of the device's OEM (`boards/oem/<oem>/os/<os>.toml`);
    /// required, checked when the project is loaded.
    pub os: Option<String>,
    #[serde(default)]
    pub kernel: BTreeMap<String, StockBranch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StockBranch {
    #[serde(default)]
    pub features: FeatureSet,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub defconfig: Defconfig,
    #[serde(default)]
    pub cmdline: Cmdline,
    #[serde(default)]
    pub module_groups: ModuleGroups,
    pub notes: Option<String>,
    #[serde(default)]
    pub vendor_slots: VendorSlots,
    #[serde(default)]
    pub module_load: ModuleLoad,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceBranch {
    pub status: Status,
    /// Source ID; the branch name when not set.
    pub source: Option<String>,
    #[serde(default)]
    pub delivery: Delivery,
    #[serde(default)]
    pub features: FeatureSet,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub defconfig: Defconfig,
    #[serde(default)]
    pub cmdline: Cmdline,
    #[serde(default)]
    pub module_groups: ModuleGroups,
    pub notes: Option<String>,
    #[serde(default)]
    pub vendor_slots: VendorSlots,
    #[serde(default)]
    pub module_load: ModuleLoad,
}

impl DeviceBranch {
    pub fn source<'a>(&'a self, branch: &'a str) -> &'a str {
        self.source.as_deref().unwrap_or(branch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Supported,
    Bringup,
    Planned,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Supported => "supported",
            Status::Bringup => "bringup",
            Status::Planned => "planned",
        }
    }
}

/// What is delivered to the device: `full` replaces the boot image and the
/// vendor modules, `boot-only` the boot image alone. Builds do not use it;
/// with `boot-only`, `profile show --resolved`, `build --plan` and `check
/// --all` check that the modules the build expects not to load keep out
/// the stock modules the selected features replace (`E-BOOT-BLOCKLIST`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    #[default]
    Full,
    BootOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Soc,
    Oem,
    Os,
    Device,
    Stock,
    Profile,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::Soc => "soc",
            Layer::Oem => "oem",
            Layer::Os => "os",
            Layer::Device => "device",
            Layer::Stock => "stock",
            Layer::Profile => "profile",
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a merged item comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Origin {
    pub layer: Layer,
    /// The file relative to the project root.
    pub file: String,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.layer, self.file)
    }
}

/// One layer's data for a branch, as written.
#[derive(Debug, Clone, Serialize)]
pub struct LayerData {
    #[serde(flatten)]
    pub origin: Origin,
    /// `false` when the file has no table for the branch.
    pub present: bool,
    #[serde(flatten)]
    pub listed: LayerFeatures,
    pub exclude: Vec<String>,
    /// In file order.
    pub defconfig: Vec<SymbolValue>,
    /// In file order; only the device and stock layers have them.
    pub vendor_slots: Vec<ModuleSlots>,
    /// In key order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cmdline: Vec<LayerArg>,
    /// Only the device and stock layers have it.
    #[serde(skip_serializing_if = "ModuleLoad::is_empty")]
    pub module_load: ModuleLoad,
    /// In ID order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub module_groups: Vec<LayerGroup>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub relations: LayerRelations,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// The `features` of one layer, as written.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LayerFeatures {
    /// The names: in written order for an array, in ID order for a table.
    pub features: Vec<String>,
    /// The entries that write a mode, `config` or `params`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub feature_settings: Vec<LayerFeature>,
    /// Every entry, for the merge.
    #[serde(skip)]
    pub entries: Vec<LayerFeature>,
    /// Whether `features` is a table rather than an array.
    #[serde(skip)]
    pub table: bool,
}

impl LayerFeatures {
    fn new(set: Option<&FeatureSet>, lines: Option<&Lines>) -> Self {
        let Some(set) = set else {
            return Self::default();
        };
        let entries: Vec<LayerFeature> = set
            .entries()
            .iter()
            .map(|e| LayerFeature::new(e, lines))
            .collect();
        Self {
            features: entries.iter().map(|e| e.name.clone()).collect(),
            feature_settings: entries
                .iter()
                .filter(|e| e.has_settings())
                .cloned()
                .collect(),
            entries,
            table: set.is_table(),
        }
    }
}

/// A feature entry of one layer, as written.
#[derive(Debug, Clone, Serialize)]
pub struct LayerFeature {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<FeatureMode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<LayerSetting>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<LayerSetting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip)]
    pub mode_line: Option<usize>,
}

impl LayerFeature {
    fn new(entry: &FeatureEntry, lines: Option<&Lines>) -> Self {
        let line = |offset| lines.and_then(|l| l.line(offset));
        let settings = |list: &[Setting]| {
            list.iter()
                .map(|s| LayerSetting {
                    key: s.key.clone(),
                    value: s.value.clone(),
                    line: line(s.offset),
                })
                .collect()
        };
        Self {
            name: entry.name.clone(),
            mode: entry.mode,
            config: settings(&entry.config),
            params: settings(&entry.params),
            line: line(entry.offset),
            mode_line: line(entry.mode_offset),
        }
    }

    /// Whether the entry writes more than the name.
    fn has_settings(&self) -> bool {
        self.mode.is_some() || !self.config.is_empty() || !self.params.is_empty()
    }
}

/// One value of a feature's `config` or `params` in a layer.
#[derive(Debug, Clone, Serialize)]
pub struct LayerSetting {
    pub key: String,
    pub value: toml::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolValue {
    pub symbol: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// A kernel command line parameter of one layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayerArg {
    pub key: String,
    pub value: CmdlineValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// A merged kernel command line parameter.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedArg {
    pub key: String,
    pub value: CmdlineValue,
    #[serde(flatten)]
    pub origin: Origin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Earlier layers whose value this one replaces.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<Origin>,
}

impl ResolvedArg {
    /// The parameter as the command line writes it.
    pub fn render(&self) -> String {
        self.value.render(&self.key)
    }
}

/// The merged `module_load` of the device and stock layers: `first` in
/// layer order, each module once; `skip` per module, the stock layer's
/// reason winning.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ResolvedModuleLoad {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub first: Vec<ResolvedName>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<ResolvedSkip>,
}

impl ResolvedModuleLoad {
    pub fn is_empty(&self) -> bool {
        self.first.is_empty() && self.skip.is_empty()
    }
}

/// A module `module_load` does not load, and why.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedSkip {
    pub module: String,
    pub reason: String,
    #[serde(flatten)]
    pub origin: Origin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModuleSlots {
    pub module: String,
    pub slots: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedFeature {
    /// The feature ID (the name as written when no index resolved it).
    pub name: String,
    /// The alias the layer wrote, when it differs from `name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub mode: FeatureMode,
    #[serde(flatten)]
    pub origin: Origin,
    /// The line of the entry in the origin's file.
    #[serde(skip)]
    pub line: Option<usize>,
    /// The layer that set `mode`, with the line; `None` for the default.
    #[serde(skip)]
    pub mode_origin: Option<(Origin, Option<usize>)>,
    /// The merged `config` values: one per option, the last layer's, in
    /// first-seen order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<ResolvedSetting>,
    /// The merged `params` values, merged like `config`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ResolvedSetting>,
}

/// A merged value of a feature's `config` or `params`.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedSetting {
    pub key: String,
    pub value: toml::Value,
    #[serde(flatten)]
    pub origin: Origin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Earlier layers whose value this one replaces.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<Origin>,
}

/// Merges `settings` of a layer into `merged`: a key a later layer sets
/// again takes its value and position stays.
fn merge_settings(merged: &mut Vec<ResolvedSetting>, settings: &[LayerSetting], origin: &Origin) {
    for setting in settings {
        let entry = ResolvedSetting {
            key: setting.key.clone(),
            value: setting.value.clone(),
            origin: origin.clone(),
            line: setting.line,
            overrides: Vec::new(),
        };
        match merged.iter_mut().find(|m| m.key == setting.key) {
            Some(existing) => {
                let mut overrides = std::mem::take(&mut existing.overrides);
                overrides.push(existing.origin.clone());
                *existing = ResolvedSetting { overrides, ..entry };
            }
            None => merged.push(entry),
        }
    }
}

/// The command line and feature entries of a profile without `device`, as
/// the merge of its single layer gives them: the `cmdline` parameters in
/// key order, and each entry of `features` by its name as written, with
/// the mode it writes and its `config` and `params` values.
/// Each file of the profile's `extends` chain is a layer: a later file's
/// parameter, mode or value wins and a feature keeps the place and origin
/// of the first file listing it.
pub fn profile_layer(profile: &Profile) -> (Vec<ResolvedArg>, Vec<ResolvedFeature>) {
    let parts: Vec<(Origin, &Profile)> = profile
        .parts()
        .iter()
        .map(|part| {
            let origin = Origin {
                layer: Layer::Profile,
                file: part.file(),
            };
            (origin, part)
        })
        .collect();
    let mut cmdline: Vec<ResolvedArg> = Vec::new();
    for (origin, part) in &parts {
        for arg in layer_args(Some(&part.cmdline), Some(&part.lines)) {
            let entry = ResolvedArg {
                key: arg.key,
                value: arg.value,
                origin: origin.clone(),
                line: arg.line,
                overrides: Vec::new(),
            };
            match cmdline.iter_mut().find(|a| a.key == entry.key) {
                Some(existing) => {
                    let mut overrides = std::mem::take(&mut existing.overrides);
                    overrides.push(existing.origin.clone());
                    *existing = ResolvedArg { overrides, ..entry };
                }
                None => cmdline.push(entry),
            }
        }
    }
    let listed: Vec<LayerFeatures> = parts
        .iter()
        .map(|(_, part)| LayerFeatures::new(Some(&part.features), Some(&part.lines)))
        .collect();
    let features = profile
        .features
        .entries()
        .iter()
        .filter_map(|merged| {
            let mut feature: Option<ResolvedFeature> = None;
            for ((origin, _), layer) in parts.iter().zip(&listed) {
                let Some(entry) = layer.entries.iter().find(|e| e.name == merged.name) else {
                    continue;
                };
                let feature = feature.get_or_insert_with(|| ResolvedFeature {
                    name: entry.name.clone(),
                    alias: None,
                    mode: FeatureMode::Builtin,
                    origin: origin.clone(),
                    line: entry.line,
                    mode_origin: None,
                    config: Vec::new(),
                    params: Vec::new(),
                });
                if let Some(mode) = entry.mode {
                    feature.mode = mode;
                    feature.mode_origin = Some((origin.clone(), entry.mode_line));
                }
                merge_settings(&mut feature.config, &entry.config, origin);
                merge_settings(&mut feature.params, &entry.params, origin);
            }
            feature
        })
        .collect();
    (cmdline, features)
}

#[derive(Debug, Clone, Serialize)]
pub struct ExcludedFeature {
    pub name: String,
    /// The layer that listed the feature.
    pub from: Origin,
    /// The first layer whose `exclude` names it.
    pub excluded_by: Origin,
    /// The line of the entry in the file of `from`.
    #[serde(skip)]
    pub line: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedValue {
    pub symbol: String,
    pub value: String,
    #[serde(flatten)]
    pub origin: Origin,
    /// The line of the value in the origin's file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Earlier layers whose value for the symbol this one replaces.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<Origin>,
}

impl ResolvedValue {
    /// The fragment line, as feature `config` values are written.
    pub fn line(&self) -> String {
        format!("CONFIG_{}={}", self.symbol, self.value)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedName {
    pub name: String,
    #[serde(flatten)]
    pub origin: Origin,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedSlots {
    pub module: String,
    pub slots: Vec<String>,
    #[serde(flatten)]
    pub origin: Origin,
}

/// A layer's additional constraints, with their source retained for diagnostics.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedRelations {
    pub feature: String,
    #[serde(flatten)]
    pub relations: FeatureRelations,
    #[serde(flatten)]
    pub origin: Origin,
}

/// The merge of the layers of one device and branch (and optionally a
/// profile).
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedDevice {
    pub device: String,
    pub branch: String,
    /// The stock file whose layer (and OEM OS version layer) was merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<String>,
    pub source: String,
    pub status: Status,
    pub delivery: Delivery,
    pub module_sets: Vec<String>,
    /// The IDs of the module groups the layers select, in ID order; empty
    /// for most devices.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub module_groups: Vec<String>,
    /// The same groups with where they are, who builds them and their
    /// merged config. Without the vendor source (`lunar device show`) the
    /// features' values and replaced modules are not in it; `lunar profile
    /// show --resolved` adds them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub module_group_configs: Vec<ResolvedGroup>,
    /// In build order.
    pub features: Vec<ResolvedFeature>,
    pub excluded: Vec<ExcludedFeature>,
    /// One entry per symbol, the winning value, in first-seen order.
    pub defconfig: Vec<ResolvedValue>,
    /// Profile `config` entries that name fragment files; their symbols
    /// take part in the override but the files are applied as they are.
    pub config_files: Vec<String>,
    pub vendor_slots: Vec<ResolvedSlots>,
    /// The kernel command line parameters of the layers (`cmdline`),
    /// merged in layer order (a later layer's value wins, the place stays)
    /// and in key order inside one layer. It holds neither the stock
    /// command line of the module set nor the features' `params`: `lunar
    /// profile show --resolved` shows the whole command line.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub layer_cmdline: Vec<ResolvedArg>,
    #[serde(skip_serializing_if = "ResolvedModuleLoad::is_empty")]
    pub module_load: ResolvedModuleLoad,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<ResolvedRelations>,
    pub warnings: Vec<String>,
}

impl ResolvedDevice {
    pub fn feature_refs(&self) -> Vec<FeatureRef> {
        self.features
            .iter()
            .map(|f| FeatureRef {
                name: f.name.clone(),
                mode: f.mode,
            })
            .collect()
    }

    /// The merged features with their mode, `config` and `params`, as the
    /// effective profile's array.
    pub fn feature_set(&self) -> FeatureSet {
        let settings = |list: &[ResolvedSetting]| {
            list.iter()
                .map(|s| Setting {
                    key: s.key.clone(),
                    value: s.value.clone(),
                    offset: None,
                })
                .collect()
        };
        FeatureSet::new(
            false,
            self.features
                .iter()
                .map(|f| FeatureEntry {
                    config: settings(&f.config),
                    params: settings(&f.params),
                    ..FeatureEntry::new(f.name.clone(), Some(f.mode))
                })
                .collect(),
        )
    }
}

/// The output of `lunar device list`.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceList {
    pub schema_version: u32,
    pub devices: Vec<ListedDevice>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListedDevice {
    pub id: String,
    pub name: Option<String>,
    pub soc: String,
    pub oem: String,
    pub branches: Vec<ListedBranch>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListedBranch {
    pub branch: String,
    pub status: Status,
    pub source: String,
    pub delivery: Delivery,
    pub module_sets: Vec<String>,
}

/// The output of `lunar device show` without `--resolved`: the layers as
/// written.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceShow {
    pub schema_version: u32,
    pub device: String,
    pub branch: String,
    pub layers: Vec<LayerData>,
}

/// The output of `lunar device show --resolved`: the merge with the first
/// stock file of the device, and one merge for each further stock file. The
/// top-level `module_sets` are those of every stock file; each merge in
/// `other_stocks` has its own.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceShowResolved {
    pub schema_version: u32,
    #[serde(flatten)]
    pub resolved: ResolvedDevice,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_stocks: Vec<ResolvedDevice>,
}

/// One merge of [`Devices::resolve_each_stock`]: the stock file it used
/// (`None` for a device without one) and its result.
#[derive(Debug, Clone)]
pub struct StockMerge {
    pub stock: Option<String>,
    pub result: Result<ResolvedDevice, ConfigError>,
}

/// A stock file whose merge failed.
#[derive(Debug, Clone)]
pub struct StockFailure {
    pub stock: Option<String>,
    pub error: ConfigError,
}

/// `error` with each problem prefixed by the stock file it came from.
pub fn for_stock(mut error: ConfigError, stock: Option<&str>) -> ConfigError {
    if let Some(stock) = stock {
        for problem in &mut error.problems {
            *problem = format!("stock {stock}: {problem}");
        }
    }
    error
}

/// Items gathered from several per-stock merges: each distinct item once,
/// in the order first seen, with the stock files that gave it, or `None`
/// when every merge gave it.
pub fn per_stock<T: PartialEq>(
    merges: Vec<(Option<String>, Vec<T>)>,
) -> Vec<(T, Option<Vec<String>>)> {
    let total = merges.len();
    let mut items: Vec<(T, Vec<Option<String>>)> = Vec::new();
    for (stock, list) in merges {
        for item in list {
            match items.iter_mut().find(|(seen, _)| *seen == item) {
                Some((_, stocks)) => {
                    if !stocks.contains(&stock) {
                        stocks.push(stock.clone());
                    }
                }
                None => items.push((item, vec![stock.clone()])),
            }
        }
    }
    items
        .into_iter()
        .map(|(item, stocks)| {
            let some = (stocks.len() < total).then(|| stocks.into_iter().flatten().collect());
            (item, some)
        })
        .collect()
}

/// `stock A` or `stocks A, B`, for an item only some stock files give.
pub fn stock_note(stocks: &[String]) -> String {
    match stocks {
        [one] => format!("stock {one}"),
        several => format!("stocks {}", several.join(", ")),
    }
}

/// The stock firmware a merge uses, and the OS version it names.
struct SelectedStock<'a> {
    id: &'a str,
    stock: &'a Stock,
    os: &'a str,
    /// `None` when the OS version file does not exist (a load error).
    os_data: Option<&'a Os>,
}

/// The board descriptions of a project, by ID: SoCs `<vendor>/<codename>`,
/// OEMs (with their OS versions) and devices (with their stock firmware).
#[derive(Debug, Clone, Default)]
pub struct Devices {
    pub socs: BTreeMap<String, Soc>,
    pub oems: BTreeMap<String, Oem>,
    pub devices: BTreeMap<String, Device>,
    /// Board files that exist but were not read (their problems are
    /// reported); references to them are not reported as missing again.
    pub unreadable: BTreeSet<String>,
    /// The lines of each board file read, by file, for the origin of its
    /// values.
    pub lines: BTreeMap<String, Lines>,
    /// The module groups of source repository vendors that `lunar.lock`
    /// records, by group ID and KMI branch.
    pub source_groups: SourceGroups,
    /// Why `source_groups` is not known (`lunar.lock` is absent or did not
    /// load); a merge that selects such a group fails with it.
    pub source_groups_unknown: Option<String>,
}

fn in_file_order<T: Clone>(map: &BTreeMap<String, Spanned<T>>) -> Vec<(String, T)> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(_, value)| value.span().start);
    entries
        .into_iter()
        .map(|(key, value)| (key.clone(), value.get_ref().clone()))
        .collect()
}

fn values_in_file_order(map: &Defconfig, lines: Option<&Lines>) -> Vec<SymbolValue> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(_, value)| value.span().start);
    entries
        .into_iter()
        .map(|(symbol, value)| SymbolValue {
            symbol: symbol.clone(),
            value: value.get_ref().clone(),
            line: lines.and_then(|l| l.line(Some(value.span().start))),
        })
        .collect()
}

/// The parameters of a `cmdline` table, in key order.
fn layer_args(cmdline: Option<&Cmdline>, lines: Option<&Lines>) -> Vec<LayerArg> {
    cmdline
        .into_iter()
        .flatten()
        .map(|(key, value)| LayerArg {
            key: key.clone(),
            value: value.get_ref().clone(),
            line: lines.and_then(|l| l.line(Some(value.span().start))),
        })
        .collect()
}

fn slots_in_file_order(map: &VendorSlots) -> Vec<ModuleSlots> {
    in_file_order(map)
        .into_iter()
        .map(|(module, slots)| ModuleSlots { module, slots })
        .collect()
}

/// The file of SoC `id` (`<vendor>/<codename>`).
pub fn soc_file(id: &str) -> String {
    format!("{SOC_DIR}/{id}.toml")
}

/// The file of OEM `id`.
pub fn oem_file(id: &str) -> String {
    format!("{OEM_DIR}/{id}/oem.toml")
}

/// The file of OS version `os` of OEM `oem`.
pub fn os_file(oem: &str, os: &str) -> String {
    format!("{OEM_DIR}/{oem}/os/{os}.toml")
}

/// The file of device `id`.
pub fn device_file(id: &str) -> String {
    format!("{DEVICE_DIR}/{id}/device.toml")
}

/// The file of stock firmware `stock` of device `device`.
pub fn stock_file(device: &str, stock: &str) -> String {
    format!("{DEVICE_DIR}/{device}/stock/{stock}.toml")
}

fn validate_layer(
    branch: &str,
    features: &FeatureSet,
    exclude: &[String],
    defconfig: &Defconfig,
    cmdline: &Cmdline,
    p: &mut Problems,
) {
    validate_cmdline(&format!("kernel.{branch}.cmdline"), cmdline, p);
    if !is_identifier(branch) {
        p.push(format!("kernel table {branch:?} is not a KMI branch name"));
    }
    let names: Vec<String> = features.iter().map(|f| f.name.clone()).collect();
    validate_settings(&format!("kernel.{branch}.features"), features, p);
    for (key, list) in [("features", names.as_slice()), ("exclude", exclude)] {
        for (index, name) in list.iter().enumerate() {
            if !is_feature_id(name) {
                p.push(format!(
                    "kernel.{branch}.{key} entry {name:?} is not a feature ID or alias (lower-case letters, digits and '_', up to {MAX_FEATURE_ID_DEPTH} segments joined by '/')"
                ));
            }
            if list[..index].contains(name) {
                p.push(format!(
                    "kernel.{branch}.{key} lists {name:?} more than once"
                ));
            }
        }
    }
    let plain: BTreeMap<String, String> = defconfig
        .iter()
        .map(|(key, value)| (key.clone(), value.get_ref().clone()))
        .collect();
    let mut sub = Vec::new();
    validate_config(&plain, &mut Problems::new(&mut sub, ""));
    for problem in sub {
        let problem = problem.trim_start_matches(": ").replacen("config ", "", 1);
        p.push(format!("kernel.{branch}.defconfig: {problem}"));
    }
}

fn validate_slots(branch: &str, slots: &VendorSlots, p: &mut Problems) {
    for (module, list) in slots {
        if !not_loaded::valid_name(module) {
            p.push(format!(
                "kernel.{branch}.vendor_slots key {module:?} must be a module name (letters, digits, '_' and '-')"
            ));
        }
        for (index, slot) in list.get_ref().iter().enumerate() {
            if !is_slot(slot) {
                p.push(format!(
                    "kernel.{branch}.vendor_slots.{module}: slot {slot:?} must look like <struct>.<field>[<index>]"
                ));
            } else if list.get_ref()[..index].contains(slot) {
                p.push(format!(
                    "kernel.{branch}.vendor_slots.{module}: slot {slot} is listed more than once"
                ));
            }
        }
    }
}

fn validate_relations(branch: &str, relations: &LayerRelations, p: &mut Problems) {
    for (feature, relations) in relations {
        for id in std::iter::once(feature)
            .chain(&relations.requires)
            .chain(&relations.conflicts)
        {
            if !is_feature_id(id) {
                p.push(format!(
                    "kernel.{branch}.relations.{feature}: {id:?} is not a feature ID"
                ));
            }
        }
        if relations.requires.contains(feature) || relations.conflicts.contains(feature) {
            p.push(format!(
                "kernel.{branch}.relations.{feature}: a relation cannot list the feature itself"
            ));
        }
    }
}

impl Devices {
    /// The groups of source repository vendors a merge locates the
    /// layers' groups in, or why they are not known.
    fn known_source_groups(&self) -> Result<&SourceGroups, &str> {
        match &self.source_groups_unknown {
            Some(why) => Err(why),
            None => Ok(&self.source_groups),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.socs.is_empty() && self.oems.is_empty() && self.devices.is_empty()
    }

    /// Checks the files; problems of the board layout (references to board
    /// files that do not exist, a stock file without `os`) go to `board`,
    /// the others to `problems`.
    pub(crate) fn validate(
        &self,
        sources: &BTreeMap<String, Source>,
        problems: &mut Vec<String>,
        board: &mut Vec<String>,
    ) {
        for (id, soc) in &self.socs {
            let file = soc_file(id);
            let p = &mut Problems::new(problems, &file);
            for (branch, data) in &soc.kernel {
                validate_layer(
                    branch,
                    &data.features,
                    &data.exclude,
                    &data.defconfig,
                    &data.cmdline,
                    p,
                );
                module_groups::validate(branch, &data.module_groups, p);
            }
        }
        for (id, oem) in &self.oems {
            let file = oem_file(id);
            let p = &mut Problems::new(problems, &file);
            for (branch, data) in &oem.kernel {
                validate_layer(
                    branch,
                    &data.features,
                    &data.exclude,
                    &data.defconfig,
                    &data.cmdline,
                    p,
                );
                module_groups::validate(branch, &data.module_groups, p);
                validate_relations(branch, &data.relations, p);
            }
            for (os_id, os) in &oem.os {
                let file = os_file(id, os_id);
                let p = &mut Problems::new(problems, &file);
                for (branch, data) in &os.kernel {
                    validate_layer(
                        branch,
                        &data.features,
                        &data.exclude,
                        &data.defconfig,
                        &data.cmdline,
                        p,
                    );
                    module_groups::validate(branch, &data.module_groups, p);
                    validate_relations(branch, &data.relations, p);
                }
            }
        }
        for (id, device) in &self.devices {
            let file = device_file(id);
            let b = &mut Problems::new(board, &file);
            if !self.socs.contains_key(&device.soc)
                && !self.unreadable.contains(&soc_file(&device.soc))
            {
                b.push(format!(
                    "soc {:?} does not exist ({} is missing)",
                    device.soc,
                    soc_file(&device.soc)
                ));
            }
            let oem = self.oems.get(&device.oem);
            if oem.is_none() && !self.unreadable.contains(&oem_file(&device.oem)) {
                b.push(format!(
                    "oem {:?} does not exist ({} is missing)",
                    device.oem,
                    oem_file(&device.oem)
                ));
            }
            let p = &mut Problems::new(problems, &file);
            if device.kernel.is_empty() {
                p.push("a device needs at least one [kernel.\"<branch>\"] table");
            }
            for (branch, data) in &device.kernel {
                validate_layer(
                    branch,
                    &data.features,
                    &data.exclude,
                    &data.defconfig,
                    &data.cmdline,
                    p,
                );
                module_groups::validate(branch, &data.module_groups, p);
                validate_slots(branch, &data.vendor_slots, p);
                data.module_load
                    .validate(&format!("kernel.{branch}.module_load"), p);
                let source = data.source(branch);
                match sources.get(source) {
                    None => p.push(format!(
                        "kernel.{branch}.source {source:?} does not exist in sources/"
                    )),
                    Some(found) if found.kmi.branch != *branch => p.push(format!(
                        "kernel.{branch}.source {source:?} has KMI branch {}, not {branch}",
                        found.kmi.branch
                    )),
                    Some(_) => {}
                }
            }
            for (stock_id, stock) in &device.stock {
                let file = stock_file(id, stock_id);
                let b = &mut Problems::new(board, &file);
                match (&stock.os, oem) {
                    (None, _) => b.push(format!(
                        "os is missing: a stock file names the OS version of oem {:?} it runs ({})",
                        device.oem,
                        os_file(&device.oem, "<os>")
                    )),
                    (Some(os), Some(oem))
                        if !oem.os.contains_key(os)
                            && !self.unreadable.contains(&os_file(&device.oem, os)) =>
                    {
                        b.push(format!(
                            "os {os:?} does not exist ({} is missing)",
                            os_file(&device.oem, os)
                        ));
                    }
                    _ => {}
                }
                let p = &mut Problems::new(problems, &file);
                let set = module_set_name(id, stock_id);
                if !moduleset::valid_name(&set) {
                    p.push(format!(
                        "module set {set:?} is not a module set name (letters, digits, '.', '_' and '-', not starting with '.')"
                    ));
                }
                for (branch, data) in &stock.kernel {
                    validate_layer(
                        branch,
                        &data.features,
                        &data.exclude,
                        &data.defconfig,
                        &data.cmdline,
                        p,
                    );
                    module_groups::validate(branch, &data.module_groups, p);
                    validate_slots(branch, &data.vendor_slots, p);
                    data.module_load
                        .validate(&format!("kernel.{branch}.module_load"), p);
                }
            }
        }
    }

    /// The board files relative to the project root: SoCs, OEMs with their
    /// OS versions, devices with their stock files.
    pub fn files(&self) -> Vec<String> {
        let mut files: Vec<String> = self.socs.keys().map(|id| soc_file(id)).collect();
        for (id, oem) in &self.oems {
            files.push(oem_file(id));
            files.extend(oem.os.keys().map(|os| os_file(id, os)));
        }
        for (id, device) in &self.devices {
            files.push(device_file(id));
            files.extend(device.stock.keys().map(|stock| stock_file(id, stock)));
        }
        files
    }

    pub fn list(&self) -> DeviceList {
        DeviceList {
            schema_version: DEVICE_SCHEMA_VERSION,
            devices: self
                .devices
                .iter()
                .map(|(id, device)| ListedDevice {
                    id: id.clone(),
                    name: device.name.clone(),
                    soc: device.soc.clone(),
                    oem: device.oem.clone(),
                    branches: device
                        .kernel
                        .iter()
                        .map(|(branch, data)| ListedBranch {
                            branch: branch.clone(),
                            status: data.status,
                            source: data.source(branch).to_string(),
                            delivery: data.delivery,
                            module_sets: device.module_sets(id),
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    /// The layers as written: SoC, OEM and device, then the OEM OS version
    /// and stock layers of each stock file. An OS version layer that several
    /// stock files name is listed once, before the first of them.
    pub fn show(&self, device: &str, branch: &str) -> Result<DeviceShow, ConfigError> {
        let mut layers = self.layers_for(device, branch, None, None)?;
        for stock in self.stocks_to_merge(device, None)?.into_iter().flatten() {
            for layer in self.layers_for(device, branch, Some(&stock), None)? {
                let listed = layers.iter().any(|l| l.origin.file == layer.origin.file);
                if matches!(layer.origin.layer, Layer::Os | Layer::Stock) && !listed {
                    layers.push(layer);
                }
            }
        }
        Ok(DeviceShow {
            schema_version: DEVICE_SCHEMA_VERSION,
            device: device.to_string(),
            branch: branch.to_string(),
            layers,
        })
    }

    /// One merge per stock file of the device (see
    /// [`Devices::stocks_to_merge`]), names compared as written. A merge
    /// that fails does not stop the others; only an unknown device is an
    /// error of the whole call.
    pub fn resolve_each_stock(
        &self,
        device: &str,
        branch: &str,
    ) -> Result<Vec<StockMerge>, ConfigError> {
        Ok(self
            .stocks_to_merge(device, None)?
            .into_iter()
            .map(|stock| StockMerge {
                result: self.resolve_for(
                    device,
                    branch,
                    stock.as_deref(),
                    None,
                    &|_| None,
                    &names_as_written,
                ),
                stock,
            })
            .collect())
    }

    /// `lunar device show --resolved`: the merges that succeeded, and the
    /// stock files whose merge failed. When none succeeds, the error of the
    /// first is returned.
    pub fn show_resolved(
        &self,
        device: &str,
        branch: &str,
    ) -> Result<(DeviceShowResolved, Vec<StockFailure>), ConfigError> {
        // `lunar device show` reads no vendor source, so names are compared
        // as written here.
        let merges = self.resolve_each_stock(device, branch)?;
        let several = merges.len() > 1;
        let mut resolved = Vec::new();
        let mut failed = Vec::new();
        for merge in merges {
            match merge.result {
                Ok(r) => resolved.push(r),
                Err(error) => failed.push(StockFailure {
                    error: if several {
                        for_stock(error, merge.stock.as_deref())
                    } else {
                        error
                    },
                    stock: merge.stock,
                }),
            }
        }
        let mut resolved = resolved.into_iter();
        let Some(mut first) = resolved.next() else {
            return Err(failed
                .into_iter()
                .next()
                .expect("stocks_to_merge gives at least one entry")
                .error);
        };
        // The top-level module sets stay those of every stock file, as
        // before the merge was made per stock file.
        first.module_sets = self.device(device)?.module_sets(device);
        Ok((
            DeviceShowResolved {
                schema_version: DEVICE_SCHEMA_VERSION,
                resolved: first,
                other_stocks: resolved.collect(),
            },
            failed,
        ))
    }

    pub fn device(&self, id: &str) -> Result<&Device, ConfigError> {
        self.devices.get(id).ok_or_else(|| {
            ConfigError::new(format!(
                "unknown device {id:?} (known: {})",
                if self.devices.is_empty() {
                    "none".to_string()
                } else {
                    crate::infra::report::known_names(self.devices.keys())
                }
            ))
            .with_hint("choose a device from the configured boards")
        })
    }

    fn branch<'a>(
        &self,
        id: &str,
        device: &'a Device,
        branch: &str,
    ) -> Result<&'a DeviceBranch, ConfigError> {
        device.kernel.get(branch).ok_or_else(|| {
            ConfigError::new(format!(
                "device {id} has no [kernel.\"{branch}\"] table (branches: {})",
                device.kernel.keys().cloned().collect::<Vec<_>>().join(", ")
            ))
            .with_at(crate::infra::error::location(
                device_file(id),
                None,
                Some("kernel"),
            ))
            .with_hint("choose a configured kernel branch for this device")
        })
    }

    /// The branch of `device` whose source is `source`, for a profile with
    /// `device`.
    pub fn branch_for_source<'a>(
        &self,
        id: &str,
        device: &'a Device,
        source: &str,
    ) -> Result<&'a str, ConfigError> {
        device
            .kernel
            .iter()
            .find(|(branch, data)| data.source(branch) == source)
            .map(|(branch, _)| branch.as_str())
            .ok_or_else(|| {
                let known: Vec<String> = device
                    .kernel
                    .iter()
                    .map(|(branch, data)| format!("{branch} uses {}", data.source(branch)))
                    .collect();
                ConfigError::new(format!(
                    "device {id} has no branch whose source is {source:?} ({})",
                    known.join(", ")
                ))
                .with_at(crate::infra::error::location(
                    device_file(id),
                    None,
                    Some("kernel"),
                ))
                .with_hint("choose a source used by a kernel branch of this device")
            })
    }

    /// The stock firmware `stock_id` of `device`, with the OS version it
    /// names. `None` for no stock.
    fn stock<'a>(
        &'a self,
        id: &str,
        device: &'a Device,
        stock_id: Option<&str>,
    ) -> Result<Option<SelectedStock<'a>>, ConfigError> {
        let Some(stock_id) = stock_id else {
            return Ok(None);
        };
        let board_error = |message: String| {
            ConfigError::new(message)
                .with_code(E_BOARD)
                .with_hint(BOARD_HINT)
                .with_next("lunar device list")
        };
        let Some((stock_id, stock)) = device.stock.get_key_value(stock_id) else {
            return Err(board_error(format!(
                "stock {stock_id:?} does not exist ({} is missing)",
                stock_file(id, stock_id)
            )));
        };
        let Some(os) = stock.os.as_deref() else {
            return Err(board_error(format!(
                "{}: os is missing",
                stock_file(id, stock_id)
            )));
        };
        let os_data = self.oems.get(&device.oem).and_then(|oem| oem.os.get(os));
        Ok(Some(SelectedStock {
            id: stock_id,
            stock,
            os,
            os_data,
        }))
    }

    /// The stock files a merge of `device_id` for `profile` uses, one merge
    /// each: the profile's `stock`; without a profile every stock file of the
    /// device; `None` alone when there is none.
    pub fn stocks_to_merge(
        &self,
        device_id: &str,
        profile: Option<&Profile>,
    ) -> Result<Vec<Option<String>>, ConfigError> {
        let device = self.device(device_id)?;
        Ok(match profile {
            Some(profile) => vec![profile.stock.clone()],
            None if device.stock.is_empty() => vec![None],
            None => device.stock.keys().cloned().map(Some).collect(),
        })
    }

    /// The layers of `(device, branch)` as written: SoC, OEM, device, the
    /// OEM OS version and stock layers of the profile's `stock`, and the
    /// profile itself when given.
    pub fn layers(
        &self,
        device_id: &str,
        branch: &str,
        profile: Option<&Profile>,
    ) -> Result<Vec<LayerData>, ConfigError> {
        self.layers_for(
            device_id,
            branch,
            profile.and_then(|p| p.stock.as_deref()),
            profile,
        )
    }

    /// The soc and oem files of `device` that write tables of plugins, in
    /// merge order (soc first), for the check of a profile's keys.
    pub fn layer_keys(&self, device: &Device) -> Vec<LayerKeys> {
        let soc = self
            .socs
            .get(&device.soc)
            .map(|soc| (KeyLayer::Soc, soc_file(&device.soc), &soc.keys));
        let oem = self
            .oems
            .get(&device.oem)
            .map(|oem| (KeyLayer::Oem, oem_file(&device.oem), &oem.keys));
        soc.into_iter()
            .chain(oem)
            .filter(|(_, _, written)| !written.is_empty())
            .map(|(layer, file, written)| LayerKeys {
                layer,
                lines: self.lines.get(&file).cloned().unwrap_or_default(),
                file,
                written: written.clone(),
            })
            .collect()
    }

    /// [`Devices::layers`] with the stock layer `stock` (and the OEM OS
    /// version it names) instead of the profile's.
    pub fn layers_for(
        &self,
        device_id: &str,
        branch: &str,
        stock: Option<&str>,
        profile: Option<&Profile>,
    ) -> Result<Vec<LayerData>, ConfigError> {
        let device = self.device(device_id)?;
        let data = self.branch(device_id, device, branch)?;
        let stock = self.stock(device_id, device, stock)?;
        let mut layers = Vec::new();
        let soc = self.socs.get(&device.soc);
        let soc_branch = soc.and_then(|s| s.kernel.get(branch));
        layers.push(LayerData {
            origin: Origin {
                layer: Layer::Soc,
                file: soc_file(&device.soc),
            },
            present: soc_branch.is_some(),
            listed: LayerFeatures::new(
                soc_branch.map(|b| &b.features),
                self.lines.get(&soc_file(&device.soc)),
            ),
            exclude: soc_branch.map(|b| b.exclude.clone()).unwrap_or_default(),
            defconfig: soc_branch
                .map(|b| values_in_file_order(&b.defconfig, self.lines.get(&soc_file(&device.soc))))
                .unwrap_or_default(),
            vendor_slots: Vec::new(),
            cmdline: layer_args(
                soc_branch.map(|b| &b.cmdline),
                self.lines.get(&soc_file(&device.soc)),
            ),
            module_load: ModuleLoad::default(),
            module_groups: module_groups::layer_groups(
                soc_branch.map(|b| &b.module_groups),
                self.lines.get(&soc_file(&device.soc)),
            ),
            relations: BTreeMap::new(),
            notes: soc_branch.and_then(|b| b.notes.clone()),
        });
        let oem = self.oems.get(&device.oem);
        let oem_branch = oem.and_then(|o| o.kernel.get(branch));
        layers.push(LayerData {
            origin: Origin {
                layer: Layer::Oem,
                file: oem_file(&device.oem),
            },
            present: oem_branch.is_some(),
            listed: LayerFeatures::new(
                oem_branch.map(|b| &b.features),
                self.lines.get(&oem_file(&device.oem)),
            ),
            exclude: oem_branch.map(|b| b.exclude.clone()).unwrap_or_default(),
            defconfig: oem_branch
                .map(|b| values_in_file_order(&b.defconfig, self.lines.get(&oem_file(&device.oem))))
                .unwrap_or_default(),
            vendor_slots: Vec::new(),
            cmdline: layer_args(
                oem_branch.map(|b| &b.cmdline),
                self.lines.get(&oem_file(&device.oem)),
            ),
            module_load: ModuleLoad::default(),
            module_groups: module_groups::layer_groups(
                oem_branch.map(|b| &b.module_groups),
                self.lines.get(&oem_file(&device.oem)),
            ),
            relations: oem_branch.map(|b| b.relations.clone()).unwrap_or_default(),
            notes: oem_branch.and_then(|b| b.notes.clone()),
        });
        if let Some(selected) = &stock {
            let os_branch = selected.os_data.and_then(|o| o.kernel.get(branch));
            layers.push(LayerData {
                origin: Origin {
                    layer: Layer::Os,
                    file: os_file(&device.oem, selected.os),
                },
                present: os_branch.is_some(),
                listed: LayerFeatures::new(
                    os_branch.map(|b| &b.features),
                    self.lines.get(&os_file(&device.oem, selected.os)),
                ),
                exclude: os_branch.map(|b| b.exclude.clone()).unwrap_or_default(),
                defconfig: os_branch
                    .map(|b| {
                        values_in_file_order(
                            &b.defconfig,
                            self.lines.get(&os_file(&device.oem, selected.os)),
                        )
                    })
                    .unwrap_or_default(),
                vendor_slots: Vec::new(),
                cmdline: layer_args(
                    os_branch.map(|b| &b.cmdline),
                    self.lines.get(&os_file(&device.oem, selected.os)),
                ),
                module_load: ModuleLoad::default(),
                module_groups: module_groups::layer_groups(
                    os_branch.map(|b| &b.module_groups),
                    self.lines.get(&os_file(&device.oem, selected.os)),
                ),
                relations: os_branch.map(|b| b.relations.clone()).unwrap_or_default(),
                notes: os_branch.and_then(|b| b.notes.clone()),
            });
        }
        layers.push(LayerData {
            origin: Origin {
                layer: Layer::Device,
                file: device_file(device_id),
            },
            present: true,
            listed: LayerFeatures::new(
                Some(&data.features),
                self.lines.get(&device_file(device_id)),
            ),
            exclude: data.exclude.clone(),
            defconfig: values_in_file_order(
                &data.defconfig,
                self.lines.get(&device_file(device_id)),
            ),
            vendor_slots: slots_in_file_order(&data.vendor_slots),
            cmdline: layer_args(Some(&data.cmdline), self.lines.get(&device_file(device_id))),
            module_load: data.module_load.clone(),
            module_groups: module_groups::layer_groups(
                Some(&data.module_groups),
                self.lines.get(&device_file(device_id)),
            ),
            relations: BTreeMap::new(),
            notes: data.notes.clone(),
        });
        if let Some(selected) = &stock {
            let stock_branch = selected.stock.kernel.get(branch);
            layers.push(LayerData {
                origin: Origin {
                    layer: Layer::Stock,
                    file: stock_file(device_id, selected.id),
                },
                present: stock_branch.is_some(),
                listed: LayerFeatures::new(
                    stock_branch.map(|b| &b.features),
                    self.lines.get(&stock_file(device_id, selected.id)),
                ),
                exclude: stock_branch.map(|b| b.exclude.clone()).unwrap_or_default(),
                defconfig: stock_branch
                    .map(|b| {
                        values_in_file_order(
                            &b.defconfig,
                            self.lines.get(&stock_file(device_id, selected.id)),
                        )
                    })
                    .unwrap_or_default(),
                vendor_slots: stock_branch
                    .map(|b| slots_in_file_order(&b.vendor_slots))
                    .unwrap_or_default(),
                cmdline: layer_args(
                    stock_branch.map(|b| &b.cmdline),
                    self.lines.get(&stock_file(device_id, selected.id)),
                ),
                module_load: stock_branch
                    .map(|b| b.module_load.clone())
                    .unwrap_or_default(),
                module_groups: module_groups::layer_groups(
                    stock_branch.map(|b| &b.module_groups),
                    self.lines.get(&stock_file(device_id, selected.id)),
                ),
                relations: BTreeMap::new(),
                notes: stock_branch.and_then(|b| b.notes.clone()),
            });
        }
        // One profile layer per file of the profile's `extends` chain, the
        // base first.
        for part in profile.map(Profile::parts).unwrap_or_default() {
            layers.push(LayerData {
                origin: Origin {
                    layer: Layer::Profile,
                    file: part.file(),
                },
                present: true,
                listed: LayerFeatures::new(Some(&part.features), Some(&part.lines)),
                exclude: part.exclude.clone(),
                defconfig: part
                    .config
                    .iter()
                    .filter_map(|entry| kconfig::parse_line(entry))
                    .map(|r| {
                        let (symbol, value) = config_pair(&r);
                        SymbolValue {
                            symbol,
                            value,
                            line: None,
                        }
                    })
                    .chain(values_in_file_order(&part.defconfig, Some(&part.lines)))
                    .collect(),
                vendor_slots: Vec::new(),
                cmdline: layer_args(Some(&part.cmdline), Some(&part.lines)),
                module_load: ModuleLoad::default(),
                module_groups: Vec::new(),
                relations: BTreeMap::new(),
                notes: None,
            });
        }
        Ok(layers)
    }

    /// Merges the layers of `(device, branch)` and, when given, `profile`.
    /// `read_fragment` reads a profile `config` entry that is a fragment file
    /// (relative to the project root); its symbols override the device
    /// layers like inline lines do. `ids` maps a feature name to the IDs it
    /// stands for (see [`FeatureIds`]); the merged list holds those IDs.
    pub fn resolve(
        &self,
        device_id: &str,
        branch: &str,
        profile: Option<&Profile>,
        read_fragment: &dyn Fn(&str) -> Option<String>,
        ids: &FeatureIds<'_>,
    ) -> Result<ResolvedDevice, ConfigError> {
        self.resolve_for(
            device_id,
            branch,
            profile.and_then(|p| p.stock.as_deref()),
            profile,
            read_fragment,
            ids,
        )
    }

    /// [`Devices::resolve`] with the stock layer `stock` (and the OEM OS
    /// version it names) instead of the profile's. The module set is the
    /// stock's; without a stock it is every stock file's.
    pub fn resolve_for(
        &self,
        device_id: &str,
        branch: &str,
        stock: Option<&str>,
        profile: Option<&Profile>,
        read_fragment: &dyn Fn(&str) -> Option<String>,
        ids: &FeatureIds<'_>,
    ) -> Result<ResolvedDevice, ConfigError> {
        self.merge_layers(
            device_id,
            branch,
            stock,
            profile,
            read_fragment,
            ids,
            GroupCheck::Lock,
        )
    }

    /// [`Devices::resolve_for`]; with [`GroupCheck::Ids`] a group of a source
    /// repository vendor that `lunar.lock` does not have for the branch is
    /// no problem (loading the project).
    #[expect(
        clippy::too_many_arguments,
        reason = "resolve_for and the group check it skips while loading"
    )]
    fn merge_layers(
        &self,
        device_id: &str,
        branch: &str,
        stock: Option<&str>,
        profile: Option<&Profile>,
        read_fragment: &dyn Fn(&str) -> Option<String>,
        ids: &FeatureIds<'_>,
        groups: GroupCheck,
    ) -> Result<ResolvedDevice, ConfigError> {
        let device = self.device(device_id)?;
        let data = self.branch(device_id, device, branch)?;
        let layers = self.layers_for(device_id, branch, stock, profile)?;
        let stock = self
            .stock(device_id, device, stock)?
            .map(|s| s.id.to_string());
        let module_sets = match &stock {
            Some(stock) => vec![module_set_name(device_id, stock)],
            None => device.module_sets(device_id),
        };
        let mut problems = Vec::new();
        let mut warnings = Vec::new();

        // Names are compared as the feature IDs they stand for, so an ID in
        // one layer and its alias in another are one feature, and an alias
        // in `exclude` removes the ID.
        let ids_of = |name: &str| ids(name).unwrap_or_else(|| vec![name.to_string()]);
        // Every ID some layer lists, for the unmatched-exclude warning.
        let mut listed: BTreeSet<String> = BTreeSet::new();
        // Each layer's entries by the ID they stand for, with the name written.
        let mut by_layer: Vec<Vec<(String, &LayerFeature)>> = Vec::new();
        for layer in &layers {
            let mut in_layer: Vec<(String, &LayerFeature)> = Vec::new();
            let entries = &layer.listed.entries;
            for (index, entry) in entries.iter().enumerate() {
                let name = &entry.name;
                if entries[..index].iter().any(|e| &e.name == name) {
                    problems.push(format!(
                        "{}: feature {name} is listed more than once in this layer",
                        layer.origin.file
                    ));
                    continue;
                }
                let expanded = ids_of(name);
                if (expanded.len() != 1 || &expanded[0] != name)
                    && layer.origin.layer == Layer::Profile
                {
                    // Profiles name features by ID; an old name is an error
                    // there (spec §7.3) and a warning in the device layers.
                    problems.push(format!(
                        "{}: feature name {name} is an old name (alias) of {}; profiles must use the ID{}",
                        layer.origin.file,
                        expanded.join(", "),
                        if expanded.len() == 1 { "" } else { "s" }
                    ));
                } else if expanded.len() != 1 || &expanded[0] != name {
                    warnings.push(format!(
                        "{}: feature name {name} is an alias of {}; use the ID{} instead",
                        layer.origin.file,
                        expanded.join(", "),
                        if expanded.len() == 1 { "" } else { "s" }
                    ));
                }
                for id in expanded {
                    if let Some((_, other)) = in_layer.iter().find(|(seen, _)| *seen == id) {
                        problems.push(format!(
                            "{}: feature {id} is listed more than once in this layer (as {} and {name})",
                            layer.origin.file, other.name
                        ));
                        continue;
                    }
                    listed.insert(id.clone());
                    in_layer.push((id, entry));
                }
            }
            by_layer.push(in_layer);
        }
        // The initial order: the features of every table layer in ID order,
        // then those of the array layers in layer and written order (a
        // feature already placed keeps its place).
        let mut order: Vec<String> = layers
            .iter()
            .zip(&by_layer)
            .filter(|(layer, _)| layer.listed.table)
            .flat_map(|(_, entries)| entries.iter().map(|(id, _)| id.clone()))
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        for (layer, entries) in layers.iter().zip(&by_layer) {
            if layer.listed.table {
                continue;
            }
            for (id, _) in entries {
                if !order.contains(id) {
                    order.push(id.clone());
                }
            }
        }
        let mut features: Vec<ResolvedFeature> = Vec::new();
        for id in order {
            let mut feature: Option<ResolvedFeature> = None;
            for (layer, entries) in layers.iter().zip(&by_layer) {
                let Some((_, entry)) = entries.iter().find(|(seen, _)| *seen == id) else {
                    continue;
                };
                let feature = feature.get_or_insert_with(|| ResolvedFeature {
                    alias: (id != entry.name).then(|| entry.name.clone()),
                    name: id.clone(),
                    mode: FeatureMode::Builtin,
                    origin: layer.origin.clone(),
                    line: entry.line,
                    mode_origin: None,
                    config: Vec::new(),
                    params: Vec::new(),
                });
                // A later layer's mode wins; an entry that writes none keeps
                // the mode of the layers before it (builtin without one).
                if let Some(mode) = entry.mode {
                    feature.mode = mode;
                    feature.mode_origin = Some((layer.origin.clone(), entry.mode_line));
                }
                merge_settings(&mut feature.config, &entry.config, &layer.origin);
                merge_settings(&mut feature.params, &entry.params, &layer.origin);
            }
            features.extend(feature);
        }
        let mut excluded = Vec::new();
        for (index, layer) in layers.iter().enumerate() {
            for name in &layer.exclude {
                let expanded = ids_of(name);
                if !expanded.iter().any(|id| listed.contains(id)) {
                    warnings.push(format!(
                        "{}: exclude {name} matches no feature of the {} layers of device {} branch {branch}",
                        layer.origin.file,
                        layers.len(),
                        device_id
                    ));
                }
                for id in expanded {
                    // A profile of an extends chain cannot list again what a
                    // profile before it excludes; the extends merge checks
                    // the names, this the IDs an alias stands for.
                    if layer.origin.layer == Layer::Profile && *name != id {
                        let later = layers.iter().zip(&by_layer).skip(index + 1);
                        for (other, entries) in later {
                            if other.origin.layer == Layer::Profile
                                && entries.iter().any(|(seen, _)| *seen == id)
                            {
                                problems.push(format!(
                                    "{} lists feature {id}, which {} excludes as {name}; drop it from that exclude or from this list",
                                    other.origin.file, layer.origin.file
                                ));
                            }
                        }
                    }
                    if let Some(position) = features.iter().position(|f| f.name == id) {
                        let removed = features.remove(position);
                        excluded.push(ExcludedFeature {
                            name: removed.name,
                            from: removed.origin,
                            excluded_by: layer.origin.clone(),
                            line: removed.line,
                        });
                    }
                }
            }
        }

        let mut defconfig: Vec<ResolvedValue> = Vec::new();
        let mut set = |symbol: String, value: String, origin: Origin, line: Option<usize>| {
            if let Some(existing) = defconfig.iter_mut().find(|v| v.symbol == symbol) {
                let mut overrides = std::mem::take(&mut existing.overrides);
                overrides.push(existing.origin.clone());
                *existing = ResolvedValue {
                    symbol,
                    value,
                    origin,
                    line,
                    overrides,
                };
            } else {
                defconfig.push(ResolvedValue {
                    symbol,
                    value,
                    origin,
                    line,
                    overrides: Vec::new(),
                });
            }
        };
        let mut config_files = Vec::new();
        for layer in &layers {
            if layer.origin.layer != Layer::Profile {
                for item in &layer.defconfig {
                    set(
                        item.symbol.clone(),
                        item.value.clone(),
                        layer.origin.clone(),
                        item.line,
                    );
                }
                continue;
            }
            let Some(part) = profile
                .map(Profile::parts)
                .unwrap_or_default()
                .iter()
                .find(|part| part.file() == layer.origin.file)
            else {
                continue;
            };
            for entry in part.config.iter() {
                if let Some(requested) = kconfig::parse_line(entry) {
                    let (symbol, value) = config_pair(&requested);
                    set(symbol, value, layer.origin.clone(), None);
                    continue;
                }
                config_files.push(entry.clone());
                for requested in read_fragment(entry)
                    .as_deref()
                    .map(kconfig::parse_fragment)
                    .unwrap_or_default()
                {
                    let (symbol, value) = config_pair(&requested);
                    set(
                        symbol,
                        value,
                        Origin {
                            layer: Layer::Profile,
                            file: entry.clone(),
                        },
                        None,
                    );
                }
            }
            for item in values_in_file_order(&part.defconfig, Some(&part.lines)) {
                set(item.symbol, item.value, layer.origin.clone(), item.line);
            }
        }

        let mut layer_cmdline: Vec<ResolvedArg> = Vec::new();
        let mut module_load = ResolvedModuleLoad::default();
        for layer in &layers {
            for arg in &layer.cmdline {
                let entry = ResolvedArg {
                    key: arg.key.clone(),
                    value: arg.value.clone(),
                    origin: layer.origin.clone(),
                    line: arg.line,
                    overrides: Vec::new(),
                };
                match layer_cmdline.iter_mut().find(|a| a.key == arg.key) {
                    Some(existing) => {
                        let mut overrides = std::mem::take(&mut existing.overrides);
                        overrides.push(existing.origin.clone());
                        *existing = ResolvedArg { overrides, ..entry };
                    }
                    None => layer_cmdline.push(entry),
                }
            }
            for module in &layer.module_load.first {
                if !module_load.first.iter().any(|m| &m.name == module) {
                    module_load.first.push(ResolvedName {
                        name: module.clone(),
                        origin: layer.origin.clone(),
                    });
                }
            }
            for (module, reason) in &layer.module_load.skip {
                let entry = ResolvedSkip {
                    module: module.clone(),
                    reason: reason.clone(),
                    origin: layer.origin.clone(),
                };
                match module_load.skip.iter_mut().find(|s| &s.module == module) {
                    Some(existing) => *existing = entry,
                    None => module_load.skip.push(entry),
                }
            }
        }

        let mut vendor_slots: Vec<ResolvedSlots> = Vec::new();
        for layer in &layers {
            for item in &layer.vendor_slots {
                let entry = ResolvedSlots {
                    module: item.module.clone(),
                    slots: item.slots.clone(),
                    origin: layer.origin.clone(),
                };
                match vendor_slots.iter_mut().find(|s| s.module == item.module) {
                    Some(existing) => *existing = entry,
                    None => vendor_slots.push(entry),
                }
            }
        }

        let listed: Vec<(&Origin, &[LayerGroup])> = layers
            .iter()
            .map(|layer| (&layer.origin, layer.module_groups.as_slice()))
            .collect();
        let (module_group_configs, group_problems) = module_groups::merge(
            &listed,
            branch,
            self.known_source_groups(),
            &module_load.skip,
        );
        if groups == GroupCheck::Lock {
            let details = group_problems
                .iter()
                .find(|err| err.details.code.is_some())
                .map(|err| err.details.clone());
            problems.extend(group_problems.into_iter().flat_map(|err| err.problems));
            if let Some(details) = details {
                return Err(ConfigError { problems, details });
            }
        }
        let groups = module_group_configs;

        if !problems.is_empty() {
            return Err(ConfigError::many(problems));
        }
        Ok(ResolvedDevice {
            device: device_id.to_string(),
            branch: branch.to_string(),
            stock,
            source: data.source(branch).to_string(),
            status: data.status,
            delivery: data.delivery,
            module_sets,
            module_groups: groups.iter().map(|g| g.id.clone()).collect(),
            module_group_configs: groups,
            features,
            excluded,
            defconfig,
            config_files,
            vendor_slots,
            layer_cmdline,
            module_load,
            relations: layers
                .iter()
                .flat_map(|layer| {
                    layer
                        .relations
                        .iter()
                        .map(|(feature, relations)| ResolvedRelations {
                            feature: feature.clone(),
                            relations: relations.clone(),
                            origin: layer.origin.clone(),
                        })
                })
                .collect(),
            warnings,
        })
    }

    /// Checks a profile's `device` and `stock`: both or neither are set, the
    /// device exists and has a branch whose source is the profile's source,
    /// the stock file exists, and the layers merge. Problems of the board
    /// layout go to `b`.
    pub(crate) fn validate_profile(&self, profile: &Profile, p: &mut Problems, b: &mut Problems) {
        match (&profile.device, &profile.stock) {
            (Some(_), None) => b.push(
                "device needs stock: name the stock firmware the build is for (a file of boards/device/<device>/stock/)",
            ),
            (None, Some(_)) => b.push("stock needs device: name the device whose stock firmware it is"),
            _ => {}
        }
        if profile.module_groups.is_some() {
            b.push(
                "module_groups is not written in profiles: the board layers (soc, oem, os, device, stock) select the module groups and their config",
            );
        }
        let Some(id) = &profile.device else { return };
        let device = match self.device(id) {
            Ok(device) => device,
            Err(_) if self.unreadable.contains(&device_file(id)) => return,
            Err(err) => {
                p.push(format!("device: {err}"));
                return;
            }
        };
        if let Some(stock) = &profile.stock {
            if self.unreadable.contains(&stock_file(id, stock)) {
                return;
            }
            if !device.stock.contains_key(stock) {
                b.push(format!(
                    "stock {stock:?} does not exist ({} is missing)",
                    stock_file(id, stock)
                ));
                return;
            }
        }
        let branch = match self.branch_for_source(id, device, &profile.source) {
            Ok(branch) => branch,
            Err(err) => {
                p.push(format!(
                    "source {:?} does not match device {id}: {err}",
                    profile.source
                ));
                return;
            }
        };
        // Loading the project reads no vendor source: aliases are not
        // resolved here, only the layers' structure is checked. Builds,
        // `lunar profile show` and `lunar device gaps` merge again with the
        // vendor index. Nor does it need the groups of lunar.lock, which
        // `lunar vendor lock` writes for a loaded project.
        if let Err(err) = self.merge_layers(
            id,
            branch,
            profile.stock.as_deref(),
            Some(profile),
            &|_| None,
            &names_as_written,
            GroupCheck::Ids,
        ) {
            for problem in err.problems {
                p.push(problem);
            }
        }
    }
}

/// What a merge checks of the groups of source repository vendors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupCheck {
    /// Their IDs only (loading the project).
    Ids,
    /// That `lunar.lock` has them for the branch.
    Lock,
}

/// The hint of an `E-BOARD` error from loading the project.
pub(crate) const BOARD_HINT: &str = "fix the board files reported in the message: IDs come from the paths under boards/, and each layer writes only its own keys (docs/en/reference/boards.md)";

/// The hint of the `E-BOARD` error for the directories of the old layout.
const LEGACY_HINT: &str = "move socs/<id>.toml to boards/soc/<vendor>/<codename>.toml, oems/<id>.toml to boards/oem/<id>/oem.toml and devices/<id>.toml to boards/device/<id>/device.toml with one stock/<firmware>.toml per module set, and drop id, vendor, codename and module_sets from the files";

/// The keys `layer` may write, from a table of [`BRANCH_KEYS`] or [`TOP_KEYS`].
fn allowed(table: &[(Layer, &'static [&'static str])], layer: Layer) -> &'static [&'static str] {
    table
        .iter()
        .find(|(l, _)| *l == layer)
        .map_or(&[], |(_, keys)| *keys)
}

/// Reports the keys of a board file that its layer may not write. Keys that
/// no layer writes are left to the parser, which rejects them.
fn check_keys(table: &toml::Table, layer: Layer, b: &mut Problems) {
    let top = allowed(TOP_KEYS, layer);
    for key in table.keys() {
        let key = key.as_str();
        if key == "kernel" || top.contains(&key) || !KNOWN_TOP_KEYS.contains(&key) {
            continue;
        }
        if matches!(key, "id" | "vendor" | "codename") {
            b.push(format!(
                "{key} is not written in board files: the path gives it"
            ));
        } else {
            b.push(format!(
                "{key} is not allowed in the {layer} layer (allowed: {})",
                top.join(", ")
            ));
        }
    }
    let Some(toml::Value::Table(kernel)) = table.get("kernel") else {
        return;
    };
    let keys = allowed(BRANCH_KEYS, layer);
    for (branch, data) in kernel {
        let toml::Value::Table(data) = data else {
            continue;
        };
        if let Some(toml::Value::Array(old)) = data.get("module_groups")
            && keys.contains(&"module_groups")
        {
            b.push(old_module_groups(branch, old));
        }
        for key in data.keys() {
            let key = key.as_str();
            if keys.contains(&key) || !KNOWN_BRANCH_KEYS.contains(&key) {
                continue;
            }
            if key == "module_sets" {
                b.push(format!(
                    "kernel.{branch}.module_sets is not written: the module sets of a device are <device>-<stock> for each file of its stock/ directory"
                ));
            } else {
                b.push(format!(
                    "kernel.{branch}.{key} is not allowed in the {layer} layer (allowed: {})",
                    keys.join(", ")
                ));
            }
        }
    }
}

/// The problem of a `module_groups` array, the old form, with the table that
/// replaces it.
fn old_module_groups(branch: &str, old: &[toml::Value]) -> String {
    let entries: Vec<String> = old
        .iter()
        .map(|item| match item {
            toml::Value::String(id) => format!("{} = {{}}", toml::Value::String(id.clone())),
            other => format!("{other} = {{}}"),
        })
        .collect();
    format!(
        "kernel.{branch}.module_groups is an array, the old form; write a table keyed by group ID: module_groups = {{ {} }}",
        entries.join(", ")
    )
}

/// The board files [`load`] read: those that exist but were not read, and
/// the lines of those that were.
#[derive(Default)]
struct ReadFiles {
    unreadable: BTreeSet<String>,
    lines: BTreeMap<String, Lines>,
}

/// Reads the board file `file` of `layer`; a file that exists but is not
/// read (its problems are reported) goes to `read.unreadable`.
fn read_layer<T: DeserializeOwned>(
    root: &Path,
    file: &str,
    layer: Layer,
    problems: &mut Vec<String>,
    board: &mut Vec<String>,
    read: &mut ReadFiles,
) -> Option<T> {
    read_layer_keys(root, file, layer, problems, board, read).map(|(value, _)| value)
}

/// [`read_layer`] with the tables of plugins that a soc or oem file
/// writes ([`claims_tables`]).
fn read_layer_keys<T: DeserializeOwned>(
    root: &Path,
    file: &str,
    layer: Layer,
    problems: &mut Vec<String>,
    board: &mut Vec<String>,
    read: &mut ReadFiles,
) -> Option<(T, WrittenTables)> {
    let value = parse_layer(root, file, layer, problems, board, &mut read.lines);
    if value.is_none() {
        read.unreadable.insert(file.to_string());
    }
    value
}

/// Whether a top-level table `key` of a file of `layer` is kept as written
/// for the plugins: in a soc or oem file, any table that lunar does not
/// read itself (neither a board key nor a profile key). Other layers write
/// no registered keys yet, so such a table stays an unknown key there.
fn claims_tables(layer: Layer, key: &str) -> bool {
    matches!(layer, Layer::Soc | Layer::Oem)
        && key != "kernel"
        && !KNOWN_TOP_KEYS.contains(&key)
        && !RESERVED_TABLES.contains(&key)
}

fn parse_layer<T: DeserializeOwned>(
    root: &Path,
    file: &str,
    layer: Layer,
    problems: &mut Vec<String>,
    board: &mut Vec<String>,
    lines: &mut BTreeMap<String, Lines>,
) -> Option<(T, WrittenTables)> {
    let text = match fs::read_to_string(root.join(file)) {
        Ok(text) => text,
        Err(err) => {
            problems.push(format!("{file}: cannot read: {err}"));
            return None;
        }
    };
    let table: toml::Table = match toml::from_str(&text) {
        Ok(table) => table,
        Err(err) => {
            problems.push(format!("{file}: {}", err.to_string().trim_end()));
            return None;
        }
    };
    let before = board.len();
    check_keys(&table, layer, &mut Problems::new(board, file));
    if board.len() != before {
        return None;
    }
    match super::extends::parse_claimed(&text, &|key| claims_tables(layer, key)) {
        Ok(value) => {
            lines.insert(file.to_string(), Lines::new(&text));
            Some(value)
        }
        Err(err) => {
            problems.push(format!("{file}: {}", err.to_string().trim_end()));
            None
        }
    }
}

/// A directory entry: its name, and whether it is a directory.
struct Entry {
    name: String,
    dir: bool,
}

impl Entry {
    /// The stem of a `.toml` file.
    fn toml_stem(&self) -> Option<&str> {
        if self.dir {
            None
        } else {
            self.name.strip_suffix(".toml")
        }
    }
}

/// The entries of `dir` (relative to `root`) in name order, without hidden
/// ones (names starting with '.'); none when it does not exist.
fn entries(root: &Path, dir: &str, problems: &mut Vec<String>) -> Vec<Entry> {
    let read = match fs::read_dir(root.join(dir)) {
        Ok(read) => read,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                problems.push(format!("{dir}/: cannot read directory: {err}"));
            }
            return Vec::new();
        }
    };
    let mut out: Vec<Entry> = read
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let dir = entry.path().is_dir();
            entry
                .file_name()
                .into_string()
                .ok()
                .map(|name| Entry { name, dir })
        })
        // Hidden entries are editor locks, AppleDouble files and the like.
        .filter(|entry| !entry.name.starts_with('.'))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Checks that the path segment `name` of `path` is a valid ID.
fn valid_segment(name: &str, path: &str, b: &mut Vec<String>) -> bool {
    let valid = is_identifier(name);
    if !valid {
        b.push(format!(
            "{path}: {name:?} is not a valid ID (letters, digits, '-', '_' and '.', not starting with '-' or '.')"
        ));
    }
    valid
}

/// The `.toml` files of `dir`, a directory of files of one layer, by stem.
/// Directories and stems that are not IDs are problems in `board`.
fn layer_files(
    root: &Path,
    dir: &str,
    expected: &str,
    problems: &mut Vec<String>,
    board: &mut Vec<String>,
) -> Vec<String> {
    let mut stems = Vec::new();
    for entry in entries(root, dir, problems) {
        if entry.dir {
            board.push(format!(
                "{dir}/{}/: unexpected directory ({expected})",
                entry.name
            ));
        } else if let Some(stem) = entry.toml_stem()
            && valid_segment(stem, &format!("{dir}/{}", entry.name), board)
        {
            stems.push(stem.to_string());
        }
    }
    stems
}

/// Reads the board descriptions under `boards/`. Problems of the layout go
/// to `board`, the others (files that cannot be read or parsed) to
/// `problems`.
pub(crate) fn load(root: &Path, problems: &mut Vec<String>, board: &mut Vec<String>) -> Devices {
    let mut devices = Devices::default();
    let mut read = ReadFiles::default();
    let unread = &mut read;
    for entry in entries(root, BOARDS_DIR, problems) {
        let known = entry.dir && matches!(entry.name.as_str(), "soc" | "oem" | "device");
        if !known && (entry.dir || entry.toml_stem().is_some()) {
            board.push(format!(
                "{BOARDS_DIR}/{}: not a board directory ({BOARDS_DIR}/ holds soc/, oem/ and device/)",
                entry.name
            ));
        }
    }

    for vendor in entries(root, SOC_DIR, problems) {
        if !vendor.dir {
            if vendor.toml_stem().is_some() {
                board.push(format!(
                    "{SOC_DIR}/{}: a SoC file belongs in {SOC_DIR}/<vendor>/<codename>.toml",
                    vendor.name
                ));
            }
            continue;
        }
        let dir = format!("{SOC_DIR}/{}", vendor.name);
        if !valid_segment(&vendor.name, &format!("{dir}/"), board) {
            continue;
        }
        let expected = format!("a SoC is {SOC_DIR}/<vendor>/<codename>.toml");
        for stem in layer_files(root, &dir, &expected, problems, board) {
            let id = format!("{}/{stem}", vendor.name);
            if let Some((mut soc, keys)) =
                read_layer_keys::<Soc>(root, &soc_file(&id), Layer::Soc, problems, board, unread)
            {
                soc.keys = keys;
                devices.socs.insert(id, soc);
            }
        }
    }

    for brand in entries(root, OEM_DIR, problems) {
        if !brand.dir {
            if brand.toml_stem().is_some() {
                board.push(format!(
                    "{OEM_DIR}/{}: an OEM file belongs in {OEM_DIR}/<brand>/oem.toml",
                    brand.name
                ));
            }
            continue;
        }
        let id = brand.name;
        let dir = format!("{OEM_DIR}/{id}");
        if !valid_segment(&id, &format!("{dir}/"), board) {
            continue;
        }
        let mut found = false;
        let mut os = BTreeMap::new();
        for entry in entries(root, &dir, problems) {
            match (entry.name.as_str(), entry.dir) {
                ("oem.toml", false) => found = true,
                ("os", true) => {
                    let expected = format!("an OS version is {dir}/os/<os>.toml");
                    for stem in layer_files(root, &format!("{dir}/os"), &expected, problems, board)
                    {
                        if let Some(data) = read_layer(
                            root,
                            &os_file(&id, &stem),
                            Layer::Os,
                            problems,
                            board,
                            unread,
                        ) {
                            os.insert(stem, data);
                        }
                    }
                }
                _ if !entry.dir && entry.toml_stem().is_none() => {}
                (name, _) => board.push(format!(
                    "{dir}/{name}: not an OEM file (an OEM directory holds oem.toml and os/)"
                )),
            }
        }
        if !found {
            board.push(format!("{dir}/: oem.toml is missing"));
            continue;
        }
        if let Some((mut oem, keys)) =
            read_layer_keys::<Oem>(root, &oem_file(&id), Layer::Oem, problems, board, unread)
        {
            oem.os = os;
            oem.keys = keys;
            devices.oems.insert(id, oem);
        }
    }

    for codename in entries(root, DEVICE_DIR, problems) {
        if !codename.dir {
            if codename.toml_stem().is_some() {
                board.push(format!(
                    "{DEVICE_DIR}/{}: a device file belongs in {DEVICE_DIR}/<codename>/device.toml",
                    codename.name
                ));
            }
            continue;
        }
        let id = codename.name;
        let dir = format!("{DEVICE_DIR}/{id}");
        if !valid_segment(&id, &format!("{dir}/"), board) {
            continue;
        }
        let mut found = false;
        let mut stock = BTreeMap::new();
        for entry in entries(root, &dir, problems) {
            match (entry.name.as_str(), entry.dir) {
                ("device.toml", false) => found = true,
                ("stock", true) => {
                    let expected = format!("a stock firmware is {dir}/stock/<firmware>.toml");
                    for stem in
                        layer_files(root, &format!("{dir}/stock"), &expected, problems, board)
                    {
                        if let Some(data) = read_layer(
                            root,
                            &stock_file(&id, &stem),
                            Layer::Stock,
                            problems,
                            board,
                            unread,
                        ) {
                            stock.insert(stem, data);
                        }
                    }
                }
                _ if !entry.dir && entry.toml_stem().is_none() => {}
                (name, _) => board.push(format!(
                    "{dir}/{name}: not a device file (a device directory holds device.toml and stock/)"
                )),
            }
        }
        if !found {
            board.push(format!("{dir}/: device.toml is missing"));
            continue;
        }
        if let Some(mut device) = read_layer::<Device>(
            root,
            &device_file(&id),
            Layer::Device,
            problems,
            board,
            unread,
        ) {
            device.stock = stock;
            devices.devices.insert(id, device);
        }
    }
    devices.unreadable = read.unreadable;
    devices.lines = read.lines;
    devices
}

/// The `E-BOARD` error for files of the layout before `boards/`: `socs/`,
/// `oems/*.toml` and `devices/`. These are not read, so a project cannot
/// keep both layouts.
pub(crate) fn legacy_layout(root: &Path) -> Option<ConfigError> {
    let mut problems = Vec::new();
    let mut ignore = Vec::new();
    for dir in ["socs", "oems", "devices"] {
        if !root.join(dir).is_dir() {
            continue;
        }
        let files: Vec<Entry> = entries(root, dir, &mut ignore)
            .into_iter()
            .filter(|entry| entry.toml_stem().is_some())
            .collect();
        if files.is_empty() && dir != "oems" {
            problems.push(format!(
                "{dir}/: a directory of the old board layout; remove it ({BOARDS_DIR}/ replaces it)"
            ));
        }
        for entry in &files {
            let stem = entry.toml_stem().unwrap_or_default();
            let new = match dir {
                "socs" => fs::read_to_string(root.join(dir).join(&entry.name))
                    .ok()
                    .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
                    .and_then(|table| {
                        let vendor = table.get("vendor")?.as_str()?.to_string();
                        let codename = table.get("codename")?.as_str()?.to_string();
                        Some(soc_file(&format!("{vendor}/{codename}")))
                    })
                    .unwrap_or_else(|| soc_file("<vendor>/<codename>")),
                "oems" => oem_file(stem),
                _ => device_file(stem),
            };
            problems.push(format!(
                "{dir}/{}: a file of the old board layout; move it to {new}",
                entry.name
            ));
        }
    }
    (!problems.is_empty()).then(|| {
        ConfigError::many(problems)
            .with_code(E_BOARD)
            .with_hint(LEGACY_HINT)
            .with_next("lunar device list")
    })
}

/// A requested value as a `defconfig` pair: symbol without `CONFIG_`, and
/// `n` for "is not set".
fn config_pair(requested: &kconfig::Requested) -> (String, String) {
    (
        requested
            .symbol
            .strip_prefix("CONFIG_")
            .unwrap_or(&requested.symbol)
            .to_string(),
        requested.value.clone().unwrap_or_else(|| "n".to_string()),
    )
}

/// The profile a build of `profile` uses: the profile itself when it has no
/// `device`, otherwise a copy whose features, block lists and `config` come
/// from the merge of the device layers and the profile. Device-layer
/// values whose symbol the profile does not set are appended to `config`
/// as inline lines, after the profile's own entries, so the names of the
/// profile's fragment files do not change. The merged features are the IDs
/// `ids` resolves the names to.
pub fn effective_profile(
    devices: &Devices,
    profile: &Profile,
    read_fragment: &dyn Fn(&str) -> Option<String>,
    ids: &FeatureIds<'_>,
) -> Result<(Profile, Option<ResolvedDevice>), ConfigError> {
    let Some(id) = &profile.device else {
        return Ok((profile.clone(), None));
    };
    let label = |err: ConfigError| ConfigError {
        problems: err
            .problems
            .into_iter()
            .map(|problem| format!("profile {}: {problem}", profile.name))
            .collect(),
        details: err.details,
    };
    let device = devices.device(id).map_err(label)?;
    let branch = devices
        .branch_for_source(id, device, &profile.source)
        .map_err(label)?;
    let resolved = devices
        .resolve(id, branch, Some(profile), read_fragment, ids)
        .map_err(label)?;
    let mut effective = profile.clone();
    effective.layer_keys = devices.layer_keys(device);
    effective.features = resolved.feature_set();
    effective.layer_feature_origins = resolved
        .features
        .iter()
        .map(|f| (f.name.clone(), (f.origin.file.clone(), f.line)))
        .collect();
    effective.excluded_origins = resolved
        .excluded
        .iter()
        .map(|f| (f.name.clone(), (f.from.file.clone(), f.line)))
        .collect();
    effective.layer_relations = resolved.relations.clone();
    effective.layer_module_groups = resolved.module_group_configs.clone();
    for value in resolved
        .defconfig
        .iter()
        .filter(|v| v.origin.layer != Layer::Profile)
    {
        effective.layer_config.push(value.line());
        let origin = match value.line {
            Some(line) => format!("{}:{line}", value.origin.file),
            None => value.origin.file.clone(),
        };
        effective
            .layer_config_origins
            .insert(format!("CONFIG_{}", value.symbol), origin);
    }
    Ok((effective, Some(resolved)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources() -> BTreeMap<String, Source> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../templates/project/sources");
        ["android14-6.1", "android16-6.12"]
            .iter()
            .map(|id| {
                let text = std::fs::read_to_string(root.join(format!("{id}.toml"))).unwrap();
                (id.to_string(), toml::from_str(&text).unwrap())
            })
            .collect()
    }

    /// SoC `v/s`, OEM `o` with OS version `os1`, device `d` with stock
    /// firmware `1.0` on `os1`.
    fn devices(soc: &str, oem: &str, device: &str) -> Devices {
        layered(soc, oem, OS, device, STOCK)
    }

    fn layered(soc: &str, oem: &str, os: &str, device: &str, stock: &str) -> Devices {
        let mut oem: Oem = toml::from_str(oem).unwrap();
        oem.os
            .insert("os1".to_string(), toml::from_str(os).unwrap());
        let mut device: Device = toml::from_str(device).unwrap();
        device
            .stock
            .insert("1.0".to_string(), toml::from_str(stock).unwrap());
        Devices {
            socs: [("v/s".to_string(), toml::from_str(soc).unwrap())].into(),
            oems: [("o".to_string(), oem)].into(),
            devices: [("d".to_string(), device)].into(),
            ..Default::default()
        }
    }

    const OS: &str = "name = \"OS 1\"\n";
    const STOCK: &str = "os = \"os1\"\n[kernel.\"android14-6.1\"]\nvendor_slots = { gpu = [\"task_struct.android_vendor_data1[3]\"] }\n";

    const SOC: &str = r#"
[kernel."android14-6.1"]
features = ["core/hooks", "core/info"]
defconfig = { ZETA = "y", ALPHA = "m" }
"#;

    const OEM: &str = r#"
[kernel."android14-6.1"]
features = ["core/info", "fs/demo_stats", "mm/compact"]
defconfig = { ALPHA = "y" }
"#;

    const DEVICE: &str = r#"
soc = "v/s"
oem = "o"
[kernel."android14-6.1"]
status = "supported"
features = ["zram/extm"]
exclude = ["mm/compact", "not/listed"]
defconfig = { ZETA = "n", BETA = "1" }
[kernel."android14-6.1".vendor_slots]
zram = ["mem_cgroup.android_oem_data1[1]"]
"#;

    fn profile(extra: &str) -> Profile {
        toml::from_str(&format!(
            "name = \"p\"\ndevice = \"d\"\nstock = \"1.0\"\nsource = \"android14-6.1\"\n{extra}"
        ))
        .unwrap()
    }

    fn no_files(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn each_file_of_an_extends_chain_is_a_profile_layer() {
        let devices = devices(SOC, OEM, DEVICE);
        let parent = crate::config::extends::parse(
            "name = \"base\"\ndevice = \"d\"\nstock = \"1.0\"\nsource = \"android14-6.1\"\nfeatures = [\"extra\", \"more\"]\n[defconfig]\nBETA = \"2\"\nOMEGA = \"y\"\n",
        )
        .unwrap();
        let child = crate::config::extends::parse(
            "name = \"child\"\nextends = \"base\"\nexclude = [\"core/hooks\", \"more\"]\nfeatures = [{ name = \"extra\", mode = \"module\" }]\n[defconfig]\nBETA = \"3\"\n",
        )
        .unwrap();
        let mut problems = Vec::new();
        let p = crate::config::extends::merge(vec![parent, child], &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        let resolved = devices
            .resolve("d", "android14-6.1", Some(&p), &no_files, &names_as_written)
            .unwrap();
        let features: Vec<(&str, &str, FeatureMode)> = resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.origin.file.as_str(), f.mode))
            .collect();
        assert_eq!(
            features,
            [
                ("core/info", "boards/soc/v/s.toml", FeatureMode::Builtin),
                (
                    "fs/demo_stats",
                    "boards/oem/o/oem.toml",
                    FeatureMode::Builtin
                ),
                (
                    "zram/extm",
                    "boards/device/d/device.toml",
                    FeatureMode::Builtin
                ),
                ("extra", "profiles/base.toml", FeatureMode::Module),
            ]
        );
        let extra = &resolved.features[3];
        assert_eq!(
            extra.mode_origin.as_ref().unwrap().0.file,
            "profiles/child.toml"
        );
        let excluded: Vec<(&str, &str)> = resolved
            .excluded
            .iter()
            .map(|e| (e.name.as_str(), e.excluded_by.file.as_str()))
            .collect();
        assert_eq!(
            excluded,
            [
                ("mm/compact", "boards/device/d/device.toml"),
                ("core/hooks", "profiles/child.toml"),
                ("more", "profiles/child.toml"),
            ]
        );
        let values: Vec<(&str, &str, &str, Option<usize>)> = resolved
            .defconfig
            .iter()
            .filter(|v| v.origin.layer == Layer::Profile)
            .map(|v| {
                (
                    v.symbol.as_str(),
                    v.value.as_str(),
                    v.origin.file.as_str(),
                    v.line,
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                ("BETA", "3", "profiles/child.toml", Some(6)),
                ("OMEGA", "y", "profiles/base.toml", Some(8)),
            ]
        );
    }

    #[test]
    fn a_later_profile_cannot_list_what_an_earlier_one_excludes_by_alias() {
        let devices = devices(SOC, OEM, DEVICE);
        let parent = crate::config::extends::parse(
            "name = \"base\"\ndevice = \"d\"\nstock = \"1.0\"\nsource = \"android14-6.1\"\nexclude = [\"old_compact\"]\n",
        )
        .unwrap();
        let child = crate::config::extends::parse(
            "name = \"child\"\nextends = \"base\"\nfeatures = [\"mm/compact\"]\n",
        )
        .unwrap();
        let mut problems = Vec::new();
        let p = crate::config::extends::merge(vec![parent, child], &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        let error = devices
            .resolve("d", "android14-6.1", Some(&p), &no_files, &index_ids)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "profiles/child.toml lists feature mm/compact, which profiles/base.toml excludes as old_compact"
            ),
            "{error}"
        );
    }

    #[test]
    fn layers_merge_in_order_with_exclude_overrides_and_unions() {
        let devices = devices(SOC, OEM, DEVICE);
        let mut problems = Vec::new();
        let mut board = Vec::new();
        devices.validate(&sources(), &mut problems, &mut board);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
        let p = profile(
            "features = [\"core/hooks\", { name = \"extra\", mode = \"module\" }]\nconfig = [\"CONFIG_BETA=2\"]\n",
        );
        let resolved = devices
            .resolve("d", "android14-6.1", Some(&p), &no_files, &names_as_written)
            .unwrap();
        let names: Vec<(&str, Layer, FeatureMode)> = resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.origin.layer, f.mode))
            .collect();
        assert_eq!(
            names,
            [
                ("core/hooks", Layer::Soc, FeatureMode::Builtin),
                ("core/info", Layer::Soc, FeatureMode::Builtin),
                ("fs/demo_stats", Layer::Oem, FeatureMode::Builtin),
                ("zram/extm", Layer::Device, FeatureMode::Builtin),
                ("extra", Layer::Profile, FeatureMode::Module),
            ]
        );
        assert_eq!(resolved.excluded.len(), 1);
        assert_eq!(resolved.excluded[0].name, "mm/compact");
        assert_eq!(resolved.excluded[0].from.layer, Layer::Oem);
        assert_eq!(resolved.excluded[0].excluded_by.layer, Layer::Device);
        assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);
        assert!(resolved.warnings[0].contains("exclude not/listed matches no feature"));

        let values: Vec<(&str, &str, Layer, usize)> = resolved
            .defconfig
            .iter()
            .map(|v| {
                (
                    v.symbol.as_str(),
                    v.value.as_str(),
                    v.origin.layer,
                    v.overrides.len(),
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                ("ZETA", "n", Layer::Device, 1),
                ("ALPHA", "y", Layer::Oem, 1),
                ("BETA", "2", Layer::Profile, 1),
            ]
        );
        let slots: Vec<(&str, &[String], Layer)> = resolved
            .vendor_slots
            .iter()
            .map(|s| (s.module.as_str(), s.slots.as_slice(), s.origin.layer))
            .collect();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].0, "zram");
        assert_eq!(slots[0].1, ["mem_cgroup.android_oem_data1[1]"]);
        assert_eq!(slots[0].2, Layer::Device);
        assert_eq!(slots[1].0, "gpu");
        assert_eq!(slots[1].2, Layer::Stock);
        assert_eq!(resolved.source, "android14-6.1");
        assert_eq!(resolved.module_sets, ["d-1.0"]);
        let layers: Vec<Layer> = devices
            .layers("d", "android14-6.1", Some(&p))
            .unwrap()
            .iter()
            .map(|l| l.origin.layer)
            .collect();
        assert_eq!(
            layers,
            [
                Layer::Soc,
                Layer::Oem,
                Layer::Os,
                Layer::Device,
                Layer::Stock,
                Layer::Profile
            ]
        );
        assert!(resolved.module_groups.is_empty());
        assert!(
            !serde_json::to_string(&resolved)
                .unwrap()
                .contains("module_groups")
        );
        assert_eq!(resolved.delivery, Delivery::Full);
    }

    #[test]
    fn the_effective_profile_carries_the_merge_and_keeps_profile_values() {
        let devices = devices(SOC, OEM, DEVICE);
        let p = profile("config = [\"frag.config\", \"CONFIG_BETA=2\"]\n");
        let read = |entry: &str| (entry == "frag.config").then(|| "CONFIG_ALPHA=m\n".to_string());
        let (effective, resolved) =
            effective_profile(&devices, &p, &read, &names_as_written).unwrap();
        let resolved = resolved.unwrap();
        assert_eq!(resolved.config_files, ["frag.config"]);
        let names: Vec<&str> = effective.features.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["core/hooks", "core/info", "fs/demo_stats", "zram/extm"]
        );
        assert_eq!(*effective.config, ["frag.config", "CONFIG_BETA=2"]);
        assert_eq!(effective.layer_config, ["CONFIG_ZETA=n"]);
        assert_eq!(
            effective.layer_config_origins["CONFIG_ZETA"],
            "boards/device/d/device.toml"
        );

        let plain: Profile =
            toml::from_str("name = \"p\"\nsource = \"android14-6.1\"\nfeatures = [\"a\"]\n")
                .unwrap();
        let (same, none) =
            effective_profile(&devices, &plain, &no_files, &names_as_written).unwrap();
        assert!(none.is_none());
        assert_eq!(same.features, plain.features);
        assert_eq!(same.config, plain.config);
    }

    /// A stand-in for the vendor index: two aliases and one split alias.
    fn index_ids(name: &str) -> Option<Vec<String>> {
        let ids: &[&str] = match name {
            "old_hooks" => &["core/hooks"],
            "old_compact" => &["mm/compact"],
            "old_extm" => &["zram/extm"],
            "split" => &["a/one", "b/two"],
            "core/hooks" | "core/info" | "fs/demo_stats" | "mm/compact" | "zram/extm" | "a/one"
            | "b/two" => return Some(vec![name.to_string()]),
            _ => return None,
        };
        Some(ids.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn the_merge_compares_ids_so_aliases_dedup_and_exclude() {
        // The device lists core/hooks by its alias (a duplicate of the SoC's
        // ID) and excludes mm/compact by its alias.
        let device = DEVICE
            .replace(
                "features = [\"zram/extm\"]",
                "features = [\"old_hooks\", \"zram/extm\", \"split\"]",
            )
            .replace(
                "exclude = [\"mm/compact\", ",
                "exclude = [\"old_compact\", ",
            );
        let merged = devices(SOC, OEM, &device);
        let resolved = merged
            .resolve("d", "android14-6.1", None, &no_files, &index_ids)
            .unwrap();
        let names: Vec<(&str, Option<&str>, Layer)> = resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.alias.as_deref(), f.origin.layer))
            .collect();
        assert_eq!(
            names,
            [
                ("core/hooks", None, Layer::Soc),
                ("core/info", None, Layer::Soc),
                ("fs/demo_stats", None, Layer::Oem),
                ("zram/extm", None, Layer::Device),
                ("a/one", Some("split"), Layer::Device),
                ("b/two", Some("split"), Layer::Device),
            ]
        );
        assert_eq!(resolved.excluded.len(), 1);
        assert_eq!(resolved.excluded[0].name, "mm/compact");
        assert_eq!(resolved.excluded[0].excluded_by.layer, Layer::Device);
        // Alias warnings, and the unmatched-exclude warning only for the
        // name that matches nothing after resolution.
        let unmatched: Vec<&String> = resolved
            .warnings
            .iter()
            .filter(|w| w.contains("matches no feature"))
            .collect();
        assert_eq!(unmatched.len(), 1, "{:?}", resolved.warnings);
        assert!(unmatched[0].contains("exclude not/listed"));
        assert!(
            resolved.warnings.iter().any(|w| w
                == "boards/device/d/device.toml: feature name old_hooks is an alias of core/hooks; use the ID instead"),
            "{:?}",
            resolved.warnings
        );

        // Names compared as written: the alias is a second feature and the
        // aliased exclude matches nothing.
        let written = merged
            .resolve("d", "android14-6.1", None, &no_files, &names_as_written)
            .unwrap();
        assert!(written.features.iter().any(|f| f.name == "old_hooks"));
        assert!(written.features.iter().any(|f| f.name == "mm/compact"));

        // An ID and its alias inside one layer are a duplicate.
        let twice = DEVICE.replace(
            "features = [\"zram/extm\"]",
            "features = [\"zram/extm\", \"old_extm\"]",
        );
        let err = devices(SOC, OEM, &twice)
            .resolve("d", "android14-6.1", None, &no_files, &index_ids)
            .unwrap_err();
        assert_eq!(
            err.problems,
            [
                "boards/device/d/device.toml: feature zram/extm is listed more than once in this layer (as zram/extm and old_extm)"
            ]
        );
    }

    #[test]
    fn the_profile_mode_overrides_and_its_exclude_joins_the_union() {
        let devices = devices(SOC, OEM, DEVICE);
        // core/info comes from the SoC; the profile asks for a module and
        // excludes fs/demo_stats by an alias-free ID and core/hooks by alias.
        let p = profile(
            "features = [{ name = \"core/info\", mode = \"module\" }]\nexclude = [\"fs/demo_stats\", \"old_hooks\"]\n",
        );
        let mut problems = Vec::new();
        p.validate("p", &sources(), &mut Problems::new(&mut problems, "f"));
        assert!(problems.is_empty(), "{problems:?}");
        let resolved = devices
            .resolve("d", "android14-6.1", Some(&p), &no_files, &index_ids)
            .unwrap();
        let names: Vec<(&str, Layer, FeatureMode)> = resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.origin.layer, f.mode))
            .collect();
        assert_eq!(
            names,
            [
                ("core/info", Layer::Soc, FeatureMode::Module),
                ("zram/extm", Layer::Device, FeatureMode::Builtin),
            ]
        );
        let excluded: Vec<(&str, Layer)> = resolved
            .excluded
            .iter()
            .map(|e| (e.name.as_str(), e.excluded_by.layer))
            .collect();
        assert_eq!(
            excluded,
            [
                ("mm/compact", Layer::Device),
                ("fs/demo_stats", Layer::Profile),
                ("core/hooks", Layer::Profile),
            ]
        );
        let (effective, _) = effective_profile(&devices, &p, &no_files, &index_ids).unwrap();
        assert_eq!(
            *effective.features,
            [
                FeatureRef {
                    name: "core/info".to_string(),
                    mode: FeatureMode::Module
                },
                FeatureRef {
                    name: "zram/extm".to_string(),
                    mode: FeatureMode::Builtin
                },
            ]
        );

        // exclude needs device, and takes feature IDs.
        let plain: Profile = toml::from_str(
            "name = \"p\"\nsource = \"android14-6.1\"\nexclude = [\"core/info\", \"Bad\", \"core/info\"]\n",
        )
        .unwrap();
        let mut problems = Vec::new();
        plain.validate("p", &sources(), &mut Problems::new(&mut problems, "f"));
        assert_eq!(
            problems,
            [
                "f: exclude needs device or extends (it removes features of the device layers or of the profiles this one extends)",
                "f: exclude entry \"Bad\" is not a feature ID or alias (lower-case letters, digits and '_', up to 6 segments joined by '/')",
                "f: exclude lists \"core/info\" more than once",
            ]
        );
    }

    #[test]
    fn duplicates_inside_one_layer_are_errors() {
        let device = DEVICE.replace(
            "features = [\"zram/extm\"]",
            "features = [\"zram/extm\", \"zram/extm\"]",
        );
        let devices = devices(SOC, OEM, &device);
        let mut problems = Vec::new();
        devices.validate(&sources(), &mut problems, &mut Vec::new());
        assert!(
            problems.iter().any(|p| p.contains(
                "boards/device/d/device.toml: kernel.android14-6.1.features lists \"zram/extm\" more than once"
            )),
            "{problems:?}"
        );
        let err = devices
            .resolve("d", "android14-6.1", None, &no_files, &names_as_written)
            .unwrap_err();
        assert_eq!(
            err.problems,
            [
                "boards/device/d/device.toml: feature zram/extm is listed more than once in this layer"
            ]
        );
    }

    #[test]
    fn table_layers_merge_in_id_order_before_array_layers() {
        let soc = "[kernel.\"android14-6.1\"]\nfeatures = { \"z/last\" = {}, \"core/info\" = { config = { level = 1 } } }\n";
        let oem = "[kernel.\"android14-6.1\"]\nfeatures = [\"mm/compact\", \"core/info\"]\n";
        let device = "soc = \"v/s\"\noem = \"o\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nfeatures = { \"b/mid\" = { mode = \"module\" }, \"core/info\" = { config = { level = 2, extra = true }, params = { depth = 3 } } }\n";
        let merged = devices(soc, oem, device);
        let mut problems = Vec::new();
        merged.validate(&sources(), &mut problems, &mut Vec::new());
        assert!(problems.is_empty(), "{problems:?}");
        // The profile's array names b/mid without a mode: the device's
        // module mode stays.
        let p = profile("features = [\"a/first\", \"b/mid\"]\n");
        let resolved = merged
            .resolve("d", "android14-6.1", Some(&p), &no_files, &names_as_written)
            .unwrap();
        let names: Vec<(&str, Layer, FeatureMode)> = resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.origin.layer, f.mode))
            .collect();
        assert_eq!(
            names,
            [
                ("b/mid", Layer::Device, FeatureMode::Module),
                ("core/info", Layer::Soc, FeatureMode::Builtin),
                ("z/last", Layer::Soc, FeatureMode::Builtin),
                ("mm/compact", Layer::Oem, FeatureMode::Builtin),
                ("a/first", Layer::Profile, FeatureMode::Builtin),
            ]
        );
        let info = &resolved.features[1];
        let config: Vec<(&str, String, Layer, usize)> = info
            .config
            .iter()
            .map(|s| {
                (
                    s.key.as_str(),
                    s.value.to_string(),
                    s.origin.layer,
                    s.overrides.len(),
                )
            })
            .collect();
        assert_eq!(
            config,
            [
                ("level", "2".to_string(), Layer::Device, 1),
                ("extra", "true".to_string(), Layer::Device, 0),
            ]
        );
        assert_eq!(info.params[0].key, "depth");
        let mid = &resolved.features[0];
        assert_eq!(mid.mode_origin.as_ref().unwrap().0.layer, Layer::Device);
        // The effective profile carries the values; a profile entry that
        // writes a mode overrides the device's.
        let (effective, _) = effective_profile(&merged, &p, &no_files, &names_as_written).unwrap();
        assert_eq!(
            effective.features.entry("core/info").unwrap().config.len(),
            2
        );
        let builtin = profile("features = [{ name = \"b/mid\", mode = \"builtin\" }]\n");
        let resolved = merged
            .resolve(
                "d",
                "android14-6.1",
                Some(&builtin),
                &no_files,
                &names_as_written,
            )
            .unwrap();
        assert_eq!(resolved.features[0].mode, FeatureMode::Builtin);
        assert_eq!(
            resolved.features[0].mode_origin.as_ref().unwrap().0.layer,
            Layer::Profile
        );

        // A table selects what the same array selects.
        let array = "soc = \"v/s\"\noem = \"o\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nfeatures = [\"zram/extm\", \"core/hooks\"]\n";
        let table = "soc = \"v/s\"\noem = \"o\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nfeatures = { \"zram/extm\" = {}, \"core/hooks\" = {} }\n";
        let names = |device: &str| -> BTreeSet<String> {
            devices(OS, OS, device)
                .resolve("d", "android14-6.1", None, &no_files, &names_as_written)
                .unwrap()
                .features
                .into_iter()
                .map(|f| f.name)
                .collect()
        };
        assert_eq!(names(array), names(table));

        // An ID and its alias in one table are a duplicate.
        let twice = "soc = \"v/s\"\noem = \"o\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nfeatures = { \"zram/extm\" = {}, \"old_extm\" = {} }\n";
        let err = devices(OS, OS, twice)
            .resolve("d", "android14-6.1", None, &no_files, &index_ids)
            .unwrap_err();
        assert!(
            err.problems
                .iter()
                .any(|p| p.contains("feature zram/extm is listed more than once in this layer")),
            "{:?}",
            err.problems
        );
    }

    #[test]
    fn a_profile_source_must_match_a_device_branch() {
        let devices = devices(SOC, OEM, DEVICE);
        let p: Profile = toml::from_str(
            "name = \"p\"\ndevice = \"d\"\nstock = \"1.0\"\nsource = \"android16-6.12\"\n",
        )
        .unwrap();
        let mut problems = Vec::new();
        devices.validate_profile(
            &p,
            &mut Problems::new(&mut problems, "profiles/p.toml"),
            &mut Problems::new(&mut Vec::new(), "profiles/p.toml"),
        );
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].starts_with("profiles/p.toml: source \"android16-6.12\" does not match device d: device d has no branch whose source is \"android16-6.12\" (android14-6.1 uses android14-6.1)"),
            "{problems:?}"
        );
        let err = effective_profile(&devices, &p, &no_files, &names_as_written).unwrap_err();
        assert!(err.problems[0].starts_with("profile p: device d has no branch"));

        let unknown: Profile = toml::from_str(
            "name = \"p\"\ndevice = \"x\"\nstock = \"1.0\"\nsource = \"android14-6.1\"\n",
        )
        .unwrap();
        let mut problems = Vec::new();
        devices.validate_profile(
            &unknown,
            &mut Problems::new(&mut problems, "f"),
            &mut Problems::new(&mut Vec::new(), "f"),
        );
        assert_eq!(problems, ["f: device: unknown device \"x\" (known: d)"]);
    }

    #[test]
    fn files_are_validated() {
        let device = DEVICE
            .replace("soc = \"v/s\"", "soc = \"v/missing\"")
            .replace(
                "status = \"supported\"",
                "status = \"supported\"\nsource = \"android16-6.12\"",
            )
            .replace("BETA = \"1\"", "beta = \"1\", GAMMA = \"y\\nCONFIG_X=y\"")
            .replace("mem_cgroup.android_oem_data1[1]", "not a slot");
        let devices = devices(SOC, OEM, &device);
        let mut problems = Vec::new();
        let mut board = Vec::new();
        devices.validate(&sources(), &mut problems, &mut board);
        assert_eq!(
            board,
            [
                "boards/device/d/device.toml: soc \"v/missing\" does not exist (boards/soc/v/missing.toml is missing)"
            ]
        );
        let expected = [
            "boards/device/d/device.toml: kernel.android14-6.1.defconfig: key \"beta\" must be an upper-case Kconfig symbol without the CONFIG_ prefix",
            "boards/device/d/device.toml: kernel.android14-6.1.defconfig: value of GAMMA must not contain a line break",
            "boards/device/d/device.toml: kernel.android14-6.1.vendor_slots.zram: slot \"not a slot\" must look like <struct>.<field>[<index>]",
            "boards/device/d/device.toml: kernel.android14-6.1.source \"android16-6.12\" has KMI branch android16-6.12, not android14-6.1",
        ];
        for line in expected {
            assert!(problems.iter().any(|p| p == line), "{line}\n{problems:?}");
        }
        assert_eq!(problems.len(), expected.len(), "{problems:?}");
        assert!(toml::from_str::<Device>("soc = \"s\"\noem = \"o\"\nextra = 1\n").is_err());
        assert!(
            toml::from_str::<Device>(
                "soc = \"s\"\noem = \"o\"\n[kernel.\"a\"]\nstatus = \"retired\"\n"
            )
            .is_err()
        );
    }

    fn board_dir(name: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/board-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A board tree with one SoC, OEM, OS version, device and stock file.
    fn board_tree(name: &str) -> std::path::PathBuf {
        let root = board_dir(name);
        put(
            &root,
            "boards/soc/qcom/pineapple.toml",
            "arch = \"arm64\"\n",
        );
        put(&root, "boards/oem/xiaomi/oem.toml", "name = \"Xiaomi\"\n");
        put(
            &root,
            "boards/oem/xiaomi/os/hyperos3.toml",
            "name = \"HyperOS 3\"\n",
        );
        put(
            &root,
            "boards/device/aurora/device.toml",
            "soc = \"qcom/pineapple\"\noem = \"xiaomi\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\n",
        );
        put(
            &root,
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            "os = \"hyperos3\"\n",
        );
        root
    }

    fn load_tree(root: &Path) -> (Devices, Vec<String>, Vec<String>) {
        let mut problems = Vec::new();
        let mut board = Vec::new();
        let devices = load(root, &mut problems, &mut board);
        devices.validate(&sources(), &mut problems, &mut board);
        (devices, problems, board)
    }

    #[test]
    fn ids_come_from_the_paths() {
        let root = board_tree("ids");
        let (devices, problems, board) = load_tree(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
        assert_eq!(devices.socs.keys().collect::<Vec<_>>(), ["qcom/pineapple"]);
        assert_eq!(devices.oems.keys().collect::<Vec<_>>(), ["xiaomi"]);
        assert_eq!(
            devices.oems["xiaomi"].os.keys().collect::<Vec<_>>(),
            ["hyperos3"]
        );
        assert_eq!(devices.devices.keys().collect::<Vec<_>>(), ["aurora"]);
        let aurora = &devices.devices["aurora"];
        assert_eq!(
            aurora.stock.keys().collect::<Vec<_>>(),
            ["OS3.0.305.0.WNACNXM"]
        );
        assert_eq!(aurora.module_sets("aurora"), ["aurora-OS3.0.305.0.WNACNXM"]);
        assert_eq!(
            devices.files(),
            [
                "boards/soc/qcom/pineapple.toml",
                "boards/oem/xiaomi/oem.toml",
                "boards/oem/xiaomi/os/hyperos3.toml",
                "boards/device/aurora/device.toml",
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            ]
        );
        let listed = devices.list();
        assert_eq!(listed.devices[0].id, "aurora");
        assert_eq!(listed.devices[0].soc, "qcom/pineapple");
        assert_eq!(
            listed.devices[0].branches[0].module_sets,
            ["aurora-OS3.0.305.0.WNACNXM"]
        );
    }

    /// A plugin that claims `[tune]`: `tune.names` (a list the soc and oem
    /// files may write) and `tune.level` (an int of profiles only).
    fn tune_registry() -> crate::plugin::keys::Registry {
        let manifest: crate::plugin::Manifest = toml::from_str(
            r#"
schema = 1
name = "tune"
version = "1.0.0"
table = "tune"

[keys."tune.names"]
type = "list"
layers = ["profile", "soc", "oem"]
description = "Names"
since = "1.0.0"

[keys."tune.level"]
type = "int"
description = "Level"
since = "1.0.0"
"#,
        )
        .unwrap();
        let source = crate::plugin::keys::KeySource {
            plugin: "tune".to_string(),
            from: "project".to_string(),
            commit: None,
            dir: "plugins/tune".to_string(),
            vendor: None,
        };
        crate::plugin::keys::Registry::of(&[(manifest, source)]).unwrap()
    }

    #[test]
    fn soc_and_oem_files_write_the_keys_whose_layers_allow_it() {
        let root = board_tree("layer-keys");
        put(
            &root,
            "boards/soc/qcom/pineapple.toml",
            "arch = \"arm64\"\n\n[tune]\nnames = [\"a\"]\n",
        );
        put(
            &root,
            "boards/oem/xiaomi/oem.toml",
            "name = \"Xiaomi\"\n[tune]\nnames = [\"b\", \"a\"]\n",
        );
        let (devices, problems, board) = load_tree(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
        assert_eq!(
            devices.socs["qcom/pineapple"]
                .keys
                .raw_keys()
                .keys()
                .collect::<Vec<_>>(),
            ["tune.names"]
        );
        let p: Profile = crate::config::extends::parse(
            "name = \"p\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\nsource = \"android14-6.1\"\n[tune]\nnames = [\"c\"]\nlevel = 3\n",
        )
        .unwrap();
        let (mut effective, _) =
            effective_profile(&devices, &p, &no_files, &names_as_written).unwrap();
        let files: Vec<(KeyLayer, &str)> = effective
            .layer_keys
            .iter()
            .map(|l| (l.layer, l.file.as_str()))
            .collect();
        assert_eq!(
            files,
            [
                (KeyLayer::Soc, "boards/soc/qcom/pineapple.toml"),
                (KeyLayer::Oem, "boards/oem/xiaomi/oem.toml"),
            ]
        );
        assert!(effective.checked_keys().is_err());
        crate::plugin::keys::check_profile_with(&mut effective, &tune_registry()).unwrap();
        let values = &effective.checked_keys().unwrap().values;
        let names = values.iter().find(|v| v.key == "tune.names").unwrap();
        // Merge order: the soc file, the oem file, then the profile.
        assert_eq!(
            names.value,
            crate::plugin::keys::KeyValue::List(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(
            names.origins,
            [
                "boards/soc/qcom/pineapple.toml:4",
                "boards/oem/xiaomi/oem.toml:3",
                "profiles/p.toml:6",
            ]
        );
        assert_eq!(
            names.layers,
            [KeyLayer::Soc, KeyLayer::Oem, KeyLayer::Profile]
        );

        // A key whose layers lack the file's layer is an error.
        put(
            &root,
            "boards/oem/xiaomi/oem.toml",
            "name = \"Xiaomi\"\n[tune]\nlevel = 1\n",
        );
        let (devices, problems, board) = load_tree(&root);
        assert!(
            problems.is_empty() && board.is_empty(),
            "{problems:?} {board:?}"
        );
        let (mut effective, _) =
            effective_profile(&devices, &p, &no_files, &names_as_written).unwrap();
        let err = crate::plugin::keys::check_profile_with(&mut effective, &tune_registry())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "boards/oem/xiaomi/oem.toml:3: tune.level: an oem file cannot write this key"
            ),
            "{err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unsafe_keys_profile_keys_and_other_layers_stay_out_of_board_files() {
        for (file, text) in [
            (
                "boards/soc/qcom/pineapple.toml",
                "[unsafe]\nforce_module_load = true\n",
            ),
            ("boards/oem/xiaomi/oem.toml", "[features]\nx = {}\n"),
            (
                "boards/oem/xiaomi/os/hyperos3.toml",
                "name = \"H\"\n[tune]\nnames = []\n",
            ),
            (
                "boards/device/aurora/device.toml",
                "soc = \"qcom/pineapple\"\noem = \"xiaomi\"\n[tune]\nnames = []\n",
            ),
            (
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
                "os = \"hyperos3\"\n[tune]\nnames = []\n",
            ),
        ] {
            let root = board_tree("layer-keys-refused");
            put(&root, file, text);
            let (_, problems, _) = load_tree(&root);
            assert!(
                problems
                    .iter()
                    .any(|p| p.starts_with(file) && p.contains("unknown field")),
                "{file}: {problems:?}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn misplaced_board_files_are_errors() {
        let root = board_tree("paths");
        put(&root, "boards/soc/flat.toml", "");
        put(&root, "boards/soc/qcom/deep/x.toml", "");
        put(&root, "boards/oem/xiaomi/extra.toml", "");
        put(&root, "boards/oem/bare/os/a.toml", "");
        put(
            &root,
            "boards/device/aurora/stock/-bad.toml",
            "os = \"hyperos3\"\n",
        );
        put(&root, "boards/targets/x.toml", "");
        put(&root, "boards/soc/qcom/README.md", "ignored\n");
        let (_, problems, board) = load_tree(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            board,
            [
                "boards/targets: not a board directory (boards/ holds soc/, oem/ and device/)",
                "boards/soc/flat.toml: a SoC file belongs in boards/soc/<vendor>/<codename>.toml",
                "boards/soc/qcom/deep/: unexpected directory (a SoC is boards/soc/<vendor>/<codename>.toml)",
                "boards/oem/bare/: oem.toml is missing",
                "boards/oem/xiaomi/extra.toml: not an OEM file (an OEM directory holds oem.toml and os/)",
                "boards/device/aurora/stock/-bad.toml: \"-bad\" is not a valid ID (letters, digits, '-', '_' and '.', not starting with '-' or '.')",
            ]
        );
    }

    #[test]
    fn hidden_entries_are_ignored() {
        let root = board_tree("hidden");
        // An editor lock (a dangling link), AppleDouble files, a hidden
        // directory.
        std::os::unix::fs::symlink(
            "user@host.1234",
            root.join("boards/device/aurora/.#device.toml"),
        )
        .unwrap();
        put(
            &root,
            "boards/device/aurora/stock/._OS3.0.305.0.WNACNXM.toml",
            "\0\u{5}",
        );
        put(&root, "boards/soc/._qcom", "");
        put(&root, "boards/.git/x.toml", "");
        let (devices, problems, board) = load_tree(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
        assert_eq!(
            devices.devices["aurora"].stock.keys().collect::<Vec<_>>(),
            ["OS3.0.305.0.WNACNXM"]
        );
    }

    #[test]
    fn a_stock_names_an_os_version_of_its_own_oem() {
        let root = board_tree("os-brand");
        put(&root, "boards/oem/oplus/oem.toml", "");
        put(&root, "boards/oem/oplus/os/coloros15.toml", "");
        put(
            &root,
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            "os = \"coloros15\"\n",
        );
        let (_, _, board) = load_tree(&root);
        assert_eq!(
            board,
            [
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml: os \"coloros15\" does not exist (boards/oem/xiaomi/os/coloros15.toml is missing)"
            ]
        );
    }

    #[test]
    fn files_that_do_not_parse_are_not_reported_missing() {
        let root = board_tree("unreadable");
        put(&root, "boards/oem/xiaomi/oem.toml", "name = \n");
        put(&root, "boards/soc/qcom/pineapple.toml", "arch = \n");
        put(&root, "boards/oem/xiaomi/os/hyperos3.toml", "name = \n");
        let (_, problems, board) = load_tree(&root);
        assert!(board.is_empty(), "{board:?}");
        assert_eq!(problems.len(), 3, "{problems:?}");
        for file in [
            "boards/soc/qcom/pineapple.toml",
            "boards/oem/xiaomi/oem.toml",
            "boards/oem/xiaomi/os/hyperos3.toml",
        ] {
            assert!(
                problems.iter().any(|p| p.starts_with(&format!("{file}: "))),
                "{file}: {problems:?}"
            );
        }

        // A stock file with a key of another layer: the profile that names
        // it gets no second, misleading problem.
        let root = board_tree("unreadable-stock");
        put(
            &root,
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            "os = \"hyperos3\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\n",
        );
        let (devices, _, board) = load_tree(&root);
        assert_eq!(board.len(), 1, "{board:?}");
        let p: Profile = toml::from_str(
            "name = \"p\"\nsource = \"android14-6.1\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\n",
        )
        .unwrap();
        let mut problems = Vec::new();
        let mut board = Vec::new();
        devices.validate_profile(
            &p,
            &mut Problems::new(&mut problems, "profiles/p.toml"),
            &mut Problems::new(&mut board, "profiles/p.toml"),
        );
        assert!(
            problems.is_empty() && board.is_empty(),
            "{problems:?} {board:?}"
        );

        // Only the OS version file does not parse; the OEM reads.
        let root = board_tree("unreadable-os");
        put(&root, "boards/oem/xiaomi/os/hyperos3.toml", "name = \n");
        let (_, problems, board) = load_tree(&root);
        assert!(board.is_empty(), "{board:?}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("boards/oem/xiaomi/os/hyperos3.toml: "),
            "{problems:?}"
        );

        // A device file with a key of another layer: the profile that names
        // the device is not told the device is unknown.
        let root = board_tree("unreadable-device");
        put(
            &root,
            "boards/device/aurora/device.toml",
            "soc = \"qcom/pineapple\"\noem = \"xiaomi\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nrelations = {}\n",
        );
        let (devices, _, board) = load_tree(&root);
        assert_eq!(board.len(), 1, "{board:?}");
        let mut problems = Vec::new();
        let mut board = Vec::new();
        devices.validate_profile(
            &p,
            &mut Problems::new(&mut problems, "profiles/p.toml"),
            &mut Problems::new(&mut board, "profiles/p.toml"),
        );
        assert!(
            problems.is_empty() && board.is_empty(),
            "{problems:?} {board:?}"
        );
    }

    #[test]
    fn without_a_profile_each_stock_file_is_merged() {
        let root = board_tree("each-stock");
        put(
            &root,
            "boards/oem/xiaomi/os/hyperos3.toml",
            "[kernel.\"android14-6.1\"]\nfeatures = [\"os/three\"]\nexclude = [\"no/such\"]\n",
        );
        put(&root, "boards/oem/xiaomi/os/hyperos4.toml", "");
        put(
            &root,
            "boards/device/aurora/stock/OS4.0.toml",
            "os = \"hyperos4\"\n[kernel.\"android14-6.1\"]\nvendor_slots = { zram = [\"mem_cgroup.android_oem_data1[0]\"] }\n",
        );
        let (devices, problems, board) = load_tree(&root);
        assert!(
            problems.is_empty() && board.is_empty(),
            "{problems:?} {board:?}"
        );
        let merges = devices
            .resolve_each_stock("aurora", "android14-6.1")
            .unwrap();
        type Summary<'a> = (
            Option<&'a str>,
            Vec<&'a str>,
            Vec<&'a str>,
            usize,
            Vec<&'a str>,
        );
        let merges: Vec<ResolvedDevice> = merges.into_iter().map(|m| m.result.unwrap()).collect();
        let summary: Vec<Summary> = merges
            .iter()
            .map(|m| {
                (
                    m.stock.as_deref(),
                    m.features.iter().map(|f| f.name.as_str()).collect(),
                    m.vendor_slots.iter().map(|s| s.module.as_str()).collect(),
                    m.warnings.len(),
                    m.module_sets.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    Some("OS3.0.305.0.WNACNXM"),
                    vec!["os/three"],
                    vec![],
                    1,
                    vec!["aurora-OS3.0.305.0.WNACNXM"]
                ),
                (Some("OS4.0"), vec![], vec!["zram"], 0, vec!["aurora-OS4.0"]),
            ]
        );
        assert!(merges[0].warnings[0].contains("exclude no/such matches no feature"));
        let (shown, failed) = devices.show_resolved("aurora", "android14-6.1").unwrap();
        assert!(failed.is_empty());
        assert_eq!(shown.resolved.stock.as_deref(), Some("OS3.0.305.0.WNACNXM"));
        // The top level keeps the module sets of every stock file.
        assert_eq!(
            shown.resolved.module_sets,
            ["aurora-OS3.0.305.0.WNACNXM", "aurora-OS4.0"]
        );
        assert_eq!(shown.other_stocks.len(), 1);
        assert_eq!(shown.other_stocks[0].module_sets, ["aurora-OS4.0"]);
        let layers: Vec<String> = devices
            .show("aurora", "android14-6.1")
            .unwrap()
            .layers
            .iter()
            .map(|l| l.origin.file.clone())
            .collect();
        assert_eq!(
            layers,
            [
                "boards/soc/qcom/pineapple.toml",
                "boards/oem/xiaomi/oem.toml",
                "boards/device/aurora/device.toml",
                "boards/oem/xiaomi/os/hyperos3.toml",
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
                "boards/oem/xiaomi/os/hyperos4.toml",
                "boards/device/aurora/stock/OS4.0.toml",
            ]
        );

        // A second stock file of the same OS version: its OS version layer
        // is listed once.
        put(
            &root,
            "boards/device/aurora/stock/OS3.1.toml",
            "os = \"hyperos3\"\n",
        );
        let (devices, _, _) = load_tree(&root);
        let layers: Vec<String> = devices
            .show("aurora", "android14-6.1")
            .unwrap()
            .layers
            .iter()
            .map(|l| l.origin.file.clone())
            .collect();
        assert_eq!(
            layers[3..],
            [
                "boards/oem/xiaomi/os/hyperos3.toml",
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
                "boards/device/aurora/stock/OS3.1.toml",
                "boards/oem/xiaomi/os/hyperos4.toml",
                "boards/device/aurora/stock/OS4.0.toml",
            ]
        );
    }

    #[test]
    fn a_failed_stock_merge_does_not_hide_the_others() {
        let root = board_tree("failed-stock");
        // No `os`: the load reports it, and the merge of this stock fails.
        put(&root, "boards/device/aurora/stock/OS9.toml", "");
        let (devices, _, board) = load_tree(&root);
        assert_eq!(board.len(), 1, "{board:?}");
        let merges = devices
            .resolve_each_stock("aurora", "android14-6.1")
            .unwrap();
        let outcome: Vec<(Option<&str>, bool)> = merges
            .iter()
            .map(|m| (m.stock.as_deref(), m.result.is_ok()))
            .collect();
        assert_eq!(
            outcome,
            [(Some("OS3.0.305.0.WNACNXM"), true), (Some("OS9"), false)]
        );
        let (shown, failed) = devices.show_resolved("aurora", "android14-6.1").unwrap();
        assert_eq!(shown.resolved.stock.as_deref(), Some("OS3.0.305.0.WNACNXM"));
        assert!(shown.other_stocks.is_empty());
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].stock.as_deref(), Some("OS9"));
        assert!(
            failed[0].error.to_string().starts_with("stock OS9: "),
            "{}",
            failed[0].error
        );
        assert_eq!(failed[0].error.details.code, Some(E_BOARD));
    }

    #[test]
    fn per_stock_items_name_the_stocks_only_some_give() {
        let merges = vec![
            (Some("A".to_string()), vec!["shared", "only a"]),
            (Some("B".to_string()), vec!["shared", "a and b", "shared"]),
            (Some("C".to_string()), vec!["a and b", "shared"]),
        ];
        let merged = per_stock(merges);
        let found: Vec<(&str, Option<String>)> = merged
            .iter()
            .map(|(item, stocks)| (*item, stocks.as_deref().map(stock_note)))
            .collect();
        assert_eq!(
            found,
            [
                ("shared", None),
                ("only a", Some("stock A".to_string())),
                ("a and b", Some("stocks B, C".to_string())),
            ]
        );
        assert_eq!(per_stock(vec![(None, vec![1, 1])]), [(1, None)]);
    }

    #[test]
    fn a_stock_file_names_an_existing_os_version() {
        let root = board_tree("stock-os");
        put(&root, "boards/device/aurora/stock/A.toml", "");
        put(
            &root,
            "boards/device/aurora/stock/B.toml",
            "os = \"hyperos9\"\n",
        );
        let (_, problems, board) = load_tree(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            board,
            [
                "boards/device/aurora/stock/A.toml: os is missing: a stock file names the OS version of oem \"xiaomi\" it runs (boards/oem/xiaomi/os/<os>.toml)",
                "boards/device/aurora/stock/B.toml: os \"hyperos9\" does not exist (boards/oem/xiaomi/os/hyperos9.toml is missing)",
            ]
        );
    }

    #[test]
    fn missing_soc_and_oem_files_are_board_errors() {
        let root = board_tree("missing-refs");
        put(
            &root,
            "boards/device/aurora/device.toml",
            "soc = \"pineapple\"\noem = \"oplus\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\n",
        );
        let (_, _, board) = load_tree(&root);
        assert_eq!(
            board,
            [
                "boards/device/aurora/device.toml: soc \"pineapple\" does not exist (boards/soc/pineapple.toml is missing)",
                "boards/device/aurora/device.toml: oem \"oplus\" does not exist (boards/oem/oplus/oem.toml is missing)",
            ]
        );
    }

    #[test]
    fn each_layer_writes_only_its_keys() {
        let root = board_tree("keys");
        put(
            &root,
            "boards/soc/qcom/pineapple.toml",
            "id = \"sm8650\"\nvendor = \"qcom\"\ncodename = \"pineapple\"\n[kernel.\"android14-6.1\"]\nrelations = {}\nstatus = \"supported\"\n",
        );
        put(
            &root,
            "boards/oem/xiaomi/os/hyperos3.toml",
            "soc = \"qcom/pineapple\"\n[kernel.\"android14-6.1\"]\nvendor_slots = {}\n",
        );
        put(
            &root,
            "boards/device/aurora/device.toml",
            "id = \"aurora\"\nsoc = \"qcom/pineapple\"\noem = \"xiaomi\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nmodule_sets = [\"aurora-x\"]\nrelations = {}\n",
        );
        put(
            &root,
            "boards/oem/xiaomi/oem.toml",
            "[kernel.\"android14-6.1\"]\nvendor_slots = {}\n",
        );
        put(
            &root,
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            "os = \"hyperos3\"\n[kernel.\"android14-6.1\"]\nrelations = {}\nsource = \"android14-6.1\"\n",
        );
        let mut problems = Vec::new();
        let mut board = Vec::new();
        load(&root, &mut problems, &mut board);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            board,
            [
                "boards/soc/qcom/pineapple.toml: codename is not written in board files: the path gives it",
                "boards/soc/qcom/pineapple.toml: id is not written in board files: the path gives it",
                "boards/soc/qcom/pineapple.toml: vendor is not written in board files: the path gives it",
                "boards/soc/qcom/pineapple.toml: kernel.android14-6.1.relations is not allowed in the soc layer (allowed: cmdline, defconfig, exclude, features, module_groups, notes)",
                "boards/soc/qcom/pineapple.toml: kernel.android14-6.1.status is not allowed in the soc layer (allowed: cmdline, defconfig, exclude, features, module_groups, notes)",
                "boards/oem/xiaomi/os/hyperos3.toml: soc is not allowed in the os layer (allowed: name)",
                "boards/oem/xiaomi/os/hyperos3.toml: kernel.android14-6.1.vendor_slots is not allowed in the os layer (allowed: cmdline, defconfig, exclude, features, module_groups, notes, relations)",
                "boards/oem/xiaomi/oem.toml: kernel.android14-6.1.vendor_slots is not allowed in the oem layer (allowed: cmdline, defconfig, exclude, features, module_groups, notes, relations)",
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml: kernel.android14-6.1.relations is not allowed in the stock layer (allowed: cmdline, defconfig, exclude, features, module_groups, module_load, notes, vendor_slots)",
                "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml: kernel.android14-6.1.source is not allowed in the stock layer (allowed: cmdline, defconfig, exclude, features, module_groups, module_load, notes, vendor_slots)",
                "boards/device/aurora/device.toml: id is not written in board files: the path gives it",
                "boards/device/aurora/device.toml: kernel.android14-6.1.module_sets is not written: the module sets of a device are <device>-<stock> for each file of its stock/ directory",
                "boards/device/aurora/device.toml: kernel.android14-6.1.relations is not allowed in the device layer (allowed: cmdline, defconfig, delivery, exclude, features, module_groups, module_load, notes, source, status, vendor_slots)",
            ]
        );
        // A key no layer writes stays a parse error.
        put(
            &root,
            "boards/soc/qcom/pineapple.toml",
            "colour = \"red\"\n",
        );
        let mut problems = Vec::new();
        let mut board = Vec::new();
        load(&root, &mut problems, &mut board);
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("boards/soc/qcom/pineapple.toml: ")
                    && p.contains("unknown field `colour`")),
            "{problems:?}"
        );
    }

    /// The groups of lunar.lock of the module group tests: one for
    /// android14-6.1 built by the scripts, one built by lunar, one for
    /// another branch.
    fn source_groups() -> SourceGroups {
        [
            (
                "groups/v/soc",
                "android14-6.1",
                module_groups::BuiltBy::Scripts,
            ),
            (
                "groups/v/wlan",
                "android14-6.1",
                module_groups::BuiltBy::Lunar,
            ),
            (
                "groups/v/other",
                "android17-6.18",
                module_groups::BuiltBy::Scripts,
            ),
        ]
        .into_iter()
        .map(|(group, branch, builder)| {
            (
                (group.to_string(), branch.to_string()),
                module_groups::SourceGroup {
                    vendor: "v".to_string(),
                    path: group.trim_start_matches("groups/v/").to_string(),
                    commit: "c".repeat(40),
                    builder,
                    lock_mismatch: None,
                },
            )
        })
        .collect()
    }

    /// Loads and checks a board tree with [`source_groups`].
    fn load_with_groups(root: &Path) -> (Devices, Vec<String>, Vec<String>) {
        let mut problems = Vec::new();
        let mut board = Vec::new();
        let mut devices = load(root, &mut problems, &mut board);
        devices.source_groups = source_groups();
        devices.validate(&sources(), &mut problems, &mut board);
        (devices, problems, board)
    }

    const AURORA: &str = "soc = \"qcom/pineapple\"\noem = \"xiaomi\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\n";

    #[test]
    fn module_groups_merge_by_key_with_the_later_layer_winning() {
        let root = board_tree("module-groups");
        put(
            &root,
            "boards/soc/qcom/pineapple.toml",
            "[kernel.\"android14-6.1\"]\nmodule_groups = { \"groups/v/soc\" = { config = { CONFIG_A = \"m\", CONFIG_B = \"y\" } } }\n",
        );
        put(
            &root,
            "boards/device/aurora/device.toml",
            &format!(
                "{AURORA}module_groups = {{ \"groups/v/soc\" = {{ config = {{ CONFIG_A = \"y\" }} }}, \"drivers/wlan\" = {{}} }}\nmodule_load = {{ skip = {{ zram = \"built into the kernel\" }} }}\n"
            ),
        );
        // The stock layer writes them too.
        put(
            &root,
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            "os = \"hyperos3\"\n[kernel.\"android14-6.1\"]\nmodule_groups = { \"groups/v/soc\" = { config = { CONFIG_C = \"n\" } } }\n",
        );
        let (devices, problems, board) = load_with_groups(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
        let resolved = devices
            .resolve_for(
                "aurora",
                "android14-6.1",
                Some("OS3.0.305.0.WNACNXM"),
                None,
                &no_files,
                &names_as_written,
            )
            .unwrap();
        assert_eq!(resolved.module_groups, ["drivers/wlan", "groups/v/soc"]);
        let [wlan, soc] = resolved.module_group_configs.as_slice() else {
            panic!("{:?}", resolved.module_group_configs);
        };
        assert_eq!(wlan.built_by, module_groups::BuiltBy::Lunar);
        assert_eq!(wlan.location.vendor_dir.as_deref(), Some("drivers/wlan"));
        assert!(wlan.config.is_empty());
        assert_eq!(soc.built_by, module_groups::BuiltBy::Scripts);
        assert_eq!(
            soc.location,
            module_groups::GroupLocation {
                vendor: Some("v".to_string()),
                branch: Some("android14-6.1".to_string()),
                path: Some("soc".to_string()),
                commit: Some("c".repeat(40)),
                ..module_groups::GroupLocation::default()
            }
        );
        let values: Vec<_> = soc
            .config
            .iter()
            .map(|v| {
                (
                    v.key.as_str(),
                    v.value.as_str(),
                    v.origin.layer.as_str(),
                    v.overrides.iter().map(|o| o.layer.as_str()).collect(),
                    v.line,
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                ("CONFIG_A", "y", "device", vec!["soc"], Some(5)),
                ("CONFIG_B", "y", "soc", vec![], Some(2)),
                ("CONFIG_C", "n", "stock", vec![], Some(3)),
            ]
        );
        assert_eq!(
            soc.config[0].overrides[0].file,
            "boards/soc/qcom/pineapple.toml"
        );
        let skips: Vec<(&str, &str)> = soc
            .exclude_modules
            .iter()
            .map(|e| (e.module.as_str(), e.origin.layer.as_str()))
            .collect();
        assert_eq!(skips, [("zram", "device")]);
        // Only the vendor directory is planned and built by lunar; the group
        // of the source repository is never fetched.
        let dirs = crate::build::device_group_dirs(Some(&resolved));
        assert_eq!(dirs, ["drivers/wlan"]);
        let calls = std::cell::Cell::new(0);
        let mut prepare = |_: &crate::build::index::VendorIndex,
                           groups: &[ResolvedGroup]|
         -> anyhow::Result<Vec<crate::build::modgroup::GroupJob>> {
            calls.set(calls.get() + 1);
            assert_eq!(groups[0].id, "drivers/wlan");
            Ok(Vec::new())
        };
        let mut only_soc = resolved.clone();
        only_soc
            .module_group_configs
            .retain(|g| g.built_by == module_groups::BuiltBy::Scripts);
        let groups = crate::build::device_groups(Some(&only_soc));
        assert!(groups.is_empty());
        crate::build::vendor_group_jobs(None, &groups, &mut prepare).unwrap();
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn the_old_module_groups_array_is_a_board_error_naming_the_table() {
        let root = board_tree("module-groups-array");
        put(
            &root,
            "boards/device/aurora/device.toml",
            &format!("{AURORA}module_groups = [\"drivers/net/wireless/qcom/wlan\"]\n"),
        );
        let (_, _, board) = load_with_groups(&root);
        assert_eq!(
            board,
            [
                "boards/device/aurora/device.toml: kernel.android14-6.1.module_groups is an array, the old form; write a table keyed by group ID: module_groups = { \"drivers/net/wireless/qcom/wlan\" = {} }"
            ]
        );
    }

    #[test]
    fn module_group_ids_keys_and_values_are_checked() {
        let root = board_tree("module-groups-checked");
        put(
            &root,
            "boards/soc/qcom/pineapple.toml",
            "[kernel.\"android14-6.1\"]\nmodule_groups = { \"groups/v/other\" = {}, \"groups/v/none\" = {}, \"groups/v\" = {}, \"a/../b\" = {}, \"groups/v/soc\" = { config = { SCHED_WALT = \"y\", CONFIG_lower = \"y\", CONFIG_X = \"y\\nCONFIG_Y=y\" } } }\n",
        );
        let (_, problems, board) = load_with_groups(&root);
        assert!(board.is_empty(), "{board:?}");
        let file = "boards/soc/qcom/pineapple.toml";
        let key = "kernel.android14-6.1.module_groups";
        assert_eq!(
            problems,
            [
                format!(
                    "{file}: {key}.\"a/../b\": \"a/../b\" is neither a directory of the vendor repository nor a group of a source repository vendor (groups/<vendor>/<directory>)"
                ),
                format!(
                    "{file}: {key}.\"groups/v\": \"groups/v\" must look like groups/<vendor>/<directory> (letters, digits, '.', '_', '+' and '-' in each part)"
                ),
                format!(
                    "{file}: {key}.\"groups/v/soc\".config.CONFIG_X: the value must not contain a newline or another control character"
                ),
                format!(
                    "{file}: {key}.\"groups/v/soc\".config key \"CONFIG_lower\" must be CONFIG_ followed by upper-case letters, digits and '_'"
                ),
                format!(
                    "{file}: {key}.\"groups/v/soc\".config key \"SCHED_WALT\" must be CONFIG_ followed by upper-case letters, digits and '_'"
                ),
            ]
        );
    }

    #[test]
    fn a_merge_locates_the_groups_of_source_repositories_in_the_lock() {
        let root = board_tree("module-groups-locked");
        put(
            &root,
            "boards/device/aurora/device.toml",
            &format!(
                "{AURORA}module_groups = {{ \"groups/v/wlan\" = {{}}, \"groups/v/other\" = {{}}, \"groups/v/none\" = {{}} }}\n"
            ),
        );
        // Loading checks the IDs only.
        let (mut devices, problems, board) = load_with_groups(&root);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
        let resolve = |devices: &Devices| {
            devices.resolve_for(
                "aurora",
                "android14-6.1",
                None,
                None,
                &no_files,
                &names_as_written,
            )
        };
        let file = "boards/device/aurora/device.toml";
        let key = "kernel.android14-6.1.module_groups";
        let err = resolve(&devices).unwrap_err();
        assert_eq!(
            err.problems,
            [
                format!(
                    "{file}: {key}.\"groups/v/none\": no vendor locked for android14-6.1 has module group groups/v/none; run `lunar vendor lock`"
                ),
                format!(
                    "{file}: {key}.\"groups/v/other\": group groups/v/other of vendor v is locked for android17-6.18, not android14-6.1"
                ),
            ]
        );
        // A group the lock has is built by the builder it records.
        put(
            &root,
            "boards/device/aurora/device.toml",
            &format!("{AURORA}module_groups = {{ \"groups/v/wlan\" = {{}} }}\n"),
        );
        let (mut devices_ok, _, _) = load_with_groups(&root);
        let resolved = resolve(&devices_ok).unwrap();
        let [wlan] = resolved.module_group_configs.as_slice() else {
            panic!("{:?}", resolved.module_group_configs);
        };
        assert_eq!(wlan.built_by, module_groups::BuiltBy::Lunar);
        assert_eq!(wlan.location.path.as_deref(), Some("wlan"));
        assert_eq!(wlan.location.vendor_dir, None);
        // Without a readable lock no group of a source repository is known:
        // resolving fails and says why, loading does not.
        devices_ok.source_groups_unknown = Some("lunar.lock does not exist".to_string());
        let err = resolve(&devices_ok).unwrap_err();
        assert_eq!(
            err.problems,
            [format!(
                "{file}: {key}.\"groups/v/wlan\": module group groups/v/wlan is not known because lunar.lock does not exist; run `lunar vendor lock`"
            )]
        );
        devices.source_groups_unknown = Some("lunar.lock does not exist".to_string());
        let p: Profile = toml::from_str(
            "name = \"p\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\nsource = \"android14-6.1\"\n",
        )
        .unwrap();
        let (mut problems, mut board) = (Vec::new(), Vec::new());
        devices.validate_profile(
            &p,
            &mut Problems::new(&mut problems, "profiles/p.toml"),
            &mut Problems::new(&mut board, "profiles/p.toml"),
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert!(board.is_empty(), "{board:?}");
    }

    #[test]
    fn a_profile_may_not_write_module_groups() {
        let devices = devices(SOC, OEM, DEVICE);
        let p = profile("module_groups = { \"drivers/wlan\" = {} }\n");
        let (mut problems, mut board) = (Vec::new(), Vec::new());
        devices.validate_profile(
            &p,
            &mut Problems::new(&mut problems, "profiles/p.toml"),
            &mut Problems::new(&mut board, "profiles/p.toml"),
        );
        assert_eq!(
            board,
            [
                "profiles/p.toml: module_groups is not written in profiles: the board layers (soc, oem, os, device, stock) select the module groups and their config"
            ]
        );
    }

    #[test]
    fn every_layer_writes_cmdline_and_only_device_and_stock_write_module_load() {
        let root = board_tree("cmdline");
        let kernel = "[kernel.\"android14-6.1\"]\ncmdline = { quiet = true }\n";
        put(&root, "boards/soc/qcom/pineapple.toml", kernel);
        put(
            &root,
            "boards/oem/xiaomi/oem.toml",
            &format!("{kernel}module_load = {{ first = [\"zram\"] }}\n"),
        );
        put(&root, "boards/oem/xiaomi/os/hyperos3.toml", kernel);
        put(
            &root,
            "boards/device/aurora/device.toml",
            &format!(
                "soc = \"qcom/pineapple\"\noem = \"xiaomi\"\n{kernel}status = \"supported\"\nmodule_load = {{ first = [\"zram\"] }}\n"
            ),
        );
        put(
            &root,
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml",
            &format!(
                "os = \"hyperos3\"\n{kernel}module_load = {{ skip = {{ gpu = \"loaded by the vendor\" }} }}\n"
            ),
        );
        let mut problems = Vec::new();
        let mut board = Vec::new();
        load(&root, &mut problems, &mut board);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            board,
            [
                "boards/oem/xiaomi/oem.toml: kernel.android14-6.1.module_load is not allowed in the oem layer (allowed: cmdline, defconfig, exclude, features, module_groups, notes, relations)",
            ]
        );
    }

    #[test]
    fn cmdline_and_module_load_merge_by_key_with_the_later_layer_winning() {
        let soc = SOC.replace(
            "defconfig = { ZETA = \"y\", ALPHA = \"m\" }",
            "defconfig = { ZETA = \"y\", ALPHA = \"m\" }\ncmdline = { quiet = true, loglevel = \"4\" }",
        );
        let device = DEVICE.replace(
            "defconfig = { ZETA = \"n\", BETA = \"1\" }",
            "defconfig = { ZETA = \"n\", BETA = \"1\" }\ncmdline = { loglevel = \"7\", console = \"ttyMSM0 115200\" }\nmodule_load = { first = [\"zram\", \"gpu\"], skip = { cam = \"device reason\" } }",
        );
        let stock = format!(
            "{STOCK}cmdline = {{ quiet = \"1\" }}\nmodule_load = {{ first = [\"gpu\", \"wlan\"], skip = {{ cam = \"stock reason\" }} }}\n"
        );
        let devices = layered(&soc, OEM, OS, &device, &stock);
        let p = profile("cmdline = { loglevel = \"3\" }\n");
        let resolved = devices
            .resolve("d", "android14-6.1", Some(&p), &no_files, &names_as_written)
            .unwrap();
        let args: Vec<(String, Layer, usize)> = resolved
            .layer_cmdline
            .iter()
            .map(|a| (a.render(), a.origin.layer, a.overrides.len()))
            .collect();
        assert_eq!(
            args,
            [
                ("loglevel=3".to_string(), Layer::Profile, 2),
                ("quiet=1".to_string(), Layer::Stock, 1),
                ("console=\"ttyMSM0 115200\"".to_string(), Layer::Device, 0),
            ]
        );
        let first: Vec<(&str, Layer)> = resolved
            .module_load
            .first
            .iter()
            .map(|m| (m.name.as_str(), m.origin.layer))
            .collect();
        assert_eq!(
            first,
            [
                ("zram", Layer::Device),
                ("gpu", Layer::Device),
                ("wlan", Layer::Stock)
            ]
        );
        let skip: Vec<(&str, &str, Layer)> = resolved
            .module_load
            .skip
            .iter()
            .map(|s| (s.module.as_str(), s.reason.as_str(), s.origin.layer))
            .collect();
        assert_eq!(skip, [("cam", "stock reason", Layer::Stock)]);
    }

    #[test]
    fn the_os_and_stock_layers_merge_around_the_device() {
        let os = "[kernel.\"android14-6.1\"]\nfeatures = [\"os/feat\", \"zram/extm\"]\nexclude = [\"fs/demo_stats\"]\ndefconfig = { ALPHA = \"os\", OS_ONLY = \"y\" }\nrelations = { \"os/feat\" = { requires = [\"core/info\"] } }\n";
        let stock = "os = \"os1\"\n[kernel.\"android14-6.1\"]\nfeatures = [\"stock/feat\", \"os/feat\"]\ndefconfig = { ZETA = \"stock\" }\nvendor_slots = { zram = [\"mem_cgroup.android_oem_data1[2]\"] }\n";
        let devices = layered(SOC, OEM, os, DEVICE, stock);
        let p = profile("config = [\"CONFIG_OS_ONLY=n\"]\n");
        let resolved = devices
            .resolve("d", "android14-6.1", Some(&p), &no_files, &names_as_written)
            .unwrap();
        let names: Vec<(&str, Layer)> = resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.origin.layer))
            .collect();
        assert_eq!(
            names,
            [
                ("core/hooks", Layer::Soc),
                ("core/info", Layer::Soc),
                ("os/feat", Layer::Os),
                ("zram/extm", Layer::Os),
                ("stock/feat", Layer::Stock),
            ]
        );
        let excluded: Vec<(&str, Layer, Layer)> = resolved
            .excluded
            .iter()
            .map(|e| (e.name.as_str(), e.from.layer, e.excluded_by.layer))
            .collect();
        assert_eq!(
            excluded,
            [
                ("fs/demo_stats", Layer::Oem, Layer::Os),
                ("mm/compact", Layer::Oem, Layer::Device),
            ]
        );
        let values: Vec<(&str, &str, Layer)> = resolved
            .defconfig
            .iter()
            .map(|v| (v.symbol.as_str(), v.value.as_str(), v.origin.layer))
            .collect();
        assert_eq!(
            values,
            [
                ("ZETA", "stock", Layer::Stock),
                ("ALPHA", "os", Layer::Os),
                ("OS_ONLY", "n", Layer::Profile),
                ("BETA", "1", Layer::Device),
            ]
        );
        let slots: Vec<(&str, &str, Layer)> = resolved
            .vendor_slots
            .iter()
            .map(|s| (s.module.as_str(), s.slots[0].as_str(), s.origin.layer))
            .collect();
        assert_eq!(
            slots,
            [("zram", "mem_cgroup.android_oem_data1[2]", Layer::Stock)]
        );
        assert_eq!(resolved.relations.len(), 1);
        assert_eq!(resolved.relations[0].origin.layer, Layer::Os);
        assert_eq!(
            resolved.relations[0].origin.file,
            "boards/oem/o/os/os1.toml"
        );
        assert_eq!(resolved.module_sets, ["d-1.0"]);
        let origins: Vec<String> = devices
            .layers("d", "android14-6.1", Some(&p))
            .unwrap()
            .iter()
            .map(|l| l.origin.to_string())
            .collect();
        assert_eq!(
            origins,
            [
                "soc (boards/soc/v/s.toml)",
                "oem (boards/oem/o/oem.toml)",
                "os (boards/oem/o/os/os1.toml)",
                "device (boards/device/d/device.toml)",
                "stock (boards/device/d/stock/1.0.toml)",
                "profile (profiles/p.toml)",
            ]
        );

        // Without a profile naming the stock, neither layer takes part and
        // the module sets are those of every stock file.
        let plain = devices
            .resolve("d", "android14-6.1", None, &no_files, &names_as_written)
            .unwrap();
        assert!(
            plain
                .features
                .iter()
                .all(|f| !matches!(f.origin.layer, Layer::Os | Layer::Stock))
        );
        assert_eq!(plain.module_sets, ["d-1.0"]);
    }

    #[test]
    fn a_profile_names_both_device_and_stock_or_neither() {
        let devices = devices(SOC, OEM, DEVICE);
        let check = |text: &str| {
            let p: Profile = toml::from_str(text).unwrap();
            let mut problems = Vec::new();
            let mut board = Vec::new();
            devices.validate_profile(
                &p,
                &mut Problems::new(&mut problems, "profiles/p.toml"),
                &mut Problems::new(&mut board, "profiles/p.toml"),
            );
            (problems, board)
        };
        let head = "name = \"p\"\nsource = \"android14-6.1\"\n";
        assert_eq!(check(head), (vec![], vec![]));
        assert_eq!(
            check(&format!("{head}device = \"d\"\nstock = \"1.0\"\n")),
            (vec![], vec![])
        );
        assert_eq!(
            check(&format!("{head}device = \"d\"\n")).1,
            [
                "profiles/p.toml: device needs stock: name the stock firmware the build is for (a file of boards/device/<device>/stock/)"
            ]
        );
        assert_eq!(
            check(&format!("{head}stock = \"1.0\"\n")).1,
            ["profiles/p.toml: stock needs device: name the device whose stock firmware it is"]
        );
        assert_eq!(
            check(&format!("{head}device = \"d\"\nstock = \"9.9\"\n")).1,
            [
                "profiles/p.toml: stock \"9.9\" does not exist (boards/device/d/stock/9.9.toml is missing)"
            ]
        );
        // A profile cannot name the other layers itself.
        for key in ["soc", "oem", "os"] {
            let text = format!("{head}{key} = \"x\"\n");
            let err = toml::from_str::<Profile>(&text).unwrap_err().to_string();
            assert!(err.contains(&format!("unknown field `{key}`")), "{err}");
        }
    }

    #[test]
    fn the_old_layout_is_an_error_naming_the_new_paths() {
        let root = board_dir("legacy");
        assert!(legacy_layout(&root).is_none());
        put(
            &root,
            "socs/sm8650.toml",
            "id = \"sm8650\"\nvendor = \"qcom\"\ncodename = \"pineapple\"\n",
        );
        put(&root, "socs/other.toml", "id = \"other\"\n");
        put(&root, "oems/xiaomi.toml", "id = \"xiaomi\"\n");
        fs::create_dir_all(root.join("devices")).unwrap();
        let err = legacy_layout(&root).unwrap();
        assert_eq!(
            err.problems,
            [
                "socs/other.toml: a file of the old board layout; move it to boards/soc/<vendor>/<codename>.toml",
                "socs/sm8650.toml: a file of the old board layout; move it to boards/soc/qcom/pineapple.toml",
                "oems/xiaomi.toml: a file of the old board layout; move it to boards/oem/xiaomi/oem.toml",
                "devices/: a directory of the old board layout; remove it (boards/ replaces it)",
            ]
        );
        assert_eq!(err.details.code, Some(E_BOARD));
        let hint = err.details.hint.as_deref().unwrap();
        for path in [
            "boards/soc/<vendor>/<codename>.toml",
            "boards/oem/<id>/oem.toml",
            "boards/device/<id>/device.toml",
        ] {
            assert!(hint.contains(path), "{hint}");
        }
        assert_eq!(err.details.next, ["lunar device list"]);

        // An oems/ directory of feature directories is not the old layout.
        let root = board_dir("legacy-features");
        fs::create_dir_all(root.join("oems/xiaomi/fs")).unwrap();
        assert!(legacy_layout(&root).is_none());
    }
}
