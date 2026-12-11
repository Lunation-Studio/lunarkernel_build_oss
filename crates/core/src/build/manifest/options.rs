// SPDX-License-Identifier: Apache-2.0
//! `config.toml`: one top-level key per option.
//!
//! The options keep the order they are written in, which is the order of the
//! generated Kconfig and of `.config`: each option is parsed as a
//! `toml::Spanned` value and sorted by its start offset (toml's maps are
//! sorted by key). Enum `values` keep their order the same way.

use std::collections::BTreeMap;

use serde::Deserialize;
use toml::{Spanned, Value};

use crate::build::problem::line_of;

/// Why `symbol` of an option no longer parses.
pub(crate) const SYMBOL_KEY_REMOVED: &str =
    "symbol is derived from the feature ID and the option key; delete the key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OptionType {
    Bool,
    Tristate,
    String,
    Int,
    Hex,
    Enum,
}

impl OptionType {
    pub fn as_str(self) -> &'static str {
        match self {
            OptionType::Bool => "bool",
            OptionType::Tristate => "tristate",
            OptionType::String => "string",
            OptionType::Int => "int",
            OptionType::Hex => "hex",
            OptionType::Enum => "enum",
        }
    }

    /// Whether the option is a symbol that can be true or false (`when`,
    /// `select` targets).
    pub fn is_boolean(self) -> bool {
        matches!(self, OptionType::Bool | OptionType::Tristate)
    }
}

/// `depends` and the `if` of a default: elements are `key`, `SYM`,
/// `key=value` or `SYM=value`; `expr` is a raw Kconfig expression.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Depends {
    #[serde(default)]
    pub all: Vec<String>,
    #[serde(default)]
    pub any: Vec<String>,
    #[serde(default)]
    pub not: Vec<String>,
    pub expr: Option<String>,
}

impl Depends {
    /// The `key`/`SYM` elements of `all`, `any` and `not`.
    pub fn elements(&self) -> impl Iterator<Item = &String> {
        self.all.iter().chain(&self.any).chain(&self.not)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Select {
    #[serde(default)]
    pub force: Vec<String>,
    #[serde(default)]
    pub suggest: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnumValueSpec {
    pub depends: Option<Depends>,
    pub title: Option<String>,
}

/// An option as written; `type` may be left out of the enable option, which
/// then takes the type derived from the feature's modes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOptionSpec {
    #[serde(rename = "type")]
    kind: Option<OptionType>,
    /// The removed `symbol` key, which fails the parse
    /// ([`SYMBOL_KEY_REMOVED`]): every symbol is derived.
    #[serde(default, rename = "symbol", deserialize_with = "removed_symbol_key")]
    removed_symbol: RemovedKey,
    title: Option<String>,
    description: Option<String>,
    depends: Option<Depends>,
    select: Option<Select>,
    default: Option<Value>,
    range: Option<Vec<Value>>,
    values: Option<BTreeMap<String, Spanned<EnumValueSpec>>>,
}

/// A key that no longer exists: present, it fails the parse with the reason.
#[derive(Debug, Clone, Default, PartialEq)]
struct RemovedKey;

fn removed_symbol_key<'de, D: serde::Deserializer<'de>>(_: D) -> Result<RemovedKey, D::Error> {
    Err(serde::de::Error::custom(SYMBOL_KEY_REMOVED))
}

#[derive(Debug, Clone, PartialEq)]
pub struct OptionSpec {
    /// The type as written, or for the enable option without one the derived
    /// type ([`EnableDefaults::kind`]).
    pub kind: OptionType,
    /// The title as written, or for the enable option without one the
    /// default ([`EnableDefaults::title`]).
    pub title: Option<String>,
    pub description: Option<String>,
    pub depends: Option<Depends>,
    pub select: Option<Select>,
    /// A single value, or a list of `{ value, if }` tables; see
    /// [`parse_default`].
    pub default: Option<Value>,
    pub range: Option<Vec<Value>>,
    pub values: Option<BTreeMap<String, Spanned<EnumValueSpec>>>,
}

/// What the enable option of a feature takes when `config.toml` leaves a key
/// out: the type derived from `support.modes` of manifest.toml (`tristate`
/// with module support, otherwise `bool`), the title defaulting to `name` of
/// manifest.toml, and the symbol derived from the vendor and the ID
/// ([`enable_symbol`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnableDefaults {
    /// `None`: `type` must be written.
    pub kind: Option<OptionType>,
    /// `None`: an enable option without `title` has no prompt.
    pub title: Option<String>,
    pub symbol: String,
}

impl EnableDefaults {
    /// No derived type or title; the enable symbol of feature `id` of the
    /// root vendor of a repository without `vendor.toml`. For reading a
    /// feature's symbols without its manifest.
    pub fn symbols_only(id: &str) -> Self {
        let prefix = vendor_symbol_prefix(crate::config::LUNAR_VENDOR);
        Self {
            kind: None,
            title: None,
            symbol: enable_symbol(&prefix, "", id),
        }
    }

    /// The derived values of feature `id` of the vendor whose symbol prefix
    /// is `prefix` ([`vendor_symbol_prefix`]) and whose namespace is
    /// `namespace`, with the modes and name of its manifest.
    pub fn new(
        id: &str,
        prefix: &str,
        namespace: &str,
        modes: &[crate::config::FeatureMode],
        name: &str,
    ) -> Self {
        Self {
            kind: Some(enable_type(modes)),
            title: Some(name.to_string()),
            symbol: enable_symbol(prefix, namespace, id),
        }
    }
}

/// The type of an enable option derived from the feature's modes:
/// `tristate` when it can be a module, otherwise `bool`.
pub fn enable_type(modes: &[crate::config::FeatureMode]) -> OptionType {
    if modes.contains(&crate::config::FeatureMode::Module) {
        OptionType::Tristate
    } else {
        OptionType::Bool
    }
}

/// The Kconfig symbol prefix of the vendor `vendor_id`: upper case, `-` as
/// `_`, and a trailing `_` (`lunar` → `LUNAR_`, `lunar-xiaomi` →
/// `LUNAR_XIAOMI_`).
pub fn vendor_symbol_prefix(vendor_id: &str) -> String {
    format!("{}_", vendor_id.replace('-', "_").to_ascii_uppercase())
}

/// The derived enable symbol of feature `id`: the vendor's `prefix`, then
/// the segments of the ID below the vendor's `namespace`, upper case and
/// joined by `_` (`oems/xiaomi/sched/task_hint` of `lunar-xiaomi` →
/// `LUNAR_XIAOMI_SCHED_TASK_HINT`).
pub fn enable_symbol(prefix: &str, namespace: &str, id: &str) -> String {
    let rest = match namespace {
        "" => id,
        namespace => id
            .strip_prefix(namespace)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(id),
    };
    format!("{prefix}{}", rest.replace('/', "_").to_ascii_uppercase())
}

/// One item of a default list. A single default is one item without `if`.
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultItem {
    pub value: Value,
    pub condition: Option<Depends>,
}

/// One enum value, in file order.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumValue {
    pub name: String,
    pub spec: EnumValueSpec,
    /// `<option symbol>_<suffix>`.
    pub symbol: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigOption {
    pub key: String,
    pub spec: OptionSpec,
    /// The 1-based line of the option's table in `config.toml`.
    pub line: usize,
    /// Whether `config.toml` writes `type` and `title` (always true for
    /// `type` of an option other than enable).
    pub written_kind: bool,
    pub written_title: bool,
    /// The symbol derived from the feature ID and the key
    /// ([`derived_symbol`]).
    pub symbol: String,
    /// The enum values in file order (empty for other types).
    pub values: Vec<EnumValue>,
}

impl ConfigOption {
    /// The option's symbol and the symbols of its enum values.
    pub fn symbols(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.symbol).chain(self.values.iter().map(|v| &v.symbol))
    }

    pub fn value(&self, name: &str) -> Option<&EnumValue> {
        self.values.iter().find(|v| v.name == name)
    }
}

/// The options of one feature in file order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Options {
    pub list: Vec<ConfigOption>,
}

impl Options {
    /// Parses `config.toml` of feature `id` with [`EnableDefaults::symbols_only`].
    pub fn parse(id: &str, text: &str) -> Result<Self, (String, Option<usize>)> {
        Self::parse_with(text, &EnableDefaults::symbols_only(id))
    }

    /// Parses a feature's `config.toml`; the enable option takes what it
    /// leaves out from `enable` ([`enable_defaults`](super::enable_defaults)
    /// of the feature), and every option derives its symbol from the enable
    /// symbol ([`derived_symbol`]; `oem_hooks` gets [`oem_hooks_symbol`], the
    /// same name). The error is toml's message and the byte offset it points
    /// at.
    pub fn parse_with(
        text: &str,
        enable: &EnableDefaults,
    ) -> Result<Self, (String, Option<usize>)> {
        let map: BTreeMap<String, Spanned<RawOptionSpec>> =
            toml::from_str(text).map_err(|err| {
                (
                    err.message().trim_end().to_string(),
                    err.span().map(|s| s.start),
                )
            })?;
        let mut entries: Vec<(String, Spanned<RawOptionSpec>)> = map.into_iter().collect();
        entries.sort_by_key(|(_, spec)| spec.span().start);
        let list = entries
            .into_iter()
            .map(|(key, spanned)| {
                let start = spanned.span().start;
                let line = line_of(text, start);
                let raw = spanned.into_inner();
                let is_enable = key == "enable";
                let written_kind = raw.kind.is_some();
                let written_title = raw.title.is_some();
                let kind = match (raw.kind, is_enable, enable.kind) {
                    (Some(kind), _, _) => kind,
                    (None, true, Some(kind)) => kind,
                    (None, ..) => {
                        return Err((format!("{key}: missing field `type`"), Some(start)));
                    }
                };
                let title = match (raw.title, is_enable) {
                    (None, true) => enable.title.clone(),
                    (title, _) => title,
                };
                let spec = OptionSpec {
                    kind,
                    title,
                    description: raw.description,
                    depends: raw.depends,
                    select: raw.select,
                    default: raw.default,
                    range: raw.range,
                    values: raw.values,
                };
                let symbol = derived_symbol(&enable.symbol, &key);
                let mut values: Vec<(String, Spanned<EnumValueSpec>)> = spec
                    .values
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                values.sort_by_key(|(_, value)| value.span().start);
                let values = values
                    .into_iter()
                    .map(|(name, value)| EnumValue {
                        symbol: format!("{symbol}_{}", enum_suffix(&name)),
                        name,
                        spec: value.into_inner(),
                    })
                    .collect();
                Ok(ConfigOption {
                    key,
                    spec,
                    line,
                    written_kind,
                    written_title,
                    symbol,
                    values,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { list })
    }

    pub fn get(&self, key: &str) -> Option<&ConfigOption> {
        self.list.iter().find(|o| o.key == key)
    }

    /// Every symbol of the feature, enum values included.
    pub fn symbols(&self) -> impl Iterator<Item = &String> {
        self.list.iter().flat_map(ConfigOption::symbols)
    }
}

/// The reserved key of the option that every contributor to the feature
/// (a `contribute` entry naming it as host, [`FeatureSpec::host`]) selects.
///
/// [`FeatureSpec::host`]: crate::build::feature::FeatureSpec::host
pub const OEM_HOOKS_KEY: &str = "oem_hooks";
/// The suffix only the `oem_hooks` option's symbol may have.
pub const OEM_HOOKS_SUFFIX: &str = "_OEM_HOOKS";

/// The symbol of the `oem_hooks` option of a feature whose enable symbol is
/// `enable`: [`derived_symbol`] of the key `oem_hooks`.
pub fn oem_hooks_symbol(enable: &str) -> String {
    format!("{enable}{OEM_HOOKS_SUFFIX}")
}

/// The symbol of an option: the derived enable symbol `enable`
/// ([`enable_symbol`]: the vendor's prefix and the ID below the vendor's
/// namespace), followed by `_<KEY>` unless the key is `enable` (`interval`
/// of `oems/acme/mm/x` of `lunar-acme` → `LUNAR_ACME_MM_X_INTERVAL`).
pub fn derived_symbol(enable: &str, key: &str) -> String {
    let mut symbol = enable.to_string();
    if key != "enable" {
        symbol.push('_');
        symbol.push_str(&key.to_ascii_uppercase());
    }
    symbol
}

/// The symbol suffix of an enum value: its ASCII letters and digits in upper
/// case (`lzo-rle` → `LZORLE`).
pub fn enum_suffix(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// A `default` as a list of items. A table or array of the wrong shape is
/// an error message.
pub fn parse_default(value: &Value) -> Result<Vec<DefaultItem>, String> {
    let Value::Array(items) = value else {
        return Ok(vec![DefaultItem {
            value: value.clone(),
            condition: None,
        }]);
    };
    if items.is_empty() {
        return Err("default list must not be empty".to_string());
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let Value::Table(table) = item else {
                return Err(format!(
                    "default list item {} must be a table {{ value, if }}",
                    index + 1
                ));
            };
            if let Some(unknown) = table.keys().find(|k| *k != "value" && *k != "if") {
                return Err(format!(
                    "default list item {}: unknown field `{unknown}`, expected `value` or `if`",
                    index + 1
                ));
            }
            let value = table
                .get("value")
                .cloned()
                .ok_or_else(|| format!("default list item {} has no value", index + 1))?;
            let condition = match table.get("if") {
                Some(condition) => {
                    Some(condition.clone().try_into::<Depends>().map_err(|err| {
                        format!(
                            "default list item {}: if: {}",
                            index + 1,
                            err.message().trim_end()
                        )
                    })?)
                }
                None => None,
            };
            Ok(DefaultItem { value, condition })
        })
        .collect()
}

/// One element of `depends`, `select` or a default's `if`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference<'a> {
    /// A key of the same `config.toml`, optionally with a value.
    Key(&'a str, Option<&'a str>),
    /// A kernel symbol (or another feature's symbol), optionally with a value.
    Symbol(&'a str, Option<&'a str>),
}

/// Parses `key`, `SYM`, `key=value` or `SYM=value`; `None` when the element
/// has none of these forms.
pub fn parse_reference(element: &str) -> Option<Reference<'_>> {
    let (name, value) = match element.split_once('=') {
        Some((name, value)) => {
            if value.is_empty() {
                return None;
            }
            (name, Some(value))
        }
        None => (element, None),
    };
    if is_key(name) {
        Some(Reference::Key(name, value))
    } else if is_symbol(name) {
        Some(Reference::Symbol(name, value))
    } else {
        None
    }
}

/// `^[a-z][a-z0-9_]*$`, the form of option keys.
pub fn is_key(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// `^[A-Z][A-Z0-9_]*$`, the form of Kconfig symbols.
pub fn is_symbol(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// The identifiers of a raw Kconfig expression, outside quoted strings.
pub fn expr_identifiers(expr: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quote = false;
    let mut start = None;
    for (i, c) in expr.char_indices() {
        let word = c.is_ascii_alphanumeric() || c == '_';
        if in_quote {
            if c == '"' {
                in_quote = false;
            }
            continue;
        }
        match (start, word) {
            (None, true) => start = Some(i),
            (Some(s), false) => {
                out.push(&expr[s..i]);
                start = None;
            }
            _ => {}
        }
        if c == '"' {
            in_quote = true;
        }
    }
    if let Some(s) = start {
        out.push(&expr[s..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_are_derived_from_the_vendor_the_id_and_the_key() {
        let root = enable_symbol(&vendor_symbol_prefix("lunar"), "", "mm/thp_compact");
        assert_eq!(derived_symbol(&root, "enable"), "LUNAR_MM_THP_COMPACT");
        assert_eq!(
            derived_symbol(&root, "interval"),
            "LUNAR_MM_THP_COMPACT_INTERVAL"
        );
        // A member: its prefix and the ID below its namespace, for every
        // option the same rule as for enable.
        let id = "brands/acme/tests/mm/harness";
        let defaults = EnableDefaults::new(
            id,
            &vendor_symbol_prefix("lunar-acme"),
            "brands/acme",
            &[crate::config::FeatureMode::Builtin],
            "Harness",
        );
        let options =
            Options::parse_with("[enable]\n[instrumentation]\ntype = \"bool\"\n", &defaults)
                .unwrap();
        assert_eq!(
            options.get("enable").unwrap().symbol,
            "LUNAR_ACME_TESTS_MM_HARNESS"
        );
        assert_eq!(
            options.get("instrumentation").unwrap().symbol,
            "LUNAR_ACME_TESTS_MM_HARNESS_INSTRUMENTATION"
        );
        assert_eq!(enum_suffix("lzo-rle"), "LZORLE");
        assert_eq!(enum_suffix("842"), "842");
    }

    #[test]
    fn options_and_values_keep_the_written_order() {
        let options = Options::parse(
            "a/b",
            "[zeta]\ntype = \"bool\"\n[alpha]\ntype = \"enum\"\nvalues = { z = {}, \"a-1\" = {}, m = {} }\n[enable]\ntype = \"bool\"\n",
        )
        .unwrap();
        let keys: Vec<&str> = options.list.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["zeta", "alpha", "enable"]);
        assert_eq!(options.list[0].line, 1);
        let alpha = options.get("alpha").unwrap();
        let symbols: Vec<&str> = alpha.symbols().map(String::as_str).collect();
        assert_eq!(
            symbols,
            [
                "LUNAR_A_B_ALPHA",
                "LUNAR_A_B_ALPHA_Z",
                "LUNAR_A_B_ALPHA_A1",
                "LUNAR_A_B_ALPHA_M"
            ]
        );
        assert_eq!(options.get("enable").unwrap().symbol, "LUNAR_A_B");
    }

    #[test]
    fn a_written_symbol_fails_the_parse() {
        for text in [
            "[enable]\nsymbol = \"LUNAR_OLD\"\ntype = \"bool\"\n",
            // Even the derived name, and on any option.
            "[enable]\ntype = \"bool\"\n[names]\ntype = \"string\"\nsymbol = \"LUNAR_A_B_NAMES\"\n",
        ] {
            let (message, offset) = Options::parse("a/b", text).unwrap_err();
            assert!(message.contains(SYMBOL_KEY_REMOVED), "{message}");
            assert!(offset.is_some());
        }
    }

    #[test]
    fn oem_hooks_symbol_follows_the_enable_symbol() {
        let options = Options::parse(
            "sched/walt",
            "[enable]\ntype = \"tristate\"\n[oem_hooks]\ntype = \"bool\"\n",
        )
        .unwrap();
        assert_eq!(
            options.get("oem_hooks").unwrap().symbol,
            oem_hooks_symbol(&options.get("enable").unwrap().symbol)
        );
        assert_eq!(
            options.get("oem_hooks").unwrap().symbol,
            "LUNAR_SCHED_WALT_OEM_HOOKS"
        );
        // Without enable the key derives as any other.
        let options = Options::parse("a/b", "[oem_hooks]\ntype = \"bool\"\n").unwrap();
        assert_eq!(
            options.get("oem_hooks").unwrap().symbol,
            "LUNAR_A_B_OEM_HOOKS"
        );
    }

    #[test]
    fn references_and_expressions() {
        assert_eq!(
            parse_reference("enable"),
            Some(Reference::Key("enable", None))
        );
        assert_eq!(
            parse_reference("default_comp=zstd"),
            Some(Reference::Key("default_comp", Some("zstd")))
        );
        assert_eq!(
            parse_reference("ZRAM=y"),
            Some(Reference::Symbol("ZRAM", Some("y")))
        );
        for bad in ["", "Zram", "a b", "x=", "=y", "1X"] {
            assert_eq!(parse_reference(bad), None, "{bad}");
        }
        assert_eq!(
            expr_identifiers("(A || b_1) && !(C = \"x y\") && D!=y"),
            ["A", "b_1", "C", "D", "y"]
        );
    }

    #[test]
    fn defaults_are_single_values_or_lists() {
        let single = parse_default(&Value::Boolean(true)).unwrap();
        assert_eq!(single.len(), 1);
        assert!(single[0].condition.is_none());
        let list: Value = toml::from_str::<toml::Table>(
            "d = [{ value = \"a\", if = { all = [\"x\"] } }, { value = \"b\" }]",
        )
        .unwrap()["d"]
            .clone();
        let items = parse_default(&list).unwrap();
        assert_eq!(items[0].condition.as_ref().unwrap().all, ["x"]);
        assert!(items[1].condition.is_none());
        let bad: Value =
            toml::from_str::<toml::Table>("d = [{ value = 1, when = 2 }]").unwrap()["d"].clone();
        assert!(
            parse_default(&bad)
                .unwrap_err()
                .contains("unknown field `when`")
        );
    }
}
