// SPDX-License-Identifier: Apache-2.0
//! `lunar tool install` and `lunar tool list`: the pinned lunar, built
//! into the project. Neither loads the project or checks the tool pin:
//! both exist for a lunar that differs from the pinned one.

use std::fs;

use anyhow::Result;

use crate::Cli;
use crate::commands::common::start_dir;
use crate::output::{FieldBlock, Output, Table};
use lunar_core::config::Project;
use lunar_core::infra::report::{EXIT_OK, display_text};
use lunar_core::tool::{install, installed};

/// The `schema_version` of both documents.
const SCHEMA_VERSION: u32 = 1;

/// `lunar tool install [--commit <sha>]`.
pub(crate) fn cmd_tool_install(cli: &Cli, out: &Output, commit: Option<&str>) -> Result<u8> {
    let root = Project::discover(&start_dir(cli))?;
    let installed = install::install(&root, commit)?;
    let document = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "url": installed.url,
        "commit": installed.commit,
        "binary": installed.binary,
        "sha256": installed.sha256,
        "pinned": installed.pinned,
        "record": installed.record,
    });
    out.emit(&document, || {
        let mut table = FieldBlock::new();
        table.row(["installed".to_string(), installed.commit.clone()]);
        table.row(["from".to_string(), display_text(&installed.url)]);
        table.row([
            "binary".to_string(),
            display_text(&installed.binary.display().to_string()),
        ]);
        table.row(["sha256".to_string(), installed.sha256.clone()]);
        table.row([
            "pinned".to_string(),
            if installed.pinned {
                "yes: lunar hands this project's commands over to it".to_string()
            } else if installed.lock_pins {
                "no: lunar.lock pins another commit".to_string()
            } else {
                "no: lunar.lock pins no lunar (`lunar lock --tool` pins the running one)"
                    .to_string()
            },
        ]);
        table.render()
    })?;
    Ok(EXIT_OK)
}

/// `lunar tool list`.
pub(crate) fn cmd_tool_list(cli: &Cli, out: &Output) -> Result<u8> {
    let root = Project::discover(&start_dir(cli))?;
    let root = fs::canonicalize(&root)?;
    let (listed, record_problem) = installed::list(&root);
    if let Some(problem) = &record_problem {
        lunar_core::infra::progress::warn(&format!(
            "cannot read the record of installed lunars: {problem}"
        ));
    }
    let document = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "installs": listed,
        "record_problem": record_problem,
    });
    out.emit(&document, || {
        let mut table = Table::new(&["COMMIT", "PINNED", "RECORDED", "VERIFIED", "PROBLEM"]);
        let yes = |value: bool| if value { "yes" } else { "no" }.to_string();
        for entry in &listed {
            table.row([
                entry.commit.clone(),
                yes(entry.pinned),
                yes(entry.recorded),
                yes(entry.verified),
                entry
                    .problem
                    .as_deref()
                    .map_or_else(|| "-".to_string(), display_text),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}
