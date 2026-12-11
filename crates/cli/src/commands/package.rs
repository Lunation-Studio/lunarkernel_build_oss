// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, package_rows};
use crate::output::{FieldBlock, Output};
use lunar_core::build::{self};
use lunar_core::infra::report::EXIT_OK;
use lunar_core::package;
use lunar_core::package::ak3;

pub(crate) fn cmd_package(ctx: &Context, out: &Output, build_id: &str, force: bool) -> Result<u8> {
    ctx.home.ensure()?;
    package::BuildInfo::read(&ctx.home.join(build::dist_relative(build_id))?)?;
    let fetcher = ctx.fetcher()?;
    let installed = ak3::ensure(
        &ctx.home,
        &ctx.project.root,
        &ctx.project.config.ak3,
        &fetcher,
    )?;
    let record = package::package(&ctx.project, &ctx.home, build_id, &installed, force)?;
    let document = serde_json::json!({ "build": build_id, "package": record });
    out.emit(&document, || {
        let mut table = FieldBlock::new();
        table.row(["build id".to_string(), build_id.to_string()]);
        package_rows(&mut table, &record);
        if record.unchanged {
            table.row([
                "status".to_string(),
                "identical to the existing package".to_string(),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}
