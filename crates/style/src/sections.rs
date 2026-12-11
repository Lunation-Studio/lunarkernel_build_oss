// SPDX-License-Identifier: Apache-2.0
//! Table placement: dotted keys become nested inline tables (R12), and tables at the
//! root become `[key]` sections (R11). Both rewrites splice original spans.

use std::ops::Range;

use anyhow::{Result, ensure};

use crate::Options;
use crate::order::{entry_end, entry_start};
use crate::rewrite::{Edit, apply, newline, render_value, trivia};
use crate::syntax::{Container, Document, KeyPart, Member, line_start, starts_line};

/// The members at the root whose value is an inline table (R11).
pub(crate) fn root_tables<'d>(document: &'d Document<'_>) -> impl Iterator<Item = &'d Member> {
    document.sections[0]
        .members
        .iter()
        .filter(|member| is_root_table(member))
}

fn is_root_table(member: &Member) -> bool {
    member.key.len() == 1
        && member
            .value
            .container
            .as_ref()
            .is_some_and(|container| container.inline)
}

/// Offsets of every dotted key assignment, including those inside inline tables (R12).
pub(crate) fn dotted_keys(document: &Document<'_>) -> Vec<usize> {
    fn collect(members: &[Member], offsets: &mut Vec<usize>) {
        for member in members {
            if member.key.len() > 1 {
                offsets.push(member.start());
            }
            if let Some(container) = &member.value.container {
                collect(&container.members, offsets);
            }
        }
    }
    let mut offsets = Vec::new();
    for section in &document.sections {
        collect(&section.members, &mut offsets);
    }
    offsets
}

/// One assignment of a dotted group: the key parts still to nest, the value text and
/// the comment lines that were attached above it.
struct Item<'a> {
    parts: &'a [KeyPart],
    value: &'a str,
    comments: Vec<&'a str>,
}

/// Replace the outermost dotted assignments of every table with nested inline tables.
/// Assignments that share a first key part merge at the position of the first one, in
/// written order; the comments above a later one move with it. Dotted keys inside a
/// moved value are left for the next pass, so callers repeat this until none remain.
pub(crate) fn nest_dotted_keys(document: &Document<'_>) -> Result<String> {
    let mut edits = Vec::new();
    for section in &document.sections {
        nest_members(
            document,
            &section.members,
            Scope::Body(section.body.clone()),
            &mut edits,
        );
    }
    apply(document.source, merge_removals(edits))
}

/// Removals may share the blank lines between two removed entries; join them.
fn merge_removals(mut edits: Vec<Edit>) -> Vec<Edit> {
    edits.sort_by_key(|edit| (edit.span.start, edit.span.end));
    let mut merged: Vec<Edit> = Vec::new();
    for edit in edits {
        if let Some(last) = merged.last_mut()
            && last.text.is_empty()
            && edit.text.is_empty()
            && edit.span.start <= last.span.end
        {
            last.span.end = last.span.end.max(edit.span.end);
            continue;
        }
        merged.push(edit);
    }
    merged
}

/// Where a list of members lives: a table body, an inline table or an array.
enum Scope<'c> {
    Body(Range<usize>),
    Inline(&'c Container, usize),
    Array(usize),
}

impl Scope<'_> {
    fn start(&self) -> usize {
        match self {
            Self::Body(body) => body.start,
            Self::Inline(_, start) | Self::Array(start) => *start,
        }
    }
}

fn nest_members(
    document: &Document<'_>,
    members: &[Member],
    scope: Scope<'_>,
    edits: &mut Vec<Edit>,
) {
    let source = document.source;
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    for (index, member) in members.iter().enumerate() {
        if member.key.len() > 1 {
            let name = member.key[0].name.as_str();
            match groups.iter_mut().find(|(group, _)| *group == name) {
                Some((_, indices)) => indices.push(index),
                None => groups.push((name, vec![index])),
            }
        } else if let Some(container) = &member.value.container {
            let start = member.value.span.start + 1;
            let scope = if container.inline {
                Scope::Inline(container, start)
            } else {
                Scope::Array(start)
            };
            nest_members(document, &container.members, scope, edits);
        }
    }
    for (_, indices) in groups {
        let mut items = Vec::new();
        for (position, &index) in indices.iter().enumerate() {
            let member = &members[index];
            let previous = index
                .checked_sub(1)
                .map_or(scope.start(), |previous| members[previous].value.span.end);
            let start = entry_start(source, member, previous);
            items.push(Item {
                parts: &member.key,
                value: &source[member.value.span.clone()],
                comments: if position == 0 {
                    Vec::new()
                } else {
                    comment_lines(document, start..member.start())
                },
            });
            if position > 0 {
                edits.push(Edit {
                    span: removal(source, member, start, &scope),
                    text: String::new(),
                });
            }
        }
        let first = &members[indices[0]];
        edits.push(Edit {
            span: first.start()..first.value.span.end,
            text: render_items(source, items),
        });
    }
}

fn comment_lines<'a>(document: &Document<'a>, span: Range<usize>) -> Vec<&'a str> {
    document
        .comments()
        .filter(|comment| span.start <= comment.start && comment.end <= span.end)
        .map(|comment| &document.source[comment])
        .collect()
}

/// The span of a removed entry from `start` (its attached comments): through its line
/// break in a table body, or through the comma after it in an inline table (TOML 1.1
/// accepts the comma that may be left before the brace). When the entry fills whole
/// lines, the blank lines next to it go too where they would otherwise double a gap or
/// end the table.
fn removal(source: &str, member: &Member, mut start: usize, scope: &Scope<'_>) -> Range<usize> {
    let value_end = member.value.span.end;
    let (mut end, body) = match scope {
        Scope::Array(_) => return start..value_end,
        Scope::Inline(container, body_start) => {
            let end = container
                .commas
                .iter()
                .find(|comma| **comma >= value_end)
                .map_or(value_end, |comma| comma + 1);
            let rest = &source[end..];
            let line = rest.len() - rest.trim_start_matches([' ', '\t', '\r']).len();
            if !starts_line(source, start) || !rest[line..].starts_with('\n') {
                return start..end;
            }
            (
                end + line + 1,
                *body_start..line_start(source, container.close).max(*body_start),
            )
        }
        Scope::Body(body) => {
            let line_end = entry_end(source, member);
            let end = line_end
                + source[line_end..]
                    .find('\n')
                    .map_or(source.len() - line_end, |next| next + 1);
            (end, body.clone())
        }
    };
    let nl = newline(source);
    let blank = format!("{nl}{nl}");
    if start == body.start || source[..start].ends_with(&blank) {
        while end < body.end && source[end..].starts_with(nl) {
            end += nl.len();
        }
    }
    if end >= body.end {
        while start > body.start && source[..start].ends_with(&blank) {
            start -= nl.len();
        }
    }
    start..end.min(body.end).max(start)
}

/// `key = { ... }` with the first entry on the opening line, so that the container pass
/// lays the new table out completely, with each comment above its entry. Entries are
/// separated by commas; the enclosing table adds the comma after the last one.
fn render_items(source: &str, items: Vec<Item<'_>>) -> String {
    let mut groups: Vec<(&str, Vec<Item<'_>>)> = Vec::new();
    for item in items {
        let name = item.parts[0].name.as_str();
        match groups.iter_mut().find(|(group, _)| *group == name) {
            Some((_, group)) => group.push(item),
            None => groups.push((name, vec![item])),
        }
    }
    let nl = newline(source);
    let entries: Vec<String> = groups
        .into_iter()
        .map(|(_, mut group)| {
            let mut entry = String::new();
            for comment in std::mem::take(&mut group[0].comments) {
                entry.push_str(comment);
                entry.push_str(nl);
            }
            entry.push_str(&source[group[0].parts[0].raw.clone()]);
            entry.push_str(" = ");
            if group.len() == 1 && group[0].parts.len() == 1 {
                entry.push_str(group[0].value);
            } else {
                let inner = group
                    .into_iter()
                    .map(|item| Item {
                        parts: &item.parts[1..],
                        ..item
                    })
                    .collect();
                entry.push_str("{ ");
                entry.push_str(&render_items(source, inner));
                entry.push(',');
                entry.push_str(nl);
                entry.push('}');
            }
            entry
        })
        .collect();
    entries.join(&format!(",{nl}"))
}

/// Move every inline table at the root to a `[key]` section in front of the first
/// existing section, in written order, with the comments attached above it. The root
/// keeps its other entries; sections never move, so the result is a fixed point.
pub(crate) fn promote_tables(document: &Document<'_>, options: &Options) -> Result<String> {
    let source = document.source;
    let root = &document.sections[0];
    if !root.members.iter().any(is_root_table) {
        return Ok(source.to_owned());
    }
    let nl = newline(source);
    let mut removals = Vec::new();
    let mut tables = String::new();
    let mut previous = root.body.start;
    for member in &root.members {
        let lower_bound = previous;
        previous = member.value.span.end;
        if !is_root_table(member) {
            continue;
        }
        let start = entry_start(source, member, lower_bound);
        let span = removal(source, member, start, &Scope::Body(root.body.clone()));
        removals.push(Edit {
            span: span.start - root.body.start..span.end - root.body.start,
            text: String::new(),
        });
        let container = member.value.container.as_ref().unwrap();
        tables.push_str(nl);
        tables.push_str(&trivia(document, start..member.start(), ""));
        tables.push('[');
        tables.push_str(&source[member.key[0].raw.clone()]);
        tables.push(']');
        tables.push_str(nl);
        let mut offset = member.value.span.start + 1;
        for child in &container.members {
            tables.push_str(&trivia(document, offset..child.start(), ""));
            tables.push_str(&source[child.start()..child.value.span.start]);
            tables.push_str(&render_value(
                document, child, options, "", false, true, false,
            )?);
            tables.push_str(nl);
            offset = child.value.span.end;
        }
        tables.push_str(&trivia(document, offset..container.close, ""));
    }
    let body = apply(&source[root.body.clone()], merge_removals(removals))?;
    let kept = body.trim_end_matches([' ', '\t', '\r', '\n']);
    let mut output = source[..root.body.start].to_owned();
    if kept.trim_start_matches('\u{feff}').is_empty() {
        output.push_str(kept);
        output.push_str(tables.strip_prefix(nl).unwrap_or(&tables));
    } else {
        output.push_str(kept);
        output.push_str(nl);
        output.push_str(&tables);
    }
    let rest = &source[root.body.end..];
    ensure!(
        rest.is_empty() || starts_line(source, root.body.end),
        "root entries end inside a line"
    );
    // A comment at the end of a moved table must not end up directly above the next
    // header, where it would belong to that table.
    if !rest.is_empty() && !rest.starts_with(nl) {
        output.push_str(nl);
    }
    output.push_str(rest);
    Ok(output)
}
