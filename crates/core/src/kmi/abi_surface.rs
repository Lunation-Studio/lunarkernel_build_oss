// SPDX-License-Identifier: Apache-2.0
//! The ABI surface golden of a feature, `abi/surface.txt`: one line per interface node
//! that the feature's C and Rust sources create with a call this scan knows, as
//! `<kind>\t<path>\t<mode>`, sorted. `lunar vendor bless` writes the file; `lunar vendor
//! check` compares it with the sources (`E-ABI`). A feature without such nodes has no
//! file.
//!
//! The scan is simple and predictable: it reads fixed node-creating calls, takes only
//! literal names and modes, and resolves a parent directory only within the same file,
//! through a variable that one recognised call with a literal name assigns once. A parent
//! it cannot resolve is written `?/`. Forms it does not recognise are left out; the
//! hand-written `[abi]` list and `W-ABI` cover them.
//!
//! - `<kind>` is `proc`, `sysctl`, `debugfs`, `sysfs`, `dev`, `cgroup`, `param`,
//!   `netlink`, `genl` or `ioctl`.
//! - `<path>` is relative to the root of its kind (`/proc/`, `/proc/sys/`,
//!   `/sys/kernel/debug/`, `/sys/`, `/dev/`, the cgroup directory, the module's
//!   `parameters/`); a directory ends with `/`. A `netlink` path is the protocol number,
//!   a `genl` path the family name, an `ioctl` path the command's name (`-` without one).
//! - `<mode>` is an octal literal (`0644`), the macro form `rw`, `ro` or `wo`, a `genl`
//!   version `v<N>`, an `ioctl` value (`0x...`, `?` when it cannot be computed), or `-`.

use std::collections::{BTreeMap, BTreeSet};

use lunar_plugin_api::scan::{AbiFacts, RustCrates, RustParams};

use crate::build::manifest::legacy::blank_comments;
use crate::build::manifest::objects::BuildSpec;
use crate::build::manifest::params;
use crate::build::problem::line_of;

/// The golden, relative to the feature directory.
pub const FILE: &str = "abi/surface.txt";
/// The first line of the golden, after `# `.
pub const MARKER: &str = crate::generated_marker!("run \"lunar vendor bless\" to regenerate");
/// The kinds of node, in no particular order.
pub const KINDS: &[&str] = &[
    "proc", "sysctl", "debugfs", "sysfs", "dev", "cgroup", "param", "netlink", "genl", "ioctl",
];

/// One node of the surface.
pub use lunar_plugin_api::scan::Node;

/// How lunar makes and prints a [`Node`].
pub trait NodeExt {
    fn new(kind: &str, path: impl Into<String>, mode: impl Into<String>) -> Self;

    /// The line of the golden, without its newline.
    fn row(&self) -> String;
}

impl NodeExt for Node {
    fn new(kind: &str, path: impl Into<String>, mode: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            path: path.into(),
            mode: mode.into(),
        }
    }

    fn row(&self) -> String {
        format!("{}\t{}\t{}", self.kind, self.path, self.mode)
    }
}

/// Where the scan found a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub node: Node,
    /// Relative to the feature directory.
    pub file: String,
    pub line: usize,
}

/// One line of the golden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenLine {
    pub node: Node,
    /// The 1-based line in the file.
    pub line: usize,
}

/// The lines of a golden, and what is wrong with the others as (line, message).
pub type Parsed = (Vec<GoldenLine>, Vec<(usize, String)>);

/// The lines of the golden `text`, and what is wrong with the others as (line,
/// message). The golden is laid out as `lunar vendor bless` writes it ([`render`]): the
/// generated header `# ` [`MARKER`] as the first line, then one row per node, sorted,
/// each once, and no other line.
pub fn parse(text: &str) -> Parsed {
    let mut lines: Vec<GoldenLine> = Vec::new();
    let mut errors = Vec::new();
    let header = format!("# {MARKER}");
    if text.lines().next() != Some(header.as_str()) {
        errors.push((
            1,
            format!("the first line is not the generated header {header:?}"),
        ));
    }
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        if raw.trim().is_empty() || raw.starts_with('#') {
            if number > 1 {
                errors.push((
                    number,
                    format!("{raw:?} is not a row; the golden holds the header and its rows only"),
                ));
            }
            continue;
        }
        let fields: Vec<&str> = raw.split('\t').collect();
        let [kind, path, mode] = fields[..] else {
            errors.push((
                number,
                format!("{raw:?} is not <kind><TAB><path><TAB><mode>"),
            ));
            continue;
        };
        if !KINDS.contains(&kind) {
            errors.push((
                number,
                format!("{kind:?} is not a kind ({})", KINDS.join(", ")),
            ));
            continue;
        }
        if path.is_empty() || mode.is_empty() || path.contains(' ') || mode.contains(' ') {
            errors.push((number, format!("{raw:?} has an empty field or a space")));
            continue;
        }
        let node = Node::new(kind, path, mode);
        match lines.last() {
            Some(last) if last.node == node => {
                errors.push((number, format!("{} is listed twice", node.row())));
                continue;
            }
            Some(last) if node < last.node => {
                errors.push((
                    number,
                    format!("{} is out of order; rows are sorted", node.row()),
                ));
                if lines.iter().any(|l| l.node == node) {
                    continue;
                }
            }
            _ => {}
        }
        lines.push(GoldenLine { node, line: number });
    }
    errors.sort();
    (lines, errors)
}

/// The text of the golden for `nodes`; `None` for no nodes, which have no file.
pub fn render(nodes: &BTreeSet<Node>) -> Option<String> {
    if nodes.is_empty() {
        return None;
    }
    let mut text = format!("# {MARKER}\n");
    for node in nodes {
        text.push_str(&node.row());
        text.push('\n');
    }
    Some(text)
}

/// Every node that the sources of a feature create (`paths`, relative to the feature
/// directory; files under `patches/` are skipped): the C sources read with `read`, the
/// Rust ones as the facts `abi` give them, with the module parameters of
/// [`params::declarations`] (`build` is the feature's build spec, `rust` and `crates`
/// the facts of its Rust parameters). In file and offset order: C, then Rust, then the
/// parameters.
pub fn scan(
    paths: &[String],
    build: Option<&BuildSpec>,
    abi: &AbiFacts,
    rust: &RustParams,
    crates: &RustCrates,
    mut read: impl FnMut(&str) -> Option<String>,
) -> Vec<Site> {
    let mut c_files = Vec::new();
    for path in paths {
        if path.starts_with("patches/") {
            continue;
        }
        if !(path.ends_with(".c") || path.ends_with(".h")) {
            continue;
        }
        let Some(text) = read(path) else {
            continue;
        };
        c_files.push((path.clone(), blank_comments(&text)));
    }
    let mut sites = Vec::new();
    let defines = c_defines(&c_files);
    let sizes = c_struct_sizes(&c_files);
    for (path, code) in &c_files {
        let mut found = Vec::new();
        scan_c(code, &defines, &sizes, &mut found);
        sites.extend(found.into_iter().map(|(offset, node)| Site {
            node,
            file: path.clone(),
            line: line_of(code, offset),
        }));
    }
    for path in paths.iter().filter(|p| !p.starts_with("patches/")) {
        let Some(file) = abi.files.iter().find(|f| f.path == *path) else {
            continue;
        };
        sites.extend(file.nodes.iter().map(|found| Site {
            node: found.node.clone(),
            file: path.clone(),
            line: found.line as usize,
        }));
    }
    for (path, _, declared) in params::declarations(paths, build, rust, crates, read) {
        let mode = declared.perm.map_or_else(|| "-".to_string(), octal);
        sites.push(Site {
            node: Node::new("param", declared.name, mode),
            file: path,
            line: declared.line,
        });
    }
    sites.retain(|site| valid_field(&site.node.path) && valid_field(&site.node.mode));
    sites
}

/// Whether `text` can stand in a field of the golden.
fn valid_field(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn octal(mode: i64) -> String {
    format!("0{mode:03o}")
}

// ---------------------------------------------------------------------------------------
// Lexing helpers. They work on code whose comments are blanked; string and character
// literals are kept.

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The end (exclusive) of the literal that starts at the quote `at`. A `'` that does not
/// open a character literal (a Rust lifetime or label) is one byte.
fn literal_end(b: &[u8], at: usize) -> usize {
    let quote = b[at];
    if quote == b'\'' {
        match b.get(at + 1) {
            Some(b'\\') => {}
            Some(_) if b.get(at + 2) == Some(&b'\'') => return at + 3,
            _ => return at + 1,
        }
    }
    let mut i = at + 1;
    while i < b.len() && b[i] != quote {
        if b[i] == b'\\' {
            i += 1;
        }
        if quote == b'\'' && b.get(i) == Some(&b'\n') {
            return at + 1;
        }
        i += 1;
    }
    (i + 1).min(b.len())
}

/// The index of the bracket that closes the one at `open`, skipping literals.
fn close_of(code: &str, open: usize) -> Option<usize> {
    let b = code.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                i = literal_end(b, i);
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The arguments of the bracketed list that opens at `open` (split at commas outside
/// brackets and literals, trimmed), and the index of its closing bracket.
fn args_at(code: &str, open: usize) -> Option<(Vec<&str>, usize)> {
    let close = close_of(code, open)?;
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = open + 1;
    let mut i = open + 1;
    while i < close {
        match b[i] {
            b'"' | b'\'' => {
                i = literal_end(b, i);
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(code[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let last = code[start..close].trim();
    if !last.is_empty() || !out.is_empty() {
        out.push(last);
    }
    Some((out, close))
}

/// One identifier outside literals: its start and end.
fn identifiers(code: &str) -> Vec<(usize, usize)> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                // A Rust `c"..."` or `b"..."` prefix is an identifier byte before the quote;
                // either way the literal is skipped.
                i = literal_end(b, i);
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len() && is_ident_byte(b[i]) {
                    i += 1;
                }
                // `c"..."`: the prefix belongs to the literal.
                if b.get(i) == Some(&b'"') && i - start == 1 {
                    continue;
                }
                out.push((start, i));
            }
            c if c.is_ascii_digit() => {
                while i < b.len() && (is_ident_byte(b[i]) || b[i] == b'.') {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    out
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// A call: the identifier `name` at `at` and its arguments. A Rust turbofish (`name::<T>(`) and a macro bang (`name!(`) are allowed
/// between the name and the parenthesis.
struct Call<'a> {
    name: &'a str,
    at: usize,
    args: Vec<&'a str>,
}

fn calls(code: &str) -> Vec<Call<'_>> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    for (start, end) in identifiers(code) {
        let mut i = skip_ws(b, end);
        if code[i..].starts_with("::<") {
            let Some(close) = angle_close(code, i + 2) else {
                continue;
            };
            i = skip_ws(b, close + 1);
        }
        if b.get(i) == Some(&b'!') {
            i = skip_ws(b, i + 1);
        }
        if b.get(i) != Some(&b'(') {
            continue;
        }
        if let Some((args, _)) = args_at(code, i) {
            out.push(Call {
                name: &code[start..end],
                at: start,
                args,
            });
        }
    }
    out
}

fn angle_close(code: &str, open: usize) -> Option<usize> {
    let b = code.as_bytes();
    let mut depth = 0usize;
    for (i, c) in b.iter().enumerate().skip(open) {
        match c {
            b'<' => depth += 1,
            b'>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            b';' | b'{' | b'}' => return None,
            _ => {}
        }
    }
    None
}

/// The text of a C string literal that is the whole of `arg`.
fn c_string(arg: &str) -> Option<String> {
    let arg = arg.trim();
    let inner = arg.strip_prefix('"')?.strip_suffix('"')?;
    if inner.contains('"') || inner.contains('\\') {
        return None;
    }
    Some(inner.to_string())
}

/// An integer literal (C or Rust), with suffixes and `_` separators.
pub(crate) fn int_literal(text: &str) -> Option<u64> {
    let text = text.trim().replace('_', "");
    let lower = text.to_ascii_lowercase();
    let (digits, radix) = if let Some(hex) = lower.strip_prefix("0x") {
        (hex.to_string(), 16)
    } else if let Some(oct) = lower.strip_prefix("0o") {
        (oct.to_string(), 8)
    } else if let Some(bin) = lower.strip_prefix("0b") {
        (bin.to_string(), 2)
    } else if lower.len() > 1 && lower.starts_with('0') {
        (lower[1..].to_string(), 8)
    } else {
        (lower.clone(), 10)
    };
    let digits = strip_rust_suffix(&digits);
    let digits = digits.trim_end_matches(['u', 'l']);
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

fn strip_rust_suffix(digits: &str) -> &str {
    for suffix in [
        "usize", "isize", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64",
    ] {
        if let Some(rest) = digits.strip_suffix(suffix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    digits
}

/// The mode of the argument `arg`: an octal literal (C `0644`, Rust `0o644`) as `0644`,
/// otherwise `-`.
fn mode_of(arg: &str, rust: bool) -> String {
    let arg = arg.trim().replace('_', "");
    let digits = if rust {
        arg.strip_prefix("0o").map(strip_rust_suffix)
    } else {
        arg.strip_prefix('0').filter(|_| arg.len() > 1)
    };
    match digits.map(|d| i64::from_str_radix(d, 8)) {
        Some(Ok(mode)) => octal(mode),
        _ => "-".to_string(),
    }
}

/// The text after `=` of the only assignment of `target` in `code` (up to the `;` or the
/// `,` that ends it), when `target` is assigned exactly once.
fn single_assignment<'a>(code: &'a str, target: &str) -> Option<&'a str> {
    let b = code.as_bytes();
    let mut found = None;
    let mut count = 0;
    let mut from = 0;
    while let Some(pos) = code[from..].find(target) {
        let at = from + pos;
        from = at + target.len();
        if at > 0 {
            let before = b[at - 1];
            if is_ident_byte(before) || before == b'.' || before == b'>' {
                continue;
            }
        }
        if b.get(from).is_some_and(|c| is_ident_byte(*c)) {
            continue;
        }
        let mut i = skip_ws(b, from);
        // An array element (`dirs[i] = ...`) is not this variable.
        if b.get(i) == Some(&b'[') {
            continue;
        }
        if b.get(i) != Some(&b'=') || b.get(i + 1) == Some(&b'=') {
            continue;
        }
        i += 1;
        count += 1;
        found = Some(i);
    }
    if count != 1 {
        return None;
    }
    let start = found?;
    let mut depth = 0usize;
    let mut i = start;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                i = literal_end(b, i);
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            b';' | b',' if depth == 0 => break,
            _ => {}
        }
        i += 1;
    }
    Some(code[start..i].trim())
}

/// `rhs` without leading C casts such as `(struct kobject *)`.
fn strip_casts(mut rhs: &str) -> &str {
    loop {
        let trimmed = rhs.trim_start();
        if trimmed.starts_with('(')
            && let Some(close) = close_of(trimmed, 0)
        {
            let inner = &trimmed[1..close];
            if inner.contains('*') && !inner.contains('(') {
                rhs = &trimmed[close + 1..];
                continue;
            }
        }
        return trimmed;
    }
}

/// The outermost brace blocks of `code` (the bodies of its C functions and the
/// initializers at file scope): the offsets of their braces, in order. The walk stops at
/// an unbalanced brace.
fn c_bodies(code: &str) -> Vec<(usize, usize)> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                i = literal_end(b, i);
                continue;
            }
            b'{' => {
                let Some(close) = close_of(code, i) else {
                    break;
                };
                out.push((i, close));
                i = close + 1;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// The body of the C function around the offset `at`, of the blocks `bodies`
/// ([`c_bodies`]): the outermost brace block that holds it; empty when `at` is at file
/// scope. A parent is resolved only there.
fn c_body<'a>(code: &'a str, bodies: &[(usize, usize)], at: usize) -> &'a str {
    let after = bodies.partition_point(|(open, _)| *open < at);
    match after.checked_sub(1).map(|i| bodies[i]) {
        Some((open, close)) if at < close => &code[open..=close],
        _ => "",
    }
}

// ---------------------------------------------------------------------------------------
// C.

/// The `#define`s of the feature's C files with a single-token value, joined across
/// `\`-continued lines: name to value.
fn c_defines(files: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (_, code) in files {
        for (_, _, directive) in directives(code) {
            let Some(rest) = directive.trim_start().strip_prefix('#') else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix("define") else {
                continue;
            };
            if !rest.starts_with(char::is_whitespace) {
                continue;
            }
            let rest = rest.trim();
            let name_end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if rest[name_end..].starts_with('(') {
                continue;
            }
            let (name, value) = rest.split_at(name_end);
            out.insert(name.to_string(), value.trim().to_string());
        }
    }
    out
}

/// The preprocessor directives of `code`, with `\`-continued lines joined: (start,
/// end, text).
fn directives(code: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut offset = 0;
    let mut current: Option<(usize, String)> = None;
    for line in code.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        match current.as_mut() {
            Some((_, text)) => text.push_str(body.trim_end_matches('\\')),
            None if body.trim_start().starts_with('#') => {
                current = Some((offset, body.trim_end_matches('\\').to_string()));
            }
            None => {}
        }
        offset += line.len();
        if !body.ends_with('\\')
            && let Some((start, text)) = current.take()
        {
            out.push((start, offset, text));
        }
    }
    if let Some((start, text)) = current {
        out.push((start, offset, text));
    }
    out
}

/// The sizes of `struct X` that a C file of the feature asserts with
/// `static_assert(sizeof(struct X) == N)`, `_Static_assert(...)` or
/// `BUILD_BUG_ON(sizeof(struct X) != N)`.
fn c_struct_sizes(files: &[(String, String)]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for (_, code) in files {
        for call in calls(code) {
            let negated = match call.name {
                "static_assert" | "_Static_assert" => false,
                "BUILD_BUG_ON" => true,
                _ => continue,
            };
            let Some(condition) = call.args.first() else {
                continue;
            };
            let op = if negated { "!=" } else { "==" };
            let Some((left, right)) = condition.split_once(op) else {
                continue;
            };
            let Some(inner) = left
                .trim()
                .strip_prefix("sizeof")
                .map(str::trim)
                .and_then(|s| s.strip_prefix('('))
                .and_then(|s| s.strip_suffix(')'))
            else {
                continue;
            };
            let Some(tag) = inner.trim().strip_prefix("struct") else {
                continue;
            };
            if let Some(size) = int_literal(right) {
                out.insert(tag.trim().to_string(), size);
            }
        }
    }
    out
}

/// The parent families of C: the calls that create a directory, with the positions of
/// their name and parent arguments, and the roots their parent may name.
struct Family {
    dirs: &'static [(&'static str, usize, usize)],
    roots: &'static [(&'static str, &'static str)],
}

const PROC: Family = Family {
    dirs: &[
        ("proc_mkdir", 0, 1),
        ("proc_mkdir_mode", 0, 2),
        ("proc_mkdir_data", 0, 2),
    ],
    roots: &[("NULL", ""), ("0", "")],
};

const DEBUGFS: Family = Family {
    dirs: &[("debugfs_create_dir", 0, 1)],
    roots: &[("NULL", ""), ("0", "")],
};

const SYSFS: Family = Family {
    dirs: &[("kobject_create_and_add", 0, 1)],
    roots: &[
        ("NULL", ""),
        ("kernel_kobj", "kernel/"),
        ("mm_kobj", "kernel/mm/"),
        ("power_kobj", "power/"),
        ("fs_kobj", "fs/"),
        ("firmware_kobj", "firmware/"),
    ],
};

impl Family {
    /// The directory (ending with `/`, empty for the root) that the parent expression
    /// `parent` names in `code`, the body of the function that uses it ([`c_body`]);
    /// `?/` when it cannot be resolved.
    fn parent(&self, code: &str, parent: &str, depth: usize) -> String {
        let parent = parent.trim();
        if let Some((_, root)) = self.roots.iter().find(|(name, _)| *name == parent) {
            return root.to_string();
        }
        if depth > 8 || parent.is_empty() {
            return "?/".to_string();
        }
        let Some(rhs) = single_assignment(code, parent) else {
            return "?/".to_string();
        };
        let rhs = strip_casts(rhs);
        match calls(rhs).first() {
            Some(call) if call.at == 0 => self
                .dir_of(code, call, depth + 1)
                .unwrap_or_else(|| "?/".to_string()),
            _ => "?/".to_string(),
        }
    }

    /// The path of the directory that `call` creates, its parent resolved in `code` (the
    /// function body of `call`);
    /// `None` when `call` creates no directory of this family or its name is not a
    /// literal.
    fn dir_of(&self, code: &str, call: &Call<'_>, depth: usize) -> Option<String> {
        let (_, name_at, parent_at) = self.dirs.iter().find(|(n, _, _)| *n == call.name)?;
        let name = c_string(call.args.get(*name_at)?)?;
        let parent = call.args.get(*parent_at)?;
        Some(format!("{}{name}/", self.parent(code, parent, depth)))
    }
}

/// The C forms that create a sysfs attribute from an identifier, with the mode their
/// suffix implies (`None`: the mode is the second argument).
fn attr_macro(name: &str) -> Option<Option<&'static str>> {
    let suffix = [
        "DEVICE_ATTR",
        "DRIVER_ATTR",
        "CLASS_ATTR",
        "BUS_ATTR",
        "__ATTR",
    ]
    .iter()
    .find_map(|base| name.strip_prefix(base))?;
    Some(match suffix {
        "" | "_RW_MODE" | "_RO_MODE" => None,
        "_RW" => Some("rw"),
        "_RO" => Some("ro"),
        "_WO" => Some("wo"),
        "_ADMIN_RW" => Some("admin-rw"),
        "_ADMIN_RO" => Some("admin-ro"),
        _ => return None,
    })
}

/// The mode of the attributes of a wrapper macro: fixed by its body, or one of its
/// parameters.
enum WrapperMode {
    Fixed(String),
    Param(usize),
}

/// A function-like `#define` of the file whose body defines a sysfs attribute
/// ([`attr_macro`]) named by one of its parameters.
struct Wrapper {
    /// The parameter that names the attribute.
    name: usize,
    mode: WrapperMode,
}

fn attr_wrappers(directives: &[(usize, usize, String)]) -> BTreeMap<String, Wrapper> {
    let mut out = BTreeMap::new();
    for (_, _, text) in directives {
        let rest = text.trim_start().trim_start_matches('#').trim_start();
        let Some(rest) = rest.strip_prefix("define") else {
            continue;
        };
        let rest = rest.trim_start();
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let (macro_name, tail) = rest.split_at(end);
        if !tail.starts_with('(') {
            continue;
        }
        let Some((params, close)) = args_at(tail, 0) else {
            continue;
        };
        let body = &tail[close + 1..];
        for call in calls(body) {
            let Some(implied) = attr_macro(call.name) else {
                continue;
            };
            let Some(name) = call
                .args
                .first()
                .and_then(|a| params.iter().position(|p| p == a))
            else {
                continue;
            };
            let mode = match implied {
                Some(mode) => WrapperMode::Fixed(mode.to_string()),
                None => {
                    let written = call.args.get(1).copied().unwrap_or("");
                    match params.iter().position(|p| *p == written) {
                        Some(at) => WrapperMode::Param(at),
                        None => WrapperMode::Fixed(mode_of(written, false)),
                    }
                }
            };
            out.insert(macro_name.to_string(), Wrapper { name, mode });
            break;
        }
    }
    out
}

/// The initializers `struct <tag> <name>[...] = { ... }` of `code`: (offset of the
/// declaration, the elements: the brace groups of an array, or the one struct).
fn initializers<'a>(code: &'a str, tag: &str) -> Vec<(usize, Vec<&'a str>)> {
    let b = code.as_bytes();
    let needle = format!("struct {tag}");
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(pos) = code[from..].find(&needle) {
        let at = from + pos;
        from = at + needle.len();
        if (at > 0 && is_ident_byte(b[at - 1])) || b.get(from).is_some_and(|c| is_ident_byte(*c)) {
            continue;
        }
        // The declarator, then `=` and `{`, with nothing that ends a declaration between.
        let Some(eq) = code[from..]
            .find(['=', ';', '(', '{', ')'])
            .map(|e| from + e)
        else {
            continue;
        };
        if b[eq] != b'=' {
            continue;
        }
        let declarator = code[from..eq].trim();
        let array = declarator.contains('[');
        if declarator.is_empty() || declarator.starts_with('*') {
            continue;
        }
        let open = skip_ws(b, eq + 1);
        if b.get(open) != Some(&b'{') {
            continue;
        }
        let Some((items, _)) = args_at(code, open) else {
            continue;
        };
        let elements = if array {
            items
                .into_iter()
                .filter(|item| item.starts_with('{') && item.ends_with('}'))
                .collect()
        } else {
            vec![&code[open..=close_of(code, open).unwrap_or(open)]]
        };
        out.push((at, elements));
    }
    out
}

/// The designated fields `.field = value` of the brace group `element`.
fn fields(element: &str) -> BTreeMap<&str, &str> {
    let mut out = BTreeMap::new();
    if let Some((items, _)) = args_at(element, 0) {
        for item in items {
            if let Some(rest) = item.strip_prefix('.')
                && let Some((field, value)) = rest.split_once('=')
            {
                out.insert(field.trim(), value.trim());
            }
        }
    }
    out
}

/// The integer that `text` denotes: a literal, a character literal, or a `#define` of
/// the feature that resolves to one.
fn c_int(text: &str, defines: &BTreeMap<String, String>, depth: usize) -> Option<u64> {
    let text = text.trim();
    let text = text
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(text)
        .trim();
    if let Some(c) = text.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
        let mut chars = c.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii() => Some(c as u64),
            _ => None,
        };
    }
    if let Some(value) = int_literal(text) {
        return Some(value);
    }
    if depth < 8
        && let Some(value) = defines.get(text)
    {
        return c_int(value, defines, depth + 1);
    }
    None
}

/// The size of the C type `ty`: a scalar of known size, a pointer, a `struct` whose size
/// the feature asserts, or an array of one of these; `None` otherwise.
fn c_size(
    ty: &str,
    defines: &BTreeMap<String, String>,
    sizes: &BTreeMap<String, u64>,
) -> Option<u64> {
    let ty = ty.split_whitespace().collect::<Vec<_>>().join(" ");
    if ty.ends_with('*') {
        return Some(8);
    }
    if let Some(open) = ty.find('[') {
        let count = c_int(ty[open + 1..].strip_suffix(']')?, defines, 0)?;
        return Some(c_size(&ty[..open], defines, sizes)? * count);
    }
    let ty = ty.strip_prefix("const ").unwrap_or(&ty);
    if let Some(tag) = ty.strip_prefix("struct ") {
        return sizes.get(tag.trim()).copied();
    }
    Some(match ty {
        "u8" | "s8" | "__u8" | "__s8" | "char" | "signed char" | "unsigned char" | "uint8_t"
        | "int8_t" | "bool" => 1,
        "u16" | "s16" | "__u16" | "__s16" | "short" | "unsigned short" | "uint16_t" | "int16_t" => {
            2
        }
        "u32" | "s32" | "__u32" | "__s32" | "int" | "unsigned int" | "unsigned" | "uint32_t"
        | "int32_t" => 4,
        "u64" | "s64" | "__u64" | "__s64" | "long" | "unsigned long" | "long long"
        | "unsigned long long" | "size_t" | "uint64_t" | "int64_t" | "__kernel_size_t" => 8,
        _ => return None,
    })
}

/// The ioctl number `_IO*(magic, nr[, type])` of the `#define` text `body` (after the
/// name); `Some(None)` when it cannot be computed.
fn c_ioctl(
    body: &str,
    defines: &BTreeMap<String, String>,
    sizes: &BTreeMap<String, u64>,
) -> Option<Option<u64>> {
    let body = body.trim();
    let open = body.find('(')?;
    let dir: u64 = match body[..open].trim() {
        "_IO" => 0,
        "_IOW" => 1,
        "_IOR" => 2,
        "_IOWR" => 3,
        _ => return None,
    };
    let (args, close) = args_at(body, open)?;
    if !body[close + 1..].trim().is_empty() {
        return None;
    }
    let value = (|| {
        let magic = c_int(args.first()?, defines, 0)?;
        let nr = c_int(args.get(1)?, defines, 0)?;
        let size = match (dir, args.get(2)) {
            (0, None) => 0,
            (0, Some(_)) | (_, None) => return None,
            (_, Some(ty)) => c_size(ty, defines, sizes)?,
        };
        if magic > 0xff || nr > 0xff || size >= 1 << 14 {
            return None;
        }
        Some(dir << 30 | size << 16 | magic << 8 | nr)
    })();
    Some(value)
}

fn hex(value: u64) -> String {
    format!("0x{value:x}")
}

fn scan_c(
    code: &str,
    defines: &BTreeMap<String, String>,
    sizes: &BTreeMap<String, u64>,
    out: &mut Vec<(usize, Node)>,
) {
    let directives = directives(code);
    let in_directive = |at: usize| directives.iter().any(|(s, e, _)| (*s..*e).contains(&at));
    for (start, _, text) in &directives {
        let rest = text.trim_start().trim_start_matches('#').trim_start();
        let Some(rest) = rest.strip_prefix("define") else {
            continue;
        };
        let rest = rest.trim_start();
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let (name, body) = rest.split_at(end);
        if name.is_empty() || body.starts_with('(') {
            continue;
        }
        if let Some(value) = c_ioctl(body, defines, sizes) {
            out.push((
                *start,
                Node::new("ioctl", name, value.map_or_else(|| "?".to_string(), hex)),
            ));
        }
    }
    let wrappers = attr_wrappers(&directives);
    let bodies = c_bodies(code);
    for call in calls(code) {
        if in_directive(call.at) {
            continue;
        }
        let arg = |i: usize| call.args.get(i).copied().unwrap_or("");
        let body = c_body(code, &bodies, call.at);
        if let Some(wrapper) = wrappers.get(call.name) {
            let leaf = arg(wrapper.name);
            if !leaf.is_empty() && leaf.bytes().all(is_ident_byte) {
                let mode = match &wrapper.mode {
                    WrapperMode::Fixed(mode) => mode.clone(),
                    WrapperMode::Param(at) => mode_of(arg(*at), false),
                };
                out.push((call.at, Node::new("sysfs", format!("?/{leaf}"), mode)));
            }
            continue;
        }
        let node = match call.name {
            name if name.starts_with("proc_create") => c_string(arg(0)).map(|leaf| {
                Node::new(
                    "proc",
                    format!("{}{leaf}", PROC.parent(body, arg(2), 0)),
                    mode_of(arg(1), false),
                )
            }),
            "proc_mkdir" | "proc_mkdir_mode" | "proc_mkdir_data" => {
                PROC.dir_of(body, &call, 0).map(|path| {
                    let mode = if call.name == "proc_mkdir" {
                        "-".to_string()
                    } else {
                        mode_of(arg(1), false)
                    };
                    Node::new("proc", path, mode)
                })
            }
            "proc_symlink" => c_string(arg(0)).map(|leaf| {
                Node::new(
                    "proc",
                    format!("{}{leaf}", PROC.parent(body, arg(1), 0)),
                    "-",
                )
            }),
            "debugfs_create_dir" => DEBUGFS
                .dir_of(body, &call, 0)
                .map(|path| Node::new("debugfs", path, "-")),
            "debugfs_create_symlink" => c_string(arg(0)).map(|leaf| {
                Node::new(
                    "debugfs",
                    format!("{}{leaf}", DEBUGFS.parent(body, arg(1), 0)),
                    "-",
                )
            }),
            name if name.starts_with("debugfs_create_") => c_string(arg(0)).map(|leaf| {
                Node::new(
                    "debugfs",
                    format!("{}{leaf}", DEBUGFS.parent(body, arg(2), 0)),
                    mode_of(arg(1), false),
                )
            }),
            "kobject_create_and_add" => SYSFS
                .dir_of(body, &call, 0)
                .map(|path| Node::new("sysfs", path, "-")),
            "register_sysctl" | "register_sysctl_init" | "register_sysctl_sz" => {
                let Some(path) = c_string(arg(0)) else {
                    continue;
                };
                let table = arg(1).trim().trim_start_matches('&').trim();
                let entries = c_sysctl_table(code, table);
                if entries.is_empty() {
                    out.push((call.at, Node::new("sysctl", format!("{path}/"), "-")));
                }
                for (leaf, mode) in entries {
                    out.push((call.at, Node::new("sysctl", format!("{path}/{leaf}"), mode)));
                }
                continue;
            }
            "lunar_stats_dir_get" if code.contains("lunar_stats_file_add") => c_string(arg(0))
                .zip(c_string(arg(1)))
                .map(|(a, b)| Node::new("sysfs", format!("kernel/lunar/{a}/{b}/stats"), "-")),
            "device_create" if call.args.len() == 5 => c_string(arg(4))
                .filter(|name| !name.contains('%'))
                .map(|name| Node::new("dev", name, "-")),
            "netlink_kernel_create" => {
                c_int(arg(1), defines, 0).map(|proto| Node::new("netlink", proto.to_string(), "-"))
            }
            name => match attr_macro(name) {
                Some(implied) => {
                    let leaf = arg(0);
                    if leaf.is_empty() || !leaf.bytes().all(is_ident_byte) {
                        continue;
                    }
                    let mode = implied.map_or_else(|| mode_of(arg(1), false), str::to_string);
                    Some(Node::new("sysfs", format!("?/{leaf}"), mode))
                }
                None => None,
            },
        };
        if let Some(node) = node {
            out.push((call.at, node));
        }
    }
    for (at, elements) in initializers(code, "miscdevice") {
        for element in elements {
            let fields = fields(element);
            if let Some(name) = fields.get("name").and_then(|n| c_string(n)) {
                let mode = fields
                    .get("mode")
                    .map_or("-".to_string(), |m| mode_of(m, false));
                out.push((at, Node::new("dev", name, mode)));
            }
        }
    }
    for (at, elements) in initializers(code, "cftype") {
        for element in elements {
            if let Some(name) = fields(element).get("name").and_then(|n| c_string(n)) {
                out.push((at, Node::new("cgroup", name, "-")));
            }
        }
    }
    for (at, elements) in initializers(code, "genl_family") {
        for element in elements {
            let fields = fields(element);
            if let Some(name) = fields.get("name").and_then(|n| c_string(n)) {
                let version = fields
                    .get("version")
                    .and_then(|v| c_int(v, defines, 0))
                    .map_or("-".to_string(), |v| format!("v{v}"));
                out.push((at, Node::new("genl", name, version)));
            }
        }
    }
}

/// The entries (`.procname`, `.mode`) of the `struct ctl_table <table>[]` of `code`.
fn c_sysctl_table(code: &str, table: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if table.is_empty() || !table.bytes().all(is_ident_byte) {
        return out;
    }
    for (at, elements) in initializers(code, "ctl_table") {
        let declarator = &code[at + "struct ctl_table".len()..];
        let name_end = declarator
            .trim_start()
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(0);
        if &declarator.trim_start()[..name_end] != table {
            continue;
        }
        for element in elements {
            let fields = fields(element);
            if let Some(name) = fields.get("procname").and_then(|n| c_string(n)) {
                let mode = fields
                    .get("mode")
                    .map_or("-".to_string(), |m| mode_of(m, false));
                out.push((name, mode));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// The hand-written `[abi]` list.

/// The leaf name of a hand-written `[abi]` entry of `kind` (`sysfs`, `proc`, `debugfs`,
/// `cgroup`, `dev` or `netlink`): the last path component of the path before any note
/// (` (...)`, `: ...`, ` -> ...`); for `cgroup` the file name after the controller
/// prefix (`memory.x` is `x`); for `netlink` the first word.
pub fn hand_leaf(kind: &str, entry: &str) -> Option<String> {
    let entry = entry.trim();
    if kind == "netlink" {
        return entry.split_whitespace().next().map(str::to_string);
    }
    let mut path = entry;
    for note in [" (", ": ", " -> ", " "] {
        if let Some(at) = path.find(note) {
            path = &path[..at];
        }
    }
    let path = path.trim().trim_end_matches('/');
    let leaf = path.rsplit('/').next().unwrap_or(path);
    let leaf = match kind {
        "cgroup" => leaf.split_once('.').map_or(leaf, |(_, rest)| rest),
        _ => leaf,
    };
    (!leaf.is_empty()).then(|| leaf.to_string())
}

/// The text of the source or patch `path` (contents `text`) that may stand as evidence
/// for a hand-written entry: a source with its comments blanked, or the added and context
/// lines of the hunks of a patch (its removed lines are gone once it applies).
pub fn evidence(path: &str, text: &str) -> String {
    if !path.ends_with(".patch") {
        return blank_comments(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut hunk = false;
    for line in text.lines() {
        if line.starts_with("diff ") {
            hunk = false;
        } else if line.starts_with("@@") {
            hunk = true;
        } else if hunk && let Some(kept) = line.strip_prefix(['+', ' ']) {
            out.push_str(kept);
        }
        out.push('\n');
    }
    blank_comments(&out)
}

/// The text of `line` with its quoted string and character literals blanked, so that a
/// number in a message is not read as a literal of the code.
fn without_quoted(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < b.len() {
        if matches!(b[i], b'"' | b'\'') {
            let end = literal_end(b, i);
            if end > i + 1 {
                out.push_str(&" ".repeat(end - i));
                i = end;
                continue;
            }
        }
        let next = line[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&line[i..i + next]);
        i += next;
    }
    out
}

/// The values of the integer literals of `text` (decimal, hex, octal or binary, with
/// C or Rust suffixes and `_` separators), outside quoted literals.
pub fn int_literals(text: &str) -> BTreeSet<u64> {
    let text = &text
        .lines()
        .map(without_quoted)
        .collect::<Vec<_>>()
        .join("\n");
    let b = text.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() || (i > 0 && (is_ident_byte(b[i - 1]) || b[i - 1] == b'.')) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < b.len() && is_ident_byte(b[j]) {
            j += 1;
        }
        if let Some(value) = int_literal(&text[i..j]) {
            out.insert(value);
        }
        i = j;
    }
    out
}

/// The contents of the double-quoted string literals of `text` (a source or patch as
/// [`evidence`] gives it), without escapes resolved and without a trailing `\0`.
pub fn string_literals(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\'' => i = literal_end(b, i),
                b'"' => {
                    let end = literal_end(b, i);
                    if end > i + 1 && b.get(end - 1) == Some(&b'"') {
                        let text = &line[i + 1..end - 1];
                        out.insert(text.strip_suffix("\\0").unwrap_or(text).to_string());
                    }
                    i = end;
                }
                _ => i += 1,
            }
        }
    }
    out
}

/// The values of the hex literals of `text` (`_` separators ignored), outside quoted
/// literals.
pub fn hex_literals(text: &str) -> BTreeSet<u64> {
    let text = &text
        .lines()
        .map(without_quoted)
        .collect::<Vec<_>>()
        .join("\n");
    let b = text.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 2 < b.len() {
        let starts = b[i] == b'0'
            && (b[i + 1] == b'x' || b[i + 1] == b'X')
            && (i == 0 || !is_ident_byte(b[i - 1]));
        if !starts {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < b.len() && (b[j].is_ascii_hexdigit() || b[j] == b'_') {
            j += 1;
        }
        if let Some(value) = int_literal(&text[i..j]) {
            out.insert(value);
        }
        i = j.max(i + 1);
    }
    out
}

/// Whether the leaf `leaf` of a hand-written entry is written by one of the string
/// literals `literals`: a literal equal to it, or one whose last `/` component is. A `*`,
/// a `<placeholder>` or a `{placeholder}` in the leaf stands for any text.
pub fn leaf_is_written(leaf: &str, literals: &BTreeSet<String>) -> bool {
    let mut pattern = String::new();
    let mut rest = leaf;
    while let Some(open) = rest.find(['<', '{']) {
        pattern.push_str(&rest[..open]);
        let closer = if rest.as_bytes()[open] == b'<' {
            '>'
        } else {
            '}'
        };
        match rest[open..].find(closer) {
            Some(close) => {
                pattern.push('*');
                rest = &rest[open + close + 1..];
            }
            None => {
                rest = &rest[open..];
                break;
            }
        }
    }
    pattern.push_str(rest);
    literals.iter().any(|literal| {
        let tail = literal.rsplit('/').next().unwrap_or(literal);
        glob(&pattern, literal) || glob(&pattern, tail)
    })
}

fn glob(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, tail)) => {
            let Some(rest) = text.strip_prefix(head) else {
                return false;
            };
            (0..=rest.len())
                .filter(|i| rest.is_char_boundary(*i))
                .any(|i| glob(tail, &rest[i..]))
        }
    }
}

#[cfg(test)]
mod tests;
