// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, kmi_text};
use crate::output::Output;
use lunar_core::build::{self};
use lunar_core::infra::report::{EXIT_KMI, EXIT_OK};
use lunar_core::kmi::{self};

pub(crate) fn cmd_kmi_check(
    ctx: &Context,
    out: &Output,
    build_id: &str,
    baseline: Option<&std::path::Path>,
) -> Result<u8> {
    let outcome = build::kmi_check(&ctx.project, &ctx.home, build_id, baseline)?;
    let exit_code = if outcome.report.passed {
        EXIT_OK
    } else {
        EXIT_KMI
    };
    let document = serde_json::json!({
        "build": build_id,
        "baseline": outcome.baseline_dir.display().to_string(),
        "report": outcome.dist.join(kmi::REPORT_FILE).display().to_string(),
        "kmi": outcome.report,
        "exit_code": exit_code,
    });
    out.emit(&document, || {
        format!(
            "build     {build_id}\nbaseline  {}\n{}",
            outcome.baseline_dir.display(),
            kmi_text(&outcome.report)
        )
    })?;
    Ok(exit_code)
}
