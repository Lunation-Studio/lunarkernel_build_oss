// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::allow;
use crate::build::feature::MANIFEST_FILE;
use crate::build::index::VendorIndex;
use crate::build::manifest::V2Feature;
use crate::build::manifest::manifest::OriginKind;
use crate::build::manifest::render::{KCONFIG_FILE, contrib_dir};
use crate::build::manifest::{self, CheckOptions, KernelCheck, ParsedFeature, Subsystem};
use crate::build::problem::{Level, Problem, codes, line_of};
use crate::build::release::PrivateFeature;
use crate::build::vendor_manifest::{
    VENDOR_FILE, VendorDep, VendorManifest, Visibility, VisibilitySource, member_file,
};
use crate::config::lock::{FROM_PROJECT, Lock, LockedVendor};
use crate::config::{Project, Repo, VendorEntry};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::git;
use crate::infra::home::Home;
use crate::source::fetch::bare_repo_path;
use crate::source::kconfig::KernelSymbols;
use crate::source::version::Date;

pub const VENDOR_BRANCH: &str = "main";

/// The local clone of the lunar vendor. The features and their index come
/// from the lunar vendor alone, so the index, `explain`, `publish`, `dev`
/// and the device gaps read this clone on purpose; plugins come from it and
/// from each vendor without features, read at its locked commit; the
/// vendors locked per KMI branch hold module groups only
/// ([`crate::build::branch_vendor`]).
pub fn local_dir(project: &Project) -> PathBuf {
    entry_dir(project, project.config.lunar_vendor())
}

pub fn entry_dir(project: &Project, entry: &VendorEntry) -> PathBuf {
    local_path(project, &entry.local)
}

/// The directory `local` (a vendor's `local` of lunar.toml) of `project`,
/// absolute; its `..` parts are left to the system, which resolves them
/// after any link, so that every reader and writer of a clone finds the
/// same directory.
pub(crate) fn local_path(project: &Project, local: &str) -> PathBuf {
    let path = project.root.join(local);
    std::path::absolute(&path).unwrap_or(path)
}

fn require_clone(local: &Path) -> Result<()> {
    if local.join(".git").exists() {
        Ok(())
    } else {
        Err(anyhow!(
            "the local vendor clone {} does not exist or is not a git repository (the vendor's local in lunar.toml)",
            local.display()
        )
        .coded(
            ErrorDetails::new("vendor.directory_invalid")
                .at(crate::infra::error::location("lunar.toml", None, Some("vendor.local")))
                .hint("clone the vendor repository into the vendor's local directory and retry")
                .next("lunar vendor show"),
        ))
    }
}

fn head(tmp: &Path, local: &Path, rev: &str) -> Option<String> {
    git::run_in(
        tmp,
        local,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
    )
    .ok()
}

pub(crate) fn dirty_files(tmp: &Path, local: &Path) -> Result<Vec<String>> {
    Ok(git::run_in(
        tmp,
        local,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .lines()
    .map(|line| line.trim_end().to_string())
    .filter(|line| !line.is_empty())
    .collect())
}

/// The output of `lunar vendor lock`: the vendors locked at one commit
/// (`lunar` first, then the vendors without features), then the vendors of
/// source repositories, locked per KMI branch.
#[derive(Debug, Clone, Serialize)]
pub struct VendorLockReport {
    pub schema_version: u32,
    pub vendors: Vec<LockedVendorReport>,
    /// The vendors that lunar.lock locked but lunar.toml no longer lists:
    /// their entries, groups and plugins are gone from the lock.
    pub removed: Vec<String>,
}

/// One vendor of [`VendorLockReport`].
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum LockedVendorReport {
    /// A vendor locked at one commit: `lunar` or a vendor without
    /// features.
    Single(VendorLockResult),
    Branches(crate::build::branch_vendor::BranchVendorLock),
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorLockResult {
    pub id: String,
    pub url: String,
    pub local: String,
    /// The branch of the local clone that the commit was taken from; left
    /// out for an entry with a tag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<&'static str>,
    /// The tag of the entry, whose commit was locked; left out without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub commit: String,
    pub previous: Option<String>,
    pub changed: bool,
    pub dirty: bool,
    pub dirty_files: Vec<String>,
    pub warnings: Vec<String>,
    /// The plugins that vendor.toml declares at the locked commit, as the
    /// lock records them.
    pub plugins: Vec<crate::config::lock::LockedPlugin>,
    /// The declared plugins that the project's plugins of the same name
    /// override: not locked, so they need no trust.
    pub overridden: Vec<crate::plugin::vendor::Shadowed>,
}

/// A confirmer that shows `notes` above the changes it is asked about.
struct WithNotes<'a> {
    inner: &'a dyn crate::config::trust::Confirmer,
    notes: String,
}

impl crate::config::trust::Confirmer for WithNotes<'_> {
    fn ask(&self, shown: &str, question: &str) -> bool {
        self.inner.ask(&format!("{}{shown}", self.notes), question)
    }
}

/// Locks every vendor locked at one commit (`lunar`, then each vendor
/// without features in ID order) at the `main` of its local clone with the
/// plugins its vendor.toml declares, and every vendor of a source
/// repository per KMI branch ([`crate::build::branch_vendor::lock`]), drops
/// the vendors lunar.toml no longer lists, and saves the lock once, through
/// the trust gate. Nothing is written when a check fails.
pub fn lock(project: &Project, home: &Home) -> Result<VendorLockReport> {
    let confirmer = crate::config::trust::confirmer();
    lock_confirmed_by(project, home, confirmer.as_deref())
}

/// [`lock`] whose changes `confirmer` confirms in place of the terminal's
/// (none: they are refused or written as without a terminal).
pub fn lock_confirmed_by(
    project: &Project,
    home: &Home,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
) -> Result<VendorLockReport> {
    lock_with(project, home, confirmer, &crate::index::Remotes::default())
}

/// [`lock_confirmed_by`] that checks the commits of the repositories with
/// features on the remotes of `remotes` (their URLs themselves, but in
/// this crate's tests).
pub(crate) fn lock_with(
    project: &Project,
    home: &Home,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
    remotes: &crate::index::Remotes,
) -> Result<VendorLockReport> {
    let tmp = home.tmp_dir()?;
    let candidate = lock_candidate(project, &tmp, &LockMode::All, remotes)?;
    let trust_file = crate::config::trust::Trust::path(&project.root);
    let trust_before = fs::read(&trust_file).ok();
    match save_candidate(&project.root, &candidate, confirmer, &mut || Ok(())) {
        Ok(_) => Ok(candidate.report),
        // lunar.lock was written, `features = true` was not: the same
        // error as when `vendor add` stops there.
        Err(err) if err.is::<crate::config::trust::FeaturesNotWritten>() => {
            let mut written = Vec::new();
            if fs::read(&trust_file).ok() != trust_before {
                written.push(crate::config::trust::TRUST_FILE.to_string());
            }
            written.push(crate::config::lock::LOCK_FILE.to_string());
            Err(crate::build::vendor_change::features_incomplete(
                err,
                &written,
                Vec::new(),
            ))
        }
        Err(err) => Err(err),
    }
}

/// The lock that `lunar vendor lock` would write, with what the trust gate
/// shows on its plugin rows and the rows of its repositories with
/// features, and the notes that go above it: computed and checked, not
/// written ([`save_candidate`]).
pub(crate) struct LockCandidate {
    pub(crate) lock: Lock,
    pub(crate) flags: crate::config::trust::LockFlags,
    /// `note:` lines for above the changes that a terminal confirms.
    pub(crate) notes: String,
    pub(crate) report: VendorLockReport,
    /// The vendor.toml files of each vendor of lunar.toml at the commit
    /// this lock takes, as read, by the ID of its entry: the root vendor
    /// and the members of a repository with features, the root vendor
    /// alone of a vendor without features.
    pub(crate) declared: BTreeMap<String, Vec<crate::build::vendor_manifest::IndexedVendor>>,
}

/// Saves `candidate` through the trust gate: a terminal's `confirmer`
/// sees its notes above the changes; without one they go to stderr.
/// `before_write` runs after the gate let it pass, before lunar.lock is
/// replaced; `true` when lunar.lock changed.
pub(crate) fn save_candidate(
    root: &Path,
    candidate: &LockCandidate,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
    before_write: &mut dyn FnMut() -> Result<()>,
) -> Result<bool> {
    let LockCandidate {
        lock, flags, notes, ..
    } = candidate;
    match confirmer {
        Some(inner) => lock.save_checked_then(
            root,
            Some(&WithNotes {
                inner,
                notes: notes.clone(),
            }),
            flags,
            before_write,
        ),
        None => {
            for line in notes.lines() {
                crate::infra::progress::line(line);
            }
            lock.save_checked_then(root, None, flags, before_write)
        }
    }
}

/// Which commits a candidate lock takes.
pub(crate) enum LockMode<'a> {
    /// `lunar vendor lock`: each vendor locked at one commit at the `main`
    /// of its local clone, or at the commit of its `tag`; each vendor of a
    /// source repository locked anew per KMI branch.
    All,
    /// The commands that change some vendors only (`vendor add`): the
    /// vendors of these IDs at these commits, which their local clones
    /// hold; every other vendor locked at one commit at the commit that
    /// lunar.lock locks, and the rows of the vendors of source
    /// repositories as lunar.lock has them. A vendor that is not a target
    /// and whose rows (its plugin rows too, `scope` aside) would change is
    /// `vendor.lock_mismatch`: `lunar vendor lock` comes first. `removed`
    /// is the vendor that `vendor remove` takes out, the only one whose
    /// rows may go. `unread` are targets whose commit of lunar.lock is not
    /// read for the old scope map: the command did not check trust.toml
    /// for it before the fetch, because nothing of it could be read then
    /// or nothing of it was needed.
    Only {
        targets: &'a std::collections::BTreeMap<String, String>,
        removed: Option<&'a str>,
        unread: &'a std::collections::BTreeSet<String>,
    },
}

/// Whether `lock` records a plugin with a `scope`: the candidate lock
/// reads the old commits for the old scope map only when the previous
/// lock and the new one both do ([`lock_candidate`]).
pub(crate) fn scoped(lock: &Lock) -> bool {
    lock.plugins.iter().any(|p| !p.scope.is_empty())
}

/// The candidate lock of the vendors of `project` in `mode`, read from the
/// local clones below `tmp`; nothing is written. The commits of the
/// repositories with features that need it are checked on the main
/// branch of their URLs, reached through `remotes`
/// ([`feature_rows_checked`]).
pub(crate) fn lock_candidate(
    project: &Project,
    tmp: &Path,
    mode: &LockMode,
    remotes: &crate::index::Remotes,
) -> Result<LockCandidate> {
    // The plugins the vendors declare are locked with their commits; their
    // permissions are trust changes like a new source. Those that the
    // project's plugins override are left out first, so they neither
    // conflict nor need trust.
    // They are read only when a vendor declares a plugin, and an error in
    // one of them says that it stops the lock.
    let own = || {
        crate::plugin::own_plugins(project).context(
            "the project's plugins are read to leave out the vendor plugins they override, and one of them is broken; fix or remove it, then lock again",
        )
    };
    let mut singles = Vec::new();
    // The vendor IDs of each repository with features read so far, in the
    // order of `feature_repositories`.
    let mut feature_vendors: Vec<Vec<String>> = Vec::new();
    // The IDs of the entries that are repositories with features, by the
    // vendor.toml of the commit each is locked at.
    let mut feature_repositories: Vec<String> = Vec::new();
    // What the project's vendor graph and `requires` are checked with: the
    // lunar vendor's commit and declarations, the vendors without features
    // and the plugin.toml of each of their plugins that the project
    // overrides, by vendor.
    let mut lunar = None;
    // The other repositories with features, each at the commit it is
    // about to be locked at: they join lunar's in the candidate index.
    let mut feature_parts: Vec<(&VendorEntry, PathBuf, String)> = Vec::new();
    // The vendors of every repository with features, for their
    // `requires`, which may name each other's.
    let mut feature_indexed: Vec<crate::build::vendor_manifest::IndexedVendor> = Vec::new();
    let mut nodes = Vec::new();
    // The entries read as vendors without features, by the commits they
    // are about to be locked at.
    let mut plugin_entries: Vec<&VendorEntry> = Vec::new();
    let mut shadowed = Vec::new();
    let mut declared = BTreeMap::new();
    // The lock is read first: a tag that moved since it was locked stops
    // the lock before anything else is read.
    let previous_lock = Lock::load(&project.root)?;
    if let LockMode::Only { targets, .. } = mode {
        rows_current(project, &previous_lock, targets)?;
    }
    // The cached indexes, read once, and only for an entry with a tag.
    let mut indexes = None;
    let mut index_notes = Vec::new();
    for entry in project.config.single_vendors() {
        let local = entry_dir(project, entry);
        require_clone(&local)?;
        if entry.tag.is_some() && indexes.is_none() {
            indexes = Some(crate::build::vendor_index::cached(project, tmp));
        }
        let ChosenCommit {
            commit,
            dirty_files,
            warnings,
        } = match mode {
            LockMode::All => chosen_commit(tmp, entry, &local, indexes.as_ref())?,
            LockMode::Only { targets, .. } => {
                let commit = match targets.get(&entry.id) {
                    Some(commit) => commit.clone(),
                    None => previous_lock
                        .vendor(&entry.id)
                        .map(|row| row.commit.clone())
                        .ok_or_else(|| lock_out_of_date(std::slice::from_ref(&entry.id)))?,
                };
                ChosenCommit {
                    commit,
                    dirty_files: Vec::new(),
                    warnings: Vec::new(),
                }
            }
        };
        if let Some(tag) = &entry.tag {
            // A target of the commands that change some vendors only takes
            // the commit that its index pins (and that the command
            // checked): its old commit is no moved tag. The other vendors
            // keep their locked commits, which are not checked against the
            // indexes again: that is `lunar vendor lock`'s.
            let checks = match mode {
                LockMode::All => TagChecks {
                    moved: true,
                    indexed: true,
                },
                LockMode::Only { targets, .. } => {
                    let target = targets.contains_key(&entry.id);
                    TagChecks {
                        moved: !target,
                        indexed: target,
                    }
                }
            };
            let indexes =
                indexes.get_or_insert_with(|| crate::build::vendor_index::cached(project, tmp));
            tag_checked(
                &previous_lock,
                indexes,
                entry,
                &local,
                tag,
                &commit,
                checks,
                &mut index_notes,
            )?;
        }
        if let Some(repo) = vendor_of_repository(&feature_repositories, &feature_vendors, &entry.id)
        {
            return Err(ConfigError::new(format!(
                "vendor {} of lunar.toml is also a vendor of the {repo} repository; vendor IDs are unique across every vendor",
                entry.id
            ))
            .with_at(crate::infra::error::location("lunar.toml", None, Some("vendor")))
            .with_code("vendor.manifest_invalid")
            .with_hint("give each vendor an ID of its own, in the vendor.toml that declares it and, for an entry, in lunar.toml")
            .with_next("lunar vendor show")
            .into());
        }
        // The kind of the commit about to be locked; one that cannot be
        // read is taken as a repository with features, whose reads then
        // say why.
        let features = entry.id == crate::config::LUNAR_VENDOR
            || locked_kind(tmp, &local, &commit) != Some(false);
        let declarations = if features {
            let declarations =
                crate::plugin::vendor::declared(tmp, &local, &entry.id, &commit, own)?;
            feature_repositories.push(entry.id.clone());
            let mut vendors = declarations.vendors.clone();
            if vendors.is_empty() {
                vendors.push(entry.id.clone());
            }
            feature_vendors.push(vendors);
            feature_indexed.extend(declarations.indexed.iter().cloned());
            declared.insert(entry.id.clone(), declarations.indexed.clone());
            if entry.id == crate::config::LUNAR_VENDOR {
                lunar = Some((local.clone(), commit.clone(), declarations.clone()));
            } else {
                feature_parts.push((entry, local.clone(), commit.clone()));
            }
            declarations
        } else {
            let (manifest, declarations) =
                crate::plugin::vendor::declared_featureless(tmp, &local, &entry.id, &commit, own)?;
            shadowed.extend(
                crate::plugin::vendor::shadowed_manifests(
                    tmp,
                    &local,
                    &commit,
                    &declarations.shadowed,
                )
                .into_iter()
                .map(|manifest| (entry.id.clone(), manifest)),
            );
            let root = crate::build::vendor_manifest::IndexedVendor {
                dir: String::new(),
                member_of: None,
                manifest: manifest.clone(),
            };
            declared.insert(entry.id.clone(), vec![root]);
            nodes.push(crate::build::vendor_graph::FeaturelessVendor::of(
                entry,
                &commit,
                manifest,
                declarations.clone(),
            ));
            plugin_entries.push(entry);
            declarations
        };
        crate::plugin::vendor::no_shadowed_scan(
            tmp,
            &local,
            &commit,
            &declarations.shadowed,
            None,
        )?;
        // A Rust plugin builds from its directory alone: a Cargo input
        // outside it stops the lock.
        crate::plugin::vendor::cargo_inputs_of_declared(tmp, &local, &commit, &declarations)?;
        singles.push((entry, local, commit, dirty_files, warnings, declarations));
    }
    // A vendor of lunar.toml that a repository with features read after
    // it also has.
    for (entry, ..) in &singles {
        if let Some(repo) = vendor_of_repository(&feature_repositories, &feature_vendors, &entry.id)
        {
            return Err(ConfigError::new(format!(
                "vendor {} of lunar.toml is also a vendor of the {repo} repository; vendor IDs are unique across every vendor",
                entry.id
            ))
            .with_at(crate::infra::error::location("lunar.toml", None, Some("vendor")))
            .with_code("vendor.manifest_invalid")
            .with_hint("give each vendor an ID of its own, in the vendor.toml that declares it and, for an entry, in lunar.toml")
            .with_next("lunar vendor show")
            .into());
        }
    }
    // The `requires` of the vendors with features, across their
    // repositories: entries that name no loaded vendor, and cycles.
    let resolution = crate::build::vendor_manifest::resolve(&feature_indexed);
    if !resolution.problems.is_empty() {
        return Err(crate::build::index::vendor_error(resolution.problems));
    }
    let all: Vec<crate::plugin::vendor::Declared> = singles
        .iter()
        .flat_map(|single| single.5.plugins.iter().cloned())
        .collect();
    // One name from two vendors is a conflict, whichever they are.
    crate::plugin::vendor::lock_entries(&all)?;
    // Two plugins that register one profile key would fail every build,
    // whichever vendors declare them: a build registers the keys of the
    // plugins of every vendor locked at one commit. Conflicts among the
    // project's own plugins are reported by `lunar check --all` and by
    // every build of a profile that writes a plugin key.
    if all.iter().any(|d| !d.manifest.keys.is_empty()) {
        crate::plugin::keys::Registry::of_declared(&own()?, &all)?;
    }
    let candidate = candidate_checked(
        project,
        tmp,
        lunar.as_ref(),
        &feature_parts,
        &plugin_entries,
        nodes,
        shadowed,
    )?;
    // What each declared plugin acts on in the vendors of another
    // repository with features, by `(from, name)`: recorded on its row, and
    // confirmed when it grows. Every declaration is computed with the
    // vendor that declares it, in the candidate index of every repository;
    // without one, lunar's repository is the only one with features and
    // there is no vendor without features, so no plugin acts on another
    // repository.
    let mut scopes: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    for declared in singles.iter().flat_map(|single| &single.5.plugins) {
        let scope = match &candidate {
            Some(index) => {
                crate::plugin::hook::lock_scope(index, &declared.vendor, &declared.manifest)
            }
            None if feature_parts.is_empty() && plugin_entries.is_empty() => Vec::new(),
            None => anyhow::bail!(
                "the scope of plugin {} of {} cannot be computed without the index of every repository",
                declared.manifest.name,
                declared.from
            ),
        };
        scopes.insert(
            (declared.from.clone(), declared.manifest.name.clone()),
            scope,
        );
    }
    let mut lock = previous_lock.clone();
    let mut notes = String::new();
    for note in index_notes {
        notes.push_str(&format!("note: {note}\n"));
    }
    let mut reports = Vec::new();
    for (entry, local, commit, dirty_files, warnings, declarations) in singles {
        let mut plugins = crate::plugin::vendor::lock_entries(&declarations.plugins)?;
        for plugin in &mut plugins {
            let Some(scope) = scopes.get(&(plugin.from.clone(), plugin.name.clone())) else {
                anyhow::bail!(
                    "the scope of plugin {} of {} was not computed",
                    plugin.name,
                    plugin.from
                );
            };
            plugin.scope = scope.clone();
        }
        for shadowed in &declarations.shadowed {
            notes.push_str(&format!("note: {}\n", shadowed.note()));
        }
        let previous = lock.vendor(&entry.id).map(|v| v.commit.clone());
        lock.set_vendor(LockedVendor {
            id: entry.id.clone(),
            url: entry.url.clone(),
            commit: commit.clone(),
            from: FROM_PROJECT.to_string(),
            branch: None,
            reference: None,
            tag: entry.tag.clone(),
        });
        lock.set_plugins(&format!("vendor:{}", entry.id), plugins.clone());
        reports.push(VendorLockResult {
            id: entry.id.clone(),
            url: entry.url.clone(),
            local: local.display().to_string(),
            branch: entry.tag.is_none().then_some(VENDOR_BRANCH),
            tag: entry.tag.clone(),
            changed: previous.as_deref() != Some(commit.as_str()),
            commit,
            previous,
            dirty: !dirty_files.is_empty(),
            dirty_files,
            warnings,
            plugins,
            overridden: declarations.shadowed,
        });
    }
    let removed = lock.retain_vendors(|id| project.config.vendor(id).is_some());
    let branch_vendors = match mode {
        LockMode::All => crate::build::branch_vendor::lock(project, tmp, &mut lock)?,
        // Their rows stay as lunar.lock has them (checked to agree with
        // lunar.toml above).
        LockMode::Only {
            targets, removed, ..
        } => {
            rows_unchanged(project, &previous_lock, &lock, targets, *removed)?;
            Vec::new()
        }
    };
    let mut memo = crate::build::provenance::ProvenanceMemo::default();
    let plugins = plugin_rows_checked(project, tmp, &previous_lock, &mut lock, &mut memo)?;
    let features = feature_rows_checked(
        project,
        tmp,
        &previous_lock,
        &lock,
        &feature_repositories,
        remotes,
        &mut memo,
    )?;
    // The repository of each vendor at the old commits and the new ones,
    // which an old scope is approved by: read when both locks record one.
    // The old commits of the targets in `unread` approve nothing.
    let none = std::collections::BTreeSet::new();
    let unread = match mode {
        LockMode::All => &none,
        LockMode::Only { unread, .. } => *unread,
    };
    let owners = if scoped(&previous_lock) && scoped(&lock) {
        crate::config::trust::Owners {
            old: crate::build::vendor_graph::owners_except(project, tmp, &previous_lock, unread),
            new: crate::build::vendor_graph::owners_at(project, tmp, &lock),
        }
    } else {
        // No old scope to approve, or no new one to need it.
        crate::config::trust::Owners {
            old: crate::config::trust::OwnerMap {
                rows: crate::config::trust::single_rows(&previous_lock),
                urls: std::collections::BTreeMap::new(),
            },
            new: crate::config::trust::OwnerMap {
                rows: crate::config::trust::single_rows(&lock),
                urls: std::collections::BTreeMap::new(),
            },
        }
    };
    Ok(LockCandidate {
        lock,
        flags: crate::config::trust::LockFlags {
            plugins,
            features,
            owners: Some(owners),
        },
        notes,
        report: VendorLockReport {
            schema_version: VENDOR_SCHEMA_VERSION,
            vendors: reports
                .into_iter()
                .map(LockedVendorReport::Single)
                .chain(branch_vendors.into_iter().map(LockedVendorReport::Branches))
                .collect(),
            removed,
        },
        declared,
    })
}

/// The repository with features among `repos` other than the entry `id`
/// itself whose vendors (`vendors`, in the order of `repos`) include the
/// vendor `id`.
fn vendor_of_repository<'r>(
    repos: &'r [String],
    vendors: &[Vec<String>],
    id: &str,
) -> Option<&'r str> {
    repos
        .iter()
        .zip(vendors)
        .find(|(repo, ids)| *repo != id && ids.iter().any(|v| v == id))
        .map(|(repo, _)| repo.as_str())
}

/// `vendor.lock_mismatch` for the vendors `ids`, whose rows of lunar.lock
/// a command that changes other vendors only would change.
fn lock_out_of_date(ids: &[String]) -> anyhow::Error {
    ConfigError::new(format!(
        "{} is out of date for {}: run `lunar vendor lock` first",
        crate::config::lock::LOCK_FILE,
        ids.join(", ")
    ))
    .with_at(crate::infra::error::location(
        crate::config::lock::LOCK_FILE,
        None,
        Some("vendor"),
    ))
    .with_code("vendor.lock_mismatch")
    .with_hint("lock every vendor of lunar.toml as it is now and review the change, then run the command again")
    .with_next("lunar vendor lock")
    .into()
}

/// Before [`LockMode::Only`] reads anything: every vendor of `project`
/// that is not one of `targets` must have its rows in `previous` as
/// lunar.toml declares it: a vendor locked at one commit one row of its
/// URL and tag, a vendor of a source repository rows that agree with its
/// URL and ref, one per KMI branch it was locked for.
pub(crate) fn rows_current(
    project: &Project,
    previous: &Lock,
    targets: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let mut stale = Vec::new();
    for entry in project.config.single_vendors() {
        if targets.contains_key(&entry.id) {
            continue;
        }
        let current = previous
            .vendor(&entry.id)
            .is_some_and(|row| row.url == entry.url && row.tag == entry.tag);
        if !current {
            stale.push(entry.id.clone());
        }
    }
    for entry in project.config.branch_vendors() {
        let rows: Vec<&LockedVendor> = previous
            .vendors
            .iter()
            .filter(|row| row.id == entry.id)
            .collect();
        let current = !rows.is_empty()
            && rows
                .iter()
                .all(|row| row.branch_declaration(&project.config).is_ok());
        if !current {
            stale.push(entry.id.clone());
        }
    }
    if stale.is_empty() {
        Ok(())
    } else {
        Err(lock_out_of_date(&stale))
    }
}

/// After [`LockMode::Only`] computed `candidate`: every vendor that is
/// not one of `targets` keeps its rows of `previous`, and its plugin rows
/// but for `scope` (a project plugin that overrides one since the lock,
/// say, changes them). That is every vendor of lunar.toml or of either
/// lock: a row of a vendor that lunar.toml no longer lists may go only
/// for `removed`.
fn rows_unchanged(
    project: &Project,
    previous: &Lock,
    candidate: &Lock,
    targets: &std::collections::BTreeMap<String, String>,
    removed: Option<&str>,
) -> Result<()> {
    let rows = |lock: &Lock, id: &str| {
        let from = format!("vendor:{id}");
        let vendors: Vec<LockedVendor> = lock
            .vendors
            .iter()
            .filter(|row| row.id == id)
            .cloned()
            .collect();
        let plugins: Vec<crate::config::lock::LockedPlugin> = lock
            .plugins
            .iter()
            .filter(|row| row.from == from)
            .map(|row| crate::config::lock::LockedPlugin {
                scope: Vec::new(),
                ..row.clone()
            })
            .collect();
        (vendors, plugins)
    };
    let ids: std::collections::BTreeSet<&str> = project
        .config
        .vendors
        .iter()
        .map(|entry| entry.id.as_str())
        .chain(previous.vendors.iter().map(|row| row.id.as_str()))
        .chain(candidate.vendors.iter().map(|row| row.id.as_str()))
        .collect();
    let stale: Vec<String> = ids
        .into_iter()
        .filter(|id| !targets.contains_key(*id) && Some(*id) != removed)
        .filter(|id| rows(previous, id) != rows(candidate, id))
        .map(str::to_string)
        .collect();
    if stale.is_empty() {
        Ok(())
    } else {
        Err(lock_out_of_date(&stale))
    }
}

/// The commit that `lunar vendor lock` takes for a vendor locked at one
/// commit, with what it found in the local clone.
struct ChosenCommit {
    commit: String,
    dirty_files: Vec<String>,
    warnings: Vec<String>,
}

/// The commit of the vendor `entry` locked at one commit, read from its
/// local clone `local`: the commit that `refs/tags/<tag>` peels to for an
/// entry with a tag (whatever its working tree and branch), else the
/// commit of its `main`, with a warning for a dirty working tree or a
/// clone that is not on `main`.
/// `indexes` are the cached indexes, read for an entry with a tag.
fn chosen_commit(
    tmp: &Path,
    entry: &VendorEntry,
    local: &Path,
    indexes: Option<&Result<crate::index::catalog::Catalog, String>>,
) -> Result<ChosenCommit> {
    if let Some(tag) = &entry.tag {
        let commit = head(tmp, local, &format!("refs/tags/{tag}")).ok_or_else(|| {
            let unread = Err("the indexes were not read".to_string());
            tag_missing(entry, local, tag, indexes.unwrap_or(&unread))
        })?;
        return Ok(ChosenCommit {
            commit,
            dirty_files: Vec::new(),
            warnings: Vec::new(),
        });
    }
    let commit = head(tmp, local, VENDOR_BRANCH).with_context(|| {
        format!(
            "the local clone {} of vendor {} has no {VENDOR_BRANCH} branch",
            local.display(),
            entry.id
        )
    })?;
    let dirty_files = dirty_files(tmp, local)?;
    let mut warnings = Vec::new();
    if !dirty_files.is_empty() {
        warnings.push(format!(
            "the local working tree of vendor {} has {} uncommitted change(s); the lock records the committed {VENDOR_BRANCH} only",
            entry.id,
            dirty_files.len()
        ));
    }
    if head(tmp, local, "HEAD").as_deref() != Some(commit.as_str()) {
        warnings.push(format!(
            "the local clone of vendor {} is not on {VENDOR_BRANCH}; locking the commit of {VENDOR_BRANCH}",
            entry.id
        ));
    }
    Ok(ChosenCommit {
        commit,
        dirty_files,
        warnings,
    })
}

/// `vendor.commit_missing` for the tag `tag` of `entry` that its local
/// clone `local` does not have, with the way to that release (not to the
/// latest one) that the cached `indexes` give.
fn tag_missing(
    entry: &VendorEntry,
    local: &Path,
    tag: &str,
    indexes: &Result<crate::index::catalog::Catalog, String>,
) -> anyhow::Error {
    let way = crate::build::vendor_index::tag_way(
        indexes,
        entry,
        local,
        tag,
        crate::build::vendor_index::TagAsker::Lock,
    );
    let mut err = ConfigError::new(format!(
        "the local clone {} of vendor {} has no tag {tag} (the vendor's tag in lunar.toml)",
        local.display(),
        entry.id
    ))
    .with_at(crate::infra::error::location(
        "lunar.toml",
        None,
        Some("vendor.tag"),
    ))
    .with_code("vendor.commit_missing")
    .with_exit_code(1)
    .with_hint(way.hint);
    for next in way.next {
        err = err.with_next(next);
    }
    err.into()
}

/// Which checks [`tag_checked`] makes.
#[derive(Debug, Clone, Copy)]
struct TagChecks {
    /// `vendor.tag_moved`.
    moved: bool,
    /// Against the cached indexes.
    indexed: bool,
}

/// Whether `a` and `b` name one repository: equal in the normalized form
/// of trust.toml, or as written when either has none.
fn same_repository(a: &str, b: &str) -> bool {
    match (
        crate::config::trust::normalize(a),
        crate::config::trust::normalize(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The checks of the commit `commit` of the tag `tag` of `entry` before it
/// is locked, with no network, as `checks` asks: `vendor.tag_moved` when
/// `previous` locked the same tag of the same repository at another
/// commit, `vendor.index_mismatch` when a cached index pins the tag to
/// another commit or two indexes disagree on it. A tag that no cached
/// index lists adds a note to `notes`.
#[expect(clippy::too_many_arguments, reason = "one entry with its context")]
fn tag_checked(
    previous: &Lock,
    indexes: &Result<crate::index::catalog::Catalog, String>,
    entry: &VendorEntry,
    local: &Path,
    tag: &str,
    commit: &str,
    checks: TagChecks,
    notes: &mut Vec<String>,
) -> Result<()> {
    use crate::build::vendor_index::{Pinned, disagreement, pinned};
    if let Some(old) = previous.vendor(&entry.id)
        && checks.moved
        && same_repository(&old.url, &entry.url)
        && old.tag.as_deref() == Some(tag)
        && old.commit != commit
    {
        let err = ConfigError::new(format!(
            "tag {tag} of vendor {} is commit {commit} in its local clone, but lunar.lock locked the tag at commit {}: the tag was moved",
            entry.id, old.commit
        ))
        .with_at(crate::infra::error::location(
            crate::config::lock::LOCK_FILE,
            None,
            Some("vendor"),
        ))
        .with_code("vendor.tag_moved");
        let listed = indexes.as_ref().ok().and_then(|c| c.by_url(&entry.url));
        return Err(match listed {
            Some(vendor) => err
                .with_hint(format!(
                    "{} lists the vendor: choose a release that the index checked",
                    vendor.listing()
                ))
                .with_next(format!("lunar vendor update {}", entry.id)),
            None => err
                .with_hint(
                    "no index in the cache lists the vendor: check a new tag of it yourself, write it as the vendor's tag in lunar.toml, then lock again (a new tag is not a move; its plugin rows are locked anew)",
                )
                .with_next("lunar vendor lock"),
        }
        .into());
    }
    if !checks.indexed {
        return Ok(());
    }
    match pinned(indexes, &entry.url, tag) {
        Pinned::Listed { vendor, release } => {
            if let Some(conflict) = &release.conflict {
                return Err(ConfigError::new(format!(
                    "vendor {}: index {} pins release {tag} of {} to commit {}, and index {} to commit {}; the tag {tag} of its local clone is commit {commit}",
                    entry.id,
                    vendor.index,
                    vendor.listing(),
                    release.commit,
                    conflict.index,
                    conflict.commit
                ))
                .with_at(crate::infra::error::location(
                    "lunar.toml",
                    None,
                    Some("vendor.tag"),
                ))
                .with_code("vendor.index_mismatch")
                .with_hint(format!(
                    "the indexes disagree on release {tag} (commit {} in index {}, commit {} in index {}): ask the maintainers of the indexes which commit is the release; until they agree, neither is taken",
                    release.commit, vendor.index, conflict.commit, conflict.index
                ))
                .with_next(format!("lunar vendor info {}", vendor.listing()))
                .into());
            }
            if let Some(why) = disagreement(vendor, release, commit) {
                return Err(ConfigError::new(format!(
                    "vendor {}: {why}; the tag {tag} of its local clone is commit {commit}",
                    entry.id
                ))
                .with_at(crate::infra::error::location(
                    "lunar.toml",
                    None,
                    Some("vendor.tag"),
                ))
                .with_code("vendor.index_mismatch")
                .with_hint({
                    let dir = crate::config::trust::shell_quote(&local.display().to_string());
                    // Deleting the tag is a way out only when the update
                    // that imports the checked release can then succeed.
                    match crate::build::vendor_index::update_to(vendor, release, &entry.id) {
                        Ok(update) => format!(
                            "the local tag is not the release that the indexes checked: check it (`git -C {dir} show -s refs/tags/{tag}`); if it is not yours to keep, delete it with `git -C {dir} tag -d {tag}` and run `{}`, which imports the checked release{}, or ask the index's maintainers",
                            update.command, update.yanked
                        ),
                        Err(needs) => format!(
                            "the local tag is not the release that the indexes checked: check it (`git -C {dir} show -s refs/tags/{tag}`); the checked release {needs}, so this lunar cannot import it: update lunar, or ask the index's maintainers"
                        ),
                    }
                })
                .with_next(format!("lunar vendor info {}", vendor.listing()))
                .into());
            }
        }
        Pinned::Unlisted(why) => notes.push(format!(
            "vendor {}: tag {tag} not checked against an index: {why}",
            entry.id
        )),
    }
    Ok(())
}

/// The checks of the candidate lock's plugin rows before `lunar vendor
/// lock` saves it, against the lock it replaces: the flags that the trust
/// gate shows on each row and confirms with the rest.
///
/// The commit of each `network` or `host` plugin row is checked to be on
/// the main branch of its vendor's URL of lunar.toml, unless the previous
/// lock has a row of the same name, from, vendor URL and commit whose
/// permission is at least as high: a new row, a new commit or URL, a
/// raised permission and the first lock after a project plugin stopped
/// overriding it are all checked, and the rows that did not change reach
/// no network. Each (URL, commit) is checked once per run, in temporary
/// repositories below `tmp`.
fn plugin_rows_checked(
    project: &Project,
    tmp: &Path,
    previous: &Lock,
    candidate: &mut Lock,
    memo: &mut crate::build::provenance::ProvenanceMemo,
) -> Result<crate::config::trust::PluginFlags> {
    use crate::build::provenance::Provenance;
    use crate::config::trust::{PluginFlags, RowFlags, SourceCheck};
    use crate::plugin::Permission;
    let mut flags = PluginFlags::new();
    for row in &candidate.plugins {
        if row.permission < Permission::Network {
            continue;
        }
        let id = row.from.strip_prefix("vendor:").unwrap_or(&row.from);
        let Some(entry) = project.config.vendor(id) else {
            flags.insert(
                row.name.clone(),
                RowFlags {
                    source: Some(SourceCheck::NotOnMain {
                        url: String::new(),
                        commit: row.commit.clone(),
                        reason: Some(format!("lunar.toml has no vendor {id}")),
                    }),
                    ..RowFlags::default()
                },
            );
            continue;
        };
        let previous_url = previous.vendor(id).map(|v| v.url.as_str());
        let unchanged = previous.plugins.iter().any(|old| {
            old.name == row.name
                && old.from == row.from
                && previous_url == Some(entry.url.as_str())
                && old.commit == row.commit
                && old.permission >= row.permission
        });
        if unchanged {
            continue;
        }
        let source = match memo.check(tmp, &entry.url, &row.commit) {
            Provenance::OnMain => SourceCheck::OnMain {
                url: entry.url.clone(),
            },
            Provenance::NotOnMain => SourceCheck::NotOnMain {
                url: entry.url.clone(),
                commit: row.commit.clone(),
                reason: None,
            },
            Provenance::Unverifiable { reason } => SourceCheck::NotOnMain {
                url: entry.url.clone(),
                commit: row.commit.clone(),
                reason: Some(reason),
            },
        };
        flags.insert(
            row.name.clone(),
            RowFlags {
                source: Some(source),
                ..RowFlags::default()
            },
        );
    }
    Ok(flags)
}

/// The rows of `candidate` of the repositories with features (the entries
/// `ids`), for the trust gate, which asks for `features = true` of each
/// whose URL lacks it ([`crate::config::trust::LockFlags::features`]).
///
/// A repository with features puts code into the kernel build, so the
/// commit of its row is checked to be on the main branch of its URL, as
/// the commits of network and host plugin rows are
/// ([`plugin_rows_checked`]), when the row differs from the row of the
/// same vendor in `previous` (a new row, another commit, or another URL
/// at the same commit), or when trust.toml has no `features = true` for
/// its URL, which a confirmation would add: whether the lock changes or
/// not, since the gate asks for the flag in both cases and gives it only
/// for rows checked here. A row that is not on that main branch, or that
/// could not be checked (offline, a URL that git rewrites), is refused: it
/// cannot be confirmed. Rows that did not change and whose URL has the
/// flag reach no network.
fn feature_rows_checked(
    project: &Project,
    tmp: &Path,
    previous: &Lock,
    candidate: &Lock,
    ids: &[String],
    remotes: &crate::index::Remotes,
    memo: &mut crate::build::provenance::ProvenanceMemo,
) -> Result<std::collections::BTreeMap<String, crate::config::trust::RowFlags>> {
    use crate::build::provenance::Provenance;
    use crate::config::trust::{RowFlags, SourceCheck, Trust};
    let mut out = std::collections::BTreeMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let trust = Trust::load(&project.root)?;
    for id in ids {
        let Some(row) = candidate.vendor(id) else {
            continue;
        };
        let changed = previous
            .vendor(id)
            .is_none_or(|old| old.url != row.url || old.commit != row.commit);
        let adds = !trust.has_features(&row.url);
        let mut flags = RowFlags::default();
        if changed || adds {
            let reason = match memo.check(tmp, remotes.transport(&row.url), &row.commit) {
                Provenance::OnMain => None,
                Provenance::NotOnMain => Some(None),
                Provenance::Unverifiable { reason } => Some(Some(reason)),
            };
            match reason {
                None => {
                    flags.source = Some(SourceCheck::OnMain {
                        url: row.url.clone(),
                    });
                }
                Some(reason) => return Err(feature_commit_off_main(row, reason, !adds)),
            }
        }
        out.insert(crate::config::lock::vendor_name(row), flags);
    }
    Ok(out)
}

/// A commit of a repository with features that `lunar trust add <url>
/// --features` found on the main branch of the URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedCommit {
    /// The vendor of the lock row.
    pub vendor: String,
    pub commit: String,
}

/// Before `lunar trust add <url> --features` lets the normalized URL
/// `normalized` put code into the kernel build: each commit that
/// lunar.lock locks for a repository with features at that URL (the rows
/// of vendors locked at one commit whose kind, read at the locked commit,
/// is features, or cannot be read) is checked to be on the main branch of
/// the URL, in a new repository with a clean git environment, as
/// `lunar vendor lock` checks a new commit: the commits of a lock written
/// before the URL had `features = true` were never checked. A commit that
/// is not there, or cannot be checked (offline, a URL that git rewrites),
/// stops the command. A lock without such a row has nothing to check.
pub fn features_checked(
    project: &Project,
    home: &Home,
    normalized: &str,
) -> Result<FeaturesChecked> {
    features_checked_with(project, home, normalized, &crate::index::Remotes::default())
}

/// What [`features_checked`] found: the commits it checked, and the rows
/// of lunar.lock at the URL as it read them, which must still be there
/// when trust.toml is written ([`features_still_locked`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeaturesChecked {
    pub commits: Vec<CheckedCommit>,
    rows: Vec<LockedVendor>,
}

/// Right before `lunar trust add <url> --features` writes trust.toml:
/// lunar.lock, read again, must lock the rows at the URL that
/// [`features_checked`] checked, and no others; another command may have
/// written it meanwhile. `trust.unconfirmed` when it does not.
pub fn features_still_locked(
    project: &Project,
    normalized: &str,
    checked: &FeaturesChecked,
) -> Result<()> {
    let lock = Lock::load(&project.root)?;
    let now: Vec<LockedVendor> = lock.rows_at(normalized).cloned().collect();
    if now == checked.rows {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "{} changed while lunar checked the commits it locks from {normalized}; {} was not written",
        crate::config::lock::LOCK_FILE,
        crate::config::trust::TRUST_FILE
    ))
    .with_at(crate::config::lock::LOCK_FILE.to_string())
    .with_code("trust.unconfirmed")
    .with_why(format!(
        "features = true is added only once each commit that {} locks from the URL for a repository with features is checked on the main branch of the URL",
        crate::config::lock::LOCK_FILE
    ))
    .with_hint("run the command again: it checks the commits that lunar.lock locks now")
    .with_next(crate::config::trust::add_command_for(normalized, None, true))
    .into())
}

/// [`features_checked`] that reaches the URLs through `remotes`.
pub(crate) fn features_checked_with(
    project: &Project,
    home: &Home,
    normalized: &str,
    remotes: &crate::index::Remotes,
) -> Result<FeaturesChecked> {
    use crate::build::provenance::{Provenance, ProvenanceMemo};
    let lock = Lock::load(&project.root)?;
    let tmp = home.tmp_dir()?;
    let mut memo = ProvenanceMemo::default();
    let mut checked = Vec::new();
    let rows: Vec<LockedVendor> = lock.rows_at(normalized).cloned().collect();
    let flagged = crate::config::trust::Trust::load(&project.root)?
        .entry(normalized)
        .is_some_and(|entry| entry.features);
    for row in &rows {
        if !locked_with_features(project, &tmp, row) {
            continue;
        }
        match memo.check(&tmp, remotes.transport(&row.url), &row.commit) {
            Provenance::OnMain => checked.push(CheckedCommit {
                vendor: row.id.clone(),
                commit: row.commit.clone(),
            }),
            Provenance::NotOnMain => return Err(feature_commit_off_main(row, None, flagged)),
            Provenance::Unverifiable { reason } => {
                return Err(feature_commit_off_main(row, Some(reason), flagged));
            }
        }
    }
    Ok(FeaturesChecked {
        commits: checked,
        rows,
    })
}

/// Whether the lock row `row` of a vendor locked at one commit is a
/// repository with features at its commit: the `lunar` vendor, or one
/// whose root vendor.toml there sets `namespace`. A row whose kind cannot
/// be read ([`locked_kind`]) counts as one.
fn locked_with_features(project: &Project, tmp: &Path, row: &LockedVendor) -> bool {
    if row.id == crate::config::LUNAR_VENDOR {
        return true;
    }
    let Some(entry) = project.config.vendor(&row.id) else {
        return true;
    };
    locked_kind(tmp, &entry_dir(project, entry), &row.commit).unwrap_or(true)
}

/// Whether `commit` of the clone `local` is a repository with features
/// (its root vendor.toml sets `namespace`): `Some(false)` without a
/// vendor.toml at a readable commit, `None` when the kind cannot be read
/// (no clone, a missing commit, a vendor.toml that does not parse). Each
/// caller that lets code into the kernel build takes `None` as a
/// repository with features. Only `local` itself is read: a directory
/// without its own `.git` inside another checkout is no clone, whatever
/// that checkout holds ([`git::clone_output`]).
pub(crate) fn locked_kind(tmp: &Path, local: &Path, commit: &str) -> Option<bool> {
    locked_kind_or_why(tmp, local, commit).ok()
}

/// [`locked_kind`] with why the kind cannot be read: no clone, a commit
/// that is not in it, or a vendor.toml that does not parse there.
pub(crate) fn locked_kind_or_why(tmp: &Path, local: &Path, commit: &str) -> Result<bool> {
    require_clone(local)?;
    let listed = git::clone_output(
        tmp,
        local,
        &["ls-tree", "--name-only", commit, "--", VENDOR_FILE],
    )
    .map_err(|_| commit_missing(local, commit))?;
    if listed.is_empty() {
        return Ok(false);
    }
    let Some(manifest) = manifest_at(tmp, local, commit) else {
        return Err(anyhow!(
            "{VENDOR_FILE} of {} at {} cannot be read or does not parse",
            local.display(),
            &commit[..commit.len().min(12)]
        )
        .coded(
            ErrorDetails::new("vendor.manifest_invalid")
                .at(crate::infra::error::location(VENDOR_FILE, None, None))
                .hint("fix the root vendor.toml of the repository and lock it again")
                .next("lunar vendor show"),
        ));
    };
    Ok(manifest.has_features())
}

/// What `lunar trust init` may write `features = true` for: the
/// repositories with features that lunar.lock locks at one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitFeatures {
    /// The normalized URLs whose locked commits of repositories with
    /// features are each on the main branch of the URL.
    pub granted: std::collections::BTreeSet<String>,
    /// The normalized URLs left without the flag, each with why.
    pub left_out: std::collections::BTreeMap<String, String>,
}

/// For `lunar trust init`: each vendor that `lock` locks at one commit and
/// that is a repository with features at that commit (`lunar`, or one
/// whose root vendor.toml there sets `namespace`) has its commit checked
/// on the main branch of its URL, as `lunar trust add <url> --features`
/// checks it: a project without trust.toml has a lock that no trust gate
/// saw. A URL gets the flag only when each such commit is there; a commit
/// that is not, one that cannot be checked (offline), or a vendor whose
/// kind cannot be read at its locked commit leaves its URL out.
pub fn init_features(project: &Project, home: &Home, lock: &Lock) -> Result<InitFeatures> {
    init_features_with(project, home, lock, &crate::index::Remotes::default())
}

/// [`init_features`] that reaches the URLs through `remotes`.
pub(crate) fn init_features_with(
    project: &Project,
    home: &Home,
    lock: &Lock,
    remotes: &crate::index::Remotes,
) -> Result<InitFeatures> {
    use crate::build::provenance::{Provenance, ProvenanceMemo};
    let tmp = home.tmp_dir()?;
    let mut memo = ProvenanceMemo::default();
    let mut found = InitFeatures::default();
    for row in lock.vendors.iter().filter(|row| row.branch.is_none()) {
        let Ok(url) = crate::config::trust::normalize(&row.url) else {
            continue;
        };
        let kind = if row.id == crate::config::LUNAR_VENDOR {
            Some(true)
        } else {
            project
                .config
                .vendor(&row.id)
                .and_then(|entry| locked_kind(&tmp, &entry_dir(project, entry), &row.commit))
        };
        let id = crate::config::trust::display_url(&row.id);
        let why = match kind {
            Some(false) => continue,
            None => Some(format!(
                "the kind of vendor {id} cannot be read at its locked commit {}",
                row.commit
            )),
            Some(true) => match memo.check(&tmp, remotes.transport(&row.url), &row.commit) {
                Provenance::OnMain => None,
                Provenance::NotOnMain => Some(format!(
                    "commit {} of vendor {id} is not on the main branch of {url}",
                    row.commit
                )),
                Provenance::Unverifiable { reason } => Some(format!(
                    "commit {} of vendor {id} could not be checked on the main branch of {url} \
                     ({})",
                    row.commit,
                    crate::config::trust::display_url(&reason)
                )),
            },
        };
        match why {
            Some(why) => {
                found.granted.remove(&url);
                found.left_out.entry(url).or_insert(why);
            }
            None if !found.left_out.contains_key(&url) => {
                found.granted.insert(url);
            }
            None => {}
        }
    }
    Ok(found)
}

/// `trust.unconfirmed` for the row `row` of a repository with features
/// whose commit is not on the main branch of its URL, or could not be
/// checked (`reason`). `--vendor-dir` is offered only when the URL has
/// `features = true` (`flagged`): a working tree needs it too.
fn feature_commit_off_main(
    row: &LockedVendor,
    reason: Option<String>,
    flagged: bool,
) -> anyhow::Error {
    let url = crate::config::trust::normalize(&row.url)
        .unwrap_or_else(|_| format!("\"{}\"", crate::config::trust::redacted(&row.url)));
    let mut message = format!(
        "commit {} of vendor {} is not on the main branch of {url} (or could not be checked); a repository with features {} only at a commit that its trusted URL has",
        row.commit,
        crate::config::trust::display_url(&row.id),
        crate::config::trust::PUTS_CODE
    );
    if let Some(reason) = reason {
        message.push_str(&format!(
            " (the check: {})",
            crate::config::trust::display_url(&reason)
        ));
    }
    ConfigError::new(message)
        .with_at(crate::infra::error::location(
            crate::config::lock::LOCK_FILE,
            None,
            Some(&format!("vendor {}", row.id)),
        ))
        .with_code("trust.unconfirmed")
        .with_why(format!(
            "{} is written only with commits of repositories with features that are on the main branch of their URL, checked in a new repository with a clean git environment, so that a commit only a local clone has does not reach the kernel build",
            crate::config::lock::LOCK_FILE
        ))
        .with_hint(if flagged {
            "push the commit to the main branch of the vendor's URL and run the command again (the check needs the network), or build from the working tree with --vendor-dir"
        } else {
            "push the commit to the main branch of the vendor's URL and run the command again (the check needs the network), or lock a commit that is on that main branch with `lunar vendor lock` in a terminal, which asks for features = true"
        })
        .with_next("lunar vendor show")
        .into()
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorShow {
    pub vendors: Vec<ShownVendor>,
}

/// One vendor of `lunar vendor show`: the lunar.toml entry, its lock and
/// the state of its local clone.
#[derive(Debug, Clone, Serialize)]
pub struct ShownVendor {
    pub id: String,
    pub url: String,
    pub local: String,
    pub local_exists: bool,
    pub locked_url: Option<String>,
    pub locked_commit: Option<String>,
    pub locked_commit_present: bool,
    pub local_head: Option<String>,
    pub local_main: Option<String>,
    pub dirty: bool,
    pub state: String,
    /// The `vendor.toml` of the local working tree; `None` when it is
    /// missing or does not parse (`lunar vendor check` reports why).
    pub manifest: Option<ShownManifest>,
    /// Why the `vendor.toml` of the local working tree cannot be this
    /// entry's: one without features for `lunar`, one with features or of
    /// another ID for a vendor without features.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The `ref` of a vendor locked per KMI branch, with `{branch}`.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The KMI branches lunar.lock locks a vendor of a source repository
    /// for, each with its commit, groups and state; empty for `lunar`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<crate::build::branch_vendor::ShownBranch>,
    /// The entry's tag; left out without one. The lock is then compared
    /// with `local_tag`, not with `local_main`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// The tag of the lock row; left out without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked_tag: Option<String>,
    /// The commit that the entry's tag peels to in the local clone; left
    /// out without a tag or when the clone lacks it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_tag: Option<String>,
    /// A newer release that the cached indexes offer for the entry's URL;
    /// left out without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownManifest {
    pub name: String,
    /// Whether the vendor has features (its vendor.toml sets `namespace`).
    pub features: bool,
    /// The plugin directories that `plugins` lists.
    pub plugins: Vec<String>,
    pub namespace: String,
    pub visibility: Visibility,
    pub branches: Vec<String>,
    pub requires: Vec<VendorDep>,
    /// The member vendors the root `vendor.toml` lists, each read from its
    /// directory of the local working tree.
    pub members: Vec<ShownMember>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownMember {
    pub dir: String,
    /// `None` when the member's `vendor.toml` is missing or does not parse.
    pub id: Option<String>,
    pub name: Option<String>,
    pub namespace: Option<String>,
    pub visibility: Option<Visibility>,
    pub branches: Vec<String>,
    pub requires: Vec<VendorDep>,
}

pub fn show(project: &Project, home: &Home) -> Result<VendorShow> {
    let lock = Lock::load(&project.root)?;
    let tmp = home.tmp_dir()?;
    // The cached indexes, only for an entry with a tag.
    let indexes = project
        .config
        .vendors
        .iter()
        .any(|v| v.tag.is_some())
        .then(|| crate::build::vendor_index::cached(project, &tmp));
    let mut vendors = Vec::new();
    for entry in &project.config.vendors {
        let mut shown = show_one(project, &tmp, entry, &lock, indexes.as_ref())?;
        if let (Some(tag), Some(indexes)) = (&entry.tag, &indexes)
            && let Ok(catalog) = indexes
            && let Some(vendor) = catalog.by_url(&entry.url)
            && let Some(newer) = crate::build::vendor_index::newer(vendor, tag)
        {
            shown.note = Some(format!(
                "{} offers a newer release, {}: lunar vendor update {}",
                vendor.listing(),
                newer.tag,
                entry.id
            ));
        }
        vendors.push(shown);
    }
    Ok(VendorShow { vendors })
}

/// The state of an entry whose tag its local clone lacks, before the way
/// to the tag is added.
const TAG_NOT_LOCAL: &str = "the tag is not in the local clone";

fn show_one(
    project: &Project,
    tmp: &Path,
    entry: &VendorEntry,
    lock: &Lock,
    indexes: Option<&Result<crate::index::catalog::Catalog, String>>,
) -> Result<ShownVendor> {
    let locked = lock.vendor(&entry.id);
    let local = entry_dir(project, entry);
    let exists = local.join(".git").exists();
    let branches = if entry.reference.is_some() {
        crate::build::branch_vendor::shown_branches(project, tmp, lock, entry, &local, exists)
    } else {
        Vec::new()
    };
    let (local_head, local_main, dirty, present) = if exists {
        (
            head(tmp, &local, "HEAD"),
            head(tmp, &local, VENDOR_BRANCH).filter(|_| entry.reference.is_none()),
            !dirty_files(tmp, &local)?.is_empty(),
            locked.is_some_and(|v| head(tmp, &local, &v.commit).is_some()),
        )
    } else {
        (None, None, false, false)
    };
    let local_tag = entry
        .tag
        .as_ref()
        .filter(|_| exists)
        .and_then(|tag| head(tmp, &local, &format!("refs/tags/{tag}")));
    let other_kind = if entry.reference.is_some() {
        locked.is_some()
    } else {
        locked.is_none() && lock.vendors.iter().any(|v| v.id == entry.id)
    };
    let state = match (locked, exists) {
        _ if other_kind => {
            "lunar.lock locks it the other way than lunar.toml (one commit or per KMI branch; run `lunar vendor lock`)"
        }
        (_, false) => "local clone missing",
        _ if entry.reference.is_some() => {
            if branches.is_empty() {
                "not locked (run `lunar vendor lock`)"
            } else if branches.iter().all(|b| b.state == "in sync") {
                "in sync"
            } else {
                "a locked branch differs from the local clone or lunar.toml (see its state)"
            }
        }
        (None, true) => "not locked (run `lunar vendor lock`)",
        (Some(v), true) if v.url != entry.url => {
            "locked url differs from lunar.toml (run `lunar vendor lock`)"
        }
        (Some(_), true) if !present => "locked commit is not in the local clone (git fetch)",
        // An entry with a tag is compared with its tag, never with the
        // local main.
        (Some(v), true) if v.tag != entry.tag => {
            "locked tag differs from lunar.toml (run `lunar vendor lock`)"
        }
        (Some(_), true) if entry.tag.is_some() && local_tag.is_none() => TAG_NOT_LOCAL,
        (Some(v), true)
            if entry.tag.is_some() && local_tag.as_deref() != Some(v.commit.as_str()) =>
        {
            "local tag differs from the lock"
        }
        (Some(_), true) if entry.tag.is_some() => "in sync",
        (Some(v), true) if local_main.as_deref() != Some(v.commit.as_str()) => {
            "local main differs from the lock"
        }
        (Some(_), true) if dirty => "locked commit is local main, working tree has changes",
        (Some(_), true) => "in sync",
    };
    // The way to the entry's release, never to the latest one.
    let state = match (&entry.tag, indexes) {
        (Some(tag), Some(indexes)) if state == TAG_NOT_LOCAL => format!(
            "{state} ({})",
            crate::build::vendor_index::tag_way(
                indexes,
                entry,
                &local,
                tag,
                crate::build::vendor_index::TagAsker::Locked
            )
            .next
            .join(", then ")
        ),
        _ => state.to_string(),
    };
    // The manifests of a repository with features (the `lunar` vendor, or
    // one whose locked commit sets `namespace` or has a kind that cannot
    // be read) are read only when its URL has features = true in
    // trust.toml, as every other read of it is.
    let unflagged = entry.reference.is_none()
        && (entry.id == crate::config::LUNAR_VENDOR
            || locked.is_some_and(|v| locked_kind(tmp, &local, &v.commit) != Some(false)))
        && !crate::config::trust::Trust::load(&project.root)?.has_features(&entry.url);
    let state = if unflagged {
        let url = crate::config::trust::normalize(&entry.url)
            .unwrap_or_else(|_| crate::config::trust::redacted(&entry.url));
        format!(
            "{state}; {} has no features = true for {url}, so its vendor.toml is not read ({})",
            crate::config::trust::TRUST_FILE,
            crate::config::trust::add_command_for(&url, None, true)
        )
    } else {
        state
    };
    let parsed = if unflagged {
        None
    } else {
        fs::read_to_string(local.join(VENDOR_FILE))
            .ok()
            .map(|text| VendorManifest::parse(&text))
    };
    let error = match (&parsed, entry.reference.is_some()) {
        _ if unflagged => None,
        (_, true) => None,
        (Some(Ok(m)), false) if entry.id == crate::config::LUNAR_VENDOR && !m.has_features() => {
            Some(crate::build::vendor_manifest::NOT_A_VENDOR_SOURCE.to_string())
        }
        (_, false) if entry.id == crate::config::LUNAR_VENDOR => None,
        (Some(Ok(m)), false) if m.id != entry.id => Some(format!(
            "vendor.toml has id {:?}, not the vendor {:?} of lunar.toml",
            m.id, entry.id
        )),
        (None, false) if exists => Some(
            "vendor.toml is missing: a vendor without features lists its plugins there".to_string(),
        ),
        _ => None,
    };
    let manifest = parsed
        .and_then(Result::ok)
        .filter(|_| error.is_none())
        .map(|m| ShownManifest {
            features: m.has_features(),
            plugins: m.plugins.clone(),
            members: m
                .members
                .iter()
                .map(|dir| {
                    let member = fs::read_to_string(local.join(member_file(dir)))
                        .ok()
                        .and_then(|text| VendorManifest::parse(&text).ok());
                    ShownMember {
                        dir: dir.clone(),
                        id: member.as_ref().map(|m| m.id.clone()),
                        name: member.as_ref().map(|m| m.name.clone()),
                        namespace: member.as_ref().map(|m| m.namespace.clone()),
                        visibility: member.as_ref().map(|m| m.visibility),
                        branches: member
                            .as_ref()
                            .map(|m| m.branches.clone())
                            .unwrap_or_default(),
                        requires: member.map(|m| m.requires).unwrap_or_default(),
                    }
                })
                .collect(),
            name: m.name,
            namespace: m.namespace,
            visibility: m.visibility,
            branches: m.branches,
            requires: m.requires,
        });
    Ok(ShownVendor {
        id: entry.id.clone(),
        url: entry.url.clone(),
        local: local.display().to_string(),
        local_exists: exists,
        locked_url: locked.map(|v| v.url.clone()),
        locked_commit: locked.map(|v| v.commit.clone()),
        locked_commit_present: present,
        local_head,
        local_main,
        dirty,
        state,
        manifest,
        error,
        reference: entry.reference.clone(),
        branches,
        tag: entry.tag.clone(),
        locked_tag: locked.and_then(|v| v.tag.clone()),
        local_tag,
        note: None,
    })
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VendorRecord {
    pub repo: String,
    pub commit: Option<String>,
    pub dirty: bool,
    pub path: Option<String>,
    pub head: Option<String>,
    /// The tag of the vendor's lock row when the build read its locked
    /// commit; left out otherwise (a working tree, or an entry without a
    /// tag).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// The vendor sources a command reads: a working tree for some
/// repositories with features, by lunar.toml entry ID (`--vendor-dir`),
/// and the commit lunar.lock locks for every other one. lunar.lock is
/// read once, when first needed, and every repository (and every clone
/// of the input) uses that one snapshot, so that staging exports the
/// commits the index was built from. The snapshot belongs to the project
/// that read it.
#[derive(Debug, Clone, Default)]
pub struct VendorInput {
    trees: BTreeMap<String, PathBuf>,
    lock: std::sync::Arc<std::sync::OnceLock<(PathBuf, Lock)>>,
}

impl PartialEq for VendorInput {
    fn eq(&self, other: &Self) -> bool {
        self.trees == other.trees
    }
}

impl Eq for VendorInput {}

impl VendorInput {
    /// Every repository read at its locked commit.
    pub fn locked() -> Self {
        Self::default()
    }

    /// lunar's repository read from the working tree `dir`, every other
    /// one at its locked commit.
    pub fn dir(dir: impl Into<PathBuf>) -> Self {
        Self::locked().with_tree(crate::config::LUNAR_VENDOR, dir)
    }

    /// This input with the repository `id` read from the working tree
    /// `dir` instead.
    pub fn with_tree(mut self, id: &str, dir: impl Into<PathBuf>) -> Self {
        self.trees.insert(id.to_string(), dir.into());
        self
    }

    /// The working tree of lunar's repository, if one is given.
    pub fn lunar(&self) -> Option<&Path> {
        self.tree(crate::config::LUNAR_VENDOR)
    }

    /// The working tree of the repository `id`, if one is given.
    pub fn tree(&self, id: &str) -> Option<&Path> {
        self.trees.get(id).map(PathBuf::as_path)
    }

    /// Every working tree given, by entry ID.
    pub fn trees(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.trees
            .iter()
            .map(|(id, dir)| (id.as_str(), dir.as_path()))
    }

    /// Whether every repository is read at its locked commit.
    pub fn is_locked(&self) -> bool {
        self.trees.is_empty()
    }

    /// lunar.lock of `project` as this input first read it. An input that
    /// read the lock of another project refuses: its snapshot would name
    /// that project's commits.
    pub fn lock(&self, project: &Project) -> Result<&Lock> {
        let (root, lock) = match self.lock.get() {
            Some(read) => read,
            None => {
                let lock = Lock::load(&project.root)?;
                self.lock.get_or_init(|| (project.root.clone(), lock))
            }
        };
        if *root != project.root {
            bail!(
                "these vendor sources hold the lock of the project at {}, not of the project at {}",
                root.display(),
                project.root.display()
            );
        }
        Ok(lock)
    }
}

/// The [`VendorRecord`] of one repository with features of a build: its
/// lunar.toml entry ID beside the record.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepoRecord {
    pub id: String,
    #[serde(flatten)]
    pub record: VendorRecord,
}

/// What a build staged: each repository with features of its index in a
/// directory of its own, and the record of each, lunar's first.
#[derive(Debug, Clone)]
pub struct Staged {
    pub view: crate::build::staged::StagedView,
    pub records: Vec<RepoRecord>,
}

/// Stages the paths `names` (from a repository root) of the repositories
/// with features of `index` below `staging`, each repository in
/// `<staging>/<entry ID>/`: each path goes to the repository that owns it
/// ([`VendorIndex::repository_of`]); each repository other than lunar's
/// adds its own `include/` and the `allow/` directories of its own
/// vendors (lunar's come with `names`). A repository is read from its
/// working tree when `input` gives one (copied, never linked), otherwise
/// exported from its locked commit in its local clone. An index built in
/// memory is lunar's repository alone.
pub fn stage(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    index: &VendorIndex,
    names: &[String],
    staging: &Path,
) -> Result<Staged> {
    if staging.exists() {
        crate::infra::home::remove_tree(staging)?;
    }
    fs::create_dir_all(staging).with_context(|| format!("cannot create {}", staging.display()))?;
    let view = crate::build::staged::StagedView::of(index, |id| staging.join(id));
    let mut lists: Vec<Vec<String>> = vec![Vec::new(); view.repos().len()];
    for name in names {
        let repo = &view.repo_of(name).id;
        if let Some(i) = view.repos().iter().position(|r| &r.id == repo) {
            lists[i].push(name.clone());
        }
    }
    for (part, list) in index.parts().iter().zip(lists.iter_mut()) {
        if part.is_main() {
            continue;
        }
        if part.has_include {
            list.push(crate::build::index::INCLUDE_DIR.to_string());
        }
        list.extend(part.allow_dirs.iter().map(|dir| allow_path(dir)));
    }
    let mut records = Vec::new();
    for (repo, names) in view.repos().iter().zip(&lists) {
        let entry = if repo.id == crate::config::LUNAR_VENDOR {
            project.config.lunar_vendor()
        } else {
            project
                .config
                .vendor(&repo.id)
                .ok_or_else(|| anyhow!("lunar.toml lists no vendor {}", repo.id))?
        };
        fs::create_dir_all(&repo.dir)
            .with_context(|| format!("cannot create {}", repo.dir.display()))?;
        let record = match input.tree(&repo.id) {
            None => stage_locked(project, home, input.lock(project)?, entry, names, &repo.dir)?,
            Some(dir) => stage_tree(project, home, entry, dir, names, &repo.dir)?,
        };
        records.push(RepoRecord {
            id: repo.id.clone(),
            record,
        });
    }
    // Staged in index order; what the build writes per repository goes
    // in the order lunar.toml writes the entries.
    let mut repos: Vec<_> = view.repos().iter().cloned().zip(records).collect();
    repos.sort_by_key(|(repo, _)| project.config.written_rank(&repo.id));
    let (repos, records) = repos.into_iter().unzip();
    Ok(Staged {
        view: crate::build::staged::StagedView::new(repos),
        records,
    })
}

/// The first of the paths from `dir` to `dir/name` (`name` relative to
/// it) that is a symbolic link, `dir` left out.
fn linked_component(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in name.split('/') {
        path.push(part);
        if path.is_symlink() {
            return Some(path);
        }
    }
    None
}

/// The path of the `allow/` directory of the vendor directory `dir`.
fn allow_path(dir: &str) -> String {
    if dir.is_empty() {
        allow::ALLOW_DIR.to_string()
    } else {
        format!("{dir}/{}", allow::ALLOW_DIR)
    }
}

/// Exports the paths `names` of the commit `lock` locks for the
/// repository with features `entry` from its local clone into `to`.
fn stage_locked(
    project: &Project,
    home: &Home,
    lock: &Lock,
    entry: &VendorEntry,
    names: &[String],
    to: &Path,
) -> Result<VendorRecord> {
    let locked = locked_single(project, lock, entry)?;
    features_trusted(project, entry, true)?;
    let local = entry_dir(project, entry);
    require_clone(&local)?;
    archive(&home.tmp_dir()?, &local, &locked.commit, names, to)?;
    Ok(VendorRecord {
        repo: entry.url.clone(),
        commit: Some(locked.commit),
        dirty: false,
        path: None,
        head: None,
        tag: locked.tag,
    })
}

/// Copies the paths `names` of the working tree `dir` of the repository
/// with features `entry` into `to`; a symbolic link is refused: one
/// below a path, the path itself or a directory between it and `dir`.
fn stage_tree(
    project: &Project,
    home: &Home,
    entry: &VendorEntry,
    dir: &Path,
    names: &[String],
    to: &Path,
) -> Result<VendorRecord> {
    let dir = any_working_tree(dir)?;
    tree_checked(project, entry, &dir)?;
    for name in names {
        let from = dir.join(name);
        let target = to.join(name);
        if let Some(link) = linked_component(&dir, name) {
            bail!(
                "{} is a symbolic link; vendor files are copied, never linked",
                link.display()
            );
        }
        if from.is_dir() {
            copy_tree(&from, &target)?;
        } else if from.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            fs::copy(&from, &target).with_context(|| format!("cannot copy {}", from.display()))?;
        } else {
            bail!("{name} was not found in {} (--vendor-dir)", dir.display());
        }
    }
    let tmp = home.tmp_dir()?;
    Ok(VendorRecord {
        repo: entry.url.clone(),
        commit: None,
        dirty: true,
        path: Some(dir.display().to_string()),
        head: head(&tmp, &dir, "HEAD").filter(|_| dir.join(".git").exists()),
        tag: None,
    })
}

/// The row of `lock` for the vendor `entry` of lunar.toml locked at one
/// commit, checked against the entry: `vendor.not_locked` without one,
/// `vendor.lock_mismatch` for a row of another url or kind.
pub fn locked_single(project: &Project, lock: &Lock, entry: &VendorEntry) -> Result<LockedVendor> {
    let Some(locked) = lock.vendor(&entry.id).cloned() else {
        if lock.vendors.iter().any(|v| v.id == entry.id) {
            return Err(crate::config::lock::vendor_lock_mismatch(format!(
                "lunar.lock locks vendor {} per KMI branch, but lunar.toml locks it at one commit (it has no ref)",
                entry.id
            ))
            .into());
        }
        let build = if entry.id == crate::config::LUNAR_VENDOR {
            " (or build with --vendor-dir)"
        } else {
            ""
        };
        return Err(ConfigError::new(format!(
            "lunar.lock has no commit for vendor {}; run `lunar vendor lock`{build}",
            entry.id
        ))
        .with_at(crate::infra::error::location(
            "lunar.lock",
            None,
            Some("vendor"),
        ))
        .with_code("vendor.not_locked")
        .with_hint(if build.is_empty() {
            "lock the local commit of the vendor's main branch"
        } else {
            "lock the local vendor commit or pass --vendor-dir with a working tree"
        })
        .with_next("lunar vendor lock")
        .into());
    };
    if locked.url != entry.url {
        return Err(ConfigError::new(format!(
            "lunar.lock locks vendor {} at {} but lunar.toml has {}; run `lunar vendor lock`",
            entry.id, locked.url, entry.url
        ))
        .with_at(crate::infra::error::location(
            "lunar.lock",
            None,
            Some("vendor"),
        ))
        .with_code("vendor.lock_mismatch")
        .with_hint("lock the vendor repository configured in lunar.toml")
        .with_next("lunar vendor lock")
        .into());
    }
    if locked.tag != entry.tag {
        let shown = |tag: &Option<String>| {
            tag.as_ref()
                .map_or_else(|| "no tag".to_string(), |t| format!("tag {t}"))
        };
        return Err(crate::config::lock::vendor_lock_mismatch(format!(
            "lunar.lock locks vendor {} with {} but lunar.toml has {}",
            entry.id,
            shown(&locked.tag),
            shown(&entry.tag)
        ))
        .into());
    }
    locked.single_declaration(&project.config)?;
    Ok(locked)
}

/// The working tree of `--vendor-dir` of `project` for lunar's
/// repository ([`working_tree_of`]).
pub fn working_tree(project: &Project, dir: &Path) -> Result<PathBuf> {
    let dir = any_working_tree(dir)?;
    tree_checked(project, project.config.lunar_vendor(), &dir)?;
    Ok(dir)
}

/// The working tree `dir` of `--vendor-dir` for the repository with
/// features `entry` of lunar.toml (an entry locked at one commit), made
/// absolute, or the error for a path that is not a directory, or whose
/// root `vendor.toml` is not the vendor `entry`: a vendor without
/// features, or another ID. Its plugins would otherwise run as that
/// vendor, with its trust. Another repository than lunar's must have a
/// root `vendor.toml` with `namespace`, and must be a repository with
/// features at its locked commit too: plugin discovery goes by the kind
/// that lunar.lock locks. The tree is checked against the URL of the
/// entry in trust.toml.
pub fn working_tree_of(
    project: &Project,
    home: &Home,
    entry: &VendorEntry,
    dir: &Path,
) -> Result<PathBuf> {
    working_tree_in(project, home, &VendorInput::locked(), entry, dir)
}

/// [`working_tree_of`] with the lock that `input` read.
pub fn working_tree_in(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    entry: &VendorEntry,
    dir: &Path,
) -> Result<PathBuf> {
    let dir = any_working_tree(dir)?;
    if entry.id != crate::config::LUNAR_VENDOR {
        locked_features(project, home, input.lock(project)?, entry)?;
    }
    tree_checked(project, entry, &dir)?;
    Ok(dir)
}

/// The working tree `dir` of `--vendor-dir` for the repository with
/// features `entry`: [`working_tree`] for lunar's, [`working_tree_in`] for
/// another one.
pub fn checked_tree(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    entry: &VendorEntry,
    dir: &Path,
) -> Result<PathBuf> {
    if entry.id == crate::config::LUNAR_VENDOR {
        working_tree(project, dir)
    } else {
        working_tree_in(project, home, input, entry, dir)
    }
}

/// The check of [`working_tree_of`] of the absolute directory `dir`,
/// without the kind at the locked commit.
fn tree_checked(project: &Project, entry: &VendorEntry, dir: &Path) -> Result<()> {
    match working_tree_problem(entry, dir)? {
        // Read as the vendor `entry`, the tree is checked against the URL
        // of its entry.
        None => features_trusted(project, entry, true),
        Some(problem) => Err(working_tree_invalid(
            entry,
            format!("--vendor-dir {}: {VENDOR_FILE}: {problem}", dir.display()),
        )),
    }
}

/// The error when the commit that lunar.lock locks for `entry` is not a
/// repository with features, or its kind cannot be read there.
fn locked_features(project: &Project, home: &Home, lock: &Lock, entry: &VendorEntry) -> Result<()> {
    let locked = locked_single(project, lock, entry)?;
    let tmp = home.tmp_dir()?;
    let kind = locked_kind_or_why(&tmp, &entry_dir(project, entry), &locked.commit);
    let why = match kind {
        Ok(true) => return Ok(()),
        Ok(false) => format!(
            "vendor {} is a vendor without features at the commit lunar.lock locks",
            entry.id
        ),
        Err(err) => format!(
            "the kind of vendor {} at the commit lunar.lock locks cannot be read: {err:#}",
            entry.id
        ),
    };
    Err(ConfigError::new(format!(
        "--vendor-dir {}=: {why}; only a repository with features is read from a working tree",
        entry.id
    ))
    .with_code("vendor.directory_invalid")
    .with_hint(format!(
        "lock a commit of {} that is a repository with features, then pass its working tree",
        entry.id
    ))
    .with_next("lunar vendor lock")
    .into())
}

/// [`working_tree`]'s check of `staged`, the copy of the `--vendor-dir`
/// working tree `dir` that a command reads: the tree can change while it
/// is copied (a checkout, say), and the copy must still be the vendor
/// `lunar` of lunar.toml before its index is published or it is bound.
pub fn staged_working_tree(project: &Project, dir: &Path, staged: &Path) -> Result<()> {
    staged_working_tree_of(project.config.lunar_vendor(), dir, staged)
}

/// [`staged_working_tree`] for the repository with features `entry`.
pub fn staged_working_tree_of(entry: &VendorEntry, dir: &Path, staged: &Path) -> Result<()> {
    match working_tree_problem(entry, staged)? {
        None => Ok(()),
        Some(problem) => Err(working_tree_invalid(
            entry,
            format!(
                "--vendor-dir {}: as laid out for the command: {VENDOR_FILE}: {problem}",
                dir.display()
            ),
        )),
    }
}

/// Why the root `vendor.toml` of `dir` is not the vendor `entry` of
/// lunar.toml, if it is not. For lunar's repository a tree without one,
/// or with one that does not parse, is left to the index, which reports
/// every problem; another repository needs one that sets `namespace`.
fn working_tree_problem(entry: &VendorEntry, dir: &Path) -> Result<Option<String>> {
    let lunar = entry.id == crate::config::LUNAR_VENDOR;
    let path = dir.join(VENDOR_FILE);
    // Through directories only, as the index reads it.
    let bytes = match crate::plugin::tree::read_below(
        dir,
        Path::new(VENDOR_FILE),
        crate::plugin::vendor::TREE_FILE_LIMIT,
    ) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((!lunar).then(|| {
                format!(
                    "missing; a working tree of the repository with features {} has a root {VENDOR_FILE}",
                    entry.id
                )
            }));
        }
        Err(err) => {
            return Err(anyhow::Error::new(err).context(format!(
                "cannot read {}; lunar reads the vendor.toml of a vendor working tree only through directories, never through a link or a special file",
                path.display()
            )));
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let manifest = match VendorManifest::parse(&text) {
        Ok(manifest) => manifest,
        Err(_) if lunar => return Ok(None),
        Err(_) => return Ok(Some("does not parse".to_string())),
    };
    Ok(if !manifest.has_features() {
        Some(crate::build::vendor_manifest::NOT_A_VENDOR_SOURCE.to_string())
    } else if !lunar && manifest.namespace.is_empty() {
        Some(
            "sets an empty namespace; another repository with features than lunar's has its own"
                .to_string(),
        )
    } else if manifest.id != entry.id {
        Some(format!(
            "id {:?} does not match the vendor {:?} of lunar.toml",
            manifest.id, entry.id
        ))
    } else {
        None
    })
}

fn working_tree_invalid(entry: &VendorEntry, message: String) -> anyhow::Error {
    ConfigError::new(message)
        .with_at(crate::infra::error::location(VENDOR_FILE, None, Some("id")))
        .with_code("vendor.manifest_invalid")
        .with_hint(format!(
            "pass --vendor-dir with a working tree of the vendor {} of lunar.toml",
            entry.id
        ))
        .with_next("lunar vendor show")
        .into()
}

/// The directory `dir` made absolute, or the error for a path that is not
/// a directory.
fn any_working_tree(dir: &Path) -> Result<PathBuf> {
    let dir = fs::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .unwrap_or_else(|_| dir.to_path_buf());
    if !dir.is_dir() {
        return Err(
            anyhow!("--vendor-dir {} is not a directory", dir.display()).coded(
                ErrorDetails::new("vendor.directory_invalid")
                    .hint("pass --vendor-dir with an existing vendor working tree")
                    .next("lunar vendor show"),
            ),
        );
    }
    Ok(dir)
}

/// Indexes the vendor sources a build reads ([`VendorInput`]): each
/// repository with features from its `--vendor-dir` working tree when
/// one is given, otherwise at the commit lunar.lock locks in its local
/// clone. The project's vendor graph is checked against the lock, and the
/// index gets the vendors without features it locks
/// ([`crate::build::vendor_graph::attach`]).
pub fn index(project: &Project, home: &Home, input: &VendorInput) -> Result<VendorIndex> {
    let mut index = match input.lunar() {
        None => {
            let lock = input.lock(project)?;
            let locked = locked_commit_in(project, home, lock)?;
            let main = VendorIndex::part_from_commit(&locked.tmp, &locked.repo, &locked.commit)?;
            project_index_of(project, home, Some(lock), input, main)?
        }
        Some(dir) => {
            let main = VendorIndex::part_from_dir(&working_tree(project, dir)?)?;
            project_index_of(project, home, None, input, main)?
        }
    };
    crate::build::vendor_graph::attach_with(project, home, &mut index, input)?;
    Ok(index)
}

/// The feature index of the project: `main`, the part of lunar's
/// repository, with the part of each other repository with features that
/// `lock` locks (read when `None` and lunar.toml has such an entry),
/// read at its locked commit once trust.toml lets its URL put code into
/// the kernel build, composed into one index ([`VendorIndex::compose`]);
/// a problem stops it. The project's vendor graph is not checked here
/// ([`crate::build::vendor_graph::attach`]).
pub fn project_index(
    project: &Project,
    home: &Home,
    lock: Option<&Lock>,
    main: crate::build::index::Part,
) -> Result<VendorIndex> {
    project_index_of(project, home, lock, &VendorInput::locked(), main)
}

/// [`project_index`] with each other repository with features that
/// `input` gives a working tree for read from that tree instead of its
/// locked commit; the lock is read once, for every repository. A tree
/// for an entry that is not a repository with features at its locked
/// commit is an error.
fn project_index_of(
    project: &Project,
    home: &Home,
    lock: Option<&Lock>,
    input: &VendorInput,
    main: crate::build::index::Part,
) -> Result<VendorIndex> {
    let mut parts = vec![main];
    let others = project
        .config
        .single_vendors()
        .iter()
        .any(|entry| entry.id != crate::config::LUNAR_VENDOR);
    let mut read = vec![crate::config::LUNAR_VENDOR];
    if others {
        let lock = match lock {
            Some(lock) => lock,
            None => input.lock(project)?,
        };
        let tmp = home.tmp_dir()?;
        let kinds = crate::build::vendor_graph::kinds(project, &tmp, lock);
        // An entry whose kind cannot be read may be a repository with
        // features: the index never builds without it.
        if let Some((entry, err)) = kinds.unreadable.into_iter().next() {
            return Err(err.context(format!(
                "the kind of vendor {} at its locked commit cannot be read",
                entry.id
            )));
        }
        for entry in kinds
            .features
            .into_iter()
            .filter(|entry| entry.id != crate::config::LUNAR_VENDOR)
        {
            read.push(entry.id.as_str());
            if let Some(dir) = input.tree(&entry.id) {
                let dir = any_working_tree(dir)?;
                tree_checked(project, entry, &dir)?;
                let part = VendorIndex::part_from_dir(&dir)?;
                parts.push(feature_part(entry, part, &dir.display().to_string())?);
                continue;
            }
            features_trusted(project, entry, true)?;
            let locked = locked_commit_of(project, home, lock, entry)?;
            let part = VendorIndex::part_from_commit(&locked.tmp, &locked.repo, &locked.commit)?;
            let at = &locked.commit[..locked.commit.len().min(12)];
            parts.push(feature_part(entry, part, at)?);
        }
    }
    if let Some((id, dir)) = input.trees().find(|(id, _)| !read.contains(id)) {
        return Err(ConfigError::new(format!(
            "--vendor-dir {id}={}: vendor {id} is not a repository with features of the project at the commit lunar.lock locks",
            dir.display()
        ))
        .with_code("vendor.unknown")
        .with_hint("pass --vendor-dir only for lunar and the repositories with features of lunar.toml")
        .with_next("lunar vendor show")
        .into());
    }
    composed(parts)
}

/// `part`, the part of the repository with features `entry` (other than
/// lunar's) read from `at` (a commit or a working tree), whose root
/// vendor.toml must have the entry's ID.
fn feature_part(
    entry: &VendorEntry,
    part: crate::build::index::Part,
    at: &str,
) -> Result<crate::build::index::Part> {
    if part.repo() != entry.id {
        return Err(ConfigError::new(format!(
            "{VENDOR_FILE} of vendor {} at {at}: id {:?} does not match the vendor {:?} of lunar.toml",
            entry.id,
            part.repo(),
            entry.id
        ))
        .with_at(crate::infra::error::location(VENDOR_FILE, None, None))
        .with_code("vendor.manifest_invalid")
        .with_hint("a repository with features has the ID of its lunar.toml entry in its root vendor.toml (docs/en/spec/vendor.md)")
        .with_next("lunar vendor show")
        .into());
    }
    Ok(part)
}

/// [`VendorIndex::compose`] of `parts`, its problems an error.
fn composed(parts: Vec<crate::build::index::Part>) -> Result<VendorIndex> {
    VendorIndex::compose(parts)?.map_err(crate::build::index::vendor_error)
}

/// [`index`] for a command that derives feature definitions: with the
/// source facts of its features attached ([`crate::build::facts::attach`]).
pub fn derivation_index(
    project: &Project,
    home: &Home,
    input: &VendorInput,
) -> Result<VendorIndex> {
    let mut index = index(project, home, input)?;
    crate::build::facts::attach(&mut index, &crate::build::facts::Setup { project, home })?;
    Ok(index)
}

/// The vendor commit locked in `lunar.lock`, present in the local clone.
#[derive(Debug, Clone)]
pub struct LockedCommit {
    /// The temporary directory git runs with.
    pub tmp: PathBuf,
    /// The local clone.
    pub repo: PathBuf,
    pub commit: String,
}

/// Finds the vendor commit that locked builds read: the commit of
/// `lunar.lock` in the local clone of `lunar.toml`, or the error that says
/// why it cannot be read.
pub fn locked_commit(project: &Project, home: &Home) -> Result<LockedCommit> {
    locked_commit_in(project, home, &Lock::load(&project.root)?)
}

/// [`locked_commit`] of `lock`, which the caller has already read and
/// checked.
pub fn locked_commit_in(project: &Project, home: &Home, lock: &Lock) -> Result<LockedCommit> {
    locked_commit_of(project, home, lock, project.config.lunar_vendor())
}

/// The commit of `lock` of the vendor `entry` locked at one commit (the
/// `lunar` vendor, another repository with features or a vendor without
/// features), present in its local clone, or the error that says why it
/// cannot be read.
pub fn locked_commit_of(
    project: &Project,
    home: &Home,
    lock: &Lock,
    entry: &VendorEntry,
) -> Result<LockedCommit> {
    let locked = locked_single(project, lock, entry)?;
    let local = entry_dir(project, entry);
    let tmp = home.tmp_dir()?;
    locked_present(&tmp, &local, &locked.commit)?;
    // A kind that cannot be read (a vendor.toml that does not parse) is
    // taken as a repository with features.
    let features = entry.id == crate::config::LUNAR_VENDOR
        || locked_kind(&tmp, &local, &locked.commit).unwrap_or(true);
    features_trusted(project, entry, features)?;
    Ok(LockedCommit {
        tmp,
        repo: local,
        commit: locked.commit,
    })
}

/// The clone `local` and its locked commit `commit` are there, or the
/// error that says which one is missing: nothing of the commit can be
/// read then, so [`locked_commit_of`] and the commands that change some
/// vendors say that before they ask trust.toml about the URL.
pub(crate) fn locked_present(tmp: &Path, local: &Path, commit: &str) -> Result<()> {
    require_clone(local)?;
    if !git::has_locked_commit(tmp, local, commit) {
        return Err(commit_missing(local, commit));
    }
    Ok(())
}

/// The locked commit `commit` is not in the clone `local`.
fn commit_missing(local: &Path, commit: &str) -> anyhow::Error {
    anyhow!(
        "the locked vendor commit {commit} is not in {}; fetch it there or run `lunar vendor lock`",
        local.display()
    )
    .coded(
        ErrorDetails::new("vendor.commit_missing")
            .hint(
                "fetch the locked vendor commit in the local clone or lock its current main branch",
            )
            .next("lunar vendor show")
            .next("lunar vendor lock"),
    )
}

/// The root vendor.toml of `commit` of the clone `local` itself (never of
/// a repository above it); `None` when it is missing or does not parse.
pub(crate) fn manifest_at(tmp: &Path, local: &Path, commit: &str) -> Option<VendorManifest> {
    let bytes =
        git::clone_output(tmp, local, &["show", &format!("{commit}:{VENDOR_FILE}")]).ok()?;
    VendorManifest::parse(std::str::from_utf8(&bytes).ok()?).ok()
}

/// For the vendor `entry` of lunar.toml read as a repository with
/// features (`features`): its URL must have `features = true` in
/// trust.toml ([`crate::config::trust::check_features`]).
pub(crate) fn features_trusted(
    project: &Project,
    entry: &VendorEntry,
    features: bool,
) -> Result<()> {
    if !features {
        return Ok(());
    }
    let trust = crate::config::trust::Trust::load(&project.root)?;
    let at =
        crate::infra::error::location("lunar.toml", None, Some(&format!("vendor {}", entry.id)));
    crate::config::trust::check_features(&trust, &entry.url, &at)?;
    Ok(())
}

/// For the vendor `entry` of lunar.toml whose locked commit is read as a
/// repository with features: trust.toml must have `features = true` for
/// `locked_url`, the URL that lunar.lock locked that commit from, which
/// lunar.toml may have changed since (the repository read is the one of
/// that URL, as [`locked_single`] binds a row to its URL).
pub(crate) fn locked_features_trusted(
    project: &Project,
    entry: &VendorEntry,
    locked_url: &str,
) -> Result<()> {
    if locked_url == entry.url {
        return features_trusted(project, entry, true);
    }
    let trust = crate::config::trust::Trust::load(&project.root)?;
    let at =
        crate::infra::error::location("lunar.lock", None, Some(&format!("vendor {}", entry.id)));
    crate::config::trust::check_features(&trust, locked_url, &at)?;
    Ok(())
}

/// Extracts the paths `names` of `commit` of the clone `local` into
/// `staging`; a symbolic link among them is an error ([`LinkInExport`]).
pub(crate) fn archive(
    tmp: &Path,
    local: &Path,
    commit: &str,
    names: &[String],
    staging: &Path,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    if !git::has_locked_commit(tmp, local, commit) {
        return Err(anyhow!(
            "the locked vendor commit {commit} is not in {}; fetch it there or run `lunar vendor lock`",
            local.display()
        )
        .coded(
            ErrorDetails::new("vendor.commit_missing")
                .hint("fetch the locked vendor commit in the local clone or lock its current main branch")
                .next("lunar vendor show")
                .next("lunar vendor lock"),
        ));
    }
    let tar_file = staging.with_extension("tar");
    let tar_str = tar_file.to_string_lossy().into_owned();
    let mut args = vec!["archive", "--format=tar", "-o", &tar_str, commit, "--"];
    args.extend(names.iter().map(String::as_str));
    git::locked_output(tmp, local, &args).with_context(|| {
        format!(
            "cannot export {names:?} from vendor commit {commit}; does every feature, allow/ directory and blocklist exist there?"
        )
    })?;
    let output = Command::new("tar")
        .arg("-xf")
        .arg(&tar_file)
        .arg("-C")
        .arg(staging)
        .output()
        .context("cannot run tar")?;
    let _ = fs::remove_file(&tar_file);
    if !output.status.success() {
        bail!(
            "tar failed to extract the vendor export: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    reject_symlinks(staging)
}

pub fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    copy_tree_except(from, to, &[])
}

pub fn copy_tree_except(from: &Path, to: &Path, skip_top: &[&str]) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("cannot create {}", to.display()))?;
    let mut entries: Vec<_> = fs::read_dir(from)
        .with_context(|| format!("cannot read {}", from.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("cannot read {}", from.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_name = entry.file_name();
        if file_name == ".git" || skip_top.iter().any(|skip| file_name == *skip) {
            continue;
        }
        let path = entry.path();
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            bail!(
                "{} is a symbolic link; feature sources are copied, never linked",
                path.display()
            );
        } else if kind.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            fs::copy(&path, &target).with_context(|| {
                format!("cannot copy {} to {}", path.display(), target.display())
            })?;
        }
    }
    Ok(())
}

/// A symbolic link in what [`archive`] extracted, at its path below the
/// staging directory, so that an error can name the link.
#[derive(Debug)]
pub(crate) struct LinkInExport(PathBuf);

impl LinkInExport {
    /// The link, below the staging directory of [`archive`].
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl std::fmt::Display for LinkInExport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is a symbolic link in the vendor export; lunar copies what a vendor exports and never follows a link",
            self.0.display()
        )
    }
}

impl std::error::Error for LinkInExport {}

fn reject_symlinks(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(LinkInExport(entry.path()).into());
        }
        if kind.is_dir() {
            reject_symlinks(&entry.path())?;
        }
    }
    Ok(())
}

/// The JSON format version of `lunar vendor list` and `lunar vendor check`.
pub const VENDOR_SCHEMA_VERSION: u32 = 1;

/// The vendor working tree that `lunar vendor list` and `check` read:
/// `--vendor-dir`, or the local clone of `lunar.toml`.
pub fn tree_to_read(project: &Project, dir: Option<&Path>) -> Result<PathBuf> {
    match dir {
        Some(dir) => working_tree(project, dir),
        None => {
            let local = local_dir(project);
            if !local.is_dir() {
                return Err(ConfigError::new(format!(
                    "the vendor clone {} does not exist; clone {} there or pass --vendor-dir",
                    local.display(),
                    project.config.lunar_vendor().url
                ))
                .with_at(crate::infra::error::location("lunar.toml", None, Some("vendor.local")))
                .with_code("vendor.directory_invalid")
                .with_hint("clone the vendor repository into the vendor's local directory or pass --vendor-dir")
                .with_next("lunar vendor show")
                .into());
            }
            features_trusted(project, project.config.lunar_vendor(), true)?;
            Ok(local)
        }
    }
}

/// The repository with features that a command of one repository reads
/// (`--vendor`, default lunar), and the working tree it reads.
#[derive(Debug, Clone)]
pub struct Selected {
    /// Its lunar.toml entry.
    pub entry: VendorEntry,
    /// The working tree read: `--vendor-dir`, or the entry's local clone.
    pub root: PathBuf,
    /// Whether `--vendor-dir` gave the tree.
    pub given: bool,
}

impl Selected {
    /// The entry ID.
    pub fn id(&self) -> &str {
        &self.entry.id
    }
}

/// The lunar.toml entry `id` as the repository that a command of one
/// repository reads (`--vendor`): lunar's, or another entry without `ref`
/// that the lock of `input` locks as a repository with features; any other
/// ID is `vendor.unknown`.
pub fn selected_entry<'p>(
    project: &'p Project,
    home: &Home,
    input: &VendorInput,
    id: &str,
) -> Result<&'p VendorEntry> {
    if id == crate::config::LUNAR_VENDOR {
        return Ok(project.config.lunar_vendor());
    }
    let unknown = |why: String| -> anyhow::Error {
        ConfigError::new(format!("--vendor {id}: {why}"))
            .with_code("vendor.unknown")
            .with_hint("name lunar or another repository with features of lunar.toml (an entry without ref)")
            .with_next("lunar vendor show")
            .into()
    };
    let Some(entry) = project.config.vendor(id) else {
        return Err(unknown(format!("lunar.toml lists no vendor {id:?}")));
    };
    if entry.reference.is_some() {
        return Err(unknown(format!(
            "vendor {id} is locked per KMI branch (it has a ref), not a repository with features"
        )));
    }
    let locked = locked_single(project, input.lock(project)?, entry)?;
    let tmp = home.tmp_dir()?;
    match locked_kind_or_why(&tmp, &entry_dir(project, entry), &locked.commit) {
        Ok(true) => Ok(entry),
        Ok(false) => Err(unknown(format!(
            "vendor {id} is a vendor without features at the commit lunar.lock locks"
        ))),
        Err(err) => Err(unknown(format!(
            "the kind of vendor {id} at the commit lunar.lock locks cannot be read: {err:#}"
        ))),
    }
}

/// The repository `id` that a command of one repository reads
/// ([`selected_entry`]) and its working tree: `dir` (`--vendor-dir`),
/// checked as the tree of that entry, or the entry's local clone, whose
/// URL trust.toml must let put features into the kernel build. For lunar
/// this is [`tree_to_read`].
pub fn select(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    id: &str,
    dir: Option<&Path>,
) -> Result<Selected> {
    let entry = selected_entry(project, home, input, id)?;
    let root = if entry.id == crate::config::LUNAR_VENDOR {
        tree_to_read(project, dir)?
    } else {
        match dir {
            Some(dir) => working_tree_in(project, home, input, entry, dir)?,
            None => {
                let local = entry_dir(project, entry);
                if !local.is_dir() {
                    return Err(ConfigError::new(format!(
                        "the clone {} of vendor {} does not exist; clone {} there or pass --vendor-dir {}=<dir>",
                        local.display(),
                        entry.id,
                        entry.url,
                        entry.id
                    ))
                    .with_at(crate::infra::error::location(
                        "lunar.toml",
                        None,
                        Some(&format!("vendor {}", entry.id)),
                    ))
                    .with_code("vendor.directory_invalid")
                    .with_hint("clone the repository into the local directory of its entry or pass --vendor-dir <id>=<dir>")
                    .with_next("lunar vendor show")
                    .into());
                }
                features_trusted(project, entry, true)?;
                local
            }
        }
    };
    Ok(Selected {
        entry: entry.clone(),
        root,
        given: dir.is_some(),
    })
}

/// Whether lunar.toml has a repository with features besides lunar's: an
/// entry without `ref` other than lunar (whatever its locked kind).
pub fn has_other_repositories(project: &Project) -> bool {
    project
        .config
        .single_vendors()
        .iter()
        .any(|entry| entry.id != crate::config::LUNAR_VENDOR)
}

/// The repositories with features of a project ([`repositories`]).
pub struct Repositories {
    /// lunar's first, then each entry without `ref` that the lock locks as
    /// a repository with features.
    pub known: Vec<String>,
    /// Each entry without `ref` whose kind cannot be read at its locked
    /// commit, with why. It may be a repository with features, but it
    /// does not on its own stop what reads the known ones: where there is
    /// a list of problems, a note names it beside another repository with
    /// features, and nothing with lunar's repository alone.
    pub unknown: Vec<(String, String)>,
}

impl Repositories {
    /// Whether a repository with features besides lunar's is known.
    pub fn several(&self) -> bool {
        self.known.len() > 1
    }
}

/// The repositories with features of the project, as the lock of `input`
/// locks them.
pub fn repositories(project: &Project, home: &Home, input: &VendorInput) -> Result<Repositories> {
    let lock = input.lock(project)?;
    let tmp = home.tmp_dir()?;
    let kinds = crate::build::vendor_graph::kinds(project, &tmp, lock);
    let mut known = vec![crate::config::LUNAR_VENDOR.to_string()];
    for entry in kinds.features {
        if entry.id != crate::config::LUNAR_VENDOR {
            known.push(entry.id.clone());
        }
    }
    let unknown = kinds
        .unreadable
        .into_iter()
        .filter(|(entry, _)| entry.id != crate::config::LUNAR_VENDOR)
        .map(|(entry, err)| {
            let why = format!(
                "the kind of vendor {} at its locked commit cannot be read: {err:#}",
                entry.id
            );
            (entry.id.clone(), why)
        })
        .collect();
    Ok(Repositories { known, unknown })
}

/// The other repositories with features of a project, as a command of
/// one repository reads them ([`locked_parts`]).
pub struct Peers {
    /// Each repository with features other than the selected one, lunar's
    /// first, with its part at its locked commit or why it cannot be read:
    /// its clone or commit, trust.toml, or its index.
    pub parts: Vec<(String, Result<crate::build::index::Part>)>,
    /// Each entry whose kind cannot be read at its locked commit, with
    /// why: it may be a repository with features.
    pub unknown: Vec<(String, anyhow::Error)>,
}

impl Peers {
    /// Every peer, the known repositories first, then each entry whose
    /// kind cannot be read, as a part that cannot be read.
    pub fn all(self) -> Vec<(String, Result<crate::build::index::Part>)> {
        let mut all = self.parts;
        all.extend(self.unknown.into_iter().map(|(id, err)| {
            let err = err.context(format!(
                "the kind of vendor {id} at its locked commit cannot be read"
            ));
            (id, Err(err))
        }));
        all
    }
}

/// The part of every repository with features of the project other than
/// `skip`, each at the commit `lock` locks, in the order of
/// [`crate::build::vendor_graph::kinds`] (lunar's first), and the entries
/// whose kind cannot be read there.
pub fn locked_parts(project: &Project, home: &Home, lock: &Lock, skip: &str) -> Result<Peers> {
    let tmp = home.tmp_dir()?;
    let kinds = crate::build::vendor_graph::kinds(project, &tmp, lock);
    let unknown = kinds
        .unreadable
        .into_iter()
        .filter(|(entry, _)| entry.id != skip)
        .map(|(entry, err)| (entry.id.clone(), err))
        .collect();
    let mut parts = Vec::new();
    if skip != crate::config::LUNAR_VENDOR {
        let part = locked_commit_in(project, home, lock).and_then(|locked| {
            VendorIndex::part_from_commit(&locked.tmp, &locked.repo, &locked.commit)
        });
        parts.push((crate::config::LUNAR_VENDOR.to_string(), part));
    }
    for entry in kinds
        .features
        .into_iter()
        .filter(|entry| entry.id != crate::config::LUNAR_VENDOR && entry.id != skip)
    {
        let part = locked_commit_of(project, home, lock, entry).and_then(|locked| {
            let part = VendorIndex::part_from_commit(&locked.tmp, &locked.repo, &locked.commit)?;
            feature_part(entry, part, &locked.commit[..locked.commit.len().min(12)])
        });
        parts.push((entry.id.clone(), part));
    }
    Ok(Peers { parts, unknown })
}

/// `part`, the part of the repository `selected` read from its working
/// tree, with the parts `others`, in the order the index wants: lunar's
/// first.
fn ordered_parts(
    selected: &str,
    part: crate::build::index::Part,
    others: Vec<crate::build::index::Part>,
) -> Vec<crate::build::index::Part> {
    let mut parts = others;
    let at = if selected == crate::config::LUNAR_VENDOR {
        0
    } else {
        parts.len().min(1)
    };
    parts.insert(at, part);
    parts
}

/// The part of the working tree of `selected`, whose root vendor.toml
/// must have the entry's ID when it is not lunar's.
pub fn tree_part(selected: &Selected) -> Result<crate::build::index::Part> {
    let part = VendorIndex::part_from_dir(&selected.root)?;
    if selected.id() == crate::config::LUNAR_VENDOR {
        return Ok(part);
    }
    feature_part(&selected.entry, part, &selected.root.display().to_string())
}

/// The index of the working tree of `selected` alone, as a command of one
/// repository reads it: beside other repositories with features, its
/// `requires` are resolved and the rules across repositories checked with
/// every other repository at the commit the lock of `input` locks
/// ([`VendorIndex::compose_one`]); a repository that cannot be read then
/// is an error. The vendor problems that stop the index are returned as
/// problems ([`VendorIndex::from_dir_report`]).
pub fn selected_index(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    selected: &Selected,
) -> Result<std::result::Result<VendorIndex, Vec<Problem>>> {
    let part = tree_part(selected)?;
    one_repository(project, home, input, selected.id(), part)
}

/// The index of the working tree of `selected` composed whole with every
/// other repository with features at the commit the lock of `input`
/// locks ([`VendorIndex::compose`]): what a command of one repository
/// reads to find the Rust runtime's provider and the source facts
/// wherever they are, while it writes or lists for the features of
/// `selected` alone ([`VendorIndex::repository_of`]). With lunar's
/// repository alone it is [`selected_index`]; a repository that cannot be
/// read is an error, as there.
pub fn selected_view(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    selected: &Selected,
) -> Result<std::result::Result<VendorIndex, Vec<Problem>>> {
    let part = tree_part(selected)?;
    VendorIndex::compose(with_peers(project, home, input, selected.id(), part)?)
}

/// [`selected_index`] with the lock read now, its problems an error.
pub fn selected_index_checked(
    project: &Project,
    home: &Home,
    selected: &Selected,
) -> Result<VendorIndex> {
    selected_index(project, home, &VendorInput::locked(), selected)?
        .map_err(crate::build::index::vendor_error)
}

/// [`selected_index`] of `part`, the part of the repository `id` read
/// from wherever the caller read it. Beside other repositories with
/// features, the whole composition is checked before the index of `id` is
/// taken from it, whether or not `id` requires another repository.
pub fn one_repository(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    id: &str,
    part: crate::build::index::Part,
) -> Result<std::result::Result<VendorIndex, Vec<Problem>>> {
    let parts = with_peers(project, home, input, id, part)?;
    if parts.len() == 1 {
        return VendorIndex::compose(parts);
    }
    VendorIndex::compose_one(parts, id)
}

/// `part`, the part of the repository `id`, with the part of every other
/// repository with features at the commit the lock of `input` locks, in
/// the order of [`ordered_parts`]: `part` alone in a project with lunar's
/// repository alone. A repository that cannot be read is an error; an
/// entry whose kind cannot be read is left out ([`Repositories::unknown`]).
fn with_peers(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    id: &str,
    part: crate::build::index::Part,
) -> Result<Vec<crate::build::index::Part>> {
    if !has_other_repositories(project) {
        return Ok(vec![part]);
    }
    let requires = part.requires_others();
    let mut others = Vec::new();
    for (other, read) in locked_parts(project, home, input.lock(project)?, id)?.parts {
        others.push(read.with_context(|| {
            if requires {
                format!(
                    "repository {id} requires vendors of other repositories with features, and repository {other} cannot be read at its locked commit"
                )
            } else {
                format!(
                    "repository {id} is checked with the other repositories with features, and repository {other} cannot be read at its locked commit"
                )
            }
        })?);
    }
    Ok(ordered_parts(id, part, others))
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorList {
    pub schema_version: u32,
    /// The working tree that was read.
    pub root: String,
    pub features: Vec<ListedFeature>,
    /// Intermediate directories with a `subsystem.toml`.
    pub subsystems: Vec<ListedSubsystem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListedFeature {
    pub id: String,
    /// The vendor the feature belongs to (root or member).
    pub vendor: String,
    /// Empty when the definition file does not parse (see `lunar vendor check`).
    pub modes: Vec<String>,
    pub branches: Vec<String>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListedSubsystem {
    pub dir: String,
    /// The file's `title`, else the directory name; `None` when the file
    /// does not parse.
    pub title: Option<String>,
}

/// Every feature of a vendor working tree with its modes, branches and
/// aliases, and the titles of the intermediate directories.
pub fn list(root: &Path) -> Result<VendorList> {
    Ok(list_of(root, &VendorIndex::from_dir(root)?))
}

/// [`list`] of the working tree `root` with its index `index`
/// ([`selected_index`]).
pub fn list_of(root: &Path, index: &VendorIndex) -> VendorList {
    let features = index
        .features
        .values()
        .map(|feature| {
            let (modes, branches) = crate::build::manifest::parse_without_facts(
                feature,
                crate::build::manifest::vendor_in(index, &feature.id),
                &mut Vec::new(),
            )
            .manifest
            .map(|m| {
                let modes = m
                    .support
                    .modes
                    .iter()
                    .map(|m| m.as_str().to_string())
                    .collect();
                (modes, m.support.branches)
            })
            .unwrap_or_default();
            ListedFeature {
                id: feature.id.clone(),
                vendor: index.vendor_of(&feature.id).to_string(),
                modes,
                branches,
                aliases: feature.aliases.clone(),
            }
        })
        .collect();
    let subsystems = index
        .subsystems
        .iter()
        .map(|(dir, text)| ListedSubsystem {
            dir: dir.clone(),
            title: Subsystem::parse(text).ok().map(|s| s.title_or(dir)),
        })
        .collect();
    VendorList {
        schema_version: VENDOR_SCHEMA_VERSION,
        root: root.display().to_string(),
        features,
        subsystems,
    }
}

/// The output of `lunar vendor check`.
#[derive(Debug, Clone, Serialize)]
pub struct VendorCheck {
    pub schema_version: u32,
    /// One entry per checked feature, sorted by ID, each with its problems
    /// (possibly none). Problems that belong to no feature (a misplaced
    /// `subsystem.toml`, a `manifest.toml` at an invalid path) are listed
    /// under an entry with the empty ID `""`, first.
    pub features: Vec<CheckedFeature>,
    /// How many problems of each code `--allow`, `LUNAR_ALLOW` or `[lints]`
    /// hid; they are not in `features`.
    pub suppressed: std::collections::BTreeMap<String, usize>,
    /// The messages of the `N-UNCHECKED` notes in `features` that say a
    /// repository with features beside the checked one cannot be read, as
    /// opposed to the notes of checks that did not run for another reason
    /// (kernel symbols without `--source`).
    #[serde(skip)]
    pub unread_repositories: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckedFeature {
    pub id: String,
    /// The vendor the feature belongs to; `None` for the entry of problems
    /// that belong to no feature.
    pub vendor: Option<String>,
    pub problems: Vec<Problem>,
}

impl VendorCheck {
    /// The report of `features` without the problems that the run's
    /// adjustments hide, which it counts instead.
    fn new(mut features: Vec<CheckedFeature>) -> Self {
        let mut suppressed = std::collections::BTreeMap::new();
        for feature in &mut features {
            hide(&mut feature.problems, &mut suppressed);
        }
        Self {
            schema_version: VENDOR_SCHEMA_VERSION,
            features,
            suppressed,
            unread_repositories: std::collections::BTreeSet::new(),
        }
    }

    /// Whether `problem` is a note that a repository with features beside
    /// the checked one cannot be read ([`Self::unread_repositories`]).
    pub fn is_unread_repository(&self, problem: &Problem) -> bool {
        problem.code == codes::N_UNCHECKED && self.unread_repositories.contains(&problem.message)
    }

    pub fn problems(&self) -> impl Iterator<Item = &Problem> {
        self.features.iter().flat_map(|f| f.problems.iter())
    }

    pub fn count(&self, level: Level) -> usize {
        self.problems().filter(|p| p.level == level).count()
    }
}

/// Drops the problems of `problems` that the run's adjustments hide,
/// counting them in `suppressed`.
fn hide(problems: &mut Vec<Problem>, suppressed: &mut std::collections::BTreeMap<String, usize>) {
    problems.retain(|p| {
        let hide =
            p.class != crate::build::problem::Class::Error && crate::build::levels::hidden(p.code);
        if hide {
            *suppressed.entry(p.code.to_string()).or_default() += 1;
        }
        !hide
    });
}

/// The kernel symbols of a source for `lunar vendor check --source`, or why
/// they are not available.
pub enum KernelTree {
    Symbols(KernelSymbols),
    Missing(String),
}

/// The commit of a source locked in `lunar.lock`, present in the git
/// objects `lunar fetch` keeps in LUNAR_HOME.
#[derive(Debug, Clone)]
pub struct LockedTree {
    /// The bare repository.
    pub repo: PathBuf,
    pub commit: String,
    /// The locked reference (tag) of the commit.
    pub reference: String,
}

/// Finds the commit of source `id` locked in `lunar.lock` in the local git
/// objects, or says why there is none; nothing is checked out or fetched.
/// When several tags of the source are locked, the newest is used.
pub fn locked_tree(
    project: &Project,
    home: &Home,
    id: &str,
) -> Result<std::result::Result<LockedTree, String>> {
    let source = project.sources.get(id).ok_or_else(|| {
        ConfigError::new(format!("unknown source {id} (see `lunar sources list`)"))
            .with_code("source.unknown")
            .with_hint("choose a source id from the configured sources")
            .with_next("lunar sources list")
    })?;
    let Repo::Git { url, .. } = &source.repo else {
        return Ok(Err(format!(
            "source {id} is of kind {}, whose tree is not kept as git objects",
            source.repo.kind().as_str()
        )));
    };
    let lock = Lock::load(&project.root)?;
    let tag = |reference: &str| {
        crate::source::tag_key(reference.strip_prefix("refs/tags/").unwrap_or(reference))
    };
    let Some(locked) = lock
        .sources
        .iter()
        .filter(|s| s.id == id)
        .max_by_key(|s| tag(&s.reference))
    else {
        return Ok(Err(format!(
            "lunar.lock locks no commit of source {id}; run `lunar fetch {id}`"
        )));
    };
    let bare = home.join(bare_repo_path(url))?;
    let tmp = home.tmp_dir()?;
    let bare_str = bare.to_string_lossy().into_owned();
    let present = bare.join("HEAD").is_file()
        && git::run(
            &tmp,
            &[
                "--git-dir",
                &bare_str,
                "cat-file",
                "-e",
                &format!("{}^{{commit}}", locked.commit),
            ],
        )
        .is_ok();
    if !present {
        return Ok(Err(format!(
            "no local tree of source {id}: commit {} ({}) is not in {}; run `lunar fetch {id}`",
            locked.commit,
            locked.reference,
            bare.display()
        )));
    }
    Ok(Ok(LockedTree {
        repo: bare,
        commit: locked.commit.clone(),
        reference: locked.reference.clone(),
    }))
}

/// Reads the Kconfig symbols of source `id` at its commit locked in
/// `lunar.lock`, from the git objects `lunar fetch` keeps in LUNAR_HOME;
/// nothing is checked out or fetched (see [`locked_tree`]).
pub fn kernel_tree(project: &Project, home: &Home, id: &str) -> Result<KernelTree> {
    match locked_tree(project, home, id)? {
        Err(reason) => Ok(KernelTree::Missing(reason)),
        Ok(tree) => Ok(KernelTree::Symbols(KernelSymbols::from_commit(
            &home.tmp_dir()?,
            &tree.repo,
            &tree.commit,
        )?)),
    }
}

/// Checks the features `names` (IDs or aliases; every feature when empty)
/// of the vendor working tree `root`. `kernel` is the target source's tree
/// from [`kernel_tree`], `None` without `--source`.
/// The project's vendor graph is checked with the vendors without features
/// of the lock as it is.
pub fn check(
    project: &Project,
    home: &Home,
    root: &Path,
    names: &[String],
    kernel: Option<&KernelTree>,
) -> Result<VendorCheck> {
    let selected = Selected {
        entry: project.config.lunar_vendor().clone(),
        root: root.to_path_buf(),
        given: true,
    };
    Ok(check_selected(
        project,
        home,
        &VendorInput::locked(),
        &selected,
        names,
        kernel,
    )?
    .0)
}

/// `lunar vendor check` of the repository `selected` (`--vendor`), read
/// from its working tree: with other repositories with features in
/// lunar.toml, its tree is composed with each of them at the commit the
/// lock of `input` locks, so that `requires` across repositories resolve
/// and the rules across repositories are checked; only the features of
/// `selected` are reported. A repository that cannot be read at its
/// locked commit is an `N-UNCHECKED` note, and the checks that need it
/// are skipped. The index that was checked comes back beside the report;
/// `None` when the tree could not be indexed.
pub fn check_selected(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    selected: &Selected,
    names: &[String],
    kernel: Option<&KernelTree>,
) -> Result<(VendorCheck, Option<VendorIndex>)> {
    let root = selected.root.as_path();
    let (vendor_problems, readable) = check_vendor_manifest(root, selected.id())?;
    if !readable {
        // The index needs the directories vendor.toml skips; report why it
        // cannot be read instead of indexing with a guess.
        return Ok((
            VendorCheck::new(vec![CheckedFeature {
                id: String::new(),
                vendor: None,
                problems: vendor_problems,
            }]),
            None,
        ));
    }
    let part = tree_part(selected)?;
    let mut unchecked = Vec::new();
    let mut others = Vec::new();
    if has_other_repositories(project) {
        let peers = locked_parts(project, home, input.lock(project)?, selected.id())?;
        // An entry whose kind cannot be read gets a note beside another
        // repository with features; with lunar's repository the only one
        // known, the check is as it is with lunar's repository alone.
        let read = if peers.parts.is_empty() {
            Vec::new()
        } else {
            peers.all()
        };
        for (id, read) in read {
            match read {
                Ok(part) => others.push(part),
                Err(err) => unchecked.push(Problem::new(
                    codes::N_UNCHECKED,
                    None,
                    crate::config::lock::LOCK_FILE,
                    format!(
                        "repository {id} cannot be read at its locked commit, so the checks of {} across repositories with it are skipped: {err:#}",
                        selected.id()
                    ),
                )),
            }
        }
    }
    // An index of the selected repository alone (lunar's, beside vendors
    // without features) is checked as it always was.
    let composed = !others.is_empty();
    let unread: std::collections::BTreeSet<String> =
        unchecked.iter().map(|p| p.message.clone()).collect();
    let parts = ordered_parts(selected.id(), part, others);
    let indexed = if unchecked.is_empty() {
        VendorIndex::compose(parts)?
    } else {
        VendorIndex::compose_partial(parts)?
    };
    let mut index = match indexed {
        Ok(index) => index,
        Err(problems) => {
            let mut report = VendorCheck::new(vec![CheckedFeature {
                id: String::new(),
                vendor: None,
                problems: vendor_problems
                    .into_iter()
                    .chain(problems)
                    .chain(unchecked)
                    .collect(),
            }]);
            report.unread_repositories = unread;
            return Ok((report, None));
        }
    };
    let graph_problems = if unchecked.is_empty() {
        crate::build::vendor_graph::report(project, home, &mut index)?
    } else {
        // The vendor graph needs every repository: it is checked when
        // they can all be read.
        Vec::new()
    };
    crate::build::facts::attach(&mut index, &crate::build::facts::Setup { project, home })?;
    // The features of the selected repository; every feature of an index
    // of one repository.
    let own = |id: &str| !composed || index.repository_of(id) == selected.id();
    let ids = if names.is_empty() {
        None
    } else {
        let resolved = index.resolve(names)?;
        // A name resolves within the selected repository only.
        foreign_names(&index, &resolved, selected.id(), &own, "check")?;
        let mut ids = resolved.ids();
        ids.sort();
        ids.dedup();
        Some(ids)
    };
    let scope: Option<Vec<String>> = match &ids {
        Some(ids) => Some(ids.clone()),
        None if composed => Some(
            index
                .features
                .keys()
                .filter(|id| own(id))
                .cloned()
                .collect(),
        ),
        None => None,
    };
    let kernel = match kernel {
        Some(KernelTree::Symbols(symbols)) => KernelCheck::Symbols(symbols),
        Some(KernelTree::Missing(reason)) => KernelCheck::Unchecked(reason),
        None => KernelCheck::Unchecked("no --source given"),
    };
    let report = manifest::check(
        &index,
        scope.as_deref(),
        &CheckOptions {
            generate_modinfo: project.config.general.generate_modinfo,
            kernel,
            repo_wide: true,
            today: Date::today_utc(),
            review_after: project.config.allow.review_after_date(),
        },
    )?;
    let mut by_id: std::collections::BTreeMap<String, Vec<Problem>> = match &scope {
        Some(ids) => ids.iter().map(|id| (id.clone(), Vec::new())).collect(),
        None => index
            .features
            .keys()
            .map(|id| (id.clone(), Vec::new()))
            .collect(),
    };
    let visibility = visibility_problems(&index, &report, scope.as_deref());
    let mut problems = report.problems;
    problems.extend(visibility);
    problems.extend(graph_problems);
    if ids.is_none() {
        if composed {
            // The manifest check reports the problems of no feature only
            // for a whole index; those of the composed one are the
            // repository's.
            problems.extend(
                index
                    .problems
                    .iter()
                    .filter(|p| p.feature.is_none())
                    .cloned(),
            );
        }
        problems.extend(key_problems(project, &index, &report.parsed));
        problems.extend(plugin_problems(project, &index));
    }
    let view = match index.parts().iter().find(|part| part.repo == selected.id()) {
        Some(part) if index.parts().len() > 1 => {
            crate::build::staged::StagedView::new(vec![crate::build::staged::StagedRepo {
                id: part.repo.clone(),
                namespace: part.namespace.clone(),
                dir: root.to_path_buf(),
                vendors: allow::part_vendors(&index, part),
            }])
        }
        _ => crate::build::staged::StagedView::single(root, allow::vendors_of(&index)),
    };
    without_imported_spdx(&view, &index, &mut problems)?;
    // A repository that cannot be read beside the selected one is noted
    // for named features too: their checks across repositories did not
    // run either.
    problems.extend(unchecked);
    if ids.is_none() {
        problems.extend(vendor_problems);
        let lock = Lock::load(&project.root)?;
        for group in index.groups.values().filter(|group| own(&group.dir)) {
            let (_, group_problems) =
                crate::build::modgroup::check_group(group, &project.config.externals, &lock);
            by_id.entry(group.dir.clone()).or_default();
            problems.extend(group_problems);
        }
    }
    for problem in problems {
        let id = problem.feature.clone().unwrap_or_default();
        by_id.entry(id).or_default().push(problem);
    }
    let mut report = VendorCheck::new(
        by_id
            .into_iter()
            .map(|(id, problems)| CheckedFeature {
                vendor: (!id.is_empty()).then(|| index.vendor_of(&id).to_string()),
                id,
                problems,
            })
            .collect(),
    );
    report.unread_repositories = unread;
    Ok((report, Some(index)))
}

/// Refuses the names of `resolved` that stand for a feature of another
/// repository than `selected` in the composed `index` (`own` tells the
/// features of `selected`), each with the `--vendor` that runs the
/// `lunar vendor` command `command` on it.
pub(crate) fn foreign_names(
    index: &VendorIndex,
    resolved: &crate::build::index::Resolved,
    selected: &str,
    own: &dyn Fn(&str) -> bool,
    command: &str,
) -> Result<()> {
    let mut problems = Vec::new();
    let mut first = None;
    for name in &resolved.names {
        if let Some(id) = name.ids.iter().find(|id| !own(id)) {
            let repo = index.repository_of(id);
            problems.push(format!(
                "feature {} is a feature of repository {repo}, not of repository {selected}",
                name.name
            ));
            first.get_or_insert_with(|| (repo.to_string(), name.name.clone()));
        }
    }
    let Some((repo, name)) = first else {
        return Ok(());
    };
    Err(ConfigError::many(problems)
        .with_hint(format!(
            "{command} a feature of repository {repo} with --vendor {repo}; with --vendor {selected}, name features of repository {selected}"
        ))
        .with_next(format!("lunar vendor {command} --vendor {repo} {name}"))
        .into())
}

/// Adds the checks of the vendors of source repositories to `report`
/// (`lunar vendor check` without feature names): each commit lunar.lock
/// locks, read again from the local clone with the checks of `lunar vendor
/// lock`, as `E-VENDOR` problems; a vendor without its local clone is an
/// `N-UNCHECKED` note. `lunar check --all` does not run this: the lock's own
/// checks cover its `group` table, and CI has no clones of these vendors.
pub fn check_branch_vendors(
    project: &Project,
    home: &Home,
    report: &mut VendorCheck,
) -> Result<()> {
    let lock = Lock::load(&project.root)?;
    let found = crate::build::branch_vendor::check(project, &home.tmp_dir()?, &lock)?;
    let problems: Vec<Problem> = found
        .errors
        .into_iter()
        .map(|message| Problem::new(codes::E_VENDOR, None, "lunar.lock", message))
        .chain(
            found
                .notes
                .into_iter()
                .map(|message| Problem::new(codes::N_UNCHECKED, None, "lunar.toml", message)),
        )
        .collect();
    add_unowned(report, problems);
    Ok(())
}

/// Adds the lock audit to `report` (`lunar vendor check` without feature
/// names): each plugin row of lunar.lock whose `scope` is not what the
/// locked commits give is a `vendor.lock_mismatch` error of `lunar.lock`
/// ([`crate::build::vendor_graph::audit`]), apart from what the working
/// tree's checks find. A locked commit that cannot be read is an
/// `N-UNCHECKED` note: the audit did not run.
pub fn check_lock(project: &Project, home: &Home, report: &mut VendorCheck) -> Result<()> {
    let lock = Lock::load(&project.root)?;
    let problems = match crate::build::vendor_graph::audit(project, home, &lock) {
        Ok(found) => found
            .iter()
            .map(|mismatch| {
                let mut problem = Problem::new(
                    "vendor.lock_mismatch",
                    None,
                    crate::config::lock::LOCK_FILE,
                    mismatch.message(),
                );
                problem.level = crate::build::problem::Level::Error;
                problem.class = crate::build::problem::Class::Error;
                problem
            })
            .collect(),
        Err(err) => vec![Problem::new(
            codes::N_UNCHECKED,
            None,
            crate::config::lock::LOCK_FILE,
            format!("the scopes of lunar.lock were not audited: {err:#}"),
        )],
    };
    add_unowned(report, problems);
    Ok(())
}

/// Adds `problems`, which belong to no feature, to `report` (under the
/// entry with the empty ID), except those the run's adjustments hide.
fn add_unowned(report: &mut VendorCheck, mut problems: Vec<Problem>) {
    hide(&mut problems, &mut report.suppressed);
    if problems.is_empty() {
        return;
    }
    match report.features.iter_mut().find(|f| f.id.is_empty()) {
        Some(entry) => entry.problems.extend(problems),
        None => report.features.insert(
            0,
            CheckedFeature {
                id: String::new(),
                vendor: None,
                problems,
            },
        ),
    }
}

/// The checks of the vendors that `lunar vendor lock` is about to lock,
/// before anything is written: the project's vendor graph of the lunar
/// vendor's commit with the other repositories with features
/// `feature_parts` (each at the commit it is about to be locked at) and
/// the vendors without features `nodes` (of the entries `plugin_entries`,
/// which the candidate lock locks, each at the commit it is about to
/// record), then
/// `requires` of every plugin they declare, those that the project
/// overrides too (`shadowed`, by vendor). The lunar commit is indexed only
/// when there is something to check; the index, with the vendors without
/// features attached, is returned then, for the scopes of their plugins.
fn candidate_checked(
    project: &Project,
    tmp: &Path,
    lunar: Option<&(PathBuf, String, crate::plugin::vendor::Declarations)>,
    feature_parts: &[(&VendorEntry, PathBuf, String)],
    plugin_entries: &[&VendorEntry],
    mut nodes: Vec<crate::build::vendor_graph::FeaturelessVendor>,
    shadowed: Vec<(String, crate::plugin::Manifest)>,
) -> Result<Option<VendorIndex>> {
    use crate::plugin::requires::{Declared, declaration_problems, declarer, invalid_error};
    let Some((repo, commit, declarations)) = lunar else {
        return Ok(None);
    };
    let lunar_shadowed =
        crate::plugin::vendor::shadowed_manifests(tmp, repo, commit, &declarations.shadowed);
    let requires = declarations
        .plugins
        .iter()
        .chain(nodes.iter().flat_map(|n| &n.plugins))
        .map(|d| &d.manifest)
        .chain(&lunar_shadowed)
        .chain(shadowed.iter().map(|(_, m)| m))
        .any(|manifest| !manifest.requires.is_empty());
    if feature_parts.is_empty()
        && nodes.is_empty()
        && declarations.plugin_vendor_deps.is_empty()
        && !requires
    {
        return Ok(None);
    }
    let mut parts = vec![VendorIndex::part_from_commit(tmp, repo, commit)?];
    for (entry, local, commit) in feature_parts {
        let part = VendorIndex::part_from_commit(tmp, local, commit)?;
        parts.push(feature_part(entry, part, &commit[..commit.len().min(12)])?);
    }
    let mut index = composed(parts)?;
    let (problems, missing) =
        crate::build::vendor_graph::check(project, plugin_entries, &index, &mut nodes);
    if !problems.is_empty() {
        return Err(crate::build::index::vendor_error(problems));
    }
    if let Some(id) = missing.ids.first() {
        anyhow::bail!("vendor {id} is required but was not read for the lock");
    }
    index.featureless = nodes;
    if !requires {
        return Ok(Some(index));
    }
    let owners: Vec<&str> = lunar_shadowed
        .iter()
        .map(|manifest| declarer(&index, &manifest.name).unwrap_or_default())
        .collect();
    let featureless_plugins: Vec<(String, crate::plugin::Manifest)> = index
        .featureless
        .iter()
        .flat_map(|n| {
            n.plugins
                .iter()
                .map(|d| (d.vendor.clone(), d.manifest.clone()))
        })
        .collect();
    let declared: Vec<Declared<'_>> = declarations
        .plugins
        .iter()
        .map(|d| Declared {
            vendor: &d.vendor,
            manifest: &d.manifest,
        })
        .chain(
            lunar_shadowed
                .iter()
                .zip(&owners)
                .map(|(manifest, vendor)| Declared { vendor, manifest }),
        )
        .chain(
            featureless_plugins
                .iter()
                .chain(&shadowed)
                .map(|(vendor, manifest)| Declared { vendor, manifest }),
        )
        .collect();
    let problems = declaration_problems(&index, &declared);
    if !problems.is_empty() {
        return Err(invalid_error(&problems).into());
    }
    Ok(Some(index))
}

/// What `requires` of the plugins that the vendors of `index` (read from
/// a working tree) declare says: what breaks its rules (`E-PLUGIN-DEP`)
/// and, for a plugin without such a problem, each entry that is not met
/// or that a build decides (`N-OFF`). Each plugin.toml is read from the
/// repository of the vendor that declares it; one that cannot be read or
/// parsed is left to the key check, which reports it.
fn plugin_problems(project: &Project, index: &VendorIndex) -> Vec<Problem> {
    use crate::plugin::requires::{Declared, Graph, Node, View, declaration_problems};
    let mut manifests = Vec::new();
    let dirs = crate::plugin::vendor::declared_dirs(project, index).unwrap_or_default();
    let texts = crate::plugin::vendor::indexed_texts(index, &dirs).unwrap_or_default();
    for d in &dirs {
        let dir_name = d.dir_name();
        let bytes = match d.root {
            Some(root) => {
                let Ok(Some(bytes)) =
                    crate::plugin::vendor::read_working_manifest(root, &d.file, d.entry, dir_name)
                else {
                    continue;
                };
                bytes
            }
            None => {
                let Some(bytes) = texts.get(&(d.repo.to_string(), d.file.clone())) else {
                    continue;
                };
                bytes.clone()
            }
        };
        let label = PathBuf::from(format!("vendor {}: {}", d.owner.id(), d.path));
        let text = String::from_utf8_lossy(&bytes);
        let Ok(manifest) = crate::plugin::discover::check_named(&label, dir_name, &text) else {
            continue;
        };
        // In an index of several repositories, the file says which one
        // it is in.
        let file = if index.parts().len() > 1 {
            format!("{}:{}", d.repo, d.file)
        } else {
            d.file.clone()
        };
        manifests.push((
            d.owner.id().to_string(),
            file,
            manifest,
            format!("vendor:{}", d.entry.id),
        ));
    }
    // The plugins of the vendors without features, as the lock has them.
    for featureless in &index.featureless {
        for declared in &featureless.plugins {
            manifests.push((
                declared.vendor.clone(),
                format!(
                    "vendor {}: {}/{}",
                    featureless.id,
                    declared.path,
                    crate::plugin::MANIFEST_FILE
                ),
                declared.manifest.clone(),
                declared.from.clone(),
            ));
        }
    }
    if manifests
        .iter()
        .all(|(_, _, manifest, _)| manifest.requires.is_empty())
    {
        return Vec::new();
    }
    let file_of = |name: &str| {
        manifests
            .iter()
            .find(|(_, _, manifest, _)| manifest.name == name)
            .map_or_else(|| VENDOR_FILE.to_string(), |(_, file, _, _)| file.clone())
    };
    let declared: Vec<Declared<'_>> = manifests
        .iter()
        .map(|(vendor, _, manifest, _)| Declared { vendor, manifest })
        .collect();
    let found = declaration_problems(index, &declared);
    let invalid: std::collections::BTreeSet<String> =
        found.iter().map(|p| p.plugin.clone()).collect();
    let mut out: Vec<Problem> = found
        .into_iter()
        .map(|p| {
            Problem::new(
                codes::E_PLUGIN_DEP,
                None,
                file_of(&p.plugin),
                format!(
                    "vendor {}{}: plugin {}: {}",
                    p.vendor,
                    repository_label(index, &p.vendor),
                    p.plugin,
                    p.message
                ),
            )
        })
        .collect();
    let mut graph = Graph::new("the vendors' plugins");
    for (vendor, file, manifest, from) in &manifests {
        graph.add(
            Node::of_manifest(manifest, from.clone(), Some(vendor.clone()), None).at(file.clone()),
        );
    }
    for (file, line) in graph.off_lines(View::of(index), true, |node| !invalid.contains(&node.name))
    {
        out.push(Problem::new(codes::N_OFF, None, file, line));
    }
    out
}

/// ` (repository <id>)` for the vendor `vendor` of an index of several
/// repositories, whose plugin.toml paths alone do not say which
/// repository they are in; empty otherwise.
fn repository_label(index: &VendorIndex, vendor: &str) -> String {
    if index.parts().len() > 1 && index.vendor_by_id(vendor).is_some() {
        format!(" (repository {})", index.repository_of_vendor(vendor))
    } else {
        String::new()
    }
}

/// The profile keys that the vendor's plugins register, checked as a build
/// checks them against the project's plugins and this tree: conflicts
/// (`E-VENDOR`) and the features the keys select, whose `[unsafe]` markers
/// must match (`E-UNSAFE-DIRECT`).
fn key_problems(
    project: &Project,
    index: &VendorIndex,
    parsed: &std::collections::BTreeMap<String, ParsedFeature>,
) -> Vec<Problem> {
    let own_keys = crate::plugin::own_plugins(project)
        .map(|own| own.iter().any(|p| !p.manifest.keys.is_empty()))
        .unwrap_or(true);
    let featureless_keys = index
        .featureless
        .iter()
        .flat_map(|v| &v.plugins)
        .any(|d| !d.manifest.keys.is_empty());
    if crate::build::vendor_manifest::plugin_dirs(&index.vendors).is_empty()
        && !own_keys
        && !featureless_keys
    {
        return Vec::new();
    }
    let Err(err) = crate::plugin::keys::Registry::for_vendor(project, index, |id| {
        parsed.get(id)?.manifest.as_ref()?.unsafe_marker.clone()
    }) else {
        return Vec::new();
    };
    let lines: Vec<String> = match err.downcast_ref::<ConfigError>() {
        Some(config) => config.problems.clone(),
        None => vec![format!("{err:#}")],
    };
    let direct = format!("{} ", codes::E_UNSAFE_DIRECT);
    lines
        .into_iter()
        .map(|line| match line.strip_prefix(&direct) {
            Some(rest) => Problem::new(codes::E_UNSAFE_DIRECT, None, VENDOR_FILE, rest),
            None => Problem::new(codes::E_VENDOR, None, VENDOR_FILE, line),
        })
        .collect()
}

/// Drops the `W-SPDX` warnings of files that an `imported` entry covers:
/// imported code keeps its upstream header. What is wrong with the entries
/// themselves is reported by the `allow` section of `lunar check --all`.
pub(crate) fn without_imported_spdx(
    view: &crate::build::staged::StagedView,
    index: &VendorIndex,
    problems: &mut Vec<Problem>,
) -> Result<()> {
    if !problems.iter().any(|p| p.code == codes::W_SPDX) {
        return Ok(());
    }
    let owner_of = |path: &str| index.vendor_of(path).to_string();
    let today = Date::today_utc();
    let mut entries = Vec::new();
    for repo in view.repos() {
        let (found, _) = allow::vendor_entries(
            &repo.dir,
            &repo.vendors,
            &owner_of,
            allow::ProviderScope::of_index(index),
            today,
        )?;
        entries.extend(found);
    }
    // An expired entry exempts nothing.
    let entries = allow::in_force(entries, today);
    let imported: Vec<_> = entries
        .iter()
        .filter(|e| e.check == allow::IMPORTED)
        .collect();
    problems.retain(|p| {
        p.code != codes::W_SPDX
            || !imported
                .iter()
                .any(|e| allow::covers(e, &p.file, &owner_of))
    });
    Ok(())
}

/// The features of `ids` whose effective visibility is private
/// ([`VendorIndex::visibility_of`]: their own `visibility`, otherwise their
/// vendor's), in the order of `ids`.
pub fn private_features<'a>(
    index: &VendorIndex,
    ids: impl IntoIterator<Item = &'a str>,
) -> Vec<PrivateFeature> {
    ids.into_iter()
        .filter(|id| matches!(index.visibility_of(id), Some((Visibility::Private, _))))
        .map(|id| PrivateFeature {
            id: id.to_string(),
            vendor: index.vendor_of(id).to_string(),
        })
        .collect()
}

/// The visibility rules of features, which a public export depends on:
/// a feature restored from stock binaries (`[origin] kind = "reverse"`)
/// that is public only because its vendor is (`E-ORIGIN`), and a public
/// feature whose `relations.requires` or `relations.corequires` names a
/// private one (`E-VISIBILITY`).
fn visibility_problems(
    index: &VendorIndex,
    report: &manifest::CheckReport,
    ids: Option<&[String]>,
) -> Vec<Problem> {
    let mut out = Vec::new();
    for (id, parsed) in &report.parsed {
        if ids.is_some_and(|ids| !ids.contains(id)) {
            continue;
        }
        let Some(manifest) = &parsed.manifest else {
            continue;
        };
        let Some((visibility, source)) = index.visibility_of(id) else {
            continue;
        };
        if visibility != Visibility::Public {
            continue;
        }
        let file = format!("{id}/{MANIFEST_FILE}");
        if manifest.origin.kind == OriginKind::Reverse && source == VisibilitySource::Vendor {
            out.push(Problem::new(
                codes::E_ORIGIN,
                Some(id),
                &file,
                format!(
                    "a feature restored from stock binaries (origin kind reverse) is public because its vendor {} is; declare visibility in its manifest.toml, or move it into a private vendor such as a member directory with visibility = \"private\"",
                    index.vendor_of(id)
                ),
            ));
        }
        let text = index
            .features
            .get(id)
            .and_then(|f| f.texts.get(MANIFEST_FILE));
        for (what, list) in [
            ("requires", &manifest.relations.requires),
            ("corequires", &manifest.relations.corequires),
        ] {
            for target in list {
                // A target that is not a feature is an E-REL problem.
                if !index.features.contains_key(target) {
                    continue;
                }
                let Some((Visibility::Private, target_source)) = index.visibility_of(target) else {
                    continue;
                };
                let why = match target_source {
                    VisibilitySource::Feature => "its manifest.toml says so".to_string(),
                    VisibilitySource::Vendor => {
                        format!("its vendor {} is", index.vendor_of(target))
                    }
                };
                let line = text.and_then(|text| {
                    text.find(&format!("\"{target}\""))
                        .map(|offset| line_of(text, offset))
                });
                out.push(
                    Problem::new(
                        codes::E_VISIBILITY,
                        Some(id),
                        &file,
                        format!(
                            "relations.{what} entry {target} is private ({why}), but this feature is public; a public export would lack it: make this feature private, or {target} public"
                        ),
                    )
                    .at_line(line),
                );
            }
        }
    }
    out
}

/// The problems of the `vendor.toml` of the working tree at `root` for
/// vendor `id`, and whether the file can be used to index the tree (absent
/// or valid).
fn check_vendor_manifest(root: &Path, id: &str) -> Result<(Vec<Problem>, bool)> {
    // Read as the index reads it: through directories only, never through
    // a link.
    let read = crate::build::index::read_declarations(root, &[VENDOR_FILE.to_string()], true)?
        .remove(VENDOR_FILE);
    let text = match read.map(String::from_utf8) {
        Some(Ok(text)) => text,
        Some(Err(_)) => {
            let path = root.join(VENDOR_FILE);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            ))
            .with_context(|| format!("cannot read {}", path.display()));
        }
        None => {
            return Ok((
                vec![Problem::new(
                    codes::E_VENDOR,
                    None,
                    VENDOR_FILE,
                    "missing; every vendor repository has a vendor.toml at its root (docs/en/spec/vendor.md)",
                )],
                true,
            ));
        }
    };
    match VendorManifest::parse(&text) {
        Err(messages) => Ok((
            messages
                .into_iter()
                .map(|message| Problem::new(codes::E_VENDOR, None, VENDOR_FILE, message))
                .collect(),
            false,
        )),
        Ok(manifest) if manifest.id != id => Ok((
            vec![Problem::new(
                codes::E_VENDOR,
                None,
                VENDOR_FILE,
                format!(
                    "id {:?} does not match the vendor {id:?} of lunar.toml",
                    manifest.id
                ),
            )],
            true,
        )),
        Ok(_) => Ok((Vec::new(), true)),
    }
}

/// One file `lunar vendor render` prints: its path in the kernel build and
/// its text.
#[derive(Debug, Clone, Serialize)]
pub struct RenderedFile {
    pub path: String,
    pub text: String,
    /// The text is appended to the staged copy of a vendor source (the
    /// modinfo block) rather than being a file of its own.
    pub appended: bool,
}

/// The placeholder for the version macros in a module Kbuild rendered
/// without a build (they depend on the source and the product version).
pub const MACROS_PLACEHOLDER: &str = "<version macros>";

/// The generated files of the v2 feature `name` (an ID or an alias) of the
/// working tree `root`: Kconfig and Kbuild under `lunar/<staging dir>/`, or
/// the module form's Kbuild under `<staging dir>/` with the version macros
/// as [`MACROS_PLACEHOLDER`]; with `[rust.bindgen]`, `ffi/ffi_bindings.rs`
/// in either; with `[general] generate_modinfo`, the modinfo
/// blocks appended to sources, marked `appended`.
pub fn render(
    project: &Project,
    home: &Home,
    root: &Path,
    name: &str,
    module: bool,
    with: &[String],
) -> Result<Vec<RenderedFile>> {
    render_indexed(
        project,
        home,
        root,
        VendorIndex::from_dir(root)?,
        name,
        module,
        with,
    )
}

/// `lunar vendor render` of the feature `name` of the repository
/// `selected`: [`render_indexed`] of its index
/// ([`selected_index_checked`]). A failure to render keeps its plain
/// message, as it always had, and so does an index of lunar's repository
/// alone that cannot be built; beside another repository with features,
/// the index's errors keep their codes, hints and next commands.
pub fn render_selected(
    project: &Project,
    home: &Home,
    selected: &Selected,
    name: &str,
    module: bool,
    with: &[String],
) -> Result<Vec<RenderedFile>> {
    let plain = |err: anyhow::Error| anyhow!("{err:#}");
    let index = match selected_index_checked(project, home, selected) {
        Ok(index) => index,
        Err(err) if lunar_alone(project, home, selected) => return Err(plain(err)),
        Err(err) => return Err(err),
    };
    render_indexed(project, home, &selected.root, index, name, module, with).map_err(plain)
}

/// Whether `selected` is lunar's repository with no other repository with
/// features known beside it.
fn lunar_alone(project: &Project, home: &Home, selected: &Selected) -> bool {
    selected.id() == crate::config::LUNAR_VENDOR
        && (!has_other_repositories(project)
            || repositories(project, home, &VendorInput::locked())
                .is_ok_and(|repositories| !repositories.several()))
}

/// [`render`] of the working tree `root` with its index `index`
/// ([`selected_index`]).
pub fn render_indexed(
    project: &Project,
    home: &Home,
    root: &Path,
    mut index: VendorIndex,
    name: &str,
    module: bool,
    with: &[String],
) -> Result<Vec<RenderedFile>> {
    // The working tree that is rendered is the one the index reads: its
    // full scan gives the source facts.
    crate::build::facts::attach(&mut index, &crate::build::facts::Setup { project, home })?;
    let resolve = |name: &str| -> Result<String> {
        let ids = index.resolve(&[name.to_string()])?.ids();
        let [id] = ids.as_slice() else {
            bail!(
                "{name} names {} features ({}); render one ID at a time",
                ids.len(),
                ids.join(", ")
            );
        };
        Ok(id.clone())
    };
    let load = |id: &str| {
        let facts = match index.features.get(id) {
            Some(feature) => std::sync::Arc::new(feature.facts()?.clone()),
            None => std::sync::Arc::default(),
        };
        crate::build::feature::load_v2(
            &root.join(id),
            id,
            project.config.general.generate_modinfo,
            crate::build::manifest::Vendors::Indexed(&index),
            &facts,
        )
        .map_err(|problems| anyhow::anyhow!(problems.join("\n")))
    };
    let id = resolve(name)?;
    let spec = load(&id)?;
    let mut v2 = (*spec.v2).clone();
    // Render what the build stages: Rust roots under their staged names.
    v2.build.stage_rust_roots();
    let dir = crate::build::feature::tree_dir(&id);
    let lunar = crate::build::feature::LUNAR_DIR;
    let contrib_kconfig = |host: &str, contributor: &V2Feature| -> Result<RenderedFile> {
        Ok(RenderedFile {
            path: format!(
                "{lunar}/{}/{}/{KCONFIG_FILE}",
                crate::build::feature::tree_dir(host),
                contrib_dir(&contributor.id)
            ),
            text: contributor
                .kconfig()
                .map_err(|err| anyhow::anyhow!("feature {}: {err}", contributor.id))?,
            appended: false,
        })
    };
    if let Some(host) = spec.host() {
        if !with.is_empty() {
            bail!("feature {id} contributes to {host}; only a host is rendered with --with");
        }
        if module {
            bail!(
                "feature {id} is built into the module of {host}; run `lunar vendor render {host} --mode module --with {id}`"
            );
        }
        return Ok(vec![contrib_kconfig(host, &v2)?]);
    }
    let mut contributors = Vec::new();
    for name in with {
        let contributor = resolve(name)?;
        let spec = load(&contributor)?;
        if let Some(other) = spec
            .v2
            .build
            .contribute
            .iter()
            .map(|e| e.get_ref().host.as_str())
            .find(|host| *host != id)
        {
            bail!("feature {contributor} contributes to {other}, not {id}");
        }
        if spec.host().is_none() {
            bail!("feature {contributor} does not contribute to {id}");
        }
        if !v2.contributors.iter().any(|c| c.id == contributor) {
            let contributor = spec.v2;
            contributors.push(contrib_kconfig(&id, &contributor)?);
            v2.contributors.push(contributor);
        }
    }
    let prefix = if module {
        dir.to_string()
    } else {
        format!("{lunar}/{dir}")
    };
    let files = v2
        .files(module, MACROS_PLACEHOLDER)
        .map_err(|err| anyhow::anyhow!("feature {id}: {err}"))?;
    let appends = v2
        .modinfo_appends()
        .map_err(|err| anyhow::anyhow!("feature {id}: {err}"))?;
    let mut rendered: Vec<RenderedFile> = files
        .into_iter()
        .map(|file| (file, false))
        .chain(appends.into_iter().map(|file| (file, true)))
        .map(|((file, text), appended)| RenderedFile {
            path: format!("{prefix}/{file}"),
            text,
            appended,
        })
        .collect();
    if !module {
        rendered.extend(contributors);
    }
    Ok(rendered)
}
