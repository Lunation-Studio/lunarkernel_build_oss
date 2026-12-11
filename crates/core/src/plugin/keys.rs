// SPDX-License-Identifier: Apache-2.0
//! Profile keys that plugins register: `[keys]` and `table` of plugin.toml,
//! the registry of one build, the check of a profile's values against it,
//! and the `[unsafe]` contract.
//!
//! A plugin registers single keys of the `[unsafe]` table and the keys of
//! one top-level table it claims (`table`). lunar reads a profile's
//! `[unsafe]` table and every top-level table it does not read itself as
//! written ([`RawKeys`]) and checks them only against a registry: a key
//! that no usable plugin registers is an error, never ignored.
//!
//! Every key registered under `unsafe` follows rules lunar fixes and a
//! plugin cannot change: a bool that defaults to false, written only in a
//! profile; a suffix that the kernel release and the package name carry; a
//! warning in build.json and in the AnyKernel3 installer; no module swap
//! while it is on; and effects from a fixed list that verify and the
//! checks read instead of the key's name. The features it selects carry
//! `[unsafe] key = "<key>"` in their manifest and nothing else selects
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{Manifest, Origin, Plugin};
use crate::build::index::VendorIndex;
use crate::build::manifest::manifest::UnsafeMarker;
use crate::config::Project;
use crate::config::lock::LOCK_FILE;
use crate::infra::error::{ConfigError, location};

/// The table whose keys follow the unsafe contract.
pub const UNSAFE_TABLE: &str = "unsafe";

/// The top-level keys of a profile that lunar reads itself: no plugin may
/// claim one as its `table`.
pub const RESERVED_TABLES: &[&str] = &[
    "cmdline",
    "config",
    "defconfig",
    "device",
    "exclude",
    "extends",
    "features",
    "flavor",
    "module_groups",
    "name",
    "package",
    "patches",
    "plugins",
    "release",
    "source",
    "stock",
    "tag",
    "targets",
    "uname",
    UNSAFE_TABLE,
];

/// The longest a key's or table's name may be.
const MAX_NAME: usize = 64;
/// The most lines an unsafe key's installer banner may have.
pub const MAX_BANNER_LINES: usize = 3;
/// The longest line of an unsafe key's installer banner.
pub const MAX_BANNER_LINE: usize = 60;
/// The longest suffix of an unsafe key.
pub const MAX_SUFFIX: usize = 16;

/// What a key holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyType {
    Bool,
    Int,
    Uint,
    String,
    Enum,
    List,
}

impl KeyType {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyType::Bool => "bool",
            KeyType::Int => "int",
            KeyType::Uint => "uint",
            KeyType::String => "string",
            KeyType::Enum => "enum",
            KeyType::List => "list",
        }
    }
}

/// What the entries of a `list` key are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    /// Any one-line text.
    #[default]
    String,
    /// Letters, digits, `_` and `-`, not starting with `-`.
    Name,
    /// A module name: letters, digits, `_` and `-`; `-` and `_` compare
    /// equal.
    Module,
    /// A feature ID.
    Feature,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::String => "string",
            ItemKind::Name => "name",
            ItemKind::Module => "module",
            ItemKind::Feature => "feature",
        }
    }

    /// The problem of `item` as an entry of this kind; `None` when it is
    /// one.
    pub(crate) fn problem(self, item: &str) -> Option<String> {
        let ok = match self {
            ItemKind::String => !item.chars().any(char::is_control),
            ItemKind::Name => {
                !item.is_empty()
                    && !item.starts_with('-')
                    && item
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            }
            ItemKind::Module => {
                !item.is_empty()
                    && item
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            }
            ItemKind::Feature => crate::config::is_feature_id(item),
        };
        (!ok).then(|| match self {
            ItemKind::String => format!("entry {item:?} must not contain control characters"),
            ItemKind::Name => format!(
                "entry {item:?} must consist of letters, digits, '_' and '-' and not start with '-'"
            ),
            ItemKind::Module => {
                format!("entry {item:?} must be a module name (letters, digits, '_' and '-')")
            }
            ItemKind::Feature => format!("entry {item:?} is not a feature ID"),
        })
    }

    /// `item` in the form two entries compare in.
    fn normalized(self, item: &str) -> String {
        match self {
            ItemKind::Module => item.replace('-', "_"),
            _ => item.to_string(),
        }
    }
}

/// How the files of an `extends` chain combine a key's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Merge {
    /// The last file that writes the key wins.
    Replace,
    /// The entries of every file in chain order, each once (lists only).
    Append,
}

impl Merge {
    pub fn as_str(self) -> &'static str {
        match self {
            Merge::Replace => "replace",
            Merge::Append => "append",
        }
    }
}

/// The files that may write a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyLayer {
    Profile,
    Soc,
    Oem,
    Device,
    Stock,
}

impl KeyLayer {
    /// The layers whose files lunar reads registered keys from.
    pub const WRITABLE: [KeyLayer; 3] = [KeyLayer::Profile, KeyLayer::Soc, KeyLayer::Oem];

    pub fn as_str(self) -> &'static str {
        match self {
            KeyLayer::Profile => "profile",
            KeyLayer::Soc => "soc",
            KeyLayer::Oem => "oem",
            KeyLayer::Device => "device",
            KeyLayer::Stock => "stock",
        }
    }
}

impl fmt::Display for KeyLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What an unsafe key does to the kernel, from the list lunar knows: the
/// checks of lunar read the effects, never the key's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Module loads skip the CRC and vermagic checks: verify reports such
    /// mismatches as forced passes, and the kernel config must have
    /// `CONFIG_MODULE_FORCE_LOAD=y`.
    ModuleVersionsIgnored,
    /// Every module counts as unsigned.
    ModuleSignaturesInvalid,
}

impl Effect {
    pub const ALL: [Effect; 2] = [
        Effect::ModuleVersionsIgnored,
        Effect::ModuleSignaturesInvalid,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effect::ModuleVersionsIgnored => "module_versions_ignored",
            Effect::ModuleSignaturesInvalid => "module_signatures_invalid",
        }
    }

    pub fn parse(text: &str) -> Option<Effect> {
        Effect::ALL.into_iter().find(|e| e.as_str() == text)
    }
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The kernel config line that [`Effect::ModuleVersionsIgnored`] goes with.
pub const FORCE_LOAD_SYMBOL: &str = "CONFIG_MODULE_FORCE_LOAD";

/// A value of a registered key: a bool, a number, a text (also an enum
/// value) or a list of texts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyValue {
    Bool(bool),
    Int(i64),
    Text(String),
    List(Vec<String>),
}

impl KeyValue {
    /// `value` as a key value, or what it is when it is none.
    pub fn from_toml(value: &toml::Value) -> Result<KeyValue, String> {
        match value {
            toml::Value::Boolean(b) => Ok(KeyValue::Bool(*b)),
            toml::Value::Integer(i) => Ok(KeyValue::Int(*i)),
            toml::Value::String(s) => Ok(KeyValue::Text(s.clone())),
            toml::Value::Array(items) => items
                .iter()
                .map(|item| match item {
                    toml::Value::String(s) => Ok(s.clone()),
                    other => Err(format!(
                        "a list of strings, not one with {}",
                        other.type_str()
                    )),
                })
                .collect::<Result<_, _>>()
                .map(KeyValue::List),
            other => Err(format!("a {}", other.type_str())),
        }
    }

    pub fn to_toml(&self) -> toml::Value {
        match self {
            KeyValue::Bool(b) => toml::Value::Boolean(*b),
            KeyValue::Int(i) => toml::Value::Integer(*i),
            KeyValue::Text(s) => toml::Value::String(s.clone()),
            KeyValue::List(items) => {
                toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
            }
        }
    }
}

impl fmt::Display for KeyValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_toml())
    }
}

impl Serialize for KeyValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_toml().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for KeyValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = toml::Value::deserialize(deserializer)?;
        KeyValue::from_toml(&value).map_err(|what| {
            serde::de::Error::custom(format!(
                "expected a bool, an integer, a string or a list of strings, found {what}"
            ))
        })
    }
}

/// One entry of `[keys]` in plugin.toml.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySpec {
    #[serde(rename = "type")]
    pub kind: KeyType,
    /// The entries of a `list`; `string` when it does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<ItemKind>,
    /// The values of an `enum`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// The value when no file writes the key; false, 0, "" or [] when the
    /// plugin does not say (an `enum` must).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<KeyValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<Merge>,
    /// The files that may write it: `profile` (the default), and the
    /// board layers `soc` and `oem`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<Vec<KeyLayer>>,
    pub description: String,
    /// Features the build selects while the value differs from the
    /// default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selects: Vec<String>,
    /// An unsafe key's suffix of the kernel release and the package name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    /// What an unsafe key does to the kernel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<Effect>,
    /// The lines the AnyKernel3 installer prints under lunar's warning for
    /// an unsafe key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub banner: Vec<String>,
    /// A file of the plugin directory that explains the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// The plugin version that added the key: a registered key is an
    /// interface, renamed or retyped only with a new major version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

impl KeySpec {
    /// The files that may write the key.
    pub fn layers(&self) -> &[KeyLayer] {
        self.layers.as_deref().unwrap_or(&[KeyLayer::Profile])
    }

    pub fn merge(&self) -> Merge {
        self.merge.unwrap_or(match self.kind {
            KeyType::List => Merge::Append,
            _ => Merge::Replace,
        })
    }

    pub fn items(&self) -> ItemKind {
        self.items.unwrap_or_default()
    }

    /// The value when no file writes the key.
    pub fn default_value(&self) -> KeyValue {
        if let Some(value) = &self.default {
            return value.clone();
        }
        match self.kind {
            KeyType::Bool => KeyValue::Bool(false),
            KeyType::Int | KeyType::Uint => KeyValue::Int(0),
            KeyType::String => KeyValue::Text(String::new()),
            KeyType::Enum => KeyValue::Text(self.values.first().cloned().unwrap_or_default()),
            KeyType::List => KeyValue::List(Vec::new()),
        }
    }

    /// The problem of `value` as a value of this key; `None` when it fits.
    pub fn value_problem(&self, value: &KeyValue) -> Option<String> {
        match (self.kind, value) {
            (KeyType::Bool, KeyValue::Bool(_)) | (KeyType::Int, KeyValue::Int(_)) => None,
            (KeyType::Uint, KeyValue::Int(n)) => {
                (*n < 0).then(|| format!("{n} is negative; the key takes a number from 0"))
            }
            (KeyType::String, KeyValue::Text(text)) => text
                .chars()
                .any(char::is_control)
                .then(|| "the text must not contain control characters".to_string()),
            (KeyType::Enum, KeyValue::Text(text)) => (!self.values.contains(text)).then(|| {
                format!(
                    "{text:?} is not one of the values: {}",
                    self.values
                        .iter()
                        .map(|v| format!("{v:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
            (KeyType::List, KeyValue::List(items)) => {
                let kind = self.items();
                let mut seen = BTreeSet::new();
                for item in items {
                    if let Some(problem) = kind.problem(item) {
                        return Some(problem);
                    }
                    if !seen.insert(kind.normalized(item)) {
                        return Some(format!("lists {item:?} more than once"));
                    }
                }
                None
            }
            (kind, value) => Some(format!(
                "the key is {} {}, not {}",
                article(kind.as_str()),
                kind.as_str(),
                value_kind(value)
            )),
        }
    }
}

fn article(word: &str) -> &'static str {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

fn value_kind(value: &KeyValue) -> &'static str {
    match value {
        KeyValue::Bool(_) => "a bool",
        KeyValue::Int(_) => "an integer",
        KeyValue::Text(_) => "a string",
        KeyValue::List(_) => "a list",
    }
}

/// Whether `name` is a key's or a table's name: lower-case letters, digits
/// and `_`, starting with a letter, at most [`MAX_NAME`] characters.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_NAME
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Whether `suffix` is an unsafe key's suffix: 1 to [`MAX_SUFFIX`]
/// lower-case letters and digits.
pub fn valid_suffix(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix.len() <= MAX_SUFFIX
        && suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The problem of an installer banner line; `None` when it is one.
pub fn banner_line_problem(line: &str) -> Option<String> {
    if line.is_empty() || line.len() > MAX_BANNER_LINE {
        return Some(format!(
            "banner line {line:?} must have 1 to {MAX_BANNER_LINE} characters"
        ));
    }
    (!line.bytes().all(|b| (0x20..0x7f).contains(&b)))
        .then(|| format!("banner line {line:?} must be printable ASCII"))
}

/// Whether `path` is a file of the plugin directory: relative, without
/// `..`, `.` or empty parts.
fn valid_doc(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
}

/// The problems of the `effects` of a feature's `[unsafe]` marker, one line
/// each: at least one, each from the fixed list, none twice.
pub fn effect_problems(effects: &[String]) -> Vec<String> {
    let known = || Effect::ALL.map(Effect::as_str).join(", ");
    let mut problems = Vec::new();
    if effects.is_empty() {
        problems.push(format!(
            "effects needs at least one effect, from: {}",
            known()
        ));
    }
    let mut seen = BTreeSet::new();
    for effect in effects {
        if Effect::parse(effect).is_none() {
            problems.push(format!(
                "effects entry {effect:?} is not an effect; known: {}",
                known()
            ));
        } else if !seen.insert(effect) {
            problems.push(format!("effects lists {effect} more than once"));
        }
    }
    problems
}

/// The problems of the `table` and `[keys]` of `manifest`, one line each:
/// the rules that need nothing but the file. `entry_written` and
/// `run_keys_written` say whether the file writes `[entry]` and either of
/// `permission` and `timeout`.
pub fn manifest_problems(
    manifest: &Manifest,
    entry_written: bool,
    run_keys: &[&str],
) -> Vec<String> {
    let mut problems = Vec::new();
    if manifest.permission == super::Permission::None {
        problems.push("permission \"none\" is not written: it is what a plugin without [entry] has; an entry runs sandbox, network or host".to_string());
    }
    if !entry_written {
        if manifest.keys.is_empty() {
            problems.push("[entry] is missing: a plugin runs an entry, registers profile keys ([keys]), or both".to_string());
        }
        for key in run_keys {
            problems.push(format!(
                "{key} needs an [entry]: a plugin that only registers profile keys runs nothing"
            ));
        }
    }
    if let Some(table) = &manifest.table {
        if !valid_name(table) {
            problems.push(format!(
                "table {table:?} must be lower-case letters, digits and '_', starting with a letter, at most {MAX_NAME} characters"
            ));
        } else if RESERVED_TABLES.contains(&table.as_str()) {
            problems.push(format!(
                "table {table:?} is a key lunar reads itself; claim another table"
            ));
        }
        if !manifest
            .keys
            .keys()
            .any(|key| key.split_once('.').is_some_and(|(t, _)| t == table))
        {
            problems.push(format!(
                "table {table:?} has no key in [keys]; register its keys as \"{table}.<key>\""
            ));
        }
    }
    let mut suffixes: BTreeMap<&str, &str> = BTreeMap::new();
    for (key, spec) in &manifest.keys {
        let prefix = format!("keys.{key:?}");
        let Some((table, name)) = key.split_once('.') else {
            problems.push(format!(
                "{prefix}: a key is \"<table>.<name>\", such as \"unsafe.{key}\""
            ));
            continue;
        };
        if !valid_name(table) || !valid_name(name) {
            problems.push(format!(
                "{prefix}: the table and the name must each be lower-case letters, digits and '_', starting with a letter"
            ));
            continue;
        }
        let is_unsafe = table == UNSAFE_TABLE;
        if !is_unsafe && manifest.table.as_deref() != Some(table) {
            problems.push(format!(
                "{prefix}: a plugin registers keys of [unsafe] and of the table it claims; write table = {table:?} to claim [{table}]"
            ));
        }
        spec_problems(&prefix, spec, is_unsafe, &mut problems);
        if let Some(problem) = since_problem(spec.since.as_deref(), &manifest.version) {
            problems.push(format!("{prefix}: {problem}"));
        }
        if is_unsafe
            && let Some(suffix) = &spec.suffix
            && let Some(other) = suffixes.insert(suffix, key)
        {
            problems.push(format!(
                "{prefix}: suffix {suffix:?} is also the suffix of {other:?}"
            ));
        }
    }
    problems
}

/// The numbers of a version `N.N.N`.
fn version_numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

/// What is wrong with a key's `since`: written, `N.N.N`, and no newer than
/// the plugin's `version` when that is `N.N.N` too.
fn since_problem(since: Option<&str>, version: &str) -> Option<String> {
    let Some(since) = since else {
        return Some(
            "since is missing: write the plugin version that added the key, such as since = \"1.0.0\""
                .to_string(),
        );
    };
    let Some(added) = version_numbers(since) else {
        return Some(format!("since {since:?} must be a version N.N.N"));
    };
    match version_numbers(version) {
        Some(current) if added > current => Some(format!(
            "since {since:?} is newer than the plugin's version {version:?}"
        )),
        _ => None,
    }
}

/// The rules of one key's entry that need nothing but the entry.
fn spec_problems(prefix: &str, spec: &KeySpec, is_unsafe: bool, problems: &mut Vec<String>) {
    let mut push = |message: String| problems.push(format!("{prefix}: {message}"));
    if spec.description.trim().is_empty() {
        push("description must not be empty".to_string());
    } else if spec.description.chars().any(char::is_control) {
        push("description must be one line".to_string());
    }
    if spec.items.is_some() && spec.kind != KeyType::List {
        push("items is only for type = \"list\"".to_string());
    }
    match spec.kind {
        KeyType::Enum => {
            if spec.values.is_empty() {
                push("an enum needs values".to_string());
            }
            if spec.default.is_none() {
                push("an enum needs a default, one of its values".to_string());
            }
            let mut seen = BTreeSet::new();
            for value in &spec.values {
                if value.is_empty() || value.chars().any(char::is_control) {
                    push(format!("value {value:?} must be one line and not empty"));
                }
                if !seen.insert(value) {
                    push(format!("values lists {value:?} more than once"));
                }
            }
        }
        _ if !spec.values.is_empty() => push("values is only for type = \"enum\"".to_string()),
        _ => {}
    }
    if let Some(default) = &spec.default
        && let Some(problem) = spec.value_problem(default)
    {
        push(format!("default: {problem}"));
    }
    if spec.merge == Some(Merge::Append) && spec.kind != KeyType::List {
        push("merge = \"append\" is only for type = \"list\"".to_string());
    }
    match &spec.layers {
        Some(layers) if layers.is_empty() => push("layers must not be empty".to_string()),
        Some(layers) => {
            let mut seen = BTreeSet::new();
            for layer in layers {
                if !KeyLayer::WRITABLE.contains(layer) {
                    push(format!(
                        "layers: lunar reads registered keys from profile, soc and oem files only; the {layer} layer cannot write them yet"
                    ));
                }
                if !seen.insert(*layer) {
                    push(format!("layers lists {layer} more than once"));
                }
            }
        }
        None => {}
    }
    let mut seen = BTreeSet::new();
    for feature in &spec.selects {
        if !crate::config::is_feature_id(feature) {
            push(format!("selects entry {feature:?} is not a feature ID"));
        }
        if !seen.insert(feature) {
            push(format!("selects lists {feature:?} more than once"));
        }
    }
    if let Some(doc) = &spec.doc
        && !valid_doc(doc)
    {
        push(format!(
            "doc {doc:?} must be a file of the plugin directory (a relative path without . or .. or control characters)"
        ));
    }
    if !is_unsafe {
        for (written, key) in [
            (spec.suffix.is_some(), "suffix"),
            (!spec.effects.is_empty(), "effects"),
            (!spec.banner.is_empty(), "banner"),
        ] {
            if written {
                push(format!("{key} is only for keys of [unsafe]"));
            }
        }
        return;
    }
    // The unsafe contract: what the plugin may not choose.
    if spec.kind != KeyType::Bool {
        push("a key of [unsafe] is a bool".to_string());
    }
    if spec
        .default
        .as_ref()
        .is_some_and(|d| *d != KeyValue::Bool(false))
    {
        push("a key of [unsafe] defaults to false".to_string());
    }
    if spec.merge == Some(Merge::Append) {
        push("a key of [unsafe] merges by replace".to_string());
    }
    if spec
        .layers
        .as_ref()
        .is_some_and(|layers| layers.iter().any(|l| *l != KeyLayer::Profile))
    {
        push("a key of [unsafe] is written only in a profile".to_string());
    }
    match &spec.suffix {
        None => push(
            "a key of [unsafe] needs suffix, which the kernel release and the package name carry"
                .to_string(),
        ),
        Some(suffix) if !valid_suffix(suffix) => push(format!(
            "suffix {suffix:?} must be 1 to {MAX_SUFFIX} lower-case letters and digits"
        )),
        Some(_) => {}
    }
    if spec.effects.is_empty() {
        push(format!(
            "a key of [unsafe] needs effects, from: {}",
            Effect::ALL.map(Effect::as_str).join(", ")
        ));
    }
    let mut seen = BTreeSet::new();
    for effect in &spec.effects {
        if !seen.insert(effect) {
            push(format!("effects lists {effect} more than once"));
        }
    }
    if spec.selects.is_empty() {
        push("a key of [unsafe] selects at least one feature".to_string());
    }
    if spec.banner.len() > MAX_BANNER_LINES {
        push(format!("banner has more than {MAX_BANNER_LINES} lines"));
    }
    for line in &spec.banner {
        if let Some(problem) = banner_line_problem(line) {
            push(problem);
        }
    }
}

/// Who registers a key, as build.json and `lunar plugin show` record it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeySource {
    pub plugin: String,
    /// `project` or `vendor:<id>`.
    pub from: String,
    /// The vendor commit the plugin was read at; `None` for the project's
    /// plugins and a vendor working tree (`--vendor-dir`).
    pub commit: Option<String>,
    /// The plugin directory: its path in the vendor repository, or on disk
    /// for the project's plugins.
    pub dir: String,
    /// The vendor whose vendor.toml lists the plugin (the root vendor or a
    /// member); `None` for the project's plugins. A vendor's plugin
    /// selects downwards from it.
    #[serde(skip)]
    pub vendor: Option<String>,
}

impl KeySource {
    /// The file `doc` of the plugin, as messages name it.
    pub fn doc_path(&self, doc: &str) -> String {
        format!("{}/{doc}", self.dir.trim_end_matches('/'))
    }
}

/// A key and the plugin that registers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    /// `<table>.<name>`.
    pub key: String,
    pub spec: KeySpec,
    pub source: KeySource,
}

impl Registered {
    pub fn is_unsafe(&self) -> bool {
        self.key
            .split_once('.')
            .is_some_and(|(table, _)| table == UNSAFE_TABLE)
    }

    /// The name of the key in its table.
    pub fn name(&self) -> &str {
        self.key.split_once('.').map_or(&self.key, |(_, name)| name)
    }
}

/// The keys of one build: those of the project's plugins and of the
/// vendor's plugins that may run as the lock has them.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    keys: BTreeMap<String, Registered>,
    /// The claimed tables and their plugin.
    tables: BTreeMap<String, KeySource>,
    /// The keys and tables of declared vendor plugins that lunar.lock does
    /// not lock as declared: each with the note that says so.
    unlocked: BTreeMap<String, String>,
}

impl Registry {
    pub fn keys(&self) -> impl Iterator<Item = &Registered> {
        self.keys.values()
    }

    pub fn get(&self, key: &str) -> Option<&Registered> {
        self.keys.get(key)
    }

    /// The plugin that claims `table`.
    pub fn table(&self, table: &str) -> Option<&KeySource> {
        self.tables.get(table)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Adds the keys of `manifest`, read from `source`; two plugins that
    /// register one key or claim one table are a conflict, reported in
    /// `conflicts`.
    fn add(&mut self, manifest: &Manifest, source: &KeySource, conflicts: &mut Vec<String>) {
        if let Some(table) = &manifest.table {
            match self.tables.get(table) {
                Some(other) => conflicts.push(format!(
                    "table [{table}] is claimed by plugin {} ({}) and plugin {} ({})",
                    other.plugin, other.from, source.plugin, source.from
                )),
                None => {
                    self.tables.insert(table.clone(), source.clone());
                }
            }
        }
        for (key, spec) in &manifest.keys {
            // Unsafe suffixes are unique across plugins too: each one names
            // one key in every kernel release and package name.
            if let Some(suffix) = spec.suffix.as_ref().filter(|_| key.starts_with("unsafe."))
                && let Some(other) = self
                    .keys
                    .values()
                    .find(|r| r.is_unsafe() && r.spec.suffix.as_ref() == Some(suffix))
            {
                conflicts.push(format!(
                    "the unsafe keys {} (plugin {}, {}) and {key} (plugin {}, {}) have one suffix {suffix:?}",
                    other.key, other.source.plugin, other.source.from, source.plugin, source.from
                ));
            }
            match self.keys.get(key) {
                Some(other) => conflicts.push(format!(
                    "key {key} is registered by plugin {} ({}) and plugin {} ({})",
                    other.source.plugin, other.source.from, source.plugin, source.from
                )),
                None => {
                    self.keys.insert(
                        key.clone(),
                        Registered {
                            key: key.clone(),
                            spec: spec.clone(),
                            source: source.clone(),
                        },
                    );
                }
            }
        }
    }

    /// Notes for each key and table of a declared plugin that does not
    /// count: a later unknown key names it.
    fn add_unlocked(&mut self, manifest: &Manifest, note: &str) {
        for key in manifest
            .keys
            .keys()
            .cloned()
            .chain(manifest.table.iter().map(|t| format!("{t}.*")))
        {
            self.unlocked.entry(key).or_insert_with(|| note.to_string());
        }
    }

    /// Why the key `key` is not registered although a declared plugin
    /// would register it.
    pub fn unlocked_note(&self, key: &str) -> Option<&String> {
        self.unlocked.get(key).or_else(|| {
            let table = key.split_once('.')?.0;
            self.unlocked.get(&format!("{table}.*"))
        })
    }

    /// The registry of plugins `plugins`, each with where it comes from.
    pub fn of(plugins: &[(Manifest, KeySource)]) -> Result<Registry, ConfigError> {
        let mut registry = Registry::default();
        let mut conflicts = Vec::new();
        for (manifest, source) in plugins {
            registry.add(manifest, source, &mut conflicts);
        }
        if conflicts.is_empty() {
            Ok(registry)
        } else {
            Err(conflict_error(conflicts))
        }
    }

    /// The registry of the plugins that `lunar plugin list` and `show` find:
    /// the project's and the vendors'. Reports conflicts; `selects` is
    /// checked by the
    /// commands that read the vendor source.
    pub fn of_plugins(plugins: &[Plugin]) -> Result<Registry, ConfigError> {
        let sources: Vec<(Manifest, KeySource)> = plugins
            .iter()
            .filter(|p| !p.manifest.keys.is_empty())
            .map(|p| match &p.origin {
                Origin::Project => (p.manifest.clone(), project_source(p)),
                Origin::Vendor {
                    id,
                    owner,
                    path,
                    commit,
                    ..
                } => (
                    p.manifest.clone(),
                    KeySource {
                        plugin: p.name.clone(),
                        from: format!("vendor:{id}"),
                        commit: Some(commit.clone()),
                        dir: path.clone(),
                        vendor: Some(owner.clone()),
                    },
                ),
                Origin::Global {
                    id, path, commit, ..
                } => (
                    p.manifest.clone(),
                    KeySource {
                        plugin: p.name.clone(),
                        from: format!("global:{id}"),
                        commit: Some(commit.clone()),
                        dir: path.clone(),
                        vendor: None,
                    },
                ),
            })
            .collect();
        Registry::of(&sources)
    }

    /// The registry of the project's plugins `own` and the plugins a vendor
    /// declares at the commit being locked (`lunar vendor lock`): reports
    /// conflicts before the lock is written.
    pub fn of_declared(
        own: &[Plugin],
        declared: &[super::vendor::Declared],
    ) -> Result<Registry, ConfigError> {
        let mut sources: Vec<(Manifest, KeySource)> = own
            .iter()
            .filter(|p| !p.manifest.keys.is_empty())
            .map(|p| (p.manifest.clone(), project_source(p)))
            .collect();
        sources.extend(
            declared
                .iter()
                .filter(|d| !d.manifest.keys.is_empty())
                .map(|d| {
                    (
                        d.manifest.clone(),
                        KeySource {
                            plugin: d.manifest.name.clone(),
                            from: d.from.clone(),
                            commit: Some(d.commit.clone()),
                            dir: d.path.clone(),
                            vendor: Some(d.vendor.clone()),
                        },
                    )
                }),
        );
        Registry::of(&sources)
    }

    /// The registry of a build that reads `index`: the project's plugins,
    /// then the plugins that the vendor.toml files of the indexed tree
    /// declare (the root vendor's and its members') (a declared plugin that the project's plugin of that
    /// name overrides does not count). From a locked commit, a vendor plugin
    /// counts only when lunar.lock locks it as declared; from a working
    /// tree (`--vendor-dir`) every declared plugin counts. Either way a
    /// plugin whose keys select features of another repository counts only
    /// as its row of the lock approves them
    /// ([`super::hook::Approvals::problem`]). Each key's
    /// `selects` must name features of the index, and the features an
    /// unsafe key selects must carry its marker.
    pub fn for_build(project: &Project, index: &VendorIndex) -> anyhow::Result<Registry> {
        Self::for_vendor(project, index, |id| unsafe_marker(index, id))
    }

    /// Use the manifest checker's view of markers when reporting vendor findings.
    pub(crate) fn for_vendor(
        project: &Project,
        index: &VendorIndex,
        marker_of: impl Fn(&str) -> Option<UnsafeMarker>,
    ) -> anyhow::Result<Registry> {
        let own = super::own_plugins(project)?;
        let mut plugins: Vec<(Manifest, KeySource)> = own
            .iter()
            .filter(|p| !p.manifest.keys.is_empty())
            .map(|p| (p.manifest.clone(), project_source(p)))
            .collect();
        let mut unlocked: Vec<(Manifest, String)> = Vec::new();
        // A key that selects features of another repository registers
        // only as the command's lock records it for its plugin.
        let approvals = super::hook::Approvals::new(project, index, None);
        // Each declared plugin is read from the repository of the vendor
        // that declares it ([`super::vendor::declared_dirs`]).
        let dirs = super::vendor::declared_dirs(project, index)?;
        if !dirs.is_empty() {
            // A plugin of a repository read at a commit counts only as the
            // lock has it.
            let lock = if index
                .parts()
                .iter()
                .any(|p| index.commit_of(&p.repo).is_some())
            {
                Some(approvals.lock()?)
            } else {
                None
            };
            let texts = super::vendor::indexed_texts(index, &dirs)?;
            for d in &dirs {
                let (owner, path) = (d.owner, d.path);
                let dir_name = d.dir_name();
                if own.iter().any(|p| p.name == dir_name) {
                    continue;
                }
                let working_bytes;
                let bytes = if let Some(root) = d.root {
                    working_bytes =
                        super::vendor::read_working_manifest(root, &d.file, d.entry, dir_name)?;
                    working_bytes.as_deref()
                } else {
                    texts
                        .get(&(d.repo.to_string(), d.file.clone()))
                        .map(Vec::as_slice)
                };
                // What a key selects was checked on the indexed text.
                if let Some(err) =
                    crate::build::binding::snapshot_error(index, owner.id(), path, bytes)
                {
                    return Err(err.into());
                }
                let Some(bytes) = bytes else {
                    return Err(ConfigError::new(format!(
                        "{}: plugins lists {path}, which has no {}",
                        owner.file(),
                        super::MANIFEST_FILE
                    ))
                    .with_code("vendor.manifest_invalid")
                    .into());
                };
                let text = String::from_utf8_lossy(bytes);
                let label = std::path::PathBuf::from(format!("vendor {}: {path}", owner.id()));
                let manifest = super::discover::check_named(&label, dir_name, &text)?;
                if manifest.keys.is_empty() {
                    continue;
                }
                let commit = index.commit_of(d.repo).map(str::to_string);
                let source = KeySource {
                    plugin: manifest.name.clone(),
                    from: format!("vendor:{}", d.entry.id),
                    commit: commit.clone(),
                    dir: path.to_string(),
                    vendor: Some(owner.id().to_string()),
                };
                if let (Some(lock), Some(commit)) = (lock, &commit) {
                    let wanted = super::vendor::lock_row(&manifest, &source.from, path, commit);
                    if !lock
                        .plugin(&wanted.name)
                        .is_some_and(|locked| locked.same_lock(&wanted))
                    {
                        let note = format!(
                            "plugin {} of {} ({path}) registers it, but {LOCK_FILE} does not lock that plugin as {} declares it",
                            manifest.name,
                            source.from,
                            owner.file()
                        );
                        unlocked.push((manifest, note));
                        continue;
                    }
                }
                // Locked or read in place: its keys select features of
                // another repository only as its row records.
                if let Some(note) = approvals.problem(
                    &manifest.name,
                    &d.entry.id,
                    &d.entry.url,
                    owner.id(),
                    &manifest,
                ) {
                    unlocked.push((manifest, note));
                    continue;
                }
                plugins.push((manifest, source));
            }
        }
        // Then the plugins of the vendors without features, always as the
        // lock has them (also beside a vendor working tree): what a key of
        // theirs selects is checked below like any vendor plugin's, from
        // the vendor that declares it.
        let featureless: Vec<&super::vendor::Declared> = index
            .featureless
            .iter()
            .flat_map(|v| &v.plugins)
            .filter(|d| !d.manifest.keys.is_empty())
            .collect();
        if !featureless.is_empty() {
            let lock = approvals.lock()?;
            for declared in featureless {
                let source = KeySource {
                    plugin: declared.manifest.name.clone(),
                    from: declared.from.clone(),
                    commit: Some(declared.commit.clone()),
                    dir: declared.path.clone(),
                    vendor: Some(declared.vendor.clone()),
                };
                let wanted = declared.locked();
                if !lock
                    .plugin(&wanted.name)
                    .is_some_and(|locked| locked.same_lock(&wanted))
                {
                    let note = format!(
                        "plugin {} of {} ({}) registers it, but {LOCK_FILE} does not lock that plugin as its vendor.toml declares it",
                        declared.manifest.name, declared.from, declared.path
                    );
                    unlocked.push((declared.manifest.clone(), note));
                    continue;
                }
                // Its keys select features of the vendors that its row
                // records; one more is not confirmed.
                let entry = declared
                    .from
                    .strip_prefix("vendor:")
                    .unwrap_or(&declared.from);
                let url = project.config.vendor(entry).map_or("", |e| e.url.as_str());
                if let Some(note) = approvals.problem(
                    &declared.manifest.name,
                    entry,
                    url,
                    &declared.vendor,
                    &declared.manifest,
                ) {
                    unlocked.push((declared.manifest.clone(), note));
                    continue;
                }
                plugins.push((declared.manifest.clone(), source));
            }
        }
        let mut registry = Registry::of(&plugins)?;
        for (manifest, note) in &unlocked {
            registry.add_unlocked(manifest, note);
        }
        registry.check_selects_with(index, marker_of)?;
        Ok(registry)
    }

    /// The features each key selects: features of `index`, and a feature
    /// marked `[unsafe] key = "<name>"` only by the key `unsafe.<name>`;
    /// every feature an unsafe key selects carries that marker.
    pub fn check_selects(&self, index: &VendorIndex) -> Result<(), ConfigError> {
        self.check_selects_with(index, |id| unsafe_marker(index, id))
    }

    fn check_selects_with(
        &self,
        index: &VendorIndex,
        marker_of: impl Fn(&str) -> Option<UnsafeMarker>,
    ) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        for registered in self.keys.values() {
            for feature in &registered.spec.selects {
                let at = format!(
                    "plugin {} ({}): keys.{:?}",
                    registered.source.plugin, registered.source.from, registered.key
                );
                if !index.features.contains_key(feature) {
                    problems.push(format!(
                        "{at}: selects {feature}, which is not a feature of the vendor source{}",
                        index.target_suffix(feature)
                    ));
                    continue;
                }
                // A vendor's plugin selects downwards, as a feature's
                // requires do: features of its own vendor or of a vendor
                // that vendor requires without optional. An unsafe key selects only its own
                // vendor's features: the kernel code it turns on comes from
                // the vendor that registers it.
                if let Some(own) = registered.source.vendor.as_deref() {
                    let theirs = index.vendor_of(feature);
                    if registered.is_unsafe() && index.featureless_by_id(own).is_some() {
                        problems.push(format!(
                            "{at}: selects {feature}; vendor {own} has no features, so an unsafe key of its plugins selects none: the kernel code an unsafe key turns on comes from the vendor that registers it"
                        ));
                    } else if registered.is_unsafe() && theirs != own {
                        problems.push(format!(
                            "{at}: selects {feature} of vendor {theirs}; an unsafe key of a vendor's plugin selects only that vendor's ({own}) features"
                        ));
                    } else if !index.may_depend(own, theirs) {
                        problems.push(format!(
                            "{at}: selects {feature} of vendor {theirs}, which vendor {own} does not require; a vendor's plugin selects features of its own vendor and of the vendors it requires"
                        ));
                    } else if !index.may_depend_hard(own, theirs) {
                        problems.push(format!(
                            "{at}: selects {feature} of vendor {theirs}, which vendor {own} requires only as optional; a key selects features of vendors that are there at every build"
                        ));
                    }
                }
                // A feature that names a plugin is selected by that plugin
                // only: a key of another plugin, also one of the same name
                // that another vendor declares, does not select it.
                if let Some(bound) = index.plugin_of(feature) {
                    let source = &registered.source;
                    if !crate::build::binding::names(
                        index,
                        feature,
                        &source.plugin,
                        source.vendor.as_deref(),
                        &source.dir,
                    ) {
                        problems.push(format!(
                            "{at}: selects {feature}, which names plugin {bound}; a key selects only features that name its plugin or name none"
                        ));
                    }
                }
                let marker = marker_of(feature);
                let direct = crate::build::problem::codes::E_UNSAFE_DIRECT;
                match (registered.is_unsafe(), marker) {
                    (true, Some(marker)) if marker.key == registered.name() => {
                        // The feature says what it does; the key, which may
                        // come from another plugin, cannot say less.
                        let declared: BTreeSet<&str> =
                            registered.spec.effects.iter().map(|e| e.as_str()).collect();
                        let missing: Vec<&str> = marker
                            .effects
                            .iter()
                            .map(String::as_str)
                            .filter(|e| !declared.contains(e))
                            .collect();
                        if !missing.is_empty() {
                            problems.push(format!(
                                "{at}: selects {feature}, whose [unsafe] marker has the effects {}, which the key does not declare",
                                missing.join(", ")
                            ));
                        }
                    }
                    (true, _) => problems.push(format!(
                        "{direct} {at}: selects {feature}, whose manifest must say [unsafe] key = {:?}",
                        registered.name()
                    )),
                    (false, Some(marker)) => problems.push(format!(
                        "{direct} {at}: selects {feature}, which only the key unsafe.{} may select",
                        marker.key
                    )),
                    (false, None) => {}
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::many(problems)
                .with_code("config.invalid")
                .with_hint("select features of the vendor source, and mark each feature an unsafe key selects with [unsafe] key = \"<key>\" in its manifest.toml")
                .with_next("lunar plugin list"))
        }
    }
}

/// The error for running `plugin`, which has no entry: it only registers
/// profile keys.
pub fn no_entry_error(plugin: &Plugin) -> ConfigError {
    ConfigError::new(format!(
        "plugin {} has no [entry]: it only registers profile keys ({}), which lunar reads from the profiles; there is nothing to run",
        plugin.name,
        plugin
            .manifest
            .keys
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    ))
    .with_code("config.invalid")
    .with_hint("run a plugin that has an entry; `lunar plugin show <name>` shows what a plugin registers")
    .with_next(format!("lunar plugin show {}", plugin.name))
}

/// The `plugin.key_conflict` error for `conflicts`.
fn conflict_error(conflicts: Vec<String>) -> ConfigError {
    ConfigError::many(conflicts)
        .with_code("plugin.key_conflict")
        .with_why("each profile key and each claimed table belongs to one plugin, so that a value has one meaning")
        .with_hint("keep one of the plugins, or override one with a project plugin of the same name")
        .with_next("lunar plugin list")
}

fn project_source(plugin: &Plugin) -> KeySource {
    KeySource {
        plugin: plugin.name.clone(),
        from: Origin::Project.label(),
        commit: None,
        dir: plugin.dir.display().to_string(),
        vendor: None,
    }
}

/// The `[unsafe]` marker of feature `id`'s manifest in `index`; `None` when
/// the manifest has none or does not parse (its own check reports that).
pub fn unsafe_marker(index: &VendorIndex, id: &str) -> Option<UnsafeMarker> {
    let text = index
        .features
        .get(id)?
        .texts
        .get(crate::build::feature::MANIFEST_FILE)?;
    let manifest = crate::build::manifest::manifest::Manifest::parse(text).ok()?;
    manifest.unsafe_marker
}

/// The values of the `[unsafe]` table and of the claimed tables that one
/// file writes, by `<table>.<key>`, as written: lunar checks them only
/// against a [`Registry`].
pub type RawKeys = BTreeMap<String, toml::Spanned<toml::Value>>;

/// The top-level tables of a file that lunar does not read itself, as
/// written: the tables that plugins claim, checked only against them.
#[derive(Debug, Clone, Default)]
pub struct WrittenTables {
    /// Each table's entries by key.
    pub tables: BTreeMap<String, BTreeMap<String, toml::Spanned<toml::Value>>>,
    /// The byte offset of each table's name in the file, for the line of a
    /// table without entries.
    pub offsets: BTreeMap<String, usize>,
}

impl WrittenTables {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The values by `<table>.<key>`.
    pub fn raw_keys(&self) -> RawKeys {
        let mut keys = RawKeys::new();
        for (table, entries) in &self.tables {
            for (key, value) in entries {
                keys.insert(format!("{table}.{key}"), value.clone());
            }
        }
        keys
    }

    /// The tables with the offsets of their names, for [`KeyFile::tables`].
    pub fn names(&self) -> Vec<(String, Option<usize>)> {
        self.tables
            .keys()
            .map(|table| (table.clone(), self.offsets.get(table).copied()))
            .collect()
    }
}

/// A board file of a profile's device that writes registered keys: a soc
/// or oem file, checked before the profile's own files.
#[derive(Debug, Clone)]
pub struct LayerKeys {
    pub layer: KeyLayer,
    /// The file, relative to the project root.
    pub file: String,
    pub written: WrittenTables,
    /// The lines of the file.
    pub lines: crate::config::features::Lines,
}

/// A checked value of a registered key and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedValue {
    pub key: String,
    pub value: KeyValue,
    /// The files that write it (`file:line`), in merge order: the soc
    /// file, the oem file, then the profile's chain, the base first;
    /// empty for a default.
    pub origins: Vec<String>,
    /// The layer of each file of `origins`.
    pub layers: Vec<KeyLayer>,
    pub plugin: String,
    pub from: String,
}

/// An unsafe key that a profile turns on, with what the contract needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsafeKey {
    /// The key's name in `[unsafe]`.
    pub key: String,
    pub suffix: String,
    pub effects: Vec<Effect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub banner: Vec<String>,
    pub selects: Vec<String>,
    pub plugin: String,
    pub from: String,
    pub commit: Option<String>,
    /// The plugin's file that explains the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl UnsafeKey {
    /// The build.json warning for the key, which lunar writes.
    pub fn warning(&self) -> String {
        let mut text = format!(
            "unsafe option {} is enabled in this build ({}; from plugin {} of {})",
            self.key,
            self.effects
                .iter()
                .map(|e| e.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            self.plugin,
            self.from
        );
        if let Some(doc) = &self.doc {
            text.push_str(&format!("; see {doc}"));
        }
        text
    }
}

/// What a profile's registered keys amount to, after the check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CheckedKeys {
    /// Every value a file of the profile writes, by key.
    pub values: Vec<CheckedValue>,
    /// The unsafe keys that are on, by key name.
    pub unsafe_keys: Vec<UnsafeKey>,
    /// The features the keys select, in key order.
    pub selects: Vec<String>,
    /// Each key whose value selects features, in key order: why each
    /// feature of `selects` is in the plan.
    #[serde(skip)]
    pub selections: Vec<KeySelection>,
}

/// A key whose value differs from its default, so that it selects the
/// features its `selects` lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySelection {
    pub key: String,
    /// The plugin that registers the key.
    pub plugin: String,
    /// The files that write the value (`file:line`), in merge order.
    pub origins: Vec<String>,
    pub features: Vec<String>,
}

impl CheckedKeys {
    pub fn unsafe_names(&self) -> Vec<String> {
        self.unsafe_keys.iter().map(|k| k.key.clone()).collect()
    }

    /// The union of the effects of the unsafe keys that are on.
    pub fn effects(&self) -> BTreeSet<Effect> {
        self.unsafe_keys
            .iter()
            .flat_map(|k| k.effects.iter().copied())
            .collect()
    }

    /// The suffixes the kernel release and the package name carry, in key
    /// order.
    pub fn suffixes(&self) -> Vec<&str> {
        self.unsafe_keys.iter().map(|k| k.suffix.as_str()).collect()
    }
}

/// One file of a profile's `extends` chain or of its device's board
/// layers, as [`check`] reads it.
pub struct KeyFile<'a> {
    /// The file, relative to the project root.
    pub file: String,
    /// The layer of the file: a key whose `layers` lacks it is an error.
    pub layer: KeyLayer,
    pub keys: &'a RawKeys,
    /// The top-level tables that lunar does not read itself which the file
    /// writes, empty ones included, each with the byte offset of its name.
    pub tables: Vec<(String, Option<usize>)>,
    /// The line of a byte offset of the file.
    pub line: &'a dyn Fn(usize) -> Option<usize>,
}

/// Checks the registered keys that the files of a profile (in merge order:
/// the soc file, the oem file, then the chain, the base first) write
/// against `registry`, and merges them. A key that no plugin
/// of the registry registers, a value of another type, or a key that a
/// table's plugin does not register is a `config.invalid` error that names
/// the file and line of each.
pub fn check(files: &[KeyFile<'_>], registry: &Registry) -> Result<CheckedKeys, ConfigError> {
    let mut problems = Vec::new();
    let mut first_at: Option<String> = None;
    let mut unlocked = Vec::new();
    // key -> (value, origins, layers)
    let mut merged: BTreeMap<String, (KeyValue, Vec<String>, Vec<KeyLayer>)> = BTreeMap::new();
    for file in files {
        // A table without entries has no key to report below.
        for (table, offset) in &file.tables {
            let prefix = format!("{table}.");
            if registry.table(table).is_none() && !file.keys.keys().any(|k| k.starts_with(&prefix))
            {
                let at = location(&file.file, offset.and_then(|o| (file.line)(o)), None);
                first_at.get_or_insert(at.clone());
                problems.push(format!(
                    "{at}: [{table}]: lunar does not read [{table}] and no plugin claims it"
                ));
            }
        }
        for (key, written) in file.keys {
            let line = (file.line)(written.span().start);
            let at = location(&file.file, line, None);
            let Some(registered) = registry.get(key) else {
                let (table, _) = key.split_once('.').unwrap_or((key, ""));
                let mut message = match registry.table(table) {
                    Some(owner) if table != UNSAFE_TABLE => format!(
                        "{at}: {key}: plugin {} claims [{table}] but registers no key {key}",
                        owner.plugin
                    ),
                    _ if table == UNSAFE_TABLE => format!(
                        "{at}: {key}: no plugin registers this unsafe key, so it cannot be turned on or off"
                    ),
                    _ => format!(
                        "{at}: {key}: lunar does not read [{table}] and no plugin claims it"
                    ),
                };
                if let Some(note) = registry.unlocked_note(key) {
                    message.push_str(&format!(" ({note})"));
                    unlocked.push(());
                }
                first_at.get_or_insert(at);
                problems.push(message);
                continue;
            };
            if !registered.spec.layers().contains(&file.layer) {
                first_at.get_or_insert(at.clone());
                problems.push(format!(
                    "{at}: {key}: {} {} file cannot write this key: plugin {} lets {} files write it (layers)",
                    article(file.layer.as_str()),
                    file.layer,
                    registered.source.plugin,
                    registered
                        .spec
                        .layers()
                        .iter()
                        .map(|l| l.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                continue;
            }
            let value = match KeyValue::from_toml(written.get_ref()) {
                Ok(value) => value,
                Err(what) => {
                    first_at.get_or_insert(at.clone());
                    problems.push(format!(
                        "{at}: {key}: the key is {} {}, not {what}",
                        article(registered.spec.kind.as_str()),
                        registered.spec.kind.as_str()
                    ));
                    continue;
                }
            };
            if let Some(problem) = registered.spec.value_problem(&value) {
                first_at.get_or_insert(at.clone());
                problems.push(format!("{at}: {key}: {problem}"));
                continue;
            }
            let entry = merged.entry(key.clone());
            match (registered.spec.merge(), entry) {
                (_, std::collections::btree_map::Entry::Vacant(slot)) => {
                    slot.insert((value, vec![at], vec![file.layer]));
                }
                (Merge::Append, std::collections::btree_map::Entry::Occupied(mut slot)) => {
                    let (current, origins, layers) = slot.get_mut();
                    if let (KeyValue::List(items), KeyValue::List(new)) = (current, value) {
                        let kind = registered.spec.items();
                        for item in new {
                            let normal = kind.normalized(&item);
                            if !items.iter().any(|i| kind.normalized(i) == normal) {
                                items.push(item);
                            }
                        }
                    }
                    origins.push(at);
                    layers.push(file.layer);
                }
                (Merge::Replace, std::collections::btree_map::Entry::Occupied(mut slot)) => {
                    let (current, origins, layers) = slot.get_mut();
                    *current = value;
                    origins.push(at);
                    layers.push(file.layer);
                }
            }
        }
    }
    if !problems.is_empty() {
        let mut err = ConfigError::many(problems).with_code("config.invalid");
        if let Some(at) = first_at {
            err = err.with_at(at);
        }
        err = if unlocked.is_empty() {
            err.with_hint("write only keys that lunar or a plugin of the project or of its vendor registers; `lunar plugin list` shows each plugin's keys")
                .with_next("lunar plugin list")
        } else {
            err.with_hint("lock the vendor's plugins, so that their keys count")
                .with_next("lunar vendor lock")
        };
        return Err(err);
    }
    let mut checked = CheckedKeys::default();
    for (key, (value, origins, layers)) in merged {
        let registered = registry.get(&key).expect("checked above");
        let on = value != registered.spec.default_value();
        if on && !registered.spec.selects.is_empty() {
            for feature in &registered.spec.selects {
                if !checked.selects.contains(feature) {
                    checked.selects.push(feature.clone());
                }
            }
            checked.selections.push(KeySelection {
                key: key.clone(),
                plugin: registered.source.plugin.clone(),
                origins: origins.clone(),
                features: registered.spec.selects.clone(),
            });
        }
        if on && registered.is_unsafe() {
            let spec = &registered.spec;
            checked.unsafe_keys.push(UnsafeKey {
                key: registered.name().to_string(),
                suffix: spec.suffix.clone().unwrap_or_default(),
                effects: spec.effects.clone(),
                banner: spec.banner.clone(),
                selects: spec.selects.clone(),
                plugin: registered.source.plugin.clone(),
                from: registered.source.from.clone(),
                commit: registered.source.commit.clone(),
                doc: spec.doc.as_ref().map(|d| registered.source.doc_path(d)),
            });
        }
        checked.values.push(CheckedValue {
            key,
            value,
            origins,
            layers,
            plugin: registered.source.plugin.clone(),
            from: registered.source.from.clone(),
        });
    }
    checked.unsafe_keys.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(checked)
}

/// Checks the registered keys that the files of `profile`'s chain and the
/// board files of its device ([`crate::config::Profile::layer_keys`])
/// write against the plugins of the project and of the vendor indexed in
/// `index`, and records the result for [`Profile::checked_keys`].
pub fn check_profile(
    project: &Project,
    profile: &mut crate::config::Profile,
    index: &VendorIndex,
) -> anyhow::Result<()> {
    if !profile.writes_plugin_keys() {
        return Ok(());
    }
    let registry = Registry::for_build(project, index)?;
    check_profile_with(profile, &registry)?;
    Ok(())
}

/// [`check_profile`] against `registry`.
pub fn check_profile_with(
    profile: &mut crate::config::Profile,
    registry: &Registry,
) -> Result<(), ConfigError> {
    let checked = {
        let parts = profile.parts();
        let layers = &profile.layer_keys;
        let raw: Vec<RawKeys> = layers
            .iter()
            .map(|layer| layer.written.raw_keys())
            .chain(parts.iter().map(|part| part.raw_keys()))
            .collect();
        let lines: Vec<Box<dyn Fn(usize) -> Option<usize> + '_>> = layers
            .iter()
            .map(|layer| Box::new(move |offset| layer.lines.line(Some(offset))) as Box<_>)
            .chain(
                parts
                    .iter()
                    .map(|part| Box::new(move |offset| part.lines.line(Some(offset))) as Box<_>),
            )
            .collect();
        let heads = layers
            .iter()
            .map(|layer| (layer.file.clone(), layer.layer, layer.written.names()))
            .chain(parts.iter().map(|part| {
                let tables = part
                    .tables
                    .keys()
                    .map(|table| (table.clone(), part.table_offsets.get(table).copied()))
                    .collect();
                (part.file(), KeyLayer::Profile, tables)
            }));
        let files: Vec<KeyFile<'_>> = heads
            .zip(&raw)
            .zip(&lines)
            .map(|(((file, layer, tables), keys), line)| KeyFile {
                file,
                layer,
                keys,
                tables,
                line: line.as_ref(),
            })
            .collect();
        check(&files, registry)?
    };
    profile.checked = Some(checked);
    Ok(())
}

/// The keys that the board files `layers` write (the soc file, then the
/// oem file), checked against `registry`: [`check_profile_with`] for a
/// check of the board layers without a profile (`lunar device gaps`).
pub fn check_layers(layers: &[LayerKeys], registry: &Registry) -> Result<CheckedKeys, ConfigError> {
    let raw: Vec<RawKeys> = layers
        .iter()
        .map(|layer| layer.written.raw_keys())
        .collect();
    let lines: Vec<Box<dyn Fn(usize) -> Option<usize> + '_>> = layers
        .iter()
        .map(|layer| Box::new(move |offset| layer.lines.line(Some(offset))) as Box<_>)
        .collect();
    let files: Vec<KeyFile<'_>> = layers
        .iter()
        .zip(&raw)
        .zip(&lines)
        .map(|((layer, keys), line)| KeyFile {
            file: layer.file.clone(),
            layer: layer.layer,
            keys,
            tables: layer.written.names(),
            line: line.as_ref(),
        })
        .collect();
    check(&files, registry)
}

/// The final `.config` sets `CONFIG_MODULE_FORCE_LOAD=y` exactly when an
/// unsafe key with [`Effect::ModuleVersionsIgnored`] is on. A feature that
/// turns forced loading on by itself would build a kernel without the
/// suffix, the warning and the banner; a key whose feature did not turn it
/// on would put them on a kernel that checks versions.
pub fn check_force_load(final_config: &str, keys: &[UnsafeKey]) -> Result<(), ConfigError> {
    let set = crate::build::kconfig::parse_config(final_config)
        .get(FORCE_LOAD_SYMBOL)
        .is_some_and(|value| value.as_deref() == Some("y"));
    let owners: Vec<&str> = keys
        .iter()
        .filter(|k| k.effects.contains(&Effect::ModuleVersionsIgnored))
        .map(|k| k.key.as_str())
        .collect();
    let code = crate::build::problem::codes::E_UNSAFE_CONFIG;
    match (set, owners.is_empty()) {
        (true, true) => Err(ConfigError::new(format!(
            "{code} the final .config sets {FORCE_LOAD_SYMBOL}=y, but no unsafe key with the effect {} is on: a feature turned forced module loading on without its unsafe key",
            Effect::ModuleVersionsIgnored
        ))
        .with_hint(format!(
            "find the feature or config fragment that sets {FORCE_LOAD_SYMBOL} (`lunar profile show <profile> --resolved` lists the lines) and turn on the unsafe key that selects it instead"
        ))),
        (false, false) => Err(ConfigError::new(format!(
            "{code} the unsafe keys {} have the effect {}, but the final .config does not set {FORCE_LOAD_SYMBOL}=y",
            owners.join(", "),
            Effect::ModuleVersionsIgnored
        ))
        .with_hint("the feature the key selects must set the option; check its [preset] and whether Kconfig dropped it")),
        _ => Ok(()),
    }
}

/// The problems of the unsafe keys a build.json records (`unsafe`,
/// `unsafe_effects` and `unsafe_keys`): the names of the lists agree,
/// `unsafe_effects` is the union of the keys' effects, and each suffix and
/// banner line keeps the contract. A record that breaks it was not
/// written by this lunar. Package and verify both read a record through
/// this, so they never disagree on whether a build is unsafe.
pub fn record_problems(names: &[String], effects: &[String], keys: &[UnsafeKey]) -> Vec<String> {
    let mut problems = Vec::new();
    for effect in effects {
        if Effect::parse(effect).is_none() {
            problems.push(format!(
                "build.json: unsafe_effects has {effect:?}, which this lunar does not know; use the lunar that made the build"
            ));
        }
    }
    if !names.is_empty() && effects.is_empty() {
        problems
            .push("build.json lists unsafe keys but no unsafe_effects; build again".to_string());
    }
    let union: BTreeSet<&str> = keys
        .iter()
        .flat_map(|k| k.effects.iter().map(|e| e.as_str()))
        .collect();
    let listed: BTreeSet<&str> = effects.iter().map(String::as_str).collect();
    if union != listed {
        problems.push(format!(
            "build.json: unsafe_effects ({}) is not the union of the effects of unsafe_keys ({}); build again",
            listed.into_iter().collect::<Vec<_>>().join(", "),
            union.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    let recorded: Vec<&str> = keys.iter().map(|k| k.key.as_str()).collect();
    for name in names {
        if !recorded.contains(&name.as_str()) {
            problems.push(format!(
                "build.json lists unsafe option {name} without its suffix and effects (unsafe_keys); it was written by an older lunar: build again"
            ));
        }
    }
    for key in keys {
        if !valid_name(&key.key) {
            problems.push(format!(
                "build.json: unsafe_keys has {:?}, which is not a key name",
                key.key
            ));
            // The name goes into the installer script; stop at it.
            continue;
        }
        if !names.contains(&key.key) {
            problems.push(format!(
                "build.json: unsafe_keys has {}, which unsafe does not list",
                key.key
            ));
        }
        if !valid_suffix(&key.suffix) {
            problems.push(format!(
                "build.json: unsafe key {} has the suffix {:?}, which is not 1 to {MAX_SUFFIX} lower-case letters and digits",
                key.key, key.suffix
            ));
        }
        if key.banner.len() > MAX_BANNER_LINES {
            problems.push(format!(
                "build.json: unsafe key {} has more than {MAX_BANNER_LINES} banner lines",
                key.key
            ));
        }
        for line in &key.banner {
            if let Some(problem) = banner_line_problem(line) {
                problems.push(format!("build.json: unsafe key {}: {problem}", key.key));
            }
        }
        if key.effects.is_empty() {
            problems.push(format!("build.json: unsafe key {} has no effects", key.key));
        }
    }
    problems
}

#[cfg(test)]
#[path = "keys_tests.rs"]
pub(crate) mod tests;
