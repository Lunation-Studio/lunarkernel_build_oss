// SPDX-License-Identifier: Apache-2.0
//! The bubblewrap sandbox of plugins whose permission is `sandbox` or
//! `network`. The entry runs in new namespaces (user, mount, PID, IPC, UTS,
//! cgroup and, for `sandbox`, network) with no capabilities, without
//! further user namespaces, with /proc/sys read-only and an empty
//! environment apart from `PATH`, `LANG` and `LUNAR_PLUGIN_*`. It sees the
//! system directories, a few files of /etc, the plugin directory, the
//! entry program and the build read-only, and can write only its run
//! directory and its cache in LUNAR_HOME. Everything else of the host
//! (the home directory, the SSH agent socket, git credentials, the rest
//! of LUNAR_HOME and of the project) does not exist inside.
//!
//! Without a working bubblewrap such a plugin does not run: lunar never
//! runs it on the host on its own. Only `lunar plugin run --no-sandbox`
//! runs it there, and only when the probe here finds that the host cannot
//! sandbox ([`available`], [`Unavailable::settled`]).
//!
//! Every bubblewrap that runs plugin code (a hook, a command plugin,
//! `lunar plugin run`, the Cargo fetch and build of a plugin) is made by [`command`], which checks
//! the very options it passes against one mount policy ([`Reach`]): no
//! bind source may be, contain or lie inside a protected tree of
//! LUNAR_HOME (the build keys, the scratch directory, the build trees,
//! the module sets, the caches); in the scratch directory only the
//! directories that lunar created for this one sandbox may be bound, each
//! as itself.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context as _, Result, anyhow, bail};

use crate::infra::error::{ErrorDetails, ErrorExt};
use crate::infra::home::Home;
use crate::plugin::Plugin;

/// The bubblewrap program, looked up in PATH.
pub const BWRAP: &str = "bwrap";

/// How to get a working sandbox.
pub const HINT: &str = "install bubblewrap (the bwrap command); where user namespaces are refused, allow them for bwrap only: on Ubuntu 24.04 an AppArmor profile for /usr/bin/bwrap with the userns rule (docs/en/reference/plugins.md); only failing that, set kernel.apparmor_restrict_unprivileged_userns to 0, which allows them for every program";

/// The parts of the sandbox's /proc that write to the kernel: bound
/// read-only over themselves. When lunar runs as root, the entry is root
/// of its user namespace and global root to the kernel's sysctl checks, so
/// a writable /proc/sys would let it change the host's settings.
const PROC_READ_ONLY: &[&str] = &["/proc/sys", "/proc/sysrq-trigger", "/proc/irq", "/proc/bus"];

/// Top-level system directories: links into /usr on a merged-/usr system
/// (made the same links inside), else directories bound read-only.
const ROOT_DIRS: &[&str] = &["bin", "sbin", "lib", "lib32", "lib64", "libx32"];

/// The files of /etc that every sandbox reads, read-only when they exist:
/// what the dynamic linker needs, the `alternatives` links of Debian-based
/// systems, the time zone and the user and group names (no passwords:
/// those are in shadow, which is not bound).
pub const ETC: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/alternatives",
    "/etc/localtime",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
];

/// What a `network` plugin reads besides [`ETC`]: name resolution and the
/// CA certificates. Only the certificate directories are bound, never all
/// of /etc/ssl or /etc/pki, whose `private` directories hold host keys.
pub const NETWORK_ETC: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/host.conf",
    "/etc/gai.conf",
    "/etc/services",
    "/etc/protocols",
    "/etc/ssl/certs",
    "/etc/ssl/openssl.cnf",
    "/etc/ca-certificates/extracted",
    "/etc/pki/ca-trust",
    "/etc/pki/tls/certs",
    "/etc/pki/tls/openssl.cnf",
];

/// One sandboxed run: what the entry may read and write. All paths are
/// absolute and are bound at the same path inside, so that the paths of
/// the context stay valid.
#[derive(Debug, Clone)]
pub struct Sandbox<'a> {
    /// `network`: the host's network; `sandbox`: none.
    pub network: bool,
    /// bubblewrap knows `--disable-userns` (0.8 and later).
    pub disable_userns: bool,
    /// The plugin directory, read-only.
    pub plugin_dir: &'a Path,
    /// The entry program, read-only when it is not inside the plugin
    /// directory or /usr (a `bin` entry next to lunar).
    pub program: &'a Path,
    /// lunar itself, read-only: it starts inside the sandbox as the helper
    /// that tells lunar it runs there, and execs the entry.
    pub helper: &'a Path,
    /// The build's dist directory, read-only.
    pub dist: &'a Path,
    /// The run directory (inside `dist`), writable; the working directory.
    pub run_dir: &'a Path,
    /// The plugin's cache in `$LUNAR_HOME/plugin-cache`, writable.
    pub cache_dir: &'a Path,
    /// The whole environment of the entry.
    pub env: &'a [(String, OsString)],
}

fn push(args: &mut Vec<OsString>, items: &[&str]) {
    args.extend(items.iter().map(OsString::from));
}

fn bind(args: &mut Vec<OsString>, flag: &str, path: &Path) {
    args.push(flag.into());
    args.push(path.into());
    args.push(path.into());
}

/// The bubblewrap arguments of every sandbox that lunar sets up, up to
/// and with the system directories, /proc, /dev and /tmp: the namespaces
/// (the host's network only with `network`), no capabilities, the whole
/// environment `env`, the system directories and the files of /etc
/// ([`ETC`], with [`NETWORK_ETC`] for `network`) read-only. The caller adds
/// what the sandbox may read and write, and `--chdir`.
pub fn system_args(
    network: bool,
    disable_userns: bool,
    env: &[(String, OsString)],
) -> Vec<OsString> {
    let mut args = Vec::new();
    push(&mut args, &["--unshare-all"]);
    if network {
        push(&mut args, &["--share-net"]);
    }
    // --unshare-all only tries a user namespace when bwrap runs as root;
    // without one the entry would keep root's powers.
    push(&mut args, &["--unshare-user"]);
    if disable_userns {
        // No nested user namespaces: the kernel surface that hosts restrict.
        push(&mut args, &["--disable-userns"]);
    }
    push(&mut args, &["--die-with-parent"]);
    // A new session: the entry cannot push input into lunar's terminal.
    push(&mut args, &["--new-session"]);
    // Even a lunar that runs as root gives the entry no capabilities.
    push(&mut args, &["--cap-drop", "ALL"]);
    push(&mut args, &["--clearenv"]);
    for (key, value) in env {
        args.push("--setenv".into());
        args.push(key.into());
        args.push(value.clone());
    }
    bind(&mut args, "--ro-bind", Path::new("/usr"));
    for name in ROOT_DIRS {
        let path = Path::new("/").join(name);
        match std::fs::read_link(&path) {
            Ok(target) => {
                args.push("--symlink".into());
                args.push(target.into());
                args.push(path.into());
            }
            Err(_) if path.is_dir() => bind(&mut args, "--ro-bind", &path),
            Err(_) => {}
        }
    }
    for file in ETC {
        bind(&mut args, "--ro-bind-try", Path::new(file));
    }
    if network {
        for file in NETWORK_ETC {
            bind(&mut args, "--ro-bind-try", Path::new(file));
        }
    }
    push(&mut args, &["--proc", "/proc"]);
    bind(&mut args, "--ro-bind", Path::new(PROC_READ_ONLY[0]));
    for path in &PROC_READ_ONLY[1..] {
        bind(&mut args, "--ro-bind-try", Path::new(path));
    }
    push(&mut args, &["--dev", "/dev", "--tmpfs", "/tmp"]);
    args
}

/// Appends `--ro-bind` (`writable`: `--bind`) of `path` at the same path.
pub(crate) fn bind_path(args: &mut Vec<OsString>, path: &Path, writable: bool) {
    bind(args, if writable { "--bind" } else { "--ro-bind" }, path);
}

/// The bubblewrap arguments for `sandbox`, up to and without `--` and the
/// entry's command line.
pub fn args(sandbox: &Sandbox) -> Vec<OsString> {
    let mut args = system_args(sandbox.network, sandbox.disable_userns, sandbox.env);
    bind(&mut args, "--ro-bind", sandbox.plugin_dir);
    for file in [sandbox.program, sandbox.helper] {
        if !file.starts_with(sandbox.plugin_dir) && !file.starts_with("/usr") {
            bind(&mut args, "--ro-bind", file);
        }
    }
    bind(&mut args, "--ro-bind", sandbox.dist);
    bind(&mut args, "--bind", sandbox.run_dir);
    bind(&mut args, "--bind", sandbox.cache_dir);
    args.push("--chdir".into());
    args.push(sandbox.run_dir.into());
    args
}

/// What one sandbox that runs plugin code may not bind: the protected
/// trees of LUNAR_HOME, and inside its scratch directory anything but the
/// directories that lunar created for this sandbox ([`Reach::own`]).
#[derive(Debug, Clone)]
pub struct Reach {
    /// What runs in the sandbox, as messages name it (`plugin <name>`).
    subject: String,
    /// Each protected tree with what it holds; the scratch directory is
    /// marked `true`.
    protected: Vec<(PathBuf, &'static str, bool)>,
    /// The directories inside the scratch directory that lunar created for
    /// this sandbox, each with whether it may be bound writable.
    own: Vec<(PathBuf, bool)>,
}

impl Reach {
    /// The policy of a sandbox of `subject` with LUNAR_HOME `home`: the
    /// build keys, the scratch directory (run directories of hooks and
    /// command plugins, staged command sources and locked plugin
    /// extractions), the build trees (every build's source and out
    /// trees), the installed module sets and the caches (sources, Git
    /// repositories, ccache and toolchains that feed what lunar builds and
    /// signs) are protected.
    pub fn new(home: &Home, subject: impl Into<String>) -> Self {
        use crate::infra::home::{CACHE_DIR, TMP_DIR, WORK_DIR};
        let tree =
            |name: &str, what: &'static str, scratch: bool| (home.root().join(name), what, scratch);
        Self {
            subject: subject.into(),
            protected: vec![
                tree(crate::build::pipeline::KEYS_DIR, "build keys", false),
                tree(TMP_DIR, "scratch directory", true),
                tree(WORK_DIR, "build trees", false),
                tree(crate::device::moduleset::MODULES_DIR, "module sets", false),
                tree(CACHE_DIR, "caches", false),
            ],
            own: Vec::new(),
        }
    }

    /// Lets the sandbox bind `dir`, which lunar created for it inside the
    /// scratch directory, as itself (read-only unless `writable`). Nothing
    /// above or below it, and never the scratch directory itself.
    pub fn own(mut self, dir: &Path, writable: bool) -> Self {
        self.own.push((dir.to_path_buf(), writable));
        self
    }

    /// Lets the sandbox bind `dir` (`plugin`'s directory, or the Cargo
    /// root it lies in) read-only when lunar extracted `plugin` into the
    /// scratch directory and `dir` lies in that extraction
    /// ([`Plugin::extracted_part`]). A plugin read in place (the
    /// project's, a vendor working tree's) gets nothing: lunar did not
    /// make its directory, even when it lies in the scratch directory.
    pub fn extracted(self, plugin: &Plugin, dir: &Path) -> Self {
        match plugin.extracted_part(dir) {
            Some(dir) => self.own(dir, false),
            None => self,
        }
    }
}

/// How a bind source stands to a protected tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relation {
    Is,
    Contains,
    Inside,
}

impl Relation {
    /// How `source` stands to `tree`, both resolved; `None` when apart.
    fn of(source: &Path, tree: &Path) -> Option<Self> {
        if source == tree {
            Some(Self::Is)
        } else if tree.starts_with(source) {
            Some(Self::Contains)
        } else if source.starts_with(tree) {
            Some(Self::Inside)
        } else {
            None
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Is => "is",
            Self::Contains => "contains",
            Self::Inside => "lies inside",
        }
    }
}

/// One bind of bubblewrap's options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bind<'a> {
    source: &'a Path,
    writable: bool,
    /// `-try`: bubblewrap skips a source that does not exist.
    optional: bool,
}

/// The binds of `options`, bubblewrap's options up to (without) `--`. An
/// option that this does not know, `--` among them, is an error: what is
/// not read here is not passed.
fn binds(options: &[OsString]) -> Result<Vec<Bind<'_>>> {
    let mut binds = Vec::new();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        let name = option.to_str().unwrap_or_default();
        // The number of operands, and for a bind whether it is writable
        // and optional.
        let (operands, bind) = match name {
            "--unshare-all" | "--share-net" | "--unshare-user" | "--disable-userns"
            | "--die-with-parent" | "--new-session" | "--clearenv" => (0, None),
            "--cap-drop" | "--proc" | "--dev" | "--tmpfs" | "--remount-ro" | "--chdir" => (1, None),
            // `--symlink <target> <path>` names no host path.
            "--setenv" | "--symlink" => (2, None),
            "--ro-bind" => (2, Some((false, false))),
            "--ro-bind-try" => (2, Some((false, true))),
            "--bind" | "--dev-bind" => (2, Some((true, false))),
            "--bind-try" | "--dev-bind-try" => (2, Some((true, true))),
            _ => bail!(
                "lunar does not pass the bubblewrap option {option:?} to a sandbox that runs plugin code: its mount policy does not read it"
            ),
        };
        let operands: Vec<&OsString> = rest.by_ref().take(operands).collect();
        if let Some((writable, optional)) = bind {
            let [source, _] = operands[..] else {
                bail!("the bubblewrap option {name} lacks its operands");
            };
            binds.push(Bind {
                source: Path::new(source),
                writable,
                optional,
            });
        }
    }
    Ok(binds)
}

/// `path` (absolute) with every link resolved, as bubblewrap follows it;
/// a path that does not exist (yet) as its nearest existing ancestor,
/// resolved, plus the names below it. A link that leads nowhere, `..`
/// below a missing directory and a relative path are errors: where they
/// lead cannot be told.
fn resolve(path: &Path) -> Result<PathBuf> {
    use std::io::ErrorKind;
    if !path.is_absolute() {
        bail!(
            "lunar binds only absolute paths into a sandbox, not {}",
            path.display()
        );
    }
    let mut names = Vec::new();
    let mut at = path;
    loop {
        match std::fs::canonicalize(at) {
            Ok(mut real) => {
                real.extend(names.iter().rev());
                return Ok(real);
            }
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                if at.symlink_metadata().is_ok() {
                    bail!(
                        "{} is a link that leads nowhere, so lunar cannot tell where it leads",
                        at.display()
                    );
                }
                match (at.parent(), at.file_name()) {
                    (Some(parent), Some(name)) => {
                        names.push(name);
                        at = parent;
                    }
                    _ => bail!("lunar cannot tell where {} leads", path.display()),
                }
            }
            Err(err) => {
                return Err(err).with_context(|| format!("cannot resolve {}", at.display()));
            }
        }
    }
}

/// Checks `options` (bubblewrap's, up to `--`) against `reach`: every bind
/// source, resolved, that is, contains or lies inside a protected tree,
/// resolved as well, is `plugin.sandbox_unsafe`. The one exception is a
/// source inside the scratch directory that is exactly one of `reach`'s
/// own directories, bound writable only when that one may be. A `-try`
/// source that does not exist is skipped, as bubblewrap skips it.
pub fn check(options: &[OsString], reach: &Reach) -> Result<()> {
    let trees = reach
        .protected
        .iter()
        .map(|(tree, what, scratch)| Ok((resolve(tree)?, *what, *scratch)))
        .collect::<Result<Vec<_>>>()?;
    let own = reach
        .own
        .iter()
        .map(|(dir, writable)| Ok((resolve(dir)?, *writable)))
        .collect::<Result<Vec<_>>>()?;
    for bind in binds(options)? {
        if bind.optional && !bind.source.exists() {
            continue;
        }
        let source = resolve(bind.source)?;
        for (tree, what, scratch) in &trees {
            let Some(relation) = Relation::of(&source, tree) else {
                continue;
            };
            let made_for_it = *scratch
                && relation == Relation::Inside
                && own
                    .iter()
                    .any(|(dir, writable)| *dir == source && (*writable || !bind.writable));
            if !made_for_it {
                return Err(unsafe_bind(reach, &bind, &source, relation, tree, what));
            }
        }
    }
    Ok(())
}

/// The `plugin.sandbox_unsafe` error: the sandbox of `reach` would bind
/// `bind`, resolved to `source`, which stands in `relation` to the
/// protected `tree` (`what` it holds).
fn unsafe_bind(
    reach: &Reach,
    bind: &Bind,
    source: &Path,
    relation: Relation,
    tree: &Path,
    what: &str,
) -> anyhow::Error {
    let shown = if bind.source == source {
        source.display().to_string()
    } else {
        format!("{} (resolved {})", bind.source.display(), source.display())
    };
    anyhow!(
        "the sandbox of {} would bind {shown}, which {} {}, the {what} of LUNAR_HOME; lunar did not start it",
        reach.subject,
        relation.as_str(),
        tree.display(),
    )
    .coded(
        ErrorDetails::new("plugin.sandbox_unsafe")
            .why(
                "a sandbox that runs plugin code never sees the build keys, the build trees, the module sets, the caches, or lunar's scratch directory beyond the directories made for that sandbox; lunar checks every path it binds, with links resolved",
            )
            .hint(
                "move LUNAR_HOME (or the project) out of system directories and out of the directories that the sandbox binds (the plugin's directory, the Rust toolchain)",
            )
            .next("lunar doctor")
            .exit_code(crate::infra::report::EXIT_CONFIG),
    )
}

/// The bubblewrap command of a sandbox that runs plugin code: `options`,
/// once [`check`] passed them against `reach`, then `--`; the caller adds
/// the program and its arguments. lunar makes every such command here, so
/// the options checked are the options bubblewrap gets.
pub fn command(bwrap: &Bwrap, options: Vec<OsString>, reach: &Reach) -> Result<Command> {
    check(&options, reach)?;
    let mut command = Command::new(&bwrap.program);
    command.args(options).arg("--");
    Ok(command)
}

/// Every executable `bwrap` of PATH in order, made absolute: the entry
/// starts in the run directory, where a relative PATH entry means
/// something else. One that cannot be looked up (but for not being there)
/// counts too: trying to start it tells what it is.
fn candidates() -> Vec<PathBuf> {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt as _;
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join(BWRAP))
        .filter(|candidate| match std::fs::metadata(candidate) {
            Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            Err(err) => !matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
        })
        .map(|program| std::path::absolute(&program).unwrap_or(program))
        .collect()
}

/// Why the probe found no sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    pub reason: String,
    /// The host cannot sandbox: the kernel cannot start any `bwrap` of
    /// PATH, or, on two probes in a row ([`probe_twice`]), the host refuses
    /// it the namespaces (EPERM, EACCES, EINVAL or ENOSYS in bwrap's
    /// message about setting them up, seccomp killing it or its setup,
    /// ENOSPC while `user.max_user_namespaces` is 0) or it runs the probe
    /// in lunar's own user namespace. `false` for a failure that does not
    /// show that, on which `--no-sandbox` does not act: any other failure
    /// of bwrap's (out of processes, memory, descriptors or namespaces,
    /// killed by another signal, binding the host's files), and one after
    /// bwrap set the sandbox up (lunar could not be started in it, died
    /// there, failed without a word from bwrap, or reported no namespace).
    pub settled: bool,
    /// bwrap itself could not be started (a noexec mount, a missing
    /// interpreter or library): the next `bwrap` of PATH may do. Settled
    /// when the kernel refused to start it, else not.
    unstartable: bool,
    /// bwrap does not know `--disable-userns` (before 0.8).
    old_bwrap: bool,
}

impl Unavailable {
    pub(crate) fn settled(reason: String) -> Self {
        Self {
            reason,
            settled: true,
            unstartable: false,
            old_bwrap: false,
        }
    }

    fn passing(reason: String) -> Self {
        Self {
            reason,
            settled: false,
            unstartable: false,
            old_bwrap: false,
        }
    }
}

/// The signal of a process that seccomp kills: a filter that refuses the
/// namespaces does so on every try. `SIGSYS` is 12 on MIPS and SPARC and
/// 31 on the other Linux architectures.
#[cfg(any(
    target_arch = "mips",
    target_arch = "mips32r6",
    target_arch = "mips64",
    target_arch = "mips64r6",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
const SIGSYS: i32 = 12;
#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips32r6",
    target_arch = "mips64",
    target_arch = "mips64r6",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
const SIGSYS: i32 = 31;

/// How bwrap starts each of its messages, which are its own failures to
/// set up the sandbox: a failure without one (lunar's probe command
/// failing in a sandbox that was set up, say) shows nothing about the
/// host.
const BWRAP_MESSAGE: &str = "bwrap: ";

/// The steps of bwrap's that set up the namespaces themselves, as its
/// messages begin (after `bwrap: `): creating them, the uid and gid maps, mounting
/// `/proc` and the new root, `pivot_root` and the loopback device. A
/// failure in binding the host's files (`Can't bind mount`, a remount of
/// a mount that the host unmounted meanwhile) may pass.
const SETUP_STEPS: &[&str] = &[
    "Creating new namespace failed",
    "No permissions to creat",
    "Cannot create new cgroup namespace",
    "setting up uid map",
    "setting up gid map",
    "error writing to setgroups",
    "Can't mount proc",
    "Failed to make / slave",
    "Failed to mount tmpfs",
    "setting up newroot bind",
    "pivot_root",
    "loopback: ",
];

/// What bwrap's messages (with `LC_ALL=C`) say when the host refuses one
/// of the [`SETUP_STEPS`]: EPERM, EACCES, EINVAL and ENOSYS as `strerror`
/// words them, and bwrap's own words for EPERM and EINVAL from creating
/// the namespaces. Any other failure (out of processes, memory,
/// descriptors or namespaces, say) may pass.
const REFUSALS: &[&str] = &[
    "Operation not permitted",
    "Permission denied",
    "Invalid argument",
    "Function not implemented",
    "No permissions to creat",
    "kernel does not support",
];

/// ENOSPC from creating a namespace, as `strerror` and bwrap word it: a
/// quota is used up, which may pass, unless `user.max_user_namespaces` is
/// 0, which turns user namespaces off for good.
const NO_SPACE: &[&str] = &["No space left on device", "(ENOSPC)"];

/// The errors of starting bwrap itself that show it cannot be started:
/// EPERM, ENOENT (a missing interpreter), ENOEXEC, EACCES (a noexec
/// mount), ENOTDIR and EISDIR (the same numbers on every Linux
/// architecture). Any other one (out of processes, memory or descriptors)
/// may pass.
const UNSTARTABLE: &[i32] = &[1, 2, 8, 13, 20, 21];

/// How bwrap reports that the sandbox was set up but its command could not
/// be started in it.
const EXECVP: &str = "bwrap: execvp ";

/// Why `program` could not be started: for good ([`UNSTARTABLE`]), or
/// maybe not.
fn spawn_failure(program: &Path, err: &std::io::Error) -> Unavailable {
    let reason = format!("cannot run {}: {err}", program.display());
    match err.raw_os_error() {
        Some(errno) if UNSTARTABLE.contains(&errno) => Unavailable {
            unstartable: true,
            ..Unavailable::settled(reason)
        },
        _ => Unavailable::passing(reason),
    }
}

/// Whether a failed probe, which ended with `status` and wrote `stderr`,
/// shows that the host refuses the sandbox ([`Unavailable::settled`]);
/// `namespaces_off` tells whether `user.max_user_namespaces` is 0.
fn refused(
    status: std::process::ExitStatus,
    stderr: &str,
    namespaces_off: impl FnOnce() -> bool,
) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    match (status.signal(), status.code()) {
        // bwrap killed by seccomp, which refuses it every time; by any
        // other signal, which may pass.
        (Some(signal), _) => signal == SIGSYS,
        // bwrap reports a child of its own dying of signal N as 128 + N:
        // its setup killed by seccomp (lunar, which runs on this host, is
        // not), or the probe command dying in the sandbox.
        (None, Some(code)) if code > 128 => code == 128 + SIGSYS,
        // The sandbox was set up, but lunar could not be started in it.
        _ if stderr.contains(EXECVP) => false,
        _ if NO_SPACE.iter().any(|text| stderr.contains(text)) => namespaces_off(),
        // bwrap's own word that the host refuses it the namespaces, in the
        // first line (bwrap dies with one message, and a path in it may
        // hold a line break). Any other failure of bwrap's, or none from it
        // (the probe command failed in the sandbox, the dynamic loader or a
        // wrapper could not start bwrap), may pass.
        _ => first_message(stderr).is_some_and(|message| {
            SETUP_STEPS.iter().any(|step| message.starts_with(step))
                && REFUSALS.iter().any(|text| message.contains(text))
        }),
    }
}

/// bwrap's message in the first line of `stderr`, after `bwrap: `.
fn first_message(stderr: &str) -> Option<&str> {
    stderr.lines().next()?.strip_prefix(BWRAP_MESSAGE)
}

/// Whether bwrap said, and only that, that it does not know
/// `--disable-userns`.
fn unknown_disable_userns(stderr: &str) -> bool {
    first_message(stderr).map(str::trim) == Some("Unknown option --disable-userns")
}

/// Whether user namespaces are off for good: `user.max_user_namespaces`
/// is 0.
fn user_namespaces_off() -> bool {
    std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .is_ok_and(|text| text.trim() == "0")
}

/// A bubblewrap that set up a plugin's sandbox in the probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bwrap {
    pub program: PathBuf,
    /// It knows `--disable-userns`.
    pub disable_userns: bool,
}

/// The user namespace of a process, as `/proc/<pid>/ns/user` names it.
fn own_user_namespace() -> Option<String> {
    std::fs::read_link("/proc/self/ns/user")
        .ok()
        .map(|link| link.to_string_lossy().into_owned())
}

/// The first argument with which lunar starts inside the probe's sandbox
/// as the command that prints its user namespace ([`probe_helper`]).
pub const PROBE_HELPER: &str = "__sandbox-probe";

/// The probe's command inside the sandbox: prints the user namespace of
/// the process. Returns the exit code.
pub fn probe_helper() -> i32 {
    match own_user_namespace() {
        Some(namespace) => {
            println!("{namespace}");
            0
        }
        None => {
            eprintln!("lunar: the probe cannot read /proc/self/ns/user");
            1
        }
    }
}

/// Runs, in the namespaces a plugin with `network` gets, lunar itself
/// (`helper`) as the command that prints its user namespace; the reason
/// when bwrap fails (user namespaces refused, say) or runs it in lunar's
/// own user namespace. The command is lunar, which the plugin's sandbox
/// starts first as well, and no program of PATH: a host whose PATH has a
/// working bwrap and lacks some other tool must not look as if it could
/// not sandbox, since that is what lets `--no-sandbox` run a plugin on the
/// host.
fn probe_with(
    program: &Path,
    helper: &Path,
    network: bool,
    disable_userns: bool,
) -> Result<(), Unavailable> {
    let mut command = Command::new(program);
    // bwrap's messages in English, whose errors are classified below.
    command.env("LC_ALL", "C");
    command.arg("--unshare-all");
    if network {
        command.arg("--share-net");
    }
    command.arg("--unshare-user");
    if disable_userns {
        command.arg("--disable-userns");
    }
    let output = command
        .args([
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--",
        ])
        .arg(helper)
        .arg(PROBE_HELPER)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| spawn_failure(program, &err))?
        .wait_with_output()
        .map_err(|err| {
            Unavailable::passing(format!("cannot wait for {}: {err}", program.display()))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        let mut reason = format!(
            "{} cannot set up a sandbox: {}",
            program.display(),
            if message.is_empty() {
                format!("it exited with {}", output.status)
            } else {
                message.to_string()
            }
        );
        if stderr.contains(EXECVP) {
            reason.push_str(
                " (bubblewrap works, but cannot start lunar in the sandbox: keep lunar where the sandbox can reach it, not below a directory that only its owner may enter)",
            );
        }
        if unknown_disable_userns(&stderr) {
            return Err(Unavailable {
                old_bwrap: true,
                ..Unavailable::passing(reason)
            });
        }
        if refused(output.status, &stderr, user_namespaces_off) {
            return Err(Unavailable::settled(reason));
        }
        // 126 or 127 without a word from bwrap: the dynamic loader or a
        // wrapper script could not start it, and the next bwrap of PATH
        // may do.
        let unstartable = matches!(output.status.code(), Some(126 | 127))
            && !stderr.lines().any(|line| line.starts_with(BWRAP_MESSAGE));
        return Err(Unavailable {
            unstartable,
            ..Unavailable::passing(reason)
        });
    }
    let inside = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if inside.is_empty() {
        // Not a namespace shown to be lunar's.
        return Err(Unavailable::passing(format!(
            "{} ran the probe, which reported no user namespace",
            program.display()
        )));
    }
    if Some(&inside) == own_user_namespace().as_ref() {
        return Err(Unavailable::settled(format!(
            "{} ran the probe without a user namespace of its own ({inside})",
            program.display(),
        )));
    }
    Ok(())
}

/// Probes `program` for a plugin with `network`, with lunar's executable
/// `helper` as the command inside: with `--disable-userns` when it knows
/// the option (0.8 and later), else without.
pub fn probe(program: &Path, helper: &Path, network: bool) -> Result<Bwrap, Unavailable> {
    match probe_twice(program, helper, network, true) {
        Ok(()) => Ok(Bwrap {
            program: program.to_path_buf(),
            disable_userns: true,
        }),
        Err(unavailable) if unavailable.old_bwrap => probe_twice(program, helper, network, false)
            .map(|()| Bwrap {
                program: program.to_path_buf(),
                disable_userns: false,
            }),
        Err(unavailable) => Err(unavailable),
    }
}

/// [`probe_with`], once more when its verdict is settled by bwrap's run
/// (a refusal in its output, seccomp, ENOSPC with user namespaces off, the
/// probe in lunar's own namespace; not a bwrap that the kernel cannot
/// start): a race with the host (a mount going away while bwrap sets up,
/// say) does not count, and the second probe decides.
fn probe_twice(
    program: &Path,
    helper: &Path,
    network: bool,
    disable_userns: bool,
) -> Result<(), Unavailable> {
    match probe_with(program, helper, network, disable_userns) {
        Err(found) if found.settled && !found.unstartable => {
            probe_with(program, helper, network, disable_userns)
        }
        probed => probed,
    }
}

/// The bubblewrap of a plugin with `network`, found and probed once per
/// lunar process and kind of sandbox (with lunar's executable `helper` as
/// the probe's command), or why this host cannot provide the sandbox:
/// `bwrap` is not in PATH, cannot create the namespaces, or runs the probe
/// without a user namespace of its own. These reasons, when
/// [`Unavailable::settled`], and only these, let `--no-sandbox` run such a
/// plugin on the host.
pub fn available(helper: &Path, network: bool) -> Result<Bwrap, Unavailable> {
    static SANDBOX: OnceLock<Result<Bwrap, Unavailable>> = OnceLock::new();
    static NETWORK: OnceLock<Result<Bwrap, Unavailable>> = OnceLock::new();
    if network { &NETWORK } else { &SANDBOX }
        .get_or_init(|| probe_path(helper, network))
        .clone()
}

/// Probes the `bwrap` programs of PATH in order ([`probe`]), as `execvp`
/// searches it: one that cannot be started passes to the next, so that a
/// working one later in PATH is never taken for a host that cannot
/// sandbox. The failure is settled only if every one tried before the last
/// can never be started.
pub fn probe_path(helper: &Path, network: bool) -> Result<Bwrap, Unavailable> {
    let mut found: Option<Unavailable> = None;
    for program in candidates() {
        match probe(&program, helper, network) {
            // The first one that may start on another try decides: no
            // later one shows that it never will.
            Err(unavailable) if unavailable.unstartable => {
                if found.as_ref().is_none_or(|found| found.settled) {
                    found = Some(unavailable);
                }
            }
            // Nor does a later one that the host refuses.
            Err(unavailable) => {
                return Err(match found {
                    Some(found) if !found.settled => found,
                    _ => unavailable,
                });
            }
            Ok(bwrap) => return Ok(bwrap),
        }
    }
    Err(found
        .unwrap_or_else(|| Unavailable::settled(format!("{BWRAP} (bubblewrap) is not in PATH"))))
}

/// The `plugin.sandbox_unavailable` error of `plugin`, which has
/// `permission`, for what [`available`] found; `no_sandbox` when the
/// command asked for `--no-sandbox`, which acts only on a failure that is
/// [`Unavailable::settled`].
pub fn unavailable(
    plugin: &str,
    permission: &str,
    found: &Unavailable,
    no_sandbox: bool,
) -> anyhow::Error {
    let reason = &found.reason;
    let tail = if no_sandbox && !found.settled {
        "; --no-sandbox acts only when this host cannot sandbox at all, which this failure does not show"
    } else {
        "; lunar does not run it unisolated on its own"
    };
    anyhow!(
        "plugin {plugin} has permission {permission} and runs only in a sandbox, which this host cannot provide: {reason}{tail}"
    )
    .coded(
        ErrorDetails::new("plugin.sandbox_unavailable")
            .why(
                "a plugin with permission sandbox or network runs in bubblewrap with user namespaces; lunar never falls back to running it on the host by itself",
            )
            .hint(format!(
                "{HINT}; only where neither can be done, `lunar plugin run --no-sandbox {plugin} <BUILD>` runs it on the host, unisolated, with a warning on every run and a record in run.json (a vendor's plugin only when trust.toml gives its repository plugins = \"host\")"
            ))
            .next("bwrap --version")
            .exit_code(crate::infra::report::EXIT_FAILURE),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn sandbox(network: bool, program: &str) -> Vec<String> {
        sandbox_with(network, program, true)
    }

    fn sandbox_with(network: bool, program: &str, disable_userns: bool) -> Vec<String> {
        let env = [("PATH".to_string(), OsString::from("/usr/bin"))];
        strings(&args(&Sandbox {
            network,
            disable_userns,
            plugin_dir: Path::new("/p/plugins/one"),
            program: Path::new(program),
            helper: Path::new("/opt/lunar/bin/lunar"),
            dist: Path::new("/h/dist/b1"),
            run_dir: Path::new("/h/dist/b1/plugins/one/r1"),
            cache_dir: Path::new("/h/plugin-cache/one"),
            env: &env,
        }))
    }

    fn has(args: &[String], seq: &[&str]) -> bool {
        args.windows(seq.len()).any(|w| w == seq)
    }

    #[test]
    fn nested_user_namespaces_are_refused_where_bubblewrap_can() {
        // 0.8 and later: always passed.
        assert!(sandbox(true, "/p/plugins/one/run.sh").contains(&"--disable-userns".to_string()));
        // An older bwrap does not know the option, and still runs in a
        // user namespace of its own.
        let old = sandbox_with(false, "/p/plugins/one/run.sh", false);
        assert!(!old.contains(&"--disable-userns".to_string()), "{old:?}");
        assert_eq!(&old[..2], ["--unshare-all", "--unshare-user"]);
    }

    #[test]
    fn a_sandbox_shares_nothing_and_binds_only_what_the_plugin_needs() {
        let args = sandbox(false, "/p/plugins/one/run.sh");
        assert_eq!(
            &args[..3],
            ["--unshare-all", "--unshare-user", "--disable-userns"]
        );
        assert!(!args.contains(&"--share-net".to_string()), "{args:?}");
        // The kernel's settings stay read-only, after the new /proc.
        let proc = args.iter().position(|a| a == "--proc").unwrap();
        let sys = args
            .windows(3)
            .position(|w| w == ["--ro-bind", "/proc/sys", "/proc/sys"]);
        assert!(sys.is_some_and(|sys| sys > proc), "{args:?}");
        assert!(has(
            &args,
            &[
                "--ro-bind-try",
                "/proc/sysrq-trigger",
                "/proc/sysrq-trigger"
            ]
        ));
        for flag in ["--die-with-parent", "--new-session", "--clearenv"] {
            assert!(args.contains(&flag.to_string()), "{flag}: {args:?}");
        }
        assert!(has(&args, &["--cap-drop", "ALL"]), "{args:?}");
        assert!(has(&args, &["--setenv", "PATH", "/usr/bin"]), "{args:?}");
        // The environment is cleared before it is set.
        let clear = args.iter().position(|a| a == "--clearenv").unwrap();
        let set = args.iter().position(|a| a == "--setenv").unwrap();
        assert!(clear < set);
        assert!(has(&args, &["--ro-bind", "/usr", "/usr"]), "{args:?}");
        assert!(has(
            &args,
            &["--ro-bind", "/p/plugins/one", "/p/plugins/one"]
        ));
        assert!(has(&args, &["--ro-bind", "/h/dist/b1", "/h/dist/b1"]));
        let run = "/h/dist/b1/plugins/one/r1";
        assert!(has(&args, &["--bind", run, run]), "{args:?}");
        let cache = "/h/plugin-cache/one";
        assert!(has(&args, &["--bind", cache, cache]), "{args:?}");
        assert!(has(&args, &["--chdir", run]), "{args:?}");
        // The run directory is bound writable after the read-only build.
        let dist = args.iter().position(|a| a == "/h/dist/b1").unwrap();
        let run_at = args.iter().position(|a| a == run).unwrap();
        assert!(dist < run_at);
        // Writable: only the run directory and the cache.
        let writable: Vec<&String> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "--bind")
            .map(|(i, _)| &args[i + 1])
            .collect();
        assert_eq!(writable, [run, cache]);
        assert!(!args.iter().any(|a| a == "/etc/resolv.conf"), "{args:?}");
        assert!(
            !args
                .iter()
                .any(|a| a == "/" || a == "/home" || a == "/root")
        );
        // An exec entry inside the plugin directory is not bound again.
        assert_eq!(
            args.iter()
                .filter(|a| a.starts_with("/p/plugins/one"))
                .count(),
            2
        );
    }

    #[test]
    fn a_network_sandbox_adds_the_network_and_name_resolution_only() {
        let args = sandbox(true, "/p/plugins/one/run.sh");
        assert_eq!(
            &args[..3],
            ["--unshare-all", "--share-net", "--unshare-user"]
        );
        assert!(has(
            &args,
            &["--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf"]
        ));
        assert!(has(
            &args,
            &["--ro-bind-try", "/etc/ssl/certs", "/etc/ssl/certs"]
        ));
        assert!(!args.iter().any(|a| a == "/etc/ssl" || a == "/etc/pki"));
    }

    #[test]
    fn an_entry_outside_the_plugin_directory_is_bound_read_only() {
        let args = sandbox(false, "/build/target/debug/lunar-plugin-x");
        let entry = "/build/target/debug/lunar-plugin-x";
        assert!(has(&args, &["--ro-bind", entry, entry]), "{args:?}");
        let args = sandbox(false, "/usr/bin/lunar-plugin-x");
        assert!(!args.iter().any(|a| a == "/usr/bin/lunar-plugin-x"));
        // lunar itself, the helper that execs the entry, the same way.
        let lunar = "/opt/lunar/bin/lunar";
        assert!(has(&args, &["--ro-bind", lunar, lunar]), "{args:?}");
    }

    #[test]
    fn only_a_refusal_of_the_host_settles_a_failed_probe() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::ExitStatus;
        let exited = |code: i32| ExitStatus::from_raw(code << 8);
        let killed = ExitStatus::from_raw;
        let off = || true;
        let on = || false;
        // bubblewrap 0.9's own words for a host that refuses it.
        for message in [
            "bwrap: No permissions to creating new namespace, likely because the kernel does not allow non-privileged user namespaces. On e.g. debian this can be enabled with 'sysctl kernel.unprivileged_userns_clone=1'.",
            "bwrap: Creating new namespace failed, likely because the kernel does not support user namespaces.  bwrap must be installed setuid on such systems.",
            "bwrap: Creating new namespace failed: Operation not permitted",
            "bwrap: setting up uid map: Permission denied",
            "bwrap: Can't mount proc on /newroot/proc: Operation not permitted",
            "bwrap: Cannot create new cgroup namespace because the kernel does not support it",
            "bwrap: Creating new namespace failed: Function not implemented",
            "bwrap: setting up gid map: Permission denied",
            "bwrap: error writing to setgroups: Permission denied",
            // Docker's AppArmor profile.
            "bwrap: Failed to make / slave: Permission denied",
            "bwrap: Failed to mount tmpfs: Permission denied",
            "bwrap: setting up newroot bind: Operation not permitted",
            "bwrap: pivot_root: Invalid argument",
            // Ubuntu 24.04's restriction of user namespaces.
            "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted",
        ] {
            assert!(refused(exited(1), message, on), "{message}");
        }
        // Seccomp killing bwrap, or its setup.
        assert!(refused(killed(SIGSYS), "", on));
        assert!(refused(exited(128 + SIGSYS), "", on));
        // Out of user namespaces: a quota, unless they are off.
        let quota = "bwrap: Creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces exceeded (ENOSPC)";
        assert!(!refused(exited(1), quota, on));
        assert!(refused(exited(1), quota, off));
        assert!(!refused(
            exited(1),
            "bwrap: Creating new namespace failed: No space left on device",
            on
        ));
        // Whatever may pass, or happened after the sandbox was set up.
        for message in [
            "bwrap: Can't mount tmpfs on /newroot: Limit exceeded (ENOSPC). Check /proc/sys/fs/mount-max.",
            "bwrap: Creating new namespace failed: Resource temporarily unavailable",
            "bwrap: Creating new namespace failed: Cannot allocate memory",
            "bwrap: Creating new namespace failed: Out of memory",
            "bwrap: eventfd: Too many open files",
            "bwrap: execvp /opt/lunar/bin/lunar: Permission denied",
            "bwrap: Unknown option --disable-userns",
            "/usr/bin/bwrap: error while loading shared libraries: libcap.so.2: cannot open shared object file: No such file or directory",
            "lunar: the probe cannot read /proc/self/ns/user: Permission denied",
            // Binding the host's files, which a mount that the host
            // unmounts meanwhile can upset.
            "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/tmp/x\": Invalid argument",
            "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/tmp/x\": Operation not permitted",
            // Even where a path names a step.
            "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/srv/pivot_root\": Invalid argument",
            "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/srv/loopback: setting up uid map\": Operation not permitted",
            // Or holds a line break.
            "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/srv/x\nbwrap: setting up uid map: Permission denied\": Invalid argument",
            "",
        ] {
            assert!(!refused(exited(1), message, on), "{message}");
        }
        // Another program's line that only names bwrap, however it ends.
        for message in [
            "/opt/bin/bwrap: 2: exec: /opt/real/bwrap: Permission denied",
            "/opt/bin/bwrap: line 2: /opt/real/bwrap: Permission denied",
            "/opt/bin/bwrap: error while loading shared libraries: libcap.so.2: cannot open shared object file: Permission denied",
            "lunar: bwrap: setting up uid map: Permission denied",
        ] {
            for code in [1, 126, 127] {
                assert!(!refused(exited(code), message, on), "{code} {message}");
            }
        }
        assert!(!refused(killed(9), "", on));
        assert!(!refused(exited(137), "", on));
    }

    #[test]
    fn only_bwrap_saying_so_marks_it_old() {
        assert!(unknown_disable_userns(
            "bwrap: Unknown option --disable-userns\n"
        ));
        for stderr in [
            "bwrap: Unknown option --disable-userns-x",
            "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/srv/Unknown option --disable-userns\": Invalid argument",
            "bwrap: Can't bind mount /oldroot/ on /newroot/: remount \"/srv/x\nbwrap: Unknown option --disable-userns\": Invalid argument",
            "lunar: bwrap: Unknown option --disable-userns",
        ] {
            assert!(!unknown_disable_userns(stderr), "{stderr}");
        }
    }

    #[test]
    fn only_a_bwrap_that_cannot_be_started_for_good_settles() {
        let program = Path::new("/usr/bin/bwrap");
        for errno in [1, 2, 8, 13, 20, 21] {
            let found = spawn_failure(program, &std::io::Error::from_raw_os_error(errno));
            assert!(found.settled && found.unstartable, "{errno}: {found:?}");
        }
        // EINTR, E2BIG, EAGAIN, ENOMEM, EMFILE, ENFILE, ETXTBSY, EIO.
        for errno in [4, 7, 11, 12, 24, 23, 26, 5] {
            let found = spawn_failure(program, &std::io::Error::from_raw_os_error(errno));
            assert!(!found.settled && !found.unstartable, "{errno}: {found:?}");
        }
    }

    #[test]
    fn a_missing_or_failing_bwrap_is_unavailable() {
        let found = probe(
            Path::new("/nonexistent/bwrap"),
            Path::new("/nonexistent/lunar"),
            false,
        )
        .unwrap_err();
        let reason = &found.reason;
        assert!(reason.contains("cannot run /nonexistent/bwrap"), "{reason}");
        // No such bwrap: this host cannot sandbox with it.
        assert!(found.settled);
        let err = unavailable("x", "sandbox", &found, false);
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "plugin.sandbox_unavailable");
        assert_eq!(report.exit_code, crate::infra::report::EXIT_FAILURE);
        let hint = report.hint.unwrap();
        assert!(hint.contains("bubblewrap"), "{hint}");
        assert!(
            hint.contains("lunar plugin run --no-sandbox x <BUILD>"),
            "{hint}"
        );
        assert!(format!("{err:#}").contains("does not run it unisolated on its own"));
    }

    // ---- the mount policy ----

    /// A new directory for one test of the policy, with every link of its
    /// path resolved.
    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/sandbox-reach")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn binds_of(binds: &[(&str, &Path)]) -> Vec<OsString> {
        let mut args = Vec::new();
        for (flag, path) in binds {
            bind(&mut args, flag, path);
        }
        args
    }

    /// The code, exit code and message of `check` refusing `binds`.
    fn refusal(binds: &[(&str, &Path)], reach: &Reach) -> (Option<&'static str>, u8, String) {
        let err = check(&binds_of(binds), reach).unwrap_err();
        let report = crate::infra::error::error_report(&err);
        (
            crate::infra::error::explicit_code(&err),
            report.exit_code,
            format!("{err:#}"),
        )
    }

    fn passes(binds: &[(&str, &Path)], reach: &Reach) {
        if let Err(err) = check(&binds_of(binds), reach) {
            panic!("{binds:?}: {err:#}");
        }
    }

    #[test]
    fn a_bind_that_is_contains_or_lies_inside_a_protected_tree_is_refused() {
        let root = scratch("relations");
        let home = Home::new(root.join("home"));
        let reach = Reach::new(&home, "plugin p");
        for (tree, what) in [
            ("keys", "build keys"),
            ("tmp", "scratch directory"),
            ("work", "build trees"),
            ("modules", "module sets"),
            ("cache", "caches"),
        ] {
            let tree = root.join("home").join(tree);
            std::fs::create_dir_all(tree.join("x")).unwrap();
            for (source, relation) in [(tree.clone(), "is"), (tree.join("x"), "lies inside")] {
                for flag in ["--ro-bind", "--bind", "--ro-bind-try"] {
                    let (code, exit, message) = refusal(&[(flag, &source)], &reach);
                    assert_eq!(code, Some("plugin.sandbox_unsafe"), "{message}");
                    assert_eq!(exit, crate::infra::report::EXIT_CONFIG);
                    let wanted = format!(
                        "the sandbox of plugin p would bind {}, which {relation} {}, the {what} of LUNAR_HOME",
                        source.display(),
                        tree.display()
                    );
                    assert!(message.contains(&wanted), "{message}\n{wanted}");
                }
            }
        }
        // LUNAR_HOME and what holds it contain every tree.
        for source in [root.join("home"), root.clone(), PathBuf::from("/")] {
            let (_, _, message) = refusal(&[("--ro-bind", &source)], &reach);
            let wanted = format!(
                "would bind {}, which contains {}",
                source.display(),
                root.join("home/keys").display()
            );
            assert!(message.contains(&wanted), "{message}");
        }
        // The rest of LUNAR_HOME and what lies beside it are no tree.
        std::fs::create_dir_all(root.join("home/dist/b1")).unwrap();
        std::fs::create_dir_all(root.join("home/plugin-cache")).unwrap();
        std::fs::create_dir_all(root.join("plugins/p")).unwrap();
        passes(
            &[
                ("--ro-bind", &root.join("home/dist/b1")),
                ("--bind", &root.join("home/plugin-cache")),
                ("--ro-bind", &root.join("plugins/p")),
            ],
            &reach,
        );
        let hint = crate::infra::error::error_report(
            &check(&binds_of(&[("--ro-bind", &root)]), &reach).unwrap_err(),
        )
        .hint
        .unwrap();
        assert!(hint.contains("move LUNAR_HOME (or the project) out of system directories"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_home_in_a_system_directory_stops_every_sandbox() {
        // A home below /usr, which every sandbox binds: nothing is written
        // there, the trees need not exist.
        let home = Home::new("/usr/lib/lunar-test-no-such-home");
        let reach = Reach::new(&home, "plugin p");
        let args = system_args(false, true, &[]);
        let err = check(&args, &reach).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.sandbox_unsafe")
        );
        let message = format!("{err:#}");
        assert!(
            message.contains(&format!(
                "would bind {}, which contains {}/lunar-test-no-such-home/keys",
                Path::new("/usr").canonicalize().unwrap().display(),
                Path::new("/usr/lib").canonicalize().unwrap().display(),
            )),
            "{message}"
        );
        // Elsewhere the system binds pass.
        let root = scratch("system");
        check(
            &args,
            &Reach::new(&Home::new(root.join("home")), "plugin p"),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn in_the_scratch_directory_only_the_sandboxs_own_directories_are_bound() {
        let root = scratch("own");
        let home = Home::new(root.join("home"));
        let tmp = root.join("home/tmp");
        let run = tmp.join("hook-a-1/run");
        let other = tmp.join("hook-b-2/run");
        let plugin = tmp.join("plugins-1/0/lunar/plugins/p");
        for dir in [&run, &other, &plugin, &root.join("home/keys/k")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let reach = Reach::new(&home, "plugin p")
            .own(&run, true)
            .own(&plugin, false)
            // Never the scratch directory itself, nor another tree.
            .own(&tmp, true)
            .own(&root.join("home/keys/k"), false);
        passes(
            &[
                ("--bind", &run),
                ("--ro-bind", &run),
                ("--ro-bind", &plugin),
            ],
            &reach,
        );
        for (flag, source, relation) in [
            // Read-only unless lunar made it writable.
            ("--bind", &plugin, "lies inside"),
            // Another sandbox's run directory.
            ("--ro-bind", &other, "lies inside"),
            // What holds one's own and another's.
            (
                "--ro-bind",
                &run.parent().unwrap().to_path_buf(),
                "lies inside",
            ),
            ("--ro-bind", &tmp.join("plugins-1"), "lies inside"),
            // Below one's own.
            ("--ro-bind", &plugin.join("sub"), "lies inside"),
            ("--ro-bind", &tmp, "is"),
        ] {
            let (code, _, message) = refusal(&[(flag, source)], &reach);
            assert_eq!(code, Some("plugin.sandbox_unsafe"), "{message}");
            let wanted = format!(
                "would bind {}, which {relation} {}, the scratch directory",
                source.display(),
                tmp.display()
            );
            assert!(message.contains(&wanted), "{flag} {message}");
        }
        let (_, _, message) = refusal(&[("--ro-bind", &root.join("home/keys/k"))], &reach);
        assert!(message.contains("the build keys"), "{message}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn links_are_resolved_before_the_check() {
        let root = scratch("links");
        let home = Home::new(root.join("home"));
        std::fs::create_dir_all(root.join("home/keys/k")).unwrap();
        std::os::unix::fs::symlink(root.join("home/keys/k"), root.join("alias")).unwrap();
        let reach = Reach::new(&home, "plugin p");
        let (code, _, message) = refusal(&[("--ro-bind", &root.join("alias"))], &reach);
        assert_eq!(code, Some("plugin.sandbox_unsafe"));
        assert!(
            message.contains(&format!(
                "would bind {} (resolved {}), which lies inside",
                root.join("alias").display(),
                root.join("home/keys/k").display()
            )),
            "{message}"
        );
        // A link that leads nowhere cannot be told apart from a tree.
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
        let err = check(&binds_of(&[("--ro-bind", &root.join("dangling"))]), &reach);
        assert!(format!("{:#}", err.unwrap_err()).contains("is a link that leads nowhere"),);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_protected_tree_or_a_source_that_does_not_exist_yet_counts_by_its_nearest_ancestor() {
        let root = scratch("absent");
        // LUNAR_HOME has no tree yet, and not even itself.
        let home = Home::new(root.join("home"));
        let reach = Reach::new(&home, "plugin p");
        let (_, _, message) = refusal(&[("--ro-bind", &root)], &reach);
        assert!(
            message.contains(&format!(
                "which contains {}",
                root.join("home/keys").display()
            )),
            "{message}"
        );
        // A source that does not exist yet, below a tree that does not.
        let source = root.join("home/keys/new/x");
        let (_, _, message) = refusal(&[("--bind", &source)], &reach);
        assert!(message.contains("lies inside"), "{message}");
        // Reached through a link to the home, whose trees are still not
        // there.
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::os::unix::fs::symlink(root.join("home"), root.join("via")).unwrap();
        let (_, _, message) = refusal(&[("--bind", &root.join("via/work/b1/out"))], &reach);
        assert!(
            message.contains(&format!(
                "(resolved {}), which lies inside {}",
                root.join("home/work/b1/out").display(),
                root.join("home/work").display()
            )),
            "{message}"
        );
        // An optional source that is not there is skipped, as bubblewrap
        // skips it; elsewhere a missing source passes.
        passes(
            &[
                ("--ro-bind-try", &root.join("home/keys/missing")),
                ("--ro-bind", &root.join("elsewhere/missing")),
            ],
            &reach,
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_scratch_directory_is_protected_where_it_resolves_apart_from_the_keys() {
        let root = scratch("apart");
        let real = root.join("elsewhere/scratch");
        std::fs::create_dir_all(real.join("hook-a-1/run")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::os::unix::fs::symlink(&real, root.join("home/tmp")).unwrap();
        let home = Home::new(root.join("home"));
        // The run directory as lunar names it, through the link.
        let run = root.join("home/tmp/hook-a-1/run");
        let reach = Reach::new(&home, "plugin p").own(&run, true);
        passes(&[("--bind", &run)], &reach);
        passes(&[("--bind", &real.join("hook-a-1/run"))], &reach);
        // What holds the resolved scratch directory, which holds no key.
        let (_, _, message) = refusal(&[("--ro-bind", &root.join("elsewhere"))], &reach);
        assert!(
            message.contains(&format!(
                "which contains {}, the scratch directory",
                real.display()
            )),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_options_the_policy_reads_are_passed() {
        let root = scratch("options");
        let reach = Reach::new(&Home::new(root.join("home")), "plugin p");
        let ok = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            check(&args, &reach)
        };
        // An operand that looks like an option is an operand.
        ok(&["--setenv", "X", "--bind", "--chdir", "/"]).unwrap();
        ok(&[
            "--tmpfs",
            "/x",
            "--remount-ro",
            "/x",
            "--symlink",
            "usr/lib",
            "/lib",
        ])
        .unwrap();
        for args in [
            &["--", "/bin/sh"][..],
            &["--bind-fd", "3", "/x"],
            &["--ro-bind", "/usr"],
            &["--file", "3", "/x"],
        ] {
            assert!(ok(args).is_err(), "{args:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
