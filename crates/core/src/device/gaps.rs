// SPDX-License-Identifier: Apache-2.0
//! `lunar device gaps`: what is missing for a device on a KMI branch.
//!
//! Every check gives items with the status `ok`, `gap` or `unchecked` (the
//! data it needs is not available: no local kernel tree, no unpacked module
//! set, no `--apply-check`). Checks whose finding is only a warning or a
//! note (`G-RVH-DUP`, `G-HOOK-UNUSED`) report `ok` with a reason that starts
//! with `warning:` or `note:`, so they never fail the command.
//!
//! The profile layer: a profile in `profiles/` that names the device and
//! whose source is the branch's source is merged as the profile layer, with
//! the stock layer it names (the only such profile, or the one `--profile`
//! names). `G-PROFILE` (status `ok`) says which profile was merged, or with a
//! `note:` reason that none was; the board layers are then checked once per
//! stock file of the device.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::build::feature::{ANY_BRANCH, MANIFEST_FILE};
use crate::build::index::{BUILD_FILE, IndexedFeature, VendorIndex, cat_files};
use crate::build::manifest::check::{Site, hook_registrations};
use crate::build::manifest::{self, CheckOptions, KernelCheck, Manifest};

use crate::build::vendor::{self, VendorInput};
use crate::config::Profile;
use crate::config::device::{Origin, ResolvedDevice, for_stock, per_stock, stock_note};
use crate::config::lock::Lock;
use crate::config::{Project, Source};
use crate::device::hooks::{self, ModuleHooks};
use crate::device::modules;
use crate::device::moduleset;
use crate::device::verify::{self, LoadedSet};
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::Home;
use crate::infra::report::{EXIT_CONFIG, EXIT_OK};
use crate::plugin::hook;
use crate::source::kconfig::KernelSymbols;

pub const GAPS_SCHEMA_VERSION: u32 = 1;
/// The directory of the vendor hook declarations in a kernel tree.
pub const HOOKS_DIR: &str = "include/trace/hooks";
/// The most callbacks a restricted vendor hook takes
/// (`ANDROID_RVH_NR_PROBES_MAX` in ACK `kernel/tracepoint.c`).
pub const RVH_MAX_PROBES: usize = 2;

const SYMBOL_TABLE_NOTE: &str =
    "module registrations counted from the symbol table, one per module; disassembly not done";
const SOURCE_SCAN_NOTE: &str = "our features counted by source scan, may be incomplete";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GapStatus {
    Ok,
    Gap,
    Unchecked,
}

impl GapStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GapStatus::Ok => "ok",
            GapStatus::Gap => "gap",
            GapStatus::Unchecked => "unchecked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GapItem {
    pub code: &'static str,
    pub subject: String,
    pub status: GapStatus,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
}

/// The output of `lunar device gaps`. The field names are a public
/// interface.
#[derive(Debug, Clone, Serialize)]
pub struct GapReport {
    pub schema_version: u32,
    pub device: String,
    pub branch: String,
    pub source: String,
    pub items: Vec<GapItem>,
}

impl GapReport {
    pub fn count(&self, status: GapStatus) -> usize {
        self.items.iter().filter(|i| i.status == status).count()
    }

    /// `EXIT_CONFIG` when there is a gap, or with `strict` an unchecked
    /// item; `EXIT_OK` otherwise.
    pub fn exit_code(&self, strict: bool) -> u8 {
        let failed =
            self.count(GapStatus::Gap) > 0 || (strict && self.count(GapStatus::Unchecked) > 0);
        if failed { EXIT_CONFIG } else { EXIT_OK }
    }
}

pub mod gap_codes {
    pub const G_FEATURE: &str = "G-FEATURE";
    pub const G_PATCH: &str = "G-PATCH";
    pub const G_APPLY: &str = "G-APPLY";
    pub const G_SYMBOL: &str = "G-SYMBOL";
    pub const G_HOOK: &str = "G-HOOK";
    pub const G_MODSET: &str = "G-MODSET";
    pub const G_REPLACE: &str = "G-REPLACE";
    pub const G_SOURCE: &str = "G-SOURCE";
    pub const G_KMI_SLOT: &str = "G-KMI-SLOT";
    pub const G_RVH_LIMIT: &str = "G-RVH-LIMIT";
    pub const G_RVH_DUP: &str = "G-RVH-DUP";
    pub const G_RVH_DATA: &str = "G-RVH-DATA";
    pub const G_SLOT: &str = "G-SLOT";
    pub const G_HOOK_UNUSED: &str = "G-HOOK-UNUSED";
    pub const G_PROFILE: &str = "G-PROFILE";
}
use gap_codes::*;

/// A scratch file or directory, removed when dropped so that no exit path
/// leaves it behind.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = fs::remove_dir_all(&self.0);
        } else {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// A kernel tree of the target source.
#[derive(Debug, Clone)]
pub enum Tree {
    /// A directory (`--kernel-dir`): the kernel tree itself.
    Dir(PathBuf),
    /// A commit in a git repository, read without checking it out.
    /// `kernel_dir` is the kernel's directory inside the repository.
    Commit {
        repo: PathBuf,
        commit: String,
        kernel_dir: String,
    },
    /// No tree, and why.
    Missing(String),
}

impl Tree {
    fn origin(&self) -> String {
        match self {
            Tree::Dir(dir) => dir.display().to_string(),
            Tree::Commit { repo, commit, .. } => format!("{} at {commit}", repo.display()),
            Tree::Missing(reason) => reason.clone(),
        }
    }

    fn prefixed(kernel_dir: &str, path: &str) -> String {
        if kernel_dir == "." || kernel_dir.is_empty() {
            path.to_string()
        } else {
            format!("{}/{path}", kernel_dir.trim_end_matches('/'))
        }
    }

    fn symbols(&self, tmp: &Path) -> Result<KernelSymbols> {
        match self {
            Tree::Dir(dir) => KernelSymbols::from_dir(dir),
            Tree::Commit { repo, commit, .. } => KernelSymbols::from_commit(tmp, repo, commit),
            Tree::Missing(reason) => anyhow::bail!("{reason}"),
        }
    }

    /// The text of every file in [`HOOKS_DIR`].
    fn hook_headers(&self, tmp: &Path) -> Result<Vec<String>> {
        match self {
            Tree::Dir(dir) => {
                let hooks = dir.join(HOOKS_DIR);
                let mut texts = Vec::new();
                if hooks.is_dir() {
                    let mut paths: Vec<PathBuf> = fs::read_dir(&hooks)
                        .with_context(|| format!("cannot read {}", hooks.display()))?
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.is_file())
                        .collect();
                    paths.sort();
                    for path in paths {
                        let bytes = fs::read(&path)
                            .with_context(|| format!("cannot read {}", path.display()))?;
                        texts.push(String::from_utf8_lossy(&bytes).into_owned());
                    }
                }
                Ok(texts)
            }
            Tree::Commit {
                repo,
                commit,
                kernel_dir,
            } => {
                let dir = Self::prefixed(kernel_dir, HOOKS_DIR);
                let repo_str = repo.to_string_lossy();
                let listing = git::run(
                    tmp,
                    &[
                        "--git-dir",
                        &repo_str,
                        "ls-tree",
                        "-z",
                        "--name-only",
                        commit,
                        "--",
                        &format!("{dir}/"),
                    ],
                )?;
                let paths: Vec<String> = listing
                    .split('\0')
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect();
                Ok(cat_files(tmp, repo, commit, &paths)?
                    .values()
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                    .collect())
            }
            Tree::Missing(reason) => anyhow::bail!("{reason}"),
        }
    }

    /// `git apply --check` of `patches` in order, as one series, against
    /// the tree. `Ok(Err(message))` when they do not apply.
    fn apply_check(&self, tmp: &Path, patches: &[PathBuf]) -> Result<Result<(), String>> {
        let paths: Vec<String> = patches
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let result = match self {
            Tree::Dir(dir) => {
                // Without a repository of its own, the directory must not be
                // taken for a subdirectory of an enclosing one, where git
                // apply would skip the paths outside it.
                let dir_str = dir.to_string_lossy().into_owned();
                let mut args = vec![
                    "-C",
                    dir_str.as_str(),
                    "apply",
                    "--check",
                    "--whitespace=nowarn",
                ];
                args.extend(paths.iter().map(String::as_str));
                let ceiling = dir.parent().unwrap_or(dir);
                git::run_env(tmp, &[("GIT_CEILING_DIRECTORIES", ceiling)], &args)
            }
            Tree::Commit {
                repo,
                commit,
                kernel_dir,
            } => {
                // A scratch index holds the commit's tree; `--cached`
                // checks against it without a work tree.
                let index = Scratch(tmp.join(format!("gaps-index-{}", std::process::id())));
                let repo_str = repo.to_string_lossy().into_owned();
                let env = [("GIT_INDEX_FILE", index.0.as_path())];
                git::run_env(tmp, &env, &["--git-dir", &repo_str, "read-tree", commit])?;
                let directory = format!("--directory={kernel_dir}");
                let mut args = vec![
                    "--git-dir",
                    repo_str.as_str(),
                    "apply",
                    "--check",
                    "--cached",
                    "--whitespace=nowarn",
                ];
                if kernel_dir != "." && !kernel_dir.is_empty() {
                    args.push(&directory);
                }
                args.extend(paths.iter().map(String::as_str));
                git::run_env(tmp, &env, &args)
            }
            Tree::Missing(reason) => anyhow::bail!("{reason}"),
        };
        Ok(result.map(|_| ()).map_err(|err| format!("{err:#}")))
    }
}

/// A module set of the device, unpacked in LUNAR_HOME or not.
#[derive(Debug, Clone)]
pub enum SetState {
    Loaded(Box<LoadedSet>),
    Missing(String),
}

/// What the gap checks read.
pub struct GapInputs<'a> {
    pub resolved: &'a ResolvedDevice,
    /// `None` when the device's source is not in `sources/`.
    pub source: Option<&'a Source>,
    /// Whether `lunar.lock` locks the source.
    pub source_locked: bool,
    pub index: &'a VendorIndex,
    pub tree: &'a Tree,
    pub apply_check: bool,
    pub sets: &'a [(String, SetState)],
    /// Scratch directory for patch files and the git index.
    pub tmp: &'a Path,
    /// The profile merged as the profile layer.
    pub profile: Option<&'a Profile>,
    /// Why that profile, or why none, for the `G-PROFILE` item.
    pub profile_note: &'a str,
    /// What the build hooks of plugins expect of a build of the device
    /// ([`hook::expectations`]): the features they select and the modules
    /// they keep from loading; why the hooks could not run otherwise.
    pub expected: &'a Result<hook::Expectations, String>,
}

/// The parts of a feature definition the checks use.
#[derive(Debug, Clone, Default)]
struct FeatureInfo {
    /// Supports builtin mode and, once selected, is built in.
    builtin: bool,
    branches: Vec<String>,
    patches: BTreeMap<String, Vec<String>>,
    replaces: Vec<String>,
    slots: Vec<String>,
    /// Headers installed into the kernel tree: tree path to feature path.
    headers: BTreeMap<String, String>,
    error: Option<String>,
}

fn feature_info(index: &VendorIndex, feature: &IndexedFeature) -> FeatureInfo {
    let mut info = FeatureInfo::default();
    match feature.texts.get(MANIFEST_FILE).map(|t| Manifest::parse(t)) {
        Some(Ok(_)) => {
            // The derived values (branches, patches and headers from the
            // directory) come with the full parse.
            let mut problems = Vec::new();
            let parsed = match manifest::parse(
                feature,
                manifest::vendor_in(index, &feature.id),
                &mut problems,
            ) {
                Ok(parsed) => parsed,
                Err(err) => {
                    info.error = Some(format!("{err:#}"));
                    return info;
                }
            };
            let Some(m) = parsed.manifest.as_ref() else {
                info.error = Some(format!("{} does not parse", feature.file(MANIFEST_FILE)));
                return info;
            };
            info.builtin = m
                .support
                .modes
                .contains(&crate::config::FeatureMode::Builtin);
            info.branches = m.support.branches.clone();
            info.patches = m.integrate.patches.clone();
            if parsed.replaces_unresolved() {
                // `replaces = true` names the objects of build.toml, which
                // did not parse: the replaced modules are unknown.
                info.error = Some(
                    match problems.iter().find(|p| p.file.ends_with(BUILD_FILE)) {
                        Some(p) => p.to_string(),
                        None => format!("{} is missing", feature.file(BUILD_FILE)),
                    },
                );
            }
            info.replaces = parsed.replaced_modules();
            info.slots = m.kmi.slots.clone();
            info.headers = m.integrate.headers.clone();
        }
        Some(Err((err, _))) => info.error = Some(format!("{}: {err}", feature.file(MANIFEST_FILE))),
        None => info.error = Some(format!("{} is missing", feature.file(MANIFEST_FILE))),
    }
    info
}

impl FeatureInfo {
    fn branch_patches(&self, source: &str, branch: &str) -> Option<&Vec<String>> {
        self.patches
            .get(source)
            .or_else(|| self.patches.get(branch))
    }
}

/// Hook name to the places that register it.
type Hooks = BTreeMap<String, Vec<Site>>;

/// A selected feature: its ID, the layer that selected it, its definition.
struct Selected {
    id: String,
    layer: Option<String>,
    info: FeatureInfo,
}

fn layer_of(origin: &Origin) -> Option<String> {
    Some(origin.layer.as_str().to_string())
}

fn item(
    code: &'static str,
    subject: impl Into<String>,
    status: GapStatus,
    reason: impl Into<String>,
    layer: Option<String>,
) -> GapItem {
    GapItem {
        code,
        subject: subject.into(),
        status,
        reason: reason.into(),
        layer,
    }
}

/// Runs every check on the given inputs.
pub fn check(inputs: &GapInputs<'_>) -> Result<GapReport> {
    let resolved = inputs.resolved;
    let branch = resolved.branch.as_str();
    let source_id = resolved.source.as_str();
    let mut items = Vec::new();

    // G-SOURCE
    items.push(match (inputs.source, inputs.source_locked) {
        (None, _) => item(
            G_SOURCE,
            source_id,
            GapStatus::Gap,
            format!("source {source_id} is neither in sources/ nor a default of lunar"),
            None,
        ),
        (Some(_), false) => item(
            G_SOURCE,
            source_id,
            GapStatus::Gap,
            format!("lunar.lock does not lock source {source_id}; run `lunar fetch {source_id}`"),
            None,
        ),
        (Some(_), true) => item(
            G_SOURCE,
            source_id,
            GapStatus::Ok,
            "defined in sources/ and locked in lunar.lock",
            None,
        ),
    });

    // G-PROFILE
    items.push(match inputs.profile {
        Some(profile) => item(
            G_PROFILE,
            &profile.name,
            GapStatus::Ok,
            format!("merged as the profile layer ({})", inputs.profile_note),
            Some("profile".to_string()),
        ),
        None => item(
            G_PROFILE,
            "profile",
            GapStatus::Ok,
            format!(
                "note: {}; the board layers are checked once per stock file",
                inputs.profile_note
            ),
            None,
        ),
    });

    // G-FEATURE: the merged list, whose names the merge already resolved
    // through the same index (aliases included), as the build uses it.
    for warning in &resolved.warnings {
        items.push(item(
            G_FEATURE,
            "merge",
            GapStatus::Ok,
            format!("warning: {warning}"),
            None,
        ));
    }
    let mut selected: Vec<Selected> = Vec::new();
    for feature in &resolved.features {
        let layer = layer_of(&feature.origin);
        let id = feature.name.clone();
        let Some(indexed) = inputs.index.features.get(&id) else {
            let reason = match inputs.index.resolve(std::slice::from_ref(&id)) {
                Err(err) => err.problems.join("; "),
                Ok(_) => format!("feature {id} does not exist in the vendor source"),
            };
            items.push(item(G_FEATURE, &id, GapStatus::Gap, reason, layer));
            continue;
        };
        if selected.iter().any(|s| s.id == id) {
            continue;
        }
        // A feature that names a plugin comes only from that plugin, as in
        // the build (E-PLUGIN-DIRECT).
        if let Some(plugin) = inputs.index.plugin_of(&id) {
            let subject = match inputs.profile {
                Some(profile) => format!("profile {}", profile.name),
                None => format!("device {}", resolved.device),
            };
            items.push(item(
                G_FEATURE,
                &id,
                GapStatus::Gap,
                crate::build::direct_line(
                    &feature.origin.file,
                    feature.line,
                    &subject,
                    &id,
                    plugin,
                ),
                layer,
            ));
            continue;
        }
        let mut info = feature_info(inputs.index, indexed);
        // Only a feature that is built in replaces stock modules; the merged
        // mode (a profile may switch a feature to module) decides it.
        info.builtin &= feature.mode == crate::config::FeatureMode::Builtin;
        let written = match &feature.alias {
            Some(alias) => format!(" (written as alias {alias})"),
            None => String::new(),
        };
        let entry = if let Some(error) = &info.error {
            item(G_FEATURE, &id, GapStatus::Gap, error.clone(), layer.clone())
        } else if info.branches.iter().any(|b| b == ANY_BRANCH || b == branch) {
            item(
                G_FEATURE,
                &id,
                GapStatus::Ok,
                format!("supports {branch}{written}"),
                layer.clone(),
            )
        } else {
            item(
                G_FEATURE,
                &id,
                GapStatus::Gap,
                format!(
                    "branches ({}) do not include {branch}{written}",
                    info.branches.join(", ")
                ),
                layer.clone(),
            )
        };
        items.push(entry);
        selected.push(Selected { id, layer, info });
    }
    // A feature that names a plugin is not named even when a later
    // `exclude` drops it again: writing it is the error, as in the build.
    for excluded in &resolved.excluded {
        let id = &excluded.name;
        if selected.iter().any(|s| &s.id == id) {
            continue;
        }
        if let Some(plugin) = inputs.index.plugin_of(id) {
            let subject = match inputs.profile {
                Some(profile) => format!("profile {}", profile.name),
                None => format!("device {}", resolved.device),
            };
            items.push(item(
                G_FEATURE,
                id,
                GapStatus::Gap,
                crate::build::direct_line(&excluded.from.file, excluded.line, &subject, id, plugin),
                layer_of(&excluded.from),
            ));
        }
    }
    // The features the plan hooks of plugins select.
    if let Ok(expected) = inputs.expected {
        for id in &expected.select {
            if selected.iter().any(|s| &s.id == id) {
                continue;
            }
            if let Some(feature) = inputs.index.features.get(id) {
                selected.push(Selected {
                    id: id.clone(),
                    layer: None,
                    info: feature_info(inputs.index, feature),
                });
            }
        }
    }

    // G-PATCH
    for s in &selected {
        let entry = if s.info.patches.is_empty() {
            item(G_PATCH, &s.id, GapStatus::Ok, "no patches", s.layer.clone())
        } else if let Some(list) = s.info.branch_patches(source_id, branch) {
            item(
                G_PATCH,
                &s.id,
                GapStatus::Ok,
                format!("{} patch(es) for {branch}", list.len()),
                s.layer.clone(),
            )
        } else {
            item(
                G_PATCH,
                &s.id,
                GapStatus::Gap,
                format!(
                    "has patches for {} but not for {branch}",
                    s.info
                        .patches
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                s.layer.clone(),
            )
        };
        items.push(entry);
    }

    // The patches of the selected features for this branch, read once.
    let mut patch_paths: Vec<(String, Vec<String>)> = Vec::new();
    for s in &selected {
        if let Some(list) = s.info.branch_patches(source_id, branch) {
            patch_paths.push((
                s.id.clone(),
                list.iter().map(|p| format!("{}/{p}", s.id)).collect(),
            ));
        }
    }
    // A patch file the vendor source does not have is a gap of G-APPLY; a
    // failure to read the source is an error of the tool.
    let wanted: Vec<String> = patch_paths.iter().flat_map(|(_, p)| p.clone()).collect();
    let patch_texts = inputs.index.read_files_if_present(&wanted)?;

    // G-APPLY
    let tree_missing = match inputs.tree {
        Tree::Missing(reason) => Some(reason.clone()),
        _ => None,
    };
    if !inputs.apply_check {
        items.push(item(
            G_APPLY,
            "patches",
            GapStatus::Unchecked,
            "pass --apply-check to run git apply --check against the source tree",
            None,
        ));
    } else if let Some(reason) = &tree_missing {
        items.push(item(
            G_APPLY,
            "patches",
            GapStatus::Unchecked,
            reason.clone(),
            None,
        ));
    } else {
        let scratch = Scratch(
            inputs
                .tmp
                .join(format!("gaps-patches-{}", std::process::id())),
        );
        let dir = &scratch.0;
        let mut applied: Vec<PathBuf> = Vec::new();
        for s in &selected {
            let Some((_, paths)) = patch_paths.iter().find(|(id, _)| id == &s.id) else {
                items.push(item(
                    G_APPLY,
                    &s.id,
                    GapStatus::Ok,
                    "no patches for this branch",
                    s.layer.clone(),
                ));
                continue;
            };
            let mut mine = Vec::new();
            let mut missing = Vec::new();
            for path in paths {
                match patch_texts.get(path) {
                    Some(bytes) => {
                        let file = dir.join(path);
                        fs::create_dir_all(file.parent().unwrap_or(dir))?;
                        fs::write(&file, bytes)
                            .with_context(|| format!("cannot write {}", file.display()))?;
                        mine.push(file);
                    }
                    None => missing.push(path.clone()),
                }
            }
            if !missing.is_empty() {
                items.push(item(
                    G_APPLY,
                    &s.id,
                    GapStatus::Gap,
                    format!(
                        "patch file(s) not in the vendor source: {}",
                        missing.join(", ")
                    ),
                    s.layer.clone(),
                ));
                continue;
            }
            let mut series = applied.clone();
            series.extend(mine.iter().cloned());
            match inputs.tree.apply_check(inputs.tmp, &series)? {
                Ok(()) => {
                    items.push(item(
                        G_APPLY,
                        &s.id,
                        GapStatus::Ok,
                        format!(
                            "{} patch(es) apply to {} after the earlier features' patches",
                            mine.len(),
                            inputs.tree.origin()
                        ),
                        s.layer.clone(),
                    ));
                    applied = series;
                }
                Err(message) => items.push(item(
                    G_APPLY,
                    &s.id,
                    GapStatus::Gap,
                    format!("git apply --check failed: {message}"),
                    s.layer.clone(),
                )),
            }
        }
    }

    // C and Rust hook sources.
    let ids: Vec<String> = selected.iter().map(|s| s.id.clone()).collect();
    let mut wanted = Vec::new();
    for id in &ids {
        let feature = &inputs.index.features[id];
        for path in &feature.paths {
            let source = (path.ends_with(".c") || path.ends_with(".h") || path.ends_with(".rs"))
                && !path.starts_with("patches/");
            if source {
                wanted.push(feature.file(path));
            }
        }
    }
    let contents = inputs.index.read_files(&wanted)?;

    // G-SYMBOL
    let symbols = match &tree_missing {
        Some(reason) => Err(reason.clone()),
        None => inputs
            .tree
            .symbols(inputs.tmp)
            .map_err(|err| format!("cannot read the Kconfig symbols: {err:#}")),
    };
    let refs = match &symbols {
        Ok(symbols) if !ids.is_empty() => {
            manifest::check(
                inputs.index,
                Some(&ids),
                &CheckOptions {
                    generate_modinfo: false,
                    kernel: KernelCheck::Symbols(symbols),
                    repo_wide: false,
                    today: crate::source::version::Date::today_utc(),
                    review_after: None,
                },
            )?
            .kernel_refs
        }
        _ => BTreeMap::new(),
    };
    for s in &selected {
        let entry = match &symbols {
            Err(reason) => item(
                G_SYMBOL,
                &s.id,
                GapStatus::Unchecked,
                reason.clone(),
                s.layer.clone(),
            ),
            Ok(kernel) => {
                let refs = refs.get(&s.id).cloned().unwrap_or_default();
                let missing: Vec<String> = refs
                    .iter()
                    .filter(|r| r.found == Some(false))
                    .map(|r| format!("{} ({})", r.symbol, r.context))
                    .collect();
                let checked = refs.len();
                if missing.is_empty() {
                    item(
                        G_SYMBOL,
                        &s.id,
                        GapStatus::Ok,
                        format!("{checked} symbol reference(s) found in {}", kernel.origin),
                        s.layer.clone(),
                    )
                } else {
                    item(
                        G_SYMBOL,
                        &s.id,
                        GapStatus::Gap,
                        format!("not in {}: {}", kernel.origin, missing.join(", ")),
                        s.layer.clone(),
                    )
                }
            }
        };
        items.push(entry);
    }

    // Hooks used by our features (source scan).
    let mut ours: Vec<(&Selected, Hooks, Hooks)> = Vec::new();
    for s in &selected {
        let feature = &inputs.index.features[&s.id];
        ours.push((
            s,
            hook_registrations(feature, &contents, false)?,
            hook_registrations(feature, &contents, true)?,
        ));
    }

    // Headers the selected features install into the hook directory
    // (`[integrate] headers`).
    let hook_dir = format!("{HOOKS_DIR}/");
    let header_paths: Vec<String> = selected
        .iter()
        .flat_map(|s| {
            s.info
                .headers
                .iter()
                .filter(|(tree_path, _)| tree_path.starts_with(&hook_dir))
                .map(|(_, feature_path)| format!("{}/{feature_path}", s.id))
        })
        .collect();
    let installed_headers = inputs.index.read_files_if_present(&header_paths)?;

    // Hooks declared by the target source plus the selected patches and
    // installed headers.
    let declared = match &tree_missing {
        Some(reason) => Err(reason.clone()),
        None => match inputs.tree.hook_headers(inputs.tmp) {
            Ok(texts) => {
                let mut vh = BTreeSet::new();
                let mut rvh = BTreeSet::new();
                for text in &texts {
                    let (v, r) = hooks::declared_hooks(text);
                    vh.extend(v);
                    rvh.extend(r);
                }
                for bytes in patch_texts.values() {
                    let added = hooks::added_lines(&String::from_utf8_lossy(bytes));
                    let (v, r) = hooks::declared_hooks(&added);
                    vh.extend(v);
                    rvh.extend(r);
                }
                for bytes in installed_headers.values() {
                    let (v, r) = hooks::declared_hooks(&String::from_utf8_lossy(bytes));
                    vh.extend(v);
                    rvh.extend(r);
                }
                Ok((vh, rvh))
            }
            Err(err) => Err(format!("cannot read {HOOKS_DIR}: {err:#}")),
        },
    };

    // G-HOOK
    for (s, vh, rvh) in &ours {
        let entry = match &declared {
            Err(reason) => item(
                G_HOOK,
                &s.id,
                GapStatus::Unchecked,
                reason.clone(),
                s.layer.clone(),
            ),
            Ok((dvh, drvh)) => {
                let missing: Vec<String> = vh
                    .keys()
                    .filter(|h| !dvh.contains(*h))
                    .map(|h| format!("android_vh_{h}"))
                    .chain(
                        rvh.keys()
                            .filter(|h| !drvh.contains(*h))
                            .map(|h| format!("android_rvh_{h}")),
                    )
                    .collect();
                let used = vh.len() + rvh.len();
                if missing.is_empty() {
                    item(
                        G_HOOK,
                        &s.id,
                        GapStatus::Ok,
                        format!("{used} vendor hook(s) used, all declared ({SOURCE_SCAN_NOTE})"),
                        s.layer.clone(),
                    )
                } else {
                    item(
                        G_HOOK,
                        &s.id,
                        GapStatus::Gap,
                        format!(
                            "not declared in {HOOKS_DIR} of the source nor by the selected patches or headers: {} ({SOURCE_SCAN_NOTE})",
                            missing.join(", ")
                        ),
                        s.layer.clone(),
                    )
                }
            }
        };
        items.push(entry);
    }

    // G-KMI-SLOT: slots claimed by two selected features.
    let mut claimed: BTreeMap<&str, &str> = BTreeMap::new();
    let mut slot_conflicts = 0;
    for s in &selected {
        for slot in &s.info.slots {
            match claimed.get(slot.as_str()) {
                Some(other) if *other != s.id => {
                    slot_conflicts += 1;
                    items.push(item(
                        G_KMI_SLOT,
                        slot.clone(),
                        GapStatus::Gap,
                        format!("claimed by {other} and {}", s.id),
                        s.layer.clone(),
                    ));
                }
                _ => {
                    claimed.insert(slot, &s.id);
                }
            }
        }
    }
    if slot_conflicts == 0 {
        items.push(item(
            G_KMI_SLOT,
            "selection",
            GapStatus::Ok,
            format!("{} [kmi] slot(s) claimed, no conflict", claimed.len()),
            None,
        ));
    }

    // G-MODSET
    let kmi_branch = inputs
        .source
        .map(|s| s.kmi.branch.as_str())
        .unwrap_or(branch);
    if inputs.sets.is_empty() {
        items.push(item(
            G_MODSET,
            branch,
            GapStatus::Gap,
            "the device has no module set for this branch",
            Some("device".to_string()),
        ));
    }
    for (name, state) in inputs.sets {
        let entry = match state {
            SetState::Missing(reason) => item(
                G_MODSET,
                name,
                GapStatus::Unchecked,
                reason.clone(),
                Some("device".to_string()),
            ),
            SetState::Loaded(set) => match set.meta.kmi.as_deref() {
                Some(kmi) if kmi.split(':').next() == Some(kmi_branch) => item(
                    G_MODSET,
                    name,
                    GapStatus::Ok,
                    format!("kmi {kmi} matches {kmi_branch}"),
                    Some("device".to_string()),
                ),
                Some(kmi) => item(
                    G_MODSET,
                    name,
                    GapStatus::Gap,
                    format!("kmi {kmi} of meta.toml is not the source's KMI branch {kmi_branch}"),
                    Some("device".to_string()),
                ),
                None => item(
                    G_MODSET,
                    name,
                    GapStatus::Gap,
                    "meta.toml records no kmi",
                    Some("device".to_string()),
                ),
            },
        };
        items.push(entry);
    }
    let loaded_sets: Vec<(&String, &LoadedSet)> = inputs
        .sets
        .iter()
        .filter_map(|(name, state)| match state {
            SetState::Loaded(set) => Some((name, set.as_ref())),
            SetState::Missing(_) => None,
        })
        .collect();
    let no_set_reason = if inputs.sets.is_empty() {
        "the device has no module set for this branch".to_string()
    } else {
        "no module set of the device is unpacked in LUNAR_HOME/modules".to_string()
    };

    // G-REPLACE
    for s in selected.iter().filter(|s| !s.info.replaces.is_empty()) {
        for module in &s.info.replaces {
            let subject = format!("{} replaces {module}", s.id);
            let entry = if loaded_sets.is_empty() {
                item(
                    G_REPLACE,
                    subject,
                    GapStatus::Unchecked,
                    no_set_reason.clone(),
                    s.layer.clone(),
                )
            } else {
                let wanted = modules::module_name(module);
                let found: Vec<&str> = loaded_sets
                    .iter()
                    .filter(|(_, set)| {
                        set.partitions
                            .iter()
                            .flat_map(|p| &p.modules)
                            .any(|m| m.name == wanted)
                    })
                    .map(|(name, _)| name.as_str())
                    .collect();
                if found.len() == loaded_sets.len() {
                    item(
                        G_REPLACE,
                        subject,
                        GapStatus::Ok,
                        format!("in {}", found.join(", ")),
                        s.layer.clone(),
                    )
                } else {
                    item(
                        G_REPLACE,
                        subject,
                        GapStatus::Gap,
                        format!(
                            "module {module} is not in the module set(s) {}",
                            loaded_sets
                                .iter()
                                .map(|(n, _)| n.as_str())
                                .filter(|n| !found.contains(n))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        s.layer.clone(),
                    )
                }
            };
            items.push(entry);
        }
    }

    // Modules that do not load because the kernel replaces them or the
    // build hooks keep them from loading.
    let mut not_loaded: BTreeSet<String> = BTreeSet::new();
    for s in selected.iter().filter(|s| s.info.builtin) {
        not_loaded.extend(s.info.replaces.iter().map(|m| modules::module_name(m)));
    }
    let hooks_unknown: Option<&str> = match inputs.expected {
        Ok(expected) => {
            not_loaded.extend(
                expected
                    .not_loaded
                    .names
                    .iter()
                    .map(|m| modules::module_name(m)),
            );
            None
        }
        Err(why) => Some(why.as_str()),
    };

    // G-RVH-DUP (warning): one feature registering a hook twice.
    for (s, _, rvh) in &ours {
        for (hook, sites) in rvh.iter().filter(|(_, sites)| sites.len() >= 2) {
            let places: Vec<String> = sites
                .iter()
                .map(|x| format!("{}:{}", x.file, x.line))
                .collect();
            items.push(item(
                G_RVH_DUP,
                format!("android_rvh_{hook}"),
                GapStatus::Ok,
                format!(
                    "warning: {} registers it {} times ({}); a source scan cannot tell exclusive #ifdef branches apart",
                    s.id,
                    sites.len(),
                    places.join(", ")
                ),
                s.layer.clone(),
            ));
        }
    }

    // G-RVH-DATA needs a disassembly of the module calls.
    items.push(item(
        G_RVH_DATA,
        "modules",
        GapStatus::Unchecked,
        "needs the disassembly of each module's android_rvh_probe_register calls (llvm-objdump), which is not done",
        None,
    ));

    let our_rvh: BTreeMap<&str, Vec<(&str, usize)>> = {
        let mut map: BTreeMap<&str, Vec<(&str, usize)>> = BTreeMap::new();
        for (s, _, rvh) in &ours {
            for (hook, sites) in rvh {
                map.entry(hook.as_str())
                    .or_default()
                    .push((s.id.as_str(), sites.len()));
            }
        }
        map
    };
    if loaded_sets.is_empty() {
        for code in [G_RVH_LIMIT, G_SLOT, G_HOOK_UNUSED] {
            items.push(item(
                code,
                "modules",
                GapStatus::Unchecked,
                no_set_reason.clone(),
                None,
            ));
        }
    }
    let set_items = items.len();
    for (set_name, set) in &loaded_sets {
        let module_hooks: Vec<ModuleHooks> = hooks::loaded_module_hooks(set, &not_loaded);

        // G-RVH-LIMIT
        let mut all_rvh: BTreeSet<&str> = our_rvh.keys().copied().collect();
        for module in &module_hooks {
            all_rvh.extend(module.rvh.iter().map(String::as_str));
        }
        for hook in &all_rvh {
            let features = our_rvh.get(hook).cloned().unwrap_or_default();
            let users: Vec<&str> = module_hooks
                .iter()
                .filter(|m| m.rvh.contains(*hook))
                .map(|m| m.name.as_str())
                .collect();
            let count = features.iter().map(|(_, n)| n).sum::<usize>() + users.len();
            let mut who: Vec<String> = features
                .iter()
                .map(|(id, n)| format!("{id} x{n}"))
                .collect();
            who.extend(users.iter().map(|m| format!("{m}.ko")));
            let status = if count > RVH_MAX_PROBES {
                GapStatus::Gap
            } else {
                GapStatus::Ok
            };
            items.push(item(
                G_RVH_LIMIT,
                format!("android_rvh_{hook} ({set_name})"),
                status,
                format!(
                    "{count} registration(s), at most {RVH_MAX_PROBES}: {} ({SYMBOL_TABLE_NOTE}; {SOURCE_SCAN_NOTE})",
                    who.join(", ")
                ),
                None,
            ));
        }

        // G-SLOT
        let loaded_names: BTreeSet<&str> = module_hooks.iter().map(|m| m.name.as_str()).collect();
        let mut slot_items = 0;
        for slots in &resolved.vendor_slots {
            let module = modules::module_name(&slots.module);
            if !loaded_names.contains(module.as_str()) {
                continue;
            }
            for slot in &slots.slots {
                if let Some(owner) = claimed.get(slot.as_str()) {
                    slot_items += 1;
                    items.push(item(
                        G_SLOT,
                        format!("{slot} ({set_name})"),
                        GapStatus::Gap,
                        format!(
                            "claimed by feature {owner} and used by module {} that loads ({})",
                            slots.module, slots.origin.file
                        ),
                        layer_of(&slots.origin),
                    ));
                }
            }
        }
        if slot_items == 0 {
            items.push(item(
                G_SLOT,
                format!("vendor_slots ({set_name})"),
                GapStatus::Ok,
                "no reserved field of a loaded module is claimed by a selected feature".to_string(),
                None,
            ));
        }

        // G-HOOK-UNUSED (note): hooks the modules use that the source does
        // not declare.
        match &declared {
            Err(reason) => items.push(item(
                G_HOOK_UNUSED,
                format!("modules ({set_name})"),
                GapStatus::Unchecked,
                reason.clone(),
                None,
            )),
            Ok((dvh, drvh)) => {
                let mut missing: BTreeMap<String, Vec<&str>> = BTreeMap::new();
                for module in &module_hooks {
                    for hook in module.vh.iter().filter(|h| !dvh.contains(*h)) {
                        missing
                            .entry(format!("android_vh_{hook}"))
                            .or_default()
                            .push(&module.name);
                    }
                    for hook in module.rvh.iter().filter(|h| !drvh.contains(*h)) {
                        missing
                            .entry(format!("android_rvh_{hook}"))
                            .or_default()
                            .push(&module.name);
                    }
                }
                if missing.is_empty() {
                    items.push(item(
                        G_HOOK_UNUSED,
                        format!("modules ({set_name})"),
                        GapStatus::Ok,
                        format!(
                            "every hook the {} loaded modules use is declared",
                            module_hooks.len()
                        ),
                        None,
                    ));
                }
                for (hook, users) in missing {
                    items.push(item(
                        G_HOOK_UNUSED,
                        format!("{hook} ({set_name})"),
                        GapStatus::Ok,
                        format!(
                            "note: used by {} but not declared in the source; these modules would fail to load on it",
                            users.iter().map(|m| format!("{m}.ko")).collect::<Vec<_>>().join(", ")
                        ),
                        None,
                    ));
                }
            }
        }
    }
    // Without the build hooks, which modules load is unknown: the checks of
    // the loaded modules are not settled either way.
    if let Some(why) = hooks_unknown {
        for item in items[set_items..]
            .iter_mut()
            .filter(|i| matches!(i.code, G_RVH_LIMIT | G_SLOT | G_HOOK_UNUSED))
        {
            item.status = GapStatus::Unchecked;
            item.reason = format!(
                "{}; unchecked: the build hooks did not run, so the modules they keep from loading are unknown: {why}",
                item.reason
            );
        }
    }

    Ok(GapReport {
        schema_version: GAPS_SCHEMA_VERSION,
        device: resolved.device.clone(),
        branch: branch.to_string(),
        source: source_id.to_string(),
        items,
    })
}

#[derive(Debug, Clone)]
pub struct GapOptions {
    pub apply_check: bool,
    /// A local kernel tree of the source instead of the locked commit in
    /// the git objects of LUNAR_HOME.
    pub kernel_dir: Option<PathBuf>,
    pub vendor: VendorInput,
    /// The profile to merge as the profile layer (`--profile`). Without it,
    /// the only profile that names the device with the branch's source.
    pub profile: Option<String>,
}

/// The profile layer for `(device, branch)`: the profile `wanted` names,
/// which must name the device with the branch's source, or else the only
/// profile that does. Returns the profile (if any) and the note for
/// `G-PROFILE`.
pub fn profile_layer<'a>(
    project: &'a Project,
    device: &str,
    branch: &str,
    wanted: Option<&str>,
) -> Result<(Option<&'a Profile>, String)> {
    let source = project
        .devices
        .device(device)?
        .kernel
        .get(branch)
        .map(|data| data.source(branch).to_string())
        .unwrap_or_else(|| branch.to_string());
    let matches = |p: &Profile| p.device.as_deref() == Some(device) && p.source == source;
    if let Some(name) = wanted {
        let profile = project.profile(name)?;
        if !matches(profile) {
            return Err(ConfigError::new(format!(
                "profile {name} does not name device {device} with source {source} (it has device {}, source {})",
                profile.device.as_deref().unwrap_or("-"),
                profile.source
            ))
            .into());
        }
        return Ok((Some(profile), "chosen with --profile".to_string()));
    }
    let found: Vec<&Profile> = project.profiles.values().filter(|p| matches(p)).collect();
    Ok(match found.as_slice() {
        [profile] => (
            Some(*profile),
            "the only profile that names the device with this source".to_string(),
        ),
        [] => (
            None,
            format!("no profile in profiles/ names device {device} with source {source}"),
        ),
        several => (
            None,
            format!(
                "several profiles name device {device} with source {source} ({}); choose one with --profile",
                several
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
    })
}

/// Gathers the inputs for `(device, branch)` from the project and
/// LUNAR_HOME and runs the checks.
pub fn run(
    project: &Project,
    home: &Home,
    device: &str,
    branch: &str,
    options: &GapOptions,
) -> Result<GapReport> {
    let (profile, profile_note) =
        profile_layer(project, device, branch, options.profile.as_deref())?;
    let index = vendor::derivation_index(project, home, &options.vendor)?;
    // With a profile, its stock; without one, each stock file of the device
    // in turn, so every module set is checked with its own stock and OEM OS
    // version layers (see `merge_stock_reports`).
    let stocks = match profile {
        Some(profile) => vec![profile.stock.clone()],
        None => project.devices.stocks_to_merge(device, None)?,
    };
    let lock = Lock::load(&project.root)?;
    let tmp = home.tmp_dir()?;
    let several = stocks.len() > 1;
    let mut reports = Vec::new();
    for stock in stocks {
        let resolved = project
            .devices
            .resolve_for(
                device,
                branch,
                stock.as_deref(),
                profile,
                &|entry| project.read_config_file(entry),
                &|name| index.ids_of(name),
            )
            .map_err(|err| {
                if several {
                    for_stock(err, stock.as_deref())
                } else {
                    err
                }
            })?;
        let next = check_resolved(
            project,
            home,
            &resolved,
            &index,
            &lock,
            &tmp,
            options,
            profile,
            &profile_note,
        )?;
        reports.push((stock, next));
    }
    Ok(merge_stock_reports(reports))
}

/// One report from the reports of several per-stock merges. An item every
/// merge gives is listed once as it is; an item only some give names those
/// stock files at the end of its reason. The first merge's items keep their
/// order, and an item only a later merge gives goes after the last item of
/// its check.
fn merge_stock_reports(reports: Vec<(Option<String>, GapReport)>) -> GapReport {
    let mut reports = reports.into_iter().peekable();
    let (_, first) = reports
        .peek()
        .expect("stocks_to_merge gives at least one entry");
    let mut report = GapReport {
        items: Vec::new(),
        ..first.clone()
    };
    let mut in_first = Vec::new();
    for item in &first.items {
        if !in_first.contains(item) {
            in_first.push(item.clone());
        }
    }
    let lists = reports.map(|(stock, r)| (stock, r.items)).collect();
    for (mut item, stocks) in per_stock(lists) {
        let from_first = in_first.contains(&item);
        if let Some(stocks) = stocks {
            item.reason = format!("{} ({})", item.reason, stock_note(&stocks));
        }
        match report.items.iter().rposition(|i| i.code == item.code) {
            Some(last) if !from_first => report.items.insert(last + 1, item),
            _ => report.items.push(item),
        }
    }
    report
}

/// The checks for one merge of the device layers.
#[expect(clippy::too_many_arguments, reason = "the inputs of one gaps run")]
fn check_resolved(
    project: &Project,
    home: &Home,
    resolved: &ResolvedDevice,
    index: &VendorIndex,
    lock: &Lock,
    tmp: &Path,
    options: &GapOptions,
    profile: Option<&Profile>,
    profile_note: &str,
) -> Result<GapReport> {
    let source = project.sources.get(&resolved.source);
    let source_locked = lock.sources.iter().any(|s| s.id == resolved.source);
    let tree = match (&options.kernel_dir, source) {
        (Some(dir), _) => Tree::Dir(dir.clone()),
        (None, None) => Tree::Missing(format!("source {} does not exist", resolved.source)),
        (None, Some(source)) => match vendor::locked_tree(project, home, &source.id)? {
            Ok(locked) => Tree::Commit {
                repo: locked.repo,
                commit: locked.commit,
                kernel_dir: source.layout.kernel_dir.clone(),
            },
            Err(reason) => Tree::Missing(format!("{reason} (or pass --kernel-dir)")),
        },
    };
    let mut sets = Vec::new();
    for name in &resolved.module_sets {
        let dir = moduleset::module_set_dir(home, name)?;
        let state = if dir.join(moduleset::META_FILE).is_file() {
            match verify::read_set(home, name) {
                Ok(set) => SetState::Loaded(Box::new(set)),
                Err(err) => SetState::Missing(format!("cannot read module set {name}: {err:#}")),
            }
        } else {
            SetState::Missing(format!(
                "module set {name} is not unpacked in {} (see `lunar modules import`)",
                dir.display()
            ))
        };
        sets.push((name.clone(), state));
    }
    let expected = expectations(project, home, resolved, index, profile)?;
    check(&GapInputs {
        resolved,
        source,
        source_locked,
        index,
        tree: &tree,
        apply_check: options.apply_check,
        sets: &sets,
        tmp,
        profile,
        profile_note,
        expected: &expected,
    })
}

/// What the build hooks expect of a build of the merged device layers
/// (and the profile layer, with a profile): the plan and configure hooks
/// run on the merged features and keys; the options they set are not
/// applied. A hook that cannot run (no bubblewrap, a plugin not fetched or
/// not locked) or that fails gives the reason instead, which leaves the
/// checks of the loaded modules unchecked.
fn expectations(
    project: &Project,
    home: &Home,
    resolved: &ResolvedDevice,
    index: &VendorIndex,
    profile: Option<&Profile>,
) -> Result<Result<hook::Expectations, String>> {
    let keys = match profile {
        Some(profile) => {
            let (checked, _, _) =
                crate::build::build_profile(project, &profile.name, &mut || Ok(index.clone()))?;
            checked.checked_keys()?.clone()
        }
        None => {
            let device = project.devices.device(&resolved.device)?;
            let layers = project.devices.layer_keys(device);
            if layers.is_empty() {
                crate::plugin::keys::CheckedKeys::default()
            } else {
                let registry = crate::plugin::keys::Registry::for_build(project, index)?;
                crate::plugin::keys::check_layers(&layers, &registry)?
            }
        }
    };
    // The merged features, then those the keys select, as the build
    // starts its plan.
    let mut merged: Vec<(String, crate::config::FeatureMode)> = resolved
        .features
        .iter()
        .map(|f| (f.name.clone(), f.mode))
        .collect();
    for id in &keys.selects {
        if !merged.iter().any(|(name, _)| name == id) {
            merged.push((id.clone(), crate::config::FeatureMode::Builtin));
        }
    }
    let mut features: Vec<lunar_plugin_api::HookFeature> = Vec::new();
    for (name, mode) in &merged {
        let Some(indexed) = index.features.get(name) else {
            continue;
        };
        let info = feature_info(index, indexed);
        // The declared options with the enable defaults of the
        // feature's manifest, as the build reads them.
        let options = crate::build::manifest::parse(
            indexed,
            crate::build::manifest::vendor_in(index, name),
            &mut Vec::new(),
        )?
        .options
        .as_ref()
        .map(hook::hook_options)
        .unwrap_or_default();
        features.push(hook::hook_feature(
            index,
            name,
            *mode,
            &info.replaces,
            Some(options),
        ));
    }
    // The plan hooks see the device's module sets and the module groups
    // that lunar builds, as in the build.
    let groups = crate::build::embed::ModuleGroups::of(Some(resolved));
    let hook_groups = groups.hook_groups(index);
    let input = hook::HookInput {
        stage: lunar_plugin_api::Stage::Plan,
        profile: profile.map(|p| p.name.as_str()),
        branch: &resolved.branch,
        device: Some(&resolved.device),
        keys: &keys,
        features: &features,
        sets: &groups.sets,
        groups: &hook_groups,
    };
    let mut hooks = hook::BuildHooks::of_project(project, home);
    Ok(hook::expectations(&mut hooks, index, &input).map_err(|err| format!("{err:#}")))
}

#[cfg(test)]
mod tests {
    const BLOCKLIST: &str = "core/blocklist";
    use super::*;
    use crate::config::device::Devices;
    use crate::device::modules::{ModuleLists, parse_load};
    use crate::device::moduleset::ModuleSetMeta;
    use crate::device::verify::{LoadedModule, LoadedPartition};
    use crate::kmi::modcheck::{self, synth};

    #[test]
    fn per_stock_reports_merge_into_one() {
        let item = |code: &'static str, subject: &str, status: GapStatus| GapItem {
            code,
            subject: subject.to_string(),
            status,
            reason: "r".to_string(),
            layer: None,
        };
        let report = |items: Vec<GapItem>| GapReport {
            schema_version: 1,
            device: "d".to_string(),
            branch: "b".to_string(),
            source: "s".to_string(),
            items,
        };
        let shared = item(G_PROFILE, "profile", GapStatus::Ok);
        let merged = merge_stock_reports(vec![
            (
                Some("A".to_string()),
                report(vec![
                    shared.clone(),
                    item(G_FEATURE, "f", GapStatus::Ok),
                    item(G_MODSET, "d-A", GapStatus::Unchecked),
                ]),
            ),
            (
                Some("B".to_string()),
                report(vec![
                    shared.clone(),
                    item(G_FEATURE, "f", GapStatus::Gap),
                    item(G_MODSET, "d-B", GapStatus::Unchecked),
                ]),
            ),
        ]);
        let found: Vec<(&str, &str, GapStatus, &str)> = merged
            .items
            .iter()
            .map(|i| (i.code, i.subject.as_str(), i.status, i.reason.as_str()))
            .collect();
        // The shared item once, as it is; the others name their stock, and
        // the second merge's items join their check.
        assert_eq!(
            found,
            [
                (G_PROFILE, "profile", GapStatus::Ok, "r"),
                (G_FEATURE, "f", GapStatus::Ok, "r (stock A)"),
                (G_FEATURE, "f", GapStatus::Gap, "r (stock B)"),
                (G_MODSET, "d-A", GapStatus::Unchecked, "r (stock A)"),
                (G_MODSET, "d-B", GapStatus::Unchecked, "r (stock B)"),
            ]
        );
        // One stock: the report as it is.
        let one = merge_stock_reports(vec![(None, report(vec![shared.clone(), shared]))]);
        assert_eq!(one.items.len(), 1);
    }

    fn dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/gaps-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    const HEADER: &str = "DECLARE_HOOK(android_vh_declared, TP_PROTO(int x));\n\
DECLARE_RESTRICTED_HOOK(android_rvh_shared, TP_PROTO(int x), TP_ARGS(x), 1);\n";

    const PATCH: &str = concat!(
        "--- a/include/trace/hooks/x.h\n",
        "+++ b/include/trace/hooks/x.h\n",
        "@@ -1,2 +1,3 @@\n",
        " DECLARE_HOOK(android_vh_declared, TP_PROTO(int x));\n",
        " DECLARE_RESTRICTED_HOOK(android_rvh_shared, TP_PROTO(int x), TP_ARGS(x), 1);\n",
        "+DECLARE_HOOK(android_vh_from_patch, TP_PROTO(int x));\n",
    );

    /// What the module blocklist plugin answers for `resolved` with
    /// `[modules] block = block`: it selects the blocklist feature when a
    /// builtin feature replaces stock modules or a module is blocked.
    fn blocklist_plugin(
        index: &VendorIndex,
        resolved: &ResolvedDevice,
        block: &[&str],
    ) -> Result<hook::Expectations, String> {
        let replaces = resolved.features.iter().any(|f| {
            f.mode == crate::config::FeatureMode::Builtin
                && index.features.get(&f.name).is_some_and(|indexed| {
                    let info = feature_info(index, indexed);
                    info.builtin && !info.replaces.is_empty()
                })
        });
        let mut expected = hook::Expectations::default();
        if replaces || !block.is_empty() {
            expected.select.push(BLOCKLIST.to_string());
        }
        expected.not_loaded.names = block.iter().map(|b| b.to_string()).collect();
        Ok(expected)
    }

    fn vendor(root: &Path) -> VendorIndex {
        let v = root.join("vendor");
        v2(&v, BLOCKLIST, "");
        write(
            &v.join(BLOCKLIST).join("config.toml"),
            "[names]\ntype = \"string\"\n",
        );
        write(
            &v.join("feat_a/manifest.toml"),
            "name = \"feat_a\"\nlicense = { spdx = \"GPL-2.0-only\" }\n\
             [origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"android14-6.1\"]\n\
             [stock]\nreplaces = [\"zram\"]\n[preset]\nenable = true\nKERNEL_SYM = \"y\"\nMISSING_SYM = \"y\"\n\
",
        );
        write(&v.join("feat_a/config.toml"), "[enable]\n");
        write(&v.join("feat_a/patches/android14-6.1/0001.patch"), PATCH);
        write(
            &v.join("feat_a/a.c"),
            "static int init(void)\n{\n\tregister_trace_android_rvh_shared(probe, NULL);\n\
             \tregister_trace_android_vh_declared(probe, NULL);\n\
             \t/* register_trace_android_vh_commented(probe, NULL); */\n\
             \treturn register_trace_android_vh_from_patch(probe, NULL);\n}\n",
        );
        write(
            &v.join("feat_b/manifest.toml"),
            "name = \"feat_b\"\nlicense = { spdx = \"GPL-2.0-only\" }\n\
             [origin]\nkind = \"original\"\n",
        );
        write(&v.join("feat_b/config.toml"), "");
        write(&v.join("feat_b/patches/android15-6.6/0001.patch"), PATCH);
        write(
            &v.join("core/slots/manifest.toml"),
            "name = \"Slots\"\nlicense = { spdx = \"GPL-2.0-only\" }\n\
             [origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n\
             [preset]\nKERNEL_SYM = \"y\"\nNOPE_SYM = \"y\"\n\
             [kmi]\nslots = [\"mem_cgroup.android_oem_data1[0]\"]\n",
        );
        write(&v.join("core/slots/config.toml"), "");
        write(&v.join("core/slots/build.toml"), "");
        write(
            &v.join("core/slots/slots.c"),
            "void f(void) { register_trace_android_rvh_dup(a, NULL); register_trace_android_rvh_dup(b, NULL); }\n",
        );
        VendorIndex::from_dir(&v).unwrap()
    }

    fn kernel(root: &Path) -> PathBuf {
        let k = root.join("kernel");
        write(&k.join("Kconfig"), "config KERNEL_SYM\n\tbool\n");
        write(&k.join("include/trace/hooks/x.h"), HEADER);
        k
    }

    fn resolved(index: &VendorIndex, slots: &str) -> ResolvedDevice {
        let devices = Devices {
            socs: [("s".to_string(), toml::from_str("").unwrap())].into(),
            oems: [("o".to_string(), toml::from_str("").unwrap())].into(),
            devices: [(
                "d".to_string(),
                toml::from_str(&format!(
                    "soc = \"s\"\noem = \"o\"\n[kernel.\"android14-6.1\"]\nstatus = \"bringup\"\n\
                     features = [\"feat_a\", \"feat_b\", \"core/slots\", \"gone\"]\n\
                     [kernel.\"android14-6.1\".vendor_slots]\n{slots}"
                ))
                .unwrap(),
            )]
            .into(),
            ..Default::default()
        };
        devices
            .resolve("d", "android14-6.1", None, &|_| None, &|n| index.ids_of(n))
            .unwrap()
    }

    fn module(partition: &str, file: &str, undefined: Vec<&'static str>) -> LoadedModule {
        let name = file.trim_end_matches(".ko");
        let spec = synth::Synthetic {
            undefined,
            modinfo: vec![
                Box::leak(format!("name={name}").into_boxed_str()),
                "depends=",
            ],
            ..synth::Synthetic::default()
        };
        LoadedModule {
            partition: partition.to_string(),
            file: file.to_string(),
            name: modules::module_name(name),
            info: modcheck::parse_module(&synth::build(&spec)).unwrap(),
        }
    }

    fn set(kmi: &str) -> LoadedSet {
        let meta = ModuleSetMeta::from_toml(&format!(
            "name = \"set\"\nflavor = \"gki\"\nkmi = \"{kmi}\"\nextracted_at = \"x\"\ntool_version = \"0\"\nsources = []\npartitions = {{}}\n"
        ))
        .unwrap();
        let rvh = "__tracepoint_android_rvh_shared";
        LoadedSet {
            meta,
            partitions: vec![LoadedPartition {
                name: "vendor_dlkm".to_string(),
                modules: vec![
                    module(
                        "vendor_dlkm",
                        "m1.ko",
                        vec![rvh, "__tracepoint_android_vh_vendor_only"],
                    ),
                    module("vendor_dlkm", "m2.ko", vec![rvh]),
                    module("vendor_dlkm", "m3.ko", vec![rvh]),
                    module("vendor_dlkm", "zram.ko", vec![rvh]),
                ],
                lists: ModuleLists {
                    load: parse_load("m1.ko\nm2.ko\nzram.ko\n"),
                    ..ModuleLists::default()
                },
            }],
        }
    }

    fn source() -> Source {
        let text = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../templates/project/sources/android14-6.1.toml"),
        )
        .unwrap();
        toml::from_str(&text).unwrap()
    }

    fn find<'a>(report: &'a GapReport, code: &str, subject: &str) -> &'a GapItem {
        report
            .items
            .iter()
            .find(|i| i.code == code && i.subject == subject)
            .unwrap_or_else(|| panic!("no {code} {subject}: {:#?}", report.items))
    }

    #[test]
    fn the_features_and_modules_of_the_build_hooks_are_checked_or_left_unchecked() {
        let root = dir("hook-expectations");
        vendor(&root);
        let v = root.join("vendor");
        fs::create_dir_all(v.join("x")).unwrap();
        fs::rename(v.join(BLOCKLIST), v.join("x/bl")).unwrap();
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android14-6.1:11"))),
        )];
        let run = |index: &VendorIndex, expected: &Result<hook::Expectations, String>| {
            check(&GapInputs {
                resolved: &resolved(index, ""),
                source: Some(&source),
                source_locked: true,
                index,
                tree: &Tree::Missing("no tree".to_string()),
                apply_check: false,
                sets: &sets,
                tmp: &root,
                profile: None,
                profile_note: "none",
                expected,
            })
            .unwrap()
        };
        let index = VendorIndex::from_dir(&v).unwrap();
        // A feature a plan hook selects is checked like a listed one.
        let selected = Ok(hook::Expectations {
            select: vec!["x/bl".to_string(), "not/there".to_string()],
            ..hook::Expectations::default()
        });
        let report = run(&index, &selected);
        assert_eq!(find(&report, G_PATCH, "x/bl").status, GapStatus::Ok);
        assert!(!report.items.iter().any(|i| i.subject == "not/there"));
        // Without the hooks, the checks of the loaded modules are open.
        let report = run(&index, &Err("bubblewrap is missing".to_string()));
        let limit = find(&report, G_RVH_LIMIT, "android_rvh_shared (set)");
        assert_eq!(limit.status, GapStatus::Unchecked);
        assert!(
            limit.reason.contains("the build hooks did not run")
                && limit.reason.contains("bubblewrap is missing"),
            "{}",
            limit.reason
        );
        assert!(!report.items.iter().any(|i| i.subject == "x/bl"));
    }

    #[test]
    fn every_check_reports_on_a_synthetic_tree_and_module_set() {
        let root = dir("full");
        let index = vendor(&root);
        let tree = Tree::Dir(kernel(&root));
        let resolved = resolved(
            &index,
            "m1 = [\"mem_cgroup.android_oem_data1[0]\"]\nm3 = [\"x.y[1]\"]\n",
        );
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android14-6.1:11"))),
        )];
        let report = check(&GapInputs {
            resolved: &resolved,
            source: Some(&source),
            source_locked: true,
            index: &index,
            tree: &tree,
            apply_check: true,
            sets: &sets,
            tmp: &root,
            profile: None,
            profile_note: "none",
            expected: &blocklist_plugin(&index, &resolved, &[]),
        })
        .unwrap();
        use GapStatus::*;
        let status = |code: &str, subject: &str| find(&report, code, subject).status;
        assert_eq!(status(G_SOURCE, "android14-6.1"), Ok);
        assert_eq!(status(G_FEATURE, "feat_a"), Ok);
        assert_eq!(status(G_FEATURE, "feat_b"), Gap);
        assert_eq!(status(G_FEATURE, "gone"), Gap);
        assert_eq!(
            find(&report, G_FEATURE, "feat_a").layer.as_deref(),
            Some("device")
        );
        assert_eq!(status(G_PATCH, "feat_a"), Ok);
        assert_eq!(status(G_PATCH, "feat_b"), Gap);
        assert_eq!(status(G_PATCH, "core/slots"), Ok);
        assert_eq!(status(G_APPLY, "feat_a"), Ok, "{:#?}", report.items);
        assert_eq!(status(G_APPLY, "feat_b"), Ok);
        // G-SYMBOL: [preset] kernel symbols through the manifest checker.
        let a = find(&report, G_SYMBOL, "feat_a");
        assert_eq!(a.status, Gap);
        assert!(
            a.reason.ends_with(": MISSING_SYM ([preset])"),
            "{}",
            a.reason
        );
        let slots = find(&report, G_SYMBOL, "core/slots");
        assert_eq!(slots.status, Gap);
        assert!(
            slots.reason.ends_with(": NOPE_SYM ([preset])"),
            "{}",
            slots.reason
        );
        // G-HOOK: from_patch is declared by feat_a's own patch; dup is not
        // declared anywhere; the commented registration does not count.
        assert_eq!(status(G_HOOK, "feat_a"), Ok);
        let hook = find(&report, G_HOOK, "core/slots");
        assert_eq!(hook.status, Gap);
        assert!(hook.reason.contains("android_rvh_dup"), "{}", hook.reason);
        assert_eq!(status(G_KMI_SLOT, "selection"), Ok);
        assert_eq!(status(G_MODSET, "set"), Ok);
        assert_eq!(status(G_REPLACE, "feat_a replaces zram"), Ok);
        // shared: feat_a once, m1 and m2 (zram is replaced, m3 is not in
        // modules.load) = 3.
        let limit = find(&report, G_RVH_LIMIT, "android_rvh_shared (set)");
        assert_eq!(limit.status, Gap);
        assert!(
            limit
                .reason
                .starts_with("3 registration(s), at most 2: feat_a x1, m1.ko, m2.ko"),
            "{}",
            limit.reason
        );
        assert!(limit.reason.contains("disassembly not done"));
        assert_eq!(status(G_RVH_LIMIT, "android_rvh_dup (set)"), Ok);
        let dup = find(&report, G_RVH_DUP, "android_rvh_dup");
        assert_eq!(dup.status, Ok);
        assert!(
            dup.reason
                .starts_with("warning: core/slots registers it 2 times")
        );
        assert_eq!(status(G_RVH_DATA, "modules"), Unchecked);
        // m1 loads and uses the slot core/slots claims; m3 does not load.
        let slot = find(&report, G_SLOT, "mem_cgroup.android_oem_data1[0] (set)");
        assert_eq!(slot.status, Gap);
        assert_eq!(slot.layer.as_deref(), Some("device"));
        assert_eq!(report.count(Gap), 8, "{:#?}", report.items);
        let unused = find(&report, G_HOOK_UNUSED, "android_vh_vendor_only (set)");
        assert!(unused.reason.starts_with("note: used by m1.ko"));
        assert_eq!(report.exit_code(false), EXIT_CONFIG);
        let json = serde_json::to_value(&report).unwrap();
        let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["schema_version", "device", "branch", "source", "items"]
        );
        let item = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["code"] == G_FEATURE && i["subject"] == "feat_a")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(
            item.keys().collect::<Vec<_>>(),
            ["code", "subject", "status", "reason", "layer"]
        );
    }

    #[test]
    fn missing_inputs_are_unchecked_and_strict_fails_on_them() {
        let root = dir("missing");
        let index = vendor(&root);
        let tree = Tree::Missing("no tree".to_string());
        let mut resolved = resolved(&index, "");
        resolved.features.retain(|f| f.name == "feat_a");
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Missing("not unpacked".to_string()),
        )];
        let report = check(&GapInputs {
            resolved: &resolved,
            source: Some(&source),
            source_locked: true,
            index: &index,
            tree: &tree,
            apply_check: false,
            sets: &sets,
            tmp: &root,
            profile: None,
            profile_note: "none",
            expected: &blocklist_plugin(&index, &resolved, &[]),
        })
        .unwrap();
        assert_eq!(report.count(GapStatus::Gap), 0, "{:#?}", report.items);
        for (code, subject) in [
            (G_APPLY, "patches"),
            (G_SYMBOL, "feat_a"),
            (G_HOOK, "feat_a"),
            (G_MODSET, "set"),
            (G_REPLACE, "feat_a replaces zram"),
            (G_RVH_LIMIT, "modules"),
            (G_SLOT, "modules"),
            (G_HOOK_UNUSED, "modules"),
        ] {
            assert_eq!(
                find(&report, code, subject).status,
                GapStatus::Unchecked,
                "{code}"
            );
        }
        assert_eq!(report.exit_code(false), EXIT_OK);
        assert_eq!(report.exit_code(true), EXIT_CONFIG);

        let wrong = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android16-6.12:6"))),
        )];
        let report = check(&GapInputs {
            resolved: &resolved,
            source: Some(&source),
            source_locked: false,
            index: &index,
            tree: &tree,
            apply_check: false,
            sets: &wrong,
            tmp: &root,
            profile: None,
            profile_note: "none",
            expected: &blocklist_plugin(&index, &resolved, &[]),
        })
        .unwrap();
        assert_eq!(find(&report, G_MODSET, "set").status, GapStatus::Gap);
        assert_eq!(
            find(&report, G_SOURCE, "android14-6.1").status,
            GapStatus::Gap
        );
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn v2(dir: &Path, id: &str, extra: &str) {
        write(
            &dir.join(id).join("manifest.toml"),
            &format!(
                "name = \"N\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}\n\
                 [origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n"
            ),
        );
        write(&dir.join(id).join("config.toml"), "");
        write(&dir.join(id).join("build.toml"), "");
    }

    fn device_with(oem_features: &str, device_features: &str) -> Devices {
        Devices {
            socs: [("s".to_string(), toml::from_str("").unwrap())].into(),
            oems: [(
                "o".to_string(),
                toml::from_str(&format!(
                    "[kernel.\"android14-6.1\"]\nfeatures = {oem_features}\n"
                ))
                .unwrap(),
            )]
            .into(),
            devices: [(
                "d".to_string(),
                toml::from_str(&format!(
                    "soc = \"s\"\noem = \"o\"\n[kernel.\"android14-6.1\"]\nstatus = \"bringup\"\n\
                     features = {device_features}\n"
                ))
                .unwrap(),
            )]
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_merged_list_and_the_profile_layer_drive_the_checks() {
        let root = dir("profile-layer");
        vendor(&root);
        let v = root.join("vendor");
        v2(&v, "fs/aliased", "aliases = [\"old_fs\"]");
        v2(&v, BLOCKLIST, "");
        write(
            &v.join("core/blocklist/config.toml"),
            "[names]\ntype = \"string\"\n",
        );
        // A feature that installs the declaration of the hook it uses.
        v2(
            &v,
            "hooked",
            "[integrate.headers]\n\"include/trace/hooks/mine.h\" = \"hdr/mine.h\"\n",
        );
        write(
            &v.join("hooked/hdr/mine.h"),
            "DECLARE_HOOK(android_vh_mine, TP_PROTO(int x));\n",
        );
        write(
            &v.join("hooked/hooked.c"),
            "int f(void) { return register_trace_android_vh_mine(probe, NULL); }\n",
        );
        let index = VendorIndex::from_dir(&v).unwrap();
        let tree = Tree::Dir(kernel(&root));
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android14-6.1:11"))),
        )];
        // The OEM lists the ID, the device its alias: one feature.
        let devices = device_with("[\"fs/aliased\"]", "[\"old_fs\", \"hooked\"]");
        let profile = crate::config::extends::parse(
            "name = \"p\"\ndevice = \"d\"\nsource = \"android14-6.1\"\n[modules]\nblock = [\"m2\"]\n",
        )
        .unwrap();
        let resolved = devices
            .resolve("d", "android14-6.1", Some(&profile), &|_| None, &|n| {
                index.ids_of(n)
            })
            .unwrap();
        let run = |profile: Option<&Profile>| {
            check(&GapInputs {
                resolved: &resolved,
                source: Some(&source),
                source_locked: true,
                index: &index,
                tree: &tree,
                apply_check: false,
                sets: &sets,
                tmp: &root,
                profile,
                profile_note: "test",
                expected: &blocklist_plugin(
                    &index,
                    &resolved,
                    if profile.is_some() { &["m2"] } else { &[] },
                ),
            })
            .unwrap()
        };
        let with = run(Some(&profile));
        let features: Vec<&GapItem> = with
            .items
            .iter()
            .filter(|i| i.code == G_FEATURE && i.subject != "merge")
            .collect();
        assert_eq!(features.len(), 2, "{features:#?}");
        assert_eq!(features[0].subject, "fs/aliased");
        assert_eq!(features[0].layer.as_deref(), Some("oem"));
        assert!(
            with.items.iter().any(|i| i.code == G_FEATURE
                && i.subject == "merge"
                && i.reason.starts_with(
                    "warning: boards/device/d/device.toml: feature name old_fs is an alias"
                )),
            "{:#?}",
            with.items
        );
        let note = find(&with, G_PROFILE, "p");
        assert_eq!(note.status, GapStatus::Ok);
        assert_eq!(note.layer.as_deref(), Some("profile"));
        // The installed header declares the hook the feature uses.
        assert_eq!(
            find(&with, G_HOOK, "hooked").status,
            GapStatus::Ok,
            "{:#?}",
            with.items
        );
        // The profile's [modules] block keeps m2 from loading (m1 and zram
        // remain) and makes the build add the blocklist feature.
        assert_eq!(
            find(&with, G_RVH_LIMIT, "android_rvh_shared (set)").status,
            GapStatus::Ok
        );
        assert_eq!(find(&with, G_PATCH, BLOCKLIST).status, GapStatus::Ok);

        let without = run(None);
        let note = find(&without, G_PROFILE, "profile");
        assert!(
            note.reason
                .starts_with("note: test; the board layers are checked once per stock file")
        );
        assert_eq!(
            find(&without, G_RVH_LIMIT, "android_rvh_shared (set)").status,
            GapStatus::Gap
        );
        assert!(
            !without
                .items
                .iter()
                .any(|i| i.code == G_PATCH && i.subject == BLOCKLIST)
        );
    }

    #[test]
    fn a_bound_feature_that_a_later_layer_excludes_is_still_a_gap() {
        let root = dir("plugin-direct-excluded");
        vendor(&root);
        let v = root.join("vendor");
        v2(&v, "core/bound", "plugin = \"kp\"");
        let index = VendorIndex::from_dir(&v).unwrap();
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android14-6.1:11"))),
        )];
        // The OEM layer names core/bound; the device layer excludes it.
        let devices = device_with(
            "[\"core/bound\"]",
            "[\"feat_a\"]\nexclude = [\"core/bound\"]",
        );
        let profile = crate::config::extends::parse(
            "name = \"p\"\ndevice = \"d\"\nsource = \"android14-6.1\"\n",
        )
        .unwrap();
        for (with, subject) in [(Some(&profile), "profile p"), (None, "device d")] {
            let resolved = devices
                .resolve("d", "android14-6.1", with, &|_| None, &|n| index.ids_of(n))
                .unwrap();
            assert!(resolved.features.iter().all(|f| f.name != "core/bound"));
            let report = check(&GapInputs {
                resolved: &resolved,
                source: Some(&source),
                source_locked: true,
                index: &index,
                tree: &Tree::Missing("no tree".to_string()),
                apply_check: false,
                sets: &sets,
                tmp: &root,
                profile: with,
                profile_note: "test",
                expected: &Ok(hook::Expectations::default()),
            })
            .unwrap();
            let bound = find(&report, G_FEATURE, "core/bound");
            assert_eq!(bound.status, GapStatus::Gap, "{subject}: {bound:?}");
            assert_eq!(bound.layer.as_deref(), Some("oem"), "{subject}");
            assert!(
                bound
                    .reason
                    .starts_with("E-PLUGIN-DIRECT error boards/oem/o/oem.toml")
                    && bound.reason.contains(&format!(
                        "{subject} names feature core/bound, which names plugin kp"
                    )),
                "{subject}: {}",
                bound.reason
            );
        }
    }

    #[test]
    fn a_board_layer_that_names_a_bound_feature_is_a_gap() {
        let root = dir("plugin-direct");
        vendor(&root);
        let v = root.join("vendor");
        v2(&v, "core/bound", "plugin = \"kp\"");
        let index = VendorIndex::from_dir(&v).unwrap();
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android14-6.1:11"))),
        )];
        let devices = device_with("[]", "[\"core/bound\", \"feat_a\"]");
        let profile = crate::config::extends::parse(
            "name = \"p\"\ndevice = \"d\"\nsource = \"android14-6.1\"\n",
        )
        .unwrap();
        for (with, subject) in [(Some(&profile), "profile p"), (None, "device d")] {
            let resolved = devices
                .resolve("d", "android14-6.1", with, &|_| None, &|n| index.ids_of(n))
                .unwrap();
            let report = check(&GapInputs {
                resolved: &resolved,
                source: Some(&source),
                source_locked: true,
                index: &index,
                tree: &Tree::Missing("no tree".to_string()),
                apply_check: false,
                sets: &sets,
                tmp: &root,
                profile: with,
                profile_note: "test",
                expected: &Ok(hook::Expectations::default()),
            })
            .unwrap();
            let bound = find(&report, G_FEATURE, "core/bound");
            assert_eq!(bound.status, GapStatus::Gap, "{subject}: {bound:?}");
            assert_eq!(bound.layer.as_deref(), Some("device"), "{subject}");
            assert!(
                bound.reason.starts_with("E-PLUGIN-DIRECT error boards/device/d/device.toml")
                    && bound.reason.contains(&format!(
                        "{subject} names feature core/bound, which names plugin kp: remove the line; plugin kp selects it"
                    )),
                "{subject}: {}",
                bound.reason
            );
            // It is not checked as a selected feature.
            assert!(
                !report
                    .items
                    .iter()
                    .any(|i| i.code == G_PATCH && i.subject == "core/bound"),
                "{subject}"
            );
            assert_eq!(find(&report, G_FEATURE, "feat_a").status, GapStatus::Ok);
        }
    }

    fn copy_tree(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    /// The hook probe: each stage answers a warning that lists the IDs of
    /// its context's `features` and `targets`; plan selects the targets
    /// not among the features.
    const PROBE: &str = r#"#!/usr/bin/env python3
import json, os
with open(os.environ["LUNAR_PLUGIN_CONTEXT"]) as f:
    context = json.load(f)
ids = sorted(f["id"] for f in context["features"])
targets = context.get("targets", [])
result = {"schema_version": 2}
if context["stage"] == "plan":
    result["select"] = [t for t in targets if t not in ids]
result["warnings"] = ["%s features=%s targets=%s" % (context["stage"], ",".join(ids), ",".join(targets))]
with open(os.path.join(os.environ["LUNAR_PLUGIN_OUT"], "result.json"), "w") as f:
    json.dump(result, f)
"#;

    /// A project with the device kd (android14-6.1, feature core/plain,
    /// stock s1; `soc_extra` goes into its SoC layer) and the profile kp of
    /// it (`profile_extra` in it), and its vendor working tree: core/k names
    /// kp, a plugin with only configure whose key kp.on selects core/k;
    /// core/q names pq, whose plan hook selects it. Both run [`PROBE`].
    fn hook_project(root: &Path, soc_extra: &str, profile_extra: &str) -> PathBuf {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project");
        let project = root.join("project");
        for file in ["lunar.toml", "toolchains.toml", "lunar.lock", "trust.toml"] {
            write(
                &project.join(file),
                &fs::read_to_string(fixture.join(file)).unwrap(),
            );
        }
        copy_tree(&fixture.join("sources"), &project.join("sources"));
        write(&project.join("boards/soc/v/k.toml"), soc_extra);
        write(&project.join("boards/oem/k/oem.toml"), "");
        write(&project.join("boards/oem/k/os/os1.toml"), "");
        write(
            &project.join("boards/device/kd/stock/s1.toml"),
            "os = \"os1\"\n",
        );
        write(
            &project.join("boards/device/kd/device.toml"),
            "soc = \"v/k\"\noem = \"k\"\n[kernel.\"android14-6.1\"]\nstatus = \"bringup\"\nfeatures = [\"core/plain\"]\n",
        );
        write(
            &project.join("profiles/kp.toml"),
            &format!(
                "name = \"kp\"\ndevice = \"kd\"\nstock = \"s1\"\nsource = \"android14-6.1\"\n{profile_extra}"
            ),
        );
        let v = root.join("vendor");
        write(
            &v.join("vendor.toml"),
            "schema = 1\nid = \"lunar\"\nname = \"lunar\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nplugins = [\"plugins/kp\", \"plugins/pq\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
        );
        v2(&v, "core/plain", "");
        v2(&v, "core/k", "plugin = \"kp\"");
        v2(&v, "core/q", "plugin = \"pq\"");
        let plugin = |name: &str, hooks: &str, keys: &str| {
            let dir = v.join("plugins").join(name);
            write(
                &dir.join("plugin.toml"),
                &format!(
                    "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\nhooks = {hooks}\npermission = \"sandbox\"\n{keys}\n[entry]\nexec = [\"probe.py\"]\n"
                ),
            );
            write(&dir.join("probe.py"), PROBE);
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(dir.join("probe.py"), fs::Permissions::from_mode(0o755)).unwrap();
        };
        plugin(
            "kp",
            "[\"configure\"]",
            "table = \"kp\"\n\n[keys]\n\"kp.on\" = { type = \"bool\", description = \"Selects core/k.\", selects = [\"core/k\"], layers = [\"profile\", \"soc\"], since = \"1.0.0\" }\n",
        );
        plugin("pq", "[\"plan\", \"configure\"]", "");
        project
    }

    #[test]
    fn the_gaps_hooks_start_from_the_key_selections_and_configure_sees_the_plan_selections() {
        if crate::plugin::hook::testing::bwrap("the_gaps_hooks_start_from_the_key_selections")
            .is_none()
        {
            return;
        }
        // The key on in the SoC layer (no profile), or in the profile.
        for (soc_extra, profile_extra, with_profile) in [
            ("[kp]\non = true\n", "", false),
            ("", "[kp]\non = true\n", true),
        ] {
            let root = dir(&format!("gaps-hooks-{with_profile}"));
            let project = Project::load(&hook_project(&root, soc_extra, profile_extra)).unwrap();
            let home = Home::new(root.join("home"));
            home.ensure().unwrap();
            let index =
                vendor::index(&project, &home, &VendorInput::dir(root.join("vendor"))).unwrap();
            let profile = with_profile.then(|| project.profile("kp").unwrap());
            let resolved = project
                .devices
                .resolve_for(
                    "kd",
                    "android14-6.1",
                    Some("s1"),
                    profile,
                    &|entry| project.read_config_file(entry),
                    &|name| index.ids_of(name),
                )
                .unwrap();
            let found = expectations(&project, &home, &resolved, &index, profile)
                .unwrap()
                .unwrap_or_else(|why| panic!("profile {with_profile}: {why}"));
            assert_eq!(found.select, ["core/q"], "profile {with_profile}");
            let line = |plugin: &str, stage: &str| {
                found
                    .warnings
                    .iter()
                    .find(|w| {
                        w.starts_with(&format!("plugin {plugin} "))
                            && w.contains(&format!(": {stage} "))
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "profile {with_profile}: no {stage} line of {plugin}: {:?}",
                            found.warnings
                        )
                    })
                    .clone()
            };
            // The plan starts from the features the key selects.
            assert!(
                line("pq", "plan").ends_with(": plan features=core/k,core/plain targets=core/q"),
                "profile {with_profile}: {:?}",
                found.warnings
            );
            // The configure hooks see what the plan selected; kp, with
            // only configure, gets the feature its key selects.
            assert!(
                line("kp", "configure")
                    .ends_with(": configure features=core/k,core/plain,core/q targets=core/k"),
                "profile {with_profile}: {:?}",
                found.warnings
            );
            assert!(
                line("pq", "configure")
                    .ends_with(": configure features=core/k,core/plain,core/q targets=core/q"),
                "profile {with_profile}: {:?}",
                found.warnings
            );
        }
    }

    #[test]
    fn a_feature_switched_to_module_replaces_nothing() {
        let root = dir("module-mode");
        vendor(&root);
        let v = root.join("vendor");
        v2(&v, BLOCKLIST, "");
        write(
            &v.join("core/blocklist/config.toml"),
            "[names]\ntype = \"string\"\n",
        );
        write(
            &v.join("repl/manifest.toml"),
            "name = \"repl\"\nlicense = { spdx = \"GPL-2.0-only\" }\n\
             [origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\n\
             branches = [\"*\"]\n[stock]\nreplaces = [\"m2\"]\n",
        );
        write(&v.join("repl/config.toml"), "");
        let index = VendorIndex::from_dir(&v).unwrap();
        let tree = Tree::Dir(kernel(&root));
        let source = source();
        let sets = vec![(
            "set".to_string(),
            SetState::Loaded(Box::new(set("android14-6.1:11"))),
        )];
        let devices = device_with("[]", "[\"repl\"]");
        let run = |profile: &str| {
            let profile: Profile = toml::from_str(profile).unwrap();
            let resolved = devices
                .resolve("d", "android14-6.1", Some(&profile), &|_| None, &|n| {
                    index.ids_of(n)
                })
                .unwrap();
            check(&GapInputs {
                resolved: &resolved,
                source: Some(&source),
                source_locked: true,
                index: &index,
                tree: &tree,
                apply_check: false,
                sets: &sets,
                tmp: &root,
                profile: Some(&profile),
                profile_note: "test",
                expected: &blocklist_plugin(&index, &resolved, &[]),
            })
            .unwrap()
        };
        let head = "name = \"p\"\ndevice = \"d\"\nsource = \"android14-6.1\"\n";
        // Built in, repl replaces m2: m2 does not load and the build adds
        // the blocklist feature.
        let builtin = run(head);
        assert_eq!(
            find(&builtin, G_RVH_LIMIT, "android_rvh_shared (set)").status,
            GapStatus::Ok
        );
        assert!(
            builtin
                .items
                .iter()
                .any(|i| i.code == G_PATCH && i.subject == BLOCKLIST)
        );
        // The profile builds repl as a module: m2 loads again and nothing
        // is blocked.
        let module = run(&format!(
            "{head}features = [{{ name = \"repl\", mode = \"module\" }}]\n"
        ));
        assert_eq!(
            find(&module, G_RVH_LIMIT, "android_rvh_shared (set)").status,
            GapStatus::Gap
        );
        assert!(
            !module
                .items
                .iter()
                .any(|i| i.code == G_PATCH && i.subject == BLOCKLIST)
        );
    }

    #[test]
    fn tool_errors_fail_the_check_and_scratch_files_are_removed() {
        let root = dir("tool-errors");
        let v = root.join("vendor");
        v2(&v, BLOCKLIST, "");
        write(
            &v.join(BLOCKLIST).join("config.toml"),
            "[names]\ntype = \"string\"\n",
        );
        v2(&v, "p/patched", "");
        write(&v.join("p/patched/patches/android14-6.1/0001.patch"), PATCH);
        v2(&v, "p/plain", "");
        let source = source();
        let sets: Vec<(String, SetState)> = Vec::new();
        let tmp = root.join("tmp");
        fs::create_dir_all(&tmp).unwrap();

        // G-APPLY against a tree whose repository does not exist: the error
        // is returned and the patch copies do not stay behind.
        let index = VendorIndex::from_dir(&v).unwrap();
        let devices = device_with("[]", "[\"p/patched\"]");
        let resolved = devices
            .resolve("d", "android14-6.1", None, &|_| None, &|n| index.ids_of(n))
            .unwrap();
        let broken = Tree::Commit {
            repo: root.join("no-repo"),
            commit: "0000000000000000000000000000000000000000".to_string(),
            kernel_dir: ".".to_string(),
        };
        let inputs = |index: &'_ VendorIndex, resolved: &'_ ResolvedDevice, tree: &'_ Tree| {
            check(&GapInputs {
                resolved,
                source: Some(&source),
                source_locked: true,
                index,
                tree,
                apply_check: true,
                sets: &sets,
                tmp: &tmp,
                profile: None,
                profile_note: "test",
                expected: &blocklist_plugin(index, resolved, &[]),
            })
        };
        assert!(inputs(&index, &resolved, &broken).is_err());
        let left: Vec<_> = fs::read_dir(&tmp).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");

        // A vendor source that cannot be read is an error, not a gap: the
        // patches of the selected features.
        git_in(&v, &["init", "-q"]);
        git_in(&v, &["add", "."]);
        git_in(&v, &["commit", "-q", "-m", "v"]);
        let commit = git_in(&v, &["rev-parse", "HEAD"]);
        let index = VendorIndex::from_commit(&tmp, &v, &commit).unwrap();
        fs::rename(&v, root.join("gone")).unwrap();
        let missing = Tree::Missing("no tree".to_string());
        let err = inputs(&index, &resolved, &missing).unwrap_err();
        assert!(format!("{err:#}").contains("git cat-file"), "{err:#}");
    }

    #[test]
    fn a_commit_tree_is_read_and_checked_without_a_checkout() {
        let root = dir("commit");
        let k = kernel(&root);
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&k)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
            String::from_utf8(status.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q"]);
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "k"]);
        let commit = run(&["rev-parse", "HEAD"]);
        let tree = Tree::Commit {
            repo: k.join(".git"),
            commit,
            kernel_dir: ".".to_string(),
        };
        assert_eq!(tree.hook_headers(&root).unwrap(), [HEADER]);
        assert!(tree.symbols(&root).unwrap().contains("KERNEL_SYM"));
        write(&root.join("p/0001.patch"), PATCH);
        let patch = root.join("p/0001.patch");
        assert_eq!(
            tree.apply_check(&root, std::slice::from_ref(&patch))
                .unwrap(),
            Result::Ok(())
        );
        // A patch whose context is not in the tree does not apply.
        let stale = root.join("p/0002.patch");
        write(
            &stale,
            &PATCH.replace(
                " DECLARE_HOOK(android_vh_declared, TP_PROTO(int",
                " DECLARE_HOOK(android_vh_declared, TP_PROTO(long",
            ),
        );
        let failed = tree.apply_check(&root, &[patch, stale]).unwrap();
        assert!(failed.is_err(), "{failed:?}");
        // The plain directory works the same way.
        let dir_tree = Tree::Dir(k.clone());
        assert_eq!(
            dir_tree
                .apply_check(&root, &[root.join("p/0001.patch")])
                .unwrap(),
            Result::Ok(())
        );
    }
}
