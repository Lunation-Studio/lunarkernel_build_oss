// SPDX-License-Identifier: Apache-2.0
//! `lunar index`: the checks and derived files of an index repository,
//! run in its root directory without a project (`check`, `bless`), and the
//! index cache of lunar's user (`update`, `list`). Also the commands that
//! read the cache: `lunar vendor search`, `lunar vendor info` and
//! `lunar plugin search`, in a project or outside one.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::Cli;
use crate::commands::common::{Context, short};
use crate::output::{FieldBlock, Output, Table};
use lunar_core::build::problem::{Level, Problem};
use lunar_core::build::vendor_manifest::VendorDep;
use lunar_core::config::VendorEntry;
use lunar_core::index::cache::Cache;
use lunar_core::index::catalog::{
    self, Catalog, IndexState, Listing, Mode, Release, Source, State, Vendor,
};
use lunar_core::index::format::{DerivedRelease, Kind};
use lunar_core::index::{self, Checked};
use lunar_core::infra::progress;
use lunar_core::infra::report::{EXIT_CONFIG, EXIT_OK, display_lines};

/// The index repository: the current directory.
fn root() -> Result<PathBuf> {
    std::env::current_dir().context("cannot read the current directory")
}

/// One line per problem: `<code> <level> <file> <message>`.
fn problem_lines(out: &Output, problems: &[Problem]) -> String {
    let paint = out.paint();
    problems
        .iter()
        .map(|p| {
            format!(
                "{} {} {} {}\n",
                p.code,
                paint.level(p.level),
                display_lines(&p.file),
                display_lines(&p.message)
            )
        })
        .collect()
}

fn release_line(verb: &str, release: &Checked) -> String {
    format!(
        "{verb} {} {} {}\n",
        display_lines(&release.id),
        display_lines(&release.tag),
        release.commit
    )
}

fn errors(problems: &[Problem]) -> usize {
    problems.iter().filter(|p| p.level == Level::Error).count()
}

pub(crate) fn cmd_index_check(out: &Output, base: Option<&str>, ids: &[String]) -> Result<u8> {
    let report = index::check(&root()?, base, ids, &std::env::temp_dir())?;
    out.emit(&report, || {
        let mut text: String = report
            .checked
            .iter()
            .map(|release| release_line("read", release))
            .collect();
        text.push_str(&problem_lines(out, &report.problems));
        text.push_str(&format!(
            "{} entries, {} release(s) read: {} error(s)\n",
            report.entries,
            report.checked.len(),
            errors(&report.problems)
        ));
        text
    })?;
    Ok(if errors(&report.problems) > 0 {
        EXIT_CONFIG
    } else {
        EXIT_OK
    })
}

pub(crate) fn cmd_index_bless(out: &Output, ids: &[String]) -> Result<u8> {
    let report = index::bless(&root()?, ids, &std::env::temp_dir())?;
    out.emit(&report, || {
        let mut text: String = report
            .added
            .iter()
            .map(|release| release_line("added", release))
            .collect();
        for file in &report.written {
            text.push_str(&format!("wrote {}\n", display_lines(file)));
        }
        text.push_str(&problem_lines(out, &report.problems));
        text.push_str(&format!(
            "{} file(s) written, {} row(s) added, {} error(s); review the diff\n",
            report.written.len(),
            report.added.len(),
            errors(&report.problems)
        ));
        text
    })?;
    Ok(if errors(&report.problems) > 0 {
        EXIT_CONFIG
    } else {
        EXIT_OK
    })
}

/// The indexes that a command reads and the project it runs in, if any.
struct Scope {
    ctx: Option<Context>,
    sources: Vec<Source>,
    cache: Cache,
}

impl Scope {
    /// The project of the command line when it runs in one: its indexes
    /// after the official one; outside a project the official one only.
    fn load(cli: &Cli) -> Result<Self> {
        let ctx = Context::load_optional(cli)?;
        let sources = catalog::sources(
            ctx.as_ref()
                .map_or(&[][..], |ctx| &ctx.project.config.indexes),
        );
        let cache = Cache::open(ctx.as_ref().map(|ctx| ctx.project.root.as_path()))?;
        Ok(Self {
            ctx,
            sources,
            cache,
        })
    }

    fn catalog(&self, mode: Mode) -> Result<Catalog> {
        catalog::load(&self.sources, &self.cache, mode, &std::env::temp_dir())
    }

    /// The vendor entries of lunar.toml; none outside a project.
    fn vendors(&self) -> &[VendorEntry] {
        self.ctx
            .as_ref()
            .map_or(&[][..], |ctx| &ctx.project.config.vendors)
    }
}

fn mode(offline: bool) -> Mode {
    if offline { Mode::Offline } else { Mode::Update }
}

/// Warns, on stderr, of each index that was not fetched or not read and
/// of each file of an index that breaks a rule (its entry is skipped).
fn warn_states(catalog: &Catalog) {
    for index in &catalog.indexes {
        let reason = index.reason.as_deref().unwrap_or("");
        match index.state {
            State::Updated => {}
            State::Cached if index.reason.is_some() => progress::warn(&format!(
                "index {} could not be fetched ({reason}); its cache of {} is read",
                index.name,
                index.fetched.as_deref().unwrap_or("an unknown time")
            )),
            State::Cached => {}
            State::Unavailable | State::Invalid => {
                progress::warn(&format!("index {} was not read: {reason}", index.name));
            }
        }
        for problem in &index.problems {
            progress::warn(&format!(
                "index {}: {}: {}",
                index.name, problem.file, problem.message
            ));
        }
    }
}

/// `lunar index update`: the document of [`cmd_index_update`] and
/// [`cmd_index_list`].
#[derive(Serialize)]
struct IndexesDocument<'a> {
    indexes: &'a [IndexState],
}

pub(crate) fn cmd_index_update(cli: &Cli, out: &Output) -> Result<u8> {
    let scope = Scope::load(cli)?;
    let catalog = scope.catalog(Mode::Update)?;
    for index in &catalog.indexes {
        for problem in &index.problems {
            progress::warn(&format!(
                "index {}: {}: {}",
                index.name, problem.file, problem.message
            ));
        }
    }
    out.emit(
        &IndexesDocument {
            indexes: &catalog.indexes,
        },
        || {
            let mut table = Table::new(&[]);
            for index in &catalog.indexes {
                let result = match index.state {
                    State::Updated => format!(
                        "{}  {} entries",
                        index.commit.as_deref().unwrap_or("-"),
                        index.entries
                    ),
                    State::Cached | State::Unavailable => {
                        format!("not fetched: {}", index.reason.as_deref().unwrap_or(""))
                    }
                    State::Invalid if index.fetch_failed => {
                        format!("not fetched: {}", index.reason.as_deref().unwrap_or(""))
                    }
                    State::Invalid => format!(
                        "fetched {}, not read: {}",
                        index.commit.as_deref().unwrap_or("-"),
                        index.reason.as_deref().unwrap_or("")
                    ),
                };
                table.row([index.name.clone(), index.url.clone(), result]);
            }
            table.render()
        },
    )?;
    Ok(catalog.update_exit_code())
}

pub(crate) fn cmd_index_list(cli: &Cli, out: &Output) -> Result<u8> {
    let scope = Scope::load(cli)?;
    let catalog = scope.catalog(Mode::Offline)?;
    out.emit(
        &IndexesDocument {
            indexes: &catalog.indexes,
        },
        || {
            let mut table = Table::new(&["NAME", "URL", "COMMIT", "FETCHED"]);
            for index in &catalog.indexes {
                let (commit, fetched) = match index.state {
                    State::Unavailable => ("-".to_string(), "not fetched".to_string()),
                    _ => (
                        index.commit.clone().unwrap_or_else(|| "-".to_string()),
                        index.fetched.clone().unwrap_or_else(|| "-".to_string()),
                    ),
                };
                table.row([index.name.clone(), index.url.clone(), commit, fetched]);
            }
            let mut text = table.render();
            for index in &catalog.indexes {
                if index.state == State::Invalid {
                    text.push_str(&format!(
                        "index {} is not read: {}\n",
                        index.name,
                        index.reason.as_deref().unwrap_or("")
                    ));
                }
            }
            text
        },
    )?;
    Ok(EXIT_OK)
}

/// One vendor of `lunar vendor search`.
#[derive(Serialize)]
struct Found<'a> {
    index: &'a str,
    id: &'a str,
    url: &'a str,
    /// The latest release that this lunar can use.
    tag: Option<&'a str>,
    kind: Option<&'static str>,
    name: Option<&'a str>,
    description: Option<&'a str>,
    /// The ID of the vendor entry of lunar.toml for it: the entry of the
    /// same URL.
    listed: Option<&'a str>,
    /// The URL of the vendor entry of lunar.toml that has its ID for
    /// another repository.
    id_taken_by: Option<&'a str>,
}

#[derive(Serialize)]
struct SearchDocument<'a> {
    indexes: &'a [IndexState],
    vendors: Vec<Found<'a>>,
}

pub(crate) fn cmd_vendor_search(
    cli: &Cli,
    out: &Output,
    words: &[String],
    offline: bool,
) -> Result<u8> {
    let scope = Scope::load(cli)?;
    let catalog = scope.catalog(mode(offline))?;
    warn_states(&catalog);
    catalog.require_read()?;
    let vendors: Vec<Found> = catalog
        .search(words)
        .into_iter()
        .map(|vendor| {
            let shown = vendor.shown().map(|r| &r.row);
            Found {
                index: &vendor.index,
                id: &vendor.id,
                url: &vendor.url,
                tag: vendor.latest().map(|r| r.tag.as_str()),
                kind: shown.map(|row| row.kind.as_str()),
                name: shown.map(|row| row.name.as_str()),
                description: shown.and_then(|row| row.description.as_deref()),
                listed: vendor.listed(scope.vendors()).map(|v| v.id.as_str()),
                id_taken_by: vendor.id_taken(scope.vendors()).map(|v| v.url.as_str()),
            }
        })
        .collect();
    out.emit(
        &SearchDocument {
            indexes: &catalog.indexes,
            vendors,
        },
        || {
            let found = catalog.search(words);
            if found.is_empty() {
                return "no vendor of the indexes matches\n".to_string();
            }
            let mut table = Table::new(&[]);
            for vendor in found {
                let listed = if vendor.listed(scope.vendors()).is_some() {
                    " (listed)"
                } else if vendor.id_taken(scope.vendors()).is_some() {
                    " (ID taken)"
                } else {
                    ""
                };
                let shown = vendor.shown().map(|r| &r.row);
                table.row([
                    format!("{}{listed}", vendor.listing()),
                    vendor.latest().map_or("-", |r| r.tag.as_str()).to_string(),
                    shown.map_or("-", |row| row.kind.as_str()).to_string(),
                    shown
                        .map(|row| {
                            row.description
                                .as_deref()
                                .map_or(row.name.clone(), one_line)
                        })
                        .unwrap_or_default(),
                ]);
            }
            table.render()
        },
    )?;
    Ok(EXIT_OK)
}

/// One release of `lunar vendor info`.
#[derive(Serialize)]
struct ReleaseInfo<'a> {
    #[serde(flatten)]
    release: &'a Release,
    kind: &'static str,
    lunar: Option<&'a str>,
    available: bool,
}

/// The vendor entry of lunar.toml for the vendor, and its lock.
#[derive(Serialize)]
struct ProjectInfo<'a> {
    /// The ID of the entry.
    vendor: &'a str,
    /// The commit that lunar.lock locks.
    commit: Option<&'a str>,
    /// The release of the indexes with that commit.
    tag: Option<&'a str>,
}

#[derive(Serialize)]
struct InfoDocument<'a> {
    indexes: &'a [IndexState],
    index: &'a str,
    id: &'a str,
    url: &'a str,
    owners: &'a [String],
    also: &'a [Listing],
    releases: Vec<ReleaseInfo<'a>>,
    /// The latest release that this lunar can use.
    latest: Option<&'a str>,
    /// What `latest` declares (or, when no release can be used, the
    /// latest release).
    release: Option<&'a DerivedRelease>,
    project: Option<ProjectInfo<'a>>,
    /// The URL of the vendor entry of lunar.toml that has its ID for
    /// another repository.
    id_taken_by: Option<&'a str>,
}

pub(crate) fn cmd_vendor_info(cli: &Cli, out: &Output, query: &str, offline: bool) -> Result<u8> {
    let scope = Scope::load(cli)?;
    let catalog = scope.catalog(mode(offline))?;
    warn_states(&catalog);
    catalog.require_read()?;
    let vendor = catalog.find(query)?;
    let project = vendor.listed(scope.vendors()).map(|entry| {
        let commit = scope
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.lock.vendor(&entry.id))
            .map(|locked| locked.commit.as_str());
        ProjectInfo {
            vendor: &entry.id,
            commit,
            tag: commit.and_then(|commit| {
                vendor
                    .releases
                    .iter()
                    .find(|r| r.commit == commit)
                    .map(|r| r.tag.as_str())
            }),
        }
    });
    let shown = vendor.shown();
    let document = InfoDocument {
        indexes: &catalog.indexes,
        index: &vendor.index,
        id: &vendor.id,
        url: &vendor.url,
        owners: &vendor.owners,
        also: &vendor.also,
        releases: vendor
            .releases
            .iter()
            .map(|release| ReleaseInfo {
                release,
                kind: release.row.kind.as_str(),
                lunar: release.row.lunar.as_deref(),
                available: release.is_available(),
            })
            .collect(),
        latest: vendor.latest().map(|r| r.tag.as_str()),
        release: shown.map(|r| &r.row),
        project,
        id_taken_by: vendor.id_taken(scope.vendors()).map(|v| v.url.as_str()),
    };
    out.emit(&document, || info_text(vendor, &document))?;
    Ok(EXIT_OK)
}

/// The lines of free text such as a description (which a multi-line TOML
/// string ends with a line break) joined by spaces, for one cell.
fn one_line(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines.join(" ")
}

/// A `requires` entry as `vendor info` prints it: an optional one in the
/// root namespace (`""`) says only that it is optional.
fn requires_text(dep: &VendorDep) -> String {
    match dep {
        VendorDep::Optional(dep) if dep.namespace.is_empty() => format!("{} (optional)", dep.id),
        dep => dep.to_string(),
    }
}

fn info_text(vendor: &Vendor, document: &InfoDocument) -> String {
    let shown = vendor.shown();
    let mut fields = FieldBlock::new();
    fields.row(["vendor".to_string(), vendor.listing().to_string()]);
    fields.row(["url".to_string(), vendor.url.clone()]);
    fields.row(["owners".to_string(), vendor.owners.join(", ")]);
    if let Some(row) = shown.map(|r| &r.row) {
        fields.row(["kind".to_string(), row.kind.as_str().to_string()]);
        fields.row(["name".to_string(), row.name.clone()]);
        if let Some(description) = &row.description {
            fields.row(["description".to_string(), one_line(description)]);
        }
        fields.row(["license".to_string(), row.license.clone()]);
        if row.kind == Kind::Features {
            // The root namespace of lunar's repository is the root of the
            // tree, written as "".
            let namespace = match row.namespace.as_deref() {
                None | Some("") => "(root)".to_string(),
                Some(namespace) => namespace.to_string(),
            };
            fields.row(["namespace".to_string(), namespace]);
            if !row.members.is_empty() {
                let members: Vec<&str> = row.members.iter().map(|m| m.id.as_str()).collect();
                fields.row(["members".to_string(), members.join(", ")]);
            }
            let rust = if row.rust { "yes" } else { "no" };
            fields.row(["rust".to_string(), rust.to_string()]);
        }
    }
    fields.row([
        "latest".to_string(),
        vendor
            .latest()
            .map_or("none that this lunar can use".to_string(), |r| {
                r.tag.clone()
            }),
    ]);
    if !vendor.also.is_empty() {
        let also: Vec<String> = vendor.also.iter().map(ToString::to_string).collect();
        fields.row(["also in".to_string(), also.join(", ")]);
    }
    if let Some(project) = &document.project {
        let lock = match (project.commit, project.tag) {
            (None, _) => "not locked".to_string(),
            (Some(commit), Some(tag)) => format!("locked at {} (release {tag})", short(commit)),
            (Some(commit), None) => {
                format!("locked at {} (no release of the index)", short(commit))
            }
        };
        fields.row([
            "project".to_string(),
            format!("listed as {}, {lock}", project.vendor),
        ]);
    }
    if let Some(url) = document.id_taken_by {
        fields.row([
            "project".to_string(),
            format!("ID taken: lunar.toml lists vendor {} from {url}", vendor.id),
        ]);
    }
    let mut text = fields.render();
    text.push_str("releases:\n");
    let mut table = Table::new(&[]);
    for release in &vendor.releases {
        let mut notes = Vec::new();
        if let Some(yank) = &release.yanked {
            notes.push(format!("yanked: {}", yank.reason));
        }
        if let Some(conflict) = &release.conflict {
            notes.push(format!(
                "index {} pins {}, so neither is used (index.conflict)",
                conflict.index,
                short(&conflict.commit)
            ));
        }
        if let Some(needs) = &release.needs {
            notes.push(format!("needs lunar {needs}"));
        }
        table.row([
            release.tag.clone(),
            short(&release.commit).to_string(),
            notes.join("; "),
        ]);
    }
    text.push_str(&table.render_indented(2));
    let Some(release) = shown else {
        return text;
    };
    let row = &release.row;
    let of = if release.is_available() {
        format!("release {}", release.tag)
    } else {
        format!("release {}, which this lunar does not choose", release.tag)
    };
    if !row.requires.is_empty() {
        let requires: Vec<String> = row.requires.iter().map(requires_text).collect();
        text.push_str(&format!("requires ({of}): {}\n", requires.join(", ")));
    }
    if !row.plugins.is_empty() {
        text.push_str(&format!("plugins ({of}):\n"));
        let mut table = Table::new(&[]);
        for plugin in &row.plugins {
            let mut what = Vec::new();
            if !plugin.hooks.is_empty() {
                let hooks: Vec<String> = plugin
                    .hooks
                    .iter()
                    .map(|stage| stage.as_str().to_string())
                    .collect();
                what.push(format!("hooks {}", hooks.join(", ")));
            }
            if !plugin.commands.is_empty() {
                what.push(format!("commands {}", plugin.commands.join(", ")));
            }
            if !plugin.keys.is_empty() {
                what.push(format!("keys {}", plugin.keys.join(", ")));
            }
            table.row([
                plugin.name.clone(),
                plugin.permission.as_str().to_string(),
                what.join("; "),
                plugin.summary.clone(),
            ]);
        }
        text.push_str(&table.render_indented(2));
        if row.kind == Kind::Plugins && row.plugins.iter().any(|p| !p.hooks.is_empty()) {
            text.push_str("note: hooks act only on vendors that require it\n");
        }
    }
    text
}

/// One plugin of `lunar plugin search`.
#[derive(Serialize)]
struct FoundPlugin<'a> {
    name: &'a str,
    permission: &'static str,
    summary: &'a str,
    commands: &'a [String],
    index: &'a str,
    id: &'a str,
    /// The release whose plugin this is: the latest that this lunar can
    /// use, or the latest one.
    tag: &'a str,
    /// The ID of the vendor entry of lunar.toml for the vendor.
    listed: Option<&'a str>,
}

#[derive(Serialize)]
struct PluginSearchDocument<'a> {
    indexes: &'a [IndexState],
    plugins: &'a [FoundPlugin<'a>],
}

pub(crate) fn cmd_plugin_search(
    cli: &Cli,
    out: &Output,
    words: &[String],
    offline: bool,
) -> Result<u8> {
    let scope = Scope::load(cli)?;
    let catalog = scope.catalog(mode(offline))?;
    warn_states(&catalog);
    catalog.require_read()?;
    let mut plugins = Vec::new();
    let mut add: Vec<String> = Vec::new();
    for vendor in &catalog.vendors {
        let Some(release) = vendor.shown() else {
            continue;
        };
        let listed = vendor.listed(scope.vendors()).map(|v| v.id.as_str());
        for plugin in &release.row.plugins {
            let mut fields = vec![plugin.name.clone(), plugin.summary.clone()];
            fields.extend(plugin.commands.iter().cloned());
            if !catalog::matches_all(words, &fields) {
                continue;
            }
            plugins.push(FoundPlugin {
                name: &plugin.name,
                permission: plugin.permission.as_str(),
                summary: &plugin.summary,
                commands: &plugin.commands,
                index: &vendor.index,
                id: &vendor.id,
                tag: &release.tag,
                listed,
            });
            // The ID alone where it names this vendor only.
            let reference = match catalog.find(&vendor.id) {
                Ok(found) if found.url == vendor.url => vendor.id.clone(),
                _ => vendor.listing().to_string(),
            };
            if listed.is_none() && !add.contains(&reference) {
                add.push(reference);
            }
        }
    }
    out.emit(
        &PluginSearchDocument {
            indexes: &catalog.indexes,
            plugins: &plugins,
        },
        || {
            if plugins.is_empty() {
                return "no plugin of the indexes matches\n".to_string();
            }
            let mut table = Table::new(&[]);
            for plugin in &plugins {
                table.row([
                    plugin.name.to_string(),
                    plugin.permission.to_string(),
                    format!("{}/{}", plugin.index, plugin.id),
                    plugin.summary.to_string(),
                ]);
            }
            let mut text = table.render();
            if !add.is_empty() {
                text.push_str(&format!(
                    "add a vendor with: lunar vendor add {}\n",
                    add.join(" ")
                ));
            }
            text
        },
    )?;
    Ok(EXIT_OK)
}
