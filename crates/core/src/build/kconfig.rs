// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Requested {
    pub symbol: String,
    pub value: Option<String>,
}

impl Requested {
    pub fn expected(&self) -> String {
        match &self.value {
            Some(value) => value.clone(),
            None => "is not set".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Assertion {
    pub symbol: String,
    pub expected: String,
    pub actual: String,
    pub ok: bool,
}

pub fn parse_line(line: &str) -> Option<Requested> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix("# ") {
        let symbol = rest.strip_suffix(" is not set")?;
        return is_symbol(symbol).then(|| Requested {
            symbol: symbol.to_string(),
            value: None,
        });
    }
    let (symbol, value) = line.split_once('=')?;
    if !is_symbol(symbol) {
        return None;
    }
    let value = value.trim();
    Some(Requested {
        symbol: symbol.to_string(),
        value: (value != "n").then(|| value.to_string()),
    })
}

fn is_symbol(value: &str) -> bool {
    value.starts_with("CONFIG_")
        && value.len() > "CONFIG_".len()
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn parse_fragment(text: &str) -> Vec<Requested> {
    text.lines().filter_map(parse_line).collect()
}

pub fn parse_config(text: &str) -> BTreeMap<String, Option<String>> {
    parse_fragment(text)
        .into_iter()
        .map(|r| (r.symbol, r.value))
        .collect()
}

/// The final request per symbol, shared by planning and final `.config`
/// assertions. Later fragments and later lines override earlier requests.
pub fn last_requested(requested: &[Requested]) -> BTreeMap<&str, &Requested> {
    requested.iter().map(|r| (r.symbol.as_str(), r)).collect()
}

pub fn assert_requested(requested: &[Requested], config: &str) -> Vec<Assertion> {
    let actual = parse_config(config);
    let last = last_requested(requested);
    last.values()
        .map(|request| {
            let found = actual.get(&request.symbol).cloned().unwrap_or(None);
            Assertion {
                symbol: request.symbol.clone(),
                expected: request.expected(),
                actual: match &found {
                    Some(value) => value.clone(),
                    None => "is not set".to_string(),
                },
                ok: found == request.value,
            }
        })
        .collect()
}

/// Whether the final `.config` lost the `CONFIG_RUST=y` of the defconfig
/// while no fragment asked for another value: Kconfig turns Rust off without
/// a word when `scripts/rust_is_available.sh` finds rustc, bindgen or
/// libclang unusable (too old, or not matching each other).
pub fn rust_dropped(requested: &[Requested], defconfig: &str, config: &str) -> bool {
    const RUST: &str = "CONFIG_RUST";
    !requested.iter().any(|r| r.symbol == RUST)
        && parse_config(defconfig)
            .get(RUST)
            .cloned()
            .flatten()
            .as_deref()
            == Some("y")
        && parse_config(config).get(RUST).cloned().flatten().as_deref() != Some("y")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fragment_lines() {
        let fragment = "# comment\nCONFIG_A=y\nCONFIG_B=\"-x\"\n# CONFIG_C is not set\nCONFIG_D=n\nnot a line\n";
        let parsed = parse_fragment(fragment);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].value.as_deref(), Some("y"));
        assert_eq!(parsed[1].value.as_deref(), Some("\"-x\""));
        assert_eq!(parsed[2].value, None);
        assert_eq!(parsed[3].value, None);
    }

    #[test]
    fn assertions_compare_with_the_final_config() {
        let requested = parse_fragment(
            "CONFIG_LOCALVERSION=\"-android14-11-lunar-2026.10.1\"\nCONFIG_LOCALVERSION_AUTO=n\nCONFIG_FOO=y\nCONFIG_GONE=y\nCONFIG_BAR=y\nCONFIG_BAR=m\n",
        );
        let config = "CONFIG_LOCALVERSION=\"-android14-11-lunar-2026.10.1\"\n# CONFIG_LOCALVERSION_AUTO is not set\nCONFIG_FOO=m\nCONFIG_BAR=m\n";
        let results = assert_requested(&requested, config);
        let failed: Vec<&str> = results
            .iter()
            .filter(|a| !a.ok)
            .map(|a| a.symbol.as_str())
            .collect();
        assert_eq!(failed, ["CONFIG_FOO", "CONFIG_GONE"]);
        assert_eq!(results.len(), 5);
        let gone = results.iter().find(|a| a.symbol == "CONFIG_GONE").unwrap();
        assert_eq!(gone.actual, "is not set");
    }

    #[test]
    fn a_silently_dropped_rust_is_noticed() {
        let defconfig = "CONFIG_RUST=y\nCONFIG_A=y\n";
        assert!(rust_dropped(&[], defconfig, "# CONFIG_RUST is not set\n"));
        assert!(rust_dropped(&[], defconfig, "CONFIG_A=y\n"));
        assert!(!rust_dropped(&[], defconfig, "CONFIG_RUST=y\n"));
        assert!(
            !rust_dropped(&[], "CONFIG_A=y\n", "CONFIG_A=y\n"),
            "a defconfig without Rust"
        );
        let off = parse_fragment("# CONFIG_RUST is not set\n");
        assert!(
            !rust_dropped(&off, defconfig, "# CONFIG_RUST is not set\n"),
            "a fragment turned it off on purpose"
        );
    }
}
