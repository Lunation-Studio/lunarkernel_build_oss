// SPDX-License-Identifier: Apache-2.0
//! External git inputs (`external` in lunar.toml): repositories a
//! vendor module group builds from, such as the msm kernel tree and the
//! data drivers of CodeLinaro. Each is locked by commit in
//! lunar.lock (`lunar external lock`), fetched shallowly into a bare
//! repository in `LUNAR_HOME/cache/external/` and exported with `git
//! archive` into a build's work directory. An external with a `path` is one
//! directory of its repository: the export holds only that directory, and
//! externals of the same url share one bare repository
//! (`cache/external/@<url>/`, the others `cache/external/<id>/`). A commit
//! that does not match the lock is an error; nothing here changes the lock
//! except [`lock`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::config::External;
use crate::config::lock::{FROM_PROJECT, Lock, LockedExternal};
use crate::infra::error::ConfigError;
use crate::infra::git;
use crate::infra::home::Home;
use crate::infra::remote::{Fetcher, GitRef};

pub const CACHE_DIR: &str = "cache/external";

/// The bare repository of an external, relative to LUNAR_HOME: per id, or
/// per url for externals with a `path` (several directories of one
/// repository are fetched once).
pub fn cache_relative(external: &External) -> PathBuf {
    match external.path {
        None => Path::new(CACHE_DIR).join(&external.id),
        Some(_) => Path::new(CACHE_DIR).join(url_key(&external.url)),
    }
}

/// `@` and the url without its scheme and `.git`, lower-case, with every
/// character other than a letter, digit, '.', '_' or '-' replaced by '_'
/// (`@git.example.com_src-qcom`). External
/// ids cannot start with '@', so the two kinds of cache never collide.
fn url_key(url: &str) -> String {
    let bare = url.strip_prefix("https://").unwrap_or(url);
    let bare = bare.strip_suffix(".git").unwrap_or(bare);
    let name: String = bare
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect();
    format!("@{name}")
}

/// A fetched external: where its commit is and which directory of it the
/// build uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalTree {
    pub bare: PathBuf,
    pub commit: String,
    pub path: Option<String>,
}

impl ExternalTree {
    pub fn new(bare: PathBuf, commit: String, external: &External) -> Self {
        Self {
            bare,
            commit,
            path: external.path.clone(),
        }
    }

    /// The commit, plus the directory when there is one: a cache key for
    /// the exported tree.
    pub fn key(&self) -> String {
        match &self.path {
            None => self.commit.clone(),
            Some(path) => format!("{}-{}", self.commit, path.replace('/', "_")),
        }
    }

    /// Writes the tree (or its directory) into `dest`; see [`export`].
    pub fn export(&self, tmp: &Path, dest: &Path) -> Result<()> {
        export(tmp, &self.bare, &self.commit, self.path.as_deref(), dest)
    }
}

/// Finds the declaration of `id`.
pub fn declared<'a>(externals: &'a [External], id: &str) -> Result<&'a External, ConfigError> {
    externals.iter().find(|e| e.id == id).ok_or_else(|| {
        ConfigError::new(format!(
            "external {id} is not declared in lunar.toml (`external`)"
        ))
    })
}

/// The locked commit of `external`, which must be locked for its current
/// url and ref.
pub fn locked_commit(lock: &Lock, external: &External) -> Result<String, ConfigError> {
    match lock.external(&external.id) {
        Some(entry) if entry.url == external.url && entry.reference == external.reference => {
            Ok(entry.commit.clone())
        }
        Some(entry) => Err(ConfigError::new(format!(
            "external {}: lunar.lock has {} {} but lunar.toml says {} {}; run `lunar external lock {}`",
            external.id, entry.url, entry.reference, external.url, external.reference, external.id
        ))),
        None => Err(ConfigError::new(format!(
            "external {} is not locked; run `lunar external lock {}`",
            external.id, external.id
        ))),
    }
}

fn selected<'a>(externals: &'a [External], ids: &[String]) -> Result<Vec<&'a External>> {
    if ids.is_empty() {
        return Ok(externals.iter().collect());
    }
    ids.iter()
        .map(|id| declared(externals, id).map_err(Into::into))
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct LockedReport {
    pub id: String,
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    pub previous_commit: Option<String>,
}

/// Resolves the refs of `ids` (all externals when empty) and writes the
/// commits into `lock`.
pub fn lock(
    lock: &mut Lock,
    externals: &[External],
    ids: &[String],
    fetcher: &dyn Fetcher,
) -> Result<Vec<LockedReport>> {
    let mut reports = Vec::new();
    // Externals of one repository and ref lock to the same commit.
    let mut resolved: BTreeMap<(String, String), String> = BTreeMap::new();
    for external in selected(externals, ids)? {
        let key = (external.url.clone(), external.reference.clone());
        let commit = match resolved.get(&key) {
            Some(commit) => commit.clone(),
            None => {
                crate::infra::progress::detail(&format!("from {}", external.url));
                let reference = GitRef::from_revision(&external.reference);
                let commit = crate::infra::progress::step(
                    crate::infra::progress::Verb::Fetching,
                    &format!("external {} {}", external.id, external.reference),
                    |_| {
                        fetcher
                            .resolve_ref(&external.url, &reference)
                            .map_err(|err| anyhow!(err))
                            .with_context(|| {
                                format!(
                                    "external {}: cannot resolve {} of {}",
                                    external.id, external.reference, external.url
                                )
                            })
                    },
                )?;
                resolved.insert(key, commit.clone());
                commit
            }
        };
        let previous_commit = lock.external(&external.id).map(|e| e.commit.clone());
        lock.set_external(LockedExternal {
            id: external.id.clone(),
            url: external.url.clone(),
            reference: external.reference.clone(),
            commit: commit.clone(),
            from: FROM_PROJECT.to_string(),
        });
        reports.push(LockedReport {
            id: external.id.clone(),
            url: external.url.clone(),
            reference: external.reference.clone(),
            commit,
            previous_commit,
        });
    }
    Ok(reports)
}

/// Drops the externals that lunar.toml declared (`from` project) and no
/// longer declares, so that no stale pin stays behind; the IDs dropped.
pub fn drop_undeclared(lock: &mut Lock, externals: &[External]) -> Vec<String> {
    let stale =
        |e: &LockedExternal| e.from == FROM_PROJECT && !externals.iter().any(|x| x.id == e.id);
    let dropped = lock
        .externals
        .iter()
        .filter(|e| stale(e))
        .map(|e| e.id.clone())
        .collect();
    lock.externals.retain(|e| !stale(e));
    dropped
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownExternal {
    pub id: String,
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    /// The locked commit; `None` when not locked or locked for another url
    /// or ref.
    pub commit: Option<String>,
    pub fetched: bool,
    /// The bare repository.
    pub path: String,
    /// The directory of the repository the build uses (`path` in lunar.toml).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
}

pub fn show(home: &Home, lock: &Lock, externals: &[External]) -> Result<Vec<ShownExternal>> {
    let tmp = home.tmp_dir()?;
    let mut shown = Vec::new();
    for external in externals {
        let commit = locked_commit(lock, external).ok();
        let path = home.join(cache_relative(external))?;
        let fetched = match &commit {
            Some(commit) => has_commit(&tmp, &path, commit),
            None => false,
        };
        shown.push(ShownExternal {
            id: external.id.clone(),
            url: external.url.clone(),
            reference: external.reference.clone(),
            commit,
            fetched,
            path: path.display().to_string(),
            subdir: external.path.clone(),
        });
    }
    Ok(shown)
}

pub(crate) fn has_commit(tmp: &Path, bare: &Path, commit: &str) -> bool {
    bare.join("HEAD").is_file()
        && git::run_in(
            tmp,
            bare,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("{commit}^{{commit}}"),
            ],
        )
        .is_ok_and(|found| found == commit)
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedExternal {
    pub id: String,
    pub commit: String,
    pub network: bool,
    pub seconds: f64,
    pub path: String,
}

/// Fetches the locked commit of `external` if its bare repository lacks it.
pub fn ensure(home: &Home, lock: &Lock, external: &External) -> Result<FetchedExternal> {
    let started = Instant::now();
    let commit = locked_commit(lock, external)?;
    let tmp = home.tmp_dir()?;
    let relative = cache_relative(external);
    let bare = home.join(&relative)?;
    if has_commit(&tmp, &bare, &commit) {
        return Ok(FetchedExternal {
            id: external.id.clone(),
            commit,
            network: false,
            seconds: started.elapsed().as_secs_f64(),
            path: bare.display().to_string(),
        });
    }
    if !bare.join("HEAD").is_file() {
        home.create_dir_all(&relative)?;
        git::run_in(&tmp, &bare, &["init", "-q", "--bare"])?;
    }
    crate::infra::progress::detail(&format!("from {}", external.url));
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("external {} {commit} ({})", external.id, external.reference),
        |_| {
            let by_commit = git::run_in(
                &tmp,
                &bare,
                &[
                    "fetch",
                    "-q",
                    "--depth=1",
                    "--no-tags",
                    &external.url,
                    &format!("{commit}:refs/lunar/{commit}"),
                ],
            );
            if by_commit.is_err() {
                // Servers that do not serve unadvertised commits: fetch the ref.
                git::run_in(
                    &tmp,
                    &bare,
                    &[
                        "fetch",
                        "-q",
                        "--depth=1",
                        "--no-tags",
                        &external.url,
                        &format!("+{}:refs/lunar/fetched", external.reference),
                    ],
                )
                .with_context(|| {
                    format!("external {}: cannot fetch {}", external.id, external.url)
                })?;
                if has_commit(&tmp, &bare, &commit) {
                    git::run_in(
                        &tmp,
                        &bare,
                        &["update-ref", &format!("refs/lunar/{commit}"), &commit],
                    )?;
                }
            }
            if !has_commit(&tmp, &bare, &commit) {
                bail!(
                    "external {}: {} {} does not contain the locked commit {commit}; the ref moved? run `lunar external lock {}` to lock the new commit",
                    external.id,
                    external.url,
                    external.reference,
                    external.id
                );
            }
            Ok::<(), anyhow::Error>(())
        },
    )?;
    Ok(FetchedExternal {
        id: external.id.clone(),
        commit,
        network: true,
        seconds: started.elapsed().as_secs_f64(),
        path: bare.display().to_string(),
    })
}

/// Fetches `ids` (all externals when empty).
pub fn fetch(
    home: &Home,
    lock: &Lock,
    externals: &[External],
    ids: &[String],
) -> Result<Vec<FetchedExternal>> {
    selected(externals, ids)?
        .into_iter()
        .map(|external| ensure(home, lock, external))
        .collect()
}

/// Writes the tree of `commit` of the bare repository `bare` into `dest`,
/// which must not exist yet (symbolic links are kept). With `subdir`, only
/// that directory of the tree, as the top of `dest`; the files keep the
/// commit time as their modification time, as without `subdir`.
pub fn export(
    tmp: &Path,
    bare: &Path,
    commit: &str,
    subdir: Option<&str>,
    dest: &Path,
) -> Result<()> {
    if dest.exists() {
        bail!("{} already exists", dest.display());
    }
    if let Some(dir) = subdir {
        let kind = git::locked_output(tmp, bare, &["cat-file", "-t", &format!("{commit}:{dir}")])
            .with_context(|| format!("{commit} of {} has no {dir}", bare.display()))?;
        let kind = String::from_utf8_lossy(&kind);
        let kind = kind.trim();
        if kind != "tree" {
            bail!(
                "{dir} of {commit} in {} is a {kind}, not a directory",
                bare.display()
            );
        }
    }
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", dest.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let stage = parent.join(format!(
        ".{}.partial",
        dest.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    if stage.exists() {
        fs::remove_dir_all(&stage).with_context(|| format!("cannot remove {}", stage.display()))?;
    }
    fs::create_dir_all(&stage).with_context(|| format!("cannot create {}", stage.display()))?;
    let mut archive_args = vec!["archive", "--format=tar", commit];
    let mut untar = Command::new("tar");
    untar.arg("-x").arg("-C").arg(&stage);
    if let Some(dir) = subdir {
        archive_args.extend(["--", dir]);
        untar.arg(format!("--strip-components={}", dir.split('/').count()));
    }
    let mut archive = git::locked_command(tmp, bare, &archive_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git archive")?;
    let stdout = archive.stdout.take().expect("piped stdout");
    let untar = untar
        .stdin(stdout)
        .stderr(Stdio::piped())
        .output()
        .context("cannot run tar")?;
    let archived = archive.wait_with_output().context("git archive failed")?;
    if !archived.status.success() {
        bail!(
            "git archive {commit} of {} failed: {}",
            bare.display(),
            String::from_utf8_lossy(&archived.stderr).trim()
        );
    }
    if !untar.status.success() {
        bail!(
            "unpacking {commit} into {} failed: {}",
            stage.display(),
            String::from_utf8_lossy(&untar.stderr).trim()
        );
    }
    fs::rename(&stage, dest)
        .with_context(|| format!("cannot rename {} to {}", stage.display(), dest.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "84905449098b147a0fe8a13a9ab0485db25841ed";

    fn external(id: &str) -> External {
        External {
            id: id.to_string(),
            url: format!("https://example.com/{id}.git"),
            reference: "refs/tags/t".to_string(),
            path: None,
        }
    }

    #[test]
    fn locked_commit_needs_the_same_url_and_ref() {
        let mut lock = Lock::default();
        let msm = external("msm");
        assert!(
            locked_commit(&lock, &msm)
                .unwrap_err()
                .to_string()
                .contains("is not locked")
        );
        lock.set_external(LockedExternal {
            id: "msm".to_string(),
            url: msm.url.clone(),
            reference: msm.reference.clone(),
            commit: SHA.to_string(),
            from: crate::config::lock::FROM_PROJECT.to_string(),
        });
        assert_eq!(locked_commit(&lock, &msm).unwrap(), SHA);
        let moved = External {
            reference: "refs/tags/u".to_string(),
            ..msm
        };
        let err = locked_commit(&lock, &moved).unwrap_err().to_string();
        assert!(err.contains("run `lunar external lock msm`"), "{err}");
    }

    #[test]
    fn unknown_ids_are_errors() {
        let all = [external("a"), external("b")];
        assert_eq!(selected(&all, &[]).unwrap().len(), 2);
        assert_eq!(selected(&all, &["b".to_string()]).unwrap()[0].id, "b");
        assert!(selected(&all, &["c".to_string()]).is_err());
    }

    #[test]
    fn export_writes_the_tree_of_a_commit() {
        let dir = std::env::temp_dir().join(format!("lunar-external-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let work = dir.join("work");
        fs::create_dir_all(work.join("sub")).unwrap();
        fs::write(work.join("sub/a.c"), "int a;\n").unwrap();
        std::os::unix::fs::symlink("sub", work.join("link")).unwrap();
        let git = |args: &[&str]| git::run_in(&dir, &work, args).unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "t",
        ]);
        let commit = git(&["rev-parse", "HEAD"]);
        let dest = dir.join("out/tree");
        export(&dir, &work, &commit, None, &dest).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("sub/a.c")).unwrap(),
            "int a;\n"
        );
        assert!(dest.join("link").symlink_metadata().unwrap().is_symlink());
        assert!(export(&dir, &work, &commit, None, &dest).is_err());

        let sub = dir.join("out/sub");
        export(&dir, &work, &commit, Some("sub"), &sub).unwrap();
        assert_eq!(fs::read_to_string(sub.join("a.c")).unwrap(), "int a;\n");
        assert!(!sub.join("link").exists() && !sub.join("sub").exists());
        let err = export(&dir, &work, &commit, Some("sub/a.c"), &dir.join("out/file"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a directory"), "{err}");
        assert!(export(&dir, &work, &commit, Some("none"), &dir.join("out/none")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn externals_with_a_path_share_a_cache_per_url() {
        let plain = external("msm");
        assert_eq!(cache_relative(&plain), Path::new("cache/external/msm"));
        let cld = External {
            id: "wlan-qcacld-3.0".to_string(),
            url: "https://git.example.com/src-qcom.git".to_string(),
            reference: "refs/heads/lunar/android14-6.1".to_string(),
            path: Some("wlan/qcacld-3.0".to_string()),
        };
        let fw = External {
            id: "wlan-fw-api".to_string(),
            url: "https://git.example.com/src-qcom".to_string(),
            path: Some("wlan/fw-api".to_string()),
            ..cld.clone()
        };
        let expected = Path::new("cache/external/@git.example.com_src-qcom");
        assert_eq!(cache_relative(&cld), expected);
        assert_eq!(cache_relative(&fw), expected);
        let tree = ExternalTree::new(PathBuf::from("/b"), SHA.to_string(), &cld);
        assert_eq!(tree.key(), format!("{SHA}-wlan_qcacld-3.0"));
    }

    #[test]
    fn lock_resolves_a_repository_and_ref_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::infra::error::FetchError;
        use crate::infra::remote::TreeEntry;

        struct Counting(AtomicUsize);

        impl Fetcher for Counting {
            fn fetch(&self, repo: &str, _: &GitRef, _: &str) -> Result<String, FetchError> {
                Err(FetchError::NotFound {
                    url: repo.to_string(),
                })
            }

            fn tags(&self, _: &str, _: &str) -> Result<Vec<String>, FetchError> {
                Ok(Vec::new())
            }

            fn resolve_ref(&self, _: &str, _: &GitRef) -> Result<String, FetchError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(SHA.to_string())
            }

            fn tree_entries(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<Vec<TreeEntry>, FetchError> {
                Ok(Vec::new())
            }
        }

        let shared = |id: &str, dir: &str| External {
            id: id.to_string(),
            url: "https://example.com/src.git".to_string(),
            reference: "refs/heads/lunar/x".to_string(),
            path: Some(dir.to_string()),
        };
        let all = [shared("a", "a"), shared("b", "b"), external("c")];
        let fetcher = Counting(AtomicUsize::new(0));
        let mut lock = Lock::default();
        let reports = super::lock(&mut lock, &all, &[], &fetcher).unwrap();
        assert_eq!(reports.len(), 3);
        assert_eq!(fetcher.0.load(Ordering::Relaxed), 2);
        assert_eq!(lock.external("b").unwrap().commit, SHA);
        // Locking all of them drops what lunar.toml no longer declares.
        assert_eq!(drop_undeclared(&mut lock, &all[..2]), ["c"]);
        assert!(lock.external("c").is_none() && lock.external("a").is_some());
    }
}
