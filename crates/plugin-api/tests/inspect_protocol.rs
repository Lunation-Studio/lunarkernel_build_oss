// SPDX-License-Identifier: Apache-2.0
//! The inspect protocol goldens: the vendor plugin `lunar-rust` keeps the
//! same two files byte for byte and reads them with its copy of the types.

use std::path::{Path, PathBuf};

use lunar_plugin_api::facts::{ExportSignature, ParamDefault, ParamType, RustParam, Typed};
use lunar_plugin_api::generate::{DerivedEntry, GlueEntry};
use lunar_plugin_api::inspect::*;
use lunar_plugin_api::{
    Fact, Failure, FailureKind, HookPlugin, HookRun, ObjectGlue, ScanRuntime, Stage,
};

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn context() -> InspectContext {
    InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        stage: Stage::Inspect,
        plugin: HookPlugin {
            name: "lunar-rust".to_string(),
            version: "1.0.0".to_string(),
            dir: "/lunar/plugin".into(),
            vendor: Some("lunar".to_string()),
        },
        run: HookRun {
            dir: "/lunar/run".into(),
        },
        runtime: ScanRuntime {
            feature: "rust/lunar".to_string(),
            crates: strings(&["lunar", "lunar_core"]),
        },
        mode: InspectMode::Builtin,
        gates: strings(&[
            "hooks",
            "signature",
            "slot-records",
            "legacy-list",
            "export-records",
        ]),
        vmlinux: "kernel/vmlinux".to_string(),
        units: vec![
            InspectUnit {
                id: "demo/sample".to_string(),
                kind: UnitKind::Built,
                dir: "units/0".to_string(),
                objects: strings(&[
                    "sample.o",
                    "sample_exports.gen.o",
                    "sample_main.o",
                    "nested/inner.o",
                ]),
                build: Some(InspectBuild {
                    objects: vec![
                        InspectObject {
                            name: "sample".to_string(),
                            sources: strings(&["sample.c", "sample_main.rs"]),
                            generated: strings(&["sample_exports.gen.c", "lunar_traces.gen.c"]),
                            exports: true,
                            ..InspectObject::default()
                        },
                        InspectObject {
                            name: "glued".to_string(),
                            sources: strings(&["glued.rs"]),
                            generated: strings(&["glued_glue.gen.c"]),
                            glue: true,
                            derived_glue: Some(ObjectGlue {
                                entries: vec![DerivedEntry {
                                    entry: GlueEntry::Export {
                                        prototype: "int glued_get(int level)".to_string(),
                                        gpl: true,
                                        namespace: String::new(),
                                    },
                                    header: Some("include/glued.h".to_string()),
                                    target_header: None,
                                }],
                                helpers: Vec::new(),
                            }),
                            params: vec![RustParam {
                                name: "level".to_string(),
                                kind: Some(ParamType::Int),
                                perm: Some(0o644),
                                default: Some(ParamDefault::Integer(3)),
                                descriptions: strings(&["the level"]),
                                written: "int".to_string(),
                                line: 7,
                                prefix: Some("glued".to_string()),
                                ..RustParam::default()
                            }],
                            ..InspectObject::default()
                        },
                    ],
                }),
                provider: false,
                dwarf: vec![DwarfText {
                    object: "sample_main.o".to_string(),
                    text: "dwarf/0/sample_main.o.txt".to_string(),
                }],
            },
            InspectUnit {
                id: "rust/lunar".to_string(),
                kind: UnitKind::Built,
                dir: "units/1".to_string(),
                objects: Vec::new(),
                build: Some(InspectBuild::default()),
                provider: true,
                dwarf: Vec::new(),
            },
            InspectUnit {
                id: "image".to_string(),
                kind: UnitKind::Image,
                ..InspectUnit::default()
            },
        ],
    }
}

fn use_of(call: CallKind) -> ByValueUse {
    ByValueUse {
        call,
        at: "hook sample parameter 2".to_string(),
        c: ValueType {
            kind: ValueKind::Struct,
            name: "pair".to_string(),
            bytes: Some(8),
        },
        rust: ValueType {
            kind: ValueKind::Struct,
            name: "sample::Pair".to_string(),
            bytes: Some(8),
        },
        c_text: r#"Named { kind: Struct, name: "pair", bytes: Some(8) }"#.to_string(),
        rust_text: r#"Named { kind: Struct, name: "sample::Pair", bytes: Some(8) }"#.to_string(),
    }
}

fn result() -> InspectResult {
    InspectResult {
        schema_version: INSPECT_SCHEMA_VERSION,
        units: vec![
            InspectUnitResult {
                id: "demo/sample".to_string(),
                gates: vec![
                    InspectGate {
                        gate: "hooks".to_string(),
                        findings: vec![InspectFinding {
                            code: "kmi.kcfi_mismatch".to_string(),
                            object: Some("sample_main.o".to_string()),
                            message: "lunar_hook.x: kCFI mismatch: Rust 0x00000001, C y 0x00000002"
                                .to_string(),
                        }],
                        failure: None,
                    },
                    InspectGate {
                        gate: "signature".to_string(),
                        ..InspectGate::default()
                    },
                    InspectGate {
                        gate: "slot-records".to_string(),
                        failure: Some(Failure {
                            kind: FailureKind::Malformed,
                            chain: strings(&[
                                "demo/sample: cannot read the slot records of nested/inner.o",
                                ".rodata.lunar_slots ends in an unterminated record",
                            ]),
                        }),
                        ..InspectGate::default()
                    },
                ],
                facts: InspectFacts {
                    kcfi: Some(Fact::Complete {
                        value: KcfiChecks {
                            probes: strings(&["lunar_hook.x"]),
                        },
                    }),
                    slot_records: Some(Fact::Complete {
                        value: SlotRecords {
                            objects: vec![ObjectSlots {
                                object: "sample_main.o".to_string(),
                                records: strings(&["task_struct.android_oem_data1[9]"]),
                            }],
                        },
                    }),
                    by_value_uses: Some(Fact::Complete {
                        value: ByValueUses {
                            objects: strings(&["sample_main.o"]),
                            uses: vec![use_of(CallKind::Direct), use_of(CallKind::Indirect)],
                        },
                    }),
                    export_records: Some(Fact::Complete {
                        value: ExportRecords {
                            objects: strings(&["sample_main.o"]),
                            records: vec![ExportRecord {
                                object: "sample_main.o".to_string(),
                                name: "sample_get".to_string(),
                                gpl: true,
                                namespace: "LUNAR".to_string(),
                                pin: "0x0000abcd".to_string(),
                                signature: ExportSignature {
                                    params: vec![Typed {
                                        c: Some("struct task_struct *".to_string()),
                                        rust: "& Task".to_string(),
                                    }],
                                    ret: Typed {
                                        c: None,
                                        rust: "i32".to_string(),
                                    },
                                },
                            }],
                        },
                    }),
                    export_markers: Some(Fact::Complete {
                        value: ExportMarkers {
                            objects: vec![
                                ObjectMarkers {
                                    object: "sample".to_string(),
                                    kind: Generated::Native,
                                    file: "sample_exports.gen.o".to_string(),
                                    names: strings(&["sample_get"]),
                                },
                                ObjectMarkers {
                                    object: "sample".to_string(),
                                    kind: Generated::Native,
                                    file: "lunar_traces.gen.o".to_string(),
                                    names: Vec::new(),
                                },
                                ObjectMarkers {
                                    object: "glued".to_string(),
                                    kind: Generated::Glue,
                                    file: "glued_glue.gen.o".to_string(),
                                    names: Vec::new(),
                                },
                            ],
                        },
                    }),
                    glue_kcfi: Some(Fact::Complete {
                        value: GlueKcfi {
                            owners: vec![GlueOwner {
                                owner: "glued".to_string(),
                                names: strings(&["glued_get", "glued_walk"]),
                                indirect: vec![IndirectCall {
                                    name: "glued_walk".to_string(),
                                    targets: strings(&["glued_get"]),
                                }],
                                functions: vec![
                                    GlueFunction {
                                        name: "glued_get".to_string(),
                                        section: ".text".to_string(),
                                        offset: 4,
                                        prefix_hash: Some(0x1234_5678),
                                        calls: Vec::new(),
                                    },
                                    GlueFunction {
                                        name: "glued_walk".to_string(),
                                        section: ".text".to_string(),
                                        offset: 36,
                                        prefix_hash: None,
                                        calls: vec![CheckedCall {
                                            offset: 12,
                                            hash: 0x1234_5678,
                                        }],
                                    },
                                ],
                                branches: vec![Branch {
                                    section: ".text".to_string(),
                                    offset: 48,
                                }],
                            }],
                        },
                    }),
                    legacy: None,
                },
                notes: vec![InspectNote {
                    gate: "hooks".to_string(),
                    object: Some("sample_main.o".to_string()),
                    text: "lunar_hook.x: kCFI 0x00000002 = y PASS".to_string(),
                }],
            },
            InspectUnitResult {
                id: "image".to_string(),
                gates: vec![InspectGate {
                    gate: "legacy-list".to_string(),
                    ..InspectGate::default()
                }],
                facts: InspectFacts {
                    legacy: Some(Fact::Complete {
                        value: LegacyList::Present {
                            entries: vec![
                                LegacyEntry {
                                    symbol: "stock_fn".to_string(),
                                    module: "stock".to_string(),
                                },
                                LegacyEntry {
                                    symbol: "stock_fn".to_string(),
                                    module: "stock".to_string(),
                                },
                            ],
                        },
                    }),
                    ..InspectFacts::default()
                },
                notes: Vec::new(),
            },
            InspectUnitResult {
                id: "rust/lunar".to_string(),
                gates: Vec::new(),
                facts: InspectFacts {
                    kcfi: Some(Fact::Unreadable {
                        chain: strings(&["cannot read units/1/x.o"]),
                    }),
                    slot_records: Some(Fact::Complete {
                        value: SlotRecords::default(),
                    }),
                    by_value_uses: Some(Fact::Complete {
                        value: ByValueUses::default(),
                    }),
                    export_records: Some(Fact::Complete {
                        value: ExportRecords::default(),
                    }),
                    export_markers: Some(Fact::Complete {
                        value: ExportMarkers::default(),
                    }),
                    glue_kcfi: Some(Fact::Unreadable {
                        chain: strings(&["cannot read units/1/x_glue.gen.o"]),
                    }),
                    legacy: Some(Fact::Complete {
                        value: LegacyList::Absent,
                    }),
                },
                notes: Vec::new(),
            },
        ],
    }
}

fn check<T>(name: &str, value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let text = serde_json::to_string_pretty(value).unwrap() + "\n";
    let path = golden(name);
    if std::env::var_os("LUNAR_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &text).unwrap();
    }
    let file = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        file, text,
        "{name} differs; LUNAR_UPDATE_GOLDEN=1 rewrites it"
    );
    assert_eq!(&serde_json::from_str::<T>(&file).unwrap(), value);
}

#[test]
fn the_inspect_context_golden_survives_a_round_trip() {
    check("inspect-context.json", &context());
    let text = std::fs::read_to_string(golden("inspect-context.json")).unwrap();
    assert!(text.contains(r#""stage": "inspect""#), "{text}");
    assert!(text.contains(r#""kind": "image""#), "{text}");
    assert!(text.contains(r#""mode": "builtin""#), "{text}");
}

#[test]
fn the_inspect_result_golden_survives_a_round_trip() {
    check("inspect-result.json", &result());
    let text = std::fs::read_to_string(golden("inspect-result.json")).unwrap();
    assert!(text.contains(r#""list": "present""#), "{text}");
    assert!(text.contains(r#""list": "absent""#), "{text}");
    assert!(text.contains(r#""status": "unreadable""#), "{text}");
    assert!(text.contains(r#""call": "indirect""#), "{text}");
    assert!(text.contains(r#""kind": "glue""#), "{text}");
}

#[test]
fn an_inspect_context_tolerates_unknown_fields() {
    let mut value = serde_json::to_value(context()).unwrap();
    value["later"] = serde_json::json!(true);
    value["units"][0]["later"] = serde_json::json!([]);
    value["units"][0]["build"]["later"] = serde_json::json!(1);
    value["units"][0]["build"]["objects"][0]["later"] = serde_json::json!(1);
    value["units"][0]["dwarf"][0]["later"] = serde_json::json!(1);
    let read: InspectContext = serde_json::from_value(value).unwrap();
    assert_eq!(read, context());
}

#[test]
fn an_inspect_result_rejects_fields_it_does_not_know() {
    let good = serde_json::to_value(result()).unwrap();
    for pointer in [
        "",
        "/units/0",
        "/units/0/gates/0",
        "/units/0/gates/0/findings/0",
        "/units/0/gates/2/failure",
        "/units/0/facts",
        "/units/0/facts/kcfi",
        "/units/0/facts/kcfi/value",
        "/units/0/facts/slot_records/value",
        "/units/0/facts/slot_records/value/objects/0",
        "/units/0/facts/by_value_uses/value",
        "/units/0/facts/by_value_uses/value/uses/0",
        "/units/0/facts/by_value_uses/value/uses/0/c",
        "/units/0/facts/export_records/value",
        "/units/0/facts/export_records/value/records/0",
        "/units/0/facts/export_records/value/records/0/signature",
        "/units/0/facts/export_markers/value",
        "/units/0/facts/export_markers/value/objects/0",
        "/units/0/facts/glue_kcfi/value",
        "/units/0/facts/glue_kcfi/value/owners/0",
        "/units/0/facts/glue_kcfi/value/owners/0/indirect/0",
        "/units/0/facts/glue_kcfi/value/owners/0/functions/1",
        "/units/0/facts/glue_kcfi/value/owners/0/functions/1/calls/0",
        "/units/0/facts/glue_kcfi/value/owners/0/branches/0",
        "/units/0/notes/0",
        "/units/1/facts/legacy/value",
        "/units/1/facts/legacy/value/entries/0",
    ] {
        let mut bad = good.clone();
        bad.pointer_mut(pointer).unwrap()["later"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<InspectResult>(bad).is_err(),
            "an unknown field at {pointer:?} was accepted"
        );
    }
}

#[test]
fn every_fact_kind_of_a_unit_is_required() {
    let complete = result().units[2].facts.clone();
    assert!(
        complete
            .missing(InspectFacts::kinds(UnitKind::Built))
            .is_empty()
    );
    assert!(
        complete
            .missing(InspectFacts::kinds(UnitKind::Image))
            .is_empty()
    );
    let built = result().units[0].facts.clone();
    assert_eq!(
        built.missing(InspectFacts::kinds(UnitKind::Image)),
        ["legacy"]
    );
    let image = result().units[1].facts.clone();
    assert_eq!(
        image.missing(InspectFacts::kinds(UnitKind::Built)),
        [
            "kcfi",
            "slot_records",
            "by_value_uses",
            "export_records",
            "export_markers",
            "glue_kcfi"
        ]
    );
}
