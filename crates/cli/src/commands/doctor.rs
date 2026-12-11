// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;

use anyhow::Result;

use crate::Cli;
use crate::commands::common::start_dir;
use crate::output::{Output, Table, dash};
use lunar_core::config;
use lunar_core::config::Project;
use lunar_core::infra::doctor::{self, CheckLevel, DoctorCheck};
use lunar_core::infra::home::{HOME_ENV, Home};
use lunar_core::infra::report::{EXIT_FAILURE, EXIT_OK};

pub(crate) fn cmd_doctor(cli: &Cli, out: &Output) -> Result<u8> {
    let mut extra = Vec::new();
    let home = match Project::discover(&start_dir(cli)) {
        Ok(root) => {
            let configured = match Project::load(&root) {
                Ok(project) => {
                    extra.push(DoctorCheck {
                        name: "config".to_string(),
                        status: CheckLevel::Ok,
                        detail: format!(
                            "{} ({} sources, {} profiles)",
                            root.join(config::PROJECT_FILE).display(),
                            project.sources.len(),
                            project.profiles.len()
                        ),
                        hint: None,
                    });
                    project.config.general.home
                }
                Err(err) => {
                    extra.push(DoctorCheck {
                        name: "config".to_string(),
                        status: CheckLevel::Fail,
                        detail: err.to_string(),
                        hint: None,
                    });
                    ".lunar".to_string()
                }
            };
            Some(Home::resolve(cli.home.as_deref(), &root, &configured))
        }
        Err(err) => {
            extra.push(DoctorCheck {
                name: "config".to_string(),
                status: CheckLevel::Warn,
                detail: err.to_string(),
                hint: None,
            });
            let from_env = std::env::var_os(HOME_ENV).filter(|v| !v.is_empty());
            cli.home
                .clone()
                .or(from_env.map(PathBuf::from))
                .map(|dir| Home::resolve(Some(&dir), &dir, "."))
        }
    };
    let report = doctor::run(home.as_ref(), extra);
    out.emit(&report, || {
        let mut text = format!("LUNAR_HOME  {}\n\n", dash(report.home.as_deref()));
        let mut table = Table::new(&["CHECK", "STATUS", "DETAIL"]);
        for check in &report.checks {
            table.row([
                check.name.clone(),
                check.status.as_str().to_string(),
                check.detail.clone(),
            ]);
        }
        text.push_str(&table.render());
        let hints: Vec<String> = report
            .checks
            .iter()
            .filter_map(|c| c.hint.as_ref().map(|h| format!("  {}: {h}\n", c.name)))
            .collect();
        if !hints.is_empty() {
            text.push_str("\nTo fix:\n");
            text.push_str(&hints.concat());
        }
        text
    })?;
    Ok(if report.failed() {
        EXIT_FAILURE
    } else {
        EXIT_OK
    })
}
