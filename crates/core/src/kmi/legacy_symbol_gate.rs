// SPDX-License-Identifier: Apache-2.0
//! Build gates of the legacy export lookup of `rust/lunar`.
//!
//! `lunar_symbol_get_legacy()` returns a module's `EXPORT_SYMBOL` export to
//! built-in code only when the link-time list in vmlinux names it with that
//! module. The list is the bounded section `.lunar_symbol_get_allow` inside
//! `.rodata`, between `__start___lunar_symbol_get_allow` and
//! `__stop___lunar_symbol_get_allow`; each entry is two pointers, to the
//! symbol name and to the module name. The runtime provider's plugin reads
//! the entries from the image (`legacy` of its inspect answer); [`check_list`]
//! compares them with the `[abi] legacy_symbol_get` declarations of the
//! enabled built-in features.
//!
//! [`check_kcfi`] compares the kCFI type word in front of a feature's
//! functions with `[abi] kcfi_typeid`: the word is a hash of the prototype's
//! type names, so it catches a prototype that differs from the stock module
//! it has to match, which no run-time test on a fake provider can see.

use crate::build::rust_runtime::Runtime;
use crate::kmi::kocompare;
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The output section name the list must not get (it belongs in `.rodata`).
pub const SECTION: &str = ".lunar_symbol_get_allow";
pub const START: &str = "__start___lunar_symbol_get_allow";
pub const STOP: &str = "__stop___lunar_symbol_get_allow";
/// One entry of the list: the symbol and the module that must export it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub symbol: String,
    pub module: String,
}

impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.module, self.symbol)
    }
}

/// The `[abi] legacy_symbol_get` of one enabled built-in feature.
#[derive(Debug, Clone)]
pub struct Declaration {
    pub feature: String,
    /// `<module>:<symbol>` entries, as the vendor check accepted them.
    pub entries: Vec<String>,
}

fn config_has(config: &str, line: &str) -> bool {
    config.lines().any(|l| l.trim() == line)
}

/// Whether a `vmlinux.symvers` or `Module.symvers` text exports `symbol`
/// (`<crc>\t<symbol>\t<module>\t<kind>\t<namespace>` lines).
fn symvers_exports(symvers: &str, symbol: &str) -> bool {
    symvers
        .lines()
        .any(|line| line.split('\t').nth(1) == Some(symbol))
}

/// Compares the list `found` of the image (`None` when it has none, or
/// when the runtime provider's plugin did not read it) with the
/// declarations of the enabled built-in features, checks that legacy slots
/// can keep their provider pinned (`CONFIG_MODULE_FORCE_UNLOAD` off) and
/// that `symvers` does not export the lookup that the Rust runtime
/// `runtime` declares (`legacy_lookup`), which modules must not reach.
/// Without a runtime there is no lookup to check, but the list is still
/// compared: a declaration then fails the gate. Returns the number of
/// entries.
pub fn check_list(
    found: Option<Vec<Entry>>,
    symvers: &Path,
    config: &str,
    declared: &[Declaration],
    runtime: Option<&Runtime>,
) -> Result<usize> {
    if let Some(runtime) = runtime {
        let symvers = fs::read_to_string(symvers)
            .with_context(|| format!("cannot read {}", symvers.display()))?;
        let lookup = &runtime.declared.legacy_lookup;
        ensure!(
            !symvers_exports(&symvers, lookup),
            "legacy export list gate failed:\n  the kernel exports {lookup}; the lookup is for built-in code only and must stay unexported"
        );
    }
    let provider = runtime.map_or("the Rust runtime provider", |runtime| {
        runtime.feature.as_str()
    });
    compare(found, config, declared, provider)
}

/// Compares the list `found` with the declarations; `provider` is the
/// feature whose patch adds the list.
pub fn compare(
    found: Option<Vec<Entry>>,
    config: &str,
    declared: &[Declaration],
    provider: &str,
) -> Result<usize> {
    let mut expected: Vec<(Entry, &str)> = Vec::new();
    for declaration in declared {
        for entry in &declaration.entries {
            let (module, symbol) = entry
                .split_once(':')
                .with_context(|| format!("{}: malformed entry {entry:?}", declaration.feature))?;
            let entry = Entry {
                symbol: symbol.to_string(),
                module: module.to_string(),
            };
            expected.push((entry, &declaration.feature));
        }
    }
    let Some(mut found) = found else {
        ensure!(
            expected.is_empty(),
            "vmlinux has no legacy export list ({START} is missing), but {} declare(s) entries; is {provider}'s lookup patch applied?",
            expected
                .iter()
                .map(|(_, f)| *f)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(0);
    };
    let mut problems = Vec::new();
    let mut modules: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in &found {
        match modules.get(entry.symbol.as_str()) {
            Some(&module) if module != entry.module => problems.push(format!(
                "{} is listed for module {module} and for module {}; listings of one name must agree",
                entry.symbol, entry.module
            )),
            _ => {
                modules.insert(&entry.symbol, &entry.module);
            }
        }
    }
    let count = found.len();
    found.sort();
    expected.sort();
    let mut rest: Vec<Entry> = Vec::new();
    let mut found = found.into_iter().peekable();
    for (entry, feature) in &expected {
        while found.peek().is_some_and(|f| f < entry) {
            rest.extend(found.next());
        }
        if found.peek() == Some(entry) {
            found.next();
        } else {
            problems.push(format!(
                "{feature} declares {entry}, which the list in vmlinux does not hold"
            ));
        }
    }
    rest.extend(found);
    for entry in rest {
        problems.push(format!(
            "the list in vmlinux holds {entry}, which no enabled built-in feature declares in [abi] legacy_symbol_get"
        ));
    }
    if (count > 0 || !expected.is_empty()) && config_has(config, "CONFIG_MODULE_FORCE_UNLOAD=y") {
        problems.push(
            "CONFIG_MODULE_FORCE_UNLOAD=y: legacy slots keep their provider's module reference for the life of the kernel, which forced unloading breaks".to_string(),
        );
    }
    ensure!(
        problems.is_empty(),
        "legacy export list gate failed:\n  {}",
        problems.join("\n  ")
    );
    Ok(count)
}

/// What [`check_kcfi`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KcfiOutcome {
    /// Every declared function has the declared type word.
    Checked(usize),
    /// The kernel is built without kCFI, so there is no type word.
    NoKcfi,
}

fn objects(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            objects(&path, found)?;
        } else if name.ends_with(".o") && !name.ends_with(".mod.o") {
            found.push(path);
        }
    }
    Ok(())
}

/// Compares the kCFI type word of each `[abi] kcfi_typeid` function with
/// the objects the build left in `dir` (the feature's build directory).
/// Every definition found must carry the declared word, and there must be
/// at least one.
pub fn check_kcfi(
    dir: &Path,
    feature: &str,
    typeids: &BTreeMap<String, String>,
    config: &str,
) -> Result<KcfiOutcome> {
    if typeids.is_empty() {
        return Ok(KcfiOutcome::Checked(0));
    }
    if !config_has(config, "CONFIG_CFI_CLANG=y") && !config_has(config, "CONFIG_CFI=y") {
        return Ok(KcfiOutcome::NoKcfi);
    }
    let mut files = Vec::new();
    objects(dir, &mut files)?;
    files.sort();
    let mut problems = Vec::new();
    for (function, word) in typeids {
        let expected = word
            .strip_prefix("0x")
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .with_context(|| format!("{feature}: kcfi_typeid {function} = {word:?} is not hex"))?;
        let mut seen = 0;
        for file in &files {
            let definitions = kocompare::read_kcfi(file, |name| name == function)
                .with_context(|| format!("{feature}: cannot read {}", file.display()))?;
            for definition in definitions {
                seen += 1;
                match definition.reference.prefix_hash {
                    Some(hash) if hash == expected => {}
                    Some(hash) => problems.push(format!(
                        "{function} in {} has kCFI type word {hash:#010x}, [abi] kcfi_typeid says {word}",
                        file.display()
                    )),
                    None => problems.push(format!(
                        "{function} in {} has no kCFI type word in front of it",
                        file.display()
                    )),
                }
            }
        }
        if seen == 0 {
            problems.push(format!("no object in {} defines {function}", dir.display()));
        }
    }
    ensure!(
        problems.is_empty(),
        "{feature}: kCFI type word gate failed:\n  {}",
        problems.join("\n  ")
    );
    Ok(KcfiOutcome::Checked(typeids.len()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::build::rust_runtime::lunar;

    const STRINGS: [&str; 4] = [
        "panel_event_notifier_register",
        "panel_event_notifier",
        "panel_event_notifier_unregister",
        "lunar_test_no_such_module",
    ];

    /// The list of the entries `pairs` (indexes into [`STRINGS`]).
    fn found(pairs: &[(usize, usize)]) -> Option<Vec<Entry>> {
        Some(
            pairs
                .iter()
                .map(|&(symbol, module)| Entry {
                    symbol: STRINGS[symbol].to_string(),
                    module: STRINGS[module].to_string(),
                })
                .collect(),
        )
    }

    fn declared(entries: &[&str]) -> Vec<Declaration> {
        vec![Declaration {
            feature: "platform/panel_state".into(),
            entries: entries.iter().map(|e| e.to_string()).collect(),
        }]
    }

    #[test]
    fn an_image_without_a_list_has_no_declarations() {
        assert_eq!(compare(None, "", &[], "rust/lunar").unwrap(), 0);
        let err = compare(None, "", &declared(&["m:s"]), "rust/lunar")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no legacy export list"), "{err}");
        assert!(
            err.contains("is rust/lunar's lookup patch applied?"),
            "{err}"
        );
    }

    #[test]
    fn the_lookup_must_not_be_exported() {
        let symvers = "0x12345678\tsymbol_get\tvmlinux\tEXPORT_SYMBOL_GPL\t\n\
                       0x9abcdef0\tlunar_symbol_get_legacy_helper\tvmlinux\tEXPORT_SYMBOL\t\n";
        const LOOKUP: &str = "lunar_symbol_get_legacy";
        assert!(!symvers_exports(symvers, LOOKUP));
        let exported = format!("{symvers}0x0badcafe\t{LOOKUP}\tvmlinux\tEXPORT_SYMBOL\t\n");
        assert!(symvers_exports(&exported, LOOKUP));
        let dir = std::env::temp_dir().join(format!("lunar-legacy-gate-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vmlinux.symvers");
        fs::write(&path, symvers).unwrap();
        assert_eq!(
            check_list(found(&[]), &path, "", &[], Some(&lunar())).unwrap(),
            0
        );
        fs::write(&path, &exported).unwrap();
        let err = check_list(found(&[]), &path, "", &[], Some(&lunar()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("exports lunar_symbol_get_legacy"), "{err}");
        // A list with no entries is no excuse, and neither is no list (the
        // plugin did not read the image): the exported lookup fails both.
        for list in [found(&[]), None] {
            let err = check_list(list, &path, "", &[], Some(&lunar()))
                .unwrap_err()
                .to_string();
            assert!(err.contains("exports lunar_symbol_get_legacy"), "{err}");
        }
        // The lookup is the one the runtime declares: another runtime's
        // lookup name is the one that must stay unexported.
        let mut other = lunar();
        other.feature = "core/rt".to_string();
        other.declared.legacy_lookup = "rt_symbol_lookup".to_string();
        assert_eq!(
            check_list(found(&[]), &path, "", &[], Some(&other)).unwrap(),
            0
        );
        fs::write(
            &path,
            format!("{symvers}0x0badcafe\trt_symbol_lookup\tvmlinux\tEXPORT_SYMBOL\t\n"),
        )
        .unwrap();
        let err = check_list(found(&[]), &path, "", &[], Some(&other))
            .unwrap_err()
            .to_string();
        assert!(err.contains("exports rt_symbol_lookup"), "{err}");
        // An image without a list and a declaration fails, with or
        // without a runtime (the plugin did not read the image: absent).
        let err = check_list(None, &path, "", &declared(&["m:s"]), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no legacy export list"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_list_must_equal_the_declarations() {
        let register = "panel_event_notifier:panel_event_notifier_register";
        let unregister = "panel_event_notifier:panel_event_notifier_unregister";
        // One more in vmlinux than declared.
        let err = compare(
            found(&[(0, 1), (2, 1)]),
            "",
            &declared(&[register]),
            "rust/lunar",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&format!("holds {unregister}, which no enabled")),
            "{err}"
        );
        // Declared but not linked.
        let err = compare(
            found(&[(0, 1)]),
            "",
            &declared(&[register, unregister]),
            "rust/lunar",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&format!("declares {unregister}, which the list")),
            "{err}"
        );
        // Another module name.
        let err = compare(
            found(&[(0, 3)]),
            "",
            &declared(&["panel_event_notifier:panel_event_notifier_register"]),
            "rust/lunar",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("lunar_test_no_such_module:panel_event_notifier_register, which no"),
            "{err}"
        );
        // One name listed twice for two modules.
        let err = compare(
            found(&[(0, 1), (0, 3)]),
            "",
            &declared(&[
                register,
                "lunar_test_no_such_module:panel_event_notifier_register",
            ]),
            "rust/lunar",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("listings of one name must agree"), "{err}");
        // Twice for one module, declared twice: accepted.
        assert_eq!(
            compare(
                found(&[(0, 1), (0, 1)]),
                "",
                &declared(&[register, register]),
                "rust/lunar"
            )
            .unwrap(),
            2
        );
        // Forced unloading breaks pinned slots.
        let err = compare(
            found(&[(0, 1)]),
            "CONFIG_MODULE_FORCE_UNLOAD=y\n",
            &declared(&[register]),
            "rust/lunar",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("CONFIG_MODULE_FORCE_UNLOAD=y"), "{err}");
        assert_eq!(
            compare(
                found(&[]),
                "CONFIG_MODULE_FORCE_UNLOAD=y\n",
                &[],
                "rust/lunar"
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn kcfi_words_are_read_in_front_of_functions() {
        use object::write::{Object as WriteObject, Symbol, SymbolSection};
        let dir = std::env::temp_dir().join(format!("lunar-kcfi-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let mut obj = WriteObject::new(
            object::BinaryFormat::Elf,
            object::Architecture::Aarch64,
            object::Endianness::Little,
        );
        let text = obj.section_id(object::write::StandardSection::Text);
        let mut code = 0x9157_a80fu32.to_le_bytes().to_vec();
        code.extend_from_slice(&0xd65f_03c0u32.to_le_bytes());
        obj.append_section_data(text, &code, 4);
        for (name, value, kind) in [
            ("$d.0", 0, object::SymbolKind::Label),
            ("$x.1", 4, object::SymbolKind::Label),
            ("panel_event_notifier_register", 4, object::SymbolKind::Text),
        ] {
            obj.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value,
                size: if kind == object::SymbolKind::Text {
                    4
                } else {
                    0
                },
                kind,
                scope: object::SymbolScope::Compilation,
                weak: false,
                section: SymbolSection::Section(text),
                flags: object::SymbolFlags::None,
            });
        }
        fs::write(dir.join("sub/panel_event_notifier.o"), obj.write().unwrap()).unwrap();
        fs::write(dir.join("panel_event_notifier.mod.o"), b"not an object").unwrap();
        let cfi = "CONFIG_CFI_CLANG=y\n";
        let ids = |word: &str| {
            BTreeMap::from([(
                "panel_event_notifier_register".to_string(),
                word.to_string(),
            )])
        };
        assert_eq!(
            check_kcfi(&dir, "t", &ids("0x9157a80f"), cfi).unwrap(),
            KcfiOutcome::Checked(1)
        );
        let err = check_kcfi(&dir, "t", &ids("0x40116f97"), cfi)
            .unwrap_err()
            .to_string();
        assert!(err.contains("has kCFI type word 0x9157a80f"), "{err}");
        assert_eq!(
            check_kcfi(&dir, "t", &ids("0x40116f97"), "").unwrap(),
            KcfiOutcome::NoKcfi
        );
        let missing = BTreeMap::from([(
            "lunar_panel_state_event".to_string(),
            "0x40116f97".to_string(),
        )]);
        let err = check_kcfi(&dir, "t", &missing, cfi)
            .unwrap_err()
            .to_string();
        assert!(err.contains("defines lunar_panel_state_event"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
