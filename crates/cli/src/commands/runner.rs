// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::RunnerArg;
use crate::commands::common::Context;
use crate::output::{Output, Table};
use lunar_core::build;
use lunar_core::config::lock::Lock;
use lunar_core::infra::report::{EXIT_FAILURE, EXIT_OK, display_lines};
use lunar_core::infra::runner_check::{self, CheckToolchain};
use lunar_core::source::system_toolchain::Origin;
use lunar_core::source::toolchain::{self};

pub(crate) fn cmd_runner_check(
    ctx: &Context,
    out: &Output,
    choice: Option<RunnerArg>,
    source_id: &str,
) -> Result<u8> {
    let source = ctx.project.source(source_id)?;
    let plans = toolchain::plan_components(&ctx.project.toolchains, source)?;
    let lock = Lock::load(&ctx.project.root)?;
    ctx.home.ensure()?;
    let runner = ctx.runner(choice)?;
    let toolchain = match ctx.toolchain {
        Origin::Lock => CheckToolchain {
            origin: Origin::Lock,
            paths: toolchain::installed_paths(&ctx.home, &lock, &plans)?,
            checks: Vec::new(),
        },
        // Report every program and version, and mount what was found even
        // when something is missing, so the smoke test shows the rest.
        Origin::System => {
            let locked: Vec<_> = plans
                .iter()
                .filter_map(|plan| {
                    lock.toolchain(&plan.component, &plan.repo, &plan.reference, &plan.subdir)
                        .cloned()
                })
                .collect();
            let system = build::system_toolchain_for(&ctx.home, &ctx.fetcher()?, &plans, &locked);
            CheckToolchain {
                origin: Origin::System,
                paths: system.materialize(&ctx.home)?,
                checks: system.checks,
            }
        }
    };
    let object = format!(
        "{} runner ({} toolchain)",
        runner.kind().as_str(),
        toolchain.origin.as_str()
    );
    let report = lunar_core::infra::progress::step(
        lunar_core::infra::progress::Verb::Checking,
        &object,
        |_| runner_check::run_check(&runner, &ctx.home, source_id, toolchain),
    )?;
    out.emit(&report, || {
        let mut text = format!(
            "runner     {}{}\nsource     {}\ntoolchain  {}\n\n",
            report.runner.as_str(),
            report
                .image
                .as_ref()
                .map(|image| format!(" ({image})"))
                .unwrap_or_default(),
            report.source,
            report.toolchain.as_str()
        );
        let mut table = Table::new(&["CHECK", "STATUS", "DETAIL"]);
        for check in &report.checks {
            table.row([
                check.name.clone(),
                check.status.as_str().to_string(),
                check.detail.clone(),
            ]);
        }
        text.push_str(&table.render());
        for check in report.checks.iter().filter(|c| c.hint.is_some()) {
            text.push_str(&format!(
                "\nhint: {}: {}",
                check.name,
                check.hint.as_deref().unwrap_or_default()
            ));
        }
        if report.checks.iter().any(|c| c.hint.is_some()) {
            text.push('\n');
        }
        for warning in &report.warnings {
            text.push_str(&format!("\nwarning: {}\n", display_lines(warning)));
        }
        text.push_str(&format!(
            "\n{} in {:.1}s, log {}\n",
            report.status.as_str(),
            report.seconds,
            report.log
        ));
        text
    })?;
    Ok(if report.failed() {
        EXIT_FAILURE
    } else {
        EXIT_OK
    })
}
