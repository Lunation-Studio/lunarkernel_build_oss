// SPDX-License-Identifier: Apache-2.0
//! Module parameter declarations for deriving and checking `[params]`.
//! These include the C `module_param` family, `core_param` and `lunar::params!`.

use std::collections::BTreeMap;

use lunar_plugin_api::scan::{ParamDefault, RustCrates, RustParam, RustParams};
use toml::Value;

use crate::build::facts::{FeatureFacts, has_rust};
use crate::build::manifest::legacy::blank_comments;
use crate::build::manifest::literal::{self, Language};
use crate::build::manifest::manifest::ParamType;
use crate::build::manifest::modinfo::mask_literals;
use crate::build::manifest::objects::BuildSpec;
use crate::build::problem::line_of;
use crate::kmi::unsafe_source::tokens;

pub(super) const DESCRIPTION_NUL: &str = "the description may not contain NUL";

/// One parameter a source declares.
#[derive(Debug, Clone, PartialEq)]
pub struct Declared {
    pub name: String,
    /// The type and whether it is an array; `None` for a callback
    /// parameter, whose type the code decides.
    pub kind: Option<(ParamType, bool)>,
    /// The permission, when it is a literal.
    pub perm: Option<i64>,
    /// The permission as written, when it is not a literal (`S_IRUGO |
    /// S_IWUSR`): it cannot be compared.
    pub perm_unread: Option<String>,
    /// The default, when the source gives a plain scalar initializer.
    pub default: Option<Value>,
    /// The literal descriptions the source gives to this name.
    pub descriptions: Vec<String>,
    /// The type as the source writes it.
    pub written: String,
    /// The declaring macro.
    pub by: &'static str,
    pub line: usize,
    pub prefix: Option<String>,
    pub symbol: Option<String>,
    pub conditional: bool,
}

impl Declared {
    /// The declaration of a `params!` entry, as the plugin reports it.
    pub fn from_rust(param: &RustParam) -> Declared {
        Declared {
            name: param.name.clone(),
            kind: param.kind.map(|kind| (kind, param.array)),
            perm: param.perm,
            perm_unread: param.perm_unread.clone(),
            default: param.default.as_ref().map(|default| match default {
                ParamDefault::Bool(value) => Value::Boolean(*value),
                ParamDefault::Integer(value) => Value::Integer(*value),
                ParamDefault::String(value) => Value::String(value.clone()),
            }),
            descriptions: param.descriptions.clone(),
            written: param.written.clone(),
            by: "params",
            line: param.line as usize,
            prefix: param.prefix.clone(),
            symbol: param.symbol.clone(),
            conditional: param.conditional,
        }
    }

    /// The declaration as the plugin reports a `params!` entry
    /// ([`Declared::from_rust`] the other way); an error for one it could
    /// not report.
    pub fn to_rust(&self) -> anyhow::Result<RustParam> {
        let default = match &self.default {
            None => None,
            Some(Value::Boolean(value)) => Some(ParamDefault::Bool(*value)),
            Some(Value::Integer(value)) => Some(ParamDefault::Integer(*value)),
            Some(Value::String(value)) => Some(ParamDefault::String(value.clone())),
            Some(other) => anyhow::bail!(
                "lunar bug: parameter {} has the default {other}, which no params! entry gives",
                self.name
            ),
        };
        anyhow::ensure!(
            self.kind.is_none_or(|(_, array)| !array) || self.default.is_none(),
            "lunar bug: array parameter {} has a default, which no params! entry reports",
            self.name
        );
        Ok(RustParam {
            array: self.kind.is_some_and(|(_, array)| array),
            name: self.name.clone(),
            kind: self.kind.map(|(kind, _)| kind),
            perm: self.perm,
            perm_unread: self.perm_unread.clone(),
            default,
            descriptions: self.descriptions.clone(),
            written: self.written.clone(),
            line: u32::try_from(self.line)?,
            prefix: self.prefix.clone(),
            symbol: self.symbol.clone(),
            conditional: self.conditional,
        })
    }

    pub fn builtin_name(&self) -> Option<String> {
        self.prefix
            .as_ref()
            .map(|prefix| format!("{prefix}.{}", self.name))
    }
}

/// The C macros, with the argument positions of the name, the type and the
/// permission, and whether they declare an array; a `None` type is a
/// callback parameter or a string.
struct CMacro {
    name: &'static str,
    param: usize,
    kind: CKind,
    perm: usize,
    array: bool,
}

enum CKind {
    /// The argument at this position names the type.
    At(usize),
    /// A string buffer.
    String,
    /// The code decides.
    Callback,
}

const C_MACROS: &[CMacro] = &[
    CMacro {
        name: "module_param",
        param: 0,
        kind: CKind::At(1),
        perm: 2,
        array: false,
    },
    CMacro {
        name: "module_param_named",
        param: 0,
        kind: CKind::At(2),
        perm: 3,
        array: false,
    },
    CMacro {
        name: "module_param_cb",
        param: 0,
        kind: CKind::Callback,
        perm: 3,
        array: false,
    },
    CMacro {
        name: "module_param_unsafe",
        param: 0,
        kind: CKind::At(1),
        perm: 2,
        array: false,
    },
    CMacro {
        name: "module_param_named_unsafe",
        param: 0,
        kind: CKind::At(2),
        perm: 3,
        array: false,
    },
    CMacro {
        name: "module_param_cb_unsafe",
        param: 0,
        kind: CKind::Callback,
        perm: 3,
        array: false,
    },
    CMacro {
        name: "module_param_array",
        param: 0,
        kind: CKind::At(1),
        perm: 3,
        array: true,
    },
    CMacro {
        name: "module_param_array_named",
        param: 0,
        kind: CKind::At(2),
        perm: 4,
        array: true,
    },
    CMacro {
        name: "module_param_string",
        param: 0,
        kind: CKind::String,
        perm: 3,
        array: false,
    },
    CMacro {
        name: "core_param",
        param: 0,
        kind: CKind::At(2),
        perm: 3,
        array: false,
    },
];

/// The `[params]` type of a parameter type as C or the lunar macros write
/// it: bool and invbool are bool; int, short, long and llong int; uint,
/// ushort, ulong, ullong, byte and hexint uint; charp and string string.
pub fn param_type(written: &str) -> Option<ParamType> {
    Some(match written {
        "bool" | "invbool" => ParamType::Bool,
        "int" | "short" | "long" | "llong" | "i8" | "i16" | "i32" | "i64" | "isize" => {
            ParamType::Int
        }
        "uint" | "ushort" | "ulong" | "ullong" | "byte" | "hexint" | "u8" | "u16" | "u32"
        | "u64" | "usize" => ParamType::Uint,
        "charp" | "string" => ParamType::String,
        _ => return None,
    })
}

/// The permission of a declaration whose permission argument is `text`:
/// the value, or the text when it is not a literal.
fn perm_of(text: Option<&str>) -> (Option<i64>, Option<String>) {
    match text {
        None => (None, None),
        Some(text) => match perm(text) {
            Some(value) => (Some(value), None),
            None => (None, Some(text.trim().to_string())),
        },
    }
}

/// A permission literal: C octal (`0644`, `0`), Rust `0o644`, or decimal.
fn perm(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some(octal) = text.strip_prefix("0o") {
        return i64::from_str_radix(octal, 8).ok();
    }
    if text.len() > 1 && text.starts_with('0') {
        return i64::from_str_radix(&text[1..], 8).ok();
    }
    text.parse().ok()
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The offsets of `word` in `text` where it stands alone (no identifier
/// character before it, and none after it unless `word` ends in one that
/// cannot continue, like `!`).
fn occurrences<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word).filter_map(move |(offset, _)| {
        let bytes = text.as_bytes();
        let before = offset == 0 || !is_ident_byte(bytes[offset - 1]);
        let end = offset + word.len();
        let after = word.ends_with('!') || end >= bytes.len() || !is_ident_byte(bytes[end]);
        (before && after).then_some(offset)
    })
}

/// The top-level arguments of the call whose `(` is at `open`, and the
/// offset after its `)`.
fn arguments(text: &str, open: usize) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut start = open + 1;
    let mut args = Vec::new();
    let mut quote: Option<u8> = None;
    let mut i = open;
    while i < bytes.len() {
        let byte = bytes[i];
        if let Some(q) = quote {
            if byte == b'\\' {
                i += 1;
            } else if byte == q {
                quote = None;
            }
        } else {
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        args.push(text[start..i].trim());
                        return Some(args);
                    }
                }
                b',' if depth == 1 => {
                    args.push(text[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// `text` with comments and the lines of `#define`s blanked: a macro that
/// wraps `module_param` declares nothing until a source uses it.
fn code(text: &str) -> String {
    crate::build::manifest::check::without_defines(&blank_comments(text))
}

fn c_args<'a>(code: &'a str, masked: &str, after: usize) -> Option<Vec<&'a str>> {
    let gap = masked[after..].find(|ch: char| !ch.is_whitespace())?;
    let open = after + gap;
    masked[open..]
        .starts_with('(')
        .then(|| arguments(code, open))?
}

/// File-scope `static` variables of this C file, with the text after `=` or
/// an empty initializer. Keep every declaration so disagreement is visible.
fn c_statics<'a>(code: &'a str, masked: &'a str) -> BTreeMap<&'a str, Vec<&'a str>> {
    let mut statics = BTreeMap::<_, Vec<_>>::new();
    let mut depth = 0usize;
    let mut previous = 0;
    for offset in occurrences(masked, "static") {
        for byte in masked.as_bytes()[previous..offset].iter().copied() {
            match byte {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        previous = offset;
        if depth != 0 {
            continue;
        }
        let start = offset + "static".len();
        let head = &masked[start..];
        let Some(end) = head.find([';', '=', '(', '{', '}', '[', ',', '#']) else {
            continue;
        };
        let declarator = head[..end].trim();
        let name = declarator
            .rsplit(|ch: char| !is_ident_byte(ch as u8) || !ch.is_ascii())
            .next();
        let Some(name) = name.filter(|name| !name.is_empty() && name.len() < declarator.len())
        else {
            continue;
        };
        let value = match head.as_bytes()[end] {
            b';' => "",
            b'=' => {
                let start = start + end + 1;
                let Some(len) = masked[start..].find(';') else {
                    continue;
                };
                code[start..start + len].trim()
            }
            _ => continue,
        };
        statics.entry(name).or_default().push(value);
    }
    statics
}

fn c_default(
    mac: &str,
    kind: Option<(ParamType, bool)>,
    written: &str,
    args: &[&str],
    statics: &BTreeMap<&str, Vec<&str>>,
) -> Option<Value> {
    let (kind, false) = kind? else { return None };
    let variable = match mac {
        "module_param" | "module_param_unsafe" => args.first()?,
        "module_param_named" | "module_param_named_unsafe" | "core_param" => args.get(1)?,
        _ => return None,
    };
    let read = |text| {
        let text = match (text, kind) {
            ("", ParamType::Bool | ParamType::Int | ParamType::Uint) => "0",
            _ => text,
        };
        literal::initializer(text, written, Language::C)
    };
    let (first, rest) = statics.get(variable)?.split_first()?;
    let value = read(first)?;
    rest.iter()
        .all(|text| read(text).as_ref() == Some(&value))
        .then_some(value)
}

/// The parameters a C source (`.c`, `.h`, `.inc`) declares.
pub fn c_declarations(text: &str) -> Vec<Declared> {
    let (mut found, descriptions) = c_annotations(text, |_| {});
    for declaration in &mut found {
        if let Some(values) = descriptions.get(declaration.name.as_str()) {
            declaration.descriptions.clone_from(values);
        }
    }
    found
}

fn c_annotations(
    text: &str,
    mut invalid_description: impl FnMut(usize),
) -> (Vec<Declared>, BTreeMap<String, Vec<String>>) {
    let code = code(text);
    let masked = mask_literals(&code);
    let statics = c_statics(&code, &masked);
    let mut descriptions = BTreeMap::<_, Vec<_>>::new();
    for offset in occurrences(&masked, "MODULE_PARM_DESC") {
        if let Some(args) = c_args(&code, &masked, offset + "MODULE_PARM_DESC".len())
            && let [name, description] = args.as_slice()
            && let Some(bytes) = literal::c_string_bytes(description)
        {
            if bytes.contains(&0) {
                invalid_description(line_of(text, offset));
            } else if let Ok(description) = String::from_utf8(bytes) {
                descriptions
                    .entry(name.to_string())
                    .or_default()
                    .push(description);
            }
        }
    }
    let mut found: Vec<(usize, Declared)> = Vec::new();
    for spec in C_MACROS {
        for offset in occurrences(&masked, spec.name) {
            let Some(args) = c_args(&code, &masked, offset + spec.name.len()) else {
                continue;
            };
            let Some(name) = args.get(spec.param) else {
                continue;
            };
            let (kind, written) = match spec.kind {
                CKind::At(index) => {
                    let written = args.get(index).copied().unwrap_or_default();
                    (
                        param_type(written).map(|t| (t, spec.array)),
                        written.to_string(),
                    )
                }
                CKind::String => (Some((ParamType::String, false)), "string".to_string()),
                CKind::Callback => (None, "callback".to_string()),
            };
            let (perm, perm_unread) = perm_of(args.get(spec.perm).copied());
            found.push((
                offset,
                Declared {
                    name: name.to_string(),
                    kind,
                    perm,
                    perm_unread,
                    default: c_default(spec.name, kind, &written, &args, &statics),
                    descriptions: Vec::new(),
                    written,
                    by: spec.name,
                    line: line_of(text, offset),
                    prefix: None,
                    symbol: None,
                    conditional: false,
                },
            ));
        }
    }
    found.sort_by_key(|(offset, _)| *offset);
    (found.into_iter().map(|(_, d)| d).collect(), descriptions)
}

type RustTokens = [(String, usize)];

pub(crate) fn rust_items(mut tokens: &RustTokens) -> impl Iterator<Item = &RustTokens> {
    std::iter::from_fn(move || {
        let mut end = 0;
        let mut angles = 0usize;
        let mut previous = "";
        while let Some((word, _)) = tokens.get(end) {
            match word.as_str() {
                "," if angles == 0 => break,
                "(" | "[" | "{" => {
                    end = super::modinfo::skip_group(tokens, end);
                    previous = "";
                    continue;
                }
                "<" => angles += 1,
                ">" if previous != "-" && previous != "=" => angles = angles.saturating_sub(1),
                _ => {}
            }
            previous = word;
            end += 1;
        }
        let part = &tokens[..end];
        tokens = tokens.get(end + 1..).unwrap_or_default();
        (!part.is_empty()).then_some(part)
    })
}

fn token_text(tokens: &RustTokens) -> String {
    tokens.iter().map(|(token, _)| token.as_str()).collect()
}

/// The scalar, charp and callback parameters declared by `params!`.
pub fn rust_declarations(text: &str) -> Vec<Declared> {
    rust_annotations(&tokens(text), |_| {}, |_| {})
}

fn rust_annotations(
    tokens: &RustTokens,
    mut block: impl FnMut(usize),
    mut invalid_description: impl FnMut(usize),
) -> Vec<Declared> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some((word, line)) = tokens.get(at) {
        if word == "macro_rules" && tokens.get(at + 1).is_some_and(|token| token.0 == "!") {
            at = super::modinfo::skip_group(tokens, at + 3);
        } else if let Some(body) = super::modinfo::macro_body(tokens, at) {
            if word == "params" && !super::modinfo::under_cfg(tokens, at) {
                block(*line);
                found.extend(rust_param_block(body, &mut invalid_description));
            }
            at = super::modinfo::skip_group(tokens, at + 2);
        } else {
            at += 1;
        }
    }
    found
}

pub(crate) fn rust_param_block(
    body: &RustTokens,
    invalid_description: &mut impl FnMut(usize),
) -> Vec<Declared> {
    // `symbol_prefix` applies to the whole block wherever it is written.
    let is_prefix = |item: &RustTokens| matches!(item, [(key, _), (colon, _), _] if key == "symbol_prefix" && colon == ":");
    let symbol_prefix = rust_items(body)
        .find(|item| is_prefix(item))
        .and_then(|item| literal::rust_string(&item[2].0))
        .unwrap_or_default();
    rust_items(body)
        .filter(|item| !is_prefix(item))
        .filter_map(|item| rust_entry(item, &symbol_prefix, invalid_description))
        .collect()
}

fn rust_entry(
    mut entry: &RustTokens,
    symbol_prefix: &str,
    invalid_description: &mut impl FnMut(usize),
) -> Option<Declared> {
    let mut conditional = false;
    while matches!(entry, [(hash, _), (open, _), ..] if hash == "#" && open == "[") {
        conditional |= entry.get(2).is_some_and(|token| token.0 == "cfg");
        entry = &entry[super::modinfo::skip_group(entry, 1)..];
    }
    if entry.first()?.0 == "pub" {
        let start = if entry.get(1).is_some_and(|token| token.0 == "(") {
            super::modinfo::skip_group(entry, 1)
        } else {
            1
        };
        entry = &entry[start..];
    }
    let [(id, line), (colon, _), tail @ .., (close, _)] = entry else {
        return None;
    };
    if colon != ":" || close != "}" {
        return None;
    }
    let mut at = 0;
    let (ty, body) = loop {
        match tail.get(at)?.0.as_str() {
            "{" if super::modinfo::skip_group(entry, at + 2) == entry.len() => {
                break (&tail[..at], &tail[at + 1..]);
            }
            "(" | "[" | "{" => at = super::modinfo::skip_group(tail, at),
            _ => at += 1,
        }
    };
    // An array `[T; N]` takes the element's type and derives no default (C `module_param_array`).
    let (ty, array) = match ty {
        [(open, _), elem @ .., (semi, _), (_, _), (close, _)]
            if open == "[" && semi == ";" && close == "]" =>
        {
            (elem, true)
        }
        _ => (ty, false),
    };
    let written = match ty {
        [(word, _)] => match word.as_str() {
            "bool" => "bool",
            "i32" => "int",
            "u32" => "uint",
            "isize" => "long",
            "usize" => "ulong",
            _ => "callback",
        },
        [(first, _), .., (last, _)] if first == "&" && last == "CStr" => "charp",
        _ => "callback",
    };
    let mut name = id.to_lowercase();
    let mut permission = "0o644".to_string();
    let mut default = None;
    let mut symbol = None;
    let mut prefix = None;
    let mut descriptions = Vec::new();
    for part in rust_items(body) {
        let [(key, _), (colon, _), value @ ..] = part else {
            continue;
        };
        if colon != ":" {
            continue;
        }
        match (key.as_str(), value) {
            ("name", [(param, _)]) => name.clone_from(param),
            ("perm", value) => permission = rust_perm(token_text(value)),
            ("default", value) => default = Some(token_text(value)),
            ("prefix", [(value, _)]) => prefix = Some(value.clone()),
            ("symbol", [(value, _)]) if value == "true" => symbol = Some(None),
            ("symbol", [(value, _)]) => symbol = literal::rust_string(value).map(Some),
            ("description", [(value, _)])
                if let Some(description) = literal::rust_string(value) =>
            {
                if description.contains('\0') {
                    invalid_description(*line);
                } else {
                    descriptions.push(description);
                }
            }
            _ => {}
        }
    }
    if !crate::config::features::is_param_name(&name) {
        return None;
    }
    let perm = permission
        .starts_with("0o")
        .then(|| literal::initializer(&permission, "u16", Language::Rust))
        .flatten()
        .and_then(|value| value.as_integer());
    let perm_unread = perm.is_none().then_some(permission);
    let kind = param_type(written).map(|kind| (kind, array));
    let default = kind.filter(|_| !array).and_then(|_| {
        let value = default.as_deref().unwrap_or(match written {
            "bool" => "false",
            "charp" => "c\"\"",
            _ => "0",
        });
        let value = if written == "charp" {
            value.strip_prefix('c')?
        } else {
            value
        };
        literal::initializer(value, written, Language::Rust)
    });
    let scalar = kind.is_some() && written != "charp";
    let symbol = symbol
        .filter(|_| scalar)
        .map(|base| format!("{symbol_prefix}{}", base.as_deref().unwrap_or(&name)));
    Some(Declared {
        name,
        kind,
        perm,
        perm_unread,
        default,
        descriptions,
        written: written.to_string(),
        by: "params",
        line: *line,
        prefix: prefix.filter(|_| scalar),
        symbol,
        conditional,
    })
}

fn rust_perm(mode: String) -> String {
    match mode.as_str() {
        "read_only" => "0o444",
        "root_only" => "0o600",
        "root_read" => "0o400",
        "root_write" => "0o200",
        "group_rw" => "0o660",
        "group_read" => "0o640",
        _ => return mode,
    }
    .to_string()
}

/// Every parameter declaration of a feature's sources (`paths`; files under
/// patches/ are skipped): the Rust ones as the source facts `facts` give
/// them, the others read with `read`; each with its file and the object
/// that compiles it (`None` for a file no object compiles, such as an
/// included `.inc`). An error when the feature has Rust sources whose
/// facts were not read.
pub fn source_declarations(
    paths: &[String],
    build: Option<&BuildSpec>,
    facts: &FeatureFacts,
    read: impl FnMut(&str) -> Option<String>,
) -> anyhow::Result<Vec<(String, Option<String>, Declared)>> {
    scan_feature(paths, build, facts, read, |_, _, _| {})
}

/// [`source_declarations`] that reports each problem with `problem`.
pub(super) fn scan_feature(
    paths: &[String],
    build: Option<&BuildSpec>,
    facts: &FeatureFacts,
    read: impl FnMut(&str) -> Option<String>,
    problem: impl FnMut(&str, usize, &str),
) -> anyhow::Result<Vec<(String, Option<String>, Declared)>> {
    if !has_rust(paths) {
        let none = (RustParams::default(), RustCrates::default());
        return Ok(scan_sources(paths, build, &none.0, &none.1, read, problem));
    }
    Ok(scan_sources(
        paths,
        build,
        facts.params()?,
        facts.crates()?,
        read,
        problem,
    ))
}

/// [`source_declarations`] with the Rust declarations `facts` and the
/// files of each crate `crates`.
pub fn declarations(
    paths: &[String],
    build: Option<&BuildSpec>,
    facts: &RustParams,
    crates: &RustCrates,
    read: impl FnMut(&str) -> Option<String>,
) -> Vec<(String, Option<String>, Declared)> {
    scan_sources(paths, build, facts, crates, read, |_, _, _| {})
}

/// The declarations of [`scan_feature`], the Rust ones as the facts `facts`
/// give them; the files of each crate come from `crates`.
fn scan_sources(
    paths: &[String],
    build: Option<&BuildSpec>,
    facts: &RustParams,
    crates: &RustCrates,
    mut read: impl FnMut(&str) -> Option<String>,
    mut problem: impl FnMut(&str, usize, &str),
) -> Vec<(String, Option<String>, Declared)> {
    let mut rust_owners = BTreeMap::<_, Vec<_>>::new();
    for object in build.into_iter().flat_map(|build| &build.object) {
        let object = object.get_ref();
        for root in object.all_sources().filter(|path| path.ends_with(".rs")) {
            let files = crates
                .roots
                .iter()
                .find(|krate| krate.root == *root)
                .map(|krate| krate.files.as_slice())
                .unwrap_or_default();
            for file in files {
                let owners = rust_owners.entry(file.clone()).or_default();
                if !owners.contains(&object.name) {
                    owners.push(object.name.clone());
                }
            }
        }
    }
    let owner_of = |path: &str| -> Option<String> {
        build?
            .object
            .iter()
            .map(|o| o.get_ref())
            .find(|o| o.all_sources().any(|s| s == path))
            .map(|o| o.name.clone())
    };
    let mut declared = Vec::new();
    let mut c_descriptions = BTreeMap::<_, Vec<_>>::new();
    let mut first_blocks = BTreeMap::new();
    for path in paths {
        if path.starts_with("patches/") {
            continue;
        }
        let rust = path.ends_with(".rs");
        if !rust && ![".c", ".h", ".inc"].iter().any(|e| path.ends_with(e)) {
            continue;
        }
        if rust {
            let Some(file) = facts.files.iter().find(|file| file.path == *path) else {
                continue;
            };
            let owners = rust_owners.get(path).map(Vec::as_slice).unwrap_or_default();
            for line in &file.nul_descriptions {
                problem(path, *line as usize, DESCRIPTION_NUL);
            }
            declared.extend(file.declared.iter().map(|d| {
                (
                    path.clone(),
                    owners.first().cloned(),
                    Declared::from_rust(d),
                )
            }));
            for line in file.blocks.iter().map(|line| *line as usize) {
                for owner in owners
                    .iter()
                    .map(Some)
                    .chain(owners.is_empty().then_some(None))
                {
                    let key = (owner, owner.is_none().then_some(path));
                    match first_blocks.entry(key) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert((path, line));
                        }
                        std::collections::btree_map::Entry::Occupied(entry) => {
                            let (first_path, first_line) = entry.get();
                            problem(
                                path,
                                line,
                                &format!(
                                    "a Rust object can have only one params! block (first at {first_path}:{first_line})"
                                ),
                            );
                        }
                    }
                }
            }
        } else {
            let Some(text) = read(path) else {
                continue;
            };
            let owner = owner_of(path);
            let (declarations, descriptions) =
                c_annotations(&text, |line| problem(path, line, DESCRIPTION_NUL));
            declared.extend(
                declarations
                    .into_iter()
                    .map(|d| (path.clone(), owner.clone(), d)),
            );
            for (name, values) in descriptions {
                c_descriptions
                    .entry(name)
                    .or_default()
                    .push((owner.clone(), values));
            }
        }
    }
    for (_, owner, declaration) in &mut declared {
        if let Some(sources) = c_descriptions.get(&declaration.name) {
            declaration.descriptions.extend(
                sources
                    .iter()
                    .filter(|(source, _)| source.is_none() || owner.is_none() || source == owner)
                    .flat_map(|(_, values)| values.iter().cloned()),
            );
        }
    }
    declared
}

#[cfg(test)]
mod tests {
    use lunar_plugin_api::scan::{CrateFiles, ParamFile};

    use super::*;

    type Row<'a> = (&'a str, Option<(ParamType, bool)>, Option<i64>, usize);

    fn names(found: &[Declared]) -> Vec<Row<'_>> {
        found
            .iter()
            .map(|d| (d.name.as_str(), d.kind, d.perm, d.line))
            .collect()
    }

    /// The facts of a Rust file with one `params!` block at `line` that
    /// declares the bool `name`.
    fn param_file(path: &str, name: &str, line: u32) -> ParamFile {
        ParamFile {
            path: path.into(),
            blocks: vec![line],
            nul_descriptions: Vec::new(),
            declared: vec![RustParam {
                name: name.to_lowercase(),
                kind: Some(ParamType::Bool),
                perm: Some(0o644),
                perm_unread: None,
                default: Some(ParamDefault::Bool(false)),
                descriptions: Vec::new(),
                written: "bool".into(),
                line,
                prefix: None,
                symbol: None,
                conditional: false,
                array: false,
            }],
        }
    }

    #[test]
    fn c_macros_give_name_type_and_perm() {
        let text = "\
/* module_param(commented, int, 0644); */
#define WRAP(n) module_param(n, int, 0)
module_param(level, int, 0644);
module_param_named(lists, lunar_lists, charp, 0);
module_param_cb(run, &ops, NULL, 0600);
module_param_array(thresh, uint, NULL, 0644);
module_param_array_named(freq, mi_freq, ulong, &n, S_IRUGO);
module_param_string(task, buf, sizeof(buf), 0444);
core_param(early, early_value, invbool, 0);
module_param_named(flag, old_flag, bool, 0644);
module_param_cb(callback, &ops, NULL, 0640);
module_param(odd, mytype, 0644);
module_param_unsafe(raw, int, 0600);
module_param_named_unsafe(raw_named, raw_value, ulong, 0);
module_param_cb_unsafe(raw_cb, &ops, NULL, S_IRUGO | S_IWUSR);
";
        assert_eq!(
            names(&c_declarations(text)),
            [
                ("level", Some((ParamType::Int, false)), Some(0o644), 3),
                ("lists", Some((ParamType::String, false)), Some(0), 4),
                ("run", None, Some(0o600), 5),
                ("thresh", Some((ParamType::Uint, true)), Some(0o644), 6),
                ("freq", Some((ParamType::Uint, true)), None, 7),
                ("task", Some((ParamType::String, false)), Some(0o444), 8),
                ("early", Some((ParamType::Bool, false)), Some(0), 9),
                ("flag", Some((ParamType::Bool, false)), Some(0o644), 10),
                ("callback", None, Some(0o640), 11),
                ("odd", None, Some(0o644), 12),
                ("raw", Some((ParamType::Int, false)), Some(0o600), 13),
                ("raw_named", Some((ParamType::Uint, false)), Some(0), 14),
                ("raw_cb", None, None, 15),
            ]
        );
        // A perm that is not a literal is kept as written, to be reported.
        let found = c_declarations(text);
        let unread: Vec<(&str, Option<&str>)> = found
            .iter()
            .filter(|d| d.perm.is_none())
            .map(|d| (d.name.as_str(), d.perm_unread.as_deref()))
            .collect();
        assert!(unread.contains(&("freq", Some("S_IRUGO"))), "{unread:?}");
        assert!(
            unread.contains(&("raw_cb", Some("S_IRUGO | S_IWUSR"))),
            "{unread:?}"
        );
    }

    #[test]
    fn a_second_parameter_block_is_reported_per_crate() {
        let build = BuildSpec::parse(
            r#"
object = [
    { name = "first", sources = ["first/main.rs"], when = "enable" },
    { name = "second", sources = ["second/main.rs"], when = "enable" },
]
"#,
        )
        .unwrap();
        let mut problems = Vec::new();
        let paths = ["first/main.rs", "first/params.rs", "second/main.rs"].map(str::to_string);
        let rust = RustParams {
            files: vec![
                param_file("first/main.rs", "FIRST", 2),
                param_file("first/params.rs", "NESTED", 1),
                param_file("second/main.rs", "SECOND", 1),
            ],
        };
        let crates = RustCrates {
            roots: vec![
                CrateFiles {
                    root: "first/main.rs".into(),
                    files: vec!["first/main.rs".into(), "first/params.rs".into()],
                },
                CrateFiles {
                    root: "second/main.rs".into(),
                    files: vec!["second/main.rs".into()],
                },
            ],
        };
        let found = scan_sources(
            &paths,
            Some(&build),
            &rust,
            &crates,
            |_| None,
            |path, line, message| problems.push((path.to_string(), line, message.to_string())),
        );
        assert_eq!(found[1].1.as_deref(), Some("first"));
        assert_eq!(found[2].1.as_deref(), Some("second"));
        assert_eq!(
            problems,
            [(
                "first/params.rs".into(),
                1,
                "a Rust object can have only one params! block (first at first/main.rs:2)".into()
            )]
        );
    }

    #[test]
    fn c_annotations_give_scalar_defaults_by_the_storage_name() {
        let found = c_declarations(
            r#"
static bool no_default;
module_param(no_default, bool, 0);
static long storage = -0x10L;
module_param_named(limit, storage, long, 0);
MODULE_PARM_DESC(limit, "An " "integer\x2e");
static char *internal = "text;";
module_param_named(label, internal, charp, 0);
static char *unset;
module_param(unset, charp, 0);
static int early;
core_param(early_name, early, int, 0);
static int expr = BIT(4);
module_param_unsafe(expr, int, 0);
static int different = 1;
static int different = 2;
module_param(different, int, 0);
static unsigned int internal_bridge = 010;
module_param_named(bridge, internal_bridge, uint, 0);
static int array[4] = {0};
module_param_array(array, int, NULL, 0);
module_param_cb(callback, &ops, NULL, 0);
"#,
        );
        assert_eq!(
            found
                .iter()
                .map(|decl| (decl.name.as_str(), decl.default.clone()))
                .collect::<Vec<_>>(),
            [
                ("no_default", Some(Value::Boolean(false))),
                ("limit", Some(Value::Integer(-16))),
                ("label", Some(Value::String("text;".into()))),
                ("unset", None),
                ("early_name", Some(Value::Integer(0))),
                ("expr", None),
                ("different", None),
                ("bridge", Some(Value::Integer(8))),
                ("array", None),
                ("callback", None),
            ]
        );
        assert_eq!(found[1].descriptions, ["An integer."]);
    }

    #[test]
    fn scalar_defaults_must_fit_the_declared_width_and_sign() {
        for (kind, c_type, min, max) in [
            ("uint", "unsigned int", 0, i64::from(u32::MAX)),
            ("hexint", "unsigned int", 0, i64::from(u32::MAX)),
            ("ushort", "unsigned short", 0, 65535),
            ("ulong", "unsigned long", 0, i64::MAX),
            ("ullong", "unsigned long long", 0, i64::MAX),
            ("byte", "unsigned char", 0, 255),
            ("short", "short", -32768, 32767),
            ("int", "int", -2147483648, 2147483647),
            ("long", "long", i64::MIN, i64::MAX),
            ("llong", "long long", i64::MIN, i64::MAX),
        ] {
            for (value, expected) in [
                (i128::from(min) - 1, None),
                (i128::from(min), Some(Value::Integer(min))),
                (i128::from(max), Some(Value::Integer(max))),
                (i128::from(max) + 1, None),
            ] {
                let c_source =
                    format!("static {c_type} mask = {value};\nmodule_param(mask, {kind}, 0444);");
                assert_eq!(c_declarations(&c_source)[0].default, expected, "{c_source}");
            }
        }
        assert_eq!(
            c_declarations(
                "static unsigned int storage = -1; module_param_named(mask, storage, uint, 0444);"
            )[0]
            .default,
            None
        );
    }

    #[test]
    fn invbool_defaults_show_the_inverse_of_the_backing_variable() {
        let found = c_declarations(
            "\
static bool disabled;
module_param_named(enabled, disabled, invbool, 0444);
static bool set = true;
core_param(inverse, set, invbool, 0);
static bool ordinary;
module_param(ordinary, bool, 0444);
static bool unknown = DEFAULT;
module_param(unknown, invbool, 0444);
",
        );
        assert_eq!(
            found
                .into_iter()
                .map(|decl| decl.default)
                .collect::<Vec<_>>(),
            [
                Some(Value::Boolean(true)),
                Some(Value::Boolean(false)),
                Some(Value::Boolean(false)),
                None,
            ]
        );
    }

    #[test]
    fn rust_arrays_take_the_element_type_and_no_default() {
        let found = rust_declarations(
            "\
lunar::params! {
    VALUES: [u32; 4] {
        default: [1, 2, 3, 4],
        description: \"Array\",
    },
    FLAG: bool {
        description: \"Flag\",
    },
}
",
        );
        assert_eq!(
            found
                .iter()
                .map(|decl| (decl.name.as_str(), decl.kind, decl.default.is_some()))
                .collect::<Vec<_>>(),
            [
                ("values", Some((ParamType::Uint, true)), false),
                ("flag", Some((ParamType::Bool, false)), true),
            ]
        );
    }
}
