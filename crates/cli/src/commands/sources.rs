// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use serde::Serialize;

use crate::commands::common::{Context, start_dir};
use crate::output::{Output, Table, dash};
use crate::{Cli, Selection};
use lunar_core::config::lock::Lock;
use lunar_core::config::template_diff::{self, Change, FileDiff, FileStatus, KeyDiff};
use lunar_core::config::{Flavor, Generation, Project, TOOLCHAINS_FILE, source_file};
use lunar_core::infra::error::ConfigError;
use lunar_core::infra::remote::HttpFetcher;
use lunar_core::infra::report::{self, EXIT_OK, Status};
use lunar_core::source::{self, SyncResult, SyncStatus};
use lunar_core::tool;

fn generation_text(generation: Generation) -> String {
    match generation {
        Generation::Tree => "tree".to_string(),
        Generation::Value(n) => n.to_string(),
    }
}

#[derive(Serialize)]
struct SourceSummary<'a> {
    id: &'a str,
    flavor: Flavor,
    kind: &'static str,
    kernel: &'a str,
    kmi_branch: &'a str,
    kmi_generation: Generation,
    /// The file the source was read from: `sources/<id>.toml`.
    file: String,
}

pub(crate) fn cmd_sources_list(ctx: &Context, out: &Output) -> Result<u8> {
    let summaries: Vec<SourceSummary> = ctx
        .project
        .sources
        .values()
        .map(|source| SourceSummary {
            id: &source.id,
            flavor: source.flavor,
            kind: source.repo.kind().as_str(),
            kernel: &source.kernel,
            kmi_branch: &source.kmi.branch,
            kmi_generation: source.kmi.generation,
            file: source_file(&source.id),
        })
        .collect();
    out.emit(&serde_json::json!({ "sources": summaries }), || {
        let mut table = Table::new(&[
            "ID",
            "FLAVOR",
            "KIND",
            "KERNEL",
            "KMI BRANCH",
            "KMI GEN",
            "FILE",
        ]);
        for s in &summaries {
            table.row([
                s.id.to_string(),
                s.flavor.to_string(),
                s.kind.to_string(),
                s.kernel.to_string(),
                s.kmi_branch.to_string(),
                generation_text(s.kmi_generation),
                s.file.to_string(),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_sources_show(ctx: &Context, out: &Output, id: &str) -> Result<u8> {
    let source = ctx.project.source(id)?;
    let fetcher = HttpFetcher::new();
    let result = source::show_source(source, &fetcher);
    let config_text = source.to_toml()?;
    let mut document = serde_json::to_value(&result)?;
    if let Some(object) = document.as_object_mut() {
        object.insert("file".to_string(), source_file(&source.id).into());
    }
    out.emit(&document, || {
        let mut text = format!("# {} (resolved)\n{config_text}\n", source_file(&source.id));
        if !result.projects.is_empty() {
            let mut table = Table::new(&["PROJECT", "PATH", "REVISION", "KERNEL", "URL"]);
            for project in &result.projects {
                table.row([
                    project.name.clone(),
                    project
                        .path
                        .clone()
                        .unwrap_or_else(|| "(missing)".to_string()),
                    dash(project.revision.as_deref()),
                    if project.kernel { "yes" } else { "" }.to_string(),
                    dash(project.url.as_deref()),
                ]);
            }
            text.push_str(&table.render());
        }
        if let Some(error) = &result.manifest_error {
            text.push_str(&format!(
                "\nmanifest: {}: {error}\n",
                result.manifest_status.as_str()
            ));
        }
        text
    })?;
    Ok(result.manifest_status.exit_code())
}

pub(crate) fn cmd_sources_check(
    ctx: &Context,
    out: &Output,
    selection: &Selection,
    tag: Option<&str>,
) -> Result<u8> {
    let selected = ctx.select(selection)?;
    if let Some(tag) = tag {
        for source in &selected {
            source::validate_tag(source, tag)?;
        }
    }
    let fetcher = HttpFetcher::new();
    let checks = source::check_sources(&selected, &fetcher, tag);
    for check in &checks {
        if let Err(err) = check.save(&ctx.home) {
            lunar_core::infra::progress::warn(&format!("cannot cache {}: {err:#}", check.id));
        }
    }
    let status = report::overall(checks.iter().map(|c| c.status));
    let exit_code = status.exit_code();
    let document = serde_json::json!({
        "status": status,
        "exit_code": exit_code,
        "sources": checks,
    });
    out.emit(&document, || {
        let mut table = Table::new(&[
            "SOURCE",
            "STATUS",
            "KERNEL",
            "BRANCH",
            "KMI",
            "CLANG",
            "RUST",
            "PREBUILTS",
        ]);
        for check in &checks {
            let tree = check.tree.as_ref();
            table.row([
                check.id.clone(),
                check.status.as_str().to_string(),
                dash(tree.and_then(|t| t.kernel_version.as_deref())),
                dash(tree.and_then(|t| t.branch.as_deref())),
                dash(
                    tree.and_then(|t| t.kmi_generation)
                        .map(|g| g.to_string())
                        .as_deref(),
                ),
                dash(tree.and_then(|t| t.clang.as_deref())),
                dash(tree.map(|t| t.rust.as_str())),
                dash(tree.and_then(|t| t.toolchain_manifest_revision.as_deref())),
            ]);
        }
        let mut text = table.render();
        for check in &checks {
            if check.status == Status::Ok {
                continue;
            }
            text.push_str(&format!("\n{}: {}\n", check.id, check.status.as_str()));
            if let Some(error) = &check.error {
                text.push_str(&format!("  {error}\n"));
            }
            for item in check.mismatches() {
                text.push_str(&format!(
                    "  {}: expected {}, found {}\n",
                    item.name, item.expected, item.actual
                ));
            }
        }
        let ok = checks.iter().filter(|c| c.status == Status::Ok).count();
        text.push_str(&format!(
            "\n{ok}/{} sources ok ({})\n",
            checks.len(),
            status.as_str()
        ));
        text
    })?;
    Ok(exit_code)
}

pub(crate) fn cmd_sources_sync(ctx: &Context, out: &Output, selection: &Selection) -> Result<u8> {
    let selected = ctx.select(selection)?;
    let fetcher = HttpFetcher::new();
    let results = source::sync_sources(&selected, &fetcher);
    let exit_code = SyncResult::exit_code(&results);
    out.emit(&serde_json::json!({ "sources": results }), || {
        let mut table = Table::new(&[
            "SOURCE",
            "MANIFEST BRANCH",
            "DEFAULT REVISION",
            "PREBUILTS_REF",
            "STATUS",
        ]);
        for result in &results {
            table.row([
                result.id.clone(),
                dash(result.manifest_branch.as_deref()),
                dash(result.default_revision.as_deref()),
                result.configured.clone(),
                result.status.as_str().to_string(),
            ]);
        }
        let mut text = table.render();
        for result in &results {
            match (&result.status, &result.suggested_prebuilts_ref) {
                (SyncStatus::Outdated, Some(suggested)) => text.push_str(&format!(
                    "\n{}: set toolchain.prebuilts_ref = \"{suggested}\" in sources/{}.toml\n",
                    result.id, result.id
                )),
                _ => {
                    if let Some(error) = &result.error {
                        text.push_str(&format!("\n{}: {error}\n", result.id));
                    }
                }
            }
        }
        text
    })?;
    Ok(exit_code)
}

pub(crate) fn cmd_sources_tags(ctx: &Context, out: &Output, id: &str) -> Result<u8> {
    let source = ctx.project.source(id)?;
    let fetcher = HttpFetcher::new();
    let tags = source::list_tags(source, &fetcher)?;
    out.emit(&serde_json::json!({ "source": id, "tags": tags }), || {
        tags.iter().map(|tag| format!("{tag}\n")).collect()
    })?;
    Ok(EXIT_OK)
}

/// `lunar sources diff`: the project root only, not the loaded project, so
/// that it also works when this lunar rejects the project's files; the tool
/// pin is still checked, since the templates compared are this lunar's.
pub(crate) fn cmd_sources_diff(
    cli: &Cli,
    out: &Output,
    ids: &[String],
    apply: bool,
    keys: &[String],
) -> Result<u8> {
    let root = Project::discover(&start_dir(cli))?;
    crate::commands::delegate::maybe(cli, &root)?;
    let lock = Lock::load(&root)?;
    if let Some(err) = lock.tool_mismatch(&tool::running()) {
        if !cli.allow_tool_mismatch {
            return Err(err.into());
        }
        lunar_core::infra::progress::warn(&format!(
            "{} (--allow-tool-mismatch)",
            err.problems.join("; ")
        ));
    }
    let files = template_diff::diff(&root, ids)?;
    let mut applied = Vec::new();
    if apply {
        for key in keys {
            let found = files
                .iter()
                .flat_map(|f| &f.keys)
                .any(|k| &k.key == key && k.change.applies());
            if !found {
                return Err(ConfigError::new(format!(
                    "--key {key}: no compared file differs from its template at that key in a way --apply takes"
                ))
                .with_code("sources.key_unknown")
                .with_hint("pass a key that `lunar sources diff` marks with ~ or +, written as it prints it")
                .with_next("lunar sources diff")
                .into());
            }
        }
        let chosen: Vec<(&FileDiff, Vec<&KeyDiff>)> = files
            .iter()
            .map(|file| {
                let chosen = file
                    .keys
                    .iter()
                    .filter(|k| keys.is_empty() || keys.contains(&k.key))
                    .collect();
                (file, chosen)
            })
            .collect();
        applied = template_diff::apply(&root, &chosen)?;
    }
    let document = serde_json::json!({
        "schema_version": 1,
        "files": files,
        "applied": if apply { Some(&applied) } else { None },
    });
    out.emit(&document, || {
        let mut text = String::new();
        for file in &files {
            text.push_str(&file_text(file));
        }
        if apply {
            if applied.is_empty() {
                text.push_str("\nnothing to apply\n");
            }
            for file in &applied {
                text.push_str(&format!("\napplied to {}:\n", file.file));
                for key in &file.keys {
                    text.push_str(&format!("  {}\n", key_line(key)));
                }
            }
        }
        text
    })?;
    Ok(EXIT_OK)
}

fn file_text(file: &FileDiff) -> String {
    match file.status {
        FileStatus::Same => format!("{}: same as the template\n", file.file),
        FileStatus::NoTemplate => format!(
            "{}: lunar has no template of this source (the project's own), skipped\n",
            file.file
        ),
        FileStatus::Missing if file.file == TOOLCHAINS_FILE => format!(
            "{}: not in the project; write it with `lunar init`\n",
            file.file
        ),
        FileStatus::Missing => format!(
            "{}: not in the project; add it with `lunar init --source {}`\n",
            file.file,
            file.template.as_deref().unwrap_or_default()
        ),
        FileStatus::Differs => {
            let mut text = format!(
                "{} (template {}):\n",
                file.file,
                file.template.as_deref().unwrap_or_default()
            );
            for key in &file.keys {
                text.push_str(&format!("  {}\n", key_line(key)));
            }
            text
        }
    }
}

/// One key as the comparison prints it: `~` and `+` for what `--apply`
/// takes, `·` for what it keeps.
fn key_line(key: &KeyDiff) -> String {
    let items = template_diff::values_text;
    match &key.change {
        Change::Changed { project, template } => {
            format!("~ {}  {project} → {template}", key.key)
        }
        Change::Added { template } => format!("+ {} = {template}", key.key),
        Change::MissingItems { missing, extra } => {
            let mut line = format!("~ {}  lacks the template's {}", key.key, items(missing));
            if *extra > 0 {
                line.push_str(&format!("; the project's {extra} other items stay"));
            }
            line
        }
        Change::MoreItems { extra } => format!(
            "· {}  the project has {extra} more item{} (kept)",
            key.key,
            if *extra == 1 { "" } else { "s" }
        ),
        Change::ProjectOnly => format!("· {}  only in the project (kept)", key.key),
        Change::ProjectTable => format!(
            "· {}  the project has a table here, the template another value (kept)",
            key.key
        ),
    }
}
