// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::RunnerArg;
use crate::commands::common::Context;
use crate::commands::verify::qemu_text;
use crate::output::Output;
use lunar_core::ConfigError;
use lunar_core::config::Jobs;
use lunar_core::qemu::{self, service};

pub(crate) struct RunArgs<'a> {
    pub(crate) build: &'a str,
    pub(crate) section: &'a Path,
    pub(crate) files: &'a [String],
    pub(crate) cmdline: Option<&'a str>,
    pub(crate) extra_timeout: u64,
    pub(crate) defer_modules: &'a [String],
    pub(crate) timeout: u64,
    pub(crate) jobs: Option<Jobs>,
    pub(crate) out: &'a Path,
}

pub(crate) fn cmd_qemu_run(
    ctx: &Context,
    out: &Output,
    runner_choice: Option<RunnerArg>,
    args: &RunArgs,
) -> Result<u8> {
    if args.timeout == 0 {
        return Err(ConfigError::new("--timeout must be at least 1 second")
            .with_code("cli.argument_invalid")
            .with_hint("set --timeout to a positive number of seconds")
            .with_next("lunar qemu run --help")
            .into());
    }
    let (mut section, section_info, files) =
        service::prepare(args.section, args.files, args.cmdline, args.extra_timeout)?;
    section.defer_modules = args.defer_modules.to_vec();
    let target = qemu::load_target(&ctx.project, &ctx.home, args.build)?;
    let runner = ctx.runner(runner_choice)?;
    fs::create_dir_all(args.out)
        .with_context(|| format!("cannot create {}", args.out.display()))?;
    let (report_file, log) = service::output_paths(args.out);
    let cmdline_extra = section.cmdline_extra.clone();
    let boot = qemu::run(
        &runner,
        &ctx.home,
        &ctx.project.config.qemu,
        &target,
        qemu::Options {
            timeout_secs: args.timeout,
            smp: ctx.jobs(args.jobs),
            section: Some(section),
        },
        &log,
    )?;
    let report = service::ServiceReport {
        boot,
        section: section_info,
        files,
        cmdline_extra,
        deferred_modules: args.defer_modules.to_vec(),
    };
    service::write_report(&report_file, &report)?;
    let mut document = serde_json::to_value(&report)?;
    document["report_file"] = serde_json::json!(report_file.display().to_string());
    out.emit(&document, || qemu_text(&report.boot, &report_file))?;
    Ok(report.boot.exit_code)
}
