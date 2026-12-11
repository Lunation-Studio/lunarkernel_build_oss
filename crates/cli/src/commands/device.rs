// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::Context;
use crate::output::{Output, Table, count, dash, fields};
use lunar_core::config::device::{
    LayerData, ResolvedDevice, module_set_name, per_stock, stock_note,
};
use lunar_core::device::gaps::{self, GapOptions, GapStatus};
use lunar_core::infra::report::EXIT_OK;

pub(crate) fn cmd_device_list(ctx: &Context, out: &Output) -> Result<u8> {
    let result = ctx.project.devices.list();
    out.emit(&result, || {
        let mut table = Table::new(&["DEVICE", "NAME", "SOC", "OEM", "BRANCH", "STATUS", "SOURCE"]);
        for device in &result.devices {
            for (index, branch) in device.branches.iter().enumerate() {
                let first = index == 0;
                let cell = |value: String| if first { value } else { String::new() };
                table.row([
                    cell(device.id.clone()),
                    cell(dash(device.name.as_deref())),
                    cell(device.soc.clone()),
                    cell(device.oem.clone()),
                    branch.branch.clone(),
                    branch.status.as_str().to_string(),
                    branch.source.clone(),
                ]);
            }
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

fn list(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

fn render_layer(layer: &LayerData) -> String {
    let mut text = format!("{} {}", layer.origin.layer, layer.origin.file);
    if !layer.present {
        text.push_str(" (no table for this branch)");
    }
    text.push('\n');
    text.push_str(&format!("  features: {}\n", list(&layer.listed.features)));
    for feature in &layer.listed.feature_settings {
        let mut items = Vec::new();
        if let Some(mode) = feature.mode {
            items.push(format!("mode {mode}"));
        }
        for (kind, settings) in [("config", &feature.config), ("params", &feature.params)] {
            for setting in settings {
                items.push(format!("{kind} {}={}", setting.key, setting.value));
            }
        }
        text.push_str(&format!(
            "  feature {}: {}\n",
            feature.name,
            items.join(", ")
        ));
    }
    if !layer.exclude.is_empty() {
        text.push_str(&format!("  exclude: {}\n", list(&layer.exclude)));
    }
    for value in &layer.defconfig {
        text.push_str(&format!("  defconfig: {}={}\n", value.symbol, value.value));
    }
    for slots in &layer.vendor_slots {
        text.push_str(&format!(
            "  vendor_slots: {} = {}\n",
            slots.module,
            list(&slots.slots)
        ));
    }
    for (feature, relation) in &layer.relations {
        for (kind, targets) in [
            ("requires", &relation.requires),
            ("conflicts", &relation.conflicts),
        ] {
            for target in targets {
                text.push_str(&format!("  relation: {feature} {kind} {target}\n"));
            }
        }
    }
    if let Some(notes) = &layer.notes {
        text.push_str(&format!("  notes: {notes}\n"));
    }
    text
}

pub(crate) fn cmd_device_show(
    ctx: &Context,
    out: &Output,
    device: &str,
    branch: &str,
    resolved: bool,
) -> Result<u8> {
    let devices = &ctx.project.devices;
    if !resolved {
        let result = devices.show(device, branch)?;
        out.emit(&result, || {
            result
                .layers
                .iter()
                .map(render_layer)
                .collect::<Vec<_>>()
                .join("\n")
        })?;
        return Ok(EXIT_OK);
    }
    // One merge per stock file. A stock file whose merge fails does not hide
    // the others: they are shown, its error goes to stderr and the command
    // fails.
    let (result, failed) = devices.show_resolved(device, branch)?;
    let merges: Vec<_> = std::iter::once(&result.resolved)
        .chain(&result.other_stocks)
        .collect();
    let warnings = per_stock(
        merges
            .iter()
            .map(|m| (m.stock.clone(), m.warnings.clone()))
            .collect(),
    );
    for (warning, stocks) in warnings {
        match stocks {
            None => lunar_core::infra::progress::warn(&warning),
            Some(stocks) => {
                lunar_core::infra::progress::warn(&format!("{warning} ({})", stock_note(&stocks)))
            }
        }
    }
    out.emit(&result, || {
        merges
            .iter()
            .map(|r| render_resolved(r))
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    // Reported like any other failed command, after the merges that
    // succeeded: every failed stock file's problems, with the first one's
    // code, hint and next.
    let mut failed = failed.into_iter();
    if let Some(first) = failed.next() {
        let mut error = first.error;
        error.problems.extend(failed.flat_map(|f| f.error.problems));
        return Err(error.into());
    }
    Ok(EXIT_OK)
}

fn render_resolved(r: &ResolvedDevice) -> String {
    let mut head = vec![
        ("source", r.source.clone()),
        ("status", r.status.as_str().to_string()),
    ];
    if let Some(stock) = &r.stock {
        head.push(("stock", stock.clone()));
    }
    head.push((
        "module sets",
        // The merge's own module set: the top-level merge of the JSON lists
        // those of every stock file.
        match &r.stock {
            Some(stock) => module_set_name(&r.device, stock),
            None => list(&r.module_sets),
        },
    ));
    let mut text = format!(
        "device {} (branch {})\n{}",
        r.device,
        r.branch,
        fields(2, &head)
    );
    let mut section = |title: &str, table: Table| {
        if !table.is_empty() {
            text.push_str(&format!("\n{title}\n{}", table.render_indented(2)));
        }
    };
    let mut features = Table::new(&["FEATURE", "LAYER", "FILE"]);
    let mut settings = Table::new(&["SETTING", "VALUE", "LAYER", "FILE"]);
    for feature in &r.features {
        features.row([
            feature.name.clone(),
            feature.origin.layer.to_string(),
            feature.origin.file.clone(),
        ]);
        for (kind, items) in [("config", &feature.config), ("params", &feature.params)] {
            for setting in items {
                settings.row([
                    format!("{} {kind}.{}", feature.name, setting.key),
                    setting.value.to_string(),
                    setting.origin.layer.to_string(),
                    setting.origin.file.clone(),
                ]);
            }
        }
    }
    section("features", features);
    section("feature settings", settings);
    let mut excluded = Table::new(&["FEATURE", "LAYER", "FILE"]);
    for item in &r.excluded {
        excluded.row([
            item.name.clone(),
            item.excluded_by.layer.to_string(),
            item.excluded_by.file.clone(),
        ]);
    }
    section("excluded", excluded);
    let mut defconfig = Table::new(&["LINE", "LAYER", "FILE"]);
    for value in &r.defconfig {
        defconfig.row([
            value.line(),
            value.origin.layer.to_string(),
            value.origin.file.clone(),
        ]);
    }
    section("defconfig", defconfig);
    let mut slots = Table::new(&["MODULE", "SLOTS", "LAYER", "FILE"]);
    for item in &r.vendor_slots {
        slots.row([
            item.module.clone(),
            item.slots.join(", "),
            item.origin.layer.to_string(),
            item.origin.file.clone(),
        ]);
    }
    section("vendor slots", slots);
    // The layers' `cmdline` only: the snapshot's command line and the
    // features' `params` are merged by `lunar profile show --resolved`.
    let mut cmdline = Table::new(&["PARAMETER", "LAYER", "FILE"]);
    for arg in &r.layer_cmdline {
        cmdline.row([
            arg.value.render(&arg.key),
            arg.origin.layer.to_string(),
            arg.origin.file.clone(),
        ]);
    }
    section("cmdline", cmdline);
    let mut load = Table::new(&["WHEN", "MODULE", "REASON", "LAYER", "FILE"]);
    for first in &r.module_load.first {
        load.row([
            "first".to_string(),
            first.name.clone(),
            "-".to_string(),
            first.origin.layer.to_string(),
            first.origin.file.clone(),
        ]);
    }
    for skip in &r.module_load.skip {
        load.row([
            "skip".to_string(),
            skip.module.clone(),
            skip.reason.clone(),
            skip.origin.layer.to_string(),
            skip.origin.file.clone(),
        ]);
    }
    section("module load", load);
    let mut relations = Table::new(&["FEATURE", "RELATION", "TARGET", "LAYER", "FILE"]);
    for relation in &r.relations {
        for (kind, targets) in [
            ("requires", &relation.relations.requires),
            ("conflicts", &relation.relations.conflicts),
        ] {
            for target in targets {
                relations.row([
                    relation.feature.clone(),
                    kind.to_string(),
                    target.clone(),
                    relation.origin.layer.to_string(),
                    relation.origin.file.clone(),
                ]);
            }
        }
    }
    section("relations", relations);
    text
}

pub(crate) fn cmd_device_gaps(
    ctx: &Context,
    out: &Output,
    device: &str,
    branch: &str,
    strict: bool,
    options: &GapOptions,
) -> Result<u8> {
    ctx.home.ensure()?;
    let result = gaps::run(&ctx.project, &ctx.home, device, branch, options)?;
    out.emit(&result, || {
        let mut text: String = result
            .items
            .iter()
            .map(|item| {
                let layer = item
                    .layer
                    .as_deref()
                    .map(|l| format!(" [{l}]"))
                    .unwrap_or_default();
                format!(
                    "{} {} {}{layer} {}\n",
                    item.code,
                    item.status.as_str(),
                    item.subject,
                    item.reason
                )
            })
            .collect();
        text.push_str(&format!(
            "device {} (branch {}, source {}): {} ok, {}, {} unchecked\n",
            result.device,
            result.branch,
            result.source,
            result.count(GapStatus::Ok),
            count(result.count(GapStatus::Gap), "gap"),
            result.count(GapStatus::Unchecked)
        ));
        text
    })?;
    Ok(result.exit_code(strict))
}
