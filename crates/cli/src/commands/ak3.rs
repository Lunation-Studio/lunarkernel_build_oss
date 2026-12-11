// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, mb, short};
use crate::output::{FieldBlock, Output};
use lunar_core::config::lock::Lock;
use lunar_core::infra::report::EXIT_OK;
use lunar_core::package::ak3;

pub(crate) fn cmd_ak3_fetch(ctx: &Context, out: &Output, update: bool) -> Result<u8> {
    ctx.home.ensure()?;
    let fetcher = ctx.fetcher()?;
    let mut lock = Lock::load(&ctx.project.root)?;
    let result = ak3::fetch(
        &ctx.home,
        &mut lock,
        &ctx.project.config.ak3,
        &fetcher,
        update,
    );
    lock.save(&ctx.project.root)?;
    let fetched = result?;
    out.emit(&fetched, || {
        let mut table = FieldBlock::new();
        table.row(["repo".to_string(), fetched.repo.clone()]);
        table.row(["ref".to_string(), fetched.reference.clone()]);
        table.row([
            "commit".to_string(),
            match &fetched.previous_commit {
                Some(previous) if previous != &fetched.commit => {
                    format!("{} (was {})", fetched.commit, short(previous))
                }
                _ => fetched.commit.clone(),
            },
        ]);
        table.row(["content sha256".to_string(), fetched.content_sha256.clone()]);
        table.row([
            "size".to_string(),
            format!("{} files, {} MB", fetched.files, mb(fetched.bytes)),
        ]);
        table.row([
            "source".to_string(),
            if fetched.network {
                "downloaded".to_string()
            } else {
                "cached".to_string()
            },
        ]);
        table.row(["path".to_string(), fetched.path.clone()]);
        table.render()
    })?;
    Ok(EXIT_OK)
}
