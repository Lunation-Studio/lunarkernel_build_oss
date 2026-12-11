// SPDX-License-Identifier: Apache-2.0
//! The project's vendor graph: the vendors with features of the feature
//! index and each vendor without features of lunar.toml, read from the
//! commit that the lock records for it (its local clone's objects). A
//! source repository vendor (an entry with `ref`) is not part of it.
//!
//! A repository's own checks only record a `requires` entry with
//! `features = false` ([`VendorIndex::plugin_vendor_deps`]); the graph
//! checks what it names against lunar.toml and the lock, what each vendor
//! without features requires in turn, that no cycle runs through the
//! whole graph, and the data directories that the plugins of a vendor
//! without features read at the roots of the vendors that require it.
//! The optional vendors with features that a vendor without features
//! names and the project does not load are kept on its node, for the
//! judgement of its own plugins' `requires`: they never enter the feature
//! index's [`VendorIndex::absent`].
//!
//! `lunar vendor lock` checks the lock it is about to write; the commands
//! that use the lock check the lock as it is ([`attach`], [`report`]).
//! `lunar lock --tool`, `lunar external lock` and the indexes built
//! without a project do not check it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;

use crate::build::index::{VendorIndex, vendor_error, vendor_path};
use crate::build::problem::{Problem, codes};
use crate::build::vendor_manifest::{AbsentVendor, VENDOR_FILE, VendorDep, VendorManifest};
use crate::config::lock::Lock;
use crate::config::{Project, VendorEntry};
use crate::infra::home::Home;
use crate::plugin::vendor::{Declarations, Declared};

/// The vendors of lunar.toml locked at one commit (the entries without
/// `ref`), by kind ([`kinds`]).
#[derive(Debug, Default)]
pub struct Kinds<'a> {
    /// The repositories with features: `lunar` first, then each other
    /// entry whose locked commit has a root vendor.toml that sets
    /// `namespace`.
    pub features: Vec<&'a VendorEntry>,
    /// The vendors without features: every other entry, those without a
    /// lock row or whose kind cannot be read at their locked commit too,
    /// whose own reads then report why.
    pub plugins: Vec<&'a VendorEntry>,
    /// The entries of `plugins` with a lock row whose kind cannot be read
    /// at their locked commit, each with why: one of them may be a
    /// repository with features, so the project index stops on them.
    pub unreadable: Vec<(&'a VendorEntry, anyhow::Error)>,
}

/// The vendors of `project` locked at one commit, by the kind of the
/// commit that `lock` locks for each, read from its local clone (git runs
/// with `tmp`); each list in the order of
/// [`crate::config::ProjectConfig::single_vendors`].
pub fn kinds<'a>(project: &'a Project, tmp: &Path, lock: &Lock) -> Kinds<'a> {
    let mut out = Kinds::default();
    for entry in project.config.single_vendors() {
        if entry.id == crate::config::LUNAR_VENDOR {
            out.features.push(entry);
            continue;
        }
        let Some(row) = lock.vendor(&entry.id) else {
            out.plugins.push(entry);
            continue;
        };
        let kind = crate::build::vendor::locked_kind_or_why(
            tmp,
            &crate::build::vendor::entry_dir(project, entry),
            &row.commit,
        );
        match kind {
            Ok(true) => out.features.push(entry),
            Ok(false) => out.plugins.push(entry),
            Err(err) => {
                out.plugins.push(entry);
                out.unreadable.push((entry, err));
            }
        }
    }
    out
}

/// The repository of each vendor at the commits of `lock`, read from the
/// local clones of `project` (git runs with `tmp`): for each vendor row
/// locked at one commit whose entry lunar.toml still has, every vendor ID
/// that a repository with features declares at that commit (its root
/// vendor.toml and its members, `lunar` alone for lunar's repository
/// without one) and the ID of a vendor without features, each with the
/// URL of the row. A row whose kind or commit cannot be read gives
/// nothing (an unreadable kind is never taken for a vendor without
/// features), and an ID that two rows give is left out: what is not in
/// the map approves nothing.
pub fn owners_at(project: &Project, tmp: &Path, lock: &Lock) -> crate::config::trust::OwnerMap {
    owners_except(project, tmp, lock, &BTreeSet::new())
}

/// [`owners_at`] that reads nothing of the rows of the vendors `unread`,
/// which give nothing: the commands that change some vendors leave out
/// the old commit of a vendor they move when they did not check
/// trust.toml for it ([`crate::build::vendor::LockMode::Only`]). The map
/// is still the one of `lock` ([`crate::config::trust::OwnerMap::read_at`]).
pub fn owners_except(
    project: &Project,
    tmp: &Path,
    lock: &Lock,
    unread: &BTreeSet<String>,
) -> crate::config::trust::OwnerMap {
    let mut urls: BTreeMap<String, String> = BTreeMap::new();
    let mut twice: BTreeSet<String> = BTreeSet::new();
    for row in lock.vendors.iter().filter(|row| row.branch.is_none()) {
        if unread.contains(&row.id) {
            continue;
        }
        let Some(entry) = project
            .config
            .vendor(&row.id)
            .filter(|entry| entry.reference.is_none())
        else {
            continue;
        };
        let local = crate::build::vendor::entry_dir(project, entry);
        let features = if entry.id == crate::config::LUNAR_VENDOR {
            Ok(true)
        } else {
            crate::build::vendor::locked_kind_or_why(tmp, &local, &row.commit)
        };
        let ids = match features {
            Ok(true) => {
                match crate::plugin::vendor::vendor_ids_at(tmp, &local, &row.id, &row.commit) {
                    Ok(ids) => ids,
                    Err(_) => continue,
                }
            }
            Ok(false) => vec![row.id.clone()],
            Err(_) => continue,
        };
        for id in ids {
            if urls.insert(id.clone(), row.url.clone()).is_some() {
                twice.insert(id);
            }
        }
    }
    for id in twice {
        urls.remove(&id);
    }
    crate::config::trust::OwnerMap {
        rows: crate::config::trust::single_rows(lock),
        urls,
    }
}

/// A vendor without features of the project, as its locked commit has it.
#[derive(Debug, Clone)]
pub struct FeaturelessVendor {
    pub id: String,
    /// Its URL in lunar.toml.
    pub url: String,
    pub commit: String,
    pub manifest: VendorManifest,
    /// The plugins its vendor.toml declares at the commit, except those
    /// that the project's plugins override (all of them for the lock
    /// audit).
    pub plugins: Vec<Declared>,
    /// The optional vendors with features that it requires and the
    /// project does not load, as the identity rules of optional vendors
    /// merge them with the feature index's: only its own plugins' feature
    /// entries see them.
    pub absent: Vec<AbsentVendor>,
}

impl FeaturelessVendor {
    /// The node of `entry` at `commit`, read as `manifest` and
    /// `declarations`.
    pub fn of(
        entry: &VendorEntry,
        commit: &str,
        manifest: VendorManifest,
        declarations: Declarations,
    ) -> FeaturelessVendor {
        FeaturelessVendor {
            id: entry.id.clone(),
            url: entry.url.clone(),
            commit: commit.to_string(),
            manifest,
            plugins: declarations.plugins,
            absent: Vec::new(),
        }
    }
}

/// What [`check`] finds besides its problems: the vendors without features
/// of lunar.toml that a loaded vendor requires but the graph has no node
/// for (the lock does not lock them, or their commit cannot be read).
#[derive(Debug, Default)]
pub struct Missing {
    pub ids: Vec<String>,
}

/// The vendors without features that `lock` locks, each read at its
/// commit, and those it does not lock or whose commit cannot be read
/// (with why): an error only once something requires them, or when the
/// lock has plugins of a vendor that cannot be read. Without
/// `overrides`, the project's plugins are not read and every plugin that
/// a locked commit declares is kept, as the lock audit needs.
fn locked_nodes(
    project: &Project,
    home: &Home,
    lock: &Lock,
    overrides: bool,
) -> Result<(Vec<FeaturelessVendor>, BTreeMap<String, anyhow::Error>)> {
    let mut nodes = Vec::new();
    let mut missing = BTreeMap::new();
    for entry in kinds(project, &home.tmp_dir()?, lock).plugins {
        if lock.vendors.iter().all(|row| row.id != entry.id) {
            missing.insert(
                entry.id.clone(),
                crate::build::vendor::locked_single(project, lock, entry)
                    .err()
                    .unwrap_or_else(|| anyhow::anyhow!("vendor {} is not locked", entry.id)),
            );
            continue;
        }
        let from = format!("vendor:{}", entry.id);
        let locked = match crate::build::vendor::locked_commit_of(project, home, lock, entry) {
            Ok(locked) => locked,
            Err(err) if lock.plugins.iter().any(|p| p.from == from) => return Err(err),
            Err(err) => {
                missing.insert(entry.id.clone(), err);
                continue;
            }
        };
        let (manifest, declarations) = crate::plugin::vendor::declared_featureless(
            &locked.tmp,
            &locked.repo,
            &entry.id,
            &locked.commit,
            || {
                if overrides {
                    crate::plugin::own_plugins(project)
                } else {
                    Ok(Vec::new())
                }
            },
        )?;
        nodes.push(FeaturelessVendor::of(
            entry,
            &locked.commit,
            manifest,
            declarations,
        ));
    }
    Ok((nodes, missing))
}

/// Checks the project's vendor graph of `index` and the vendors without
/// features of the lock as it is, then gives `index` those vendors. A
/// problem stops the command (`vendor.dependency_invalid` or
/// `vendor.manifest_invalid`), and so does a vendor without features that
/// a loaded vendor requires and the lock does not lock
/// (`vendor.not_locked`).
pub fn attach(project: &Project, home: &Home, index: &mut VendorIndex) -> Result<()> {
    attach_with(
        project,
        home,
        index,
        &crate::build::vendor::VendorInput::locked(),
    )
}

/// [`attach`] with the lock that `input` read.
pub fn attach_with(
    project: &Project,
    home: &Home,
    index: &mut VendorIndex,
    input: &crate::build::vendor::VendorInput,
) -> Result<()> {
    let problems = report_with(project, home, index, input)?;
    if problems.is_empty() {
        Ok(())
    } else {
        Err(vendor_error(problems))
    }
}

/// The feature index of the lunar vendor's commit in `lock`, with the
/// other repositories with features at their commits in `lock`
/// ([`crate::build::vendor::project_index`]), with the project's vendor
/// graph checked and attached ([`attach`]): a problem of the graph is an
/// error. `Ok(Err(why))` when those commits cannot be read or indexed: a
/// command that judges plugins without it says why.
pub fn locked_index(
    project: &Project,
    home: &Home,
    lock: &Lock,
) -> Result<std::result::Result<VendorIndex, String>> {
    let index = locked_project_index(project, home, lock);
    match index {
        Ok(mut index) => {
            attach(project, home, &mut index)?;
            Ok(Ok(index))
        }
        Err(err) => Ok(Err(format!("{err:#}"))),
    }
}

/// The feature index of the repositories with features at their commits
/// in `lock` ([`crate::build::vendor::project_index`]), without the graph.
fn locked_project_index(project: &Project, home: &Home, lock: &Lock) -> Result<VendorIndex> {
    let locked = crate::build::vendor::locked_commit_in(project, home, lock)?;
    let main = VendorIndex::part_from_commit(&locked.tmp, &locked.repo, &locked.commit)?;
    crate::build::vendor::project_index(project, home, Some(lock), main)
}

/// [`attach`] for `lunar vendor check`: the problems of the graph are
/// returned instead of stopping the command, and `index` gets the vendors
/// without features either way.
pub fn report(project: &Project, home: &Home, index: &mut VendorIndex) -> Result<Vec<Problem>> {
    report_with(
        project,
        home,
        index,
        &crate::build::vendor::VendorInput::locked(),
    )
}

/// [`report`] with the lock that `input` read.
fn report_with(
    project: &Project,
    home: &Home,
    index: &mut VendorIndex,
    input: &crate::build::vendor::VendorInput,
) -> Result<Vec<Problem>> {
    // The plugins of the index act as the lock of this input records.
    index.bind_lock(input, home);
    let others = project
        .config
        .single_vendors()
        .iter()
        .any(|entry| entry.id != crate::config::LUNAR_VENDOR);
    if !others && index.plugin_vendor_deps.is_empty() {
        return Ok(id_clashes(project, &[], index));
    }
    let lock = input.lock(project)?;
    report_in(project, home, index, lock, true)
}

/// [`report`] with the vendors without features of `lock`, read with or
/// without the project's `overrides` ([`locked_nodes`]).
fn report_in(
    project: &Project,
    home: &Home,
    index: &mut VendorIndex,
    lock: &Lock,
    overrides: bool,
) -> Result<Vec<Problem>> {
    let (mut nodes, mut unreadable) = locked_nodes(project, home, lock, overrides)?;
    let plugins = kinds(project, &home.tmp_dir()?, lock).plugins;
    let (problems, missing) = check(project, &plugins, index, &mut nodes);
    if let Some(id) = missing.ids.first() {
        return Err(unreadable
            .remove(id)
            .unwrap_or_else(|| anyhow::anyhow!("vendor {id} cannot be read")));
    }
    index.featureless = nodes;
    Ok(problems)
}

/// `E-VENDOR` for each vendor with features of `index` whose ID is also
/// that of a source repository vendor or a vendor without features of
/// lunar.toml (`plugins`): vendor IDs are unique across every vendor, and
/// the scope of a plugin, the module groups it may read and the lock rows
/// all name vendors by ID.
fn id_clashes(project: &Project, plugins: &[&VendorEntry], index: &VendorIndex) -> Vec<Problem> {
    let config = &project.config;
    index
        .vendors
        .iter()
        .filter_map(|vendor| {
            let id = vendor.id();
            let kind = if config.branch_vendors().iter().any(|e| e.id == id) {
                "a source repository vendor"
            } else if plugins.iter().any(|e| e.id == id) {
                "a vendor without features"
            } else {
                return None;
            };
            Some(Problem::new(
                codes::E_VENDOR,
                None,
                vendor.file(),
                format!(
                    "vendor {id} of the {} repository has the ID of {kind} of lunar.toml; vendor IDs are unique across every vendor",
                    index.repository_of_vendor(id)
                ),
            ))
        })
        .collect()
}

/// The problems of the project's vendor graph: the vendors with features
/// of `index` and the vendors without features `nodes` (whose `absent`
/// this fills in) of the entries `plugins`, the vendors without features
/// of lunar.toml. All are `E-VENDOR-DEP`, except the data directories'
/// and an ID that two vendors share (`E-VENDOR`).
pub fn check(
    project: &Project,
    plugins: &[&VendorEntry],
    index: &VendorIndex,
    nodes: &mut [FeaturelessVendor],
) -> (Vec<Problem>, Missing) {
    let branch: BTreeSet<&str> = project
        .config
        .branch_vendors()
        .into_iter()
        .map(|e| e.id.as_str())
        .collect();
    let featureless: BTreeSet<&str> = plugins.iter().map(|e| e.id.as_str()).collect();
    let mut problems = id_clashes(project, plugins, index);
    let mut missing = Missing::default();
    let count = index.vendors.len();
    let feature = |id: &str| index.vendors.iter().position(|v| v.id() == id);
    let node = |id: &str| nodes.iter().position(|n| n.id == id);
    let mut edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count + nodes.len()];
    for (i, vendor) in index.vendors.iter().enumerate() {
        for id in vendor.manifest.required() {
            if let Some(j) = feature(id)
                && i != j
            {
                edges[i].insert(j);
            }
        }
    }
    for dep in &index.plugin_vendor_deps {
        let Some(from) = feature(&dep.declared_by) else {
            continue;
        };
        let file = index.vendors[from].file();
        let id = dep.id.as_str();
        let mut push = |message: String| {
            problems.push(Problem::new(
                codes::E_VENDOR_DEP,
                None,
                file.clone(),
                message,
            ));
        };
        if branch.contains(id) {
            push(format!(
                "requires {{ id = \"{id}\", features = false }}, but {id} is a source repository vendor of lunar.toml (it has ref); features = false names a vendor without features"
            ));
        } else if let Some(k) = node(id) {
            edges[from].insert(count + k);
        } else if featureless.contains(id) {
            need(id, &mut missing);
        } else if !dep.optional {
            push(format!(
                "requires {{ id = \"{id}\", features = false }}, but lunar.toml lists no vendor {id} without ref; add it to the vendor list of lunar.toml or write optional = true"
            ));
        }
    }
    // The absent optional vendors with features of the feature index, with
    // those that the vendors without features name: one identity each.
    let mut absent: BTreeMap<String, AbsentVendor> = index
        .absent
        .iter()
        .map(|a| (a.id.clone(), a.clone()))
        .collect();
    let mut own_absent: Vec<Vec<String>> = vec![Vec::new(); nodes.len()];
    for (k, current) in nodes.iter().enumerate() {
        let mut push = |message: String| {
            problems.push(Problem::new(
                codes::E_VENDOR_DEP,
                None,
                VENDOR_FILE,
                format!("vendor {}: {message}", current.id),
            ));
        };
        for dep in &current.manifest.requires {
            match dep {
                VendorDep::Hard(id) => {
                    if let Some(j) = feature(id) {
                        edges[count + k].insert(j);
                    } else if branch.contains(id.as_str()) {
                        push(branch_named(id));
                    } else if featureless.contains(id.as_str()) {
                        push(format!(
                            "requires names vendor {id}, a vendor without features; write {{ id = \"{id}\", features = false }}"
                        ));
                    } else {
                        push(format!(
                            "requires names vendor {id}, which is not loaded; it comes with a vendor repository or export that this project does not load"
                        ));
                    }
                }
                VendorDep::Optional(opt) => {
                    let id = opt.id.as_str();
                    if let Some(j) = feature(id) {
                        let namespace = &index.vendors[j].manifest.namespace;
                        if opt.namespace != *namespace {
                            push(format!(
                                "requires names optional vendor {id} with namespace {:?}, but it is loaded with namespace {namespace:?}",
                                opt.namespace
                            ));
                        }
                        edges[count + k].insert(j);
                    } else if branch.contains(id) {
                        push(branch_named(id));
                    } else if featureless.contains(id) {
                        push(format!(
                            "requires names vendor {id}, a vendor without features; write {{ id = \"{id}\", features = false, optional = true }}"
                        ));
                    } else {
                        match crate::build::vendor_manifest::add_absent(
                            &mut absent,
                            &index.vendors,
                            id,
                            &opt.namespace,
                            &current.id,
                        ) {
                            Ok(()) => own_absent[k].push(id.to_string()),
                            Err(message) => push(message),
                        }
                    }
                }
                VendorDep::Plugins(dep) => {
                    let id = dep.id.as_str();
                    if branch.contains(id) {
                        push(branch_named(id));
                    } else if feature(id).is_some() {
                        push(format!("vendor {id} has features; drop features = false"));
                    } else if let Some(l) = node(id) {
                        edges[count + k].insert(count + l);
                    } else if featureless.contains(id) {
                        need(id, &mut missing);
                    } else if !dep.optional {
                        push(format!(
                            "requires {{ id = \"{id}\", features = false }}, but lunar.toml lists no vendor {id} without ref; add it to the vendor list of lunar.toml or write optional = true"
                        ));
                    }
                }
            }
        }
    }
    if let Some(cycle) = crate::build::relations::find_cycle(&edges) {
        let name = |i: usize| {
            if i < count {
                index.vendors[i].id().to_string()
            } else {
                nodes[i - count].id.clone()
            }
        };
        let chain: Vec<String> = cycle.iter().map(|&i| name(i)).collect();
        let file = if cycle[0] < count {
            index.vendors[cycle[0]].file()
        } else {
            VENDOR_FILE.to_string()
        };
        problems.push(Problem::new(
            codes::E_VENDOR_DEP,
            None,
            file,
            format!(
                "vendors depend on each other in a cycle: {}",
                chain.join(" -> ")
            ),
        ));
    }
    for (current, ids) in nodes.iter_mut().zip(own_absent) {
        current.absent = ids
            .iter()
            .filter_map(|id| absent.get(id).cloned())
            .collect();
    }
    problems.extend(data_problems(index, nodes));
    problems.extend(cross_data_problems(index));
    (problems, missing)
}

fn need(id: &str, missing: &mut Missing) {
    if !missing.ids.iter().any(|m| m == id) {
        missing.ids.push(id.to_string());
    }
}

fn branch_named(id: &str) -> String {
    format!(
        "requires names {id}, a source repository vendor of lunar.toml (it has ref); a vendor without features requires only vendors of the lunar repository and vendors without features"
    )
}

/// The loaded vendors with features of `index` that require the vendor
/// without features `id` directly (`{ id, features = false }`): those
/// whose features and data its plugins see, of every repository with
/// features: lunar.lock records each of them on the rows of its plugins
/// ([`crate::plugin::hook::lock_scope`]).
pub fn requirers<'i>(index: &'i VendorIndex, id: &str) -> Vec<&'i str> {
    let mut out: Vec<&str> = Vec::new();
    for dep in index.plugin_vendor_deps.iter().filter(|d| d.id == id) {
        if let Some(vendor) = index.vendor_by_id(&dep.declared_by)
            && !out.contains(&vendor.id())
        {
            out.push(vendor.id());
        }
    }
    out
}

/// The data directories of the plugins of `nodes` at the roots of the
/// vendors that see them, each checked: it holds no file that the feature
/// index reads (`manifest.toml`, `group.toml`, `subsystem.toml`), and it
/// does not lie in the directory of another vendor (a member's directory
/// one level below the root, say). Both are `E-VENDOR`: the feature index
/// keeps its files whatever the plugins of another repository read.
fn data_problems(index: &VendorIndex, nodes: &[FeaturelessVendor]) -> Vec<Problem> {
    let mut out = Vec::new();
    for current in nodes {
        let seen_by = requirers(index, &current.id);
        for declared in &current.plugins {
            for name in declared
                .manifest
                .data
                .iter()
                .filter(|n| crate::plugin::hook::valid_data_name(n))
            {
                for vendor in seen_by.iter().filter_map(|id| index.vendor_by_id(id)) {
                    let dir = vendor_path(vendor, name);
                    let subject = format!(
                        "{dir}/ is the data directory {name} of plugin {} (vendor {}) at the root of vendor {}",
                        declared.manifest.name,
                        current.id,
                        vendor.id()
                    );
                    // In the vendor's own repository: the root vendor of
                    // another one has its data directories anywhere in it.
                    let repo = index.repository_of_vendor(vendor.id());
                    let owner = index
                        .vendor_in(repo, &dir)
                        .map_or(crate::config::LUNAR_VENDOR, |v| v.id());
                    if owner != vendor.id() {
                        out.push(Problem::new(
                            codes::E_VENDOR,
                            None,
                            vendor.file(),
                            format!(
                                "{subject}, but it lies in the directory of vendor {owner}; a data directory holds files of the vendor at whose root it is: rename it"
                            ),
                        ));
                    } else if let Some(held) = index_files_in(index, repo, &dir) {
                        out.push(Problem::new(
                            codes::E_VENDOR,
                            None,
                            vendor.file(),
                            format!(
                                "{subject} and holds {held}; a data directory of a vendor without features holds no features, module groups or subsystems: rename it or move them"
                            ),
                        ));
                    }
                }
            }
        }
    }
    out
}

/// The data directories of the plugins that the vendors with features of
/// `index` declare at the roots of the vendors of another repository that
/// their scope sees ([`crate::plugin::hook::Scope`]), each checked as
/// [`data_problems`] checks those of the vendors without features: in the
/// repository of the vendor at whose root it is, it lies in that vendor's
/// own directory and holds no feature, module group or subsystem. Each
/// repository's index checks the data directories within it; only the
/// composed index knows who sees across repositories.
fn cross_data_problems(index: &VendorIndex) -> Vec<Problem> {
    let mut out = Vec::new();
    for plugin in &index.plugins {
        let Some(table) = plugin
            .bytes
            .as_deref()
            .and_then(|bytes| toml::from_str::<toml::Table>(&String::from_utf8_lossy(bytes)).ok())
        else {
            continue;
        };
        let names: Vec<&str> = table
            .get("data")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .filter(|n| crate::plugin::hook::valid_data_name(n))
            .collect();
        if names.is_empty() {
            continue;
        }
        let own = index.repository_of_vendor(&plugin.vendor);
        let scope = crate::plugin::hook::Scope::of_vendor(index, &plugin.vendor);
        let seen = scope.seen_in(index);
        for vendor in seen
            .iter()
            .filter_map(|id| index.vendor_by_id(id))
            .filter(|v| index.repository_of_vendor(v.id()) != own)
        {
            let repo = index.repository_of_vendor(vendor.id());
            for name in &names {
                let dir = vendor_path(vendor, name);
                let subject = format!(
                    "{dir}/ of repository {repo} is the data directory {name} of plugin {} (vendor {}) at the root of vendor {}",
                    plugin.name,
                    plugin.vendor,
                    vendor.id()
                );
                let owner = index
                    .vendor_in(repo, &dir)
                    .map_or(crate::config::LUNAR_VENDOR, |v| v.id());
                if owner != vendor.id() {
                    out.push(Problem::new(
                        codes::E_VENDOR,
                        None,
                        vendor.file(),
                        format!(
                            "{subject}, but it lies in the directory of vendor {owner}; a data directory holds files of the vendor at whose root it is: rename it"
                        ),
                    ));
                } else if let Some(held) = index_files_in(index, repo, &dir) {
                    out.push(Problem::new(
                        codes::E_VENDOR,
                        None,
                        vendor.file(),
                        format!(
                            "{subject} and holds {held}; a data directory of a plugin of another repository holds no features, module groups or subsystems: rename it or move them"
                        ),
                    ));
                }
            }
        }
    }
    out
}

/// What of the feature index of repository `repo` (its lunar.toml entry
/// ID) lies at or below `dir`, a path from that repository's root: a
/// feature, a module group or a subsystem. What another repository holds
/// at that path is not there.
pub fn index_files_in(index: &VendorIndex, repo: &str, dir: &str) -> Option<String> {
    let inside = |path: &str| {
        (path == dir || path.starts_with(&format!("{dir}/"))) && index.repository_of(path) == repo
    };
    if let Some(id) = index.features.keys().find(|id| inside(id)) {
        return Some(format!("the feature {id}"));
    }
    if let Some(group) = index.groups.keys().find(|g| inside(g)) {
        return Some(format!("the module group {group}"));
    }
    index
        .subsystems
        .keys()
        .find(|s| inside(s))
        .map(|s| format!("{s}/{}", crate::build::index::SUBSYSTEM_FILE))
}

/// A plugin row of lunar.lock whose `scope` is not what the locked commits
/// give ([`audit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeMismatch {
    pub plugin: String,
    /// `vendor:<id>`.
    pub from: String,
    /// What the row records.
    pub recorded: Vec<String>,
    /// What the locked commits give.
    pub computed: Vec<String>,
    /// Whether the locked commit of the vendor declares the plugin at all.
    pub declared: bool,
}

impl ScopeMismatch {
    /// What is wrong: vendors recorded that the plugin does not act on
    /// (approved ahead, unused), and vendors it acts on that the row does
    /// not record (never confirmed).
    pub fn message(&self) -> String {
        let shown = |ids: &[String]| {
            if ids.is_empty() {
                "no vendor".to_string()
            } else {
                ids.join(", ")
            }
        };
        if !self.declared {
            return format!(
                "{} records plugin {} ({}), which the locked commit of vendor {} does not declare",
                crate::config::lock::LOCK_FILE,
                self.plugin,
                self.from,
                self.from.strip_prefix("vendor:").unwrap_or(&self.from)
            );
        }
        let mut message = format!(
            "{} records plugin {} ({}) as acting on {} of another repository, but the locked commits give {}",
            crate::config::lock::LOCK_FILE,
            self.plugin,
            self.from,
            shown(&self.recorded),
            shown(&self.computed)
        );
        let unused: Vec<String> = self
            .recorded
            .iter()
            .filter(|id| !self.computed.contains(id))
            .cloned()
            .collect();
        let unconfirmed: Vec<String> = self
            .computed
            .iter()
            .filter(|id| !self.recorded.contains(id))
            .cloned()
            .collect();
        if !unused.is_empty() {
            message.push_str(&format!(
                "; it approves {} for the plugin, which it does not act on",
                unused.join(", ")
            ));
        }
        if !unconfirmed.is_empty() {
            message.push_str(&format!(
                "; the plugin acts on {}, which nobody confirmed",
                unconfirmed.join(", ")
            ));
        }
        message
    }
}

/// The lock audit: the scope of every plugin row of `lock`, computed again
/// from the lock and the locked commits alone (each repository with
/// features and each vendor without features read from its local clone's
/// objects, never from a working tree), against the `scope` the row
/// records. lunar.lock is the record of what was approved, so any
/// difference is a mismatch. Every row is computed with the vendor that
/// declares its plugin at the locked commit
/// ([`crate::plugin::hook::lock_scope`]); a row whose plugin the locked
/// commit of its entry does not declare, or whose entry is neither a
/// repository with features nor a vendor without features of lunar.toml,
/// is a mismatch too. The project's own plugins are never read: a project
/// override of a locked plugin does not hide its row. In a project of
/// lunar's repository alone, a row of another vendor than one without
/// features records nothing by construction: lunar's commit is read only
/// for the rows of the vendors without features. An error when a locked
/// commit cannot be read, or the kind of an entry with a lock row
/// ([`Kinds::unreadable`]).
pub fn audit(project: &Project, home: &Home, lock: &Lock) -> Result<Vec<ScopeMismatch>> {
    let mut computed: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let kinds = kinds(project, &home.tmp_dir()?, lock);
    // An entry whose kind cannot be read may be a repository with
    // features: the audit fails closed, plugin rows or not.
    if let Some((entry, err)) = kinds.unreadable.into_iter().next() {
        return Err(err.context(format!(
            "the kind of vendor {} at its locked commit cannot be read",
            entry.id
        )));
    }
    // Without another repository with features, a plugin of lunar's
    // repository acts on no other one: its row records nothing by
    // construction, and only the rows of the vendors without features
    // need the locked commits.
    let others = kinds.features.len() > 1;
    let featureless_rows = lock.plugins.iter().any(|row| {
        kinds
            .plugins
            .iter()
            .any(|entry| row.from == format!("vendor:{}", entry.id))
    });
    let mut nodes: BTreeSet<String> = BTreeSet::new();
    if featureless_rows || (others && !lock.plugins.is_empty()) {
        let mut index = locked_project_index(project, home, lock)?;
        // The graph's problems are the lock check's; the scopes are
        // computed whatever they are. The project's plugins are not read:
        // one that overrides a locked plugin must not hide its row.
        report_in(project, home, &mut index, lock, false)?;
        for node in &index.featureless {
            nodes.insert(format!("vendor:{}", node.id));
            for declared in &node.plugins {
                computed.insert(
                    (declared.manifest.name.clone(), declared.from.clone()),
                    crate::plugin::hook::lock_scope(&index, &node.id, &declared.manifest),
                );
            }
        }
        // The rows of the repositories with features record anything only
        // beside another one.
        if others {
            for entry in &kinds.features {
                let locked = crate::build::vendor::locked_commit_of(project, home, lock, entry)?;
                let declarations = crate::plugin::vendor::declared(
                    &locked.tmp,
                    &locked.repo,
                    &entry.id,
                    &locked.commit,
                    || Ok(Vec::new()),
                )?;
                for declared in &declarations.plugins {
                    computed.insert(
                        (declared.manifest.name.clone(), declared.from.clone()),
                        crate::plugin::hook::lock_scope(
                            &index,
                            &declared.vendor,
                            &declared.manifest,
                        ),
                    );
                }
            }
        }
    }
    let mut out = Vec::new();
    for row in &lock.plugins {
        let (expected, declared) = match computed.get(&(row.name.clone(), row.from.clone())) {
            Some(scope) => (scope.clone(), true),
            // lunar's repository alone: a row of a vendor that is not one
            // without features acts within lunar's and records nothing.
            None if !others && !nodes.contains(&row.from) => (Vec::new(), true),
            None => (Vec::new(), false),
        };
        if !declared || expected != row.scope {
            out.push(ScopeMismatch {
                plugin: row.name.clone(),
                from: row.from.clone(),
                recorded: row.scope.clone(),
                computed: expected,
                declared,
            });
        }
    }
    Ok(out)
}
