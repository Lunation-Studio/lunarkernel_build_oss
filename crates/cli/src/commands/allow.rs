// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use serde::Serialize;

use crate::commands::common::Context;
use crate::output::Output;
use lunar_core::allow::diff::{self, Diff};
use lunar_core::allow::{self, Entry};
use lunar_core::build::vendor;
use lunar_core::infra::report::EXIT_OK;
use lunar_core::source::version::Date;

pub const ALLOW_LIST_SCHEMA_VERSION: u32 = 2;
pub const ALLOW_DIFF_SCHEMA_VERSION: u32 = 1;

/// One listed entry.
#[derive(Debug, Serialize)]
struct Listed {
    #[serde(flatten)]
    entry: Entry,
    /// Days until `expires`; `None` for a permanent entry.
    days_left: Option<i64>,
}

/// A problem of an entry or an entry file.
#[derive(Debug, Serialize)]
struct ListedProblem {
    code: &'static str,
    level: &'static str,
    vendor: Option<String>,
    file: String,
    line: Option<usize>,
    message: String,
}

/// The output of `lunar allow list`.
#[derive(Debug, Serialize)]
struct AllowList {
    schema_version: u32,
    today: Date,
    review_after: Option<Date>,
    /// Why the vendor entries were not read; `None` when they were.
    vendor_unread: Option<String>,
    entries: Vec<Listed>,
    problems: Vec<ListedProblem>,
}

/// `lunar allow list`.
pub(crate) fn cmd_allow_list(
    ctx: &Context,
    out: &Output,
    permanent: bool,
    expiring: Option<u32>,
    input: &vendor::VendorInput,
) -> Result<u8> {
    let today = Date::today_utc();
    let (collected, vendor_unread) = allow::read_all(&ctx.project, &ctx.home, input, today)?;
    let entries = collected
        .entries
        .into_iter()
        .filter(|e| !permanent || e.is_permanent())
        .filter(|e| {
            expiring.is_none_or(|days| {
                e.days_left(today)
                    .is_some_and(|left| left <= i64::from(days))
            })
        })
        .map(|entry| Listed {
            days_left: entry.days_left(today),
            entry,
        })
        .collect();
    let list = AllowList {
        schema_version: ALLOW_LIST_SCHEMA_VERSION,
        today,
        review_after: ctx.project.config.allow.review_after_date(),
        vendor_unread,
        entries,
        problems: collected
            .problems
            .into_iter()
            .map(|(vendor, p)| ListedProblem {
                code: p.code,
                level: p.level.as_str(),
                vendor,
                file: p.file,
                line: p.line,
                message: p.message,
            })
            .collect(),
    };
    out.emit(&list, || list_text(&list))?;
    Ok(EXIT_OK)
}

fn list_text(list: &AllowList) -> String {
    let mut text = String::new();
    for listed in &list.entries {
        let entry = &listed.entry;
        let place = match entry.line {
            Some(line) => format!("{}:{line}", entry.file),
            None => entry.file.clone(),
        };
        let vendor = entry.vendor.as_deref().unwrap_or("build");
        let expires = match listed.days_left {
            Some(left) if left < 0 => format!("expired {} day(s) ago", -left),
            Some(left) => format!("expires in {left} day(s)"),
            None => format!(
                "permanent, reviewed {}",
                entry
                    .reviewed
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "never".to_string())
            ),
        };
        text.push_str(&format!(
            "{} {} [{vendor}] {place} ({expires}): {}\n",
            entry.kind.as_str(),
            entry.label(),
            entry.permanent_reason.as_deref().unwrap_or(&entry.reason)
        ));
    }
    for p in &list.problems {
        let place = match p.line {
            Some(line) => format!("{}:{line}", p.file),
            None => p.file.clone(),
        };
        text.push_str(&format!("{} {} {place} {}\n", p.code, p.level, p.message));
    }
    if let Some(reason) = &list.vendor_unread {
        text.push_str(&format!("vendor entries not read: {reason}\n"));
    }
    text.push_str(&format!(
        "{} entr{} (today {})\n",
        list.entries.len(),
        if list.entries.len() == 1 { "y" } else { "ies" },
        list.today
    ));
    text
}

/// The output of `lunar allow diff`.
#[derive(Debug, Serialize)]
struct AllowDiff {
    schema_version: u32,
    /// `build` or `vendor`: which repository was compared.
    repository: &'static str,
    #[serde(flatten)]
    diff: Diff,
}

/// `lunar allow diff`: the project's `allow/`, or with `selected` the
/// `allow/` of every vendor in the working tree of that repository with
/// features.
pub(crate) fn cmd_allow_diff(
    ctx: &Context,
    out: &Output,
    base: &str,
    selected: Option<&vendor::Selected>,
) -> Result<u8> {
    let tmp = ctx.home.tmp_dir()?;
    let (repository, root, dirs) = match selected {
        None => ("build", ctx.project.root.clone(), vec![String::new()]),
        Some(selected) => {
            let index = vendor::selected_index_checked(&ctx.project, &ctx.home, selected)?;
            let dirs = allow::vendors_of(&index)
                .into_iter()
                .map(|vendor| vendor.dir)
                .collect();
            ("vendor", selected.root.clone(), dirs)
        }
    };
    let found = diff::diff(&tmp, &root, &dirs, base)?;
    let shown = AllowDiff {
        schema_version: ALLOW_DIFF_SCHEMA_VERSION,
        repository,
        diff: found,
    };
    let name = if repository == "build" {
        "the project"
    } else {
        "the vendor tree"
    };
    out.emit(&shown, || diff::markdown(&shown.diff, name))?;
    Ok(EXIT_OK)
}
