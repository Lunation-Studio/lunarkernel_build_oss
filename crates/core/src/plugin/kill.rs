// SPDX-License-Identifier: Apache-2.0
//! Ending a plugin entry that ran out of time, with every process it
//! started: the processes are stopped first, so that none of them forks
//! while lunar looks, and then killed.
//!
//! A sandboxed entry's processes are all below bubblewrap, whose PID
//! namespace ends with it. A process of a host entry is the entry's when
//! it is below the entry in `/proc`, or when its environment holds the
//! run's marker (`LUNAR_PLUGIN_OUT=<run directory>`), which every process
//! the entry starts inherits. The marker finds what left the tree: a
//! daemon that forked twice, or a worker that still holds the entry's
//! output after the entry itself exited. The entry's own processes are
//! reparented and waited for as they would be without lunar. A process
//! that leaves the tree and also drops the marker from its environment is
//! out of reach, and so is one that a process outside the tree forks and
//! leaves while lunar looks.
//!
//! lunar takes no libc crate, so the one call it needs is declared here,
//! with the signal numbers of each architecture's Linux ABI.

use std::collections::BTreeMap;
use std::fs;
use std::os::raw::c_int;
use std::time::{Duration, Instant};

const SIGKILL: c_int = 9;
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const SIGSTOP: c_int = 23;
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const SIGCONT: c_int = 25;
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
const SIGSTOP: c_int = 17;
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
const SIGCONT: c_int = 19;
#[cfg(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "s390x",
    target_arch = "m68k"
))]
const SIGSTOP: c_int = 19;
#[cfg(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "s390x",
    target_arch = "m68k"
))]
const SIGCONT: c_int = 18;

unsafe extern "C" {
    fn kill(pid: c_int, sig: c_int) -> c_int;
}

fn signal(pid: i32, sig: c_int) {
    // SAFETY: kill only sends a signal. A process that is gone (ESRCH) or
    // that lunar may not signal (EPERM, a setuid program) is left alone.
    unsafe {
        kill(pid, sig);
    }
}

/// What `/proc/<pid>/stat` says of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Proc {
    state: char,
    parent: i32,
    /// When it started, in clock ticks after boot: a process ID that was
    /// freed and taken again names a process with another start time.
    start: u64,
}

/// The state, the parent process ID and the start time from `/proc/<pid>/stat`:
/// fields 3, 4 and 22, after the command name in parentheses, which may
/// hold any bytes, spaces and parentheses included, so lunar reads from
/// the last `)`.
fn parse_stat(stat: &[u8]) -> Option<Proc> {
    let rest = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
    let fields: Vec<&[u8]> = rest
        .split(|b| b.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .collect();
    let field = |i: usize| std::str::from_utf8(fields.get(i)?).ok();
    Some(Proc {
        state: field(0)?.chars().next()?,
        parent: field(1)?.parse().ok()?,
        start: field(19)?.parse().ok()?,
    })
}

fn stat(pid: i32) -> Option<Proc> {
    parse_stat(&fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// Every process in `/proc`. A process that ends while lunar reads is
/// left out.
fn processes() -> Vec<(i32, Proc)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let pid: i32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            Some((pid, stat(pid)?))
        })
        .collect()
}

/// Whether the environment of `pid` holds the entry `marker` (`KEY=value`).
/// lunar cannot read the environment of another user's process.
fn holds(pid: i32, marker: &[u8]) -> bool {
    fs::read(format!("/proc/{pid}/environ"))
        .is_ok_and(|env| env.split(|&b| b == 0).any(|entry| entry == marker))
}

/// Waits, at most `limit`, until every process of `pids` is gone or in a
/// state that `settled` accepts.
fn settle(pids: &[i32], settled: fn(char) -> bool, limit: Duration) {
    let until = Instant::now() + limit;
    while Instant::now() < until
        && pids
            .iter()
            .any(|pid| stat(*pid).is_some_and(|proc| !settled(proc.state)))
    {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Stopped (`T`, or `t` under a tracer), or dead.
fn stopped(state: char) -> bool {
    matches!(state, 'T' | 't' | 'Z' | 'X')
}

/// A zombie (`Z`) or dead (`X`): it runs no more code.
fn dead(state: char) -> bool {
    matches!(state, 'Z' | 'X')
}

/// The most rounds of looking for new processes below the stopped ones.
/// Stopped processes cannot fork, so the search ends long before.
const ROUNDS: usize = 1000;
/// How long one round waits for the processes it stopped to stop (one in
/// an uninterruptible system call stops when the call returns).
const STOP_WAIT: Duration = Duration::from_secs(2);
/// How long lunar waits for the killed processes to die.
pub const DEATH_WAIT: Duration = Duration::from_secs(10);

/// What [`kill_tree`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Killed {
    /// The processes it killed, the entry included.
    pub signalled: usize,
    /// Those that had not died after [`DEATH_WAIT`]: stuck in an
    /// uninterruptible system call, a process dies when the call returns.
    pub alive: usize,
}

/// Stops the process `root`, every process below it and every process
/// whose environment holds `marker` (when given), then kills them all with SIGKILL and
/// waits (at most [`DEATH_WAIT`]) until they have died. `root` must be a
/// child that lunar has not waited for yet, so that its process ID still
/// names it. Each round stops the processes found and waits until they
/// have stopped before it looks again, so a round that finds nothing new
/// has them all: a stopped process cannot fork. A process ID that names
/// another process once it has stopped (the one found ended, and its ID
/// was taken again) is let go and continued. lunar itself is never
/// stopped.
pub fn kill_tree(root: u32, marker: Option<&[u8]>) -> Killed {
    let Ok(root) = i32::try_from(root) else {
        return Killed::default();
    };
    let found = stat(root)
        .map(|proc| (root, proc.start))
        .into_iter()
        .collect();
    kill_found(found, marker.as_slice())
}

/// [`kill_tree`] without a root: every process whose environment holds
/// one of `markers`, and every process below them. For the processes of a
/// run whose own process is gone (its parent was killed), which are found
/// by their marker alone.
pub fn kill_marked(markers: &[&[u8]]) -> Killed {
    if markers.is_empty() {
        return Killed::default();
    }
    kill_found(BTreeMap::new(), markers)
}

/// Stops `found` (process ID → start time), what is below it and what
/// holds one of `markers`, round by round, then kills them all.
fn kill_found(mut found: BTreeMap<i32, u64>, markers: &[&[u8]]) -> Killed {
    let Ok(me) = i32::try_from(std::process::id()) else {
        return Killed::default();
    };
    let mut fresh: Vec<i32> = found.keys().copied().collect();
    for _ in 0..ROUNDS {
        for pid in &fresh {
            signal(*pid, SIGSTOP);
        }
        settle(&fresh, stopped, STOP_WAIT);
        for pid in &fresh {
            let now = stat(*pid);
            if now.map(|proc| proc.start) != found.get(pid).copied() {
                if now.is_some() {
                    signal(*pid, SIGCONT);
                }
                found.remove(pid);
            }
        }
        let more: Vec<(i32, u64)> = processes()
            .into_iter()
            .filter(|(pid, proc)| {
                *pid != me
                    && !found.contains_key(pid)
                    && (found.contains_key(&proc.parent)
                        || markers.iter().any(|marker| holds(*pid, marker)))
            })
            .map(|(pid, proc)| (pid, proc.start))
            .collect();
        if more.is_empty() {
            break;
        }
        fresh = more.iter().map(|(pid, _)| *pid).collect();
        found.extend(more);
    }
    let alive = |pid: i32, start: u64| stat(pid).is_some_and(|proc| proc.start == start);
    for (pid, start) in &found {
        // Stopped, it is still the process found, unless something else
        // ended it meanwhile.
        if alive(*pid, *start) {
            signal(*pid, SIGKILL);
        }
    }
    let pids: Vec<i32> = found.keys().copied().collect();
    settle(&pids, dead, DEATH_WAIT);
    Killed {
        signalled: found.len(),
        alive: found
            .iter()
            .filter(|(pid, start)| {
                stat(**pid).is_some_and(|proc| proc.start == **start && !dead(proc.state))
            })
            .count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};

    fn line(child: &mut std::process::Child) -> i32 {
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        line.trim().parse().unwrap()
    }

    /// Waits up to 10 s until `ready` holds for the process `pid`.
    fn until(pid: i32, ready: impl Fn(&Proc) -> bool) {
        let limit = Instant::now() + Duration::from_secs(10);
        while !stat(pid).is_some_and(|proc| ready(&proc)) {
            assert!(Instant::now() < limit, "{pid}: {:?}", stat(pid));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn gone(pid: i32) -> bool {
        stat(pid).is_none_or(|proc| dead(proc.state))
    }

    /// The exit status of `child` within 15 s; else it is killed and the
    /// test fails, instead of hanging on a child left stopped.
    fn reap(child: &mut std::process::Child) -> std::process::ExitStatus {
        let limit = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{} did not end", child.id());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_fields_are_read_after_the_last_parenthesis() {
        // Fields 5 to 21, the start time (22), and two more.
        let tail = "0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 4242 0 0";
        let parse = |head: &[u8]| parse_stat(&[head, tail.as_bytes()].concat());
        let sh = Proc {
            state: 'S',
            parent: 7,
            start: 4242,
        };
        assert_eq!(parse(b"12 (sh) S 7 "), Some(sh));
        assert_eq!(
            parse(b"12 (a b) c) R 1 "),
            Some(Proc {
                state: 'R',
                parent: 1,
                ..sh
            })
        );
        // A command name need not be UTF-8.
        assert_eq!(parse(b"12 (w\xff) S 7 "), Some(sh));
        assert_eq!(parse_stat(b"12 (x"), None);
        assert_eq!(parse_stat(b"12 (x) S 7 1 1"), None);
    }

    #[test]
    fn a_tree_is_killed_down_to_a_grandchild_in_another_session() {
        // sh starts a grandchild in a session of its own, and sleeps.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("setsid sleep 300 & echo $!; sleep 300")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let grandchild = line(&mut child);
        let parent = child.id() as i32;
        // setsid has made its session and become sleep.
        until(grandchild, |proc| {
            proc.parent == parent
                && fs::read(format!("/proc/{grandchild}/comm")).is_ok_and(|comm| comm == b"sleep\n")
        });
        let killed = kill_tree(child.id(), None);
        let status = reap(&mut child);
        let left = !gone(grandchild);
        if left {
            signal(grandchild, SIGKILL);
        }
        assert!(!left);
        assert!(killed.signalled >= 2, "{killed:?}");
        assert_eq!(killed.alive, 0);
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(SIGKILL)
        );
    }

    #[test]
    fn a_process_that_left_the_tree_is_found_by_its_environment() {
        let mark = format!("left-{}", std::process::id());
        // The subshell exits, so its sleep leaves the tree.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("(sleep 300 & echo $!); sleep 300")
            .env("LUNAR_KILL_TEST", &mark)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let orphan = line(&mut child);
        let parent = child.id() as i32;
        until(orphan, |proc| {
            proc.parent != parent && stat(proc.parent).is_none_or(|up| up.parent != parent)
        });
        // Another value of the variable is another run's.
        let mut other = Command::new("sleep")
            .arg("300")
            .env("LUNAR_KILL_TEST", format!("{mark}-other"))
            .spawn()
            .unwrap();
        let killed = kill_tree(
            child.id(),
            Some(format!("LUNAR_KILL_TEST={mark}").as_bytes()),
        );
        reap(&mut child);
        let left = !gone(orphan);
        if left {
            signal(orphan, SIGKILL);
        }
        let other_alive = other.try_wait().unwrap().is_none();
        let _ = other.kill();
        other.wait().unwrap();
        assert!(!left);
        assert!(other_alive);
        assert!(killed.signalled >= 2, "{killed:?}");
    }
}
