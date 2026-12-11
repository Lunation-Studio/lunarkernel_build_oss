// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::infra::doctor::{self, CheckLevel, DoctorCheck};
use crate::infra::home::Home;
use crate::infra::runner::{Mounts, RunSpec, Runner, RunnerKind};
use crate::source::system_toolchain::Origin;
use crate::tool::template;

/// Open files below this soft limit draw a warning: parallel kernel links
/// and module builds have run out of descriptors in chroots with 1024.
const LOW_NOFILE: u64 = 4096;

pub const CHECK_LOG: &str = "logs/runner-check.log";
const CHECK_DIR: &str = "work/runner-check";

#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub runner: RunnerKind,
    pub image: Option<String>,
    pub source: String,
    /// `--toolchain`: where the mounted compilers come from.
    pub toolchain: Origin,
    pub status: CheckLevel,
    pub seconds: f64,
    pub log: String,
    pub checks: Vec<DoctorCheck>,
    pub warnings: Vec<String>,
}

impl CheckReport {
    pub fn failed(&self) -> bool {
        self.status == CheckLevel::Fail
    }
}

/// The toolchain a check mounts: its origin, the component directories and,
/// for a system toolchain, the checks of its programs and versions.
pub struct CheckToolchain {
    pub origin: Origin,
    pub paths: Vec<(String, PathBuf)>,
    pub checks: Vec<DoctorCheck>,
}

pub fn run_check(
    runner: &Runner,
    home: &Home,
    source_id: &str,
    toolchain: CheckToolchain,
) -> Result<CheckReport> {
    let base = CHECK_DIR;
    home.remove_tree(base)?;
    let src = home.create_dir_all(format!("{base}/src"))?;
    let mounts = Mounts {
        src,
        out: home.join(format!("{base}/out"))?,
        toolchains: toolchain.paths,
        ccache: Some(home.join(format!("{base}/ccache"))?),
        modules: None,
        home: home.join(format!("{base}/home"))?,
        tmp: home.join(format!("{base}/tmp"))?,
    };
    let view = runner.view(&mounts)?;
    let log = home.join(CHECK_LOG)?;
    let spec = RunSpec {
        argv: vec![
            "sh".into(),
            "-c".into(),
            template::RUNNER_CHECK.into(),
            "sh".into(),
            view.src.to_string_lossy().into_owned(),
            view.out.to_string_lossy().into_owned(),
        ],
        env: Vec::new(),
        workdir: Some(view.out.clone()),
        log: Some(log.clone()),
        tee: false,
        capture: true,
        network: false,
    };
    let outcome = runner.run(&mounts, &spec)?;
    if !outcome.success() {
        bail!(
            "the check script exited with {}; see {}",
            outcome
                .exit_code
                .map_or_else(|| "a signal".to_string(), |c| c.to_string()),
            log.display()
        );
    }
    let values = parse(&outcome.stdout);
    let host_uid = host_id("-u")?;
    let host_gid = host_id("-g")?;
    let kind = runner.kind();
    let mut checks = vec![DoctorCheck {
        name: "toolchain".to_string(),
        status: CheckLevel::Ok,
        detail: match toolchain.origin {
            Origin::Lock => "lock: the prebuilts lunar.lock pins".to_string(),
            Origin::System => {
                "system: the host's programs, checked against the versions lunar.lock pins"
                    .to_string()
            }
        },
        hint: None,
    }];
    checks.extend(toolchain.checks);
    checks.extend(evaluate(
        kind,
        &values,
        &Expected {
            uid: host_uid,
            gid: host_gid,
            home: view.home.to_string_lossy().into_owned(),
            tmp: view.tmp.to_string_lossy().into_owned(),
        },
    ));
    let mut disk = doctor::free_disk(&mounts.out);
    disk.detail = format!("{} for {}", disk.detail, home.root().display());
    checks.push(disk);
    let status = checks
        .iter()
        .map(|c| c.status)
        .fold(CheckLevel::Ok, |worst, level| match (worst, level) {
            (CheckLevel::Fail, _) | (_, CheckLevel::Fail) => CheckLevel::Fail,
            (CheckLevel::Warn, _) | (_, CheckLevel::Warn) => CheckLevel::Warn,
            _ => CheckLevel::Ok,
        });
    Ok(CheckReport {
        runner: kind,
        image: match runner {
            Runner::Container(c) => Some(c.image.reference.clone()),
            Runner::Host(_) => None,
        },
        source: source_id.to_string(),
        toolchain: toolchain.origin,
        status,
        seconds: outcome.seconds,
        log: log.display().to_string(),
        checks,
        warnings: outcome.warnings,
    })
}

fn host_id(flag: &str) -> Result<String> {
    let output = Command::new("id")
        .arg(flag)
        .output()
        .context("cannot run id")?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub type Values = BTreeMap<String, (String, String)>;

pub fn parse(stdout: &str) -> Values {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t');
            (parts.next() == Some("K")).then_some(())?;
            let key = parts.next()?.to_string();
            let status = parts.next()?.to_string();
            let detail = parts.next().unwrap_or("").to_string();
            Some((key, (status, detail)))
        })
        .collect()
}

pub struct Expected {
    pub uid: String,
    pub gid: String,
    pub home: String,
    pub tmp: String,
}

/// The soft and hard open file limits of `ulimit -n` and `ulimit -Hn`.
fn nofile_check(value: &str) -> (CheckLevel, String) {
    let mut parts = value.split_whitespace();
    let soft = parts.next().unwrap_or("");
    let hard = parts.next().unwrap_or("?");
    match soft.parse::<u64>() {
        _ if soft == "unlimited" => (CheckLevel::Ok, format!("unlimited (hard {hard})")),
        Ok(n) if n >= LOW_NOFILE => (CheckLevel::Ok, format!("{n} (hard {hard})")),
        Ok(n) => (
            CheckLevel::Warn,
            format!(
                "{n} (hard {hard}); parallel builds can run out of file descriptors below {LOW_NOFILE}"
            ),
        ),
        Err(_) => (
            CheckLevel::Warn,
            format!("cannot read ulimit -n: {value:?}"),
        ),
    }
}

fn check(name: &str, status: CheckLevel, detail: impl Into<String>, hint: &str) -> DoctorCheck {
    DoctorCheck {
        name: name.to_string(),
        status,
        detail: detail.into(),
        hint: (status != CheckLevel::Ok).then(|| hint.to_string()),
    }
}

/// What a chroot (an arm64 phone) may lack: only what was mounted into it
/// is there.
fn chroot_checks(kind: RunnerKind, values: &Values) -> Vec<DoctorCheck> {
    let get = |key: &str| -> (&str, &str) {
        values
            .get(key)
            .map(|(s, d)| (s.as_str(), d.as_str()))
            .unwrap_or(("missing", "no result reported"))
    };
    let level = |ok: bool| if ok { CheckLevel::Ok } else { CheckLevel::Fail };
    let (proc_status, proc_detail) = get("proc");
    let (dev_status, dev_detail) = get("dev");
    let (nofile_level, nofile_detail) = nofile_check(get("nofile").1);
    vec![
        check("arch", CheckLevel::Ok, get("arch").1, ""),
        check(
            "/proc",
            level(proc_status == "ok"),
            proc_detail,
            "mount /proc in the chroot (mount -t proc proc <root>/proc)",
        ),
        check(
            "/dev",
            level(dev_status == "ok"),
            dev_detail,
            "bind-mount /dev into the chroot (mount --rbind /dev <root>/dev)",
        ),
        check(
            "open files",
            nofile_level,
            nofile_detail,
            "raise the limit before building (ulimit -n 65536, or up to the hard limit)",
        ),
        match get("tmp_root").0 {
            "writable" => check("/tmp", CheckLevel::Ok, "writable", ""),
            _ => check(
                "/tmp",
                CheckLevel::Warn,
                "not writable; builds use TMPDIR, but host tools that ignore it fail",
                "mount a writable /tmp in the chroot (mount -t tmpfs tmpfs <root>/tmp)",
            ),
        },
        check(
            "cgroup memory.peak",
            CheckLevel::Ok,
            match (kind, get("cgroup_peak").0) {
                (RunnerKind::Container, "available") => {
                    "available; build.json records cgroup_peak_bytes"
                }
                (RunnerKind::Container, _) => {
                    "not available; builds run as usual and record only peak_rss_kb"
                }
                (RunnerKind::Host, _) => "not read by the host runner; builds record peak_rss_kb",
            },
            "",
        ),
    ]
}

pub fn evaluate(kind: RunnerKind, values: &Values, expected: &Expected) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    let mut push = |name: &str, status: CheckLevel, detail: String| {
        checks.push(DoctorCheck {
            name: name.to_string(),
            status,
            detail,
            hint: None,
        });
    };
    let get = |key: &str| -> (&str, &str) {
        values
            .get(key)
            .map(|(s, d)| (s.as_str(), d.as_str()))
            .unwrap_or(("missing", "no result reported"))
    };
    let level = |ok: bool| if ok { CheckLevel::Ok } else { CheckLevel::Fail };

    for (key, want, label) in [
        ("uid", &expected.uid, "id -u"),
        ("gid", &expected.gid, "id -g"),
    ] {
        let (_, detail) = get(key);
        push(
            label,
            level(detail == want),
            format!("{detail} (host {want})"),
        );
    }
    for tool in [
        "clang", "ld.lld", "make", "perl", "python3", "bc", "bison", "flex", "m4", "pahole",
        "ccache", "openssl", "git",
    ] {
        let (status, detail) = get(tool);
        push(tool, level(status == "ok"), detail.to_string());
    }
    let (status, detail) = get("out_write");
    push("write out", level(status == "ok"), detail.to_string());

    let (status, _) = get("src_write");
    match (kind, status) {
        (RunnerKind::Container, "readonly") => push(
            "write src",
            CheckLevel::Ok,
            "refused, as expected (read-only mount)".to_string(),
        ),
        (RunnerKind::Container, other) => push(
            "write src",
            CheckLevel::Fail,
            format!("expected a read-only source, got {other}"),
        ),
        (RunnerKind::Host, "writable") => push(
            "write src",
            CheckLevel::Ok,
            "writable (the host runner cannot enforce a read-only source)".to_string(),
        ),
        (RunnerKind::Host, other) => push("write src", CheckLevel::Ok, other.to_string()),
    }

    let (status, detail) = get("compile");
    push("compile", level(status == "ok"), detail.to_string());

    for (key, label) in [("net_dns", "network dns"), ("net_http", "network http")] {
        let (status, _) = get(key);
        match (kind, status) {
            (RunnerKind::Container, "blocked") => push(
                label,
                CheckLevel::Ok,
                "blocked, as expected (--network=none)".to_string(),
            ),
            (RunnerKind::Container, other) => push(
                label,
                CheckLevel::Fail,
                format!("expected to be blocked, got {other}"),
            ),
            (RunnerKind::Host, other) => push(
                label,
                CheckLevel::Ok,
                format!("{other} (the host runner cannot restrict the network)"),
            ),
        }
    }

    let (_, home) = get("home");
    push(
        "HOME",
        level(home == expected.home),
        format!("{home} (expected {})", expected.home),
    );
    let (_, tmp) = get("tmpdir");
    push(
        "TMPDIR",
        level(tmp == expected.tmp),
        format!("{tmp} (expected {})", expected.tmp),
    );
    for (key, label) in [
        ("cwd", "cwd"),
        ("locale", "locale"),
        ("path", "PATH"),
        ("env", "environment"),
    ] {
        let (_, detail) = get(key);
        push(label, CheckLevel::Ok, detail.to_string());
    }
    let (status, _) = get("build_number");
    push(
        "BUILD_NUMBER",
        level(status == "ok"),
        if status == "ok" { "unset" } else { "set" }.to_string(),
    );
    checks.extend(chroot_checks(kind, values));
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(lines: &str) -> Values {
        parse(lines)
    }

    fn find<'a>(checks: &'a [DoctorCheck], name: &str) -> &'a DoctorCheck {
        checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no {name} row in {checks:#?}"))
    }

    #[test]
    fn a_complete_chroot_passes() {
        let checks = chroot_checks(
            RunnerKind::Host,
            &values(
                "K\tarch\tok\taarch64\nK\tproc\tok\tmounted\nK\tdev\tok\t/dev/null\n\
                 K\tnofile\tok\t32768 32768\nK\ttmp_root\twritable\t\nK\tcgroup_peak\tmissing\t\n",
            ),
        );
        assert!(
            checks
                .iter()
                .all(|c| c.status == CheckLevel::Ok && c.hint.is_none()),
            "{checks:#?}"
        );
        assert_eq!(find(&checks, "arch").detail, "aarch64");
        assert_eq!(find(&checks, "open files").detail, "32768 (hard 32768)");
        assert!(
            find(&checks, "cgroup memory.peak")
                .detail
                .contains("not read by the host runner")
        );
    }

    #[test]
    fn a_bare_chroot_fails_with_hints() {
        let checks = chroot_checks(
            RunnerKind::Host,
            &values(
                "K\tproc\tfail\tnot mounted\nK\tdev\tfail\tmissing: /dev/urandom /dev/fd\n\
                 K\tnofile\tok\t1024 4096\nK\ttmp_root\treadonly\t\n",
            ),
        );
        let proc = find(&checks, "/proc");
        assert_eq!(proc.status, CheckLevel::Fail);
        assert!(proc.hint.as_deref().unwrap().contains("mount -t proc"));
        let dev = find(&checks, "/dev");
        assert_eq!(dev.status, CheckLevel::Fail);
        assert_eq!(dev.detail, "missing: /dev/urandom /dev/fd");
        let nofile = find(&checks, "open files");
        assert_eq!(nofile.status, CheckLevel::Warn);
        assert!(nofile.detail.starts_with("1024 (hard 4096)"), "{nofile:?}");
        assert!(nofile.hint.as_deref().unwrap().contains("ulimit -n"));
        assert_eq!(find(&checks, "/tmp").status, CheckLevel::Warn);
        assert_eq!(
            find(&checks, "arch").detail,
            "no result reported",
            "a script without the row still reports it"
        );
    }

    #[test]
    fn open_file_limits() {
        assert_eq!(nofile_check("unlimited unlimited").0, CheckLevel::Ok);
        assert_eq!(nofile_check("4096 4096").0, CheckLevel::Ok);
        assert_eq!(nofile_check("4095 1048576").0, CheckLevel::Warn);
        assert_eq!(nofile_check("").0, CheckLevel::Warn);
    }

    #[test]
    fn the_container_reports_its_cgroup_peak() {
        let available = chroot_checks(
            RunnerKind::Container,
            &values("K\tcgroup_peak\tavailable\t\n"),
        );
        assert!(
            find(&available, "cgroup memory.peak")
                .detail
                .starts_with("available")
        );
        let missing = chroot_checks(RunnerKind::Container, &values(""));
        let row = find(&missing, "cgroup memory.peak");
        assert_eq!(
            row.status,
            CheckLevel::Ok,
            "a missing memory.peak is no failure"
        );
        assert!(row.detail.contains("run as usual"));
    }
}
