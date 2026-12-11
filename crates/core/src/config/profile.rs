// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::device::Defconfig;
use super::features::{Cmdline, FeatureSet, Lines, validate_cmdline, validate_settings};
use super::{
    Flavor, MAX_FEATURE_ID_DEPTH, Problems, RepoKind, Source, is_feature_id, is_identifier,
};
use crate::infra::error::ConfigError;
use crate::plugin::keys::{CheckedKeys, RawKeys, UNSAFE_TABLE};

/// What [`Profile::checked_keys`] gives for a profile that writes no
/// registered key.
static NO_KEYS: CheckedKeys = CheckedKeys {
    values: Vec::new(),
    unsafe_keys: Vec::new(),
    selects: Vec::new(),
    selections: Vec::new(),
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// The path of the file under `profiles/` without `.toml`, such as
    /// `gki-android16-6.12` or `test/sched-base`.
    pub name: String,
    /// The profile this one starts from (see [`super::extends`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    /// Device whose description (`boards/device/<id>/device.toml` and its
    /// SoC, OEM, OEM OS version and stock layers) supplies features, block
    /// lists and config values for the branch whose source is `source`.
    /// Set together with `stock`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Stock firmware of `device` the build is for
    /// (`boards/device/<device>/stock/<stock>.toml`). Set together with
    /// `device`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock: Option<String>,
    /// Taken from a unique tag match or written in the `extends` chain.
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flavor: Option<Flavor>,
    #[serde(default = "default_tag")]
    pub tag: String,
    #[serde(default)]
    pub uname: UnameMode,
    /// `{name}` of the channel templates for this profile, in place of
    /// `[release] name` of `lunar.toml`; the templates stay in `lunar.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ProfileRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// An array of names (or `{ name, mode }`) in build order, or a table
    /// keyed by feature ID with each feature's `mode`, `config` and `params`.
    #[serde(default)]
    pub features: FeatureSet,
    /// Constraints carried by the device merge, never accepted as profile input.
    #[serde(skip)]
    pub(crate) layer_relations: Vec<super::device::ResolvedRelations>,
    /// Feature IDs (or aliases) removed from the merged list of the device
    /// layers and this profile, or of the profiles this one extends; only
    /// valid with `device` or `extends`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Deprecated: `CONFIG_` lines and fragment files; `[defconfig]`
    /// replaces it.
    #[serde(default)]
    pub config: ProfileConfig,
    #[serde(default)]
    pub patches: Vec<String>,
    /// The `[unsafe]` table as written: keys that plugins register, checked
    /// only against them ([`crate::plugin::keys`]).
    #[serde(default, rename = "unsafe", skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) unsafe_keys: BTreeMap<String, toml::Spanned<toml::Value>>,
    /// The top-level tables lunar does not read itself, as written: tables
    /// that plugins claim, checked only against them.
    #[serde(skip_deserializing, flatten)]
    pub(crate) tables: BTreeMap<String, BTreeMap<String, toml::Spanned<toml::Value>>>,
    /// The byte offset of the name of each table of `tables` in the file,
    /// for the line of a table without entries.
    #[serde(skip)]
    pub(crate) table_offsets: BTreeMap<String, usize>,
    /// The soc and oem files of the profile's device that write registered
    /// keys, in merge order, for [`crate::plugin::keys::check_profile`];
    /// set by [`super::device::effective_profile`], never profile input.
    #[serde(skip)]
    pub(crate) layer_keys: Vec<crate::plugin::keys::LayerKeys>,
    /// The checked values of the keys above, once a build or a check has
    /// read the plugins that register them ([`Profile::checked_keys`]).
    #[serde(skip)]
    pub(crate) checked: Option<CheckedKeys>,
    #[serde(default)]
    pub package: Package,
    /// Kernel symbol (without `CONFIG_`) to value, the text after `=` in a
    /// `.config`, in written order; the symbols no feature sets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defconfig: Defconfig,
    /// Kernel command line parameters the build is for, merged after the
    /// device layers'.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cmdline: Cmdline,
    /// The values of the device layers that the profile does not set, as
    /// `CONFIG_` lines after the profile's own; never profile input.
    #[serde(skip)]
    pub(crate) layer_config: Vec<String>,
    /// The board file (`file:line`) of each `layer_config` symbol
    /// (`CONFIG_X`), for the messages of the build.
    #[serde(skip)]
    pub(crate) layer_config_origins: BTreeMap<String, String>,
    /// The file and line of the first entry of each feature in the device
    /// layers and the profile chain, by feature ID; empty without a device.
    #[serde(skip)]
    pub(crate) layer_feature_origins: BTreeMap<String, (String, Option<usize>)>,
    /// The file and line of the first entry of each feature that the
    /// device layers or the profile chain list and an `exclude` drops, by
    /// feature ID: a declaration the merged features no longer show.
    #[serde(skip)]
    pub(crate) excluded_origins: BTreeMap<String, (String, Option<usize>)>,
    /// The lines of the profile file, for the origin of its values.
    #[serde(skip)]
    pub(crate) lines: Lines,
    /// Read only to report it: the board layers select the module groups,
    /// a profile may not.
    #[serde(default, skip_serializing)]
    pub(crate) module_groups: Option<toml::Value>,
    /// The module groups of the device layers, for the build to add the
    /// features' values to; never profile input.
    #[serde(skip)]
    pub(crate) layer_module_groups: Vec<super::module_groups::ResolvedGroup>,
    /// The files of the `extends` chain as written, the base first and this
    /// profile's own last; each part's `lines` are its file's. Empty for a
    /// profile not read by [`super::Project::load`] (see [`Profile::parts`]).
    #[serde(skip)]
    pub(crate) parts: Vec<Profile>,
    /// The offsets of the dotted keys the file writes. Features and command
    /// line entries carry their own spans.
    #[serde(skip)]
    pub(crate) written: BTreeMap<String, usize>,
}

/// The deprecated `config` array of a profile: `CONFIG_` lines and fragment
/// files, in written order. [`ProfileConfig::written`] tells an empty array
/// from a missing key.
#[derive(Debug, Clone, Default)]
pub struct ProfileConfig {
    entries: Vec<String>,
    written: bool,
}

impl ProfileConfig {
    /// Whether the profile writes the key.
    pub fn written(&self) -> bool {
        self.written
    }
}

impl From<Vec<String>> for ProfileConfig {
    fn from(entries: Vec<String>) -> Self {
        Self {
            entries,
            written: true,
        }
    }
}

impl std::ops::Deref for ProfileConfig {
    type Target = Vec<String>;

    fn deref(&self) -> &Vec<String> {
        &self.entries
    }
}

impl std::ops::DerefMut for ProfileConfig {
    fn deref_mut(&mut self) -> &mut Vec<String> {
        &mut self.entries
    }
}

impl PartialEq for ProfileConfig {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Serialize for ProfileConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProfileConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<String>::deserialize(deserializer).map(ProfileConfig::from)
    }
}

/// The file of profile `name`, relative to the project root.
pub(crate) fn profile_file(name: &str) -> String {
    format!("profiles/{name}.toml")
}

/// Whether `name` is a profile name: identifiers (see [`is_identifier`])
/// joined by `/`, one per directory under `profiles/`.
pub(crate) fn is_profile_name(name: &str) -> bool {
    name.split('/').all(is_identifier)
}

fn default_tag() -> String {
    "latest".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureMode {
    Builtin,
    Module,
}

impl FeatureMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FeatureMode::Builtin => "builtin",
            FeatureMode::Module => "module",
        }
    }
}

impl fmt::Display for FeatureMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRef {
    pub name: String,
    pub mode: FeatureMode,
}

impl Serialize for FeatureRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.mode {
            FeatureMode::Builtin => serializer.serialize_str(&self.name),
            FeatureMode::Module => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("name", &self.name)?;
                map.serialize_entry("mode", &self.mode)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for FeatureRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FeatureVisitor;

        impl<'de> Visitor<'de> for FeatureVisitor {
            type Value = FeatureRef;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a feature name or { name = \"...\", mode = \"builtin\" | \"module\" }")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<FeatureRef, E> {
                Ok(FeatureRef {
                    name: v.to_string(),
                    mode: FeatureMode::Builtin,
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FeatureRef, A::Error> {
                let mut name = None;
                let mut mode = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "name" if name.is_none() => name = Some(map.next_value::<String>()?),
                        "name" => return Err(de::Error::duplicate_field("name")),
                        "mode" if mode.is_none() => mode = Some(map.next_value::<FeatureMode>()?),
                        "mode" => return Err(de::Error::duplicate_field("mode")),
                        other => return Err(de::Error::unknown_field(other, &["name", "mode"])),
                    }
                }
                Ok(FeatureRef {
                    name: name.ok_or_else(|| de::Error::missing_field("name"))?,
                    mode: mode.unwrap_or(FeatureMode::Builtin),
                })
            }
        }

        deserializer.deserialize_any(FeatureVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UnameMode {
    #[default]
    Lunar,
    Stock(String),
}

impl Serialize for UnameMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            UnameMode::Lunar => serializer.serialize_str("lunar"),
            UnameMode::Stock(stock) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("stock", stock)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for UnameMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UnameVisitor;

        impl<'de> Visitor<'de> for UnameVisitor {
            type Value = UnameMode;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"lunar\" or { stock = \"<suffix>\" }")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<UnameMode, E> {
                if v == "lunar" {
                    Ok(UnameMode::Lunar)
                } else {
                    Err(E::custom(format!(
                        "uname must be \"lunar\" or {{ stock = \"...\" }}, found {v:?}"
                    )))
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<UnameMode, A::Error> {
                let mut stock = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "stock" if stock.is_none() => stock = Some(map.next_value::<String>()?),
                        "stock" => return Err(de::Error::duplicate_field("stock")),
                        other => return Err(de::Error::unknown_field(other, &["stock"])),
                    }
                }
                stock
                    .map(UnameMode::Stock)
                    .ok_or_else(|| de::Error::missing_field("stock"))
            }
        }

        deserializer.deserialize_any(UnameVisitor)
    }
}

/// The `[release]` table of a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRelease {
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ak3: Option<Ak3Package>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ak3Package {
    /// The kernel name the AnyKernel3 installer shows. Required: one file of
    /// the `extends` chain writes it (empty while none has).
    #[serde(default)]
    pub kernel_string: String,
    #[serde(default)]
    pub image: Ak3Image,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ak3Image {
    #[default]
    Image,
    #[serde(rename = "Image.gz")]
    ImageGz,
    #[serde(rename = "Image.lz4")]
    ImageLz4,
}

impl Ak3Image {
    pub fn file_name(self) -> &'static str {
        match self {
            Ak3Image::Image => "Image",
            Ak3Image::ImageGz => "Image.gz",
            Ak3Image::ImageLz4 => "Image.lz4",
        }
    }
}

impl Profile {
    /// A profile file as written: the tables of plugins it writes are kept
    /// for [`crate::plugin::keys::check_profile_with`], any other unknown
    /// key is an error.
    pub fn parse(text: &str) -> Result<Profile, toml::de::Error> {
        super::extends::parse(text)
    }

    /// The profile's file, relative to the project root.
    pub fn file(&self) -> String {
        profile_file(&self.name)
    }

    pub(crate) fn written_line(&self, key: &str) -> Option<usize> {
        self.lines.line(self.written.get(key).copied())
    }

    /// The files of the `extends` chain as written, the base first and this
    /// profile's own last; the profile itself when it was not read from
    /// files.
    pub(crate) fn parts(&self) -> &[Profile] {
        if self.parts.is_empty() {
            std::slice::from_ref(self)
        } else {
            &self.parts
        }
    }

    /// The file and line of the first entry for feature `name` in the
    /// device layers and the chain, the entry that gives the feature its
    /// place.
    pub(crate) fn feature_origin(&self, name: &str) -> Option<(String, Option<usize>)> {
        if let Some(origin) = self.layer_feature_origins.get(name) {
            return Some(origin.clone());
        }
        self.parts().iter().find_map(|part| {
            part.features
                .entry(name)
                .map(|entry| (part.file(), part.lines.line(entry.offset)))
        })
    }

    /// The file and line of the `[defconfig]` value of `symbol` (without
    /// `CONFIG_`) that the merged profile has: the last part writing it.
    pub(crate) fn defconfig_origin(&self, symbol: &str) -> Option<(String, Option<usize>)> {
        self.parts().iter().rev().find_map(|part| {
            part.defconfig
                .get(symbol)
                .map(|value| (part.file(), part.lines.line(Some(value.span().start))))
        })
    }

    /// The file of the first part that lists `entry` in its deprecated
    /// `config` array; this profile's file when none does.
    pub(crate) fn config_entry_file(&self, entry: &str) -> String {
        self.parts()
            .iter()
            .find(|part| part.config.iter().any(|e| e == entry))
            .map_or_else(|| self.file(), Profile::file)
    }

    /// The values of registered keys that this file writes (its own, not
    /// the chain's), by `<table>.<key>`: the `[unsafe]` table and the
    /// claimed tables.
    pub(crate) fn raw_keys(&self) -> RawKeys {
        let mut keys = RawKeys::new();
        for (key, value) in &self.unsafe_keys {
            keys.insert(format!("{UNSAFE_TABLE}.{key}"), value.clone());
        }
        for (table, entries) in &self.tables {
            for (key, value) in entries {
                keys.insert(format!("{table}.{key}"), value.clone());
            }
        }
        keys
    }

    /// Whether a file of the chain, or a board file of the device, writes
    /// a key that only a plugin can register.
    pub fn writes_plugin_keys(&self) -> bool {
        !self.layer_keys.is_empty()
            || self
                .parts()
                .iter()
                .any(|part| !part.unsafe_keys.is_empty() || !part.tables.is_empty())
    }

    /// Whether a file of the profile writes an `[unsafe]` key; only the
    /// profile's own files can.
    pub fn writes_unsafe_keys(&self) -> bool {
        self.parts().iter().any(|part| !part.unsafe_keys.is_empty())
    }

    /// [`Profile::checked_keys`] for what reads only the unsafe keys (the
    /// kernel release): a profile that writes none has none, checked or
    /// not.
    pub fn checked_unsafe_keys(&self) -> Result<&CheckedKeys, ConfigError> {
        match &self.checked {
            None if !self.writes_unsafe_keys() => Ok(&NO_KEYS),
            _ => self.checked_keys(),
        }
    }

    /// The registered keys of the profile as the plugins that register
    /// them read: the unsafe keys that are on and the features the keys
    /// select. A profile whose files write such keys has them only after
    /// [`crate::plugin::keys::check_profile`]; before, this is an error, so
    /// that no build can lose an unsafe key's suffix and warning by
    /// skipping the check.
    pub fn checked_keys(&self) -> Result<&CheckedKeys, ConfigError> {
        match &self.checked {
            Some(checked) => Ok(checked),
            None if !self.writes_plugin_keys() => Ok(&NO_KEYS),
            None => Err(ConfigError::new(format!(
                "profile {}: its plugin keys ({}) were not checked against the plugins that register them",
                self.name,
                self.layer_keys
                    .iter()
                    .flat_map(|layer| layer.written.raw_keys().into_keys())
                    .chain(self.parts().iter().flat_map(|part| part.raw_keys().into_keys()))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .with_code("config.invalid")
            .with_hint("run the command that builds or plans the profile, which reads the vendor's plugins")
            .with_next(format!("lunar build {} --plan", self.name))),
        }
    }

    pub fn ak3(&self) -> Option<&Ak3Package> {
        self.package.ak3.as_ref()
    }

    /// The `{name}` of the profile: its own `[release] name`, otherwise
    /// `project`'s (`[release] name` of `lunar.toml`).
    pub fn release_name<'a>(&'a self, project: &'a crate::config::Release) -> &'a str {
        self.release
            .as_ref()
            .map_or(project.name.as_str(), |release| release.name.as_str())
    }

    pub fn effective_flavor(&self, source: &Source) -> Flavor {
        self.flavor.unwrap_or(source.flavor)
    }

    pub(crate) fn validate(
        &self,
        stem: &str,
        sources: &BTreeMap<String, Source>,
        p: &mut Problems,
    ) {
        if self.name != stem {
            p.push(format!(
                "name {:?} must equal the file name stem {stem:?}",
                self.name
            ));
        }
        if !is_profile_name(&self.name) {
            p.push(format!("name {:?} contains invalid characters", self.name));
        }
        match sources.get(&self.source) {
            None if self.source.is_empty() => {
                p.push("source is missing: write it here or in a profile of the extends chain")
            }
            None => p.push(format!(
                "source {:?} does not exist in sources/",
                self.source
            )),
            Some(source) => {
                if let Some(flavor) = self.flavor
                    && flavor != source.flavor
                {
                    p.push(format!(
                            "flavor {flavor} differs from source {:?} flavor {}; gki and ogki cannot be mixed",
                            source.id, source.flavor
                        ));
                }
                if self.tag != "latest" && source.repo.kind() != RepoKind::Git {
                    p.push(format!(
                        "tag {:?} is only supported for kind = \"git\" sources",
                        self.tag
                    ));
                }
            }
        }
        if self.tag.trim().is_empty() {
            p.push("tag must not be empty (use \"latest\")");
        }
        if let UnameMode::Stock(stock) = &self.uname {
            if stock.is_empty() {
                p.push("uname.stock must not be empty");
            } else if stock.starts_with('-') {
                p.push("uname.stock must not start with '-' (it is added automatically)");
            } else if stock.chars().any(|c| c.is_whitespace() || c.is_control()) {
                p.push("uname.stock must not contain whitespace");
            }
        }
        if let Some(release) = &self.release {
            if let Some(problem) = crate::build::release::name_problem(&release.name) {
                p.push(problem);
            }
            if matches!(self.uname, UnameMode::Stock(_)) {
                p.push("[release] cannot be written with uname = { stock = ... }: a stock uname has no {name}");
            }
        }
        if self.targets.as_ref().is_some_and(Vec::is_empty) {
            p.push("targets must not be empty when set");
        }
        let mut seen = Vec::new();
        for feature in &self.features {
            if !is_feature_id(&feature.name) {
                p.push(format!(
                    "feature name {:?} is not a feature ID or alias (lower-case letters, digits and '_', up to {MAX_FEATURE_ID_DEPTH} segments joined by '/')",
                    feature.name
                ));
            }
            if seen.contains(&&feature.name) {
                p.push(format!(
                    "feature {:?} is listed more than once",
                    feature.name
                ));
            }
            seen.push(&feature.name);
        }
        validate_settings("features", &self.features, p);
        if self.config.written() && !self.defconfig.is_empty() {
            p.push("config and [defconfig] cannot both be written: move the config lines into [defconfig]");
        }
        let plain: BTreeMap<String, String> = self
            .defconfig
            .iter()
            .map(|(key, value)| (key.clone(), value.get_ref().clone()))
            .collect();
        let mut sub = Vec::new();
        crate::build::feature::validate_config(&plain, &mut Problems::new(&mut sub, ""));
        for problem in sub {
            let problem = problem.trim_start_matches(": ").replacen("config ", "", 1);
            p.push(format!("defconfig: {problem}"));
        }
        validate_cmdline("cmdline", &self.cmdline, p);
        if !self.exclude.is_empty() && self.device.is_none() && self.extends.is_none() {
            p.push(
                "exclude needs device or extends (it removes features of the device layers or of the profiles this one extends)",
            );
        }
        for (index, name) in self.exclude.iter().enumerate() {
            if !is_feature_id(name) {
                p.push(format!(
                    "exclude entry {name:?} is not a feature ID or alias (lower-case letters, digits and '_', up to {MAX_FEATURE_ID_DEPTH} segments joined by '/')"
                ));
            }
            if self.exclude[..index].contains(name) {
                p.push(format!("exclude lists {name:?} more than once"));
            }
        }
        if let Some(ak3) = &self.package.ak3 {
            if ak3.kernel_string.trim().is_empty() {
                p.push("package.ak3.kernel_string is required with [package.ak3]: the kernel name the AnyKernel3 installer shows");
            } else if !ak3
                .kernel_string
                .chars()
                .all(|c| c.is_ascii_graphic() || c == ' ')
            {
                p.push("package.ak3.kernel_string must be printable ASCII");
            }
        }
    }
}
