// SPDX-License-Identifier: Apache-2.0
pub mod boot_check;
pub mod busybox;
pub mod modules;
pub mod service;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::build::BUILD_FILE;
use crate::build::capability::{self, Capability, Providers};
use crate::build::not_loaded::ModulesNotLoaded;
use crate::build::runtime::{Kind, RuntimeCheck, Selector};
use crate::config::{Flavor, Project, Qemu};
use crate::device::verify;
use crate::image::bootimg::Kmi;
use crate::image::cpio::{self, Node};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt, ResultExt};
use crate::infra::home::{self, Home};
use crate::infra::report::{EXIT_OK, EXIT_VERIFY};
use crate::infra::runner::{Mounts, RunSpec, Runner, View, host_search_dirs, is_executable_file};
use crate::qemu::busybox::Busybox;
use crate::source::content;
use crate::tool::template;

pub const REPORT_FILE: &str = "qemu-boot.json";
pub const LOG_FILE: &str = "qemu-boot.log";
pub const QEMU_BINARY: &str = "qemu-system-aarch64";
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MEMORY_MB: u32 = 3072;
pub const KERNEL_CMDLINE: &str = "console=ttyAMA0 earlycon panic=-1";
pub const SERIAL_DEVICE: &str = "ttyAMA0";
pub const INITRAMFS_FILE: &str = "initramfs.cpio";
pub const MODULE_DIR: &str = "lib/modules";

const KILL_GRACE_SECS: u64 = 10;
const TIMEOUT_EXIT: i32 = 124;
const KILLED_EXIT: i32 = 137;
const APPLETS: &[&str] = &[
    "cat", "insmod", "mount", "poweroff", "sleep", "sync", "tr", "uname",
];
pub use lunar_plugin_api::PANIC_PATTERNS;
const MODULE_ERROR_PATTERNS: &[&str] = &[
    "Unknown symbol",
    "disagrees about version of symbol",
    "module verification failed",
    "invalid module format",
    "version magic",
    "Exec format error",
    "Invalid module format",
    "Required key not available",
    "insmod:",
];
const LOG_TAIL_LINES: usize = 15;

#[derive(Debug, Clone)]
pub struct TargetModule {
    pub feature: String,
    pub file: String,
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct Target {
    pub build_id: String,
    pub dist: PathBuf,
    pub profile: Option<String>,
    pub kernel_release: String,
    pub product_version: String,
    pub source: String,
    pub flavor: Flavor,
    pub kmi: Option<String>,
    pub capabilities: Option<Providers>,
    pub runtime_checks: Option<Vec<RuntimeCheck>>,
    /// The modules the build expects not to load, normalized.
    pub not_loaded: Vec<String>,
    /// Name to the kernel log lines that say that module was not loaded,
    /// each with one `{name}` (`expect.modules_not_loaded.logs` of
    /// build.json); a name has only the lines of the plugins that expect
    /// it.
    pub not_loaded_logs: BTreeMap<String, Vec<String>>,
    pub modules: Vec<TargetModule>,
    pub unsafe_options: Vec<String>,
}

pub fn load_target(project: &Project, home: &Home, selector: &str) -> Result<Target> {
    let (build_id, dist) = verify::resolve_build(home, selector)?;
    let path = dist.join(BUILD_FILE);
    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?,
    )
    .with_context(|| format!("cannot parse {}", path.display()))?;
    let text = |key: &str| -> Result<String> {
        record[key]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("build.json has no {key}"))
    };
    let kernel_release = text("kernel_release")?;
    let source = project.source(&text("source")?)?;
    let strings = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let capabilities = record
        .get("capabilities")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .context("cannot parse capabilities of build.json")?;
    let runtime_checks: Option<Vec<RuntimeCheck>> = record
        .get("runtime_checks")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .context("cannot parse runtime_checks of build.json")?;
    if runtime_checks
        .as_ref()
        .is_some_and(|checks| checks.iter().any(|check| !check.valid()))
    {
        return Err(ConfigError::new("invalid runtime_checks payload in build.json").into());
    }
    let not_loaded = match &record["expect"]["modules_not_loaded"] {
        serde_json::Value::Null => ModulesNotLoaded::default(),
        value => serde_json::from_value::<ModulesNotLoaded>(value.clone())
            .context("cannot parse expect.modules_not_loaded of build.json")?,
    };
    let mut modules = Vec::new();
    for item in record["modules"].as_array().into_iter().flatten() {
        let file = item["name"]
            .as_str()
            .context("a module of build.json has no name")?
            .to_string();
        let relative = item["path"]
            .as_str()
            .with_context(|| format!("module {file} of build.json has no path"))?;
        modules.push(TargetModule {
            feature: item["feature"].as_str().unwrap_or_default().to_string(),
            sha256: item["sha256"].as_str().unwrap_or_default().to_string(),
            path: dist.join(relative),
            file,
        });
    }
    Ok(Target {
        build_id,
        profile: record["profile"].as_str().map(str::to_string),
        product_version: text("version")?,
        source: source.id.clone(),
        flavor: source.flavor,
        kmi: Kmi::from_release(&kernel_release).map(|kmi| kmi.label()),
        kernel_release,
        capabilities,
        runtime_checks,
        not_loaded: normalized_names(&not_loaded.names),
        not_loaded_logs: not_loaded.logs,
        modules,
        unsafe_options: strings(&record["unsafe"]),
        dist,
    })
}

pub const LEGACY_CHECKS: &str = "build record predates runtime_checks; rebuild";
pub const LEGACY_CAPABILITIES: &str = "build record predates capabilities; rebuild";

fn normalized_names(names: &[String]) -> Vec<String> {
    let mut names: Vec<String> = names.to_vec();
    names.sort();
    names.dedup();
    names
}

fn valid_module_file(name: &str) -> bool {
    name.ends_with(".ko")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
}

pub fn init_script(
    modules: &[String],
    runtime_checks: &[RuntimeCheck],
    set_module_timeout: Option<u64>,
    section: Option<&str>,
) -> Result<String> {
    let mut script = template::render(template::QEMU_INIT, &[("serial_device", SERIAL_DEVICE)]);
    for (index, file) in modules.iter().enumerate() {
        if !valid_module_file(file) {
            bail!("module file name {file:?} is not usable in the init script");
        }
        script.push_str(&format!("insmod /{MODULE_DIR}/{file}\n"));
        script.push_str(&format!(
            "echo \"LUNAR-RESULT seq={} file={file} rc=$?\"\n",
            index + 1
        ));
    }
    if let Some(timeout) = set_module_timeout {
        script.push_str(&set_section(timeout));
    }
    if let Some(section) = section {
        script.push('\n');
        script.push_str(section);
        script.push('\n');
    }
    let mut paths: BTreeMap<&str, (bool, bool)> = BTreeMap::new();
    for check in runtime_checks
        .iter()
        .filter(|check| check.skip_reason.is_none())
    {
        let entry = paths.entry(&check.path).or_default();
        match check.kind {
            Kind::Exists | Kind::Absent => entry.0 = true,
            Kind::Equals | Kind::Expect => entry.1 = true,
        }
    }
    for (path, (exists, value)) in paths {
        // Single-quote data so manifest paths never become shell commands.
        script.push_str(&format!("f='{}'\n", path.replace('\'', "'\\''")));
        if exists {
            script.push_str("if [ -e \"$f\" ]; then e=1; else e=0; fi\n");
            script.push_str("echo \"LUNAR-EXISTS $f=$e\"\n");
        }
        if value {
            script.push_str("if [ -e \"$f\" ]; then\n");
            script.push_str("  v=$(cat \"$f\")\n");
            script.push_str("  echo \"LUNAR-SYSFS $f=$(printf '%s' \"$v\" | tr '\\n' ',')\"\n");
            script.push_str("fi\n");
        }
    }
    script.push_str("echo \"LUNAR-DONE\"\n");
    script.push_str("sync\n");
    script.push_str("sleep 1\n");
    script.push_str("poweroff -f\n");
    Ok(script)
}

pub const ORDER_FILE: &str = "lunar/order";
pub const REPLAY_FILE: &str = "lunar/replay";
pub const START_PARAMETER: &str = "lunar.start";

fn set_section(timeout_secs: u64) -> String {
    template::render(
        template::QEMU_MODULES,
        &[
            ("start_parameter", START_PARAMETER),
            ("replay_file", REPLAY_FILE),
            ("order_file", ORDER_FILE),
            ("module_dir", MODULE_DIR),
            ("timeout_secs", &timeout_secs.to_string()),
        ],
    )
}

/// The initramfs directory that the extra files of a plugin section go to.
pub const PLUGIN_DIR: &str = "plugin";

/// An extra file of the initramfs: destination below [`PLUGIN_DIR`], content, permissions.
pub type ExtraFile = (String, Vec<u8>, u32);

pub fn initramfs_nodes(
    busybox: &[u8],
    init: &str,
    modules: &[(String, Vec<u8>)],
    extra: &[ExtraFile],
) -> Vec<Node> {
    let mut nodes = vec![
        Node::dir("bin", 0o755),
        Node::file("bin/busybox", 0o755, busybox),
        Node::dir("dev", 0o755),
        Node::char_device("dev/console", 0o600, 5, 1),
        Node::char_device("dev/null", 0o666, 1, 3),
        Node::char_device(format!("dev/{SERIAL_DEVICE}"), 0o620, 204, 64),
        Node::file("init", 0o755, init),
        Node::dir("lib", 0o755),
        Node::dir(MODULE_DIR, 0o755),
        Node::dir("proc", 0o755),
        Node::dir("sys", 0o755),
    ];
    for applet in APPLETS {
        nodes.push(Node::symlink(format!("bin/{applet}"), "busybox"));
    }
    nodes.push(Node::symlink("bin/sh", "busybox"));
    for (file, data) in modules {
        nodes.push(Node::file(
            format!("{MODULE_DIR}/{file}"),
            0o644,
            data.clone(),
        ));
    }
    let mut dirs = BTreeSet::new();
    for (dest, _, _) in extra {
        let mut dir = PLUGIN_DIR.to_string();
        if dirs.insert(dir.clone()) {
            nodes.push(Node::dir(dir.clone(), 0o755));
        }
        let parts: Vec<&str> = dest.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            dir = format!("{dir}/{part}");
            if dirs.insert(dir.clone()) {
                nodes.push(Node::dir(dir.clone(), 0o755));
            }
        }
    }
    for (dest, data, mode) in extra {
        nodes.push(Node::file(
            format!("{PLUGIN_DIR}/{dest}"),
            *mode,
            data.clone(),
        ));
    }
    nodes
}

pub fn qemu_argv(
    qemu: &str,
    kernel: &Path,
    initrd: &Path,
    smp: u32,
    timeout_secs: u64,
    cmdline: &str,
) -> Vec<String> {
    let mut argv: Vec<String> = [
        "timeout",
        "-k",
        &KILL_GRACE_SECS.to_string(),
        &timeout_secs.to_string(),
        qemu,
        "-M",
        "virt,gic-version=3",
        "-cpu",
        "max,pauth-impdef=on",
        "-accel",
        "tcg,thread=multi",
        "-smp",
        &smp.to_string(),
        "-m",
        &MEMORY_MB.to_string(),
        "-nographic",
        "-monitor",
        "none",
        "-serial",
        "stdio",
        "-nic",
        "none",
        "-no-reboot",
        "-kernel",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    argv.push(kernel.to_string_lossy().into_owned());
    argv.push("-initrd".to_string());
    argv.push(initrd.to_string_lossy().into_owned());
    argv.push("-append".to_string());
    argv.push(cmdline.to_string());
    argv
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct InsmodResult {
    pub seq: u32,
    pub file: String,
    pub rc: i32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Observed {
    pub kernel_started: bool,
    pub init_started: bool,
    pub console_unavailable: bool,
    pub done: bool,
    pub uname: Option<String>,
    pub cmdline: Option<String>,
    pub consoles: Option<String>,
    pub console_probe_on_serial: bool,
    pub sysfs: BTreeMap<String, String>,
    pub exists: BTreeMap<String, bool>,
    pub insmod: Vec<InsmodResult>,
    pub panics: Vec<String>,
    pub module_messages: Vec<String>,
}

fn key_value(rest: &str) -> Option<(&str, &str)> {
    rest.split_once('=')
}

pub fn parse_log(text: &str) -> Observed {
    parse_log_with(text, &BTreeMap::new())
}

/// [`parse_log`] that also keeps the lines of `not_loaded_logs`: for each
/// module name, the templates of the lines that say it was not loaded,
/// each matched with that name only.
pub fn parse_log_with(text: &str, not_loaded_logs: &BTreeMap<String, Vec<String>>) -> Observed {
    let not_loaded = |line: &str| {
        not_loaded_logs.iter().any(|(name, templates)| {
            templates
                .iter()
                .any(|template| capability::log_matches(template, name, line))
        })
    };
    let mut observed = Observed::default();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if let Some(rest) = line.strip_prefix("LUNAR-BOOT ") {
            match key_value(rest) {
                Some(("uname", value)) => observed.uname = Some(value.to_string()),
                Some(("cmdline", value)) => observed.cmdline = Some(value.to_string()),
                Some(("consoles", value)) => observed.consoles = Some(value.to_string()),
                _ => {}
            }
        } else if let Some(rest) = line.strip_prefix("LUNAR-SYSFS ") {
            if let Some((key, value)) = key_value(rest) {
                observed.sysfs.insert(key.to_string(), value.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("LUNAR-EXISTS ") {
            if let Some((path, value)) = key_value(rest)
                && matches!(value, "0" | "1")
            {
                observed.exists.insert(path.to_string(), value == "1");
            }
        } else if let Some(rest) = line.strip_prefix("LUNAR-RESULT ") {
            if let Some(result) = parse_result(rest) {
                observed.insmod.push(result);
            }
        } else if line == "LUNAR-DONE" {
            observed.done = true;
        } else if line.starts_with("LUNAR-PROBE console") {
            observed.console_probe_on_serial = true;
        } else {
            if line.contains("Linux version") || line.contains("Booting Linux") {
                observed.kernel_started = true;
            }
            if line.contains("Run /init as init process") {
                observed.init_started = true;
            }
            if line.contains("unable to open an initial console") {
                observed.console_unavailable = true;
            }
            if PANIC_PATTERNS.iter().any(|p| line.contains(p)) {
                observed.panics.push(line.to_string());
            }
            if MODULE_ERROR_PATTERNS.iter().any(|p| line.contains(p)) || not_loaded(line) {
                observed.module_messages.push(line.to_string());
            }
        }
    }
    observed
}

fn parse_result(rest: &str) -> Option<InsmodResult> {
    let mut seq = None;
    let mut file = None;
    let mut rc = None;
    for token in rest.split_whitespace() {
        match key_value(token)? {
            ("seq", value) => seq = value.parse().ok(),
            ("file", value) => file = Some(value.to_string()),
            ("rc", value) => rc = value.parse().ok(),
            ("part", _) => return None,
            _ => {}
        }
    }
    Some(InsmodResult {
        seq: seq?,
        file: file?,
        rc: rc?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub note: Option<String>,
}

impl Check {
    fn new(name: impl Into<String>, passed: bool) -> Self {
        Self {
            name: name.into(),
            status: if passed {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            expected: None,
            actual: None,
            note: None,
        }
    }

    fn compare(name: impl Into<String>, expected: &str, actual: Option<&str>) -> Self {
        Self {
            expected: Some(expected.to_string()),
            actual: actual.map(str::to_string),
            ..Self::new(name, actual == Some(expected))
        }
    }

    fn skipped(name: impl Into<String>, note: &str) -> Self {
        Self {
            status: CheckStatus::Skip,
            note: Some(note.to_string()),
            ..Self::new(name, true)
        }
    }

    fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct Expect<'a> {
    pub release: &'a str,
    pub version: &'a str,
    pub source: &'a str,
    pub flavor: Flavor,
    pub kmi: Option<&'a str>,
    pub capabilities: Option<&'a Providers>,
    pub runtime_checks: Option<&'a [RuntimeCheck]>,
    pub not_loaded: &'a [String],
    pub modules: &'a [String],
}

impl<'a> Expect<'a> {
    pub fn of(target: &'a Target, files: &'a [String]) -> Self {
        Self {
            release: &target.kernel_release,
            version: &target.product_version,
            source: &target.source,
            flavor: target.flavor,
            kmi: target.kmi.as_deref(),
            capabilities: target.capabilities.as_ref(),
            runtime_checks: target.runtime_checks.as_deref(),
            not_loaded: &target.not_loaded,
            modules: files,
        }
    }
}

pub fn judge(
    observed: &Observed,
    expect: &Expect,
    timed_out: bool,
    timeout_secs: u64,
) -> Vec<Check> {
    let mut checks = vec![
        Check::new("kernel_started", observed.kernel_started),
        Check::new("no_panic", observed.panics.is_empty())
            .with_note(observed.panics.first().cloned().unwrap_or_default()),
        Check::new("init_started", observed.init_started),
        Check::new("finished_in_time", !timed_out).with_note(if timed_out {
            format!("QEMU was killed after {timeout_secs} seconds")
        } else {
            String::new()
        }),
        Check::new("boot_done", observed.done),
        Check::compare("uname", expect.release, observed.uname.as_deref()),
    ];
    for check in &mut checks {
        if check.note.as_deref() == Some("") {
            check.note = None;
        }
    }
    if expect.capabilities.is_none() {
        checks.push(Check::skipped(
            "capabilities.legacy_record",
            LEGACY_CAPABILITIES,
        ));
    }
    match expect.runtime_checks {
        None => checks.push(Check::skipped("test.legacy_record", LEGACY_CHECKS)),
        Some(runtime_checks) => {
            for check in runtime_checks {
                let name = check.name();
                if let Some(reason) = &check.skip_reason {
                    checks.push(Check::skipped(name, reason));
                    continue;
                }
                let actual = observed.sysfs.get(&check.path).map(String::as_str);
                checks.push(match check.kind {
                    Kind::Exists | Kind::Absent => Check::compare(
                        name,
                        if check.kind == Kind::Exists { "1" } else { "0" },
                        observed
                            .exists
                            .get(&check.path)
                            .map(|exists| if *exists { "1" } else { "0" }),
                    ),
                    Kind::Equals => {
                        Check::compare(name, check.value.as_deref().unwrap_or_default(), actual)
                    }
                    Kind::Expect => {
                        let expected = match check.selector {
                            Some(Selector::Version) => Some(expect.version),
                            Some(Selector::Source) => Some(expect.source),
                            Some(Selector::Flavor) => Some(expect.flavor.as_str()),
                            Some(Selector::Kmi) => expect.kmi,
                            Some(Selector::ModulesNotLoaded) => {
                                let normalize = |value: &str| {
                                    value
                                        .split(',')
                                        .filter(|n| !n.is_empty())
                                        .collect::<BTreeSet<_>>()
                                        .into_iter()
                                        .collect::<Vec<_>>()
                                        .join(",")
                                };
                                let expected = normalize(&expect.not_loaded.join(","));
                                let actual = actual.map(normalize);
                                checks.push(Check::compare(name, &expected, actual.as_deref()));
                                continue;
                            }
                            None => None,
                        };
                        match expected {
                            Some(expected) => Check::compare(name, expected, actual),
                            None => Check::skipped(name, "no expected value in the build record"),
                        }
                    }
                });
            }
        }
    }
    for (index, file) in expect.modules.iter().enumerate() {
        let found = observed
            .insmod
            .iter()
            .find(|result| result.seq as usize == index + 1 && &result.file == file);
        let mut check = Check::new(format!("insmod.{file}"), found.is_some_and(|r| r.rc == 0));
        check.expected = Some("rc=0".to_string());
        check.actual = Some(match found {
            Some(result) => format!("rc={}", result.rc),
            None => "no result".to_string(),
        });
        checks.push(check);
    }
    checks
}

#[derive(Debug, Clone, Serialize)]
pub struct QemuRun {
    pub binary: String,
    pub version: Option<String>,
    pub argv: Vec<String>,
    pub smp: u32,
    pub memory_mb: u32,
    pub timeout_seconds: u64,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub seconds: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootReport {
    pub build_id: String,
    pub profile: Option<String>,
    pub runner: &'static str,
    pub kernel_release: String,
    pub unsafe_options: Vec<String>,
    pub passed: bool,
    pub qemu: QemuRun,
    pub busybox: Busybox,
    pub initramfs_bytes: u64,
    pub initramfs_sha256: String,
    pub modules: Vec<String>,
    pub observed: Observed,
    pub checks: Vec<Check>,
    pub notes: Vec<String>,
    pub log: String,
    pub exit_code: u8,
}

pub fn report_path(dist: &Path) -> PathBuf {
    dist.join(verify::REPORT_DIR).join(REPORT_FILE)
}

pub fn log_path(dist: &Path) -> PathBuf {
    dist.join(verify::REPORT_DIR).join(LOG_FILE)
}

pub fn write_report(dist: &Path, report: &BootReport) -> Result<PathBuf> {
    let path = report_path(dist);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(&path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}

pub fn program(runner: &Runner) -> Result<String> {
    match runner {
        Runner::Container(_) => Ok(QEMU_BINARY.to_string()),
        Runner::Host(host) => host
            .search_dirs
            .iter()
            .chain(host_search_dirs().iter())
            .map(|dir| dir.join(QEMU_BINARY))
            .find(|path| is_executable_file(path))
            .map(|path| path.to_string_lossy().into_owned())
            .with_context(|| {
                format!(
                    "{QEMU_BINARY} is not in the host PATH, which the host runner needs; install QEMU or use --runner container"
                )
            })
            .coded(
                ErrorDetails::new("qemu.unavailable")
                    .hint("install qemu-system-aarch64 on the host or use the container runner")
                    .next("lunar container build")
                    .next("lunar runner check --runner container"),
            ),
    }
}

/// A piece of init script that a plugin adds to the boot check, with the
/// files it needs, extra kernel parameters and extra time.
#[derive(Debug, Clone, Default)]
pub struct Section {
    pub text: String,
    pub files: Vec<ExtraFile>,
    pub cmdline_extra: Option<String>,
    pub extra_timeout: u64,
    /// Feature modules left to the section: they stay in the initramfs,
    /// but the boot check neither loads them nor expects their results.
    pub defer_modules: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub timeout_secs: u64,
    pub smp: u32,
    pub section: Option<Section>,
}

impl Options {
    pub fn timeout(&self) -> u64 {
        self.timeout_secs
            .saturating_add(self.section.as_ref().map_or(0, |s| s.extra_timeout))
    }

    pub fn cmdline(&self) -> String {
        match self
            .section
            .as_ref()
            .and_then(|s| s.cmdline_extra.as_deref())
        {
            Some(extra) => format!("{KERNEL_CMDLINE} {extra}"),
            None => KERNEL_CMDLINE.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RawBoot {
    pub argv: Vec<String>,
    pub exit_code: Option<i32>,
    pub seconds: f64,
    pub timed_out: bool,
    pub text: String,
}

pub struct Session<'a> {
    runner: &'a Runner,
    mounts: Mounts,
    view: View,
    stage: PathBuf,
    pub qemu: String,
    pub version: Option<String>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let _ = home::remove_tree(&self.stage);
    }
}

impl<'a> Session<'a> {
    pub fn start(runner: &'a Runner, home: &Home, target: &Target) -> Result<Self> {
        let image = target.dist.join("Image");
        if !image.is_file() {
            bail!("{} has no Image to boot", target.dist.display());
        }
        let qemu = program(runner)?;
        let stage = home.join(format!(
            "work/qemu-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))?;
        let out = stage.join("out");
        fs::create_dir_all(&out).with_context(|| format!("cannot create {}", out.display()))?;
        let mounts = Mounts {
            src: target.dist.clone(),
            out,
            toolchains: Vec::new(),
            ccache: None,
            modules: None,
            home: stage.join("home"),
            tmp: stage.join("tmp"),
        };
        let mut session = Self {
            runner,
            view: runner.view(&mounts)?,
            mounts,
            stage,
            qemu,
            version: None,
        };
        session.version = runner
            .run(
                &session.mounts,
                &RunSpec {
                    argv: vec![session.qemu.clone(), "--version".to_string()],
                    workdir: Some(session.view.out.clone()),
                    capture: true,
                    ..RunSpec::default()
                },
            )
            .ok()
            .filter(|outcome| outcome.success())
            .and_then(|outcome| outcome.stdout.lines().next().map(|l| l.trim().to_string()));
        Ok(session)
    }

    pub fn boot(
        &self,
        archive: &[u8],
        cmdline: &str,
        smp: u32,
        timeout_secs: u64,
        log: &Path,
    ) -> Result<RawBoot> {
        let initrd = self.mounts.out.join(INITRAMFS_FILE);
        fs::write(&initrd, archive)
            .with_context(|| format!("cannot write {}", initrd.display()))?;
        let argv = qemu_argv(
            &self.qemu,
            &self.view.src.join("Image"),
            &self.view.out.join(INITRAMFS_FILE),
            smp,
            timeout_secs,
            cmdline,
        );
        let result = self.runner.run(
            &self.mounts,
            &RunSpec {
                argv: argv.clone(),
                workdir: Some(self.view.out.clone()),
                log: Some(log.to_path_buf()),
                network: false,
                ..RunSpec::default()
            },
        )?;
        let text = fs::read_to_string(log).unwrap_or_default();
        let timed_out = matches!(result.exit_code, Some(TIMEOUT_EXIT) | Some(KILLED_EXIT));
        let started = text.contains("Linux version") || text.contains("Booting Linux");
        if !timed_out && result.exit_code != Some(0) && !started {
            return Err(anyhow!(
                "QEMU failed to start the kernel (exit {}); last lines of {}:\n{}",
                result
                    .exit_code
                    .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                log.display(),
                tail(&text)
            )
            .coded(
                ErrorDetails::new("qemu.boot_failed")
                    .at(log.display().to_string())
                    .hint("read the log and check that the build's Image boots on QEMU's virt machine")
                    .next(format!("lunar runner check --runner {}", self.runner.kind().as_str())),
            ));
        }
        Ok(RawBoot {
            argv,
            exit_code: result.exit_code,
            seconds: result.seconds,
            timed_out,
            text,
        })
    }
}

pub fn available(runner: &Runner) -> Result<(), String> {
    program(runner)
        .map(|_| ())
        .map_err(|err| format!("{err:#}"))
}

pub fn read_feature_modules(target: &Target) -> Result<Vec<(String, Vec<u8>)>> {
    let mut module_data = Vec::new();
    for module in &target.modules {
        let data = fs::read(&module.path)
            .with_context(|| format!("cannot read module {}", module.path.display()))?;
        if !module.sha256.is_empty() && content::hex(&Sha256::digest(&data)) != module.sha256 {
            bail!(
                "{} does not match the sha256 recorded in build.json",
                module.path.display()
            );
        }
        module_data.push((module.file.clone(), data));
    }
    Ok(load_order(module_data))
}

/// `modules` (file name, contents) in an order insmod can load them: each module after
/// the modules of the list that its `depends=` names, and otherwise in the given order.
/// insmod, unlike modprobe, does not load dependencies, and build.json lists the modules
/// by file name, so a module that uses another's exports would otherwise fail with
/// unknown symbols when its file name sorts first. A dependency outside the list (the
/// kernel's or a stock module's) does not count, and a module whose modinfo cannot be
/// read has none. The modules of a dependency cycle, and those that wait on one, come
/// last, in the given order, and insmod reports them.
fn load_order(modules: Vec<(String, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    let normalize = |name: &str| name.replace('-', "_");
    let info: Vec<(String, Vec<String>)> = modules
        .iter()
        .map(|(file, data)| {
            let stem = file.strip_suffix(".ko").unwrap_or(file);
            match crate::kmi::modcheck::parse_module(data) {
                Ok(info) => (
                    normalize(info.modinfo_value("name").unwrap_or(stem)),
                    info.depends().iter().map(|dep| normalize(dep)).collect(),
                ),
                Err(_) => (normalize(stem), Vec::new()),
            }
        })
        .collect();
    let mut placed = vec![false; modules.len()];
    let mut order = Vec::with_capacity(modules.len());
    let pending = |index: usize, placed: &[bool]| {
        info[index].1.iter().any(|dep| {
            info.iter()
                .enumerate()
                .any(|(other, (name, _))| other != index && !placed[other] && name == dep)
        })
    };
    while let Some(next) =
        (0..modules.len()).find(|&index| !placed[index] && !pending(index, &placed))
    {
        placed[next] = true;
        order.push(next);
    }
    order.extend((0..modules.len()).filter(|&index| !placed[index]));
    let mut modules: Vec<Option<(String, Vec<u8>)>> = modules.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| modules[index].take())
        .collect()
}

/// The feature modules the boot check loads: all of them but the ones a
/// section defers, each of which must be a feature module of the build.
fn boot_modules(
    build_id: &str,
    modules: &[(String, Vec<u8>)],
    deferred: &[String],
) -> Result<Vec<String>> {
    if let Some(unknown) = deferred
        .iter()
        .find(|file| !modules.iter().any(|(name, _)| name == *file))
    {
        return Err(ConfigError::new(format!(
            "--defer-module {unknown} is not a feature module of {build_id}"
        ))
        .with_code("cli.argument_invalid")
        .with_hint("name a module file that the build lists in build.json")
        .into());
    }
    Ok(modules
        .iter()
        .map(|(file, _)| file.clone())
        .filter(|file| !deferred.contains(file))
        .collect())
}

pub fn boot_notes(target: &Target, observed: &Observed) -> Vec<String> {
    let mut notes = Vec::new();
    if target.runtime_checks.as_ref().is_some_and(Vec::is_empty) {
        notes.push("the build selected no feature with runtime checks".to_string());
    }
    if target
        .capabilities
        .as_ref()
        .is_some_and(|providers| !providers.contains_key(&Capability::BuildInfo))
    {
        notes.push(
            "the build has no build_info provider: build identity was not checked".to_string(),
        );
    }
    if observed.console_unavailable {
        notes.push("the kernel could not open /dev/console in the initramfs".to_string());
    }
    if !observed.console_probe_on_serial {
        notes.push(
            "/dev/console does not reach the serial port (the built-in command line adds console=ttynull); the init script writes to /dev/ttyAMA0 instead"
                .to_string(),
        );
    }
    notes
}

pub fn run(
    runner: &Runner,
    home: &Home,
    config: &Qemu,
    target: &Target,
    options: Options,
    log: &Path,
) -> Result<BootReport> {
    if options.timeout_secs == 0 {
        return Err(ConfigError::new("--timeout must be at least 1 second")
            .with_code("cli.argument_invalid")
            .with_hint("set --timeout to a positive number of seconds")
            .with_next(format!(
                "lunar verify qemu {} --timeout 120",
                target.build_id
            ))
            .into());
    }
    let session = Session::start(runner, home, target)?;
    let busybox = busybox::ensure(home, runner, config)?;
    let busybox_bytes = fs::read(&busybox.path)
        .with_context(|| format!("cannot read {}", busybox.path.display()))?;
    let module_data = read_feature_modules(target)?;
    let section = options.section.as_ref();
    let files = boot_modules(
        &target.build_id,
        &module_data,
        section.map_or(&[][..], |s| &s.defer_modules[..]),
    )?;
    let init = init_script(
        &files,
        target.runtime_checks.as_deref().unwrap_or_default(),
        None,
        section.map(|s| s.text.as_str()),
    )?;
    let extra = section.map_or(&[][..], |s| &s.files[..]);
    let archive = cpio::write_newc(&initramfs_nodes(&busybox_bytes, &init, &module_data, extra))?;
    let timeout_secs = options.timeout();
    let object = format!(
        "{} in QEMU ({} vCPUs, {} MB, timeout {} s{})",
        target.kernel_release,
        options.smp,
        MEMORY_MB,
        timeout_secs,
        match section {
            Some(section) => format!(", plugin section: {} bytes", section.text.len()),
            None => String::new(),
        }
    );
    let raw = crate::infra::progress::step(crate::infra::progress::Verb::Booting, &object, |_| {
        session.boot(&archive, &options.cmdline(), options.smp, timeout_secs, log)
    })?;
    let observed = parse_log_with(&raw.text, &target.not_loaded_logs);
    let expect = Expect::of(target, &files);
    let checks = judge(&observed, &expect, raw.timed_out, timeout_secs);
    let passed = checks.iter().all(|check| check.status != CheckStatus::Fail);
    Ok(BootReport {
        build_id: target.build_id.clone(),
        profile: target.profile.clone(),
        runner: runner.kind().as_str(),
        kernel_release: target.kernel_release.clone(),
        unsafe_options: target.unsafe_options.clone(),
        passed,
        qemu: QemuRun {
            binary: session.qemu.clone(),
            version: session.version.clone(),
            argv: raw.argv,
            smp: options.smp,
            memory_mb: MEMORY_MB,
            timeout_seconds: timeout_secs,
            timed_out: raw.timed_out,
            exit_code: raw.exit_code,
            seconds: raw.seconds,
        },
        busybox,
        initramfs_bytes: archive.len() as u64,
        initramfs_sha256: content::hex(&Sha256::digest(&archive)),
        modules: files,
        notes: boot_notes(target, &observed),
        observed,
        checks,
        log: log.display().to_string(),
        exit_code: if passed { EXIT_OK } else { EXIT_VERIFY },
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::infra::error::assert_error_golden;
    use crate::infra::runner::HostRunner;

    const RELEASE: &str = "6.1.138-android14-11-lunar-2026.10.1";

    #[test]
    fn boot_failure_reports_the_qemu_log_and_runner() {
        let dir = std::env::temp_dir().join(format!("lunar-qemu-failure-{}", std::process::id()));
        let dist = dir.join("dist");
        fs::create_dir_all(&dist).unwrap();
        fs::write(dist.join("Image"), "kernel image").unwrap();
        for (program, script) in [
            (
                QEMU_BINARY,
                "#!/bin/sh\necho 'qemu: could not load kernel' >&2\nexit 1\n",
            ),
            ("timeout", "#!/bin/sh\nshift 3\nexec \"$@\"\n"),
        ] {
            let binary = dir.join(program);
            fs::write(&binary, script).unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let home = Home::new(dir.join("home"));
        let runner = Runner::Host(HostRunner {
            home: home.clone(),
            search_dirs: vec![dir.clone()],
        });
        let target = Target {
            build_id: "demo".into(),
            dist,
            profile: None,
            kernel_release: RELEASE.into(),
            product_version: String::new(),
            source: "android14-6.1".into(),
            flavor: Flavor::Gki,
            kmi: None,
            capabilities: None,
            runtime_checks: None,
            not_loaded: Vec::new(),
            not_loaded_logs: BTreeMap::new(),
            modules: Vec::new(),
            unsafe_options: Vec::new(),
        };
        let session = Session::start(&runner, &home, &target).unwrap();
        let log = dir.join("qemu.log");
        let err = session.boot(b"initrd", "", 1, 5, &log).unwrap_err();
        assert_error_golden(
            &err,
            "qemu.boot_failed",
            log.to_str().unwrap(),
            &[(&dir, "<work>")],
        );
        drop(session);
        fs::remove_dir_all(dir).unwrap();
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn runtime_checks() -> &'static [RuntimeCheck] {
        static CHECKS: std::sync::OnceLock<Vec<RuntimeCheck>> = std::sync::OnceLock::new();
        CHECKS.get_or_init(|| {
            [
                ("version", Selector::Version),
                ("flavor", Selector::Flavor),
                ("kmi", Selector::Kmi),
                ("source", Selector::Source),
                ("module_blocklist", Selector::ModulesNotLoaded),
            ]
            .into_iter()
            .map(|(path, selector)| RuntimeCheck {
                feature: "core/info".to_string(),
                kind: Kind::Expect,
                path: format!("/sys/kernel/lunar/{path}"),
                value: None,
                selector: Some(selector),
                skip_reason: None,
            })
            .collect()
        })
    }

    fn providers() -> &'static Providers {
        static PROVIDERS: std::sync::OnceLock<Providers> = std::sync::OnceLock::new();
        PROVIDERS.get_or_init(Providers::new)
    }

    fn init_script(
        modules: &[String],
        timeout: Option<u64>,
        section: Option<&str>,
    ) -> Result<String> {
        super::init_script(modules, runtime_checks(), timeout, section)
    }

    fn expect<'a>(blocklist: &'a [String], modules: &'a [String], checks: bool) -> Expect<'a> {
        Expect {
            release: RELEASE,
            version: "2026.10.1",
            source: "android14-6.1",
            flavor: Flavor::Gki,
            kmi: Some("android14-6.1:11"),
            capabilities: Some(providers()),
            runtime_checks: checks.then_some(runtime_checks()).or(Some(&[])),
            not_loaded: blocklist,
            modules,
        }
    }

    fn healthy_log(blocklist: &str, extra: &str) -> String {
        format!(
            "[    0.000000] Booting Linux on physical CPU 0x0000000000 [0x000f0510]\r\n\
[    0.000000] Linux version {RELEASE} (build@host) #1 SMP PREEMPT\r\n\
[    1.234567] Run /init as init process\r\n\
LUNAR-BOOT uname={RELEASE}\r\n\
LUNAR-BOOT cmdline=console=ttyAMA0 earlycon panic=-1 console=ttynull\r\n\
LUNAR-BOOT consoles=ttynull -W- (EC p ) 4:64;ttyAMA0 -W- (EC p a) 204:64;\r\n\
{extra}\
LUNAR-SYSFS /sys/kernel/lunar/flavor=gki\r\n\
LUNAR-SYSFS /sys/kernel/lunar/kmi=android14-6.1:11\r\n\
LUNAR-SYSFS /sys/kernel/lunar/module_blocklist={blocklist}\r\n\
LUNAR-SYSFS /sys/kernel/lunar/source=android14-6.1\r\n\
LUNAR-SYSFS /sys/kernel/lunar/version=2026.10.1\r\n\
LUNAR-DONE\r\n\
[    3.000000] reboot: Power down\r\n"
        )
    }

    fn failed(checks: &[Check]) -> Vec<&str> {
        checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .map(|c| c.name.as_str())
            .collect()
    }

    #[test]
    fn every_runtime_kind_passes_and_fails_and_skips_declared_paths() {
        let checks: Vec<RuntimeCheck> = serde_json::from_value(serde_json::json!([
            {"feature":"renamed/info", "kind":"exists", "path":"/exists"},
            {"feature":"renamed/info", "kind":"absent", "path":"/absent"},
            {"feature":"renamed/info", "kind":"equals", "path":"/equals", "value":"literal"},
            {"feature":"renamed/info", "kind":"expect", "path":"/expect", "selector":"version"},
            {"feature":"renamed/info", "kind":"exists", "path":"/skip", "skip_reason":"needs a device"},
            {"feature":"renamed/info", "kind":"expect", "path":"/kmi", "selector":"kmi"}
        ])).unwrap();
        let mut expected = expect(&[], &[], false);
        expected.runtime_checks = Some(&checks);
        expected.kmi = None;
        let good = parse_log(&healthy_log(
            "",
            "LUNAR-EXISTS /exists=1\nLUNAR-EXISTS /absent=0\nLUNAR-SYSFS /equals=literal\nLUNAR-SYSFS /expect=2026.10.1\n",
        ));
        let judged = judge(&good, &expected, false, 120);
        assert!(failed(&judged).is_empty(), "{judged:?}");
        for (path, reason) in [("/skip", "needs a device"), ("/kmi", "no expected value")] {
            let check = judged
                .iter()
                .find(|check| check.name.ends_with(path))
                .unwrap();
            assert_eq!(check.status, CheckStatus::Skip);
            assert!(check.note.as_ref().unwrap().contains(reason));
        }
        let bad = parse_log(&healthy_log(
            "",
            "LUNAR-EXISTS /exists=0\nLUNAR-EXISTS /absent=1\nLUNAR-SYSFS /equals=wrong\nLUNAR-SYSFS /expect=wrong\n",
        ));
        assert_eq!(failed(&judge(&bad, &expected, false, 120)).len(), 4);
        assert_eq!(
            failed(&judge(
                &parse_log(&healthy_log("", "")),
                &expected,
                false,
                120
            ))
            .len(),
            4
        );
        let init = super::init_script(&[], &checks, None, None).unwrap();
        assert!(!init.contains("/skip"));
        assert!(init.contains("LUNAR-EXISTS $f=$e"));
        assert!(!init.contains("/sys/kernel/lunar/*"));
    }

    #[test]
    fn runtime_paths_are_deduplicated_sorted_and_shell_quoted() {
        let checks: Vec<RuntimeCheck> = serde_json::from_value(serde_json::json!([
            {"feature":"x", "kind":"equals", "path":"/z", "value":"v"},
            {"feature":"x", "kind":"exists", "path":"/z"},
            {"feature":"x", "kind":"expect", "path":"/a'$(false)", "selector":"source"}
        ]))
        .unwrap();
        let script = super::init_script(&[], &checks, None, None).unwrap();
        assert_eq!(script.matches("f='/z'").count(), 1);
        assert!(script.find("f='/a").unwrap() < script.find("f='/z'").unwrap());
        assert!(script.contains("f='/a'\\''$(false)'"));
        assert_ne!(checks[0].name(), checks[1].name());
    }

    #[test]
    fn missing_record_fields_skip_with_reasons_but_empty_checks_do_not() {
        let observed = parse_log(&healthy_log("", ""));
        let mut expected = expect(&[], &[], false);
        expected.runtime_checks = None;
        expected.capabilities = None;
        let checks = judge(&observed, &expected, false, 120);
        for (name, reason) in [
            ("test.legacy_record", LEGACY_CHECKS),
            ("capabilities.legacy_record", LEGACY_CAPABILITIES),
        ] {
            let check = checks.iter().find(|c| c.name == name).unwrap();
            assert_eq!(check.status, CheckStatus::Skip);
            assert_eq!(check.note.as_deref(), Some(reason));
        }
        assert!(failed(&checks).is_empty());
        expected.runtime_checks = Some(&[]);
        expected.capabilities = Some(providers());
        assert!(
            !judge(&observed, &expected, false, 120)
                .iter()
                .any(|c| c.name.ends_with("legacy_record"))
        );
    }

    /// A minimal module object whose `.modinfo` holds `entries`.
    fn module_with_modinfo(entries: &[&str]) -> Vec<u8> {
        use object::write::Object;
        use object::{Architecture, BinaryFormat, Endianness, SectionKind};
        let mut object = Object::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
        let section = object.add_section(Vec::new(), b".modinfo".to_vec(), SectionKind::Data);
        let mut data = Vec::new();
        for entry in entries {
            data.extend_from_slice(entry.as_bytes());
            data.push(0);
        }
        object.append_section_data(section, &data, 1);
        object.write().unwrap()
    }

    #[test]
    fn modules_load_after_the_modules_they_depend_on() {
        let module =
            |file: &str, entries: &[&str]| (file.to_string(), module_with_modinfo(entries));
        let modules = vec![
            module("binder_gki.ko", &["name=binder_gki", "depends=millet_core"]),
            module("binder_prio.ko", &["name=binder_prio", "depends="]),
            module(
                "millet_binder.ko",
                &["name=millet_binder", "depends=millet_core"],
            ),
            module(
                "millet_core.ko",
                &["name=millet_core", "depends=stock_only"],
            ),
            module(
                "millet_hs.ko",
                &["name=millet_hs", "depends=millet_core,millet_pkg"],
            ),
            module("millet_pkg.ko", &["name=millet_pkg", "depends=millet_core"]),
            // The file name and the module name differ in - and _.
            module("mpam-policy.ko", &["name=mpam_policy", "depends=mpam_arch"]),
            module("mpam_arch.ko", &["name=mpam_arch"]),
            // Not a module object: it keeps its place.
            ("raw.ko".to_string(), b"not an ELF".to_vec()),
        ];
        let files: Vec<String> = load_order(modules)
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        assert_eq!(
            files,
            [
                "binder_prio.ko",
                "millet_core.ko",
                "binder_gki.ko",
                "millet_binder.ko",
                "millet_pkg.ko",
                "millet_hs.ko",
                "mpam_arch.ko",
                "mpam-policy.ko",
                "raw.ko",
            ]
        );
        // A cycle cannot be ordered: its modules come last, in their order.
        let cycle = vec![
            module("a.ko", &["name=a", "depends=b"]),
            module("b.ko", &["name=b", "depends=a"]),
            module("c.ko", &["name=c"]),
        ];
        let files: Vec<String> = load_order(cycle)
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        assert_eq!(files, ["c.ko", "a.ko", "b.ko"]);
        let cycle = vec![
            module("a.ko", &["name=a", "depends=b"]),
            module("b.ko", &["name=b", "depends=c"]),
            module("c.ko", &["name=c", "depends=a"]),
            module("d.ko", &["name=d", "depends=c"]),
        ];
        let files: Vec<String> = load_order(cycle)
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        assert_eq!(files, ["a.ko", "b.ko", "c.ko", "d.ko"]);
        // The boot check reads the modules of build.json in this order.
        let dir = std::env::temp_dir().join(format!("lunar-load-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut target_modules = Vec::new();
        for (file, entries) in [
            ("binder_gki.ko", ["name=binder_gki", "depends=millet_core"]),
            ("millet_core.ko", ["name=millet_core", "depends="]),
        ] {
            fs::write(dir.join(file), module_with_modinfo(&entries)).unwrap();
            target_modules.push(TargetModule {
                feature: "oems/xiaomi/power/millet".into(),
                file: file.into(),
                path: dir.join(file),
                sha256: String::new(),
            });
        }
        let target = Target {
            build_id: "demo".into(),
            dist: dir.clone(),
            profile: None,
            kernel_release: RELEASE.into(),
            product_version: String::new(),
            source: "android17-6.18".into(),
            flavor: Flavor::Gki,
            kmi: None,
            capabilities: None,
            runtime_checks: None,
            not_loaded: Vec::new(),
            not_loaded_logs: BTreeMap::new(),
            modules: target_modules,
            unsafe_options: Vec::new(),
        };
        let files: Vec<String> = read_feature_modules(&target)
            .unwrap()
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        assert_eq!(files, ["millet_core.ko", "binder_gki.ko"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deferred_modules_are_left_to_the_section() {
        let modules = vec![
            ("a.ko".to_string(), Vec::new()),
            ("b.ko".to_string(), Vec::new()),
        ];
        assert_eq!(boot_modules("b1", &modules, &[]).unwrap(), ["a.ko", "b.ko"]);
        assert_eq!(
            boot_modules("b1", &modules, &names(&["a.ko"])).unwrap(),
            ["b.ko"]
        );
        let err = boot_modules("b1", &modules, &names(&["c.ko"])).unwrap_err();
        assert!(
            err.to_string()
                .contains("c.ko is not a feature module of b1")
        );
    }

    #[test]
    fn init_script_lists_modules_in_order() {
        let script = init_script(&names(&["lunar_info.ko", "b-c.ko"]), None, None).unwrap();
        assert!(script.starts_with("#!/bin/busybox sh\n"));
        assert!(script.contains("mount -t sysfs sysfs /sys\n"));
        assert!(!script.contains("devtmpfs"));
        assert!(script.contains("exec >/dev/ttyAMA0 2>&1 </dev/ttyAMA0\n"));
        let first = script.find("insmod /lib/modules/lunar_info.ko\n").unwrap();
        let second = script.find("insmod /lib/modules/b-c.ko\n").unwrap();
        assert!(first < second);
        assert!(script.contains("echo \"LUNAR-RESULT seq=1 file=lunar_info.ko rc=$?\"\n"));
        assert!(script.contains("echo \"LUNAR-RESULT seq=2 file=b-c.ko rc=$?\"\n"));
        assert!(script.contains("f='/sys/kernel/lunar/flavor'\n"));
        assert!(script.trim_end().ends_with("poweroff -f"));
        assert!(script.find("LUNAR-DONE").unwrap() < script.find("poweroff").unwrap());
        assert!(!init_script(&[], None, None).unwrap().contains("insmod"));
        for bad in ["a b.ko", "x.ko; reboot", "$(x).ko", "plain", "a\"b.ko"] {
            assert!(init_script(&names(&[bad]), None, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn init_script_for_module_sets() {
        let script = init_script(&names(&["lunar_info.ko"]), Some(30), None).unwrap();
        assert!(script.contains("lunar.start=*) START=${arg#lunar.start=} ;;"));
        assert!(script.contains("if [ -f /lunar/replay ]; then"));
        assert!(script.contains("echo \"LUNAR-REPLAY-FAIL seq=$seq\""));
        assert!(script.contains("[ \"$seq\" -lt \"$START\" ] && continue"));
        assert!(script.contains("echo \"LUNAR-BEGIN seq=$seq part=$part file=$file\""));
        assert!(script.contains("timeout -s KILL 30 insmod \"/lib/modules/$part/$file\""));
        assert!(script.contains("echo \"LUNAR-RESULT seq=$seq part=$part file=$file rc=$rc\""));
        assert!(script.contains("done < /lunar/order\n"));
        assert!(script.contains("meminfo end\n"));
        let feature = script.find("file=lunar_info.ko rc=$?").unwrap();
        assert!(feature < script.find("LUNAR-BEGIN").unwrap());
        assert!(script.find("meminfo end").unwrap() < script.find("LUNAR-SYSFS").unwrap());
        assert!(script.find("LUNAR-SYSFS").unwrap() < script.find("LUNAR-DONE").unwrap());
        let plain = init_script(&names(&["lunar_info.ko"]), None, None).unwrap();
        assert!(!plain.contains("LUNAR-BEGIN") && !plain.contains("/lunar/order"));
    }

    /// `init_script(&files, None, ZramMode::Off)` before plugin sections replaced the zram mode.
    const GOLDEN_INIT: &str = r#"#!/bin/busybox sh
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
echo "LUNAR-PROBE console" > /dev/console
exec >/dev/ttyAMA0 2>&1 </dev/ttyAMA0
echo "LUNAR-BOOT uname=$(uname -r)"
echo "LUNAR-BOOT cmdline=$(cat /proc/cmdline)"
echo "LUNAR-BOOT consoles=$(cat /proc/consoles | tr '\n' ';')"
insmod /lib/modules/lunar_info.ko
echo "LUNAR-RESULT seq=1 file=lunar_info.ko rc=$?"
insmod /lib/modules/b-c.ko
echo "LUNAR-RESULT seq=2 file=b-c.ko rc=$?"
f='/sys/kernel/lunar/flavor'
if [ -e "$f" ]; then
  v=$(cat "$f")
  echo "LUNAR-SYSFS $f=$(printf '%s' "$v" | tr '\n' ',')"
fi
f='/sys/kernel/lunar/kmi'
if [ -e "$f" ]; then
  v=$(cat "$f")
  echo "LUNAR-SYSFS $f=$(printf '%s' "$v" | tr '\n' ',')"
fi
f='/sys/kernel/lunar/module_blocklist'
if [ -e "$f" ]; then
  v=$(cat "$f")
  echo "LUNAR-SYSFS $f=$(printf '%s' "$v" | tr '\n' ',')"
fi
f='/sys/kernel/lunar/source'
if [ -e "$f" ]; then
  v=$(cat "$f")
  echo "LUNAR-SYSFS $f=$(printf '%s' "$v" | tr '\n' ',')"
fi
f='/sys/kernel/lunar/version'
if [ -e "$f" ]; then
  v=$(cat "$f")
  echo "LUNAR-SYSFS $f=$(printf '%s' "$v" | tr '\n' ',')"
fi
echo "LUNAR-DONE"
sync
sleep 1
poweroff -f
"#;

    #[test]
    fn init_script_without_a_section_reads_only_declared_paths() {
        let script = init_script(&names(&["lunar_info.ko", "b-c.ko"]), None, None).unwrap();
        assert_eq!(script, GOLDEN_INIT);
    }

    #[test]
    fn init_script_runs_the_section_after_insmod_and_before_the_sysfs_files() {
        let section = "echo \"LUNAR-ZRAM begin\"\necho \"LUNAR-ZRAM end\"";
        let script = init_script(&names(&["lunar_info.ko"]), None, Some(section)).unwrap();
        assert!(script.contains(
            "file=lunar_info.ko rc=$?\"\n\necho \"LUNAR-ZRAM begin\"\necho \"LUNAR-ZRAM end\"\nf='/sys/kernel/lunar/flavor'\n"
        ));
        let sysfs = script.find("f='/sys/kernel/lunar/flavor'").unwrap();
        assert!(sysfs < script.find("LUNAR-DONE").unwrap());
    }

    #[test]
    fn set_result_lines_do_not_count_as_feature_results() {
        let observed = parse_log(
            "LUNAR-RESULT seq=1 part=vendor_boot file=a.ko rc=1\nLUNAR-RESULT seq=1 file=lunar_info.ko rc=0\n",
        );
        assert_eq!(observed.insmod.len(), 1);
        assert_eq!(observed.insmod[0].file, "lunar_info.ko");
    }

    #[test]
    fn initramfs_has_the_nodes_the_kernel_needs() {
        let nodes = initramfs_nodes(
            b"ELF",
            "#!/bin/busybox sh\n",
            &[("lunar_info.ko".to_string(), b"KO".to_vec())],
            &[],
        );
        let archive = cpio::write_newc(&nodes).unwrap();
        let entries = cpio::parse_newc(&archive, &mut |_, _| true).unwrap();
        let find = |name: &str| entries.iter().find(|e| e.name == name).unwrap();
        let console = find("dev/console");
        assert!(console.is_char_device());
        assert_eq!((console.rdev_major, console.rdev_minor), (5, 1));
        let serial = find("dev/ttyAMA0");
        assert_eq!((serial.rdev_major, serial.rdev_minor), (204, 64));
        assert_eq!(find("init").mode & 0o777, 0o755);
        assert_eq!(find("bin/busybox").data, b"ELF");
        assert_eq!(find("bin/insmod").data, b"busybox");
        assert_eq!(find("lib/modules/lunar_info.ko").data, b"KO");
        assert!(find("proc").is_dir() && find("sys").is_dir());
        assert_eq!(archive, cpio::write_newc(&nodes).unwrap());
    }

    #[test]
    fn qemu_command_line_is_built() {
        let argv = qemu_argv(
            "qemu-system-aarch64",
            Path::new("/lunar/src/Image"),
            Path::new("/lunar/out/initramfs.cpio"),
            4,
            300,
            KERNEL_CMDLINE,
        );
        assert_eq!(
            &argv[..5],
            ["timeout", "-k", "10", "300", "qemu-system-aarch64"]
        );
        let joined = argv.join(" ");
        for part in [
            "-M virt,gic-version=3",
            "-cpu max,pauth-impdef=on",
            "-accel tcg,thread=multi",
            "-smp 4",
            "-m 3072",
            "-nographic",
            "-no-reboot",
            "-kernel /lunar/src/Image",
            "-initrd /lunar/out/initramfs.cpio",
            "-nic none",
        ] {
            assert!(joined.contains(part), "{part} missing in {joined}");
        }
        assert_eq!(argv.last().unwrap(), KERNEL_CMDLINE);
        assert_eq!(argv[argv.len() - 2], "-append");
    }

    #[test]
    fn healthy_boot_passes() {
        let blocklist = names(&["cameralog", "rdbg"]);
        let log = healthy_log("cameralog,rdbg,", "");
        let observed = parse_log(&log);
        assert!(observed.kernel_started && observed.init_started && observed.done);
        assert_eq!(observed.uname.as_deref(), Some(RELEASE));
        assert_eq!(
            observed.sysfs["/sys/kernel/lunar/module_blocklist"],
            "cameralog,rdbg,"
        );
        assert!(observed.consoles.as_deref().unwrap().contains("ttynull"));
        assert!(!observed.console_probe_on_serial);
        let checks = judge(&observed, &expect(&blocklist, &[], true), false, 300);
        assert!(failed(&checks).is_empty(), "{checks:?}");
    }

    #[test]
    fn module_results_are_checked() {
        let files = names(&["lunar_info.ko"]);
        let log = healthy_log(
            "",
            "LUNAR-RESULT seq=1 file=lunar_info.ko rc=0\r\nLUNAR-PROBE console\r\n",
        );
        let observed = parse_log(&log);
        assert!(observed.console_probe_on_serial);
        assert_eq!(observed.insmod.len(), 1);
        let checks = judge(&observed, &expect(&[], &files, true), false, 300);
        assert!(failed(&checks).is_empty(), "{checks:?}");

        let log = healthy_log(
            "",
            "insmod: can't insert '/lib/modules/lunar_info.ko': unknown symbol in module\r\n\
[    2.000000] lunar_info: Unknown symbol foo (err -2)\r\n\
LUNAR-RESULT seq=1 file=lunar_info.ko rc=1\r\n",
        );
        let observed = parse_log(&log);
        assert_eq!(observed.module_messages.len(), 2);
        let checks = judge(&observed, &expect(&[], &files, true), false, 300);
        assert_eq!(failed(&checks), ["insmod.lunar_info.ko"]);

        let observed = parse_log(&healthy_log("", ""));
        let checks = judge(&observed, &expect(&[], &files, true), false, 300);
        let missing = checks
            .iter()
            .find(|c| c.name == "insmod.lunar_info.ko")
            .unwrap();
        assert_eq!(missing.actual.as_deref(), Some("no result"));
        assert_eq!(missing.status, CheckStatus::Fail);
    }

    #[test]
    fn panics_are_detected() {
        for line in [
            "[    1.0] Kernel panic - not syncing: VFS: Unable to mount root fs",
            "[    1.0] Internal error: Oops: 0000000096000004 [#1] PREEMPT SMP",
            "[    1.0] Unable to handle kernel NULL pointer dereference at virtual address 0",
        ] {
            let log = format!(
                "[    0.0] Linux version {RELEASE}\n[    0.9] Run /init as init process\n{line}\n"
            );
            let observed = parse_log(&log);
            assert_eq!(observed.panics, [line]);
            let checks = judge(&observed, &expect(&[], &[], true), false, 300);
            let bad = failed(&checks);
            assert!(
                bad.contains(&"no_panic") && bad.contains(&"boot_done"),
                "{bad:?}"
            );
        }
        let command_line = "[    0.0] Kernel command line: console=ttyAMA0 panic=-1";
        assert!(parse_log(command_line).panics.is_empty());
    }

    #[test]
    fn timeouts_fail_the_run() {
        let log =
            format!("[    0.0] Linux version {RELEASE}\n[    0.9] Run /init as init process\n");
        let observed = parse_log(&log);
        let checks = judge(&observed, &expect(&[], &[], true), true, 60);
        let bad = failed(&checks);
        assert!(bad.contains(&"finished_in_time") && bad.contains(&"boot_done"));
        let timeout = checks
            .iter()
            .find(|c| c.name == "finished_in_time")
            .unwrap();
        assert!(timeout.note.as_deref().unwrap().contains("60 seconds"));
    }

    #[test]
    fn sysfs_mismatches_fail() {
        let blocklist = names(&["cameralog", "rdbg"]);
        let log = healthy_log("cameralog,", "")
            .replace("version=2026.10.1", "version=2026.9.9")
            .replace("flavor=gki", "flavor=ogki");
        let observed = parse_log(&log);
        let checks = judge(&observed, &expect(&blocklist, &[], true), false, 300);
        assert_eq!(
            failed(&checks),
            [
                "test.core/info.expect./sys/kernel/lunar/version",
                "test.core/info.expect./sys/kernel/lunar/flavor",
                "test.core/info.expect./sys/kernel/lunar/module_blocklist"
            ]
        );
        let wrong_uname =
            healthy_log("", "").replace(&format!("uname={RELEASE}"), "uname=6.1.141-android14-11");
        let checks = judge(
            &parse_log(&wrong_uname),
            &expect(&[], &[], true),
            false,
            300,
        );
        assert_eq!(failed(&checks), ["uname"]);
        let order = healthy_log("rdbg,cameralog,", "");
        let checks = judge(
            &parse_log(&order),
            &expect(&blocklist, &[], true),
            false,
            300,
        );
        assert!(failed(&checks).is_empty(), "{checks:?}");
    }

    #[test]
    fn builds_without_runtime_checks_have_no_feature_assertions() {
        let log = "[    0.0] Linux version x\n[    0.9] Run /init as init process\n\
LUNAR-BOOT uname=6.1.138-android14-11-lunar-2026.10.1\nLUNAR-DONE\n";
        let checks = judge(&parse_log(log), &expect(&[], &[], false), false, 300);
        assert!(failed(&checks).is_empty(), "{checks:?}");
        let skipped = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Skip)
            .count();
        assert_eq!(skipped, 0);
    }

    #[test]
    fn empty_blocklist_means_an_empty_file() {
        let observed = parse_log(&healthy_log("", ""));
        let checks = judge(&observed, &expect(&[], &[], true), false, 300);
        assert!(failed(&checks).is_empty());
        let observed = parse_log(&healthy_log("rdbg,", ""));
        let checks = judge(&observed, &expect(&[], &[], true), false, 300);
        assert_eq!(
            failed(&checks),
            ["test.core/info.expect./sys/kernel/lunar/module_blocklist"]
        );
    }

    #[test]
    fn core_checks_read_as_plugin_api_checks() {
        let checks = [
            Check::new("kernel_started", true),
            Check::compare("uname", "a", Some("b")),
            Check::skipped("test.core/info.expect./sys/kernel/lunar/kmi", "no value")
                .with_note("why"),
        ];
        for check in checks {
            let text = serde_json::to_string(&check).unwrap();
            let api: lunar_plugin_api::Check = serde_json::from_str(&text).unwrap();
            assert_eq!(api.name, check.name);
            assert_eq!(
                serde_json::to_value(api.status).unwrap(),
                serde_json::to_value(check.status).unwrap()
            );
            assert_eq!(serde_json::to_string(&api).unwrap(), text);
            assert_eq!(
                (api.expected, api.actual, api.note),
                (check.expected, check.actual, check.note)
            );
        }
    }

    #[test]
    fn malformed_marker_lines_are_ignored() {
        let observed = parse_log(
            "LUNAR-RESULT seq=x file=a.ko rc=0\nLUNAR-RESULT seq=1 file=a.ko\nLUNAR-SYSFS novalue\nLUNAR-BOOT other=1\n",
        );
        assert!(observed.insmod.is_empty() && observed.sysfs.is_empty());
        assert!(observed.uname.is_none());
    }
}
