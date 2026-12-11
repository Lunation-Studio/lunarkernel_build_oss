// SPDX-License-Identifier: Apache-2.0
//! `lunar index check` and `lunar index bless`.
//!
//! The check reads the whole index every time, without the network: the
//! formats, the policy of `index.toml`, unique URLs, the agreement of
//! `vendors/` and `derived/`, the hard dependencies between entries, and
//! the root namespaces and member IDs that the entries share.
//! With `--base`, it compares with the index at that commit: what was
//! merged stays (URLs, releases and their derived rows), and the policy
//! is the base's. Only the releases that the base does not have (or,
//! without `--base`, every release of the entries named) are read from
//! their remotes, and their derived rows must be what lunar reads there.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::build::problem::{Problem, codes};
use crate::build::vendor_manifest::VendorDep;
use crate::infra::error::ConfigError;

use super::derive::derive;
use super::fetch::fetch_release;
use super::format::{
    Derived, DerivedRelease, Entry, IndexFile, Kind, SCHEMA, authority, normalized_url,
};
use super::tree::{File, Snapshot};
use super::{DERIVED_DIR, INDEX_FILE, MAX_FILE, Remotes, VENDORS_DIR};

/// A release that the run read from its remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    pub id: String,
    pub tag: String,
    pub commit: String,
}

/// What `lunar index check` found.
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    /// The entries of the index (files of `vendors/`).
    pub entries: usize,
    /// The releases read from their remotes, in index order.
    pub checked: Vec<Checked>,
    pub problems: Vec<Problem>,
}

/// What `lunar index bless` wrote.
#[derive(Debug, Clone, Serialize)]
pub struct BlessReport {
    /// The derived files written, from the repository root.
    pub written: Vec<String>,
    /// The rows added.
    pub added: Vec<Checked>,
    /// Why an entry's file was not written; nothing of that entry was.
    pub problems: Vec<Problem>,
}

/// One entry as the index holds it: its file and, when they load, the
/// entry and its derived rows.
pub(super) struct Loaded {
    pub(super) entry: Option<Entry>,
    pub(super) derived: Option<Derived>,
    /// Whether the entry passes the rules that decide which remote the
    /// check may ask: its file loads, its URL is allowed.
    pub(super) fetchable: bool,
}

fn index_problem(code: &'static str, file: &str, message: impl Into<String>) -> Problem {
    Problem::new(code, None, file, message)
}

fn vendors_file(id: &str) -> String {
    format!("{VENDORS_DIR}/{id}.toml")
}

fn derived_file(id: &str) -> String {
    format!("{DERIVED_DIR}/{id}.toml")
}

/// `index.invalid`: no `index.toml` at the root, or one that could not be
/// read (a link, too large, not UTF-8).
fn not_an_index(root: &Path, snapshot: &Snapshot) -> anyhow::Error {
    let unread: Vec<String> = snapshot
        .problems
        .iter()
        .filter(|p| p.file == INDEX_FILE)
        .map(|p| format!("{INDEX_FILE}: {}", p.message))
        .collect();
    if !unread.is_empty() {
        return ConfigError::many(unread)
            .with_at(crate::infra::error::location(INDEX_FILE, None, None))
            .with_code("index.invalid")
            .with_hint("index.toml must be a regular UTF-8 file of at most 1 MiB")
            .with_next("ls -l index.toml")
            .into();
    }
    ConfigError::new(format!(
        "{} has no {INDEX_FILE}: it is not the root of an index repository",
        root.display()
    ))
    .with_code("index.invalid")
    .with_hint(
        "run lunar index in the root directory of an index repository, the one with index.toml",
    )
    .with_next("ls index.toml")
    .into()
}

/// The policy that a base or the working tree gives.
fn policy(file: &File) -> Result<IndexFile, Vec<String>> {
    IndexFile::parse(&file.text)
}

/// Checks the index at `root`; see the module documentation. `ids` limits
/// which entries' releases are read from the network.
pub fn check(root: &Path, base: Option<&str>, ids: &[String], tmp: &Path) -> Result<CheckReport> {
    check_with(root, base, ids, tmp, &Remotes::default())
}

pub(crate) fn check_with(
    root: &Path,
    base: Option<&str>,
    ids: &[String],
    tmp: &Path,
    remotes: &Remotes,
) -> Result<CheckReport> {
    let head = Snapshot::working(root)?;
    let Some(index) = head.index.clone() else {
        return Err(not_an_index(root, &head));
    };
    for id in ids {
        if !head.vendors.contains_key(id) {
            return Err(unknown_entry(id));
        }
    }
    let base = match base {
        Some(rev) => {
            let snapshot = Snapshot::at(root, rev, tmp)?;
            if !snapshot.problems.is_empty() {
                return Err(ConfigError::many(
                    snapshot
                        .problems
                        .iter()
                        .map(|p| format!("{}: {}", p.file, p.message))
                        .collect(),
                )
                .with_code("index.invalid")
                .with_hint(
                    "the base must be an index that passed the check; compare with another commit",
                )
                .with_next("git log --oneline -1")
                .into());
            }
            Some((rev, snapshot))
        }
        None => None,
    };
    let mut problems = head.problems.clone();
    let head_policy = match policy(&index) {
        Ok(policy) => Some(policy),
        Err(messages) => {
            problems.extend(
                messages
                    .into_iter()
                    .map(|m| index_problem(codes::E_INDEX, INDEX_FILE, m)),
            );
            None
        }
    };
    // The policy that judges this run: the base's when there is one, since
    // the change under check may itself change index.toml.
    let policy = match &base {
        Some((rev, snapshot)) => {
            let file = snapshot.index.as_ref().ok_or_else(|| {
                ConfigError::new(format!("the base {rev} has no {INDEX_FILE}"))
                    .with_code("index.invalid")
                    .with_hint("compare with a commit of the index repository that has index.toml")
                    .with_next("git log --oneline -1")
            })?;
            Some(policy(file).map_err(|messages| {
                ConfigError::many(messages)
                    .with_code("index.invalid")
                    .with_hint("the base's index.toml must load; compare with another commit")
                    .with_next("git log --oneline -1")
            })?)
        }
        None => head_policy,
    };
    let loaded = load(&head, policy.as_ref(), &mut problems);
    problems.extend(dependency_problems(&loaded));
    problems.extend(namespace_problems(&loaded));
    let mut new_releases: Vec<(String, String)> = Vec::new();
    if let Some((rev, snapshot)) = &base {
        let mut base_problems = Vec::new();
        let base_loaded = load(snapshot, None, &mut base_problems);
        if !base_problems.is_empty() {
            return Err(ConfigError::many(
                base_problems
                    .iter()
                    .map(|p| format!("{}: {}", p.file, p.message))
                    .collect(),
            )
            .with_code("index.invalid")
            .with_hint(format!(
                "the index at {rev} does not load; compare with a commit that passed the check"
            ))
            .with_next("git log --oneline -1")
            .into());
        }
        problems.extend(frozen_problems(&base_loaded, &loaded));
        for (id, current) in &loaded {
            if !ids.is_empty() && !ids.contains(id) {
                continue;
            }
            let Some(entry) = &current.entry else {
                continue;
            };
            let known: BTreeSet<&str> = base_loaded
                .get(id)
                .and_then(|l| l.entry.as_ref())
                .map(|e| e.releases.iter().map(|r| r.tag.as_str()).collect())
                .unwrap_or_default();
            for release in &entry.releases {
                if !known.contains(release.tag.as_str()) {
                    new_releases.push((id.clone(), release.tag.clone()));
                }
            }
        }
    } else {
        for id in ids {
            if let Some(entry) = loaded.get(id).and_then(|l| l.entry.as_ref()) {
                for release in &entry.releases {
                    new_releases.push((id.clone(), release.tag.clone()));
                }
            }
        }
    }
    let mut checked = Vec::new();
    for (id, tag) in new_releases {
        let current = &loaded[&id];
        let (Some(entry), true) = (&current.entry, current.fetchable) else {
            // Its file says why; no remote is asked for an entry whose URL
            // the index does not allow.
            continue;
        };
        let file = derived_file(&id);
        match derive_release(tmp, remotes, entry, &tag) {
            Ok(row) => {
                checked.push(Checked {
                    id: id.clone(),
                    tag: tag.clone(),
                    commit: row.commit.clone(),
                });
                let Some(written) = current.derived.as_ref().and_then(|d| d.release(&tag)) else {
                    continue;
                };
                if *written != row {
                    problems.push(index_problem(
                        codes::E_INDEX_RELEASE,
                        &file,
                        format!(
                            "release {tag}: the row is not what lunar reads at commit {} ({}); remove the row and run `lunar index bless {id}`",
                            row.commit,
                            differences(written, &row).join(", ")
                        ),
                    ));
                }
            }
            Err(messages) => problems.extend(messages.into_iter().map(|m| {
                index_problem(
                    codes::E_INDEX_RELEASE,
                    &vendors_file(&id),
                    format!("release {tag}: {m}"),
                )
            })),
        }
    }
    Ok(CheckReport {
        entries: head.vendors.len(),
        checked,
        problems,
    })
}

/// `index.not_found`: an ID that no entry has.
fn unknown_entry(id: &str) -> anyhow::Error {
    ConfigError::new(format!("the index has no entry {id}"))
        .with_code("index.not_found")
        .with_hint("name an entry of the index: the name of a file in vendors/ without .toml")
        .with_next("ls vendors")
        .into()
}

/// The row of `tag` of `entry`, read from its remote.
fn derive_release(
    tmp: &Path,
    remotes: &Remotes,
    entry: &Entry,
    tag: &str,
) -> Result<DerivedRelease, Vec<String>> {
    fs::create_dir_all(tmp)
        .map_err(|_| vec!["the temporary directory cannot be created".to_string()])?;
    let fetched = fetch_release(
        tmp,
        remotes.transport(&entry.url),
        tag,
        remotes.fetch_bytes(),
        super::fetch::History::Shallow,
    )
    .map_err(|m| vec![m])?;
    derive(&fetched, &entry.id, tag)
}

/// The keys in which two rows differ.
fn differences(a: &DerivedRelease, b: &DerivedRelease) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut differ = |different: bool, key: &'static str| {
        if different {
            out.push(key);
        }
    };
    differ(a.commit != b.commit, "commit");
    differ(a.kind != b.kind, "kind");
    differ(a.name != b.name, "name");
    differ(a.description != b.description, "description");
    differ(a.license != b.license, "license");
    differ(a.lunar != b.lunar, "lunar");
    differ(a.namespace != b.namespace, "namespace");
    differ(a.branches != b.branches, "branches");
    differ(a.requires != b.requires, "requires");
    differ(a.members != b.members, "members");
    differ(a.rust != b.rust, "rust");
    differ(a.plugins != b.plugins, "plugins");
    out
}

/// Loads every entry of `snapshot` and checks what one entry, its derived
/// file and `policy` decide, adding the problems to `problems`. Without a
/// policy (an `index.toml` that does not load), the URLs are checked for
/// their form only, and no entry may be fetched.
pub(super) fn load(
    snapshot: &Snapshot,
    policy: Option<&IndexFile>,
    problems: &mut Vec<Problem>,
) -> BTreeMap<String, Loaded> {
    let mut loaded = BTreeMap::new();
    let mut urls: BTreeMap<String, String> = BTreeMap::new();
    for (stem, file) in &snapshot.vendors {
        let mut fetchable = policy.is_some();
        let entry = match Entry::parse(&file.text) {
            Ok(entry) => Some(entry),
            Err(messages) => {
                problems.extend(
                    messages
                        .into_iter()
                        .map(|m| index_problem(codes::E_INDEX, &file.path, m)),
                );
                fetchable = false;
                None
            }
        };
        if let Some(entry) = &entry {
            if entry.id != *stem {
                problems.push(index_problem(
                    codes::E_INDEX,
                    &file.path,
                    format!("id {} must be the file name, {stem}", entry.id),
                ));
                fetchable = false;
            }
            if let Ok(normalized) = normalized_url(&entry.url) {
                if let Some(policy) = policy {
                    let host = authority(&normalized);
                    if !policy.allows(host) {
                        problems.push(index_problem(
                            codes::E_INDEX,
                            &file.path,
                            format!(
                                "url names host {host}, which hosts of index.toml does not list"
                            ),
                        ));
                        fetchable = false;
                    }
                    if let Some(reserved) = policy.reserved_for(&entry.id)
                        && !entry.url.starts_with(&reserved.url)
                    {
                        problems.push(index_problem(
                            codes::E_INDEX,
                            &file.path,
                            format!(
                                "id {} is reserved by index.toml for URLs that start with {}",
                                entry.id, reserved.url
                            ),
                        ));
                        fetchable = false;
                    }
                }
                // Hosts such as GitHub ignore the case of a path: two URLs
                // that differ only in case may be one repository.
                match urls.entry(normalized.to_ascii_lowercase()) {
                    std::collections::btree_map::Entry::Occupied(first) => {
                        problems.push(index_problem(
                            codes::E_INDEX,
                            &file.path,
                            format!(
                                "url is the URL of entry {} too ({normalized}); one repository has one entry",
                                first.get()
                            ),
                        ));
                        fetchable = false;
                    }
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(stem.clone());
                    }
                }
            }
        }
        let derived = match snapshot.derived.get(stem) {
            None => {
                problems.push(index_problem(
                    codes::E_INDEX,
                    &derived_file(stem),
                    format!("entry {stem} has no derived file; run `lunar index bless {stem}`"),
                ));
                None
            }
            Some(file) => match Derived::parse(&file.text) {
                Ok(derived) => Some(derived),
                Err(messages) => {
                    problems.extend(
                        messages
                            .into_iter()
                            .map(|m| index_problem(codes::E_INDEX, &file.path, m)),
                    );
                    None
                }
            },
        };
        if let (Some(entry), Some(derived)) = (&entry, &derived) {
            let path = derived_file(stem);
            if derived.id != *stem {
                problems.push(index_problem(
                    codes::E_INDEX,
                    &path,
                    format!("id {} must be the file name, {stem}", derived.id),
                ));
            }
            let tags: Vec<&str> = entry.releases.iter().map(|r| r.tag.as_str()).collect();
            let rows: Vec<&str> = derived.releases.iter().map(|r| r.tag.as_str()).collect();
            if tags != rows {
                problems.push(index_problem(
                    codes::E_INDEX,
                    &path,
                    format!(
                        "the rows are for tags [{}], and {} lists [{}]; run `lunar index bless {stem}`",
                        rows.join(", "),
                        vendors_file(stem),
                        tags.join(", ")
                    ),
                ));
            }
        }
        loaded.insert(
            stem.clone(),
            Loaded {
                entry,
                derived,
                fetchable,
            },
        );
    }
    for stem in snapshot.derived.keys() {
        if !snapshot.vendors.contains_key(stem) {
            problems.push(index_problem(
                codes::E_INDEX,
                &derived_file(stem),
                format!(
                    "{} does not exist; a derived file belongs to an entry",
                    vendors_file(stem)
                ),
            ));
        }
    }
    loaded
}

/// The row that stands for an entry: its latest release that is not
/// yanked, or, when every release is, its latest release (so that
/// yanking cannot make the dependents of an entry fail the check).
fn standing(loaded: &Loaded, unyanked_only: bool) -> Option<&DerivedRelease> {
    let (entry, derived) = (loaded.entry.as_ref()?, loaded.derived.as_ref()?);
    let latest = |yanked_too: bool| {
        entry
            .releases
            .iter()
            .rev()
            .filter(|r| yanked_too || r.yanked.is_none())
            .find_map(|r| derived.release(&r.tag))
    };
    latest(false).or_else(|| if unyanked_only { None } else { latest(true) })
}

/// The hard dependencies of each entry's latest release that is not
/// yanked, resolved against the index as the vendor graph of a project
/// resolves them: a string names a vendor with features (an entry of kind
/// `features` or one of its members), `features = false` an entry of kind
/// `plugins`.
fn dependency_problems(loaded: &BTreeMap<String, Loaded>) -> Vec<Problem> {
    // Vendor ID -> the kind of the entry that provides it.
    let mut provided: BTreeMap<&str, Kind> = BTreeMap::new();
    let mut out = Vec::new();
    for (id, current) in loaded {
        let Some(row) = standing(current, false) else {
            continue;
        };
        provided.insert(id.as_str(), row.kind);
        for member in &row.members {
            // One vendor ID names one vendor of the index.
            if loaded.contains_key(&member.id) {
                out.push(index_problem(
                    codes::E_INDEX,
                    &vendors_file(&member.id),
                    format!(
                        "id {} is also a member of entry {id} (release {}); one vendor ID has one entry",
                        member.id, row.tag
                    ),
                ));
            }
            provided.entry(member.id.as_str()).or_insert(Kind::Features);
        }
    }
    // An entry or derived file that does not load has its own problem, and
    // what it provides is unknown: a vendor that no other entry provides
    // may be one of its.
    let incomplete = loaded.values().any(|l| standing(l, false).is_none());
    for (id, current) in loaded {
        let Some(row) = standing(current, true) else {
            continue;
        };
        let vendors = std::iter::once((id.as_str(), &row.requires))
            .chain(row.members.iter().map(|m| (m.id.as_str(), &m.requires)));
        for (vendor, requires) in vendors {
            for dep in requires {
                let message = match dep {
                    VendorDep::Hard(target) => match provided.get(target.as_str()) {
                        Some(Kind::Features) => continue,
                        Some(Kind::Plugins) => format!(
                            "requires names vendor {target}, a vendor without features; write {{ id = \"{target}\", features = false }}"
                        ),
                        None if incomplete => continue,
                        None => format!(
                            "requires names vendor {target}, which no entry of the index provides"
                        ),
                    },
                    VendorDep::Plugins(dep) if !dep.optional => {
                        match provided.get(dep.id.as_str()) {
                            Some(Kind::Plugins) if loaded.contains_key(&dep.id) => continue,
                            Some(_) => format!(
                                "requires {{ id = \"{}\", features = false }}, but vendor {} has features; drop features = false",
                                dep.id, dep.id
                            ),
                            None if incomplete => continue,
                            None => format!(
                                "requires {{ id = \"{}\", features = false }}, which no entry of the index provides",
                                dep.id
                            ),
                        }
                    }
                    VendorDep::Optional(_) | VendorDep::Plugins(_) => continue,
                };
                out.push(index_problem(
                    codes::E_INDEX_DEP,
                    &derived_file(id),
                    format!("release {}: vendor {vendor} {message}", row.tag),
                ));
            }
        }
    }
    out
}

/// The namespaces and member IDs of the entries with features, which the
/// whole index shares: each entry keeps the root namespace of its first
/// row that has one, and no two entries hold one root namespace, whatever
/// kind or yank their latest releases have. No two entries' standing rows
/// have one member ID; all-yanked entries count too, so that yanking
/// frees nothing, and a member that moves to an entry of its own first
/// leaves its repository in a new release.
fn namespace_problems(loaded: &BTreeMap<String, Loaded>) -> Vec<Problem> {
    let mut out = Vec::new();
    for (id, current) in loaded {
        let Some(derived) = &current.derived else {
            continue;
        };
        let mut rows = derived
            .releases
            .iter()
            .filter_map(|row| Some((row, row.namespace.as_deref()?)));
        let Some((first, namespace)) = rows.next() else {
            continue;
        };
        for (row, other) in rows.filter(|(_, other)| *other != namespace) {
            out.push(index_problem(
                codes::E_INDEX,
                &derived_file(id),
                format!(
                    "release {}: namespace {other:?} is not {namespace:?}, the namespace of release {}; the root namespace of an entry stays",
                    row.tag, first.tag
                ),
            ));
        }
    }
    // An entry holds the root namespace of its rows whatever its latest
    // release is (of kind plugins, yanked): the namespace stays with it.
    let mut namespaces: BTreeMap<&str, &str> = BTreeMap::new();
    for (id, current) in loaded {
        let Some((row, namespace)) = current.derived.as_ref().and_then(|derived| {
            derived
                .releases
                .iter()
                .find_map(|row| Some((row, row.namespace.as_deref()?)))
        }) else {
            continue;
        };
        match namespaces.get(namespace) {
            Some(first) => out.push(index_problem(
                codes::E_INDEX,
                &derived_file(id),
                format!(
                    "release {}: namespace {namespace:?} is the root namespace of entry {first} too; one root namespace has one entry",
                    row.tag
                ),
            )),
            None => {
                namespaces.insert(namespace, id);
            }
        }
    }
    // A member ID belongs to the entry whose standing release lists it,
    // so that a member can move to another entry after a new release.
    let mut members: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for (id, current) in loaded {
        let Some(row) = standing(current, false) else {
            continue;
        };
        for member in &row.members {
            match members.get(member.id.as_str()) {
                Some((first, tag)) if first != id => out.push(index_problem(
                    codes::E_INDEX,
                    &derived_file(id),
                    format!(
                        "release {}: member {} is also a member of entry {first} (release {tag}); one vendor ID has one entry",
                        row.tag, member.id
                    ),
                )),
                Some(_) => {}
                None => {
                    members.insert(&member.id, (id, &row.tag));
                }
            }
        }
    }
    out
}

/// What the base has that the index under check must keep: each entry,
/// its URL, its releases in their order, and their derived rows.
fn frozen_problems(
    base: &BTreeMap<String, Loaded>,
    head: &BTreeMap<String, Loaded>,
) -> Vec<Problem> {
    let mut out = Vec::new();
    for (id, before) in base {
        let (Some(old), Some(old_derived)) = (&before.entry, &before.derived) else {
            continue;
        };
        let file = vendors_file(id);
        let Some(now) = head.get(id) else {
            out.push(index_problem(
                codes::E_INDEX_FROZEN,
                &file,
                format!("entry {id} was removed; a merged entry stays (yank its releases instead)"),
            ));
            continue;
        };
        let Some(new) = &now.entry else {
            // The file does not load: its own problems say why, and
            // nothing in it can be compared.
            out.push(index_problem(
                codes::E_INDEX_FROZEN,
                &file,
                "the entry does not load, so it cannot be compared with the base".to_string(),
            ));
            continue;
        };
        if new.url != old.url {
            out.push(index_problem(
                codes::E_INDEX_FROZEN,
                &file,
                format!(
                    "url changed from {} to {}; a merged URL stays (a moved repository is a new entry)",
                    old.url, new.url
                ),
            ));
        }
        for (i, release) in old.releases.iter().enumerate() {
            match new.releases.get(i) {
                Some(kept) if kept.tag == release.tag => {}
                _ => out.push(index_problem(
                    codes::E_INDEX_FROZEN,
                    &file,
                    format!(
                        "release {} was removed or moved; merged releases stay in their order (yank it instead)",
                        release.tag
                    ),
                )),
            }
        }
        let derived = derived_file(id);
        for row in &old_derived.releases {
            match now.derived.as_ref().map(|d| d.release(&row.tag)) {
                Some(Some(kept)) if kept == row => {}
                Some(Some(_)) => out.push(index_problem(
                    codes::E_INDEX_FROZEN,
                    &derived,
                    format!(
                        "the row of release {} changed; a merged row stays as bless wrote it",
                        row.tag
                    ),
                )),
                Some(None) => out.push(index_problem(
                    codes::E_INDEX_FROZEN,
                    &derived,
                    format!("the row of release {} was removed", row.tag),
                )),
                None => out.push(index_problem(
                    codes::E_INDEX_FROZEN,
                    &derived,
                    "the derived file does not load, so it cannot be compared with the base"
                        .to_string(),
                )),
            }
        }
    }
    out
}

/// Writes the rows of the releases that `derived/<id>.toml` does not have
/// yet for each of `ids` (every entry when empty), read from their
/// remotes; the rows it has stay as they are, unread.
pub fn bless(root: &Path, ids: &[String], tmp: &Path) -> Result<BlessReport> {
    bless_with(root, ids, tmp, &Remotes::default())
}

pub(crate) fn bless_with(
    root: &Path,
    ids: &[String],
    tmp: &Path,
    remotes: &Remotes,
) -> Result<BlessReport> {
    let head = Snapshot::working(root)?;
    let Some(index) = &head.index else {
        return Err(not_an_index(root, &head));
    };
    let policy = policy(index).map_err(|messages| {
        ConfigError::many(messages)
            .with_at(crate::infra::error::location(INDEX_FILE, None, None))
            .with_code("index.invalid")
            .with_hint("fix index.toml first: lunar index check lists its problems")
            .with_next("lunar index check")
    })?;
    for id in ids {
        if !head.vendors.contains_key(id) {
            return Err(unknown_entry(id));
        }
    }
    let targets: Vec<&String> = if ids.is_empty() {
        head.vendors.keys().collect()
    } else {
        head.vendors.keys().filter(|id| ids.contains(id)).collect()
    };
    let mut report = BlessReport {
        written: Vec::new(),
        added: Vec::new(),
        problems: head.problems.clone(),
    };
    let mut all = Vec::new();
    let loaded = load(&head, Some(&policy), &mut all);
    let dir = root.join(DERIVED_DIR);
    for id in targets {
        let current = &loaded[id];
        let path = derived_file(id);
        // An entry whose own file breaks a rule, or whose derived file does
        // not load, is left as it is: bless adds rows, it repairs nothing.
        // A derived file that the snapshot left out (a link, too large,
        // not UTF-8) is there all the same.
        let on_disk = head.derived.contains_key(id)
            || fs::symlink_metadata(dir.join(format!("{id}.toml"))).is_ok();
        let derived_broken = on_disk && current.derived.as_ref().is_none_or(|d| d.id != *id);
        let (Some(entry), true, false) = (&current.entry, current.fetchable, derived_broken) else {
            report.problems.extend(
                all.iter()
                    .filter(|p| p.file == vendors_file(id) || p.file == path)
                    .cloned(),
            );
            continue;
        };
        let existing = current.derived.clone();
        let mut rows = Vec::new();
        let mut added = Vec::new();
        let mut failed = false;
        // A row stays even when its release left vendors/: removing a
        // merged release is the check's to report, not bless's to finish.
        for row in existing.iter().flat_map(|d| &d.releases) {
            if entry.release(&row.tag).is_none() {
                failed = true;
                report.problems.push(index_problem(
                    codes::E_INDEX,
                    &path,
                    format!(
                        "the row of release {} has no release in {}; restore the release (yank it instead of removing it)",
                        row.tag,
                        vendors_file(id)
                    ),
                ));
            }
        }
        if failed {
            continue;
        }
        for release in &entry.releases {
            if let Some(row) = existing.as_ref().and_then(|d| d.release(&release.tag)) {
                rows.push(row.clone());
                continue;
            }
            // A row that the index would refuse is never written. Its
            // problems start `release <tag>: `, which is said below.
            let prefix = format!("release {}: ", release.tag);
            let derived = derive_release(tmp, remotes, entry, &release.tag).and_then(|row| {
                let problems = row.problems(id);
                if problems.is_empty() {
                    return Ok(row);
                }
                Err(problems
                    .into_iter()
                    .map(|m| m.strip_prefix(&prefix).map(str::to_string).unwrap_or(m))
                    .collect())
            });
            match derived {
                Ok(row) => {
                    added.push(Checked {
                        id: id.clone(),
                        tag: release.tag.clone(),
                        commit: row.commit.clone(),
                    });
                    rows.push(row);
                }
                Err(messages) => {
                    failed = true;
                    report.problems.extend(messages.into_iter().map(|m| {
                        index_problem(
                            codes::E_INDEX_RELEASE,
                            &vendors_file(id),
                            format!("release {}: {m}", release.tag),
                        )
                    }));
                }
            }
        }
        if failed {
            continue;
        }
        let derived = Derived {
            schema: SCHEMA,
            id: id.clone(),
            releases: rows,
        };
        let text = derived.render()?;
        if head.derived.get(id).map(|f| f.text.as_str()) == Some(text.as_str()) {
            continue;
        }
        // The file that the index would refuse as too large is never
        // written either: its new releases are refused.
        if text.len() as u64 > MAX_FILE {
            report.problems.extend(added.iter().map(|release| {
                index_problem(
                    codes::E_INDEX_RELEASE,
                    &vendors_file(id),
                    format!(
                        "release {}: {} would be larger than {MAX_FILE} bytes",
                        release.tag, path
                    ),
                )
            }));
            continue;
        }
        write_derived(&dir, id, &text)?;
        report.written.push(path);
        report.added.extend(added);
    }
    Ok(report)
}

/// Writes `derived/<id>.toml` through a new file renamed over it; a
/// `derived` that is not a directory (a link, say) is refused.
fn write_derived(dir: &Path, id: &str, text: &str) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(
                ConfigError::new(format!("{} is not a directory", dir.display()))
                    .with_code("index.invalid")
                    .with_hint("derived must be a directory of the index repository")
                    .with_next("ls -ld derived")
                    .into(),
            );
        }
        Err(_) => {
            fs::create_dir(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
    }
    let path = dir.join(format!("{id}.toml"));
    let staging = dir.join(format!(".{id}.toml.new"));
    let _ = fs::remove_file(&staging);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
        .with_context(|| format!("cannot create {}", staging.display()))?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .with_context(|| format!("cannot write {}", staging.display()))?;
    drop(file);
    fs::rename(&staging, &path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}
