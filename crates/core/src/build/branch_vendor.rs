// SPDX-License-Identifier: Apache-2.0
//! Vendors of source repositories: every vendor of
//! `lunar.toml` but `lunar`, with a `ref` that names one branch per KMI
//! branch (`refs/heads/lunar/{branch}`). `lunar vendor lock` locks one
//! commit per KMI branch of the project and records the module groups of
//! each commit in the `group` table of `lunar.lock`.
//!
//! A branch vendor supplies only module groups. Its `vendor.toml` has a
//! namespace under `groups/` and no `members`, `skip` or `plugins`, and the
//! repository has no features (`manifest.toml`) and no top-level `allow/`.
//! The branch vendor loader rejects these entries.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;

use crate::build::feature::MANIFEST_FILE;
use crate::build::index::cat_files;
use crate::build::modgroup::{GROUP_FILE, GroupManifest};
use crate::build::vendor_manifest::{VENDOR_FILE, VendorManifest};
use crate::config::lock::{
    FROM_PROJECT, Lock, LockedGroup, LockedVendor, is_source_group_id, vendor_lock_mismatch,
};
use crate::config::module_groups::{BuiltBy, SOURCE_GROUP_PREFIX};
use crate::config::{Project, VendorEntry, is_external_path};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::git;

/// The top-level keys of a `group.toml` that the scripts build.
pub const SCRIPTS_GROUP_KEYS: &[&str] = &[
    "id",
    "description",
    "branches",
    "base_config",
    "member",
    "amend",
    "schema",
];

/// The KMI branches of the project: the `kmi.branch` of every source of
/// `sources/`, each once, sorted.
pub fn kmi_branches(project: &Project) -> Vec<String> {
    let branches: BTreeSet<String> = project
        .sources
        .values()
        .map(|source| source.kmi.branch.clone())
        .collect();
    branches.into_iter().collect()
}

/// The local clone of `entry`, absolute.
pub fn local_dir(project: &Project, entry: &VendorEntry) -> PathBuf {
    let path = project.root.join(&entry.local);
    std::path::absolute(&path).unwrap_or(path)
}

/// Whether the local clone of a vendor exists.
pub fn clone_exists(local: &Path) -> bool {
    local.join(".git").exists()
}

/// The error for a vendor whose local clone does not exist.
pub fn clone_missing(id: &str, local: &Path) -> anyhow::Error {
    anyhow!(
        "the local clone {} of vendor {id} does not exist or is not a git repository (the vendor's local in lunar.toml)",
        local.display()
    )
    .coded(
        ErrorDetails::new("vendor.directory_invalid")
            .at(crate::infra::error::location(
                "lunar.toml",
                None,
                Some(&format!("vendor {id}")),
            ))
            .hint("clone the vendor repository into the vendor's local directory and retry")
            .next("lunar vendor show"),
    )
}

/// The commit `reference` names in the clone `local`; `None` when the clone
/// has no such ref. Any other failure of git is an error, never taken for
/// absence.
pub fn resolve(tmp: &Path, local: &Path, reference: &str) -> Result<Option<String>> {
    if reference.starts_with("refs/heads/") {
        let listing = git::locked_output(
            tmp,
            local,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(objecttype)",
                "--",
                reference,
            ],
        )?;
        return Ok(String::from_utf8_lossy(&listing)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(name, _)| *name == reference)
            .and_then(|(_, object)| object.strip_suffix(" commit"))
            .map(str::to_string));
    }
    let spec = format!("{reference}^{{commit}}");
    let args = ["rev-parse", "--verify", "-q", "--end-of-options", &spec];
    let output = git::locked_command(tmp, local, &args)
        .output()
        .context("cannot run git")?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        )),
        // `--verify -q` exits 1 without output for a ref that does not
        // exist.
        Some(1) if output.stdout.is_empty() => Ok(None),
        _ => Err(git::failure(&args, output.status, &output.stderr)),
    }
}

/// What a commit of a vendor holds: its namespace and module groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitContents {
    pub namespace: String,
    pub groups: Vec<LockedGroup>,
}

/// Reads and checks `commit` of the clone `local` of the vendor `entry` for
/// the KMI branch `branch`: its `vendor.toml`, that it holds no feature,
/// and each `<dir>/group.toml`. `Err` lists every problem found, one
/// message each; a git failure is the outer error.
pub fn read_commit(
    project: &Project,
    tmp: &Path,
    entry: &VendorEntry,
    local: &Path,
    branch: &str,
    commit: &str,
) -> Result<std::result::Result<CommitContents, Vec<String>>> {
    let listing = git::locked_output(
        tmp,
        local,
        &["ls-tree", "-r", "-z", "--name-only", commit, "--"],
    )
    .with_context(|| {
        format!(
            "cannot list the files of commit {commit} of vendor {} in {}",
            entry.id,
            local.display()
        )
    })?;
    let paths: Vec<String> = listing
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    let mut problems = Vec::new();
    if !paths.iter().any(|p| p == VENDOR_FILE) {
        problems.push(format!(
            "{VENDOR_FILE} is missing; a vendor repository has one at its root (docs/en/spec/vendor.md)"
        ));
        return Ok(Err(problems));
    }
    let texts = cat_files(tmp, local, commit, &[VENDOR_FILE.to_string()])?;
    let manifest = match VendorManifest::parse(&String::from_utf8_lossy(&texts[VENDOR_FILE])) {
        Ok(manifest) => manifest,
        Err(messages) => {
            return Ok(Err(messages
                .into_iter()
                .map(|m| format!("{VENDOR_FILE}: {m}"))
                .collect()));
        }
    };
    problems.extend(manifest_problems(project, entry, branch, &manifest));
    for path in &paths {
        let name = path.rsplit('/').next().unwrap_or(path);
        if name == MANIFEST_FILE {
            problems.push(format!(
                "{path}: features (manifest.toml) of a vendor other than lunar are not supported yet"
            ));
        }
    }
    let allow = format!("{}/", crate::allow::ALLOW_DIR);
    if paths.iter().any(|p| p.starts_with(&allow)) {
        problems.push(format!(
            "{allow}: exemption entries of a vendor other than lunar are not supported yet"
        ));
    }
    let group_dirs: Vec<&str> = paths
        .iter()
        .filter_map(|p| {
            if p == GROUP_FILE {
                Some("")
            } else {
                p.strip_suffix(&format!("/{GROUP_FILE}"))
            }
        })
        .collect();
    let group_files: Vec<String> = group_dirs
        .iter()
        .filter(|dir| !dir.is_empty())
        .map(|dir| format!("{dir}/{GROUP_FILE}"))
        .collect();
    let texts = cat_files(tmp, local, commit, &group_files)?;
    let mut groups = Vec::new();
    for dir in &group_dirs {
        if dir.is_empty() {
            problems.push(format!(
                "{GROUP_FILE} at the repository root: a module group is a directory with a {GROUP_FILE}"
            ));
            continue;
        }
        let file = format!("{dir}/{GROUP_FILE}");
        if !is_external_path(dir) {
            problems.push(format!(
                "{file}: the directory must be names of letters, digits, '.', '_', '+' and '-'"
            ));
            continue;
        }
        if let Some(outer) = group_dirs
            .iter()
            .find(|o| !o.is_empty() && dir.starts_with(&format!("{o}/")))
        {
            problems.push(format!(
                "{file}: the directory lies in the module group {outer}"
            ));
            continue;
        }
        let id = format!("{}/{dir}", manifest.namespace);
        let prefix = format!("{dir}/");
        let files: Vec<String> = paths
            .iter()
            .filter_map(|p| p.strip_prefix(&prefix).map(str::to_string))
            .collect();
        let text = String::from_utf8_lossy(&texts[&file]).into_owned();
        match group_builder(&text, &id, branch, &files) {
            Ok(builder) => groups.push(LockedGroup {
                id,
                branch: branch.to_string(),
                builder,
                commit: commit.to_string(),
                from: format!("vendor:{}", entry.id),
                path: dir.to_string(),
            }),
            Err(messages) => problems.extend(messages.into_iter().map(|m| format!("{file}: {m}"))),
        }
    }
    if problems.is_empty() {
        Ok(Ok(CommitContents {
            namespace: manifest.namespace,
            groups,
        }))
    } else {
        Ok(Err(problems))
    }
}

/// The problems of the `vendor.toml` of a vendor of a source repository
/// for the KMI branch `branch`.
fn manifest_problems(
    project: &Project,
    entry: &VendorEntry,
    branch: &str,
    manifest: &VendorManifest,
) -> Vec<String> {
    let mut problems = Vec::new();
    let file = VENDOR_FILE;
    if manifest.id != entry.id {
        problems.push(format!(
            "{file}: id {:?} does not match the vendor {:?} of lunar.toml",
            manifest.id, entry.id
        ));
    }
    if !manifest
        .branches
        .iter()
        .any(|b| b == crate::build::feature::ANY_BRANCH || b == branch)
    {
        problems.push(format!(
            "{file}: branches ({}) does not list {branch}, the KMI branch this commit is locked for",
            manifest.branches.join(", ")
        ));
    }
    if !is_source_group_id(&format!("{}/x", manifest.namespace)) {
        problems.push(format!(
            "{file}: namespace {:?} must be {SOURCE_GROUP_PREFIX}<name>: a vendor other than lunar holds module groups only for now",
            manifest.namespace
        ));
    }
    for (key, used) in [
        ("members", !manifest.members.is_empty()),
        ("skip", !manifest.skip.is_empty()),
        ("plugins", !manifest.plugins.is_empty()),
        (
            "optional requires entries",
            manifest.optional().next().is_some(),
        ),
        (
            "requires entries with features = false",
            manifest.plugin_vendors().next().is_some(),
        ),
    ] {
        if used {
            problems.push(format!(
                "{file}: {key} of a vendor other than lunar is not supported yet"
            ));
        }
    }
    for id in manifest
        .required()
        .filter(|id| !manifest.optional().any(|dep| dep.id == *id))
    {
        if project.config.vendor(id).is_none() {
            problems.push(format!(
                "{file}: requires names {id}, which is not a vendor of lunar.toml"
            ));
        }
    }
    problems
}

/// Who builds the group of `text` (`group.toml`) with the ID `id`, for the
/// KMI branch `branch`; `files` are the paths of the group directory. A
/// file with `[msm]` is a group that lunar builds; any other must be the
/// format of the scripts (`docs/en/spec/group.md`).
pub fn group_builder(
    text: &str,
    id: &str,
    branch: &str,
    files: &[String],
) -> std::result::Result<BuiltBy, Vec<String>> {
    let table: toml::Table =
        toml::from_str(text).map_err(|err| vec![err.message().trim_end().to_string()])?;
    if table.contains_key("msm") {
        let manifest = GroupManifest::parse(text).map_err(|(message, _)| vec![message])?;
        let mut problems = manifest.validate();
        problems.extend(manifest.file_problems(files));
        if !manifest.branches.iter().any(|b| b == branch) {
            problems.push(format!(
                "branches ({}) does not list {branch}, the KMI branch it is locked for",
                manifest.branches.join(", ")
            ));
        }
        return if problems.is_empty() {
            Ok(BuiltBy::Lunar)
        } else {
            Err(problems)
        };
    }
    let mut problems = Vec::new();
    for key in table.keys() {
        if !SCRIPTS_GROUP_KEYS.contains(&key.as_str()) {
            problems.push(format!(
                "{key} is not a key of a group that the scripts build ({}), and the file has no [msm] table, which a group that lunar builds needs",
                SCRIPTS_GROUP_KEYS.join(", ")
            ));
        }
    }
    match table.get("id").and_then(toml::Value::as_str) {
        Some(written) if written == id => {}
        Some(written) => problems.push(format!(
            "id {written:?} must be the group ID {id:?} (the vendor's namespace and the directory)"
        )),
        None => problems.push(format!("id is missing; write id = {id:?}")),
    }
    if let Some(branches) = table.get("branches") {
        let listed: Option<Vec<&str>> = branches
            .as_array()
            .and_then(|items| items.iter().map(toml::Value::as_str).collect());
        match listed {
            None => problems.push("branches must be a list of KMI branch names".to_string()),
            Some(listed) if !listed.contains(&branch) => problems.push(format!(
                "branches ({}) does not list {branch}, the KMI branch it is locked for",
                listed.join(", ")
            )),
            Some(_) => {}
        }
    }
    if problems.is_empty() {
        Ok(BuiltBy::Scripts)
    } else {
        Err(problems)
    }
}

/// One KMI branch of a vendor in the output of `lunar vendor lock`.
#[derive(Debug, Clone, Serialize)]
pub struct LockedBranch {
    pub branch: String,
    #[serde(rename = "ref")]
    pub reference: String,
    /// `None` when the clone has no such branch.
    pub commit: Option<String>,
    pub previous: Option<String>,
    /// `new`, `changed`, `unchanged` or `not present`.
    pub state: &'static str,
    /// The module groups of the commit, by ID.
    pub groups: Vec<String>,
}

/// A vendor of a source repository in the output of `lunar vendor lock`.
#[derive(Debug, Clone, Serialize)]
pub struct BranchVendorLock {
    pub id: String,
    pub url: String,
    pub local: String,
    /// The `ref` of lunar.toml, with `{branch}`.
    #[serde(rename = "ref")]
    pub reference: String,
    pub branches: Vec<LockedBranch>,
    pub dirty: bool,
    pub dirty_files: Vec<String>,
    pub warnings: Vec<String>,
}

/// The hint for a KMI branch that the clone of a vendor does not have.
fn branch_hint(local: &Path, reference: &str) -> String {
    let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    format!("git -C {} branch {name} origin/{name}", local.display())
}

/// Locks every vendor of a source repository into `lock`: per KMI branch
/// whose ref the local clone has, the commit and its module groups. A KMI
/// branch the clone lacks is skipped and reported, unless the lock already
/// has it (a partial clone never removes a pin); a vendor whose clone has
/// none of the branches is an error.
pub fn lock(project: &Project, tmp: &Path, lock: &mut Lock) -> Result<Vec<BranchVendorLock>> {
    let branches = kmi_branches(project);
    let mut out = Vec::new();
    let mut namespaces: Vec<(String, String, String)> = Vec::new();
    for entry in project.config.branch_vendors() {
        let local = local_dir(project, entry);
        if !clone_exists(&local) {
            return Err(clone_missing(&entry.id, &local));
        }
        let mut rows = Vec::new();
        let mut entries = Vec::new();
        let mut groups = Vec::new();
        let mut problems = Vec::new();
        let mut missing_pins = Vec::new();
        for branch in &branches {
            let reference = entry
                .ref_for(branch)
                .ok_or_else(|| anyhow!("vendor {} has no ref", entry.id))?;
            let previous = lock.vendor_at(&entry.id, branch).map(|v| v.commit.clone());
            let Some(commit) = resolve(tmp, &local, &reference)? else {
                if previous.is_some() {
                    missing_pins.push(format!(
                        "{branch} ({reference}; {})",
                        branch_hint(&local, &reference)
                    ));
                }
                rows.push(LockedBranch {
                    branch: branch.clone(),
                    reference,
                    commit: None,
                    previous,
                    state: "not present",
                    groups: Vec::new(),
                });
                continue;
            };
            let contents = match read_commit(project, tmp, entry, &local, branch, &commit)? {
                Ok(contents) => contents,
                Err(found) => {
                    problems.extend(
                        found
                            .into_iter()
                            .map(|m| format!("vendor {}@{branch} ({commit}): {m}", entry.id)),
                    );
                    continue;
                }
            };
            namespaces.push((entry.id.clone(), branch.clone(), contents.namespace));
            rows.push(LockedBranch {
                branch: branch.clone(),
                reference: reference.clone(),
                state: match &previous {
                    None => "new",
                    Some(previous) if *previous == commit => "unchanged",
                    Some(_) => "changed",
                },
                commit: Some(commit.clone()),
                previous,
                groups: contents.groups.iter().map(|g| g.id.clone()).collect(),
            });
            groups.extend(contents.groups);
            entries.push(LockedVendor {
                id: entry.id.clone(),
                url: entry.url.clone(),
                commit,
                from: FROM_PROJECT.to_string(),
                branch: Some(branch.clone()),
                reference: Some(reference),
                tag: None,
            });
        }
        if !problems.is_empty() {
            return Err(ConfigError::many(problems)
                .with_at(crate::infra::error::location(VENDOR_FILE, None, None))
                .with_code("vendor.manifest_invalid")
                .with_hint(format!(
                    "fix vendor.toml and the group.toml files of vendor {} on the branches named, commit, and lock again (docs/en/spec/vendor.md)",
                    entry.id
                ))
                .with_next("lunar vendor check")
                .into());
        }
        if !missing_pins.is_empty() {
            return Err(anyhow!(
                "vendor {}: lunar.lock pins {}, but the local clone {} does not have the branch; a clone without the branch never removes its pin",
                entry.id,
                missing_pins.join(", "),
                local.display()
            )
            .coded(
                ErrorDetails::new("vendor.commit_missing")
                    .at(crate::infra::error::location(
                        "lunar.toml",
                        None,
                        Some(&format!("vendor {}", entry.id)),
                    ))
                    .hint("create the local branch from the remote one as the message shows, or remove the KMI branch from sources/, and lock again")
                    .next("lunar vendor show"),
            ));
        }
        if entries.is_empty() {
            return Err(ConfigError::new(format!(
                "vendor {}: the local clone {} has none of the branches {} for the KMI branches {}",
                entry.id,
                local.display(),
                entry.reference.as_deref().unwrap_or_default(),
                branches.join(", ")
            ))
            .with_at(crate::infra::error::location(
                "lunar.toml",
                None,
                Some(&format!("vendor {}", entry.id)),
            ))
            .with_code("vendor.not_locked")
            .with_hint(format!(
                "create the branch in the local clone ({}), or remove the vendor from lunar.toml",
                branch_hint(&local, &entry.ref_for("<branch>").unwrap_or_default())
            ))
            .with_next("lunar vendor show")
            .into());
        }
        let dirty_files = crate::build::vendor::dirty_files(tmp, &local)?;
        let mut warnings = Vec::new();
        if !dirty_files.is_empty() {
            warnings.push(format!(
                "the local clone of vendor {} has {} uncommitted change(s); the lock records the committed branches only",
                entry.id,
                dirty_files.len()
            ));
        }
        let head = resolve(tmp, &local, "HEAD").ok().flatten();
        if !entries.iter().any(|e| Some(&e.commit) == head.as_ref()) {
            warnings.push(format!(
                "the local clone of vendor {} is not on a locked branch; locking the commits of the branches",
                entry.id
            ));
        }
        for row in rows.iter().filter(|r| r.commit.is_none()) {
            warnings.push(format!(
                "vendor {}: the local clone has no {} for {}; not locked ({})",
                entry.id,
                row.reference,
                row.branch,
                branch_hint(&local, &row.reference)
            ));
        }
        lock.set_branch_vendor(&entry.id, entries, groups);
        out.push(BranchVendorLock {
            id: entry.id.clone(),
            url: entry.url.clone(),
            local: local.display().to_string(),
            reference: entry.reference.clone().unwrap_or_default(),
            branches: rows,
            dirty: !dirty_files.is_empty(),
            dirty_files,
            warnings,
        });
    }
    let overlaps = namespace_overlaps(&namespaces);
    if !overlaps.is_empty() {
        return Err(ConfigError::many(overlaps)
            .with_at(crate::infra::error::location(VENDOR_FILE, None, None))
            .with_code("vendor.manifest_invalid")
            .with_hint("give each vendor a namespace of its own under groups/ in its vendor.toml")
            .with_next("lunar vendor check")
            .into());
    }
    Ok(out)
}

/// Whether the namespace `a` is `b` or lies in it.
fn within(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/"))
}

/// The problems of overlapping namespaces: `(vendor, branch, namespace)`
/// of two different vendors where one namespace is the other or lies in
/// it.
pub fn namespace_overlaps(namespaces: &[(String, String, String)]) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, (vendor, branch, namespace)) in namespaces.iter().enumerate() {
        for (other, other_branch, other_namespace) in &namespaces[..index] {
            if other != vendor
                && (within(namespace, other_namespace) || within(other_namespace, namespace))
            {
                problems.push(format!(
                    "vendor {vendor}@{branch}: namespace {namespace} overlaps namespace {other_namespace} of vendor {other}@{other_branch}"
                ));
            }
        }
    }
    problems
}

/// One locked KMI branch of a vendor in `lunar vendor show`.
#[derive(Debug, Clone, Serialize)]
pub struct ShownBranch {
    pub branch: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub locked_commit: String,
    /// The commit of `ref` in the local clone; `None` without the branch or
    /// the clone.
    pub local_commit: Option<String>,
    pub locked_commit_present: bool,
    /// The module groups locked for the branch, by ID.
    pub groups: Vec<String>,
    pub state: &'static str,
}

/// The locked KMI branches of the vendor `entry`, with the state of the
/// local clone `local` (`exists`) for each.
pub fn shown_branches(
    project: &Project,
    tmp: &Path,
    lock: &Lock,
    entry: &VendorEntry,
    local: &Path,
    exists: bool,
) -> Vec<ShownBranch> {
    lock.vendors
        .iter()
        .filter(|v| v.id == entry.id)
        .filter_map(|v| v.branch.as_ref().map(|b| (v, b)))
        .map(|(locked, branch)| {
            let reference = locked.reference.clone().unwrap_or_default();
            let local_commit = exists
                .then(|| resolve(tmp, local, &reference).ok().flatten())
                .flatten();
            let present = exists && resolve(tmp, local, &locked.commit).ok().flatten().is_some();
            let state = if locked.branch_declaration(&project.config).is_err() {
                "locked url or ref differs from lunar.toml (run `lunar vendor lock`)"
            } else if !exists {
                "local clone missing"
            } else if !present {
                "locked commit is not in the local clone (git fetch)"
            } else if local_commit.as_deref() != Some(locked.commit.as_str()) {
                "local branch differs from the lock"
            } else {
                "in sync"
            };
            ShownBranch {
                branch: branch.clone(),
                reference,
                locked_commit: locked.commit.clone(),
                local_commit,
                locked_commit_present: present,
                groups: lock
                    .groups_for(branch)
                    .filter(|g| g.vendor() == entry.id)
                    .map(|g| g.id.clone())
                    .collect(),
                state,
            }
        })
        .collect()
}

/// `lunar vendor check` of the vendors of source repositories: each locked
/// commit, read again from the local clone with the checks of `lunar vendor
/// lock`, and the groups found compared with the lock. Problems are
/// messages by vendor; a vendor whose clone is missing is a note, not a
/// failure.
pub fn check(project: &Project, tmp: &Path, lock: &Lock) -> Result<BranchCheck> {
    for row in lock.vendors.iter().filter(|row| row.branch.is_some()) {
        row.branch_declaration(&project.config)?;
    }
    let mut out = BranchCheck::default();
    let mut namespaces = Vec::new();
    for entry in project.config.branch_vendors() {
        let local = local_dir(project, entry);
        if !clone_exists(&local) {
            out.notes.push(format!(
                "vendor {}: the local clone {} does not exist; its locked commits are not checked",
                entry.id,
                local.display()
            ));
            continue;
        }
        let locked: Vec<&LockedVendor> = lock
            .vendors
            .iter()
            .filter(|v| v.id == entry.id && v.branch.is_some())
            .collect();
        if locked.is_empty() {
            out.errors.push(format!(
                "vendor {}: lunar.lock locks no branch of it; run `lunar vendor lock`",
                entry.id
            ));
        }
        for vendor in locked {
            let branch = vendor.branch.as_deref().unwrap_or_default();
            let name = format!("vendor {}@{branch} ({})", entry.id, vendor.commit);
            if resolve(tmp, &local, &vendor.commit)?.is_none() {
                out.errors.push(format!(
                    "{name}: the locked commit is not in the local clone {}; fetch it there",
                    local.display()
                ));
                continue;
            }
            match read_commit(project, tmp, entry, &local, branch, &vendor.commit)? {
                Err(problems) => out
                    .errors
                    .extend(problems.into_iter().map(|m| format!("{name}: {m}"))),
                Ok(contents) => {
                    let found: BTreeMap<&str, &LockedGroup> =
                        contents.groups.iter().map(|g| (g.id.as_str(), g)).collect();
                    let recorded: BTreeMap<&str, &LockedGroup> = lock
                        .groups_for(branch)
                        .filter(|g| g.vendor() == entry.id)
                        .map(|g| (g.id.as_str(), g))
                        .collect();
                    if found != recorded {
                        out.errors.push(format!(
                            "{name}: the module groups of the commit ({}) are not those lunar.lock records ({}); run `lunar vendor lock`",
                            found.keys().copied().collect::<Vec<_>>().join(", "),
                            recorded.keys().copied().collect::<Vec<_>>().join(", ")
                        ));
                    }
                    namespaces.push((entry.id.clone(), branch.to_string(), contents.namespace));
                }
            }
        }
    }
    out.errors.extend(namespace_overlaps(&namespaces));
    Ok(out)
}

/// What [`check`] found.
#[derive(Debug, Clone, Default)]
pub struct BranchCheck {
    pub errors: Vec<String>,
    pub notes: Vec<String>,
}

/// The paths of the files below the group directory `dir` of `commit` of
/// the clone `local`, relative to the directory.
pub fn group_paths(tmp: &Path, local: &Path, commit: &str, dir: &str) -> Result<Vec<String>> {
    let listing = git::locked_output(
        tmp,
        local,
        &["ls-tree", "-r", "-z", "--name-only", commit, "--", dir],
    )
    .with_context(|| {
        format!(
            "cannot list {dir} of commit {commit} in {}",
            local.display()
        )
    })?;
    let prefix = format!("{dir}/");
    Ok(listing
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            String::from_utf8_lossy(name)
                .strip_prefix(&prefix)
                .map(str::to_string)
        })
        .collect())
}

/// The files of `paths` (relative to the group directory `dir`, as
/// [`group_paths`] lists them) of `commit` of the clone `local`, without
/// `group.toml` and without the files of the `[trees]` directories of
/// `manifest`.
pub fn group_files(
    tmp: &Path,
    local: &Path,
    commit: &str,
    dir: &str,
    paths: &[String],
    manifest: &GroupManifest,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let prefix = format!("{dir}/");
    let wanted: Vec<String> = paths
        .iter()
        .filter(|rel| rel.as_str() != GROUP_FILE && !manifest.in_tree(rel))
        .map(|rel| format!("{prefix}{rel}"))
        .collect();
    Ok(cat_files(tmp, local, commit, &wanted)?
        .into_iter()
        .map(|(path, data)| (path[prefix.len()..].to_string(), data))
        .collect())
}

/// The `group.toml` of the group directory `dir` of `commit` of the clone
/// `local`.
pub fn group_text(tmp: &Path, local: &Path, commit: &str, dir: &str) -> Result<String> {
    let file = format!("{dir}/{GROUP_FILE}");
    let mut texts = cat_files(tmp, local, commit, std::slice::from_ref(&file))?;
    let data = texts
        .remove(&file)
        .ok_or_else(|| anyhow!("{file} is not in commit {commit}"))?;
    String::from_utf8(data).map_err(|_| anyhow!("{file} of commit {commit} is not UTF-8"))
}

/// The namespace of the vendor at `commit`, which prefixes its group IDs.
pub(crate) fn vendor_namespace(tmp: &Path, local: &Path, commit: &str) -> Result<String> {
    let texts = cat_files(tmp, local, commit, &[VENDOR_FILE.to_string()])?;
    let manifest = VendorManifest::parse(&String::from_utf8_lossy(&texts[VENDOR_FILE]))
        .map_err(ConfigError::many)?;
    Ok(manifest.namespace)
}

/// The commit of a vendor that a build reads a group from: the `entry`
/// locked for `branch` at `commit`, present in its local clone; the clone.
pub fn require_commit(
    project: &Project,
    tmp: &Path,
    lock: &Lock,
    id: &str,
    branch: &str,
    commit: &str,
) -> Result<PathBuf> {
    let locked = lock
        .vendor_at(id, branch)
        .filter(|v| v.commit == commit)
        .ok_or_else(|| {
            vendor_lock_mismatch(format!(
                "lunar.lock does not lock vendor {id} for {branch} at commit {commit}"
            ))
        })?;
    let entry = locked.branch_declaration(&project.config)?;
    let local = local_dir(project, entry);
    if !clone_exists(&local) {
        return Err(clone_missing(id, &local));
    }
    if resolve(tmp, &local, commit)?.is_none() {
        return Err(anyhow!(
            "the commit {commit} of vendor {id} locked for {branch} is not in {}; fetch it there or run `lunar vendor lock`",
            local.display()
        )
        .coded(
            ErrorDetails::new("vendor.commit_missing")
                .hint("fetch the locked commit in the vendor's local clone or lock its current branch")
                .next("lunar vendor show")
                .next("lunar vendor lock"),
        ));
    }
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LUNAR_GROUP: &str = r#"
id = "wifi"
description = "s"
branches = ["android14-6.1"]
externals = ["msm", "ipa", "rmnet"]
replaces = ["a"]
[trees]
platform = "platform"
[msm]
external = "msm"
defconfig = "gki_defconfig"
target = "pineapple"
[crc]
dataipa = "ipa"
dataipa_kconfig = "config/Kconfig"
dataipa_defconfig = "config/dataipa_GKI.conf"
ipam_objects = ["drivers/a.o"]
rmnet = "rmnet"
rmnet_header = "mem/rmnet_mem.h"
hwid_stub = "crc/hwid_stub.c"
[[member]]
name = "a"
tree = "platform"
kdir = "a"
sources = ["a/a.c"]
"#;

    fn files(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_group_with_msm_is_built_by_lunar_and_its_trees_are_checked() {
        let all = files(&["crc/hwid_stub.c", "include/hwid.h", "platform/a/a.c"]);
        assert_eq!(
            group_builder(LUNAR_GROUP, "groups/demo/wifi", "android14-6.1", &all),
            Ok(BuiltBy::Lunar)
        );
        let problems = group_builder(
            LUNAR_GROUP,
            "groups/demo/wifi",
            "android14-6.1",
            &files(&["crc/hwid_stub.c", "include/hwid.h"]),
        )
        .unwrap_err();
        assert_eq!(
            problems,
            ["trees.platform: platform is not a directory of the group"]
        );
        let problems =
            group_builder(LUNAR_GROUP, "groups/demo/wifi", "android17-6.18", &all).unwrap_err();
        assert!(
            problems[0].contains("does not list android17-6.18"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_group_without_msm_must_be_the_scripts_format() {
        let scripts = "id = \"groups/acme/chip-alpha\"\ndescription = \"d\"\nbranches = [\"android17-6.18\"]\nbase_config = [\"c.bzl\"]\n";
        assert_eq!(
            group_builder(scripts, "groups/acme/chip-alpha", "android17-6.18", &[]),
            Ok(BuiltBy::Scripts)
        );
        // A misspelled [msm] is no silent scripts group.
        let misspelled = LUNAR_GROUP.replace("[msm]", "[mms]");
        let problems =
            group_builder(&misspelled, "groups/demo/wifi", "android14-6.1", &[]).unwrap_err();
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("mms is not a key") && p.contains("[msm]")),
            "{problems:?}"
        );
        let other =
            group_builder(scripts, "groups/acme/other-chip", "android17-6.18", &[]).unwrap_err();
        assert_eq!(
            other,
            [
                "id \"groups/acme/chip-alpha\" must be the group ID \"groups/acme/other-chip\" (the vendor's namespace and the directory)"
            ]
        );
        let branch =
            group_builder(scripts, "groups/acme/chip-alpha", "android14-6.1", &[]).unwrap_err();
        assert!(
            branch[0].contains("does not list android14-6.1"),
            "{branch:?}"
        );
    }

    #[test]
    fn namespaces_of_two_vendors_must_not_overlap() {
        let entry = |v: &str, b: &str, n: &str| (v.to_string(), b.to_string(), n.to_string());
        assert!(
            namespace_overlaps(&[
                entry("qcom", "a", "groups/qcom"),
                entry("qcom", "b", "groups/qcom"),
                entry("oplus", "a", "groups/oplus"),
            ])
            .is_empty()
        );
        assert_eq!(
            namespace_overlaps(&[
                entry("qcom", "a", "groups/qcom"),
                entry("qcomx", "a", "groups/qcom/x"),
            ]),
            [
                "vendor qcomx@a: namespace groups/qcom/x overlaps namespace groups/qcom of vendor qcom@a"
            ]
        );
    }
}
