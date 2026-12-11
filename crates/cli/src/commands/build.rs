// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::RunnerArg;
use crate::commands::common::{
    Context, baseline_document, baseline_text, device_label, finding_lines, findings_section,
    kmi_text, record_table, repository_label, short,
};
use std::collections::BTreeMap;
use std::time::Instant;

use crate::output::{Output, Paint, Table, Tone, fields};
use lunar_core::build::BuildRecord;
use lunar_core::build::plan::{BuildPlan, PlanOptions};
use lunar_core::build::problem::{class_of, code_info};
use lunar_core::build::vendor::VendorInput;
use lunar_core::build::{self, BuildEnv, BuildOutcome, Options, ReleaseChoice, Until};
use lunar_core::config::Jobs;
use lunar_core::device::data::{StockState, StockStatus};
use lunar_core::infra::progress::{self, Verb};
use lunar_core::infra::report::EXIT_OK;
use lunar_core::infra::report::display_text;
use lunar_core::qemu::boot_check::{self, BootPolicy, BootRecord, BootRequest, BootStatus};

/// `lunar build --plan`.
pub(crate) fn cmd_build_plan(
    ctx: &Context,
    out: &Output,
    profile: &str,
    vendor_input: &VendorInput,
    options: &PlanOptions,
) -> Result<u8> {
    ctx.project.profile(profile)?;
    ctx.home.ensure()?;
    let fetcher = ctx.fetcher()?;
    let plan = build::plan::plan(
        &ctx.project,
        &ctx.home,
        &fetcher,
        profile,
        vendor_input,
        options,
    )?;
    out.emit(&plan, || plan_text(&plan, out))?;
    Ok(EXIT_OK)
}

fn plan_text(plan: &BuildPlan, out: &Output) -> String {
    let mut head = vec![(
        "source",
        format!("{} (branch {})", plan.source, plan.branch),
    )];
    if let Some(device) = &plan.device {
        head.push(("device", device_label(device)));
    }
    let mut text = format!("profile {}\n{}", plan.profile, fields(2, &head));
    text.push_str("\nvendors\n");
    let mut vendors = Table::new(&["ID", "REPOSITORY", "DIRECTORY", "FEATURES", "SOURCE"]);
    for vendor in &plan.vendors {
        let at = match (&vendor.source.commit, &vendor.source.path) {
            (Some(commit), _) => commit.clone(),
            (None, Some(path)) => format!("{path} (working tree)"),
            _ => "-".to_string(),
        };
        vendors.row([
            vendor.id.clone(),
            vendor
                .member_of
                .clone()
                .unwrap_or_else(|| vendor.id.clone()),
            if vendor.dir.is_empty() {
                "(root)".to_string()
            } else {
                vendor.dir.clone()
            },
            vendor.features.to_string(),
            at,
        ]);
    }
    text.push_str(&vendors.render_indented(2));
    text.push_str("\nfeatures\n");
    // A repository column only when a feature comes from another
    // repository than lunar's.
    let repositories = plan.features.iter().any(|f| f.repository.is_some());
    let mut headers = vec!["ID", "MODE", "VENDOR"];
    if repositories {
        headers.push("REPOSITORY");
    }
    headers.extend(["LAYER", "FILE"]);
    let mut features = Table::new(&headers);
    for feature in &plan.features {
        let mut row = vec![
            feature.id.clone(),
            feature.mode.as_str().to_string(),
            feature.vendor.clone(),
        ];
        if repositories {
            row.push(repository_label(feature.repository.as_deref()));
        }
        row.extend([feature.layer.clone(), feature.file.clone()]);
        features.row(row);
    }
    text.push_str(&features.render_indented(2));
    if !plan.patches.is_empty() {
        text.push_str("\npatches\n");
        let mut patches = Table::new(&["PATCH", "FILES"]);
        for patch in &plan.patches {
            patches.row([patch.path.clone(), patch.files.join(", ")]);
        }
        text.push_str(&patches.render_indented(2));
    }
    if !plan.patch_overlaps.is_empty() {
        text.push_str("\nfiles patched more than once\n");
        let mut overlaps = Table::new(&["FILE", "PATCHED BY"]);
        for overlap in &plan.patch_overlaps {
            let origins: Vec<&str> = overlap
                .origins
                .iter()
                .map(|origin| origin.strip_prefix("feature:").unwrap_or(origin))
                .collect();
            overlaps.row([overlap.file.clone(), origins.join(", ")]);
        }
        text.push_str(&overlaps.render_indented(2));
    }
    if !plan.module_groups.is_empty() {
        text.push_str("\nmodule groups\n");
        for group in &plan.module_groups {
            text.push_str(&format!("  {group}\n"));
        }
    }
    text.push_str("\nrelease\n");
    let mut release = Vec::new();
    match &plan.channel {
        Some(channel) => release.push((
            "channel",
            format!(
                "{}{}",
                channel.name,
                if channel.external { " (external)" } else { "" }
            ),
        )),
        None => release.push(("product version", "(--version)".to_string())),
    }
    release.push(("uname", format!("<kernel version>{}", plan.uname_suffix)));
    text.push_str(&fields(2, &release));
    text.push_str(&format!(
        "\nstock modules\n  {}\n",
        stock_text(&plan.preflight.stock)
    ));
    text.push_str("\nsteps\n");
    for step in &plan.steps {
        let name = serde_json::to_value(step.step)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        match &step.condition {
            Some(condition) => text.push_str(&format!("  {name} ({condition})\n")),
            None => text.push_str(&format!("  {name}\n")),
        }
    }
    // Paths and names come from the vendor tree and the project: escape
    // them; the finding lines escape their own text.
    let mut text = lunar_core::infra::report::display_lines(&text);
    text.push_str(&findings_section(out, &plan.warnings, &plan.suppressed));
    text
}

/// One line on the stock status: `checked <set> (<url> at <commit>)`,
/// `local <set> (<note>)`, `partial <set> (<reason>)` or
/// `unchecked: <reason>`.
fn stock_text(stock: &StockStatus) -> String {
    let set = stock.set.as_deref().unwrap_or("-");
    match stock.status {
        StockState::Checked => format!(
            "checked {set} ({} at {})",
            stock.url.as_deref().unwrap_or("-"),
            stock.commit.as_deref().map_or("-", short)
        ),
        StockState::Local => format!(
            "local {set} ({})",
            stock.reason.as_deref().unwrap_or_default()
        ),
        StockState::Partial => format!(
            "partial {set} ({})",
            stock.reason.as_deref().unwrap_or_default()
        ),
        StockState::Unchecked => {
            format!("unchecked: {}", stock.reason.as_deref().unwrap_or_default())
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BootFlags {
    pub(crate) no_qemu: bool,
    pub(crate) require_qemu: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "one parameter per option of the lunar build command"
)]
pub(crate) fn cmd_build(
    ctx: &Context,
    out: &Output,
    choice: Option<RunnerArg>,
    profile: &str,
    release: ReleaseChoice,
    jobs: Option<Jobs>,
    keep_work: bool,
    vendor_input: &VendorInput,
    boot_flags: BootFlags,
    until: Option<Until>,
    bless: bool,
) -> Result<u8> {
    let started = Instant::now();
    ctx.project.profile(profile)?;
    ctx.home.ensure()?;
    progress::stages(&progress::BUILD_STAGES);
    progress::stage(Verb::Planning);
    progress::status(Verb::Planning, profile);
    let runner = ctx.runner(choice)?;
    let fetcher = ctx.fetcher()?;

    let env = BuildEnv {
        project: &ctx.project,
        home: &ctx.home,
        runner: &runner,
        fetcher: &fetcher,
        toolchain: ctx.toolchain,
    };
    let outcome: BuildOutcome = build::build(
        &env,
        profile,
        release,
        Options {
            jobs: ctx.jobs(jobs),
            keep_work,
            until,
            bless,
        },
        vendor_input,
    )?;
    let Some(kmi) = &outcome.kmi else {
        progress::skip_stage(Verb::Booting);
        progress::finish(true);
        return emit_partial(out, &outcome, profile, started.elapsed().as_secs_f64());
    };
    let boot = boot_check::run_after_build(&BootRequest {
        project: &ctx.project,
        home: &ctx.home,
        runner: &runner,
        build_id: &outcome.record.build_id,
        dist: &outcome.dist,
        smp: ctx.jobs(jobs),
        policy: BootPolicy {
            config_enabled: ctx.project.config.qemu.boot_after_build,
            disabled: boot_flags.no_qemu,
            required: boot_flags.require_qemu,
        },
    });
    let kmi_failed = outcome.kmi_failed();
    let exit_code = boot_check::exit_code(kmi_failed, boot.status);
    progress::finish(exit_code == EXIT_OK);
    let summary = Summary {
        profile,
        seconds: started.elapsed().as_secs_f64(),
        record: &outcome.record,
        dist: &outcome.dist.display().to_string(),
        ok: exit_code == EXIT_OK,
    };
    let mut document = serde_json::json!({
        "dist": outcome.dist.display().to_string(),
        "build": outcome.record,
        "kmi": kmi,
        "qemu_boot": boot,
        "baseline_built": outcome.baseline.as_ref().map(|b| baseline_document(b, exit_code)),
        "exit_code": exit_code,
    });
    // Only `lunar build --bless` lists the goldens it wrote.
    if let Some(blessed) = &outcome.blessed {
        document["blessed"] = serde_json::to_value(blessed)?;
    }
    // The record repeats the KMI warnings and hidden counts; show them once, below.
    let mut shown = kmi.clone();
    shown.warnings.clear();
    shown.suppressed.clear();
    out.emit(&document, || {
        if out.is_quiet() {
            // What failed, then the result line.
            let mut text = String::new();
            if exit_code != EXIT_OK {
                if let Some(report) = outcome
                    .baseline
                    .as_ref()
                    .and_then(|b| b.kmi.as_ref())
                    .filter(|k| !k.passed)
                {
                    text.push_str("baseline built for this build:\n");
                    text.push_str(&kmi_text(report));
                }
                text.push_str(&kmi_text(&shown));
                text.push_str(&boot_text(
                    &boot,
                    kmi_failed,
                    outcome.record.package.is_some(),
                ));
            }
            text.push_str(&summary.finished(out.paint()));
            return text;
        }
        let mut text = String::new();
        if let Some(baseline) = &outcome.baseline {
            text.push_str("baseline built for this build:\n");
            for line in baseline_text(baseline).lines() {
                text.push_str(&format!("  {line}\n"));
            }
            text.push('\n');
        }
        text.push_str(&record_table(&outcome.record, &outcome.dist.display().to_string()).render());
        text.push('\n');
        text.push_str(&kmi_text(&shown));
        text.push_str(&boot_text(
            &boot,
            kmi_failed,
            outcome.record.package.is_some(),
        ));
        text.push_str(&finding_lines(
            out,
            &outcome.record.warnings,
            &outcome.record.suppressed,
        ));
        text.push('\n');
        text.push_str(&summary.text(out.paint()));
        text
    })?;
    Ok(exit_code)
}

/// The end of a build's output: `Finished <profile> in <time>`, then where
/// the result is, the warnings by code and the ccache hit rate.
struct Summary<'a> {
    profile: &'a str,
    seconds: f64,
    record: &'a BuildRecord,
    dist: &'a str,
    ok: bool,
}

impl Summary<'_> {
    /// The status line, which is all that `-q` prints.
    fn finished(&self, paint: Paint) -> String {
        let how = if self.ok { "" } else { " with errors" };
        format!(
            "{} {}{how} in {}: {}\n",
            paint.tone(Tone::Help, &format!("{:>12}", Verb::Finished.as_str())),
            display_text(self.profile),
            progress::duration(self.seconds),
            display_text(self.dist)
        )
    }

    fn text(&self, paint: Paint) -> String {
        let mut rows = vec![("artifact", display_text(self.dist))];
        if let Some(package) = &self.record.package {
            rows.push(("package", display_text(&package.path)));
        }
        let warnings = by_code(&self.record.warnings);
        rows.push(("warnings", counted(&warnings)));
        if !self.record.suppressed.is_empty() {
            rows.push(("hidden", counted(&self.record.suppressed)));
        }
        if let Some(ccache) = &self.record.ccache {
            rows.push((
                "ccache",
                match ccache.hit_rate {
                    Some(rate) => format!(
                        "{:.0}% hit ({} of {})",
                        rate * 100.0,
                        ccache.hits,
                        ccache.hits + ccache.misses
                    ),
                    None => "nothing compiled".to_string(),
                },
            ));
        }
        let mut text = self.finished(paint);
        text.push_str(&fields(2, &rows));
        text
    }
}

/// The findings of `lines` counted by their code; a line without a code
/// counts as `other`.
fn by_code(lines: &[String]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for line in lines {
        let first = line.split_whitespace().next().unwrap_or_default();
        let code = if class_of(first).is_some() || code_info(first).is_some() {
            first
        } else {
            "other"
        };
        *counts.entry(code.to_string()).or_insert(0) += 1;
    }
    counts
}

/// `3 (W-DESC 2, E-BIND 1)`, the codes with the most first; `0` for none.
fn counted(counts: &BTreeMap<String, usize>) -> String {
    let total: usize = counts.values().sum();
    if total == 0 {
        return "0".to_string();
    }
    let mut order: Vec<(&String, &usize)> = counts.iter().collect();
    order.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let parts: Vec<String> = order
        .into_iter()
        .map(|(code, count)| format!("{} {count}", display_text(code)))
        .collect();
    format!("{total} ({})", parts.join(", "))
}

/// Output of a build stopped by `--until`: the build id, the kept `.config` and the findings so far.
fn emit_partial(out: &Output, outcome: &BuildOutcome, profile: &str, seconds: f64) -> Result<u8> {
    let config = outcome.dist.join("config").display().to_string();
    let document = serde_json::json!({
        "dist": outcome.dist.display().to_string(),
        "build": outcome.record,
        "config": config,
        "exit_code": 0,
    });
    let summary = Summary {
        profile,
        seconds,
        record: &outcome.record,
        dist: &config,
        ok: true,
    };
    out.emit(&document, || {
        if out.is_quiet() {
            return summary.finished(out.paint());
        }
        let mut text = fields(
            0,
            &[
                ("build id", display_text(&outcome.record.build_id)),
                ("config", display_text(&config)),
            ],
        );
        text.push_str(&finding_lines(
            out,
            &outcome.record.warnings,
            &outcome.record.suppressed,
        ));
        text.push('\n');
        text.push_str(&summary.finished(out.paint()));
        text
    })?;
    Ok(0)
}

fn boot_text(boot: &BootRecord, kmi_failed: bool, packaged: bool) -> String {
    let mut text = fields(0, &[("qemu boot", boot.summary())]);
    let made = if packaged {
        "the build and the AK3 package were created"
    } else {
        "the build was created"
    };
    match boot.status {
        BootStatus::Failed => text.push_str(&format!(
            "note: {made}, but the QEMU boot check failed; see {} and {} in the build directory (exit code {})\n",
            boot.report.as_deref().unwrap_or("verify/qemu-boot.json"),
            boot.log.as_deref().unwrap_or("verify/qemu-boot.log"),
            boot_check::exit_code(kmi_failed, boot.status)
        )),
        BootStatus::Error => text.push_str(&format!(
            "note: {made}, but the QEMU boot check could not run (exit code {})\n",
            boot_check::exit_code(kmi_failed, boot.status)
        )),
        BootStatus::Passed | BootStatus::Skipped => {}
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(status: BootStatus, reason: Option<&str>, failed: &[&str]) -> BootRecord {
        BootRecord {
            status,
            reason: reason.map(str::to_string),
            seconds: Some(4.2),
            runner: Some("container"),
            qemu: None,
            smp: Some(4),
            failed_checks: failed.iter().map(|c| c.to_string()).collect(),
            report: Some("verify/qemu-boot.json".to_string()),
            log: Some("verify/qemu-boot.log".to_string()),
        }
    }

    #[test]
    fn a_passed_boot_check_is_one_line() {
        let text = boot_text(&record(BootStatus::Passed, None, &[]), false, true);
        assert_eq!(
            text,
            "qemu boot: passed in 4.2 s (4 vCPUs, container) (report: verify/qemu-boot.json)\n"
        );
    }

    #[test]
    fn a_failed_boot_check_says_what_was_built() {
        let failed = record(BootStatus::Failed, None, &["boot_done", "uname"]);
        let text = boot_text(&failed, false, true);
        assert!(text.contains("FAILED: boot_done, uname"), "{text}");
        assert!(
            text.contains(
                "the build and the AK3 package were created, but the QEMU boot check failed"
            ),
            "{text}"
        );
        assert!(text.contains("(exit code 3)"), "{text}");
        let unpackaged = boot_text(&failed, true, false);
        assert!(
            unpackaged.contains("the build was created, but"),
            "{unpackaged}"
        );
        assert!(
            unpackaged.contains("(exit code 2)"),
            "KMI failure comes first: {unpackaged}"
        );
    }

    #[test]
    fn skipped_and_errored_boot_checks() {
        let skipped = boot_text(&BootRecord::skipped("disabled by --no-qemu"), false, true);
        assert_eq!(skipped, "qemu boot: skipped: disabled by --no-qemu\n");
        let error = boot_text(&BootRecord::error("QEMU failed to start"), false, true);
        assert!(error.contains("ERROR: QEMU failed to start"), "{error}");
        assert!(error.contains("could not run (exit code 1)"), "{error}");
    }
}
