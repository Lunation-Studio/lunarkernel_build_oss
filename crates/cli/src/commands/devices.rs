// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use serde::Serialize;

use crate::commands::common::{Context, short};
use crate::output::{FieldBlock, Output, Table};
use lunar_core::config::lock::Lock;
use lunar_core::device::data::{self, FetchedRepo, FetchedSet, ReleaseDownloader, SetAction};
use lunar_core::infra::report::EXIT_OK;

pub(crate) fn cmd_devices_lock(ctx: &Context, out: &Output) -> Result<u8> {
    let fetcher = ctx.fetcher()?;
    let mut lock = Lock::load(&ctx.project.root)?;
    let reports = data::lock(&mut lock, &ctx.project.config.device_data, &fetcher)?;
    lock.save(&ctx.project.root)?;
    out.emit(&serde_json::json!({ "repositories": reports }), || {
        if reports.is_empty() {
            return "no device data repositories (devices in lunar.toml)".to_string();
        }
        let mut table = Table::new(&["URL", "REF", "COMMIT"]);
        for report in &reports {
            let commit = match &report.previous_commit {
                Some(previous) if previous != &report.commit => {
                    format!("{} (was {})", report.commit, short(previous))
                }
                _ => report.commit.clone(),
            };
            table.row([report.url.clone(), report.reference.clone(), commit]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_devices_show(ctx: &Context, out: &Output) -> Result<u8> {
    let lock = Lock::load(&ctx.project.root)?;
    let catalog = data::Catalog::load(&ctx.home, &ctx.project.config.device_data, &lock)?;
    let shown = data::show(&ctx.home, &catalog, &lock)?;
    out.emit(&serde_json::json!({ "repositories": shown }), || {
        if shown.is_empty() {
            return "no device data repositories (devices in lunar.toml)".to_string();
        }
        let mut text = String::new();
        for repo in &shown {
            let mut table = FieldBlock::new();
            table.row(["url".to_string(), repo.url.clone()]);
            table.row(["ref".to_string(), repo.reference.clone()]);
            table.row([
                "commit".to_string(),
                repo.commit.as_deref().map_or_else(
                    || "(not locked; run `lunar devices lock`)".to_string(),
                    |c| short(c).to_string(),
                ),
            ]);
            table.row([
                "fetched".to_string(),
                if repo.fetched {
                    "yes".to_string()
                } else {
                    "no (run `lunar devices fetch`)".to_string()
                },
            ]);
            if let (Some(name), Some(visibility)) = (&repo.name, repo.visibility) {
                table.row(["name".to_string(), name.clone()]);
                table.row([
                    "visibility".to_string(),
                    serde_json::to_value(visibility)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default(),
                ]);
            }
            table.row(["path".to_string(), repo.path.clone()]);
            text.push_str(&table.render());
            if !repo.sets.is_empty() {
                let mut sets = Table::new(&["MODULE SET", "FLAVOR", "STATE", "ASSET", "MB"]);
                for set in &repo.sets {
                    sets.row([
                        set.name.clone(),
                        set.flavor.clone(),
                        set.state.label().to_string(),
                        format!("{} {}", set.tag, set.file),
                        format!("{:.1}", set.size as f64 / 1e6),
                    ]);
                }
                text.push('\n');
                text.push_str(&sets.render());
            }
            text.push('\n');
        }
        text
    })?;
    Ok(EXIT_OK)
}

#[derive(Serialize)]
struct Fetched {
    repos: Vec<FetchedRepo>,
    sets: Vec<FetchedSet>,
}

fn action_label(action: SetAction) -> &'static str {
    match action {
        SetAction::UpToDate => "up to date",
        SetAction::Installed => "downloaded and imported",
        SetAction::Replaced => "downloaded and imported (replaced a copy that differed)",
        SetAction::Local => "local module set, not locked",
        SetAction::Missing => "in no data repository, not installed",
        SetAction::Unread => "unknown: a data repository was not read",
        SetAction::Failed => "FAILED",
    }
}

pub(crate) fn cmd_devices_fetch(ctx: &Context, out: &Output, profiles: &[String]) -> Result<u8> {
    ctx.home.ensure()?;
    let lock = Lock::load(&ctx.project.root)?;
    let devices = &ctx.project.config.device_data;

    let repos = data::fetch_repos(&ctx.home, &lock, devices)?;
    for repo in &repos {
        if let Some(error) = &repo.error {
            lunar_core::infra::progress::warn(&format!(
                "device data repository {}: {error}",
                repo.url
            ));
        }
    }
    let catalog = data::Catalog::load(&ctx.home, devices, &lock)?;
    let wanted = data::wanted_sets(&ctx.project, profiles)?;
    let sets = if devices.is_empty() {
        Vec::new()
    } else {
        data::fetch_sets(&ctx.home, &catalog, &wanted, &ReleaseDownloader)
    };
    for set in &sets {
        if let (SetAction::Failed | SetAction::Unread, Some(reason)) = (set.action, &set.reason) {
            lunar_core::infra::progress::warn(&format!("module set {}: {reason}", set.module_set));
        }
    }
    let fetched = Fetched { repos, sets };
    out.emit(&fetched, || {
        if fetched.repos.is_empty() {
            return "no device data repositories (devices in lunar.toml)".to_string();
        }
        let mut repos = Table::new(&["URL", "COMMIT", "SOURCE"]);
        for repo in &fetched.repos {
            repos.row([
                repo.url.clone(),
                short(&repo.commit).to_string(),
                match (&repo.error, repo.network) {
                    (Some(_), _) => "FAILED".to_string(),
                    (None, true) => "fetched".to_string(),
                    (None, false) => "cached".to_string(),
                },
            ]);
        }
        let mut text = repos.render();
        if !fetched.sets.is_empty() {
            let mut sets = Table::new(&["MODULE SET", "RESULT"]);
            for set in &fetched.sets {
                sets.row([set.module_set.clone(), action_label(set.action).to_string()]);
            }
            text.push('\n');
            text.push_str(&sets.render());
        }
        text
    })?;
    Ok(EXIT_OK)
}
