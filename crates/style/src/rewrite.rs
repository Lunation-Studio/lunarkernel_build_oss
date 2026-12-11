// SPDX-License-Identifier: Apache-2.0
//! Rewrites splice original spans; only punctuation and layout are generated.

use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::{Result, ensure};

use crate::syntax::{Document, KeyPart, Member, Value, indentation, line_start, starts_line};
use crate::{Options, has_expanded_layout, quote_replacement};

pub(crate) struct Edit {
    pub span: Range<usize>,
    pub text: String,
}

pub(crate) fn apply(source: &str, mut edits: Vec<Edit>) -> Result<String> {
    edits.sort_by_key(|edit| (edit.span.start, edit.span.end));
    let mut output = String::new();
    let mut offset = 0;
    for edit in edits {
        ensure!(offset <= edit.span.start, "overlapping rewrite spans");
        output.push_str(&source[offset..edit.span.start]);
        output.push_str(&edit.text);
        offset = edit.span.end;
    }
    output.push_str(&source[offset..]);
    Ok(output)
}

pub(crate) fn move_comments(document: &Document<'_>) -> Result<String> {
    let source = document.source;
    let mut edits = Vec::new();
    let mut insertions: BTreeMap<usize, String> = BTreeMap::new();
    for comment in document.comments() {
        if starts_line(source, comment.start) {
            continue;
        }
        let mut anchor = (0, false);
        for section in &document.sections {
            if let Some(header) = &section.header {
                if header.span.start < comment.start {
                    anchor = (header.span.start, false);
                } else {
                    break;
                }
            }
            for member in &section.members {
                if member.start() < comment.start {
                    anchor = comment_anchor(member, comment.start);
                } else {
                    break;
                }
            }
        }
        let (anchor, after_array_open) = anchor;
        let indent = indentation(source, anchor);
        let start = source[..comment.start].trim_end_matches([' ', '\t']).len();
        if after_array_open {
            edits.push(Edit {
                span: start..comment.end,
                text: format!("{}{indent}  {}", newline(source), &source[comment]),
            });
            continue;
        }
        let at_start = starts_line(source, anchor);
        let insertion = if at_start {
            let start = line_start(source, anchor);
            if start == 0 && source.starts_with('\u{feff}') {
                '\u{feff}'.len_utf8()
            } else {
                start
            }
        } else {
            anchor
        };
        let text = insertions.entry(insertion).or_default();
        if !at_start && text.is_empty() {
            text.push_str(newline(source));
        }
        text.push_str(indent);
        text.push_str(&source[comment.clone()]);
        text.push_str(newline(source));
        if !at_start {
            text.push_str(indent);
        }
        edits.push(Edit {
            span: start..comment.end,
            text: String::new(),
        });
    }
    edits.extend(insertions.into_iter().map(|(offset, text)| Edit {
        span: offset..offset,
        text,
    }));
    apply(source, edits)
}

fn comment_anchor(member: &Member, offset: usize) -> (usize, bool) {
    if offset < member.value.span.end
        && let Some(container) = &member.value.container
    {
        if let Some(child) = container
            .members
            .iter()
            .rev()
            .find(|child| child.start() < offset)
        {
            return comment_anchor(child, offset);
        }
        if !container.inline {
            return (member.start(), true);
        }
    }
    (member.start(), false)
}

pub(crate) fn format_scalars(document: &Document<'_>) -> Result<String> {
    fn collect(source: &str, members: &[Member], edits: &mut Vec<Edit>) {
        for member in members {
            let value = &member.value;
            if let Some(container) = &value.container {
                collect(source, &container.members, edits);
            } else {
                let raw = &source[value.span.clone()];
                if let Some(text) = quote_replacement(raw)
                    .or_else(|| raw.starts_with("0x").then(|| raw.to_ascii_lowercase()))
                {
                    edits.push(Edit {
                        span: value.span.clone(),
                        text,
                    });
                }
            }
        }
    }
    let mut edits = Vec::new();
    for section in &document.sections {
        collect(document.source, &section.members, &mut edits);
    }
    apply(document.source, edits)
}

pub(crate) fn format_containers(document: &Document<'_>, options: &Options) -> Result<String> {
    let mut edits = Vec::new();
    for section in &document.sections {
        for member in &section.members {
            edits.push(Edit {
                span: member.value.span.clone(),
                text: render_value(
                    document,
                    member,
                    options,
                    indentation(document.source, member.start()),
                    false,
                    false,
                    false,
                )?,
            });
        }
    }
    apply(document.source, edits)
}

const R9: (&str, &str) = (
    "R9",
    "use a compact empty or short singleton array, or expand it with one element per line and trailing commas (inline_array_keys may stay compact)",
);

pub(crate) enum Layout {
    Keep,
    Compact(String),
    Expanded((&'static str, &'static str)),
}

impl Layout {
    pub(crate) fn finding(
        &self,
        source: &str,
        value: &Value,
    ) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Compact(text) if *text != source[value.span.clone()] => Some(R9),
            Self::Expanded(rule) if !has_expanded_layout(source, value) => Some(*rule),
            _ => None,
        }
    }
}

pub(crate) fn layout(
    document: &Document<'_>,
    member: &Member,
    options: &Options,
    indent: &str,
    nested: bool,
    inside_array_table: bool,
) -> Layout {
    let value = &member.value;
    let Some(container) = &value.container else {
        return Layout::Keep;
    };
    if container.inline {
        return if container.members.is_empty() {
            Layout::Keep
        } else {
            Layout::Expanded((
                "R1",
                "expand inline tables with one entry per line and trailing commas",
            ))
        };
    }
    if inside_array_table && !container.members.is_empty() {
        return Layout::Expanded((
            "R1c",
            "expand nonempty arrays inside array inline tables with one element per line and trailing commas",
        ));
    }
    if contains_inline_table(value) {
        return Layout::Expanded((
            "R1b",
            "expand arrays containing inline tables with one element per line and trailing commas",
        ));
    }
    let allow_multiple = member
        .key
        .last()
        .is_some_and(|key| options.inline_array_keys.contains(&key.name));
    if (container.members.len() < 2 || allow_multiple)
        && !document
            .comments()
            .any(|comment| value.span.contains(&comment.start))
    {
        let mut text = String::new();
        let source = document.source;
        let prefix = member.key.last().map_or(0, |key| {
            source[member.start()..key.raw.end].chars().count() + 3
        });
        if flatten(source, value, allow_multiple, &mut text)
            && (container.members.is_empty()
                || indent.chars().count() + prefix + text.chars().count() + usize::from(nested)
                    <= 100)
        {
            return Layout::Compact(text);
        }
    }
    Layout::Expanded(R9)
}

fn contains_inline_table(value: &Value) -> bool {
    value.container.as_ref().is_some_and(|container| {
        container.inline
            || container
                .members
                .iter()
                .any(|member| contains_inline_table(&member.value))
    })
}

fn flatten(source: &str, value: &Value, allow_multiple: bool, output: &mut String) -> bool {
    let Some(container) = &value.container else {
        let raw = &source[value.span.clone()];
        if raw.contains('\n') {
            return false;
        }
        output.push_str(raw);
        return true;
    };
    if !allow_multiple && container.members.len() > 1 {
        return false;
    }
    output.push('[');
    for (index, member) in container.members.iter().enumerate() {
        if index != 0 {
            output.push_str(", ");
        }
        if !flatten(source, &member.value, false, output) {
            return false;
        }
    }
    output.push(']');
    true
}

pub(crate) fn render_value(
    document: &Document<'_>,
    member: &Member,
    options: &Options,
    indent: &str,
    nested: bool,
    reindent: bool,
    inside_array_table: bool,
) -> Result<String> {
    let source = document.source;
    let value = &member.value;
    let Some(container) = &value.container else {
        return Ok(source[value.span.clone()].to_owned());
    };
    let inside_array_table =
        inside_array_table || nested && member.key.is_empty() && container.inline;
    let expanded = match layout(
        document,
        member,
        options,
        indent,
        nested,
        inside_array_table,
    ) {
        Layout::Compact(text) => return Ok(text),
        Layout::Expanded(_) => reindent || !has_expanded_layout(source, value),
        Layout::Keep => reindent && source[value.span.clone()].contains('\n'),
    };
    if !expanded {
        let mut edits = Vec::new();
        for member in &container.members {
            let rendered = render_value(
                document,
                member,
                options,
                indentation(source, member.start()),
                true,
                false,
                inside_array_table,
            )?;
            edits.push(Edit {
                span: member.value.span.start - value.span.start
                    ..member.value.span.end - value.span.start,
                text: rendered,
            });
        }
        return apply(&source[value.span.clone()], edits);
    }
    let nl = newline(source);
    let child_indent = format!("{indent}  ");
    let mut output = if container.inline { "{" } else { "[" }.to_owned();
    output.push_str(nl);
    let mut offset = value.span.start + 1;
    for member in &container.members {
        output.push_str(&trivia(document, offset..member.start(), &child_indent));
        output.push_str(&child_indent);
        output.push_str(&source[member.start()..member.value.span.start]);
        output.push_str(&render_value(
            document,
            member,
            options,
            &child_indent,
            true,
            true,
            inside_array_table,
        )?);
        output.push(',');
        output.push_str(nl);
        offset = member.value.span.end;
    }
    output.push_str(&trivia(document, offset..container.close, &child_indent));
    output.push_str(indent);
    output.push(if container.inline { '}' } else { ']' });
    Ok(output)
}

/// Line starts that need a blank line above them: the first line of each table
/// header together with the comment lines directly above it, unless it starts the
/// document.
pub(crate) fn table_gaps(document: &Document<'_>) -> Vec<usize> {
    let source = document.source;
    let comment_lines: Vec<usize> = document
        .comments()
        .filter(|comment| starts_line(source, comment.start))
        .map(|comment| line_start(source, comment.start))
        .collect();
    let mut gaps = Vec::new();
    for section in &document.sections {
        let Some(header) = &section.header else {
            continue;
        };
        let mut start = line_start(source, header.span.start);
        while start > 0 {
            let above = line_start(source, start - 1);
            if !comment_lines.contains(&above) {
                break;
            }
            start = above;
        }
        if start == 0 {
            continue;
        }
        let above = line_start(source, start - 1);
        if !source[above..start].trim().is_empty() {
            gaps.push(start);
        }
    }
    gaps
}

/// R10: insert a blank line above each table that lacks one.
pub(crate) fn separate_tables(document: &Document<'_>) -> Result<String> {
    let newline = newline(document.source);
    let edits = table_gaps(document)
        .into_iter()
        .map(|offset| Edit {
            span: offset..offset,
            text: newline.to_owned(),
        })
        .collect();
    apply(document.source, edits)
}

pub(crate) fn newline(source: &str) -> &'static str {
    if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Copy comment tokens and blank lines from a punctuation/whitespace gap.
/// Counting separator newlines separately avoids growing gaps on repeated fixes.
pub(crate) fn trivia(document: &Document<'_>, span: Range<usize>, indent: &str) -> String {
    let mut output = String::new();
    let mut offset = span.start;
    for comment in document
        .comments()
        .filter(|comment| span.start <= comment.start && comment.end <= span.end)
    {
        blank_lines(document.source, offset..comment.start, &mut output);
        output.push_str(indent);
        output.push_str(&document.source[comment.clone()]);
        output.push_str(newline(document.source));
        offset = comment.end;
    }
    blank_lines(document.source, offset..span.end, &mut output);
    output
}

fn blank_lines(source: &str, span: Range<usize>, output: &mut String) {
    let separator = usize::from(!starts_line(source, span.start));
    let count = source[span].bytes().filter(|byte| *byte == b'\n').count();
    for _ in separator..count {
        output.push_str(newline(source));
    }
}

#[derive(Default)]
struct Table {
    section: Option<usize>,
    first_section: usize,
    children: Vec<Child>,
}

struct Child {
    key: KeyPart,
    tables: Vec<usize>,
    array: bool,
}

struct Tables<'a, 's> {
    document: &'a Document<'s>,
    nodes: Vec<Table>,
}

impl<'a, 's> Tables<'a, 's> {
    fn new(document: &'a Document<'s>) -> Result<Self> {
        let mut tree = Self {
            document,
            nodes: vec![Table {
                section: Some(0),
                ..Table::default()
            }],
        };
        for (index, section) in document.sections.iter().enumerate().skip(1) {
            let header = section.header.as_ref().unwrap();
            let mut table = 0;
            for (depth, key) in header.key.iter().enumerate() {
                let array = header.array && depth + 1 == header.key.len();
                let child = tree.nodes[table]
                    .children
                    .iter()
                    .position(|child| child.key.name == key.name);
                let child = child.unwrap_or_else(|| {
                    let node = tree.nodes.len();
                    tree.nodes.push(Table {
                        first_section: index,
                        ..Table::default()
                    });
                    tree.nodes[table].children.push(Child {
                        key: key.clone(),
                        tables: vec![node],
                        array,
                    });
                    tree.nodes[table].children.len() - 1
                });
                if array && tree.nodes[table].children[child].tables.len() == 1 {
                    let existing = tree.nodes[table].children[child].tables[0];
                    if tree.nodes[existing].section.is_some() {
                        tree.append_array_element(table, child, index);
                    }
                } else if array {
                    tree.append_array_element(table, child, index);
                }
                table = *tree.nodes[table].children[child].tables.last().unwrap();
            }
            ensure!(
                tree.nodes[table].section.is_none(),
                "duplicate table section"
            );
            tree.nodes[table].section = Some(index);
        }
        Ok(tree)
    }

    fn append_array_element(&mut self, table: usize, child: usize, index: usize) {
        let node = self.nodes.len();
        self.nodes.push(Table {
            first_section: index,
            ..Table::default()
        });
        self.nodes[table].children[child].tables.push(node);
    }

    fn occupied(&self, table: usize) -> Vec<Vec<String>> {
        self.nodes[table]
            .section
            .into_iter()
            .flat_map(|section| &self.document.sections[section].members)
            .filter(|member| member.key.len() > 1)
            .map(|member| member.key.iter().map(|part| part.name.clone()).collect())
            .collect()
    }

    fn additions(
        &self,
        table: usize,
        indent: &str,
        prefix: &str,
        occupied: &[Vec<String>],
        emitted_gaps: &mut [bool],
    ) -> Result<Vec<String>> {
        let mut entries = Vec::new();
        for child in &self.nodes[table].children {
            let key = format!("{prefix}{}", &self.document.source[child.key.raw.clone()]);
            let overlaps: Vec<_> = occupied
                .iter()
                .filter(|path| path.first() == Some(&child.key.name))
                .map(|path| path[1..].to_vec())
                .collect();
            if !overlaps.is_empty() {
                ensure!(!child.array, "array conflicts with an existing dotted key");
                let nested = child.tables[0];
                ensure!(
                    self.nodes[nested].section.is_none(),
                    "table conflicts with an existing dotted key"
                );
                entries.extend(self.additions(
                    nested,
                    indent,
                    &format!("{key}."),
                    &overlaps,
                    emitted_gaps,
                )?);
            } else {
                entries.push(self.entry(child, indent, &key, emitted_gaps)?);
            }
        }
        Ok(entries)
    }

    /// An implicit parent and its first descendant can refer to the same
    /// section. Emit that section's separator only at the outermost destination.
    fn section_gap(&self, index: usize, emitted_gaps: &mut [bool]) -> String {
        if std::mem::replace(&mut emitted_gaps[index], true) {
            return String::new();
        }
        trivia(self.document, self.document.sections[index].gap.clone(), "")
    }

    fn header_comments(&self, table: usize, indent: &str) -> String {
        self.nodes[table].section.map_or_else(String::new, |index| {
            trivia(
                self.document,
                self.document.sections[index].leading.clone(),
                indent,
            )
        })
    }

    fn entry(
        &self,
        child: &Child,
        indent: &str,
        key: &str,
        emitted_gaps: &mut [bool],
    ) -> Result<String> {
        let table = child.tables[0];
        let node = &self.nodes[table];
        let mut output = self.section_gap(node.section.unwrap_or(node.first_section), emitted_gaps);
        if !child.array {
            output.push_str(&self.header_comments(table, indent));
        }
        output.push_str(&format!(
            "{indent}{key} = {}",
            self.child_value(child, indent, emitted_gaps)?
        ));
        Ok(output)
    }

    fn child_value(
        &self,
        child: &Child,
        indent: &str,
        emitted_gaps: &mut [bool],
    ) -> Result<String> {
        if !child.array {
            return self.inline_table(child.tables[0], indent, emitted_gaps);
        }
        let nl = newline(self.document.source);
        let child_indent = format!("{indent}  ");
        let mut output = format!("[{nl}");
        for table in &child.tables {
            output.push_str(&self.section_gap(self.nodes[*table].section.unwrap(), emitted_gaps));
            output.push_str(&self.header_comments(*table, &child_indent));
            output.push_str(&child_indent);
            output.push_str(&self.inline_table(*table, &child_indent, emitted_gaps)?);
            output.push(',');
            output.push_str(nl);
        }
        output.push_str(indent);
        output.push(']');
        Ok(output)
    }

    fn inline_table(
        &self,
        table: usize,
        indent: &str,
        emitted_gaps: &mut [bool],
    ) -> Result<String> {
        let document = self.document;
        let nl = newline(document.source);
        let child_indent = format!("{indent}  ");
        let additions = self.additions(
            table,
            &child_indent,
            "",
            &self.occupied(table),
            emitted_gaps,
        )?;
        let mut body = String::new();
        if let Some(index) = self.nodes[table].section {
            let section = &document.sections[index];
            let mut offset = section.body.start;
            for member in &section.members {
                body.push_str(&trivia(document, offset..member.start(), &child_indent));
                body.push_str(&child_indent);
                body.push_str(&document.source[member.start()..member.value.span.end]);
                body.push(',');
                body.push_str(nl);
                offset = member.value.span.end;
            }
            body.push_str(&trivia(document, offset..section.body.end, &child_indent));
            // The original separator can move to another destination with its
            // header. Keep this footer detached from appended children as well.
            if section.detached_footer
                && additions
                    .first()
                    .is_some_and(|entry| !entry.starts_with(nl))
            {
                body.push_str(nl);
            }
        }
        for entry in additions {
            body.push_str(&entry);
            body.push(',');
            body.push_str(nl);
        }
        if body.is_empty() {
            return Ok("{}".to_owned());
        }
        Ok(format!("{{{nl}{body}{indent}}}"))
    }

    fn body_with_additions(&self, table: usize, additions: Vec<String>) -> String {
        let document = self.document;
        let section = self.nodes[table]
            .section
            .map(|index| &document.sections[index]);
        let raw = section.map_or("", |section| &document.source[section.body.clone()]);
        if additions.is_empty() {
            return raw.to_owned();
        }
        let mut output = raw.to_owned();
        if !output.ends_with('\n') && (table != 0 || !output.is_empty()) {
            output.push_str(newline(document.source));
        }
        if section.is_some_and(|section| section.detached_footer)
            && !additions[0].starts_with(newline(document.source))
        {
            output.push_str(newline(document.source));
        }
        output.push_str(&additions.join(newline(document.source)));
        output.push_str(newline(document.source));
        output
    }

    fn render(&self) -> Result<String> {
        let source = self.document.source;
        let occupied = self.occupied(0);
        let mut emitted_gaps = vec![false; self.document.sections.len()];
        let mut root_entries = Vec::new();
        let mut top_tables = Vec::new();
        for child in &self.nodes[0].children {
            let overlaps: Vec<_> = occupied
                .iter()
                .filter(|path| path.first() == Some(&child.key.name))
                .map(|path| path[1..].to_vec())
                .collect();
            if !overlaps.is_empty() {
                root_entries.extend(self.additions(
                    child.tables[0],
                    "",
                    &format!("{}.", &source[child.key.raw.clone()]),
                    &overlaps,
                    &mut emitted_gaps,
                )?);
            } else if child.array {
                root_entries.push(self.entry(
                    child,
                    "",
                    &source[child.key.raw.clone()],
                    &mut emitted_gaps,
                )?);
            } else {
                let table = child.tables[0];
                top_tables.push((
                    self.nodes[table]
                        .section
                        .unwrap_or(self.nodes[table].first_section),
                    child,
                    table,
                ));
            }
        }
        top_tables.sort_by_key(|(position, _, _)| *position);
        let mut detached_footer =
            root_entries.is_empty() && self.document.sections[0].detached_footer;
        let mut output = self.body_with_additions(0, root_entries);
        for (position, child, table) in top_tables {
            let gap = self.section_gap(position, &mut emitted_gaps);
            if detached_footer && gap.is_empty() {
                output.push_str(newline(source));
            }
            output.push_str(&gap);
            output.push_str(&self.header_comments(table, ""));
            let node = &self.nodes[table];
            if let Some(section) = node.section {
                let section = &self.document.sections[section];
                let header = section.header.as_ref().unwrap();
                output.push_str(&source[section.leading.end..header.span.end]);
            } else {
                output.push('[');
                output.push_str(&source[child.key.raw.clone()]);
                output.push(']');
            }
            let additions =
                self.additions(table, "", "", &self.occupied(table), &mut emitted_gaps)?;
            detached_footer = additions.is_empty()
                && node
                    .section
                    .is_some_and(|index| self.document.sections[index].detached_footer);
            output.push_str(&self.body_with_additions(table, additions));
            if !output.ends_with('\n') {
                output.push_str(newline(source));
            }
        }
        output.push_str(&source[self.document.trailing.clone()]);
        Ok(output)
    }
}

pub(crate) fn move_tables(document: &Document<'_>) -> Result<String> {
    if !document.sections.iter().any(|section| {
        section
            .header
            .as_ref()
            .is_some_and(|header| header.array || header.key.len() > 1)
    }) {
        return Ok(document.source.to_owned());
    }
    Tables::new(document)?.render()
}
