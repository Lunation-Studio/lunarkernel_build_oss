// SPDX-License-Identifier: Apache-2.0
//! The judgments of the source checks on synthetic facts: a toy fact source
//! ([`toy`]) reads the sources the way a test needs (markers instead of
//! the plugin's parsers), and the judgments do the rest.
use std::fs;

use lunar_plugin_api::Stage;
use lunar_plugin_api::scan::{
    Fact, Failure, GateResult, MacroStyle, PathFile, PathSites, ScanContext, ScanFacts, ScanResult,
    StyleViolation, UnitResult, UnsafeFile, UnsafeSite, UnsafeSites,
};

use super::*;
use crate::allow::{Expiry, Kind};
use crate::build::index::vendor_path;
use crate::build::staged::StagedView;
use crate::config::LUNAR_VENDOR;
use crate::plugin::scan::StaticFacts;
use crate::plugin::{Origin, Plugin};

pub(crate) const FEATURE: &str = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";

pub(crate) const RUNTIME: &str = "[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n";

/// Where the vendor declares the scan plugin.
pub(crate) const PLUGIN: &str = "plugins/lunar-rust";

pub(crate) fn echo_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scan-plugins/lunar-rust-echo")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

pub(crate) fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Makes `root` the root vendor `lunar` that declares the scan plugin (a
/// copy of the echo fixture) and holds the runtime provider `rust/lunar`.
pub(crate) fn runtime_vendor(root: &Path) {
    write(
        root,
        "vendor.toml",
        &format!(
            "schema = 1\nid = \"lunar\"\nname = \"lunar\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nplugins = [\"{PLUGIN}\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
        ),
    );
    feature(root, "rust/lunar", &format!("{FEATURE}{RUNTIME}"));
    copy_dir(&echo_fixture(), &root.join(PLUGIN));
}

/// A feature `id` of the tree at `root` with the manifest `manifest`.
pub(crate) fn feature(root: &Path, id: &str, manifest: &str) {
    write(root, &format!("{id}/manifest.toml"), manifest);
    write(root, &format!("{id}/README.md"), "# F\n\nA scan fixture.\n");
}

/// A fresh vendor tree with the runtime and the features `ids`.
fn tree(name: &str, ids: &[&str]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lunar-kscan-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    runtime_vendor(&root);
    for id in ids {
        feature(&root, id, FEATURE);
    }
    root
}

/// The ident paths of `line`, each with a leading `::` dropped.
fn paths_of(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let starts = chars[i].is_alphabetic() || chars[i] == '_';
        let after_ident = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        if !starts || after_ident {
            i += 1;
            continue;
        }
        let mut j = i;
        loop {
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if j + 2 < chars.len()
                && chars[j] == ':'
                && chars[j + 1] == ':'
                && (chars[j + 2].is_alphabetic() || chars[j + 2] == '_')
            {
                j += 2;
            } else {
                break;
            }
        }
        out.push(chars[i..j].iter().collect());
        i = j;
    }
    out
}

/// `line` without a `//` comment and without string literals.
fn code(line: &str) -> String {
    let line = line.split("//").next().unwrap_or_default();
    let mut out = String::new();
    let mut quoted = false;
    for c in line.chars() {
        if c == '"' {
            quoted = !quoted;
        } else if !quoted {
            out.push(c);
        }
    }
    out
}

fn words(line: &str) -> Vec<String> {
    line.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn sites(text: &str, keep: impl Fn(&str, &str) -> bool) -> Vec<lunar_plugin_api::scan::Site> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let code = code(line);
        for path in paths_of(&code) {
            if keep(line, &path) {
                out.push(lunar_plugin_api::scan::Site {
                    line: i as u32 + 1,
                    path,
                });
            }
        }
    }
    out
}

/// The unsafe sites and undocumented blocks of `text`, the toy way.
fn unsafe_of(path: &str, text: &str) -> UnsafeFile {
    let lines: Vec<&str> = text.lines().collect();
    let mut file = UnsafeFile {
        path: path.to_string(),
        ..UnsafeFile::default()
    };
    for (i, line) in lines.iter().enumerate() {
        let code = code(line);
        let words = words(&code);
        for (w, word) in words.iter().enumerate() {
            let site = match word.as_str() {
                "unsafe" | "no_mangle" | "export_name" | "link_section" => true,
                "allow" | "expect" => code.contains("unsafe_code"),
                _ => false,
            };
            if site {
                file.sites.push(UnsafeSite {
                    line: i as u32 + 1,
                    token: word.clone(),
                });
            }
            let block = word == "unsafe"
                && (words.get(w + 1).is_some_and(|n| n == "impl")
                    || code
                        .split("unsafe")
                        .nth(1)
                        .is_some_and(|rest| rest.trim_start().starts_with('{')));
            if block {
                let documented = lines[..i]
                    .iter()
                    .rev()
                    .map(|l| l.trim())
                    .take_while(|l| l.starts_with("//") || l.starts_with("#["))
                    .any(|l| l.starts_with("//") && l.contains("SAFETY:"));
                if !documented {
                    file.undocumented.push(i as u32 + 1);
                }
            }
        }
    }
    file
}

fn kernel(path: &str) -> bool {
    path.starts_with("kernel::") || path == "kernel"
}

/// What the toy plugin answers for one unit of `context`: facts read from
/// the sources with simple rules, and findings from markers (`RULE_BREAK`
/// stops the unsafe count, `STYLE_VIOLATION`, `ORDER_FINDING`; a file
/// named `lunar_*` is a prefix finding).
fn toy_unit(context: &ScanContext, unit: &lunar_plugin_api::scan::ScanUnit) -> UnitResult {
    let provider = unit.id == context.runtime.feature;
    let real = Path::new(&unit.real);
    let rust: Vec<(String, String)> = unit
        .files
        .iter()
        .filter(|f| Path::new(f).extension().is_some_and(|e| e == "rs"))
        .filter(|f| !unit.unread.contains(f))
        .map(|f| {
            let bytes = fs::read(real.join(f)).unwrap();
            (f.clone(), String::from_utf8_lossy(&bytes).into_owned())
        })
        .collect();
    let mut unsafe_findings = Vec::new();
    let mut unsafe_files = Vec::new();
    let mut stopped = None;
    for (path, text) in &rust {
        if let Some(at) = text.lines().position(|l| l.contains("RULE_BREAK")) {
            unsafe_findings.push(Finding {
                code: "E-RUST".to_string(),
                file: Some(path.clone()),
                line: None,
                message: format!(
                    "{}:{}: a broken source rule",
                    real.join(path).display(),
                    at + 1
                ),
            });
            stopped = Some(path.clone());
            unsafe_files.clear();
            break;
        }
        unsafe_files.push(unsafe_of(path, text));
    }
    let violations = rust
        .iter()
        .filter_map(|(path, text)| {
            let at = text.lines().position(|l| l.contains("STYLE_VIOLATION"))?;
            Some(StyleViolation {
                path: path.clone(),
                line: at as u32 + 1,
                message: "a style violation".to_string(),
            })
        })
        .collect();
    let path_fact = |keep: &dyn Fn(&str, &str) -> bool| {
        Some(Fact::Complete {
            value: PathSites {
                files: rust
                    .iter()
                    .map(|(path, text)| PathFile {
                        path: path.clone(),
                        sites: sites(text, keep),
                    })
                    .collect(),
            },
        })
    };
    let core_ffi = |_: &str, p: &str| p.starts_with("core::ffi::c_");
    let mut ffi_findings = Vec::new();
    for (path, text) in &rust {
        let found = sites(text, core_ffi);
        if let Some(first) = found.first() {
            let instead = if provider {
                "crate::ffi or crate::prelude"
            } else {
                "lunar::ffi or lunar::prelude"
            };
            ffi_findings.push(Finding {
                code: "W-CORE-FFI".to_string(),
                file: Some(path.clone()),
                line: Some(first.line),
                message: format!(
                    "{path}: {} C type path(s) from Rust's core::ffi, whose c_long and c_ulong are not the kernel's; name them through {instead}: {}",
                    found.len(),
                    describe_all(&found)
                ),
            });
        }
    }
    let order: Vec<Finding> = if provider {
        Vec::new()
    } else {
        rust.iter()
            .filter(|(path, _)| !path.ends_with("ffi_bindings.rs"))
            .filter_map(|(path, text)| {
                let at = text.lines().position(|l| l.contains("ORDER_FINDING"))?;
                Some(Finding {
                    code: "W-RUST-ORDER".to_string(),
                    file: Some(path.clone()),
                    line: Some(at as u32 + 1),
                    message: format!("{path}: an item out of order"),
                })
            })
            .collect()
    };
    let prefix: Vec<Finding> = unit
        .files
        .iter()
        .filter_map(|path| {
            let name = Path::new(path).file_name()?.to_str()?;
            name.starts_with("lunar_").then(|| Finding {
                code: "W-LUNAR-PREFIX".to_string(),
                file: Some(path.clone()),
                line: None,
                message: format!("{path}: file name {name} starts with lunar_; drop the prefix"),
            })
        })
        .collect();
    let gates = context
        .gates
        .iter()
        .map(|gate| GateResult {
            gate: gate.clone(),
            findings: match gate.as_str() {
                UNSAFE_GATE => unsafe_findings.clone(),
                KERNEL_IMPORTS_GATE => ffi_findings.clone(),
                RUST_ORDER_GATE => order.clone(),
                LUNAR_PREFIX_GATE => prefix.clone(),
                _ => Vec::new(),
            },
            failure: None,
        })
        .collect();
    UnitResult {
        id: unit.id.clone(),
        gates,
        facts: ScanFacts {
            unsafe_sites: Some(Fact::Complete {
                value: UnsafeSites {
                    files: unsafe_files,
                    stopped,
                },
            }),
            macro_style: Some(Fact::Complete {
                value: MacroStyle { violations },
            }),
            raw_sites: path_fact(&|_, p| {
                p.starts_with("lunar::raw") || p.starts_with("lunar::bindings")
            }),
            kernel_paths: path_fact(&|_, p| kernel(p)),
            public_kernel_paths: path_fact(&|line, p| {
                line.trim_start().starts_with("pub ") && kernel(p)
            }),
            unstable_paths: path_fact(&|_, p| p.starts_with("lunar::unstable")),
            core_ffi_paths: path_fact(&core_ffi),
            ..crate::build::facts::recorded::of_unit(unit, provider, &context.runtime.crates)
        },
    }
}

/// The toy plugin's answer to `context`.
pub(crate) fn toy_answer(context: &ScanContext) -> ScanResult {
    ScanResult {
        schema_version: lunar_plugin_api::scan::SCAN_SCHEMA_VERSION,
        units: context.units.iter().map(|u| toy_unit(context, u)).collect(),
    }
}

/// The echo fixture as the plugin of vendor `lunar` in the tree at `root`:
/// the tree's copy, else a copy of the fixture beside the tree.
fn toy_plugin(root: &Path) -> Plugin {
    let mut dir = root.join(PLUGIN);
    if !dir.is_dir() {
        // A copy under the plugin's own name, outside the tree.
        dir = root.with_extension("toy").join("lunar-rust");
        let _ = fs::remove_dir_all(&dir);
        copy_dir(&echo_fixture(), &dir);
    }
    let text = fs::read_to_string(dir.join(crate::plugin::MANIFEST_FILE)).unwrap();
    crate::plugin::discover::parse(
        &dir,
        text,
        Origin::Vendor {
            id: LUNAR_VENDOR.to_string(),
            owner: "lunar".to_string(),
            url: "https://example.com/v.git".to_string(),
            path: PLUGIN.to_string(),
            commit: String::new(),
        },
    )
    .unwrap()
}

/// The scan of the features `ids` of the tree at `root`, answered by the
/// toy plugin and then changed by `edit`.
pub(crate) fn toy_with(
    root: &Path,
    ids: &[&str],
    view: ScanView,
    edit: &dyn Fn(&ScanContext, &mut ScanResult),
) -> Result<Scanned> {
    let index = VendorIndex::from_dir(root)?;
    let units = Units::of(&index, ids.iter().copied())?;
    let plugin = toy_plugin(root);
    let gates = plugin
        .manifest
        .gates
        .as_ref()
        .map(|g| g.of(Stage::Scan).to_vec())
        .unwrap_or_default();
    let home = Home::new(root.with_extension("home"));
    let source = StaticFacts {
        home,
        plugin,
        gates,
        runtime: units
            .runtime
            .as_ref()
            .map(Runtime::scan_runtime)
            .unwrap_or_default(),
        protected: index
            .vendors
            .iter()
            .map(|v| vendor_path(v, crate::allow::ALLOW_DIR))
            .collect(),
        answer: |context: &ScanContext| {
            let mut result = toy_answer(context);
            edit(context, &mut result);
            result
        },
    };
    Scanned::new(root, view, units, Some(&source))
}

/// The fact source of the toy plugin.
type ToyFacts = StaticFacts<fn(&ScanContext) -> ScanResult>;

/// Attaches to the features of `index`, the tree at `root`, the facts of
/// a full scan by the toy plugin.
pub(crate) fn attach_toy(root: &Path, index: &mut VendorIndex) {
    let source = |index: &VendorIndex| -> Result<ToyFacts> {
        let plugin = toy_plugin(root);
        let gates = plugin
            .manifest
            .gates
            .as_ref()
            .map(|g| g.of(Stage::Scan).to_vec())
            .unwrap_or_default();
        let runtime = crate::build::rust_runtime::of(index)?
            .as_ref()
            .map(Runtime::scan_runtime)
            .unwrap_or_default();
        Ok(StaticFacts {
            home: Home::new(root.with_extension("home")),
            plugin,
            gates,
            runtime,
            protected: index
                .vendors
                .iter()
                .map(|v| vendor_path(v, crate::allow::ALLOW_DIR))
                .collect(),
            answer: toy_answer,
        })
    };
    crate::build::facts::attach_with(index, None, &source).unwrap();
}

/// [`toy_with`] without changes, in the view of a check command.
pub(crate) fn toy(root: &Path, ids: &[&str]) -> Result<Scanned> {
    toy_with(root, ids, ScanView::Full, &|_, _| {})
}

/// The `unsafe` budget entry of `feature` with `items`.
fn budget(feature: &str, items: &[(&str, u64)]) -> Entry {
    Entry {
        kind: Kind::Budget,
        check: UNSAFE.to_string(),
        scope: feature.to_string(),
        item: None,
        reason: "test fixture".to_string(),
        expires: Expiry::Never,
        permanent_reason: Some("test fixture".to_string()),
        reviewed: None,
        value: None,
        items: items
            .iter()
            .map(|(name, count)| (name.to_string(), *count))
            .collect(),
        pins: None,
        vendor: Some("lunar".to_string()),
        file: "allow/unsafe.toml".to_string(),
        line: Some(3),
        standard_reasons: Default::default(),
    }
}

fn entry(check: &str, scope: &str, item: Option<&str>, items: &[(&str, u64)]) -> Entry {
    Entry {
        kind: if items.is_empty() {
            Kind::Allow
        } else {
            Kind::Budget
        },
        check: check.to_string(),
        file: "allow/kernel-imports.toml".to_string(),
        item: item.map(str::to_string),
        ..budget(scope, items)
    }
}

/// The unsafe problems of `id` as `<code> <file> <message>` lines.
fn unsafe_lines(scanned: &Scanned, id: &str, items: Option<&[(&str, u64)]>) -> String {
    let entry = items.map(|items| budget(id, items));
    lines(&scanned.unsafe_scan(id, entry.as_ref()).unwrap().problems)
}

fn lines(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(|p| format!("{} {} {}\n", p.code, p.file, p.message))
        .collect()
}

#[test]
fn counts_are_judged_against_the_budget_both_ways() {
    let root = tree("budget", &["core/a"]);
    write(
        &root,
        "core/a/lib.rs",
        "pub unsafe fn raw() {}\nfn safe() {}\n",
    );
    let scanned = toy(&root, &["core/a"]).unwrap();
    // No entry: budget 0.
    let found = unsafe_lines(&scanned, "core/a", None);
    assert!(
        found.starts_with("E-BUDGET core/a/lib.rs lib.rs: unsafe source count 1 exceeds the budget 0; the feature has no unsafe budget entry"),
        "{found}"
    );
    assert!(
        found.contains(": 1: unsafe; run \"lunar vendor bless\""),
        "{found}"
    );
    // The budget that is the count.
    assert_eq!(unsafe_lines(&scanned, "core/a", Some(&[("lib.rs", 1)])), "");
    // Above the count: the budget is the count.
    let found = unsafe_lines(&scanned, "core/a", Some(&[("lib.rs", 2)]));
    assert_eq!(
        found,
        "E-BUDGET allow/unsafe.toml lib.rs: unsafe source count 1 is below the budget 2; the budget is the count: run \"lunar vendor bless\" and review the diff\n"
    );
    // A file that is not listed has budget 0.
    let found = unsafe_lines(&scanned, "core/a", Some(&[("other.rs", 1)]));
    assert!(
        found.contains("the file is not in the feature's unsafe budget"),
        "{found}"
    );
    let scan = scanned.unsafe_scan("core/a", None).unwrap();
    assert!(scan.complete);
    assert_eq!(scan.counts.get("lib.rs"), Some(&1));
    assert_eq!(scan.notes.last().unwrap(), "core/a: unsafe source total 1");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ffi_files_have_independent_budgets_and_must_all_be_listed() {
    let root = tree("ffi", &["core/f"]);
    write(&root, "core/f/main.rs", "#![deny(unsafe_code)]\nmod ffi;\n");
    write(&root, "core/f/ffi/mod.rs", "#![allow(unsafe_code)]\n");
    write(&root, "core/f/ffi/hooks.rs", "unsafe fn hook() {}\n");
    write(&root, "core/f/outside.rs", "unsafe fn outside() {}\n");
    let scanned = toy(&root, &["core/f"]).unwrap();
    let found = unsafe_lines(&scanned, "core/f", Some(&[("ffi/mod.rs", 1)]));
    assert!(
        found.contains("ffi/hooks.rs is in the FFI boundary ffi/ but not in the unsafe budget"),
        "{found}"
    );
    assert!(
        found.contains("unsafe outside an FFI boundary (an ffi/ directory that holds a mod.rs): outside.rs: 1: unsafe"),
        "{found}"
    );
    let scan = scanned.unsafe_scan("core/f", None).unwrap();
    assert_eq!(scan.ffi, ["ffi"]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_budget_key_in_an_ffi_directory_without_mod_rs_is_an_error() {
    let root = tree("ffi-key", &["core/g"]);
    write(&root, "core/g/ffi/f.rs", "fn f() {}\n");
    let scanned = toy(&root, &["core/g"]).unwrap();
    let found = unsafe_lines(&scanned, "core/g", Some(&[("ffi/f.rs", 1)]));
    assert!(
        found.starts_with("E-RUST allow/unsafe.toml the unsafe budget lists ffi/f.rs, which is in an ffi/ directory without a mod.rs"),
        "{found}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn undocumented_sites_always_fail() {
    let root = tree("undocumented", &["core/u"]);
    write(
        &root,
        "core/u/lib.rs",
        "fn f() {\n    unsafe {}\n    // SAFETY: the fixture\n    unsafe {}\n}\n",
    );
    let scanned = toy(&root, &["core/u"]).unwrap();
    let problems = scanned
        .unsafe_scan("core/u", Some(&budget("core/u", &[("lib.rs", 2)])))
        .unwrap()
        .problems;
    assert_eq!(
        lines(&problems),
        "E-RUST core/u/lib.rs lib.rs: 1 unsafe block(s) or impl(s) without an adjacent // SAFETY: comment, at line(s) 2\n"
    );
    assert_eq!(problems[0].line, Some(2));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_source_rule_stops_the_count() {
    let root = tree("stop", &["core/s"]);
    write(&root, "core/s/a.rs", "unsafe fn a() {}\n");
    write(&root, "core/s/b.rs", "RULE_BREAK\n");
    write(&root, "core/s/c.rs", "unsafe fn c() {}\n");
    let scanned = toy(&root, &["core/s"]).unwrap();
    let scan = scanned.unsafe_scan("core/s", None).unwrap();
    assert!(!scan.complete);
    assert_eq!(scan.problems.len(), 1, "{:?}", scan.problems);
    assert_eq!(scan.problems[0].file, "core/s/b.rs");
    assert!(
        scan.problems[0]
            .message
            .ends_with("b.rs:1: a broken source rule")
    );
    assert!(scan.notes.is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn symlinks_are_rust_problems_in_the_words_of_the_listing() {
    let root = tree("link", &["core/l"]);
    write(&root, "core/l/real.rs", "fn safe() {}\n");
    std::os::unix::fs::symlink(root.join("core/l/real.rs"), root.join("core/l/link.rs")).unwrap();
    let scanned = toy(&root, &["core/l"]).unwrap();
    let scan = scanned.unsafe_scan("core/l", None).unwrap();
    assert!(!scan.complete);
    let canonical = root.join("core/l").canonicalize().unwrap();
    assert_eq!(
        lines(&scan.problems),
        format!(
            "E-RUST core/l unsafe source scan does not support symlinks: {}\n",
            canonical.join("link.rs").display()
        )
    );
    // The other checks do not run on a feature lunar kept from the plugin.
    assert!(matches!(scanned.macro_style("core/l"), Ok(None)));
    assert!(scanned.rust_order("core/l").unwrap().is_empty());
    assert!(scanned.lunar_prefix("core/l").unwrap().is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_hard_linked_source_is_kept_from_the_plugin_with_an_error() {
    let root = tree("hardlink", &["core/h"]);
    write(&root, "core/h/a.rs", "fn safe() {}\n");
    fs::hard_link(root.join("core/h/a.rs"), root.join("core/h/b.rs")).unwrap();
    let scanned = toy(&root, &["core/h"]).unwrap();
    let scan = scanned.unsafe_scan("core/h", None).unwrap();
    assert!(!scan.complete);
    assert_eq!(scan.problems.len(), 1, "{:?}", scan.problems);
    assert!(
        scan.problems[0]
            .message
            .ends_with("; lunar copies only regular files with one link into the plugin sandbox"),
        "{}",
        scan.problems[0].message
    );
    // Its entries are not judged on facts lunar does not have: no slack
    // for the raw binding budget, and its macro-style entry stays in use.
    let raw = [entry(RAW_OUTSIDE_FFI, "core/h", None, &[("a.rs", 1)])];
    let paths = scanned.paths("core/h", &raw).unwrap();
    assert!(paths.problems.is_empty(), "{}", lines(&paths.problems));
    assert!(scanned.macro_style_in_use("core/h"));
    // A kept provider keeps its lunar-kernel-api entries.
    write(&root, "rust/lunar/a.rs", "pub use kernel::sync::Arc;\n");
    fs::hard_link(root.join("rust/lunar/a.rs"), root.join("rust/lunar/b.rs")).unwrap();
    let scanned = toy(&root, &["core/h", "rust/lunar"]).unwrap();
    let api = entry(LUNAR_KERNEL_API, "rust/lunar", Some("kernel::sync"), &[]);
    assert!(scanned.api_in_use(&api));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_source_that_is_not_utf8_is_unreadable_where_text_is_read() {
    let root = tree("utf8", &["core/n"]);
    write(&root, "core/n/a.rs", "STYLE_VIOLATION\n");
    fs::write(root.join("core/n/b.rs"), b"fn f() {}\n\xff\n").unwrap();
    let scanned = toy(&root, &["core/n"]).unwrap();
    let dir = root.join("core/n");
    let canonical = dir.canonicalize().unwrap();
    let message = |failed: Failed| match failed {
        Failed::Unreadable(err) => format!("{err:#}"),
        Failed::Malformed(err) => panic!("malformed: {err:#}"),
    };
    assert_eq!(
        message(scanned.unsafe_scan("core/n", None).unwrap_err()),
        format!(
            "read {}: stream did not contain valid UTF-8",
            canonical.join("b.rs").display()
        )
    );
    assert_eq!(
        message(scanned.paths("core/n", &[]).unwrap_err()),
        format!(
            "read {}: stream did not contain valid UTF-8",
            dir.join("b.rs").display()
        )
    );
    assert!(scanned.rust_order("core/n").is_err());
    // The prefix check reads bytes that are not UTF-8 lossily.
    assert!(scanned.lunar_prefix("core/n").unwrap().is_empty());
    // The macro style takes the first in path order: the violation in a.rs.
    let first = scanned.macro_style("core/n").unwrap().unwrap();
    assert_eq!(
        format!("{first:#}"),
        format!("{}:1: a style violation", dir.join("a.rs").display())
    );
    fs::write(root.join("core/n/a.rs"), b"\xfe\n").unwrap();
    let scanned = toy(&root, &["core/n"]).unwrap();
    let first = scanned.macro_style("core/n").unwrap().unwrap();
    assert_eq!(format!("{first:#}"), "stream did not contain valid UTF-8");
    assert!(scanned.macro_style_in_use("core/n"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn kernel_paths_in_features_are_rust_errors_and_the_runtime_needs_entries() {
    let root = tree("kernel", &["core/k"]);
    write(
        &root,
        "core/k/main.rs",
        "use lunar::prelude::*;\nfn f() { kernel::c_str(); }\nfn g() { lunar::unstable::x(); }\n",
    );
    write(
        &root,
        "rust/lunar/lib.rs",
        "pub use kernel::sync::Arc;\npub fn f() -> kernel::ffi::c_int { 0 }\n",
    );
    let scanned = toy(&root, &["core/k", "rust/lunar"]).unwrap();
    let paths = scanned.paths("core/k", &[]).unwrap();
    assert_eq!(
        lines(&paths.problems),
        "E-RUST core/k/main.rs main.rs: 1 kernel crate path(s); a feature reaches the kernel through the lunar crate, so name the lunar interface instead (lunar::…), and add to lunar what it does not wrap yet: 2: kernel::c_str\n"
    );
    assert_eq!(
        paths.notes,
        ["core/k: unstable lunar interface main.rs:3: lunar::unstable::x"]
    );
    let missing = scanned.paths("rust/lunar", &[]).unwrap();
    assert!(
        lines(&missing.problems).contains("the public interface of lunar names kernel paths without a lunar-kernel-api entry: 1: kernel::sync::Arc, 2: kernel::ffi::c_int"),
        "{}",
        lines(&missing.problems)
    );
    let entries = [
        entry(LUNAR_KERNEL_API, "rust/lunar", Some("kernel::sync"), &[]),
        entry(LUNAR_KERNEL_API, "rust/lunar", Some("kernel::ffi"), &[]),
        entry(LUNAR_KERNEL_API, "rust/lunar", Some("kernel::gone"), &[]),
    ];
    assert!(
        scanned
            .paths("rust/lunar", &entries)
            .unwrap()
            .problems
            .is_empty()
    );
    assert!(scanned.api_in_use(&entries[0]));
    assert!(!scanned.api_in_use(&entries[2]));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn raw_binding_budgets_only_go_down_and_belong_outside_ffi() {
    let root = tree("raw", &["core/r"]);
    write(
        &root,
        "core/r/main.rs",
        "fn f() { lunar::raw::a(); lunar::bindings::b(); }\n",
    );
    write(&root, "core/r/ffi/mod.rs", "fn g() { lunar::raw::c(); }\n");
    let scanned = toy(&root, &["core/r"]).unwrap();
    let found = lines(&scanned.paths("core/r", &[]).unwrap().problems);
    assert!(
        found.starts_with("E-BUDGET core/r/main.rs main.rs: 2 lunar::raw or lunar::bindings path(s) outside ffi/ exceed the raw-outside-ffi budget 0; the feature has no raw-outside-ffi budget"),
        "{found}"
    );
    let entries = [entry(RAW_OUTSIDE_FFI, "core/r", None, &[("main.rs", 3)])];
    let paths = scanned.paths("core/r", &entries).unwrap();
    assert_eq!(
        lines(&paths.problems),
        "W-BUDGET-SLACK allow/kernel-imports.toml main.rs: 2 lunar::raw or lunar::bindings path(s) outside ffi/ is below the raw-outside-ffi budget 3; lower the budget to 2\n"
    );
    assert_eq!(
        paths.notes,
        ["core/r: raw-outside-ffi main.rs: 2 (budget 3)"]
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn core_ffi_findings_must_match_the_facts_and_kernel_paths_stay() {
    let root = tree("core-ffi", &["core/c"]);
    write(
        &root,
        "core/c/main.rs",
        "fn f(_: core::ffi::c_long) { kernel::x(); }\n",
    );
    let scanned = toy(&root, &["core/c"]).unwrap();
    let paths = scanned.paths("core/c", &[]).unwrap();
    assert!(paths.findings_broken.is_none());
    let codes: Vec<&str> = paths.problems.iter().map(|p| p.code).collect();
    assert_eq!(codes, ["E-RUST", "W-CORE-FFI"]);
    assert_eq!(paths.problems[1].line, Some(1));
    // A plugin that reports a kernel path as W-CORE-FFI in a file without
    // core::ffi types: the finding is not used, the E-RUST still is.
    write(&root, "core/c/main.rs", "fn f() { kernel::x(); }\n");
    let scanned = toy_with(&root, &["core/c"], ScanView::Full, &|_, result| {
        let gate = result.units[0]
            .gates
            .iter_mut()
            .find(|g| g.gate == KERNEL_IMPORTS_GATE)
            .unwrap();
        gate.findings.push(Finding {
            code: "W-CORE-FFI".to_string(),
            file: Some("main.rs".to_string()),
            line: Some(1),
            message: "main.rs: a kernel path".to_string(),
        });
    })
    .unwrap();
    let paths = scanned.paths("core/c", &[]).unwrap();
    let codes: Vec<&str> = paths.problems.iter().map(|p| p.code).collect();
    assert_eq!(codes, ["E-RUST"]);
    let broken = format!("{:#}", paths.findings_broken.unwrap());
    assert!(
        broken.starts_with("plugin lunar-rust (vendor:lunar): kernel-imports on core/c: malformed: main.rs names no C type of core::ffi"),
        "{broken}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_plugin_that_reports_fewer_sites_still_fails_the_budget() {
    let root = tree("fewer", &["core/a"]);
    write(&root, "core/a/lib.rs", "pub unsafe fn raw() {}\n");
    let scanned = toy_with(&root, &["core/a"], ScanView::Full, &|_, result| {
        if let Some(Fact::Complete { value }) = &mut result.units[0].facts.unsafe_sites {
            value.files[0].sites.clear();
        }
    })
    .unwrap();
    let found = unsafe_lines(&scanned, "core/a", Some(&[("lib.rs", 1)]));
    assert!(
        found.starts_with(
            "E-BUDGET allow/unsafe.toml lib.rs: unsafe source count 0 is below the budget 1"
        ),
        "{found}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_finding_that_breaks_the_unsafe_rules_makes_the_gate_malformed() {
    let root = tree("unsafe-rules", &["core/a"]);
    write(&root, "core/a/a.rs", "fn a() {}\n");
    write(&root, "core/a/b.rs", "fn b() {}\n");
    let scanned = toy_with(&root, &["core/a"], ScanView::Full, &|_, result| {
        let gate = result.units[0]
            .gates
            .iter_mut()
            .find(|g| g.gate == UNSAFE_GATE)
            .unwrap();
        for _ in 0..2 {
            gate.findings.push(Finding {
                code: "E-RUST".to_string(),
                file: Some("a.rs".to_string()),
                line: None,
                message: "twice".to_string(),
            });
        }
    })
    .unwrap();
    match scanned.unsafe_scan("core/a", None) {
        Err(Failed::Malformed(err)) => assert!(
            format!("{err:#}").contains("unsafe on core/a: malformed: a.rs has 2 unsafe findings"),
            "{err:#}"
        ),
        other => panic!("{other:?}"),
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_plugin_failure_is_unreadable_or_malformed_by_its_kind() {
    let root = tree("failure", &["core/a"]);
    write(&root, "core/a/lib.rs", "fn a() {}\n");
    for (kind, unreadable) in [
        (lunar_plugin_api::scan::FailureKind::Unreadable, true),
        (lunar_plugin_api::scan::FailureKind::Internal, false),
    ] {
        let scanned = toy_with(&root, &["core/a"], ScanView::Full, &|_, result| {
            for gate in &mut result.units[0].gates {
                gate.findings.clear();
                gate.failure = Some(Failure {
                    kind,
                    chain: vec![
                        "read /lunar/in/src/core/a/lib.rs".to_string(),
                        "gone".to_string(),
                    ],
                });
            }
        })
        .unwrap();
        let failed = scanned.rust_order("core/a").unwrap_err();
        match failed {
            Failed::Unreadable(err) if unreadable => {
                assert_eq!(format!("{err}"), "read /lunar/in/src/core/a/lib.rs");
                assert_eq!(format!("{err:#}"), "read /lunar/in/src/core/a/lib.rs: gone");
            }
            Failed::Malformed(err) if !unreadable => assert_eq!(
                format!("{err:#}"),
                "plugin lunar-rust (vendor:lunar): rust-order on core/a: internal: read /lunar/in/src/core/a/lib.rs: gone"
            ),
            other => panic!("{other:?}"),
        }
    }
    let _ = fs::remove_dir_all(&root);
}

// Guard: with a runtime, no feature has the ID of the image unit of the
// inspect stage, so a unit and a record never mean both.
#[test]
fn no_feature_has_the_id_of_the_image_unit() {
    let root = tree("image-id", &["image"]);
    let index = VendorIndex::from_dir(&root).unwrap();
    let err = Units::of(&index, ["image", "rust/lunar"]).unwrap_err();
    assert_eq!(
        err.to_string(),
        "feature image has the ID that lunar gives the linked image among the units the Rust runtime's plugin inspects"
    );
    // Without a runtime the build has no image unit.
    fs::write(root.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    let index = VendorIndex::from_dir(&root).unwrap();
    Units::of(&index, ["image", "rust/lunar"]).unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_build_from_a_vendor_without_a_runtime_records_that_it_has_none() {
    let root = tree("job-record", &["core/c"]);
    fs::write(root.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    let index = VendorIndex::from_dir(&root).unwrap();
    let job = ScanJob::of(
        Units::of(&index, ["core/c", "rust/lunar"]).unwrap(),
        None,
        None,
    );
    let mut records = crate::build::PluginRecords::new();
    job.add_record(&mut records).unwrap();
    assert!(records.is_empty(), "nothing before a scan: {records:?}");
    job.scan(&StagedView::single(&root, Vec::new())).unwrap();
    job.add_record(&mut records).unwrap();
    assert_eq!(
        serde_json::to_value(&records).unwrap(),
        serde_json::json!({"lunar": {"scan": {
            "schema_version": 1,
            "runtime": null,
            "gates": [],
            "units": [],
            "outside": ["core/c", "rust/lunar"],
            "covered": 0,
            "findings": {},
        }}})
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn exemptions_of_a_unit_without_a_kind_of_fact_are_not_judged() {
    let root = tree("allow-no-fact", &["core/m", "core/b"]);
    write(&root, "core/m/lib.rs", "fn m() {}\n");
    write(&root, "core/b/lib.rs", "fn b() {}\n");
    write(&root, "rust/lunar/lib.rs", "pub fn f() {}\n");
    write(
        &root,
        "allow/rust.toml",
        "allow = [\n  { check = \"macro-style\", scope = \"core/m\", reason = \"r\", expires = \"2027-01-01\" },\n  { check = \"lunar-kernel-api\", scope = \"rust/lunar\", item = \"kernel::sync\", reason = \"r\", expires = \"2027-01-01\" },\n]\n",
    );
    let project = crate::config::Project::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"),
    )
    .unwrap();
    let index = VendorIndex::from_dir(&root).unwrap();
    let vendor = crate::allow::VendorTree {
        root: &root,
        index: &index,
        repo: crate::config::LUNAR_VENDOR,
    };
    let ids = ["core/m", "core/b", "rust/lunar"];
    let today = "2026-11-21".parse().unwrap();
    let of_entries = |collected: &crate::allow::Collected| -> Vec<(String, String)> {
        collected
            .problems
            .iter()
            .filter(|(vendor, p)| vendor.is_some() && p.file == "allow/rust.toml")
            .map(|(_, p)| (p.code.to_string(), p.message.clone()))
            .collect()
    };
    // With every kind of fact, neither entry matches anything.
    let full = crate::allow::collect(&project, Some(&vendor), today, &|| toy(&root, &ids)).unwrap();
    let found = of_entries(&full);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found.iter().all(|(code, _)| code == "W-ALLOW-UNUSED"),
        "{found:?}"
    );
    // raw_sites left out of every unit, which no judgment of these
    // entries reads: each entry is reported as not judged, and lunar does
    // not tell the user to remove it.
    let partial = || {
        toy_with(&root, &ids, ScanView::Full, &|_, result| {
            for unit in &mut result.units {
                unit.facts.raw_sites = None;
            }
        })
    };
    let collected = crate::allow::collect(&project, Some(&vendor), today, &partial).unwrap();
    let found = of_entries(&collected);
    assert_eq!(found.len(), 2, "{found:?}");
    for (code, message) in &found {
        assert_eq!(code, "E-RUST", "{message}");
        assert!(
            message.contains(
                "lunar cannot tell whether it is used: plugin lunar-rust (vendor:lunar): scan on "
            ) && message.ends_with("malformed: fact raw_sites: the plugin did not answer it"),
            "{message}"
        );
        assert!(!message.contains("remove the entry"), "{message}");
    }
    // The usage judgments themselves keep the entries.
    let scanned = partial().unwrap();
    assert!(scanned.macro_style_in_use("core/m"));
    let api = entry(LUNAR_KERNEL_API, "rust/lunar", Some("kernel::sync"), &[]);
    assert!(scanned.api_in_use(&api));
    // The scan asks for every feature: core/m breaks the macro style, so
    // its exemption is used, while core/b, which no entry names, alone
    // leaves out raw_sites. core/b is reported; the entries are judged.
    let one_short = || {
        toy_with(&root, &ids, ScanView::Full, &|_, result| {
            for unit in &mut result.units {
                match unit.id.as_str() {
                    "core/m" => {
                        unit.facts.macro_style = Some(Fact::Complete {
                            value: MacroStyle {
                                violations: vec![StyleViolation {
                                    path: "lib.rs".to_string(),
                                    line: 1,
                                    message: "style".to_string(),
                                }],
                            },
                        })
                    }
                    "core/b" => unit.facts.raw_sites = None,
                    _ => {}
                }
            }
        })
    };
    let collected = crate::allow::collect(&project, Some(&vendor), today, &one_short).unwrap();
    let of_unit: Vec<_> = collected
        .problems
        .iter()
        .filter(|(_, p)| p.feature.as_deref() == Some("core/b"))
        .collect();
    assert_eq!(of_unit.len(), 1, "{:?}", collected.problems);
    let (owner, problem) = of_unit[0];
    assert_eq!(owner.as_deref(), Some("lunar"));
    assert_eq!(problem.code, "E-RUST");
    assert!(
        problem.message.starts_with("core/b: ")
            && problem.message.ends_with(
                "scan on core/b: malformed: fact raw_sites: the plugin did not answer it"
            ),
        "{}",
        problem.message
    );
    let found = of_entries(&collected);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "W-ALLOW-UNUSED", "{found:?}");
    assert!(found[0].1.contains("rust/lunar"), "{found:?}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_missing_fact_makes_what_depends_on_it_malformed() {
    let root = tree("no-fact", &["core/a"]);
    write(&root, "core/a/lib.rs", "fn a() {}\n");
    let scanned = toy_with(&root, &["core/a"], ScanView::Full, &|_, result| {
        result.units[0].facts.kernel_paths = None;
    })
    .unwrap();
    assert!(matches!(
        scanned.paths("core/a", &[]),
        Err(Failed::Malformed(_))
    ));
    assert!(scanned.unsafe_scan("core/a", None).is_ok());
    assert!(matches!(scanned.macro_style("core/a"), Ok(None)));
    // The unit as a whole is malformed, whatever reads the kind.
    match scanned.unit_problem("core/a") {
        Some(Failed::Malformed(err)) => assert_eq!(
            format!("{err:#}"),
            "plugin lunar-rust (vendor:lunar): scan on core/a: malformed: fact kernel_paths: the plugin did not answer it"
        ),
        other => panic!("{other:?}"),
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_kind_of_fact_left_out_fails_the_unit_even_where_no_judgment_reads_it() {
    let root = tree("no-fact-unread", &["core/c"]);
    // A C-only feature: every kind would be empty, yet each is due.
    write(&root, "core/c/a.c", "int a;\n");
    write(&root, "rust/lunar/lib.rs", "pub fn f() {}\n");
    // The provider never reads raw_sites, kernel_paths or unstable_paths.
    for kind in ["raw_sites", "kernel_paths", "unstable_paths", "macro_style"] {
        let drop = |kind: &str, facts: &mut ScanFacts| match kind {
            "raw_sites" => facts.raw_sites = None,
            "kernel_paths" => facts.kernel_paths = None,
            "unstable_paths" => facts.unstable_paths = None,
            _ => facts.macro_style = None,
        };
        let scanned = toy_with(
            &root,
            &["core/c", "rust/lunar"],
            ScanView::Staged,
            &|_, result| {
                for unit in &mut result.units {
                    drop(kind, &mut unit.facts);
                }
            },
        )
        .unwrap();
        for id in ["core/c", "rust/lunar"] {
            assert!(
                matches!(scanned.unit_problem(id), Some(Failed::Malformed(_))),
                "{kind} {id}"
            );
        }
        let err = check_staged(
            &StagedView::single(&root, Vec::new()),
            crate::allow::ProviderScope::Is("rust/lunar"),
            &["core/c", "rust/lunar"],
            "2026-11-21".parse().unwrap(),
            &scanned,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!(
                "scan on core/c: malformed: fact {kind}: the plugin did not answer it"
            )),
            "{kind}: {err:#}"
        );
    }
    // The full answer has no such problem.
    let scanned = toy(&root, &["core/c", "rust/lunar"]).unwrap();
    assert!(scanned.unit_problem("core/c").is_none());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn core_ffi_findings_carry_lunars_code_or_are_malformed() {
    let root = tree("core-ffi-code", &["core/c"]);
    // A working tree's plugin.toml that gives kernel-imports another code.
    let file = root.join(PLUGIN).join("plugin.toml");
    let text = fs::read_to_string(&file).unwrap();
    let ffi = "\"W-CORE-FFI\",\n    ],\n    id = \"kernel-imports\"";
    assert!(text.contains(ffi));
    fs::write(
        &file,
        text.replace(
            ffi,
            "\"W-RUST-ORDER\",\n    ],\n    id = \"kernel-imports\"",
        ),
    )
    .unwrap();
    write(&root, "core/c/main.rs", "fn f(_: core::ffi::c_long) {}\n");
    let scanned = toy_with(&root, &["core/c"], ScanView::Full, &|_, result| {
        for gate in &mut result.units[0].gates {
            for finding in &mut gate.findings {
                if finding.code == "W-CORE-FFI" {
                    finding.code = "W-RUST-ORDER".to_string();
                }
            }
        }
    })
    .unwrap();
    let paths = scanned.paths("core/c", &[]).unwrap();
    assert!(paths.problems.is_empty(), "{}", lines(&paths.problems));
    let broken = format!("{:#}", paths.findings_broken.unwrap());
    assert!(
        broken.contains("kernel-imports on core/c: malformed: main.rs names a C type of core::ffi first at line 1, which takes one W-CORE-FFI finding at that line; the plugin gave one with code W-RUST-ORDER"),
        "{broken}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn problems_follow_lunars_path_order_not_the_plugins() {
    let root = tree("order-of-files", &["core/o"]);
    for name in ["a.rs", "b.rs"] {
        write(
            &root,
            &format!("core/o/{name}"),
            "pub unsafe fn f(_: core::ffi::c_long) { kernel::x(); }\n",
        );
    }
    write(&root, "rust/lunar/lib.rs", "pub use kernel::a::A;\n");
    write(&root, "rust/lunar/main.rs", "pub use kernel::b::B;\n");
    // The plugin lists every fact's files backwards.
    let scanned = toy_with(
        &root,
        &["core/o", "rust/lunar"],
        ScanView::Full,
        &|_, result| {
            for unit in &mut result.units {
                let facts = &mut unit.facts;
                if let Some(Fact::Complete { value }) = &mut facts.unsafe_sites {
                    value.files.reverse();
                }
                for fact in [
                    &mut facts.raw_sites,
                    &mut facts.kernel_paths,
                    &mut facts.public_kernel_paths,
                    &mut facts.unstable_paths,
                    &mut facts.core_ffi_paths,
                ] {
                    if let Some(Fact::Complete { value }) = fact {
                        value.files.reverse();
                    }
                }
            }
        },
    )
    .unwrap();
    let files = |problems: &[Problem]| -> Vec<String> {
        problems
            .iter()
            .map(|p| format!("{} {}", p.code, p.file))
            .collect()
    };
    let paths = scanned.paths("core/o", &[]).unwrap();
    assert_eq!(
        files(&paths.problems),
        [
            "E-RUST core/o/a.rs",
            "E-RUST core/o/b.rs",
            "W-CORE-FFI core/o/a.rs",
            "W-CORE-FFI core/o/b.rs"
        ]
    );
    let scan = scanned.unsafe_scan("core/o", None).unwrap();
    assert_eq!(
        files(&scan.problems),
        ["E-BUDGET core/o/a.rs", "E-BUDGET core/o/b.rs"]
    );
    assert_eq!(
        scan.notes,
        [
            "core/o: unsafe a.rs: 1 (budget 0)",
            "core/o: unsafe b.rs: 1 (budget 0)",
            "core/o: unsafe source total 2"
        ]
    );
    let public = scanned.paths("rust/lunar", &[]).unwrap();
    assert_eq!(
        files(&public.problems),
        ["E-RUST rust/lunar/lib.rs", "E-RUST rust/lunar/main.rs"]
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn order_and_prefix_findings_become_problems_of_the_feature() {
    let root = tree("order", &["core/o"]);
    write(&root, "core/o/main.rs", "fn a() {}\nORDER_FINDING\n");
    write(&root, "core/o/lunar_x.c", "int x;\n");
    write(&root, "rust/lunar/lib.rs", "ORDER_FINDING\n");
    let scanned = toy(&root, &["core/o", "rust/lunar"]).unwrap();
    let order = scanned.rust_order("core/o").unwrap();
    assert_eq!(
        lines(&order),
        "W-RUST-ORDER core/o/main.rs main.rs: an item out of order\n"
    );
    assert_eq!(order[0].line, Some(2));
    assert!(scanned.rust_order("rust/lunar").unwrap().is_empty());
    let prefix = scanned.lunar_prefix("core/o").unwrap();
    assert_eq!(
        lines(&prefix),
        "W-LUNAR-PREFIX core/o/lunar_x.c lunar_x.c: file name lunar_x.c starts with lunar_; drop the prefix\n"
    );
    assert_eq!(prefix[0].line, None);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn features_outside_the_scope_are_judged_on_empty_facts() {
    let root = tree("scope", &[]);
    // A vendor that does not require the provider's vendor directly.
    write(
        &root,
        "oems/x/vendor.toml",
        "schema = 1\nid = \"lunar-x\"\nname = \"x\"\nnamespace = \"oems/x\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    );
    let text = fs::read_to_string(root.join("vendor.toml")).unwrap();
    fs::write(
        root.join("vendor.toml"),
        text.replace("plugins = ", "members = [\"oems/x\"]\nplugins = "),
    )
    .unwrap();
    feature(&root, "oems/x/c", FEATURE);
    write(&root, "oems/x/c/a.c", "int a;\n");
    feature(&root, "oems/x/r", FEATURE);
    write(&root, "oems/x/r/lib.rs", "pub unsafe fn raw() {}\n");
    let scanned = toy(&root, &["oems/x/c", "oems/x/r"]).unwrap();
    assert!(scanned.units().inside.is_empty(), "{:?}", scanned.units());
    // Without Rust sources, as before: nothing.
    let scan = scanned.unsafe_scan("oems/x/c", None).unwrap();
    assert!(scan.problems.is_empty() && scan.complete);
    assert!(scanned.lunar_prefix("oems/x/c").unwrap().is_empty());
    // With them, one E-VENDOR.
    let scan = scanned.unsafe_scan("oems/x/r", None).unwrap();
    assert_eq!(
        lines(&scan.problems),
        "E-VENDOR oems/x/r oems/x/r has Rust sources, but vendor lunar-x does not require lunar directly; a vendor that uses the lunar crate requires the provider's vendor directly\n"
    );
    assert!(!scan.complete);
    // A raw budget of a feature outside the scope is above the count.
    let entries = [entry(RAW_OUTSIDE_FFI, "oems/x/r", None, &[("lib.rs", 1)])];
    let paths = scanned.paths("oems/x/r", &entries).unwrap();
    assert_eq!(paths.problems.len(), 1);
    assert_eq!(paths.problems[0].code, codes::W_BUDGET_SLACK);
    assert!(!scanned.macro_style_in_use("oems/x/r"));
    // Requiring the provider's vendor directly brings it into the scope.
    fs::write(
        root.join("oems/x/vendor.toml"),
        fs::read_to_string(root.join("oems/x/vendor.toml"))
            .unwrap()
            .replace("license", "requires = [\"lunar\"]\nlicense"),
    )
    .unwrap();
    let scanned = toy(&root, &["oems/x/c", "oems/x/r"]).unwrap();
    assert_eq!(scanned.units().inside.len(), 2);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn crc_pins_outside_the_scope_are_judged_and_a_failed_pin_scan_judges_none() {
    let root = tree("allow-crc", &[]);
    members(&root, &[("x", &[])]);
    feature(&root, "oems/x/c", FEATURE);
    write(&root, "oems/x/c/a.c", "int a;\n");
    write(
        &root,
        "oems/x/allow/kmi.toml",
        "[[pin]]\ncheck = \"crc-pin\"\nscope = \"oems/x/c\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = { demo = \"0x0badf00d\" }\n",
    );
    let project = crate::config::Project::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"),
    )
    .unwrap();
    let index = VendorIndex::from_dir(&root).unwrap();
    let vendor = crate::allow::VendorTree {
        root: &root,
        index: &index,
        repo: crate::config::LUNAR_VENDOR,
    };
    let today = "2026-11-21".parse().unwrap();
    let ids = ["oems/x/c"];
    // The feature is outside the runtime's scope: its complete empty facts
    // declare no CRC pin, so the entry pins one the feature does not use.
    let collected =
        crate::allow::collect(&project, Some(&vendor), today, &|| toy(&root, &ids)).unwrap();
    let unused: Vec<&str> = collected
        .problems
        .iter()
        .filter(|(_, p)| p.code == codes::W_ALLOW_UNUSED)
        .map(|(_, p)| p.message.as_str())
        .collect();
    assert_eq!(unused.len(), 1, "{:?}", collected.problems);
    assert!(
        unused[0].ends_with("the feature no longer uses demo; remove it from the entry"),
        "{unused:?}"
    );
    // A scan that fails leaves the entry unjudged, with why, instead of
    // judging nothing.
    let failed = || -> Result<Scanned> { anyhow::bail!("the plugin is broken") };
    let collected = crate::allow::collect(&project, Some(&vendor), today, &failed).unwrap();
    let found: Vec<(&str, &str)> = collected
        .problems
        .iter()
        .map(|(_, p)| (p.code, p.message.as_str()))
        .collect();
    assert_eq!(
        found,
        [(
            codes::E_RUST,
            "crc-pin oems/x/c: lunar cannot tell whether it is used: cannot read the native_exports facts of the sources: the plugin is broken"
        )]
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn crc_pins_of_export_facts_that_break_their_rules_are_not_judged_unused() {
    let root = tree("allow-crc-bad", &["core/a"]);
    write(&root, "core/a/lib.rs", "fn a() {}\n");
    write(
        &root,
        "allow/kmi.toml",
        "[[pin]]\ncheck = \"crc-pin\"\nscope = \"core/a\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = { demo = \"0x0badf00d\" }\n",
    );
    let project = crate::config::Project::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"),
    )
    .unwrap();
    let index = VendorIndex::from_dir(&root).unwrap();
    let vendor = crate::allow::VendorTree {
        root: &root,
        index: &index,
        repo: crate::config::LUNAR_VENDOR,
    };
    let today = "2026-11-21".parse().unwrap();
    let ids = ["core/a", "rust/lunar"];
    let edited = |edit: &dyn Fn(&mut lunar_plugin_api::scan::NativeExports)| {
        let scan = || {
            toy_with(&root, &ids, ScanView::Full, &|_, result| {
                for unit in &mut result.units {
                    if unit.id != "core/a" {
                        continue;
                    }
                    if let Some(Fact::Complete { value }) = &mut unit.facts.native_exports {
                        edit(value);
                    }
                }
            })
        };
        let collected = crate::build::facts::recorded::unrecorded(|| {
            crate::allow::collect(&project, Some(&vendor), today, &scan).unwrap()
        });
        collected
            .problems
            .into_iter()
            .filter(|(_, p)| p.file == "allow/kmi.toml")
            .map(|(_, p)| (p.code.to_string(), p.message))
            .collect::<Vec<_>>()
    };
    // Complete facts that declare no pin: the entry pins one the feature
    // does not use.
    let found = edited(&|_| {});
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "W-ALLOW-UNUSED", "{found:?}");
    // An answer that lists a file the unit does not have: the kind is
    // bad, so lunar cannot tell, and says so instead of passing.
    let found = edited(&|exports| {
        exports.files.push(lunar_plugin_api::scan::ExportFile {
            path: "nowhere.rs".to_string(),
            ..Default::default()
        });
    });
    assert_eq!(found.len(), 1, "{found:?}");
    let (code, message) = &found[0];
    assert_eq!(code, "E-RUST", "{message}");
    assert!(
        message.contains("lunar cannot tell whether it is used: cannot read the native_exports facts of the sources: ")
            && !message.contains("remove it from the entry"),
        "{message}"
    );
    // A declaration of one source that lunar cannot parse leaves the
    // pins unjudged, as before: the export check reports it.
    let found = edited(&|exports| {
        exports.files[0]
            .items
            .push(lunar_plugin_api::scan::ExportItem::Native {
                declared: lunar_plugin_api::scan::Parsed::Error {
                    message: "an export lunar cannot read".to_string(),
                },
            });
    });
    assert!(found.is_empty(), "{found:?}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn crc_pins_of_a_unit_lunar_did_not_hand_to_the_plugin_are_not_judged() {
    let root = tree("allow-crc-rejected", &["core/a"]);
    write(&root, "core/a/lib.rs", "fn a() {}\n");
    // A hard link: the copy rejects it, and the unit stays with lunar.
    fs::hard_link(root.join("core/a/lib.rs"), root.join("core/a/again.rs")).unwrap();
    write(
        &root,
        "allow/kmi.toml",
        "[[pin]]\ncheck = \"crc-pin\"\nscope = \"core/a\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = { demo = \"0x0badf00d\" }\n",
    );
    let project = crate::config::Project::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"),
    )
    .unwrap();
    let index = VendorIndex::from_dir(&root).unwrap();
    let vendor = crate::allow::VendorTree {
        root: &root,
        index: &index,
        repo: crate::config::LUNAR_VENDOR,
    };
    let today = "2026-11-21".parse().unwrap();
    let ids = ["core/a", "rust/lunar"];
    let collected = crate::build::facts::recorded::unrecorded(|| {
        crate::allow::collect(&project, Some(&vendor), today, &|| toy(&root, &ids)).unwrap()
    });
    let found: Vec<(&str, &str)> = collected
        .problems
        .iter()
        .map(|(_, p)| (p.code, p.message.as_str()))
        .collect();
    assert_eq!(
        found,
        [(
            codes::E_RUST,
            "crc-pin core/a: lunar cannot tell whether it is used: cannot read the native_exports facts of the sources: lunar did not hand core/a to the plugin: something in it was rejected"
        )]
    );
    let _ = fs::remove_dir_all(&root);
}

/// Makes the vendors `names` members of the root vendor at `root`: vendor
/// `oems/<name>` has the ID `lunar-<name>` and requires `requires`.
fn members(root: &Path, names: &[(&str, &[&str])]) {
    for (name, requires) in names {
        let requires: Vec<String> = requires.iter().map(|r| format!("\"{r}\"")).collect();
        write(
            root,
            &format!("oems/{name}/vendor.toml"),
            &format!(
                "schema = 1\nid = \"lunar-{name}\"\nname = \"{name}\"\nnamespace = \"oems/{name}\"\nvisibility = \"private\"\nbranches = [\"*\"]\nrequires = [{}]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n",
                requires.join(", ")
            ),
        );
    }
    let list: Vec<String> = names
        .iter()
        .map(|(name, _)| format!("\"oems/{name}\""))
        .collect();
    let text = fs::read_to_string(root.join("vendor.toml")).unwrap();
    fs::write(
        root.join("vendor.toml"),
        text.replace(
            "plugins = ",
            &format!("members = [{}]\nplugins = ", list.join(", ")),
        ),
    )
    .unwrap();
}

#[test]
fn the_style_gates_run_for_the_vendors_that_require_the_provider_directly() {
    let root = tree("style-scope", &[]);
    // x and z require the provider's vendor; y requires it only through x.
    members(
        &root,
        &[("x", &["lunar"]), ("y", &["lunar-x"]), ("z", &["lunar"])],
    );
    for name in ["x", "y", "z"] {
        feature(&root, &format!("oems/{name}/r"), FEATURE);
        write(
            &root,
            &format!("oems/{name}/r/lib.rs"),
            "fn a() {}\nSTYLE_VIOLATION\n",
        );
        feature(&root, &format!("oems/{name}/c"), FEATURE);
        write(&root, &format!("oems/{name}/c/lunar_a.c"), "int a;\n");
    }
    let ids = [
        "oems/x/c", "oems/x/r", "oems/y/c", "oems/y/r", "oems/z/c", "oems/z/r",
    ];
    let scanned = toy(&root, &ids).unwrap();
    let inside: Vec<&str> = scanned.units().inside.keys().map(String::as_str).collect();
    assert_eq!(inside, ["oems/x/c", "oems/x/r", "oems/z/c", "oems/z/r"]);
    // A member that requires the provider's vendor, and another vendor
    // that does too: the macro style is judged.
    for id in ["oems/x/r", "oems/z/r"] {
        let found = scanned.macro_style(id).unwrap().expect(id);
        assert!(
            format!("{found:#}").contains("a style violation"),
            "{found:#}"
        );
        assert!(scanned.macro_style_in_use(id), "{id}");
    }
    // Through another vendor: not judged, and the Rust sources are E-VENDOR.
    assert!(scanned.macro_style("oems/y/r").unwrap().is_none());
    assert!(!scanned.macro_style_in_use("oems/y/r"));
    let scan = scanned.unsafe_scan("oems/y/r", None).unwrap();
    assert_eq!(
        lines(&scan.problems),
        "E-VENDOR oems/y/r oems/y/r has Rust sources, but vendor lunar-y does not require lunar directly; a vendor that uses the lunar crate requires the provider's vendor directly\n"
    );
    // A feature without Rust sources gets the prefix check in the scope only.
    for id in ["oems/x/c", "oems/z/c"] {
        let found = scanned.lunar_prefix(id).unwrap();
        assert_eq!(found.len(), 1, "{id}: {found:?}");
        assert_eq!(found[0].code, codes::W_LUNAR_PREFIX);
    }
    assert!(scanned.lunar_prefix("oems/y/c").unwrap().is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_allowed_core_ffi_lint_leaves_the_kernel_path_error() {
    let root = tree("core-ffi-allow", &["core/c"]);
    write(
        &root,
        "core/c/main.rs",
        "fn f(_: core::ffi::c_long) { kernel::x(); }\n",
    );
    let allow = crate::build::levels::Levels::new(false)
        .with_cli(&[], &[codes::W_CORE_FFI.to_string()])
        .unwrap();
    let shown = crate::build::levels::scoped(allow, || {
        let scanned = toy(&root, &["core/c"]).unwrap();
        let paths = scanned.paths("core/c", &[]).unwrap();
        assert!(paths.findings_broken.is_none());
        paths
            .problems
            .iter()
            .filter(|p| !crate::build::levels::hidden(p.code))
            .map(|p| (p.code, p.level))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        shown,
        [(codes::E_RUST, crate::build::problem::Level::Error)]
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn without_a_provider_rust_sources_are_e_prov() {
    let root = tree("no-provider", &["core/a"]);
    fs::write(root.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    write(&root, "core/a/lib.rs", "fn a() {}\n");
    let index = VendorIndex::from_dir(&root).unwrap();
    let units = Units::of(&index, ["core/a"]).unwrap();
    assert!(units.runtime.is_none() && units.inside.is_empty());
    let scanned = Scanned::new(&root, ScanView::Full, units, None).unwrap();
    let scan = scanned.unsafe_scan("core/a", None).unwrap();
    assert_eq!(scan.problems.len(), 1);
    assert_eq!(scan.problems[0].code, codes::E_PROV);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn builds_read_the_budgets_of_the_staged_allow_directories() {
    let root = tree("staged", &["core/a"]);
    let view = StagedView::single(
        &root,
        vec![crate::allow::VendorAllow {
            id: "lunar".to_string(),
            dir: String::new(),
        }],
    );
    let today: Date = "2026-11-21".parse().unwrap();
    write(&root, "core/a/lib.rs", "fn safe() {}\n");
    let staged = |root: &Path| toy_with(root, &["core/a"], ScanView::Staged, &|_, _| {}).unwrap();
    let notes = check_staged(
        &view,
        crate::allow::ProviderScope::Is("rust/lunar"),
        &["core/a"],
        today,
        &staged(&root),
    )
    .unwrap();
    assert_eq!(notes, ["core/a: unsafe source total 0"]);
    write(&root, "core/a/lib.rs", "pub unsafe fn raw() {}\n");
    let error = format!(
        "{:#}",
        check_staged(
            &view,
            crate::allow::ProviderScope::Is("rust/lunar"),
            &["core/a"],
            today,
            &staged(&root)
        )
        .unwrap_err()
    );
    assert!(
        error.contains(
            "E-BUDGET core/a: core/a/lib.rs:1: lib.rs: unsafe source count 1 exceeds the budget 0"
        ),
        "{error}"
    );
    write(
        &root,
        "allow/unsafe.toml",
        "budget = [\n  {\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {\n      \"lib.rs\" = 1,\n    },\n    permanent_reason = \"calls C\",\n    reason = \"the FFI calls\",\n    reviewed = \"2026-11-21\",\n    scope = \"core/a\",\n  },\n]\n",
    );
    let notes = check_staged(
        &view,
        crate::allow::ProviderScope::Is("rust/lunar"),
        &["core/a"],
        today,
        &staged(&root),
    )
    .unwrap();
    assert_eq!(
        notes,
        [
            "core/a: unsafe lib.rs: 1 (budget 1)",
            "core/a: unsafe source total 1"
        ]
    );
    // The macro style, unless an entry exempts the feature.
    write(&root, "core/a/style.rs", "STYLE_VIOLATION\n");
    let error = format!(
        "{:#}",
        check_staged(
            &view,
            crate::allow::ProviderScope::Is("rust/lunar"),
            &["core/a"],
            today,
            &staged(&root)
        )
        .unwrap_err()
    );
    assert!(
        error.contains(&format!(
            "E-RUST core/a: {}:1: a style violation",
            root.join("core/a/style.rs").display()
        )),
        "{error}"
    );
    // A malformed answer stops the check with its own error.
    let malformed = toy_with(&root, &["core/a"], ScanView::Staged, &|_, result| {
        result.units[0].facts.macro_style = None;
    })
    .unwrap();
    let error = format!(
        "{:#}",
        check_staged(
            &view,
            crate::allow::ProviderScope::Is("rust/lunar"),
            &["core/a"],
            today,
            &malformed
        )
        .unwrap_err()
    );
    assert!(
        error.starts_with(
            "plugin lunar-rust (vendor:lunar): scan on core/a: malformed: fact macro_style"
        ),
        "{error}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn module_ffi_boundaries_are_derived_from_their_mod_rs() {
    let root = tree("module-ffi", &["test/m"]);
    write(
        &root,
        "test/m/m/main.rs",
        "#![deny(unsafe_code)]\nmod ffi;\nmod x;\n",
    );
    write(
        &root,
        "test/m/m/ffi/mod.rs",
        "#![allow(unsafe_code)]\nmod inner;\nmod y;\n",
    );
    write(
        &root,
        "test/m/m/ffi/y.rs",
        "fn y() {\n    // SAFETY: Test fixture.\n    unsafe {}\n}\n",
    );
    write(&root, "test/m/m/ffi/inner/mod.rs", "mod ffi;\n");
    // An ffi/ inside a boundary belongs to the outer one.
    write(&root, "test/m/m/ffi/inner/ffi/mod.rs", "fn inner() {}\n");
    write(&root, "test/m/m/x.rs", "fn x() {}\n");
    let budgets = [
        ("m/ffi/inner/ffi/mod.rs", 0),
        ("m/ffi/inner/mod.rs", 0),
        ("m/ffi/mod.rs", 1),
        ("m/ffi/y.rs", 1),
    ];
    let scanned = toy(&root, &["test/m"]).unwrap();
    assert_eq!(unsafe_lines(&scanned, "test/m", Some(&budgets)), "");
    assert_eq!(scanned.unsafe_scan("test/m", None).unwrap().ffi, ["m/ffi"]);
    // Every file in the boundary is listed.
    let error = unsafe_lines(&scanned, "test/m", Some(&budgets[..3]));
    assert!(
        error.starts_with(
            "E-BUDGET test/m/m/ffi/y.rs m/ffi/y.rs is in the FFI boundary m/ffi/ but not in the unsafe budget"
        ),
        "{error}"
    );
    // Unsafe code in the module outside its ffi/ is reported.
    write(&root, "test/m/m/x.rs", "unsafe fn x() {}\n");
    let scanned = toy(&root, &["test/m"]).unwrap();
    let error = unsafe_lines(&scanned, "test/m", Some(&budgets));
    assert!(
        error.starts_with("E-BUDGET test/m/m/x.rs unsafe outside an FFI boundary (an ffi/ directory that holds a mod.rs): m/x.rs: 1: unsafe"),
        "{error}"
    );
    // A build.toml that does not parse is the error of the feature, with its code.
    write(&root, "test/m/build.toml", "[rust]\nffi = [\"ffi/\"]\n");
    let error = match scanned.unsafe_scan("test/m", None) {
        Err(Failed::Unreadable(err)) => err,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        crate::infra::error::explicit_code(&error),
        Some(codes::E_PARSE)
    );
    assert!(
        format!("{error:#}").contains("rust.ffi is no longer a key"),
        "{error:#}"
    );
    let _ = fs::remove_dir_all(&root);
}

/// lunar's tree at `base/lunar` (the runtime and `core/a`) and acme's at
/// `base/acme` (`acme/drv/x`, whose vendor requires lunar), each with a
/// Rust source, composed into one index.
fn two_repositories(name: &str) -> (PathBuf, PathBuf, VendorIndex) {
    let base = std::env::temp_dir().join(format!("lunar-kscan-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (lunar, acme) = (base.join("lunar"), base.join("acme"));
    runtime_vendor(&lunar);
    feature(&lunar, "core/a", FEATURE);
    // Sources the plugin's answer is recorded for.
    write(&lunar, "core/a/lib.rs", "pub unsafe fn raw() {}\n");
    write(
        &acme,
        "vendor.toml",
        "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"private\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    feature(&acme, "acme/drv/x", FEATURE);
    write(
        &acme,
        "acme/drv/x/lib.rs",
        "pub unsafe fn raw() {}\nfn safe() {}\n",
    );
    let index = VendorIndex::compose(vec![
        VendorIndex::part_from_dir(&lunar).unwrap(),
        VendorIndex::part_from_dir(&acme).unwrap(),
    ])
    .unwrap()
    .unwrap();
    (lunar, acme, index)
}

/// The staged view of lunar's tree `lunar` and acme's tree `acme`.
fn two_staged(lunar: &Path, acme: &Path) -> StagedView {
    use crate::build::staged::StagedRepo;
    let repo = |id: &str, namespace: &str, dir: &Path| StagedRepo {
        id: id.to_string(),
        namespace: namespace.to_string(),
        dir: dir.to_path_buf(),
        vendors: Vec::new(),
    };
    StagedView::new(vec![
        repo(LUNAR_VENDOR, "", lunar),
        repo("acme", "acme", acme),
    ])
}

/// The toy plugin as the source of a scan of `index`, whose plugin is
/// the copy in lunar's tree `lunar`.
fn toy_source(lunar: &Path, index: &VendorIndex) -> ToyFacts {
    let plugin = toy_plugin(lunar);
    let gates = plugin
        .manifest
        .gates
        .as_ref()
        .map(|g| g.of(Stage::Scan).to_vec())
        .unwrap_or_default();
    StaticFacts {
        home: Home::new(lunar.with_extension("home")),
        plugin,
        gates,
        runtime: crate::build::rust_runtime::of(index)
            .unwrap()
            .as_ref()
            .map(Runtime::scan_runtime)
            .unwrap_or_default(),
        protected: index
            .vendors
            .iter()
            .map(|v| vendor_path(v, crate::allow::ALLOW_DIR))
            .collect(),
        answer: toy_answer,
    }
}

#[test]
fn the_rust_features_of_two_repositories_are_scanned_in_one_tree() {
    let (lunar, acme, index) = two_repositories("two-repos");
    let ids = ["acme/drv/x", "core/a", "rust/lunar"];
    let units = Units::of(&index, ids).unwrap();
    // acme requires lunar directly: its feature is in the runtime's scope.
    assert_eq!(
        units.inside.keys().map(String::as_str).collect::<Vec<_>>(),
        ids
    );
    assert_eq!(units.inside["acme/drv/x"], "acme");
    assert!(units.outside.is_empty());
    let job = ScanJob::of(units, None, None);
    let source = toy_source(&lunar, &index);
    let view = two_staged(&lunar, &acme);
    let scanned = job.scan_with(&view, Some(&source)).unwrap();
    let output = scanned.output().unwrap();
    // One answer, of one copied input, covers the units of both.
    let answered: Vec<&str> = output.units.iter().map(|u| u.input.id.as_str()).collect();
    assert_eq!(answered, ids);
    let host = |id: &str| {
        output
            .units
            .iter()
            .find(|u| u.input.id == id)
            .unwrap()
            .input
            .host
            .clone()
    };
    assert_eq!(host("acme/drv/x"), acme.join("acme/drv/x"));
    assert_eq!(host("core/a"), lunar.join("core/a"));
    // The judgments read each feature from its repository.
    let scan = scanned.unsafe_scan("acme/drv/x", None).unwrap();
    assert!(scan.complete, "{:?}", scan.problems);
    assert_eq!(scan.counts.get("lib.rs"), Some(&1), "{:?}", scan.counts);
    let scan = scanned.unsafe_scan("core/a", None).unwrap();
    assert_eq!(scan.counts.get("lib.rs"), Some(&1), "{:?}", scan.counts);
    // The record lists the units of both repositories.
    let mut records = crate::build::PluginRecords::new();
    job.add_record(&mut records).unwrap();
    let record = &records["lunar-rust"]["scan"];
    assert_eq!(
        record["units"],
        serde_json::json!(["acme/drv/x", "core/a", "rust/lunar"])
    );
    assert_eq!(record["outside"], serde_json::json!([]));
    assert_eq!(record["inputs"], serde_json::json!(output.digest));
    let _ = fs::remove_dir_all(lunar.parent().unwrap());
}

#[test]
fn the_full_scan_reads_the_features_of_two_repositories_from_one_scratch_tree() {
    let (lunar, _acme, mut index) = two_repositories("two-repos-facts");
    let scratch = lunar.with_extension("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let source = |index: &VendorIndex| -> Result<ToyFacts> { Ok(toy_source(&lunar, index)) };
    crate::build::facts::attach_with(&mut index, Some(&scratch), &source).unwrap();
    // acme's feature has the plugin's facts, read from the scratch tree
    // where both repositories' features lie.
    let facts = index.features["acme/drv/x"].facts().unwrap();
    assert!(facts.checked().is_ok(), "{facts:?}");
    assert!(scratch.join("acme/drv/x/lib.rs").is_file());
    assert!(scratch.join("core/a/lib.rs").is_file());
    let _ = fs::remove_dir_all(lunar.parent().unwrap());
}

#[test]
fn a_rust_runtime_of_another_repository_is_not_supported() {
    let (lunar, acme, _) = two_repositories("runtime-elsewhere");
    // The provider moves to acme.
    fs::write(lunar.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    feature(&acme, "acme/rt", &format!("{FEATURE}{RUNTIME}"));
    let index = VendorIndex::compose(vec![
        VendorIndex::part_from_dir(&lunar).unwrap(),
        VendorIndex::part_from_dir(&acme).unwrap(),
    ])
    .unwrap()
    .unwrap();
    let err = Units::of(&index, ["acme/drv/x"]).unwrap_err();
    let err = anyhow::Error::from(err);
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "vendor.not_supported",
        "{err:#}"
    );
    assert!(
        format!("{err:#}").contains(
            "acme/rt of repository acme provides rust_runtime; a Rust runtime provided by a repository with features other than lunar's is not supported"
        ),
        "{err:#}"
    );
    let _ = fs::remove_dir_all(lunar.parent().unwrap());
}

#[test]
fn features_of_two_repositories_at_one_path_are_not_scanned_in_one_tree() {
    use crate::build::staged::StagedRepo;

    let repo = |id: &str, namespace: &str| StagedRepo {
        id: id.to_string(),
        namespace: namespace.to_string(),
        dir: PathBuf::from("/work/vendor").join(id),
        vendors: Vec::new(),
    };
    let view = StagedView::new(vec![repo(LUNAR_VENDOR, ""), repo("acme", "acme")]);
    let job = |inside: &[(&str, &str)]| {
        ScanJob::of(
            Units {
                inside: inside
                    .iter()
                    .map(|(id, vendor)| (id.to_string(), vendor.to_string()))
                    .collect(),
                ..Units::default()
            },
            None,
            None,
        )
    };
    // `include/acme/x` is acme's; `include` would be lunar's, and holds it.
    let Err(err) = job(&[("include", LUNAR_VENDOR), ("include/acme/x", "acme")]).scan(&view) else {
        panic!("features at one path are refused");
    };
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "vendor.not_supported", "{err:#}");
    assert!(
        format!("{err:#}").contains(
            "would read feature include/acme/x of repository acme inside feature include of repository lunar"
        ),
        "{err:#}"
    );
    // Features of two repositories at paths of their own get past it (to
    // the missing plugin of this job).
    let Err(err) = job(&[("core/a", LUNAR_VENDOR), ("acme/b", "acme")]).scan(&view) else {
        panic!("a job without a plugin cannot scan");
    };
    assert!(
        format!("{err:#}").contains("has units but no plugin"),
        "{err:#}"
    );
}
