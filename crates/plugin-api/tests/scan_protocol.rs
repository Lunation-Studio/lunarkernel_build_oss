// SPDX-License-Identifier: Apache-2.0
//! The scan protocol goldens: the vendor plugin `lunar-rust` keeps the same
//! two files byte for byte and reads them with its copy of the types.

use std::path::{Path, PathBuf};

use lunar_plugin_api::scan::*;
use lunar_plugin_api::{HookPlugin, HookRun, Stage};

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn context() -> ScanContext {
    ScanContext {
        schema_version: SCAN_SCHEMA_VERSION,
        stage: Stage::Scan,
        plugin: HookPlugin {
            name: "lunar-rust".to_string(),
            version: "1".to_string(),
            dir: PathBuf::from("/lunar/plugin"),
            vendor: Some("lunar".to_string()),
        },
        run: HookRun {
            dir: PathBuf::from("/lunar/run"),
        },
        view: ScanView::Full,
        runtime: ScanRuntime {
            feature: "rust/lunar".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
        },
        gates: [
            "macro-style",
            "unsafe",
            "kernel-imports",
            "rust-order",
            "lunar-prefix",
        ]
        .map(str::to_string)
        .to_vec(),
        units: vec![
            ScanUnit {
                id: "core/x".to_string(),
                vendor: "lunar".to_string(),
                dir: "src/core/x".to_string(),
                real: "/work/vendor/core/x".to_string(),
                files: [
                    "build.toml",
                    "ffi/mod.rs",
                    "lib.rs",
                    "x.c",
                    "x.h",
                    "y/build.toml",
                    "y/lib.rs",
                ]
                .map(str::to_string)
                .to_vec(),
                unread: vec!["x.h".to_string()],
                boundaries: Some(ScanBoundaries {
                    dirs: vec!["ffi".to_string()],
                    bindgen: Some("ffi".to_string()),
                }),
                rust_roots: vec![ScanRoot {
                    path: "lib.rs".to_string(),
                    glue: true,
                }],
                bindgen_types: vec!["cpumask".to_string()],
                kernel_types: vec!["cpumask".to_string()],
            },
            ScanUnit {
                id: "core/x/y".to_string(),
                vendor: "lunar".to_string(),
                dir: "src/core/x/y".to_string(),
                real: "/work/vendor/core/x/y".to_string(),
                files: vec!["build.toml".to_string(), "lib.rs".to_string()],
                unread: vec![],
                boundaries: None,
                rust_roots: vec![ScanRoot {
                    path: "lib.rs".to_string(),
                    glue: false,
                }],
                bindgen_types: vec![],
                kernel_types: vec!["rq".to_string()],
            },
        ],
    }
}

fn paths(files: &[(&str, &[(u32, &str)])]) -> Option<Fact<PathSites>> {
    Some(Fact::Complete {
        value: PathSites {
            files: files
                .iter()
                .map(|(path, sites)| PathFile {
                    path: path.to_string(),
                    sites: sites
                        .iter()
                        .map(|(line, path)| Site {
                            line: *line,
                            path: path.to_string(),
                        })
                        .collect(),
                })
                .collect(),
        },
    })
}

fn complete<T>(value: T) -> Option<Fact<T>> {
    Some(Fact::Complete { value })
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn site(file: &str, line: u32) -> GlueSite {
    GlueSite {
        file: file.to_string(),
        line,
    }
}

fn signature(params: &[&str], ret: &str) -> ImportSignature {
    ImportSignature {
        params: strings(params),
        ret: ret.to_string(),
    }
}

fn export_signature() -> ExportSignature {
    ExportSignature {
        params: vec![Typed {
            c: Some("u32".to_string()),
            rust: "u32".to_string(),
        }],
        ret: Typed {
            c: None,
            rust: String::new(),
        },
    }
}

/// The source facts of `core/x`: one of each shape the protocol has.
fn x_sources() -> ScanFacts {
    let declared = Declared {
        name: "demo".to_string(),
        gpl: true,
        namespace: String::new(),
        pin: "0x00000001".to_string(),
        signature: export_signature(),
        args: strings(&["q"]),
    };
    let export = Export {
        name: "demo".to_string(),
        gpl: true,
        namespace: String::new(),
        pin: "0x00000001".to_string(),
        signature: export_signature(),
        ret: "void".to_string(),
        params: strings(&["u32"]),
        rust_args: strings(&["u32"]),
        rust_ret: "()".to_string(),
    };
    let names = Names {
        structs: ["task".to_string()].into(),
        aliases: [("Id".to_string(), [strings(&["u32"])].into())].into(),
        uses: [("Task".to_string(), [strings(&["lunar", "Task"])].into())].into(),
    };
    ScanFacts {
        native_exports: complete(NativeExports {
            files: vec![
                ExportFile {
                    path: "ffi/mod.rs".to_string(),
                    items: vec![],
                    bridges: vec![],
                    vars: vec![
                        ExportVarSite {
                            line: 4,
                            var: Parsed::Ok {
                                value: ExportVar {
                                    symbol: "x_ready".to_string(),
                                    rust: "i32".to_string(),
                                    c: "int".to_string(),
                                    gpl: true,
                                    namespace: String::new(),
                                    pin: "0x00000002".to_string(),
                                    default: Some("-1".to_string()),
                                },
                            },
                        },
                        ExportVarSite {
                            line: 9,
                            var: Parsed::Error {
                                message: "X_BAD: export_var! takes bool, i32, u32, isize or usize"
                                    .to_string(),
                            },
                        },
                    ],
                },
                ExportFile {
                    path: "lib.rs".to_string(),
                    items: vec![
                        ExportItem::Native {
                            declared: Parsed::Ok { value: declared },
                        },
                        ExportItem::Bridge {
                            invalid: None,
                            name: Parsed::Ok {
                                value: BridgeName {
                                    name: "bridge".to_string(),
                                    alias: "c_bridge".to_string(),
                                },
                            },
                            signature: Some(Parsed::Ok {
                                value: signature(&["i32"], "()"),
                            }),
                        },
                    ],
                    bridges: vec![
                        Parsed::Ok {
                            value: RustBridge {
                                symbol: "lunar_rust_vh_x".to_string(),
                                hook: Some("android_vh_x".to_string()),
                            },
                        },
                        Parsed::Error {
                            message: "#[lunar::hook]: malformed".to_string(),
                        },
                    ],
                    vars: vec![],
                },
            ],
            roots: vec![ExportRoot {
                root: "lib.rs".to_string(),
                names,
                exports: vec![RootExport {
                    name: "demo".to_string(),
                    export: Parsed::Ok { value: export },
                }],
            }],
        }),
        header_refs: complete(HeaderRefs {
            files: vec![
                HeaderFile {
                    path: "ffi/mod.rs".to_string(),
                    lists: Parsed::Error {
                        message: "empty lunar::export_headers!".to_string(),
                    },
                },
                HeaderFile {
                    path: "lib.rs".to_string(),
                    lists: Parsed::Ok {
                        value: vec![vec![
                            HeaderRef {
                                header: "x.h".to_string(),
                                line: Some(3),
                            },
                            HeaderRef {
                                header: "raw.h".to_string(),
                                line: None,
                            },
                        ]],
                    },
                },
            ],
        }),
        c_data_sites: complete(CDataSites {
            files: vec![CDataFile {
                path: "x.c".to_string(),
                sites: vec![CDataSite {
                    name: "level".to_string(),
                    ty: "int".to_string(),
                    size: Some(4),
                    line: 2,
                }],
            }],
        }),
        imports: complete(Imports {
            files: vec![
                ImportFile {
                    path: "ffi/mod.rs".to_string(),
                    bare_externs: vec![8],
                    imports: vec![],
                },
                ImportFile {
                    path: "lib.rs".to_string(),
                    bare_externs: vec![],
                    imports: vec![
                        ImportSite {
                            line: 1,
                            import: Parsed::Ok {
                                value: Import {
                                    provider: "core/p".to_string(),
                                    stock: false,
                                    items: vec![ImportItem {
                                        name: "get".to_string(),
                                        links: strings(&["p_get"]),
                                        signature: Some(signature(&[], "u32")),
                                    }],
                                },
                            },
                        },
                        ImportSite {
                            line: 6,
                            import: Parsed::Error {
                                message: "use the full path lunar::import!".to_string(),
                            },
                        },
                    ],
                },
            ],
        }),
        provider_index: complete(ProviderIndex {
            files: vec![
                ProviderFile {
                    path: "ffi/mod.rs".to_string(),
                    defined: vec![],
                    exports: vec![],
                },
                ProviderFile {
                    path: "lib.rs".to_string(),
                    defined: vec![
                        Defined {
                            name: "level".to_string(),
                            kind: DefinedKind::Data,
                        },
                        Defined {
                            name: "run".to_string(),
                            kind: DefinedKind::Function,
                        },
                    ],
                    exports: vec![ProvidedExport {
                        name: "bridge".to_string(),
                        alias: Some("c_bridge".to_string()),
                        signature: Parsed::Ok {
                            value: signature(&["i32"], "()"),
                        },
                    }],
                },
            ],
        }),
        bindgen_uses: complete(OutputUses {
            names: [("cpumask_weight".to_string(), true)].into(),
            types: ["cpumask".to_string()].into(),
            defined: ["helper".to_string()].into(),
            modules: ["bindings".to_string()].into(),
        }),
        kernel_type_roots: complete(KernelTypeRoots {
            files: vec![
                RootUses {
                    path: "ffi/mod.rs".to_string(),
                    types: ["task_struct".to_string()].into(),
                    any: ["task_struct".to_string()].into(),
                    import_only: Default::default(),
                    glob: Some(GlobUses {
                        any: ["rq".to_string()].into(),
                        types: ["rq".to_string()].into(),
                    }),
                },
                RootUses {
                    path: "lib.rs".to_string(),
                    ..RootUses::default()
                },
            ],
            rust_values: ["LEVEL".to_string()].into(),
            rust_types: ["Level".to_string()].into(),
            include_modules: ["ffi".to_string()].into(),
            scope: ["helper".to_string()].into(),
            prefixes: ["TASK".to_string()].into(),
            paths: [PathRoot {
                parent: "bindings".to_string(),
                leaf: "rq".to_string(),
            }]
            .into(),
        }),
        modules: complete(RustModules {
            files: vec![ModuleFile {
                path: "lib.rs".to_string(),
                lunar_name: Some(ModuleName {
                    name: "x".to_string(),
                    line: 2,
                }),
                stated: StatedModinfo {
                    name: Some(Stated {
                        value: Some("x".to_string()),
                        file: "lib.rs".to_string(),
                        line: 2,
                    }),
                    license: None,
                    authors: Some(Stated {
                        value: Some(strings(&["A"])),
                        file: "lib.rs".to_string(),
                        line: 3,
                    }),
                    description: Some(Stated {
                        value: None,
                        file: "lib.rs".to_string(),
                        line: 4,
                    }),
                },
            }],
        }),
        params: complete(RustParams {
            files: vec![ParamFile {
                path: "lib.rs".to_string(),
                blocks: vec![10],
                nul_descriptions: vec![],
                declared: vec![
                    RustParam {
                        name: "level".to_string(),
                        kind: Some(ParamType::Int),
                        perm: Some(0o644),
                        perm_unread: None,
                        default: Some(ParamDefault::Integer(3)),
                        descriptions: strings(&["The level."]),
                        written: "i32".to_string(),
                        line: 11,
                        prefix: None,
                        symbol: Some("x_level".to_string()),
                        conditional: false,
                        array: false,
                    },
                    RustParam {
                        name: "name".to_string(),
                        kind: None,
                        perm: None,
                        perm_unread: Some("S_IRUGO".to_string()),
                        default: Some(ParamDefault::String("n".to_string())),
                        descriptions: vec![],
                        written: "charp".to_string(),
                        line: 12,
                        prefix: Some("x".to_string()),
                        symbol: None,
                        conditional: true,
                        array: false,
                    },
                ],
            }],
        }),
        crates: complete(RustCrates {
            roots: vec![CrateFiles {
                root: "lib.rs".to_string(),
                files: strings(&["lib.rs", "ffi/mod.rs"]),
            }],
        }),
        glue: complete(GlueScans {
            roots: vec![GlueScan {
                root: "lib.rs".to_string(),
                definitions: [("x_data".to_string(), vec![site("lib.rs", 20)])].into(),
                bridges: vec![GlueBridge {
                    id: "x".to_string(),
                    name: "on_x".to_string(),
                    hook: Some("android_vh_x".to_string()),
                    site: site("lib.rs", 21),
                }],
                callbacks: vec![GlueCallback {
                    c_name: "x_cb".to_string(),
                    target: "on_cb".to_string(),
                    site: site("lib.rs", 22),
                }],
                indirect: vec![GlueIndirect {
                    name: "x_call".to_string(),
                    args: Some(vec![
                        GlueArg::Parameter("level".to_string()),
                        GlueArg::Integer(1),
                    ]),
                    targets: strings(&["on_x"]),
                    site: site("ffi/mod.rs", 3),
                }],
                storage: vec![GlueStorage {
                    kind: GlueStorageKind::PercpuRwlock,
                    name: "x_lock".to_string(),
                    site: site("lib.rs", 23),
                }],
                traces: [("x_event".to_string(), vec![site("lib.rs", 24)])].into(),
                problems: vec![GlueProblem {
                    file: "lib.rs".to_string(),
                    line: Some(25),
                    message: "a malformed glue macro".to_string(),
                }],
            }],
            unqualified: vec![GlueFileProblems {
                path: "ffi/mod.rs".to_string(),
                problems: vec![GlueProblem {
                    file: "ffi/mod.rs".to_string(),
                    line: None,
                    message: "write the glue macro with its path".to_string(),
                }],
            }],
        }),
        hook_sites: complete(HookSites {
            files: vec![
                HookFile {
                    path: "lib.rs".to_string(),
                    sites: vec![HookSite {
                        line: 30,
                        hook: "android_rvh_x".to_string(),
                        symbol: Some("x_rvh".to_string()),
                        abi: true,
                        bridge: false,
                    }],
                },
                HookFile {
                    path: "x.c".to_string(),
                    sites: vec![HookSite {
                        line: 5,
                        hook: "android_vh_x".to_string(),
                        symbol: None,
                        abi: false,
                        bridge: true,
                    }],
                },
            ],
        }),
        abi: complete(AbiFacts {
            files: vec![AbiFile {
                path: "lib.rs".to_string(),
                nodes: vec![AbiSite {
                    line: 40,
                    node: Node {
                        kind: "sysfs".to_string(),
                        path: "x/level".to_string(),
                        mode: "0644".to_string(),
                    },
                }],
                ioctl_handler: Some(41),
                patterns: vec![AbiPattern {
                    key: "sysfs".to_string(),
                    pattern: "sysfs!".to_string(),
                    line: 40,
                }],
            }],
        }),
        path_attrs: complete(PathAttrs {
            files: vec![PathAttrFile {
                path: "lib.rs".to_string(),
                attrs: vec![PathAttr {
                    line: 50,
                    target: "ffi/mod.rs".to_string(),
                    module: Some("ffi".to_string()),
                }],
            }],
        }),
        trace_decls: complete(TraceDecls {
            files: vec![
                TraceFile {
                    path: "ffi/mod.rs".to_string(),
                    parsed: TraceParse::Error {
                        chain: strings(&["trace event at line 7", "unknown type"]),
                    },
                },
                TraceFile {
                    path: "lib.rs".to_string(),
                    parsed: TraceParse::System {
                        system: TraceSystem {
                            name: "x".to_string(),
                            headers: strings(&["linux/sched.h"]),
                            events: vec![TraceEvent {
                                name: "tick".to_string(),
                                args: vec![TraceArgument {
                                    name: "cpu".to_string(),
                                    rust: "i32".to_string(),
                                    c: "int".to_string(),
                                    raw: "cpu: i32".to_string(),
                                    readers: vec![],
                                }],
                                fields: vec![
                                    TraceField {
                                        name: "cpu".to_string(),
                                        source: "cpu".to_string(),
                                        kind: TraceFieldKind::Scalar {
                                            ty: "int".to_string(),
                                        },
                                    },
                                    TraceField {
                                        name: "comm".to_string(),
                                        source: "comm".to_string(),
                                        kind: TraceFieldKind::Array {
                                            ty: "char".to_string(),
                                            len: 16,
                                        },
                                    },
                                    TraceField {
                                        name: "label".to_string(),
                                        source: "label".to_string(),
                                        kind: TraceFieldKind::String,
                                    },
                                ],
                                print: "\"cpu=%d\", __entry->cpu".to_string(),
                            }],
                        },
                    },
                },
            ],
        }),
        facade_uses: complete(FacadeUses {
            files: vec![FacadeFile {
                path: "lib.rs".to_string(),
                reach: Some(vec![]),
                uses: vec![FacadeUse {
                    line: 60,
                    krate: "lunar_core".to_string(),
                    item: "stats".to_string(),
                    gates: strings(&["CONFIG_LUNAR_CORE_STATS"]),
                }],
            }],
        }),
        facade_table: complete(FacadeTable {
            items: vec![FacadeItem {
                krate: "lunar_core".to_string(),
                name: "counters".to_string(),
                kind: FacadeKind::Macro,
                cfg: Some("CONFIG_LUNAR_CORE_STATS".to_string()),
                file: "lib.rs".to_string(),
                line: 70,
            }],
        }),
        ..ScanFacts::default()
    }
}

/// The source facts of `core/x/y`: nothing found in its one source.
fn y_sources() -> ScanFacts {
    ScanFacts {
        native_exports: complete(NativeExports {
            files: vec![ExportFile {
                path: "lib.rs".to_string(),
                ..ExportFile::default()
            }],
            roots: vec![ExportRoot {
                root: "lib.rs".to_string(),
                ..ExportRoot::default()
            }],
        }),
        header_refs: complete(HeaderRefs {
            files: vec![HeaderFile {
                path: "lib.rs".to_string(),
                lists: Parsed::Ok { value: vec![] },
            }],
        }),
        c_data_sites: complete(CDataSites::default()),
        imports: complete(Imports {
            files: vec![ImportFile {
                path: "lib.rs".to_string(),
                ..ImportFile::default()
            }],
        }),
        provider_index: complete(ProviderIndex {
            files: vec![ProviderFile {
                path: "lib.rs".to_string(),
                ..ProviderFile::default()
            }],
        }),
        bindgen_uses: complete(OutputUses::default()),
        kernel_type_roots: complete(KernelTypeRoots {
            files: vec![RootUses {
                path: "lib.rs".to_string(),
                ..RootUses::default()
            }],
            ..KernelTypeRoots::default()
        }),
        modules: complete(RustModules::default()),
        params: complete(RustParams::default()),
        crates: complete(RustCrates {
            roots: vec![CrateFiles {
                root: "lib.rs".to_string(),
                files: vec![],
            }],
        }),
        glue: complete(GlueScans::default()),
        hook_sites: complete(HookSites::default()),
        abi: complete(AbiFacts::default()),
        path_attrs: complete(PathAttrs::default()),
        trace_decls: complete(TraceDecls::default()),
        facade_uses: complete(FacadeUses::default()),
        facade_table: complete(FacadeTable::default()),
        ..ScanFacts::default()
    }
}

fn result() -> ScanResult {
    let gate = |gate: &str| GateResult {
        gate: gate.to_string(),
        findings: vec![],
        failure: None,
    };
    let x = UnitResult {
        id: "core/x".to_string(),
        gates: vec![
            gate("macro-style"),
            GateResult {
                findings: vec![Finding {
                    code: "E-RUST".to_string(),
                    file: Some("lib.rs".to_string()),
                    line: None,
                    message: "/work/vendor/core/x/lib.rs:3: include! must use a single Rust string literal".to_string(),
                }],
                ..gate("unsafe")
            },
            GateResult {
                findings: vec![Finding {
                    code: "W-CORE-FFI".to_string(),
                    file: Some("ffi/mod.rs".to_string()),
                    line: Some(2),
                    message: "ffi/mod.rs: use core::ffi::c_int instead".to_string(),
                }],
                ..gate("kernel-imports")
            },
            gate("rust-order"),
            GateResult {
                failure: Some(Failure {
                    kind: FailureKind::Internal,
                    chain: vec!["lunar-prefix".to_string(), "index out of range".to_string()],
                }),
                ..gate("lunar-prefix")
            },
        ],
        facts: ScanFacts {
            unsafe_sites: Some(Fact::Complete {
                value: UnsafeSites {
                    files: vec![
                        UnsafeFile {
                            path: "ffi/mod.rs".to_string(),
                            sites: vec![
                                UnsafeSite {
                                    line: 4,
                                    token: "unsafe".to_string(),
                                },
                                UnsafeSite {
                                    line: 7,
                                    token: "no_mangle".to_string(),
                                },
                            ],
                            undocumented: vec![4],
                        },
                        UnsafeFile {
                            path: "lib.rs".to_string(),
                            sites: vec![],
                            undocumented: vec![],
                        },
                    ],
                    stopped: Some("lib.rs".to_string()),
                },
            }),
            macro_style: Some(Fact::Complete {
                value: MacroStyle {
                    violations: vec![StyleViolation {
                        path: "lib.rs".to_string(),
                        line: 9,
                        message: "write lunar macros with a path".to_string(),
                    }],
                },
            }),
            raw_sites: paths(&[("ffi/mod.rs", &[(2, "bindings::x")]), ("lib.rs", &[])]),
            kernel_paths: paths(&[("ffi/mod.rs", &[]), ("lib.rs", &[(5, "kernel::sync::Arc")])]),
            public_kernel_paths: paths(&[("ffi/mod.rs", &[]), ("lib.rs", &[])]),
            unstable_paths: paths(&[("ffi/mod.rs", &[]), ("lib.rs", &[])]),
            core_ffi_paths: paths(&[("ffi/mod.rs", &[(2, "core::ffi::c_int")]), ("lib.rs", &[])]),
            ..x_sources()
        },
    };
    let y = UnitResult {
        id: "core/x/y".to_string(),
        gates: [
            "macro-style",
            "unsafe",
            "kernel-imports",
            "rust-order",
            "lunar-prefix",
        ]
        .map(gate)
        .to_vec(),
        facts: ScanFacts {
            unsafe_sites: Some(Fact::Unreadable {
                chain: vec![
                    "read /work/vendor/core/x/y/lib.rs".to_string(),
                    "Permission denied (os error 13)".to_string(),
                ],
            }),
            macro_style: Some(Fact::Complete {
                value: MacroStyle { violations: vec![] },
            }),
            raw_sites: paths(&[("lib.rs", &[])]),
            kernel_paths: paths(&[("lib.rs", &[])]),
            public_kernel_paths: paths(&[("lib.rs", &[])]),
            unstable_paths: paths(&[("lib.rs", &[])]),
            core_ffi_paths: paths(&[("lib.rs", &[])]),
            ..y_sources()
        },
    };
    ScanResult {
        schema_version: SCAN_SCHEMA_VERSION,
        units: vec![x, y],
    }
}

/// Compares `value` with the golden `name`; `LUNAR_UPDATE_GOLDEN=1` writes it.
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
fn the_scan_context_golden_survives_a_round_trip() {
    check("scan-context.json", &context());
    let text = std::fs::read_to_string(golden("scan-context.json")).unwrap();
    assert!(text.contains(r#""stage": "scan""#), "{text}");
}

#[test]
fn the_scan_result_golden_survives_a_round_trip() {
    check("scan-result.json", &result());
}

#[test]
fn a_scan_context_tolerates_unknown_fields() {
    let mut value = serde_json::to_value(context()).unwrap();
    value["later"] = serde_json::json!(true);
    value["units"][0]["later"] = serde_json::json!([]);
    value["runtime"]["later"] = serde_json::json!(1);
    let read: ScanContext = serde_json::from_value(value).unwrap();
    assert_eq!(read, context());
}

#[test]
fn a_scan_result_rejects_fields_it_does_not_know() {
    let good = serde_json::to_value(result()).unwrap();
    for pointer in [
        "",
        "/units/0",
        "/units/0/gates/1",
        "/units/0/gates/1/findings/0",
        "/units/0/gates/4/failure",
        "/units/0/facts",
        "/units/0/facts/unsafe_sites",
        "/units/0/facts/unsafe_sites/value",
        "/units/0/facts/unsafe_sites/value/files/0",
        "/units/0/facts/unsafe_sites/value/files/0/sites/0",
        "/units/0/facts/raw_sites/value/files/0/sites/0",
        "/units/0/facts/macro_style/value/violations/0",
        "/units/1/facts/unsafe_sites",
        "/units/0/facts/native_exports/value/files/1/items/0",
        "/units/0/facts/native_exports/value/files/1/items/0/declared",
        "/units/0/facts/native_exports/value/roots/0/names",
        "/units/0/facts/header_refs/value/files/1/lists/value/0/0",
        "/units/0/facts/imports/value/files/1/imports/0/import/value",
        "/units/0/facts/kernel_type_roots/value/paths/0",
        "/units/0/facts/modules/value/files/0/stated/name",
        "/units/0/facts/params/value/files/0/declared/0",
        "/units/0/facts/glue/value/roots/0/indirect/0/site",
        "/units/0/facts/hook_sites/value/files/1/sites/0",
        "/units/0/facts/abi/value/files/0/nodes/0/node",
        "/units/0/facts/trace_decls/value/files/1/parsed/system/events/0/fields/1/kind",
        "/units/0/facts/facade_table/value/items/0",
    ] {
        let mut bad = good.clone();
        bad.pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("extra".to_string(), serde_json::json!(1));
        assert!(
            serde_json::from_value::<ScanResult>(bad).is_err(),
            "an unknown field at {pointer:?} was accepted"
        );
    }
    let mut bad = good.clone();
    bad["units"][0]["facts"]["kernel_paths"]["status"] = serde_json::json!("partial");
    assert!(serde_json::from_value::<ScanResult>(bad).is_err());
    let mut bad = good;
    bad["units"][0]["gates"][4]["failure"]["kind"] = serde_json::json!("lost");
    assert!(serde_json::from_value::<ScanResult>(bad).is_err());
}

#[test]
fn the_facade_reach_and_cfg_are_written_even_without_a_value() {
    let good = serde_json::to_value(result()).unwrap();
    for (pointer, field) in [
        ("/units/0/facts/facade_uses/value/files/0", "reach"),
        ("/units/0/facts/facade_table/value/items/0", "cfg"),
    ] {
        // Left out, the answer breaks the protocol.
        let mut bad = good.clone();
        let object = bad.pointer_mut(pointer).unwrap().as_object_mut().unwrap();
        assert!(object.remove(field).is_some(), "{pointer}");
        assert!(
            serde_json::from_value::<ScanResult>(bad).is_err(),
            "{field} left out at {pointer:?} was accepted"
        );
        // Written as null, it has no value.
        let mut empty = good.clone();
        empty.pointer_mut(pointer).unwrap()[field] = serde_json::Value::Null;
        let parsed = serde_json::from_value::<ScanResult>(empty).unwrap();
        let back = serde_json::to_value(&parsed).unwrap();
        assert_eq!(
            back.pointer(pointer).unwrap()[field],
            serde_json::Value::Null
        );
    }
}

#[test]
fn missing_facts_are_named() {
    let mut facts = result().units[0].facts.clone();
    assert!(facts.missing().is_empty());
    facts.unstable_paths = None;
    facts.unsafe_sites = None;
    assert_eq!(facts.missing(), ["unsafe_sites", "unstable_paths"]);
    let mut value = serde_json::to_value(result()).unwrap();
    value["units"][0]["facts"]
        .as_object_mut()
        .unwrap()
        .remove("core_ffi_paths");
    let read: ScanResult = serde_json::from_value(value).unwrap();
    assert_eq!(read.units[0].facts.missing(), ["core_ffi_paths"]);
    assert_eq!(FACT_KINDS.len(), ScanFacts::default().missing().len());
}

#[test]
fn the_scan_stage_is_not_one_of_the_hook_engine_stages() {
    assert_eq!(Stage::Scan.as_str(), "scan");
    assert_eq!(
        serde_json::from_str::<Stage>(r#""scan""#).unwrap(),
        Stage::Scan
    );
    assert!(!Stage::ALL.contains(&Stage::Scan));
}
