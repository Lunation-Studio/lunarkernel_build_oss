// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, device_label, findings_section, repository_label};
use crate::output::{Output, Table, fields, paragraph};
use lunar_core::build::vendor::VendorInput;
use lunar_core::build::{levels, show};
use lunar_core::infra::progress;
use lunar_core::infra::report::EXIT_OK;

/// What `lunar profile show` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shown {
    /// The profile as written.
    Written,
    Resolved,
    /// Resolved, with the board file line of each item.
    Origin,
}

impl Shown {
    pub(crate) fn of(resolved: bool, origin: bool) -> Self {
        match (resolved, origin) {
            (_, true) => Self::Origin,
            (true, false) => Self::Resolved,
            (false, false) => Self::Written,
        }
    }
}

/// `file`, or `file:line` when the line is known.
fn located(file: &str, line: Option<usize>) -> String {
    match line {
        Some(line) => format!("{file}:{line}"),
        None => file.to_string(),
    }
}

pub(crate) fn cmd_profile_list(ctx: &Context, out: &Output) -> Result<u8> {
    let result = show::list(&ctx.project);
    out.emit(&result, || {
        let dash = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".to_string());
        let mut table = Table::new(&["PROFILE", "SOURCE", "DEVICE", "EXTENDS"]);
        for profile in &result.profiles {
            table.row([
                profile.name.clone(),
                profile.source.clone(),
                dash(&profile.device),
                dash(&profile.extends),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_profile_show(
    ctx: &Context,
    out: &Output,
    name: &str,
    shown: Shown,
    input: &VendorInput,
) -> Result<u8> {
    if shown == Shown::Written {
        let result = show::show(&ctx.project, name)?;
        // Only the text needs the TOML.
        let text = if out.is_json() {
            String::new()
        } else {
            result.to_toml()?
        };
        out.emit(&result, || text)?;
        return Ok(EXIT_OK);
    }
    ctx.home.ensure()?;
    let result = match shown {
        Shown::Origin => show::resolve_with_origin(&ctx.project, &ctx.home, name, input)?,
        _ => show::resolve(&ctx.project, &ctx.home, name, input)?,
    };
    // The text ends with the findings; next to a JSON document they go to
    // stderr while the document lists them.
    if out.is_json() {
        for line in &result.warnings {
            levels::report(line);
        }
        for line in levels::summary_of_lines(&result.warnings, &result.suppressed) {
            progress::line(&line);
        }
    }
    out.emit(&result, || resolved_text(&result, out))?;
    Ok(EXIT_OK)
}

/// The text of `profile show --resolved`: the profile, then one section
/// per kind of item, each item with the layer and file that give it, then
/// the findings.
fn resolved_text(result: &show::ResolvedProfile, out: &Output) -> String {
    let mut head = vec![("source", result.source.clone())];
    if let Some(device) = &result.device {
        head.push(("device", device_label(device)));
    }
    if !result.extends.is_empty() {
        head.push(("extends", result.extends.join(" -> ")));
    }
    let mut text = format!("profile {}\n{}", result.profile, fields(2, &head));
    let mut section = |title: &str, table: Table| {
        if !table.is_empty() {
            text.push_str(&format!("\n{title}\n{}", table.render_indented(2)));
        }
    };

    let mut values = Table::new(&["KEY", "VALUE", "LAYER", "FILE"]);
    for value in &result.values {
        values.row([
            value.key.clone(),
            value.value.to_string(),
            value.origin.layer.clone(),
            value.origin.file.clone(),
        ]);
    }
    section("values", values);

    // Columns for the written name and the repository only when a
    // feature needs them.
    let written = result.features.iter().any(|f| f.name != f.id);
    let repositories = result.features.iter().any(|f| f.repository.is_some());
    let mut headers = vec!["ID", "MODE", "VENDOR"];
    if written {
        headers.push("WRITTEN");
    }
    if repositories {
        headers.push("REPOSITORY");
    }
    headers.extend(["LAYER", "FILE"]);
    let mut features = Table::new(&headers);
    let mut settings = Table::new(&["SETTING", "VALUE", "LAYER", "FILE"]);
    for feature in &result.features {
        let mut row = vec![
            feature.id.clone(),
            feature.mode.to_string(),
            feature.vendor.clone(),
        ];
        if written {
            row.push(if feature.name == feature.id {
                "-".to_string()
            } else {
                feature.name.clone()
            });
        }
        if repositories {
            row.push(repository_label(feature.repository.as_deref()));
        }
        row.extend([
            feature.origin.layer.clone(),
            located(&feature.origin.file, feature.origin.line),
        ]);
        features.row(row);
        if let Some(origin) = &feature.mode_origin {
            settings.row([
                format!("{} mode", feature.id),
                feature.mode.to_string(),
                origin.layer.clone(),
                located(&origin.file, origin.line),
            ]);
        }
        for (kind, items) in [("config", &feature.config), ("params", &feature.params)] {
            for setting in items {
                settings.row([
                    format!("{} {kind}.{}", feature.id, setting.key),
                    setting.value.to_string(),
                    setting.origin.layer.to_string(),
                    located(&setting.origin.file, setting.line),
                ]);
            }
        }
    }
    section("features", features);
    section("feature settings", settings);

    // The lines last: a long one does not push the other columns away.
    let mut config = Table::new(&["FRAGMENT", "LAYER", "FILE", "LINE"]);
    for line in &result.config {
        config.row([
            line.fragment.clone(),
            line.origin.layer.clone(),
            located(&line.origin.file, line.origin.line),
            line.line.clone(),
        ]);
    }
    section("config", config);

    let mut cmdline = Table::new(&["PARAMETER", "LAYER", "FILE"]);
    for arg in &result.cmdline {
        cmdline.row([
            arg.render(),
            arg.source.clone(),
            arg.file
                .as_deref()
                .map(|file| located(file, arg.line))
                .unwrap_or_default(),
        ]);
    }
    section("cmdline", cmdline);

    let mut relations = Table::new(&["FEATURE", "RELATION", "TARGET", "LAYER", "FILE"]);
    for relation in &result.relations {
        for (kind, targets) in [
            ("requires", &relation.relations.requires),
            ("conflicts", &relation.relations.conflicts),
        ] {
            for target in targets {
                relations.row([
                    relation.feature.clone(),
                    kind.to_string(),
                    target.clone(),
                    relation.origin.layer.to_string(),
                    relation.origin.file.clone(),
                ]);
            }
        }
    }
    section("relations", relations);

    if !result.modules_not_loaded.is_empty() {
        text.push_str("\nmodules not loaded\n");
        text.push_str(&paragraph(2, &result.modules_not_loaded.join(", ")));
    }
    text.push_str(&findings_section(out, &result.warnings, &result.suppressed));
    text
}
