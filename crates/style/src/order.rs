// SPDX-License-Identifier: Apache-2.0
//! Order entry spans together with their attached comments, within blank groups.

use std::ops::Range;

use anyhow::{Result, ensure};

use crate::Options;
use crate::syntax::{Document, Member, Value, groups, line_start, starts_line};

/// How the entries of one member list are ordered (R7).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The priority keys first, then by key text.
    Sorted,
    /// Written order, except that `title` leads its blank group: a file that
    /// keeps written order does so for the order lunar-core reads, and no
    /// reader takes meaning from where a title stands.
    TitleFirst,
    /// Written order throughout.
    Written,
}

/// The order of a section's entries: written under a protected table header,
/// title first in a file that keeps written order, sorted otherwise.
fn section_order(header: Option<&[crate::syntax::KeyPart]>, options: &Options) -> Order {
    if header.is_some_and(|key| options.keeps_key(key)) {
        Order::Written
    } else if options.keep_order {
        Order::TitleFirst
    } else {
        Order::Sorted
    }
}

fn rank(member: &Member, order: Order, options: &Options) -> (u8, String) {
    match order {
        Order::TitleFirst => {
            let title = matches!(member.key.as_slice(), [part] if part.name == "title");
            (u8::from(!title), String::new())
        }
        _ => key(member, options),
    }
}

fn key(member: &Member, options: &Options) -> (u8, String) {
    let mut parts = Vec::new();
    for part in &member.key {
        parts.push(part.name.as_str());
        // Dotted assignments into a protected table compare equally, so the
        // stable sort retains that table's written order as well.
        if options.keep_order_keys.contains(&part.name) {
            break;
        }
    }
    let text = parts.join(".");
    let priority = match text.as_str() {
        "title" => 0,
        "name" => 1,
        "kind" => 2,
        "kernels" => 3,
        "pattern" => 4,
        _ => 5,
    };
    (priority, text)
}

/// The R7 message for a key out of order in a sorted table.
pub(crate) const SORTED_MESSAGE: &str =
    "order keys: title, name, kind, kernels, pattern, then by key text";
/// The R7 message for a key out of order in a file that keeps written order.
pub(crate) const TITLE_FIRST_MESSAGE: &str =
    "put title first; the file keeps the written order of its other keys";

pub(crate) fn findings(document: &Document<'_>, options: &Options) -> Vec<(usize, &'static str)> {
    let mut findings = Vec::new();
    for section in &document.sections {
        let order = section_order(section.header.as_ref().map(|h| h.key.as_slice()), options);
        check_members(
            document.source,
            &section.members,
            order,
            options,
            &mut findings,
        );
    }
    findings
}

fn check_members(
    source: &str,
    members: &[Member],
    order: Order,
    options: &Options,
    findings: &mut Vec<(usize, &'static str)>,
) {
    if order == Order::Written {
        return;
    }
    for group in groups(source, members) {
        for pair in members[group].windows(2) {
            if rank(&pair[0], order, options) > rank(&pair[1], order, options) {
                let message = if order == Order::TitleFirst {
                    TITLE_FIRST_MESSAGE
                } else {
                    SORTED_MESSAGE
                };
                findings.push((pair[1].start(), message));
            }
        }
    }
    // A file that keeps written order keeps its values as written.
    if order == Order::TitleFirst {
        return;
    }
    for member in members {
        check_value(
            source,
            &member.value,
            options.keeps_key(&member.key),
            options,
            findings,
        );
    }
}

fn check_value(
    source: &str,
    value: &Value,
    keep: bool,
    options: &Options,
    findings: &mut Vec<(usize, &'static str)>,
) {
    let Some(container) = &value.container else {
        return;
    };
    if container.inline {
        let order = if keep { Order::Written } else { Order::Sorted };
        check_members(source, &container.members, order, options, findings);
    } else {
        for member in &container.members {
            check_value(source, &member.value, keep, options, findings);
        }
    }
}

pub(crate) fn sort(document: &Document<'_>, options: &Options) -> Result<String> {
    let source = document.source;
    let mut output = String::new();
    let mut offset = 0;
    for section in &document.sections {
        output.push_str(&source[offset..section.body.start]);
        let order = section_order(section.header.as_ref().map(|h| h.key.as_slice()), options);
        output.push_str(&render_members(
            source,
            &section.members,
            section.body.clone(),
            order,
            options,
        )?);
        offset = section.body.end;
    }
    output.push_str(&source[offset..]);
    Ok(output)
}

/// Include consecutive standalone comment lines immediately above the key.
/// A blank line stops attachment, leaving any earlier comment in place.
pub(crate) fn entry_start(source: &str, member: &Member, lower_bound: usize) -> usize {
    if !starts_line(source, member.start()) {
        return member.start();
    }
    let bom = usize::from(source.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
    let mut start = line_start(source, member.start()).max(bom).max(lower_bound);
    while start > lower_bound && source[..start].ends_with('\n') {
        let previous = line_start(source, start - 1);
        let content = &source[previous..start - 1];
        if previous < lower_bound
            || !content
                .trim_start_matches('\u{feff}')
                .trim_start_matches([' ', '\t'])
                .starts_with('#')
        {
            break;
        }
        start = previous.max(bom);
    }
    start
}

pub(crate) fn entry_end(source: &str, member: &Member) -> usize {
    let end = member.value.span.end;
    let line_end = source[end..]
        .find('\n')
        .map_or(source.len(), |next| end + next);
    // Keep each separator's CRLF bytes in its original slot, including at EOF.
    line_end - usize::from(source[..line_end].ends_with('\r'))
}

fn render_members(
    source: &str,
    members: &[Member],
    span: Range<usize>,
    order: Order,
    options: &Options,
) -> Result<String> {
    if order == Order::Written {
        return Ok(source[span].to_owned());
    }
    let mut blocks = Vec::new();
    let mut lower_bound = span.start;
    for member in members {
        blocks.push(entry_start(source, member, lower_bound)..entry_end(source, member));
        lower_bound = member.value.span.end;
    }
    let mut output = String::new();
    let mut offset = span.start;
    for group in groups(source, members) {
        ensure!(
            offset <= blocks[group.start].start,
            "overlapping entry spans"
        );
        output.push_str(&source[offset..blocks[group.start].start]);
        let mut ordered: Vec<_> = group.clone().collect();
        ordered.sort_by_cached_key(|index| rank(&members[*index], order, options));
        for (slot, index) in group.clone().zip(ordered) {
            let member = &members[index];
            let block = &blocks[index];
            output.push_str(&source[block.start..member.value.span.start]);
            output.push_str(&render_value(
                source,
                &member.value,
                order == Order::TitleFirst || options.keeps_key(&member.key),
                options,
            )?);
            output.push_str(&source[member.value.span.end..block.end]);
            if slot + 1 < group.end {
                ensure!(
                    blocks[slot].end <= blocks[slot + 1].start,
                    "overlapping entry spans"
                );
                output.push_str(&source[blocks[slot].end..blocks[slot + 1].start]);
            }
        }
        offset = blocks[group.end - 1].end;
    }
    output.push_str(&source[offset..span.end]);
    Ok(output)
}

fn render_value(source: &str, value: &Value, keep: bool, options: &Options) -> Result<String> {
    let Some(container) = &value.container else {
        return Ok(source[value.span.clone()].to_owned());
    };
    if keep {
        return Ok(source[value.span.clone()].to_owned());
    }
    if container.inline {
        let body = render_members(
            source,
            &container.members,
            value.span.start + 1..container.close,
            Order::Sorted,
            options,
        )?;
        return Ok(format!("{{{body}}}"));
    }
    let mut output = String::new();
    let mut offset = value.span.start;
    for member in &container.members {
        output.push_str(&source[offset..member.value.span.start]);
        output.push_str(&render_value(source, &member.value, false, options)?);
        offset = member.value.span.end;
    }
    output.push_str(&source[offset..value.span.end]);
    Ok(output)
}
