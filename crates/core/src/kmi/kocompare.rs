// SPDX-License-Identifier: Apache-2.0
//! Static compatibility checks for replacements of arm64 vendor modules.
//!
//! CRCs and kCFI checks are evidence about binary interfaces. The layout scan
//! is deliberately a small, conservative instruction analysis, not a proof of
//! source-level layout compatibility.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use object::{
    Architecture, Object, ObjectKind, ObjectSection, ObjectSymbol, RelocationFlags, RelocationKind,
    RelocationTarget, SectionIndex, SymbolKind,
};
use serde::Serialize;

use super::modcheck::{self, ModuleInfo};
use super::{Export, parse_symvers};
use crate::infra::error::{ErrorDetails, ErrorExt};

pub const DEFAULT_VENDOR_BASE: u64 = 0x1440;

pub struct CompareOptions<'a> {
    pub ours: &'a [PathBuf],
    pub stock: &'a [PathBuf],
    pub replace: &'a [String],
    pub symvers: Option<&'a Path>,
    pub vendor_base: u64,
}

#[derive(Debug, Serialize)]
pub struct CompareReport {
    pub schema_version: u32,
    pub ours: Vec<String>,
    pub stock: Vec<String>,
    pub replace: Vec<String>,
    pub summary: Summary,
    pub crc: CrcReport,
    pub kcfi: KcfiReport,
    pub layout: LayoutReport,
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub crc_mismatches: usize,
    pub kcfi_mismatches: usize,
    pub layout_differences: usize,
}

impl CompareReport {
    pub fn passed(&self) -> bool {
        self.summary.crc_mismatches == 0 && self.summary.kcfi_mismatches == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportClass {
    Normal,
    Gpl,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Provider {
    pub object: String,
    pub crc: Option<String>,
    pub class: ExportClass,
}

#[derive(Debug, Serialize)]
pub struct ExportCheck {
    pub stock: String,
    pub symbol: String,
    pub stock_crc: Option<String>,
    pub stock_class: ExportClass,
    pub ours: Vec<Provider>,
    pub issues: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ExtraExport {
    pub symbol: String,
    pub providers: Vec<Provider>,
}

#[derive(Debug, Serialize)]
pub struct ImportCheck {
    pub module: String,
    pub symbol: String,
    pub recorded: String,
    pub providers: Vec<Provider>,
    /// None means unresolved (informational for imports of our modules).
    pub satisfied: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct ConsumerStatus {
    pub module: String,
    pub imports_from_replaced: usize,
    pub loads_on_ours: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct CrcReport {
    pub exports: Vec<ExportCheck>,
    pub extra_exports: Vec<ExtraExport>,
    pub consumer_imports: Vec<ImportCheck>,
    pub consumers: Vec<ConsumerStatus>,
    pub our_imports: Vec<ImportCheck>,
    pub unresolved_imports: Vec<ImportCheck>,
}

impl CrcReport {
    fn mismatches(&self) -> usize {
        self.exports.iter().filter(|c| !c.issues.is_empty()).count()
            + self
                .consumer_imports
                .iter()
                .chain(&self.our_imports)
                .filter(|c| c.satisfied == Some(false))
                .count()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionRef {
    pub object: String,
    pub name: String,
    pub section: String,
    /// Section offset, including for linked ET_EXEC/ET_DYN files.
    pub offset: u64,
    pub address: u64,
    pub size: u64,
    pub prefix_hash: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct PrefixCheck {
    pub stock: FunctionRef,
    pub exported: bool,
    /// All local and global definitions with the same name are retained.
    pub ours: Vec<FunctionRef>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallSite {
    pub hash: u32,
    /// Offset of BLR/BR from the containing function's entry.
    pub offset: u64,
    pub check_offset: u64,
}

#[derive(Debug, Serialize)]
pub struct FunctionCalls {
    pub function: FunctionRef,
    pub sites: Vec<CallSite>,
}

#[derive(Debug, Serialize)]
pub struct CallDiff {
    pub stock: String,
    /// None denotes the module-wide multiset comparison.
    pub function: Option<String>,
    pub our_objects: Vec<String>,
    pub stock_hashes: BTreeMap<u32, usize>,
    pub our_hashes: BTreeMap<u32, usize>,
    pub only_stock: BTreeMap<u32, usize>,
    pub only_ours: BTreeMap<u32, usize>,
}

#[derive(Debug, Serialize)]
pub struct CrossTarget {
    pub hash: u32,
    pub stock_callers: Vec<FunctionRef>,
    pub consumer_targets: Vec<FunctionRef>,
    pub checked_by_ours: bool,
}

#[derive(Debug, Serialize)]
pub struct TraceTypeCheck {
    pub stock: String,
    pub event: String,
    pub stock_hash: Option<u32>,
    pub our_hashes: Vec<Option<u32>>,
    pub stock_callback_hashes: BTreeMap<u32, usize>,
    pub our_callback_hashes: Vec<BTreeMap<u32, usize>>,
    pub issues: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct KcfiReport {
    pub prefixes: Vec<PrefixCheck>,
    pub trace_types: Vec<TraceTypeCheck>,
    pub stock_calls: Vec<FunctionCalls>,
    pub our_calls: Vec<FunctionCalls>,
    pub function_diffs: Vec<CallDiff>,
    pub module_multisets: Vec<CallDiff>,
    pub cross_module_targets: Vec<CrossTarget>,
}

impl KcfiReport {
    fn mismatches(&self) -> usize {
        self.trace_types
            .iter()
            .filter(|t| !t.issues.is_empty())
            .count()
            + self
                .prefixes
                .iter()
                .filter(|c| !c.issues.is_empty())
                .count()
            + self
                .function_diffs
                .iter()
                .chain(&self.module_multisets)
                .filter(|c| !c.only_stock.is_empty() || !c.only_ours.is_empty())
                .count()
            + self
                .cross_module_targets
                .iter()
                .filter(|c| !c.consumer_targets.is_empty() && !c.checked_by_ours)
                .count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessKind {
    Load,
    Store,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Access {
    pub offset: i64,
    pub width: u8,
    pub kind: AccessKind,
}

#[derive(Debug, Serialize)]
pub struct RelocationAddends {
    pub consumer: String,
    pub addends: BTreeSet<i64>,
    pub outside_ours: BTreeSet<i64>,
}

#[derive(Debug, Serialize)]
pub struct ObjectSize {
    pub object: String,
    pub size: u64,
}

#[derive(Debug, Serialize)]
pub struct DataCheck {
    pub stock: String,
    pub symbol: String,
    pub stock_size: u64,
    pub ours: Vec<ObjectSize>,
    pub consumers: Vec<RelocationAddends>,
    pub differs: bool,
}

#[derive(Debug, Serialize)]
pub struct FunctionAccesses {
    pub function: FunctionRef,
    pub accesses: BTreeSet<Access>,
}

#[derive(Debug, Serialize)]
pub struct ModuleAccesses {
    pub object: String,
    pub role: String,
    pub accesses: BTreeSet<Access>,
    pub functions: Vec<FunctionAccesses>,
}

#[derive(Debug, Serialize)]
pub struct AccessDiff {
    pub stock: String,
    pub function: Option<String>,
    pub our_objects: Vec<String>,
    pub only_stock: BTreeSet<Access>,
    pub only_ours: BTreeSet<Access>,
}

#[derive(Debug, Serialize)]
pub struct LayoutReport {
    pub heuristic: bool,
    pub vendor_base: u64,
    pub data_objects: Vec<DataCheck>,
    pub vendor_accesses: Vec<ModuleAccesses>,
    pub vendor_diffs: Vec<AccessDiff>,
}

impl LayoutReport {
    fn differences(&self) -> usize {
        self.data_objects.iter().filter(|c| c.differs).count()
            + self
                .vendor_diffs
                .iter()
                .filter(|c| !c.only_stock.is_empty() || !c.only_ours.is_empty())
                .count()
    }
}

#[derive(Debug, Clone)]
struct Function {
    reference: FunctionRef,
    calls: Vec<CallSite>,
    accesses: BTreeSet<Access>,
    trace_calls: BTreeMap<u64, String>,
}

#[derive(Debug)]
struct ObjectInfo {
    label: String,
    name: String,
    executable: bool,
    info: ModuleInfo,
    classes: BTreeMap<String, ExportClass>,
    functions: Vec<Function>,
    native_routes: BTreeMap<String, String>,
    call_routes: Vec<CallRoute>,
    objects: BTreeMap<String, u64>,
    addends: BTreeMap<String, BTreeSet<i64>>,
}

fn module_name(name: &str) -> String {
    name.replace('-', "_")
}

fn module_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "ko") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Read inputs without creating caches, invoking external tools or modifying ELF files.
pub fn compare(options: &CompareOptions<'_>) -> Result<CompareReport> {
    if options.ours.is_empty() || options.stock.is_empty() {
        bail!("at least one --ours path and one --stock directory are required");
    }
    if options.vendor_base > i64::MAX as u64 {
        bail!("--vendor-base exceeds the supported signed offset range");
    }
    let symvers = options
        .symvers
        .map(|path| {
            fs::read_to_string(path)
                .with_context(|| format!("read {}", path.display()))
                .map(|text| parse_symvers(&text))
        })
        .transpose()?
        .unwrap_or_default();
    let mut paths = BTreeSet::new();
    for path in options.ours {
        if path.is_dir() {
            paths.extend(module_files(path)?);
        } else {
            paths.insert(path.clone());
        }
    }
    let ours = paths
        .iter()
        .map(|path| read_object(path, options.vendor_base, &symvers))
        .collect::<Result<Vec<_>>>()?;
    if ours.is_empty() {
        bail!("--ours contains no objects");
    }
    if ours.iter().any(|o| o.executable) && options.replace.is_empty() {
        bail!("--replace is required when --ours contains a linked vmlinux");
    }
    let replace: BTreeSet<String> = if options.replace.is_empty() {
        ours.iter().map(|o| o.name.clone()).collect()
    } else {
        options.replace.iter().map(|s| module_name(s)).collect()
    };
    let mut paths = BTreeSet::new();
    for dir in options.stock {
        paths.extend(module_files(dir)?);
    }
    let stock = paths
        .iter()
        .map(|path| read_object(path, options.vendor_base, &BTreeMap::new()))
        .collect::<Result<Vec<_>>>()?;
    if stock.iter().any(|o| o.executable) {
        bail!("--stock directories must contain ET_REL .ko modules");
    }
    for name in &replace {
        if !stock.iter().any(|o| &o.name == name) {
            bail!("replacement {name} has no matching stock module");
        }
    }
    let (replaced, consumers): (Vec<_>, Vec<_>) =
        stock.iter().partition(|o| replace.contains(&o.name));
    let our_refs: Vec<_> = ours.iter().collect();
    validate_native_routes(&our_refs)?;
    let crc = compare_crcs(&our_refs, &replaced, &consumers, &symvers);
    let kcfi = compare_kcfi(&our_refs, &replaced, &consumers);
    let layout = compare_layout(&our_refs, &replaced, &consumers, options.vendor_base);
    let mut notes = vec![
        "loads on ours describes CRC imports from replaced modules only; it does not simulate loading or execution.".into(),
        "kCFI function comparisons retain every matching local/global definition. Module multisets use the same-name replacement module, or functions with stock names for built-in/merged replacements.".into(),
        "Inventoried native export calls are attributed to their C export identities; each logical identity is counted once after folded aliases or shared registry callers are verified. Shared indirect routes require their caller and C reference among --ours inputs.".into(),
        "Trace callback branches are compared by __traceiter event ABI, using ELF __tracepoint references for inlined calls; physical calls remain in the report.".into(),
        "Layout is heuristic: straight-line register tracking resets at branch targets; unrecognized writes discard tracked values. Negative relocation addends are listed but not treated as out-of-bounds.".into(),
    ];
    for object in ours.iter().chain(&stock) {
        if object.functions.is_empty() {
            notes.push(format!(
                "{}: no FUNC symbols; instruction analysis unavailable",
                object.label
            ));
        }
        let missing = object
            .info
            .exported
            .values()
            .filter(|c| c.is_none())
            .count();
        if missing != 0 {
            notes.push(format!(
                "{}: {missing} exports have no readable CRC",
                object.label
            ));
        }
    }
    Ok(CompareReport {
        schema_version: 1,
        ours: ours.iter().map(|o| o.label.clone()).collect(),
        stock: stock.iter().map(|o| o.label.clone()).collect(),
        replace: replace.into_iter().collect(),
        summary: Summary {
            crc_mismatches: crc.mismatches(),
            kcfi_mismatches: kcfi.mismatches(),
            layout_differences: layout.differences(),
        },
        crc,
        kcfi,
        layout,
        notes,
    })
}

type Providers = BTreeMap<String, Vec<Provider>>;

fn providers(objects: &[&ObjectInfo]) -> Providers {
    let mut result: Providers = BTreeMap::new();
    for object in objects {
        for (symbol, crc) in &object.info.exported {
            result.entry(symbol.clone()).or_default().push(Provider {
                object: object.label.clone(),
                crc: crc.clone(),
                class: object
                    .classes
                    .get(symbol)
                    .copied()
                    .unwrap_or(ExportClass::Unknown),
            });
        }
    }
    result
}

fn import_check(module: &str, symbol: &str, recorded: &str, providers: &[Provider]) -> ImportCheck {
    ImportCheck {
        module: module.into(),
        symbol: symbol.into(),
        recorded: recorded.into(),
        providers: providers.to_vec(),
        satisfied: (!providers.is_empty())
            .then(|| providers.iter().all(|p| p.crc.as_deref() == Some(recorded))),
    }
}

fn compare_crcs(
    ours: &[&ObjectInfo],
    replaced: &[&ObjectInfo],
    consumers: &[&ObjectInfo],
    symvers: &BTreeMap<String, Export>,
) -> CrcReport {
    let our_exports = providers(ours);
    let stock_exports = providers(replaced);
    let consumer_exports = providers(consumers);
    let mut report = CrcReport::default();
    for stock in replaced {
        for (symbol, stock_crc) in &stock.info.exported {
            let stock_class = stock
                .classes
                .get(symbol)
                .copied()
                .unwrap_or(ExportClass::Unknown);
            let ours = our_exports.get(symbol).cloned().unwrap_or_default();
            let mut issues = Vec::new();
            if ours.is_empty() {
                issues.push("missing_in_ours".into());
            } else {
                if stock_crc.is_none() || ours.iter().any(|p| p.crc.is_none()) {
                    issues.push("crc_unavailable".into());
                }
                if ours.iter().any(|p| p.crc != *stock_crc) {
                    issues.push("crc_differs".into());
                }
                if ours.iter().any(|p| p.class != stock_class) {
                    issues.push("export_class_differs".into());
                }
            }
            report.exports.push(ExportCheck {
                stock: stock.label.clone(),
                symbol: symbol.clone(),
                stock_crc: stock_crc.clone(),
                stock_class,
                ours,
                issues,
            });
        }
    }
    for (symbol, providers) in &our_exports {
        if !stock_exports.contains_key(symbol) {
            report.extra_exports.push(ExtraExport {
                symbol: symbol.clone(),
                providers: providers.clone(),
            });
        }
    }
    for consumer in consumers {
        let start = report.consumer_imports.len();
        for (symbol, crc) in &consumer.info.versions {
            if stock_exports.contains_key(symbol) {
                let mut check = import_check(
                    &consumer.label,
                    symbol,
                    crc,
                    our_exports.get(symbol).map_or(&[], Vec::as_slice),
                );
                check.satisfied = Some(check.satisfied.unwrap_or(false));
                report.consumer_imports.push(check);
            }
        }
        let imports = &report.consumer_imports[start..];
        report.consumers.push(ConsumerStatus {
            module: consumer.label.clone(),
            imports_from_replaced: imports.len(),
            loads_on_ours: imports.iter().all(|c| c.satisfied == Some(true)),
        });
    }
    for object in ours.iter().filter(|o| !o.executable) {
        for (symbol, crc) in &object.info.versions {
            let fallback = symvers.get(symbol).map(|export| {
                vec![Provider {
                    object: format!("symvers:{}", export.module),
                    crc: Some(export.crc.clone()),
                    class: symvers_class(&export.kind),
                }]
            });
            let resolved = consumer_exports
                .get(symbol)
                .or_else(|| our_exports.get(symbol))
                .or(fallback.as_ref());
            let check = import_check(
                &object.label,
                symbol,
                crc,
                resolved.map_or(&[], Vec::as_slice),
            );
            if check.satisfied.is_none() {
                report.unresolved_imports.push(check);
            } else {
                report.our_imports.push(check);
            }
        }
    }
    report
}

fn symvers_class(kind: &str) -> ExportClass {
    match kind {
        "EXPORT_SYMBOL" => ExportClass::Normal,
        "EXPORT_SYMBOL_GPL" => ExportClass::Gpl,
        _ => ExportClass::Unknown,
    }
}

#[derive(Debug, Clone, Copy)]
enum PadRelocation {
    Page,
    Address(i64),
}

fn read_object(
    path: &Path,
    vendor_base: u64,
    symvers: &BTreeMap<String, Export>,
) -> Result<ObjectInfo> {
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut object = analyze_object(path, &data, vendor_base, symvers)
        .with_context(|| format!("analyze {}", path.display()))?;
    object.native_routes = indirect_routes(path)?;
    object.call_routes = call_routes(path)?;
    Ok(object)
}

fn analyze_object(
    path: &Path,
    data: &[u8],
    vendor_base: u64,
    symvers: &BTreeMap<String, Export>,
) -> Result<ObjectInfo> {
    let file = object::File::parse(data).context("not a readable ELF object")?;
    if file.architecture() != Architecture::Aarch64
        || !file.is_little_endian()
        || !matches!(
            file.kind(),
            ObjectKind::Relocatable | ObjectKind::Executable | ObjectKind::Dynamic
        )
    {
        bail!("expected a little-endian arm64 ET_REL module or ET_EXEC/ET_DYN vmlinux");
    }
    let executable = matches!(file.kind(), ObjectKind::Executable | ObjectKind::Dynamic);
    let mut info = modcheck::parse_module(data)?;
    let mut classes = BTreeMap::new();
    let mut objects = BTreeMap::new();
    let mut symbols_by_section: BTreeMap<usize, Vec<(u64, u64, String)>> = BTreeMap::new();
    let mut pad_addresses = BTreeSet::new();
    let mut tracepoint_addresses: TracepointAddresses = BTreeMap::new();
    let mut mappings: BTreeMap<usize, BTreeMap<u64, bool>> = BTreeMap::new();
    for symbol in file.symbols().filter(|s| !s.is_undefined()) {
        let Ok(name) = symbol.name() else { continue };
        // AArch64 mapping symbols distinguish literal data (including kCFI
        // words) from instructions. A direct-only helper may have no prefix.
        if matches!(name.split('.').next(), Some("$d" | "$x"))
            && let Some(index) = symbol.section_index()
        {
            let section = file.section_by_index(index)?;
            if let Some(offset) = symbol.address().checked_sub(section.address()) {
                mappings
                    .entry(index.0)
                    .or_default()
                    .insert(offset, name.starts_with("$d"));
            }
        }
        if let Some(export) = name.strip_prefix("__ksymtab_") {
            let section = symbol
                .section_index()
                .and_then(|i| file.section_by_index(i).ok());
            let section = section.as_ref().and_then(|s| s.name().ok()).unwrap_or("");
            let class = if section.contains("ksymtab_gpl") {
                ExportClass::Gpl
            } else if section.contains("ksymtab") {
                ExportClass::Normal
            } else {
                ExportClass::Unknown
            };
            classes.insert(export.to_string(), class);
        }
        if symbol.kind() == SymbolKind::Data {
            objects.insert(name.to_string(), symbol.size());
            if executable
                && symbol.size() >= 0x50
                && let (Some(event), Some(index)) =
                    (name.strip_prefix("__tracepoint_"), symbol.section_index())
            {
                let section = file.section_by_index(index)?;
                if symbol
                    .address()
                    .checked_sub(section.address())
                    .and_then(|offset| offset.checked_add(0x50))
                    .is_some_and(|end| end <= section.size())
                    && let Some(address) = symbol.address().checked_add(0x48)
                {
                    tracepoint_addresses
                        .entry(address)
                        .or_default()
                        .insert(event.to_string());
                }
            }
        }
        if name == "vendor_data_pad" && executable {
            pad_addresses.insert(symbol.address());
        }
        if symbol.kind() == SymbolKind::Text
            && !name.is_empty()
            && let Some(index) = symbol.section_index()
        {
            let section = file.section_by_index(index)?;
            if let Some(offset) = symbol.address().checked_sub(section.address()) {
                symbols_by_section.entry(index.0).or_default().push((
                    offset,
                    symbol.size(),
                    name.to_string(),
                ));
            }
        }
    }
    if executable {
        for (name, crc) in &mut info.exported {
            if let Some(export) = symvers.get(name).filter(|e| e.module == "vmlinux") {
                if crc.is_none() {
                    *crc = Some(export.crc.clone());
                }
                if classes.get(name).is_none_or(|c| *c == ExportClass::Unknown) {
                    classes.insert(name.clone(), symvers_class(&export.kind));
                }
            }
        }
    }
    let label = path.display().to_string();
    let name = module_name(
        info.modinfo_value("name")
            .unwrap_or_else(|| path.file_stem().and_then(|n| n.to_str()).unwrap_or("")),
    );
    // Static-key sites are NOPs in ET_REL code. The kernel later patches them
    // into branches; __jump_table's paired PREL32 relocations prove both CFG
    // successors even when the target block follows an otherwise final RET.
    let mut jump_targets: BTreeMap<usize, BTreeMap<u64, u64>> = BTreeMap::new();
    if let Some(table) = file.section_by_name("__jump_table") {
        let mut entries: BTreeMap<u64, [Option<(usize, u64)>; 2]> = BTreeMap::new();
        for (offset, relocation) in table.relocations() {
            let slot = offset % 16;
            if slot != 0 && slot != 4 {
                continue;
            }
            if !matches!(
                relocation.flags(),
                RelocationFlags::Elf {
                    r_type: object::elf::R_AARCH64_PREL32
                }
            ) {
                continue;
            }
            let RelocationTarget::Symbol(index) = relocation.target() else {
                continue;
            };
            let symbol = file.symbol_by_index(index)?;
            let Some(section) = symbol.section_index() else {
                continue;
            };
            let address = symbol
                .address()
                .checked_sub(file.section_by_index(section)?.address())
                .and_then(|value| value.checked_add_signed(relocation.addend()));
            if let Some(address) = address {
                entries.entry(offset / 16).or_insert([None; 2])[(slot / 4) as usize] =
                    Some((section.0, address));
            }
        }
        for [code, target] in entries.into_values() {
            if let (Some((section, code)), Some((target_section, target))) = (code, target)
                && section == target_section
            {
                jump_targets
                    .entry(section)
                    .or_default()
                    .insert(code, target);
            }
        }
        if executable {
            // Linked jump entries retain signed PREL32 values, not relocations.
            // Each displacement is relative to its own field, including target.
            let text: Vec<_> = file
                .sections()
                .filter(|s| s.kind() == object::SectionKind::Text)
                .collect();
            for (index, entry) in table.data()?.as_chunks::<16>().0.iter().enumerate() {
                let field = table.address().checked_add(index as u64 * 16);
                let code = field.and_then(|pc| {
                    pc.checked_add_signed(i64::from(i32::from_le_bytes(
                        entry[..4].try_into().expect("four-byte displacement"),
                    )))
                });
                let target = field.and_then(|pc| pc.checked_add(4)).and_then(|pc| {
                    pc.checked_add_signed(i64::from(i32::from_le_bytes(
                        entry[4..8].try_into().expect("four-byte displacement"),
                    )))
                });
                if let (Some(code), Some(target)) = (code, target) {
                    for section in &text {
                        let offsets = code
                            .checked_sub(section.address())
                            .zip(target.checked_sub(section.address()));
                        if let Some((code, target)) = offsets.filter(|(code, target)| {
                            *code % 4 == 0
                                && *target % 4 == 0
                                && *code < section.size()
                                && *target < section.size()
                        }) {
                            jump_targets
                                .entry(section.index().0)
                                .or_default()
                                .insert(code, target);
                        }
                    }
                }
            }
        }
    }
    let mut functions = Vec::new();
    let mut addends: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    for section in file.sections() {
        let mut trace_relocations = BTreeMap::new();
        let mut pad_relocations = BTreeMap::new();
        let mut branch_relocations = BTreeSet::new();
        for (offset, relocation) in section.relocations() {
            if matches!(
                relocation.flags(),
                RelocationFlags::Elf {
                    r_type: object::elf::R_AARCH64_CALL26 | object::elf::R_AARCH64_JUMP26
                }
            ) {
                branch_relocations.insert(offset);
            }
            if let RelocationTarget::Symbol(index) = relocation.target() {
                let symbol = file.symbol_by_index(index)?;
                let name = symbol.name().unwrap_or("");
                if !name.is_empty() {
                    addends
                        .entry(name.to_string())
                        .or_default()
                        .insert(relocation.addend());
                }
                if let Some(event) = name.strip_prefix("__tracepoint_")
                    && let RelocationFlags::Elf { r_type } = relocation.flags()
                {
                    trace_relocations.insert(
                        offset,
                        TraceRelocation {
                            event: event.to_string(),
                            kind: r_type,
                            addend: relocation.addend(),
                        },
                    );
                }
                if name == "vendor_data_pad"
                    && let RelocationFlags::Elf { r_type } = relocation.flags()
                {
                    match r_type {
                        object::elf::R_AARCH64_ADR_PREL_PG_HI21
                        | object::elf::R_AARCH64_ADR_PREL_PG_HI21_NC => {
                            pad_relocations.insert(offset, PadRelocation::Page);
                        }
                        object::elf::R_AARCH64_ADD_ABS_LO12_NC => {
                            pad_relocations
                                .insert(offset, PadRelocation::Address(relocation.addend()));
                        }
                        _ => {}
                    }
                }
            }
        }
        let Some(mut symbols) = symbols_by_section.remove(&section.index().0) else {
            continue;
        };
        let trace_events: Vec<_> = trace_relocations
            .values()
            .map(|r| r.event.as_str())
            .chain(tracepoint_addresses.values().flatten().map(String::as_str))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        symbols.sort();
        let bytes = section.data()?;
        for (index, (offset, size, name)) in symbols.iter().enumerate() {
            let start =
                usize::try_from(*offset).context("function section offset exceeds usize")?;
            if start > bytes.len() {
                bail!("function {name} lies outside its section");
            }
            // Assemblers may leave STT_FUNC size zero. Stop at the next distinct
            // function address in that case, preserving aliases at the same address.
            let inferred_end = symbols[index + 1..]
                .iter()
                .find(|(next, _, _)| next > offset)
                .map_or(bytes.len() as u64, |(next, _, _)| *next);
            let end = if *size == 0 {
                inferred_end
            } else {
                offset
                    .checked_add(*size)
                    .context("function size overflow")?
            };
            let end = usize::try_from(end).context("function end exceeds usize")?;
            let code = bytes
                .get(start..end)
                .with_context(|| format!("function {name} extends outside its section"))?;
            let prefix_hash = start
                .checked_sub(4)
                .filter(|p| {
                    mappings
                        .get(&section.index().0)
                        .and_then(|m| m.range(..=(*p as u64)).next_back())
                        .is_none_or(|(_, is_data)| *is_data)
                })
                .and_then(|p| bytes.get(p..start))
                .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
            let address = section
                .address()
                .checked_add(*offset)
                .context("function address overflow")?;
            functions.push(Function {
                reference: FunctionRef {
                    object: label.clone(),
                    name: name.clone(),
                    section: section.name()?.to_string(),
                    offset: *offset,
                    address,
                    size: code.len() as u64,
                    prefix_hash,
                },
                trace_calls: trace_call_sites(
                    code,
                    *offset,
                    &trace_relocations,
                    &branch_relocations,
                    jump_targets
                        .get(&section.index().0)
                        .unwrap_or(&BTreeMap::new()),
                    executable.then_some((address, &tracepoint_addresses)),
                    &trace_events,
                ),
                calls: call_sites(code),
                accesses: vendor_accesses(
                    code,
                    *offset,
                    address,
                    vendor_base,
                    &pad_relocations,
                    &pad_addresses,
                    &branch_relocations,
                )?,
            });
        }
    }
    functions.sort_by(|a, b| {
        (&a.reference.name, &a.reference.section, a.reference.offset).cmp(&(
            &b.reference.name,
            &b.reference.section,
            b.reference.offset,
        ))
    });
    Ok(ObjectInfo {
        label,
        name,
        executable,
        info,
        classes,
        functions,
        native_routes: BTreeMap::new(),
        call_routes: Vec::new(),
        objects,
        addends,
    })
}

fn words(code: &[u8]) -> Vec<u32> {
    code.as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

/// A function's entry identity and checked indirect calls, without layout heuristics.
#[derive(Debug, Clone)]
pub(crate) struct KcfiFunction {
    pub reference: FunctionRef,
    pub calls: Vec<CallSite>,
}

/// Read selected native arm64 functions using the same decoder as module comparison.
pub(crate) fn read_kcfi(path: &Path, select: impl Fn(&str) -> bool) -> Result<Vec<KcfiFunction>> {
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let file = object::File::parse(data.as_slice()).context("kCFI requires a native ELF object")?;
    if file.architecture() != Architecture::Aarch64 || !file.is_little_endian() {
        bail!("{}: kCFI requires little-endian arm64", path.display());
    }
    let mut mappings: BTreeMap<usize, BTreeMap<u64, bool>> = BTreeMap::new();
    let mut ends: BTreeMap<usize, BTreeSet<u64>> = BTreeMap::new();
    for symbol in file.symbols().filter(|s| !s.is_undefined()) {
        let (Ok(name), Some(index)) = (symbol.name(), symbol.section_index()) else {
            continue;
        };
        let section = file.section_by_index(index)?;
        let offset = symbol.address().saturating_sub(section.address());
        if matches!(name.split('.').next(), Some("$d" | "$x")) {
            mappings
                .entry(index.0)
                .or_default()
                .insert(offset, name.starts_with("$d"));
        }
        if symbol.kind() == SymbolKind::Text {
            ends.entry(index.0).or_default().insert(offset);
        }
    }
    let mut functions = Vec::new();
    for symbol in file.symbols().filter(|s| !s.is_undefined()) {
        let name = symbol.name()?;
        if !select(name) {
            continue;
        }
        if symbol.kind() != SymbolKind::Text {
            bail!(
                "{}: kCFI candidate {name} is not a function",
                path.display()
            );
        }
        let index = symbol
            .section_index()
            .context("kCFI function has no section")?;
        let section = file.section_by_index(index)?;
        let offset = symbol
            .address()
            .checked_sub(section.address())
            .context("invalid function address")?;
        let bytes = section.data()?;
        let start = usize::try_from(offset)?;
        let size = if symbol.size() != 0 {
            symbol.size()
        } else {
            ends.get(&index.0)
                .and_then(|ends| {
                    ends.range((
                        std::ops::Bound::Excluded(offset),
                        std::ops::Bound::Unbounded,
                    ))
                    .next()
                })
                .copied()
                .unwrap_or(bytes.len() as u64)
                .checked_sub(offset)
                .context("invalid function end")?
        };
        let end = usize::try_from(offset.checked_add(size).context("function size overflow")?)?;
        let code = bytes
            .get(start..end)
            .context("function exceeds its section")?;
        let prefix_hash = start
            .checked_sub(4)
            .filter(|p| {
                mappings
                    .get(&index.0)
                    .and_then(|m| m.range(..=(*p as u64)).next_back())
                    .is_some_and(|(_, is_data)| *is_data)
            })
            .and_then(|p| bytes.get(p..start))
            .map(|b| u32::from_le_bytes(b.try_into().expect("four-byte prefix")));
        functions.push(KcfiFunction {
            reference: FunctionRef {
                object: path.display().to_string(),
                name: name.to_string(),
                section: section.name()?.to_string(),
                offset,
                address: symbol.address(),
                size,
                prefix_hash,
            },
            calls: call_sites(code),
        });
    }
    Ok(functions)
}

fn kcfi_load(word: u32) -> Option<(u8, u8)> {
    if word & 0xffff_fc00 != 0xb85f_c000 {
        return None;
    }
    let target = ((word >> 5) & 31) as u8;
    let loaded = (word & 31) as u8;
    // LLVM 22 uses W9 with a tail-call target in X16. Earlier compilers use W16.
    // Neither the loaded hash nor the branch target may be overwritten by W17's
    // expected hash, and loading the hash must not destroy the target address.
    (target != 17 && target != 31 && loaded != 17 && loaded != 31 && target != loaded)
        .then_some((target, loaded))
}

fn kcfi_movz(word: u32) -> Option<u16> {
    (word & 0xffe0_001f == 0x5280_0011).then_some(((word >> 5) & 0xffff) as u16)
}

fn kcfi_movk_low(word: u32) -> Option<u16> {
    (word & 0xffe0_001f == 0x7280_0011).then_some(((word >> 5) & 0xffff) as u16)
}

fn kcfi_movk(word: u32) -> Option<u16> {
    (word & 0xffe0_001f == 0x72a0_0011).then_some(((word >> 5) & 0xffff) as u16)
}

fn indirect_branch(word: u32) -> Option<(u8, bool)> {
    match word & 0xffff_fc1f {
        0xd61f_0000 => Some((((word >> 5) & 31) as u8, false)),
        0xd63f_0000 => Some((((word >> 5) & 31) as u8, true)),
        _ => None,
    }
}

fn call_sites(code: &[u8]) -> Vec<CallSite> {
    let instructions = words(code);
    let mut sites = Vec::new();
    for (index, word) in instructions.iter().enumerate() {
        let Some((register, loaded)) = kcfi_load(*word) else {
            continue;
        };
        let mut lo = None;
        let mut hi = None;
        let mut last_move = index;
        for (next, word) in instructions.iter().enumerate().skip(index + 1).take(4) {
            if let Some(imm) = kcfi_movz(*word).or_else(|| kcfi_movk_low(*word)) {
                lo = Some(imm);
                // Vendor clang also emits MOVK for both halves. Both writes
                // together define all 32 bits regardless of W17's old value.
                hi = None;
                last_move = next;
            } else if lo.is_some()
                && let Some(imm) = kcfi_movk(*word)
            {
                hi = Some(imm);
                last_move = next;
            }
        }
        let (Some(lo), Some(hi)) = (lo, hi) else {
            continue;
        };
        let mut compared = false;
        let mut conditional = false;
        let mut trapped = false;
        for (next, word) in instructions.iter().enumerate().skip(last_move + 1).take(8) {
            if *word == (0x6b11_001f | (u32::from(loaded) << 5)) {
                // CMP the actual loaded hash register with W17.
                compared = true;
            } else if compared && word & 0xff00_001f == 0x5400_0000 {
                // B.EQ
                conditional = true;
            } else if conditional
                && word & 0xffe0_001f == 0xd420_0000
                && (word >> 5) & 0xff00 == 0x8200
            {
                trapped = true;
            } else if let Some((target, _)) = indirect_branch(*word) {
                if trapped && target == register {
                    sites.push(CallSite {
                        hash: u32::from(lo) | (u32::from(hi) << 16),
                        offset: (next * 4) as u64,
                        check_offset: (index * 4) as u64,
                    });
                }
                break;
            }
        }
    }
    sites
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AddImmediate {
    dest: usize,
    base: usize,
    immediate: u64,
}

fn add_immediate(word: u32) -> Option<AddImmediate> {
    (word & 0xff80_0000 == 0x9100_0000).then(|| AddImmediate {
        dest: (word & 31) as usize,
        base: ((word >> 5) & 31) as usize,
        immediate: u64::from((word >> 10) & 0xfff) << if word & (1 << 22) != 0 { 12 } else { 0 },
    })
}

fn add_register(word: u32) -> Option<(usize, usize, usize)> {
    (word & 0xffe0_fc00 == 0x8b00_0000).then_some((
        (word & 31) as usize,
        ((word >> 5) & 31) as usize,
        ((word >> 16) & 31) as usize,
    ))
}

fn csel(word: u32) -> Option<(usize, usize, usize)> {
    (word & 0xffe0_0c00 == 0x9a80_0000).then_some((
        (word & 31) as usize,
        ((word >> 5) & 31) as usize,
        ((word >> 16) & 31) as usize,
    ))
}

fn sign_extend(value: u32, bits: u32) -> i64 {
    i64::from((value << (32 - bits)) as i32 >> (32 - bits))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Memory {
    base: usize,
    first: usize,
    second: Option<usize>,
    offset: i64,
    width: u8,
    kind: AccessKind,
    writeback: Option<i64>,
}

fn memory(word: u32) -> Option<Memory> {
    let base = ((word >> 5) & 31) as usize;
    let first = (word & 31) as usize;
    let size = word >> 30;
    let opc = (word >> 22) & 3;
    if word & 0x3f00_0000 == 0x3900_0000 || word & 0x3f20_0000 == 0x3800_0000 {
        // Exclude prefetch and reserved signed-load sizes, but retain the
        // memory width (rather than destination width) of sign-extending loads.
        if (size == 3 && opc >= 2) || (size == 2 && opc == 3) {
            return None;
        }
        let width = 1u8 << size;
        let unsigned = word & 0x0100_0000 != 0;
        let mode = (word >> 10) & 3;
        if !unsigned && mode == 2 {
            // unprivileged forms are outside this scan
            return None;
        }
        let immediate = if unsigned {
            i64::from((word >> 10) & 0xfff) * i64::from(width)
        } else {
            sign_extend((word >> 12) & 0x1ff, 9)
        };
        return Some(Memory {
            base,
            first,
            second: None,
            offset: if !unsigned && mode == 1 { 0 } else { immediate },
            width,
            kind: if opc == 0 {
                AccessKind::Store
            } else {
                AccessKind::Load
            },
            writeback: (!unsigned && (mode == 1 || mode == 3)).then_some(immediate),
        });
    }
    if word & 0x3e00_0000 == 0x2800_0000 {
        let load = word & (1 << 22) != 0;
        let width = match size {
            0 => 4,
            1 if load => 4, // LDPSW
            2 => 8,
            _ => return None,
        };
        let immediate = sign_extend((word >> 15) & 0x7f, 7) * i64::from(width);
        let mode = (word >> 23) & 3;
        return Some(Memory {
            base,
            first,
            second: Some(((word >> 10) & 31) as usize),
            offset: if mode == 1 { 0 } else { immediate },
            width,
            kind: if load {
                AccessKind::Load
            } else {
                AccessKind::Store
            },
            writeback: (mode == 1 || mode == 3).then_some(immediate),
        });
    }
    None
}

fn branch_displacement(word: u32) -> Option<i64> {
    if word & 0x7c00_0000 == 0x1400_0000 {
        // B, BL
        Some(sign_extend(word & 0x03ff_ffff, 26) * 4)
    } else if word & 0xff00_0010 == 0x5400_0000 || word & 0x7e00_0000 == 0x3400_0000 {
        Some(sign_extend((word >> 5) & 0x7ffff, 19) * 4) // B.cond, CBZ/CBNZ
    } else if word & 0x7e00_0000 == 0x3600_0000 {
        Some(sign_extend((word >> 5) & 0x3fff, 14) * 4) // TBZ/TBNZ
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Register {
    Unknown,
    Constant(u64),
    Vendor(i64),
    PadPage,
    Page(u64),
}

fn vendor_accesses(
    code: &[u8],
    section_offset: u64,
    address: u64,
    vendor_base: u64,
    pad_relocations: &BTreeMap<u64, PadRelocation>,
    pad_addresses: &BTreeSet<u64>,
    branch_relocations: &BTreeSet<u64>,
) -> Result<BTreeSet<Access>> {
    let instructions = words(code);
    let targets: BTreeSet<u64> = instructions
        .iter()
        .enumerate()
        .filter_map(|(index, word)| {
            let offset = (index * 4) as u64;
            let instruction = section_offset.checked_add(offset)?;
            if branch_relocations.contains(&instruction) {
                return None; // ET_REL immediates do not identify the relocated target.
            }
            offset.checked_add_signed(branch_displacement(*word)?)
        })
        .collect();
    let mut registers = [Register::Unknown; 32];
    let mut accesses = BTreeSet::new();
    for (index, word) in instructions.iter().copied().enumerate() {
        let offset = index as u64 * 4;
        if targets.contains(&offset) {
            registers.fill(Register::Unknown);
        }
        registers[31] = Register::Unknown; // SP/XZR is never a tracked task pointer.
        let dest = (word & 31) as usize;
        let instruction = section_offset
            .checked_add(offset)
            .context("instruction section offset overflow")?;
        let relocation = pad_relocations.get(&instruction);
        if word & 0x9f00_0000 == 0x9000_0000 {
            // ADRP
            registers[dest] = if matches!(relocation, Some(PadRelocation::Page)) {
                Register::PadPage
            } else {
                let immediate =
                    sign_extend(((word >> 29) & 3) | (((word >> 5) & 0x7ffff) << 2), 21) * 4096;
                let pc = address
                    .checked_add(offset)
                    .context("instruction address overflow")?;
                Register::Page(
                    (pc & !0xfff)
                        .checked_add_signed(immediate)
                        .context("ADRP address overflow")?,
                )
            };
        } else if let Some(add) = add_immediate(word) {
            registers[add.dest] = match (relocation, registers[add.base]) {
                (Some(PadRelocation::Address(k)), Register::PadPage) => Register::Vendor(*k),
                (_, Register::Page(page))
                    if pad_addresses.contains(
                        &page
                            .checked_add(add.immediate)
                            .context("ADD address overflow")?,
                    ) =>
                {
                    Register::Vendor(0)
                }
                (_, Register::Vendor(k)) => k
                    .checked_add(add.immediate as i64)
                    .map_or(Register::Unknown, Register::Vendor),
                _ if add.immediate == vendor_base => Register::Vendor(0),
                _ => Register::Unknown,
            };
        } else if word & 0x7f80_0000 == 0x5280_0000 {
            // MOVZ W/X
            let shift = ((word >> 21) & 3) * 16;
            registers[dest] = Register::Constant(u64::from((word >> 5) & 0xffff) << shift);
        } else if word & 0x7f80_0000 == 0x7280_0000 {
            // MOVK W/X
            registers[dest] = match registers[dest] {
                Register::Constant(value) => {
                    let shift = ((word >> 21) & 3) * 16;
                    let value =
                        value & !(0xffff << shift) | (u64::from((word >> 5) & 0xffff) << shift);
                    Register::Constant(if word >> 31 == 0 {
                        value & 0xffff_ffff
                    } else {
                        value
                    })
                }
                _ => Register::Unknown,
            };
        } else if let Some((dest, _base, other)) = add_register(word) {
            registers[dest] = if registers[other] == Register::Constant(vendor_base) {
                Register::Vendor(0)
            } else {
                Register::Unknown
            };
        } else if let Some((dest, first, second)) = csel(word) {
            registers[dest] = if registers[first] == Register::Vendor(0)
                && registers[second] == Register::Vendor(0)
            {
                Register::Vendor(0)
            } else {
                Register::Unknown
            };
        } else if let Some(mem) = memory(word) {
            let previous_base = registers[mem.base];
            if let Register::Vendor(k) = previous_base
                && let Some(offset) = k.checked_add(mem.offset)
            {
                accesses.insert(Access {
                    offset,
                    width: mem.width,
                    kind: mem.kind,
                });
                if mem.second.is_some()
                    && let Some(offset) = offset.checked_add(i64::from(mem.width))
                {
                    accesses.insert(Access {
                        offset,
                        width: mem.width,
                        kind: mem.kind,
                    });
                }
            }
            if mem.kind == AccessKind::Load {
                registers[mem.first] = Register::Unknown;
                if let Some(second) = mem.second {
                    registers[second] = Register::Unknown;
                }
            }
            if let Some(delta) = mem.writeback {
                registers[mem.base] = match previous_base {
                    Register::Vendor(k) => k
                        .checked_add(delta)
                        .map_or(Register::Unknown, Register::Vendor),
                    _ => Register::Unknown,
                };
            }
        } else if word & 0xfc00_0000 == 0x9400_0000
            || indirect_branch(word).is_some_and(|(_, link)| link)
        {
            registers[..19].fill(Register::Unknown); // AAPCS64 caller-saved registers
            registers[30] = Register::Unknown;
        } else if word & 0xfc00_0000 == 0x1400_0000
            || indirect_branch(word).is_some()
            || word & 0xffff_fc1f == 0xd65f_0000
        {
            registers.fill(Register::Unknown);
        } else if branch_displacement(word).is_some()
            || word & 0xffff_f01f == 0xd503_201f // hints (NOP, BTI, PACIASP, ...)
            || word & 0xfff0_0000 == 0xd510_0000
        // MSR
        {
            // No tracked general register is written.
        } else {
            // Most data-processing instructions and MRS write Rd/Rt. Other
            // memory encodings may write Rt, a status register and/or a base;
            // discard all state when their write set is not decoded here.
            if matches!((word >> 25) & 15, 4 | 6 | 12 | 14) {
                registers.fill(Register::Unknown);
            } else {
                registers[dest] = Register::Unknown;
            }
        }
    }
    Ok(accesses)
}

fn matching_functions<'a>(stock: &ObjectInfo, ours: &[&'a ObjectInfo]) -> Vec<&'a Function> {
    let named: Vec<_> = ours
        .iter()
        .filter(|o| !o.executable && o.name == stock.name)
        .collect();
    if !named.is_empty() {
        named.into_iter().flat_map(|o| &o.functions).collect()
    } else {
        let names: BTreeSet<_> = stock
            .functions
            .iter()
            .map(|f| f.reference.name.as_str())
            .collect();
        ours.iter()
            .flat_map(|o| &o.functions)
            .filter(|f| names.contains(f.reference.name.as_str()))
            .collect()
    }
}

fn function_names<'a>(
    functions: impl IntoIterator<Item = &'a Function>,
) -> BTreeMap<&'a str, Vec<&'a Function>> {
    let mut names: BTreeMap<&str, Vec<&Function>> = BTreeMap::new();
    for function in functions {
        names
            .entry(&function.reference.name)
            .or_default()
            .push(function);
    }
    names
}

fn hash_counts(functions: &[&Function], multiset: bool) -> BTreeMap<u32, usize> {
    let mut result = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for function in functions {
        let reference = &function.reference;
        // Aliases refer to the same instructions, not additional call sites.
        if !seen.insert((&reference.object, &reference.section, reference.offset)) {
            continue;
        }
        for site in &function.calls {
            let count = result.entry(site.hash).or_default();
            if multiset {
                *count += 1;
            } else {
                *count = 1;
            }
        }
    }
    result
}

fn multiset_difference(
    left: &BTreeMap<u32, usize>,
    right: &BTreeMap<u32, usize>,
) -> BTreeMap<u32, usize> {
    left.iter()
        .filter_map(|(hash, count)| {
            let delta = count.saturating_sub(right.get(hash).copied().unwrap_or(0));
            (delta != 0).then_some((*hash, delta))
        })
        .collect()
}

fn function_objects(functions: &[&Function]) -> Vec<String> {
    functions
        .iter()
        .map(|f| f.reference.object.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn call_diff(
    stock: &str,
    name: Option<&str>,
    stock_functions: &[&Function],
    ours: &[&Function],
) -> CallDiff {
    let stock_hashes = hash_counts(stock_functions, name.is_none());
    let our_hashes = hash_counts(ours, name.is_none());
    CallDiff {
        stock: stock.into(),
        function: name.map(str::to_string),
        our_objects: function_objects(ours),
        only_stock: multiset_difference(&stock_hashes, &our_hashes),
        only_ours: multiset_difference(&our_hashes, &stock_hashes),
        stock_hashes,
        our_hashes,
    }
}

fn kcfi_function(function: &Function) -> KcfiFunction {
    KcfiFunction {
        reference: function.reference.clone(),
        calls: function.calls.clone(),
    }
}

/// Validate actual instructions before attributing shared/folded native callers to the C API.
fn validate_native_routes(ours: &[&ObjectInfo]) -> Result<()> {
    for object in ours {
        for (caller, target) in &object.native_routes {
            let callers: Vec<_> = object
                .functions
                .iter()
                .filter(|f| &f.reference.name == caller)
                .map(kcfi_function)
                .collect();
            let references: Vec<_> = object
                .functions
                .iter()
                .filter(|f| &f.reference.name == target)
                .map(kcfi_function)
                .collect();
            ensure_indirect(caller, &callers, &references)?;
            if !references[0].calls.is_empty() {
                bail!("{target}: generated C wrapper contains an unexpected indirect call");
            }
        }
    }
    for route in ours.iter().flat_map(|o| &o.call_routes) {
        let functions = || ours.iter().flat_map(|o| &o.functions);
        let callers: Vec<_> = functions()
            .filter(|f| f.reference.name == route.caller)
            .map(kcfi_function)
            .collect();
        let references: Vec<_> = functions()
            .filter(|f| f.reference.name == route.reference)
            .map(kcfi_function)
            .collect();
        ensure_indirect(&route.caller, &callers, &references).context(
            "registered indirect route requires its caller and C reference among --ours inputs",
        )?;
    }
    Ok(())
}

fn logical_functions(
    stock: &ObjectInfo,
    ours: &[&ObjectInfo],
) -> (Vec<Function>, BTreeSet<String>) {
    let mut functions: Vec<_> = matching_functions(stock, ours)
        .into_iter()
        .cloned()
        .collect();
    let mut logical = BTreeSet::new();
    // A module owns its inventory. Executable inventories span multiple stock
    // modules, whose common names (e.g. init_module) need type evidence as well.
    let has_named = ours.iter().any(|o| !o.executable && o.name == stock.name);
    let route_objects: Vec<_> = ours
        .iter()
        .copied()
        .filter(|o| !has_named || o.executable || o.name == stock.name)
        .collect();
    let routes: Vec<_> = route_objects
        .iter()
        .flat_map(|object| {
            object.call_routes.iter().filter(move |route| {
                stock.functions.iter().any(|function| {
                    function.reference.name == route.logical
                        && (!object.executable
                            || ours.iter().flat_map(|o| &o.functions).any(|reference| {
                                reference.reference.name == route.reference
                                    && reference.reference.prefix_hash.is_some_and(|hash| {
                                        function.calls.iter().any(|call| call.hash == hash)
                                    })
                            }))
                })
            })
        })
        .collect();
    for object in ours {
        for (caller, target) in &object.native_routes {
            if !stock.info.exported.contains_key(target) {
                continue;
            }
            let Some(body) = object
                .functions
                .iter()
                .find(|f| &f.reference.name == caller)
            else {
                continue;
            };
            for function in &mut functions {
                if function.reference.object != object.label {
                    continue;
                }
                if &function.reference.name == target {
                    function.calls = body.calls.clone();
                }
                if &function.reference.name == caller {
                    function.calls.clear();
                }
            }
            logical.insert(target.clone());
        }
    }
    // A shared physical call represented by logical identities is counted through those
    // identities only. Its real instructions have already passed validate_native_routes.
    let represented: BTreeSet<_> = routes.iter().map(|route| route.caller.as_str()).collect();
    for function in &mut functions {
        if represented.contains(function.reference.name.as_str()) {
            function.calls.clear();
        }
    }
    // Shared implementations retain each declared logical identity after physical folding.
    for route in routes {
        if let Some(body) = ours
            .iter()
            .flat_map(|o| &o.functions)
            .find(|f| f.reference.name == route.caller)
        {
            let mut function = body.clone();
            function.reference.name = route.logical.clone();
            functions.push(function);
            logical.insert(route.logical.clone());
        }
    }
    (functions, logical)
}

fn logical_hash_counts(
    functions: &[&Function],
    logical: &BTreeSet<String>,
) -> BTreeMap<u32, usize> {
    let physical: Vec<_> = functions
        .iter()
        .copied()
        .filter(|f| !logical.contains(&f.reference.name))
        .collect();
    let mut counts = hash_counts(&physical, true);
    for name in logical {
        let bodies: Vec<_> = functions
            .iter()
            .copied()
            .filter(|f| &f.reference.name == name)
            .collect();
        for hash in hash_counts(&bodies, false).keys() {
            *counts.entry(*hash).or_default() += 1;
        }
    }
    counts
}

// Only normalize a call whose target was loaded from this event's tracepoint
// probe array. A type hash or another trace call in the function is not provenance.
// Unknown instructions/joins lose provenance; unproved calls remain in comparison.
#[derive(Debug)]
struct TraceRelocation {
    event: String,
    kind: u32,
    addend: i64,
}

// Keyed by the linked address of tracepoint.funcs. Ambiguous aliases are not proof.
type TracepointAddresses = BTreeMap<u64, BTreeSet<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TraceValue {
    Unknown,
    Stack(i64),
    Page(usize, i64),
    Address(usize, i64),
    Absolute(u64),
    Probes(usize),
    Callback(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TraceState {
    regs: [TraceValue; 32],
    stack: BTreeMap<i64, TraceValue>,
    escaped_stack: bool,
}

/// Must-provenance over the native CFG. Only __tracepoint_X.funcs (+0x48 in
/// the arm64 kernel tracepoint ABI) -> tracepoint_func.func (+0) is accepted.
/// Analyze iterator bodies too: an ordinary callback inside one is not exempt.
fn trace_call_sites(
    code: &[u8],
    section_offset: u64,
    relocations: &BTreeMap<u64, TraceRelocation>,
    branch_relocations: &BTreeSet<u64>,
    jump_targets: &BTreeMap<u64, u64>,
    linked: Option<(u64, &TracepointAddresses)>,
    events: &[&str],
) -> BTreeMap<u64, String> {
    use TraceValue::*;
    let instructions = words(code);
    if instructions.is_empty() {
        return BTreeMap::new();
    }
    let mut incoming = vec![None; instructions.len()];
    let mut entry = TraceState {
        regs: [Unknown; 32],
        stack: BTreeMap::new(),
        escaped_stack: false,
    };
    entry.regs[31] = Stack(0);
    incoming[0] = Some(entry);
    let mut pending = std::collections::VecDeque::from([0usize]);
    while let Some(index) = pending.pop_front() {
        let mut state = incoming[index].clone().expect("reachable instruction");
        let mut regs = state.regs;
        let word = instructions[index];
        let offset = index as u64 * 4;
        let relocated = branch_relocations.contains(&(section_offset + offset));
        let relocation = relocations.get(&(section_offset + offset));
        let dest = (word & 31) as usize;
        let mut next = vec![index + 1];
        if let Some((_, link)) = indirect_branch(word) {
            if link {
                if regs[..8].iter().any(|r| matches!(r, Stack(_))) {
                    state.escaped_stack = true;
                }
                if state.escaped_stack {
                    state.stack.clear();
                }
                regs[..19].fill(Unknown);
                regs[30] = Unknown;
            } else {
                next.clear();
            }
        } else if word & 0x7c00_0000 == 0x1400_0000 {
            if word & 0x8000_0000 != 0 {
                // BL: external/intra-object call, ABI clobbers.
                if regs[..8].iter().any(|r| matches!(r, Stack(_))) {
                    state.escaped_stack = true;
                }
                // Only the proven trace callback can preserve unescaped private spills.
                state.stack.clear();
                regs[..19].fill(Unknown);
                regs[30] = Unknown;
            } else {
                next.clear();
                if !relocated
                    && let Some(target) =
                        offset.checked_add_signed(branch_displacement(word).unwrap())
                {
                    next.push((target / 4) as usize);
                }
            }
        } else if let Some(displacement) = branch_displacement(word) {
            if !relocated && let Some(target) = offset.checked_add_signed(displacement) {
                next.push((target / 4) as usize);
            }
        } else if word & 0xffff_fc1f == 0xd65f_0000 || word & 0xffe0_001f == 0xd420_0000 {
            next.clear(); // RET or BRK (including the kCFI failure path).
        } else if word & 0x9f00_0000 == 0x9000_0000 {
            let value = relocation
                .filter(|r| {
                    matches!(
                        r.kind,
                        object::elf::R_AARCH64_ADR_PREL_PG_HI21
                            | object::elf::R_AARCH64_ADR_PREL_PG_HI21_NC
                    )
                })
                .map_or_else(
                    || {
                        let delta =
                            sign_extend(((word >> 29) & 3) | (((word >> 5) & 0x7ffff) << 2), 21)
                                * 4096;
                        linked
                            .and_then(|(address, _)| address.checked_add(offset))
                            .and_then(|pc| (pc & !0xfff).checked_add_signed(delta))
                            .map_or(Unknown, Absolute)
                    },
                    |r| Page(events.binary_search(&r.event.as_str()).unwrap(), r.addend),
                );
            if dest != 31 {
                regs[dest] = value;
            } // ADRP XZR does not write SP.
        } else if word & 0x9f00_0000 == 0x1000_0000 {
            // Linker relaxation may replace ADRP/ADD with an ADR to the same object.
            let delta = sign_extend(((word >> 29) & 3) | (((word >> 5) & 0x7ffff) << 2), 21);
            let value = linked
                .and_then(|(address, _)| address.checked_add(offset))
                .and_then(|pc| pc.checked_add_signed(delta))
                .map_or(Unknown, Absolute);
            if dest != 31 {
                regs[dest] = value;
            }
        } else if let Some(add) = add_immediate(word) {
            regs[add.dest] = match (regs[add.base], relocation) {
                (Page(e, addend), Some(r))
                    if r.kind == object::elf::R_AARCH64_ADD_ABS_LO12_NC
                        && events[e] == r.event
                        && addend == r.addend =>
                {
                    Address(e, r.addend)
                }
                (Address(e, k), None) => k
                    .checked_add(add.immediate as i64)
                    .map_or(Unknown, |k| Address(e, k)),
                (Absolute(address), None) => {
                    address.checked_add(add.immediate).map_or(Unknown, Absolute)
                }
                (Probes(e), None) if add.immediate % 24 == 0 => Probes(e),
                (Stack(k), None) => k.checked_add(add.immediate as i64).map_or(Unknown, Stack),
                _ => Unknown,
            };
        } else if word & 0xff80_0000 == 0xd100_0000 {
            let base = ((word >> 5) & 31) as usize;
            let delta =
                i64::from((word >> 10) & 0xfff) << if word & (1 << 22) != 0 { 12 } else { 0 };
            regs[dest] = match regs[base] {
                Stack(k) => k.checked_sub(delta).map_or(Unknown, Stack),
                _ => Unknown,
            };
        } else if word & 0xffe0_ffe0 == 0xaa00_03e0 {
            // MOV Xd, Xm.
            let source = ((word >> 16) & 31) as usize;
            if dest != 31 {
                regs[dest] = if source == 31 { Unknown } else { regs[source] };
            }
        } else if word & 0xffc0_0000 == 0xf980_0000
            || word & 0xff00_0000 == 0xd800_0000
            || word & 0xffff_f01f == 0xd503_301f
        {
            // PRFM and barriers do not write integer registers or private spills.
        } else if word & 0x3f00_0000 == 0x0800_0000 || word & 0x3f20_0c00 == 0x3820_0000 {
            // Exclusive/LSE atomics. Conservatively discard all possible outputs
            // and spilled memory, but retain unaffected callee-saved frame bases.
            if dest != 31 {
                regs[dest] = Unknown;
            }
            let status = ((word >> 16) & 31) as usize;
            if status != 31 {
                regs[status] = Unknown;
            }
            if word & (1 << 21) != 0 && word & 0x3f00_0000 == 0x0800_0000 {
                let second = ((word >> 10) & 31) as usize;
                if second != 31 {
                    regs[second] = Unknown;
                }
            }
            state.stack.clear();
        } else if word & 0x3b20_0c00 == 0x3820_0800 {
            // Integer register-offset load/store: no provenance is inferred for
            // its dynamic address, but only the load destination is clobbered.
            if (word >> 22) & 3 != 0 {
                if dest != 31 {
                    regs[dest] = Unknown;
                }
            } else {
                if dest != 31 && matches!(regs[dest], Stack(_)) {
                    state.escaped_stack = true;
                }
                state.stack.clear();
            }
        } else if let Some(mem) = memory(word) {
            let base = regs[mem.base];
            if mem.kind == AccessKind::Load {
                let first = if mem.width != 8 {
                    Unknown
                } else {
                    match (base, relocation) {
                        (Page(e, addend), Some(r))
                            if r.kind == object::elf::R_AARCH64_LDST64_ABS_LO12_NC
                                && r.addend == 0x48
                                && events[e] == r.event
                                && addend == r.addend =>
                        {
                            Probes(e)
                        }
                        (Address(e, k), None) if k.checked_add(mem.offset) == Some(0x48) => {
                            Probes(e)
                        }
                        (Absolute(address), None) => address
                            .checked_add_signed(mem.offset)
                            .and_then(|address| linked?.1.get(&address))
                            .filter(|events| events.len() == 1)
                            .and_then(|names| names.first())
                            .map_or(Unknown, |event| {
                                Probes(events.binary_search(&event.as_str()).unwrap())
                            }),
                        (Probes(e), None) if mem.offset == 0 => Callback(e),
                        (Stack(k), None) => k
                            .checked_add(mem.offset)
                            .and_then(|k| state.stack.get(&k).copied())
                            .unwrap_or(Unknown),
                        _ => Unknown,
                    }
                };
                if mem.first != 31 {
                    regs[mem.first] = first;
                }
                if let Some(second) = mem.second.filter(|r| *r != 31) {
                    regs[second] = match base {
                        Stack(k) if mem.width == 8 => k
                            .checked_add(mem.offset + 8)
                            .and_then(|k| state.stack.get(&k).copied())
                            .unwrap_or(Unknown),
                        _ => Unknown,
                    };
                }
            } else if let Stack(k) = base {
                if let Some(at) = k.checked_add(mem.offset) {
                    let bytes = i64::from(mem.width) * if mem.second.is_some() { 2 } else { 1 };
                    // Any partial/overlapping write invalidates the entire saved pointer.
                    state
                        .stack
                        .retain(|offset, _| *offset + 8 <= at || *offset >= at + bytes);
                    if mem.width == 8 && !state.escaped_stack {
                        if mem.first != 31 {
                            state.stack.insert(at, regs[mem.first]);
                        }
                        if let Some(second) = mem.second.filter(|r| *r != 31) {
                            state.stack.insert(at + 8, regs[second]);
                        }
                    }
                }
            } else {
                // A stack address stored outside the private frame may escape.
                if (mem.first != 31 && matches!(regs[mem.first], Stack(_)))
                    || mem
                        .second
                        .is_some_and(|r| r != 31 && matches!(regs[r], Stack(_)))
                {
                    state.escaped_stack = true;
                }
                state.stack.clear(); // An unknown-address store could alias a saved slot.
            }
            if let Some(delta) = mem.writeback {
                regs[mem.base] = match base {
                    Probes(e) if delta % 24 == 0 => Probes(e),
                    Stack(k) => k.checked_add(delta).map_or(Unknown, Stack),
                    _ => Unknown,
                };
            }
        } else if matches!((word >> 25) & 0xf, 8 | 9 | 5 | 13) {
            // Data processing (immediate/register): Rd is the only integer output.
            // This includes the kCFI constant construction and CMP (Rd == XZR).
            if dest != 31 {
                regs[dest] = Unknown;
            }
        } else if word & 0xfff0_0000 == 0xd530_0000 {
            // MRS writes only Rt (for example SP_EL0, not the actual SP).
            if dest != 31 {
                regs[dest] = Unknown;
            }
        } else if matches!(word, 0xd503_201f | 0xd503_233f | 0xd503_23bf) {
            // NOP, PACIASP, AUTIASP have no effect on a callback/probe pointer.
        } else {
            // Authenticated/exception-return branches are not modeled by this CFG.
            if word & 0xfe00_0000 == 0xd600_0000 {
                return BTreeMap::new();
            }
            regs.fill(Unknown); // Unsupported instructions never establish provenance.
            state.stack.clear();
        }
        if let Some(target) = jump_targets.get(&(section_offset + offset))
            && let Some(relative) = target.checked_sub(section_offset)
            && relative % 4 == 0
        {
            next.push((relative / 4) as usize);
        }
        state.regs = regs;
        for successor in next.into_iter().filter(|i| *i < instructions.len()) {
            let changed = if let Some(old) = &mut incoming[successor] {
                let before = old.clone();
                for (old, new) in old.regs.iter_mut().zip(regs) {
                    if *old != new {
                        *old = Unknown;
                    }
                }
                old.escaped_stack |= state.escaped_stack;
                old.stack
                    .retain(|offset, value| state.stack.get(offset) == Some(value));
                if old.escaped_stack {
                    old.stack.clear();
                }
                before != *old
            } else {
                incoming[successor] = Some(state.clone());
                true
            };
            if changed {
                pending.push_back(successor);
            }
        }
    }
    // An unproved BR can be a computed jump into any block in this function.
    // Its missing CFG successors must not leave another site's provenance proved.
    // A proved trace callback tail call is a call to the external probe function.
    if instructions.iter().enumerate().any(|(index, word)| {
        matches!(indirect_branch(*word), Some((target, false))
            if incoming[index].as_ref().is_some_and(|state|
                !matches!(state.regs[target as usize], Callback(_))))
    }) {
        return BTreeMap::new();
    }
    instructions
        .iter()
        .enumerate()
        .filter_map(|(index, word)| {
            let (target, _) = indirect_branch(*word)?;
            match incoming[index].as_ref()?.regs[target as usize] {
                Callback(event) => Some((index as u64 * 4, events[event].to_string())),
                _ => None,
            }
        })
        .collect()
}

fn without_trace_calls(function: &Function, object: &ObjectInfo) -> Function {
    let mut result = function.clone();
    result.calls.retain(|call| {
        let Some(event) = function.trace_calls.get(&call.offset) else {
            return true;
        };
        !object.functions.iter().any(|iterator| {
            iterator.reference.name.strip_prefix("__traceiter_") == Some(event.as_str())
                && iterator.calls.iter().any(|site| site.hash == call.hash)
        })
    });
    result
}

fn compare_kcfi(
    ours: &[&ObjectInfo],
    replaced: &[&ObjectInfo],
    consumers: &[&ObjectInfo],
) -> KcfiReport {
    let names = function_names(ours.iter().flat_map(|o| &o.functions));
    let mut report = KcfiReport::default();
    let mut callers: BTreeMap<u32, Vec<FunctionRef>> = BTreeMap::new();
    for stock in replaced {
        for function in &stock.functions {
            let name = &function.reference.name;
            let matches = names.get(name.as_str()).cloned().unwrap_or_default();
            let exported = stock.info.exported.contains_key(name);
            let mut issues = Vec::new();
            if exported && matches.is_empty() {
                issues.push("missing_in_ours".into());
            }
            if let Some(hash) = function.reference.prefix_hash
                && matches
                    .iter()
                    .any(|f| f.reference.prefix_hash != Some(hash))
            {
                issues.push("prefix_hash_differs".into());
            }
            report.prefixes.push(PrefixCheck {
                stock: function.reference.clone(),
                exported,
                ours: matches.iter().map(|f| f.reference.clone()).collect(),
                issues,
            });
            if !function.calls.is_empty() {
                report.stock_calls.push(FunctionCalls {
                    function: function.reference.clone(),
                    sites: function.calls.clone(),
                });
            }
            for hash in function
                .calls
                .iter()
                .map(|c| c.hash)
                .collect::<BTreeSet<_>>()
            {
                callers
                    .entry(hash)
                    .or_default()
                    .push(function.reference.clone());
            }
        }
        for iterator in stock
            .functions
            .iter()
            .filter(|f| f.reference.name.starts_with("__traceiter_"))
        {
            let matches: Vec<_> = ours
                .iter()
                .flat_map(|o| &o.functions)
                .filter(|f| f.reference.name == iterator.reference.name)
                .collect();
            let our_hashes: Vec<_> = matches.iter().map(|f| f.reference.prefix_hash).collect();
            let stock_callback_hashes = hash_counts(&[iterator], false);
            let our_callback_hashes: Vec<_> =
                matches.iter().map(|f| hash_counts(&[*f], false)).collect();
            let mut issues = Vec::new();
            if our_callback_hashes
                .iter()
                .any(|h| *h != stock_callback_hashes)
            {
                issues.push("trace_iterator_callback_hash_differs".into());
            }
            if our_hashes.is_empty() {
                issues.push("missing_trace_iterator".into());
            }
            if iterator.reference.prefix_hash.is_none()
                || our_hashes
                    .iter()
                    .any(|h| *h != iterator.reference.prefix_hash)
            {
                issues.push("trace_callback_type_differs".into());
            }
            report.trace_types.push(TraceTypeCheck {
                stock: stock.label.clone(),
                event: iterator
                    .reference
                    .name
                    .trim_start_matches("__traceiter_")
                    .into(),
                stock_hash: iterator.reference.prefix_hash,
                our_hashes,
                stock_callback_hashes,
                our_callback_hashes,
                issues,
            });
        }
        let (logical_functions, logical) = logical_functions(stock, ours);
        let normalized: Vec<_> = logical_functions
            .iter()
            .map(|f| {
                ours.iter()
                    .find(|o| o.label == f.reference.object)
                    .map_or_else(|| f.clone(), |o| without_trace_calls(f, o))
            })
            .collect();
        let stock_functions: Vec<_> = stock
            .functions
            .iter()
            .map(|f| without_trace_calls(f, stock))
            .collect();
        let matching: Vec<_> = normalized.iter().collect();
        let stock_names = function_names(&stock_functions);
        let our_names = function_names(matching.iter().copied());
        let all_names: BTreeSet<_> = stock_names
            .keys()
            .chain(our_names.keys())
            .copied()
            .collect();
        for name in all_names {
            let stock_functions = stock_names.get(name).map_or(&[][..], Vec::as_slice);
            let our_functions = our_names.get(name).map_or(&[][..], Vec::as_slice);
            let diff = call_diff(&stock.label, Some(name), stock_functions, our_functions);
            if !diff.stock_hashes.is_empty() || !diff.our_hashes.is_empty() {
                report.function_diffs.push(diff);
            }
        }
        let mut module = call_diff(
            &stock.label,
            None,
            &stock_functions.iter().collect::<Vec<_>>(),
            &matching,
        );
        if !logical.is_empty() {
            module.stock_hashes =
                logical_hash_counts(&stock_functions.iter().collect::<Vec<_>>(), &logical);
            module.our_hashes = logical_hash_counts(&matching, &logical);
            module.only_stock = multiset_difference(&module.stock_hashes, &module.our_hashes);
            module.only_ours = multiset_difference(&module.our_hashes, &module.stock_hashes);
        }
        report.module_multisets.push(module);
    }
    let our_hashes: BTreeSet<_> = ours
        .iter()
        .flat_map(|o| &o.functions)
        .flat_map(|f| &f.calls)
        .map(|c| c.hash)
        .collect();
    for object in ours {
        for function in &object.functions {
            if !function.calls.is_empty() {
                report.our_calls.push(FunctionCalls {
                    function: function.reference.clone(),
                    sites: function.calls.clone(),
                });
            }
        }
    }
    let mut targets: BTreeMap<u32, Vec<FunctionRef>> = BTreeMap::new();
    for function in consumers.iter().flat_map(|o| &o.functions) {
        if let Some(hash) = function.reference.prefix_hash
            && callers.contains_key(&hash)
        {
            targets
                .entry(hash)
                .or_default()
                .push(function.reference.clone());
        }
    }
    for (hash, stock_callers) in callers {
        report.cross_module_targets.push(CrossTarget {
            hash,
            stock_callers,
            consumer_targets: targets.remove(&hash).unwrap_or_default(),
            checked_by_ours: our_hashes.contains(&hash),
        });
    }
    report
}

fn access_set(functions: &[&Function]) -> BTreeSet<Access> {
    functions
        .iter()
        .flat_map(|f| f.accesses.iter().copied())
        .collect()
}

fn access_diff(
    stock: &str,
    name: Option<&str>,
    stock_functions: &[&Function],
    ours: &[&Function],
) -> AccessDiff {
    let stock_accesses = access_set(stock_functions);
    let our_accesses = access_set(ours);
    AccessDiff {
        stock: stock.into(),
        function: name.map(str::to_string),
        our_objects: function_objects(ours),
        only_stock: stock_accesses.difference(&our_accesses).copied().collect(),
        only_ours: our_accesses.difference(&stock_accesses).copied().collect(),
    }
}

fn compare_layout(
    ours: &[&ObjectInfo],
    replaced: &[&ObjectInfo],
    consumers: &[&ObjectInfo],
    vendor_base: u64,
) -> LayoutReport {
    let mut report = LayoutReport {
        heuristic: true,
        vendor_base,
        data_objects: Vec::new(),
        vendor_accesses: Vec::new(),
        vendor_diffs: Vec::new(),
    };
    for stock in replaced {
        for (symbol, stock_size) in &stock.objects {
            if !stock.info.exported.contains_key(symbol) {
                continue;
            }
            let sizes: Vec<_> = ours
                .iter()
                .filter_map(|o| {
                    o.objects.get(symbol).map(|size| ObjectSize {
                        object: o.label.clone(),
                        size: *size,
                    })
                })
                .collect();
            let relocations: Vec<_> = consumers
                .iter()
                .filter_map(|c| {
                    c.addends.get(symbol).map(|addends| RelocationAddends {
                        consumer: c.label.clone(),
                        addends: addends.clone(),
                        outside_ours: addends
                            .iter()
                            .copied()
                            .filter(|addend| {
                                *addend >= 0 && sizes.iter().any(|o| *addend as u64 >= o.size)
                            })
                            .collect(),
                    })
                })
                .collect();
            let differs = sizes.is_empty()
                || sizes.iter().any(|o| o.size != *stock_size)
                || relocations.iter().any(|r| !r.outside_ours.is_empty());
            report.data_objects.push(DataCheck {
                stock: stock.label.clone(),
                symbol: symbol.clone(),
                stock_size: *stock_size,
                ours: sizes,
                consumers: relocations,
                differs,
            });
        }
        let matching = matching_functions(stock, ours);
        let stock_names = function_names(&stock.functions);
        let our_names = function_names(matching.iter().copied());
        for name in stock_names
            .keys()
            .chain(our_names.keys())
            .copied()
            .collect::<BTreeSet<_>>()
        {
            let diff = access_diff(
                &stock.label,
                Some(name),
                stock_names.get(name).map_or(&[], Vec::as_slice),
                our_names.get(name).map_or(&[], Vec::as_slice),
            );
            if !diff.only_stock.is_empty() || !diff.only_ours.is_empty() {
                report.vendor_diffs.push(diff);
            }
        }
        let diff = access_diff(
            &stock.label,
            None,
            &stock.functions.iter().collect::<Vec<_>>(),
            &matching,
        );
        if !diff.only_stock.is_empty() || !diff.only_ours.is_empty() {
            report.vendor_diffs.push(diff);
        }
    }
    for (role, objects) in [
        ("replaced", replaced),
        ("ours", ours),
        ("consumer", consumers),
    ] {
        for object in objects {
            let functions: Vec<_> = object
                .functions
                .iter()
                .filter(|f| !f.accesses.is_empty())
                .map(|f| FunctionAccesses {
                    function: f.reference.clone(),
                    accesses: f.accesses.clone(),
                })
                .collect();
            if role != "consumer" || !functions.is_empty() {
                report.vendor_accesses.push(ModuleAccesses {
                    object: object.label.clone(),
                    role: role.into(),
                    accesses: access_set(&object.functions.iter().collect::<Vec<_>>()),
                    functions,
                });
            }
        }
    }
    report
}

// The kCFI records of lunar's Rust objects that the module comparison
// reads directly: the audited indirect
// routes (`.rodata..lunar_indirect`) and the declared shared call routes
// (`.rodata..lunar_call_routes`) of a replacement module, and the check of
// an indirect caller against its emitted callee. The build's own object
// gates read them in the runtime provider's plugin.

const RECORD_SIZE: usize = 16;
const NAMED_RECORD_SIZE: usize = 24;
const INDIRECT_SECTION: &str = ".rodata..lunar_indirect";
const CALL_ROUTES_SECTION: &str = ".rodata..lunar_call_routes";
const CALL_ROUTE_PREFIX: &str = "lunar_call_route.";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CallRoute {
    pub caller: String,
    pub reference: String,
    pub logical: String,
}

/// Read declarations from the artifact, including after the kernel merges rodata sections.
pub(crate) fn call_routes(path: &Path) -> Result<Vec<CallRoute>> {
    let data = fs::read(path)?;
    let file = object::File::parse(data.as_slice())?;
    if file.architecture() != object::Architecture::Aarch64 || !file.is_little_endian() {
        bail!("indirect-call routes require little-endian arm64");
    }
    let mut ranges = Vec::new();
    for section in file
        .sections()
        .filter(|s| s.name() == Ok(CALL_ROUTES_SECTION))
    {
        ranges.push((section.index(), 0, section.size()));
    }
    if ranges.is_empty() && file.kind() != object::ObjectKind::Relocatable {
        for symbol in file.symbols() {
            if !symbol.name()?.starts_with(CALL_ROUTE_PREFIX) {
                continue;
            }
            let index = symbol
                .section_index()
                .context("call route has no section")?;
            let offset = symbol
                .address()
                .checked_sub(file.section_by_index(index)?.address())
                .context("invalid call route address")?;
            if symbol.size() != NAMED_RECORD_SIZE as u64 {
                bail!("invalid named call route size");
            }
            ranges.push((index, offset, symbol.size()));
        }
    }
    let mut routes = BTreeSet::new();
    for (index, start, size) in ranges {
        let section = file.section_by_index(index)?;
        let end = start.checked_add(size).context("call route overflow")?;
        if size % NAMED_RECORD_SIZE as u64 != 0 || end > section.size() {
            bail!("truncated indirect-call routes");
        }
        for at in (start..end).step_by(NAMED_RECORD_SIZE) {
            let route = CallRoute {
                caller: record_string(&file, &section, at)?,
                reference: record_string(&file, &section, at + 8)?,
                logical: record_string(&file, &section, at + 16)?,
            };
            if [&route.caller, &route.reference, &route.logical]
                .iter()
                .any(|s| {
                    s.is_empty()
                        || s.bytes()
                            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
                })
            {
                bail!("invalid indirect-call route identity");
            }
            if !routes.insert(route) {
                bail!("duplicate indirect-call route");
            }
        }
    }
    Ok(routes.into_iter().collect())
}

/// Resolve a native pointer through ELF relocations, including section-symbol addends.
/// Linked images instead contain absolute addresses. Never interpret an unresolved zero
/// in an ET_REL object as an address: that would turn missing relocations into coverage.
fn pointer(
    file: &object::File<'_>,
    section: &object::Section<'_, '_>,
    offset: u64,
) -> Result<(SectionIndex, u64)> {
    let mut relocations = section.relocations().filter(|(at, _)| *at == offset);
    if let Some((_, relocation)) = relocations.next() {
        if relocations.next().is_some()
            || relocation.kind() != RelocationKind::Absolute
            || relocation.size() != 64
            || relocation.has_implicit_addend()
        {
            bail!("unsupported .rodata..lunar_kcfi pointer relocation at {offset}");
        }
        let (index, base) = match relocation.target() {
            RelocationTarget::Symbol(index) => {
                let symbol = file.symbol_by_index(index)?;
                (
                    symbol
                        .section_index()
                        .context("undefined .rodata..lunar_kcfi target")?,
                    symbol.address(),
                )
            }
            RelocationTarget::Section(index) => (index, file.section_by_index(index)?.address()),
            _ => bail!("unsupported .rodata..lunar_kcfi pointer target"),
        };
        let address = base
            .checked_add_signed(relocation.addend())
            .context(".rodata..lunar_kcfi pointer overflow")?;
        let relative = address
            .checked_sub(file.section_by_index(index)?.address())
            .context(".rodata..lunar_kcfi pointer precedes target section")?;
        return Ok((index, relative));
    }
    if file.kind() == object::ObjectKind::Relocatable {
        bail!("missing .rodata..lunar_kcfi pointer relocation at {offset}");
    }
    let start = usize::try_from(offset)?;
    let bytes = section
        .data()?
        .get(start..start + 8)
        .context("truncated .rodata..lunar_kcfi pointer")?;
    let address = u64::from_le_bytes(bytes.try_into()?);
    for target in file.sections() {
        if let Some(relative) = address.checked_sub(target.address())
            && relative < target.size()
        {
            return Ok((target.index(), relative));
        }
    }
    bail!(".rodata..lunar_kcfi pointer 0x{address:x} is outside the object")
}

fn record_string(
    file: &object::File<'_>,
    section: &object::Section<'_, '_>,
    at: u64,
) -> Result<String> {
    let (index, offset) = pointer(file, section, at)?;
    let target = file.section_by_index(index)?;
    let tail = target
        .data()?
        .get(usize::try_from(offset)?..)
        .context("kCFI record string exceeds its section")?;
    let end = tail
        .iter()
        .position(|b| *b == 0)
        .context("unterminated kCFI record string")?;
    Ok(std::str::from_utf8(&tail[..end])?.to_owned())
}

/// One outgoing indirect record: the function it names, where it is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    name: String,
    section: usize,
    address: u64,
}

/// Audited logical export identities, including distinct aliases folded to one address:
/// each `lunar_indirect.<target>` function of the object at `path` with its target.
pub(crate) fn indirect_routes(path: &Path) -> Result<BTreeMap<String, String>> {
    let data = fs::read(path)?;
    let file =
        object::File::parse(data.as_slice()).context("kCFI inventory requires native ELF")?;
    if file.architecture() != object::Architecture::Aarch64 || !file.is_little_endian() {
        bail!("kCFI inventory requires little-endian arm64");
    }
    let mut ranges = Vec::new();
    for section in file.sections().filter(|s| s.name() == Ok(INDIRECT_SECTION)) {
        ranges.push((section.index(), 0, section.size(), None));
    }
    // The kernel linker merges .rodata.*. Named record symbols retain exact boundaries
    // in vmlinux without changing linker scripts, kernel crates or compile flags.
    if ranges.is_empty() && file.kind() != object::ObjectKind::Relocatable {
        for symbol in file.symbols() {
            let Some(target) = symbol.name()?.strip_prefix("lunar_indirect_record.") else {
                continue;
            };
            let index = symbol
                .section_index()
                .context("indirect record has no section")?;
            let offset = symbol
                .address()
                .checked_sub(file.section_by_index(index)?.address())
                .context("invalid indirect record address")?;
            if symbol.size() != RECORD_SIZE as u64 {
                bail!("invalid named indirect record size");
            }
            ranges.push((index, offset, symbol.size(), Some(target.to_string())));
        }
    }
    let mut records: BTreeMap<Identity, String> = BTreeMap::new();
    for (index, start, size, named_target) in ranges {
        let section = file.section_by_index(index)?;
        if size % RECORD_SIZE as u64 != 0 {
            bail!("truncated .rodata..lunar_kcfi records");
        }
        let end = start
            .checked_add(size)
            .context("indirect record range overflow")?;
        if end > section.size() {
            bail!("indirect record exceeds its section");
        }
        for at in (start..end).step_by(RECORD_SIZE) {
            let caller = record_string(&file, &section, at + 8)?;
            if named_target
                .as_deref()
                .is_some_and(|target| target != caller)
            {
                bail!("named indirect record target differs from its payload");
            }
            let expected_name = format!("lunar_indirect.{caller}");
            let (index, offset) = pointer(&file, &section, at)?;
            let address = file.section_by_index(index)?.address() + offset;
            // A record names its own alias. LLVM may merge any number of handlers at one
            // address; each named alias must still have that address and be checked separately.
            let mut symbols = file.symbols().filter(|s| {
                s.section_index() == Some(index)
                    && s.address() == address
                    && matches!(
                        s.kind(),
                        SymbolKind::Text | SymbolKind::Data | SymbolKind::Unknown
                    )
                    && s.name() == Ok(expected_name.as_str())
            });
            let symbol = symbols
                .next()
                .context(".rodata..lunar_kcfi named target has no matching function symbol")?;
            if symbols.next().is_some() {
                bail!("ambiguous .rodata..lunar_kcfi named function target");
            }
            let identity = Identity {
                name: symbol.name()?.to_string(),
                section: index.0,
                address,
            };
            if records.insert(identity, caller).is_some() {
                bail!("duplicate .rodata..lunar_kcfi function record");
            }
        }
    }
    // The symbol prefix is an additional invariant, never the inventory's source.
    for symbol in file.symbols().filter(|s| !s.is_undefined()) {
        let name = symbol.name()?;
        if name.starts_with("lunar_indirect.") {
            let identity = Identity {
                name: name.to_string(),
                section: symbol.section_index().context("probe has no section")?.0,
                address: symbol.address(),
            };
            if !records.contains_key(&identity) {
                bail!("{name}: missing .rodata..lunar_kcfi inventory record");
            }
        }
    }
    Ok(records
        .into_iter()
        .map(|(identity, target)| (identity.name, target))
        .collect())
}

/// Checks a Rust indirect caller `name` of a replacement module against
/// a concrete emitted callee identity.
pub(crate) fn ensure_indirect(
    name: &str,
    callers: &[KcfiFunction],
    references: &[KcfiFunction],
) -> Result<()> {
    if callers.len() != 1 || callers[0].calls.len() != 1 || references.len() != 1 {
        bail!("{name}: missing or ambiguous indirect-call coverage");
    }
    let expected = references[0]
        .reference
        .prefix_hash
        .context("missing reference kCFI hash")?;
    let actual = callers[0].calls[0].hash;
    if actual != expected {
        return Err(anyhow!(
            "{name}: indirect kCFI mismatch: Rust 0x{actual:08x}, reference 0x{expected:08x}"
        )
        .coded(
            ErrorDetails::new("kmi.kcfi_mismatch")
                .hint("match the Rust function's type to the C function pointer type used to store or call it")
                .at(callers[0].reference.object.clone())
                .next("lunar explain --help"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::modcheck::synth::{self, Synthetic};
    use super::*;
    use object::write::{Object as WriteObject, Symbol, SymbolSection};
    use object::{BinaryFormat, SectionKind, SymbolFlags, SymbolScope};

    fn bytes(instructions: &[u32]) -> Vec<u8> {
        instructions.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn check_sequence() -> Vec<u32> {
        vec![
            0xb85f_c110,
            0xd503_201f,
            0x5282_4691,
            0x72b5_79b1,
            0x6b11_021f,
            0x5400_0040,
            0xd430_4400,
            0xd63f_0100,
        ]
    }

    #[test]
    fn known_kcfi_and_arithmetic_encodings() {
        assert_eq!(kcfi_load(0xb85f_c110), Some((8, 16))); // LDUR W16, [X8, #-4]
        assert_eq!(kcfi_load(0xb85f_c209), Some((16, 9))); // LDUR W9, [X16, #-4]
        assert_eq!(kcfi_movz(0x5282_4691), Some(0x1234));
        assert_eq!(kcfi_movk(0x72b5_79b1), Some(0xabcd));
        assert_eq!(kcfi_movk_low(0x7296_86d1), Some(0xb436));
        assert_eq!(kcfi_movz(0x5282_4690), None); // wrong destination
        assert_eq!(kcfi_movk(0x7295_79b1), None); // wrong halfword
        assert_eq!(
            add_immediate(0x9140_0409),
            Some(AddImmediate {
                dest: 9,
                base: 0,
                immediate: 0x1000
            })
        );
        assert_eq!(
            add_immediate(0x9111_0129),
            Some(AddImmediate {
                dest: 9,
                base: 9,
                immediate: 0x440
            })
        );
        assert_eq!(add_immediate(0xd111_0129), None); // SUB
        assert_eq!(add_register(0x8b0a_0009), Some((9, 0, 10)));
        assert_eq!(add_register(0x8b0a_0409), None); // shifted register
        assert_eq!(csel(0x9a8a_012b), Some((11, 9, 10)));
        assert_eq!(csel(0x9a8a_052b), None); // CSINC
    }

    #[test]
    fn known_scalar_and_pair_memory_encodings() {
        for (word, offset, width, kind, second) in [
            (0xf940_0d21, 24, 8, AccessKind::Load, None), // LDR X1, [X9, #24]
            (0xb900_0922, 8, 4, AccessKind::Store, None), // STR W2, [X9, #8]
            (0x385f_f123, -1, 1, AccessKind::Load, None), // LDURB W3, [X9, #-1]
            (0x789f_e124, -2, 2, AccessKind::Load, None), // LDURSH X4, [X9, #-2]
            (0xb980_0525, 4, 4, AccessKind::Load, None),  // LDRSW X5, [X9, #4]
            (0x3940_0d21, 3, 1, AccessKind::Load, None),  // LDRB W1, [X9, #3]
            (0x3900_0d21, 3, 1, AccessKind::Store, None), // STRB W1, [X9, #3]
            (0x7940_0d21, 6, 2, AccessKind::Load, None),  // LDRH W1, [X9, #6]
            (0x7900_0d21, 6, 2, AccessKind::Store, None), // STRH W1, [X9, #6]
            (0x3980_0d21, 3, 1, AccessKind::Load, None),  // LDRSB X1, [X9, #3]
            (0x79c0_0d21, 6, 2, AccessKind::Load, None),  // LDRSH W1, [X9, #6]
            (0xf81f_f121, -1, 8, AccessKind::Store, None), // STUR X1, [X9, #-1]
            (0xa97f_0921, -16, 8, AccessKind::Load, Some(2)), // LDP X1, X2, [X9, #-16]
            (0x2901_0921, 8, 4, AccessKind::Store, Some(2)), // STP W1, W2, [X9, #8]
        ] {
            let memory = memory(word).unwrap();
            assert_eq!(
                (
                    memory.base,
                    memory.offset,
                    memory.width,
                    memory.kind,
                    memory.second
                ),
                (9, offset, width, kind, second),
                "{word:08x}"
            );
            assert_eq!(memory.writeback, None);
        }
        assert!(memory(0xf980_0120).is_none()); // PRFM
        assert!(memory(0x3dc0_0120).is_none()); // vector LDR Q
        assert_eq!(memory(0xa8c1_0921).unwrap().writeback, Some(16)); // LDP post-index
    }

    #[test]
    fn extracts_checked_calls_with_nonadjacent_moves_and_tail_calls() {
        let mut sequence = check_sequence();
        assert_eq!(
            call_sites(&bytes(&sequence)),
            vec![CallSite {
                hash: 0xabcd_1234,
                offset: 28,
                check_offset: 0
            }]
        );
        sequence[7] = 0xd61f_0100; // BR X8
        assert_eq!(call_sites(&bytes(&sequence))[0].hash, 0xabcd_1234);
        sequence[2] = 0x7282_4691; // MOVK W17, #0x1234 (vendor clang)
        assert_eq!(call_sites(&bytes(&sequence))[0].hash, 0xabcd_1234);
        sequence[7] = 0xd63f_0120; // BLR X9
        assert!(call_sites(&bytes(&sequence)).is_empty());
        sequence[7] = 0xd63f_0100;
        sequence[6] = 0xd420_0000; // unrelated BRK
        assert!(call_sites(&bytes(&sequence)).is_empty());
        assert!(call_sites(&bytes(&sequence[..4])).is_empty());
    }

    #[test]
    fn llvm22_tail_call_tracks_the_loaded_hash_register() {
        let mut sequence = vec![
            0xb85f_c209, // LDUR W9, [X16, #-4]
            0x729c_8c91, // MOVK W17, #0xe464
            0x72b8_0d31, // MOVK W17, #0xc069, LSL #16
            0x6b11_013f, // CMP W9, W17
            0x5400_0040, // B.EQ past the trap
            0xd430_4600, // BRK #0x8230
            0xd61f_0200, // BR X16
        ];
        assert_eq!(call_sites(&bytes(&sequence))[0].hash, 0xc069_e464);
        sequence[3] = 0x6b11_021f; // Comparing W16 does not check the loaded W9 hash.
        assert!(call_sites(&bytes(&sequence)).is_empty());
        sequence[3] = 0x6b11_013f;
        sequence[6] = 0xd61f_0120; // BR X9 does not call the checked target X16.
        assert!(call_sites(&bytes(&sequence)).is_empty());
        for invalid in [
            0xb85f_c211,
            0xb85f_c210,
            0xb85f_c230,
            0xb85f_c3f0,
            0xb85f_c21f,
        ] {
            assert!(kcfi_load(invalid).is_none());
        }
    }

    fn scan(instructions: &[u32], vendor_base: u64) -> BTreeSet<Access> {
        vendor_accesses(
            &bytes(instructions),
            0,
            0,
            vendor_base,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
        .unwrap()
    }

    #[test]
    fn tracks_vendor_base_offsets_widths_and_clears_writes() {
        let accesses = scan(
            &[
                0x5282_880a, // MOV W10, #0x1440
                0x8b0a_0009, // ADD X9, X0, X10 => B
                0xf940_0d21, // LDR X1, [X9, #24]
                0x9100_2129, // ADD X9, X9, #8 => B+8
                0xb900_0922, // STR W2, [X9, #8]
                0xa97f_0921, // LDP X1, X2, [X9, #-16]
                0xaa1f_03e9, // MOV X9, XZR => unknown
                0xf940_1921, // ignored LDR X1, [X9, #48]
            ],
            DEFAULT_VENDOR_BASE,
        );
        assert_eq!(
            accesses,
            BTreeSet::from([
                Access {
                    offset: 24,
                    width: 8,
                    kind: AccessKind::Load
                },
                Access {
                    offset: 16,
                    width: 4,
                    kind: AccessKind::Store
                },
                Access {
                    offset: -8,
                    width: 8,
                    kind: AccessKind::Load
                },
                Access {
                    offset: 0,
                    width: 8,
                    kind: AccessKind::Load
                },
            ])
        );
        assert_eq!(scan(&[0x9140_0409, 0xf940_0d21], 0x1000).len(), 1);
        // A literal load is outside the memory decoder but still writes X9.
        assert!(scan(&[0x9140_0409, 0x5800_0009, 0xf940_0d21], 0x1000).is_empty());
        assert!(
            scan(
                &[0x5282_880a, 0x5280_000a, 0x8b0a_0009, 0xf940_0d21],
                DEFAULT_VENDOR_BASE
            )
            .is_empty()
        );
    }

    #[test]
    fn resets_at_forward_and_backward_branch_targets() {
        // Forward target at the LDR: no value can be assumed at the join.
        assert!(
            scan(
                &[0x9140_0409, 0x5400_0040, 0xd503_201f, 0xf940_0d21],
                0x1000
            )
            .is_empty()
        );
        // A backward branch also makes the earlier LDR a target.
        assert!(scan(&[0x9140_0409, 0xf940_0d21, 0x54ff_ffe0], 0x1000).is_empty());
        // Calls clobber a volatile B register.
        assert!(scan(&[0x9140_0409, 0x9400_0100, 0xf940_0d21], 0x1000).is_empty());
    }

    #[test]
    fn tracks_pad_relocations_csel_and_executable_addresses() {
        let sequence = bytes(&[
            0x9000_000a, // ADRP X10, vendor_data_pad
            0x9100_014a, // ADD X10, X10, :lo12:vendor_data_pad
            0x5282_880c, // MOV W12, #0x1440
            0x8b0c_0009, // ADD X9, X0, X12
            0x9a8a_012b, // CSEL X11, X9, X10, EQ
            0xf940_0d61, // LDR X1, [X11, #24]
        ]);
        let relocations =
            BTreeMap::from([(0, PadRelocation::Page), (4, PadRelocation::Address(0))]);
        assert_eq!(
            vendor_accesses(
                &sequence,
                0,
                0,
                DEFAULT_VENDOR_BASE,
                &relocations,
                &BTreeSet::new(),
                &BTreeSet::new()
            )
            .unwrap(),
            BTreeSet::from([Access {
                offset: 24,
                width: 8,
                kind: AccessKind::Load
            }])
        );
        let executable = bytes(&[0x9000_000a, 0x9102_014a, 0xf940_0d41]);
        assert_eq!(
            vendor_accesses(
                &executable,
                0,
                0x10_0000,
                DEFAULT_VENDOR_BASE,
                &BTreeMap::new(),
                &BTreeSet::from([0x10_0080]),
                &BTreeSet::new()
            )
            .unwrap()
            .len(),
            1
        );
    }

    fn synthetic(
        label: &str,
        exports: Vec<(&'static str, u64)>,
        imports: Vec<(u64, &'static str)>,
    ) -> ObjectInfo {
        let data = synth::build(&Synthetic {
            exports,
            versions: imports,
            relative_crcs: true,
            ..Synthetic::default()
        });
        let mut object = analyze_object(
            Path::new(label),
            &data,
            DEFAULT_VENDOR_BASE,
            &BTreeMap::new(),
        )
        .unwrap();
        object.name = module_name(Path::new(label).file_stem().unwrap().to_str().unwrap());
        for class in object.classes.values_mut() {
            *class = ExportClass::Normal;
        }
        object
    }

    #[test]
    fn crc_checks_both_directions_and_keeps_duplicate_consumers() {
        let ours = synthetic(
            "ours/replacement.ko",
            vec![("api", 0x11)],
            vec![(0x22, "dependency")],
        );
        let stock = synthetic("boot/replacement.ko", vec![("api", 0x11)], vec![]);
        let stock_copy = synthetic("dlkm/replacement.ko", vec![("api", 0x11)], vec![]);
        let boot_consumer = synthetic(
            "boot/consumer.ko",
            vec![("dependency", 0x22)],
            vec![(0x11, "api")],
        );
        let dlkm_consumer = synthetic("dlkm/consumer.ko", vec![], vec![(0x11, "api")]);
        let report = compare_crcs(
            &[&ours],
            &[&stock, &stock_copy],
            &[&boot_consumer, &dlkm_consumer],
            &BTreeMap::new(),
        );
        assert_eq!(report.mismatches(), 0);
        assert_eq!(report.exports.len(), 2);
        assert_eq!(report.consumers.len(), 2);
        assert_eq!(report.consumer_imports.len(), 2);
        assert_eq!(
            report.our_imports[0].providers[0].object,
            "boot/consumer.ko"
        );
        assert!(report.consumers.iter().all(|c| c.loads_on_ours));
    }

    #[test]
    fn crc_missing_changed_and_export_class_differences_fail() {
        let ours = synthetic(
            "ours/replacement.ko",
            vec![("api", 0x99), ("extra", 0x33)],
            vec![],
        );
        let mut stock = synthetic(
            "boot/replacement.ko",
            vec![("api", 0x11), ("missing", 0x22)],
            vec![],
        );
        stock.classes.insert("api".into(), ExportClass::Gpl);
        let consumer = synthetic(
            "boot/consumer.ko",
            vec![],
            vec![(0x11, "api"), (0x22, "missing")],
        );
        let report = compare_crcs(&[&ours], &[&stock], &[&consumer], &BTreeMap::new());
        assert_eq!(report.mismatches(), 4);
        assert_eq!(
            report.exports[0].issues,
            ["crc_differs", "export_class_differs"]
        );
        assert_eq!(report.exports[1].issues, ["missing_in_ours"]);
        assert!(!report.consumers[0].loads_on_ours);
        assert_eq!(report.extra_exports[0].symbol, "extra");
        let report = compare_crcs(&[&ours], &[], &[], &BTreeMap::new());
        assert_eq!(report.mismatches(), 0); // extra exports alone are informational
    }

    #[test]
    fn crc_provider_precedence_and_unresolved_imports() {
        let ours = synthetic(
            "ours/replacement.ko",
            vec![("our_api", 2), ("stock_api", 9)],
            vec![
                (1, "stock_api"),
                (2, "our_api"),
                (3, "kernel_api"),
                (4, "unresolved"),
            ],
        );
        let consumer = synthetic("boot/consumer.ko", vec![("stock_api", 1)], vec![]);
        let symvers = parse_symvers(
            "0x9\tstock_api\tvmlinux\tEXPORT_SYMBOL\n0x9\tour_api\tvmlinux\tEXPORT_SYMBOL\n0x3\tkernel_api\tvmlinux\tEXPORT_SYMBOL\n",
        );
        let report = compare_crcs(&[&ours], &[], &[&consumer], &symvers);
        assert_eq!(report.mismatches(), 0);
        assert_eq!(report.our_imports.len(), 3);
        assert_eq!(
            report.our_imports[0].providers[0].object,
            "boot/consumer.ko"
        );
        assert_eq!(
            report.our_imports[1].providers[0].object,
            "ours/replacement.ko"
        );
        assert_eq!(report.unresolved_imports[0].symbol, "unresolved");
    }

    #[test]
    fn comparisons_use_extended_versions_in_preference_to_basic_versions() {
        let data = synth::build_extended(
            &Synthetic {
                versions: vec![(0x99, "api")],
                ..Synthetic::default()
            },
            &[(0x11, "api")],
        );
        let consumer = analyze_object(
            Path::new("stock/consumer.ko"),
            &data,
            DEFAULT_VENDOR_BASE,
            &BTreeMap::new(),
        )
        .unwrap();
        let stock = synthetic("stock/replaced.ko", vec![("api", 0x11)], vec![]);
        let ours = synthetic("ours/replaced.ko", vec![("api", 0x11)], vec![]);
        let report = compare_crcs(&[&ours], &[&stock], &[&consumer], &BTreeMap::new());
        assert_eq!(report.mismatches(), 0);
        assert_eq!(report.consumer_imports[0].recorded, "0x00000011");
    }

    #[test]
    fn directory_inputs_are_nonrecursive_and_vmlinux_requires_explicit_replacements() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!("kocompare-inputs-{}", std::process::id()));
        let our_dir = root.join("ours");
        let boot_dir = root.join("boot");
        let dlkm_dir = root.join("dlkm");
        for dir in [&our_dir, &boot_dir, &dlkm_dir] {
            fs::create_dir_all(dir.join("nested")).unwrap();
        }
        let mut data = synth::build(&Synthetic {
            exports: vec![("api", 0x11)],
            modinfo: vec!["name=demo_module"],
            relative_crcs: true,
            ..Synthetic::default()
        });
        for dir in [&our_dir, &boot_dir, &dlkm_dir] {
            fs::write(dir.join("different-file-name.ko"), &data).unwrap();
            fs::write(dir.join("nested/ignored.ko"), b"not an ELF").unwrap();
        }
        let ours = [our_dir];
        let stock = [boot_dir, dlkm_dir];
        let replace = ["demo-module".into()];
        let report = compare(&CompareOptions {
            ours: &ours,
            stock: &stock,
            replace: &replace,
            symvers: None,
            vendor_base: DEFAULT_VENDOR_BASE,
        })
        .unwrap();
        assert!(report.passed());
        assert_eq!(report.crc.exports.len(), 2);
        assert_eq!(report.replace, ["demo_module"]);
        let executable = root.join("vmlinux");
        for elf_type in [object::elf::ET_EXEC, object::elf::ET_DYN] {
            data[16..18].copy_from_slice(&elf_type.to_le_bytes());
            fs::write(&executable, &data).unwrap();
            let error = compare(&CompareOptions {
                ours: std::slice::from_ref(&executable),
                stock: &stock,
                replace: &[],
                symvers: None,
                vendor_base: DEFAULT_VENDOR_BASE,
            })
            .unwrap_err();
            assert!(error.to_string().contains("--replace is required"));
            let report = compare(&CompareOptions {
                ours: std::slice::from_ref(&executable),
                stock: &stock,
                replace: &replace,
                symvers: None,
                vendor_base: DEFAULT_VENDOR_BASE,
            })
            .unwrap();
            assert!(report.passed());
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn function(object: &str, name: &str, prefix: u32, hashes: &[u32]) -> Function {
        Function {
            reference: FunctionRef {
                object: object.into(),
                name: name.into(),
                section: ".text".into(),
                offset: 4,
                address: 4,
                size: 64,
                prefix_hash: Some(prefix),
            },
            calls: hashes
                .iter()
                .enumerate()
                .map(|(i, hash)| CallSite {
                    hash: *hash,
                    offset: i as u64 * 4,
                    check_offset: i as u64 * 4,
                })
                .collect(),
            accesses: BTreeSet::new(),
            trace_calls: BTreeMap::new(),
        }
    }

    #[test]
    fn trace_inlining_retains_event_types_and_rejects_wrong_callback_hashes() {
        let mut stock = synthetic("stock/demo.ko", vec![], vec![]);
        stock.functions = vec![
            function(&stock.label, "__traceiter_demo", 0x222, &[0x111]),
            function(&stock.label, "stock_logic", 0x333, &[0x111]),
        ];
        stock.functions[1].trace_calls.insert(0, "demo".into());
        let mut ours = synthetic("ours/demo.ko", vec![], vec![]);
        ours.functions = vec![
            function(&ours.label, "__traceiter_demo", 0x222, &[0x111]),
            function(&ours.label, "trace_wrapper", 0x444, &[0x111]),
            function(&ours.label, "other_inlined_trace", 0x555, &[0x111]),
        ];
        ours.functions[1].trace_calls.insert(0, "demo".into());
        ours.functions[2].trace_calls.insert(0, "demo".into());
        assert_eq!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches(), 0);
        // A matching hash without a tracepoint reference is not exempted.
        ours.functions[2].trace_calls.clear();
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
        ours.functions[2].trace_calls.insert(0, "demo".into());
        ours.functions[1].calls[0].hash = 0x999;
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
        ours.functions[1].calls[0].hash = 0x111;
        ours.functions[0].calls[0].hash = 0x999;
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
        ours.functions.remove(0);
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
    }

    #[test]
    fn trace_provenance_tracks_only_probe_targets_and_intersects_cfg_paths() {
        // ADRP x8; LDR x19,[x8] (__tracepoint_demo.funcs);
        // LDR x8,[x19]; BLR x8; BLR x20 (ordinary, same type).
        let mut code = vec![0x90000008, 0xf9400113, 0xf9400268, 0xd63f0100, 0xd63f0280];
        let relocations = BTreeMap::from([
            (
                0,
                TraceRelocation {
                    event: "demo".into(),
                    kind: object::elf::R_AARCH64_ADR_PREL_PG_HI21,
                    addend: 0x48,
                },
            ),
            (
                4,
                TraceRelocation {
                    event: "demo".into(),
                    kind: object::elf::R_AARCH64_LDST64_ABS_LO12_NC,
                    addend: 0x48,
                },
            ),
        ]);
        let scan = |code: &[u32]| {
            trace_call_sites(
                &code
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect::<Vec<_>>(),
                0,
                &relocations,
                &BTreeSet::new(),
                &BTreeMap::new(),
                None,
                &["demo"],
            )
        };
        assert_eq!(scan(&code), BTreeMap::from([(12, "demo".into())]));
        let tail = [code[0], code[1], code[2], 0xd61f0100]; // BR x8, proved probe.
        assert_eq!(scan(&tail), BTreeMap::from([(12, "demo".into())]));
        let computed = [
            code[0], code[1], code[2], 0xb5000040, 0xd61f0280, 0xd63f0100,
        ];
        assert!(scan(&computed).is_empty()); // CBNZ / unproved BR x20 -> unknown CFG.
        code[2] = 0xaa1403e8; // MOV x8,x20 overwrites provenance.
        assert!(scan(&code).is_empty());
        code[2] = 0xf9400268;
        code.insert(0, 0xb5000060); // CBNZ x0,+12 bypasses the tracepoint load.
        let relocated = BTreeMap::from([
            (
                4,
                TraceRelocation {
                    event: "demo".into(),
                    kind: object::elf::R_AARCH64_ADR_PREL_PG_HI21,
                    addend: 0x48,
                },
            ),
            (
                8,
                TraceRelocation {
                    event: "demo".into(),
                    kind: object::elf::R_AARCH64_LDST64_ABS_LO12_NC,
                    addend: 0x48,
                },
            ),
        ]);
        assert!(
            trace_call_sites(
                &code
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect::<Vec<_>>(),
                0,
                &relocated,
                &BTreeSet::new(),
                &BTreeMap::new(),
                None,
                &["demo"],
            )
            .is_empty()
        );
    }

    #[test]
    fn trace_static_keys_and_private_stack_spills_preserve_only_proven_targets() {
        // NOP (static key), RET, frame = SP+32, tracepoint/probe loads;
        // spill/reload the probe array across the callback and loop.
        let mut code: Vec<u32> = vec![
            0xd503201f, 0xd65f03c0, 0x910083fd, 0x90000008, 0xf9400109, 0xf81f83a9, 0xf9400128,
            0xd63f0100, 0xf85f83a9, 0xf8418d28, 0xb5ffff68,
        ];
        let relocations = BTreeMap::from([
            (
                12,
                TraceRelocation {
                    event: "demo".into(),
                    kind: object::elf::R_AARCH64_ADR_PREL_PG_HI21,
                    addend: 0x48,
                },
            ),
            (
                16,
                TraceRelocation {
                    event: "demo".into(),
                    kind: object::elf::R_AARCH64_LDST64_ABS_LO12_NC,
                    addend: 0x48,
                },
            ),
        ]);
        let scan = |code: &[u32], edges: &BTreeMap<u64, u64>| {
            trace_call_sites(
                &code
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect::<Vec<_>>(),
                0,
                &relocations,
                &BTreeSet::new(),
                edges,
                None,
                &["demo"],
            )
        };
        assert!(scan(&code, &BTreeMap::new()).is_empty());
        assert_eq!(
            scan(&code, &BTreeMap::from([(0, 8)])),
            BTreeMap::from([(28, "demo".into())])
        );
        let mut zero_store = code.clone();
        zero_store.insert(5, 0xf900029f); // STR XZR,[x20], not a store of SP.
        assert_eq!(
            scan(&zero_store, &BTreeMap::from([(0, 8)])),
            BTreeMap::from([(32, "demo".into())])
        );
        let mut escaped = zero_store.clone();
        escaped[5] = 0xf900029d; // STR x29,[x20] escapes the private frame.
        assert!(scan(&escaped, &BTreeMap::from([(0, 8)])).is_empty());
        // Replace the saved probe pointer with an ordinary pointer on every pass.
        code[5] = 0xf81f83b4; // STUR x20,[x29,-8]
        code[6] = 0xf85f83a9; // LDUR x9,[x29,-8]
        assert!(scan(&code, &BTreeMap::from([(0, 8)])).is_empty());
    }

    #[test]
    fn trace_iterator_name_does_not_hide_an_ordinary_callback() {
        let mut object = synthetic("stock/demo.ko", vec![], vec![]);
        let mut iterator = function(&object.label, "__traceiter_demo", 0x222, &[0x111, 0x111]);
        iterator.trace_calls.insert(0, "demo".into());
        object.functions.push(iterator.clone());
        let remaining = without_trace_calls(&iterator, &object);
        assert_eq!(remaining.calls.len(), 1);
        assert_eq!(remaining.calls[0].offset, 4);
    }

    #[test]
    fn linked_trace_addresses_require_exact_unambiguous_funcs_loads() {
        let pc = 0xffff_ffc0_8000_1000u64;
        let encode_address = |pc: u64, target: u64, page: bool| {
            let delta = if page {
                (i128::from(target & !0xfff) - i128::from(pc & !0xfff)) / 4096
            } else {
                i128::from(target) - i128::from(pc)
            };
            assert!((-(1 << 20)..(1 << 20)).contains(&delta));
            let imm = (delta as u32) & 0x1f_ffff;
            (if page { 0x9000_0000 } else { 0x1000_0000 })
                | ((imm & 3) << 29)
                | ((imm >> 2) << 5)
                | 8 // ADR[P] x8
        };
        for tracepoint in [pc + 0x31_2ff0, pc - 0x2010] {
            let funcs = tracepoint + 0x48;
            let addresses = BTreeMap::from([(funcs, BTreeSet::from(["demo".into()]))]);
            let scan = |code: &[u32], addresses: &TracepointAddresses| {
                trace_call_sites(
                    &code
                        .iter()
                        .flat_map(|w| w.to_le_bytes())
                        .collect::<Vec<_>>(),
                    0,
                    &BTreeMap::new(),
                    &BTreeSet::new(),
                    &BTreeMap::new(),
                    Some((pc, addresses)),
                    &["demo", "other"],
                )
            };
            let add = 0x9100_0108 | (((tracepoint & 0xfff) as u32) << 10);
            let mut code = vec![
                encode_address(pc, tracepoint, true),
                add,
                0xf940_2513, // LDR x19,[x8,#0x48]
                0xf940_0268, // LDR x8,[x19]
                0xd63f_0100, // BLR x8 (trace)
                0xd63f_0280, // BLR x20 (ordinary, same type)
            ];
            assert_eq!(
                scan(&code, &addresses),
                BTreeMap::from([(16, "demo".into())])
            );
            // ADRP/LDR includes scaled LO12, even across the tracepoint's page.
            let direct = [
                encode_address(pc, funcs, true),
                0xf940_0113 | ((((funcs & 0xfff) / 8) as u32) << 10),
                0xf940_0268,
                0xd63f_0100,
                0xd63f_0280,
            ];
            assert_eq!(
                scan(&direct, &addresses),
                BTreeMap::from([(12, "demo".into())])
            );
            // Linker-relaxed ADR uses the full PC rather than its page.
            if (i128::from(funcs) - i128::from(pc)).abs() < 1 << 20 {
                let adr = [
                    encode_address(pc, funcs, false),
                    0xf940_0113,
                    0xf940_0268,
                    0xd63f_0100,
                    0xd63f_0280,
                ];
                assert_eq!(
                    scan(&adr, &addresses),
                    BTreeMap::from([(12, "demo".into())])
                );
            }
            assert!(scan(&code, &BTreeMap::new()).is_empty());
            let aliases =
                BTreeMap::from([(funcs, BTreeSet::from(["demo".into(), "other".into()]))]);
            assert!(scan(&code, &aliases).is_empty());
            code[2] = 0xf940_2113; // Wrong field (+0x40), not funcs.
            assert!(scan(&code, &addresses).is_empty());
            code[2] = 0xb940_4913; // Correct byte offset, but a 32-bit load.
            assert!(scan(&code, &addresses).is_empty());
            code[2] = 0xf940_2513;
            let mut zero = code.clone();
            zero[0] = (zero[0] & !31) | 31; // ADRP XZR must not change SP.
            zero[1] = (zero[1] & !(31 << 5)) | (31 << 5); // ADD x8,SP,#lo12
            assert!(scan(&zero, &addresses).is_empty());
            zero = code.clone();
            zero[2] = (zero[2] & !31) | 31; // LDR XZR must not set SP to Probes.
            zero[3] = 0xf940_03e8; // LDR x8,[SP]
            assert!(scan(&zero, &addresses).is_empty());
            zero = code.clone();
            zero.insert(2, 0xaa08_03ff); // MOV XZR,x8 must not change SP.
            zero[3] = 0xf940_27f3; // LDR x19,[SP,#0x48]
            assert!(scan(&zero, &addresses).is_empty());
            code[3] = 0xaa14_03e8; // Ordinary callback overwrites the probe target.
            assert!(scan(&code, &addresses).is_empty());
            code[3] = 0xf940_0268;
            code.insert(0, 0xb500_0060); // A path bypasses address materialization.
            code[1] = encode_address(pc + 4, tracepoint, true);
            assert!(scan(&code, &addresses).is_empty());
        }
    }

    #[test]
    fn linked_trace_fixture_preserves_ordinary_callbacks_and_static_key_paths() {
        use std::process::Command;
        let root = std::env::temp_dir().join(format!("lunar-trace-linked-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.c");
        fs::write(&source, include_str!("../../tests/trace-vmlinux.c")).unwrap();
        let clang = std::env::var_os("LUNAR_TEST_CLANG").unwrap_or_else(|| "clang".into());
        // The linker is optional on hosts without LLVM's lld (the GitHub runner has clang
        // but no ld.lld); LUNAR_TEST_LLD or the toolchain next to LUNAR_TEST_CLANG enables it.
        let runs = |p: &std::ffi::OsStr| Command::new(p).arg("--version").output().is_ok();
        let lld = std::env::var_os("LUNAR_TEST_LLD").or_else(|| {
            std::iter::once(Path::new(&clang).with_file_name("ld.lld").into_os_string())
                .chain(std::iter::once("ld.lld".into()))
                .chain((14..=22).rev().map(|v| format!("ld.lld-{v}").into()))
                .find(|p| runs(p))
        });
        let Some(lld) = lld else {
            eprintln!("skipped: no ld.lld; set LUNAR_TEST_LLD to run the linked fixture");
            return;
        };
        let build = |name: &str, flags: &[&str]| {
            let module = root.join(format!("{name}.ko"));
            let output = Command::new(&clang)
                .args([
                    "--target=aarch64-linux-gnu",
                    "-O2",
                    "-ffreestanding",
                    "-fsanitize=kcfi",
                    "-fno-optimize-sibling-calls",
                    "-c",
                ])
                .args(flags)
                .arg(&source)
                .arg("-o")
                .arg(&module)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let executable = root.join(format!("{name}.vmlinux"));
            let output = Command::new(&lld)
                .args([
                    "-m",
                    "aarch64elf",
                    "--no-relax",
                    "-e",
                    "checked",
                    "-Ttext=0xffffffc080100000",
                ])
                .arg(&module)
                .arg("-o")
                .arg(&executable)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let file_data = fs::read(&executable).unwrap();
            let file = object::File::parse(file_data.as_slice()).unwrap();
            assert_eq!(file.kind(), ObjectKind::Executable);
            assert!(file.sections().all(|s| s.relocations().next().is_none()));
            [module, executable]
                .map(|p| read_object(&p, DEFAULT_VENDOR_BASE, &BTreeMap::new()).unwrap())
        };
        for (label, flags) in [("plain", vec![]), ("static", vec!["-DSTATIC_KEY"])] {
            let stock = build(&format!("{label}-stock"), &flags);
            let mut removed_flags = flags.clone();
            removed_flags.push("-DDROP_ORDINARY");
            let removed = build(&format!("{label}-removed"), &removed_flags);
            let mut wrong_flags = flags.clone();
            wrong_flags.push("-DWRONG_TRACE");
            let wrong_trace = build(&format!("{label}-wrong-trace"), &wrong_flags);
            let mut ordinary_flags = flags.clone();
            ordinary_flags.push("-DWRONG_ORDINARY");
            let wrong_ordinary = build(&format!("{label}-wrong-ordinary"), &ordinary_flags);
            let mut extra_flags = flags.clone();
            extra_flags.push("-DITERATOR_ORDINARY");
            let iterator_ordinary = build(&format!("{label}-iterator-ordinary"), &extra_flags);
            for index in 0..2 {
                let ours = &stock[index];
                assert_eq!(compare_kcfi(&[ours], &[&stock[0]], &[]).mismatches(), 0);
                let checked = ours
                    .functions
                    .iter()
                    .find(|f| f.reference.name == "checked")
                    .unwrap();
                assert_eq!(checked.calls.len(), 2);
                assert_eq!(checked.trace_calls.len(), 1);
                let kept = without_trace_calls(checked, ours);
                assert_eq!(kept.calls.len(), 1);
                assert!(!checked.trace_calls.contains_key(&kept.calls[0].offset));
                assert!(compare_kcfi(&[&removed[index]], &[&stock[0]], &[]).mismatches() > 0);
                assert!(compare_kcfi(&[ours], &[&removed[0]], &[]).mismatches() > 0);
                assert!(
                    compare_kcfi(&[&wrong_ordinary[index]], &[&stock[0]], &[]).mismatches() > 0
                );
                let checked = removed[index]
                    .functions
                    .iter()
                    .find(|f| f.reference.name == "checked")
                    .unwrap();
                assert!(
                    without_trace_calls(checked, &removed[index])
                        .calls
                        .is_empty()
                );
                // Proved trace origin still requires that event's callback ABI hash.
                assert!(compare_kcfi(&[&wrong_trace[index]], &[&stock[0]], &[]).mismatches() > 0);
                let iterator = iterator_ordinary[index]
                    .functions
                    .iter()
                    .find(|f| f.reference.name == "__traceiter_linked")
                    .unwrap();
                assert_eq!(iterator.calls.len(), 2);
                assert_eq!(iterator.trace_calls.len(), 1);
                assert_eq!(
                    without_trace_calls(iterator, &iterator_ordinary[index])
                        .calls
                        .len(),
                    1
                );
                assert!(
                    compare_kcfi(&[&iterator_ordinary[index]], &[&stock[0]], &[]).mismatches() > 0
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mixed_trace_fixture_rejects_ordinary_callback_added_removed_or_wrong_type() {
        use std::process::Command;
        let root = std::env::temp_dir().join(format!("lunar-trace-fixture-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let source = include_str!("../../tests/trace-normalization.c");
        let clang = std::env::var_os("LUNAR_TEST_CLANG").unwrap_or_else(|| "clang".into());
        let build = |name: &str, source: &str, flags: &[&str]| {
            let input = root.join(format!("{name}.c"));
            let output = root.join(format!("{name}.ko"));
            fs::write(&input, source).unwrap();
            let result = Command::new(&clang)
                .args([
                    "--target=aarch64-linux-gnu",
                    "-O2",
                    "-ffreestanding",
                    "-fsanitize=kcfi",
                    "-fno-optimize-sibling-calls",
                    "-c",
                ])
                .args(flags)
                .arg(&input)
                .arg("-o")
                .arg(&output)
                .output()
                .expect("clang for ARM64 regression fixture");
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            read_object(&output, DEFAULT_VENDOR_BASE, &BTreeMap::new()).unwrap()
        };
        let stock = build("stock", source, &[]);
        let removed = build("removed", source, &["-DDROP_ORDINARY"]);
        let wrong = build(
            "wrong",
            &source.replace(
                "    ordinary();",
                "    ((void (*)(unsigned long))ordinary)(1);",
            ),
            &[],
        );
        assert_eq!(compare_kcfi(&[&stock], &[&stock], &[]).mismatches(), 0);
        assert!(compare_kcfi(&[&removed], &[&stock], &[]).mismatches() > 0);
        assert!(compare_kcfi(&[&stock], &[&removed], &[]).mismatches() > 0);
        assert!(compare_kcfi(&[&wrong], &[&stock], &[]).mismatches() > 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn kcfi_checks_all_local_definitions_and_exported_missing_functions() {
        let mut stock = synthetic("boot/demo.ko", vec![("exported", 1)], vec![]);
        stock.functions = vec![
            function(&stock.label, "local", 0x11, &[]),
            function(&stock.label, "exported", 0x22, &[]),
        ];
        let mut ours = synthetic("ours/demo.ko", vec![], vec![]);
        ours.functions = vec![
            function(&ours.label, "local", 0x11, &[]),
            function(&ours.label, "local", 0x33, &[]),
        ];
        let report = compare_kcfi(&[&ours], &[&stock], &[]);
        assert_eq!(report.prefixes[0].ours.len(), 2);
        assert_eq!(report.prefixes[0].issues, ["prefix_hash_differs"]);
        assert_eq!(report.prefixes[1].issues, ["missing_in_ours"]);
        assert_eq!(report.mismatches(), 2);
        ours.functions[1].reference.prefix_hash = None;
        assert_eq!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches(), 2);
    }

    #[test]
    fn kcfi_missing_replacement_prefix_fails() {
        let mut stock = synthetic("stock/demo.ko", vec![("api", 1)], vec![]);
        stock.functions = vec![function(&stock.label, "api", 0x11, &[])];
        let mut ours = synthetic("ours/demo.ko", vec![("api", 1)], vec![]);
        ours.functions = vec![function(&ours.label, "api", 0x11, &[])];
        ours.functions[0].reference.prefix_hash = None;
        let report = compare_kcfi(&[&ours], &[&stock], &[]);
        assert_eq!(report.prefixes[0].issues, ["prefix_hash_differs"]);
        assert_eq!(report.mismatches(), 1);
        stock.functions[0].reference.prefix_hash = None;
        assert_eq!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches(), 0);
    }

    #[test]
    fn kcfi_compares_sets_multisets_and_consumer_callback_hashes() {
        let mut stock = synthetic("boot/demo.ko", vec![], vec![]);
        stock.functions = vec![function(&stock.label, "caller", 1, &[0x11, 0x11, 0x22])];
        let mut ours = synthetic("ours/demo.ko", vec![], vec![]);
        ours.functions = vec![function(&ours.label, "caller", 1, &[0x11])];
        let mut consumer = synthetic("dlkm/callback.ko", vec![], vec![]);
        consumer.functions = vec![function(&consumer.label, "callback", 0x22, &[])];
        let report = compare_kcfi(&[&ours], &[&stock], &[&consumer]);
        assert_eq!(
            report.function_diffs[0].only_stock,
            BTreeMap::from([(0x22, 1)])
        );
        assert_eq!(
            report.module_multisets[0].only_stock,
            BTreeMap::from([(0x11, 1), (0x22, 1)])
        );
        let cross = report
            .cross_module_targets
            .iter()
            .find(|c| c.hash == 0x22)
            .unwrap();
        assert_eq!(cross.consumer_targets[0].name, "callback");
        assert!(!cross.checked_by_ours);
        assert_eq!(report.mismatches(), 3);
        let identical = compare_kcfi(&[&stock], &[&stock, &stock], &[&consumer]);
        assert_eq!(identical.mismatches(), 0); // duplicate boot/dlkm copies do not double counts
    }

    #[test]
    fn native_routes_preserve_logical_calls_after_folding_and_reject_bad_hashes() {
        let mut stock = synthetic("boot/demo.ko", vec![("first", 1), ("second", 1)], vec![]);
        stock.functions = vec![
            function(&stock.label, "first", 7, &[7, 7]),
            function(&stock.label, "second", 7, &[7]),
        ];
        let mut ours = synthetic("ours/demo.ko", vec![("first", 1), ("second", 1)], vec![]);
        ours.functions = vec![
            function(&ours.label, "first", 7, &[]),
            function(&ours.label, "second", 7, &[]),
            function(&ours.label, "lunar_indirect.first", 9, &[7]),
            function(&ours.label, "lunar_indirect.second", 9, &[7]),
        ];
        for (i, f) in ours.functions.iter_mut().enumerate() {
            f.reference.offset = (i.min(2) * 16) as u64;
        }
        ours.native_routes = BTreeMap::from([
            ("lunar_indirect.first".into(), "first".into()),
            ("lunar_indirect.second".into(), "second".into()),
        ]);
        validate_native_routes(&[&ours]).unwrap();
        assert_eq!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches(), 0);
        ours.functions[3].calls[0].hash = 8;
        assert!(
            validate_native_routes(&[&ours])
                .unwrap_err()
                .to_string()
                .contains("indirect kCFI mismatch")
        );
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
    }

    #[test]
    fn native_registry_needs_the_actual_shared_caller_and_c_reference() {
        let mut facade = synthetic("ours/demo_registry.ko", vec![], vec![]);
        facade.functions = vec![function(
            &facade.label,
            "__lunar_rs_register_demo_registry",
            0,
            &[],
        )];
        facade.call_routes = ["demo_registry_ioctl", "second_dispatch"]
            .into_iter()
            .map(|logical| super::CallRoute {
                caller: "shared_dispatch".into(),
                reference: "c_callback_reference".into(),
                logical: logical.into(),
            })
            .collect();
        assert!(validate_native_routes(&[&facade]).is_err());
        let mut kernel = synthetic("ours/vmlinux", vec![], vec![]);
        kernel.executable = true;
        kernel.functions = vec![
            function(&kernel.label, "shared_dispatch", 3, &[7]),
            function(&kernel.label, "c_callback_reference", 7, &[]),
        ];
        let mut stock = synthetic("boot/demo_registry.ko", vec![], vec![]);
        stock.functions = vec![
            function(&stock.label, "demo_registry_ioctl", 3, &[7]),
            function(&stock.label, "second_dispatch", 3, &[7]),
        ];
        validate_native_routes(&[&facade, &kernel]).unwrap();
        assert_eq!(
            compare_kcfi(&[&facade, &kernel], &[&stock], &[]).mismatches(),
            0
        );
        kernel.functions[0].calls[0].hash = 8;
        assert!(validate_native_routes(&[&facade, &kernel]).is_err());
    }

    #[test]
    fn split_query_routes_preserve_both_types_without_counting_helpers_twice() {
        let mut stock = synthetic("stock/demo.ko", vec![], vec![]);
        stock.functions = vec![
            function(&stock.label, "decision", 7, &[0x11, 0x22, 0x11]),
            function(&stock.label, "balanced", 8, &[0x11, 0x11]),
        ];
        let mut ours = synthetic("ours/demo.ko", vec![], vec![]);
        ours.functions = vec![
            function(&ours.label, "decision", 7, &[]),
            function(&ours.label, "cpu_query", 9, &[0x11]),
            function(&ours.label, "task_query", 10, &[0x22]),
            function(&ours.label, "cpu_reference", 0x11, &[]),
            function(&ours.label, "task_reference", 0x22, &[]),
        ];
        for object in [&mut stock, &mut ours] {
            for (i, function) in object.functions.iter_mut().enumerate() {
                function.reference.offset = (i * 64 + 4) as u64;
            }
        }
        ours.call_routes = [
            ("cpu_query", "cpu_reference", "decision"),
            ("task_query", "task_reference", "decision"),
            ("cpu_query", "cpu_reference", "balanced"),
        ]
        .into_iter()
        .map(|(caller, reference, logical)| super::CallRoute {
            caller: caller.into(),
            reference: reference.into(),
            logical: logical.into(),
        })
        .collect();
        validate_native_routes(&[&ours]).unwrap();
        assert_eq!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches(), 0);
        let task_route = ours.call_routes.remove(1);
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
        ours.call_routes.insert(1, task_route);
        ours.functions[2].calls[0].hash = 0x33;
        assert!(validate_native_routes(&[&ours]).is_err());
        assert!(compare_kcfi(&[&ours], &[&stock], &[]).mismatches() > 0);
    }

    #[test]
    fn executable_routes_require_stock_logical_name_and_reference_type() {
        let mut first = synthetic("stock/first.ko", vec![], vec![]);
        first.functions = vec![function(&first.label, "init_module", 7, &[0x11])];
        let mut second = synthetic("stock/second.ko", vec![], vec![]);
        second.functions = vec![function(&second.label, "init_module", 7, &[])];
        let mut kernel = synthetic("ours/vmlinux", vec![], vec![]);
        kernel.executable = true;
        kernel.functions = vec![
            function(&kernel.label, "register_groups", 9, &[0x11]),
            function(&kernel.label, "register_reference", 0x11, &[]),
        ];
        kernel.call_routes = vec![super::CallRoute {
            caller: "register_groups".into(),
            reference: "register_reference".into(),
            logical: "init_module".into(),
        }];
        validate_native_routes(&[&kernel]).unwrap();
        assert_eq!(
            compare_kcfi(&[&kernel], &[&first, &second], &[]).mismatches(),
            0
        );
        assert_eq!(logical_functions(&second, &[&kernel]).0.len(), 0);
        // A wrong branch still fails the physical C-reference check.
        kernel.functions[0].calls[0].hash = 0x22;
        assert!(validate_native_routes(&[&kernel]).is_err());
        assert!(compare_kcfi(&[&kernel], &[&first, &second], &[]).mismatches() > 0);
        // Changing both branch and reference cannot hide the missing stock type.
        kernel.functions[1].reference.prefix_hash = Some(0x22);
        validate_native_routes(&[&kernel]).unwrap();
        assert!(compare_kcfi(&[&kernel], &[&first, &second], &[]).mismatches() > 0);
    }

    #[test]
    fn layout_sizes_and_all_relocation_addends_are_informational() {
        let mut stock = synthetic("boot/demo.ko", vec![("data", 1)], vec![]);
        stock.objects.insert("data".into(), 64);
        let mut ours = synthetic("ours/demo.ko", vec![("data", 1)], vec![]);
        ours.objects.insert("data".into(), 16);
        let mut consumer = synthetic("dlkm/consumer.ko", vec![], vec![]);
        consumer
            .addends
            .insert("data".into(), BTreeSet::from([-1, 0, 8, 16, 32]));
        let report = compare_layout(&[&ours], &[&stock], &[&consumer], DEFAULT_VENDOR_BASE);
        assert_eq!(
            report.data_objects[0].consumers[0].outside_ours,
            BTreeSet::from([16, 32])
        );
        assert_eq!(report.differences(), 1);
        assert_eq!(
            compare_crcs(&[&ours], &[&stock], &[&consumer], &BTreeMap::new()).mismatches(),
            0
        );
    }

    fn text_elf() -> Vec<u8> {
        let mut object = WriteObject::new(
            BinaryFormat::Elf,
            Architecture::Aarch64,
            object::Endianness::Little,
        );
        let section = object.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
        object.append_section_data(
            section,
            &bytes(&[0x1122_3344, 0xd65f_03c0, 0x5566_7788, 0xd65f_03c0]),
            4,
        );
        for (name, value, scope) in [
            ("same", 4, SymbolScope::Compilation),
            ("same", 12, SymbolScope::Linkage),
        ] {
            object.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value,
                size: 4,
                kind: SymbolKind::Text,
                scope,
                weak: false,
                section: SymbolSection::Section(section),
                flags: SymbolFlags::None,
            });
        }
        object.write().unwrap()
    }

    #[test]
    fn relocated_branches_do_not_create_local_targets_and_calls_preserve_x19() {
        for (r_type, code, relocation_offset) in [
            (
                object::elf::R_AARCH64_CALL26,
                vec![
                    0x9140_0413, // ADD X19, X0, #0x1000 => B
                    0x9140_0409, // ADD X9, X0, #0x1000 => B (caller-saved)
                    0x9400_0000, // BL external (target supplied by relocation)
                    0xf940_0e61, // LDR X1, [X19, #24]
                    0xf940_0922, // LDR X2, [X9, #16] (clobbered by BL)
                ],
                12,
            ),
            (
                object::elf::R_AARCH64_JUMP26,
                vec![
                    0x9140_0413, // ADD X19, X0, #0x1000 => B
                    0xf940_0e61, // LDR X1, [X19, #24]
                    0x17ff_ffff, // B external; encoded addend is not a local target
                ],
                12,
            ),
        ] {
            let mut object = WriteObject::new(
                BinaryFormat::Elf,
                Architecture::Aarch64,
                object::Endianness::Little,
            );
            let text = object.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
            object.append_section_data(text, &0x1122_3344u32.to_le_bytes(), 4);
            object.append_section_data(text, &bytes(&code), 4);
            object.add_symbol(Symbol {
                name: b"caller".to_vec(),
                value: 4,
                size: (code.len() * 4) as u64,
                kind: SymbolKind::Text,
                scope: SymbolScope::Compilation,
                weak: false,
                section: SymbolSection::Section(text),
                flags: SymbolFlags::None,
            });
            let external = object.add_symbol(Symbol {
                name: b"external".to_vec(),
                value: 0,
                size: 0,
                kind: SymbolKind::Text,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Undefined,
                flags: SymbolFlags::None,
            });
            object
                .add_relocation(
                    text,
                    object::write::Relocation {
                        offset: relocation_offset,
                        symbol: external,
                        addend: 0,
                        flags: RelocationFlags::Elf { r_type },
                    },
                )
                .unwrap();
            let parsed = analyze_object(
                Path::new("relocated.ko"),
                &object.write().unwrap(),
                0x1000,
                &BTreeMap::new(),
            )
            .unwrap();
            assert_eq!(
                parsed.functions[0].accesses,
                BTreeSet::from([Access {
                    offset: 24,
                    width: 8,
                    kind: AccessKind::Load
                }]),
                "relocation {r_type}"
            );
        }
    }

    #[test]
    fn overflowing_executable_instruction_address_is_an_input_error() {
        let mut data = text_elf();
        let file = object::File::parse(&*data).unwrap();
        let text = file.section_by_name(".text").unwrap();
        let text_index = text.index().0;
        let text_offset = text.file_range().unwrap().0 as usize;
        let (symoff, symlen) = file
            .section_by_name(".symtab")
            .unwrap()
            .file_range()
            .unwrap();
        drop(file);
        let base = u64::MAX - 11;
        let shoff = u64::from_le_bytes(data[40..48].try_into().unwrap()) as usize;
        let section_address = shoff + text_index * 64 + 16;
        data[16..18].copy_from_slice(&2u16.to_le_bytes());
        data[section_address..section_address + 8].copy_from_slice(&base.to_le_bytes());
        // The first function starts at MAX-7 and reaches an ADRP at entry+8.
        data[text_offset + 12..text_offset + 16].copy_from_slice(&0x9000_000au32.to_le_bytes());
        for offset in (symoff as usize..(symoff + symlen) as usize).step_by(24) {
            if u16::from_le_bytes(data[offset + 6..offset + 8].try_into().unwrap()) as usize
                == text_index
            {
                data[offset + 8..offset + 16].copy_from_slice(&(base + 4).to_le_bytes());
                data[offset + 16..offset + 24].copy_from_slice(&12u64.to_le_bytes());
            }
        }
        for elf_type in [object::elf::ET_EXEC, object::elf::ET_DYN] {
            data[16..18].copy_from_slice(&elf_type.to_le_bytes());
            let error = analyze_object(
                Path::new("vmlinux"),
                &data,
                DEFAULT_VENDOR_BASE,
                &BTreeMap::new(),
            )
            .unwrap_err();
            assert!(error.to_string().contains("instruction address overflow"));
        }
        let error = vendor_accesses(
            &bytes(&[0xd503_201f, 0x9000_000a]),
            u64::MAX,
            0,
            DEFAULT_VENDOR_BASE,
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("instruction section offset overflow")
        );
    }

    #[test]
    fn elf_relocations_supply_pad_addresses_and_all_data_addends() {
        let mut object = WriteObject::new(
            BinaryFormat::Elf,
            Architecture::Aarch64,
            object::Endianness::Little,
        );
        let text = object.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
        object.append_section_data(text, &bytes(&[0x9000_000a, 0x9100_014a, 0xf940_0d41]), 4);
        object.add_symbol(Symbol {
            name: b"caller".to_vec(),
            value: 0,
            size: 12,
            kind: SymbolKind::Text,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
        let pad = object.add_symbol(Symbol {
            name: b"vendor_data_pad".to_vec(),
            value: 0,
            size: 0,
            kind: SymbolKind::Data,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Undefined,
            flags: SymbolFlags::None,
        });
        for (offset, r_type) in [
            (0, object::elf::R_AARCH64_ADR_PREL_PG_HI21),
            (4, object::elf::R_AARCH64_ADD_ABS_LO12_NC),
        ] {
            object
                .add_relocation(
                    text,
                    object::write::Relocation {
                        offset,
                        symbol: pad,
                        addend: 0,
                        flags: RelocationFlags::Elf { r_type },
                    },
                )
                .unwrap();
        }
        let data = object.add_section(Vec::new(), b".data".to_vec(), SectionKind::Data);
        object.append_section_data(data, &[0; 64], 8);
        let symbol = object.add_symbol(Symbol {
            name: b"demo_data".to_vec(),
            value: 0,
            size: 64,
            kind: SymbolKind::Data,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(data),
            flags: SymbolFlags::None,
        });
        for (index, (addend, r_type)) in [
            (-4, object::elf::R_AARCH64_ADR_PREL_PG_HI21),
            (0, object::elf::R_AARCH64_ADD_ABS_LO12_NC),
            (8, object::elf::R_AARCH64_LDST32_ABS_LO12_NC),
            (16, object::elf::R_AARCH64_LDST64_ABS_LO12_NC),
            (24, object::elf::R_AARCH64_ABS64),
        ]
        .into_iter()
        .enumerate()
        {
            object
                .add_relocation(
                    data,
                    object::write::Relocation {
                        offset: index as u64 * 8,
                        symbol,
                        addend,
                        flags: RelocationFlags::Elf { r_type },
                    },
                )
                .unwrap();
        }
        let parsed = analyze_object(
            Path::new("consumer.ko"),
            &object.write().unwrap(),
            DEFAULT_VENDOR_BASE,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            parsed.addends["demo_data"],
            BTreeSet::from([-4, 0, 8, 16, 24])
        );
        assert_eq!(
            parsed.functions[0].accesses,
            BTreeSet::from([Access {
                offset: 24,
                width: 8,
                kind: AccessKind::Load
            }])
        );
        assert_eq!(parsed.functions[0].reference.prefix_hash, None); // section offset < 4
    }

    #[test]
    fn elf_rel_exec_and_dyn_prefix_mapping_keeps_local_and_global_symbols() {
        let mut data = text_elf();
        let parsed = analyze_object(
            Path::new("demo.ko"),
            &data,
            DEFAULT_VENDOR_BASE,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            parsed
                .functions
                .iter()
                .map(|f| f.reference.prefix_hash)
                .collect::<Vec<_>>(),
            [Some(0x1122_3344), Some(0x5566_7788)]
        );
        // Convert the synthetic file into a linked ELF with nonzero section VAs.
        // ELF64 header/section/symbol offsets are fixed by the ELF format.
        let shoff = u64::from_le_bytes(data[40..48].try_into().unwrap()) as usize;
        let file = object::File::parse(&*data).unwrap();
        let text_index = file.section_by_name(".text").unwrap().index().0;
        let (symoff, symlen) = file
            .section_by_name(".symtab")
            .unwrap()
            .file_range()
            .unwrap();
        drop(file);
        data[16..18].copy_from_slice(&2u16.to_le_bytes());
        let address = shoff + text_index * 64 + 16;
        data[address..address + 8].copy_from_slice(&0xffff_0000_0010_0000u64.to_le_bytes());
        for offset in (symoff as usize..(symoff + symlen) as usize).step_by(24) {
            if u16::from_le_bytes(data[offset + 6..offset + 8].try_into().unwrap()) as usize
                == text_index
            {
                let value = u64::from_le_bytes(data[offset + 8..offset + 16].try_into().unwrap());
                data[offset + 8..offset + 16]
                    .copy_from_slice(&(0xffff_0000_0010_0000 + value).to_le_bytes());
            }
        }
        for elf_type in [object::elf::ET_EXEC, object::elf::ET_DYN] {
            data[16..18].copy_from_slice(&elf_type.to_le_bytes());
            let parsed = analyze_object(
                Path::new("vmlinux"),
                &data,
                DEFAULT_VENDOR_BASE,
                &BTreeMap::new(),
            )
            .unwrap();
            assert!(parsed.executable);
            assert_eq!(parsed.functions[0].reference.offset, 4);
            assert_eq!(parsed.functions[0].reference.address, 0xffff_0000_0010_0004);
            assert_eq!(parsed.functions[0].reference.prefix_hash, Some(0x1122_3344));
            assert_eq!(parsed.functions[1].reference.prefix_hash, Some(0x5566_7788));
        }
    }

    #[test]
    fn aarch64_mapping_symbols_reject_instruction_prefixes() {
        let mut object = WriteObject::new(
            BinaryFormat::Elf,
            Architecture::Aarch64,
            object::Endianness::Little,
        );
        let text = object.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
        object.append_section_data(text, &bytes(&[0x1122_3344, 0x1400_0001, 0xd65f_03c0]), 4);
        for (name, value, kind, size) in [
            ("$d.0", 0, SymbolKind::Label, 0),
            ("$x.1", 4, SymbolKind::Label, 0),
            ("typed", 4, SymbolKind::Text, 4),
            ("direct_only", 8, SymbolKind::Text, 4),
        ] {
            object.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value,
                size,
                kind,
                scope: SymbolScope::Compilation,
                weak: false,
                section: SymbolSection::Section(text),
                flags: SymbolFlags::None,
            });
        }
        let parsed = analyze_object(
            Path::new("mapping.ko"),
            &object.write().unwrap(),
            DEFAULT_VENDOR_BASE,
            &BTreeMap::new(),
        )
        .unwrap();
        let hash = |name| {
            parsed
                .functions
                .iter()
                .find(|f| f.reference.name == name)
                .unwrap()
                .reference
                .prefix_hash
        };
        assert_eq!(hash("typed"), Some(0x1122_3344));
        assert_eq!(hash("direct_only"), None);
    }

    #[test]
    fn vmlinux_symvers_fills_only_its_missing_export_crcs() {
        let mut data = synth::build(&Synthetic {
            exports: vec![("api", 0x11)],
            ..Synthetic::default()
        });
        // Hide __crc_api without touching the exported symbol name.
        let offset = data.windows(10).position(|b| b == b"__crc_api\0").unwrap();
        data[offset] = b'X';
        data[16..18].copy_from_slice(&2u16.to_le_bytes());
        let symvers = parse_symvers(
            "0x22\tapi\tvmlinux\tEXPORT_SYMBOL\n0x33\tmodule_only\tdriver\tEXPORT_SYMBOL\n",
        );
        let parsed =
            analyze_object(Path::new("vmlinux"), &data, DEFAULT_VENDOR_BASE, &symvers).unwrap();
        assert_eq!(parsed.info.exported["api"].as_deref(), Some("0x00000022"));
        assert!(!parsed.info.exported.contains_key("module_only"));
        assert_eq!(module_name("some-module"), "some_module");
    }

    /// An arm64 object with the text function `name` and one record in
    /// `section` per entry of `records`: the pointers of the record, each
    /// to the function (`None`) or to a string.
    fn record_object(name: &str, section: &str, records: &[Vec<Option<&str>>]) -> PathBuf {
        use object::write::Relocation;
        use object::{RelocationEncoding, RelocationFlags as Flags};
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lunar-kocompare-routes-{}-{sequence}.o",
            std::process::id()
        ));
        let mut obj = WriteObject::new(
            BinaryFormat::Elf,
            Architecture::Aarch64,
            object::Endianness::Little,
        );
        let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
        obj.append_section_data(text, &7u32.to_le_bytes(), 4);
        obj.append_section_data(text, &0xd65f_03c0u32.to_le_bytes(), 4);
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value: 4,
            size: 4,
            kind: SymbolKind::Text,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
        let strings = obj.add_section(Vec::new(), b".rodata".to_vec(), SectionKind::ReadOnlyData);
        let table = obj.add_section(
            Vec::new(),
            section.as_bytes().to_vec(),
            SectionKind::ReadOnlyData,
        );
        for record in records {
            let at = obj.append_section_data(table, &vec![0; record.len() * 8], 8);
            for (field, pointer) in record.iter().enumerate() {
                let (target, addend) = match pointer {
                    None => (text, 4),
                    Some(text) => (
                        strings,
                        obj.append_section_data(strings, format!("{text}\0").as_bytes(), 1) as i64,
                    ),
                };
                let symbol = obj.section_symbol(target);
                obj.add_relocation(
                    table,
                    Relocation {
                        offset: at + (field * 8) as u64,
                        symbol,
                        addend,
                        flags: Flags::Generic {
                            kind: RelocationKind::Absolute,
                            encoding: RelocationEncoding::Generic,
                            size: 64,
                        },
                    },
                )
                .unwrap();
            }
        }
        fs::write(&path, obj.write().unwrap()).unwrap();
        path
    }

    #[test]
    fn indirect_routes_resolve_the_named_alias_and_reject_wrong_targets() {
        let path = record_object(
            "lunar_indirect.demo",
            INDIRECT_SECTION,
            &[vec![None, Some("demo")]],
        );
        assert_eq!(
            indirect_routes(&path).unwrap(),
            BTreeMap::from([("lunar_indirect.demo".to_string(), "demo".to_string())])
        );
        fs::remove_file(path).unwrap();
        let path = record_object(
            "lunar_indirect.demo",
            INDIRECT_SECTION,
            &[vec![None, Some("wrong")]],
        );
        assert!(indirect_routes(&path).is_err());
        fs::remove_file(path).unwrap();
        // A prefixed function without its record.
        let path = record_object("lunar_indirect.demo", INDIRECT_SECTION, &[]);
        let err = indirect_routes(&path).unwrap_err();
        assert!(
            err.to_string()
                .contains("missing .rodata..lunar_kcfi inventory record"),
            "{err:#}"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn call_routes_are_read_whole_and_once() {
        let route = vec![Some("caller"), Some("reference"), Some("logical")];
        let path = record_object("f", CALL_ROUTES_SECTION, std::slice::from_ref(&route));
        assert_eq!(
            call_routes(&path).unwrap(),
            [CallRoute {
                caller: "caller".into(),
                reference: "reference".into(),
                logical: "logical".into(),
            }]
        );
        fs::remove_file(path).unwrap();
        let path = record_object("f", CALL_ROUTES_SECTION, &[route.clone(), route]);
        assert!(
            call_routes(&path)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
        fs::remove_file(path).unwrap();
        let path = record_object(
            "f",
            CALL_ROUTES_SECTION,
            &[vec![Some("a b"), Some("r"), Some("l")]],
        );
        assert!(call_routes(&path).is_err());
        fs::remove_file(path).unwrap();
    }

    fn kcfi(name: &str, prefix: u32, hashes: &[u32]) -> KcfiFunction {
        KcfiFunction {
            reference: FunctionRef {
                object: "ours.ko".into(),
                name: name.into(),
                section: ".text".into(),
                offset: 4,
                address: 4,
                size: 16,
                prefix_hash: Some(prefix),
            },
            calls: hashes
                .iter()
                .map(|&hash| CallSite {
                    hash,
                    offset: 4,
                    check_offset: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn an_indirect_caller_matches_its_one_callee_or_fails_closed() {
        let caller = kcfi("lunar_indirect.demo", 1, &[7]);
        let reference = kcfi("demo", 7, &[]);
        ensure_indirect(
            "demo",
            std::slice::from_ref(&caller),
            std::slice::from_ref(&reference),
        )
        .unwrap();
        let other = kcfi("demo", 8, &[]);
        let err = ensure_indirect(
            "demo",
            std::slice::from_ref(&caller),
            std::slice::from_ref(&other),
        )
        .unwrap_err();
        assert!(err.to_string().contains("indirect kCFI mismatch"));
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "kmi.kcfi_mismatch");
        assert_eq!(report.at.as_deref(), Some("ours.ko"));
        let err = ensure_indirect("demo", &[], std::slice::from_ref(&reference)).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "runtime.failed"
        );
        assert!(ensure_indirect("demo", std::slice::from_ref(&caller), &[]).is_err());
        assert!(ensure_indirect("demo", &[caller.clone(), caller], &[reference]).is_err());
    }
}
