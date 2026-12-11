// SPDX-License-Identifier: Apache-2.0
//! The generate answer checks, each with a source that answers
//! one thing wrong: deleting a check makes its test fail.

use std::fs;

use lunar_plugin_api::generate::{
    ExtTotals, GeneratedFile, GeneratedFlags, Member, NativeRequest, RuntimeFiles, TraceRequest,
};
use lunar_plugin_api::scan::TraceSystem;

use super::*;
use crate::build::rust_runtime;
use crate::infra::error::error_report;

/// A staged feature `tests/demo` in a scratch directory: the Rust root
/// `demo_main.rs` that its native exports go to, `trace.rs` and `link.rs`
/// (a link to it) that its trace events go to, the directory `include`,
/// an existing `existing.gen.c`, a nested feature `nested/` and
/// `contrib/x/`. Its objects are `demo` and three objects whose names have
/// a directory part: `sub/two`, `contrib/three` and `nested/four`.
struct Fixture {
    dir: PathBuf,
    spec: BuildSpec,
    request: FeatureRequest,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("lunar-g3-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (path, text) in [
            ("demo_main.rs", "// root\n"),
            ("trace.rs", "// trace\n"),
            ("existing.gen.c", "int existing;\n"),
            ("include/demo.h", ""),
            ("sub/two.rs", ""),
            ("nested/manifest.toml", "name = \"nested\"\n"),
            ("contrib/x/x.c", ""),
        ] {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        std::os::unix::fs::symlink("trace.rs", dir.join("link.rs")).unwrap();
        let mut spec = BuildSpec::parse(
            "[[object]]\nname = \"demo\"\nsources = [\"demo_main.rs\"]\nwhen = \"enable\"\n[[object]]\nname = \"sub/two\"\nsources = [\"sub/two.rs\"]\nwhen = \"enable\"\n[[object]]\nname = \"contrib/three\"\nsources = [\"x.c\"]\nwhen = \"enable\"\n[[object]]\nname = \"nested/four\"\nsources = [\"y.c\"]\nwhen = \"enable\"\n",
        )
        .unwrap();
        spec.flags.generated = vec!["embed.gen.c".to_string()];
        let request = FeatureRequest {
            objects: Vec::new(),
            native: vec![NativeRequest {
                object: "demo".to_string(),
                root: "demo_main.rs".to_string(),
                headers: Vec::new(),
                exports: Vec::new(),
                vars: Vec::new(),
            }],
            traces: ["trace.rs", "link.rs"]
                .into_iter()
                .map(|path| TraceRequest {
                    path: path.to_string(),
                    system: TraceSystem::default(),
                })
                .collect(),
            ..FeatureRequest::default()
        };
        Fixture { dir, spec, request }
    }

    fn unit(&self) -> FeatureUnit<'_> {
        FeatureUnit {
            id: "tests/demo",
            dir: &self.dir,
            spec: &self.spec,
            request: self.request.clone(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn file(path: &str, text: &str) -> GeneratedFile {
    GeneratedFile {
        path: path.to_string(),
        text: text.to_string(),
    }
}

/// What the plugin answers for the fixture: the native C file added to
/// `demo`, the types appended to its root and to `trace.rs`.
fn good(id: &str) -> GenerateUnitResult {
    GenerateUnitResult {
        id: id.to_string(),
        files: vec![file("demo_exports.gen.c", "int demo;\n")],
        append: vec![
            file("demo_main.rs", "// types\n"),
            file("trace.rs", "// trace types\n"),
        ],
        members: vec![Member {
            object: "demo".to_string(),
            file: "demo_exports.gen.c".to_string(),
            index: 1,
        }],
        flags: GeneratedFlags {
            local_include_dirs: vec![".".to_string(), "include".to_string()],
        },
        ..GenerateUnitResult::default()
    }
}

fn result(units: Vec<GenerateUnitResult>) -> GenerateResult {
    GenerateResult {
        schema_version: GENERATE_SCHEMA_VERSION,
        units,
    }
}

/// The runtime of the tests, and every feature in its scope.
fn generator<'a>(runtime: &'a Runtime, source: &'a dyn GenerateSource) -> Generator<'a> {
    Generator {
        runtime: Some(runtime),
        scope: Scope::All("lunar"),
        source: Some(source),
    }
}

/// The error of generating the fixture's unit when the plugin answers
/// `answer` for it.
fn refused_with(
    fixture: &Fixture,
    answer: impl Fn(GenerateUnitResult) -> GenerateUnitResult,
) -> String {
    let runtime = rust_runtime::lunar();
    let source = StaticGenerate(|context: &GenerateContext| {
        result(vec![answer(good(&context.units[0].id))])
    });
    let err = generate(
        &generator(&runtime, &source),
        GenerateMode::Builtin,
        &[fixture.unit()],
        None,
    )
    .expect_err("refused");
    assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
    format!("{err:#}")
}

fn assert_refused(
    fixture: &Fixture,
    answer: impl Fn(GenerateUnitResult) -> GenerateUnitResult,
    why: &str,
) {
    let message = refused_with(fixture, answer);
    assert!(message.contains(why), "{message}\nwanted: {why}");
}

/// Generating the fixture's unit takes the answer `answer`.
fn assert_taken(fixture: &Fixture, answer: impl Fn(GenerateUnitResult) -> GenerateUnitResult) {
    let runtime = rust_runtime::lunar();
    let source = StaticGenerate(|context: &GenerateContext| {
        result(vec![answer(good(&context.units[0].id))])
    });
    if let Err(err) = generate(
        &generator(&runtime, &source),
        GenerateMode::Builtin,
        &[fixture.unit()],
        None,
    ) {
        panic!("refused: {err:#}");
    }
}

#[test]
fn a_good_answer_is_taken_and_written() {
    let fixture = Fixture::new("good");
    let runtime = rust_runtime::lunar();
    let source = StaticGenerate(|context: &GenerateContext| {
        assert_eq!(context.stage, Stage::Generate);
        assert_eq!(context.marker, BUILD_MARKER);
        assert_eq!(context.units[0].vendor, "lunar");
        result(vec![good(&context.units[0].id)])
    });
    let answers = generate(
        &generator(&runtime, &source),
        GenerateMode::Builtin,
        &[fixture.unit()],
        None,
    )
    .unwrap();
    let mut spec = fixture.spec.clone();
    let added = write_feature(&fixture.dir, &mut spec, &answers.features[0]).unwrap();
    // The members it added go on to the inspect stage.
    assert_eq!(
        added,
        Members::from([("demo".to_string(), vec!["demo_exports.gen.c".to_string()])])
    );
    assert_eq!(
        fs::read_to_string(fixture.dir.join("demo_main.rs")).unwrap(),
        "// root\n// types\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.dir.join("demo_exports.gen.c")).unwrap(),
        "int demo;\n"
    );
    assert_eq!(
        spec.object[0].get_ref().sources,
        ["demo_main.rs", "demo_exports.gen.c"]
    );
    assert_eq!(spec.flags.local_include_dirs, [".", "include"]);
}

#[test]
fn g3a_the_result_has_exactly_one_entry_per_unit() {
    let fixture = Fixture::new("a");
    let runtime = rust_runtime::lunar();
    let refused = |units: Vec<GenerateUnitResult>| {
        let source = StaticGenerate(move |_: &GenerateContext| result(units.clone()));
        let err = generate(
            &generator(&runtime, &source),
            GenerateMode::Builtin,
            &[fixture.unit()],
            None,
        )
        .expect_err("refused");
        assert_eq!(error_report(&err).code, "plugin.hook_failed");
        format!("{err:#}")
    };
    let missing = refused(Vec::new());
    assert!(
        missing.contains("has 0 entries for unit tests/demo"),
        "{missing}"
    );
    let twice = refused(vec![good("tests/demo"), good("tests/demo")]);
    assert!(
        twice.contains("has 2 entries for unit tests/demo"),
        "{twice}"
    );
    let outside = refused(vec![good("tests/demo"), good("tests/other")]);
    assert!(
        outside.contains("has unit \"tests/other\", which lunar did not ask for"),
        "{outside}"
    );
    // A unit the plugin could not render fails the hook.
    let failed = refused(vec![GenerateUnitResult {
        failure: Some(lunar_plugin_api::generate::GenerateFailure {
            kind: lunar_plugin_api::generate::GenerateFailureKind::Internal,
            chain: vec!["boom\u{1b}]0;title\u{7}".to_string()],
        }),
        ..good("tests/demo")
    }]);
    assert!(
        failed.contains("it could not render tests/demo (Internal): boom\\u{1b}]0;title\\u{7}"),
        "{failed}"
    );
    // The plugin's text in a message is escaped.
    let escaped = refused(vec![good("tests/demo"), good("tests/\u{1b}[2J")]);
    assert!(
        escaped.contains("has unit \"tests/\\u{1b}[2J\", which lunar did not ask for"),
        "{escaped}"
    );
}

#[test]
fn g3b_a_created_file_is_a_gen_c_or_h_in_the_feature_or_an_object_directory() {
    let fixture = Fixture::new("b");
    for (path, why) in [
        ("x.c", "a created file is named"),
        ("m.ko", "a created file is named"),
        ("../a.gen.c", "is not a relative path of plain parts"),
        ("/tmp/a.gen.c", "is not a relative path of plain parts"),
        (
            "other/a.gen.c",
            "a created file is in the feature's directory or the directory of one of its objects",
        ),
    ] {
        assert_refused(
            &fixture,
            |mut answer| {
                answer.files.push(file(path, ""));
                answer
            },
            why,
        );
    }
    // The directory of an object is one.
    let runtime = rust_runtime::lunar();
    let source = StaticGenerate(|context: &GenerateContext| {
        let mut answer = good(&context.units[0].id);
        answer.files.push(file("sub/two.gen.h", ""));
        result(vec![answer])
    });
    generate(
        &generator(&runtime, &source),
        GenerateMode::Builtin,
        &[fixture.unit()],
        None,
    )
    .unwrap();
}

#[test]
fn g3c_nothing_is_created_or_appended_below_contrib_or_a_nested_feature() {
    let fixture = Fixture::new("c");
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("contrib/a.gen.c", ""));
            answer
        },
        "it creates \"contrib/a.gen.c\", but it is below contrib/",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("nested/a.gen.c", ""));
            answer
        },
        "it creates \"nested/a.gen.c\", but it is below the nested feature nested",
    );
}

#[test]
fn g3d_a_created_file_replaces_nothing() {
    let fixture = Fixture::new("d");
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("existing.gen.c", ""));
            answer
        },
        "it creates \"existing.gen.c\", which exists",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("embed.gen.c", ""));
            answer
        },
        "which the build tool's embed stage writes",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("demo_exports.gen.c", ""));
            answer
        },
        "it creates \"demo_exports.gen.c\" twice",
    );
    // A link is in the way, whatever it points at.
    std::os::unix::fs::symlink("gone", fixture.dir.join("dangling.gen.c")).unwrap();
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("dangling.gen.c", ""));
            answer
        },
        "it creates \"dangling.gen.c\", which exists",
    );
}

#[test]
fn g3d_a_created_unit_shares_no_stem_with_a_source() {
    let mut fixture = Fixture::new("d-stem");
    let demo = fixture.spec.object[0].get_mut();
    demo.sources.push("demo_exports.gen.S".to_string());
    assert_refused(
        &fixture,
        |answer| answer,
        "it creates \"demo_exports.gen.c\", but the source \"demo_exports.gen.S\" of object \"demo\" has its stem",
    );
    fixture.spec.object[0].get_mut().sources.pop();
    fixture.spec.object[1]
        .get_mut()
        .sources
        .push("sub/glue.gen.rs".to_string());
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files.push(file("sub/glue.gen.c", ""));
            answer
        },
        "it creates \"sub/glue.gen.c\", but the source \"sub/glue.gen.rs\" of object \"sub/two\" has its stem",
    );
    // A header compiles to nothing.
    assert_taken(&fixture, |mut answer| {
        answer.files.push(file("sub/glue.gen.h", ""));
        answer
    });
}

#[test]
fn g3e_the_helper_header_is_created_for_bindgen() {
    let mut fixture = Fixture::new("e");
    fixture.request.helper_header = Some(lunar_plugin_api::generate::HelperHeader::default());
    assert_refused(
        &fixture,
        |answer| answer,
        "it does not create lunar_bindgen.gen.h",
    );
}

#[test]
fn g3f_only_the_named_staged_sources_are_appended_to() {
    let mut fixture = Fixture::new("f");
    assert_refused(
        &fixture,
        |mut answer| {
            answer.append.push(file("sub/two.rs", "x"));
            answer
        },
        "it appends to \"sub/two.rs\", which the request does not name",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.append.push(file("link.rs", "x"));
            answer
        },
        "it appends to \"link.rs\", which is not a regular file of the staged feature",
    );
    // Named, existing regular files that are still no file to append to:
    // each is refused by the append check itself.
    for (path, why) in [
        ("demo.gen.rs", "which is generated or a binding file"),
        ("ffi_bindings.rs", "which is generated or a binding file"),
        (
            "ffi_bindings_generated.rs",
            "which is generated or a binding file",
        ),
        ("contrib/x/x.rs", "but it is below contrib/"),
        ("nested/n.rs", "but it is below the nested feature nested"),
    ] {
        fs::write(fixture.dir.join(path), "// staged\n").unwrap();
        fixture.request.traces.push(TraceRequest {
            path: path.to_string(),
            system: TraceSystem::default(),
        });
        assert_refused(
            &fixture,
            |mut answer| {
                answer.append.push(file(path, "x"));
                answer
            },
            &format!("it appends to {path:?}, {why}"),
        );
    }
}

#[test]
fn g3g_a_member_is_a_created_file_at_a_place_the_object_has() {
    let fixture = Fixture::new("g");
    assert_refused(
        &fixture,
        |mut answer| {
            answer.members[0].index = 2;
            answer
        },
        "it adds \"demo_exports.gen.c\" to object \"demo\" at 2, but the object has 1 sources then",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.members.push(Member {
                object: "sub/two".to_string(),
                file: "existing.gen.c".to_string(),
                index: 0,
            });
            answer
        },
        "it adds \"existing.gen.c\" to object \"sub/two\", but a member is a .gen.c file it creates",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.members.push(Member {
                object: "gone\u{1b}[2J".to_string(),
                file: "demo_exports.gen.c".to_string(),
                index: 0,
            });
            answer
        },
        "it adds \"demo_exports.gen.c\" to object \"gone\\u{1b}[2J\", which the feature does not have",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            let again = answer.members[0].clone();
            answer.members.push(again);
            answer
        },
        "it adds \"demo_exports.gen.c\" twice",
    );
}

#[test]
fn g3h_an_include_directory_is_a_plain_directory_of_the_feature() {
    let fixture = Fixture::new("h");
    for dir in [
        "inc'lude",
        "inc;lude",
        "inc`lude",
        "$(X)",
        "inc#lude",
        "inc lude",
        "inc\nlude",
        "..",
        "include/..",
        "/include",
    ] {
        assert_refused(
            &fixture,
            |mut answer| {
                answer.flags.local_include_dirs.push(dir.to_string());
                answer
            },
            "but one is `.` or [A-Za-z0-9_-] parts",
        );
    }
    assert_refused(
        &fixture,
        |mut answer| {
            answer.flags.local_include_dirs.push("missing".to_string());
            answer
        },
        "it adds the include directory \"missing\", which is not a directory of the feature",
    );
}

/// The runtime request of a layout without areas.
fn runtime_unit(provider_builtin: bool) -> RuntimeUnit {
    RuntimeUnit {
        request: RuntimeRequest {
            hash: "e3b0c44298fc1c14".to_string(),
            totals: ExtTotals::default(),
            features: Vec::new(),
            provider_builtin,
        },
        module: None,
    }
}

#[test]
fn g3i_the_layout_comes_with_the_runtime_unit_only() {
    let runtime = rust_runtime::lunar();
    let refused = |provider_builtin: bool, files: Option<RuntimeFiles>| {
        let source = StaticGenerate(move |context: &GenerateContext| {
            result(vec![GenerateUnitResult {
                id: context.units[0].id.clone(),
                runtime: files.clone(),
                ..GenerateUnitResult::default()
            }])
        });
        generate(
            &generator(&runtime, &source),
            GenerateMode::Builtin,
            &[],
            Some(&runtime_unit(provider_builtin)),
        )
        .map(|answers| answers.runtime.unwrap())
    };
    let both = RuntimeFiles {
        ext_layout_h: "h".to_string(),
        ext_layout_rs: Some("rs".to_string()),
    };
    assert_eq!(refused(true, Some(both.clone())).unwrap(), both);
    let message = format!("{:#}", refused(false, Some(both)).unwrap_err());
    assert!(
        message.contains("has an ext_layout_rs, but the runtime provider is no builtin feature"),
        "{message}"
    );
    let message = format!("{:#}", refused(false, None).unwrap_err());
    assert!(message.contains("has no layout files"), "{message}");
    let only_h = RuntimeFiles {
        ext_layout_h: "h".to_string(),
        ext_layout_rs: None,
    };
    let message = format!("{:#}", refused(true, Some(only_h)).unwrap_err());
    assert!(message.contains("has no ext_layout_rs"), "{message}");
    // A feature unit has no layout.
    let fixture = Fixture::new("i");
    assert_refused(
        &fixture,
        |mut answer| {
            answer.runtime = Some(RuntimeFiles::default());
            answer
        },
        "a feature unit has layout files",
    );
}

#[test]
fn g3i_the_layout_module_is_a_file_of_the_providers_own_sources() {
    // The fixture stands in for the provider's staged directory.
    let fixture = Fixture::new("i-module");
    for path in [
        "nested/layout.rs",
        "contrib/x/layout.rs",
        "ffi_bindings.rs",
        "ffi_bindings_generated.rs",
        "layout.gen.rs",
    ] {
        fs::write(fixture.dir.join(path), "// committed\n").unwrap();
    }
    let runtime = rust_runtime::lunar();
    let source = StaticGenerate(|context: &GenerateContext| {
        result(vec![GenerateUnitResult {
            id: context.units[0].id.clone(),
            runtime: Some(RuntimeFiles {
                ext_layout_h: "h".to_string(),
                ext_layout_rs: Some("rs".to_string()),
            }),
            ..GenerateUnitResult::default()
        }])
    });
    let answer = |path: &str| {
        let mut unit = runtime_unit(true);
        unit.module = Some(LayoutModule {
            dir: fixture.dir.clone(),
            path: path.to_string(),
        });
        generate(
            &generator(&runtime, &source),
            GenerateMode::Builtin,
            &[],
            Some(&unit),
        )
    };
    answer("demo_main.rs").unwrap();
    for (path, why) in [
        (
            "nested/layout.rs",
            "has an ext_layout_rs for \"nested/layout.rs\": it is below the nested feature nested",
        ),
        (
            "contrib/x/layout.rs",
            "has an ext_layout_rs for \"contrib/x/layout.rs\": it is below contrib/",
        ),
        (
            "ffi_bindings.rs",
            "has an ext_layout_rs for \"ffi_bindings.rs\", which is generated or a binding file",
        ),
        (
            "ffi_bindings_generated.rs",
            "\"ffi_bindings_generated.rs\", which is generated or a binding file",
        ),
        (
            "layout.gen.rs",
            "\"layout.gen.rs\", which is generated or a binding file",
        ),
        (
            "link.rs",
            "\"link.rs\", which is not a regular file of the provider's staged sources",
        ),
    ] {
        let err = answer(path).unwrap_err();
        assert_eq!(error_report(&err).code, "plugin.hook_failed", "{err:#}");
        let message = format!("{err:#}");
        assert!(message.contains(why), "{message}\nwanted: {why}");
    }
}

#[test]
fn the_runtime_providers_own_unit_and_the_runtime_unit_are_told_apart() {
    let fixture = Fixture::new("provider");
    let runtime = rust_runtime::lunar();
    let unit = FeatureUnit {
        id: "rust/lunar",
        ..fixture.unit()
    };
    let layout = RuntimeFiles {
        ext_layout_h: "h".to_string(),
        ext_layout_rs: None,
    };
    let answer = |runtime_first: bool, both: bool| {
        let layout = layout.clone();
        StaticGenerate(move |_: &GenerateContext| {
            let mut feature = good("rust/lunar");
            if both {
                feature.runtime = Some(layout.clone());
            }
            let layout_unit = GenerateUnitResult {
                id: "rust/lunar".to_string(),
                runtime: Some(layout.clone()),
                ..GenerateUnitResult::default()
            };
            let mut units = vec![feature, layout_unit];
            if runtime_first {
                units.reverse();
            }
            result(units)
        })
    };
    let source = answer(true, false);
    let answers = generate(
        &generator(&runtime, &source),
        GenerateMode::Builtin,
        std::slice::from_ref(&unit),
        Some(&runtime_unit(false)),
    )
    .unwrap();
    assert_eq!(answers.runtime, Some(layout.clone()));
    assert_eq!(answers.features[0].files.len(), 1);
    let source = answer(false, true);
    let err = generate(
        &generator(&runtime, &source),
        GenerateMode::Builtin,
        &[unit],
        Some(&runtime_unit(false)),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("does not tell the feature unit rust/lunar from the runtime unit"),
        "{err:#}"
    );
}

#[test]
fn a_feature_outside_the_scope_with_a_request_is_a_bug() {
    let fixture = Fixture::new("scope");
    let runtime = rust_runtime::lunar();
    let source = StaticGenerate(|_: &GenerateContext| unreachable!("no plugin runs"));
    let inside = BTreeMap::from([("tests/other".to_string(), "lunar".to_string())]);
    let err = generate(
        &Generator {
            runtime: Some(&runtime),
            scope: Scope::Units(&inside),
            source: Some(&source),
        },
        GenerateMode::Builtin,
        &[fixture.unit()],
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("lunar bug: feature tests/demo is outside the Rust runtime's scope"),
        "{err:#}"
    );
    // Nothing to ask starts nothing.
    assert!(
        generate(&Generator::none(), GenerateMode::Module, &[], None)
            .unwrap()
            .features
            .is_empty()
    );
}

#[test]
fn a_layout_whose_extension_feature_is_outside_the_scope_is_a_vendor_error() {
    let runtime = rust_runtime::lunar();
    let generator = Generator {
        runtime: Some(&runtime),
        scope: Scope::Units(&NO_UNITS),
        source: None,
    };
    let err = generate(
        &generator,
        GenerateMode::Builtin,
        &[],
        Some(&runtime_unit(false)),
    )
    .unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.starts_with(
            "E-VENDOR the plan has core/ext, the extension feature that the Rust runtime provider rust/lunar names, but core/ext is outside the runtime's scope"
        ),
        "{message}"
    );
    assert!(!message.contains("lunar bug"), "{message}");
    assert_eq!(
        error_report(&err).hint.as_deref(),
        Some("make core/ext a feature of vendor lunar, or of a vendor that requires it directly")
    );
}

#[test]
fn texts_are_bounded_and_have_no_nul() {
    let fixture = Fixture::new("texts");
    assert_refused(
        &fixture,
        |mut answer| {
            answer.files[0].text = "a\0b".to_string();
            answer
        },
        "has a NUL byte",
    );
    assert_refused(
        &fixture,
        |mut answer| {
            answer.append[0].text = "x".repeat(GENERATE_TEXT_LIMIT + 1);
            answer
        },
        "is longer than",
    );
}

#[test]
fn g3k_a_write_never_replaces_a_file_or_follows_a_link() {
    let fixture = Fixture::new("k");
    let mut spec = fixture.spec.clone();
    let mut answer = good("tests/demo");
    answer.files = vec![file("existing.gen.c", "")];
    answer.append.clear();
    let err = write_feature(&fixture.dir, &mut spec, &answer).unwrap_err();
    assert!(format!("{err:#}").contains("File exists"), "{err:#}");
    assert_eq!(
        fs::read_to_string(fixture.dir.join("existing.gen.c")).unwrap(),
        "int existing;\n"
    );
    let mut answer = good("tests/demo");
    answer.files.clear();
    answer.append = vec![file("link.rs", "// through the link\n")];
    let err = write_feature(&fixture.dir, &mut spec, &answer).unwrap_err();
    assert!(format!("{err:#}").contains("cannot append to"), "{err:#}");
    assert_eq!(
        fs::read_to_string(fixture.dir.join("trace.rs")).unwrap(),
        "// trace\n"
    );
    // The layout module is replaced only as a regular file.
    let err = write_layout_rust(&fixture.dir.join("link.rs"), "x").unwrap_err();
    assert!(format!("{err:#}").contains("cannot write"), "{err:#}");
    let header = fixture.dir.join("include/lunar/ext_layout.h");
    write_layout_header(&header, "h").unwrap();
    assert!(write_layout_header(&header, "again").is_err());
    assert_eq!(fs::read_to_string(header).unwrap(), "h");
}
