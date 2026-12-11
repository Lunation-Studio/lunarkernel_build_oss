// SPDX-License-Identifier: Apache-2.0
//! Function-by-function comparison of two arm64 ET_REL modules.
//!
//! Built for checking a rebuilt vendor module against the stock binary when
//! both come from the same compiler: functions that the source changes did
//! not touch should match instruction for instruction once the fields that
//! the linker fills in are masked. Each instruction is reduced to a token:
//!
//! * with a relocation: the word with the relocated immediate masked, plus
//!   the relocation type and its target (symbol name; for section symbols the
//!   section name and, for string sections, the string itself; for text
//!   sections the function containing the target);
//! * a PC-relative branch without a relocation that leaves the function: the
//!   word with the displacement masked, plus the name of the target function;
//! * anything else: the word itself.
//!
//! Functions are paired by name (`.llvm.<n>` suffixes removed); duplicate
//! local names are paired in section order. The result is evidence, not a
//! proof: equal tokens mean equal code up to symbol addresses, and different
//! tokens may still be equivalent code laid out differently.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use object::elf;
use object::{
    Architecture, Object, ObjectKind, ObjectSection, ObjectSymbol, RelocationFlags,
    RelocationTarget, SectionFlags, SymbolKind,
};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Token {
    Word(u32),
    Reloc {
        word: u32,
        r_type: u32,
        target: String,
    },
    Branch {
        word: u32,
        target: String,
    },
    /// Trailing bytes of a function whose size is not a multiple of 4.
    Tail(Vec<u8>),
}

#[derive(Debug)]
struct Func {
    name: String,
    section: String,
    offset: u64,
    size: u64,
    tokens: Vec<Token>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FunctionStatus {
    Identical,
    Differs,
    MissingInOurs,
    OnlyInOurs,
}

#[derive(Debug, Serialize)]
pub struct FunctionDiff {
    pub name: String,
    pub status: FunctionStatus,
    pub stock_section: Option<String>,
    pub stock_offset: Option<u64>,
    pub stock_size: Option<u64>,
    pub ours_section: Option<String>,
    pub ours_size: Option<u64>,
    /// Instructions of the stock function that are not in the longest common
    /// subsequence with ours (0 when identical).
    pub stock_unmatched: Option<usize>,
    pub ours_unmatched: Option<usize>,
    /// Byte offset of the first differing instruction.
    pub first_difference: Option<u64>,
    /// The unmatched counts are an upper bound (sequences too long for the exact LCS).
    pub approximate: bool,
}

#[derive(Debug, Serialize)]
pub struct FunctionSummary {
    pub stock_functions: usize,
    pub identical: usize,
    pub differs: usize,
    pub missing_in_ours: usize,
    pub only_in_ours: usize,
    pub stock_bytes: u64,
    pub identical_stock_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct FunctionReport {
    pub schema_version: u32,
    pub ours: String,
    pub stock: String,
    pub summary: FunctionSummary,
    pub functions: Vec<FunctionDiff>,
    pub notes: Vec<String>,
}

fn base_name(name: &str) -> &str {
    match name.find(".llvm.") {
        Some(i) => &name[..i],
        None => name,
    }
}

/// Mask the immediate that a relocation of this type fills in.
fn reloc_mask(r_type: u32) -> u32 {
    match r_type {
        elf::R_AARCH64_CALL26 | elf::R_AARCH64_JUMP26 => 0xfc00_0000,
        elf::R_AARCH64_ADR_PREL_PG_HI21
        | elf::R_AARCH64_ADR_PREL_PG_HI21_NC
        | elf::R_AARCH64_ADR_PREL_LO21
        | elf::R_AARCH64_ADR_GOT_PAGE => !0x60ff_ffe0,
        elf::R_AARCH64_ADD_ABS_LO12_NC
        | elf::R_AARCH64_LDST8_ABS_LO12_NC
        | elf::R_AARCH64_LDST16_ABS_LO12_NC
        | elf::R_AARCH64_LDST32_ABS_LO12_NC
        | elf::R_AARCH64_LDST64_ABS_LO12_NC
        | elf::R_AARCH64_LDST128_ABS_LO12_NC
        | elf::R_AARCH64_LD64_GOT_LO12_NC => !0x003f_fc00,
        elf::R_AARCH64_CONDBR19 | elf::R_AARCH64_LD_PREL_LO19 => !0x00ff_ffe0,
        elf::R_AARCH64_TSTBR14 => !0x0007_ffe0,
        elf::R_AARCH64_MOVW_UABS_G0
        | elf::R_AARCH64_MOVW_UABS_G0_NC
        | elf::R_AARCH64_MOVW_UABS_G1
        | elf::R_AARCH64_MOVW_UABS_G1_NC
        | elf::R_AARCH64_MOVW_UABS_G2
        | elf::R_AARCH64_MOVW_UABS_G2_NC
        | elf::R_AARCH64_MOVW_UABS_G3
        | elf::R_AARCH64_MOVW_SABS_G0
        | elf::R_AARCH64_MOVW_SABS_G1
        | elf::R_AARCH64_MOVW_SABS_G2
        | elf::R_AARCH64_MOVW_PREL_G0
        | elf::R_AARCH64_MOVW_PREL_G0_NC
        | elf::R_AARCH64_MOVW_PREL_G1
        | elf::R_AARCH64_MOVW_PREL_G1_NC
        | elf::R_AARCH64_MOVW_PREL_G2
        | elf::R_AARCH64_MOVW_PREL_G2_NC
        | elf::R_AARCH64_MOVW_PREL_G3 => !0x001f_ffe0,
        // Unknown types (and data relocations, whose RELA field is the
        // addend-free placeholder): compare the whole word.
        _ => !0,
    }
}

/// PC-relative branch displacement in bytes and the mask that removes it.
fn branch(word: u32) -> Option<(i64, u32)> {
    let sext = |v: u32, bits: u32| -> i64 { ((v << (32 - bits)) as i32 >> (32 - bits)) as i64 };
    if word & 0x7c00_0000 == 0x1400_0000 {
        // B / BL
        return Some((sext(word & 0x03ff_ffff, 26) * 4, 0xfc00_0000));
    }
    if word & 0xff00_0010 == 0x5400_0000 || word & 0x7e00_0000 == 0x3400_0000 {
        // B.cond / CBZ / CBNZ
        return Some((sext((word >> 5) & 0x7_ffff, 19) * 4, !0x00ff_ffe0));
    }
    if word & 0x7e00_0000 == 0x3600_0000 {
        // TBZ / TBNZ
        return Some((sext((word >> 5) & 0x3fff, 14) * 4, !0x0007_ffe0));
    }
    None
}

/// (size, name, symbol index) of a function symbol.
type FunctionSymbol = (u64, String, usize);

struct Section {
    name: String,
    strings: bool,
    text: bool,
    data: Vec<u8>,
    /// Primary functions: (start, end, identity), sorted by start.
    functions: Vec<(u64, u64, String)>,
    /// Data objects: (start, end, name), sorted by start.
    objects: Vec<(u64, u64, String)>,
    /// Mapping symbols: offset -> true for `$d` (literal data), false for `$x`.
    mapping: BTreeMap<u64, bool>,
}

fn containing(list: &[(u64, u64, String)], offset: u64) -> Option<(&str, u64)> {
    list.iter()
        .rev()
        .find(|(start, end, _)| *start <= offset && offset < *end)
        .map(|(start, _, name)| (name.as_str(), offset - start))
}

fn with_offset(name: &str, offset: u64) -> String {
    if offset == 0 {
        name.to_string()
    } else {
        format!("{name}+{offset:#x}")
    }
}

/// The NUL-terminated string at `offset`, in full and lossless (hex when not UTF-8).
fn c_string(data: &[u8], offset: usize) -> String {
    let tail = data.get(offset..).unwrap_or(&[]);
    let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
    let bytes = &tail[..end];
    match std::str::from_utf8(bytes) {
        Ok(text) => format!("{text:?}"),
        Err(_) => bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(),
    }
}

fn is_data(section: &Section, offset: u64) -> bool {
    section
        .mapping
        .range(..=offset)
        .next_back()
        .is_some_and(|(_, data)| *data)
}

fn read(path: &Path) -> Result<Vec<Func>> {
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let file = object::File::parse(&*data).context("not a readable ELF object")?;
    if file.architecture() != Architecture::Aarch64 || file.kind() != ObjectKind::Relocatable {
        bail!("{}: expected an arm64 ET_REL module", path.display());
    }
    let mut sections: BTreeMap<usize, Section> = BTreeMap::new();
    for section in file.sections() {
        let flags = match section.flags() {
            SectionFlags::Elf { sh_flags } => sh_flags,
            _ => 0,
        };
        let strings = flags & u64::from(elf::SHF_STRINGS) != 0;
        let text = flags & u64::from(elf::SHF_EXECINSTR) != 0;
        sections.insert(
            section.index().0,
            Section {
                name: section.name().unwrap_or("").to_string(),
                strings,
                text,
                data: if strings || text {
                    section.data().unwrap_or(&[]).to_vec()
                } else {
                    Vec::new()
                },
                functions: Vec::new(),
                objects: Vec::new(),
                mapping: BTreeMap::new(),
            },
        );
    }
    // Function symbols per section; aliases (same start) collapse to the
    // one with the largest size, ties broken by name.
    let mut raw: BTreeMap<(usize, u64), Vec<FunctionSymbol>> = BTreeMap::new();
    for symbol in file.symbols() {
        let (Ok(name), Some(index)) = (symbol.name(), symbol.section_index()) else {
            continue;
        };
        let Some(section) = sections.get_mut(&index.0) else {
            continue;
        };
        if name.starts_with("$d") || name.starts_with("$x") {
            section
                .mapping
                .insert(symbol.address(), name.starts_with("$d"));
            continue;
        }
        if symbol.is_undefined() || name.is_empty() {
            continue;
        }
        match symbol.kind() {
            SymbolKind::Text => raw.entry((index.0, symbol.address())).or_default().push((
                symbol.size(),
                name.to_string(),
                symbol.index().0,
            )),
            SymbolKind::Data if symbol.size() != 0 => section.objects.push((
                symbol.address(),
                symbol.address() + symbol.size(),
                name.to_string(),
            )),
            _ => {}
        }
    }
    // Identity: base name, plus #k (k = 1..) when the object defines the
    // name more than once; ordinals follow section index and offset.
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for list in raw.values() {
        let primary = list
            .iter()
            .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
            .expect("non-empty");
        *counts.entry(base_name(&primary.1).to_string()).or_default() += 1;
    }
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut identity_of: BTreeMap<usize, String> = BTreeMap::new();
    for ((section_index, start), list) in &raw {
        let primary = list
            .iter()
            .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
            .expect("non-empty");
        let base = base_name(&primary.1).to_string();
        let n = seen.entry(base.clone()).or_default();
        *n += 1;
        let identity = if counts[&base] > 1 {
            format!("{base}#{n}")
        } else {
            base
        };
        for (_, _, sym) in list {
            identity_of.insert(*sym, identity.clone());
        }
        let section = sections.get_mut(section_index).expect("section");
        section
            .functions
            .push((*start, *start + primary.0, identity));
    }
    for section in sections.values_mut() {
        section.functions.sort();
        section.objects.sort();
        // Zero-size functions end at the next distinct start.
        let starts: Vec<u64> = section.functions.iter().map(|f| f.0).collect();
        let len = section.data.len() as u64;
        for (start, end, _) in &mut section.functions {
            if *end == *start {
                *end = starts.iter().copied().find(|s| s > start).unwrap_or(len);
            }
        }
    }
    // Relocation targets, resolved to stable names.
    let mut relocs: BTreeMap<usize, BTreeMap<u64, (u32, String)>> = BTreeMap::new();
    for section in file.sections() {
        if !sections.get(&section.index().0).is_some_and(|s| s.text) {
            continue;
        }
        let entry = relocs.entry(section.index().0).or_default();
        for (offset, relocation) in section.relocations() {
            let RelocationFlags::Elf { r_type } = relocation.flags() else {
                continue;
            };
            let addend = relocation.addend();
            let target = match relocation.target() {
                RelocationTarget::Symbol(index) => {
                    let symbol = file.symbol_by_index(index)?;
                    if symbol.kind() == SymbolKind::Section {
                        let sec = symbol.section_index().and_then(|i| sections.get(&i.0));
                        let at = u64::try_from(addend).ok();
                        match (sec, at) {
                            (Some(s), Some(at)) if s.strings => {
                                format!("{}:{}", s.name, c_string(&s.data, at as usize))
                            }
                            (Some(s), Some(at)) if s.text => containing(&s.functions, at)
                                .map(|(f, d)| with_offset(f, d))
                                .unwrap_or_else(|| format!("{}{addend:+#x}", s.name)),
                            (Some(s), Some(at)) => containing(&s.objects, at)
                                .map(|(o, d)| with_offset(o, d))
                                .unwrap_or_else(|| format!("{}{addend:+#x}", s.name)),
                            (Some(s), None) => format!("{}{addend:+#x}", s.name),
                            (None, _) => format!("?section{addend:+#x}"),
                        }
                    } else {
                        let name = identity_of
                            .get(&index.0)
                            .cloned()
                            .unwrap_or_else(|| base_name(symbol.name().unwrap_or("?")).to_string());
                        if addend == 0 {
                            name
                        } else {
                            format!("{name}{addend:+#x}")
                        }
                    }
                }
                _ => format!("?{addend:+#x}"),
            };
            entry.insert(offset, (r_type, target));
        }
    }
    let mut funcs = Vec::new();
    for (index, section) in &sections {
        if !section.text {
            continue;
        }
        let empty = BTreeMap::new();
        let rel = relocs.get(index).unwrap_or(&empty);
        for (start, end, identity) in &section.functions {
            let bytes = section
                .data
                .get(*start as usize..*end as usize)
                .with_context(|| {
                    format!(
                        "{}: function {identity} extends outside its section",
                        path.display()
                    )
                })?;
            let mut tokens = Vec::new();
            for (i, chunk) in bytes.chunks(4).enumerate() {
                let offset = start + i as u64 * 4;
                let Ok(word) = <[u8; 4]>::try_from(chunk).map(u32::from_le_bytes) else {
                    tokens.push(Token::Tail(chunk.to_vec()));
                    continue;
                };
                let token = if let Some((r_type, target)) = rel.get(&offset) {
                    Token::Reloc {
                        word: word & reloc_mask(*r_type),
                        r_type: *r_type,
                        target: target.clone(),
                    }
                } else if is_data(section, offset) {
                    Token::Word(word)
                } else if let Some((disp, mask)) = branch(word) {
                    let dest = offset as i64 + disp;
                    let outside = dest < *start as i64 || dest >= *end as i64;
                    match u64::try_from(dest)
                        .ok()
                        .filter(|_| outside)
                        .and_then(|d| containing(&section.functions, d))
                    {
                        Some((f, d)) => Token::Branch {
                            word: word & mask,
                            target: with_offset(f, d),
                        },
                        // Inside the function, or a target that does not resolve: compare the raw word.
                        None => Token::Word(word),
                    }
                } else {
                    Token::Word(word)
                };
                tokens.push(token);
            }
            funcs.push(Func {
                name: identity.clone(),
                section: section.name.clone(),
                offset: *start,
                size: end - start,
                tokens,
            });
        }
    }
    Ok(funcs)
}

/// Length of the longest common subsequence (two-row DP).
fn lcs(a: &[Token], b: &[Token]) -> (usize, bool) {
    // Trim the common prefix and suffix first; only the middle needs the DP.
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    if a.len().saturating_mul(b.len()) > 64_000_000 {
        // Too large: positional matches, a lower bound; reported as approximate.
        return (
            prefix + suffix + a.iter().zip(b).filter(|(x, y)| x == y).count(),
            true,
        );
    }
    let mut prev = vec![0u32; b.len() + 1];
    let mut cur = vec![0u32; b.len() + 1];
    for x in a {
        for (j, y) in b.iter().enumerate() {
            cur[j + 1] = if x == y {
                prev[j] + 1
            } else {
                prev[j + 1].max(cur[j])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    (prefix + suffix + prev[b.len()] as usize, false)
}

pub fn compare_functions(ours: &Path, stock: &Path) -> Result<FunctionReport> {
    let ours_funcs = read(ours)?;
    let stock_funcs = read(stock)?;
    let mut ours_by_name: BTreeMap<&str, Vec<&Func>> = BTreeMap::new();
    for f in &ours_funcs {
        ours_by_name.entry(&f.name).or_default().push(f);
    }
    let mut used: BTreeMap<&str, usize> = BTreeMap::new();
    let mut functions = Vec::new();
    let mut summary = FunctionSummary {
        stock_functions: stock_funcs.len(),
        identical: 0,
        differs: 0,
        missing_in_ours: 0,
        only_in_ours: 0,
        stock_bytes: 0,
        identical_stock_bytes: 0,
    };
    for s in &stock_funcs {
        let size = s.size;
        summary.stock_bytes += size;
        let n = used.entry(&s.name).or_default();
        let candidate = ours_by_name.get(s.name.as_str()).and_then(|v| v.get(*n));
        *n += 1;
        let Some(o) = candidate else {
            summary.missing_in_ours += 1;
            functions.push(FunctionDiff {
                name: s.name.clone(),
                status: FunctionStatus::MissingInOurs,
                stock_section: Some(s.section.clone()),
                stock_offset: Some(s.offset),
                stock_size: Some(size),
                ours_section: None,
                ours_size: None,
                stock_unmatched: None,
                ours_unmatched: None,
                first_difference: None,
                approximate: false,
            });
            continue;
        };
        let identical = s.tokens == o.tokens;
        let mut approximate = false;
        let (su, ou, first) = if identical {
            summary.identical += 1;
            summary.identical_stock_bytes += size;
            (0, 0, None)
        } else {
            summary.differs += 1;
            let (common, approx) = lcs(&s.tokens, &o.tokens);
            approximate = approx;
            let first = s
                .tokens
                .iter()
                .zip(&o.tokens)
                .position(|(x, y)| x != y)
                .unwrap_or(s.tokens.len().min(o.tokens.len()));
            (
                s.tokens.len() - common,
                o.tokens.len() - common,
                Some(first as u64 * 4),
            )
        };
        functions.push(FunctionDiff {
            name: s.name.clone(),
            status: if identical {
                FunctionStatus::Identical
            } else {
                FunctionStatus::Differs
            },
            stock_section: Some(s.section.clone()),
            stock_offset: Some(s.offset),
            stock_size: Some(size),
            ours_section: Some(o.section.clone()),
            ours_size: Some(o.size),
            stock_unmatched: Some(su),
            ours_unmatched: Some(ou),
            first_difference: first,
            approximate,
        });
    }
    for (name, list) in &ours_by_name {
        let taken = used.get(name).copied().unwrap_or(0);
        for o in list.iter().skip(taken) {
            summary.only_in_ours += 1;
            functions.push(FunctionDiff {
                name: o.name.clone(),
                status: FunctionStatus::OnlyInOurs,
                stock_section: None,
                stock_offset: None,
                stock_size: None,
                ours_section: Some(o.section.clone()),
                ours_size: Some(o.size),
                stock_unmatched: None,
                ours_unmatched: None,
                first_difference: None,
                approximate: false,
            });
        }
    }
    Ok(FunctionReport {
        schema_version: 1,
        ours: ours.display().to_string(),
        stock: stock.display().to_string(),
        summary,
        functions,
        notes: vec![
            "Identical means equal instructions after masking relocated immediates and out-of-function branch displacements; targets are compared by function identity, data object plus offset, or full string content.".into(),
            "Functions are paired by name with .llvm.<n> suffixes removed; a name defined more than once becomes name#k in section order, in pairing and in branch and relocation targets. Aliases at one address count once.".into(),
            "Literal data inside text ($d mapping symbols) and branches whose target does not resolve to a function are compared as raw words.".into(),
            "Differs is not proof of different behaviour (inlining, block order, register allocation).".into(),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_decoding() {
        // bl +8
        assert_eq!(branch(0x9400_0002), Some((8, 0xfc00_0000)));
        // b -4
        assert_eq!(branch(0x17ff_ffff).map(|b| b.0), Some(-4));
        // b.eq +16
        assert_eq!(branch(0x5400_0080).map(|b| b.0), Some(16));
        // cbz x0, +8
        assert_eq!(branch(0xb400_0040).map(|b| b.0), Some(8));
        // tbz w0, #0, +8
        assert_eq!(branch(0x3600_0040).map(|b| b.0), Some(8));
        // add x0, x0, #1 is not a branch
        assert_eq!(branch(0x9100_0400), None);
    }

    #[test]
    fn llvm_suffix() {
        assert_eq!(base_name("foo.llvm.123456"), "foo");
        assert_eq!(base_name("foo"), "foo");
    }

    #[test]
    fn lcs_counts() {
        let t = |v: &[u32]| v.iter().map(|w| Token::Word(*w)).collect::<Vec<_>>();
        assert_eq!(lcs(&t(&[1, 2, 3, 4]), &t(&[1, 3, 4, 5])), (3, false));
        // Long sequences with one changed element stay exact thanks to
        // prefix/suffix trimming; a shift of the whole sequence is too large
        // for the DP and is reported as approximate.
        let a: Vec<u32> = (0..9000).collect();
        let mut b = a.clone();
        b[4500] = 99_999;
        assert_eq!(lcs(&t(&a), &t(&b)), (8999, false));
        let shifted: Vec<u32> = (1..9001).collect();
        assert!(lcs(&t(&a), &t(&shifted)).1);
    }

    #[test]
    fn unknown_relocations_keep_the_word() {
        assert_eq!(reloc_mask(0xffff), !0);
        // movz x0/x1 with an absolute G0 relocation keep their register field.
        let m = reloc_mask(elf::R_AARCH64_MOVW_SABS_G0);
        assert_ne!(0xd280_0000 & m, 0xd280_0001 & m);
    }

    #[test]
    fn strings_are_lossless() {
        let long_a = [vec![b'a'; 300], b"x\0".to_vec()].concat();
        let long_b = [vec![b'a'; 300], b"y\0".to_vec()].concat();
        assert_ne!(c_string(&long_a, 0), c_string(&long_b, 0));
        assert_ne!(c_string(&[0xff, 0], 0), c_string(&[0xfe, 0], 0));
    }
}
