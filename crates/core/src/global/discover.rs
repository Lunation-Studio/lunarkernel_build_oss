// SPDX-License-Identifier: Apache-2.0
//! Finding the global plugins: each vendor of global.toml read at its
//! recorded commit from its bare repository, each row compared with what
//! that commit declares, the usable plugins extracted for a command.
//!
//! A vendor is read only while `refs/tags/<tag>` of its bare repository
//! peels to the commit that global.toml records, and its vendor.toml there
//! has no namespace and requires no other vendor. A plugin runs only while
//! the row that its plugin.toml at that commit gives
//! ([`super::approval_row`]) equals its row of global.toml, field by
//! field. Whatever fails is listed as unavailable with the reason; it
//! never stops the project's own plugins.
//!
//! The project lunar runs in decides only what is left out
//! ([`GlobalPlugins::shadow`], [`GlobalPlugins::outside_project`]): a
//! global plugin never stands in for one of the project's.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};

use super::{Document, GlobalPlugin, GlobalVendor, Store, approval_row, bare_repository, usable};
use crate::build::index::VendorIndex;
use crate::build::vendor_manifest::VendorDep;
use crate::config::VendorEntry;
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::{Home, remove_tree};
use crate::plugin::api::Requirement;
use crate::plugin::sandbox::{self, Bwrap};
use crate::plugin::vendor::{Declared, FetchError, FetchedPlugin};
use crate::plugin::{Manifest, Origin, Permission, Plugin, cargo, requires, tree};

/// A directory of extracted global plugins, removed when dropped.
#[derive(Debug)]
pub struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// The global plugins of one command.
#[derive(Debug, Default)]
pub struct GlobalPlugins {
    /// The vendors of global.toml, by ID.
    pub vendors: Vec<GlobalVendor>,
    /// The plugins that may run, each extracted from its commit, by name.
    pub plugins: Vec<Plugin>,
    /// The plugins that may not, each with why.
    pub unavailable: Vec<Unavailable>,
    /// What the command says about them: the global vendors and plugins
    /// that the project shadows.
    pub notes: Vec<String>,
    /// Where the plugins were extracted; removed with this value.
    pub scratch: Option<Scratch>,
}

/// A plugin of a global vendor that may not run here.
#[derive(Debug, Clone)]
pub struct Unavailable {
    pub name: String,
    /// `global:<id>`.
    pub from: String,
    /// The plugin directory in the vendor repository.
    pub path: String,
    /// The commands it provides, as its row or plugin.toml lists them.
    pub commands: Vec<String>,
    pub reason: String,
    /// The code of the error of a command that names it.
    pub code: &'static str,
    /// What makes it run again, when anything does.
    pub next: Option<String>,
    /// What the project has in its place: `vendor:<id>`, or the label of
    /// the project's plugin of that name.
    pub shadowed_by: Option<String>,
    /// Its plugin.toml at the commit, when it was read.
    pub manifest: Option<Manifest>,
    pub text: Option<String>,
}

impl Unavailable {
    /// `plugin <name> of global:<id> (<path>) does not run: <reason>`.
    pub fn note(&self) -> String {
        let mut note = format!(
            "plugin {} of {} ({}) does not run: {}",
            self.name, self.from, self.path, self.reason
        );
        if let Some(next) = &self.next {
            note.push_str(&format!("; run `{next}`"));
        }
        note
    }

    /// The error of a command that names it.
    pub fn error(&self) -> ConfigError {
        let error = ConfigError::new(format!(
            "plugin {} of {} ({}) does not run: {}",
            self.name, self.from, self.path, self.reason
        ))
        .with_code(self.code);
        match &self.next {
            Some(next) => error
                .with_hint("global.toml approves a global plugin as its commit declares it; update the global vendor and review the change on the terminal")
                .with_next(next.clone()),
            None => error.with_next("lunar plugin list"),
        }
    }
}

/// `lunar vendor update --global <id>`.
fn update(id: &str) -> String {
    format!("lunar vendor update --global {id}")
}

/// global.toml as it is now, its lock held only while it is read; an
/// empty document when no `--global` command made it, or when lunar has
/// no place for it (neither XDG_DATA_HOME nor HOME is set). `project` is
/// the root of the project lunar runs in, if any.
pub fn approved(project: Option<&Path>) -> Result<Document> {
    match super::dir() {
        Ok(data) => approved_in(&data, project),
        Err(_) => Ok(Document::new()),
    }
}

/// [`approved`] of the data directory `data`.
pub(crate) fn approved_in(data: &Path, project: Option<&Path>) -> Result<Document> {
    match Store::shared_in(data.to_path_buf(), project)? {
        Some(store) => store.read(),
        None => Ok(Document::new()),
    }
}

/// The note for the command `word` that the project's plugin `by` (its
/// name and where it comes from) provides, when a row of `document`
/// provides it too: the project's runs, and the global one is not used.
pub fn shadowed_command(document: &Document, word: &str, by: &str) -> Option<String> {
    let row = document
        .plugin
        .iter()
        .find(|row| row.commands.iter().any(|c| c == word))?;
    Some(format!(
        "command {word} runs {by}; plugin {} of {} provides it too and is not used in this project",
        row.name, row.from
    ))
}

/// The global plugins: each vendor of global.toml read from its bare
/// repository at its recorded commit, its usable plugins extracted into a
/// private directory of the cache of the global plugins ([`scratch_dir`]),
/// never below `home`, which may be the project's. `project` is the root
/// of the project lunar runs in, if any: the data directory and the cache
/// of the global plugins must lie outside it. An error makes the whole global
/// part unusable: global.toml or a directory that lunar cannot trust.
/// Without a place for global.toml (neither XDG_DATA_HOME nor HOME is
/// set) there are none.
pub fn discover(project: Option<&Path>, home: &Home) -> Result<GlobalPlugins> {
    let Ok(data) = super::dir() else {
        return Ok(GlobalPlugins::default());
    };
    discover_in(&data, crate::infra::user_dir::cache_base(), project, home)
}

/// [`discover`] with the data directory `data` and the cache base
/// `cache` (`$XDG_CACHE_HOME/lunar`).
pub(crate) fn discover_in(
    data: &Path,
    cache: Option<PathBuf>,
    project: Option<&Path>,
    home: &Home,
) -> Result<GlobalPlugins> {
    let mut out = GlobalPlugins::default();
    let Some(store) = Store::shared_in(data.to_path_buf(), project)? else {
        return Ok(out);
    };
    let document = store.read()?;
    let mut vendors = document.vendor.clone();
    vendors.sort_by(|a, b| a.id.cmp(&b.id));
    if vendors.is_empty() {
        return Ok(out);
    }
    let tmp = home.tmp_dir()?;
    let mut found: Vec<(&GlobalVendor, PathBuf, Vec<Declared>)> = Vec::new();
    for vendor in &vendors {
        let repo = store.repository_path(&vendor.url)?;
        match read_vendor(&tmp, &repo, vendor, &document) {
            Ok(read) => {
                out.unavailable.extend(read.unavailable);
                found.push((vendor, repo, read.runs));
            }
            Err((code, why)) => {
                let rows = document.plugins_of(&vendor.id);
                out.unavailable.extend(rows.map(|row| Unavailable {
                    name: row.name.clone(),
                    from: row.from.clone(),
                    path: row.path.clone(),
                    commands: row.commands.clone(),
                    reason: why.clone(),
                    code,
                    next: Some(update(&vendor.id)),
                    shadowed_by: None,
                    manifest: None,
                    text: None,
                }));
            }
        }
    }
    if found.iter().any(|(_, _, declared)| !declared.is_empty()) {
        let cache = super::plugin_cache_in(cache, project)?;
        let dir = scratch_dir(&cache)?;
        let scratch = Scratch(dir.clone());
        let mut count = 0;
        for (vendor, repo, declared) in &found {
            for d in declared {
                // <scratch>/<n>/<vendor id>/<path>: a directory of its own
                // each.
                let one = dir.join(count.to_string()).join(&vendor.id);
                count += 1;
                if let Err(err) = extract(&dir, repo, &vendor.commit, d, &one) {
                    let _ = remove_tree(&one);
                    out.unavailable.push(Unavailable {
                        name: d.manifest.name.clone(),
                        from: vendor.from(),
                        path: d.path.clone(),
                        commands: d.manifest.commands.clone(),
                        reason: format!("it cannot be extracted from its commit: {err:#}"),
                        code: "config.invalid",
                        next: None,
                        shadowed_by: None,
                        manifest: Some(d.manifest.clone()),
                        text: Some(d.text.clone()),
                    });
                    continue;
                }
                out.plugins.push(Plugin {
                    name: d.manifest.name.clone(),
                    dir: one.join(&d.path),
                    manifest: d.manifest.clone(),
                    manifest_text: d.text.clone(),
                    origin: Origin::Global {
                        id: vendor.id.clone(),
                        url: vendor.identity(),
                        path: d.path.clone(),
                        commit: vendor.commit.clone(),
                        cache: cache.clone(),
                    },
                    extracted: Some(one.clone()),
                });
            }
        }
        out.scratch = Some(scratch);
    }
    out.vendors = vendors;
    out.plugins.sort_by(|a, b| a.name.cmp(&b.name));
    out.unavailable.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The directory below the cache of the global plugins where this command
/// extracts them.
const SCRATCH_DIR: &str = "tmp";

/// A new directory of the checked cache of the global plugins `cache`
/// for this command's extractions: `<cache>/tmp/<pid>-<time>`. Both are
/// made and opened through open directories and left lunar's user's
/// alone (0700). Later steps use the path again, so nobody else can
/// change what is keyed, built and run only while no directory above
/// `$XDG_CACHE_HOME/lunar` is writable by another user: the check of the
/// ancestors refuses other users' and world-writable ones, but allows a
/// group-writable one, as for the index cache. `tmp` is never the key of
/// a vendor there (16 hexadecimal digits). The directory is always made
/// anew: a name that is taken is never used, and another is tried.
fn scratch_dir(cache: &Path) -> Result<PathBuf> {
    scratch_dir_named(cache, |again| {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        match again {
            0 => format!("{}-{stamp}", std::process::id()),
            _ => format!("{}-{stamp}-{again}", std::process::id()),
        }
    })
}

/// How many names [`scratch_dir`] tries.
const SCRATCH_TRIES: u32 = 8;

/// [`scratch_dir`] with the name that `name` gives for each try.
fn scratch_dir_named(cache: &Path, name: impl Fn(u32) -> String) -> Result<PathBuf> {
    let rules = super::CACHE_RULES;
    let Some(handle) = rules.own_dir(cache)? else {
        return Err(rules
            .unusable(
                format!(
                    "the cache of the global plugins {} vanished",
                    cache.display()
                ),
                cache,
            )
            .into());
    };
    let tmp = cache.join(SCRATCH_DIR);
    let parent = rules.own_child(&handle, SCRATCH_DIR, &tmp)?;
    private(&parent, &tmp)?;
    for again in 0..SCRATCH_TRIES {
        let name = name(again);
        let dir = tmp.join(&name);
        // mkdirat makes it or fails: a directory or a link already there
        // is never taken over.
        match tree::make_dir_at(&parent, name.as_ref(), 0o700) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot create {}", dir.display()));
            }
        }
        let child = rules.own_child(&parent, &name, &dir)?;
        private(&child, &dir)?;
        return Ok(dir);
    }
    Err(ConfigError::new(format!(
        "cannot make a new directory in {}: the {SCRATCH_TRIES} names tried are all taken",
        tmp.display()
    ))
    .with_code("config.invalid")
    .with_exit_code(1)
    .with_hint(format!(
        "run the command again; if it fails again, remove the directories in {} that no running lunar uses",
        tmp.display()
    ))
    .with_next(format!("ls -l {}", tmp.display()))
    .into())
}

/// Sets the mode of the open directory `handle` (at `path`) to 0700.
fn private(handle: &fs::File, path: &Path) -> Result<()> {
    handle
        .set_permissions(fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot set the mode of {}", path.display()))
}

/// Why a global vendor cannot be read at all: the code of the error and
/// the reason.
type Refused = (&'static str, String);

/// The plugins of one global vendor at its commit.
struct VendorRead {
    /// Those whose rows hold.
    runs: Vec<Declared>,
    /// The others, with why.
    unavailable: Vec<Unavailable>,
}

/// The plugins of the global vendor `vendor` at its commit of the bare
/// repository `repo`, as the rows of `document` approve them.
fn read_vendor(
    tmp: &Path,
    repo: &Path,
    vendor: &GlobalVendor,
    document: &Document,
) -> Result<VendorRead, Refused> {
    match bare_repository(tmp, repo) {
        Ok(true) => {}
        Ok(false) => {
            return Err((
                "config.invalid",
                format!("its bare repository {} is missing", repo.display()),
            ));
        }
        Err(err) => return Err(("config.invalid", format!("{err:#}"))),
    }
    let peeled = peel(tmp, repo, &vendor.tag).map_err(|err| {
        (
            "trust.unconfirmed",
            format!("refs/tags/{} cannot be read: {err:#}", vendor.tag),
        )
    })?;
    if peeled != vendor.commit {
        return Err(moved(vendor, &peeled));
    }
    let (manifest, declarations) =
        crate::plugin::vendor::declared_featureless(tmp, repo, &vendor.id, &vendor.commit, || {
            Ok(Vec::new())
        })
        .map_err(|err| ("trust.unconfirmed", format!("{err:#}")))?;
    let required = hard(&manifest.requires);
    if !required.is_empty() {
        return Err((
            "trust.unconfirmed",
            format!(
                "its vendor.toml at {} requires {}, and only a project loads other vendors",
                vendor.commit,
                required.join(", ")
            ),
        ));
    }
    let mut runs: Vec<Declared> = Vec::new();
    let mut unavailable = Vec::new();
    let not_run = |declared: &Declared, reason: String, next: Option<String>| Unavailable {
        name: declared.manifest.name.clone(),
        from: vendor.from(),
        path: declared.path.clone(),
        commands: declared.manifest.commands.clone(),
        reason,
        code: if next.is_some() {
            "trust.unconfirmed"
        } else {
            "config.invalid"
        },
        next,
        shadowed_by: None,
        manifest: Some(declared.manifest.clone()),
        text: Some(declared.text.clone()),
    };
    for declared in declarations.plugins {
        if let Some(reason) = usable(&declared.manifest) {
            unavailable.push(not_run(&declared, reason, None));
            continue;
        }
        let read = approval_row(
            &declared.manifest,
            &vendor.id,
            &declared.path,
            &vendor.commit,
        );
        let Some(row) = document
            .plugins_of(&vendor.id)
            .find(|row| row.name == read.name)
        else {
            let reason = "global.toml has no row of it: it was never approved".to_string();
            unavailable.push(not_run(&declared, reason, Some(update(&vendor.id))));
            continue;
        };
        let fields = differences(row, &read);
        if !fields.is_empty() {
            let reason = format!(
                "its plugin.toml at {} differs from its row of global.toml in {}",
                vendor.commit,
                fields.join(", ")
            );
            unavailable.push(not_run(&declared, reason, Some(update(&vendor.id))));
            continue;
        }
        runs.push(declared);
    }
    for row in document.plugins_of(&vendor.id) {
        let declared = runs.iter().any(|d| d.manifest.name == row.name)
            || unavailable.iter().any(|u| u.name == row.name);
        if !declared {
            unavailable.push(Unavailable {
                name: row.name.clone(),
                from: row.from.clone(),
                path: row.path.clone(),
                commands: row.commands.clone(),
                reason: format!(
                    "global.toml has a row of it, but vendor.toml at {} does not declare it",
                    vendor.commit
                ),
                code: "trust.unconfirmed",
                next: Some(update(&vendor.id)),
                shadowed_by: None,
                manifest: None,
                text: None,
            });
        }
    }
    Ok(VendorRead { runs, unavailable })
}

/// The fields in which the row `recorded` of global.toml differs from the
/// row `read` that the commit gives: each field compared on its own, so
/// that a field added to [`GlobalPlugin`] must be added here too.
fn differences(recorded: &GlobalPlugin, read: &GlobalPlugin) -> Vec<&'static str> {
    let GlobalPlugin {
        name,
        from,
        path,
        commit,
        permission,
        commands,
        reads,
    } = recorded;
    let mut fields = Vec::new();
    if *name != read.name {
        fields.push("name");
    }
    if *from != read.from {
        fields.push("from");
    }
    if *path != read.path {
        fields.push("path");
    }
    if *commit != read.commit {
        fields.push("commit");
    }
    if *permission != read.permission {
        fields.push("permission");
    }
    if *commands != read.commands {
        fields.push("commands");
    }
    if *reads != read.reads {
        fields.push("reads");
    }
    fields
}

/// The commit that `refs/tags/<tag>` of the bare repository `repo` peels
/// to; git looks for no repository above it.
fn peel(tmp: &Path, repo: &Path, tag: &str) -> Result<String> {
    let out = git::clone_output(
        tmp,
        repo,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/tags/{tag}^{{commit}}"),
        ],
    )?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Why the vendor `vendor` is not read: its tag peels to `peeled`.
fn moved(vendor: &GlobalVendor, peeled: &str) -> Refused {
    (
        "trust.unconfirmed",
        format!(
            "refs/tags/{} of its bare repository is commit {peeled}, but global.toml records {}",
            vendor.tag, vendor.commit
        ),
    )
}

/// The IDs of the hard `requires` of `requires`: a vendor with features,
/// or one without features that is not optional.
fn hard(requires: &[VendorDep]) -> Vec<String> {
    requires
        .iter()
        .filter_map(|dep| match dep {
            VendorDep::Hard(id) => Some(id.clone()),
            VendorDep::Plugins(dep) if !dep.optional => Some(dep.id.clone()),
            VendorDep::Plugins(_) | VendorDep::Optional(_) => None,
        })
        .collect()
}

/// Extracts the plugin directory of `declared` at `commit` of the bare
/// repository `repo` into `one`, and checks a Rust plugin's Cargo inputs
/// as a vendor's are checked. `tmp` is git's temporary directory: the
/// private directory that holds `one`.
fn extract(tmp: &Path, repo: &Path, commit: &str, declared: &Declared, one: &Path) -> Result<()> {
    fs::create_dir_all(one).with_context(|| format!("cannot create {}", one.display()))?;
    crate::build::vendor::archive(tmp, repo, commit, std::slice::from_ref(&declared.path), one)?;
    if declared.manifest.entry.cargo.is_none() {
        return Ok(());
    }
    // The tree's own entries too: the export can leave some out.
    let listing = git::locked_output(
        tmp,
        repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            commit,
            "--",
            &declared.path,
        ],
    )?;
    let locked = crate::plugin::cargo_inputs::locked_entries(&listing, &declared.path)?;
    crate::plugin::vendor::cargo_inputs_checked(
        declared,
        &one.join(&declared.path),
        &locked.problems,
    )
}

/// Whether the URLs `a` and `b` name one repository: equal once
/// normalized, or as written when one does not normalize.
fn same_url(a: &str, b: &str) -> bool {
    let key = |url: &str| crate::config::trust::normalize(url).unwrap_or_else(|_| url.to_string());
    key(a) == key(b)
}

impl GlobalPlugins {
    /// Leaves out what the project shadows: a global vendor with the ID or
    /// the URL of a vendor of lunar.toml (`vendors`) whole, and a global
    /// plugin with the name of one that the project uses (`names`: each
    /// name with the label of where it comes from). Each gets a note.
    pub fn shadow(&mut self, vendors: &[VendorEntry], names: &BTreeMap<String, String>) {
        let mut skipped: BTreeMap<String, String> = BTreeMap::new();
        for global in &self.vendors {
            let Some(entry) = vendors
                .iter()
                .find(|entry| entry.id == global.id || same_url(&entry.url, &global.url))
            else {
                continue;
            };
            self.notes.push(format!(
                "global vendor {} ({}) is not used in this project: lunar.toml has vendor {} ({})",
                global.id, global.url, entry.id, entry.url
            ));
            skipped.insert(global.from(), format!("vendor:{}", entry.id));
        }
        let mut kept = Vec::new();
        for plugin in std::mem::take(&mut self.plugins) {
            let from = plugin.origin.label();
            let by = match (skipped.get(&from), names.get(&plugin.name)) {
                (Some(by), _) => by.clone(),
                (None, Some(by)) => {
                    self.notes.push(format!(
                        "plugin {} of {from} is not used in this project: the plugin of that name from {by} wins",
                        plugin.name
                    ));
                    by.clone()
                }
                (None, None) => {
                    kept.push(plugin);
                    continue;
                }
            };
            self.unavailable.push(left_out(
                &plugin,
                format!("{by} shadows it in this project"),
                "cli.command_unknown",
                Some(by),
            ));
        }
        self.plugins = kept;
        // Those that do not run anyway: shadowed all the same.
        for unavailable in &mut self.unavailable {
            if unavailable.shadowed_by.is_some() {
                continue;
            }
            if let Some(by) = skipped.get(&unavailable.from) {
                unavailable.shadowed_by = Some(by.clone());
            } else if let Some(by) = names.get(&unavailable.name) {
                self.notes.push(format!(
                    "plugin {} of {} is not used in this project: the plugin of that name from {by} wins",
                    unavailable.name, unavailable.from
                ));
                unavailable.shadowed_by = Some(by.clone());
            }
        }
        self.unavailable.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// Leaves out, outside a project, the plugins that read a source: every
    /// source is a project's.
    pub fn outside_project(&mut self) {
        let mut kept = Vec::new();
        for plugin in std::mem::take(&mut self.plugins) {
            if plugin.manifest.reads.is_empty() {
                kept.push(plugin);
                continue;
            }
            let reason = format!(
                "it needs a project: it reads the {} source of one, and lunar runs outside a project",
                plugin.manifest.reads.join(", ")
            );
            self.unavailable
                .push(left_out(&plugin, reason, "project.not_found", None));
        }
        self.plugins = kept;
        self.unavailable.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// The plugin that provides the command `word`: `None` when no global
    /// plugin does; the error of an unavailable one that does, and
    /// `trust.conflict` for two.
    pub fn provider(&self, word: &str) -> Result<Option<&Plugin>> {
        let matches: Vec<&Plugin> = self
            .plugins
            .iter()
            .filter(|p| p.manifest.commands.iter().any(|c| c == word))
            .collect();
        match matches.as_slice() {
            [] => match self
                .unavailable
                .iter()
                .find(|u| u.commands.iter().any(|c| c == word))
            {
                Some(unavailable) => Err(unavailable.error().into()),
                None => Ok(None),
            },
            [one] => Ok(Some(*one)),
            _ => {
                let providers: Vec<String> = matches
                    .iter()
                    .map(|p| format!("{} ({})", p.name, p.origin.label()))
                    .collect();
                Err(ConfigError::new(format!(
                    "command {word} has more than one global provider: {}",
                    providers.join(", ")
                ))
                .with_code("trust.conflict")
                .with_hint("global.toml was changed by hand; remove those global vendors and add them again")
                .with_next("lunar vendor show --global")
                .into())
            }
        }
    }

    /// The names of the global plugins, available or not.
    pub fn names(&self) -> BTreeSet<&str> {
        self.plugins
            .iter()
            .map(|p| p.name.as_str())
            .chain(self.unavailable.iter().map(|u| u.name.as_str()))
            .collect()
    }
}

/// The vendor source that the `requires` of a global plugin see.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// lunar runs outside a project, which has no features.
    Outside,
    /// The project's at its locked commits, or why it was not read.
    Project(&'a std::result::Result<VendorIndex, String>),
}

impl GlobalPlugins {
    /// The judged `requires` of the global plugin `plugin` and why it
    /// cannot run (`None` when it can), in a graph of the global plugins
    /// alone. In a project, the feature entries of `plugin` and of every
    /// plugin reached through its plugin entries are judged against the
    /// project's vendor source only when the approved `reads` of `plugin`
    /// has `vendor`; otherwise the build decides them, so that `plugin`
    /// learns nothing of the features of the project, not even through a
    /// plugin it names. So for a plugin that does not read the vendor
    /// source, the plugins it names count as met as far as features go.
    /// Outside a project there are no features: a feature entry is not met.
    pub fn judged(
        &self,
        plugin: &Plugin,
        source: Source<'_>,
    ) -> (Vec<Requirement>, Option<String>) {
        if plugin.manifest.requires.is_empty() {
            return (Vec::new(), None);
        }
        let mut graph = requires::Graph::new("the global plugins");
        for p in &self.plugins {
            graph.add(requires::Node::of(p, None));
        }
        for unavailable in &self.unavailable {
            graph.add_broken(&unavailable.name, unavailable.reason.clone());
        }
        let reads = plugin.manifest.reads.iter().any(|r| r == "vendor");
        let index = match source {
            Source::Outside => Err("lunar runs outside a project, which has no features"),
            Source::Project(index) if reads => index.as_ref().map_err(String::as_str),
            Source::Project(_) => Err("the plugin does not read the vendor source"),
        };
        let none = BTreeSet::new();
        let build = match source {
            Source::Outside => Some(requires::Built {
                name: "a run outside a project",
                active: Some(&none),
            }),
            Source::Project(_) => None,
        };
        let view = requires::View { index, build };
        let judged = graph.judge(&plugin.name, view);
        let judged = match source {
            Source::Project(_) if !reads => requires::decided_by_the_build(judged),
            _ => judged,
        };
        (judged, graph.unmet(&plugin.name, view))
    }
}

/// The [`Unavailable`] of the extracted `plugin`, left out for `reason`.
fn left_out(
    plugin: &Plugin,
    reason: String,
    code: &'static str,
    shadowed_by: Option<String>,
) -> Unavailable {
    let path = match &plugin.origin {
        Origin::Global { path, .. } => path.clone(),
        _ => String::new(),
    };
    Unavailable {
        name: plugin.name.clone(),
        from: plugin.origin.label(),
        path,
        commands: plugin.manifest.commands.clone(),
        reason,
        code,
        next: None,
        shadowed_by,
        manifest: Some(plugin.manifest.clone()),
        text: Some(plugin.manifest_text.clone()),
    }
}

/// `lunar plugin fetch --global`: the Cargo dependencies of every Rust
/// plugin of `found` (as discovered, nothing left out for a project),
/// always in the network sandbox, into the cache of the global plugins.
/// `helper` is lunar itself, for the sandbox probe.
pub fn fetch(found: &GlobalPlugins, home: &Home, helper: &Path) -> Vec<FetchedPlugin> {
    fetch_with(
        found,
        home,
        || sandbox::available(helper, true),
        cargo::fetch_vendor,
    )
}

/// [`fetch`] with the network sandbox that `network` finds, each plugin
/// fetched by `fetch` (with the isolation it is given).
pub(crate) fn fetch_with(
    found: &GlobalPlugins,
    home: &Home,
    network: impl Fn() -> Result<Bwrap, sandbox::Unavailable>,
    fetch: impl Fn(&Home, &Plugin, &cargo::FetchIsolation) -> Result<()>,
) -> Vec<FetchedPlugin> {
    let mut fetched = Vec::new();
    for plugin in &found.plugins {
        if plugin.manifest.entry.cargo.is_none() {
            continue;
        }
        let Origin::Global { path, commit, .. } = &plugin.origin else {
            continue;
        };
        let result = network()
            .map_err(|unavailable| {
                sandbox::unavailable(
                    &plugin.name,
                    "network (the fetch of its Cargo dependencies)",
                    &unavailable,
                    false,
                )
            })
            .map(cargo::FetchIsolation::Sandbox)
            .and_then(|isolation| {
                fetch(home, plugin, &isolation)?;
                Ok(isolation)
            });
        let (cargo, error) = match result {
            Ok(isolation) => (Some(fetched_by(&isolation)), None),
            Err(err) => (None, Some(FetchError::new(&err))),
        };
        fetched.push(FetchedPlugin {
            name: plugin.name.clone(),
            from: plugin.origin.label(),
            path: path.clone(),
            commit: commit.clone(),
            cargo,
            error,
        });
    }
    fetched.sort_by(|a, b| a.name.cmp(&b.name));
    fetched
}

/// How a fetch with `isolation` ran, as `lunar plugin fetch` reports it.
fn fetched_by(isolation: &cargo::FetchIsolation) -> Permission {
    match isolation {
        cargo::FetchIsolation::Sandbox(_) => Permission::Network,
        cargo::FetchIsolation::Host => Permission::Host,
    }
}

#[cfg(test)]
#[path = "discover_tests.rs"]
mod tests;
