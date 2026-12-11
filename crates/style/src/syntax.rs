// SPDX-License-Identifier: Apache-2.0
//! Physical TOML structure, retaining byte ranges into the original document.

use std::ops::Range;

use anyhow::{Result, bail, ensure};
use toml_parser::parser::{Event, EventKind, EventReceiver, RecursionGuard, parse_document};
use toml_parser::{Raw, Source};

#[derive(Clone, Debug)]
pub(crate) struct KeyPart {
    pub raw: Range<usize>,
    pub name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Member {
    pub key: Vec<KeyPart>,
    pub value: Value,
}

impl Member {
    pub fn start(&self) -> usize {
        self.key
            .first()
            .map_or(self.value.span.start, |part| part.raw.start)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Value {
    pub span: Range<usize>,
    pub container: Option<Container>,
}

#[derive(Clone, Debug)]
pub(crate) struct Container {
    pub inline: bool,
    pub close: usize,
    pub members: Vec<Member>,
    pub commas: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct Header {
    pub span: Range<usize>,
    pub array: bool,
    pub key: Vec<KeyPart>,
}

#[derive(Debug)]
pub(crate) struct Section {
    pub header: Option<Header>,
    /// Blank lines before the header's attached comment block.
    pub gap: Range<usize>,
    /// Consecutive standalone comment lines immediately above the header.
    pub leading: Range<usize>,
    pub body: Range<usize>,
    /// The final body comment is separated from the next header or EOF by a blank line.
    pub detached_footer: bool,
    pub members: Vec<Member>,
}

pub(crate) struct Document<'a> {
    pub source: &'a str,
    pub events: Vec<Event>,
    pub sections: Vec<Section>,
    /// Final blank lines belong outside any generated table value.
    pub trailing: Range<usize>,
}

impl<'a> Document<'a> {
    pub fn parse(source: &'a str) -> Result<Self> {
        let tokens: Vec<_> = Source::new(source).lex().collect();
        let mut events = Vec::new();
        let mut error = None;

        // Vec<Event> implements EventReceiver. The guard bounds recursive parsing
        // even when this module is used independently of toml's value validator.
        let receiver: &mut dyn EventReceiver = &mut events;
        parse_document(&tokens, &mut RecursionGuard::new(receiver, 128), &mut error);
        if let Some(error) = error {
            bail!("TOML syntax error: {}", error.description());
        }

        let mut cursor = Cursor {
            source,
            events: &events,
            position: 0,
        };
        let mut sections = vec![Section {
            header: None,
            gap: 0..0,
            leading: 0..0,
            body: 0..source.len(),
            detached_footer: false,
            members: Vec::new(),
        }];
        while let Some(kind) = cursor.peek() {
            if matches!(kind, EventKind::StdTableOpen | EventKind::ArrayTableOpen) {
                let header = cursor.header()?;
                let previous = sections.last_mut().unwrap();
                let lower_bound = previous
                    .members
                    .last()
                    .map_or(previous.body.start, |member| member.value.span.end);
                let bom = usize::from(source.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
                let start = line_start(source, header.span.start).max(bom);
                // Only consecutive comments directly above the header attach to
                // it. Earlier comments followed by a blank line stay in the body.
                let leading = preceding_lines(source, start, lower_bound, |line| {
                    line.trim_start_matches([' ', '\t']).starts_with('#')
                });
                let gap = preceding_lines(source, leading, lower_bound, |line| {
                    line.trim_matches([' ', '\t', '\r', '\n']).is_empty()
                });
                previous.body.end = gap;
                previous.detached_footer = gap < leading
                    && preceding_lines(source, gap, lower_bound, |line| {
                        line.trim_start_matches([' ', '\t']).starts_with('#')
                    }) < gap;
                sections.push(Section {
                    gap: gap..leading,
                    leading: leading..start,
                    body: header.span.end..source.len(),
                    detached_footer: false,
                    header: Some(header),
                    members: Vec::new(),
                });
            } else {
                sections.last_mut().unwrap().members.push(cursor.member()?);
            }
        }
        let mut trailing = source.len();
        for line in source.split_inclusive('\n').rev() {
            if !line.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
                break;
            }
            trailing -= line.len();
        }
        let last = sections.last_mut().unwrap();
        last.body.end = trailing;
        let lower_bound = last
            .members
            .last()
            .map_or(last.body.start, |member| member.value.span.end);
        last.detached_footer = trailing < source.len()
            && preceding_lines(source, trailing, lower_bound, |line| {
                line.trim_start_matches([' ', '\t']).starts_with('#')
            }) < trailing;
        Ok(Self {
            source,
            events,
            sections,
            trailing: trailing..source.len(),
        })
    }

    pub fn comments(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.events
            .iter()
            .filter(|event| event.kind() == EventKind::Comment)
            .map(|event| event.span().start()..event.span().end())
    }

    pub fn dotted_keys(&self) -> usize {
        fn count(member: &Member) -> usize {
            usize::from(member.key.len() > 1)
                + member.value.container.as_ref().map_or(0, |container| {
                    container.members.iter().map(count).sum::<usize>()
                })
        }
        self.sections
            .iter()
            .flat_map(|section| &section.members)
            .map(count)
            .sum()
    }
}

fn preceding_lines(
    source: &str,
    mut start: usize,
    lower_bound: usize,
    matches: impl Fn(&str) -> bool,
) -> usize {
    let bom = usize::from(source.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
    while start > lower_bound && source[..start].ends_with('\n') {
        let previous = line_start(source, start - 1).max(bom);
        if previous < lower_bound || !matches(&source[previous..start]) {
            break;
        }
        start = previous;
    }
    start
}

struct Cursor<'a> {
    source: &'a str,
    events: &'a [Event],
    position: usize,
}

impl Cursor<'_> {
    fn peek(&mut self) -> Option<EventKind> {
        while self.events.get(self.position).is_some_and(|event| {
            matches!(
                event.kind(),
                EventKind::Whitespace | EventKind::Comment | EventKind::Newline
            )
        }) {
            self.position += 1;
        }
        self.events.get(self.position).map(Event::kind)
    }

    fn take(&mut self, expected: EventKind) -> Result<Range<usize>> {
        ensure!(self.peek() == Some(expected), "unexpected TOML event");
        let span = self.events[self.position].span();
        self.position += 1;
        Ok(span.start()..span.end())
    }

    fn key(&mut self) -> Result<Vec<KeyPart>> {
        let mut key = Vec::new();
        loop {
            ensure!(self.peek() == Some(EventKind::SimpleKey), "expected a key");
            let event = self.events[self.position];
            let span = self.take(EventKind::SimpleKey)?;
            let raw =
                Raw::new_unchecked(&self.source[span.clone()], event.encoding(), event.span());
            let mut name = String::new();
            let mut error = None;
            raw.decode_key(&mut name, &mut error);
            ensure!(error.is_none(), "invalid TOML key");
            key.push(KeyPart { raw: span, name });
            if self.peek() != Some(EventKind::KeySep) {
                break;
            }
            self.take(EventKind::KeySep)?;
        }
        Ok(key)
    }

    fn header(&mut self) -> Result<Header> {
        let array = self.peek() == Some(EventKind::ArrayTableOpen);
        let start = self
            .take(if array {
                EventKind::ArrayTableOpen
            } else {
                EventKind::StdTableOpen
            })?
            .start;
        let key = self.key()?;
        let end = self
            .take(if array {
                EventKind::ArrayTableClose
            } else {
                EventKind::StdTableClose
            })?
            .end;
        Ok(Header {
            span: start..end,
            array,
            key,
        })
    }

    fn member(&mut self) -> Result<Member> {
        let key = self.key()?;
        self.take(EventKind::KeyValSep)?;
        Ok(Member {
            key,
            value: self.value()?,
        })
    }

    fn value(&mut self) -> Result<Value> {
        let kind = self.peek();
        if kind == Some(EventKind::Scalar) {
            return Ok(Value {
                span: self.take(EventKind::Scalar)?,
                container: None,
            });
        }
        let inline = kind == Some(EventKind::InlineTableOpen);
        ensure!(
            inline || kind == Some(EventKind::ArrayOpen),
            "expected a TOML value"
        );
        let start = self
            .take(if inline {
                EventKind::InlineTableOpen
            } else {
                EventKind::ArrayOpen
            })?
            .start;
        let close_kind = if inline {
            EventKind::InlineTableClose
        } else {
            EventKind::ArrayClose
        };
        let mut members = Vec::new();
        let mut commas = Vec::new();
        while self.peek() != Some(close_kind) {
            members.push(if inline {
                self.member()?
            } else {
                Member {
                    key: Vec::new(),
                    value: self.value()?,
                }
            });
            if self.peek() == Some(EventKind::ValueSep) {
                commas.push(self.take(EventKind::ValueSep)?.start);
            } else {
                break;
            }
        }
        let close = self.take(close_kind)?;
        Ok(Value {
            span: start..close.end,
            container: Some(Container {
                inline,
                close: close.start,
                members,
                commas,
            }),
        })
    }
}

pub(crate) fn line_start(source: &str, offset: usize) -> usize {
    source[..offset].rfind('\n').map_or(0, |index| index + 1)
}

pub(crate) fn indentation(source: &str, offset: usize) -> &str {
    let prefix = &source[line_start(source, offset)..offset];
    &prefix[..prefix.len() - prefix.trim_start_matches([' ', '\t']).len()]
}

pub(crate) fn starts_line(source: &str, offset: usize) -> bool {
    source[line_start(source, offset)..offset]
        .chars()
        .all(|ch| matches!(ch, ' ' | '\t' | '\r' | '\u{feff}'))
}

/// Blank lines between entries split groups. Comment lines and the contents of
/// the previous value (including nested containers) do not affect the boundary.
pub(crate) fn groups(source: &str, members: &[Member]) -> Vec<Range<usize>> {
    let mut groups = Vec::new();
    let mut start = 0;
    for index in 1..members.len() {
        let gap = members[index - 1].value.span.end..members[index].start();
        if source[gap].split_inclusive('\n').skip(1).any(|line| {
            line.ends_with('\n') && line.trim_matches([' ', '\t', '\r', '\n']).is_empty()
        }) {
            groups.push(start..index);
            start = index;
        }
    }
    if start < members.len() {
        groups.push(start..members.len());
    }
    groups
}
