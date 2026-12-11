// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::Context;
use crate::output::{FieldBlock, Output, Table};
use crate::{Cli, RunnerArg};
use lunar_core::config::lock::Lock;
use lunar_core::config::{self as lunar_config, PROJECT_FILE};
use lunar_core::infra::report::EXIT_OK;
use lunar_core::tool;

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// `lunar config show`: lunar.toml as written, or with `resolved` every
/// value the commands use with where it comes from.
pub(crate) fn cmd_config_show(
    ctx: &Context,
    cli: &Cli,
    out: &Output,
    resolved: bool,
) -> Result<u8> {
    let path = ctx.project.root.join(PROJECT_FILE);
    let text = std::fs::read_to_string(&path)?;
    if !resolved {
        let document = serde_json::json!({
            "schema_version": CONFIG_SCHEMA_VERSION,
            "file": path.display().to_string(),
            "text": text,
        });
        out.emit(&document, || format!("# {}\n{text}", path.display()))?;
        return Ok(EXIT_OK);
    }
    let mut values = lunar_config::config_values(&text, &ctx.project.config);
    for value in &mut values {
        match value.key.as_str() {
            "general.home" => {
                value.value = ctx.home.root().display().to_string().into();
                if cli.home.is_some() {
                    value.origin = "command line";
                } else if std::env::var_os("LUNAR_HOME").is_some_and(|v| !v.is_empty()) {
                    value.origin = "environment";
                }
            }
            "general.runner" => {
                if let Some(runner) = cli.runner {
                    value.value = match runner {
                        RunnerArg::Container => "container",
                        RunnerArg::Host => "host",
                    }
                    .into();
                    value.origin = "command line";
                }
            }
            _ => {}
        }
    }
    let document = serde_json::json!({
        "schema_version": CONFIG_SCHEMA_VERSION,
        "file": path.display().to_string(),
        "values": values,
    });
    out.emit(&document, || {
        let mut table = Table::new(&["KEY", "VALUE", "FROM"]);
        for value in &values {
            // Arrays of tables (vendor, external, devices) are summarized; --json has them whole.
            let shown = match &value.value {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Array(items) if items.iter().any(|i| i.is_object()) => {
                    format!("({} entries)", items.len())
                }
                other => other.to_string(),
            };
            table.row([value.key.clone(), shown, value.origin.to_string()]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

/// `lunar lock --tool`: pins the running lunar in `lunar.lock [lunar]`.
pub(crate) fn cmd_lock_tool(ctx: &Context, out: &Output) -> Result<u8> {
    let running = tool::running();
    let mut lock = Lock::load(&ctx.project.root)?;
    let previous = lock.lunar.clone();
    lock.set_tool(&running, ctx.project.config.tool.url())?;
    let changed = lock.save(&ctx.project.root)?;
    let document = serde_json::json!({
        "version": running.version,
        "commit": running.commit,
        "previous": previous,
        "changed": changed,
    });
    out.emit(&document, || {
        let mut table = FieldBlock::new();
        table.row(["lunar".to_string(), running.version.clone()]);
        table.row([
            "locked".to_string(),
            format!(
                "{}{}",
                running.describe(),
                match (&previous, changed) {
                    (_, false) => ", unchanged".to_string(),
                    (Some(previous), true) =>
                        format!(", was {} at {}", previous.version, previous.commit),
                    (None, true) => ", newly pinned".to_string(),
                }
            ),
        ]);
        table.render()
    })?;
    Ok(EXIT_OK)
}
