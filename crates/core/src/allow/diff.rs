// SPDX-License-Identifier: Apache-2.0
//! `lunar allow diff`: how the entries of a repository's `allow/` changed
//! against a git revision, split into the changes that loosen a check and
//! those that tighten one. Loosening an entry needs a maintainer first
//! (docs/en/spec/allow.md), so CI shows the loosened column on every pull
//! request.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{ALLOW_DIR, Kind, NEVER};
use crate::infra::git;

/// An entry as the diff reads it: only the fields that make it looser or
/// tighter, without validation, so that a revision with an older format
/// still compares.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct LooseEntry {
    check: String,
    scope: String,
    item: Option<String>,
    expires: String,
    value: Option<u64>,
    /// Counts of a budget; CRCs, C data exports or sizes of a pin.
    items: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Debug, Default, Deserialize)]
struct LooseFile {
    #[serde(default)]
    allow: Vec<LooseEntry>,
    #[serde(default)]
    budget: Vec<LooseEntry>,
    #[serde(default)]
    pin: Vec<LooseEntry>,
}

/// The key that pairs an entry with itself in the other revision.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Key {
    pub kind: Kind,
    pub check: String,
    pub scope: String,
    pub item: Option<String>,
    /// The directory that holds the entry's `allow/`, for the scope
    /// [`ALL_FILES`](super::ALL_FILES) only: that scope names a different
    /// set of files in each vendor. Empty otherwise, so that an entry that
    /// moves to another file is still the same entry.
    #[serde(skip)]
    pub holder: String,
}

impl Key {
    fn label(&self) -> String {
        match &self.item {
            Some(item) => format!(
                "{} {} {} {item}",
                self.kind.as_str(),
                self.check,
                self.scope
            ),
            None => format!("{} {} {}", self.kind.as_str(), self.check, self.scope),
        }
    }
}

/// One change of one entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    #[serde(flatten)]
    pub key: Key,
    /// The entry file, relative to the repository root, in the working tree
    /// (or at the base revision for a removed entry).
    pub file: String,
    /// `added`, `removed`, `value`, `items`, `items-added`, `items-removed`
    /// or `expires`.
    pub change: &'static str,
    /// The `items` key that changed, for the `items*` changes.
    pub path: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// The output of `lunar allow diff`.
#[derive(Debug, Clone, Serialize)]
pub struct Diff {
    pub base: String,
    /// New entries, higher budgets, new `items` keys, any changed pin value
    /// (a CRC or a size has no looser direction), later or permanent expiry.
    pub loosened: Vec<Change>,
    /// Removed entries, lower budgets, removed `items` keys, earlier or no
    /// longer permanent expiry.
    pub tightened: Vec<Change>,
    /// Entry files that do not parse, as `<revision>:<file>: <error>`; their
    /// entries are left out.
    pub unreadable: Vec<String>,
    /// Entries listed more than once in one revision, as
    /// `<revision>:<label>: <file>, <file>`. As in the checks, the first one
    /// (by file name) is in effect and is the one compared.
    pub duplicates: Vec<String>,
}

type Entries = BTreeMap<Key, (String, LooseEntry)>;

/// What reading the entry files found besides entries.
#[derive(Debug, Default)]
struct Problems {
    unreadable: Vec<String>,
    duplicates: Vec<String>,
}

fn parse(text: &str, file: &str, place: &str, entries: &mut Entries, problems: &mut Problems) {
    match toml::from_str::<LooseFile>(text) {
        Ok(parsed) => {
            let all = parsed
                .allow
                .into_iter()
                .map(|e| (Kind::Allow, e))
                .chain(parsed.budget.into_iter().map(|e| (Kind::Budget, e)))
                .chain(parsed.pin.into_iter().map(|e| (Kind::Pin, e)));
            for (kind, entry) in all {
                let key = Key {
                    kind,
                    check: entry.check.clone(),
                    scope: entry.scope.clone(),
                    item: entry.item.clone(),
                    holder: if entry.scope == super::ALL_FILES {
                        file.rsplit_once("allow/")
                            .map_or("", |(dir, _)| dir)
                            .to_string()
                    } else {
                        String::new()
                    },
                };
                // The first entry is in effect, as in the checks; a repeat
                // is reported, never compared.
                match entries.get(&key) {
                    Some((first, _)) => problems
                        .duplicates
                        .push(format!("{place}:{}: {first}, {file}", key.label())),
                    None => {
                        entries.insert(key, (file.to_string(), entry));
                    }
                }
            }
        }
        Err(err) => problems
            .unreadable
            .push(format!("{place}:{file}: {}", err.message())),
    }
}

/// The `allow/` directories of `dirs` (relative to the repository root, `""`
/// for the root).
fn allow_dir(dir: &str) -> String {
    if dir.is_empty() {
        ALLOW_DIR.to_string()
    } else {
        format!("{dir}/{ALLOW_DIR}")
    }
}

fn is_entry_file(path: &str, allow: &str) -> bool {
    path.strip_prefix(&format!("{allow}/"))
        .is_some_and(|name| !name.contains('/') && name.ends_with(".toml"))
}

/// Compares the entries of the `allow/` directories of `dirs` in the git
/// working tree `root` with revision `base`. `tmp` is the temporary
/// directory for git.
pub fn diff(tmp: &Path, root: &Path, dirs: &[String], base: &str) -> Result<Diff> {
    let mut problems = Problems::default();
    let mut old = Entries::new();
    let mut new = Entries::new();
    let commit = git::run_in(
        tmp,
        root,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )
    .with_context(|| format!("{base} is not a revision of {}", root.display()))?;
    for dir in dirs.iter().collect::<BTreeSet<_>>() {
        let allow = allow_dir(dir);
        let listing = git::run_in(
            tmp,
            root,
            &["ls-tree", "-r", "--name-only", &commit, "--", &allow],
        )?;
        for file in listing.lines().filter(|f| is_entry_file(f, &allow)) {
            let text = git::run_in(tmp, root, &["show", &format!("{commit}:{file}")])?;
            parse(&text, file, base, &mut old, &mut problems);
        }
        let path = root.join(&allow);
        if path.is_dir() {
            let mut names: Vec<String> = fs::read_dir(&path)
                .with_context(|| format!("cannot read {}", path.display()))?
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".toml"))
                .collect();
            names.sort();
            for name in names {
                let file = format!("{allow}/{name}");
                let text = fs::read_to_string(root.join(&file))
                    .with_context(|| format!("cannot read {file}"))?;
                parse(&text, &file, "working tree", &mut new, &mut problems);
            }
        }
    }
    let (loosened, tightened) = compare(&old, &new);
    Ok(Diff {
        base: base.to_string(),
        loosened,
        tightened,
        unreadable: problems.unreadable,
        duplicates: problems.duplicates,
    })
}

/// Whether expiry `to` is later than `from`: a date that is later, or
/// `never` after a date. Dates are `YYYY-MM-DD`, which sort as text.
fn later(from: &str, to: &str) -> bool {
    match (from == NEVER, to == NEVER) {
        (false, true) => true,
        (false, false) => to > from,
        _ => false,
    }
}

fn compare(old: &Entries, new: &Entries) -> (Vec<Change>, Vec<Change>) {
    let mut loosened = Vec::new();
    let mut tightened = Vec::new();
    let change =
        |key: &Key, file: &str, change, path: Option<&String>, from: Option<String>, to| Change {
            key: key.clone(),
            file: file.to_string(),
            change,
            path: path.cloned(),
            from,
            to,
        };
    for (key, (file, entry)) in new {
        let Some((_, before)) = old.get(key) else {
            loosened.push(change(key, file, "added", None, None, None));
            continue;
        };
        if before.value != entry.value {
            let up = entry.value.unwrap_or(0) > before.value.unwrap_or(0);
            let found = change(
                key,
                file,
                "value",
                None,
                before.value.map(|v| v.to_string()),
                entry.value.map(|v| v.to_string()),
            );
            if up {
                loosened.push(found)
            } else {
                tightened.push(found)
            }
        }
        let empty = BTreeMap::new();
        let (was, now) = (
            before.items.as_ref().unwrap_or(&empty),
            entry.items.as_ref().unwrap_or(&empty),
        );
        for path in was.keys().chain(now.keys()).collect::<BTreeSet<_>>() {
            match (was.get(path), now.get(path)) {
                (None, Some(n)) => loosened.push(change(
                    key,
                    file,
                    "items-added",
                    Some(path),
                    None,
                    Some(n.to_string()),
                )),
                (Some(w), None) => tightened.push(change(
                    key,
                    file,
                    "items-removed",
                    Some(path),
                    Some(w.to_string()),
                    None,
                )),
                (Some(w), Some(n)) if w != n => {
                    // Only a budget count has a direction; any other change
                    // of a value lets something new through.
                    let up = match (w.as_integer(), n.as_integer()) {
                        (Some(w), Some(n)) if key.kind == Kind::Budget => n > w,
                        _ => true,
                    };
                    let found = change(
                        key,
                        file,
                        "items",
                        Some(path),
                        Some(w.to_string()),
                        Some(n.to_string()),
                    );
                    if up {
                        loosened.push(found);
                    } else {
                        tightened.push(found);
                    }
                }
                _ => {}
            }
        }
        if before.expires != entry.expires {
            let found = change(
                key,
                file,
                "expires",
                None,
                Some(before.expires.clone()),
                Some(entry.expires.clone()),
            );
            if later(&before.expires, &entry.expires) {
                loosened.push(found);
            } else {
                tightened.push(found);
            }
        }
    }
    for (key, (file, _)) in old {
        if !new.contains_key(key) {
            tightened.push(change(key, file, "removed", None, None, None));
        }
    }
    (loosened, tightened)
}

fn describe(change: &Change) -> String {
    let from = change.from.as_deref().unwrap_or("-");
    let to = change.to.as_deref().unwrap_or("-");
    let path = change.path.as_deref().unwrap_or("");
    match change.change {
        "added" => "new entry".to_string(),
        "removed" => "entry removed".to_string(),
        "value" => format!("value {from} -> {to}"),
        "items" => format!("`{path}` {from} -> {to}"),
        "items-added" => format!("`{path}` added ({to})"),
        "items-removed" => format!("`{path}` removed (was {from})"),
        "expires" => format!("expires {from} -> {to}"),
        other => other.to_string(),
    }
}

fn table(title: &str, note: &str, changes: &[Change], out: &mut String) {
    out.push_str(&format!("### {title} ({})\n\n", changes.len()));
    if changes.is_empty() {
        out.push_str("None.\n\n");
        return;
    }
    out.push_str(note);
    out.push_str("| Entry | File | Change |\n| --- | --- | --- |\n");
    for change in changes {
        out.push_str(&format!(
            "| `{}` | `{}` | {} |\n",
            change.key.label(),
            change.file,
            describe(change)
        ));
    }
    out.push('\n');
}

/// The Markdown form of `diff`, for a CI job summary.
pub fn markdown(diff: &Diff, repository: &str) -> String {
    let mut out = format!(
        "## Exemption entries of {repository} against `{}`\n\n",
        diff.base
    );
    table(
        "Loosened",
        "These changes loosen a check; they need a maintainer's agreement (docs/en/spec/allow.md).\n\n",
        &diff.loosened,
        &mut out,
    );
    table("Tightened", "", &diff.tightened, &mut out);
    for file in &diff.unreadable {
        out.push_str(&format!("Not compared, does not parse: {file}\n"));
    }
    for entry in &diff.duplicates {
        out.push_str(&format!(
            "Listed more than once, the first is compared: {entry}\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(text: &str) -> Entries {
        let mut entries = Entries::new();
        let mut problems = Problems::default();
        parse(text, "allow/x.toml", "test", &mut entries, &mut problems);
        assert!(problems.unreadable.is_empty(), "{:?}", problems.unreadable);
        assert!(problems.duplicates.is_empty(), "{:?}", problems.duplicates);
        entries
    }

    fn budget(scope: &str, expires: &str, items: &str) -> String {
        format!(
            "[[budget]]\ncheck = \"unsafe\"\nscope = \"{scope}\"\nreason = \"r\"\nexpires = \"{expires}\"\nitems = {{ {items} }}\n"
        )
    }

    fn changes(old: &str, new: &str) -> (Vec<String>, Vec<String>) {
        let (loosened, tightened) = compare(&entries(old), &entries(new));
        let show = |list: Vec<Change>| list.iter().map(describe).collect();
        (show(loosened), show(tightened))
    }

    #[test]
    fn every_kind_of_change_lands_in_its_column() {
        let base = budget("a", "2027-01-01", "\"x.rs\" = 2, \"y.rs\" = 1");
        assert_eq!(changes(&base, &base), (vec![], vec![]));
        // New and removed entries.
        assert_eq!(changes("", &base), (vec!["new entry".to_string()], vec![]));
        assert_eq!(
            changes(&base, ""),
            (vec![], vec!["entry removed".to_string()])
        );
        // Items: raised, lowered, added, removed.
        let (loosened, tightened) = changes(
            &base,
            &budget("a", "2027-01-01", "\"x.rs\" = 3, \"z.rs\" = 0"),
        );
        assert_eq!(loosened, ["`x.rs` 2 -> 3", "`z.rs` added (0)"]);
        assert_eq!(tightened, ["`y.rs` removed (was 1)"]);
        let (loosened, tightened) = changes(
            &base,
            &budget("a", "2027-01-01", "\"x.rs\" = 1, \"y.rs\" = 1"),
        );
        assert!(loosened.is_empty());
        assert_eq!(tightened, ["`x.rs` 2 -> 1"]);
        // Expiry: later, earlier, made permanent, no longer permanent.
        let items = "\"x.rs\" = 2, \"y.rs\" = 1";
        assert_eq!(
            changes(&base, &budget("a", "2027-02-01", items)).0,
            ["expires 2027-01-01 -> 2027-02-01"]
        );
        assert_eq!(
            changes(&base, &budget("a", "2026-12-01", items)).1,
            ["expires 2027-01-01 -> 2026-12-01"]
        );
        assert_eq!(
            changes(&base, &budget("a", "never", items)).0,
            ["expires 2027-01-01 -> never"]
        );
        assert_eq!(
            changes(&budget("a", "never", items), &base).1,
            ["expires never -> 2027-01-01"]
        );
        // A value budget.
        let value = |v: u64| {
            format!(
                "[[budget]]\ncheck = \"w\"\nscope = \"a\"\nreason = \"r\"\nexpires = \"never\"\nvalue = {v}\n"
            )
        };
        assert_eq!(changes(&value(1), &value(2)).0, ["value 1 -> 2"]);
        assert_eq!(changes(&value(2), &value(1)).1, ["value 2 -> 1"]);
        // Entries pair by kind, check, scope and item: another scope is a new entry.
        let (loosened, tightened) = changes(&base, &budget("b", "2027-01-01", items));
        assert_eq!(
            (loosened, tightened),
            (
                vec!["new entry".to_string()],
                vec!["entry removed".to_string()]
            )
        );
    }

    fn pin(check: &str, items: &str) -> String {
        format!(
            "[[pin]]\ncheck = \"{check}\"\nscope = \"a\"\nreason = \"r\"\nexpires = \"never\"\nitems = {{ {items} }}\n"
        )
    }

    #[test]
    fn pin_values_have_no_direction() {
        let base = pin("crc-pin", "f = \"0x00000001\"");
        assert_eq!(changes(&base, &base), (vec![], vec![]));
        assert_eq!(changes("", &base), (vec!["new entry".to_string()], vec![]));
        assert_eq!(
            changes(&base, ""),
            (vec![], vec!["entry removed".to_string()])
        );
        // A CRC that goes down or up both let a new ABI through.
        for to in ["0x00000000", "0x00000002"] {
            let (loosened, tightened) = changes(&base, &base.replace("0x00000001", to));
            assert_eq!(
                loosened,
                [format!("`f` \"0x00000001\" -> \"{to}\"")],
                "{to}"
            );
            assert!(tightened.is_empty());
        }
        let more = pin("crc-pin", "f = \"0x00000001\", g = \"0x00000002\"");
        assert_eq!(
            changes(&base, &more),
            (vec!["`g` added (\"0x00000002\")".to_string()], vec![])
        );
        assert_eq!(
            changes(&more, &base),
            (vec![], vec!["`g` removed (was \"0x00000002\")".to_string()])
        );
        // A smaller struct size or another C data source is no tighter either.
        let size = pin("by-value-aggregate", "s = 32");
        assert_eq!(changes(&size, &size.replace("32", "16")).0.len(), 1);
        let data = pin(
            "c-data-export",
            "d = { source = \"d.c\", size = 4, crc = \"0x00000001\" }",
        );
        assert_eq!(changes(&data, &data.replace("d.c", "e.c")).0.len(), 1);
        // A pin and a budget with the same check name are different entries.
        assert_eq!(
            entries(&format!("{base}\n{}", budget("a", "never", "\"x\" = 1"))).len(),
            2
        );
    }

    #[test]
    fn the_markdown_lists_both_columns() {
        let (loosened, tightened) = compare(
            &entries(&budget("a", "never", "\"x.rs\" = 1")),
            &entries(&budget("a", "never", "\"x.rs\" = 2")),
        );
        let text = markdown(
            &Diff {
                base: "origin/main".to_string(),
                loosened,
                tightened,
                unreadable: vec!["origin/main:allow/y.toml: broken".to_string()],
                duplicates: vec![
                    "origin/main:budget unsafe a: allow/a.toml, allow/b.toml".to_string(),
                ],
            },
            "the vendor tree",
        );
        assert!(
            text.starts_with("## Exemption entries of the vendor tree against `origin/main`\n"),
            "{text}"
        );
        assert!(text.contains("### Loosened (1)\n"), "{text}");
        assert!(
            text.contains("| `budget unsafe a` | `allow/x.toml` | `x.rs` 1 -> 2 |\n"),
            "{text}"
        );
        assert!(text.contains("### Tightened (0)\n\nNone.\n"), "{text}");
        assert!(
            text.contains("Not compared, does not parse: origin/main:allow/y.toml: broken"),
            "{text}"
        );
        assert!(
            text.contains("Listed more than once, the first is compared: origin/main:budget unsafe a: allow/a.toml, allow/b.toml"),
            "{text}"
        );
    }

    #[test]
    fn each_vendor_has_its_own_all_files_entries() {
        let entry = "[[allow]]\ncheck = \"fmt:checkpatch\"\nscope = \"**\"\nitem = \"T\"\nreason = \"r\"\nexpires = \"never\"\n";
        let mut entries = Entries::new();
        let mut problems = Problems::default();
        parse(
            entry,
            "allow/format.toml",
            "HEAD",
            &mut entries,
            &mut problems,
        );
        parse(
            entry,
            "oems/x/allow/format.toml",
            "HEAD",
            &mut entries,
            &mut problems,
        );
        assert!(problems.duplicates.is_empty(), "{:?}", problems.duplicates);
        assert_eq!(entries.len(), 2);
        // Another scope pairs across files as before.
        let moved = entry.replace("\"**\"", "\"a/*.c\"");
        let mut entries = Entries::new();
        parse(&moved, "allow/a.toml", "HEAD", &mut entries, &mut problems);
        parse(&moved, "allow/b.toml", "HEAD", &mut entries, &mut problems);
        assert_eq!(problems.duplicates.len(), 1);
    }

    #[test]
    fn a_repeated_entry_is_reported_and_the_first_is_compared() {
        let first = "[[budget]]\ncheck = \"unsafe\"\nscope = \"a\"\nreason = \"r\"\nexpires = \"never\"\nitems = { \"x.rs\" = 1 }\n";
        let mut entries = Entries::new();
        let mut problems = Problems::default();
        parse(first, "allow/a.toml", "HEAD", &mut entries, &mut problems);
        parse(
            &first.replace("= 1", "= 9"),
            "allow/b.toml",
            "HEAD",
            &mut entries,
            &mut problems,
        );
        assert_eq!(
            problems.duplicates,
            ["HEAD:budget unsafe a: allow/a.toml, allow/b.toml"]
        );
        let (file, entry) = entries.values().next().unwrap();
        assert_eq!(file, "allow/a.toml");
        assert_eq!(entry.items.as_ref().unwrap()["x.rs"].as_integer(), Some(1));
    }
}
