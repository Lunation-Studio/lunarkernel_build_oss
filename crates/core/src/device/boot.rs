// SPDX-License-Identifier: Apache-2.0
//! The boot environment of a device: its merged kernel command line, and
//! the `[boot]` requirements and `[stock] uses` of the selected features
//! checked against it and against the stock snapshot (the module set's
//! `meta.toml`).
//!
//! The command line merges, a later source replacing the value of a key
//! and the key keeping its first place: the snapshot's command line (the
//! vendor_boot and boot image headers), the `kernel.*` lines of its
//! bootconfig, the `cmdline` of the layers (soc, oem, os, device, stock,
//! profile), then the `params` the layers give the selected features as
//! `<object>.<param>=<value>`.

use serde::Serialize;
use toml::Value;

use crate::build::capability::Capability;
use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{IndexedFeature, VendorIndex};
use crate::build::manifest::manifest::{
    CmdlineRequirement, DtCompatible, Manifest, Param, ParamType, ParamTypeExt,
};
use crate::build::manifest::params;
use crate::build::problem::{Problem, codes};
use crate::config::device::{
    Delivery, Devices, Layer, ResolvedArg, ResolvedDevice, ResolvedFeature, ResolvedSetting,
    device_file, module_set_name, profile_layer, stock_file,
};
use crate::config::features::CmdlineValue;
use crate::config::{FeatureMode, Profile};
use crate::device::modules;
use crate::device::moduleset::{self, DtTree, ModuleSetMeta};
use crate::infra::home::Home;

/// One parameter of the merged command line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BootArg {
    pub key: String,
    pub value: CmdlineValue,
    /// Where the value comes from: `snapshot` (the image headers),
    /// `bootconfig`, a layer (`soc` … `profile`) or `params`.
    pub source: String,
    /// The board file of a layer, or the feature of a parameter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The line of the value in the board file, for `profile show
    /// --origin`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

impl BootArg {
    pub fn render(&self) -> String {
        self.value.render(&self.key)
    }
}

/// The whole command line, as the kernel reads it.
pub fn render(args: &[BootArg]) -> String {
    args.iter()
        .map(BootArg::render)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A selected feature, for the checks.
#[derive(Debug, Clone)]
pub struct BootFeature<'a> {
    pub id: String,
    pub mode: FeatureMode,
    /// `None` when its manifest.toml does not parse (the vendor check
    /// reports that).
    pub manifest: Option<&'a Manifest>,
    /// The build.toml objects, whose names prefix the parameters.
    pub objects: Vec<String>,
    /// The `params` the layers give it, merged.
    pub params: &'a [ResolvedSetting],
    /// The parameters its sources declare with `core_param`, which the
    /// kernel reads without a module prefix.
    pub core_params: Vec<String>,
}

/// The stock snapshot of the merged stock file.
#[derive(Debug, Clone, Copy)]
pub enum Snapshot<'a> {
    /// No stock file, or its module set is not installed: why.
    Missing(&'a str),
    Loaded {
        name: &'a str,
        meta: &'a ModuleSetMeta,
    },
}

/// What one merge of a device's layers is checked with.
#[derive(Debug, Clone)]
pub struct BootInput<'a> {
    /// The board file problems are reported for: the stock file, else the
    /// device file.
    pub file: String,
    /// `<oem>/<os>` of the stock file; `None` without one.
    pub stock_os: Option<String>,
    pub layer_cmdline: &'a [ResolvedArg],
    pub features: Vec<BootFeature<'a>>,
    pub snapshot: Snapshot<'a>,
    /// Whether the `[boot]` requirements and `[stock] uses` are
    /// checked; without, only the command line is merged and the `params`
    /// values checked.
    pub requirements: bool,
    /// Whether the branch has `delivery = "boot-only"`: the stock
    /// vendor_boot stays on the device.
    pub boot_only: bool,
}

/// The merged command line and what the checks found (`E-BOOT-CMDLINE`,
/// `E-BOOT-DT`, `E-BOOT-STOCK`, `E-STOCK-PROVIDER`, `E-PARAM` errors and
/// `N-UNCHECKED` notes).
#[derive(Debug, Clone, Default)]
pub struct BootReport {
    pub cmdline: Vec<BootArg>,
    /// What the layers and the features' `params` add to the stock command
    /// line: the parameters of `cmdline` that the stock snapshot does not
    /// give with the same value, in their merged order. A build writes them
    /// to `dist/<id>/cmdline.txt` ([`image_line`]).
    pub added: Vec<BootArg>,
    pub problems: Vec<Problem>,
}

/// The characters the key or value of a parameter of `cmdline.txt` cannot
/// hold. The kernel command line parser has no escape for a double quote
/// inside a value, and [`render`] itself puts double quotes around a value
/// with whitespace; the other characters are refused with it.
const IMAGE_FORBIDDEN: &[char] = &['\'', '"', '\\', '$', ';', '|', '&', '`'];

/// Why a parameter cannot go into `cmdline.txt`: a forbidden character
/// (`' " \ $ ; | &` and the backquote) or one that is not printable ASCII;
/// `None` when it can.
pub fn image_problem(arg: &BootArg) -> Option<String> {
    let value = match &arg.value {
        CmdlineValue::Flag => "",
        CmdlineValue::Text(text) => text.as_str(),
    };
    let bad = arg
        .key
        .chars()
        .chain(value.chars())
        .find(|c| IMAGE_FORBIDDEN.contains(c) || !(c.is_ascii_graphic() || *c == ' '))?;
    let what = if bad.is_ascii_graphic() {
        format!("{bad:?}")
    } else {
        format!("the character U+{:04X}", u32::from(bad))
    };
    Some(format!(
        "{} from {} cannot go into cmdline.txt: it has {what} (not allowed: ' \" \\ $ ; | & ` and characters that are not printable ASCII)",
        arg.render(),
        arg.file.as_deref().unwrap_or(&arg.source)
    ))
}

/// The one line of `dist/<id>/cmdline.txt`: the added parameters joined by
/// spaces, as the kernel reads them; `None` when nothing is added, and the
/// reasons when a parameter cannot go into it.
pub fn image_line(added: &[BootArg]) -> Result<Option<String>, Vec<String>> {
    let problems: Vec<String> = added.iter().filter_map(image_problem).collect();
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok((!added.is_empty()).then(|| render(added)))
}

pub fn check(input: &BootInput<'_>) -> BootReport {
    let mut report = BootReport::default();
    let boot = match input.snapshot {
        Snapshot::Loaded { meta, .. } => meta.boot.as_ref(),
        Snapshot::Missing(_) => None,
    };
    let mut args: Vec<BootArg> = Vec::new();
    // The stock values of each source on its own: a key of the snapshot
    // command line stays here when the bootconfig gives it too.
    let mut stock_cmdline: Vec<BootArg> = Vec::new();
    let mut stock_bootconfig: Vec<BootArg> = Vec::new();
    if let Some(boot) = boot {
        for (key, value) in boot.cmdline.as_deref().map(split).unwrap_or_default() {
            set(
                &mut stock_cmdline,
                key.clone(),
                value.clone(),
                "snapshot",
                None,
                None,
            );
            set(&mut args, key, value, "snapshot", None, None);
        }
        for line in boot.bootconfig.iter().flatten() {
            if let Some(arg) = line.trim().strip_prefix("kernel.")
                && let Some((key, value)) = split(arg).into_iter().next()
            {
                set(
                    &mut stock_bootconfig,
                    key.clone(),
                    value.clone(),
                    "bootconfig",
                    None,
                    None,
                );
                set(&mut args, key, value, "bootconfig", None, None);
            }
        }
    }
    // What the stock images give, before the layers and params, which the
    // build does not yet write into an image.
    let stock = args.clone();
    for arg in input.layer_cmdline {
        set(
            &mut args,
            arg.key.clone(),
            arg.value.clone(),
            arg.origin.layer.as_str(),
            Some(arg.origin.file.clone()),
            arg.line,
        );
    }
    for feature in &input.features {
        for (key, value, line) in feature_params(feature, &input.file, &mut report.problems) {
            set(
                &mut args,
                key,
                value,
                "params",
                Some(feature.id.clone()),
                line,
            );
        }
    }
    for feature in input.features.iter().filter(|_| input.requirements) {
        let Some(manifest) = feature.manifest else {
            continue;
        };
        check_cmdline(
            input,
            feature,
            manifest,
            &args,
            &stock,
            boot.is_some_and(|b| b.cmdline.is_some()),
            &mut report.problems,
        );
        check_dt(input, feature, manifest, &mut report.problems);
        check_stock(input, feature, manifest, &mut report.problems);
        check_providers(input, feature, manifest, &mut report.problems);
    }
    report.added = args
        .iter()
        .filter(|arg| !matches!(arg.source.as_str(), "snapshot" | "bootconfig"))
        .filter(|arg| {
            !stock
                .iter()
                .any(|s| s.key == arg.key && s.value == arg.value)
        })
        .cloned()
        .collect();
    for arg in &report.added {
        let replaced: Vec<&BootArg> = stock_cmdline
            .iter()
            .chain(&stock_bootconfig)
            .filter(|s| s.key == arg.key && s.value != arg.value)
            .collect();
        if input.boot_only && !replaced.is_empty() {
            report.problems.push(
                Problem::new(
                    codes::N_UNCHECKED,
                    None,
                    arg_file(arg, &input.file),
                    replaced_stock_message(arg, &replaced),
                )
                .at_line(arg.line),
            );
        }
        if let Some(message) = image_problem(arg) {
            report.problems.push(
                Problem::new(
                    codes::E_BOOT_CMDLINE,
                    None,
                    arg_file(arg, &input.file),
                    message,
                )
                .at_line(arg.line),
            );
        }
    }
    report.cmdline = args;
    report
}

/// The file a problem with an added parameter names: the layer file that
/// writes it, or `board_file` for a feature's `params`.
fn arg_file(arg: &BootArg, board_file: &str) -> String {
    arg.file
        .clone()
        .filter(|_| arg.source != "params")
        .unwrap_or_else(|| board_file.to_string())
}

/// The `N-UNCHECKED` note of a boot-only delivery for an added parameter
/// whose key the stock images already give another value (`stock`: from
/// the snapshot command line, from the bootconfig, or both). The stock
/// vendor_boot stays, and which value the kernel uses depends on how the
/// bootloader joins the headers and on the parameter.
fn replaced_stock_message(arg: &BootArg, stock: &[&BootArg]) -> String {
    let given: Vec<String> = stock
        .iter()
        .map(|s| {
            let place = if s.source == "bootconfig" {
                "bootconfig"
            } else {
                "command line"
            };
            format!("{} ({place})", s.render())
        })
        .collect();
    format!(
        "{} from {}: the stock images already set {}; with boot-only delivery the stock vendor_boot stays, and which value the kernel uses depends on how the bootloader joins the headers and on the parameter, so check it on the device",
        arg.render(),
        arg.file.as_deref().unwrap_or(&arg.source),
        given.join(" and ")
    )
}

fn set(
    args: &mut Vec<BootArg>,
    key: String,
    value: CmdlineValue,
    source: &str,
    file: Option<String>,
    line: Option<usize>,
) {
    let arg = BootArg {
        key,
        value,
        source: source.to_string(),
        file,
        line,
    };
    match args.iter_mut().find(|a| a.key == arg.key) {
        Some(existing) => *existing = arg,
        None => args.push(arg),
    }
}

/// The parameters of a command line: words split at whitespace outside
/// double quotes, each `key`, or `key=value` with the quotes of the value
/// removed.
pub fn split(text: &str) -> Vec<(String, CmdlineValue)> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                word.push(c);
            }
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
        .into_iter()
        .map(|word| match word.split_once('=') {
            Some((key, value)) => (
                key.to_string(),
                CmdlineValue::Text(value.trim_matches('"').to_string()),
            ),
            None => (word, CmdlineValue::Flag),
        })
        .collect()
}

/// The command line parameters of a feature's `params` values: each value
/// checked against its `[params]` entry (`E-PARAM` and left out when it
/// does not fit), and every `required` parameter given.
fn feature_params(
    feature: &BootFeature<'_>,
    board_file: &str,
    problems: &mut Vec<Problem>,
) -> Vec<(String, CmdlineValue, Option<usize>)> {
    let mut args = Vec::new();
    let declared = feature.manifest.map(|m| &m.params);
    for setting in feature.params {
        let file = setting.origin.file.clone();
        let warn = |problems: &mut Vec<Problem>, message: String| {
            problems.push(
                Problem::new(
                    codes::E_PARAM,
                    Some(&feature.id),
                    file.clone(),
                    format!("{}: params.{}: {message}", feature.id, setting.key),
                )
                .at_line(setting.line),
            );
        };
        let Some(param) = declared.and_then(|d| d.get(&setting.key)) else {
            let names: Vec<&str> = declared
                .map(|d| d.keys().map(String::as_str).collect())
                .unwrap_or_default();
            warn(
                problems,
                format!(
                    "the feature has no parameter {} (its [params]: {}); it is left out of the command line",
                    setting.key,
                    if names.is_empty() {
                        "none".to_string()
                    } else {
                        names.join(", ")
                    }
                ),
            );
            continue;
        };
        let param = param.get_ref();
        let Some(text) = param_text(param, &setting.value) else {
            let expected = match (param.kind, param.array) {
                (Some(ParamType::String), false) => {
                    "a string without '\"' or line breaks".to_string()
                }
                (Some(ParamType::Enum), false) => format!(
                    "one of {}",
                    param.values.as_deref().unwrap_or_default().join(", ")
                ),
                (Some(kind), false) => format!("a {}", kind.as_str()),
                (Some(kind), true) => format!("a list of {}", kind.as_str()),
                (None, _) => {
                    "a value of a parameter with a known type (run lunar check)".to_string()
                }
            };
            warn(
                problems,
                format!(
                    "{} is not {expected}; it is left out of the command line",
                    setting.value
                ),
            );
            continue;
        };
        if feature.core_params.contains(&setting.key) {
            args.push((setting.key.clone(), CmdlineValue::Text(text), setting.line));
            continue;
        }
        if feature.mode == FeatureMode::Builtin
            && let Some(name) = &param.builtin_name
        {
            args.push((name.clone(), CmdlineValue::Text(text), setting.line));
            continue;
        }
        let object = match (&param.object, feature.objects.as_slice()) {
            (Some(object), _) => object.clone(),
            (None, [only]) => only.clone(),
            (None, _) => {
                warn(
                    problems,
                    "the module of the parameter is unknown ([params] names no object); it is left out of the command line".to_string(),
                );
                continue;
            }
        };
        args.push((
            format!("{object}.{}", setting.key),
            CmdlineValue::Text(text),
            setting.line,
        ));
    }
    for (name, param) in declared.into_iter().flatten() {
        if param.get_ref().required && !feature.params.iter().any(|s| &s.key == name) {
            problems.push(Problem::new(
                codes::E_PARAM,
                Some(&feature.id),
                board_file,
                format!(
                    "{}: parameter {name} is required: give it a value in the feature's params",
                    feature.id
                ),
            ));
        }
    }
    args
}

/// A value as the command line writes it: bool as 1 or 0, an array joined
/// by commas.
fn param_text(param: &Param, value: &Value) -> Option<String> {
    let one = |value: &Value| -> Option<String> {
        if !crate::build::manifest::check::param_value_fits(param, value) {
            return None;
        }
        Some(match value {
            Value::Boolean(b) => if *b { "1" } else { "0" }.to_string(),
            Value::Integer(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => return None,
        })
    };
    match (param.array, value) {
        (true, Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(one)
            .collect::<Option<Vec<_>>>()
            .map(|v| v.join(",")),
        (true, _) => None,
        (false, value) => one(value),
    }
}

fn unchecked(feature: &str, file: &str, what: &str, why: &str) -> Problem {
    Problem::new(
        codes::N_UNCHECKED,
        Some(feature),
        file,
        format!("{feature}: [boot] {what} not checked: {why}"),
    )
}

fn snapshot_why(input: &BootInput<'_>, missing: &str) -> String {
    match input.snapshot {
        Snapshot::Missing(why) => why.to_string(),
        Snapshot::Loaded { name, .. } => format!("module set {name} has no {missing}"),
    }
}

fn check_cmdline(
    input: &BootInput<'_>,
    feature: &BootFeature<'_>,
    manifest: &Manifest,
    args: &[BootArg],
    stock: &[BootArg],
    stock_cmdline: bool,
    problems: &mut Vec<Problem>,
) {
    for (key, requirement) in &manifest.boot.cmdline {
        let requirement = requirement.get_ref();
        let wanted = describe(requirement);
        match args.iter().find(|a| &a.key == key) {
            Some(arg) => {
                let met = meets(requirement, &arg.value);
                let stock_met = stock
                    .iter()
                    .find(|a| &a.key == key)
                    .is_some_and(|a| meets(requirement, &a.value));
                if met && !stock_met {
                    // A layer's cmdline and the features' params go into
                    // cmdline.txt of a build, not into an image.
                    problems.push(Problem::new(
                        codes::N_UNCHECKED,
                        Some(&feature.id),
                        input.file.clone(),
                        format!(
                            "{}: [boot] cmdline {key}{wanted} is met only by {} from {}, which a build writes to dist/<id>/cmdline.txt and not into an image: put that line on the command line of the boot image header",
                            feature.id,
                            arg.render(),
                            arg.file.as_deref().unwrap_or(&arg.source),
                        ),
                    ));
                }
                if !met {
                    problems.push(Problem::new(
                        codes::E_BOOT_CMDLINE,
                        Some(&feature.id),
                        input.file.clone(),
                        format!(
                            "{} needs {key}{wanted} on the kernel command line, but {} gives {}",
                            feature.id,
                            arg.file.as_deref().unwrap_or(&arg.source),
                            arg.render()
                        ),
                    ));
                }
            }
            None if stock_cmdline => problems.push(Problem::new(
                codes::E_BOOT_CMDLINE,
                Some(&feature.id),
                input.file.clone(),
                format!(
                    "{} needs {key}{wanted} on the kernel command line, which neither the stock images nor a layer give; the bootloader may add it: when /proc/cmdline of the phone has it, write it in the cmdline of the stock file",
                    feature.id
                ),
            )),
            None => problems.push(unchecked(
                &feature.id,
                &input.file,
                &format!("cmdline {key}"),
                &format!(
                    "no layer gives it, and {}",
                    snapshot_why(input, "[boot] command line")
                ),
            )),
        }
    }
}

fn describe(requirement: &CmdlineRequirement) -> String {
    if let Some(min) = requirement.min {
        format!(" >= {min}")
    } else if let Some(max) = requirement.max {
        format!(" <= {max}")
    } else if let Some(text) = &requirement.equals {
        format!(" = {text}")
    } else {
        String::new()
    }
}

/// An integer value: decimal, or hexadecimal with `0x`.
fn number(value: &CmdlineValue) -> Option<i64> {
    let CmdlineValue::Text(text) = value else {
        return None;
    };
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn meets(requirement: &CmdlineRequirement, value: &CmdlineValue) -> bool {
    if let Some(min) = requirement.min {
        return number(value).is_some_and(|n| n >= min);
    }
    if let Some(max) = requirement.max {
        return number(value).is_some_and(|n| n <= max);
    }
    if let Some(text) = &requirement.equals {
        return matches!(value, CmdlineValue::Text(v) if v == text);
    }
    true
}

/// The device trees the bootloader may boot with: each vendor_boot tree
/// with each dtbo overlay (alone when dtbo has none), as a model and the
/// union of their compatible strings.
fn candidates(trees: &[DtTree]) -> Vec<(String, Vec<&str>)> {
    let base: Vec<&DtTree> = trees.iter().filter(|t| t.source == "vendor_boot").collect();
    let overlays: Vec<&DtTree> = trees.iter().filter(|t| t.source == "dtbo").collect();
    let name = |tree: &DtTree| {
        tree.model
            .clone()
            .unwrap_or_else(|| format!("{} {}", tree.source, tree.index))
    };
    let mut out = Vec::new();
    for tree in &base {
        if overlays.is_empty() {
            out.push((
                name(tree),
                tree.compatible.iter().map(String::as_str).collect(),
            ));
        }
        for overlay in &overlays {
            let mut compatible: Vec<&str> = tree
                .compatible
                .iter()
                .chain(&overlay.compatible)
                .map(String::as_str)
                .collect();
            compatible.sort_unstable();
            compatible.dedup();
            out.push((format!("{} + {}", name(tree), name(overlay)), compatible));
        }
    }
    out
}

fn dt_meets(dt: &DtCompatible, compatible: &[&str]) -> bool {
    let has = |s: &String| compatible.contains(&s.as_str());
    dt.all.iter().all(has)
        && (dt.any.is_empty() || dt.any.iter().any(has))
        && !dt.not.iter().any(has)
}

fn check_dt(
    input: &BootInput<'_>,
    feature: &BootFeature<'_>,
    manifest: &Manifest,
    problems: &mut Vec<Problem>,
) {
    let Some(dt) = &manifest.boot.dt_compatible else {
        return;
    };
    let dt = dt.get_ref();
    let meta = match input.snapshot {
        Snapshot::Loaded { meta, .. } => meta.dt.as_ref(),
        Snapshot::Missing(_) => None,
    };
    let Some(meta) = meta.filter(|m| !m.trees.is_empty()) else {
        problems.push(unchecked(
            &feature.id,
            &input.file,
            "dt_compatible",
            &snapshot_why(input, "[dt] trees"),
        ));
        return;
    };
    let candidates = candidates(&meta.trees);
    if candidates.is_empty() {
        problems.push(unchecked(
            &feature.id,
            &input.file,
            "dt_compatible",
            &snapshot_why(input, "vendor_boot device tree"),
        ));
        return;
    }
    let failing: Vec<&str> = candidates
        .iter()
        .filter(|(_, compatible)| !dt_meets(dt, compatible))
        .map(|(model, _)| model.as_str())
        .collect();
    if failing.is_empty() {
        return;
    }
    if !meta.sources.iter().any(|s| s == "dtbo") {
        problems.push(unchecked(
            &feature.id,
            &input.file,
            "dt_compatible",
            "the vendor_boot trees alone do not meet it and the dtbo overlays were not read",
        ));
        return;
    }
    problems.push(Problem::new(
        codes::E_BOOT_DT,
        Some(&feature.id),
        input.file.clone(),
        format!(
            "{} needs device tree compatible strings ({}) that {} of {} stock device trees do not have: {}",
            feature.id,
            requirement_text(dt),
            failing.len(),
            candidates.len(),
            failing.join("; ")
        ),
    ));
}

fn requirement_text(dt: &DtCompatible) -> String {
    let mut parts = Vec::new();
    if !dt.all.is_empty() {
        parts.push(format!("all of {}", dt.all.join(", ")));
    }
    if !dt.any.is_empty() {
        parts.push(format!("any of {}", dt.any.join(", ")));
    }
    if !dt.not.is_empty() {
        parts.push(format!("none of {}", dt.not.join(", ")));
    }
    parts.join("; ")
}

fn check_stock(
    input: &BootInput<'_>,
    feature: &BootFeature<'_>,
    manifest: &Manifest,
    problems: &mut Vec<Problem>,
) {
    let boot = &manifest.boot;
    if !boot.stock_branches.is_empty() {
        let kmi = match input.snapshot {
            Snapshot::Loaded { meta, .. } => meta.kmi.as_deref(),
            Snapshot::Missing(_) => None,
        };
        match kmi {
            None => problems.push(unchecked(
                &feature.id,
                &input.file,
                "stock_branches",
                &snapshot_why(input, "kmi"),
            )),
            Some(kmi) => {
                let branch = kmi.split(':').next().unwrap_or(kmi);
                if !boot.stock_branches.iter().any(|b| b == branch) {
                    problems.push(Problem::new(
                        codes::E_BOOT_STOCK,
                        Some(&feature.id),
                        input.file.clone(),
                        format!(
                            "{} fits a stock kernel on {}, but the stock kernel is on {branch}",
                            feature.id,
                            boot.stock_branches.join(", ")
                        ),
                    ));
                }
            }
        }
    }
    if !boot.stock_os.is_empty() {
        match &input.stock_os {
            None => problems.push(unchecked(
                &feature.id,
                &input.file,
                "stock_os",
                "no stock file is merged",
            )),
            Some(os) if !boot.stock_os.contains(os) => problems.push(Problem::new(
                codes::E_BOOT_STOCK,
                Some(&feature.id),
                input.file.clone(),
                format!(
                    "{} fits the stock OS {}, but the stock file is on {os}",
                    feature.id,
                    boot.stock_os.join(", ")
                ),
            )),
            Some(_) => {}
        }
    }
}

fn check_providers(
    input: &BootInput<'_>,
    feature: &BootFeature<'_>,
    manifest: &Manifest,
    problems: &mut Vec<Problem>,
) {
    let providers = &manifest.stock.uses;
    if providers.is_empty() {
        return;
    }
    let Snapshot::Loaded { name, meta } = input.snapshot else {
        problems.push(Problem::new(
            codes::N_UNCHECKED,
            Some(&feature.id),
            &input.file,
            format!(
                "{}: [stock] uses not checked: {}",
                feature.id,
                snapshot_why(input, "partitions")
            ),
        ));
        return;
    };
    for provider in providers {
        let wanted = modules::module_name(provider);
        let found = meta.partitions.values().any(|partition| {
            partition
                .module_sha256
                .keys()
                .any(|file| file.ends_with(".ko") && modules::module_name(file) == wanted)
        });
        if !found {
            problems.push(Problem::new(
                codes::E_STOCK_PROVIDER,
                Some(&feature.id),
                input.file.clone(),
                format!(
                    "{} uses the exports of stock module {provider}, which module set {name} does not have",
                    feature.id
                ),
            ));
        }
    }
}

/// The stock snapshot of one merge of a device's layers, loaded from
/// `LUNAR_HOME`.
#[derive(Debug, Clone)]
pub struct StockSnapshot {
    /// The board file problems are reported for: the stock file, else the
    /// device file.
    pub file: String,
    /// The module set of the stock file; `None` without one.
    pub name: Option<String>,
    /// Its `meta.toml`, or why there is none.
    pub meta: Result<ModuleSetMeta, String>,
}

impl StockSnapshot {
    pub fn load(home: &Home, resolved: &ResolvedDevice) -> Self {
        let stock = resolved.stock.as_deref();
        let file = match stock {
            Some(stock) => stock_file(&resolved.device, stock),
            None => device_file(&resolved.device),
        };
        let name = stock.map(|stock| module_set_name(&resolved.device, stock));
        let meta = match &name {
            Some(name) => moduleset::load(home, name).map_err(|_| {
                format!(
                    "module set {name} is not installed (modules/{name}/meta.toml of LUNAR_HOME)"
                )
            }),
            None => Err("no stock file is merged".to_string()),
        };
        StockSnapshot { file, name, meta }
    }

    pub fn snapshot(&self) -> Snapshot<'_> {
        match (&self.name, &self.meta) {
            (Some(name), Ok(meta)) => Snapshot::Loaded { name, meta },
            (_, Err(why)) => Snapshot::Missing(why),
            (None, Ok(_)) => Snapshot::Missing("no stock file is merged"),
        }
    }

    /// The KMI branch of the stock kernel (`meta.toml` `kmi` up to the
    /// first `:`); `None` without a snapshot or without `kmi`.
    pub fn kmi_branch(&self) -> Option<&str> {
        let kmi = self.meta.as_ref().ok()?.kmi.as_deref()?;
        Some(kmi.split(':').next().unwrap_or(kmi))
    }
}

/// The manifest and build.toml objects of a selected feature, read from
/// the vendor index.
struct Selected<'a> {
    id: String,
    mode: FeatureMode,
    manifest: Option<Manifest>,
    objects: Vec<String>,
    params: &'a [ResolvedSetting],
    core_params: Vec<String>,
}

/// Checks the boot environment of one merge of a device's layers: the
/// snapshot of its stock file is read from `home`, the selected features'
/// manifests from `index` (by ID; a name the index does not know is
/// skipped, the merge reports it).
pub fn check_merge(
    devices: &Devices,
    home: &Home,
    index: &VendorIndex,
    resolved: &ResolvedDevice,
) -> anyhow::Result<BootReport> {
    let device = devices.devices.get(&resolved.device);
    let stock = resolved.stock.as_deref();
    let stock_os = stock.zip(device).and_then(|(stock, device)| {
        let os = device.stock.get(stock)?.os.as_deref()?;
        Some(format!("{}/{os}", device.oem))
    });
    let loaded = StockSnapshot::load(home, resolved);
    let snapshot = loaded.snapshot();
    let file = loaded.file.clone();
    let selected = select(
        index,
        resolved
            .features
            .iter()
            .map(|f| (f.name.as_str(), f.mode, f.params.as_slice())),
    )?;
    let mut report = check(&BootInput {
        file,
        stock_os,
        layer_cmdline: &resolved.layer_cmdline,
        features: selected.iter().map(Selected::feature).collect(),
        snapshot,
        requirements: true,
        boot_only: resolved.delivery == Delivery::BootOnly,
    });
    report
        .problems
        .extend(check_hw_layers(index, &resolved.features));
    Ok(report)
}

/// `E-HW-LAYER`: a driver under the `hw/` directory of its vendor
/// ([`VendorIndex::hw_dir`]) belongs to the hardware, so the device or SoC
/// layer that has it enables it, not an OEM, OEM OS version or profile layer
/// of the same merge. Only a feature under such a `hw/` is a driver here. A profile without `device` is not a merge and is not
/// checked (`check_profile`).
pub fn check_hw_layers(index: &VendorIndex, features: &[ResolvedFeature]) -> Vec<Problem> {
    let mut problems = Vec::new();
    for feature in features {
        if !matches!(
            feature.origin.layer,
            Layer::Oem | Layer::Os | Layer::Profile
        ) {
            continue;
        }
        let ids: Vec<String> = index
            .resolve(std::slice::from_ref(&feature.name))
            .map(|r| r.names.into_iter().flat_map(|n| n.ids).collect())
            .unwrap_or_default();
        for id in ids {
            let Some(dir) = index.hw_dir(&id) else {
                continue;
            };
            problems.push(
                Problem::new(
                    codes::E_HW_LAYER,
                    Some(&id),
                    feature.origin.file.clone(),
                    format!(
                        "{id} is a hardware driver under {dir}/, enabled by the {} layer; enable it in the device or SoC layer of the hardware it drives",
                        feature.origin.layer
                    ),
                )
                .at_line(feature.line),
            );
        }
    }
    problems
}

/// The command line of a profile without `device`: its `cmdline`, then the
/// `params` of its features, checked against their `[params]`. Without a
/// device there is no stock snapshot and no `[boot]` requirement is
/// checked, except whether a feature that needs the task vendor area has
/// it (`E-BOOT-TASK-AREA`, [`check_task_area`]). Nor is the layer of a
/// `hw/` driver (`E-HW-LAYER`): the profile is the only layer, with no
/// device or SoC layer to move the driver to.
pub fn check_profile(profile: &Profile, index: &VendorIndex) -> anyhow::Result<BootReport> {
    let (cmdline, features) = profile_layer(profile);
    let selected = select(
        index,
        features
            .iter()
            .filter(|f| !f.params.is_empty())
            .map(|f| (f.name.as_str(), f.mode, f.params.as_slice())),
    )?;
    let file = profile.file();
    let mut report = check(&BootInput {
        file: file.clone(),
        stock_os: None,
        layer_cmdline: &cmdline,
        features: selected.iter().map(Selected::feature).collect(),
        snapshot: Snapshot::Missing("the profile has no device"),
        requirements: false,
        boot_only: false,
    });
    let found = check_task_area(index, &features, &report.cmdline);
    report.problems.extend(found);
    Ok(report)
}

/// The command line parameter that sizes the task vendor area after
/// `task_struct`. GKI allocates the area only when the boot loader passes it.
const TASK_STRUCT_SIZE: &str = "android_arch_task_struct_size";

/// `E-BOOT-TASK-AREA`: a feature of a profile without `device` that writes a
/// `[boot] cmdline` requirement on [`TASK_STRUCT_SIZE`]. Without a device no
/// boot loader command line is known (a QEMU boot passes none), so only the
/// provider of [`Capability::TaskVendorArea`], which reserves the whole area
/// without [`TASK_STRUCT_SIZE`], or the profile's own `cmdline` provides the
/// area; without either, code that uses the area reads and writes the next
/// slab object. Only a unique provider selected built in counts: with
/// several (an index error), selecting one of them does not silence the
/// warning, and in module form it reserves nothing at boot.
fn check_task_area(
    index: &VendorIndex,
    features: &[ResolvedFeature],
    cmdline: &[BootArg],
) -> Vec<Problem> {
    let ids = |name: &str| -> Vec<String> {
        index
            .resolve(&[name.to_string()])
            .map(|r| r.names.into_iter().flat_map(|n| n.ids).collect())
            .unwrap_or_default()
    };
    let selected: Vec<(&ResolvedFeature, String)> = features
        .iter()
        .flat_map(|feature| ids(&feature.name).into_iter().map(move |id| (feature, id)))
        .collect();
    let provider = match index
        .providers
        .get(&Capability::TaskVendorArea)
        .map(Vec::as_slice)
    {
        Some([id]) => Some(id.as_str()),
        _ => None,
    };
    if let Some(provider) = provider
        && selected.iter().any(|(feature, id)| {
            id == provider && feature.mode == crate::config::FeatureMode::Builtin
        })
    {
        return Vec::new();
    }
    let select = match provider {
        Some(id) => format!("select {id}, which reserves"),
        None => format!(
            "select a feature that provides {}, which reserves",
            Capability::TaskVendorArea.as_str()
        ),
    };
    let given = cmdline.iter().find(|arg| arg.key == TASK_STRUCT_SIZE);
    let mut problems = Vec::new();
    for (feature, id) in selected {
        let Some(manifest) = index
            .features
            .get(&id)
            .and_then(|indexed| indexed.texts.get(MANIFEST_FILE))
            .and_then(|text| Manifest::parse(text).ok())
        else {
            continue;
        };
        let Some(requirement) = manifest.boot.cmdline.get(TASK_STRUCT_SIZE) else {
            continue;
        };
        let requirement = requirement.get_ref();
        let wanted = describe(requirement);
        let message = match given {
            Some(arg) if meets(requirement, &arg.value) => continue,
            Some(arg) => format!(
                "{id} needs {TASK_STRUCT_SIZE}{wanted} for the task vendor area, but {} gives {}; {select} the whole area, or raise the value",
                arg.file.as_deref().unwrap_or(&arg.source),
                arg.render()
            ),
            None => format!(
                "{id} needs {TASK_STRUCT_SIZE}{wanted} for the task vendor area, and a profile without a device has no boot loader command line to give it; {select} the area without it, or give it in cmdline"
            ),
        };
        problems.push(
            // The file of the profile (in an `extends` chain) that lists it.
            Problem::new(
                codes::E_BOOT_TASK_AREA,
                Some(&id),
                &feature.origin.file,
                message,
            )
            .at_line(feature.line),
        );
    }
    problems
}

impl<'a> Selected<'a> {
    fn feature(&self) -> BootFeature<'_> {
        BootFeature {
            id: self.id.clone(),
            mode: self.mode,
            manifest: self.manifest.as_ref(),
            objects: self.objects.clone(),
            params: self.params,
            core_params: self.core_params.clone(),
        }
    }
}

/// The selected features by name (an alias or group expands to its IDs),
/// with their manifests and build.toml objects from `index`.
fn select<'a>(
    index: &VendorIndex,
    features: impl Iterator<Item = (&'a str, FeatureMode, &'a [ResolvedSetting])>,
) -> anyhow::Result<Vec<Selected<'a>>> {
    let mut selected = Vec::new();
    for (name, mode, params) in features {
        let ids = index
            .resolve(&[name.to_string()])
            .map(|r| r.names.into_iter().flat_map(|n| n.ids).collect())
            .unwrap_or_else(|_| Vec::new());
        for id in ids {
            let Some(indexed) = index.features.get(&id) else {
                continue;
            };
            let parsed = crate::build::manifest::parse_indexed(index, indexed)?;
            let manifest = parsed.manifest;
            let objects = parsed
                .build
                .map(|build| {
                    build
                        .object
                        .into_iter()
                        .map(|o| o.into_inner().name)
                        .collect()
                })
                .unwrap_or_default();
            let core_params = match &manifest {
                Some(m) if !m.params.is_empty() => core_params(index, indexed),
                _ => Vec::new(),
            };
            selected.push(Selected {
                id,
                mode,
                manifest,
                objects,
                params,
                core_params,
            });
        }
    }
    Ok(selected)
}

/// The parameters the C sources of a feature declare with `core_param`;
/// none when the sources cannot be read.
fn core_params(index: &VendorIndex, feature: &IndexedFeature) -> Vec<String> {
    let paths: Vec<String> = feature
        .paths
        .iter()
        .filter(|p| !p.starts_with("patches/"))
        .filter(|p| [".c", ".h", ".inc"].iter().any(|e| p.ends_with(e)))
        .map(|p| feature.file(p))
        .collect();
    let files = index.read_files_if_present(&paths).unwrap_or_default();
    core_param_names(files.values())
}

fn core_param_names<'a>(texts: impl Iterator<Item = &'a Vec<u8>>) -> Vec<String> {
    let mut names: Vec<String> = texts
        .flat_map(|text| params::c_declarations(&String::from_utf8_lossy(text)))
        .filter(|d| d.by == "core_param")
        .map(|d| d.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::device::{Layer, Origin};

    fn manifest(extra: &str) -> Manifest {
        Manifest::parse(&format!(
            "name = \"f\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n{extra}"
        ))
        .unwrap()
    }

    fn meta(extra: &str) -> ModuleSetMeta {
        ModuleSetMeta::from_toml(&format!(
            "name = \"d-1.0\"\nflavor = \"gki\"\nextracted_at = \"x\"\ntool_version = \"0\"\nkmi = \"android16-6.12:6\"\nsources = []\n{extra}\n[partitions]\nvendor_boot = {{ modules = 1, load_lines = 1, module_sha256 = {{ \"hw-id.ko\" = \"0\" }}, list_sha256 = {{}} }}\n"
        ))
        .unwrap()
    }

    /// The note for the SoC layer's a=2 over the snapshot's a=1.
    const NOTE_A: &str = "N-UNCHECKED a=2 from boards/soc.toml: the stock images already set a=1 (command line); with boot-only delivery the stock vendor_boot stays, and which value the kernel uses depends on how the bootloader joins the headers and on the parameter, so check it on the device";

    const BOOT: &str = "[boot]\ncmdline = \"a=1 b c=\\\"x y\\\" bootconfig\"\nbootconfig = [\"androidboot.hardware=qcom\", \"kernel.d=4\"]\n";

    fn arg(layer: Layer, key: &str, value: &str) -> ResolvedArg {
        ResolvedArg {
            key: key.to_string(),
            value: CmdlineValue::Text(value.to_string()),
            origin: Origin {
                layer,
                file: format!("boards/{}.toml", layer.as_str()),
            },
            line: None,
            overrides: Vec::new(),
        }
    }

    fn setting(key: &str, value: Value) -> ResolvedSetting {
        ResolvedSetting {
            key: key.to_string(),
            value,
            origin: Origin {
                layer: Layer::Device,
                file: "boards/device/d/device.toml".to_string(),
            },
            line: Some(7),
            overrides: Vec::new(),
        }
    }

    /// A boot-only merge.
    fn run(
        manifest: &Manifest,
        params: &[ResolvedSetting],
        layers: &[ResolvedArg],
        snapshot: Snapshot<'_>,
    ) -> BootReport {
        run_delivery(manifest, params, layers, snapshot, true)
    }

    fn run_delivery(
        manifest: &Manifest,
        params: &[ResolvedSetting],
        layers: &[ResolvedArg],
        snapshot: Snapshot<'_>,
        boot_only: bool,
    ) -> BootReport {
        check(&BootInput {
            file: "boards/device/d/stock/1.0.toml".to_string(),
            stock_os: Some("o/os1".to_string()),
            layer_cmdline: layers,
            features: vec![BootFeature {
                mode: FeatureMode::Builtin,
                id: "f".to_string(),
                manifest: Some(manifest),
                objects: vec!["fmod".to_string()],
                params,
                core_params: vec!["early".to_string()],
            }],
            snapshot,
            requirements: true,
            boot_only,
        })
    }

    fn codes_of(report: &BootReport) -> Vec<String> {
        report
            .problems
            .iter()
            .map(|p| format!("{} {}", p.code, p.message))
            .collect()
    }

    #[test]
    fn the_command_line_merges_snapshot_bootconfig_layers_and_params() {
        let manifest = manifest(
            "[params]\nlevel = { type = \"uint\", perm = 0, description = \"l\" }\non = { type = \"bool\", perm = 0, description = \"o\" }\nlist = { type = \"int\", array = true, perm = 0, description = \"l\" }\nname = { type = \"string\", perm = 0, description = \"n\" }\nearly = { type = \"uint\", perm = 0, description = \"e\" }\n",
        );
        let meta = meta(BOOT);
        let report = run(
            &manifest,
            &[
                setting("level", Value::Integer(3)),
                setting("on", Value::Boolean(true)),
                setting(
                    "list",
                    Value::Array(vec![Value::Integer(1), Value::Integer(-2)]),
                ),
                setting("name", Value::String("two words".to_string())),
                setting("early", Value::Integer(1)),
            ],
            &[arg(Layer::Soc, "a", "2"), arg(Layer::Stock, "e", "5")],
            Snapshot::Loaded {
                name: "d-1.0",
                meta: &meta,
            },
        );
        // a=2 replaces a value of the stock command line.
        assert_eq!(codes_of(&report), [NOTE_A]);
        assert_eq!(report.problems[0].file, "boards/soc.toml");
        assert_eq!(
            render(&report.cmdline),
            "a=2 b c=\"x y\" bootconfig d=4 e=5 fmod.level=3 fmod.on=1 fmod.list=1,-2 fmod.name=\"two words\" early=1"
        );
        let sources: Vec<&str> = report.cmdline.iter().map(|a| a.source.as_str()).collect();
        assert_eq!(
            sources,
            [
                "soc",
                "snapshot",
                "snapshot",
                "snapshot",
                "bootconfig",
                "stock",
                "params",
                "params",
                "params",
                "params",
                "params"
            ]
        );
        // What cmdline.txt holds: a=2 replaces the snapshot's a=1, e=5 and
        // the params are new; b, c and d stay as the stock images give them.
        assert_eq!(
            image_line(&report.added).unwrap().as_deref(),
            Some("a=2 e=5 fmod.level=3 fmod.on=1 fmod.list=1,-2 fmod.name=\"two words\" early=1")
        );
    }

    #[test]
    fn a_replaced_stock_value_is_noted_from_each_source_with_boot_only_delivery() {
        let manifest = manifest("");
        let both = meta("[boot]\ncmdline = \"a=1\"\nbootconfig = [\"kernel.a=3\"]\n");
        let report = run(
            &manifest,
            &[],
            &[arg(Layer::Soc, "a", "2")],
            Snapshot::Loaded {
                name: "d-1.0",
                meta: &both,
            },
        );
        // The bootconfig value replaces the command line's in the merge, and
        // the note still names both.
        assert_eq!(
            codes_of(&report),
            [
                "N-UNCHECKED a=2 from boards/soc.toml: the stock images already set a=1 (command line) and a=3 (bootconfig); with boot-only delivery the stock vendor_boot stays, and which value the kernel uses depends on how the bootloader joins the headers and on the parameter, so check it on the device"
            ]
        );
        let meta = meta(BOOT);
        let loaded = Snapshot::Loaded {
            name: "d-1.0",
            meta: &meta,
        };
        let report = run(&manifest, &[], &[arg(Layer::Stock, "d", "5")], loaded);
        assert_eq!(
            codes_of(&report),
            [
                "N-UNCHECKED d=5 from boards/stock.toml: the stock images already set d=4 (bootconfig); with boot-only delivery the stock vendor_boot stays, and which value the kernel uses depends on how the bootloader joins the headers and on the parameter, so check it on the device"
            ]
        );
        // A full delivery replaces vendor_boot too: no note.
        let report = run_delivery(
            &manifest,
            &[],
            &[arg(Layer::Soc, "a", "2"), arg(Layer::Stock, "d", "5")],
            loaded,
            false,
        );
        assert_eq!(codes_of(&report), Vec::<String>::new());
        assert_eq!(
            image_line(&report.added).unwrap().as_deref(),
            Some("a=2 d=5")
        );
    }

    #[test]
    fn cmdline_txt_holds_what_the_layers_change_without_shell_characters() {
        let manifest = manifest("");
        let meta = meta(BOOT);
        let loaded = Snapshot::Loaded {
            name: "d-1.0",
            meta: &meta,
        };
        // A layer value the stock images already give adds nothing.
        let same = run(
            &manifest,
            &[],
            &[arg(Layer::Soc, "a", "1"), arg(Layer::Stock, "d", "4")],
            loaded,
        );
        assert!(same.added.is_empty());
        assert_eq!(image_line(&same.added), Ok(None));
        let flag = run(
            &manifest,
            &[],
            &[ResolvedArg {
                value: CmdlineValue::Flag,
                ..arg(Layer::Device, "quiet", "")
            }],
            loaded,
        );
        assert_eq!(image_line(&flag.added), Ok(Some("quiet".to_string())));
        for bad in ["'", "\"", "\\", "$", ";", "|", "&", "`", "\t", "\u{e9}"] {
            let value = format!("x{bad}y");
            let report = run(
                &manifest,
                &[],
                &[arg(Layer::Stock, "size", &value)],
                Snapshot::Missing("no stock file is merged"),
            );
            let problems = image_line(&report.added).unwrap_err();
            assert_eq!(problems.len(), 1, "{bad:?}");
            assert!(
                problems[0].starts_with("size=")
                    && problems[0].contains("cannot go into cmdline.txt"),
                "{bad:?}: {problems:?}"
            );
            assert_eq!(report.problems.len(), 1, "{bad:?}");
            assert_eq!(report.problems[0].code, codes::E_BOOT_CMDLINE);
            assert_eq!(report.problems[0].file, "boards/stock.toml");
        }
        let report = run(
            &manifest,
            &[],
            &[arg(Layer::Stock, "size", "x;y")],
            Snapshot::Missing("no stock file is merged"),
        );
        assert_eq!(
            image_line(&report.added).unwrap_err(),
            [
                "size=x;y from boards/stock.toml cannot go into cmdline.txt: it has ';' (not allowed: ' \" \\ $ ; | & ` and characters that are not printable ASCII)"
            ]
        );
    }

    fn feature_tree(name: &str, ids: &[&str]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-boot-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for id in ids {
            let feature = dir.join(id);
            std::fs::create_dir_all(&feature).unwrap();
            std::fs::write(
                feature.join("manifest.toml"),
                "name = \"D\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n",
            )
            .unwrap();
            std::fs::write(feature.join("config.toml"), "").unwrap();
        }
        dir
    }

    fn listed(name: &str, layer: Layer) -> ResolvedFeature {
        ResolvedFeature {
            name: name.to_string(),
            alias: None,
            mode: crate::config::FeatureMode::Builtin,
            origin: Origin {
                layer,
                file: format!("boards/{}.toml", layer.as_str()),
            },
            line: Some(3),
            mode_origin: None,
            config: Vec::new(),
            params: Vec::new(),
        }
    }

    #[test]
    fn a_hw_driver_enabled_outside_the_device_and_soc_layers_is_reported() {
        let dir = feature_tree(
            "hw",
            &[
                "brands/acme/hw/gpio",
                "oems/o/hw/gpio",
                "hw/tof",
                "kernel/plain",
            ],
        );
        let mut index = VendorIndex::from_dir(&dir).unwrap();
        index.vendors =
            crate::build::index::test_vendors(&[("lunar-acme", "brands/acme", &["lunar"])]);
        let features = [
            listed("brands/acme/hw/gpio", Layer::Device),
            listed("hw/tof", Layer::Soc),
            listed("kernel/plain", Layer::Profile),
            listed("brands/acme/hw/gpio", Layer::Oem),
            // Not below the namespace of a member: not a hw/ directory.
            listed("oems/o/hw/gpio", Layer::Oem),
            listed("hw/tof", Layer::Os),
            listed("hw/tof", Layer::Profile),
        ];
        let found: Vec<String> = check_hw_layers(&index, &features)
            .iter()
            .map(ToString::to_string)
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            found,
            [
                "E-HW-LAYER error boards/oem.toml:3 brands/acme/hw/gpio is a hardware driver under brands/acme/hw/, enabled by the oem layer; enable it in the device or SoC layer of the hardware it drives",
                "E-HW-LAYER error boards/os.toml:3 hw/tof is a hardware driver under hw/, enabled by the os layer; enable it in the device or SoC layer of the hardware it drives",
                "E-HW-LAYER error boards/profile.toml:3 hw/tof is a hardware driver under hw/, enabled by the profile layer; enable it in the device or SoC layer of the hardware it drives",
            ]
        );
    }

    #[test]
    fn only_a_unique_task_vendor_area_provider_silences_the_warning() {
        let dir = feature_tree("task-area", &["sched/user", "a/area", "b/area"]);
        std::fs::write(
            dir.join("sched/user/manifest.toml"),
            "name = \"D\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[boot]\ncmdline = { android_arch_task_struct_size = { min = 720 } }\n",
        )
        .unwrap();
        let mut index = VendorIndex::from_dir(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let features = [
            listed("sched/user", Layer::Profile),
            listed("a/area", Layer::Profile),
        ];
        let found = |index: &VendorIndex| -> Vec<String> {
            check_task_area(index, &features, &[])
                .iter()
                .map(|p| p.message.clone())
                .collect()
        };
        let providers = |ids: &[&str]| {
            std::collections::BTreeMap::from([(
                Capability::TaskVendorArea,
                ids.iter().map(ToString::to_string).collect(),
            )])
        };
        index.providers = providers(&["a/area"]);
        assert_eq!(found(&index), Vec::<String>::new());
        // In module form the provider reserves nothing at boot.
        let mut module = features.clone();
        module[1].mode = crate::config::FeatureMode::Module;
        let in_module = check_task_area(&index, &module, &[]);
        assert!(
            matches!(&in_module[..], [one] if one.message.contains("; select a/area, which reserves the area")),
            "{in_module:?}"
        );
        index.providers = providers(&["b/area"]);
        let other = found(&index);
        assert!(
            matches!(&other[..], [one] if one.contains("; select b/area, which reserves the area")),
            "{other:?}"
        );
        index.providers = providers(&["a/area", "b/area"]);
        let duplicate = found(&index);
        assert!(
            matches!(&duplicate[..], [one] if one.contains("; select a feature that provides task_vendor_area, which reserves")),
            "{duplicate:?}"
        );
    }

    #[test]
    fn outside_a_hw_directory_no_layer_is_reported() {
        let dir = feature_tree("no-hw", &["oems/o/drivers/gpio", "kernel/plain"]);
        let index = VendorIndex::from_dir(&dir).unwrap();
        let features = [
            listed("oems/o/drivers/gpio", Layer::Oem),
            listed("kernel/plain", Layer::Profile),
        ];
        let found = check_hw_layers(&index, &features);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_selected_feature_reads_its_parameter_names_from_its_sources() {
        let dir = std::env::temp_dir().join(format!("lunar-boot-select-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::kmi::scan::tests::runtime_vendor(&dir);
        let feature = dir.join("core/early");
        std::fs::create_dir_all(&feature).unwrap();
        let files = [
            (
                "manifest.toml",
                "name = \"Early\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[params]\nlimit = { type = \"int\", perm = 0o400 }\n",
            ),
            ("config.toml", ""),
            (
                "build.toml",
                "object = [\n  { name = \"emod\", sources = [\"early.c\", \"main.rs\"], when = \"enable\" },\n]\n",
            ),
            (
                "early.c",
                "core_param(early, early_value, uint, 0);\nMODULE_PARM_DESC(early, \"Set the early value.\");\nmodule_param(level, uint, 0);\nMODULE_PARM_DESC(level, \"Set the level.\");\n",
            ),
            (
                "main.rs",
                "lunar::params! { LIMIT: i32 { prefix: custom, perm: root_read, description: \"Set the limit.\" }, }\n",
            ),
        ];
        for (name, text) in files {
            std::fs::write(feature.join(name), text).unwrap();
        }
        let mut index = VendorIndex::from_dir(&dir).unwrap();
        crate::kmi::scan::tests::attach_toy(&dir, &mut index);
        let params = [
            setting("early", Value::Integer(1)),
            setting("level", Value::Integer(2)),
            setting("limit", Value::Integer(3)),
        ];
        let mut selected = select(
            &index,
            [("core/early", FeatureMode::Builtin, &params[..])].into_iter(),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].core_params, ["early"]);
        let report = check(&BootInput {
            file: "profiles/p.toml".to_string(),
            stock_os: None,
            layer_cmdline: &[],
            features: selected.iter().map(Selected::feature).collect(),
            snapshot: Snapshot::Missing("none"),
            requirements: false,
            boot_only: false,
        });
        assert_eq!(codes_of(&report), Vec::<String>::new());
        assert_eq!(
            render(&report.cmdline),
            "early=1 emod.level=2 custom.limit=3"
        );
        selected[0].mode = FeatureMode::Module;
        let args = feature_params(&selected[0].feature(), "profiles/p.toml", &mut Vec::new());
        assert_eq!(args[2].0, "emod.limit");
    }

    #[test]
    fn core_param_names_come_from_the_c_sources() {
        let texts = [
            b"core_param(early, early_value, uint, 0);\nmodule_param(level, int, 0);\n".to_vec(),
            b"core_param(early, other, uint, 0);\n".to_vec(),
        ];
        assert_eq!(core_param_names(texts.iter()), ["early"]);
    }

    #[test]
    fn param_values_that_do_not_fit_are_left_out() {
        let manifest = manifest(
            "[params]\nlevel = { type = \"uint\", perm = 0, description = \"l\" }\nname = { type = \"string\", perm = 0, description = \"n\" }\nneeded = { type = \"int\", perm = 0, description = \"n\", required = true }\n",
        );
        let report = run(
            &manifest,
            &[
                setting("level", Value::Integer(-1)),
                setting("name", Value::String("a\"b".to_string())),
                setting("other", Value::Integer(1)),
            ],
            &[],
            Snapshot::Missing("no stock file is merged"),
        );
        assert!(report.cmdline.is_empty());
        assert_eq!(
            codes_of(&report),
            [
                "E-PARAM f: params.level: -1 is not a uint; it is left out of the command line",
                "E-PARAM f: params.name: 'a\"b' is not a string without '\"' or line breaks; it is left out of the command line",
                "E-PARAM f: params.other: the feature has no parameter other (its [params]: level, name, needed); it is left out of the command line",
                "E-PARAM f: parameter needed is required: give it a value in the feature's params",
            ]
        );
        assert_eq!(report.problems[0].file, "boards/device/d/device.toml");
        assert_eq!(report.problems[0].line, Some(7));
    }

    #[test]
    fn a_cmdline_requirement_is_met_violated_absent_or_unchecked() {
        let stock_manifest = manifest("[boot]\ncmdline = { a = { min = 1 } }\n");
        let manifest =
            manifest("[boot]\ncmdline = { size = { min = 720 }, quiet = { present = true } }\n");
        let with_boot = meta(BOOT);
        let without_boot = meta("");
        let loaded = |meta| Snapshot::Loaded {
            name: "d-1.0",
            meta,
        };
        let met = run(
            &manifest,
            &[],
            &[
                arg(Layer::Stock, "size", "1024"),
                arg(Layer::Device, "quiet", ""),
            ],
            loaded(&with_boot),
        );
        // The layers' values go into cmdline.txt, not into an image.
        assert_eq!(
            codes_of(&met),
            [
                "N-UNCHECKED f: [boot] cmdline quiet is met only by quiet= from boards/device.toml, which a build writes to dist/<id>/cmdline.txt and not into an image: put that line on the command line of the boot image header",
                "N-UNCHECKED f: [boot] cmdline size >= 720 is met only by size=1024 from boards/stock.toml, which a build writes to dist/<id>/cmdline.txt and not into an image: put that line on the command line of the boot image header",
            ]
        );
        // A value the stock images give meets it, even when a layer
        // replaces it; the replacing value is noted, since the stock
        // vendor_boot may give the key after the boot image header.
        assert_eq!(
            codes_of(&run(&stock_manifest, &[], &[], loaded(&with_boot))),
            Vec::<String>::new()
        );
        assert_eq!(
            codes_of(&run(
                &stock_manifest,
                &[],
                &[arg(Layer::Soc, "a", "2")],
                loaded(&with_boot)
            )),
            [NOTE_A]
        );
        let hex = run(
            &manifest,
            &[],
            &[
                arg(Layer::Stock, "size", "0x2d0"),
                arg(Layer::Device, "quiet", ""),
            ],
            loaded(&without_boot),
        );
        assert_eq!(codes_of(&hex).len(), 2);
        assert!(
            codes_of(&hex)[1].contains("size >= 720 is met only by size=0x2d0"),
            "{:?}",
            codes_of(&hex)
        );
        let low = run(
            &manifest,
            &[],
            &[arg(Layer::Stock, "size", "512")],
            loaded(&with_boot),
        );
        assert_eq!(
            codes_of(&low),
            [
                "E-BOOT-CMDLINE f needs quiet on the kernel command line, which neither the stock images nor a layer give; the bootloader may add it: when /proc/cmdline of the phone has it, write it in the cmdline of the stock file",
                "E-BOOT-CMDLINE f needs size >= 720 on the kernel command line, but boards/stock.toml gives size=512",
            ]
        );
        // A snapshot with [boot] but no command line (vendor_boot.img
        // without boot.img) cannot tell that a value is absent.
        let bootconfig_only = meta("[boot]\nbootconfig = [\"androidboot.hardware=qcom\"]\n");
        assert_eq!(
            codes_of(&run(
                &manifest,
                &[],
                &[arg(Layer::Stock, "size", "512")],
                loaded(&bootconfig_only),
            ))[0],
            "N-UNCHECKED f: [boot] cmdline quiet not checked: no layer gives it, and module set d-1.0 has no [boot] command line"
        );
        // Without the snapshot's command line, a missing value is unchecked
        // and the bootloader hint is left out.
        let absent = run(
            &manifest,
            &[],
            &[arg(Layer::Stock, "size", "512")],
            loaded(&without_boot),
        );
        assert_eq!(
            codes_of(&absent),
            [
                "N-UNCHECKED f: [boot] cmdline quiet not checked: no layer gives it, and module set d-1.0 has no [boot] command line",
                "E-BOOT-CMDLINE f needs size >= 720 on the kernel command line, but boards/stock.toml gives size=512",
            ]
        );
    }

    fn tree(source: &str, index: usize, model: &str, compatible: &[&str]) -> String {
        format!(
            "{{ source = \"{source}\", index = {index}, model = \"{model}\", compatible = {compatible:?} }}"
        )
    }

    #[test]
    fn every_candidate_device_tree_must_meet_dt_compatible() {
        let manifest = manifest(
            "[boot]\ndt_compatible = { any = [\"qcom,epss\", \"qcom,cpufreq-epss\"], not = [\"qcom,old\"] }\n",
        );
        let trees = |sources: &str, list: &[String]| {
            meta(&format!(
                "[dt]\nsources = [{sources}]\ntrees = [{}]\n",
                list.join(", ")
            ))
        };
        let a = tree("vendor_boot", 0, "A", &["qcom,epss"]);
        let b = tree("vendor_boot", 1, "B", &["qcom,cpufreq-hw"]);
        let o = tree("dtbo", 0, "O", &["qcom,epss"]);
        let p = tree("dtbo", 1, "P", &["qcom,old"]);
        let loaded = |meta| Snapshot::Loaded {
            name: "d-1.0",
            meta,
        };
        let all = trees(
            "\"vendor_boot\", \"dtbo\"",
            &[a.clone(), b.clone(), o.clone()],
        );
        assert_eq!(
            codes_of(&run(&manifest, &[], &[], loaded(&all))),
            Vec::<String>::new()
        );
        let some = trees("\"vendor_boot\", \"dtbo\"", &[a.clone(), b.clone(), o, p]);
        assert_eq!(
            codes_of(&run(&manifest, &[], &[], loaded(&some))),
            [
                "E-BOOT-DT f needs device tree compatible strings (any of qcom,epss, qcom,cpufreq-epss; none of qcom,old) that 2 of 4 stock device trees do not have: A + P; B + P"
            ]
        );
        let base_only = trees("\"vendor_boot\"", &[a, b]);
        assert_eq!(
            codes_of(&run(&manifest, &[], &[], loaded(&base_only))),
            [
                "N-UNCHECKED f: [boot] dt_compatible not checked: the vendor_boot trees alone do not meet it and the dtbo overlays were not read"
            ]
        );
        // Only dtbo trees: no tree the overlays apply to was read.
        let dtbo_only = trees("\"dtbo\"", &[tree("dtbo", 0, "O", &["qcom,epss"])]);
        assert_eq!(
            codes_of(&run(&manifest, &[], &[], loaded(&dtbo_only))),
            [
                "N-UNCHECKED f: [boot] dt_compatible not checked: module set d-1.0 has no vendor_boot device tree"
            ]
        );
        let none = meta("");
        assert_eq!(
            codes_of(&run(&manifest, &[], &[], loaded(&none))),
            ["N-UNCHECKED f: [boot] dt_compatible not checked: module set d-1.0 has no [dt] trees"]
        );
    }

    #[test]
    fn stock_branches_os_and_providers_are_checked_against_the_stock() {
        let manifest = manifest(
            "[stock]\nuses = [\"hw_id\", \"gone\"]\n[boot]\nstock_branches = [\"android14-6.1\"]\nstock_os = [\"o/os2\"]\n",
        );
        let meta = meta("");
        let report = run(
            &manifest,
            &[],
            &[],
            Snapshot::Loaded {
                name: "d-1.0",
                meta: &meta,
            },
        );
        assert_eq!(
            codes_of(&report),
            [
                "E-BOOT-STOCK f fits a stock kernel on android14-6.1, but the stock kernel is on android16-6.12",
                "E-BOOT-STOCK f fits the stock OS o/os2, but the stock file is on o/os1",
                "E-STOCK-PROVIDER f uses the exports of stock module gone, which module set d-1.0 does not have",
            ]
        );
        let missing = run(
            &manifest,
            &[],
            &[],
            Snapshot::Missing("module set d-1.0 is not installed"),
        );
        assert_eq!(
            codes_of(&missing),
            [
                "N-UNCHECKED f: [boot] stock_branches not checked: module set d-1.0 is not installed",
                "E-BOOT-STOCK f fits the stock OS o/os2, but the stock file is on o/os1",
                "N-UNCHECKED f: [stock] uses not checked: module set d-1.0 is not installed",
            ]
        );
    }
}
