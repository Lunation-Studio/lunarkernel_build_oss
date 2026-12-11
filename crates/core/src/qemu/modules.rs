// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::build::capability::{self, Providers};
use crate::config::Qemu;
use crate::device::moduleset::{self, QemuSkip};
use crate::device::verify::{
    self, Issue, LoadedSet, ModuleResult, ModuleStatus, PARTITIONS, Role, StaticReport,
};
use crate::image::cpio::{self, Node};
use crate::infra::error::ConfigError;
use crate::infra::home::Home;
use crate::infra::report::{EXIT_OK, EXIT_VERIFY};
use crate::infra::runner::Runner;
use crate::qemu::busybox::{self, Busybox};
use crate::qemu::{
    self, Check, CheckStatus, Expect, LEGACY_CAPABILITIES, MEMORY_MB, MODULE_DIR, ORDER_FILE,
    Observed, QemuRun, REPLAY_FILE, START_PARAMETER, Session, Target, judge, parse_log_with,
};
use crate::source::version::Date;

pub const MODULE_TIMEOUT_SECS: u64 = 30;
pub const MAX_RESTARTS: u32 = 10;
pub const SECONDS_PER_MODULE: u64 = 2;

const WINDOW_LINES: usize = 400;
const KEPT_MESSAGES: usize = 6;
const TOP_REASONS: usize = 10;
const CRASH_TAIL_LINES: usize = 6;
const CRASH_EXCERPT_LINES: usize = 8;
const GUEST_TIMEOUT_CODES: [i32; 3] = [124, 137, 143];

/// A module of the run that is not loaded, from a `qemu_skip` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkipEntry {
    pub partition: String,
    pub file: String,
    pub reason: String,
}

/// The modules of the run that the `qemu_skip` entries of the module set
/// name (every partition's module of that name that is not shadowed), and
/// a note for each entry that names no module.
pub fn set_skip_entries(
    set_skips: &[QemuSkip],
    results: &[ModuleResult],
) -> (Vec<SkipEntry>, Vec<String>) {
    let mut entries: Vec<SkipEntry> = Vec::new();
    let mut unmatched = Vec::new();
    for skip in set_skips {
        let key = moduleset::qemu_skip_key(&skip.module);
        let mut found = false;
        for module in results
            .iter()
            .filter(|m| m.shadowed_by.is_none() && m.name == key)
        {
            found = true;
            if !entries
                .iter()
                .any(|e| e.partition == module.partition && e.file == module.file)
            {
                entries.push(SkipEntry {
                    partition: module.partition.clone(),
                    file: module.file.clone(),
                    reason: skip.reason.clone(),
                });
            }
        }
        if !found {
            unmatched.push(format!(
                "qemu_skip entry {} of the module set matches no module",
                skip.module
            ));
        }
    }
    (entries, unmatched)
}

/// An entry to paste into the `qemu_skip` array of the module set's
/// `meta.toml`, reviewed `today`.
pub fn suggest_skip(module: &str, reason: &str, today: Date) -> String {
    format!(
        "  {{\n    module = \"{module}\",\n    reason = \"{}\",\n    reviewed = \"{today}\",\n  }},\n",
        reason.replace('\\', "\\\\").replace('"', "'")
    )
}

fn valid_file(file: &str) -> bool {
    file.len() > ".ko".len()
        && file.ends_with(".ko")
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
}

#[derive(Debug, Clone)]
pub struct Planned {
    pub seq: u32,
    pub partition: String,
    pub file: String,
    pub name: String,
    pub role: Role,
    pub skip_reason: Option<String>,
    pub static_status: ModuleStatus,
    pub static_issues: Vec<Issue>,
    pub kernel_blocked: bool,
}

impl Planned {
    pub fn key(&self) -> String {
        format!("{}/{}", self.partition, self.file)
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub entries: Vec<Planned>,
    pub shadowed: Vec<(String, String)>,
    pub unlisted_not_loaded: usize,
    pub unmatched_skips: Vec<SkipEntry>,
}

pub fn plan(results: &[ModuleResult], all: bool, skips: &[SkipEntry]) -> Result<Plan> {
    let mut ordered: Vec<&ModuleResult> =
        results.iter().filter(|m| m.load_order.is_some()).collect();
    ordered.sort_by_key(|m| m.load_order);
    let mut extra: Vec<&ModuleResult> = results
        .iter()
        .filter(|m| m.load_order.is_none() && m.shadowed_by.is_none())
        .collect();
    let unlisted_not_loaded = if all { 0 } else { extra.len() };
    if all {
        ordered.append(&mut extra);
    }
    let mut used = BTreeSet::new();
    let mut entries = Vec::new();
    for (index, module) in ordered.iter().enumerate() {
        if !valid_file(&module.file) || !PARTITIONS.contains(&module.partition.as_str()) {
            bail!(
                "module {}/{} cannot be loaded by the init script (unsupported file name)",
                module.partition,
                module.file
            );
        }
        let skip = skips
            .iter()
            .find(|s| s.partition == module.partition && s.file == module.file);
        if let Some(skip) = skip {
            used.insert((skip.partition.clone(), skip.file.clone()));
        }
        entries.push(Planned {
            seq: u32::try_from(index + 1).context("too many modules")?,
            partition: module.partition.clone(),
            file: module.file.clone(),
            name: module.name.clone(),
            role: module.role,
            skip_reason: skip.map(|s| s.reason.clone()),
            static_status: module.status,
            static_issues: module.issues.clone(),
            kernel_blocked: module.blocked,
        });
    }
    let shadowed = results
        .iter()
        .filter_map(|m| m.shadowed_by.as_ref().map(|by| (m.key(), by.clone())))
        .collect();
    let unmatched_skips = skips
        .iter()
        .filter(|s| !used.contains(&(s.partition.clone(), s.file.clone())))
        .cloned()
        .collect();
    Ok(Plan {
        entries,
        shadowed,
        unlisted_not_loaded,
        unmatched_skips,
    })
}

pub fn order_text(entries: &[&Planned]) -> String {
    entries
        .iter()
        .map(|e| format!("{} {} {}\n", e.seq, e.partition, e.file))
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct RawResult {
    pub rc: Option<i32>,
    pub insmod_message: Option<String>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MemStage {
    pub stage: String,
    pub total_kb: Option<u64>,
    pub free_kb: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct SetBoot {
    pub begun: Vec<u32>,
    pub results: BTreeMap<u32, RawResult>,
    pub replayed: bool,
    pub replay_failed: Vec<u32>,
    pub mem: Vec<MemStage>,
}

fn tokens(rest: &str) -> BTreeMap<&str, &str> {
    rest.split_whitespace()
        .filter_map(|token| token.split_once('='))
        .collect()
}

pub fn strip_stamps(line: &str) -> &str {
    let mut rest = line.trim();
    while rest.starts_with('[') {
        match rest.find(']') {
            Some(end) => rest = rest[end + 1..].trim_start(),
            None => break,
        }
    }
    rest
}

pub fn parse_set_boot(text: &str) -> SetBoot {
    let mut boot = SetBoot::default();
    let mut current: Option<u32> = None;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if let Some(rest) = line.strip_prefix("LUNAR-BEGIN ") {
            if let Some(seq) = tokens(rest).get("seq").and_then(|v| v.parse().ok()) {
                current = Some(seq);
                boot.begun.push(seq);
                boot.results.entry(seq).or_default();
            }
        } else if let Some(rest) = line.strip_prefix("LUNAR-INSMOD ") {
            let seq: Option<u32> = tokens(rest).get("seq").and_then(|v| v.parse().ok());
            if let (Some(seq), Some((_, message))) = (seq, rest.split_once("msg="))
                && let Some(result) = boot.results.get_mut(&seq)
            {
                result.insmod_message = Some(message.replace('|', " ").trim().to_string());
            }
        } else if let Some(rest) = line.strip_prefix("LUNAR-RESULT ") {
            let parts = tokens(rest);
            if parts.contains_key("part") {
                let seq: Option<u32> = parts.get("seq").and_then(|v| v.parse().ok());
                let rc: Option<i32> = parts.get("rc").and_then(|v| v.parse().ok());
                if let (Some(seq), Some(rc)) = (seq, rc) {
                    boot.results.entry(seq).or_default().rc = Some(rc);
                    if current == Some(seq) {
                        current = None;
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("LUNAR-REPLAY-FAIL ") {
            if let Some(seq) = tokens(rest).get("seq").and_then(|v| v.parse().ok()) {
                boot.replay_failed.push(seq);
            }
        } else if line == "LUNAR-REPLAYED" {
            boot.replayed = true;
        } else if let Some(rest) = line.strip_prefix("LUNAR-MEM ") {
            let parts = tokens(rest);
            boot.mem.push(MemStage {
                stage: parts.get("stage").unwrap_or(&"").to_string(),
                total_kb: parts.get("MemTotal_kb").and_then(|v| v.parse().ok()),
                free_kb: parts.get("MemFree_kb").and_then(|v| v.parse().ok()),
            });
        } else if !line.starts_with("LUNAR-")
            && let Some(seq) = current
        {
            let result = boot.results.entry(seq).or_default();
            if result.lines.len() < WINDOW_LINES {
                result.lines.push(line.to_string());
            }
        }
    }
    boot
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Conclusion {
    Loaded,
    Blocked,
    Rejected,
    InitFailed,
    Crashed,
    Skipped,
    NotRun,
}

impl Conclusion {
    pub const ALL: [Conclusion; 7] = [
        Conclusion::Loaded,
        Conclusion::Blocked,
        Conclusion::Rejected,
        Conclusion::InitFailed,
        Conclusion::Crashed,
        Conclusion::Skipped,
        Conclusion::NotRun,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Conclusion::Loaded => "loaded",
            Conclusion::Blocked => "blocked",
            Conclusion::Rejected => "rejected",
            Conclusion::InitFailed => "init-failed",
            Conclusion::Crashed => "crashed",
            Conclusion::Skipped => "skipped",
            Conclusion::NotRun => "not-run",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub conclusion: Conclusion,
    pub reason: Option<String>,
    pub rc: Option<i32>,
    pub errno: Option<String>,
    pub symbols: Vec<String>,
    pub messages: Vec<String>,
}

impl Outcome {
    fn plain(conclusion: Conclusion, reason: Option<String>) -> Self {
        Self {
            conclusion,
            reason,
            rc: None,
            errno: None,
            symbols: Vec::new(),
            messages: Vec::new(),
        }
    }
}

const ERRNO_TEXTS: &[(&str, &str)] = &[
    ("invalid module format", "ENOEXEC"),
    ("Exec format error", "ENOEXEC"),
    ("unknown symbol in module, or unknown parameter", "ENOENT"),
    ("No such file or directory", "ENOENT"),
    ("module has wrong symbol version", "ESRCH"),
    ("kernel does not support requested operation", "ENOSYS"),
    ("Function not implemented", "ENOSYS"),
    ("Operation not permitted", "EPERM"),
    ("Permission denied", "EACCES"),
    ("File exists", "EEXIST"),
    ("No such device or address", "ENXIO"),
    ("No such device", "ENODEV"),
    ("Cannot allocate memory", "ENOMEM"),
    ("Invalid argument", "EINVAL"),
    ("Input/output error", "EIO"),
    ("Device or resource busy", "EBUSY"),
    ("Resource temporarily unavailable", "EAGAIN"),
    ("Required key not available", "ENOKEY"),
    ("Key was rejected by service", "EKEYREJECTED"),
    ("Unknown error 517", "EPROBE_DEFER"),
    ("Bad address", "EFAULT"),
    ("Connection timed out", "ETIMEDOUT"),
    ("Operation not supported", "EOPNOTSUPP"),
    ("No data available", "ENODATA"),
    ("No space left on device", "ENOSPC"),
    ("No such process", "ESRCH"),
];

pub fn parse_errno(message: &str) -> Option<String> {
    let text = message
        .rsplit_once("': ")
        .map_or(message, |(_, text)| text)
        .trim();
    ERRNO_TEXTS
        .iter()
        .find(|(known, _)| text.starts_with(known))
        .map(|(_, name)| (*name).to_string())
}

fn loader_lines<'a>(name: &str, lines: &'a [String]) -> Vec<&'a str> {
    lines
        .iter()
        .map(|line| strip_stamps(line))
        .filter(|line| {
            line.split_once(": ")
                .is_some_and(|(who, _)| who.replace('-', "_") == name)
        })
        .collect()
}

fn after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    text.split_once(marker).map(|(_, rest)| rest)
}

fn first_word(text: &str) -> String {
    text.split_whitespace().next().unwrap_or("").to_string()
}

fn unique(mut items: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items.retain(|item| seen.insert(item.clone()));
    items
}

/// The outcome of the module `name` from its result `raw`; `logs` are the
/// templates of the lines that say `name` was not loaded, those of the
/// plugins that expect it ([`crate::build::not_loaded::logs_of`]).
pub fn classify(name: &str, raw: &RawResult, logs: &[String]) -> Outcome {
    let rc = raw.rc;
    let ours = loader_lines(name, &raw.lines);
    let blocked = logs.iter().any(|template| {
        raw.lines
            .iter()
            .any(|line| capability::log_matches(template, name, strip_stamps(line)))
    });
    let errno = raw.insmod_message.as_deref().and_then(parse_errno);
    let mut messages: Vec<String> = ours
        .iter()
        .take(KEPT_MESSAGES)
        .map(|line| (*line).to_string())
        .collect();
    if let Some(message) = &raw.insmod_message {
        messages.push(message.clone());
    }
    let outcome = |conclusion, reason: Option<&str>, symbols: Vec<String>| Outcome {
        conclusion,
        reason: reason.map(str::to_string),
        rc,
        errno: errno.clone(),
        symbols: unique(symbols),
        messages: messages.clone(),
    };
    match rc {
        Some(0) if blocked => return outcome(Conclusion::Blocked, None, Vec::new()),
        Some(0) => return outcome(Conclusion::Loaded, None, Vec::new()),
        Some(code) if GUEST_TIMEOUT_CODES.contains(&code) && raw.insmod_message.is_none() => {
            return outcome(
                Conclusion::Crashed,
                Some("hung: killed after the guest timeout"),
                Vec::new(),
            );
        }
        None => return outcome(Conclusion::NotRun, Some("no result"), Vec::new()),
        Some(_) => {}
    }
    let symbols_after = |marker: &str| -> Vec<String> {
        ours.iter()
            .filter_map(|line| after(line, marker))
            .map(first_word)
            .collect()
    };
    let mut unknown = Vec::new();
    let mut crc = symbols_after("disagrees about version of symbol ");
    for line in &ours {
        let Some(rest) = after(line, "Unknown symbol ") else {
            continue;
        };
        let symbol = first_word(rest);
        if after(rest, "(err ").is_some_and(|code| code.starts_with("-22)")) {
            crc.push(symbol);
        } else {
            unknown.push(symbol);
        }
    }
    if !crc.is_empty() {
        return outcome(Conclusion::Rejected, Some("crc-mismatch"), crc);
    }
    if !unknown.is_empty() {
        return outcome(Conclusion::Rejected, Some("unknown-symbol"), unknown);
    }
    let duplicate = symbols_after("exports duplicate symbol ");
    if !duplicate.is_empty() {
        return outcome(Conclusion::Rejected, Some("duplicate-export"), duplicate);
    }
    if ours.iter().any(|line| line.contains("version magic")) {
        return outcome(Conclusion::Rejected, Some("vermagic-mismatch"), Vec::new());
    }
    if ours
        .iter()
        .any(|line| line.contains("rotected symbol") || line.contains("protected export"))
    {
        return outcome(Conclusion::Rejected, Some("protected-export"), Vec::new());
    }
    match errno.as_deref() {
        Some("ENOKEY") | Some("EKEYREJECTED") => {
            outcome(Conclusion::Rejected, Some("signature"), Vec::new())
        }
        Some("ENOEXEC") => outcome(Conclusion::Rejected, Some("invalid-format"), Vec::new()),
        Some("EEXIST") => outcome(Conclusion::Rejected, Some("already-loaded"), Vec::new()),
        Some("ESRCH") => outcome(Conclusion::Rejected, Some("crc-mismatch"), Vec::new()),
        Some(name) => outcome(Conclusion::InitFailed, Some(name), Vec::new()),
        None => {
            let reason = rc.map(|code| format!("rc={code}"));
            outcome(Conclusion::InitFailed, reason.as_deref(), Vec::new())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Agreement {
    Consistent,
    Inconsistent,
    NotCompared,
}

pub fn static_classes(issues: &[Issue]) -> BTreeSet<&'static str> {
    issues
        .iter()
        .map(|issue| match issue {
            Issue::MissingSymbols { .. }
            | Issue::ProviderNotLoaded { .. }
            | Issue::ProviderBlocked { .. }
            | Issue::MissingDeps { .. }
            | Issue::DependencyFailed { .. } => "unknown-symbol",
            Issue::CrcMismatch { .. } => "crc-mismatch",
            Issue::DuplicateExports { .. } => "duplicate-export",
            Issue::VermagicMismatch { .. } => "vermagic-mismatch",
            Issue::BuiltinName { .. } => "already-loaded",
        })
        .collect()
}

pub fn describe_static(issues: &[Issue]) -> String {
    if issues.is_empty() {
        return "no issue".to_string();
    }
    issues
        .iter()
        .map(|issue| {
            let symbols: Vec<String> = match issue {
                Issue::MissingSymbols { symbols } => symbols.clone(),
                Issue::ProviderNotLoaded { symbols } | Issue::ProviderBlocked { symbols } => {
                    symbols.iter().map(|s| s.symbol.clone()).collect()
                }
                Issue::CrcMismatch { symbols, .. } => {
                    symbols.iter().map(|s| s.symbol.clone()).collect()
                }
                Issue::DuplicateExports { symbols } => {
                    symbols.iter().map(|s| s.symbol.clone()).collect()
                }
                Issue::MissingDeps { deps } | Issue::DependencyFailed { deps } => deps.clone(),
                Issue::VermagicMismatch { .. } | Issue::BuiltinName { .. } => Vec::new(),
            };
            if symbols.is_empty() {
                issue.label().to_string()
            } else {
                let shown: Vec<&str> = symbols.iter().take(3).map(String::as_str).collect();
                format!(
                    "{}({}{})",
                    issue.label(),
                    shown.join(","),
                    if symbols.len() > 3 { ",…" } else { "" }
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn describe_runtime(outcome: &Outcome) -> String {
    let mut text = outcome.conclusion.label().to_string();
    if let Some(reason) = &outcome.reason {
        text.push_str(&format!(" {reason}"));
    }
    if !outcome.symbols.is_empty() {
        let shown: Vec<&str> = outcome.symbols.iter().take(3).map(String::as_str).collect();
        text.push_str(&format!("({})", shown.join(",")));
    }
    text
}

fn runtime_matches(reason: &str, classes: &BTreeSet<&'static str>) -> bool {
    classes.contains(reason)
        || (reason == "invalid-format"
            && ["crc-mismatch", "vermagic-mismatch", "duplicate-export"]
                .iter()
                .any(|class| classes.contains(class)))
        || (reason == "signature" && classes.contains("protected-export"))
}

pub fn compare(
    planned: &Planned,
    outcome: &Outcome,
    capabilities: Option<&Providers>,
) -> (Agreement, Option<String>) {
    if capabilities.is_none()
        && (planned.kernel_blocked || planned.static_status == ModuleStatus::Blocked)
    {
        return (
            Agreement::NotCompared,
            Some(LEGACY_CAPABILITIES.to_string()),
        );
    }
    use Conclusion::*;
    let both = || {
        format!(
            "static: {} {}; runtime: {}",
            match planned.static_status {
                ModuleStatus::Pass => "pass",
                ModuleStatus::Fail => "fail",
                ModuleStatus::ForcedPass => "forced-pass",
                ModuleStatus::Blocked => "blocked",
            },
            describe_static(&planned.static_issues),
            describe_runtime(outcome)
        )
    };
    match outcome.conclusion {
        Crashed | Skipped | NotRun => return (Agreement::NotCompared, None),
        Rejected if outcome.reason.as_deref() == Some("provider-unavailable") => {
            return (Agreement::NotCompared, None);
        }
        _ => {}
    }
    let consistent = match planned.static_status {
        ModuleStatus::Pass | ModuleStatus::ForcedPass => {
            matches!(outcome.conclusion, Loaded | InitFailed | Blocked)
        }
        ModuleStatus::Blocked => outcome.conclusion == Blocked,
        ModuleStatus::Fail => {
            outcome.conclusion == Rejected
                && outcome.reason.as_deref().is_some_and(|reason| {
                    runtime_matches(reason, &static_classes(&planned.static_issues))
                })
        }
    };
    if consistent {
        (Agreement::Consistent, None)
    } else {
        (Agreement::Inconsistent, Some(both()))
    }
}

fn blocklist_violation(
    entry: &Planned,
    outcome: &Outcome,
    capabilities: Option<&Providers>,
) -> bool {
    capabilities.is_some()
        && entry.kernel_blocked
        && !matches!(
            outcome.conclusion,
            Conclusion::Skipped | Conclusion::NotRun | Conclusion::Crashed | Conclusion::Blocked
        )
}

fn enforcement_check(
    capabilities: Option<&Providers>,
    blocked_in_plan: bool,
    blocklist_violations: &[String],
) -> Check {
    if capabilities.is_none() {
        Check::skipped("blocklist.enforced", qemu::LEGACY_CAPABILITIES)
    } else if !blocked_in_plan {
        Check {
            name: "blocklist.enforced".to_string(),
            status: CheckStatus::Skip,
            expected: None,
            actual: None,
            note: Some("no module of the run is on the kernel blocklist".to_string()),
        }
    } else {
        Check {
            name: "blocklist.enforced".to_string(),
            status: if blocklist_violations.is_empty() {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            expected: Some("blocked modules return 0 and log the block".to_string()),
            actual: Some(if blocklist_violations.is_empty() {
                "as expected".to_string()
            } else {
                format!("not blocked: {}", blocklist_violations.join(", "))
            }),
            note: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SetModule {
    pub seq: u32,
    pub partition: String,
    pub file: String,
    pub name: String,
    pub role: Role,
    pub conclusion: Conclusion,
    pub reason: Option<String>,
    pub rc: Option<i32>,
    pub errno: Option<String>,
    pub symbols: Vec<String>,
    pub messages: Vec<String>,
    pub boot: Option<u32>,
    pub static_status: ModuleStatus,
    pub static_reasons: String,
    pub agreement: Agreement,
    pub disagreement: Option<String>,
    pub blocklist_violation: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootSummary {
    pub index: u32,
    pub start_seq: u32,
    pub replayed_modules: usize,
    pub timeout_seconds: u64,
    pub seconds: f64,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub ended: &'static str,
    pub crashed_seq: Option<u32>,
    pub initramfs_bytes: u64,
    pub mem: Vec<MemStage>,
    pub log: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionCounts {
    pub partition: String,
    pub modules: usize,
    pub listed: usize,
    pub conclusions: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReasonCount {
    pub reason: String,
    pub symbol: Option<String>,
    pub modules: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedModule {
    pub partition: String,
    pub file: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CrashEntry {
    pub partition: String,
    pub file: String,
    pub boot: u32,
    pub reason: String,
    pub messages: Vec<String>,
    pub suggested_skip: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Agreements {
    pub consistent: usize,
    pub inconsistent: usize,
    pub not_compared: usize,
    pub disagreements: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetReport {
    pub build_id: String,
    pub profile: Option<String>,
    pub runner: &'static str,
    pub kernel_release: String,
    pub unsafe_options: Vec<String>,
    pub module_set: String,
    pub all_modules: bool,
    pub passed: bool,
    pub qemu: QemuRun,
    pub busybox: Busybox,
    pub boots: Vec<BootSummary>,
    pub restarts: u32,
    pub total_seconds: f64,
    pub partitions: Vec<PartitionCounts>,
    pub modules: Vec<SetModule>,
    pub top_rejections: Vec<ReasonCount>,
    pub crashed: Vec<CrashEntry>,
    pub skipped: Vec<SkippedModule>,
    pub agreements: Agreements,
    pub kernel_blocklist: Vec<String>,
    pub blocklist_violations: Vec<String>,
    pub checks: Vec<Check>,
    pub notes: Vec<String>,
    pub log: String,
    pub boot_logs: Vec<String>,
    pub exit_code: u8,
}

pub fn report_path(dist: &Path, module_set: &str) -> PathBuf {
    dist.join(verify::REPORT_DIR)
        .join(format!("qemu-{module_set}.json"))
}

pub fn log_path(dist: &Path, module_set: &str) -> PathBuf {
    dist.join(verify::REPORT_DIR)
        .join(format!("qemu-{module_set}.log"))
}

fn boot_log_path(dist: &Path, module_set: &str, index: u32) -> PathBuf {
    dist.join(verify::REPORT_DIR)
        .join(format!("qemu-{module_set}-boot{index}.log"))
}

pub fn write_report(dist: &Path, report: &SetReport) -> Result<PathBuf> {
    let path = report_path(dist, &report.module_set);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(&path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

pub fn boot_timeout(base_secs: u64, modules_in_boot: usize) -> u64 {
    base_secs.saturating_add(SECONDS_PER_MODULE.saturating_mul(modules_in_boot as u64))
}

fn replay_archive(replay: &[&Planned]) -> Result<Vec<u8>> {
    cpio::write_newc(&[
        Node::dir("lunar", 0o755),
        Node::file(REPLAY_FILE, 0o644, order_text(replay)),
    ])
}

pub fn crash_reason(raw: &qemu::RawBoot, observed: &Observed) -> String {
    if let Some(panic) = observed.panics.first() {
        return strip_stamps(panic).to_string();
    }
    if raw.timed_out {
        return "QEMU hit the watchdog timeout".to_string();
    }
    "the guest stopped before it finished".to_string()
}

pub fn culprit_of(entries: &[Planned], last: u32, text: &str) -> u32 {
    blamed_module(text)
        .and_then(|name| {
            entries
                .iter()
                .filter(|e| e.name == name && e.seq <= last)
                .map(|e| e.seq)
                .max()
        })
        .unwrap_or(last)
}

pub fn restart_from(culprit: u32, last: u32, last_finished: bool) -> u32 {
    if culprit != last && !last_finished {
        last
    } else {
        last + 1
    }
}

pub fn mark_provider_unavailable(outcome: &mut Outcome, down: &BTreeMap<String, String>) -> bool {
    if outcome.conclusion != Conclusion::Rejected
        || outcome.reason.as_deref() != Some("unknown-symbol")
        || outcome.symbols.is_empty()
        || !outcome.symbols.iter().all(|s| down.contains_key(s))
    {
        return false;
    }
    let providers: BTreeSet<&str> = outcome
        .symbols
        .iter()
        .filter_map(|s| down.get(s).map(String::as_str))
        .collect();
    outcome.messages.push(format!(
        "the missing symbols come from {}, which crashed, failed to initialise or was not loaded",
        providers.into_iter().collect::<Vec<_>>().join(", ")
    ));
    outcome.reason = Some("provider-unavailable".to_string());
    true
}

pub fn panic_excerpt(text: &str, count: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(at) = lines
        .iter()
        .position(|line| qemu::PANIC_PATTERNS.iter().any(|p| line.contains(p)))
    else {
        return Vec::new();
    };
    lines[at..]
        .iter()
        .take(count)
        .map(|l| strip_stamps(l.trim_end_matches('\r')).to_string())
        .collect()
}

pub fn blamed_module(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|line| qemu::PANIC_PATTERNS.iter().any(|p| line.contains(p)))?;
    let tag = |line: &str| -> Option<String> {
        let line = line.trim_end_matches('\r').trim_end();
        let inner = line.strip_suffix(']')?;
        let name = &inner[inner.rfind('[')? + 1..];
        (!name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
        .then(|| name.replace('-', "_"))
    };
    let window = &lines[at..lines.len().min(at + 60)];
    for prefix in ["pc : ", "lr : "] {
        if let Some(name) = window
            .iter()
            .filter(|line| strip_stamps(line).starts_with(prefix))
            .find_map(|line| tag(line))
        {
            return Some(name);
        }
    }
    let trace = window
        .iter()
        .position(|line| strip_stamps(line).starts_with("Call trace:"))?;
    window[trace + 1..].iter().find_map(|line| tag(line))
}

fn tail_lines(text: &str, count: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|l| strip_stamps(l.trim_end_matches('\r')).to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub struct SetOptions {
    pub timeout_secs: u64,
    pub smp: u32,
    pub all: bool,
}

struct Slot {
    outcome: Outcome,
    boot: Option<u32>,
}

pub fn run(
    runner: &Runner,
    home: &Home,
    config: &Qemu,
    target: &Target,
    set: &LoadedSet,
    static_report: &StaticReport,
    options: SetOptions,
) -> Result<SetReport> {
    if options.timeout_secs == 0 {
        return Err(ConfigError::new("--timeout must be at least 1 second").into());
    }
    let (skips, unmatched_set_skips) =
        set_skip_entries(&set.meta.qemu_skip, &static_report.modules);
    let planned = plan(&static_report.modules, options.all, &skips)?;
    let runnable: Vec<&Planned> = planned
        .entries
        .iter()
        .filter(|e| e.skip_reason.is_none())
        .collect();
    let session = Session::start(runner, home, target)?;
    let busybox = busybox::ensure(home, runner, config)?;
    let busybox_bytes = fs::read(&busybox.path)
        .with_context(|| format!("cannot read {}", busybox.path.display()))?;
    let feature_modules = qemu::read_feature_modules(target)?;
    let feature_files: Vec<String> = feature_modules.iter().map(|(f, _)| f.clone()).collect();
    let init = qemu::init_script(
        &feature_files,
        target.runtime_checks.as_deref().unwrap_or_default(),
        Some(MODULE_TIMEOUT_SECS),
        None,
    )?;
    let set_dir = moduleset::module_set_dir(home, &set.meta.name)?;
    let base = {
        let mut nodes = qemu::initramfs_nodes(&busybox_bytes, &init, &feature_modules, &[]);
        nodes.push(Node::dir("lunar", 0o755));
        nodes.push(Node::file(ORDER_FILE, 0o644, order_text(&runnable)));
        let mut dirs = BTreeSet::new();
        for entry in &runnable {
            if dirs.insert(entry.partition.clone()) {
                nodes.push(Node::dir(
                    format!("{MODULE_DIR}/{}", entry.partition),
                    0o755,
                ));
            }
            let path = set_dir.join(&entry.partition).join(&entry.file);
            let data = fs::read(&path)
                .with_context(|| format!("cannot read module {}", path.display()))?;
            nodes.push(Node::file(
                format!("{MODULE_DIR}/{}/{}", entry.partition, entry.file),
                0o644,
                data,
            ));
        }
        cpio::write_newc(&nodes)?
    };

    let dist = &target.dist;
    let mut slots: BTreeMap<u32, Slot> = BTreeMap::new();
    let mut crashed_info: BTreeMap<u32, (u32, String, Vec<String>)> = BTreeMap::new();
    let mut boots: Vec<BootSummary> = Vec::new();
    let mut logs: Vec<PathBuf> = Vec::new();
    let mut replay: Vec<u32> = Vec::new();
    let mut start = runnable.first().map_or(1, |e| e.seq);
    let mut restarts = 0u32;
    let mut unavailable: BTreeSet<u32> = BTreeSet::new();
    let mut aborted: Option<String> = None;
    let by_seq: BTreeMap<u32, &Planned> = planned.entries.iter().map(|e| (e.seq, e)).collect();
    let mut total_seconds = 0.0;

    let (raw, observed) = loop {
        let index = u32::try_from(boots.len() + 1).unwrap_or(u32::MAX);
        let remaining = runnable.iter().filter(|e| e.seq >= start).count();
        let timeout = boot_timeout(options.timeout_secs, remaining + replay.len());
        let replay_entries: Vec<&Planned> = replay
            .iter()
            .filter_map(|s| by_seq.get(s).copied())
            .collect();
        let mut archive = Vec::with_capacity(base.len() + 4096);
        archive.extend_from_slice(&base);
        if !replay_entries.is_empty() {
            archive.extend_from_slice(&replay_archive(&replay_entries)?);
        }
        let cmdline = format!("{} {START_PARAMETER}={start}", qemu::KERNEL_CMDLINE);
        let log = boot_log_path(dist, &set.meta.name, index);
        let object = format!(
            "QEMU boot {index}: {remaining} modules from #{start}{} ({} vCPUs, {} MB, timeout {timeout} s)",
            if replay_entries.is_empty() {
                String::new()
            } else {
                format!(", {} replayed", replay_entries.len())
            },
            options.smp,
            MEMORY_MB
        );
        let raw =
            crate::infra::progress::step(crate::infra::progress::Verb::Booting, &object, |_| {
                session.boot(&archive, &cmdline, options.smp, timeout, &log)
            })?;
        total_seconds += raw.seconds;
        logs.push(log.clone());
        let events = parse_set_boot(&raw.text);
        let observed = parse_log_with(&raw.text, &target.not_loaded_logs);
        for (seq, result) in &events.results {
            let Some(entry) = by_seq.get(seq) else {
                continue;
            };
            if result.rc.is_none() {
                continue;
            }
            let outcome = classify(
                &entry.name,
                result,
                crate::build::not_loaded::logs_of(&target.not_loaded_logs, &entry.name),
            );
            slots.insert(
                *seq,
                Slot {
                    outcome,
                    boot: Some(index),
                },
            );
        }
        let last_begin = if observed.done {
            None
        } else {
            events.begun.last().copied()
        };
        let culprit = last_begin.map(|last| culprit_of(&planned.entries, last, &raw.text));
        let ended = if observed.done {
            "done"
        } else if raw.timed_out {
            "timeout"
        } else {
            "crash"
        };
        boots.push(BootSummary {
            index,
            start_seq: start,
            replayed_modules: replay_entries.len(),
            timeout_seconds: timeout,
            seconds: raw.seconds,
            timed_out: raw.timed_out,
            exit_code: raw.exit_code,
            ended,
            crashed_seq: culprit,
            initramfs_bytes: archive.len() as u64,
            mem: events.mem.clone(),
            log: log.display().to_string(),
        });
        replay = replay_after(&replay, &events, &slots, index);
        replay.retain(|s| !events.replay_failed.contains(s));
        unavailable.extend(events.replay_failed.iter().copied());
        if observed.done {
            break (raw, observed);
        }
        let (Some(seq), Some(last)) = (culprit, last_begin) else {
            aborted = Some(format!(
                "boot {index} stopped before the first module ({})",
                crash_reason(&raw, &observed)
            ));
            break (raw, observed);
        };
        let reason = crash_reason(&raw, &observed);
        let mut messages = panic_excerpt(&raw.text, CRASH_EXCERPT_LINES);
        if messages.is_empty() {
            messages = tail_lines(&raw.text, CRASH_TAIL_LINES);
        }
        crashed_info.insert(seq, (index, reason.clone(), messages));
        slots.insert(
            seq,
            Slot {
                outcome: Outcome {
                    conclusion: Conclusion::Crashed,
                    reason: Some(reason),
                    rc: events.results.get(&seq).and_then(|r| r.rc),
                    errno: None,
                    symbols: Vec::new(),
                    messages: Vec::new(),
                },
                boot: Some(index),
            },
        );
        replay.retain(|s| *s != seq);
        restarts += 1;
        let unfinished = events.results.get(&last).is_none_or(|r| r.rc.is_none());
        start = if seq != last && unfinished {
            last
        } else {
            last + 1
        };
        if restarts > MAX_RESTARTS {
            aborted = Some(format!(
                "stopped after {MAX_RESTARTS} restarts; the remaining modules were not run"
            ));
            break (raw, observed);
        }
    };

    let module_of = |entry: &Planned| {
        set.partitions
            .iter()
            .flat_map(|p| &p.modules)
            .find(|m| m.partition == entry.partition && m.file == entry.file)
    };
    let add_exports = |down: &mut BTreeMap<String, String>, entry: &Planned| {
        if let Some(module) = module_of(entry) {
            for symbol in module.info.exported.keys() {
                down.entry(symbol.clone()).or_insert_with(|| entry.key());
            }
        }
    };
    let mut down: BTreeMap<String, String> = BTreeMap::new();
    for entry in &planned.entries {
        let missing = match slots.get(&entry.seq) {
            Some(slot) => slot.outcome.conclusion == Conclusion::Crashed,
            None => true,
        };
        if missing || entry.skip_reason.is_some() || unavailable.contains(&entry.seq) {
            add_exports(&mut down, entry);
        }
    }

    let mut modules = Vec::new();
    let mut blocklist_violations = Vec::new();
    for entry in &planned.entries {
        let (mut outcome, boot) = match slots.remove(&entry.seq) {
            Some(slot) => (slot.outcome, slot.boot),
            None => match &entry.skip_reason {
                Some(reason) => (
                    Outcome::plain(Conclusion::Skipped, Some(reason.clone())),
                    None,
                ),
                None => (
                    Outcome::plain(Conclusion::NotRun, Some("not reached".to_string())),
                    None,
                ),
            },
        };
        if let Some(reason) = &entry.skip_reason {
            outcome = Outcome::plain(Conclusion::Skipped, Some(reason.clone()));
        }
        mark_provider_unavailable(&mut outcome, &down);
        let provides_nothing = match outcome.conclusion {
            Conclusion::InitFailed => true,
            Conclusion::Rejected => outcome.reason.as_deref() == Some("provider-unavailable"),
            _ => false,
        };
        if provides_nothing {
            add_exports(&mut down, entry);
        }
        let violation = blocklist_violation(entry, &outcome, target.capabilities.as_ref());
        if violation {
            blocklist_violations.push(entry.key());
        }
        let (agreement, disagreement) = compare(entry, &outcome, target.capabilities.as_ref());
        modules.push(SetModule {
            seq: entry.seq,
            partition: entry.partition.clone(),
            file: entry.file.clone(),
            name: entry.name.clone(),
            role: entry.role,
            conclusion: outcome.conclusion,
            reason: outcome.reason,
            rc: outcome.rc,
            errno: outcome.errno,
            symbols: outcome.symbols,
            messages: outcome.messages,
            boot,
            static_status: entry.static_status,
            static_reasons: describe_static(&entry.static_issues),
            agreement,
            disagreement,
            blocklist_violation: violation,
        });
    }

    let mut partitions = Vec::new();
    for partition in PARTITIONS {
        let members: Vec<&SetModule> = modules
            .iter()
            .filter(|m| m.partition == partition)
            .collect();
        if members.is_empty() {
            continue;
        }
        let mut conclusions = BTreeMap::new();
        for conclusion in Conclusion::ALL {
            let count = members
                .iter()
                .filter(|m| m.conclusion == conclusion)
                .count();
            if count > 0 {
                conclusions.insert(conclusion.label().to_string(), count);
            }
        }
        partitions.push(PartitionCounts {
            partition: partition.to_string(),
            modules: members.len(),
            listed: members.iter().filter(|m| m.role == Role::Listed).count(),
            conclusions,
        });
    }

    let mut counts: BTreeMap<(String, Option<String>), usize> = BTreeMap::new();
    for module in modules
        .iter()
        .filter(|m| m.conclusion == Conclusion::Rejected)
    {
        let reason = module.reason.clone().unwrap_or_default();
        if module.symbols.is_empty() {
            *counts.entry((reason.clone(), None)).or_default() += 1;
        }
        for symbol in &module.symbols {
            *counts
                .entry((reason.clone(), Some(symbol.clone())))
                .or_default() += 1;
        }
    }
    let mut top_rejections: Vec<ReasonCount> = counts
        .into_iter()
        .map(|((reason, symbol), modules)| ReasonCount {
            reason,
            symbol,
            modules,
        })
        .collect();
    top_rejections.sort_by(|a, b| {
        b.modules
            .cmp(&a.modules)
            .then_with(|| (&a.reason, &a.symbol).cmp(&(&b.reason, &b.symbol)))
    });
    top_rejections.truncate(TOP_REASONS);

    let crashed: Vec<CrashEntry> = modules
        .iter()
        .filter(|m| m.conclusion == Conclusion::Crashed)
        .map(|m| {
            let (boot, reason, messages) = crashed_info.get(&m.seq).cloned().unwrap_or((
                m.boot.unwrap_or(0),
                m.reason.clone().unwrap_or_default(),
                Vec::new(),
            ));
            let skip_reason = format!(
                "crashed the kernel in QEMU ({}): {}",
                target.kernel_release, reason
            );
            CrashEntry {
                partition: m.partition.clone(),
                file: m.file.clone(),
                boot,
                suggested_skip: suggest_skip(&m.name, &skip_reason, Date::today_utc()),
                reason,
                messages,
            }
        })
        .collect();

    let skipped: Vec<SkippedModule> = modules
        .iter()
        .filter(|m| m.conclusion == Conclusion::Skipped)
        .map(|m| SkippedModule {
            partition: m.partition.clone(),
            file: m.file.clone(),
            reason: m.reason.clone().unwrap_or_default(),
        })
        .collect();

    let mut agreements = Agreements::default();
    for module in &modules {
        match module.agreement {
            Agreement::Consistent => agreements.consistent += 1,
            Agreement::Inconsistent => {
                agreements.inconsistent += 1;
                agreements.disagreements.push(format!(
                    "{}/{}: {}",
                    module.partition,
                    module.file,
                    module.disagreement.clone().unwrap_or_default()
                ));
            }
            Agreement::NotCompared => agreements.not_compared += 1,
        }
    }

    let expect = Expect::of(target, &feature_files);
    let mut checks = judge(&observed, &expect, raw.timed_out, options.timeout_secs);
    let listed = || modules.iter().filter(|m| m.role == Role::Listed);
    let rejected_listed = listed()
        .filter(|m| {
            m.conclusion == Conclusion::Rejected
                && m.reason.as_deref() != Some("provider-unavailable")
        })
        .count();
    let crashed_listed = listed()
        .filter(|m| m.conclusion == Conclusion::Crashed)
        .count();
    let listed_bad = rejected_listed + crashed_listed;
    let mut listed_check = Check {
        name: "modules.listed".to_string(),
        status: if listed_bad == 0 {
            CheckStatus::Pass
        } else {
            CheckStatus::Fail
        },
        expected: Some("no rejected or crashed module in modules.load".to_string()),
        actual: Some(format!(
            "{rejected_listed} rejected, {crashed_listed} crashed"
        )),
        note: None,
    };
    if let Some(message) = &aborted {
        listed_check.status = CheckStatus::Fail;
        listed_check.note = Some(message.clone());
    }
    checks.push(listed_check);
    let blocked_in_plan = planned.entries.iter().any(|e| e.kernel_blocked);
    checks.push(enforcement_check(
        target.capabilities.as_ref(),
        blocked_in_plan,
        &blocklist_violations,
    ));
    let passed = checks.iter().all(|c| c.status != CheckStatus::Fail);

    let mut notes = qemu::boot_notes(target, &observed);
    if options.all {
        notes.push(
            "--all: modules that the load model does not load (in no loaded modules.load and not depended on, or system_dlkm modules without a vendor dependent) were loaded after the listed ones"
                .to_string(),
        );
    } else if planned.unlisted_not_loaded > 0 {
        notes.push(format!(
            "{} modules of the set are not loaded by the load model (in no loaded modules.load and not depended on, or system_dlkm modules without a vendor dependent) and were not loaded (use --all)",
            planned.unlisted_not_loaded
        ));
    }
    if !planned.shadowed.is_empty() {
        notes.push(format!(
            "{} modules are shadowed by a module of the same name in another partition and were not loaded",
            planned.shadowed.len()
        ));
    }
    for skip in &planned.unmatched_skips {
        notes.push(format!(
            "qemu_skip entry for {}/{} matches no module of this run (it may be a module the load model does not load; use --all)",
            skip.partition, skip.file
        ));
    }
    notes.extend(unmatched_set_skips);
    if restarts > 0 {
        notes.push(format!(
            "{restarts} restarts after crashes; modules loaded before a crash were loaded again (silently) before the run went on, so later modules still find their dependencies. The effects of the crashed module itself are gone"
        ));
    }
    if modules
        .iter()
        .any(|m| m.conclusion == Conclusion::InitFailed)
    {
        notes.push("init-failed means the loader accepted the module and its init function returned an error; without the hardware this is normal and does not fail the run".to_string());
    }
    if let Some(message) = aborted {
        notes.push(message);
    }
    notes.push("crashed, skipped, not-run and provider-unavailable modules are not compared with the static check".to_string());

    let exit_code = if passed { EXIT_OK } else { EXIT_VERIFY };
    let boot_logs: Vec<String> = logs.iter().map(|p| p.display().to_string()).collect();
    let log = concatenate_logs(dist, &set.meta.name, &boot_logs)?;
    Ok(SetReport {
        build_id: target.build_id.clone(),
        profile: target.profile.clone(),
        runner: runner.kind().as_str(),
        kernel_release: target.kernel_release.clone(),
        unsafe_options: target.unsafe_options.clone(),
        module_set: set.meta.name.clone(),
        all_modules: options.all,
        passed,
        qemu: QemuRun {
            binary: session.qemu.clone(),
            version: session.version.clone(),
            argv: raw.argv.clone(),
            smp: options.smp,
            memory_mb: MEMORY_MB,
            timeout_seconds: options.timeout_secs,
            timed_out: raw.timed_out,
            exit_code: raw.exit_code,
            seconds: raw.seconds,
        },
        busybox,
        boots,
        restarts,
        total_seconds,
        partitions,
        modules,
        top_rejections,
        crashed,
        skipped,
        agreements,
        kernel_blocklist: target.not_loaded.clone(),
        blocklist_violations,
        checks,
        notes,
        log: log.display().to_string(),
        boot_logs,
        exit_code,
    })
}

fn replay_after(
    replay: &[u32],
    events: &SetBoot,
    slots: &BTreeMap<u32, Slot>,
    boot: u32,
) -> Vec<u32> {
    let mut next: Vec<u32> = replay.to_vec();
    for seq in &events.begun {
        let loaded = slots.get(seq).is_some_and(|slot| {
            slot.boot == Some(boot) && slot.outcome.conclusion == Conclusion::Loaded
        });
        if loaded && !next.contains(seq) {
            next.push(*seq);
        }
    }
    next
}

pub fn concatenate_logs(dist: &Path, module_set: &str, logs: &[String]) -> Result<PathBuf> {
    let path = log_path(dist, module_set);
    let mut text = String::new();
    for (index, log) in logs.iter().enumerate() {
        text.push_str(&format!("===== boot {} ({}) =====\n", index + 1, log));
        text.push_str(&fs::read_to_string(log).unwrap_or_default());
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    fn classify(name: &str, raw: &super::RawResult) -> super::Outcome {
        super::classify(
            name,
            raw,
            &["lunar: module {name} is blocked by the kernel blocklist".to_string()],
        )
    }
    fn compare(
        planned: &super::Planned,
        outcome: &super::Outcome,
    ) -> (super::Agreement, Option<String>) {
        super::compare(planned, outcome, Some(&Default::default()))
    }

    use super::*;
    use crate::device::verify::{CrcChange, ProviderSymbol};

    fn result(
        partition: &str,
        file: &str,
        order: Option<usize>,
        role: Role,
        status: ModuleStatus,
        issues: Vec<Issue>,
    ) -> ModuleResult {
        ModuleResult {
            partition: partition.to_string(),
            file: file.to_string(),
            name: crate::device::modules::module_name(file),
            role,
            load_order: order,
            blocklisted: false,
            blocked: status == ModuleStatus::Blocked,
            signed: false,
            vermagic: None,
            shadowed_by: None,
            status,
            issues,
            undetermined: Vec::new(),
            outside_kmi: Vec::new(),
        }
    }

    fn pass(partition: &str, file: &str, order: Option<usize>, role: Role) -> ModuleResult {
        result(partition, file, order, role, ModuleStatus::Pass, Vec::new())
    }

    fn raw(rc: Option<i32>, message: Option<&str>, lines: &[&str]) -> RawResult {
        RawResult {
            rc,
            insmod_message: message.map(str::to_string),
            lines: lines.iter().map(|l| l.to_string()).collect(),
        }
    }

    fn crc_issue() -> Issue {
        Issue::CrcMismatch {
            symbols: vec![CrcChange {
                symbol: "kmalloc_caches".into(),
                expected: "0x1".into(),
                actual: "0x2".into(),
                provider: "kernel".into(),
            }],
            forced: false,
        }
    }

    fn missing_issue() -> Issue {
        Issue::ProviderNotLoaded {
            symbols: vec![ProviderSymbol {
                symbol: "foo_api".into(),
                module: "foo".into(),
            }],
        }
    }

    #[test]
    fn crashed_modules_get_a_qemu_skip_suggestion() {
        let today: Date = "2026-11-21".parse().unwrap();
        let suggestion = suggest_skip("a", "crashed \"hard\"", today);
        assert_eq!(
            suggestion,
            "  {\n    module = \"a\",\n    reason = \"crashed 'hard'\",\n    reviewed = \"2026-11-21\",\n  },\n"
        );
        // It pastes into qemu_skip of meta.toml as it is.
        let parsed: toml::Table =
            toml::from_str(&format!("qemu_skip = [\n{suggestion}]\n")).unwrap();
        let entries: Vec<QemuSkip> = parsed["qemu_skip"].clone().try_into().unwrap();
        assert_eq!(entries[0].reviewed.as_deref(), Some("2026-11-21"));
    }

    #[test]
    fn module_set_skips_become_skip_entries_by_module_name() {
        let mut shadow = pass("vendor_dlkm", "close-loop.ko", None, Role::Dependency);
        shadow.shadowed_by = Some("vendor_boot/close_loop.ko".into());
        let results = vec![
            pass("vendor_boot", "close_loop.ko", Some(0), Role::Listed),
            pass("vendor_boot", "other.ko", Some(1), Role::Listed),
            pass("system_dlkm", "twin.ko", Some(2), Role::Listed),
            pass("vendor_dlkm", "twin.ko", Some(3), Role::Listed),
            shadow,
        ];
        let entry = |module: &str, reason: &str| QemuSkip {
            module: module.into(),
            reason: reason.into(),
            reviewed: None,
        };
        let set_skips = vec![
            entry("close_loop", "AMU"),
            entry("twin", "both"),
            entry("gone", "x"),
        ];
        let (merged, unmatched) = set_skip_entries(&set_skips, &results);
        let found: Vec<(&str, &str, &str)> = merged
            .iter()
            .map(|e| (e.partition.as_str(), e.file.as_str(), e.reason.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("vendor_boot", "close_loop.ko", "AMU"),
                ("system_dlkm", "twin.ko", "both"),
                ("vendor_dlkm", "twin.ko", "both"),
            ]
        );
        assert_eq!(unmatched.len(), 1);
        assert!(unmatched[0].contains("gone"), "{unmatched:?}");

        let planned = plan(&results, false, &merged).unwrap();
        let skipped: Vec<(&str, Option<&str>)> = planned
            .entries
            .iter()
            .map(|e| (e.file.as_str(), e.skip_reason.as_deref()))
            .collect();
        assert_eq!(
            skipped,
            [
                ("close_loop.ko", Some("AMU")),
                ("other.ko", None),
                ("twin.ko", Some("both")),
                ("twin.ko", Some("both")),
            ]
        );
        assert!(planned.unmatched_skips.is_empty());
        let (none, nothing) = set_skip_entries(&[], &results);
        assert!(none.is_empty() && nothing.is_empty());
    }

    #[test]
    fn plan_follows_the_static_load_order() {
        let mut shadow = pass("vendor_dlkm", "dup.ko", None, Role::Dependency);
        shadow.shadowed_by = Some("system_dlkm/dup.ko".into());
        let results = vec![
            pass("vendor_dlkm", "late.ko", Some(2), Role::Listed),
            pass("system_dlkm", "dup.ko", Some(1), Role::Dependency),
            pass("vendor_boot", "early.ko", Some(0), Role::Listed),
            pass("vendor_boot", "extra.ko", None, Role::Unlisted),
            shadow,
            result(
                "vendor_dlkm",
                "rdbg.ko",
                Some(3),
                Role::Listed,
                ModuleStatus::Blocked,
                Vec::new(),
            ),
        ];
        let skips = vec![SkipEntry {
            partition: "vendor_dlkm".into(),
            file: "late.ko".into(),
            reason: "crashes".into(),
        }];
        let plan = plan(&results, false, &skips).unwrap();
        let files: Vec<(&str, u32)> = plan
            .entries
            .iter()
            .map(|e| (e.file.as_str(), e.seq))
            .collect();
        assert_eq!(
            files,
            [
                ("early.ko", 1),
                ("dup.ko", 2),
                ("late.ko", 3),
                ("rdbg.ko", 4)
            ]
        );
        assert_eq!(plan.entries[2].skip_reason.as_deref(), Some("crashes"));
        assert!(plan.entries[3].kernel_blocked);
        assert_eq!(plan.unlisted_not_loaded, 1);
        assert_eq!(
            plan.shadowed,
            [(
                "vendor_dlkm/dup.ko".to_string(),
                "system_dlkm/dup.ko".to_string()
            )]
        );
        assert!(plan.unmatched_skips.is_empty());

        let all = super::plan(&results, true, &[]).unwrap();
        assert_eq!(all.entries.len(), 5);
        assert_eq!(all.entries[4].file, "extra.ko");
        assert_eq!(all.unlisted_not_loaded, 0);

        let unknown = [SkipEntry {
            partition: "vendor_boot".into(),
            file: "nothing.ko".into(),
            reason: "r".into(),
        }];
        assert_eq!(
            super::plan(&results, false, &unknown)
                .unwrap()
                .unmatched_skips
                .len(),
            1
        );

        let runnable: Vec<&Planned> = plan
            .entries
            .iter()
            .filter(|e| e.skip_reason.is_none())
            .collect();
        assert_eq!(
            order_text(&runnable),
            "1 vendor_boot early.ko\n2 system_dlkm dup.ko\n4 vendor_dlkm rdbg.ko\n"
        );
        let bad = [pass("vendor_boot", "a b.ko", Some(0), Role::Listed)];
        assert!(super::plan(&bad, false, &[]).is_err());
    }

    #[test]
    fn boot_logs_are_split_per_module() {
        let text = "\
[    1.0] Run /init as init process
LUNAR-MEM stage=start MemTotal_kb=3050664 MemFree_kb=2848104
LUNAR-REPLAY-FAIL seq=2
LUNAR-REPLAYED
[    2.0] replay noise
LUNAR-BEGIN seq=5 part=vendor_boot file=a.ko
[    2.1] a: Unknown symbol foo (err -2)
LUNAR-INSMOD seq=5 msg=insmod: can't insert '/lib/modules/vendor_boot/a.ko': unknown symbol in module, or unknown parameter
LUNAR-RESULT seq=5 part=vendor_boot file=a.ko rc=1
[    2.2] between modules
LUNAR-BEGIN seq=6 part=vendor_boot file=b.ko
[    2.3] b: something
LUNAR-RESULT seq=6 part=vendor_boot file=b.ko rc=0
LUNAR-BEGIN seq=7 part=vendor_dlkm file=c.ko
[    2.4] boom
LUNAR-MEM stage=end MemTotal_kb=3050664 MemFree_kb=2708996
";
        let boot = parse_set_boot(text);
        assert_eq!(boot.begun, [5, 6, 7]);
        assert!(boot.replayed);
        assert_eq!(boot.replay_failed, [2]);
        assert_eq!(boot.results[&5].rc, Some(1));
        assert_eq!(
            boot.results[&5].lines,
            ["[    2.1] a: Unknown symbol foo (err -2)"]
        );
        assert!(
            boot.results[&5]
                .insmod_message
                .as_deref()
                .unwrap()
                .contains("unknown symbol")
        );
        assert_eq!(boot.results[&6].lines, ["[    2.3] b: something"]);
        assert_eq!(boot.results[&7].rc, None);
        assert_eq!(boot.results[&7].lines, ["[    2.4] boom"]);
        assert_eq!(boot.mem.len(), 2);
        assert_eq!(boot.mem[0].stage, "start");
        assert_eq!(boot.mem[1].free_kb, Some(2708996));
        let feature = parse_set_boot("LUNAR-RESULT seq=1 file=lunar_info.ko rc=0\n");
        assert!(feature.results.is_empty());
    }

    #[test]
    fn successful_loads_and_blocks() {
        let loaded = classify(
            "a",
            &raw(
                Some(0),
                None,
                &["[ 1.0] a: loading out-of-tree module taints kernel."],
            ),
        );
        assert_eq!(loaded.conclusion, Conclusion::Loaded);
        assert_eq!(loaded.messages.len(), 1);
        let blocked = classify(
            "qti_battery_debug",
            &raw(
                Some(0),
                None,
                &[
                    "[   12.06][  T768] lunar: module qti_battery_debug is blocked by the kernel blocklist",
                ],
            ),
        );
        assert_eq!(blocked.conclusion, Conclusion::Blocked);
        let other = classify(
            "rdbg",
            &raw(
                Some(0),
                None,
                &["[ 1.0] lunar: module qti_battery_debug is blocked by the kernel blocklist"],
            ),
        );
        assert_eq!(other.conclusion, Conclusion::Loaded);
        let hyphen = classify(
            "f_fs_ipc_log",
            &raw(
                Some(0),
                None,
                &["[ 1.0] lunar: module f-fs-ipc-log is blocked by the kernel blocklist"],
            ),
        );
        assert_eq!(hyphen.conclusion, Conclusion::Blocked);
    }

    #[test]
    fn loader_rejections_are_classified() {
        let unknown = classify(
            "net0",
            &raw(
                Some(1),
                Some(
                    "insmod: can't insert '/lib/modules/x/net0.ko': unknown symbol in module, or unknown parameter",
                ),
                &[
                    "[ 2.0][ T1] net0: Unknown symbol net_utils_a (err -2)",
                    "[ 2.0][ T1] net0: Unknown symbol net_utils_b (err -2)",
                    "[ 2.0][ T1] net0: Unknown symbol net_utils_a (err -2)",
                    "[ 2.1][ T9] other: Unknown symbol zzz (err -2)",
                ],
            ),
        );
        assert_eq!(unknown.conclusion, Conclusion::Rejected);
        assert_eq!(unknown.reason.as_deref(), Some("unknown-symbol"));
        assert_eq!(unknown.symbols, ["net_utils_a", "net_utils_b"]);
        assert_eq!(unknown.errno.as_deref(), Some("ENOENT"));

        let crc = classify(
            "gh_msgq",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': Invalid argument"),
                &[
                    "[ 2.0] gh_msgq: disagrees about version of symbol kmalloc_caches",
                    "[ 2.0] gh_msgq: Unknown symbol kmalloc_caches (err -22)",
                    "[ 2.0] gh_msgq: Unknown symbol real_missing (err -2)",
                ],
            ),
        );
        assert_eq!(crc.reason.as_deref(), Some("crc-mismatch"));
        assert_eq!(crc.symbols, ["kmalloc_caches"]);
        let err22_only = classify(
            "m",
            &raw(
                Some(1),
                None,
                &["[ 2.0] m: Unknown symbol kmalloc_trace (err -22)"],
            ),
        );
        assert_eq!(err22_only.reason.as_deref(), Some("crc-mismatch"));

        let duplicate = classify(
            "dup",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': invalid module format"),
                &["[ 2.0] dup: exports duplicate symbol foo (owned by kernel)"],
            ),
        );
        assert_eq!(duplicate.reason.as_deref(), Some("duplicate-export"));
        assert_eq!(duplicate.symbols, ["foo"]);
        let magic = classify(
            "vm",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': invalid module format"),
                &["[ 2.0] vm: version magic '6.1.118 SMP' should be '6.1.138 SMP'"],
            ),
        );
        assert_eq!(magic.reason.as_deref(), Some("vermagic-mismatch"));
        let protected = classify(
            "pm",
            &raw(
                Some(1),
                None,
                &["[ 2.0] pm: Protected symbol: foo (err -13)"],
            ),
        );
        assert_eq!(protected.reason.as_deref(), Some("protected-export"));
        let signature = classify(
            "sg",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': Required key not available"),
                &["[ 2.0] Loading of unsigned module is rejected"],
            ),
        );
        assert_eq!(signature.reason.as_deref(), Some("signature"));
        let exists = classify(
            "ex",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': File exists"),
                &[],
            ),
        );
        assert_eq!(exists.reason.as_deref(), Some("already-loaded"));
        let format = classify(
            "bad",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': invalid module format"),
                &[],
            ),
        );
        assert_eq!(format.reason.as_deref(), Some("invalid-format"));
        let wrong = classify(
            "w",
            &raw(
                Some(1),
                Some("insmod: can't insert 'x.ko': module has wrong symbol version"),
                &[],
            ),
        );
        assert_eq!(wrong.reason.as_deref(), Some("crc-mismatch"));
    }

    #[test]
    fn init_failures_keep_their_errno() {
        for (text, errno) in [
            ("No such device", "ENODEV"),
            ("No such device or address", "ENXIO"),
            ("Unknown error 517", "EPROBE_DEFER"),
            ("Invalid argument", "EINVAL"),
            ("Cannot allocate memory", "ENOMEM"),
            ("Operation not permitted", "EPERM"),
            ("Input/output error", "EIO"),
            ("Device or resource busy", "EBUSY"),
        ] {
            let message = format!("insmod: can't insert '/lib/modules/p/m.ko': {text}");
            let outcome = classify(
                "m",
                &raw(Some(1), Some(&message), &["[ 1.0] m: probe failed"]),
            );
            assert_eq!(outcome.conclusion, Conclusion::InitFailed, "{text}");
            assert_eq!(outcome.reason.as_deref(), Some(errno), "{text}");
            assert_eq!(outcome.errno.as_deref(), Some(errno));
        }
        let unknown = classify("m", &raw(Some(3), None, &[]));
        assert_eq!(unknown.conclusion, Conclusion::InitFailed);
        assert_eq!(unknown.reason.as_deref(), Some("rc=3"));
        assert_eq!(parse_errno("something odd"), None);
        assert_eq!(
            parse_errno(
                "insmod: can't insert 'x.ko': unknown symbol in module, or unknown parameter"
            )
            .as_deref(),
            Some("ENOENT")
        );
    }

    #[test]
    fn hung_and_missing_results() {
        let hung = classify("m", &raw(Some(137), None, &[]));
        assert_eq!(hung.conclusion, Conclusion::Crashed);
        assert!(hung.reason.as_deref().unwrap().starts_with("hung"));
        let failed_137 = classify(
            "m",
            &raw(
                Some(137),
                Some("insmod: can't insert 'x': Operation not permitted"),
                &[],
            ),
        );
        assert_eq!(failed_137.conclusion, Conclusion::InitFailed);
        assert_eq!(
            classify("m", &raw(None, None, &[])).conclusion,
            Conclusion::NotRun
        );
    }

    #[test]
    fn crashes_are_blamed_on_the_module_in_the_trace() {
        let async_crash = "\
[   24.630467][ T1614] Unable to handle kernel paging request at virtual address ffffffd59ce211ec
[   24.639690][ T1614] Internal error: Oops: 0000000096000007 [#1] PREEMPT SMP
[   24.681124][ T1614] pc : kthread_get_cpu_pmu_events+0x1a0/0x31c [mi_cam]
[   24.682293][ T1614] lr : kthread_get_cpu_pmu_events+0xf8/0x31c [mi_cam]
";
        assert_eq!(blamed_module(async_crash).as_deref(), Some("mi_cam"));
        let in_kernel = "\
[    1.0] Internal error: Oops: 0 [#1]
[    1.1] pc : memcpy+0x10/0x20
[    1.2] lr : foo_probe+0x10/0x20 [foo-bar]
";
        assert_eq!(blamed_module(in_kernel).as_deref(), Some("foo_bar"));
        let trace_only = "\
[    1.0] Kernel panic - not syncing: x
[    1.1] pc : memcpy+0x10/0x20
[    1.2] Call trace:
[    1.3]  dump_backtrace+0x1/0x2
[    1.4]  bar_init+0x10/0x20 [bar]
";
        assert_eq!(blamed_module(trace_only).as_deref(), Some("bar"));
        assert_eq!(
            blamed_module(
                "[    1.0] Kernel panic - not syncing: x\n[    1.1] pc : memcpy+0x10/0x20\n"
            ),
            None
        );
        assert_eq!(blamed_module("no crash here [x]\n"), None);
        assert_eq!(panic_excerpt(async_crash, 2).len(), 2);
        assert!(panic_excerpt("fine\n", 3).is_empty());

        let entries: Vec<Planned> = ["a.ko", "mi_cam.ko", "b.ko"]
            .iter()
            .enumerate()
            .map(|(i, file)| Planned {
                seq: i as u32 + 1,
                partition: "vendor_dlkm".into(),
                file: file.to_string(),
                name: crate::device::modules::module_name(file),
                role: Role::Listed,
                skip_reason: None,
                static_status: ModuleStatus::Pass,
                static_issues: Vec::new(),
                kernel_blocked: false,
            })
            .collect();
        assert_eq!(culprit_of(&entries, 3, async_crash), 2);
        assert_eq!(culprit_of(&entries, 1, async_crash), 1);
        assert_eq!(culprit_of(&entries, 3, "Kernel panic - not syncing\n"), 3);
    }

    #[test]
    fn restart_continues_after_the_crash() {
        assert_eq!(restart_from(105, 105, false), 106);
        assert_eq!(restart_from(105, 105, true), 106);
        assert_eq!(restart_from(488, 489, false), 489);
        assert_eq!(restart_from(488, 489, true), 490);
    }

    #[test]
    fn replay_lists_grow_with_loaded_modules() {
        let mut slots: BTreeMap<u32, Slot> = BTreeMap::new();
        let loaded = |boot| Slot {
            outcome: Outcome::plain(Conclusion::Loaded, None),
            boot: Some(boot),
        };
        slots.insert(3, loaded(2));
        slots.insert(
            4,
            Slot {
                outcome: Outcome::plain(Conclusion::InitFailed, None),
                boot: Some(2),
            },
        );
        slots.insert(5, loaded(1));
        let events = SetBoot {
            begun: vec![3, 4, 5],
            ..SetBoot::default()
        };
        assert_eq!(replay_after(&[1, 2], &events, &slots, 2), [1, 2, 3]);
        assert_eq!(replay_after(&[1, 3], &events, &slots, 2), [1, 3]);
        assert_eq!(boot_timeout(120, 100), 320);
        assert_eq!(boot_timeout(120, 0), 120);
    }

    #[test]
    fn missing_providers_explain_rejections() {
        let mut down = BTreeMap::new();
        down.insert(
            "net_a".to_string(),
            "vendor_dlkm/net_helpers.ko".to_string(),
        );
        down.insert(
            "net_b".to_string(),
            "vendor_dlkm/net_mem_pool.ko".to_string(),
        );
        let mut outcome = Outcome {
            symbols: vec!["net_a".into(), "net_b".into()],
            ..Outcome::plain(Conclusion::Rejected, Some("unknown-symbol".into()))
        };
        assert!(mark_provider_unavailable(&mut outcome, &down));
        assert_eq!(outcome.reason.as_deref(), Some("provider-unavailable"));
        assert!(outcome.messages[0].contains("net_helpers.ko, vendor_dlkm/net_mem_pool.ko"));
        let mut partly = Outcome {
            symbols: vec!["net_a".into(), "other".into()],
            ..Outcome::plain(Conclusion::Rejected, Some("unknown-symbol".into()))
        };
        assert!(!mark_provider_unavailable(&mut partly, &down));
        assert_eq!(partly.reason.as_deref(), Some("unknown-symbol"));
        let mut crc = Outcome {
            symbols: vec!["net_a".into()],
            ..Outcome::plain(Conclusion::Rejected, Some("crc-mismatch".into()))
        };
        assert!(!mark_provider_unavailable(&mut crc, &down));
    }

    fn planned(status: ModuleStatus, issues: Vec<Issue>) -> Planned {
        Planned {
            seq: 1,
            partition: "vendor_dlkm".into(),
            file: "m.ko".into(),
            name: "m".into(),
            role: Role::Listed,
            skip_reason: None,
            static_status: status,
            static_issues: issues,
            kernel_blocked: false,
        }
    }

    fn outcome(conclusion: Conclusion, reason: Option<&str>) -> Outcome {
        Outcome::plain(conclusion, reason.map(str::to_string))
    }

    #[test]
    fn legacy_records_do_not_fail_a_successful_load_on_the_recorded_blocklist() {
        let mut entry = planned(ModuleStatus::Blocked, Vec::new());
        entry.kernel_blocked = true;
        let raw = raw(
            Some(0),
            None,
            &["lunar: module m is blocked by the kernel blocklist"],
        );
        let result = super::classify("m", &raw, &[]);
        assert_eq!(result.conclusion, Conclusion::Loaded);
        let (agreement, reason) = super::compare(&entry, &result, None);
        assert_eq!(agreement, Agreement::NotCompared);
        assert_eq!(reason.as_deref(), Some(LEGACY_CAPABILITIES));
        assert!(!blocklist_violation(&entry, &result, None));
        let check = enforcement_check(None, true, &[]);
        assert_eq!(check.status, CheckStatus::Skip);
        assert_eq!(check.note.as_deref(), Some(LEGACY_CAPABILITIES));
        assert_ne!(check.status, CheckStatus::Fail);
    }

    #[test]
    fn runtime_results_are_compared_with_the_static_check() {
        use Agreement::*;
        use Conclusion::*;
        let check = |p: &Planned, o: Outcome| compare(p, &o).0;
        let pass = planned(ModuleStatus::Pass, Vec::new());
        assert_eq!(check(&pass, outcome(Loaded, None)), Consistent);
        assert_eq!(
            check(&pass, outcome(InitFailed, Some("ENODEV"))),
            Consistent
        );
        assert_eq!(check(&pass, outcome(Blocked, None)), Consistent);
        assert_eq!(
            check(&pass, outcome(Rejected, Some("crc-mismatch"))),
            Inconsistent
        );
        for same in [Crashed, Skipped, NotRun] {
            assert_eq!(check(&pass, outcome(same, None)), NotCompared);
        }
        assert_eq!(
            check(&pass, outcome(Rejected, Some("provider-unavailable"))),
            NotCompared
        );
        let forced = planned(ModuleStatus::ForcedPass, vec![crc_issue()]);
        assert_eq!(check(&forced, outcome(Loaded, None)), Consistent);

        let blocked = planned(ModuleStatus::Blocked, Vec::new());
        assert_eq!(check(&blocked, outcome(Blocked, None)), Consistent);
        assert_eq!(check(&blocked, outcome(Loaded, None)), Inconsistent);

        let crc = planned(ModuleStatus::Fail, vec![crc_issue()]);
        assert_eq!(
            check(&crc, outcome(Rejected, Some("crc-mismatch"))),
            Consistent
        );
        assert_eq!(
            check(&crc, outcome(Rejected, Some("invalid-format"))),
            Consistent
        );
        assert_eq!(
            check(&crc, outcome(Rejected, Some("unknown-symbol"))),
            Inconsistent
        );
        assert_eq!(check(&crc, outcome(Loaded, None)), Inconsistent);
        assert_eq!(
            check(&crc, outcome(InitFailed, Some("ENODEV"))),
            Inconsistent
        );

        let missing = planned(ModuleStatus::Fail, vec![missing_issue()]);
        assert_eq!(
            check(&missing, outcome(Rejected, Some("unknown-symbol"))),
            Consistent
        );
        assert_eq!(
            check(&missing, outcome(Rejected, Some("crc-mismatch"))),
            Inconsistent
        );
        let mixed = planned(ModuleStatus::Fail, vec![missing_issue(), crc_issue()]);
        assert_eq!(
            check(&mixed, outcome(Rejected, Some("crc-mismatch"))),
            Consistent
        );
        assert_eq!(
            check(&mixed, outcome(Rejected, Some("unknown-symbol"))),
            Consistent
        );

        let (agreement, note) = compare(&crc, &outcome(Loaded, None));
        assert_eq!(agreement, Inconsistent);
        let note = note.unwrap();
        assert!(
            note.contains("static: fail crc-mismatch(kmalloc_caches)"),
            "{note}"
        );
        assert!(note.contains("runtime: loaded"), "{note}");
    }
}
