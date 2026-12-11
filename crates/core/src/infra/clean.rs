// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::build::pipeline;
use crate::infra::container::Podman;
use crate::infra::home::Home;
use crate::source::content;

#[derive(Debug, Clone, Copy, Default)]
pub struct CleanOptions {
    pub work: bool,
    pub dist: bool,
    pub cache: bool,
    pub all: bool,
    /// List what would go and how big it is, and remove nothing.
    pub dry_run: bool,
}

impl CleanOptions {
    pub fn any(&self) -> bool {
        self.work || self.dist || self.cache || self.all
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Removed {
    pub path: String,
    pub bytes: u64,
}

/// What `lunar clean` removed, or with `dry_run` would remove: `removed`
/// and `freed_bytes` then name what would go.
#[derive(Debug, Clone, Serialize)]
pub struct CleanReport {
    pub dry_run: bool,
    pub removed: Vec<Removed>,
    pub kept: Vec<String>,
    pub freed_bytes: u64,
}

/// Removes the tree `relative` of `home` and records it in `removed`; a
/// dry run only records it.
fn remove(home: &Home, relative: &str, dry_run: bool, removed: &mut Vec<Removed>) -> Result<()> {
    let path = home.join(relative)?;
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    let bytes = content::dir_size(&path);
    if !dry_run {
        home.remove_tree(relative)?;
    }
    removed.push(Removed {
        path: path.display().to_string(),
        bytes,
    });
    Ok(())
}

fn remove_children(
    home: &Home,
    relative: &str,
    dry_run: bool,
    removed: &mut Vec<Removed>,
) -> Result<()> {
    let dir = home.join(relative)?;
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        remove(home, &format!("{relative}/{name}"), dry_run, removed)?;
    }
    Ok(())
}

fn bare_repos(home: &Home) -> Result<Vec<PathBuf>> {
    let dir = home.join("cache/git")?;
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut repos: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "git"))
        .collect();
    repos.sort();
    Ok(repos)
}

fn remove_podman(
    home: &Home,
    podman: &Podman,
    dry_run: bool,
    removed: &mut Vec<Removed>,
) -> Result<()> {
    let storage = home.join("podman/storage")?;
    if !dry_run && storage.exists() {
        let unshared = podman
            .command()
            .arg("unshare")
            .args(["rm", "-rf"])
            .arg(&storage)
            .stdin(std::process::Stdio::null())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !unshared || storage.exists() {
            let reset = podman
                .command()
                .args(["system", "reset", "--force"])
                .stdin(std::process::Stdio::null())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !reset && storage.exists() {
                bail!(
                    "cannot remove {}: `podman unshare rm -rf` and `podman system reset` both failed (the storage holds files owned by subordinate uids)",
                    storage.display()
                );
            }
        }
    }
    remove(home, "podman", dry_run, removed)
}

pub fn clean(home: &Home, podman: &Podman, options: CleanOptions) -> Result<CleanReport> {
    if !options.any() {
        bail!("nothing to clean: pass --work, --dist, --cache or --all");
    }
    let dry_run = options.dry_run;
    let mut removed = Vec::new();
    if options.work || options.all {
        remove(home, "work", dry_run, &mut removed)?;
        remove_children(home, "tmp", dry_run, &mut removed)?;
        if !dry_run {
            pipeline::prune_worktrees(home, &bare_repos(home)?)?;
        }
    }
    if options.dist || options.all {
        remove(home, "dist", dry_run, &mut removed)?;
    }
    if options.cache || options.all {
        remove(home, "cache", dry_run, &mut removed)?;
        remove(home, "hostbin", dry_run, &mut removed)?;
    }
    if options.all {
        remove(home, "logs", dry_run, &mut removed)?;
        remove_podman(home, podman, dry_run, &mut removed)?;
    }
    let keys = home.join(pipeline::KEYS_DIR)?;
    let kept = if keys.is_dir() {
        vec![keys.display().to_string()]
    } else {
        Vec::new()
    };
    let freed_bytes = removed.iter().map(|r| r.bytes).sum();
    Ok(CleanReport {
        dry_run,
        removed,
        kept,
        freed_bytes,
    })
}
