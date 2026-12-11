// SPDX-License-Identifier: Apache-2.0
//! What the indexes offer to a project: each index that it reads, from the
//! cache ([`super::cache`]), and the vendors they list, one per
//! repository.
//!
//! A project reads the official index (`lunar`) first, then the `index`
//! entries of lunar.toml in their order; outside a project only the
//! official one. When several indexes list one URL, the first of them
//! gives its releases; the others only confirm them: a tag that two
//! indexes pin to two commits is not used (`index.conflict`), and a
//! release that any of them yanks is yanked. Nothing here decides what a
//! project trusts: `lunar vendor lock` reads the locked commit itself.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::build::problem::Problem;
use crate::build::vendor_manifest::needs_newer_lunar;
use crate::config::trust;
use crate::config::{IndexEntry, VendorEntry};
use crate::infra::error::ConfigError;
use crate::infra::progress::{self, Verb};
use crate::infra::report::{EXIT_CONFIG, EXIT_FAILURE, EXIT_OK};

use super::cache::{Cache, Cached};
use super::check;
use super::format::{Derived, DerivedRelease, Entry, IndexFile, normalized_url};
use super::{OFFICIAL_INDEX, OFFICIAL_NAME, Remotes};

/// One index that a command reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub name: String,
    pub url: String,
}

/// The indexes of a project with the `index` entries `indexes`: the
/// official one first. Outside a project, pass none.
pub fn sources(indexes: &[IndexEntry]) -> Vec<Source> {
    let official = Source {
        name: OFFICIAL_NAME.to_string(),
        url: OFFICIAL_INDEX.to_string(),
    };
    std::iter::once(official)
        .chain(indexes.iter().map(|index| Source {
            name: index.name.clone(),
            url: index.url.clone(),
        }))
        .collect()
}

/// Whether a command fetches the indexes before it reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Fetch each index, and read the cache where the fetch fails.
    Update,
    /// Read the cache only (`--offline`).
    Offline,
}

/// How an index was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Fetched by this command.
    Updated,
    /// Read from the cache: with `--offline`, or because the fetch failed
    /// (`reason`).
    Cached,
    /// Neither fetched nor in the cache (`reason`).
    Unavailable,
    /// Read, but its `index.toml` does not load (`reason`).
    Invalid,
}

/// One index as a command read it.
#[derive(Debug, Clone, Serialize)]
pub struct IndexState {
    pub name: String,
    pub url: String,
    pub state: State,
    /// The commit read; `None` when nothing was.
    pub commit: Option<String>,
    /// When the cache was fetched, UTC.
    pub fetched: Option<String>,
    /// The entries read; entries that break a rule are skipped.
    pub entries: usize,
    /// Why the index was not fetched or not read.
    pub reason: Option<String>,
    /// What is wrong with the files of the index: each skips its entry.
    pub problems: Vec<Problem>,
    /// Whether this command tried to fetch the index and could not.
    #[serde(skip)]
    pub fetch_failed: bool,
}

impl IndexState {
    /// Whether the index was read.
    pub fn is_read(&self) -> bool {
        matches!(self.state, State::Updated | State::Cached)
    }
}

/// Where an index lists a vendor: `<index>/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listing {
    pub index: String,
    pub id: String,
}

impl std::fmt::Display for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.index, self.id)
    }
}

/// An index that yanks a release, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Yank {
    pub index: String,
    pub reason: String,
}

/// Another index that pins a release's tag to another commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conflict {
    pub index: String,
    pub commit: String,
}

/// One release of a vendor.
#[derive(Debug, Clone, Serialize)]
pub struct Release {
    pub tag: String,
    pub commit: String,
    pub yanked: Option<Yank>,
    pub conflict: Option<Conflict>,
    /// The lunar it needs when that is newer than this lunar.
    pub needs: Option<String>,
    /// What the release declares, as the index derived it.
    #[serde(skip)]
    pub row: DerivedRelease,
}

impl Release {
    /// Whether a project may choose it without naming it: not yanked, not
    /// in conflict, and readable by this lunar.
    pub fn is_available(&self) -> bool {
        self.yanked.is_none() && self.conflict.is_none() && self.needs.is_none()
    }
}

/// One repository as the indexes list it.
#[derive(Debug, Clone, Serialize)]
pub struct Vendor {
    /// The first index that lists it, which gives its releases.
    pub index: String,
    pub id: String,
    pub url: String,
    pub owners: Vec<String>,
    /// The other indexes that list the URL.
    pub also: Vec<Listing>,
    /// Oldest first.
    pub releases: Vec<Release>,
}

impl Vendor {
    fn new(index: &str, entry: Entry, derived: Derived) -> Self {
        let releases = entry
            .releases
            .into_iter()
            .zip(derived.releases)
            .map(|(release, row)| Release {
                tag: release.tag,
                commit: row.commit.clone(),
                yanked: release.yanked.map(|reason| Yank {
                    index: index.to_string(),
                    reason,
                }),
                conflict: None,
                needs: row.lunar.clone().filter(|v| needs_newer_lunar(v)),
                row,
            })
            .collect();
        Self {
            index: index.to_string(),
            id: entry.id,
            url: entry.url,
            owners: entry.owners,
            also: Vec::new(),
            releases,
        }
    }

    /// Adds the listing of the same URL by a later index: it confirms or
    /// contradicts the releases, and may yank them.
    fn confirm(&mut self, index: &str, entry: Entry, derived: Derived) {
        self.also.push(Listing {
            index: index.to_string(),
            id: entry.id,
        });
        for (release, row) in entry.releases.into_iter().zip(derived.releases) {
            let Some(mine) = self.releases.iter_mut().find(|r| r.tag == release.tag) else {
                continue;
            };
            if mine.commit != row.commit && mine.conflict.is_none() {
                mine.conflict = Some(Conflict {
                    index: index.to_string(),
                    commit: row.commit,
                });
            }
            if let Some(reason) = release.yanked
                && mine.yanked.is_none()
            {
                mine.yanked = Some(Yank {
                    index: index.to_string(),
                    reason,
                });
            }
        }
    }

    /// `<index>/<id>` of the index that gives its releases.
    pub fn listing(&self) -> Listing {
        Listing {
            index: self.index.clone(),
            id: self.id.clone(),
        }
    }

    /// Every index that lists it, the first one first.
    pub fn listings(&self) -> impl Iterator<Item = Listing> + '_ {
        std::iter::once(self.listing()).chain(self.also.iter().cloned())
    }

    /// The latest release that a project may choose without naming it.
    pub fn latest(&self) -> Option<&Release> {
        self.releases.iter().rev().find(|r| r.is_available())
    }

    /// The release that describes the vendor: the latest available one, or
    /// the latest one when none is.
    pub fn shown(&self) -> Option<&Release> {
        self.latest().or_else(|| self.releases.last())
    }

    /// A release after the latest available one that only a newer lunar
    /// reads.
    pub fn newer(&self) -> Option<&Release> {
        let after = self
            .latest()
            .and_then(|latest| self.releases.iter().position(|r| r.tag == latest.tag))
            .map_or(0, |i| i + 1);
        self.releases[after..]
            .iter()
            .rev()
            .find(|r| r.needs.is_some() && r.yanked.is_none() && r.conflict.is_none())
    }

    /// The release `tag`, or the latest available one without a tag.
    /// `index.conflict` when the indexes pin the tag to two commits.
    pub fn pick(&self, tag: Option<&str>) -> Result<&Release> {
        let Some(tag) = tag else {
            return self.latest().ok_or_else(|| {
                let why = match self.releases.last() {
                    Some(last) if last.needs.is_some() => format!(
                        "; its releases need a newer lunar (lunar {})",
                        last.needs.as_deref().unwrap_or_default()
                    ),
                    _ => String::new(),
                };
                ConfigError::new(format!(
                    "{} has no release that this lunar can use{why}",
                    self.listing()
                ))
                .with_code("index.not_found")
                .with_hint("name a release with @<tag>, or update lunar")
                .with_next(format!("lunar vendor info {}", self.listing()))
                .into()
            });
        };
        let release = self.releases.iter().find(|r| r.tag == tag).ok_or_else(|| {
            ConfigError::new(format!("{} has no release {tag}", self.listing()))
                .with_code("index.not_found")
                .with_hint("name one of the releases that `lunar vendor info` lists")
                .with_next(format!("lunar vendor info {}", self.listing()))
        })?;
        if let Some(conflict) = &release.conflict {
            return Err(ConfigError::new(format!(
                "index {} pins release {tag} of {} to commit {}, and index {} to commit {}; neither is used",
                self.index,
                self.listing(),
                release.commit,
                conflict.index,
                conflict.commit
            ))
            .with_code("index.conflict")
            .with_hint("the indexes disagree on what the tag is: ask their maintainers, or choose another release")
            .with_next(format!("lunar vendor info {}", self.listing()))
            .into());
        }
        Ok(release)
    }

    /// Whether every word (any case) is part of its ID, name, description,
    /// or the name or a command of one of its plugins.
    pub fn matches(&self, words: &[String]) -> bool {
        let mut fields: Vec<String> = self.listings().map(|l| l.id).collect();
        if let Some(row) = self.shown().map(|r| &r.row) {
            fields.push(row.name.clone());
            fields.extend(row.description.clone());
            for plugin in &row.plugins {
                fields.push(plugin.name.clone());
                fields.extend(plugin.commands.iter().cloned());
            }
        }
        matches_all(words, &fields)
    }

    /// The vendor entry of lunar.toml for it: the one of the same URL,
    /// whatever its ID.
    pub fn listed<'a>(&self, vendors: &'a [VendorEntry]) -> Option<&'a VendorEntry> {
        let url = url_key(&self.url)?;
        vendors
            .iter()
            .find(|v| url_key(&v.url).as_deref() == Some(url.as_str()))
    }

    /// The vendor entry of lunar.toml that has its ID for another
    /// repository: the ID is taken, and `lunar vendor add` refuses it.
    pub fn id_taken<'a>(&self, vendors: &'a [VendorEntry]) -> Option<&'a VendorEntry> {
        if self.listed(vendors).is_some() {
            return None;
        }
        vendors.iter().find(|v| v.id == self.id)
    }
}

/// Whether every word (any case) is part of one of `fields`.
pub fn matches_all(words: &[String], fields: &[String]) -> bool {
    let fields: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    words.iter().all(|word| {
        let word = word.to_lowercase();
        fields.iter().any(|field| field.contains(&word))
    })
}

/// A URL as the indexes compare it: normalized, in lower case (a host such
/// as GitHub ignores the case of a path).
fn url_key(url: &str) -> Option<String> {
    trust::normalize(url).ok().map(|u| u.to_ascii_lowercase())
}

/// What the indexes of a command offer.
#[derive(Debug, Clone, Serialize)]
pub struct Catalog {
    pub indexes: Vec<IndexState>,
    pub vendors: Vec<Vendor>,
}

/// Reads `sources` from `cache` (fetching them first with
/// [`Mode::Update`]); an index that cannot be read says why in its state.
/// The error is a cache that lunar cannot use.
pub fn load(sources: &[Source], cache: &Cache, mode: Mode, tmp: &Path) -> Result<Catalog> {
    load_with(sources, cache, mode, tmp, &Remotes::default())
}

pub(crate) fn load_with(
    sources: &[Source],
    cache: &Cache,
    mode: Mode,
    tmp: &Path,
    remotes: &Remotes,
) -> Result<Catalog> {
    let mut indexes = Vec::new();
    let mut vendors: Vec<Vendor> = Vec::new();
    let mut by_url: BTreeMap<String, usize> = BTreeMap::new();
    for source in sources {
        let mut fetch_failed = false;
        let (cached, state, reason) = match mode {
            Mode::Update => {
                progress::status(Verb::Fetching, &format!("index {}", source.name));
                match cache.update_with(&source.url, tmp, remotes)? {
                    Ok(cached) => (Some(cached), State::Updated, None),
                    Err(reason) => {
                        fetch_failed = true;
                        match cache.cached(&source.url, tmp)? {
                            Some(cached) => (Some(cached), State::Cached, Some(reason)),
                            None => (None, State::Unavailable, Some(reason)),
                        }
                    }
                }
            }
            Mode::Offline => match cache.cached(&source.url, tmp)? {
                Some(cached) => (Some(cached), State::Cached, None),
                None => (
                    None,
                    State::Unavailable,
                    Some("it is not in the cache; run `lunar index update`".to_string()),
                ),
            },
        };
        let mut index = IndexState {
            name: source.name.clone(),
            url: source.url.clone(),
            state,
            commit: cached.as_ref().map(|c| c.commit.clone()),
            fetched: cached.as_ref().and_then(|c| c.fetched.clone()),
            entries: 0,
            reason,
            problems: Vec::new(),
            fetch_failed,
        };
        if let Some(cached) = &cached {
            match read(cache, cached, tmp) {
                Ok((entries, problems)) => {
                    index.entries = entries.len();
                    index.problems = problems;
                    for (entry, derived) in entries.into_values() {
                        let Some(key) = url_key(&entry.url) else {
                            continue;
                        };
                        match by_url.get(&key) {
                            Some(&at) => vendors[at].confirm(&source.name, entry, derived),
                            None => {
                                by_url.insert(key, vendors.len());
                                vendors.push(Vendor::new(&source.name, entry, derived));
                            }
                        }
                    }
                }
                Err(reason) => {
                    index.state = State::Invalid;
                    index.reason = Some(match index.reason.take() {
                        // The fetch failed, and the cache that was left
                        // does not load either.
                        Some(fetch) => format!("{fetch}; its cache is not read: {reason}"),
                        None => reason,
                    });
                }
            }
        }
        indexes.push(index);
    }
    Ok(Catalog { indexes, vendors })
}

/// The entries of the cached index that pass the rules of the index
/// format, with the problems of the rest. The error is an index whose
/// `index.toml` this lunar does not read.
#[expect(clippy::type_complexity, reason = "the entries by ID and the problems")]
fn read(
    cache: &Cache,
    cached: &Cached,
    tmp: &Path,
) -> Result<(BTreeMap<String, (Entry, Derived)>, Vec<Problem>), String> {
    let snapshot = cache
        .snapshot(cached, tmp)
        .map_err(|_| "the cached index could not be read; run `lunar index update`".to_string())?;
    let Some(file) = &snapshot.index else {
        let unread: Vec<&str> = snapshot
            .problems
            .iter()
            .filter(|p| p.file == super::INDEX_FILE)
            .map(|p| p.message.as_str())
            .collect();
        return Err(if unread.is_empty() {
            "it has no index.toml".to_string()
        } else {
            format!("index.toml: {}", unread.join("; "))
        });
    };
    let policy = IndexFile::parse(&file.text)
        .map_err(|messages| format!("index.toml: {}", messages.join("; ")))?;
    let mut problems = snapshot.problems.clone();
    let mut entries = BTreeMap::new();
    for (id, loaded) in check::load(&snapshot, Some(&policy), &mut problems) {
        let (Some(entry), Some(derived), true) = (loaded.entry, loaded.derived, loaded.fetchable)
        else {
            continue;
        };
        let agree = derived.id == id
            && entry.releases.len() == derived.releases.len()
            && entry
                .releases
                .iter()
                .zip(&derived.releases)
                .all(|(release, row)| release.tag == row.tag);
        if agree && normalized_url(&entry.url).is_ok() {
            entries.insert(id, (entry, derived));
        }
    }
    Ok((entries, problems))
}

impl Catalog {
    /// The exit code of `lunar index update`: 4 when an index was fetched
    /// and does not load, else 1 when one could not be fetched, else 0.
    pub fn update_exit_code(&self) -> u8 {
        if self
            .indexes
            .iter()
            .any(|i| i.state == State::Invalid && !i.fetch_failed)
        {
            EXIT_CONFIG
        } else if self.indexes.iter().any(|i| i.state != State::Updated) {
            EXIT_FAILURE
        } else {
            EXIT_OK
        }
    }

    /// Whether any index was read.
    pub fn is_read(&self) -> bool {
        self.indexes.iter().any(IndexState::is_read)
    }

    /// `index.unavailable` unless an index was read.
    pub fn require_read(&self) -> Result<()> {
        if self.is_read() {
            return Ok(());
        }
        let why: Vec<String> = self
            .indexes
            .iter()
            .map(|i| {
                format!(
                    "index {}: {}",
                    i.name,
                    i.reason.as_deref().unwrap_or("not read")
                )
            })
            .collect();
        Err(ConfigError::many(why)
            .with_code("index.unavailable")
            .with_exit_code(1)
            .with_hint(
                "fetch the indexes first (this needs the network), then run the command again",
            )
            .with_next("lunar index update")
            .into())
    }

    /// The vendor of the repository `url`: the indexes compare URLs
    /// normalized and in lower case.
    pub fn by_url(&self, url: &str) -> Option<&Vendor> {
        let key = url_key(url)?;
        self.vendors
            .iter()
            .find(|v| url_key(&v.url).as_deref() == Some(key.as_str()))
    }

    /// The vendors whose ID, name, description, plugins or commands hold
    /// every word; every vendor without words.
    pub fn search(&self, words: &[String]) -> Vec<&Vendor> {
        self.vendors.iter().filter(|v| v.matches(words)).collect()
    }

    /// The vendor `query`, `<index>/<id>` or `<id>`: `index.ambiguous` when
    /// an ID without an index names vendors of two repositories,
    /// `index.not_found` when it names none, `index.unavailable` when the
    /// index it names was not read.
    pub fn find(&self, query: &str) -> Result<&Vendor> {
        if let Some((name, id)) = query.split_once('/') {
            let Some(index) = self.indexes.iter().find(|i| i.name == name) else {
                let names: Vec<&str> = self.indexes.iter().map(|i| i.name.as_str()).collect();
                return Err(ConfigError::new(format!(
                    "{query}: there is no index {name}; the indexes are {}",
                    names.join(", ")
                ))
                .with_code("index.not_found")
                .with_hint("name an index that `lunar index list` lists, or leave the index out")
                .with_next("lunar index list")
                .into());
            };
            if !index.is_read() {
                return Err(ConfigError::new(format!(
                    "index {name} was not read: {}",
                    index.reason.as_deref().unwrap_or("it is not in the cache")
                ))
                .with_code("index.unavailable")
                .with_exit_code(1)
                .with_hint("fetch the index first (this needs the network)")
                .with_next("lunar index update")
                .into());
            }
            return self
                .vendors
                .iter()
                .find(|v| v.listings().any(|l| l.index == name && l.id == id))
                .ok_or_else(|| self.not_found(query, id));
        }
        let found: Vec<&Vendor> = self
            .vendors
            .iter()
            .filter(|v| v.listings().any(|l| l.id == query))
            .collect();
        match found[..] {
            [] => Err(self.not_found(query, query)),
            [vendor] => Ok(vendor),
            _ => {
                let candidates: Vec<String> = found
                    .iter()
                    .flat_map(|v| v.listings())
                    .filter(|l| l.id == query)
                    .map(|l| l.to_string())
                    .collect();
                let mut err = ConfigError::new(format!(
                    "{query} names vendors of {} repositories: {}",
                    found.len(),
                    candidates.join(", ")
                ))
                .with_code("index.ambiguous")
                .with_hint("name the index too: <index>/<id>");
                for candidate in &candidates {
                    err = err.with_next(format!("lunar vendor info {candidate}"));
                }
                Err(err.into())
            }
        }
    }

    fn not_found(&self, query: &str, id: &str) -> anyhow::Error {
        let unread: Vec<&str> = self
            .indexes
            .iter()
            .filter(|i| !i.is_read())
            .map(|i| i.name.as_str())
            .collect();
        let note = if unread.is_empty() {
            String::new()
        } else {
            format!(" (not read: {})", unread.join(", "))
        };
        ConfigError::new(format!("no index lists {query}{note}"))
            .with_code("index.not_found")
            .with_hint("search the indexes for the vendor's ID")
            .with_next(format!("lunar vendor search {id}"))
            .into()
    }
}
