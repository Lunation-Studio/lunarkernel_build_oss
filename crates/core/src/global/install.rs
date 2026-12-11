// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor add --global`, `update --global`, `remove --global` and
//! `show --global`.
//!
//! None of them loads a project: they read the official index only, and
//! the project root they are given (the one lunar runs in, if any) is used
//! only to refuse a data directory, an index cache or a LUNAR_HOME inside
//! it. A release is chosen and fetched as `lunar vendor add` does it
//! ([`crate::build::vendor_change`]): in an isolated temporary repository,
//! its commit the one the index pins, its root vendor.toml and plugins
//! read from that commit. Only vendors without features that require no
//! other vendor are installed, and only their plugins that do nothing but
//! provide commands get a row ([`super::usable`]).
//!
//! What a global plugin may do is decided on the terminal: `add` and
//! `remove` always ask, and `update` asks whenever a row changes other
//! than in its commit. Without a terminal (or with `--json`) they refuse
//! and write nothing; nothing else confirms them. The question is asked
//! before global.toml is locked, so each write takes the lock afterwards,
//! reads global.toml again and checks it against what was shown: another
//! vendor installed meanwhile can still conflict, and a vendor whose rows
//! changed meanwhile is not overwritten with rows compared against the old
//! ones.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Serialize;

use super::{
    DATA_RULES, Document, FILE, GlobalPlugin, GlobalVendor, Store, approval_row, bare_repository,
    usable,
};
use crate::build::vendor_change::{self, AddRequest, PinnedRelease, Sources};
use crate::build::vendor_manifest::VendorDep;
use crate::config::trust::{Confirmer, shell_quote};
use crate::index::Remotes;
use crate::index::cache::Cache;
use crate::index::catalog::{self, Catalog, Mode, Release};
use crate::index::fetch::Fetched;
use crate::index::format::{Kind, normalized_url};
use crate::index::{OFFICIAL_INDEX, OFFICIAL_NAME};
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::Home;

/// The `schema_version` of the documents of the `--global` commands.
pub const SCHEMA_VERSION: u32 = 1;

/// What `lunar vendor add --global` is asked.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    /// `<id>` or `<official index>/<id>`, each with an optional `@<tag>`.
    pub requests: Vec<AddRequest>,
    /// `--allow-yanked`: a yanked release named with `@<tag>` may be
    /// installed.
    pub allow_yanked: bool,
}

/// What `lunar vendor update --global` is asked.
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    /// The global vendors to update; every one when empty.
    pub ids: Vec<String>,
    /// `--tag`: the release of the one vendor named.
    pub tag: Option<String>,
    /// `--allow-yanked`: a yanked release named with `--tag` may be used.
    pub allow_yanked: bool,
}

/// The document of `lunar vendor add --global` and `update --global`.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub vendors: Vec<Installed>,
    pub notes: Vec<String>,
    /// The files written: global.toml, or nothing.
    pub written: Vec<String>,
}

/// One global vendor of [`Report`].
#[derive(Debug, Clone, Serialize)]
pub struct Installed {
    pub id: String,
    pub url: String,
    pub tag: String,
    pub commit: String,
    /// The tag before an update; `None` for `add`.
    pub previous_tag: Option<String>,
    /// The rows of global.toml: the plugins that run as global plugins.
    pub plugins: Vec<GlobalPlugin>,
    /// The plugins that do not, and why.
    pub unusable: Vec<Unusable>,
    /// Whether global.toml changed for it.
    pub changed: bool,
}

/// A plugin of a global vendor that runs nowhere ([`super::usable`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unusable {
    pub name: String,
    pub reason: String,
}

/// The document of `lunar vendor remove --global`.
#[derive(Debug, Clone, Serialize)]
pub struct RemoveReport {
    pub schema_version: u32,
    pub removed: String,
    /// The bare repository of the vendor, which stays.
    pub repository: String,
    pub written: Vec<String>,
}

/// The document of `lunar vendor show --global`.
#[derive(Debug, Clone, Serialize)]
pub struct ShowReport {
    pub schema_version: u32,
    pub vendors: Vec<ShownVendor>,
    pub notes: Vec<String>,
}

/// One global vendor of [`ShowReport`].
#[derive(Debug, Clone, Serialize)]
pub struct ShownVendor {
    pub id: String,
    pub url: String,
    pub tag: String,
    pub commit: String,
    /// The names of its approved plugins.
    pub plugins: Vec<String>,
    /// A later release in the index cache that could be installed.
    pub newer: Option<String>,
}

/// Where the `--global` commands read and write: the data directory, the
/// index cache, the URLs git asks for (local repositories stand in for
/// them in tests), the project lunar runs in (only to keep the
/// directories out of it) and the temporary directory of LUNAR_HOME.
pub(crate) struct Env<'a> {
    pub(crate) data: PathBuf,
    pub(crate) cache: Cache,
    pub(crate) remotes: &'a Remotes,
    pub(crate) project: Option<PathBuf>,
    pub(crate) tmp: PathBuf,
    /// What a test runs after update has fetched, before it reads
    /// global.toml again: another command at the same time.
    #[cfg(test)]
    pub(crate) meanwhile: Option<Box<dyn Fn() + 'a>>,
}

impl<'a> Env<'a> {
    fn open(project: Option<&Path>, home: &Home, remotes: &'a Remotes) -> Result<Self> {
        Ok(Self {
            data: super::dir()?,
            cache: Cache::open(project)?,
            remotes,
            project: project.map(Path::to_path_buf),
            tmp: home.tmp_dir()?,
            #[cfg(test)]
            meanwhile: None,
        })
    }

    fn project(&self) -> Option<&Path> {
        self.project.as_deref()
    }

    /// global.toml as it is now, its lock held only while it is read; an
    /// empty document when no `--global` command made it yet.
    fn snapshot(&self) -> Result<Document> {
        match Store::shared_in(self.data.clone(), self.project())? {
            Some(store) => store.read(),
            None => Ok(Document::new()),
        }
    }

    fn exclusive(&self) -> Result<Store> {
        Store::exclusive_in(self.data.clone(), self.project())
    }

    /// The official index, fetched first.
    fn official(&self, notes: &mut Vec<String>) -> Result<Catalog> {
        let sources = Sources {
            cache: self.cache.clone(),
            remotes: self.remotes,
        };
        vendor_change::read_indexes(&catalog::sources(&[]), &sources, &self.tmp, notes)
    }
}

/// `lunar vendor add --global`: installs the vendors of `options` once
/// `confirmer` (a terminal) confirms the plugins that they bring. `project`
/// is the root of the project lunar runs in, if any.
pub fn add(
    project: Option<&Path>,
    home: &Home,
    options: &AddOptions,
    confirmer: Option<&dyn Confirmer>,
) -> Result<Report> {
    let remotes = Remotes::default();
    add_with(&Env::open(project, home, &remotes)?, options, confirmer)
}

/// `lunar vendor update --global`.
pub fn update(
    project: Option<&Path>,
    home: &Home,
    options: &UpdateOptions,
    confirmer: Option<&dyn Confirmer>,
) -> Result<Report> {
    let remotes = Remotes::default();
    update_with(&Env::open(project, home, &remotes)?, options, confirmer)
}

/// `lunar vendor remove --global`.
pub fn remove(
    project: Option<&Path>,
    home: &Home,
    id: &str,
    confirmer: Option<&dyn Confirmer>,
) -> Result<RemoveReport> {
    let remotes = Remotes::default();
    remove_with(&Env::open(project, home, &remotes)?, id, confirmer)
}

/// `lunar vendor show --global`.
pub fn show(project: Option<&Path>, home: &Home) -> Result<ShowReport> {
    let remotes = Remotes::default();
    show_with(&Env::open(project, home, &remotes)?)
}

/// A release that a `--global` command installs, as the index lists it.
struct Candidate {
    id: String,
    /// The index that lists it (the official one).
    index: String,
    /// The URL as the index writes it.
    url: String,
    release: Release,
    /// Its row of global.toml before an update.
    previous: Option<GlobalVendor>,
}

impl Candidate {
    fn pinned(&self) -> PinnedRelease<'_> {
        PinnedRelease {
            id: &self.id,
            index: &self.index,
            url: &self.url,
            tag: &self.release.tag,
            commit: &self.release.commit,
        }
    }

    fn row(&self) -> GlobalVendor {
        GlobalVendor {
            id: self.id.clone(),
            url: self.url.clone(),
            tag: self.release.tag.clone(),
            commit: self.release.commit.clone(),
        }
    }
}

/// A release fetched and read at its commit.
struct Read {
    fetched: Fetched,
    rows: Vec<GlobalPlugin>,
    unusable: Vec<Unusable>,
}

pub(crate) fn add_with(
    env: &Env,
    options: &AddOptions,
    confirmer: Option<&dyn Confirmer>,
) -> Result<Report> {
    if options.requests.is_empty() {
        return Err(
            argument_invalid("name at least one vendor to install".to_string())
                .with_hint("name a vendor of the official index as `lunar vendor search` lists it")
                .with_next("lunar vendor search")
                .into(),
        );
    }
    for request in &options.requests {
        official_only(request)?;
    }
    let snapshot = env.snapshot()?;
    let mut notes = Vec::new();
    let catalog = env.official(&mut notes)?;

    // The releases, before anything is fetched.
    let mut plan: Vec<Candidate> = Vec::new();
    for request in &options.requests {
        let vendor = catalog.find(&request.query)?;
        let id = vendor.id.clone();
        installed_already(&snapshot, &id, &vendor.url)?;
        if let Some(twice) = plan
            .iter()
            .find(|c| c.id == id || same_url(&c.url, &vendor.url))
        {
            return Err(argument_invalid(format!(
                "{} and {} name one global vendor, {}",
                twice.id, request.query, vendor.url
            ))
            .with_hint("name each vendor once")
            .with_next("lunar vendor show --global")
            .into());
        }
        let release = installable(
            vendor,
            request.tag.as_deref(),
            options.allow_yanked,
            &mut notes,
        )?;
        plan.push(Candidate {
            id,
            index: vendor.index.clone(),
            url: vendor.url.clone(),
            release,
            previous: None,
        });
    }

    // Each release fetched and read; the plugins of each may not take a
    // name or a command of another global vendor, nor of each other.
    let mut read = Vec::new();
    let mut others: Vec<GlobalPlugin> = snapshot.plugin.clone();
    for candidate in &plan {
        let found = read_release(env, candidate)?;
        conflicts(&candidate.id, &found.rows, &others)?;
        others.extend(found.rows.iter().cloned());
        read.push(found);
    }
    let mut candidate_document = snapshot.clone();
    for (candidate, found) in plan.iter().zip(&read) {
        candidate_document.vendor.push(candidate.row());
        candidate_document.plugin.extend(found.rows.iter().cloned());
    }
    unwritable(&candidate_document)?;

    // The terminal decides, before global.toml is locked.
    let mut shown = String::new();
    for (candidate, found) in plan.iter().zip(&read) {
        shown.push_str(&plan_text(candidate, found));
    }
    for note in &notes {
        shown.push_str(&format!("note: {note}\n"));
    }
    let mut command = invocation("lunar vendor add --global", &options.requests);
    if options.allow_yanked {
        command.push_str(" --allow-yanked");
    }
    confirm(
        confirmer,
        &shown,
        "Install these global vendors, whose command plugins run in every project and outside one?",
        &command,
    )?;

    // Under the lock: global.toml read again, as the checks against it.
    let store = env.exclusive()?;
    let mut fresh = store.read()?;
    let mut others = fresh.plugin.clone();
    for (candidate, found) in plan.iter().zip(&read) {
        installed_already(&fresh, &candidate.id, &candidate.url)?;
        conflicts(&candidate.id, &found.rows, &others)?;
        others.extend(found.rows.iter().cloned());
    }
    for (candidate, found) in plan.iter().zip(&read) {
        fresh.vendor.push(candidate.row());
        fresh.plugin.extend(found.rows.iter().cloned());
    }
    unwritable(&fresh)?;

    // The imports, then global.toml: a tag without a row is never used.
    let mut done = Vec::new();
    for (candidate, found) in plan.iter().zip(&read) {
        let repo = store.repository(&candidate.url)?;
        if import_release(env, &store, candidate, &found.fetched, &done)? {
            done.push(imported(candidate, &repo));
        }
    }
    store.save(&fresh).with_context(|| left(&done))?;
    let vendors = plan
        .iter()
        .zip(read)
        .map(|(candidate, found)| installed(candidate, found, true))
        .collect();
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        vendors,
        notes,
        written: vec![store.path().display().to_string()],
    })
}

pub(crate) fn update_with(
    env: &Env,
    options: &UpdateOptions,
    confirmer: Option<&dyn Confirmer>,
) -> Result<Report> {
    if options.tag.is_some() && options.ids.len() != 1 {
        return Err(argument_invalid(format!(
            "--tag names the release of one global vendor, but {} are named",
            options.ids.len()
        ))
        .with_hint("name the one global vendor to move to the tag")
        .with_next("lunar vendor update --global <id> --tag <tag>")
        .into());
    }
    let snapshot = env.snapshot()?;
    let ids: Vec<String> = if options.ids.is_empty() {
        snapshot.vendor.iter().map(|v| v.id.clone()).collect()
    } else {
        let mut ids = Vec::new();
        for id in &options.ids {
            if snapshot.vendor(id).is_none() {
                return Err(not_installed(id));
            }
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    };
    let mut notes = Vec::new();
    if ids.is_empty() {
        notes.push("no global vendor is installed".to_string());
        return Ok(Report {
            schema_version: SCHEMA_VERSION,
            vendors: Vec::new(),
            notes,
            written: Vec::new(),
        });
    }
    let catalog = env.official(&mut notes)?;

    let mut plan: Vec<Candidate> = Vec::new();
    for id in &ids {
        let previous = snapshot.vendor(id).cloned().expect("listed above");
        let vendor = catalog.find(id)?;
        if !same_url(&vendor.url, &previous.url) {
            return Err(argument_invalid(format!(
                "global vendor {id} is installed from {}, but the official index now lists {id} at {}",
                previous.url, vendor.url
            ))
            .with_hint(format!(
                "a global vendor keeps its repository; to take {id} from the new one, remove it and add it again"
            ))
            .with_next(format!("lunar vendor remove --global {id}"))
            .with_next(format!("lunar vendor add --global {id}"))
            .into());
        }
        let tag = match options.tag.as_deref() {
            Some(tag) => Some(tag),
            None => untagged(vendor, &previous)?,
        };
        let release = installable(vendor, tag, options.allow_yanked, &mut notes)?;
        plan.push(Candidate {
            id: id.clone(),
            index: vendor.index.clone(),
            url: previous.url.clone(),
            release,
            previous: Some(previous),
        });
    }

    let command = update_command(options);

    // Each release fetched and read; the rows compared with the ones that
    // the terminal confirmed.
    let mut read = Vec::new();
    for candidate in &plan {
        read.push(read_release(env, candidate)?);
    }
    let mut asked = String::new();
    let mut changed = Vec::new();
    for (candidate, found) in plan.iter().zip(&read) {
        let previous = candidate.previous.as_ref().expect("an update");
        let old: Vec<GlobalPlugin> = snapshot.plugins_of(&candidate.id).cloned().collect();
        let differences = differences(&old, &found.rows);
        if !differences.is_empty() {
            asked.push_str(&format!(
                "global vendor {} {} -> {} (commit {})\n  from {}\n",
                candidate.id,
                previous.tag,
                candidate.release.tag,
                candidate.release.commit,
                candidate.url
            ));
            for line in &differences {
                asked.push_str(&format!("  {line}\n"));
            }
            for plugin in &found.unusable {
                asked.push_str(&format!(
                    "  not usable: plugin {}: {}\n",
                    plugin.name, plugin.reason
                ));
            }
        }
        let same = previous.tag == candidate.release.tag
            && previous.commit == candidate.release.commit
            && differences.is_empty()
            && same_rows(&old, &found.rows);
        changed.push(!same);
    }
    // The rows of the vendors that change may not take a name or a command
    // that another vendor has; the others keep the rows they have.
    let moving = moving(&plan, &changed);
    let mut taken: Vec<GlobalPlugin> = snapshot
        .plugin
        .iter()
        .filter(|p| !moving.contains(&p.vendor()))
        .cloned()
        .collect();
    for (candidate, found) in plan.iter().zip(&read) {
        if moving.contains(&candidate.id.as_str()) {
            conflicts(&candidate.id, &found.rows, &taken)?;
            taken.extend(found.rows.iter().cloned());
        }
    }

    // A vendor that does not change must still have its tag at its commit
    // in its bare repository: a repository or a tag that is missing is
    // imported again (what was approved does not change), and a tag at
    // another commit is refused.
    let mut repair = vec![false; plan.len()];
    #[cfg(test)]
    if let Some(meanwhile) = &env.meanwhile {
        meanwhile();
    }
    {
        // Under the lock, the rows of every vendor of the update must still
        // be the ones compared above, or "up to date" would be stale.
        let shared = Store::shared_in(env.data.clone(), env.project())?;
        let now = match &shared {
            Some(store) => store.read()?,
            None => Document::new(),
        };
        for candidate in &plan {
            if !unchanged(&snapshot, &now, &candidate.id) {
                return Err(changed_meanwhile(&candidate.id, &command));
            }
        }
        for (at, candidate) in plan.iter().enumerate() {
            if !changed[at] {
                repair[at] = !intact(env, shared.as_ref(), candidate)?;
            }
        }
    }
    if moving.is_empty() && !repair.contains(&true) {
        let vendors = plan
            .iter()
            .zip(read)
            .map(|(candidate, found)| installed(candidate, found, false))
            .collect();
        notes.push("the global vendors are up to date; nothing was written".to_string());
        return Ok(Report {
            schema_version: SCHEMA_VERSION,
            vendors,
            notes,
            written: Vec::new(),
        });
    }
    let mut candidate_document = snapshot.clone();
    replace_rows(&mut candidate_document, &plan, &read, &changed);
    unwritable(&candidate_document)?;
    if !asked.is_empty() {
        for note in &notes {
            asked.push_str(&format!("note: {note}\n"));
        }
        confirm(
            confirmer,
            &asked,
            "Approve these changes to the global plugins?",
            &command,
        )?;
    }

    // Under the lock: the rows of every vendor of the update must still be
    // the ones compared above, and the others may not have taken a name or
    // a command meanwhile.
    let store = env.exclusive()?;
    let mut fresh = store.read()?;
    for candidate in &plan {
        if !unchanged(&snapshot, &fresh, &candidate.id) {
            return Err(changed_meanwhile(&candidate.id, &command));
        }
    }
    let mut taken: Vec<GlobalPlugin> = fresh
        .plugin
        .iter()
        .filter(|p| !moving.contains(&p.vendor()))
        .cloned()
        .collect();
    for (candidate, found) in plan.iter().zip(&read) {
        if moving.contains(&candidate.id.as_str()) {
            conflicts(&candidate.id, &found.rows, &taken)?;
            taken.extend(found.rows.iter().cloned());
        }
    }
    replace_rows(&mut fresh, &plan, &read, &changed);
    unwritable(&fresh)?;

    // The imports, then global.toml: a tag without a row is never used.
    let mut done = Vec::new();
    for (at, (candidate, found)) in plan.iter().zip(&read).enumerate() {
        if !changed[at] && !repair[at] {
            continue;
        }
        let repo = store.repository(&candidate.url)?;
        if !import_release(env, &store, candidate, &found.fetched, &done)? {
            continue;
        }
        if repair[at] {
            notes.push(format!(
                "global vendor {}: tag {} was imported again into its bare repository {}",
                candidate.id,
                candidate.release.tag,
                repo.display()
            ));
        }
        done.push(imported(candidate, &repo));
    }
    let mut written = Vec::new();
    if !moving.is_empty() {
        store.save(&fresh).with_context(|| left(&done))?;
        written.push(store.path().display().to_string());
    }
    let vendors = plan
        .iter()
        .zip(read)
        .zip(&changed)
        .map(|((candidate, found), changed)| installed(candidate, found, *changed))
        .collect();
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        vendors,
        notes,
        written,
    })
}

/// The IDs of the vendors of `plan` that `changed` marks.
fn moving<'a>(plan: &'a [Candidate], changed: &[bool]) -> Vec<&'a str> {
    plan.iter()
        .zip(changed)
        .filter(|(_, changed)| **changed)
        .map(|(candidate, _)| candidate.id.as_str())
        .collect()
}

/// The command line of `update --global` with `options`, for `next`: the
/// flags that chose the release kept.
fn update_command(options: &UpdateOptions) -> String {
    let mut command = "lunar vendor update --global".to_string();
    for id in &options.ids {
        command.push_str(&format!(" {id}"));
    }
    if let Some(tag) = &options.tag {
        command.push_str(&format!(" --tag {tag}"));
    }
    if options.allow_yanked {
        command.push_str(" --allow-yanked");
    }
    command
}

pub(crate) fn remove_with(
    env: &Env,
    id: &str,
    confirmer: Option<&dyn Confirmer>,
) -> Result<RemoveReport> {
    let snapshot = env.snapshot()?;
    let Some(vendor) = snapshot.vendor(id) else {
        return Err(not_installed(id));
    };
    let mut shown = format!(
        "remove global vendor {id} {} (commit {})\n  from {}\n",
        vendor.tag, vendor.commit, vendor.url
    );
    for plugin in snapshot.plugins_of(id) {
        shown.push_str(&format!(
            "  plugin {}: commands {}\n",
            plugin.name,
            plugin.commands.join(", ")
        ));
    }
    confirm(
        confirmer,
        &shown,
        "Remove this global vendor and its plugins?",
        &format!("lunar vendor remove --global {id}"),
    )?;
    let store = env.exclusive()?;
    let mut fresh = store.read()?;
    let Some(vendor) = fresh.vendor(id).cloned() else {
        return Err(not_installed(id));
    };
    // Before global.toml is written: a link at `vendors` stops here.
    let repo = store.repository(&vendor.url)?;
    fresh.vendor.retain(|v| v.id != id);
    fresh.plugin.retain(|p| p.vendor() != id);
    store.save(&fresh)?;
    Ok(RemoveReport {
        schema_version: SCHEMA_VERSION,
        removed: id.to_string(),
        repository: repo.display().to_string(),
        written: vec![store.path().display().to_string()],
    })
}

pub(crate) fn show_with(env: &Env) -> Result<ShowReport> {
    let document = match Store::shared_in(env.data.clone(), env.project())? {
        Some(store) => store.read()?,
        None => Document::new(),
    };
    let mut notes = Vec::new();
    // The cache only: a missing or unreadable one shows no newer release.
    let catalog = catalog::load_with(
        &catalog::sources(&[]),
        &env.cache,
        Mode::Offline,
        &env.tmp,
        env.remotes,
    )
    .ok()
    .filter(Catalog::is_read);
    let vendors: Vec<ShownVendor> = document
        .vendor
        .iter()
        .map(|vendor| {
            let listed = catalog
                .as_ref()
                .and_then(|c| listed_as(c, vendor, &mut notes));
            let newer = listed.and_then(|listed| newer_release(listed, &vendor.tag));
            if let (Some(listed), Some(tag)) = (listed, &newer) {
                // The tag is named unless an update without --tag picks
                // this very release.
                let picked = match untagged(listed, vendor) {
                    Ok(Some(kept)) => Some(kept),
                    Ok(None) => listed.latest().map(|r| r.tag.as_str()),
                    Err(_) => None,
                };
                let mut command = format!("lunar vendor update --global {}", vendor.id);
                if picked != Some(tag.as_str()) {
                    command.push_str(&format!(" --tag {tag}"));
                }
                notes.push(format!(
                    "global vendor {} has a newer release {tag}: {command}",
                    vendor.id
                ));
            }
            ShownVendor {
                id: vendor.id.clone(),
                url: vendor.url.clone(),
                tag: vendor.tag.clone(),
                commit: vendor.commit.clone(),
                plugins: document
                    .plugins_of(&vendor.id)
                    .map(|p| p.name.clone())
                    .collect(),
                newer,
            }
        })
        .collect();
    Ok(ShowReport {
        schema_version: SCHEMA_VERSION,
        vendors,
        notes,
    })
}

/// The vendor that `catalog` lists as `installed`: its ID at its URL, as
/// update looks it up. `None` otherwise, with a note when the index lists
/// the URL under another ID.
fn listed_as<'c>(
    catalog: &'c Catalog,
    installed: &GlobalVendor,
    notes: &mut Vec<String>,
) -> Option<&'c catalog::Vendor> {
    if let Ok(listed) = catalog.find(&installed.id)
        && same_url(&listed.url, &installed.url)
    {
        return Some(listed);
    }
    if let Some(other) = catalog.by_url(&installed.url)
        && other.id != installed.id
    {
        notes.push(format!(
            "global vendor {} is installed from {}, which the official index now lists as {}; update cannot move it to another ID: remove {} and add {} to follow it",
            installed.id, installed.url, other.id, installed.id, other.id
        ));
    }
    None
}

/// The tag of the latest release of `listed` after `tag` that could be
/// installed globally: available, without features, without a hard
/// `requires`.
fn newer_release(listed: &catalog::Vendor, tag: &str) -> Option<String> {
    let at = listed.releases.iter().position(|r| r.tag == tag)?;
    listed.releases[at + 1..]
        .iter()
        .rev()
        .find(|r| {
            r.is_available() && r.row.kind == Kind::Plugins && hard(&r.row.requires).is_empty()
        })
        .map(|r| r.tag.clone())
}

/// The tag that `update --global` without `--tag` gives to `pick` for the
/// vendor `listed` installed as `installed`: `None` for the latest release
/// available, or the installed one when it is later (a release named with
/// `@<tag>` may be). A vendor never moves back, so an installed release
/// that the index no longer lists, which has no place among the others,
/// is `cli.argument_invalid`: only `--tag` may move it.
fn untagged<'a>(listed: &catalog::Vendor, installed: &'a GlobalVendor) -> Result<Option<&'a str>> {
    let at = |tag: &str| listed.releases.iter().position(|r| r.tag == tag);
    let now = at(&installed.tag);
    if now.is_none() {
        return Err(unlisted(installed));
    }
    let latest = listed.latest().and_then(|r| at(&r.tag));
    Ok(match (now, latest) {
        (Some(now), Some(latest)) if now > latest => Some(&installed.tag),
        _ => None,
    })
}

/// `cli.argument_invalid`: the release of `installed` is no longer listed,
/// and the update names no `--tag`.
fn unlisted(installed: &GlobalVendor) -> anyhow::Error {
    let id = &installed.id;
    argument_invalid(format!(
        "global vendor {id} is installed at release {}, which the official index no longer lists, so lunar cannot tell which release is later; nothing was written",
        installed.tag
    ))
    .with_hint(format!(
        "the installed release is no longer listed; without --tag an update never moves {id} back, so name the release to move to"
    ))
    .with_next(format!("lunar vendor update --global {id} --tag <tag>"))
    .into()
}

/// `cli.argument_invalid` for a request that names an index other than
/// the official one.
fn official_only(request: &AddRequest) -> Result<()> {
    match request.query.split_once('/') {
        Some((index, _)) if index != OFFICIAL_NAME => Err(argument_invalid(format!(
            "{}: global vendors come from the official index {OFFICIAL_NAME} ({OFFICIAL_INDEX}) only, not from index {index}",
            request.query
        ))
        .with_hint("name the vendor as <id> or lunar/<id>; a vendor of another index is added to a project")
        .with_next(format!("lunar vendor add {}", request.query))
        .into()),
        _ => Ok(()),
    }
}

/// The release of `vendor` to install: `tag`, or the latest one this
/// lunar can use, as `lunar vendor add` chooses it; refused unless it is a
/// vendor without features whose index row has no hard `requires`.
fn installable(
    vendor: &catalog::Vendor,
    tag: Option<&str>,
    allow_yanked: bool,
    notes: &mut Vec<String>,
) -> Result<Release> {
    // `lunar_listed`: a repository with features is refused below, with the
    // reason that fits a global vendor.
    let release =
        vendor_change::chosen_release(vendor, &vendor.id, tag, allow_yanked, true, notes)?;
    if release.row.kind != Kind::Plugins {
        return Err(project_only(
            &vendor.id,
            format!(
                "release {} of {} is a repository with features, which only a project's build uses",
                release.tag,
                vendor.listing()
            ),
        ));
    }
    let required = hard(&release.row.requires);
    if !required.is_empty() {
        return Err(project_only(
            &vendor.id,
            format!(
                "release {} of {} requires {}, and only a project loads other vendors",
                release.tag,
                vendor.listing(),
                required.join(", ")
            ),
        ));
    }
    Ok(release)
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

/// Fetches the release of `candidate`, checks it against the index and
/// reads it at its commit: what the files say wins over the index.
fn read_release(env: &Env, candidate: &Candidate) -> Result<Read> {
    let (fetched, requires) =
        vendor_change::fetch_pinned(&env.tmp, env.remotes, &candidate.pinned())?;
    let commit = candidate.release.commit.as_str();
    let required = hard(&requires);
    if !required.is_empty() {
        return Err(project_only(
            &candidate.id,
            format!(
                "release {} of {} (commit {commit}) requires {} in its vendor.toml, and only a project loads other vendors",
                candidate.release.tag,
                candidate.id,
                required.join(", ")
            ),
        ));
    }
    let (_, declarations) = crate::plugin::vendor::declared_featureless(
        &env.tmp,
        fetched.repo(),
        &candidate.id,
        commit,
        || Ok(Vec::new()),
    )?;
    let mut rows = Vec::new();
    let mut unusable = Vec::new();
    for declared in &declarations.plugins {
        match usable(&declared.manifest) {
            None => rows.push(approval_row(
                &declared.manifest,
                &candidate.id,
                &declared.path,
                commit,
            )),
            Some(reason) => unusable.push(Unusable {
                name: declared.manifest.name.clone(),
                reason,
            }),
        }
    }
    Ok(Read {
        fetched,
        rows,
        unusable,
    })
}

/// `cli.argument_invalid` when a row of `rows` (the plugins of the global
/// vendor `id`) has the name of a row of `others`, or provides a command
/// that one of them provides.
fn conflicts(id: &str, rows: &[GlobalPlugin], others: &[GlobalPlugin]) -> Result<()> {
    for row in rows {
        for other in others.iter().filter(|o| o.vendor() != id) {
            let why = if other.name == row.name {
                format!(
                    "plugin {} of global vendor {id} has the name of plugin {} of global vendor {}",
                    row.name,
                    other.name,
                    other.vendor()
                )
            } else if let Some(command) = row.commands.iter().find(|c| other.commands.contains(c)) {
                format!(
                    "command {command} of plugin {} of global vendor {id} is provided by plugin {} of global vendor {} too",
                    row.name,
                    other.name,
                    other.vendor()
                )
            } else {
                continue;
            };
            return Err(argument_invalid(format!("{why}; nothing was written"))
                .with_hint(format!(
                    "the global plugins share one set of names and commands: remove global vendor {} first, or add {id} to a project instead",
                    other.vendor()
                ))
                .with_next(format!("lunar vendor remove --global {}", other.vendor()))
                .with_next(format!("lunar vendor add {id}"))
                .into());
        }
    }
    Ok(())
}

/// `config.invalid` when `document`, global.toml as it would be written,
/// is not one that lunar writes (a command named as a built-in one, say)
/// or is larger than lunar reads ([`Document::writable`]). Run before
/// anything is imported.
fn unwritable(document: &Document) -> Result<()> {
    document.check().map_err(|why| {
        anyhow::Error::from(
            ConfigError::new(format!(
                "the plugins cannot be recorded in {FILE}: {why}; nothing was written"
            ))
            .with_code("config.invalid")
            .with_hint("the release declares a plugin that lunar cannot run as a global plugin; choose another release, or add the vendor to a project")
            .with_next("lunar vendor show --global"),
        )
    })?;
    document.writable().map(drop)
}

/// `cli.argument_invalid` when `document` has the vendor `id` or the
/// repository `url` already.
fn installed_already(document: &Document, id: &str, url: &str) -> Result<()> {
    let Some(listed) = document
        .vendor
        .iter()
        .find(|v| v.id == id || same_url(&v.url, url))
    else {
        return Ok(());
    };
    Err(argument_invalid(format!(
        "global vendor {} ({}) is already installed: lunar vendor update --global {}",
        listed.id, listed.url, listed.id
    ))
    .with_hint(format!(
        "move it to another release with `lunar vendor update --global {}`",
        listed.id
    ))
    .with_next(format!("lunar vendor update --global {}", listed.id))
    .into())
}

/// Imports the release `fetched` of `candidate` into the bare repository
/// of its URL, made when missing; checked before anything is read from it
/// or imported into it. A tag there that points elsewhere is never
/// replaced. `done` names the tags that the command imported before, for
/// the error. Whether it imported the tag: `false` when the tag was there.
fn import_release(
    env: &Env,
    store: &Store,
    candidate: &Candidate,
    fetched: &Fetched,
    done: &[String],
) -> Result<bool> {
    let repo = store.repository(&candidate.url)?;
    let id = candidate.id.as_str();
    let tag = candidate.release.tag.as_str();
    let commit = candidate.release.commit.as_str();
    let left = left(done);
    made(env, store, &repo)
        .with_context(|| format!("cannot import release {tag} of global vendor {id}; {left}"))?;
    match peeled(env, &repo, tag) {
        Some(found) if found != commit => {
            return Err(tag_elsewhere(candidate, &repo, &found, &left));
        }
        Some(_) => return Ok(false),
        None => {}
    }
    vendor_change::import_checked(&env.tmp, &repo, fetched.repo(), tag, commit)
        .map_err(|failed| import_failed(candidate, &repo, &failed, done))?;
    Ok(true)
}

/// `vendor.index_mismatch`: the bare repository `repo` did not take the
/// release of `candidate` as its tag, for `failed`; `done` names the tags
/// that the command imported before. A tag that the fetch wrote and the
/// check after it did not confirm counts as written.
fn import_failed(
    candidate: &Candidate,
    repo: &Path,
    failed: &vendor_change::ImportFailed,
    done: &[String],
) -> anyhow::Error {
    let id = candidate.id.as_str();
    let tag = candidate.release.tag.as_str();
    let commit = candidate.release.commit.as_str();
    let quoted = shell_quote(&repo.display().to_string());
    let mut took = done.to_vec();
    let hint = if failed.tagged {
        took.push(format!("{} (not confirmed)", imported(candidate, repo)));
        format!(
            "the bare repository took tag {tag}, but lunar could not confirm that it is commit {commit}: check it (`git -C {quoted} show -s refs/tags/{tag}`); if it is not that commit, delete it with `git -C {quoted} tag -d {tag}`, then run the command again"
        )
    } else {
        format!(
            "the release was fetched and is commit {commit}, but the bare repository did not take it as tag {tag}: check it (`git -C {quoted} show -s refs/tags/{tag}`), then run the command again"
        )
    };
    ConfigError::new(format!(
        "release {tag} of global vendor {id}: {} (index {} pins commit {commit}); {}",
        failed.why,
        candidate.index,
        left(&took)
    ))
    .with_code("vendor.index_mismatch")
    .with_hint(hint)
    .with_next(format!("git -C {quoted} show -s refs/tags/{tag}"))
    .into()
}

/// Makes the bare repository `repo` of `store` when it is missing; checked
/// before and after ([`bare_repository`]).
fn made(env: &Env, store: &Store, repo: &Path) -> Result<()> {
    if bare_repository(&env.tmp, repo)? {
        return Ok(());
    }
    DATA_RULES.make_below(store.dir(), repo)?;
    git::clone_output(&env.tmp, repo, &["init", "-q", "--bare", "--template="])
        .with_context(|| format!("cannot create the bare repository {}", repo.display()))?;
    if !bare_repository(&env.tmp, repo)? {
        anyhow::bail!("the bare repository {} vanished", repo.display());
    }
    Ok(())
}

/// The commit that `refs/tags/<tag>` of the bare repository `repo` peels
/// to; `None` without the tag.
fn peeled(env: &Env, repo: &Path, tag: &str) -> Option<String> {
    git::clone_output(
        &env.tmp,
        repo,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/tags/{tag}^{{commit}}"),
        ],
    )
    .ok()
    .map(|out| String::from_utf8_lossy(&out).trim().to_string())
}

/// Whether the bare repository of `candidate` in `store` has its tag at
/// its commit: `false` when the data directory, the repository or the tag
/// is missing; `vendor.index_mismatch` for a tag at another commit.
fn intact(env: &Env, store: Option<&Store>, candidate: &Candidate) -> Result<bool> {
    let Some(store) = store else {
        return Ok(false);
    };
    let repo = store.repository_path(&candidate.url)?;
    if !bare_repository(&env.tmp, &repo)? {
        return Ok(false);
    }
    match peeled(env, &repo, &candidate.release.tag) {
        Some(found) if found != candidate.release.commit => {
            Err(tag_elsewhere(candidate, &repo, &found, &left(&[])))
        }
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

/// `vendor.index_mismatch`: the bare repository `repo` has the tag of
/// `candidate` at the commit `found`; `left` says what was written.
fn tag_elsewhere(candidate: &Candidate, repo: &Path, found: &str, left: &str) -> anyhow::Error {
    let tag = candidate.release.tag.as_str();
    let quoted = shell_quote(&repo.display().to_string());
    ConfigError::new(format!(
        "the bare repository {} has a tag {tag} at commit {found}, but index {} pins release {tag} of {} to commit {}; the tag is not replaced, and {left}",
        repo.display(),
        candidate.index,
        candidate.id,
        candidate.release.commit
    ))
    .with_code("vendor.index_mismatch")
    .with_hint(format!(
        "check what the tag is (`git -C {quoted} show -s refs/tags/{tag}`); if it is not yours to keep, delete it with `git -C {quoted} tag -d {tag}` and run the command again, which imports the release that the index checked"
    ))
    .with_next(format!("git -C {quoted} show -s refs/tags/{tag}"))
    .into()
}

/// How [`left`] names the tag of `candidate` imported into `repo`.
fn imported(candidate: &Candidate, repo: &Path) -> String {
    format!(
        "tag {} of {} in {}",
        candidate.release.tag,
        candidate.id,
        repo.display()
    )
}

/// What a write that fails leaves, for its error: `done` names the tags
/// that the command imported before ([`imported`]). Those tags are
/// harmless: no global plugin runs without its row of global.toml.
fn left(done: &[String]) -> String {
    if done.is_empty() {
        return "global.toml was not changed, and no bare repository took a new tag".to_string();
    }
    format!(
        "global.toml was not changed, but the bare repositories took {} already; no global plugin uses a tag without its row of global.toml",
        done.join(", ")
    )
}

/// Replaces in `document` the vendor row and the plugin rows of each
/// vendor of `plan` that `changed` marks.
fn replace_rows(document: &mut Document, plan: &[Candidate], read: &[Read], changed: &[bool]) {
    for ((candidate, found), changed) in plan.iter().zip(read).zip(changed) {
        if !changed {
            continue;
        }
        let id = candidate.id.as_str();
        match document.vendor.iter_mut().find(|v| v.id == id) {
            Some(row) => *row = candidate.row(),
            None => document.vendor.push(candidate.row()),
        }
        document.plugin.retain(|p| p.vendor() != id);
        document.plugin.extend(found.rows.iter().cloned());
    }
}

/// Whether the vendor `id` has the same vendor row and plugin rows in
/// `now` as in `then`.
fn unchanged(then: &Document, now: &Document, id: &str) -> bool {
    let rows_then: Vec<&GlobalPlugin> = sorted(then.plugins_of(id));
    let rows_now: Vec<&GlobalPlugin> = sorted(now.plugins_of(id));
    now.vendor(id) == then.vendor(id) && rows_now == rows_then
}

/// The rows of `rows` by name.
fn sorted<'a>(rows: impl Iterator<Item = &'a GlobalPlugin>) -> Vec<&'a GlobalPlugin> {
    let mut rows: Vec<&GlobalPlugin> = rows.collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

/// Whether `old` and `new` are the same rows, commits included.
fn same_rows(old: &[GlobalPlugin], new: &[GlobalPlugin]) -> bool {
    sorted(old.iter()) == sorted(new.iter())
}

/// What a terminal is asked to confirm when the rows `old` of a vendor
/// become `new`: one line per plugin added, removed or changed in a field
/// other than its commit ([`GlobalPlugin::approved`]).
fn differences(old: &[GlobalPlugin], new: &[GlobalPlugin]) -> Vec<String> {
    let old: BTreeMap<&str, GlobalPlugin> = old
        .iter()
        .map(|p| (p.name.as_str(), p.approved()))
        .collect();
    let new: BTreeMap<&str, GlobalPlugin> = new
        .iter()
        .map(|p| (p.name.as_str(), p.approved()))
        .collect();
    let mut lines = Vec::new();
    for (name, row) in &new {
        match old.get(name) {
            None => lines.push(format!("+ plugin {name}: {}", row_text(row))),
            Some(before) if before != row => {
                let mut changes = Vec::new();
                let mut field = |what: &str, a: String, b: String| {
                    if a != b {
                        changes.push(format!("{what} {a} -> {b}"));
                    }
                };
                field("from", before.from.clone(), row.from.clone());
                field("path", before.path.clone(), row.path.clone());
                field(
                    "permission",
                    before.permission.as_str().to_string(),
                    row.permission.as_str().to_string(),
                );
                field("commands", list(&before.commands), list(&row.commands));
                field("reads", list(&before.reads), list(&row.reads));
                lines.push(format!("~ plugin {name}: {}", changes.join("; ")));
            }
            Some(_) => {}
        }
    }
    for (name, row) in &old {
        if !new.contains_key(name) {
            lines.push(format!("- plugin {name}: {}", row_text(row)));
        }
    }
    lines
}

fn list(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_string()
    } else {
        items.join(", ")
    }
}

fn row_text(row: &GlobalPlugin) -> String {
    format!(
        "commands {}; reads {}; path {}",
        list(&row.commands),
        list(&row.reads),
        row.path
    )
}

/// What `add` shows of `candidate` before it asks.
fn plan_text(candidate: &Candidate, found: &Read) -> String {
    let mut text = format!(
        "global vendor {} {} (commit {})\n  from {}\n",
        candidate.id, candidate.release.tag, candidate.release.commit, candidate.url
    );
    if found.rows.is_empty() {
        text.push_str("  no plugin runs as a global plugin\n");
    }
    for row in &found.rows {
        text.push_str(&format!("  plugin {}: {}\n", row.name, row_text(row)));
    }
    for plugin in &found.unusable {
        text.push_str(&format!(
            "  not usable: plugin {}: {}\n",
            plugin.name, plugin.reason
        ));
    }
    text
}

fn installed(candidate: &Candidate, found: Read, changed: bool) -> Installed {
    Installed {
        id: candidate.id.clone(),
        url: candidate.url.clone(),
        tag: candidate.release.tag.clone(),
        commit: candidate.release.commit.clone(),
        previous_tag: candidate.previous.as_ref().map(|p| p.tag.clone()),
        plugins: found.rows,
        unusable: found.unusable,
        changed,
    }
}

/// The command line of `command` with `requests`, for `next`.
fn invocation(command: &str, requests: &[AddRequest]) -> String {
    let mut line = command.to_string();
    for request in requests {
        line.push(' ');
        line.push_str(&request.query);
        if let Some(tag) = &request.tag {
            line.push_str(&format!("@{tag}"));
        }
    }
    line
}

/// Shows `shown` on the terminal of `confirmer` and asks `question`:
/// `trust.unconfirmed` without one, `trust.declined` when the answer is
/// not yes. `command` is the command to run again.
fn confirm(
    confirmer: Option<&dyn Confirmer>,
    shown: &str,
    question: &str,
    command: &str,
) -> Result<()> {
    if confirmer.is_none() {
        return Err(unconfirmed(command));
    }
    if !confirmer.is_some_and(|c| c.ask(shown, question)) {
        return Err(ConfigError::new(format!(
            "{FILE} was not written: the answer was not yes"
        ))
        .with_code("trust.declined")
        .with_why("the global vendors change only once lunar's user confirms the change on a terminal")
        .with_hint("run the command again and answer y once the plugins are checked")
        .with_next(command.to_string())
        .into());
    }
    Ok(())
}

/// `trust.unconfirmed`: `command` asks on a terminal, and there is none.
fn unconfirmed(command: &str) -> anyhow::Error {
    ConfigError::new(format!(
        "{FILE} was not written: `{command}` asks lunar's user on a terminal, and lunar runs without one (or with --json)"
    ))
    .with_code("trust.unconfirmed")
    .with_why("the global plugins run in every project and outside one; only a --global command that lunar's user confirms on a terminal changes what they may do, and nothing else confirms it")
    .with_hint("run the command in a terminal, without --json, and answer y once the plugins are checked")
    .with_next(command.to_string())
    .into()
}

/// `trust.unconfirmed` when the rows of the global vendor `id` changed
/// between the comparison that decided what to ask and the write;
/// `command` is the command to run again.
fn changed_meanwhile(id: &str, command: &str) -> anyhow::Error {
    ConfigError::new(format!(
        "global.toml changed meanwhile; run the command again (global vendor {id} is not what lunar compared the release with, and nothing was written)"
    ))
    .with_code("trust.unconfirmed")
    .with_why("what was confirmed, or written without asking, was the change from the rows that lunar read first; another --global command changed them since")
    .with_hint("run the command again: it reads global.toml anew and compares again")
    .with_next(command.to_string())
    .into()
}

fn not_installed(id: &str) -> anyhow::Error {
    argument_invalid(format!("no global vendor {id} is installed"))
        .with_hint("name a global vendor that `lunar vendor show --global` lists")
        .with_next("lunar vendor show --global")
        .into()
}

/// `cli.argument_invalid` for a vendor that only a project can use: `why`,
/// then where it goes.
fn project_only(id: &str, why: String) -> anyhow::Error {
    argument_invalid(format!(
        "{why}; install it into a project: lunar vendor add {id}"
    ))
    .with_hint("a global vendor is a vendor without features that requires no other vendor; add this one to a project's lunar.toml")
    .with_next(format!("lunar vendor add {id}"))
    .into()
}

fn argument_invalid(message: String) -> ConfigError {
    ConfigError::new(message).with_code("cli.argument_invalid")
}

/// Whether `a` and `b` name one repository.
fn same_url(a: &str, b: &str) -> bool {
    matches!((normalized_url(a), normalized_url(b)), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
