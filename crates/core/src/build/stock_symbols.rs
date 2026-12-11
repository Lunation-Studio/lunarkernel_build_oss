// SPDX-License-Identifier: Apache-2.0
//! The symbol versions of the stock modules a feature imports from
//! (`[stock] uses`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::build::embed::stock_files;
use crate::build::feature::{MANIFEST_FILE, PlannedFeature};
use crate::build::problem::{Problem, codes};
use crate::config::FeatureMode;
use crate::device::modules;
use crate::kmi::modcheck::{self, CheckContext, ModuleFile, ModuleInfo};
use crate::kmi::{self, Export};

/// `Module.symvers` lines for the exports of a stock module
/// (`ko_symvers.py`): CRC, symbol, module, export kind.
pub fn stock_symvers(module: &str, data: &[u8]) -> Result<String> {
    use object::{Object, ObjectSection, ObjectSymbol, SymbolSection};
    let info = crate::kmi::modcheck::parse_module(data)?;
    let file = object::File::parse(data).context("not a readable ELF object")?;
    let mut gpl = BTreeSet::new();
    for symbol in file.symbols() {
        let Ok(name) = symbol.name() else { continue };
        let Some(export) = name.strip_prefix("__ksymtab_") else {
            continue;
        };
        if let SymbolSection::Section(index) = symbol.section()
            && file
                .section_by_index(index)
                .ok()
                .and_then(|s| s.name().ok().map(|n| n == "__ksymtab_gpl"))
                == Some(true)
        {
            gpl.insert(export.to_string());
        }
    }
    let mut out = String::new();
    for (symbol, crc) in &info.exported {
        let crc = crc
            .as_deref()
            .ok_or_else(|| anyhow!("{module}: no CRC for {symbol}"))?;
        let kind = if gpl.contains(symbol) {
            "EXPORT_SYMBOL_GPL"
        } else {
            "EXPORT_SYMBOL"
        };
        out.push_str(&format!("{crc}\t{symbol}\t{module}\t{kind}\t\n"));
    }
    Ok(out)
}

/// The stock module set of a build's device, for the providers' symbol
/// versions.
#[derive(Debug, Clone)]
pub struct StockSet {
    pub name: String,
    /// `modules/<name>/` of `LUNAR_HOME`.
    pub dir: PathBuf,
    /// The KMI branch of the stock kernel (`meta.toml` `kmi` up to the
    /// first `:`), when the module set records it.
    pub kmi_branch: Option<String>,
}

/// Where the symbol versions of one stock provider come from, tried in
/// this order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A module built earlier in this build exports it: its
    /// `Module.symvers` is already passed to modpost.
    Built,
    /// The module of the stock set, which is on the build's KMI branch:
    /// these `Module.symvers` lines of its exports.
    Stock(String),
    /// No earlier module and no stock module set: the profile merges none
    /// (no device, or its stock set is not installed), so there is nothing
    /// to check against. The module is built as for [`Source::Missing`].
    Unchecked(String),
    /// Neither, although a stock set is merged: why. The module is built as
    /// before, with only the feature's own `abi/external-imports.symvers`.
    Missing(String),
}

/// The stock providers of the module of host feature `module`: the
/// `[stock] uses` of the feature and of the module features
/// built into it (`contribute`), in that order, each once.
pub fn providers_of(planned: &[PlannedFeature], module: &str) -> Vec<String> {
    let mut providers: Vec<String> = Vec::new();
    for feature in planned.iter().filter(|f| {
        f.mode == FeatureMode::Module && (f.spec.name == module || f.spec.host() == Some(module))
    }) {
        for provider in &feature.spec.v2.manifest.stock.uses {
            if !providers.contains(provider) {
                providers.push(provider.clone());
            }
        }
    }
    providers
}

/// Where the symbol versions of `provider` come from for a build on KMI
/// branch `branch`: an earlier module of the build (`built`, normalized
/// module names), else the stock set when its kernel is on `branch` (the
/// CRCs of a stock module of another branch do not apply), else none.
pub fn resolve(
    provider: &str,
    built: &BTreeSet<String>,
    stock: Option<&StockSet>,
    branch: &str,
) -> Result<Source> {
    let name = modules::module_name(provider);
    if built.contains(&name) {
        return Ok(Source::Built);
    }
    let Some(stock) = stock else {
        return Ok(Source::Unchecked(
            "no earlier module of this build provides it and the profile merges no stock module set"
                .to_string(),
        ));
    };
    match stock.kmi_branch.as_deref() {
        Some(kmi) if kmi == branch => {}
        Some(kmi) => {
            return Ok(Source::Missing(format!(
                "no earlier module of this build provides it, and the stock kernel of module set {} is on {kmi}, not {branch}: its CRCs do not apply",
                stock.name
            )));
        }
        None => {
            return Ok(Source::Missing(format!(
                "no earlier module of this build provides it, and module set {} records no kmi",
                stock.name
            )));
        }
    }
    let Some(file) = stock_files(&stock.dir, &name)?.into_iter().next() else {
        return Ok(Source::Missing(format!(
            "no earlier module of this build provides it, and module set {} has no {name}.ko",
            stock.name
        )));
    };
    let data = fs::read(&file).with_context(|| format!("cannot read {}", file.display()))?;
    let symvers = stock_symvers(provider, &data).with_context(|| format!("{}", file.display()))?;
    Ok(Source::Stock(symvers))
}

/// `E-STOCK-SYMBOL` before a module is built: no symbol versions of
/// `provider` reach modpost although the build merges a stock set
/// ([`Source::Missing`]).
pub fn missing(feature: &str, provider: &str, why: &str) -> Problem {
    not_passed(codes::E_STOCK_SYMBOL, feature, provider, why)
}

/// `N-UNCHECKED` before a module is built: no symbol versions of `provider`
/// reach modpost because the build merges no stock set
/// ([`Source::Unchecked`]).
pub fn unchecked(feature: &str, provider: &str, why: &str) -> Problem {
    not_passed(codes::N_UNCHECKED, feature, provider, why)
}

fn not_passed(code: &'static str, feature: &str, provider: &str, why: &str) -> Problem {
    Problem::new(
        code,
        Some(feature),
        format!("{feature}/{MANIFEST_FILE}"),
        format!(
            "{feature}: the symbol versions of stock provider {provider} are not passed to modpost: {why}"
        ),
    )
}

/// `E-STOCK-SYMBOL` after a module is built: the symbols of module file
/// `file` (of `feature`) that `exports` (the kernel's, the modules built so
/// far, the stock providers' and the feature's own
/// `abi/external-imports.symvers`, [`module_check_exports`]) do not have, when `complete` (every
/// provider's versions were found), and the CRCs that differ from them.
/// The comparison is [`modcheck::evaluate`]'s.
pub fn check_module(
    feature: &str,
    file: &str,
    info: &ModuleInfo,
    exports: &BTreeMap<String, Export>,
    complete: bool,
) -> Vec<Problem> {
    let reports = modcheck::evaluate(
        &[ModuleFile {
            file: file.to_string(),
            size: 0,
            info: info.clone(),
        }],
        &CheckContext {
            exports,
            baseline: None,
            kernel_release: None,
        },
    );
    let mut problems = Vec::new();
    let Some(report) = reports.first() else {
        return problems;
    };
    let warn = |message: String| {
        Problem::new(
            codes::E_STOCK_SYMBOL,
            Some(feature),
            format!("{feature}/{MANIFEST_FILE}"),
            message,
        )
    };
    if complete && !report.unresolved.is_empty() {
        problems.push(warn(format!(
            "{feature}: {file} uses {} symbols that neither the kernel, a module of this build, its stock providers nor its abi/external-imports.symvers export: {}",
            report.unresolved.len(),
            report.unresolved.join(", ")
        )));
    }
    if !report.crc_mismatches.is_empty() {
        problems.push(warn(format!(
            "{feature}: {file} was built against {} symbol CRCs that differ from the kernel, the modules of this build, its stock providers or its abi/external-imports.symvers: {}",
            report.crc_mismatches.len(),
            report
                .crc_mismatches
                .iter()
                .map(|c| format!("{} (built {}, exported {})", c.symbol, c.new, c.old))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    problems
}

/// The exports [`check_module`] compares a module against: `known` (the
/// kernel's and the modules built so far), then `stock` (its stock
/// providers'), then `external_imports` (the text of its own
/// `abi/external-imports.symvers` files). An earlier source wins.
pub fn check_exports(
    known: &BTreeMap<String, Export>,
    stock: &BTreeMap<String, Export>,
    external_imports: &str,
) -> BTreeMap<String, Export> {
    let mut exports = known.clone();
    for (symbol, export) in stock {
        exports
            .entry(symbol.clone())
            .or_insert_with(|| export.clone());
    }
    for (symbol, export) in kmi::parse_symvers(external_imports) {
        exports.entry(symbol).or_insert(export);
    }
    exports
}

/// [`check_exports`] for the feature staged in `dir`, with the text of its
/// own `abi/external-imports.symvers` files (`imports`, relative to `dir`).
pub fn module_check_exports(
    dir: &Path,
    imports: &[PathBuf],
    known: &BTreeMap<String, Export>,
    stock: &BTreeMap<String, Export>,
) -> Result<BTreeMap<String, Export>> {
    let mut text = String::new();
    for path in imports {
        let path = dir.join(path);
        text.push_str(
            &fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?,
        );
        text.push('\n');
    }
    Ok(check_exports(known, stock, &text))
}

/// The exports of a module file, as `Module.symvers` entries of `module`.
pub fn module_exports(module: &str, info: &ModuleInfo) -> BTreeMap<String, Export> {
    info.exported
        .iter()
        .filter_map(|(symbol, crc)| {
            Some((
                symbol.clone(),
                Export {
                    crc: kmi::normalize_crc(crc.as_deref()?),
                    module: module.to_string(),
                    kind: String::new(),
                    namespace: String::new(),
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kmi::modcheck::synth::{Synthetic, build};

    const BRANCH: &str = "android17-6.18";

    /// A module set directory with `vendor_dlkm/hwid.ko`, which exports
    /// `hwid_get` with CRC 0x1234.
    fn stock_set(name: &str, kmi: Option<&str>) -> StockSet {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/stock-symbols-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("vendor_dlkm")).unwrap();
        fs::write(
            dir.join("vendor_dlkm/hwid.ko"),
            build(&Synthetic {
                exports: vec![("hwid_get", 0x1234)],
                ..Default::default()
            }),
        )
        .unwrap();
        StockSet {
            name: "d-1.0".to_string(),
            dir,
            kmi_branch: kmi.map(str::to_string),
        }
    }

    #[test]
    fn an_earlier_module_of_the_build_provides_first() {
        let built = BTreeSet::from(["hwid".to_string()]);
        let set = stock_set("built", Some(BRANCH));
        assert_eq!(
            resolve("hwid", &built, Some(&set), BRANCH).unwrap(),
            Source::Built
        );
        assert_eq!(
            resolve("hwid", &built, None, BRANCH).unwrap(),
            Source::Built
        );
    }

    #[test]
    fn a_stock_set_on_the_build_branch_provides_next() {
        let set = stock_set("stock", Some(BRANCH));
        assert_eq!(
            resolve("hwid", &BTreeSet::new(), Some(&set), BRANCH).unwrap(),
            Source::Stock("0x00001234\thwid_get\thwid\tEXPORT_SYMBOL\t\n".to_string())
        );
    }

    #[test]
    fn otherwise_the_provider_is_missing_and_why() {
        let none = BTreeSet::new();
        let why = |source: Source| match source {
            Source::Missing(why) => why,
            other => panic!("{other:?}"),
        };
        let other = stock_set("other-branch", Some("android14-6.1"));
        assert_eq!(
            why(resolve("hwid", &none, Some(&other), BRANCH).unwrap()),
            "no earlier module of this build provides it, and the stock kernel of module set d-1.0 is on android14-6.1, not android17-6.18: its CRCs do not apply"
        );
        // Without a stock set there is nothing to check against.
        assert_eq!(
            resolve("hwid", &none, None, BRANCH).unwrap(),
            Source::Unchecked(
                "no earlier module of this build provides it and the profile merges no stock module set"
                    .to_string()
            )
        );
        let set = stock_set("absent", Some(BRANCH));
        assert!(
            why(resolve("gone", &none, Some(&set), BRANCH).unwrap())
                .ends_with("module set d-1.0 has no gone.ko")
        );
        let unknown = stock_set("no-kmi", None);
        assert!(
            why(resolve("hwid", &none, Some(&unknown), BRANCH).unwrap())
                .ends_with("module set d-1.0 records no kmi")
        );
        assert_eq!(
            missing("f", "hwid", "why").to_string(),
            "E-STOCK-SYMBOL error f/manifest.toml f: the symbol versions of stock provider hwid are not passed to modpost: why"
        );
        assert_eq!(
            unchecked("f", "hwid", "why").to_string(),
            "N-UNCHECKED note f/manifest.toml f: the symbol versions of stock provider hwid are not passed to modpost: why"
        );
    }

    fn consumer() -> ModuleInfo {
        modcheck::parse_module(&build(&Synthetic {
            undefined: vec!["printk", "hwid_get", "nowhere"],
            versions: vec![(0x11, "printk"), (0x5678, "hwid_get")],
            modinfo: vec!["depends=hwid"],
            ..Default::default()
        }))
        .unwrap()
    }

    fn exports(hwid_crc: &str) -> BTreeMap<String, Export> {
        kmi::parse_symvers(&format!(
            "0x00000011\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n{hwid_crc}\thwid_get\thwid\tEXPORT_SYMBOL\t\n"
        ))
    }

    #[test]
    fn a_symbol_nobody_exports_is_reported_when_every_provider_was_found() {
        let problems: Vec<String> =
            check_module("f", "f.ko", &consumer(), &exports("0x5678"), true)
                .iter()
                .map(ToString::to_string)
                .collect();
        assert_eq!(
            problems,
            [
                "E-STOCK-SYMBOL error f/manifest.toml f: f.ko uses 1 symbols that neither the kernel, a module of this build, its stock providers nor its abi/external-imports.symvers export: nowhere"
            ]
        );
        // A provider without versions: its symbols are not known, so a
        // missing one says nothing.
        assert!(check_module("f", "f.ko", &consumer(), &exports("0x5678"), false).is_empty());
    }

    #[test]
    fn a_symbol_from_the_features_own_imports_is_not_reported() {
        // The kernel exports printk, the stock provider hwid_get, and the
        // feature's abi/external-imports.symvers the remaining symbol.
        let known = kmi::parse_symvers("0x00000011\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n");
        let stock = kmi::parse_symvers("0x00005678\thwid_get\thwid\tEXPORT_SYMBOL\t\n");
        let imports = "0x00000022\tnowhere\tother\tEXPORT_SYMBOL\t\n";
        let exports = check_exports(&known, &stock, imports);
        assert_eq!(
            check_module("f", "f.ko", &consumer(), &exports, true),
            Vec::new()
        );
        assert_eq!(exports["printk"].module, "vmlinux");
        assert_eq!(exports["hwid_get"].module, "hwid");
    }

    #[test]
    fn a_staged_feature_s_imports_files_are_read_for_the_check() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/stock-symbols-tests/imports");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("external-imports.symvers"),
            "0x00000022\tnowhere\tother\tEXPORT_SYMBOL\t\n",
        )
        .unwrap();
        let known = kmi::parse_symvers("0x00000011\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n");
        let stock = kmi::parse_symvers("0x00005678\thwid_get\thwid\tEXPORT_SYMBOL\t\n");
        let imports = [PathBuf::from("external-imports.symvers")];
        let exports = module_check_exports(&dir, &imports, &known, &stock).unwrap();
        assert_eq!(
            check_module("f", "f.ko", &consumer(), &exports, true),
            Vec::new()
        );
        // Without the file, its symbol is reported.
        let exports = module_check_exports(&dir, &[], &known, &stock).unwrap();
        assert_eq!(
            check_module("f", "f.ko", &consumer(), &exports, true).len(),
            1
        );
        assert!(module_check_exports(&dir, &[PathBuf::from("absent")], &known, &stock).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crc_that_differs_from_the_provider_is_reported() {
        let problems: Vec<String> =
            check_module("f", "f.ko", &consumer(), &exports("0x9999"), false)
                .iter()
                .map(ToString::to_string)
                .collect();
        assert_eq!(
            problems,
            [
                "E-STOCK-SYMBOL error f/manifest.toml f: f.ko was built against 1 symbol CRCs that differ from the kernel, the modules of this build, its stock providers or its abi/external-imports.symvers: hwid_get (built 0x00005678, exported 0x00009999)"
            ]
        );
    }

    #[test]
    fn module_exports_are_symvers_entries() {
        let info = modcheck::parse_module(&build(&Synthetic {
            exports: vec![("hwid_get", 0x1234)],
            ..Default::default()
        }))
        .unwrap();
        let exports = module_exports("hwid", &info);
        assert_eq!(exports["hwid_get"].crc, "0x00001234");
        assert_eq!(exports["hwid_get"].module, "hwid");
    }
}
