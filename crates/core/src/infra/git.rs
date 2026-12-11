// SPDX-License-Identifier: Apache-2.0
use std::cell::Cell;
use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow};

use crate::infra::progress::{Step, WholeLines};

pub fn run(tmpdir: &Path, args: &[&str]) -> Result<String> {
    run_env(tmpdir, &[], args)
}

/// [`run`] with extra environment variables (such as `GIT_INDEX_FILE`).
pub fn run_env(tmpdir: &Path, env: &[(&str, &Path)], args: &[&str]) -> Result<String> {
    let stdout = output_env(tmpdir, env, args)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

fn git(
    tmpdir: &Path,
    env: &[(&str, &Path)],
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Command {
    let command = unreported(tmpdir, env, args);
    crate::infra::progress::command(&redacted_words(&command));
    command
}

/// [`git`] without the event that shows the command.
fn unreported(
    tmpdir: &Path,
    env: &[(&str, &Path)],
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Command {
    let mut command = Command::new("git");
    command.args(args);
    if is_isolated() {
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_TEMPLATE_DIR");
        remove_repository_env(&mut command);
    }
    command
        .envs(env.iter().copied())
        .env("TMPDIR", tmpdir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    command
}

fn output_env(tmpdir: &Path, env: &[(&str, &Path)], args: &[&str]) -> Result<Vec<u8>> {
    checked_output(git(tmpdir, env, args), args)
}

fn checked_output(mut command: Command, args: &[&str]) -> Result<Vec<u8>> {
    let output = command.output().context("cannot run git")?;
    if !output.status.success() {
        return Err(failure(args, output.status, &output.stderr));
    }
    Ok(output.stdout)
}

pub(crate) fn failure(
    args: &[&str],
    status: std::process::ExitStatus,
    stderr: &[u8],
) -> anyhow::Error {
    let summary: Vec<String> = args
        .iter()
        .filter(|arg| !arg.starts_with('/'))
        .take(3)
        .map(|arg| redact_url_argument(arg))
        .collect();
    anyhow!(
        "git {} failed ({status}): {}",
        summary.join(" "),
        redact_urls(String::from_utf8_lossy(stderr).trim())
    )
}

/// `text` with the user information (`user:password@`) and the query and
/// fragment of every URL in it (`scheme://...`) replaced by `***`: a URL
/// that git prints, or one that a rewrite rule of the user's configuration
/// gives, may carry a credential, which must not reach a terminal or a log.
/// It errs on the side of hiding too much: a URL in quotes runs to the last
/// such quote of its line (a path may hold an apostrophe), any other to the
/// next blank, and everything before the last `@` that comes before the
/// query is taken as user information.
pub(crate) fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let scheme_start = head[..at]
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .len();
        let line_end = tail.find(['\n', '\r']).unwrap_or(tail.len());
        let line = &tail[..line_end];
        let quote = head[..scheme_start]
            .chars()
            .next_back()
            .filter(|c| matches!(c, '\'' | '"'));
        let end = match quote.and_then(|q| line.rfind(q)) {
            Some(end) => end,
            None => line
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`'))
                .unwrap_or(line.len()),
        };
        let (url, after) = tail.split_at(end);
        let query = url.find(['?', '#']).unwrap_or(url.len());
        let (before_query, query) = url.split_at(query);
        match before_query.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&before_query[at..]);
            }
            None => out.push_str(before_query),
        }
        if let Some(mark) = query.chars().next() {
            out.push(mark);
            out.push_str("***");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `arg`, one word of a command line, with the user information, query
/// and fragment of a URL in it replaced by `***`. The word is taken as a
/// whole, never scanned as text, and recognized from its beginning:
///
/// - `scheme://...`, with a scheme of a letter and then letters, digits,
///   `+`, `-` or `.`: everything after `://` is the URL, a blank included,
///   and everything before its last `@` ahead of `?` or `#` is the user;
/// - an scp-like address (`user@host:path`): everything before the last
///   `@` ahead of the first `:`, which has no `/` before it, is the user,
///   when the path has no `@`, `?`, `#` or `://` (a URL nested in it);
/// - any other word with `@` or `://` in it is ambiguous and becomes
///   `***` as a whole.
pub(crate) fn redact_url_argument(arg: &str) -> String {
    let scheme = arg
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .unwrap_or(arg.len());
    let lettered = arg.starts_with(|c: char| c.is_ascii_alphabetic());
    if lettered && arg[scheme..].starts_with("://") {
        let (head, url) = arg.split_at(scheme + 3);
        let (before_query, query) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
        let mut out = head.to_string();
        match before_query.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&before_query[at..]);
            }
            None => out.push_str(before_query),
        }
        if let Some(mark) = query.chars().next() {
            out.push(mark);
            out.push_str("***");
        }
        return out;
    }
    if let Some(colon) = arg.find(':') {
        let (address, path) = arg.split_at(colon);
        if !address.contains('/')
            && !path.contains(['@', '?', '#'])
            && !path.contains("://")
            && let Some(at) = address.rfind('@')
        {
            return format!("***{}", &arg[at..]);
        }
    }
    if arg.contains('@') || arg.contains("://") {
        return "***".to_string();
    }
    arg.to_string()
}

/// The words of a git command, each with [`redact_url_argument`], as `-v`
/// shows them.
fn redacted_words(command: &Command) -> Vec<String> {
    crate::infra::exec::command_words(command)
        .iter()
        .map(|word| redact_url_argument(word))
        .collect()
}

/// [`run`] for a git command given `--progress` (fetch, clone): each line of git's own
/// progress (`Receiving objects:  45% (1234/2742), 12.00 MiB | 3.00 MiB/s`) becomes the
/// message of `step`. A failure reports the last lines of what git wrote.
pub fn run_progress(tmpdir: &Path, args: &[&str], step: &Step) -> Result<String> {
    let mut child = git(tmpdir, &[], args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out)
    });
    let stderr = child.stderr.take().expect("piped stderr");
    let tail = relay_stderr(stderr, step)?;
    let status = child.wait().context("cannot wait for git")?;
    let out = reader
        .join()
        .map_err(|_| anyhow!("git's output reader panicked"))?
        .context("cannot read git's output")?;
    if !status.success() {
        return Err(failure(args, status, tail.join("\n").as_bytes()));
    }
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Reads what git writes to `stderr` to its end: each line becomes the
/// message of `step`. Returns the last lines, for the error of a failure.
/// Each line is redacted ([`redact_urls`]) once, whole: a URL is never
/// split between two pieces that are redacted apart.
fn relay_stderr(mut stderr: impl Read, step: &Step) -> Result<Vec<String>> {
    let mut splitter = WholeLines::default();
    let mut tail: Vec<String> = Vec::new();
    let mut keep = |line: &str| {
        let line = redact_urls(line.trim());
        if !line.is_empty() {
            step.message(&line);
            match tail.last_mut() {
                Some(last) if same_counter(last, &line) => *last = line,
                _ => tail.push(line),
            }
            if tail.len() > 20 {
                tail.remove(0);
            }
        }
    };
    let mut chunk = [0u8; 4096];
    loop {
        let n = stderr
            .read(&mut chunk)
            .context("cannot read git's output")?;
        if n == 0 {
            break;
        }
        splitter.push(&chunk[..n], &mut keep);
    }
    splitter.finish(&mut keep);
    Ok(tail)
}

/// Whether two progress lines of git count the same thing (`Receiving objects:`), so that
/// only the last of them is kept.
fn same_counter(a: &str, b: &str) -> bool {
    match (a.split_once(':'), b.split_once(':')) {
        (Some((x, _)), Some((y, _))) => x == y && a.contains('%'),
        _ => false,
    }
}

pub fn run_in(tmpdir: &Path, dir: &Path, args: &[&str]) -> Result<String> {
    let dir = dir.to_string_lossy();
    let mut full = vec!["-C", dir.as_ref()];
    full.extend_from_slice(args);
    run(tmpdir, &full)
}

/// [`run_in`] with stdout as git wrote it: bytes, neither decoded nor
/// trimmed (`ls-tree -z` names, say).
pub fn run_in_bytes(tmpdir: &Path, dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let dir = dir.to_string_lossy();
    let mut full = vec!["-C", dir.as_ref()];
    full.extend_from_slice(args);
    output_env(tmpdir, &[], &full)
}

thread_local! {
    static ISOLATED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn is_isolated() -> bool {
    ISOLATED.get()
}

pub(crate) fn isolated<T>(operation: impl FnOnce() -> T) -> T {
    struct Reset(bool);

    impl Drop for Reset {
        fn drop(&mut self) {
            ISOLATED.set(self.0);
        }
    }

    let _reset = Reset(ISOLATED.replace(true));
    operation()
}

fn remove_repository_env(command: &mut Command) {
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SHALLOW_FILE",
        "GIT_CONFIG",
        "GIT_QUARANTINE_PATH",
        "GIT_GRAFT_FILE",
        "GIT_REPLACE_REF_BASE",
    ] {
        command.env_remove(name);
    }
}

pub(crate) fn command(tmpdir: &Path, args: &[&str]) -> Command {
    git(tmpdir, &[], args)
}

/// [`command`] that reports nothing: no event shows its words, which may
/// hold a URL as the user wrote it.
pub(crate) fn quiet_command(tmpdir: &Path, args: &[&str]) -> Command {
    unreported(tmpdir, &[], args)
}

/// Reads from an explicit repository without letting Git substitute objects.
pub(crate) fn locked_command(tmpdir: &Path, repo: &Path, args: &[&str]) -> Command {
    let full = [OsStr::new("-C"), repo.as_os_str()]
        .into_iter()
        .chain(args.iter().map(OsStr::new));
    let mut command = git(tmpdir, &[], full);
    remove_repository_env(&mut command);
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

pub(crate) fn locked_output(tmpdir: &Path, repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked_output(locked_command(tmpdir, repo, args), args)
}

/// [`locked_command`] for a local clone that must be the repository at
/// `repo` itself: git never looks for one above it
/// (`GIT_CEILING_DIRECTORIES` is its parent), so a directory without its
/// own `.git` is an error rather than a path into an enclosing working
/// tree. For a clone, this is a second line of defence: with the
/// repository variables removed, git already finds its own `.git` first.
/// For a directory that may be no clone at all (`vendor::locked_kind`),
/// it is the only one.
pub(crate) fn clone_command(tmpdir: &Path, repo: &Path, args: &[&str]) -> Command {
    let resolved = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut command = locked_command(tmpdir, repo, args);
    if let Some(parent) = resolved.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command
}

/// The output of [`clone_command`].
pub(crate) fn clone_output(tmpdir: &Path, repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked_output(clone_command(tmpdir, repo, args), args)
}

/// The output of `command`, whose arguments are `args` (for the error,
/// which says what git printed without credentials).
pub(crate) fn output_of(command: Command, args: &[&str]) -> Result<Vec<u8>> {
    checked_output(command, args)
}

pub(crate) fn has_locked_commit(tmpdir: &Path, repo: &Path, commit: &str) -> bool {
    locked_output(
        tmpdir,
        repo,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("{commit}^{{commit}}"),
        ],
    )
    .is_ok_and(|found| String::from_utf8_lossy(&found).trim() == commit)
}

/// Lists the raw file entries of a locked commit from the repository root.
pub(crate) fn locked_tree(tmpdir: &Path, repo: &Path, commit: &str) -> Result<Vec<u8>> {
    locked_output(
        tmpdir,
        repo,
        &["ls-tree", "-r", "-z", "--full-tree", commit, "--"],
    )
}

/// Decodes the mode and path bytes of each raw tree entry from [`locked_tree`].
pub(crate) fn tree_entries(listing: &[u8]) -> impl Iterator<Item = Result<(&[u8], &[u8])>> {
    listing
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| {
            let tab = record
                .iter()
                .position(|&byte| byte == b'\t')
                .context("unexpected git ls-tree record")?;
            let mode = record[..tab]
                .split(|&byte| byte == b' ')
                .next()
                .context("git ls-tree entry has no mode")?;
            Ok((mode, &record[tab + 1..]))
        })
}

pub(crate) fn interactive_commit(tmpdir: &Path, dir: &Path, args: &[&str]) -> Result<()> {
    let dir = dir.to_string_lossy();
    let mut full = vec!["-C", &dir, "commit"];
    full.extend_from_slice(args);
    let mut command = Command::new("git");
    command.args(&full);
    crate::infra::progress::command(&redacted_words(&command));
    remove_repository_env(&mut command);
    let status = command
        .env("TMPDIR", tmpdir)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::inherit())
        .stdout(std::io::stderr())
        .stderr(Stdio::inherit())
        .status()
        .context("cannot run git commit")?;
    if !status.success() {
        return Err(anyhow!("git commit failed ({status})"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::progress::{self, Verb};
    use std::collections::BTreeMap;

    #[test]
    fn urls_lose_their_user_information_and_query() {
        assert_eq!(
            redact_urls(
                "fatal: unable to access 'https://user:secret@example.com/r.git?token=t/': no"
            ),
            "fatal: unable to access 'https://***@example.com/r.git?***': no"
        );
        assert_eq!(
            redact_urls("from http://example.com/a and ssh://git@example.com:22/b"),
            "from http://example.com/a and ssh://***@example.com:22/b"
        );
        assert_eq!(redact_urls("no url here"), "no url here");
    }

    #[test]
    fn an_apostrophe_does_not_end_a_url_for_redaction() {
        for text in [
            "https://example.invalid/reader's-copy?PUBLIC_MARKER",
            "fatal: unable to access 'https://example.invalid/reader's-copy?PUBLIC_MARKER': no",
            "https://example.invalid/a#PUBLIC_MARKER",
            "https://us'er:PUBLIC_MARKER@example.invalid/r.git",
            "'https://user:PUBLIC_MARKER@example.invalid/r.git'",
            "\"https://example.invalid/r.git?a=PUBLIC_MARKER b\"",
            "'https://example.invalid/r.git?a=x PUBLIC_MARKER': no",
            "HTTPS://user:PUBLIC_MARKER@example.invalid",
            "éhttps://user:PUBLIC_MARKER@example.invalid",
        ] {
            let redacted = redact_urls(text);
            assert!(!redacted.contains("PUBLIC_MARKER"), "{text} -> {redacted}");
        }
        assert_eq!(
            redact_urls("from 'https://example.invalid/r.git': no"),
            "from 'https://example.invalid/r.git': no"
        );
    }

    #[test]
    fn a_url_is_redacted_in_the_progress_of_git() {
        let dir = std::env::temp_dir().join(format!("lunar-git-redact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("clone");
        let url = "http://public-marker-user:public-marker-secret@127.0.0.1:9/reader's-copy?public-marker-query";
        let (result, events) = progress::capture_events(|| {
            progress::step(Verb::Fetching, "remote", |step| {
                run_progress(
                    &dir,
                    &["clone", "--progress", url, target.to_str().unwrap()],
                    step,
                )
            })
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(!err.contains("public-marker"), "{err}");
        assert!(events.iter().any(|e| e.contains("Command")), "{events:?}");
        assert!(
            events.iter().any(|e| e.contains("StepMessage")),
            "{events:?}"
        );
        for event in &events {
            assert!(!event.contains("public-marker"), "{event}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_url_argument_is_redacted_as_a_whole() {
        let dir = std::env::temp_dir().join(format!("lunar-git-argument-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("clone");
        for url in [
            "http://127.0.0.1:9/r.git?q=x PUBLIC_MARKER",
            "http://127.0.0.1:9/r.git#x PUBLIC_MARKER",
            "http://us er:PUBLIC_MARKER@127.0.0.1:9/r.git",
        ] {
            let (result, events) = progress::capture_events(|| {
                progress::step(Verb::Fetching, "remote", |step| {
                    run_progress(
                        &dir,
                        &["clone", "--progress", url, target.to_str().unwrap()],
                        step,
                    )
                })
            });
            let err = format!("{:#}", result.unwrap_err());
            assert!(!err.contains("PUBLIC_MARKER"), "{err}");
            assert!(events.iter().any(|e| e.contains("Command")), "{events:?}");
            for event in &events {
                assert!(!event.contains("PUBLIC_MARKER"), "{event}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            redact_url_argument("https://user:secret@example.invalid/r.git?q=x y#z"),
            "https://***@example.invalid/r.git?***"
        );
        assert_eq!(
            redact_url_argument("PUBLIC_MARKER@example.invalid:org/r.git"),
            "***@example.invalid:org/r.git"
        );
        for plain in ["refs/heads/main:refs/x", "--no-tags", "/a/b c"] {
            assert_eq!(redact_url_argument(plain), plain);
        }
    }

    #[test]
    fn an_argument_that_is_neither_url_form_is_hidden_whole() {
        for (arg, shown) in [
            ("PUBLIC_MARKER@example.invalid:dir/a://b", "***"),
            ("a://PUBLIC_MARKER@h", "a://***@h"),
            ("git+ssh://PUBLIC_MARKER@h/r", "git+ssh://***@h/r"),
            ("x/PUBLIC_MARKER@h:p", "***"),
            ("h:PUBLIC_MARKER@x", "***"),
            ("1a://PUBLIC_MARKER@h", "***"),
            ("-a://PUBLIC_MARKER@h", "***"),
            (" a://PUBLIC_MARKER@h", "***"),
            ("x y://PUBLIC_MARKER@h", "***"),
            ("://PUBLIC_MARKER@h", "***"),
            ("--upload-pack=a://PUBLIC_MARKER@h", "***"),
            ("dir/a://PUBLIC_MARKER", "***"),
            ("PUBLIC_MARKER@h", "***"),
            ("t@example.invalid", "***"),
        ] {
            assert_eq!(redact_url_argument(arg), shown, "{arg}");
        }
        // Both users of the redactor: the words of a Command event and the
        // summary of a failure.
        let args = ["clone", "--progress", "PUBLIC_MARKER@h:a://b"];
        let mut command = Command::new("git");
        command.args(args);
        let words = redacted_words(&command);
        assert!(!words.join(" ").contains("PUBLIC_MARKER"), "{words:?}");
        let status = std::os::unix::process::ExitStatusExt::from_raw(256);
        let err = failure(&args, status, b"").to_string();
        assert!(!err.contains("PUBLIC_MARKER"), "{err}");
        assert!(err.starts_with("git clone --progress *** failed"), "{err}");
    }

    #[test]
    fn a_url_nested_in_a_path_shows_no_user_or_query_of_either() {
        for (arg, shown) in [
            (
                "git@mirror.invalid:cache/https://upstream.invalid/r?sig=PUBLIC_MARKER",
                "***",
            ),
            (
                "git@mirror.invalid:cache/https://PUBLIC_MARKER@upstream.invalid/r",
                "***",
            ),
            (
                "git@mirror.invalid:cache/PUBLIC_MARKER@upstream.invalid:r",
                "***",
            ),
            ("git@mirror.invalid:cache/https://upstream.invalid/r", "***"),
            ("git@mirror.invalid:r?PUBLIC_MARKER", "***"),
            ("git@mirror.invalid:r#PUBLIC_MARKER", "***"),
            (
                "PUBLIC_MARKER@mirror.invalid:org/r.git",
                "***@mirror.invalid:org/r.git",
            ),
            (
                "https://h/c/ssh://PUBLIC_MARKER@h2/r?sig=PUBLIC_MARKER",
                "https://***@h2/r?***",
            ),
            (
                "https://PUBLIC_MARKER@h/c/ssh://PUBLIC_MARKER@h2/r",
                "https://***@h2/r",
            ),
            (
                "https://h/c/ssh://u@h2/r#PUBLIC_MARKER",
                "https://***@h2/r#***",
            ),
            ("https://h/c?x=ssh://PUBLIC_MARKER@h2/r", "https://h/c?***"),
            (
                "https://h/c/PUBLIC_MARKER@h2:r?sig=PUBLIC_MARKER",
                "https://***@h2:r?***",
            ),
        ] {
            assert_eq!(redact_url_argument(arg), shown, "{arg}");
        }
        // Both users of the redactor: the words of a Command event and the
        // summary of a failure.
        let args = [
            "clone",
            "--progress",
            "git@mirror.invalid:cache/https://upstream.invalid/r?sig=PUBLIC_MARKER",
        ];
        let mut command = Command::new("git");
        command.args(args);
        let words = redacted_words(&command);
        assert_eq!(words[1..], ["clone", "--progress", "***"], "{words:?}");
        let status = std::os::unix::process::ExitStatusExt::from_raw(256);
        let err = failure(&args, status, b"").to_string();
        assert!(err.starts_with("git clone --progress *** failed"), "{err}");
    }

    #[test]
    fn a_long_stderr_line_is_redacted_as_a_whole() {
        // The query crosses 64 KiB from the start of the line.
        let mut line = "x".repeat(progress::LINE_PIECE - 40);
        line.push_str(" fatal: 'https://example.invalid/r.git?q=");
        line.push_str(&"a".repeat(100));
        line.push_str("PUBLIC_MARKER': no\nnext line\n");
        let (tail, events) = progress::capture_events(|| {
            progress::step(Verb::Fetching, "remote", |step| {
                relay_stderr(line.as_bytes(), step)
            })
        });
        let tail = tail.unwrap();
        assert!(
            tail.iter().all(|t| !t.contains("PUBLIC_MARKER")),
            "{tail:?}"
        );
        assert_eq!(
            tail,
            [progress::LINE_TOO_LONG.to_string(), "next line".to_string()]
        );
        assert!(
            events.iter().any(|e| e.contains("StepMessage")),
            "{events:?}"
        );
        for event in &events {
            assert!(!event.contains("PUBLIC_MARKER"), "{event}");
        }
    }

    #[test]
    fn locked_reads_discard_inherited_repository_settings() {
        let tmp = Path::new("/locked-git-tmp");
        let command = locked_command(tmp, Path::new("/repo"), &["ls-tree"]);
        let env: BTreeMap<_, _> = command.get_envs().collect();
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_NAMESPACE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_SHALLOW_FILE",
            "GIT_CONFIG",
            "GIT_QUARANTINE_PATH",
            "GIT_GRAFT_FILE",
            "GIT_REPLACE_REF_BASE",
        ] {
            assert_eq!(env.get(OsStr::new(name)), Some(&None), "{name}");
        }
        for (name, value) in [
            ("GIT_NO_REPLACE_OBJECTS", OsStr::new("1")),
            ("TMPDIR", tmp.as_os_str()),
            ("GIT_TERMINAL_PROMPT", OsStr::new("0")),
            ("LC_ALL", OsStr::new("C")),
        ] {
            assert_eq!(env.get(OsStr::new(name)), Some(&Some(value)), "{name}");
        }
    }

    #[test]
    fn a_progress_counter_keeps_only_its_last_line() {
        assert!(same_counter(
            "Receiving objects:  45% (1/2)",
            "Receiving objects: 100% (2/2), done."
        ));
        assert!(!same_counter(
            "Receiving objects: 100% (2/2), done.",
            "Resolving deltas:   0% (0/1)"
        ));
        assert!(!same_counter("fatal: one", "fatal: two"));
    }

    #[test]
    fn a_failed_fetch_with_progress_says_what_git_said() {
        let dir = std::env::temp_dir().join(format!("lunar-git-progress-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing");
        let target = dir.join("clone");
        let (result, lines) = progress::capture(|| {
            progress::step(Verb::Fetching, "missing", |step| {
                run_progress(
                    &dir,
                    &[
                        "clone",
                        "--progress",
                        missing.to_str().unwrap(),
                        target.to_str().unwrap(),
                    ],
                    step,
                )
            })
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.starts_with("git clone --progress failed"), "{err}");
        assert!(err.contains("does not exist"), "{err}");
        assert_eq!(lines, ["    Fetching missing"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
