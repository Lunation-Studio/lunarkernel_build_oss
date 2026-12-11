// SPDX-License-Identifier: Apache-2.0
//! The `inspect` stage: the runtime provider's plugin reads copies of the
//! objects of the built units in the runtime's scope and of the image
//! ([`super::inspect_input`]) and reports facts and findings; lunar
//! reconciles the answer here before it judges anything
//! ([`crate::build::inspect`]).
//!
//! The answer must match the request: one result for
//! each unit of the context and none other; for each unit exactly the
//! gates of the lock row whose units are of the unit's kind, each once;
//! every finding with a code of its gate and, when it names an object, an
//! object of the unit; a failure with a chain and no findings; every kind
//! of fact of the unit's kind and none of the other kind; a fact that
//! could not be read only when its gate failed; slot records only of
//! objects of the unit; the signature gate's coverage of exactly the
//! objects whose DWARF text lunar handed it; export records of exactly the
//! objects of the Rust roots of the unit's build description, and every
//! Rust root, glue objects included, an object lunar copied; export
//! markers of exactly the objects of the `.gen.c` files that generate
//! added to each object with native exports or glue, each once and with
//! the kind of its object; glue kCFI readings of each glue object; and
//! every message, chain and note, and every string of a
//! fact, within [`INSPECT_TEXT_LIMIT`] bytes and without a
//! control character. Anything else is `plugin.hook_failed`. A run is
//! never remembered: the objects of a build are new every time.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use lunar_plugin_api::inspect::{
    Generated, INSPECT_SCHEMA_VERSION, INSPECT_TEXT_LIMIT, InspectBuild, InspectContext,
    InspectFacts, InspectFinding, InspectNote, InspectObject, InspectResult, InspectUnit,
    LegacyList, UnitKind,
};
use lunar_plugin_api::{Fact, Failure};

use crate::infra::error::ConfigError;
use crate::infra::report::display_text;

use super::gates::Gate;
use super::inspect_input::InspectInput;
use super::inspect_table::InspectTable;

/// The input directory of one inspect run, below the run's private
/// parent, and the run directory the plugin writes its result to.
pub struct InspectRun {
    pub input: InspectInput,
    /// The run directory of a plugin run; `None` for a test double.
    pub(super) run: Option<super::v2::RunDir>,
}

impl InspectRun {
    /// A run whose input is `dir`/in, for a source that runs no plugin
    /// (tests); `dir` must not have it yet.
    pub fn scratch(dir: &Path) -> Result<InspectRun> {
        Ok(InspectRun {
            input: InspectInput::create(&dir.join("in"))?,
            run: None,
        })
    }
}

/// Where the answers of the inspect stage come from: the provider's
/// plugin ([`super::provider::ProviderPlugin`]), or a function in tests
/// ([`StaticInspect`]).
pub trait InspectSource {
    /// The inspect gates, in the order of the lock row.
    fn inspect_gates(&self) -> &[Gate];

    /// `[inspect]` of the lock row.
    fn table(&self) -> &InspectTable;

    /// A new run with an empty input directory.
    fn prepare(&self) -> Result<InspectRun>;

    /// The answer to `context` for the input of `run`, unchecked; the
    /// source fills in `stage`, `plugin` and `run`.
    fn inspect(&self, context: InspectContext, run: InspectRun) -> Result<InspectResult>;

    /// The `plugin.hook_failed` error of an answer that breaks the rules.
    fn failed(&self, why: &str) -> anyhow::Error {
        ConfigError::new(format!("the inspect hook failed: {why}"))
            .with_code("plugin.hook_failed")
            .into()
    }
}

/// An [`InspectSource`] that answers with a function of the context and
/// the input directory instead of a plugin, for the tests of what lunar
/// checks and judges.
pub struct StaticInspect<F: Fn(&InspectContext, &Path) -> InspectResult> {
    pub gates: Vec<Gate>,
    pub table: InspectTable,
    /// The parent of the input directories, one `<n>/in` per run.
    pub scratch: PathBuf,
    pub answer: F,
    runs: std::cell::Cell<usize>,
    /// The contexts it was asked, in order.
    pub asked: std::cell::RefCell<Vec<InspectContext>>,
}

impl<F: Fn(&InspectContext, &Path) -> InspectResult> StaticInspect<F> {
    pub fn new(gates: Vec<Gate>, table: InspectTable, scratch: PathBuf, answer: F) -> Self {
        StaticInspect {
            gates,
            table,
            scratch,
            answer,
            runs: std::cell::Cell::new(0),
            asked: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl<F: Fn(&InspectContext, &Path) -> InspectResult> InspectSource for StaticInspect<F> {
    fn inspect_gates(&self) -> &[Gate] {
        &self.gates
    }

    fn table(&self) -> &InspectTable {
        &self.table
    }

    fn prepare(&self) -> Result<InspectRun> {
        let n = self.runs.get();
        self.runs.set(n + 1);
        let dir = self.scratch.join(n.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        InspectRun::scratch(&dir)
    }

    fn inspect(&self, context: InspectContext, run: InspectRun) -> Result<InspectResult> {
        let result = (self.answer)(&context, run.input.dir());
        self.asked.borrow_mut().push(context);
        Ok(result)
    }
}

/// What one gate answered for one unit.
#[derive(Debug, Clone, PartialEq)]
pub enum GateOutcome {
    /// Its findings, each with a code of the gate; empty when it found
    /// nothing.
    Findings(Vec<InspectFinding>),
    /// Why it could not answer.
    Failure(Failure),
}

/// The reconciled answer for one unit.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitInspection {
    pub kind: UnitKind,
    /// The gates of the unit's kind, in the order of the lock row.
    pub gates: Vec<(String, GateOutcome)>,
    /// Every kind of fact of the unit's kind.
    pub facts: InspectFacts,
    pub notes: Vec<InspectNote>,
}

impl UnitInspection {
    /// The outcome of `gate`; `None` for a gate the lock row does not have
    /// for the unit's kind.
    pub fn gate(&self, gate: &str) -> Option<&GateOutcome> {
        self.gates.iter().find(|(id, _)| id == gate).map(|(_, o)| o)
    }

    /// The notes of `gate`.
    pub fn notes_of<'a>(&'a self, gate: &'a str) -> impl Iterator<Item = &'a InspectNote> + 'a {
        self.notes.iter().filter(move |n| n.gate == gate)
    }
}

/// The reconciled answer of one inspect run, by unit ID.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InspectOutput {
    pub units: BTreeMap<String, UnitInspection>,
}

/// Runs `source` on `context` and the input of `run`, and reconciles its
/// answer.
pub fn inspect(
    source: &dyn InspectSource,
    context: InspectContext,
    run: InspectRun,
) -> Result<InspectOutput> {
    let result = source.inspect(context.clone(), run)?;
    reconcile(source.inspect_gates(), &context, result, &|why| {
        source.failed(why)
    })
}

/// The gate of each fact kind: a fact that could not be read belongs to a
/// gate that failed.
fn gate_of_fact(kind: &str) -> &'static str {
    match kind {
        "kcfi" => "hooks",
        "slot_records" => "slot-records",
        "by_value_uses" => "signature",
        "export_records" | "export_markers" | "glue_kcfi" => "export-records",
        _ => "legacy-list",
    }
}

/// The kind a gate's `units` names.
fn kind_of(units: &str) -> Option<UnitKind> {
    match units {
        "built" => Some(UnitKind::Built),
        "image" => Some(UnitKind::Image),
        _ => None,
    }
}

fn kind_name(kind: UnitKind) -> &'static str {
    match kind {
        UnitKind::Built => "built",
        UnitKind::Image => "image",
    }
}

/// Why a string of the answer may not reach lunar's output: longer than
/// [`INSPECT_TEXT_LIMIT`], or with a control character other than a tab.
fn text_problem(text: &str, at: &str) -> Option<String> {
    if text.len() > INSPECT_TEXT_LIMIT {
        Some(format!(
            "{at} is longer than {INSPECT_TEXT_LIMIT} bytes: {}…",
            display_text(&text.chars().take(80).collect::<String>())
        ))
    } else if text.chars().any(|c| c.is_control() && c != '\t') {
        Some(format!(
            "{at} {} has control characters",
            display_text(text)
        ))
    } else {
        None
    }
}

/// Why the complete facts `facts` of a unit whose objects are `objects`
/// may not reach lunar's judgments and messages: a string of them that
/// breaks the rule of [`text_problem`], or a slot record of an object that
/// is not one of the unit's. `at` names a part of the unit.
fn fact_problem(
    facts: &InspectFacts,
    objects: &[String],
    at: &dyn Fn(&str) -> String,
) -> Option<String> {
    let mut texts: Vec<(&str, &str)> = Vec::new();
    if let Some(Fact::Complete { value }) = &facts.kcfi {
        texts.extend(
            value
                .probes
                .iter()
                .map(|p| ("a probe of fact kcfi", p.as_str())),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.slot_records {
        for slots in &value.objects {
            if let Some(problem) =
                text_problem(&slots.object, &at("an object of fact slot_records"))
            {
                return Some(problem);
            }
            if !objects.contains(&slots.object) {
                return Some(format!(
                    "{} names {}, which is not an object of the unit",
                    at("fact slot_records"),
                    display_text(&slots.object)
                ));
            }
            texts.extend(
                slots
                    .records
                    .iter()
                    .map(|r| ("a record of fact slot_records", r.as_str())),
            );
        }
    }
    if let Some(Fact::Complete { value }) = &facts.by_value_uses {
        texts.extend(
            value
                .objects
                .iter()
                .map(|o| ("an object of fact by_value_uses", o.as_str())),
        );
        for used in &value.uses {
            texts.extend([
                ("a place of fact by_value_uses", used.at.as_str()),
                ("a C type name of fact by_value_uses", used.c.name.as_str()),
                (
                    "a Rust type name of fact by_value_uses",
                    used.rust.name.as_str(),
                ),
                ("a C type of fact by_value_uses", used.c_text.as_str()),
                ("a Rust type of fact by_value_uses", used.rust_text.as_str()),
            ]);
        }
    }
    if let Some(Fact::Complete {
        value: LegacyList::Present { entries },
    }) = &facts.legacy
    {
        for entry in entries {
            texts.extend([
                ("a symbol of fact legacy", entry.symbol.as_str()),
                ("a module of fact legacy", entry.module.as_str()),
            ]);
        }
    }
    texts
        .into_iter()
        .find_map(|(what, text)| text_problem(text, &at(what)))
}

/// The objects of the Rust roots of the build description `build`, in
/// build order, whose export records the plugin reads: none when an
/// object has glue.
fn record_objects(build: Option<&InspectBuild>) -> Vec<String> {
    let objects = build.map_or(&[][..], |build| build.objects.as_slice());
    if objects.iter().any(|object| object.glue) {
        return Vec::new();
    }
    objects
        .iter()
        .flat_map(|object| &object.sources)
        .filter(|source| source.ends_with(".rs"))
        .map(|source| crate::kmi::export_gate::root_object(source))
        .collect()
}

/// The object of each `.gen.c` file that generate added to `object`,
/// `<stem>.o` for `<stem>.c`, in its order.
fn generated_objects(object: &InspectObject) -> Vec<String> {
    object
        .generated
        .iter()
        .map(|file| {
            let stem = file.strip_suffix(".c").unwrap_or(file);
            format!("{stem}.o")
        })
        .collect()
}

/// Lists `items` for a message.
fn listed<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    items
        .into_iter()
        .map(|item| display_text(item))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why the export facts of `facts` of the unit `asked` may not reach the
/// export gate: a Rust root of any object whose object lunar did not copy,
/// whatever the facts; in complete facts, the export records of other
/// objects than those of the Rust roots of its build description, in build
/// order, or a record of another object; export markers of other files
/// than one entry for the object of each `.gen.c` file that generate added
/// to each object with native exports or glue
/// ([`InspectObject::generated`]), of the kind of the object, each an
/// object of the unit named `<…>.gen.o`, or no entry for such an object at
/// all; glue kCFI readings of other objects than one of each glue object;
/// or a string that breaks the rule of [`text_problem`]. `at` names a part
/// of the unit.
fn export_problem(
    facts: &InspectFacts,
    asked: &InspectUnit,
    at: &dyn Fn(&str) -> String,
) -> Option<String> {
    let objects = asked
        .build
        .as_ref()
        .map_or(&[][..], |b| b.objects.as_slice());
    let mut texts: Vec<(&str, &str)> = Vec::new();
    if let Some(Fact::Complete { value }) = &facts.export_records {
        texts.extend(
            value
                .objects
                .iter()
                .map(|o| ("an object of fact export_records", o.as_str())),
        );
        for record in &value.records {
            texts.extend([
                (
                    "the object of a record of fact export_records",
                    record.object.as_str(),
                ),
                (
                    "the name of a record of fact export_records",
                    record.name.as_str(),
                ),
                (
                    "the namespace of a record of fact export_records",
                    record.namespace.as_str(),
                ),
                (
                    "the pin of a record of fact export_records",
                    record.pin.as_str(),
                ),
            ]);
            let signature = &record.signature;
            for typed in signature.params.iter().chain([&signature.ret]) {
                texts.push((
                    "a Rust type of a record of fact export_records",
                    &typed.rust,
                ));
                if let Some(c) = &typed.c {
                    texts.push(("a C type of a record of fact export_records", c));
                }
            }
        }
    }
    if let Some(Fact::Complete { value }) = &facts.export_markers {
        for markers in &value.objects {
            texts.extend([
                ("an object of fact export_markers", markers.object.as_str()),
                ("a file of fact export_markers", markers.file.as_str()),
            ]);
            texts.extend(
                markers
                    .names
                    .iter()
                    .map(|n| ("a marker of fact export_markers", n.as_str())),
            );
        }
    }
    if let Some(Fact::Complete { value }) = &facts.glue_kcfi {
        for owner in &value.owners {
            texts.push(("an owner of fact glue_kcfi", owner.owner.as_str()));
            texts.extend(
                owner
                    .names
                    .iter()
                    .map(|n| ("a name of fact glue_kcfi", n.as_str())),
            );
            for call in &owner.indirect {
                texts.push(("an indirect call of fact glue_kcfi", call.name.as_str()));
                texts.extend(
                    call.targets
                        .iter()
                        .map(|t| ("a target of fact glue_kcfi", t.as_str())),
                );
            }
            for function in &owner.functions {
                texts.extend([
                    ("a function of fact glue_kcfi", function.name.as_str()),
                    ("a section of fact glue_kcfi", function.section.as_str()),
                ]);
            }
            texts.extend(
                owner
                    .branches
                    .iter()
                    .map(|b| ("a branch section of fact glue_kcfi", b.section.as_str())),
            );
        }
    }
    if let Some(problem) = texts
        .into_iter()
        .find_map(|(what, text)| text_problem(text, &at(what)))
    {
        return Some(problem);
    }
    // Every Rust root was copied, those of glue objects too, which the
    // glue checks and readings read, whatever the plugin answered.
    for object in objects {
        for source in object.sources.iter().filter(|s| s.ends_with(".rs")) {
            let root = crate::kmi::export_gate::root_object(source);
            if !asked.objects.contains(&root) {
                return Some(format!(
                    "{} has the Rust root {} of object {}, but lunar did not copy its object {}",
                    at("the build description"),
                    display_text(source),
                    display_text(&object.name),
                    display_text(&root)
                ));
            }
        }
    }
    if let Some(Fact::Complete { value }) = &facts.export_records {
        let roots = record_objects(asked.build.as_ref());
        if value.objects != roots {
            return Some(format!(
                "{} lists the objects [{}], but the Rust roots of the unit are in [{}]",
                at("fact export_records"),
                listed(&value.objects),
                listed(&roots)
            ));
        }
        if let Some(record) = value.records.iter().find(|r| !roots.contains(&r.object)) {
            return Some(format!(
                "{} has a record of {}, which is not an object it lists",
                at("fact export_records"),
                display_text(&record.object)
            ));
        }
    }
    if let Some(Fact::Complete { value }) = &facts.export_markers {
        let kind = |kind: Generated| match kind {
            Generated::Native => "native export",
            Generated::Glue => "glue",
        };
        // The file of each entry, with its object.
        let mut files: BTreeMap<&String, &String> = BTreeMap::new();
        for markers in &value.objects {
            let Some(object) = objects
                .iter()
                .find(|o| o.name == markers.object && (o.exports || o.glue))
            else {
                return Some(format!(
                    "{} has markers of {}, which is not an object with native exports or glue",
                    at("fact export_markers"),
                    display_text(&markers.object)
                ));
            };
            let wanted = if object.glue {
                Generated::Glue
            } else {
                Generated::Native
            };
            if markers.kind != wanted {
                return Some(format!(
                    "{} has {} markers of {}, which is a {} object",
                    at("fact export_markers"),
                    kind(markers.kind),
                    markers.object,
                    kind(wanted)
                ));
            }
            if !asked.objects.contains(&markers.file) || !markers.file.ends_with(".gen.o") {
                return Some(format!(
                    "{} has the markers of {} in {}, which is not a generated object of the unit",
                    at("fact export_markers"),
                    markers.object,
                    display_text(&markers.file)
                ));
            }
            match files.insert(&markers.file, &markers.object) {
                Some(other) if *other == markers.object => {
                    return Some(format!(
                        "{} has the markers of {} in {} twice",
                        at("fact export_markers"),
                        markers.object,
                        display_text(&markers.file)
                    ));
                }
                Some(other) => {
                    return Some(format!(
                        "{} has the markers of {other} and {} both in {}",
                        at("fact export_markers"),
                        markers.object,
                        display_text(&markers.file)
                    ));
                }
                None => {}
            }
            if !generated_objects(object).contains(&markers.file) {
                return Some(format!(
                    "{} has the markers of {} in {}, which is not the object of a .gen.c file that generate added to {}",
                    at("fact export_markers"),
                    markers.object,
                    display_text(&markers.file),
                    markers.object
                ));
            }
        }
        for object in objects.iter().filter(|o| o.exports || o.glue) {
            if !files.values().any(|o| **o == object.name) {
                return Some(format!(
                    "{} has no markers of {}, which has native exports or glue",
                    at("fact export_markers"),
                    object.name
                ));
            }
            if let Some(file) = generated_objects(object)
                .into_iter()
                .find(|file| !files.contains_key(file))
            {
                return Some(format!(
                    "{} has no markers of {} in {}, the object of a .gen.c file that generate added to it",
                    at("fact export_markers"),
                    object.name,
                    display_text(&file)
                ));
            }
        }
    }
    if let Some(Fact::Complete { value }) = &facts.glue_kcfi {
        let glue: Vec<&String> = objects.iter().filter(|o| o.glue).map(|o| &o.name).collect();
        let mut seen = std::collections::BTreeSet::new();
        for owner in &value.owners {
            if !glue.contains(&&owner.owner) {
                return Some(format!(
                    "{} has readings of {}, which is not a glue object",
                    at("fact glue_kcfi"),
                    display_text(&owner.owner)
                ));
            }
            if !seen.insert(&owner.owner) {
                return Some(format!(
                    "{} has the readings of {} twice",
                    at("fact glue_kcfi"),
                    owner.owner
                ));
            }
        }
        if let Some(missing) = glue.iter().find(|name| !seen.contains(*name)) {
            return Some(format!(
                "{} has no readings of the glue object {missing}",
                at("fact glue_kcfi")
            ));
        }
    }
    None
}

/// The kinds of facts that `facts` has and the kind of each, as
/// `(kind, unreadable chain)`.
fn present(facts: &InspectFacts) -> Vec<(&'static str, Option<&Vec<String>>)> {
    fn one<'a, T>(
        kind: &'static str,
        fact: &'a Option<Fact<T>>,
    ) -> Option<(&'static str, Option<&'a Vec<String>>)> {
        fact.as_ref().map(|fact| match fact {
            Fact::Complete { .. } => (kind, None),
            Fact::Unreadable { chain } => (kind, Some(chain)),
        })
    }
    [
        one("kcfi", &facts.kcfi),
        one("slot_records", &facts.slot_records),
        one("by_value_uses", &facts.by_value_uses),
        one("export_records", &facts.export_records),
        one("export_markers", &facts.export_markers),
        one("glue_kcfi", &facts.glue_kcfi),
        one("legacy", &facts.legacy),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Reconciles `result` with what `context` asked, for the inspect gates
/// `gates` of the lock row. `failed` makes the error of an answer that
/// breaks the protocol.
pub fn reconcile(
    gates: &[Gate],
    context: &InspectContext,
    result: InspectResult,
    failed: &dyn Fn(&str) -> anyhow::Error,
) -> Result<InspectOutput> {
    if result.schema_version != INSPECT_SCHEMA_VERSION {
        return Err(failed(&format!(
            "its result has schema_version {}; lunar reads {INSPECT_SCHEMA_VERSION}",
            result.schema_version
        )));
    }
    let mut answered = BTreeMap::new();
    for unit in result.units {
        let id = unit.id.clone();
        let Some(asked) = context.units.iter().find(|u| u.id == id) else {
            return Err(failed(&format!(
                "it answers for unit {}, which lunar did not hand it",
                display_text(&id)
            )));
        };
        if answered.contains_key(&id) {
            return Err(failed(&format!("it answers for unit {id} twice")));
        }
        let kind = asked.kind;
        let at = |what: &str| format!("{what} of unit {id}");
        // The gates of the unit's kind, each once, and none other.
        let mut outcomes: BTreeMap<String, GateOutcome> = BTreeMap::new();
        for entry in unit.gates {
            let gate_id = display_text(&entry.gate);
            let Some(gate) = gates.iter().find(|g| g.id == entry.gate) else {
                return Err(failed(&format!(
                    "it answers gate {gate_id} for unit {id}, which is not an inspect gate of its lock row"
                )));
            };
            if kind_of(&gate.units) != Some(kind) {
                return Err(failed(&format!(
                    "it answers gate {gate_id} for unit {id}, but the gate judges {} units and {id} is a {} unit",
                    gate.units,
                    kind_name(kind)
                )));
            }
            if outcomes.contains_key(&gate.id) {
                return Err(failed(&format!(
                    "it answers gate {gate_id} for unit {id} twice"
                )));
            }
            for finding in &entry.findings {
                if let Some(problem) = text_problem(
                    &finding.message,
                    &at(&format!("a finding of gate {gate_id}")),
                ) {
                    return Err(failed(&problem));
                }
                if !gate.has_code(&finding.code) {
                    return Err(failed(&format!(
                        "gate {gate_id} of unit {id} has a finding with code {}, which is not one of the gate's codes [{}]",
                        display_text(&finding.code),
                        gate.codes.join(", ")
                    )));
                }
                if let Some(problem) = finding.object.as_deref().and_then(|object| {
                    text_problem(
                        object,
                        &at(&format!("the object of a finding of gate {gate_id}")),
                    )
                }) {
                    return Err(failed(&problem));
                }
                if let Some(object) = &finding.object
                    && !asked.objects.contains(object)
                {
                    return Err(failed(&format!(
                        "gate {gate_id} of unit {id} has a finding about {}, which is not an object of the unit",
                        display_text(object)
                    )));
                }
            }
            let outcome = match entry.failure {
                Some(_) if !entry.findings.is_empty() => {
                    return Err(failed(&format!(
                        "gate {gate_id} of unit {id} has findings and a failure; an entry has one or the other"
                    )));
                }
                Some(failure) if failure.chain.is_empty() => {
                    return Err(failed(&format!(
                        "gate {gate_id} of unit {id} has a failure with an empty chain"
                    )));
                }
                Some(failure) => {
                    for link in &failure.chain {
                        if let Some(problem) =
                            text_problem(link, &at(&format!("the failure of gate {gate_id}")))
                        {
                            return Err(failed(&problem));
                        }
                    }
                    GateOutcome::Failure(failure)
                }
                None => GateOutcome::Findings(entry.findings),
            };
            outcomes.insert(gate.id.clone(), outcome);
        }
        let mut ordered = Vec::new();
        for gate in gates.iter().filter(|g| kind_of(&g.units) == Some(kind)) {
            let Some(outcome) = outcomes.remove(&gate.id) else {
                return Err(failed(&format!(
                    "it does not answer gate {} for unit {id}",
                    gate.id
                )));
            };
            ordered.push((gate.id.clone(), outcome));
        }
        // Every kind of fact of the unit's kind, none of the other.
        let wanted = InspectFacts::kinds(kind);
        if let Some(missing) = unit.facts.missing(wanted).first() {
            return Err(failed(&format!(
                "fact {missing} of unit {id} is missing; a {} unit has {}",
                kind_name(kind),
                wanted.join(", ")
            )));
        }
        for (fact, chain) in present(&unit.facts) {
            if !wanted.contains(&fact) {
                return Err(failed(&format!(
                    "unit {id} has fact {fact}, which a {} unit does not have",
                    kind_name(kind)
                )));
            }
            let Some(chain) = chain else { continue };
            if chain.is_empty() {
                return Err(failed(&format!(
                    "fact {fact} of unit {id} is unreadable with an empty chain"
                )));
            }
            for link in chain {
                if let Some(problem) = text_problem(link, &at(&format!("the chain of fact {fact}")))
                {
                    return Err(failed(&problem));
                }
            }
            let gate = gate_of_fact(fact);
            let gate_failed = ordered
                .iter()
                .any(|(g, o)| g == gate && matches!(o, GateOutcome::Failure(_)));
            if !gate_failed {
                return Err(failed(&format!(
                    "fact {fact} of unit {id} is unreadable, but gate {gate} did not fail: {}",
                    chain.join(": ")
                )));
            }
        }
        if let Some(problem) = fact_problem(&unit.facts, &asked.objects, &at)
            .or_else(|| export_problem(&unit.facts, asked, &at))
        {
            return Err(failed(&problem));
        }
        // The signature gate read the DWARF text of every object lunar
        // handed it, each once.
        if let Some(Fact::Complete { value }) = &unit.facts.by_value_uses {
            let handed: Vec<&String> = asked.dwarf.iter().map(|d| &d.object).collect();
            if value.objects.iter().collect::<Vec<_>>() != handed {
                let list = |objects: &mut dyn Iterator<Item = &String>| {
                    objects
                        .map(|o| display_text(o))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(failed(&format!(
                    "fact by_value_uses of unit {id} says the signature gate read the DWARF text of [{}], but lunar handed it that of [{}]",
                    list(&mut value.objects.iter()),
                    list(&mut handed.into_iter())
                )));
            }
        }
        for note in &unit.notes {
            if !ordered.iter().any(|(g, _)| *g == note.gate) {
                return Err(failed(&format!(
                    "unit {id} has a note of gate {}, which it does not answer for the unit",
                    display_text(&note.gate)
                )));
            }
            if let Some(problem) = note
                .object
                .as_deref()
                .and_then(|object| text_problem(object, &at("the object of a note")))
            {
                return Err(failed(&problem));
            }
            if let Some(object) = &note.object
                && !asked.objects.contains(object)
            {
                return Err(failed(&format!(
                    "unit {id} has a note about {}, which is not an object of the unit",
                    display_text(object)
                )));
            }
            if let Some(problem) = text_problem(&note.text, &at("a note")) {
                return Err(failed(&problem));
            }
        }
        answered.insert(
            id,
            UnitInspection {
                kind,
                gates: ordered,
                facts: unit.facts,
                notes: unit.notes,
            },
        );
    }
    if let Some(missing) = context.units.iter().find(|u| !answered.contains_key(&u.id)) {
        return Err(failed(&format!(
            "it does not answer for unit {}",
            missing.id
        )));
    }
    Ok(InspectOutput { units: answered })
}

#[cfg(test)]
#[path = "inspect_tests.rs"]
pub(crate) mod tests;
