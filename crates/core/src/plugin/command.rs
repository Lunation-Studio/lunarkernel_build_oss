//! Running a locked plugin as a top-level command with read-only sources.

mod install;
pub mod mcp;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::allow::{CHECKS, ScopeRule};
use crate::build::feature::MANIFEST_FILE;
use crate::build::{
    index::VendorIndex,
    manifest,
    vendor::{self, VendorInput},
    vendor_manifest::Visibility,
};
use crate::config::{LUNAR_VENDOR, Project, VendorEntry, lock::Lock, trust};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt, error_report};
use crate::infra::report::{EXIT_CONFIG, EXIT_FAILURE, EXIT_OK, EXIT_VERIFY, display_text};
use crate::infra::{git, home::Home};

use super::api::{
    COMMAND_STAGE, Command, CommandContext, CommandError, CommandOut, CommandPlugin, CommandResult,
    CommandSource, CommandSources, HOOK_SCHEMA_VERSION, HookRun, IndexedFeature, IndexedGroup,
    IndexedVendor, VENDOR_INDEX_SCHEMA_VERSION,
};
use super::source_tree::Tree;
use super::{Manifest, Permission, Plugin, sandbox, v2};

/// Command names reserved by the lunar CLI.
pub const BUILTIN_COMMANDS: &[&str] = &[
    "ak3",
    "allow",
    "baseline",
    "build",
    "check",
    "clean",
    "config",
    "container",
    "dev",
    "device",
    "devices",
    "doctor",
    "explain",
    "external",
    "fetch",
    "fmt",
    "help",
    "index",
    "init",
    "kernel",
    "kmi",
    "lock",
    "mcp",
    "modules",
    "ota",
    "package",
    "plugin",
    "profile",
    "qemu",
    "runner",
    "schema",
    "sources",
    "tool",
    "toolchain",
    "trust",
    "vendor",
    "verify",
    "version",
];

/// Source names accepted in a command plugin's manifest.
pub const SOURCE_NAMES: &[&str] = &["vendor", "lunar", "plugins"];

const TIMEOUT: u64 = 600;
const RESULT_LIMIT: u64 = 16 << 20;
const ERROR_TEXT_LIMIT: usize = 64 << 10;
const SOURCE_DIR: &str = "/lunar/src";
const OUT_DIR: &str = "/lunar/run/out";

pub(super) fn manifest_problems(
    manifest: &Manifest,
    written: &toml::Table,
    project: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    if written.contains_key("commands") {
        if project {
            problems.push("only vendor plugins may declare commands".to_string());
        }
        if manifest.entry.is_empty() || manifest.permission != Permission::Sandbox {
            problems.push("commands requires [entry] and permission sandbox".to_string());
        }
    } else {
        for key in ["reads", "mcp"] {
            if written.contains_key(key) {
                problems.push(format!("{key} requires commands"));
            }
        }
    }
    let mut seen = BTreeSet::new();
    for name in &manifest.commands {
        if name.len() > 32
            || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            problems.push(format!(
                "command name {name:?} must match ^[a-z][a-z0-9-]{{0,31}}$"
            ));
        } else if BUILTIN_COMMANDS.contains(&name.as_str()) {
            problems.push(format!("{name:?} is a built-in lunar command"));
        }
        if !seen.insert(name) {
            problems.push(format!("commands lists {name:?} more than once"));
        }
    }
    seen.clear();
    for name in &manifest.reads {
        if !SOURCE_NAMES.contains(&name.as_str()) {
            problems.push(format!(
                "unknown command source {name:?}; use vendor, lunar or plugins"
            ));
        }
        if !seen.insert(name) {
            problems.push(format!("reads lists {name:?} more than once"));
        }
    }
    problems.extend(mcp::manifest_problems(
        manifest,
        written.contains_key("commands"),
    ));
    problems
}

/// A command invocation after CLI parsing and provider resolution.
pub struct Request<'a> {
    /// The locked, extracted provider: a vendor's plugin, or a global one.
    pub plugin: &'a Plugin,
    /// The home holding plugin caches and temporary directories.
    pub home: &'a Home,
    /// The lunar binary, for sandbox probes and entry resolution.
    pub lunar_exe: &'a Path,
    /// The command name, forwarded arguments and output mode.
    pub command: Command,
    /// The requested output path, as passed on the command line.
    pub out: Option<&'a str>,
    /// The plugin's `requires`, judged by the caller (whose hard entries
    /// are met).
    pub requires: Vec<lunar_plugin_api::Requirement>,
    /// The sandbox, when the caller probed it already; else it is probed
    /// with `lunar_exe`.
    pub bwrap: Option<sandbox::Bwrap>,
    /// The project lunar runs in, with what the command reads of it;
    /// `None` outside a project, where only a global plugin that reads no
    /// source runs.
    pub project: Option<ProjectSide<'a>>,
}

/// What a command reads of the project lunar runs in.
pub struct ProjectSide<'a> {
    /// The project's source locations.
    pub project: &'a Project,
    /// The lock admitted by the project's trust check.
    pub lock: &'a Lock,
    /// The trust policy loaded alongside the lock.
    pub trust: &'a trust::Trust,
    /// The working tree of the repository of the `vendor` source, by its
    /// ID, or none for its locked commit.
    pub vendor: VendorInput,
    /// The repository with features of the `vendor` source (`--vendor`,
    /// default lunar).
    pub vendor_id: String,
    /// The optional working tree override for the build repository.
    pub lunar_dir: Option<&'a Path>,
    /// The vendor without features of the `plugins` source
    /// ([`plugins_source`]).
    pub plugins: PluginsSource<'a>,
}

/// The vendor without features that the `plugins` source of a command
/// lays out: at most one, so that a command never mixes the plugins of two.
#[derive(Debug, Clone)]
pub enum PluginsSource<'a> {
    /// The vendor, and the working tree of `--plugins-dir` in place of its
    /// locked commit.
    Selected {
        entry: &'a VendorEntry,
        dir: Option<PathBuf>,
    },
    /// No vendor is selected, and why; the command still runs.
    Unavailable(&'static str),
}

/// The argument error of `--plugins` and `--plugins-dir`.
fn plugins_argument(why: String) -> anyhow::Error {
    ConfigError::new(why)
        .with_code("cli.argument_invalid")
        .with_hint("name a vendor without features of lunar.toml that lunar.lock locks with --plugins, and pass --plugins-dir only with a working tree of that vendor")
        .with_next("lunar vendor show")
        .into()
}

/// Selects the `plugins` source of a command: the vendor without features
/// `id` (`--plugins`), which must be in lunar.toml and locked; without
/// `id`, the only vendor without features of lunar.toml that lunar.lock
/// locks, or none (with the reason) when the lock has several or none. `dir` (`--plugins-dir`) replaces
/// the selected vendor's locked commit with a working tree whose root
/// vendor.toml has no namespace and the selected ID; it needs a selected
/// vendor. The kinds of the vendors are read at the commits of `lock`
/// (git runs with `tmp`).
pub fn plugins_source<'a>(
    project: &'a Project,
    tmp: &Path,
    lock: &Lock,
    id: Option<&str>,
    dir: Option<&Path>,
) -> Result<PluginsSource<'a>> {
    let candidates = crate::build::vendor_graph::kinds(project, tmp, lock).plugins;
    let entry = match id {
        Some(id) => {
            let Some(entry) = candidates.iter().find(|v| v.id == id) else {
                return Err(plugins_argument(format!(
                    "--plugins {id}: lunar.toml has no vendor without features of that ID (an entry without ref other than {LUNAR_VENDOR})"
                )));
            };
            if lock.vendor(id).is_none() {
                return Err(plugins_argument(format!(
                    "--plugins {id}: lunar.lock does not lock that vendor; run `lunar vendor lock`"
                )));
            }
            *entry
        }
        None => {
            // Only a locked vendor can be laid out: an entry that
            // lunar.lock does not lock is not chosen for being alone.
            let locked: Vec<&VendorEntry> = candidates
                .iter()
                .copied()
                .filter(|v| lock.vendor(&v.id).is_some())
                .collect();
            match locked.as_slice() {
                [entry] => *entry,
                [] if candidates.is_empty() => {
                    return none_selected(dir, "no vendor without features");
                }
                [] => {
                    return none_selected(
                        dir,
                        "lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`",
                    );
                }
                _ => {
                    return none_selected(
                        dir,
                        "several vendors without features: name one with --plugins",
                    );
                }
            }
        }
    };
    let Some(dir) = dir else {
        return Ok(PluginsSource::Selected { entry, dir: None });
    };
    let Tree::Dir(dir) = working_tree(dir, "--plugins-dir")? else {
        unreachable!("a working tree is a directory");
    };
    match plugins_tree_problem(&dir, &entry.id) {
        None => Ok(PluginsSource::Selected {
            entry,
            dir: Some(dir),
        }),
        Some(why) => Err(plugins_argument(format!(
            "--plugins-dir {}: {why}",
            dir.display()
        ))),
    }
}

/// Why the tree `dir` is not one of the vendor without features `id`: its
/// root vendor.toml cannot be read, sets a namespace or has another ID.
/// Checked on the working tree before anything runs and again on the
/// copy laid out for the command, which is what the command reads.
fn plugins_tree_problem(dir: &Path, id: &str) -> Option<String> {
    let file = dir.join(crate::build::vendor_manifest::VENDOR_FILE);
    let manifest = fs::read_to_string(&file)
        .map_err(|err| format!("cannot read vendor.toml: {err}"))
        .and_then(|text| {
            crate::build::vendor_manifest::VendorManifest::parse(&text)
                .map_err(|problems| format!("vendor.toml: {}", problems.join("; ")))
        });
    match manifest {
        Err(why) => Some(why),
        Ok(manifest) if manifest.has_features() => {
            Some("vendor.toml sets namespace: the tree is a vendor with features".to_string())
        }
        Ok(manifest) if manifest.id != id => Some(format!(
            "vendor.toml has id {:?}, but the selected vendor without features is {id}",
            manifest.id
        )),
        Ok(_) => None,
    }
}

/// No vendor of the `plugins` source is selected, for `reason`;
/// `--plugins-dir` has nothing to replace then.
fn none_selected<'a>(dir: Option<&Path>, reason: &'static str) -> Result<PluginsSource<'a>> {
    match dir {
        Some(_) => Err(plugins_argument(format!(
            "--plugins-dir replaces the tree of the selected vendor without features, and none is selected ({reason})"
        ))),
        None => Ok(PluginsSource::Unavailable(reason)),
    }
}

/// Runs the plugin once and installs its verified output only on success.
pub fn run(request: Request<'_>) -> Result<CommandResult> {
    match &request.project {
        Some(side) => super::run::permission_allowed(request.plugin, side.trust)?,
        None => outside_allowed(request.plugin)?,
    }
    let destination = request
        .out
        .map(Path::new)
        .map(install::Destination::check)
        .transpose()?;
    let run = v2::RunDir::new(request.home, "command", &request.plugin.name)?;
    let tmp = request.home.tmp_dir()?;
    let mut bindings = Vec::new();
    // Outside a project every source is empty: no plugin that reads one
    // runs there.
    let (sources, vendor_index) = match &request.project {
        Some(side) => sources(&request, side, &tmp, &run.parent.join("src"), &mut bindings)?,
        None => (CommandSources::default(), None),
    };
    if destination.is_some() {
        fs::create_dir(run.path.join("out"))?;
    }
    let bwrap = match &request.bwrap {
        Some(bwrap) => bwrap.clone(),
        None => sandbox::available(request.lunar_exe, false).map_err(|found| {
            sandbox::unavailable(
                &request.plugin.name,
                Permission::Sandbox.as_str(),
                &found,
                false,
            )
        })?,
    };
    let entry = v2::entry(request.home, request.plugin, &bwrap, request.lunar_exe)?;
    let context = context(&request, sources, vendor_index);
    let result = v2::Execution {
        home: request.home,
        plugin: request.plugin,
        bwrap: &bwrap,
        entry: &entry,
        run: &run,
        context: &serde_json::to_vec(&context)?,
        inputs: &[],
        sources: &bindings,
        timeout: request.plugin.manifest.timeout.unwrap_or(TIMEOUT),
        result_limit: RESULT_LIMIT,
    }
    .execute(parse_result, |why| {
        ConfigError::new(format!("plugin {} ({}): command {} failed: {why}", request.plugin.name, request.plugin.origin.label(), context.command.name))
            .with_code("plugin.command_failed")
            .with_hint("fix the plugin or ask its maintainer to check its protocol-v2 result and sandbox entry")
            .with_next(format!("lunar plugin show {}", request.plugin.name))
            .with_exit_code(EXIT_FAILURE)
            .into()
    })?;
    if result.exit == EXIT_OK
        && let Some(destination) = destination
    {
        // An exported repository with features must index as the commands
        // of one repository index it: its requires resolved with the
        // other repositories of the project at their locked commits.
        // Outside a project there are no other repositories to index it
        // with: it is refused.
        let indexes = |dir: &Path| -> Result<()> {
            let Some(side) = &request.project else {
                bail!(
                    "it is a repository with features, which indexes only with the other repositories of a project; run the command in a project to export one"
                );
            };
            let part = VendorIndex::part_from_dir(dir)?;
            let id = part.repo().to_string();
            vendor::one_repository(side.project, request.home, &side.vendor, &id, part)?
                .map_err(crate::build::index::vendor_error)?;
            Ok(())
        };
        destination.install(&run.fd, &indexes)?;
    }
    Ok(result)
}

/// That `plugin` may run outside a project: a global plugin, approved
/// with permission sandbox, that reads no source.
fn outside_allowed(plugin: &Plugin) -> Result<()> {
    if !plugin.origin.is_global() {
        bail!(
            "plugin {} ({}) runs only in a project",
            plugin.name,
            plugin.origin.label()
        );
    }
    super::run::permission_allowed(plugin, &trust::Trust::default())?;
    if !plugin.manifest.reads.is_empty() {
        return Err(ConfigError::new(format!(
            "plugin {} ({}) needs a project: it reads the {} source of one",
            plugin.name,
            plugin.origin.label(),
            plugin.manifest.reads.join(", ")
        ))
        .with_code("project.not_found")
        .with_hint("run the command in a project, or pass --project")
        .with_next("lunar plugin list")
        .into());
    }
    Ok(())
}

/// The context.json of the command `request` with its laid-out sources.
fn context(
    request: &Request<'_>,
    sources: CommandSources,
    vendor_index: Option<super::api::VendorIndex>,
) -> CommandContext {
    CommandContext {
        schema_version: HOOK_SCHEMA_VERSION,
        stage: COMMAND_STAGE.to_string(),
        plugin: CommandPlugin {
            name: request.plugin.name.clone(),
            version: request.plugin.manifest.version.clone(),
            dir: v2::SANDBOX_PLUGIN_DIR.into(),
            from: request.plugin.origin.label(),
        },
        run: HookRun {
            dir: v2::SANDBOX_RUN_DIR.into(),
        },
        command: request.command.clone(),
        out: request.out.map(|path| CommandOut {
            dir: OUT_DIR.into(),
            path: path.to_string(),
        }),
        sources,
        vendor_index,
        requires: request.requires.clone(),
    }
}

fn sources(
    request: &Request<'_>,
    side: &ProjectSide<'_>,
    tmp: &Path,
    root: &Path,
    bindings: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(CommandSources, Option<super::api::VendorIndex>)> {
    let mut metadata = CommandSources::default();
    let mut index = None;
    // A working tree that a command-line option names is copied into the
    // sandbox's sources: it is checked like a bind, so that no protected
    // tree of LUNAR_HOME is copied in with it.
    let reach = super::sandbox::Reach::new(request.home, format!("plugin {}", request.plugin.name));
    for source in &request.plugin.manifest.reads {
        match source.as_str() {
            "vendor" => {
                // The one repository with features that the command reads:
                // its working tree when one is given for it, else its
                // locked commit.
                let entry = vendor::selected_entry(
                    side.project,
                    request.home,
                    &side.vendor,
                    &side.vendor_id,
                )?;
                let tree = match side.vendor.tree(&entry.id) {
                    None => {
                        let locked =
                            vendor::locked_commit_of(side.project, request.home, side.lock, entry)?;
                        Tree::Commit {
                            repo: locked.repo,
                            commit: locked.commit,
                        }
                    }
                    Some(path) => Tree::Dir(vendor::checked_tree(
                        side.project,
                        request.home,
                        &side.vendor,
                        entry,
                        path,
                    )?),
                };
                let mut source = layout(&tree, "vendor", tmp, root, bindings, &reach)?;
                // A working tree is checked again and indexed as laid out,
                // the copy that the command reads, which must still be the
                // selected vendor of lunar.toml; a commit cannot change in
                // between.
                let staged = match &tree {
                    Tree::Dir(dir) => {
                        let staged = root.join("vendor");
                        vendor::staged_working_tree_of(entry, dir, &staged)?;
                        Tree::Dir(staged)
                    }
                    Tree::Commit { .. } => tree,
                };
                // The index of that repository alone, its requires resolved
                // with the other repositories at their locked commits.
                let indexed = staged.part(tmp).and_then(|part| {
                    if entry.id != crate::config::LUNAR_VENDOR && part.repo() != entry.id {
                        anyhow::bail!(
                            "the tree of vendor {} has the root vendor {}",
                            entry.id,
                            part.repo()
                        );
                    }
                    vendor::one_repository(
                        side.project,
                        request.home,
                        &side.vendor,
                        &entry.id,
                        part,
                    )?
                    .map_err(crate::build::index::vendor_error)
                });
                let mut vendor = indexed.map_err(|error| {
                    let report = error_report(&error);
                    let mut details = ErrorDetails::new(report.code).exit_code(EXIT_FAILURE);
                    details.hint = report.hint.or_else(|| {
                        Some("fix the vendor tree before running the command".to_string())
                    });
                    details.next = report.next;
                    if details.next.is_empty() {
                        details.next.push("lunar vendor check".to_string());
                    }
                    error.coded(details)
                })?;
                crate::build::facts::attach(
                    &mut vendor,
                    &crate::build::facts::Setup {
                        project: side.project,
                        home: request.home,
                    },
                )?;
                let vendor = vendor_index(&vendor, side.lock)?;
                source.id = Some(vendor.vendor.clone());
                metadata.vendor = Some(source);
                index = Some(vendor);
            }
            "lunar" => {
                metadata.lunar = Some(if let Some(path) = side.lunar_dir {
                    layout(
                        &working_tree(path, "--lunar-dir")?,
                        "lunar",
                        tmp,
                        root,
                        bindings,
                        &reach,
                    )?
                } else {
                    match local_lunar(side, tmp) {
                        Ok(tree) => layout(&tree, "lunar", tmp, root, bindings, &reach)?,
                        Err(reason) => unavailable(reason),
                    }
                })
            }
            "plugins" => {
                // Only the selected vendor is laid out, at its locked
                // commit or as the working tree of --plugins-dir.
                let source = match &side.plugins {
                    PluginsSource::Unavailable(reason) => unavailable(*reason),
                    PluginsSource::Selected { entry, dir } => {
                        let tree = match dir {
                            Some(dir) => Tree::Dir(dir.clone()),
                            None => {
                                let locked = vendor::locked_commit_of(
                                    side.project,
                                    request.home,
                                    side.lock,
                                    entry,
                                )?;
                                Tree::Commit {
                                    repo: locked.repo,
                                    commit: locked.commit,
                                }
                            }
                        };
                        let mut source = layout(&tree, "plugins", tmp, root, bindings, &reach)?;
                        // The copy is what the command reads: a vendor.toml
                        // that git ignores, or one that changed meanwhile,
                        // must not pass under the selected ID.
                        if let Some(dir) = dir
                            && let Some(why) =
                                plugins_tree_problem(&root.join("plugins"), &entry.id)
                        {
                            return Err(plugins_argument(format!(
                                "--plugins-dir {}: as laid out for the command: {why}",
                                dir.display()
                            )));
                        }
                        source.id = Some(entry.id.clone());
                        source.url = Some(entry.url.clone());
                        source
                    }
                };
                metadata.plugins = Some(vec![source]);
            }
            _ => unreachable!("source names are checked when the plugin is discovered"),
        }
    }
    Ok((metadata, index))
}

fn local_lunar(side: &ProjectSide<'_>, tmp: &Path) -> Result<Tree, String> {
    let local = side.project.config.tool.local.as_ref().ok_or_else(|| {
        "no local lunar clone is configured; pass --lunar-dir or set `[tool] local`".to_string()
    })?;
    let repo = side.project.root.join(local);
    let locked = side.lock.lunar.as_ref().ok_or_else(|| {
        "lunar.lock does not pin lunar; run `lunar lock --tool` or pass --lunar-dir".to_string()
    })?;
    if !repo.join(".git").exists()
        || !git::locked_output(tmp, &repo, &["cat-file", "-t", &locked.commit])
            .is_ok_and(|kind| kind == b"commit\n")
    {
        return Err(format!(
            "commit {} is missing from the local lunar clone {}; fetch it or pass --lunar-dir",
            locked.commit,
            repo.display()
        ));
    }
    Ok(Tree::Commit {
        repo,
        commit: locked.commit.clone(),
    })
}

fn working_tree(path: &Path, option: &str) -> Result<Tree> {
    let dir = fs::canonicalize(path).with_context(|| format!("{option} {}", path.display()))?;
    if !dir.is_dir() {
        bail!("{option} {} is not a directory", dir.display());
    }
    Ok(Tree::Dir(dir))
}

fn unavailable(reason: impl Into<String>) -> CommandSource {
    CommandSource {
        unavailable: Some(reason.into()),
        ..CommandSource::default()
    }
}

fn layout(
    tree: &Tree,
    name: &str,
    tmp: &Path,
    root: &Path,
    bindings: &mut Vec<(PathBuf, PathBuf)>,
    reach: &super::sandbox::Reach,
) -> Result<CommandSource> {
    let host_dir = root.join(name);
    let dir = Path::new(SOURCE_DIR).join(name);
    if let Tree::Dir(path) = tree {
        let shown = Path::new(SOURCE_DIR).join(name);
        super::sandbox::check(
            &[
                "--ro-bind".into(),
                path.clone().into_os_string(),
                shown.into_os_string(),
            ],
            reach,
        )?;
    }
    tree.layout(tmp, &host_dir)
        .with_context(|| format!("cannot lay out the {name} source"))?;
    bindings.push((host_dir, dir.clone()));
    let mut source = CommandSource {
        dir: Some(dir),
        ..CommandSource::default()
    };
    match tree {
        Tree::Dir(path) => {
            source.path = Some(path.display().to_string());
            source.dirty = true;
        }
        Tree::Commit { commit, .. } => source.commit = Some(commit.clone()),
    }
    Ok(source)
}

fn vendor_index(index: &VendorIndex, lock: &Lock) -> Result<super::api::VendorIndex> {
    let vendor = index
        .vendor
        .as_ref()
        .map_or(LUNAR_VENDOR, |vendor| vendor.id.as_str());
    let visibility = |value: Visibility| value.as_str().to_string();
    let mut problems: Vec<_> = index
        .problems
        .iter()
        .filter(|problem| problem.is_error())
        .map(ToString::to_string)
        .collect();
    let mut features = Vec::new();
    for (id, feature) in &index.features {
        let mut requires =
            manifest::parse(feature, manifest::vendor_in(index, id), &mut Vec::new())?
                .manifest
                .map_or_else(Vec::new, |manifest| manifest.relations.requires);
        let mut requires_written = Vec::new();
        if let Some(text) = feature.texts.get(MANIFEST_FILE) {
            match manifest::Manifest::parse(text) {
                Ok(written) => {
                    requires_written = written.relations.requires;
                    problems.extend(
                        manifest::license_problems(index, feature)?
                            .iter()
                            .map(ToString::to_string),
                    );
                }
                Err((message, _)) => {
                    problems.push(format!("{}: {message}", feature.file(MANIFEST_FILE)))
                }
            }
        }
        for ids in [&mut requires, &mut requires_written] {
            ids.sort_unstable();
            ids.dedup();
        }
        features.push(IndexedFeature {
            id: id.clone(),
            visibility: index.visibility_of(id).map(|(value, _)| visibility(value)),
            aliases: feature.aliases.clone(),
            requires,
            requires_written,
        });
    }
    Ok(super::api::VendorIndex {
        schema_version: VENDOR_INDEX_SCHEMA_VERSION,
        vendor: vendor.to_string(),
        vendors: index
            .vendors
            .iter()
            .map(|entry| IndexedVendor {
                id: entry.manifest.id.clone(),
                dir: entry.dir.clone(),
                visibility: Some(visibility(entry.manifest.visibility)),
            })
            .collect(),
        features,
        groups: index
            .groups
            .iter()
            .map(|(id, group)| IndexedGroup {
                id: id.clone(),
                visibility: index
                    .vendor_entry_of(&group.dir)
                    .map(|entry| visibility(entry.manifest.visibility)),
            })
            .collect(),
        subsystems: index.subsystems.keys().cloned().collect(),
        allow_scopes: CHECKS
            .iter()
            .map(|check| {
                (
                    check.name.to_string(),
                    if check.scope == ScopeRule::Feature {
                        "feature"
                    } else {
                        "path"
                    }
                    .to_string(),
                )
            })
            .collect(),
        other_groups: lock
            .groups
            .iter()
            .filter(|group| group.vendor() != vendor)
            .map(|group| group.id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        problems,
    })
}

fn parse_result(bytes: &[u8]) -> Result<CommandResult, String> {
    let result: CommandResult = serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "result.json is not a protocol v2 command result: {}",
            display_text(&error.to_string())
        )
    })?;
    if result.schema_version != HOOK_SCHEMA_VERSION {
        return Err(format!(
            "result.json has unsupported schema_version {}",
            result.schema_version
        ));
    }
    let report = result
        .document
        .as_ref()
        .is_some_and(serde_json::Value::is_object)
        && result.text.is_some();
    let no_report = result.document.is_none() && result.text.is_none();
    let valid = match result.exit {
        EXIT_OK | EXIT_VERIFY => report && result.error.is_none(),
        EXIT_CONFIG => (report && result.error.is_none()) || (no_report && result.error.is_some()),
        EXIT_FAILURE => no_report && result.error.is_some(),
        _ => false,
    };
    if !valid {
        return Err(format!(
            "result.json has invalid document, text or error for exit {}",
            result.exit
        ));
    }
    if let Some(error) = &result.error {
        let part = |name: &str| {
            name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        };
        if error.code.len() > 64
            || !error
                .code
                .split_once('.')
                .is_some_and(|(area, name)| part(area) && part(name))
        {
            return Err("result.json has an invalid error code".to_string());
        }
        if [&error.message]
            .into_iter()
            .chain(error.at.iter())
            .chain(error.why.iter())
            .chain(error.hint.iter())
            .chain(&error.next)
            .any(|text| text.len() > ERROR_TEXT_LIMIT)
        {
            return Err(format!(
                "result.json has error text larger than {ERROR_TEXT_LIMIT} bytes"
            ));
        }
    }
    Ok(result)
}

/// Converts a validated plugin error to lunar's normal error reporting path.
pub fn reported_error(error: CommandError, exit: u8) -> anyhow::Error {
    let mut details = ErrorDetails::new(error.code.leak()).exit_code(exit);
    if let Some(at) = error.at {
        details = details.at(at);
    }
    if let Some(why) = error.why {
        details = details.why(why);
    }
    details.hint = error.hint;
    details.next = error.next;
    anyhow::Error::msg(error.message).coded(details)
}
