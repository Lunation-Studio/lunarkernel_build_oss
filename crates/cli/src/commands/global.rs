// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor add --global`, `update --global`, `remove --global` and
//! `show --global`. They never load the project: no hand-over, no
//! lunar.toml, trust.toml or lunar.lock is read. The project root is only
//! found, so that the data directory, the index cache and LUNAR_HOME are
//! refused inside it.

use std::path::PathBuf;

use anyhow::Result;

use crate::Cli;
use crate::commands::common::{short, start_dir};
use crate::output::{Output, Table};
use lunar_core::build::vendor_change::AddRequest;
use lunar_core::config::Project;
use lunar_core::global::install::{self, AddOptions, Report, UpdateOptions};
use lunar_core::infra::home::Home;
use lunar_core::infra::report::{EXIT_OK, display_lines};

/// The root of the project lunar runs in (`--project` must name one;
/// without it, none outside a project) and LUNAR_HOME of a command that
/// does not use the project's.
fn scope(cli: &Cli) -> Result<(Option<PathBuf>, Home)> {
    let project = match Project::discover(&start_dir(cli)) {
        Ok(root) => Some(root),
        Err(err) if cli.project.is_some() => return Err(err.into()),
        Err(_) => None,
    };
    let home = lunar_core::global::home(cli.home.as_deref(), project.as_deref())?;
    Ok((project, home))
}

pub(crate) fn cmd_vendor_add(
    cli: &Cli,
    out: &Output,
    vendors: &[String],
    allow_yanked: bool,
) -> Result<u8> {
    let (project, home) = scope(cli)?;
    let options = AddOptions {
        requests: vendors
            .iter()
            .map(|v| AddRequest::parse(v))
            .collect::<Result<_>>()?,
        allow_yanked,
    };
    let confirmer = lunar_core::config::trust::confirmer();
    let report = install::add(project.as_deref(), &home, &options, confirmer.as_deref())?;
    emit(out, &report)
}

pub(crate) fn cmd_vendor_update(
    cli: &Cli,
    out: &Output,
    ids: &[String],
    tag: Option<String>,
    allow_yanked: bool,
) -> Result<u8> {
    let (project, home) = scope(cli)?;
    let options = UpdateOptions {
        ids: ids.to_vec(),
        tag,
        allow_yanked,
    };
    let confirmer = lunar_core::config::trust::confirmer();
    let report = install::update(project.as_deref(), &home, &options, confirmer.as_deref())?;
    emit(out, &report)
}

/// The text of `lunar vendor add --global` and `update --global`.
fn emit(out: &Output, report: &Report) -> Result<u8> {
    out.emit(report, || {
        let mut table = Table::new(&[]);
        for vendor in &report.vendors {
            let verb = match (&vendor.previous_tag, vendor.changed) {
                (None, _) => "installed",
                (Some(_), true) => "updated",
                (Some(_), false) => "up to date",
            };
            let tag = match &vendor.previous_tag {
                Some(previous) if *previous != vendor.tag => {
                    format!("{previous} -> {}", vendor.tag)
                }
                _ => vendor.tag.clone(),
            };
            let plugins: Vec<&str> = vendor.plugins.iter().map(|p| p.name.as_str()).collect();
            table.row([
                format!("{verb} {}", vendor.id),
                tag,
                vendor.commit.clone(),
                format!(
                    "plugins: {}",
                    if plugins.is_empty() {
                        "-".to_string()
                    } else {
                        plugins.join(", ")
                    }
                ),
            ]);
        }
        let mut text = table.render();
        for vendor in &report.vendors {
            for plugin in &vendor.unusable {
                text.push_str(&format!(
                    "not usable: plugin {} of {}: {}\n",
                    display_lines(&plugin.name),
                    vendor.id,
                    display_lines(&plugin.reason)
                ));
            }
        }
        for note in &report.notes {
            text.push_str(&format!("note: {}\n", display_lines(note)));
        }
        for file in &report.written {
            text.push_str(&format!("wrote {}\n", display_lines(file)));
        }
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_vendor_remove(cli: &Cli, out: &Output, id: &str) -> Result<u8> {
    let (project, home) = scope(cli)?;
    let confirmer = lunar_core::config::trust::confirmer();
    let report = install::remove(project.as_deref(), &home, id, confirmer.as_deref())?;
    out.emit(&report, || {
        let mut text = format!("removed global vendor {}\n", report.removed);
        text.push_str(&format!(
            "its bare repository stays: {}\n",
            display_lines(&report.repository)
        ));
        for file in &report.written {
            text.push_str(&format!("wrote {}\n", display_lines(file)));
        }
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_vendor_show(cli: &Cli, out: &Output) -> Result<u8> {
    let (project, home) = scope(cli)?;
    let report = install::show(project.as_deref(), &home)?;
    out.emit(&report, || {
        if report.vendors.is_empty() {
            return "no global vendor is installed\n".to_string();
        }
        let mut table = Table::new(&["ID", "TAG", "COMMIT", "PLUGINS"]);
        for vendor in &report.vendors {
            table.row([
                vendor.id.clone(),
                vendor.tag.clone(),
                short(&vendor.commit).to_string(),
                if vendor.plugins.is_empty() {
                    "-".to_string()
                } else {
                    vendor.plugins.join(", ")
                },
            ]);
        }
        let mut text = table.render();
        for note in &report.notes {
            text.push_str(&format!("note: {}\n", display_lines(note)));
        }
        text
    })?;
    Ok(EXIT_OK)
}
