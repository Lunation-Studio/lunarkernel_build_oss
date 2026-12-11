// SPDX-License-Identifier: Apache-2.0
//! The generate protocol goldens: the vendor plugin `lunar-rust` keeps the
//! same two files byte for byte and reads them with its copy of the types.

use std::path::{Path, PathBuf};

use lunar_plugin_api::generate::*;
use lunar_plugin_api::scan::{
    ExportSignature, TraceArgument, TraceEvent, TraceField, TraceFieldKind, Typed,
};
use lunar_plugin_api::{HookPlugin, HookRun, ScanRuntime, Stage};

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn typed(rust: &str) -> Typed {
    Typed {
        c: None,
        rust: rust.to_string(),
    }
}

fn entry(entry: GlueEntry, header: Option<&str>) -> DerivedEntry {
    DerivedEntry {
        entry,
        header: header.map(str::to_string),
        target_header: None,
    }
}

fn helper() -> Helper {
    Helper {
        name: "x_helper".to_string(),
        prototype: "int x_helper(int a)".to_string(),
        header: "x.h".to_string(),
    }
}

fn feature() -> FeatureRequest {
    FeatureRequest {
        objects: vec![
            GenerateObject {
                name: "x".to_string(),
                sources: strings(&["x.c", "x_main.rs"]),
            },
            GenerateObject {
                name: "y".to_string(),
                sources: strings(&["y.rs"]),
            },
        ],
        native: vec![NativeRequest {
            object: "y".to_string(),
            root: "y.rs".to_string(),
            headers: strings(&["linux/sched.h"]),
            exports: vec![NativeExport {
                export: Export {
                    name: "y_get".to_string(),
                    gpl: true,
                    namespace: String::new(),
                    pin: "0x12345678".to_string(),
                    signature: ExportSignature {
                        params: vec![typed("u32")],
                        ret: typed("i32"),
                    },
                    ret: "int".to_string(),
                    params: strings(&["unsigned int"]),
                    rust_args: strings(&["u32"]),
                    rust_ret: "i32".to_string(),
                },
                args: strings(&["n"]),
            }],
            vars: vec![ExportVar {
                symbol: "y_ready".to_string(),
                rust: "bool".to_string(),
                c: "bool".to_string(),
                gpl: false,
                namespace: "Y".to_string(),
                pin: String::new(),
                default: Some("true".to_string()),
            }],
        }],
        glue: vec![GlueRequest {
            object: "x".to_string(),
            glue: ObjectGlue {
                entries: vec![
                    entry(
                        GlueEntry::Export {
                            prototype: "int x_get(int a)".to_string(),
                            gpl: false,
                            namespace: "LUNAR".to_string(),
                        },
                        Some("x.h"),
                    ),
                    entry(
                        GlueEntry::Hook {
                            hook: "android_vh_x".to_string(),
                            prototype: "void x_vh(void *data, int a)".to_string(),
                        },
                        Some("x.h"),
                    ),
                    DerivedEntry {
                        entry: GlueEntry::Callback {
                            prototype: "int x_cb(int a)".to_string(),
                            target: "x_cb_rs".to_string(),
                            args: Some(vec![
                                GlueArg::Parameter("a".to_string()),
                                GlueArg::Integer(-1),
                            ]),
                        },
                        header: Some("x.h".to_string()),
                        target_header: Some("x_rs.h".to_string()),
                    },
                    entry(
                        GlueEntry::Native {
                            prototype: "x_fn_t x_native".to_string(),
                        },
                        Some("x.h"),
                    ),
                    entry(
                        GlueEntry::Trace {
                            event: "x_event".to_string(),
                            prototype: "void rust_do_trace_x_event(int a)".to_string(),
                        },
                        Some("x.h"),
                    ),
                    entry(
                        GlueEntry::Indirect {
                            prototype: "int x_call(int (*cb)(int), int a)".to_string(),
                            args: None,
                            targets: strings(&["x_one", "x_two"]),
                        },
                        Some("x.h"),
                    ),
                    entry(
                        GlueEntry::Srcu {
                            name: "x_srcu".to_string(),
                        },
                        None,
                    ),
                    entry(
                        GlueEntry::AtomicNotifierHead {
                            name: "x_chain".to_string(),
                        },
                        None,
                    ),
                    entry(
                        GlueEntry::PercpuSpinlock {
                            name: "x_lock".to_string(),
                        },
                        None,
                    ),
                    entry(
                        GlueEntry::PercpuRwlock {
                            name: "x_rwlock".to_string(),
                        },
                        None,
                    ),
                    entry(
                        GlueEntry::Declared {
                            data: DataDeclaration {
                                name: "x_window".to_string(),
                                c_type: "unsigned int[2]".to_string(),
                                placement: DataPlacement::ReadMostly,
                            },
                            export: Some(true),
                        },
                        Some("x.h"),
                    ),
                    entry(
                        GlueEntry::Declared {
                            data: DataDeclaration {
                                name: "x_state".to_string(),
                                c_type: "struct x_state".to_string(),
                                placement: DataPlacement::Percpu,
                            },
                            export: None,
                        },
                        Some("x.h"),
                    ),
                ],
                helpers: vec![helper()],
            },
        }],
        helper_header: Some(HelperHeader {
            bindgen_header: "ffi/bindings.h".to_string(),
            helpers: vec![helper()],
        }),
        traces: vec![TraceRequest {
            path: "x_main.rs".to_string(),
            system: TraceSystem {
                name: "x_trace".to_string(),
                headers: strings(&["x.h"]),
                events: vec![TraceEvent {
                    name: "x_event".to_string(),
                    args: vec![TraceArgument {
                        name: "a".to_string(),
                        rust: "i32".to_string(),
                        c: "int".to_string(),
                        raw: "i32".to_string(),
                        readers: vec![],
                    }],
                    fields: vec![
                        TraceField {
                            name: "a".to_string(),
                            source: "a".to_string(),
                            kind: TraceFieldKind::Scalar {
                                ty: "int".to_string(),
                            },
                        },
                        TraceField {
                            name: "comm".to_string(),
                            source: "current->comm".to_string(),
                            kind: TraceFieldKind::Array {
                                ty: "char".to_string(),
                                len: 16,
                            },
                        },
                    ],
                    print: "\"a=%d\", __entry->a".to_string(),
                }],
            },
        }],
    }
}

fn runtime() -> RuntimeRequest {
    let area = |off| ExtArea {
        off,
        size: 8,
        align: 8,
        fork: false,
        exec: false,
        free: false,
        owned: false,
    };
    RuntimeRequest {
        hash: "a0567548012e06ae".to_string(),
        totals: ExtTotals {
            task: ExtTotal { size: 24, align: 8 },
            signal: ExtTotal { size: 8, align: 8 },
            rq: ExtTotal { size: 8, align: 8 },
        },
        features: vec![
            ExtFeature {
                id: "tests/core/ext_builtin".to_string(),
                c_name: "tests_core_ext_builtin".to_string(),
                mode: GenerateMode::Builtin,
                modules: vec![],
                enable: Some("TESTS_CORE_EXT_BUILTIN".to_string()),
                task: Some(ExtArea {
                    size: 16,
                    fork: true,
                    free: true,
                    ..area(0)
                }),
                signal: Some(ExtArea {
                    exec: true,
                    ..area(0)
                }),
                rq: Some(area(0)),
            },
            ExtFeature {
                id: "tests/core/ext_module".to_string(),
                c_name: "tests_core_ext_module".to_string(),
                mode: GenerateMode::Module,
                modules: strings(&["lunar_ext_module"]),
                enable: None,
                task: Some(ExtArea {
                    owned: true,
                    ..area(16)
                }),
                signal: None,
                rq: None,
            },
        ],
        provider_builtin: true,
    }
}

fn context() -> GenerateContext {
    GenerateContext {
        schema_version: GENERATE_SCHEMA_VERSION,
        stage: Stage::Generate,
        plugin: HookPlugin {
            name: "lunar-rust".to_string(),
            version: "1".to_string(),
            dir: PathBuf::from("/lunar/plugin"),
            vendor: Some("lunar".to_string()),
        },
        run: HookRun {
            dir: PathBuf::from("/lunar/run"),
        },
        runtime: ScanRuntime {
            feature: "rust/lunar".to_string(),
            crates: strings(&["lunar", "lunar_core"]),
        },
        marker: "@generated by lunar. Do not edit; run \"lunar build\" to regenerate.".to_string(),
        mode: GenerateMode::Builtin,
        units: vec![
            GenerateUnit {
                id: "core/x".to_string(),
                vendor: "lunar".to_string(),
                request: GenerateRequest::Feature(feature()),
            },
            GenerateUnit {
                id: "rust/lunar".to_string(),
                vendor: "lunar".to_string(),
                request: GenerateRequest::Runtime(runtime()),
            },
        ],
    }
}

fn file(path: &str, text: &str) -> GeneratedFile {
    GeneratedFile {
        path: path.to_string(),
        text: text.to_string(),
    }
}

fn result() -> GenerateResult {
    GenerateResult {
        schema_version: GENERATE_SCHEMA_VERSION,
        units: vec![
            GenerateUnitResult {
                id: "core/x".to_string(),
                files: vec![
                    file("x_glue.gen.c", "/* x */\n"),
                    file("lunar_bindgen.gen.h", "/* h */\n"),
                ],
                append: vec![file("x_main.rs", "\nmod __lunar_trace_types {}\n")],
                members: vec![Member {
                    object: "x".to_string(),
                    file: "x_glue.gen.c".to_string(),
                    index: 1,
                }],
                flags: GeneratedFlags {
                    local_include_dirs: strings(&["."]),
                },
                runtime: None,
                failure: None,
            },
            GenerateUnitResult {
                id: "rust/lunar".to_string(),
                runtime: Some(RuntimeFiles {
                    ext_layout_h: "/* h */\n".to_string(),
                    ext_layout_rs: Some("// rs\n".to_string()),
                }),
                ..GenerateUnitResult::default()
            },
            GenerateUnitResult {
                id: "core/z".to_string(),
                failure: Some(GenerateFailure {
                    kind: GenerateFailureKind::Internal,
                    chain: strings(&["render core/z", "invalid trace system"]),
                }),
                ..GenerateUnitResult::default()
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
fn the_generate_context_golden_survives_a_round_trip() {
    check("generate-context.json", &context());
    let text = std::fs::read_to_string(golden("generate-context.json")).unwrap();
    assert!(text.contains(r#""stage": "generate""#), "{text}");
    assert!(text.contains(r#""kind": "feature""#), "{text}");
    assert!(text.contains(r#""kind": "runtime""#), "{text}");
    assert!(text.contains(r#""kind": "atomic_notifier_head""#), "{text}");
}

#[test]
fn the_generate_result_golden_survives_a_round_trip() {
    check("generate-result.json", &result());
}

#[test]
fn a_generate_context_tolerates_unknown_fields() {
    let mut value = serde_json::to_value(context()).unwrap();
    value["later"] = serde_json::json!(true);
    value["units"][0]["later"] = serde_json::json!([]);
    value["units"][0]["request"]["later"] = serde_json::json!(1);
    value["units"][0]["request"]["glue"][0]["glue"]["entries"][0]["entry"]["later"] =
        serde_json::json!(1);
    value["units"][1]["request"]["features"][0]["task"]["later"] = serde_json::json!(1);
    let read: GenerateContext = serde_json::from_value(value).unwrap();
    assert_eq!(read, context());
}

#[test]
fn a_generate_result_rejects_fields_it_does_not_know() {
    let good = serde_json::to_value(result()).unwrap();
    for pointer in [
        "",
        "/units/0",
        "/units/0/files/0",
        "/units/0/append/0",
        "/units/0/members/0",
        "/units/0/flags",
        "/units/1/runtime",
        "/units/2/failure",
    ] {
        let mut bad = good.clone();
        bad.pointer_mut(pointer).unwrap()["later"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<GenerateResult>(bad).is_err(),
            "an unknown field at {pointer:?} was accepted"
        );
    }
}

#[test]
fn a_generate_failure_is_malformed_or_internal() {
    let mut bad = serde_json::to_value(result()).unwrap();
    bad["units"][2]["failure"]["kind"] = serde_json::json!("unreadable");
    assert!(serde_json::from_value::<GenerateResult>(bad).is_err());
}
