// SPDX-License-Identifier: Apache-2.0
//! `lunar mcp`: the MCP server of `lunar-mcp`, started with the global
//! options of this command line, which every lunar it runs gets too.

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::Result;
use clap::ValueEnum as _;

use crate::commands::common::start_dir;
use crate::{Cli, McpCommand};
use lunar_core::ConfigError;
use lunar_core::config::Project;
use lunar_core::infra::report::EXIT_OK;

/// The global options that the server passes to each lunar it runs: the
/// project root it found (or `--project` as given, absolute, when it found
/// none), then the other options that change what a command reads.
fn global_options(cli: &Cli, root: Option<&PathBuf>) -> Vec<OsString> {
    let absolute = |path: &PathBuf| std::path::absolute(path).unwrap_or_else(|_| path.clone());
    let mut options: Vec<OsString> = Vec::new();
    let mut option = |name: &str, value: OsString| {
        let mut joined = OsString::from(format!("--{name}="));
        joined.push(value);
        options.push(joined);
    };
    match (root, &cli.project) {
        (Some(root), _) => option("project", root.clone().into_os_string()),
        (None, Some(project)) => option("project", absolute(project).into_os_string()),
        (None, None) => {}
    }
    if let Some(home) = &cli.home {
        option("home", absolute(home).into_os_string());
    }
    if let Some(runner) = cli.runner.and_then(|r| r.to_possible_value()) {
        option("runner", runner.get_name().into());
    }
    if let Some(toolchain) = cli.toolchain.and_then(|t| t.to_possible_value()) {
        option("toolchain", toolchain.get_name().into());
    }
    for code in &cli.warn {
        option("warn", code.into());
    }
    for code in &cli.allow {
        option("allow", code.into());
    }
    if cli.allow_tool_mismatch {
        options.push("--allow-tool-mismatch".into());
    }
    // Not --locked: the tools that write pass it themselves, the others
    // write no lock, and lunar takes the option once.
    options
}

pub(crate) fn cmd_mcp(cli: &Cli, command: Option<&McpCommand>) -> Result<u8> {
    let program = std::env::current_exe()?;
    // Without a project the server still starts: doctor and finding codes
    // need none, and every other tool reports project.not_found itself.
    let root = Project::discover(&start_dir(cli))
        .ok()
        .map(|root| std::fs::canonicalize(&root).unwrap_or(root));
    let global = global_options(cli, root.as_ref());
    match command {
        None => lunar_mcp::serve(program, global, root)?,
        Some(McpCommand::RunJob { id }) => {
            let root = root.ok_or_else(|| {
                ConfigError::new("lunar mcp run-job runs in a project")
                    .with_code("project.not_found")
                    .with_hint("it is started by lunar mcp with the project's --project")
            })?;
            lunar_mcp::run_job(program, global, root, id).map_err(|why| {
                ConfigError::new(format!("lunar mcp run-job: {why}")).with_code("runtime.failed")
            })?;
        }
    }
    Ok(EXIT_OK)
}
