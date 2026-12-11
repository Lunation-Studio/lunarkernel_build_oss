// SPDX-License-Identifier: Apache-2.0
//! The reporter of the command line: draws the progress of a command on a
//! terminal, or prints one line per event anywhere else.
//!
//! On a terminal the bottom lines of stderr are a live region that is
//! redrawn in place: the stages of the command, the steps that run, the
//! object count of the build and the last lines of make. Every other line
//! (status lines, notes, findings) is printed above it. Anywhere else, and
//! on CI, nothing is redrawn: every step prints one line when it starts and
//! one when it ends, with its time.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunar_core::build::problem::{Level, diagnostic_level};
use lunar_core::infra::progress::{self, Event, Sink, StageState, StepId, Verb};
use lunar_core::infra::report::display_lines;

use crate::output::{Paint, Tone, char_columns};

/// How much `-q` and `-v` let through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verbosity {
    /// `-q`: nothing on stderr but errors.
    Quiet,
    Normal,
    /// `-v`: also the commands that lunar runs and the details.
    Verbose,
    /// `-vv`: also the whole output of make, not folded.
    Full,
}

impl Verbosity {
    pub fn from_flags(quiet: bool, verbose: u8) -> Self {
        match (quiet, verbose) {
            (true, _) => Self::Quiet,
            (false, 0) => Self::Normal,
            (false, 1) => Self::Verbose,
            (false, _) => Self::Full,
        }
    }
}

/// Where the reporter draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A terminal: the live region is redrawn in place.
    Live,
    /// One line per event, never redrawn.
    Lines,
}

impl Mode {
    /// Live only on a terminal, outside CI and without `--json`.
    pub fn choose(stderr_terminal: bool, ci: bool, json: bool) -> Self {
        if stderr_terminal && !ci && !json {
            Self::Live
        } else {
            Self::Lines
        }
    }
}

/// The text of the progress: symbols when the terminal takes UTF-8, ASCII
/// otherwise.
#[derive(Debug, Clone, Copy)]
pub struct Glyphs {
    spinner: &'static [&'static str],
    ok: &'static str,
    failed: &'static str,
    pending: &'static str,
    running: &'static str,
}

const UTF8: Glyphs = Glyphs {
    spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    ok: "✓",
    failed: "✗",
    pending: "○",
    running: "✱",
};

const ASCII: Glyphs = Glyphs {
    spinner: &["-", "\\", "|", "/"],
    ok: "ok",
    failed: "FAIL",
    pending: "-",
    running: "*",
};

impl Glyphs {
    /// From the first of LC_ALL, LC_CTYPE and LANG that is set and not
    /// empty.
    pub fn from_locale(get: impl Fn(&str) -> Option<String>) -> Self {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(|name| get(name).filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if locale.contains("utf-8") || locale.contains("utf8") {
            UTF8
        } else {
            ASCII
        }
    }
}

/// The width of the terminal: `COLUMNS` when it is a positive number, else
/// the width the terminal reports (`terminal`), else 80.
pub fn width(columns: Option<&str>, terminal: Option<usize>) -> usize {
    columns
        .and_then(|c| c.trim().parse::<usize>().ok())
        .filter(|&c| c > 0)
        .or(terminal.filter(|&c| c > 0))
        .unwrap_or(80)
}

/// How many lines of make the live region shows.
const WINDOW: usize = 5;
/// The longest progress line, in columns.
const PROGRESS_COLUMNS: usize = 60;
/// The fastest the live region is redrawn.
const FRAME: Duration = Duration::from_millis(100);
/// The indent of the lines under a status line.
const INDENT: &str = "             ";

pub struct Reporter {
    mode: Mode,
    verbosity: Verbosity,
    paint: Paint,
    glyphs: Glyphs,
    width: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    stages: Vec<Stage>,
    steps: Vec<Step>,
    window: VecDeque<String>,
    /// The lines of the live region on the screen now.
    drawn: usize,
    last_draw: Option<Instant>,
    tick: usize,
    /// Text went to stdout or a prompt: no redraw until the next event.
    paused: bool,
    finished: bool,
}

struct Stage {
    verb: Verb,
    state: Option<StageState>,
    started: Option<Instant>,
    seconds: Option<f64>,
}

struct Step {
    id: StepId,
    verb: Verb,
    object: String,
    started: Instant,
    count: Option<(u64, Option<u64>, String)>,
    message: Option<String>,
    transfer: Option<Transfer>,
}

struct Transfer {
    first: Instant,
    first_bytes: u64,
    done: u64,
    total: Option<u64>,
}

impl Reporter {
    pub fn new(
        mode: Mode,
        verbosity: Verbosity,
        paint: Paint,
        glyphs: Glyphs,
        width: usize,
    ) -> Self {
        Self {
            mode,
            verbosity,
            paint,
            glyphs,
            width,
            state: Mutex::new(State::default()),
        }
    }

    /// Installs the reporter for this process; a live one also redraws the
    /// spinners and times ten times a second.
    pub fn install(self) {
        let reporter = Arc::new(self);
        progress::install(reporter.clone());
        if reporter.mode == Mode::Live && reporter.verbosity != Verbosity::Quiet {
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(FRAME);
                    let Ok(mut state) = reporter.state.lock() else {
                        return;
                    };
                    if state.finished {
                        return;
                    }
                    let now = Instant::now();
                    if !state.paused && (state.drawn > 0 || state.live()) && state.due(now) {
                        state.tick += 1;
                        let text = reporter.redraw(&mut state, now, &[]);
                        write_stderr(&text);
                    }
                }
            });
        }
    }

    /// What `event` prints: the text to write to stderr, with the cursor
    /// moves of the live region.
    fn handle(&self, state: &mut State, event: &Event<'_>, now: Instant) -> String {
        if state.finished {
            return String::new();
        }
        if self.verbosity == Verbosity::Quiet {
            // Only an error-level finding gets through; errors that stop a
            // command do not come here.
            return match event {
                Event::Finding(text) if diagnostic_level(text) == Level::Error => {
                    format!("{}\n", self.paint.finding(text))
                }
                _ => String::new(),
            };
        }
        state.paused = matches!(event, Event::Pause);
        let mut lines = Vec::new();
        let mut redraw = true;
        match event {
            Event::Status { verb, object } => lines.push(self.status(verb.as_str(), object)),
            Event::Line(text) => lines.push(self.paint.labels(&display_lines(text))),
            Event::Detail(text) => {
                if self.verbosity >= Verbosity::Verbose {
                    lines.push(format!("{INDENT}{}", display_lines(text)));
                }
            }
            Event::Note(text) => lines.push(format!(
                "{} {}",
                self.paint.tone(Tone::Note, "note:"),
                display_lines(text)
            )),
            Event::Warning(text) => lines.push(format!(
                "{} {}",
                self.paint.tone(Tone::Warning, "warning:"),
                display_lines(text)
            )),
            Event::Finding(text) => lines.push(self.paint.finding(text)),
            Event::Command(text) => {
                if self.verbosity >= Verbosity::Verbose {
                    lines.push(format!(
                        "{} {}",
                        self.paint.tone(Tone::Bold, &format!("{:>12}", "$")),
                        display_lines(text)
                    ));
                }
            }
            Event::Output(text) => {
                let text = strip_csi(text);
                if self.verbosity == Verbosity::Full {
                    // The whole output, as the command printed it.
                    lines.push(display_lines(&text));
                } else if self.mode == Mode::Live {
                    // Leading spaces stay: clang aligns its `^` under the code.
                    if !text.trim().is_empty() {
                        state.window.push_back(text.trim_end().to_string());
                        while state.window.len() > WINDOW {
                            state.window.pop_front();
                        }
                    }
                    redraw = state.due(now);
                } else {
                    redraw = false;
                }
            }
            Event::Stages(list) => {
                state.stages = list
                    .iter()
                    .map(|&verb| Stage {
                        verb,
                        state: None,
                        started: None,
                        seconds: None,
                    })
                    .collect();
            }
            Event::Stage { verb, state: next } => {
                lines.extend(self.stage(state, *verb, *next, now));
            }
            Event::StepStart { id, verb, object } => {
                state.steps.push(Step {
                    id: *id,
                    verb: *verb,
                    object: object.to_string(),
                    started: now,
                    count: None,
                    message: None,
                    transfer: None,
                });
                if self.mode == Mode::Lines {
                    lines.push(self.status(verb.as_str(), object));
                }
            }
            Event::StepCount {
                id,
                done,
                total,
                unit,
            } => {
                if let Some(step) = state.step(*id) {
                    step.count = Some((*done, *total, unit.to_string()));
                }
                redraw = self.mode == Mode::Live && state.due(now);
            }
            Event::StepMessage { id, text } => {
                if let Some(step) = state.step(*id) {
                    step.message = Some(strip_csi(text).trim().to_string());
                }
                redraw = self.mode == Mode::Live && state.due(now);
            }
            Event::Transfer { id, done, total } => {
                if let Some(step) = state.step(*id) {
                    match &mut step.transfer {
                        Some(transfer) => {
                            transfer.done = *done;
                            transfer.total = *total;
                        }
                        None => {
                            step.transfer = Some(Transfer {
                                first: now,
                                first_bytes: *done,
                                done: *done,
                                total: *total,
                            });
                        }
                    }
                }
                redraw = self.mode == Mode::Live && state.due(now);
            }
            Event::StepEnd { id, ok, seconds } => {
                if let Some(index) = state.steps.iter().position(|s| s.id == *id) {
                    let step = state.steps.remove(index);
                    lines.push(self.step_end(&step, *ok, *seconds));
                }
                // The lines of make fold away with the step that printed
                // them; a failure shows its log in the error.
                state.window.clear();
            }
            Event::Pause => {
                let text = self.erase(state);
                return text;
            }
            Event::Finish { ok } => {
                let mut text = self.erase(state);
                if let Some(running) = state.running_stage() {
                    let verb = state.stages[running].verb;
                    let end = if *ok {
                        StageState::Done
                    } else {
                        StageState::Failed
                    };
                    let ended = self.stage(state, verb, end, now);
                    if self.mode == Mode::Lines {
                        text.extend(ended.iter().map(|l| format!("{l}\n")));
                    }
                }
                state.steps.clear();
                state.window.clear();
                state.finished = true;
                // The stages stay on the screen as the record of the run.
                if self.mode == Mode::Live {
                    for line in self.stage_lines(state, now) {
                        text.push_str(&line);
                        text.push('\n');
                    }
                }
                return text;
            }
        }
        if self.mode == Mode::Lines {
            return lines.iter().map(|l| format!("{l}\n")).collect();
        }
        if lines.is_empty() && !(redraw && state.due(now)) {
            // Nothing to print, or not yet time for a frame: the frame on the
            // screen stays until the next one (an event or the ticker).
            return String::new();
        }
        if !state.due(now) {
            // At most ten frames a second, however fast lines come (`-vv`):
            // between frames a line goes above the region, which the next
            // frame (an event or the ticker) draws again.
            let mut text = self.erase(state);
            for line in &lines {
                text.push_str(line);
                text.push('\n');
            }
            return text;
        }
        self.redraw(state, now, &lines)
    }

    /// Erases the live region, prints `lines` and draws the region again.
    fn redraw(&self, state: &mut State, now: Instant, lines: &[String]) -> String {
        let mut text = self.erase(state);
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        if !state.finished {
            let frame = self.frame(state, now);
            for line in &frame {
                text.push_str(line);
                text.push('\n');
            }
            state.drawn = frame.len();
        }
        state.last_draw = Some(now);
        text
    }

    fn erase(&self, state: &mut State) -> String {
        if self.mode != Mode::Live || state.drawn == 0 {
            return String::new();
        }
        let up = state.drawn;
        state.drawn = 0;
        // To the first line of the region, then clear to the end of the
        // screen.
        format!("\r\x1b[{up}A\x1b[J")
    }

    /// The live region: the stages, the steps that run, the object count
    /// and the last lines of make, each cut to the width of the terminal.
    fn frame(&self, state: &State, now: Instant) -> Vec<String> {
        let mut lines = self.stage_lines(state, now);
        let stage = state.running_stage().map(|i| (i + 1, state.stages.len()));
        let spinner = self.glyphs.spinner[state.tick % self.glyphs.spinner.len()];
        for step in &state.steps {
            let elapsed = progress::duration(now.duration_since(step.started).as_secs_f64());
            let line = match &step.count {
                Some((done, total, unit)) => {
                    let prefix = stage
                        .map(|(i, n)| format!("[{i}/{n}] "))
                        .unwrap_or_default();
                    let counted = match total {
                        Some(total) => format!("{done}/{total} {unit}"),
                        None => format!("{done} {unit}"),
                    };
                    let tail = format!("  {counted}  {elapsed}");
                    let head_room = PROGRESS_COLUMNS
                        .saturating_sub(prefix.chars().count() + tail.chars().count() + 1);
                    let name = middle_ellipsis(
                        &format!("{} {}", step.verb.as_str(), display_lines(&step.object)),
                        head_room.max(12),
                    );
                    format!("{prefix}{name}{tail}")
                }
                None => {
                    let mut line = format!(
                        "{} {spinner} {elapsed}",
                        self.status(
                            step.verb.as_str(),
                            &middle_ellipsis(&step.object, PROGRESS_COLUMNS - 13 - 10)
                        )
                    );
                    if let Some(transfer) = &step.transfer {
                        line.push_str("  ");
                        line.push_str(&transfer_text(transfer, now));
                    } else if let Some(message) = &step.message {
                        line.push_str("  ");
                        line.push_str(&display_lines(message));
                    }
                    line
                }
            };
            lines.push(line);
        }
        if !state.steps.is_empty() {
            for line in &state.window {
                lines.push(
                    self.paint
                        .tone(Tone::Dim, &format!("{INDENT}{}", display_lines(line))),
                );
            }
        }
        // Each line of the region takes one line of the screen, or the
        // cursor moves of the next frame miss: no line feed, no tab, and cut
        // to the width.
        lines
            .into_iter()
            .map(|line| {
                cut(
                    &line.replace(['\n', '\t'], " "),
                    self.width.saturating_sub(1),
                )
            })
            .collect()
    }

    fn stage_lines(&self, state: &State, now: Instant) -> Vec<String> {
        state
            .stages
            .iter()
            .map(|stage| {
                let (mark, tone) = match stage.state {
                    None => (self.glyphs.pending, Tone::Dim),
                    Some(StageState::Running) => (self.glyphs.running, Tone::Help),
                    Some(StageState::Done) => (self.glyphs.ok, Tone::Help),
                    Some(StageState::Failed) => (self.glyphs.failed, Tone::Error),
                    Some(StageState::Skipped) => (self.glyphs.pending, Tone::Dim),
                };
                let time = match (stage.state, stage.seconds, stage.started) {
                    (Some(StageState::Skipped), ..) => "skipped".to_string(),
                    (_, Some(seconds), _) => progress::duration(seconds),
                    (Some(StageState::Running), None, Some(started)) => {
                        progress::duration(now.duration_since(started).as_secs_f64())
                    }
                    _ => String::new(),
                };
                let line = format!(
                    "  {} {:<10} {time}",
                    self.paint.tone(tone, mark),
                    stage.verb.as_str()
                );
                line.trim_end().to_string()
            })
            .collect()
    }

    /// Marks stage `verb` and returns what Lines mode prints for it.
    fn stage(&self, state: &mut State, verb: Verb, next: StageState, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let count = state.stages.len();
        let target = state.stages.iter().position(|s| s.verb == verb);
        // A later stage that starts or is skipped ends the one that runs.
        if matches!(next, StageState::Running | StageState::Skipped)
            && let Some(running) = state.running_stage()
            && target.is_some_and(|target| target > running)
        {
            let verb = state.stages[running].verb;
            lines.extend(self.stage(state, verb, StageState::Done, now));
        }
        let Some(index) = target else {
            return lines;
        };
        let stage = &mut state.stages[index];
        if stage.state == Some(next) {
            return lines;
        }
        let label = format!("[{}/{count}] {}", index + 1, verb.as_str());
        match next {
            StageState::Running => {
                stage.started = Some(now);
                lines.push(self.paint.tone(Tone::Help, &label));
            }
            StageState::Done | StageState::Failed => {
                let seconds = stage
                    .started
                    .map_or(0.0, |s| now.duration_since(s).as_secs_f64());
                stage.seconds = Some(seconds);
                let (word, tone) = if next == StageState::Done {
                    ("ok", Tone::Help)
                } else {
                    ("FAIL", Tone::Error)
                };
                lines.push(format!(
                    "{label}  {} {}",
                    self.paint.tone(tone, word),
                    progress::duration(seconds)
                ));
            }
            StageState::Skipped => lines.push(format!("{label}  skipped")),
        }
        stage.state = Some(next);
        if self.mode == Mode::Lines {
            lines
        } else {
            Vec::new()
        }
    }

    fn status(&self, verb: &str, object: &str) -> String {
        format!(
            "{} {}",
            self.paint.tone(Tone::Help, &format!("{verb:>12}")),
            display_lines(object)
        )
    }

    fn step_end(&self, step: &Step, ok: bool, seconds: f64) -> String {
        let (mark, tone) = match (self.mode, ok) {
            (Mode::Live, true) => (self.glyphs.ok, Tone::Help),
            (Mode::Live, false) => (self.glyphs.failed, Tone::Error),
            (Mode::Lines, true) => ("ok", Tone::Help),
            (Mode::Lines, false) => ("FAIL", Tone::Error),
        };
        let mut line = format!(
            "{}  {} {}",
            self.status(step.verb.as_str(), &step.object),
            self.paint.tone(tone, mark),
            progress::duration(seconds)
        );
        if let Some((done, _, unit)) = &step.count {
            line.push_str(&format!(" ({done} {unit})"));
        }
        line
    }
}

impl Sink for Reporter {
    fn event(&self, event: &Event<'_>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let text = self.handle(&mut state, event, Instant::now());
        // Written under the lock, so that lines keep their order.
        write_stderr(&text);
    }
}

impl State {
    fn step(&mut self, id: StepId) -> Option<&mut Step> {
        self.steps.iter_mut().find(|s| s.id == id)
    }

    fn running_stage(&self) -> Option<usize> {
        self.stages
            .iter()
            .position(|s| s.state == Some(StageState::Running))
    }

    /// Whether the region has something that moves.
    fn live(&self) -> bool {
        !self.steps.is_empty() || self.running_stage().is_some()
    }

    /// Whether a frame is due: the region is redrawn ten times a second at
    /// most.
    fn due(&self, now: Instant) -> bool {
        self.last_draw
            .is_none_or(|last| now.duration_since(last) >= FRAME)
    }
}

fn write_stderr(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// `done`/`total` MiB, the speed and the time left.
fn transfer_text(transfer: &Transfer, now: Instant) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let done = transfer.done as f64 / MIB;
    let seconds = now.duration_since(transfer.first).as_secs_f64();
    let rate = if seconds > 0.5 {
        Some(transfer.done.saturating_sub(transfer.first_bytes) as f64 / MIB / seconds)
    } else {
        None
    };
    let mut text = match transfer.total {
        Some(total) => format!("{done:.1}/{:.1} MiB", total as f64 / MIB),
        None => format!("{done:.1} MiB"),
    };
    if let Some(rate) = rate.filter(|r| *r > 0.0) {
        text.push_str(&format!("  {rate:.1} MiB/s"));
        if let Some(total) = transfer.total {
            let left = (total.saturating_sub(transfer.done) as f64 / MIB) / rate;
            text.push_str(&format!("  {} left", progress::duration(left)));
        }
    }
    text
}

/// `text` without the escape sequences that move the cursor or set colors
/// (`ESC [ … letter`), as make and clang print them to a terminal.
fn strip_csi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() || c == '~' {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `text` shortened in the middle to `max` characters: `popsi…daily`.
fn middle_ellipsis(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max || max < 3 {
        return text.to_string();
    }
    let keep = max - 1;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(count - tail).collect();
    format!("{start}…{end}")
}

/// `line` cut to `max` visible characters; the escape sequences of the
/// styles do not count, and a cut line ends with a reset.
fn cut(line: &str, max: usize) -> String {
    let mut out = String::with_capacity(line.len());
    let mut visible = 0;
    let mut chars = line.chars().peekable();
    let mut styled = false;
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            out.push(c);
            for c in chars.by_ref() {
                out.push(c);
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
            styled = true;
            continue;
        }
        let wide = char_columns(c);
        if visible + wide > max {
            if styled {
                out.push_str("\x1b[0m");
            }
            return out;
        }
        out.push(c);
        visible += wide;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reporter(mode: Mode, verbosity: Verbosity) -> Reporter {
        Reporter::new(mode, verbosity, Paint::plain(), UTF8, 80)
    }

    /// Feeds `events` at the times (seconds from the start) and returns
    /// what was written, with the cursor moves shown as `<up N>` and
    /// `<clear>`.
    fn run(reporter: &Reporter, events: &[(f64, Event<'_>)]) -> String {
        let start = Instant::now();
        let mut state = State::default();
        let mut text = String::new();
        for (at, event) in events {
            let now = start + Duration::from_secs_f64(*at);
            text.push_str(&reporter.handle(&mut state, event, now));
        }
        text.replace("\r\x1b[", "<").replace("A\x1b[J", ">")
    }

    const ID: StepId = StepId::for_tests(1);

    fn build_events() -> Vec<(f64, Event<'static>)> {
        vec![
            (0.0, Event::Stages(&progress::BUILD_STAGES)),
            (
                0.0,
                Event::Stage {
                    verb: Verb::Planning,
                    state: StageState::Running,
                },
            ),
            (
                0.0,
                Event::Status {
                    verb: Verb::Planning,
                    object: "fixture (source fx, 2 features)",
                },
            ),
            (
                0.8,
                Event::Stage {
                    verb: Verb::Compiling,
                    state: StageState::Running,
                },
            ),
            (
                1.0,
                Event::StepStart {
                    id: ID,
                    verb: Verb::Compiling,
                    object: "fixture Image",
                },
            ),
            (
                1.0,
                Event::StepCount {
                    id: ID,
                    done: 0,
                    total: Some(1830),
                    unit: "objects",
                },
            ),
            (2.0, Event::Output("  CC      kernel/fork.o")),
            (
                2.0,
                Event::StepCount {
                    id: ID,
                    done: 412,
                    total: Some(1830),
                    unit: "objects",
                },
            ),
            (
                63.0,
                Event::StepEnd {
                    id: ID,
                    ok: true,
                    seconds: 62.0,
                },
            ),
            (
                63.0,
                Event::Stage {
                    verb: Verb::Booting,
                    state: StageState::Skipped,
                },
            ),
            (64.0, Event::Finish { ok: true }),
        ]
    }

    #[test]
    fn lines_mode_prints_starts_ends_and_times_without_redrawing() {
        let text = run(&reporter(Mode::Lines, Verbosity::Normal), &build_events());
        assert_eq!(
            text,
            "\
[1/7] Planning
    Planning fixture (source fx, 2 features)
[1/7] Planning  ok 0.8s
[4/7] Compiling
   Compiling fixture Image
   Compiling fixture Image  ok 1m02s (412 objects)
[4/7] Compiling  ok 1m02s
[7/7] Booting  skipped
"
        );
        assert!(!text.contains('\r') && !text.contains('\u{1b}'));
    }

    #[test]
    fn the_live_region_shows_stages_count_and_the_last_lines_of_make() {
        let reporter = reporter(Mode::Live, Verbosity::Normal);
        let start = Instant::now();
        let mut state = State::default();
        for (at, event) in &build_events()[..8] {
            reporter.handle(&mut state, event, start + Duration::from_secs_f64(*at));
        }
        let frame = reporter.frame(&state, start + Duration::from_secs(62));
        assert_eq!(
            frame.join("\n"),
            "  ✓ Planning   0.8s
  ○ Fetching
  ○ Staging
  ✱ Compiling  1m01s
  ○ Checking
  ○ Packaging
  ○ Booting
[4/7] Compiling fixture Image  412/1830 objects  1m01s
               CC      kernel/fork.o"
        );
    }

    #[test]
    fn a_live_step_end_folds_the_window_and_finish_keeps_the_stages() {
        let text = run(&reporter(Mode::Live, Verbosity::Normal), &build_events());
        let tail = text.rsplit("<9>").next().unwrap();
        assert!(
            text.contains("   Compiling fixture Image  ✓ 1m02s (412 objects)\n"),
            "{text}"
        );
        assert!(
            tail.ends_with("  ○ Packaging\n  ○ Booting    skipped\n"),
            "{tail}"
        );
    }

    #[test]
    fn quiet_prints_only_errors_and_full_prints_every_line_of_make() {
        let quiet = run(&reporter(Mode::Live, Verbosity::Quiet), &build_events());
        assert_eq!(quiet, "");
        let findings = [
            (
                0.0,
                Event::Finding("W-DESC warning a/manifest.toml no description"),
            ),
            (0.0, Event::Note("a note")),
            (0.0, Event::Finding("E-REF error a/manifest.toml:3 no key")),
        ];
        let quiet = run(&reporter(Mode::Lines, Verbosity::Quiet), &findings);
        assert_eq!(quiet, "E-REF error a/manifest.toml:3 no key\n");
        let full = run(&reporter(Mode::Lines, Verbosity::Full), &build_events());
        assert!(full.contains("\n  CC      kernel/fork.o\n"), "{full}");
        let normal = run(&reporter(Mode::Lines, Verbosity::Normal), &build_events());
        assert!(!normal.contains("kernel/fork.o"), "{normal}");
    }

    #[test]
    fn commands_and_details_need_verbose() {
        let events = [
            (0.0, Event::Command("make -j8")),
            (0.0, Event::Detail("GET https://example.invalid/x")),
        ];
        assert_eq!(run(&reporter(Mode::Lines, Verbosity::Normal), &events), "");
        assert_eq!(
            run(&reporter(Mode::Lines, Verbosity::Verbose), &events),
            "           $ make -j8\n             GET https://example.invalid/x\n"
        );
    }

    #[test]
    fn outside_text_is_escaped_and_colors_of_make_are_dropped() {
        let events = [
            (
                0.0,
                Event::Status {
                    verb: Verb::Fetching,
                    object: "x\u{1b}]0;t\u{7}",
                },
            ),
            (0.0, Event::Note("n\u{1b}[2J")),
        ];
        let text = run(&reporter(Mode::Lines, Verbosity::Normal), &events);
        assert_eq!(text, "    Fetching x\\u{1b}]0;t\\u{7}\nnote: n\\u{1b}[2J\n");
        assert_eq!(
            strip_csi("\u{1b}[1m\u{1b}[31merror:\u{1b}[0m x"),
            "error: x"
        );
    }

    #[test]
    fn findings_color_their_level_only() {
        let text = Paint::colored().finding("W-DESC warning a/manifest.toml no description");
        assert_eq!(
            text,
            "W-DESC \u{1b}[1m\u{1b}[33mwarning\u{1b}[0m a/manifest.toml no description"
        );
        assert_eq!(Paint::plain().finding("a notice"), "warning: a notice");
    }

    #[test]
    fn widths_glyphs_and_ellipses() {
        assert_eq!(width(Some("132"), Some(100)), 132);
        assert_eq!(width(Some("0"), None), 80);
        assert_eq!(width(Some("wide"), Some(100)), 100);
        assert_eq!(width(None, Some(0)), 80);
        assert_eq!(width(None, None), 80);
        let get =
            |value: &'static str| move |name: &str| (name == "LANG").then(|| value.to_string());
        assert_eq!(Glyphs::from_locale(get("en_US.UTF-8")).ok, "✓");
        assert_eq!(Glyphs::from_locale(get("C")).ok, "ok");
        assert_eq!(middle_ellipsis("popsicle-daily-image", 11), "popsi…image");
        assert_eq!(middle_ellipsis("short", 11), "short");
        assert_eq!(cut("\u{1b}[1mabcdef\u{1b}[0m", 3), "\u{1b}[1mabc\u{1b}[0m");
        assert_eq!(cut("abc", 5), "abc");
        assert_eq!(cut("接收对象中", 5), "接收");
        assert_eq!(cut("ab🚀🚀", 5), "ab🚀");
    }

    #[test]
    fn lines_faster_than_frames_go_above_the_region() {
        let start = [
            (
                0.0,
                Event::StepStart {
                    id: ID,
                    verb: Verb::Compiling,
                    object: "fixture Image",
                },
            ),
            (0.01, Event::Output("  CC      kernel/fork.o")),
            (0.02, Event::Output("  CC      kernel/exit.o")),
            (0.2, Event::Output("  CC      kernel/pid.o")),
        ];
        let full = run(&reporter(Mode::Live, Verbosity::Full), &start);
        // One frame at the start, the two lines in the same frame interval
        // without a new frame, and a frame again a frame later.
        assert_eq!(full.matches("Compiling fixture Image").count(), 2, "{full}");
        assert!(
            full.contains("  CC      kernel/exit.o\n  CC      kernel/pid.o\n"),
            "{full}"
        );
    }

    #[test]
    fn a_hidden_event_between_frames_leaves_the_frame() {
        let events = [
            (
                0.0,
                Event::StepStart {
                    id: ID,
                    verb: Verb::Compiling,
                    object: "fixture Image",
                },
            ),
            (0.01, Event::Command("make -j8")),
            (0.02, Event::Detail("a detail")),
        ];
        let live = run(&reporter(Mode::Live, Verbosity::Normal), &events);
        assert!(!live.contains('<'), "{live}");
        assert_eq!(live.matches("Compiling fixture Image").count(), 1, "{live}");
    }

    #[test]
    fn full_output_keeps_the_whitespace_of_each_line() {
        let events = [(0.0, Event::Output("  x \t ")), (0.2, Event::Output("   "))];
        let full = run(&reporter(Mode::Lines, Verbosity::Full), &events);
        assert_eq!(full, "  x \t \n   \n");
    }

    #[test]
    fn the_window_keeps_indentation_and_skips_blank_lines() {
        let events = [
            (
                0.0,
                Event::StepStart {
                    id: ID,
                    verb: Verb::Compiling,
                    object: "fixture Image",
                },
            ),
            (0.2, Event::Output("x.c:3:5: error: no\tsuch")),
            (0.4, Event::Output("")),
            (0.6, Event::Output("    ^~~~")),
        ];
        let live = run(&reporter(Mode::Live, Verbosity::Normal), &events);
        let last = live.rsplit('>').next().unwrap_or_default();
        assert!(last.contains("x.c:3:5: error: no such\n"), "{last}");
        assert!(last.contains(&format!("\n{INDENT}    ^~~~\n")), "{last}");
        assert!(!last.contains(&format!("\n{INDENT}\n")), "{last}");
    }

    #[test]
    fn a_transfer_shows_size_speed_and_time_left() {
        let start = Instant::now();
        let transfer = Transfer {
            first: start,
            first_bytes: 0,
            done: 100 * 1024 * 1024,
            total: Some(300 * 1024 * 1024),
        };
        assert_eq!(
            transfer_text(&transfer, start + Duration::from_secs(10)),
            "100.0/300.0 MiB  10.0 MiB/s  20s left"
        );
    }

    #[test]
    fn the_mode_follows_terminal_ci_and_json() {
        assert_eq!(Mode::choose(true, false, false), Mode::Live);
        assert_eq!(Mode::choose(true, true, false), Mode::Lines);
        assert_eq!(Mode::choose(true, false, true), Mode::Lines);
        assert_eq!(Mode::choose(false, false, false), Mode::Lines);
        assert_eq!(Verbosity::from_flags(true, 0), Verbosity::Quiet);
        assert_eq!(Verbosity::from_flags(false, 2), Verbosity::Full);
    }
}
