// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::build::kconfig;
use crate::image::bootimg::{self, Kmi, find};
use crate::image::compress::{self, Compression};
use crate::kmi::{self, Export};

const TOKEN_COUNT: usize = 256;
const TOKEN_ANCHOR: &[u8] = b"\x000\x001\x002\x003\x004\x005\x006\x007\x008\x009\x00";
const TOKEN_ANCHOR_INDEX: usize = 48;
const MAX_TOKEN_LEN: usize = 255;
const NAMES_SCAN_WINDOW: usize = 64 << 20;
const SEQS_ENTRY_SIZE: usize = 3;
const KSYMTAB_ENTRY_SIZE: usize = 12;
const MAX_C_STRING: usize = 4096;
const MIN_OFFSET_ORDER: f64 = 0.9;
const IKCFG_START: &[u8] = b"IKCFG_ST";
const IKCFG_END: &[u8] = b"IKCFG_ED";
const MIN_RUST_CRATE_SYMBOLS: usize = 2;
const IGNORED_FUNCTION_SUFFIXES: &[&str] = &[".cfi_jt", ".cfi"];
const IGNORED_FUNCTION_PREFIXES: &[&str] = &["__CortexA53843419_"];
const COMPILER_SUFFIXES: &[&str] = &[
    ".llvm.",
    ".cold",
    ".part.",
    ".constprop.",
    ".isra.",
    ".specialized.",
];

const SYM_TEXT: &str = "_text";
const SYM_KSYMTAB: &str = "__start___ksymtab";
const SYM_KSYMTAB_END: &str = "__stop___ksymtab";
const SYM_KSYMTAB_GPL: &str = "__start___ksymtab_gpl";
const SYM_KSYMTAB_GPL_END: &str = "__stop___ksymtab_gpl";
const SYM_KCRCTAB: &str = "__start___kcrctab";
const SYM_KCRCTAB_GPL: &str = "__start___kcrctab_gpl";

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_i32(data: &[u8], offset: usize) -> Option<i32> {
    read_u32(data, offset).map(|value| value as i32)
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn align8(value: usize) -> usize {
    value.div_ceil(8) * 8
}

fn c_string(data: &[u8], offset: usize) -> Option<&[u8]> {
    let tail = data.get(offset..)?;
    let tail = &tail[..tail.len().min(MAX_C_STRING)];
    let end = tail.iter().position(|b| *b == 0)?;
    Some(&tail[..end])
}

pub struct LoadedKernel {
    pub header_version: Option<u32>,
    pub compression: Compression,
    pub image: Vec<u8>,
}

pub fn load_kernel(path: &Path) -> Result<LoadedKernel> {
    let data = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    if data.starts_with(bootimg::BOOT_MAGIC) {
        let (version, compression, image) = bootimg::boot_kernel(&data)?;
        return Ok(LoadedKernel {
            header_version: Some(version),
            compression,
            image,
        });
    }
    let (compression, image) = compress::decompress(&data, compress::DEFAULT_LIMIT)
        .with_context(|| format!("cannot unpack {}", path.display()))?;
    Ok(LoadedKernel {
        header_version: None,
        compression,
        image,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelSymbol {
    pub address: u64,
    pub kind: char,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OffsetsPlacement {
    BeforeNames,
    AfterTokens,
}

#[derive(Debug, Clone, Serialize)]
pub struct Kallsyms {
    pub text: u64,
    pub relative_base: u64,
    pub offsets: OffsetsPlacement,
    pub seqs_of_names: bool,
    pub symbols: Vec<KernelSymbol>,
}

struct TokenTable {
    tokens: Vec<Vec<u8>>,
    start: usize,
    index: usize,
}

fn read_token_table(data: &[u8], start: usize) -> Option<TokenTable> {
    let mut tokens = Vec::with_capacity(TOKEN_COUNT);
    let mut offsets = Vec::with_capacity(TOKEN_COUNT);
    let mut at = start;
    for _ in 0..TOKEN_COUNT {
        let tail = data.get(at..)?;
        let tail = &tail[..tail.len().min(MAX_TOKEN_LEN + 1)];
        let end = tail.iter().position(|b| *b == 0)?;
        offsets.push(u16::try_from(at - start).ok()?);
        tokens.push(tail[..end].to_vec());
        at += end + 1;
    }
    let index = align8(at);
    for (i, offset) in offsets.iter().enumerate() {
        if read_u16(data, index + i * 2)? != *offset {
            return None;
        }
    }
    Some(TokenTable {
        tokens,
        start,
        index,
    })
}

fn find_token_table(data: &[u8]) -> Option<TokenTable> {
    let mut from = 0;
    while let Some(found) = find(&data[from..], TOKEN_ANCHOR) {
        let anchor = from + found + 1;
        from = anchor;
        let mut at = anchor;
        let mut ok = true;
        for _ in 0..TOKEN_ANCHOR_INDEX {
            let Some(end) = at.checked_sub(1) else {
                ok = false;
                break;
            };
            let mut begin = end;
            while begin > 0 && data[begin - 1] != 0 && end - begin <= MAX_TOKEN_LEN {
                begin -= 1;
            }
            at = begin;
        }
        if !ok {
            continue;
        }
        for candidate in [at, at.saturating_sub(1)] {
            if let Some(table) = read_token_table(data, candidate) {
                return Some(table);
            }
        }
    }
    None
}

type RawSymbol = (u8, Vec<u8>);

struct NamesBlock {
    start: usize,
    count: usize,
    seqs_of_names: bool,
    symbols: Vec<RawSymbol>,
}

fn parse_names(
    data: &[u8],
    start: usize,
    count: usize,
    tokens: &[Vec<u8>],
) -> Option<(Vec<RawSymbol>, Vec<usize>, usize)> {
    let mut at = start;
    let mut symbols = Vec::with_capacity(count);
    let mut marks = Vec::with_capacity(count.div_ceil(256));
    for i in 0..count {
        if i % 256 == 0 {
            marks.push(at - start);
        }
        let first = *data.get(at)?;
        at += 1;
        let mut length = usize::from(first & 0x7f);
        if first & 0x80 != 0 {
            length |= usize::from(*data.get(at)?) << 7;
            at += 1;
        }
        if length == 0 {
            return None;
        }
        let encoded = data.get(at..at.checked_add(length)?)?;
        at += length;
        let mut expanded = Vec::new();
        for token in encoded {
            expanded.extend_from_slice(&tokens[usize::from(*token)]);
        }
        let (kind, name) = expanded.split_first()?;
        symbols.push((*kind, name.to_vec()));
    }
    Some((symbols, marks, at))
}

fn find_names(data: &[u8], table: &TokenTable) -> Option<NamesBlock> {
    let lowest = table.start.saturating_sub(NAMES_SCAN_WINDOW);
    let mut at = table.start.saturating_sub(8) & !7;
    loop {
        if let Some(count) = read_u32(data, at).map(|n| n as usize)
            && (1..=4_000_000).contains(&count)
            && read_u32(data, at + 4) == Some(0)
            && data.get(at + 8).is_some_and(|b| *b != 0)
            && let Some((symbols, marks, end)) = parse_names(data, at + 8, count, &table.tokens)
        {
            let markers = align8(end);
            let valid = marks.iter().enumerate().all(|(i, mark)| {
                read_u32(data, markers + i * 4).map(|v| v as usize) == Some(*mark)
            });
            if valid {
                let markers_end = align8(markers + marks.len() * 4);
                let seqs_end = align8(markers_end + count * SEQS_ENTRY_SIZE);
                if markers_end == table.start || seqs_end == table.start {
                    return Some(NamesBlock {
                        start: at,
                        count,
                        seqs_of_names: markers_end != table.start,
                        symbols,
                    });
                }
            }
        }
        if at < lowest + 8 {
            return None;
        }
        at -= 8;
    }
}

fn offsets_order(data: &[u8], at: usize, count: usize) -> Option<(f64, Vec<i32>)> {
    let mut offsets = Vec::with_capacity(count);
    for i in 0..count {
        offsets.push(read_i32(data, at + i * 4)?);
    }
    let ordered = offsets.windows(2).filter(|pair| pair[1] >= pair[0]).count();
    Some((
        ordered as f64 / count.saturating_sub(1).max(1) as f64,
        offsets,
    ))
}

pub fn parse_kallsyms(image: &[u8]) -> Result<Kallsyms> {
    let table = find_token_table(image)
        .context("no kallsyms token table found (the kernel may be built without kallsyms)")?;
    let names = find_names(image, &table)
        .context("the kallsyms name table was not found in front of the token table")?;
    let count = names.count;
    let before = names
        .start
        .checked_sub(8)
        .and_then(|base_at| {
            let offsets_at = base_at.checked_sub(align8(count * 4))?;
            Some((offsets_at, base_at))
        })
        .and_then(|(offsets_at, base_at)| {
            let (order, offsets) = offsets_order(image, offsets_at, count)?;
            Some((order, offsets, read_u64(image, base_at)?))
        });
    let after = {
        let offsets_at = table.index + TOKEN_COUNT * 2;
        let base_at = align8(offsets_at + count * 4);
        offsets_order(image, offsets_at, count)
            .and_then(|(order, offsets)| Some((order, offsets, read_u64(image, base_at)?)))
    };
    let (placement, order, offsets, relative_base) = match (before, after) {
        (Some((a, offsets, base)), Some((b, ..))) if a >= b => {
            (OffsetsPlacement::BeforeNames, a, offsets, base)
        }
        (_, Some((order, offsets, base))) => (OffsetsPlacement::AfterTokens, order, offsets, base),
        (Some((order, offsets, base)), None) => {
            (OffsetsPlacement::BeforeNames, order, offsets, base)
        }
        (None, None) => bail!("the kallsyms address table is outside the image"),
    };
    if order < MIN_OFFSET_ORDER {
        bail!("the kallsyms address table is not ordered (layout not recognised)");
    }
    let mut symbols = Vec::with_capacity(count);
    for ((kind, name), offset) in names.symbols.iter().zip(&offsets) {
        let address = if *offset >= 0 {
            relative_base.wrapping_add(*offset as u64)
        } else {
            relative_base
                .wrapping_sub(1)
                .wrapping_sub(i64::from(*offset) as u64)
        };
        symbols.push(KernelSymbol {
            address,
            kind: char::from(*kind),
            name: String::from_utf8_lossy(name).into_owned(),
        });
    }
    let text = symbols
        .iter()
        .find(|symbol| symbol.name == SYM_TEXT)
        .map_or(relative_base, |symbol| symbol.address);
    Ok(Kallsyms {
        text,
        relative_base,
        offsets: placement,
        seqs_of_names: names.seqs_of_names,
        symbols,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StockExport {
    pub name: String,
    pub crc: String,
    pub gpl: bool,
    pub namespace: String,
    pub address: u64,
}

pub fn read_exports(image: &[u8], kallsyms: &Kallsyms) -> Result<Vec<StockExport>> {
    let mut addresses: HashMap<&str, u64> = HashMap::new();
    for symbol in &kallsyms.symbols {
        addresses.entry(&symbol.name).or_insert(symbol.address);
    }
    let file_offset = |name: &str| -> Option<usize> {
        let address = *addresses.get(name)?;
        usize::try_from(address.checked_sub(kallsyms.text)?).ok()
    };
    let mut exports = Vec::new();
    let mut found = false;
    for (start, stop, crcs, gpl) in [
        (SYM_KSYMTAB, SYM_KSYMTAB_END, SYM_KCRCTAB, false),
        (SYM_KSYMTAB_GPL, SYM_KSYMTAB_GPL_END, SYM_KCRCTAB_GPL, true),
    ] {
        let (Some(first), Some(last), Some(crc_first)) =
            (file_offset(start), file_offset(stop), file_offset(crcs))
        else {
            continue;
        };
        found = true;
        let span = last
            .checked_sub(first)
            .context("the export table ends before it starts")?;
        if span % KSYMTAB_ENTRY_SIZE != 0 {
            bail!("the size of {start} is not a multiple of {KSYMTAB_ENTRY_SIZE} bytes");
        }
        for i in 0..span / KSYMTAB_ENTRY_SIZE {
            let entry = first + i * KSYMTAB_ENTRY_SIZE;
            let field = |delta: usize| -> Result<usize> {
                let relative = read_i32(image, entry + delta)
                    .with_context(|| format!("{start} is outside the image"))?;
                (entry + delta)
                    .checked_add_signed(relative as isize)
                    .with_context(|| format!("{start} has an invalid offset"))
            };
            let value = read_i32(image, entry).context("export table is outside the image")?;
            let name = c_string(image, field(4)?).context("export name is not terminated")?;
            let namespace =
                c_string(image, field(8)?).context("export namespace is not terminated")?;
            let crc =
                read_u32(image, crc_first + i * 4).context("CRC table is outside the image")?;
            exports.push(StockExport {
                name: String::from_utf8_lossy(name).into_owned(),
                crc: format!("0x{crc:08x}"),
                gpl,
                namespace: String::from_utf8_lossy(namespace).into_owned(),
                address: (kallsyms.text + entry as u64).wrapping_add(value as i64 as u64),
            });
        }
    }
    if !found {
        bail!("kallsyms has no {SYM_KSYMTAB} symbols (not a kernel with exported symbols)");
    }
    exports.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(exports)
}

pub fn banner(image: &[u8]) -> Option<String> {
    let mut from = 0;
    while let Some(found) = find(&image[from..], b"Linux version ") {
        let start = from + found;
        let after = start + "Linux version ".len();
        if image.get(after).is_some_and(u8::is_ascii_digit) {
            let tail = &image[start..image.len().min(start + 1024)];
            let end = tail
                .iter()
                .position(|b| *b == b'\n' || *b == 0)
                .unwrap_or(tail.len());
            return Some(String::from_utf8_lossy(&tail[..end]).into_owned());
        }
        from = after;
    }
    None
}

pub fn extract_config(image: &[u8]) -> Option<String> {
    let start = find(image, IKCFG_START)? + IKCFG_START.len();
    let end = start + find(&image[start..], IKCFG_END)?;
    let (_, plain) = compress::decompress(&image[start..end], compress::DEFAULT_LIMIT).ok()?;
    String::from_utf8(plain).ok()
}

fn is_base62(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}

fn rust_crate_refs(name: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let bytes = name.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'C' && bytes[i + 1] == b's' {
            let mut j = i + 2;
            while j < bytes.len() && is_base62(bytes[j]) {
                j += 1;
            }
            if (1..=24).contains(&(j - i - 2)) && bytes.get(j) == Some(&b'_') {
                let digits = bytes[j + 1..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                let length = name[j + 1..j + 1 + digits].parse::<usize>().unwrap_or(0);
                let from = j + 1 + digits;
                if digits > 0
                    && length > 0
                    && let Some(ident) = name.get(from..from + length)
                    && ident
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    found.push((i..j, ident));
                    i = from + length;
                    continue;
                }
            }
        }
        i += 1;
    }
    found
}

pub fn strip_rust_hashes(name: &str) -> String {
    if !name.starts_with("_R") {
        return name.to_string();
    }
    let mut stripped = String::with_capacity(name.len());
    let mut at = 0;
    for (range, _) in rust_crate_refs(name) {
        stripped.push_str(&name[at..range.start]);
        at = range.end;
    }
    stripped.push_str(&name[at..]);
    stripped
}

pub fn rust_crate_hashes<'a>(
    names: impl Iterator<Item = &'a str>,
) -> BTreeMap<String, Vec<String>> {
    let mut seen: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for name in names.filter(|name| name.starts_with("_R")) {
        for (range, ident) in rust_crate_refs(name) {
            *seen
                .entry(ident.to_string())
                .or_default()
                .entry(name[range].to_string())
                .or_default() += 1;
        }
    }
    seen.into_iter()
        .filter_map(|(krate, hashes)| {
            let total: usize = hashes.values().sum();
            if total < MIN_RUST_CRATE_SYMBOLS {
                return None;
            }
            let mut ranked: Vec<(String, usize)> = hashes.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            Some((krate, ranked.into_iter().map(|(hash, _)| hash).collect()))
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct KernelInfo {
    pub image_size: usize,
    pub arm64_image: bool,
    pub banner: Option<String>,
    pub release: Option<String>,
    pub kmi: Option<Kmi>,
    pub config: Option<BTreeMap<String, Option<String>>>,
    pub kallsyms: Option<Kallsyms>,
    pub exports: Vec<StockExport>,
    pub rust_crates: BTreeMap<String, Vec<String>>,
    pub warnings: Vec<String>,
}

pub fn inspect(image: &[u8]) -> KernelInfo {
    let mut warnings = Vec::new();
    let banner_text = banner(image);
    let release = bootimg::kernel_release(image);
    let config = extract_config(image).map(|text| kconfig::parse_config(&text));
    if config.is_none() {
        warnings.push("no embedded configuration (IKCONFIG) found".to_string());
    }
    let kallsyms = match parse_kallsyms(image) {
        Ok(kallsyms) => Some(kallsyms),
        Err(err) => {
            warnings.push(format!("kallsyms: {err:#}"));
            None
        }
    };
    let exports = match kallsyms.as_ref().map(|k| read_exports(image, k)) {
        Some(Ok(exports)) => exports,
        Some(Err(err)) => {
            warnings.push(format!("exported symbols: {err:#}"));
            Vec::new()
        }
        None => Vec::new(),
    };
    let rust_crates = rust_crate_hashes(
        kallsyms
            .iter()
            .flat_map(|k| k.symbols.iter().map(|s| s.name.as_str()))
            .chain(exports.iter().map(|e| e.name.as_str())),
    );
    KernelInfo {
        image_size: image.len(),
        arm64_image: image.get(56..60) == Some(b"ARM\x64"),
        kmi: release.as_deref().and_then(Kmi::from_release),
        release,
        banner: banner_text,
        config,
        kallsyms,
        exports,
        rust_crates,
        warnings,
    }
}

pub struct OurKernel {
    pub release: Option<String>,
    pub config: Option<BTreeMap<String, Option<String>>>,
    pub exports: BTreeMap<String, Export>,
    pub symbols: Vec<(char, String)>,
}

pub fn parse_system_map(text: &str) -> Vec<(char, String)> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let kind = fields.nth(1)?.chars().next()?;
            Some((kind, fields.next()?.to_string()))
        })
        .collect()
}

pub fn load_our_kernel(dist: &Path) -> Result<OurKernel> {
    let image = fs::read(dist.join("Image"))
        .with_context(|| format!("cannot read {}", dist.join("Image").display()))?;
    let symvers = kmi::find_symvers(dist)
        .with_context(|| format!("no vmlinux.symvers in {}", dist.display()))?;
    let exports = kmi::parse_symvers(
        &fs::read_to_string(&symvers)
            .with_context(|| format!("cannot read {}", symvers.display()))?,
    )
    .into_iter()
    .filter(|(_, export)| export.module == "vmlinux")
    .collect();
    let map_path = dist.join("System.map");
    let symbols = parse_system_map(
        &fs::read_to_string(&map_path)
            .with_context(|| format!("cannot read {}", map_path.display()))?,
    );
    let config = match kmi::read_optional(&dist.join(".config"))? {
        Some(text) => Some(kconfig::parse_config(&text)),
        None => extract_config(&image).map(|text| kconfig::parse_config(&text)),
    };
    Ok(OurKernel {
        release: bootimg::kernel_release(&image),
        config,
        exports,
        symbols,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigDifference {
    pub name: String,
    pub stock: Option<String>,
    pub ours: Option<String>,
    pub absent_in_ours: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrcDifference {
    pub name: String,
    pub stock: String,
    pub ours: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub stock_release: Option<String>,
    pub our_release: Option<String>,
    pub config_only_stock: Vec<ConfigDifference>,
    pub config_differs: Vec<ConfigDifference>,
    pub config_only_ours: Vec<ConfigDifference>,
    pub extra_exports: Vec<StockExport>,
    pub missing_exports: Vec<String>,
    pub crc_differs: Vec<CrcDifference>,
    pub extra_functions: Vec<String>,
    pub missing_function_count: usize,
    pub rust_crates_stock: BTreeMap<String, Vec<String>>,
}

fn is_function(kind: char) -> bool {
    matches!(kind, 'T' | 't' | 'W' | 'w')
}

pub fn normalize_function(name: &str) -> Option<String> {
    if IGNORED_FUNCTION_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix))
        || IGNORED_FUNCTION_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return None;
    }
    let cut = COMPILER_SUFFIXES
        .iter()
        .filter_map(|marker| name.find(marker))
        .min();
    let name = cut.map_or(name, |at| &name[..at]);
    Some(strip_rust_hashes(name))
}

pub fn compare(stock: &KernelInfo, ours: &OurKernel) -> Comparison {
    let mut config_only_stock = Vec::new();
    let mut config_differs = Vec::new();
    let mut config_only_ours = Vec::new();
    if let (Some(stock_config), Some(our_config)) = (&stock.config, &ours.config) {
        for (name, stock_value) in stock_config {
            let found = our_config.get(name);
            let entry = |ours_value: Option<String>| ConfigDifference {
                name: name.clone(),
                stock: stock_value.clone(),
                ours: ours_value,
                absent_in_ours: found.is_none(),
            };
            match (stock_value, found) {
                (Some(_), None) => config_only_stock.push(entry(None)),
                (Some(_), Some(None)) => config_only_stock.push(entry(None)),
                (Some(a), Some(Some(b))) if a != b => config_differs.push(entry(Some(b.clone()))),
                (None, Some(Some(b))) => config_only_ours.push(entry(Some(b.clone()))),
                _ => {}
            }
        }
        for (name, value) in our_config {
            if let Some(value) = value
                && !stock_config.contains_key(name)
            {
                config_only_ours.push(ConfigDifference {
                    name: name.clone(),
                    stock: None,
                    ours: Some(value.clone()),
                    absent_in_ours: false,
                });
            }
        }
        config_only_ours.sort_by(|a, b| a.name.cmp(&b.name));
    }
    let mut extra_exports = Vec::new();
    let mut crc_differs = Vec::new();
    let our_by_key: BTreeMap<String, (&String, &Export)> = ours
        .exports
        .iter()
        .map(|(name, export)| (strip_rust_hashes(name), (name, export)))
        .collect();
    let mut stock_keys = BTreeSet::new();
    for export in &stock.exports {
        let key = strip_rust_hashes(&export.name);
        match our_by_key.get(&key) {
            None => extra_exports.push(export.clone()),
            Some((_, our)) if our.crc != export.crc => crc_differs.push(CrcDifference {
                name: export.name.clone(),
                stock: export.crc.clone(),
                ours: our.crc.clone(),
            }),
            Some(_) => {}
        }
        stock_keys.insert(key);
    }
    let missing_exports = our_by_key
        .iter()
        .filter(|(key, _)| !stock_keys.contains(*key))
        .map(|(_, (name, _))| (*name).clone())
        .collect();
    let normalized = |symbols: &mut dyn Iterator<Item = &str>| -> BTreeSet<String> {
        symbols.filter_map(normalize_function).collect()
    };
    let our_all = normalized(&mut ours.symbols.iter().map(|(_, name)| name.as_str()));
    let our_functions = normalized(
        &mut ours
            .symbols
            .iter()
            .filter(|(kind, _)| is_function(*kind))
            .map(|(_, name)| name.as_str()),
    );
    let (stock_all, stock_functions) = match &stock.kallsyms {
        Some(kallsyms) => (
            normalized(&mut kallsyms.symbols.iter().map(|s| s.name.as_str())),
            normalized(
                &mut kallsyms
                    .symbols
                    .iter()
                    .filter(|s| is_function(s.kind))
                    .map(|s| s.name.as_str()),
            ),
        ),
        None => (BTreeSet::new(), BTreeSet::new()),
    };
    let extra_functions: Vec<String> = stock_functions.difference(&our_all).cloned().collect();
    let missing_function_count = if stock_all.is_empty() {
        0
    } else {
        our_functions.difference(&stock_all).count()
    };
    Comparison {
        stock_release: stock.release.clone(),
        our_release: ours.release.clone(),
        config_only_stock,
        config_differs,
        config_only_ours,
        extra_exports,
        missing_exports,
        crc_differs,
        extra_functions,
        missing_function_count,
        rust_crates_stock: stock.rust_crates.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0xffff_ffc0_0800_0000;

    const EXPORTS: &[(&str, u32, bool, &str)] = &[
        ("printk", 0x1111_1111, false, ""),
        ("kmalloc_caches", 0x46a9_47ef, false, ""),
        ("zeta_gpl", 0x2222_2222, true, "NS_TEST"),
        ("alpha_gpl", 0xffff_0000, true, ""),
        ("_RNvCsabc123_6kernel3foo", 0x3333_3333, true, ""),
    ];

    struct Layout {
        new_style: bool,
        seqs: bool,
    }

    fn tokens() -> Vec<Vec<u8>> {
        (0..256usize)
            .map(|i| match i {
                0 => Vec::new(),
                0x80 => b"__".to_vec(),
                0x81 => b"fill".to_vec(),
                _ => vec![i as u8],
            })
            .collect()
    }

    fn encode(text: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < text.len() {
            if text[at..].starts_with(b"__") {
                out.push(0x80);
                at += 2;
            } else if text[at..].starts_with(b"fill") {
                out.push(0x81);
                at += 4;
            } else {
                out.push(text[at]);
                at += 1;
            }
        }
        out
    }

    fn pad8(image: &mut Vec<u8>) {
        while !image.len().is_multiple_of(8) {
            image.push(0);
        }
    }

    fn put_u32(image: &mut Vec<u8>, value: u32) {
        image.extend(value.to_le_bytes());
    }

    fn synth(layout: &Layout) -> (Vec<u8>, Vec<KernelSymbol>) {
        let mut image = vec![0u8; 64];
        image[56..60].copy_from_slice(b"ARM\x64");
        image.extend(b"Linux version 6.1.99-android14-11-synth (user@host) #1 SMP\n\0");
        image.extend(b"IKCFG_ST");
        image.extend(crate::image::compress::gzip(
            b"CONFIG_A=y\n# CONFIG_B is not set\nCONFIG_C=\"x\"\n",
        ));
        image.extend(b"IKCFG_ED");
        pad8(&mut image);
        let mut name_at = HashMap::new();
        for (name, _, _, ns) in EXPORTS {
            for text in [*name, *ns] {
                if !name_at.contains_key(text) {
                    name_at.insert(text, image.len());
                    image.extend(text.as_bytes());
                    image.push(0);
                }
            }
        }
        pad8(&mut image);
        let sorted = |gpl: bool| EXPORTS.iter().filter(move |e| e.2 == gpl);
        let ksymtab = image.len();
        let mut entry = ksymtab;
        let mut gpl_start = 0;
        for gpl in [false, true] {
            if gpl {
                gpl_start = entry;
            }
            for (name, _, _, ns) in sorted(gpl) {
                let value = 0x1000i32;
                let name_off = name_at[name] as i64 - (entry as i64 + 4);
                let ns_off = name_at[ns] as i64 - (entry as i64 + 8);
                image.extend(value.to_le_bytes());
                image.extend((name_off as i32).to_le_bytes());
                image.extend((ns_off as i32).to_le_bytes());
                entry += 12;
            }
        }
        let ksymtab_end = image.len();
        let kcrctab = image.len();
        let mut gpl_crc = 0;
        for gpl in [false, true] {
            if gpl {
                gpl_crc = image.len();
            }
            for (_, crc, _, _) in sorted(gpl) {
                put_u32(&mut image, *crc);
            }
        }
        pad8(&mut image);
        let at = |offset: usize| BASE + offset as u64;
        let mut symbols = vec![
            ("_text", 'T', 0),
            ("__start___ksymtab", 'R', ksymtab),
            ("__stop___ksymtab", 'R', gpl_start),
            ("__start___ksymtab_gpl", 'R', gpl_start),
            ("__stop___ksymtab_gpl", 'R', ksymtab_end),
            ("__start___kcrctab", 'R', kcrctab),
            ("__start___kcrctab_gpl", 'R', gpl_crc),
            ("_RNvCsabc123_6kernel3foo", 't', 0x40),
            ("_RNvNtCsabc123_6kernel3bar3baz", 't', 0x50),
            ("do__thing.llvm.12345", 't', 0x60),
        ]
        .into_iter()
        .map(|(name, kind, offset)| (at(offset), kind, name.to_string()))
        .collect::<Vec<_>>();
        for i in 0..600u64 {
            symbols.push((BASE + 0x1000 + i * 16, 't', format!("fill__{i}")));
        }
        symbols.sort_by_key(|s| s.0);
        let expected: Vec<KernelSymbol> = symbols
            .iter()
            .map(|(address, kind, name)| KernelSymbol {
                address: *address,
                kind: *kind,
                name: name.clone(),
            })
            .collect();
        let count = expected.len();
        let mut names = Vec::new();
        let mut marks = Vec::new();
        for (i, symbol) in expected.iter().enumerate() {
            if i % 256 == 0 {
                marks.push(names.len() as u32);
            }
            let mut text = vec![symbol.kind as u8];
            text.extend(symbol.name.as_bytes());
            let encoded = encode(&text);
            if encoded.len() <= 0x7f {
                names.push(encoded.len() as u8);
            } else {
                names.push((encoded.len() & 0x7f) as u8 | 0x80);
                names.push((encoded.len() >> 7) as u8);
            }
            names.extend(encoded);
        }
        let offsets: Vec<i32> = expected.iter().map(|s| (s.address - BASE) as i32).collect();
        let write_offsets = |image: &mut Vec<u8>| {
            pad8(image);
            for offset in &offsets {
                image.extend(offset.to_le_bytes());
            }
            pad8(image);
            image.extend(BASE.to_le_bytes());
        };
        if !layout.new_style {
            write_offsets(&mut image);
        }
        put_u32(&mut image, count as u32);
        put_u32(&mut image, 0);
        image.extend(&names);
        pad8(&mut image);
        for mark in &marks {
            put_u32(&mut image, *mark);
        }
        pad8(&mut image);
        if layout.seqs {
            for i in 0..count {
                image.extend([(i >> 16) as u8, (i >> 8) as u8, i as u8]);
            }
            pad8(&mut image);
        }
        let mut index = Vec::new();
        for token in tokens() {
            index.push(image.len() as u16);
            image.extend(token);
            image.push(0);
        }
        let table_start = index[0] as usize;
        pad8(&mut image);
        for entry in index {
            image.extend((entry - table_start as u16).to_le_bytes());
        }
        if layout.new_style {
            write_offsets(&mut image);
        }
        (image, expected)
    }

    #[test]
    fn index_values_of_the_synthetic_image_are_relative() {
        let (image, _) = synth(&Layout {
            new_style: true,
            seqs: false,
        });
        assert!(find_token_table(&image).is_some());
    }

    #[test]
    fn both_kallsyms_layouts_decode_to_the_same_symbols() {
        for (new_style, seqs) in [(true, false), (false, true), (false, false)] {
            let (image, expected) = synth(&Layout { new_style, seqs });
            let kallsyms = parse_kallsyms(&image).unwrap();
            assert_eq!(
                kallsyms.symbols, expected,
                "new_style={new_style} seqs={seqs}"
            );
            assert_eq!(kallsyms.seqs_of_names, seqs);
            assert_eq!(
                kallsyms.offsets,
                if new_style {
                    OffsetsPlacement::AfterTokens
                } else {
                    OffsetsPlacement::BeforeNames
                }
            );
            assert_eq!(kallsyms.text, BASE);
            assert_eq!(kallsyms.relative_base, BASE);
        }
    }

    #[test]
    fn negative_offsets_are_absolute_percpu_symbols() {
        let (mut image, expected) = synth(&Layout {
            new_style: true,
            seqs: false,
        });
        let kallsyms = parse_kallsyms(&image).unwrap();
        assert_eq!(kallsyms.symbols.len(), expected.len());
        let table = find_token_table(&image).unwrap();
        let offsets = table.index + 512;
        image[offsets..offsets + 4].copy_from_slice(&(-1i32).to_le_bytes());
        let patched = parse_kallsyms(&image).unwrap();
        assert_eq!(patched.symbols[0].address, BASE);
    }

    #[test]
    fn exports_are_read_with_crc_gpl_flag_and_namespace() {
        let (image, _) = synth(&Layout {
            new_style: true,
            seqs: false,
        });
        let kallsyms = parse_kallsyms(&image).unwrap();
        let exports = read_exports(&image, &kallsyms).unwrap();
        assert_eq!(exports.len(), EXPORTS.len());
        let find = |name: &str| exports.iter().find(|e| e.name == name).unwrap();
        assert_eq!(find("kmalloc_caches").crc, "0x46a947ef");
        assert!(!find("kmalloc_caches").gpl);
        assert_eq!(find("zeta_gpl").namespace, "NS_TEST");
        assert!(find("zeta_gpl").gpl);
        assert_eq!(find("alpha_gpl").crc, "0xffff0000");
        assert!(find("printk").address > BASE + 0x1000);
    }

    #[test]
    fn inspect_collects_banner_config_and_rust_hashes() {
        let (image, _) = synth(&Layout {
            new_style: false,
            seqs: true,
        });
        let info = inspect(&image);
        assert!(info.warnings.is_empty(), "{:?}", info.warnings);
        assert!(info.arm64_image);
        assert!(
            info.banner
                .as_deref()
                .unwrap()
                .starts_with("Linux version 6.1.99-android14-11-synth")
        );
        assert_eq!(info.kmi.as_ref().unwrap().label(), "android14-6.1:11");
        let config = info.config.unwrap();
        assert_eq!(config["CONFIG_A"].as_deref(), Some("y"));
        assert_eq!(config["CONFIG_B"], None);
        assert_eq!(config["CONFIG_C"].as_deref(), Some("\"x\""));
        assert_eq!(info.rust_crates["kernel"], ["Csabc123"]);
    }

    #[test]
    fn rust_hashes_are_found_and_stripped() {
        let name = "_RNvMs0_NtNtCsdfZWD8DztAw_6kernel4sync7condvarNtB5_7CondVar10notify_all";
        assert_eq!(
            strip_rust_hashes(name),
            "_RNvMs0_NtNt_6kernel4sync7condvarNtB5_7CondVar10notify_all"
        );
        assert_eq!(strip_rust_hashes("plain_name"), "plain_name");
        let hashes = rust_crate_hashes(
            [
                name,
                "_RNvCsdfZWD8DztAw_6kernel3foo",
                "_RNvNtCs3o2tGsuHyou_4core3fmt5write",
                "_RINvNtCs3o2tGsuHyou_4core3ptr13drop_in_placeNtCsdfZWD8DztAw_6kernel3FooEB4_",
            ]
            .into_iter(),
        );
        assert_eq!(hashes["kernel"], ["CsdfZWD8DztAw"]);
        assert_eq!(hashes["core"], ["Cs3o2tGsuHyou"]);
    }

    #[test]
    fn function_names_are_normalized_for_comparison() {
        assert_eq!(normalize_function("foo.llvm.123").as_deref(), Some("foo"));
        assert_eq!(normalize_function("foo.cold").as_deref(), Some("foo"));
        assert_eq!(
            normalize_function("foo.constprop.0").as_deref(),
            Some("foo")
        );
        assert_eq!(normalize_function("foo.cfi_jt"), None);
        assert_eq!(
            normalize_function("__CortexA53843419_FFFFFFC080347008"),
            None
        );
    }

    #[test]
    fn comparison_lists_vendor_additions() {
        let (image, _) = synth(&Layout {
            new_style: true,
            seqs: false,
        });
        let stock = inspect(&image);
        let mut ours = OurKernel {
            release: None,
            config: Some(kconfig::parse_config(
                "CONFIG_A=m\n# CONFIG_B is not set\nCONFIG_D=y\nCONFIG_E=y\n",
            )),
            exports: kmi::parse_symvers(
                "0x11111111\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n0x00000001\tkmalloc_caches\tvmlinux\tEXPORT_SYMBOL\t\n0x00000002\tonly_ours\tvmlinux\tEXPORT_SYMBOL\t\n",
            ),
            symbols: parse_system_map("0000000000000000 T _text\n0000000000000010 t do__thing\n"),
        };
        ours.exports.get_mut("printk").unwrap().module = "vmlinux".to_string();
        let result = compare(&stock, &ours);
        let names = |list: &[ConfigDifference]| -> Vec<String> {
            list.iter().map(|d| d.name.clone()).collect()
        };
        assert_eq!(names(&result.config_only_stock), ["CONFIG_C"]);
        assert!(result.config_only_stock[0].absent_in_ours);
        assert_eq!(names(&result.config_differs), ["CONFIG_A"]);
        assert_eq!(names(&result.config_only_ours), ["CONFIG_D", "CONFIG_E"]);
        let extra: Vec<&str> = result
            .extra_exports
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert!(extra.contains(&"zeta_gpl") && !extra.contains(&"printk"));
        assert_eq!(result.crc_differs.len(), 1);
        assert_eq!(result.crc_differs[0].name, "kmalloc_caches");
        assert_eq!(result.missing_exports, ["only_ours"]);
        assert!(result.extra_functions.iter().any(|n| n == "fill__0"));
        assert!(!result.extra_functions.iter().any(|n| n == "do__thing"));
        assert!(
            result
                .extra_functions
                .iter()
                .any(|n| n == "_RNv_6kernel3foo")
        );
    }

    #[test]
    fn boot_images_and_raw_images_load() {
        let (image, _) = synth(&Layout {
            new_style: true,
            seqs: false,
        });
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/kernelinfo");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let boot = dir.join("boot.img");
        fs::write(
            &boot,
            bootimg::synth::boot_v4(&crate::image::compress::gzip(&image)),
        )
        .unwrap();
        let loaded = load_kernel(&boot).unwrap();
        assert_eq!(loaded.header_version, Some(4));
        assert_eq!(loaded.compression, Compression::Gzip);
        assert_eq!(loaded.image, image);
        let raw = dir.join("Image");
        fs::write(&raw, &image).unwrap();
        let loaded = load_kernel(&raw).unwrap();
        assert_eq!(loaded.header_version, None);
        assert_eq!(loaded.image, image);
        let reference = crate::device::verify::load_stock(&boot).unwrap();
        assert_eq!(reference.kind, "stock");
        assert_eq!(reference.exports.len(), EXPORTS.len());
        assert_eq!(reference.exports["kmalloc_caches"].crc, "0x46a947ef");
        assert_eq!(reference.exports["zeta_gpl"].kind, "EXPORT_SYMBOL_GPL");
        assert_eq!(reference.kmi.unwrap().label(), "android14-6.1:11");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unrecognised_data_reports_warnings() {
        let info = inspect(&vec![0x5au8; 4096]);
        assert!(info.kallsyms.is_none());
        assert!(info.exports.is_empty());
        assert!(info.warnings.iter().any(|w| w.starts_with("kallsyms:")));
        assert!(info.config.is_none());
    }
}
