// SPDX-License-Identifier: Apache-2.0
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::config::Ak3;
use crate::config::lock::{Lock, LockedAk3};
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::{self, Home};
use crate::infra::remote::{Fetcher, GitRef};
use crate::source::content::{self, TreeHash};

const COMMIT_DIR_LENGTH: usize = 12;

pub fn cache_relative(commit: &str) -> PathBuf {
    Path::new("cache")
        .join("ak3")
        .join(&commit[..commit.len().min(COMMIT_DIR_LENGTH)])
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedAk3 {
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    pub previous_commit: Option<String>,
    pub content_sha256: String,
    pub files: u64,
    pub bytes: u64,
    pub network: bool,
    pub seconds: f64,
    pub path: String,
}

fn locked_for<'a>(lock: &'a Lock, config: &Ak3) -> Option<&'a LockedAk3> {
    lock.ak3
        .as_ref()
        .filter(|entry| entry.repo == config.repo && entry.reference == config.reference)
}

fn is_commit(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

pub fn fetch(
    home: &Home,
    lock: &mut Lock,
    config: &Ak3,
    fetcher: &dyn Fetcher,
    update: bool,
) -> Result<FetchedAk3> {
    let started = Instant::now();
    let locked = locked_for(lock, config).cloned();
    let previous_commit = lock.ak3.as_ref().map(|entry| entry.commit.clone());
    let commit = match (&locked, update) {
        (Some(entry), false) => entry.commit.clone(),
        _ => {
            let reference = if is_commit(&config.reference) {
                GitRef::Commit(config.reference.clone())
            } else {
                GitRef::from_revision(&config.reference)
            };
            fetcher
                .resolve_ref(&config.repo, &reference)
                .map_err(|err| anyhow!(err))
                .with_context(|| {
                    format!("cannot resolve {} of {}", config.reference, config.repo)
                })?
        }
    };
    let relative = cache_relative(&commit);
    let target = home.join(&relative)?;
    let same_commit = locked.as_ref().filter(|entry| entry.commit == commit);
    let (hash, network) = if home.exists(&relative)? {
        crate::infra::progress::status(
            crate::infra::progress::Verb::Checking,
            &format!("AnyKernel3 {}", target.display()),
        );
        let hash = content::tree_hash(&target)?;
        if let Some(entry) = same_commit
            && entry.content_sha256 != hash.sha256
        {
            bail!(
                "ak3: content hash of {} is {} but lunar.lock has {}; delete the directory and fetch again",
                target.display(),
                hash.sha256,
                entry.content_sha256
            );
        }
        (hash, false)
    } else {
        let hash = download(home, config, &commit, &relative)?;
        if let Some(entry) = same_commit
            && entry.content_sha256 != hash.sha256
        {
            home.remove_tree(&relative)?;
            bail!(
                "ak3: downloaded content hash {} does not match lunar.lock ({}) for commit {commit}",
                hash.sha256,
                entry.content_sha256
            );
        }
        (hash, true)
    };
    lock.set_ak3(LockedAk3 {
        repo: config.repo.clone(),
        reference: config.reference.clone(),
        commit: commit.clone(),
        content_sha256: hash.sha256.clone(),
    });
    Ok(FetchedAk3 {
        repo: config.repo.clone(),
        reference: config.reference.clone(),
        commit,
        previous_commit,
        content_sha256: hash.sha256,
        files: hash.files,
        bytes: hash.bytes,
        network,
        seconds: started.elapsed().as_secs_f64(),
        path: target.display().to_string(),
    })
}

fn download(home: &Home, config: &Ak3, commit: &str, relative: &Path) -> Result<TreeHash> {
    let stage = format!(
        "cache/downloads/ak3-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    home.remove_tree(&stage)?;
    let tree = format!("{stage}/tree");
    home.create_dir_all(&tree)?;
    let outcome = shallow_checkout(home, config, commit, &home.join(&tree)?).and_then(|()| {
        let tree_dir = home.join(&tree)?;
        home::remove_tree(&tree_dir.join(".git"))?;
        let hash = content::tree_hash(&tree_dir)?;
        home.rename(&tree, relative)?;
        home::make_read_only(&home.join(relative)?)
            .with_context(|| format!("cannot make {} read-only", relative.display()))?;
        Ok(hash)
    });
    let _ = home.remove_tree(&stage);
    outcome
}

fn shallow_checkout(home: &Home, config: &Ak3, commit: &str, tree: &Path) -> Result<()> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("AnyKernel3 {commit} ({})", config.reference),
        |_| {
            let tmp = home.tmp_dir()?;
            crate::infra::progress::detail(&format!(
                "ak3: fetching {commit} ({}) from {}",
                config.reference, config.repo
            ));
            git::run_in(&tmp, tree, &["init", "-q"])?;
            git::run_in(
                &tmp,
                tree,
                &[
                    "-c",
                    "core.autocrlf=false",
                    "fetch",
                    "-q",
                    "--depth=1",
                    "--no-tags",
                    &config.repo,
                    commit,
                ],
            )?;
            git::run_in(
                &tmp,
                tree,
                &[
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "advice.detachedHead=false",
                    "checkout",
                    "-q",
                    "--detach",
                    "FETCH_HEAD",
                ],
            )?;
            let head = git::run_in(&tmp, tree, &["rev-parse", "HEAD"])?;
            if head != commit {
                bail!("ak3: fetched {head} but expected {commit}");
            }
            Ok(())
        },
    )
}

#[derive(Debug, Clone)]
pub struct Installed {
    pub dir: PathBuf,
    pub locked: LockedAk3,
}

pub fn installed(home: &Home, lock: &Lock, config: &Ak3) -> Result<Installed> {
    let locked = locked_for(lock, config).cloned().ok_or_else(|| {
        ConfigError::new(
            "lunar.lock has no [ak3] entry for the configured repo and ref; run `lunar ak3 fetch`",
        )
    })?;
    let relative = cache_relative(&locked.commit);
    if !home.exists(&relative)? {
        bail!(
            "AnyKernel3 {} is not in {}; run `lunar ak3 fetch`",
            locked.commit,
            home.join(&relative)?.display()
        );
    }
    let dir = home.join(&relative)?;
    let hash = content::tree_hash(&dir)?;
    if hash.sha256 != locked.content_sha256 {
        bail!(
            "ak3: content hash of {} is {} but lunar.lock has {}; delete the directory and run `lunar ak3 fetch`",
            dir.display(),
            hash.sha256,
            locked.content_sha256
        );
    }
    Ok(Installed { dir, locked })
}

pub fn ensure(
    home: &Home,
    project_root: &Path,
    config: &Ak3,
    fetcher: &dyn Fetcher,
) -> Result<Installed> {
    let mut lock = Lock::load(project_root)?;
    let result = fetch(home, &mut lock, config, fetcher, false);
    lock.save(project_root)?;
    result?;
    installed(home, &lock, config)
}
