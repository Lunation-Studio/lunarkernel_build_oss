// SPDX-License-Identifier: Apache-2.0
//! The Rust runtime: the feature whose `[provides] rust_runtime` declares
//! the lunar crates, the vendor plugin that reads Rust sources (its `scan`
//! hook), and the configured names for bindgen, legacy lookup and extension layout.
//!
//! [`of`] finds the provider of an index and checks the declaration:
//! the values reach Kbuild and bindgen command lines, so one that breaks
//! the character rules is `config.invalid`. [`index_problems`] reports
//! what the vendor tree gets wrong around it (`E-PROV`).

use std::collections::BTreeMap;

use crate::build::capability::Capability;
use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{self, VendorIndex};
use crate::build::manifest::manifest::{Provides, RustRuntime};
use crate::build::problem::{Problem, codes};
use crate::infra::error::{ConfigError, location};

/// What `[provides] rust_markers` turned into, for its `E-PROV` message.
pub const RUST_MARKERS_GONE: &str = "[provides] rust_markers is no longer read: declare rust_runtime (docs/en/reference/features.md)";

/// The Rust runtime of a vendor index: its provider and what the provider
/// declares, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    /// The ID of the feature that provides the runtime.
    pub feature: String,
    /// The vendor of that feature.
    pub vendor: String,
    /// What its `[provides] rust_runtime` declares.
    pub declared: RustRuntime,
}

impl Runtime {
    /// The name of the vendor plugin that answers `scan`.
    pub fn plugin(&self) -> &str {
        &self.declared.plugin
    }

    /// The runtime's crates, the crate of its C types first.
    pub fn crates(&self) -> &[String] {
        &self.declared.crates
    }

    /// The runtime's first crate, the one features name it by.
    pub fn crate_name(&self) -> &str {
        &self.declared.crates[0]
    }

    /// Whether `feature` is the provider: the feature whose sources may
    /// use what only the runtime itself may (the generated bindgen
    /// includes, its own macros without a path).
    pub fn is_provider(&self, feature: &str) -> bool {
        self.feature == feature
    }

    /// The scan context's view of the runtime.
    pub fn scan_runtime(&self) -> lunar_plugin_api::scan::ScanRuntime {
        lunar_plugin_api::scan::ScanRuntime {
            feature: self.feature.clone(),
            crates: self.declared.crates.clone(),
        }
    }
}

/// How a message names the item `item` of the Rust runtime whose first
/// crate is `krate` (a macro with its `!`, an attribute): its path through
/// that crate, or `item` alone without a runtime.
pub fn item(krate: Option<&str>, item: &str) -> String {
    match krate {
        Some(krate) => format!("{krate}::{item}"),
        None => item.to_string(),
    }
}

/// How a message names the Rust runtime whose first crate is `krate`:
/// `the <krate> crate`, or `the Rust runtime` without one.
pub fn crate_text(krate: Option<&str>) -> String {
    match krate {
        Some(krate) => format!("the {krate} crate"),
        None => "the Rust runtime".to_string(),
    }
}

/// The Rust runtime of `index`: `None` without a provider; `E-PROV` with
/// more than one; `config.invalid` when what the provider declares breaks
/// the rules of [`problems`].
pub fn of(index: &VendorIndex) -> Result<Option<Runtime>, ConfigError> {
    let Some(feature) = index::provider(index, Capability::RustRuntime)? else {
        return Ok(None);
    };
    let file = feature.file(MANIFEST_FILE);
    let declared =
        declared(feature.texts.get(MANIFEST_FILE).map(String::as_str)).ok_or_else(|| {
            ConfigError::new(format!(
                "{file}: [provides] rust_runtime of {} cannot be read",
                feature.id
            ))
        })?;
    let found = problems(&declared);
    if !found.is_empty() {
        let lines = found
            .into_iter()
            .map(|problem| {
                format!(
                    "{file}: [provides] rust_runtime of {}: {problem}",
                    feature.id
                )
            })
            .collect();
        return Err(ConfigError::many(lines)
            .with_at(location(&file, None, Some("provides.rust_runtime")))
            .with_hint("fix the values the problems name in the provider's manifest.toml; they reach Kbuild and bindgen command lines (docs/en/reference/features.md)"));
    }
    Ok(Some(Runtime {
        feature: feature.id.clone(),
        vendor: index.vendor_of(&feature.id).to_string(),
        declared,
    }))
}

/// Checks that `runtime` of `index` comes from lunar's repository: a Rust
/// runtime that another repository with features provides is not
/// supported (`vendor.not_supported`), as the runtime's plugin, its
/// lock row and the scan records belong to lunar's repository.
pub fn from_lunar(index: &VendorIndex, runtime: &Runtime) -> Result<(), ConfigError> {
    if index.is_main_repository(&runtime.vendor) {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "{} of repository {} provides rust_runtime; a Rust runtime provided by a repository with features other than lunar's is not supported",
        runtime.feature,
        index.repository_of(&runtime.feature)
    ))
    .with_code("vendor.not_supported")
    .with_hint("provide the Rust runtime from lunar's repository; the features of the other repositories use it by requiring its vendor")
    .with_next("lunar vendor show"))
}

/// `[provides] rust_runtime` of the manifest text `text`, unchecked.
fn declared(text: Option<&str>) -> Option<RustRuntime> {
    let raw: toml::Value = toml::from_str(text?).ok()?;
    let provides: Provides = raw.get("provides")?.clone().try_into().ok()?;
    provides.rust_runtime
}

/// A Rust identifier as a crate name: ASCII letters, digits and `_`, not
/// starting with a digit, and not `_` alone.
fn is_rust_ident(value: &str) -> bool {
    is_c_ident(value) && value != "_"
}

/// A C identifier: ASCII letters, digits and `_`, not starting with a
/// digit.
fn is_c_ident(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// A relative path of `[A-Za-z0-9_.-]+` parts, none of them `.` or with
/// `..`, ending in `.rs`.
fn is_layout_path(value: &str) -> bool {
    value.ends_with(".rs")
        && value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && !part.contains("..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
}

/// What breaks the rules in `declared`, one line each.
pub fn problems(declared: &RustRuntime) -> Vec<String> {
    let mut out = Vec::new();
    if !crate::plugin::discover::valid_name(&declared.plugin) {
        out.push(format!(
            "plugin {:?} must be a plugin name (^[a-z0-9][a-z0-9-]{{0,62}}$)",
            declared.plugin
        ));
    }
    if declared.crates.is_empty() {
        out.push("crates must name at least one crate".to_string());
    }
    for (i, name) in declared.crates.iter().enumerate() {
        if !is_rust_ident(name) {
            out.push(format!(
                "crates: {name:?} must be a Rust identifier (^[A-Za-z_][A-Za-z0-9_]*$, not _)"
            ));
        } else if declared.crates[..i].contains(name) {
            out.push(format!("crates lists {name} more than once"));
        }
    }
    let prefix = &declared.ctypes_prefix;
    let segments: Vec<&str> = prefix
        .strip_prefix("::")
        .unwrap_or(prefix)
        .split("::")
        .collect();
    if !segments.iter().all(|s| is_rust_ident(s)) {
        out.push(format!(
            "ctypes_prefix {prefix:?} must be Rust identifiers joined by ::, with an optional leading ::"
        ));
    } else if declared.crates.first().map(String::as_str) != Some(segments[0]) {
        out.push(format!(
            "ctypes_prefix {prefix:?} must start with the first of crates ({})",
            declared.crates.first().map_or("none", String::as_str)
        ));
    }
    if !is_c_ident(&declared.legacy_lookup) {
        out.push(format!(
            "legacy_lookup {:?} must be a C identifier",
            declared.legacy_lookup
        ));
    }
    if !crate::config::is_feature_id(&declared.ext_feature) {
        out.push(format!(
            "ext_feature {:?} must be a feature ID",
            declared.ext_feature
        ));
    }
    if !is_layout_path(&declared.ext_layout) {
        out.push(format!(
            "ext_layout {:?} must be a relative path of [A-Za-z0-9_.-] parts without .. that ends in .rs",
            declared.ext_layout
        ));
    }
    out
}

/// A plugin's name and hooks, all of its plugin.toml the checks read.
#[derive(serde::Deserialize)]
struct PluginHooks {
    #[serde(default)]
    name: String,
    #[serde(default)]
    hooks: Vec<String>,
}

/// The `E-PROV` problems of the Rust runtime in `index`, whose vendors'
/// plugin.toml files `plugin_texts` holds by path: a feature that still
/// declares `rust_markers`; a vendor plugin that answers `scan`,
/// `generate` or `inspect` but is not the plugin that the provider names,
/// declared by the provider's vendor;
/// a provider whose vendor declares no such plugin whose hooks list
/// `scan`, `generate` and `inspect`. Only the first stops
/// a build of its feature; the scan runner refuses the others.
pub fn index_problems(
    index: &VendorIndex,
    plugin_texts: &BTreeMap<String, Vec<u8>>,
) -> Vec<Problem> {
    let mut out = Vec::new();
    for feature in index.features.values() {
        let Some(text) = feature.texts.get(MANIFEST_FILE) else {
            continue;
        };
        let markers = toml::from_str::<toml::Value>(text)
            .ok()
            .and_then(|raw| raw.get("provides")?.get("rust_markers").cloned());
        if markers.is_some() {
            out.push(Problem::new(
                codes::E_PROV,
                Some(&feature.id),
                feature.file(MANIFEST_FILE),
                RUST_MARKERS_GONE.to_string(),
            ));
        }
    }
    // With two providers the index already has its problem.
    let provider = index::provider(index, Capability::RustRuntime)
        .ok()
        .flatten()
        .and_then(|feature| {
            let declared = declared(feature.texts.get(MANIFEST_FILE).map(String::as_str))?;
            Some((feature, index.vendor_of(&feature.id).to_string(), declared))
        });
    let mut declared_by_provider = false;
    for (owner, path) in crate::build::vendor_manifest::plugin_dirs(&index.vendors) {
        let file = format!("{path}/{}", crate::plugin::MANIFEST_FILE);
        let Some(parsed) = plugin_texts
            .get(&file)
            .and_then(|bytes| toml::from_str::<PluginHooks>(&String::from_utf8_lossy(bytes)).ok())
        else {
            continue;
        };
        let name = path.rsplit('/').next().unwrap_or(path);
        let scan = parsed.hooks.iter().any(|h| h == "scan");
        let generate = parsed.hooks.iter().any(|h| h == "generate");
        let inspect = parsed.hooks.iter().any(|h| h == "inspect");
        let named = provider.as_ref().is_some_and(|(_, vendor, declared)| {
            declared.plugin == name && declared.plugin == parsed.name && owner.id() == vendor
        });
        if named {
            declared_by_provider |= scan && generate && inspect;
        } else if scan || generate || inspect {
            let named: Vec<&str> = [("scan", scan), ("generate", generate), ("inspect", inspect)]
                .into_iter()
                .filter_map(|(stage, set)| set.then_some(stage))
                .collect();
            let stages = match named.as_slice() {
                [one] => one.to_string(),
                [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
                [] => unreachable!("one stage is set"),
            };
            let why = match &provider {
                Some((feature, vendor, declared)) => format!(
                    "the provider {} (vendor {vendor}) names plugin {}",
                    feature.id, declared.plugin
                ),
                None => "no feature provides rust_runtime".to_string(),
            };
            out.push(Problem::new(
                codes::E_PROV,
                None,
                owner.file(),
                format!(
                    "plugin {name} ({path}) of vendor {} answers {stages}, but only the plugin that [provides] rust_runtime names, declared by the provider's vendor, may: {why}",
                    owner.id()
                ),
            ));
        }
    }
    if let Some((feature, vendor, declared)) = &provider
        && !declared_by_provider
    {
        out.push(Problem::new(
            codes::E_PROV,
            None,
            feature.file(MANIFEST_FILE),
            format!(
                "{} provides rust_runtime with plugin {}, but vendor {vendor} declares no plugin of that name whose hooks list scan, generate and inspect",
                feature.id, declared.plugin
            ),
        ));
    }
    out
}

/// The runtime that the vendor tree of lunar declares: `rust/lunar` of
/// vendor `lunar`, for the tests of what reads it.
#[cfg(test)]
pub(crate) fn lunar() -> Runtime {
    Runtime {
        feature: "rust/lunar".to_string(),
        vendor: "lunar".to_string(),
        declared: RustRuntime {
            plugin: "lunar-rust".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
            ctypes_prefix: "::lunar::ffi".to_string(),
            legacy_lookup: "lunar_symbol_get_legacy".to_string(),
            ext_feature: "core/ext".to_string(),
            ext_layout: "core/ext_layout.rs".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> RustRuntime {
        lunar().declared
    }

    fn checked(change: impl FnOnce(&mut RustRuntime)) -> Vec<String> {
        let mut declared = runtime();
        change(&mut declared);
        problems(&declared)
    }

    #[test]
    fn the_declared_runtime_follows_the_character_rules() {
        assert_eq!(checked(|_| {}), Vec::<String>::new());
        assert_eq!(
            checked(|r| r.ctypes_prefix = "lunar::ffi".to_string()),
            Vec::<String>::new()
        );
        assert_eq!(
            checked(|r| r.ctypes_prefix = "lunar".to_string()),
            Vec::<String>::new()
        );
        type Change = fn(&mut RustRuntime);
        let bad: [(Change, &str); 15] = [
            (|r| r.plugin = "Lunar".to_string(), "plugin \"Lunar\""),
            (|r| r.crates.clear(), "crates must name at least one crate"),
            (
                |r| r.crates.push("lunar".to_string()),
                "crates lists lunar more than once",
            ),
            (
                |r| r.crates[1] = "_".to_string(),
                "crates: \"_\" must be a Rust identifier",
            ),
            (
                |r| r.crates[1] = "lunar-core".to_string(),
                "crates: \"lunar-core\"",
            ),
            (|r| r.crates[1] = "1x".to_string(), "crates: \"1x\""),
            (
                |r| r.ctypes_prefix = "::lunar_core::ffi".to_string(),
                "must start with the first of crates (lunar)",
            ),
            (
                |r| r.ctypes_prefix = "::lunar::ffi;".to_string(),
                "ctypes_prefix \"::lunar::ffi;\"",
            ),
            (
                |r| r.ctypes_prefix = "::::lunar".to_string(),
                "joined by ::",
            ),
            (|r| r.ctypes_prefix = "lunar::".to_string(), "joined by ::"),
            (
                |r| r.legacy_lookup = "lunar get".to_string(),
                "legacy_lookup \"lunar get\"",
            ),
            (
                |r| r.ext_feature = "Core/Ext".to_string(),
                "ext_feature \"Core/Ext\" must be a feature ID",
            ),
            (
                |r| r.ext_layout = "core/../ext_layout.rs".to_string(),
                "ext_layout",
            ),
            (
                |r| r.ext_layout = "/core/ext_layout.rs".to_string(),
                "ext_layout",
            ),
            (
                |r| r.ext_layout = "core/ext layout.rs".to_string(),
                "ext_layout",
            ),
        ];
        for (change, expected) in bad {
            let found = checked(change);
            assert!(
                found.first().is_some_and(|first| first.contains(expected)),
                "{expected}: {found:?}"
            );
        }
        for layout in [
            "core/ext_layout.h",
            "core/./x.rs",
            "core//x.rs",
            "x..rs",
            "a/$x.rs",
        ] {
            assert_eq!(
                checked(|r| r.ext_layout = layout.to_string()).len(),
                1,
                "{layout}"
            );
        }
    }

    const PROVIDES: &str = "[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n";

    /// A vendor tree with the feature `rust/lunar` (`provides` in its
    /// manifest) and the plugins `plugins` (name, hooks).
    fn tree(name: &str, provides: &str, plugins: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/rust-runtime")
            .join(name);
        let _ = std::fs::remove_dir_all(&root);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let list: Vec<String> = plugins
            .iter()
            .map(|(name, _)| format!("\"plugins/{name}\""))
            .collect();
        write(
            "vendor.toml",
            &format!(
                "schema = 1\nid = \"lunar\"\nname = \"lunar\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nplugins = [{}]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
                list.join(", ")
            ),
        );
        for (name, hooks) in plugins {
            write(
                &format!("plugins/{name}/plugin.toml"),
                &format!(
                    "name = \"{name}\"\nschema = 1\nversion = \"1\"\nhooks = {hooks}\n\n[entry]\nexec = [\"run.py\"]\n"
                ),
            );
        }
        write(
            "rust/lunar/manifest.toml",
            &format!(
                "name = \"lunar\"\n{provides}\n[origin]\nkind = \"original\"\n\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n"
            ),
        );
        write("rust/lunar/config.toml", "[enable]\n");
        write("rust/lunar/build.toml", "");
        write("rust/lunar/README.md", "# Fixture\n\nA fixture.\n");
        write(
            "rust/lunar/lunar.c",
            "// SPDX-License-Identifier: GPL-2.0\n",
        );
        root
    }

    fn runtime_problems(index: &VendorIndex) -> Vec<String> {
        index
            .problems
            .iter()
            .filter(|p| p.code == codes::E_PROV)
            .map(|p| p.message.clone())
            .collect()
    }

    fn commit_all(root: &std::path::Path) -> String {
        let tmp = std::env::temp_dir();
        let git = |args: &[&str]| crate::infra::git::run_in(&tmp, root, args).unwrap();
        git(&["init", "-q"]);
        git(&["add", "--all"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "tree",
        ]);
        git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    #[test]
    fn only_the_plugin_the_provider_names_answers_scan_or_generate() {
        let root = tree(
            "named",
            PROVIDES,
            &[("lunar-rust", "[\"scan\", \"generate\", \"inspect\"]")],
        );
        let index = VendorIndex::from_dir(&root).unwrap();
        assert_eq!(runtime_problems(&index), Vec::<String>::new());
        let runtime = of(&index).unwrap().unwrap();
        assert_eq!(
            (runtime.feature.as_str(), runtime.vendor.as_str()),
            ("rust/lunar", "lunar")
        );
        assert!(runtime.is_provider("rust/lunar") && !runtime.is_provider("core/x"));
        assert_eq!(runtime.scan_runtime().crates, ["lunar", "lunar_core"]);

        let root = tree(
            "other",
            PROVIDES,
            &[
                ("lunar-rust", "[\"scan\", \"generate\", \"inspect\"]"),
                ("other", "[\"plan\", \"scan\"]"),
            ],
        );
        let commit = commit_all(&root);
        for index in [
            VendorIndex::from_dir(&root).unwrap(),
            VendorIndex::from_commit(&std::env::temp_dir(), &root, &commit).unwrap(),
        ] {
            assert_eq!(
                runtime_problems(&index),
                [
                    "plugin other (plugins/other) of vendor lunar answers scan, but only the plugin that [provides] rust_runtime names, declared by the provider's vendor, may: the provider rust/lunar (vendor lunar) names plugin lunar-rust"
                ]
            );
        }

        // Any other vendor plugin that answers generate, with or without
        // scan, is refused the same way.
        for (name, hooks, stages) in [
            ("other-generate", "[\"plan\", \"generate\"]", "generate"),
            ("other-inspect", "[\"inspect\"]", "inspect"),
            (
                "other-all",
                "[\"scan\", \"generate\", \"inspect\"]",
                "scan, generate and inspect",
            ),
            (
                "other-both",
                "[\"scan\", \"generate\"]",
                "scan and generate",
            ),
        ] {
            let root = tree(
                name,
                PROVIDES,
                &[
                    ("lunar-rust", "[\"scan\", \"generate\", \"inspect\"]"),
                    ("other", hooks),
                ],
            );
            assert_eq!(
                runtime_problems(&VendorIndex::from_dir(&root).unwrap()),
                [format!(
                    "plugin other (plugins/other) of vendor lunar answers {stages}, but only the plugin that [provides] rust_runtime names, declared by the provider's vendor, may: the provider rust/lunar (vendor lunar) names plugin lunar-rust"
                )],
                "{name}"
            );
        }

        // The named plugin without the scan or the generate hook, or
        // missing.
        for (name, plugins) in [
            ("unhooked", &[("lunar-rust", "[\"plan\"]")][..]),
            ("scan-only", &[("lunar-rust", "[\"scan\"]")][..]),
            ("generate-only", &[("lunar-rust", "[\"generate\"]")][..]),
            (
                "no-inspect",
                &[("lunar-rust", "[\"scan\", \"generate\"]")][..],
            ),
            ("missing", &[][..]),
        ] {
            let index = VendorIndex::from_dir(&tree(name, PROVIDES, plugins)).unwrap();
            assert_eq!(
                runtime_problems(&index),
                [
                    "rust/lunar provides rust_runtime with plugin lunar-rust, but vendor lunar declares no plugin of that name whose hooks list scan, generate and inspect"
                ],
                "{name}"
            );
        }

        // No provider at all.
        let index =
            VendorIndex::from_dir(&tree("no-provider", "", &[("lunar-rust", "[\"scan\"]")]))
                .unwrap();
        assert!(of(&index).unwrap().is_none());
        assert_eq!(
            runtime_problems(&index),
            [
                "plugin lunar-rust (plugins/lunar-rust) of vendor lunar answers scan, but only the plugin that [provides] rust_runtime names, declared by the provider's vendor, may: no feature provides rust_runtime"
            ]
        );
    }
}
