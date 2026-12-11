// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor add`: vendors from the indexes into lunar.toml,
//! lunar.lock and local clones.
//!
//! The releases are chosen from the indexes and completed with the vendors
//! their hard `requires` need; the change to lunar.toml is computed before
//! anything is fetched. Each release is fetched into a temporary
//! repository, isolated as the provenance check is
//! ([`crate::index::fetch`]), and its commit must be the one the index
//! pins; once every release is fetched and the vendors that the index
//! added are ones that the releases require, its objects and its tag are
//! imported into the local clone (a new one is created empty). The
//! candidate lock moves the new
//! vendors only ([`LockMode::Only`]) and is checked and saved through the
//! trust gate as `lunar vendor lock` saves its own; then lunar.toml is
//! written, and only the clones that this run created are checked out.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::build::vendor::{self, LockMode};
use crate::build::vendor_manifest::VendorDep;
use crate::config::lock::{LOCK_FILE, Lock};
use crate::config::trust::{TRUST_FILE, shell_quote};
use crate::config::{LUNAR_VENDOR, PROJECT_FILE, Project, VendorEntry};
use crate::index::Remotes;
use crate::index::cache::Cache;
use crate::index::catalog::{self, Catalog, Mode, Release, State};
use crate::index::fetch::{FETCHED, Fetched, History, fetch_release};
use crate::index::format::Kind;
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt, location};
use crate::infra::git;
use crate::infra::home::Home;
use crate::infra::progress::{self, Verb};
use crate::plugin::Permission;

/// The `schema_version` of the `lunar vendor add` document.
pub const ADD_SCHEMA_VERSION: u32 = 1;

/// One argument of `lunar vendor add`: `[<index>/]<id>[@<tag>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    /// `[<index>/]<id>`, as the indexes are asked for it.
    pub query: String,
    pub tag: Option<String>,
}

impl AddRequest {
    /// Reads `[<index>/]<id>[@<tag>]`; `cli.argument_invalid` for an empty
    /// part.
    pub fn parse(argument: &str) -> Result<Self> {
        let (query, tag) = match argument.split_once('@') {
            Some((query, tag)) => (query, Some(tag)),
            None => (argument, None),
        };
        let id = query.rsplit_once('/').map_or(query, |(_, id)| id);
        if id.is_empty() || tag.is_some_and(str::is_empty) || query.starts_with('/') {
            return Err(argument_invalid(format!(
                "{argument:?} is not [<index>/]<id>[@<tag>]"
            ))
            .with_hint("name a vendor as `lunar vendor search` lists it, with @<tag> for a release other than the latest")
            .with_next("lunar vendor search")
            .into());
        }
        Ok(Self {
            query: query.to_string(),
            tag: tag.map(str::to_string),
        })
    }

    /// The vendor ID that the request names: the part after the index.
    pub fn id(&self) -> &str {
        self.query
            .rsplit_once('/')
            .map_or(self.query.as_str(), |(_, id)| id)
    }
}

/// What `lunar vendor add` is asked.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    pub requests: Vec<AddRequest>,
    /// `--local`: the clone of the one requested vendor, relative to the
    /// project directory.
    pub local: Option<String>,
    /// `--allow-yanked`: a yanked release named with `@<tag>` may be added.
    pub allow_yanked: bool,
}

/// The document of `lunar vendor add`.
#[derive(Debug, Clone, Serialize)]
pub struct AddReport {
    pub schema_version: u32,
    /// The vendors added: those asked for, then the vendors without
    /// features that their hard `requires` needed.
    pub vendors: Vec<AddedVendor>,
    /// Notes on the change (an optional dependency that is not added, a
    /// newer release that needs a newer lunar, hooks that act on nothing).
    pub notes: Vec<String>,
    /// The files written, in the order they were written.
    pub written: Vec<String>,
    /// Commands to run: the checkouts of the clones that existed, and
    /// `lunar plugin fetch` when an added vendor has a Rust plugin.
    pub next: Vec<String>,
}

/// One vendor of [`AddReport`].
#[derive(Debug, Clone, Serialize)]
pub struct AddedVendor {
    pub id: String,
    /// The index that gave the release.
    pub index: String,
    pub url: String,
    pub tag: String,
    pub commit: String,
    /// `features` or `plugins`.
    pub kind: &'static str,
    /// `local` of its lunar.toml entry, relative to the project directory.
    pub local: String,
    /// Asked for, rather than added for a hard `requires`.
    pub requested: bool,
    /// Whether this run created the clone (and checked it out).
    pub created: bool,
    /// The highest permission of its plugins, as the index derived it; the
    /// trust gate reads the locked commit itself.
    pub permission: Option<Permission>,
    pub hooks: bool,
    pub keys: bool,
}

/// Where `lunar vendor add` reads the indexes from and which URL git asks
/// for each repository ([`Remotes`] stands local repositories in for
/// remotes in tests).
pub(crate) struct Sources<'a> {
    pub(crate) cache: Cache,
    pub(crate) remotes: &'a Remotes,
}

/// `lunar vendor add`: adds the vendors of `options` to `project`, which
/// may lack the `lunar` entry ([`Project::load_without_lunar_vendor`]).
/// `confirmer` confirms the trust changes as for `lunar vendor lock`.
pub fn add(
    project: &Project,
    home: &Home,
    options: &AddOptions,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
) -> Result<AddReport> {
    let remotes = Remotes::default();
    let sources = Sources {
        cache: Cache::open(Some(&project.root))?,
        remotes: &remotes,
    };
    add_with(project, home, options, confirmer, &sources)
}

/// A release that this run adds.
#[derive(Debug, Clone)]
struct Planned {
    /// The entry ID of lunar.toml.
    id: String,
    index: String,
    url: String,
    release: Release,
    requested: bool,
    local: String,
    /// The local clone, absolute.
    dir: PathBuf,
    /// An entry of lunar.toml that `lunar vendor update` moves to the
    /// release, rather than a vendor that the command adds.
    listed: bool,
}

impl Planned {
    fn entry(&self) -> VendorEntry {
        VendorEntry {
            id: self.id.clone(),
            url: self.url.clone(),
            local: self.local.clone(),
            reference: None,
            tag: Some(self.release.tag.clone()),
        }
    }

    /// The vendor IDs of its repository: the root and, with features, its
    /// public members.
    fn vendor_ids(&self) -> Vec<String> {
        std::iter::once(self.id.clone())
            .chain(self.release.row.members.iter().map(|m| m.id.clone()))
            .collect()
    }

    /// Its hard and optional `requires`, by the vendor that declares them.
    fn requires(&self) -> Vec<(String, VendorDep)> {
        let row = &self.release.row;
        row.requires
            .iter()
            .map(|dep| (self.id.clone(), dep.clone()))
            .chain(
                row.members
                    .iter()
                    .flat_map(|m| m.requires.iter().map(|dep| (m.id.clone(), dep.clone()))),
            )
            .collect()
    }
}

pub(crate) fn add_with(
    project: &Project,
    home: &Home,
    options: &AddOptions,
    confirmer: Option<&dyn crate::config::trust::Confirmer>,
    sources: &Sources,
) -> Result<AddReport> {
    if options.requests.is_empty() {
        return Err(
            argument_invalid("name at least one vendor to add".to_string())
                .with_hint("name a vendor as `lunar vendor search` lists it")
                .with_next("lunar vendor search")
                .into(),
        );
    }
    if options.local.is_some() && options.requests.len() != 1 {
        return Err(argument_invalid(format!(
            "--local names the clone of one vendor, but {} vendors are named",
            options.requests.len()
        ))
        .with_hint("add the vendor with --local on its own, then the others")
        .with_next(format!(
            "lunar vendor add {} --local <dir>",
            options.requests[0].query
        ))
        .into());
    }
    let lunar_missing = project.config.vendor(LUNAR_VENDOR).is_none();
    if lunar_missing && !options.requests.iter().any(|r| r.id() == LUNAR_VENDOR) {
        return Err(argument_invalid(format!(
            "{PROJECT_FILE} has no vendor {LUNAR_VENDOR}: add the vendor with features first: lunar vendor add {LUNAR_VENDOR}"
        ))
        .with_at(location(PROJECT_FILE, None, Some("vendor")))
        .with_hint(format!(
            "every project has the vendor {LUNAR_VENDOR}; add it first, or in the same command"
        ))
        .with_next(format!("lunar vendor add {LUNAR_VENDOR}"))
        .into());
    }
    let tmp = home.tmp_dir()?;
    let project_file = project.root.join(PROJECT_FILE);
    let read = fs::read_to_string(&project_file)
        .with_context(|| format!("cannot read {}", project_file.display()))?;
    let previous = Lock::load(&project.root)?;
    let mut notes = Vec::new();

    let catalog = read_catalog(project, sources, &tmp, &mut notes)?;

    // 1. The releases asked for.
    let mut plan: Vec<Planned> = Vec::new();
    for request in &options.requests {
        let planned = resolve(
            &catalog,
            project,
            request.query.as_str(),
            request.id(),
            request.tag.as_deref(),
            options.allow_yanked,
            true,
            &mut notes,
        )?;
        if let Some(twice) = plan.iter().find(|p| same_url(&p.url, &planned.url)) {
            return Err(argument_invalid(format!(
                "{} and {} name one repository, {}",
                twice.id, planned.id, planned.url
            ))
            .with_hint("name each vendor once")
            .into());
        }
        plan.push(planned);
    }

    // 2. The vendors that their hard `requires` need, read with the rows
    // of the listed vendors, which must be current first.
    let none = BTreeMap::new();
    vendor::rows_current(project, &previous, &none)?;
    let lunar_declarations = loaded_lunar(project, &previous, &tmp, OldLunar::Kept)?;
    let kinds = crate::build::vendor_graph::kinds(project, &tmp, &previous);
    unreadable_trusted(project, &previous, &tmp, &kinds, &none)?;
    let loaded = loaded_features(
        project,
        home,
        &previous,
        &kinds.features,
        lunar_declarations.as_ref(),
    )?;
    let deferred = closure(
        &catalog,
        project,
        &kinds.plugins,
        &loaded,
        options.allow_yanked,
        &mut plan,
        &mut notes,
    )?;

    // 3. Where each clone goes; the clones that exist must be the vendor's.
    place(project, options.local.as_deref(), &mut plan)?;
    for planned in &plan {
        if planned.dir.exists() {
            existing_clone(&tmp, planned)?;
        }
    }
    let targets: BTreeMap<String, String> = plan
        .iter()
        .map(|p| (p.id.clone(), p.release.commit.clone()))
        .collect();
    let mut candidate = project.clone();
    candidate
        .config
        .vendors
        .extend(plan.iter().map(Planned::entry));
    // The other vendors' rows must be current before anything is fetched.
    vendor::rows_current(&candidate, &previous, &targets)?;

    // 4. The change to lunar.toml, before anything is fetched.
    let entries: Vec<VendorEntry> = plan.iter().map(Planned::entry).collect();
    let edit = TomlChange::adding(&project_file, &read, project, &entries)?;

    // 5. Fetch each release, check what it declares, then import it into
    // its clone.
    let mut created = Created::default();
    let imported = |created: &Created, err: anyhow::Error| -> anyhow::Error {
        nothing_written(err, &plan, created)
    };
    fetch_and_import(&tmp, sources.remotes, &plan, &mut created)?;

    // 6. The candidate lock, checked, through the trust gate. A row that
    // lunar.lock still has for a vendor added here (its entry was taken
    // out of lunar.toml by hand) was never checked: it approves nothing.
    let unread: BTreeSet<String> = targets.keys().cloned().collect();
    let mut candidate_lock = match vendor::lock_candidate(
        &candidate,
        &tmp,
        &LockMode::Only {
            targets: &targets,
            removed: None,
            unread: &unread,
        },
        sources.remotes,
    ) {
        Ok(found) => found,
        Err(err) => return Err(imported(&created, err)),
    };
    deferred_met(&deferred, &candidate_lock.declared).map_err(|err| imported(&created, err))?;
    let lunar_now = candidate_lock.declared.get(LUNAR_VENDOR);
    hook_notes(lunar_now.map(Vec::as_slice), &plan, &mut notes);
    let mut shown = String::new();
    for planned in &plan {
        shown.push_str(&plan_line(planned, created.contains(&planned.dir)));
    }
    for note in &notes {
        shown.push_str(&format!("note: {note}\n"));
    }
    candidate_lock.notes = format!("{shown}{}", candidate_lock.notes);
    let trust_before = fs::read(project.root.join(TRUST_FILE)).ok();
    let saved = vendor::save_candidate(&project.root, &candidate_lock, confirmer, &mut || {
        fault(Fault::BeforeLock)
    });
    let mut written = Vec::new();
    let trust_written = fs::read(project.root.join(TRUST_FILE)).ok() != trust_before;
    if trust_written {
        written.push(TRUST_FILE.to_string());
    }
    // lunar.lock written without the `features = true` that was confirmed:
    // the rest is written, so that only the flag is left to add.
    let mut features_left = None;
    match saved {
        Ok(_) => written.push(LOCK_FILE.to_string()),
        Err(err) if err.is::<crate::config::trust::FeaturesNotWritten>() => {
            written.push(LOCK_FILE.to_string());
            features_left = Some(err);
        }
        Err(err) if trust_written => {
            return Err(incomplete(
                err,
                &written,
                &[LOCK_FILE, PROJECT_FILE],
                "run the same command again: the clones exist now and keep what was fetched"
                    .to_string(),
                vec![crate::infra::error::invocation_or(|| {
                    "lunar vendor add".to_string()
                })],
            ));
        }
        Err(err) => return Err(imported(&created, err)),
    }

    // 7. lunar.toml, if nobody changed it since it was read.
    if let Err(err) = fault(Fault::BeforeToml).and_then(|()| edit.write(&project_file, &read)) {
        let (hint, next) = toml_by_hand(&edit.manual, &plan, &created);
        return Err(toml_incomplete(
            err,
            &written,
            features_left.as_ref(),
            hint,
            next,
        ));
    }
    written.push(PROJECT_FILE.to_string());

    // 8. Check out the clones that this run created; the others are the
    // user's.
    let next = update::checkouts(
        &tmp,
        &plan,
        &mut created,
        &written,
        &mut notes,
        features_left,
    )?;
    let vendors = plan.iter().map(|p| added_vendor(p, &created)).collect();
    Ok(AddReport {
        schema_version: ADD_SCHEMA_VERSION,
        vendors,
        notes,
        written,
        next,
    })
}

/// The entry of `planned` in the report of the vendors added.
fn added_vendor(p: &Planned, created: &Created) -> AddedVendor {
    let plugins = &p.release.row.plugins;
    AddedVendor {
        id: p.id.clone(),
        index: p.index.clone(),
        url: p.url.clone(),
        tag: p.release.tag.clone(),
        commit: p.release.commit.clone(),
        kind: p.release.row.kind.as_str(),
        local: p.local.clone(),
        requested: p.requested,
        created: created.contains(&p.dir),
        permission: plugins.iter().map(|plugin| plugin.permission).max(),
        hooks: plugins.iter().any(|plugin| !plugin.hooks.is_empty()),
        keys: plugins.iter().any(|plugin| !plugin.keys.is_empty()),
    }
}

/// The indexes of `project`, fetched first; a note for each index that is
/// read from its cache or not read; `index.unavailable` when none is read.
fn read_catalog(
    project: &Project,
    sources: &Sources,
    tmp: &Path,
    notes: &mut Vec<String>,
) -> Result<Catalog> {
    read_indexes(
        &catalog::sources(&project.config.indexes),
        sources,
        tmp,
        notes,
    )
}

/// The indexes `indexes`, fetched first; a note for each index that is
/// read from its cache or not read; `index.unavailable` when none is read.
pub(crate) fn read_indexes(
    indexes: &[catalog::Source],
    sources: &Sources,
    tmp: &Path,
    notes: &mut Vec<String>,
) -> Result<Catalog> {
    let catalog = catalog::load_with(indexes, &sources.cache, Mode::Update, tmp, sources.remotes)?;
    for index in &catalog.indexes {
        match index.state {
            State::Updated => {}
            State::Cached => notes.push(format!(
                "index {} could not be fetched ({}); its cache is read",
                index.name,
                index.reason.as_deref().unwrap_or("")
            )),
            State::Unavailable | State::Invalid => notes.push(format!(
                "index {} was not read: {}",
                index.name,
                index.reason.as_deref().unwrap_or("")
            )),
        }
    }
    catalog.require_read()?;
    Ok(catalog)
}

fn argument_invalid(message: String) -> ConfigError {
    ConfigError::new(message).with_code("cli.argument_invalid")
}

/// A URL as the indexes compare it ([`crate::index::catalog`]).
fn url_key(url: &str) -> Option<String> {
    crate::config::trust::normalize(url)
        .ok()
        .map(|u| u.to_ascii_lowercase())
}

fn same_url(a: &str, b: &str) -> bool {
    url_key(a).is_some_and(|key| Some(key) == url_key(b))
}

/// The release of the vendor `query` that the indexes give, as the entry
/// `id` of lunar.toml: `tag`, or the latest one this lunar can use. A
/// vendor that lunar.toml lists, by its URL or by `id`, is an error, and
/// so is a kind that this command does not add.
#[expect(clippy::too_many_arguments, reason = "one request with its context")]
fn resolve(
    catalog: &Catalog,
    project: &Project,
    query: &str,
    id: &str,
    tag: Option<&str>,
    allow_yanked: bool,
    requested: bool,
    notes: &mut Vec<String>,
) -> Result<Planned> {
    let vendor = catalog.find(query)?;
    if let Some(listed) = project
        .config
        .vendors
        .iter()
        .find(|v| same_url(&v.url, &vendor.url))
    {
        // `lunar vendor update` moves only an entry with a tag; the rest
        // are locked by `lunar vendor lock`. Nothing is left to lock here:
        // the next step only shows the vendors as they are locked.
        let (hint, next) = if listed.reference.is_some() {
            (
                format!(
                    "vendor {} is a vendor of a source repository, locked per KMI branch by `lunar vendor lock`; it has no releases to move to",
                    listed.id
                ),
                "lunar vendor show".to_string(),
            )
        } else if listed.tag.is_none() {
            let (write, run) = match tag {
                Some(tag) => (
                    format!("write `tag = \"{tag}\"` into its entry"),
                    format!("lunar vendor update {} --tag {tag}", listed.id),
                ),
                None => (
                    "write the tag of a release as its `tag`".to_string(),
                    format!("lunar vendor update {} --tag <tag>", listed.id),
                ),
            };
            (
                format!(
                    "vendor {} has no tag, so `lunar vendor update` leaves it alone and `lunar vendor lock` locks the main of its local clone; to follow its releases, {write} in {PROJECT_FILE}, then run `{run}`",
                    listed.id
                ),
                "lunar vendor show".to_string(),
            )
        } else {
            let next = match tag {
                Some(tag) => format!("lunar vendor update {} --tag {tag}", listed.id),
                None => format!("lunar vendor update {}", listed.id),
            };
            (
                format!("a vendor that lunar.toml lists moves to another release with `{next}`"),
                next,
            )
        };
        return Err(
            argument_invalid(format!("{} is already listed as {}", vendor.url, listed.id))
                .with_at(location(PROJECT_FILE, None, Some("vendor")))
                .with_hint(hint)
                .with_next(next)
                .into(),
        );
    }
    if let Some(listed) = project.config.vendor(id) {
        let err = argument_invalid(format!(
            "{PROJECT_FILE} lists vendor {id} from {}, not from {}",
            listed.url, vendor.url
        ))
        .with_at(location(PROJECT_FILE, None, Some("vendor")));
        // lunar cannot be removed: its URL is changed by hand.
        let err = if id == crate::config::LUNAR_VENDOR {
            err.with_hint(format!(
                "vendor {id} cannot be removed; to take it from {}, change the `url` and `tag` of its entry in {PROJECT_FILE} by hand and point the origin of its local clone at that URL, then run `lunar vendor update {id} --tag <tag>` with that tag: it fetches the release apart and checks it against the index",
                vendor.url
            ))
            .with_next("lunar vendor show")
        } else {
            err.with_hint(format!(
                "a vendor ID names one repository: remove vendor {id} from {PROJECT_FILE} first to add the other"
            ))
            .with_next(format!("lunar vendor remove {id}"))
        };
        return Err(err.into());
    }
    let lunar_listed = project.config.vendor(LUNAR_VENDOR).is_some();
    let release = chosen_release(vendor, id, tag, allow_yanked, lunar_listed, notes)?;
    Ok(Planned {
        id: id.to_string(),
        index: vendor.index.clone(),
        url: vendor.url.clone(),
        release,
        requested,
        local: String::new(),
        dir: PathBuf::new(),
        listed: false,
    })
}

/// The release of `vendor` for the entry `id` of lunar.toml: `tag`, or
/// the latest one this lunar can use. A yanked release needs
/// `allow_yanked`; a release that needs a newer lunar, or of a kind that
/// the entry cannot have, is an error. A repository with features other
/// than `lunar` joins a project whose lunar.toml lists `lunar` already
/// (`lunar_listed`), not one that adds it in the same command.
pub(crate) fn chosen_release(
    vendor: &crate::index::catalog::Vendor,
    id: &str,
    tag: Option<&str>,
    allow_yanked: bool,
    lunar_listed: bool,
    notes: &mut Vec<String>,
) -> Result<Release> {
    let release = vendor.pick(tag)?.clone();
    if let Some(yank) = &release.yanked
        && !allow_yanked
    {
        return Err(argument_invalid(format!(
            "release {} of {} is yanked in index {}: {}",
            release.tag,
            vendor.listing(),
            yank.index,
            yank.reason
        ))
        .with_hint("choose another release, or pass --allow-yanked to add it anyway")
        .with_next(format!("lunar vendor info {}", vendor.listing()))
        .into());
    }
    if let Some(needs) = &release.needs {
        return Err(ConfigError::new(format!(
            "release {} of {} needs lunar {needs} or newer (this is lunar {})",
            release.tag,
            vendor.listing(),
            crate::build::vendor_manifest::LUNAR_VERSION
        ))
        .with_code("vendor.manifest_invalid")
        .with_hint("choose a release that this lunar reads, or update lunar")
        .with_next(format!("lunar vendor info {}", vendor.listing()))
        .into());
    }
    let kind = release.row.kind;
    if kind == Kind::Features && id != LUNAR_VENDOR && !lunar_listed {
        return Err(argument_invalid(format!(
            "{} is a repository with features, which joins the repository {LUNAR_VENDOR}; add lunar first: lunar vendor add {LUNAR_VENDOR}, then lunar vendor add {id}",
            vendor.listing()
        ))
        .with_at(location(PROJECT_FILE, None, Some("vendor")))
        .with_hint(format!(
            "add the vendor {LUNAR_VENDOR} on its own, then the repository with features {id} in a second command"
        ))
        .with_next(format!("lunar vendor add {LUNAR_VENDOR}"))
        .into());
    }
    if kind == Kind::Plugins && id == LUNAR_VENDOR {
        return Err(argument_invalid(format!(
            "{} is a vendor without features, but vendor {LUNAR_VENDOR} is the repository with features",
            vendor.listing()
        ))
        .with_hint("add a vendor without features under its own ID, and the vendor lunar")
        .with_next(format!("lunar vendor info {}", vendor.listing()))
        .into());
    }
    if tag.is_none()
        && let Some(newer) = vendor.newer()
    {
        notes.push(format!(
            "{} has a newer release {}, which needs lunar {}",
            vendor.listing(),
            newer.tag,
            newer.needs.as_deref().unwrap_or_default()
        ));
    }
    Ok(release)
}

/// What a command does with lunar's commit of lunar.lock, decided once
/// before anything is fetched ([`old_lunar`]): the trust check of
/// [`loaded_lunar`] and the old scope map of the candidate lock
/// ([`unread`]) both follow this one answer, so a commit that appears
/// between the two is never read unchecked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OldLunar {
    /// lunar does not move: its declarations are read at that commit.
    Kept,
    /// lunar moves, and the candidate lock reads that commit for the old
    /// scope map: trust.toml is asked first.
    Read,
    /// lunar moves, and nothing of that commit is read.
    Unread,
}

/// Whether lunar's commit of lunar.lock is read when `vendor update`
/// moves the vendors `moving`: [`OldLunar::Kept`] when lunar is not
/// among them; when it is, [`OldLunar::Read`] only when lunar.lock has a
/// plugin with a `scope` (without one, the candidate lock judges no old
/// scope: [`vendor::scoped`]), at the URL that lunar.toml has now, and
/// with its clone and the commit there; else [`OldLunar::Unread`].
pub(crate) fn old_lunar(
    project: &Project,
    previous: &Lock,
    tmp: &Path,
    moving: &BTreeMap<String, String>,
) -> OldLunar {
    if !moving.contains_key(LUNAR_VENDOR) {
        return OldLunar::Kept;
    }
    if !vendor::scoped(previous) {
        return OldLunar::Unread;
    }
    let Some(entry) = project.config.vendor(LUNAR_VENDOR) else {
        return OldLunar::Unread;
    };
    let Some(row) = previous.vendor(LUNAR_VENDOR) else {
        return OldLunar::Unread;
    };
    let local = vendor::entry_dir(project, entry);
    if row.url == entry.url && vendor::locked_present(tmp, &local, &row.commit).is_ok() {
        OldLunar::Read
    } else {
        OldLunar::Unread
    }
}

/// The vendor IDs of the `lunar` repository that lunar.toml lists, and
/// what they declare, read at its locked commit once its clone and the
/// commit are there and trust.toml confirms its URL
/// ([`vendor::locked_features_trusted`]); `None` without the entry. When
/// `vendor update` moves lunar (`old` is not [`OldLunar::Kept`]), its old
/// commit is not read here: the plan has the new release's row, which
/// supersedes it.
fn loaded_lunar(
    project: &Project,
    previous: &Lock,
    tmp: &Path,
    old: OldLunar,
) -> Result<Option<crate::plugin::vendor::Declarations>> {
    let Some(entry) = project.config.vendor(LUNAR_VENDOR) else {
        return Ok(None);
    };
    let Some(row) = previous.vendor(LUNAR_VENDOR) else {
        // `rows_current` reported it before this is called.
        return Ok(Some(crate::plugin::vendor::Declarations::default()));
    };
    match old {
        OldLunar::Kept => {}
        // The candidate lock reads the old commit for the old scope map:
        // that read needs the flag, for the URL that lunar.toml has now,
        // which is the one lunar.lock locked it from.
        OldLunar::Read => {
            vendor::features_trusted(project, entry, true)?;
            return Ok(Some(crate::plugin::vendor::Declarations::default()));
        }
        OldLunar::Unread => return Ok(Some(crate::plugin::vendor::Declarations::default())),
    }
    let local = vendor::entry_dir(project, entry);
    // Nothing can be read without the clone or the commit: that is said
    // first. Its declarations are read only once trust.toml has the URL
    // that lunar.lock locked its commit from with `features = true`, as
    // for the other repositories with features.
    vendor::locked_present(tmp, &local, &row.commit)?;
    vendor::locked_features_trusted(project, entry, &row.url)?;
    let mut declarations =
        crate::plugin::vendor::declared(tmp, &local, LUNAR_VENDOR, &row.commit, || Ok(Vec::new()))
            .with_context(|| {
                format!(
                    "the vendors of {LUNAR_VENDOR} are read at its locked commit {}",
                    row.commit
                )
            })?;
    if declarations.vendors.is_empty() {
        declarations.vendors.push(LUNAR_VENDOR.to_string());
    }
    Ok(Some(declarations))
}

/// The entries of `kinds` whose kind cannot be read at their locked
/// commit, as [`vendor::locked_commit_of`] takes them before anything is
/// fetched: a missing clone or commit is said first (nothing of it can be
/// read, and the candidate lock stops on it), and one whose clone and
/// commit are there counts as a repository with features, whose URL
/// that lunar.lock locked it from needs `features = true`
/// ([`vendor::locked_features_trusted`]). The vendors that `vendor update`
/// moves (`moving`) are left out: their old commits are not read
/// ([`unread`]).
pub(crate) fn unreadable_trusted(
    project: &Project,
    previous: &Lock,
    tmp: &Path,
    kinds: &crate::build::vendor_graph::Kinds<'_>,
    moving: &BTreeMap<String, String>,
) -> Result<()> {
    for (entry, _) in &kinds.unreadable {
        if moving.contains_key(&entry.id) {
            continue;
        }
        let Some(row) = previous.vendor(&entry.id) else {
            continue;
        };
        vendor::locked_present(tmp, &vendor::entry_dir(project, entry), &row.commit)?;
        vendor::locked_features_trusted(project, entry, &row.url)?;
    }
    Ok(())
}

/// The vendors of `moving` (those that `vendor update` moves) whose
/// commit of lunar.lock the candidate lock does not read for the old
/// scope map ([`LockMode::Only`]): those whose kind cannot be read there
/// (a missing clone or commit too: the update may create the clone, and
/// then the old commit may be in it), and lunar when `old` is
/// [`OldLunar::Unread`]. Nothing that the update decides comes from these
/// commits, so trust.toml is not asked about them.
pub(crate) fn unread(
    kinds: &crate::build::vendor_graph::Kinds<'_>,
    moving: &BTreeMap<String, String>,
    old: OldLunar,
) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = kinds
        .unreadable
        .iter()
        .map(|(entry, _)| entry.id.clone())
        .filter(|id| moving.contains_key(id))
        .collect();
    if old == OldLunar::Unread {
        out.insert(LUNAR_VENDOR.to_string());
    }
    out
}

/// The vendor IDs of the repositories with features `features`: lunar's
/// as `lunar` ([`loaded_lunar`]) has them, the others read at their
/// locked commits once trust.toml confirms them
/// ([`vendor::locked_commit_of`]).
fn loaded_features(
    project: &Project,
    home: &Home,
    previous: &Lock,
    features: &[&VendorEntry],
    lunar: Option<&crate::plugin::vendor::Declarations>,
) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    if let Some(lunar) = lunar {
        ids.extend(lunar.vendors.iter().cloned());
    }
    for entry in features {
        if entry.id == LUNAR_VENDOR || previous.vendor(&entry.id).is_none() {
            continue;
        }
        let locked = vendor::locked_commit_of(project, home, previous, entry)?;
        let declarations = crate::plugin::vendor::declared(
            &locked.tmp,
            &locked.repo,
            &entry.id,
            &locked.commit,
            || Ok(Vec::new()),
        )
        .with_context(|| {
            format!(
                "the vendors of {} are read at its locked commit {}",
                entry.id, locked.commit
            )
        })?;
        ids.extend(declarations.vendors);
    }
    Ok(ids)
}

/// Completes `plan` with the vendors without features that the hard
/// `requires` of its releases (and of their members) name, by the kind
/// rules of the project's vendor graph: a string entry names a vendor with
/// features that is loaded (`loaded`, of every repository with features)
/// or that `plan` adds (a member too); a
/// `features = false` entry names a vendor without features that
/// lunar.toml lists (`listed_plugins`, the vendors without features of
/// lunar.toml) or that an index lists, which is added. An optional
/// dependency that is not there is only a note. When `plan` adds or
/// moves lunar, whose index row lists its public members only, a string
/// entry that nothing else meets may name a private member of its new
/// release: such entries are returned, for [`deferred_met`] to check
/// against what the candidate lock read at the fetched commit.
fn closure(
    catalog: &Catalog,
    project: &Project,
    listed_plugins: &[&VendorEntry],
    loaded: &BTreeSet<String>,
    allow_yanked: bool,
    plan: &mut Vec<Planned>,
    notes: &mut Vec<String>,
) -> Result<Vec<Deferred>> {
    let listed_plugins: BTreeSet<String> = listed_plugins.iter().map(|v| v.id.clone()).collect();
    let branch: BTreeSet<String> = project
        .config
        .branch_vendors()
        .into_iter()
        .map(|v| v.id.clone())
        .collect();
    let lunar_planned = plan.iter().any(|p| p.id == LUNAR_VENDOR);
    let mut deferred = Vec::new();
    let mut at = 0;
    while at < plan.len() {
        let planned = plan[at].clone();
        at += 1;
        let features: BTreeSet<String> = loaded
            .iter()
            .cloned()
            .chain(
                plan.iter()
                    .filter(|p| p.release.row.kind == Kind::Features)
                    .flat_map(Planned::vendor_ids),
            )
            .collect();
        let plugins = |plan: &[Planned]| -> BTreeSet<String> {
            listed_plugins
                .iter()
                .cloned()
                .chain(
                    plan.iter()
                        .filter(|p| p.release.row.kind == Kind::Plugins)
                        .map(|p| p.id.clone()),
                )
                .collect()
        };
        let wrong = |owner: &str, message: String| -> anyhow::Error {
            ConfigError::new(format!(
                "vendor {owner} of release {} of {}: {message}",
                planned.release.tag, planned.id
            ))
            .with_code("vendor.dependency_invalid")
            .with_hint("the release cannot be added to this project as it is; choose another release, or ask its maintainers")
            .with_next(format!("lunar vendor info {}/{}", planned.index, planned.id))
            .into()
        };
        for (owner, dep) in planned.requires() {
            match &dep {
                VendorDep::Hard(id) => {
                    if features.contains(id) {
                        continue;
                    }
                    if lunar_planned && !plugins(plan).contains(id) && !branch.contains(id) {
                        deferred.push(Deferred {
                            vendor: planned.id.clone(),
                            index: planned.index.clone(),
                            tag: planned.release.tag.clone(),
                            owner: owner.clone(),
                            id: id.clone(),
                        });
                        continue;
                    }
                    let message = if plugins(plan).contains(id) {
                        format!(
                            "requires names vendor {id}, a vendor without features; it would be written {{ id = \"{id}\", features = false }}"
                        )
                    } else if branch.contains(id) {
                        format!(
                            "requires names vendor {id}, a vendor of a source repository, which holds module groups only"
                        )
                    } else {
                        format!(
                            "requires names vendor {id}, a vendor with features that is neither loaded nor added by this command"
                        )
                    };
                    return Err(wrong(&owner, message));
                }
                VendorDep::Optional(opt) => {
                    if !features.contains(&opt.id) {
                        notes.push(format!(
                            "optional: lunar vendor add {} enables what vendor {owner} offers with it",
                            opt.id
                        ));
                    }
                }
                VendorDep::Plugins(dep) => {
                    if plugins(plan).contains(&dep.id) {
                        continue;
                    }
                    if features.contains(&dep.id) || branch.contains(&dep.id) {
                        return Err(wrong(
                            &owner,
                            format!(
                                "requires names vendor {} with features = false, but it is not a vendor without features",
                                dep.id
                            ),
                        ));
                    }
                    if dep.optional {
                        notes.push(format!(
                            "optional: lunar vendor add {} enables what vendor {owner} offers with it",
                            dep.id
                        ));
                        continue;
                    }
                    let found = catalog.find(&dep.id).map_err(|err| {
                        wrong(
                            &owner,
                            format!(
                                "requires vendor {} without features, which lunar.toml does not list and the indexes do not give: {err:#}",
                                dep.id
                            ),
                        )
                    })?;
                    let kind = found.latest().or(found.shown()).map(|r| r.row.kind);
                    if kind != Some(Kind::Plugins) || found.id != dep.id {
                        return Err(wrong(
                            &owner,
                            format!(
                                "requires vendor {} without features, but the index lists {} as {}",
                                dep.id,
                                found.listing(),
                                kind.map_or("a vendor without releases", |k| match k {
                                    Kind::Features => "a repository with features",
                                    Kind::Plugins => "another vendor",
                                })
                            ),
                        ));
                    }
                    let added = resolve(
                        catalog,
                        project,
                        &dep.id,
                        &dep.id,
                        None,
                        allow_yanked,
                        false,
                        notes,
                    )?;
                    if plan.iter().any(|p| same_url(&p.url, &added.url)) {
                        return Err(wrong(
                            &owner,
                            format!(
                                "requires vendor {}, whose repository this command adds under another ID",
                                dep.id
                            ),
                        ));
                    }
                    plan.push(added);
                }
            }
        }
    }
    Ok(deferred)
}

/// The clone of each release: `--local` for the one asked for, else
/// `../<last part of its URL without .git>`. A name that is not a plain
/// directory name, two clones in one directory, or one in the directory
/// of a vendor that lunar.toml lists, is an error. Directories are
/// compared as the system resolves them ([`vendor::local_path`]).
fn place(project: &Project, local: Option<&str>, plan: &mut [Planned]) -> Result<()> {
    for planned in plan.iter_mut() {
        planned.local = match (local, planned.requested) {
            (Some(local), true) => local.to_string(),
            _ => match clone_name(&planned.url) {
                Some(name) => format!("../{name}"),
                None => {
                    return Err(argument_invalid(format!(
                        "vendor {}: no directory name can be taken from its URL {} (the last part of its path must be letters, digits, '.', '_' or '-', and not '.' or '..')",
                        planned.id,
                        crate::config::trust::display_url(&planned.url)
                    ))
                    .with_hint("name the clone's directory with --local, and add the vendor on its own")
                    .with_next(format!("lunar vendor add {} --local <dir>", planned.id))
                    .into());
                }
            },
        };
        if climbs_back(&planned.local) {
            return Err(argument_invalid(format!(
                "vendor {}: the clone directory {} goes back up with `..` after a directory name, which is resolved only once that directory exists",
                planned.id,
                crate::config::trust::display_url(&planned.local)
            ))
            .with_hint("write a plain path: `..` only at its start, as in ../<name>")
            .with_next(format!("lunar vendor add {} --local <dir>", planned.id))
            .into());
        }
        planned.dir = vendor::local_path(project, &planned.local);
    }
    for (i, planned) in plan.iter().enumerate() {
        let other = plan[..i]
            .iter()
            .map(|p| (p.id.as_str(), p.dir.clone()))
            .chain(
                project
                    .config
                    .vendors
                    .iter()
                    .map(|v| (v.id.as_str(), vendor::entry_dir(project, v))),
            )
            .find(|(_, dir)| same_dir(dir, &planned.dir));
        if let Some((id, dir)) = other {
            return Err(argument_invalid(format!(
                "vendor {} would be cloned into {}, the directory of vendor {id}",
                planned.id,
                shown(&dir)
            ))
            .with_hint("give the vendor a directory of its own with --local, and add it on its own")
            .with_next(format!("lunar vendor add {} --local <dir>", planned.id))
            .into());
        }
    }
    Ok(())
}

/// Whether the path `local` has a `..` after a directory name, as
/// `missing/../vendor`: it names one directory before `missing` exists
/// and another after, so a clone there is refused. A leading `../` is
/// plain.
fn climbs_back(local: &str) -> bool {
    let mut named = false;
    for part in Path::new(local).components() {
        match part {
            std::path::Component::Normal(_) => named = true,
            std::path::Component::ParentDir if named => return true,
            _ => {}
        }
    }
    false
}

/// The default directory name of the clone of `url`: the last part of
/// its normalized path ([`crate::config::trust::normalize`], which drops
/// `.git`), if it is a plain name of letters, digits, `.`, `_` and `-`,
/// and not `.` or `..`.
fn clone_name(url: &str) -> Option<String> {
    let normalized = crate::config::trust::normalize(url).ok()?;
    let name = normalized.rsplit('/').next()?;
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    plain.then(|| name.to_string())
}

/// Whether `a` and `b` are one directory as the system resolves them:
/// the deepest part of each that exists is resolved (links and `..`),
/// and the rest is compared as written.
fn same_dir(a: &Path, b: &Path) -> bool {
    resolved(a) == resolved(b)
}

/// `path` as messages and printed commands show it: resolved as far as
/// it exists ([`same_dir`]), so without the `..` of a default `local`.
fn shown(path: &Path) -> String {
    resolved(path).display().to_string()
}

fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = fs::canonicalize(at) {
            return rest.iter().rev().fold(real, |out, part| out.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// A clone that exists must be a git repository whose `origin` is the
/// vendor's URL; its working tree is never touched.
fn existing_clone(tmp: &Path, planned: &Planned) -> Result<()> {
    let invalid = |why: String| -> anyhow::Error {
        let err = ConfigError::new(if planned.listed {
            format!(
                "the local clone {} of vendor {} exists but {why}",
                shown(&planned.dir),
                planned.id
            )
        } else {
            format!(
                "vendor {} would be cloned into {}, which exists but {why}",
                planned.id,
                shown(&planned.dir)
            )
        })
        .with_code("vendor.directory_invalid");
        if planned.listed {
            err.with_hint(format!(
                "make it a clone of {} (or set its origin to that URL), or point local of the entry in {PROJECT_FILE} at one",
                planned.url
            ))
            .with_next("lunar vendor show")
            .into()
        } else {
            err.with_hint("move the directory away, or name another one with --local")
                .with_next(format!("lunar vendor add {} --local <dir>", planned.id))
                .into()
        }
    };
    if !planned.dir.join(".git").exists() {
        return Err(invalid("is not a git repository".to_string()));
    }
    // Every value: git fetches from the first one, `--get` reads the last.
    let origins: Vec<String> = git::clone_output(
        tmp,
        &planned.dir,
        &["config", "--local", "--get-all", "remote.origin.url"],
    )
    .map(|out| {
        String::from_utf8_lossy(&out)
            .lines()
            .map(|line| line.trim().to_string())
            .collect()
    })
    .unwrap_or_default();
    if origins.len() > 1 {
        return Err(invalid(format!(
            "its origin is ambiguous: remote.origin.url has {} values",
            origins.len()
        )));
    }
    let origin = origins.into_iter().next().unwrap_or_default();
    if !same_repository(&origin, &planned.url) {
        return Err(invalid(format!(
            "its origin is not {} (it is {})",
            planned.url,
            if origin.is_empty() {
                "not set".to_string()
            } else {
                // A clone's origin may carry a credential, in any form:
                // redacted as one whole value, then escaped.
                crate::config::trust::display_url(&git::redact_url_argument(&origin))
            }
        )));
    }
    Ok(())
}

/// Whether the origin `origin` of a clone is the repository `url`: equal
/// in the normalized form of trust.toml ([`crate::config::trust::normalize`],
/// whose host alone is compared without case), after the user
/// information of an https origin is dropped.
fn same_repository(origin: &str, url: &str) -> bool {
    let origin = without_https_user(origin);
    match (
        crate::config::trust::normalize(&origin),
        crate::config::trust::normalize(url),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `url` without the `user[:password]@` of an https URL.
fn without_https_user(url: &str) -> String {
    let Some(rest) = url.strip_prefix("https://") else {
        return url.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("https://{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// A note for each vendor without features with hooks that no vendor
/// with features of the project requires: its hooks act on nothing.
/// `lunar` is what the candidate lock read of lunar's vendor.toml files,
/// at the commit it takes: when `plan` adds or moves lunar, that of its
/// new release, whose index row lists its public members only.
fn hook_notes(
    lunar: Option<&[crate::build::vendor_manifest::IndexedVendor]>,
    plan: &[Planned],
    notes: &mut Vec<String>,
) {
    let required: BTreeSet<String> = lunar
        .unwrap_or_default()
        .iter()
        .flat_map(|v| &v.manifest.requires)
        .filter_map(|dep| match dep {
            VendorDep::Plugins(dep) => Some(dep.id.clone()),
            _ => None,
        })
        .chain(
            plan.iter()
                .filter(|p| p.release.row.kind == Kind::Features)
                .flat_map(|p| p.requires())
                .filter_map(|(_, dep)| match dep {
                    VendorDep::Plugins(dep) => Some(dep.id),
                    _ => None,
                }),
        )
        .collect();
    for planned in plan {
        let hooks = planned
            .release
            .row
            .plugins
            .iter()
            .any(|p| !p.hooks.is_empty());
        if planned.release.row.kind == Kind::Plugins && hooks && !required.contains(&planned.id) {
            notes.push(format!(
                "vendor {}: its hooks act on no vendor in this project (no vendor with features requires it)",
                planned.id
            ));
        }
    }
}

/// The line of the plan that the trust gate shows above the changes.
fn plan_line(planned: &Planned, created: bool) -> String {
    let row = &planned.release.row;
    let mut what = Vec::new();
    if let Some(top) = row.plugins.iter().map(|p| p.permission).max() {
        what.push(format!("plugins up to {}", top.as_str()));
    }
    if row.plugins.iter().any(|p| !p.hooks.is_empty()) {
        what.push("hooks".to_string());
    }
    if row.plugins.iter().any(|p| !p.keys.is_empty()) {
        what.push("profile keys".to_string());
    }
    format!(
        "add vendor {} ({}, {}): {} at tag {}, commit {}, clone {} ({}){}\n",
        planned.id,
        row.kind.as_str(),
        if planned.requested {
            "asked for".to_string()
        } else {
            "required".to_string()
        },
        planned.url,
        planned.release.tag,
        planned.release.commit,
        planned.local,
        if created { "new" } else { "exists" },
        if what.is_empty() {
            String::new()
        } else {
            format!(
                "; {}, as index {} lists them",
                what.join(", "),
                planned.index
            )
        }
    )
}

fn checkout_command(planned: &Planned) -> String {
    format!(
        "git -C {} checkout --detach {}",
        shell_quote(&shown(&planned.dir)),
        planned.release.commit
    )
}

/// Fetches every release of `plan` into a temporary repository of its
/// own and checks it against the index ([`fetched_release`]), checks that
/// the index added no vendor that the releases do not require
/// ([`added_as_declared`]), and only then creates the clones that do not
/// exist (recorded in `created`) and imports each release into its clone
/// ([`import_release`]): an index row that does not match its release
/// leaves no directory and no object behind. The error says what was
/// written: nothing, and where the objects imported so far stay.
fn fetch_and_import(
    tmp: &Path,
    remotes: &Remotes,
    plan: &[Planned],
    created: &mut Created,
) -> Result<()> {
    let untouched = |err: anyhow::Error| nothing_written(err, &[], &Created::default());
    let mut fetched = Vec::new();
    let mut declared = Vec::new();
    for planned in plan {
        let (release, requires) = fetched_release(tmp, remotes, planned).map_err(untouched)?;
        fetched.push(release);
        declared.push(requires);
    }
    added_as_declared(plan, &declared).map_err(untouched)?;
    for (planned, release) in plan.iter().zip(&fetched) {
        import_release(tmp, planned, release, created)
            .map_err(|err| nothing_written(err, plan, created))?;
    }
    Ok(())
}

/// [`fetch_pinned`] of the release of `planned`.
fn fetched_release(
    tmp: &Path,
    remotes: &Remotes,
    planned: &Planned,
) -> Result<(Fetched, Vec<VendorDep>)> {
    fetch_pinned(
        tmp,
        remotes,
        &PinnedRelease {
            id: &planned.id,
            index: &planned.index,
            url: &planned.url,
            tag: &planned.release.tag,
            commit: &planned.release.commit,
        },
    )
}

/// A release as an index pins it: the vendor `id` of index `index` at
/// `url`, tag `tag` at commit `commit`.
pub(crate) struct PinnedRelease<'a> {
    pub(crate) id: &'a str,
    pub(crate) index: &'a str,
    pub(crate) url: &'a str,
    pub(crate) tag: &'a str,
    pub(crate) commit: &'a str,
}

/// Fetches the release `planned` in a temporary repository and checks
/// that its tag is the commit the index pins; the fetched release and the
/// `requires` that its `vendor.toml` files declare at that commit.
pub(crate) fn fetch_pinned(
    tmp: &Path,
    remotes: &Remotes,
    planned: &PinnedRelease,
) -> Result<(Fetched, Vec<VendorDep>)> {
    let tag = planned.tag;
    let commit = planned.commit;
    progress::status(Verb::Fetching, &format!("vendor {} {tag}", planned.id));
    fs::create_dir_all(tmp)
        .with_context(|| format!("cannot create the directory {}", tmp.display()))?;
    let fetched = fetch_release(
        tmp,
        remotes.transport(planned.url),
        tag,
        remotes.fetch_bytes(),
        History::Full,
    )
    .map_err(|why| {
        anyhow::Error::from(
            ConfigError::new(format!(
                "release {tag} of vendor {} could not be fetched from {}: {why}",
                planned.id, planned.url
            ))
            .with_code("network.fetch_failed")
            .with_exit_code(crate::infra::report::EXIT_FAILURE)
            .with_hint("check that the repository can be reached (this needs the network), then run the command again")
            .with_next(format!("lunar vendor info {}/{}", planned.index, planned.id)),
        )
    })?;
    if fetched.commit != commit {
        return Err(ConfigError::new(format!(
            "tag {tag} of {} is commit {}, but index {} pins release {tag} of {} to commit {commit}",
            planned.url, fetched.commit, planned.index, planned.id
        ))
        .with_code("vendor.index_mismatch")
        .with_hint(format!(
            "the remote tag is not the release that index {} checked (it was moved, or the index is wrong): nothing was written; ask the index's maintainers, or choose another release",
            planned.index
        ))
        .with_next(format!("lunar vendor info {}/{}", planned.index, planned.id))
        .into());
    }
    let requires = crate::index::derive::declared_requires(&fetched).map_err(|why| {
        anyhow::Error::from(
            ConfigError::new(format!(
                "release {tag} of vendor {} (commit {commit}, which index {} pins) does not read as the index lists it: {}",
                planned.id,
                planned.index,
                why.join("; ")
            ))
            .with_code("vendor.index_mismatch")
            .with_hint("nothing was written; ask the index's maintainers, or choose another release")
            .with_next(format!("lunar vendor info {}/{}", planned.index, planned.id)),
        )
    })?;
    Ok((fetched, requires))
}

/// Imports the release `fetched` of `planned` into its clone, which is
/// created empty (and recorded in `created`) when it does not exist. A
/// tag of the clone that points elsewhere is never replaced.
fn import_release(
    tmp: &Path,
    planned: &Planned,
    fetched: &Fetched,
    created: &mut Created,
) -> Result<()> {
    let tag = &planned.release.tag;
    let commit = &planned.release.commit;
    let dir = &planned.dir;
    if fault(Fault::Raced).is_err() {
        // Tests only: another process makes the directory after the checks
        // before the fetch.
        let _ = fs::create_dir_all(dir);
    }
    if new_directory(dir)? {
        created.record(dir)?;
        init_clone(tmp, planned)?;
    } else {
        // The directory may have appeared since it was checked: it is
        // checked again right before anything is imported into it.
        existing_clone(tmp, planned)?;
    }
    let local_tag = || {
        git::clone_output(
            tmp,
            dir,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/tags/{tag}^{{commit}}"),
            ],
        )
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
    };
    match local_tag() {
        Some(found) if found != *commit => {
            return Err(local_tag_elsewhere(planned, &found));
        }
        Some(_) => return Ok(()),
        None => {}
    }
    import(tmp, dir, fetched.repo(), tag, commit).map_err(|why| -> anyhow::Error {
        let quoted = shell_quote(&shown(dir));
        ConfigError::new(format!(
            "release {tag} of vendor {}: {why} (index {} pins commit {commit}); nothing was written",
            planned.id, planned.index
        ))
        .with_code("vendor.index_mismatch")
        .with_hint(format!(
            "the release was fetched and is commit {commit}, but the clone did not take it as tag {tag}: check the clone's tag and configuration (`git -C {quoted} show -s refs/tags/{tag}`), then run the command again"
        ))
        .with_next(format!("git -C {quoted} show -s refs/tags/{tag}"))
        .into()
    })?;
    Ok(())
}

/// A hard `requires` entry of an index row that [`closure`] left to the
/// candidate lock: vendor `owner` of release `tag` of the planned vendor
/// `vendor` from index `index` requires the vendor with features `id`.
/// Names only, not the plan entry: one per requirement.
struct Deferred {
    vendor: String,
    index: String,
    tag: String,
    owner: String,
    id: String,
}

/// Each entry of `deferred` must be a hard `requires` of the vendor.toml
/// of its owner, and `id` a vendor, in `declared`: the vendor.toml files
/// that the candidate lock read at the commits it takes. The index row
/// chose the release with that requirement, and the candidate lock checks
/// only the requirements that the vendor.toml files declare.
fn deferred_met(
    deferred: &[Deferred],
    declared: &BTreeMap<String, Vec<crate::build::vendor_manifest::IndexedVendor>>,
) -> Result<()> {
    for entry in deferred {
        let required = declared
            .get(&entry.vendor)
            .into_iter()
            .flatten()
            .filter(|v| v.id() == entry.owner)
            .flat_map(|v| &v.manifest.requires)
            .any(|dep| matches!(dep, VendorDep::Hard(id) if *id == entry.id));
        let met = declared.values().flatten().any(|v| v.id() == entry.id);
        if required && met {
            continue;
        }
        let tag = &entry.tag;
        let index = &entry.index;
        let why = if required {
            "which no vendor of the project has at the commits that the candidate lock takes"
        } else {
            "but its vendor.toml does not require it at the commit that was fetched"
        };
        return Err(ConfigError::new(format!(
            "index {index} lists vendor {} of {}@{tag} as requiring vendor {}, {why}",
            entry.owner, entry.vendor, entry.id
        ))
        .with_code(if required {
            "vendor.dependency_invalid"
        } else {
            "vendor.index_mismatch"
        })
        .with_hint(format!(
            "the release cannot be added to this project as index {index} lists it; choose another release, or ask the maintainers of index {index}"
        ))
        .with_next(format!("lunar vendor info {index}/{}", entry.vendor))
        .into());
    }
    Ok(())
}

/// Each vendor of `plan` that was added for a hard `requires` of an index
/// row (rather than asked for) must be required, `features = false` and
/// not optional, by the `vendor.toml` files of a release of the plan
/// (`declared`, in plan order) at the commit that was fetched: the index
/// only chooses releases, it never adds a repository to the project on
/// its own word. `vendor.index_mismatch` otherwise.
fn added_as_declared(plan: &[Planned], declared: &[Vec<VendorDep>]) -> Result<()> {
    let hard = |dep: &VendorDep, id: &str| matches!(dep, VendorDep::Plugins(d) if !d.optional && d.id == id);
    for added in plan.iter().filter(|p| !p.requested) {
        if declared.iter().flatten().any(|dep| hard(dep, &added.id)) {
            continue;
        }
        let by = plan
            .iter()
            .find(|p| p.requires().iter().any(|(_, dep)| hard(dep, &added.id)));
        let (index, listing) = match by {
            Some(by) => (by.index.as_str(), format!("{}@{}", by.id, by.release.tag)),
            None => (
                added.index.as_str(),
                "a release of this command".to_string(),
            ),
        };
        return Err(ConfigError::new(format!(
            "index {index} lists {listing} as requiring vendor {} without features, but no vendor.toml of the release requires it at the commit that was fetched",
            added.id
        ))
        .with_code("vendor.index_mismatch")
        .with_hint(format!(
            "the index row does not match the release, and vendor {} is not added on the index's word: ask the maintainers of index {index}",
            added.id
        ))
        .with_next(match by {
            Some(by) => format!("lunar vendor info {}/{}", by.index, by.id),
            None => format!("lunar vendor info {}/{}", added.index, added.id),
        })
        .into());
    }
    Ok(())
}

/// Creates the directory `dir` of a new clone: its parents may exist, but
/// `dir` itself must not, so that a directory that another process made
/// meanwhile is never taken for one of this run. `false` when it exists.
fn new_directory(dir: &Path) -> Result<bool> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create the directory {}", parent.display()))?;
    }
    match fs::create_dir(dir) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => {
            Err(err).with_context(|| format!("cannot create the directory {}", dir.display()))
        }
    }
}

/// Makes the new, empty directory of `planned` an empty repository whose
/// origin is the vendor's URL. git runs without the repository variables
/// of lunar's environment and looks for no repository above the clone;
/// the clone must then be the top of its own repository, or nothing is
/// written to it. That check is a second line of defence that no test
/// reaches once the repository variables are removed.
fn init_clone(tmp: &Path, planned: &Planned) -> Result<()> {
    let dir = &planned.dir;
    git::clone_output(tmp, dir, &["init", "-q", "--template="])?;
    let top = git::clone_output(tmp, dir, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out).trim()));
    let own = fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_dir())
        && top.is_some_and(|top| same_dir(&top, dir));
    if !own {
        return Err(ConfigError::new(format!(
            "the new clone {} of vendor {} did not become a repository of its own",
            shown(dir),
            planned.id
        ))
        .with_code("vendor.directory_invalid")
        .with_hint("its `.git` is not a directory, or git finds the top of its repository elsewhere; this command created the directory: check it, remove it, then run the command again")
        .with_next(format!(
            "git -C {} rev-parse --show-toplevel",
            shell_quote(&shown(dir))
        ))
        .into());
    }
    git::clone_output(tmp, dir, &["remote", "add", "origin", &planned.url])?;
    Ok(())
}

/// `vendor.index_mismatch` for the clone of `planned`, whose tag of the
/// release is the commit `found` rather than the one the index pins. The
/// tag is never replaced; the way out is to check it and delete it by
/// hand, after which the same command imports the release, or to choose
/// another release.
fn local_tag_elsewhere(planned: &Planned, found: &str) -> anyhow::Error {
    let tag = &planned.release.tag;
    let dir = shell_quote(&shown(&planned.dir));
    let other = if planned.listed {
        format!("lunar vendor update {} --tag <tag>", planned.id)
    } else {
        format!("lunar vendor add {}@<tag>", planned.id)
    };
    ConfigError::new(format!(
        "the clone {} has a tag {tag} at commit {found}, but index {} pins release {tag} of {} to commit {}; the local tag is not replaced, and nothing was written",
        shown(&planned.dir),
        planned.index,
        planned.id,
        planned.release.commit
    ))
    .with_code("vendor.index_mismatch")
    .with_hint(format!(
        "check what the local tag is (`git -C {dir} show -s refs/tags/{tag}`); if it is not yours to keep, delete it with `git -C {dir} tag -d {tag}` and run the command again, which imports the release that the index checked; or choose another release with `{other}`"
    ))
    .with_next(format!("git -C {dir} show -s refs/tags/{tag}"))
    .with_next(format!("lunar vendor info {}/{}", planned.index, planned.id))
    .into()
}

/// Imports [`FETCHED`] of the temporary repository `repo` into the clone
/// `dir` as `refs/tags/<tag>`, which must then peel to `commit`: never
/// with `+`, so that a tag of the clone is not replaced, and checked in
/// the clone after the import, which is what counts. git reads no system
/// or global configuration, runs no hook and no automatic gc, and the
/// clone's configuration must not rewrite the path of `repo`. The error
/// says why in lunar's words.
pub(crate) fn import(
    tmp: &Path,
    dir: &Path,
    repo: &Path,
    tag: &str,
    commit: &str,
) -> Result<(), String> {
    import_checked(tmp, dir, repo, tag, commit).map_err(|failed| failed.why)
}

/// Why [`import`] failed, and whether it failed after the fetch.
#[derive(Debug)]
pub(crate) struct ImportFailed {
    pub(crate) why: String,
    /// The fetch took the tag, and the check that follows failed.
    pub(crate) tagged: bool,
}

/// [`import`], whose error also says whether the fetch took the tag.
pub(crate) fn import_checked(
    tmp: &Path,
    dir: &Path,
    repo: &Path,
    tag: &str,
    commit: &str,
) -> Result<(), ImportFailed> {
    let failed = |why: String| ImportFailed { why, tagged: false };
    let repo = repo.to_string_lossy().into_owned();
    let run = |args: &[&str]| {
        let mut full = vec!["-c", "core.hooksPath=/dev/null"];
        full.extend_from_slice(args);
        let mut command = git::clone_command(tmp, dir, &full);
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        git::output_of(command, &full)
    };
    let resolved = run(&["ls-remote", "--get-url", "--", &repo]);
    if resolved.map_or(true, |out| String::from_utf8_lossy(&out).trim() != repo) {
        return Err(failed(format!(
            "the configuration of the clone {} rewrites the path that it would be imported from",
            shown(dir)
        )));
    }
    let refspec = format!("{FETCHED}:refs/tags/{tag}");
    let imported = run(&[
        "fetch",
        "-q",
        "--no-tags",
        "--no-auto-gc",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--",
        &repo,
        &refspec,
    ]);
    if imported.is_err() {
        return Err(failed(format!(
            "it could not be imported into {} without replacing a tag there",
            shown(dir)
        )));
    }
    let found = git::clone_output(
        tmp,
        dir,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/tags/{tag}^{{commit}}"),
        ],
    )
    .ok()
    .map(|out| String::from_utf8_lossy(&out).trim().to_string());
    match found {
        Some(found) if found == commit => Ok(()),
        found => Err(ImportFailed {
            why: format!(
                "after the import, tag {tag} of the clone {} is {}",
                shown(dir),
                found.as_deref().unwrap_or("missing")
            ),
            tagged: true,
        }),
    }
}

/// `err` of a step before anything was written, which says where the
/// fetched objects and tags stay.
fn nothing_written(err: anyhow::Error, plan: &[Planned], created: &Created) -> anyhow::Error {
    let touched: Vec<String> = plan
        .iter()
        .filter(|p| p.dir.join(".git").exists())
        .map(|p| shown(&p.dir))
        .collect();
    if touched.is_empty() {
        return err.context(format!(
            "nothing was written; {PROJECT_FILE}, {LOCK_FILE} and {TRUST_FILE} are as they were"
        ));
    }
    let new = if created.is_empty() {
        String::new()
    } else {
        " (running the command again finds these clones and leaves their working trees alone)"
            .to_string()
    };
    err.context(format!(
        "nothing was written to {PROJECT_FILE}, {LOCK_FILE} or {TRUST_FILE}; the objects and tags fetched so far stay in {}{new}",
        touched.join(", ")
    ))
}

/// How to finish when lunar.lock was written and lunar.toml was not: the
/// hint, which ends with the change `manual` to make by hand, and the
/// commands of `next`: the checkouts of the clones of `plan` that this run
/// created (they hold the imported objects only) and that are still the
/// directories it created, then `lunar vendor show`. A created directory
/// that was replaced since is named as one to check, not as a new clone.
/// `lunar vendor lock` is not the check: it would also move every vendor
/// without a tag to the main of its clone.
fn toml_by_hand(manual: &str, plan: &[Planned], created: &Created) -> (String, Vec<String>) {
    let (new, replaced): (Vec<&Planned>, Vec<&Planned>) = plan
        .iter()
        .filter(|p| created.contains(&p.dir))
        .partition(|p| created.unchanged(&p.dir));
    let mut next: Vec<String> = new.into_iter().map(checkout_command).collect();
    let checkouts = if next.is_empty() {
        ""
    } else {
        ", check out the new clones with the commands of `next`"
    };
    let replaced = if replaced.is_empty() {
        String::new()
    } else {
        format!(
            " ({} that this run created {} replaced meanwhile: check what {} before you check anything out there)",
            replaced
                .iter()
                .map(|p| shown(&p.dir))
                .collect::<Vec<_>>()
                .join(", "),
            if replaced.len() == 1 { "was" } else { "were" },
            if replaced.len() == 1 {
                "it is"
            } else {
                "they are"
            }
        )
    };
    next.push("lunar vendor show".to_string());
    (
        format!(
            "write the change into {PROJECT_FILE} by hand{checkouts}{replaced}, then check the vendors with `lunar vendor show` (`lunar vendor lock` would also move the vendors without a tag to the main of their local clones):\n{manual}"
        ),
        next,
    )
}

/// The directories of new clones that this run created, each with the
/// identity (device and inode) that it had then.
#[derive(Debug, Default)]
pub(super) struct Created(Vec<(PathBuf, (u64, u64))>);

impl Created {
    /// Records the new clone directory and its identity.
    fn record(&mut self, dir: &Path) -> Result<()> {
        let identity = identity(dir).with_context(|| {
            format!(
                "the directory {} that was just created is not a directory",
                dir.display()
            )
        })?;
        self.0.push((dir.to_path_buf(), identity));
        Ok(())
    }

    pub(super) fn contains(&self, dir: &Path) -> bool {
        self.0.iter().any(|(created, _)| created == dir)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the created directory `dir` is still the one this run
    /// created: a directory, not a link, of the same device and inode.
    /// Nothing is checked out in, or offered as a new clone, a directory
    /// that is not.
    pub(super) fn unchanged(&self, dir: &Path) -> bool {
        if fault(Fault::Replaced).is_err() {
            // Tests only: another process puts another directory there.
            let _ = fs::rename(dir, dir.with_extension("replaced"));
            let _ = fs::create_dir(dir);
        }
        let recorded = self.0.iter().find(|(created, _)| created == dir);
        recorded.is_some_and(|(_, was)| identity(dir) == Some(*was))
    }

    /// Takes `dir` out: it is no longer a clone that this run created.
    pub(super) fn forget(&mut self, dir: &Path) {
        self.0.retain(|(created, _)| created != dir);
    }
}

/// The device and inode of the directory `dir` itself (a link is not
/// followed); `None` when it is not a directory.
fn identity(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = fs::symlink_metadata(dir).ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}

/// What a save leaves unwritten when lunar.lock was written but the
/// `features = true` that the trust gate confirmed was not added
/// ([`crate::config::trust::FeaturesNotWritten`]).
pub(crate) const FEATURES_UNWRITTEN: &str = "trust.toml (features = true)";

/// The hint and the commands that add the `features = true` that `err`
/// ([`crate::config::trust::FeaturesNotWritten`]) did not write.
pub(crate) fn features_to_add(err: &anyhow::Error) -> (String, Vec<String>) {
    let commands = err
        .downcast_ref::<crate::config::trust::FeaturesNotWritten>()
        .map(crate::config::trust::FeaturesNotWritten::commands)
        .unwrap_or_default();
    (
        "add features = true to trust.toml with the `lunar trust add` commands of `next`, which check the commits that lunar.lock locks on the main branch of their URL again; until then, lunar refuses to read those repositories".to_string(),
        commands,
    )
}

/// `vendor.incomplete` for `err`, a save that wrote lunar.lock (after
/// `written`) but not the `features = true` that the trust gate confirmed:
/// how to add it, then the commands `more` that the command left to run
/// (checkouts of existing clones, say).
pub(crate) fn features_incomplete(
    err: anyhow::Error,
    written: &[String],
    more: Vec<String>,
) -> anyhow::Error {
    let (mut hint, mut next) = features_to_add(&err);
    if !more.is_empty() {
        hint.push_str("; then run the other commands of `next`");
    }
    next.extend(more);
    incomplete(err, written, &[FEATURES_UNWRITTEN], hint, next)
}

/// `vendor.incomplete` for `err`, a failed write of lunar.toml after
/// `written`, whose `hint` and `next` say how to finish; with
/// `features_left`, the save before it did not add `features = true`
/// either, and the commands that add it come first.
pub(super) fn toml_incomplete(
    err: anyhow::Error,
    written: &[String],
    features_left: Option<&anyhow::Error>,
    hint: String,
    next: Vec<String>,
) -> anyhow::Error {
    let Some(left) = features_left else {
        return incomplete(err, written, &[PROJECT_FILE], hint, next);
    };
    let (features_hint, mut commands) = features_to_add(left);
    commands.extend(next);
    incomplete(
        err,
        written,
        &[PROJECT_FILE, FEATURES_UNWRITTEN],
        format!("{features_hint}; and {hint}"),
        commands,
    )
}

/// `vendor.incomplete`: `written` were written, `missing` were not, after
/// `err`; `hint` says how to finish.
pub(crate) fn incomplete(
    err: anyhow::Error,
    written: &[String],
    missing: &[&str],
    hint: String,
    next: Vec<String>,
) -> anyhow::Error {
    let mut details = ErrorDetails::new("vendor.incomplete")
        .exit_code(crate::infra::report::EXIT_FAILURE)
        .hint(hint.lines().next().unwrap_or_default().to_string());
    for command in next {
        details = details.next(command);
    }
    let what = if written.is_empty() {
        "nothing was written".to_string()
    } else {
        format!("{} written", written.join(" and "))
    };
    err.context(format!(
        "{what}; {} not written. {hint}",
        missing.join(" and ")
    ))
    .coded(details)
}

/// The change of lunar.toml that adds the entries of the plan, computed in
/// full before anything is fetched.
struct TomlChange {
    text: String,
    /// What to write by hand when lunar.toml is not written.
    manual: String,
}

impl TomlChange {
    /// The change that appends `entries` to the vendor list of `project`
    /// (or writes the list when lunar.toml has none).
    fn adding(path: &Path, read: &str, project: &Project, entries: &[VendorEntry]) -> Result<Self> {
        let items: Vec<String> = entries.iter().map(inline).collect();
        let table: toml::Table = read
            .parse()
            .with_context(|| format!("{PROJECT_FILE} does not parse"))?;
        let (edit, manual) = if table.contains_key("vendor") {
            (
                lunar_style::Edit::Append {
                    path: vec!["vendor".to_string()],
                    items: items.clone(),
                },
                format!(
                    "add to the vendor list of {PROJECT_FILE}:\n\n{}",
                    entries.iter().map(expanded).collect::<String>()
                ),
            )
        } else {
            (
                lunar_style::Edit::Set {
                    path: vec!["vendor".to_string()],
                    value: format!("[{}]", items.join(", ")),
                },
                format!(
                    "add the vendor list at the top of {PROJECT_FILE}, before its first [section]:\n\nvendor = [\n{}]\n",
                    entries.iter().map(expanded).collect::<String>()
                ),
            )
        };
        let mut expected = project.config.vendors.clone();
        expected.extend(entries.iter().cloned());
        Self::new(path, read, &[edit], manual, &expected, "lunar vendor add")
    }

    /// The change of `edits`, after which the vendor list of lunar.toml
    /// must be `expected` and lunar.toml valid; `manual` says what to
    /// write by hand when it is not written. A refused edit names the
    /// command of this run (`command` when none was recorded) to run
    /// again: nothing was fetched or written, so it starts from scratch.
    pub(super) fn new(
        path: &Path,
        read: &str,
        edits: &[lunar_style::Edit],
        manual: String,
        expected: &[VendorEntry],
        command: &str,
    ) -> Result<Self> {
        let options = crate::config::template_diff::style_options(path);
        let refused = |why: String| -> anyhow::Error {
            ConfigError::new(format!(
                "{PROJECT_FILE} cannot be edited in place ({why}); nothing was fetched or written. {manual}"
            ))
            .with_at(location(PROJECT_FILE, None, Some("vendor")))
            .with_code("config.edit_refused")
            .with_hint("move the comment out of the vendor entries (or make the change by hand as printed), then run the same command again")
            .with_next(crate::infra::error::invocation_or(|| command.to_string()))
            .into()
        };
        let text = fault(Fault::Edit)
            .and_then(|()| lunar_style::edit(read, edits, &options))
            .map_err(|err| refused(format!("{err:#}")))?;
        // What is written must read back as the expected vendors, and pass
        // validation. Defence in depth: only a bug of the style editor
        // fails the vendor list check, so no test reaches it.
        let config: crate::config::ProjectConfig = toml::from_str(&text)
            .map_err(|err| refused(format!("the edited file does not parse: {err}")))?;
        if config.vendors != expected {
            return Err(refused(
                "the edited file does not hold the expected vendor list".to_string(),
            ));
        }
        let mut problems = Vec::new();
        config.validate(&mut crate::config::Problems::new(
            &mut problems,
            PROJECT_FILE,
        ));
        if !problems.is_empty() {
            return Err(ConfigError::many(problems)
                .with_at(location(PROJECT_FILE, None, Some("vendor")))
                .with_hint("the changed vendor list does not make a valid lunar.toml; nothing was fetched or written")
                .into());
        }
        Ok(Self { text, manual })
    }

    /// Replaces lunar.toml at `path`, which must still hold `read`.
    fn write(&self, path: &Path, read: &str) -> Result<()> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let now = fs::read_to_string(path).unwrap_or_default();
        if !metadata.is_file() || now != read {
            return Err(ConfigError::new(format!(
                "{PROJECT_FILE} changed while the command ran (or is not a regular file); it was not written"
            ))
            .with_at(location(PROJECT_FILE, None, None))
            .with_code("config.edit_refused")
            .with_exit_code(crate::infra::report::EXIT_FAILURE)
            .into());
        }
        let (staging, mut file) = staging_file(path)?;
        let written = std::io::Write::write_all(&mut file, self.text.as_bytes())
            .with_context(|| format!("cannot write {}", staging.display()))
            .and_then(|()| {
                fs::set_permissions(&staging, metadata.permissions())
                    .with_context(|| format!("cannot set the permissions of {}", staging.display()))
            })
            .and_then(|()| {
                drop(file);
                fs::rename(&staging, path)
                    .with_context(|| format!("cannot replace {}", path.display()))
            });
        if written.is_err() {
            let _ = fs::remove_file(&staging);
        }
        written
    }
}

/// A new staging file next to `path` for this writer alone: its name holds
/// the process ID and a counter, and it is created with `create_new`, so
/// that two writers never share one and the write never follows a link.
fn staging_file(path: &Path) -> Result<(PathBuf, fs::File)> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut tries = 0;
    loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staging = path.with_file_name(format!("{name}.new.{}.{n}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
        {
            Ok(file) => return Ok((staging, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && tries < 100 => {
                tries += 1;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("cannot create {}", staging.display()));
            }
        }
    }
}

fn quoted(text: &str) -> String {
    toml::Value::String(text.to_string()).to_string()
}

/// A vendor entry as a one-line inline table.
fn inline(entry: &VendorEntry) -> String {
    let mut out = format!(
        "{{ id = {}, local = {}",
        quoted(&entry.id),
        quoted(&entry.local)
    );
    if let Some(tag) = &entry.tag {
        out.push_str(&format!(", tag = {}", quoted(tag)));
    }
    out.push_str(&format!(", url = {} }}", quoted(&entry.url)));
    out
}

/// A vendor entry as an item of the vendor list, laid out as the style
/// writes it.
fn expanded(entry: &VendorEntry) -> String {
    let mut out = format!(
        "  {{\n    id = {},\n    local = {},\n",
        quoted(&entry.id),
        quoted(&entry.local)
    );
    if let Some(tag) = &entry.tag {
        out.push_str(&format!("    tag = {},\n", quoted(tag)));
    }
    out.push_str(&format!("    url = {},\n  }},\n", quoted(&entry.url)));
    out
}

/// A step that tests make fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The edit of lunar.toml, as if it would drop a comment (adding
    /// entries to the vendor list never does).
    Edit,
    /// After the trust gate, before lunar.lock is written.
    BeforeLock,
    /// Before lunar.toml is written.
    BeforeToml,
    /// At the checkout of a new clone.
    Checkout,
    /// Not a failure: the directory of a new clone appears after the
    /// checks before the fetch, as if another process made it.
    Raced,
    /// Not a failure: the directory of a new clone that this run created
    /// is replaced by another one before it is checked out.
    Replaced,
}

#[cfg(not(test))]
fn fault(_at: Fault) -> Result<()> {
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::RefCell<Vec<Fault>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn fault(at: Fault) -> Result<()> {
    if FAULT.with_borrow(|faults| faults.contains(&at)) {
        anyhow::bail!("injected failure at {at:?}");
    }
    Ok(())
}

/// Runs `f` with the step `at` failing.
#[cfg(test)]
pub(crate) fn with_fault<T>(at: Fault, f: impl FnOnce() -> T) -> T {
    with_faults(&[at], f)
}

/// Runs `f` with each step of `at` failing.
#[cfg(test)]
pub(crate) fn with_faults<T>(at: &[Fault], f: impl FnOnce() -> T) -> T {
    FAULT.set(at.to_vec());
    let out = f();
    FAULT.set(Vec::new());
    out
}

#[path = "vendor_update.rs"]
mod update;
pub use update::{
    REMOVE_SCHEMA_VERSION, RemoveReport, SkippedVendor, UPDATE_SCHEMA_VERSION, UpdateOptions,
    UpdateReport, UpdatedVendor, remove, update,
};

#[cfg(test)]
#[path = "vendor_change_tests.rs"]
mod tests;
