// SPDX-License-Identifier: Apache-2.0
use lunar_plugin_api::inspect::{
    ByValueUses, ExportMarkers, ExportRecords, GlueKcfi, GlueOwner, InspectGate, InspectUnit,
    InspectUnitResult, KcfiChecks, LegacyList, ObjectMarkers, SlotRecords,
};
use lunar_plugin_api::{FailureKind, Stage};

use super::*;
use crate::infra::error::error_report;

fn gate(id: &str, codes: &[&str], units: &str) -> Gate {
    Gate {
        id: id.to_string(),
        codes: codes.iter().map(|c| c.to_string()).collect(),
        units: units.to_string(),
    }
}

/// The inspect gates of the lunar-rust plugin.
pub(crate) fn lunar_gates() -> Vec<Gate> {
    vec![
        gate("signature", &["kmi.signature_mismatch"], "built"),
        gate("hooks", &["kmi.kcfi_mismatch"], "built"),
        gate("slot-records", &[], "built"),
        gate("legacy-list", &[], "image"),
        gate("export-records", &[], "built"),
    ]
}

fn context() -> InspectContext {
    InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        stage: Stage::Inspect,
        gates: lunar_gates().into_iter().map(|g| g.id).collect(),
        vmlinux: "kernel/vmlinux".to_string(),
        units: vec![
            InspectUnit {
                id: "demo/x".to_string(),
                kind: UnitKind::Built,
                dir: "units/0".to_string(),
                objects: vec!["a.o".to_string(), "c.o".to_string()],
                dwarf: vec![
                    lunar_plugin_api::inspect::DwarfText {
                        object: "a.o".to_string(),
                        text: "dwarf/0/a.o.txt".to_string(),
                    },
                    lunar_plugin_api::inspect::DwarfText {
                        object: "c.o".to_string(),
                        text: "dwarf/0/c.o.txt".to_string(),
                    },
                ],
                ..InspectUnit::default()
            },
            InspectUnit {
                id: "image".to_string(),
                kind: UnitKind::Image,
                ..InspectUnit::default()
            },
        ],
        ..InspectContext::default()
    }
}

fn complete<T>(value: T) -> Option<Fact<T>> {
    Some(Fact::Complete { value })
}

/// The objects of the build description of `unit`.
fn objects_of(unit: &InspectUnit) -> &[lunar_plugin_api::inspect::InspectObject] {
    unit.build
        .as_ref()
        .map_or(&[][..], |b| b.objects.as_slice())
}

/// No export markers in the generated units of each object of `unit`
/// with native exports or glue: one entry for each of its generated
/// members.
pub(crate) fn no_markers(unit: &InspectUnit) -> ExportMarkers {
    ExportMarkers {
        objects: objects_of(unit)
            .iter()
            .filter(|o| o.exports || o.glue)
            .flat_map(|o| {
                o.generated.iter().map(|file| ObjectMarkers {
                    object: o.name.clone(),
                    kind: if o.glue {
                        Generated::Glue
                    } else {
                        Generated::Native
                    },
                    file: format!("{}.o", file.strip_suffix(".c").expect("a C file")),
                    names: Vec::new(),
                })
            })
            .collect(),
    }
}

/// No glue kCFI readings of each glue object of `unit`.
pub(crate) fn no_readings(unit: &InspectUnit) -> GlueKcfi {
    GlueKcfi {
        owners: objects_of(unit)
            .iter()
            .filter(|o| o.glue)
            .map(|o| GlueOwner {
                owner: o.name.clone(),
                ..GlueOwner::default()
            })
            .collect(),
    }
}

/// What a plugin answers for `context` with nothing found.
pub(crate) fn clean(context: &InspectContext, gates: &[Gate]) -> InspectResult {
    InspectResult {
        schema_version: INSPECT_SCHEMA_VERSION,
        units: context
            .units
            .iter()
            .map(|unit| {
                let kind = kind_name(unit.kind);
                InspectUnitResult {
                    id: unit.id.clone(),
                    gates: gates
                        .iter()
                        .filter(|g| g.units == kind)
                        .map(|g| InspectGate {
                            gate: g.id.clone(),
                            findings: Vec::new(),
                            failure: None,
                        })
                        .collect(),
                    facts: match unit.kind {
                        UnitKind::Built => InspectFacts {
                            kcfi: complete(KcfiChecks::default()),
                            slot_records: complete(SlotRecords::default()),
                            by_value_uses: complete(ByValueUses {
                                objects: unit.dwarf.iter().map(|d| d.object.clone()).collect(),
                                uses: Vec::new(),
                            }),
                            export_records: complete(ExportRecords {
                                objects: record_objects(unit.build.as_ref()),
                                records: Vec::new(),
                            }),
                            export_markers: complete(no_markers(unit)),
                            glue_kcfi: complete(no_readings(unit)),
                            legacy: None,
                        },
                        UnitKind::Image => InspectFacts {
                            legacy: complete(LegacyList::Absent),
                            ..InspectFacts::default()
                        },
                    },
                    notes: Vec::new(),
                }
            })
            .collect(),
    }
}

fn failed(why: &str) -> anyhow::Error {
    ConfigError::new(format!("the inspect hook failed: {why}"))
        .with_code("plugin.hook_failed")
        .into()
}

fn reconciled(change: impl FnOnce(&mut InspectResult)) -> Result<InspectOutput> {
    let context = context();
    let mut result = clean(&context, &lunar_gates());
    change(&mut result);
    reconcile(&lunar_gates(), &context, result, &failed)
}

fn refused(change: impl FnOnce(&mut InspectResult)) -> String {
    let err = reconciled(change).expect_err("refused");
    assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
    format!("{err:#}")
}

fn built(result: &mut InspectResult) -> &mut InspectUnitResult {
    &mut result.units[0]
}

/// Makes the signature gate of the built unit say it read the DWARF text
/// of `objects`.
fn covered(result: &mut InspectResult, objects: &[&str]) {
    built(result).facts.by_value_uses = complete(ByValueUses {
        objects: objects.iter().map(|o| o.to_string()).collect(),
        uses: Vec::new(),
    });
}

#[test]
fn a_clean_answer_is_reconciled_in_the_order_of_the_lock_row() {
    let output = reconciled(|result| {
        built(result).gates.reverse();
        result.units.reverse();
    })
    .unwrap();
    let unit = &output.units["demo/x"];
    let ids: Vec<&str> = unit.gates.iter().map(|(g, _)| g.as_str()).collect();
    assert_eq!(
        ids,
        ["signature", "hooks", "slot-records", "export-records"]
    );
    assert_eq!(
        output.units["image"].gate("legacy-list"),
        Some(&GateOutcome::Findings(Vec::new()))
    );
}

#[test]
fn a_missing_or_extra_unit_gate_or_fact_fails_the_hook() {
    for (change, expected) in [
        (
            Box::new(|r: &mut InspectResult| {
                r.units.pop();
            }) as Box<dyn FnOnce(&mut InspectResult)>,
            "it does not answer for unit image",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let mut extra = r.units[0].clone();
                extra.id = "outside/y".to_string();
                r.units.push(extra);
            }),
            "it answers for unit outside/y, which lunar did not hand it",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let again = r.units[0].clone();
                r.units.push(again);
            }),
            "it answers for unit demo/x twice",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).gates.retain(|g| g.gate != "hooks");
            }),
            "it does not answer gate hooks for unit demo/x",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let again = built(r).gates[0].clone();
                built(r).gates.push(again);
            }),
            "it answers gate signature for unit demo/x twice",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).gates.push(InspectGate {
                    gate: "legacy-list".to_string(),
                    ..InspectGate::default()
                });
            }),
            "it answers gate legacy-list for unit demo/x, but the gate judges image units and demo/x is a built unit",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).gates.push(InspectGate {
                    gate: "exports".to_string(),
                    ..InspectGate::default()
                });
            }),
            "it answers gate exports for unit demo/x, which is not an inspect gate of its lock row",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).facts.slot_records = None;
            }),
            "fact slot_records of unit demo/x is missing",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                r.units[1].facts.legacy = None;
            }),
            "fact legacy of unit image is missing",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).facts.legacy = complete(LegacyList::Absent);
            }),
            "unit demo/x has fact legacy, which a built unit does not have",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                r.schema_version = 1;
            }),
            "its result has schema_version 1; lunar reads 2",
        ),
        // The signature gate must report reading the DWARF text of every
        // object lunar handed it, each once, and no other.
        (
            Box::new(|r: &mut InspectResult| {
                covered(r, &["a.o"]);
            }),
            "fact by_value_uses of unit demo/x says the signature gate read the DWARF text of [a.o], but lunar handed it that of [a.o, c.o]",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                covered(r, &[]);
            }),
            "read the DWARF text of [], but lunar handed it that of [a.o, c.o]",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                covered(r, &["a.o", "c.o", "c.o"]);
            }),
            "read the DWARF text of [a.o, c.o, c.o]",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                covered(r, &["a.o", "c.o", "d.o"]);
            }),
            "read the DWARF text of [a.o, c.o, d.o]",
        ),
    ] {
        let got = refused(change);
        assert!(got.contains(expected), "{expected}: {got}");
    }
}

#[test]
fn a_finding_with_a_code_outside_its_gate_fails_the_hook() {
    for (gate, code, expected) in [
        (
            "hooks",
            "W-CORE-FFI",
            "gate hooks of unit demo/x has a finding with code W-CORE-FFI, which is not one of the gate's codes [kmi.kcfi_mismatch]",
        ),
        (
            "hooks",
            "kmi.signature_mismatch",
            "gate hooks of unit demo/x has a finding with code kmi.signature_mismatch",
        ),
        (
            "slot-records",
            "E-SLOT-UNDECLARED",
            "gate slot-records of unit demo/x has a finding with code E-SLOT-UNDECLARED, which is not one of the gate's codes []",
        ),
    ] {
        let got = refused(|r| {
            let entry = built(r).gates.iter_mut().find(|g| g.gate == gate).unwrap();
            entry.findings.push(InspectFinding {
                code: code.to_string(),
                object: None,
                message: "m".to_string(),
            });
        });
        assert!(got.contains(expected), "{code}: {got}");
    }
    // An object of the unit, or none.
    let got = refused(|r| {
        built(r).gates[1].findings.push(InspectFinding {
            code: "kmi.kcfi_mismatch".to_string(),
            object: Some("../key.o".to_string()),
            message: "m".to_string(),
        });
    });
    assert!(got.contains("which is not an object of the unit"), "{got}");
    // A finding of a gate's code is reconciled.
    let output = reconciled(|r| {
        built(r).gates[1].findings.push(InspectFinding {
            code: "kmi.kcfi_mismatch".to_string(),
            object: Some("a.o".to_string()),
            message: "m".to_string(),
        });
    })
    .unwrap();
    assert!(matches!(
        output.units["demo/x"].gate("hooks"),
        Some(GateOutcome::Findings(f)) if f.len() == 1
    ));
}

#[test]
fn failures_unreadable_facts_notes_and_text_are_checked() {
    let failure = |chain: &[&str]| {
        Some(Failure {
            kind: FailureKind::Malformed,
            chain: chain.iter().map(|c| c.to_string()).collect(),
        })
    };
    for (change, expected) in [
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).gates[2].failure = failure(&[]);
            }) as Box<dyn FnOnce(&mut InspectResult)>,
            "gate slot-records of unit demo/x has a failure with an empty chain",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).gates[1].failure = failure(&["x"]);
                built(r).gates[1].findings.push(InspectFinding {
                    code: "kmi.kcfi_mismatch".to_string(),
                    object: None,
                    message: "m".to_string(),
                });
            }),
            "has findings and a failure",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).facts.kcfi = Some(Fact::Unreadable {
                    chain: vec!["cannot read a.o".to_string()],
                });
            }),
            "fact kcfi of unit demo/x is unreadable, but gate hooks did not fail",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).gates[1].failure = failure(&["bad\u{1b}[2J"]);
            }),
            "has control characters",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).notes.push(InspectNote {
                    gate: "legacy-list".to_string(),
                    object: None,
                    text: "t".to_string(),
                });
            }),
            "unit demo/x has a note of gate legacy-list, which it does not answer for the unit",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).notes.push(InspectNote {
                    gate: "hooks".to_string(),
                    object: Some("b.o".to_string()),
                    text: "t".to_string(),
                });
            }),
            "unit demo/x has a note about b.o, which is not an object of the unit",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).notes.push(InspectNote {
                    gate: "hooks".to_string(),
                    object: None,
                    text: "x".repeat(INSPECT_TEXT_LIMIT + 1),
                });
            }),
            "is longer than",
        ),
    ] {
        let got = refused(change);
        assert!(got.contains(expected), "{expected}: {got}");
    }
    // Guard: the strings of complete facts keep the rule of messages, and
    // a slot record names an object of the unit.
    let slots = |object: &str, record: &str| SlotRecords {
        objects: vec![lunar_plugin_api::inspect::ObjectSlots {
            object: object.to_string(),
            records: vec![record.to_string()],
        }],
    };
    let used = |at: &str, c_text: &str| ByValueUses {
        objects: vec!["a.o".to_string(), "c.o".to_string()],
        uses: vec![lunar_plugin_api::inspect::ByValueUse {
            at: at.to_string(),
            c_text: c_text.to_string(),
            ..lunar_plugin_api::inspect::ByValueUse::default()
        }],
    };
    let legacy = |symbol: &str| LegacyList::Present {
        entries: vec![lunar_plugin_api::inspect::LegacyEntry {
            symbol: symbol.to_string(),
            module: "m".to_string(),
        }],
    };
    let long = "x".repeat(INSPECT_TEXT_LIMIT + 1);
    for (change, expected) in [
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).facts.slot_records = complete(slots("b.o", "task_struct.x[1]"));
            }) as Box<dyn FnOnce(&mut InspectResult)>,
            "fact slot_records of unit demo/x names b.o, which is not an object of the unit",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).facts.slot_records = complete(slots("a.o", "task\nfake line"));
            }),
            "a record of fact slot_records of unit demo/x",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).facts.by_value_uses = complete(used("hook x\ngate passed", "C"));
            }),
            "a place of fact by_value_uses of unit demo/x",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).facts.by_value_uses = complete(used("hook x", &long));
            }),
            "a C type of fact by_value_uses of unit demo/x is longer than",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).facts.kcfi = complete(KcfiChecks {
                    probes: vec!["p\u{7}".to_string()],
                });
            }),
            "a probe of fact kcfi of unit demo/x",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                r.units[1].facts.legacy = complete(legacy("f\rx"));
            }),
            "a symbol of fact legacy of unit image",
        ),
    ] {
        let got = refused(change);
        assert!(got.contains(expected), "{expected}: {got}");
    }
    // Guard: an object name that the inventory has (a file name may hold
    // any character) keeps the rule of messages wherever the answer names
    // it, so membership alone does not let it into a message.
    let odd = "a.o\ngate slot-records passed";
    for (change, expected) in [
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).facts.slot_records = complete(slots(odd, "task_struct.x[1]"));
            }) as Box<dyn FnOnce(&mut InspectResult)>,
            "an object of fact slot_records of unit demo/x",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).gates[1].findings.push(InspectFinding {
                    code: "kmi.kcfi_mismatch".to_string(),
                    object: Some(odd.to_string()),
                    message: "m".to_string(),
                });
            }),
            "the object of a finding of gate hooks of unit demo/x",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                built(r).notes.push(InspectNote {
                    gate: "hooks".to_string(),
                    object: Some(odd.to_string()),
                    text: "t".to_string(),
                });
            }),
            "the object of a note of unit demo/x",
        ),
    ] {
        let mut context = context();
        context.units[0].objects.push(odd.to_string());
        let mut result = clean(&context, &lunar_gates());
        change(&mut result);
        let err = reconcile(&lunar_gates(), &context, result, &failed).expect_err("refused");
        assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
        let got = format!("{err:#}");
        assert!(
            got.contains(expected) && got.contains("has control characters"),
            "{expected}: {got}"
        );
    }
    // A gate that failed has its fact unreadable.
    let output = reconciled(|r| {
        built(r).gates[1].failure = failure(&["feature demo/x kCFI hook gate", "bad"]);
        built(r).facts.kcfi = Some(Fact::Unreadable {
            chain: vec!["bad".to_string()],
        });
    })
    .unwrap();
    assert!(matches!(
        output.units["demo/x"].gate("hooks"),
        Some(GateOutcome::Failure(_))
    ));
}

#[test]
fn a_static_source_answers_from_its_input() {
    let scratch = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp/inspect-static");
    let _ = std::fs::remove_dir_all(&scratch);
    let source = StaticInspect::new(
        lunar_gates(),
        InspectTable::default(),
        scratch.clone(),
        |context, input| {
            assert!(input.ends_with("0/in"), "{}", input.display());
            clean(context, &lunar_gates())
        },
    );
    let run = source.prepare().unwrap();
    let output = inspect(&source, context(), run).unwrap();
    assert_eq!(output.units.len(), 2);
    assert_eq!(source.asked.borrow().len(), 1);
    let _ = std::fs::remove_dir_all(scratch);
}

/// A context of one built unit `demo/x` with the objects `objects` and
/// the build description whose objects are `build`, each as
/// `(name, sources, exports, glue)`; generate added to each object with
/// native exports or glue the unit it names as lunar generates it.
fn export_context(objects: &[&str], build: &[(&str, &[&str], bool, bool)]) -> InspectContext {
    use lunar_plugin_api::inspect::{InspectBuild, InspectObject};
    InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        stage: Stage::Inspect,
        gates: lunar_gates().into_iter().map(|g| g.id).collect(),
        vmlinux: "kernel/vmlinux".to_string(),
        units: vec![InspectUnit {
            id: "demo/x".to_string(),
            kind: UnitKind::Built,
            dir: "units/0".to_string(),
            objects: objects.iter().map(|o| o.to_string()).collect(),
            build: Some(InspectBuild {
                objects: build
                    .iter()
                    .map(|(name, sources, exports, glue)| InspectObject {
                        name: name.to_string(),
                        sources: sources.iter().map(|s| s.to_string()).collect(),
                        generated: match (*glue, *exports, build.len()) {
                            (true, _, _) => vec![format!("{name}_glue.gen.c")],
                            (false, true, 1) => vec!["lunar_exports.gen.c".to_string()],
                            (false, true, _) => vec![format!("{name}_exports.gen.c")],
                            (false, false, _) => Vec::new(),
                        },
                        glue: *glue,
                        exports: *exports,
                        ..InspectObject::default()
                    })
                    .collect(),
            }),
            ..InspectUnit::default()
        }],
        ..InspectContext::default()
    }
}

/// The objects of the unit of [`native_context`].
const NATIVE_OBJECTS: [&str; 7] = [
    "arch/main.o",
    "arch_exports.gen.o",
    "plain.o",
    "policy/main.o",
    "policy/x.o",
    "policy_exports.gen.o",
    "sub/arch_exports.gen.o",
];

/// A unit of two objects whose first, `arch`, exports natively.
fn native_context() -> InspectContext {
    export_context(
        &NATIVE_OBJECTS,
        &[
            ("arch", &["arch/main.rs", "ffi/scmi.c"], true, false),
            ("policy", &["policy/main.rs"], false, false),
        ],
    )
}

/// A unit of one glue object `g`.
fn glue_context() -> InspectContext {
    export_context(
        &["g_glue.gen.o", "leaf.o"],
        &[("g", &["leaf.rs"], false, true)],
    )
}

/// `context` answered with nothing found, changed by `change`, reconciled.
fn reconciled_in(
    context: &InspectContext,
    change: impl FnOnce(&mut InspectResult),
) -> Result<InspectOutput> {
    let mut result = clean(context, &lunar_gates());
    change(&mut result);
    reconcile(&lunar_gates(), context, result, &failed)
}

/// The error of [`reconciled_in`], which must refuse the answer.
fn refused_in(context: &InspectContext, change: impl FnOnce(&mut InspectResult)) -> String {
    let err = reconciled_in(context, change).expect_err("refused");
    assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
    format!("{err:#}")
}

/// The object `name` of the build description of `context`.
fn object_in<'a>(
    context: &'a mut InspectContext,
    name: &str,
) -> &'a mut lunar_plugin_api::inspect::InspectObject {
    let build = context.units[0].build.as_mut().expect("a built unit");
    build
        .objects
        .iter_mut()
        .find(|o| o.name == name)
        .expect("an object of the build description")
}

fn records_of(result: &mut InspectResult) -> &mut ExportRecords {
    match &mut built(result).facts.export_records {
        Some(Fact::Complete { value }) => value,
        _ => unreachable!("clean answers complete facts"),
    }
}

fn markers_of(result: &mut InspectResult) -> &mut ExportMarkers {
    match &mut built(result).facts.export_markers {
        Some(Fact::Complete { value }) => value,
        _ => unreachable!("clean answers complete facts"),
    }
}

fn readings_of(result: &mut InspectResult) -> &mut GlueKcfi {
    match &mut built(result).facts.glue_kcfi {
        Some(Fact::Complete { value }) => value,
        _ => unreachable!("clean answers complete facts"),
    }
}

fn a_record(object: &str, name: &str) -> lunar_plugin_api::inspect::ExportRecord {
    lunar_plugin_api::inspect::ExportRecord {
        object: object.to_string(),
        name: name.to_string(),
        ..lunar_plugin_api::inspect::ExportRecord::default()
    }
}

// Guards: the export facts cover exactly the objects of the build
// description that lunar judges, each once, and every string keeps the rule
// of messages.
#[test]
fn the_export_facts_follow_the_build_description() {
    let native = native_context();
    let output = reconciled_in(&native, |r| {
        records_of(r)
            .records
            .push(a_record("arch/main.o", "demo_write"));
        markers_of(r).objects[0].names = vec!["demo_write".to_string()];
    })
    .unwrap();
    assert_eq!(
        output.units["demo/x"].gate("export-records"),
        Some(&GateOutcome::Findings(Vec::new()))
    );
    type Change = Box<dyn FnOnce(&mut InspectResult)>;
    let listed = |objects: &'static [&'static str]| -> Change {
        Box::new(move |r: &mut InspectResult| {
            records_of(r).objects = objects.iter().map(|o| o.to_string()).collect();
        })
    };
    let marked = |object: &'static str, kind: Generated, file: &'static str| ObjectMarkers {
        object: object.to_string(),
        kind,
        file: file.to_string(),
        names: Vec::new(),
    };
    let lists = "fact export_records of unit demo/x lists the objects";
    for (change, expected) in [
        (
            listed(&["arch/main.o"]),
            "fact export_records of unit demo/x lists the objects [arch/main.o], but the Rust roots of the unit are in [arch/main.o, policy/main.o]",
        ),
        (
            listed(&["arch/main.o", "policy/main.o", "policy/x.o"]),
            lists,
        ),
        (
            listed(&["arch/main.o", "arch/main.o", "policy/main.o"]),
            lists,
        ),
        (listed(&["policy/main.o", "arch/main.o"]), lists),
        (
            Box::new(|r: &mut InspectResult| {
                records_of(r)
                    .records
                    .push(a_record("plain.o", "demo_write"));
            }),
            "fact export_records of unit demo/x has a record of plain.o, which is not an object it lists",
        ),
        (
            Box::new(|r: &mut InspectResult| markers_of(r).objects.clear()),
            "fact export_markers of unit demo/x has no markers of arch, which has native exports or glue",
        ),
        (
            Box::new(move |r: &mut InspectResult| {
                let extra = marked("policy", Generated::Native, "policy_exports.gen.o");
                markers_of(r).objects.push(extra);
            }),
            "fact export_markers of unit demo/x has markers of policy, which is not an object with native exports or glue",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let again = markers_of(r).objects[0].clone();
                markers_of(r).objects.push(again);
            }),
            "fact export_markers of unit demo/x has the markers of arch in arch_exports.gen.o twice",
        ),
        (
            Box::new(|r: &mut InspectResult| markers_of(r).objects[0].kind = Generated::Glue),
            "fact export_markers of unit demo/x has glue markers of arch, which is a native export object",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                markers_of(r).objects[0].file = "missing_exports.gen.o".to_string();
            }),
            "fact export_markers of unit demo/x has the markers of arch in missing_exports.gen.o, which is not a generated object of the unit",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                markers_of(r).objects[0].file = "plain.o".to_string();
            }),
            "has the markers of arch in plain.o, which is not a generated object",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                markers_of(r).objects[0].file = "sub/arch_exports.gen.o".to_string();
            }),
            "has the markers of arch in sub/arch_exports.gen.o, which is not the object of a .gen.c file that generate added to arch",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                records_of(r)
                    .records
                    .push(a_record("arch/main.o", "demo\nwrite"));
            }),
            "the name of a record of fact export_records of unit demo/x",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                markers_of(r).objects[0].names = vec!["x\u{1b}[2J".to_string()];
            }),
            "a marker of fact export_markers of unit demo/x",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                built(r).facts.export_markers = Some(Fact::Unreadable {
                    chain: vec!["cannot read arch_exports.gen.o".to_string()],
                });
            }),
            "fact export_markers of unit demo/x is unreadable, but gate export-records did not fail",
        ),
    ] {
        let err = reconciled_in(&native, change).expect_err(expected);
        assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
        let got = format!("{err:#}");
        assert!(got.contains(expected), "{expected}: {got}");
    }
    // A root that lunar did not copy was never read, also when another
    // object of the unit was.
    let mut uncopied = native_context();
    uncopied.units[0].objects.retain(|o| o != "arch/main.o");
    let err = reconciled_in(&uncopied, |_| {}).expect_err("refused");
    assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
    let got = format!("{err:#}");
    assert!(
        got.contains(
            "the build description of unit demo/x has the Rust root arch/main.rs of object arch, but lunar did not copy its object arch/main.o"
        ),
        "{got}"
    );
    // The markers of an object are in the generated units that generate
    // added to that object, each once: not in another object's, also when
    // the unit was copied, nor in one when generate added none.
    let mut foreign = native_context();
    object_in(&mut foreign, "policy").generated = vec!["policy_exports.gen.c".to_string()];
    let got = refused_in(&foreign, |r| {
        markers_of(r).objects[0].file = "policy_exports.gen.o".to_string();
    });
    assert!(
        got.contains(
            "fact export_markers of unit demo/x has the markers of arch in policy_exports.gen.o, which is not the object of a .gen.c file that generate added to arch"
        ),
        "{got}"
    );
    let mut bare = native_context();
    object_in(&mut bare, "arch").generated.clear();
    let got = refused_in(&bare, |_| {});
    assert!(
        got.contains(
            "fact export_markers of unit demo/x has no markers of arch, which has native exports or glue"
        ),
        "{got}"
    );
    let got = refused_in(&bare, |r| {
        let marked = ObjectMarkers {
            object: "arch".to_string(),
            kind: Generated::Native,
            file: "arch_exports.gen.o".to_string(),
            names: Vec::new(),
        };
        markers_of(r).objects.push(marked);
    });
    assert!(
        got.contains(
            "has the markers of arch in arch_exports.gen.o, which is not the object of a .gen.c file that generate added to arch"
        ),
        "{got}"
    );
    let both = export_context(
        &NATIVE_OBJECTS,
        &[
            ("arch", &["arch/main.rs", "ffi/scmi.c"], true, false),
            ("policy", &["policy/main.rs"], true, false),
        ],
    );
    reconciled_in(&both, |_| {}).unwrap();
    let got = refused_in(&both, |r| {
        markers_of(r).objects[1].file = "arch_exports.gen.o".to_string();
    });
    assert!(
        got.contains(
            "fact export_markers of unit demo/x has the markers of arch and policy both in arch_exports.gen.o"
        ),
        "{got}"
    );
    // A generated unit below a directory of the unit is as good as one at
    // its top when generate added it to the object.
    let mut nested = native_context();
    object_in(&mut nested, "arch").generated = vec!["sub/arch_exports.gen.c".to_string()];
    reconciled_in(&nested, |r| {
        markers_of(r).objects[0].file = "sub/arch_exports.gen.o".to_string();
    })
    .unwrap();
    let glue = glue_context();
    reconciled_in(&glue, |_| {}).unwrap();
    // The Rust root of a glue object was copied, also when the plugin
    // could not read it and its gate failed.
    let mut leafless = glue_context();
    leafless.units[0].objects.retain(|o| o != "leaf.o");
    let got = refused_in(&leafless, |r| {
        let gate = built(r)
            .gates
            .iter_mut()
            .find(|g| g.gate == "export-records")
            .unwrap();
        gate.failure = Some(Failure {
            kind: FailureKind::Unreadable,
            chain: vec!["cannot read leaf.o".to_string()],
        });
        built(r).facts.export_records = Some(Fact::Unreadable {
            chain: vec!["cannot read leaf.o".to_string()],
        });
    });
    assert!(
        got.contains(
            "the build description of unit demo/x has the Rust root leaf.rs of object g, but lunar did not copy its object leaf.o"
        ),
        "{got}"
    );
    // A copied generated unit that generate did not add to the object.
    let mut traced = glue_context();
    traced.units[0]
        .objects
        .push("lunar_traces.gen.o".to_string());
    let untraced = "has the markers of g in lunar_traces.gen.o, which is not the object of a .gen.c file that generate added to g";
    let got = refused_in(&traced, |r| {
        markers_of(r).objects[0].file = "lunar_traces.gen.o".to_string();
    });
    assert!(got.contains(untraced), "{got}");
    let got = refused_in(&traced, |r| {
        let mut extra = markers_of(r).objects[0].clone();
        extra.file = "lunar_traces.gen.o".to_string();
        markers_of(r).objects.push(extra);
    });
    assert!(got.contains(untraced), "{got}");
    // A glue object that generate added the trace unit to as well has the
    // markers of both, each once, as glue markers.
    object_in(&mut traced, "g")
        .generated
        .push("lunar_traces.gen.c".to_string());
    let output = reconciled_in(&traced, |_| {}).unwrap();
    let files: Vec<(&str, Generated)> = match &output.units["demo/x"].facts.export_markers {
        Some(Fact::Complete { value }) => value
            .objects
            .iter()
            .map(|m| (m.file.as_str(), m.kind))
            .collect(),
        _ => unreachable!("clean answers complete facts"),
    };
    assert_eq!(
        files,
        [
            ("g_glue.gen.o", Generated::Glue),
            ("lunar_traces.gen.o", Generated::Glue),
        ]
    );
    for (change, expected) in [
        (
            Box::new(|r: &mut InspectResult| {
                markers_of(r)
                    .objects
                    .retain(|m| m.file == "lunar_traces.gen.o");
            }) as Change,
            "fact export_markers of unit demo/x has no markers of g in g_glue.gen.o, the object of a .gen.c file that generate added to it",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                markers_of(r).objects.retain(|m| m.file == "g_glue.gen.o");
            }),
            "fact export_markers of unit demo/x has no markers of g in lunar_traces.gen.o, the object of a .gen.c file that generate added to it",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let again = markers_of(r).objects[1].clone();
                markers_of(r).objects.push(again);
            }),
            "fact export_markers of unit demo/x has the markers of g in lunar_traces.gen.o twice",
        ),
        (
            Box::new(|r: &mut InspectResult| markers_of(r).objects[1].kind = Generated::Native),
            "fact export_markers of unit demo/x has native export markers of g, which is a glue object",
        ),
    ] {
        let got = refused_in(&traced, change);
        assert!(got.contains(expected), "{expected}: {got}");
    }
    for (change, expected) in [
        (
            Box::new(|r: &mut InspectResult| readings_of(r).owners.clear()) as Change,
            "fact glue_kcfi of unit demo/x has no readings of the glue object g",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let mut extra = readings_of(r).owners[0].clone();
                extra.owner = "h".to_string();
                readings_of(r).owners.push(extra);
            }),
            "fact glue_kcfi of unit demo/x has readings of h, which is not a glue object",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                let again = readings_of(r).owners[0].clone();
                readings_of(r).owners.push(again);
            }),
            "fact glue_kcfi of unit demo/x has the readings of g twice",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                records_of(r).objects = vec!["leaf.o".to_string()];
            }),
            "fact export_records of unit demo/x lists the objects [leaf.o], but the Rust roots of the unit are in []",
        ),
        (
            Box::new(|r: &mut InspectResult| markers_of(r).objects[0].kind = Generated::Native),
            "has native export markers of g, which is a glue object",
        ),
        (
            Box::new(|r: &mut InspectResult| {
                readings_of(r).owners[0].names = vec!["f\r".to_string()];
            }),
            "a name of fact glue_kcfi of unit demo/x",
        ),
    ] {
        let err = reconciled_in(&glue, change).expect_err(expected);
        assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
        let got = format!("{err:#}");
        assert!(got.contains(expected), "{expected}: {got}");
    }
    // A gate that failed has its facts unreadable.
    let output = reconciled_in(&glue, |r| {
        let gate = built(r)
            .gates
            .iter_mut()
            .find(|g| g.gate == "export-records")
            .unwrap();
        gate.failure = Some(Failure {
            kind: FailureKind::Unreadable,
            chain: vec!["cannot read leaf.o".to_string()],
        });
        built(r).facts.glue_kcfi = Some(Fact::Unreadable {
            chain: vec!["cannot read leaf.o".to_string()],
        });
    })
    .unwrap();
    assert!(matches!(
        output.units["demo/x"].gate("export-records"),
        Some(GateOutcome::Failure(_))
    ));
}
