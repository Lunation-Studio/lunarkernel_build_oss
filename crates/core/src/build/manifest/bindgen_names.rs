// SPDX-License-Identifier: Apache-2.0
//! The names a feature-local C header declares, for `[rust] bindgen
//! allowlist_file`.
//!
//! This is a scan of declarations, not a C parser: every `#if` branch is
//! read, and `static` or `inline` functions are left out because bindgen
//! does not bind them.

use super::objects::C_KEYWORDS;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// The names found in a set of headers, in file order without repeats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderNames {
    /// Struct, union and enum tags and typedef names.
    pub types: Vec<String>,
    /// `extern` variables, `DECLARE_*(…, name)` declarations, enumerators
    /// and object-like macros with a value.
    pub vars: Vec<String>,
    /// Non-static function prototypes.
    pub functions: Vec<String>,
}

impl HeaderNames {
    fn push(list: &mut Vec<String>, name: &str) {
        if !list.iter().any(|known| known == name) {
            list.push(name.to_string());
        }
    }

    /// Adds the declarations of the C header text `text`.
    pub fn scan(&mut self, text: &str) {
        let (code, directives) = strip(text);
        for directive in &directives {
            if let Some(name) = macro_constant(directive) {
                Self::push(&mut self.vars, name);
            }
        }
        let tokens = tokens(&code);
        let mut depth = 0usize;
        let mut enum_depth = None;
        // Parentheses open inside an enum body, as in `A = max(B, C)`.
        let mut enum_parens = 0usize;
        let mut statement: Vec<&str> = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            let token = token.as_str();
            if enum_depth == Some(depth) {
                match token {
                    "(" => enum_parens += 1,
                    ")" => enum_parens = enum_parens.saturating_sub(1),
                    _ => {}
                }
            }
            if enum_depth == Some(depth)
                && enum_parens == 0
                && ident(token)
                && matches!(tokens[index - 1].as_str(), "{" | ",")
            {
                Self::push(&mut self.vars, token);
            }
            if token == "{" {
                let tag = index >= 1 && tokens[index - 1] == "enum"
                    || index >= 2 && tokens[index - 2] == "enum";
                if tag && enum_depth.is_none() {
                    enum_depth = Some(depth + 1);
                }
                // A tag defined here at any depth: struct a { struct b { … } x; }.
                if index >= 2
                    && matches!(tokens[index - 2].as_str(), "struct" | "union" | "enum")
                    && ident(&tokens[index - 1])
                {
                    Self::push(&mut self.types, &tokens[index - 1]);
                }
                if depth == 0 {
                    statement.push("{}");
                }
                depth += 1;
                continue;
            }
            if token == "}" {
                if enum_depth == Some(depth) {
                    enum_depth = None;
                    enum_parens = 0;
                }
                depth = depth.saturating_sub(1);
                // A function definition ends with its body.
                if depth == 0 && statement.len() >= 2 && statement[statement.len() - 2] == ")" {
                    statement.clear();
                }
                continue;
            }
            if depth > 0 {
                continue;
            }
            if token == ";" {
                self.statement(&statement);
                statement.clear();
            } else {
                statement.push(token);
            }
        }
    }

    fn statement(&mut self, words: &[&str]) {
        let Some(first) = words.first() else { return };
        if words.contains(&"static") || words.contains(&"inline") {
            return;
        }
        if *first == "typedef" {
            let name = pointer_name(words).or_else(|| last_ident(words));
            if let Some(name) = name {
                Self::push(&mut self.types, name);
            }
            return;
        }
        if first.starts_with("DECLARE_") && words.get(1) == Some(&"(") {
            if let Some(name) = last_ident(words) {
                Self::push(&mut self.vars, name);
            }
            return;
        }
        if let Some(name) = pointer_name(words) {
            if *first == "extern" {
                Self::push(&mut self.vars, name);
            }
            return;
        }
        // A function that returns a function pointer: `void (*get(void))(int)`.
        if let Some(name) = words.windows(4).find_map(|w| match w {
            ["(", "*", name, "("] if ident(name) => Some(*name),
            _ => None,
        }) {
            Self::push(&mut self.functions, name);
            return;
        }
        let bracket = words.iter().position(|w| *w == "[");
        if let Some(open) = words.iter().enumerate().position(|(i, w)| {
            *w == "(" && i > 0 && ident(words[i - 1]) && !words[i - 1].starts_with("__")
        }) {
            let name = words[open - 1];
            if bracket.is_some_and(|bracket| bracket < open) {
                // An array extent such as [BITS_TO_LONGS(N)]: a variable.
            } else if name == "DECLARE_BITMAP" {
                let arg = words.get(open + 1).filter(|w| ident(w));
                if let (Some(arg), "extern") = (arg, *first) {
                    Self::push(&mut self.vars, arg);
                }
                return;
            } else if macro_name(name)
                || matches!(name, "static_assert" | "_Static_assert")
                || C_KEYWORDS.contains(&name)
                || open < 2
            {
                // A macro call, or a call with no return type before it
                // such as `module_param(x, int, 0644)`.
                return;
            } else {
                if !matches!(name, "struct" | "union" | "enum") {
                    Self::push(&mut self.functions, name);
                }
                return;
            }
        }
        if *first == "extern"
            && !words.contains(&"{}")
            && let Some(name) = last_ident(words)
        {
            Self::push(&mut self.vars, name);
        }
    }

    /// Adds every file of `dir` whose path relative to `dir` matches one of
    /// `patterns`, in path order. Returns the patterns that match no header,
    /// or an error when a matched header cannot be read as UTF-8 text.
    pub fn scan_dir(&mut self, dir: &Path, patterns: &[String]) -> Result<Vec<String>, String> {
        let mut files = Vec::new();
        list(dir, "", &mut files);
        files.sort();
        let mut unmatched = Vec::new();
        let mut matched = BTreeSet::new();
        for pattern in patterns {
            let hits: Vec<&String> = files
                .iter()
                .filter(|file| file.ends_with(".h") && path_glob(pattern, file))
                .collect();
            if hits.is_empty() {
                unmatched.push(pattern.clone());
            }
            matched.extend(hits);
        }
        for file in matched {
            let text = fs::read_to_string(dir.join(file))
                .map_err(|err| format!("cannot read the allowlist header {file}: {err}; convert it to UTF-8 text or leave it out of rust.bindgen.allowlist_file"))?;
            self.scan(&text);
        }
        Ok(unmatched)
    }
}

fn list(dir: &Path, prefix: &str, files: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir.join(prefix)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => list(dir, &path, files),
            Ok(kind) if kind.is_file() => files.push(path),
            _ => {}
        }
    }
}

/// `pattern` matches `path` segment by segment; `*` and `?` stay within a
/// segment.
pub fn path_glob(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    pattern.len() == path.len()
        && pattern
            .iter()
            .zip(&path)
            .all(|(p, v)| crate::source::glob_match(p, v))
}

fn ident(word: &str) -> bool {
    let mut chars = word.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A macro written in capitals, such as `BITS_TO_LONGS`.
fn macro_name(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_uppercase()) && !word.chars().any(|c| c.is_ascii_lowercase())
}

/// The name in a leading `( * name )`, as in a function pointer: the first
/// parenthesis of the declaration opens it.
fn pointer_name<'a>(words: &[&'a str]) -> Option<&'a str> {
    let open = words.iter().position(|w| *w == "(")?;
    match words.get(open..open + 4)? {
        ["(", "*", name, ")"] if ident(name) => Some(name),
        _ => None,
    }
}

/// The last identifier before any `[`, `=` or `__attribute__`.
fn last_ident<'a>(words: &[&'a str]) -> Option<&'a str> {
    let end = words
        .iter()
        .position(|w| matches!(*w, "[" | "=" | "__attribute__"))
        .unwrap_or(words.len());
    words[..end]
        .iter()
        .rev()
        .find(|w| ident(w) && !w.starts_with("__"))
        .copied()
}

/// The name of `define NAME value` (a directive without its `#`), unless
/// the macro takes parameters or has no value.
fn macro_constant(directive: &str) -> Option<&str> {
    let rest = directive.trim_start().strip_prefix("define")?;
    let rest = rest.strip_prefix([' ', '\t'])?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (name, value) = rest.split_at(end);
    (ident(name) && !value.starts_with('(') && !value.trim().is_empty()).then_some(name)
}

/// `text` without comments, preprocessor lines and string contents, and the
/// preprocessor lines without their `#`.
fn strip(text: &str) -> (String, Vec<String>) {
    let text = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    let mut line_start = true;
    let mut directives = Vec::new();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
                continue;
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                out.push('\n');
                line_start = true;
                continue;
            }
            '#' if line_start => {
                let mut directive = String::new();
                while let Some(c) = chars.next() {
                    if c == '\n' {
                        break;
                    }
                    if c == '/' && chars.peek() == Some(&'*') {
                        chars.next();
                        let mut last = ' ';
                        for c in chars.by_ref() {
                            if last == '*' && c == '/' {
                                break;
                            }
                            last = c;
                        }
                        directive.push(' ');
                        continue;
                    }
                    if c == '/' && chars.peek() == Some(&'/') {
                        for c in chars.by_ref() {
                            if c == '\n' {
                                break;
                            }
                        }
                        break;
                    }
                    directive.push(c);
                }
                directives.push(directive);
                out.push('\n');
                continue;
            }
            '"' | '\'' => {
                let mut escaped = false;
                for d in chars.by_ref() {
                    if !escaped && d == c {
                        break;
                    }
                    escaped = !escaped && d == '\\';
                }
                out.push_str(" 0 ");
            }
            '\n' => {
                out.push('\n');
                line_start = true;
                continue;
            }
            c if c.is_whitespace() => out.push(' '),
            c => out.push(c),
        }
        if !c.is_whitespace() {
            line_start = false;
        }
    }
    (out, directives)
}

fn tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            tokens.push(std::mem::take(&mut word));
        }
        if !c.is_whitespace() {
            tokens.push(c.to_string());
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_top_level_declarations() {
        let mut names = HeaderNames::default();
        names.scan(
            "/* c */\n#ifndef X_H\n#define X_H\n#define LIMIT 4 /* cpus */\n#define MASK(x) (1 << (x))\nstruct a { struct b { int y; } x; };\nstruct fwd;\ntypedef unsigned int count_t;\ntypedef void (*probe_t)(int cpu);\ntypedef struct { int z; } anon_t;\nenum mode { M_A = 1, M_B = (2 + LIMIT), };\nenum { ANON_A };\nextern unsigned int limit[2];\nextern void (*hook)(void);\nvoid with_cb(void (*cb)(int));\nDECLARE_PER_CPU(struct a, pcp);\nextern DECLARE_BITMAP(mask, 8);\nextern unsigned long bits[BITS_TO_LONGS(8)];\nstatic_assert(sizeof(int) == 4);\nint run(int cpu, const char *name);\n__printf(1, 2) void say(const char *fmt, ...);\nstatic inline int helper(void) { return run(0, \"x;\"); }\nvoid done(void) __attribute__((cold));\n#endif\n",
        );
        assert_eq!(
            names.types,
            ["a", "b", "count_t", "probe_t", "anon_t", "mode"]
        );
        assert_eq!(
            names.vars,
            [
                "LIMIT", "M_A", "M_B", "ANON_A", "limit", "hook", "pcp", "mask", "bits"
            ]
        );
        assert_eq!(names.functions, ["with_cb", "run", "say", "done"]);
    }

    #[test]
    fn skips_initializers_macro_calls_and_keywords() {
        let mut names = HeaderNames::default();
        names.scan("enum e { E_A = max(LIMIT_A, LIMIT_B), E_B };\nvoid (*get_cb(void))(int);\nmodule_param(x, int, 0644);\nextern int (*table[4])(void);\n");
        assert_eq!(names.types, ["e"]);
        assert_eq!(names.vars, ["E_A", "E_B"]);
        assert_eq!(names.functions, ["get_cb"]);
    }

    #[test]
    fn scan_dir_reads_matched_headers_and_reports_unreadable_ones() {
        let dir = std::env::temp_dir().join(format!("lunar-bindgen-names-{}", std::process::id()));
        fs::create_dir_all(dir.join("ffi/sub")).unwrap();
        fs::write(dir.join("ffi/b.h"), "struct b { int x; };\n").unwrap();
        fs::write(
            dir.join("ffi/a.h"),
            "struct a { int x; };\nint run(void);\n",
        )
        .unwrap();
        fs::write(dir.join("ffi/sub/c.h"), "struct c { int x; };\n").unwrap();
        fs::write(dir.join("ffi/a.c"), "struct x { int x; };\n").unwrap();
        let mut names = HeaderNames::default();
        let patterns = ["ffi/*.h".to_string(), "inc/*.h".to_string()];
        assert_eq!(
            names.scan_dir(&dir, &patterns),
            Ok(vec!["inc/*.h".to_string()])
        );
        assert_eq!(names.types, ["a", "b"]);
        assert_eq!(names.functions, ["run"]);
        fs::write(dir.join("ffi/b.h"), [0xff, 0xfe]).unwrap();
        let err = HeaderNames::default()
            .scan_dir(&dir, &patterns)
            .unwrap_err();
        assert!(
            err.contains("cannot read the allowlist header ffi/b.h"),
            "{err}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn globs_stay_within_a_segment() {
        assert!(path_glob("ffi/*.h", "ffi/walt.h"));
        assert!(!path_glob("ffi/*.h", "ffi/sub/walt.h"));
        assert!(path_glob(
            "include/linux/sched/walt.h",
            "include/linux/sched/walt.h"
        ));
        assert!(!path_glob("*.h", "ffi/walt.h"));
    }
}
