// SPDX-License-Identifier: Apache-2.0
//! The `features` key of a board layer and of a profile: an array of names
//! (the old form, still read) or a table keyed by feature ID whose values
//! hold the feature's settings in that layer, `"<ID>" = { mode?, config?,
//! params? }`. `config` sets options of the feature's `config.toml` (the
//! shape of its `[preset]`), `params` its runtime parameters (`[params]` of
//! its manifest).

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;

use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};
use toml::{Spanned, Value};

use super::{FeatureMode, FeatureRef, Problems};
use crate::build::manifest::options::is_key;

/// The byte offsets at which the lines of a file start, to turn the spans
/// of its values into 1-based line numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lines(Vec<usize>);

impl Lines {
    pub fn new(text: &str) -> Self {
        Self(
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(index, _)| index + 1))
                .collect(),
        )
    }

    /// The 1-based line of byte offset `offset`; `None` for a file whose
    /// text was not kept.
    pub fn line(&self, offset: Option<usize>) -> Option<usize> {
        let offset = offset?;
        (!self.0.is_empty()).then(|| self.0.partition_point(|&start| start <= offset))
    }
}

/// One value of a feature's `config` or `params` in one layer.
#[derive(Debug, Clone)]
pub struct Setting {
    pub key: String,
    pub value: Value,
    /// The byte offset of the value in its file; `None` for a value that
    /// was not read from a file.
    pub offset: Option<usize>,
}

impl PartialEq for Setting {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.value == other.value
    }
}

/// A list of settings serialized as a table in written order.
struct SettingsTable<'a>(&'a [Setting]);

impl Serialize for SettingsTable<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for setting in self.0 {
            map.serialize_entry(&setting.key, &setting.value)?;
        }
        map.end()
    }
}

/// One entry of a `features` key, as written.
#[derive(Debug, Clone)]
pub struct FeatureEntry {
    /// The feature ID or alias.
    pub name: String,
    /// The mode the entry writes; `None` when it writes none.
    pub mode: Option<FeatureMode>,
    /// In written order.
    pub config: Vec<Setting>,
    /// In written order.
    pub params: Vec<Setting>,
    /// The byte offset of the entry (of its value, for a table entry).
    pub offset: Option<usize>,
    /// The byte offset of its `mode` value.
    pub mode_offset: Option<usize>,
}

impl FeatureEntry {
    /// An entry with a mode and nothing else, not read from a file.
    pub fn new(name: impl Into<String>, mode: Option<FeatureMode>) -> Self {
        Self {
            name: name.into(),
            mode,
            config: Vec::new(),
            params: Vec::new(),
            offset: None,
            mode_offset: None,
        }
    }

    fn to_ref(&self) -> FeatureRef {
        FeatureRef {
            name: self.name.clone(),
            mode: self.mode.unwrap_or(FeatureMode::Builtin),
        }
    }
}

impl PartialEq for FeatureEntry {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.mode == other.mode
            && self.config == other.config
            && self.params == other.params
    }
}

/// The body of a table entry: `{ mode?, config?, params? }`.
struct EntryBody<'a>(&'a FeatureEntry);

impl Serialize for EntryBody<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let entry = self.0;
        let mut map = serializer.serialize_map(None)?;
        if let Some(mode) = entry.mode {
            map.serialize_entry("mode", &mode)?;
        }
        if !entry.config.is_empty() {
            map.serialize_entry("config", &SettingsTable(&entry.config))?;
        }
        if !entry.params.is_empty() {
            map.serialize_entry("params", &SettingsTable(&entry.params))?;
        }
        map.end()
    }
}

/// A `features` key: an array of names (or `{ name, mode }` in a profile)
/// in written order, or a table in ID order. It reads as the list of
/// [`FeatureRef`]s it selects.
#[derive(Debug, Clone, Default)]
pub struct FeatureSet {
    table: bool,
    entries: Vec<FeatureEntry>,
    refs: Vec<FeatureRef>,
}

impl FeatureSet {
    /// A set of `entries`, written as a table (`table`) or an array.
    pub fn new(table: bool, mut entries: Vec<FeatureEntry>) -> Self {
        if table {
            entries.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let refs = entries.iter().map(FeatureEntry::to_ref).collect();
        Self {
            table,
            entries,
            refs,
        }
    }

    /// An array of `refs`, each with the mode it has.
    pub fn from_refs(refs: Vec<FeatureRef>) -> Self {
        Self::new(
            false,
            refs.into_iter()
                .map(|r| FeatureEntry::new(r.name, Some(r.mode)))
                .collect(),
        )
    }

    /// Whether the key is a table (keyed by feature ID) rather than an array.
    pub fn is_table(&self) -> bool {
        self.table
    }

    pub fn entries(&self) -> &[FeatureEntry] {
        &self.entries
    }

    /// The entry named `name`.
    pub fn entry(&self, name: &str) -> Option<&FeatureEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

impl Deref for FeatureSet {
    type Target = [FeatureRef];

    fn deref(&self) -> &[FeatureRef] {
        &self.refs
    }
}

impl<'a> IntoIterator for &'a FeatureSet {
    type Item = &'a FeatureRef;
    type IntoIter = std::slice::Iter<'a, FeatureRef>;

    fn into_iter(self) -> Self::IntoIter {
        self.refs.iter()
    }
}

/// Two sets are equal when they select the same features in the same order
/// with the same modes and values, however they are written.
impl PartialEq for FeatureSet {
    fn eq(&self, other: &Self) -> bool {
        self.refs == other.refs
            && self
                .entries
                .iter()
                .zip(&other.entries)
                .all(|(a, b)| a.config == b.config && a.params == b.params)
    }
}

impl Serialize for FeatureSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.table {
            let mut map = serializer.serialize_map(Some(self.entries.len()))?;
            for entry in &self.entries {
                map.serialize_entry(&entry.name, &EntryBody(entry))?;
            }
            map.end()
        } else {
            let mut seq = serializer.serialize_seq(Some(self.refs.len()))?;
            for feature in &self.refs {
                seq.serialize_element(feature)?;
            }
            seq.end()
        }
    }
}

/// An array item: a name, or `{ name, mode }`.
struct RawItem {
    name: String,
    mode: Option<Spanned<FeatureMode>>,
}

impl<'de> Deserialize<'de> for RawItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ItemVisitor;

        impl<'de> Visitor<'de> for ItemVisitor {
            type Value = RawItem;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a feature name or { name = \"...\", mode = \"builtin\" | \"module\" }")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<RawItem, E> {
                Ok(RawItem {
                    name: v.to_string(),
                    mode: None,
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawItem, A::Error> {
                let mut name = None;
                let mut mode = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "name" if name.is_none() => name = Some(map.next_value::<String>()?),
                        "name" => return Err(de::Error::duplicate_field("name")),
                        "mode" if mode.is_none() => mode = Some(map.next_value()?),
                        "mode" => return Err(de::Error::duplicate_field("mode")),
                        other => return Err(de::Error::unknown_field(other, &["name", "mode"])),
                    }
                }
                Ok(RawItem {
                    name: name.ok_or_else(|| de::Error::missing_field("name"))?,
                    mode,
                })
            }
        }

        deserializer.deserialize_any(ItemVisitor)
    }
}

/// The value of a table entry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    mode: Option<Spanned<FeatureMode>>,
    #[serde(default)]
    config: BTreeMap<String, Spanned<Value>>,
    #[serde(default)]
    params: BTreeMap<String, Spanned<Value>>,
}

fn settings(map: BTreeMap<String, Spanned<Value>>) -> Vec<Setting> {
    let mut settings: Vec<Setting> = map
        .into_iter()
        .map(|(key, value)| Setting {
            key,
            offset: Some(value.span().start),
            value: value.into_inner(),
        })
        .collect();
    settings.sort_by_key(|s| s.offset);
    settings
}

impl<'de> Deserialize<'de> for FeatureSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SetVisitor;

        impl<'de> Visitor<'de> for SetVisitor {
            type Value = FeatureSet;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "an array of feature names or a table { \"<ID>\" = { mode, config, params } }",
                )
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<FeatureSet, A::Error> {
                let mut entries = Vec::new();
                while let Some(item) = seq.next_element::<Spanned<RawItem>>()? {
                    let offset = item.span().start;
                    let item = item.into_inner();
                    entries.push(FeatureEntry {
                        name: item.name,
                        mode: item.mode.as_ref().map(|m| *m.get_ref()),
                        config: Vec::new(),
                        params: Vec::new(),
                        offset: Some(offset),
                        mode_offset: item.mode.map(|m| m.span().start),
                    });
                }
                Ok(FeatureSet::new(false, entries))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FeatureSet, A::Error> {
                let mut entries = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    let value = map.next_value::<Spanned<RawEntry>>()?;
                    let offset = value.span().start;
                    let raw = value.into_inner();
                    entries.push(FeatureEntry {
                        name,
                        mode: raw.mode.as_ref().map(|m| *m.get_ref()),
                        mode_offset: raw.mode.map(|m| m.span().start),
                        config: settings(raw.config),
                        params: settings(raw.params),
                        offset: Some(offset),
                    });
                }
                Ok(FeatureSet::new(true, entries))
            }
        }

        deserializer.deserialize_any(SetVisitor)
    }
}

/// Whether `name` is a parameter name: a C identifier.
pub fn is_param_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Checks the shape of the settings of a features table: option names and
/// values of the `[preset]` kinds in `config`, parameter names and scalar
/// (or array of scalar) values in `params`. Whether the names exist is
/// checked against the feature once it is resolved.
pub(crate) fn validate_settings(key: &str, set: &FeatureSet, p: &mut Problems) {
    let scalar = |value: &Value| {
        matches!(
            value,
            Value::Boolean(_) | Value::Integer(_) | Value::String(_)
        )
    };
    for entry in set.entries() {
        for setting in &entry.config {
            if !is_key(&setting.key) {
                p.push(format!(
                    "{key}.{}.config: {:?} is not an option name of config.toml (lower-case letters, digits and '_')",
                    entry.name, setting.key
                ));
            }
            if !scalar(&setting.value) {
                p.push(format!(
                    "{key}.{}.config.{}: {} is not a config value (a boolean, an integer or a string)",
                    entry.name, setting.key, setting.value
                ));
            }
        }
        for setting in &entry.params {
            if !is_param_name(&setting.key) {
                p.push(format!(
                    "{key}.{}.params: {:?} is not a parameter name",
                    entry.name, setting.key
                ));
            }
            let fits = match &setting.value {
                Value::Array(items) => !items.is_empty() && items.iter().all(scalar),
                value => scalar(value),
            };
            if !fits {
                p.push(format!(
                    "{key}.{}.params.{}: {} is not a parameter value (a boolean, an integer, a string or an array of them)",
                    entry.name, setting.key, setting.value
                ));
            }
        }
    }
}

/// A value of a `cmdline` table: the text after `=`, or `true` for a
/// parameter written without a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmdlineValue {
    Flag,
    Text(String),
}

impl CmdlineValue {
    /// The parameter as the kernel command line writes it: `key`, `key=value`,
    /// or `key="value"` for a value with whitespace.
    pub fn render(&self, key: &str) -> String {
        match self {
            CmdlineValue::Flag => key.to_string(),
            CmdlineValue::Text(text) if text.chars().any(char::is_whitespace) => {
                format!("{key}=\"{text}\"")
            }
            CmdlineValue::Text(text) => format!("{key}={text}"),
        }
    }
}

impl Serialize for CmdlineValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            CmdlineValue::Flag => serializer.serialize_bool(true),
            CmdlineValue::Text(text) => serializer.serialize_str(text),
        }
    }
}

impl<'de> Deserialize<'de> for CmdlineValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;

        impl Visitor<'_> for ValueVisitor {
            type Value = CmdlineValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string, or true for a parameter without a value")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<CmdlineValue, E> {
                Ok(CmdlineValue::Text(v.to_string()))
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<CmdlineValue, E> {
                if v {
                    Ok(CmdlineValue::Flag)
                } else {
                    Err(E::custom(
                        "false is not a command line value: leave the parameter out",
                    ))
                }
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

/// A `cmdline` table: kernel command line parameter to value. The keys are
/// emitted in alphabetical order, the order lunar-style keeps them in.
pub type Cmdline = BTreeMap<String, Spanned<CmdlineValue>>;

/// Whether `key` is a command line parameter name: letters, digits, `_`,
/// `-` and `.` (a module parameter is `<module>.<param>`).
pub fn is_cmdline_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with(['-', '.'])
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Checks the keys and values of a `cmdline` table.
pub(crate) fn validate_cmdline(key: &str, cmdline: &Cmdline, p: &mut Problems) {
    for (name, value) in cmdline {
        if !is_cmdline_key(name) {
            p.push(format!(
                "{key}: {name:?} is not a command line parameter name (letters, digits, '_', '-' and '.')"
            ));
        }
        if let CmdlineValue::Text(text) = value.get_ref()
            && (text.contains('"') || text.contains(['\n', '\r']))
        {
            p.push(format!(
                "{key}.{name}: a command line value cannot contain '\"' or a line break"
            ));
        }
    }
}

/// `module_load` of a device or stock layer: modules loaded before the
/// others, and modules not loaded with the reason. Parsed, checked and shown
/// only; the load tables do not use it yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleLoad {
    #[serde(default)]
    pub first: Vec<String>,
    #[serde(default)]
    pub skip: BTreeMap<String, String>,
}

impl ModuleLoad {
    pub fn is_empty(&self) -> bool {
        self.first.is_empty() && self.skip.is_empty()
    }

    pub(crate) fn validate(&self, key: &str, p: &mut Problems) {
        for (index, module) in self.first.iter().enumerate() {
            if !crate::build::not_loaded::valid_name(module) {
                p.push(format!(
                    "{key}.first entry {module:?} must be a module name (letters, digits, '_' and '-')"
                ));
            }
            if self.first[..index].contains(module) {
                p.push(format!("{key}.first lists {module:?} more than once"));
            }
            if self.skip.contains_key(module) {
                p.push(format!("{key}: {module:?} is both in first and in skip"));
            }
        }
        for (module, reason) in &self.skip {
            if !crate::build::not_loaded::valid_name(module) {
                p.push(format!(
                    "{key}.skip key {module:?} must be a module name (letters, digits, '_' and '-')"
                ));
            }
            if reason.trim().is_empty() {
                p.push(format!(
                    "{key}.skip.{module}: give the reason it is not loaded"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Holder {
        features: FeatureSet,
    }

    fn parse(text: &str) -> FeatureSet {
        toml::from_str::<Holder>(text).unwrap().features
    }

    #[test]
    fn arrays_keep_their_order_and_tables_sort_by_id() {
        let array = parse("features = [\"b/x\", { name = \"a/y\", mode = \"module\" }]\n");
        assert!(!array.is_table());
        let names: Vec<(&str, FeatureMode)> =
            array.iter().map(|f| (f.name.as_str(), f.mode)).collect();
        assert_eq!(
            names,
            [("b/x", FeatureMode::Builtin), ("a/y", FeatureMode::Module)]
        );
        assert_eq!(array.entries()[0].mode, None);
        assert_eq!(array.entries()[1].mode, Some(FeatureMode::Module));

        let text = "features = {\n  \"b/x\" = {},\n  \"a/y\" = {\n    mode = \"module\",\n    config = {\n      zeta = true,\n      alpha = \"m\",\n    },\n    params = {\n      depth = 3,\n    },\n  },\n}\n";
        let table = parse(text);
        assert!(table.is_table());
        let names: Vec<&str> = table.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a/y", "b/x"]);
        let entry = table.entry("a/y").unwrap();
        let keys: Vec<&str> = entry.config.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, ["zeta", "alpha"]);
        let lines = Lines::new(text);
        assert_eq!(lines.line(entry.offset), Some(3));
        assert_eq!(lines.line(entry.mode_offset), Some(4));
        assert_eq!(lines.line(entry.config[1].offset), Some(7));
        assert_eq!(lines.line(entry.params[0].offset), Some(10));
        assert_eq!(table.entry("b/x").unwrap().mode, None);
        assert_eq!(Lines::default().line(Some(0)), None);

        // Both forms serialize as they were written.
        assert_eq!(
            serde_json::to_string(&table).unwrap(),
            r#"{"a/y":{"mode":"module","config":{"zeta":true,"alpha":"m"},"params":{"depth":3}},"b/x":{}}"#
        );
        assert_eq!(
            serde_json::to_string(&array).unwrap(),
            r#"["b/x",{"name":"a/y","mode":"module"}]"#
        );
    }

    #[test]
    fn table_entries_take_only_mode_config_and_params() {
        let err = toml::from_str::<Holder>("features = { \"a/b\" = { name = \"a/b\" } }\n")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("unknown field `name`"), "{err}");
        let err = toml::from_str::<Holder>("features = { \"a/b\" = { mode = \"loadable\" } }\n")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("loadable"), "{err}");
    }

    #[test]
    fn settings_are_checked_for_their_shape() {
        let set = parse(
            "features = { \"a/b\" = { config = { Bad = 1, list = [1] }, params = { \"9x\" = true, ok = [], fine = [1, 2] } } }\n",
        );
        let mut problems = Vec::new();
        validate_settings(
            "features",
            &set,
            &mut Problems::new(&mut problems, "f.toml"),
        );
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].contains("\"Bad\" is not an option name"));
        assert!(problems[1].contains("config.list: [1] is not a config value"));
        assert!(problems[2].contains("\"9x\" is not a parameter name"));
        assert!(problems[3].contains("params.ok: [] is not a parameter value"));
    }
}
