// SPDX-License-Identifier: Apache-2.0
//! What lunar reports on stderr while it works: status lines, timed steps,
//! the stages of a build, the output of the commands it runs and the size
//! of downloads.
//!
//! stderr is one stream for the whole process, so there is one reporter:
//! the command line installs one that draws on a terminal or prints one
//! line per event ([`install`]); without one every event is a plain line.
//! Code reports through the functions of this module and never prints to
//! stderr itself, so that a line never lands in the middle of the progress
//! that a terminal shows.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::infra::report::display_lines;

/// The verb of a status line. The list is fixed: a message that is none of
/// these is a note, a warning or a detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    Fetching,
    Checking,
    Planning,
    Staging,
    Compiling,
    Packaging,
    Booting,
    Finished,
    Skipped,
}

impl Verb {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetching => "Fetching",
            Self::Checking => "Checking",
            Self::Planning => "Planning",
            Self::Staging => "Staging",
            Self::Compiling => "Compiling",
            Self::Packaging => "Packaging",
            Self::Booting => "Booting",
            Self::Finished => "Finished",
            Self::Skipped => "Skipped",
        }
    }
}

/// The stages of `lunar build`, in order.
pub const BUILD_STAGES: [Verb; 7] = [
    Verb::Planning,
    Verb::Fetching,
    Verb::Staging,
    Verb::Compiling,
    Verb::Checking,
    Verb::Packaging,
    Verb::Booting,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageState {
    Running,
    Done,
    Failed,
    Skipped,
}

/// One timed step, from [`step`] to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StepId(u64);

impl StepId {
    /// A step that no [`step`] started, for the tests of a reporter.
    pub const fn for_tests(n: u64) -> Self {
        Self(n)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event<'a> {
    /// `{verb:>12} {object}`.
    Status {
        verb: Verb,
        object: &'a str,
    },
    /// A line of its own: what a plugin prints, say.
    Line(&'a str),
    /// A line that only `-v` shows.
    Detail(&'a str),
    Note(&'a str),
    Warning(&'a str),
    /// A finding, formatted as `<code> <level> <file>[:<line>] <message>`.
    Finding(&'a str),
    /// A command that lunar runs (`-v` shows it).
    Command(&'a str),
    /// A line of the output of a command that lunar runs.
    Output(&'a str),
    /// The stages of this command, before the first one starts.
    Stages(&'a [Verb]),
    Stage {
        verb: Verb,
        state: StageState,
    },
    StepStart {
        id: StepId,
        verb: Verb,
        object: &'a str,
    },
    /// `done` of `total` `unit` (objects) so far.
    StepCount {
        id: StepId,
        done: u64,
        total: Option<u64>,
        unit: &'a str,
    },
    /// What the step is doing now, in the words of the program it runs
    /// (the progress line of git, say).
    StepMessage {
        id: StepId,
        text: &'a str,
    },
    /// `done` of `total` bytes downloaded.
    Transfer {
        id: StepId,
        done: u64,
        total: Option<u64>,
    },
    StepEnd {
        id: StepId,
        ok: bool,
        seconds: f64,
    },
    /// Text is about to go to stdout or a prompt: take the progress off
    /// the terminal.
    Pause,
    /// The command ends, successfully or not.
    Finish {
        ok: bool,
    },
}

pub trait Sink: Send + Sync {
    fn event(&self, event: &Event<'_>);
}

static SINK: RwLock<Option<Arc<dyn Sink>>> = RwLock::new(None);
static NEXT_STEP: AtomicU64 = AtomicU64::new(1);
/// The step that counts the Kbuild object lines of [`output`].
static COUNTER: Mutex<Option<Counter>> = Mutex::new(None);

thread_local! {
    /// The lines of [`capture`] on this thread.
    static CAPTURED: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// The events of [`capture_events`] on this thread.
    static CAPTURED_EVENTS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Runs `f` and returns every event it reported on this thread, each as
/// its `Debug` text, instead of reporting them; unlike [`capture`], this
/// includes the events that only a reporter shows (commands, step
/// messages).
#[cfg(test)]
pub(crate) fn capture_events<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    struct Restore(Option<Vec<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CAPTURED_EVENTS.with(|c| *c.borrow_mut() = previous);
        }
    }
    let previous = CAPTURED_EVENTS.with(|c| c.borrow_mut().replace(Vec::new()));
    let restore = Restore(previous);
    let value = f();
    let events = CAPTURED_EVENTS
        .with(|c| c.borrow_mut().take())
        .unwrap_or_default();
    drop(restore);
    (value, events)
}

/// Sets the reporter of this process; the command line calls it once,
/// before anything reports.
pub fn install(sink: Arc<dyn Sink>) {
    if let Ok(mut current) = SINK.write() {
        *current = Some(sink);
    }
}

/// Runs `f` and returns what it reported on this thread as plain lines,
/// instead of reporting them (tests).
pub fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    struct Restore(Option<Vec<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CAPTURED.with(|c| *c.borrow_mut() = previous);
        }
    }
    let previous = CAPTURED.with(|c| c.borrow_mut().replace(Vec::new()));
    let restore = Restore(previous);
    let value = f();
    let lines = CAPTURED.with(|c| c.borrow_mut().take()).unwrap_or_default();
    drop(restore);
    (value, lines)
}

fn report(event: &Event<'_>) {
    #[cfg(test)]
    {
        let captured = CAPTURED_EVENTS.with(|c| {
            c.borrow_mut()
                .as_mut()
                .map(|events| events.push(format!("{event:?}")))
        });
        if captured.is_some() {
            return;
        }
    }
    let captured = CAPTURED.with(|c| {
        let mut c = c.borrow_mut();
        let lines = c.as_mut()?;
        if let Some(line) = plain_line(event) {
            lines.push(line);
        }
        Some(())
    });
    if captured.is_some() {
        return;
    }
    let sink = SINK.read().ok().and_then(|s| s.clone());
    match sink {
        Some(sink) => sink.event(event),
        None => {
            if let Some(line) = plain_line(event) {
                eprintln!("{line}");
            }
        }
    }
}

/// The event as one plain line, when it is one: what is printed without a
/// reporter and what [`capture`] records. Text from files, the network or
/// another program is escaped.
pub fn plain_line(event: &Event<'_>) -> Option<String> {
    Some(match event {
        Event::Status { verb, object } => status_line(verb.as_str(), object),
        Event::Line(text) | Event::Finding(text) => display_lines(text),
        Event::Note(text) => format!("note: {}", display_lines(text)),
        Event::Warning(text) => format!("warning: {}", display_lines(text)),
        Event::StepStart { verb, object, .. } => status_line(verb.as_str(), object),
        Event::Stage {
            verb,
            state: StageState::Skipped,
        } => status_line(Verb::Skipped.as_str(), &verb.as_str().to_ascii_lowercase()),
        Event::Detail(_)
        | Event::Command(_)
        | Event::Output(_)
        | Event::Stages(_)
        | Event::Stage { .. }
        | Event::StepCount { .. }
        | Event::StepMessage { .. }
        | Event::Transfer { .. }
        | Event::StepEnd { .. }
        | Event::Pause
        | Event::Finish { .. } => return None,
    })
}

/// `{label:>12} {object}`, the object escaped.
pub fn status_line(label: &str, object: &str) -> String {
    format!("{label:>12} {}", display_lines(object))
}

pub fn status(verb: Verb, object: &str) {
    report(&Event::Status { verb, object });
}

pub fn line(text: &str) {
    report(&Event::Line(text));
}

pub fn detail(text: &str) {
    report(&Event::Detail(text));
}

pub fn note(text: &str) {
    report(&Event::Note(text));
}

pub fn warn(text: &str) {
    report(&Event::Warning(text));
}

pub fn finding(text: &str) {
    report(&Event::Finding(text));
}

/// A command that is about to run, as a shell would show it.
pub fn command(argv: &[String]) {
    report(&Event::Command(&shell_words(argv)));
}

/// One line of the output of a command; a Kbuild object line also counts
/// for the step that counts objects.
pub fn output(text: &str) {
    report(&Event::Output(text));
    if !is_object_line(text) {
        return;
    }
    let counted = COUNTER
        .lock()
        .ok()
        .and_then(|mut c| c.as_mut().map(Counter::add));
    if let Some((id, done, total)) = counted {
        report(&Event::StepCount {
            id,
            done,
            total,
            unit: "objects",
        });
    }
}

/// Declares the stages of this command; [`stage`] then marks them.
pub fn stages(list: &[Verb]) {
    report(&Event::Stages(list));
}

/// `verb` starts: the stage before it, if it still runs, is done.
pub fn stage(verb: Verb) {
    report(&Event::Stage {
        verb,
        state: StageState::Running,
    });
}

/// `verb` ended, passed or failed, while the command goes on.
pub fn end_stage(verb: Verb, ok: bool) {
    report(&Event::Stage {
        verb,
        state: if ok {
            StageState::Done
        } else {
            StageState::Failed
        },
    });
}

/// `verb` does not run in this command.
pub fn skip_stage(verb: Verb) {
    report(&Event::Stage {
        verb,
        state: StageState::Skipped,
    });
}

/// Takes the progress off the terminal before text goes to stdout or a
/// prompt; it comes back with the next event.
pub fn pause() {
    report(&Event::Pause);
}

/// The command ends: a stage or step that still runs is done (`ok`) or
/// failed.
pub fn finish(ok: bool) {
    report(&Event::Finish { ok });
}

/// Runs `f` as a timed step `{verb} {object}`: a terminal shows it with a
/// spinner and its time, then `✓` or `✗`; without one it is a line when it
/// starts and one when it ends. The step fails when `f` returns an error.
pub fn step<T, E>(verb: Verb, object: &str, f: impl FnOnce(&Step) -> Result<T, E>) -> Result<T, E> {
    let step = Step::start(verb, object);
    let result = f(&step);
    step.end(result.is_ok());
    result
}

pub struct Step {
    id: StepId,
    started: Instant,
    ended: AtomicBool,
    counting: AtomicBool,
}

impl Step {
    fn start(verb: Verb, object: &str) -> Self {
        let id = StepId(NEXT_STEP.fetch_add(1, Ordering::Relaxed));
        report(&Event::StepStart { id, verb, object });
        Self {
            id,
            started: Instant::now(),
            ended: AtomicBool::new(false),
            counting: AtomicBool::new(false),
        }
    }

    pub fn id(&self) -> StepId {
        self.id
    }

    /// Counts the Kbuild object lines of [`output`] for this step, out of
    /// `total` when it is known; returns what [`Self::counted`] reads.
    pub fn count_objects(&self, total: Option<u64>) {
        if let Ok(mut counter) = COUNTER.lock() {
            *counter = Some(Counter {
                id: self.id,
                done: 0,
                total,
            });
            self.counting.store(true, Ordering::Relaxed);
        }
        report(&Event::StepCount {
            id: self.id,
            done: 0,
            total,
            unit: "objects",
        });
    }

    /// The object lines counted so far.
    pub fn counted(&self) -> u64 {
        COUNTER
            .lock()
            .ok()
            .and_then(|c| c.as_ref().filter(|c| c.id == self.id).map(|c| c.done))
            .unwrap_or(0)
    }

    pub fn message(&self, text: &str) {
        report(&Event::StepMessage { id: self.id, text });
    }

    pub fn transfer(&self, done: u64, total: Option<u64>) {
        report(&Event::Transfer {
            id: self.id,
            done,
            total,
        });
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn end(&self, ok: bool) {
        if self.ended.swap(true, Ordering::Relaxed) {
            return;
        }
        if self.counting.load(Ordering::Relaxed)
            && let Ok(mut counter) = COUNTER.lock()
            && counter.as_ref().is_some_and(|c| c.id == self.id)
        {
            *counter = None;
        }
        report(&Event::StepEnd {
            id: self.id,
            ok,
            seconds: self.started.elapsed().as_secs_f64(),
        });
    }
}

impl Drop for Step {
    /// A step left by a panic failed.
    fn drop(&mut self) {
        self.end(false);
    }
}

struct Counter {
    id: StepId,
    done: u64,
    total: Option<u64>,
}

impl Counter {
    fn add(&mut self) -> (StepId, u64, Option<u64>) {
        self.done += 1;
        (self.id, self.done, self.total)
    }
}

/// Whether `line` is the quiet Kbuild line of one compiled object:
/// `  CC      path`, `  CC [M]  path`, `  AS`, `  RUSTC`, `  RUSTC [M]`.
pub fn is_object_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("  ") else {
        return false;
    };
    // Split at ASCII spaces only: the slice below starts at byte `tag.len()`.
    let tag = rest.split(' ').next().unwrap_or_default();
    if !matches!(tag, "CC" | "AS" | "RUSTC") {
        return false;
    }
    // The tag is followed by spaces up to column 10, or by ` [M]`.
    let after = &rest[tag.len()..];
    after.starts_with(' ') && after.trim_start().len() < after.len()
}

/// `argv` as a shell command line: words with spaces or shell characters
/// in single quotes.
pub fn shell_words(argv: &[String]) -> String {
    argv.iter()
        .map(|word| {
            let plain = !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
            if plain {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A duration as a person reads it: `0.8s`, `12s`, `1m02s`, `1h02m`.
pub fn duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0);
    if seconds < 10.0 {
        return format!("{seconds:.1}s");
    }
    let whole = seconds.round() as u64;
    match whole {
        0..60 => format!("{whole}s"),
        60..3600 => format!("{}m{:02}s", whole / 60, whole % 60),
        _ => format!("{}h{:02}m", whole / 3600, whole % 3600 / 60),
    }
}

/// Splits the output of a program into lines at `\n` and at `\r` (the
/// progress lines of git and curl redraw themselves with `\r`), keeping an
/// unfinished line for the next chunk.
/// A line longer than [`LINE_PIECE`] bytes comes in pieces of about that size, cut
/// between characters, so that nothing is lost and no line holds more memory.
/// An empty state between two `\r` shows nothing and is not handed on.
#[derive(Default)]
pub struct LineSplitter {
    pending: Vec<u8>,
    /// The line in progress was already handed on (at a `\r` or as a piece),
    /// so a `\n` that follows with nothing new ends it without a blank line.
    handed_on: bool,
}

/// The longest piece of a line that [`LineSplitter`] hands on at once.
pub const LINE_PIECE: usize = 64 * 1024;

impl LineSplitter {
    pub fn push(&mut self, chunk: &[u8], mut each: impl FnMut(&str)) {
        for &byte in chunk {
            match byte {
                b'\n' => {
                    if !(self.handed_on && self.pending.is_empty()) {
                        each(&String::from_utf8_lossy(&self.pending));
                    }
                    self.pending.clear();
                    self.handed_on = false;
                }
                // A counter redrawn in place: each state is a line of its own.
                b'\r' => {
                    if !self.pending.is_empty() {
                        each(&String::from_utf8_lossy(&self.pending));
                        self.pending.clear();
                        self.handed_on = true;
                    }
                }
                _ => {
                    self.pending.push(byte);
                    self.handed_on = false;
                    if self.pending.len() >= LINE_PIECE {
                        // A character cut off at the end waits for its other bytes.
                        let end = match char_start(&self.pending) {
                            0 => self.pending.len(),
                            end => end,
                        };
                        each(&String::from_utf8_lossy(&self.pending[..end]));
                        self.pending.drain(..end);
                        self.handed_on = true;
                    }
                }
            }
        }
    }

    pub fn finish(&mut self, mut each: impl FnMut(&str)) {
        if !self.pending.is_empty() {
            each(&String::from_utf8_lossy(&self.pending));
            self.pending.clear();
        }
    }
}

/// Splits output into lines at `\n` and `\r` like [`LineSplitter`], but
/// hands on only whole lines, so that a filter of each line (redaction)
/// sees all of it at once: a line longer than [`LINE_PIECE`] bytes is
/// handed on as [`LINE_TOO_LONG`] instead, none of its text kept. Empty
/// lines are not handed on.
#[derive(Default)]
pub struct WholeLines {
    pending: Vec<u8>,
    /// The line in progress has grown past [`LINE_PIECE`].
    too_long: bool,
}

/// What [`WholeLines`] hands on for a line longer than [`LINE_PIECE`].
pub const LINE_TOO_LONG: &str = "(a line longer than 64 KiB, not shown)";

impl WholeLines {
    pub fn push(&mut self, chunk: &[u8], mut each: impl FnMut(&str)) {
        for &byte in chunk {
            match byte {
                b'\n' | b'\r' => self.end(&mut each),
                _ if self.too_long => {}
                _ => {
                    self.pending.push(byte);
                    if self.pending.len() > LINE_PIECE {
                        self.pending = Vec::new();
                        self.too_long = true;
                    }
                }
            }
        }
    }

    pub fn finish(&mut self, mut each: impl FnMut(&str)) {
        self.end(&mut each);
    }

    fn end(&mut self, each: &mut impl FnMut(&str)) {
        if self.too_long {
            each(LINE_TOO_LONG);
        } else if !self.pending.is_empty() {
            each(&String::from_utf8_lossy(&self.pending));
        }
        self.pending.clear();
        self.too_long = false;
    }
}

/// Where the UTF-8 character that `bytes` ends in the middle of starts, or
/// `bytes.len()` when `bytes` ends after a whole character (or after bytes
/// that are not UTF-8, which stay as they are).
fn char_start(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xc0 == 0x80 {
            continue;
        }
        let length = match byte {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        return if length > back {
            bytes.len() - back
        } else {
            bytes.len()
        };
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kbuild_object_lines_are_counted() {
        assert!(is_object_line("  CC      kernel/fork.o"));
        assert!(!is_object_line("  \u{a0}CC\u{e9} x"));
        assert!(!is_object_line("  \u{3000}é"));
        // A wide space before the tag: splitting at any white space would
        // find `CC` and slice inside the space.
        assert!(!is_object_line("  \u{3000}CC x"));
        assert!(is_object_line("  CC [M]  drivers/foo/bar.o"));
        assert!(is_object_line("  RUSTC [M] drivers/lunar/x.o"));
        assert!(is_object_line("  AS      arch/arm64/kernel/entry.o"));
        assert!(!is_object_line("  LD      vmlinux.o"));
        assert!(!is_object_line("  CCC     x"));
        assert!(!is_object_line("CC kernel/fork.o"));
        assert!(!is_object_line("  CC"));
    }

    #[test]
    fn durations_read_like_cargo() {
        assert_eq!(duration(0.84), "0.8s");
        assert_eq!(duration(12.4), "12s");
        assert_eq!(duration(62.0), "1m02s");
        assert_eq!(duration(3720.0), "1h02m");
    }

    #[test]
    fn shell_words_quote_what_a_shell_would_split() {
        let argv = ["make", "-j8", "KCFLAGS=-O2 -g", "it's"].map(String::from);
        assert_eq!(shell_words(&argv), r"make -j8 'KCFLAGS=-O2 -g' 'it'\''s'");
    }

    #[test]
    fn lines_split_at_carriage_returns_too() {
        let mut lines = Vec::new();
        let mut split = LineSplitter::default();
        split.push(b"Receiving 10%\rReceiving 20%\r", |l| {
            lines.push(l.to_string())
        });
        split.push(b"done\nhalf", |l| lines.push(l.to_string()));
        split.finish(|l| lines.push(l.to_string()));
        assert_eq!(lines, ["Receiving 10%", "Receiving 20%", "done", "half"]);
    }

    #[test]
    fn blank_lines_stay_and_long_lines_come_in_pieces() {
        let mut lines = Vec::new();
        let mut split = LineSplitter::default();
        split.push(b"a\r\n\n  b\r\n\r\n", |l| lines.push(l.to_string()));
        assert_eq!(lines, ["a", "", "  b", ""]);
        lines.clear();
        let long = vec![b'x'; LINE_PIECE + 3];
        split.push(&long, |l| lines.push(l.len().to_string()));
        split.finish(|l| lines.push(l.len().to_string()));
        assert_eq!(lines, [LINE_PIECE.to_string(), "3".to_string()]);
        // A character across the end of a piece goes whole into the next one.
        lines.clear();
        let mut long = vec![b'x'; LINE_PIECE - 1];
        long.extend("é\n".as_bytes());
        split.push(&long, |l| lines.push(l.to_string()));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), LINE_PIECE - 1);
        assert_eq!(lines[1], "é");
    }

    #[test]
    fn a_step_counts_its_objects_and_reports_plain_lines() {
        let (counted, lines) = capture(|| {
            step(Verb::Compiling, "fixture Image", |step| {
                step.count_objects(Some(3));
                output("  CC      a.o");
                output("  LD      b");
                output("  CC [M]  c.o");
                Ok::<_, ()>(step.counted())
            })
        });
        assert_eq!(counted, Ok(2));
        assert_eq!(lines, ["   Compiling fixture Image"]);
        // The counter ends with its step.
        let (_, lines) = capture(|| output("  CC      d.o"));
        assert!(lines.is_empty());
    }

    #[test]
    fn plain_lines_escape_outside_text() {
        let line = plain_line(&Event::Status {
            verb: Verb::Fetching,
            object: "evil\u{1b}[2J",
        });
        assert_eq!(line.as_deref(), Some("    Fetching evil\\u{1b}[2J"));
    }
}
