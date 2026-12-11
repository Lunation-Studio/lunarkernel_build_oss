// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::Selection;
use crate::commands::common::{Context, mb, short};
use crate::output::{Output, Table, dash};
use lunar_core::config::lock::Lock;
use lunar_core::infra::report::EXIT_OK;
use lunar_core::source::toolchain::{self, ComponentPlan, FetchOptions, Method};

pub(crate) fn cmd_toolchain_fetch(
    ctx: &Context,
    out: &Output,
    selection: &Selection,
    method: Method,
    update: bool,
) -> Result<u8> {
    let selected = ctx.select(selection)?;
    let mut plans: Vec<ComponentPlan> = Vec::new();
    for source in &selected {
        for plan in toolchain::plan_components(&ctx.project.toolchains, source)? {
            if !plans.contains(&plan) {
                plans.push(plan);
            }
        }
    }
    ctx.home.ensure()?;
    let fetcher = ctx.fetcher()?;
    let mut lock = Lock::load(&ctx.project.root)?;
    let options = FetchOptions { method, update };
    let mut fetched = Vec::new();
    // The lock is written once, after the last component, so that its
    // source changes are confirmed (or refused) together.
    for plan in &plans {
        let result = toolchain::fetch_component(&ctx.home, &mut lock, plan, &fetcher, options);
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                lock.save(&ctx.project.root)?;
                return Err(err);
            }
        };
        toolchain::log_fetch(&ctx.home, &result)?;
        fetched.push(result);
    }
    lock.save(&ctx.project.root)?;
    out.emit(&serde_json::json!({ "toolchains": fetched }), || {
        let mut table = Table::new(&[
            "COMPONENT",
            "VERSION",
            "COMMIT",
            "METHOD",
            "SIZE MB",
            "DOWNLOAD S",
            "MB/S",
            "PATH",
        ]);
        for item in &fetched {
            let downloaded = item.downloaded_bytes > 0;
            table.row([
                item.component.clone(),
                dash(Some(item.version.as_str()).filter(|v| !v.is_empty())),
                short(&item.commit).to_string(),
                item.method.clone(),
                if downloaded {
                    mb(item.downloaded_bytes)
                } else {
                    "-".to_string()
                },
                format!("{:.1}", item.seconds),
                item.mb_per_s
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".to_string()),
                item.path.clone(),
            ]);
        }
        let mut text = table.render();
        for item in &fetched {
            if let Some(reason) = &item.fallback_reason {
                text.push_str(&format!(
                    "\n{}: archive unavailable, used sparse checkout: {reason}\n",
                    item.component
                ));
            }
        }
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_toolchain_list(ctx: &Context, out: &Output) -> Result<u8> {
    let lock = Lock::load(&ctx.project.root)?;
    let rows = toolchain::list_installed(&ctx.home, &lock)?;
    out.emit(&serde_json::json!({ "toolchains": rows }), || {
        let mut table = Table::new(&[
            "COMPONENT",
            "VERSION",
            "COMMIT",
            "STATUS",
            "SIZE MB",
            "PATH",
        ]);
        for row in &rows {
            table.row([
                row.component.clone(),
                dash(Some(row.version.as_str()).filter(|v| !v.is_empty())),
                dash(row.commit.as_deref().map(short)),
                row.status.to_string(),
                mb(row.disk_bytes),
                row.path.clone(),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}
