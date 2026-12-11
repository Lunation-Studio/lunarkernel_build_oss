// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::commands::common::{Context, short, start_dir};
use crate::output::{Output, Table, dash};
use crate::{Cli, RunnerArg};
use lunar_core::ConfigError;
use lunar_core::build::index::VendorIndex;
use lunar_core::config as lunar_config;
use lunar_core::global::discover::{self as global, GlobalPlugins, Source, Unavailable};
use lunar_core::infra::container;
use lunar_core::infra::home::Home;
use lunar_core::infra::report::display_text;
use lunar_core::plugin::api::{CheckStatus, PluginResult};
use lunar_core::plugin::{self, Plugin, RunOutcome, RunRequest};

/// The directory of the running lunar, where a plugin's `bin` entry is
/// looked for first; `None` when it is inside the project `root` (a lunar
/// that `lunar tool install` installed into `.lunar/tool`), whose files
/// must not decide what runs.
fn exe_dir(root: Option<&Path>) -> Option<PathBuf> {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))?;
    let inside = |root: &Path| {
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        real(&dir).starts_with(real(root))
    };
    (!root.is_some_and(inside)).then_some(dir)
}

pub(crate) fn search_dirs(ctx: &Context) -> Vec<PathBuf> {
    plugin::search_dirs(&ctx.project.root, &ctx.project.config.plugins.paths)
}

fn absolute(path: &std::path::Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The runner kind a plugin is told about, without preparing the runner itself.
fn runner_kind(ctx: &Context, choice: Option<RunnerArg>) -> Result<&'static str> {
    Ok(
        match choice.map_or(ctx.project.config.general.runner, Into::into) {
            lunar_config::Runner::Host => "host",
            lunar_config::Runner::Container => "container",
            lunar_config::Runner::Auto => {
                if container::resolve_engine(ctx.project.config.container.engine)?.is_some() {
                    "container"
                } else {
                    "host"
                }
            }
        },
    )
}

/// The command line a plugin calls lunar back with: the same --home and
/// --project as this run, --runner only when it was given and
/// --allow-tool-mismatch when this run goes ahead with a mismatched pin.
pub(crate) fn argv_prefix(
    exe: &std::path::Path,
    ctx: &Context,
    choice: Option<RunnerArg>,
) -> Vec<String> {
    let mut argv = vec![
        exe.display().to_string(),
        "--home".to_string(),
        absolute(ctx.home.root()).display().to_string(),
        "--project".to_string(),
        absolute(&ctx.project.root).display().to_string(),
    ];
    if lunar_core::tool::mismatch() {
        argv.push("--allow-tool-mismatch".to_string());
    }
    if let Some(choice) = choice {
        argv.push("--runner".to_string());
        argv.push(
            match choice {
                RunnerArg::Host => "host",
                RunnerArg::Container => "container",
            }
            .to_string(),
        );
    }
    argv
}

/// The plugins the project can run.
struct Found {
    /// The project's plugins, and the vendors' that no plugin of the same
    /// name overrides, sorted by name.
    plugins: Vec<Plugin>,
    /// Why a vendor's plugin may not run, by name: lunar.lock does not
    /// lock it as declared.
    problems: BTreeMap<String, String>,
    /// The declared plugins that the project's override, and those that
    /// cannot be used.
    notes: Vec<String>,
    /// The declared or locked plugins that cannot be used.
    broken: Vec<plugin::vendor::Broken>,
    /// Holds the extracted vendor plugins until the command ends.
    _vendor: Option<plugin::vendor::Scratch>,
}

/// The plugins of a command as `requires` sees them, with the locked
/// vendor source.
struct Judge {
    graph: plugin::requires::Graph,
    index: std::result::Result<lunar_core::build::index::VendorIndex, String>,
}

impl Judge {
    /// The judge of `found` and `extra` (a plugin taken out of it), or
    /// `None` when no plugin has `requires`: the vendor source is read only
    /// then.
    fn of(ctx: &Context, found: &Found, extra: Option<&Plugin>) -> Option<Judge> {
        Judge::of_with(ctx, found, extra, None)
    }

    /// [`Judge::of`] with the locked vendor source `index` when the caller
    /// read it already.
    fn of_with(
        ctx: &Context,
        found: &Found,
        extra: Option<&Plugin>,
        index: Option<std::result::Result<lunar_core::build::index::VendorIndex, String>>,
    ) -> Option<Judge> {
        let all = || found.plugins.iter().chain(extra);
        if all().all(|p| p.manifest.requires.is_empty()) {
            return None;
        }
        let mut graph = plugin::requires::Graph::new("the project's and the vendors' plugins");
        // The project's plugin wins its name, also over a locked one that a
        // command found beside it.
        for p in all().filter(|p| matches!(p.origin, plugin::Origin::Project)) {
            graph.add(plugin::requires::Node::of(p, None));
        }
        for p in all().filter(|p| !matches!(p.origin, plugin::Origin::Project)) {
            graph.add(plugin::requires::Node::of(p, found.problem(p).cloned()));
        }
        for broken in &found.broken {
            graph.add_broken(&broken.name, broken.reason.clone());
        }
        // The vendor commit of the lock the start checks admitted, as the
        // plugins found were.
        let index = match index {
            Some(index) => index,
            None => {
                lunar_core::build::vendor_graph::locked_index(&ctx.project, &ctx.home, &ctx.lock)
                    .map_err(|err| format!("{err:#}"))
                    .and_then(|index| index)
            }
        };
        Some(Judge { graph, index })
    }

    fn view<'a>(
        &'a self,
        build: Option<plugin::requires::Built<'a>>,
    ) -> plugin::requires::View<'a> {
        plugin::requires::View {
            index: self.index.as_ref().map_err(String::as_str),
            build,
        }
    }

    /// The N-OFF notes of every plugin, those that a build decides too.
    fn notes(&self) -> Vec<String> {
        self.graph
            .off_lines(self.view(None), true, |_| true)
            .into_iter()
            .map(|(_, line)| format!("N-OFF {line}"))
            .collect()
    }
}

/// The locked vendor source of `plugin list` and `show`, with the project's
/// vendor graph checked: a problem of the graph stops the command, a
/// plugin of a vendor without features whose hooks act on no vendor gets a
/// note, and one that would act on a vendor that its lock row does not
/// record may not run (its problem in `found`). `Err(why)` when the lunar
/// vendor's commit cannot be read.
fn graph_index(
    ctx: &Context,
    found: &mut Found,
) -> Result<std::result::Result<lunar_core::build::index::VendorIndex, String>> {
    let index = lunar_core::build::vendor_graph::locked_index(&ctx.project, &ctx.home, &ctx.lock)?;
    if let Ok(index) = &index {
        let approvals =
            plugin::hook::Approvals::with_lock(&ctx.project, index, &ctx.home, &ctx.lock);
        for p in &found.plugins {
            if let Some(note) = plugin::hook::acts_on_no_vendor(index, p) {
                lunar_core::infra::progress::note(&note);
            }
            if !found.problems.contains_key(&p.name)
                && let Some(problem) = approvals.of_plugin(p)
            {
                found.problems.insert(p.name.clone(), problem);
            }
        }
    }
    Ok(index)
}

/// The judged `requires` of `plugin` and why it cannot run (`None` when
/// it can), outside a build: its lock problem (`problem`) or what it
/// requires.
fn judged(
    judge: Option<&Judge>,
    plugin: &Plugin,
    problem: Option<&String>,
) -> (Vec<plugin::api::Requirement>, Option<String>) {
    let (requires, unmet) = match judge {
        Some(judge) => (
            judge.graph.judge(&plugin.name, judge.view(None)),
            judge.graph.unmet(&plugin.name, judge.view(None)),
        ),
        None => (Vec::new(), None),
    };
    let unavailable = match problem {
        Some(problem) => Some(format!("does not run: {problem}")),
        None => unmet,
    };
    (requires, unavailable)
}

/// The error of a command that names `plugin`, which cannot run for what
/// it requires (`why`).
fn unmet(plugin: &Plugin, why: String) -> anyhow::Error {
    plugin::requires::unmet_error(
        vec![format!(
            "plugin {} ({}) {why}",
            plugin.name,
            plugin.origin.label()
        )],
        format!("lunar plugin show {}", plugin.name),
    )
    .into()
}

impl Found {
    fn problem(&self, plugin: &Plugin) -> Option<&String> {
        match plugin.origin {
            plugin::Origin::Vendor { .. } => self.problems.get(&plugin.name),
            plugin::Origin::Project | plugin::Origin::Global { .. } => None,
        }
    }

    /// The error for `name` when it is a plugin that cannot be used (not
    /// extracted, no longer declared): the cause, not a missing plugin.
    fn broken(&self, name: &str) -> Option<anyhow::Error> {
        self.broken
            .iter()
            .find(|b| b.name == name)
            .map(|b| b.error().into())
    }

    fn find(mut self, name: &str, dirs: &[PathBuf]) -> Result<(Plugin, Self)> {
        if let Some(index) = self.plugins.iter().position(|p| p.name == name) {
            return Ok((self.plugins.remove(index), self));
        }
        if let Some(err) = self.broken(name) {
            return Err(err);
        }
        // The error of the search directories, which names them.
        Err(plugin::find(dirs, name)
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("no plugin named {name}")))
    }
}

/// The project's plugins, then the plugins that the vendor declares at its
/// locked commit. A declared plugin whose name the project's plugins have
/// is not used (project override).
fn discover(ctx: &Context) -> Result<Found> {
    discover_with(ctx, false)
}

fn discover_with(ctx: &Context, command: bool) -> Result<Found> {
    let mut plugins = plugin::own_plugins(&ctx.project)?;
    // The lock that the trust check of the load admitted, not a new read.
    // The vendor leaves out what these plugins override before it checks
    // for conflicts and extracts.
    let own: Vec<_> = plugins
        .iter()
        .filter(|plugin| !command || ctx.lock.plugin(&plugin.name).is_none())
        .cloned()
        .collect();
    let vendor = if command {
        plugin::vendor::discover_for_command(&ctx.project, &ctx.home, &ctx.lock, &own)?
    } else {
        plugin::vendor::discover(&ctx.project, &ctx.home, &ctx.lock, &own)?
    };
    let mut problems = BTreeMap::new();
    let notes: Vec<String> = vendor
        .shadowed
        .iter()
        .map(|s| s.note())
        .chain(vendor.broken.iter().map(|b| b.note()))
        .collect();
    for (found, problem) in vendor.plugins {
        if let Some(problem) = problem {
            problems.insert(found.name.clone(), problem);
        }
        plugins.push(found);
    }
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Found {
        plugins,
        problems,
        notes,
        broken: vendor.broken,
        _vendor: vendor.scratch,
    })
}

pub(super) fn command_provider(ctx: &Context, word: &str) -> Result<Provider> {
    let found = discover_with(ctx, true)?;
    if let Some(broken) = found.broken.first() {
        return Err(broken.error().into());
    }
    for plugin in &found.plugins {
        if let Some(problem) = found.problem(plugin) {
            return Err(plugin::vendor::not_locked(plugin, problem).into());
        }
        if !matches!(plugin.origin, plugin::Origin::Project)
            && !plugin.dir.join(plugin::MANIFEST_FILE).is_file()
        {
            return Err(plugin::vendor::Broken {
                name: plugin.name.clone(),
                from: plugin.origin.label(),
                path: shown_path(plugin, &plugin.dir),
                reason: "the extracted tree does not contain plugin.toml".to_string(),
                kind: plugin::vendor::BrokenKind::NotExtracted,
            }
            .error()
            .into());
        }
    }
    for locked in &ctx.lock.plugins {
        if !found
            .plugins
            .iter()
            .any(|plugin| plugin.name == locked.name && plugin.origin.label() == locked.from)
        {
            return Err(plugin::vendor::Broken {
                name: locked.name.clone(),
                from: locked.from.clone(),
                path: locked.path.clone(),
                reason: "lunar.lock records a plugin that is no longer declared".to_string(),
                kind: plugin::vendor::BrokenKind::NotDeclared,
            }
            .error()
            .into());
        }
    }
    if project_matches(&found, word).is_empty() {
        return global_provider(ctx, found, word);
    }
    let mut provider = provider(found, word)?;
    // The project's provider runs, whatever a global plugin provides.
    match global::approved(Some(&ctx.project.root)) {
        Ok(document) => {
            let by = format!(
                "plugin {} ({})",
                provider.plugin.name,
                provider.plugin.origin.label()
            );
            if let Some(note) = global::shadowed_command(&document, word, &by) {
                lunar_core::infra::progress::note(&note);
            }
        }
        Err(err) => global_warning(&err),
    }
    // A command plugin is judged without a build.
    let judge = match &provider._found {
        Some(found) if !provider.plugin.manifest.requires.is_empty() => {
            Judge::of(ctx, found, Some(&provider.plugin))
        }
        _ => None,
    };
    if let Some(judge) = judge {
        if let Some(why) = judge.graph.unmet(&provider.plugin.name, judge.view(None)) {
            return Err(unmet(&provider.plugin, why));
        }
        provider.requires = judge.graph.judge(&provider.plugin.name, judge.view(None));
    }
    Ok(provider)
}

pub(super) struct Provider {
    pub plugin: Plugin,
    /// The plugin's `requires`, judged.
    pub requires: Vec<plugin::api::Requirement>,
    /// The project's plugins, held until the command ends.
    _found: Option<Found>,
    /// The global plugins, held until the command ends.
    _global: Option<GlobalPlugins>,
}

/// The project's plugins that provide the command `word`, by index.
fn project_matches(found: &Found, word: &str) -> Vec<usize> {
    found
        .plugins
        .iter()
        .enumerate()
        .filter(|(_, plugin)| {
            !matches!(plugin.origin, plugin::Origin::Project)
                && plugin.manifest.commands.iter().any(|name| name == word)
                && !found.plugins.iter().any(|own| {
                    matches!(own.origin, plugin::Origin::Project) && own.name == plugin.name
                })
        })
        .map(|(index, _)| index)
        .collect()
}

fn provider(mut found: Found, word: &str) -> Result<Provider> {
    let matches: Vec<(usize, &Plugin)> = project_matches(&found, word)
        .into_iter()
        .map(|index| (index, &found.plugins[index]))
        .collect();
    match matches.as_slice() {
        [] => Err(ConfigError::new(format!("unknown command {word}: neither lunar nor a locked plugin provides it"))
            .with_code("cli.command_unknown")
            .with_hint("add the vendor that provides it with `lunar vendor add <id>` (`lunar plugin search` finds it in the indexes), or write its entry into the vendor list of lunar.toml and run `lunar vendor lock`; then run `lunar plugin fetch`")
            .with_next("lunar plugin list")
            .into()),
        [(index, _)] => Ok(Provider { plugin: found.plugins.remove(*index), requires: Vec::new(), _found: None, _global: None }.holding(found)),
        _ => {
            let providers = matches.iter().map(|(_, plugin)| format!("{} ({})", plugin.name, plugin.origin.label())).collect::<Vec<_>>().join(", ");
            Err(ConfigError::new(format!("command {word} has more than one provider: {providers}"))
                .with_code("trust.conflict")
                .with_hint("keep only one provider of this command in the project and lock the plugins again")
                .with_next("lunar plugin list")
                .into())
        }
    }
}

impl Provider {
    /// The provider, holding `found` until the command ends.
    fn holding(mut self, found: Found) -> Self {
        self._found = Some(found);
        self
    }
}

/// The names that the project uses, each with where it comes from: its
/// plugins, the vendors' that it found or cannot use, and those of
/// lunar.lock. A global plugin of such a name is shadowed.
fn visible(ctx: &Context, found: &Found) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for p in &found.plugins {
        names.insert(p.name.clone(), p.origin.label());
    }
    for broken in &found.broken {
        names
            .entry(broken.name.clone())
            .or_insert_with(|| broken.from.clone());
    }
    for locked in &ctx.lock.plugins {
        names
            .entry(locked.name.clone())
            .or_insert_with(|| locked.from.clone());
    }
    names
}

/// The global plugins in the project of `ctx`, whose plugins are
/// `found`: what the project shadows is left out.
fn global_in(ctx: &Context, found: &Found) -> Result<GlobalPlugins> {
    let mut global = global::discover(Some(&ctx.project.root), &ctx.home)?;
    global.shadow(&ctx.project.config.vendors, &visible(ctx, found));
    Ok(global)
}

/// The global plugins outside a project, with LUNAR_HOME `home`: those
/// that read a source are left out.
fn global_outside(home: &Home) -> Result<GlobalPlugins> {
    let mut global = global::discover(None, home)?;
    global.outside_project();
    Ok(global)
}

/// LUNAR_HOME outside a project: `--home`, `$LUNAR_HOME` or the user's.
fn outside_home(cli: &Cli) -> Result<Home> {
    lunar_core::global::home(cli.home.as_deref(), None)
}

/// The warning for global plugins that cannot be used at all: the
/// project's plugins go on without them.
fn global_warning(err: &anyhow::Error) {
    let message = format!("{err:#}");
    let lines: Vec<&str> = message.lines().map(str::trim).collect();
    lunar_core::infra::progress::warn(&format!(
        "the global plugins are not used: {}",
        display_text(&lines.join(" "))
    ));
}

/// The vendor source of the project of `ctx` at its locked commits, which
/// the `requires` of a global plugin that reads it see.
fn global_index(ctx: &Context) -> std::result::Result<VendorIndex, String> {
    lunar_core::build::vendor_graph::locked_index(&ctx.project, &ctx.home, &ctx.lock)
        .map_err(|err| format!("{err:#}"))
        .and_then(|index| index)
}

/// The global plugin that provides `word` in the project of `ctx`, whose
/// plugins (`found`) provide none; the project's error for an unknown
/// command when no global plugin provides it either, or when the global
/// plugins cannot be used.
fn global_provider(ctx: &Context, found: Found, word: &str) -> Result<Provider> {
    // Global plugins that cannot be used leave the project's answer as it
    // is, with a warning.
    let global = match global_in(ctx, &found) {
        Ok(global) => global,
        Err(err) => {
            global_warning(&err);
            return provider(found, word);
        }
    };
    for note in &global.notes {
        lunar_core::infra::progress::note(note);
    }
    let Some(plugin) = global.provider(word)?.cloned() else {
        return provider(found, word);
    };
    let index = global_index(ctx);
    let (requires, why) = global.judged(&plugin, Source::Project(&index));
    if let Some(why) = why {
        return Err(unmet(&plugin, why));
    }
    Ok(Provider {
        plugin,
        requires,
        _found: Some(found),
        _global: Some(global),
    })
}

/// The global plugin that provides `word` outside a project, with
/// LUNAR_HOME `home`.
pub(super) fn outside_provider(home: &Home, word: &str) -> Result<Provider> {
    let global = global_outside(home)?;
    let Some(plugin) = global.provider(word)?.cloned() else {
        return Err(ConfigError::new(format!(
            "unknown command {word}: neither lunar nor a global plugin provides it, and lunar runs outside a project"
        ))
        .with_code("cli.command_unknown")
        .with_hint("install the global vendor that provides it with `lunar vendor add --global <id>` (`lunar plugin search` finds it in the official index), or run the command in a project that provides it")
        .with_next("lunar plugin list")
        .into());
    };
    let (requires, why) = global.judged(&plugin, Source::Outside);
    if let Some(why) = why {
        return Err(unmet(&plugin, why));
    }
    Ok(Provider {
        plugin,
        requires,
        _found: None,
        _global: Some(global),
    })
}

/// Where `path` (of `plugin`) is, for the user: on disk for a project's
/// plugin and for what lies outside the plugin directory (a built binary);
/// for a vendor's plugin, which is extracted only for the command, its
/// path in the repository at the locked commit.
fn shown_path(plugin: &Plugin, path: &Path) -> String {
    let (repo_path, commit) = match &plugin.origin {
        plugin::Origin::Project => return path.display().to_string(),
        plugin::Origin::Vendor { path, commit, .. }
        | plugin::Origin::Global { path, commit, .. } => (path, commit),
    };
    match path.strip_prefix(&plugin.dir) {
        Ok(rest) if rest.as_os_str().is_empty() => format!("{repo_path} at {}", short(commit)),
        Ok(rest) => format!(
            "{} at {}",
            Path::new(repo_path).join(rest).display(),
            short(commit)
        ),
        Err(_) => path.display().to_string(),
    }
}

/// The program of `plugin`'s entry: found for `bin` and `exec`, the built
/// binary for a vendor plugin's `cargo` entry (an error until the
/// first run builds it).
fn entry_program(home: &Home, root: Option<&Path>, plugin: &Plugin) -> Result<PathBuf> {
    if let Some(package) = &plugin.manifest.entry.cargo {
        return plugin::cargo::built(home, plugin).ok_or_else(|| {
            let first = match plugin.manifest.commands.first() {
                Some(command) if plugin.origin.is_global() => format!("lunar {command}"),
                _ => format!("lunar plugin run {}", plugin.name),
            };
            anyhow::anyhow!(
                "the Cargo package {package} is not built yet; the first `{first}` builds it"
            )
        });
    }
    plugin::resolve_entry(plugin, exe_dir(root).as_deref()).map(|e| e.program)
}

/// What `plugin list` shows of the project.
struct Listed {
    document: Vec<serde_json::Value>,
    text: String,
    /// Held until the command ends.
    found: Found,
    /// The vendor source at the locked commits.
    index: std::result::Result<VendorIndex, String>,
}

fn list_project(ctx: &Context) -> Result<Listed> {
    let mut found = discover(ctx)?;
    for note in &found.notes {
        lunar_core::infra::progress::note(note);
    }
    // Two plugins that register one profile key fail every profile read.
    plugin::keys::Registry::of_plugins(&found.plugins)?;
    let index = graph_index(ctx, &mut found)?;
    let judge = Judge::of_with(ctx, &found, None, Some(index.clone()));
    for note in judge.iter().flat_map(Judge::notes) {
        lunar_core::infra::progress::note(&note);
    }
    let rows: Vec<(Plugin, Option<PathBuf>)> = found
        .plugins
        .iter()
        .cloned()
        .map(|p| {
            let entry = entry_program(&ctx.home, Some(&ctx.project.root), &p).ok();
            (p, entry)
        })
        .collect();
    let document: Vec<serde_json::Value> = rows
        .iter()
        .map(|(p, entry)| {
            let (requires, unavailable) = judged(judge.as_ref(), p, found.problem(p));
            serde_json::json!({
                "name": p.name,
                "version": p.manifest.version,
                "entry": p.entry_label(),
                "entry_found": entry.is_some(),
                "entry_path": entry.as_ref().map(|e| shown_path(p, e)),
                "permission": p.manifest.effective_permission(),
                "keys": p.manifest.keys.keys().collect::<Vec<_>>(),
                "table": p.manifest.table,
                "hooks": p.manifest.hooks,
                "data": p.manifest.data,
                "commands": p.manifest.commands,
                "reads": p.manifest.reads,
                "mcp": plugin::command::mcp::tools(p),
                "from": p.origin.label(),
                "lock_problem": found.problem(p),
                "requires": requires,
                "available": unavailable.is_none(),
                "unavailable": unavailable,
                "summary": p.manifest.description,
                "dir": shown_path(p, &p.dir),
            })
        })
        .collect();
    // The entry, commands, reads and directory are in `plugin show`.
    let mut table = Table::new(&["NAME", "VERSION", "FOUND", "PERMISSION", "FROM", "SUMMARY"]);
    for (p, entry) in &rows {
        table.row([
            p.name.clone(),
            display_text(&p.manifest.version),
            match (p.manifest.runs(), entry.is_some()) {
                (false, _) => "-",
                (true, true) => "yes",
                (true, false) => "no",
            }
            .to_string(),
            p.manifest.effective_permission().shown().to_string(),
            match found.problem(p) {
                Some(_) => format!("{} (not locked)", p.origin.label()),
                None => p.origin.label(),
            },
            display_text(&p.manifest.description),
        ]);
    }
    Ok(Listed {
        document,
        text: table.render(),
        found,
        index,
    })
}

/// The entry label of `manifest`, as [`Plugin::entry_label`] gives it.
fn entry_label(manifest: &plugin::Manifest) -> String {
    let entry = &manifest.entry;
    match (&entry.bin, &entry.exec, &entry.cargo) {
        (Some(bin), _, _) => format!("bin:{bin}"),
        (None, Some(exec), _) => format!("exec:{}", exec[0]),
        (None, None, Some(package)) => format!("cargo:{package}"),
        (None, None, None) => "-".to_string(),
    }
}

/// Why `unavailable` does not run, with what makes it run again.
fn unavailable_why(unavailable: &Unavailable) -> String {
    match &unavailable.next {
        Some(next) => format!("{}; run `{next}`", unavailable.reason),
        None => unavailable.reason.clone(),
    }
}

/// The global section of `plugin list`: its document and its text, none
/// when there is no global plugin. `root` is the project root, if any,
/// and `source` the vendor source of their `requires`.
fn list_global(
    global: &Result<GlobalPlugins>,
    home: &Home,
    root: Option<&Path>,
    source: Source<'_>,
) -> (serde_json::Value, Option<String>) {
    let global = match global {
        Ok(global) => global,
        Err(err) => {
            global_warning(err);
            return (
                serde_json::json!({ "plugins": [], "unavailable": format!("{err:#}") }),
                Some("global plugins: not used (see the warning)\n".to_string()),
            );
        }
    };
    for note in &global.notes {
        lunar_core::infra::progress::note(note);
    }
    for unavailable in global
        .unavailable
        .iter()
        .filter(|u| u.shadowed_by.is_none())
    {
        lunar_core::infra::progress::note(&unavailable.note());
    }
    let mut document = Vec::new();
    let mut table = Table::new(&["NAME", "VERSION", "FOUND", "FROM", "STATUS", "SUMMARY"]);
    for p in &global.plugins {
        let entry = entry_program(home, root, p).ok();
        let (requires, unavailable) = global.judged(p, source);
        document.push(serde_json::json!({
            "name": p.name,
            "version": p.manifest.version,
            "entry": p.entry_label(),
            "entry_found": entry.is_some(),
            "entry_path": entry.as_ref().map(|e| shown_path(p, e)),
            "permission": p.manifest.effective_permission(),
            "commands": p.manifest.commands,
            "reads": p.manifest.reads,
            "from": p.origin.label(),
            "requires": requires,
            "available": unavailable.is_none(),
            "unavailable": unavailable,
            "shadowed_by": serde_json::Value::Null,
            "summary": p.manifest.description,
            "dir": shown_path(p, &p.dir),
        }));
        table.row([
            p.name.clone(),
            display_text(&p.manifest.version),
            if entry.is_some() { "yes" } else { "no" }.to_string(),
            p.origin.label(),
            if unavailable.is_none() {
                "available"
            } else {
                "unavailable"
            }
            .to_string(),
            display_text(&p.manifest.description),
        ]);
    }
    for u in &global.unavailable {
        let manifest = u.manifest.as_ref();
        document.push(serde_json::json!({
            "name": u.name,
            "version": manifest.map(|m| m.version.clone()),
            "entry": manifest.map_or_else(|| "-".to_string(), entry_label),
            "entry_found": false,
            "entry_path": serde_json::Value::Null,
            "permission": manifest.map(|m| m.effective_permission()),
            "commands": u.commands,
            "reads": manifest.map(|m| m.reads.clone()).unwrap_or_default(),
            "from": u.from,
            "requires": [],
            "available": false,
            "unavailable": unavailable_why(u),
            "shadowed_by": u.shadowed_by,
            "summary": manifest.map(|m| m.description.clone()).unwrap_or_default(),
            "dir": u.path,
        }));
        table.row([
            u.name.clone(),
            display_text(&manifest.map(|m| m.version.clone()).unwrap_or_default()),
            "-".to_string(),
            u.from.clone(),
            match &u.shadowed_by {
                Some(by) => format!("shadowed by {by}"),
                None => "unavailable".to_string(),
            },
            display_text(&manifest.map(|m| m.description.clone()).unwrap_or_default()),
        ]);
    }
    let text = (!document.is_empty()).then(|| format!("global plugins:\n{}", table.render()));
    (
        serde_json::json!({ "plugins": document, "unavailable": serde_json::Value::Null }),
        text,
    )
}

pub(crate) fn cmd_plugin_list(cli: &Cli, ctx: Option<&Context>, out: &Output) -> Result<u8> {
    let (listed, (global, text)) = match ctx {
        Some(ctx) => {
            let listed = list_project(ctx)?;
            let global = global_in(ctx, &listed.found);
            let section = list_global(
                &global,
                &ctx.home,
                Some(&ctx.project.root),
                Source::Project(&listed.index),
            );
            (Some(listed), section)
        }
        None => {
            let home = outside_home(cli)?;
            let global = global_outside(&home);
            (None, list_global(&global, &home, None, Source::Outside))
        }
    };
    let plugins = listed
        .as_ref()
        .map_or_else(Vec::new, |l| l.document.clone());
    out.emit(
        &serde_json::json!({ "plugins": plugins, "global": global }),
        || match (&listed, &text) {
            (Some(listed), Some(text)) => format!("{}\n{text}", listed.text),
            (Some(listed), None) => listed.text.clone(),
            (None, Some(text)) => text.clone(),
            (None, None) => "no global plugins: lunar runs outside a project, and `lunar vendor add --global <id>` installed none\n".to_string(),
        },
    )?;
    Ok(0)
}

/// `plugin show` of the global plugin `name` of `global`, `None` when it
/// has none of that name. `root` is the project root, if any, and
/// `source` the vendor source of its `requires`.
fn show_global(
    out: &Output,
    global: &GlobalPlugins,
    name: &str,
    home: &Home,
    root: Option<&Path>,
    source: Source<'_>,
) -> Option<Result<u8>> {
    let found = global.plugins.iter().find(|p| p.name == name);
    let other = global.unavailable.iter().find(|u| u.name == name);
    let (manifest, text, from, dir) = match (found, other) {
        (Some(p), _) => (
            Some(&p.manifest),
            Some(&p.manifest_text),
            p.origin.label(),
            shown_path(p, &p.dir),
        ),
        (None, Some(u)) => (
            u.manifest.as_ref(),
            u.text.as_ref(),
            u.from.clone(),
            u.path.clone(),
        ),
        (None, None) => return None,
    };
    let (requires, unavailable) = match (found, other) {
        (Some(p), _) => global.judged(p, source),
        (None, Some(u)) => (Vec::new(), Some(unavailable_why(u))),
        (None, None) => unreachable!("one of them is found"),
    };
    let entry = found.map(|p| entry_program(home, root, p));
    let shadowed_by = other.and_then(|u| u.shadowed_by.clone());
    let document = serde_json::json!({
        "name": name,
        "dir": dir,
        "from": from,
        "lock_problem": serde_json::Value::Null,
        "requires": requires,
        "available": unavailable.is_none(),
        "unavailable": unavailable,
        "shadowed_by": shadowed_by,
        "manifest": manifest,
        "entry_path": entry.as_ref().and_then(|e| e.as_ref().ok()).zip(found).map(|(e, p)| shown_path(p, e)),
        "entry_error": entry.as_ref().and_then(|e| e.as_ref().err()).map(|e| format!("{e:#}")),
        "permission": manifest.map(|m| m.effective_permission()),
        "features": [],
        "overrides": [],
    });
    let shown = out.emit(&document, || {
        // A vendor wrote the manifest: shown escaped.
        let mut shown = format!("# {} ({from})\n", display_text(&dir));
        for line in text.map(String::as_str).unwrap_or_default().lines() {
            shown.push_str(&display_text(line));
            shown.push('\n');
        }
        match (&entry, found) {
            (Some(Ok(entry)), Some(p)) => shown.push_str(&format!(
                "\nentry: {}\n",
                display_text(&shown_path(p, entry))
            )),
            (Some(Err(err)), _) => shown.push_str(&format!(
                "\nentry: not found: {}\n",
                display_text(&format!("{err:#}"))
            )),
            _ => shown.push('\n'),
        }
        if let Some(manifest) = manifest {
            shown.push_str(&format!(
                "permission: {}\n",
                manifest.effective_permission().shown()
            ));
        }
        shown.push_str(&format!("from: {from}\n"));
        if let Some(manifest) = manifest {
            if !manifest.commands.is_empty() {
                shown.push_str(&format!("commands: {}\n", manifest.commands.join(", ")));
            }
            if !manifest.reads.is_empty() {
                shown.push_str(&format!("reads: {}\n", manifest.reads.join(", ")));
            }
        }
        if !requires.is_empty() {
            shown.push_str("requires:\n");
            for judged in &requires {
                shown.push_str(&format!("  {}\n", display_text(&requirement_line(judged))));
            }
        }
        if let Some(by) = &shadowed_by {
            shown.push_str(&format!("shadowed by: {by}\n"));
        }
        if let Some(why) = &unavailable {
            shown.push_str(&format!("not available: {}\n", display_text(why)));
        }
        shown
    });
    Some(shown.map(|()| 0))
}

pub(crate) fn cmd_plugin_show(
    cli: &Cli,
    ctx: Option<&Context>,
    out: &Output,
    name: &str,
) -> Result<u8> {
    let Some(ctx) = ctx else {
        let home = outside_home(cli)?;
        let global = global_outside(&home)?;
        return show_global(out, &global, name, &home, None, Source::Outside).unwrap_or_else(
            || {
                Err(ConfigError::new(format!(
                    "no global plugin named {name}; lunar runs outside a project, where only global plugins are"
                ))
                .with_code("cli.argument_invalid")
                .with_next("lunar plugin list")
                .into())
            },
        );
    };
    let mut all = discover(ctx)?;
    for note in &all.notes {
        lunar_core::infra::progress::note(note);
    }
    plugin::keys::Registry::of_plugins(&all.plugins)?;
    let index = graph_index(ctx, &mut all)?;
    // The project's plugin of that name first, then a global one.
    let in_project = all.plugins.iter().any(|p| p.name == name) || all.broken(name).is_some();
    if !in_project {
        match global_in(ctx, &all) {
            Ok(global) => {
                let shown = show_global(
                    out,
                    &global,
                    name,
                    &ctx.home,
                    Some(&ctx.project.root),
                    Source::Project(&index),
                );
                if let Some(shown) = shown {
                    return shown;
                }
            }
            Err(err) => global_warning(&err),
        }
    }
    let (found, all) = all.find(name, &search_dirs(ctx))?;
    let problem = all.problem(&found).cloned();
    let entry = entry_program(&ctx.home, Some(&ctx.project.root), &found);
    let runs = found.manifest.runs();
    // The features that name the plugin that runs, and the vendors'
    // plugins of the same name that a project plugin overrides.
    let (features, overrides): (Vec<String>, Vec<serde_json::Value>) = match &index {
        Ok(index) => (
            index
                .bindings
                .keys()
                .filter(|id| plugin::hook::drives(index, &found, id))
                .cloned()
                .collect(),
            index
                .plugins
                .iter()
                .filter(|p| matches!(found.origin, plugin::Origin::Project) && p.name == found.name)
                .map(|p| serde_json::json!({ "vendor": p.vendor, "path": p.path }))
                .collect(),
        ),
        Err(_) => (Vec::new(), Vec::new()),
    };
    let judge = Judge::of_with(ctx, &all, Some(&found), Some(index));
    let (requires, unavailable) = judged(judge.as_ref(), &found, problem.as_ref());
    let tools = plugin::command::mcp::tools(&found);
    let document = serde_json::json!({
        "name": found.name,
        "dir": shown_path(&found, &found.dir),
        "from": found.origin.label(),
        "lock_problem": problem,
        "requires": requires,
        "available": unavailable.is_none(),
        "unavailable": unavailable,
        "manifest": found.manifest,
        "entry_path": entry.as_ref().ok().map(|e| shown_path(&found, e)),
        "entry_error": entry.as_ref().err().filter(|_| runs).map(|e| format!("{e:#}")),
        "permission": found.manifest.effective_permission(),
        "features": features,
        "overrides": overrides,
        "mcp": tools,
    });
    out.emit(&document, || {
        // A vendor wrote the manifest: shown escaped.
        let mut text = format!(
            "# {}\n",
            display_text(&shown_path(&found, &found.dir.join(plugin::MANIFEST_FILE)))
        );
        for line in found.manifest_text.lines() {
            text.push_str(&display_text(line));
            text.push('\n');
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        match &entry {
            _ if !runs => text.push_str("\nentry: none (registers profile keys only)\n"),
            Ok(entry) => text.push_str(&format!(
                "\nentry: {}\n",
                display_text(&shown_path(&found, entry))
            )),
            Err(err) => text.push_str(&format!(
                "\nentry: not found: {}\n",
                display_text(&format!("{err:#}"))
            )),
        }
        text.push_str(&format!(
            "permission: {}\nfrom: {}\n",
            found.manifest.effective_permission().shown(),
            found.origin.label()
        ));
        if !found.manifest.hooks.is_empty() {
            let hooks: Vec<&str> = found.manifest.hooks.iter().map(|h| h.as_str()).collect();
            text.push_str(&format!("hooks: {}\n", hooks.join(", ")));
        }
        if !features.is_empty() {
            text.push_str(&format!("features: {}\n", features.join(", ")));
        }
        for o in &overrides {
            text.push_str(&format!(
                "overrides: plugin {} of vendor {} ({})\n",
                found.name,
                o["vendor"].as_str().unwrap_or_default(),
                display_text(o["path"].as_str().unwrap_or_default())
            ));
        }
        if !found.manifest.commands.is_empty() {
            text.push_str(&format!(
                "commands: {}\n",
                found.manifest.commands.join(", ")
            ));
        }
        if !found.manifest.reads.is_empty() {
            text.push_str(&format!("reads: {}\n", found.manifest.reads.join(", ")));
        }
        for tool in &tools {
            text.push_str(&format!(
                "mcp: {} - {}\n",
                tool.command,
                display_text(&tool.description)
            ));
            if let Some(problem) = &tool.problem {
                text.push_str(&format!("  input not usable: {}\n", display_text(problem)));
            }
        }
        if !found.manifest.data.is_empty() {
            text.push_str(&format!(
                "data: {}\n",
                display_text(&found.manifest.data.join(", "))
            ));
        }
        if !requires.is_empty() {
            text.push_str("requires:\n");
            for judged in &requires {
                text.push_str(&format!("  {}\n", display_text(&requirement_line(judged))));
            }
        }
        if let Some(problem) = &problem {
            text.push_str(&format!("does not run: {problem}\n"));
        }
        if let Some(why) = &unavailable {
            text.push_str(&format!("not available: {}\n", display_text(why)));
        }
        text
    })?;
    Ok(0)
}

/// One judged entry of `requires` for `plugin show`: what it names, its
/// state and why.
fn requirement_line(judged: &plugin::api::Requirement) -> String {
    let what = match (&judged.plugin, &judged.feature) {
        (Some(name), _) => format!("plugin {name}"),
        (None, Some(id)) => format!("feature {id}"),
        (None, None) => "nothing".to_string(),
    };
    let kind = if judged.optional { "optional" } else { "hard" };
    let state = match (judged.met, &judged.from) {
        (Some(true), Some(from)) => format!("met by {from}"),
        (Some(true), None) => "met".to_string(),
        (Some(false), _) => "not met".to_string(),
        (None, _) => "decided at build time".to_string(),
    };
    let mut line = format!("{what} ({kind}): {state}");
    if let Some(why) = &judged.why {
        line.push_str(&format!(": {why}"));
    }
    if let Some(enables) = &judged.enables {
        line.push_str(&format!(" [enables: {enables}]"));
    }
    line
}

/// The path as the project names it: relative to the project root when it
/// is below it.
fn project_path(ctx: &Context, path: &Path) -> String {
    let root = absolute(&ctx.project.root);
    absolute(path)
        .strip_prefix(&root)
        .map_or_else(|_| path.display().to_string(), |p| p.display().to_string())
}

/// The path as a command run in the current directory names it: relative
/// when it is below the current directory, absolute otherwise.
fn here_path(path: &Path) -> String {
    let path = absolute(path);
    std::env::current_dir()
        .ok()
        .and_then(|cwd| {
            path.strip_prefix(absolute(&cwd))
                .ok()
                .map(|p| p.display().to_string())
        })
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

pub(crate) fn cmd_plugin_new(ctx: &Context, out: &Output, name: &str, rust: bool) -> Result<u8> {
    let done = plugin::scaffold::create(
        &ctx.project.root,
        &ctx.project.config.plugins.paths,
        name,
        rust,
    )?;
    let dir = project_path(ctx, &done.dir);
    let mut next = Vec::new();
    if rust {
        // --target-dir keeps the binary where the entry is, whatever
        // CARGO_TARGET_DIR or a Cargo configuration says; `=` keeps a path
        // that starts with `-` a value.
        let here = here_path(&done.dir);
        next.push(format!(
            "cargo build --release --manifest-path={} --target-dir={}",
            lunar_config::trust::shell_quote(&format!("{here}/Cargo.toml")),
            lunar_config::trust::shell_quote(&format!("{here}/target"))
        ));
    }
    next.push(format!("lunar plugin show {name}"));
    next.push(format!("lunar plugin run {name} <BUILD>"));
    let document = serde_json::json!({
        "schema_version": 1,
        "name": done.name,
        "dir": dir,
        "files": done.files,
        "rust": done.rust,
        "next": next,
    });
    out.emit(&document, || {
        let mut text = String::new();
        for file in &done.files {
            text.push_str(&format!("wrote {dir}/{file}\n"));
        }
        text.push_str("\nnext:\n");
        for step in &next {
            text.push_str(&format!("  {step}\n"));
        }
        text
    })?;
    Ok(0)
}

fn check_status(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Pass => "pass",
        CheckStatus::Fail => "FAIL",
        CheckStatus::Skip => "skip",
    }
}

fn run_text(outcome: &RunOutcome) -> String {
    let record = &outcome.record;
    let status = match (&outcome.result, record.outcome) {
        (_, 4) => "REJECTED".to_string(),
        (Some(result), 0 | 3) => result.status.as_str().to_string(),
        _ => "ERROR".to_string(),
    };
    let mut text = format!(
        "{} {} on {}: {status} in {:.1} s ({})\n",
        record.plugin,
        display_text(&record.plugin_version),
        record.build_id,
        record.seconds,
        match (&record.sandbox_skipped, record.isolation) {
            (Some(_), _) => "host (not isolated: --no-sandbox)",
            (None, Some(isolation)) => isolation.shown(),
            (None, None) => "not started in its sandbox",
        }
    );
    if let Some(result) = &outcome.result {
        text.push_str(&result_text(result));
    }
    if let Some(error) = &record.error {
        text.push_str(&format!("error: {}\n", display_text(error)));
    }
    if record.outcome == 4 {
        text.push_str("the plugin refused its arguments or context; the reason is in run.log\n");
    }
    text.push_str(&format!("run: {}\n", outcome.dir.display()));
    text
}

fn result_text(result: &PluginResult) -> String {
    let mut text = String::new();
    if !result.summary.is_empty() {
        text.push_str(&format!("{}\n", display_text(&result.summary)));
    }
    let failed: Vec<_> = result
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Fail)
        .collect();
    if !failed.is_empty() {
        let mut table = Table::new(&["CHECK", "STATUS", "EXPECTED", "ACTUAL", "NOTE"]);
        for check in failed {
            table.row([
                display_text(&check.name),
                check_status(check.status).to_string(),
                display_text(&dash(check.expected.as_deref())),
                display_text(&dash(check.actual.as_deref())),
                display_text(&dash(check.note.as_deref())),
            ]);
        }
        text.push_str(&table.render());
    }
    if !result.metrics.is_empty() {
        let mut table = Table::new(&["METRIC", "VALUE", "UNIT"]);
        for metric in &result.metrics {
            table.row([
                display_text(&metric.name),
                metric.value.to_string(),
                display_text(&metric.unit),
            ]);
        }
        text.push_str(&table.render());
    }
    for note in &result.notes {
        text.push_str(&format!("{}\n", display_text(note)));
    }
    text
}

pub(crate) struct PluginRun<'a> {
    pub(crate) name: &'a str,
    pub(crate) build: &'a str,
    pub(crate) args: &'a [String],
    /// `--no-sandbox`: run a `sandbox` or `network` plugin on the host when
    /// this host cannot sandbox it. Only the command line sets it.
    pub(crate) no_sandbox: bool,
    /// `--timeout`: the seconds the entry may run, over plugin.toml.
    pub(crate) timeout: Option<u64>,
}

pub(crate) fn cmd_plugin_run(
    ctx: &Context,
    out: &Output,
    runner_choice: Option<RunnerArg>,
    run: &PluginRun,
) -> Result<u8> {
    let exe = std::env::current_exe()?;
    // A broken manifest or a duplicate name is reported as it is.
    let all = discover(ctx)?;
    for note in &all.notes {
        lunar_core::infra::progress::note(note);
    }
    // A plugin that cannot be used is there: report its cause.
    if let Some(err) = all.broken(run.name) {
        return Err(err);
    }
    // A global plugin only provides commands; a run is against a build of
    // the project, which no global plugin takes part in. global.toml is
    // only read for the error: when it cannot be, the name is unknown.
    if !all.plugins.iter().any(|p| p.name == run.name)
        && let Ok(document) = global::approved(Some(&ctx.project.root))
        && let Some(row) = document.plugin.iter().find(|row| row.name == run.name)
    {
        let commands: Vec<String> = row.commands.iter().map(|c| format!("lunar {c}")).collect();
        return Err(ConfigError::new(format!(
            "plugin {} is a global plugin ({}): `lunar plugin run` runs a plugin against a build of the project, and no global plugin takes part in one",
            run.name, row.from
        ))
        .with_code("cli.argument_invalid")
        .with_hint(format!("run its commands instead: {}", commands.join(", ")))
        .with_next(format!("lunar plugin show {}", run.name))
        .into());
    }
    // A Rust plugin's entry is built by the run, with its isolation.
    let located = all
        .find(run.name, &search_dirs(ctx))
        .and_then(|(found, all)| {
            let entry = match found.manifest.entry.cargo {
                Some(_) => None,
                None => Some(plugin::resolve_entry(
                    &found,
                    exe_dir(Some(&ctx.project.root)).as_deref(),
                )?),
            };
            Ok((found, entry, all))
        });
    let (found, entry, all) = located?;
    // A vendor's plugin runs only as lunar.lock
    // locks it, whose permission the start check held against trust.toml.
    if let Some(problem) = all.problem(&found) {
        return Err(plugin::vendor::not_locked(&found, problem).into());
    }
    // Its feature entries count the features active in the build.
    let judge = (!found.manifest.requires.is_empty())
        .then(|| Judge::of(ctx, &all, Some(&found)))
        .flatten();
    // The build the run reads is the one whose features were counted.
    let mut resolved = None;
    let requires = match judge {
        Some(judge) => {
            let (id, active) = plugin::run::active_features(&ctx.home, run.build)?;
            let name = format!("build {id}");
            let view = judge.view(Some(plugin::requires::Built {
                name: &name,
                active: active.as_ref(),
            }));
            if let Some(why) = judge.graph.unmet(&found.name, view) {
                return Err(unmet(&found, why));
            }
            let judged = judge.graph.judge(&found.name, view);
            resolved = Some(id);
            judged
        }
        None => Vec::new(),
    };
    let request = RunRequest {
        plugin: &found,
        entry: entry.as_ref(),
        home: &ctx.home,
        build: resolved.as_deref().unwrap_or(run.build),
        exact: resolved.is_some(),
        args: run.args,
        runner: runner_kind(ctx, runner_choice)?,
        jobs: ctx.jobs(None),
        argv_prefix: argv_prefix(&exe, ctx, runner_choice),
        lunar_exe: exe,
        project_root: &ctx.project.root,
        no_sandbox: run.no_sandbox,
        timeout: run.timeout,
        trust: &ctx.trust,
        requires,
    };
    let outcome = plugin::run::run(&request)?;
    let document = serde_json::json!({ "run": outcome.record, "result": outcome.result });
    out.emit(&document, || run_text(&outcome))?;
    Ok(outcome.record.outcome)
}

/// `lunar plugin fetch --global`: the Cargo dependencies of every global
/// Rust plugin whose row holds, in a project or outside one, always in the
/// network sandbox. The project is only found, so that the directories of
/// the global plugins are refused inside it; nothing of it is read.
pub(crate) fn cmd_plugin_fetch_global(cli: &Cli, out: &Output) -> Result<u8> {
    let project = match lunar_config::Project::discover(&start_dir(cli)) {
        Ok(root) => Some(root),
        Err(err) if cli.project.is_some() => return Err(err.into()),
        Err(_) => None,
    };
    let home = lunar_core::global::home(cli.home.as_deref(), project.as_deref())?;
    let found = global::discover(project.as_deref(), &home)?;
    for unavailable in found.unavailable.iter().filter(|u| u.next.is_some()) {
        lunar_core::infra::progress::warn(&unavailable.note());
    }
    let fetched = global::fetch(&found, &home, &std::env::current_exe()?);
    let mut failed = false;
    for one in &fetched {
        if let Some(error) = &one.error {
            failed = true;
            lunar_core::infra::progress::line(&format!(
                "warning[{}]: plugin {} of {}: {}",
                error.code,
                one.name,
                one.from,
                display_text(&error.message)
            ));
            if let Some(hint) = &error.hint {
                lunar_core::infra::progress::line(&format!("hint: {hint}"));
            }
            for next in &error.next {
                lunar_core::infra::progress::line(&format!("try: {next}"));
            }
        }
    }
    out.emit(
        &serde_json::json!({ "schema_version": 2, "global_plugins": fetched }),
        || {
            if fetched.is_empty() {
                return "no global plugins with a cargo entry".to_string();
            }
            let mut table = Table::new(&["PLUGIN", "FROM", "COMMIT", "CARGO"]);
            for one in &fetched {
                table.row([
                    one.name.clone(),
                    one.from.clone(),
                    short(&one.commit).to_string(),
                    match &one.error {
                        Some(_) => "FAILED".to_string(),
                        None => "fetched in the network sandbox".to_string(),
                    },
                ]);
            }
            table.render()
        },
    )?;
    Ok(if failed {
        lunar_core::infra::report::EXIT_FAILURE
    } else {
        lunar_core::infra::report::EXIT_OK
    })
}

pub(crate) fn cmd_plugin_fetch(
    ctx: &Context,
    out: &Output,
    input: &lunar_core::build::vendor::VendorInput,
) -> Result<u8> {
    ctx.home.ensure()?;
    let exe = std::env::current_exe()?;
    let own = || plugin::own_plugins(&ctx.project);
    let vendor = if input.is_locked() {
        plugin::vendor::fetch(&ctx.project, &ctx.home, &ctx.lock, &own, &exe)?
    } else {
        plugin::vendor::fetch_working_trees(&ctx.project, &ctx.home, input, &exe)?
    };
    let mut failed = false;
    for one in &vendor {
        if let Some(error) = &one.error {
            failed = true;
            lunar_core::infra::progress::line(&format!(
                "warning[{}]: plugin {} of {}: {}",
                error.code,
                one.name,
                one.from,
                display_text(&error.message)
            ));
            if let Some(hint) = &error.hint {
                lunar_core::infra::progress::line(&format!("hint: {hint}"));
            }
            for next in &error.next {
                lunar_core::infra::progress::line(&format!("try: {next}"));
            }
        }
    }
    // Version 2: without the plugin repositories of version 1.
    out.emit(
        &serde_json::json!({ "schema_version": 2, "vendor_plugins": vendor }),
        || {
            if vendor.is_empty() {
                return "no vendor plugins with a cargo entry".to_string();
            }
            let mut table = Table::new(&["PLUGIN", "FROM", "COMMIT", "CARGO"]);
            for one in &vendor {
                table.row([
                    one.name.clone(),
                    one.from.clone(),
                    if one.commit.is_empty() {
                        "working-tree".to_string()
                    } else {
                        short(&one.commit).to_string()
                    },
                    match (&one.error, one.cargo) {
                        (Some(_), _) | (None, None) => "FAILED".to_string(),
                        (None, Some(plugin::Permission::Host)) => "fetched on the host".to_string(),
                        (None, Some(_)) => "fetched in the network sandbox".to_string(),
                    },
                ]);
            }
            table.render()
        },
    )?;
    Ok(if failed {
        lunar_core::infra::report::EXIT_FAILURE
    } else {
        lunar_core::infra::report::EXIT_OK
    })
}
