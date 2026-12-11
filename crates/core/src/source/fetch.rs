// SPDX-License-Identifier: Apache-2.0
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::config::lock::{Lock, LockedSource};
use crate::config::{Repo, Source, is_identifier};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt, ResultExt};
use crate::infra::git;
use crate::infra::home::Home;
use crate::infra::progress::{self, Verb};
use crate::infra::remote::Fetcher;
use crate::source;
use crate::source::content;

pub fn repo_key(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let url = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    url.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn bare_repo_path(url: &str) -> PathBuf {
    Path::new("cache")
        .join("git")
        .join(format!("{}.git", repo_key(url)))
}

pub fn worktree_path(build_id: &str) -> PathBuf {
    Path::new(crate::infra::home::WORK_DIR)
        .join(build_id)
        .join("src")
}

fn git_url(source: &Source) -> Result<&str, ConfigError> {
    match &source.repo {
        Repo::Git { url, .. } => Ok(url),
        other => Err(ConfigError::new(format!(
            "fetching sources of kind = \"{}\" is not supported yet (source {})",
            other.kind().as_str(),
            source.id
        ))
        .with_hint("choose a git source to fetch")),
    }
}

pub fn resolve_tag(source: &Source, tag: Option<&str>, fetcher: &dyn Fetcher) -> Result<String> {
    git_url(source)?;
    match tag {
        Some(tag) => {
            source::validate_tag(source, tag)?;
            Ok(tag.to_string())
        }
        None => source::list_tags(source, fetcher)?
            .pop()
            .ok_or_else(|| anyhow!("source {} has no release tags", source.id))
            .coded(
                ErrorDetails::new("source.tag_not_found")
                    .hint("check this source's release tags and repo.tag_glob")
                    .next(format!("lunar sources tags {}", source.id)),
            ),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedSource {
    pub id: String,
    pub url: String,
    pub tag: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    pub bare_repo: String,
    pub bare_repo_bytes: u64,
    pub network: bool,
    pub seconds: f64,
}

pub fn fetch_source(
    home: &Home,
    lock: &mut Lock,
    source: &Source,
    tag: &str,
) -> Result<FetchedSource> {
    let url = git_url(source)?;
    source::validate_tag(source, tag)?;
    let started = Instant::now();
    let tmp = home.tmp_dir()?;
    let relative = bare_repo_path(url);
    let bare = home.join(&relative)?;
    let bare_str = bare.to_string_lossy().into_owned();
    if !bare.join("HEAD").is_file() {
        home.create_dir_all(&relative)?;
        git::run(&tmp, &["init", "--bare", "-q", &bare_str])?;
    }
    let reference = format!("refs/tags/{tag}");
    let peeled = format!("{reference}^{{commit}}");
    let local = git::run(
        &tmp,
        &[
            "--git-dir",
            &bare_str,
            "rev-parse",
            "--verify",
            "-q",
            &peeled,
        ],
    )
    .ok();
    let mut network = false;
    let commit = match local {
        Some(commit) => commit,
        None => {
            let refspec = format!("{reference}:{reference}");
            let object = format!("{} {reference}", source.id);
            progress::step(Verb::Fetching, &object, |step| {
                progress::detail(&format!("from {url}"));
                let args = [
                    "--git-dir",
                    &bare_str,
                    "fetch",
                    "--progress",
                    "--depth=1",
                    "--no-tags",
                    url,
                    &refspec,
                ];
                git::run_progress(&tmp, &args, step).coded(
                    ErrorDetails::new("network.fetch_failed")
                        .hint("check remote access and that the requested tag exists, then retry")
                        .next(format!("lunar sources tags {}", source.id))
                        .next(format!("lunar fetch {} --tag {tag}", source.id)),
                )
            })?;
            network = true;
            git::run(
                &tmp,
                &["--git-dir", &bare_str, "rev-parse", "--verify", &peeled],
            )?
        }
    };
    if let Some(entry) = lock.source(&source.id, &reference)
        && entry.commit != commit
    {
        return Err(anyhow!(
            "{}: {reference} resolves to {commit} but lunar.lock has {}",
            source.id,
            entry.commit
        )
        .coded(
            ErrorDetails::new("source.lock_mismatch")
                .at(crate::infra::error::location(
                    "lunar.lock",
                    None,
                    Some("source"),
                ))
                .hint(
                    "verify the upstream tag and restore the intended source lock before retrying",
                )
                .next(format!("lunar sources show {}", source.id)),
        ));
    }
    lock.set_source(LockedSource {
        id: source.id.clone(),
        reference: reference.clone(),
        commit: commit.clone(),
    });
    Ok(FetchedSource {
        id: source.id.clone(),
        url: url.to_string(),
        tag: tag.to_string(),
        reference,
        commit,
        bare_repo: bare.display().to_string(),
        bare_repo_bytes: content::dir_size(&bare),
        network,
        seconds: started.elapsed().as_secs_f64(),
    })
}

/// A build ID is identifiers joined by `+`: a profile in a subdirectory of
/// `profiles/` writes `+` for each `/` of its name (`test+sched-base-...`).
fn is_build_id(build_id: &str) -> bool {
    build_id.split('+').all(is_identifier)
}

fn check_build_id(build_id: &str) -> Result<()> {
    if is_build_id(build_id) {
        Ok(())
    } else {
        Err(anyhow!(
            "invalid build id {build_id:?} (use letters, digits, '-', '_' and '.', and '+' between parts)"
        )
        .coded(ErrorDetails::default().hint(
            "use a build ID of letters, digits, hyphens, underscores and dots, with a plus sign only between two parts",
        )))
    }
}

pub fn create_worktree(home: &Home, source: &Source, tag: &str, build_id: &str) -> Result<PathBuf> {
    check_build_id(build_id)?;
    let url = git_url(source)?;
    source::validate_tag(source, tag)?;
    let tmp = home.tmp_dir()?;
    let bare = home.join(bare_repo_path(url))?;
    let bare_str = bare.to_string_lossy().into_owned();
    let peeled = format!("refs/tags/{tag}^{{commit}}");
    let commit = git::run(
        &tmp,
        &[
            "--git-dir",
            &bare_str,
            "rev-parse",
            "--verify",
            "-q",
            &peeled,
        ],
    )
    .with_context(|| {
        format!(
            "tag {tag} is not in {}; run `lunar fetch {} --tag {tag}` first",
            bare.display(),
            source.id
        )
    })
    .coded(
        ErrorDetails::new("source.tag_not_found")
            .hint("fetch the requested source tag before creating its work tree")
            .next(format!("lunar fetch {} --tag {tag}", source.id)),
    )?;
    let relative = worktree_path(build_id);
    let path = home.join(&relative)?;
    if path.exists() {
        bail!("work tree {} already exists", path.display());
    }
    home.create_dir_all(relative.parent().expect("worktree path has a parent"))?;
    let path_str = path.to_string_lossy().into_owned();
    git::run(
        &tmp,
        &[
            "--git-dir",
            &bare_str,
            "worktree",
            "add",
            "-q",
            "--detach",
            &path_str,
            &commit,
        ],
    )?;
    Ok(path)
}

pub fn remove_worktree(home: &Home, source: &Source, build_id: &str) -> Result<()> {
    check_build_id(build_id)?;
    let url = git_url(source)?;
    let tmp = home.tmp_dir()?;
    let bare = home.join(bare_repo_path(url))?;
    let bare_str = bare.to_string_lossy().into_owned();
    let path = home.join(worktree_path(build_id))?;
    if path.exists() {
        let path_str = path.to_string_lossy().into_owned();
        git::run(
            &tmp,
            &[
                "--git-dir",
                &bare_str,
                "worktree",
                "remove",
                "--force",
                &path_str,
            ],
        )?;
    }
    if bare.join("HEAD").is_file() {
        git::run(&tmp, &["--git-dir", &bare_str, "worktree", "prune"])?;
    }
    home.remove_tree(Path::new("work").join(build_id))
}

#[cfg(test)]
mod tests {
    use super::is_build_id;

    #[test]
    fn build_ids_of_profiles_in_subdirectories_are_valid() {
        assert!(is_build_id(
            "gki-android16-6.12-nightly.20261207-20261207T183000Z"
        ));
        assert!(is_build_id(
            "test+gki-android16-6.12-walt-module-nightly.20261207-20261207T183000Z"
        ));
        assert!(is_build_id("a+b+c"));
    }

    #[test]
    fn build_ids_without_a_part_between_plus_signs_are_invalid() {
        for id in ["", "+a", "a+", "a++b", "a+.b", "a+-b", "a/b", "../a", "a b"] {
            assert!(!is_build_id(id), "{id:?}");
        }
    }
}
