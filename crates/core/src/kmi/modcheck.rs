// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use object::{Endianness, Object, ObjectSection, ObjectSymbol, SymbolKind, SymbolSection};
use serde::{Deserialize, Serialize};

use crate::kmi::{self, Change, Export};

pub const MODULES_DIR: &str = "modules";
pub const SIGNATURE_MARKER: &[u8] = b"~Module signature appended~\n";
const VERSIONS_SECTION: &str = "__versions";
const VERSION_EXT_CRCS_SECTION: &str = "__version_ext_crcs";
const VERSION_EXT_NAMES_SECTION: &str = "__version_ext_names";
const MODINFO_SECTION: &str = ".modinfo";
const VERSION_ENTRY_SIZE: usize = 64;
const VERSION_CRC_SIZE: usize = 8;
const CRC_SIZE: usize = 4;
const KSYMTAB_PREFIX: &str = "__ksymtab_";
const CRC_PREFIX: &str = "__crc_";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    pub undefined: BTreeSet<String>,
    pub exported: BTreeMap<String, Option<String>>,
    pub versions: Vec<(String, String)>,
    pub modinfo: Vec<(String, String)>,
    pub signed: bool,
}

impl ModuleInfo {
    pub fn modinfo_value(&self, key: &str) -> Option<&str> {
        self.modinfo
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn depends(&self) -> Vec<String> {
        self.modinfo_value("depends")
            .unwrap_or("")
            .split(',')
            .filter(|dep| !dep.is_empty())
            .map(str::to_string)
            .collect()
    }
}

pub fn has_signature(data: &[u8]) -> bool {
    data.ends_with(SIGNATURE_MARKER)
}

pub fn parse_versions(data: &[u8]) -> Result<Vec<(String, String)>> {
    if !data.len().is_multiple_of(VERSION_ENTRY_SIZE) {
        bail!(
            "{VERSIONS_SECTION} has {} bytes, which is not a multiple of {VERSION_ENTRY_SIZE}",
            data.len()
        );
    }
    Ok(data
        .as_chunks::<VERSION_ENTRY_SIZE>()
        .0
        .iter()
        .map(|entry| {
            let (crc, name) = entry.split_at(VERSION_CRC_SIZE);
            let crc = u64::from_le_bytes(crc.try_into().expect("8 bytes"));
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            (
                String::from_utf8_lossy(&name[..end]).into_owned(),
                kmi::normalize_crc(&format!("{crc:#x}")),
            )
        })
        .collect())
}

/// Extended modversions: `__version_ext_crcs` holds one u32 per symbol and
/// `__version_ext_names` the NUL-terminated names in the same order.
pub fn parse_version_ext(crcs: &[u8], names: &[u8]) -> Result<Vec<(String, String)>> {
    if !crcs.len().is_multiple_of(CRC_SIZE) {
        bail!(
            "{VERSION_EXT_CRCS_SECTION} has {} bytes, which is not a multiple of {CRC_SIZE}",
            crcs.len()
        );
    }
    let names: Vec<&[u8]> = names
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .collect();
    let count = crcs.len() / CRC_SIZE;
    if names.len() != count {
        bail!(
            "{VERSION_EXT_NAMES_SECTION} has {} names but {VERSION_EXT_CRCS_SECTION} has {count} CRCs",
            names.len()
        );
    }
    Ok(crcs
        .as_chunks::<CRC_SIZE>()
        .0
        .iter()
        .zip(names)
        .map(|(crc, name)| {
            let crc = u32::from_le_bytes(*crc);
            (
                String::from_utf8_lossy(name).into_owned(),
                kmi::normalize_crc(&format!("{crc:#x}")),
            )
        })
        .collect())
}

pub fn parse_modinfo(data: &[u8]) -> Vec<(String, String)> {
    data.split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let text = String::from_utf8_lossy(entry);
            let (key, value) = text.split_once('=')?;
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

fn symbol_crc(file: &object::File, symbol: &object::Symbol) -> Option<u32> {
    match symbol.section() {
        SymbolSection::Absolute => Some(symbol.address() as u32),
        SymbolSection::Section(index) => {
            let section = file.section_by_index(index).ok()?;
            let data = section.data().ok()?;
            let offset = usize::try_from(symbol.address().checked_sub(section.address())?).ok()?;
            let bytes = data.get(offset..offset.checked_add(CRC_SIZE)?)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?))
        }
        _ => None,
    }
}

pub fn parse_module(data: &[u8]) -> Result<ModuleInfo> {
    let file = object::File::parse(data).context("not a readable ELF object")?;
    if file.endianness() != Endianness::Little || !file.is_64() {
        bail!("expected a little-endian 64-bit ELF module");
    }
    let mut undefined = BTreeSet::new();
    let mut exported: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut crcs: BTreeMap<String, String> = BTreeMap::new();
    for symbol in file.symbols() {
        let Ok(name) = symbol.name() else { continue };
        if name.is_empty() {
            continue;
        }
        if symbol.is_undefined() {
            if symbol.is_global() && !symbol.is_weak() {
                undefined.insert(name.to_string());
            }
            continue;
        }
        if symbol.kind() == SymbolKind::Section {
            continue;
        }
        if let Some(export) = name.strip_prefix(KSYMTAB_PREFIX) {
            exported.entry(export.to_string()).or_insert(None);
        } else if let Some(export) = name.strip_prefix(CRC_PREFIX)
            && let Some(crc) = symbol_crc(&file, &symbol)
        {
            crcs.insert(export.to_string(), kmi::normalize_crc(&format!("{crc:#x}")));
        }
    }
    for (name, crc) in crcs {
        if let Some(slot) = exported.get_mut(&name) {
            *slot = Some(crc);
        }
    }
    let section = |name: &str| -> Result<Option<Vec<u8>>> {
        file.section_by_name(name)
            .map(|s| {
                s.data()
                    .map(<[u8]>::to_vec)
                    .with_context(|| format!("cannot read section {name}"))
            })
            .transpose()
    };
    // Like check_version() in kernel/module/version.c: when the extended
    // sections exist, the kernel checks only them and ignores __versions.
    let versions = match (
        section(VERSION_EXT_CRCS_SECTION)?,
        section(VERSION_EXT_NAMES_SECTION)?,
    ) {
        (Some(crcs), Some(names)) => parse_version_ext(&crcs, &names)?,
        (None, None) => match section(VERSIONS_SECTION)? {
            Some(data) => parse_versions(&data)?,
            None => Vec::new(),
        },
        _ => bail!(
            "module has only one of {VERSION_EXT_CRCS_SECTION} and {VERSION_EXT_NAMES_SECTION}"
        ),
    };
    let modinfo = section(MODINFO_SECTION)?
        .map(|data| parse_modinfo(&data))
        .unwrap_or_default();
    Ok(ModuleInfo {
        undefined,
        exported,
        versions,
        modinfo,
        signed: has_signature(data),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Compatibility {
    GkiCompatible,
    RequiresLunar,
    Unknown,
}

impl Compatibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Compatibility::GkiCompatible => "gki-compatible",
            Compatibility::RequiresLunar => "requires-lunar",
            Compatibility::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleReport {
    pub name: String,
    pub file: String,
    pub size: u64,
    pub signed: bool,
    pub vermagic: Option<String>,
    pub vermagic_matches_release: Option<bool>,
    pub depends: Vec<String>,
    pub undefined: usize,
    pub versioned: usize,
    pub unresolved: Vec<String>,
    pub crc_mismatches: Vec<Change>,
    pub module_symbols: Vec<String>,
    pub lunar_only: Vec<String>,
    pub compatibility: Compatibility,
    pub failures: Vec<String>,
}

impl ModuleReport {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

pub struct CheckContext<'a> {
    pub exports: &'a BTreeMap<String, Export>,
    pub baseline: Option<&'a BTreeMap<String, Export>>,
    pub kernel_release: Option<&'a str>,
}

pub struct ModuleFile {
    pub file: String,
    pub size: u64,
    pub info: ModuleInfo,
}

pub fn vermagic_matches(vermagic: &str, release: &str) -> bool {
    vermagic
        .strip_prefix(release)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

pub fn evaluate(modules: &[ModuleFile], ctx: &CheckContext) -> Vec<ModuleReport> {
    evaluate_with_external(modules, ctx, &BTreeMap::new())
}

pub(crate) fn external_imports_path(module: &Path) -> PathBuf {
    module.with_extension("ko.imports.symvers")
}

fn evaluate_with_external(
    modules: &[ModuleFile],
    ctx: &CheckContext,
    external: &BTreeMap<String, BTreeMap<String, Export>>,
) -> Vec<ModuleReport> {
    let module_exports: Vec<BTreeMap<&str, Option<&str>>> = modules
        .iter()
        .map(|m| {
            m.info
                .exported
                .iter()
                .map(|(name, crc)| (name.as_str(), crc.as_deref()))
                .collect()
        })
        .collect();
    modules
        .iter()
        .enumerate()
        .map(|(index, module)| {
            let info = &module.info;
            let name = info
                .modinfo_value("name")
                .map(str::to_string)
                .unwrap_or_else(|| {
                    Path::new(&module.file)
                        .file_stem()
                        .map_or_else(String::new, |s| s.to_string_lossy().into_owned())
                });
            let depends = info.depends();
            let other_export = |symbol: &str| {
                module_exports
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .find_map(|(_, exports)| exports.get(symbol).copied())
                    .or_else(|| {
                        let export = external.get(&module.file)?.get(symbol)?;
                        let provider = Path::new(&export.module).file_name()?.to_str()?;
                        depends
                            .iter()
                            .any(|name| name == provider)
                            .then_some(Some(export.crc.as_str()))
                    })
            };
            let mut needed: BTreeSet<&str> = info.undefined.iter().map(String::as_str).collect();
            needed.extend(info.versions.iter().map(|(name, _)| name.as_str()));
            let mut unresolved = Vec::new();
            let mut module_symbols = Vec::new();
            let mut lunar_only = Vec::new();
            for symbol in &needed {
                match ctx.exports.get(*symbol) {
                    Some(export) => {
                        if let Some(baseline) = ctx.baseline
                            && baseline.get(*symbol).map(|b| &b.crc) != Some(&export.crc) {
                                lunar_only.push(symbol.to_string());
                            }
                    }
                    None if other_export(symbol).is_some() => {
                        module_symbols.push(symbol.to_string());
                    }
                    None => unresolved.push(symbol.to_string()),
                }
            }
            let mut crc_mismatches = Vec::new();
            for (symbol, crc) in &info.versions {
                let expected = match ctx.exports.get(symbol) {
                    Some(export) => Some(export.crc.clone()),
                    None => other_export(symbol)
                        .flatten()
                        .map(kmi::normalize_crc),
                };
                if let Some(expected) = expected
                    && &expected != crc {
                        crc_mismatches.push(Change {
                            symbol: symbol.clone(),
                            old: expected,
                            new: crc.clone(),
                        });
                    }
            }
            let mut failures = Vec::new();
            if !unresolved.is_empty() {
                failures.push(format!(
                    "{} needs {} symbols that neither this kernel nor another module of this build exports",
                    module.file,
                    unresolved.len()
                ));
            }
            if !crc_mismatches.is_empty() {
                failures.push(format!(
                    "{} was built against {} symbol CRCs that differ from this kernel",
                    module.file,
                    crc_mismatches.len()
                ));
            }
            let compatibility = match ctx.baseline {
                None => Compatibility::Unknown,
                Some(_) if lunar_only.is_empty() => Compatibility::GkiCompatible,
                Some(_) => Compatibility::RequiresLunar,
            };
            let vermagic = info.modinfo_value("vermagic").map(str::to_string);
            ModuleReport {
                vermagic_matches_release: vermagic
                    .as_deref()
                    .zip(ctx.kernel_release)
                    .map(|(vermagic, release)| vermagic_matches(vermagic, release)),
                name,
                file: module.file.clone(),
                size: module.size,
                signed: info.signed,
                vermagic,
                depends,
                undefined: info.undefined.len(),
                versioned: info.versions.len(),
                unresolved,
                crc_mismatches,
                module_symbols,
                lunar_only,
                compatibility,
                failures,
            }
        })
        .collect()
}

pub fn list_modules(dir: &Path) -> Result<Vec<String>> {
    let modules = dir.join(MODULES_DIR);
    if !modules.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<String> = fs::read_dir(&modules)
        .with_context(|| format!("cannot read {}", modules.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("cannot read {}", modules.display()))?
        .into_iter()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".ko"))
        .collect();
    files.sort();
    Ok(files)
}

pub fn read_module(dir: &Path, file: &str) -> Result<ModuleFile> {
    let path = dir.join(MODULES_DIR).join(file);
    let data = fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let info = parse_module(&data).with_context(|| format!("cannot parse {}", path.display()))?;
    Ok(ModuleFile {
        file: file.to_string(),
        size: data.len() as u64,
        info,
    })
}

pub fn check_dir(
    dir: &Path,
    exports: &BTreeMap<String, Export>,
    baseline: Option<&BTreeMap<String, Export>>,
) -> Result<Vec<ModuleReport>> {
    let modules = list_modules(dir)?
        .iter()
        .map(|file| read_module(dir, file))
        .collect::<Result<Vec<_>>>()?;
    if modules.is_empty() {
        return Ok(Vec::new());
    }
    let release = kmi::read_optional(&dir.join("kernel.release"))?;
    let mut external = BTreeMap::new();
    for module in &modules {
        let path = external_imports_path(&dir.join(MODULES_DIR).join(&module.file));
        if let Some(table) = kmi::read_optional(&path)? {
            external.insert(module.file.clone(), kmi::parse_symvers(&table));
        }
    }
    Ok(evaluate_with_external(
        &modules,
        &CheckContext {
            exports,
            baseline,
            kernel_release: release.as_deref().map(str::trim),
        },
        &external,
    ))
}

#[cfg(test)]
pub(crate) mod synth {
    use super::*;
    use object::write::{Object as WriteObject, Symbol};
    use object::{Architecture, BinaryFormat, SectionKind, SymbolFlags, SymbolKind, SymbolScope};

    pub(crate) fn entry(crc: u64, name: &str) -> Vec<u8> {
        let mut bytes = crc.to_le_bytes().to_vec();
        let mut field = name.as_bytes().to_vec();
        field.resize(VERSION_ENTRY_SIZE - VERSION_CRC_SIZE, 0);
        bytes.extend(field);
        bytes
    }

    pub(crate) struct Synthetic {
        pub(crate) undefined: Vec<&'static str>,
        pub(crate) weak: Vec<&'static str>,
        pub(crate) versions: Vec<(u64, &'static str)>,
        pub(crate) exports: Vec<(&'static str, u64)>,
        pub(crate) modinfo: Vec<&'static str>,
        pub(crate) signed: bool,
        pub(crate) relative_crcs: bool,
    }

    impl Default for Synthetic {
        fn default() -> Self {
            Self {
                undefined: Vec::new(),
                weak: Vec::new(),
                versions: Vec::new(),
                exports: Vec::new(),
                modinfo: vec![
                    "name=demo",
                    "vermagic=6.1.138-android14-11-lunar-1 SMP preempt mod_unload modversions aarch64",
                    "depends=",
                ],
                signed: true,
                relative_crcs: false,
            }
        }
    }

    fn undefined_symbol(name: &str, weak: bool) -> Symbol {
        Symbol {
            name: name.as_bytes().to_vec(),
            value: 0,
            size: 0,
            kind: SymbolKind::Unknown,
            scope: SymbolScope::Unknown,
            weak,
            section: object::write::SymbolSection::Undefined,
            flags: SymbolFlags::None,
        }
    }

    pub(crate) fn build(spec: &Synthetic) -> Vec<u8> {
        build_extended(spec, &[])
    }

    pub(crate) fn build_extended(spec: &Synthetic, extended: &[(u32, &str)]) -> Vec<u8> {
        let mut obj =
            WriteObject::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
        let data = obj.add_section(Vec::new(), b".data".to_vec(), SectionKind::Data);
        obj.append_section_data(data, &[0u8; 8], 8);
        if !extended.is_empty() {
            let crcs = obj.add_section(
                Vec::new(),
                VERSION_EXT_CRCS_SECTION.as_bytes().to_vec(),
                SectionKind::ReadOnlyData,
            );
            let bytes: Vec<u8> = extended
                .iter()
                .flat_map(|(crc, _)| crc.to_le_bytes())
                .collect();
            obj.append_section_data(crcs, &bytes, 4);
            let names = obj.add_section(
                Vec::new(),
                VERSION_EXT_NAMES_SECTION.as_bytes().to_vec(),
                SectionKind::ReadOnlyData,
            );
            let mut bytes = Vec::new();
            for (_, name) in extended {
                bytes.extend(name.as_bytes());
                bytes.push(0);
            }
            obj.append_section_data(names, &bytes, 1);
        }
        if !spec.versions.is_empty() {
            let section = obj.add_section(
                Vec::new(),
                VERSIONS_SECTION.as_bytes().to_vec(),
                SectionKind::ReadOnlyData,
            );
            let bytes: Vec<u8> = spec
                .versions
                .iter()
                .flat_map(|(crc, name)| entry(*crc, name))
                .collect();
            obj.append_section_data(section, &bytes, 8);
        }
        let mut modinfo = Vec::new();
        for line in &spec.modinfo {
            modinfo.extend(line.as_bytes());
            modinfo.push(0);
        }
        let section = obj.add_section(
            Vec::new(),
            MODINFO_SECTION.as_bytes().to_vec(),
            SectionKind::ReadOnlyData,
        );
        obj.append_section_data(section, &modinfo, 1);
        for name in &spec.undefined {
            obj.add_symbol(undefined_symbol(name, false));
        }
        for name in &spec.weak {
            obj.add_symbol(undefined_symbol(name, true));
        }
        let crc_table =
            obj.add_section(Vec::new(), b"__kcrctab".to_vec(), SectionKind::ReadOnlyData);
        for (name, crc) in &spec.exports {
            let scope = if spec.relative_crcs {
                SymbolScope::Compilation
            } else {
                SymbolScope::Dynamic
            };
            obj.add_symbol(Symbol {
                name: format!("{KSYMTAB_PREFIX}{name}").into_bytes(),
                value: 0,
                size: 16,
                kind: SymbolKind::Data,
                scope,
                weak: false,
                section: object::write::SymbolSection::Section(data),
                flags: SymbolFlags::None,
            });
            let (value, section) = if spec.relative_crcs {
                let offset = obj.append_section_data(crc_table, &(*crc as u32).to_le_bytes(), 4);
                (offset, object::write::SymbolSection::Section(crc_table))
            } else {
                (*crc, object::write::SymbolSection::Absolute)
            };
            obj.add_symbol(Symbol {
                name: format!("{CRC_PREFIX}{name}").into_bytes(),
                value,
                size: 0,
                kind: SymbolKind::Data,
                scope,
                weak: false,
                section,
                flags: SymbolFlags::None,
            });
        }
        let mut bytes = obj.write().unwrap();
        if spec.signed {
            bytes.extend(vec![0u8; 12]);
            bytes.extend(SIGNATURE_MARKER);
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::synth::*;
    use super::*;

    fn exports(items: &[(&str, &str)]) -> BTreeMap<String, Export> {
        items
            .iter()
            .map(|(name, crc)| {
                (
                    name.to_string(),
                    Export {
                        crc: kmi::normalize_crc(crc),
                        module: "vmlinux".to_string(),
                        kind: "EXPORT_SYMBOL".to_string(),
                        namespace: String::new(),
                    },
                )
            })
            .collect()
    }

    fn module(file: &str, spec: &Synthetic) -> ModuleFile {
        let bytes = build(spec);
        ModuleFile {
            file: file.to_string(),
            size: bytes.len() as u64,
            info: parse_module(&bytes).unwrap(),
        }
    }

    #[test]
    fn versions_modinfo_and_signature_are_parsed() {
        assert_eq!(
            parse_versions(&[entry(0xdeadbeef, "printk"), entry(1, "kfree")].concat()).unwrap(),
            [
                ("printk".to_string(), "0xdeadbeef".to_string()),
                ("kfree".to_string(), "0x00000001".to_string())
            ]
        );
        assert!(parse_versions(&[0u8; 65]).is_err());
        assert_eq!(
            parse_modinfo(b"license=GPL\0vermagic=6.1 SMP\0\0depends=a,b\0junk\0"),
            [
                ("license".to_string(), "GPL".to_string()),
                ("vermagic".to_string(), "6.1 SMP".to_string()),
                ("depends".to_string(), "a,b".to_string())
            ]
        );
        assert!(has_signature(b"abc~Module signature appended~\n"));
        assert!(!has_signature(b"abc"));
        assert!(vermagic_matches("6.1.138-x SMP", "6.1.138-x"));
        assert!(!vermagic_matches("6.1.138-xy SMP", "6.1.138-x"));
    }

    #[test]
    fn synthetic_object_is_parsed() {
        let spec = Synthetic {
            undefined: vec!["printk", "kfree"],
            weak: vec!["optional_hook"],
            versions: vec![(0x11, "printk"), (0x22, "kfree")],
            exports: vec![("demo_api", 0x33)],
            ..Synthetic::default()
        };
        let info = parse_module(&build(&spec)).unwrap();
        assert_eq!(
            info.undefined.iter().cloned().collect::<Vec<_>>(),
            ["kfree", "printk"]
        );
        assert_eq!(info.versions.len(), 2);
        assert_eq!(info.exported["demo_api"].as_deref(), Some("0x00000033"));
        assert_eq!(info.modinfo_value("name"), Some("demo"));
        assert!(info.depends().is_empty());
        assert!(info.signed);
        let unsigned = parse_module(&build(&Synthetic {
            signed: false,
            ..Synthetic::default()
        }))
        .unwrap();
        assert!(!unsigned.signed);
        assert!(parse_module(b"not an elf").is_err());
    }

    #[test]
    fn crcs_in_the_crc_table_section_are_read() {
        let spec = Synthetic {
            exports: vec![("first_api", 0x1234_5678), ("second_api", 0xdead_beef)],
            relative_crcs: true,
            ..Synthetic::default()
        };
        let info = parse_module(&build(&spec)).unwrap();
        assert_eq!(info.exported["first_api"].as_deref(), Some("0x12345678"));
        assert_eq!(info.exported["second_api"].as_deref(), Some("0xdeadbeef"));
        assert_eq!(info.exported.len(), 2);
        let absolute = parse_module(&build(&Synthetic {
            exports: spec.exports.clone(),
            ..Synthetic::default()
        }))
        .unwrap();
        assert_eq!(absolute.exported, info.exported);
    }

    #[test]
    fn extended_versions_replace_the_basic_ones() {
        let rust = "_RNvNtCsdfZWD8DztAw_6kernel5print11call_printk";
        assert_eq!(
            parse_version_ext(
                &[0x11u32.to_le_bytes(), 0x22u32.to_le_bytes()].concat(),
                b"printk\0kfree\0\0"
            )
            .unwrap(),
            [
                ("printk".to_string(), "0x00000011".to_string()),
                ("kfree".to_string(), "0x00000022".to_string())
            ]
        );
        assert!(parse_version_ext(&[0u8; 5], b"a\0").is_err());
        assert!(parse_version_ext(&[0u8; 8], b"a\0").is_err());
        let spec = Synthetic {
            undefined: vec!["printk", rust],
            versions: vec![(0x99, "printk")],
            ..Synthetic::default()
        };
        let info = parse_module(&build_extended(&spec, &[(0x11, "printk"), (0x22, rust)])).unwrap();
        assert_eq!(
            info.versions,
            [
                ("printk".to_string(), "0x00000011".to_string()),
                (rust.to_string(), "0x00000022".to_string())
            ]
        );
    }

    #[test]
    fn gki_compatible_module_passes() {
        let spec = Synthetic {
            undefined: vec!["printk", "kfree"],
            versions: vec![(0x11, "printk"), (0x22, "kfree")],
            ..Synthetic::default()
        };
        let table = exports(&[("printk", "0x11"), ("kfree", "0x22"), ("other", "0x5")]);
        let reports = evaluate(
            &[module("demo.ko", &spec)],
            &CheckContext {
                exports: &table,
                baseline: Some(&table),
                kernel_release: Some("6.1.138-android14-11-lunar-1"),
            },
        );
        let report = &reports[0];
        assert!(report.passed(), "{:?}", report.failures);
        assert_eq!(report.compatibility, Compatibility::GkiCompatible);
        assert_eq!(report.vermagic_matches_release, Some(true));
        assert_eq!(report.undefined, 2);
        assert_eq!(report.versioned, 2);
        assert!(report.signed);
    }

    #[test]
    fn symbols_only_in_this_build_require_lunar() {
        let spec = Synthetic {
            undefined: vec!["printk", "lunar_vh_x"],
            versions: vec![(0x11, "printk"), (0x44, "lunar_vh_x")],
            ..Synthetic::default()
        };
        let build_exports = exports(&[("printk", "0x11"), ("lunar_vh_x", "0x44")]);
        let baseline = exports(&[("printk", "0x11")]);
        let reports = evaluate(
            &[module("demo.ko", &spec)],
            &CheckContext {
                exports: &build_exports,
                baseline: Some(&baseline),
                kernel_release: Some("6.1.138-other"),
            },
        );
        assert!(reports[0].passed());
        assert_eq!(reports[0].compatibility, Compatibility::RequiresLunar);
        assert_eq!(reports[0].lunar_only, ["lunar_vh_x"]);
        assert_eq!(reports[0].vermagic_matches_release, Some(false));

        let changed = exports(&[("printk", "0x12")]);
        let reports = evaluate(
            &[module("demo.ko", &spec)],
            &CheckContext {
                exports: &build_exports,
                baseline: Some(&changed),
                kernel_release: None,
            },
        );
        assert_eq!(reports[0].lunar_only, ["lunar_vh_x", "printk"]);
        let reports = evaluate(
            &[module("demo.ko", &spec)],
            &CheckContext {
                exports: &build_exports,
                baseline: None,
                kernel_release: None,
            },
        );
        assert_eq!(reports[0].compatibility, Compatibility::Unknown);
    }

    #[test]
    fn unresolved_symbols_and_crc_mismatches_fail() {
        let spec = Synthetic {
            undefined: vec!["printk", "vanished"],
            versions: vec![(0x99, "printk"), (0x1, "vanished")],
            ..Synthetic::default()
        };
        let table = exports(&[("printk", "0x11")]);
        let report = &evaluate(
            &[module("demo.ko", &spec)],
            &CheckContext {
                exports: &table,
                baseline: Some(&table),
                kernel_release: None,
            },
        )[0];
        assert!(!report.passed());
        assert_eq!(report.unresolved, ["vanished"]);
        assert_eq!(
            report.crc_mismatches,
            [Change {
                symbol: "printk".to_string(),
                old: "0x00000011".to_string(),
                new: "0x00000099".to_string(),
            }]
        );
        assert_eq!(report.failures.len(), 2);
    }

    #[test]
    fn symbols_of_other_modules_of_the_same_build_resolve() {
        let provider = Synthetic {
            modinfo: vec!["name=provider", "vermagic=x"],
            exports: vec![("provided", 0x77)],
            ..Synthetic::default()
        };
        let consumer = Synthetic {
            modinfo: vec!["name=consumer", "vermagic=x", "depends=provider"],
            undefined: vec!["provided"],
            versions: vec![(0x77, "provided")],
            ..Synthetic::default()
        };
        let table = exports(&[]);
        let reports = evaluate(
            &[
                module("provider.ko", &provider),
                module("consumer.ko", &consumer),
            ],
            &CheckContext {
                exports: &table,
                baseline: Some(&table),
                kernel_release: None,
            },
        );
        assert!(reports.iter().all(ModuleReport::passed), "{reports:?}");
        assert_eq!(reports[1].module_symbols, ["provided"]);
        assert_eq!(reports[1].depends, ["provider"]);
        assert_eq!(reports[1].compatibility, Compatibility::GkiCompatible);

        let wrong = Synthetic {
            versions: vec![(0x78, "provided")],
            ..consumer
        };
        let reports = evaluate(
            &[
                module("provider.ko", &provider),
                module("consumer.ko", &wrong),
            ],
            &CheckContext {
                exports: &table,
                baseline: Some(&table),
                kernel_release: None,
            },
        );
        assert_eq!(reports[1].crc_mismatches.len(), 1);
    }

    #[test]
    fn stock_exports_apply_to_the_consumer_with_the_declared_dependency() {
        let consumer = Synthetic {
            modinfo: vec!["depends=stock"],
            undefined: vec!["provided"],
            versions: vec![(0x77, "provided")],
            ..Synthetic::default()
        };
        let wrong_dependency = Synthetic {
            modinfo: vec!["depends=other"],
            undefined: vec!["provided"],
            versions: vec![(0x77, "provided")],
            ..Synthetic::default()
        };
        let table = exports(&[]);
        let stock = kmi::parse_symvers("0x77\tprovided\tstock\tEXPORT_SYMBOL\t\n");
        let reports = evaluate_with_external(
            &[
                module("consumer.ko", &consumer),
                module("unrelated.ko", &consumer),
                module("other.ko", &wrong_dependency),
            ],
            &CheckContext {
                exports: &table,
                baseline: None,
                kernel_release: None,
            },
            &BTreeMap::from([
                ("consumer.ko".to_string(), stock.clone()),
                ("other.ko".to_string(), stock),
            ]),
        );
        assert!(reports[0].passed(), "{reports:?}");
        assert_eq!(reports[0].module_symbols, ["provided"]);
        assert_eq!(reports[1].unresolved, ["provided"]);
        assert_eq!(reports[2].unresolved, ["provided"]);
    }

    #[test]
    fn directory_check_reads_the_modules_folder() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/modcheck-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(MODULES_DIR)).unwrap();
        fs::write(
            dir.join(MODULES_DIR).join("demo.ko"),
            build(&Synthetic {
                undefined: vec!["printk"],
                versions: vec![(0x11, "printk")],
                ..Synthetic::default()
            }),
        )
        .unwrap();
        fs::write(dir.join(MODULES_DIR).join("notes.txt"), "x").unwrap();
        fs::write(dir.join("kernel.release"), "6.1.138-android14-11-lunar-1\n").unwrap();
        let table = exports(&[("printk", "0x11")]);
        let reports = check_dir(&dir, &table, Some(&table)).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].file, "demo.ko");
        assert_eq!(reports[0].vermagic_matches_release, Some(true));
        assert!(
            check_dir(&dir.join("missing"), &table, None)
                .unwrap()
                .is_empty()
        );
    }
}
