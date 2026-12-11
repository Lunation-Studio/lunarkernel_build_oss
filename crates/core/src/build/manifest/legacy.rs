// SPDX-License-Identifier: Apache-2.0
//! The legacy export list of `rust/lunar` as the sources write it.
//!
//! Built-in code may bind an `EXPORT_SYMBOL` export of a module through
//! `lunar_symbol_get_legacy()` only when a built-in object lists the name
//! and the module with `LUNAR_SYMBOL_GET_ALLOW(sym, "module")`, directly or
//! through `LUNAR_LATE_SYMBOL_LEGACY(var, sym, "module")`. Every listing is a
//! reviewed exception, so the feature declares each one in `[abi]
//! legacy_symbol_get` and the check compares both ways; the build compares
//! the declarations with the list linked into vmlinux. The list's section and
//! its local symbols are written only by `rust/lunar`'s header and patches,
//! so no source can add an entry that bypasses the macro.

use std::collections::BTreeMap;

/// The listing macro of `<lunar/symbol_get.h>`: symbol, then module.
pub const ALLOW_MACRO: &str = "LUNAR_SYMBOL_GET_ALLOW";
/// The late slot of `<lunar/late_symbol.h>` that lists its symbol: variable,
/// symbol, module.
pub const LATE_MACRO: &str = "LUNAR_LATE_SYMBOL_LEGACY";
/// Names only the owner writes: the section and the prefix of its entries.
pub const RESERVED: [&str; 2] = [".lunar_symbol_get_allow", "__lunar_symbol_get_allow"];
/// The owner's header that defines the list (feature-relative).
pub const OWNER_HEADER: &str = "include/symbol_get.h";
/// The file name ending of the owner's kernel patches that add the lookup.
pub const OWNER_PATCH_SUFFIX: &str =
    "-module-look-up-listed-legacy-exports-for-built-in-code.patch";

/// One listing found in a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// 1-based line of the macro name.
    pub line: usize,
    /// `<module>:<symbol>`, or why the arguments cannot be read.
    pub entry: Result<String, String>,
}

/// Whether `entry` is `<module>:<symbol>` with a module name of
/// `[A-Za-z0-9_-]` and a C identifier as the symbol.
pub fn is_entry(entry: &str) -> bool {
    let Some((module, symbol)) = entry.split_once(':') else {
        return false;
    };
    !module.is_empty()
        && module
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && is_c_identifier(symbol)
}

fn is_c_identifier(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `path` (feature-relative) of feature `id` may write the
/// reserved names: a file of the Rust runtime's provider `provider`
/// (`None`: no runtime, no owner).
pub fn is_owner_file(provider: Option<&str>, id: &str, path: &str) -> bool {
    provider == Some(id)
        && (path == OWNER_HEADER
            || (path.starts_with("patches/") && path.ends_with(OWNER_PATCH_SUFFIX)))
}

/// `text` with C and Rust comments replaced by spaces, byte for byte, so
/// offsets and lines stay; string and character literals are kept.
pub fn blank_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = text[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |e| i + 2 + e + 2);
                for b in &mut out[i..end] {
                    if *b != b'\n' {
                        *b = b' ';
                    }
                }
                i = end;
            }
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    // Only ASCII bytes were replaced by ASCII spaces, or whole multi-byte
    // characters inside comments byte by byte, so the result is UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

/// The reserved names in `code` (comments already blanked, or a patch), by
/// line.
pub fn reserved_names(code: &str) -> Vec<(usize, &'static str)> {
    let mut found = Vec::new();
    for (index, line) in code.lines().enumerate() {
        for name in RESERVED {
            if line.contains(name) {
                found.push((index + 1, name));
            }
        }
    }
    found
}

/// The byte ranges of the preprocessor directives of `code`, continuation
/// lines included.
fn directives(code: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut offset = 0;
    let mut open: Option<usize> = None;
    for line in code.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let body = line.trim_end_matches(['\n', '\r']);
        let begins = open.is_some() || body.trim_start().starts_with('#');
        if !begins {
            continue;
        }
        let from = open.unwrap_or(start);
        if body.trim_end().ends_with('\\') {
            open = Some(from);
        } else {
            open = None;
            ranges.push((from, offset));
        }
    }
    if let Some(from) = open {
        ranges.push((from, code.len()));
    }
    ranges
}

/// `#define NAME "literal"` lines of `code`: name to the literal's value.
fn string_defines(code: &str, ranges: &[(usize, usize)]) -> BTreeMap<String, String> {
    let mut defines = BTreeMap::new();
    for &(from, to) in ranges {
        let text = code[from..to].replace("\\\n", " ");
        let Some(rest) = text.trim_start().strip_prefix('#') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix("define") else {
            continue;
        };
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        let rest = rest.trim_start();
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        // A function-like macro is not a string.
        if name.is_empty() || rest[name.len()..].starts_with('(') {
            continue;
        }
        if let Some(value) = string_literals(&rest[name.len()..]) {
            defines.insert(name, value);
        }
    }
    defines
}

/// The value of `text` when it is one or more adjacent plain string
/// literals (no escapes), otherwise `None`.
fn string_literals(text: &str) -> Option<String> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut value = String::new();
    while !rest.is_empty() {
        let inner = rest.strip_prefix('"')?;
        let end = inner.find('"')?;
        if inner[..end].contains('\\') {
            return None;
        }
        value.push_str(&inner[..end]);
        rest = inner[end + 1..].trim_start();
    }
    Some(value)
}

/// The arguments of the macro call whose `(` is at `open`, split at
/// top-level commas and trimmed; `None` without a closing parenthesis.
fn arguments(code: &str, open: usize) -> Option<Vec<String>> {
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    let mut args = Vec::new();
    let mut start = open + 1;
    let mut i = open + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' if depth == 0 => {
                args.push(code[start..i].trim().to_string());
                return Some(args);
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                args.push(code[start..i].trim().to_string());
                start = i + 1;
            }
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The listings of a C source or header: every call of [`ALLOW_MACRO`] or
/// [`LATE_MACRO`] outside comments and preprocessor directives (so the
/// macros' own definitions do not count). The module argument is a string
/// literal or a macro that a `#define` of the same file sets to one.
pub fn listings(text: &str) -> Vec<Listing> {
    let code = blank_comments(text);
    let ranges = directives(&code);
    let defines = string_defines(&code, &ranges);
    let in_directive = |offset: usize| {
        ranges
            .iter()
            .any(|&(from, to)| from <= offset && offset < to)
    };
    let bytes = code.as_bytes();
    let mut found = Vec::new();
    for (macro_name, symbol_arg) in [(ALLOW_MACRO, 0), (LATE_MACRO, 1)] {
        let mut from = 0;
        while let Some(pos) = code[from..].find(macro_name) {
            let offset = from + pos;
            from = offset + macro_name.len();
            let before = offset.checked_sub(1).map(|p| bytes[p]);
            let after = bytes.get(from).copied();
            let word = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
            if word(before) || word(after) || in_directive(offset) {
                continue;
            }
            let rest = &code[from..];
            let trimmed = rest.trim_start();
            if !trimmed.starts_with('(') {
                continue;
            }
            let open = from + (rest.len() - trimmed.len());
            let line = crate::build::problem::line_of(&code, offset);
            let entry = match arguments(&code, open) {
                None => Err(format!("{macro_name}( has no closing parenthesis")),
                Some(args) if args.len() != symbol_arg + 2 => Err(format!(
                    "{macro_name} takes {} arguments, found {}",
                    symbol_arg + 2,
                    args.len()
                )),
                Some(args) => {
                    let symbol = &args[symbol_arg];
                    let module = &args[symbol_arg + 1];
                    let module = string_literals(module).or_else(|| defines.get(module).cloned());
                    match module {
                        _ if !is_c_identifier(symbol) => Err(format!(
                            "the symbol of {macro_name} is {symbol:?}, not an identifier"
                        )),
                        None => Err(format!(
                            "the module of {macro_name} for {symbol} is neither a string literal nor a macro this file defines as one"
                        )),
                        Some(module) => Ok(format!("{module}:{symbol}")),
                    }
                }
            };
            found.push(Listing { line, entry });
        }
    }
    found.sort_by_key(|l| l.line);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_resolve_literals_and_string_macros() {
        let text = "\
// LUNAR_SYMBOL_GET_ALLOW(in_comment, \"x\");
#define PROVIDER \"panel_event_notifier\"
#define LUNAR_SYMBOL_GET_ALLOW(sym, mod) \\
\tstatic int x_##sym; LUNAR_SYMBOL_GET_ALLOW(sym, mod)
static LUNAR_LATE_SYMBOL_LEGACY(slot, panel_register,
\t\t\t\tPROVIDER);
LUNAR_SYMBOL_GET_ALLOW(of_find, \"lunar_test_\" \"none\");
LUNAR_SYMBOL_GET_ALLOW(bad, other_macro);
LUNAR_SYMBOL_GET_ALLOW(\"quoted\", \"m\");
MY_LUNAR_SYMBOL_GET_ALLOW(prefixed, \"m\");
LUNAR_SYMBOL_GET_ALLOW(one);
";
        let found = listings(text);
        let entries: Vec<_> = found.iter().map(|l| (l.line, l.entry.clone())).collect();
        assert_eq!(
            entries[0],
            (5, Ok("panel_event_notifier:panel_register".into()))
        );
        assert_eq!(entries[1], (7, Ok("lunar_test_none:of_find".into())));
        assert!(
            entries[2]
                .1
                .as_ref()
                .unwrap_err()
                .contains("neither a string literal")
        );
        assert!(
            entries[3]
                .1
                .as_ref()
                .unwrap_err()
                .contains("not an identifier")
        );
        assert!(
            entries[4]
                .1
                .as_ref()
                .unwrap_err()
                .contains("takes 2 arguments")
        );
        assert_eq!(found.len(), 5);
    }

    #[test]
    fn reserved_names_and_entries() {
        let code = blank_comments(
            "/* .lunar_symbol_get_allow */\nstatic int a __section(\".lunar_symbol_get_allow\");\nint __lunar_symbol_get_allow_x;\n",
        );
        assert_eq!(reserved_names(&code), [(2, RESERVED[0]), (3, RESERVED[1])]);
        assert!(is_entry(
            "panel_event_notifier:panel_event_notifier_register"
        ));
        assert!(is_entry("a-b:c_1"));
        assert!(!is_entry("module"));
        assert!(!is_entry(":sym"));
        assert!(!is_entry("m:1sym"));
        assert!(!is_entry("m m:sym"));
        let provider = Some("rust/lunar");
        assert!(is_owner_file(provider, "rust/lunar", OWNER_HEADER));
        assert!(is_owner_file(
            provider,
            "rust/lunar",
            "patches/android16-6.12/0002-module-look-up-listed-legacy-exports-for-built-in-code.patch"
        ));
        assert!(!is_owner_file(
            provider,
            "rust/lunar",
            "include/late_symbol.h"
        ));
        assert!(!is_owner_file(provider, "core/x", OWNER_HEADER));
        // The provider owns the list, whatever its ID; without one nobody does.
        assert!(is_owner_file(Some("core/rt"), "core/rt", OWNER_HEADER));
        assert!(!is_owner_file(None, "rust/lunar", OWNER_HEADER));
    }
}
