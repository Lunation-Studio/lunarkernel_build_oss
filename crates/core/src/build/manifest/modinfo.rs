// SPDX-License-Identifier: Apache-2.0
//! The module information that a feature's sources state: the license,
//! authors and description of each module, read from the Rust `module!`
//! (and the driver macros built on it) or the C `MODULE_LICENSE`,
//! `MODULE_AUTHOR` and `MODULE_DESCRIPTION` lines, and the SPDX headers of
//! the sources. What the sources state wins over `manifest.toml`
//! ([`super::derive::modinfo`]); a C module gets generated lines only for
//! what its sources leave out ([`super::render`]).

use std::collections::BTreeMap;

use super::legacy::blank_comments;
use super::manifest::{normalize_spdx, spdx_header};
use lunar_plugin_api::scan::{self as wire, ImportFile, Imports, Parsed, RustModules};

use super::objects::{Object, RUST_ROOT};
use crate::build::problem::line_of;

/// One value a source states, with where. `value` is `None` when the
/// source states it in a form that cannot be read without the compiler
/// (a macro argument, an escape sequence): it is stated, but not compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stated<T> {
    pub value: Option<T>,
    pub file: String,
    pub line: usize,
}

impl<T> Stated<T> {
    fn new(value: Option<T>, file: &str, line: usize) -> Self {
        Stated {
            value,
            file: file.to_string(),
            line,
        }
    }

    /// `file:line`, relative to the feature.
    pub fn at(&self) -> String {
        format!("{}:{}", self.file, self.line)
    }
}

/// The module information the sources of one object state; a field is
/// `None` when no source states it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatedModinfo {
    /// The `name:` of a lunar module macro: the module (object) name.
    pub name: Option<Stated<String>>,
    pub license: Option<Stated<String>>,
    pub authors: Option<Stated<Vec<String>>>,
    pub description: Option<Stated<String>>,
}

/// The source of `object` that holds its Rust `module!`: the Rust root of
/// an object with `glue = true` ([`Object::rust_leaf`]), else a `main.rs`
/// among its sources and parts.
pub fn rust_root(object: &Object) -> Option<&String> {
    object
        .glue
        .then(|| object.rust_leaf())
        .flatten()
        .and_then(|leaf| object.sources.iter().find(|source| *source == leaf))
        .or_else(|| {
            object
                .all_sources()
                .find(|source| source.rsplit('/').next() == Some(RUST_ROOT))
        })
}

/// What a feature's Rust sources state that deriving its definition needs,
/// from the plugin's facts: the module names, the imports, and the facade
/// uses that the source facts resolve
/// ([`crate::build::index::IndexedFeature::facts`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceFacts {
    /// The literal `name:` of the lunar module macro of each Rust root
    /// (`main.rs` at the feature root or `<m>/main.rs`), with its line, by
    /// root path.
    pub module_names: BTreeMap<String, (String, usize)>,
    /// The features that `lunar::import!` blocks import from (not `stock`),
    /// each with the first file and line that names it.
    pub imports: BTreeMap<String, (String, usize)>,
    /// The features whose runtime facades the Rust sources use without a
    /// `cfg`, each with the first file and line that uses one.
    pub facades: BTreeMap<String, (String, usize)>,
}

impl SourceFacts {
    /// Whether the file `path` of a feature is read for its facts: a Rust
    /// source outside `patches/`.
    pub fn reads(path: &str) -> bool {
        super::deps::is_import_source(path)
    }

    /// The features that the `lunar::import!` blocks of the import sources
    /// in `imports` import from (not `stock`), each with the first file and
    /// line that names it, the files in the order of their paths.
    pub fn imports(imports: &Imports) -> BTreeMap<String, (String, usize)> {
        let mut files: Vec<&ImportFile> = imports
            .files
            .iter()
            .filter(|file| SourceFacts::reads(&file.path))
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let mut found = BTreeMap::new();
        for file in files {
            for site in &file.imports {
                if let Parsed::Ok { value: import } = &site.import
                    && !import.stock
                {
                    found
                        .entry(import.provider.clone())
                        .or_insert_with(|| (file.path.clone(), site.line as usize));
                }
            }
        }
        found
    }

    /// The module names of the Rust roots that `modules` names (see
    /// [`SourceFacts::module_names`]).
    pub fn module_names(modules: &RustModules) -> BTreeMap<String, (String, usize)> {
        modules
            .files
            .iter()
            .filter(|file| is_rust_root(&file.path))
            .filter_map(|file| {
                let name = file.lunar_name.as_ref()?;
                Some((file.path.clone(), (name.name.clone(), name.line as usize)))
            })
            .collect()
    }
}

/// Whether `path` is a Rust root whose module name names an object:
/// `main.rs` at the feature root or one directory down.
fn is_rust_root(path: &str) -> bool {
    path == RUST_ROOT
        || path
            .split_once('/')
            .is_some_and(|(_, file)| file == RUST_ROOT)
}

/// The module name that the Rust file `path` of `modules` states with
/// its lunar module macro, with its line.
pub fn module_name(modules: &RustModules, path: &str) -> Option<(String, usize)> {
    let file = modules.files.iter().find(|file| file.path == path)?;
    let name = file.lunar_name.as_ref()?;
    Some((name.name.clone(), name.line as usize))
}

/// The module information of `stated`, as the plugin reports it.
fn stated_of(stated: &wire::StatedModinfo) -> StatedModinfo {
    StatedModinfo {
        name: stated.name.as_ref().map(value_of),
        license: stated.license.as_ref().map(value_of),
        authors: stated.authors.as_ref().map(value_of),
        description: stated.description.as_ref().map(value_of),
    }
}

fn value_of<T: Clone>(stated: &wire::Stated<T>) -> Stated<T> {
    Stated {
        value: stated.value.clone(),
        file: stated.file.clone(),
        line: stated.line as usize,
    }
}

/// Something lunar cannot follow without the preprocessor or the compiler
/// where it reads module information: `E-MODINFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unclear {
    pub file: String,
    pub line: usize,
    pub message: String,
}

/// What the sources of `object` state, and what in them cannot be read
/// reliably. A Rust object states it in the `module!` of its Rust root, as
/// the facts `modules` give it; a C object in the `MODULE_*` lines of its
/// sources, each read with `read` (a path relative to the feature; `None`
/// when it cannot be read).
pub fn scan_object(
    object: &Object,
    modules: &RustModules,
    read: &mut impl FnMut(&str) -> Option<String>,
) -> (StatedModinfo, Vec<Unclear>) {
    if object.is_rust() {
        let stated = rust_root(object)
            .and_then(|root| modules.files.iter().find(|file| file.path == *root))
            .map(|file| stated_of(&file.stated))
            .unwrap_or_default();
        return (stated, Vec::new());
    }
    let mut sources = Vec::new();
    let parts = object.part.iter().flat_map(|part| {
        part.sources
            .iter()
            .map(move |s| (s, Some(part.when.as_str())))
    });
    for (source, part) in object.sources.iter().map(|s| (s, None)).chain(parts) {
        if source.ends_with(".c")
            && let Some(text) = read(source)
        {
            sources.push(CSource {
                file: source.clone(),
                text,
                part: part.map(str::to_string),
            });
        }
    }
    scan_c(&object.name, &sources)
}

pub(super) fn macro_body(t: &[(String, usize)], at: usize) -> Option<&[(String, usize)]> {
    let [(_, _), (bang, _), (open, _), ..] = t.get(at..)? else {
        return None;
    };
    (bang == "!" && matches!(open.as_str(), "{" | "(" | "[")).then(|| group_body(t, at + 2))
}

/// Whether the macro path that ends at `t[name]` (`module`, `lunar::module`,
/// `::lunar::module`) has a `#[cfg(...)]` attribute,
/// or follows a `.` (a method-like position, no macro call).
pub(super) fn under_cfg(t: &[(String, usize)], name: usize) -> bool {
    let ident = |token: &str| token.starts_with(|c: char| c.is_alphabetic() || c == '_');
    let mut start = name;
    while start >= 2 && t[start - 1].0 == ":" && t[start - 2].0 == ":" {
        start -= 2;
        if start >= 1 && ident(&t[start - 1].0) {
            start -= 1;
        } else {
            break;
        }
    }
    if start >= 1 && t[start - 1].0 == "." {
        return true;
    }
    // Walk back over the attributes before the path.
    let mut end = start;
    while end >= 1 && t[end - 1].0 == "]" {
        let mut depth = 0usize;
        let mut open = end - 1;
        loop {
            match t[open].0.as_str() {
                "]" => depth += 1,
                "[" => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            if open == 0 {
                return false;
            }
            open -= 1;
        }
        if open == 0 || t[open - 1].0 != "#" {
            return false;
        }
        if t.get(open + 1).is_some_and(|(token, _)| token == "cfg") {
            return true;
        }
        end = open - 1;
    }
    false
}

/// The tokens inside the group that opens at `t[open]`, without its
/// delimiters; up to the end when the group is not closed.
fn group_body(t: &[(String, usize)], open: usize) -> &[(String, usize)] {
    let end = skip_group(t, open);
    let closed = end > open + 1 && matches!(t[end - 1].0.as_str(), "}" | ")" | "]");
    let body_end = if closed { end - 1 } else { end };
    t.get(open + 1..body_end).unwrap_or(&[])
}

/// The index after the group that opens at `t[open]`.
pub(super) fn skip_group(t: &[(String, usize)], open: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    while i < t.len() {
        match t[i].0.as_str() {
            "{" | "(" | "[" => depth += 1,
            "}" | ")" | "]" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    t.len()
}

/// One C source of an object: its path, its text and, for a source of a
/// part, the part's `when`.
pub struct CSource {
    pub file: String,
    pub text: String,
    pub part: Option<String>,
}

/// The module information of the C `sources` of object `object` (in the
/// object's order): `MODULE_LICENSE`, `MODULE_DESCRIPTION` and every
/// `MODULE_AUTHOR`, outside comments and string literals. What the tool
/// cannot follow is [`Unclear`]: a license or description stated twice, a
/// line inside `#if`, a preprocessor line that names the macro (a wrapper
/// `#define`), a line in a source of a part (built only when its `when` is
/// on).
pub fn scan_c(object: &str, sources: &[CSource]) -> (StatedModinfo, Vec<Unclear>) {
    let mut stated = StatedModinfo::default();
    let mut unclear = Vec::new();
    for source in sources {
        let file = source.file.as_str();
        for call in c_calls(&source.text) {
            let line = line_of(&source.text, call.offset);
            let mut report = |message: String| {
                unclear.push(Unclear {
                    file: file.to_string(),
                    line,
                    message,
                });
            };
            let name = call.name;
            match call.place {
                Place::Directive => {
                    report(format!(
                        "a preprocessor line names {name}; lunar reads {name} only as a plain call, so write it directly instead of through a macro"
                    ));
                    continue;
                }
                Place::Bare => {
                    report(format!(
                        "{name} is named without a call (passed to a macro?); write {name}(\"...\") at file scope"
                    ));
                    continue;
                }
                Place::Info => {
                    report("MODULE_INFO writes a license, author or description; write MODULE_LICENSE, MODULE_AUTHOR or MODULE_DESCRIPTION instead".to_string());
                    continue;
                }
                Place::Split => {
                    report(format!("a line continuation splits {name}; join the lines"));
                    continue;
                }
                Place::Conditional => report(format!(
                    "{name} is inside #if or #ifdef, so lunar cannot tell whether it is compiled; write it outside the conditional"
                )),
                Place::Nested => report(format!(
                    "{name} is inside parentheses or braces (another macro's arguments or a function), so lunar cannot tell whether it is compiled; write it at file scope"
                )),
                Place::Plain => {}
            }
            if let Some(when) = &source.part {
                report(format!(
                    "{name} is in a source of a part of object {object} that is built only when {when:?} is on; write it in a source of the object itself"
                ));
            }
            let value = call.value;
            let twice = |first: &Stated<String>| {
                format!(
                    "object {object} states {name} twice ({} and {file}:{line}); keep one",
                    first.at()
                )
            };
            match name {
                "MODULE_LICENSE" => match &stated.license {
                    Some(first) => report(twice(first)),
                    None => stated.license = Some(Stated::new(value, file, line)),
                },
                "MODULE_DESCRIPTION" => match &stated.description {
                    Some(first) => report(twice(first)),
                    None => stated.description = Some(Stated::new(value, file, line)),
                },
                _ => match &mut stated.authors {
                    None => stated.authors = Some(Stated::new(value.map(|v| vec![v]), file, line)),
                    Some(authors) => match (&mut authors.value, value) {
                        (Some(list), Some(v)) => list.push(v),
                        // One author that cannot be read makes the list
                        // unreadable.
                        (list, _) => *list = None,
                    },
                },
            }
        }
    }
    (stated, unclear)
}

/// Whether the feature file `path` may be included into a C source: a
/// `.h`, `.inc` or `.c` file outside `patches/`.
pub fn may_be_included(path: &str) -> bool {
    [".h", ".inc", ".c"].iter().any(|ext| path.ends_with(ext)) && !path.starts_with("patches/")
}

/// The `MODULE_*` lines of the C file `file` (text `text`) that no object
/// compiles, such as a header: it states module information for the
/// sources that include it, where lunar does not see it, so each is
/// [`Unclear`].
pub fn scan_c_header(file: &str, text: &str) -> Vec<Unclear> {
    c_calls(text)
        .into_iter()
        .map(|call| Unclear {
            file: file.to_string(),
            line: line_of(text, call.offset),
            message: format!(
                "{file} is no source of an object but names {}; a source that includes it states module information that lunar does not see, so write it in a .c source of the module",
                call.name
            ),
        })
        .collect()
}

const C_MACROS: [&str; 3] = ["MODULE_LICENSE", "MODULE_AUTHOR", "MODULE_DESCRIPTION"];

/// The `MODULE_INFO` keys that the macros of [`C_MACROS`] write.
const INFO_KEYS: [&str; 3] = ["license", "author", "description"];

/// Where a `MODULE_*` name stands in C source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A call at file scope outside preprocessor lines and conditionals.
    Plain,
    /// A call inside `#if`, `#ifdef` or `#ifndef`.
    Conditional,
    /// A call inside parentheses, brackets or braces: another macro's
    /// arguments, a function body.
    Nested,
    /// On a preprocessor line or its continuation (`#define`, `#undef`).
    Directive,
    /// The name without a call (passed on to another macro).
    Bare,
    /// `MODULE_INFO(license, ...)` and the like.
    Info,
    /// A name that a line continuation splits over two lines.
    Split,
}

struct Call {
    name: &'static str,
    offset: usize,
    value: Option<String>,
    place: Place,
}

/// The [`C_MACROS`] in C text `text`, outside comments and string and
/// character literals, with where each stands ([`Place`]) and, for a call,
/// its argument when it is a plain string literal (or adjacent ones)
/// without escapes. Of `#if` ... `#else` ... `#endif`, only the first
/// branch counts for the nesting of brackets.
fn c_calls(text: &str) -> Vec<Call> {
    let blanked = blank_comments(text);
    let code = mask_literals(&blanked);
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let lines: Vec<&str> = code.split_inclusive('\n').collect();
    let mut calls = Vec::new();
    let mut line_start = 0;
    // The open conditionals: the nesting at the `#if` and at the end of
    // its first branch.
    let mut conditionals: Vec<(usize, Option<usize>)> = Vec::new();
    let mut nest = 0usize;
    let mut continued = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let directive = continued || trimmed.starts_with('#');
        if !continued && let Some(rest) = trimmed.strip_prefix('#') {
            let keyword: String = rest
                .trim_start()
                .chars()
                .take_while(char::is_ascii_alphabetic)
                .collect();
            match keyword.as_str() {
                "if" | "ifdef" | "ifndef" => conditionals.push((nest, None)),
                "elif" | "elifdef" | "elifndef" | "else" => {
                    if let Some((at_if, first)) = conditionals.last_mut() {
                        first.get_or_insert(nest);
                        nest = *at_if;
                    }
                }
                "endif" => {
                    if let Some((_, Some(first))) = conditionals.pop() {
                        nest = first;
                    }
                }
                _ => {}
            }
        }
        let body = line.trim_end_matches(['\n', '\r']);
        let ends_continued = body.ends_with('\\');
        let mut hits: Vec<(usize, &'static str)> = Vec::new();
        for name in C_MACROS.into_iter().chain(["MODULE_INFO"]) {
            let mut from = 0;
            while let Some(found) = line[from..].find(name) {
                let start = from + found;
                from = start + name.len();
                if !line[..start].chars().next_back().is_some_and(ident)
                    && !line[from..].chars().next().is_some_and(ident)
                {
                    hits.push((start, name));
                }
            }
        }
        hits.sort_unstable();
        let mut hits = hits.into_iter().peekable();
        for (i, byte) in line.bytes().enumerate() {
            while let Some((start, name)) = hits.next_if(|(start, _)| *start == i) {
                let offset = line_start + start;
                let args = blanked[offset + name.len()..]
                    .trim_start()
                    .strip_prefix('(');
                let (place, value) = if directive {
                    // `#undef MODULE_INFO` and the like matter only to the
                    // appended block, which the source check guards.
                    if name == "MODULE_INFO" {
                        continue;
                    }
                    (Place::Directive, None)
                } else if name == "MODULE_INFO" {
                    let key: String = args
                        .unwrap_or("")
                        .trim_start()
                        .chars()
                        .take_while(|c| ident(*c))
                        .collect();
                    if !INFO_KEYS.contains(&key.as_str()) {
                        continue;
                    }
                    (Place::Info, None)
                } else if let Some(args) = args {
                    let place = if nest > 0 {
                        Place::Nested
                    } else if !conditionals.is_empty() {
                        Place::Conditional
                    } else {
                        Place::Plain
                    };
                    (place, c_string_argument(args))
                } else {
                    (Place::Bare, None)
                };
                calls.push(Call {
                    name,
                    offset,
                    value,
                    place,
                });
            }
            if !directive {
                match byte {
                    b'(' | b'[' | b'{' => nest += 1,
                    b')' | b']' | b'}' => nest = nest.saturating_sub(1),
                    _ => {}
                }
            }
        }
        // A continuation that joins two pieces of a name.
        if !directive
            && ends_continued
            && let Some(next) = lines.get(index + 1)
        {
            let before = &body[..body.len() - 1];
            let tail = &before[before.trim_end_matches(ident).len()..];
            let head: String = next.chars().take_while(|c| ident(*c)).collect();
            let joined = format!("{tail}{head}");
            if !tail.is_empty()
                && !head.is_empty()
                && let Some(name) = C_MACROS.into_iter().find(|name| joined.contains(name))
            {
                calls.push(Call {
                    name,
                    offset: line_start + before.len() - tail.len(),
                    value: None,
                    place: Place::Split,
                });
            }
        }
        continued = directive && ends_continued;
        line_start += line.len();
    }
    calls.sort_by_key(|call| call.offset);
    calls
}

/// `text` with the contents of its string and character literals replaced
/// by spaces, byte for byte (the quotes stay), so that names inside them
/// are not found.
pub(super) fn mask_literals(text: &str) -> String {
    let mut b = text.as_bytes().to_vec();
    let mut i = 0;
    while i < b.len() {
        let quote = b[i];
        if quote == b'"' || quote == b'\'' {
            i += 1;
            while i < b.len() && b[i] != quote && b[i] != b'\n' {
                if b[i] == b'\\' && b.get(i + 1).is_some_and(|c| *c != b'\n') {
                    b[i] = b' ';
                    i += 1;
                }
                b[i] = b' ';
                i += 1;
            }
        }
        i += 1;
    }
    // Every byte of a literal's characters became an ASCII space, so the
    // text is still UTF-8.
    String::from_utf8(b).unwrap_or_default()
}

/// The value of the string literals that `args` (the text after the
/// opening parenthesis) holds up to its closing parenthesis; `None` for
/// anything else.
fn c_string_argument(args: &str) -> Option<String> {
    let mut value = String::new();
    let mut rest = args.trim_start();
    let mut any = false;
    loop {
        if let Some(after) = rest.strip_prefix(')') {
            let _ = after;
            return any.then_some(value);
        }
        let inner = rest.strip_prefix('"')?;
        let close = inner.find(['"', '\\', '\n'])?;
        if inner.as_bytes()[close] != b'"' {
            return None;
        }
        value.push_str(&inner[..close]);
        any = true;
        rest = inner[close + 1..].trim_start();
    }
}

/// Whether the feature file `path` is a source whose SPDX header counts:
/// `.c`, `.h`, `.S` or `.rs`, outside `patches/`.
pub fn is_source(path: &str) -> bool {
    [".c", ".h", ".S", ".rs"]
        .iter()
        .any(|ext| path.ends_with(ext))
        && !path.starts_with("patches/")
}

/// The SPDX expressions of the sources' headers (normalized), each with the
/// first source that has it and the header's line, of the feature files
/// `paths` (`.c`, `.h`, `.S` and `.rs`, outside `patches/`), read with
/// `read`.
pub fn source_spdx(
    paths: &[String],
    read: &mut impl FnMut(&str) -> Option<String>,
) -> BTreeMap<String, (String, usize)> {
    let mut found: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for path in paths {
        if !is_source(path) {
            continue;
        }
        if let Some((spdx, line)) = read(path).as_deref().and_then(spdx_header)
            && !spdx.is_empty()
        {
            found
                .entry(normalize_spdx(&spdx))
                .or_insert_with(|| (path.clone(), line));
        }
    }
    found
}

/// The module licenses that the kernel treats as GPL-compatible
/// (`license_is_gpl_compatible`).
pub const GPL_COMPATIBLE: [&str; 6] = [
    "GPL",
    "GPL v2",
    "GPL and additional rights",
    "Dual BSD/GPL",
    "Dual MIT/GPL",
    "Dual MPL/GPL",
];

/// Whether the SPDX expression `spdx` is made of `LicenseRef-` identifiers
/// only: a license of its own, such as a proprietary one.
pub fn is_proprietary(spdx: &str) -> bool {
    let terms: Vec<&str> = spdx
        .split_whitespace()
        .map(|t| t.trim_matches(|c| c == '(' || c == ')'))
        .filter(|t| !t.is_empty() && !matches!(*t, "OR" | "AND"))
        .collect();
    !terms.is_empty() && terms.iter().all(|t| t.starts_with("LicenseRef-"))
}

/// The module licenses (`MODULE_LICENSE` strings) that a module whose
/// source is under the SPDX expression `spdx` may state: `"GPL"` and
/// `"GPL v2"` when the expression is or offers GPL-2.0; where an `OR`
/// offers another license beside it, also `"GPL and additional rights"` and
/// the `Dual …/GPL` string of that license. Empty for an expression that
/// offers no GPL-2.0.
pub fn module_licenses(spdx: &str) -> Vec<&'static str> {
    let normalized = normalize_spdx(spdx);
    let terms: Vec<&str> = normalized
        .split_whitespace()
        .map(|t| t.trim_matches(|c| c == '(' || c == ')'))
        .filter(|t| !t.is_empty())
        .collect();
    let gpl2 = |t: &str| t == "GPL-2.0-only" || t == "GPL-2.0-or-later";
    // Only `A`, or `A OR B` with GPL-2.0 one side: AND, WITH and longer
    // expressions are not mapped.
    let mut licenses = Vec::new();
    match terms.as_slice() {
        [one] if gpl2(one) => licenses.extend(["GPL", "GPL v2"]),
        [a, "OR", b] if gpl2(a) || gpl2(b) => {
            licenses.extend(["GPL", "GPL v2", "GPL and additional rights"]);
            let other = if gpl2(a) { *b } else { *a };
            if other.starts_with("BSD-") {
                licenses.push("Dual BSD/GPL");
            } else if other == "MIT" {
                licenses.push("Dual MIT/GPL");
            } else if other.starts_with("MPL-") {
                licenses.push("Dual MPL/GPL");
            }
        }
        _ => {}
    }
    licenses
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(file: &str, text: &str) -> CSource {
        CSource {
            file: file.into(),
            text: text.into(),
            part: None,
        }
    }

    #[test]
    fn c_module_lines_are_read_outside_comments_and_literals() {
        let text = "// SPDX-License-Identifier: GPL-2.0-only\n/* MODULE_LICENSE(\"no\"); */\nstatic const char *s = \"MODULE_LICENSE(\";\nMODULE_LICENSE(\"Dual BSD/GPL\");\nMODULE_AUTHOR(\"A <a@b>\");\nMODULE_AUTHOR( \"B\" \"C\" );\nMODULE_DESCRIPTION(DRV_DESC);\nMY_MODULE_LICENSE(\"x\");\n";
        let (s, unclear) = scan_c("a", &[c("a.c", text)]);
        assert_eq!(unclear, []);
        let license = s.license.unwrap();
        assert_eq!(
            (license.value.as_deref(), license.line),
            (Some("Dual BSD/GPL"), 4)
        );
        assert_eq!(
            s.authors.unwrap().value,
            Some(vec!["A <a@b>".into(), "BC".into()])
        );
        let description = s.description.unwrap();
        assert_eq!((description.value, description.line), (None, 7));

        let (escaped, _) = scan_c(
            "a",
            &[c(
                "a.c",
                "MODULE_AUTHOR(\"x\");\nMODULE_AUTHOR(\"a\\\"b\");\n",
            )],
        );
        assert_eq!(escaped.authors.unwrap().value, None);
    }

    #[test]
    fn c_module_lines_that_lunar_cannot_follow_are_unclear() {
        let lines = |unclear: &[Unclear]| {
            unclear
                .iter()
                .map(|u| (u.file.clone(), u.line))
                .collect::<Vec<_>>()
        };
        // Inside a conditional: stated (nothing is generated for it), but
        // unclear.
        let text = "#ifdef CONFIG_X\nMODULE_LICENSE(\"GPL\");\n#endif\nMODULE_AUTHOR(\"A\");\n";
        let (s, unclear) = scan_c("a", &[c("a.c", text)]);
        assert!(s.license.is_some());
        assert_eq!(lines(&unclear), [("a.c".to_string(), 2)]);
        assert!(unclear[0].message.contains("#if"));
        // A wrapper macro, over continued lines.
        let text =
            "#define MY_INFO \\\n\tMODULE_LICENSE(\"GPL\")\nMY_INFO;\nMODULE_AUTHOR(\"A\");\n";
        let (s, unclear) = scan_c("a", &[c("a.c", text)]);
        assert!(s.license.is_none());
        assert_eq!(lines(&unclear), [("a.c".to_string(), 2)]);
        // Stated twice, in two sources.
        let (_, unclear) = scan_c(
            "a",
            &[
                c("a.c", "MODULE_LICENSE(\"GPL\");\n"),
                c("b.c", "\nMODULE_LICENSE(\"GPL v2\");\n"),
            ],
        );
        assert_eq!(lines(&unclear), [("b.c".to_string(), 2)]);
        assert!(unclear[0].message.contains("a.c:1"));
        // In a part.
        let part = CSource {
            part: Some("extra".into()),
            ..c("p.c", "MODULE_DESCRIPTION(\"d\");\n")
        };
        let (s, unclear) = scan_c("a", &[part]);
        assert!(s.description.is_some());
        assert!(unclear[0].message.contains("\"extra\""));
        // Passed through another macro, either way.
        let text = "#define DROP(x)\nDROP(MODULE_LICENSE(\"GPL\"));\n#define APPLY(f, x) f(x)\nAPPLY(MODULE_AUTHOR, \"A\");\n";
        let (s, unclear) = scan_c("a", &[c("a.c", text)]);
        assert!(s.license.is_some() && s.authors.is_none());
        assert_eq!(
            lines(&unclear),
            [("a.c".to_string(), 2), ("a.c".to_string(), 4)]
        );
        // A continuation that splits the name; MODULE_INFO with their keys.
        let text = "MODULE_LIC\\\nENSE(\"GPL\");\nMODULE_INFO(intree, \"Y\");\nMODULE_INFO( license, \"GPL\");\n#undef MODULE_INFO\n";
        let (_, unclear) = scan_c("a", &[c("a.c", text)]);
        assert_eq!(
            lines(&unclear),
            [("a.c".to_string(), 1), ("a.c".to_string(), 4)]
        );
        // Brackets that only add up over both branches of an #if, and a
        // function body: the module lines after them are at file scope.
        let text = "#if X\nstatic int f(int a) {\n#else\nstatic int f(long a) {\n#endif\n\treturn g(\"(\", ')');\n}\nMODULE_LICENSE(\"GPL\");\n";
        let (s, unclear) = scan_c("a", &[c("a.c", text)]);
        assert_eq!(unclear, []);
        assert_eq!(s.license.unwrap().line, 8);
        // An #else branch starts from the nesting at the #if.
        let text =
            "#if X\nint f(void) {\n#else\nMODULE_LICENSE(\"GPL\");\nint f(void) {\n#endif\n}\n";
        let (_, unclear) = scan_c("a", &[c("a.c", text)]);
        assert_eq!(lines(&unclear), [("a.c".to_string(), 4)]);
        assert!(unclear[0].message.contains("#if"), "{unclear:?}");
        // In a header.
        let unclear = scan_c_header("a.h", "#pragma once\nMODULE_AUTHOR(\"A\");\n");
        assert_eq!(lines(&unclear), [("a.h".to_string(), 2)]);
        assert!(scan_c_header("b.h", "#include <linux/module.h>\n").is_empty());
    }

    #[test]
    fn an_empty_spdx_header_gives_no_license() {
        let paths = vec!["a.c".to_string(), "b.c".to_string()];
        let mut read = |path: &str| {
            Some(match path {
                "a.c" => "// SPDX-License-Identifier:\n".to_string(),
                _ => "// SPDX-License-Identifier: GPL-2.0\n".to_string(),
            })
        };
        let found = source_spdx(&paths, &mut read);
        assert_eq!(found.keys().collect::<Vec<_>>(), ["GPL-2.0-only"]);
    }

    #[test]
    fn module_licenses_follow_the_spdx_expression() {
        assert_eq!(module_licenses("GPL-2.0"), ["GPL", "GPL v2"]);
        assert_eq!(module_licenses("GPL-2.0+"), ["GPL", "GPL v2"]);
        assert_eq!(
            module_licenses("BSD-3-Clause OR GPL-2.0-only"),
            ["GPL", "GPL v2", "GPL and additional rights", "Dual BSD/GPL"]
        );
        assert_eq!(
            module_licenses("GPL-2.0-only OR MIT"),
            ["GPL", "GPL v2", "GPL and additional rights", "Dual MIT/GPL"]
        );
        assert!(module_licenses("MIT OR GPL-2.0-only").contains(&"GPL and additional rights"));
        assert!(!module_licenses("GPL-2.0").contains(&"GPL and additional rights"));
        assert!(module_licenses("MIT").is_empty());
        assert!(is_proprietary("LicenseRef-Proprietary"));
        assert!(is_proprietary("(LicenseRef-A OR LicenseRef-B)"));
        assert!(!is_proprietary("LicenseRef-A OR MIT"));
        assert!(!is_proprietary(""));
        assert!(module_licenses("GPL-2.0-only WITH Linux-syscall-note").is_empty());
    }
}
