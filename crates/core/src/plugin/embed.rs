// SPDX-License-Identifier: Apache-2.0
//! The embed stage of the build hooks: between staging and a kernel build
//! pass, the embed plugin of each vendor that owns a selected builtin
//! feature with `generated` entries writes those files, and lunar writes
//! the blobs of the modules it signed into the feature's blob directory.
//!
//! One round ([`run_round`]) runs every such plugin in the sandbox
//! ([`super::hook`]), reads each plugin's files once from its run
//! directory, below the run root and without following a link, and checks
//! every result before it writes anything:
//!
//! - per result (`plugin.hook_failed`, or `plugin.hook_rejected` for
//!   `errors`): only the stage's fields; `record` only in round 2; each
//!   entry names a target of the plugin's own vendor once, lists only
//!   `generated` files of it, and asks for blobs only in round 2, only into
//!   a blob directory and only of modules of its context; each file is
//!   UTF-8 without NUL, at most [`FILE_LIMIT`], [`FEATURE_LIMIT`] per
//!   feature; and the text lint: every `.incbin` names
//!   `__stringify(<M>/<module>.ko.zst)` with the macro bound to the blob
//!   directory for that assembly source and a module the entry asks for,
//!   each such module exactly once, and no `#include`, `.include` or
//!   `.incbin` operand with `..` or a leading `/`;
//! - across results (`build.embed_incomplete`): every generated file of
//!   every target written by exactly one result, and in round 2 every
//!   signed module asked for exactly once;
//! - every destination (`build.embed_incomplete` too): `lunar/`, each part
//!   of each feature ID and each directory on the way is a directory and
//!   no link, what lunar wrote in the previous round keeps its kind (a
//!   regular file, a directory) and is alone in lunar's directories, and
//!   nothing is where a file goes.
//!
//! Only then does it write, feature by feature, from a descriptor of the
//! staged `src` directory through `lunar/` and each part of the feature ID
//! with no-follow opens: it removes what it wrote in the previous round
//! ([`Owned`]), creates each file anew (never over anything, a link
//! included), creates the blob directory (empty in round 1) and writes the
//! blobs from the bytes the caller signed. The bytes it writes are the
//! ones it checked; the run directory is gone by then.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use lunar_plugin_api::{
    HookBuild, HookContext, HookFeature, HookGroup, HookModule, HookResult, Stage,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::build::feature::{LUNAR_DIR, tree_dir};
use crate::build::manifest::render::CONTRIB_DIR;
use crate::build::manifest::{BuildSpec, generated};
use crate::build::problem::codes;
use crate::config::{FeatureMode, is_feature_id};
use crate::infra::error::ConfigError;
use crate::infra::report::display_text;

use super::hook::{self, HookEnv, HookPlugin, HookPlugins, Scope};
use super::keys::CheckedKeys;
use super::{Plugin, tree};

/// The file of facts lunar writes into the run directory of the plugin
/// that gets the modules, in round 2.
pub const FACTS_FILE: &str = "facts.json";
/// The directory of the run directory below which a plugin writes its
/// files: `files/<feature id>/<path>`.
pub const FILES_DIR: &str = "files";
/// The optional log of a plugin in its run directory, which lunar copies.
pub const LOG_FILE: &str = "log.json";
/// The largest file a plugin writes.
pub const FILE_LIMIT: u64 = 1 << 20;
/// The most bytes of files a plugin writes into one feature.
pub const FEATURE_LIMIT: u64 = 4 << 20;
/// The largest `log.json`.
pub const LOG_LIMIT: u64 = 8 << 20;
/// What follows a module's name in its blob's file name.
pub const BLOB_SUFFIX: &str = ".ko.zst";
/// The longest module name (MODULE_NAME_LEN on 64-bit, less its NUL).
const MODULE_NAME_LEN: usize = 56;
/// Object-like macros GNU C predefines, which a module name, a token of
/// the `.incbin` operand that `__stringify` expands, must not be.
const PREDEFINED_MACROS: &[&str] = &["linux", "unix"];

/// A feature an embed plugin writes: a selected builtin feature with
/// `generated` entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedTarget {
    pub id: String,
    /// The vendor that owns it.
    pub vendor: String,
    /// The plugin its manifest names: only that plugin's embed hook
    /// writes it.
    pub plugin: String,
    /// Its mode in the build; [`run_round`] takes builtin features only.
    pub mode: FeatureMode,
    /// The `generated` entries as build.toml lists them.
    pub generated: Vec<String>,
    /// The file entries of `generated`.
    pub files: Vec<String>,
    /// The blob directory, without its trailing `/`.
    pub blob_dir: Option<String>,
    /// For each generated `.S` source bound to the blob directory, its
    /// `.incbin` macro ([`generated::blob_macros`]).
    pub incbin: BTreeMap<String, String>,
    /// What staging put into the feature's staged directory, relative to
    /// it ([`staged_inventory`]); no entry may be, lie inside or hold one.
    pub inventory: Vec<String>,
}

impl EmbedTarget {
    /// The target for feature `id` of `vendor` that names `plugin`, in
    /// `mode`, from its build spec, with the staged inventory `inventory`.
    /// Entries that break the rules `lunar check` reports as `E-SRC` are an
    /// error here too.
    pub fn of(
        id: &str,
        vendor: &str,
        plugin: &str,
        mode: FeatureMode,
        build: &BuildSpec,
        inventory: Vec<String>,
    ) -> Result<EmbedTarget> {
        let (parsed, problems) = generated::parse(&build.flags.generated);
        let mut lines: Vec<String> = problems.into_iter().map(|(_, p)| p).collect();
        let incbin = match &parsed.blob_dir {
            Some(dir) => {
                let (bound, problems) = generated::blob_macros(build, dir);
                lines.extend(problems);
                bound
            }
            None => BTreeMap::new(),
        };
        if !lines.is_empty() {
            return Err(ConfigError::many(
                lines
                    .iter()
                    .map(|line| format!("{} feature {id}: {line}", codes::E_SRC))
                    .collect(),
            )
            .with_hint("fix generated and kbuild_extra of the feature's build.toml")
            .with_next("lunar vendor check")
            .into());
        }
        Ok(EmbedTarget {
            id: id.to_string(),
            vendor: vendor.to_string(),
            plugin: plugin.to_string(),
            mode,
            generated: build.flags.generated.clone(),
            files: parsed.files,
            blob_dir: parsed.blob_dir,
            incbin,
            inventory,
        })
    }

    /// The entries as paths below the feature directory: the files, then
    /// the blob directory.
    fn entries(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .map(String::as_str)
            .chain(self.blob_dir.as_deref())
    }
}

/// A module lunar built and signed for a module group in this build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedModule {
    pub name: String,
    /// The group's [`HookGroup::id`].
    pub group: String,
    pub raw_sha256: String,
    /// The sha256 and size of the signed module.
    pub sha256: String,
    pub size: u64,
    /// The compressed signed module: the bytes of its blob.
    pub zst: Vec<u8>,
}

/// What the embed plugin that the feature with the blob directory names
/// gets besides its features: the lunar-built groups, and in round 2 the
/// signed modules and the facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Consumer {
    /// With `members` and `providers`; round 1 leaves them out.
    pub groups: Vec<HookGroup>,
    /// Round 2 only.
    pub modules: Vec<SignedModule>,
    /// The bytes of `facts.json`, round 2 only.
    pub facts: Option<Vec<u8>>,
}

/// One round of the embed stage.
pub struct EmbedInput<'a> {
    /// 1 before the first kernel build pass, 2 before the second.
    pub round: u32,
    /// `build` of the context: profile, branch, device and sets.
    pub build: HookBuild,
    /// The checked keys of the profile.
    pub keys: &'a CheckedKeys,
    pub targets: &'a [EmbedTarget],
    pub consumer: &'a Consumer,
    /// The staged kernel tree, which holds `lunar/`.
    pub src: &'a Path,
    /// Where each plugin's `log.json` is copied, as
    /// `<plugin>.embed-<round>.json`.
    pub logs: &'a Path,
}

/// A path lunar wrote below a feature directory in a round.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedPath {
    path: String,
    dir: bool,
}

/// What lunar wrote into each target in the last round, by feature ID: the
/// only paths the next round removes. The caller keeps one value for the
/// rounds of a build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owned(BTreeMap<String, Vec<OwnedPath>>);

impl Owned {
    /// The paths lunar wrote into feature `id`, in the order it wrote them.
    pub fn paths(&self, id: &str) -> Vec<&str> {
        self.0
            .get(id)
            .map(|paths| paths.iter().map(|p| p.path.as_str()).collect())
            .unwrap_or_default()
    }
}

/// The copy of a plugin's `log.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmbedLog {
    pub file: PathBuf,
    /// The sha256 of the copied bytes.
    pub sha256: String,
}

/// What one embed plugin answered, checked and written.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EmbedOutput {
    pub plugin: String,
    /// `vendor:<id>`.
    pub from: String,
    /// The vendor whose features it wrote.
    pub vendor: String,
    /// The features it wrote, in its order.
    pub features: Vec<String>,
    /// The blobs lunar wrote for it, as `(feature, module)`.
    pub blobs: Vec<(String, String)>,
    pub record: Option<serde_json::Value>,
    pub warnings: Vec<String>,
    pub log: Option<EmbedLog>,
}

impl EmbedOutput {
    /// Its warnings as the build reports and records them, each naming
    /// the plugin, as the plan and configure hooks' warnings do.
    pub fn warning_lines(&self) -> Vec<String> {
        self.warnings
            .iter()
            .map(|w| {
                format!(
                    "plugin {} ({}): {}",
                    self.plugin,
                    self.from,
                    display_text(w)
                )
            })
            .collect()
    }
}

/// One entry of a checked result: the bytes of its files, read once.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidEntry {
    feature: String,
    files: Vec<(String, Vec<u8>)>,
    blobs: Vec<String>,
}

/// A checked result.
#[derive(Debug, Clone, PartialEq)]
struct Validated {
    plugin: String,
    from: String,
    /// The vendor that brings the plugin.
    vendor: String,
    entries: Vec<ValidEntry>,
    record: Option<serde_json::Value>,
    warnings: Vec<String>,
    log: Option<EmbedLog>,
}

/// The `build.embed_incomplete` error: the results of a round together do
/// not write what the build needs, or would replace what lunar staged.
fn embed_incomplete(lines: Vec<String>) -> anyhow::Error {
    ConfigError::many(lines)
        .with_code("build.embed_incomplete")
        .with_why("in every round each generated file of a selected feature is written by exactly one embed plugin, each module lunar signed is asked for exactly once, and nothing embedded replaces what lunar staged")
        .with_hint("lock the vendor whose embed plugin the message names, or check which plugins the build runs: a project plugin of the same name shadows a vendor's")
        .with_next("lunar vendor lock")
        .with_next("lunar plugin list")
        .with_exit_code(crate::infra::report::EXIT_CONFIG)
        .into()
}

/// Whether `path` lies below `dir`.
fn below(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Whether `name` is a module name lunar writes a blob for.
fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < MODULE_NAME_LEN
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !PREDEFINED_MACROS.contains(&name)
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::source::content::hex(&Sha256::digest(bytes))
}

/// The inventory of feature `id` in the staged tree `src`, for
/// [`EmbedTarget::inventory`]: every path below the feature's staged
/// directory that is not a directory, and the contributor directory as a
/// whole (`contrib/`). Read right after staging, before round 1, through
/// no-follow opens.
pub fn staged_inventory(src: &Path, id: &str) -> Result<Vec<String>> {
    let feature = open_feature_dir(src, id)?;
    let mut out = Vec::new();
    let mut pending = vec![(feature, String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let listed = tree::list_at(&dir).with_context(|| {
            format!(
                "feature {id}: cannot list {LUNAR_DIR}/{}/{prefix}",
                tree_dir(id)
            )
        })?;
        for (name, is_dir) in listed {
            let name = name
                .to_str()
                .with_context(|| format!("feature {id}: a staged name is not UTF-8"))?
                .to_string();
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if !is_dir {
                out.push(path);
            } else if path == CONTRIB_DIR {
                out.push(format!("{path}/"));
            } else {
                let child = tree::open_child(&dir, OsStr::new(&name), true)
                    .with_context(|| format!("feature {id}: cannot open {path}"))?;
                pending.push((child, path));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Opens the staged directory of feature `id` below `src`: `lunar/` and
/// each part of the ID, each without following a link.
fn open_feature_dir(src: &Path, id: &str) -> Result<File> {
    let root = tree::open_dir(src).with_context(|| format!("cannot open {}", src.display()))?;
    let mut dir = tree::open_child(&root, OsStr::new(LUNAR_DIR), true).with_context(|| {
        format!(
            "cannot open {LUNAR_DIR}/ of {} without following a link (feature {id})",
            src.display()
        )
    })?;
    let mut walked = LUNAR_DIR.to_string();
    for part in tree_dir(id).split('/') {
        walked.push('/');
        walked.push_str(part);
        dir = tree::open_child(&dir, OsStr::new(part), true).with_context(|| {
            format!(
                "cannot open {walked} of {} without following a link (feature {id})",
                src.display()
            )
        })?;
    }
    Ok(dir)
}

/// Runs round `input.round` of the embed stage: the embed plugin that
/// each target of `input.targets` names, found in `hooks`, gets the targets
/// that name it; lunar checks every result, then writes the files and
/// blobs into the staged tree. `owned` holds what the previous round wrote
/// and, afterwards, what this one did.
pub fn run_round(
    env: &HookEnv,
    hooks: &HookPlugins,
    input: &EmbedInput,
    owned: &mut Owned,
) -> Result<Vec<EmbedOutput>> {
    preconditions(input)?;
    let consumer = consumer_of(input)?;
    let problems = inventory_problems(input.targets);
    if !problems.is_empty() {
        return Err(embed_incomplete(problems));
    }
    if let Some(err) = hooks.unusable() {
        return Err(err);
    }
    let ids: Vec<&str> = input.targets.iter().map(|t| t.id.as_str()).collect();
    let runs = hooks
        .embed_assignment(env.index, &ids)
        .map_err(embed_incomplete)?;
    // The targets name the plugins they were made with: the same ones.
    for target in input.targets {
        anyhow::ensure!(
            runs.iter().any(
                |(hooked, ids)| hooked.plugin.name == target.plugin && ids.contains(&target.id)
            ),
            "embed target {} names plugin {}, which the build does not assign it to",
            target.id,
            target.plugin
        );
    }
    let mut validated = Vec::new();
    for (hooked, _) in runs {
        let gets_modules = consumer.is_some_and(|c| c.plugin == hooked.plugin.name);
        let requires = hooks.requires_of(&hooked.plugin.name);
        validated.push(run_one(env, hooked, input, gets_modules, requires)?);
    }
    cross_check(input, &validated)?;
    write_round(input, &validated, owned)?;
    Ok(validated
        .into_iter()
        .map(|v| EmbedOutput {
            features: v.entries.iter().map(|e| e.feature.clone()).collect(),
            blobs: v
                .entries
                .iter()
                .flat_map(|e| e.blobs.iter().map(|b| (e.feature.clone(), b.clone())))
                .collect(),
            plugin: v.plugin,
            from: v.from,
            vendor: v.vendor,
            record: v.record,
            warnings: v.warnings,
            log: v.log,
        })
        .collect())
}

/// What the caller must hand in: a round of 1 or 2, distinct builtin
/// targets with feature IDs and entries, valid and distinct module names,
/// no modules or facts in round 1 and facts in round 2.
fn preconditions(input: &EmbedInput) -> Result<()> {
    anyhow::ensure!(
        matches!(input.round, 1 | 2),
        "embed round {} is neither 1 nor 2",
        input.round
    );
    let mut ids = BTreeSet::new();
    for target in input.targets {
        anyhow::ensure!(
            target.mode == FeatureMode::Builtin,
            "feature {} is in {} mode; embed hooks write only builtin features",
            target.id,
            target.mode.as_str()
        );
        anyhow::ensure!(
            is_feature_id(&target.id),
            "{} is not a feature ID",
            display_text(&target.id)
        );
        anyhow::ensure!(
            ids.insert(target.id.as_str()),
            "feature {} is an embed target twice",
            target.id
        );
        anyhow::ensure!(
            target.entries().next().is_some(),
            "feature {} has no generated entries",
            target.id
        );
    }
    let mut names = BTreeSet::new();
    for module in &input.consumer.modules {
        anyhow::ensure!(
            valid_module_name(&module.name),
            "{} is not a module name lunar writes a blob for",
            display_text(&module.name)
        );
        anyhow::ensure!(
            names.insert(module.name.as_str()),
            "module {} was signed twice",
            module.name
        );
    }
    match input.round {
        1 => anyhow::ensure!(
            input.consumer.modules.is_empty() && input.consumer.facts.is_none(),
            "embed round 1 gets no modules and no facts"
        ),
        _ => anyhow::ensure!(
            input.consumer.facts.is_some(),
            "embed round 2 needs the facts"
        ),
    }
    Ok(())
}

/// The target with the blob directory, which takes the modules: at most
/// one, and one whenever there are modules.
fn consumer_of<'a>(input: &EmbedInput<'a>) -> Result<Option<&'a EmbedTarget>> {
    let consumers: Vec<&EmbedTarget> = input
        .targets
        .iter()
        .filter(|t| t.blob_dir.is_some())
        .collect();
    match consumers.as_slice() {
        [] if !input.consumer.modules.is_empty() => Err(embed_incomplete(vec![format!(
            "lunar signed {} modules and no selected feature has a blob directory to take them",
            input.consumer.modules.len()
        )])),
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        many => Err(embed_incomplete(vec![format!(
            "the features {} each have a blob directory; one selected feature takes the blobs",
            many.iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )])),
    }
}

/// The entries of the targets that are, lie inside or hold a path of
/// their feature's staged inventory (a directory item ends in `/`).
fn inventory_problems(targets: &[EmbedTarget]) -> Vec<String> {
    let mut problems = Vec::new();
    for target in targets {
        for entry in target.entries() {
            if let Some(item) = target.inventory.iter().find(|item| {
                let item = item.trim_end_matches('/');
                entry == item || below(entry, item) || below(item, entry)
            }) {
                problems.push(format!(
                    "generated entry {entry} of feature {} is, lies inside or holds {item}, which staging wrote into the feature",
                    target.id
                ));
            }
        }
    }
    problems
}

/// The context of the embed plugin `plugin`: the targets that name it,
/// and for the plugin that gets the modules (`gets_modules`) the groups,
/// and in round 2 the modules and the facts file.
fn context_of(
    env: &HookEnv,
    plugin: &Plugin,
    input: &EmbedInput,
    gets_modules: bool,
) -> Result<HookContext> {
    let scope = Scope::of(env.index, plugin);
    let mut context = hook::base_context(env, plugin, Stage::Embed, &scope, input.keys)?;
    context.round = Some(input.round);
    context.build = input.build.clone();
    context.targets = hook::targets_of(env.index, plugin, &scope);
    context.features = input
        .targets
        .iter()
        .filter(|t| t.plugin == plugin.name)
        .map(|t| HookFeature {
            id: t.id.clone(),
            vendor: t.vendor.clone(),
            mode: FeatureMode::Builtin.as_str().to_string(),
            generated: Some(t.generated.clone()),
            blobs: t.blob_dir.as_ref().map(|d| format!("{d}/")),
            ..HookFeature::default()
        })
        .collect();
    if gets_modules {
        // It gets the modules of every group the build made: each group
        // lies in its scope ([`Scope::sees_group`]), or it does not run.
        if let Some(group) = input
            .consumer
            .groups
            .iter()
            .find(|g| !scope.sees_group(env.index, &g.vendor))
        {
            return Err(ConfigError::new(format!(
                "module group {} of vendor {} is outside the scope of embed plugin {}, which gets the modules of every module group of the build",
                group.id, group.vendor, plugin.name
            ))
            .with_hint(format!(
                "let vendor {} require the vendor of plugin {}, or select only module groups that the plugin sees",
                group.vendor, plugin.name
            ))
            .with_next("lunar vendor show")
            .into());
        }
        context.groups = Some(
            input
                .consumer
                .groups
                .iter()
                .map(|g| match input.round {
                    1 => HookGroup {
                        members: None,
                        providers: None,
                        ..g.clone()
                    },
                    _ => g.clone(),
                })
                .collect(),
        );
        if input.round == 2 {
            context.modules = Some(
                input
                    .consumer
                    .modules
                    .iter()
                    .map(|m| HookModule {
                        name: m.name.clone(),
                        group: m.group.clone(),
                        raw_sha256: m.raw_sha256.clone(),
                        sha256: m.sha256.clone(),
                        size: m.size,
                        zst_sha256: sha256_hex(&m.zst),
                        zst_size: m.zst.len() as u64,
                    })
                    .collect(),
            );
            context.facts = Some(FACTS_FILE.to_string());
        }
    }
    Ok(context)
}

/// Runs the embed hook of `hooked` in a fresh run directory, with its
/// judged `requires` in the context, copies its log, reads and checks its
/// result while the run directory is there, and removes it.
fn run_one(
    env: &HookEnv,
    hooked: &HookPlugin,
    input: &EmbedInput,
    gets_modules: bool,
    requires: Vec<lunar_plugin_api::Requirement>,
) -> Result<Validated> {
    let plugin = &hooked.plugin;
    let mut context = context_of(env, plugin, input, gets_modules)?;
    context.requires = requires;
    let bytes = serde_json::to_vec(&context)?;
    let (bwrap, entry) = hook::prepare(env, hooked)?;
    // facts.json goes exactly where the context names it.
    let facts = match (&context.facts, &input.consumer.facts) {
        (Some(_), Some(facts)) => vec![(FACTS_FILE, facts.as_slice())],
        _ => Vec::new(),
    };
    let run = super::v2::RunDir::new(env.home, "hook", &plugin.name)?;
    let dir = run.path.clone();
    let result = hook::execute_in(
        env.home,
        &run,
        plugin,
        Stage::Embed,
        (&bwrap, &entry),
        &bytes,
        &facts,
    );
    // The log is copied whatever the hook answered.
    let log = copy_log(plugin, &dir, input.logs, input.round);
    let checked = result.and_then(|result| {
        let log = log?;
        let mut checked = validate(plugin, input, gets_modules, result, &dir)?;
        checked.log = log;
        Ok(checked)
    });
    drop(run);
    checked
}

/// Copies `log.json` of the run directory `run`, if the plugin wrote one,
/// to `<logs>/<plugin>.embed-<round>.json`: a regular file below the run
/// root, at most [`LOG_LIMIT`], JSON.
fn copy_log(plugin: &Plugin, run: &Path, logs: &Path, round: u32) -> Result<Option<EmbedLog>> {
    let failed = |why: String| hook::hook_failed(plugin, Stage::Embed, why);
    let bytes = match tree::read_below(run, Path::new(LOG_FILE), LOG_LIMIT) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(failed(format!("{LOG_FILE}: {err}"))),
    };
    if let Err(err) = serde_json::from_slice::<serde::de::IgnoredAny>(&bytes) {
        return Err(failed(format!("{LOG_FILE} is not JSON: {err}")));
    }
    std::fs::create_dir_all(logs).with_context(|| format!("cannot create {}", logs.display()))?;
    let file = logs.join(format!("{}.embed-{round}.json", plugin.name));
    std::fs::write(&file, &bytes).with_context(|| format!("cannot write {}", file.display()))?;
    Ok(Some(EmbedLog {
        file,
        sha256: sha256_hex(&bytes),
    }))
}

/// Checks `result`, the answer of the embed plugin `plugin`, and reads its
/// files below the run directory `run`; `gets_modules`: the plugin got the
/// modules in its context.
fn validate(
    plugin: &Plugin,
    input: &EmbedInput,
    gets_modules: bool,
    result: HookResult,
    run: &Path,
) -> Result<Validated> {
    let failed = |why: String| hook::hook_failed(plugin, Stage::Embed, why);
    hook::check_frame(plugin, Stage::Embed, &result)?;
    if input.round == 1 && result.record.is_some() {
        return Err(failed(
            "it answered record in round 1; only round 2 records".to_string(),
        ));
    }
    let mut problems: Vec<String> = hook::record_problem(&result)?.into_iter().collect();
    let modules: Vec<&str> = if gets_modules && input.round == 2 {
        input
            .consumer
            .modules
            .iter()
            .map(|m| m.name.as_str())
            .collect()
    } else {
        Vec::new()
    };
    let mut entries: Vec<ValidEntry> = Vec::new();
    for entry in result.embed.iter().flatten() {
        let id = &entry.feature;
        let Some(target) = input
            .targets
            .iter()
            .find(|t| t.id == *id && t.plugin == plugin.name)
        else {
            match input.targets.iter().find(|t| t.id == *id) {
                Some(other) => problems.push(format!(
                    "it writes {id}, which names plugin {}; an embed plugin writes only the selected builtin features that name it",
                    other.plugin
                )),
                None => problems.push(format!(
                    "it writes {}, which is not a selected builtin feature with generated entries that names plugin {}",
                    display_text(id),
                    plugin.name
                )),
            }
            continue;
        };
        if entries.iter().any(|e| e.feature == *id) {
            problems.push(format!("it lists feature {id} twice"));
            continue;
        }
        let mut entry_problems = Vec::new();
        let mut files: Vec<&str> = Vec::new();
        for file in &entry.files {
            if !target.files.contains(file) {
                entry_problems.push(format!(
                    "it writes {} into {id}, which is not a generated file of the feature ({})",
                    display_text(file),
                    target.files.join(", ")
                ));
            } else if files.contains(&file.as_str()) {
                entry_problems.push(format!("it lists {file} of {id} twice"));
            } else {
                files.push(file);
            }
        }
        let mut blobs: Vec<&str> = Vec::new();
        for blob in &entry.blobs {
            if input.round == 1 {
                entry_problems.push(format!(
                    "it asks for the blob {} in round 1, which writes placeholders without blobs",
                    display_text(blob)
                ));
            } else if target.blob_dir.is_none() {
                entry_problems.push(format!(
                    "it asks for the blob {} in {id}, which has no blob directory",
                    display_text(blob)
                ));
            } else if !modules.contains(&blob.as_str()) {
                entry_problems.push(format!(
                    "it asks for the blob {}, which is not a module of its context",
                    display_text(blob)
                ));
            } else if blobs.contains(&blob.as_str()) {
                entry_problems.push(format!("it asks for the blob {blob} twice"));
            } else {
                blobs.push(blob);
            }
        }
        if !entry_problems.is_empty() {
            problems.extend(entry_problems);
            continue;
        }
        let mut read = Vec::new();
        let mut total = 0u64;
        let mut seen: BTreeMap<&str, usize> = blobs.iter().map(|b| (*b, 0)).collect();
        for file in files {
            let below_run = Path::new(FILES_DIR).join(id).join(file);
            let shown = below_run.display().to_string();
            let bytes = match tree::read_below(run, &below_run, FILE_LIMIT) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    problems.push(format!("it wrote no {shown}"));
                    continue;
                }
                Err(err) => {
                    problems.push(format!("{shown}: {err}"));
                    continue;
                }
            };
            total += bytes.len() as u64;
            let Ok(text) = std::str::from_utf8(&bytes) else {
                problems.push(format!("{shown} is not UTF-8"));
                continue;
            };
            if text.contains('\0') {
                problems.push(format!("{shown} holds a NUL character"));
                continue;
            }
            problems.extend(lint(
                &shown,
                text,
                target.incbin.get(file).map(String::as_str),
                &mut seen,
            ));
            read.push((file.to_string(), bytes));
        }
        if total > FEATURE_LIMIT {
            problems.push(format!(
                "its files of {id} hold {total} bytes, more than {FEATURE_LIMIT}"
            ));
        }
        for (blob, count) in &seen {
            if *count != 1 {
                problems.push(format!(
                    "it asks for the blob {blob} in {id}, and its files include it {count} times with .incbin; each blob it asks for is included exactly once"
                ));
            }
        }
        entries.push(ValidEntry {
            feature: id.clone(),
            files: read,
            blobs: blobs.iter().map(|b| b.to_string()).collect(),
        });
    }
    if !problems.is_empty() {
        return Err(failed(problems.join("; ")));
    }
    Ok(Validated {
        plugin: plugin.name.clone(),
        from: plugin.origin.label(),
        vendor: match &plugin.origin {
            super::Origin::Vendor { owner, .. } => owner.clone(),
            super::Origin::Project | super::Origin::Global { .. } => String::new(),
        },
        entries,
        record: result.record,
        warnings: result.warnings,
        log: None,
    })
}

/// The directives the lint reads, lower case, with whether each one's
/// operand is an `.incbin` operand.
const DIRECTIVES: &[(&str, bool)] = &[(".incbin", true), (".include", false), ("#include", false)];

/// The occurrences of `directive` in `lower` (a line in lower case) as a
/// whole word, each with the byte offset where its operand starts.
fn occurrences<'a>(lower: &'a str, directive: &'a str) -> impl Iterator<Item = usize> + 'a {
    lower.match_indices(directive).filter_map(move |(at, _)| {
        let before = lower[..at].chars().next_back();
        let after_at = at + directive.len();
        let after = lower[after_at..].chars().next();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        (!word(before) && !word(after) && before != Some('.')).then_some(after_at)
    })
}

/// The lint of the file `shown` with text `text`, whose `.incbin` macro
/// is `incbin` (none for a file that is no assembly source bound to the
/// blob directory): every `.incbin` operand is exactly
/// `__stringify(<macro>/<module>.ko.zst)` for a module of `seen`, whose
/// count it raises; no `#include`, `.include` or `.incbin` operand holds
/// `..` or starts with `/`. `# include` with blanks counts as `#include`.
///
/// A lint, not a wall: it reads these operands as written, so
/// `#include_next`, `#embed`, `#import`, a redefined macro or
/// `__stringify` before an exact `.incbin`, or a gas `.macro` get around
/// it. The vendor's plugin is trusted like its kernel sources.
fn lint(
    shown: &str,
    text: &str,
    incbin: Option<&str>,
    seen: &mut BTreeMap<&str, usize>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let at = format!("{shown}:{}", number + 1);
        let lower = line.to_ascii_lowercase();
        // `#  include` is `#include` to the preprocessor.
        let squeezed = match lower.trim_start().strip_prefix('#') {
            Some(rest) if rest.trim_start().starts_with("include") => {
                format!("#{}", rest.trim_start())
            }
            _ => lower.trim_start().to_string(),
        };
        for (directive, is_incbin) in DIRECTIVES {
            let source = if *directive == "#include" {
                &squeezed
            } else {
                &lower
            };
            for start in occurrences(source, directive).collect::<Vec<_>>() {
                // The operand in the original case: the offset is the same
                // in a lower-cased ASCII line; `#include` reads `squeezed`.
                let operand = if *directive == "#include" {
                    squeezed[start..].trim()
                } else {
                    line[start..].trim()
                };
                let bare = operand.trim_start_matches(['"', '<']);
                if operand.contains("..") || bare.starts_with('/') {
                    problems.push(format!(
                        "{at}: {directive} {} names a path with '..' or from '/'",
                        display_text(operand)
                    ));
                    continue;
                }
                if !is_incbin {
                    continue;
                }
                let Some(name) = incbin else {
                    problems.push(format!(
                        "{at}: .incbin {}: the file is no generated assembly source whose object binds the blob directory macro",
                        display_text(operand)
                    ));
                    continue;
                };
                let module = operand
                    .strip_prefix("__stringify(")
                    .and_then(|rest| rest.strip_suffix(')'))
                    .and_then(|path| path.strip_prefix(name))
                    .and_then(|path| path.strip_prefix('/'))
                    .and_then(|path| path.strip_suffix(BLOB_SUFFIX));
                match module.and_then(|m| seen.get_mut(m)) {
                    Some(count) => *count += 1,
                    None => problems.push(format!(
                        "{at}: .incbin {} is not __stringify({name}/<module>{BLOB_SUFFIX}) of a blob the result asks for in the feature",
                        display_text(operand)
                    )),
                }
            }
        }
    }
    problems
}

/// The checks across the results of a round: every generated file of
/// every target written by exactly one result, and in round 2 every signed
/// module asked for exactly once.
fn cross_check(input: &EmbedInput, validated: &[Validated]) -> Result<()> {
    let mut problems = Vec::new();
    let named = |plugins: &[&str]| plugins.join(" and ");
    for target in input.targets {
        for file in &target.files {
            let writers: Vec<&str> = validated
                .iter()
                .filter(|v| {
                    v.entries
                        .iter()
                        .any(|e| e.feature == target.id && e.files.iter().any(|(f, _)| f == file))
                })
                .map(|v| v.plugin.as_str())
                .collect();
            match writers.as_slice() {
                [one] if *one == target.plugin => {}
                [one] => problems.push(format!(
                    "round {}: {}/{file} is written by {one}, and the feature names plugin {}; only the plugin a feature names writes its generated files",
                    input.round, target.id, target.plugin
                )),
                [] => problems.push(format!(
                    "round {}: no embed result writes {}/{file}, a generated file of the selected feature {}, which names plugin {}",
                    input.round, target.id, target.id, target.plugin
                )),
                many => problems.push(format!(
                    "round {}: {}/{file} is written by {}; one embed result writes each generated file",
                    input.round,
                    target.id,
                    named(many)
                )),
            }
        }
    }
    if input.round == 2 {
        for module in &input.consumer.modules {
            let askers: Vec<&str> = validated
                .iter()
                .flat_map(|v| {
                    v.entries
                        .iter()
                        .filter(|e| e.blobs.contains(&module.name))
                        .map(|_| v.plugin.as_str())
                })
                .collect();
            match askers.as_slice() {
                [_] => {}
                [] => problems.push(format!(
                    "round 2: no embed result asks for the blob of {} (group {}), a module lunar signed for this build",
                    module.name, module.group
                )),
                many => problems.push(format!(
                    "round 2: the blob of {} is asked for by {}; one embed result asks for each signed module once",
                    module.name,
                    named(many)
                )),
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(embed_incomplete(problems))
    }
}

/// The files and blob names of `target` in the checked results.
fn target_writes<'v>(
    target: &EmbedTarget,
    validated: &'v [Validated],
) -> (Vec<&'v str>, Vec<&'v str>) {
    let entries = validated
        .iter()
        .flat_map(|v| v.entries.iter())
        .filter(|e| e.feature == target.id);
    let mut files = Vec::new();
    let mut blobs = Vec::new();
    for entry in entries {
        files.extend(entry.files.iter().map(|(f, _)| f.as_str()));
        blobs.extend(entry.blobs.iter().map(String::as_str));
    }
    (files, blobs)
}

/// What is at `name` below the open directory `dir`, read without
/// following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Missing,
    Dir,
    Link,
    /// A regular file.
    File,
    /// Anything else: a FIFO, a socket, a device.
    Other,
}

fn found_at(dir: &File, name: &OsStr) -> io::Result<Found> {
    match std::fs::symlink_metadata(tree::child_path(dir, name)) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(Found::Link),
        Ok(meta) if meta.is_dir() => Ok(Found::Dir),
        Ok(meta) if meta.is_file() => Ok(Found::File),
        Ok(_) => Ok(Found::Other),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Found::Missing),
        Err(err) => Err(err),
    }
}

/// Where a destination stands once the round removed what lunar wrote in
/// the previous one.
enum Destination {
    /// Missing, or removed first: lunar creates it.
    Free,
    /// A directory that stays, open.
    Dir(File),
    /// The part of the path in the way, and why.
    Refused(String, &'static str),
}

/// Walks `path` below the feature directory `feature` without following a
/// link, as the paths of `removed` are gone. `shown` names a path below
/// the feature directory in an error.
fn destination(
    feature: &File,
    path: &str,
    removed: &BTreeSet<&str>,
    shown: &dyn Fn(&str) -> String,
) -> Result<Destination> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut dir = feature
        .try_clone()
        .with_context(|| format!("cannot walk to {}", shown(path)))?;
    for (index, part) in parts.iter().enumerate() {
        let walked = parts[..=index].join("/");
        if removed.contains(walked.as_str()) {
            return Ok(Destination::Free);
        }
        let last = index + 1 == parts.len();
        let name = OsStr::new(part);
        let found =
            found_at(&dir, name).with_context(|| format!("cannot read {}", shown(&walked)))?;
        match found {
            Found::Missing => return Ok(Destination::Free),
            Found::Link => {
                return Ok(Destination::Refused(
                    walked,
                    "is a link, and lunar writes without following a link",
                ));
            }
            Found::File | Found::Other if last => {
                return Ok(Destination::Refused(walked, "already exists"));
            }
            Found::File | Found::Other => {
                return Ok(Destination::Refused(walked, "is not a directory"));
            }
            Found::Dir => {
                dir = tree::open_child(&dir, name, true)
                    .with_context(|| format!("cannot open {}", shown(&walked)))?;
                if last {
                    return Ok(Destination::Dir(dir));
                }
            }
        }
    }
    Ok(Destination::Dir(dir))
}

/// The staged directory of feature `id` below `src` for the check before a
/// round writes: `lunar/` and each part of the ID walked without following
/// a link, or why it cannot be reached that way (a link, something that is
/// not a directory, nothing).
fn reach_feature_dir(src: &Path, id: &str) -> Result<std::result::Result<File, String>> {
    let mut dir = tree::open_dir(src).with_context(|| format!("cannot open {}", src.display()))?;
    let mut walked = String::new();
    for part in std::iter::once(LUNAR_DIR).chain(tree_dir(id).split('/')) {
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(part);
        let name = OsStr::new(part);
        let found = found_at(&dir, name).with_context(|| format!("cannot read {walked}"))?;
        let why = match found {
            Found::Dir => {
                dir = tree::open_child(&dir, name, true)
                    .with_context(|| format!("cannot open {walked}"))?;
                continue;
            }
            Found::Link => "is a link, and lunar writes without following a link",
            Found::File | Found::Other => "is not a directory",
            Found::Missing => "is gone; staging made it",
        };
        return Ok(Err(format!("{walked} {why}")));
    }
    Ok(Ok(dir))
}

/// Whether the open directory `dir`, at `path` below a feature directory,
/// holds an entry other than the paths of `removed`. Names compare as
/// exact bytes: lunar writes only names it has as Rust strings, so a name
/// that is not UTF-8 is never one of them.
fn holds_foreign(dir: &File, path: &str, removed: &BTreeSet<&str>) -> io::Result<bool> {
    Ok(tree::list_at(dir)?
        .into_iter()
        .any(|(entry, _)| match entry.to_str() {
            Some(name) => !removed.contains(format!("{path}/{name}").as_str()),
            None => true,
        }))
}

/// Checks every destination of the round before anything is written:
/// `lunar/` and each part of every feature ID are directories, not links;
/// what lunar wrote in the previous round can be removed (nothing else is
/// in its directories, nothing changed its kind: a regular file is still
/// one, a directory still one); every file goes where nothing is; no link
/// is on the way; and a blob directory lunar did not make holds nothing but
/// what lunar wrote into it in the previous round, which the round removes
/// first. Any problem is `build.embed_incomplete`, each line naming the
/// path, the feature and its embed plugin, and the staged tree is as it
/// was.
fn check_destinations(input: &EmbedInput, validated: &[Validated], owned: &Owned) -> Result<()> {
    let mut problems = Vec::new();
    for target in input.targets {
        let id = &target.id;
        let by = format!("feature {id}, embed plugin {}", target.plugin);
        let mut found = Vec::new();
        check_target(input, validated, owned, target, &mut found)
            .with_context(|| format!("cannot check where the round writes ({by})"))?;
        problems.extend(found.into_iter().map(|line| format!("{line} ({by})")));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(embed_incomplete(problems))
    }
}

/// The destination problems of one target, for [`check_destinations`].
fn check_target(
    input: &EmbedInput,
    validated: &[Validated],
    owned: &Owned,
    target: &EmbedTarget,
    problems: &mut Vec<String>,
) -> Result<()> {
    let id = &target.id;
    let shown = |path: &str| format!("{LUNAR_DIR}/{}/{path}", tree_dir(id));
    let feature = match reach_feature_dir(input.src, id)? {
        Ok(dir) => dir,
        Err(why) => {
            problems.push(format!(
                "{why}; lunar writes generated entries only below the directories it staged"
            ));
            return Ok(());
        }
    };
    let previous = owned.0.get(id).map(Vec::as_slice).unwrap_or_default();
    let removed: BTreeSet<&str> = previous.iter().map(|p| p.path.as_str()).collect();
    for item in previous {
        let (parent, name) = match open_parent(&feature, &item.path, false, &mut Vec::new()) {
            Ok(found) => found,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            // A link or something that is not a directory on the way.
            Err(err) if tree::in_the_way(&err) => {
                problems.push(format!(
                    "cannot reach {} without following a link: {err}",
                    shown(&item.path)
                ));
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("cannot reach {}", shown(&item.path)));
            }
        };
        let name = OsStr::new(name);
        let found = found_at(&parent, name)
            .with_context(|| format!("cannot read {}", shown(&item.path)))?;
        match (found, item.dir) {
            (Found::Missing, _) | (Found::File, false) => {}
            (Found::Dir, true) => {
                let dir = tree::open_child(&parent, name, true)
                    .with_context(|| format!("cannot open {}", shown(&item.path)))?;
                if holds_foreign(&dir, &item.path, &removed)
                    .with_context(|| format!("cannot list {}", shown(&item.path)))?
                {
                    problems.push(format!(
                        "{} holds files that lunar did not write; it removes only what it wrote in the previous round",
                        shown(&item.path)
                    ));
                }
            }
            (Found::Dir, false) => problems.push(format!(
                "{} is a directory now; lunar wrote a file there in the previous round",
                shown(&item.path)
            )),
            (Found::Link | Found::Other, false) => problems.push(format!(
                "{} is no longer the regular file lunar wrote in the previous round; lunar removes only what it wrote",
                shown(&item.path)
            )),
            (Found::File | Found::Link | Found::Other, true) => problems.push(format!(
                "{} is no longer the directory lunar made in the previous round",
                shown(&item.path)
            )),
        }
    }
    let (files, _) = target_writes(target, validated);
    for path in files {
        match destination(&feature, path, &removed, &shown)? {
            Destination::Free => {}
            Destination::Dir(_) => problems.push(format!(
                "{} is a directory; lunar writes the generated file {} only where nothing is",
                shown(path),
                shown(path)
            )),
            Destination::Refused(at, why) => problems.push(format!(
                "{} {why}; lunar writes the generated file {} only where nothing is",
                shown(&at),
                shown(path)
            )),
        }
    }
    let Some(blob_dir) = &target.blob_dir else {
        return Ok(());
    };
    match destination(&feature, blob_dir, &removed, &shown)? {
        Destination::Free => {}
        // One lunar did not make: the round first removes what lunar
        // wrote into it in the previous round, as `write_feature` does.
        Destination::Dir(dir) => {
            if holds_foreign(&dir, blob_dir, &removed)
                .with_context(|| format!("cannot list {}", shown(blob_dir)))?
            {
                problems.push(format!(
                    "the blob directory {} already holds files or directories that lunar did not write",
                    shown(blob_dir)
                ));
            }
        }
        Destination::Refused(at, why) => problems.push(format!(
            "{} {why}; lunar makes the blob directory {} only where nothing is",
            shown(&at),
            shown(blob_dir)
        )),
    }
    Ok(())
}

/// Writes the round from the checked results: every destination of every
/// target is checked before the first write, so `build.embed_incomplete`
/// leaves the staged tree as it was; what fails during the writes (I/O,
/// or the tree changed meanwhile) is a plain error.
fn write_round(input: &EmbedInput, validated: &[Validated], owned: &mut Owned) -> Result<()> {
    check_destinations(input, validated, owned)?;
    write_all(input, validated, owned)
}

/// Writes every target of the round from the checked results.
fn write_all(input: &EmbedInput, validated: &[Validated], owned: &mut Owned) -> Result<()> {
    for target in input.targets {
        let mut files: Vec<(&str, &[u8])> = Vec::new();
        let mut blobs: Vec<(&str, &[u8])> = Vec::new();
        for entry in validated
            .iter()
            .flat_map(|v| v.entries.iter())
            .filter(|e| e.feature == target.id)
        {
            files.extend(entry.files.iter().map(|(f, b)| (f.as_str(), b.as_slice())));
            for blob in &entry.blobs {
                let module = input
                    .consumer
                    .modules
                    .iter()
                    .find(|m| m.name == *blob)
                    .context("a checked blob names a signed module")?;
                blobs.push((module.name.as_str(), module.zst.as_slice()));
            }
        }
        write_feature(input.src, target, &files, &blobs, owned)?;
    }
    Ok(())
}

/// The open parent directory of `path` below the feature directory
/// `feature` and the last part of `path`, walked without following a link.
/// With `create`, a missing directory on the way is made and recorded in
/// `made`.
fn open_parent<'p>(
    feature: &File,
    path: &'p str,
    create: bool,
    made: &mut Vec<OwnedPath>,
) -> io::Result<(File, &'p str)> {
    let (dirs, last) = match path.rsplit_once('/') {
        Some((dirs, last)) => (Some(dirs), last),
        None => (None, path),
    };
    let mut dir = feature.try_clone()?;
    let mut walked = String::new();
    for part in dirs.into_iter().flat_map(|d| d.split('/')) {
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(part);
        let name = OsStr::new(part);
        dir = match tree::open_child(&dir, name, true) {
            Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                tree::make_dir_at(&dir, name, 0o755)?;
                made.push(OwnedPath {
                    path: walked.clone(),
                    dir: true,
                });
                tree::open_child(&dir, name, true)?
            }
            other => other?,
        };
    }
    Ok((dir, last))
}

/// Writes one target: removes what lunar wrote into it in the previous
/// round, creates each file of `files` anew, creates the blob directory
/// and writes `blobs` (module name and blob bytes) into it, all below a
/// descriptor of the feature's staged directory. `owned` keeps what this
/// round wrote, as it goes.
fn write_feature(
    src: &Path,
    target: &EmbedTarget,
    files: &[(&str, &[u8])],
    blobs: &[(&str, &[u8])],
    owned: &mut Owned,
) -> Result<()> {
    let id = &target.id;
    let feature = open_feature_dir(src, id)?;
    let shown = |path: &str| format!("{LUNAR_DIR}/{}/{path}", tree_dir(id));
    let previous = owned.0.remove(id).unwrap_or_default();
    // Removed in reverse order: files before the directories that hold them.
    for item in previous.iter().rev() {
        let (parent, name) = match open_parent(&feature, &item.path, false, &mut Vec::new()) {
            Ok(found) => found,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot reach {}", shown(&item.path)));
            }
        };
        match tree::remove_at(&parent, OsStr::new(name), item.dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot remove {}", shown(&item.path)));
            }
        }
    }
    let written = owned.0.entry(id.clone()).or_default();
    for (path, bytes) in files {
        let mut made = Vec::new();
        let (parent, name) = open_parent(&feature, path, true, &mut made)
            .with_context(|| format!("cannot reach {} without following a link", shown(path)))?;
        written.extend(made);
        let mut file = tree::create_new_at(&parent, OsStr::new(name), 0o644).map_err(|err| {
            anyhow::Error::new(io::Error::new(
                err.kind(),
                format!(
                    "cannot create {}: {err}; lunar writes a generated file only where nothing is",
                    shown(path)
                ),
            ))
        })?;
        written.push(OwnedPath {
            path: path.to_string(),
            dir: false,
        });
        file.write_all(bytes)
            .with_context(|| format!("cannot write {}", shown(path)))?;
    }
    let Some(blob_dir) = &target.blob_dir else {
        return Ok(());
    };
    let mut made = Vec::new();
    let (parent, name) = open_parent(&feature, blob_dir, true, &mut made)
        .with_context(|| format!("cannot reach {} without following a link", shown(blob_dir)))?;
    written.extend(made);
    let name = OsStr::new(name);
    let made = match tree::make_dir_at(&parent, name, 0o755) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
        Err(err) => {
            return Err(err).with_context(|| format!("cannot create {}", shown(blob_dir)));
        }
    };
    let dir = tree::open_child(&parent, name, true)
        .with_context(|| format!("cannot open {} without following a link", shown(blob_dir)))?;
    if made {
        written.push(OwnedPath {
            path: blob_dir.clone(),
            dir: true,
        });
    } else if !tree::list_at(&dir)?.is_empty() {
        // One lunar did not make: an empty directory may stay, as nothing
        // of it is replaced; it is not lunar's to remove later. When the
        // round was checked it held nothing but lunar's blobs of the
        // previous round, removed above.
        anyhow::bail!(
            "the blob directory {} changed while lunar wrote the round",
            shown(blob_dir)
        );
    }
    for (module, bytes) in blobs {
        let file_name = format!("{module}{BLOB_SUFFIX}");
        let path = format!("{blob_dir}/{file_name}");
        let mut file = tree::create_new_at(&dir, OsStr::new(&file_name), 0o644)
            .with_context(|| format!("cannot create {}", shown(&path)))?;
        written.push(OwnedPath {
            path: path.clone(),
            dir: false,
        });
        file.write_all(bytes)
            .with_context(|| format!("cannot write {}", shown(&path)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::index::VendorIndex;
    use crate::infra::home::Home;
    use crate::plugin::Origin;
    use crate::plugin::keys::Registry;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-embed-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, bytes: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn target(id: &str, vendor: &str, generated: &[&str], incbin: &[(&str, &str)]) -> EmbedTarget {
        let generated: Vec<String> = generated.iter().map(|s| s.to_string()).collect();
        let (parsed, problems) = generated::parse(&generated);
        assert!(problems.is_empty(), "{problems:?}");
        EmbedTarget {
            id: id.to_string(),
            vendor: vendor.to_string(),
            plugin: if vendor == "lunar-x" { "xemb" } else { "emb" }.to_string(),
            mode: FeatureMode::Builtin,
            generated,
            files: parsed.files,
            blob_dir: parsed.blob_dir,
            incbin: incbin
                .iter()
                .map(|(s, m)| (s.to_string(), m.to_string()))
                .collect(),
            inventory: vec!["Kbuild".to_string(), "swap.c".to_string()],
        }
    }

    fn module(name: &str) -> SignedModule {
        SignedModule {
            name: name.to_string(),
            group: "groups/demo/wifi".to_string(),
            raw_sha256: "r".repeat(64),
            sha256: "s".repeat(64),
            size: 10,
            zst: format!("zstd frame of {name}").into_bytes(),
        }
    }

    fn plugin(name: &str, vendor: &str) -> Plugin {
        let text = format!(
            "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"embed\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
        );
        crate::plugin::discover::parse(
            &PathBuf::from("/vendor/plugins").join(name),
            text,
            Origin::Vendor {
                id: "lunar".to_string(),
                owner: vendor.to_string(),
                url: "https://example.com/v.git".to_string(),
                path: format!("plugins/{name}"),
                commit: "0".repeat(40),
            },
        )
        .unwrap()
    }

    const BLOBS_S: &str = "#include <linux/stringify.h>\n\t.section .rodata, \"a\"\nlunar_swap_blob_net0_start:\n\t.incbin __stringify(BLOBS/net0.ko.zst)\n";
    const TABLE_H: &str = "/* table */\n#include <linux/types.h>\n";

    /// The targets of the unit tests: `core/swap` (blob directory, its
    /// `blobs.S` bound to `BLOBS`) and `core/plain` of lunar, `oems/x/b` of
    /// lunar-x.
    struct Fixture {
        targets: Vec<EmbedTarget>,
        consumer: Consumer,
        keys: CheckedKeys,
        root: PathBuf,
        src: PathBuf,
        logs: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            Fixture::data().at(&scratch(name))
        }

        /// The fixture without a directory of its own ([`Fixture::at`]).
        fn data() -> Fixture {
            Fixture {
                targets: vec![
                    target(
                        "core/swap",
                        "lunar",
                        &["blobs/", "blobs.S", "table.h"],
                        &[("blobs.S", "BLOBS")],
                    ),
                    target("core/plain", "lunar", &["p.h"], &[]),
                    target("oems/x/b", "lunar-x", &["x.h"], &[]),
                ],
                consumer: Consumer {
                    groups: vec![HookGroup {
                        id: "groups/demo/wifi".to_string(),
                        name: Some("wifi".to_string()),
                        vendor: "qcom".to_string(),
                        members: Some(vec!["net0".to_string(), "wifi".to_string()]),
                        providers: Some(vec!["hwid".to_string()]),
                    }],
                    modules: vec![module("net0"), module("wifi")],
                    facts: Some(b"{\"schema_version\":1}".to_vec()),
                },
                keys: CheckedKeys::default(),
                root: PathBuf::new(),
                src: PathBuf::new(),
                logs: PathBuf::new(),
            }
        }

        /// The fixture with its files below `root`.
        fn at(mut self, root: &Path) -> Fixture {
            self.root = root.to_path_buf();
            self.src = root.join("src");
            self.logs = root.join("logs");
            self
        }

        fn input(&self, round: u32) -> EmbedInput<'_> {
            EmbedInput {
                round,
                build: HookBuild {
                    branch: "android14-6.1".to_string(),
                    ..HookBuild::default()
                },
                keys: &self.keys,
                targets: &self.targets,
                consumer: &self.consumer,
                src: &self.src,
                logs: &self.logs,
            }
        }

        /// A run directory holding `files`, relative to it.
        fn run(&self, files: &[(&str, &[u8])]) -> PathBuf {
            let run = self.root.join("run");
            let _ = fs::remove_dir_all(&run);
            fs::create_dir_all(&run).unwrap();
            for (path, bytes) in files {
                write(&run.join(path), bytes);
            }
            run
        }

        /// The staged directory of each target, with what staging wrote.
        fn stage(&self) {
            for t in &self.targets {
                let dir = self.root.join("src/lunar").join(&t.id);
                fs::create_dir_all(&dir).unwrap();
                for item in &t.inventory {
                    write(&dir.join(item), "staged");
                }
            }
        }
    }

    /// `validate` of `text` from `plugin` (vendor `vendor`) in `round`.
    fn check(
        fx: &Fixture,
        round: u32,
        vendor: &str,
        gets_modules: bool,
        text: &str,
        run: &Path,
    ) -> Result<Validated> {
        let result: HookResult = serde_json::from_str(text).unwrap();
        validate(
            &plugin("emb", vendor),
            &fx.input(round),
            gets_modules,
            result,
            run,
        )
    }

    fn failure<T: std::fmt::Debug>(result: Result<T>) -> (Option<&'static str>, String, u8) {
        let err = result.unwrap_err();
        let report = crate::infra::error::error_report(&err);
        (
            crate::infra::error::explicit_code(&err),
            format!("{err:#}"),
            report.exit_code,
        )
    }

    fn assert_failed<T: std::fmt::Debug>(result: Result<T>, wanted: &str) {
        let (code, text, exit) = failure(result);
        assert_eq!(code, Some("plugin.hook_failed"), "{wanted}: {text}");
        assert_eq!(exit, crate::infra::report::EXIT_FAILURE, "{text}");
        assert!(
            text.contains("plugin emb (vendor:lunar): the embed hook failed"),
            "{text}"
        );
        assert!(text.contains(wanted), "{wanted}: {text}");
    }

    fn assert_incomplete<T: std::fmt::Debug>(result: Result<T>, wanted: &str) {
        let (code, text, exit) = failure(result);
        assert_eq!(code, Some("build.embed_incomplete"), "{wanted}: {text}");
        assert_eq!(exit, crate::infra::report::EXIT_CONFIG, "{text}");
        assert!(text.contains(wanted), "{wanted}: {text}");
    }

    fn swap_files() -> Vec<(&'static str, &'static [u8])> {
        vec![
            ("files/core/swap/blobs.S", BLOBS_S.as_bytes()),
            ("files/core/swap/table.h", TABLE_H.as_bytes()),
            ("files/core/plain/p.h", b"/* p */\n"),
        ]
    }

    const GOOD: &str = r#"{"schema_version": 2, "embed": [
        {"feature": "core/swap", "files": ["blobs.S", "table.h"], "blobs": ["net0"]},
        {"feature": "core/plain", "files": ["p.h"]}], "record": {"n": 1}}"#;

    #[test]
    fn a_result_writes_only_generated_files_of_its_vendors_selected_features() {
        let fx = Fixture::new("targets");
        let run = fx.run(&swap_files());
        let ok = check(&fx, 2, "lunar", true, GOOD, &run).unwrap();
        assert_eq!(
            ok.entries[0].files[0],
            ("blobs.S".to_string(), BLOBS_S.as_bytes().to_vec())
        );
        assert_eq!(ok.entries[0].blobs, ["net0"]);
        assert_eq!(ok.record, Some(serde_json::json!({"n": 1})));
        for (entry, wanted) in [
            (
                r#"{"feature": "core/plain", "files": ["other.h"]}"#,
                "it writes other.h into core/plain, which is not a generated file",
            ),
            (
                r#"{"feature": "core/swap", "files": ["blobs"]}"#,
                "it writes blobs into core/swap, which is not a generated file",
            ),
            (
                r#"{"feature": "oems/x/b", "files": ["x.h"]}"#,
                "it writes oems/x/b, which names plugin xemb; an embed plugin writes only the selected builtin features that name it",
            ),
            (
                r#"{"feature": "core/none", "files": ["x.h"]}"#,
                "it writes core/none, which is not a selected builtin feature with generated entries that names plugin emb",
            ),
            (
                r#"{"feature": "core/plain", "files": ["p.h"]}, {"feature": "core/plain", "files": ["p.h"]}"#,
                "it lists feature core/plain twice",
            ),
            (
                r#"{"feature": "core/plain", "files": ["p.h", "p.h"]}"#,
                "it lists p.h of core/plain twice",
            ),
            (
                r#"{"feature": "core/swap", "blobs": ["nope"]}"#,
                "it asks for the blob nope, which is not a module of its context",
            ),
            (
                r#"{"feature": "core/swap", "blobs": ["net0", "net0"]}"#,
                "it asks for the blob net0 twice",
            ),
            (
                r#"{"feature": "core/plain", "blobs": ["net0"]}"#,
                "it asks for the blob net0 in core/plain, which has no blob directory",
            ),
        ] {
            let text = format!(r#"{{"schema_version": 2, "embed": [{entry}]}}"#);
            assert_failed(check(&fx, 2, "lunar", true, &text, &run), wanted);
        }
        // A plugin without the modules in its context asks for none.
        assert_failed(
            check(&fx, 2, "lunar", false, GOOD, &run),
            "it asks for the blob net0, which is not a module of its context",
        );
        // Other stages' fields, and errors.
        for (text, wanted) in [
            (
                r#"{"schema_version": 2, "select": ["core/a"]}"#,
                "it answered select, which only the plan hook answers",
            ),
            (
                r#"{"schema_version": 2, "options": {}}"#,
                "it answered options, which only the configure hook answers",
            ),
        ] {
            assert_failed(check(&fx, 2, "lunar", true, text, &run), wanted);
        }
        let (code, text, _) = failure(check(
            &fx,
            2,
            "lunar",
            true,
            r#"{"schema_version": 2, "errors": ["no"]}"#,
            &run,
        ));
        assert_eq!(code, Some("plugin.hook_rejected"), "{text}");
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn round_1_asks_for_no_blobs_and_records_nothing() {
        let fx = Fixture::new("round1");
        let mut fx = fx;
        fx.consumer.modules.clear();
        fx.consumer.facts = None;
        let run = fx.run(&swap_files());
        let placeholders = r#"{"schema_version": 2, "embed": [
            {"feature": "core/swap", "files": ["blobs.S", "table.h"]}]}"#;
        // The placeholder assembly has no .incbin.
        let run = {
            write(
                &run.join("files/core/swap/blobs.S"),
                "#include <linux/stringify.h>\n",
            );
            run
        };
        assert!(check(&fx, 1, "lunar", true, placeholders, &run).is_ok());
        assert_failed(
            check(
                &fx,
                1,
                "lunar",
                true,
                r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "blobs": ["net0"]}]}"#,
                &run,
            ),
            "it asks for the blob net0 in round 1",
        );
        assert_failed(
            check(
                &fx,
                1,
                "lunar",
                true,
                r#"{"schema_version": 2, "embed": [], "record": {}}"#,
                &run,
            ),
            "it answered record in round 1",
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn the_lint_binds_every_incbin_to_a_blob_the_result_asks_for() {
        let fx = Fixture::new("lint");
        let swap = |blobs_s: &str, table: &str| {
            fx.run(&[
                ("files/core/swap/blobs.S", blobs_s.as_bytes()),
                ("files/core/swap/table.h", table.as_bytes()),
            ])
        };
        let both = r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"], "blobs": ["net0"]}]}"#;
        let incbin = |operand: &str| format!("#include <linux/stringify.h>\n\t.incbin {operand}\n");
        let ok = incbin("__stringify(BLOBS/net0.ko.zst)");
        assert!(check(&fx, 2, "lunar", true, both, &swap(&ok, TABLE_H)).is_ok());
        for (blobs_s, table, wanted) in [
            // An .incbin of a file the result does not ask for.
            (
                incbin("__stringify(BLOBS/wifi.ko.zst)") + &ok,
                TABLE_H.to_string(),
                "files/core/swap/blobs.S:2: .incbin __stringify(BLOBS/wifi.ko.zst) is not __stringify(BLOBS/<module>.ko.zst) of a blob the result asks for",
            ),
            // The right file name under another macro or directory.
            (
                incbin("__stringify(OTHER/net0.ko.zst)"),
                TABLE_H.to_string(),
                ".incbin __stringify(OTHER/net0.ko.zst) is not",
            ),
            (
                incbin("__stringify(BLOBS/sub/net0.ko.zst)"),
                TABLE_H.to_string(),
                ".incbin __stringify(BLOBS/sub/net0.ko.zst) is not",
            ),
            (
                incbin("\"blobs/net0.ko.zst\""),
                TABLE_H.to_string(),
                ".incbin \"blobs/net0.ko.zst\" is not",
            ),
            (
                ok.replace(".incbin", ".INCBIN") + &incbin("x"),
                TABLE_H.to_string(),
                ".incbin x is not",
            ),
            // A requested module without, or with two, .incbin.
            (
                "#include <linux/stringify.h>\n".to_string(),
                TABLE_H.to_string(),
                "its files include it 0 times",
            ),
            (
                ok.clone() + "\t.incbin __stringify(BLOBS/net0.ko.zst)\n",
                TABLE_H.to_string(),
                "its files include it 2 times",
            ),
            // An .incbin outside the bound assembly source.
            (
                ok.clone(),
                format!("{TABLE_H}asm(\".incbin \\\"x\\\"\");\n"),
                "the file is no generated assembly source whose object binds the blob directory macro",
            ),
            // Paths with '..' or from '/'.
            (
                ok.clone(),
                "#include \"../secret.h\"\n".to_string(),
                "#include \"../secret.h\" names a path with '..' or from '/'",
            ),
            (
                ok.clone(),
                "#  include </etc/x.h>\n".to_string(),
                "names a path with '..' or from '/'",
            ),
            (
                ok.clone() + "\t.include \"../a.s\"\n",
                TABLE_H.to_string(),
                ".include \"../a.s\" names a path with '..'",
            ),
            (
                incbin("__stringify(BLOBS/../net0.ko.zst)"),
                TABLE_H.to_string(),
                "names a path with '..'",
            ),
            // Text only.
            (
                ok.clone(),
                "a\0b\n".to_string(),
                "files/core/swap/table.h holds a NUL character",
            ),
        ] {
            assert_failed(
                check(&fx, 2, "lunar", true, both, &swap(&blobs_s, &table)),
                wanted,
            );
        }
        let run = swap(&ok, TABLE_H);
        write(&run.join("files/core/swap/table.h"), [0xff, 0xfe]);
        assert_failed(
            check(&fx, 2, "lunar", true, both, &run),
            "files/core/swap/table.h is not UTF-8",
        );
        write(
            &run.join("files/core/swap/table.h"),
            "x".repeat(FILE_LIMIT as usize + 1),
        );
        assert_failed(
            check(&fx, 2, "lunar", true, both, &run),
            "files/core/swap/table.h: larger than 1048576 bytes",
        );
        fs::remove_file(run.join("files/core/swap/table.h")).unwrap();
        assert_failed(
            check(&fx, 2, "lunar", true, both, &run),
            "it wrote no files/core/swap/table.h",
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn a_feature_takes_at_most_4_mib_of_files() {
        let mut fx = Fixture::new("feature-limit");
        let names = ["a.h", "b.h", "c.h", "d.h", "e.h"];
        fx.targets = vec![target("core/big", "lunar", &names, &[])];
        let big = "x".repeat(FILE_LIMIT as usize);
        let files: Vec<(String, &[u8])> = names
            .iter()
            .map(|n| (format!("files/core/big/{n}"), big.as_bytes()))
            .collect();
        let files: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        let run = fx.run(&files);
        let text = r#"{"schema_version": 2, "embed": [{"feature": "core/big", "files": ["a.h", "b.h", "c.h", "d.h", "e.h"]}]}"#;
        assert_failed(
            check(&fx, 2, "lunar", false, text, &run),
            "its files of core/big hold 5242880 bytes, more than 4194304",
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn files_and_the_log_are_read_below_the_run_directory_without_links() {
        let fx = Fixture::new("links");
        let elsewhere = fx.root.join("elsewhere");
        let text =
            r#"{"schema_version": 2, "embed": [{"feature": "core/plain", "files": ["p.h"]}]}"#;
        // A link at `files`, at each part of the feature ID and at the file;
        // the link's target holds what a plain file would.
        for (link, target_rel) in [
            ("files", "files"),
            ("files/core", "files/core"),
            ("files/core/plain", "files/core/plain"),
            ("files/core/plain/p.h", "files/core/plain/p.h"),
        ] {
            let run = fx.run(&[]);
            let _ = fs::remove_dir_all(&elsewhere);
            write(&elsewhere.join("files/core/plain/p.h"), "/* p */\n");
            let parent = run.join(link).parent().unwrap().to_path_buf();
            fs::create_dir_all(&parent).unwrap();
            symlink(elsewhere.join(target_rel), run.join(link)).unwrap();
            // The same tree without the link passes.
            assert!(fs::read(run.join("files/core/plain/p.h")).is_ok(), "{link}");
            let err = check(&fx, 2, "lunar", false, text, &run);
            let (code, message, _) = failure(err);
            assert_eq!(code, Some("plugin.hook_failed"), "{link}: {message}");
            assert!(
                message.contains("files/core/plain/p.h"),
                "{link}: {message}"
            );
        }
        let run = fx.run(&[("files/core/plain/p.h", b"/* p */\n")]);
        assert!(check(&fx, 2, "lunar", false, text, &run).is_ok());
        // The log: a link fails, a plain JSON file is copied.
        let logs = fx.root.join("logs");
        let emb = plugin("emb", "lunar");
        write(&elsewhere.join("log.json"), "{}");
        symlink(elsewhere.join("log.json"), run.join("log.json")).unwrap();
        assert_failed(
            copy_log(&emb, &run, &logs, 2),
            "log.json: not a regular file",
        );
        fs::remove_file(run.join("log.json")).unwrap();
        write(&run.join("log.json"), "not json");
        assert_failed(copy_log(&emb, &run, &logs, 2), "log.json is not JSON");
        write(&run.join("log.json"), "{\"a\": 1}");
        let log = copy_log(&emb, &run, &logs, 2).unwrap().unwrap();
        assert_eq!(log.file, logs.join("emb.embed-2.json"));
        assert_eq!(fs::read(&log.file).unwrap(), b"{\"a\": 1}");
        assert_eq!(log.sha256, sha256_hex(b"{\"a\": 1}"));
        fs::remove_file(run.join("log.json")).unwrap();
        assert_eq!(copy_log(&emb, &run, &logs, 1).unwrap(), None);
        let _ = fs::remove_dir_all(&fx.root);
    }

    fn validated(plugin: &str, vendor: &str, entries: &[(&str, &[&str], &[&str])]) -> Validated {
        Validated {
            plugin: plugin.to_string(),
            from: "vendor:lunar".to_string(),
            vendor: vendor.to_string(),
            entries: entries
                .iter()
                .map(|(feature, files, blobs)| ValidEntry {
                    feature: feature.to_string(),
                    files: files.iter().map(|f| (f.to_string(), Vec::new())).collect(),
                    blobs: blobs.iter().map(|b| b.to_string()).collect(),
                })
                .collect(),
            record: None,
            warnings: Vec::new(),
            log: None,
        }
    }

    #[test]
    fn every_generated_file_and_signed_module_is_written_exactly_once() {
        let fx = Fixture::new("cross");
        let all: &[(&str, &[&str], &[&str])] = &[
            ("core/swap", &["blobs.S", "table.h"], &["net0", "wifi"]),
            ("core/plain", &["p.h"], &[]),
        ];
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        assert!(cross_check(&fx.input(2), &[validated("emb", "lunar", all), x.clone()]).is_ok());
        // A generated file missing, in round 1 and in round 2.
        let short: &[(&str, &[&str], &[&str])] = &[
            ("core/swap", &["blobs.S"], &["net0", "wifi"]),
            ("core/plain", &["p.h"], &[]),
        ];
        let mut round1 = Fixture::new("cross1");
        round1.consumer = Consumer::default();
        for (fx, round) in [(&round1, 1), (&fx, 2)] {
            assert_incomplete(
                cross_check(
                    &fx.input(round),
                    &[validated("emb", "lunar", short), x.clone()],
                ),
                &format!(
                    "round {round}: no embed result writes core/swap/table.h, a generated file of the selected feature core/swap, which names plugin emb"
                ),
            );
        }
        // Two results writing one path, or asking for one module.
        let twice = validated("other", "lunar", &[("core/plain", &["p.h"], &["wifi"])]);
        let (_, text, _) = failure(cross_check(
            &fx.input(2),
            &[validated("emb", "lunar", all), x.clone(), twice],
        ));
        assert!(
            text.contains("round 2: core/plain/p.h is written by emb and other"),
            "{text}"
        );
        assert!(
            text.contains("round 2: the blob of wifi is asked for by emb and other"),
            "{text}"
        );
        // A signed module nobody asks for.
        let partial: &[(&str, &[&str], &[&str])] = &[
            ("core/swap", &["blobs.S", "table.h"], &["net0"]),
            ("core/plain", &["p.h"], &[]),
        ];
        assert_incomplete(
            cross_check(&fx.input(2), &[validated("emb", "lunar", partial), x]),
            "round 2: no embed result asks for the blob of wifi (group groups/demo/wifi), a module lunar signed for this build",
        );
        let _ = fs::remove_dir_all(&fx.root);
        let _ = fs::remove_dir_all(&round1.root);
    }

    fn env_for<'a>(home: &'a Home, index: &'a VendorIndex, registry: &'a Registry) -> HookEnv<'a> {
        HookEnv {
            home,
            index,
            registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        }
    }

    #[test]
    fn the_consumer_gets_the_groups_of_another_repository_only_in_its_scope() {
        let base =
            std::env::temp_dir().join(format!("lunar-embed-group-repos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"public\"\nbranches = [\"*\"]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n"
            )
        };
        let embed = "name = \"p\"\nschema = 1\nversion = \"1\"\nhooks = [\"embed\"]\n\n[entry]\nexec = [\"run.sh\"]\n";
        let (lunar, acme) = (base.join("lunar"), base.join("acme"));
        write(
            &lunar.join("vendor.toml"),
            vendor_toml("lunar", "", "plugins = [\"plugins/p\"]\n"),
        );
        write(&lunar.join("plugins/p/plugin.toml"), embed);
        write(
            &acme.join("vendor.toml"),
            vendor_toml(
                "acme",
                "acme",
                "members = [\"acme/oem\"]\nrequires = [\"lunar\"]\n",
            ),
        );
        write(
            &acme.join("acme/oem/vendor.toml"),
            vendor_toml("acme-oem", "acme/oem", "requires = [\"acme\"]\n"),
        );
        let index = VendorIndex::compose(vec![
            VendorIndex::part_from_dir(&lunar).unwrap(),
            VendorIndex::part_from_dir(&acme).unwrap(),
        ])
        .unwrap()
        .unwrap();
        let dir = lunar.join("plugins/p");
        let plugin = crate::plugin::discover::parse(
            &dir,
            embed.to_string(),
            Origin::Vendor {
                id: "lunar".to_string(),
                owner: "lunar".to_string(),
                url: "https://example.com/v.git".to_string(),
                path: "plugins/p".to_string(),
                commit: "0".repeat(40),
            },
        )
        .unwrap();
        let registry = Registry::default();
        let home = Home::new(base.join("home"));
        let env = env_for(&home, &index, &registry);
        let keys = CheckedKeys::default();
        let group = |id: &str, vendor: &str| HookGroup {
            id: id.to_string(),
            name: Some("g".to_string()),
            vendor: vendor.to_string(),
            ..HookGroup::default()
        };
        let context = |groups: Vec<HookGroup>| {
            let consumer = Consumer {
                groups,
                ..Consumer::default()
            };
            let input = EmbedInput {
                round: 1,
                build: HookBuild::default(),
                keys: &keys,
                targets: &[],
                consumer: &consumer,
                src: &base,
                logs: &base,
            };
            context_of(&env, &plugin, &input, true)
        };
        // acme requires lunar: lunar's plugin gets acme's group.
        let ids: Vec<String> = context(vec![group("groups/g", "lunar"), group("acme/g", "acme")])
            .unwrap()
            .groups
            .unwrap()
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, ["groups/g", "acme/g"]);
        // acme's member does not: the plugin would miss modules it must
        // embed, so it does not run.
        let err = context(vec![group("acme/oem/g", "acme-oem")]).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "module group acme/oem/g of vendor acme-oem is outside the scope of embed plugin p"
            ),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn entries_never_replace_what_staging_wrote_and_targets_are_builtin() {
        let mut fx = Fixture::new("inventory");
        let index = VendorIndex::default();
        let registry = Registry::default();
        let home = Home::new(fx.root.join("home"));
        let env = env_for(&home, &index, &registry);
        let mut owned = Owned::default();
        for (inventory, ok) in [
            (&["table.h"][..], false),
            (&["blobs/old.ko.zst"], false),
            (&["blobs"], false),
            (&["table.h/x"], false),
            (&["blobs.S.orig", "include/a.h", "blobsx"], true),
        ] {
            fx.targets[0].inventory = inventory.iter().map(|s| s.to_string()).collect();
            let problems = inventory_problems(&fx.targets);
            assert_eq!(problems.is_empty(), ok, "{inventory:?}: {problems:?}");
        }
        fx.targets[0].inventory = vec!["Kbuild".to_string(), "blobs.S".to_string()];
        assert_incomplete(
            run_round(&env, &HookPlugins::default(), &fx.input(2), &mut owned),
            "generated entry blobs.S of feature core/swap is, lies inside or holds blobs.S, which staging wrote into the feature",
        );
        // A contributor's directory as a whole.
        fx.targets[1].files = vec!["contrib/core/x/p.h".to_string()];
        fx.targets[1].inventory = vec!["contrib/".to_string()];
        assert_eq!(inventory_problems(&fx.targets[1..2]).len(), 1);
        let _ = fs::remove_dir_all(&fx.root);
        // A module-mode target is refused before anything runs.
        let mut fx = Fixture::new("module-mode");
        fx.targets[1].mode = FeatureMode::Module;
        let err = run_round(&env, &HookPlugins::default(), &fx.input(2), &mut owned).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "feature core/plain is in module mode; embed hooks write only builtin features"
            ),
            "{err:#}"
        );
        // A generated entry with '.' is no target.
        let spec: BuildSpec = toml::from_str("[flags]\ngenerated = [\"./x.h\"]\n").unwrap();
        let err = EmbedTarget::of(
            "core/a",
            "lunar",
            "emb",
            FeatureMode::Builtin,
            &spec,
            Vec::new(),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("E-SRC feature core/a: generated entry \"./x.h\""),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&fx.root);
        // The vendor's embed plugin missing, or shadowed by the project's.
        let fx = Fixture::new("no-plugin");
        assert_incomplete(
            run_round(&env, &HookPlugins::default(), &fx.input(2), &mut owned),
            "core/swap, core/plain, oems/x/b have generated entries and name no embed plugin to write them",
        );
        let mut index = VendorIndex::default();
        index.attach_plugins(vec![crate::build::index::IndexedPlugin {
            vendor: "lunar".to_string(),
            name: "emb".to_string(),
            path: "plugins/emb".to_string(),
            bytes: None,
            hooks: vec!["embed".to_string()],
        }]);
        for id in ["core/swap", "core/plain"] {
            index.bindings.insert(id.to_string(), "emb".to_string());
        }
        let env = env_for(&home, &index, &registry);
        assert_incomplete(
            run_round(&env, &HookPlugins::default(), &fx.input(2), &mut owned),
            "core/swap, core/plain name the embed plugin emb for their generated entries, and this build has no embed plugin emb (vendor lunar: plugins/emb) to write them",
        );
        let env = env_for(&home, &index, &registry);
        let mut hooks = HookPlugins::default();
        hooks.shadowed.push(crate::plugin::vendor::Shadowed {
            name: "emb".to_string(),
            from: "vendor:lunar".to_string(),
            path: "plugins/emb".to_string(),
            by: PathBuf::from("/project/plugins/emb"),
        });
        assert_incomplete(
            run_round(&env, &hooks, &fx.input(2), &mut owned),
            "core/swap, core/plain name the embed plugin emb for their generated entries, and its embed plugin emb (plugins/emb) is shadowed by the project's plugin at /project/plugins/emb",
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn the_inventory_lists_staged_files_and_the_contributor_directory() {
        let root = scratch("inventory-walk");
        let dir = root.join("src/lunar/core/swap");
        write(&dir.join("Kbuild"), "x");
        write(&dir.join("include/a.h"), "x");
        write(&dir.join("contrib/core/y/Kbuild"), "x");
        symlink("/etc/passwd", dir.join("link")).unwrap();
        assert_eq!(
            staged_inventory(&root.join("src"), "core/swap").unwrap(),
            ["Kbuild", "contrib/", "include/a.h", "link"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rounds_write_checked_bytes_and_remove_only_what_they_wrote() {
        let fx = Fixture::new("write");
        fx.stage();
        let mut owned = Owned::default();
        let staged = fx.root.join("src/lunar/core/swap");
        // Round 1: placeholders and an empty blob directory.
        let mut round1 = Fixture::data().at(&fx.root);
        round1.consumer = Consumer::default();
        let placeholders = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &["p.h"], &[]),
            ],
        );
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        write_round(&round1.input(1), &[placeholders, x.clone()], &mut owned).unwrap();
        assert!(staged.join("blobs").is_dir());
        assert_eq!(fs::read_dir(staged.join("blobs")).unwrap().count(), 0);
        assert_eq!(owned.paths("core/swap"), ["blobs.S", "table.h", "blobs"]);
        // Round 2 from files read in a run directory that changes after the
        // check: the checked bytes are written.
        let run = fx.run(&swap_files());
        let checked = check(
            &fx,
            2,
            "lunar",
            true,
            &GOOD.replace("\"net0\"", "\"net0\", \"wifi\""),
            &{
                let blobs = format!("{BLOBS_S}\t.incbin __stringify(BLOBS/wifi.ko.zst)\n");
                write(&run.join("files/core/swap/blobs.S"), &blobs);
                run.clone()
            },
        )
        .unwrap();
        write(
            &run.join("files/core/swap/table.h"),
            "replaced after the check",
        );
        write_round(&fx.input(2), &[checked, x.clone()], &mut owned).unwrap();
        assert_eq!(fs::read_to_string(staged.join("table.h")).unwrap(), TABLE_H);
        assert_eq!(
            fs::read(staged.join("blobs/net0.ko.zst")).unwrap(),
            b"zstd frame of net0"
        );
        assert_eq!(
            fs::read(staged.join("blobs/wifi.ko.zst")).unwrap(),
            b"zstd frame of wifi"
        );
        assert_eq!(fs::read_to_string(staged.join("swap.c")).unwrap(), "staged");
        assert_eq!(
            owned.paths("core/swap"),
            [
                "blobs.S",
                "table.h",
                "blobs",
                "blobs/net0.ko.zst",
                "blobs/wifi.ko.zst"
            ]
        );
        // A file that lunar did not write in its blob directory stops the
        // next round; so does a file where a generated one goes.
        write(&staged.join("blobs/stray"), "x");
        assert_incomplete(
            write_round(
                &round1.input(1),
                &[
                    validated(
                        "emb",
                        "lunar",
                        &[("core/swap", &["blobs.S", "table.h"], &[])],
                    ),
                    x.clone(),
                ],
                &mut owned,
            ),
            "lunar/core/swap/blobs holds files that lunar did not write",
        );
        // Nothing of the round was written or removed: not the earlier
        // round's files, not its blobs, not the other vendor's file.
        assert_eq!(fs::read_to_string(staged.join("table.h")).unwrap(), TABLE_H);
        assert!(staged.join("blobs/net0.ko.zst").is_file());
        assert!(staged.join("blobs/stray").is_file());
        assert_eq!(
            owned.paths("core/swap"),
            [
                "blobs.S",
                "table.h",
                "blobs",
                "blobs/net0.ko.zst",
                "blobs/wifi.ko.zst"
            ]
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn the_destination_is_walked_without_following_a_link() {
        let fx = Fixture::new("dest");
        let outside = fx.root.join("outside");
        let files = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &["inc/p.h"], &[]),
            ],
        );
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        let mut round1 = Fixture::data().at(&fx.root);
        round1.consumer = Consumer::default();
        round1.targets[1] = target("core/plain", "lunar", &["inc/p.h"], &[]);
        let attempt = || {
            let mut owned = Owned::default();
            write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned)
        };
        // A link, or something that is not a directory, at lunar/, at each
        // part of the feature ID, on the way to a generated file, at the
        // blob directory and at a generated file, and nothing at lunar/ or
        // at a part of the feature ID: the same error before anything is
        // written, with the path, the reason, the feature and its plugin
        // on one line, and nothing is written through a link.
        for (shown, feature, leaf) in [
            ("lunar", "core/swap", false),
            ("lunar/core", "core/swap", false),
            ("lunar/core/swap", "core/swap", false),
            ("lunar/core/plain/inc", "core/plain", false),
            ("lunar/core/swap/blobs", "core/swap", true),
            ("lunar/core/swap/table.h", "core/swap", true),
        ] {
            // A missing directory below the feature directory is made by
            // lunar; a missing staged one is in the way.
            let staged_prefix = "lunar/core/swap".starts_with(shown);
            for how in ["link", "file", "missing"] {
                if how == "missing" && !staged_prefix {
                    continue;
                }
                let _ = fs::remove_dir_all(fx.root.join("src"));
                let _ = fs::remove_dir_all(&outside);
                fx.stage();
                let at = fx.root.join("src").join(shown);
                if how == "missing" {
                    fs::remove_dir_all(&at).unwrap();
                } else if how == "link" {
                    // The link's target is a copy of what it replaces, so
                    // that a walk following it would succeed.
                    if at.exists() {
                        let copied = std::process::Command::new("cp")
                            .arg("-R")
                            .arg(&at)
                            .arg(&outside)
                            .status()
                            .unwrap();
                        assert!(copied.success());
                        fs::remove_dir_all(&at).unwrap();
                    } else {
                        fs::create_dir_all(&outside).unwrap();
                    }
                    symlink(&outside, &at).unwrap();
                } else {
                    let _ = fs::remove_dir_all(&at);
                    write(&at, "not a directory");
                }
                let before = snapshot(&fx.root.join("src"));
                let outside_before = snapshot(&outside);
                let (code, text, exit) = failure(attempt());
                let why = match (how, leaf) {
                    ("link", _) => "is a link, and lunar writes without following a link",
                    ("missing", _) => "is gone; staging made it",
                    (_, true) => "already exists",
                    (_, false) => "is not a directory",
                };
                assert_eq!(code, Some("build.embed_incomplete"), "{at:?}: {text}");
                assert_eq!(exit, crate::infra::report::EXIT_CONFIG, "{at:?}: {text}");
                let path_and_why = format!("{shown} {why};");
                // Every feature whose way goes through the obstruction, each
                // with its own plugin.
                let affected: &[(&str, &str)] = match shown {
                    "lunar" => &[
                        ("core/swap", "emb"),
                        ("core/plain", "emb"),
                        ("oems/x/b", "xemb"),
                    ],
                    "lunar/core" => &[("core/swap", "emb"), ("core/plain", "emb")],
                    _ => &[(feature, "emb")],
                };
                for (feature, plugin) in affected {
                    let by = format!("(feature {feature}, embed plugin {plugin})");
                    assert!(
                        text.lines()
                            .any(|line| line.contains(&path_and_why) && line.contains(&by)),
                        "{at:?}: {path_and_why} {by}: {text}"
                    );
                }
                assert_eq!(snapshot(&fx.root.join("src")), before, "{at:?}");
                assert_eq!(snapshot(&outside), outside_before, "{at:?}");
            }
        }
        // A pre-existing blob directory: empty is fine and stays lunar's
        // not to remove; one with files is an error.
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        let blobs = fx.root.join("src/lunar/core/swap/blobs");
        fs::create_dir_all(&blobs).unwrap();
        let mut owned = Owned::default();
        write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned).unwrap();
        assert_eq!(owned.paths("core/swap"), ["blobs.S", "table.h"]);
        // inc/ was missing below the feature directory: lunar made it.
        assert_eq!(owned.paths("core/plain"), ["inc", "inc/p.h"]);
        assert!(fx.root.join("src/lunar/core/plain/inc/p.h").is_file());
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        write(&blobs.join("old.ko.zst"), "x");
        assert_incomplete(
            attempt(),
            "the blob directory lunar/core/swap/blobs already holds files or directories that lunar did not write",
        );
        // So is one that holds only a directory; and nothing of any
        // feature is written then.
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        fs::create_dir_all(blobs.join("sub")).unwrap();
        let before = snapshot(&fx.root.join("src"));
        assert_incomplete(
            attempt(),
            "the blob directory lunar/core/swap/blobs already holds files or directories that lunar did not write",
        );
        assert_eq!(snapshot(&fx.root.join("src")), before);
        // A file where a generated one goes in the last feature: the
        // earlier features stay unwritten too.
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        write(&fx.root.join("src/lunar/oems/x/b/x.h"), "vendor");
        let before = snapshot(&fx.root.join("src"));
        assert_incomplete(
            attempt(),
            "lunar/oems/x/b/x.h already exists; lunar writes the generated file lunar/oems/x/b/x.h only where nothing is",
        );
        assert_eq!(snapshot(&fx.root.join("src")), before);
        // A file where a generated one goes, which lunar did not write.
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        write(&fx.root.join("src/lunar/core/swap/table.h"), "vendor");
        assert_incomplete(
            attempt(),
            "lunar/core/swap/table.h already exists; lunar writes the generated file lunar/core/swap/table.h only where nothing is",
        );
        assert_eq!(
            fs::read_to_string(fx.root.join("src/lunar/core/swap/table.h")).unwrap(),
            "vendor"
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    /// Round 1 of [`Fixture`] written into a freshly staged tree below
    /// `fx.root`: what lunar owns afterwards.
    fn written_round1(fx: &Fixture, round1: &Fixture, files: &Validated, x: &Validated) -> Owned {
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        let mut owned = Owned::default();
        write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned).unwrap();
        owned
    }

    #[test]
    fn a_file_lunar_wrote_that_changed_kind_is_refused_and_kept() {
        use std::os::unix::fs::MetadataExt as _;
        let fx = Fixture::new("kind");
        let mut round1 = Fixture::data().at(&fx.root);
        round1.consumer = Consumer::default();
        let files = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &["p.h"], &[]),
            ],
        );
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        // The file that changes kind is in core/plain; core/swap, an
        // earlier target, keeps a sentinel that a round would replace.
        let staged = fx.root.join("src/lunar/core/plain");
        let changed = staged.join("p.h");
        let outside = fx.root.join("outside.h");
        write(&outside, "outside");
        let replacements: [(&str, &dyn Fn()); 4] = [
            ("link", &|| symlink(&outside, &changed).unwrap()),
            ("fifo", &|| {
                let made = std::process::Command::new("mkfifo")
                    .arg(&changed)
                    .status()
                    .unwrap();
                assert!(made.success());
            }),
            ("socket", &|| make_socket(&changed)),
            ("dir", &|| fs::create_dir(&changed).unwrap()),
        ];
        for (kind, replace) in replacements {
            let mut owned = written_round1(&fx, &round1, &files, &x);
            let sentinel = keep_sentinel(&fx);
            fs::remove_file(&changed).unwrap();
            replace();
            let kept = fs::symlink_metadata(&changed).unwrap();
            if kind == "socket" {
                use std::os::unix::fs::FileTypeExt as _;
                assert!(kept.file_type().is_socket());
            }
            let before = snapshot(&fx.root.join("src"));
            let wanted = if kind == "dir" {
                "lunar/core/plain/p.h is a directory now; lunar wrote a file there in the previous round (feature core/plain, embed plugin emb)"
            } else {
                "lunar/core/plain/p.h is no longer the regular file lunar wrote in the previous round; lunar removes only what it wrote (feature core/plain, embed plugin emb)"
            };
            assert_incomplete(
                write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned),
                wanted,
            );
            // The replacement is still there, untouched, and nothing of
            // the round was removed or written.
            let now = fs::symlink_metadata(&changed).unwrap();
            assert_eq!(now.file_type(), kept.file_type(), "{kind}");
            assert_eq!(now.ino(), kept.ino(), "{kind}");
            if kind == "link" {
                assert_eq!(fs::read_link(&changed).unwrap(), outside);
            }
            assert_eq!(snapshot(&fx.root.join("src")), before, "{kind}");
            sentinel.assert_kept();
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        }
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn names_in_lunars_directories_compare_as_exact_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let fx = Fixture::new("bytes");
        let mut round1 = Fixture::data().at(&fx.root);
        round1.consumer = Consumer::default();
        // lunar made inc/ and wrote a file whose name holds U+FFFD.
        round1.targets[1] = target("core/plain", "lunar", &["inc/a\u{FFFD}.h"], &[]);
        let files = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &["inc/a\u{FFFD}.h"], &[]),
            ],
        );
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        let mut owned = written_round1(&fx, &round1, &files, &x);
        assert_eq!(owned.paths("core/plain"), ["inc", "inc/a\u{FFFD}.h"]);
        // A name that is not UTF-8 and reads as the same with lossy
        // conversion is not lunar's.
        let inc = fx.root.join("src/lunar/core/plain/inc");
        let foreign = inc.join(OsStr::from_bytes(b"a\xff.h"));
        write(&foreign, "foreign");
        let sentinel = keep_sentinel(&fx);
        let before = snapshot(&fx.root.join("src"));
        assert_incomplete(
            write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned),
            "lunar/core/plain/inc holds files that lunar did not write; it removes only what it wrote in the previous round (feature core/plain, embed plugin emb)",
        );
        assert_eq!(snapshot(&fx.root.join("src")), before);
        sentinel.assert_kept();
        assert!(inc.join("a\u{FFFD}.h").is_file());
        assert_eq!(fs::read_to_string(&foreign).unwrap(), "foreign");
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn a_failed_read_during_the_check_is_a_plain_error_naming_path_feature_and_plugin() {
        // A name longer than NAME_MAX fails every lookup with
        // ENAMETOOLONG, whoever runs the test: an I/O error that is neither
        // a missing entry nor something in the way.
        let long = "n".repeat(300);
        let fx = Fixture::new("io");
        let mut round1 = Fixture::data().at(&fx.root);
        round1.consumer = Consumer::default();
        let files = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &["p.h"], &[]),
            ],
        );
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        let by = "(feature core/plain, embed plugin emb)";
        let plain = |result: Result<()>, path: &str, by: &str| {
            let (code, text, exit) = failure(result);
            assert_eq!(code, None, "{path}: {text}");
            assert_eq!(exit, crate::infra::report::EXIT_FAILURE, "{path}: {text}");
            assert!(
                text.lines()
                    .any(|line| line.contains(path) && line.contains(by)),
                "{path} {by}: {text}"
            );
        };
        // On the way to a path lunar wrote in the previous round.
        let mut owned = written_round1(&fx, &round1, &files, &x);
        let sentinel = keep_sentinel(&fx);
        owned.0.get_mut("core/plain").unwrap().push(OwnedPath {
            path: format!("{long}/q.h"),
            dir: false,
        });
        let before = snapshot(&fx.root.join("src"));
        plain(
            write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned),
            &format!("cannot reach lunar/core/plain/{long}/q.h"),
            by,
        );
        assert_eq!(snapshot(&fx.root.join("src")), before);
        sentinel.assert_kept();
        // At a generated file.
        let long_file = format!("{long}.h");
        let mut round = Fixture::data().at(&fx.root);
        round.consumer = Consumer::default();
        round.targets[1] = target("core/plain", "lunar", &[long_file.as_str()], &[]);
        let long_files = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &[long_file.as_str()], &[]),
            ],
        );
        let _ = fs::remove_dir_all(fx.root.join("src"));
        fx.stage();
        let before = snapshot(&fx.root.join("src"));
        plain(
            write_round(
                &round.input(1),
                &[long_files, x.clone()],
                &mut Owned::default(),
            ),
            &format!("cannot read lunar/core/plain/{long_file}"),
            by,
        );
        assert_eq!(snapshot(&fx.root.join("src")), before);
        // At a part of the feature ID.
        let long_id = format!("core/{long}");
        round.targets[1] = target(&long_id, "lunar", &["p.h"], &[]);
        plain(
            write_round(
                &round.input(1),
                &[files.clone(), x.clone()],
                &mut Owned::default(),
            ),
            &format!("cannot read lunar/{long_id}"),
            &format!("(feature {long_id}, embed plugin emb)"),
        );
        assert_eq!(snapshot(&fx.root.join("src")), before);
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn a_blob_directory_lunar_did_not_make_is_checked_as_it_is_written() {
        let fx = Fixture::new("adopted");
        let mut round1 = Fixture::data().at(&fx.root);
        round1.consumer = Consumer::default();
        let files = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &[]),
                ("core/plain", &["p.h"], &[]),
            ],
        );
        let x = validated("xemb", "lunar-x", &[("oems/x/b", &["x.h"], &[])]);
        fx.stage();
        let blobs = fx.root.join("src/lunar/core/swap/blobs");
        fs::create_dir(&blobs).unwrap();
        let mut owned = Owned::default();
        write_round(&round1.input(1), &[files.clone(), x.clone()], &mut owned).unwrap();
        assert_eq!(owned.paths("core/swap"), ["blobs.S", "table.h"]);
        // lunar's own blobs in the adopted directory do not stop the next
        // round, which removes and writes them again.
        let full = validated(
            "emb",
            "lunar",
            &[
                ("core/swap", &["blobs.S", "table.h"], &["net0", "wifi"]),
                ("core/plain", &["p.h"], &[]),
            ],
        );
        for _ in 0..2 {
            write_round(&fx.input(2), &[full.clone(), x.clone()], &mut owned).unwrap();
            assert_eq!(
                owned.paths("core/swap"),
                [
                    "blobs.S",
                    "table.h",
                    "blobs/net0.ko.zst",
                    "blobs/wifi.ko.zst"
                ]
            );
            assert_eq!(
                fs::read(blobs.join("wifi.ko.zst")).unwrap(),
                b"zstd frame of wifi"
            );
        }
        // What lunar did not write still stops it, and stays.
        write(&blobs.join("stray"), "x");
        assert_incomplete(
            write_round(&fx.input(2), &[full.clone(), x.clone()], &mut owned),
            "the blob directory lunar/core/swap/blobs already holds files or directories that lunar did not write (feature core/swap, embed plugin emb)",
        );
        assert!(blobs.join("net0.ko.zst").is_file());
        assert!(blobs.join("stray").is_file());
        let _ = fs::remove_dir_all(&fx.root);
    }

    /// Every entry below `dir`, sorted, read without following a link:
    /// each directory (an empty one too) with its inode, each regular file
    /// with its inode and bytes, each link with its target, anything else
    /// with its inode. Nothing when `dir` is missing.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, String)> {
        use std::os::unix::fs::MetadataExt as _;
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(dir) else {
            return out;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let kind = meta.file_type();
            let what = if kind.is_symlink() {
                format!("link to {:?}", fs::read_link(&path).unwrap())
            } else if kind.is_dir() {
                format!("directory {}", meta.ino())
            } else if kind.is_file() {
                format!("file {} {:?}", meta.ino(), fs::read(&path).unwrap())
            } else {
                format!("other {}", meta.ino())
            };
            out.push((path.clone(), what));
            if kind.is_dir() {
                out.extend(snapshot(&path));
            }
        }
        out.sort();
        out
    }

    /// lunar's file `lunar/core/swap/table.h` of round 1, rewritten in
    /// place with bytes of its own: a round that removed and wrote it again
    /// would change its inode and bytes.
    struct Sentinel {
        path: PathBuf,
        ino: u64,
    }

    impl Sentinel {
        fn assert_kept(&self) {
            use std::os::unix::fs::MetadataExt as _;
            let meta = fs::symlink_metadata(&self.path).unwrap();
            assert!(meta.is_file(), "{:?}", self.path);
            assert_eq!(meta.ino(), self.ino, "{:?}", self.path);
            assert_eq!(
                fs::read(&self.path).unwrap(),
                b"sentinel",
                "{:?}",
                self.path
            );
        }
    }

    fn keep_sentinel(fx: &Fixture) -> Sentinel {
        use std::os::unix::fs::MetadataExt as _;
        let path = fx.root.join("src/lunar/core/swap/table.h");
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap()
            .write_all(b"sentinel")
            .unwrap();
        let ino = fs::symlink_metadata(&path).unwrap().ino();
        Sentinel { path, ino }
    }

    /// A socket node at `path` made with mknod, which takes a path of any
    /// length, where binding a socket needs it to fit in `sun_path`.
    fn make_socket(path: &Path) {
        use std::os::raw::{c_char, c_int, c_uint};
        use std::os::unix::ffi::OsStrExt as _;
        unsafe extern "C" {
            fn mknod(path: *const c_char, mode: c_uint, dev: u64) -> c_int;
        }
        const S_IFSOCK: c_uint = 0o140000;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated string that outlives the call.
        let made = unsafe { mknod(name.as_ptr(), S_IFSOCK | 0o644, 0) };
        assert_eq!(made, 0, "{:?}: {}", path, io::Error::last_os_error());
    }

    // ---- in the sandbox ----

    fn sandbox(test: &str) -> Option<crate::plugin::sandbox::Bwrap> {
        super::super::hook::testing::bwrap(test)
    }

    const EMBED: &str = "plugins/embed-fixture";
    const XEMBED: &str = "oems/x/plugins/xembed";

    /// A vendor tree whose root vendor `lunar` declares the embed fixture
    /// and whose member `lunar-x` declares a copy named `xembed`, and both
    /// plugins as the build finds them.
    fn embed_tree(root: &Path) -> (VendorIndex, HookPlugins) {
        embed_tree_with(root, &[])
    }

    /// [`embed_tree`] whose root vendor also declares a copy of the embed
    /// fixture at each path of `extra`, named after its last part.
    fn embed_tree_with(root: &Path, extra: &[&str]) -> (VendorIndex, HookPlugins) {
        let vendor = root.join("vendor");
        let declared = std::iter::once(EMBED)
            .chain(extra.iter().copied())
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\n{extra}\n[license]\nspdx = \"GPL-2.0-only\"\n"
            )
        };
        write(
            &vendor.join("vendor.toml"),
            vendor_toml(
                "lunar",
                "",
                &format!("members = [\"oems/x\"]\nplugins = [{declared}]\n"),
            ),
        );
        write(
            &vendor.join("oems/x/vendor.toml"),
            vendor_toml(
                "lunar-x",
                "oems/x",
                &format!("requires = [\"lunar\"]\nplugins = [\"{XEMBED}\"]\n"),
            ),
        );
        let feature = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";
        write(&vendor.join("core/a/manifest.toml"), feature);
        write(&vendor.join("oems/x/b/manifest.toml"), feature);
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hook-plugins/embed-fixture");
        let mut plugins = Vec::new();
        let paths = [(EMBED, "lunar"), (XEMBED, "lunar-x")]
            .into_iter()
            .chain(extra.iter().map(|p| (*p, "lunar")));
        for (path, owner) in paths {
            let dir = vendor.join(path);
            let name = path.rsplit('/').next().unwrap();
            fs::create_dir_all(dir.join("answers")).unwrap();
            fs::copy(fixture.join("run.sh"), dir.join("run.sh")).unwrap();
            let text = fs::read_to_string(fixture.join("plugin.toml"))
                .unwrap()
                .replace("\"embed-fixture\"", &format!("\"{name}\""));
            fs::write(dir.join("plugin.toml"), &text).unwrap();
            let plugin = crate::plugin::discover::parse(
                &dir,
                text,
                Origin::Vendor {
                    id: "lunar".to_string(),
                    owner: owner.to_string(),
                    url: "https://example.com/v.git".to_string(),
                    path: path.to_string(),
                    commit: "0".repeat(40),
                },
            )
            .unwrap();
            plugins.push(HookPlugin {
                plugin,
                problem: None,
            });
        }
        let mut index = VendorIndex::from_dir(&vendor).unwrap();
        // The targets of the fixture name these plugins ([`tree_plugins`]).
        for (id, name) in [
            ("core/swap", "embed-fixture"),
            ("core/plain", "embed-fixture"),
            ("oems/x/b", "xembed"),
        ] {
            index.bindings.insert(id.to_string(), name.to_string());
        }
        (index, HookPlugins::of(plugins))
    }

    /// The targets of `fx` naming the plugins of [`embed_tree`].
    fn tree_plugins(fx: &mut Fixture) {
        for t in &mut fx.targets {
            t.plugin = if t.vendor == "lunar-x" {
                "xembed"
            } else {
                "embed-fixture"
            }
            .to_string();
        }
    }

    /// Writes the answer of `round` of the plugin at `path`: `result` and
    /// `files`.
    fn answer_of(root: &Path, path: &str, round: u32, result: &str, files: &[(&str, &str)]) {
        let dir = root.join(format!("vendor/{path}/answers/round{round}"));
        let _ = fs::remove_dir_all(&dir);
        write(&dir.join("result.json"), result);
        for (path, text) in files {
            write(&dir.join(path), text);
        }
    }

    fn answer(root: &Path, round: u32, result: &str, files: &[(&str, &str)]) {
        answer_of(root, EMBED, round, result, files);
    }

    fn after_of(root: &Path, path: &str, script: &str) {
        write(
            &root.join(format!("vendor/{path}/answers/after.sh")),
            script,
        );
    }

    fn after(root: &Path, script: &str) {
        after_of(root, EMBED, script);
    }

    /// One target: `core/swap` of lunar with a blob directory.
    fn swap_only(fx: &mut Fixture) {
        fx.targets.truncate(1);
        fx.consumer.modules.truncate(1);
    }

    const LOG_SCRIPT: &str = "printf '{\"seen\":\"%s\",\"context\":' \"$seen\" > \"$LUNAR_PLUGIN_OUT/log.json\"\ncat \"$LUNAR_PLUGIN_CONTEXT\" >> \"$LUNAR_PLUGIN_OUT/log.json\"\nprintf '}' >> \"$LUNAR_PLUGIN_OUT/log.json\"\n";

    #[test]
    fn embed_rounds_run_in_the_sandbox_and_write_the_staged_tree() {
        let Some(bwrap) = sandbox("embed_rounds_run_in_the_sandbox") else {
            return;
        };
        let mut fx = Fixture::new("sandbox");
        swap_only(&mut fx);
        fx.targets
            .push(target("oems/x/b", "lunar-x", &["x.h"], &[]));
        tree_plugins(&mut fx);
        fx.stage();
        let (index, hooks) = embed_tree(&fx.root);
        let registry = Registry::default();
        let home = Home::new(fx.root.join("home"));
        let mut env = env_for(&home, &index, &registry);
        env.bwrap = Some(bwrap);
        answer(
            &fx.root,
            1,
            r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"]}], "warnings": ["placeholders"]}"#,
            &[
                ("files/core/swap/blobs.S", "#include <linux/stringify.h>\n"),
                ("files/core/swap/table.h", "/* empty */\n"),
            ],
        );
        answer(
            &fx.root,
            2,
            r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"], "blobs": ["net0"]}], "record": {"groups": 1}}"#,
            &[
                ("files/core/swap/blobs.S", BLOBS_S),
                ("files/core/swap/table.h", TABLE_H),
            ],
        );
        after(&fx.root, LOG_SCRIPT);
        for round in [1, 2] {
            answer_of(
                &fx.root,
                XEMBED,
                round,
                r#"{"schema_version": 2, "embed": [{"feature": "oems/x/b", "files": ["x.h"]}]}"#,
                &[("files/oems/x/b/x.h", "/* x */\n")],
            );
        }
        after_of(&fx.root, XEMBED, LOG_SCRIPT);
        let mut owned = Owned::default();
        let mut round1 = Fixture::data().at(&fx.root);
        swap_only(&mut round1);
        round1
            .targets
            .push(target("oems/x/b", "lunar-x", &["x.h"], &[]));
        tree_plugins(&mut round1);
        round1.consumer.modules.clear();
        round1.consumer.facts = None;
        let out = run_round(&env, &hooks, &round1.input(1), &mut owned).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].plugin, "embed-fixture");
        assert_eq!(out[1].plugin, "xembed");
        assert_eq!(out[0].warnings, ["placeholders"]);
        assert_eq!(out[0].features, ["core/swap"]);
        let staged = fx.root.join("src/lunar/core/swap");
        assert_eq!(
            fs::read_to_string(staged.join("table.h")).unwrap(),
            "/* empty */\n"
        );
        assert!(staged.join("blobs").is_dir());
        let log1 = out[0].log.clone().unwrap();
        assert_eq!(log1.file, fx.root.join("logs/embed-fixture.embed-1.json"));
        let seen: serde_json::Value =
            serde_json::from_slice(&fs::read(&log1.file).unwrap()).unwrap();
        // The run directory held the context alone; the consumer's groups
        // come without members and providers, and no modules or facts.
        assert_eq!(seen["seen"], "context.json ");
        let context = &seen["context"];
        assert_eq!(context["stage"], "embed");
        assert_eq!(context["round"], 1);
        assert_eq!(
            context["features"][0]["generated"],
            serde_json::json!(["blobs/", "blobs.S", "table.h"])
        );
        assert_eq!(context["features"][0]["blobs"], "blobs/");
        assert_eq!(
            context["groups"],
            serde_json::json!([{"id": "groups/demo/wifi", "name": "wifi", "vendor": "qcom"}])
        );
        assert!(context.get("modules").is_none() && context.get("facts").is_none());
        // Round 2: the facts file, the modules, the blob.
        let out = run_round(&env, &hooks, &fx.input(2), &mut owned).unwrap();
        // The other vendor's plugin sees its own feature only, and never
        // the groups, the modules or the facts.
        let xlog = out[1].log.clone().unwrap();
        assert_eq!(xlog.file, fx.root.join("logs/xembed.embed-2.json"));
        let xseen: serde_json::Value =
            serde_json::from_slice(&fs::read(&xlog.file).unwrap()).unwrap();
        assert_eq!(xseen["seen"], "context.json ");
        let xcontext = &xseen["context"];
        assert_eq!(xcontext["features"].as_array().unwrap().len(), 1);
        assert_eq!(xcontext["features"][0]["id"], "oems/x/b");
        for absent in ["groups", "modules", "facts"] {
            assert!(xcontext.get(absent).is_none(), "{absent}: {xcontext}");
        }
        assert_eq!(
            fs::read_to_string(fx.root.join("src/lunar/oems/x/b/x.h")).unwrap(),
            "/* x */\n"
        );
        assert_eq!(
            out[0].blobs,
            [("core/swap".to_string(), "net0".to_string())]
        );
        assert_eq!(out[0].record, Some(serde_json::json!({"groups": 1})));
        let log2 = out[0].log.clone().unwrap();
        let bytes = fs::read(&log2.file).unwrap();
        assert_eq!(log2.sha256, sha256_hex(&bytes));
        let seen: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(seen["seen"], "context.json facts.json ");
        let context = &seen["context"];
        assert_eq!(context["facts"], FACTS_FILE);
        assert_eq!(
            context["groups"][0]["members"],
            serde_json::json!(["net0", "wifi"])
        );
        assert_eq!(
            context["modules"][0]["zst_sha256"],
            sha256_hex(b"zstd frame of net0")
        );
        assert_eq!(context["modules"][0]["zst_size"], 18);
        assert_eq!(fs::read_to_string(staged.join("blobs.S")).unwrap(), BLOBS_S);
        assert_eq!(
            fs::read(staged.join("blobs/net0.ko.zst")).unwrap(),
            b"zstd frame of net0"
        );
        // No run directory is left.
        let left: Vec<_> = fs::read_dir(fx.root.join("home/tmp")).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn embed_logs_are_copied_on_failure_and_links_in_the_run_directory_fail() {
        let Some(bwrap) = sandbox("embed_logs_are_copied_on_failure") else {
            return;
        };
        let mut fx = Fixture::new("sandbox-fail");
        swap_only(&mut fx);
        tree_plugins(&mut fx);
        fx.stage();
        let (index, hooks) = embed_tree(&fx.root);
        let registry = Registry::default();
        let home = Home::new(fx.root.join("home"));
        let mut env = env_for(&home, &index, &registry);
        env.bwrap = Some(bwrap);
        let good = r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"], "blobs": ["net0"]}]}"#;
        let files = [
            ("files/core/swap/blobs.S", BLOBS_S),
            ("files/core/swap/table.h", TABLE_H),
        ];
        let mut round1 = Fixture::data().at(&fx.root);
        swap_only(&mut round1);
        tree_plugins(&mut round1);
        round1.consumer.modules.clear();
        round1.consumer.facts = None;
        let log_of = |round: u32| {
            fx.root
                .join(format!("logs/embed-fixture.embed-{round}.json"))
        };
        let log = log_of(2);
        let run = |fx: &Fixture| {
            let _ = fs::remove_file(&log);
            run_round(&env, &hooks, &fx.input(2), &mut Owned::default())
        };
        // A crash after writing the log, and an answer with errors, in
        // each round: the log of that round is copied.
        for round in [1, 2] {
            let input = if round == 1 {
                round1.input(1)
            } else {
                fx.input(2)
            };
            let log = log_of(round);
            let _ = fs::remove_file(&log);
            let placeholder = r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"]}]}"#;
            answer(
                &fx.root,
                round,
                if round == 1 { placeholder } else { good },
                &files,
            );
            after(
                &fx.root,
                "echo '{\"crashed\": true}' > \"$LUNAR_PLUGIN_OUT/log.json\"\nexit 1\n",
            );
            let (code, text, _) = failure(run_round(&env, &hooks, &input, &mut Owned::default()));
            assert_eq!(code, Some("plugin.hook_failed"), "round {round}: {text}");
            assert_eq!(fs::read_to_string(&log).unwrap(), "{\"crashed\": true}\n");
            answer(
                &fx.root,
                round,
                r#"{"schema_version": 2, "errors": ["stock set is malformed"]}"#,
                &files,
            );
            after(
                &fx.root,
                "echo '{\"rejected\": true}' > \"$LUNAR_PLUGIN_OUT/log.json\"\n",
            );
            let (code, text, _) = failure(run_round(&env, &hooks, &input, &mut Owned::default()));
            assert_eq!(code, Some("plugin.hook_rejected"), "round {round}: {text}");
            assert!(
                text.contains("plugin embed-fixture (vendor:lunar): stock set is malformed"),
                "{text}"
            );
            assert_eq!(fs::read_to_string(&log).unwrap(), "{\"rejected\": true}\n");
        }
        assert!(log_of(1).is_file() && log_of(2).is_file());
        // Links the plugin leaves in its run directory.
        answer(&fx.root, 2, good, &files);
        for (script, wanted) in [
            (
                "ln -s /etc/passwd \"$LUNAR_PLUGIN_OUT/log.json\"\n",
                "log.json: not a regular file",
            ),
            (
                "cd \"$LUNAR_PLUGIN_OUT\" && mv files real && ln -s real files\n",
                "files/core/swap/blobs.S",
            ),
            (
                "cd \"$LUNAR_PLUGIN_OUT/files\" && mv core real && ln -s real core\n",
                "files/core/swap/blobs.S",
            ),
            (
                "cd \"$LUNAR_PLUGIN_OUT/files/core/swap\" && mv table.h real && ln -s real table.h\n",
                "files/core/swap/table.h: not a regular file",
            ),
        ] {
            after(&fx.root, script);
            let (code, text, _) = failure(run(&fx));
            assert_eq!(code, Some("plugin.hook_failed"), "{script}: {text}");
            assert!(text.contains(wanted), "{script}: {text}");
        }
        // Nothing was written in any failed round.
        assert!(!fx.root.join("src/lunar/core/swap/table.h").exists());
        let _ = fs::remove_dir_all(&fx.root);
    }

    // ---- two embed plugins of one vendor ----

    /// A second embed plugin of the root vendor `lunar`.
    const EMBED2: &str = "plugins/embed-two";

    /// `core/swap` names embed-fixture, `core/plain` names embed-two, both
    /// of vendor lunar; `oems/x/b` is not selected.
    fn two_targets(fx: &mut Fixture) {
        fx.targets.truncate(2);
        fx.targets[0].plugin = "embed-fixture".to_string();
        fx.targets[1].plugin = "embed-two".to_string();
    }

    /// [`embed_tree_with`] for [`two_targets`]: `core/plain` names
    /// embed-two, and so does `core/a`, which is in no plan.
    fn two_tree(fx: &Fixture) -> (VendorIndex, HookPlugins) {
        let (mut index, hooks) = embed_tree_with(&fx.root, &[EMBED2]);
        for id in ["core/plain", "core/a"] {
            index
                .bindings
                .insert(id.to_string(), "embed-two".to_string());
        }
        (index, hooks)
    }

    /// The context that the plugin `name` logged in `round` (LOG_SCRIPT).
    fn logged_context(fx: &Fixture, name: &str, round: u32) -> serde_json::Value {
        let file = fx.root.join(format!("logs/{name}.embed-{round}.json"));
        let seen: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        seen["context"].clone()
    }

    fn feature_ids(context: &serde_json::Value) -> Vec<String> {
        context["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap().to_string())
            .collect()
    }

    const PLAIN_RESULT: &str =
        r#"{"schema_version": 2, "embed": [{"feature": "core/plain", "files": ["p.h"]}]}"#;

    #[test]
    fn two_embed_plugins_of_one_vendor_each_get_only_the_targets_that_name_them() {
        let Some(bwrap) = sandbox("two_embed_plugins_of_one_vendor") else {
            return;
        };
        let mut fx = Fixture::new("two-plugins");
        two_targets(&mut fx);
        fx.consumer.modules.truncate(1);
        fx.stage();
        let (index, hooks) = two_tree(&fx);
        let registry = Registry::default();
        let home = Home::new(fx.root.join("home"));
        let mut env = env_for(&home, &index, &registry);
        env.bwrap = Some(bwrap);
        answer(
            &fx.root,
            1,
            r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"]}]}"#,
            &[
                ("files/core/swap/blobs.S", "#include <linux/stringify.h>\n"),
                ("files/core/swap/table.h", "/* empty */\n"),
            ],
        );
        answer(
            &fx.root,
            2,
            r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"], "blobs": ["net0"]}]}"#,
            &[
                ("files/core/swap/blobs.S", BLOBS_S),
                ("files/core/swap/table.h", TABLE_H),
            ],
        );
        after(&fx.root, LOG_SCRIPT);
        for round in [1, 2] {
            answer_of(
                &fx.root,
                EMBED2,
                round,
                PLAIN_RESULT,
                &[("files/core/plain/p.h", "/* p */\n")],
            );
        }
        after_of(&fx.root, EMBED2, LOG_SCRIPT);
        let mut round1 = Fixture::data().at(&fx.root);
        two_targets(&mut round1);
        round1.consumer.modules.clear();
        round1.consumer.facts = None;
        let mut owned = Owned::default();
        for (round, input) in [(1, round1.input(1)), (2, fx.input(2))] {
            let out = run_round(&env, &hooks, &input, &mut owned).unwrap();
            let plugins: Vec<&str> = out.iter().map(|o| o.plugin.as_str()).collect();
            assert_eq!(plugins, ["embed-fixture", "embed-two"], "round {round}");
            // Each plugin's features are exactly the targets that name it.
            let first = logged_context(&fx, "embed-fixture", round);
            let second = logged_context(&fx, "embed-two", round);
            assert_eq!(feature_ids(&first), ["core/swap"], "round {round}");
            assert_eq!(feature_ids(&second), ["core/plain"], "round {round}");
            // The groups, the modules and the facts go only to the plugin
            // that the consumer (the feature with the blob directory) names.
            assert!(first.get("groups").is_some(), "round {round}: {first}");
            for absent in ["groups", "modules", "facts"] {
                assert!(
                    second.get(absent).is_none(),
                    "round {round}: {absent}: {second}"
                );
            }
            assert_eq!(first.get("modules").is_some(), round == 2, "{first}");
            assert_eq!(first.get("facts").is_some(), round == 2, "{first}");
            // core/a names embed-two too: a target of its context, not of
            // this plan.
            assert_eq!(
                second["targets"],
                serde_json::json!(["core/a", "core/plain"])
            );
        }
        assert_eq!(
            fs::read_to_string(fx.root.join("src/lunar/core/plain/p.h")).unwrap(),
            "/* p */\n"
        );
        // A feature of its targets that is not planned is not written.
        answer_of(
            &fx.root,
            EMBED2,
            2,
            r#"{"schema_version": 2, "embed": [{"feature": "core/plain", "files": ["p.h"]}, {"feature": "core/a", "files": ["a.h"]}]}"#,
            &[
                ("files/core/plain/p.h", "/* p */\n"),
                ("files/core/a/a.h", "/* a */\n"),
            ],
        );
        let (code, text, _) = failure(run_round(&env, &hooks, &fx.input(2), &mut owned));
        assert_eq!(code, Some("plugin.hook_failed"), "{text}");
        assert!(
            text.contains("it writes core/a, which is not a selected builtin feature with generated entries that names plugin embed-two"),
            "{text}"
        );
        assert!(!fx.root.join("src/lunar/core/a").exists());
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn when_one_plugin_of_a_round_fails_no_plugin_writes_a_byte() {
        let Some(bwrap) = sandbox("when_one_plugin_of_a_round_fails") else {
            return;
        };
        let mut fx = Fixture::new("two-plugins-fail");
        two_targets(&mut fx);
        fx.consumer.modules.clear();
        fx.consumer.facts = None;
        fx.stage();
        let (index, hooks) = two_tree(&fx);
        let registry = Registry::default();
        let home = Home::new(fx.root.join("home"));
        let mut env = env_for(&home, &index, &registry);
        env.bwrap = Some(bwrap);
        answer(
            &fx.root,
            1,
            r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"]}]}"#,
            &[
                ("files/core/swap/blobs.S", "#include <linux/stringify.h>\n"),
                ("files/core/swap/table.h", "/* empty */\n"),
            ],
        );
        let before = snapshot(&fx.src);
        // A result that fails its own check, and one that passes it but
        // leaves a generated file of its feature unwritten.
        for (result, files, code, wanted) in [
            (
                r#"{"schema_version": 2, "embed": [{"feature": "core/plain", "files": ["q.h"]}]}"#,
                &[("files/core/plain/q.h", "/* q */\n")][..],
                "plugin.hook_failed",
                "it writes q.h into core/plain, which is not a generated file",
            ),
            (
                r#"{"schema_version": 2, "embed": []}"#,
                &[][..],
                "build.embed_incomplete",
                "round 1: no embed result writes core/plain/p.h, a generated file of the selected feature core/plain, which names plugin embed-two",
            ),
        ] {
            answer_of(&fx.root, EMBED2, 1, result, files);
            let (found, text, _) =
                failure(run_round(&env, &hooks, &fx.input(1), &mut Owned::default()));
            assert_eq!(found, Some(code), "{text}");
            assert!(text.contains(wanted), "{text}");
            // embed-fixture's result passed: still nothing of it is written.
            assert_eq!(snapshot(&fx.src), before, "{wanted}");
            assert!(!fx.root.join("src/lunar/core/swap/table.h").exists());
        }
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn a_plugin_writes_no_target_of_another_plugin_of_its_vendor() {
        let mut fx = Fixture::new("swapped");
        fx.targets[1].plugin = "emb2".to_string();
        let run = fx.run(&swap_files());
        let validate_as = |name: &str, text: &str| {
            let result: HookResult = serde_json::from_str(text).unwrap();
            validate(
                &plugin(name, "lunar"),
                &fx.input(2),
                name == "emb",
                result,
                &run,
            )
        };
        // Each plugin writes its own target.
        let swap = r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"], "blobs": ["net0"]}]}"#;
        let plain =
            r#"{"schema_version": 2, "embed": [{"feature": "core/plain", "files": ["p.h"]}]}"#;
        assert!(validate_as("emb", swap).is_ok());
        assert!(validate_as("emb2", plain).is_ok());
        // The two swap them: each fails.
        let (code, text, _) = failure(validate_as("emb", plain));
        assert_eq!(code, Some("plugin.hook_failed"), "{text}");
        assert!(
            text.contains("it writes core/plain, which names plugin emb2; an embed plugin writes only the selected builtin features that name it"),
            "{text}"
        );
        let swap_round1 = r#"{"schema_version": 2, "embed": [{"feature": "core/swap", "files": ["blobs.S", "table.h"]}]}"#;
        let (code, text, _) = failure(validate_as("emb2", swap_round1));
        assert_eq!(code, Some("plugin.hook_failed"), "{text}");
        assert!(
            text.contains("it writes core/swap, which names plugin emb; an embed plugin writes only the selected builtin features that name it"),
            "{text}"
        );
        let _ = fs::remove_dir_all(&fx.root);
    }

    #[test]
    fn a_generated_file_is_written_only_by_the_plugin_its_feature_names() {
        let mut fx = Fixture::new("cross-plugins");
        fx.targets.truncate(2);
        fx.targets[1].plugin = "emb2".to_string();
        let swap: (&str, &[&str], &[&str]) =
            ("core/swap", &["blobs.S", "table.h"], &["net0", "wifi"]);
        let ok = [
            validated("emb", "lunar", &[swap]),
            validated("emb2", "lunar", &[("core/plain", &["p.h"], &[])]),
        ];
        assert!(cross_check(&fx.input(2), &ok).is_ok());
        // emb2 misses p.h, and emb writes it instead.
        let filled = [
            validated("emb", "lunar", &[swap, ("core/plain", &["p.h"], &[])]),
            validated("emb2", "lunar", &[]),
        ];
        assert_incomplete(
            cross_check(&fx.input(2), &filled),
            "round 2: core/plain/p.h is written by emb, and the feature names plugin emb2; only the plugin a feature names writes its generated files",
        );
        let _ = fs::remove_dir_all(&fx.root);
    }
}
