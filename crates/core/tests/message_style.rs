// SPDX-License-Identifier: Apache-2.0
//! Hints, why texts and error messages start in lower case and end without a period, as
//! rustc and cargo write theirs. Checks the first literal of each call that sets one.

use std::fs;
use std::path::{Path, PathBuf};

const CALLS: [&str; 6] = [
    ".hint(",
    ".with_hint(",
    ".why(",
    ".with_why(",
    "bail!(",
    "anyhow!(",
];

/// Names that keep their capital letter at the start of a text.
const PROPER: [&str; 9] = [
    "Rust", "Linux", "Android", "Kbuild", "Kconfig", "Python", "Clang", "Podman", "Docker",
];

fn sources(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

/// The text of the string literal at the start of `rest` (after blanks and `format!(`).
fn first_literal(rest: &str) -> Option<&str> {
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("format!(").map_or(rest, str::trim_start);
    let body = rest.strip_prefix('"')?;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some(&body[..i]),
            _ => escaped = false,
        }
    }
    None
}

fn bad_style(text: &str) -> bool {
    let word: String = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let mut chars = word.chars();
    let capitalized = chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && word.len() > 1
        && chars.all(|c| c.is_ascii_lowercase())
        && !PROPER.contains(&word.as_str())
        && !text.starts_with("Option<");
    capitalized || text.ends_with('.')
}

#[test]
fn user_facing_literal_style() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            sources(&src, &mut files);
        }
    }
    files.sort();
    let mut bad = Vec::new();
    let mut checked = 0;
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        for call in CALLS {
            for (at, _) in text.match_indices(call) {
                let Some(literal) = first_literal(&text[at + call.len()..]) else {
                    continue;
                };
                checked += 1;
                if bad_style(literal) {
                    let line = text[..at].matches('\n').count() + 1;
                    let shown = path.strip_prefix(crates).unwrap().display();
                    bad.push(format!("crates/{shown}:{line}: {literal}"));
                }
            }
        }
    }
    // The scan finds the texts at all: a broken parser checks nothing.
    assert!(checked > 500, "only {checked} texts checked");
    assert!(
        bad.is_empty(),
        "start these texts in lower case and drop the final period:\n{}",
        bad.join("\n")
    );
}

/// The checker itself: a guard that accepts everything checks nothing.
#[test]
fn the_style_check_rejects_capitals_and_periods() {
    assert!(bad_style("Cannot read the lock"));
    assert!(bad_style("cannot read the lock."));
    assert!(!bad_style("cannot read the lock"));
    assert!(!bad_style("Rust is missing"));
    assert!(!bad_style("KMI check failed"));
    assert!(!bad_style("{path} is not a file"));
    assert_eq!(
        first_literal(r#" format!("Cannot read {path}", path = p)"#),
        Some("Cannot read {path}")
    );
    assert_eq!(
        first_literal(r#""say \"no\"." , x"#),
        Some(r#"say \"no\"."#)
    );
}
