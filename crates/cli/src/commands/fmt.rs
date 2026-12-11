// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;

use anyhow::Result;

use crate::Cli;
use crate::commands::common::start_dir;
use crate::output::Output;
use lunar_core::config::Project;
use lunar_core::infra::report::{EXIT_OK, EXIT_VERIFY, display_text};
use lunar_core::infra::toml_fmt;

/// The `schema_version` of the `lunar fmt` document.
const SCHEMA_VERSION: u32 = 1;

/// `lunar fmt [--check] [PATH...]`: the project's TOML files, or `paths`.
/// It never loads the project or its lock, so it neither checks the tool
/// pin nor hands over to the pinned lunar: the vendor's format check runs
/// it on a tree that is no project.
pub(crate) fn cmd_fmt(cli: &Cli, out: &Output, check: bool, paths: &[PathBuf]) -> Result<u8> {
    let (files, cwd) = if paths.is_empty() {
        let root = Project::discover(&start_dir(cli))?;
        (toml_fmt::project_files(&root)?, root)
    } else {
        (paths.to_vec(), std::env::current_dir()?)
    };
    let outcome = toml_fmt::run(&files, &cwd, check)?;
    let document = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "check": check,
        "files": outcome.files.len(),
        // A path that is not UTF-8 cannot be a JSON string as it is.
        "changed": outcome
            .changed
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>(),
    });
    out.emit(&document, || {
        let verb = if check { "Would reformat" } else { "Formatted" };
        outcome
            .changed
            .iter()
            .map(|path| format!("{verb}: {}\n", display_text(&path.display().to_string())))
            .collect()
    })?;
    Ok(if check && !outcome.changed.is_empty() {
        EXIT_VERIFY
    } else {
        EXIT_OK
    })
}
