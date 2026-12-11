// SPDX-License-Identifier: Apache-2.0
//! The object glue of a feature, derived from its Rust sources and its own C
//! headers instead of being listed in `build.toml`.
//!
//! The Rust files of an object are those its Rust root reaches through
//! `mod x;` and `#[path = "..."] mod x;`. Their definitions are the
//! `#[no_mangle]` statics and functions, `#[export_name = "x"]` items, the
//! `symbol: "x"` of any `lunar::<macro>!` and every identifier of an
//! invocation of a feature-local `macro_rules!` whose body holds
//! `#[no_mangle]`; an item under a `#[cfg…]` attribute is skipped. The
//! declarations are the top-level statements of every `*.h` of the feature
//! outside `patches/`. A definition that a header declares is data (a
//! variable) or a native function; `#[lunar::export(c_header)]` and `#[lunar::hook]`
//! bridges, `#[lunar::c_fn]`, the glue entries of `lunar::indirect_call!`, the
//! storage macros and the `rust_do_trace_<event>` names give the other
//! entries, whose prototypes come from the headers. A top-level function
//! definition of a header that starts with `LUNAR_RUST_HELPER` is a helper,
//! which the glue unit of the feature's one glue object defines.

use std::collections::{BTreeMap, BTreeSet};

use super::objects::{
    BuildSpec, DataDeclaration, DataDeclarationExt, DerivedEntry, GlueArg, GlueEntry,
    HELPER_MARKER, Helper, ObjectGlue,
};
use anyhow::Context;
use lunar_plugin_api::scan::{
    GlueProblem, GlueScan, GlueScans, GlueSite, GlueStorageKind, RustCrates,
};

use super::legacy::blank_comments;
use crate::build::facts::FeatureFacts;
use crate::build::problem::codes;
use crate::build::rust_runtime;

/// The export golden that gives exported glue its GPL kind and namespace.
pub const GOLDEN: &str = "abi/expected-exports.symvers";

/// The function typedefs of the kernel that a header may declare a
/// function with (`extern proc_handler x;`).
const FUNCTION_TYPEDEFS: &[&str] = &["proc_handler"];

/// A problem of the derivation, with a file relative to the feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclProblem {
    pub code: &'static str,
    pub file: String,
    pub line: Option<usize>,
    pub message: String,
}

impl DeclProblem {
    /// A malformed glue macro, as the plugin reports it.
    fn of(problem: &GlueProblem) -> DeclProblem {
        DeclProblem {
            code: codes::E_DECL,
            file: problem.file.clone(),
            line: problem.line.map(|line| line as usize),
            message: problem.message.clone(),
        }
    }
}

/// [`derive`] with the Rust sources as the source facts `facts` give them,
/// which a feature without glue does not need. An error when the facts of
/// a feature with glue were not read. The glue of the Rust `contribute`
/// entry of the contributor `id` is derived as that of the object it
/// stands for ([`BuildSpec::contributed_object`]) and stored in the entry.
pub fn derive_from(
    id: &str,
    paths: &[String],
    build: &mut BuildSpec,
    facts: &FeatureFacts,
    read: impl FnMut(&str) -> Option<String>,
) -> anyhow::Result<Vec<DeclProblem>> {
    if let Some(object) = build.contributed_object(id).filter(|object| object.glue) {
        let mut spec = BuildSpec {
            object: vec![toml::Spanned::new(0..0, object)],
            ..BuildSpec::default()
        };
        let krate = facts.runtime_crate.as_deref();
        let problems = derive(
            paths,
            &mut spec,
            facts.crates()?,
            facts.glue()?,
            krate,
            read,
        )?;
        let derived = spec.object.pop().and_then(|o| o.into_inner().derived_glue);
        if let Some(entry) = build.contributed_rust_mut() {
            entry.derived_glue = derived;
        }
        return Ok(problems);
    }
    if !build.has_object_glue() {
        let none = (RustCrates::default(), GlueScans::default());
        return derive(paths, build, &none.0, &none.1, None, read);
    }
    let krate = facts.runtime_crate.as_deref();
    derive(paths, build, facts.crates()?, facts.glue()?, krate, read)
}

/// Derives the glue of every object of `build` that has `glue`, from the
/// feature's files `paths`: the Rust ones as the facts `crates` and `glue`
/// give them, the headers and the export golden read with `read` (a path
/// relative to the feature; `None` when it cannot be read); and stores it
/// in the object ([`super::objects::Object::derived_glue`]). Returns the
/// problems; the entries that could be derived are stored even then. A
/// feature without glue has its headers read for helpers only, which it
/// cannot have. An error when the facts lack a glue root, a bug of lunar.
/// `krate` is the first crate of the runtime whose plugin read the facts,
/// for messages.
pub fn derive(
    paths: &[String],
    build: &mut BuildSpec,
    crates: &RustCrates,
    glue_facts: &GlueScans,
    krate: Option<&str>,
    mut read: impl FnMut(&str) -> Option<String>,
) -> anyhow::Result<Vec<DeclProblem>> {
    let glue = build.has_object_glue();
    let mut problems = Vec::new();
    let mut sorted: Vec<&String> = paths.iter().collect();
    sorted.sort();
    let mut header_texts = Vec::new();
    for path in sorted {
        if path.starts_with("patches/") {
            continue;
        }
        if path.ends_with(".h")
            && let Some(text) = read(path)
            && (glue || text.contains(HELPER_MARKER))
        {
            header_texts.push((path.clone(), text));
        }
    }
    let headers = Headers::scan(&header_texts);
    problems.extend(headers.problems.iter().cloned());
    let helpers = helpers_of(build, &headers.helpers, &mut problems);
    if !glue {
        return Ok(problems);
    }
    let golden = match read(GOLDEN).map(|text| golden(&text)) {
        None => BTreeMap::new(),
        Some(Ok(golden)) => golden,
        Some(Err(err)) => {
            problems.push(DeclProblem {
                code: codes::E_DECL,
                file: GOLDEN.to_string(),
                line: None,
                message: format!("{err:#}"),
            });
            BTreeMap::new()
        }
    };
    // The object each derived name belongs to, for names reached from two.
    let mut owners: BTreeMap<String, (String, String)> = BTreeMap::new();
    // The Rust files of every glue object, each checked once.
    let mut glue_files: BTreeSet<String> = BTreeSet::new();
    for object in build.object.iter_mut().map(toml::Spanned::get_mut) {
        if !object.glue {
            continue;
        }
        let helpers = helpers.clone().unwrap_or_default();
        let Some(root) = object.rust_leaf().map(str::to_string) else {
            // The generator reports an object without one Rust root.
            object.derived_glue = Some(ObjectGlue {
                entries: Vec::new(),
                helpers,
            });
            continue;
        };
        let files = crates
            .roots
            .iter()
            .find(|krate| krate.root == root)
            .with_context(|| format!("lunar bug: no crate files of root {root}"))?;
        let scan = glue_facts
            .roots
            .iter()
            .find(|scan| scan.root == root)
            .map(Scan::of)
            .with_context(|| format!("lunar bug: no glue scan of root {root}"))?;
        glue_files.extend(files.files.iter().cloned());
        let mut derived = Derivation {
            headers: &headers,
            golden: &golden,
            problems: &mut problems,
            entries: Vec::new(),
            object: &object.name,
            krate,
        };
        derived.run(&scan);
        let mut entries = derived.entries;
        entries.sort_by(|a, b| (rank(&a.entry), &a.name).cmp(&(rank(&b.entry), &b.name)));
        for entry in &entries {
            match owners.get(&entry.name) {
                Some((other, file)) if *other != object.name => {
                    problems.push(DeclProblem {
                        code: codes::E_DECL,
                        file: entry.file.clone(),
                        line: Some(entry.line),
                        message: format!(
                            "glue {} of object {} is also reached from object {other} ({file}): a file that two objects include must not define or declare glue",
                            entry.name, object.name
                        ),
                    });
                }
                Some(_) => {}
                None => {
                    owners.insert(
                        entry.name.clone(),
                        (object.name.clone(), entry.file.clone()),
                    );
                }
            }
        }
        object.derived_glue = Some(ObjectGlue {
            entries: entries
                .into_iter()
                .map(|e| DerivedEntry {
                    entry: e.entry,
                    header: e.header,
                    target_header: e.target_header,
                })
                .collect(),
            helpers,
        });
    }
    for file in glue_files {
        if let Some(found) = glue_facts.unqualified.iter().find(|f| f.path == file) {
            problems.extend(found.problems.iter().map(DeclProblem::of));
        }
    }
    Ok(problems)
}

/// The helpers that the glue unit of the feature's one glue object defines,
/// in name order, from those its headers define (`found`); `None` when the
/// feature cannot have them, which is reported: without exactly one object
/// with glue (whose unit defines them) or without `[rust] bindgen` (which
/// declares them to Rust).
fn helpers_of(
    build: &BuildSpec,
    found: &[HelperDecl],
    problems: &mut Vec<DeclProblem>,
) -> Option<Vec<Helper>> {
    let first = found.first()?;
    let objects: Vec<&str> = build
        .object
        .iter()
        .map(toml::Spanned::get_ref)
        .filter(|object| object.glue)
        .map(|object| object.name.as_str())
        .collect();
    let problem = |message: String| DeclProblem {
        code: codes::E_DECL,
        file: first.helper.header.clone(),
        line: Some(first.line),
        message,
    };
    let name = &first.helper.name;
    if objects.len() != 1 {
        problems.push(problem(match objects.as_slice() {
            [] => format!(
                "{HELPER_MARKER} {name}: the feature has no object with glue = true, whose glue unit would define its helpers; set glue = true on the object whose Rust calls them"
            ),
            several => format!(
                "{HELPER_MARKER} {name}: the feature has several objects with glue = true ({}), and helpers are defined by the unit of exactly one",
                several.join(", ")
            ),
        }));
        return None;
    }
    if build
        .rust
        .as_ref()
        .and_then(|r| r.bindgen.as_ref())
        .is_none()
    {
        problems.push(problem(format!(
            "{HELPER_MARKER} {name}: helpers reach Rust through bindgen, and the feature has no [rust] bindgen"
        )));
    }
    let mut helpers: Vec<Helper> = found.iter().map(|decl| decl.helper.clone()).collect();
    helpers.sort_by(|a, b| a.name.cmp(&b.name));
    Some(helpers)
}

/// The order of the kinds within a unit.
fn rank(entry: &GlueEntry) -> usize {
    match entry {
        GlueEntry::Srcu { .. } => 0,
        GlueEntry::AtomicNotifierHead { .. } => 1,
        GlueEntry::PercpuSpinlock { .. } => 2,
        GlueEntry::PercpuRwlock { .. } => 3,
        GlueEntry::Callback { .. } => 5,
        GlueEntry::Declared { .. } => 6,
        GlueEntry::Export { .. } => 7,
        GlueEntry::Native { .. } => 8,
        GlueEntry::Trace { .. } => 9,
        GlueEntry::Hook { .. } => 10,
        GlueEntry::Indirect { .. } => 11,
    }
}

/// The exports of the golden, read as strictly as the export gate reads
/// it: name, then whether it is GPL and its namespace.
fn golden(text: &str) -> anyhow::Result<BTreeMap<String, (bool, String)>> {
    let listed = text
        .lines()
        .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'));
    if !listed {
        return Ok(BTreeMap::new());
    }
    Ok(crate::kmi::export_gate::expected_exports(text)?
        .into_iter()
        .map(|(name, export)| (name, (export.kind.ends_with("_GPL"), export.namespace)))
        .collect())
}

// Headers.

/// What a header statement declares a name as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclKind {
    Function,
    Variable,
    /// One of several declarators of one statement (`extern int a, b;`),
    /// which the derivation does not read.
    Multi,
    /// A declarator the derivation cannot read: a function pointer
    /// variable, or a declaration with `__attribute__`.
    Unsupported,
}

/// One declaration: its header, line, kind and normalised statement (no
/// leading `extern`, whitespace collapsed).
#[derive(Debug, Clone)]
struct Decl {
    file: String,
    line: usize,
    kind: DeclKind,
    text: String,
}

/// A helper with the line its definition starts on.
#[derive(Debug, Clone)]
struct HelperDecl {
    helper: Helper,
    line: usize,
}

/// The declarations of the feature's headers by name, in path order, and
/// their helpers.
#[derive(Debug, Default)]
struct Headers {
    decls: BTreeMap<String, Vec<Decl>>,
    /// The helpers, each name once, in path order.
    helpers: Vec<HelperDecl>,
    /// Malformed or repeated helpers.
    problems: Vec<DeclProblem>,
}

/// Whether `text` starts with the word [`HELPER_MARKER`].
fn helper_marked(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(HELPER_MARKER)?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix(' ')
    }
}

impl Headers {
    fn scan(headers: &[(String, String)]) -> Self {
        let mut result = Self::default();
        let mut statements: Vec<(&String, Vec<(usize, String)>)> = Vec::new();
        for (file, text) in headers {
            let items = items(text);
            let mut list = Vec::new();
            for (line, statement) in items.statements {
                if helper_marked(&statement).is_some() {
                    result.problems.push(DeclProblem {
                        code: codes::E_DECL,
                        file: file.clone(),
                        line: Some(line),
                        message: format!(
                            "{HELPER_MARKER} must start a function definition \"{HELPER_MARKER} <type> <name>(<parameters>) {{ ... }}\", and \"{statement}\" is a declaration"
                        ),
                    });
                } else {
                    list.push((line, statement));
                }
            }
            for (line, head, condition) in items.helpers {
                if let Some(condition) = condition {
                    result.problems.push(DeclProblem {
                        code: codes::E_DECL,
                        file: file.clone(),
                        line: Some(line),
                        message: format!(
                            "{head} is inside \"{condition}\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body"
                        ),
                    });
                } else {
                    result.helper(file, line, &head);
                }
            }
            statements.push((file, list));
        }
        let mut typedefs: BTreeSet<String> =
            FUNCTION_TYPEDEFS.iter().map(|s| (*s).to_string()).collect();
        for (_, list) in &statements {
            for (_, statement) in list {
                if let Some(rest) = statement.strip_prefix("typedef ")
                    && let Some((name, _)) = function_head(rest)
                {
                    typedefs.insert(name.to_string());
                }
            }
        }
        for (file, list) in statements {
            for (line, statement) in list {
                for (name, kind, text) in classify(&statement, &typedefs) {
                    result.decls.entry(name).or_default().push(Decl {
                        file: file.clone(),
                        line,
                        kind,
                        text,
                    });
                }
            }
        }
        result
    }

    /// Adds the helper whose definition in `file` starts on `line` with
    /// `head`, the text before its body.
    fn helper(&mut self, file: &str, line: usize, head: &str) {
        let problem = |message: String| DeclProblem {
            code: codes::E_DECL,
            file: file.to_string(),
            line: Some(line),
            message,
        };
        let prototype = helper_marked(head).unwrap_or_default();
        let storage = |ty: &str| {
            ty.split([' ', '*'])
                .find(|word| matches!(*word, "static" | "inline" | "extern" | "__always_inline"))
                .map(str::to_string)
        };
        let Some((name, _)) = function_head(prototype) else {
            self.problems.push(problem(format!(
                "{HELPER_MARKER} must be followed by a function definition \"<type> <name>(<parameters>) {{ ... }}\", not \"{prototype} {{\""
            )));
            return;
        };
        let open = prototype.find('(').unwrap_or(prototype.len());
        let ty = prototype[..open]
            .trim_end()
            .strip_suffix(name)
            .unwrap_or("");
        if let Some(word) = storage(ty) {
            self.problems.push(problem(format!(
                "{HELPER_MARKER} {name} has {word:?}; the marker gives the storage class, so leave it out"
            )));
            return;
        }
        if let Some(other) = self.helpers.iter().find(|h| h.helper.name == name) {
            self.problems.push(problem(format!(
                "{HELPER_MARKER} {name} is defined here and in {}:{}: define a helper once, with any condition inside its body",
                other.helper.header, other.line
            )));
            return;
        }
        self.helpers.push(HelperDecl {
            helper: Helper {
                name: name.to_string(),
                prototype: prototype.to_string(),
                header: file.to_string(),
            },
            line,
        });
    }

    /// The declaration of `name`: `Ok(None)` when no header declares it,
    /// an error when it is declared only with other names in one statement
    /// or twice differently.
    fn lookup(&self, name: &str) -> Result<Option<&Decl>, DeclProblem> {
        let Some(all) = self.decls.get(name) else {
            return Ok(None);
        };
        if let Some(other) = all.iter().find(|d| d.kind == DeclKind::Unsupported) {
            return Err(DeclProblem {
                code: codes::E_DECL,
                file: other.file.clone(),
                line: Some(other.line),
                message: format!(
                    "{name} is declared as \"{}\", a form object glue cannot read (a function pointer variable or an attribute): declare it through a typedef, without the attribute",
                    other.text
                ),
            });
        }
        let mut regular = all.iter().filter(|d| d.kind != DeclKind::Multi);
        let Some(first) = regular.next() else {
            let multi = &all[0];
            return Err(DeclProblem {
                code: codes::E_DECL,
                file: multi.file.clone(),
                line: Some(multi.line),
                message: format!(
                    "{name} is declared only together with other names in \"{}\": split the declaration, one name per statement",
                    multi.text
                ),
            });
        };
        if let Some(other) = regular.find(|d| d.text != first.text) {
            return Err(DeclProblem {
                code: codes::E_DECL,
                file: other.file.clone(),
                line: Some(other.line),
                message: format!(
                    "{name} is declared as \"{}\" here and as \"{}\" in {}:{}: make the declarations the same",
                    other.text, first.text, first.file, first.line
                ),
            });
        }
        Ok(Some(first))
    }
}

/// What a C header holds at the top level, each item with the line it
/// starts on and its text with whitespace collapsed.
#[derive(Debug, Default, PartialEq)]
struct Items {
    /// The statements: split on `;` outside braces.
    statements: Vec<(usize, String)>,
    /// The text before the body of each definition that starts with
    /// [`HELPER_MARKER`], and the preprocessor condition that it is inside
    /// or that a directive within it adds, if any (see [`conditions`]).
    helpers: Vec<(usize, String, Option<String>)>,
}

/// The preprocessor conditions of a comment-free header.
struct Conditions {
    /// For each line (index 0 is line 1), the innermost condition the line
    /// is inside, if any.
    lines: Vec<Option<String>>,
    /// The directives: line index and text, continuations joined.
    directives: Vec<(usize, String)>,
}

impl Conditions {
    /// The condition that the text from line `first` to line `last` (both
    /// counted from 1) depends on: the one the first line is inside, or a
    /// directive between them.
    fn of(&self, first: usize, last: usize) -> Option<String> {
        let inside = self.lines.get(first.wrapping_sub(1)).cloned().flatten();
        inside.or_else(|| {
            self.directives
                .iter()
                .find(|(at, _)| (first..last).contains(at))
                .map(|(_, text)| text.clone())
        })
    }
}

/// The kind of a directive (`if`, `define`, ...) and the rest of its text.
fn directive_word(text: &str) -> (String, String) {
    let rest = text.trim_start_matches('#').trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    (rest[..end].to_string(), rest[end..].trim().to_string())
}

/// The macro that `#ifndef X`, `#if !defined(X)` or `#if !defined X` tests.
fn negated_macro(kind: &str, argument: &str) -> Option<String> {
    let name = match kind {
        "ifndef" => argument.to_string(),
        "if" => {
            let rest = argument.strip_prefix('!')?.trim_start();
            let rest = rest.strip_prefix("defined")?;
            // `definedX` is one identifier, not `defined X`.
            if !rest.starts_with(['(', ' ']) {
                return None;
            }
            let rest = rest.trim();
            rest.strip_prefix('(')
                .and_then(|r| r.strip_suffix(')'))
                .unwrap_or(rest)
                .trim()
                .to_string()
        }
        _ => return None,
    };
    is_ident(&name).then_some(name)
}

/// The preprocessor conditions of the comment-free header `code`. Not
/// conditions: the include guard (the first directive tests `!defined(X)`,
/// the second defines `X`, and the `#endif` of the first is the last
/// directive, with only blank lines before the first and after the last) and `#ifndef __BINDGEN__` / `#if !defined(__BINDGEN__)`, which
/// hide C bodies from bindgen; their `#else` and `#elif` branches are.
fn conditions(code: &str) -> Conditions {
    let lines: Vec<&str> = code.split('\n').collect();
    let mut directives: Vec<(usize, String)> = Vec::new();
    let mut continued = false;
    for (index, line) in lines.iter().enumerate() {
        if continued {
            if let Some((_, text)) = directives.last_mut() {
                text.push(' ');
                text.push_str(line.trim_end().trim_end_matches('\\').trim());
            }
        } else if let Some(rest) = line.trim_start().strip_prefix('#') {
            directives.push((
                index,
                format!("#{}", collapse(rest.trim_end().trim_end_matches('\\'))),
            ));
        }
        continued =
            (continued || line.trim_start().starts_with('#')) && line.trim_end().ends_with('\\');
    }
    let words: Vec<(String, String)> = directives
        .iter()
        .map(|(_, text)| directive_word(text))
        .collect();
    // The index of the `#endif` that closes each opening directive.
    let mut closes = vec![None; words.len()];
    let mut open = Vec::new();
    for (index, (kind, _)) in words.iter().enumerate() {
        match kind.as_str() {
            "if" | "ifdef" | "ifndef" => open.push(index),
            "endif" => {
                if let Some(opening) = open.pop() {
                    closes[opening] = Some(index);
                }
            }
            _ => {}
        }
    }
    // Only blank lines may come before the opener and after its #endif.
    let blank = |range: &[&str]| range.iter().all(|line| line.trim().is_empty());
    let guarded = words.len() >= 3
        && negated_macro(&words[0].0, &words[0].1).is_some_and(|name| {
            words[1].0 == "define" && words[1].1.split_whitespace().next() == Some(name.as_str())
        })
        && closes[0] == Some(words.len() - 1)
        && blank(&lines[..directives[0].0])
        && blank(&lines[directives[words.len() - 1].0 + 1..]);
    let mut result = vec![None; lines.len()];
    // The open conditions: text, or None for one that does not count.
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut next = 0;
    for (index, slot) in result.iter_mut().enumerate() {
        if let Some((at, text)) = directives.get(next)
            && *at == index
        {
            let (kind, argument) = &words[next];
            match kind.as_str() {
                "if" | "ifdef" | "ifndef" => {
                    let guard = guarded && next == 0;
                    let bindgen = negated_macro(kind, argument).as_deref() == Some("__BINDGEN__");
                    stack.push((!guard && !bindgen).then(|| text.clone()));
                }
                "elif" | "else" => {
                    if let Some(top) = stack.last_mut() {
                        *top = Some(text.clone());
                    }
                }
                "endif" => {
                    stack.pop();
                }
                _ => {}
            }
            next += 1;
            continue;
        }
        *slot = stack.iter().rev().flatten().next().cloned();
    }
    Conditions {
        lines: result,
        directives,
    }
}

/// Whitespace collapsed, without spaces inside parentheses or before
/// commas.
fn collapse(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(" ,", ",")
}

/// The top-level items of a C header: comments blanked, preprocessor lines
/// (and their continuations) dropped, statements split on `;` outside
/// braces; a braced body ends the statement it belongs to, and the text
/// before it is a helper when it starts with the marker.
fn items(text: &str) -> Items {
    let code = blank_comments(text);
    let conditions = conditions(&code);
    let mut kept = String::with_capacity(code.len());
    let mut continued = false;
    for line in code.split('\n') {
        if continued || line.trim_start().starts_with('#') {
            continued = line.trim_end().ends_with('\\');
        } else {
            kept.push_str(line);
        }
        kept.push('\n');
    }
    let mut result = Items::default();
    let (mut depth, mut line) = (0usize, 1usize);
    let mut current = String::new();
    let mut start = None;
    // The open `extern "C" {` blocks, whose contents are top level.
    let mut c_blocks = 0usize;
    let mut quote: Option<(char, bool)> = None;
    for c in kept.chars() {
        if let Some((delimiter, escaped)) = quote {
            quote = match c {
                _ if escaped => Some((delimiter, false)),
                '\\' => Some((delimiter, true)),
                _ if c == delimiter => None,
                _ => Some((delimiter, false)),
            };
            if depth == 0 {
                current.push(c);
            }
            line += usize::from(c == '\n');
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some((c, false));
                if depth == 0 {
                    current.push(c);
                }
            }
            '{' if depth == 0 && current.trim() == "extern \"C\"" => {
                c_blocks += 1;
                current.clear();
                start = None;
            }
            '}' if depth == 0 && c_blocks > 0 => {
                c_blocks -= 1;
                current.clear();
                start = None;
            }
            '{' => {
                if depth == 0 {
                    let head = collapse(&current);
                    if helper_marked(&head).is_some() {
                        let at = start.unwrap_or(line);
                        // A directive between the marker and the brace
                        // changes the head as much as one around it.
                        let condition = conditions.of(at, line);
                        result.helpers.push((at, head, condition));
                    }
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    current.clear();
                    start = None;
                }
            }
            ';' if depth == 0 => {
                let statement = collapse(&current);
                if !statement.is_empty() {
                    result.statements.push((start.unwrap_or(line), statement));
                }
                current.clear();
                start = None;
            }
            _ if depth == 0 => {
                if start.is_none() && !c.is_whitespace() {
                    start = Some(line);
                }
                current.push(c);
            }
            _ => {}
        }
        if c == '\n' {
            line += 1;
        }
    }
    result
}

fn is_ident(word: &str) -> bool {
    let mut chars = word.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The name and parameters of a function declarator `<type> <name>(<params>)`:
/// the head before the first `(` holds only identifiers, spaces and `*`,
/// with a type before the name, and the statement ends at the `)` that
/// closes it.
fn function_head(text: &str) -> Option<(&str, &str)> {
    let open = text.find('(')?;
    let head = text[..open].trim_end();
    if !text.ends_with(')')
        || !head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ' || c == '*')
    {
        return None;
    }
    let start = head
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(0, |i| i + 1);
    let (ty, name) = (head[..start].trim(), &head[start..]);
    if ATTRIBUTE_MACROS.contains(&name) {
        return None;
    }
    let params = &text[open + 1..text.len() - 1];
    let mut depth = 0i32;
    for c in params.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    (is_ident(name) && !ty.is_empty() && depth == 0).then_some((name, params))
}

/// The name of a variable declarator: the last identifier before its array
/// extents that is not an attribute (`__read_mostly`), else the last one.
fn variable_name(declarator: &str) -> Option<&str> {
    let head = &declarator[..declarator.find('[').unwrap_or(declarator.len())];
    if head.contains(['(', ')']) {
        return None;
    }
    let words: Vec<&str> = head
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| is_ident(w))
        .collect();
    words
        .iter()
        .rev()
        .find(|w| !w.starts_with("__"))
        .or(words.last())
        .copied()
}

/// The attributes with arguments that a declaration may carry after its
/// declarator (`int x __aligned(8)`), which a prototype cannot be named.
const ATTRIBUTE_MACROS: &[&str] = &[
    "__attribute__",
    "__aligned",
    "__section",
    "__printf",
    "__scanf",
];

/// Where the first attribute of [`ATTRIBUTE_MACROS`] starts in `text`, as a
/// whole word followed by `(`.
fn attribute_at(text: &str) -> Option<usize> {
    ATTRIBUTE_MACROS
        .iter()
        .filter_map(|attr| {
            text.match_indices(attr).find_map(|(at, _)| {
                let before = text[..at].chars().next_back();
                let after = text[at + attr.len()..].trim_start();
                (before.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                    && after.starts_with('('))
                .then_some(at)
            })
        })
        .min()
}

/// The name of a declaration the derivation cannot read: the `name` of a
/// function pointer `<type> (*name)(<params>)`, or the declared name before
/// an `__attribute__`.
fn unsupported_name(body: &str) -> Option<String> {
    if let Some(at) = attribute_at(body) {
        let mut head = body[..at].trim_end();
        if head.is_empty() || head == "extern" {
            // A leading attribute (`__printf(1, 2) int f(...)`): the
            // declaration follows its arguments.
            let open = at + body[at..].find('(')?;
            let close = open + matching_paren(&body[open..])?;
            head = body[close + 1..].trim();
            if let Some(at) = attribute_at(head) {
                head = head[..at].trim_end();
            }
        }
        if let Some((name, _)) = function_head(head) {
            return Some(name.to_string());
        }
        return variable_name(head)
            .filter(|_| top_level_parts(head).len() == 1)
            .map(str::to_string);
    }
    let open = body.find('(')?;
    let rest = body[open + 1..].trim_start().strip_prefix('*')?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("const ").unwrap_or(rest).trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    (is_ident(name) && rest[end..].trim_start().starts_with(')')).then(|| name.to_string())
}

/// The offset of the `)` that closes the `(` at the start of `text`.
fn matching_paren(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits `text` at the commas outside parentheses and brackets.
fn top_level_parts(text: &str) -> Vec<&str> {
    let (mut depth, mut start, mut parts) = (0usize, 0, Vec::new());
    for (i, c) in text.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// What a header statement declares: each name with its kind and the
/// normalised statement. `typedefs` are the function typedefs.
fn classify(statement: &str, typedefs: &BTreeSet<String>) -> Vec<(String, DeclKind, String)> {
    if let Some(rest) = statement.strip_prefix("DECLARE_PER_CPU_")
        && let Some(open) = rest.find('(')
        && rest[..open]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c == '_')
    {
        // DECLARE_PER_CPU_READ_MOSTLY and the like: another placement.
        return rest[open + 1..]
            .strip_suffix(')')
            .and_then(|inner| inner.rsplit_once(','))
            .map(|(_, name)| name.trim())
            .filter(|name| is_ident(name))
            .map(|name| {
                vec![(
                    name.to_string(),
                    DeclKind::Unsupported,
                    statement.to_string(),
                )]
            })
            .unwrap_or_default();
    }
    if let Some(inner) = statement
        .strip_prefix("DECLARE_PER_CPU(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return inner
            .rsplit_once(',')
            .map(|(_, name)| name.trim())
            .filter(|name| is_ident(name))
            .map(|name| vec![(name.to_string(), DeclKind::Variable, statement.to_string())])
            .unwrap_or_default();
    }
    if statement.starts_with("typedef") || statement.starts_with("static") {
        return Vec::new();
    }
    let (body, external) = match statement.strip_prefix("extern ") {
        Some(body) => (body, true),
        None => (statement, false),
    };
    if let Some((name, _)) = function_head(body) {
        return vec![(name.to_string(), DeclKind::Function, body.to_string())];
    }
    if let Some(name) = unsupported_name(body) {
        return vec![(name, DeclKind::Unsupported, body.to_string())];
    }
    if !external {
        return Vec::new();
    }
    let parts = top_level_parts(body);
    if parts.len() > 1 {
        return parts
            .iter()
            .filter_map(|part| variable_name(part))
            .map(|name| (name.to_string(), DeclKind::Multi, body.to_string()))
            .collect();
    }
    let Some(name) = variable_name(body) else {
        return Vec::new();
    };
    // `extern proc_handler x;`: a function declared through its typedef.
    let ty = body[..body.rfind(name).unwrap_or(0)].trim();
    let kind = if typedefs.contains(ty) && body.trim_end().ends_with(name) {
        DeclKind::Function
    } else {
        DeclKind::Variable
    };
    vec![(name.to_string(), kind, body.to_string())]
}

// Rust.

/// Where something is written: the file relative to the feature and the
/// line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    file: String,
    line: usize,
}

/// A bridge of `#[lunar::export(c_header)]` or `#[lunar::hook]`.
#[derive(Debug, Clone)]
struct Bridge {
    /// The C name: the `as` identifier, else the Rust name.
    id: String,
    /// The Rust name.
    name: String,
    /// The vendor hook, for a vendor hook bridge.
    hook: Option<String>,
    site: Site,
}

/// A glue entry of `lunar::indirect_call!`: name, arguments, targets.
type IndirectGlue = (String, Option<Vec<GlueArg>>, Vec<String>, Site);

/// What the Rust files of one object name.
#[derive(Debug, Default)]
struct Scan {
    /// `#[no_mangle]`, `#[export_name]`, `symbol:` and local macro names.
    definitions: BTreeMap<String, Vec<Site>>,
    bridges: Vec<Bridge>,
    /// `#[lunar::c_fn]`: C name, target.
    callbacks: Vec<(String, String, Site)>,
    /// Glue entries of `lunar::indirect_call!`.
    indirect: Vec<IndirectGlue>,
    /// The storage macros, as entries with their names.
    storage: Vec<(String, GlueEntry, Site)>,
    /// `rust_do_trace_<event>`: event, sites.
    traces: BTreeMap<String, Vec<Site>>,
    /// Malformed glue macros.
    problems: Vec<DeclProblem>,
}

impl Site {
    fn of(site: &GlueSite) -> Site {
        Site {
            file: site.file.clone(),
            line: site.line as usize,
        }
    }
}

impl Scan {
    /// What the plugin read of the Rust files of one glue root.
    fn of(scan: &GlueScan) -> Scan {
        let sites = |sites: &Vec<GlueSite>| sites.iter().map(Site::of).collect();
        Scan {
            definitions: scan
                .definitions
                .iter()
                .map(|(name, found)| (name.clone(), sites(found)))
                .collect(),
            bridges: scan
                .bridges
                .iter()
                .map(|bridge| Bridge {
                    id: bridge.id.clone(),
                    name: bridge.name.clone(),
                    hook: bridge.hook.clone(),
                    site: Site::of(&bridge.site),
                })
                .collect(),
            callbacks: scan
                .callbacks
                .iter()
                .map(|callback| {
                    (
                        callback.c_name.clone(),
                        callback.target.clone(),
                        Site::of(&callback.site),
                    )
                })
                .collect(),
            indirect: scan
                .indirect
                .iter()
                .map(|indirect| {
                    (
                        indirect.name.clone(),
                        indirect.args.clone(),
                        indirect.targets.clone(),
                        Site::of(&indirect.site),
                    )
                })
                .collect(),
            storage: scan
                .storage
                .iter()
                .map(|storage| {
                    let name = storage.name.clone();
                    let entry = match storage.kind {
                        GlueStorageKind::Srcu => GlueEntry::Srcu { name },
                        GlueStorageKind::PercpuSpinlock => GlueEntry::PercpuSpinlock { name },
                        GlueStorageKind::PercpuRwlock => GlueEntry::PercpuRwlock { name },
                        GlueStorageKind::AtomicNotifierHead => {
                            GlueEntry::AtomicNotifierHead { name }
                        }
                    };
                    (storage.name.clone(), entry, Site::of(&storage.site))
                })
                .collect(),
            traces: scan
                .traces
                .iter()
                .map(|(event, found)| (event.clone(), sites(found)))
                .collect(),
            problems: scan.problems.iter().map(DeclProblem::of).collect(),
        }
    }
}

// Classification.

/// One derived entry with its name, where it is defined or named, and the
/// header whose declaration it takes.
struct Derived {
    name: String,
    entry: GlueEntry,
    file: String,
    line: usize,
    header: Option<String>,
    target_header: Option<String>,
}

struct Derivation<'a> {
    headers: &'a Headers,
    golden: &'a BTreeMap<String, (bool, String)>,
    problems: &'a mut Vec<DeclProblem>,
    entries: Vec<Derived>,
    object: &'a str,
    /// The runtime's first crate, for messages.
    krate: Option<&'a str>,
}

impl Derivation<'_> {
    fn run(&mut self, scan: &Scan) {
        self.problems.extend(scan.problems.iter().cloned());
        let mut claimed: BTreeSet<&str> = BTreeSet::new();
        for bridge in &scan.bridges {
            claimed.insert(&bridge.id);
            claimed.insert(&bridge.name);
            let what = if bridge.hook.is_some() {
                "the vendor hook bridge"
            } else {
                "the export"
            };
            let Some((prototype, header)) = self.prototype(&bridge.id, what, &bridge.site) else {
                continue;
            };
            let entry = match &bridge.hook {
                Some(hook) => GlueEntry::Hook {
                    hook: hook.clone(),
                    prototype,
                },
                None => {
                    let (gpl, namespace) = self
                        .golden
                        .get(&bridge.id)
                        .cloned()
                        .unwrap_or((true, String::new()));
                    GlueEntry::Export {
                        prototype,
                        gpl,
                        namespace,
                    }
                }
            };
            self.push(&bridge.id, entry, &bridge.site, Some(header));
        }
        for (c_name, target, site) in &scan.callbacks {
            claimed.insert(c_name);
            claimed.insert(target);
            let attribute = format!("#[{}]", rust_runtime::item(self.krate, "c_fn"));
            if let Some((prototype, header)) = self.prototype(c_name, &attribute, site) {
                // The trampoline calls the Rust target, so the unit also
                // includes the header that declares it.
                let target_header = match self.headers.lookup(target) {
                    Ok(Some(decl)) if decl.kind == DeclKind::Function => Some(decl.file.clone()),
                    Ok(_) => {
                        self.problems.push(DeclProblem {
                            code: codes::E_DECL,
                            file: site.file.clone(),
                            line: Some(site.line),
                            message: format!(
                                "#[{}({c_name})] of object {} is on the Rust function {target}, which no header of the feature declares as a function: declare it in the feature's header",
                                rust_runtime::item(self.krate, "c_fn"),
                                self.object
                            ),
                        });
                        continue;
                    }
                    Err(problem) => {
                        self.problems.push(problem);
                        continue;
                    }
                };
                let entry = GlueEntry::Callback {
                    prototype,
                    target: target.clone(),
                    args: None,
                };
                self.push(c_name, entry, site, Some(header));
                if let Some(last) = self.entries.last_mut() {
                    last.target_header = target_header.filter(|t| Some(t) != last.header.as_ref());
                }
            }
        }
        for (name, args, targets, site) in &scan.indirect {
            claimed.insert(name);
            claimed.extend(targets.iter().map(String::as_str));
            let call = rust_runtime::item(self.krate, "indirect_call!");
            if let Some((prototype, header)) = self.prototype(name, &call, site) {
                let entry = GlueEntry::Indirect {
                    prototype,
                    args: args.clone(),
                    targets: targets.clone(),
                };
                self.push(name, entry, site, Some(header));
            }
        }
        for (name, entry, site) in &scan.storage {
            claimed.insert(name);
            self.push(name, entry.clone(), site, None);
        }
        for (event, sites) in &scan.traces {
            let bridge = format!("rust_do_trace_{event}");
            if let Some((prototype, header)) =
                self.prototype(&bridge, "the trace bridge", &sites[0])
            {
                let entry = GlueEntry::Trace {
                    event: event.clone(),
                    prototype,
                };
                self.push(&bridge, entry, &sites[0], Some(header));
            }
        }
        for (name, sites) in &scan.definitions {
            if claimed.contains(name.as_str()) || name.starts_with("rust_do_trace_") {
                continue;
            }
            let decl = match self.headers.lookup(name) {
                Ok(Some(decl)) => decl,
                Ok(None) => continue,
                Err(problem) => {
                    self.problems.push(problem);
                    continue;
                }
            };
            let entry = match decl.kind {
                DeclKind::Variable => {
                    let data = match DataDeclaration::parse(&decl.text) {
                        Ok(data) => data,
                        Err(err) => {
                            self.problems.push(DeclProblem {
                                code: codes::E_DECL,
                                file: decl.file.clone(),
                                line: Some(decl.line),
                                message: format!(
                                    "{name}, defined in Rust, is declared here as {err}"
                                ),
                            });
                            continue;
                        }
                    };
                    let export = match self.golden.get(name) {
                        None => None,
                        Some((gpl, namespace)) if namespace.is_empty() => Some(*gpl),
                        Some((_, namespace)) => {
                            self.problems.push(DeclProblem {
                                code: codes::E_DECL,
                                file: GOLDEN.to_string(),
                                line: None,
                                message: format!(
                                    "the glue data {name} is exported in the namespace {namespace}, which object glue does not support for data"
                                ),
                            });
                            continue;
                        }
                    };
                    GlueEntry::Declared { data, export }
                }
                DeclKind::Function => {
                    if let Err(err) = crate::kmi::export_gate::native_declaration(&decl.text) {
                        self.problems.push(DeclProblem {
                            code: codes::E_DECL,
                            file: decl.file.clone(),
                            line: Some(decl.line),
                            message: format!(
                                "{name}, defined in Rust, is declared here as \"{}\", which is not a named C prototype or \"<function typedef> {name}\": {err:#}",
                                decl.text
                            ),
                        });
                        continue;
                    }
                    GlueEntry::Native {
                        prototype: decl.text.clone(),
                    }
                }
                DeclKind::Multi | DeclKind::Unsupported => continue,
            };
            let header = decl.file.clone();
            self.push(name, entry, &sites[0], Some(header));
        }
    }

    /// The header prototype of `name`, which `what` (at `site`) requires (a
    /// named C function prototype), and the header that declares it.
    fn prototype(&mut self, name: &str, what: &str, site: &Site) -> Option<(String, String)> {
        let missing = |message: String| DeclProblem {
            code: codes::E_DECL,
            file: site.file.clone(),
            line: Some(site.line),
            message,
        };
        let decl = match self.headers.lookup(name) {
            Ok(Some(decl)) => decl,
            Ok(None) => {
                self.problems.push(missing(format!(
                    "{what} {name} of object {} needs its C prototype in a header of the feature, and none declares {name}",
                    self.object
                )));
                return None;
            }
            Err(problem) => {
                self.problems.push(problem);
                return None;
            }
        };
        if decl.kind != DeclKind::Function {
            self.problems.push(DeclProblem {
                code: codes::E_DECL,
                file: decl.file.clone(),
                line: Some(decl.line),
                message: format!(
                    "{what} {name} needs a C function prototype, and this header declares a variable: \"{}\"",
                    decl.text
                ),
            });
            return None;
        }
        if let Err(err) = crate::kmi::export_gate::glue_prototype(&decl.text) {
            self.problems.push(DeclProblem {
                code: codes::E_DECL,
                file: decl.file.clone(),
                line: Some(decl.line),
                message: format!(
                    "{what} {name} needs a C prototype with named parameters, and this header declares \"{}\": {err:#}",
                    decl.text
                ),
            });
            return None;
        }
        Some((decl.text.clone(), decl.file.clone()))
    }

    /// Adds `entry` for `name`, defined or named first at `site`, which
    /// takes the declaration of `header`.
    fn push(&mut self, name: &str, entry: GlueEntry, site: &Site, header: Option<String>) {
        self.entries.push(Derived {
            name: name.to_string(),
            entry,
            file: site.file.clone(),
            line: site.line,
            header,
            target_header: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::objects::ObjectGlueExt;
    use super::*;

    /// `build` parsed with its glue derived from `files`, and the problems: the Rust
    /// sources as the plugin read them ([`crate::build::facts::recorded::glue`]).
    fn derived(build: &str, files: &[(&str, &str)]) -> (BuildSpec, Vec<DeclProblem>) {
        let mut spec = BuildSpec::parse(build).unwrap();
        let paths: Vec<String> = files.iter().map(|(path, _)| (*path).to_string()).collect();
        let (crates, glue) = crate::build::facts::recorded::glue(files, &spec);
        let problems = derive(&paths, &mut spec, &crates, &glue, Some("lunar"), |path| {
            files
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, text)| (*text).to_string())
        })
        .unwrap();
        (spec, problems)
    }

    /// The entries of the glue unit of the first object.
    fn entries(spec: &BuildSpec) -> Vec<GlueEntry> {
        spec.object[0]
            .get_ref()
            .derived_glue
            .as_ref()
            .unwrap()
            .glue_entries()
            .cloned()
            .collect()
    }

    fn messages(problems: &[DeclProblem]) -> Vec<String> {
        problems
            .iter()
            .map(|p| format!("{}:{}: {}", p.file, p.line.unwrap_or(0), p.message))
            .collect()
    }

    const ONE: &str =
        "[[object]]\nname = \"one\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\nglue = true\n";

    fn data(text: &str, export: Option<bool>) -> GlueEntry {
        GlueEntry::Declared {
            data: DataDeclaration::parse(text).unwrap(),
            export,
        }
    }

    fn native(prototype: &str) -> GlueEntry {
        GlueEntry::Native {
            prototype: prototype.into(),
        }
    }

    #[test]
    fn definitions_that_a_header_declares_are_data_or_native() {
        let main = r#"
mod ffi;
#[no_mangle]
static mut counts: [u32; 8] = [0; 8];
#[no_mangle]
#[link_section = ".data..read_mostly"]
pub(crate) static mut window: u32 = 0;
#[export_name = "per_cpu_state"]
static STATE: u32 = 0;
#[cfg(CONFIG_X)]
#[no_mangle]
static mut conditional: u32 = 0;
#[no_mangle]
#[cfg(CONFIG_Y)]
extern "C" fn conditional_fn() {}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tick(cpu: i32) {}
#[no_mangle]
extern "C" fn handler(table: *const c_void) -> i32 { 0 }
#[no_mangle]
static undeclared: u32 = 0;
lunar::params! { symbol_prefix: "li", LIMIT: u32 { symbol: "mit" }, }
"#;
        let ffi = r#"
macro_rules! storage {
    ($($name:ident: $type:ty = $value:expr;)*) => {
        $(#[no_mangle] static mut $name: $type = $value;)*
    };
}
macro_rules! plain {
    ($name:ident) => { static $name: u32 = 0; };
}
storage!(levels: [u8; NR_LEVELS * 2] = [0; NR_LEVELS * 2]; flag: bool = false;);
plain!(not_glue);
"#;
        let header = r#"/* SPDX-License-Identifier: GPL-2.0 */
#ifndef ONE_H
#define ONE_H
#define NR_LEVELS \
	4
/* extern int commented; */
extern unsigned int counts[8];
extern unsigned int window __read_mostly;
DECLARE_PER_CPU(struct state, per_cpu_state);
extern unsigned int conditional;
void conditional_fn(void);
extern void tick(int cpu);
extern proc_handler handler;
extern u8 levels[NR_LEVELS * 2];
extern bool flag;
extern unsigned int not_glue;
extern unsigned int limit;
static inline int helper(void) { return 0; }
struct state { int a; };
#endif
"#;
        let (spec, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("ffi/mod.rs", ffi),
                ("ffi/one.h", header),
            ],
        );
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        assert_eq!(
            entries(&spec),
            [
                data("unsigned int counts[8]", None),
                data("bool flag", None),
                data("u8 levels[NR_LEVELS * 2]", None),
                data("unsigned int limit", None),
                data("DECLARE_PER_CPU(struct state, per_cpu_state)", None),
                data("unsigned int window __read_mostly", None),
                native("proc_handler handler"),
                native("void tick(int cpu)"),
            ]
        );
    }

    #[test]
    fn function_typedefs_of_the_headers_declare_functions() {
        let (spec, problems) = derived(
            ONE,
            &[
                (
                    "main.rs",
                    "#[no_mangle]\nextern \"C\" fn notify(v: i32) {}\n",
                ),
                (
                    "ffi/one.h",
                    "typedef void notify_fn(int value);\nextern notify_fn notify;\n",
                ),
            ],
        );
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        assert_eq!(entries(&spec), [native("notify_fn notify")]);
    }

    #[test]
    fn declarations_must_be_single_consistent_and_of_a_known_form() {
        let main = "#[no_mangle]\nstatic mut a: u32 = 0;\n#[no_mangle]\nstatic mut b: u32 = 0;\n#[no_mangle]\nstatic mut c: u32 = 0;\n#[no_mangle]\nstatic mut d: u32 = 0;\n";
        let (_, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                (
                    "ffi/one.h",
                    // `unused` disagrees with itself but nothing looks it up.
                    "extern unsigned int a, x;\nextern unsigned int b;\nextern int unused;\nextern long d __aligned(8);\n",
                ),
                (
                    "ffi/two.h",
                    "extern int b;\nextern unsigned int unused;\nextern unsigned int c __ro_after_init;\n",
                ),
                ("patches/0001.h", "extern int ignored, ignored2;\n"),
            ],
        );
        let messages = messages(&problems);
        assert_eq!(messages.len(), 4, "{messages:?}");
        assert!(
            messages[0].starts_with("ffi/one.h:1: a is declared only together with other names in \"unsigned int a, x\": split the declaration"),
            "{messages:?}"
        );
        assert!(
            messages[1].starts_with("ffi/two.h:1: b is declared as \"int b\" here and as \"unsigned int b\" in ffi/one.h:2"),
            "{messages:?}"
        );
        assert!(
            messages[2].starts_with("ffi/two.h:3: c, defined in Rust, is declared here as data declaration \"unsigned int c __ro_after_init\" ends with"),
            "{messages:?}"
        );
        assert!(
            messages[3].starts_with("ffi/one.h:4: d is declared as \"long d __aligned(8)\", a form object glue cannot read"),
            "{messages:?}"
        );
    }

    #[test]
    fn modules_follow_visibility_and_inline_blocks_and_cfg_skips_whole_items() {
        let main = r##"
#[path = r"alt.rs"] pub(crate) mod child;
#[cfg(test)] pub mod gated;
mod outer {
    mod inner;
}
#[cfg(test)]
mod tests {
    #[no_mangle]
    static mut in_test: u32 = 0;
    lunar::static_srcu!(test_domain);
}
#[cfg(CONFIG_X)]
fn gated_fn<A, B>() {
    rust_do_trace_gated();
    lunar::static_srcu!(gated_domain);
}
struct S {
    #[cfg(CONFIG_X)]
    a: u32,
    b: u32,
}
#[no_mangle]
static mut after_struct: u32 = 0;
#[export_name = r#"counter"#]
static COUNTER: u32 = 0;
#[cfg(CONFIG_X)]
#[lunar::export(c_header)]
fn gated_export() -> u32 { 0 }
#[cfg(CONFIG_X)]
#[lunar::c_fn(gated_c)]
fn gated_c_rust() {}
#[cfg(CONFIG_X)]
mod gated_mod {
    #[lunar::c_fn(nested_c)]
    fn nested_c_rust() {}
}
#[cfg(CONFIG_X)]
lunar::static_srcu!(direct_gated);
#[cfg(CONFIG_X)]
::lunar::percpu_rwlock!(rooted_gated);
"##;
        let header = "extern unsigned int via_path;\nextern unsigned int wrong_child;\nextern unsigned int gated_def;\nextern unsigned int nested;\nextern unsigned int in_test;\nextern unsigned int after_struct;\nextern unsigned int counter;\nvoid rust_do_trace_gated(void);\n";
        let (spec, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("alt.rs", "#[no_mangle]\nstatic mut via_path: u32 = 0;\n"),
                (
                    "child.rs",
                    "#[no_mangle]\nstatic mut wrong_child: u32 = 0;\n",
                ),
                ("gated.rs", "#[no_mangle]\nstatic mut gated_def: u32 = 0;\n"),
                (
                    "outer/inner.rs",
                    "#[no_mangle]\nstatic mut nested: u32 = 0;\n",
                ),
                ("ffi/one.h", header),
            ],
        );
        assert_eq!(
            messages(&problems),
            [
                "main.rs:28: #[lunar::export] under #[cfg]: object glue cannot gate it; move the condition into the function",
                "main.rs:31: #[lunar::c_fn] under #[cfg]: object glue cannot gate it; move the condition into the function",
                "main.rs:35: #[lunar::c_fn] under #[cfg]: object glue cannot gate it; move the condition into the function"
            ]
        );
        assert_eq!(
            entries(&spec),
            [
                data("unsigned int after_struct", None),
                data("unsigned int counter", None),
                data("unsigned int nested", None),
                data("unsigned int via_path", None),
                // A gated item still calls the bridge when its condition is
                // on; the bridge itself is harmless when it is off.
                GlueEntry::Trace {
                    event: "gated".into(),
                    prototype: "void rust_do_trace_gated(void)".into(),
                },
            ]
        );
    }

    #[test]
    fn declarators_that_glue_cannot_read_are_errors_when_used() {
        let main = "#[no_mangle]\nstatic mut notify: usize = 0;\n#[no_mangle]\nstatic mut limit: i32 = 0;\n#[no_mangle]\nextern \"C\" fn stop() {}\n";
        let header = "extern void (*notify)(int);\nextern int limit __attribute__((aligned(8)));\nvoid stop(void) __attribute__((noreturn));\nextern void (*unused)(int);\nextern int unused2 __aligned(8);\n";
        let (spec, problems) = derived(ONE, &[("main.rs", main), ("ffi/one.h", header)]);
        let messages = messages(&problems);
        assert_eq!(messages.len(), 3, "{messages:?}");
        for (message, (line, name)) in
            messages
                .iter()
                .zip([(2, "limit"), (1, "notify"), (3, "stop")])
        {
            assert!(
                message.starts_with(&format!("ffi/one.h:{line}: {name} is declared as ")),
                "{messages:?}"
            );
            assert!(
                message.contains("a form object glue cannot read"),
                "{messages:?}"
            );
        }
        assert!(entries(&spec).is_empty());
    }

    #[test]
    fn header_literals_c_blocks_and_attribute_forms() {
        let main = r#"
#[no_mangle]
static mut guarded: u32 = 0;
#[no_mangle]
static mut after_brace: u32 = 0;
#[no_mangle]
static mut mostly: u32 = 0;
#[no_mangle]
extern "C" fn log_msg(fmt: *const u8) {}
#[cfg_attr(CONFIG_X, allow(dead_code))]
#[no_mangle]
static mut lint_only: u32 = 0;
#[cfg_attr(CONFIG_X, no_mangle)]
static mut maybe: u32 = 0;
"#;
        let header = r#"#ifdef __cplusplus
extern "C" {
#endif
extern unsigned int guarded;
static const char open_brace = '{';
static const char *text = "}{";
extern unsigned int after_brace;
DECLARE_PER_CPU_READ_MOSTLY(unsigned int, mostly);
__printf(1, 2) void log_msg(const char *fmt, ...);
extern unsigned int lint_only;
#ifdef __cplusplus
}
#endif
"#;
        let (spec, problems) = derived(ONE, &[("main.rs", main), ("ffi/one.h", header)]);
        let messages = messages(&problems);
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(
            messages[0].starts_with("main.rs:13: #[cfg_attr] sets no_mangle"),
            "{messages:?}"
        );
        assert!(
            messages[1]
                .starts_with("ffi/one.h:9: log_msg is declared as \"__printf(1, 2) void log_msg"),
            "{messages:?}"
        );
        assert!(
            messages[2]
                .starts_with("ffi/one.h:8: mostly is declared as \"DECLARE_PER_CPU_READ_MOSTLY("),
            "{messages:?}"
        );
        assert_eq!(
            entries(&spec),
            [
                data("unsigned int after_brace", None),
                data("unsigned int guarded", None),
                data("unsigned int lint_only", None),
            ]
        );
    }

    #[test]
    fn header_prototypes_lose_the_spaces_inside_parentheses() {
        let main = "#[lunar::c_fn(cb)]\nfn cb_rust(a: i32, b: i32) {}\n";
        let header = "void cb(\n\tint a ,\n\tint b\n);\nvoid cb_rust(int a, int b);\nDECLARE_PER_CPU( int, spaced );\n";
        let (spec, problems) = derived(ONE, &[("main.rs", main), ("ffi/one.h", header)]);
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        assert_eq!(
            entries(&spec),
            [GlueEntry::Callback {
                prototype: "void cb(int a, int b)".into(),
                target: "cb_rust".into(),
                args: None,
            }]
        );
    }

    #[test]
    fn a_callback_includes_the_header_that_declares_its_rust_target() {
        let main = "#[lunar::c_fn(cb)]\nfn cb_rust(a: i32) {}\n";
        let (spec, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("ffi/one.h", "void cb(int a);\n"),
                ("ffi/rust.h", "void cb_rust(int a);\n"),
            ],
        );
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        let glue = spec.object[0].get_ref().derived_glue.as_ref().unwrap();
        assert_eq!(glue.includes(), ["ffi/one.h", "ffi/rust.h"]);
    }

    #[test]
    fn a_callback_whose_rust_target_no_header_declares_is_an_error() {
        let main = "#[lunar::c_fn(cb)]\nfn cb_rust(a: i32) {}\n";
        let (_, problems) = derived(
            ONE,
            &[("main.rs", main), ("ffi/one.h", "void cb(int a);\n")],
        );
        let messages = messages(&problems);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].starts_with("main.rs:1: #[lunar::c_fn(cb)] of object one is on the Rust function cb_rust, which no header of the feature declares as a function"),
            "{messages:?}"
        );
    }

    #[test]
    fn a_malformed_golden_is_an_error() {
        let main = "#[lunar::export(c_header)]\nfn get_level() -> u32 { 0 }\n";
        let (_, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("ffi/one.h", "u32 get_level(void);\n"),
                ("abi/expected-exports.symvers", "0x00000001\tget_level\n"),
            ],
        );
        let messages = messages(&problems);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].starts_with("abi/expected-exports.symvers:0: expected export list requires four or five tab-separated fields"),
            "{messages:?}"
        );
    }

    #[test]
    fn macros_give_exports_hooks_callbacks_indirect_calls_storage_and_traces() {
        let main = r#"
#[lunar::export(c_header)]
fn get_level() -> u32 { 0 }
#[lunar::export(c_header, id = level_set)]
fn set_level(v: u32) -> u32 { handlers::set(v) }
#[lunar::export(c_header)]
fn plain_export(v: u32) -> u32 { handlers::plain(v) }
#[lunar::hook(android_vh_exit, symbol = one_exit, abi)]
fn exit(data: &Data, task: &Task) {}
#[lunar::c_fn(timer_fn)]
fn timer_rust(t: *mut c_void) -> u32 { 0 }
#[lunar::c_fn(other_fn)]
fn other_rust(t: *mut c_void) -> u32 { 0 }
lunar::indirect_call! {
    call_send { targets: [timer_fn, other_fn], args: [conf, 80, 0], glue: true },
    call_plain { glue: true },
}
lunar::indirect_call! { ROUTE: T { function: handlers::x, caller: c"a", reference: c"b", logical: c"c" } }
lunar::static_srcu!(readers);
lunar::percpu_spinlock!(locks);
lunar::percpu_rwlock!(rwlocks,);
lunar::atomic_notifier_head!(chain: Data);
lunar::params! { LIMIT: i32 { perm: root_read, prefix: one, description: "Set the limit." }, }
fn fire() {
    unsafe { c::rust_do_trace_level_changed(1) };
}
"#;
        let header = r#"
u32 get_level(void);
u32 level_set(u32 value);
u32 plain_export(u32 value);
void one_exit(void *data, struct task_struct *task);
enum hrtimer_restart timer_fn(struct hrtimer *timer);
enum hrtimer_restart other_fn(struct hrtimer *timer);
enum hrtimer_restart timer_rust(struct hrtimer *timer);
enum hrtimer_restart other_rust(struct hrtimer *timer);
int call_send(send_fn fn, struct conf *conf, int size, int flags);
void call_plain(plain_fn fn, int value);
void rust_do_trace_level_changed(int level);
"#;
        let golden = "0x00000001\tget_level\t-\tEXPORT_SYMBOL\t\n0x00000002\tlevel_set\t-\tEXPORT_SYMBOL_GPL\tLEVELS\n";
        let (spec, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("ffi/one.h", header),
                ("abi/expected-exports.symvers", golden),
            ],
        );
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        let callback = |name: &str, target: &str| GlueEntry::Callback {
            prototype: format!("enum hrtimer_restart {name}(struct hrtimer *timer)"),
            target: target.into(),
            args: None,
        };
        assert_eq!(
            entries(&spec),
            [
                GlueEntry::Srcu {
                    name: "readers".into()
                },
                GlueEntry::AtomicNotifierHead {
                    name: "chain".into()
                },
                GlueEntry::PercpuSpinlock {
                    name: "locks".into()
                },
                GlueEntry::PercpuRwlock {
                    name: "rwlocks".into()
                },
                callback("other_fn", "other_rust"),
                callback("timer_fn", "timer_rust"),
                GlueEntry::Export {
                    prototype: "u32 get_level(void)".into(),
                    gpl: false,
                    namespace: String::new(),
                },
                GlueEntry::Export {
                    prototype: "u32 level_set(u32 value)".into(),
                    gpl: true,
                    namespace: "LEVELS".into(),
                },
                // Not in the golden: GPL without a namespace.
                GlueEntry::Export {
                    prototype: "u32 plain_export(u32 value)".into(),
                    gpl: true,
                    namespace: String::new(),
                },
                GlueEntry::Trace {
                    event: "level_changed".into(),
                    prototype: "void rust_do_trace_level_changed(int level)".into(),
                },
                GlueEntry::Hook {
                    hook: "android_vh_exit".into(),
                    prototype: "void one_exit(void *data, struct task_struct *task)".into(),
                },
                GlueEntry::Indirect {
                    prototype: "void call_plain(plain_fn fn, int value)".into(),
                    args: None,
                    targets: Vec::new(),
                },
                GlueEntry::Indirect {
                    prototype: "int call_send(send_fn fn, struct conf *conf, int size, int flags)"
                        .into(),
                    args: Some(vec![
                        GlueArg::Parameter("conf".into()),
                        GlueArg::Integer(80),
                        GlueArg::Integer(0),
                    ]),
                    targets: vec!["timer_fn".into(), "other_fn".into()],
                },
            ]
        );
    }

    #[test]
    fn indirect_blocks_distinguish_routes_and_forwarding() {
        let main = r#"
lunar::indirect_call! {
    pub(crate) PLAIN { logical: c"stock", caller: c"caller", reference: c"reference" },
    LOCAL: unsafe extern "C" fn(u32, u32) { function: handler::local, caller: c"x", reference: c"y", logical: c"z" },
    #[cfg(CONFIG_TEST)] gated { glue: true },
    forward { glue: true },
    empty { args: [], glue: true },
}
"#;
        let header = "void forward(cb_t fn, int data);\nvoid empty(cb_t fn);\n";
        let (spec, problems) = derived(ONE, &[("main.rs", main), ("ffi/one.h", header)]);
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        assert_eq!(
            entries(&spec),
            [
                GlueEntry::Indirect {
                    prototype: "void empty(cb_t fn)".into(),
                    args: Some(vec![]),
                    targets: vec![],
                },
                GlueEntry::Indirect {
                    prototype: "void forward(cb_t fn, int data)".into(),
                    args: None,
                    targets: vec![],
                },
            ]
        );
        let (_, problems) = derived(
            ONE,
            &[(
                "main.rs",
                "lunar::indirect_call! { invalid { args: [1 + 2], glue: true } }",
            )],
        );
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, codes::E_DECL);
        assert!(
            problems[0]
                .message
                .contains("neither a parameter name nor an integer")
        );
    }

    #[test]
    fn names_that_macros_need_must_have_a_named_prototype() {
        let main = r#"
#[lunar::c_fn(missing)]
fn target() {}
lunar::indirect_call! { unnamed { glue: true } }
#[lunar::export(c_header)]
fn variable() -> u32 { 0 }
fn f() { rust_do_trace_gone(); }
"#;
        let header = "void unnamed(cb_t, int);\nextern u32 variable;\n";
        let (_, problems) = derived(ONE, &[("main.rs", main), ("ffi/one.h", header)]);
        let messages = messages(&problems);
        for expected in [
            "ffi/one.h:2: the export variable needs a C function prototype",
            "main.rs:2: #[lunar::c_fn] missing of object one needs its C prototype in a header of the feature, and none declares missing",
            "ffi/one.h:1: lunar::indirect_call! unnamed needs a C prototype with named parameters",
            "main.rs:7: the trace bridge rust_do_trace_gone of object one needs its C prototype",
        ] {
            assert!(
                messages.iter().any(|m| m.starts_with(expected)),
                "{expected} in {messages:?}"
            );
        }
        assert_eq!(messages.len(), 4, "{messages:?}");
    }

    #[test]
    fn one_unit_takes_the_glue_of_every_file_and_records_its_headers() {
        let build = r#"
[[object]]
name = "walt"
sources = ["walt.c", "main.rs"]
when = "enable"
glue = true
"#;
        let files = [
            (
                "main.rs",
                "mod ffi;\n#[no_mangle]\nstatic mut top: u32 = 0;\nlunar::static_srcu!(readers);\n",
            ),
            ("ffi/mod.rs", "mod avg;\n#[cfg(test)]\nmod tests;\n"),
            (
                "ffi/tests.rs",
                "#[no_mangle]\nstatic mut tested: u32 = 0;\n",
            ),
            (
                "ffi/avg.rs",
                "mod deep;\n#[path = \"../shared/extra.rs\"]\nmod extra;\n#[no_mangle]\nstatic mut avg: u32 = 0;\n",
            ),
            (
                "ffi/avg/deep.rs",
                "#[no_mangle]\nextern \"C\" fn deep() {}\n",
            ),
            (
                "shared/extra.rs",
                "#[no_mangle]\nstatic mut extra: u32 = 0;\n",
            ),
            ("ffi/avg.h", "extern int avg;\nvoid deep(void);\n"),
            ("ffi/one.h", "extern int top;\nextern int extra;\n"),
            ("include/unused.h", "extern int tested;\n"),
        ];
        let (spec, problems) = derived(build, &files);
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        let glue = spec.object[0].get_ref().derived_glue.clone().unwrap();
        let listed: Vec<(String, Option<&str>)> = glue
            .entries
            .iter()
            .map(|derived| {
                let name = match &derived.entry {
                    GlueEntry::Declared { data, .. } => data.name.clone(),
                    GlueEntry::Native { prototype } => prototype.clone(),
                    GlueEntry::Srcu { name } => name.clone(),
                    other => format!("{other:?}"),
                };
                (name, derived.header.as_deref())
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("readers".to_string(), None),
                ("avg".into(), Some("ffi/avg.h")),
                ("extra".into(), Some("ffi/one.h")),
                ("top".into(), Some("ffi/one.h")),
                ("void deep(void)".into(), Some("ffi/avg.h")),
            ]
        );
        assert_eq!(glue.includes(), ["ffi/avg.h", "ffi/one.h"]);
    }

    #[test]
    fn a_file_two_objects_include_must_not_hold_glue() {
        let build = r#"
[[object]]
name = "first"
sources = ["first/main.rs"]
when = "enable"
glue = true
[[object]]
name = "second"
sources = ["second/main.rs"]
when = "enable"
glue = true
"#;
        let files = [
            ("first/main.rs", "#[path = \"../ffi/mod.rs\"]\nmod ffi;\n"),
            ("second/main.rs", "#[path = \"../ffi/mod.rs\"]\nmod ffi;\n"),
            ("ffi/mod.rs", "pub(crate) fn helper() {}\n"),
            ("ffi/one.h", "extern int shared;\n"),
        ];
        let (_, problems) = derived(build, &files);
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        let mut shared = files.to_vec();
        shared[2] = ("ffi/mod.rs", "#[no_mangle]\nstatic mut shared: i32 = 0;\n");
        let (_, problems) = derived(build, &shared);
        assert_eq!(
            messages(&problems),
            [
                "ffi/mod.rs:1: glue shared of object second is also reached from object first (ffi/mod.rs): a file that two objects include must not define or declare glue"
            ]
        );
    }

    #[test]
    fn glue_macros_must_be_written_with_their_path() {
        let build = r#"
[[object]]
name = "first"
sources = ["first/main.rs"]
when = "enable"
glue = true
[[object]]
name = "second"
sources = ["second/main.rs"]
when = "enable"
glue = true
[[object]]
name = "plain"
sources = ["plain/main.rs"]
when = "enable"
"#;
        let shared = r#"use lunar::{export, static_srcu};
#[export(c_header)] fn level() -> u32 { 0 }
static_srcu!(readers);
other::static_srcu!(x);
// export!(in_a_comment);
const TEXT: &str = "c_fn!(in_a_string)";
macro_rules! indirect_call { () => {} }
fn f() -> bool { let export = 1; export != 0 }
"#;
        let files = [
            ("first/main.rs", "#[path = \"../ffi/mod.rs\"]\nmod ffi;\n"),
            (
                "second/main.rs",
                "#[path = \"../ffi/mod.rs\"]\nmod ffi;\n::lunar::static_srcu!(own);\n",
            ),
            ("ffi/mod.rs", shared),
            (
                "plain/main.rs",
                "use lunar::export;\n#[export(c_header)] fn plain() {}\n",
            ),
        ];
        let (_, problems) = derived(build, &files);
        let path = |line: usize, name: &str| {
            format!(
                "ffi/mod.rs:{line}: {name}!: call lunar::{name}! with its path; object glue is derived only from that form"
            )
        };
        assert_eq!(
            messages(&problems),
            [
                "ffi/mod.rs:2: #[export]: write #[lunar::export] with its path; object glue is derived only from that form".to_string(),
                path(3, "static_srcu"),
                path(4, "static_srcu")
            ]
        );
    }

    #[test]
    fn exported_data_takes_the_golden_kind_and_refuses_a_namespace() {
        let main = "#[no_mangle]\nstatic mut a: u32 = 0;\n#[no_mangle]\nstatic mut b: u32 = 0;\n#[no_mangle]\nstatic mut c: u32 = 0;\n";
        let header = "extern u32 a;\nextern u32 b;\nextern u32 c;\n";
        let golden =
            "# comment\n0x00000001\ta\t-\tEXPORT_SYMBOL\n0x00000002\tb\t-\tEXPORT_SYMBOL_GPL\t\n";
        let (spec, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("ffi/one.h", header),
                ("abi/expected-exports.symvers", golden),
            ],
        );
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        assert_eq!(
            entries(&spec),
            [
                data("u32 a", Some(false)),
                data("u32 b", Some(true)),
                data("u32 c", None)
            ]
        );
        let (_, problems) = derived(
            ONE,
            &[
                ("main.rs", main),
                ("ffi/one.h", header),
                (
                    "abi/expected-exports.symvers",
                    "0x00000001\tc\t-\tEXPORT_SYMBOL_GPL\tNS\n",
                ),
            ],
        );
        assert_eq!(
            messages(&problems),
            [
                "abi/expected-exports.symvers:0: the glue data c is exported in the namespace NS, which object glue does not support for data"
            ]
        );
    }

    const WITH_BINDGEN: &str =
        "[rust]\nbindgen = { header = \"ffi/one.h\", functions = [\"state_read\"] }\n";

    fn helper(name: &str, prototype: &str, header: &str) -> Helper {
        Helper {
            name: name.into(),
            prototype: prototype.into(),
            header: header.into(),
        }
    }

    #[test]
    fn helpers_are_marked_definitions_also_inside_preprocessor_guards() {
        let one = r#"#ifndef ONE_H
#define ONE_H
#include <lunar/rust/helper.h>
#define LUNAR_RUST_HELPER_ALIAS LUNAR_RUST_HELPER int alias(void) { return 0; }
#ifndef __BINDGEN__
/* LUNAR_RUST_HELPER int commented(void) { return 0; } */
LUNAR_RUST_HELPER unsigned long
one_lock(spinlock_t *lock)
{
	unsigned long flags;

	spin_lock_irqsave(lock, flags);
	return flags;
}
#endif
LUNAR_RUST_HELPER void one_unlock( spinlock_t *lock ,
				  unsigned long flags ) { spin_unlock_irqrestore(lock, flags); }
static inline int not_a_helper(void) { return 0; }
extern unsigned int counts[2];
#endif
"#;
        let two = "LUNAR_RUST_HELPER const struct cpumask *two_mask(int cpu)\n{\n\treturn cpumask_of(cpu);\n}\n";
        let main = "#[no_mangle]\nstatic mut counts: [u32; 2] = [0; 2];\n";
        let build = format!("{ONE}{WITH_BINDGEN}");
        let files = [("main.rs", main), ("ffi/one.h", one), ("ffi/two.h", two)];
        let (spec, problems) = derived(&build, &files);
        assert!(problems.is_empty(), "{:?}", messages(&problems));
        let glue = spec.object[0].get_ref().derived_glue.clone().unwrap();
        assert_eq!(
            glue.helpers,
            [
                helper(
                    "one_lock",
                    "unsigned long one_lock(spinlock_t *lock)",
                    "ffi/one.h"
                ),
                helper(
                    "one_unlock",
                    "void one_unlock(spinlock_t *lock, unsigned long flags)",
                    "ffi/one.h"
                ),
                helper(
                    "two_mask",
                    "const struct cpumask *two_mask(int cpu)",
                    "ffi/two.h"
                ),
            ]
        );
        assert_eq!(glue.includes(), ["ffi/one.h", "ffi/two.h"]);
        assert_eq!(entries(&spec), [data("unsigned int counts[2]", None)]);
        // A helper is no declaration of a glue entry.
        let (spec, problems) = derived(
            &build,
            &[
                ("main.rs", "#[lunar::c_fn(one_lock)]\nfn lock_rust() {}\n"),
                files[1],
            ],
        );
        assert!(entries(&spec).is_empty());
        assert_eq!(
            messages(&problems),
            [
                "main.rs:1: #[lunar::c_fn] one_lock of object one needs its C prototype in a header of the feature, and none declares one_lock"
            ]
        );
    }

    #[test]
    fn helpers_must_be_single_definitions_of_the_one_glue_object() {
        let one = "LUNAR_RUST_HELPER int good(int a) { return a; }\n";
        let main = ("main.rs", "");
        let header = |text: &'static str| ("ffi/one.h", text);
        let build = format!("{ONE}{WITH_BINDGEN}");
        for (text, expected) in [
            (
                "LUNAR_RUST_HELPER int declared(int a);\n",
                "ffi/one.h:1: LUNAR_RUST_HELPER must start a function definition \"LUNAR_RUST_HELPER <type> <name>(<parameters>) { ... }\", and \"LUNAR_RUST_HELPER int declared(int a)\" is a declaration",
            ),
            (
                "\nLUNAR_RUST_HELPER struct state { int a; };\n",
                "ffi/one.h:2: LUNAR_RUST_HELPER must be followed by a function definition \"<type> <name>(<parameters>) { ... }\", not \"struct state {\"",
            ),
            (
                "LUNAR_RUST_HELPER static inline int twice(int a) { return a; }\n",
                "ffi/one.h:1: LUNAR_RUST_HELPER twice has \"static\"; the marker gives the storage class, so leave it out",
            ),
            (
                "LUNAR_RUST_HELPER int good(int a) { return a; }\n\nLUNAR_RUST_HELPER int good(int a) { return 0; }\n",
                "ffi/one.h:3: LUNAR_RUST_HELPER good is defined here and in ffi/one.h:1: define a helper once, with any condition inside its body",
            ),
            (
                "#ifndef ONE_H\n#define ONE_H\n#ifdef CONFIG_X\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n#endif\n",
                "ffi/one.h:4: LUNAR_RUST_HELPER int good(int a) is inside \"#ifdef CONFIG_X\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body",
            ),
            (
                "#ifndef ONE_H\n#define ONE_H\n#ifndef HAVE_GOOD\n#define HAVE_GOOD 1\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n#endif\n",
                "ffi/one.h:5: LUNAR_RUST_HELPER int good(int a) is inside \"#ifndef HAVE_GOOD\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body",
            ),
            (
                "#ifndef HAVE_GOOD\n#define HAVE_GOOD\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\nint always(void);\n",
                "ffi/one.h:3: LUNAR_RUST_HELPER int good(int a) is inside \"#ifndef HAVE_GOOD\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body",
            ),
            (
                "#if !definedONE_H\n#define ONE_H\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n",
                "ffi/one.h:3: LUNAR_RUST_HELPER int good(int a) is inside \"#if !definedONE_H\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body",
            ),
            (
                "LUNAR_RUST_HELPER int good(int a\n#ifdef CONFIG_X\n, int b\n#endif\n)\n{\n\treturn a;\n}\n",
                "ffi/one.h:1: LUNAR_RUST_HELPER int good(int a, int b) is inside \"#ifdef CONFIG_X\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body",
            ),
            (
                "#ifndef __BINDGEN__\nint c_only(void);\n#else\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n",
                "ffi/one.h:4: LUNAR_RUST_HELPER int good(int a) is inside \"#else\": the glue unit defines and bindgen declares every helper whatever the configuration, so define it unconditionally and put the condition inside its body",
            ),
        ] {
            let (_, problems) = derived(&build, &[main, header(text)]);
            assert_eq!(messages(&problems), [expected]);
        }
        // An include guard and a block hidden from bindgen are no conditions.
        for text in [
            "#ifndef ONE_H\n#define ONE_H\n#ifndef __BINDGEN__\nLUNAR_RUST_HELPER int good(int a)\n{\n#ifdef CONFIG_X\n\treturn 0;\n#endif\n\treturn a;\n}\n#endif\n#endif\n",
            "#if !defined(__BINDGEN__)\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n",
            "#if !defined(ONE_H)\n#define ONE_H\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n",
            "\n#if ! defined ONE_H\n#define ONE_H\nLUNAR_RUST_HELPER int good(int a) { return a; }\n#endif\n\n",
        ] {
            let (_, problems) = derived(&build, &[main, header(text)]);
            assert!(problems.is_empty(), "{text}: {:?}", messages(&problems));
        }
        // Without bindgen, without a glue object, with two.
        let (spec, problems) = derived(ONE, &[main, header(one)]);
        assert_eq!(
            messages(&problems),
            [
                "ffi/one.h:1: LUNAR_RUST_HELPER good: helpers reach Rust through bindgen, and the feature has no [rust] bindgen"
            ]
        );
        assert_eq!(
            spec.object[0]
                .get_ref()
                .derived_glue
                .as_ref()
                .unwrap()
                .helpers[0]
                .name,
            "good"
        );
        let plain = format!("{}{WITH_BINDGEN}", ONE.replace("glue = true\n", ""));
        let (spec, problems) = derived(
            &plain,
            &[main, header(one), ("ffi/other.h", "extern int x;\n")],
        );
        assert_eq!(
            messages(&problems),
            [
                "ffi/one.h:1: LUNAR_RUST_HELPER good: the feature has no object with glue = true, whose glue unit would define its helpers; set glue = true on the object whose Rust calls them"
            ]
        );
        assert!(spec.object[0].get_ref().derived_glue.is_none());
        let two = format!(
            "{ONE}[[object]]\nname = \"two\"\nsources = [\"two.rs\"]\nwhen = \"enable\"\nglue = true\n{WITH_BINDGEN}"
        );
        let (spec, problems) = derived(&two, &[main, ("two.rs", ""), header(one)]);
        assert_eq!(
            messages(&problems),
            [
                "ffi/one.h:1: LUNAR_RUST_HELPER good: the feature has several objects with glue = true (one, two), and helpers are defined by the unit of exactly one"
            ]
        );
        assert!(spec.object.iter().all(|o| {
            o.get_ref()
                .derived_glue
                .as_ref()
                .unwrap()
                .helpers
                .is_empty()
        }));
    }

    #[test]
    fn header_statements_skip_comments_preprocessor_lines_and_bodies() {
        let text = "/* a; b */\n#define X(a) \\\n\tfoo(a);\nint f(int a);\nstruct s {\n\tint x;\n};\nstatic inline void g(void)\n{\n\th();\n}\nextern  unsigned\n  int y;\n";
        assert_eq!(
            items(text).statements,
            [
                (4, "int f(int a)".to_string()),
                (12, "extern unsigned int y".to_string())
            ]
        );
        let typedefs = BTreeSet::from(["proc_handler".to_string()]);
        let kinds = |s: &str| {
            classify(s, &typedefs)
                .into_iter()
                .map(|(name, kind, text)| format!("{name} {kind:?} {text}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds("extern int f(int a)"), ["f Function int f(int a)"]);
        assert_eq!(kinds("typedef int t(int a)"), Vec::<String>::new());
        assert_eq!(
            kinds("static_assert(sizeof(int) == 4)"),
            Vec::<String>::new()
        );
        assert_eq!(kinds("DECLARE_HOOK(x, y)"), Vec::<String>::new());
        assert_eq!(kinds("int x"), Vec::<String>::new());
        assert_eq!(
            kinds("extern proc_handler h"),
            ["h Function proc_handler h"]
        );
        assert_eq!(
            kinds("extern proc_handler *h"),
            ["h Variable proc_handler *h"]
        );
        assert_eq!(
            kinds("extern int a, *b, c[2]"),
            [
                "a Multi int a, *b, c[2]",
                "b Multi int a, *b, c[2]",
                "c Multi int a, *b, c[2]"
            ]
        );
        assert_eq!(
            kinds("extern DECLARE_BITMAP(bits, NR)"),
            Vec::<String>::new()
        );
        assert_eq!(
            kinds("extern void (*cb)(int)"),
            ["cb Unsupported void (*cb)(int)"]
        );
        assert_eq!(
            kinds("extern int x __attribute__((aligned(8)))"),
            ["x Unsupported int x __attribute__((aligned(8)))"]
        );
    }
}
