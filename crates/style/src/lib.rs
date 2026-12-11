// SPDX-License-Identifier: Apache-2.0
//! Span-based checks and rewrites for LunarKernel's TOML style.
//!
//! Values and key spellings come from the input, never from a serializer.
//! [`fix`] validates values, comments, and the resulting style before returning
//! text that a caller may write to disk.

mod align;
mod edit;
mod order;
mod rewrite;
mod sections;
mod syntax;

pub mod files;

pub use edit::{Edit, edit, key_text};

use anyhow::{Context, Result, ensure};

use crate::syntax::{Document, Value, line_start, starts_line};

/// The deepest nesting of dotted keys that fix resolves; it matches the parser's
/// recursion limit.
const MAX_NESTING: usize = 128;

/// Style policy for a single document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// Preserve written key order throughout this document.
    pub keep_order: bool,
    /// Preserve order in tables under these decoded keys and their descendants.
    pub keep_order_keys: Vec<String>,
    /// Allow multiple array elements on one line under these decoded keys.
    pub inline_array_keys: Vec<String>,
    /// Maximum difference in written key widths in an aligned run; zero (the default)
    /// disables alignment and gives every key a single space before `=`.
    pub align_max_padding: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            keep_order: false,
            keep_order_keys: ["preset", "defconfig", "vendor_slots"]
                .map(String::from)
                .to_vec(),
            inline_array_keys: vec!["range".to_owned()],
            align_max_padding: 0,
        }
    }
}

impl Options {
    fn keeps_key(&self, key: &[syntax::KeyPart]) -> bool {
        key.iter()
            .any(|part| self.keep_order_keys.contains(&part.name))
    }
}

/// A style finding. Lines and columns are one-based Unicode character positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub column: usize,
    pub rule: &'static str,
    pub message: &'static str,
}

/// Check a complete TOML document, rejecting invalid syntax and duplicate keys.
pub fn check(source: &str) -> Result<Vec<Diagnostic>> {
    check_with_options(source, &Options::default())
}

/// Check with a document's style policy, including file exceptions.
pub fn check_with_options(source: &str, options: &Options) -> Result<Vec<Diagnostic>> {
    let _: toml::Table = source.parse().context("invalid TOML")?;
    let document = Document::parse(source)?;
    Ok(check_document(&document, options))
}

/// Rewrite a document, or return an error without producing writable output.
/// Fixes are idempotent.
pub fn fix(source: &str) -> Result<String> {
    fix_with_options(source, &Options::default())
}

/// Rewrite with the same style policy used by check and final validation.
pub fn fix_with_options(source: &str, options: &Options) -> Result<String> {
    let before: toml::Table = source.parse().context("invalid TOML")?;
    let document = Document::parse(source)?;
    let comments = comment_texts(&document);
    let moved_comments = rewrite::move_comments(&document)?;
    let document = Document::parse(&moved_comments)?;
    let mut nested = rewrite::move_tables(&document)?;
    // Each pass nests the outermost dotted keys of every table; values copied into a new
    // table are nested by the next pass.
    for _ in 0..MAX_NESTING {
        let document = Document::parse(&nested)?;
        if document.dotted_keys() == 0 {
            break;
        }
        nested = sections::nest_dotted_keys(&document)?;
    }
    let document = Document::parse(&nested)?;
    ensure!(document.dotted_keys() == 0, "dotted keys nest too deeply");
    let promoted = sections::promote_tables(&document, options)?;
    let document = Document::parse(&promoted)?;
    let scalars = rewrite::format_scalars(&document)?;
    let document = Document::parse(&scalars)?;
    let formatted = rewrite::format_containers(&document, options)?;
    let document = Document::parse(&formatted)?;
    let ordered = order::sort(&document, options)?;
    let document = Document::parse(&ordered)?;
    let aligned = align::format(&document, options)?;
    let document = Document::parse(&aligned)?;
    let output = rewrite::separate_tables(&document)?;
    validate_values(&before, &output)?;
    let rewritten = Document::parse(&output)?;
    ensure!(
        comments == comment_texts(&rewritten),
        "rewrite would change comment text; refusing to write"
    );
    ensure!(
        check_document(&rewritten, options).is_empty(),
        "rewrite left style violations; refusing to write"
    );
    Ok(output)
}

/// Count dotted key assignments, including those inside inline tables.
/// Dots inside a quoted key and table headers are not dotted key assignments.
pub fn dotted_key_count(source: &str) -> Result<usize> {
    let _: toml::Table = source.parse().context("invalid TOML")?;
    Ok(Document::parse(source)?.dotted_keys())
}

fn validate_values(before: &toml::Table, output: &str) -> Result<()> {
    let after: toml::Table = output.parse().context("rewrite produced invalid TOML")?;
    ensure!(
        tables_equal(before, &after),
        "rewrite would change TOML values; refusing to write"
    );
    Ok(())
}

fn tables_equal(left: &toml::Table, right: &toml::Table) -> bool {
    // Table equality is the primary guard. IEEE NaN is unequal to itself, so
    // documents containing NaN need a recursive comparison for that one case.
    left == right
        || (left.len() == right.len()
            && left.iter().all(|(key, value)| {
                right
                    .get(key)
                    .is_some_and(|other| values_equal(value, other))
            }))
}

fn values_equal(left: &toml::Value, right: &toml::Value) -> bool {
    match (left, right) {
        (toml::Value::Float(a), toml::Value::Float(b)) if a.is_nan() && b.is_nan() => true,
        (toml::Value::Table(a), toml::Value::Table(b)) => tables_equal(a, b),
        (toml::Value::Array(a), toml::Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| values_equal(a, b))
        }
        _ => left == right,
    }
}

fn comment_texts<'a>(document: &Document<'a>) -> Vec<&'a str> {
    let mut texts: Vec<_> = document
        .comments()
        .map(|span| &document.source[span])
        .collect();
    texts.sort_unstable();
    texts
}

fn check_document(document: &Document<'_>, options: &Options) -> Vec<Diagnostic> {
    let mut findings = Vec::new();
    for section in &document.sections {
        if let Some(header) = &section.header {
            if header.array {
                findings.push((header.span.start, "R2", "use an array of inline tables"));
            }
            if header.key.len() > 1 {
                findings.push((
                    header.span.start,
                    "R3",
                    "use an inline table for nested tables",
                ));
            }
        }
        check_members(
            document,
            &section.members,
            options,
            false,
            false,
            &mut findings,
        );
    }
    findings.extend(sections::root_tables(document).map(|member| {
        (
            member.start(),
            "R11",
            "write a table at the root as a [key] section",
        )
    }));
    findings.extend(
        sections::dotted_keys(document)
            .into_iter()
            .map(|offset| (offset, "R12", "write dotted keys as nested inline tables")),
    );
    for span in document.comments() {
        if !starts_line(document.source, span.start) {
            findings.push((span.start, "R4", "put comments above their entry"));
        }
    }
    findings.extend(
        rewrite::table_gaps(document)
            .into_iter()
            .map(|offset| (offset, "R10", "separate tables with a blank line")),
    );
    findings.extend(
        order::findings(document, options)
            .into_iter()
            .map(|(offset, message)| (offset, "R7", message)),
    );
    findings.extend(
        align::findings(document, options)
            .into_iter()
            .map(|offset| {
                (
                    offset,
                    "R8",
                    "use one space before and after = (aligned only when align_max_padding is set)",
                )
            }),
    );
    findings.sort_by_key(|(offset, rule, _)| (*offset, *rule));
    findings
        .into_iter()
        .map(|(offset, rule, message)| Diagnostic {
            line: document.source[..offset]
                .bytes()
                .filter(|b| *b == b'\n')
                .count()
                + 1,
            column: document.source[line_start(document.source, offset)..offset]
                .chars()
                .count()
                + 1,
            rule,
            message,
        })
        .collect()
}

fn check_members(
    document: &Document<'_>,
    members: &[syntax::Member],
    options: &Options,
    nested: bool,
    inside_array_table: bool,
    findings: &mut Vec<(usize, &'static str, &'static str)>,
) {
    let source = document.source;
    for member in members {
        let value = &member.value;
        if let Some(container) = &value.container {
            let indent = syntax::indentation(source, member.start());
            let inside_array_table =
                inside_array_table || nested && member.key.is_empty() && container.inline;
            if let Some((rule, message)) = rewrite::layout(
                document,
                member,
                options,
                indent,
                nested,
                inside_array_table,
            )
            .finding(source, value)
            {
                findings.push((value.span.start, rule, message));
            }
            check_members(
                document,
                &container.members,
                options,
                true,
                inside_array_table,
                findings,
            );
        } else {
            let raw = &source[value.span.clone()];
            if quote_replacement(raw).is_some() {
                findings.push((value.span.start, "R5", "use the preferred string quotes"));
            }
            if raw.starts_with("0x") && raw.bytes().any(|byte| matches!(byte, b'A'..=b'F')) {
                findings.push((value.span.start, "R6", "use lowercase hexadecimal digits"));
            }
        }
    }
}

fn has_expanded_layout(source: &str, value: &Value) -> bool {
    let Some(container) = &value.container else {
        return false;
    };
    if container.inline && !source[value.span.start + 1..].starts_with(['\n', '\r']) {
        return false;
    }
    if !starts_line(source, container.close) {
        return false;
    }
    for (index, member) in container.members.iter().enumerate() {
        if !starts_line(source, member.start()) {
            return false;
        }
        let next = container
            .members
            .get(index + 1)
            .map_or(container.close, |member| member.start());
        if !container.commas.iter().any(|offset| {
            member.value.span.end <= *offset
                && *offset < next
                && !source[member.value.span.end..*offset].contains('\n')
        }) {
            return false;
        }
    }
    true
}

pub(crate) fn quote_replacement(raw: &str) -> Option<String> {
    if raw.starts_with("\"\"\"") || raw.starts_with("'''") || raw.len() < 2 {
        return None;
    }
    let content = &raw[1..raw.len() - 1];
    if raw.starts_with('\'') && !content.contains(['\\', '"']) {
        return Some(format!("\"{content}\""));
    }
    if raw.starts_with('"') && content.contains('\\') && !content.contains('\'') {
        let mut literal = String::new();
        let mut chars = content.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' && chars.next() != Some('\\') {
                return None;
            }
            literal.push(ch);
        }
        return Some(format!("'{literal}'"));
    }
    None
}

#[cfg(test)]
mod tests;
