// SPDX-License-Identifier: Apache-2.0
//! Reads bindgen output: the items of the probe, the names of `lunar::bindings`, and
//! the closure of the types that a feature must generate itself.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

const PRIMITIVES: &[&str] = &[
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "bool",
    "f32", "f64", "char", "str", "Self",
];
const KEYWORDS: &[&str] = &[
    "pub", "mut", "const", "unsafe", "extern", "fn", "struct", "union", "type", "impl", "for",
    "where", "dyn", "as", "crate", "super", "self", "static",
];
/// The helpers bindgen defines in its output, and the wrappers it uses from `core`.
const INTERNAL: &[&str] = &[
    "__BindgenUnionField",
    "__IncompleteArrayField",
    "__BindgenBitfieldUnit",
    "Option",
    "PhantomData",
    "ManuallyDrop",
];

/// The tokens of bindgen output without its line comments: string literals, `::`, `->`,
/// identifiers, numbers and single characters.
fn tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in text.lines() {
        let code = line.find("//").map_or(line, |at| &line[..at]);
        let bytes = code.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            let start = i;
            if c == b'"' {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(bytes.len());
            } else if code[i..].starts_with("::") || code[i..].starts_with("->") {
                i += 2;
            } else if c.is_ascii_alphanumeric() || c == b'_' {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
            } else {
                i += code[i..].chars().next().map_or(1, char::len_utf8);
            }
            out.push(&code[start..i]);
        }
    }
    out
}

fn is_ident(token: &str) -> bool {
    token
        .bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
}

/// The references of a type: (names whose layout it needs, names it only points to).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Refs {
    pub layout: BTreeSet<String>,
    pub name: BTreeSet<String>,
}

impl Refs {
    fn add(&mut self, other: Refs) {
        self.layout.extend(other.layout);
        self.name.extend(other.name);
    }
}

/// The references of the type tokens `toks`: a name right after `*mut` or `*const` is
/// pointed to, any other needs its layout. Primitives, keywords, bindgen's helpers, path
/// segments and parameter names are not references.
fn type_refs(toks: &[&str]) -> Refs {
    let mut refs = Refs::default();
    for (i, &t) in toks.iter().enumerate() {
        if !is_ident(t) || PRIMITIVES.contains(&t) || KEYWORDS.contains(&t) || INTERNAL.contains(&t)
        {
            continue;
        }
        if i > 0 && toks[i - 1] == "::" {
            continue;
        }
        if toks.get(i + 1).is_some_and(|n| *n == "::" || *n == ":") {
            continue;
        }
        // The element of an array behind a pointer (`*mut [T; 4usize]`) counts with its
        // layout, as the array's size depends on it.
        let pointer = i >= 2 && matches!(toks[i - 1], "mut" | "const") && toks[i - 2] == "*";
        if pointer {
            refs.name.insert(t.to_string());
        } else {
            refs.layout.insert(t.to_string());
        }
    }
    refs
}

/// `toks` split at the `sep` tokens outside brackets.
fn split_top<'a>(toks: &[&'a str], sep: &str) -> Vec<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i32;
    for &t in toks {
        match t {
            "<" | "(" | "[" | "{" => depth += 1,
            ">" | ")" | "]" | "}" => depth -= 1,
            _ => {}
        }
        if t == sep && depth == 0 {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(t);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// The index of the bracket that closes the one at `at`.
fn matching(toks: &[&str], at: usize) -> Result<usize> {
    let open = toks.get(at).copied().unwrap_or_default();
    let close = match open {
        "{" => "}",
        "(" => ")",
        "[" => "]",
        "<" => ">",
        _ => bail!("expected a bracket, found {open:?}"),
    };
    let mut depth = 0;
    for (j, t) in toks.iter().enumerate().skip(at) {
        if *t == open {
            depth += 1;
        } else if *t == close {
            depth -= 1;
            if depth == 0 {
                return Ok(j);
            }
        }
    }
    bail!("unbalanced {open:?}")
}

/// The first `token` from `from` on outside `()`, `[]` and `{}`.
fn find_top(toks: &[&str], from: usize, token: &str) -> Result<usize> {
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().skip(from) {
        match *t {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            _ if *t == token && depth == 0 => return Ok(j),
            _ => {}
        }
    }
    bail!("expected {token:?}")
}

fn find(toks: &[&str], from: usize, token: &str) -> Result<usize> {
    toks.iter()
        .skip(from)
        .position(|t| *t == token)
        .map(|p| from + p)
        .ok_or_else(|| anyhow::anyhow!("expected {token:?}"))
}

/// What a bindgen output defines.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Output {
    /// The types it defines and what each references.
    pub items: BTreeMap<String, Refs>,
    /// The constants with a type that is one name, and that name.
    pub consts: BTreeMap<String, String>,
    /// The references of the signatures of its functions and variables.
    pub signatures: Vec<Refs>,
}

/// Reads the bindgen output `text`: `pub struct`, `pub union` and `pub enum` with their
/// fields, `pub type`, `pub const` and the `extern` blocks; attributes and `impl` blocks
/// are skipped.
pub(super) fn parse(text: &str) -> Result<Output> {
    let toks = tokens(text);
    let mut out = Output::default();
    let mut i = 0;
    let at = |i: usize| toks.get(i).copied().unwrap_or_default();
    while i < toks.len() {
        let t = toks[i];
        if t == "#" {
            let mut j = i + 1;
            if at(j) == "!" {
                j += 1;
            }
            i = matching(&toks, j)? + 1;
            continue;
        }
        if t == "impl" {
            let open = find(&toks, i, "{")?;
            i = matching(&toks, open)? + 1;
            continue;
        }
        if t == "pub" && matches!(at(i + 1), "struct" | "union" | "enum") {
            let name = at(i + 2).to_string();
            let mut j = i + 3;
            if at(j) == "<" {
                j = matching(&toks, j)? + 1;
            }
            match at(j) {
                "(" => {
                    // A tuple struct: one of bindgen's helpers.
                    out.items.insert(name, Refs::default());
                    i = matching(&toks, j)? + 2;
                }
                ";" => {
                    out.items.insert(name, Refs::default());
                    i = j + 1;
                }
                "{" => {
                    let close = matching(&toks, j)?;
                    let mut refs = Refs::default();
                    if at(i + 1) != "enum" {
                        for field in split_top(&toks[j + 1..close], ",") {
                            if let Some(colon) = field.iter().position(|t| *t == ":") {
                                refs.add(type_refs(&field[colon + 1..]));
                            }
                        }
                    }
                    out.items.insert(name, refs);
                    i = close + 1;
                }
                other => bail!("{name}: unexpected {other:?} after the name"),
            }
            continue;
        }
        if t == "pub" && at(i + 1) == "type" {
            let name = at(i + 2).to_string();
            let end = find_top(&toks, i, ";")?;
            out.items
                .insert(name, type_refs(toks.get(i + 4..end).unwrap_or_default()));
            i = end + 1;
            continue;
        }
        if t == "pub" && at(i + 1) == "const" {
            let name = at(i + 2).to_string();
            let equals = find(&toks, i, "=")?;
            if let Some([ty]) = toks.get(i + 4..equals) {
                out.consts.insert(name, (*ty).to_string());
            }
            i = find(&toks, i, ";")? + 1;
            continue;
        }
        if t == "extern" {
            let open = find(&toks, i, "{")?;
            let close = matching(&toks, open)?;
            let mut declaration: Vec<&str> = Vec::new();
            let mut depth = 0i32;
            for &token in &toks[open + 1..close] {
                match token {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth -= 1,
                    _ => {}
                }
                // A `;` ends a declaration, not one of an array type (`[T; 4]`).
                if token != ";" || depth != 0 {
                    declaration.push(token);
                    continue;
                }
                let static_at = declaration.iter().position(|t| *t == "static");
                let fn_at = declaration.iter().position(|t| *t == "fn");
                if let (Some(s), Some(f)) = (static_at, fn_at)
                    && s < f
                {
                    // A variable of a function pointer type.
                    let colon = find(&declaration, s, ":")?;
                    out.signatures.push(type_refs(&declaration[colon + 1..]));
                } else if let Some(f) = fn_at {
                    let p = find(&declaration, f, "(")?;
                    let q = matching(&declaration, p)?;
                    for parameter in split_top(&declaration[p + 1..q], ",") {
                        if let Some(colon) = parameter.iter().position(|t| *t == ":") {
                            out.signatures.push(type_refs(&parameter[colon + 1..]));
                        }
                    }
                    if declaration.get(q + 1) == Some(&"->") {
                        out.signatures.push(type_refs(&declaration[q + 2..]));
                    }
                } else if declaration.contains(&"static") {
                    let colon = find(&declaration, 0, ":")?;
                    out.signatures.push(type_refs(&declaration[colon + 1..]));
                }
                declaration.clear();
            }
            i = close + 1;
            continue;
        }
        i += 1;
    }
    Ok(out)
}

/// The names of `lunar::bindings`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LunarNames {
    /// The types it defines with their layout.
    pub complete: BTreeSet<String>,
    /// Every type it defines, also those it only declares (`_unused: [u8; 0]` or
    /// `_opaque: [u8; 0]`).
    pub all: BTreeSet<String>,
}

impl LunarNames {
    /// Adds the types of the Rust bindings `text`: every top-level `pub struct`, `pub
    /// union`, `pub enum` and `pub type`; those of a module are not bare names.
    pub fn add(&mut self, text: &str) {
        let toks = tokens(text);
        let mut depth = 0i32;
        let mut depths = Vec::with_capacity(toks.len());
        for t in &toks {
            depths.push(depth);
            match *t {
                "{" => depth += 1,
                "}" => depth -= 1,
                _ => {}
            }
        }
        for (i, w) in toks.windows(3).enumerate() {
            if depths[i] != 0
                || w[0] != "pub"
                || !matches!(w[1], "struct" | "union" | "enum" | "type")
                || !is_ident(w[2])
            {
                continue;
            }
            self.all.insert(w[2].to_string());
            let body = toks.get(i + 3..).unwrap_or_default();
            let declared = w[1] == "struct"
                && matches!(
                    body,
                    [
                        "{",
                        "_unused" | "_opaque",
                        ":",
                        "[",
                        "u8",
                        ";",
                        "0",
                        "]",
                        ",",
                        "}",
                        ..
                    ] | [
                        "{",
                        "_unused" | "_opaque",
                        ":",
                        "[",
                        "u8",
                        ";",
                        "0",
                        "]",
                        "}",
                        ..
                    ]
                );
            if !declared {
                self.complete.insert(w[2].to_string());
            }
        }
    }
}

/// The types that the feature must generate, from the probe output `output`: the start
/// types `start` that the output defines (or the type of a constant of `start`), and the
/// types that its functions and variables reference, then what these need recursively.
/// A layout reference needs a type that `provided_complete` does not define, a pointer
/// one a type that `provided_any` does not define at all. bindgen's names for nested
/// anonymous types (`__bindgen_ty_`) are left out. `Err` names the referenced types that
/// the output lacks.
pub(super) fn closure(
    output: &Output,
    start: &BTreeSet<String>,
    provided_complete: &BTreeSet<String>,
    provided_any: &BTreeSet<String>,
) -> Result<BTreeSet<String>, BTreeSet<String>> {
    let mut todo: Vec<String> = Vec::new();
    for root in start {
        if output.items.contains_key(root) {
            todo.push(root.clone());
        } else if let Some(ty) = output.consts.get(root)
            && output.items.contains_key(ty)
        {
            todo.push(ty.clone());
        }
    }
    for refs in &output.signatures {
        todo.extend(
            refs.layout
                .iter()
                .filter(|u| !provided_complete.contains(*u))
                .cloned(),
        );
        todo.extend(
            refs.name
                .iter()
                .filter(|u| !provided_any.contains(*u))
                .cloned(),
        );
    }
    todo.retain(|t| !provided_complete.contains(t));
    let mut need = BTreeSet::new();
    let mut missing = BTreeSet::new();
    while let Some(t) = todo.pop() {
        if need.contains(&t) {
            continue;
        }
        let Some(refs) = output.items.get(&t) else {
            missing.insert(t);
            continue;
        };
        need.insert(t);
        for u in &refs.layout {
            if !provided_complete.contains(u) && !need.contains(u) {
                todo.push(u.clone());
            }
        }
        for u in &refs.name {
            if !provided_any.contains(u) && !need.contains(u) {
                todo.push(u.clone());
            }
        }
    }
    if !missing.is_empty() {
        return Err(missing);
    }
    Ok(need
        .into_iter()
        .filter(|n| !n.contains("__bindgen_ty_"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = r#"/* automatically generated by rust-bindgen 0.71.1 */

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct __BindgenBitfieldUnit<Storage> {
    storage: Storage,
}
impl<Storage> __BindgenBitfieldUnit<Storage> where Storage: AsRef<[u8]> + AsMut<[u8]>, {
    #[inline]
    pub fn get_bit(&self, index: usize) -> bool { let byte_index = index / 8; true }
}
#[repr(C)]
#[derive(Default)]
pub struct __IncompleteArrayField<T>(::core::marker::PhantomData<T>, [T; 0]);
pub const cpq_layout_CPQ_A: cpq_layout = 0;
pub type cpq_layout = ::lunar::ffi::c_uint;
#[repr(C)]
pub struct binder_proc {
    pub proc_node: hlist_node,
    pub tsk: *mut task_struct,
    pub alloc: binder_alloc,
    pub todo: [list_head; 2usize],
    pub cb: ::core::option::Option<unsafe extern "C" fn(arg1: *mut binder_thread, arg2: binder_work) -> i32>,
    pub u: binder_proc__bindgen_ty_1,
    pub tail: __IncompleteArrayField<binder_buffer>,
}
#[repr(C)]
pub struct binder_proc__bindgen_ty_1 {
    pub a: __BindgenUnionField<rb_root>,
    pub _bitfield_1: __BindgenBitfieldUnit<[u8; 1usize]>,
}
#[repr(C)]
pub struct binder_alloc {
    pub buffers: *mut binder_buffer,
}
pub struct binder_buffer { pub x: u32 }
pub struct binder_thread { pub proc_: *mut binder_proc }
pub struct binder_work { pub type_: binder_work_binder_work_type }
pub type binder_work_binder_work_type = ::lunar::ffi::c_uint;
pub struct opaque_unused;
unsafe extern "C" {
    pub fn plat_lookup(p: *mut walt_rq, cfg: sched_cfg) -> walt_ret;
    #[link_name = "\u{1}x"]
    pub static mut plat_table: [*const plat_entry; 4usize];
}
pub struct walt_rq { pub x: u32 }
pub struct sched_cfg { pub x: u32 }
pub type walt_ret = ::lunar::ffi::c_int;
pub struct plat_entry { pub e: u32 }
"#;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn the_output_items_have_layout_and_pointer_references() {
        let out = parse(OUTPUT).unwrap();
        let proc_ = &out.items["binder_proc"];
        assert_eq!(
            proc_.layout,
            set(&[
                "binder_alloc",
                "binder_buffer",
                "binder_proc__bindgen_ty_1",
                "binder_work",
                "hlist_node",
                "list_head"
            ])
        );
        assert_eq!(proc_.name, set(&["binder_thread", "task_struct"]));
        assert_eq!(
            out.items["binder_proc__bindgen_ty_1"].layout,
            set(&["rb_root"])
        );
        assert_eq!(out.items["cpq_layout"], Refs::default());
        assert!(out.items.contains_key("__IncompleteArrayField"));
        assert!(out.items.contains_key("opaque_unused"));
        assert_eq!(out.consts["cpq_layout_CPQ_A"], "cpq_layout");
        assert_eq!(out.signatures.len(), 4);
        assert_eq!(out.signatures[0].name, set(&["walt_rq"]));
        assert_eq!(out.signatures[1].layout, set(&["sched_cfg"]));
        assert_eq!(out.signatures[2].layout, set(&["walt_ret"]));
        assert_eq!(out.signatures[3].name, set(&["plat_entry"]));
    }

    #[test]
    fn array_types_and_function_pointer_variables_keep_their_references() {
        let out = parse(
            "pub type arr = [elem_t; 4usize];\n\
             unsafe extern \"C\" {\n\
                 pub fn f(a: *mut [arg_t; 4usize]) -> *mut ret_t;\n\
                 pub static mut cb: ::core::option::Option<\n\
                     unsafe extern \"C\" fn(x: *mut cb_arg_t) -> *mut cb_ret_t,\n\
                 >;\n\
             }\n",
        )
        .unwrap();
        assert_eq!(out.items["arr"].layout, set(&["elem_t"]));
        assert_eq!(out.signatures.len(), 3);
        assert_eq!(out.signatures[0].layout, set(&["arg_t"]));
        assert_eq!(out.signatures[1].name, set(&["ret_t"]));
        assert_eq!(out.signatures[2].name, set(&["cb_arg_t", "cb_ret_t"]));
    }

    #[test]
    fn the_closure_stops_at_what_the_lunar_crate_and_the_rust_scope_provide() {
        let out = parse(OUTPUT).unwrap();
        let complete = set(&["hlist_node", "list_head", "rb_root", "task_struct"]);
        let any = set(&[
            "hlist_node",
            "list_head",
            "rb_root",
            "task_struct",
            "binder_thread",
        ]);
        let found = closure(
            &out,
            &set(&["binder_proc", "cpq_layout_CPQ_A", "not_output"]),
            &complete,
            &any,
        )
        .unwrap();
        assert_eq!(
            found,
            set(&[
                "binder_alloc",
                "binder_buffer",
                "binder_proc",
                "binder_work",
                "binder_work_binder_work_type",
                "cpq_layout",
                "plat_entry",
                "sched_cfg",
                "walt_ret",
                "walt_rq",
            ])
        );
        // A pointer to a type the lunar crate only declares is fine; its layout is not.
        let any = set(&["hlist_node", "list_head", "rb_root", "task_struct"]);
        let found = closure(&out, &set(&["binder_proc"]), &complete, &any).unwrap();
        assert!(found.contains("binder_thread"));
        // A referenced type that the output lacks is an error.
        let complete = set(&["list_head", "rb_root", "task_struct"]);
        assert_eq!(
            closure(&out, &set(&["binder_proc"]), &complete, &any).unwrap_err(),
            set(&["hlist_node"])
        );
    }

    #[test]
    fn the_lunar_names_tell_declared_from_complete_types() {
        let mut names = LunarNames::default();
        names.add(
            "pub struct task_struct { pub pid: i32 }\n#[repr(C)]\npub struct blkcg {\n    _opaque: [u8; 0],\n}\n\
             pub struct rq {\n    _unused: [u8; 0],\n}\npub type pid_t = i32;\npub union u { a: u8 }\n\
             pub mod m { pub enum e { A } }\npub(crate) struct hidden;\n",
        );
        // `m::e` is no bare name.
        assert_eq!(names.complete, set(&["pid_t", "task_struct", "u"]));
        assert_eq!(
            names.all,
            set(&["blkcg", "pid_t", "rq", "task_struct", "u"])
        );
    }
}
