// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, mb};
use crate::output::{FieldBlock, Output};
use lunar_core::config::lock::Lock;
use lunar_core::infra::report::EXIT_OK;
use lunar_core::source::fetch;

pub(crate) fn cmd_fetch(
    ctx: &Context,
    out: &Output,
    id: &str,
    tag: Option<&str>,
    worktree: Option<&str>,
    remove_worktree: Option<&str>,
) -> Result<u8> {
    let source = ctx.project.source(id)?;
    ctx.home.ensure()?;
    if let Some(build_id) = remove_worktree {
        fetch::remove_worktree(&ctx.home, source, build_id)?;
        out.emit(
            &serde_json::json!({ "source": id, "removed_worktree": build_id }),
            || format!("removed work tree {build_id}\n"),
        )?;
        return Ok(EXIT_OK);
    }
    let fetcher = ctx.fetcher()?;
    let tag = fetch::resolve_tag(source, tag, &fetcher)?;
    let mut lock = Lock::load(&ctx.project.root)?;
    let fetched = fetch::fetch_source(&ctx.home, &mut lock, source, &tag)?;
    lock.save(&ctx.project.root)?;
    let worktree_path = match worktree {
        Some(build_id) => Some(fetch::create_worktree(&ctx.home, source, &tag, build_id)?),
        None => None,
    };
    let document = serde_json::json!({
        "source": &fetched,
        "worktree": worktree_path.as_ref().map(|p| p.display().to_string()),
    });
    out.emit(&document, || {
        let mut table = FieldBlock::new();
        table.row(["source".to_string(), fetched.id.clone()]);
        table.row(["tag".to_string(), fetched.tag.clone()]);
        table.row(["commit".to_string(), fetched.commit.clone()]);
        table.row([
            "network".to_string(),
            if fetched.network { "fetched" } else { "cached" }.to_string(),
        ]);
        table.row(["seconds".to_string(), format!("{:.1}", fetched.seconds)]);
        table.row([
            "bare repo".to_string(),
            format!("{} ({} MB)", fetched.bare_repo, mb(fetched.bare_repo_bytes)),
        ]);
        if let Some(path) = &worktree_path {
            table.row(["worktree".to_string(), path.display().to_string()]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}
