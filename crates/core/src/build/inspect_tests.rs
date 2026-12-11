// SPDX-License-Identifier: Apache-2.0
//! Guards of the object checks of a build: what lunar copies and hands to
//! dwarfdump, the marker scan and the object format, and the judgments of
//! what the plugin reports.

use std::cell::RefCell;

use lunar_plugin_api::inspect::{
    ByValueUse, ByValueUses, InspectFinding, InspectResult, LegacyEntry, ObjectSlots, SlotRecords,
    ValueType,
};
use lunar_plugin_api::{FailureKind, inspect::InspectGate};

use super::*;
use crate::infra::error::error_report;
use crate::kmi::markers::tests::{image_with, object_for, object_with};
use crate::plugin::inspect::StaticInspect;
use crate::plugin::inspect::tests::{clean, lunar_gates};
use crate::plugin::inspect_table::{Markers, ObjectMarkers, Symbols};

/// The `[inspect]` of the vendor plugin, cut to what the tests use.
fn table() -> InspectTable {
    InspectTable {
        dwarf: Symbols {
            symbols: vec!["lunar_rust_vh_".to_string()],
        },
        markers: Markers {
            objects: ObjectMarkers {
                sections: vec![
                    ".rodata..lunar_kcfi".to_string(),
                    ".lunar_symbol_get_allow".to_string(),
                ],
                symbols: vec!["lunar_rust_vh_".to_string(), "lunar_hook.".to_string()],
            },
            image: Symbols {
                symbols: vec!["__start___lunar_symbol_get_allow".to_string()],
            },
        },
    }
}

/// A build output in a new directory: `vmlinux` and the objects `objects`
/// (path below `out`, bytes).
fn out(name: &str, objects: &[(&str, Vec<u8>)], vmlinux: Vec<u8>) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp")
        .join(format!("build-inspect-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let out = root.join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("vmlinux"), vmlinux).unwrap();
    for (path, data) in objects {
        let path = out.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    root
}

fn unit(root: &Path, id: &str, inside: bool) -> Unit {
    Unit {
        id: id.to_string(),
        base: root.join("out"),
        relative: PathBuf::from("lunar").join(id),
        vendor: "other".to_string(),
        inside: inside.then(InspectBuild::default),
        provider: false,
    }
}

fn plain() -> Vec<u8> {
    object_with(&[".rodata.str1.1"], &["helper"], &["printk"])
}

fn bridge() -> Vec<u8> {
    object_with(&[".rodata..lunar_kcfi"], &["lunar_rust_vh_probe_x"], &[])
}

fn no_dwarf(_: &Path, _: &str) -> Result<String> {
    panic!("no object here is selected for its DWARF text")
}

/// Runs the builtin call of `units` with `inspector`.
fn run_with(inspector: &Inspector, root: &Path, units: &[Unit]) -> Result<Inspection> {
    run(
        inspector,
        InspectMode::Builtin,
        units,
        &root.join("out"),
        true,
        Some(&crate::build::rust_runtime::lunar()),
        &mut no_dwarf,
    )
}

fn source(root: &Path) -> StaticInspect<impl Fn(&InspectContext, &Path) -> InspectResult + use<>> {
    StaticInspect::new(lunar_gates(), table(), root.join("runs"), |context, _| {
        clean(context, &lunar_gates())
    })
}

// `dwarfdump` reads the copy below the input directory,
// never the object the build wrote; only a `.o` with a `dwarf` prefix is
// selected, and its text reaches the plugin.
#[test]
fn dwarfdump_reads_the_copy_of_a_selected_object() {
    let root = out(
        "dwarf",
        &[
            ("lunar/demo/x/bridge.o", bridge()),
            ("lunar/demo/x/sub/plain.o", plain()),
            ("lunar/demo/x/demo.ko", bridge()),
        ],
        plain(),
    );
    let source = source(&root);
    let seen = RefCell::new(Vec::new());
    let mut dwarfdump = |copy: &Path, tag: &str| {
        seen.borrow_mut()
            .push((copy.to_path_buf(), tag.to_string()));
        assert_eq!(fs::read(copy).unwrap(), bridge());
        Ok("DW_TAG_compile_unit\n".to_string())
    };
    let inspection = run(
        &Inspector::Plugin(&source),
        InspectMode::Builtin,
        &[unit(&root, "demo/x", true)],
        &root.join("out"),
        true,
        Some(&crate::build::rust_runtime::lunar()),
        &mut dwarfdump,
    )
    .unwrap();
    let seen = seen.into_inner();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let (copy, tag) = &seen[0];
    assert_eq!(tag, "signature-demo-x-0");
    assert!(
        copy.starts_with(root.join("runs/0/in")),
        "{}",
        copy.display()
    );
    assert_ne!(copy, &root.join("out/lunar/demo/x/bridge.o"));
    let asked = source.asked.borrow();
    let built = &asked[0].units[0];
    assert_eq!(built.objects, ["bridge.o", "demo.ko", "sub/plain.o"]);
    assert_eq!(built.dwarf.len(), 1);
    assert_eq!(built.dwarf[0].object, "bridge.o");
    assert_eq!(
        fs::read_to_string(root.join("runs/0/in").join(&built.dwarf[0].text)).unwrap(),
        "DW_TAG_compile_unit\n"
    );
    assert_eq!(asked[0].units[1].id, IMAGE);
    assert_eq!(asked[0].vmlinux, "kernel/vmlinux");
    // The count of build.json is the objects the reconciled answer covers.
    let unit = inspection.unit("demo/x").unwrap();
    assert_eq!(
        signature(unit, "demo/x", &signature::Aggregates::new()).unwrap(),
        1
    );
    let _ = fs::remove_dir_all(&root);
}

// An answer that omits a requested unit fails the build's inspect hook.
#[test]
fn an_answer_without_a_unit_fails_the_hook() {
    let root = out("missing", &[("lunar/demo/x/a.o", plain())], plain());
    let source = StaticInspect::new(lunar_gates(), table(), root.join("runs"), |context, _| {
        let mut result = clean(context, &lunar_gates());
        result.units.remove(0);
        result
    });
    let err = run_with(
        &Inspector::Plugin(&source),
        &root,
        &[unit(&root, "demo/x", true)],
    )
    .unwrap_err();
    assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
    let _ = fs::remove_dir_all(&root);
}

// A runtime marker in an out-of-scope object gives `E-VENDOR`. The
// plugin is not asked about it.
#[test]
fn an_object_with_a_marker_outside_the_scope_is_e_vendor() {
    let root = out("vendor", &[("lunar/other/x/a.o", bridge())], plain());
    let source = source(&root);
    let err = run_with(
        &Inspector::Plugin(&source),
        &root,
        &[unit(&root, "other/x", false)],
    )
    .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.starts_with("E-VENDOR other/x: "), "{text}");
    assert!(
        text.contains("carries runtime records (section .rodata..lunar_kcfi, symbol lunar_rust_vh_probe_x), but vendor other does not require lunar directly"),
        "{text}"
    );
    assert!(source.asked.borrow().is_empty());
    // A plain C object outside the scope passes; the plugin reads only the
    // image.
    let root = out("vendor-plain", &[("lunar/other/x/a.o", plain())], plain());
    let source = self::source(&root);
    run_with(
        &Inspector::Plugin(&source),
        &root,
        &[unit(&root, "other/x", false)],
    )
    .unwrap();
    assert_eq!(source.asked.borrow()[0].units.len(), 1);
    let _ = fs::remove_dir_all(&root);
}

// Without the plugin, a marker in any object or in `vmlinux`
// is E-PROV; a plain C object and a plain image have none.
#[test]
fn without_the_plugin_a_marker_is_e_prov() {
    let table = table();
    let root = out("prov-object", &[("lunar/core/x/a.o", bridge())], plain());
    let err = run_with(
        &Inspector::Markers(&table),
        &root,
        &[unit(&root, "core/x", false)],
    )
    .unwrap_err();
    assert!(format!("{err:#}").starts_with("E-PROV core/x: "), "{err:#}");
    // The boundaries of the list are linker-script symbols (`STT_NOTYPE`,
    // size 0); an orphan output section of the list has neither.
    for (name, image, hit) in [
        (
            "prov-image",
            image_with(&[], &["__start___lunar_symbol_get_allow"]),
            "symbol __start___lunar_symbol_get_allow",
        ),
        (
            "prov-orphan",
            image_with(&[".lunar_symbol_get_allow"], &[]),
            "section .lunar_symbol_get_allow",
        ),
    ] {
        let root = out(name, &[("lunar/core/x/a.o", plain())], image);
        let err = run_with(
            &Inspector::Markers(&table),
            &root,
            &[unit(&root, "core/x", false)],
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.starts_with("E-PROV "), "{text}");
        assert!(
            text.contains(&format!("vmlinux carries runtime records ({hit})")),
            "{text}"
        );
    }
    let root = out("prov-plain", &[("lunar/core/x/a.o", plain())], plain());
    let inspection = run_with(
        &Inspector::Markers(&table),
        &root,
        &[unit(&root, "core/x", false)],
    )
    .unwrap();
    assert!(inspection.output.is_none());
    // Without a runtime nothing is looked for.
    let root = out("nobody", &[("lunar/core/x/a.o", bridge())], bridge());
    run_with(&Inspector::Nobody, &root, &[unit(&root, "core/x", false)]).unwrap();
    let _ = fs::remove_dir_all(&root);
}

// Every object of every unit must be a little-endian 64-bit arm64
// ELF file, in scope or not, with or without a runtime.
#[test]
fn an_object_of_another_format_fails_in_and_out_of_scope() {
    let x86 = object_for(
        object::Architecture::X86_64,
        object::Endianness::Little,
        &[],
        &["f"],
        &[],
    );
    for (name, data) in [("x86", x86), ("text", b"not an object".to_vec())] {
        let root = out(
            &format!("format-{name}"),
            &[("lunar/core/x/a.o", data)],
            plain(),
        );
        let table = table();
        let source = source(&root);
        for (inspector, inside) in [
            (Inspector::Nobody, false),
            (Inspector::Markers(&table), false),
            (Inspector::Plugin(&source), false),
            (Inspector::Plugin(&source), true),
        ] {
            let err = run_with(&inspector, &root, &[unit(&root, "core/x", inside)]).unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.starts_with("feature core/x kCFI hook gate: ")
                    && text.contains("kCFI inventory requires"),
                "{text}"
            );
            assert_eq!(error_report(&err).at.as_deref(), Some("core/x"));
        }
        let _ = fs::remove_dir_all(&root);
    }
}

// The image must also be a little-endian 64-bit arm64 ELF file,
// checked before the plugin runs (on its copy) and before lunar scans it
// for markers.
#[test]
fn an_image_of_another_format_fails_before_the_plugin_runs() {
    let x86 = object_for(
        object::Architecture::X86_64,
        object::Endianness::Little,
        &[],
        &["f"],
        &[],
    );
    let root = out("image-format", &[("lunar/core/x/a.o", plain())], x86);
    let table = table();
    let source = source(&root);
    for (inspector, inside) in [
        (Inspector::Markers(&table), false),
        (Inspector::Plugin(&source), false),
        (Inspector::Plugin(&source), true),
    ] {
        let err = run_with(&inspector, &root, &[unit(&root, "core/x", inside)]).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.ends_with("out/vmlinux: kCFI inventory requires little-endian arm64"),
            "{text}"
        );
    }
    assert!(source.asked.borrow().is_empty());
    let _ = fs::remove_dir_all(&root);
}

/// A reconciled built unit with `change` made to its clean answer.
fn answered(
    change: impl FnOnce(&mut lunar_plugin_api::inspect::InspectUnitResult),
) -> UnitInspection {
    let context = InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        gates: lunar_gates().into_iter().map(|g| g.id).collect(),
        vmlinux: "kernel/vmlinux".to_string(),
        units: vec![
            InspectUnit {
                id: "demo/x".to_string(),
                objects: vec!["a.o".to_string(), "child/b.o".to_string()],
                dwarf: vec![DwarfText {
                    object: "a.o".to_string(),
                    text: "dwarf/0/a.o.txt".to_string(),
                }],
                ..InspectUnit::default()
            },
            InspectUnit {
                id: IMAGE.to_string(),
                kind: UnitKind::Image,
                ..InspectUnit::default()
            },
        ],
        ..InspectContext::default()
    };
    let mut result = clean(&context, &lunar_gates());
    change(&mut result.units[0]);
    let mut output = crate::plugin::inspect::reconcile(&lunar_gates(), &context, result, &|why| {
        anyhow!("{why}")
    })
    .unwrap();
    output.units.remove("demo/x").unwrap()
}

fn struct_named(name: &str, bytes: u64) -> ValueType {
    ValueType {
        kind: ValueKind::Struct,
        name: name.to_string(),
        bytes: Some(bytes),
    }
}

fn by_value(call: CallKind, c: ValueType, rust: ValueType) -> UnitInspection {
    answered(|unit| {
        unit.facts.by_value_uses = Some(Fact::Complete {
            value: ByValueUses {
                objects: vec!["a.o".to_string()],
                uses: vec![ByValueUse {
                    call,
                    at: "hook x parameter 2".to_string(),
                    c,
                    rust,
                    c_text: "C".to_string(),
                    rust_text: "R".to_string(),
                }],
            },
        });
    })
}

// Guard: a by-value aggregate passes only in a direct call of two structs
// of one name and size whose size lunar approves.
#[test]
fn a_by_value_aggregate_passes_only_direct_and_approved() {
    let approved: signature::Aggregates = [("demo_pair".to_string(), 16)].into();
    let direct = by_value(
        CallKind::Direct,
        struct_named("demo_pair", 16),
        struct_named("demo::ffi::demo_pair", 16),
    );
    // The count is the objects whose DWARF text the gate read.
    assert_eq!(signature(&direct, "demo/x", &approved).unwrap(), 1);
    // A built-in kernel struct needs no entry.
    let cpumask = by_value(
        CallKind::Direct,
        struct_named("cpumask", 8),
        struct_named("cpumask", 8),
    );
    signature(&cpumask, "demo/x", &signature::Aggregates::new()).unwrap();
    for (case, unit, sizes) in [
        (
            "callback",
            by_value(
                CallKind::Indirect,
                struct_named("demo_pair", 16),
                struct_named("demo_pair", 16),
            ),
            approved.clone(),
        ),
        (
            "unapproved",
            by_value(
                CallKind::Direct,
                struct_named("demo_pair", 16),
                struct_named("demo_pair", 16),
            ),
            signature::Aggregates::new(),
        ),
        (
            "other size",
            by_value(
                CallKind::Direct,
                struct_named("demo_pair", 16),
                struct_named("demo_pair", 16),
            ),
            [("demo_pair".to_string(), 8)].into(),
        ),
        (
            "other name",
            by_value(
                CallKind::Direct,
                struct_named("demo_pair", 16),
                struct_named("other", 16),
            ),
            approved.clone(),
        ),
    ] {
        let err = signature(&unit, "demo/x", &sizes).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "feature demo/x C/Rust signature check failed: hook x parameter 2: unsupported by-value aggregate: C C, Rust R",
            "{case}"
        );
        let report = error_report(&err);
        assert_eq!(report.code, "kmi.signature_mismatch", "{case}");
        assert_eq!(report.at.as_deref(), Some("demo/x"));
        assert_eq!(report.next, ["lunar explain demo/x"]);
    }
}

fn finding(gate: &str, code: &str, message: &str) -> UnitInspection {
    let (gate, code, message) = (gate.to_string(), code.to_string(), message.to_string());
    answered(move |unit| {
        let found = unit.gates.iter_mut().find(|g| g.gate == gate).unwrap();
        found.findings.push(InspectFinding {
            code,
            message,
            ..InspectFinding::default()
        });
    })
}

fn failure(gate: &str, chain: &[&str]) -> UnitInspection {
    let (gate, chain): (String, Vec<String>) = (
        gate.to_string(),
        chain.iter().map(|s| s.to_string()).collect(),
    );
    answered(move |unit| {
        *unit.gates.iter_mut().find(|g| g.gate == gate).unwrap() = InspectGate {
            gate: gate.clone(),
            findings: Vec::new(),
            failure: Some(Failure {
                kind: FailureKind::Malformed,
                chain: chain.clone(),
            }),
        };
        fn unreadable<T>(chain: &[String]) -> Fact<T> {
            Fact::Unreadable {
                chain: chain.to_vec(),
            }
        }
        match gate.as_str() {
            "hooks" => unit.facts.kcfi = Some(unreadable(&chain)),
            "slot-records" => unit.facts.slot_records = Some(unreadable(&chain)),
            "export-records" => unit.facts.export_records = Some(unreadable(&chain)),
            _ => unit.facts.by_value_uses = Some(unreadable(&chain)),
        }
    })
}

// The envelopes of today's gates: findings with their codes at the
// feature, failures as runtime.failed with the plugin's chain.
#[test]
fn findings_and_failures_keep_the_envelopes_of_the_gates() {
    let dir = Path::new("/out/lunar/demo/x");
    let err = signature(
        &finding(
            "signature",
            "kmi.signature_mismatch",
            "hook x: parameter 1 differs",
        ),
        "demo/x",
        &signature::Aggregates::new(),
    )
    .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "feature demo/x C/Rust signature check failed: hook x: parameter 1 differs"
    );
    assert_eq!(error_report(&err).code, "kmi.signature_mismatch");
    let err = hooks(
        &finding(
            "hooks",
            "kmi.kcfi_mismatch",
            "feature demo/x kCFI hook gate: a.o: mismatch",
        ),
        "demo/x",
        dir,
    )
    .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "feature demo/x kCFI hook gate: a.o: mismatch"
    );
    let report = error_report(&err);
    assert_eq!(report.code, "kmi.kcfi_mismatch");
    assert_eq!(report.at.as_deref(), Some("demo/x"));
    assert_eq!(report.next, ["lunar explain demo/x"]);
    let err = hooks(
        &failure(
            "hooks",
            &["feature demo/x kCFI hook gate", "a.o: truncated"],
        ),
        "demo/x",
        dir,
    )
    .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "feature demo/x kCFI hook gate: a.o: truncated"
    );
    let report = error_report(&err);
    assert_eq!(report.code, "runtime.failed");
    assert_eq!(report.at.as_deref(), Some("demo/x"));
    let err = signature(
        &failure("signature", &["signature check of a.o", "no DWARF"]),
        "demo/x",
        &signature::Aggregates::new(),
    )
    .unwrap_err();
    assert_eq!(format!("{err:#}"), "signature check of a.o: no DWARF");
    assert_eq!(error_report(&err).code, "runtime.failed");
    let err = slots(
        &failure(
            "slot-records",
            &[
                "demo/x: cannot read the slot records of a.o",
                "unterminated",
            ],
        ),
        "demo/x",
        &[],
        None,
    )
    .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "demo/x: cannot read the slot records of a.o: unterminated"
    );
}

/// The lock row's inspect gates with codes on the slot and list gates and
/// an `extra` gate lunar does not judge.
fn gates_with_codes() -> Vec<crate::plugin::gates::Gate> {
    let mut gates = lunar_gates();
    for gate in &mut gates {
        if gate.id == "slot-records" || gate.id == "legacy-list" {
            gate.codes = vec!["E-RUST".to_string()];
        }
    }
    gates.push(crate::plugin::gates::Gate {
        id: "extra".to_string(),
        codes: vec!["E-RUST".to_string()],
        units: "built".to_string(),
    });
    gates
}

/// The reconciled answer of [`gates_with_codes`] for a built unit and the
/// image, each with `change` made to its clean answer.
fn answered_with_codes(
    change: impl Fn(&mut lunar_plugin_api::inspect::InspectUnitResult),
) -> InspectOutput {
    let gates = gates_with_codes();
    let context = InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        gates: gates.iter().map(|g| g.id.clone()).collect(),
        vmlinux: "kernel/vmlinux".to_string(),
        units: vec![
            InspectUnit {
                id: "demo/x".to_string(),
                objects: vec!["a.o".to_string()],
                ..InspectUnit::default()
            },
            InspectUnit {
                id: IMAGE.to_string(),
                kind: UnitKind::Image,
                ..InspectUnit::default()
            },
        ],
        ..InspectContext::default()
    };
    let mut result = clean(&context, &gates);
    for unit in &mut result.units {
        change(unit);
    }
    crate::plugin::inspect::reconcile(&gates, &context, result, &|why| anyhow!("{why}")).unwrap()
}

// Every finding and failure of an inspect gate fails the
// build: those of the slot and list gates, which lunar judges on their
// facts, and those of a gate it does not judge by name.
#[test]
fn a_finding_or_failure_of_any_gate_fails_the_build() {
    let found = |gate: &'static str| {
        move |unit: &mut lunar_plugin_api::inspect::InspectUnitResult| {
            if let Some(entry) = unit.gates.iter_mut().find(|g| g.gate == gate) {
                entry.findings.push(InspectFinding {
                    code: "E-RUST".to_string(),
                    object: (unit.id == "demo/x").then(|| "a.o".to_string()),
                    message: "found".to_string(),
                });
            }
        }
    };
    let clean = answered_with_codes(|_| {});
    slots(&clean.units["demo/x"], "demo/x", &[], None).unwrap();
    unjudged(&clean.units["demo/x"], "demo/x").unwrap();
    assert_eq!(legacy(clean.units.get(IMAGE)).unwrap(), None);
    let output = answered_with_codes(found("slot-records"));
    let err = slots(&output.units["demo/x"], "demo/x", &[], None).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "demo/x: inspect gate slot-records failed: E-RUST demo/x: a.o: found"
    );
    assert_eq!(error_report(&err).at.as_deref(), Some("demo/x"));
    let output = answered_with_codes(found("legacy-list"));
    let err = legacy(output.units.get(IMAGE)).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "vmlinux: inspect gate legacy-list failed: E-RUST vmlinux: found"
    );
    let output = answered_with_codes(found("extra"));
    let err = unjudged(&output.units["demo/x"], "demo/x").unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "demo/x: inspect gate extra failed: E-RUST demo/x: a.o: found"
    );
    let output = answered_with_codes(|unit| {
        if let Some(entry) = unit.gates.iter_mut().find(|g| g.gate == "extra") {
            entry.failure = Some(Failure {
                kind: FailureKind::Internal,
                chain: vec!["extra gate".to_string(), "crashed".to_string()],
            });
        }
    });
    let err = unjudged(&output.units["demo/x"], "demo/x").unwrap_err();
    assert_eq!(format!("{err:#}"), "extra gate: crashed");
    assert_eq!(error_report(&err).at.as_deref(), Some("demo/x"));
}

// Guard: a slot that a nested feature's object records counts for the
// unit's feature, as before, and must be declared there.
#[test]
fn slots_of_nested_objects_are_judged_against_the_unit_feature() {
    let unit = answered(|unit| {
        unit.facts.slot_records = Some(Fact::Complete {
            value: SlotRecords {
                objects: vec![ObjectSlots {
                    object: "child/b.o".to_string(),
                    records: vec!["task_struct.android_oem_data1[5]".to_string()],
                }],
            },
        });
    });
    let declared = vec!["task_struct.android_oem_data1[5]".to_string()];
    assert_eq!(slots(&unit, "demo/x", &declared, None).unwrap(), 1);
    let err = slots(&unit, "demo/x", &[], None).unwrap_err();
    assert!(
        format!("{err:#}").contains("E-SLOT-UNDECLARED demo/x/manifest.toml: child/b.o use task_struct.android_oem_data1[5], which [kmi] slots does not list"),
        "{err:#}"
    );
}

#[test]
fn the_legacy_list_comes_from_the_image_unit_or_is_absent() {
    assert_eq!(legacy(None).unwrap(), None);
    let context = InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        gates: lunar_gates().into_iter().map(|g| g.id).collect(),
        units: vec![InspectUnit {
            id: IMAGE.to_string(),
            kind: UnitKind::Image,
            ..InspectUnit::default()
        }],
        ..InspectContext::default()
    };
    let mut result = clean(&context, &lunar_gates());
    result.units[0].facts.legacy = Some(Fact::Complete {
        value: LegacyList::Present {
            entries: vec![LegacyEntry {
                symbol: "f".to_string(),
                module: "m".to_string(),
            }],
        },
    });
    let output = crate::plugin::inspect::reconcile(&lunar_gates(), &context, result, &|why| {
        anyhow!("{why}")
    })
    .unwrap();
    let found = legacy(output.units.get(IMAGE)).unwrap().unwrap();
    assert_eq!(
        (found[0].symbol.as_str(), found[0].module.as_str()),
        ("f", "m")
    );
}

// A contributor outside the runtime's scope may not put its
// objects into a host in the scope, whose objects the plugin reads.
#[test]
fn a_contributor_outside_the_scope_of_a_host_in_it_is_e_vendor() {
    let units = crate::kmi::scan::Units {
        runtime: Some(crate::build::rust_runtime::lunar()),
        inside: [
            ("core/host".to_string(), "lunar".to_string()),
            ("core/in".to_string(), "lunar".to_string()),
        ]
        .into(),
        outside: [
            ("oem/x".to_string(), "lunar-x".to_string()),
            ("oem/host".to_string(), "lunar-x".to_string()),
        ]
        .into(),
    };
    let err = contributors_in_scope([("core/in", "core/host"), ("oem/x", "core/host")], &units)
        .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "E-VENDOR oem/x: contributes objects to core/host, which is in the Rust runtime's scope, so the provider's plugin reads them, but vendor lunar-x does not require lunar directly; a vendor that uses the lunar crate requires the provider's vendor directly"
    );
    assert_eq!(error_report(&err).exit_code, 4);
    // In scope, or to a host outside it, or without a runtime: nothing to
    // refuse.
    contributors_in_scope([("core/in", "core/host"), ("oem/x", "oem/host")], &units).unwrap();
    let without = crate::kmi::scan::Units {
        runtime: None,
        ..units.clone()
    };
    contributors_in_scope([("oem/x", "core/host")], &without).unwrap();
    // Guard: the message names the runtime by its first crate.
    let mut runtime = crate::build::rust_runtime::lunar();
    runtime.declared.crates = vec!["rt".to_string()];
    let rt = crate::kmi::scan::Units {
        runtime: Some(runtime),
        ..units.clone()
    };
    let err = contributors_in_scope([("oem/x", "core/host")], &rt).unwrap_err();
    assert!(
        format!("{err:#}")
            .ends_with("a vendor that uses the rt crate requires the provider's vendor directly"),
        "{err:#}"
    );
}

#[test]
fn a_unit_that_must_have_objects_has_some() {
    let err = require_objects("demo/x", &[], Path::new("/out/lunar/demo/x"), true).unwrap_err();
    assert_eq!(
        err.to_string(),
        "demo/x: no objects found for Rust kCFI hook gate in /out/lunar/demo/x"
    );
    require_objects("demo/x", &[], Path::new("/x"), false).unwrap();
    require_objects("demo/x", &["a.o".to_string()], Path::new("/x"), true).unwrap();
}

// Guard: a unit that the call handed to the plugin reaches the export gate
// with the plugin's export facts and the failure of its gate, or as an
// error without them; a unit not handed has none (complete and empty).
#[test]
fn a_handed_unit_without_an_answer_has_no_export_facts() {
    let mut inspection = Inspection::default();
    assert!(inspection.export_facts("demo/x").unwrap().is_none());
    inspection.handed.insert("demo/x".to_string());
    let err = inspection.export_facts("demo/x").unwrap_err();
    assert_eq!(format!("{err:#}"), "lunar bug: no export facts of demo/x");
    assert_eq!(error_report(&err).at.as_deref(), Some("demo/x"));
    let failed = failure("export-records", &["cannot read a.o"]);
    inspection.output = Some(InspectOutput {
        units: [("demo/x".to_string(), failed)].into(),
    });
    let facts = inspection.export_facts("demo/x").unwrap().unwrap();
    assert_eq!(
        facts.failure.map(|f| f.chain.as_slice()),
        Some(&["cannot read a.o".to_string()][..])
    );
    assert!(matches!(
        facts.facts.export_records,
        Some(Fact::Unreadable { .. })
    ));
    // The call records the units it handed.
    let root = out("handed", &[("lunar/demo/x/a.o", plain())], plain());
    let source = source(&root);
    let inspection = run_with(
        &Inspector::Plugin(&source),
        &root,
        &[unit(&root, "demo/x", true), unit(&root, "other/y", false)],
    )
    .unwrap();
    assert_eq!(inspection.handed.iter().collect::<Vec<_>>(), ["demo/x"]);
    assert!(inspection.export_facts("demo/x").unwrap().is_some());
    assert!(inspection.export_facts("other/y").unwrap().is_none());
    let _ = fs::remove_dir_all(&root);
}
