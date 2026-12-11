// SPDX-License-Identifier: Apache-2.0
//! Vendor module groups: sets of vendor modules built from source and
//! embedded into the kernel by the embed stage.
//!
//! A group is a directory holding a `group.toml` with `[msm]`, named in
//! the device layer (`module_groups`): a directory of the vendor
//! repository, or a group of a source repository vendor read from its
//! clone at the commit `lunar.lock` records (for aurora on android14-6.1
//! `groups/demo/wifi`). A build of a profile with such a device:
//!
//! 1. builds the vendor kernel tree (`[msm]`, an `external`) once and
//!    caches it under `LUNAR_HOME/cache/msm/<key>/` ([`ddk::msm_tree`]);
//! 2. after the first Image pass builds the members with `make M=` the way
//!    Kleaf's `ddk_module` does (a rewrite of the `ddk.py` reference
//!    script, [`ddk`]);
//! 3. hands the members to the embed stage ([`crate::build::embed`]):
//!    lunar signs them, the consumer's embed plugin checks them against
//!    every module set and asks for their blobs, and the Image is built a
//!    second time.
//!
//! Without a device that names a group nothing here runs.

pub mod ddk;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};

use crate::device::moduleset;
use crate::device::verify::LoadedSet;
use crate::kmi;

use crate::build::branch_vendor;
use crate::build::index::{IndexedGroup, VendorIndex};
use crate::build::problem::{Problem, codes, line_of};
use crate::config::lock::Lock;
use crate::config::lock::LockedToolchain;
use crate::config::module_groups::{GroupLocation, ResolvedGroup};
use crate::config::{External, Project, is_external_id, renamed_toml_key};
use crate::infra::error::ConfigError;
use crate::infra::home::Home;

pub const GROUP_FILE: &str = "group.toml";
/// The headers of a group, added with `-I` to every member.
pub const INCLUDE_DIR: &str = "include";
/// Where the built members are put, under the kernel output directory.
pub const WORK_DIR: &str = "lunar-modgroup";
/// Where a build keeps a copy of the members (unsigned, not stripped), in
/// its dist directory, for `lunar verify static --swap`.
pub const DIST_DIR: &str = "module-groups";
/// The names a `bzl` member reads from its bzl file.
pub const CLD_BZL_NAMES: &[&str] = &[
    "_target_chipset_map",
    "_chipset_hw_map",
    "_chipset_header_map",
    "_hw_header_map",
    "_fixed_ipaths",
    "_fixed_includes",
    "_fixed_srcs",
    "_conditional_srcs",
];

/// `group.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GroupManifest {
    pub id: String,
    pub description: String,
    pub branches: Vec<String>,
    pub externals: Vec<String>,
    pub replaces: Vec<String>,
    #[serde(default)]
    pub stock_providers: Vec<String>,
    /// Tree name in a member's build directory -> external id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, String>,
    /// Tree name in a member's build directory -> directory relative to
    /// the group directory, in the group's own repository at its locked
    /// commit. Only a group of a vendor locked per KMI branch has one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trees: BTreeMap<String, String>,
    pub msm: MsmSpec,
    pub crc: CrcSpec,
    #[serde(rename = "member")]
    pub members: Vec<MemberSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MsmSpec {
    pub external: String,
    pub defconfig: String,
    #[serde(default)]
    pub fragments: Vec<String>,
    pub target: String,
    #[serde(default)]
    pub kcflags: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CrcSpec {
    /// External holding the dataipa tree (the source of `ipam.ko`).
    pub dataipa: String,
    pub dataipa_kconfig: String,
    pub dataipa_defconfig: String,
    /// Objects of the dataipa tree whose genksyms CRCs are compared with
    /// the stock `ipam.ko`.
    pub ipam_objects: Vec<String>,
    /// External and path of `rmnet_mem.h`.
    pub rmnet: String,
    pub rmnet_header: String,
    /// Source in the group directory exporting the `hwid.ko` functions.
    pub hwid_stub: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cond {
    pub config: String,
    #[serde(default)]
    pub on: Vec<String>,
    #[serde(default)]
    pub off: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IncludeDir {
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub external: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grep {
    pub pattern: String,
    pub file: String,
    pub flag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemberSpec {
    pub name: String,
    /// The tree (key of `[sources]` or `[trees]`) holding the member's
    /// package.
    pub tree: String,
    #[serde(default)]
    pub kdir: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub include_dirs: Vec<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub cond: Vec<Cond>,
    #[serde(default)]
    pub bzl: Option<String>,
    #[serde(default)]
    pub chipset: Option<String>,
    #[serde(default)]
    pub extra_includes: Vec<IncludeDir>,
    #[serde(default)]
    pub greps: Vec<Grep>,
}

impl MemberSpec {
    /// The trees copied into the member's build directory: the package's
    /// own tree, all of them for a bzl member (cld reaches cmn and fw-api
    /// through symbolic links).
    pub fn trees<'a>(&'a self, manifest: &'a GroupManifest) -> Vec<&'a str> {
        if self.bzl.is_some() {
            manifest.tree_names()
        } else {
            vec![self.tree.as_str()]
        }
    }
}

fn valid_group_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn valid_member_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A relative path without `..`, `.` components or a leading `/`.
fn valid_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != ".." && part != ".")
}

impl GroupManifest {
    pub fn parse(text: &str) -> Result<Self, (String, Option<std::ops::Range<usize>>)> {
        toml::from_str(text).map_err(|err| {
            let message = renamed_toml_key(text, &err, None, &[("summary", "description")])
                .or_else(|| {
                    renamed_toml_key(
                        text,
                        &err,
                        Some("member"),
                        &[("srcs", "sources"), ("includes", "include_dirs")],
                    )
                })
                .unwrap_or_else(|| err.message().trim_end().to_string());
            (message, err.span())
        })
    }

    pub fn member_names(&self) -> Vec<&str> {
        self.members.iter().map(|m| m.name.as_str()).collect()
    }

    /// The names of the trees of `[sources]` and `[trees]`, sorted.
    pub fn tree_names(&self) -> Vec<&str> {
        let names: BTreeSet<&str> = self
            .sources
            .keys()
            .chain(self.trees.keys())
            .map(String::as_str)
            .collect();
        names.into_iter().collect()
    }

    /// Whether `tree` names a tree of `[sources]` or `[trees]`.
    fn has_tree(&self, tree: &str) -> bool {
        self.sources.contains_key(tree) || self.trees.contains_key(tree)
    }

    /// Whether `path` (relative to the group directory) lies in a
    /// directory of `[trees]`: a file of a tree, not of the group.
    pub fn in_tree(&self, path: &str) -> bool {
        self.trees.values().any(|dir| {
            path.strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// The problems that the files of the group directory show: `paths`
    /// relative to it (the files of `[trees]` directories included).
    /// `crc.hwid_stub` and `include/` are files of the group, outside every
    /// `[trees]` directory; each `[trees]` directory exists.
    pub fn file_problems(&self, paths: &[String]) -> Vec<String> {
        let mut problems = Vec::new();
        let has = |path: &str| paths.iter().any(|p| p == path);
        if !has(&self.crc.hwid_stub) {
            problems.push(format!(
                "crc.hwid_stub {} does not exist",
                self.crc.hwid_stub
            ));
        }
        let include = format!("{INCLUDE_DIR}/");
        if !paths
            .iter()
            .any(|p| p.starts_with(&include) && !self.in_tree(p))
        {
            problems.push(format!(
                "{INCLUDE_DIR}/ (the headers added to every member) is missing"
            ));
        }
        for (name, dir) in &self.trees {
            let inside = format!("{dir}/");
            if !paths.iter().any(|p| p.starts_with(&inside)) {
                problems.push(format!(
                    "trees.{name}: {dir} is not a directory of the group"
                ));
            }
            if self.crc.hwid_stub.starts_with(&inside) {
                problems.push(format!(
                    "trees.{name}: {dir} holds crc.hwid_stub {}, a file of the group",
                    self.crc.hwid_stub
                ));
            }
            if format!("{INCLUDE_DIR}/").starts_with(&inside) {
                problems.push(format!(
                    "trees.{name}: {dir} holds {INCLUDE_DIR}/, the headers of the group"
                ));
            }
        }
        problems
    }

    /// Problems of the manifest on its own (the externals are checked
    /// against the lock by the caller).
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if !valid_group_name(&self.id) {
            problems.push(format!(
                "id {:?} must start with a letter and consist of letters, digits, '_' and '-'",
                self.id
            ));
        }
        if self.branches.is_empty() {
            problems.push("branches must not be empty".to_string());
        }
        for (index, id) in self.externals.iter().enumerate() {
            if !is_external_id(id) {
                problems.push(format!("externals: {id:?} is not an external id"));
            }
            if self.externals[..index].contains(id) {
                problems.push(format!("externals lists {id} more than once"));
            }
        }
        let mut used: Vec<(&str, String)> = vec![
            (self.msm.external.as_str(), "msm.external".to_string()),
            (self.crc.dataipa.as_str(), "crc.dataipa".to_string()),
            (self.crc.rmnet.as_str(), "crc.rmnet".to_string()),
        ];
        for (tree, id) in &self.sources {
            if !valid_relative(tree) || tree.contains('/') {
                problems.push(format!("sources: {tree:?} must be a plain directory name"));
            }
            used.push((id.as_str(), format!("sources.{tree}")));
        }
        for (tree, dir) in &self.trees {
            if !valid_relative(tree) || tree.contains('/') {
                problems.push(format!("trees: {tree:?} must be a plain directory name"));
            }
            if self.sources.contains_key(tree) {
                problems.push(format!("trees: {tree} is a tree of [sources] too"));
            }
            if !valid_relative(dir) {
                problems.push(format!(
                    "trees.{tree}: {dir:?} must be a relative directory of the group"
                ));
            }
        }
        for member in &self.members {
            for include in &member.extra_includes {
                if let Some(id) = &include.external {
                    used.push((
                        id.as_str(),
                        format!("member {} extra_includes", member.name),
                    ));
                }
            }
        }
        for (id, place) in used {
            if !self.externals.iter().any(|e| e == id) {
                problems.push(format!("{place} names {id}, which is not in externals"));
            }
        }
        for path in [
            &self.crc.dataipa_kconfig,
            &self.crc.dataipa_defconfig,
            &self.crc.rmnet_header,
            &self.crc.hwid_stub,
        ]
        .into_iter()
        .chain(&self.crc.ipam_objects)
        .chain(&self.msm.fragments)
        {
            if !valid_relative(path) {
                problems.push(format!("{path:?} must be a relative path inside its tree"));
            }
        }
        if !self.crc.hwid_stub.ends_with(".c") {
            problems.push("crc.hwid_stub must be a .c file".to_string());
        }
        if self.crc.ipam_objects.iter().any(|o| !o.ends_with(".o")) {
            problems.push("crc.ipam_objects must be .o files".to_string());
        }

        // replaces must be exactly the member names.
        let members: BTreeSet<&str> = self.members.iter().map(|m| m.name.as_str()).collect();
        let replaces: BTreeSet<&str> = self.replaces.iter().map(String::as_str).collect();
        if replaces.len() != self.replaces.len() {
            problems.push("replaces lists a module more than once".to_string());
        }
        for name in replaces.difference(&members) {
            problems.push(format!("replaces names {name}, which is not a member"));
        }
        for name in members.difference(&replaces) {
            problems.push(format!("member {name} is not in replaces"));
        }
        if self.members.is_empty() {
            problems.push("a group needs at least one [[member]]".to_string());
        }
        for provider in &self.stock_providers {
            if members.contains(provider.as_str()) {
                problems.push(format!(
                    "stock_providers names {provider}, which is a member"
                ));
            }
        }

        for (index, member) in self.members.iter().enumerate() {
            let name = &member.name;
            if !valid_member_name(name) {
                problems.push(format!(
                    "member {name:?}: names are letters, digits and '_'"
                ));
            }
            if self.members[..index].iter().any(|m| &m.name == name) {
                problems.push(format!("member {name} is listed more than once"));
            }
            if !self.has_tree(&member.tree) {
                problems.push(format!(
                    "member {name}: tree {} is not in [sources] or [trees]",
                    member.tree
                ));
            }
            for dep in &member.deps {
                if !self.members[..index].iter().any(|m| &m.name == dep) {
                    problems.push(format!(
                        "member {name}: dependency {dep} is not a member listed before it"
                    ));
                }
            }
            match (&member.bzl, &member.kdir) {
                (Some(bzl), None) => {
                    if member.chipset.is_none() {
                        problems.push(format!("member {name}: a bzl member needs chipset"));
                    }
                    if !valid_relative(bzl) {
                        problems.push(format!(
                            "member {name}: bzl {bzl:?} must be a relative path"
                        ));
                    }
                    if !member.sources.is_empty()
                        || !member.cond.is_empty()
                        || !member.include_dirs.is_empty()
                    {
                        problems.push(format!(
                            "member {name}: sources, cond and include_dirs come from the bzl file"
                        ));
                    }
                }
                (None, Some(kdir)) => {
                    if !valid_relative(kdir) {
                        problems.push(format!(
                            "member {name}: kdir {kdir:?} must be a relative path"
                        ));
                    }
                    if member.sources.is_empty() {
                        problems.push(format!("member {name}: sources must not be empty"));
                    }
                    if member.chipset.is_some() || !member.greps.is_empty() {
                        problems.push(format!(
                            "member {name}: chipset and greps are for bzl members"
                        ));
                    }
                }
                _ => problems.push(format!(
                    "member {name}: give either kdir (with sources) or bzl (with chipset)"
                )),
            }
            for path in member
                .sources
                .iter()
                .chain(&member.include_dirs)
                .chain(member.cond.iter().flat_map(|c| c.on.iter().chain(&c.off)))
            {
                if !valid_relative(path) {
                    problems.push(format!("member {name}: {path:?} must be a relative path"));
                }
            }
            for include in &member.extra_includes {
                match (&include.tree, &include.external) {
                    (Some(tree), None) if !self.has_tree(tree) => problems.push(format!(
                        "member {name}: extra_includes tree {tree} is not in [sources] or [trees]"
                    )),
                    (Some(_), None) | (None, Some(_)) => {}
                    _ => problems.push(format!(
                        "member {name}: an extra_includes entry names either tree or external"
                    )),
                }
                if !valid_relative(&include.path) {
                    problems.push(format!(
                        "member {name}: extra_includes path {:?} must be relative",
                        include.path
                    ));
                }
            }
        }
        problems
    }
}

/// `lunar vendor check` of one group directory: the manifest rules, the
/// files it names, and its externals declared in lunar.toml and locked.
pub fn check_group(
    group: &IndexedGroup,
    externals: &[External],
    lock: &Lock,
) -> (Option<GroupManifest>, Vec<Problem>) {
    check_manifest(
        &group.dir,
        &group.text,
        &group.paths,
        false,
        externals,
        lock,
    )
}

/// [`check_group`] of the `group.toml` `text` of the group `dir` whose
/// files are `paths` (relative to it); `own_repository` when the group is
/// a group of a source repository vendor, which may have `[trees]`.
fn check_manifest(
    dir: &str,
    text: &str,
    paths: &[String],
    own_repository: bool,
    externals: &[External],
    lock: &Lock,
) -> (Option<GroupManifest>, Vec<Problem>) {
    let file = format!("{dir}/{GROUP_FILE}");
    let dir = Some(dir);
    let manifest = match GroupManifest::parse(text) {
        Ok(manifest) => manifest,
        Err((message, span)) => {
            return (
                None,
                vec![
                    Problem::new(codes::E_PARSE, dir, file, message)
                        .at_line(span.map(|s| line_of(text, s.start))),
                ],
            );
        }
    };
    let mut problems: Vec<Problem> = manifest
        .validate()
        .into_iter()
        .map(|message| Problem::new(codes::E_REL, dir, &file, message))
        .collect();
    if !manifest.trees.is_empty() && !own_repository {
        // A tree of [trees] is read from the group's own repository at its
        // locked commit, which only a vendor locked per KMI branch has.
        problems.push(Problem::new(
            codes::E_REL,
            dir,
            &file,
            "[trees] is for a group of a source repository vendor; a group of the vendor repository names its trees in [sources]",
        ));
    }
    problems.extend(
        manifest
            .file_problems(paths)
            .into_iter()
            .map(|message| Problem::new(codes::E_SRC, dir, &file, message)),
    );
    for id in &manifest.externals {
        let message = match crate::build::external::declared(externals, id) {
            Err(err) => Some(err.to_string()),
            Ok(external) => crate::build::external::locked_commit(lock, external)
                .err()
                .map(|err| err.to_string()),
        };
        if let Some(message) = message {
            problems.push(Problem::new(codes::E_REL, dir, &file, message));
        }
    }
    (Some(manifest), problems)
}

/// A group a build will make, with everything it needs from outside the
/// kernel tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupJob {
    /// The group ID: its directory in the vendor repository, or
    /// `groups/<vendor>/<directory>` of a source repository vendor.
    pub dir: String,
    /// Where a group of a source repository vendor is read from; `None`
    /// for a directory of the vendor repository.
    pub origin: Option<GroupOrigin>,
    pub manifest: GroupManifest,
    /// The files of the group directory (paths relative to it), without
    /// those of its `[trees]` directories.
    pub files: BTreeMap<String, Vec<u8>>,
    /// External id -> its fetched tree (bare repository, locked commit,
    /// directory).
    pub externals: BTreeMap<String, crate::build::external::ExternalTree>,
    /// Tree name (`[sources]` and `[trees]`) -> its tree: the external's,
    /// or the directory of the group's own repository at its commit.
    pub trees: BTreeMap<String, crate::build::external::ExternalTree>,
    /// The locked clang commit, part of the msm cache key.
    pub clang_commit: String,
    /// The clang version of the build's source (`r487747c`); the msm tree
    /// must ask for the same.
    pub clang_version: String,
}

/// The vendor, KMI branch and commit a group of a source repository
/// vendor is read from, as `lunar.lock` records them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupOrigin {
    pub vendor: String,
    pub branch: String,
    pub commit: String,
    /// The group's directory in the vendor's repository.
    #[serde(skip)]
    pub path: String,
    /// The vendor's local clone.
    #[serde(skip)]
    pub clone: PathBuf,
}

/// The checked manifest of a group of a source repository vendor at
/// `location`, read from the vendor's local clone at the locked commit
/// (which must be there), with its files and where it is read from.
fn read_vendor_group(
    project: &Project,
    tmp: &Path,
    lock: &Lock,
    id: &str,
    location: &GroupLocation,
) -> Result<(GroupManifest, BTreeMap<String, Vec<u8>>, GroupOrigin)> {
    let (Some(vendor), Some(branch), Some(path), Some(commit)) = (
        &location.vendor,
        &location.branch,
        &location.path,
        &location.commit,
    ) else {
        bail!("module group {id} has no location in lunar.lock; run `lunar vendor lock`");
    };
    let clone = branch_vendor::require_commit(project, tmp, lock, vendor, branch, commit)?;
    let relock = || format!("cannot read {path}/{GROUP_FILE} for {id}. Run `lunar vendor lock`");
    let text = branch_vendor::group_text(tmp, &clone, commit, path).with_context(relock)?;
    let table: toml::Table = toml::from_str(&text).with_context(relock)?;
    if !table.get("msm").is_some_and(toml::Value::is_table) {
        bail!(
            "module group {id} is locked for lunar and needs [msm] in {path}/{GROUP_FILE}. Run `lunar vendor lock`"
        );
    }
    let namespace = branch_vendor::vendor_namespace(tmp, &clone, commit).with_context(|| {
        format!("cannot read the vendor namespace for {id}. Run `lunar vendor lock`")
    })?;
    let expected = format!("{namespace}/{path}");
    if id != expected {
        bail!(
            "lunar.lock lists module group {id} at {path}, whose group ID is {expected}. Run `lunar vendor lock`"
        );
    }
    let paths = branch_vendor::group_paths(tmp, &clone, commit, path)?;
    let (manifest, problems) =
        check_manifest(id, &text, &paths, true, &project.config.externals, lock);
    let manifest = checked(manifest, &problems)?;
    let files = branch_vendor::group_files(tmp, &clone, commit, path, &paths, &manifest)?;
    let origin = GroupOrigin {
        vendor: vendor.clone(),
        branch: branch.clone(),
        commit: commit.clone(),
        path: path.clone(),
        clone,
    };
    Ok((manifest, files, origin))
}

/// `manifest` when `problems` holds no error.
fn checked(manifest: Option<GroupManifest>, problems: &[Problem]) -> Result<GroupManifest> {
    let errors: Vec<String> = problems
        .iter()
        .filter(|p| p.is_error())
        .map(ToString::to_string)
        .collect();
    match manifest.filter(|_| errors.is_empty()) {
        Some(manifest) => Ok(manifest),
        None => Err(ConfigError::many(errors).into()),
    }
}

/// The groups that lunar builds of a device's layers, checked and with
/// their externals fetched (`fetch` false: only resolved from the lock, for
/// builds that stop before the groups are built). A directory of a
/// repository with features is read from `index`, from the repository
/// that owns it (lunar's or another one, by its namespace) as the index
/// read it; a group of a source repository vendor from the vendor's local
/// clone at the commit `lunar.lock` records.
pub fn prepare(
    home: &Home,
    project: &Project,
    lock: &Lock,
    index: &VendorIndex,
    groups: &[ResolvedGroup],
    clang: &LockedToolchain,
    fetch: bool,
) -> Result<Vec<GroupJob>> {
    let externals = &project.config.externals;
    let mut jobs = Vec::new();
    for resolved in groups {
        let dir = &resolved.id;
        let (manifest, files, origin) = match &resolved.location.vendor_dir {
            Some(_) => {
                let group = index.groups.get(dir).ok_or_else(|| {
                    ConfigError::new(format!(
                        "module group {dir} does not exist in the vendor repository (no {dir}/{GROUP_FILE})"
                    ))
                })?;
                let (manifest, problems) = check_group(group, externals, lock);
                let manifest = checked(manifest, &problems)?;
                let wanted: Vec<String> = group
                    .paths
                    .iter()
                    .filter(|p| p.as_str() != GROUP_FILE)
                    .map(|p| format!("{dir}/{p}"))
                    .collect();
                let files = index
                    .read_files(&wanted)?
                    .into_iter()
                    .map(|(path, data)| (path[dir.len() + 1..].to_string(), data))
                    .collect();
                (manifest, files, None)
            }
            None => {
                let (manifest, files, origin) =
                    read_vendor_group(project, &home.tmp_dir()?, lock, dir, &resolved.location)?;
                (manifest, files, Some(origin))
            }
        };
        let mut fetched = BTreeMap::new();
        for id in &manifest.externals {
            let external = crate::build::external::declared(externals, id)?;
            let commit = crate::build::external::locked_commit(lock, external)?;
            let bare = if fetch {
                PathBuf::from(crate::build::external::ensure(home, lock, external)?.path)
            } else {
                home.join(crate::build::external::cache_relative(external))?
            };
            fetched.insert(
                id.clone(),
                crate::build::external::ExternalTree::new(bare, commit, external),
            );
        }
        let trees = group_trees(&manifest, &fetched, origin.as_ref());
        jobs.push(GroupJob {
            dir: dir.clone(),
            origin,
            manifest,
            files,
            externals: fetched,
            trees,
            clang_commit: clang.commit.clone(),
            clang_version: clang.version.clone(),
        });
    }
    Ok(jobs)
}

/// The tree map of a group: each tree of `[sources]` is the tree of its
/// external in `fetched`, each tree of `[trees]` the directory of the
/// group's own repository (`origin`) at its commit.
fn group_trees(
    manifest: &GroupManifest,
    fetched: &BTreeMap<String, crate::build::external::ExternalTree>,
    origin: Option<&GroupOrigin>,
) -> BTreeMap<String, crate::build::external::ExternalTree> {
    let mut trees: BTreeMap<String, crate::build::external::ExternalTree> = manifest
        .sources
        .iter()
        .filter_map(|(tree, id)| Some((tree.clone(), fetched.get(id)?.clone())))
        .collect();
    if let Some(origin) = origin {
        for (tree, dir) in &manifest.trees {
            trees.insert(
                tree.clone(),
                crate::build::external::ExternalTree {
                    bare: origin.clone.clone(),
                    commit: origin.commit.clone(),
                    path: Some(format!("{}/{dir}", origin.path)),
                },
            );
        }
    }
    trees
}

/// A group built for this build: its members as the DDK build wrote them,
/// the CRCs computed for its stock providers and the msm exports.
#[derive(Debug, Clone)]
pub struct BuiltGroup {
    /// The group's directory ID.
    pub dir: String,
    /// `id` of its group.toml.
    pub name: String,
    /// Member name and captured bytes, in build order.
    pub members: Vec<(String, Vec<u8>)>,
    pub computed: ddk::Computed,
    /// The msm `Module.symvers`: symbol to CRC.
    pub msm: BTreeMap<String, String>,
}

/// Builds the groups `jobs` after the first Image pass, against the stock
/// providers of `first` (the first module set of the build, in the
/// manifest's provider order, first match in that set), copies the raw
/// members to `<dist>/module-groups/<group>/` for `lunar verify static
/// --swap` and writes `<logs>/module-groups.json`. The members are read
/// once from the DDK build ([`ddk::build_members`]); nothing here checks
/// them against the module sets: the embed plugin does, from the facts.
pub fn build_groups(
    ctx: &ddk::Ctx,
    jobs: &[GroupJob],
    first: &LoadedSet,
    work: &Path,
    dist: &Path,
) -> Result<(Vec<BuiltGroup>, Vec<GroupRecord>)> {
    let home = ctx.env.home;
    let mut groups = Vec::new();
    let mut records = Vec::new();
    for job in jobs {
        let manifest = &job.manifest;
        let msm = ddk::msm_tree(ctx, job)?;
        let mut stock = BTreeMap::new();
        for provider in &manifest.stock_providers {
            let module = first
                .partitions
                .iter()
                .flat_map(|p| &p.modules)
                .find(|m| &m.name == provider)
                .ok_or_else(|| {
                    anyhow!(
                        "stock provider {provider} is not in module set {}",
                        first.meta.name
                    )
                })?;
            let path = moduleset::module_set_dir(home, &first.meta.name)?
                .join(&module.partition)
                .join(&module.file);
            stock.insert(
                provider.clone(),
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?,
            );
        }
        let group_work = work.join(&manifest.id);
        if fs::symlink_metadata(&group_work).is_ok() {
            fs::remove_dir_all(&group_work)
                .with_context(|| format!("cannot remove {}", group_work.display()))?;
        }
        let built = ddk::build_members(ctx, job, &msm, &group_work, &stock)?;
        let kept = dist.join(DIST_DIR).join(&manifest.id);
        fs::create_dir_all(&kept).with_context(|| format!("cannot create {}", kept.display()))?;
        for (name, raw) in &built.members {
            let target = kept.join(format!("{name}.ko"));
            fs::write(&target, raw)
                .with_context(|| format!("cannot write {}", target.display()))?;
        }
        let msm_symvers: BTreeMap<String, String> = kmi::parse_symvers(
            &fs::read_to_string(msm.out.join("Module.symvers"))
                .context("cannot read the msm Module.symvers")?,
        )
        .into_iter()
        .map(|(s, e)| (s, e.crc))
        .collect();
        records.push(GroupRecord {
            dir: job.dir.clone(),
            origin: job.origin.clone(),
            msm: msm.record,
            members: built.members.iter().map(|(n, _)| n.clone()).collect(),
        });
        groups.push(BuiltGroup {
            dir: job.dir.clone(),
            name: manifest.id.clone(),
            members: built.members,
            computed: built.computed,
            msm: msm_symvers,
        });
    }
    let log = ctx.logs.join("module-groups.json");
    fs::write(&log, serde_json::to_string_pretty(&records)?)
        .with_context(|| format!("cannot write {}", log.display()))?;
    Ok((groups, records))
}

/// What `build.json` records of a group.
#[derive(Debug, Clone, Serialize)]
pub struct GroupRecord {
    pub dir: String,
    /// The vendor, branch and commit of a group of a source repository
    /// vendor.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub origin: Option<GroupOrigin>,
    pub msm: ddk::MsmRecord,
    pub members: Vec<String>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const SAMPLE: &str = r#"
id = "wlan"
description = "s"
branches = ["android14-6.1"]
externals = ["msm", "ipa", "rmnet", "plat", "cld"]
replaces = ["a", "b", "c"]
stock_providers = ["hwid"]
[sources]
platform = "plat"
"qcacld-3.0" = "cld"
[msm]
external = "msm"
defconfig = "gki_defconfig"
fragments = ["arch/arm64/configs/vendor/x.config"]
target = "pineapple"
kcflags = "-D__ANDROID_COMMON_KERNEL__"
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
[[member]]
name = "b"
tree = "platform"
kdir = "b"
sources = ["b/b.c"]
include_dirs = ["a"]
deps = ["a"]
cond = [{ config = "CONFIG_X", on = ["b/x.c"] }]
[[member]]
name = "c"
tree = "qcacld-3.0"
bzl = "m.bzl"
chipset = "kiwi-v2"
deps = ["a", "b"]
extra_includes = [{ tree = "platform", path = "a" }, { external = "ipa", path = "inc" }]
"#;

    #[test]
    fn sample_is_valid() {
        let manifest = GroupManifest::parse(SAMPLE).unwrap();
        assert_eq!(manifest.validate(), Vec::<String>::new());
        assert_eq!(
            manifest.members[2].trees(&manifest),
            ["platform", "qcacld-3.0"]
        );
        assert_eq!(manifest.members[0].trees(&manifest), ["platform"]);
    }

    #[test]
    fn group_summary_is_rejected() {
        let (message, _) =
            GroupManifest::parse(&SAMPLE.replace("description =", "summary =")).unwrap_err();
        assert_eq!(message, "`summary` was renamed to `description`");
    }

    #[test]
    fn old_member_keys_are_rejected() {
        for (old, new) in [("srcs", "sources"), ("includes", "include_dirs")] {
            let text = SAMPLE.replace(&format!("\n{new} ="), &format!("\n{old} ="));
            let (message, span) = GroupManifest::parse(&text).unwrap_err();
            assert_eq!(message, format!("`{old}` was renamed to `{new}`"));
            assert_eq!(&text[span.unwrap()], old);
        }
    }

    #[test]
    fn replaces_must_equal_the_members() {
        let missing = SAMPLE.replace(r#"replaces = ["a", "b", "c"]"#, r#"replaces = ["a", "b"]"#);
        let problems = GroupManifest::parse(&missing).unwrap().validate();
        assert_eq!(problems, ["member c is not in replaces"]);
        let extra = SAMPLE.replace(
            r#"replaces = ["a", "b", "c"]"#,
            r#"replaces = ["a", "b", "c", "d"]"#,
        );
        let problems = GroupManifest::parse(&extra).unwrap().validate();
        assert_eq!(problems, ["replaces names d, which is not a member"]);
    }

    #[test]
    fn vendor_check_of_a_group() {
        let group = IndexedGroup {
            dir: "drivers/wlan".to_string(),
            text: SAMPLE.to_string(),
            paths: vec!["group.toml".to_string(), "include/hwid.h".to_string()],
        };
        let externals: Vec<External> = ["msm", "ipa", "rmnet", "plat"]
            .iter()
            .map(|id| External {
                path: None,
                id: id.to_string(),
                url: "https://e/x".to_string(),
                reference: "refs/heads/m".to_string(),
            })
            .collect();
        let mut lock = Lock::default();
        for external in &externals[..3] {
            lock.set_external(crate::config::lock::LockedExternal {
                id: external.id.clone(),
                url: external.url.clone(),
                reference: external.reference.clone(),
                commit: "84905449098b147a0fe8a13a9ab0485db25841ed".to_string(),
                from: crate::config::lock::FROM_PROJECT.to_string(),
            });
        }
        let (_, problems) = check_group(&group, &externals, &lock);
        let messages: Vec<String> = problems.iter().map(|p| p.message.clone()).collect();
        assert_eq!(
            messages,
            [
                "crc.hwid_stub crc/hwid_stub.c does not exist",
                "external plat is not locked; run `lunar external lock plat`",
                "external cld is not declared in lunar.toml (`external`)",
            ]
        );
        let broken = IndexedGroup {
            text: SAMPLE.replace(r#"replaces = ["a", "b", "c"]"#, r#"replaces = ["a"]"#),
            ..group
        };
        let (_, problems) = check_group(&broken, &externals, &lock);
        assert!(
            problems
                .iter()
                .any(|p| p.message == "member b is not in replaces")
        );
    }

    #[test]
    fn other_rules() {
        let cases = [
            (
                r#"deps = ["a", "b"]"#,
                r#"deps = ["a", "z"]"#,
                "dependency z is not a member listed before it",
            ),
            (
                r#"externals = ["msm", "ipa", "rmnet", "plat", "cld"]"#,
                r#"externals = ["msm", "ipa", "rmnet", "plat"]"#,
                "sources.qcacld-3.0 names cld, which is not in externals",
            ),
            (
                r#"stock_providers = ["hwid"]"#,
                r#"stock_providers = ["a"]"#,
                "stock_providers names a, which is a member",
            ),
            (r#"chipset = "kiwi-v2""#, "", "a bzl member needs chipset"),
            (r#"kdir = "a""#, "", "give either kdir"),
            (
                r#"id = "wlan""#,
                r#"id = "drivers/wlan""#,
                "id \"drivers/wlan\"",
            ),
        ];
        for (from, to, expected) in cases {
            let text = SAMPLE.replacen(from, to, 1);
            let problems = GroupManifest::parse(&text).unwrap().validate();
            assert!(
                problems.iter().any(|p| p.contains(expected)),
                "{expected}: {problems:?}"
            );
        }
    }
}
