// SPDX-License-Identifier: Apache-2.0
//! The few system calls the server needs that std does not offer: sending
//! a signal, starting a session and choosing which descriptors `exec`
//! keeps. lunar takes no libc crate, so they are declared here, with the
//! values of the Linux ABI.

use std::io;
use std::os::fd::RawFd;
use std::os::raw::c_int;

pub(crate) const SIGKILL: c_int = 9;

const F_GETFD: c_int = 1;
const F_SETFD: c_int = 2;
const FD_CLOEXEC: c_int = 1;
const PR_SET_PDEATHSIG: c_int = 1;

/// `O_NONBLOCK` of this architecture, for `OpenOptionsExt::custom_flags`:
/// opening a FIFO with it does not wait for a writer.
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
pub(crate) const O_NONBLOCK: i32 = 0o200;
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
pub(crate) const O_NONBLOCK: i32 = 0x4000;
#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
pub(crate) const O_NONBLOCK: i32 = 0o4000;

unsafe extern "C" {
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn setsid() -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn prctl(option: c_int, ...) -> c_int;
    fn getppid() -> c_int;
}

/// Has the kernel kill the calling process with SIGKILL when `parent`, its
/// parent, ends; fails when `parent` has ended already. For a `pre_exec`
/// hook: async-signal-safe.
pub(crate) fn die_with_parent(parent: u32) -> io::Result<()> {
    // SAFETY: PR_SET_PDEATHSIG takes the signal number as its one
    // argument; getppid takes nothing and always succeeds.
    unsafe {
        if prctl(
            PR_SET_PDEATHSIG,
            std::os::raw::c_ulong::from(SIGKILL.unsigned_abs()),
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        // The parent may have ended before the call: then the signal
        // never comes.
        if u32::try_from(getppid()).ok() != Some(parent) {
            return Err(io::Error::other("the job supervisor has ended"));
        }
    }
    Ok(())
}

/// Sends `sig` to the process `pid`, or to the process group `-pid`. A
/// process that is gone is no error.
pub(crate) fn signal(pid: i32, sig: c_int) {
    // SAFETY: kill only sends a signal; ESRCH and EPERM are left alone.
    unsafe {
        kill(pid, sig);
    }
}

/// Makes the calling process the leader of a new session and process
/// group. For a `pre_exec` hook: async-signal-safe.
pub(crate) fn new_session() -> io::Result<()> {
    // SAFETY: setsid takes nothing; it fails only for a group leader.
    if unsafe { setsid() } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Clears `FD_CLOEXEC` of `fd`, so that `exec` keeps it open. For a
/// `pre_exec` hook: async-signal-safe.
pub(crate) fn keep_on_exec(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_GETFD and F_SETFD read and write the descriptor flags of
    // `fd` only; an invalid descriptor fails with EBADF.
    unsafe {
        let flags = fcntl(fd, F_GETFD);
        if flags < 0 || fcntl(fd, F_SETFD, flags & !FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Sets `FD_CLOEXEC` on every open descriptor above standard error, so
/// that nothing this process starts inherits one.
pub(crate) fn close_on_exec_above_stderr() -> io::Result<()> {
    let fds: Vec<RawFd> = std::fs::read_dir("/proc/self/fd")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in fds {
        // SAFETY: F_GETFD and F_SETFD read and write the descriptor flags
        // of `fd` only; the descriptor of the listing, closed by now,
        // fails with EBADF and is skipped.
        unsafe {
            let flags = fcntl(fd, F_GETFD);
            if flags >= 0 {
                fcntl(fd, F_SETFD, flags | FD_CLOEXEC);
            }
        }
    }
    Ok(())
}

/// The seconds since the Unix epoch.
pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `secs` after the epoch as `YYYYMMDDTHHMMSSZ`.
pub(crate) fn compact_utc(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// `secs` after the epoch as RFC 3339 UTC, `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn rfc3339(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// The UTC date and time of `secs` after the epoch (the days-to-civil
/// algorithm of Howard Hinnant's date library).
fn civil(secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Four random hexadecimal digits from the kernel's random source, or from
/// the time and process ID when it cannot be read.
pub(crate) fn random_hex4() -> String {
    use std::io::Read as _;
    let mut bytes = [0u8; 2];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if read.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let mixed = nanos ^ std::process::id().rotate_left(16);
        bytes = [(mixed >> 8) as u8, mixed as u8];
    }
    format!("{:02x}{:02x}", bytes[0], bytes[1])
}

/// 32 hexadecimal digits from the kernel's random source; `None` when it
/// cannot be read, since a guessable token would be worse than none.
pub(crate) fn random_token() -> Option<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(compact_utc(0), "19700101T000000Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(compact_utc(1_796_601_600 + 3661), "20261207T010101Z");
    }

    #[test]
    fn descriptors_are_closed_on_exec() {
        let file = std::fs::File::open("/proc/self/stat").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        keep_on_exec(fd).unwrap();
        close_on_exec_above_stderr().unwrap();
        // SAFETY: as above.
        let flags = unsafe { fcntl(fd, F_GETFD) };
        assert_eq!(flags & FD_CLOEXEC, FD_CLOEXEC);
    }
}
