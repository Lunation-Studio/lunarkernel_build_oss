// SPDX-License-Identifier: Apache-2.0
//! The cache of the index repositories that lunar reads, shared by every
//! project of lunar's user: `$XDG_CACHE_HOME/lunar/index/` (or
//! `$HOME/.cache/lunar/index/`), never inside a project.
//!
//! ```text
//! index/
//!   lock            held while a cache is written
//!   <key>/          a bare repository: the index's main at refs/lunar/index
//!   <key>.toml      url and when it was fetched
//! ```
//!
//! `<key>` is the start of the SHA-256 of the normalized URL. A fetch runs
//! as the provenance check does ([`crate::build::provenance`]): git with a
//! cleaned environment, the URL that git would use must be the URL itself,
//! no HTTP redirects, and it stops past [`FETCH_BYTES`](super::FETCH_BYTES)
//! or [`FETCH_TIME`](super::FETCH_TIME). Files are read from the fetched
//! commit's objects; nothing is checked out. The directories and files
//! must belong to lunar's user and be writable by nobody else, as the
//! record of `lunar tool install` ([`crate::tool::registry`]).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::build::provenance::{Checker, Limits};
use crate::config::trust;
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::remove_tree;
use crate::infra::progress;
use crate::infra::user_dir;
use crate::infra::utc::UtcTime;
use crate::plugin::tree;

use super::tree::Snapshot;
use super::{FETCH_TIME, Remotes};

/// Where the index's main is fetched to.
const REF: &str = "refs/lunar/index";
/// The lock file of the cache directory.
const LOCK_FILE: &str = "lock";
/// The `schema` of a `<key>.toml` record.
const SCHEMA: u32 = 1;
/// The most of a record that lunar reads.
const RECORD_LIMIT: u64 = 64 << 10;

/// What the cache records for one index besides its repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u32,
    /// The normalized URL ([`trust::normalize`]).
    url: String,
    /// When the last fetch ended, UTC (`2026-12-07T06:50:43Z`).
    fetched: String,
}

/// The cache of lunar's user.
#[derive(Debug, Clone)]
pub struct Cache {
    /// `.../lunar/index`.
    dir: PathBuf,
}

/// One index as the cache holds it.
#[derive(Debug, Clone)]
pub struct Cached {
    /// The commit of the index's main that was fetched.
    pub commit: String,
    /// When it was fetched, UTC; `None` when the record is missing.
    pub fetched: Option<String>,
    repo: PathBuf,
}

/// How the index cache is named and refused ([`user_dir`]).
const RULES: user_dir::Rules = user_dir::Rules {
    what: "the index cache",
    code: "index.unavailable",
    variable: "XDG_CACHE_HOME",
};

/// The cache directory: `$XDG_CACHE_HOME/lunar/index`, else
/// `$HOME/.cache/lunar/index` (a relative or empty `XDG_CACHE_HOME` is
/// ignored, as the XDG base directory specification says).
pub fn dir() -> Result<PathBuf> {
    match user_dir::cache_base() {
        Some(base) => Ok(base.join("index")),
        None => Err(ConfigError::new(
            "neither XDG_CACHE_HOME nor HOME is an absolute path, so lunar has no place for the index cache",
        )
        .with_code("index.unavailable")
        .with_exit_code(1)
        .with_hint("set XDG_CACHE_HOME or HOME to an absolute path")
        .with_next("printenv HOME XDG_CACHE_HOME")
        .into()),
    }
}

/// The name of the cache of `url` below the cache directory: the first 32
/// hexadecimal digits of the SHA-256 of its normalized form.
pub fn key(url: &str) -> Result<String, String> {
    let normalized = trust::normalize(url)?;
    let digest = Sha256::digest(normalized.as_bytes());
    Ok(digest[..16].iter().map(|b| format!("{b:02x}")).collect())
}

/// `index.unavailable` for a cache that lunar cannot use at `path`.
fn unusable(message: impl Into<String>, path: &Path) -> ConfigError {
    RULES.unusable(message, path)
}

fn own(handle: &File, path: &Path) -> Result<()> {
    RULES.own(handle, path)
}

fn own_dir(path: &Path) -> Result<Option<File>> {
    RULES.own_dir(path)
}

fn own_child(parent: &File, name: &str, path: &Path) -> Result<File> {
    RULES.own_child(parent, name, path)
}

impl Cache {
    /// The cache of lunar's user; refused inside the project root
    /// `project` or below a directory that another user may change.
    /// Nothing is made until an index is fetched.
    pub fn open(project: Option<&Path>) -> Result<Self> {
        Self::open_in(dir()?, project)
    }

    pub(crate) fn open_in(dir: PathBuf, project: Option<&Path>) -> Result<Self> {
        RULES.safe_ancestors(&dir)?;
        if let Some(project) = project {
            RULES.outside(&dir, project)?;
        }
        Ok(Self { dir })
    }

    /// A cache at `dir`, for tests.
    #[cfg(test)]
    pub(crate) fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The cache directory.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The parent (`.../lunar`) and the cache directory, both checked;
    /// `None` when either is missing.
    fn checked_dirs(&self) -> Result<Option<File>> {
        if let Some(parent) = self.dir.parent()
            && own_dir(parent)?.is_none()
        {
            return Ok(None);
        }
        own_dir(&self.dir)
    }

    /// What the cache holds for `url`: `None` when it was never fetched.
    pub fn cached(&self, url: &str, tmp: &Path) -> Result<Option<Cached>> {
        let key = key(url).map_err(|reason| anyhow!("{url} {reason}"))?;
        if self.checked_dirs()?.is_none() {
            return Ok(None);
        }
        let repo = self.dir.join(&key);
        if own_dir(&repo)?.is_none() {
            return Ok(None);
        }
        let Ok(found) = git::locked_output(
            tmp,
            &repo,
            &["rev-parse", "--verify", "-q", &format!("{REF}^{{commit}}")],
        ) else {
            return Ok(None);
        };
        let commit = String::from_utf8_lossy(&found).trim().to_string();
        let normalized = trust::normalize(url).unwrap_or_default();
        let fetched = self
            .record(&key)?
            .filter(|record| record.url == normalized)
            .map(|record| record.fetched);
        Ok(Some(Cached {
            commit,
            fetched,
            repo,
        }))
    }

    /// The record `<key>.toml`; `None` when it is missing or not lunar's.
    fn record(&self, key: &str) -> Result<Option<Record>> {
        let path = self.dir.join(format!("{key}.toml"));
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(tree::no_follow())
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(unusable(
                    format!(
                        "cannot open {} (lunar does not follow a link there): {err}",
                        path.display()
                    ),
                    &path,
                )
                .into());
            }
        };
        if !file.metadata()?.is_file() {
            return Err(
                unusable(format!("{} is not a regular file", path.display()), &path).into(),
            );
        }
        own(&file, &path)?;
        let mut text = String::new();
        io::Read::read_to_string(&mut io::Read::take(file, RECORD_LIMIT), &mut text)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Ok(toml::from_str::<Record>(&text)
            .ok()
            .filter(|r| r.schema == SCHEMA))
    }

    /// The index files of `cached`.
    pub(crate) fn snapshot(&self, cached: &Cached, tmp: &Path) -> Result<Snapshot> {
        Snapshot::at(&cached.repo, &cached.commit, tmp)
    }

    /// Fetches the main branch of `url` into the cache. The outer error is
    /// a cache that lunar cannot use; the inner one why the remote could
    /// not be read (one of lunar's sentences: what git prints can hold a
    /// credential).
    pub fn update(&self, url: &str, tmp: &Path) -> Result<Result<Cached, String>> {
        self.update_with(url, tmp, &Remotes::default())
    }

    pub(crate) fn update_with(
        &self,
        url: &str,
        tmp: &Path,
        remotes: &Remotes,
    ) -> Result<Result<Cached, String>> {
        let key = key(url).map_err(|reason| anyhow!("{url} {reason}"))?;
        let normalized = trust::normalize(url).map_err(|reason| anyhow!("{url} {reason}"))?;
        let handle = self.make_dirs()?;
        let _lock = self.lock(&handle)?;
        fs::create_dir_all(tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
        let limits = Limits {
            bytes: remotes.fetch_bytes(),
            deadline: Instant::now() + FETCH_TIME,
        };
        let transport = remotes.transport(url);
        let checker = Checker::limited(limits, transport);
        // Every fetch makes a new repository and replaces the old one, so
        // that the cache holds one commit and a failed fetch leaves the
        // cache as it was.
        let staging = self.dir.join(format!(".{key}.new"));
        remove_tree(&staging)?;
        let fetched = self.fetch_into(&checker, &staging, transport, tmp);
        let commit = match fetched {
            Ok(commit) => commit,
            Err(reason) => {
                remove_tree(&staging)?;
                return Ok(Err(reason.to_string()));
            }
        };
        let repo = self.dir.join(&key);
        let old = self.dir.join(format!(".{key}.old"));
        remove_tree(&old)?;
        if fs::symlink_metadata(&repo).is_ok() {
            fs::rename(&repo, &old)
                .with_context(|| format!("cannot move {} aside", repo.display()))?;
        }
        fs::rename(&staging, &repo)
            .with_context(|| format!("cannot move {} into place", repo.display()))?;
        remove_tree(&old)?;
        let fetched = UtcTime::now().iso();
        self.write_record(
            &handle,
            &key,
            &Record {
                schema: SCHEMA,
                url: normalized,
                fetched: fetched.clone(),
            },
        )?;
        Ok(Ok(Cached {
            commit,
            fetched: Some(fetched),
            repo,
        }))
    }

    /// Makes `.../lunar` and the cache directory (mode 0700) where they are
    /// missing, through open directories so that no link is followed, and
    /// opens the cache directory. Only the directory that holds `lunar`
    /// (`$XDG_CACHE_HOME`, `$HOME/.cache`) is made the usual way.
    fn make_dirs(&self) -> Result<File> {
        let (Some(lunar), Some(index)) = (self.dir.parent(), self.dir.file_name()) else {
            return Err(
                unusable(format!("{} has no parent", self.dir.display()), &self.dir).into(),
            );
        };
        let (Some(base), Some(name)) = (lunar.parent(), lunar.file_name()) else {
            return Err(unusable(format!("{} has no parent", lunar.display()), lunar).into());
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(base)
            .with_context(|| format!("cannot create {}", base.display()))?;
        let base = File::open(base).with_context(|| format!("cannot open {}", base.display()))?;
        let lunar_dir = own_child(&base, &name.to_string_lossy(), lunar)?;
        own_child(&lunar_dir, &index.to_string_lossy(), &self.dir)
    }

    /// The lock of the cache directory, held alone until dropped. While
    /// another lunar holds it, says so and waits.
    fn lock(&self, handle: &File) -> Result<File> {
        let path = self.dir.join(LOCK_FILE);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(tree::no_follow())
            .open(tree::child_path(handle, LOCK_FILE))
            .with_context(|| format!("cannot open {}", path.display()))?;
        if !lock.metadata()?.is_file() {
            return Err(
                unusable(format!("{} is not a regular file", path.display()), &path).into(),
            );
        }
        own(&lock, &path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                progress::note(&format!(
                    "waiting for another lunar that writes the index cache ({})",
                    path.display()
                ));
                lock.lock()
                    .with_context(|| format!("cannot lock {}", path.display()))?;
            }
            Err(fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
        Ok(lock)
    }

    /// Makes the bare repository `staging` (no templates, mode 0700 whatever
    /// the umask) and fetches the remote main of `url` into it; the commit
    /// fetched, which must be the one the remote advertised.
    fn fetch_into(
        &self,
        checker: &Checker,
        staging: &Path,
        url: &str,
        tmp: &Path,
    ) -> Result<String, &'static str> {
        let arg = staging.to_str().ok_or(NO_REPOSITORY)?;
        checker.run(
            tmp,
            None,
            &["init", "-q", "--bare", "--template=", "--", arg],
            NO_REPOSITORY,
        )?;
        fs::set_permissions(staging, fs::Permissions::from_mode(0o700))
            .map_err(|_| NO_REPOSITORY)?;
        let advertised = fetch(checker, staging, url, tmp)?;
        let found = checker.run(
            tmp,
            Some(staging),
            &["rev-parse", "--verify", "-q", &format!("{REF}^{{commit}}")],
            NOT_FETCHED,
        )?;
        let commit = String::from_utf8_lossy(&found.stdout).trim().to_string();
        if commit != advertised {
            return Err(CHANGED);
        }
        Ok(commit)
    }

    /// Replaces `<key>.toml` with `record`.
    fn write_record(&self, handle: &File, key: &str, record: &Record) -> Result<()> {
        let text = toml::to_string(record).context("cannot serialize the index cache record")?;
        let name = format!(".{key}.toml.{}", std::process::id());
        let staging = tree::child_path(handle, &name);
        let _ = fs::remove_file(&staging);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)
            .with_context(|| format!("cannot create {}", self.dir.join(&name).display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("cannot write {}", self.dir.join(&name).display()))?;
        drop(file);
        fs::rename(&staging, tree::child_path(handle, format!("{key}.toml"))).with_context(|| {
            format!(
                "cannot replace {}",
                self.dir.join(format!("{key}.toml")).display()
            )
        })
    }
}

/// Fetches the remote main of `url` (as git asks for it) to [`REF`] of
/// `repo`, the tip only; the commit that the remote advertised for it.
fn fetch(checker: &Checker, repo: &Path, url: &str, tmp: &Path) -> Result<String, &'static str> {
    let run = |args: &[&str], failed: &'static str| checker.run(tmp, Some(repo), args, failed);
    let resolved = run(&["ls-remote", "--get-url", "--", url], UNRESOLVED)?;
    if String::from_utf8_lossy(&resolved.stdout).trim() != url {
        return Err(REWRITTEN);
    }
    let listed = run(&["ls-remote", "--", url, "refs/heads/main"], UNREACHABLE)?;
    let advertised = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .find_map(|line| {
            line.split_once('\t')
                .filter(|(_, name)| *name == "refs/heads/main")
                .map(|(commit, _)| commit.to_string())
        })
        .ok_or(NO_MAIN)?;
    let refspec = format!("+refs/heads/main:{REF}");
    run(
        &[
            "fetch",
            "-q",
            "--depth=1",
            "--no-tags",
            "--no-auto-gc",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
            url,
            &refspec,
        ],
        NOT_FETCHED,
    )?;
    Ok(advertised)
}

const NO_REPOSITORY: &str = "the cache repository could not be created";
const UNRESOLVED: &str = "git could not resolve the URL";
const REWRITTEN: &str = "the URL is rewritten by git configuration";
const UNREACHABLE: &str = "the repository could not be reached";
const NO_MAIN: &str = "the repository has no main branch";
const NOT_FETCHED: &str = "the main branch could not be fetched";
const CHANGED: &str = "the main branch changed while it was fetched";
