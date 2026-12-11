// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, short};
use crate::output::{Output, Table};
use lunar_core::build::external;
use lunar_core::config::lock::Lock;
use lunar_core::infra::report::EXIT_OK;

pub(crate) fn cmd_external_lock(ctx: &Context, out: &Output, ids: &[String]) -> Result<u8> {
    let fetcher = ctx.fetcher()?;
    let mut lock = Lock::load(&ctx.project.root)?;
    let reports = external::lock(&mut lock, &ctx.project.config.externals, ids, &fetcher)?;
    // Locking every external also drops those lunar.toml no longer declares.
    let removed = if ids.is_empty() {
        external::drop_undeclared(&mut lock, &ctx.project.config.externals)
    } else {
        Vec::new()
    };
    lock.save(&ctx.project.root)?;
    out.emit(
        &serde_json::json!({ "externals": reports, "removed": removed }),
        || {
            let mut table = Table::new(&["ID", "REF", "COMMIT"]);
            for report in &reports {
                let commit = match &report.previous_commit {
                    Some(previous) if previous != &report.commit => {
                        format!("{} (was {})", report.commit, short(previous))
                    }
                    _ => report.commit.clone(),
                };
                table.row([report.id.clone(), report.reference.clone(), commit]);
            }
            for id in &removed {
                table.row([
                    id.clone(),
                    "-".to_string(),
                    "removed (no longer in lunar.toml)".to_string(),
                ]);
            }
            table.render()
        },
    )?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_external_show(ctx: &Context, out: &Output) -> Result<u8> {
    let lock = Lock::load(&ctx.project.root)?;
    let shown = external::show(&ctx.home, &lock, &ctx.project.config.externals)?;
    out.emit(&serde_json::json!({ "externals": shown }), || {
        let mut table = Table::new(&["ID", "REF", "COMMIT", "FETCHED", "URL", "PATH"]);
        for item in &shown {
            table.row([
                item.id.clone(),
                item.reference.clone(),
                item.commit
                    .as_deref()
                    .map_or_else(|| "(not locked)".to_string(), |c| short(c).to_string()),
                if item.fetched { "yes" } else { "no" }.to_string(),
                item.url.clone(),
                item.subdir.clone().unwrap_or_else(|| "-".to_string()),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_external_fetch(ctx: &Context, out: &Output, ids: &[String]) -> Result<u8> {
    ctx.home.ensure()?;
    let lock = Lock::load(&ctx.project.root)?;
    let fetched = external::fetch(&ctx.home, &lock, &ctx.project.config.externals, ids)?;
    out.emit(&serde_json::json!({ "externals": fetched }), || {
        let mut table = Table::new(&["ID", "COMMIT", "SOURCE", "PATH"]);
        for item in &fetched {
            table.row([
                item.id.clone(),
                short(&item.commit).to_string(),
                if item.network {
                    format!("downloaded ({:.0} s)", item.seconds)
                } else {
                    "cached".to_string()
                },
                item.path.clone(),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}
