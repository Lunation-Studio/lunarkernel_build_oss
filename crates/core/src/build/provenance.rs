// SPDX-License-Identifier: Apache-2.0
//! Whether a locked commit is on the `main` branch of a vendor's trusted URL.
//!
//! `vendor lock` checks this before it records a plugin row with permission
//! `network` or `host`, and `plugin run --no-sandbox` before it puts a plugin
//! on the host: trusting a URL says nothing about a commit that only a local
//! clone has.
//!
//! Every step runs in one new bare repository (`git -C <repo>`) with one
//! environment, so that the configuration `git` reads (conditional includes
//! too) is the same for each step and nothing of the caller's repository
//! (`GIT_DIR`, alternates, grafts, replace refs, command-line configuration)
//! can forge the history. The user's global configuration stays, since
//! credential helpers for private repositories live there.
//!
//! 1. `git ls-remote --get-url <url>` must print the URL itself; a rewrite
//!    (`insteadOf`) means the check would ask another repository.
//! 2. `git ls-remote <url> refs/heads/main`: a tip equal to the commit is on
//!    main, with no fetch.
//! 3. Fetch the remote main into the repository, without trees when the
//!    server can filter.
//! 4. `git merge-base --is-ancestor <commit> <fetched main>`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::infra::git;
use crate::infra::home::remove_tree;
use crate::plugin::kill;

/// The local ref that step 3 fetches the remote main into.
const FETCHED: &str = "refs/provenance/main";

/// The `GIT_*` variables of the caller's environment that git keeps: what
/// it needs to reach a remote, and what restricts how. Every other one is
/// removed, since each can make the check read another repository, other
/// objects or other configuration, or make git write its command line,
/// and with it the URL, to a trace file.
const KEPT_ENV: &[&str] = &[
    // The user's global configuration, with its credential helpers and
    // proxies; trace targets set there are turned off below.
    "GIT_CONFIG_GLOBAL",
    // The ssh program, and which options it takes.
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
    // The certificates that https trusts.
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    // The client certificate https authenticates with; verification of
    // the server stays as it is.
    "GIT_SSL_CERT",
    "GIT_SSL_KEY",
    "GIT_SSL_CERT_PASSWORD_PROTECTED",
    // The proxy of the git:// protocol.
    "GIT_PROXY_COMMAND",
    // The program that asks for a credential.
    "GIT_ASKPASS",
    // The transports the caller allows; it only restricts.
    "GIT_ALLOW_PROTOCOL",
    // Whether a request counts as the user's; it only restricts.
    "GIT_PROTOCOL_FROM_USER",
];

/// Variables that turn off the trace2 targets that the system or global
/// configuration sets (`trace2.eventTarget`, ...): git takes them over the
/// configuration.
const NO_TRACE2: &[&str] = &["GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF"];

/// What the check found for one (URL, commit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Provenance {
    /// The commit is the tip of the remote main or one of its ancestors.
    OnMain,
    /// The remote main (or its absence) shows the commit is not on it.
    NotOnMain,
    /// The check could not run: the URL is rewritten, the remote cannot be
    /// read, the fetch failed, `git` is missing, or the input is invalid.
    /// `reason` is one of lunar's fixed sentences: it holds no URL and
    /// nothing that git printed.
    Unverifiable { reason: String },
}

/// Checks whether `commit` (40 hexadecimal digits) is on the `main` branch of
/// `url`, in a temporary repository below `tmp`.
pub(crate) fn check(tmp: &Path, url: &str, commit: &str) -> Provenance {
    Checker::default().check(tmp, url, commit)
}

/// What one isolated session with a remote may take: the bytes of its
/// temporary repository and the time until `deadline`. A git command that
/// goes past either is killed with every process it started.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) bytes: u64,
    pub(crate) deadline: Instant,
}

/// How often a limited git command is looked at, and how often the size
/// of its repository is measured.
const POLL: Duration = Duration::from_millis(50);
const MEASURE_EVERY: Duration = Duration::from_millis(500);

/// The results of one run (`vendor lock`): each (URL, commit) is checked
/// once.
#[derive(Debug, Default)]
pub(crate) struct ProvenanceMemo {
    checker: Checker,
    results: BTreeMap<(String, String), Provenance>,
}

impl ProvenanceMemo {
    /// [`check`], or what it answered before for the same URL and commit.
    pub(crate) fn check(&mut self, tmp: &Path, url: &str, commit: &str) -> Provenance {
        let key = (url.to_string(), commit.to_ascii_lowercase());
        if let Some(found) = self.results.get(&key) {
            return found.clone();
        }
        let found = self.checker.check(tmp, url, commit);
        self.results.insert(key, found.clone());
        found
    }
}

/// Runs the steps. `inherited` stands for variables of lunar's own
/// environment: tests set it instead of changing the test process's
/// environment, and it is cleaned like the real one. Every git command
/// refuses HTTP redirects, for the URL it checks too (which the user's
/// configuration may name: [`Checker::for_url`]); with `limits`, it also
/// stops at the limits.
#[derive(Debug, Clone, Default)]
pub(crate) struct Checker {
    inherited: Vec<(OsString, OsString)>,
    limits: Option<Limits>,
    url: Option<String>,
}

/// Why a check could not run. Each is lunar's own sentence: neither
/// git's words nor what git printed reach it, since both can hold a URL
/// as the user's configuration or `lunar.toml` writes it, with a
/// credential.
const NOT_A_COMMIT: &str = "the locked commit is not a full commit id";
const NOT_A_URL: &str = "the URL is not a repository URL";
const NO_GIT: &str = "git could not be run";
const NO_REPOSITORY: &str = "a temporary repository could not be created";
const UNRESOLVED: &str = "git could not resolve the URL";
const REWRITTEN: &str = "the URL is rewritten by git configuration";
/// Also what a redirect of the URL ends in: the check follows none.
const UNREACHABLE: &str = "the repository could not be reached, or it redirects to another URL, \
                           which the check never follows; if the repository moved, write the URL \
                           it redirects to in lunar.toml";
const NOT_FETCHED: &str = "the main branch could not be fetched";
const NO_ANCESTRY: &str = "the ancestry of the commit could not be read";
pub(crate) const TOO_LARGE: &str = "the repository is larger than the check allows";
pub(crate) const TOO_SLOW: &str = "the remote took longer than the check allows";
pub(crate) const TOO_MUCH_OUTPUT: &str = "git printed more than the check reads";

impl Checker {
    /// A checker whose git commands stop at `limits` and do not follow
    /// HTTP redirects.
    pub(crate) fn limited(limits: Limits, url: &str) -> Self {
        Self {
            limits: Some(limits),
            url: Some(url.to_string()),
            ..Self::default()
        }
    }

    pub(crate) fn check(&self, tmp: &Path, url: &str, commit: &str) -> Provenance {
        match self.for_url(url).steps(tmp, url, commit) {
            Ok(found) => found,
            Err(reason) => Provenance::Unverifiable {
                reason: reason.to_string(),
            },
        }
    }

    /// This checker for a check of `url`: its git commands refuse HTTP
    /// redirects with the key for `url` itself, which wins over a
    /// `http.<url>.followRedirects` of the user's configuration.
    fn for_url(&self, url: &str) -> std::borrow::Cow<'_, Self> {
        if self.url.as_deref() == Some(url) {
            return std::borrow::Cow::Borrowed(self);
        }
        std::borrow::Cow::Owned(Self {
            inherited: self.inherited.clone(),
            limits: self.limits,
            url: Some(url.to_string()),
        })
    }

    fn steps(&self, tmp: &Path, url: &str, commit: &str) -> Result<Provenance, &'static str> {
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(NOT_A_COMMIT);
        }
        let commit = commit.to_ascii_lowercase();
        if url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control) {
            return Err(NOT_A_URL);
        }
        let scratch = Scratch::new(tmp).map_err(|_| NO_REPOSITORY)?;
        let repo = scratch.0.join("repo.git");
        let repo_arg = repo.to_str().ok_or(NO_REPOSITORY)?;
        self.run(
            tmp,
            None,
            &["init", "-q", "--bare", "--template=", "--", repo_arg],
            NO_REPOSITORY,
        )?;
        let repo = repo.as_path();

        // 1. The URL git would use must be the URL itself.
        let resolved = self.run(
            tmp,
            Some(repo),
            &["ls-remote", "--get-url", "--", url],
            UNRESOLVED,
        )?;
        let resolved = String::from_utf8_lossy(&resolved.stdout).trim().to_string();
        if resolved != url {
            // The URL it is rewritten to comes from the user's
            // configuration and may carry a credential: never shown.
            return Err(REWRITTEN);
        }

        // 2. The advertised tip of main.
        let listed = self.run(
            tmp,
            Some(repo),
            &["ls-remote", "--", url, "refs/heads/main"],
            UNREACHABLE,
        )?;
        let tip = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .find_map(|line| {
                let (id, name) = line.split_once('\t')?;
                (name == "refs/heads/main").then(|| id.to_ascii_lowercase())
            });
        let Some(tip) = tip else {
            return Ok(Provenance::NotOnMain);
        };
        if tip == commit {
            return Ok(Provenance::OnMain);
        }

        // 3. The history of main, without trees where the server filters;
        // git itself ignores a filter that the server does not know.
        let refspec = format!("+refs/heads/main:{FETCHED}");
        let fetch = |filter: Option<&str>| {
            let mut args = vec![
                "fetch",
                "-q",
                "--no-tags",
                "--no-auto-gc",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
            ];
            args.extend(filter);
            args.extend(["--", url, &refspec]);
            self.run(tmp, Some(repo), &args, NOT_FETCHED)
        };
        if fetch(Some("--filter=tree:0")).is_err() {
            fetch(None)?;
        }
        // A filtered fetch makes the URL a promisor remote, from which git
        // would fetch any object it misses (the commit, say) on demand.
        let section = format!("remote.{url}");
        let _ = self.run(
            tmp,
            Some(repo),
            &["config", "--remove-section", &section],
            NO_REPOSITORY,
        );

        // 4. Ancestry in the fetched history only.
        let ancestor = self.command(
            tmp,
            Some(repo),
            &["merge-base", "--is-ancestor", &commit, FETCHED],
        );
        let output = self.output(ancestor, Some(repo))?;
        match output.status.code() {
            Some(0) => Ok(Provenance::OnMain),
            Some(1) => Ok(Provenance::NotOnMain),
            // The commit is not in the history of main.
            _ if String::from_utf8_lossy(&output.stderr).contains("Not a valid commit name") => {
                Ok(Provenance::NotOnMain)
            }
            _ => Err(NO_ANCESTRY),
        }
    }

    /// Runs git and returns its output when it succeeds, or `failed`; a
    /// limit that git goes past is its own reason.
    pub(crate) fn run(
        &self,
        tmp: &Path,
        repo: Option<&Path>,
        args: &[&str],
        failed: &'static str,
    ) -> Result<Output, &'static str> {
        let output = self.output(self.command(tmp, repo, args), repo)?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(failed)
        }
    }

    /// [`Checker::run`] that reads at most `cap` bytes of what git prints
    /// on its standard output: past them git is killed with every process
    /// it started, and the run fails with [`TOO_MUCH_OUTPUT`].
    pub(crate) fn run_capped(
        &self,
        tmp: &Path,
        repo: Option<&Path>,
        args: &[&str],
        cap: usize,
        failed: &'static str,
    ) -> Result<Output, &'static str> {
        let output = bounded_output(
            self.command(tmp, repo, args),
            repo,
            self.limits.as_ref(),
            Some(cap),
        )?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(failed)
        }
    }

    /// The output of `command`, which works in `repo`: within the limits,
    /// when the checker has them.
    fn output(&self, mut command: Command, repo: Option<&Path>) -> Result<Output, &'static str> {
        match &self.limits {
            None => command.output().map_err(|_| NO_GIT),
            Some(limits) => limited_output(command, repo, limits),
        }
    }

    /// git in `repo` (or for `init`, without one) with the cleaned
    /// environment.
    fn command(&self, tmp: &Path, repo: Option<&Path>, args: &[&str]) -> Command {
        let repo = repo.map(|repo| repo.to_string_lossy().into_owned());
        let mut full: Vec<&str> = Vec::new();
        if let Some(repo) = &repo {
            full.extend(["-C", repo.as_str()]);
        }
        // A redirect would make git ask another repository than the URL
        // names.
        full.extend(["-c", "http.followRedirects=false"]);
        full.extend_from_slice(args);
        let mut command = git::quiet_command(tmp, &full);
        // What lunar's git sets wins over the caller's environment.
        let own = command
            .get_envs()
            .map(|(name, value)| (name.to_os_string(), value.map(OsStr::to_os_string)))
            .collect::<Vec<_>>();
        command.envs(self.inherited.iter().map(|(k, v)| (k, v)));
        let removed = std::env::vars_os()
            .map(|(name, _)| name)
            .chain(self.inherited.iter().map(|(name, _)| name.clone()))
            .filter(|name| is_removed(name))
            .collect::<Vec<_>>();
        for name in &removed {
            command.env_remove(name);
        }
        for (name, value) in own {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        for name in NO_TRACE2 {
            command.env(name, "0");
        }
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1");
        // `http.<url>.followRedirects` of the user's configuration would
        // win over the plain key: the key for the URL itself wins over it.
        // Given in the environment, which takes a URL with `=` whole, and
        // which git reads like `-c`, over the user's configuration.
        if let Some(url) = &self.url {
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{url}.followRedirects"))
                .env("GIT_CONFIG_VALUE_0", "false");
        }
        command
    }
}

/// Runs `command` (in `repo`, whose size counts) until it ends, or kills it
/// with every process it started when it goes past `limits`.
fn limited_output(
    command: Command,
    repo: Option<&Path>,
    limits: &Limits,
) -> Result<Output, &'static str> {
    bounded_output(command, repo, Some(limits), None)
}

/// Runs `command` (in `repo`, whose size counts) until it ends, or kills it
/// with every process it started when it goes past `limits` or prints more
/// than `cap` bytes on its standard output. Both pipes are read to their
/// end all the while, so the command never waits on a full pipe.
fn bounded_output(
    mut command: Command,
    repo: Option<&Path>,
    limits: Option<&Limits>,
    cap: Option<usize>,
) -> Result<Output, &'static str> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| NO_GIT)?;
    let over = Arc::new(AtomicBool::new(false));
    // What is read past `cap` is dropped; the pipe is still read.
    let drain = |pipe: Option<Box<dyn Read + Send>>, cap: Option<usize>| {
        let over = Arc::clone(&over);
        thread::spawn(move || {
            let mut out = Vec::new();
            let Some(mut pipe) = pipe else {
                return out;
            };
            let mut chunk = [0u8; 64 * 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if over.load(Ordering::Relaxed) {
                            continue;
                        }
                        if cap.is_some_and(|cap| out.len() + n > cap) {
                            over.store(true, Ordering::Relaxed);
                            out = Vec::new();
                        } else {
                            out.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            out
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        cap,
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        None,
    );
    let mut measured: Option<Instant> = None;
    let stop = |child: &mut Child, reason: &'static str| {
        kill::kill_tree(child.id(), None);
        let _ = child.wait();
        Err(reason)
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => return stop(&mut child, NO_GIT),
        }
        if over.load(Ordering::Relaxed) {
            return stop(&mut child, TOO_MUCH_OUTPUT);
        }
        let now = Instant::now();
        if let Some(limits) = limits {
            if now >= limits.deadline {
                return stop(&mut child, TOO_SLOW);
            }
            if let Some(repo) = repo
                && measured.is_none_or(|at| now.duration_since(at) >= MEASURE_EVERY)
            {
                measured = Some(now);
                if tree_size(repo) > limits.bytes {
                    return stop(&mut child, TOO_LARGE);
                }
            }
        }
        thread::sleep(POLL);
    };
    // A command that ended between two measurements is measured once more.
    if let (Some(limits), Some(repo)) = (limits, repo)
        && tree_size(repo) > limits.bytes
    {
        return Err(TOO_LARGE);
    }
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    // A command that printed too much and ended between two looks.
    if over.load(Ordering::Relaxed) {
        return Err(TOO_MUCH_OUTPUT);
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// The bytes of the files below `dir`, links not followed.
pub(crate) fn tree_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

/// Whether git of the check runs without the variable `name` of the
/// caller's environment: every `GIT_*` one (in any case) but [`KEPT_ENV`].
fn is_removed(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    let git = bytes.len() >= 4 && bytes[..4].eq_ignore_ascii_case(b"GIT_");
    git && !KEPT_ENV.iter().any(|kept| name == *kept)
}

/// A new directory below `tmp`, removed when dropped.
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new(tmp: &Path) -> std::io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = tmp.join(format!(
            "provenance-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Scratch {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::progress;

    /// A test directory below the system temporary directory.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lunar-provenance-{name}-{}", std::process::id()));
        let _ = remove_tree(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// git for building fixtures, away from the user's configuration.
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// A bare remote with `main` at `b` whose parent is `a`, and a local
    /// clone with `c` on top of `b`, which the remote does not have.
    struct Fixture {
        dir: PathBuf,
        url: String,
        clone: PathBuf,
        a: String,
        b: String,
        c: String,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = scratch(name);
            let remote = dir.join("remote.git");
            git(&dir, &["init", "-q", "--bare", "remote.git"]);
            let tree = git(&remote, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
            let a = git(&remote, &["commit-tree", &tree, "-m", "a"]);
            let b = git(&remote, &["commit-tree", &tree, "-p", &a, "-m", "b"]);
            git(&remote, &["update-ref", "refs/heads/main", &b]);
            let url = format!("file://{}", remote.display());
            let clone = dir.join("clone");
            git(&dir, &["clone", "-q", &url, "clone"]);
            git(&clone, &["commit", "-q", "--allow-empty", "-m", "c"]);
            let c = git(&clone, &["rev-parse", "HEAD"]);
            Self {
                dir,
                url,
                clone,
                a,
                b,
                c,
            }
        }

        fn tmp(&self) -> PathBuf {
            let tmp = self.dir.join("tmp");
            fs::create_dir_all(&tmp).unwrap();
            tmp
        }

        /// A checker whose git reads `config` as the global configuration.
        fn with_global_config(&self, config: &str) -> Checker {
            let home = self.dir.join("home");
            fs::create_dir_all(&home).unwrap();
            fs::write(home.join(".gitconfig"), config).unwrap();
            Checker {
                limits: None,
                url: None,
                inherited: vec![
                    ("HOME".into(), home.clone().into()),
                    ("XDG_CONFIG_HOME".into(), home.join(".config").into()),
                    ("GIT_CONFIG_GLOBAL".into(), home.join(".gitconfig").into()),
                ],
            }
        }
    }

    fn unverifiable(found: &Provenance) -> bool {
        matches!(found, Provenance::Unverifiable { .. })
    }

    #[test]
    fn a_tip_equal_to_the_commit_is_on_main_without_a_fetch() {
        let fixture = Fixture::new("tip");
        // Without the parent of the tip, the remote cannot send the history
        // of main: any fetch fails.
        let remote = fixture.dir.join("remote.git");
        let a = &fixture.a;
        fs::remove_file(remote.join("objects").join(&a[..2]).join(&a[2..])).unwrap();
        let tmp = fixture.tmp();
        assert_eq!(check(&tmp, &fixture.url, &fixture.b), Provenance::OnMain);
        assert_eq!(
            check(&tmp, &fixture.url, &fixture.b.to_ascii_uppercase()),
            Provenance::OnMain
        );
        assert!(unverifiable(&check(&tmp, &fixture.url, a)));
        // The temporary repositories are gone.
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn an_ancestor_of_main_is_on_main() {
        let fixture = Fixture::new("ancestor");
        let tmp = fixture.tmp();
        assert_eq!(check(&tmp, &fixture.url, &fixture.a), Provenance::OnMain);
        // A plain path works as a URL too.
        let path = fixture.dir.join("remote.git");
        assert_eq!(
            check(&tmp, path.to_str().unwrap(), &fixture.a),
            Provenance::OnMain
        );
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn transport_restrictions_of_the_caller_hold_in_the_check() {
        let fixture = Fixture::new("restricted");
        let tmp = fixture.tmp();
        let https_only = Checker {
            limits: None,
            url: None,
            inherited: vec![("GIT_ALLOW_PROTOCOL".into(), "https".into())],
        };
        let found = https_only.check(&tmp, &fixture.url, &fixture.a);
        assert!(unverifiable(&found), "{found:?}");
        // The file transport only on the user's own request, and the
        // caller's environment says no request is the user's.
        let config = "[protocol \"file\"]\n\tallow = user\n";
        let mut from_user = fixture.with_global_config(config);
        let found = from_user.check(&tmp, &fixture.url, &fixture.a);
        assert_eq!(found, Provenance::OnMain);
        from_user
            .inherited
            .push(("GIT_PROTOCOL_FROM_USER".into(), "0".into()));
        let found = from_user.check(&tmp, &fixture.url, &fixture.a);
        assert!(unverifiable(&found), "{found:?}");
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_commit_only_in_a_local_clone_is_not_on_main() {
        let fixture = Fixture::new("local");
        let tmp = fixture.tmp();
        assert_eq!(check(&tmp, &fixture.url, &fixture.c), Provenance::NotOnMain);
        // A remote without main has nothing on it.
        let empty = fixture.dir.join("empty.git");
        git(&fixture.dir, &["init", "-q", "--bare", "empty.git"]);
        let empty_url = format!("file://{}", empty.display());
        assert_eq!(check(&tmp, &empty_url, &fixture.b), Provenance::NotOnMain);
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn ancestry_forged_in_the_callers_environment_is_ignored() {
        let fixture = Fixture::new("forged");
        let tmp = fixture.tmp();
        let clone_git = fixture.clone.join(".git");
        // The clone's own replacement of `b` gives it `c` as a parent.
        let tree = git(&fixture.clone, &["rev-parse", "HEAD^{tree}"]);
        let forged = git(
            &fixture.clone,
            &[
                "commit-tree",
                &tree,
                "-p",
                &fixture.a,
                "-p",
                &fixture.c,
                "-m",
                "b",
            ],
        );
        git(&fixture.clone, &["replace", &fixture.b, &forged]);
        let grafts = fixture.dir.join("grafts");
        fs::write(
            &grafts,
            format!("{} {} {}\n", fixture.b, fixture.a, fixture.c),
        )
        .unwrap();
        let objects = clone_git.join("objects");
        let clone_url = format!("file://{}", fixture.clone.display());
        let rewrite = format!("'url.{clone_url}.insteadof'='{}'", fixture.url);
        let rewrite_key = format!("url.{clone_url}.insteadOf");
        let forgeries: Vec<Vec<(&str, &OsStr)>> = vec![
            vec![
                ("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects.as_os_str()),
                ("GIT_GRAFT_FILE", grafts.as_os_str()),
            ],
            // The clone, with its replace ref, as the repository.
            vec![("GIT_DIR", clone_git.as_os_str())],
            vec![("GIT_CONFIG_PARAMETERS", OsStr::new(&rewrite))],
            vec![
                ("GIT_CONFIG_COUNT", OsStr::new("1")),
                ("GIT_CONFIG_KEY_0", OsStr::new(&rewrite_key)),
                ("GIT_CONFIG_VALUE_0", OsStr::new(&fixture.url)),
            ],
        ];
        // The grafts and the replace ref do forge the ancestry for git that
        // reads them.
        let mut forging = Command::new("git");
        forging
            .arg("-C")
            .arg(&fixture.clone)
            .args(["merge-base", "--is-ancestor", &fixture.c, &fixture.b])
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        assert!(forging.status().unwrap().success());
        for forgery in forgeries {
            let checker = Checker {
                limits: None,
                url: None,
                inherited: forgery
                    .iter()
                    .map(|(k, v)| (OsString::from(k), v.to_os_string()))
                    .collect(),
            };
            assert_eq!(
                checker.check(&tmp, &fixture.url, &fixture.c),
                Provenance::NotOnMain,
                "{forgery:?}"
            );
        }
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_url_that_git_rewrites_cannot_be_checked() {
        let fixture = Fixture::new("rewrite");
        let tmp = fixture.tmp();
        let clone_url = format!("file://{}", fixture.clone.display());
        let direct = format!("[url \"{clone_url}\"]\n\tinsteadOf = {}\n", fixture.url);
        let found = fixture
            .with_global_config(&direct)
            .check(&tmp, &fixture.url, &fixture.c);
        assert!(unverifiable(&found), "{found:?}");
        // A rewrite only for repositories below the temporary directory.
        let included = fixture.dir.join("rewrite.cfg");
        fs::write(&included, &direct).unwrap();
        let conditional = format!(
            "[includeIf \"gitdir:{}/**\"]\n\tpath = {}\n",
            tmp.display(),
            included.display()
        );
        let checker = fixture.with_global_config(&conditional);
        let found = checker.check(&tmp, &fixture.url, &fixture.c);
        assert!(unverifiable(&found), "{found:?}");
        // The user's global configuration is read: without the rewrite the
        // same checker answers.
        let elsewhere = fixture.dir.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(
            checker.check(&elsewhere, &fixture.url, &fixture.c),
            Provenance::NotOnMain
        );
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_rewritten_url_is_not_shown_in_the_reason() {
        let fixture = Fixture::new("rewrite-secret");
        let tmp = fixture.tmp();
        let config = format!(
            "[url \"https://public-marker-user:public-marker-secret@example.invalid/r.git?token=public-marker-query\"]\n\tinsteadOf = {}\n",
            fixture.url
        );
        let found = fixture
            .with_global_config(&config)
            .check(&tmp, &fixture.url, &fixture.c);
        let Provenance::Unverifiable { reason } = &found else {
            panic!("{found:?}");
        };
        assert!(!reason.contains("public-marker"), "{reason}");
        assert_eq!(reason, REWRITTEN);
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn credentials_in_a_failing_url_are_not_shown_in_the_reason() {
        let fixture = Fixture::new("failing-secret");
        let tmp = fixture.tmp();
        let url = "http://public-marker-user:public-marker-secret@127.0.0.1:9/r.git?token=public-marker-query";
        let found = check(&tmp, url, &fixture.b);
        let Provenance::Unverifiable { reason } = &found else {
            panic!("{found:?}");
        };
        assert!(!reason.contains("public-marker"), "{reason}");
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_url_after_an_apostrophe_is_not_shown_in_the_reason_or_the_progress() {
        let fixture = Fixture::new("apostrophe-secret");
        let tmp = fixture.tmp();
        let url = "http://public-marker-user:public-marker-secret@127.0.0.1:9/reader's-copy?public-marker-query";
        let (found, events) = progress::capture_events(|| check(&tmp, url, &fixture.b));
        let Provenance::Unverifiable { reason } = &found else {
            panic!("{found:?}");
        };
        assert!(!reason.contains("public-marker"), "{reason}");
        assert!(events.is_empty(), "{events:?}");
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_failed_check_shows_neither_the_words_nor_the_output_of_git() {
        let fixture = Fixture::new("quiet");
        let tmp = fixture.tmp();
        // git's own messages name the missing repository and the URL.
        let missing = fixture.dir.join("PUBLIC_MARKER.git");
        for url in [
            "http://127.0.0.1:9/r.git?q=x PUBLIC_MARKER",
            missing.to_str().unwrap(),
        ] {
            let (found, events) = progress::capture_events(|| check(&tmp, url, &fixture.b));
            let Provenance::Unverifiable { reason } = &found else {
                panic!("{found:?}");
            };
            assert_eq!(reason, UNREACHABLE);
            assert!(events.is_empty(), "{events:?}");
        }
        remove_tree(&fixture.dir).unwrap();
    }

    /// Moves the remote of `fixture` to a name that a trace of git would
    /// show, and returns its URL.
    fn marked_url(fixture: &Fixture) -> String {
        let marked = fixture.dir.join("PUBLIC_MARKER.git");
        fs::rename(fixture.dir.join("remote.git"), &marked).unwrap();
        format!("file://{}", marked.display())
    }

    /// Checks `fixture.a`, which takes a fetch, at `url` and asserts that
    /// nothing was written below `traces` and that no event was emitted.
    fn assert_untraced(fixture: &Fixture, checker: &Checker, url: &str, traces: &Path) {
        let tmp = fixture.tmp();
        let (found, events) = progress::capture_events(|| checker.check(&tmp, url, &fixture.a));
        assert_eq!(found, Provenance::OnMain);
        assert!(events.is_empty(), "{events:?}");
        let written = fs::read_dir(traces)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(written.is_empty(), "{written:?}");
    }

    #[test]
    fn trace_variables_of_the_caller_reach_no_git_of_the_check() {
        let fixture = Fixture::new("trace-env");
        let url = marked_url(&fixture);
        let traces = fixture.dir.join("traces");
        fs::create_dir_all(&traces).unwrap();
        let names = [
            "GIT_TRACE",
            "GIT_TRACE2",
            "GIT_TRACE2_EVENT",
            "GIT_TRACE2_PERF",
            "GIT_TRACE_PACKET",
            "GIT_TRACE_CURL",
            "GIT_TRACE_SETUP",
            "GIT_TRACE_PERFORMANCE",
        ];
        let checker = Checker {
            limits: None,
            url: None,
            inherited: names
                .iter()
                .map(|name| (name.into(), traces.join(name).into()))
                .collect(),
        };
        assert_untraced(&fixture, &checker, &url, &traces);
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn trace_targets_of_the_global_configuration_write_nothing() {
        let fixture = Fixture::new("trace-config");
        let url = marked_url(&fixture);
        let traces = fixture.dir.join("traces");
        fs::create_dir_all(&traces).unwrap();
        let config = format!(
            "[trace2]\n\teventTarget = {}\n\tnormalTarget = {}\n\tperfTarget = {}\n",
            traces.join("event").display(),
            traces.join("normal").display(),
            traces.join("perf").display(),
        );
        let checker = fixture.with_global_config(&config);
        assert_untraced(&fixture, &checker, &url, &traces);
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn every_git_variable_but_the_transport_ones_is_removed() {
        for name in [
            "GIT_DIR",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_KEY_0",
            "GIT_DEFAULT_HASH",
            "GIT_TRACE",
            "GIT_TRACE2_EVENT",
            "GIT_TRACE_CURL",
            "GIT_SSL_NO_VERIFY",
            "git_trace",
        ] {
            assert!(is_removed(OsStr::new(name)), "{name}");
        }
        for name in KEPT_ENV.iter().chain(&["HOME", "PATH", "XGIT_TRACE"]) {
            assert!(!is_removed(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn client_certificates_reach_git_and_skipping_verification_does_not() {
        let kept = [
            ("GIT_SSL_CERT", "/nonexistent/client.pem"),
            ("GIT_SSL_KEY", "/nonexistent/client.key"),
            ("GIT_SSL_CERT_PASSWORD_PROTECTED", "true"),
        ];
        let checker = Checker {
            limits: None,
            url: None,
            inherited: kept
                .iter()
                .chain(&[("GIT_SSL_NO_VERIFY", "true")])
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        };
        let tmp = Path::new("/provenance-tmp");
        let command = checker.command(tmp, None, &["ls-remote", "https://example.invalid/r"]);
        let env: BTreeMap<_, _> = command.get_envs().collect();
        for (name, value) in kept {
            assert_eq!(env[OsStr::new(name)], Some(OsStr::new(value)), "{name}");
        }
        assert_eq!(env[OsStr::new("GIT_SSL_NO_VERIFY")], None);
    }

    #[test]
    fn an_unreachable_remote_cannot_be_checked() {
        let fixture = Fixture::new("unreachable");
        let tmp = fixture.tmp();
        let missing = format!("file://{}", fixture.dir.join("missing.git").display());
        assert!(unverifiable(&check(&tmp, &missing, &fixture.b)));
        assert!(unverifiable(&check(&tmp, &fixture.url, "b")));
        assert!(unverifiable(&check(&tmp, &fixture.url, &"g".repeat(40))));
        assert!(unverifiable(&check(
            &tmp,
            "--upload-pack=touch",
            &fixture.b
        )));
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn each_url_and_commit_is_checked_once() {
        let fixture = Fixture::new("memo");
        let tmp = fixture.tmp();
        let mut memo = ProvenanceMemo::default();
        assert_eq!(
            memo.check(&tmp, &fixture.url, &fixture.a),
            Provenance::OnMain
        );
        remove_tree(&fixture.dir.join("remote.git")).unwrap();
        assert_eq!(
            memo.check(&tmp, &fixture.url, &fixture.a),
            Provenance::OnMain
        );
        assert!(unverifiable(&memo.check(&tmp, &fixture.url, &fixture.b)));
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_limited_check_refuses_redirects_whatever_the_configuration_says() {
        let fixture = Fixture::new("redirects");
        let tmp = fixture.tmp();
        let url = "https://git.example/one/repo";
        // The user's configuration follows redirects for this URL.
        let config = format!("[http \"{url}\"]\n\tfollowRedirects = true\n");
        let mut checker = fixture.with_global_config(&config);
        let asked = |checker: &Checker| {
            let output = checker
                .run(
                    &tmp,
                    None,
                    &["config", "--get-urlmatch", "http.followRedirects", url],
                    NO_GIT,
                )
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        assert_eq!(asked(&checker), "true");
        checker.limits = Some(Limits {
            bytes: u64::MAX,
            deadline: Instant::now() + Duration::from_secs(60),
        });
        checker.url = Some(url.to_string());
        assert_eq!(asked(&checker), "false");
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn every_check_refuses_redirects_whatever_the_configuration_says() {
        let fixture = Fixture::new("redirects-default");
        let tmp = fixture.tmp();
        let url = "https://git.example/one/repo";
        // The user's configuration follows redirects, for this URL too.
        let config = format!(
            "[http]\n\tfollowRedirects = true\n[http \"{url}\"]\n\tfollowRedirects = true\n"
        );
        let checker = fixture.with_global_config(&config);
        let asked = |checker: &Checker| {
            let output = checker
                .run(
                    &tmp,
                    None,
                    &["config", "--get-urlmatch", "http.followRedirects", url],
                    NO_GIT,
                )
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        // Without limits, the checker of a check of that URL (what
        // `vendor lock` and `trust add --features` use) refuses them.
        assert!(checker.limits.is_none());
        assert_eq!(asked(&checker.for_url(url)), "false");
        // So does it for any other URL, through the plain key.
        let other = "https://git.example/two/repo";
        let output = checker
            .run(
                &tmp,
                None,
                &["config", "--get-urlmatch", "http.followRedirects", other],
                NO_GIT,
            )
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "false");
        remove_tree(&fixture.dir).unwrap();
    }

    /// A server on 127.0.0.1 that answers every request with what
    /// `respond` makes of its path, and counts the requests.
    fn serve(
        respond: impl Fn(&str) -> String + Send + 'static,
    ) -> (u16, std::sync::Arc<AtomicUsize>) {
        use std::io::Write as _;
        use std::sync::Arc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&count);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let text = String::from_utf8_lossy(&request);
                let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
                let _ = stream.write_all(respond(&path).as_bytes());
            }
        });
        (port, count)
    }

    /// `check` itself refuses a redirect for the URL it checks, though the
    /// user's configuration follows redirects for that URL: the server it
    /// redirects to is never asked. Without the key for the URL, git would
    /// follow it.
    #[test]
    fn a_check_never_follows_a_redirect_of_the_url_it_checks() {
        let fixture = Fixture::new("redirect-served");
        let tmp = fixture.tmp();
        let (target, hits) = serve(|_| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });
        let (origin, asked) = serve(move |path| {
            format!(
                "HTTP/1.1 301 Moved Permanently\r\nLocation: http://127.0.0.1:{target}{path}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let url = format!("http://127.0.0.1:{origin}/one/repo");
        let config = format!(
            "[http]\n\tfollowRedirects = true\n[http \"{url}\"]\n\tfollowRedirects = true\n"
        );
        let mut checker = fixture.with_global_config(&config);
        // The servers are on this machine: no proxy.
        for name in ["no_proxy", "NO_PROXY"] {
            checker.inherited.push((name.into(), "*".into()));
        }
        assert_eq!(
            checker.check(&tmp, &url, &fixture.b),
            Provenance::Unverifiable {
                reason: UNREACHABLE.to_string()
            }
        );
        assert!(asked.load(Ordering::SeqCst) > 0);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        // The fixture redirects indeed: without the key, git follows.
        let failed = checker
            .run(&tmp, None, &["ls-remote", "--", &url], UNREACHABLE)
            .unwrap_err();
        assert_eq!(failed, UNREACHABLE);
        assert!(hits.load(Ordering::SeqCst) > 0);
        remove_tree(&fixture.dir).unwrap();
    }

    #[test]
    fn a_limited_command_is_stopped_at_its_deadline() {
        let started = Instant::now();
        let limits = Limits {
            bytes: u64::MAX,
            deadline: started + Duration::from_millis(200),
        };
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        assert_eq!(limited_output(command, None, &limits).err(), Some(TOO_SLOW));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_command_that_prints_more_than_its_cap_is_stopped() {
        let started = Instant::now();
        // It would print forever; it is killed once the cap is passed.
        let mut command = Command::new("sh");
        command.args(["-c", "yes"]);
        assert_eq!(
            bounded_output(command, None, None, Some(1000)).err(),
            Some(TOO_MUCH_OUTPUT)
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        // One that ends before it is looked at is refused all the same.
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 5000 /dev/zero"]);
        assert_eq!(
            bounded_output(command, None, None, Some(1000)).err(),
            Some(TOO_MUCH_OUTPUT)
        );
        // Up to the cap, the output is whole.
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 1000 /dev/zero; echo x >&2"]);
        let output = bounded_output(command, None, None, Some(1000)).unwrap();
        assert_eq!(output.stdout.len(), 1000);
        assert_eq!(output.stderr, b"x\n");
    }

    #[test]
    fn a_limited_command_is_stopped_when_its_repository_grows_too_large() {
        let dir = scratch("too-large");
        let limits = Limits {
            bytes: 1000,
            deadline: Instant::now() + Duration::from_secs(60),
        };
        // A command that ends between two measurements is measured at its
        // end.
        let mut command = Command::new("sh");
        command
            .args(["-c", "head -c 5000 /dev/zero > big"])
            .current_dir(&dir);
        assert_eq!(
            limited_output(command, Some(&dir), &limits).err(),
            Some(TOO_LARGE)
        );
        remove_tree(&dir).unwrap();
    }
}
