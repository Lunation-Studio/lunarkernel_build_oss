// SPDX-License-Identifier: Apache-2.0
//! `requires` of plugin.toml: the plugins and features a plugin needs.
//!
//! An entry names one plugin or one feature. A hard entry must be met for
//! the plugin to run; an optional one says in `enables` what the plugin
//! does only when it is met, and the plugin turns that off itself. lunar
//! judges every entry ([`Graph`]) and gives the judgement to the plugin in
//! its context; it never passes data between plugins or orders them, and
//! an entry grants nothing: what a plugin sees and changes comes from the
//! vendors that require its vendor ([`super::hook::Scope`]).
//!
//! A plugin that manages the build ([`manages_build`]) names only plugins.
//! The plugins its hard entries name, and theirs in turn, must be there at
//! every build ([`Graph::closure_problems`]), or the build fails with
//! `plugin.dependency_unmet`: such a plugin never stays out silently.
//! Another plugin whose hard entry is not met does not run when a command
//! names it.
//!
//! A vendor's plugin names plugins and features of its own vendor and of
//! the vendors it requires ([`vendor_deps`]); `lunar vendor check` and
//! `lunar vendor lock` report what breaks that rule as `E-PLUGIN-DEP`
//! ([`declaration_problems`]).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{MANIFEST_FILE, Manifest, Origin, Plugin};
use crate::build::index::{Target, VendorIndex};
use crate::build::vendor_manifest::plugin_dirs;
use crate::config::is_feature_id;
use crate::infra::error::ConfigError;
use lunar_plugin_api::Requirement;

/// The longest `enables` text, in bytes.
pub const ENABLES_LIMIT: usize = 200;

/// What a feature entry is until a build decides it.
const DECIDED_BY_THE_BUILD: &str = "decided by the build";

/// One entry of `requires` in plugin.toml.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// The plugin the entry names, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// The feature the entry names, by ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// One line on what the plugin does only when the optional entry is
    /// met.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enables: Option<String>,
}

impl Entry {
    /// `plugin <name>` or `feature <id>`.
    pub fn label(&self) -> String {
        match (&self.plugin, &self.feature) {
            (Some(name), _) => format!("plugin {name}"),
            (None, Some(id)) => format!("feature {id}"),
            (None, None) => "nothing".to_string(),
        }
    }

    /// The entry as a context gives it, not judged yet.
    fn unjudged(&self) -> Requirement {
        Requirement {
            plugin: self.plugin.clone(),
            feature: self.feature.clone(),
            optional: self.optional,
            enables: self.enables.clone(),
            met: None,
            why: None,
            from: None,
        }
    }
}

/// Whether a plugin manages the build: it has build hooks, registers
/// profile keys or claims a profile table.
pub fn manages_build(manifest: &Manifest) -> bool {
    !manifest.hooks.is_empty() || !manifest.keys.is_empty() || manifest.table.is_some()
}

/// What is wrong with `requires` of `manifest` on its own: an entry names
/// exactly one valid plugin (not the plugin itself) or feature ID, once;
/// an optional entry has `enables`, one short line, and a hard one has
/// none; a plugin that manages the build names no feature.
pub fn manifest_problems(manifest: &Manifest) -> Vec<String> {
    let builds = manages_build(manifest);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (i, entry) in manifest.requires.iter().enumerate() {
        let at = format!("requires[{i}]");
        match (&entry.plugin, &entry.feature) {
            (Some(name), None) => {
                if !super::discover::valid_name(name) {
                    out.push(format!(
                        "{at}: plugin {name:?} must match ^[a-z0-9][a-z0-9-]{{0,62}}$"
                    ));
                } else if *name == manifest.name {
                    out.push(format!("{at}: plugin {name} is this plugin"));
                }
            }
            (None, Some(id)) => {
                if !is_feature_id(id) {
                    out.push(format!("{at}: feature {id:?} is not a feature ID"));
                } else if builds {
                    out.push(format!(
                        "{at}: feature {id}: a plugin with hooks or profile keys names only plugins in requires; its hooks find the features of their scope in the context"
                    ));
                }
            }
            _ => {
                out.push(format!("{at}: needs exactly one of plugin and feature"));
                continue;
            }
        }
        match (&entry.enables, entry.optional) {
            (None, true) => out.push(format!(
                "{at}: an optional entry needs enables, one line on what the plugin does only when the entry is met"
            )),
            (Some(_), false) => out.push(format!(
                "{at}: enables is only for an optional entry (optional = true)"
            )),
            (Some(text), true) => {
                if let Some(problem) = enables_problem(text) {
                    out.push(format!("{at}: {problem}"));
                }
            }
            (None, false) => {}
        }
        if !seen.insert(entry.label()) {
            out.push(format!("{at}: {} is named twice", entry.label()));
        }
    }
    out
}

fn enables_problem(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        Some("enables must not be empty".to_string())
    } else if text.len() > ENABLES_LIMIT {
        Some(format!("enables is longer than {ENABLES_LIMIT} bytes"))
    } else if text.chars().any(char::is_control) {
        Some("enables must be one line without control characters".to_string())
    } else {
        None
    }
}

/// The vendors whose plugins and features a plugin of one vendor may name
/// in `requires`: its own vendor and those it requires, the hard ones
/// apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Deps {
    /// The vendor itself and those it requires without `optional`: they
    /// are loaded whenever the vendor is.
    pub hard: BTreeSet<String>,
    /// Those it requires with `optional`, loaded or not.
    pub optional: BTreeSet<String>,
}

impl Deps {
    /// Whether the plugin may name plugins and features of `vendor`.
    pub fn may_name(&self, vendor: &str) -> bool {
        self.hard.contains(vendor) || self.optional.contains(vendor)
    }

    /// Whether the plugin may name plugins of `vendor` in a hard entry
    /// that a plugin managing the build has.
    pub fn may_name_hard(&self, vendor: &str) -> bool {
        self.hard.contains(vendor)
    }
}

/// [`Deps`] of a plugin of vendor `vendor` of `index`: a vendor of the
/// index or a vendor without features of the project. The vendors without
/// features that `requires` names (`features = false`) count like the
/// others: their plugins may be named.
pub fn vendor_deps(index: &VendorIndex, vendor: &str) -> Deps {
    let mut deps = Deps {
        hard: BTreeSet::from([vendor.to_string()]),
        optional: BTreeSet::new(),
    };
    if let Some(manifest) = index.manifest_of(vendor) {
        deps.hard
            .extend(manifest.hard_required().map(str::to_string));
        deps.optional
            .extend(manifest.optional().map(|dep| dep.id.clone()));
        for dep in manifest.plugin_vendors() {
            if dep.optional {
                deps.optional.insert(dep.id.clone());
            } else {
                deps.hard.insert(dep.id.clone());
            }
        }
    }
    deps
}

/// The vendor whose vendor.toml declares a plugin directory named `name`
/// (a plugin's name is its directory's): a vendor of `index`, or a vendor
/// without features of the project.
pub fn declarer<'i>(index: &'i VendorIndex, name: &str) -> Option<&'i str> {
    let named = |path: &str| path.rsplit('/').next() == Some(name);
    plugin_dirs(&index.vendors)
        .into_iter()
        .find(|(_, path)| named(path))
        .map(|(vendor, _)| vendor.id())
        .or_else(|| {
            index
                .featureless
                .iter()
                .find(|v| v.manifest.plugins.iter().any(|path| named(path)))
                .map(|v| v.id.as_str())
        })
}

/// The vendors in `deps.optional` that the project does not load: neither
/// a vendor of `index` nor one of its vendors without features.
fn absent_of(index: &VendorIndex, deps: &Deps) -> Vec<String> {
    deps.optional
        .iter()
        .filter(|id| index.manifest_of(id).is_none())
        .cloned()
        .collect()
}

/// What feature `id` is for a plugin of vendor `owner` (`None`: the
/// project's): [`VendorIndex::target`], except that for a plugin of a
/// vendor without features the absent optional vendors with features that
/// its vendor names take part in the longest prefix too. A loaded vendor
/// with the longer directory makes it unknown; an absent vendor with the
/// longer namespace makes it absent.
fn target_for<'i>(index: &'i VendorIndex, owner: Option<&str>, id: &str) -> Target<'i> {
    let found = index.target(id);
    let Some(featureless) = owner.and_then(|owner| index.featureless_by_id(owner)) else {
        return found;
    };
    if matches!(found, Target::Found) {
        return found;
    }
    let longest = match &found {
        Target::Absent(vendor) => vendor.namespace.len(),
        Target::Found | Target::Unknown => 0,
    };
    let loaded = index
        .vendor_entry_of(id)
        .map(|v| v.manifest.namespace.len());
    let covers = |namespace: &str| {
        namespace.is_empty() || id == namespace || id.starts_with(&format!("{namespace}/"))
    };
    match featureless
        .absent
        .iter()
        .filter(|v| covers(&v.namespace))
        .filter(|v| loaded.is_none_or(|len| len < v.namespace.len()))
        .max_by_key(|v| v.namespace.len())
    {
        Some(vendor) if vendor.namespace.len() > longest || matches!(found, Target::Unknown) => {
            Target::Absent(vendor)
        }
        _ => found,
    }
}

/// A plugin of a [`Graph`]: the one that won its name (a project's plugin
/// over a vendor's of the same name).
#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    /// `project` or `vendor:<id>`.
    pub from: String,
    /// The vendor whose vendor.toml declares it; `None` for the project's
    /// plugins.
    pub vendor: Option<String>,
    pub requires: Vec<Entry>,
    pub manages_build: bool,
    /// Why it does not run whatever it requires: its lock entry or
    /// trust.toml; `None` when it may.
    pub problem: Option<String>,
    /// Its plugin.toml, for messages: the path in its vendor repository,
    /// or the project's file.
    pub file: String,
}

impl Node {
    /// The node of `plugin`, which does not run for `problem`.
    pub fn of(plugin: &Plugin, problem: Option<String>) -> Node {
        let (vendor, file) = match &plugin.origin {
            Origin::Vendor { owner, path, .. } => {
                (Some(owner.clone()), format!("{path}/{MANIFEST_FILE}"))
            }
            Origin::Global { path, .. } => (None, format!("{path}/{MANIFEST_FILE}")),
            Origin::Project => (None, plugin.dir.join(MANIFEST_FILE).display().to_string()),
        };
        Node {
            file,
            ..Node::of_manifest(&plugin.manifest, plugin.origin.label(), vendor, problem)
        }
    }

    /// The node of a plugin with `manifest` from `from` (of vendor
    /// `vendor`); its file is `<name>/plugin.toml` until the caller says.
    pub fn of_manifest(
        manifest: &Manifest,
        from: String,
        vendor: Option<String>,
        problem: Option<String>,
    ) -> Node {
        Node {
            name: manifest.name.clone(),
            from,
            vendor,
            requires: manifest.requires.clone(),
            manages_build: manages_build(manifest),
            problem,
            file: format!("{}/{MANIFEST_FILE}", manifest.name),
        }
    }

    /// The node with its plugin.toml at `file`.
    pub fn at(self, file: String) -> Node {
        Node { file, ..self }
    }
}

/// What judging reads besides the plugins.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    /// The vendor source, or why it was not read.
    pub index: Result<&'a VendorIndex, &'a str>,
    /// The build whose active features decide feature entries. Without
    /// one, an entry naming a feature that exists is decided by the build
    /// (`met` is `None`).
    pub build: Option<Built<'a>>,
}

/// A build, finished or planned, as feature entries see it.
#[derive(Debug, Clone, Copy)]
pub struct Built<'a> {
    /// The build in messages: `build <id>`, `the build of profile <name>`.
    pub name: &'a str,
    /// Its active features; `None` when its record does not say which
    /// features are active (an older lunar wrote it).
    pub active: Option<&'a BTreeSet<String>>,
}

impl<'a> View<'a> {
    /// The view of `index` outside a build.
    pub fn of(index: &'a VendorIndex) -> View<'a> {
        View {
            index: Ok(index),
            build: None,
        }
    }
}

/// How hard entries are followed: as any plugin needs them, or as the
/// closure of a plugin that manages the build, which also needs every
/// plugin in it to name no feature in a hard entry and a vendor's plugin
/// to name only plugins of its own vendor or of one it requires without
/// `optional`. A plugin that manages the build is always followed so,
/// wherever it is reached from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Any,
    Build,
}

impl Mode {
    /// How the hard entries of `node` are followed.
    fn of(node: &Node) -> Mode {
        if node.manages_build {
            Mode::Build
        } else {
            Mode::Any
        }
    }
}

/// The plugins of one command, by name, as the command found them.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    nodes: BTreeMap<String, Node>,
    /// Names a source declares whose plugin cannot be used, with why
    /// (it cannot be extracted from its locked commit, say).
    broken: BTreeMap<String, String>,
    /// Where the plugins come from, for messages.
    sources: String,
}

/// Why each plugin, followed so, cannot run for what it requires (`None`:
/// it can), while one call judges: plugins that many others need are
/// followed once.
type Memo = BTreeMap<(String, Mode), Option<String>>;

impl Graph {
    /// An empty graph of plugins from `sources` ("the project's and the
    /// vendors' plugins", say).
    pub fn new(sources: impl Into<String>) -> Graph {
        Graph {
            sources: sources.into(),
            ..Graph::default()
        }
    }

    /// Adds `node` unless a plugin of its name is there already: add the
    /// winners of each name, the project's first.
    pub fn add(&mut self, node: Node) {
        self.nodes.entry(node.name.clone()).or_insert(node);
    }

    /// Records that the plugin `name` is declared but cannot be used, for
    /// `why`.
    pub fn add_broken(&mut self, name: &str, why: String) {
        self.broken.entry(name.to_string()).or_insert(why);
    }

    pub fn node(&self, name: &str) -> Option<&Node> {
        self.nodes.get(name)
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// The entries of `requires` of plugin `name`, each judged; empty for
    /// a plugin the graph does not have.
    pub fn judge(&self, name: &str, view: View<'_>) -> Vec<Requirement> {
        let memo = &mut Memo::new();
        let Some(node) = self.nodes.get(name) else {
            return Vec::new();
        };
        node.requires
            .iter()
            .map(|entry| {
                self.judge_entry(
                    node,
                    entry,
                    view,
                    &mut vec![node.name.clone()],
                    Mode::of(node),
                    memo,
                )
            })
            .collect()
    }

    /// Why plugin `name` cannot run for what it requires: its first hard
    /// entry that is not met, as `needs <what>: <why>`. `None` when each
    /// hard entry is met or decided by the build.
    pub fn unmet(&self, name: &str, view: View<'_>) -> Option<String> {
        let memo = &mut Memo::new();
        let node = self.nodes.get(name)?;
        self.hard_unmet(
            node,
            view,
            &mut vec![node.name.clone()],
            Mode::of(node),
            memo,
        )
    }

    /// For every plugin that manages the build: why the plugins its hard
    /// entries name, and theirs in turn, keep it from running, one line
    /// each (`plugin <name> (<from>) needs ...`). A plugin that does not
    /// run for its own reason is checked too: what it registers may still
    /// count.
    pub fn closure_problems(&self, view: View<'_>) -> Vec<String> {
        let memo = &mut Memo::new();
        self.nodes
            .values()
            .filter(|node| node.manages_build)
            .filter_map(|node| {
                self.hard_unmet(node, view, &mut vec![node.name.clone()], Mode::Build, memo)
                    .map(|why| format!("plugin {} ({}) {why}", node.name, node.from))
            })
            .collect()
    }

    /// N-OFF lines for the plugins of the graph (those `keep` keeps), each
    /// with the plugin's plugin.toml: each optional entry that is not met,
    /// each plugin a hard entry of which is not met and, with `pending`,
    /// each feature entry that the build decides.
    pub fn off_lines(
        &self,
        view: View<'_>,
        pending: bool,
        keep: impl Fn(&Node) -> bool,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for node in self.nodes.values().filter(|node| keep(node)) {
            for judged in self.judge(&node.name, view) {
                let what = match (&judged.plugin, &judged.feature) {
                    (Some(name), _) => format!("plugin {name}"),
                    (None, Some(id)) => format!("feature {id}"),
                    (None, None) => continue,
                };
                let why = judged.why.clone().unwrap_or_default();
                let line = match (judged.met, &judged.enables) {
                    (Some(false), Some(enables)) => format!(
                        "plugin {}: {enables:?} is off: needs {what}: {why}",
                        node.name
                    ),
                    (Some(false), None) => {
                        format!("plugin {} is not available: needs {what}: {why}", node.name)
                    }
                    (None, Some(enables)) if pending => format!(
                        "plugin {}: decided at build time: {enables:?} needs {what}",
                        node.name
                    ),
                    (None, None) if pending => format!(
                        "plugin {}: decided at build time: the plugin needs {what}",
                        node.name
                    ),
                    _ => continue,
                };
                out.push((node.file.clone(), line));
            }
        }
        out
    }

    fn hard_unmet(
        &self,
        node: &Node,
        view: View<'_>,
        stack: &mut Vec<String>,
        mode: Mode,
        memo: &mut Memo,
    ) -> Option<String> {
        node.requires
            .iter()
            .filter(|entry| !entry.optional)
            .find_map(|entry| {
                let judged = self.judge_entry(node, entry, view, stack, mode, memo);
                (judged.met == Some(false)).then(|| {
                    format!(
                        "needs {}: {}",
                        entry.label(),
                        judged.why.unwrap_or_default()
                    )
                })
            })
    }

    fn judge_entry(
        &self,
        node: &Node,
        entry: &Entry,
        view: View<'_>,
        stack: &mut Vec<String>,
        mode: Mode,
        memo: &mut Memo,
    ) -> Requirement {
        let mut judged = entry.unjudged();
        match (&entry.plugin, &entry.feature) {
            (Some(target), _) => {
                // Only hard entries are part of a closure, and an optional
                // one starts a path of its own: what its target needs does
                // not loop back through it.
                let mut fresh = Vec::new();
                let (stack, mode) = if entry.optional {
                    (&mut fresh, Mode::Any)
                } else {
                    (stack, mode)
                };
                match self.plugin_state(node, target, view, stack, mode, memo) {
                    Ok(found) => {
                        judged.met = Some(true);
                        judged.from = Some(found.from.clone());
                    }
                    Err(why) => {
                        judged.met = Some(false);
                        judged.why = Some(why);
                    }
                }
            }
            (None, Some(id)) => {
                let (met, why) = match foreign_feature(node, id, view) {
                    Some(why) => (Some(false), Some(why)),
                    None => feature_state(id, node.vendor.as_deref(), view),
                };
                judged.met = met;
                judged.why = why;
            }
            (None, None) => {
                judged.met = Some(false);
                judged.why = Some("the entry names nothing".to_string());
            }
        }
        judged
    }

    /// The plugin `target` that `from` names, when it can run with what it
    /// requires; otherwise why not. A vendor's plugin is answered only by
    /// the plugin of a name that a vendor it may name declares (that
    /// vendor's own, or the project's override of it), never by another
    /// plugin that happens to have the name.
    fn plugin_state(
        &self,
        from: &Node,
        target: &str,
        view: View<'_>,
        stack: &mut Vec<String>,
        mode: Mode,
        memo: &mut Memo,
    ) -> Result<&Node, String> {
        let mut declared_by = None;
        if let Some(owner) = &from.vendor {
            let index = view
                .index
                .map_err(|why| format!("the vendor source was not read: {why}"))?;
            let deps = vendor_deps(index, owner);
            match declarer(index, target) {
                Some(vendor) if mode == Mode::Build && !deps.may_name_hard(vendor) => {
                    return Err(format!(
                        "plugin {target} belongs to vendor {vendor}, which vendor {owner} does not require without optional; what a plugin that manages the build needs is there at every build"
                    ));
                }
                Some(vendor) if !deps.may_name(vendor) => {
                    return Err(format!(
                        "plugin {target} belongs to vendor {vendor}, which vendor {owner} does not require"
                    ));
                }
                Some(vendor) => declared_by = Some(vendor),
                None => return Err(self.missing(from, target, view)),
            }
        }
        if let Some(at) = stack.iter().position(|name| name == target) {
            let mut cycle: Vec<&str> = stack[at..].iter().map(String::as_str).collect();
            cycle.push(target);
            return Err(format!("dependency cycle {}", cycle.join(" -> ")));
        }
        let Some(found) = self.nodes.get(target) else {
            return Err(self.missing(from, target, view));
        };
        if let Some(vendor) = declared_by
            && found.from != "project"
            && found.vendor.as_deref() != Some(vendor)
        {
            return Err(format!(
                "plugin {target} of vendor {vendor} cannot be used, and the plugin of that name from {} does not stand in for it",
                found.from
            ));
        }
        if let Some(problem) = &found.problem {
            return Err(format!("plugin {target} does not run: {problem}"));
        }
        // A plugin that manages the build keeps its own rules wherever it is
        // reached from.
        let mode = mode.max(Mode::of(found));
        if mode == Mode::Build
            && let Some(entry) = found
                .requires
                .iter()
                .find(|entry| !entry.optional && entry.feature.is_some())
        {
            return Err(format!(
                "plugin {target} has the hard entry {}; a plugin that manages the build needs only plugins that need only plugins",
                entry.label()
            ));
        }
        let key = (target.to_string(), mode);
        let known = memo.get(&key).cloned();
        let unmet = match known {
            Some(unmet) => unmet,
            None => {
                stack.push(target.to_string());
                let unmet = self.hard_unmet(found, view, stack, mode, memo);
                stack.pop();
                memo.insert(key, unmet.clone());
                unmet
            }
        };
        match unmet {
            Some(why) => Err(format!("plugin {target} {why}")),
            None => Ok(found),
        }
    }

    /// Why no plugin named `target` (which `from` names) is there.
    fn missing(&self, from: &Node, target: &str, view: View<'_>) -> String {
        if let Some(why) = self.broken.get(target) {
            return format!("plugin {target} cannot be used: {why}");
        }
        let Some(owner) = &from.vendor else {
            return format!("no plugin named {target} among {}", self.sources);
        };
        let mut why =
            format!("neither vendor {owner} nor a vendor it requires declares plugin {target}");
        if let Ok(index) = view.index {
            let absent = absent_of(index, &vendor_deps(index, owner));
            if !absent.is_empty() {
                why.push_str(&format!(
                    " (vendor {} {} not loaded)",
                    absent.join(", "),
                    if absent.len() == 1 { "is" } else { "are" }
                ));
            }
        }
        why
    }
}

/// Why the vendor's plugin `node` cannot have the feature `id`, whatever
/// a build recorded: the vendor source does not have it (or has it only
/// in a vendor that is not loaded), it belongs to a vendor that the
/// plugin's vendor does not require, or the source that says whose it is
/// was not read. `None` for a plugin of the project, whose feature
/// entries a finished build decides.
fn foreign_feature(node: &Node, id: &str, view: View<'_>) -> Option<String> {
    let owner = node.vendor.as_deref()?;
    let index = match view.index {
        Ok(index) => index,
        Err(why) => return Some(format!("the vendor source was not read: {why}")),
    };
    let vendor = match target_for(index, Some(owner), id) {
        Target::Found => index.vendor_of(id),
        Target::Absent(vendor) => vendor.id.as_str(),
        Target::Unknown => return feature_missing(id, Some(owner), view),
    };
    if !vendor_deps(index, owner).may_name(vendor) {
        return Some(format!(
            "feature {id} belongs to vendor {vendor}, which vendor {owner} does not require"
        ));
    }
    feature_missing(id, Some(owner), view)
}

/// `judged` with each feature entry decided by the build (`met` is
/// `None`), whatever the vendor source has: for a plugin that may not read
/// that source, so that it learns nothing of the features it has.
pub fn decided_by_the_build(mut judged: Vec<Requirement>) -> Vec<Requirement> {
    for entry in &mut judged {
        if entry.plugin.is_none() && entry.feature.is_some() {
            entry.met = None;
            entry.why = Some(DECIDED_BY_THE_BUILD.to_string());
        }
    }
    judged
}

/// Whether the feature `id` is there, as `met` and `why` of a judgement:
/// for a build, whether it is active there; otherwise whether the vendor
/// source can have it.
fn feature_state(id: &str, owner: Option<&str>, view: View<'_>) -> (Option<bool>, Option<String>) {
    if let Some(build) = view.build {
        let Some(active) = build.active else {
            return (
                Some(false),
                Some(format!(
                    "{} was recorded before lunar said which features are active; build it again",
                    build.name
                )),
            );
        };
        if active.contains(id) {
            return (Some(true), None);
        }
        let why = feature_missing(id, owner, view)
            .unwrap_or_else(|| format!("feature {id} is not active in {}", build.name));
        return (Some(false), Some(why));
    }
    match view.index {
        Err(why) => (None, Some(format!("the vendor source was not read: {why}"))),
        Ok(_) => match feature_missing(id, owner, view) {
            Some(why) => (Some(false), Some(why)),
            None => (None, Some(DECIDED_BY_THE_BUILD.to_string())),
        },
    }
}

/// Why the vendor source cannot have the feature `id` for a plugin of
/// vendor `owner`; `None` when it can or was not read.
fn feature_missing(id: &str, owner: Option<&str>, view: View<'_>) -> Option<String> {
    let index = view.index.ok()?;
    if index.aliases.contains_key(id) {
        return Some(format!("{id} is an alias; requires names feature IDs"));
    }
    match target_for(index, owner, id) {
        Target::Absent(vendor) => Some(vendor.reason()),
        Target::Unknown => Some(format!("there is no feature {id} in the vendor source")),
        Target::Found => None,
    }
}

/// A plugin that a vendor of the indexed source or a vendor without
/// features (at its locked commit) declares, with its plugin.toml.
#[derive(Debug, Clone, Copy)]
pub struct Declared<'a> {
    /// The vendor whose vendor.toml lists it.
    pub vendor: &'a str,
    pub manifest: &'a Manifest,
}

/// One `E-PLUGIN-DEP` problem: the plugin, its vendor and the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationProblem {
    pub vendor: String,
    pub plugin: String,
    pub message: String,
}

/// What breaks the rules of `requires` among the plugins `declared` that
/// the vendors of `index` declare: a plugin names plugins and features of
/// its own vendor and of the vendors it requires; a plugin that manages
/// the build names in hard entries only plugins of its own vendor or of
/// one it requires without `optional`, and so does every plugin those
/// name in turn, none of which has a hard feature entry; and no hard
/// plugin entries form a cycle. A plugin that no loaded vendor declares is
/// unknown unless an optional vendor the plugin's vendor requires is not
/// loaded (then it is reported as off, not here).
pub fn declaration_problems(
    index: &VendorIndex,
    declared: &[Declared<'_>],
) -> Vec<DeclarationProblem> {
    let mut out = Vec::new();
    let by_name: BTreeMap<&str, &Declared<'_>> = declared
        .iter()
        .map(|d| (d.manifest.name.as_str(), d))
        .collect();
    for d in declared {
        let deps = vendor_deps(index, d.vendor);
        let owner = d.vendor;
        let builds = manages_build(d.manifest);
        let mut push = |message: String| {
            out.push(DeclarationProblem {
                vendor: owner.to_string(),
                plugin: d.manifest.name.clone(),
                message,
            });
        };
        for entry in &d.manifest.requires {
            if let Some(target) = &entry.plugin {
                let hard_for_build = builds && !entry.optional;
                match declarer(index, target) {
                    Some(vendor) if !deps.may_name(vendor) => push(format!(
                        "requires plugin {target} of vendor {vendor}, which vendor {owner} does not require"
                    )),
                    Some(vendor) if hard_for_build && !deps.may_name_hard(vendor) => push(format!(
                        "requires plugin {target} of vendor {vendor} in a hard entry, but vendor {owner} requires vendor {vendor} only as optional; a plugin that manages the build needs plugins that are there at every build"
                    )),
                    Some(_) => {}
                    None if !hard_for_build && !absent_of(index, &deps).is_empty() => {}
                    None => push(format!(
                        "requires plugin {target}, which neither vendor {owner} nor a vendor it requires declares"
                    )),
                }
            }
            if let Some(id) = &entry.feature {
                if index.aliases.contains_key(id) {
                    push(format!(
                        "requires {id}, an alias; requires names feature IDs"
                    ));
                    continue;
                }
                let vendor = match target_for(index, Some(owner), id) {
                    Target::Found => index.vendor_of(id).to_string(),
                    Target::Absent(vendor) => vendor.id.clone(),
                    Target::Unknown => {
                        push(format!(
                            "requires feature {id}, which is not a feature of the vendor source"
                        ));
                        continue;
                    }
                };
                if !deps.may_name(&vendor) {
                    push(format!(
                        "requires feature {id} of vendor {vendor}, which vendor {owner} does not require"
                    ));
                }
            }
        }
        // The closure of a plugin that manages the build, past its own
        // entries (checked above).
        if builds {
            let mut seen = BTreeSet::from([d.manifest.name.as_str()]);
            let mut queue: Vec<&str> = hard_plugins(d.manifest).collect();
            while let Some(name) = queue.pop() {
                if !seen.insert(name) {
                    continue;
                }
                let Some(member) = by_name.get(name) else {
                    continue;
                };
                if let Some(entry) = member
                    .manifest
                    .requires
                    .iter()
                    .find(|entry| !entry.optional && entry.feature.is_some())
                {
                    push(format!(
                        "needs plugin {name}, which has the hard entry {}; the plugins that a plugin managing the build needs name only plugins in hard entries",
                        entry.label()
                    ));
                }
                let member_deps = vendor_deps(index, member.vendor);
                for target in hard_plugins(member.manifest) {
                    match declarer(index, target) {
                        Some(vendor) if member_deps.may_name_hard(vendor) => queue.push(target),
                        Some(vendor) => push(format!(
                            "needs plugin {name}, whose hard entry plugin {target} belongs to vendor {vendor}, which vendor {} does not require without optional",
                            member.vendor
                        )),
                        // The member's own check skips a name that a
                        // missing optional vendor may declare; this
                        // closure needs it at every build.
                        None if !absent_of(index, &member_deps).is_empty() => push(format!(
                            "needs plugin {name}, whose hard entry plugin {target} no loaded vendor declares"
                        )),
                        // Reported for the member itself.
                        None => {}
                    }
                }
            }
        }
    }
    for cycle in hard_cycles(declared) {
        let first = cycle[0];
        let vendor = by_name
            .get(first)
            .map_or_else(String::new, |d| d.vendor.to_string());
        out.push(DeclarationProblem {
            vendor,
            plugin: first.to_string(),
            message: format!("hard plugin entries form a cycle: {}", cycle.join(" -> ")),
        });
    }
    out
}

/// The plugins that the hard entries of `manifest` name.
fn hard_plugins(manifest: &Manifest) -> impl Iterator<Item = &str> {
    manifest
        .requires
        .iter()
        .filter(|entry| !entry.optional)
        .filter_map(|entry| entry.plugin.as_deref())
}

/// Cycles of hard plugin entries among `declared`, each starting at its
/// smallest name and closed with it. One depth-first walk: when hard
/// entries form a cycle, at least one cycle is reported, though not every
/// cycle, nor every plugin in one, need be.
fn hard_cycles<'a>(declared: &'a [Declared<'a>]) -> Vec<Vec<&'a str>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Open,
        Done,
    }
    let edges: BTreeMap<&str, Vec<&str>> = declared
        .iter()
        .map(|d| (d.manifest.name.as_str(), hard_plugins(d.manifest).collect()))
        .collect();
    let mut marks: BTreeMap<&str, Mark> = BTreeMap::new();
    let mut found: BTreeSet<Vec<&str>> = BTreeSet::new();
    for start in edges.keys() {
        if marks.contains_key(start) {
            continue;
        }
        marks.insert(start, Mark::Open);
        let mut stack = vec![(*start, 0usize)];
        while let Some((node, next)) = stack.last_mut() {
            let node = *node;
            let targets = edges.get(node).map_or(&[][..], Vec::as_slice);
            let Some(&target) = targets.get(*next) else {
                marks.insert(node, Mark::Done);
                stack.pop();
                continue;
            };
            *next += 1;
            if !edges.contains_key(target) {
                continue;
            }
            match marks.get(target) {
                None => {
                    marks.insert(target, Mark::Open);
                    stack.push((target, 0));
                }
                Some(Mark::Open) => {
                    let from = stack
                        .iter()
                        .position(|(name, _)| *name == target)
                        .unwrap_or(0);
                    let mut cycle: Vec<&str> =
                        stack[from..].iter().map(|(name, _)| *name).collect();
                    let smallest = cycle
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, name)| **name)
                        .map_or(0, |(at, _)| at);
                    cycle.rotate_left(smallest);
                    cycle.push(cycle[0]);
                    found.insert(cycle);
                }
                Some(Mark::Done) => {}
            }
        }
    }
    found.into_iter().collect()
}

/// The error of a plugin that has to run but whose hard entries are not
/// met: `plugin.dependency_unmet`.
pub fn unmet_error(problems: Vec<String>, next: impl Into<String>) -> ConfigError {
    ConfigError::many(problems)
        .with_code("plugin.dependency_unmet")
        .with_hint("make what each line names available (lock the vendor's plugins, load the vendor), or remove the entry from requires of the plugin's plugin.toml")
        .with_next(next)
}

/// The error of `lunar vendor lock` for `E-PLUGIN-DEP` problems:
/// `plugin.dependency_invalid`.
pub fn invalid_error(problems: &[DeclarationProblem]) -> ConfigError {
    ConfigError::many(
        problems
            .iter()
            .map(|p| {
                format!(
                    "{} vendor {}: plugin {}: {}",
                    crate::build::problem::codes::E_PLUGIN_DEP,
                    p.vendor,
                    p.plugin,
                    p.message
                )
            })
            .collect(),
    )
    .with_code("plugin.dependency_invalid")
    .with_hint("name in requires only plugins and features of the plugin's own vendor and of the vendors it requires; a plugin with hooks or keys names only plugins that are there at every build")
    .with_next("lunar vendor check")
}

#[cfg(test)]
#[path = "requires_tests.rs"]
mod tests;
