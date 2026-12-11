// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::build::BUILD_FILE;
use crate::config::Project;
use crate::device::verify::REPORT_DIR;
use crate::infra::home::Home;
use crate::infra::progress::{self, Verb};
use crate::infra::report::{EXIT_FAILURE, EXIT_KMI, EXIT_OK, EXIT_VERIFY};
use crate::infra::runner::Runner;
use crate::qemu::{self, BootReport, CheckStatus};

pub const RECORD_KEY: &str = "qemu_boot";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BootStatus {
    Passed,
    Failed,
    Skipped,
    Error,
}

impl BootStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BootStatus::Passed => "passed",
            BootStatus::Failed => "failed",
            BootStatus::Skipped => "skipped",
            BootStatus::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BootRecord {
    pub status: BootStatus,
    pub reason: Option<String>,
    pub seconds: Option<f64>,
    pub runner: Option<&'static str>,
    pub qemu: Option<String>,
    pub smp: Option<u32>,
    pub failed_checks: Vec<String>,
    pub report: Option<String>,
    pub log: Option<String>,
}

impl BootRecord {
    fn bare(status: BootStatus, reason: Option<String>) -> Self {
        Self {
            status,
            reason,
            seconds: None,
            runner: None,
            qemu: None,
            smp: None,
            failed_checks: Vec::new(),
            report: None,
            log: None,
        }
    }

    pub fn skipped(reason: impl Into<String>) -> Self {
        Self::bare(BootStatus::Skipped, Some(reason.into()))
    }

    pub fn error(reason: impl Into<String>) -> Self {
        Self::bare(BootStatus::Error, Some(reason.into()))
    }

    pub fn from_report(report: &BootReport) -> Self {
        Self {
            status: if report.passed {
                BootStatus::Passed
            } else {
                BootStatus::Failed
            },
            reason: None,
            seconds: Some(report.qemu.seconds),
            runner: Some(report.runner),
            qemu: report.qemu.version.clone(),
            smp: Some(report.qemu.smp),
            failed_checks: report
                .checks
                .iter()
                .filter(|check| check.status == CheckStatus::Fail)
                .map(|check| check.name.clone())
                .collect(),
            report: Some(format!("{REPORT_DIR}/{}", qemu::REPORT_FILE)),
            log: Some(format!("{REPORT_DIR}/{}", qemu::LOG_FILE)),
        }
    }

    pub fn summary(&self) -> String {
        let mut text = match self.status {
            BootStatus::Passed => format!(
                "passed in {:.1} s ({} vCPUs, {})",
                self.seconds.unwrap_or(0.0),
                self.smp.unwrap_or(0),
                self.runner.unwrap_or("-")
            ),
            BootStatus::Failed => format!(
                "FAILED: {}",
                if self.failed_checks.is_empty() {
                    "see the report".to_string()
                } else {
                    self.failed_checks.join(", ")
                }
            ),
            BootStatus::Skipped => format!(
                "skipped: {}",
                self.reason.as_deref().unwrap_or("no reason given")
            ),
            BootStatus::Error => format!(
                "ERROR: {}",
                self.reason.as_deref().unwrap_or("QEMU could not run")
            ),
        };
        if let Some(report) = &self.report {
            text.push_str(&format!(" (report: {report})"));
        }
        text
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootPolicy {
    pub config_enabled: bool,
    pub disabled: bool,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Run,
    Skip(String),
    Unavailable(String),
}

pub fn decide(policy: BootPolicy, available: Result<(), String>) -> Decision {
    if policy.disabled {
        return Decision::Skip("disabled by --no-qemu".to_string());
    }
    if !policy.config_enabled && !policy.required {
        return Decision::Skip(
            "disabled by qemu.boot_after_build = false in lunar.toml".to_string(),
        );
    }
    match available {
        Ok(()) => Decision::Run,
        Err(reason) if policy.required => Decision::Unavailable(reason),
        Err(reason) => Decision::Skip(format!(
            "{reason} (pass --require-qemu to fail the build instead)"
        )),
    }
}

pub fn exit_code(kmi_failed: bool, status: BootStatus) -> u8 {
    if kmi_failed {
        return EXIT_KMI;
    }
    match status {
        BootStatus::Failed => EXIT_VERIFY,
        BootStatus::Error => EXIT_FAILURE,
        BootStatus::Passed | BootStatus::Skipped => EXIT_OK,
    }
}

pub fn write_record(dist: &Path, record: &BootRecord) -> Result<()> {
    let path = dist.join(BUILD_FILE);
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut value: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    value[RECORD_KEY] = serde_json::to_value(record)?;
    fs::write(&path, serde_json::to_string_pretty(&value)?)
        .with_context(|| format!("cannot write {}", path.display()))
}

pub struct BootRequest<'a> {
    pub project: &'a Project,
    pub home: &'a Home,
    pub runner: &'a Runner,
    pub build_id: &'a str,
    pub dist: &'a Path,
    pub smp: u32,
    pub policy: BootPolicy,
}

pub fn run_after_build(request: &BootRequest) -> BootRecord {
    let record = match decide(request.policy, qemu::available(request.runner)) {
        Decision::Skip(reason) => {
            progress::skip_stage(Verb::Booting);
            BootRecord::skipped(reason)
        }
        Decision::Unavailable(reason) => {
            progress::stage(Verb::Booting);
            BootRecord::error(reason)
        }
        Decision::Run => {
            progress::stage(Verb::Booting);
            boot(request)
        }
    };
    // The boot ends its stage itself: a failed KMI check fails the build,
    // not the boot.
    if record.status != BootStatus::Skipped {
        progress::end_stage(Verb::Booting, record.status == BootStatus::Passed);
    }
    if let Err(err) = write_record(request.dist, &record) {
        progress::warn(&format!(
            "cannot record the QEMU boot check in build.json: {err:#}"
        ));
    }
    record
}

fn boot(request: &BootRequest) -> BootRecord {
    let attempt = || -> Result<BootReport> {
        let target = qemu::load_target(request.project, request.home, request.build_id)?;
        let report = qemu::run(
            request.runner,
            request.home,
            &request.project.config.qemu,
            &target,
            qemu::Options {
                timeout_secs: qemu::DEFAULT_TIMEOUT_SECS,
                smp: request.smp,
                section: None,
            },
            &qemu::log_path(&target.dist),
        )?;
        qemu::write_report(request.dist, &report)?;
        Ok(report)
    };
    match attempt() {
        Ok(report) => BootRecord::from_report(&report),
        Err(err) => BootRecord::error(format!("{err:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(config_enabled: bool, disabled: bool, required: bool) -> BootPolicy {
        BootPolicy {
            config_enabled,
            disabled,
            required,
        }
    }

    const MISSING: &str = "qemu-system-aarch64 is not in the host PATH";

    #[test]
    fn the_boot_check_runs_by_default() {
        assert_eq!(decide(policy(true, false, false), Ok(())), Decision::Run);
    }

    #[test]
    fn the_flag_and_the_config_turn_it_off() {
        let flag = decide(policy(true, true, false), Ok(()));
        assert_eq!(flag, Decision::Skip("disabled by --no-qemu".to_string()));
        let config = decide(policy(false, false, false), Ok(()));
        assert!(
            matches!(&config, Decision::Skip(r) if r.contains("qemu.boot_after_build = false"))
        );
        assert_eq!(
            decide(policy(false, false, true), Ok(())),
            Decision::Run,
            "--require-qemu wins over the config switch"
        );
        assert!(matches!(
            decide(policy(false, true, false), Err(MISSING.to_string())),
            Decision::Skip(r) if r == "disabled by --no-qemu"
        ));
    }

    #[test]
    fn a_host_without_qemu_skips_unless_it_is_required() {
        let skipped = decide(policy(true, false, false), Err(MISSING.to_string()));
        match skipped {
            Decision::Skip(reason) => {
                assert!(reason.contains(MISSING), "{reason}");
                assert!(reason.contains("--require-qemu"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            decide(policy(true, false, true), Err(MISSING.to_string())),
            Decision::Unavailable(MISSING.to_string())
        );
    }

    #[test]
    fn exit_codes_follow_the_gate_order() {
        use BootStatus::*;
        assert_eq!(exit_code(false, Passed), 0);
        assert_eq!(exit_code(false, Skipped), 0);
        assert_eq!(exit_code(false, Failed), 3);
        assert_eq!(exit_code(false, Error), 1);
        for status in [Passed, Failed, Skipped, Error] {
            assert_eq!(exit_code(true, status), 2, "the KMI failure comes first");
        }
    }

    fn passing_report() -> BootReport {
        use crate::qemu::{Check, Observed, QemuRun};
        BootReport {
            build_id: "b".into(),
            profile: Some("p".into()),
            runner: "container",
            kernel_release: "6.1.138-android14-11-lunar-1".into(),
            unsafe_options: Vec::new(),
            passed: true,
            qemu: QemuRun {
                binary: "qemu-system-aarch64".into(),
                version: Some("QEMU emulator version 10.0.13".into()),
                argv: Vec::new(),
                smp: 4,
                memory_mb: 3072,
                timeout_seconds: 120,
                timed_out: false,
                exit_code: Some(0),
                seconds: 4.7,
            },
            busybox: crate::qemu::busybox::Busybox {
                url: "u".into(),
                package_sha256: "a".into(),
                sha256: "b".into(),
                bytes: 1,
                downloaded: false,
                extracted: false,
                path: Default::default(),
            },
            initramfs_bytes: 1,
            initramfs_sha256: "c".into(),
            modules: Vec::new(),
            observed: Observed::default(),
            checks: vec![Check {
                name: "uname".into(),
                status: CheckStatus::Pass,
                expected: None,
                actual: None,
                note: None,
            }],
            notes: Vec::new(),
            log: "l".into(),
            exit_code: 0,
        }
    }

    #[test]
    fn records_come_from_the_boot_report() {
        let report = passing_report();
        let record = BootRecord::from_report(&report);
        assert_eq!(record.status, BootStatus::Passed);
        assert_eq!(record.seconds, Some(4.7));
        assert_eq!(record.report.as_deref(), Some("verify/qemu-boot.json"));
        assert_eq!(record.log.as_deref(), Some("verify/qemu-boot.log"));
        assert!(record.failed_checks.is_empty());
        assert!(
            record
                .summary()
                .starts_with("passed in 4.7 s (4 vCPUs, container)")
        );

        let mut failed = passing_report();
        failed.passed = false;
        failed.checks.push(crate::qemu::Check {
            name: "boot_done".into(),
            status: CheckStatus::Fail,
            expected: None,
            actual: None,
            note: None,
        });
        let record = BootRecord::from_report(&failed);
        assert_eq!(record.status, BootStatus::Failed);
        assert_eq!(record.failed_checks, ["boot_done"]);
        assert!(record.summary().starts_with("FAILED: boot_done"));

        assert_eq!(BootRecord::skipped("no qemu").summary(), "skipped: no qemu");
        assert_eq!(BootRecord::error("boom").summary(), "ERROR: boom");
        assert_eq!(BootRecord::skipped("x").status.as_str(), "skipped");
    }
}
