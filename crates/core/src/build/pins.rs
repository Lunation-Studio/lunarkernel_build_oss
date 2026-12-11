// SPDX-License-Identifier: Apache-2.0
//! The `pins` section of `lunar check --all`: every commit that lunar.lock
//! pins from a ref must still be reachable from that ref. The project's
//! private repositories may have no branch protection, so a force push or a
//! deleted branch would leave a pin that a fresh clone cannot fetch.
//!
//! Checked: each `external` (from its `ref`), each `vendor` (the `lunar`
//! vendor from `refs/heads/main`, a vendor locked per KMI branch from its
//! `ref`). A tag must peel to the pinned commit
//! (`git ls-remote`); a branch's tip must be the commit or have it as an
//! ancestor, which a fetch of the branch without blobs or trees into a
//! temporary repository shows, once per URL and branch. Kernel sources and
//! toolchains are pinned by upstream tags and content hashes and are not
//! checked here.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::lock::Lock;
use crate::infra::git;
use crate::infra::home::remove_tree;

/// One pinned commit and the ref it was taken from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// Where the pin is written: `lunar.lock vendor lunar`.
    pub at: String,
    pub url: String,
    /// A full ref (`refs/heads/...`, `refs/tags/...`) or a commit.
    pub reference: String,
    pub commit: String,
}

/// What the check found for a pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The ref names the commit.
    Ok,
    /// The commit is an ancestor of the branch's tip.
    Behind,
    /// The ref does not reach the commit; why.
    Unreachable(String),
    /// The remote could not be read; why.
    Unreadable(String),
}

impl State {
    pub fn ok(&self) -> bool {
        matches!(self, State::Ok | State::Behind)
    }
}

/// `git@github.com:owner/name.git` as `https://github.com/owner/name.git`,
/// so that a CI token rewrite of the HTTPS URL applies; anything else as it
/// is.
fn https(url: &str) -> String {
    match url.strip_prefix("git@github.com:") {
        Some(path) => format!("https://github.com/{path}"),
        None => url.to_string(),
    }
}

/// The pins of `lock`, in lock order: externals, then vendors (each vendor
/// locked at one commit is pinned to the `main` of its URL).
pub fn pins(
    lock: &Lock,
    project: &crate::config::ProjectConfig,
) -> Result<Vec<Pin>, crate::infra::error::ConfigError> {
    let mut out = Vec::new();
    for entry in &lock.externals {
        out.push(Pin {
            at: format!("lunar.lock external {}", entry.id),
            url: entry.url.clone(),
            reference: entry.reference.clone(),
            commit: entry.commit.clone(),
        });
    }
    for entry in &lock.vendors {
        // A row of the other kind than lunar.toml's entry (or of an entry
        // that is gone) is stale: `lunar vendor lock` replaces it.
        if entry.branch.is_some() {
            entry.branch_declaration(project)?;
        } else {
            entry.single_declaration(project)?;
        }
        out.push(Pin {
            at: format!(
                "lunar.lock vendor {}",
                crate::config::lock::vendor_name(entry)
            ),
            url: https(&entry.url),
            reference: entry.locked_ref(),
            commit: entry.commit.clone(),
        });
    }
    Ok(out)
}

/// Whether git can be started.
pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// What a remote ref resolves to, once per URL and ref.
enum Tip {
    Missing,
    /// A tag (peeled) or another ref that is not a branch.
    Commit(String),
    /// A branch: its tip as fetched and the local ref it was fetched into.
    Branch(String, String),
    Unreadable(String),
}

/// The commit `reference` names on `url` (a tag peeled), `None` when the
/// remote has no such ref.
fn advertised(tmp: &Path, url: &str, reference: &str) -> anyhow::Result<Option<String>> {
    let peeled = format!("{reference}^{{}}");
    let text = git::run(tmp, &["ls-remote", "--", url, reference, &peeled])?;
    let mut refs = BTreeMap::new();
    for line in text.lines() {
        if let Some((commit, name)) = line.split_once('\t') {
            refs.insert(name.to_string(), commit.to_string());
        }
    }
    Ok(refs.get(&peeled).or_else(|| refs.get(reference)).cloned())
}

/// Checks every pin of `pins`, fetching into a temporary repository below
/// `tmp`.
pub fn check(tmp: &Path, pins: &[Pin]) -> anyhow::Result<Vec<(Pin, State)>> {
    let scratch = Scratch::new(tmp)?;
    let repo = scratch.0.join("repo.git");
    let repo_str = repo.to_string_lossy().into_owned();
    git::run(tmp, &["init", "-q", "--bare", &repo_str])?;
    // Newer git maintains a repository in the background after a fetch; it
    // would still be writing while the scratch directory is removed.
    for (key, value) in [
        ("maintenance.auto", "false"),
        ("gc.auto", "0"),
        ("fetch.writeCommitGraph", "false"),
    ] {
        git::run_in(tmp, &repo, &["config", key, value])?;
    }
    let mut tips: BTreeMap<(String, String), Tip> = BTreeMap::new();
    let mut out = Vec::new();
    for pin in pins {
        let commit = pin.commit.to_ascii_lowercase();
        if !pin.reference.starts_with("refs/") {
            // Pinned to a commit: nothing moves it.
            let state = if pin.reference.eq_ignore_ascii_case(&commit) {
                State::Ok
            } else {
                State::Unreachable(format!("ref {} is not the pinned commit", pin.reference))
            };
            out.push((pin.clone(), state));
            continue;
        }
        let key = (pin.url.clone(), pin.reference.clone());
        if !tips.contains_key(&key) {
            let tip = match advertised(tmp, &pin.url, &pin.reference) {
                Err(err) => Tip::Unreadable(format!("{err:#}")),
                Ok(None) => Tip::Missing,
                Ok(Some(_)) if pin.reference.starts_with("refs/heads/") => {
                    let local = format!("refs/pins/{}", tips.len());
                    // The tip is what the fetch brought, not what ls-remote
                    // advertised: a push between the two moves it.
                    let fetched = git::run_in(
                        tmp,
                        &repo,
                        &[
                            "fetch",
                            "-q",
                            "--no-tags",
                            "--filter=tree:0",
                            "--",
                            &pin.url,
                            &format!("+{}:{local}", pin.reference),
                        ],
                    )
                    .and_then(|_| {
                        git::run_in(
                            tmp,
                            &repo,
                            &["rev-parse", "--verify", &format!("{local}^{{commit}}")],
                        )
                    });
                    match fetched {
                        Ok(head) => Tip::Branch(head, local),
                        Err(err) => Tip::Unreadable(format!("{err:#}")),
                    }
                }
                Ok(Some(head)) => Tip::Commit(head),
            };
            tips.insert(key.clone(), tip);
        }
        let state = match &tips[&key] {
            Tip::Unreadable(reason) => State::Unreadable(reason.clone()),
            Tip::Missing => State::Unreachable(format!("{} does not exist", pin.reference)),
            Tip::Commit(head) if head.eq_ignore_ascii_case(&commit) => State::Ok,
            Tip::Commit(head) => State::Unreachable(format!(
                "{} is {head}, not the pinned commit",
                pin.reference
            )),
            Tip::Branch(head, _) if head.eq_ignore_ascii_case(&commit) => State::Ok,
            Tip::Branch(head, local) => {
                if is_ancestor(tmp, &repo, &commit, local) {
                    State::Behind
                } else {
                    State::Unreachable(format!("not on {} (tip {head})", pin.reference))
                }
            }
        };
        out.push((pin.clone(), state));
    }
    Ok(out)
}

/// Whether `commit` is an ancestor of `local` in `repo`; a commit the
/// repository does not have is not.
fn is_ancestor(tmp: &Path, repo: &Path, commit: &str, local: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", commit, local])
        .env("TMPDIR", tmp)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// A new directory below `tmp`, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tmp: &Path) -> anyhow::Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = tmp.join(format!("pins-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.org")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.org")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// The cases of the script this section replaced, with its verdicts: a
    /// branch at the pin or ahead of it passes; a deleted branch, a branch
    /// forced past the pin, a moved tag and a commit ref that is not the
    /// pin fail; a remote that cannot be read is told apart.
    #[test]
    fn pins_are_judged_as_the_pins_script_judged_them() {
        let dir = std::env::temp_dir().join(format!("lunar-pins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let a = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "b"]);
        let b = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["tag", "v1"]);
        git(&work, &["tag", "-a", "v2", "-m", "v2"]);
        git(&work, &["checkout", "-q", "-b", "gone"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "g"]);
        let g = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-q", "-b", "forced", &a]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "f"]);
        let f = git(&work, &["rev-parse", "HEAD"]);
        let remote = dir.join("remote.git");
        git(
            &dir,
            &["clone", "-q", "--bare", "work", remote.to_str().unwrap()],
        );
        git(&remote, &["branch", "-q", "-D", "gone"]);
        git(&remote, &["update-ref", "refs/heads/forced", &a]);
        git(&remote, &["tag", "-f", "v1", &a]);
        let url = remote.to_string_lossy().into_owned();
        let pin = |at: &str, reference: &str, commit: &str| Pin {
            at: at.to_string(),
            url: url.clone(),
            reference: reference.to_string(),
            commit: commit.to_string(),
        };
        // The unreadable remote comes first: the pins after it are still
        // checked.
        let mut found = vec![Pin {
            at: "unreadable".to_string(),
            url: dir.join("missing.git").to_string_lossy().into_owned(),
            reference: "refs/heads/main".to_string(),
            commit: b.clone(),
        }];
        found.extend([
            pin("tip", "refs/heads/main", &b),
            pin("behind", "refs/heads/main", &a),
            pin("deleted", "refs/heads/gone", &g),
            pin("forced", "refs/heads/forced", &f),
            pin("tagok", "refs/tags/v2", &b),
            pin("tagmoved", "refs/tags/v1", &b),
            pin("commitref", &a, &b),
            pin("uppercase", "refs/heads/main", &b.to_ascii_uppercase()),
        ]);
        let tmp = dir.join("tmp");
        fs::create_dir_all(&tmp).unwrap();
        let checked = check(&tmp, &found).unwrap();
        assert_eq!(checked.len(), found.len());
        let verdicts: Vec<(String, State)> = checked
            .into_iter()
            .map(|(pin, state)| (pin.at, state))
            .collect();
        let expect = |at: &str| {
            verdicts
                .iter()
                .find(|(name, _)| name == at)
                .map(|(_, state)| state.clone())
                .unwrap()
        };
        assert_eq!(expect("tip"), State::Ok);
        assert_eq!(expect("uppercase"), State::Ok);
        assert_eq!(expect("behind"), State::Behind);
        assert_eq!(
            expect("deleted"),
            State::Unreachable("refs/heads/gone does not exist".to_string())
        );
        assert_eq!(
            expect("forced"),
            State::Unreachable(format!("not on refs/heads/forced (tip {a})"))
        );
        assert_eq!(expect("tagok"), State::Ok);
        assert_eq!(
            expect("tagmoved"),
            State::Unreachable(format!("refs/tags/v1 is {a}, not the pinned commit"))
        );
        assert_eq!(
            expect("commitref"),
            State::Unreachable(format!("ref {a} is not the pinned commit"))
        );
        assert!(matches!(expect("unreadable"), State::Unreadable(_)));
        // The temporary repository is gone.
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vendor_locked_per_kmi_branch_is_pinned_from_its_ref() {
        let commit = "abcdef0123456789abcdef0123456789abcdef01";
        let lunar = crate::config::lock::LockedVendor {
            id: "lunar".to_string(),
            url: "https://example.com/v".to_string(),
            commit: commit.to_string(),
            from: crate::config::lock::FROM_PROJECT.to_string(),
            branch: None,
            reference: None,
            tag: None,
        };
        let qcom = crate::config::lock::LockedVendor {
            id: "qcom".to_string(),
            url: "https://example.com/q".to_string(),
            branch: Some("android14-6.1".to_string()),
            reference: Some("refs/heads/lunar/android14-6.1".to_string()),
            ..lunar.clone()
        };
        let lock = Lock {
            vendors: vec![lunar, qcom],
            ..Lock::default()
        };
        let mut project: crate::config::ProjectConfig = toml::from_str(include_str!(
            "../../../../tests/fixtures/project/lunar.toml"
        ))
        .unwrap();
        project
            .vendors
            .iter_mut()
            .find(|v| v.id == "qcom")
            .unwrap()
            .url = "https://example.com/q".to_string();
        let found: Vec<(String, String)> = pins(&lock, &project)
            .unwrap()
            .into_iter()
            .map(|p| (p.at, p.reference))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "lunar.lock vendor lunar".to_string(),
                    "refs/heads/main".to_string()
                ),
                (
                    "lunar.lock vendor qcom@android14-6.1".to_string(),
                    "refs/heads/lunar/android14-6.1".to_string()
                ),
            ]
        );
    }

    #[test]
    fn github_ssh_urls_are_read_over_https() {
        assert_eq!(
            https("git@github.com:org/repo.git"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(https("https://example.org/x"), "https://example.org/x");
    }
}
