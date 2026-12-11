// SPDX-License-Identifier: Apache-2.0
//! `lunar tool install [--commit <sha>]`: builds the lunar that
//! `lunar.lock [lunar]` pins (or another commit) from its build repository
//! into `<root>/.lunar/tool/<commit>/bin/lunar` and records it for lunar's
//! user, so that a lunar of another commit hands the project's commands
//! over to it.
//!
//! The repository is the one `lunar.lock [lunar]` pins (`url`, lunar's
//! own without one); without a pin, `lunar.toml [tool] url`, else lunar's
//! own. Another than lunar's own needs a trust.toml entry at
//! `plugins = "host"`, since its code is built and run on the host. The commit must be on a branch or tag of that repository (GitHub
//! serves the commits of every fork through any repository of the fork
//! network by commit).
//!
//! Each install works in a directory of its own,
//! `.lunar/tool/.install-<pid>-<nanoseconds>` (made exclusively, 0700),
//! and keeps nothing from an earlier one: new repositories, a new Cargo
//! home and a new target directory, so nothing the project brings steers
//! the build. cargo runs in `/` with `--manifest-path` and without the
//! inherited variables that configure cargo or rustc, so neither the
//! project's nor the repository's `.cargo/config.toml` is read. The binary
//! is read out of the target directory without following a link and
//! written into a new `<commit>/bin/lunar` there; while the record's lock
//! is held, that directory replaces `.lunar/tool/<commit>` as a whole and
//! the record is written.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::OFFICIAL_URL;
use super::installed::{self, BINARY_LIMIT};
use super::pin::{self, Pin};
use super::registry::{self, Record, Registry};
use crate::config::PROJECT_FILE;
use crate::config::lock::LOCK_FILE;
use crate::config::trust::{self, PluginLevel, TRUST_FILE, Trust};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt as _, location};
use crate::infra::git;
use crate::infra::home::remove_tree;
use crate::plugin::{cargo, tree};
use crate::source::content::hex;

/// What `lunar tool install` installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Installed {
    pub url: String,
    pub commit: String,
    pub binary: PathBuf,
    pub sha256: String,
    /// lunar.lock pins this commit.
    pub pinned: bool,
    /// lunar.lock pins a lunar (this commit or another).
    #[serde(skip)]
    pub lock_pins: bool,
    /// The record file.
    pub record: PathBuf,
}

fn failed(step: &str, reason: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("lunar tool install: cannot {step}: {reason}").coded(
        ErrorDetails::new("tool.install_failed")
            .why("`lunar tool install` fetches the pinned commit of lunar's build repository, builds lunar with cargo and records the binary for lunar's user")
            .hint("fix the cause shown and run it again; each run starts over and keeps nothing of a failed one")
            .next("lunar tool install"),
    )
}

/// The repository lunar is installed from: the one `pin` names (`url`,
/// lunar's own without one), as the hand-over and the pin check read it;
/// without a pin, `[tool] url` of lunar.toml, else lunar's own.
pub fn source_url(root: &Path, pin: Option<&Pin>) -> Result<String, ConfigError> {
    if let Some(pin) = pin {
        return Ok(pin.url.clone().unwrap_or_else(|| OFFICIAL_URL.to_string()));
    }
    Ok(pin::read_tool_url(root)?.unwrap_or_else(|| OFFICIAL_URL.to_string()))
}

/// Refuses a repository other than lunar's own unless trust.toml lists it
/// at `plugins = "host"`.
fn authorize(root: &Path, url: &str, normalized: &str) -> Result<(), ConfigError> {
    if trust::is_default("tool", url) {
        return Ok(());
    }
    let trust = Trust::load(root)?;
    let problem = match trust.entry(normalized) {
        Some(entry) if entry.plugins == PluginLevel::Host => return Ok(()),
        Some(entry) => format!(
            "{normalized} is in {TRUST_FILE} at plugins = \"{}\", not \"host\"",
            entry.plugins
        ),
        None => format!("{normalized} is not in {TRUST_FILE}"),
    };
    Err(ConfigError::new(format!(
        "lunar tool install: {problem}; lunar builds and runs a build repository other than its own only when trust.toml lists it at plugins = \"host\""
    ))
    .with_code("trust.unconfirmed")
    .with_why(
        "`lunar tool install` builds the code of lunar's build repository and runs it on the host, which only plugins = \"host\" of trust.toml allows for a repository other than lunar's own",
    )
    .with_hint("check the repository, then confirm it at plugins = \"host\"")
    .with_next(format!(
        "lunar trust add {} --plugins host",
        trust::shell_quote(normalized)
    )))
}

/// The working directory of one install, removed when dropped.
struct Staging {
    path: PathBuf,
}

/// The process ID of a working directory name `.install-<pid>-<ns>`.
fn staging_pid(name: &str) -> Option<u32> {
    let (pid, stamp) = name.strip_prefix(".install-")?.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(stamp)).then(|| pid.parse().ok())?
}

/// Removes the working directories that installs left behind below the
/// open directory `tool` when they were stopped before they could remove
/// them (a signal runs no destructor): those of a process that no longer
/// runs.
fn remove_stale(tool: &File) {
    let Ok(entries) = fs::read_dir(tree::child_path(tool, "")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(staging_pid) else {
            continue;
        };
        if pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = remove_tree(&tree::child_path(tool, &name));
        }
    }
}

impl Staging {
    fn new(tool: &File, tool_path: &Path) -> Result<Self> {
        remove_stale(tool);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!(".install-{}-{stamp}", std::process::id());
        // Made here and nowhere else: an existing one is an error.
        fs::DirBuilder::new()
            .mode(0o700)
            .create(tree::child_path(tool, &name))
            .map_err(|err| failed("create its working directory", err))?;
        // From here on, dropping it removes it.
        let staging = Self {
            path: tool_path.join(&name),
        };
        for dir in ["tmp", "cargo-home", "target"] {
            fs::create_dir(staging.path.join(dir))
                .map_err(|err| failed("create its working directory", err))?;
        }
        Ok(staging)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = remove_tree(&self.path);
    }
}

/// Keeps a repository that lunar made from maintaining itself in the
/// background, which would still write while lunar removes it.
fn quiet(tmp: &Path, repo: &Path) -> Result<()> {
    for (key, value) in [
        ("maintenance.auto", "false"),
        ("gc.auto", "0"),
        ("fetch.writeCommitGraph", "false"),
    ] {
        git::run_in(tmp, repo, &["config", key, value])?;
    }
    Ok(())
}

/// The ref of `url` whose branches and tags contain `commit`, as the
/// remote names it (`refs/heads/...` or `refs/tags/...`); a commit on no
/// branch or tag is refused. The branches and tags come without trees or
/// blobs into a repository of their own, and no missing object is fetched
/// later: a commit that is not among them stays missing.
fn containing_ref(
    tmp: &Path,
    staging: &Path,
    url: &str,
    normalized: &str,
    commit: &str,
) -> Result<String> {
    let repo = staging.join("refs.git");
    let repo_str = repo.to_string_lossy();
    let step = "check the commit against the branches and tags of the repository";
    git::run(tmp, &["init", "-q", "--bare", &repo_str]).map_err(|err| failed(step, err))?;
    quiet(tmp, &repo).map_err(|err| failed(step, err))?;
    git::run_in(
        tmp,
        &repo,
        &[
            "fetch",
            "-q",
            "--no-tags",
            "--filter=tree:0",
            "--",
            url,
            "+refs/heads/*:refs/check/heads/*",
            "+refs/tags/*:refs/check/tags/*",
        ],
    )
    .map_err(|err| failed(&format!("fetch the branches and tags of {normalized}"), err))?;
    // The filtered fetch made the URL a promisor remote, which git would
    // ask for a missing object; without it a missing commit stays missing.
    let _ = git::run_in(
        tmp,
        &repo,
        &["config", "--remove-section", &format!("remote.{url}")],
    );
    let lazy = [("GIT_NO_LAZY_FETCH", Path::new("1"))];
    let present = git::run_env(
        tmp,
        &lazy,
        &[
            "-C",
            &repo_str,
            "cat-file",
            "-e",
            &format!("{commit}^{{commit}}"),
        ],
    )
    .is_ok();
    let refs = if present {
        git::run_env(
            tmp,
            &lazy,
            &[
                "-C",
                &repo_str,
                "for-each-ref",
                "--contains",
                commit,
                "--format=%(refname)",
                "refs/check/",
            ],
        )
        .map_err(|err| failed(step, err))?
    } else {
        String::new()
    };
    // The main branch when it has the commit, else a tag, else the first
    // branch: only shown, and fetched by a server that does not serve a
    // commit by its name.
    let refs: Vec<&str> = refs
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    let found = refs
        .iter()
        .find(|r| **r == "refs/check/heads/main")
        .or_else(|| refs.iter().find(|r| r.starts_with("refs/check/tags/")))
        .or(refs.first());
    let Some(found) = found else {
        return Err(failed(
            step,
            format!(
                "{commit} is on no branch or tag of {normalized} (a commit of another repository of its fork network, or of a deleted branch, is not installed)"
            ),
        ));
    };
    Ok(format!("refs/{}", found.trim_start_matches("refs/check/")))
}

/// Fetches `commit` of `url` into a new repository at `staging/src` and
/// checks it out: HEAD is the commit and nothing differs from it.
fn checkout(
    tmp: &Path,
    staging: &Path,
    url: &str,
    normalized: &str,
    commit: &str,
    reference: &str,
) -> Result<PathBuf> {
    let src = staging.join("src");
    let src_str = src.to_string_lossy();
    let step = format!("fetch {commit} from {normalized}");
    git::run(tmp, &["init", "-q", &src_str]).map_err(|err| failed(&step, err))?;
    quiet(tmp, &src).map_err(|err| failed(&step, err))?;
    let by_commit = git::run_in(
        tmp,
        &src,
        &["fetch", "-q", "--depth=1", "--no-tags", "--", url, commit],
    );
    if by_commit.is_err() {
        // A server that does not serve a commit by its name: the ref.
        git::run_in(
            tmp,
            &src,
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--",
                url,
                &format!("+{reference}:refs/lunar/fetched"),
            ],
        )
        .map_err(|err| failed(&step, err))?;
    }
    let step = format!("check out {commit}");
    git::run_in(
        tmp,
        &src,
        &[
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "-q",
            "--detach",
            commit,
        ],
    )
    .map_err(|err| failed(&step, err))?;
    let head = git::run_in(tmp, &src, &["rev-parse", "HEAD"]).map_err(|err| failed(&step, err))?;
    if head != commit {
        return Err(failed(&step, format!("HEAD is {head}")));
    }
    let status =
        git::run_in(tmp, &src, &["status", "--porcelain"]).map_err(|err| failed(&step, err))?;
    if !status.is_empty() {
        return Err(failed(
            &step,
            format!("the checkout differs from the commit: {status}"),
        ));
    }
    Ok(src)
}

/// Whether lunar passes the inherited variable `key` on to the cargo that
/// builds lunar: not those that configure cargo (`CARGO_*`, but the
/// network's `CARGO_HTTP_*` and `CARGO_NET_*`), rustc (`RUSTC*`,
/// `RUSTFLAGS`, `RUSTDOCFLAGS`) or rustup (`RUSTUP_*`).
fn passed_to_cargo(key: &OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return true;
    };
    if key.starts_with("CARGO_HTTP_") || key.starts_with("CARGO_NET_") {
        return true;
    }
    !(key.starts_with("CARGO")
        || key.starts_with("RUSTC")
        || key == "RUSTFLAGS"
        || key == "RUSTDOCFLAGS"
        || key.starts_with("RUSTUP_"))
}

/// Builds lunar from `src` into `staging/target` and returns the binary.
fn build(staging: &Path, src: &Path, commit: &str) -> Result<Vec<u8>> {
    let toolchain = cargo::toolchain("lunar (lunar tool install)")
        .map_err(|err| failed("find a Rust toolchain", format!("{err:#}")))?;
    let target = staging.join("target");
    let mut command = Command::new(&toolchain.cargo);
    for (key, _) in std::env::vars_os() {
        if !passed_to_cargo(&key) {
            command.env_remove(key);
        }
    }
    command
        .env("CARGO_HOME", staging.join("cargo-home"))
        .env("RUSTC", &toolchain.rustc)
        .env("CARGO_TERM_COLOR", "never")
        .current_dir("/")
        .args(["build", "--release", "--locked", "--manifest-path"])
        .arg(src.join("Cargo.toml"))
        .args(["-p", "lunar-cli", "--bin", "lunar", "--target-dir"])
        .arg(&target);
    crate::infra::progress::detail(&format!(
        "tool: building lunar at {} (cargo build --release --locked)",
        &commit[..12]
    ));
    cargo::run_cargo(
        command,
        "cargo build",
        &format!(
            "lunar at {} (cargo build --release --locked)",
            &commit[..12]
        ),
    )
    .map_err(|reason| failed("build lunar", reason))?;
    tree::read_below(&target, Path::new("release/lunar"), BINARY_LIMIT).map_err(|err| {
        failed(
            "read the built binary",
            format!("{}: {err}", target.join("release/lunar").display()),
        )
    })
}

/// Writes `bytes` as `<commit>/bin/lunar` below the working directory
/// `staging`, in directories made there (0700); returns `<commit>`.
fn prepare(staging: &Path, commit: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = staging.join(commit);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .and_then(|()| fs::DirBuilder::new().mode(0o700).create(dir.join("bin")))
        .map_err(|err| failed("write the binary", format!("{}: {err}", dir.display())))?;
    let path = dir.join("bin/lunar");
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&path)?;
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        file.sync_all()
    })();
    written.map_err(|err| failed("write the binary", format!("{}: {err}", path.display())))?;
    Ok(dir)
}

/// Puts the directory `new` (in the working directory `staging`) in place
/// of `<commit>` below the open directory `tool`, whatever was there
/// (moved into `staging`, removed with it). The record's lock is held.
fn replace(tool: &File, staging: &Path, commit: &str, new: &Path) -> std::io::Result<()> {
    let target = tree::child_path(tool, commit);
    match fs::rename(&target, staging.join("replaced")) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::rename(new, &target)
}

/// Opens `.lunar/tool` below the project root `root`, made when missing:
/// `.lunar` must be a directory of lunar's user that others may not write
/// (its group may: other commands make it with the user's umask),
/// `.lunar/tool` one that nobody else may write (made 0700); neither may be
/// a link.
fn tool_dir(root: &Path) -> Result<File> {
    let root_dir = File::open(root).map_err(|err| failed("open the project root", err))?;
    let lunar = tree::own_child_dir(&root_dir, OsStr::new(".lunar"), 0o755, tree::Guard::Owned)
        .map_err(|err| {
            failed(
                "prepare .lunar/tool",
                format!(".lunar: {err} (it must be a directory of lunar's user that others may not write, not a link)"),
            )
        })?;
    tree::own_child_dir(&lunar, OsStr::new("tool"), 0o700, tree::Guard::Own).map_err(|err| {
        failed(
            "prepare .lunar/tool",
            format!(".lunar/tool: {err} (it must be a directory of lunar's user that nobody else may write, not a link)"),
        )
    })
}

/// Installs lunar at `commit` (default: the pinned one) into the project
/// `root`.
pub fn install(root: &Path, commit: Option<&str>) -> Result<Installed> {
    let root = fs::canonicalize(root).map_err(|err| failed("resolve the project root", err))?;
    // git and the record take the root as text: another root would be
    // read as the name of a sibling.
    let Some(root_text) = root.to_str().map(str::to_string) else {
        return Err(failed(
            "use the project root",
            format!(
                "{} is not valid UTF-8; lunar installs into a project whose path is",
                root.display()
            ),
        ));
    };
    let pin = pin::read_lock(&root)?;
    let url = source_url(&root, pin.as_ref())?;
    let normalized =
        trust::normalize(&url).map_err(|reason| {
            let key = if pin.as_ref().is_some_and(|p| p.url.is_some()) {
                (LOCK_FILE, "lunar")
            } else {
                (PROJECT_FILE, "tool.url")
            };
            ConfigError::new(format!("the build repository url {url:?} {reason}"))
                .with_at(location(key.0, None, Some(key.1)))
        })?;
    authorize(&root, &url, &normalized)?;
    let commit = match commit {
        Some(commit) => {
            let commit = commit.to_ascii_lowercase();
            if !pin::is_commit(&commit) {
                return Err(ConfigError::new(format!(
                    "--commit {commit:?}: lunar installs a commit named by its 40 hex digits"
                ))
                .with_code("cli.argument_invalid")
                .with_hint("pass the full commit")
                .into());
            }
            commit
        }
        None => match &pin {
            Some(pin) => pin.commit.clone(),
            None => {
                return Err(ConfigError::new(format!(
                    "{LOCK_FILE} pins no lunar, so lunar tool install has no commit to install"
                ))
                .with_at(location(LOCK_FILE, None, Some("lunar")))
                .with_hint("pin a lunar with `lunar lock --tool`, or name the commit with --commit")
                .with_next("lunar lock --tool")
                .into());
            }
        },
    };
    let tool_dir = tool_dir(&root)?;
    // The record is checked before anything is fetched or built.
    registry::preflight(&root)
        .map_err(|err| failed("use the record of installed lunars", format!("{err:#}")))?;
    let tool_path = root.join(installed::DIR);
    let staging = Staging::new(&tool_dir, &tool_path)?;
    let tmp = staging.path.join("tmp");
    crate::infra::progress::detail(&format!(
        "tool: checking that {commit} is on a branch or tag of {normalized}"
    ));
    let reference = crate::infra::progress::step(
        crate::infra::progress::Verb::Checking,
        &format!("{commit} on a branch or tag of {normalized}"),
        |_| containing_ref(&tmp, &staging.path, &url, &normalized, &commit),
    )?;
    crate::infra::progress::detail(&format!(
        "tool: fetching {commit} ({reference}) from {normalized}"
    ));
    let src = crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("lunar {commit} ({reference})"),
        |_| checkout(&tmp, &staging.path, &url, &normalized, &commit, &reference),
    )?;
    let bytes = build(&staging.path, &src, &commit)?;
    let sha256 = hex(&Sha256::digest(&bytes));
    let new = prepare(&staging.path, &commit, &bytes)?;
    let registry = Registry::exclusive(&root)
        .map_err(|err| failed("open the record of installed lunars", format!("{err:#}")))?;
    let binary = root.join(installed::relative_binary(&commit));
    // Read before the binary is put in place, so that a record file this
    // lunar cannot read leaves the installed lunars as they were.
    let records = registry
        .records()
        .map_err(|err| failed("read the record of installed lunars", format!("{err:#}")))?;
    replace(&tool_dir, &staging.path, &commit, &new)
        .map_err(|err| failed(&format!("put {} in place", binary.display()), err))?;
    let record = Record {
        project: root_text,
        commit: commit.clone(),
        binary: binary.to_string_lossy().into_owned(),
        sha256: sha256.clone(),
        url: normalized.clone(),
    };
    registry
        .save(&registry::upsert(records, record))
        .map_err(|err| failed("write the record of installed lunars", format!("{err:#}")))?;
    drop(staging);
    Ok(Installed {
        url,
        pinned: pin.as_ref().is_some_and(|p| p.commit == commit),
        lock_pins: pin.is_some(),
        commit,
        binary,
        sha256,
        record: registry.path(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_gets_no_variable_that_configures_cargo_rustc_or_rustup() {
        for key in [
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO",
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTFLAGS",
            "RUSTDOCFLAGS",
            "RUSTUP_TOOLCHAIN",
        ] {
            assert!(!passed_to_cargo(OsStr::new(key)), "{key}");
        }
        for key in [
            "CARGO_HTTP_CAINFO",
            "CARGO_NET_GIT_FETCH_WITH_CLI",
            "PATH",
            "HOME",
            "HTTPS_PROXY",
            "SSL_CERT_FILE",
        ] {
            assert!(passed_to_cargo(OsStr::new(key)), "{key}");
        }
    }

    fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            fs::write(dir.join(file), text).unwrap();
        }
        dir
    }

    const A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";

    #[test]
    fn a_pin_names_the_repository_and_lunar_toml_serves_only_without_one() {
        let dir = project(
            "url",
            &[("lunar.toml", "[tool]\nurl = \"https://example.com/fork\"\n")],
        );
        let pin = |url: Option<&str>| Pin {
            version: "1".into(),
            commit: A.into(),
            url: url.map(Into::into),
        };
        assert_eq!(
            source_url(&dir, Some(&pin(Some("https://example.com/lock")))).unwrap(),
            "https://example.com/lock"
        );
        // A pin without a url is lunar's own repository, as the hand-over
        // and the pin check read it.
        assert_eq!(source_url(&dir, Some(&pin(None))).unwrap(), OFFICIAL_URL);
        assert_eq!(source_url(&dir, None).unwrap(), "https://example.com/fork");
        fs::write(dir.join("lunar.toml"), "").unwrap();
        assert_eq!(source_url(&dir, None).unwrap(), OFFICIAL_URL);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_repository_needs_trust_at_host() {
        let dir = project("trust", &[]);
        let url = "https://example.com/org/fork";
        let normalized = trust::normalize(url).unwrap();
        assert!(authorize(&dir, OFFICIAL_URL, &trust::normalize(OFFICIAL_URL).unwrap()).is_ok());
        for text in [
            None,
            Some(format!(
                "schema = 1\ntrusted = [{{ url = \"{normalized}\" }}]\n"
            )),
            Some(format!(
                "schema = 1\ntrusted = [{{ url = \"{normalized}\", plugins = \"network\" }}]\n"
            )),
        ] {
            if let Some(text) = &text {
                fs::write(dir.join(TRUST_FILE), text).unwrap();
            }
            let err = authorize(&dir, url, &normalized).unwrap_err();
            assert_eq!(err.details.code, Some("trust.unconfirmed"), "{text:?}");
            assert_eq!(
                err.details.next,
                [format!(
                    "lunar trust add {} --plugins host",
                    trust::shell_quote(&normalized)
                )]
            );
        }
        fs::write(
            dir.join(TRUST_FILE),
            format!("schema = 1\ntrusted = [{{ url = \"{normalized}\", plugins = \"host\" }}]\n"),
        )
        .unwrap();
        assert!(authorize(&dir, url, &normalized).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_linked_lunar_directory_or_a_shared_tool_directory_is_refused_before_anything_runs() {
        use std::os::unix::fs::symlink;
        let outside = project("outside", &[]);
        for setup in [
            "link",
            "tool-link",
            "group-writable-tool",
            "world-writable-lunar",
        ] {
            let dir = project(
                setup,
                &[(
                    "lunar.lock",
                    &format!("version = 4\n[lunar]\nversion = \"1\"\ncommit = \"{A}\"\n"),
                )],
            );
            match setup {
                "link" => symlink(&outside, dir.join(".lunar")).unwrap(),
                "tool-link" => {
                    fs::create_dir(dir.join(".lunar")).unwrap();
                    symlink(&outside, dir.join(".lunar/tool")).unwrap();
                }
                "world-writable-lunar" => {
                    // Others could rename `.lunar/tool` while the install
                    // works below it by path.
                    fs::create_dir(dir.join(".lunar")).unwrap();
                    fs::set_permissions(dir.join(".lunar"), fs::Permissions::from_mode(0o777))
                        .unwrap();
                }
                _ => {
                    fs::create_dir_all(dir.join(".lunar/tool")).unwrap();
                    fs::set_permissions(dir.join(".lunar/tool"), fs::Permissions::from_mode(0o770))
                        .unwrap();
                }
            }
            let err = install(&dir, None).unwrap_err();
            assert_eq!(
                crate::infra::error::explicit_code(&err),
                Some("tool.install_failed"),
                "{setup}: {err:#}"
            );
            assert!(format!("{err:#}").contains(".lunar"), "{setup}: {err:#}");
            assert!(!outside.join("tool").exists(), "{setup}");
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{setup}");
            let _ = fs::remove_dir_all(&dir);
        }
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_group_writable_lunar_directory_is_used_and_the_tool_directory_is_private() {
        // `.lunar` as other commands make it with umask 0002.
        let dir = project("umask", &[]);
        fs::create_dir(dir.join(".lunar")).unwrap();
        fs::set_permissions(dir.join(".lunar"), fs::Permissions::from_mode(0o775)).unwrap();
        tool_dir(&dir).unwrap();
        let mode = fs::metadata(dir.join(".lunar/tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_working_directories_are_removed_and_others_kept() {
        let dir = project("stale", &[]);
        let tool = dir.join(".lunar/tool");
        fs::create_dir_all(&tool).unwrap();
        // pid_max is at most 2^22, so this process cannot exist.
        let dead = ".install-4194999-1";
        let alive = format!(".install-{}-1", std::process::id());
        for name in [dead, &alive, ".install-x-1", "keep"] {
            fs::create_dir_all(tool.join(name).join("sub")).unwrap();
        }
        assert_eq!(staging_pid(dead), Some(4_194_999));
        assert_eq!(staging_pid(".install-12-"), None);
        assert_eq!(staging_pid(".install--1"), None);
        remove_stale(&File::open(&tool).unwrap());
        assert!(!tool.join(dead).exists());
        for name in [alive.as_str(), ".install-x-1", "keep"] {
            assert!(tool.join(name).exists(), "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_commit_directory_replaces_whatever_was_there() {
        use std::os::unix::fs::symlink;
        let dir = project("replace", &[]);
        let tool = dir.join(".lunar/tool");
        let staging = tool.join(".install-1-1");
        fs::create_dir_all(&staging).unwrap();
        let outside = project("replace-outside", &[("keep", "x")]);
        for before in ["none", "dir", "link", "file"] {
            match before {
                "dir" => {
                    fs::create_dir_all(tool.join(A).join("bin")).unwrap();
                    fs::write(tool.join(A).join("bin/extra"), "planted").unwrap();
                }
                "link" => symlink(&outside, tool.join(A)).unwrap(),
                "file" => fs::write(tool.join(A), "x").unwrap(),
                _ => {}
            }
            let new = prepare(&staging, A, b"lunar").unwrap();
            replace(&File::open(&tool).unwrap(), &staging, A, &new).unwrap();
            let bin = tool.join(A).join("bin");
            let names: Vec<_> = fs::read_dir(&bin)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect();
            assert_eq!(names, ["lunar"], "{before}");
            assert_eq!(fs::read(bin.join("lunar")).unwrap(), b"lunar");
            for path in [tool.join(A), bin.clone()] {
                let mode = fs::symlink_metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o7777, 0o700, "{before}: {}", path.display());
            }
            remove_tree(&staging.join("replaced")).unwrap();
            assert!(outside.join("keep").exists(), "{before}");
            remove_tree(&tool.join(A)).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_file_url_is_refused_and_a_missing_pin_needs_a_commit() {
        let dir = project(
            "file-url",
            &[(
                "lunar.lock",
                &format!(
                    "version = 4\n[lunar]\nversion = \"1\"\ncommit = \"{A}\"\nurl = \"file:///tmp/build\"\n"
                ),
            )],
        );
        let err = install(&dir, None).unwrap_err();
        assert!(format!("{err:#}").contains("file:///tmp/build"), "{err:#}");
        fs::remove_file(dir.join("lunar.lock")).unwrap();
        let err = install(&dir, None).unwrap_err();
        assert!(format!("{err:#}").contains("pins no lunar"), "{err:#}");
        let err = install(&dir, Some("abc")).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("cli.argument_invalid")
        );
        assert!(!dir.join(".lunar").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
