// SPDX-License-Identifier: Apache-2.0
//! A reader for the literal assignments of a Bazel `.bzl` file.
//!
//! Only top-level `NAME = <literal>` statements whose name is asked for are
//! parsed; every other top-level statement (`load(...)`, `def` with its
//! indented body, other assignments) is skipped without being read. A
//! literal is a string (adjacent strings are joined), a list, a dict, `True`
//! or `False` (also as dict keys), with comments, trailing commas and any
//! indentation. Anything else in the value of an asked-for name (a variable,
//! a call, `+`, a comprehension) is an error with its line, and so is an
//! asked-for name that is missing or assigned twice. Nothing is evaluated.

use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Bool(bool),
    List(Vec<Value>),
    /// In source order.
    Dict(Vec<(Value, Value)>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(Value, Value)]> {
        match self {
            Value::Dict(items) => Some(items),
            _ => None,
        }
    }

    /// The value of the last entry whose key equals `key` (like a Python
    /// dict literal with a repeated key).
    pub fn get(&self, key: &Value) -> Option<&Value> {
        self.as_dict()?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn get_str(&self, key: &str) -> Option<&Value> {
        self.get(&Value::Str(key.to_string()))
    }

    /// The items of a list of strings.
    pub fn strings(&self) -> Option<Vec<String>> {
        self.as_list()?
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BzlError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for BzlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for BzlError {}

struct Parser<'a> {
    text: &'a [u8],
    pos: usize,
    /// Brackets open around the current position; newlines end a value
    /// only at depth 0.
    depth: usize,
}

impl Parser<'_> {
    fn line(&self) -> usize {
        1 + self.text[..self.pos.min(self.text.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T, BzlError> {
        Err(BzlError {
            line: self.line(),
            message: message.into(),
        })
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    /// Skips blanks and comments; newlines too inside brackets.
    fn skip(&mut self) {
        while let Some(c) = self.peek() {
            match c {
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'\n' if self.depth > 0 => self.pos += 1,
                b'\\' if self.text.get(self.pos + 1) == Some(&b'\n') => self.pos += 2,
                b'#' => {
                    while self.peek().is_some_and(|c| c != b'\n') {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn word(&mut self) -> &str {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            self.pos += 1;
        }
        std::str::from_utf8(&self.text[start..self.pos]).unwrap_or("")
    }

    fn string(&mut self) -> Result<String, BzlError> {
        let quote = self.text[self.pos];
        if self.text[self.pos..].starts_with(&[quote, quote, quote]) {
            return self.error("triple-quoted strings are not supported");
        }
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None | Some(b'\n') => return self.error("unterminated string"),
                Some(c) if c == quote => {
                    self.pos += 1;
                    break;
                }
                Some(b'\\') => {
                    let escaped = self.text.get(self.pos + 1).copied();
                    let c = match escaped {
                        Some(b'n') => b'\n',
                        Some(b't') => b'\t',
                        Some(b'\\') => b'\\',
                        Some(b'\'') => b'\'',
                        Some(b'"') => b'"',
                        _ => return self.error("unsupported escape in a string"),
                    };
                    out.push(c);
                    self.pos += 2;
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
        String::from_utf8(out).or_else(|_| self.error("string is not valid UTF-8"))
    }

    fn value(&mut self) -> Result<Value, BzlError> {
        self.skip();
        let Some(c) = self.peek() else {
            return self.error("expected a literal, found the end of the file");
        };
        let value = match c {
            b'"' | b'\'' => {
                let mut joined = self.string()?;
                loop {
                    self.skip();
                    match self.peek() {
                        Some(b'"' | b'\'') => joined.push_str(&self.string()?),
                        _ => break,
                    }
                }
                Value::Str(joined)
            }
            b'[' => {
                self.pos += 1;
                self.depth += 1;
                let mut items = Vec::new();
                loop {
                    self.skip();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        break;
                    }
                    items.push(self.value()?);
                    self.skip();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {}
                        _ => return self.not_literal("in a list"),
                    }
                }
                self.depth -= 1;
                Value::List(items)
            }
            b'{' => {
                self.pos += 1;
                self.depth += 1;
                let mut items = Vec::new();
                loop {
                    self.skip();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        break;
                    }
                    let key_line = self.line();
                    let key = self.value()?;
                    if items.iter().any(|(k, _): &(Value, Value)| k == &key) {
                        return Err(BzlError {
                            line: key_line,
                            message: format!(
                                "duplicate dict key {}",
                                match &key {
                                    Value::Str(text) => format!("{text:?}"),
                                    Value::Bool(true) => "True".to_string(),
                                    Value::Bool(false) => "False".to_string(),
                                    other => format!("{other:?}"),
                                }
                            ),
                        });
                    }
                    self.skip();
                    if self.peek() != Some(b':') {
                        return self.not_literal("in a dict (expected ':')");
                    }
                    self.pos += 1;
                    let value = self.value()?;
                    items.push((key, value));
                    self.skip();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {}
                        _ => return self.not_literal("in a dict"),
                    }
                }
                self.depth -= 1;
                Value::Dict(items)
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = self.pos;
                match self.word() {
                    "True" => Value::Bool(true),
                    "False" => Value::Bool(false),
                    other => {
                        let other = other.to_string();
                        self.pos = start;
                        return self.error(format!(
                            "{other} is not a literal (only strings, lists, dicts, True and False are read)"
                        ));
                    }
                }
            }
            _ => return self.not_literal(""),
        };
        self.skip();
        if self.peek() == Some(b'(') {
            return self.error("a call is not a literal");
        }
        Ok(value)
    }

    fn not_literal<T>(&self, context: &str) -> Result<T, BzlError> {
        let found = self.peek().map_or_else(
            || "the end of the file".to_string(),
            |c| format!("{:?}", c as char),
        );
        let context = if context.is_empty() {
            String::new()
        } else {
            format!(" {context}")
        };
        self.error(format!(
            "unexpected {found}{context}: only literals are read (no variables, calls, operators or comprehensions)"
        ))
    }
}

/// Parses the top-level assignments of `names` out of `text`.
pub fn parse(text: &str, names: &[&str]) -> Result<BTreeMap<String, Value>, BzlError> {
    let mut found: BTreeMap<String, (usize, Value)> = BTreeMap::new();
    let bytes = text.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let line_end = text[pos..].find('\n').map_or(bytes.len(), |i| pos + i);
        let line = &text[pos..line_end];
        let name_len = line
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        let name = &line[..name_len];
        let rest = line[name_len..].trim_start_matches([' ', '\t']);
        if name_len > 0 && names.contains(&name) && rest.starts_with('=') && !rest.starts_with("==")
        {
            let mut parser = Parser {
                text: bytes,
                pos: pos + (line.len() - rest.len()) + 1,
                depth: 0,
            };
            let start_line = parser.line();
            let value = parser.value()?;
            parser.skip();
            match parser.peek() {
                None | Some(b'\n') => {}
                Some(_) => return parser.not_literal(&format!("after the value of {name}")),
            }
            if let Some((first, _)) = found.get(name) {
                return Err(BzlError {
                    line: start_line,
                    message: format!("{name} is assigned twice (first on line {first})"),
                });
            }
            found.insert(name.to_string(), (start_line, value));
            pos = parser.pos;
        } else if name_len > 0 && names.contains(&name) {
            // `+=`, `[...] =`, `.extend(` and the like change the value
            // after its assignment; reading only the assignment would miss
            // that, so they are refused.
            return Err(BzlError {
                line: text[..pos].matches('\n').count() + 1,
                message: format!(
                    "{name} is used in a top-level statement other than `{name} = <literal>`"
                ),
            });
        } else {
            pos = line_end;
        }
        pos += 1;
    }
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| !found.contains_key(*n))
        .collect();
    if !missing.is_empty() {
        return Err(BzlError {
            line: 0,
            message: format!("no top-level assignment of {}", missing.join(", ")),
        });
    }
    Ok(found.into_iter().map(|(k, (_, v))| (k, v)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"load("//build/kernel/kleaf:kernel.bzl", "ddk_module")

_map = {
    "pineapple": [
	"kiwi-v2",   # tab indent
        'peach',
    ],
}

_srcs = [
    "a.c",
    "b" ".c",
    # "c.c",
    "d.h",
]

_cond = {
    "CONFIG_X": {
        True: ["x.c"],
        False: ["y.c",],
    },
}

_unused = [x for x in range(3)]

def _f(a):
    _srcs = a + ["z.c"]
    return _srcs
"#;

    #[test]
    fn reads_literals_and_skips_everything_else() {
        let got = parse(SAMPLE, &["_map", "_srcs", "_cond"]).unwrap();
        assert_eq!(
            got["_map"].get_str("pineapple").unwrap().strings().unwrap(),
            ["kiwi-v2", "peach"]
        );
        assert_eq!(got["_srcs"].strings().unwrap(), ["a.c", "b.c", "d.h"]);
        let x = got["_cond"].get_str("CONFIG_X").unwrap();
        assert_eq!(
            x.get(&Value::Bool(true)).unwrap().strings().unwrap(),
            ["x.c"]
        );
        assert_eq!(
            x.get(&Value::Bool(false)).unwrap().strings().unwrap(),
            ["y.c"]
        );
    }

    #[test]
    fn rejects_values_that_are_not_literals() {
        for (text, expected) in [
            ("_a = [\"x\"] + _b\n", "line 1: unexpected '+'"),
            (
                "_a = [\n  \"x\",\n  _b,\n]\n",
                "line 3: _b is not a literal",
            ),
            ("_a = {\"k\": get(\"v\")}\n", "line 1: get is not a literal"),
            ("_a = [x for x in y]\n", "line 1: x is not a literal"),
            ("_a = (\"x\")\n", "line 1: unexpected '('"),
            ("_a = select({})\n", "line 1: select is not a literal"),
            ("_a = [\"x\"]\n_a = []\n", "line 2: _a is assigned twice"),
            ("_b = []\n", "no top-level assignment of _a"),
            ("_a = [\"x\"\n", "unexpected the end of the file"),
            (
                "_a = {\"k\": [], \"j\": [],\n \"k\": []}\n",
                "line 2: duplicate dict key \"k\"",
            ),
            (
                "_a = {\"k\": {True: [], True: []}}\n",
                "line 1: duplicate dict key True",
            ),
            (
                "_a = []\n_a += [\"x\"]\n",
                "line 2: _a is used in a top-level statement other than",
            ),
            (
                "_a = {}\n_a[\"k\"] = []\n",
                "line 2: _a is used in a top-level statement other than",
            ),
            (
                "_a = []\n_a.extend([\"x\"])\n",
                "line 2: _a is used in a top-level statement other than",
            ),
        ] {
            let err = parse(text, &["_a"]).unwrap_err().to_string();
            assert!(err.contains(expected), "{text:?}: {err}");
        }
    }

    #[test]
    fn indented_assignments_are_not_top_level() {
        let text = "def f():\n    _a = g()\n_a = [\"ok\"]\n";
        assert_eq!(
            parse(text, &["_a"]).unwrap()["_a"].strings().unwrap(),
            ["ok"]
        );
    }

    /// Set LUNAR_TEST_BZL to a real bzl file (e.g. qcacld-3.0's
    /// wlan_qcacld3_modules.bzl) to check that its eight names parse.
    #[test]
    fn real_file_from_the_environment() {
        let Ok(path) = std::env::var("LUNAR_TEST_BZL") else {
            return;
        };
        let text = std::fs::read_to_string(path).unwrap();
        let got = parse(&text, crate::build::modgroup::CLD_BZL_NAMES).unwrap();
        assert_eq!(got.len(), 8);
    }
}
