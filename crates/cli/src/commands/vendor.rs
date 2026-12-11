// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;

use crate::commands::common::Context;
use crate::output::{FieldBlock, Output, Table, count, dash, fold, fold_key, folded_line, quote};
use lunar_core::build::branch_vendor::BranchVendorLock;
use lunar_core::build::levels;
use lunar_core::build::problem::Level;
use lunar_core::build::vendor::{self, KernelTree, ListedFeature, LockedVendorReport, VendorList};
use lunar_core::build::vendor_manifest::VendorDep;
use lunar_core::infra::report::{EXIT_CONFIG, EXIT_OK, display_lines};

fn deps(entries: &[VendorDep]) -> String {
    entries
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn cmd_vendor_lock(ctx: &Context, out: &Output) -> Result<u8> {
    ctx.home.ensure()?;
    let report = vendor::lock(&ctx.project, &ctx.home)?;
    for shown in &report.vendors {
        let warnings = match shown {
            LockedVendorReport::Single(result) => &result.warnings,
            LockedVendorReport::Branches(result) => &result.warnings,
        };
        for warning in warnings {
            lunar_core::infra::progress::warn(warning);
        }
    }
    out.emit(&report, || {
        let mut text = String::new();
        for (i, shown) in report.vendors.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&match shown {
                LockedVendorReport::Single(result) => lunar_block(result),
                LockedVendorReport::Branches(result) => branches_block(result),
            });
        }
        for id in &report.removed {
            text.push_str(&format!(
                "\nvendor {id}: removed from lunar.lock (no longer in lunar.toml)\n"
            ));
        }
        text
    })?;
    Ok(EXIT_OK)
}

fn lunar_block(result: &vendor::VendorLockResult) -> String {
    let mut table = FieldBlock::new();
    table.row(["vendor".to_string(), result.id.clone()]);
    table.row(["url".to_string(), result.url.clone()]);
    table.row(["local".to_string(), result.local.clone()]);
    table.row([
        "locked".to_string(),
        format!(
            "{} ({}{})",
            result.commit,
            match (&result.tag, result.branch) {
                (Some(tag), _) => format!("tag {tag}"),
                (None, branch) => branch.unwrap_or_default().to_string(),
            },
            if result.changed {
                format!(", was {}", dash(result.previous.as_deref()))
            } else {
                ", unchanged".to_string()
            }
        ),
    ]);
    if result.dirty {
        table.row([
            "working tree".to_string(),
            format!("{} uncommitted change(s)", result.dirty_files.len()),
        ]);
    }
    for plugin in &result.plugins {
        table.row([
            "plugin".to_string(),
            format!(
                "{} ({}, permission {})",
                plugin.name,
                plugin.path,
                plugin.permission.shown()
            ),
        ]);
    }
    for plugin in &result.overridden {
        table.row([
            "plugin".to_string(),
            format!(
                "{} ({}, not locked: the project's plugin of that name wins)",
                plugin.name, plugin.path
            ),
        ]);
    }
    table.render()
}

/// A vendor locked per KMI branch: one row per KMI branch with its commit,
/// whether it changed and how many module groups it has.
fn branches_block(result: &BranchVendorLock) -> String {
    let mut table = FieldBlock::new();
    table.row(["vendor".to_string(), result.id.clone()]);
    table.row(["url".to_string(), result.url.clone()]);
    table.row(["local".to_string(), result.local.clone()]);
    table.row(["ref".to_string(), result.reference.clone()]);
    for row in &result.branches {
        let locked = match &row.commit {
            None => "not present".to_string(),
            Some(commit) => format!(
                "{commit} ({}{}, {} group(s))",
                row.state,
                match (&row.previous, row.state) {
                    (Some(previous), "changed") => format!(", was {previous}"),
                    _ => String::new(),
                },
                row.groups.len()
            ),
        };
        table.row([row.branch.clone(), locked]);
    }
    if result.dirty {
        table.row([
            "working tree".to_string(),
            format!("{} uncommitted change(s)", result.dirty_files.len()),
        ]);
    }
    table.render()
}

/// `lunar vendor add <[index/]id>[@<tag>]... [--local <dir>] [--allow-yanked]`.
pub(crate) fn cmd_vendor_add(
    ctx: &Context,
    out: &Output,
    vendors: &[String],
    local: Option<String>,
    allow_yanked: bool,
) -> Result<u8> {
    use lunar_core::build::vendor_change::{self, AddOptions, AddRequest};
    ctx.home.ensure()?;
    let options = AddOptions {
        requests: vendors
            .iter()
            .map(|v| AddRequest::parse(v))
            .collect::<Result<_>>()?,
        local,
        allow_yanked,
    };
    let confirmer = lunar_core::config::trust::confirmer();
    let report = vendor_change::add(&ctx.project, &ctx.home, &options, confirmer.as_deref())?;
    out.emit(&report, || {
        let mut table = Table::new(&[]);
        for added in &report.vendors {
            table.row([
                format!("added {}", added.id),
                added.tag.clone(),
                added.commit.clone(),
                format!(
                    "{} ({})",
                    added.local,
                    if added.created {
                        "new clone, checked out"
                    } else {
                        "existing clone, not checked out"
                    }
                ),
            ]);
        }
        let mut text = table.render();
        for note in &report.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        text.push_str(&format!("wrote {}\n", report.written.join(", ")));
        if !report.next.is_empty() {
            text.push_str("\nnext:\n");
            for step in &report.next {
                text.push_str(&format!("  {step}\n"));
            }
        }
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_vendor_update(
    ctx: &Context,
    out: &Output,
    ids: &[String],
    tag: Option<String>,
    allow_yanked: bool,
) -> Result<u8> {
    use lunar_core::build::vendor_change::{self, UpdateOptions};
    ctx.home.ensure()?;
    let options = UpdateOptions {
        ids: ids.to_vec(),
        tag,
        allow_yanked,
    };
    let confirmer = lunar_core::config::trust::confirmer();
    let report = vendor_change::update(&ctx.project, &ctx.home, &options, confirmer.as_deref())?;
    out.emit(&report, || {
        let mut table = Table::new(&[]);
        for updated in &report.updated {
            table.row([
                format!("updated {}", updated.id),
                format!("{} -> {}", updated.previous_tag, updated.tag),
                updated.commit.clone(),
                format!(
                    "{} ({})",
                    updated.local,
                    if updated.created {
                        "new clone, checked out"
                    } else {
                        "existing clone, not checked out"
                    }
                ),
            ]);
        }
        for added in &report.added {
            table.row([
                format!("added {}", added.id),
                added.tag.clone(),
                added.commit.clone(),
                format!(
                    "{} ({})",
                    added.local,
                    if added.created {
                        "new clone, checked out"
                    } else {
                        "existing clone, not checked out"
                    }
                ),
            ]);
        }
        let mut text = table.render();
        for updated in &report.updated {
            for change in &updated.changes {
                text.push_str(&format!("{}: {change}\n", updated.id));
            }
        }
        for skipped in &report.skipped {
            text.push_str(&format!("skipped {}: {}\n", skipped.id, skipped.reason));
        }
        for note in &report.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        if report.written.is_empty() {
            text.push_str("wrote nothing\n");
        } else {
            text.push_str(&format!("wrote {}\n", report.written.join(", ")));
        }
        if !report.next.is_empty() {
            text.push_str("\nnext:\n");
            for step in &report.next {
                text.push_str(&format!("  {step}\n"));
            }
        }
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_vendor_remove(ctx: &Context, out: &Output, id: &str) -> Result<u8> {
    use lunar_core::build::vendor_change;
    ctx.home.ensure()?;
    let confirmer = lunar_core::config::trust::confirmer();
    let report = vendor_change::remove(&ctx.project, &ctx.home, id, confirmer.as_deref())?;
    out.emit(&report, || {
        let mut text = format!("removed {} ({})\n", report.id, report.url);
        for note in &report.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        text.push_str(&format!("wrote {}\n", report.written.join(", ")));
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_vendor_show(ctx: &Context, out: &Output) -> Result<u8> {
    ctx.home.ensure()?;
    let result = vendor::show(&ctx.project, &ctx.home)?;
    out.emit(&result, || {
        let mut text = String::new();
        for (i, shown) in result.vendors.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            let mut table = FieldBlock::new();
            table.row(["vendor".to_string(), shown.id.clone()]);
            if let Some(error) = &shown.error {
                table.row(["vendor.toml".to_string(), format!("error: {error}")]);
            } else if let Some(manifest) = shown.manifest.as_ref().filter(|m| !m.features) {
                table.row(["name".to_string(), manifest.name.clone()]);
                table.row(["namespace".to_string(), "(without features)".to_string()]);
                table.row([
                    "visibility".to_string(),
                    manifest.visibility.as_str().to_string(),
                ]);
                if !manifest.requires.is_empty() {
                    table.row(["requires".to_string(), deps(&manifest.requires)]);
                }
                for plugin in &manifest.plugins {
                    table.row(["plugin".to_string(), plugin.clone()]);
                }
            } else if let Some(manifest) = &shown.manifest {
                table.row(["name".to_string(), manifest.name.clone()]);
                table.row([
                    "namespace".to_string(),
                    if manifest.namespace.is_empty() {
                        "(root)".to_string()
                    } else {
                        manifest.namespace.clone()
                    },
                ]);
                table.row([
                    "visibility".to_string(),
                    manifest.visibility.as_str().to_string(),
                ]);
                table.row(["branches".to_string(), manifest.branches.join(", ")]);
                if !manifest.requires.is_empty() {
                    table.row(["requires".to_string(), deps(&manifest.requires)]);
                }
                for member in &manifest.members {
                    let summary = match (&member.id, &member.visibility) {
                        (Some(id), Some(visibility)) => format!(
                            "{id} ({}, {}, branches {}{})",
                            member.dir,
                            visibility.as_str(),
                            member.branches.join(", "),
                            if member.requires.is_empty() {
                                String::new()
                            } else {
                                format!(", requires {}", deps(&member.requires))
                            }
                        ),
                        _ => format!(
                            "{} (vendor.toml missing or invalid: lunar vendor check)",
                            member.dir
                        ),
                    };
                    table.row(["member".to_string(), summary]);
                }
            } else {
                table.row([
                    "vendor.toml".to_string(),
                    "missing or invalid (lunar vendor check)".to_string(),
                ]);
            }
            table.row(["url".to_string(), shown.url.clone()]);
            table.row([
                "local".to_string(),
                format!(
                    "{}{}",
                    shown.local,
                    if shown.local_exists { "" } else { " (missing)" }
                ),
            ]);
            match &shown.reference {
                None => {
                    table.row(["locked".to_string(), dash(shown.locked_commit.as_deref())]);
                    table.row(["local HEAD".to_string(), dash(shown.local_head.as_deref())]);
                    match &shown.tag {
                        Some(tag) => {
                            table.row([format!("tag {tag}"), dash(shown.local_tag.as_deref())])
                        }
                        None => {
                            table.row(["local main".to_string(), dash(shown.local_main.as_deref())])
                        }
                    }
                }
                Some(reference) => {
                    table.row(["ref".to_string(), reference.clone()]);
                    table.row(["local HEAD".to_string(), dash(shown.local_head.as_deref())]);
                    for branch in &shown.branches {
                        table.row([
                            branch.branch.clone(),
                            format!(
                                "{} ({} group(s): {})",
                                branch.locked_commit,
                                branch.groups.len(),
                                branch.state
                            ),
                        ]);
                    }
                }
            }
            table.row([
                "working tree".to_string(),
                if shown.dirty { "dirty" } else { "clean" }.to_string(),
            ]);
            table.row(["state".to_string(), shown.state.to_string()]);
            if let Some(note) = &shown.note {
                table.row(["note".to_string(), note.clone()]);
            }
            text.push_str(&table.render());
        }
        text
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_vendor_list(
    ctx: &Context,
    out: &Output,
    tree: bool,
    selected: &vendor::Selected,
) -> Result<u8> {
    let index = vendor::selected_index_checked(&ctx.project, &ctx.home, selected)?;
    let result = vendor::list_of(&selected.root, &index);
    out.emit(&result, || {
        if tree {
            render_tree(&result)
        } else {
            let mut table = Table::new(&["ID", "MODES", "BRANCHES", "ALIASES"]);
            for feature in &result.features {
                table.row(feature_cells(feature, &feature.id));
            }
            table.render()
        }
    })?;
    Ok(EXIT_OK)
}

fn feature_cells(feature: &ListedFeature, name: &str) -> [String; 4] {
    let list = |items: &[String]| {
        if items.is_empty() {
            "-".to_string()
        } else {
            items.join(",")
        }
    };
    [
        name.to_string(),
        list(&feature.modes),
        list(&feature.branches),
        list(&feature.aliases),
    ]
}

/// The features grouped by directory: each directory on its own line with
/// its subsystem.toml title, the features below it indented.
fn render_tree(result: &VendorList) -> String {
    let mut table = Table::new(&["ID", "MODES", "BRANCHES", "ALIASES", "TITLE"]);
    let mut shown: Vec<String> = Vec::new();
    for feature in &result.features {
        let segments: Vec<&str> = feature.id.split('/').collect();
        for depth in 1..segments.len() {
            let dir = segments[..depth].join("/");
            if shown.contains(&dir) {
                continue;
            }
            let title = result
                .subsystems
                .iter()
                .find(|s| s.dir == dir)
                .and_then(|s| s.title.clone())
                .unwrap_or_default();
            let name = format!("{}{}/", "  ".repeat(depth - 1), segments[depth - 1]);
            let mut cells = vec![String::new(); 5];
            cells[0] = name;
            cells[4] = title;
            table.row(cells);
            shown.push(dir);
        }
        let depth = segments.len() - 1;
        let name = format!("{}{}", "  ".repeat(depth), segments[depth]);
        let mut cells = feature_cells(feature, &name).to_vec();
        cells.push(String::new());
        table.row(cells);
    }
    table.render()
}

pub(crate) fn cmd_vendor_check(
    ctx: &Context,
    out: &Output,
    ids: &[String],
    source: Option<&str>,
    selected: &vendor::Selected,
) -> Result<u8> {
    let root = &selected.root;
    let kernel = match source {
        Some(id) => {
            ctx.home.ensure()?;
            Some(vendor::kernel_tree(&ctx.project, &ctx.home, id)?)
        }
        None => None,
    };
    if let Some(KernelTree::Symbols(symbols)) = &kernel {
        lunar_core::infra::progress::detail(&format!(
            "kernel symbols: {} from {}",
            symbols.len(),
            symbols.origin
        ));
    }
    let (mut result, _) = vendor::check_selected(
        &ctx.project,
        &ctx.home,
        &vendor::VendorInput::locked(),
        selected,
        ids,
        kernel.as_ref(),
    )?;
    // The vendors of source repositories are read from their locked commits,
    // whatever tree --vendor-dir names for the lunar vendor.
    if ids.is_empty() {
        vendor::check_branch_vendors(&ctx.project, &ctx.home, &mut result)?;
        // The lock audit reads lunar.lock and the locked commits only,
        // apart from the working tree's checks above.
        vendor::check_lock(&ctx.project, &ctx.home, &mut result)?;
    }
    out.emit(&result, || {
        // A message quotes what a vendor wrote: escaped for the terminal.
        let paint = out.paint();
        let mut text = String::new();
        let problems: Vec<_> = result.problems().collect();
        let keys: Vec<String> = problems
            .iter()
            .map(|p| fold_key(p.code, p.level.as_str(), &p.message))
            .collect();
        for (index, more) in fold(&keys, out.is_verbose()) {
            let p = problems[index];
            let line = p.line.map(|l| format!(":{l}")).unwrap_or_default();
            text.push_str(&format!(
                "{} {} {}{line} {}\n",
                p.code,
                paint.level(p.level),
                display_lines(&p.file),
                display_lines(&p.message)
            ));
            if let Some(line) = p.line {
                text.push_str(&quote(root, &p.file, line, p.column));
            }
            if more > 0 {
                text.push_str(&folded_line(more));
            }
        }
        text.push_str(&format!(
            "{}: {}, {}, {}\n",
            count(
                result.features.iter().filter(|f| !f.id.is_empty()).count(),
                "feature"
            ),
            count(result.count(Level::Error), "error"),
            count(result.count(Level::Warning), "warning"),
            count(result.count(Level::Note), "note")
        ));
        for line in levels::summary_lines(
            result.problems().filter(|p| p.downgraded).map(|p| p.code),
            &result.suppressed,
        ) {
            text.push_str(&format!("{line}\n"));
        }
        text
    })?;
    Ok(if result.count(Level::Error) > 0 {
        EXIT_CONFIG
    } else {
        EXIT_OK
    })
}

/// Rewrites the goldens of the selected features in the vendor working tree and lists the
/// files that changed.
pub(crate) fn cmd_vendor_bless(
    ctx: &Context,
    out: &Output,
    ids: &[String],
    renew: &[String],
    selected: &vendor::Selected,
) -> Result<u8> {
    let root = &selected.root;
    let today = lunar_core::source::version::Date::today_utc();
    let scan = |index: &lunar_core::build::index::VendorIndex,
                features: &std::collections::BTreeSet<String>| {
        lunar_core::kmi::scan::scan_composed(
            &ctx.project,
            &ctx.home,
            root,
            selected.id(),
            index,
            features.iter().map(String::as_str),
        )
    };
    let index = || {
        vendor::selected_view(
            &ctx.project,
            &ctx.home,
            &vendor::VendorInput::locked(),
            selected,
        )
    };
    let result = lunar_core::build::bless::bless_with(
        root,
        selected.id(),
        &index,
        ids,
        renew,
        today,
        &scan,
    )?;
    out.emit(&result, || {
        let mut text = String::new();
        for file in &result.changed {
            text.push_str(&format!("{} {}\n", file.action, display_lines(&file.file)));
        }
        text.push_str(&format!(
            "{} feature(s) blessed, {} file(s) changed; review the diff\n",
            result.features.len(),
            result.changed.len()
        ));
        text
    })?;
    Ok(EXIT_OK)
}

/// Prints the generated files of a v2 feature, each after a `==> <path> <==`
/// line (`==> <path> (appended) <==` for a block appended to a source).
///
/// A render failure exits 1, and so do a failure to read lunar's tree
/// when no repository is named (no `--vendor`, and a `--vendor-dir`
/// without an ID) and a failure to read its index with no other
/// repository with features beside it. An error in selecting the
/// repository that `--vendor` or `--vendor-dir <id>=` names, and an error
/// in reading the index beside another repository with features, keep
/// their codes, hints and next commands, and exit with the code of their
/// error (4 for a configuration error).
pub(crate) fn cmd_vendor_render(
    ctx: &Context,
    out: &Output,
    name: &str,
    module: bool,
    with: &[String],
    vendor: Option<&str>,
    vendor_dir: &Option<crate::VendorDir>,
) -> Result<u8> {
    // A failure to render keeps its plain message, as it always had, and
    // so does a failure to read lunar's tree when no repository is named
    // (no --vendor, and a --vendor-dir without an ID); `--vendor` and
    // `--vendor-dir <id>=` keep the selector's codes, hints and next
    // commands, and so does the index beside another repository with
    // features.
    let plain = |err: anyhow::Error| anyhow::anyhow!("{err:#}");
    ctx.home.ensure().map_err(plain)?;
    let named = vendor.is_some() || vendor_dir.as_ref().is_some_and(|arg| arg.id.is_some());
    let selected = match crate::select(ctx, vendor, vendor_dir) {
        Ok(selected) => selected,
        Err(err) if !named => return Err(plain(err)),
        Err(err) => return Err(err),
    };
    let files = vendor::render_selected(&ctx.project, &ctx.home, &selected, name, module, with)?;
    out.emit(&serde_json::json!({ "files": files }), || {
        files
            .iter()
            .enumerate()
            .map(|(i, f)| {
                format!(
                    "{}==> {}{} <==\n{}",
                    if i == 0 { "" } else { "\n" },
                    f.path,
                    if f.appended { " (appended)" } else { "" },
                    f.text
                )
            })
            .collect()
    })?;
    Ok(EXIT_OK)
}
