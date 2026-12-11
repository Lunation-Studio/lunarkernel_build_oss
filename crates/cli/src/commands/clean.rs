// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, mb};
use crate::output::{Output, Table};
use lunar_core::infra::clean::{self, CleanOptions};
use lunar_core::infra::container::Podman;
use lunar_core::infra::report::EXIT_OK;

pub(crate) fn cmd_clean(ctx: &Context, out: &Output, options: CleanOptions) -> Result<u8> {
    let podman = Podman::new(&ctx.home, ctx.project.config.container.storage_driver)?;
    let report = clean::clean(&ctx.home, &podman, options)?;
    out.emit(&report, || {
        let (head, freed) = if report.dry_run {
            ("WOULD REMOVE", "would free")
        } else {
            ("REMOVED", "freed")
        };
        let mut table = Table::new(&[head, "SIZE MB"]);
        for item in &report.removed {
            table.row([item.path.clone(), mb(item.bytes)]);
        }
        let mut text = table.render();
        for kept in &report.kept {
            text.push_str(&format!("kept {kept}\n"));
        }
        text.push_str(&format!("{freed} {} MB\n", mb(report.freed_bytes)));
        text
    })?;
    Ok(EXIT_OK)
}
