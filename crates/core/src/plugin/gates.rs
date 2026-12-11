// SPDX-License-Identifier: Apache-2.0
//! `[gates]` of plugin.toml: the gates a plugin answers at a stage that
//! has them (`scan` and `inspect`), each with the codes its findings may
//! carry and the units it judges. A vendor's `lunar vendor lock` copies
//! the table into the plugin's lock row, so that a locked run answers the
//! gates that were reviewed ([`crate::config::lock::LockedPlugin`]).
//!
//! The codes are lunar's: every one is in
//! [`crate::build::problem::CODE_TABLE`] (or, for an inspect gate, one of
//! the command codes of [`INSPECT_COMMAND_CODES`]), the codes of one gate
//! share a class, and the codes lunar works out from facts itself (budgets
//! and exemption entries) are never a plugin's. A finding of an inspect
//! gate stops the build, so its codes are errors or command codes, never
//! lints, warnings or notes.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::Manifest;
use super::api::Stage;
use crate::build::problem::{self, codes};
use crate::infra::error::ConfigError;

/// The units a scan gate may judge.
pub const GATE_UNITS: &[&str] = &["feature"];

/// The units an inspect gate may judge: the objects of one built feature,
/// or the linked image.
pub const INSPECT_GATE_UNITS: &[&str] = &["built", "image"];

/// The command codes an inspect gate's findings may carry besides the
/// error codes of [`crate::build::problem::CODE_TABLE`]: the errors that
/// stop a build when the objects of a feature disagree with its C side.
pub const INSPECT_COMMAND_CODES: &[&str] = &["kmi.kcfi_mismatch", "kmi.signature_mismatch"];

/// The longest a gate's ID may be.
const MAX_GATE_ID: usize = 32;

/// `[gates]` of plugin.toml, by stage.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gates {
    /// The gates of the `scan` stage, in the order the plugin answers
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<Vec<Gate>>,
    /// The gates of the `inspect` stage, in the order the plugin answers
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspect: Option<Vec<Gate>>,
}

/// One gate of a stage.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub id: String,
    /// The codes the gate's findings may carry; empty for a gate that only
    /// reports facts.
    pub codes: Vec<String>,
    /// What one unit of the gate is: [`GATE_UNITS`] for a scan gate,
    /// [`INSPECT_GATE_UNITS`] for an inspect gate.
    pub units: String,
}

impl Gates {
    /// The gates of `stage`; empty for a stage without any.
    pub fn of(&self, stage: Stage) -> &[Gate] {
        self.listed(stage).map(Vec::as_slice).unwrap_or_default()
    }

    /// The gates of `stage` as the table lists them; `None` for a stage
    /// the table leaves out or that has no gates.
    pub fn listed(&self, stage: Stage) -> Option<&Vec<Gate>> {
        match stage {
            Stage::Scan => self.scan.as_ref(),
            Stage::Inspect => self.inspect.as_ref(),
            Stage::Plan | Stage::Configure | Stage::Embed | Stage::Generate => None,
        }
    }
}

impl Gate {
    pub fn has_code(&self, code: &str) -> bool {
        self.codes.iter().any(|c| c == code)
    }
}

/// The stages whose gates `[gates]` lists.
pub const GATED_STAGES: [Stage; 2] = [Stage::Scan, Stage::Inspect];

/// The units a gate of `stage` may judge.
pub fn units_of(stage: Stage) -> &'static [&'static str] {
    match stage {
        Stage::Inspect => INSPECT_GATE_UNITS,
        _ => GATE_UNITS,
    }
}

/// Whether `id` is a gate's ID: lower-case letters, digits and `-`,
/// starting with a letter, at most [`MAX_GATE_ID`] characters.
pub fn valid_gate_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_GATE_ID
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Whether lunar works `code` out from facts itself, so that no plugin may
/// report it: the budget codes and the codes of exemption entries.
pub fn core_code(code: &str) -> bool {
    code == codes::E_BUDGET || code == codes::W_BUDGET_SLACK || code.contains("-ALLOW-")
}

/// The problems of `hooks` and `[gates]` of `manifest` that need nothing
/// but the file, one line each.
pub fn manifest_problems(manifest: &Manifest) -> Vec<String> {
    let mut problems = Vec::new();
    let gates = manifest.gates.as_ref();
    if gates.is_some_and(|gates| gates.scan.is_none() && gates.inspect.is_none()) {
        problems.push(
            "[gates] lists no stage; leave it out or list the gates of scan or inspect".to_string(),
        );
    }
    for stage in GATED_STAGES {
        let hooked = manifest.hooks.contains(&stage);
        let listed = gates.and_then(|gates| gates.listed(stage));
        match listed {
            Some(_) if !hooked => problems.push(format!(
                "gates.{stage} needs {stage} in hooks: only a plugin that answers {stage} has its gates"
            )),
            None if hooked => problems.push(format!(
                "hooks lists {stage}, which needs gates.{stage}: the gates the plugin answers, each with its codes"
            )),
            Some(list) if list.is_empty() => problems.push(format!(
                "gates.{stage} is empty: a plugin that answers {stage} answers at least one gate"
            )),
            _ => {}
        }
        for (i, gate) in listed.into_iter().flatten().enumerate() {
            problems.extend(gate_problems(stage, gate, &listed.unwrap()[..i]));
        }
    }
    problems
}

fn gate_problems(stage: Stage, gate: &Gate, before: &[Gate]) -> Vec<String> {
    let mut problems = Vec::new();
    let id = &gate.id;
    if !valid_gate_id(id) {
        problems.push(format!(
            "gates.{stage}: id {id:?} must match ^[a-z][a-z0-9-]{{0,{}}}$",
            MAX_GATE_ID - 1
        ));
    } else if before.iter().any(|other| other.id == *id) {
        problems.push(format!("gates.{stage} lists {id} more than once"));
    }
    let units = units_of(stage);
    if !units.contains(&gate.units.as_str()) {
        problems.push(format!(
            "gates.{stage}: {id}: units {:?} must be one of {}",
            gate.units,
            units.join(", ")
        ));
    }
    let mut seen = BTreeSet::new();
    let mut class = None;
    for code in &gate.codes {
        if !seen.insert(code.as_str()) {
            problems.push(format!(
                "gates.{stage}: {id} lists code {code} more than once"
            ));
            continue;
        }
        let command = stage == Stage::Inspect && INSPECT_COMMAND_CODES.contains(&code.as_str());
        let this = match problem::code_info(code) {
            _ if command => "command",
            Some(info) => info.class.as_str(),
            None => {
                problems.push(format!(
                    "gates.{stage}: {id}: code {code:?} is not one of lunar's codes (lunar explain --kind code lists them)"
                ));
                continue;
            }
        };
        if core_code(code) {
            problems.push(format!(
                "gates.{stage}: {id}: lunar reports {code} itself from the plugin's facts; a plugin never does"
            ));
            continue;
        }
        // A finding of an inspect gate stops the build.
        if stage == Stage::Inspect && !matches!(this, "command" | "error") {
            problems.push(format!(
                "gates.{stage}: {id}: code {code} is of class {this}, but every finding of an inspect gate stops the build: its codes are errors or the command codes {}",
                INSPECT_COMMAND_CODES.join(", ")
            ));
            continue;
        }
        match class {
            None => class = Some((this, code)),
            Some((first, first_code)) if first != this => problems.push(format!(
                "gates.{stage}: {id}: code {code} is of class {this}, but {first_code} is of class {first}: the codes of one gate share a class"
            )),
            Some(_) => {}
        }
    }
    problems
}

/// The error for a project's plugin that answers a stage of the Rust
/// runtime provider's vendor plugin (`scan`, `generate`, `inspect`): only
/// that plugin reads feature sources, renders staged files and reads the
/// built objects, and a project plugin never stands in for it.
pub fn no_project_stage(label: &Path, manifest: &Manifest) -> anyhow::Result<()> {
    let Some(stage) = [Stage::Scan, Stage::Generate, Stage::Inspect]
        .into_iter()
        .find(|stage| manifest.hooks.contains(stage))
    else {
        return Ok(());
    };
    Err(ConfigError::new(format!(
        "{}: hooks lists {stage}, which only a vendor's plugin may: the plugin that the Rust runtime provider's vendor declares answers {stage}, and a project plugin never stands in for it",
        label.join(super::MANIFEST_FILE).display()
    ))
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "schema = 1\nname = \"demo\"\nversion = \"1\"\n";
    const ENTRY: &str = "\n[entry]\nexec = [\"run.py\"]\n";

    fn manifest(text: &str) -> anyhow::Result<Manifest> {
        super::super::discover::check(Path::new("/p/demo"), text)
    }

    fn scan(gates: &str) -> String {
        format!("{HEAD}hooks = [\"scan\"]\n{ENTRY}\n[gates]\nscan = [\n{gates}\n]\n")
    }

    fn message(text: &str) -> String {
        format!("{:#}", manifest(text).unwrap_err())
    }

    #[test]
    fn a_scan_plugin_lists_its_gates_and_codes() {
        let text = scan(
            "  { id = \"unsafe\", codes = [\"E-RUST\"], units = \"feature\" },\n  { id = \"macro-style\", codes = [], units = \"feature\" },\n  { id = \"kernel-imports\", codes = [\"W-CORE-FFI\"], units = \"feature\" },",
        );
        let parsed = manifest(&text).unwrap();
        let gates = parsed.gates.as_ref().unwrap();
        let ids: Vec<&str> = gates
            .of(Stage::Scan)
            .iter()
            .map(|g| g.id.as_str())
            .collect();
        assert_eq!(ids, ["unsafe", "macro-style", "kernel-imports"]);
        assert!(gates.of(Stage::Scan)[0].has_code("E-RUST"));
        assert!(gates.of(Stage::Plan).is_empty());
    }

    #[test]
    fn the_stage_and_its_gates_go_together() {
        let without_gates = format!("{HEAD}hooks = [\"scan\"]\n{ENTRY}");
        assert!(message(&without_gates).contains("hooks lists scan, which needs gates.scan"));
        let without_hook = format!(
            "{HEAD}hooks = [\"plan\"]\n{ENTRY}\n[gates]\nscan = [\n  {{ id = \"unsafe\", codes = [], units = \"feature\" }},\n]\n"
        );
        assert!(message(&without_hook).contains("gates.scan needs scan in hooks"));
        let empty = scan("");
        assert!(message(&empty).contains("gates.scan is empty"));
        let no_stage = format!("{HEAD}hooks = [\"plan\"]\n{ENTRY}\n[gates]\n");
        assert!(message(&no_stage).contains("[gates] lists no stage"));
        // Stages lunar does not gate yet, and keys a gate does not have.
        for unknown in [
            format!(
                "{HEAD}hooks = [\"scan\"]\n{ENTRY}\n[gates]\nscan = [\n  {{ id = \"unsafe\", codes = [], units = \"feature\" }},\n]\ngenerate = []\n"
            ),
            scan("  { id = \"unsafe\", codes = [], units = \"feature\", level = \"warn\" },"),
            scan("  { id = \"unsafe\", units = \"feature\" },"),
        ] {
            assert!(manifest(&unknown).is_err(), "{unknown}");
        }
    }

    #[test]
    fn gate_ids_units_and_codes_are_checked() {
        for (gates, expected) in [
            (
                "  { id = \"Unsafe\", codes = [], units = \"feature\" },",
                "id \"Unsafe\" must match",
            ),
            (
                "  { id = \"a-very-long-gate-name-that-is-over\", codes = [], units = \"feature\" },",
                "must match ^[a-z][a-z0-9-]{0,31}$",
            ),
            (
                "  { id = \"unsafe\", codes = [], units = \"feature\" },\n  { id = \"unsafe\", codes = [], units = \"feature\" },",
                "gates.scan lists unsafe more than once",
            ),
            (
                "  { id = \"unsafe\", codes = [], units = \"built\" },",
                "units \"built\" must be one of feature",
            ),
            (
                "  { id = \"unsafe\", codes = [\"E-NOPE\"], units = \"feature\" },",
                "code \"E-NOPE\" is not one of lunar's codes",
            ),
            (
                "  { id = \"unsafe\", codes = [\"E-RUST\", \"E-RUST\"], units = \"feature\" },",
                "lists code E-RUST more than once",
            ),
            (
                "  { id = \"unsafe\", codes = [\"E-RUST\", \"W-CORE-FFI\"], units = \"feature\" },",
                "the codes of one gate share a class",
            ),
            (
                "  { id = \"unsafe\", codes = [\"E-BUDGET\"], units = \"feature\" },",
                "lunar reports E-BUDGET itself",
            ),
            (
                "  { id = \"order\", codes = [\"W-BUDGET-SLACK\"], units = \"feature\" },",
                "lunar reports W-BUDGET-SLACK itself",
            ),
            (
                "  { id = \"order\", codes = [\"W-ALLOW-UNUSED\"], units = \"feature\" },",
                "lunar reports W-ALLOW-UNUSED itself",
            ),
        ] {
            let text = scan(gates);
            let got = message(&text);
            assert!(got.contains(expected), "{gates}: {got}");
        }
    }

    #[test]
    fn a_scan_plugin_runs_in_the_sandbox() {
        let text = scan("  { id = \"unsafe\", codes = [], units = \"feature\" },").replace(
            "hooks = [\"scan\"]",
            "hooks = [\"scan\"]\npermission = \"host\"",
        );
        assert!(message(&text).contains("a plugin with hooks has permission \"sandbox\""));
    }

    #[test]
    fn a_project_plugin_never_answers_scan_or_generate() {
        let plugin = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/plugin-gates/demo");
        let _ = std::fs::remove_dir_all(&plugin);
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            scan("  { id = \"unsafe\", codes = [], units = \"feature\" },"),
        )
        .unwrap();
        let err = super::super::discover::load(&plugin).unwrap_err();
        assert!(
            format!("{err:#}").contains("hooks lists scan, which only a vendor's plugin may"),
            "{err:#}"
        );
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "config.invalid",
            "{err:#}"
        );
        // A vendor's plugin may.
        let text = std::fs::read_to_string(plugin.join("plugin.toml")).unwrap();
        assert!(super::super::discover::check(&plugin, &text).is_ok());
        // Nor generate.
        std::fs::write(
            plugin.join("plugin.toml"),
            format!("{HEAD}hooks = [\"generate\"]\n{ENTRY}"),
        )
        .unwrap();
        let err = super::super::discover::load(&plugin).unwrap_err();
        assert!(
            format!("{err:#}").contains("hooks lists generate, which only a vendor's plugin may"),
            "{err:#}"
        );
        let text = std::fs::read_to_string(plugin.join("plugin.toml")).unwrap();
        assert!(super::super::discover::check(&plugin, &text).is_ok());
        // Nor inspect.
        std::fs::write(
            plugin.join("plugin.toml"),
            inspect("  { id = \"hooks\", codes = [\"kmi.kcfi_mismatch\"], units = \"built\" },"),
        )
        .unwrap();
        let err = super::super::discover::load(&plugin).unwrap_err();
        assert!(
            format!("{err:#}").contains("hooks lists inspect, which only a vendor's plugin may"),
            "{err:#}"
        );
        let text = std::fs::read_to_string(plugin.join("plugin.toml")).unwrap();
        assert!(super::super::discover::check(&plugin, &text).is_ok());
    }

    const MARKERS: &str = "\n[inspect]\ndwarf = { symbols = [\"lunar_rust_vh_\"] }\nmarkers = { image = { symbols = [\"lunar_rust_vh_\"] }, objects = { sections = [\".rodata..lunar_kcfi\"], symbols = [\"lunar_rust_vh_\"] } }\n";

    fn inspect(gates: &str) -> String {
        format!("{HEAD}hooks = [\"inspect\"]\n{ENTRY}\n[gates]\ninspect = [\n{gates}\n]\n{MARKERS}")
    }

    #[test]
    fn inspect_gates_judge_built_units_or_the_image_with_error_or_command_codes() {
        let text = inspect(
            "  { id = \"signature\", codes = [\"kmi.signature_mismatch\"], units = \"built\" },\n  { id = \"legacy-list\", codes = [], units = \"image\" },\n  { id = \"other\", codes = [\"E-RUST\"], units = \"built\" },",
        );
        let parsed = manifest(&text).unwrap();
        let gates = parsed.gates.as_ref().unwrap();
        let ids: Vec<&str> = gates
            .of(Stage::Inspect)
            .iter()
            .map(|g| g.id.as_str())
            .collect();
        assert_eq!(ids, ["signature", "legacy-list", "other"]);
        assert!(gates.of(Stage::Scan).is_empty());
        for (gates, expected) in [
            (
                "  { id = \"hooks\", codes = [], units = \"feature\" },",
                "gates.inspect: hooks: units \"feature\" must be one of built, image",
            ),
            (
                "  { id = \"hooks\", codes = [\"W-CORE-FFI\"], units = \"built\" },",
                "code W-CORE-FFI is of class lint, but every finding of an inspect gate stops the build",
            ),
            (
                "  { id = \"hooks\", codes = [\"kmi.kcfi_mismatch\", \"E-RUST\"], units = \"built\" },",
                "code E-RUST is of class error, but kmi.kcfi_mismatch is of class command",
            ),
            (
                "  { id = \"hooks\", codes = [\"kmi.other\"], units = \"built\" },",
                "code \"kmi.other\" is not one of lunar's codes",
            ),
            ("", "gates.inspect is empty"),
        ] {
            let got = message(&inspect(gates));
            assert!(got.contains(expected), "{gates}: {got}");
        }
        // A scan gate never takes a command code.
        let got = message(&scan(
            "  { id = \"unsafe\", codes = [\"kmi.kcfi_mismatch\"], units = \"feature\" },",
        ));
        assert!(
            got.contains("code \"kmi.kcfi_mismatch\" is not one of lunar's codes"),
            "{got}"
        );
        // The hook needs the gates, and the gates the hook.
        let without_gates = format!("{HEAD}hooks = [\"inspect\"]\n{ENTRY}{MARKERS}");
        assert!(message(&without_gates).contains("hooks lists inspect, which needs gates.inspect"));
    }
}
