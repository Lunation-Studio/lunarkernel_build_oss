// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor update` and `lunar vendor remove`: entries of lunar.toml
//! moved to another release of the indexes, or taken out, with the lock
//! rows of the other vendors left as they are.
//!
//! `update` chooses and fetches releases as `lunar vendor add` does (the
//! same isolation, the same check against the commit the index pins, the
//! same import that never replaces a tag), adds the vendors without
//! features that a new release hard-requires, and moves the updated and
//! added vendors only ([`LockMode::Only`]). An updated vendor's clone that
//! exists is never checked out: the command prints the checkout. `remove`
//! drops one entry and its rows, unless a listed vendor hard-requires it;
//! its clone and its trust.toml entry stay.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use super::{
    AddedVendor, Created, Fault, Planned, Sources, TomlChange, argument_invalid, checkout_command,
    chosen_release, closure, deferred_met, existing_clone, expanded, fault, features_incomplete,
    fetch_and_import, hook_notes, incomplete, inline, loaded_features, loaded_lunar,
    nothing_written, old_lunar, place, plan_line, quoted, read_catalog, toml_by_hand,
    toml_incomplete, unread, unreadable_trusted,
};
use crate::build::vendor::{self, LockMode};
use crate::build::vendor_manifest::VendorDep;
use crate::config::lock::{LOCK_FILE, Lock};
use crate::config::trust::{FeaturesNotWritten, TRUST_FILE};
use crate::config::{LUNAR_VENDOR, PROJECT_FILE, Project, VendorEntry};
use crate::index::Remotes;
use crate::index::cache::Cache;
use crate::index::format::{DerivedPlugin, DerivedRelease, EntryKind};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt, location};
use crate::infra::git;
use crate::infra::home::Home;

/// The `schema_version` of the `lunar vendor update` document.
pub const UPDATE_SCHEMA_VERSION: u32 = 1;
/// The `schema_version` of the `lunar vendor remove` document.
pub const REMOVE_SCHEMA_VERSION: u32 = 1;

/// What `lunar vendor update` is asked.
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    /// The entries to update; every entry with a tag that an index lists
    /// without any.
    pub ids: Vec<String>,
    /// `--tag`: the release of the one entry named.
    pub tag: Option<String>,
    /// `--allow-yanked`: a yanked release named with `--tag` may be used.
    pub allow_yanked: bool,
}

/// The document of `lunar vendor update`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateReport {
    pub schema_version: u32,
    /// The entries moved to another release (or whose release was fetched
    /// again).
    pub updated: Vec<UpdatedVendor>,
    /// The vendors without features that a new release hard-requires,
    /// added to lunar.toml.
    pub added: Vec<AddedVendor>,
    /// The entries already at the release that the command chose, with
    /// the lock and the local tag at its commit.
    pub current: Vec<String>,
    /// The entries that the command does not update, and why.
    pub skipped: Vec<SkippedVendor>,
    pub notes: Vec<String>,
    /// The files written, in the order they were written.
    pub written: Vec<String>,
    /// Commands to run: the checkouts of the clones that existed, and
    /// `lunar plugin fetch` when a vendor of the change has a Rust plugin.
    pub next: Vec<String>,
}

/// One entry of [`UpdateReport::updated`].
#[derive(Debug, Clone, Serialize)]
pub struct UpdatedVendor {
    pub id: String,
    /// The index that gave the release.
    pub index: String,
    pub url: String,
    pub previous_tag: String,
    pub tag: String,
    /// The commit that lunar.lock locked for the previous tag, if any.
    pub previous_commit: Option<String>,
    pub commit: String,
    /// `local` of its lunar.toml entry.
    pub local: String,
    /// Whether this run created the clone (and checked it out).
    pub created: bool,
    /// The differences of the plugins and `requires` between the two
    /// releases, as the index rows give them.
    pub changes: Vec<String>,
}

/// One entry of [`UpdateReport::skipped`].
#[derive(Debug, Clone, Serialize)]
pub struct SkippedVendor {
    pub id: String,
    pub reason: String,
}

/// The document of `lunar vendor remove`.
#[derive(Debug, Clone, Serialize)]
pub struct RemoveReport {
    pub schema_version: u32,
    pub id: String,
    pub url: String,
    /// `local` of the entry: the clone, which stays.
    pub local: String,
    /// The vendors of lunar.toml that the removed vendor required and that
    /// nothing requires any more; they stay listed.
    pub unrequired: Vec<String>,
    pub notes: Vec<String>,
    /// The files written, in the order they were written.
    pub written: Vec<String>,
}

/// `lunar vendor update`: moves the entries of `options` (every entry
/// with a tag that an index lists without any) to the latest release that
/// this lunar can use, or to `--tag`. `confirmer` confirms the trust
/// changes as for `lunar vendor lock`.
pub fn update(
    project: &Project,
    home: &Home,
    options: &UpdateOptions,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
) -> Result<UpdateReport> {
    let remotes = Remotes::default();
    let sources = Sources {
        cache: Cache::open(Some(&project.root))?,
        remotes: &remotes,
    };
    update_with(project, home, options, confirmer, &sources)
}

/// What an updated entry was.
struct Previous {
    tag: String,
    commit: Option<String>,
    changes: Vec<String>,
}

pub(crate) fn update_with(
    project: &Project,
    home: &Home,
    options: &UpdateOptions,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
    sources: &Sources,
) -> Result<UpdateReport> {
    // The arguments, before anything is read or fetched.
    if let Some(tag) = &options.tag
        && options.ids.len() != 1
    {
        return Err(argument_invalid(format!(
            "--tag names the release of one vendor, but {} vendors are named",
            options.ids.len()
        ))
        .with_hint("update one vendor with --tag at a time")
        .with_next(format!(
            "lunar vendor update {} --tag {tag}",
            options.ids.first().map_or("<id>", String::as_str)
        ))
        .into());
    }
    let mut chosen: Vec<&VendorEntry> = Vec::new();
    for id in &options.ids {
        let Some(entry) = project.config.vendor(id) else {
            return Err(argument_invalid(format!("{PROJECT_FILE} lists no vendor {id}"))
                .with_at(location(PROJECT_FILE, None, Some("vendor")))
                .with_hint("name a vendor that lunar.toml lists; a new one is added with `lunar vendor add`")
                .with_next(format!("lunar vendor add {id}"))
                .into());
        };
        if !chosen.iter().any(|e| e.id == entry.id) {
            chosen.push(entry);
        }
    }
    if options.ids.is_empty() {
        chosen = project.config.vendors.iter().collect();
    }
    let mut report = UpdateReport {
        schema_version: UPDATE_SCHEMA_VERSION,
        ..UpdateReport::default()
    };
    let tagged: Vec<&VendorEntry> = chosen
        .into_iter()
        .filter(|entry| {
            let why = if entry.reference.is_some() {
                "it is a vendor of a source repository, locked per KMI branch by `lunar vendor lock`"
            } else if entry.tag.is_none() {
                "it has no tag: `lunar vendor lock` locks it at the main of its local clone"
            } else {
                return true;
            };
            report.skipped.push(SkippedVendor {
                id: entry.id.clone(),
                reason: why.to_string(),
            });
            false
        })
        .collect();
    if tagged.is_empty() {
        report.notes.push(format!(
            "nothing to update: no vendor {} has a tag",
            if options.ids.is_empty() {
                "of lunar.toml"
            } else {
                "named"
            }
        ));
        return Ok(report);
    }

    let tmp = home.tmp_dir()?;
    let project_file = project.root.join(PROJECT_FILE);
    let read = fs::read_to_string(&project_file)
        .with_context(|| format!("cannot read {}", project_file.display()))?;
    let previous = Lock::load(&project.root)?;
    let mut notes = Vec::new();
    let catalog = read_catalog(project, sources, &tmp, &mut notes)?;

    // 1. The release of each entry that an index lists.
    let mut plan: Vec<Planned> = Vec::new();
    let mut before: Vec<Previous> = Vec::new();
    for entry in tagged {
        let Some(listed) = catalog.by_url(&entry.url) else {
            report.skipped.push(SkippedVendor {
                id: entry.id.clone(),
                reason: format!(
                    "no index lists {}: change its tag in {PROJECT_FILE} after checking the new tag yourself, then run `lunar vendor lock` (it also moves the vendors without a tag to the main of their local clones)",
                    entry.url
                ),
            });
            continue;
        };
        let old_tag = entry.tag.clone().unwrap_or_default();
        let release = chosen_release(
            listed,
            &entry.id,
            options.tag.as_deref(),
            options.allow_yanked,
            true,
            &mut notes,
        )?;
        if options.tag.is_none() {
            let at = |tag: &str| listed.releases.iter().position(|r| r.tag == tag);
            if let (Some(now), Some(new)) = (at(&old_tag), at(&release.tag))
                && new < now
            {
                notes.push(format!(
                    "vendor {} moves back from {old_tag} to {}: index {} lists {} before {old_tag}, and no later release is one this lunar can use; name a release with --tag to choose another",
                    entry.id, release.tag, listed.index, release.tag
                ));
            }
        }
        let dir = vendor::entry_dir(project, entry);
        let row = previous
            .vendor(&entry.id)
            .filter(|row| row.url == entry.url && row.tag == entry.tag);
        if release.tag == old_tag
            && row.is_some_and(|row| row.commit == release.commit)
            && tag_commit(&tmp, &dir, &release.tag).as_deref() == Some(release.commit.as_str())
        {
            notes.push(format!(
                "vendor {} is at release {} (commit {}) already",
                entry.id, release.tag, release.commit
            ));
            report.current.push(entry.id.clone());
            continue;
        }
        // The same tag at another commit: the tag was moved since it was
        // locked. The index's commit is taken, as for a new tag, but the
        // move is said, as `lunar vendor lock` would refuse it.
        if let Some(row) = row
            && release.tag == old_tag
            && row.commit != release.commit
        {
            notes.push(format!(
                "vendor {}: tag {old_tag} was moved: {LOCK_FILE} locked commit {}, index {} pins commit {}",
                entry.id, row.commit, listed.index, release.commit
            ));
        }
        let changes = match listed.releases.iter().find(|r| r.tag == old_tag) {
            Some(old) => differences(&old.row, &release.row),
            None => vec![format!(
                "the indexes do not list release {old_tag}; the differences are not shown"
            )],
        };
        before.push(Previous {
            tag: old_tag,
            commit: row.map(|row| row.commit.clone()),
            changes,
        });
        plan.push(Planned {
            id: entry.id.clone(),
            index: listed.index.clone(),
            url: entry.url.clone(),
            release,
            requested: true,
            local: entry.local.clone(),
            dir,
            listed: true,
        });
    }
    if plan.is_empty() {
        notes.push("nothing to update; nothing was written".to_string());
        report.notes = notes;
        return Ok(report);
    }
    let updated = plan.len();

    // 2. The vendors that the new releases' hard `requires` need, read with
    // the rows of the other listed vendors, which must be current first.
    let moving: BTreeMap<String, String> = plan
        .iter()
        .map(|p| (p.id.clone(), p.release.commit.clone()))
        .collect();
    vendor::rows_current(project, &previous, &moving)?;
    // The plan has the new releases' rows of the vendors that move. Their
    // old commits are read only where something needs them: every other
    // repository with features for its vendor IDs (`loaded_features`),
    // lunar's never for what it loads; and, when both locks have a scope,
    // the candidate lock reads those not in `unread` for the old scope
    // map (lunar's only when `old` says so).
    let old = old_lunar(project, &previous, &tmp, &moving);
    let lunar_declarations = loaded_lunar(project, &previous, &tmp, old)?;
    let kinds = crate::build::vendor_graph::kinds(project, &tmp, &previous);
    unreadable_trusted(project, &previous, &tmp, &kinds, &moving)?;
    let mut unread = unread(&kinds, &moving, old);
    let loaded = loaded_features(
        project,
        home,
        &previous,
        &kinds.features,
        lunar_declarations.as_ref(),
    )?;
    let deferred = closure(
        &catalog,
        project,
        &kinds.plugins,
        &loaded,
        false,
        &mut plan,
        &mut notes,
    )?;

    // A row that lunar.lock still has for a vendor added here was never
    // checked: it approves nothing.
    unread.extend(plan[updated..].iter().map(|p| p.id.clone()));

    // 3. Where each added clone goes; the clones that exist must be the
    // vendor's.
    place(project, None, &mut plan[updated..])?;
    for planned in &plan {
        if planned.dir.exists() {
            existing_clone(&tmp, planned)?;
        }
    }
    let targets: BTreeMap<String, String> = plan
        .iter()
        .map(|p| (p.id.clone(), p.release.commit.clone()))
        .collect();
    let mut candidate = project.clone();
    for entry in &mut candidate.config.vendors {
        if let Some(planned) = plan[..updated].iter().find(|p| p.id == entry.id) {
            entry.tag = Some(planned.release.tag.clone());
        }
    }
    candidate
        .config
        .vendors
        .extend(plan[updated..].iter().map(Planned::entry));
    // The other vendors' rows must be current before anything is fetched.
    vendor::rows_current(&candidate, &previous, &targets)?;

    // 4. The change to lunar.toml, before anything is fetched.
    let edit = update_change(&project_file, &read, &plan, &before, updated, &candidate)?;

    // 5. Fetch each release, check what it declares, then import it into
    // its clone.
    let mut created = Created::default();
    fetch_and_import(&tmp, sources.remotes, &plan, &mut created)?;

    // 6. The candidate lock, checked, through the trust gate.
    let mut candidate_lock = match vendor::lock_candidate(
        &candidate,
        &tmp,
        &LockMode::Only {
            targets: &targets,
            removed: None,
            unread: &unread,
        },
        sources.remotes,
    ) {
        Ok(found) => found,
        Err(err) => return Err(nothing_written(err, &plan, &created)),
    };
    deferred_met(&deferred, &candidate_lock.declared)
        .map_err(|err| nothing_written(err, &plan, &created))?;
    let lunar_now = candidate_lock.declared.get(LUNAR_VENDOR);
    hook_notes(lunar_now.map(Vec::as_slice), &plan, &mut notes);
    let mut shown = String::new();
    for (planned, previous) in plan[..updated].iter().zip(&before) {
        shown.push_str(&update_line(
            planned,
            previous,
            created.contains(&planned.dir),
        ));
    }
    for planned in &plan[updated..] {
        shown.push_str(&plan_line(planned, created.contains(&planned.dir)));
    }
    for skipped in &report.skipped {
        shown.push_str(&format!(
            "note: vendor {} is skipped: {}\n",
            skipped.id, skipped.reason
        ));
    }
    for note in &notes {
        shown.push_str(&format!("note: {note}\n"));
    }
    candidate_lock.notes = format!("{shown}{}", candidate_lock.notes);
    let trust_before = fs::read(project.root.join(TRUST_FILE)).ok();
    let saved = vendor::save_candidate(&project.root, &candidate_lock, confirmer, &mut || {
        fault(Fault::BeforeLock)
    });
    let mut written = Vec::new();
    let trust_written = fs::read(project.root.join(TRUST_FILE)).ok() != trust_before;
    if trust_written {
        written.push(TRUST_FILE.to_string());
    }
    let missing: &[&str] = if edit.is_some() {
        &[LOCK_FILE, PROJECT_FILE]
    } else {
        &[LOCK_FILE]
    };
    // lunar.lock written without the `features = true` that was confirmed:
    // the rest is written, so that only the flag is left to add.
    let mut features_left = None;
    match saved {
        Ok(true) => written.push(LOCK_FILE.to_string()),
        Ok(false) => {}
        Err(err) if err.is::<FeaturesNotWritten>() => {
            written.push(LOCK_FILE.to_string());
            features_left = Some(err);
        }
        Err(err) if trust_written => {
            return Err(incomplete(
                err,
                &written,
                missing,
                "run the same command again: the clones keep what was fetched".to_string(),
                vec![crate::infra::error::invocation_or(|| {
                    "lunar vendor update".to_string()
                })],
            ));
        }
        Err(err) => return Err(nothing_written(err, &plan, &created)),
    }

    // 7. lunar.toml, if nobody changed it since it was read.
    if let Some(edit) = &edit {
        if let Err(err) = fault(Fault::BeforeToml).and_then(|()| edit.write(&project_file, &read)) {
            let (hint, next) = toml_by_hand(&edit.manual, &plan, &created);
            return Err(toml_incomplete(
                err,
                &written,
                features_left.as_ref(),
                hint,
                next,
            ));
        }
        written.push(PROJECT_FILE.to_string());
    }

    // 8. Check out the clones that this run created; the others are the
    // user's, an updated vendor's clone included.
    let next = checkouts(
        &tmp,
        &plan,
        &mut created,
        &written,
        &mut notes,
        features_left,
    )?;
    report.updated = plan[..updated]
        .iter()
        .zip(before)
        .map(|(p, previous)| UpdatedVendor {
            id: p.id.clone(),
            index: p.index.clone(),
            url: p.url.clone(),
            previous_tag: previous.tag,
            tag: p.release.tag.clone(),
            previous_commit: previous.commit,
            commit: p.release.commit.clone(),
            local: p.local.clone(),
            created: created.contains(&p.dir),
            changes: previous.changes,
        })
        .collect();
    report.added = plan[updated..]
        .iter()
        .map(|p| super::added_vendor(p, &created))
        .collect();
    report.notes = notes;
    report.written = written;
    report.next = next;
    Ok(report)
}

/// The commit that `refs/tags/<tag>` of the clone `dir` peels to.
fn tag_commit(tmp: &Path, dir: &Path, tag: &str) -> Option<String> {
    if !dir.join(".git").exists() {
        return None;
    }
    git::clone_output(
        tmp,
        dir,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/tags/{tag}^{{commit}}"),
        ],
    )
    .ok()
    .map(|out| String::from_utf8_lossy(&out).trim().to_string())
}

/// Checks out the clones of `plan` that this run created; the commands
/// for the others, then `lunar plugin fetch` when a vendor of the plan has
/// a Rust plugin. A created directory that is no longer the one this run
/// created ([`Created::unchanged`]) is not checked out: it leaves
/// `created`, and its command comes with a note in `notes`. A checkout
/// that fails is `vendor.incomplete`. With `features_left`, the save
/// before wrote lunar.lock but not `features = true`
/// ([`FeaturesNotWritten`]): `vendor.incomplete` too, whose `next` has
/// the commands that add the flag first, then every other command.
pub(super) fn checkouts(
    tmp: &Path,
    plan: &[Planned],
    created: &mut Created,
    written: &[String],
    notes: &mut Vec<String>,
    features_left: Option<anyhow::Error>,
) -> Result<Vec<String>> {
    let mut next = Vec::new();
    let mut failed = Vec::new();
    for planned in plan {
        let command = checkout_command(planned);
        if !created.contains(&planned.dir) {
            next.push(command);
            continue;
        }
        if !created.unchanged(&planned.dir) {
            created.forget(&planned.dir);
            notes.push(format!(
                "the directory {} that this run created for vendor {} was replaced meanwhile, so it was not checked out: check what it is before you run `{command}`",
                super::shown(&planned.dir),
                planned.id
            ));
            next.push(command);
            continue;
        }
        let done = fault(Fault::Checkout).and_then(|()| {
            git::clone_output(
                tmp,
                &planned.dir,
                &["checkout", "-q", "--detach", &planned.release.commit],
            )
            .map(drop)
        });
        if done.is_err() {
            failed.push(command);
        }
    }
    if !failed.is_empty() {
        let clones = if failed.len() == 1 {
            "a new clone"
        } else {
            "new clones"
        };
        let (grants, hint, but) = match &features_left {
            Some(left) => {
                let (hint, grants) = super::features_to_add(left);
                (
                    grants,
                    format!("{hint}; then check the clones out by hand with the other commands"),
                    format!("but {} was not, and", super::FEATURES_UNWRITTEN),
                )
            }
            None => (
                Vec::new(),
                "check the clones out by hand with the commands of `next`".to_string(),
                "but".to_string(),
            ),
        };
        let mut details = ErrorDetails::new("vendor.incomplete")
            .exit_code(crate::infra::report::EXIT_FAILURE)
            .hint(hint);
        for command in grants.iter().chain(&failed).chain(&next) {
            details = details.next(command.clone());
        }
        let message = format!(
            "{} were written, {but} {clones} could not be checked out; run:\n{}",
            written.join(", "),
            grants
                .iter()
                .chain(&failed)
                .map(|c| format!("  {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        return Err(match features_left {
            Some(left) => left.context(message),
            None => anyhow::anyhow!(message),
        }
        .coded(details));
    }
    let rust = plan.iter().any(|p| {
        p.release
            .row
            .plugins
            .iter()
            .any(|plugin| plugin.entry == Some(EntryKind::Cargo))
    });
    if rust {
        next.push("lunar plugin fetch".to_string());
    }
    if let Some(left) = features_left {
        return Err(features_incomplete(left, written, next));
    }
    Ok(next)
}

/// The change of lunar.toml for `lunar vendor update`: the new `tag` of
/// each updated entry whose tag changes, and the added entries; `None`
/// when nothing changes.
fn update_change(
    path: &Path,
    read: &str,
    plan: &[Planned],
    before: &[Previous],
    updated: usize,
    candidate: &Project,
) -> Result<Option<TomlChange>> {
    let mut edits = Vec::new();
    let mut manual = String::new();
    for (planned, previous) in plan[..updated].iter().zip(before) {
        if planned.release.tag == previous.tag {
            continue;
        }
        let value = quoted(&planned.release.tag);
        edits.push(lunar_style::Edit::SetInItem {
            path: vec!["vendor".to_string()],
            key: "id".to_string(),
            equals: planned.id.clone(),
            item_path: vec!["tag".to_string()],
            value: value.clone(),
        });
        manual.push_str(&format!(
            "in the entry of vendor {} of the vendor list of {PROJECT_FILE}, replace the tag:\n\n    tag = {value},\n\n",
            planned.id
        ));
    }
    let added: Vec<VendorEntry> = plan[updated..].iter().map(Planned::entry).collect();
    if !added.is_empty() {
        edits.push(lunar_style::Edit::Append {
            path: vec!["vendor".to_string()],
            items: added.iter().map(inline).collect(),
        });
        manual.push_str(&format!(
            "add to the vendor list of {PROJECT_FILE}:\n\n{}",
            added.iter().map(expanded).collect::<String>()
        ));
    }
    if edits.is_empty() {
        return Ok(None);
    }
    TomlChange::new(
        path,
        read,
        &edits,
        manual,
        &candidate.config.vendors,
        "lunar vendor update",
    )
    .map(Some)
}

/// The line of an updated vendor that the trust gate shows above the
/// changes, with the differences of its plugins.
fn update_line(planned: &Planned, previous: &Previous, created: bool) -> String {
    let mut out = format!(
        "update vendor {}: {} from tag {} to tag {}, commit {} to {}, clone {} ({})\n",
        planned.id,
        planned.url,
        previous.tag,
        planned.release.tag,
        previous.commit.as_deref().unwrap_or("(not locked)"),
        planned.release.commit,
        planned.local,
        if created {
            "new"
        } else {
            "exists, not checked out"
        }
    );
    if !previous.changes.is_empty() {
        out.push_str(&format!(
            "  differences, as index {} lists the releases:\n",
            planned.index
        ));
    }
    for change in &previous.changes {
        out.push_str(&format!("    {change}\n"));
    }
    out
}

/// What changes from the release `old` to `new`, as the index rows give
/// it: the `requires` of the vendor and its members, and per plugin its
/// permission, hooks, profile keys, commands and `requires`.
fn differences(old: &DerivedRelease, new: &DerivedRelease) -> Vec<String> {
    let mut out = Vec::new();
    let requires = |row: &DerivedRelease| -> Vec<(String, String)> {
        std::iter::once((row.name.clone(), deps(&row.requires)))
            .take(1)
            .map(|(_, deps)| (String::new(), deps))
            .chain(
                row.members
                    .iter()
                    .map(|m| (format!("member {}", m.id), deps(&m.requires))),
            )
            .collect()
    };
    let (was, now) = (requires(old), requires(new));
    let owners: BTreeSet<&String> = was.iter().chain(&now).map(|(owner, _)| owner).collect();
    for owner in owners {
        let find = |list: &[(String, String)]| {
            list.iter()
                .find(|(o, _)| o == owner)
                .map(|(_, deps)| deps.clone())
                .unwrap_or_else(|| "[]".to_string())
        };
        let (a, b) = (find(&was), find(&now));
        if a != b {
            let whose = if owner.is_empty() {
                String::new()
            } else {
                format!("{owner}: ")
            };
            out.push(format!("{whose}requires {a} -> {b}"));
        }
    }
    let names: BTreeSet<&String> = old
        .plugins
        .iter()
        .chain(&new.plugins)
        .map(|p| &p.name)
        .collect();
    for name in names {
        let a = old.plugins.iter().find(|p| &p.name == name);
        let b = new.plugins.iter().find(|p| &p.name == name);
        match (a, b) {
            (None, Some(b)) => out.push(format!("new plugin {name}: {}", plugin_summary(b))),
            (Some(_), None) => out.push(format!("plugin {name} is gone")),
            (Some(a), Some(b)) => {
                if a.permission != b.permission {
                    out.push(format!(
                        "plugin {name}: permission {} -> {}",
                        a.permission.as_str(),
                        b.permission.as_str()
                    ));
                }
                let lists: [(&str, Vec<String>, Vec<String>); 4] = [
                    ("hooks", stages(a), stages(b)),
                    ("profile keys", a.keys.clone(), b.keys.clone()),
                    ("commands", a.commands.clone(), b.commands.clone()),
                    ("requires", plugin_requires(a), plugin_requires(b)),
                ];
                for (what, x, y) in lists {
                    if x != y {
                        out.push(format!(
                            "plugin {name}: {what} [{}] -> [{}]",
                            x.join(", "),
                            y.join(", ")
                        ));
                    }
                }
            }
            (None, None) => {}
        }
    }
    if out.is_empty() {
        out.push("no differences in plugins or requires".to_string());
    }
    out
}

fn stages(plugin: &DerivedPlugin) -> Vec<String> {
    plugin.hooks.iter().map(ToString::to_string).collect()
}

fn plugin_requires(plugin: &DerivedPlugin) -> Vec<String> {
    plugin
        .requires
        .iter()
        .map(|entry| {
            let what = match (&entry.plugin, &entry.feature) {
                (Some(plugin), _) => format!("plugin {plugin}"),
                (None, Some(feature)) => format!("feature {feature}"),
                (None, None) => "nothing".to_string(),
            };
            if entry.optional {
                format!("{what} (optional)")
            } else {
                what
            }
        })
        .collect()
}

/// The permission, hooks, keys and commands of a plugin, in one line.
fn plugin_summary(plugin: &DerivedPlugin) -> String {
    let mut parts = vec![format!("permission {}", plugin.permission.as_str())];
    for (what, list) in [
        ("hooks", stages(plugin)),
        ("profile keys", plugin.keys.clone()),
        ("commands", plugin.commands.clone()),
        ("requires", plugin_requires(plugin)),
    ] {
        if !list.is_empty() {
            parts.push(format!("{what} [{}]", list.join(", ")));
        }
    }
    parts.join(", ")
}

/// `requires` as a list of vendor IDs, marked as lunar.toml readers know
/// them.
fn deps(requires: &[VendorDep]) -> String {
    let items: Vec<String> = requires
        .iter()
        .map(|dep| match dep {
            VendorDep::Hard(id) => id.clone(),
            VendorDep::Optional(opt) => format!("{} (optional)", opt.id),
            VendorDep::Plugins(dep) if dep.optional => {
                format!("{} (without features, optional)", dep.id)
            }
            VendorDep::Plugins(dep) => format!("{} (without features)", dep.id),
        })
        .collect();
    format!("[{}]", items.join(", "))
}

/// A `requires` entry with `features = false` of a listed vendor, read at
/// its locked commit.
struct Requirement {
    /// The entry of lunar.toml whose repository declares it.
    entry: String,
    /// The vendor that declares it (the entry, or a member of `lunar`).
    by: String,
    /// The vendor without features that it names.
    id: String,
    optional: bool,
}

/// The `requires` entries with `features = false` of every vendor locked
/// at one commit of `project` (members of `lunar` included) but the entry
/// `except`, read at the commits of `previous`.
fn requirements(
    project: &Project,
    previous: &Lock,
    tmp: &Path,
    except: &str,
) -> Result<Vec<Requirement>> {
    let mut out = Vec::new();
    for entry in project.config.single_vendors() {
        if entry.id != except {
            out.extend(entry_requirements(project, previous, tmp, entry)?);
        }
    }
    Ok(out)
}

/// The `requires` entries with `features = false` of the entry `entry`
/// (of its members too, for a repository with features: `lunar`, or an
/// entry whose locked commit sets `namespace` or whose vendor.toml there
/// does not parse, read once trust.toml has the URL that lunar.lock
/// locked it from with `features = true`), read at its commit of
/// `previous`; none without a row. A missing clone or commit is said
/// first, as [`vendor::locked_commit_of`] says it: nothing can be read.
fn entry_requirements(
    project: &Project,
    previous: &Lock,
    tmp: &Path,
    entry: &VendorEntry,
) -> Result<Vec<Requirement>> {
    let mut out = Vec::new();
    let Some(row) = previous.vendor(&entry.id) else {
        return Ok(out);
    };
    let local = vendor::entry_dir(project, entry);
    let read = |what: &str| {
        format!(
            "the requires of vendor {} are read at its locked commit {} ({what})",
            entry.id, row.commit
        )
    };
    vendor::locked_present(tmp, &local, &row.commit)?;
    // A kind that cannot be read with the clone and the commit there (a
    // vendor.toml that does not parse) is taken as a repository with
    // features.
    let features =
        entry.id == LUNAR_VENDOR || vendor::locked_kind(tmp, &local, &row.commit) != Some(false);
    if features {
        vendor::locked_features_trusted(project, entry, &row.url)?;
        let declarations =
            crate::plugin::vendor::declared(tmp, &local, &entry.id, &row.commit, || Ok(Vec::new()))
                .with_context(|| read("the vendors of its repository"))?;
        out.extend(
            declarations
                .plugin_vendor_deps
                .into_iter()
                .map(|dep| Requirement {
                    entry: entry.id.clone(),
                    by: dep.declared_by,
                    id: dep.id,
                    optional: dep.optional,
                }),
        );
    } else {
        let (manifest, _) = crate::plugin::vendor::declared_featureless(
            tmp,
            &local,
            &entry.id,
            &row.commit,
            || Ok(Vec::new()),
        )
        .with_context(|| read("its vendor.toml"))?;
        out.extend(manifest.requires.iter().filter_map(|dep| match dep {
            VendorDep::Plugins(dep) => Some(Requirement {
                entry: entry.id.clone(),
                by: entry.id.clone(),
                id: dep.id.clone(),
                optional: dep.optional,
            }),
            _ => None,
        }));
    }
    Ok(out)
}

/// `lunar vendor remove`: takes the entry `id` out of lunar.toml and its
/// rows (and its plugins' rows) out of lunar.lock; the other vendors keep
/// their locked commits. `lunar` and a vendor that another listed vendor
/// hard-requires are refused. The clone and trust.toml stay.
pub fn remove(
    project: &Project,
    home: &Home,
    id: &str,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
) -> Result<RemoveReport> {
    remove_with(project, home, id, confirmer, &Remotes::default())
}

/// [`remove`] that checks the commits of the repositories with features
/// on the remotes of `remotes` (their URLs themselves, but in this crate's
/// tests).
pub(crate) fn remove_with(
    project: &Project,
    home: &Home,
    id: &str,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
    remotes: &Remotes,
) -> Result<RemoveReport> {
    if id == LUNAR_VENDOR {
        return Err(argument_invalid(format!(
            "vendor {LUNAR_VENDOR} cannot be removed: every project has the vendor with features"
        ))
        .with_at(location(PROJECT_FILE, None, Some("vendor")))
        .with_hint(
            "remove the vendors without features that the project does not need; lunar stays",
        )
        .with_next("lunar vendor show")
        .into());
    }
    let Some(entry) = project.config.vendor(id) else {
        return Err(
            argument_invalid(format!("{PROJECT_FILE} lists no vendor {id}"))
                .with_at(location(PROJECT_FILE, None, Some("vendor")))
                .with_hint("name a vendor that lunar.toml lists")
                .with_next("lunar vendor show")
                .into(),
        );
    };
    let tmp = home.tmp_dir()?;
    let project_file = project.root.join(PROJECT_FILE);
    let read = fs::read_to_string(&project_file)
        .with_context(|| format!("cannot read {}", project_file.display()))?;
    let previous = Lock::load(&project.root)?;
    let mut candidate = project.clone();
    candidate.config.vendors.retain(|v| v.id != id);
    let none = BTreeMap::new();
    // The other vendors' rows must be current: they are read at their
    // locked commits.
    vendor::rows_current(&candidate, &previous, &none)?;

    // Who requires it, read at the locked commits; its own clone is not
    // read for that.
    let requirements = requirements(project, &previous, &tmp, id)?;
    let required_by: Vec<&Requirement> = requirements
        .iter()
        .filter(|r| r.id == id && !r.optional)
        .collect();
    if let Some(first) = required_by.first() {
        let who: Vec<String> = required_by
            .iter()
            .map(|r| {
                if r.by == r.entry {
                    format!("vendor {}", r.by)
                } else {
                    format!("vendor {} (of the repository of {})", r.by, r.entry)
                }
            })
            .collect();
        let mut err = ConfigError::new(format!(
            "vendor {id} cannot be removed: {} {} it ({{ id = \"{id}\", features = false }} at the locked commit); nothing was written",
            who.join(", "),
            if who.len() == 1 { "requires" } else { "require" }
        ))
        .with_at(location(PROJECT_FILE, None, Some("vendor")))
        .with_code("vendor.dependency_invalid")
        .with_hint("remove the vendors that require it first, or keep it");
        err = if first.entry == LUNAR_VENDOR {
            err.with_next("lunar vendor show")
        } else {
            err.with_next(format!("lunar vendor remove {}", first.entry))
        };
        return Err(err.into());
    }

    // The change to lunar.toml, before anything is written.
    let edit = TomlChange::new(
        &project_file,
        &read,
        &[lunar_style::Edit::RemoveItem {
            path: vec!["vendor".to_string()],
            key: "id".to_string(),
            equals: id.to_string(),
        }],
        format!(
            "remove the entry of vendor {id} from the vendor list of {PROJECT_FILE}:\n\n{}",
            expanded(entry)
        ),
        &candidate.config.vendors,
        &format!("lunar vendor remove {id}"),
    )?;

    // What it required that nothing else requires any more, read from its
    // own clone: one that cannot be read is only a note.
    let mut notes = Vec::new();
    let own = match entry_requirements(project, &previous, &tmp, entry) {
        Ok(own) => own,
        Err(err) => {
            notes.push(format!(
                "the requires of vendor {id} could not be read ({err:#}); the vendors that only it required are not named"
            ));
            Vec::new()
        }
    };
    let unrequired: Vec<String> = own
        .iter()
        .map(|r| r.id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|dep| candidate.config.vendor(dep).is_some())
        .filter(|dep| !requirements.iter().any(|r| &r.id == dep && &r.entry != dep))
        .collect();
    let dir = vendor::entry_dir(project, entry);
    notes.extend(unrequired.iter().map(|dep| {
        format!(
            "vendor {dep} stays listed, but nothing requires it any more now that {id} is gone: lunar vendor remove {dep}"
        )
    }));
    notes.push(format!(
        "the clone {} and the trust.toml entry of {} stay as they are",
        dir.display(),
        entry.url
    ));

    let mut candidate_lock = vendor::lock_candidate(
        &candidate,
        &tmp,
        &LockMode::Only {
            targets: &none,
            removed: Some(id),
            unread: &BTreeSet::new(),
        },
        remotes,
    )?;
    let mut shown = format!(
        "remove vendor {id} ({}): its rows and its plugins' rows leave lunar.lock\n",
        entry.url
    );
    for note in &notes {
        shown.push_str(&format!("note: {note}\n"));
    }
    candidate_lock.notes = format!("{shown}{}", candidate_lock.notes);
    let trust_before = fs::read(project.root.join(TRUST_FILE)).ok();
    let saved = vendor::save_candidate(&project.root, &candidate_lock, confirmer, &mut || {
        fault(Fault::BeforeLock)
    });
    let mut written = Vec::new();
    let trust_written = fs::read(project.root.join(TRUST_FILE)).ok() != trust_before;
    if trust_written {
        written.push(TRUST_FILE.to_string());
    }
    let mut features_left = None;
    match saved {
        Ok(true) => written.push(LOCK_FILE.to_string()),
        Ok(false) => {}
        Err(err) if err.is::<FeaturesNotWritten>() => {
            written.push(LOCK_FILE.to_string());
            features_left = Some(err);
        }
        Err(err) if trust_written => {
            return Err(incomplete(
                err,
                &written,
                &[LOCK_FILE, PROJECT_FILE],
                "run the same command again".to_string(),
                vec![crate::infra::error::invocation_or(|| {
                    format!("lunar vendor remove {id}")
                })],
            ));
        }
        Err(err) => {
            return Err(err.context(format!(
                "nothing was written; {PROJECT_FILE}, {LOCK_FILE} and {TRUST_FILE} are as they were"
            )));
        }
    }
    if let Err(err) = fault(Fault::BeforeToml).and_then(|()| edit.write(&project_file, &read)) {
        let (hint, next) = toml_by_hand(&edit.manual, &[], &Created::default());
        return Err(toml_incomplete(
            err,
            &written,
            features_left.as_ref(),
            hint,
            next,
        ));
    }
    written.push(PROJECT_FILE.to_string());
    if let Some(err) = features_left {
        return Err(features_incomplete(err, &written, Vec::new()));
    }
    Ok(RemoveReport {
        schema_version: REMOVE_SCHEMA_VERSION,
        id: id.to_string(),
        url: entry.url.clone(),
        local: entry.local.clone(),
        unrequired,
        notes,
        written,
    })
}
