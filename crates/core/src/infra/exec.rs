// SPDX-License-Identifier: Apache-2.0
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};

use crate::infra::error::{ErrorDetails, ErrorExt, location};
use crate::infra::progress::{self, LineSplitter};

#[derive(Debug, Clone, Copy, Default)]
pub struct Stream<'a> {
    pub log: Option<&'a Path>,
    /// Pass each line of the output to the progress reporter, which shows
    /// the last ones on a terminal (all of them with `-vv`).
    pub tee: bool,
    pub capture: bool,
}

#[derive(Debug, Clone)]
pub struct Executed {
    pub exit_code: Option<i32>,
    pub seconds: f64,
    pub stdout: String,
}

impl Executed {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

struct Sink {
    log: Option<File>,
    tee: bool,
    capture: Option<Vec<u8>>,
    /// The unfinished lines of stdout and stderr.
    lines: [LineSplitter; 2],
}

impl Sink {
    fn write(&mut self, chunk: &[u8], is_stdout: bool) {
        if let Some(log) = &mut self.log {
            let _ = log.write_all(chunk);
        }
        if self.tee {
            self.lines[usize::from(is_stdout)].push(chunk, progress::output);
        }
        if is_stdout && let Some(capture) = &mut self.capture {
            capture.extend_from_slice(chunk);
        }
    }

    fn finish(&mut self) {
        for lines in &mut self.lines {
            lines.finish(progress::output);
        }
    }
}

pub fn run(mut command: Command, stream: Stream) -> Result<Executed> {
    let log = match stream.log {
        Some(path) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            Some(
                File::create(path)
                    .with_context(|| format!("cannot create log {}", path.display()))?,
            )
        }
        None => None,
    };
    let sink = Mutex::new(Sink {
        log,
        tee: stream.tee,
        capture: stream.capture.then(Vec::new),
        lines: Default::default(),
    });
    progress::command(&command_words(&command));
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {}", command.get_program().to_string_lossy()))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    thread::scope(|scope| {
        scope.spawn(|| pump(stdout, true, &sink));
        scope.spawn(|| pump(stderr, false, &sink));
    });
    let status = child.wait().with_context(|| {
        format!(
            "cannot wait for {}",
            command.get_program().to_string_lossy()
        )
    })?;
    let mut sink = sink.into_inner().unwrap_or_else(|e| e.into_inner());
    sink.finish();
    let captured = sink.capture.unwrap_or_default();
    Ok(Executed {
        exit_code: status.code(),
        seconds: started.elapsed().as_secs_f64(),
        stdout: String::from_utf8_lossy(&captured).into_owned(),
    })
}

/// The program and the arguments of `command`, as `-v` shows them.
pub fn command_words(command: &Command) -> Vec<String> {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|word| word.to_string_lossy().into_owned())
        .collect()
}

fn pump(mut reader: impl Read, is_stdout: bool, sink: &Mutex<Sink>) {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => sink
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write(&buffer[..n], is_stdout),
        }
    }
}

/// What the log of a failed command shows: the first line that reports an
/// error with the lines around it, and the last lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogExcerpt {
    /// The 1-based number of the first error line and the lines around it.
    pub first_error: Option<(usize, Vec<String>)>,
    first_error_text: Option<String>,
    /// The number of the first line of `tail` (1 when the log is empty).
    pub tail_start: usize,
    pub tail: Vec<String>,
    /// Why the log could not be read, when it could not.
    pub unreadable: Option<String>,
}

impl Default for LogExcerpt {
    fn default() -> Self {
        Self {
            first_error: None,
            first_error_text: None,
            tail_start: 1,
            tail: Vec::new(),
            unreadable: None,
        }
    }
}

impl LogExcerpt {
    pub fn first_error_line(&self) -> Option<&str> {
        self.first_error_text.as_deref()
    }

    pub fn make_fallback_line(&self) -> Option<&str> {
        self.first_error_line().filter(|line| !is_error_line(line))
    }
}

/// Lines shown before and after the first error line, and at the end.
const BEFORE: usize = 3;
const AFTER: usize = 6;
const TAIL: usize = 15;
/// The bytes of one log line that are shown; the rest is cut.
const MAX_LINE: usize = 512;
/// The bytes of one log line that are read to tell whether it reports an
/// error; the rest is skipped.
const SCAN_LINE: usize = 64 * 1024;

/// Whether a log line reports an error: a compiler, linker or rustc
/// diagnostic (`error:`, `error[E…]:`, `fatal error:` with or without a
/// place), `Error:` (podman, buildah, Go and Python tools), modpost's
/// `ERROR:` and `FATAL:` (older kernels), a make error that stops make itself (`make: *** No rule to make
/// target …`, `Makefile:3: *** missing separator.  Stop.`) or a shell
/// `command not found`.
fn is_error_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("error:")
        || line.starts_with("error[")
        || line.starts_with("fatal error:")
        || line.starts_with("Error:")
        || line.contains(": error:")
        || line.contains(": fatal error:")
        || line.contains("ERROR: ")
        || line.starts_with("FATAL: ")
        || line.contains("command not found")
        || is_make_error(line)
}

/// A make diagnostic of its own (`<make>: *** <text>` or `<file>:<line>:
/// *** <text>`), not the `*** [<target>] Error N` line that reports a
/// failed recipe.
fn is_make_error(line: &str) -> bool {
    let Some((head, text)) = line.split_once(": *** ") else {
        return false;
    };
    if text.starts_with('[') {
        return false;
    }
    let program = head.rsplit('/').next().unwrap_or(head);
    let program = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '[' || c == ']');
    program == "make"
        || program == "gmake"
        || head
            .rsplit_once(':')
            .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Reads one line into `out`, keeping at most `max` bytes of it; the number
/// of bytes read (0 at the end) and whether the line was cut.
fn read_line_bounded(
    reader: &mut impl std::io::BufRead,
    out: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<(usize, bool)> {
    let mut read = 0;
    let mut cut = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((read, cut));
        }
        let (taken, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (available.len(), false),
        };
        let room = max.saturating_sub(out.len());
        out.extend_from_slice(&available[..taken.min(room)]);
        cut |= taken > room;
        reader.consume(taken);
        read += taken;
        if done {
            return Ok((read, cut));
        }
    }
}

/// `line` as it is shown: cut after [`MAX_LINE`] bytes, and marked when it
/// is cut here or was cut when it was read (`cut`).
fn shown_line(line: &str, cut: bool) -> String {
    if line.len() <= MAX_LINE && !cut {
        return line.to_string();
    }
    let mut end = MAX_LINE.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [line cut]", &line[..end])
}

/// Reads the log at `path` once and returns [`LogExcerpt`], with
/// `unreadable` when it cannot be opened or a read fails (then the lines
/// before the failure). A make `*** ` line that reports a failed recipe
/// counts as the first error only when no error line comes at all. Whether
/// a line reports an error is told from its first [`SCAN_LINE`] bytes; a
/// line longer than [`MAX_LINE`] bytes is shown cut.
pub fn log_excerpt(path: &Path) -> LogExcerpt {
    use std::collections::VecDeque;
    use std::io::BufReader;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            return LogExcerpt {
                unreadable: Some(err.to_string()),
                ..LogExcerpt::default()
            };
        }
    };
    let mut reader = BufReader::new(file);
    let mut recent: VecDeque<String> = VecDeque::new();
    let mut first: Option<(usize, Vec<String>, usize)> = None;
    let mut make_first: Option<(usize, Vec<String>, usize)> = None;
    let mut first_error_text = None;
    let mut number = 0;
    let mut unreadable = None;
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let cut = match read_line_bounded(&mut reader, &mut bytes, SCAN_LINE) {
            Ok((0, _)) => break,
            Ok((_, cut)) => cut,
            Err(err) => {
                unreadable = Some(err.to_string());
                break;
            }
        };
        number += 1;
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_end_matches(['\n', '\r']);
        let error = is_error_line(text);
        let make = text.contains("*** ");
        let line = shown_line(text, cut);
        for found in [&mut first, &mut make_first].into_iter().flatten() {
            if found.2 > 0 {
                found.1.push(line.clone());
                found.2 -= 1;
            }
        }
        if first.is_none() && error {
            let mut lines: Vec<String> = recent.iter().rev().take(BEFORE).rev().cloned().collect();
            lines.push(line.clone());
            first = Some((number, lines, AFTER));
            first_error_text = Some(text.to_string());
        } else if first.is_none() && make_first.is_none() && make {
            let mut lines: Vec<String> = recent.iter().rev().take(BEFORE).rev().cloned().collect();
            lines.push(line.clone());
            make_first = Some((number, lines, AFTER));
            first_error_text = Some(text.to_string());
        }
        recent.push_back(line);
        if recent.len() > TAIL {
            recent.pop_front();
        }
    }
    LogExcerpt {
        first_error: first.or(make_first).map(|(n, lines, _)| (n, lines)),
        first_error_text,
        tail_start: number + 1 - recent.len().min(number),
        tail: recent.into_iter().collect(),
        unreadable,
    }
}

/// The error of a command that exited unsuccessfully: `<name> failed (exit
/// N); see <log>`, then the first error with its line number and the last
/// lines; `at` names the log line of the first error.
pub fn failure(name: &str, exit_code: Option<i32>, log: &Path) -> anyhow::Error {
    failure_with(name, exit_code, log, |_| None)
}

pub fn failure_with(
    name: &str,
    exit_code: Option<i32>,
    log: &Path,
    classify: impl FnOnce(&LogExcerpt) -> Option<ErrorDetails>,
) -> anyhow::Error {
    let status =
        exit_code.map_or_else(|| "killed by a signal".to_string(), |c| format!("exit {c}"));
    let excerpt = log_excerpt(log);
    let mut message = format!("{name} failed ({status}); see {}", log.display());
    if let Some(reason) = &excerpt.unreadable {
        message.push_str(&format!(" (it cannot be read: {reason})"));
    }
    let mut shown_until = 0;
    if let Some((line, lines)) = &excerpt.first_error {
        message.push_str(&format!("\nfirst error, line {line}:"));
        for text in lines {
            message.push_str(&format!("\n  {text}"));
        }
        shown_until = line + AFTER;
    }
    let skip = shown_until
        .saturating_sub(excerpt.tail_start.saturating_sub(1))
        .min(excerpt.tail.len());
    if skip < excerpt.tail.len() {
        message.push_str("\nlast lines:");
        for text in &excerpt.tail[skip..] {
            message.push_str(&format!("\n  {text}"));
        }
    }
    let mut details = classify(&excerpt).unwrap_or_default();
    let place = details.place.get_or_insert_default();
    place.at.get_or_insert_with(|| {
        location(
            log.display(),
            excerpt.first_error.as_ref().map(|(line, _)| *line),
            None,
        )
    });
    place
        .why
        .get_or_insert_with(|| format!("{name} exited unsuccessfully ({status})"));
    anyhow::anyhow!(message).coded(details)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excerpt_of(text: &str) -> LogExcerpt {
        let dir = std::env::temp_dir().join(format!("lunar-excerpt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{:x}.log", text.len()));
        fs::write(&path, text).unwrap();
        let out = log_excerpt(&path);
        let _ = fs::remove_file(&path);
        out
    }

    #[test]
    fn the_first_compiler_error_wins_over_the_make_lines_after_it() {
        let mut text = String::new();
        for i in 0..200 {
            text.push_str(&format!("  CC      drivers/x/f{i}.o\n"));
        }
        text.push_str("drivers/x/bad.c:12:3: error: use of undeclared identifier 'y'\n");
        text.push_str("   12 |   y = 1;\n");
        for i in 0..40 {
            text.push_str(&format!("  CC      drivers/z/g{i}.o\n"));
        }
        text.push_str("make[2]: *** [scripts/Makefile.build:243: drivers/x/bad.o] Error 1\n");
        text.push_str("make: *** [Makefile:2000: all] Error 2\n");
        let excerpt = excerpt_of(&text);
        let (line, lines) = excerpt.first_error.expect("an error line");
        assert_eq!(line, 201);
        assert_eq!(lines.len(), BEFORE + 1 + AFTER);
        assert_eq!(
            lines[BEFORE],
            "drivers/x/bad.c:12:3: error: use of undeclared identifier 'y'"
        );
        assert_eq!(excerpt.tail.len(), TAIL);
        assert_eq!(
            excerpt.tail.last().unwrap(),
            "make: *** [Makefile:2000: all] Error 2"
        );
        assert_eq!(excerpt.tail_start, 244 - TAIL + 1);
    }

    #[test]
    fn make_lines_count_when_nothing_else_reports_an_error() {
        let excerpt = excerpt_of("a\nb\nmake: *** [all] Error 2\n");
        assert_eq!(
            excerpt.first_error,
            Some((
                3,
                vec!["a".into(), "b".into(), "make: *** [all] Error 2".into()]
            ))
        );
        assert_eq!(excerpt_of("ok\nfine\n").first_error, None);
        let missing = log_excerpt(Path::new("/nonexistent/x.log"));
        assert!(missing.unreadable.is_some());
        assert_eq!((missing.first_error, missing.tail_start), (None, 1));
    }

    #[test]
    fn diagnostics_of_other_tools_and_of_make_itself_are_first_errors() {
        for line in [
            "Error: building at STEP 1: error mounting storage",
            "fatal error: no input files",
            "make: *** No rule to make target 'missing.o', needed by 'all'.  Stop.",
            "make[1]: *** No rule to make target 'x'.  Stop.",
            "scripts/Makefile.build:41: *** missing separator.  Stop.",
        ] {
            let excerpt = excerpt_of(&format!("one\n{line}\nlater.c:1:1: error: other\n"));
            assert_eq!(
                excerpt.first_error.map(|(n, lines)| (n, lines[1].clone())),
                Some((2, line.to_string())),
                "{line}"
            );
        }
        // The line that reports a failed recipe is not one.
        let excerpt = excerpt_of("make[2]: *** [Makefile:5: a.o] Error 1\nx.c:1:1: error: bad\n");
        assert_eq!(excerpt.first_error.map(|(n, _)| n), Some(2));
    }

    #[test]
    fn long_lines_are_cut_and_a_missing_log_does_not_panic() {
        let long = "x".repeat(10 * MAX_LINE);
        let excerpt = excerpt_of(&format!("{long}\nerror: {long}\n"));
        let (line, lines) = excerpt.first_error.expect("an error line");
        assert_eq!(line, 2);
        assert!(
            lines
                .iter()
                .all(|l| l.len() <= MAX_LINE + " [line cut]".len())
        );
        assert!(lines[1].starts_with("error: x") && lines[1].ends_with(" [line cut]"));
        let err = failure("make", Some(2), Path::new("/nonexistent/build.log"));
        let message = format!("{err:#}");
        assert!(message.contains("(it cannot be read: "), "{message}");
        assert!(!message.contains("last lines:"), "{message}");
    }

    #[test]
    fn an_error_after_the_shown_bytes_still_counts() {
        let file = "d/".repeat(MAX_LINE / 2 + 6);
        let mut text = format!("{file}bad.c:1:1: error: no\n");
        for i in 0..30 {
            text.push_str(&format!("  CC      f{i}.o\n"));
        }
        text.push_str("make: *** [Makefile:1: all] Error 1\n");
        let (line, lines) = excerpt_of(&text).first_error.expect("an error line");
        assert_eq!(line, 1);
        assert!(lines[0].ends_with(" [line cut]"), "{}", lines[0]);
    }

    #[test]
    fn a_log_that_fails_to_read_says_why() {
        let dir = std::env::temp_dir().join(format!("lunar-unreadable-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // Opening a directory works on Linux; reading it fails.
        let excerpt = log_excerpt(&dir);
        assert!(excerpt.unreadable.is_some(), "{excerpt:?}");
        let message = format!("{:#}", failure("make", Some(2), &dir));
        assert!(message.contains("(it cannot be read: "), "{message}");
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn a_failure_names_the_log_line_and_does_not_repeat_lines() {
        let dir = std::env::temp_dir().join(format!("lunar-failure-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("build.log");
        fs::write(&log, "one\nx.c:1:1: error: bad\nmake: *** [all] Error 2\n").unwrap();
        let err = failure("build", Some(2), &log);
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "runtime.failed");
        assert_eq!(report.at, Some(format!("{}:2", log.display())));
        assert_eq!(
            report.why.as_deref(),
            Some("build exited unsuccessfully (exit 2)")
        );
        let message = format!("{err:#}");
        assert!(message.starts_with(&format!("build failed (exit 2); see {}\nfirst error, line 2:\n  one\n  x.c:1:1: error: bad\n  make: *** [all] Error 2", log.display())), "{message}");
        assert!(!message.contains("last lines:"), "{message}");
        let classified = failure_with("build", Some(2), &log, |excerpt| {
            assert_eq!(excerpt.first_error_line(), Some("x.c:1:1: error: bad"));
            Some(
                ErrorDetails::new("build.test")
                    .at("x.c:1")
                    .why("invalid source"),
            )
        });
        let report = crate::infra::error::error_report(&classified);
        assert_eq!(report.at.as_deref(), Some("x.c:1"));
        assert_eq!(report.why.as_deref(), Some("invalid source"));
        assert_eq!(format!("{classified:#}"), message);
        let _ = fs::remove_dir_all(&dir);
    }
}
