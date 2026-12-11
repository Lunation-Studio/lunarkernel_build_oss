// SPDX-License-Identifier: Apache-2.0
//! Device data repositories (`devices` in lunar.toml, docs/en/spec/devices.md):
//! git repositories with the metadata of stock module sets. Each holds a
//! `devices.toml` at its root and, for each module set, the `meta.toml` and
//! `release.toml` of `<gki|ogki>/<module set>/`; the module set archives are
//! release assets. `lunar devices lock` locks each repository by commit in
//! lunar.lock; `lunar devices fetch` fetches that commit into a bare
//! repository in `LUNAR_HOME/cache/devices/` (metadata only) and downloads and
//! imports the module sets that are missing or differ. Builds only read the
//! locked commit of a fetched repository: they never download.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::lock::{FROM_PROJECT, Lock, LockedDevices};
use crate::config::{DeviceData, Project, trust};
use crate::device::modarchive;
use crate::device::moduleset::{self, META_FILE, ModuleSetMeta, QemuSkip};
use crate::device::verify::{LoadedSet, PARTITIONS};
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::Home;
use crate::infra::remote::{Fetcher, GitRef};
use crate::source::content;

pub const CACHE_DIR: &str = "cache/devices";
/// The file at the root of a device data repository.
pub const MANIFEST_FILE: &str = "devices.toml";
/// The release asset of a module set, next to its `meta.toml`.
pub const RELEASE_FILE: &str = "release.toml";
pub const SCHEMA: u32 = 1;
/// The directories of a data repository that hold module sets.
pub const FLAVORS: [&str; 2] = ["gki", "ogki"];

/// The directory of the bare repository of `normalized` (a URL in the
/// form [`trust::normalize`] returns), relative to LUNAR_HOME: every
/// character other than a letter, digit, '.', '_' or '-' becomes '_'
/// (`cache/devices/github.com_Org_data`).
pub fn cache_relative(normalized: &str) -> PathBuf {
    Path::new(CACHE_DIR).join(slug(normalized))
}

pub fn slug(normalized: &str) -> String {
    normalized
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect()
}

/// Who may see a data repository; decides how its release assets are
/// downloaded from GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    /// Downloaded with `gh api`, which reads the token of `gh` (`GH_TOKEN`).
    Private,
    /// Downloaded over HTTPS without credentials.
    Public,
}

/// `devices.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub name: String,
    pub visibility: Visibility,
}

/// `release.toml`: where the archive of a module set is and what it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// The release tag of the data repository that has the asset.
    pub tag: String,
    /// The asset's file name, the archive `lunar modules pack` wrote.
    pub file: String,
    pub sha256: String,
    pub size: u64,
    /// An https URL of the archive, in place of the release asset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The module set; must be the directory name when written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_set: Option<String>,
    /// The lunar that packed the archive; informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packed_with: Option<String>,
}

/// One module set of a data repository.
#[derive(Debug, Clone)]
pub struct DataSet {
    pub name: String,
    /// `gki` or `ogki`, the directory it is in.
    pub flavor: String,
    pub meta: ModuleSetMeta,
    pub release: Release,
}

impl DataSet {
    /// `<flavor>/<name>/meta.toml`, the file to edit in the data repository.
    pub fn meta_path(&self) -> String {
        format!("{}/{}/{META_FILE}", self.flavor, self.name)
    }
}

/// A data repository read at its locked commit.
#[derive(Debug, Clone)]
pub struct DataRepo {
    /// The URL as lunar.toml writes it.
    pub url: String,
    pub normalized: String,
    pub commit: String,
    pub manifest: Manifest,
    pub sets: Vec<DataSet>,
}

/// What lunar knows of one entry of `devices`.
#[derive(Debug, Clone)]
pub enum RepoState {
    /// lunar.lock has no commit for its URL and ref; the reason says so.
    NotLocked(String),
    /// The locked commit is not in `LUNAR_HOME/cache/devices/`.
    NotFetched {
        commit: String,
    },
    Loaded(DataRepo),
}

/// Every entry of `devices`, in lunar.toml order, with its state.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub repos: Vec<(DeviceData, RepoState)>,
}

fn invalid(problems: Vec<String>, at: impl Into<String>) -> ConfigError {
    ConfigError::many(problems)
        .with_at(at)
        .with_code("devices.invalid")
        .with_hint(
            "fix the device data repository and lock the fixed commit with `lunar devices lock`",
        )
        .with_next("lunar devices show")
}

/// The locked commit of `data`: lunar.lock must lock its URL (compared
/// normalized) and ref.
pub fn locked_commit(lock: &Lock, data: &DeviceData) -> Result<String, String> {
    let normalized = trust::normalize(&data.url).unwrap_or_else(|_| data.url.clone());
    match lock.devices_entry(&data.url) {
        Some(entry) if entry.reference == data.reference => Ok(entry.commit.clone()),
        Some(entry) => Err(format!(
            "device data repository {normalized}: lunar.lock locks ref {} but lunar.toml says {}; run `lunar devices lock`",
            entry.reference, data.reference
        )),
        None => Err(format!(
            "device data repository {normalized} is not locked; run `lunar devices lock`"
        )),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LockedReport {
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    pub previous_commit: Option<String>,
}

/// Resolves the ref of every entry of `devices` and replaces the `devices`
/// table of `lock` with them, so that a repository removed from lunar.toml
/// leaves the lock too.
pub fn lock(
    lock: &mut Lock,
    devices: &[DeviceData],
    fetcher: &dyn Fetcher,
) -> Result<Vec<LockedReport>> {
    let mut reports = Vec::new();
    let mut entries = Vec::new();
    for data in devices {
        crate::infra::progress::detail(&format!("from {}", data.url));
        let commit = crate::infra::progress::step(
            crate::infra::progress::Verb::Fetching,
            &format!("device data {}", data.reference),
            |_| {
                fetcher
                    .resolve_ref(&data.url, &GitRef::from_revision(&data.reference))
                    .map_err(|err| anyhow!(err))
                    .with_context(|| format!("cannot resolve {} of {}", data.reference, data.url))
            },
        )?;
        let previous_commit = lock.devices_entry(&data.url).map(|e| e.commit.clone());
        entries.push(LockedDevices {
            url: data.url.clone(),
            reference: data.reference.clone(),
            commit: commit.clone(),
            from: FROM_PROJECT.to_string(),
        });
        reports.push(LockedReport {
            url: data.url.clone(),
            reference: data.reference.clone(),
            commit,
            previous_commit,
        });
    }
    lock.set_devices(entries);
    Ok(reports)
}

fn bare_path(home: &Home, data: &DeviceData) -> Result<(PathBuf, PathBuf)> {
    let normalized = trust::normalize(&data.url).map_err(|reason| {
        ConfigError::new(format!("devices: url {:?} {reason}", data.url))
            .with_code("config.invalid")
    })?;
    let relative = cache_relative(&normalized);
    let path = home.join(&relative)?;
    Ok((relative, path))
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedRepo {
    pub url: String,
    pub commit: String,
    /// Whether the commit was fetched now (`false`: it was there already).
    pub network: bool,
    pub path: String,
    /// Why the commit could not be fetched; the other repositories go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Fetches the locked commit of every entry of `devices`. An entry that
/// lunar.lock does not lock is an error before anything is fetched; a
/// fetch that fails is recorded in `error` and the others go on.
pub fn fetch_repos(home: &Home, lock: &Lock, devices: &[DeviceData]) -> Result<Vec<FetchedRepo>> {
    for data in devices {
        locked_commit(lock, data).map_err(|reason| {
            ConfigError::new(reason)
                .with_at(format!("lunar.toml: devices {}", data.url))
                .with_code("devices.not_locked")
                .with_hint("lock the device data repositories of lunar.toml")
                .with_next("lunar devices lock")
        })?;
    }
    let mut fetched = Vec::new();
    for data in devices {
        match ensure(home, lock, data) {
            Ok(repo) => fetched.push(repo),
            Err(err) => {
                let (_, path) = bare_path(home, data)?;
                fetched.push(FetchedRepo {
                    url: data.url.clone(),
                    commit: locked_commit(lock, data).unwrap_or_default(),
                    network: true,
                    path: path.display().to_string(),
                    error: Some(format!("{err:#}")),
                });
            }
        }
    }
    Ok(fetched)
}

/// Fetches the locked commit of `data` if its bare repository lacks it.
pub fn ensure(home: &Home, lock: &Lock, data: &DeviceData) -> Result<FetchedRepo> {
    let commit = locked_commit(lock, data).map_err(|reason| {
        ConfigError::new(reason)
            .with_code("devices.not_locked")
            .with_hint("lock the device data repositories of lunar.toml")
            .with_next("lunar devices lock")
    })?;
    let tmp = home.tmp_dir()?;
    let (relative, bare) = bare_path(home, data)?;
    let done = |network| FetchedRepo {
        url: data.url.clone(),
        commit: commit.clone(),
        network,
        path: bare.display().to_string(),
        error: None,
    };
    if crate::build::external::has_commit(&tmp, &bare, &commit) {
        return Ok(done(false));
    }
    if !bare.join("HEAD").is_file() {
        home.create_dir_all(&relative)?;
        git::run_in(&tmp, &bare, &["init", "-q", "--bare"])?;
    }
    crate::infra::progress::detail(&format!("from {}", data.url));
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("device data {commit} ({})", data.reference),
        |_| {
            let by_commit = git::run_in(
                &tmp,
                &bare,
                &[
                    "fetch",
                    "-q",
                    "--depth=1",
                    "--no-tags",
                    &data.url,
                    &format!("{commit}:refs/lunar/{commit}"),
                ],
            );
            if by_commit.is_err() {
                // Servers that do not serve unadvertised commits: fetch the ref.
                let spec = GitRef::from_revision(&data.reference).spec();
                git::run_in(
                    &tmp,
                    &bare,
                    &[
                        "fetch",
                        "-q",
                        "--depth=1",
                        "--no-tags",
                        &data.url,
                        &format!("+{spec}:refs/lunar/fetched"),
                    ],
                )
                .with_context(|| format!("cannot fetch {}", data.url))?;
                if crate::build::external::has_commit(&tmp, &bare, &commit) {
                    git::run_in(
                        &tmp,
                        &bare,
                        &["update-ref", &format!("refs/lunar/{commit}"), &commit],
                    )?;
                }
            }
            if !crate::build::external::has_commit(&tmp, &bare, &commit) {
                bail!(
                    "{} {} does not contain the locked commit {commit}; the ref moved? run `lunar devices lock` to lock the new commit",
                    data.url,
                    data.reference
                );
            }
            Ok::<(), anyhow::Error>(())
        },
    )?;
    Ok(done(true))
}

fn valid_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['.', '-'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

/// Reads the repository `url` at `commit` from the bare repository `bare`.
fn read_repo(tmp: &Path, bare: &Path, data: &DeviceData, commit: &str) -> Result<DataRepo> {
    let normalized = trust::normalize(&data.url).unwrap_or_else(|_| data.url.clone());
    let short = &commit[..commit.len().min(12)];
    let place = |path: &str| format!("{normalized}@{short}:{path}");
    let show = |path: &str| -> Result<String> {
        git::run_in(
            tmp,
            bare,
            &["cat-file", "blob", &format!("{commit}:{path}")],
        )
        .with_context(|| format!("cannot read {}", place(path)))
    };
    // -z: names as they are, never quoted, so that a strange directory
    // name reaches the name check instead of hiding behind quotes; read as
    // bytes, neither decoded lossily nor trimmed.
    let listing = git::run_in_bytes(tmp, bare, &["ls-tree", "-r", "-z", "--name-only", commit])?;
    let mut files = BTreeSet::new();
    let mut not_utf8 = Vec::new();
    for raw in listing.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        match std::str::from_utf8(raw) {
            Ok(path) => {
                files.insert(path);
            }
            // Other files than the module sets are ignored, whatever their
            // names.
            Err(_)
                if FLAVORS
                    .iter()
                    .any(|f| raw.starts_with(format!("{f}/").as_bytes())) =>
            {
                not_utf8.push(format!(
                    "{normalized}@{short}: path {:?} is not UTF-8; a module set directory is named with letters, digits, '.', '_' and '-'",
                    String::from_utf8_lossy(raw)
                ));
            }
            Err(_) => {}
        }
    }
    if !files.contains(MANIFEST_FILE) {
        return Err(invalid(
            vec![format!(
                "{normalized} at {short} has no {MANIFEST_FILE}; a device data repository has one at its root"
            )],
            place(MANIFEST_FILE),
        )
        .into());
    }
    let mut problems = not_utf8;
    let manifest: Option<Manifest> = match toml::from_str(&show(MANIFEST_FILE)?) {
        Ok(manifest) => Some(manifest),
        Err(err) => {
            problems.push(format!(
                "{}: {}",
                place(MANIFEST_FILE),
                err.message().trim_end()
            ));
            None
        }
    };
    if let Some(manifest) = &manifest {
        if manifest.schema != SCHEMA {
            problems.push(format!(
                "{}: schema {} is not supported (this lunar reads schema {SCHEMA})",
                place(MANIFEST_FILE),
                manifest.schema
            ));
        }
        if manifest.name.trim().is_empty() {
            problems.push(format!("{}: name must not be empty", place(MANIFEST_FILE)));
        }
    }
    // <flavor>/<set>/<file>: the module set directories and their files.
    let mut dirs: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for path in &files {
        let parts: Vec<&str> = path.split('/').collect();
        if let [flavor, set, rest @ ..] = parts.as_slice()
            && FLAVORS.contains(flavor)
            && !rest.is_empty()
        {
            let entry = dirs.entry((flavor, set)).or_default();
            if let [file] = rest {
                entry.insert(file);
            }
        }
    }
    let mut sets = Vec::new();
    for ((flavor, name), names) in dirs {
        let dir = format!("{flavor}/{name}");
        let mut missing = false;
        for file in [META_FILE, RELEASE_FILE] {
            if !names.contains(file) {
                problems.push(format!(
                    "{}: missing; every module set directory has {META_FILE} and {RELEASE_FILE}",
                    place(&format!("{dir}/{file}"))
                ));
                missing = true;
            }
        }
        if missing {
            continue;
        }
        let meta_place = place(&format!("{dir}/{META_FILE}"));
        let release_place = place(&format!("{dir}/{RELEASE_FILE}"));
        let meta = match ModuleSetMeta::from_toml(&show(&format!("{dir}/{META_FILE}"))?) {
            Ok(meta) => meta,
            Err(err) => {
                problems.push(format!("{meta_place}: {err:#}"));
                continue;
            }
        };
        let release: Release = match toml::from_str(&show(&format!("{dir}/{RELEASE_FILE}"))?) {
            Ok(release) => release,
            Err(err) => {
                problems.push(format!("{release_place}: {}", err.message().trim_end()));
                continue;
            }
        };
        if meta.name != name {
            problems.push(format!(
                "{meta_place}: name {:?} is not the directory name {name:?}",
                meta.name
            ));
        }
        if meta.flavor != flavor {
            problems.push(format!(
                "{meta_place}: flavor {:?} does not match the directory {flavor}/",
                meta.flavor
            ));
        }
        if let Some(unknown) = meta
            .partitions
            .keys()
            .find(|p| !PARTITIONS.contains(&p.as_str()))
        {
            problems.push(format!(
                "{meta_place}: unknown partition {unknown:?}; `lunar modules import` reads {}",
                PARTITIONS.join(", ")
            ));
        }
        if !moduleset::valid_name(name) {
            problems.push(format!(
                "{meta_place}: {name:?} is not a module set name (letters, digits, '.', '_' and '-', not starting with '.')"
            ));
        }
        if let Some(set) = &release.module_set
            && set != name
        {
            problems.push(format!(
                "{release_place}: module_set {set:?} is not the directory name {name:?}"
            ));
        }
        if !valid_asset_name(&release.tag) {
            problems.push(format!(
                "{release_place}: tag {:?} must be letters, digits, '.', '_', '+' and '-'",
                release.tag
            ));
        }
        if !valid_asset_name(&release.file) {
            problems.push(format!(
                "{release_place}: file {:?} must be a file name of letters, digits, '.', '_', '+' and '-'",
                release.file
            ));
        }
        if !(release.sha256.len() == 64
            && release
                .sha256
                .chars()
                .all(|c| matches!(c, '0'..='9' | 'a'..='f')))
        {
            problems.push(format!(
                "{release_place}: sha256 {:?} must be 64 lower-case hexadecimal digits",
                release.sha256
            ));
        }
        if release.size == 0 {
            problems.push(format!("{release_place}: size must not be 0"));
        }
        if let Some(url) = &release.url
            && let Some(reason) = crate::config::https_problem(url)
        {
            problems.push(format!("{release_place}: url {url:?} {reason}"));
        }
        sets.push(DataSet {
            name: name.to_string(),
            flavor: flavor.to_string(),
            meta,
            release,
        });
    }
    // gki/<set> and ogki/<set> of one repository.
    let mut seen = BTreeMap::new();
    for set in &sets {
        if let Some(other) = seen.insert(set.name.clone(), set.flavor.clone()) {
            problems.push(format!(
                "{}: module set {} is in {other}/ and {}/ of {normalized}; a module set name is used once",
                place(&set.meta_path()),
                set.name,
                set.flavor
            ));
        }
    }
    if !problems.is_empty() {
        let at = place(MANIFEST_FILE);
        return Err(invalid(problems, at).into());
    }
    Ok(DataRepo {
        url: data.url.clone(),
        normalized,
        commit: commit.to_string(),
        manifest: manifest.expect("no problem means the manifest parsed"),
        sets,
    })
}

impl Catalog {
    /// The state of every entry of `devices`, each fetched repository read
    /// at its locked commit. `Err` when a fetched repository is not a valid
    /// data repository or a module set name is in two of them
    /// (`devices.duplicate_set`).
    pub fn load(home: &Home, devices: &[DeviceData], lock: &Lock) -> Result<Self> {
        let mut repos = Vec::new();
        if devices.is_empty() {
            return Ok(Self { repos });
        }
        let tmp = home.tmp_dir()?;
        for data in devices {
            let state = match locked_commit(lock, data) {
                Err(reason) => RepoState::NotLocked(reason),
                Ok(commit) => {
                    let (_, bare) = bare_path(home, data)?;
                    if crate::build::external::has_commit(&tmp, &bare, &commit) {
                        RepoState::Loaded(read_repo(&tmp, &bare, data, &commit)?)
                    } else {
                        RepoState::NotFetched { commit }
                    }
                }
            };
            repos.push((data.clone(), state));
        }
        let catalog = Self { repos };
        catalog.check_duplicates()?;
        Ok(catalog)
    }

    fn check_duplicates(&self) -> Result<(), ConfigError> {
        let mut seen: BTreeMap<&str, &DataRepo> = BTreeMap::new();
        let mut problems = Vec::new();
        for repo in self.loaded() {
            for set in &repo.sets {
                if let Some(first) = seen.insert(&set.name, repo) {
                    problems.push(format!(
                        "module set {} is in device data repositories {} and {}",
                        set.name, first.normalized, repo.normalized
                    ));
                }
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(ConfigError::many(problems)
            .with_at("lunar.toml: devices")
            .with_code("devices.duplicate_set")
            .with_why("a module set name stands for one module set, so only one data repository may provide it")
            .with_hint("remove the module set from all but one data repository, or remove one repository from devices in lunar.toml")
            .with_next("lunar devices show"))
    }

    pub fn loaded(&self) -> impl Iterator<Item = &DataRepo> {
        self.repos.iter().filter_map(|(_, state)| match state {
            RepoState::Loaded(repo) => Some(repo),
            _ => None,
        })
    }

    /// The data repository that provides module set `name`.
    pub fn find(&self, name: &str) -> Option<(&DataRepo, &DataSet)> {
        self.loaded()
            .find_map(|repo| repo.sets.iter().find(|s| s.name == name).map(|s| (repo, s)))
    }

    /// Why an entry is not read: not locked, or not fetched at its locked
    /// commit; empty when every entry is read.
    pub fn unread(&self) -> Vec<String> {
        self.repos
            .iter()
            .filter_map(|(data, state)| {
                let normalized = trust::normalize(&data.url).unwrap_or_else(|_| data.url.clone());
                match state {
                    RepoState::NotLocked(reason) => Some(reason.clone()),
                    RepoState::NotFetched { commit } => Some(format!(
                        "device data repository {normalized} is not fetched at its locked commit {}; run `lunar devices fetch`",
                        &commit[..commit.len().min(12)]
                    )),
                    RepoState::Loaded(_) => None,
                }
            })
            .collect()
    }
}

/// How an installed module set compares with a data repository's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Installed {
    /// `LUNAR_HOME/modules/<name>/meta.toml` is missing or unreadable.
    Missing,
    /// Installed, but its module and list hashes (`partitions`) differ.
    Differs,
    /// Installed with the same `partitions`; `qemu_skip` and the other
    /// fields do not count.
    Matches,
}

impl Installed {
    pub fn label(self) -> &'static str {
        match self {
            Installed::Missing => "not installed",
            Installed::Differs => "differs",
            Installed::Matches => "installed",
        }
    }
}

pub fn installed(home: &Home, set: &DataSet) -> Installed {
    match moduleset::load(home, &set.name) {
        Err(_) => Installed::Missing,
        Ok(meta) if meta.partitions == set.meta.partitions => Installed::Matches,
        Ok(_) => Installed::Differs,
    }
}

/// Where the stock module checks of a build stand (`stock` in build.json).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StockState {
    /// The module set comes from a locked, fetched data repository and the
    /// installed copy matches it.
    Checked,
    /// The module set is installed but in no data repository: the checks
    /// run against a module set nothing locks.
    Local,
    /// The checks ran, but not all of them: the load lists of the module
    /// set cannot be read completely, so the checks of the modules that
    /// load did not run; `reason` says why.
    Partial,
    /// The checks did not run; `reason` says why.
    #[default]
    Unchecked,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StockStatus {
    pub status: StockState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set: Option<String>,
    /// The data repository's URL as written in lunar.toml.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Its locked commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The note of [`StockState::Local`].
pub const LOCAL_REASON: &str = "local module set, not locked";

impl StockStatus {
    pub fn unchecked(set: Option<&str>, reason: impl Into<String>) -> Self {
        Self {
            status: StockState::Unchecked,
            set: set.map(str::to_string),
            reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// Whether the stock module checks run.
    pub fn runs(&self) -> bool {
        self.status != StockState::Unchecked
    }

    /// The status when the checks of the modules that load did not run
    /// (`caveat` says why): `partial`, keeping where the module set comes
    /// from; a `local` reason stays in front.
    pub fn partial(self, caveat: &str) -> Self {
        let reason = match (self.status, &self.reason) {
            (StockState::Local, Some(local)) => format!("{local}; {caveat}"),
            _ => caveat.to_string(),
        };
        Self {
            status: StockState::Partial,
            reason: Some(reason),
            ..self
        }
    }

    /// The build's note for a module set that is local, not locked:
    /// `local`, or `partial` with the local reason in front; `None` for a
    /// module set of a data repository.
    pub fn local_note(&self) -> Option<String> {
        let local = match self.status {
            StockState::Local => true,
            StockState::Partial => self
                .reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with(LOCAL_REASON)),
            StockState::Checked | StockState::Unchecked => false,
        };
        local.then(|| {
            format!(
                "stock module set {}: {LOCAL_REASON}",
                self.set.as_deref().unwrap_or_default()
            )
        })
    }
}

/// The stock status of module set `set` for a build of profile `profile`:
/// whether a data repository of `catalog` provides it and the installed
/// copy matches, or it is a module set installed by hand.
pub fn stock_status(home: &Home, catalog: &Catalog, set: &str, profile: &str) -> StockStatus {
    let local = moduleset::load(home, set).is_ok();
    if catalog.repos.is_empty() {
        return if local {
            StockStatus {
                status: StockState::Local,
                set: Some(set.to_string()),
                reason: Some(LOCAL_REASON.to_string()),
                ..StockStatus::default()
            }
        } else {
            StockStatus::unchecked(
                Some(set),
                format!(
                    "no device data is configured (devices in lunar.toml) and module set {set} is not installed"
                ),
            )
        };
    }
    if let Some((repo, data)) = catalog.find(set) {
        return match installed(home, data) {
            Installed::Matches => StockStatus {
                status: StockState::Checked,
                set: Some(set.to_string()),
                url: Some(repo.url.clone()),
                commit: Some(repo.commit.clone()),
                reason: None,
            },
            state => StockStatus {
                url: Some(repo.url.clone()),
                commit: Some(repo.commit.clone()),
                ..StockStatus::unchecked(
                    Some(set),
                    format!(
                        "module set {set} of device data repository {} is {}{}; run `lunar devices fetch --profile {profile}`",
                        repo.normalized,
                        match state {
                            Installed::Differs => "installed but differs from its meta.toml there",
                            _ => "not installed",
                        },
                        last_failure(home, repo, data)
                            .map(|reason| format!("; its last download failed: {reason}"))
                            .unwrap_or_default()
                    ),
                )
            },
        };
    }
    if let Some(reason) = catalog.unread().into_iter().next() {
        return StockStatus::unchecked(Some(set), reason);
    }
    if local {
        return StockStatus {
            status: StockState::Local,
            set: Some(set.to_string()),
            reason: Some(LOCAL_REASON.to_string()),
            ..StockStatus::default()
        };
    }
    StockStatus::unchecked(
        Some(set),
        format!("module set {set} is in no device data repository and is not installed"),
    )
}

/// The `qemu_skip` entries of module set `set` when a fetched data
/// repository provides it, with the repository and the file they are in;
/// `None` when the set's own `meta.toml` holds them.
pub fn data_qemu_skip<'c>(
    catalog: &'c Catalog,
    set: &str,
) -> Option<(&'c DataRepo, &'c DataSet, &'c [QemuSkip])> {
    let (repo, data) = catalog.find(set)?;
    Some((repo, data, data.meta.qemu_skip.as_slice()))
}

/// Puts the `qemu_skip` of the data repository that provides module set
/// `set` in place of the entries of its installed copy `meta`, and returns
/// that repository and module set; `None` (and `meta` unchanged) when no
/// fetched data repository provides it.
pub fn apply_qemu_skip<'c>(
    catalog: &'c Catalog,
    set: &str,
    meta: &mut ModuleSetMeta,
) -> Option<(&'c DataRepo, &'c DataSet)> {
    let (repo, data, skips) = data_qemu_skip(catalog, set)?;
    meta.qemu_skip = skips.to_vec();
    Some((repo, data))
}

/// The module set `name` as `lunar verify qemu --modules <name>` runs it:
/// the modules of its directory, with the `qemu_skip` of the data
/// repository that provides `name` in place of the installed copy's (and
/// that repository and module set), or the installed copy's own when none
/// does. A `meta.toml` there that names another module set is refused, so
/// that the modules and the skip policy are always those of `name`.
pub fn qemu_set<'c>(
    home: &Home,
    catalog: &'c Catalog,
    name: &str,
) -> Result<(LoadedSet, Option<(&'c DataRepo, &'c DataSet)>)> {
    let mut set = crate::device::verify::read_set(home, name)?;
    if set.meta.name != name {
        return Err(ConfigError::new(format!(
            "module set {name} has name {:?} in its {META_FILE}, so its modules and its qemu_skip would be of different module sets",
            set.meta.name
        ))
        .with_code("moduleset.name_mismatch")
        .with_at(format!("modules/{name}/{META_FILE}"))
        .with_hint(format!(
            "import the archive of module set {name} again, or set name = \"{name}\" in its {META_FILE}"
        ))
        .with_next("lunar modules list")
        .into());
    }
    let source = apply_qemu_skip(catalog, name, &mut set.meta);
    Ok((set, source))
}

/// Gets the archive of a module set into a local file.
pub trait Downloader {
    /// Writes the archive of `set` to `dest`, a new file in a directory only
    /// lunar writes; more than `release.toml`'s `size` bytes is an error
    /// ([`copy_capped`]).
    fn download(&self, repo: &DataRepo, set: &DataSet, dest: &mut fs::File) -> Result<()>;
}

/// Downloads release assets: from `url` of release.toml over HTTPS, else
/// from the GitHub release `tag` of the data repository, with `gh api` for
/// a private repository and over HTTPS for a public one.
#[derive(Debug, Default)]
pub struct ReleaseDownloader;

/// `owner/name` of a github.com repository URL in normalized form.
pub fn github_repo(normalized: &str) -> Option<String> {
    let path = normalized.strip_prefix(GITHUB_HOST)?.strip_prefix('/')?;
    let (owner, name) = path.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .then(|| format!("{owner}/{name}"))
}

/// The only host whose releases lunar finds without `url`; `gh` is told it
/// with `--hostname`, so that `GH_HOST` cannot send the requests elsewhere.
pub const GITHUB_HOST: &str = "github.com";

/// Copies `reader` to `writer` and fails, without reading further, when it
/// has more than `size` bytes: a download never writes more than the
/// archive `release.toml` records.
pub fn copy_capped(reader: &mut dyn Read, writer: &mut dyn Write, size: u64) -> Result<u64> {
    copy_capped_with_step(reader, writer, size, None)
}

fn copy_capped_with_step(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    size: u64,
    step: Option<&crate::infra::progress::Step>,
) -> Result<u64> {
    let mut reader = reader.take(size.saturating_add(1));
    let mut copied = 0;
    let mut buffer = [0u8; 65536];
    loop {
        let n = match reader.read(&mut buffer) {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        writer.write_all(&buffer[..n])?;
        copied += n as u64;
        if let Some(step) = step {
            step.transfer(copied, Some(size));
        }
    }
    if copied > size {
        bail!("the download is larger than the {size} bytes {RELEASE_FILE} records; stopped");
    }
    writer.flush()?;
    Ok(copied)
}

/// `text` with the query and the fragment of every URL in it left out: in
/// a signed download link (a redirect's target, say) they are a
/// credential, so they never reach an error, a failure reason or
/// build.json.
pub fn without_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(tail.len());
        let url = &tail[..end];
        out.push_str(&url[..url.find(['?', '#']).unwrap_or(url.len())]);
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn https_get(url: &str, size: u64, dest: &mut fs::File) -> Result<()> {
    https_get_raw(url, size, dest).map_err(|err| anyhow!(without_url_queries(&format!("{err:#}"))))
}

fn https_get_raw(url: &str, size: u64, dest: &mut fs::File) -> Result<()> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        "device data release",
        |step| {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                // Redirects included: a download never leaves https.
                .https_only(true)
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_recv_response(Some(Duration::from_secs(300)))
                .timeout_recv_body(Some(Duration::from_secs(3600)))
                .http_status_as_error(false)
                .user_agent(concat!("lunar/", env!("CARGO_PKG_VERSION")))
                .build()
                .into();
            crate::infra::progress::detail(&format!("devices: GET {}", without_url_queries(url)));
            let response = agent
                .get(url)
                .call()
                .map_err(|err| anyhow!("cannot reach {url}: {err}"))?;
            let code = response.status().as_u16();
            if code != 200 {
                bail!("{url}: HTTP {code}");
            }
            let mut reader = response
                .into_body()
                .into_with_config()
                .limit(size.saturating_add(1))
                .reader();
            copy_capped_with_step(&mut reader, dest, size, Some(step))
                .with_context(|| format!("download of {url} failed"))?;
            Ok(())
        },
    )
}

fn gh(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("gh")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("cannot run gh (GitHub CLI); install it and sign in, or set GH_TOKEN")?;
    if !output.status.success() {
        bail!(
            "gh {} failed: {}",
            args.first().copied().unwrap_or(""),
            without_url_queries(String::from_utf8_lossy(&output.stderr).trim())
        );
    }
    Ok(output.stdout)
}

impl Downloader for ReleaseDownloader {
    fn download(&self, repo: &DataRepo, set: &DataSet, dest: &mut fs::File) -> Result<()> {
        let release = &set.release;
        if let Some(url) = &release.url {
            return https_get(url, release.size, dest);
        }
        let Some(github) = github_repo(&repo.normalized) else {
            bail!(
                "{} is not a {GITHUB_HOST} repository, so release.toml of {} needs url",
                repo.normalized,
                set.name
            );
        };
        match repo.manifest.visibility {
            Visibility::Public => https_get(
                &format!(
                    "https://{GITHUB_HOST}/{github}/releases/download/{}/{}",
                    release.tag, release.file
                ),
                release.size,
                dest,
            ),
            Visibility::Private => {
                crate::infra::progress::detail(&format!(
                    "devices: gh api repos/{github}/releases/tags/{}",
                    release.tag
                ));
                #[derive(Deserialize)]
                struct Asset {
                    id: u64,
                    name: String,
                }
                #[derive(Deserialize)]
                struct GhRelease {
                    #[serde(default)]
                    assets: Vec<Asset>,
                }
                let body = gh(&[
                    "api",
                    "--hostname",
                    GITHUB_HOST,
                    &format!("repos/{github}/releases/tags/{}", release.tag),
                ])?;
                let parsed: GhRelease =
                    serde_json::from_slice(&body).context("cannot parse the release of gh api")?;
                let asset = parsed
                    .assets
                    .iter()
                    .find(|a| a.name == release.file)
                    .ok_or_else(|| {
                        anyhow!(
                            "release {} of {github} has no asset {}",
                            release.tag,
                            release.file
                        )
                    })?;
                crate::infra::progress::detail(&format!(
                    "devices: gh api repos/{github}/releases/assets/{} ({})",
                    asset.id, release.file
                ));
                crate::infra::progress::step(
                    crate::infra::progress::Verb::Fetching,
                    &format!("{} of release {}", release.file, release.tag),
                    |step| {
                        let mut child = Command::new("gh")
                            .args([
                                "api",
                                "--hostname",
                                GITHUB_HOST,
                                "-H",
                                "Accept: application/octet-stream",
                                &format!("repos/{github}/releases/assets/{}", asset.id),
                            ])
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .spawn()
                            .context("cannot run gh (GitHub CLI)")?;
                        let mut stdout = child.stdout.take().expect("stdout is piped");
                        let copied =
                            copy_capped_with_step(&mut stdout, dest, release.size, Some(step));
                        if copied.is_err() {
                            let _ = child.kill();
                        }
                        drop(stdout);
                        let status = child.wait().context("cannot wait for gh")?;
                        copied.with_context(|| {
                            format!("download of {} of release {}", release.file, release.tag)
                        })?;
                        if !status.success() {
                            bail!(
                                "gh api could not download {} of release {} ({status})",
                                release.file,
                                release.tag
                            );
                        }
                        Ok(())
                    },
                )
            }
        }
    }
}

/// What `lunar devices fetch` did with one module set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetAction {
    /// Installed and matching already.
    UpToDate,
    /// Downloaded and imported.
    Installed,
    /// Downloaded and imported over an installed copy that differed.
    Replaced,
    /// In no data repository; an installed copy is used as it is.
    Local,
    /// In no data repository and not installed.
    Missing,
    /// In no data repository that was read, while a repository of
    /// `devices` was not read (not locked, or not fetched): it might
    /// provide the module set.
    Unread,
    /// The download or the import failed; `reason` says why.
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedSet {
    pub module_set: String,
    pub action: SetAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn sha256_and_size(path: &Path) -> Result<(String, u64)> {
    let mut file =
        fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if read == 0 {
            break;
        }
        size += read as u64;
        hasher.update(&buffer[..read]);
    }
    Ok((content::hex(&hasher.finalize()), size))
}

/// A new directory of its own in LUNAR_HOME's temporary directory, made
/// with `create_dir` (which fails rather than reuse an existing entry, a
/// symbolic link included) and open to its owner only.
fn private_dir(home: &Home) -> Result<PathBuf> {
    let tmp = home.tmp_dir()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    for attempt in 0..100u32 {
        let dir = tmp.join(format!("devices-{}-{nanos}-{attempt}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .with_context(|| format!("cannot restrict {}", dir.display()))?;
                }
                return Ok(dir);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot create {}", dir.display()));
            }
        }
    }
    bail!("cannot create a new directory in {}", tmp.display())
}

/// Where a failed download of `set` from `repo` is recorded: next to the
/// bare repository's own files, one file per locked commit and module set,
/// so that a fetch at another commit neither overwrites nor removes it and
/// a build can say why the module set is missing.
fn failure_path(home: &Home, repo: &DataRepo, set: &DataSet) -> Result<PathBuf> {
    Ok(home
        .join(cache_relative(&repo.normalized))?
        .join(FAILED_DIR)
        .join(&repo.commit)
        .join(format!("{}.toml", set.name)))
}

/// The directory of the bare repository that records failed downloads.
pub const FAILED_DIR: &str = "lunar-failed";

#[derive(Debug, Serialize, Deserialize)]
struct Failure {
    commit: String,
    sha256: String,
    reason: String,
}

/// Whether `path` is a directory itself, not a symbolic link to one.
fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// The directories of a failure record, `lunar-failed/` and its commit's
/// directory, when both are real directories: a record is never read,
/// written or removed through a symbolic link.
fn failure_dirs(path: &Path) -> Option<[&Path; 2]> {
    let commit_dir = path.parent()?;
    Some([commit_dir.parent()?, commit_dir])
}

/// Why the last download of `set` failed, when `lunar devices fetch`
/// recorded a failure of this archive at the repository's locked commit.
pub fn last_failure(home: &Home, repo: &DataRepo, set: &DataSet) -> Option<String> {
    let path = failure_path(home, repo, set).ok()?;
    if !failure_dirs(&path)?.iter().all(|dir| real_dir(dir))
        || !fs::symlink_metadata(&path).ok()?.is_file()
    {
        return None;
    }
    let failure: Failure = toml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
    (failure.commit == repo.commit && failure.sha256 == set.release.sha256)
        .then_some(failure.reason)
}

fn record_failure(home: &Home, repo: &DataRepo, set: &DataSet, reason: Option<&str>) {
    let Ok(path) = failure_path(home, repo, set) else {
        return;
    };
    let Some(dirs) = failure_dirs(&path) else {
        return;
    };
    let Some(reason) = reason else {
        if dirs.iter().all(|dir| real_dir(dir)) {
            let _ = fs::remove_file(&path);
        }
        return;
    };
    for dir in dirs {
        // create_dir never follows a link planted at `dir`.
        let _ = fs::create_dir(dir);
        if !real_dir(dir) {
            return;
        }
    }
    let failure = Failure {
        commit: repo.commit.clone(),
        sha256: set.release.sha256.clone(),
        reason: reason.to_string(),
    };
    if let Ok(text) = toml::to_string(&failure) {
        // Removes whatever is at `path` first, a link included, and
        // creates the file anew.
        let _ = trust::write_new(&path, &text);
    }
}

/// Downloads the archive of `set` with `downloader` into a new private
/// directory, checks its size and sha256 against release.toml, and imports
/// it (`lunar modules import`) once the staged module set has the name of
/// `set` and the `partitions` of the data repository's `meta.toml`: only
/// then is an installed copy that differs replaced. A failure is recorded
/// for the build's stock status ([`last_failure`]).
pub fn install(
    home: &Home,
    repo: &DataRepo,
    set: &DataSet,
    downloader: &dyn Downloader,
) -> Result<SetAction> {
    let before = installed(home, set);
    if before == Installed::Matches {
        record_failure(home, repo, set, None);
        return Ok(SetAction::UpToDate);
    }
    let result = download_and_import(home, repo, set, downloader);
    let reason = result.as_ref().err().map(|err| format!("{err:#}"));
    record_failure(home, repo, set, reason.as_deref());
    result?;
    Ok(match before {
        Installed::Missing => SetAction::Installed,
        _ => SetAction::Replaced,
    })
}

fn download_and_import(
    home: &Home,
    repo: &DataRepo,
    set: &DataSet,
    downloader: &dyn Downloader,
) -> Result<()> {
    let dir = private_dir(home)?;
    let result = (|| -> Result<()> {
        let archive = dir.join(&set.release.file);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&archive)
            .with_context(|| format!("cannot create {}", archive.display()))?;
        downloader.download(repo, set, &mut file)?;
        drop(file);
        let (sha256, size) = sha256_and_size(&archive)?;
        if size != set.release.size {
            bail!(
                "the archive of {} has {size} bytes, {} records {}",
                set.name,
                RELEASE_FILE,
                set.release.size
            );
        }
        if sha256 != set.release.sha256 {
            bail!(
                "the archive of {} has sha256 {sha256}, {} records {}",
                set.name,
                RELEASE_FILE,
                set.release.sha256
            );
        }
        modarchive::import_checked(
            home,
            &archive,
            Some(&set.release.sha256),
            true,
            modarchive::Limits::default(),
            &|meta| {
                if meta.name != set.name {
                    bail!(
                        "the archive of {} holds module set {}; nothing installed was changed",
                        set.name,
                        meta.name
                    );
                }
                if meta.partitions != set.meta.partitions {
                    bail!(
                        "the archive of {} does not match {} of {}; nothing installed was changed",
                        set.name,
                        set.meta_path(),
                        repo.normalized
                    );
                }
                Ok(())
            },
        )?;
        Ok(())
    })();
    let _ = crate::infra::home::remove_tree(&dir);
    result
}

/// The module sets of the devices that `profiles` name: the module set of
/// a profile's `device` and `stock`, or every stock file's of a device
/// without `stock`; with no profile, every module set of every device of
/// the project. A profile without a device adds none.
pub fn wanted_sets(project: &Project, profiles: &[String]) -> Result<Vec<String>> {
    let mut sets = BTreeSet::new();
    if profiles.is_empty() {
        for device in project.devices.list().devices {
            for branch in device.branches {
                sets.extend(branch.module_sets);
            }
        }
        return Ok(sets.into_iter().collect());
    }
    for name in profiles {
        let profile = project.profile(name)?;
        let Some(device) = &profile.device else {
            continue;
        };
        match &profile.stock {
            Some(stock) => {
                sets.insert(crate::config::device::module_set_name(device, stock));
            }
            None => sets.extend(project.devices.device(device)?.module_sets(device)),
        }
    }
    Ok(sets.into_iter().collect())
}

/// Installs each of `sets` that a data repository of `catalog` provides
/// and that is missing or differs. A failed download or import is a
/// `failed` entry, and the others go on.
pub fn fetch_sets(
    home: &Home,
    catalog: &Catalog,
    sets: &[String],
    downloader: &dyn Downloader,
) -> Vec<FetchedSet> {
    let unread = catalog.unread();
    sets.iter()
        .map(|name| match catalog.find(name) {
            // A repository that was not read might provide it.
            None if !unread.is_empty() => FetchedSet {
                module_set: name.clone(),
                action: SetAction::Unread,
                url: None,
                reason: Some(format!(
                    "in no device data repository that was read, and {}",
                    unread.join("; ")
                )),
            },
            None => {
                let local = moduleset::load(home, name).is_ok();
                FetchedSet {
                    module_set: name.clone(),
                    action: if local {
                        SetAction::Local
                    } else {
                        SetAction::Missing
                    },
                    url: None,
                    reason: Some(if local {
                        LOCAL_REASON.to_string()
                    } else {
                        "in no device data repository and not installed".to_string()
                    }),
                }
            }
            Some((repo, set)) => match install(home, repo, set, downloader) {
                Ok(action) => FetchedSet {
                    module_set: name.clone(),
                    action,
                    url: Some(repo.url.clone()),
                    reason: None,
                },
                Err(err) => FetchedSet {
                    module_set: name.clone(),
                    action: SetAction::Failed,
                    url: Some(repo.url.clone()),
                    reason: Some(format!("{err:#}")),
                },
            },
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownSet {
    pub name: String,
    pub flavor: String,
    /// `matches`, `differs` or `missing` (not installed).
    pub state: Installed,
    pub tag: String,
    pub file: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownRepo {
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    /// The locked commit; `None` when not locked for this URL and ref.
    pub commit: Option<String>,
    pub fetched: bool,
    /// The bare repository in LUNAR_HOME.
    pub path: String,
    /// `name` and `visibility` of devices.toml, once fetched.
    pub name: Option<String>,
    pub visibility: Option<Visibility>,
    pub sets: Vec<ShownSet>,
}

/// Every entry of `devices` with its locked and fetched commit and the
/// module sets it provides.
pub fn show(home: &Home, catalog: &Catalog, lock: &Lock) -> Result<Vec<ShownRepo>> {
    let mut shown = Vec::new();
    for (data, state) in &catalog.repos {
        let (_, path) = bare_path(home, data)?;
        let mut item = ShownRepo {
            url: data.url.clone(),
            reference: data.reference.clone(),
            commit: locked_commit(lock, data).ok(),
            fetched: false,
            path: path.display().to_string(),
            name: None,
            visibility: None,
            sets: Vec::new(),
        };
        if let RepoState::Loaded(repo) = state {
            item.fetched = true;
            item.name = Some(repo.manifest.name.clone());
            item.visibility = Some(repo.manifest.visibility);
            item.sets = repo
                .sets
                .iter()
                .map(|set| ShownSet {
                    name: set.name.clone(),
                    flavor: set.flavor.clone(),
                    state: installed(home, set),
                    tag: set.release.tag.clone(),
                    file: set.release.file.clone(),
                    size: set.release.size,
                })
                .collect();
        }
        shown.push(item);
    }
    Ok(shown)
}

#[cfg(test)]
#[path = "data_tests.rs"]
mod tests;
