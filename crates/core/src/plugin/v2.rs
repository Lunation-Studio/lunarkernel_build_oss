//! Execution shared by build hooks and command plugins.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::{
    fs::{DirBuilderExt, PermissionsExt},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use lunar_plugin_api::{CONTEXT_FILE, RESULT_FILE};

use crate::infra::home::Home;
use crate::infra::report::display_text;

use super::sandbox::{self, Bwrap};
use super::{Plugin, ResolvedEntry, cargo, kill, run, tree};

/// Where the sandbox shows the plugin directory, read-only.
pub const SANDBOX_PLUGIN_DIR: &str = "/lunar/plugin";
/// Where the sandbox shows the run directory, the only writable one.
pub const SANDBOX_RUN_DIR: &str = "/lunar/run";
const SANDBOX_ENTRY_DIR: &str = "/lunar/entry";
const OUTPUT_TAIL: usize = 64 << 10;
const AFTER_EXIT: Duration = Duration::from_secs(2);

/// A private temporary parent and the run directory it owns.
pub(super) struct RunDir {
    pub parent: PathBuf,
    pub path: PathBuf,
    pub fd: File,
}

impl RunDir {
    pub fn new(home: &Home, kind: &str, plugin: &str) -> Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let parent = home
            .tmp_dir()?
            .join(format!("{kind}-{plugin}-{}-{stamp}", std::process::id()));
        let mut private = fs::DirBuilder::new();
        private.mode(0o700);
        private
            .create(&parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
        let path = parent.join("run");
        let opened = (|| {
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
            private.create(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            tree::open_dir(&path)
        })();
        match opened {
            Ok(fd) => Ok(Self { parent, path, fd }),
            Err(error) => {
                let _ = crate::infra::home::remove_tree(&parent);
                Err(error).with_context(|| format!("cannot create {}", path.display()))
            }
        }
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = crate::infra::home::remove_tree(&self.parent);
    }
}

pub(super) fn entry(
    home: &Home,
    plugin: &Plugin,
    bwrap: &Bwrap,
    lunar_exe: &Path,
) -> Result<ResolvedEntry> {
    if plugin.manifest.entry.cargo.is_some() {
        cargo::build(home, plugin, cargo::BuildIsolation::Sandbox(bwrap))
    } else {
        super::discover::resolve_entry(plugin, lunar_exe.parent())
    }
}

fn tail_of(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => {
                    kept.extend_from_slice(&buffer[..size]);
                    if kept.len() > 2 * OUTPUT_TAIL {
                        kept.drain(..kept.len() - OUTPUT_TAIL);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if kept.len() > OUTPUT_TAIL {
            kept.drain(..kept.len() - OUTPUT_TAIL);
        }
        kept
    })
}

fn finished_by<T>(thread: &JoinHandle<T>, until: Instant) -> bool {
    while !thread.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    thread.is_finished()
}

fn tail_by(thread: JoinHandle<Vec<u8>>, until: Instant) -> String {
    if !finished_by(&thread, until) {
        return String::new();
    }
    let bytes = thread.join().unwrap_or_default();
    display_text(String::from_utf8_lossy(&bytes).trim_end())
}

/// The sandbox entry, context, read-only additions and bounds of one protocol-v2 invocation.
pub(super) struct Execution<'a> {
    /// The home whose protected trees the sandbox may not bind.
    pub home: &'a Home,
    pub plugin: &'a Plugin,
    pub bwrap: &'a Bwrap,
    pub entry: &'a ResolvedEntry,
    pub run: &'a RunDir,
    pub context: &'a [u8],
    /// Files (name and bytes) that lunar writes into the run directory
    /// next to `context.json` before the entry starts.
    pub inputs: &'a [(&'a str, &'a [u8])],
    /// Read-only binds (host source, sandbox target). A source that lunar
    /// staged below the run's private parent is the sandbox's own; any
    /// other is checked as every bind is.
    pub sources: &'a [(PathBuf, PathBuf)],
    pub timeout: u64,
    pub result_limit: u64,
}

impl Execution<'_> {
    /// The mount policy of this run: in the scratch directory the sandbox
    /// sees its own run directory (writable), the plugin's directory when
    /// lunar extracted the plugin there, and the sources that lunar staged
    /// below the run's private parent for it (read-only).
    fn reach(&self) -> sandbox::Reach {
        let mut reach = sandbox::Reach::new(self.home, format!("plugin {}", self.plugin.name))
            .own(&self.run.path, true)
            .extracted(self.plugin, &self.plugin.dir);
        // Compared with links resolved, as the policy compares them: a
        // name with `..` or a link does not make a source staged.
        let parent = fs::canonicalize(&self.run.parent).ok();
        let run = fs::canonicalize(&self.run.path).ok();
        for (source, _) in self.sources {
            let Ok(real) = fs::canonicalize(source) else {
                continue;
            };
            let staged = parent
                .as_ref()
                .is_some_and(|parent| real.starts_with(parent) && real != *parent)
                && !run.as_ref().is_some_and(|run| real.starts_with(run));
            if staged {
                reach = reach.own(&real, false);
            }
        }
        reach
    }

    /// Runs the entry once and checks its bounded result, quoting output tails on failure.
    pub fn execute<T>(
        &self,
        parse: impl FnOnce(&[u8]) -> Result<T, String>,
        failed: impl Fn(&str) -> anyhow::Error,
    ) -> Result<T> {
        let inputs =
            std::iter::once((CONTEXT_FILE, self.context)).chain(self.inputs.iter().copied());
        for (name, bytes) in inputs {
            let file = self.run.path.join(name);
            fs::write(&file, bytes).with_context(|| format!("cannot write {}", file.display()))?;
        }

        let env = vec![
            ("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".into()),
            ("LANG".to_string(), "C.UTF-8".into()),
            ("LUNAR_PLUGIN_OUT".to_string(), SANDBOX_RUN_DIR.into()),
            (
                "LUNAR_PLUGIN_CONTEXT".to_string(),
                Path::new(SANDBOX_RUN_DIR)
                    .join(CONTEXT_FILE)
                    .into_os_string(),
            ),
        ];
        let mut args = sandbox::system_args(false, self.bwrap.disable_userns, &env);
        args.extend([
            "--ro-bind".into(),
            self.plugin.dir.clone().into_os_string(),
            SANDBOX_PLUGIN_DIR.into(),
        ]);
        cargo::hide_key_skipped(&mut args, &self.plugin.dir, Path::new(SANDBOX_PLUGIN_DIR));
        let program = match self.entry.program.strip_prefix(&self.plugin.dir) {
            Ok(relative) => Path::new(SANDBOX_PLUGIN_DIR).join(relative),
            Err(_) if self.entry.program.starts_with("/usr") => self.entry.program.clone(),
            Err(_) => {
                let name = self.entry.program.file_name().unwrap_or_default();
                let target = Path::new(SANDBOX_ENTRY_DIR).join(name);
                args.extend([
                    "--ro-bind".into(),
                    self.entry.program.clone().into_os_string(),
                    target.clone().into_os_string(),
                ]);
                target
            }
        };
        for (source, target) in self.sources {
            args.extend([
                "--ro-bind".into(),
                source.clone().into_os_string(),
                target.clone().into_os_string(),
            ]);
        }
        args.extend([
            "--bind".into(),
            self.run.path.clone().into_os_string(),
            SANDBOX_RUN_DIR.into(),
            "--chdir".into(),
            SANDBOX_RUN_DIR.into(),
        ]);
        let mut command = sandbox::command(self.bwrap, args, &self.reach())?;
        command
            .arg(program)
            .args(&self.entry.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let highest = run::highest_fd()?;
        // SAFETY: the closure only calls fcntl, which is async-signal-safe,
        // and allocates nothing.
        unsafe {
            command.pre_exec(move || run::close_on_exec_from_3(highest, -1));
        }

        let clock = Instant::now();
        let mut child = command.spawn().map_err(|error| {
            failed(&format!(
                "cannot start {}: {error}",
                self.bwrap.program.display()
            ))
        })?;
        let mut stdin = child.stdin.take().context("no stdin pipe")?;
        let fed = self.context.to_vec();
        let feeder = std::thread::spawn(move || {
            let _ = stdin.write_all(&fed);
        });
        let stdout = tail_of(child.stdout.take().context("no stdout pipe")?);
        let stderr = tail_of(child.stderr.take().context("no stderr pipe")?);
        let deadline = clock + Duration::from_secs(self.timeout);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break Ok(()),
                Ok(Some(status)) => break Err(format!("its entry exited with {status}")),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                waiting => {
                    let killed = kill::kill_tree(child.id(), None);
                    let _ = child.wait();
                    break Err(match waiting {
                        Err(error) => format!("cannot wait for the entry: {error}"),
                        _ => format!(
                            "it did not finish within its timeout of {} s; lunar killed it and every process it started ({} in all)",
                            self.timeout, killed.signalled
                        ),
                    });
                }
            }
        };
        let until = Instant::now() + AFTER_EXIT;
        finished_by(&feeder, until);
        let out = tail_by(stdout, until);
        let err = tail_by(stderr, until);
        let result = status.and_then(|()| {
            let bytes = tree::read_child(&self.run.fd, OsStr::new(RESULT_FILE), self.result_limit)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound => "its entry wrote no result.json".to_string(),
                    _ => format!("result.json: {error}"),
                })?;
            parse(&bytes)
        });
        result.map_err(|mut why| {
            for (name, text) in [("stderr", err), ("stdout", out)] {
                if !text.is_empty() {
                    why.push_str(&format!("\n{name}:\n{text}"));
                }
            }
            failed(&why)
        })
    }
}
