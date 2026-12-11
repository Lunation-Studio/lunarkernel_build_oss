// SPDX-License-Identifier: Apache-2.0
pub mod abi_surface;
pub mod crc_pins;
pub mod export_gate;
pub mod funcdiff;
pub(crate) mod generated_glue;
pub mod kernel_imports;
pub mod kernel_types;
pub mod kernelinfo;
pub mod kocompare;
pub mod legacy_symbol_gate;
pub mod markers;
pub mod modcheck;
pub mod pins;
pub(crate) mod rust_imports;
pub mod scan;
pub mod signature;
pub mod slot_gate;
pub mod trace_gen;
pub mod unsafe_source;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::kmi::modcheck::ModuleReport;

pub const TREE_DIR: &str = "kmi/tree";
pub const SYMVERS_NAMES: &[&str] = &["vmlinux.symvers", "Module.symvers"];
pub const REPORT_FILE: &str = "kmi.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    pub crc: String,
    pub module: String,
    pub kind: String,
    pub namespace: String,
}

pub fn normalize_crc(value: &str) -> String {
    let digits = value
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    match u32::from_str_radix(digits, 16) {
        Ok(crc) => format!("0x{crc:08x}"),
        Err(_) => value.trim().to_ascii_lowercase(),
    }
}

pub fn parse_symvers(text: &str) -> BTreeMap<String, Export> {
    let mut exports = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split('\t');
        let (Some(crc), Some(name), Some(module)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        exports.insert(
            name.to_string(),
            Export {
                crc: normalize_crc(crc),
                module: module.to_string(),
                kind: fields.next().unwrap_or("").to_string(),
                namespace: fields.next().unwrap_or("").to_string(),
            },
        );
    }
    exports
}

pub fn parse_stg(text: &str) -> BTreeMap<String, String> {
    let mut symbols = BTreeMap::new();
    let mut inside = false;
    let mut name: Option<String> = None;
    let mut crc: Option<String> = None;
    for line in text.lines() {
        if !inside {
            if line.trim_end() == "elf_symbol {" {
                inside = true;
                name = None;
                crc = None;
            }
            continue;
        }
        if line.trim_end() == "}" {
            inside = false;
            if let (Some(name), Some(crc)) = (name.take(), crc.take()) {
                symbols.insert(name, crc);
            }
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "name" => {
                name = value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .map(str::to_string)
            }
            "crc" => crc = Some(normalize_crc(value)),
            _ => {}
        }
    }
    symbols
}

pub fn parse_symbol_list(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter(|line| {
            line.strip_prefix("  ")
                .and_then(|rest| rest.chars().next())
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        })
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub symbol: String,
    pub old: String,
    pub new: String,
}

/// An export whose CRC a feature sets on purpose (manifest.toml `[abi] crc_overrides`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcOverride {
    pub symbol: String,
    pub crc: String,
    pub feature: String,
}

/// A symbol the official comparison left to a feature's [`CrcOverride`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overridden {
    pub symbol: String,
    pub official: String,
    pub built: String,
    pub feature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficialReport {
    pub stg_symbols: usize,
    pub exports: usize,
    pub compared: usize,
    pub matched: usize,
    pub mismatches: Vec<Change>,
    pub missing: Vec<String>,
    #[serde(default)]
    pub overridden: Vec<Overridden>,
}

pub fn compare_official(
    stg: &BTreeMap<String, String>,
    exports: &BTreeMap<String, Export>,
    overrides: &[CrcOverride],
) -> OfficialReport {
    let mut report = OfficialReport {
        stg_symbols: stg.len(),
        exports: exports.len(),
        compared: 0,
        matched: 0,
        mismatches: Vec::new(),
        missing: Vec::new(),
        overridden: Vec::new(),
    };
    for (symbol, expected) in stg {
        match exports.get(symbol) {
            None => report.missing.push(symbol.clone()),
            Some(export) => {
                report.compared += 1;
                // evaluate() checks the export against the declared CRC
                if let Some(o) = overrides.iter().find(|o| &o.symbol == symbol) {
                    report.overridden.push(Overridden {
                        symbol: symbol.clone(),
                        official: expected.clone(),
                        built: export.crc.clone(),
                        feature: o.feature.clone(),
                    });
                } else if &export.crc == expected {
                    report.matched += 1;
                } else {
                    report.mismatches.push(Change {
                        symbol: symbol.clone(),
                        old: expected.clone(),
                        new: export.crc.clone(),
                    });
                }
            }
        }
    }
    report
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineReport {
    pub baseline_exports: usize,
    pub exports: usize,
    pub crc_changed: Vec<Change>,
    pub removed: Vec<String>,
    pub module_changed: Vec<Change>,
    pub type_changed: Vec<Change>,
    pub added: Vec<String>,
}

pub fn compare_baseline(
    baseline: &BTreeMap<String, Export>,
    exports: &BTreeMap<String, Export>,
) -> BaselineReport {
    let mut report = BaselineReport {
        baseline_exports: baseline.len(),
        exports: exports.len(),
        crc_changed: Vec::new(),
        removed: Vec::new(),
        module_changed: Vec::new(),
        type_changed: Vec::new(),
        added: Vec::new(),
    };
    for (symbol, old) in baseline {
        let Some(new) = exports.get(symbol) else {
            report.removed.push(symbol.clone());
            continue;
        };
        let change = |old: &str, new: &str| Change {
            symbol: symbol.clone(),
            old: old.to_string(),
            new: new.to_string(),
        };
        if old.crc != new.crc {
            report.crc_changed.push(change(&old.crc, &new.crc));
        }
        if old.module != new.module {
            report.module_changed.push(change(&old.module, &new.module));
        }
        if old.kind != new.kind {
            report.type_changed.push(change(&old.kind, &new.kind));
        }
    }
    report.added = exports
        .keys()
        .filter(|symbol| !baseline.contains_key(*symbol))
        .cloned()
        .collect();
    report
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolListReport {
    pub file: String,
    pub listed: usize,
    pub missing: Vec<String>,
}

pub fn check_symbol_list(
    file: &str,
    listed: &BTreeSet<String>,
    exports: &BTreeMap<String, Export>,
) -> SymbolListReport {
    SymbolListReport {
        file: file.to_string(),
        listed: listed.len(),
        missing: listed
            .iter()
            .filter(|symbol| !exports.contains_key(*symbol))
            .cloned()
            .collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KmiReport {
    pub passed: bool,
    pub symvers: String,
    pub failures: Vec<String>,
    pub official: Option<OfficialReport>,
    pub baseline_dir: Option<String>,
    pub baseline: Option<BaselineReport>,
    pub symbol_lists: Vec<SymbolListReport>,
    #[serde(default)]
    pub modules: Vec<ModuleReport>,
    pub notes: Vec<String>,
    /// Problems that do not fail the check: `E-BIND` findings of the
    /// features' `[boot] binds` that an adjustment lowered to warning
    /// level. At error level they are `failures`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The findings of the build checks that the adjustments hid (code →
    /// count).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub suppressed: BTreeMap<String, usize>,
}

impl KmiReport {
    /// Adds formatted findings of the checks around the KMI check
    /// (`<code> <level> ...`): an error fails the check, a warning and a
    /// note are kept apart, and a hidden one is only counted.
    pub fn add_findings(&mut self, lines: impl IntoIterator<Item = String>) {
        for line in lines {
            if let Some(code) = crate::build::levels::line_code(&line)
                && crate::build::levels::hidden(code)
            {
                *self.suppressed.entry(code.to_string()).or_default() += 1;
                continue;
            }
            match crate::build::problem::diagnostic_level(&line) {
                crate::build::problem::Level::Error => {
                    self.failures.push(line);
                    self.passed = false;
                }
                crate::build::problem::Level::Warning => self.warnings.push(line),
                crate::build::problem::Level::Note => self.notes.push(line),
            }
        }
    }
}

pub struct Inputs<'a> {
    pub symvers_name: &'a str,
    pub symvers: &'a str,
    pub stg_name: &'a str,
    pub stg: Option<&'a str>,
    pub baseline: Option<(&'a str, &'a str)>,
    pub symbol_lists: Vec<(String, String)>,
    pub crc_overrides: &'a [CrcOverride],
}

pub fn evaluate(inputs: &Inputs) -> KmiReport {
    let exports = parse_symvers(inputs.symvers);
    let mut failures = Vec::new();
    let mut notes = Vec::new();
    for o in inputs.crc_overrides {
        match exports.get(&o.symbol) {
            Some(export) if export.crc == o.crc => {}
            Some(export) => failures.push(format!(
                "feature {} declares CRC {} for {}, but the build exports {}",
                o.feature, o.crc, o.symbol, export.crc
            )),
            None => failures.push(format!(
                "feature {} declares the CRC of {}, which this build does not export",
                o.feature, o.symbol
            )),
        }
    }
    let official = inputs.stg.map(|text| {
        let report = compare_official(&parse_stg(text), &exports, inputs.crc_overrides);
        if !report.mismatches.is_empty() {
            failures.push(format!(
                "{} exported symbols have a CRC different from {}",
                report.mismatches.len(),
                inputs.stg_name
            ));
        }
        report
    });
    if official.is_none() {
        notes.push(format!(
            "no official CRC reference ({} is not in the source tree)",
            inputs.stg_name
        ));
    }
    let baseline = inputs.baseline.map(|(_, text)| {
        let report = compare_baseline(&parse_symvers(text), &exports);
        for (count, what) in [
            (report.crc_changed.len(), "changed their CRC"),
            (report.removed.len(), "are no longer exported"),
            (report.module_changed.len(), "changed the exporting module"),
            (report.type_changed.len(), "changed the export type"),
        ] {
            if count > 0 {
                failures.push(format!("{count} symbols {what} compared with the baseline"));
            }
        }
        report
    });
    let symbol_lists = inputs
        .symbol_lists
        .iter()
        .map(|(file, text)| check_symbol_list(file, &parse_symbol_list(text), &exports))
        .collect();
    KmiReport {
        passed: failures.is_empty(),
        symvers: inputs.symvers_name.to_string(),
        failures,
        official,
        baseline_dir: inputs.baseline.map(|(dir, _)| dir.to_string()),
        baseline,
        symbol_lists,
        modules: Vec::new(),
        notes,
        warnings: Vec::new(),
        suppressed: BTreeMap::new(),
    }
}

pub fn find_symvers(dir: &Path) -> Option<PathBuf> {
    SYMVERS_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

pub fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

type SymbolLists = (Vec<(String, String)>, Vec<String>);

fn read_symbol_lists(tree: &Path, entries: &[String]) -> Result<SymbolLists> {
    let mut lists = Vec::new();
    let mut missing = Vec::new();
    for entry in entries {
        let path = tree.join(entry);
        if path.is_dir() {
            let mut files = Vec::new();
            collect_files(&path, &mut files)?;
            files.sort();
            if files.is_empty() {
                missing.push(entry.clone());
            }
            for file in files {
                let name = file
                    .strip_prefix(tree)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .into_owned();
                let text = fs::read_to_string(&file)
                    .with_context(|| format!("cannot read {}", file.display()))?;
                lists.push((name, text));
            }
        } else {
            match read_optional(&path)? {
                Some(text) => lists.push((entry.clone(), text)),
                None => missing.push(entry.clone()),
            }
        }
    }
    Ok((lists, missing))
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

pub fn check_dir(
    dir: &Path,
    baseline_dir: Option<&Path>,
    stg_name: &str,
    symbol_lists: &[String],
    crc_overrides: &[CrcOverride],
) -> Result<KmiReport> {
    let Some(symvers_path) = find_symvers(dir) else {
        bail!(
            "{} has no {} (is it a finished build?)",
            dir.display(),
            SYMVERS_NAMES.join(" or ")
        );
    };
    let symvers = fs::read_to_string(&symvers_path)
        .with_context(|| format!("cannot read {}", symvers_path.display()))?;
    let tree = dir.join(TREE_DIR);
    let stg = read_optional(&tree.join(stg_name))?;
    let baseline = match baseline_dir {
        Some(base) => {
            let Some(path) = find_symvers(base) else {
                bail!("baseline {} has no symvers file", base.display());
            };
            let text = fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            Some((base.display().to_string(), text))
        }
        None => None,
    };
    let (lists, missing_files) = read_symbol_lists(&tree, symbol_lists)?;
    let mut report = evaluate(&Inputs {
        symvers_name: symvers_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("symvers"),
        symvers: &symvers,
        stg_name,
        stg: stg.as_deref(),
        baseline: baseline.as_ref().map(|(d, t)| (d.as_str(), t.as_str())),
        symbol_lists: lists,
        crc_overrides,
    });
    for file in missing_files {
        report
            .notes
            .push(format!("symbol list {file} is not in the source tree"));
    }
    let exports = parse_symvers(&symvers);
    let baseline_exports = baseline.as_ref().map(|(_, text)| parse_symvers(text));
    report.modules = modcheck::check_dir(dir, &exports, baseline_exports.as_ref())?;
    for module in &report.modules {
        report.failures.extend(module.failures.iter().cloned());
        if !module.signed {
            report
                .notes
                .push(format!("module {} has no appended signature", module.file));
        }
    }
    report.passed = report.failures.is_empty();
    Ok(report)
}

pub fn write_report(dir: &Path, report: &KmiReport) -> Result<PathBuf> {
    let path = dir.join(REPORT_FILE);
    fs::write(&path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn findings_at_error_level_fail_the_check_and_hidden_ones_are_counted() {
        let levels = crate::build::levels::Levels::new(false)
            .with_cli(&[], &["N-UNCHECKED".to_string()])
            .unwrap();
        crate::build::levels::scoped(levels, || {
            let mut report = evaluate(&Inputs {
                symvers_name: "Module.symvers",
                symvers: "",
                stg_name: "abi.stg",
                stg: None,
                baseline: None,
                symbol_lists: Vec::new(),
                crc_overrides: &[],
            });
            let notes = report.notes.len();
            assert!(report.passed);
            report.add_findings([
                "E-STOCK-SYMBOL error a/manifest.toml a: x".to_string(),
                "E-PATCH-OVERLAP warning a.patch: y".to_string(),
                "N-UNCHECKED note modules/m.ko: z".to_string(),
                "N-STOCK note s: n".to_string(),
            ]);
            assert!(!report.passed);
            assert_eq!(
                report.failures,
                ["E-STOCK-SYMBOL error a/manifest.toml a: x"]
            );
            assert_eq!(report.warnings, ["E-PATCH-OVERLAP warning a.patch: y"]);
            assert_eq!(report.notes.len(), notes + 1);
            assert_eq!(
                report.suppressed,
                BTreeMap::from([("N-UNCHECKED".to_string(), 1)])
            );
        });
    }

    const STG: &str = r#"version: 0x2
elf_symbol {
  id: 0xd5cb4002
  name: "ANDROID_GKI_struct_dwc3"
  is_defined: true
  symbol_type: OBJECT
  crc: 0xc1a5e6eb
}
elf_symbol {
  id: 0x2dddbe52
  name: "I_BDEV"
  is_defined: true
  crc: 0x0c8597fa
  full_name: "I_BDEV"
}
elf_symbol {
  id: 0x1
  name: "no_crc"
}
elf_symbol {
  id: 0x2
  name: "kfree"
  crc: 0xDEADBEEF
}
"#;

    const SYMVERS: &str = "0x0c8597fa\tI_BDEV\tvmlinux\tEXPORT_SYMBOL\t\n\
        0xdeadbee0\tkfree\tvmlinux\tEXPORT_SYMBOL\t\n\
        0x00000001\textra\tvmlinux\tEXPORT_SYMBOL_GPL\t\n";

    #[test]
    fn parses_stg_symbols() {
        let stg = parse_stg(STG);
        assert_eq!(stg.len(), 3);
        assert_eq!(stg["I_BDEV"], "0x0c8597fa");
        assert_eq!(stg["kfree"], "0xdeadbeef");
        assert!(!stg.contains_key("no_crc"));
    }

    #[test]
    fn parses_symvers_and_lists() {
        let exports = parse_symvers(SYMVERS);
        assert_eq!(exports.len(), 3);
        assert_eq!(exports["extra"].kind, "EXPORT_SYMBOL_GPL");
        assert_eq!(exports["I_BDEV"].module, "vmlinux");
        let list =
            "[abi_symbol_list]\n# comment\n  kfree\n  extra\n  _raw_spin_lock\n\nnot_indented\n";
        let symbols = parse_symbol_list(list);
        assert_eq!(
            symbols.into_iter().collect::<Vec<_>>(),
            ["_raw_spin_lock", "extra", "kfree"]
        );
    }

    #[test]
    fn official_comparison_separates_mismatch_and_missing() {
        let report = compare_official(&parse_stg(STG), &parse_symvers(SYMVERS), &[]);
        assert_eq!(report.stg_symbols, 3);
        assert_eq!(report.compared, 2);
        assert_eq!(report.matched, 1);
        assert_eq!(
            report.mismatches,
            [Change {
                symbol: "kfree".to_string(),
                old: "0xdeadbeef".to_string(),
                new: "0xdeadbee0".to_string(),
            }]
        );
        assert_eq!(report.missing, ["ANDROID_GKI_struct_dwc3"]);
    }

    #[test]
    fn baseline_comparison() {
        let old = parse_symvers(
            "0x1\ta\tvmlinux\tEXPORT_SYMBOL\t\n0x2\tb\tvmlinux\tEXPORT_SYMBOL\t\n0x3\tc\tvmlinux\tEXPORT_SYMBOL\t\n0x4\td\tvmlinux\tEXPORT_SYMBOL\t\n0x5\te\tvmlinux\tEXPORT_SYMBOL\t\n",
        );
        let new = parse_symvers(
            "0x1\ta\tvmlinux\tEXPORT_SYMBOL\t\n0x9\tb\tvmlinux\tEXPORT_SYMBOL\t\n0x3\tc\tmod\tEXPORT_SYMBOL\t\n0x4\td\tvmlinux\tEXPORT_SYMBOL_GPL\t\n0x6\tf\tvmlinux\tEXPORT_SYMBOL\t\n",
        );
        let report = compare_baseline(&old, &new);
        assert_eq!(report.crc_changed.len(), 1);
        assert_eq!(report.crc_changed[0].symbol, "b");
        assert_eq!(report.removed, ["e"]);
        assert_eq!(report.module_changed[0].symbol, "c");
        assert_eq!(report.type_changed[0].symbol, "d");
        assert_eq!(report.added, ["f"]);
    }

    #[test]
    fn evaluate_fails_on_crc_changes_but_not_on_missing_or_added() {
        let list = "[abi_symbol_list]\n  kfree\n  vanished\n".to_string();
        let ok = evaluate(&Inputs {
            symvers_name: "vmlinux.symvers",
            symvers: "0x0c8597fa\tI_BDEV\tvmlinux\tEXPORT_SYMBOL\t\n0xdeadbeef\tkfree\tvmlinux\tEXPORT_SYMBOL\t\n0x7\tnew\tvmlinux\tEXPORT_SYMBOL\t\n",
            stg_name: "android/abi_gki_aarch64.stg",
            stg: Some(STG),
            baseline: Some((
                "base",
                "0x0c8597fa\tI_BDEV\tvmlinux\tEXPORT_SYMBOL\t\n0xdeadbeef\tkfree\tvmlinux\tEXPORT_SYMBOL\t\n",
            )),
            symbol_lists: vec![("android/abi_gki_aarch64".to_string(), list)],
            crc_overrides: &[],
        });
        assert!(ok.passed, "{:?}", ok.failures);
        assert_eq!(ok.official.as_ref().unwrap().missing.len(), 1);
        assert_eq!(ok.baseline.as_ref().unwrap().added, ["new"]);
        assert_eq!(ok.symbol_lists[0].missing, ["vanished"]);

        let bad = evaluate(&Inputs {
            symvers_name: "vmlinux.symvers",
            symvers: SYMVERS,
            stg_name: "android/abi_gki_aarch64.stg",
            stg: Some(STG),
            baseline: Some((
                "base",
                "0x1\textra\tvmlinux\tEXPORT_SYMBOL_GPL\t\n0x2\tgone\tvmlinux\tEXPORT_SYMBOL\t\n",
            )),
            symbol_lists: Vec::new(),
            crc_overrides: &[],
        });
        assert!(!bad.passed);
        assert_eq!(bad.failures.len(), 2, "{:?}", bad.failures);
    }

    #[test]
    fn a_crc_override_replaces_the_official_value_of_its_symbol_only() {
        let overrides = |crc: &str| {
            vec![CrcOverride {
                symbol: "kfree".to_string(),
                crc: crc.to_string(),
                feature: "f".to_string(),
            }]
        };
        let inputs = |overrides| Inputs {
            symvers_name: "vmlinux.symvers",
            symvers: SYMVERS,
            stg_name: "android/abi_gki_aarch64.stg",
            stg: Some(STG),
            baseline: None,
            symbol_lists: Vec::new(),
            crc_overrides: overrides,
        };
        let declared = overrides("0xdeadbee0");
        let ok = evaluate(&inputs(&declared));
        assert!(ok.passed, "{:?}", ok.failures);
        let official = ok.official.unwrap();
        assert!(official.mismatches.is_empty());
        assert_eq!(official.matched, 1);
        assert_eq!(
            official.overridden,
            [Overridden {
                symbol: "kfree".to_string(),
                official: "0xdeadbeef".to_string(),
                built: "0xdeadbee0".to_string(),
                feature: "f".to_string(),
            }]
        );

        // the build must export exactly the declared value
        let other = overrides("0x00000002");
        let bad = evaluate(&inputs(&other));
        assert!(!bad.passed);
        assert!(
            bad.failures[0].contains("declares CRC 0x00000002 for kfree"),
            "{:?}",
            bad.failures
        );

        let absent = vec![CrcOverride {
            symbol: "absent".to_string(),
            crc: "0x00000001".to_string(),
            feature: "f".to_string(),
        }];
        let missing = evaluate(&inputs(&absent));
        assert_eq!(missing.failures.len(), 2, "{:?}", missing.failures);
        assert!(missing.failures[0].contains("does not export"));
    }

    #[test]
    fn missing_reference_is_a_note() {
        let report = evaluate(&Inputs {
            symvers_name: "Module.symvers",
            symvers: SYMVERS,
            stg_name: "android/abi_gki_aarch64.stg",
            stg: None,
            baseline: None,
            symbol_lists: Vec::new(),
            crc_overrides: &[],
        });
        assert!(report.passed);
        assert!(report.official.is_none());
        assert_eq!(report.notes.len(), 1);
        assert!(report.notes[0].contains("android/abi_gki_aarch64.stg"));
    }

    fn scratch_dist(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/kmi")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(TREE_DIR)).unwrap();
        fs::write(dir.join("vmlinux.symvers"), SYMVERS).unwrap();
        dir
    }

    #[test]
    fn check_dir_reads_the_stg_and_symbol_lists_from_the_configured_paths() {
        let dir = scratch_dist("paths");
        let tree = dir.join(TREE_DIR);
        fs::create_dir_all(tree.join("gki/aarch64/symbols")).unwrap();
        fs::write(tree.join("gki/aarch64/abi.stg"), STG).unwrap();
        fs::write(
            tree.join("gki/aarch64/symbols/base"),
            "[abi_symbol_list]\n  kfree\n  vanished\n",
        )
        .unwrap();
        fs::write(
            tree.join("gki/aarch64/symbols/qcom"),
            "[abi_symbol_list]\n  kfree\n",
        )
        .unwrap();
        let report = check_dir(
            &dir,
            None,
            "gki/aarch64/abi.stg",
            &["gki/aarch64/symbols".to_string()],
            &[],
        )
        .unwrap();
        assert!(report.official.is_some());
        let names: Vec<&str> = report
            .symbol_lists
            .iter()
            .map(|l| l.file.as_str())
            .collect();
        assert_eq!(
            names,
            ["gki/aarch64/symbols/base", "gki/aarch64/symbols/qcom"]
        );
        assert_eq!(report.symbol_lists[0].missing, ["vanished"]);

        let default = check_dir(&dir, None, "android/abi_gki_aarch64.stg", &[], &[]).unwrap();
        assert!(default.official.is_none());
        assert!(default.notes[0].contains("android/abi_gki_aarch64.stg"));
        let _ = fs::remove_dir_all(&dir);
    }
}
