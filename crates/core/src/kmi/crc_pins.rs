// SPDX-License-Identifier: Apache-2.0
//! The CRC pin golden of a feature, `abi/crc-pins.txt`: one line per distinct
//! (symbol, CRC) pair that the feature's C sources pin with
//! `ANDROID_KABI_CRC_PIN(<symbol>, <crc>)`, as `<crc>\t<symbol>\t<reviewed>`, sorted by
//! symbol and then CRC. `reviewed` is the day a person last checked that the pin still
//! holds. `lunar vendor bless` writes the file; `lunar vendor check` compares it with the
//! sources and a build with the kABI rules of the compiled objects. A feature without
//! pins has no file.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::build::manifest::check::{CrcPinSite, crc_pins_in};
use crate::source::version::Date;

/// The golden, relative to the feature directory.
pub const FILE: &str = "abi/crc-pins.txt";
/// The first line of the golden, after `# `.
pub const MARKER: &str = crate::generated_marker!("run \"lunar vendor bless\" to regenerate");

/// A pinned CRC: the export and the CRC it keeps.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pin {
    pub symbol: String,
    /// `0x` and eight lowercase hex digits.
    pub crc: String,
}

/// One line of the golden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenLine {
    pub pin: Pin,
    pub reviewed: Date,
    /// The 1-based line in the file.
    pub line: usize,
}

/// The lines of a golden, and what is wrong with the others as (line, message).
pub type Parsed = (Vec<GoldenLine>, Vec<(usize, String)>);

/// The rows of the golden `text`, every row with its fields valid, in file order and
/// duplicates included, and what is wrong with the other lines as (line, message). Blank
/// lines and `#` lines are not rows.
fn rows(text: &str) -> Parsed {
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        if raw.trim().is_empty() || raw.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = raw.split('\t').collect();
        let [crc, symbol, reviewed] = fields[..] else {
            errors.push((
                number,
                format!("{raw:?} is not <crc><TAB><symbol><TAB><reviewed YYYY-MM-DD>"),
            ));
            continue;
        };
        if !crate::allow::is_crc(crc) {
            errors.push((
                number,
                format!("CRC {crc:?} is not 0x and eight lowercase hex digits"),
            ));
            continue;
        }
        if !is_symbol(symbol) {
            errors.push((number, format!("{symbol:?} is not a symbol name")));
            continue;
        }
        let Ok(reviewed) = reviewed.parse::<Date>() else {
            errors.push((
                number,
                format!("reviewed {reviewed:?} is not a date YYYY-MM-DD"),
            ));
            continue;
        };
        lines.push(GoldenLine {
            pin: Pin {
                symbol: symbol.to_string(),
                crc: crc.to_string(),
            },
            reviewed,
            line: number,
        });
    }
    (lines, errors)
}

/// The lines of the golden `text`, and what is wrong with the others as (line,
/// message). The golden is laid out as `lunar vendor bless` writes it ([`render`]): the
/// generated header `# ` [`MARKER`] as the first line, then one row per pair, sorted by
/// symbol and then CRC, each pair once, and no other line.
pub fn parse(text: &str) -> Parsed {
    let (rows, mut errors) = rows(text);
    let header = format!("# {MARKER}");
    if text.lines().next() != Some(header.as_str()) {
        errors.push((
            1,
            format!("the first line is not the generated header {header:?}"),
        ));
    }
    for (index, raw) in text.lines().enumerate().skip(1) {
        if raw.trim().is_empty() || raw.starts_with('#') {
            errors.push((
                index + 1,
                format!("{raw:?} is not a row; the golden holds the header and its rows only"),
            ));
        }
    }
    let mut lines: Vec<GoldenLine> = Vec::with_capacity(rows.len());
    for row in rows {
        match lines.last() {
            Some(last) if last.pin == row.pin => errors.push((
                row.line,
                format!("{} {} is listed twice", row.pin.symbol, row.pin.crc),
            )),
            Some(last) if row.pin < last.pin => {
                errors.push((
                    row.line,
                    format!(
                        "{} {} is out of order; rows are sorted by symbol and then CRC",
                        row.pin.symbol, row.pin.crc
                    ),
                ));
                if !lines.iter().any(|l| l.pin == row.pin) {
                    lines.push(row);
                }
            }
            _ => lines.push(row),
        }
    }
    errors.sort();
    (lines, errors)
}

/// The review date of every pair of the golden `text`, for `lunar vendor bless`. bless
/// reads the golden as the check does ([`parse`]) and refuses it on any error as (line,
/// message): it cannot tell what a line it would drop or reorder meant, such as a row
/// behind a `#` or a pair listed twice, and would give such a pair today's date.
pub fn review_dates(text: &str) -> Result<BTreeMap<Pin, Date>, Vec<(usize, String)>> {
    let (lines, errors) = parse(text);
    if errors.is_empty() {
        Ok(lines
            .into_iter()
            .map(|line| (line.pin, line.reviewed))
            .collect())
    } else {
        Err(errors)
    }
}

fn is_symbol(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// The text of the golden for `pins` with their review dates; `None` for no pins, which
/// have no file.
pub fn render(pins: &BTreeMap<Pin, Date>) -> Option<String> {
    if pins.is_empty() {
        return None;
    }
    let mut text = format!("# {MARKER}\n");
    for (pin, reviewed) in pins {
        text.push_str(&format!("{}\t{}\t{reviewed}\n", pin.crc, pin.symbol));
    }
    Some(text)
}

/// The `.c` and `.h` files below `dir` of the feature directory `root`, outside
/// `root/patches/`, as (path relative to `root`, path) in name order. Symbolic links are
/// not followed.
pub(crate) fn c_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if dir == root && entry.file_name() == "patches" {
                continue;
            }
            c_files(root, &path, out)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "c" || ext == "h") {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            out.push((relative, path));
        }
    }
    Ok(())
}

/// Every pin of the C sources and headers of the feature directory `dir` (outside
/// `patches/`), with the file relative to `dir`, in file and line order.
pub(crate) fn scan_dir(dir: &Path) -> Result<Vec<(String, CrcPinSite)>> {
    let mut files = Vec::new();
    c_files(dir, dir, &mut files)?;
    let mut out = Vec::new();
    for (relative, path) in files {
        let text =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        out.extend(
            crc_pins_in(&text)
                .into_iter()
                .map(|site| (relative.clone(), site)),
        );
    }
    Ok(out)
}

/// The golden of the feature directory `dir`: `Ok(None)` without a file, `Err` for a
/// file that cannot be read or has a malformed line.
pub fn read(dir: &Path) -> Result<Option<Vec<GoldenLine>>> {
    let path = dir.join(FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let (lines, errors) = parse(&text);
    if let Some((line, message)) = errors.first() {
        anyhow::bail!("{}:{line}: {message}", path.display());
    }
    Ok(Some(lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(text: &str) -> Date {
        text.parse().unwrap()
    }

    #[test]
    fn the_golden_round_trips_sorted_by_symbol_and_value() {
        let mut pins = BTreeMap::new();
        for (symbol, crc, reviewed) in [
            ("waltgov_cam_cpu", "0xb5fb75e5", "2026-11-21"),
            ("waltgov_cam_cpu", "0xb21c3e33", "2026-11-22"),
            ("__traceiter_a", "0xd54a8c9e", "2026-11-21"),
        ] {
            pins.insert(
                Pin {
                    symbol: symbol.to_string(),
                    crc: crc.to_string(),
                },
                date(reviewed),
            );
        }
        let text = render(&pins).unwrap();
        assert_eq!(
            text,
            "# @generated by lunar. Do not edit; run \"lunar vendor bless\" to regenerate.\n\
             0xd54a8c9e\t__traceiter_a\t2026-11-21\n\
             0xb21c3e33\twaltgov_cam_cpu\t2026-11-22\n\
             0xb5fb75e5\twaltgov_cam_cpu\t2026-11-21\n"
        );
        let (lines, errors) = parse(&text);
        assert!(errors.is_empty(), "{errors:?}");
        let back: BTreeMap<Pin, Date> = lines.into_iter().map(|l| (l.pin, l.reviewed)).collect();
        assert_eq!(back, pins);
        assert_eq!(render(&BTreeMap::new()), None);
    }

    #[test]
    fn malformed_lines_are_reported_with_their_number() {
        let (lines, errors) = parse(&format!(
            "# {MARKER}\n0x00000001\ta\t2026-11-21\n0x1\tb\t2026-11-21\n0x00000002 c 2026-11-21\n\
             0x00000003\t1d\t2026-11-21\n0x00000004\te\tyesterday\n0x00000001\ta\t2026-11-22\n",
        ));
        assert_eq!(lines.len(), 1);
        let numbers: Vec<usize> = errors.iter().map(|(n, _)| *n).collect();
        assert_eq!(numbers, [3, 4, 5, 6, 7], "{errors:?}");
    }

    #[test]
    fn the_golden_has_the_header_and_its_rows_in_order() {
        let header = format!("# {MARKER}\n");
        let numbers =
            |text: &str| -> Vec<usize> { parse(text).1.iter().map(|(n, _)| *n).collect() };
        let a = "0x00000001\ta\t2026-11-21\n";
        let b = "0x00000002\tb\t2026-11-21\n";
        let b2 = "0x00000003\tb\t2026-11-21\n";
        assert!(numbers(&format!("{header}{a}{b}{b2}")).is_empty());
        // No header, another header, a comment or a blank line among the rows.
        assert_eq!(numbers(&format!("{a}{b}")), [1]);
        assert_eq!(numbers(&format!("# header\n{a}{b}")), [1]);
        assert_eq!(numbers(&format!("{header}{a}# note\n\n{b}")), [3, 4]);
        // Rows out of order, by symbol or by CRC, and a row listed twice.
        assert_eq!(numbers(&format!("{header}{b}{a}")), [3]);
        assert_eq!(numbers(&format!("{header}{a}{b2}{b}")), [4]);
        assert_eq!(numbers(&format!("{header}{a}{a}{b}")), [3]);
        let (lines, _) = parse(&format!("{header}{b}{a}"));
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn review_dates_refuse_what_bless_cannot_decide() {
        let header = format!("# {MARKER}\n");
        let (a, b) = ("0x00000001\ta\t2026-11-21\n", "0x00000002\tb\t2026-11-22\n");
        let dates = review_dates(&format!("{header}{a}{b}")).unwrap();
        assert_eq!(dates.len(), 2);
        // Whatever the check refuses: no header, rows out of order, a row twice, a date
        // that does not parse, one pair with two dates, a row behind a `#`.
        for (text, line, needle) in [
            (
                format!("{a}{b}"),
                1,
                "the first line is not the generated header",
            ),
            (format!("{header}{b}{a}"), 3, "a 0x00000001 is out of order"),
            (
                format!("{header}{a}{a}{b}"),
                3,
                "a 0x00000001 is listed twice",
            ),
            (
                format!("{header}{a}0x00000002\tb\t2026-13-45\n"),
                3,
                "reviewed \"2026-13-45\" is not a date",
            ),
            (
                format!("{header}{a}0x00000001\ta\t2026-11-22\n{b}"),
                3,
                "a 0x00000001 is listed twice",
            ),
            (format!("{header}# {a}{b}"), 2, "is not a row"),
        ] {
            let errors = review_dates(&text).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|(at, message)| *at == line && message.contains(needle)),
                "{text:?}: {errors:?}"
            );
        }
    }
}
