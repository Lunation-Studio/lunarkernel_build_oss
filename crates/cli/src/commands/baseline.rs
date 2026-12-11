// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::RunnerArg;
use crate::commands::common::{Context, baseline_document, baseline_text};
use crate::output::Output;
use lunar_core::build::{self, BuildEnv, Options};
use lunar_core::config::Jobs;
use lunar_core::infra::report::{EXIT_KMI, EXIT_OK};

#[expect(
    clippy::too_many_arguments,
    reason = "one parameter per option of the lunar baseline command"
)]
pub(crate) fn cmd_baseline(
    ctx: &Context,
    out: &Output,
    choice: Option<RunnerArg>,
    source_id: &str,
    tag: Option<&str>,
    force: bool,
    jobs: Option<Jobs>,
    keep_work: bool,
) -> Result<u8> {
    let source = ctx.project.source(source_id)?;
    ctx.home.ensure()?;
    let runner = ctx.runner(choice)?;
    let fetcher = ctx.fetcher()?;

    let env = BuildEnv {
        project: &ctx.project,
        home: &ctx.home,
        runner: &runner,
        fetcher: &fetcher,
        toolchain: ctx.toolchain,
    };
    let outcome = build::baseline(
        &env,
        source,
        tag,
        force,
        Options {
            jobs: ctx.jobs(jobs),
            keep_work,
            until: None,
            bless: false,
        },
    )?;
    let exit_code = if outcome.kmi_failed() {
        EXIT_KMI
    } else {
        EXIT_OK
    };
    out.emit(&baseline_document(&outcome, exit_code), || {
        baseline_text(&outcome)
    })?;
    Ok(exit_code)
}
