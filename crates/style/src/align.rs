// SPDX-License-Identifier: Apache-2.0
//! Align separator whitespace in width clusters, without touching key or value bytes.

use anyhow::Result;

use crate::Options;
use crate::rewrite::{Edit, apply};
use crate::syntax::{Document, Member, Value, groups};

struct Run<'a> {
    members: Vec<&'a Member>,
    width: usize,
}

fn width(source: &str, member: &Member) -> usize {
    let last = member.key.last().expect("alignment requires a key");
    source[member.start()..last.raw.end].chars().count()
}

fn runs<'a>(document: &'a Document<'_>, threshold: usize) -> Vec<Run<'a>> {
    let mut runs = Vec::new();
    for section in &document.sections {
        collect_members(document.source, &section.members, threshold, &mut runs);
    }
    runs
}

fn collect_members<'a>(
    source: &str,
    members: &'a [Member],
    threshold: usize,
    runs: &mut Vec<Run<'a>>,
) {
    for group in groups(source, members) {
        // Cluster by width, not by position: sort the group's keys by width and
        // start a new cluster whenever the spread would exceed the threshold.
        // Each cluster aligns on its own column, so one long key never forces
        // its neighbours apart.
        let mut sorted: Vec<(usize, usize)> = (group.start..group.end)
            .map(|index| (width(source, &members[index]), index))
            .collect();
        sorted.sort_unstable();
        let mut cluster: Vec<usize> = Vec::new();
        let mut min = 0;
        let mut max = 0;
        for (next, index) in sorted {
            if !cluster.is_empty() && next - min > threshold {
                runs.push(run(members, &mut cluster, max));
            }
            if cluster.is_empty() {
                min = next;
            }
            max = next;
            cluster.push(index);
        }
        if !cluster.is_empty() {
            runs.push(run(members, &mut cluster, max));
        }
    }
    for member in members {
        collect_value(source, &member.value, threshold, runs);
    }
}

fn run<'a>(members: &'a [Member], cluster: &mut Vec<usize>, width: usize) -> Run<'a> {
    cluster.sort_unstable();
    Run {
        members: cluster.drain(..).map(|index| &members[index]).collect(),
        width,
    }
}

fn collect_value<'a>(source: &str, value: &'a Value, threshold: usize, runs: &mut Vec<Run<'a>>) {
    let Some(container) = &value.container else {
        return;
    };
    // Single-line inline tables need R1 expansion first. Their entries are not
    // key-value lines yet, but any nested multiline tables still have groups.
    if container.inline && source[value.span.clone()].contains('\n') {
        collect_members(source, &container.members, threshold, runs);
    } else {
        for member in &container.members {
            collect_value(source, &member.value, threshold, runs);
        }
    }
}

fn spacing_edit(source: &str, member: &Member, max: usize) -> Option<Edit> {
    let end = member.key.last().expect("alignment requires a key").raw.end;
    let span = end..member.value.span.start;
    let text = format!("{}= ", " ".repeat(max - width(source, member) + 1));
    (source[span.clone()] != text).then_some(Edit { span, text })
}

pub(crate) fn findings(document: &Document<'_>, options: &Options) -> Vec<usize> {
    let mut starts: Vec<usize> = runs(document, options.align_max_padding)
        .into_iter()
        .filter(|run| {
            run.members
                .iter()
                .any(|member| spacing_edit(document.source, member, run.width).is_some())
        })
        .map(|run| run.members[0].start())
        .collect();
    starts.sort_unstable();
    starts
}

pub(crate) fn format(document: &Document<'_>, options: &Options) -> Result<String> {
    let edits = runs(document, options.align_max_padding)
        .into_iter()
        .flat_map(|run| {
            run.members
                .into_iter()
                .filter_map(move |member| spacing_edit(document.source, member, run.width))
        })
        .collect();
    apply(document.source, edits)
}
