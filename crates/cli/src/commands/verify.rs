// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::RunnerArg;
use crate::commands::common::Context;
use crate::output::{FieldBlock, Output, Table, dash};
use lunar_core::ConfigError;
use lunar_core::build::modgroup;
use lunar_core::build::not_loaded;
use lunar_core::config::lock::Lock;
use lunar_core::config::{Flavor, Jobs};
use lunar_core::device::moduleset::{self};
use lunar_core::device::verify::{self, Issue, ReferenceInfo, StaticReport};
use lunar_core::device::{data, modules};
use lunar_core::infra::report::EXIT_VERIFY;
use lunar_core::kmi::modcheck;
use lunar_core::qemu::modules::{self as qemu_modules, Conclusion, SetOptions, SetReport};
use lunar_core::qemu::{self, BootReport, CheckStatus};

pub(crate) struct StaticSource<'a> {
    pub(crate) build: Option<&'a str>,
    pub(crate) stg: Option<&'a str>,
    pub(crate) stock: Option<&'a std::path::Path>,
    pub(crate) symvers: Option<&'a std::path::Path>,
    pub(crate) kmi: Option<&'a str>,
    pub(crate) flavor: Option<Flavor>,
    pub(crate) kernel_blocklist: &'a [String],
}

const LISTED_FAILURES_SHOWN: usize = 40;

const OUTSIDE_SYMBOLS_SHOWN: usize = 25;

const SYMBOLS_PER_ISSUE: usize = 4;

fn symbol_list(symbols: &[String]) -> String {
    let shown: Vec<&str> = symbols
        .iter()
        .take(SYMBOLS_PER_ISSUE)
        .map(String::as_str)
        .collect();
    if symbols.len() > SYMBOLS_PER_ISSUE {
        format!(
            "{} (+{} more)",
            shown.join(", "),
            symbols.len() - SYMBOLS_PER_ISSUE
        )
    } else {
        shown.join(", ")
    }
}

fn issue_text(issue: &Issue) -> String {
    let forced = if issue.forced() {
        " [passes: the build ignores module versions]"
    } else {
        ""
    };
    match issue {
        Issue::MissingSymbols { symbols } => format!("missing symbols: {}", symbol_list(symbols)),
        Issue::ProviderBlocked { symbols } => {
            let names: Vec<String> = symbols
                .iter()
                .map(|p| format!("{} (only {} exports it)", p.symbol, p.module))
                .collect();
            format!(
                "symbols only exported by modules the kernel blocklist blocks: {}",
                symbol_list(&names)
            )
        }
        Issue::ProviderNotLoaded { symbols } => {
            let names: Vec<String> = symbols
                .iter()
                .map(|p| format!("{} (from {})", p.symbol, p.module))
                .collect();
            format!(
                "symbols of modules that are not loaded at that point: {}",
                symbol_list(&names)
            )
        }
        Issue::CrcMismatch { symbols, .. } => {
            let first = &symbols[0];
            format!(
                "CRC mismatch on {} symbols, e.g. {} (module expects {}, {} has {}){forced}",
                symbols.len(),
                first.symbol,
                first.expected,
                first.provider,
                first.actual
            )
        }
        Issue::MissingDeps { deps } => format!("dependencies missing: {}", symbol_list(deps)),
        Issue::DependencyFailed { deps } => {
            format!("dependencies that fail to load: {}", symbol_list(deps))
        }
        Issue::DuplicateExports { symbols } => {
            let names: Vec<String> = symbols
                .iter()
                .map(|d| format!("{} (owned by {})", d.symbol, d.owner))
                .collect();
            format!("exports duplicate symbols: {}", symbol_list(&names))
        }
        Issue::VermagicMismatch { module, kernel, .. } => {
            format!("vermagic differs: module \"{module}\", kernel \"{kernel}\"{forced}")
        }
        Issue::BuiltinName { name } => format!("name {name} is already a built-in module"),
    }
}

fn reference_text(info: &ReferenceInfo) -> String {
    let mut parts = vec![format!("{} {}", info.kind, info.label)];
    if let Some(release) = &info.kernel_release {
        parts.push(format!("kernel {release}"));
    }
    if let Some(kmi) = &info.kmi {
        parts.push(format!("KMI {kmi}"));
    }
    parts.join(", ")
}

fn static_text(report: &StaticReport, report_file: Option<&std::path::Path>) -> String {
    let mut table = FieldBlock::new();
    table.row(["module set".to_string(), report.module_set.clone()]);
    table.row(["kernel".to_string(), reference_text(&report.reference)]);
    table.row([
        "kernel symbols".to_string(),
        format!(
            "{} exports{}",
            report.reference.kernel_exports,
            if report.reference.complete {
                ""
            } else {
                " (KMI symbols only: the STG does not list the rest)"
            }
        ),
    ]);
    table.row([
        "matches".to_string(),
        report
            .matches
            .iter()
            .map(|m| format!("{} {}", m.name, m.status))
            .collect::<Vec<_>>()
            .join(", "),
    ]);
    if let Some(vermagic) = &report.reference.vermagic {
        table.row(["vermagic".to_string(), vermagic.clone()]);
    }
    if let Some(count) = report.reference.builtin_modules {
        table.row(["built-in modules".to_string(), count.to_string()]);
    }
    if !report.reference.unsafe_effects.is_empty() {
        table.row([
            "unsafe effects".to_string(),
            report
                .reference
                .unsafe_effects
                .iter()
                .map(|e| e.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ]);
    }
    if !report.reference.kernel_blocklist.is_empty() {
        table.row([
            "kernel blocklist".to_string(),
            report
                .reference
                .kernel_blocklist
                .iter()
                .map(
                    |name| match report.reference.kernel_blocklist_sources.get(name) {
                        Some(origins) if !origins.is_empty() => {
                            format!("{name} ({})", origins.join(", "))
                        }
                        _ => name.clone(),
                    },
                )
                .collect::<Vec<_>>()
                .join(", "),
        ]);
    }
    let mut text = table.render();
    text.push('\n');
    let mut partitions = Table::new(&[
        "PARTITION",
        "MODULES",
        "LISTED",
        "PASS",
        "FAIL",
        "FORCED",
        "BLOCKED",
        "SHADOWED",
        "NOT LOADED",
        "FAILURES BY REASON",
    ]);
    for p in &report.partitions {
        partitions.row([
            p.partition.clone(),
            p.modules.to_string(),
            p.listed.to_string(),
            p.passed.to_string(),
            p.failed.to_string(),
            p.forced_pass.to_string(),
            p.blocked.to_string(),
            p.shadowed.to_string(),
            p.not_loaded.to_string(),
            if p.reasons.is_empty() {
                "-".to_string()
            } else {
                p.reasons
                    .iter()
                    .map(|(reason, count)| format!("{reason} {count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ]);
    }
    text.push_str(&partitions.render());
    let failures: Vec<_> = report.failures().collect();
    if !failures.is_empty() {
        text.push_str(&format!("\nfailed modules ({}):\n", failures.len()));
        for module in failures.iter().take(LISTED_FAILURES_SHOWN) {
            let reasons: Vec<String> = module.issues.iter().map(issue_text).collect();
            text.push_str(&format!(
                "  {}  [{}{}] {}\n",
                module.key(),
                serde_json::to_value(module.role)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
                if module.blocklisted {
                    ", blocklisted"
                } else {
                    ""
                },
                reasons.join("; ")
            ));
        }
        if failures.len() > LISTED_FAILURES_SHOWN {
            text.push_str(&format!(
                "  ... and {} more (see --json)\n",
                failures.len() - LISTED_FAILURES_SHOWN
            ));
        }
    }
    if !report.export_conflicts.is_empty() {
        text.push_str(&format!(
            "\nexport conflicts ({}):\n",
            report.export_conflicts.len()
        ));
        for conflict in &report.export_conflicts {
            text.push_str(&format!(
                "  {}  <- {}{}\n",
                conflict.symbol,
                conflict.modules.join(", "),
                if conflict.order_dependent {
                    "  (which one wins depends on the parallel load order)"
                } else {
                    ""
                }
            ));
        }
    }
    for (title, list) in [
        ("most common missing symbols", &report.top_missing_symbols),
        (
            "most common CRC-mismatch symbols",
            &report.top_crc_mismatch_symbols,
        ),
    ] {
        if !list.is_empty() {
            text.push_str(&format!("\n{title}:\n"));
            for item in list {
                text.push_str(&format!("  {}  ({} modules)\n", item.symbol, item.modules));
            }
        }
    }
    if !report.outside_kmi.is_empty() {
        text.push_str(&format!(
            "\nkernel symbols {} ({}):\n",
            if report.reference.complete {
                "outside the KMI symbol table, not frozen by the KMI"
            } else {
                "outside the KMI, cannot be judged against an STG"
            },
            report.outside_kmi.len()
        ));
        for item in report.outside_kmi.iter().take(OUTSIDE_SYMBOLS_SHOWN) {
            let users: Vec<&str> = item.modules.iter().map(String::as_str).take(3).collect();
            let more = item.modules.len().saturating_sub(users.len());
            text.push_str(&format!(
                "  {}  <- {}{}\n",
                item.symbol,
                users.join(", "),
                if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                }
            ));
        }
        if report.outside_kmi.len() > OUTSIDE_SYMBOLS_SHOWN {
            text.push_str(&format!(
                "  ... and {} more (see --json)\n",
                report.outside_kmi.len() - OUTSIDE_SYMBOLS_SHOWN
            ));
        }
    }
    let view = &report.symbol_view;
    text.push_str(&format!(
        "\nsymbol resolution without load order ({}): {} modules with CRC mismatches, {} modules with missing symbols{}\n",
        view.assumption,
        view.modules_with_crc_mismatch,
        view.modules_with_missing_symbols,
        if view.missing_symbols.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                view.missing_symbols
                    .iter()
                    .map(|s| format!("{} x{}", s.symbol, s.modules))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    ));
    text.push_str(&format!(
        "\nsignatures: {} signed, {} unsigned. {}\n",
        report.signatures.signed, report.signatures.unsigned, report.signatures.note
    ));
    for note in &report.notes {
        text.push_str(&format!("note: {note}\n"));
    }
    let forced: usize = report.partitions.iter().map(|p| p.forced_pass).sum();
    text.push_str(&format!(
        "\nresult: {}{}\n",
        if report.passed {
            "PASS: every module of the modules.load lists would load"
        } else {
            "FAIL: a module of a modules.load list would not load"
        },
        if forced > 0 {
            format!(" ({forced} modules load only because the build ignores module versions)")
        } else {
            String::new()
        }
    ));
    if let Some(path) = report_file {
        text.push_str(&format!("report: {}\n", path.display()));
    }
    text
}

pub(crate) fn cmd_verify_static(
    ctx: &Context,
    out: &Output,
    modules: &str,
    source: &StaticSource,
    ignore_kmi: bool,
    swap: Option<Option<&std::path::Path>>,
) -> Result<u8> {
    let mut reference = match (source.build, source.stg, source.symvers, source.stock) {
        (Some(build), None, None, None) => verify::load_build(&ctx.project, &ctx.home, build)?,
        (None, Some(spec), None, None) => lunar_core::infra::progress::step(
            lunar_core::infra::progress::Verb::Fetching,
            &format!("official STG for {spec}"),
            |_| verify::load_stg(&ctx.project, &ctx.home, &ctx.fetcher()?, spec),
        )?,
        (None, None, Some(path), None) => verify::load_symvers(path, source.kmi, source.flavor)?,
        (None, None, None, Some(path)) => verify::load_stock(path)?,
        _ => {
            return Err(ConfigError::new(
                "pass exactly one of <BUILD>, --stg, --stock or --symvers",
            )
            .with_code("cli.argument_invalid")
            .with_hint("select exactly one kernel input for the static check")
            .with_next("lunar verify static --help")
            .into());
        }
    };
    reference.add_kernel_blocklist(source.kernel_blocklist, not_loaded::CLI_ORIGIN);
    let options = verify::Options { ignore_kmi };
    verify::check_matches(&moduleset::load(&ctx.home, modules)?, &reference, options)?;
    let set = verify::read_set(&ctx.home, modules)?;
    let report = lunar_core::infra::progress::step(
        lunar_core::infra::progress::Verb::Checking,
        &format!(
            "{} modules of {modules} against {} {}",
            set.partitions
                .iter()
                .map(|p| p.modules.len())
                .sum::<usize>(),
            reference.kind,
            reference.label
        ),
        |_| verify::run(&set, &reference, options),
    )?;
    let report_file = match &reference.dist {
        Some(dist) => Some(verify::write_report(dist, &report)?),
        None => None,
    };
    let comparison = match swap {
        None => None,
        Some(dir) => {
            let dirs = swap_dirs(dir, reference.dist.as_deref())?;
            let mut replacements = std::collections::BTreeMap::new();
            for dir in &dirs {
                let entries = std::fs::read_dir(dir)
                    .map_err(|err| anyhow::anyhow!("cannot read {}: {err}", dir.display()))?;
                for entry in entries {
                    let path = entry?.path();
                    let file = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !file.ends_with(modules::MODULE_SUFFIX) {
                        continue;
                    }
                    let data = std::fs::read(&path)?;
                    let info = modcheck::parse_module(&data).map_err(|err| {
                        anyhow::anyhow!("cannot parse {}: {err:#}", path.display())
                    })?;
                    replacements.insert(modules::module_name(&file), info);
                }
            }
            if replacements.is_empty() {
                return Err(ConfigError::new("--swap: no .ko files to swap in")
                    .with_code("cli.argument_invalid")
                    .with_hint("pass --swap with a directory containing the replacement .ko files")
                    .with_next("lunar verify static --help")
                    .into());
            }
            let members = replacements.keys().cloned().collect();
            let after = lunar_core::infra::progress::step(
                lunar_core::infra::progress::Verb::Checking,
                &format!("simulation with {} replaced modules", replacements.len()),
                |_| verify::run(&verify::swap_set(&set, &replacements)?, &reference, options),
            )?;
            Some(verify::compare_swap(&report, &after, &members))
        }
    };
    let mut document = serde_json::to_value(&report)?;
    document["report_file"] =
        serde_json::json!(report_file.as_ref().map(|p| p.display().to_string()));
    if let Some(comparison) = &comparison {
        document["swap"] = serde_json::to_value(comparison)?;
    }
    out.emit(&document, || {
        let mut text = static_text(&report, report_file.as_deref());
        if let Some(comparison) = &comparison {
            text.push_str(&swap_text(comparison));
        }
        text
    })?;
    if comparison.as_ref().is_some_and(|c| !c.passed) {
        return Ok(EXIT_VERIFY);
    }
    Ok(report.exit_code)
}

/// The directories of `--swap`: the one given, or the module groups the
/// build kept.
fn swap_dirs(
    dir: Option<&std::path::Path>,
    dist: Option<&std::path::Path>,
) -> Result<Vec<std::path::PathBuf>> {
    if let Some(dir) = dir {
        return Ok(vec![dir.to_path_buf()]);
    }
    let Some(dist) = dist else {
        return Err(
            ConfigError::new("--swap without a directory needs a <BUILD>")
                .with_code("cli.argument_invalid")
                .with_hint("pass a finished build or give --swap a directory of .ko files")
                .with_next("lunar verify static --help")
                .into(),
        );
    };
    let kept = dist.join(modgroup::DIST_DIR);
    let mut dirs: Vec<std::path::PathBuf> = match std::fs::read_dir(&kept) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect(),
        Err(_) => Vec::new(),
    };
    dirs.sort();
    if dirs.is_empty() {
        return Err(ConfigError::new(format!(
            "--swap: the build has no module groups ({} does not exist); pass a directory",
            kept.display()
        ))
        .with_code("cli.argument_invalid")
        .with_hint("pass --swap with a directory containing the replacement .ko files")
        .with_next("lunar verify static --help")
        .into());
    }
    Ok(dirs)
}

fn swap_text(comparison: &verify::SwapComparison) -> String {
    let mut text = format!(
        "swap ({} modules replaced): {}\n",
        comparison.members.len(),
        if comparison.passed {
            "replaced modules pass, all other results unchanged"
        } else {
            "FAILED"
        }
    );
    for line in &comparison.member_failures {
        text.push_str(&format!("  replaced module fails: {line}\n"));
    }
    for line in &comparison.changed {
        text.push_str(&format!("  changed: {line}\n"));
    }
    text
}

pub(crate) fn qemu_text(report: &BootReport, report_file: &std::path::Path) -> String {
    let mut text = format!(
        "{} on {} runner, {} vCPUs, {:.1} s\n",
        report.build_id, report.runner, report.qemu.smp, report.qemu.seconds
    );
    if let Some(version) = &report.qemu.version {
        text.push_str(&format!("{version}\n"));
    }
    let mut table = Table::new(&["CHECK", "STATUS", "EXPECTED", "ACTUAL"]);
    for check in &report.checks {
        table.row([
            check.name.clone(),
            match check.status {
                CheckStatus::Pass => "pass",
                CheckStatus::Fail => "FAIL",
                CheckStatus::Skip => "skip",
            }
            .to_string(),
            dash(check.expected.as_deref()),
            dash(check.actual.as_deref().or(check.note.as_deref())),
        ]);
    }
    text.push_str(&table.render());
    if !report.modules.is_empty() {
        text.push_str(&format!("modules loaded: {}\n", report.modules.join(", ")));
    }
    for line in &report.observed.module_messages {
        text.push_str(&format!("kernel: {line}\n"));
    }
    for line in &report.observed.panics {
        text.push_str(&format!("panic: {line}\n"));
    }
    for note in &report.notes {
        text.push_str(&format!("note: {note}\n"));
    }
    text.push_str(&format!(
        "\nresult: {}\nlog: {}\nreport: {}\n",
        if report.passed {
            "PASS: the kernel booted and reported what the build record says"
        } else {
            "FAIL: see the failed checks above"
        },
        report.log,
        report_file.display()
    ));
    text
}

pub(crate) fn cmd_verify_qemu(
    ctx: &Context,
    out: &Output,
    runner_choice: Option<RunnerArg>,
    build: &str,
    timeout: u64,
    jobs: Option<Jobs>,
) -> Result<u8> {
    if timeout == 0 {
        return Err(ConfigError::new("--timeout must be at least 1 second")
            .with_code("cli.argument_invalid")
            .with_hint("set --timeout to a positive number of seconds")
            .with_next(format!("lunar verify qemu {build} --timeout 120"))
            .into());
    }
    let target = qemu::load_target(&ctx.project, &ctx.home, build)?;
    let runner = ctx.runner(runner_choice)?;
    let log = qemu::log_path(&target.dist);
    let report = qemu::run(
        &runner,
        &ctx.home,
        &ctx.project.config.qemu,
        &target,
        qemu::Options {
            timeout_secs: timeout,
            smp: ctx.jobs(jobs),
            section: None,
        },
        &log,
    )?;
    let report_file = qemu::write_report(&target.dist, &report)?;
    let mut document = serde_json::to_value(&report)?;
    document["report_file"] = serde_json::json!(report_file.display().to_string());
    out.emit(&document, || qemu_text(&report, &report_file))?;
    Ok(report.exit_code)
}

const DISAGREEMENTS_SHOWN: usize = 20;

fn qemu_modules_text(report: &SetReport, report_file: &std::path::Path) -> String {
    let mut text = format!(
        "{} + {} on {} runner, {} vCPUs, {} boots ({} restarts), {:.0} s\n",
        report.build_id,
        report.module_set,
        report.runner,
        report.qemu.smp,
        report.boots.len(),
        report.restarts,
        report.total_seconds
    );
    if let Some(version) = &report.qemu.version {
        text.push_str(&format!(
            "{version}, {} MB guest memory\n",
            report.qemu.memory_mb
        ));
    }
    let mut boots = Table::new(&["BOOT", "FROM", "REPLAYED", "SECONDS", "ENDED", "FREE MB"]);
    for boot in &report.boots {
        let free = boot
            .mem
            .iter()
            .filter_map(|m| m.free_kb)
            .min()
            .map_or("-".to_string(), |kb| (kb / 1024).to_string());
        boots.row([
            boot.index.to_string(),
            format!("#{}", boot.start_seq),
            boot.replayed_modules.to_string(),
            format!("{:.1}", boot.seconds),
            boot.ended.to_string(),
            free,
        ]);
    }
    text.push_str(&boots.render());
    text.push('\n');
    let mut headers = vec!["PARTITION", "MODULES", "LISTED"];
    headers.extend(Conclusion::ALL.iter().map(|c| c.label()));
    let mut table = Table::new(&headers);
    for partition in &report.partitions {
        let mut row = vec![
            partition.partition.clone(),
            partition.modules.to_string(),
            partition.listed.to_string(),
        ];
        row.extend(Conclusion::ALL.iter().map(|c| {
            partition
                .conclusions
                .get(c.label())
                .map_or("0".to_string(), |n| n.to_string())
        }));
        table.row(row);
    }
    text.push_str(&table.render());
    if !report.top_rejections.is_empty() {
        text.push_str(
            "\nrejected by the loader (provider-unavailable: the module that exports the symbol crashed, failed to initialise or was skipped):\n",
        );
        for item in &report.top_rejections {
            text.push_str(&format!(
                "  {:>4}  {}{}\n",
                item.modules,
                item.reason,
                item.symbol
                    .as_ref()
                    .map_or(String::new(), |s| format!("  {s}"))
            ));
        }
    }
    if !report.crashed.is_empty() {
        text.push_str(
            "\ncrashed (suggested qemu_skip entries for the module set's meta.toml, in its device data repository when it has one; not written):\n",
        );
        for entry in &report.crashed {
            text.push_str(&format!(
                "  {}/{} in boot {}: {}\n",
                entry.partition, entry.file, entry.boot, entry.reason
            ));
            for line in entry.suggested_skip.lines() {
                text.push_str(&format!("      {line}\n"));
            }
        }
    }
    if !report.skipped.is_empty() {
        text.push_str("\nskipped (not loaded; not counted as crashes or failures, not compared with the static check):\n");
        for entry in &report.skipped {
            text.push_str(&format!(
                "  {}/{}: {}\n",
                entry.partition, entry.file, entry.reason
            ));
        }
    }
    if !report.kernel_blocklist.is_empty() {
        let blocked = report
            .modules
            .iter()
            .filter(|m| m.conclusion == Conclusion::Blocked)
            .count();
        text.push_str(&format!(
            "\nkernel blocklist: {} names, {blocked} modules blocked at run time{}\n",
            report.kernel_blocklist.len(),
            if report.blocklist_violations.is_empty() {
                String::new()
            } else {
                format!(", NOT blocked: {}", report.blocklist_violations.join(", "))
            }
        ));
    }
    let agreements = &report.agreements;
    text.push_str(&format!(
        "\nstatic check: {} consistent, {} inconsistent, {} not compared\n",
        agreements.consistent, agreements.inconsistent, agreements.not_compared
    ));
    for line in agreements.disagreements.iter().take(DISAGREEMENTS_SHOWN) {
        text.push_str(&format!("  {line}\n"));
    }
    if agreements.disagreements.len() > DISAGREEMENTS_SHOWN {
        text.push_str(&format!(
            "  ... and {} more (see --json)\n",
            agreements.disagreements.len() - DISAGREEMENTS_SHOWN
        ));
    }
    text.push('\n');
    let mut checks = Table::new(&["CHECK", "STATUS", "EXPECTED", "ACTUAL"]);
    for check in report.checks.iter().filter(|c| {
        c.status == CheckStatus::Fail
            || c.name.starts_with("modules.")
            || c.name.starts_with("blocklist.")
    }) {
        checks.row([
            check.name.clone(),
            match check.status {
                CheckStatus::Pass => "pass",
                CheckStatus::Fail => "FAIL",
                CheckStatus::Skip => "skip",
            }
            .to_string(),
            dash(check.expected.as_deref()),
            dash(check.actual.as_deref().or(check.note.as_deref())),
        ]);
    }
    text.push_str(&checks.render());
    for note in &report.notes {
        text.push_str(&format!("note: {note}\n"));
    }
    text.push_str(&format!(
        "\nresult: {}\nlog: {}\nreport: {}\n",
        if report.passed {
            "PASS: no module of a modules.load list was rejected or crashed"
        } else {
            "FAIL: see the failed checks above"
        },
        report.log,
        report_file.display()
    ));
    text
}

pub(crate) fn cmd_verify_qemu_modules(
    ctx: &Context,
    out: &Output,
    runner_choice: Option<RunnerArg>,
    build: &str,
    modules: &str,
    options: SetOptions,
    ignore_kmi: bool,
) -> Result<u8> {
    if options.timeout_secs == 0 {
        return Err(ConfigError::new("--timeout must be at least 1 second")
            .with_code("cli.argument_invalid")
            .with_hint("set --timeout to a positive number of seconds")
            .with_next(format!(
                "lunar verify qemu {build} --modules {modules} --timeout 120"
            ))
            .into());
    }
    let target = qemu::load_target(&ctx.project, &ctx.home, build)?;
    let reference = verify::load_build(&ctx.project, &ctx.home, build)?;
    let static_options = verify::Options { ignore_kmi };
    verify::check_matches(
        &moduleset::load(&ctx.home, modules)?,
        &reference,
        static_options,
    )?;
    // A module set of a device data repository takes its qemu_skip from
    // the repository's meta.toml, which the archive's copy may predate.
    let lock = Lock::load(&ctx.project.root)?;
    let catalog = data::Catalog::load(&ctx.home, &ctx.project.config.device_data, &lock)?;
    let (set, source) = data::qemu_set(&ctx.home, &catalog, modules)?;
    if let Some((repo, entry)) = source {
        lunar_core::infra::progress::note(&format!(
            "qemu_skip of {modules}: {} of {} at {}",
            entry.meta_path(),
            repo.normalized,
            &repo.commit[..12]
        ));
    }
    let static_report = lunar_core::infra::progress::step(
        lunar_core::infra::progress::Verb::Planning,
        &format!(
            "load order of {} modules of {modules} with the static check",
            set.partitions
                .iter()
                .map(|p| p.modules.len())
                .sum::<usize>()
        ),
        |_| verify::run(&set, &reference, static_options),
    )?;
    let runner = ctx.runner(runner_choice)?;
    let report = qemu_modules::run(
        &runner,
        &ctx.home,
        &ctx.project.config.qemu,
        &target,
        &set,
        &static_report,
        options,
    )?;
    let report_file = qemu_modules::write_report(&target.dist, &report)?;
    let mut document = serde_json::to_value(&report)?;
    document["report_file"] = serde_json::json!(report_file.display().to_string());
    out.emit(&document, || qemu_modules_text(&report, &report_file))?;
    Ok(report.exit_code)
}
