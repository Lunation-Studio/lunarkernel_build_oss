// SPDX-License-Identifier: Apache-2.0
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

use lunar_plugin_api::scan::{
    ExportFile, FacadeFile, FacadeItem, FacadeKind, FacadeUse, FacadeUses, ScanView,
};

use super::*;
use crate::build::manifest;
use crate::plugin::scan::{ScanRequest, UnitAnswer};
use crate::plugin::scan_input::UnitInput;

const FEATURE: &str = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";

const RUNTIME: &str = "[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n";

const ROOT_VENDOR: &str = "schema = 1\nid = \"lunar\"\nname = \"lunar\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nmembers = [\"oems/x\"]\nplugins = [\"plugins/lunar-rust\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

/// A member vendor that does not require `lunar`: outside the runtime's
/// scope.
const MEMBER_VENDOR: &str = "schema = 1\nid = \"lunar-x\"\nname = \"x\"\nnamespace = \"oems/x\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn feature(root: &Path, id: &str, manifest: &str, files: &[(&str, &str)]) {
    write(root, &format!("{id}/manifest.toml"), manifest);
    write(
        root,
        &format!("{id}/README.md"),
        "# F\n\nA facts fixture.\n",
    );
    for (file, text) in files {
        write(root, &format!("{id}/{file}"), text);
    }
}

fn tree(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lunar-facts-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

/// A feature of two Rust files, a C file and a text file.
const RUST_FILES: &[(&str, &str)] = &[
    ("main.rs", "fn main() {}\n"),
    ("util.rs", "fn util() {}\n"),
    ("x.c", "int x;\n"),
    ("notes.txt", "notes\n"),
];

/// The files that a complete empty `native_exports` of `RUST_FILES` lists.
fn export_files() -> Vec<ExportFile> {
    ["main.rs", "util.rs"]
        .into_iter()
        .map(|path| ExportFile {
            path: path.to_string(),
            ..ExportFile::default()
        })
        .collect()
}

/// A tree with the runtime `rust/lunar` of the root vendor, the Rust
/// features `core/r` in its scope and `oems/x/r` outside it, and the
/// feature `core/doc` without sources.
fn scoped_tree(name: &str) -> PathBuf {
    let root = tree(name);
    write(&root, "vendor.toml", ROOT_VENDOR);
    write(&root, "oems/x/vendor.toml", MEMBER_VENDOR);
    feature(
        &root,
        "rust/lunar",
        &format!("{FEATURE}{RUNTIME}"),
        &[("lib.rs", "pub mod ffi;\n")],
    );
    feature(&root, "core/r", FEATURE, RUST_FILES);
    feature(&root, "oems/x/r", FEATURE, RUST_FILES);
    feature(&root, "core/doc", FEATURE, &[]);
    root
}

/// A source that records each request and answers it with `answer`.
struct Recorder<F: Fn(&ScanRequest) -> Result<ScanOutput>> {
    requests: RefCell<Vec<ScanRequest>>,
    answer: F,
}

impl<F: Fn(&ScanRequest) -> Result<ScanOutput>> FactSource for &Recorder<F> {
    fn facts(&self, request: &ScanRequest) -> Result<ScanOutput> {
        self.requests.borrow_mut().push(request.clone());
        (self.answer)(request)
    }
}

fn recorder<F: Fn(&ScanRequest) -> Result<ScanOutput>>(answer: F) -> Recorder<F> {
    Recorder {
        requests: RefCell::new(Vec::new()),
        answer,
    }
}

fn input(id: &str) -> UnitInput {
    UnitInput {
        id: id.to_string(),
        host: PathBuf::from(id),
        dir: format!("src/{id}"),
        files: Vec::new(),
        unread: Vec::new(),
        errors: BTreeMap::new(),
        not_utf8: BTreeMap::new(),
        rejected: Vec::new(),
        unlistable: Vec::new(),
        definitions: BTreeMap::new(),
    }
}

/// An answer to `request` whose units have the facts `facts`.
fn answered(request: &ScanRequest, facts: &ScanFacts) -> ScanOutput {
    ScanOutput {
        plugin: "lunar-rust".to_string(),
        from: "vendor:lunar".to_string(),
        origin: crate::plugin::scan::ScanOrigin::WorkingTree,
        gates: Vec::new(),
        digest: String::new(),
        units: request
            .units
            .iter()
            .map(|unit| UnitOutcome {
                input: input(&unit.id),
                answer: Some(UnitAnswer {
                    gates: Vec::new(),
                    facts: facts.clone(),
                    bad_facts: BTreeMap::new(),
                }),
            })
            .collect(),
    }
}

#[test]
fn reading_facts_that_were_never_attached_is_a_bug_of_lunar() {
    let pending = IndexedFeature {
        id: "core/r".to_string(),
        texts: [("manifest.toml".to_string(), FEATURE.to_string())].into(),
        paths: vec!["main.rs".to_string()],
        aliases: Vec::new(),
        visibility: None,
        facts: FactState::Pending,
    };
    let err = pending.facts().unwrap_err();
    assert_eq!(
        err.to_string(),
        "lunar bug: the source facts of core/r were not read"
    );
    let err = manifest::parse(&pending, manifest::VendorOf::ROOT, &mut Vec::new()).unwrap_err();
    assert_eq!(
        err.to_string(),
        "lunar bug: the source facts of core/r were not read"
    );
}

#[test]
fn without_a_runtime_every_rust_feature_has_complete_empty_facts() {
    let root = tree("no-runtime");
    feature(&root, "core/r", FEATURE, RUST_FILES);
    feature(&root, "core/doc", FEATURE, &[]);
    let index = VendorIndex::from_dir(&root).unwrap();
    let rust = &index.features["core/r"];
    let facts = rust.facts().unwrap();
    assert_eq!(facts.native_exports.as_ref().unwrap().files, export_files());
    let c_files: Vec<&str> = facts
        .c_data_sites
        .as_ref()
        .unwrap()
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(c_files, ["x.c"]);
    assert_eq!(*facts, FeatureFacts::outside(rust, "lunar"));
    // Without sources there is nothing to read.
    assert_eq!(index.features["core/doc"].facts, FactState::None);
    assert_eq!(
        *index.features["core/doc"].facts().unwrap(),
        FeatureFacts::empty()
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_feature_outside_the_runtime_scope_has_complete_empty_facts_and_one_inside_the_answer() {
    let root = scoped_tree("scope");
    let mut index = VendorIndex::from_dir(&root).unwrap();
    // The runtime decides the scope when the facts are attached.
    assert_eq!(index.features["oems/x/r"].facts, FactState::Pending);
    let answer = ScanFacts {
        native_exports: Some(Fact::Complete {
            value: NativeExports {
                files: export_files(),
                roots: Vec::new(),
            },
        }),
        ..ScanFacts::default()
    };
    let source = recorder(|request| Ok(answered(request, &answer)));
    attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
    // One full scan of the features in scope, those without sources
    // included, as a check of the whole tree asks.
    let requests = source.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].view, ScanView::Full);
    assert_eq!(requests[0].root, root);
    let ids: Vec<&str> = requests[0].units.iter().map(|u| u.id.as_str()).collect();
    assert_eq!(ids, ["core/doc", "core/r", "rust/lunar"]);
    let outside = &index.features["oems/x/r"];
    assert_eq!(
        *outside.facts().unwrap(),
        FeatureFacts::outside(outside, "lunar-x")
    );
    let inside = index.features["core/r"].facts().unwrap();
    assert_eq!(
        inside.native_exports.as_ref().unwrap().files,
        export_files()
    );
    // What the answer leaves out is not read.
    assert_eq!(
        inside.abi,
        Err(Unread::of_chain(vec![
            "the plugin does not answer abi".to_string()
        ]))
    );
    assert_eq!(index.features["core/doc"].facts, FactState::None);
    // Attached facts are not scanned again.
    drop(requests);
    attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
    assert_eq!(source.requests.borrow().len(), 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_rust_source_the_copy_could_not_read_fails_with_the_error_of_the_index() {
    let root = scoped_tree("unread-rust");
    let mut index = VendorIndex::from_dir(&root).unwrap();
    const DENIED: &str = "Permission denied (os error 13)";
    let source = recorder(|request| {
        let mut output = answered(request, &ScanFacts::default());
        for outcome in &mut output.units {
            let input = &mut outcome.input;
            input.host = root.join(&input.id);
            if input.id == "core/r" {
                for path in ["patches/p.rs", "util.rs"] {
                    input.unread.push(path.to_string());
                    input.errors.insert(path.to_string(), DENIED.to_string());
                }
            }
        }
        Ok(output)
    });
    attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
    // The first in path order, wherever it is.
    let feature = &index.features["core/r"];
    let err = manifest::parse(feature, manifest::VendorOf::ROOT, &mut Vec::new()).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        format!(
            "cannot read the modules facts of the sources: cannot read {}: {DENIED}",
            root.join("core/r/patches/p.rs").display()
        )
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_path_the_copy_could_not_list_or_read_fails_with_the_error_of_the_index() {
    const DENIED: &str = "Permission denied (os error 13)";
    // Each copy record of core/r, read after the index listed the tree,
    // and the path whose error the facts give.
    type Record = fn(&mut UnitInput);
    let cases: [(&str, Record, &str); 6] = [
        (
            "unlistable-dir",
            |input| {
                input
                    .unlistable
                    .push(("sub".to_string(), DENIED.to_string()))
            },
            "core/r/sub",
        ),
        (
            "unlistable-unit",
            |input| input.unlistable.push((String::new(), DENIED.to_string())),
            "core/r",
        ),
        (
            // What the copy of a unit nested in another gets when it could
            // not look at a directory above it.
            "unseen-above",
            |input| {
                input.errors.insert(String::new(), DENIED.to_string());
            },
            "core/r",
        ),
        (
            "unopened-dir",
            |input| {
                input.files.push("sub".to_string());
                input.unread.push("sub".to_string());
                input.errors.insert("sub".to_string(), DENIED.to_string());
            },
            "core/r/sub",
        ),
        (
            // The first in path order: sub/ comes before sub.rs.
            "first-in-path-order",
            |input| {
                input
                    .errors
                    .insert("sub.rs".to_string(), DENIED.to_string());
                input
                    .unlistable
                    .push(("sub".to_string(), DENIED.to_string()));
            },
            "core/r/sub",
        ),
        (
            // A C source that could not be read, though no reader of C
            // needs the facts.
            "unread-c",
            |input| {
                input.unread.push("x.c".to_string());
                input.errors.insert("x.c".to_string(), DENIED.to_string());
            },
            "core/r/x.c",
        ),
    ];
    for (name, record, failed) in cases {
        let root = scoped_tree(name);
        let source = recorder(|request| {
            let mut output = answered(request, &ScanFacts::default());
            for outcome in &mut output.units {
                outcome.input.host = root.join(&outcome.input.id);
                if outcome.input.id == "core/r" {
                    record(&mut outcome.input);
                }
            }
            Ok(output)
        });
        let expected = format!(
            "cannot read the modules facts of the sources: cannot read {}: {DENIED}",
            root.join(failed).display()
        );
        // A command that reads the index.
        let mut index = VendorIndex::from_dir(&root).unwrap();
        attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
        let feature = &index.features["core/r"];
        let err = manifest::parse(feature, manifest::VendorOf::ROOT, &mut Vec::new()).unwrap_err();
        assert_eq!(format!("{err:#}"), expected, "{name}");
        // A build, in the staged view.
        let index = VendorIndex::from_dir(&root).unwrap();
        let ids = ["core/r".to_string()];
        let units = Units::of(&index, ids.iter().map(String::as_str)).unwrap();
        let scanned = Scanned::new(&root, ScanView::Staged, units, Some(&&source)).unwrap();
        let found = staged(&index, &scanned, &ids).unwrap();
        let err = found["core/r"].modules().unwrap_err();
        assert_eq!(format!("{err:#}"), expected, "{name}");
        let _ = fs::remove_dir_all(&root);
    }
}

/// An answer to `request` from the copy of its tree, as the plugin runner
/// gives it: the copy record of each unit, and empty facts for each unit
/// handed to the plugin. The copy cannot look at the names `denied`.
fn copied(request: &ScanRequest, denied: &[&str]) -> ScanOutput {
    let ids: Vec<String> = request.units.iter().map(|unit| unit.id.clone()).collect();
    let dest = request.root.with_extension("copy");
    let _ = fs::remove_dir_all(&dest);
    let names: Vec<std::ffi::OsString> = denied.iter().map(Into::into).collect();
    crate::plugin::tree::DENIED.set(names);
    let input = crate::plugin::scan_input::copy(&request.root, &ids, &[], &dest);
    crate::plugin::tree::DENIED.take();
    let _ = fs::remove_dir_all(&dest);
    let mut output = answered(request, &ScanFacts::default());
    output.units = input
        .unwrap()
        .units
        .into_iter()
        .map(|input| UnitOutcome {
            answer: input.handed().then(|| UnitAnswer {
                gates: Vec::new(),
                facts: ScanFacts::default(),
                bad_facts: BTreeMap::new(),
            }),
            input,
        })
        .collect();
    output
}

#[test]
fn a_name_the_copy_could_not_look_at_fails_the_unit_whatever_it_is() {
    let root = scoped_tree("unseen-dir-named-c");
    // Named like a C source, but a directory of Rust sources.
    fs::remove_file(root.join("core/r/x.c")).unwrap();
    write(&root, "core/r/x.c/lib.rs", "fn x() {}\n");
    let source = recorder(|request| Ok(copied(request, &["x.c"])));
    let expected = format!(
        "cannot read the modules facts of the sources: cannot read {}: {}",
        root.join("core/r/x.c").display(),
        std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    );
    // A command that reads the index.
    let mut index = VendorIndex::from_dir(&root).unwrap();
    attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
    let feature = &index.features["core/r"];
    let err = manifest::parse(feature, manifest::VendorOf::ROOT, &mut Vec::new()).unwrap_err();
    assert_eq!(format!("{err:#}"), expected);
    // A build, in the staged view.
    let index = VendorIndex::from_dir(&root).unwrap();
    let ids = ["core/r".to_string()];
    let units = Units::of(&index, ids.iter().map(String::as_str)).unwrap();
    let scanned = Scanned::new(&root, ScanView::Staged, units, Some(&&source)).unwrap();
    let found = staged(&index, &scanned, &ids).unwrap();
    let err = found["core/r"].modules().unwrap_err();
    assert_eq!(format!("{err:#}"), expected);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_scan_that_fails_keeps_the_code_and_guidance_of_its_error() {
    use crate::infra::error::{ConfigError, error_report, explicit_code};
    let missing = || {
        ConfigError::new("the plugin is not fetched")
            .with_code("plugin.missing")
            .with_hint("fetch the plugins of the vendor")
            .with_next("lunar plugin fetch")
    };
    // The coded error itself, and below a layer of context.
    type Wrap = fn(ConfigError) -> anyhow::Error;
    let cases: [(&str, Wrap, &str); 2] = [
        ("failed-coded", anyhow::Error::new, ""),
        (
            "failed-coded-context",
            |err| anyhow::Error::new(err).context("cannot set up the scan"),
            "cannot set up the scan: ",
        ),
    ];
    for (name, wrap, context) in cases {
        let root = scoped_tree(name);
        let mut index = VendorIndex::from_dir(&root).unwrap();
        let failing = |_: &VendorIndex| -> Result<ScanRunner> { Err(wrap(missing())) };
        attach_with(&mut index, None, &failing).unwrap();
        let feature = &index.features["core/r"];
        let err = manifest::parse(feature, manifest::VendorOf::ROOT, &mut Vec::new()).unwrap_err();
        // The text is the chain, as before; the report is the error's.
        assert_eq!(
            format!("{err:#}"),
            format!(
                "cannot read the modules facts of the sources: {context}the plugin is not fetched"
            )
        );
        let report = error_report(&err);
        assert_eq!(report.code, "plugin.missing", "{name}");
        assert_eq!(
            report.hint.as_deref(),
            Some("fetch the plugins of the vendor")
        );
        assert_eq!(report.next, vec!["lunar plugin fetch".to_string()]);
        assert_eq!(explicit_code(&err), Some("plugin.missing"), "{name}");
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn a_scan_that_fails_leaves_the_facts_in_scope_unread_with_why() {
    let root = scoped_tree("failed");
    let mut index = VendorIndex::from_dir(&root).unwrap();
    let failing = |_: &VendorIndex| -> Result<ScanRunner> {
        Err(anyhow!("the plugin is not fetched").context("cannot set up the scan"))
    };
    attach_with(&mut index, None, &failing).unwrap();
    let inside = index.features["core/r"].facts().unwrap();
    assert_eq!(
        inside.glue,
        Err(Unread::of_chain(vec![
            "cannot set up the scan".to_string(),
            "the plugin is not fetched".to_string(),
        ]))
    );
    // Nothing else is known of the sources: the index does not read them.
    assert!(inside.imports.is_err());
    assert!(inside.facades.is_empty());
    // Outside the scope nothing depends on the plugin.
    assert!(index.features["oems/x/r"].facts().unwrap().glue.is_ok());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_commit_is_laid_out_for_the_scan() {
    let root = scoped_tree("commit");
    let tmp = std::env::temp_dir();
    let git = |args: &[&str]| crate::infra::git::run_in(&tmp, &root, args).unwrap();
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-q",
        "-m",
        "t",
    ]);
    let mut index = VendorIndex::from_commit(&tmp, &root, "HEAD").unwrap();
    let scratch = root.with_extension("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let seen = RefCell::new(Vec::new());
    let source = recorder(|request| {
        let main = request.root.join("core/r/main.rs");
        seen.borrow_mut().push(fs::read_to_string(main).unwrap());
        Ok(answered(request, &ScanFacts::default()))
    });
    attach_with(&mut index, Some(&scratch), &|_| Ok(&source)).unwrap();
    assert_eq!(*seen.borrow(), ["fn main() {}\n"]);
    assert_eq!(source.requests.borrow()[0].root, scratch);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&scratch);
}

#[test]
fn a_working_tree_is_laid_out_when_a_scratch_is_given() {
    // attach gives a scratch to an index of several repositories, whose
    // main part may be a working tree.
    let root = scoped_tree("tree-scratch");
    let mut index = VendorIndex::from_dir(&root).unwrap();
    let scratch = root.with_extension("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let seen = RefCell::new(Vec::new());
    let source = recorder(|request| {
        let main = request.root.join("core/r/main.rs");
        seen.borrow_mut().push(fs::read_to_string(main).unwrap());
        Ok(answered(request, &ScanFacts::default()))
    });
    attach_with(&mut index, Some(&scratch), &|_| Ok(&source)).unwrap();
    assert_eq!(*seen.borrow(), ["fn main() {}\n"]);
    assert_eq!(source.requests.borrow()[0].root, scratch);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&scratch);
}

/// The facade `name` of `lunar_core` under the `cfg` `cfg`.
fn facade_item(name: &str, cfg: Option<&str>) -> FacadeItem {
    FacadeItem {
        krate: "lunar_core".to_string(),
        name: name.to_string(),
        kind: FacadeKind::Module,
        cfg: cfg.map(str::to_string),
        file: "core/lib.rs".to_string(),
        line: 1,
    }
}

/// A use of the facade `item` of `lunar_core` at `line` under `gates`.
fn facade_use(line: u32, item: &str, gates: &[&str]) -> FacadeUse {
    FacadeUse {
        line,
        krate: "lunar_core".to_string(),
        item: item.to_string(),
        gates: gates.iter().map(|gate| gate.to_string()).collect(),
    }
}

#[test]
fn ungated_facade_uses_name_the_feature_whose_enable_symbol_gates_the_facade() {
    let root = scoped_tree("facades");
    let enable = [("config.toml", "[enable]\n")];
    for id in ["core/ctx", "core/state", "core/stats", "core/boost"] {
        feature(&root, id, FEATURE, &enable);
    }
    // Two features with one enable symbol: neither is the facade's.
    let twin = [("config.toml", "[enable]\nsymbol = \"LUNAR_TWIN\"\n")];
    feature(&root, "core/twin_a", FEATURE, &twin);
    feature(&root, "core/twin_b", FEATURE, &twin);
    let mut index = VendorIndex::from_dir(&root).unwrap();
    let table = FacadeTable {
        items: vec![
            facade_item("ctx", Some("CONFIG_LUNAR_CORE_CTX")),
            facade_item("state", Some("CONFIG_LUNAR_CORE_STATE")),
            facade_item("stats", Some("CONFIG_LUNAR_CORE_STATS")),
            facade_item("boost", Some("all(CONFIG_LUNAR_CORE_BOOST, CONFIG_SMP)")),
            facade_item("twin", Some("CONFIG_LUNAR_TWIN")),
            facade_item("free", None),
        ],
    };
    let uses = FacadeUses {
        files: vec![
            FacadeFile {
                path: "main.rs".to_string(),
                reach: Some(Vec::new()),
                uses: vec![
                    facade_use(9, "state", &[]),
                    facade_use(3, "state", &[]),
                    facade_use(4, "stats", &["CONFIG_LUNAR_CORE_STATS"]),
                    facade_use(5, "boost", &[]),
                    facade_use(6, "twin", &[]),
                    facade_use(7, "free", &[]),
                ],
            },
            // Reached only under a cfg, or not at all: no evidence.
            FacadeFile {
                path: "gated.rs".to_string(),
                reach: Some(vec!["CONFIG_LUNAR_CORE_CTX".to_string()]),
                uses: vec![facade_use(1, "ctx", &[])],
            },
            FacadeFile {
                path: "util.rs".to_string(),
                reach: None,
                uses: vec![facade_use(1, "ctx", &[])],
            },
        ],
    };
    let answer = ScanFacts {
        facade_uses: Some(Fact::Complete { value: uses }),
        facade_table: Some(Fact::Complete { value: table }),
        ..ScanFacts::default()
    };
    let source = recorder(|request| Ok(answered(request, &answer)));
    attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
    let facades = &index.features["core/r"].facts().unwrap().facades;
    assert_eq!(
        *facades,
        BTreeMap::from([("core/state".to_string(), ("main.rs".to_string(), 3))])
    );
    // The provider's own facade is not a requirement of itself.
    let own = &index.features["rust/lunar"].facts().unwrap().facades;
    assert_eq!(own.keys().collect::<Vec<_>>(), ["core/state"]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn facade_uses_without_the_runtime_table_are_unread() {
    let root = scoped_tree("facades-unread");
    let mut index = VendorIndex::from_dir(&root).unwrap();
    let uses = FacadeUses {
        files: vec![FacadeFile {
            path: "main.rs".to_string(),
            reach: Some(Vec::new()),
            uses: vec![facade_use(1, "state", &[])],
        }],
    };
    let answer = ScanFacts {
        facade_uses: Some(Fact::Complete { value: uses }),
        ..ScanFacts::default()
    };
    let source = recorder(|request| Ok(answered(request, &answer)));
    attach_with(&mut index, None, &|_| Ok(&source)).unwrap();
    let facts = index.features["core/r"].facts().unwrap();
    assert_eq!(
        facts.facade_uses,
        Err(Unread::of_chain(vec![
            "cannot read the facade_table facts of the sources".to_string(),
            "the plugin does not answer facade_table".to_string(),
        ]))
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_feature_whose_facts_were_not_read_is_a_problem_and_the_others_are_checked() {
    use crate::build::manifest::check::{CheckOptions, KernelCheck};
    use crate::build::problem::codes;
    let root = tree("check-rejected");
    crate::kmi::scan::tests::runtime_vendor(&root);
    // core/a breaks a rule of its own; a link in core/b keeps it from the
    // plugin.
    let requires_unknown = "name = \"A\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[relations]\nrequires = [\"core/none\"]\n";
    feature(
        &root,
        "core/a",
        requires_unknown,
        &[("main.rs", "fn main() {}\n")],
    );
    feature(&root, "core/b", FEATURE, &[("main.rs", "fn main() {}\n")]);
    std::os::unix::fs::symlink("main.rs", root.join("core/b/link.rs")).unwrap();
    let mut index = VendorIndex::from_dir(&root).unwrap();
    crate::kmi::scan::tests::attach_toy(&root, &mut index);
    let options = CheckOptions {
        generate_modinfo: false,
        kernel: KernelCheck::Skip,
        repo_wide: false,
        today: "2026-12-04".parse().unwrap(),
        review_after: None,
    };
    let report = manifest::check::check(&index, None, &options).unwrap();
    let of = |id: &str| -> Vec<String> {
        report
            .problems
            .iter()
            .filter(|p| p.feature.as_deref() == Some(id))
            .map(|p| format!("{} {}: {}", p.code, p.file, p.message))
            .collect()
    };
    assert_eq!(
        of("core/b"),
        [format!(
            "{} core/b: cannot read the modules facts of the sources: lunar did not hand core/b to the plugin: something in it was rejected",
            codes::E_RUST
        )]
    );
    assert!(
        of("core/a").iter().any(|p| p.contains("core/none")),
        "{:?}",
        of("core/a")
    );
    // The relations of the unread feature are still known to the others.
    assert!(report.parsed.contains_key("core/b"));
    // Asked for alone, the unread feature is a problem; the check goes on.
    let ids = ["core/a".to_string()];
    let report = manifest::check::check(&index, Some(&ids), &options).unwrap();
    assert!(
        report
            .problems
            .iter()
            .all(|p| p.feature.as_deref() != Some("core/b"))
    );
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(root.with_extension("home"));
}
