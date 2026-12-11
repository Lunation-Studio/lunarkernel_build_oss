// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::Path;
use std::process::Command;

use serde::Serialize;

use crate::infra::devtools;
use crate::infra::home::Home;
use crate::plugin::sandbox;

const LOW_DISK_BYTES: u64 = 50 * 1024 * 1024 * 1024;

pub const DOCTOR_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckLevel {
    Ok,
    Warn,
    Fail,
}

impl CheckLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckLevel::Ok => "ok",
            CheckLevel::Warn => "warn",
            CheckLevel::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckLevel,
    pub detail: String,
    /// How to fix a check that is not `ok`, or `None`.
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub schema_version: u32,
    pub home: Option<String>,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckLevel::Fail)
    }
}

pub fn run(home: Option<&Home>, extra: Vec<DoctorCheck>) -> DoctorReport {
    let mut checks = extra;
    checks.push(tool("git", &["--version"], CheckLevel::Fail));
    let mut podman = tool("podman", &["--version"], CheckLevel::Warn);
    let mut docker = tool("docker", &["--version"], CheckLevel::Warn);
    // One container engine is enough: no install hint when the other one works.
    if podman.status == CheckLevel::Ok || docker.status == CheckLevel::Ok {
        podman.hint = None;
        docker.hint = None;
    }
    checks.push(podman);
    checks.push(docker);
    checks.push(tool(
        "qemu-system-aarch64",
        &["--version"],
        CheckLevel::Warn,
    ));
    checks.push(sandbox());
    match home {
        Some(home) => {
            let writable = home_writable(home);
            let home_ok = writable.status == CheckLevel::Ok;
            checks.push(writable);
            if home_ok {
                checks.push(free_disk(home.root()));
            }
        }
        None => checks.push(DoctorCheck {
            name: "LUNAR_HOME".to_string(),
            status: CheckLevel::Fail,
            detail: "unknown: no lunar.toml found; pass --home or set LUNAR_HOME".to_string(),
            hint: None,
        }),
    }
    checks.extend(devtools::checks());
    DoctorReport {
        schema_version: DOCTOR_SCHEMA_VERSION,
        home: home.map(|h| h.root().display().to_string()),
        checks,
    }
}

fn tool(name: &str, args: &[&str], missing: CheckLevel) -> DoctorCheck {
    let (status, detail) = match Command::new(name).args(args).output() {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let first = stdout.lines().next().unwrap_or("").trim().to_string();
            (CheckLevel::Ok, first)
        }
        Ok(output) => (
            missing,
            format!("`{name} {}` exited with {}", args.join(" "), output.status),
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            (missing, "not found in PATH".to_string())
        }
        Err(err) => (missing, err.to_string()),
    };
    let hint = (status != CheckLevel::Ok).then(|| devtools::install_hint(name));
    DoctorCheck {
        name: name.to_string(),
        status,
        detail,
        hint,
    }
}

/// bubblewrap, which plugins with permission sandbox or network run in:
/// found, and able to create the namespaces they get.
///
/// It checks the bwrap of PATH that a plugin run probes and takes, and
/// shows its version.
fn sandbox() -> DoctorCheck {
    let probed = std::env::current_exe()
        .map_err(|err| format!("cannot probe it: cannot find lunar's own executable: {err}"))
        .and_then(|helper| sandbox::probe_path(&helper, false).map_err(|found| found.reason));
    let mut check = match probed {
        Ok(bwrap) => tool(
            &bwrap.program.to_string_lossy(),
            &["--version"],
            CheckLevel::Warn,
        ),
        Err(reason) => DoctorCheck {
            name: String::new(),
            status: CheckLevel::Warn,
            detail: reason,
            hint: None,
        },
    };
    check.name = sandbox::BWRAP.to_string();
    check.hint = (check.status != CheckLevel::Ok).then(|| sandbox::HINT.to_string());
    check
}

fn home_writable(home: &Home) -> DoctorCheck {
    let result = home.ensure().and_then(|()| {
        let probe = format!(".doctor-probe-{}", std::process::id());
        let path = home.write(&probe, b"probe")?;
        fs::remove_file(&path)?;
        Ok(())
    });
    let (status, detail) = match result {
        Ok(()) => (
            CheckLevel::Ok,
            format!("{} is writable", home.root().display()),
        ),
        Err(err) => (CheckLevel::Fail, format!("{err:#}")),
    };
    DoctorCheck {
        name: "LUNAR_HOME".to_string(),
        status,
        detail,
        hint: None,
    }
}

/// The free space of the file system that holds `path` (`df -Pk`); a
/// warning below 50 GiB.
pub fn free_disk(path: &Path) -> DoctorCheck {
    let output = Command::new("df").arg("-Pk").arg(path).output();
    let available = output.ok().filter(|o| o.status.success()).and_then(|o| {
        let stdout = String::from_utf8_lossy(&o.stdout).to_string();
        let line = stdout.lines().nth(1)?.to_string();
        let kib: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
        Some(kib * 1024)
    });
    let (status, detail) = match available {
        Some(bytes) => {
            let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let status = if bytes < LOW_DISK_BYTES {
                CheckLevel::Warn
            } else {
                CheckLevel::Ok
            };
            (status, format!("{gib:.1} GiB available"))
        }
        None => (
            CheckLevel::Warn,
            "could not determine free space (df)".to_string(),
        ),
    };
    DoctorCheck {
        name: "disk".to_string(),
        status,
        detail,
        hint: None,
    }
}
