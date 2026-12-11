// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::config::lock::{Lock, LockedToolchain};
use crate::config::{ClangSpec, RustSpec, Source, Toolchains};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt, FetchError, ResultExt, location};
use crate::infra::git;
use crate::infra::home::{self, Home};
use crate::infra::remote::{Fetcher, GitRef, gitiles_base};
use crate::source::content::{self, TreeHash};

pub const FETCH_LOG: &str = "logs/toolchain-fetch.jsonl";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComponentPlan {
    pub component: String,
    pub version: String,
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub subdir: String,
}

pub fn plan_components(
    toolchains: &Toolchains,
    source: &Source,
) -> Result<Vec<ComponentPlan>, ConfigError> {
    let mut plans = Vec::new();
    let mut problems = Vec::new();
    for name in &source.toolchain.components {
        let Some(component) = toolchains.component.get(name) else {
            problems.push(format!(
                "source {}: component {name:?} is not defined in toolchains.toml",
                source.id
            ));
            continue;
        };
        let version = match name.as_str() {
            "clang" => match &source.toolchain.clang {
                ClangSpec::Version(v) => Some(v.clone()),
                ClangSpec::Tree => None,
            },
            "rust" | "rust-toolchain" => match &source.toolchain.rust {
                RustSpec::Version(v) => Some(v.clone()),
                RustSpec::None | RustSpec::Tree => None,
            },
            _ => Some(String::new()),
        };
        let subdir = source
            .toolchain
            .subdirs
            .get(name)
            .unwrap_or(&component.subdir);
        let needs_version = subdir.contains("{version}");
        let version = match version {
            Some(version) if !(needs_version && version.is_empty()) => version,
            _ => {
                problems.push(format!(
                    "source {}: component {name:?} needs a pinned version (toolchain.clang / toolchain.rust), found none; \"tree\" is not supported yet",
                    source.id
                ));
                continue;
            }
        };
        plans.push(ComponentPlan {
            component: name.clone(),
            subdir: subdir.replace("{version}", &version),
            version,
            repo: component.repo.clone(),
            reference: source.toolchain.prebuilts_ref.clone(),
        });
    }
    if problems.is_empty() {
        Ok(plans)
    } else {
        Err(ConfigError::many(problems))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Auto,
    Archive,
    Sparse,
}

#[derive(Debug, Clone, Copy)]
pub struct FetchOptions {
    pub method: Method,
    pub update: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedToolchain {
    pub component: String,
    pub version: String,
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub subdir: String,
    pub commit: String,
    pub content_sha256: String,
    pub method: String,
    pub fallback_reason: Option<String>,
    pub downloaded_bytes: u64,
    pub disk_bytes: u64,
    pub files: u64,
    pub seconds: f64,
    pub total_seconds: f64,
    pub mb_per_s: Option<f64>,
    pub path: String,
    pub timestamp: u64,
}

pub fn dir_name(commit: &str, subdir: &str) -> String {
    let short = &commit[..commit.len().min(12)];
    let sanitized: String = subdir
        .trim_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = if sanitized.is_empty() || sanitized == "." {
        "root".to_string()
    } else {
        sanitized
    };
    format!("{short}-{sanitized}")
}

pub fn toolchain_dir(component: &str, commit: &str, subdir: &str) -> PathBuf {
    Path::new("cache")
        .join("toolchains")
        .join(component)
        .join(dir_name(commit, subdir))
}

pub fn archive_url(base: &str, commit: &str, subdir: &str) -> String {
    if subdir == "." {
        format!("{base}/+archive/{commit}.tar.gz")
    } else {
        format!("{base}/+archive/{commit}/{subdir}.tar.gz")
    }
}

pub fn fetch_component(
    home: &Home,
    lock: &mut Lock,
    plan: &ComponentPlan,
    fetcher: &dyn Fetcher,
    options: FetchOptions,
) -> Result<FetchedToolchain> {
    let started = Instant::now();
    let locked = lock
        .toolchain(&plan.component, &plan.repo, &plan.reference, &plan.subdir)
        .cloned();
    let commit = match (&locked, options.update) {
        (Some(entry), false) => Ok(entry.commit.clone()),
        _ => crate::infra::progress::step(
            crate::infra::progress::Verb::Fetching,
            &format!("{} {}", plan.component, plan.reference),
            |_| {
                fetcher
                    .resolve_ref(&plan.repo, &GitRef::Branch(plan.reference.clone()))
                    .map_err(|err| {
                        let details = err.details().next("lunar toolchain fetch --all");
                        anyhow::Error::new(err).coded(details)
                    })
                    .with_context(|| {
                        format!(
                            "cannot resolve {} of {} for component {}",
                            plan.reference, plan.repo, plan.component
                        )
                    })
            },
        ),
    }?;
    let relative = toolchain_dir(&plan.component, &commit, &plan.subdir);
    let target = home.join(&relative)?;

    let same_commit = locked.as_ref().filter(|entry| entry.commit == commit);
    if home.exists(&relative)? {
        crate::infra::progress::status(
            crate::infra::progress::Verb::Checking,
            &format!("{} {}", plan.component, target.display()),
        );
        let hash = content::tree_hash(&target)?;
        if let Some(entry) = same_commit
            && entry.content_sha256 != hash.sha256
        {
            return Err(anyhow!(
                    "{}: content hash of {} is {} but lunar.lock has {}; delete the directory and fetch again",
                    plan.component,
                    target.display(),
                    hash.sha256,
                    entry.content_sha256
                )
                .coded(
                    ErrorDetails::new("toolchain.lock_mismatch")
                        .hint("remove the damaged toolchain directory reported above and fetch it again")
                        .next("lunar toolchain fetch --all"),
                ));
        }
        return Ok(finish(
            lock, plan, &commit, &target, hash, "cached", None, 0, 0.0, started,
        ));
    }

    if let Some(base) = gitiles_base(&plan.repo) {
        check_subdir(fetcher, &plan.repo, &base, &commit, plan)?;
    }

    let stage = format!(
        "cache/downloads/{}-{}-{}",
        plan.component,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    home.remove_tree(&stage)?;
    let tree = format!("{stage}/tree");
    home.create_dir_all(&stage)?;
    let download_started = Instant::now();
    let outcome = download(home, plan, &commit, &stage, &tree, options.method)
        .default_code(
            ErrorDetails::new("toolchain.fetch_failed")
                .at(location("toolchains.toml", None, Some(&plan.component)))
                .hint("retry the fetch and check the local disk if the download is interrupted or fails to unpack again")
                .next("lunar toolchain fetch --all"),
        )
        .and_then(|(method, fallback, bytes)| {
            let seconds = download_started.elapsed().as_secs_f64();
            let hash = content::tree_hash(&home.join(&tree)?)?;
            Ok((method, fallback, bytes, seconds, hash))
        });
    let (method, fallback, bytes, download_seconds, hash) = match outcome {
        Ok(done) => done,
        Err(err) => {
            let _ = home.remove_tree(&stage);
            return Err(err);
        }
    };
    if let Some(entry) = same_commit
        && entry.content_sha256 != hash.sha256
    {
        let _ = home.remove_tree(&stage);
        return Err(anyhow!(
            "{}: downloaded content hash {} does not match lunar.lock ({}) for commit {}",
            plan.component,
            hash.sha256,
            entry.content_sha256,
            commit
        )
        .coded(
            ErrorDetails::new("toolchain.lock_mismatch")
                .hint("verify the remote toolchain content against the intended lunar.lock")
                .next("lunar toolchain list"),
        ));
    }
    if let Err(err) = home.rename(&tree, &relative) {
        let _ = home.remove_tree(&stage);
        return Err(err);
    }
    home.remove_tree(&stage)?;
    home::make_read_only(&target)
        .with_context(|| format!("cannot make {} read-only", target.display()))?;
    Ok(finish(
        lock,
        plan,
        &commit,
        &target,
        hash,
        method,
        fallback,
        bytes,
        download_seconds,
        started,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "records every fact of one finished fetch in the lock and in the result"
)]
fn finish(
    lock: &mut Lock,
    plan: &ComponentPlan,
    commit: &str,
    target: &Path,
    hash: TreeHash,
    method: &str,
    fallback: Option<String>,
    bytes: u64,
    download_seconds: f64,
    started: Instant,
) -> FetchedToolchain {
    lock.set_toolchain(LockedToolchain {
        component: plan.component.clone(),
        version: plan.version.clone(),
        repo: plan.repo.clone(),
        reference: plan.reference.clone(),
        commit: commit.to_string(),
        subdir: plan.subdir.clone(),
        content_sha256: hash.sha256.clone(),
    });
    let mb_per_s = (bytes > 0 && download_seconds > 0.0)
        .then(|| bytes as f64 / 1_000_000.0 / download_seconds);
    FetchedToolchain {
        component: plan.component.clone(),
        version: plan.version.clone(),
        repo: plan.repo.clone(),
        reference: plan.reference.clone(),
        subdir: plan.subdir.clone(),
        commit: commit.to_string(),
        content_sha256: hash.sha256,
        method: method.to_string(),
        fallback_reason: fallback,
        downloaded_bytes: bytes,
        disk_bytes: hash.bytes,
        files: hash.files,
        seconds: download_seconds,
        total_seconds: started.elapsed().as_secs_f64(),
        mb_per_s,
        path: target.display().to_string(),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    }
}

pub fn log_fetch(home: &Home, fetched: &FetchedToolchain) -> Result<()> {
    if fetched.method == "cached" {
        return Ok(());
    }
    home.append_line(FETCH_LOG, &serde_json::to_string(fetched)?)?;
    Ok(())
}

fn check_subdir(
    fetcher: &dyn Fetcher,
    repo: &str,
    base: &str,
    commit: &str,
    plan: &ComponentPlan,
) -> Result<()> {
    match fetcher.tree_entries(repo, commit, &plan.subdir) {
        Ok(_) => Ok(()),
        Err(FetchError::NotFound { .. }) => {
            let layout = fetcher
                .tree_entries(repo, commit, ".")
                .map(|entries| {
                    entries
                        .iter()
                        .map(|e| e.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_else(|err| err.to_string());
            Err(ConfigError::new(format!(
                "toolchains.toml: component {:?}: subdir {:?} does not exist in {base} at {commit} (repo root has: {layout})",
                plan.component, plan.subdir
            ))
            .into())
        }
        Err(err) => Err(anyhow!(err)).with_context(|| {
            format!(
                "cannot check subdir {:?} of {} at {commit}",
                plan.subdir, plan.component
            )
        }),
    }
}

type Downloaded = (&'static str, Option<String>, u64);

fn download(
    home: &Home,
    plan: &ComponentPlan,
    commit: &str,
    stage: &str,
    tree: &str,
    method: Method,
) -> Result<Downloaded> {
    let base = gitiles_base(&plan.repo);
    let archive = |home: &Home| -> Result<u64> {
        let base = base.as_deref().ok_or_else(|| {
            anyhow!(
                "{} is not a googlesource.com repository; the archive method is unavailable",
                plan.repo
            )
        })?;
        home.create_dir_all(tree)?;
        download_archive(
            home,
            &plan.component,
            &archive_url(base, commit, &plan.subdir),
            &home.join(tree)?,
        )
    };
    match method {
        Method::Archive => Ok(("archive", None, archive(home)?)),
        Method::Sparse => Ok((
            "sparse",
            None,
            download_sparse(home, plan, commit, stage, tree)?,
        )),
        Method::Auto => {
            if base.is_none() {
                let note = "not a googlesource.com repository".to_string();
                crate::infra::progress::note(&format!(
                    "{}: archive unavailable ({note}); using sparse checkout",
                    plan.component
                ));
                let bytes = download_sparse(home, plan, commit, stage, tree)?;
                return Ok(("sparse", Some(note), bytes));
            }
            match archive(home) {
                Ok(bytes) => Ok(("archive", None, bytes)),
                Err(err) => {
                    let reason = format!("{err:#}");
                    crate::infra::progress::note(&format!(
                        "{}: archive download failed ({reason}); falling back to sparse checkout",
                        plan.component
                    ));
                    home.remove_tree(tree)?;
                    let bytes = download_sparse(home, plan, commit, stage, tree)?;
                    Ok(("sparse", Some(reason), bytes))
                }
            }
        }
    }
}

struct Counting<R> {
    inner: R,
    bytes: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
}

fn download_archive(home: &Home, component: &str, url: &str, tree: &Path) -> Result<u64> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("{component} archive"),
        |step| {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_recv_response(Some(Duration::from_secs(600)))
                .timeout_recv_body(Some(Duration::from_secs(4 * 3600)))
                .http_status_as_error(false)
                .user_agent(concat!("lunar/", env!("CARGO_PKG_VERSION")))
                .build()
                .into();
            crate::infra::progress::detail(&format!("{component}: GET {url}"));
            let response = agent.get(url).call().map_err(|err| {
                anyhow!("cannot reach {url}: {err}").coded(
                    ErrorDetails::new("network.unreachable")
                        .hint("check network access to the toolchain host, then retry")
                        .next("lunar toolchain fetch --all"),
                )
            })?;
            let code = response.status().as_u16();
            if code != 200 {
                return Err(anyhow!("{url}: HTTP {code}").coded(
                    ErrorDetails::new(if code == 404 {
                        "network.not_found"
                    } else {
                        "network.unreachable"
                    })
                    .hint("check the remote toolchain URL and access, then retry")
                    .next("lunar toolchain fetch --all"),
                ));
            }
            let expected = response
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let mut reader = Counting {
                inner: response
                    .into_body()
                    .into_with_config()
                    .limit(u64::MAX)
                    .reader(),
                bytes: 0,
            };

            let mut tar = Command::new("tar")
                .arg("-xzf")
                .arg("-")
                .arg("-C")
                .arg(tree)
                .arg("--no-same-owner")
                .env("TMPDIR", home.tmp_dir()?)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .context("cannot run tar")?;
            let mut stdin = tar.stdin.take().expect("tar stdin is piped");
            let mut buffer = vec![0u8; 256 * 1024];
            let mut last_report = Instant::now();
            let mut copy_error: Option<String> = None;
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Err(err) = stdin.write_all(&buffer[..n]) {
                            copy_error = Some(format!("cannot write to tar: {err}"));
                            break;
                        }
                    }
                    Err(err) => {
                        copy_error = Some(format!("download interrupted: {err}"));
                        break;
                    }
                }
                if last_report.elapsed() >= Duration::from_secs(10) {
                    last_report = Instant::now();
                    step.transfer(reader.bytes, expected);
                }
            }
            drop(stdin);
            let output = tar.wait_with_output().context("cannot wait for tar")?;
            if let Some(error) = copy_error {
                bail!("{error} after {} bytes", reader.bytes);
            }
            if !output.status.success() {
                bail!(
                    "tar failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            if let Some(expected) = expected
                && expected != reader.bytes
            {
                bail!(
                    "truncated download: received {} of {expected} bytes",
                    reader.bytes
                );
            }
            Ok(reader.bytes)
        },
    )
}

fn download_sparse(
    home: &Home,
    plan: &ComponentPlan,
    commit: &str,
    stage: &str,
    tree: &str,
) -> Result<u64> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("{} sparse checkout at {commit}", plan.component),
        |step| {
            let tmp = home.tmp_dir()?;
            let clone_rel = format!("{stage}/clone");
            let clone = home.create_dir_all(&clone_rel)?;
            crate::infra::progress::detail(&format!(
                "{}: sparse checkout of {} at {commit}",
                plan.component, plan.repo
            ));
            git::run_in(&tmp, &clone, &["init", "-q"])?;
            git::run_in(&tmp, &clone, &["remote", "add", "origin", &plan.repo])?;
            let fetch_commit = git::run_in(
                &tmp,
                &clone,
                &[
                    "fetch",
                    "-q",
                    "--depth=1",
                    "--filter=blob:none",
                    "origin",
                    commit,
                ],
            );
            if let Err(err) = fetch_commit {
                crate::infra::progress::note(&format!(
                    "{}: fetching the commit directly failed ({err:#}); fetching {} instead",
                    plan.component, plan.reference
                ));
                let spec = format!("refs/heads/{}", plan.reference);
                git::run_in(
                    &tmp,
                    &clone,
                    &[
                        "fetch",
                        "-q",
                        "--depth=1",
                        "--filter=blob:none",
                        "origin",
                        &spec,
                    ],
                )?;
            }
            if plan.subdir != "." {
                git::run_in(&tmp, &clone, &["sparse-checkout", "set", &plan.subdir])?;
            }
            // A partial clone downloads the blobs here: git's progress shows it.
            let clone_str = clone.to_string_lossy();
            git::run_progress(
                &tmp,
                &[
                    "-C",
                    &clone_str,
                    "-c",
                    "advice.detachedHead=false",
                    "checkout",
                    "--progress",
                    "--detach",
                    "FETCH_HEAD",
                ],
                step,
            )?;
            let head = git::run_in(&tmp, &clone, &["rev-parse", "HEAD"])?;
            if head != commit {
                bail!(
                    "{}: fetched {head} but expected {commit}; the branch moved, run with --update",
                    plan.component
                );
            }
            let bytes = content::dir_size(&clone.join(".git"));
            if plan.subdir == "." {
                home.remove_tree(format!("{clone_rel}/.git"))?;
                home.rename(&clone_rel, tree)?;
            } else {
                let source = clone.join(&plan.subdir);
                if !source.is_dir() {
                    bail!(
                        "toolchains.toml: component {:?}: subdir {:?} does not exist at {commit}",
                        plan.component,
                        plan.subdir
                    );
                }
                home.rename(format!("{clone_rel}/{}", plan.subdir), tree)?;
                home.remove_tree(&clone_rel)?;
            }
            Ok(bytes)
        },
    )
}

pub fn installed_paths(
    home: &Home,
    lock: &Lock,
    plans: &[ComponentPlan],
) -> Result<Vec<(String, PathBuf)>> {
    let mut paths = Vec::new();
    for plan in plans {
        let entry = lock
            .toolchain(&plan.component, &plan.repo, &plan.reference, &plan.subdir)
            .ok_or_else(|| {
                anyhow!(
                    "component {} is not in lunar.lock; run `lunar toolchain fetch`",
                    plan.component
                )
                .coded(
                    ErrorDetails::new("lock.missing")
                        .hint("fetch the toolchain to create its required lunar.lock entry")
                        .next("lunar toolchain fetch --all"),
                )
            })?;
        let path = home.join(toolchain_dir(&plan.component, &entry.commit, &plan.subdir))?;
        if !path.is_dir() {
            return Err(anyhow!(
                "component {} is not installed at {}; run `lunar toolchain fetch`",
                plan.component,
                path.display()
            )
            .coded(
                ErrorDetails::new("toolchain.not_installed")
                    .hint("fetch the locked toolchain before running this command")
                    .next("lunar toolchain fetch --all"),
            ));
        }
        paths.push((plan.component.clone(), path));
    }
    Ok(paths)
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledToolchain {
    pub component: String,
    pub version: String,
    pub commit: Option<String>,
    pub reference: String,
    pub subdir: String,
    pub status: &'static str,
    pub disk_bytes: u64,
    pub path: String,
}

pub fn list_installed(home: &Home, lock: &Lock) -> Result<Vec<InstalledToolchain>> {
    let mut rows = Vec::new();
    let mut known = BTreeSet::new();
    for entry in &lock.toolchains {
        let relative = toolchain_dir(&entry.component, &entry.commit, &entry.subdir);
        let path = home.join(&relative)?;
        known.insert(path.clone());
        let present = path.is_dir();
        rows.push(InstalledToolchain {
            component: entry.component.clone(),
            version: entry.version.clone(),
            commit: Some(entry.commit.clone()),
            reference: entry.reference.clone(),
            subdir: entry.subdir.clone(),
            status: if present { "installed" } else { "missing" },
            disk_bytes: if present { content::dir_size(&path) } else { 0 },
            path: path.display().to_string(),
        });
    }
    let root = home.join("cache/toolchains")?;
    if let Ok(components) = fs::read_dir(&root) {
        let mut components: Vec<_> = components.flatten().collect();
        components.sort_by_key(|entry| entry.file_name());
        for component in components {
            let Ok(dirs) = fs::read_dir(component.path()) else {
                continue;
            };
            let mut dirs: Vec<_> = dirs.flatten().collect();
            dirs.sort_by_key(|entry| entry.file_name());
            for dir in dirs {
                let path = dir.path();
                if !path.is_dir() || known.contains(&path) {
                    continue;
                }
                rows.push(InstalledToolchain {
                    component: component.file_name().to_string_lossy().into_owned(),
                    version: String::new(),
                    commit: None,
                    reference: String::new(),
                    subdir: dir.file_name().to_string_lossy().into_owned(),
                    status: "unlocked",
                    disk_bytes: content::dir_size(&path),
                    path: path.display().to_string(),
                });
            }
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::error::assert_error_golden;
    use crate::infra::remote::FixtureFetcher;

    #[test]
    fn sparse_download_failure_names_the_toolchain_component() {
        let dir =
            std::env::temp_dir().join(format!("lunar-toolchain-failure-{}", std::process::id()));
        let repo = dir.join("not-a-repository");
        fs::create_dir_all(&repo).unwrap();
        let home = Home::new(dir.join("home"));
        let plan = ComponentPlan {
            component: "clang".into(),
            version: "demo".into(),
            repo: repo.display().to_string(),
            reference: "main".into(),
            subdir: ".".into(),
        };
        let fetcher = FixtureFetcher::new().with_ref(
            &plan.repo,
            &GitRef::Branch(plan.reference.clone()),
            "0".repeat(40),
        );
        let err = fetch_component(
            &home,
            &mut Lock::default(),
            &plan,
            &fetcher,
            FetchOptions {
                method: Method::Sparse,
                update: false,
            },
        )
        .unwrap_err();
        assert_error_golden(
            &err,
            "toolchain.fetch_failed",
            "toolchains.toml: clang",
            &[(&dir, "<work>")],
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
