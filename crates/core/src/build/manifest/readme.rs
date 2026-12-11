//! The introductory paragraph that supplies a feature's Kconfig help.

use std::borrow::Cow;

fn code_span_end(mut tail: &str, count: usize) -> Option<usize> {
    let len = tail.len();
    while let Some(start) = tail.find('`') {
        let run = &tail[start..];
        tail = run.trim_start_matches('`');
        if run.len() - tail.len() == count {
            return Some(len - tail.len());
        }
    }
    None
}

fn without_comments(
    mut line: &str,
    open: &mut bool,
    code: &mut Option<usize>,
    has_later_closer: impl Fn(usize) -> bool,
) -> String {
    let mut text = String::new();
    loop {
        if *open {
            let Some((_, tail)) = line.split_once("-->") else {
                break;
            };
            *open = false;
            line = tail;
        } else if let Some(count) = *code {
            let Some(end) = code_span_end(line, count) else {
                text.push_str(line);
                break;
            };
            text.push_str(&line[..end]);
            *code = None;
            line = &line[end..];
        } else if let Some(start) = line.find(['`', '<']) {
            let (head, tail) = line.split_at(start);
            let backslashes = head.len() - head.trim_end_matches('\\').len();
            text.push_str(head);
            if let Some(rest) = tail.strip_prefix("<!--") {
                *open = true;
                line = rest;
            } else if tail.starts_with('`') && backslashes.is_multiple_of(2) {
                let rest = tail.trim_start_matches('`');
                let count = tail.len() - rest.len();
                if let Some(end) = code_span_end(rest, count) {
                    text.push_str(&tail[..count + end]);
                    line = &rest[end..];
                } else {
                    text.push_str(&tail[..count]);
                    line = rest;
                    if has_later_closer(count) {
                        *code = Some(count);
                    }
                }
            } else {
                text.push_str(&tail[..1]);
                line = &tail[1..];
            }
        } else {
            text.push_str(line);
            break;
        }
    }
    text
}

fn fence(line: &str) -> Option<(char, usize, &str)> {
    let marker = line.chars().next()?;
    let tail = line.trim_start_matches(marker);
    let count = line.len() - tail.len();
    (matches!(marker, '`' | '~') && count >= 3).then_some((marker, count, tail))
}

fn list_item(line: &str) -> bool {
    let numbered = line.trim_start_matches(|ch: char| ch.is_ascii_digit());
    ["- ", "+ ", "* "]
        .iter()
        .any(|marker| line.starts_with(marker))
        || (numbered.len() < line.len()
            && (numbered.starts_with(". ") || numbered.starts_with(") ")))
}

fn heading(line: &str) -> bool {
    let tail = line.trim_start_matches('#');
    tail != line && (tail.is_empty() || tail.starts_with(' '))
}

fn divider(line: &str) -> bool {
    let mut marks = line.chars().filter(|ch| !ch.is_whitespace());
    let Some(mark @ ('-' | '=' | '*' | '_')) = marks.next() else {
        return false;
    };
    marks.all(|ch| mark == ch)
}

fn table_rule(line: &str) -> bool {
    line.contains('|')
        && line.trim_matches('|').split('|').all(|cell| {
            let dashes = cell.trim().trim_matches(':');
            !dashes.is_empty() && dashes.bytes().all(|byte| byte == b'-')
        })
}

fn close_delimiter(text: &str, opening: char, closing: char) -> Option<usize> {
    let mut depth = 0;
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
        } else if ch == opening {
            depth += 1;
        } else if ch == closing {
            if depth == 0 {
                return Some(index);
            }
            depth -= 1;
        }
    }
    None
}

fn link(text: &str) -> Option<(&str, &str, &str)> {
    let label = text.strip_prefix('[')?;
    let label_end = close_delimiter(label, '[', ']')?;
    let target = label[label_end + 1..].strip_prefix('(')?;
    let target_end = close_delimiter(target, '(', ')')?;
    Some((
        &label[..label_end],
        &target[..target_end],
        &target[target_end + 1..],
    ))
}

/// The line of a bilingual README that holds the Chinese text of the line before it.
fn translation(line: &str) -> bool {
    line.strip_prefix("<sub>")
        .and_then(|rest| rest.strip_suffix("</sub>"))
        .is_some_and(|text| !text.contains("<sub>"))
}

fn render_paragraph(paragraph: &str) -> Option<String> {
    if paragraph.is_empty() {
        return None;
    }
    let rendered = plain(paragraph);
    let trimmed = rendered.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// The first rendered prose paragraph after the H1, with its lines joined by spaces. In a
/// bilingual README, a line wholly in `<sub>` holds the Chinese text and is left out, and so is
/// the `<br>` that ends the English line before it.
pub(super) fn paragraph(readme: &str) -> Option<String> {
    let mut comment = false;
    let mut code = None;
    let mut title = false;
    let mut skipping_list = false;
    let mut skipping_table = false;
    let mut open_fence = None;
    let mut paragraph = String::new();
    let mut lines = readme.trim_start_matches('\u{feff}').lines().peekable();
    while let Some(raw) = lines.next() {
        if let Some((marker, count)) = open_fence {
            if fence(raw.trim_start()).is_some_and(|(ch, len, tail)| {
                ch == marker && len >= count && tail.trim().is_empty()
            }) {
                open_fence = None;
            }
            continue;
        }
        let text = without_comments(raw, &mut comment, &mut code, |count| {
            title
                && !heading(raw.trim())
                && fence(raw.trim()).is_none()
                && lines
                    .clone()
                    .take_while(|next| {
                        let next = next.trim();
                        !next.is_empty()
                            && !heading(next)
                            && !list_item(next)
                            && !divider(next)
                            && !next.starts_with(['>', '|'])
                            && fence(next).is_none()
                    })
                    .any(|next| code_span_end(next, count).is_some())
        });
        let line = text.trim();
        if !title && line.starts_with("# ") && !text.starts_with(['\t', ' ']) {
            title = true;
            continue;
        }
        let heading = heading(line);
        let table_start =
            line.contains('|') && lines.peek().is_some_and(|next| table_rule(next.trim()));
        let list = list_item(line);
        let indented = text.starts_with("    ") || text.starts_with('\t');
        let new_fence = fence(line);
        if !paragraph.is_empty()
            && !indented
            && !line.is_empty()
            && (line.trim_matches('-').is_empty() || line.trim_matches('=').is_empty())
        {
            paragraph.clear();
            code = None;
            continue;
        }
        if !title
            || line.is_empty()
            || heading
            || list
            || divider(line)
            || indented
            || table_start
            || line.starts_with('|')
            || line.starts_with('>')
            || new_fence.is_some()
        {
            if let Some(rendered) = render_paragraph(&paragraph) {
                return Some(rendered);
            }
            paragraph.clear();
            code = None;
            if let Some((marker, count, _)) = new_fence {
                open_fence = Some((marker, count));
            }
            if line.is_empty() || heading {
                skipping_list = false;
                skipping_table = false;
            }
            skipping_list |= list;
            skipping_table |= table_start;
            continue;
        }
        if skipping_list || (skipping_table && line.contains('|')) {
            continue;
        }
        skipping_table = false;
        if translation(line) {
            continue;
        }
        let line = line.strip_suffix("<br>").map_or(line, str::trim_end);
        if !paragraph.is_empty() {
            paragraph.push(' ');
        }
        paragraph.push_str(line);
    }
    render_paragraph(&paragraph)
}

/// Kconfig help from a rendered README paragraph.
pub(super) fn help(paragraph: &str) -> String {
    format!("{paragraph}\n\nIf unsure, say N.")
}

fn plain(mut text: &str) -> Cow<'_, str> {
    let Some(first) = text.find(['[', '`', '*', '_', '~']) else {
        return Cow::Borrowed(text);
    };
    let mut plain = text[..first].to_string();
    text = &text[first..];
    while let Some(ch) = text.chars().next() {
        if ch == '['
            && let Some((label, _, tail)) = link(text)
        {
            plain.push_str(&self::plain(label));
            text = tail;
            continue;
        }
        if ch == '`' {
            let count = text.len() - text.trim_start_matches('`').len();
            let tail = &text[count..];
            let end = count + code_span_end(tail, count).unwrap_or(0);
            plain.push_str(&text[..end]);
            text = &text[end..];
            continue;
        }
        if matches!(ch, '*' | '_' | '~') {
            let count = text.len() - text.trim_start_matches(ch).len();
            let (mark, tail) = text.split_at(count);
            let in_word = ch == '_' && plain.ends_with(char::is_alphanumeric);
            if !in_word
                && (ch != '~' || count == 2)
                && !tail.starts_with(char::is_whitespace)
                && let Some(end) = tail
                    .find(mark)
                    .filter(|end| *end != 0 && !tail[..*end].ends_with(char::is_whitespace))
            {
                plain.push_str(&self::plain(&tail[..end]));
                text = &tail[end + count..];
                continue;
            }
            plain.push_str(mark);
            text = tail;
            continue;
        }
        plain.push(ch);
        text = &text[ch.len_utf8()..];
    }
    Cow::Owned(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_prose_skips_markdown_blocks() {
        let md = "<!--\n# Fake title\nFake prose.\n-->\n# Title\n\n## Heading\n\n1. A list\n   With more text.\n\n```markdown\nFake prose.\n```\n\n~~~\nMore fake prose.\n~~~\n\nColumn | Column\n-------|-----\nfirst | second\n\n    A code block.\n\nFirst line,\nsecond line.\n\nNext paragraph.\n";
        assert_eq!(paragraph(md).as_deref(), Some("First line, second line."));
    }

    #[test]
    fn bilingual_paragraphs_keep_only_the_english_text() {
        let readme = "# Title \u{b7} \u{6807}\u{9898}\n\nFirst line,\nsecond line.<br>\n<sub>\u{4e2d}\u{6587}</sub>\n\nNext.<br>\n<sub>\u{4e0b}</sub>\n";
        assert_eq!(
            paragraph(readme).as_deref(),
            Some("First line, second line.")
        );
        assert_eq!(
            paragraph("# Title\n\n<sub>\u{4e2d}\u{6587}</sub>\n\nText.<br>\n").as_deref(),
            Some("Text.")
        );
        assert_eq!(
            paragraph("# Title\n\nUse <sub>x</sub> here.\n").as_deref(),
            Some("Use <sub>x</sub> here.")
        );
    }

    #[test]
    fn a_title_and_prose_are_both_required() {
        for text in [
            "",
            "Prose with no title.",
            "# Title\n\n| A table |\n",
            "# Title\n\n<!-- Hidden. -->",
            "# Title\n\n* A list.\n",
        ] {
            assert_eq!(paragraph(text), None, "{text}");
        }
    }

    #[test]
    fn setext_headings_are_not_prose() {
        assert_eq!(
            paragraph("# Title\n\nHeading\n=======\n\nSubheading\n----------\n\nMain text.")
                .as_deref(),
            Some("Main text.")
        );
    }

    #[test]
    fn rendering_keeps_code_and_link_labels() {
        assert_eq!(
            plain(
                "Use **this** [*guide*](https://example.test/a_(b)) and `use_[this](as-is)` with some_name."
            ),
            "Use this guide and `use_[this](as-is)` with some_name."
        );
        assert_eq!(
            plain("See [this] and [data[1]](./data.md)."),
            "See [this] and data[1]."
        );
    }

    #[test]
    fn help_trims_link_labels_and_skips_empty_prose() {
        let readme = "# Title\n\n[ ](guide.md)\n\n[](guide.md) Enables tracing. [](guide.md)\n";
        assert_eq!(
            paragraph(readme).as_deref().map(help).as_deref(),
            Some("Enables tracing.\n\nIf unsure, say N.")
        );
        assert_eq!(paragraph("# Title\n\n[](guide.md)"), None);
    }

    #[test]
    fn comment_markers_in_code_spans_stay_in_prose() {
        let readme = "# Title\n\nRecognizes `<!--` in templates. <!-- Omit this. --> More text.";
        assert_eq!(
            paragraph(readme).as_deref(),
            Some("Recognizes `<!--` in templates.  More text.")
        );
        assert_eq!(
            paragraph("# Title\n\nUse ``<em> <!--\n`x` -->`` in examples.").as_deref(),
            Some("Use ``<em> <!-- `x` -->`` in examples.")
        );
        assert_eq!(
            paragraph("# Title\n\nA literal ` before <!-- removed --> text.").as_deref(),
            Some("A literal ` before  text.")
        );
    }
}
