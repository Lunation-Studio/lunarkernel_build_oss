// SPDX-License-Identifier: Apache-2.0
//! The kernel types golden of a feature with `[rust.bindgen]`, `abi/kernel-types.txt`:
//! the kernel-private C types that the feature's bindgen output must define on each KMI
//! branch, one line per type as `<branch>\t<type>`, sorted by branch and then type.
//!
//! The formal bindgen command of the feature is not recursive: it generates the types of
//! this file for the branch it builds on, and those of the `allowlist_file` headers. A
//! build derives the set from the feature's Rust sources and a recursive bindgen probe
//! ([`derive`]) and compares it with the file (`E-BINDGEN`); `lunar build --bless`
//! writes the derived set back. A feature whose bindgen output needs no kernel-private
//! type has no file.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::build::manifest::objects::branch_version;

pub mod derive;
mod output;
mod probe;
mod roots;

pub use probe::PROBE_DIR;
pub(crate) use roots::{OutputUses, constant_prefix};

/// The golden, relative to the feature directory.
pub const FILE: &str = "abi/kernel-types.txt";
/// The first line of the golden, after `# `.
pub const MARKER: &str = crate::generated_marker!("run \"lunar build --bless\" to regenerate");

/// A name no C declaration has: the type allowlist of a bindgen command that must
/// match nothing, since bindgen without an allowlist generates everything.
pub const NO_MATCH: &str = "lunar_kernel_types_none";

/// The kernel types of each KMI branch.
pub type Golden = BTreeMap<String, BTreeSet<String>>;

/// One line of the golden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenLine {
    pub branch: String,
    pub name: String,
    /// The 1-based line in the file.
    pub line: usize,
}

/// The lines of a golden, and what is wrong with the others as (line, message).
pub type Parsed = (Vec<GoldenLine>, Vec<(usize, String)>);

/// Whether `name` is a C identifier.
pub fn is_identifier(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// The lines of the golden `text`, and what is wrong with the others as (line,
/// message). The golden is laid out as `lunar build --bless` writes it ([`render`]): the
/// generated header `# ` [`MARKER`] as the first line, then at least one row, sorted by
/// branch and then type, each pair once, and no other line. Every branch is
/// `androidNN-X.Y`, and no two have the same kernel version, which the Kbuild guard of
/// the bindgen command could not tell apart.
pub fn parse(text: &str) -> Parsed {
    let mut errors = Vec::new();
    let header = format!("# {MARKER}");
    if text.lines().next() != Some(header.as_str()) {
        errors.push((
            1,
            format!("the first line is not the generated header {header:?}"),
        ));
    }
    let mut lines: Vec<GoldenLine> = Vec::new();
    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    for (index, raw) in text.lines().enumerate().skip(1) {
        let number = index + 1;
        if raw.trim().is_empty() || raw.starts_with('#') {
            errors.push((
                number,
                format!("{raw:?} is not a row; the golden holds the header and its rows only"),
            ));
            continue;
        }
        let Some((branch, name)) = raw.split_once('\t') else {
            errors.push((number, format!("{raw:?} is not <branch><TAB><type>")));
            continue;
        };
        let Some(version) = branch_version(branch) else {
            errors.push((
                number,
                format!("branch {branch:?} is not androidNN-major.minor"),
            ));
            continue;
        };
        if !is_identifier(name) {
            errors.push((number, format!("{name:?} is not a C identifier")));
            continue;
        }
        match versions.get(&version) {
            Some(other) if other != branch => {
                errors.push((
                    number,
                    format!(
                        "branches {other} and {branch} have the same kernel version {version}; the bindgen command of the Kbuild cannot tell them apart"
                    ),
                ));
                continue;
            }
            _ => {
                versions.insert(version, branch.to_string());
            }
        }
        let row = GoldenLine {
            branch: branch.to_string(),
            name: name.to_string(),
            line: number,
        };
        let key = |l: &GoldenLine| (l.branch.clone(), l.name.clone());
        match lines.last() {
            Some(last) if key(last) == key(&row) => {
                errors.push((number, format!("{branch} {name} is listed twice")))
            }
            Some(last) if key(&row) < key(last) => {
                errors.push((
                    number,
                    format!(
                        "{branch} {name} is out of order; rows are sorted by branch and then type"
                    ),
                ));
                if !lines.iter().any(|l| key(l) == key(&row)) {
                    lines.push(row);
                }
            }
            _ => lines.push(row),
        }
    }
    if errors.is_empty() && lines.is_empty() {
        errors.push((
            1,
            "the golden has no rows; a feature without kernel types has no file".to_string(),
        ));
    }
    errors.sort();
    (lines, errors)
}

/// The types of each branch of `lines`.
pub fn golden_of(lines: &[GoldenLine]) -> Golden {
    let mut golden = Golden::new();
    for line in lines {
        golden
            .entry(line.branch.clone())
            .or_default()
            .insert(line.name.clone());
    }
    golden
}

/// The text of the golden for `golden`; `None` when it has no type, which has no file.
pub fn render(golden: &Golden) -> Option<String> {
    let mut text = format!("# {MARKER}\n");
    let mut rows = 0;
    for (branch, names) in golden {
        for name in names {
            text.push_str(&format!("{branch}\t{name}\n"));
            rows += 1;
        }
    }
    (rows > 0).then_some(text)
}

/// `golden` with the types of `branch` replaced by `names`.
pub fn replace_branch(golden: &Golden, branch: &str, names: &BTreeSet<String>) -> Golden {
    let mut out = golden.clone();
    if names.is_empty() {
        out.remove(branch);
    } else {
        out.insert(branch.to_string(), names.clone());
    }
    out
}

/// What the golden lacks and what it has too much against the derived types `derived`:
/// (derived but not listed, listed but not derived), each in name order.
pub fn differences(
    listed: &BTreeSet<String>,
    derived: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    (
        derived.difference(listed).cloned().collect(),
        listed.difference(derived).cloned().collect(),
    )
}

/// The golden of the feature directory `dir`: `Ok(None)` without a file, `Err` for a
/// file that cannot be read or has a malformed line.
pub fn read(dir: &Path) -> Result<Option<Golden>> {
    let path = dir.join(FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let (lines, errors) = parse(&text);
    if let Some((line, message)) = errors.first() {
        anyhow::bail!("{}:{line}: {message}", path.display());
    }
    Ok(Some(golden_of(&lines)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn the_golden_round_trips_sorted_by_branch_and_type() {
        let mut golden = Golden::new();
        golden.insert(
            "android17-6.18".into(),
            set(&["binder_alloc", "binder_work_binder_work_type"]),
        );
        golden.insert(
            "android16-6.12".into(),
            set(&["binder_buffer", "binder_alloc"]),
        );
        let text = render(&golden).unwrap();
        assert_eq!(
            text,
            "# @generated by lunar. Do not edit; run \"lunar build --bless\" to regenerate.\n\
             android16-6.12\tbinder_alloc\n\
             android16-6.12\tbinder_buffer\n\
             android17-6.18\tbinder_alloc\n\
             android17-6.18\tbinder_work_binder_work_type\n"
        );
        let (lines, errors) = parse(&text);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(golden_of(&lines), golden);
        assert_eq!(render(&Golden::new()), None);
    }

    #[test]
    fn malformed_golden_lines_are_reported_with_their_number() {
        let header = format!("# {MARKER}\n");
        let numbers =
            |text: &str| -> Vec<usize> { parse(text).1.iter().map(|(n, _)| *n).collect() };
        let a = "android16-6.12\ta\n";
        let b = "android16-6.12\tb\n";
        let c = "android17-6.18\ta\n";
        assert!(numbers(&format!("{header}{a}{b}{c}")).is_empty());
        // No header, another header, a comment or a blank line among the rows.
        assert_eq!(numbers(&format!("{a}{b}")), [1]);
        assert_eq!(numbers(&format!("# header\n{a}{b}")), [1]);
        assert_eq!(numbers(&format!("{header}{a}# note\n\n{b}")), [3, 4]);
        // Out of order by type or by branch, a row twice.
        assert_eq!(numbers(&format!("{header}{b}{a}")), [3]);
        assert_eq!(numbers(&format!("{header}{c}{a}")), [3]);
        assert_eq!(numbers(&format!("{header}{a}{a}{b}")), [3]);
        // Not two fields, a branch that is not androidNN-X.Y, a name that is not an
        // identifier, two branches of one kernel version.
        assert_eq!(numbers(&format!("{header}android16-6.12 a\n")), [2]);
        assert_eq!(numbers(&format!("{header}6.12\ta\n")), [2]);
        assert_eq!(numbers(&format!("{header}android16-6.12\tstruct a\n")), [2]);
        assert_eq!(numbers(&format!("{header}{a}android17-6.12\tb\n")), [3]);
        // A file without rows.
        assert_eq!(numbers(&header), [1]);
        let (lines, _) = parse(&format!("{header}{b}{a}"));
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn a_branch_is_replaced_and_the_others_are_kept() {
        let mut golden = Golden::new();
        golden.insert("android16-6.12".into(), set(&["a", "b"]));
        golden.insert("android17-6.18".into(), set(&["c"]));
        let replaced = replace_branch(&golden, "android16-6.12", &set(&["b", "d"]));
        assert_eq!(replaced["android16-6.12"], set(&["b", "d"]));
        assert_eq!(replaced["android17-6.18"], set(&["c"]));
        let removed = replace_branch(&golden, "android17-6.18", &BTreeSet::new());
        assert!(!removed.contains_key("android17-6.18"));
        let emptied = replace_branch(&removed, "android16-6.12", &BTreeSet::new());
        assert_eq!(render(&emptied), None);
        assert_eq!(
            differences(&set(&["a", "b"]), &set(&["b", "c"])),
            (vec!["c".to_string()], vec!["a".to_string()])
        );
    }
}
