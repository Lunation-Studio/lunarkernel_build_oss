// SPDX-License-Identifier: Apache-2.0
//! Running one lunar command for a tool: the same lunar binary, the global
//! options the server started with, `--json`, and the arguments the tool
//! table built. No shell, stdin from `/dev/null`, the environment as it
//! is. A child hands the command over to the pinned lunar like any other
//! lunar command does, so the result comes from the pinned version.

use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt as _;
use tokio::sync::Semaphore;

use crate::error::error_doc;
use crate::sys;

/// At most this many children run at once; more calls wait.
const PARALLEL: usize = 4;
/// A child that runs longer is killed (`mcp.timeout`).
pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);
/// The most bytes read from a child's stdout or stderr.
pub(crate) const OUTPUT_LIMIT: u64 = 64 << 20;
/// The stderr lines that the result keeps, and their length.
const STDERR_LINES: usize = 20;
const STDERR_WIDTH: usize = 300;
/// The most bytes of those lines together.
const STDERR_BYTES: usize = 4096;

/// How the server runs lunar.
pub struct Lunar {
    pub(crate) program: PathBuf,
    /// The global options, `--project` included, before `--json`.
    pub(crate) global: Vec<OsString>,
    permits: Arc<Semaphore>,
}

/// What a finished child printed.
pub(crate) struct Printed {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) code: Option<i32>,
}

pub(crate) enum Run {
    Done(Printed),
    TimedOut,
    Cancelled,
    /// It printed more than [`OUTPUT_LIMIT`] and was ended.
    TooBig,
    /// The child did not start.
    NotStarted(String),
}

impl Lunar {
    pub fn new(program: PathBuf, global: Vec<OsString>) -> Self {
        Self {
            program,
            global,
            permits: Arc::new(Semaphore::new(PARALLEL)),
        }
    }

    /// The command line of `argv` as a std command, for the job supervisor.
    pub(crate) fn std_command(&self, argv: &[String]) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command
            .args(&self.global)
            .arg("--json")
            .args(argv)
            .stdin(Stdio::null());
        command
    }

    /// Runs `lunar ... --json <argv>`, killed after [`TIMEOUT`] (counted
    /// from its start, not from the wait for a free slot) or when
    /// `cancelled` completes.
    pub(crate) async fn run(&self, argv: &[String], cancelled: impl Future<Output = ()>) -> Run {
        self.run_within(argv, TIMEOUT, cancelled).await
    }

    /// [`Lunar::run`] with the time limit `limit` instead of [`TIMEOUT`].
    pub(crate) async fn run_within(
        &self,
        argv: &[String],
        limit: Duration,
        cancelled: impl Future<Output = ()>,
    ) -> Run {
        tokio::pin!(cancelled);
        let _permit = tokio::select! {
            permit = self.permits.acquire() => match permit {
                Ok(permit) => permit,
                Err(_) => return Run::NotStarted("the server is shutting down".into()),
            },
            () = &mut cancelled => return Run::Cancelled,
        };
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.global)
            .arg("--json")
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Its own process group, so that a timeout ends the git and
            // other processes it started too.
            .process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Run::NotStarted(format!("{}: {err}", self.program.display()));
            }
        };
        let pid = child.id();
        // A call dropped before it ends (the client went away) kills the
        // whole group, not only lunar as `kill_on_drop` does.
        let mut guard = Group(pid);
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Run::NotStarted("no pipes to the child".into());
        };
        let finished = {
            // A stream past the limit kills the group at once: the child
            // would block on a full pipe, and the other stream would never
            // end. The child is not waited for yet, so `pid` still names
            // its group.
            let kill_group = || {
                if let Some(pid) = pid {
                    sys::signal(-(pid as i32), sys::SIGKILL);
                }
            };
            // The other stream is not read to its end then: a process
            // that left the group may hold it open.
            let overflow = tokio::sync::Notify::new();
            let capped = async |stream: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
                                into: &mut Vec<u8>| {
                let read = stream.take(OUTPUT_LIMIT + 1).read_to_end(into).await;
                if into.len() as u64 > OUTPUT_LIMIT {
                    kill_group();
                    overflow.notify_one();
                }
                read
            };
            let work = async {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let (mut stdout, mut stderr) = (stdout, stderr);
                let reads = async {
                    tokio::join!(capped(&mut stdout, &mut out), capped(&mut stderr, &mut err),)
                };
                let read = tokio::select! {
                    (read_out, read_err) = reads => read_out.and(read_err),
                    () = overflow.notified() => return Err(Run::TooBig),
                };
                let status = child.wait().await;
                Ok((out, err, status, read))
            };
            tokio::select! {
                result = tokio::time::timeout(limit, work) => match result {
                    Ok(done) => done,
                    Err(_) => Err(Run::TimedOut),
                },
                () = &mut cancelled => Err(Run::Cancelled),
            }
        };
        match finished {
            Ok((stdout, stderr, status, read)) => {
                // Waited for: its process ID may name another process now.
                guard.0 = None;
                // Both reads may end in the poll that found too much.
                if stdout.len() as u64 > OUTPUT_LIMIT || stderr.len() as u64 > OUTPUT_LIMIT {
                    return Run::TooBig;
                }
                if let Err(err) = read {
                    return Run::NotStarted(format!("reading the output of lunar: {err}"));
                }
                Run::Done(Printed {
                    stdout,
                    stderr,
                    code: status.ok().and_then(|s| s.code()),
                })
            }
            Err(why) => {
                if let Some(pid) = guard.0.take() {
                    sys::signal(-(pid as i32), sys::SIGKILL);
                }
                let _ = child.wait().await;
                why
            }
        }
    }
}

/// The process group of a child that has not been waited for; dropped,
/// it kills the group.
struct Group(Option<u32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            sys::signal(-(pid as i32), sys::SIGKILL);
        }
    }
}

/// The stderr lines that the result keeps: the `warning:` and `note:`
/// lines, at most [`STDERR_LINES`], each cut to [`STDERR_WIDTH`]
/// characters, without repeats.
pub(crate) fn stderr_lines(stderr: &[u8], into: &mut Vec<String>) {
    for line in String::from_utf8_lossy(stderr).lines() {
        let line = line.trim_end();
        if !(line.starts_with("warning:") || line.starts_with("note:")) {
            continue;
        }
        // Control characters would grow in JSON; they say nothing here.
        let mut kept: String = line
            .chars()
            .filter(|c| !c.is_control())
            .take(STDERR_WIDTH)
            .collect();
        if line.chars().filter(|c| !c.is_control()).count() > STDERR_WIDTH {
            kept.push('…');
        }
        let used: usize = into.iter().map(String::len).sum();
        if into.len() < STDERR_LINES && used + kept.len() <= STDERR_BYTES && !into.contains(&kept) {
            into.push(kept);
        }
    }
}

/// The last [`STDERR_LINES`] lines of stderr, for a child that printed no
/// document.
fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(STDERR_LINES);
    lines[start..]
        .iter()
        .map(|l| l.chars().take(STDERR_WIDTH).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// lunar's document from a finished child: an object whose first key is
/// `schema_version`; anything else is `mcp.child_failed`.
pub(crate) fn document(printed: &Printed) -> Map<String, Value> {
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&printed.stdout)
        && map.keys().next().is_some_and(|k| k == "schema_version")
    {
        return map;
    }
    let code = printed
        .code
        .map_or_else(|| "a signal".to_string(), |c| c.to_string());
    let tail = stderr_tail(&printed.stderr);
    error_doc(
        "mcp.child_failed",
        &format!("lunar printed no JSON document (it exited with {code})"),
        (!tail.is_empty()).then_some(tail.as_str()),
        "read the end of its stderr in `why`; run the command in a terminal to see all of it",
        &[],
        1,
    )
}

/// The `mcp` key of a result.
pub(crate) fn mcp_key(exit_code: Option<i32>, stderr: &[String], full: Option<&str>) -> Value {
    let mut mcp = Map::new();
    mcp.insert("exit_code".into(), json!(exit_code));
    mcp.insert("stderr".into(), json!(stderr));
    if let Some(full) = full {
        mcp.insert("full_document".into(), json!(full));
    }
    Value::Object(mcp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// `sh -c <script>`: `run` adds `--json` and the arguments after it.
    fn shell(script: &str) -> Lunar {
        Lunar::new("sh".into(), vec!["-c".into(), script.into()])
    }

    #[test]
    fn output_past_the_limit_ends_the_child_at_once() {
        let started = std::time::Instant::now();
        let script = format!("head -c {} /dev/zero; sleep 60", OUTPUT_LIMIT + 1);
        let run = block_on(shell(&script).run(&[], std::future::pending()));
        assert!(matches!(run, Run::TooBig));
        assert!(started.elapsed() < Duration::from_secs(20));
        // Also while a process that left the group holds the other pipe.
        let pid_file = std::env::temp_dir().join(format!(
            "lunar-mcp-holder-{}-{}",
            std::process::id(),
            sys::random_hex4()
        ));
        let script = format!(
            "setsid sleep 60 & echo $! > '{}'; head -c {} /dev/zero; sleep 60",
            pid_file.display(),
            OUTPUT_LIMIT + 1
        );
        let started = std::time::Instant::now();
        let run = block_on(shell(&script).run(&[], std::future::pending()));
        let elapsed = started.elapsed();
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                sys::signal(pid, sys::SIGKILL);
            }
            let _ = std::fs::remove_file(&pid_file);
        }
        assert!(matches!(run, Run::TooBig));
        assert!(elapsed < Duration::from_secs(20));
        // The same on stderr, while stdout stays quiet.
        let script = format!("head -c {} /dev/zero >&2; sleep 60", OUTPUT_LIMIT + 1);
        let run = block_on(shell(&script).run(&[], std::future::pending()));
        assert!(matches!(run, Run::TooBig));
    }

    #[test]
    fn a_child_prints_its_document() {
        let run =
            block_on(shell("echo '{\"schema_version\": 1}'").run(&[], std::future::pending()));
        let Run::Done(printed) = run else {
            panic!("not done");
        };
        assert_eq!(printed.code, Some(0));
        assert_eq!(document(&printed)["schema_version"], 1);
    }

    #[test]
    fn stderr_keeps_warnings_and_notes_once() {
        let mut lines = Vec::new();
        stderr_lines(
            b"Checking x\nwarning: a\nnote: b\nwarning: a\nerror: c\n",
            &mut lines,
        );
        stderr_lines(b"warning: a\n", &mut lines);
        assert_eq!(lines, ["warning: a", "note: b"]);
        let mut long = Vec::new();
        stderr_lines(
            format!("warning: {}\n", "x".repeat(400)).as_bytes(),
            &mut long,
        );
        assert_eq!(long[0].chars().count(), STDERR_WIDTH + 1);
    }

    #[test]
    fn documents_need_schema_version_first() {
        let printed = |stdout: &str| Printed {
            stdout: stdout.as_bytes().to_vec(),
            stderr: b"boom\n".to_vec(),
            code: Some(1),
        };
        assert_eq!(document(&printed(r#"{"schema_version":1,"a":2}"#))["a"], 2);
        let failed = document(&printed(r#"{"a":2,"schema_version":1}"#));
        assert_eq!(failed["error"]["code"], "mcp.child_failed");
        assert_eq!(failed["error"]["why"], "boom");
        assert_eq!(
            document(&printed("not json"))["error"]["code"],
            "mcp.child_failed"
        );
    }
}
