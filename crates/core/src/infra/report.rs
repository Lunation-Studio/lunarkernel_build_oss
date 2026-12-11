// SPDX-License-Identifier: Apache-2.0
use serde::Serialize;

pub const EXIT_OK: u8 = 0;
pub const EXIT_FAILURE: u8 = 1;
pub const EXIT_KMI: u8 = 2;
pub const EXIT_VERIFY: u8 = 3;
pub const EXIT_CONFIG: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Mismatch,
    Unreachable,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Mismatch => "mismatch",
            Status::Unreachable => "unreachable",
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            Status::Ok => EXIT_OK,
            Status::Mismatch => EXIT_CONFIG,
            Status::Unreachable => EXIT_FAILURE,
        }
    }
}

pub fn overall(statuses: impl IntoIterator<Item = Status>) -> Status {
    let mut result = Status::Ok;
    for status in statuses {
        match status {
            Status::Mismatch => return Status::Mismatch,
            Status::Unreachable => result = Status::Unreachable,
            Status::Ok => {}
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    Ok,
    Mismatch,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub expected: String,
    pub actual: String,
    pub status: ItemStatus,
}

impl CheckItem {
    pub fn compare(name: impl Into<String>, expected: &str, actual: Option<&str>) -> Self {
        let status = if actual == Some(expected) {
            ItemStatus::Ok
        } else {
            ItemStatus::Mismatch
        };
        Self {
            name: name.into(),
            expected: expected.to_string(),
            actual: actual.unwrap_or("missing").to_string(),
            status,
        }
    }

    pub fn mismatch(name: impl Into<String>, expected: &str, actual: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            expected: expected.to_string(),
            actual: actual.into(),
            status: ItemStatus::Mismatch,
        }
    }

    pub fn info(name: impl Into<String>, expected: &str, actual: Option<&str>) -> Self {
        Self {
            name: name.into(),
            expected: expected.to_string(),
            actual: actual.unwrap_or("-").to_string(),
            status: ItemStatus::Info,
        }
    }
}

/// The names an "unknown name" error offers: the first ten, then how many
/// more there are, so that a project with many profiles gets a message that
/// stays readable; the command its hint names lists them all.
pub fn known_names<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> String {
    const SHOWN: usize = 10;
    let names: Vec<S> = names.into_iter().collect();
    let shown: Vec<&str> = names.iter().take(SHOWN).map(AsRef::as_ref).collect();
    match names.len().saturating_sub(SHOWN) {
        0 => shown.join(", "),
        more => format!("{}, and {more} more", shown.join(", ")),
    }
}

/// `text` that a plugin, a vendor or another source outside lunar wrote,
/// for a terminal: control characters other than the tab (C0, DEL, C1)
/// and the bidirectional controls are escaped (`\u{1b}`), so that the
/// text cannot move the cursor, set the title or the clipboard, or reorder
/// what is shown around it.
pub fn display_text(text: &str) -> String {
    escape(text, false)
}

/// [`display_text`] for a message of several lines: the line feed is kept
/// as well, so that a multi-line error stays readable.
pub fn display_lines(text: &str) -> String {
    escape(text, true)
}

/// Whether `c` is a bidirectional control (Unicode `Bidi_Control`): it
/// can reorder or hide the text printed around it.
pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

fn escape(text: &str, lines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let hidden = (c.is_control() && c != '\t' && !(lines && c == '\n')) || is_bidi_control(c);
        if hidden {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_names_list_ten_and_count_the_rest() {
        assert_eq!(known_names(["a", "b"]), "a, b");
        let many: Vec<String> = (0..13).map(|n| format!("p{n}")).collect();
        assert_eq!(
            known_names(&many),
            "p0, p1, p2, p3, p4, p5, p6, p7, p8, p9, and 3 more"
        );
        assert_eq!(known_names(Vec::<String>::new()), "");
    }

    #[test]
    fn mismatch_takes_precedence() {
        assert_eq!(overall([Status::Ok, Status::Ok]), Status::Ok);
        assert_eq!(
            overall([Status::Unreachable, Status::Ok]),
            Status::Unreachable
        );
        assert_eq!(
            overall([Status::Unreachable, Status::Mismatch, Status::Ok]),
            Status::Mismatch
        );
        assert_eq!(overall([Status::Mismatch]).exit_code(), 4);
        assert_eq!(overall([Status::Unreachable]).exit_code(), 1);
    }

    #[test]
    fn a_message_keeps_its_lines_and_nothing_else() {
        assert_eq!(
            display_lines("a\n\u{1b}[2Kb\r\n\u{202e}c"),
            "a\n\\u{1b}[2Kb\\u{d}\n\\u{202e}c"
        );
        // Text escaped once stays as it is.
        let once = display_text("x\u{1b}]0;t\u{7}");
        assert_eq!(display_lines(&once), once);
    }

    #[test]
    fn outside_text_cannot_drive_the_terminal() {
        assert_eq!(
            display_text("\u{1b}]52;c;Y3Vy\u{7}ok\u{1b}[1A\tdone\u{9b}\u{7f}\u{202e}é"),
            "\\u{1b}]52;c;Y3Vy\\u{7}ok\\u{1b}[1A\tdone\\u{9b}\\u{7f}\\u{202e}é"
        );
        assert_eq!(display_text("plain text 中文"), "plain text 中文");
        assert_eq!(
            display_text("a\u{61c}b\u{200e}c\u{200f}d"),
            "a\\u{61c}b\\u{200e}c\\u{200f}d"
        );
    }
}
