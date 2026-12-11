// SPDX-License-Identifier: Apache-2.0
use std::ffi::OsStr;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;

use anstream::stream::{AsLockedWrite, RawStream};
use anstream::{AutoStream, ColorChoice};
use anstyle::{AnsiColor, Color, Style};
use anyhow::Result;
use lunar_core::build::problem::Level;
use lunar_core::infra::error::{ErrorReport, error_document};
use lunar_core::infra::report::{display_lines, display_text};
use serde::Serialize;

pub struct Output {
    json: bool,
    quiet: bool,
    verbose: bool,
    stdout: Paint,
    stderr: Paint,
}

impl Output {
    pub fn new(json: bool) -> Self {
        Self {
            json,
            quiet: false,
            verbose: false,
            stdout: Paint(false),
            stderr: Paint(false),
        }
    }

    /// `-q`: a command that reports work it did prints only its last line.
    pub fn with_quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    pub fn is_quiet(&self) -> bool {
        self.quiet
    }

    /// `-v`: a report lists every finding and every permanent exemption,
    /// without folding the repeated ones into a count.
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    pub fn is_verbose(&self) -> bool {
        self.verbose
    }

    /// Colors the text on each stream that `--color` `choice` colors; the
    /// JSON document never has color.
    pub fn with_color(mut self, choice: ColorChoice) -> Self {
        let no_color = std::env::var_os("NO_COLOR");
        let on = |terminal| !self.json && colored(choice, terminal, no_color.as_deref());
        self.stdout = Paint(on(std::io::stdout().is_terminal()));
        self.stderr = Paint(on(std::io::stderr().is_terminal()));
        self
    }

    pub fn is_json(&self) -> bool {
        self.json
    }

    /// The styles of the text output on stdout.
    pub fn paint(&self) -> Paint {
        self.stdout
    }

    /// The styles of the text on stderr.
    pub fn paint_stderr(&self) -> Paint {
        self.stderr
    }

    /// Text on stderr, styled with [`Self::paint_stderr`] and already
    /// escaped where it quotes a file.
    pub fn emit<T: Serialize>(&self, value: &T, human: impl FnOnce() -> String) -> Result<()> {
        self.emit_as(versioned(serde_json::to_value(value)?), human)
    }

    /// [`Self::emit`] for a document whose format is not lunar's (a JSON
    /// Schema): printed as it is, without `schema_version`.
    pub fn emit_foreign<T: Serialize>(
        &self,
        value: &T,
        human: impl FnOnce() -> String,
    ) -> Result<()> {
        self.emit_as(serde_json::to_value(value)?, human)
    }

    fn emit_as(&self, document: serde_json::Value, human: impl FnOnce() -> String) -> Result<()> {
        lunar_core::infra::progress::pause();
        if self.json {
            println!("{}", serde_json::to_string_pretty(&document)?);
        } else {
            let mut text = self.stdout.labels(&human());
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            write_to(std::io::stdout().lock(), self.stdout, &text);
        }
        Ok(())
    }

    pub fn error(&self, err: &anyhow::Error, report: &ErrorReport) {
        lunar_core::infra::progress::pause();
        if self.json {
            let value = error_document(err, report);
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
        } else {
            // An error can quote a file that a vendor or a plugin wrote (a
            // TOML parse error, a path, an extraction failure): escaped
            // for the terminal. The JSON document keeps the text as it is.
            let paint = self.stderr;
            let mut text = format!(
                "{} {}\n",
                paint.style(ERROR, &format!("error[{}]:", report.code)),
                display_lines(&format!("{err:#}"))
            );
            let labels = [
                (BOLD, "at:", report.at.as_slice()),
                (NOTE, "why:", report.why.as_slice()),
                (HELP, "hint:", report.hint.as_slice()),
                (HELP, "try:", report.next.as_slice()),
            ];
            for (style, label, values) in labels {
                for value in values {
                    let label = paint.style(style, label);
                    text.push_str(&format!("{label} {}\n", display_lines(value)));
                }
            }
            write_to(std::io::stderr().lock(), paint, &text);
        }
    }
}

/// A `--json` document with `schema_version` as its first key: 1 unless the
/// command set another. Every document is an object, so that a field can be
/// added to it later.
fn versioned(document: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut map) = document else {
        debug_assert!(false, "a --json document must be an object: {document}");
        return serde_json::json!({ "schema_version": 1, "items": document });
    };
    let version = map
        .shift_remove("schema_version")
        .unwrap_or_else(|| serde_json::Value::from(1));
    map.shift_insert(0, "schema_version".to_string(), version);
    serde_json::Value::Object(map)
}

/// Whether `--color` `choice` colors a stream: `auto` colors a terminal,
/// unless `NO_COLOR` is set and not empty.
pub fn colored(choice: ColorChoice, terminal: bool, no_color: Option<&OsStr>) -> bool {
    match choice {
        ColorChoice::Always | ColorChoice::AlwaysAnsi => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => terminal && no_color.is_none_or(OsStr::is_empty),
    }
}

/// Writes `text` to a stream. A colored stream goes through anstream, which
/// passes the styles to a terminal as they are and converts them for a
/// Windows console without ANSI support; any other is written as it is.
fn write_to<S: RawStream + AsLockedWrite>(mut raw: S, paint: Paint, text: &str) {
    // A closed pipe (`lunar ... | head`) ends the output, not the command.
    let _ = if paint.0 {
        let mut stream = AutoStream::always(raw);
        stream
            .write_all(text.as_bytes())
            .and_then(|()| stream.flush())
    } else {
        raw.write_all(text.as_bytes()).and_then(|()| raw.flush())
    };
}

// The rustc palette.
const ERROR: Style = Style::new()
    .bold()
    .fg_color(Some(Color::Ansi(AnsiColor::Red)));
const WARNING: Style = Style::new()
    .bold()
    .fg_color(Some(Color::Ansi(AnsiColor::Yellow)));
const NOTE: Style = Style::new()
    .bold()
    .fg_color(Some(Color::Ansi(AnsiColor::Cyan)));
const HELP: Style = Style::new()
    .bold()
    .fg_color(Some(Color::Ansi(AnsiColor::Green)));
const BOLD: Style = Style::new().bold();
/// The end of the label that starts `line` and its style: one of
/// [`LABELS`], or `error[<code>]:`/`warning[<code>]:`, followed by a space.
fn line_label(line: &str) -> Option<(usize, Style)> {
    for (label, style) in LABELS {
        if line
            .strip_prefix(label)
            .is_some_and(|rest| rest.starts_with(' '))
        {
            return Some((label.len(), style));
        }
        let word = &label[..label.len() - 1];
        if matches!(word, "error" | "warning")
            && let Some(rest) = line.strip_prefix(word).and_then(|r| r.strip_prefix('['))
            && let Some(close) = rest.find("]: ")
            && close > 0
            && !rest[..close].contains(' ')
        {
            return Some((word.len() + 1 + close + 2, style));
        }
    }
    None
}

/// The labels that start a line of lunar's own text, with their styles.
const LABELS: [(&str, Style); 6] = [
    ("error:", ERROR),
    ("failure:", ERROR),
    ("warning:", WARNING),
    ("note:", NOTE),
    ("hint:", HELP),
    ("try:", HELP),
];
const DIM: Style = Style::new().dimmed();

/// The styles that lunar's own words take.
#[derive(Debug, Clone, Copy)]
pub enum Tone {
    Error,
    Warning,
    Note,
    /// Green: status verbs, `ok`, help.
    Help,
    Bold,
    /// The folded lines of make.
    Dim,
}

/// Styles lunar's own fixed words on one stream, or leaves them plain. Text
/// from a file or the network is never styled: it is escaped with
/// [`display_lines`] and printed between the styled words, so that the text
/// is the same with and without color.
#[derive(Clone, Copy)]
pub struct Paint(bool);

impl Paint {
    pub fn plain() -> Self {
        Self(false)
    }

    #[cfg(test)]
    pub fn colored() -> Self {
        Self(true)
    }

    /// `word` in `tone`; lunar's own words only, never outside text.
    pub fn tone(self, tone: Tone, word: &str) -> String {
        let style = match tone {
            Tone::Error => ERROR,
            Tone::Warning => WARNING,
            Tone::Note => NOTE,
            Tone::Help => HELP,
            Tone::Bold => BOLD,
            Tone::Dim => DIM,
        };
        self.style(style, word)
    }

    fn style(self, style: Style, word: &str) -> String {
        if self.0 {
            format!("{style}{word}{style:#}")
        } else {
            word.to_string()
        }
    }

    /// `text` with the label that starts a line (`error:`, `failure:`,
    /// `warning:`, `note:`, `hint:`, `try:`) styled as [`Output::error`]
    /// styles it on stderr; the rest of each line stays as it is.
    pub fn labels(self, text: &str) -> String {
        if !self.0 {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            match line_label(line) {
                Some((end, style)) => {
                    out.push_str(&self.style(style, &line[..end]));
                    out.push_str(&line[end..]);
                }
                None => out.push_str(line),
            }
        }
        out
    }

    /// The level word of a finding line.
    pub fn level(self, level: Level) -> String {
        let style = match level {
            Level::Error => ERROR,
            Level::Warning => WARNING,
            Level::Note => NOTE,
        };
        self.style(style, level.as_str())
    }

    /// A formatted finding (`<code> <level> ...`) with its level word styled and its text
    /// escaped; a line without a level word gets `<level>: ` in front.
    pub fn finding(self, line: &str) -> String {
        let text = display_lines(line);
        let mut words = text.splitn(3, ' ');
        let (code, word, rest) = (words.next(), words.next(), words.next());
        let level = match word {
            Some("error") => Some(Level::Error),
            Some("warning") => Some(Level::Warning),
            Some("note") => Some(Level::Note),
            _ => None,
        };
        match (code, level) {
            (Some(code), Some(level)) => format!(
                "{code} {}{}",
                self.level(level),
                rest.map(|r| format!(" {r}")).unwrap_or_default()
            ),
            _ => format!(
                "{}: {text}",
                self.level(lunar_core::build::problem::diagnostic_level(line))
            ),
        }
    }
}

/// Line `line` of `file` under `root`, quoted under its finding as rustc
/// does (`  12 | text`), with `     | ^` under column `column` when it is
/// known; empty when the file cannot be read or lies outside `root` (a
/// symbolic link). The quote is escaped like every text from a file, and
/// its lines start with a space, so that every finding line still starts
/// with its code.
pub fn quote(root: &Path, file: &str, line: usize, column: Option<usize>) -> String {
    let Some(source) = source_line(root, file, line) else {
        return String::new();
    };
    let number = line.to_string();
    let mut text = format!("  {number} | {}\n", display_lines(&source));
    if let Some(column) = column {
        // Under the escaped text: a tab stays a tab, any other character
        // takes the width of what it is shown as.
        let before: String = source.chars().take(column.saturating_sub(1)).collect();
        let pad: String = display_lines(&before)
            .chars()
            .map(|c| if c == '\t' { '\t' } else { ' ' })
            .collect();
        text.push_str(&format!("  {} | {pad}^\n", " ".repeat(number.len())));
    }
    text
}

fn source_line(root: &Path, file: &str, line: usize) -> Option<String> {
    let path = root.join(file).canonicalize().ok()?;
    if !path.starts_with(root.canonicalize().ok()?) || !path.is_file() {
        return None;
    }
    let reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let bytes = reader.split(b'\n').nth(line.checked_sub(1)?)?.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.strip_suffix('\r').unwrap_or(&text).to_string())
}

pub struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(headers: &[&str]) -> Self {
        Self {
            headers: headers.iter().map(|h| h.to_string()).collect(),
            rows: Vec::new(),
        }
    }

    /// Whether the table has no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn row<I, S>(&mut self, cells: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rows.push(cells.into_iter().map(Into::into).collect());
    }

    pub fn render_indented(&self, indent: usize) -> String {
        self.render_within(indent, wrap_width())
    }

    pub fn render(&self) -> String {
        self.render_within(0, wrap_width())
    }

    /// The table indented by `indent` spaces. With a `width`, a row wider
    /// than that wraps inside its cells of words ([`shares`]): the lines of
    /// a wrapped cell continue under its column with the other cells left
    /// empty. Without one every row stays on one line.
    fn render_within(&self, indent: usize, width: Option<usize>) -> String {
        let columns = self
            .rows
            .iter()
            .map(Vec::len)
            .chain([self.headers.len()])
            .max()
            .unwrap_or(0);
        let all_rows = std::iter::once(&self.headers)
            .filter(|h| !h.is_empty())
            .chain(&self.rows);
        let all_rows: Vec<Vec<String>> = all_rows
            .map(|row| row.iter().map(|cell| cell_text(cell)).collect())
            .collect();
        let mut natural = vec![0; columns];
        for row in &all_rows {
            for (index, cell) in row.iter().enumerate() {
                natural[index] = natural[index].max(text_columns(cell));
            }
        }
        // A column with a space in a cell holds words, which wrap well; one
        // without holds IDs and paths, which never wrap.
        let mut words = vec![false; columns];
        for row in all_rows.iter().skip(usize::from(!self.headers.is_empty())) {
            for (index, cell) in row.iter().enumerate() {
                words[index] |= cell.contains(' ');
            }
        }
        let widths = match width {
            Some(width) => shares(&natural, &words, width.saturating_sub(indent)),
            None => natural,
        };
        let prefix = " ".repeat(indent);
        let mut out = String::new();
        for row in &all_rows {
            let cells: Vec<Vec<String>> = row
                .iter()
                .enumerate()
                .map(|(index, cell)| wrap(cell, widths[index]))
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for at in 0..height {
                let mut line = prefix.clone();
                for (index, cell) in cells.iter().enumerate() {
                    if index > 0 {
                        line.push_str("  ");
                    }
                    let part = cell.get(at).map_or("", String::as_str);
                    line.push_str(part);
                    if index + 1 < cells.len() {
                        let pad = widths[index].saturating_sub(text_columns(part));
                        line.extend(std::iter::repeat_n(' ', pad));
                    }
                }
                out.push_str(line.trim_end());
                out.push('\n');
            }
        }
        out
    }
}

/// The narrowest a wrapped column of words gets, in terminal columns.
const NARROWEST: usize = 20;

/// The width of each column of a table whose cells take `natural` columns
/// at most, for a line of `width` columns with two spaces between cells.
/// The first column and the columns that are not `words` (IDs and paths,
/// which read badly in pieces) keep their width; the columns of words share
/// the rest ([`fill`]). A table that fits keeps every width, and so does
/// one whose words would get less than [`NARROWEST`] columns: it is wider
/// than `width`, and the terminal folds its lines.
fn shares(natural: &[usize], words: &[bool], width: usize) -> Vec<usize> {
    let gaps = 2 * natural.len().saturating_sub(1);
    let Some((first, rest)) = natural.split_first() else {
        return Vec::new();
    };
    let room = width.saturating_sub(first + gaps);
    if rest.iter().sum::<usize>() <= room {
        return natural.to_vec();
    }
    let soft: Vec<usize> = (0..rest.len()).filter(|&i| words[i + 1]).collect();
    let rigid: usize = (0..rest.len())
        .filter(|&i| !words[i + 1])
        .map(|i| rest[i])
        .sum();
    let soft_widths: Vec<usize> = soft.iter().map(|&i| rest[i]).collect();
    let cap = fill(&soft_widths, room.saturating_sub(rigid));
    if soft.is_empty() || cap < NARROWEST {
        return natural.to_vec();
    }
    let mut out = vec![*first];
    out.extend(
        rest.iter()
            .enumerate()
            .map(|(i, &w)| if soft.contains(&i) { w.min(cap) } else { w }),
    );
    out
}

/// The widest a column of `widths` may be for all of them to share `room`:
/// the narrow ones keep their width, the wide ones get an equal share each.
fn fill(widths: &[usize], room: usize) -> usize {
    let mut sorted = widths.to_vec();
    sorted.sort_unstable();
    let mut left = room;
    for (done, &w) in sorted.iter().enumerate() {
        let share = left / (sorted.len() - done);
        if w > share {
            return share;
        }
        left -= w;
    }
    usize::MAX
}

/// `text` (one escaped line) in lines of `width` columns at most: broken
/// at spaces, then within a word after the characters of [`pieces`], and a part that is
/// still too wide is cut by columns. `text` stays one line when it fits.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 || text_columns(text) <= width {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    let mut line = String::new();
    // The spaces before the next word: kept within a line, dropped where
    // the line breaks.
    let mut gap = String::new();
    for (index, word) in text.split(' ').enumerate() {
        if index > 0 {
            gap.push(' ');
        }
        if word.is_empty() {
            continue;
        }
        let gap = std::mem::take(&mut gap);
        let gap = if line.is_empty() && !lines.is_empty() {
            ""
        } else {
            gap.as_str()
        };
        if text_columns(&line) + text_columns(gap) + text_columns(word) <= width {
            line.push_str(gap);
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for piece in pieces(word) {
            if text_columns(&line) + text_columns(piece) <= width {
                line.push_str(piece);
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            for c in piece.chars() {
                if text_columns(&line) + char_columns(c) > width && !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                line.push(c);
            }
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// `word` split after each `/`, `,`, `.`, `_` and `-`, where a path, a
/// list or a name breaks best.
fn pieces(word: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (at, c) in word.char_indices() {
        if matches!(c, '/' | ',' | '.' | '_' | '-') {
            out.push(&word[start..at + 1]);
            start = at + 1;
        }
    }
    if start < word.len() {
        out.push(&word[start..]);
    }
    out
}

/// `text` (one line, escaped here) indented by `indent` spaces, and wrapped
/// under that indent at the terminal width ([`set_wrap_width`]).
pub fn paragraph(indent: usize, text: &str) -> String {
    let text = cell_text(text);
    let width = wrap_width().map_or(0, |width| width.saturating_sub(indent).max(NARROWEST));
    let prefix = " ".repeat(indent);
    wrap(&text, width)
        .iter()
        .map(|line| format!("{prefix}{line}\n"))
        .collect()
}

static WRAP_WIDTH: OnceLock<Option<usize>> = OnceLock::new();

/// Sets the width that tables and `key: value` lines wrap at: the width of
/// the terminal when stdout is one, `None` (no wrapping) when it is a pipe
/// or a file, so that what a script reads stays one line per row. Set once,
/// before any output.
pub fn set_wrap_width(width: Option<usize>) {
    let _ = WRAP_WIDTH.set(width);
}

fn wrap_width() -> Option<usize> {
    WRAP_WIDTH.get().copied().flatten()
}

/// Collects a block of key/value rows before aligning their values.
pub struct FieldBlock {
    rows: Vec<(String, String)>,
}

impl FieldBlock {
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    pub fn row(&mut self, [key, value]: [String; 2]) {
        self.rows.push((
            key,
            if value.is_empty() {
                "-".to_string()
            } else {
                value
            },
        ));
    }

    pub fn render(&self) -> String {
        fields(0, &self.rows)
    }
}

/// `key: value` lines: the colon right after the key, the values aligned
/// after the longest key, every line indented by `indent` spaces. A value
/// too long for the terminal wraps, its lines continuing under the value.
pub fn fields<K: AsRef<str>, V: AsRef<str>>(indent: usize, rows: &[(K, V)]) -> String {
    fields_within(indent, rows, wrap_width())
}

/// The narrowest a wrapped value gets; with less room it stays one line.
const NARROWEST_VALUE: usize = 20;

fn fields_within<K: AsRef<str>, V: AsRef<str>>(
    indent: usize,
    rows: &[(K, V)],
    width: Option<usize>,
) -> String {
    let rows: Vec<(String, String)> = rows
        .iter()
        .map(|(key, value)| (cell_text(key.as_ref()), cell_text(value.as_ref())))
        .collect();
    let key_width = rows
        .iter()
        .map(|(key, _)| text_columns(key))
        .max()
        .unwrap_or(0);
    let room = width
        .map(|width| width.saturating_sub(indent + key_width + 2))
        .filter(|&room| room >= NARROWEST_VALUE);
    let mut out = String::new();
    for (key, value) in &rows {
        let pad = key_width - text_columns(key);
        let lines = room.map_or_else(|| vec![value.clone()], |room| wrap(value, room));
        for (at, part) in lines.iter().enumerate() {
            let line = if at == 0 {
                format!("{}{key}: {}{part}", " ".repeat(indent), " ".repeat(pad))
            } else {
                format!("{}{part}", " ".repeat(indent + key_width + 2))
            };
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out
}

/// A cell of a table or the key or value of a `key: value` line: one line
/// that cannot move the cursor (a tab is a space, other control characters
/// are escaped), so that the columns after it stay aligned.
fn cell_text(text: &str) -> String {
    display_text(&text.replace('\t', " "))
}

/// The columns `text` takes on a terminal.
pub fn text_columns(text: &str) -> usize {
    text.chars().map(char_columns).sum()
}

/// The columns `c` takes on a terminal: none for combining marks and
/// zero-width characters, two for the wide characters of East Asian
/// scripts and emoji (a localized git prints them), one for the rest. When
/// in doubt a character counts two: a line that is cut a little short is
/// better than one that wraps.
pub fn char_columns(c: char) -> usize {
    match u32::from(c) {
        0x0300..=0x036f
        | 0x1ab0..=0x1aff
        | 0x1dc0..=0x1dff
        | 0x200b..=0x200f
        | 0x20d0..=0x20ff
        | 0xfe00..=0xfe0f
        | 0xfe20..=0xfe2f => 0,
        0x1100..=0x115f
        | 0x231a..=0x231b
        | 0x2329..=0x232a
        | 0x23e9..=0x23ec
        | 0x23f0
        | 0x23f3
        | 0x25fd..=0x25fe
        | 0x2614..=0x2615
        | 0x2648..=0x2653
        | 0x267f
        | 0x2693
        | 0x26a1
        | 0x26aa..=0x26ab
        | 0x26bd..=0x26be
        | 0x26c4..=0x26c5
        | 0x26ce
        | 0x26d4
        | 0x26ea
        | 0x26f2..=0x26f3
        | 0x26f5
        | 0x26fa
        | 0x26fd
        | 0x2705
        | 0x270a..=0x270b
        | 0x2728
        | 0x274c
        | 0x274e
        | 0x2753..=0x2755
        | 0x2757
        | 0x2795..=0x2797
        | 0x27b0
        | 0x27bf
        | 0x2b1b..=0x2b1c
        | 0x2b50
        | 0x2b55
        | 0x2e80..=0x303e
        | 0x3041..=0x33ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xa000..=0xa4cf
        | 0xa960..=0xa97f
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe10..=0xfe19
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x16fe0..=0x18cff
        | 0x1b000..=0x1b2ff
        | 0x1f000..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

/// `n word`, with an `s` when `n` is not 1 (`1 error`, `2 errors`).
pub fn count(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// How many findings of one kind a report lists before it folds the rest.
const FOLD_AT: usize = 4;

/// The findings a report prints, given the key of each (its code, its
/// level and its message with the numbers left out, [`fold_key`]): each
/// item is the index of a finding to print and how many later findings
/// with the same key it stands for. A key shared by [`FOLD_AT`] findings
/// or more prints only its first finding; `verbose` prints them all.
pub fn fold(keys: &[String], verbose: bool) -> Vec<(usize, usize)> {
    let mut first: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut size = vec![0usize; keys.len()];
    for (index, key) in keys.iter().enumerate() {
        let at = *first.entry(key.as_str()).or_insert(index);
        size[at] += 1;
    }
    keys.iter()
        .enumerate()
        .filter_map(|(index, key)| {
            let at = first[key.as_str()];
            let folded = !verbose && size[at] >= FOLD_AT;
            match (at == index, folded) {
                (true, true) => Some((index, size[at] - 1)),
                (true, false) | (false, false) => Some((index, 0)),
                (false, true) => None,
            }
        })
        .collect()
}

/// The key that [`fold`] groups findings by: what is the same in the
/// findings that one cause reports at many places.
pub fn fold_key(code: &str, level: &str, message: &str) -> String {
    let mut key = format!("{code}\0{level}\0");
    let mut digits = false;
    for c in message.chars() {
        if c.is_ascii_digit() {
            if !digits {
                key.push('#');
            }
            digits = true;
        } else {
            key.push(c);
            digits = false;
        }
    }
    key
}

/// The line under a finding that stands for `more` findings like it.
pub fn folded_line(more: usize) -> String {
    format!("  + {more} more with the same code and message (-v lists them)\n")
}

pub fn dash(value: Option<&str>) -> String {
    value.unwrap_or("-").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_document_starts_with_its_schema_version() {
        let plain = versioned(serde_json::json!({ "a": 1 }));
        assert_eq!(plain.to_string(), r#"{"schema_version":1,"a":1}"#);
        let set = versioned(serde_json::json!({ "a": 1, "schema_version": 2 }));
        assert_eq!(set.to_string(), r#"{"schema_version":2,"a":1}"#);
    }

    #[test]
    fn fields_align_their_values_after_the_colon() {
        assert_eq!(
            fields(2, &[("artifact", "/d/x"), ("ccache", "82% hit")]),
            "  artifact: /d/x\n  ccache:   82% hit\n"
        );
        assert_eq!(fields(0, &[("empty", "")]), "empty:\n");
    }

    #[test]
    fn aligned_columns() {
        let mut table = Table::new(&["ID", "STATUS"]);
        table.row(["android14-6.1", "ok"]);
        table.row(["a", "mismatch"]);
        assert_eq!(
            table.render(),
            "ID             STATUS\nandroid14-6.1  ok\na              mismatch\n"
        );
        let mut plain = Table::new(&[]);
        plain.row(["key", "value"]);
        assert_eq!(plain.render(), "key  value\n");
    }

    #[test]
    fn color_follows_the_choice_the_terminal_and_no_color() {
        let set = Some(OsStr::new("1"));
        let empty = Some(OsStr::new(""));
        assert!(colored(ColorChoice::Auto, true, None));
        assert!(colored(ColorChoice::Auto, true, empty));
        assert!(!colored(ColorChoice::Auto, true, set));
        assert!(!colored(ColorChoice::Auto, false, None));
        assert!(colored(ColorChoice::Always, false, set));
        assert!(!colored(ColorChoice::Never, true, None));
        let json = Output::new(true).with_color(ColorChoice::Always);
        assert!(!json.stdout.0 && !json.stderr.0);
        let text = Output::new(false).with_color(ColorChoice::Always);
        assert!(text.stdout.0 && text.stderr.0);
        assert_eq!(Paint(false).level(Level::Warning), "warning");
        assert_eq!(
            Paint(true).level(Level::Error),
            "\u{1b}[1m\u{1b}[31merror\u{1b}[0m"
        );
    }

    #[test]
    fn a_quote_escapes_the_line_and_marks_the_column() {
        let root = std::env::temp_dir().join(format!("lunar-quote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.toml"), "first\r\n\tkey = \"x\u{1b}[2Ky\"\n").unwrap();
        assert_eq!(quote(&root, "a.toml", 1, None), "  1 | first\n");
        // The ESC is column 10; the marker sits under its escape.
        assert_eq!(
            quote(&root, "a.toml", 2, Some(10)),
            "  2 | \tkey = \"x\\u{1b}[2Ky\"\n    | \t        ^\n"
        );
        assert_eq!(quote(&root, "a.toml", 3, None), "");
        assert_eq!(quote(&root, "a.toml", 0, None), "");
        assert_eq!(quote(&root, "missing.toml", 1, None), "");
        // A symbolic link out of the tree is not followed.
        let outside = root.with_extension("outside");
        std::fs::write(&outside, "secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.toml")).unwrap();
        assert_eq!(quote(&root, "link.toml", 1, None), "");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn wrap_breaks_at_spaces_then_inside_words_then_by_columns() {
        assert_eq!(wrap("short", 10), ["short"]);
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(
            wrap("see profiles/gki-android16.toml", 12),
            ["see", "profiles/", "gki-", "android16.", "toml"]
        );
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        // Full-width letters take two columns each.
        assert_eq!(wrap("ＡＢＣＤＥＦ", 5), ["ＡＢ", "ＣＤ", "ＥＦ"]);
        assert_eq!(wrap("", 5), [""]);
        // Spaces inside a line stay; those at a break go.
        assert_eq!(
            wrap("open a  b.toml before continuing", 20),
            ["open a  b.toml", "before continuing"]
        );
        // Wide brackets take two columns, combining accents none.
        assert_eq!(wrap(&"\u{2329}".repeat(4), 4).len(), 2);
        assert_eq!(text_columns("e\u{301}"), 1);
    }

    #[test]
    fn a_table_wider_than_the_terminal_wraps_its_columns_of_words() {
        let mut table = Table::new(&["ID", "SUMMARY", "FILE"]);
        table.row(["a", "one two three four five six seven", "x/y/z.toml"]);
        table.row(["bb", "eight", "z.toml"]);
        assert_eq!(
            table.render_within(0, Some(40)),
            format!(
                "ID  {:<24}  FILE\na   {:<24}  x/y/z.toml\n    six seven\nbb  {:<24}  z.toml\n",
                "SUMMARY", "one two three four five", "eight"
            )
        );
        // Wide enough: as without a width.
        assert_eq!(
            table.render_within(0, Some(80)),
            table.render_within(0, None)
        );
        // The indent counts.
        assert_eq!(
            table.render_within(2, Some(40)).lines().next(),
            Some(format!("  ID  {:<22}  FILE", "SUMMARY").as_str())
        );
        // Too narrow for the words to keep 20 columns: nothing wraps.
        assert_eq!(
            table.render_within(0, Some(30)),
            table.render_within(0, None)
        );
    }

    #[test]
    fn shares_wrap_the_words_and_keep_ids_and_paths() {
        // Words share what the path leaves.
        assert_eq!(
            shares(&[4, 40, 20], &[false, true, false], 60),
            vec![4, 32, 20]
        );
        // Two columns of words: the narrow one keeps its width.
        assert_eq!(
            shares(&[4, 10, 50], &[false, true, true], 50),
            vec![4, 10, 32]
        );
        // Too little room for the words: nothing wraps.
        assert_eq!(
            shares(&[4, 40, 40], &[false, true, false], 60),
            vec![4, 40, 40]
        );
        // No words: nothing wraps.
        assert_eq!(shares(&[30, 40], &[false, false], 32), vec![30, 40]);
    }

    #[test]
    fn values_wrap_under_the_value_column() {
        assert_eq!(
            fields_within(
                2,
                &[
                    ("functions", "alpha, beta, gamma, delta, epsilon, zeta"),
                    ("x", "y")
                ],
                Some(36)
            ),
            "  functions: alpha, beta, gamma,\n             delta, epsilon, zeta\n  x:         y\n"
        );
        // Too little room for the value: one line.
        assert_eq!(
            fields_within(0, &[("key", "a b c d e f g h i j k")], Some(10)),
            "key: a b c d e f g h i j k\n"
        );
    }

    #[test]
    fn findings_with_one_cause_fold_into_a_count() {
        let key = |code: &str, message: &str| fold_key(code, "note", message);
        let keys = vec![
            key("N-UNCHECKED", "1 reference(s) not checked"),
            key("E-REF", "no key a"),
            key("N-UNCHECKED", "12 reference(s) not checked"),
            key("N-UNCHECKED", "3 reference(s) not checked"),
            key("N-UNCHECKED", "1 reference(s) not checked"),
            key("E-REF", "no key b"),
        ];
        assert_eq!(fold(&keys, false), vec![(0, 3), (1, 0), (5, 0)]);
        assert_eq!(
            fold(&keys, true),
            vec![(0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0)]
        );
        // Three of a kind stay as they are.
        assert_eq!(
            fold(&keys[..4], false),
            vec![(0, 0), (1, 0), (2, 0), (3, 0)]
        );
        assert_eq!(count(1, "error"), "1 error");
        assert_eq!(count(0, "note"), "0 notes");
    }

    #[test]
    fn labels_that_start_a_line_are_styled() {
        let text = "note: a\nwarning[plugin.x]: b\n  note: indented\nnotes: no\nhint: c\nhint[x]: no\nerror[]: no\n";
        assert_eq!(Paint::plain().labels(text), text);
        assert_eq!(
            Paint::colored().labels(text),
            format!(
                "{NOTE}note:{NOTE:#} a\n{WARNING}warning[plugin.x]:{WARNING:#} b\n  note: indented\nnotes: no\n{HELP}hint:{HELP:#} c\nhint[x]: no\nerror[]: no\n"
            )
        );
    }

    #[test]
    fn tables_and_fields_align_by_columns_and_escape_their_cells() {
        let mut table = Table::new(&["PATCH", "FILES"]);
        table.row(["补丁.patch", "a.c"]);
        table.row(["b\tc\nd", "e\u{1b}[2J"]);
        assert_eq!(
            table.render(),
            "PATCH       FILES\n补丁.patch  a.c\nb c\\u{a}d   e\\u{1b}[2J\n"
        );
        assert_eq!(
            fields(1, &[("键", "x"), ("key\n", "y\nz")]),
            " 键:       x\n key\\u{a}: y\\u{a}z\n"
        );
        assert_eq!(text_columns("a补🚀✓"), 6);
    }
}
