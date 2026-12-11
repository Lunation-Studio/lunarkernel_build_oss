// SPDX-License-Identifier: Apache-2.0
//! Source-declared trace events: staging judges them, and the provider's plugin renders
//! the generated C that owns the kernel TRACE_EVENT metadata.
use crate::build::facts::CopyRecord;
use crate::build::manifest::render::V2Feature;
use crate::infra::report::display_text;
use crate::kmi::kernel_types::is_identifier;
use anyhow::{Result, anyhow, bail, ensure};
use lunar_plugin_api::generate::TraceRequest;
use lunar_plugin_api::scan::{TraceDecls, TraceParse, TraceSystem};
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

const GENERATED: &str = "lunar_traces.gen.c";

/// Why the trace system `system` that the plugin read cannot be generated:
/// its name, which names the generated header, is not a C identifier, or
/// a header it includes is not a relative path of plain parts.
pub fn system_problem(system: &TraceSystem) -> Option<String> {
    if !is_identifier(&system.name) {
        return Some(format!(
            "the trace system {} is not named by an identifier",
            display_text(&system.name)
        ));
    }
    system
        .headers
        .iter()
        .find(|header| !header_path(header))
        .map(|header| {
            format!(
                "the trace system {} includes {}, which is not a relative path of plain parts",
                system.name,
                display_text(header)
            )
        })
}

/// Whether `header` is a path that a trace header may include: relative,
/// of letters, digits, `_`, `-`, `.` and `/`, without a `..` part.
fn header_path(header: &str) -> bool {
    !header.is_empty()
        && !header.starts_with('/')
        && header
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_/-.".contains(&byte))
        && !header.split('/').any(|part| part == "..")
}

/// The path of the generated file `name` in the staged copy `dir`: an
/// error unless `name` is one plain file name, so that nothing is written
/// outside `dir`.
fn generated_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None) => Ok(dir.join(name)),
        _ => bail!(
            "the generated trace file {} is not a file name in {}",
            display_text(name),
            dir.display()
        ),
    }
}

/// What the old walk of the staged copy found in one Rust file: why it
/// could not be read as text, or its trace declaration.
enum Found<'a> {
    Text(&'a str),
    Parsed(&'a TraceParse),
}

/// The trace systems of the staged copy `dir` of a feature, from the trace
/// declarations `decls` of its sources and the record `copy` of the files
/// the scan could not read as text, `renames` naming the staged Rust
/// roots: in the order of a walk of `dir` that sorts each directory, each
/// with its staged path relative to `dir`; a file the copy leaves out is
/// left out. The walk read every Rust file as UTF-8 text: the first file
/// that cannot be read so, or whose declaration does not parse, is the
/// error.
fn systems(
    dir: &Path,
    decls: &TraceDecls,
    copy: &CopyRecord,
    renames: &[(String, String)],
) -> Result<Vec<(String, TraceSystem)>> {
    let staged = |path: &str| -> String {
        renames
            .iter()
            .find(|(from, _)| from == path)
            .map_or(path, |(_, to)| to.as_str())
            .to_string()
    };
    let unreadable = copy
        .errors
        .iter()
        .chain(&copy.not_utf8)
        .filter(|(path, _)| path.ends_with(".rs") && !path.starts_with("patches/"))
        .map(|(path, why)| (staged(path), Found::Text(why)));
    let declared = decls
        .files
        .iter()
        .map(|file| (staged(&file.path), Found::Parsed(&file.parsed)));
    let mut files: Vec<(String, Found)> = unreadable
        .chain(declared)
        .filter(|(path, _)| dir.join(path).is_file())
        .collect();
    // A file that cannot be read as text fails before its declaration; paths compare as
    // the walk of `dir` reaches them.
    files.sort_by(|a, b| {
        let text = |found: &Found| !matches!(found, Found::Text(_));
        (Path::new(&a.0), text(&a.1)).cmp(&(Path::new(&b.0), text(&b.1)))
    });
    let mut systems = Vec::new();
    for (relative, found) in files {
        let path = dir.join(&relative);
        match found {
            Found::Text(why) => return Err(anyhow!("{why}")),
            Found::Parsed(TraceParse::System { system }) => {
                if let Some(why) = system_problem(system) {
                    return Err(anyhow!(why).context(format!("scan {}", path.display())));
                }
                systems.push((relative, system.clone()));
            }
            Found::Parsed(TraceParse::Error { chain }) => {
                return Err(chain_error(chain).context(format!("scan {}", path.display())));
            }
        }
    }
    Ok(systems)
}

/// The error whose chain is `chain`, outermost first.
fn chain_error(chain: &[String]) -> anyhow::Error {
    let mut links = chain.iter().rev();
    let mut err = anyhow!(links.next().cloned().unwrap_or_default());
    for link in links {
        err = err.context(link.clone());
    }
    err
}

/// Judges the trace declarations of the feature `v2` staged in `dir`, `renames` naming
/// its staged Rust roots, before anything is generated: the systems the plugin is to
/// render, by the staged file each is appended to, in walk order. The runtime provider
/// (`provider`) declares the trace macros and generates none.
pub fn judge(
    dir: &Path,
    v2: &V2Feature,
    renames: &[(String, String)],
    provider: bool,
) -> Result<Vec<TraceRequest>> {
    if provider {
        return Ok(Vec::new());
    }
    let systems = systems(dir, v2.facts.trace_decls()?, &v2.facts.copy, renames)?;
    if systems.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = BTreeSet::new();
    let mut events = BTreeSet::new();
    for (_, system) in &systems {
        ensure!(
            names.insert(&system.name),
            "duplicate trace system {}",
            system.name
        );
        for e in &system.events {
            ensure!(events.insert(&e.name), "duplicate trace event {}", e.name);
        }
    }
    let roots = v2
        .build
        .object
        .iter()
        .flat_map(|o| o.get_ref().all_sources())
        .filter(|s| s.ends_with(".rs"))
        .count();
    ensure!(
        roots == 1 && v2.build.object.len() == 1,
        "trace generation requires one Rust root and one composite feature object"
    );
    ensure!(
        !dir.join(GENERATED).exists(),
        "generated trace C already exists"
    );
    for (_, system) in &systems {
        let output = generated_path(dir, &format!("{}.gen.h", system.name))?;
        ensure!(!output.exists(), "generated trace header already exists");
    }
    Ok(systems
        .into_iter()
        .map(|(path, system)| TraceRequest { path, system })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use lunar_plugin_api::generate::{FeatureRequest, GenerateMode, GenerateRequest};
    use lunar_plugin_api::scan::{
        TraceArgument, TraceEvent, TraceField, TraceFieldKind, TraceFile,
    };

    use super::*;
    use crate::build::facts::FeatureFacts;
    use crate::build::generate_recorded::{answer, objects_of, render};
    use crate::build::manifest::{Manifest, Options, objects::BuildSpec};
    use crate::infra::generated::BUILD_MARKER;

    /// The header that the recorded plugin renders for `system`, declared in the root
    /// of a feature of one object.
    fn header(system: &TraceSystem) -> String {
        let request = FeatureRequest {
            objects: objects_of(
                &BuildSpec::parse(
                    "object = [{name = \"demo\", sources = [\"main.rs\"], when = \"enable\"}]",
                )
                .unwrap(),
            ),
            traces: vec![TraceRequest {
                path: "main.rs".into(),
                system: system.clone(),
            }],
            ..FeatureRequest::default()
        };
        let found = answer(GenerateMode::Builtin, GenerateRequest::Feature(request));
        let path = format!("{}.gen.h", system.name);
        found
            .files
            .into_iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("no file {path}"))
            .text
    }

    /// Stages the trace events of the feature `v2` staged in `dir`, as a build does:
    /// judged by core, rendered by the recorded plugin, checked and written.
    fn generate(dir: &Path, v2: &mut V2Feature, renames: &[(String, String)]) -> Result<()> {
        let request = FeatureRequest {
            objects: objects_of(&v2.build),
            traces: judge(dir, v2, renames, false)?,
            ..FeatureRequest::default()
        };
        render(dir, &mut v2.build, GenerateMode::Builtin, request)
    }

    fn argument(name: &str, rust: &str, c: &str, raw: &str, readers: &[&str]) -> TraceArgument {
        TraceArgument {
            name: name.into(),
            rust: rust.into(),
            c: c.into(),
            raw: raw.into(),
            readers: readers.iter().map(|r| r.to_string()).collect(),
        }
    }

    fn field(name: &str, source: &str, kind: TraceFieldKind) -> TraceField {
        TraceField {
            name: name.into(),
            source: source.into(),
            kind,
        }
    }

    fn scalar(ty: &str) -> TraceFieldKind {
        TraceFieldKind::Scalar { ty: ty.into() }
    }

    /// The system `name` of one event `tick(pid: i32, comm: &[u8; 16], msg: &CStr)`
    /// whose pid has the C type `pid_t`.
    fn event_system(name: &str) -> TraceSystem {
        const CHAR_POINTER: &str = "*const lunar::ffi::c_char";
        TraceSystem {
            name: name.into(),
            headers: Vec::new(),
            events: vec![TraceEvent {
                name: "tick".into(),
                args: vec![
                    argument("pid", "i32", "int", "i32", &[]),
                    argument("comm", "&[u8;16]", "const char *", CHAR_POINTER, &[]),
                    argument("msg", "&core::ffi::CStr", "const char *", CHAR_POINTER, &[]),
                ],
                fields: vec![
                    field("pid", "pid", scalar("pid_t")),
                    field(
                        "comm",
                        "comm",
                        TraceFieldKind::Array {
                            ty: "char".into(),
                            len: 16,
                        },
                    ),
                    field("msg", "msg", TraceFieldKind::String),
                ],
                print: r#""pid=%d comm=%s msg=%s", __entry->pid, __entry->comm, __get_str(msg)"#
                    .into(),
            }],
        }
    }

    /// The system `demo` of one event `sample(view: Option<View<'_>>, value: u32)` that
    /// records the pid of a nullable view.
    fn pointer_system() -> TraceSystem {
        const RAW: &str = "<Option<View<'static>> as lunar::trace::Argument>::Raw";
        TraceSystem {
            name: "demo".into(),
            headers: Vec::new(),
            events: vec![TraceEvent {
                name: "sample".into(),
                args: vec![
                    argument(
                        "view",
                        "Option<View<'_>>",
                        "struct sample *",
                        RAW,
                        &["nullable:pid"],
                    ),
                    argument("value", "u32", "unsigned int", "u32", &[]),
                ],
                fields: vec![
                    field("pid", "view ? view->pid : -1", scalar("pid_t")),
                    field("value", "value", scalar("u32")),
                ],
                print: r#""pid=%d value=%u", __entry->pid, __entry->value"#.into(),
            }],
        }
    }

    fn declared(path: &str, system: TraceSystem) -> TraceFile {
        TraceFile {
            path: path.into(),
            parsed: TraceParse::System { system },
        }
    }

    #[test]
    fn default_fields_and_dynamic_strings_preserve_schema() {
        let header = header(&event_system("demo"));
        assert!(header.contains("TP_PROTO(int pid, const char * comm, const char * msg)"));
        assert!(header.contains("__field(pid_t, pid)"));
        assert!(header.contains("__array(char, comm, 16)"));
        assert!(header.contains("__string(msg, msg)"));
        assert!(header.contains("__assign_str(msg);"));
        assert!(header.contains(
            r#"TP_printk("pid=%d comm=%s msg=%s", __entry->pid, __entry->comm, __get_str(msg))"#
        ));
    }

    #[test]
    fn argument_record_and_print_orders_are_independent() {
        const RAW: &str = "<Option<View<'static,(u32,u64)>> as lunar::trace::Argument>::Raw";
        let system = TraceSystem {
            name: "demo".into(),
            headers: vec!["demo.h".into()],
            events: vec![TraceEvent {
                name: "sample".into(),
                args: vec![
                    argument("active", "bool", "bool", "bool", &[]),
                    argument(
                        "view",
                        "Option<View<'_,(u32,u64)>>",
                        "const struct sample *",
                        RAW,
                        &["member:cpu", "bits:mask"],
                    ),
                    argument("tail", "u64", "unsigned long long", "u64", &[]),
                ],
                fields: vec![
                    field("second", "view->mask->bits[0]", scalar("u32")),
                    field("tail", "tail", scalar("u64")),
                    field("first", "view->cpu", scalar("int")),
                    field("async", "active", scalar("bool")),
                ],
                print: r#""a=%u b=%d", __entry->second, __entry->first"#.into(),
            }],
        };
        let generated = header(&system);
        assert!(generated.contains("#include \"demo.h\""));
        assert!(generated.contains(
            "TP_PROTO(bool active, const struct sample * view, unsigned long long tail)"
        ));
        assert!(generated.contains("TP_ARGS(active, view, tail)"));
        assert!(generated.contains("__field(u32, second)\n  __field(u64, tail)\n  __field(int, first)\n  __field(bool, async)"));
        assert!(generated.contains("__entry->second = view->mask->bits[0];"));
        assert!(generated.contains("__entry->async = active;"));
        assert!(generated.contains(r#"TP_printk("a=%u b=%d", __entry->second, __entry->first)"#));
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-traces-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("README.md"),
            "# Demo\n\nExercises trace generation.\n",
        )
        .unwrap();
        dir
    }

    /// A feature `test/demo` of one object over `main.rs` whose sources declare `files`.
    fn feature(files: Vec<TraceFile>) -> V2Feature {
        let facts = FeatureFacts {
            trace_decls: Ok(TraceDecls { files }),
            ..FeatureFacts::default()
        };
        V2Feature {
            id: "test/demo".into(),
            manifest: Manifest::parse("name = \"Demo\"\n[origin]\nkind = \"original\"\n").unwrap(),
            options: Options::parse("test/demo", "[enable]\ntype = \"tristate\"\n").unwrap(),
            build: BuildSpec::parse(
                "object = [{name = \"demo\", sources = [\"main.rs\"], when = \"enable\"}]",
            )
            .unwrap(),
            vendor: "lunar".to_string(),
            generate_modinfo: false,
            contributors: Vec::new(),
            facts: Arc::new(facts),
        }
    }

    #[test]
    fn generation_attaches_each_abi_proof_to_its_system_module() {
        let dir = test_dir("generate");
        let root = "mod strings;\nmod trace;\n";
        fs::write(dir.join("main.rs"), root).unwrap();
        fs::write(dir.join("strings.rs"), "// strings\n").unwrap();
        fs::write(dir.join("trace.rs"), "// trace\n").unwrap();
        let mut v2 = feature(vec![
            declared("strings.rs", event_system("strings")),
            declared("trace.rs", pointer_system()),
            declared("patches/left_out.rs", event_system("left_out")),
        ]);
        // The provider of the Rust runtime asks for none of its trace events.
        assert!(judge(&dir, &v2, &[], true).unwrap().is_empty());
        generate(&dir, &mut v2, &[]).unwrap();
        assert_eq!(fs::read_to_string(dir.join("main.rs")).unwrap(), root);
        let pointer = fs::read_to_string(dir.join("trace.rs")).unwrap();
        assert!(pointer.contains("mod __lunar_trace_types"));
        assert!(pointer.contains("pub(crate) type sample = unsafe extern \"C\" fn(<Option<View<'static>> as lunar::trace::Argument>::Raw, u32);"));
        assert!(pointer.contains("check_reader::<Option<View<'static>>>(\"nullable:pid\")"));
        let strings = fs::read_to_string(dir.join("strings.rs")).unwrap();
        assert!(strings.contains("mod __lunar_trace_types"));
        assert!(strings.contains("type tick = unsafe extern \"C\" fn(i32, *const lunar::ffi::c_char, *const lunar::ffi::c_char)"));
        assert_eq!(
            fs::read_to_string(dir.join(GENERATED)).unwrap(),
            format!(
                "/* {BUILD_MARKER} */\n#define CREATE_TRACE_POINTS\n#define CREATE_RUST_TRACE_POINTS\n#include \"strings.gen.h\"\n#include \"demo.gen.h\"\n"
            ),
        );
        assert_eq!(v2.build.object[0].get_ref().sources, ["main.rs", GENERATED]);
        assert_eq!(v2.build.flags.local_include_dirs, ["."]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn staged_roots_are_read_under_their_staged_names_in_walk_order() {
        let dir = test_dir("staged");
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("a-b")).unwrap();
        fs::write(dir.join("demo_main.rs"), "mod a;\n").unwrap();
        fs::write(dir.join("a/x.rs"), "// a\n").unwrap();
        fs::write(dir.join("a-b/x.rs"), "// a-b\n").unwrap();
        let named = |system: &str, event: &str| {
            let mut found = event_system(system);
            found.events[0].name = event.into();
            found
        };
        let mut v2 = feature(vec![
            declared("a-b/x.rs", named("dashed", "dashed_tick")),
            declared("a/x.rs", named("nested", "nested_tick")),
            declared("main.rs", pointer_system()),
        ]);
        let renames = [("main.rs".to_string(), "demo_main.rs".to_string())];
        v2.build.object[0].get_mut().sources = vec!["demo_main.rs".into()];
        generate(&dir, &mut v2, &renames).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(GENERATED)).unwrap(),
            format!(
                "/* {BUILD_MARKER} */\n#define CREATE_TRACE_POINTS\n#define CREATE_RUST_TRACE_POINTS\n#include \"nested.gen.h\"\n#include \"dashed.gen.h\"\n#include \"demo.gen.h\"\n"
            ),
        );
        let root = fs::read_to_string(dir.join("demo_main.rs")).unwrap();
        assert!(root.contains("pub(crate) type sample ="));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_system_whose_name_is_a_path_writes_nothing() {
        let dir = test_dir("escape");
        let feature_dir = dir.join("feature");
        fs::create_dir_all(&feature_dir).unwrap();
        fs::write(feature_dir.join("main.rs"), "// main\n").unwrap();
        let mut v2 = feature(vec![declared("main.rs", event_system("../escape"))]);
        let err = generate(&feature_dir, &mut v2, &[]).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "scan {}: the trace system ../escape is not named by an identifier",
                feature_dir.join("main.rs").display()
            )
        );
        assert!(!dir.join("escape.gen.h").exists());
        assert!(!feature_dir.join(GENERATED).exists());
        assert!(generated_path(&dir, "../x.gen.h").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rust_file_that_is_not_utf8_fails_where_the_walk_reaches_it() {
        /// What reading bytes that are not UTF-8 as text gives.
        const NOT_UTF8: &str = "stream did not contain valid UTF-8";
        let dir = test_dir("not-utf8");
        fs::write(dir.join("main.rs"), "mod a;\nmod b;\n").unwrap();
        fs::write(dir.join("a.rs"), "// a\n").unwrap();
        fs::write(dir.join("b.rs"), [0xff, b'\n']).unwrap();
        let mut v2 = feature(vec![declared("a.rs", event_system("first"))]);
        let facts = Arc::make_mut(&mut v2.facts);
        facts
            .copy
            .not_utf8
            .insert("b.rs".to_string(), NOT_UTF8.to_string());
        let err = generate(&dir, &mut v2, &[]).unwrap_err();
        assert_eq!(format!("{err:#}"), NOT_UTF8);
        assert!(!dir.join(GENERATED).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_first_declaration_that_does_not_parse_fails_with_its_staged_path() {
        let dir = test_dir("broken");
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::write(dir.join("main.rs"), "mod a;\n").unwrap();
        fs::write(dir.join("a/x.rs"), "// a\n").unwrap();
        fs::write(dir.join("a.rs"), "// a\n").unwrap();
        let broken = |path: &str, line: &str| TraceFile {
            path: path.into(),
            parsed: TraceParse::Error {
                chain: vec![line.into(), "unsupported attribute".into()],
            },
        };
        let mut v2 = feature(vec![
            broken("a.rs", "trace event at line 2"),
            broken("a/x.rs", "trace event at line 7"),
        ]);
        let err = generate(&dir, &mut v2, &[]).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "scan {}: trace event at line 7: unsupported attribute",
                dir.join("a/x.rs").display()
            )
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_system_header_includes_its_declared_headers() {
        let dir = test_dir("diff");
        fs::write(dir.join("main.rs"), "mod strings;\nmod trace;\n").unwrap();
        fs::write(dir.join("strings.rs"), "// strings\n").unwrap();
        fs::write(dir.join("trace.rs"), "// trace\n").unwrap();
        let mut with_header = event_system("strings");
        with_header.headers = vec!["ffi/demo.h".into()];
        let mut v2 = feature(vec![
            declared("strings.rs", with_header),
            declared("trace.rs", pointer_system()),
        ]);
        generate(&dir, &mut v2, &[]).unwrap();
        let strings = fs::read_to_string(dir.join("strings.gen.h")).unwrap();
        assert!(strings.contains("#include \"ffi/demo.h\"\n"), "{strings}");
        assert!(strings.contains("__string(msg, msg)"), "{strings}");
        assert!(dir.join("demo.gen.h").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_staged_root_takes_the_trace_file_and_keeps_its_include_dirs() {
        let dir = test_dir("diff-staged");
        fs::write(dir.join("demo_main.rs"), "// main\n").unwrap();
        let mut v2 = feature(vec![declared("main.rs", pointer_system())]);
        v2.build.object[0].get_mut().sources = vec!["demo_main.rs".into()];
        v2.build.flags.local_include_dirs = vec!["include".into(), ".".into()];
        let renames = [("main.rs".to_string(), "demo_main.rs".to_string())];
        generate(&dir, &mut v2, &renames).unwrap();
        assert_eq!(
            v2.build.object[0].get_ref().sources,
            ["demo_main.rs", GENERATED]
        );
        assert_eq!(v2.build.flags.local_include_dirs, ["include", "."]);
        assert!(
            fs::read_to_string(dir.join("demo_main.rs"))
                .unwrap()
                .contains("mod __lunar_trace_types")
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
