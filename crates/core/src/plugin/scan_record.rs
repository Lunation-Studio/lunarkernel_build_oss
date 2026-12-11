// SPDX-License-Identifier: Apache-2.0
//! The record of a build's scan in build.json (`plugins.<plugin>.scan`) and
//! the check that `lunar verify` and `lunar package` make of it.
//!
//! Every build from a vendor has a record. It names the feature that
//! provides the Rust runtime in the vendor (`runtime`, `null` when none
//! does) and records which planned features the runtime's plugin scanned
//! (`units`) and which it did not (`outside`), the gates it answered,
//! where the plugin came from (`origin`: the locked vendor commit or a
//! working tree, with its `revision`), the digest of the copied input and
//! the number of findings by code. The record of a vendor without a
//! runtime provider has no plugin to belong to, so lunar writes it under
//! [`NO_RUNTIME_KEY`].
//!
//! [`check`] refuses a build from a vendor without a record; a build
//! without a vendor that planned features, selected a Rust runtime
//! provider (`capabilities.rust_runtime`) or has a record; a vendor
//! record that is neither locked (a commit, not dirty, no path and no
//! head) nor a working tree (dirty, a path, no commit); a record whose
//! origin disagrees with the vendor record; a record that leaves the
//! runtime provider out of its units; a record that does not add up; a
//! row of a repository that a build does not stage; and a planned feature
//! without its repository beside another repository, or of a repository
//! without a row. For a locked build it computes the runtime, the units,
//! the gates and the codes of the gates again from the local clones at
//! the recorded commits, where every planned feature must be defined
//! beside another repository with features, so a record cannot claim a
//! shorter list than the commits give;
//! a working tree is gone after the build, so its record is trusted as
//! far as it is consistent, and the package says that the vendor was
//! dirty.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow};
use lunar_plugin_api::Stage;
use serde::{Deserialize, Serialize};

use crate::build::capability::Capability;
use crate::build::index::{VendorIndex, cat_files};
use crate::build::vendor::local_dir;
use crate::build::vendor_manifest::plugin_dirs;
use crate::config::Project;
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::git;
use crate::infra::home::Home;

use super::scan::{GateOutcome, ScanOrigin, ScanOutput};

/// The key of the record among the stages of its plugin in build.json.
pub const RECORD_KEY: &str = "scan";

/// The version of [`ScanRecord`].
pub const RECORD_SCHEMA_VERSION: u32 = 1;

/// `origin` of a record whose plugin came from the locked vendor commit.
pub const LOCKED: &str = "locked";
/// `origin` of a record whose plugin was read from a vendor working tree.
pub const WORKING_TREE: &str = "working-tree";

/// The plugin name in build.json under which lunar writes the record of
/// a build whose vendor has no Rust runtime provider: no plugin scanned,
/// so lunar records that itself.
pub const NO_RUNTIME_KEY: &str = "lunar";

/// What a build's scan covered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanRecord {
    pub schema_version: u32,
    /// The feature that provides the Rust runtime in the build's vendor,
    /// planned or not; `None`, written `null`, when no feature does. The
    /// key is required, so a record always says which.
    #[serde(deserialize_with = "Option::deserialize")]
    pub runtime: Option<String>,
    /// The plugin's origin label (`vendor:<id>`); absent without units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// [`LOCKED`] or [`WORKING_TREE`]; absent without units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The locked commit, or the content key of the working tree's plugin
    /// directory; absent without units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The gates the plugin answered, in its order; empty without units.
    pub gates: Vec<String>,
    /// The planned features in the runtime's scope, sorted.
    pub units: Vec<String>,
    /// The planned features outside it, sorted.
    pub outside: Vec<String>,
    /// The answers reconciled: units times gates.
    pub covered: u64,
    /// The digest of the copied input; absent without units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<String>,
    /// The plugin's findings by code, every code of the gates included.
    pub findings: BTreeMap<String, u64>,
}

impl ScanRecord {
    /// The record of a scan of the features `units` and `outside` that
    /// `output` answered (`None` when no unit was in scope), with the
    /// plugin's `revision`, for a vendor whose runtime `runtime` provides.
    pub fn of(
        runtime: Option<&str>,
        units: &BTreeSet<String>,
        outside: &BTreeSet<String>,
        output: Option<&ScanOutput>,
        revision: Option<String>,
    ) -> ScanRecord {
        let mut record = ScanRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            runtime: runtime.map(str::to_string),
            from: None,
            origin: None,
            revision: None,
            gates: Vec::new(),
            units: units.iter().cloned().collect(),
            outside: outside.iter().cloned().collect(),
            covered: 0,
            inputs: None,
            findings: BTreeMap::new(),
        };
        let Some(output) = output.filter(|_| !units.is_empty()) else {
            return record;
        };
        record.from = Some(output.from.clone());
        record.origin = Some(
            match output.origin {
                ScanOrigin::Locked { .. } => LOCKED,
                ScanOrigin::WorkingTree => WORKING_TREE,
            }
            .to_string(),
        );
        record.revision = revision;
        record.gates = output.gates.iter().map(|g| g.id.clone()).collect();
        record.covered = (units.len() * output.gates.len()) as u64;
        record.inputs = Some(output.digest.clone());
        for code in output.gates.iter().flat_map(|g| &g.codes) {
            record.findings.insert(code.clone(), 0);
        }
        let answered = output.units.iter().filter_map(|u| u.answer.as_ref());
        for (_, outcome) in answered.flat_map(|a| &a.gates) {
            if let GateOutcome::Findings(findings) = outcome {
                for finding in findings {
                    *record.findings.entry(finding.code.clone()).or_default() += 1;
                }
            }
        }
        record
    }
}

/// Adds `record` to a build's plugin records `records`: under the runtime's
/// plugin `plugin`, or under [`NO_RUNTIME_KEY`] when the vendor has no
/// runtime provider.
pub fn insert(
    records: &mut crate::build::PluginRecords,
    plugin: Option<&str>,
    record: &ScanRecord,
) -> Result<()> {
    records
        .entry(plugin.unwrap_or(NO_RUNTIME_KEY).to_string())
        .or_default()
        .insert(RECORD_KEY.to_string(), serde_json::to_value(record)?);
    Ok(())
}

/// The vendor of a build as build.json records it: lunar's repository,
/// whose Rust runtime the scan record is of, and the other repositories
/// with features the build read.
struct BuiltVendor {
    /// The locked commit; `None` for a working tree.
    commit: Option<String>,
    /// The row of each other repository, in the order of `vendors`.
    others: Vec<OtherRow>,
}

/// The `vendors` row of build.json of a repository other than lunar's.
struct OtherRow {
    /// Its lunar.toml entry ID.
    id: String,
    /// The URL build.json records for it (`repo`); `None` when it records
    /// none.
    repo: Option<String>,
    /// The locked commit; `None` for a working tree.
    commit: Option<String>,
}

impl BuiltVendor {
    /// The locked commit of every repository, lunar's first, when the
    /// build read each at one; `None` when it read any from a working
    /// tree, which is gone after the build.
    fn revisions(&self) -> Option<Vec<(String, String)>> {
        let mut out = vec![(
            crate::config::LUNAR_VENDOR.to_string(),
            self.commit.clone()?,
        )];
        for row in &self.others {
            out.push((row.id.clone(), row.commit.clone()?));
        }
        Some(out)
    }

    /// The problem with each other repository that is not a repository
    /// with features of the project as a build stages it: lunar.toml lists
    /// it without `ref`, build.json records the URL lunar.toml has for it,
    /// lunar.lock, which must exist, locks no other URL for it in any row,
    /// per KMI branch included, its kind is a repository with features,
    /// and trust.toml gives that URL `features = true`. A locked
    /// row is read at the commit build.json records for it, whatever
    /// lunar.lock locks now: a full commit ID of an object in its clone
    /// whose root vendor.toml is a repository with features with the
    /// entry's ID. A working tree, which is gone after the build, is
    /// classified at the commit lunar.lock locks, which must lock it at
    /// the URL of lunar.toml, as a build stages it. A row of any other (a
    /// vendor without features, an entry that lunar.toml does not list,
    /// another URL) cannot stand for a build of the project, and must not
    /// select the trust of a working tree. A locked row whose commit is
    /// not in its clone or whose kind cannot be read there, and a URL
    /// without the trust, are the error returned. lunar's locked row is a
    /// full commit ID of an object in its clone, as a working tree beside
    /// it leaves no later check of it. lunar's repository alone reads
    /// nothing.
    fn unstaged(&self, project: &Project, home: &Home) -> Result<Vec<String>> {
        if self.others.is_empty() {
            return Ok(Vec::new());
        }
        let listed = project.config.single_vendors();
        let tmp = home.tmp_dir()?;
        let mut problems = Vec::new();
        // lunar's locked row is checked here too: a working tree among the
        // other rows leaves no later check of its commit.
        if let Some(commit) = &self.commit {
            if !crate::tool::pin::is_commit(commit) {
                problems.push(format!(
                    "build.json records the vendor commit {commit}, which is no full commit ID (40 lowercase hexadecimal digits); a build records the commit it read, so lunar cannot check what the build's scan covered"
                ));
            } else {
                let local = local_dir(project);
                if !local.join(".git").exists() || !git::has_locked_commit(&tmp, &local, commit) {
                    return Err(vendor_commit_missing(commit, &local));
                }
            }
        }
        // Lock::load reads a missing lunar.lock as an empty one, which
        // locks no repository at another URL: refuse it as an unreadable
        // one.
        let lock = std::fs::read_to_string(crate::config::lock::Lock::path(&project.root))
            .map_err(|err| anyhow!("{}: cannot read: {err}", crate::config::lock::LOCK_FILE))
            .and_then(|text| Ok(crate::config::lock::Lock::parse(&text)?));
        let lock = match lock {
            Ok(lock) => lock,
            Err(err) => {
                let ids: Vec<&str> = self.others.iter().map(|row| row.id.as_str()).collect();
                problems.push(format!(
                    "build.json records the repositories {}, but lunar cannot tell whether lunar.lock locks each at the URL of lunar.toml ({err:#}), so lunar cannot check what the build's scan covered",
                    ids.join(", ")
                ));
                return Ok(problems);
            }
        };
        let mut trees = Vec::new();
        for row in &self.others {
            let id = &row.id;
            let Some(entry) = listed.iter().find(|entry| entry.id == *id) else {
                problems.push(format!(
                    "build.json records repository {id}, which is no vendor of lunar.toml without ref, so lunar cannot check what the build's scan covered"
                ));
                continue;
            };
            // The row stands for the entry whose trust it selects only at
            // the URL a build records for it: the entry's.
            let url = crate::config::trust::redacted(&entry.url);
            match row.repo.as_deref() {
                None => {
                    problems.push(format!(
                        "build.json records repository {id} without its URL (repo); a build records the URL it read, so lunar cannot check what the build's scan covered"
                    ));
                    continue;
                }
                Some(repo) if repo != entry.url => {
                    problems.push(format!(
                        "build.json records repository {id} from {}, but lunar.toml has {url} for it, so lunar cannot check what the build's scan covered",
                        crate::config::trust::redacted(repo)
                    ));
                    continue;
                }
                Some(_) => {}
            }
            // Every row of the ID counts, those locked per KMI branch too.
            if let Some(locked) = lock
                .vendors
                .iter()
                .find(|locked| locked.id == *id && locked.url != entry.url)
            {
                problems.push(format!(
                    "build.json records repository {id} from {url}, but lunar.lock locks it at {}, so lunar cannot check what the build's scan covered",
                    crate::config::trust::redacted(&locked.url)
                ));
                continue;
            }
            let Some(commit) = &row.commit else {
                trees.push(*entry);
                continue;
            };
            if !crate::tool::pin::is_commit(commit) {
                problems.push(format!(
                    "build.json records repository {id} at {commit}, which is no full commit ID (40 lowercase hexadecimal digits); a build records the commit it read, so lunar cannot check what the build's scan covered"
                ));
                continue;
            }
            let clone = crate::build::vendor::entry_dir(project, entry);
            if !clone.join(".git").exists() || !git::has_locked_commit(&tmp, &clone, commit) {
                return Err(commit_missing(id, commit, &clone));
            }
            let features = crate::build::vendor::locked_kind_or_why(&tmp, &clone, commit)
                .with_context(|| {
                    format!(
                        "build.json records repository {id} at commit {commit}, whose kind cannot be read there, so lunar cannot check what the build's scan covered"
                    )
                })?;
            if !features {
                problems.push(format!(
                    "build.json records repository {id} at commit {commit}, which is no repository with features there; a build records only those, so lunar cannot check what the build's scan covered"
                ));
                continue;
            }
            let root = crate::build::vendor::manifest_at(&tmp, &clone, commit)
                .map(|manifest| manifest.id)
                .unwrap_or_default();
            if root != *id {
                problems.push(format!(
                    "build.json records repository {id} at commit {commit}, whose root vendor.toml is vendor {root}, not {id}, so lunar cannot check what the build's scan covered"
                ));
                continue;
            }
            crate::build::vendor::features_trusted(project, entry, true)?;
        }
        if trees.is_empty() {
            return Ok(problems);
        }
        let kinds = crate::build::vendor_graph::kinds(project, &tmp, &lock);
        for entry in trees {
            let id = &entry.id;
            if kinds.features.iter().any(|known| known.id == *id) {
                crate::build::vendor::features_trusted(project, entry, true)?;
                continue;
            }
            match kinds.unreadable.iter().find(|(known, _)| known.id == *id) {
                Some((_, err)) => problems.push(format!(
                    "build.json records repository {id}, whose kind at the commit lunar.lock locks cannot be read ({err:#}), so lunar cannot check what the build's scan covered"
                )),
                None => problems.push(format!(
                    "build.json records repository {id}, which lunar.lock does not lock as a repository with features; a build records only those, so lunar cannot check what the build's scan covered"
                )),
            }
        }
        Ok(problems)
    }

    /// The problem with the repository each planned feature of `features`
    /// (name and the repository build.json records for it, empty when it
    /// records none) comes from: a build from several repositories records
    /// the repository of every feature, and a feature of a repository
    /// whose row build.json does not record has no commit to be checked
    /// at. A build of lunar's repository alone from before features named
    /// their repository records none.
    fn owner_problems(&self, features: &BTreeMap<String, String>) -> Vec<String> {
        let several = !self.others.is_empty();
        let mut problems = Vec::new();
        for (name, repository) in features {
            if repository.is_empty() {
                if several {
                    problems.push(format!(
                        "build.json records several repositories but not the repository of the planned feature {name}; lunar records the repository of every feature, so what the build's scan covered cannot be checked"
                    ));
                }
                continue;
            }
            let recorded = repository == crate::config::LUNAR_VENDOR
                || self.others.iter().any(|row| row.id == *repository);
            if !recorded {
                problems.push(format!(
                    "build.json records the planned feature {name} from repository {repository}, but no vendors row of {repository}, so what the build's scan covered cannot be checked"
                ));
            }
        }
        problems
    }
}

/// Checks the scan record of the build that build.json `build` describes,
/// of the project `project`: the problems above, as one `config.invalid`
/// error; nothing to check for a build without a vendor, planned
/// features, a runtime provider and a scan or inspect record. A locked
/// build whose commit is not in the local vendor clone is
/// `vendor.commit_missing`.
pub fn check(project: &Project, home: &Home, build: &serde_json::Value) -> Result<()> {
    let vendor = built_vendor(build).map_err(|problem| refused(vec![problem]))?;
    // The provider the build selected: a build with one scanned its Rust
    // sources, whatever its vendor record says.
    let provider = build["capabilities"][Capability::RustRuntime.as_str()]["provider"].as_str();
    let owners = planned_features(build).map_err(|problem| refused(vec![problem]))?;
    let features: BTreeSet<String> = owners.keys().cloned().collect();
    let mut problems = Vec::new();
    let mut blocks: Vec<(&str, &serde_json::Value)> = build["plugins"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, stages)| Some((name.as_str(), stages.get(RECORD_KEY)?)))
        .collect();
    if blocks.len() > 1 {
        let names: Vec<&str> = blocks.iter().map(|(name, _)| *name).collect();
        problems.push(format!(
            "build.json has a scan record of each of the plugins {}; one plugin answers scan",
            names.join(", ")
        ));
    }
    let record = match blocks.pop() {
        None => None,
        Some((name, value)) => match ScanRecord::deserialize(value) {
            Ok(record) => Some((name, record)),
            Err(err) => {
                problems.push(format!(
                    "plugins.{name}.{RECORD_KEY} of build.json cannot be read: {err}"
                ));
                return Err(refused(problems));
            }
        },
    };
    let record = record.as_ref().map(|(name, record)| (*name, record));
    let Some(vendor) = vendor else {
        if let Some(provider) = provider {
            problems.push(format!(
                "build.json records {provider} as the rust_runtime provider but no vendor, so what the Rust runtime's plugin checked is unknown"
            ));
        }
        if let Some((name, _)) = record {
            problems.push(format!(
                "build.json has a scan record of plugin {name} but no vendor"
            ));
        } else {
            // The plugin that inspects is the one that scans: an inspect
            // record alone claims a check that no plugin ran.
            for (name, _) in build["plugins"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, stages)| stages.get(super::inspect_record::RECORD_KEY).is_some())
            {
                problems.push(format!(
                    "build.json has an inspect record of plugin {name} but no vendor and no scan record; the plugin that scans inspects, so no plugin inspected this build"
                ));
            }
        }
        // lunar plans features only from a vendor.
        if !features.is_empty() {
            problems.push(format!(
                "build.json plans the features {} but records no vendor; lunar plans features only from a vendor, so where they came from and what was scanned is unknown",
                features.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        return finish(problems);
    };
    // Every row is checked before the mode is chosen: a row of any
    // repository but one the build stages must not turn a locked build
    // into a working tree's.
    problems.extend(vendor.unstaged(project, home)?);
    problems.extend(vendor.owner_problems(&owners));
    let Some((name, record)) = record else {
        problems.push(format!(
            "build.json records a vendor but no scan record (plugins.<plugin>.{RECORD_KEY}); every build from a vendor has one, so what the Rust runtime's plugin checked is unknown"
        ));
        return finish(problems);
    };
    problems.extend(record_problems(name, record, &features, provider, &vendor));
    let inspect = super::inspect_record::record_problems(build, name, record, &mut problems);
    // Coverage is computed again only from commits: a build that read any
    // repository from a working tree is trusted as far as it is
    // consistent, as one of lunar's working tree.
    if let Some(revisions) = vendor.revisions()
        && problems.is_empty()
    {
        problems.extend(locked_problems(
            project,
            home,
            &revisions,
            &owners,
            name,
            record,
            inspect.as_ref(),
        )?);
    }
    finish(problems)
}

fn finish(problems: Vec<String>) -> Result<()> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(refused(problems))
    }
}

fn refused(problems: Vec<String>) -> anyhow::Error {
    ConfigError::many(problems)
        .with_hint("use a build that this lunar made, or build the profile again")
        .into()
}

/// The vendor of build.json `build`: the row of lunar's repository among
/// its `vendors`, whose Rust runtime the scan record is of, with the
/// state of each other row; `None` without rows. lunar records a
/// repository in one of two states: locked (a commit, not dirty, no path
/// and no head) or a working tree (no commit, dirty, the path it was
/// read from); anything else, and rows without lunar's, is the problem
/// returned.
fn built_vendor(build: &serde_json::Value) -> Result<Option<BuiltVendor>, String> {
    let rows = match build.get("vendors").filter(|v| !v.is_null()) {
        None => return Ok(None),
        Some(rows) => rows
            .as_array()
            .ok_or_else(|| format!("build.json records vendors {rows}, which is not a list"))?,
    };
    if rows.is_empty() {
        return Ok(None);
    }
    // A build from a vendor stages lunar's repository first: rows without
    // it are no build of lunar's, and must not pass as a build without a
    // vendor.
    let vendor = rows
        .iter()
        .find(|row| row["id"] == crate::config::LUNAR_VENDOR)
        .ok_or_else(|| {
            "build.json records vendors rows but none of lunar's repository; a build from a vendor records lunar's repository".to_string()
        })?;
    let commit = row_commit(vendor, "vendor")?;
    let mut others: Vec<OtherRow> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| format!("build.json records a vendors row without an id: {row}"))?;
        // lunar writes one row per repository: a second row of one would
        // leave which state the build read it in unknown.
        if !seen.insert(id) {
            return Err(format!(
                "build.json records repository {id} in two vendors rows; lunar records every repository once"
            ));
        }
        if id == crate::config::LUNAR_VENDOR {
            continue;
        }
        others.push(OtherRow {
            id: id.to_string(),
            repo: row["repo"].as_str().map(str::to_string),
            commit: row_commit(row, &format!("repository {id}"))?,
        });
    }
    Ok(Some(BuiltVendor { commit, others }))
}

/// The locked commit of the `vendors` row `row` of build.json, `None` for
/// a working tree; `what` names the row in the problem returned for a row
/// in neither state.
fn row_commit(row: &serde_json::Value, what: &str) -> Result<Option<String>, String> {
    let text = |key: &str| row.get(key).filter(|v| !v.is_null());
    let dirty = row["dirty"].as_bool();
    match text("commit") {
        Some(commit) => {
            let commit = commit.as_str().filter(|c| !c.is_empty()).ok_or_else(|| {
                format!("build.json records the {what} commit {commit}, which is not a commit")
            })?;
            let tree = [
                ("dirty", dirty != Some(false)),
                ("path", text("path").is_some()),
                ("head", text("head").is_some()),
            ];
            if let Some((field, _)) = tree.iter().find(|(_, set)| *set) {
                return Err(format!(
                    "build.json records the locked {what} commit {commit}, but its {what} record also sets {field} as only a working tree does; lunar records a vendor as locked or as a working tree, never both"
                ));
            }
            Ok(Some(commit.to_string()))
        }
        None => {
            if dirty != Some(true) || text("path").and_then(|p| p.as_str()).is_none() {
                return Err(format!(
                    "build.json records a {what} without a commit, but not as a working tree: a vendor working tree is dirty and records its path"
                ));
            }
            Ok(None)
        }
    }
}

/// The planned features of build.json `build`, each with the repository
/// it records for it (empty when it records none, as a build from before
/// features named their repository). lunar writes `features` as a list of
/// objects, each with its `name`; a list that is not one, or an entry
/// without a name, is the problem returned, so that what the scan record
/// must cover is never read as fewer features than the build planned. A
/// record without `features` plans none.
fn planned_features(build: &serde_json::Value) -> Result<BTreeMap<String, String>, String> {
    let Some(features) = build.get("features") else {
        return Ok(BTreeMap::new());
    };
    let Some(list) = features.as_array() else {
        return Err(
            "features of build.json is not a list; lunar records the planned features as a list of objects with a name"
                .to_string(),
        );
    };
    let mut names = BTreeMap::new();
    for (i, feature) in list.iter().enumerate() {
        let name = feature["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                format!(
                    "features[{i}] of build.json has no name; lunar records every planned feature with its name"
                )
            })?;
        // A feature planned twice, perhaps in two modes, is not a plan
        // lunar writes; one scan unit cannot stand for both.
        let repository = match feature.get("repository") {
            None => "",
            Some(repository) => repository.as_str().filter(|r| !r.is_empty()).ok_or_else(|| {
                format!(
                    "features[{i}] of build.json records the repository {repository}, which is no lunar.toml entry ID"
                )
            })?,
        };
        if names
            .insert(name.to_string(), repository.to_string())
            .is_some()
        {
            return Err(format!(
                "features[{i}] of build.json repeats {name}; lunar records every planned feature once"
            ));
        }
    }
    Ok(names)
}

/// Whether `text` is a sha256 digest in lowercase hex.
fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What is wrong with `record` of plugin `name` on its own: the sets and
/// counts, the runtime provider against the planned `features` and the
/// `provider` the build selected, and its origin against the build's
/// `vendor`.
fn record_problems(
    name: &str,
    record: &ScanRecord,
    features: &BTreeSet<String>,
    provider: Option<&str>,
    vendor: &BuiltVendor,
) -> Vec<String> {
    let at = format!("plugins.{name}.{RECORD_KEY} of build.json");
    let mut out = Vec::new();
    if record.schema_version != RECORD_SCHEMA_VERSION {
        out.push(format!(
            "{at} has schema_version {}; lunar reads {RECORD_SCHEMA_VERSION}",
            record.schema_version
        ));
        return out;
    }
    let units: BTreeSet<&String> = record.units.iter().collect();
    let outside: BTreeSet<&String> = record.outside.iter().collect();
    if units.len() != record.units.len() || outside.len() != record.outside.len() {
        out.push(format!("{at} lists a feature twice"));
    }
    if let Some(both) = units.intersection(&outside).next() {
        out.push(format!("{at} lists {both} both in units and outside"));
    }
    let listed: BTreeSet<&String> = units.union(&outside).copied().collect();
    let planned: BTreeSet<&String> = features.iter().collect();
    if let Some(missing) = planned.difference(&listed).next() {
        out.push(format!(
            "{at} lists neither in units nor outside the planned feature {missing}"
        ));
    }
    if let Some(extra) = listed.difference(&planned).next() {
        out.push(format!("{at} lists {extra}, which the build did not plan"));
    }
    let gates: BTreeSet<&String> = record.gates.iter().collect();
    if gates.len() != record.gates.len() {
        out.push(format!("{at} lists a gate twice"));
    }
    let expected = (record.units.len() * record.gates.len()) as u64;
    if record.covered != expected {
        out.push(format!(
            "{at} says covered {}, but {} units times {} gates are {expected}",
            record.covered,
            record.units.len(),
            record.gates.len()
        ));
    }
    match record.runtime.as_deref() {
        None => {
            if name != NO_RUNTIME_KEY {
                out.push(format!(
                    "{at} records no runtime provider, but lunar writes the record of a vendor without one as plugins.{NO_RUNTIME_KEY}.{RECORD_KEY}"
                ));
            }
            if let Some(provider) = provider {
                out.push(format!(
                    "build.json records {provider} as the rust_runtime provider, but {at} records a vendor without a runtime provider"
                ));
            }
            if !record.units.is_empty() {
                out.push(format!(
                    "{at} has units but records no runtime provider, whose plugin would have scanned them"
                ));
            }
        }
        Some(runtime) => {
            if let Some(provider) = provider.filter(|p| *p != runtime) {
                out.push(format!(
                    "build.json records {provider} as the rust_runtime provider, but {at} records {runtime}"
                ));
            }
            // lunar records the provider of every build that plans it.
            if provider.is_none() && features.contains(runtime) {
                out.push(format!(
                    "build.json plans the runtime provider {runtime} that {at} records, but does not record it as the rust_runtime provider (capabilities.rust_runtime); lunar records the provider of every build that plans it"
                ));
            }
            // The provider is in its own scope: a build that plans it, or
            // selected it, scanned it.
            let planned = features.contains(runtime).then_some(runtime);
            for due in planned.into_iter().chain(provider) {
                if !record.units.iter().any(|u| u == due) {
                    out.push(format!(
                        "{at} does not list the runtime provider {due} in units; the provider is always in the runtime's scope, so a build that plans it scans it"
                    ));
                    break;
                }
            }
        }
    }
    if record.units.is_empty() {
        let set = [
            ("from", record.from.is_some()),
            ("origin", record.origin.is_some()),
            ("revision", record.revision.is_some()),
            ("inputs", record.inputs.is_some()),
            ("gates", !record.gates.is_empty()),
            ("findings", !record.findings.is_empty()),
        ];
        if let Some((field, _)) = set.iter().find(|(_, set)| *set) {
            out.push(format!("{at} has no units but sets {field}"));
        }
        return out;
    }
    let missing = [
        ("from", record.from.is_none()),
        ("origin", record.origin.is_none()),
        ("revision", record.revision.is_none()),
        ("inputs", record.inputs.is_none()),
        ("gates", record.gates.is_empty()),
    ];
    if let Some((field, _)) = missing.iter().find(|(_, missing)| *missing) {
        out.push(format!("{at} has units but no {field}"));
        return out;
    }
    if let Some(inputs) = record.inputs.as_deref().filter(|i| !is_digest(i)) {
        out.push(format!(
            "{at} has inputs {inputs}, which is not the sha256 of the copied input"
        ));
    }
    if let Some(code) = record
        .findings
        .keys()
        .find(|code| crate::build::problem::code_info(code).is_none())
    {
        out.push(format!(
            "{at} counts findings of {code}, which is no code of lunar"
        ));
    }
    let origin = record.origin.as_deref().unwrap_or_default();
    let revision = record.revision.as_deref().unwrap_or_default();
    match &vendor.commit {
        Some(commit) if origin != LOCKED || revision != commit => out.push(format!(
            "build.json records the locked vendor commit {commit}, but {at} records the plugin as {origin} {revision}"
        )),
        None if origin != WORKING_TREE => out.push(format!(
            "build.json records a vendor working tree, but {at} records the plugin as {origin} {revision}"
        )),
        // The content key of the plugin directory that lunar checked.
        None if !is_digest(revision) => out.push(format!(
            "{at} has revision {revision}, which is not the content key (a sha256) of the working tree's plugin directory"
        )),
        _ => {}
    }
    out
}

/// What the local clones at the recorded commits `revisions` (by entry ID,
/// lunar's first) say the scan of the planned `features` (each with the
/// repository build.json records for it, empty for none) covers, against
/// `record` of plugin `recorded`: the index of every repository at its
/// commit, composed as the build composed it, gives the runtime's scope.
/// Beside another repository with features (a row of one, or one that
/// lunar.lock locks), every planned feature is defined there, in the
/// repository recorded for it: a feature the index lacks would be
/// classified by its name alone and count as contributing to no host.
fn locked_problems(
    project: &Project,
    home: &Home,
    revisions: &[(String, String)],
    features: &BTreeMap<String, String>,
    recorded: &str,
    record: &ScanRecord,
    inspect: Option<&super::inspect_record::InspectRecord>,
) -> Result<Vec<String>> {
    let commit = revisions[0].1.as_str();
    let local = local_dir(project);
    let tmp = home.tmp_dir()?;
    if !local.join(".git").exists() || !git::has_locked_commit(&tmp, &local, commit) {
        return Err(vendor_commit_missing(commit, &local));
    }
    // lunar's repository puts code into the kernel build: read only with
    // features = true for its URL, as every other read of it.
    crate::build::vendor::features_trusted(project, project.config.lunar_vendor(), true)?;
    let index = match revisions {
        [_] => VendorIndex::from_commit(&tmp, &local, commit)?,
        _ => recorded_index(project, &tmp, &local, revisions)?,
    };
    let mut out = Vec::new();
    // A record of lunar's repository alone in a project whose lunar.lock
    // locks no other repository with features verifies as it always did:
    // there a feature that the commit does not define is classified by
    // its name. Beside another repository, a record without its rows
    // could be one of several repositories stripped of them.
    let several = revisions.len() > 1 || other_repositories(project, &tmp);
    if several {
        for (name, repository) in features {
            if !index.features.contains_key(name) {
                out.push(format!(
                    "build.json plans the feature {name}, which no repository defines at the commits build.json records, so what the build's scan covered cannot be checked"
                ));
            } else if !repository.is_empty() && index.repository_of(name) != repository {
                out.push(format!(
                    "build.json records the planned feature {name} from repository {repository}, but at the commits build.json records repository {} defines it",
                    index.repository_of(name)
                ));
            }
        }
    }
    if !out.is_empty() {
        return Ok(out);
    }
    let units = crate::kmi::scan::Units::of(&index, features.keys().map(String::as_str))?;
    let Some(runtime) = &units.runtime else {
        // The sets were checked: without a runtime every feature is outside.
        if let Some(claimed) = &record.runtime {
            out.push(format!(
                "plugins.{recorded}.{RECORD_KEY} of build.json records {claimed} as the runtime provider, but no feature of vendor commit {commit} provides rust_runtime"
            ));
        }
        return Ok(out);
    };
    let name = runtime.plugin();
    if record.runtime.as_deref() != Some(runtime.feature.as_str()) {
        out.push(format!(
            "plugins.{recorded}.{RECORD_KEY} of build.json records {} as the runtime provider, but {} of vendor commit {commit} provides rust_runtime",
            record.runtime.as_deref().unwrap_or("none"),
            runtime.feature
        ));
        return Ok(out);
    }
    if recorded != name {
        out.push(format!(
            "build.json has the scan record of plugin {recorded}, but {} of vendor commit {commit} provides rust_runtime with plugin {name}",
            runtime.feature
        ));
        return Ok(out);
    }
    let at = format!("plugins.{name}.{RECORD_KEY} of build.json");
    let inside: Vec<&String> = units.inside.keys().collect();
    let outside: Vec<&String> = units.outside.keys().collect();
    if record.units.iter().collect::<Vec<_>>() != inside
        || record.outside.iter().collect::<Vec<_>>() != outside
    {
        out.push(format!(
            "{at} records the units [{}], but vendor commit {commit} puts [{}] in the runtime's scope",
            record.units.join(", "),
            inside
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if inside.is_empty() {
        return Ok(out);
    }
    let declared = locked_gates(&tmp, &local, commit, &index, &runtime.vendor, name)?;
    if let Some(inspect) = inspect {
        // The planned features in scope that contribute to a host, as the
        // build counted them: from their definitions at the commit.
        let contributors: BTreeSet<String> = units
            .inside
            .keys()
            .filter(|id| {
                index.features.get(*id).is_some_and(|feature| {
                    crate::build::manifest::parse_without_facts(
                        feature,
                        crate::build::manifest::vendor_in(&index, id),
                        &mut Vec::new(),
                    )
                    .host()
                    .is_some()
                })
            })
            .cloned()
            .collect();
        out.extend(super::inspect_record::locked_problems(
            name,
            inspect,
            declared.of(Stage::Inspect),
            &contributors,
            commit,
        ));
    }
    let gates = declared.of(Stage::Scan);
    let ids: Vec<String> = gates.iter().map(|g| g.id.clone()).collect();
    if record.gates != ids {
        out.push(format!(
            "{at} records the gates [{}], but plugin {name} of vendor commit {commit} declares [{}]",
            record.gates.join(", "),
            ids.join(", ")
        ));
    }
    // Every code of the gates is counted, zero included, and no other.
    let codes: BTreeSet<&String> = gates.iter().flat_map(|g| &g.codes).collect();
    let counted: BTreeSet<&String> = record.findings.keys().collect();
    if counted != codes {
        let list = |set: &BTreeSet<&String>| {
            set.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push(format!(
            "{at} counts the findings of [{}], but the gates of plugin {name} of vendor commit {commit} have the codes [{}]",
            list(&counted),
            list(&codes)
        ));
    }
    let from = format!("vendor:{}", project.config.lunar_vendor().id);
    if record.from.as_deref() != Some(from.as_str()) {
        out.push(format!(
            "{at} records the plugin from {}, but the build's vendor is {from}",
            record.from.as_deref().unwrap_or_default()
        ));
    }
    Ok(out)
}

/// Whether lunar.lock of `project` locks a repository with features other
/// than lunar's at a commit whose kind its local clone gives; a lock that
/// cannot be read, and a kind that cannot be read, give no such
/// repository, as for a project of lunar's repository alone.
fn other_repositories(project: &Project, tmp: &std::path::Path) -> bool {
    crate::config::lock::Lock::load(&project.root).is_ok_and(|lock| {
        crate::build::vendor_graph::kinds(project, tmp, &lock)
            .features
            .iter()
            .any(|entry| entry.id != crate::config::LUNAR_VENDOR)
    })
}

/// The index of the repositories with features `revisions` (by entry ID,
/// lunar's first, whose clone is `local`), each read from its local clone
/// at the commit build.json records for it once trust.toml lets its URL
/// put code into the kernel build, composed into one index.
fn recorded_index(
    project: &Project,
    tmp: &std::path::Path,
    local: &std::path::Path,
    revisions: &[(String, String)],
) -> Result<VendorIndex> {
    let mut parts = vec![VendorIndex::part_from_commit(tmp, local, &revisions[0].1)?];
    for (id, commit) in &revisions[1..] {
        let entry = project
            .config
            .single_vendors()
            .into_iter()
            .find(|entry| entry.id == *id)
            .ok_or_else(|| {
                ConfigError::new(format!(
                    "build.json records repository {id}, which is no vendor of lunar.toml without ref, so lunar cannot check what the build's scan covered"
                ))
                .with_hint("check the build with the project it was built from")
            })?;
        crate::build::vendor::features_trusted(project, entry, true)?;
        let clone = crate::build::vendor::entry_dir(project, entry);
        if !clone.join(".git").exists() || !git::has_locked_commit(tmp, &clone, commit) {
            return Err(commit_missing(id, commit, &clone));
        }
        let part = VendorIndex::part_from_commit(tmp, &clone, commit)?;
        if part.repo() != id {
            return Err(ConfigError::new(format!(
                "repository {id} at commit {commit} has the root vendor {}, not {id}",
                part.repo()
            ))
            .into());
        }
        parts.push(part);
    }
    VendorIndex::compose(parts)?.map_err(crate::build::index::vendor_error)
}

/// `vendor.commit_missing` for lunar's commit `commit` of the build,
/// which is not in its local clone `local`.
fn vendor_commit_missing(commit: &str, local: &std::path::Path) -> anyhow::Error {
    anyhow!(
        "the vendor commit {commit} of the build is not in the local vendor clone {}, so lunar cannot check what the build's scan covered",
        local.display()
    )
    .coded(
        ErrorDetails::new("vendor.commit_missing")
            .hint("fetch the build's vendor commit into the local vendor clone (git fetch), then run the command again")
            .next("lunar vendor show"),
    )
}

/// The error when the commit `commit` that build.json records for
/// repository `id` is no commit object of its local clone `clone`.
fn commit_missing(id: &str, commit: &str, clone: &std::path::Path) -> anyhow::Error {
    anyhow!(
        "the commit {commit} of repository {id} of the build is not in its local clone {}, so lunar cannot check what the build's scan covered",
        clone.display()
    )
    .coded(
        ErrorDetails::new("vendor.commit_missing")
            .hint(format!(
                "fetch the build's commit of {id} into its local clone (git fetch), then run the command again"
            ))
            .next("lunar vendor show"),
    )
}

/// The gates (scan and inspect) of plugin `name` that vendor `owner`
/// declares at `commit` of the clone `repo`, with their codes, from its
/// plugin.toml there.
fn locked_gates(
    tmp: &std::path::Path,
    repo: &std::path::Path,
    commit: &str,
    index: &VendorIndex,
    owner: &str,
    name: &str,
) -> Result<super::gates::Gates> {
    let declared = declared_at(index, owner, name, commit, &|file: &str| {
        Ok(cat_files(tmp, repo, commit, &[file.to_string()])?.remove(file))
    })?;
    Ok(declared.gates.unwrap_or_default())
}

/// What a plugin's plugin.toml at a vendor commit declares for the stages
/// lunar locks: its `[gates]` and its `[inspect]`.
#[derive(Debug, Deserialize)]
pub(crate) struct DeclaredAt {
    #[serde(default)]
    name: String,
    #[serde(default)]
    pub gates: Option<super::gates::Gates>,
    #[serde(default)]
    pub inspect: Option<super::inspect_table::InspectTable>,
}

/// What plugin `name` that vendor `owner` of `index` declares in its
/// plugin.toml at the vendor commit `commit`, read with `read` (a path
/// relative to the repository root; `None` when the commit has no such
/// file).
pub(crate) fn declared_at(
    index: &VendorIndex,
    owner: &str,
    name: &str,
    commit: &str,
    read: &dyn Fn(&str) -> Result<Option<Vec<u8>>>,
) -> Result<DeclaredAt> {
    for (vendor, path) in plugin_dirs(&index.vendors) {
        if vendor.id() != owner {
            continue;
        }
        let file = format!("{path}/{}", super::MANIFEST_FILE);
        let Some(text) = read(&file)? else {
            continue;
        };
        let Ok(declared) = toml::from_str::<DeclaredAt>(&String::from_utf8_lossy(&text)) else {
            continue;
        };
        if declared.name == name {
            return Ok(declared);
        }
    }
    Err(ConfigError::new(format!(
        "vendor {owner} declares no plugin {name} at vendor commit {commit}"
    ))
    .into())
}

#[cfg(test)]
#[path = "scan_record_tests.rs"]
mod tests;
