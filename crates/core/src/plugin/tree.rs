// SPDX-License-Identifier: Apache-2.0
//! Walks of a directory that a sandboxed plugin wrote, relative to open
//! directory descriptors: every name is opened below the descriptor of its
//! directory with `O_NOFOLLOW`, so no link is ever followed and no path
//! grows past `PATH_MAX`, however deep the plugin nests its directories.
//!
//! lunar takes no libc crate, so the few calls it needs are declared here,
//! with the flag values of each architecture's Linux ABI.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::raw::{c_char, c_int, c_uint};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "m68k"
))]
mod flags {
    pub const O_DIRECTORY: i32 = 0o40000;
    pub const O_NOFOLLOW: i32 = 0o100000;
}
#[cfg(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "riscv32",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "s390x",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
mod flags {
    pub const O_DIRECTORY: i32 = 0o200000;
    pub const O_NOFOLLOW: i32 = 0o400000;
}

/// `O_CREAT`, `O_EXCL` and `O_CLOEXEC`, which differ on MIPS (the first
/// two) and SPARC (all three).
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
mod create_flags {
    pub const O_CREAT: i32 = 0x100;
    pub const O_EXCL: i32 = 0x400;
    pub const O_CLOEXEC: i32 = 0o2000000;
}
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
mod create_flags {
    pub const O_CREAT: i32 = 0x200;
    pub const O_EXCL: i32 = 0x800;
    pub const O_CLOEXEC: i32 = 0x400000;
}
#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
mod create_flags {
    pub const O_CREAT: i32 = 0o100;
    pub const O_EXCL: i32 = 0o200;
    pub const O_CLOEXEC: i32 = 0o2000000;
}

/// `ELOOP`, which MIPS and SPARC number differently.
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const ELOOP: i32 = 90;
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
const ELOOP: i32 = 62;
#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
const ELOOP: i32 = 40;

/// Whether `err`, from opening a directory without following a link (as
/// [`open_child`] does), says that what is there is in the way: a link
/// (`ELOOP`) or something that is not a directory (`ENOTDIR`). Any other
/// error is one of reading the tree.
pub fn in_the_way(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotADirectory || err.raw_os_error() == Some(ELOOP)
}

const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;
/// `unlinkat` removes a directory, which must be empty.
const AT_REMOVEDIR: c_int = 0x200;
#[cfg(not(any(target_arch = "sparc", target_arch = "sparc64")))]
const O_PATH: c_int = 0o10000000;
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
const O_PATH: c_int = 0x1000000;
const AT_FDCWD: c_int = -100;
/// The setuid and setgid bits.
pub const SET_ID: u32 = 0o6000;

unsafe extern "C" {
    fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, ...) -> c_int;
    fn mkdirat(dirfd: c_int, pathname: *const c_char, mode: c_uint) -> c_int;
    fn renameat(oldfd: c_int, old: *const c_char, newfd: c_int, new: *const c_char) -> c_int;
    fn fchmodat(dirfd: c_int, pathname: *const c_char, mode: c_uint, flags: c_int) -> c_int;
    fn unlinkat(dirfd: c_int, pathname: *const c_char, flags: c_int) -> c_int;
    fn geteuid() -> c_uint;
}

/// The effective user ID of lunar.
pub fn euid() -> u32 {
    // SAFETY: geteuid takes nothing and always succeeds.
    unsafe { geteuid() }
}

/// `O_NOFOLLOW` of this architecture, for `OpenOptionsExt::custom_flags`.
pub fn no_follow() -> i32 {
    flags::O_NOFOLLOW
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

/// Opens `name` below the directory `dir` (relative to the working
/// directory without one) read-only, never following a link: a directory
/// when `directory` is set, anything else otherwise. Like every descriptor
/// opened here, it is close-on-exec from the start (`O_CLOEXEC`), so that
/// no child that another thread starts meanwhile inherits it.
fn open_at(dir: Option<RawFd>, name: &OsStr, directory: bool) -> io::Result<File> {
    open_flags(
        dir,
        name,
        O_RDONLY | if directory { flags::O_DIRECTORY } else { 0 },
    )
}

fn open_flags(dir: Option<RawFd>, name: &OsStr, flags: c_int) -> io::Result<File> {
    let name = c_name(name)?;
    // SAFETY: `name` is a NUL-terminated string that outlives the call, and
    // the descriptor that openat returns is owned by the File made from it
    // and by nothing else.
    unsafe {
        let fd = openat(
            dir.unwrap_or(AT_FDCWD),
            name.as_ptr(),
            flags | flags::O_NOFOLLOW | create_flags::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// Creates the directory `name` below the open directory `dir` with `mode`
/// (less the umask). mkdirat never follows a link at `name`: anything
/// there, a link included, is `AlreadyExists`.
pub fn make_dir_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: `name` is a NUL-terminated string that outlives the call.
    let rc = unsafe { mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Removes `name` below the open directory `dir`: an empty directory when
/// `directory` is set, anything but a directory otherwise. unlinkat never
/// follows a link at `name`; a link there is removed itself.
pub fn remove_at(dir: &File, name: &OsStr, directory: bool) -> io::Result<()> {
    let name = c_name(name)?;
    let flags = if directory { AT_REMOVEDIR } else { 0 };
    // SAFETY: `name` is a NUL-terminated string that outlives the call.
    let rc = unsafe { unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Creates the regular file `name` below the open directory `dir` with
/// `mode` (less the umask) and opens it for writing. With `O_CREAT`,
/// `O_EXCL` and `O_NOFOLLOW` the call fails with `AlreadyExists` when
/// anything is at `name`, a link included, which is never followed.
pub fn create_new_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    let name = c_name(name)?;
    let flags = O_WRONLY
        | create_flags::O_CREAT
        | create_flags::O_EXCL
        | create_flags::O_CLOEXEC
        | flags::O_NOFOLLOW;
    // SAFETY: `name` is a NUL-terminated string that outlives the call; the
    // mode is passed as the variadic argument openat reads with O_CREAT;
    // the descriptor is owned by the File made from it alone.
    unsafe {
        let fd = openat(dir.as_raw_fd(), name.as_ptr(), flags, mode as c_uint);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// The names below the open directory `dir`, each with whether it is a
/// directory (read without following a link), sorted by name.
pub fn list_at(dir: &File) -> io::Result<Vec<(OsString, bool)>> {
    let mut out = Vec::new();
    for entry in entries(dir)? {
        let is_dir = entry.file_type()?.is_dir();
        out.push((entry.file_name(), is_dir));
    }
    out.sort();
    Ok(out)
}

/// Opens the directory `path` without following a link at its last part.
pub fn open_dir(path: &Path) -> io::Result<File> {
    open_at(None, path.as_os_str(), true)
}

/// Opens a user-chosen directory, allowing symlinks at any component.
pub(super) fn open_dir_following_links(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(flags::O_DIRECTORY)
        .open(path)
}

/// Opens `name` below the open directory `dir` without following a link:
/// a directory when `directory` is set, anything else otherwise.
pub fn open_child(dir: &File, name: &OsStr, directory: bool) -> io::Result<File> {
    open_at(Some(dir.as_raw_fd()), name, directory)
}

/// The path that names `name` below the open directory `dir` for the calls
/// that take a path (mkdir, rename, open with `O_CREAT`): the kernel
/// resolves `/proc/self/fd/<fd>` to that very directory, whatever its path
/// names meanwhile, and none of these calls follows a link at `name`.
pub fn child_path(dir: &File, name: impl AsRef<Path>) -> PathBuf {
    descriptor_path(dir).join(name)
}

/// The kernel path to this exact descriptor.
pub(super) fn descriptor_path(file: &File) -> PathBuf {
    Path::new("/proc/self/fd").join(file.as_raw_fd().to_string())
}

/// Opens a regular child without following links or opening a special file for I/O.
pub(crate) fn open_regular(dir: &File, name: &OsStr) -> io::Result<File> {
    let path = open_flags(Some(dir.as_raw_fd()), name, O_PATH)?;
    let kind = path.metadata()?.file_type();
    if kind.is_symlink() {
        return Err(io::Error::other("not a regular file (a symbolic link)"));
    }
    if !kind.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    File::open(descriptor_path(&path))
}

/// What [`input_entry`] found at a name: a directory, opened; a regular
/// file with one link, as an `O_PATH` handle to reopen with
/// [`reopen_input`]; or why lunar does not read it.
#[derive(Debug)]
pub(crate) enum InputEntry {
    Dir(File),
    /// A directory that could not be opened: the error.
    Unlistable(io::Error),
    File(File),
    /// Neither a regular file, a directory nor a link.
    Special,
    /// A regular file with this many links.
    Linked(u64),
    Rejected(String),
}

impl InputEntry {
    /// Why a special file or a file with more than one link is not read.
    pub(crate) fn why(&self) -> Option<String> {
        match self {
            InputEntry::Special => Some("a special file".to_string()),
            InputEntry::Linked(n) => Some(format!("a file with {n} links")),
            InputEntry::Rejected(why) => Some(why.clone()),
            InputEntry::Dir(_) | InputEntry::Unlistable(_) | InputEntry::File(_) => None,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The names that [`input_entry`] cannot look at, in the tests of this
    /// thread, as if their permissions denied it: a superuser is never
    /// denied.
    pub(crate) static DENIED: std::cell::RefCell<Vec<OsString>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Looks at `name` below the open directory `dir` without following a
/// link and without opening anything for reading: `O_PATH|O_NOFOLLOW`,
/// then `fstat` of that descriptor. A link is rejected; a special file and
/// a regular file with more than one link (a hard link could reach a key
/// outside the tree) are told apart, never read; a directory is opened
/// `O_NOFOLLOW|O_DIRECTORY` and must be the inode that was looked at.
pub(crate) fn input_entry(dir: &File, name: &OsStr) -> io::Result<InputEntry> {
    use std::os::unix::fs::MetadataExt;
    #[cfg(test)]
    if DENIED.with_borrow(|names| names.iter().any(|denied| denied == name)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let path = open_flags(Some(dir.as_raw_fd()), name, O_PATH)?;
    let meta = path.metadata()?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Ok(InputEntry::Rejected("a symbolic link".to_string()));
    }
    if kind.is_dir() {
        let opened = match open_child(dir, name, true) {
            Ok(opened) => opened,
            Err(err) if in_the_way(&err) => {
                return Ok(InputEntry::Rejected(
                    "changed while lunar read it".to_string(),
                ));
            }
            Err(err) => return Ok(InputEntry::Unlistable(err)),
        };
        let again = match opened.metadata() {
            Ok(again) => again,
            Err(err) => return Ok(InputEntry::Unlistable(err)),
        };
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Ok(InputEntry::Rejected(
                "changed while lunar read it".to_string(),
            ));
        }
        return Ok(InputEntry::Dir(opened));
    }
    if !kind.is_file() {
        return Ok(InputEntry::Special);
    }
    if meta.nlink() != 1 {
        return Ok(InputEntry::Linked(meta.nlink()));
    }
    Ok(InputEntry::File(path))
}

/// Opens for reading the regular file that the `O_PATH` handle `path`
/// ([`input_entry`]) names: `fstat` of the handle (a regular file, one
/// link, at most `limit` bytes), then the same inode reopened through
/// `/proc/self/fd`, whose device and inode must match. `Ok(Err(why))` says
/// why lunar does not read it.
pub(crate) fn reopen_input(path: &File, limit: u64) -> io::Result<Result<File, String>> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.metadata()?;
    if meta.file_type().is_symlink() {
        return Ok(Err("a symbolic link".to_string()));
    }
    if !meta.file_type().is_file() {
        return Ok(Err("a special file".to_string()));
    }
    if meta.nlink() != 1 {
        return Ok(Err(format!("a file with {} links", meta.nlink())));
    }
    if meta.len() > limit {
        return Ok(Err(format!(
            "{} bytes, more than the {limit} bytes lunar copies of one file",
            meta.len()
        )));
    }
    let file = File::open(descriptor_path(path))?;
    let again = file.metadata()?;
    if !again.file_type().is_file() || (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
        return Ok(Err("changed while lunar read it".to_string()));
    }
    Ok(Ok(file))
}

/// Opens the input file `name` below the open directory `dir` for
/// reading: [`input_entry`], then [`reopen_input`]. `Ok(Err(why))` for
/// anything but a regular file with one link of at most `limit` bytes.
pub(crate) fn open_input(dir: &File, name: &OsStr, limit: u64) -> io::Result<Result<File, String>> {
    match input_entry(dir, name)? {
        InputEntry::File(path) => reopen_input(&path, limit),
        InputEntry::Dir(_) | InputEntry::Unlistable(_) => Ok(Err("a directory".to_string())),
        other => Ok(Err(other.why().unwrap_or_default())),
    }
}

/// Pins a newly created child directory and gives it mode 0700 regardless of umask.
pub(super) fn open_private_child(dir: &File, name: &OsStr) -> io::Result<File> {
    let fd = open_flags(Some(dir.as_raw_fd()), name, O_PATH | flags::O_DIRECTORY)?;
    if let Some(why) = not_owned(&fd)? {
        return Err(io::Error::other(why));
    }
    if fd.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("the staging directory is not private"));
    }
    let path = descriptor_path(&fd);
    fs::set_permissions(&path, Permissions::from_mode(0o700))?;
    File::open(path)
}

/// Creates a directory below an open parent, failing if the name already exists.
pub(super) fn mkdir_child(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    if unsafe { mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Renames a child between open directories.
pub(super) fn rename_child(from: &File, old: &OsStr, to: &File, new: &OsStr) -> io::Result<()> {
    let old = c_name(old)?;
    let new = c_name(new)?;
    if unsafe { renameat(from.as_raw_fd(), old.as_ptr(), to.as_raw_fd(), new.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Why `file`, opened without following a link, does not belong to the
/// effective user; `None` when it does.
pub fn not_owned(file: &File) -> io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt;
    let owner = file.metadata()?.uid();
    let uid = euid();
    Ok((owner != uid).then(|| format!("belongs to user {owner}, not to lunar's user {uid}")))
}

/// Why `file`, opened without following a link, may not be one that only
/// lunar's user can change: it must belong to the effective user
/// ([`not_owned`]) and give the group and others no write permission.
/// `None` when it is.
pub fn not_own(file: &File) -> io::Result<Option<String>> {
    not_owned_writable_by(file, 0o022, "its group or others")
}

/// Why `file`, opened without following a link, may not be one that only
/// lunar's user and its group can change: it must belong to the effective
/// user ([`not_owned`]) and give others no write permission. `None` when
/// it is.
pub fn not_own_or_group(file: &File) -> io::Result<Option<String>> {
    not_owned_writable_by(file, 0o002, "others")
}

fn not_owned_writable_by(file: &File, bits: u32, who: &str) -> io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt;
    if let Some(why) = not_owned(file)? {
        return Ok(Some(why));
    }
    let mode = file.metadata()?.mode() & 0o7777;
    if mode & bits != 0 {
        return Ok(Some(format!("{who} may write it (mode {mode:04o})")));
    }
    Ok(None)
}

/// Opens the regular file `relative` below the open directory `dir`
/// through directories only, as [`read_below`] does, and requires each
/// directory on the way and the file to be lunar's user's alone to change
/// ([`not_own`]): once it is open, nobody else can change what the
/// descriptor reads or runs. `dir` itself is not checked here.
pub fn open_own_below(dir: &File, relative: &Path) -> io::Result<File> {
    use std::path::Component;
    let mut parts = Vec::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => parts.push(name),
            _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }
    let Some((last, dirs)) = parts.split_last() else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let mut dir = dir.try_clone()?;
    let mut walked = PathBuf::new();
    for name in dirs {
        walked.push(name);
        dir = open_at(Some(dir.as_raw_fd()), name, true)
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", walked.display())))?;
        if let Some(why) = not_own(&dir)? {
            return Err(io::Error::other(format!("{}: {why}", walked.display())));
        }
    }
    walked.push(last);
    let file = open_at(Some(dir.as_raw_fd()), last, false)
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", walked.display())))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{}: not a regular file",
            walked.display()
        )));
    }
    if let Some(why) = not_own(&file)? {
        return Err(io::Error::other(format!("{}: {why}", walked.display())));
    }
    Ok(file)
}

/// How much of a directory lunar requires to be its user's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    /// It belongs to lunar's user and others may not write it; its group
    /// may ([`not_own_or_group`]: `.lunar`, which other commands make with
    /// the user's umask).
    Owned,
    /// It belongs to lunar's user and nobody else may write it
    /// ([`not_own`]).
    Own,
}

/// Opens the directory `name` below the open directory `dir`, made with
/// `mode` when missing, and requires it to pass `guard`; a link there is
/// an error, never followed.
pub fn own_child_dir(dir: &File, name: &OsStr, mode: u32, guard: Guard) -> io::Result<File> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new()
        .mode(mode)
        .create(child_path(dir, name))
    {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let child = open_at(Some(dir.as_raw_fd()), name, true)?;
    let problem = match guard {
        Guard::Owned => not_own_or_group(&child)?,
        Guard::Own => not_own(&child)?,
    };
    if let Some(why) = problem {
        return Err(io::Error::other(why));
    }
    Ok(child)
}

/// Reads the regular file `relative` below the directory `root`, at most
/// `limit` bytes, through directories only: no part of `relative` may be
/// a link, and a FIFO, a device or a directory at its end is an error that
/// is never opened. `root` itself may be reached through links.
pub fn read_below(root: &Path, relative: &Path, limit: u64) -> io::Result<Vec<u8>> {
    use std::path::Component;
    let mut parts = Vec::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => parts.push(name),
            Component::CurDir => {}
            _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }
    let Some((last, dirs)) = parts.split_last() else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let mut dir = File::open(root)?;
    for name in dirs {
        dir = open_at(Some(dir.as_raw_fd()), name, true)?;
    }
    read_child(&dir, last, limit)
}

/// Reads at most `limit` bytes from a regular file below a pinned directory.
pub(super) fn read_child(dir: &File, name: &OsStr, limit: u64) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let file = open_regular(dir, name)?;
    if file.metadata()?.len() > limit {
        return Err(io::Error::other(format!("larger than {limit} bytes")));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(format!("larger than {limit} bytes")));
    }
    Ok(bytes)
}

/// Sets the mode of `name` below `dir`. fchmodat follows a link at `name`,
/// so it is only used on a name just listed as a file or directory, in a
/// tree that nothing else writes while lunar walks it.
fn chmod_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: both arguments are valid for the duration of the call.
    let rc = unsafe { fchmodat(dir.as_raw_fd(), name.as_ptr(), mode, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The entries of the open directory `dir`, read through its descriptor.
fn entries(dir: &File) -> io::Result<Vec<fs::DirEntry>> {
    fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?.collect()
}

/// Clears the setuid and setgid bits of an open file or directory.
fn clear_open(file: &File) -> io::Result<()> {
    let mode = file.metadata()?.permissions().mode();
    if mode & SET_ID != 0 {
        file.set_permissions(Permissions::from_mode(mode & 0o7777 & !SET_ID))?;
    }
    Ok(())
}

/// Opens the directory `name` below `dir`. One that its owner may not read
/// (a plugin can leave it `0311`) is given `u+rwx` first, as lunar owns
/// what the plugin made.
fn open_child_dir(dir: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    match open_at(Some(dir.as_raw_fd()), name, true) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            chmod_at(dir, name, (mode & 0o7777) | 0o700)?;
            open_at(Some(dir.as_raw_fd()), name, true)
        }
        other => other,
    }
}

type Pending = Vec<(Rc<File>, OsString, u32, PathBuf)>;

/// Clears the bits of the open directory `dir` (at `path` below the root)
/// and of the files in it, and queues its directories in `pending`.
fn walk_one(dir: Rc<File>, path: PathBuf, pending: &mut Pending, problems: &mut Vec<String>) {
    let mut note = |path: &Path, err: &dyn std::fmt::Display| {
        let shown = if path.as_os_str().is_empty() {
            ".".to_string()
        } else {
            path.display().to_string()
        };
        problems.push(format!("{shown}: {err}"));
    };
    if let Err(err) = clear_open(&dir) {
        note(&path, &err);
    }
    let list = match entries(&dir) {
        Ok(list) => list,
        Err(err) => {
            note(&path, &err);
            return;
        }
    };
    for entry in list {
        let name = entry.file_name();
        let child = path.join(&name);
        // fstatat below the directory, without following a link.
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                note(&child, &err);
                continue;
            }
        };
        let mode = metadata.permissions().mode();
        if metadata.is_dir() {
            pending.push((Rc::clone(&dir), name, mode, child));
        } else if metadata.is_file() && mode & SET_ID != 0 {
            let cleared = match open_at(Some(dir.as_raw_fd()), &name, false) {
                Ok(file) if file.metadata().is_ok_and(|m| m.is_file()) => clear_open(&file),
                Ok(_) => Err(io::Error::other("changed while lunar read it")),
                // A file its owner may not read: by name, as just listed.
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    chmod_at(&dir, &name, mode & 0o7777 & !SET_ID)
                }
                Err(err) => Err(err),
            };
            if let Err(err) = cleared {
                note(&child, &err);
            }
        }
    }
}

/// Clears the setuid and setgid bits of `root` and of every file and
/// directory below it, which a plugin wrote. Links, FIFOs, sockets and
/// devices are left alone (their bits mean nothing). Nothing stops the
/// walk: each entry that cannot be read or changed is a problem, named by
/// its path below `root`, and the walk goes on with the rest.
///
/// The caller prevents concurrent writes to the tree. The run
/// directory's writer is gone, and the cache is locked.
pub fn clear_set_id(root: &File) -> Vec<String> {
    let mut problems = Vec::new();
    // Directories still to walk: the open parent (shared by its pending
    // children, so lunar holds about one descriptor per level), the name,
    // its mode and its path for messages.
    let mut pending = Pending::new();
    match root.try_clone() {
        Ok(root) => walk_one(Rc::new(root), PathBuf::new(), &mut pending, &mut problems),
        Err(err) => problems.push(format!(".: {err}")),
    }
    while let Some((parent, name, mode, path)) = pending.pop() {
        match open_child_dir(&parent, &name, mode) {
            Ok(dir) => {
                drop(parent);
                walk_one(Rc::new(dir), path, &mut pending, &mut problems);
            }
            Err(err) => problems.push(format!("{}: {err}", path.display())),
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-tree-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn every_descriptor_opened_here_is_close_on_exec_from_the_start() {
        unsafe extern "C" {
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        }
        const F_GETFD: c_int = 1;
        const FD_CLOEXEC: c_int = 1;
        let close_on_exec = |file: &File| {
            // SAFETY: F_GETFD reads the flags of a descriptor `file` owns.
            let flags = unsafe { fcntl(file.as_raw_fd(), F_GETFD) };
            assert!(flags >= 0, "{}", io::Error::last_os_error());
            flags & FD_CLOEXEC != 0
        };
        let dir = scratch("cloexec");
        fs::write(dir.join("file"), "x").unwrap();
        let opened = open_dir(&dir).unwrap();
        assert!(close_on_exec(&opened), "open_at, a directory");
        let file = open_child(&opened, OsStr::new("file"), false).unwrap();
        assert!(close_on_exec(&file), "open_at, a file");
        let created = create_new_at(&opened, OsStr::new("new"), 0o600).unwrap();
        assert!(close_on_exec(&created), "create_new_at");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_flags_of_this_architecture_never_follow_a_link() {
        let dir = scratch("flags");
        fs::write(dir.join("file"), "x").unwrap();
        symlink(dir.join("file"), dir.join("link")).unwrap();
        symlink(&dir, dir.join("dirlink")).unwrap();
        let err = open_at(None, dir.join("link").as_os_str(), false).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(ELOOP), "ELOOP: {err}");
        assert!(in_the_way(&err), "{err}");
        // A link to a directory: ENOTDIR or ELOOP under O_DIRECTORY|O_NOFOLLOW.
        let err = open_dir(&dir.join("dirlink")).unwrap_err();
        assert!(in_the_way(&err), "{err}");
        let err = open_dir(&dir.join("file")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(20), "ENOTDIR: {err}");
        assert!(in_the_way(&err), "{err}");
        let err = open_dir(&dir.join("missing")).unwrap_err();
        assert!(!in_the_way(&err), "{err}");
        assert!(open_dir(&dir).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_and_directories_are_made_and_removed_below_a_descriptor_only() {
        use std::io::Write as _;
        let dir = scratch("make");
        fs::write(dir.join("outside"), "keep").unwrap();
        symlink(dir.join("outside"), dir.join("link")).unwrap();
        symlink(&dir, dir.join("dirlink")).unwrap();
        let open = open_dir(&dir).unwrap();
        // A new file, then nothing over an existing name or a link.
        let mut file = create_new_at(&open, OsStr::new("new"), 0o644).unwrap();
        file.write_all(b"data").unwrap();
        assert_eq!(fs::read(dir.join("new")).unwrap(), b"data");
        for name in ["new", "link", "dirlink"] {
            let err = create_new_at(&open, OsStr::new(name), 0o644).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{name}: {err}");
        }
        assert_eq!(fs::read(dir.join("outside")).unwrap(), b"keep");
        // A directory, never over a link.
        make_dir_at(&open, OsStr::new("sub"), 0o755).unwrap();
        assert!(dir.join("sub").is_dir());
        let err = make_dir_at(&open, OsStr::new("dirlink"), 0o755).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        fs::write(dir.join("sub/f"), "x").unwrap();
        assert_eq!(
            list_at(&open_dir(&dir.join("sub")).unwrap()).unwrap(),
            [(OsString::from("f"), false)]
        );
        // Removal: a link goes, its target stays; a full directory stays.
        remove_at(&open, OsStr::new("link"), false).unwrap();
        assert!(dir.join("link").symlink_metadata().is_err());
        assert_eq!(fs::read(dir.join("outside")).unwrap(), b"keep");
        assert!(remove_at(&open, OsStr::new("sub"), true).is_err());
        assert!(remove_at(&open, OsStr::new("dirlink"), true).is_err());
        assert!(dir.join("dirlink").symlink_metadata().is_ok());
        remove_at(&open, OsStr::new("dirlink"), false).unwrap();
        assert!(dir.join("dirlink").symlink_metadata().is_err());
        fs::remove_file(dir.join("sub/f")).unwrap();
        remove_at(&open, OsStr::new("sub"), true).unwrap();
        assert!(!dir.join("sub").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_below_a_tree_is_read_through_directories_only() {
        let dir = scratch("read");
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("a/b")).unwrap();
        fs::write(tree.join("a/b/f"), "ok").unwrap();
        fs::write(dir.join("outside"), "secret").unwrap();
        symlink(dir.join("outside"), tree.join("a/link")).unwrap();
        symlink(tree.join("a"), tree.join("dirlink")).unwrap();
        std::process::Command::new("mkfifo")
            .arg(tree.join("a/fifo"))
            .status()
            .unwrap();
        let read = |relative: &str| read_below(&tree, Path::new(relative), 16);
        assert_eq!(read("a/b/f").unwrap(), b"ok");
        assert_eq!(read("./a/b/f").unwrap(), b"ok");
        // A link at the end or on the way, a FIFO (which would block), a
        // directory, a way out of the tree, a file over the limit.
        for bad in [
            "a/link",
            "dirlink/b/f",
            "a/fifo",
            "a/b",
            "../outside",
            "/etc/passwd",
            "",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
        fs::write(tree.join("a/b/f"), "x".repeat(17)).unwrap();
        assert!(read("a/b/f").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_id_bits_are_cleared_deep_down_and_links_are_never_followed() {
        let dir = scratch("sweep");
        let outside = dir.join("outside");
        fs::write(&outside, "x").unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o4755)).unwrap();
        let root = dir.join("root");
        // Deeper than PATH_MAX (4096 bytes) below the root, made through
        // descriptors, as a path that long cannot be used.
        fs::create_dir(&root).unwrap();
        let mut cursor = open_dir(&root).unwrap();
        let name = "d".repeat(250);
        for _ in 0..20 {
            fs::create_dir(format!("/proc/self/fd/{}/{name}", cursor.as_raw_fd())).unwrap();
            cursor = open_at(Some(cursor.as_raw_fd()), OsStr::new(&name), true).unwrap();
        }
        let path = format!("/proc/self/fd/{}/suid", cursor.as_raw_fd());
        fs::write(&path, "x").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o6755)).unwrap();
        fs::create_dir(root.join("sgid")).unwrap();
        fs::set_permissions(root.join("sgid"), Permissions::from_mode(0o2755)).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        symlink(&dir, root.join("dirlink")).unwrap();
        let problems = clear_set_id(&open_dir(&root).unwrap());
        assert!(problems.is_empty(), "{problems:?}");
        let mode_deep = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode_deep, 0o755);
        assert_eq!(mode(&root.join("sgid")), 0o755);
        // Neither link was followed.
        assert_eq!(mode(&outside), 0o4755);
        drop(cursor);
        let _ = fs::remove_dir_all(&dir);
    }
}
