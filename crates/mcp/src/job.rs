// SPDX-License-Identifier: Apache-2.0
//! Jobs: a long command (`check`, `build`, `verify qemu`, `kmi check`,
//! `package`) that runs on after the call that started it returns, and
//! after the server itself ends.
//!
//! A job lives in `.lunar/mcp/jobs/<id>/`: `job.json` (the tool, its
//! checked arguments and the shape the starting call asked for),
//! `marker` (the value of [`MARKER`] that lunar runs with, written before
//! lunar starts), `result.json` (lunar's document), `stderr.log`,
//! `supervisor.log` (what the supervisor itself printed), `cancel.json`
//! once a cancel was asked for, and `exit.json` (how the job ended),
//! written last.
//!
//! One job runs per project. The server takes the lock `jobs/lock`
//! (`flock`) and writes the job ID into it before it starts the
//! supervisor (`lunar mcp run-job <id>`, in a session of its own). The
//! supervisor inherits the locked descriptor across `exec`, so the lock is
//! held without a gap, and keeps it to itself: lunar and what lunar starts
//! inherit no descriptor. A job runs while the lock is held and names it.
//! The supervisor writes `exit.json` before it exits and releases the
//! lock, so a job whose lock is free without an `exit.json` is lost.
//!
//! The supervisor stops lunar: when it finds `cancel.json`, after the
//! job's time limit, or when lunar prints more than [`OUTPUT_LIMIT`], it
//! kills lunar and every process lunar started, also those that left
//! lunar's process tree (they carry [`MARKER`] in their environment, with
//! a value unique to the run). lunar gets the kernel's parent-death
//! signal, so that a supervisor killed from outside takes lunar with it
//! and frees the project. What lunar started may outlive it then: before
//! a server starts a job, with the lock in hand (so no supervisor runs),
//! it kills every process that carries the marker of a job that never
//! recorded its end. That is the only time a server signals a process of
//! a job.
//!
//! The supervisor never runs a command line from the job directory: it
//! checks the stored arguments again and builds the command line from the
//! tool table, like the server does.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use lunar_core::plugin::tree;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::child::{self, Lunar, OUTPUT_LIMIT, Printed};
use crate::error::error_doc;
use crate::store::{self, Store, read_in};
use crate::summary::Shape;
use crate::sys;
use crate::tools::{Request, Tool};

/// Jobs are kept for a day, at most this many.
const JOB_KEEP: usize = 20;
const JOB_DAYS: u64 = 1;
/// The poll interval the server suggests.
pub(crate) const POLL_SECONDS: u64 = 10;
/// How long a cancel waits for the job to stop before it answers.
pub(crate) const CANCEL_WAIT: Duration = Duration::from_secs(5);
/// How often the supervisor looks at lunar, a cancel and the output size.
const SUPERVISOR_POLL: Duration = Duration::from_millis(200);
/// How long a start waits for a lock held only for a moment (by a server
/// that looks whether a job runs, or that is starting one).
const START_TRIES: usize = 50;
const START_PAUSE: Duration = Duration::from_millis(20);
/// The environment variable that marks the processes of a job.
const MARKER: &str = lunar_core::infra::runner::JOB_MARKER;
const SMALL_FILE: u64 = 1 << 20;
/// The end of `supervisor.log` that a failed job's error keeps.
const LOG_TAIL: usize = 2000;

#[derive(Debug, Serialize, Deserialize)]
struct JobFile {
    tool: String,
    arguments: Map<String, Value>,
    /// The lunar command line, global options first: a call with the same
    /// one joins the job. The supervisor builds its own.
    argv: Vec<String>,
    /// The shape that the call that started the job asked for.
    #[serde(default)]
    shape: Shape,
    started: String,
    started_secs: u64,
}

/// `marker` of a job directory: the marker of the job's run, and the job
/// directory and the jobs directory it was written in (device and inode
/// each), so that a job directory copied or moved from another project
/// does not name that project's processes.
#[derive(Debug, Serialize, Deserialize)]
struct MarkerFile {
    value: String,
    dir: (u64, u64),
    jobs: (u64, u64),
}

/// The device and inode of the open directory `dir`.
fn identity(dir: &File) -> io::Result<(u64, u64)> {
    dir.metadata().map(|meta| (meta.dev(), meta.ino()))
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ExitFile {
    exit_code: Option<i32>,
    finished: String,
    finished_secs: u64,
    timed_out: bool,
    /// The time limit that ended the job, in minutes.
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_minutes: Option<u64>,
    cancelled: bool,
    /// Why the supervisor ended lunar, or lost or never had its result.
    error: Option<String>,
}

/// Whether `id` is a job ID: `YYYYMMDDTHHMMSSZ-<4 hex digits>`.
pub(crate) fn is_job_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    id.is_ascii()
        && bytes.len() == 21
        && store::is_stamp(&id[..16])
        && bytes[16] == b'-'
        && bytes[17..]
            .iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The state of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    /// The lock is free, but the job did not record its end.
    Lost,
}

impl State {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Lost => "lost",
        }
    }

    pub(crate) fn finished(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// A job and its state.
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) tool: Tool,
    pub(crate) started: String,
    pub(crate) started_secs: u64,
    pub(crate) finished_secs: Option<u64>,
    /// lunar's exit code, once the job has ended.
    pub(crate) exit_code: Option<i32>,
    /// The shape that the call that started the job asked for.
    pub(crate) shape: Shape,
    pub(crate) state: State,
}

impl Job {
    /// The document of `job_status`, and of a call that did not wait for
    /// the end.
    pub(crate) fn status_doc(&self) -> Map<String, Value> {
        let mut doc = Map::new();
        doc.insert("schema_version".into(), json!(1));
        doc.insert("job_id".into(), json!(self.id));
        doc.insert("tool".into(), json!(self.tool.name()));
        doc.insert("status".into(), json!(self.state.as_str()));
        doc.insert("started".into(), json!(self.started));
        doc.insert("seconds".into(), json!(self.seconds()));
        if self.state == State::Running {
            doc.insert("poll_after_seconds".into(), json!(POLL_SECONDS));
        }
        doc
    }

    /// How long the job ran, or runs so far.
    pub(crate) fn seconds(&self) -> u64 {
        self.finished_secs
            .unwrap_or_else(sys::now_secs)
            .saturating_sub(self.started_secs)
    }
}

fn io_doc(what: &str, err: &io::Error) -> Map<String, Value> {
    error_doc(
        "runtime.failed",
        &format!("{what}: {err}"),
        None,
        ".lunar/mcp must be a directory of lunar's user that nobody else may write, without links",
        &[],
        1,
    )
}

fn unknown(id: &str) -> Map<String, Value> {
    error_doc(
        "mcp.job_unknown",
        &format!("no job {id} in this project"),
        Some(
            "jobs are kept for a day, at most 20 of them, and belong to the project the server runs for",
        ),
        "start the tool again",
        &[],
        4,
    )
}

fn busy(running: Option<&str>) -> Map<String, Value> {
    let message = running.map_or_else(
        || "another job is starting in this project".to_string(),
        |id| format!("job {id} runs in this project"),
    );
    error_doc(
        "mcp.job_busy",
        &message,
        Some("one job runs per project at a time"),
        "wait for it (job_status) or cancel it (job_cancel), then start this one",
        &[],
        1,
    )
}

/// `jobs/lock`, made when missing: a regular file of lunar's user with one
/// name, never a link.
fn lock_file(jobs: &File) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(tree::no_follow())
        .open(tree::child_path(jobs, "lock"))?;
    store::check_own(&file, "jobs/lock")?;
    Ok(file)
}

/// The ID written in the lock.
fn lock_id(lock: &mut File) -> io::Result<String> {
    let mut id = String::new();
    lock.rewind()?;
    (&*lock).take(64).read_to_string(&mut id)?;
    Ok(id.trim().to_string())
}

/// The ID in the lock while it is held, `None` when it is free.
fn running_id(jobs: &File) -> io::Result<Option<String>> {
    holder(lock_file(jobs)?)
}

/// The ID of the job that holds `lock`, `None` when no job does.
fn holder(mut lock: File) -> io::Result<Option<String>> {
    match lock.try_lock() {
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => lock_id(&mut lock).map(Some),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// The directory of the job `id`; it must be lunar's user's alone.
fn job_dir(jobs: &File, id: &str) -> io::Result<File> {
    let dir = tree::open_child(jobs, OsStr::new(id), true)?;
    if let Some(why) = tree::not_own(&dir)? {
        return Err(io::Error::other(format!("{id}: {why}")));
    }
    Ok(dir)
}

fn read_json<T: for<'de> Deserialize<'de>>(dir: &File, name: &str) -> io::Result<T> {
    let bytes = read_in(dir, name, SMALL_FILE)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn write_json(dir: &File, name: &str, value: &impl Serialize) -> io::Result<()> {
    let mut file = tree::create_new_at(dir, OsStr::new(name), 0o600)?;
    file.write_all(&serde_json::to_vec_pretty(value).map_err(io::Error::other)?)
}

/// The end of the supervisor's own output, when it printed any.
fn supervisor_log(dir: &File) -> Option<String> {
    let bytes = read_in(dir, "supervisor.log", store::READ_LIMIT).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut start = text.len().saturating_sub(LOG_TAIL);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Some(text[start..].to_string())
}

/// The lunar command line of `request` that decides whether two calls
/// share a job: the global options and the tool's arguments.
fn command_line(lunar: &Lunar, request: &Request) -> Vec<String> {
    lunar
        .global
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .chain(request.argv.iter().cloned())
        .collect()
}

/// How a start went.
pub(crate) enum Started {
    New(String),
    /// A job with the same command line runs already.
    Same(String),
}

/// The jobs in `jobs` that never recorded their end, each with its marker
/// as lunar's processes carry it (`LUNAR_MCP_JOB=<value>`). Called with
/// the lock held, so none of them has a supervisor. A marker written in
/// another directory (the job directory was copied from another project)
/// is left out: its processes are that project's.
fn lost_markers(jobs: &File) -> Vec<(String, Vec<u8>)> {
    let Ok(entries) = tree::list_at(jobs) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|(_, is_dir)| *is_dir)
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|id| is_job_id(id))
        .filter_map(|id| job_dir(jobs, &id).ok().map(|dir| (id, dir)))
        .filter(|(_, dir)| !store::has(dir, "exit.json"))
        .filter_map(|(id, dir)| {
            let marker = read_json::<MarkerFile>(&dir, "marker").ok()?;
            // Only a value of this job's own form, written here.
            let here = identity(&dir).ok()? == marker.dir && identity(jobs).ok()? == marker.jobs;
            (here && is_marker_of(&id, &marker.value))
                .then(|| (id, format!("{MARKER}={}", marker.value).into_bytes()))
        })
        .collect()
}

/// The error of a start that found processes of lost jobs that did not
/// die when they were killed.
fn stuck(ids: &[String], alive: usize) -> Map<String, Value> {
    let why = format!(
        "they carry the marker of the lost job{} {}; a process in an uninterruptible system call dies only when the call returns",
        if ids.len() == 1 { "" } else { "s" },
        ids.join(", "),
    );
    error_doc(
        "mcp.job_busy",
        &format!(
            "{alive} process{} that a lost job left still run{} after {} killed",
            if alive == 1 { "" } else { "es" },
            if alive == 1 { "s" } else { "" },
            if alive == 1 { "it was" } else { "they were" },
        ),
        Some(&why),
        "start the tool again in a while; if they never end, restart the machine",
        &[],
        1,
    )
}

/// Whether `value` is a marker value of the job `id`: `<id>.<16 hex>`.
fn is_marker_of(id: &str, value: &str) -> bool {
    value
        .strip_prefix(id)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|hex| {
            hex.len() == 16
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

/// Starts the job of `request` (a call of a tool that runs as a job).
pub(crate) fn start(
    store: &Store,
    lunar: &Lunar,
    request: &Request,
) -> Result<Started, Map<String, Value>> {
    let jobs = store
        .sub_dir("jobs")
        .map_err(|err| io_doc("prepare .lunar/mcp/jobs", &err))?;
    let argv = command_line(lunar, request);
    let mut lock = lock_file(&jobs).map_err(|err| io_doc("open .lunar/mcp/jobs/lock", &err))?;
    // A job's supervisor holds the lock while the job runs, and the lock
    // names that job. A server that is starting a job holds it for a
    // moment before it names the new job, and one that looks whether a
    // lost job runs holds it for a moment too: then the lock names a job
    // that has ended, or a lost one, and the start waits. The caller runs
    // this off the async threads, so the waiting blocks nobody.
    let mut tries = 0;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                let id = lock_id(&mut lock).unwrap_or_default();
                let running = Some(id.as_str())
                    .filter(|id| is_job_id(id))
                    .and_then(|id| job_dir(&jobs, id).ok())
                    .filter(|dir| !store::has(dir, "exit.json"))
                    .and_then(|dir| read_json::<JobFile>(&dir, "job.json").ok());
                match running {
                    Some(job) if job.tool == request.tool.name() && job.argv == argv => {
                        return Ok(Started::Same(id));
                    }
                    Some(_) => return Err(busy(Some(&id))),
                    None if tries + 1 < START_TRIES => {
                        tries += 1;
                        std::thread::sleep(START_PAUSE);
                    }
                    None => return Err(busy(None)),
                }
            }
            Err(TryLockError::Error(err)) => {
                return Err(io_doc("lock .lunar/mcp/jobs/lock", &err));
            }
        }
    }
    // The lock names no job while this start runs: a lost job it names
    // would read as running, and another start would join it.
    lock.set_len(0)
        .map_err(|err| io_doc("write .lunar/mcp/jobs/lock", &err))?;
    // A job whose supervisor was killed may have left what lunar started:
    // it must not run beside the new job.
    let lost = lost_markers(&jobs);
    if !lost.is_empty() {
        let markers: Vec<&[u8]> = lost.iter().map(|(_, marker)| marker.as_slice()).collect();
        let killed = lunar_core::plugin::kill::kill_marked(&markers);
        if killed.alive > 0 {
            let ids: Vec<String> = lost.into_iter().map(|(id, _)| id).collect();
            return Err(stuck(&ids, killed.alive));
        }
    }
    let now = sys::now_secs();
    let mut id = String::new();
    for _ in 0..8 {
        let candidate = format!("{}-{}", sys::compact_utc(now), sys::random_hex4());
        match tree::make_dir_at(&jobs, OsStr::new(&candidate), 0o700) {
            Ok(()) => {
                id = candidate;
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_doc("create the job directory", &err)),
        }
    }
    if id.is_empty() {
        return Err(io_doc(
            "create the job directory",
            &io::Error::from(io::ErrorKind::AlreadyExists),
        ));
    }
    let dir = job_dir(&jobs, &id).map_err(|err| io_doc("open the job directory", &err))?;
    let job = JobFile {
        tool: request.tool.name().to_string(),
        arguments: request.arguments.clone(),
        argv,
        shape: request.shape.clone(),
        started: sys::rfc3339(now),
        started_secs: now,
    };
    write_json(&dir, "job.json", &job).map_err(|err| io_doc("write job.json", &err))?;
    lock.set_len(0)
        .and_then(|()| lock.rewind())
        .and_then(|()| lock.write_all(id.as_bytes()))
        .map_err(|err| io_doc("write .lunar/mcp/jobs/lock", &err))?;
    store::prune(&jobs, &id, JOB_KEEP, JOB_DAYS, is_job_id, true);
    let failed = |what: &str, err: &io::Error| {
        // The job ends here, as failed rather than lost.
        let _ = write_json(&dir, "exit.json", &ended(Some(format!("{what}: {err}"))));
        io_doc(what, err)
    };
    let log = tree::create_new_at(&dir, OsStr::new("supervisor.log"), 0o600)
        .map_err(|err| failed("create supervisor.log", &err))?;
    let mut command = std::process::Command::new(&lunar.program);
    command
        .args(&lunar.global)
        .args(["mcp", "run-job", &id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    let fd = lock.as_raw_fd();
    // SAFETY: the hook runs in the forked child before exec and calls only
    // setsid and fcntl, which are async-signal-safe; `fd` is the lock's
    // descriptor, open in the parent until spawn returns.
    unsafe {
        command.pre_exec(move || {
            sys::new_session()?;
            sys::keep_on_exec(fd)
        });
    }
    let mut supervisor = command
        .spawn()
        .map_err(|err| failed("start the job supervisor", &err))?;
    // The supervisor is the server's child: someone must reap it.
    std::thread::spawn(move || {
        let _ = supervisor.wait();
    });
    // The supervisor holds the lock from here on.
    drop(lock);
    Ok(Started::New(id))
}

/// `mcp.job_busy` when a job runs in the project now. A tool that asks
/// the user looks first, so that nobody is asked about a call that could
/// not start.
pub(crate) fn check_free(store: &Store) -> Result<(), Map<String, Value>> {
    let read = |err: &io::Error| io_doc("read .lunar/mcp/jobs/lock", err);
    match existing_lock(store.root()).map_err(|err| read(&err))? {
        // No lock file, no job.
        None => Ok(()),
        Some(lock) => match holder(lock) {
            Ok(None) => Ok(()),
            Ok(Some(id)) => Err(busy(Some(id.as_str()).filter(|id| is_job_id(id)))),
            Err(err) => Err(read(&err)),
        },
    }
}

/// `.lunar/mcp/jobs/lock` of the project `root` when it is there, opened
/// without making anything or following a link: asking makes nothing in
/// the project.
fn existing_lock(root: &Path) -> io::Result<Option<File>> {
    let missing = |err: &io::Error| err.kind() == io::ErrorKind::NotFound;
    let mut dir = File::open(root)?;
    // The guards of the store, which would refuse the job later: only
    // `.lunar` may be written by its group.
    for (name, group) in [(".lunar", true), ("mcp", false), ("jobs", false)] {
        dir = match tree::open_child(&dir, OsStr::new(name), true) {
            Ok(child) => child,
            Err(err) if missing(&err) => return Ok(None),
            Err(err) => return Err(err),
        };
        let problem = if group {
            tree::not_own_or_group(&dir)?
        } else {
            tree::not_own(&dir)?
        };
        if let Some(why) = problem {
            return Err(io::Error::other(format!("{name}: {why}")));
        }
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(tree::no_follow())
        .open(tree::child_path(&dir, "lock"));
    match lock {
        Ok(lock) => {
            store::check_own(&lock, "jobs/lock")?;
            Ok(Some(lock))
        }
        Err(err) if missing(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// A new export ID of `publish`, in the form of a job ID, whose directory
/// below [`crate::tools::PUBLISH_DIR`] does not exist now. Asking makes
/// nothing: the server makes `.lunar/mcp/publish` once the user agrees
/// ([`publish_dir`]), and the export refuses a directory that is not empty.
pub(crate) fn export_id(store: &Store) -> Result<String, Map<String, Value>> {
    let dir = store.root().join(crate::tools::PUBLISH_DIR);
    for _ in 0..8 {
        let id = format!(
            "{}-{}",
            sys::compact_utc(sys::now_secs()),
            sys::random_hex4()
        );
        if dir
            .join(&id)
            .symlink_metadata()
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            return Ok(id);
        }
    }
    Err(io_doc(
        "name the export directory",
        &io::Error::from(io::ErrorKind::AlreadyExists),
    ))
}

/// `.lunar/mcp/publish`, made when missing, a directory of lunar's user
/// alone, for an export the user agreed to.
pub(crate) fn publish_dir(store: &Store) -> Result<(), Map<String, Value>> {
    store
        .sub_dir("publish")
        .map(drop)
        .map_err(|err| io_doc("prepare .lunar/mcp/publish", &err))
}

/// An end record written now.
fn ended(error: Option<String>) -> ExitFile {
    let now = sys::now_secs();
    ExitFile {
        finished: sys::rfc3339(now),
        finished_secs: now,
        error,
        ..ExitFile::default()
    }
}

/// The job `id` and its state.
pub(crate) fn find(store: &Store, id: &str) -> Result<Job, Map<String, Value>> {
    if !is_job_id(id) {
        return Err(unknown(id));
    }
    let jobs = store
        .sub_dir("jobs")
        .map_err(|err| io_doc("open .lunar/mcp/jobs", &err))?;
    let dir = match job_dir(&jobs, id) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(unknown(id)),
        Err(err) => return Err(io_doc("open the job directory", &err)),
    };
    let job: JobFile = read_json(&dir, "job.json").map_err(|err| io_doc("read job.json", &err))?;
    let Some(tool) = Tool::by_name(&job.tool) else {
        return Err(unknown(id));
    };
    // The end first, and the lock only for a job without one, so that
    // nothing takes the lock while a job runs. The supervisor records the
    // end before it lets the lock go: a lock found free means that the
    // end is on disk if the job recorded one, so the end is read again.
    let mut exit = read_json::<ExitFile>(&dir, "exit.json").ok();
    let mut running = false;
    if exit.is_none() {
        running = running_id(&jobs).map_err(|err| io_doc("read .lunar/mcp/jobs/lock", &err))?
            == Some(id.to_string());
        if !running {
            exit = read_json::<ExitFile>(&dir, "exit.json").ok();
        }
    }
    let state = match &exit {
        Some(exit) if exit.cancelled => State::Cancelled,
        Some(exit) => {
            let failed = exit.timed_out
                || exit.error.is_some()
                || read_in(&dir, "result.json", store::READ_LIMIT)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_none_or(|doc| doc.get("error").is_some() || !doc.is_object());
            if failed {
                State::Failed
            } else {
                State::Succeeded
            }
        }
        None if running => State::Running,
        None => State::Lost,
    };
    Ok(Job {
        id: id.to_string(),
        tool,
        started: job.started,
        started_secs: job.started_secs,
        finished_secs: exit.as_ref().map(|exit| exit.finished_secs),
        exit_code: exit.and_then(|exit| exit.exit_code),
        shape: job.shape,
        state,
    })
}

/// lunar's document of a finished job, its exit code and the stderr lines
/// the result keeps.
pub(crate) fn result(store: &Store, job: &Job) -> (Map<String, Value>, Option<i32>, Vec<String>) {
    let mut lines = Vec::new();
    let opened = store
        .sub_dir("jobs")
        .and_then(|jobs| job_dir(&jobs, &job.id));
    let dir = match opened {
        Ok(dir) => dir,
        Err(err) => return (io_doc("open the job directory", &err), None, lines),
    };
    let stderr = read_in(&dir, "stderr.log", store::READ_LIMIT).unwrap_or_default();
    child::stderr_lines(&stderr, &mut lines);
    match job.state {
        State::Succeeded | State::Failed => {
            let exit = read_json::<ExitFile>(&dir, "exit.json").unwrap_or_default();
            let code = exit.exit_code;
            if exit.timed_out {
                let limit = exit
                    .limit_minutes
                    .map_or_else(|| "its time limit".to_string(), |m| format!("{m} minutes"));
                let doc = error_doc(
                    "mcp.timeout",
                    &format!("job {} ran longer than {limit} and was ended", job.id),
                    None,
                    "start it again with a larger timeout_minutes (at most 360), or run the command in a terminal to see where it hangs",
                    &[],
                    1,
                );
                return (doc, code, lines);
            }
            if let Some(error) = exit.error {
                let doc = error_doc(
                    "mcp.child_failed",
                    &format!("job {}: {error}", job.id),
                    supervisor_log(&dir).as_deref(),
                    "start the tool again; run the command in a terminal if it fails again",
                    &[],
                    1,
                );
                return (doc, code, lines);
            }
            let printed = Printed {
                stdout: read_in(&dir, "result.json", store::READ_LIMIT).unwrap_or_default(),
                stderr,
                code,
            };
            (child::document(&printed), code, lines)
        }
        State::Lost => {
            let why = supervisor_log(&dir).unwrap_or_else(|| {
                "its supervisor was killed, or the machine restarted, before lunar finished".into()
            });
            let doc = error_doc(
                "mcp.child_failed",
                &format!("job {} ended without a result", job.id),
                Some(&why),
                "start the tool again",
                &[],
                1,
            );
            (doc, None, lines)
        }
        State::Running | State::Cancelled => (job.status_doc(), None, lines),
    }
}

/// Asks the supervisor of the job `id` to stop it, when it runs, by
/// writing `cancel.json`. Returns the job as found right after.
pub(crate) fn request_cancel(store: &Store, id: &str) -> Result<Job, Map<String, Value>> {
    let job = find(store, id)?;
    if job.state != State::Running {
        return Ok(job);
    }
    let dir = store
        .sub_dir("jobs")
        .and_then(|jobs| job_dir(&jobs, id))
        .map_err(|err| io_doc("open the job directory", &err))?;
    match write_json(
        &dir,
        "cancel.json",
        &json!({ "requested": sys::rfc3339(sys::now_secs()) }),
    ) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(io_doc("write cancel.json", &err)),
    }
    find(store, id)
}

/// `lunar mcp run-job <id>`: runs the job and records its end.
pub fn run_job(store: &Store, lunar: &Lunar, id: &str) -> Result<(), String> {
    use std::io::IsTerminal as _;
    if std::io::stdin().is_terminal() {
        return Err("lunar mcp run-job is started by lunar mcp, not on a terminal".into());
    }
    // The lock came with the supervisor; nothing it starts gets a copy.
    sys::close_on_exec_above_stderr().map_err(|e| format!("descriptors: {e}"))?;
    if !is_job_id(id) {
        return Err(format!("{id:?} is not a job ID"));
    }
    let jobs = store.sub_dir("jobs").map_err(|e| e.to_string())?;
    let dir = job_dir(&jobs, id).map_err(|e| format!("job {id}: {e}"))?;
    let job: JobFile = read_json(&dir, "job.json").map_err(|e| format!("job.json: {e}"))?;
    let exit = supervise(store, lunar, id, (&jobs, &dir), job);
    write_json(&dir, "exit.json", &exit).map_err(|e| format!("exit.json: {e}"))
}

/// Kills lunar, which has not been waited for yet (so its process ID still
/// names it), and every process that lunar started.
fn stop(child: &mut std::process::Child, marker: &str, exit: ExitFile) -> ExitFile {
    lunar_core::plugin::kill::kill_tree(child.id(), Some(marker.as_bytes()));
    let _ = child.wait();
    exit
}

/// Runs lunar for the job and says how it ended.
fn supervise(
    store: &Store,
    lunar: &Lunar,
    id: &str,
    (jobs, dir): (&File, &File),
    job: JobFile,
) -> ExitFile {
    let Some(tool) = Tool::by_name(&job.tool).filter(|tool| tool.is_job()) else {
        return ended(Some(format!(
            "job.json: {:?} is not a tool that runs as a job",
            job.tool
        )));
    };
    // The command line comes from the tool table, never from the file.
    let request = match tool.parse_stored(Some(job.arguments), Some(store.root())) {
        Ok(request) => request,
        Err(err) => return ended(Some(format!("job.json: {err}"))),
    };
    if store::has(dir, "cancel.json") {
        return ExitFile {
            cancelled: true,
            ..ended(None)
        };
    }
    let open = |name: &str| {
        tree::create_new_at(dir, OsStr::new(name), 0o600)
            .and_then(|file| Ok((file.try_clone()?, file)))
            .map_err(|e| format!("{name}: {e}"))
    };
    let (stdout, watch_out) = match open("result.json.part") {
        Ok(files) => files,
        Err(error) => return ended(Some(error)),
    };
    let (stderr, watch_err) = match open("stderr.log") {
        Ok(files) => files,
        Err(error) => return ended(Some(error)),
    };
    // Unique to this run of this job, so that no other project's job (with
    // the same ID by chance) shares it.
    let token = format!(
        "{id}.{}{}{}{}",
        sys::random_hex4(),
        sys::random_hex4(),
        sys::random_hex4(),
        sys::random_hex4()
    );
    let marker = format!("{MARKER}={token}");
    // Written before lunar starts, so that a server can find what lunar
    // started when this supervisor dies before it records the end.
    let written = identity(dir)
        .and_then(|dir_id| Ok((dir_id, identity(jobs)?)))
        .and_then(|(dir_id, jobs_id)| {
            write_json(
                dir,
                "marker",
                &MarkerFile {
                    value: token.clone(),
                    dir: dir_id,
                    jobs: jobs_id,
                },
            )
        });
    if let Err(e) = written {
        return ended(Some(format!("marker: {e}")));
    }
    let supervisor = std::process::id();
    let mut command = lunar.std_command(&request.argv);
    command.env(MARKER, &token).stdout(stdout).stderr(stderr);
    // SAFETY: the hook runs in the forked child before exec and calls only
    // prctl and getppid, which are async-signal-safe.
    unsafe {
        // lunar ends with the supervisor: a supervisor killed from outside
        // leaves no lunar running without a lock.
        command.pre_exec(move || sys::die_with_parent(supervisor));
    }
    let spawned = command.spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return ended(Some(format!("{}: {e}", lunar.program.display()))),
    };
    let size = |file: &File| file.metadata().map_or(0, |m| m.len());
    let deadline = Instant::now() + Duration::from_secs(request.minutes * 60);
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {}
            Err(e) => {
                return stop(
                    &mut child,
                    &marker,
                    ended(Some(format!("waiting for lunar: {e}"))),
                );
            }
        }
        if store::has(dir, "cancel.json") {
            return stop(
                &mut child,
                &marker,
                ExitFile {
                    cancelled: true,
                    ..ended(None)
                },
            );
        }
        if Instant::now() >= deadline {
            return stop(
                &mut child,
                &marker,
                ExitFile {
                    timed_out: true,
                    limit_minutes: Some(request.minutes),
                    ..ended(None)
                },
            );
        }
        if size(&watch_out) > OUTPUT_LIMIT || size(&watch_err) > OUTPUT_LIMIT {
            return stop(
                &mut child,
                &marker,
                ended(Some(format!(
                    "lunar printed more than {} MiB",
                    OUTPUT_LIMIT >> 20
                ))),
            );
        }
        std::thread::sleep(SUPERVISOR_POLL);
    };
    // What lunar printed between the last look and its end counts too;
    // what lunar started and left may still be printing.
    if size(&watch_out) > OUTPUT_LIMIT || size(&watch_err) > OUTPUT_LIMIT {
        lunar_core::plugin::kill::kill_marked(&[marker.as_bytes()]);
        return ExitFile {
            exit_code: code,
            ..ended(Some(format!(
                "lunar printed more than {} MiB",
                OUTPUT_LIMIT >> 20
            )))
        };
    }
    let kept = std::fs::rename(
        tree::child_path(dir, "result.json.part"),
        tree::child_path(dir, "result.json"),
    );
    ExitFile {
        exit_code: code,
        ..ended(kept.err().map(|e| format!("result.json: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers() {
        let id = "20261207T010203Z-0a1f";
        assert!(is_marker_of(id, "20261207T010203Z-0a1f.0123456789abcdef"));
        assert!(!is_marker_of(id, "20261207T010203Z-0a1f.0123456789ABCDEF"));
        assert!(!is_marker_of(id, "20261207T010203Z-0a1f.0123"));
        assert!(!is_marker_of(id, "20261207T010203Z-0b1f.0123456789abcdef"));
        assert!(!is_marker_of(id, "20261207T010203Z-0a1f"));
    }

    #[test]
    fn job_ids() {
        assert!(is_job_id("20261207T010203Z-0a1f"));
        assert!(!is_job_id("20261207T010203Z-0A1F"));
        assert!(!is_job_id("20261207T010203Z_0a1f"));
        assert!(!is_job_id("../../20261207T0102"));
        assert!(!is_job_id("lock"));
        // A multi-byte character is refused, not a panic.
        assert!(!is_job_id("20261207T01020\u{e9}-0a1"));
        assert!(!is_job_id(
            "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}-0a1f"
        ));
    }
}
