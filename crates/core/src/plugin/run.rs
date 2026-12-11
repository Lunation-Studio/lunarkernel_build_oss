// SPDX-License-Identifier: Apache-2.0
//! One `lunar plugin run`: the run directory, `context.json`, the entry with
//! the context on stdin (in bubblewrap for the permissions `sandbox` and
//! `network`, on the host for `host`), `run.log`, the check of
//! `result.json` and `run.json`.
//!
//! `--no-sandbox` runs a `sandbox` or `network` plugin on the host, and
//! only when the probe finds that this host cannot sandbox (not on a
//! failure that may pass, or one inside a sandbox that was set up): where
//! bubblewrap works it changes nothing. A vendor's plugin needs
//! `plugins = "host"` for its repository in trust.toml as well. Such a
//! run gets the sandbox's environment and none of lunar's inherited
//! descriptors, but no other isolation; lunar warns on every one and
//! run.json records it in `sandbox_skipped`.
//!
//! An entry that has not finished (exited and closed its output) when its
//! timeout runs out is killed with every process it started
//! ([`super::kill`]); run.json records `timed_out` and the run's outcome
//! is 1.
//!
//! The run directory and the plugin's cache are writable inside the
//! sandbox, so after the entry exits lunar treats everything in them as the
//! plugin's: it never follows a link or opens a special file there. The
//! entry's processes are gone by then (the sandbox's PID namespace ends
//! with it). The cache outlives the run and every run of the plugin uses
//! it, so a run holds an exclusive lock on it from before the entry starts
//! until lunar has swept it: no other run of the plugin writes it while
//! lunar checks it.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use super::sandbox::{self, Sandbox};
use super::{
    DEFAULT_TIMEOUT, LOG_FILE, MAX_TIMEOUT, Origin, Permission, Plugin, RUN_FILE, RUNS_DIR,
};
use super::{ResolvedEntry, kill, tree};
use crate::build::BUILD_FILE;
use crate::config::lock::LOCK_FILE;
use crate::config::trust::{self, PluginLevel, TRUST_FILE, Trust};
use crate::device::verify;
use crate::infra::error::{ConfigError, location};
use crate::infra::home::Home;
use crate::infra::report::{EXIT_CONFIG, EXIT_FAILURE, EXIT_OK, EXIT_VERIFY, display_text};
use crate::infra::utc::UtcTime;
use lunar_plugin_api::{
    BuildInfo, CONTEXT_FILE, CheckStatus, Context, EXIT_FAILED, EXIT_PASSED, EXIT_REJECTED,
    LunarInfo, PluginInfo, PluginResult, RESULT_FILE, ResultStatus, RunInfo, SCHEMA_VERSION,
};

pub struct RunRequest<'a> {
    pub plugin: &'a Plugin,
    /// The entry to start; `None` for a vendor's Rust plugin
    /// (`[entry] cargo`), which is built first, with the isolation it runs
    /// with, unless it is built already ([`super::cargo::build`]).
    pub entry: Option<&'a ResolvedEntry>,
    pub home: &'a Home,
    /// Build id or profile name.
    pub build: &'a str,
    /// Whether `build` is the ID of a build that must still be there
    /// (the build whose features judged `requires`), not a selector.
    pub exact: bool,
    pub args: &'a [String],
    /// The resolved runner kind (`host` or `container`).
    pub runner: &'a str,
    pub jobs: u32,
    pub lunar_exe: PathBuf,
    pub argv_prefix: Vec<String>,
    /// The project root, which keys the cache of the project's plugins.
    pub project_root: &'a Path,
    /// `--no-sandbox` of the command line: run a `sandbox` or `network`
    /// plugin on the host when this host cannot sandbox it.
    pub no_sandbox: bool,
    /// `--timeout` of the command line, in seconds: overrides `timeout`
    /// of plugin.toml ([`DEFAULT_TIMEOUT`] when neither says).
    pub timeout: Option<u64>,
    /// trust.toml as the start check of the command read it: its
    /// `plugins` level for a vendor's repository caps `no_sandbox`.
    pub trust: &'a Trust,
    /// The plugin's `requires`, judged by the caller for this build (whose
    /// hard entries are met).
    pub requires: Vec<lunar_plugin_api::Requirement>,
}

/// `sandbox_skipped` of run.json: the sandbox that `--no-sandbox` did
/// without, and why this host could not provide it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSkipped {
    /// The permission of plugin.toml: `sandbox` or `network`.
    pub requested: Permission,
    /// What the probe of bubblewrap reported.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultState {
    Valid,
    Missing,
    Invalid,
}

/// `run.json`, written by lunar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub schema_version: u32,
    pub plugin: String,
    pub plugin_version: String,
    /// Who brings the plugin: `project` or `vendor:<id>`.
    pub from: String,
    /// The permission of plugin.toml.
    pub permission: Permission,
    /// How the entry ran: `sandbox` and `network` in bubblewrap, `host`
    /// unisolated; the permission whenever the entry ran, since a plugin
    /// that cannot be isolated does not run. `None` when bubblewrap
    /// reported that it could not set up the sandbox or start the entry.
    /// `host` for a `sandbox` or `network` plugin that `--no-sandbox` ran
    /// on the host, with `sandbox_skipped`.
    pub isolation: Option<Permission>,
    /// Set when `--no-sandbox` ran a `sandbox` or `network` plugin on the
    /// host because this host could not sandbox it; `None` otherwise.
    pub sandbox_skipped: Option<SandboxSkipped>,
    /// Whether lunar cleared every setuid and setgid bit in the run
    /// directory and the cache after a sandboxed run (`None` for a host
    /// run, which lunar does not sweep). `false` comes with the paths it
    /// could not clear in `error`, and outcome 1.
    pub set_id_cleared: Option<bool>,
    pub build_id: String,
    pub run_id: String,
    pub argv: Vec<String>,
    pub args: Vec<String>,
    pub started: String,
    pub seconds: f64,
    /// The seconds the entry had: `--timeout`, else `timeout` of
    /// plugin.toml, else [`DEFAULT_TIMEOUT`].
    pub timeout: u64,
    /// Whether the entry had not finished (exited and closed its output)
    /// when the timeout ran out, so that lunar killed it and every process
    /// it started; the outcome is then 1.
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub result: ResultState,
    pub error: Option<String>,
    pub outcome: u8,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub record: RunRecord,
    /// The plugin's result when it is valid.
    pub result: Option<PluginResult>,
    pub dir: PathBuf,
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The ID of the finished build `selector` and its active features, from
/// its `build.json`; `None` for the features when a record does not say
/// whether it is active (an older lunar wrote it).
pub fn active_features(
    home: &Home,
    selector: &str,
) -> Result<(String, Option<std::collections::BTreeSet<String>>)> {
    let (id, dist) = verify::resolve_build(home, selector)?;
    let build_json = dist.join(BUILD_FILE);
    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&build_json)
            .with_context(|| format!("cannot read {}", build_json.display()))?,
    )
    .with_context(|| format!("cannot parse {}", build_json.display()))?;
    let mut active = std::collections::BTreeSet::new();
    for feature in record["features"].as_array().into_iter().flatten() {
        let Some(on) = feature["active"].as_bool() else {
            return Ok((id, None));
        };
        if on && let Some(name) = feature["name"].as_str() {
            active.insert(name.to_string());
        }
    }
    Ok((id, Some(active)))
}

/// What the context says about a finished build, from its `build.json`.
pub fn build_info(home: &Home, selector: &str) -> Result<BuildInfo> {
    let (id, dist) = verify::resolve_build(home, selector)?;
    build_info_at(id, &dist)
}

/// [`build_info`] of the build `id` in `dist`.
fn build_info_at(id: String, dist: &Path) -> Result<BuildInfo> {
    let dist = absolute(dist);
    let build_json = dist.join(BUILD_FILE);
    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&build_json)
            .with_context(|| format!("cannot read {}", build_json.display()))?,
    )
    .with_context(|| format!("cannot parse {}", build_json.display()))?;
    let text = |key: &str| record[key].as_str().unwrap_or_default().to_string();
    let existing = |name: &str| Some(dist.join(name)).filter(|path| path.is_file());
    Ok(BuildInfo {
        profile: record["profile"].as_str().map(str::to_string),
        source: text("source"),
        kernel_release: text("kernel_release"),
        version: text("version"),
        features: record["features"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|feature| feature["name"].as_str().map(str::to_string))
            .collect(),
        image: existing("Image"),
        config: existing(".config"),
        build_json,
        id,
        dist,
    })
}

/// Creates `dist/<build>/plugins/<name>/<id>`, adding -2, -3 ... when the id is taken.
fn create_run_dir(dist: &Path, plugin: &str, stamp: &str) -> Result<(String, PathBuf)> {
    let parent = dist.join(RUNS_DIR).join(plugin);
    fs::create_dir_all(&parent).with_context(|| format!("cannot create {}", parent.display()))?;
    for n in 1.. {
        let id = if n == 1 {
            stamp.to_string()
        } else {
            format!("{stamp}-{n}")
        };
        let dir = parent.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot create {}", dir.display()));
            }
        }
    }
    unreachable!()
}

fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// The longest line of the entry's stderr that lunar shows in one piece.
const LINE_LIMIT: usize = 64 * 1024;

/// The most of `result.json` that lunar reads.
pub const RESULT_LIMIT: u64 = 4 << 20;

/// Reads the regular file `path` of the run directory, at most `limit`
/// bytes: a link (never followed), a directory, a FIFO or a device is an
/// error, so that a plugin cannot make lunar read a host file, block or
/// read without end.
fn read_plugin_file(path: &Path, limit: u64) -> Result<Option<String>, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read {name}: {err}")),
    };
    if !metadata.is_file() {
        return Err(format!(
            "{name} is not a regular file (lunar does not follow a link or read a special file the plugin leaves)"
        ));
    }
    if metadata.len() > limit {
        return Err(format!("{name} is larger than {limit} bytes"));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|err| format!("cannot read {name}: {err}"))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{name} is larger than {limit} bytes"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("{name} is not UTF-8"))
}

/// The names of the run directory that lunar writes or reads as its own.
/// An artifact at or below one of them is refused: lunar replaces
/// `run.json` after the check, so an artifact there would be gone by the
/// time the record names it, and the others are not the plugin's output.
const RESERVED: [&str; 4] = [RUN_FILE, RESULT_FILE, CONTEXT_FILE, LOG_FILE];

/// The reserved name that `artifact` is at or below, if any.
fn reserved_name(artifact: &str) -> Option<&'static str> {
    let first = Path::new(artifact)
        .components()
        .find(|c| matches!(c, Component::Normal(_)))?;
    RESERVED
        .into_iter()
        .find(|name| first.as_os_str() == OsStr::new(name))
}

/// Whether `artifact` names a regular file or a directory inside the run
/// directory `dir` through directories only: no component may be a link,
/// so the answer says nothing about paths outside the run directory.
fn artifact_in_run_dir(dir: &Path, artifact: &str) -> bool {
    if !safe_relative(artifact) || reserved_name(artifact).is_some() {
        return false;
    }
    let parts: Vec<_> = Path::new(artifact)
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    let mut path = dir.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return false;
        };
        let last = i + 1 == parts.len();
        if metadata.file_type().is_symlink() || (!last && !metadata.is_dir()) {
            return false;
        }
        if last && !(metadata.is_file() || metadata.is_dir()) {
            return false;
        }
    }
    !parts.is_empty()
}

/// Writes `text` to the file `path` of the run directory as a new file:
/// whatever the plugin left there (a link, a FIFO, a directory) is removed
/// first and the file is created with `create_new`, which never follows a
/// link.
fn write_run_file(path: &Path, text: &str) -> Result<()> {
    crate::infra::home::remove_tree(path)?;
    crate::config::trust::write_new(path, text)
}

/// Reads `result.json` of a run directory and checks it against the context.
pub fn read_result(
    dir: &Path,
    context: &Context,
) -> (ResultState, Option<PluginResult>, Option<String>) {
    let path = dir.join(RESULT_FILE);
    let text = match read_plugin_file(&path, RESULT_LIMIT) {
        Ok(Some(text)) => text,
        Ok(None) => {
            return (
                ResultState::Missing,
                None,
                Some(format!("the plugin wrote no {RESULT_FILE}")),
            );
        }
        Err(message) => return (ResultState::Invalid, None, Some(message)),
    };
    let result: PluginResult = match serde_json::from_str(&text) {
        Ok(result) => result,
        Err(err) => {
            return (
                ResultState::Invalid,
                None,
                Some(format!("cannot parse {RESULT_FILE}: {err}")),
            );
        }
    };
    match check_result(&result, dir, context) {
        Ok(()) => (ResultState::Valid, Some(result), None),
        Err(message) => (
            ResultState::Invalid,
            None,
            Some(format!("{RESULT_FILE}: {message}")),
        ),
    }
}

fn check_result(result: &PluginResult, dir: &Path, context: &Context) -> Result<(), String> {
    if result.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "schema_version {} is not {SCHEMA_VERSION}",
            result.schema_version
        ));
    }
    if result.plugin != context.plugin.name {
        return Err(format!(
            "plugin {:?} is not {:?}",
            result.plugin, context.plugin.name
        ));
    }
    if result.build_id != context.build.id {
        return Err(format!(
            "build_id {:?} is not {:?}",
            result.build_id, context.build.id
        ));
    }
    let failed = result
        .checks
        .iter()
        .any(|check| check.status == CheckStatus::Fail);
    match (result.status, failed) {
        (ResultStatus::Passed, true) => return Err("status passed with a failed check".into()),
        (ResultStatus::Failed, false) => return Err("status failed without a failed check".into()),
        _ => {}
    }
    for artifact in &result.artifacts {
        if let Some(name) = reserved_name(artifact) {
            return Err(format!(
                "artifact {artifact:?} is at or below {name}, which lunar keeps for itself"
            ));
        }
        if !artifact_in_run_dir(dir, artifact) {
            return Err(format!(
                "artifact {artifact:?} is not a file or directory of the run directory (reached without links)"
            ));
        }
    }
    Ok(())
}

/// lunar's exit code from the entry's exit code and the result (protocol §2.7).
pub fn outcome(
    exit_code: Option<i32>,
    signal: Option<i32>,
    state: ResultState,
    result: Option<&PluginResult>,
    error: Option<String>,
) -> (u8, Option<String>) {
    let status = result.map(|r| r.status);
    match exit_code {
        Some(EXIT_REJECTED) => (EXIT_CONFIG, None),
        Some(code @ (EXIT_PASSED | EXIT_FAILED)) => {
            if state != ResultState::Valid {
                return (EXIT_FAILURE, error);
            }
            match (code, status) {
                (EXIT_PASSED, Some(ResultStatus::Passed | ResultStatus::Skipped)) => {
                    (EXIT_OK, None)
                }
                (EXIT_FAILED, Some(ResultStatus::Failed)) => (EXIT_VERIFY, None),
                (code, status) => (
                    EXIT_FAILURE,
                    Some(format!(
                        "the entry exited with {code} but result.json says {}",
                        status.map_or("nothing", |s| s.as_str())
                    )),
                ),
            }
        }
        Some(code) => (
            EXIT_FAILURE,
            Some(format!("the entry exited with code {code}")),
        ),
        None => (
            EXIT_FAILURE,
            Some(format!(
                "the entry was killed by signal {}",
                signal.map_or("?".to_string(), |s| s.to_string())
            )),
        ),
    }
}

/// The highest descriptor lunar has open, from `/proc/self/fd`
/// ([`close_on_exec_from_3`]). Without /proc nothing shows which ones are
/// open, so an entry that must not get them does not start (lunar needs
/// /proc to find its own executable anyway).
pub(crate) fn highest_fd() -> Result<i32> {
    const CONTEXT: &str =
        "cannot list lunar's open descriptors in /proc/self/fd, which the entry must not get";
    let mut highest = 2;
    for entry in fs::read_dir("/proc/self/fd").context(CONTEXT)? {
        let name = entry.context(CONTEXT)?.file_name();
        if let Some(fd) = name.to_str().and_then(|name| name.parse::<i32>().ok()) {
            highest = highest.max(fd);
        }
    }
    Ok(highest)
}

/// The first argument with which lunar starts inside the sandbox as the
/// helper that execs the entry ([`exec_entry`]).
pub const EXEC_HELPER: &str = "__plugin-exec";

/// The helper that lunar starts inside the sandbox in place of the entry,
/// with `<fd> <program> <args>...`. It writes `S` to the pipe `fd` (so lunar
/// knows that bubblewrap set up the sandbox and started it), makes the pipe
/// close-on-exec and execs the entry; when the exec fails, it writes `E`
/// and the reason. Nothing else holds the pipe, so what lunar reads from it
/// says for certain whether the entry started under the isolation.
/// Returns the exit code when it cannot exec.
pub fn exec_entry(args: &[OsString]) -> i32 {
    use std::os::fd::FromRawFd;
    let fd = args.first().and_then(|a| a.to_str()?.parse::<i32>().ok());
    let (Some(fd), Some(program)) = (fd.filter(|fd| *fd > 2), args.get(1)) else {
        eprintln!("lunar: {EXEC_HELPER} is lunar's own helper inside the plugin sandbox");
        return 127;
    };
    // SAFETY: lunar passes the descriptor of the pipe's write end, which
    // this process owns from here on.
    let mut sync = unsafe { File::from_raw_fd(fd) };
    if sync.write_all(b"S").is_err() || set_close_on_exec(fd).is_err() {
        return 127;
    }
    let err = Command::new(program).args(&args[2..]).exec();
    let _ = write!(sync, "E{err}");
    eprintln!(
        "lunar: cannot start {}: {err}",
        display_text(&program.to_string_lossy())
    );
    127
}

/// What the helper's pipe says about the entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Started {
    /// The entry was exec'd in the sandbox.
    Yes,
    /// bubblewrap never started the helper: it could not set up the sandbox.
    NoSandbox,
    /// The sandbox was set up, but the entry could not be exec'd.
    NoExec(String),
}

fn started_from(sync: &[u8]) -> Started {
    match sync.strip_prefix(b"S") {
        None => Started::NoSandbox,
        Some([]) => Started::Yes,
        Some(rest) => Started::NoExec(
            String::from_utf8_lossy(rest.strip_prefix(b"E").unwrap_or(rest)).into_owned(),
        ),
    }
}

fn set_close_on_exec(fd: i32) -> std::io::Result<()> {
    set_fd_flags(fd, 1)
}

/// Sets the descriptor flags of `fd` (`FD_CLOEXEC` is 1).
fn set_fd_flags(fd: i32, flags: i32) -> std::io::Result<()> {
    unsafe extern "C" {
        fn fcntl(fd: std::os::raw::c_int, cmd: std::os::raw::c_int, ...) -> std::os::raw::c_int;
    }
    const F_SETFD: std::os::raw::c_int = 2;
    // SAFETY: fcntl only changes the flags of the descriptor.
    if unsafe { fcntl(fd, F_SETFD, flags) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Marks every file descriptor from 3 to `highest` close-on-exec in the
/// child about to exec bubblewrap, which passes on whatever it inherits:
/// a directory or terminal that lunar's caller left open (a jobserver
/// pipe, `exec 3<dir`) would otherwise reach the sandbox, and a directory
/// descriptor leads out of its mount namespace. Marking rather than
/// closing keeps the pipe through which the standard library reports a
/// failed exec. `keep`, the helper's pipe, is the one descriptor passed on:
/// it is made inheritable instead.
///
/// One by one up to the highest descriptor that /proc lists
/// ([`highest_fd`]). The standard library has no call for this and lunar
/// takes no libc crate, so `fcntl` is declared here; `F_SETFD` (2),
/// `FD_CLOEXEC` (1) and `EBADF` (9) are the same on every Linux
/// architecture.
pub(crate) fn close_on_exec_from_3(highest: i32, keep: i32) -> std::io::Result<()> {
    use std::os::raw::c_int;
    unsafe extern "C" {
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;
    const EBADF: i32 = 9;
    for fd in 3..=highest {
        // SAFETY: fcntl is async-signal-safe and only changes the flags of
        // the descriptor.
        if unsafe { fcntl(fd, F_SETFD, if fd == keep { 0 } else { FD_CLOEXEC }) } < 0 {
            let err = std::io::Error::last_os_error();
            // Not open (closed since /proc listed it, as the listing's own
            // descriptor is).
            if err.raw_os_error() != Some(EBADF) {
                return Err(err);
            }
        }
    }
    Ok(())
}

/// The cache directory of the plugin `name` from `origin` below
/// `$LUNAR_HOME`, keyed by who brings it: `plugin-cache/vendor/<key>/<name>`
/// or `plugin-cache/project/<key>/<name>`, where the key is the first 16
/// hex digits of the SHA-256 of the vendor's normalized URL (two projects
/// may both call their vendor `lunar`) or of the project root. Plugins of
/// one name from different origins or projects (a sandboxed vendor plugin
/// and a host plugin that overrides it, say) never share a cache. A
/// vendor's Rust plugins are built in `plugin-cache/vendor/<key>/_cargo`
/// ([`super::cargo`]), which no plugin's cache is, as a plugin's name has
/// no `_`.
pub fn cache_relative(origin: &Origin, name: &str, project_root: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = |bytes: &[u8]| crate::source::content::hex(&Sha256::digest(bytes))[..16].to_string();
    let base = Path::new("plugin-cache");
    match origin {
        Origin::Vendor { url, .. } => {
            let url = crate::config::trust::normalize(url).unwrap_or_else(|_| url.clone());
            base.join("vendor").join(key(url.as_bytes())).join(name)
        }
        // Never run against a build; named apart from every vendor's.
        Origin::Global { url, .. } => base.join("global").join(key(url.as_bytes())).join(name),
        Origin::Project => {
            let root = absolute(project_root);
            base.join("project")
                .join(key(root.as_os_str().as_encoded_bytes()))
                .join(name)
        }
    }
}

/// The variables that lunar sets for the entry.
const OWN_VARIABLES: [&str; 3] = [
    "LUNAR_PLUGIN_OUT",
    "LUNAR_PLUGIN_CONTEXT",
    "LUNAR_PLUGIN_CACHE",
];

/// The bubblewrap command (up to `--`) that runs `plugin` with `options`
/// ([`sandbox::args`]) and LUNAR_HOME `home`. In the scratch directory a
/// plugin that lunar extracted sees its directory there, and nothing else.
fn sandboxed(
    bwrap: &sandbox::Bwrap,
    options: Vec<OsString>,
    home: &Home,
    plugin: &Plugin,
) -> Result<Command> {
    let reach =
        sandbox::Reach::new(home, format!("plugin {}", plugin.name)).extracted(plugin, &plugin.dir);
    sandbox::command(bwrap, options, &reach)
}

fn repository_trust(origin: &Origin, trust: &Trust) -> (Option<String>, Option<PluginLevel>) {
    let normalized = match origin {
        Origin::Vendor { url, .. } => trust::normalize(url).ok(),
        Origin::Project | Origin::Global { .. } => None,
    };
    let level = normalized
        .as_deref()
        .and_then(|url| trust.entry(url))
        .map(|entry| entry.plugins);
    (normalized, level)
}

pub(super) fn permission_allowed(plugin: &Plugin, trust: &Trust) -> Result<(), ConfigError> {
    if plugin.origin.is_global() {
        return global_sandboxed(plugin);
    }
    let Some(url) = plugin.origin.repository() else {
        return Ok(());
    };
    let (normalized, cap) = repository_trust(&plugin.origin, trust);
    let permission = plugin.manifest.effective_permission();
    let cap = cap.unwrap_or_default();
    if permission.level() <= cap {
        return Ok(());
    }
    let shown = normalized
        .clone()
        .unwrap_or_else(|| trust::display_url(url));
    let mut error = ConfigError::new(format!(
        "plugin {} (from {}) has permission {permission}, which is over plugins = \"{cap}\" of {shown} in {TRUST_FILE}",
        plugin.name,
        plugin.origin.label(),
    ))
    .with_at(location(LOCK_FILE, None, Some(&format!("plugin {}", plugin.name))))
    .with_code("trust.unconfirmed")
    .with_hint("check the provider and confirm its permission with `lunar trust add <url> --plugins <level>`");
    if let Some(normalized) = normalized {
        error = error.with_next(trust::add_command(&normalized, Some(permission.level())));
    }
    Err(error)
}

/// That the global plugin `plugin` runs in the sandbox: global.toml
/// approves command plugins with permission sandbox only, and no
/// project's trust.toml caps or raises it.
fn global_sandboxed(plugin: &Plugin) -> Result<(), ConfigError> {
    if plugin.manifest.permission == Permission::Sandbox && plugin.manifest.runs() {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "plugin {} ({}) has permission {}, and a global plugin runs only in the sandbox",
        plugin.name,
        plugin.origin.label(),
        plugin.manifest.effective_permission()
    ))
    .with_code("trust.unconfirmed")
    .with_hint("global.toml approves command plugins with permission sandbox only; update the global vendor")
    .with_next("lunar vendor show --global"))
}

/// The whole environment of a sandboxed entry: `PATH` and `LANG` of lunar's
/// environment, its other `LUNAR_PLUGIN_*` variables, then `own`.
fn sandbox_env(own: &[(&str, &Path)]) -> Vec<(String, OsString)> {
    let mut env: Vec<(String, OsString)> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value)))
        .filter(|(key, _)| {
            key == "PATH"
                || key == "LANG"
                || (key.starts_with("LUNAR_PLUGIN_") && !OWN_VARIABLES.contains(&key.as_str()))
        })
        .collect();
    env.sort();
    env.extend(
        own.iter()
            .map(|(key, value)| (key.to_string(), value.as_os_str().to_os_string())),
    );
    env
}

/// Whether `--no-sandbox` may run `plugin` on the host: the project's
/// plugins always, a vendor's only when `trust`
/// gives its repository `plugins = "host"`. Otherwise the
/// `trust.unconfirmed` error, which says why the sandbox is missing
/// (`reason`).
fn host_allowed(plugin: &Plugin, trust: &Trust, reason: &str) -> Result<(), ConfigError> {
    if plugin.origin.is_global() {
        return Err(ConfigError::new(format!(
            "plugin {} ({}) runs only in the sandbox, and this host cannot sandbox it ({reason})",
            plugin.name,
            plugin.origin.label()
        ))
        .with_code("trust.unconfirmed")
        .with_hint("a global plugin never runs on the host; make bubblewrap work on this host")
        .with_next("lunar doctor"));
    }
    let Some(url) = plugin.origin.repository() else {
        return Ok(());
    };
    let (normalized, level) = repository_trust(&plugin.origin, trust);
    if level == Some(PluginLevel::Host) {
        return Ok(());
    }
    let shown = normalized
        .clone()
        .unwrap_or_else(|| trust::display_url(url));
    let mut err = ConfigError::new(format!(
        "plugin {} (from {}) has permission {} and this host cannot sandbox it ({reason}); --no-sandbox would run it on the host, which is over {} of {shown} in {TRUST_FILE}",
        plugin.name,
        plugin.origin.label(),
        plugin.manifest.permission,
        level.map_or_else(
            || "its entry, which is missing".to_string(),
            |level| format!("plugins = \"{level}\"")
        ),
    ))
    .with_at(location(LOCK_FILE, None, Some(&format!("plugin {}", plugin.name))))
    .with_code("trust.unconfirmed")
    .with_why(
        "--no-sandbox runs a vendor's plugin unisolated on the host, which trust.toml must allow for its repository with plugins = \"host\"",
    )
    .with_hint(
        "make bubblewrap work on this host (`lunar doctor`), or, only if you trust the repository's plugins with everything your user can reach, raise its plugins level to host; trust.toml is the project's: the level applies to everyone who uses the project, and to the repository's host plugins that a later lock brings",
    );
    if let Some(normalized) = &normalized {
        err = err.with_next(format!(
            "lunar trust add {} --plugins host",
            trust::shell_quote(normalized)
        ));
    }
    Err(err)
}

/// Whether `--no-sandbox` may put a vendor's `plugin` on the host as far
/// as its commit goes: the locked commit must be on the main branch of
/// the vendor's URL, checked now in temporary repositories below `tmp`.
/// `plugins = "host"` of trust.toml trusts the repository, not a commit
/// that only the local clone has, so a commit that is not on it, or that
/// cannot be checked, is refused (`trust.unconfirmed`) and never asked.
/// The project's plugins pass.
fn source_on_main(plugin: &Plugin, tmp: &Path) -> Result<(), ConfigError> {
    let Origin::Vendor { url, commit, .. } = &plugin.origin else {
        return Ok(());
    };
    let reason = match crate::build::provenance::check(tmp, url, commit) {
        crate::build::provenance::Provenance::OnMain => return Ok(()),
        crate::build::provenance::Provenance::NotOnMain => None,
        crate::build::provenance::Provenance::Unverifiable { reason } => Some(reason),
    };
    let shown = trust::normalize(url).unwrap_or_else(|_| trust::display_url(url));
    let mut message = format!(
        "plugin {} (from {}): commit {} is not on the main branch of {shown} (or could not be checked); --no-sandbox would run code on the host that the trusted URL does not have",
        plugin.name,
        plugin.origin.label(),
        trust::display_url(commit),
    );
    if let Some(reason) = reason {
        message.push_str(&format!(" (the check: {})", trust::display_url(&reason)));
    }
    Err(ConfigError::new(message)
        .with_at(location(LOCK_FILE, None, Some(&format!("plugin {}", plugin.name))))
        .with_code("trust.unconfirmed")
        .with_why(
            "--no-sandbox runs a vendor's plugin unisolated on the host, and trust.toml trusts the vendor's URL, not a commit that only the local clone has",
        )
        .with_hint(
            "make bubblewrap work on this host (`lunar doctor`), or get the locked commit onto the main branch of the vendor's URL (and check that lunar can reach it), then run the command again",
        ))
}

/// How the entry runs.
enum Isolation {
    /// In bubblewrap: `sandbox` and `network`.
    Bwrap(sandbox::Bwrap),
    /// On the host: `host`.
    Host,
    /// On the host by `--no-sandbox`: a `sandbox` or `network` plugin that
    /// this host cannot sandbox.
    Skipped(SandboxSkipped),
}

/// The isolation of `request`'s plugin, or the error that keeps it from
/// running: a `sandbox` or `network` plugin without a working bubblewrap
/// runs only with `--no-sandbox`, and a vendor's only within trust.toml.
fn isolation(request: &RunRequest) -> Result<Isolation> {
    let plugin = request.plugin;
    let permission = plugin.manifest.permission;
    let network = match permission {
        Permission::Host => {
            if request.no_sandbox {
                crate::infra::progress::note(&format!(
                    "--no-sandbox changes nothing: plugin {} has permission host and runs on the host anyway",
                    plugin.name
                ));
            }
            return Ok(Isolation::Host);
        }
        Permission::Sandbox => false,
        Permission::Network => true,
        Permission::None => return Err(super::keys::no_entry_error(plugin).into()),
    };
    match sandbox::available(&request.lunar_exe, network) {
        Ok(bwrap) => {
            if request.no_sandbox {
                crate::infra::progress::note(&format!(
                    "--no-sandbox changes nothing: bubblewrap works on this host, so plugin {} runs sandboxed ({permission})",
                    plugin.name
                ));
            }
            Ok(Isolation::Bwrap(bwrap))
        }
        Err(found) if request.no_sandbox && found.settled => {
            let reason = found.reason;
            host_allowed(plugin, request.trust, &reason)?;
            source_on_main(plugin, &request.home.tmp_dir()?)?;
            crate::infra::progress::warn(&format!(
                "plugin {} is not isolated (--no-sandbox): {reason}; it runs on the host and can read and write what your user can, and reach the network",
                plugin.name
            ));
            Ok(Isolation::Skipped(SandboxSkipped {
                requested: permission,
                reason,
            }))
        }
        Err(found) => Err(sandbox::unavailable(
            &plugin.name,
            permission.as_str(),
            &found,
            request.no_sandbox,
        )),
    }
}

/// How long lunar still reads what killed processes wrote, and waits for
/// the threads that copy the entry's output and feed its stdin, before it
/// leaves them: a process that left the entry's tree may hold a pipe.
const AFTER_KILL: Duration = Duration::from_secs(2);

/// Reads the entry's stderr on a thread of its own: every byte to `log`,
/// and the lines (a line longer than [`LINE_LIMIT`] in pieces) to the
/// returned channel, which closes at the end of the output. The channel
/// holds a few lines at most, so an entry writing faster than lunar shows
/// its lines waits as it did when lunar read the pipe itself.
fn read_lines(
    stderr: std::process::ChildStderr,
    log: Arc<Mutex<File>>,
) -> (mpsc::Receiver<Vec<u8>>, JoinHandle<()>) {
    let (send, lines) = mpsc::sync_channel::<Vec<u8>>(64);
    let reader = std::thread::spawn(move || {
        let mut stderr = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            let chunk = match stderr.fill_buf() {
                Ok([]) => break,
                Ok(chunk) => chunk,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let newline = chunk.iter().position(|&b| b == b'\n');
            let take = newline.map_or(chunk.len(), |i| i + 1);
            // `line` is sent when it is full, so there is always room.
            let used = take.min(LINE_LIMIT - line.len());
            if let Ok(mut file) = log.lock() {
                let _ = file.write_all(&chunk[..used]);
            }
            line.extend_from_slice(&chunk[..used]);
            stderr.consume(used);
            if (newline.is_some() && used == take) || line.len() == LINE_LIMIT {
                // lunar has stopped reading after a timeout: run.log still
                // gets the rest.
                let _ = send.send(std::mem::take(&mut line));
            }
        }
        if !line.is_empty() {
            let _ = send.send(line);
        }
    });
    (lines, reader)
}

/// Shows the lines of `lines` with `emit` until the channel closes (true)
/// or `until` passes (false). The clock is read before each line: a channel
/// that is never empty (an entry that writes faster than lunar shows its
/// lines) still returns a line when the time left is zero.
fn show_until(
    lines: &mpsc::Receiver<Vec<u8>>,
    until: Instant,
    emit: &mut impl FnMut(&[u8]),
) -> bool {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match lines.recv_timeout(left) {
            Ok(line) => emit(&line),
            Err(RecvTimeoutError::Disconnected) => return true,
            Err(RecvTimeoutError::Timeout) => return false,
        }
    }
}

/// Whether `thread` has finished by `until`.
fn done_by<T>(thread: &JoinHandle<T>, until: Instant) -> bool {
    let mut pause = Duration::from_millis(1);
    loop {
        if thread.is_finished() {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        std::thread::sleep(pause.min(until - now));
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

/// The exit status of `child` once it exits, or `None` when it has not
/// exited by `until`: it is not waited for then, so its process ID still
/// names it.
fn wait_until(child: &mut Child, until: Instant) -> std::io::Result<Option<ExitStatus>> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= until {
            return Ok(None);
        }
        std::thread::sleep(pause.min(until - now));
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

pub fn run(request: &RunRequest) -> Result<RunOutcome> {
    if !request.plugin.manifest.runs() {
        return Err(super::keys::no_entry_error(request.plugin).into());
    }
    let build = if request.exact {
        let (id, dist) = verify::resolve_build_id(request.home, request.build)?;
        build_info_at(id, &dist)?
    } else {
        build_info(request.home, request.build)?
    };
    let manifest = &request.plugin.manifest;
    let permission = manifest.permission;
    let timeout = request
        .timeout
        .or(manifest.timeout)
        .unwrap_or(DEFAULT_TIMEOUT)
        .clamp(1, MAX_TIMEOUT);
    // A plugin that has to be isolated and cannot be does not run (unless
    // --no-sandbox allows it), and no run directory is made for it.
    let (bwrap, skipped) = match isolation(request)? {
        Isolation::Bwrap(bwrap) => (Some(bwrap), None),
        Isolation::Host => (None, None),
        Isolation::Skipped(skipped) => (None, Some(skipped)),
    };
    // A Rust plugin is built with the isolation it runs with, before its
    // run directory is made.
    let built;
    let entry = match request.entry {
        Some(entry) => entry,
        None => {
            let how = match (&bwrap, &skipped) {
                (Some(bwrap), _) => super::cargo::BuildIsolation::Sandbox(bwrap),
                (None, Some(_)) => super::cargo::BuildIsolation::Unisolated,
                (None, None) => super::cargo::BuildIsolation::Host,
            };
            built = super::cargo::build(request.home, request.plugin, how)?;
            &built
        }
    };
    let cache_dir = absolute(&request.home.create_dir_all(cache_relative(
        &request.plugin.origin,
        &request.plugin.name,
        request.project_root,
    ))?);
    // Held until lunar has swept the cache after the run: runs of one
    // plugin take turns with its cache.
    let cache = tree::open_dir(&cache_dir)
        .with_context(|| format!("cannot open {}", cache_dir.display()))?;
    match cache.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            crate::infra::progress::step(
                crate::infra::progress::Verb::Staging,
                &format!(
                    "plugin {} cache {} (waiting for another run)",
                    request.plugin.name,
                    cache_dir.display()
                ),
                |_| {
                    cache
                        .lock()
                        .with_context(|| format!("cannot lock {}", cache_dir.display()))
                },
            )?;
        }
        Err(std::fs::TryLockError::Error(err)) => {
            return Err(err).with_context(|| format!("cannot lock {}", cache_dir.display()));
        }
    }
    let started = UtcTime::now();
    let (run_id, dir) = create_run_dir(&build.dist, &request.plugin.name, &started.compact())?;
    let context = Context {
        schema_version: SCHEMA_VERSION,
        plugin: PluginInfo {
            name: request.plugin.name.clone(),
            version: manifest.version.clone(),
            dir: request.plugin.dir.clone(),
        },
        run: RunInfo {
            id: run_id.clone(),
            dir: dir.clone(),
            args: request.args.to_vec(),
        },
        lunar: LunarInfo {
            exe: request.lunar_exe.clone(),
            argv_prefix: request.argv_prefix.clone(),
        },
        build,
        runner: request.runner.to_string(),
        jobs: request.jobs,
        requires: request.requires.clone(),
    };
    let context_text = serde_json::to_string_pretty(&context)? + "\n";
    let context_path = dir.join(CONTEXT_FILE);
    fs::write(&context_path, &context_text)
        .with_context(|| format!("cannot write {}", context_path.display()))?;

    let mut argv = vec![entry.program.display().to_string()];
    argv.extend(entry.args.iter().cloned());
    argv.extend(request.args.iter().cloned());
    let log_path = dir.join(LOG_FILE);
    let log =
        Arc::new(Mutex::new(File::create(&log_path).with_context(|| {
            format!("cannot create {}", log_path.display())
        })?));
    let own: [(&str, &Path); 3] = [
        ("LUNAR_PLUGIN_OUT", &dir),
        ("LUNAR_PLUGIN_CONTEXT", &context_path),
        ("LUNAR_PLUGIN_CACHE", &cache_dir),
    ];
    // The helper's pipe: what the helper writes to it says whether the
    // entry started in the sandbox.
    let (sync_read, sync_write) = match &bwrap {
        None => (None, None),
        Some(_) => {
            let (read, write) = std::io::pipe().context("cannot create a pipe")?;
            (Some(read), Some(write))
        }
    };
    let mut command = match &bwrap {
        None if skipped.is_some() => {
            // On the host by --no-sandbox: with the environment the
            // sandbox would give, not lunar's, and none of the descriptors
            // lunar inherited. That is all of the sandbox it keeps.
            let mut command = Command::new(&entry.program);
            command.args(&argv[1..]).env_clear().envs(sandbox_env(&own));
            let highest = highest_fd()?;
            // SAFETY: the closure only calls fcntl, which is
            // async-signal-safe, and allocates nothing.
            unsafe {
                command.pre_exec(move || close_on_exec_from_3(highest, -1));
            }
            command
        }
        None => {
            let mut command = Command::new(&entry.program);
            command.args(&argv[1..]);
            for (key, value) in own {
                command.env(key, value);
            }
            command
        }
        Some(bwrap) => {
            let env = sandbox_env(&own);
            let sync = sync_write.as_ref().map_or(-1, |w| {
                use std::os::fd::AsRawFd;
                w.as_raw_fd()
            });
            let options = sandbox::args(&Sandbox {
                network: permission == Permission::Network,
                disable_userns: bwrap.disable_userns,
                plugin_dir: &request.plugin.dir,
                program: &entry.program,
                helper: &request.lunar_exe,
                dist: &context.build.dist,
                run_dir: &dir,
                cache_dir: &cache_dir,
                env: &env,
            });
            let mut command = sandboxed(bwrap, options, request.home, request.plugin)?;
            command
                .arg(&request.lunar_exe)
                .arg(EXEC_HELPER)
                .arg(sync.to_string())
                .arg(&entry.program)
                .args(&argv[1..]);
            let highest = highest_fd()?;
            // SAFETY: the closure only calls fcntl, which is
            // async-signal-safe, and allocates nothing.
            unsafe {
                command.pre_exec(move || close_on_exec_from_3(highest, sync));
            }
            command
        }
    };
    let clock = Instant::now();
    let mut child = command
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| match &bwrap {
            None => format!("cannot start {}", entry.program.display()),
            Some(bwrap) => format!(
                "cannot start {} in {}",
                entry.program.display(),
                bwrap.program.display()
            ),
        })?;
    // Only bubblewrap and the helper hold the write end now. What the
    // helper writes is read as it comes, so that lunar need not wait for
    // the end of the pipe, which a process left behind may hold.
    drop(sync_write);
    let sync = Arc::new(Mutex::new(Vec::new()));
    let syncer = sync_read.map(|mut read| {
        let sync = Arc::clone(&sync);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 512];
            loop {
                match read.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut sync) = sync.lock()
                            && sync.len() < 4096
                        {
                            sync.extend_from_slice(&buffer[..n]);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })
    });
    // Every process a host entry starts inherits it: the marker by which a
    // timeout finds those that left the entry's tree. A sandboxed entry's
    // processes cannot leave bubblewrap's PID namespace.
    let marker = match &bwrap {
        None => Some([b"LUNAR_PLUGIN_OUT=", dir.as_os_str().as_bytes()].concat()),
        Some(_) => None,
    };
    let mut stdin = child.stdin.take().context("no stdin pipe")?;
    let feeder = std::thread::spawn(move || {
        // The entry may exit without reading its stdin; a broken pipe is fine.
        let _ = stdin.write_all(context_text.as_bytes());
    });
    let mut stdout = child.stdout.take().context("no stdout pipe")?;
    let stdout_log = Arc::clone(&log);
    let copier = std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut buffer) {
            if n == 0 {
                break;
            }
            if let Ok(mut file) = stdout_log.lock() {
                let _ = file.write_all(&buffer[..n]);
            }
        }
    });
    // run.log gets every byte; the terminal gets each line escaped, and a
    // line longer than LINE_LIMIT in pieces, so that a plugin writing
    // without a newline cannot grow lunar's memory without end. A thread
    // reads the lines, so that lunar can stop waiting for them when the
    // timeout runs out.
    let (lines, reader) = read_lines(
        child.stderr.take().context("no stderr pipe")?,
        Arc::clone(&log),
    );
    let mut first_line = None;
    let mut emit = |line: &[u8]| {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end_matches(['\n', '\r']);
        first_line.get_or_insert_with(|| text.to_string());
        crate::infra::progress::line(text);
    };
    let deadline = clock + Duration::from_secs(timeout);
    // The entry has finished when its stderr and stdout are closed and it
    // has exited, all before the deadline.
    let mut finished = show_until(&lines, deadline, &mut emit);
    finished = finished && done_by(&copier, deadline);
    let exited = match finished {
        true => wait_until(&mut child, deadline).context("cannot wait for the plugin entry")?,
        false => None,
    };
    let timed_out = exited.is_none();
    let (status, killed) = match exited {
        Some(status) => (Some(status), kill::Killed::default()),
        None => {
            let killed = kill::kill_tree(child.id(), marker.as_deref());
            crate::infra::progress::warn(&format!(
                "plugin {} did not finish within its timeout of {timeout} s: lunar killed the entry and every process it started ({} in all)",
                request.plugin.name, killed.signalled
            ));
            // An entry that has not died, stuck in the kernel, is left
            // without an exit status.
            let status = wait_until(&mut child, Instant::now() + AFTER_KILL)
                .context("cannot wait for the plugin entry")?;
            (status, killed)
        }
    };
    // What is left of the output, and the threads: briefly after a kill,
    // since a process that left the entry's tree may still hold a pipe
    // (it is not waited for), until the deadline otherwise.
    let until = match timed_out {
        true => Instant::now() + AFTER_KILL,
        false => deadline,
    };
    show_until(&lines, until, &mut emit);
    // The reader still writes what is left of the pipe to run.log, without
    // waiting for lunar to show it.
    drop(lines);
    // Every holder of the helper's pipe is normally gone with bubblewrap;
    // what the helper wrote first says enough when one is not.
    let after_exit = Instant::now() + AFTER_KILL;
    let entry_started = syncer.map(|thread| {
        if done_by(&thread, after_exit) {
            let _ = thread.join();
        }
        started_from(&sync.lock().map(|sync| sync.clone()).unwrap_or_default())
    });
    let logs_until = until.max(after_exit);
    for (thread, until) in [
        (reader, logs_until),
        (copier, logs_until),
        (feeder, after_exit),
    ] {
        if done_by(&thread, until) {
            let _ = thread.join();
        }
    }
    let seconds = clock.elapsed().as_secs_f64();
    // A sandboxed entry owns what it makes as lunar's user on the host
    // (root when lunar runs as root), and setuid and setgid bits keep
    // working outside the sandbox's nosuid mounts: lunar clears them, and
    // says so when it cannot.
    let set_id_problems: Option<Vec<String>> = bwrap.as_ref().map(|_| {
        let run_dir = tree::open_dir(&dir);
        let mut problems: Vec<String> = match &run_dir {
            Ok(run_dir) => tree::clear_set_id(run_dir),
            Err(err) => vec![format!(".: {err}")],
        }
        .into_iter()
        .map(|p| format!("run directory {p}"))
        .collect();
        problems.extend(
            tree::clear_set_id(&cache)
                .into_iter()
                .map(|p| format!("cache {p}")),
        );
        // What the sweep could not finish (a tree deeper than the open
        // file limit, say) may still hold a set-ID file: both directories
        // become 0700, through the descriptors the sweep used, so no
        // other user can reach it.
        if !problems.is_empty() {
            use std::os::unix::fs::PermissionsExt as _;
            let dirs = [
                ("run directory", run_dir.as_ref().ok()),
                ("cache", Some(&cache)),
            ];
            for (name, open) in dirs {
                let closed = open.map_or(Ok(()), |file| {
                    file.set_permissions(std::fs::Permissions::from_mode(0o700))
                });
                if let Err(err) = closed {
                    problems.push(format!("{name}: cannot make it 0700: {err}"));
                }
            }
        }
        problems
    });
    drop(cache);

    let (state, result, error) = read_result(&dir, &context);
    let (code, error) = outcome(
        status.and_then(|status| status.code()),
        status.and_then(|status| status.signal()),
        state,
        result.as_ref(),
        error,
    );
    // The helper's pipe, not the entry's output, says whether the entry
    // started in the sandbox.
    let not_started = matches!(entry_started, Some(Started::NoSandbox | Started::NoExec(_)));
    let error = match entry_started {
        Some(Started::NoSandbox) => Some(format!(
            "bubblewrap could not set up the sandbox, so the entry did not run under {permission} isolation{}",
            first_line
                .as_deref()
                .filter(|line| line.starts_with("bwrap: "))
                .map(|line| format!(": {line}"))
                .unwrap_or_default()
        )),
        Some(Started::NoExec(reason)) => Some(format!(
            "the entry could not be started in the sandbox, so it did not run under {permission} isolation: {}",
            display_text(&reason)
        )),
        _ => error,
    };
    // Whatever the entry did before, it did not finish; why it did not
    // start in the sandbox, if it did not, still counts.
    let (code, error) = match timed_out {
        true => {
            let mut text = format!(
                "the plugin did not finish within its timeout of {timeout} s (it had not exited, or had not closed its output), so lunar killed the entry and every process it started"
            );
            if killed.alive > 0 {
                text.push_str(&format!(
                    "; {} of them had not died {} s after SIGKILL (stuck in the kernel, a process dies when its system call returns)",
                    killed.alive,
                    kill::DEATH_WAIT.as_secs()
                ));
            }
            if let (true, Some(error)) = (not_started, &error) {
                text.push_str(&format!("; {error}"));
            }
            (EXIT_FAILURE, Some(text))
        }
        false => (code, error),
    };
    let (code, error) = match set_id_problems.as_deref() {
        Some(problems) if !problems.is_empty() => {
            let swept = format!(
                "lunar could not clear the setuid and setgid bits of everything the plugin left, so it made the run directory and the cache 0700: {}",
                display_text(&problems.join("; "))
            );
            (
                EXIT_FAILURE,
                Some(match error {
                    Some(error) => format!("{error}; {swept}"),
                    None => swept,
                }),
            )
        }
        _ => (code, error),
    };
    let record = RunRecord {
        schema_version: SCHEMA_VERSION,
        plugin: request.plugin.name.clone(),
        plugin_version: manifest.version.clone(),
        from: request.plugin.origin.label(),
        permission,
        isolation: match (&bwrap, not_started) {
            (_, true) => None,
            (Some(_), false) => Some(permission),
            (None, false) => Some(Permission::Host),
        },
        sandbox_skipped: skipped,
        set_id_cleared: set_id_problems.as_ref().map(Vec::is_empty),
        build_id: context.build.id.clone(),
        run_id,
        argv,
        args: request.args.to_vec(),
        started: started.iso(),
        seconds,
        timeout,
        timed_out,
        exit_code: status.and_then(|status| status.code()),
        signal: status.and_then(|status| status.signal()),
        result: state,
        error,
        outcome: code,
    };
    write_run_file(
        &dir.join(RUN_FILE),
        &(serde_json::to_string_pretty(&record)? + "\n"),
    )?;
    Ok(RunOutcome {
        record,
        result: result.filter(|_| state == ResultState::Valid),
        dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunar_plugin_api::Check;

    fn result(status: ResultStatus, failed: bool) -> PluginResult {
        PluginResult {
            schema_version: 1,
            plugin: "p".to_string(),
            plugin_version: "1".to_string(),
            build_id: "b".to_string(),
            status,
            summary: String::new(),
            checks: vec![Check::new("c", !failed)],
            metrics: vec![],
            artifacts: vec![],
            notes: vec![],
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-run-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plugins_of_one_name_from_different_origins_never_share_a_cache() {
        // Two projects may both call their vendor `lunar`.
        let vendor = |url: &str| Origin::Vendor {
            id: "lunar".to_string(),
            owner: "lunar".to_string(),
            url: url.to_string(),
            path: "plugins/bench".to_string(),
            commit: "0".repeat(40),
        };
        let caches = [
            cache_relative(
                &vendor("https://example.com/a/v.git"),
                "bench",
                Path::new("/a"),
            ),
            cache_relative(
                &vendor("https://example.com/b/v.git"),
                "bench",
                Path::new("/a"),
            ),
            cache_relative(&Origin::Project, "bench", Path::new("/a")),
            cache_relative(&Origin::Project, "bench", Path::new("/b")),
        ];
        for (i, one) in caches.iter().enumerate() {
            assert!(one.starts_with("plugin-cache"), "{one:?}");
            assert!(one.ends_with("bench"), "{one:?}");
            for other in &caches[i + 1..] {
                assert_ne!(one, other);
            }
        }
        assert_eq!(
            cache_relative(&Origin::Project, "bench", Path::new("/a")),
            cache_relative(&Origin::Project, "bench", Path::new("/a"))
        );
        // One repository however lunar.toml writes its URL.
        assert_eq!(
            cache_relative(&vendor("git@example.com:a/v.git"), "bench", Path::new("/a")),
            cache_relative(&vendor("https://example.com/a/v"), "bench", Path::new("/a"))
        );
        // A vendor without features keys its plugin by its own URL: two
        // spellings of it share a cache, and it never shares one with the
        // lunar vendor's plugin of that name.
        let extras = |url: &str| Origin::Vendor {
            id: "extras".to_string(),
            owner: "extras".to_string(),
            url: url.to_string(),
            path: "tools/bench".to_string(),
            commit: "1".repeat(40),
        };
        let own = cache_relative(
            &extras("https://example.com/c/x.git"),
            "bench",
            Path::new("/a"),
        );
        assert_eq!(
            own,
            cache_relative(&extras("git@example.com:c/x.git"), "bench", Path::new("/a"))
        );
        for other in &caches {
            assert_ne!(&own, other);
        }
    }

    #[test]
    fn what_a_plugin_leaves_is_never_followed_or_opened_as_a_special_file() {
        let dir = scratch("special");
        let outside = dir.join("outside.json");
        fs::write(&outside, "{\"secret\": 1}").unwrap();
        let run = dir.join("run");
        fs::create_dir(&run).unwrap();
        let result = run.join(RESULT_FILE);
        // A link to a host file, to /dev/zero, a FIFO and a directory are not read.
        for (what, make) in [
            (
                "link",
                Box::new(|p: &Path| std::os::unix::fs::symlink(&outside, p).unwrap())
                    as Box<dyn Fn(&Path)>,
            ),
            (
                "dev",
                Box::new(|p: &Path| std::os::unix::fs::symlink("/dev/zero", p).unwrap()),
            ),
            (
                "fifo",
                Box::new(|p: &Path| {
                    assert!(Command::new("mkfifo").arg(p).status().unwrap().success())
                }),
            ),
            ("dir", Box::new(|p: &Path| fs::create_dir(p).unwrap())),
        ] {
            make(&result);
            let message = read_plugin_file(&result, RESULT_LIMIT).unwrap_err();
            assert!(
                message.contains("is not a regular file"),
                "{what}: {message}"
            );
            crate::infra::home::remove_tree(&result).unwrap();
        }
        // A file over the limit is not read whole.
        fs::write(&result, "x".repeat(65)).unwrap();
        assert!(
            read_plugin_file(&result, 64)
                .unwrap_err()
                .contains("larger than 64 bytes")
        );
        fs::remove_file(&result).unwrap();
        assert_eq!(read_plugin_file(&result, 64), Ok(None));

        // run.json replaces a planted link instead of writing through it.
        let run_json = run.join(RUN_FILE);
        std::os::unix::fs::symlink(&outside, &run_json).unwrap();
        write_run_file(&run_json, "{}\n").unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{\"secret\": 1}");
        assert!(
            !fs::symlink_metadata(&run_json)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&run_json).unwrap(), "{}\n");
        // ... and a planted directory.
        fs::remove_file(&run_json).unwrap();
        fs::create_dir_all(run_json.join("deep")).unwrap();
        write_run_file(&run_json, "{}\n").unwrap();
        assert!(fs::symlink_metadata(&run_json).unwrap().is_file());

        // Artifacts: files and directories of the run directory, reached without links.
        fs::create_dir(run.join("report")).unwrap();
        fs::write(run.join("report/a.md"), "a").unwrap();
        std::os::unix::fs::symlink(&outside, run.join("out")).unwrap();
        std::os::unix::fs::symlink(&dir, run.join("up")).unwrap();
        std::os::unix::fs::symlink("/nonexistent", run.join("gone")).unwrap();
        assert!(artifact_in_run_dir(&run, "report/a.md"));
        assert!(artifact_in_run_dir(&run, "report"));
        for bad in [
            "out",
            "up/outside.json",
            "gone",
            "../outside.json",
            "/etc/passwd",
            "",
            "missing",
        ] {
            assert!(!artifact_in_run_dir(&run, bad), "{bad}");
        }
        // lunar's own names, even where the plugin made them real files or
        // directories: run.json is replaced after this check.
        let _ = fs::remove_file(run.join(RUN_FILE));
        fs::create_dir_all(run.join(RUN_FILE).join("deep")).unwrap();
        fs::write(run.join(RESULT_FILE), "{}").unwrap();
        for reserved in ["run.json/deep", "./run.json", "result.json"] {
            assert!(reserved_name(reserved).is_some(), "{reserved}");
            assert!(!artifact_in_run_dir(&run, reserved), "{reserved}");
        }
        assert_eq!(reserved_name("report/run.json"), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn plugin_from(origin: Origin) -> Plugin {
        Plugin {
            name: "probe".to_string(),
            dir: PathBuf::from("/p/probe"),
            manifest: super::super::Manifest {
                schema: 1,
                name: "probe".to_string(),
                version: "1".to_string(),
                description: String::new(),
                permission: Permission::Sandbox,
                timeout: None,
                entry: super::super::EntrySpec {
                    bin: None,
                    exec: Some(vec!["run.sh".to_string()]),
                    cargo: None,
                },
                table: None,
                keys: Default::default(),
                hooks: Vec::new(),
                gates: None,
                inspect: None,
                data: Vec::new(),
                commands: Vec::new(),
                reads: Vec::new(),
                mcp: Default::default(),
                requires: Vec::new(),
            },
            manifest_text: String::new(),
            origin,
            extracted: None,
        }
    }

    #[test]
    fn a_plugin_run_binds_only_a_plugin_that_lunar_extracted_from_the_scratch_directory() {
        let root = scratch("in-place");
        let home = Home::new(root.join("home"));
        // A vendor plugin read in place from a working tree in the scratch
        // directory, and the build it runs on.
        let tree = root.join("home/tmp/vendor");
        let dist = root.join("home/dist/b1");
        let run_dir = dist.join("plugins/probe/1");
        let cache_dir = root.join("home/plugin-cache/vendor/k/probe");
        for dir in [
            tree.join("plugins/probe"),
            run_dir.clone(),
            cache_dir.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let in_place = Plugin {
            dir: tree.join("plugins/probe"),
            ..plugin_from(Origin::Vendor {
                id: "lunar".to_string(),
                owner: "lunar".to_string(),
                url: "https://example.com/a/v.git".to_string(),
                path: "plugins/probe".to_string(),
                commit: String::new(),
            })
        };
        let program = in_place.dir.join("run.sh");
        let options = || {
            sandbox::args(&Sandbox {
                network: false,
                disable_userns: true,
                plugin_dir: &in_place.dir,
                program: &program,
                helper: Path::new("/usr/bin/env"),
                dist: &dist,
                run_dir: &run_dir,
                cache_dir: &cache_dir,
                env: &[],
            })
        };
        // No bubblewrap is started: the command is only made.
        let bwrap = sandbox::Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        let err = sandboxed(&bwrap, options(), &home, &in_place).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.sandbox_unsafe")
        );
        let text = format!("{err:#}");
        let tmp = root.join("home/tmp").canonicalize().unwrap();
        assert!(
            text.contains(&format!(
                "the sandbox of plugin probe would bind {}, which lies inside {}, the scratch directory",
                tmp.join("vendor/plugins/probe").display(),
                tmp.display()
            )),
            "{text}"
        );
        // Extracted there by lunar, the same directory is bound.
        let extracted = Plugin {
            extracted: Some(tree.clone()),
            ..in_place.clone()
        };
        sandboxed(&bwrap, options(), &home, &extracted).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn no_sandbox_runs_a_vendor_plugin_only_where_trust_allows_host() {
        let vendor = plugin_from(Origin::Vendor {
            id: "lunar".to_string(),
            owner: "lunar".to_string(),
            url: "https://example.com/a/v.git".to_string(),
            path: "plugins/probe".to_string(),
            commit: "0".repeat(40),
        });
        let trust = |level: &str| {
            Trust::parse(&format!(
                "schema = 1\ntrusted = [{{ url = \"example.com/a/v\", plugins = \"{level}\" }}]\n"
            ))
            .unwrap()
        };
        // The project's plugins are not capped.
        assert!(host_allowed(&plugin_from(Origin::Project), &Trust::default(), "r").is_ok());
        assert!(host_allowed(&vendor, &trust("host"), "r").is_ok());
        for level in ["none", "sandbox", "network"] {
            let err = host_allowed(&vendor, &trust(level), "no bwrap").unwrap_err();
            assert_eq!(err.details.code, Some("trust.unconfirmed"), "{level}");
            let message = err.problems.join("; ");
            assert!(message.contains("no bwrap"), "{message}");
            assert!(
                message.contains(&format!("over plugins = \"{level}\" of example.com/a/v")),
                "{message}"
            );
            assert_eq!(
                err.details.next,
                ["lunar trust add 'example.com/a/v' --plugins host"]
            );
        }
        // A vendor without features is capped by its own entry, not by the
        // lunar vendor's.
        let extras = plugin_from(Origin::Vendor {
            id: "extras".to_string(),
            owner: "extras".to_string(),
            url: "https://example.com/c/x.git".to_string(),
            path: "tools/probe".to_string(),
            commit: "1".repeat(40),
        });
        let err = host_allowed(&extras, &trust("host"), "no bwrap").unwrap_err();
        assert!(
            err.problems.join("; ").contains("example.com/c/x"),
            "{err:?}"
        );
        let both = Trust::parse(
            "schema = 1\ntrusted = [{ url = \"example.com/a/v\", plugins = \"sandbox\" }, { url = \"example.com/c/x\", plugins = \"host\" }]\n",
        )
        .unwrap();
        assert!(host_allowed(&extras, &both, "r").is_ok());
        assert!(host_allowed(&vendor, &both, "r").is_err());
        // A repository that trust.toml does not list at all.
        let err = host_allowed(&vendor, &Trust::default(), "no bwrap").unwrap_err();
        assert!(
            err.problems.join("; ").contains("which is missing"),
            "{err:?}"
        );
    }

    #[test]
    fn sandbox_skipped_is_recorded_with_the_permission_and_the_reason() {
        let skipped = SandboxSkipped {
            requested: Permission::Network,
            reason: "bwrap (bubblewrap) is not in PATH".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&skipped).unwrap(),
            serde_json::json!({"requested": "network", "reason": "bwrap (bubblewrap) is not in PATH"})
        );
    }

    #[test]
    fn lines_stop_at_the_deadline_while_the_entry_still_writes() {
        let (send, lines) = mpsc::sync_channel::<Vec<u8>>(64);
        for _ in 0..3 {
            send.send(b"x\n".to_vec()).unwrap();
        }
        let mut shown = 0;
        // Lines wait and the entry still writes (the sender lives), but no
        // time is left: none is shown.
        assert!(!show_until(&lines, Instant::now(), &mut |_: &[u8]| {
            shown += 1
        }));
        assert_eq!(shown, 0);
        // With time left, every line is shown and the end is seen.
        drop(send);
        let until = Instant::now() + Duration::from_secs(10);
        assert!(show_until(&lines, until, &mut |_: &[u8]| shown += 1));
        assert_eq!(shown, 3);
    }

    #[test]
    fn exit_codes_follow_the_table() {
        let valid = ResultState::Valid;
        let passed = result(ResultStatus::Passed, false);
        let skipped = result(ResultStatus::Skipped, false);
        let failed = result(ResultStatus::Failed, true);
        let code = |exit, state, r: Option<&PluginResult>| outcome(exit, None, state, r, None).0;
        assert_eq!(code(Some(0), valid, Some(&passed)), 0);
        assert_eq!(code(Some(0), valid, Some(&skipped)), 0);
        assert_eq!(code(Some(3), valid, Some(&failed)), 3);
        assert_eq!(code(Some(4), ResultState::Missing, None), 4);
        assert_eq!(code(Some(0), valid, Some(&failed)), 1);
        assert_eq!(code(Some(3), valid, Some(&passed)), 1);
        assert_eq!(code(Some(0), ResultState::Missing, None), 1);
        assert_eq!(code(Some(0), ResultState::Invalid, None), 1);
        assert_eq!(code(Some(2), valid, Some(&passed)), 1);
        assert_eq!(code(None, valid, Some(&passed)), 1);
    }
}
