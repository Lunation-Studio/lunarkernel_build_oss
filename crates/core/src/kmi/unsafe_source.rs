// SPDX-License-Identifier: Apache-2.0
//! What lunar itself reads of the Rust sources of vendor features: the source tokens the
//! export derivation shares ([`tokens`]), the listing of a
//! feature's Rust sources and its FFI boundaries, and the problems of `unsafe` budget
//! entries.
//!
//! A feature's budget is a `budget` entry with `check = "unsafe"` in its vendor's `allow/`
//! ([`crate::allow`]). Its `items` map Rust sources, relative to the feature directory, to
//! their counts. A file that is not listed has budget 0, and a feature without an entry has
//! budget 0 in every file. A feature with an FFI boundary, an `ffi/` directory that holds a
//! `mod.rs` at any depth ([`ffi_dirs`]), lists every file in its boundaries, those that count 0
//! included, and has no unsafe anywhere else. The counts come from the Rust runtime's plugin
//! and are judged in [`super::scan`].

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::allow::Entry;
use crate::build::manifest::{
    BuildSpec,
    objects::{bindgen_dir, bindings_headers, ffi_dir_of, ffi_dirs, ffi_problem},
};
use crate::build::problem::{Problem, codes};
use crate::infra::error::{ErrorDetails, ErrorExt};

/// Tokenize identifiers, punctuation and opaque literals, discarding comments.
/// Keeping punctuation makes attributes independent of whitespace and comments.
pub(crate) fn tokens(source: &str) -> Vec<(String, usize)> {
    token_spans(source)
        .into_iter()
        .map(|(span, line)| (source[span].to_string(), line))
        .collect()
}

/// [`tokens`] as byte ranges of `source`, each with its line.
fn token_spans(source: &str) -> Vec<(std::ops::Range<usize>, usize)> {
    let b = source.as_bytes();
    let mut result = Vec::new();
    let (mut i, mut line) = (0, 1);
    while i < b.len() {
        if b[i] == b'\n' {
            line += 1;
            i += 1;
        } else if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth != 0 {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    line += usize::from(b[i] == b'\n');
                    i += 1;
                }
            }
        } else {
            let literal_start = i;
            let literal_line = line;
            // Raw strings (r, br and cr), including arbitrary hash delimiters.
            let raw = if b[i] == b'r' {
                Some(i + 1)
            } else if matches!(b[i], b'b' | b'c') && b.get(i + 1) == Some(&b'r') {
                Some(i + 2)
            } else {
                None
            };
            if let Some(start) = raw {
                let mut quote = start;
                while b.get(quote) == Some(&b'#') {
                    quote += 1;
                }
                if b.get(quote) == Some(&b'"') {
                    let hashes = quote - start;
                    i = quote + 1;
                    while i < b.len() {
                        if b[i] == b'"'
                            && b.get(i + 1..i + 1 + hashes)
                                .is_some_and(|tail| tail.iter().all(|c| *c == b'#'))
                        {
                            i += hashes + 1;
                            break;
                        }
                        line += usize::from(b[i] == b'\n');
                        i += 1;
                    }
                    result.push((literal_start..i, literal_line));
                    continue;
                }
            }
            let quote = if matches!(b[i], b'b' | b'c') && matches!(b.get(i + 1), Some(b'"' | b'\''))
            {
                i + 1
            } else {
                i
            };
            let character = b[quote] == b'\''
                && (b.get(quote + 1) == Some(&b'\\')
                    || source[quote + 1..]
                        .chars()
                        .next()
                        .is_some_and(|c| b.get(quote + 1 + c.len_utf8()) == Some(&b'\'')));
            if b[quote] == b'"' || character {
                let delimiter = b[quote];
                i = quote + 1;
                while i < b.len() {
                    line += usize::from(b[i] == b'\n');
                    if b[i] == b'\\' {
                        line += usize::from(b.get(i + 1) == Some(&b'\n'));
                        i = (i + 2).min(b.len());
                    } else if b[i] == delimiter {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                result.push((literal_start..i, literal_line));
            } else if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] >= 128 {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 128) {
                    i += 1;
                }
                result.push((start..i, line));
            } else {
                if !b[i].is_ascii_whitespace() {
                    result.push((i..i + 1, line));
                }
                i += 1;
            }
        }
    }
    result
}

pub(crate) fn sources(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_symlink() {
            bail!(
                "unsafe source scan does not support symlinks: {}",
                path.display()
            );
        } else if entry.file_type()?.is_dir() {
            sources(&path, found)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
    Ok(())
}

/// The `.h` files below `dir`, relative to the feature directory `root`.
fn c_headers(root: &Path, dir: &Path, found: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            c_headers(root, &path, found)?;
        } else if path.extension().is_some_and(|ext| ext == "h")
            && let Some(relative) = path.strip_prefix(root).ok().and_then(Path::to_str)
        {
            found.push(relative.to_string());
        }
    }
    Ok(())
}

/// The Rust FFI boundaries of a feature: its `ffi/` directories that hold a `mod.rs`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Boundaries {
    /// The boundaries, relative to the feature directory ([`ffi_dirs`]).
    pub(crate) dirs: Vec<String>,
    /// With `rust.bindgen`, the boundary whose `mod.rs` and other files may
    /// include the generated `ffi_bindings.rs` ([`bindgen_dir`]).
    pub(crate) bindgen: Option<String>,
}

impl Boundaries {
    /// Whether the feature has an FFI boundary.
    pub(crate) fn ffi(&self) -> bool {
        !self.dirs.is_empty()
    }

    /// The boundary that holds `relative`, a path relative to the feature directory.
    pub(crate) fn dir_of(&self, relative: &str) -> Option<&str> {
        ffi_dir_of(&self.dirs, relative)
    }
}

/// The FFI boundaries of the feature in `dir`; `Err` holds the problem with them, which the
/// manifest check of `lunar vendor check` reports in the same words.
pub(crate) fn boundaries(dir: &Path) -> Result<std::result::Result<Boundaries, String>> {
    let mut files = Vec::new();
    if let Err(err) = sources(dir, &mut files) {
        return Ok(Err(format!("{err:#}")));
    }
    let relative: Vec<String> = files
        .iter()
        .filter_map(|path| path.strip_prefix(dir).ok()?.to_str().map(str::to_string))
        .collect();
    let dirs = ffi_dirs(relative.iter().map(String::as_str));
    let build = dir.join("build.toml");
    let header = if build.is_file() {
        let text =
            fs::read_to_string(&build).with_context(|| format!("read {}", build.display()))?;
        // The manifest check reports the same parse error as E-PARSE.
        let spec = BuildSpec::parse(&text).map_err(|(error, _)| {
            anyhow::anyhow!("{}: {error}", build.display()).coded(ErrorDetails::new(codes::E_PARSE))
        })?;
        spec.rust
            .and_then(|rust| rust.bindgen)
            .map(|bindgen| bindgen.header)
            .filter(|header| !header.is_empty())
    } else {
        None
    };
    // The derived input, as the manifest check derives it; it reports a written one that
    // differs. The scan collects Rust files only, so the headers are listed here.
    let mut headers = Vec::new();
    if let Err(err) = c_headers(dir, dir, &mut headers) {
        return Ok(Err(format!("{err:#}")));
    }
    let header = match bindings_headers(headers.iter().map(String::as_str)).as_slice() {
        [derived] => Some((*derived).to_string()),
        _ => header,
    };
    if let Some(problem) = ffi_problem(
        &dirs,
        header.as_deref(),
        relative.iter().map(String::as_str),
    ) {
        return Ok(Err(problem));
    }
    let bindgen = header
        .and_then(|header| bindgen_dir(&dirs, &header))
        .map(str::to_string);
    Ok(Ok(Boundaries { dirs, bindgen }))
}

/// What the message of a count that differs from its budget says to do.
pub const BLESS_HINT: &str = "run \"lunar vendor bless\" and review the diff";
/// The problems of what the `unsafe` entry `entry` lists for the feature in `dir`, beyond
/// its format: files that do not exist (`W-ALLOW-UNUSED`), files it cannot budget,
/// budgets of 0 that say nothing and reasons left out for a feature without an FFI boundary
/// (`E-ALLOW-SCHEMA`). `Err` when the feature's `build.toml` cannot be read; the problems
/// of its boundaries are the scan's.
pub fn entry_problems(entry: &Entry, dir: &Path) -> Result<Vec<Problem>> {
    let found = boundaries(dir)?.unwrap_or_default();
    let mut problems = Vec::new();
    let mut problem = |code, message: String| {
        problems
            .push(Problem::new(code, Some(&entry.scope), &entry.file, message).at_line(entry.line));
    };
    let label = entry.label();
    if entry.standard_reasons.any() && !found.ffi() {
        problem(
            codes::E_ALLOW_SCHEMA,
            format!(
                "{label}: leaves reason or permanent_reason out, which only a feature with an FFI boundary (an ffi/ directory that holds a mod.rs) may (the standard sentences speak of its ffi/ files); write why the feature needs unsafe code"
            ),
        );
    }
    for (key, value) in &entry.items {
        let in_ffi = found.dir_of(key).is_some();
        if !key.ends_with(".rs") {
            problem(
                codes::E_ALLOW_SCHEMA,
                format!("{label}: items key {key} is not a Rust source (.rs)"),
            );
        } else if !dir.join(key).is_file() {
            problem(
                codes::W_ALLOW_UNUSED,
                format!("{label}: items key {key} matches no file of the feature; remove it"),
            );
        } else if found.ffi() && !in_ffi {
            problem(
                codes::E_ALLOW_SCHEMA,
                format!(
                    "{label}: {key} is outside the FFI boundaries ({}); a feature with an FFI boundary has no unsafe outside it, so its budget lists only files in its ffi/ directories",
                    found
                        .dirs
                        .iter()
                        .map(|dir| format!("{dir}/"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        } else if !found.ffi() && *value == 0 {
            problem(
                codes::E_ALLOW_SCHEMA,
                format!(
                    "{label}: {key} = 0 is the budget of every file that is not listed; remove it"
                ),
            );
        }
    }
    Ok(problems)
}

/// Whether the budget `entry` of the feature in `dir` may apply: [`entry_problems`] finds no
/// error-class problem in it (reasons left out without an FFI boundary, an items key
/// the schema rejects); an unused items key, a lint, does not keep it from applying. A
/// feature whose build.toml cannot be read is reported by its scan.
pub fn eligible(entry: &Entry, dir: &Path) -> bool {
    entry_problems(entry, dir).is_ok_and(|problems| {
        !problems.iter().any(|p| {
            crate::build::problem::class_of(p.code) == Some(crate::build::problem::Class::Error)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::allow::{self, Expiry, Kind, UNSAFE};
    use crate::build::problem::codes;

    const FFI_ROOT: &str = "ffi/mod.rs";

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-unsafe-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ffi_fixture(name: &str) -> PathBuf {
        let dir = temp(name);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::write(dir.join("main.rs"), "#![deny(unsafe_code)]\nmod ffi;\n").unwrap();
        fs::write(dir.join(FFI_ROOT), "#![allow(unsafe_code)]\n").unwrap();
        dir
    }

    /// The `unsafe` budget entry of `feature` with `items`.
    fn budget(feature: &str, items: &[(&str, u64)]) -> Entry {
        Entry {
            kind: Kind::Budget,
            check: UNSAFE.to_string(),
            scope: feature.to_string(),
            item: None,
            reason: "test fixture".to_string(),
            expires: Expiry::Never,
            permanent_reason: Some("test fixture".to_string()),
            reviewed: None,
            value: None,
            items: items
                .iter()
                .map(|(name, count)| (name.to_string(), *count))
                .collect(),
            pins: None,
            vendor: Some("lunar".to_string()),
            file: "allow/unsafe.toml".to_string(),
            line: Some(3),
            standard_reasons: Default::default(),
        }
    }

    #[test]
    fn reasons_may_be_left_out_for_a_feature_with_an_ffi_boundary_only() {
        let today = "2026-12-04".parse().unwrap();
        let text = "budget = [\n  {\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {\n      \"ffi/mod.rs\" = 1,\n    },\n    reviewed = \"2026-12-04\",\n    scope = \"test/ffi\",\n  },\n]\n";
        let (entries, problems) = allow::parse(
            text,
            "allow/unsafe.toml",
            Some("lunar"),
            allow::ProviderScope::Is("rust/lunar"),
            today,
        );
        assert!(problems.is_empty(), "{problems:?}");
        let entry = &entries[0];
        assert!(entry.standard_reasons.reason && entry.standard_reasons.permanent_reason);
        assert_eq!(entry.reason, allow::FFI_REASON);
        assert_eq!(
            entry.permanent_reason.as_deref(),
            Some(allow::FFI_PERMANENT_REASON)
        );
        let dir = ffi_fixture("standard-reasons");
        assert!(entry_problems(entry, &dir).unwrap().is_empty());
        // Without an FFI boundary the standard sentences are not true.
        fs::rename(dir.join(FFI_ROOT), dir.join("ffi/f.rs")).unwrap();
        let problems = entry_problems(entry, &dir).unwrap();
        assert!(
            problems.iter().any(|p| p.code == codes::E_ALLOW_SCHEMA
                && p.message.contains("leaves reason or permanent_reason out")),
            "{problems:?}"
        );
        // A dated entry has no permanent_reason to leave out; another check none at all.
        let dated = text
            .replace("\"never\"", "\"2027-01-01\"")
            .replace("    reviewed = \"2026-12-04\",\n", "");
        let (entries, problems) = allow::parse(
            &dated,
            "allow/unsafe.toml",
            Some("lunar"),
            allow::ProviderScope::Is("rust/lunar"),
            today,
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(entries[0].permanent_reason, None);
        let other = text.replace("\"unsafe\"", "\"raw-outside-ffi\"");
        let (_, problems) = allow::parse(
            &other,
            "allow/kernel-imports.toml",
            Some("lunar"),
            allow::ProviderScope::Is("rust/lunar"),
            today,
        );
        assert!(
            problems
                .iter()
                .any(|p| p.message.contains("missing field `reason`")),
            "{problems:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entries_list_only_files_they_can_budget() {
        let dir = ffi_fixture("entry-items");
        let codes_of = |dir: &Path, items: &[(&str, u64)]| -> Vec<&'static str> {
            entry_problems(&budget("test/x", items), dir)
                .unwrap()
                .iter()
                .map(|p| p.code)
                .collect()
        };
        assert!(codes_of(&dir, &[(FFI_ROOT, 0)]).is_empty());
        // A feature with an FFI boundary has no budget outside it.
        assert_eq!(
            codes_of(&dir, &[(FFI_ROOT, 1), ("main.rs", 0)]),
            [codes::E_ALLOW_SCHEMA]
        );
        assert_eq!(
            codes_of(&dir, &[("build.toml", 1)]),
            [codes::E_ALLOW_SCHEMA]
        );
        assert_eq!(
            codes_of(&dir, &[("ffi/gone.rs", 1)]),
            [codes::W_ALLOW_UNUSED]
        );
        // Without an FFI boundary a listed 0 is the default and says nothing.
        fs::remove_dir_all(dir.join("ffi")).unwrap();
        assert_eq!(codes_of(&dir, &[("main.rs", 0)]), [codes::E_ALLOW_SCHEMA]);
        assert!(codes_of(&dir, &[("main.rs", 1)]).is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
}
