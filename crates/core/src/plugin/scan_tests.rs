// SPDX-License-Identifier: Apache-2.0
use std::fs;

use lunar_plugin_api::scan::{
    FailureKind, GateResult, MacroStyle, PathFile, Site, StyleViolation, UnsafeFile, UnsafeSites,
};

use super::*;
use crate::build::rust_runtime;
use crate::config::LUNAR_VENDOR;
use crate::infra::error::{error_report, explicit_code};
use crate::plugin::hook::{HookPlugin, testing};
use crate::plugin::provider::runtime_of;
use crate::plugin::vendor::{Broken, BrokenKind, Shadowed};

thread_local! {
    /// How many times this thread ran a scan plugin (memo misses).
    pub(super) static EXECUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// What this thread does just before the next scan plugin starts.
    static BEFORE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// What this thread does just before the next scan looks in the memo.
    static BEFORE_MEMO: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// What this thread does just before the next scan checks, after the
    /// answer, that the plugin's directory did not change.
    static BEFORE_IDENTITY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

fn executed() -> usize {
    EXECUTED.with(std::cell::Cell::get)
}

/// Does what the test asked to happen before a scan looks in the memo.
pub(super) fn before_memo() {
    if let Some(then) = BEFORE_MEMO.with(|b| b.borrow_mut().take()) {
        then();
    }
}

/// Does what the test asked to happen before a scan checks the plugin's
/// directory after the answer.
pub(super) fn before_identity() {
    if let Some(then) = BEFORE_IDENTITY.with(|b| b.borrow_mut().take()) {
        then();
    }
}

/// Counts a run, and does what the test asked to happen before it.
pub(super) fn before_execution() {
    EXECUTED.with(|n| n.set(n.get() + 1));
    if let Some(then) = BEFORE.with(|b| b.borrow_mut().take()) {
        then();
    }
}

const FEATURE: &str = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";

const RUNTIME: &str = "[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n";

const PLUGIN: &str = "plugins/lunar-rust";

fn echo_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scan-plugins/lunar-rust-echo")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A vendor tree: the root vendor `lunar` declaring the plugin
/// `plugins/lunar-rust` (a copy of the echo fixture), the runtime provider
/// `rust/lunar`, the features `core/a` (lib.rs, ffi/mod.rs, a.c and
/// notes.txt), `core/b` (lib.rs) and `core/c` (lib.rs and a link to a key
/// outside the tree).
fn scan_tree(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("lunar-scan-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let root = base.join("vendor");
    write(
        &root,
        "vendor.toml",
        &format!(
            "schema = 1\nid = \"lunar\"\nname = \"lunar\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"android16-6.12\"]\nplugins = [\"{PLUGIN}\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
        ),
    );
    for (id, files) in [
        ("rust/lunar", &[("lib.rs", "pub mod ffi;\n")][..]),
        (
            "core/a",
            &[
                ("lib.rs", "fn a() {}\n"),
                ("ffi/mod.rs", "pub fn f() {}\n"),
                ("a.c", "int a;\n"),
                ("notes.txt", "notes\n"),
            ][..],
        ),
        ("core/b", &[("lib.rs", "fn b() {}\n")][..]),
        ("core/c", &[("lib.rs", "fn c() {}\n")][..]),
    ] {
        let manifest = if id == "rust/lunar" {
            format!("{FEATURE}{RUNTIME}")
        } else {
            FEATURE.to_string()
        };
        write(&root, &format!("{id}/manifest.toml"), &manifest);
        write(
            &root,
            &format!("{id}/README.md"),
            "# F\n\nA scan fixture.\n",
        );
        for (file, text) in files {
            write(&root, &format!("{id}/{file}"), text);
        }
    }
    write(&base, "secret/key.rs", "SENTINEL_KEY\n");
    std::os::unix::fs::symlink(base.join("secret/key.rs"), root.join("core/c/key.rs")).unwrap();
    copy_dir(&echo_fixture(), &root.join(PLUGIN));
    root
}

fn home(root: &Path) -> Home {
    Home::new(root.parent().unwrap().join("home"))
}

/// The plugin in the tree, as vendor `owner` declares it: locked at a
/// commit, or (`commit` empty) read from the working tree.
fn scan_plugin(root: &Path, owner: &str, commit: &str) -> Plugin {
    let dir = root.join(PLUGIN);
    let text = fs::read_to_string(dir.join(super::super::MANIFEST_FILE)).unwrap();
    super::super::discover::parse(
        &dir,
        text,
        Origin::Vendor {
            id: LUNAR_VENDOR.to_string(),
            owner: owner.to_string(),
            url: "https://example.com/v.git".to_string(),
            path: PLUGIN.to_string(),
            commit: commit.to_string(),
        },
    )
    .unwrap()
}

fn locked(root: &Path) -> Plugin {
    scan_plugin(root, "lunar", &"0".repeat(40))
}

fn found(plugin: Plugin, problem: Option<&str>) -> HookPlugins {
    HookPlugins::of(vec![HookPlugin {
        plugin,
        problem: problem.map(str::to_string),
    }])
}

fn setup(root: &Path, sandbox: Result<Bwrap, Unavailable>) -> ScanSetup {
    ScanSetup {
        home: home(root),
        lunar_exe: PathBuf::from("/nonexistent/lunar"),
        sandbox: Some(sandbox),
    }
}

/// A sandbox that is never started: for the checks before it.
fn no_bwrap() -> Bwrap {
    Bwrap {
        program: "/nonexistent/bwrap".into(),
        disable_userns: true,
    }
}

fn runner_with(
    root: &Path,
    sandbox: Result<Bwrap, Unavailable>,
    own: &[Plugin],
    plugins: HookPlugins,
) -> Result<ScanRunner> {
    let index = VendorIndex::from_dir(root).unwrap();
    let runtime = rust_runtime::of(&index).unwrap().unwrap();
    ScanRunner::with_plugins(setup(root, sandbox), &index, runtime, own, plugins)
}

/// The runner of the plugin as it is on disk now.
fn runner(root: &Path, bwrap: &Bwrap) -> ScanRunner {
    runner_with(root, Ok(bwrap.clone()), &[], found(locked(root), None)).unwrap()
}

fn request(root: &Path, ids: &[&str]) -> ScanRequest {
    ScanRequest {
        view: ScanView::Full,
        root: root.to_path_buf(),
        units: ids
            .iter()
            .map(|id| RequestUnit {
                id: id.to_string(),
                vendor: "lunar".to_string(),
                boundaries: None,
            })
            .collect(),
        homes: BTreeMap::new(),
    }
}

fn knobs(root: &Path, text: &str) {
    write(root, &format!("{PLUGIN}/knobs.json"), text);
}

fn answer(root: &Path, id: &str, text: &str) {
    write(
        root,
        &format!("{PLUGIN}/answers/{}.json", id.replace('/', "__")),
        text,
    );
}

fn reset(root: &Path) {
    let _ = fs::remove_file(root.join(PLUGIN).join("knobs.json"));
    let _ = fs::remove_dir_all(root.join(PLUGIN).join("answers"));
}

fn code_and_message(err: &anyhow::Error) -> (String, String) {
    (error_report(err).code.to_string(), format!("{err:#}"))
}

fn unsafe_lines(output: &ScanOutput, id: &str) -> Vec<(String, Vec<u32>)> {
    let unit = output.units.iter().find(|u| u.input.id == id).unwrap();
    let Some(Fact::Complete { value }) = &unit.answer.as_ref().unwrap().facts.unsafe_sites else {
        panic!("{id}: no complete unsafe_sites");
    };
    value
        .files
        .iter()
        .map(|f| (f.path.clone(), f.sites.iter().map(|s| s.line).collect()))
        .collect()
}

#[test]
fn the_echo_fixture_fails_a_unit_without_a_record_unless_asked_not_to() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("unrecorded");
    write(&root, "core/b/lib.rs", "fn never_recorded() {}\n");
    let err = runner(&root, &bwrap)
        .run(&request(&root, &["core/b"]))
        .unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("no recorded plugin answer for the sources of core/b"),
        "{message}"
    );
    assert!(message.contains("echo: record: {"), "{message}");
    knobs(&root, "{\"unrecorded\": true}");
    let output = runner(&root, &bwrap)
        .run(&request(&root, &["core/b"]))
        .unwrap();
    let b = output.units[0].answer.as_ref().unwrap();
    let Some(Fact::Complete { value }) = &b.facts.imports else {
        panic!("no complete imports: {:?}", b.facts.imports);
    };
    let paths: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["lib.rs"]);
    assert!(value.files[0].imports.is_empty());
}

#[test]
fn the_echo_fixture_answers_by_the_runtime_crates_of_the_context() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("runtime-crates");
    write(
        &root,
        "core/b/lib.rs",
        "use lunar_core::stats;\nuse lunar::ctx;\n",
    );
    let uses = |root: &Path| -> Vec<String> {
        let output = runner(root, &bwrap)
            .run(&request(root, &["core/b"]))
            .unwrap();
        let b = output.units[0].answer.as_ref().unwrap();
        let Some(Fact::Complete { value }) = &b.facts.facade_uses else {
            panic!("no complete facade uses: {:?}", b.facts.facade_uses);
        };
        value
            .files
            .iter()
            .flat_map(|file| &file.uses)
            .map(|found| format!("{}::{}", found.krate, found.item))
            .collect()
    };
    assert_eq!(uses(&root), ["lunar_core::stats", "lunar::ctx"]);
    // The same sources, with a runtime of one crate.
    write(
        &root,
        "rust/lunar/manifest.toml",
        &format!(
            "{FEATURE}{}",
            RUNTIME.replace("[\"lunar\", \"lunar_core\"]", "[\"lunar\"]")
        ),
    );
    assert_eq!(uses(&root), ["lunar::ctx"]);
}

#[test]
fn a_scan_answers_every_handed_unit_from_the_copied_sources() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("answers");
    let runner = runner(&root, &bwrap);
    let output = runner
        .run(&request(&root, &["core/c", "core/a", "core/b"]))
        .unwrap();
    assert_eq!(output.plugin, "lunar-rust");
    assert_eq!(output.from, "vendor:lunar");
    assert_eq!(
        output.origin,
        ScanOrigin::Locked {
            commit: "0".repeat(40)
        }
    );
    let gates: Vec<&str> = output.gates.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(
        gates,
        [
            "macro-style",
            "unsafe",
            "kernel-imports",
            "rust-order",
            "lunar-prefix"
        ]
    );
    let ids: Vec<&str> = output.units.iter().map(|u| u.input.id.as_str()).collect();
    assert_eq!(ids, ["core/a", "core/b", "core/c"]);
    // core/c holds a link: it is not handed to the plugin (which would
    // fail on a unit it was not given), and its key is never copied.
    let c = &output.units[2];
    assert!(c.answer.is_none());
    assert_eq!(
        c.input.rejected,
        [("key.rs".to_string(), "a symbolic link".to_string())]
    );
    let a = output.units[0].answer.as_ref().unwrap();
    assert!(a.bad_facts.is_empty(), "{:?}", a.bad_facts);
    for (gate, outcome) in &a.gates {
        assert_eq!(outcome, &GateOutcome::Findings(Vec::new()), "{gate}");
    }
    assert_eq!(
        unsafe_lines(&output, "core/a"),
        [
            ("ffi/mod.rs".to_string(), vec![]),
            ("lib.rs".to_string(), vec![])
        ]
    );
    assert_eq!(
        output.units[0].input.files,
        [
            "README.md",
            "a.c",
            "ffi/mod.rs",
            "lib.rs",
            "manifest.toml",
            "notes.txt"
        ]
    );
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn equal_names_with_other_bytes_miss_the_memo() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("memo");
    let runner = runner(&root, &bwrap);
    let ask = request(&root, &["core/b"]);
    let before = executed();
    let first = runner.run(&ask).unwrap();
    assert_eq!(executed(), before + 1);
    assert_eq!(
        unsafe_lines(&first, "core/b"),
        [("lib.rs".to_string(), vec![])]
    );
    // The same context and the same bytes: remembered, not run again.
    let again = runner.run(&ask).unwrap();
    assert_eq!(executed(), before + 1);
    assert_eq!(again, first);
    // The same names (so the same context) with other bytes: run again,
    // and the plugin sees the new bytes.
    write(
        &root,
        "core/b/lib.rs",
        "fn b() {}\nfn c() { ECHO_UNSAFE }\n",
    );
    let changed = runner.run(&ask).unwrap();
    assert_eq!(executed(), before + 2);
    assert_ne!(changed.digest, first.digest);
    assert_eq!(
        unsafe_lines(&changed, "core/b"),
        [("lib.rs".to_string(), vec![2])]
    );
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_full_and_a_staged_scan_are_remembered_apart_and_each_again_from_the_memo() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("views");
    let runner = runner(&root, &bwrap);
    let index = VendorIndex::from_dir(&root).unwrap();
    let scan = |view: ScanView, ids: [&str; 2]| {
        let units = crate::kmi::scan::Units::of(&index, ids).unwrap();
        crate::kmi::scan::Scanned::new(&root, view, units, Some(&runner)).unwrap();
    };
    let before = executed();
    // The facts of an index: one full scan of its tree.
    scan(ScanView::Full, ["core/b", "core/a"]);
    assert_eq!(executed(), before + 1);
    // Where the build stages the selected features: the same units, but
    // another view, so another key.
    scan(ScanView::Staged, ["core/a", "core/b"]);
    assert_eq!(executed(), before + 2);
    // The build's gates name the planned features in their own order: the
    // answer of the staged scan, from the memo.
    scan(ScanView::Staged, ["core/b", "core/a"]);
    assert_eq!(executed(), before + 2);
    // And a check of the tree takes the full scan from the memo.
    scan(ScanView::Full, ["core/a", "core/b"]);
    assert_eq!(executed(), before + 2);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_staged_view_sees_a_change_to_a_file_that_git_ignores() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("staged");
    // A generated source that git ignores but the build stages.
    write(&root, ".gitignore", "core/b/gen.rs\n");
    write(&root, "core/b/gen.rs", "fn g() {}\n");
    let tmp = std::env::temp_dir();
    crate::infra::git::run_in(&tmp, &root, &["init", "-q"]).unwrap();
    let runner = runner(&root, &bwrap);
    let ask = ScanRequest {
        view: ScanView::Staged,
        ..request(&root, &["core/b"])
    };
    let before = executed();
    let first = runner.run(&ask).unwrap();
    assert_eq!(
        unsafe_lines(&first, "core/b"),
        [
            ("gen.rs".to_string(), vec![]),
            ("lib.rs".to_string(), vec![])
        ]
    );
    write(&root, "core/b/gen.rs", "fn g() { ECHO_UNSAFE }\n");
    let changed = runner.run(&ask).unwrap();
    assert_eq!(executed(), before + 2);
    assert_ne!(changed.digest, first.digest);
    assert_eq!(
        unsafe_lines(&changed, "core/b"),
        [
            ("gen.rs".to_string(), vec![1]),
            ("lib.rs".to_string(), vec![])
        ]
    );
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_scan_plugin_is_refused_in_order_before_anything_runs() {
    let root = scan_tree("refused");
    // A run that succeeds first fills the memo; no refusal below reaches it.
    if let Some(bwrap) = testing::bwrap("scan") {
        runner(&root, &bwrap)
            .run(&request(&root, &["core/a"]))
            .unwrap();
    }
    let broken_sandbox = || Err(Unavailable::settled("no user namespaces".to_string()));
    let refused = |own: &[Plugin], plugins: HookPlugins| {
        let err = runner_with(&root, broken_sandbox(), own, plugins)
            .err()
            .expect("refused");
        code_and_message(&err)
    };
    // 2. A project plugin of the same name, shadowing the declared one
    // or not; before the problems that follow.
    let mut shadowing = HookPlugins::default();
    shadowing.shadowed = vec![Shadowed {
        name: "lunar-rust".to_string(),
        from: "vendor:lunar".to_string(),
        path: PLUGIN.to_string(),
        by: PathBuf::from("/project/plugins/lunar-rust"),
    }];
    shadowing.broken = vec![Broken {
        name: "lunar-rust".to_string(),
        from: "vendor:lunar".to_string(),
        path: PLUGIN.to_string(),
        reason: "gone".to_string(),
        kind: BrokenKind::NotExtracted,
    }];
    let (code, message) = refused(&[], shadowing);
    assert_eq!(code, "config.invalid");
    assert!(
        message.contains("the project's plugin lunar-rust at /project/plugins/lunar-rust")
            && message.contains("a project plugin never stands in for it"),
        "{message}"
    );
    let own = testing::project_plugin(&root.join(PLUGIN));
    let (code, message) = refused(&[own], found(locked(&root), Some("not locked")));
    assert_eq!(code, "config.invalid");
    assert!(
        message.contains("a project plugin never stands in"),
        "{message}"
    );
    // 3. Not extracted, before a missing plugin.
    let mut broken = HookPlugins::default();
    broken.broken = vec![Broken {
        name: "lunar-rust".to_string(),
        from: "vendor:lunar".to_string(),
        path: PLUGIN.to_string(),
        reason: "the tree has no plugin.toml".to_string(),
        kind: BrokenKind::NotExtracted,
    }];
    assert_eq!(refused(&[], broken).0, "plugin.not_extracted");
    // 4. Missing, or declared by another vendor than the provider's.
    let (code, message) = refused(&[], HookPlugins::default());
    assert_eq!(code, "config.invalid");
    assert!(
        message.starts_with("E-PROV rust/lunar provides rust_runtime with plugin lunar-rust"),
        "{message}"
    );
    let (_, message) = refused(&[], found(scan_plugin(&root, "lunar-x", "0"), None));
    assert!(
        message.starts_with("E-PROV") && message.contains("is not declared by vendor lunar"),
        "{message}"
    );
    // 5. Not locked as declared, before a plugin without scan.
    let mut plugin = locked(&root);
    plugin.manifest.hooks.clear();
    assert_eq!(
        refused(&[], found(plugin, Some("its lock row differs"))).0,
        "plugin.not_locked"
    );
    // 6. No scan hook, gates that break the rules, no scan gate.
    let mut plugin = locked(&root);
    plugin.manifest.hooks.clear();
    let (_, message) = refused(&[], found(plugin, None));
    assert!(message.contains("its hooks do not list scan"), "{message}");
    let mut plugin = locked(&root);
    plugin
        .manifest
        .hooks
        .retain(|stage| *stage != Stage::Generate);
    let (code, message) = refused(&[], found(plugin, None));
    assert_eq!(code, "config.invalid");
    assert!(
        message.starts_with("E-PROV plugin lunar-rust (vendor:lunar) is the plugin of the Rust runtime, but its hooks do not list generate"),
        "{message}"
    );
    // The inspect hook, its gates and its markers, before the memo.
    let mut plugin = locked(&root);
    plugin
        .manifest
        .hooks
        .retain(|stage| *stage != Stage::Inspect);
    let (code, message) = refused(&[], found(plugin, None));
    assert_eq!(code, "config.invalid");
    assert!(
        message.starts_with("E-PROV plugin lunar-rust (vendor:lunar) is the plugin of the Rust runtime, but its hooks do not list inspect"),
        "{message}"
    );
    let mut plugin = locked(&root);
    plugin.manifest.gates.as_mut().unwrap().inspect = None;
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.starts_with("E-PROV") && message.contains("needs gates.inspect"),
        "{message}"
    );
    let mut plugin = locked(&root);
    plugin.manifest.inspect = None;
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.starts_with("E-PROV")
            && message.contains("hooks lists inspect, which needs [inspect]"),
        "{message}"
    );
    let mut plugin = locked(&root);
    plugin
        .manifest
        .gates
        .as_mut()
        .unwrap()
        .inspect
        .as_mut()
        .unwrap()[0]
        .codes
        .push("W-CORE-FFI".to_string());
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.starts_with("E-PROV")
            && message.contains("every finding of an inspect gate stops the build"),
        "{message}"
    );
    // lunar judges exactly the inspect gates it knows: another gate, a
    // known gate for other units, or a missing one is refused.
    fn inspect_gates(plugin: &mut Plugin) -> &mut Vec<crate::plugin::gates::Gate> {
        plugin
            .manifest
            .gates
            .as_mut()
            .unwrap()
            .inspect
            .as_mut()
            .unwrap()
    }
    let mut plugin = locked(&root);
    inspect_gates(&mut plugin).push(crate::plugin::gates::Gate {
        id: "export-symbols".to_string(),
        codes: vec!["kmi.kcfi_mismatch".to_string()],
        units: "built".to_string(),
    });
    let (code, message) = refused(&[], found(plugin, None));
    assert_eq!(code, "config.invalid");
    assert!(
        message.starts_with("E-PROV plugin lunar-rust (vendor:lunar) answers inspect gate export-symbols for built units, which lunar does not judge; the plugin of the Rust runtime answers exactly the inspect gates signature (built), hooks (built), slot-records (built), legacy-list (image), export-records (built)"),
        "{message}"
    );
    // Guard: the plugin of a lunar that did not judge export-records (its
    // plugin.toml without it), or one that answers it for other units, is
    // refused, locked or from the working tree.
    for (plugin, origin) in [
        (locked as fn(&Path) -> Plugin, "vendor:lunar"),
        (|root: &Path| scan_plugin(root, "lunar", ""), "working-tree"),
    ] {
        let mut without = plugin(&root);
        inspect_gates(&mut without).retain(|gate| gate.id != "export-records");
        let (code, message) = refused(&[], found(without, None));
        assert_eq!(code, "config.invalid", "{origin}");
        assert!(
            message.starts_with("E-PROV plugin lunar-rust (")
                && message.contains("answers inspect, but its [gates] declare no inspect gate export-records for built units"),
            "{origin}: {message}"
        );
        let mut other = plugin(&root);
        for gate in inspect_gates(&mut other).iter_mut() {
            if gate.id == "export-records" {
                gate.units = "image".to_string();
            }
        }
        let (_, message) = refused(&[], found(other, None));
        assert!(
            message.starts_with("E-PROV")
                && message.contains(
                    "answers inspect gate export-records for image units, which lunar does not judge"
                ),
            "{origin}: {message}"
        );
    }
    let mut plugin = locked(&root);
    for gate in inspect_gates(&mut plugin).iter_mut() {
        if gate.id == "slot-records" {
            gate.units = "image".to_string();
        }
    }
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.contains(
            "answers inspect gate slot-records for image units, which lunar does not judge"
        ),
        "{message}"
    );
    let mut plugin = locked(&root);
    inspect_gates(&mut plugin).retain(|gate| gate.id != "hooks");
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.starts_with("E-PROV plugin lunar-rust (vendor:lunar) answers inspect, but its [gates] declare no inspect gate hooks for built units"),
        "{message}"
    );
    let mut plugin = locked(&root);
    plugin
        .manifest
        .gates
        .as_mut()
        .unwrap()
        .scan
        .as_mut()
        .unwrap()[0]
        .codes
        .push("E-BUDGET".to_string());
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.starts_with("E-PROV plugin lunar-rust (vendor:lunar): ")
            && message.contains("E-BUDGET"),
        "{message}"
    );
    let mut plugin = locked(&root);
    plugin.manifest.gates = None;
    let (_, message) = refused(&[], found(plugin, None));
    assert!(
        message.starts_with("E-PROV") && message.contains("needs gates.scan"),
        "{message}"
    );
    // 7. The sandbox.
    let (code, message) = refused(&[], found(locked(&root), None));
    assert_eq!(code, "plugin.sandbox_unavailable");
    assert!(message.contains("no user namespaces"), "{message}");
    // 8. A Rust plugin whose dependencies are not fetched.
    let dir = root.join(PLUGIN);
    let text = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        text.replace("exec = [\"echo.py\"]", "cargo = \"lunar-rust\""),
    )
    .unwrap();
    write(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"lunar-rust\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write(&dir, "Cargo.lock", "version = 4\n");
    let err = runner_with(&root, Ok(no_bwrap()), &[], found(locked(&root), None))
        .err()
        .expect("not fetched");
    assert_eq!(explicit_code(&err), Some("plugin.not_fetched"), "{err:#}");
    // A built binary in the cache (a partial restore, say) does not stand
    // in for the fetch.
    let binary = super::super::cargo::plugin_paths(&home(&root), &locked(&root))
        .unwrap()
        .binary;
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(super::super::cargo::built(&home(&root), &locked(&root)).is_some());
    let err = runner_with(&root, Ok(no_bwrap()), &[], found(locked(&root), None))
        .err()
        .expect("not fetched with a built binary");
    assert_eq!(explicit_code(&err), Some("plugin.not_fetched"), "{err:#}");
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_plugin_that_changed_after_it_was_checked_does_not_run() {
    let root = scan_tree("changed");
    let dir = root.join(PLUGIN);
    let runner = runner_with(&root, Ok(no_bwrap()), &[], found(locked(&root), None)).unwrap();
    assert_eq!(
        runner.identity(),
        super::super::cargo::content_key(&dir).unwrap()
    );
    // The working tree's plugin edited between the check and the run.
    write(&dir, "later.py", "print('other')\n");
    let before = executed();
    let err = runner.run(&request(&root, &["core/b"])).unwrap_err();
    let (code, message) = code_and_message(&err);
    assert_eq!(code, "plugin.hook_failed", "{message}");
    assert!(
        message.contains("changed after lunar checked it"),
        "{message}"
    );
    assert_eq!(executed(), before);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_plugin_that_changed_while_it_ran_fails_the_scan_and_is_not_remembered() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("changed-during");
    // Bytes no other test hands the plugin, so the memo starts empty.
    write(&root, "core/b/lib.rs", "fn changed_during() {}\n");
    let runner = runner(&root, &bwrap);
    let ask = request(&root, &["core/b"]);
    // The working tree's plugin edited after the run's own check, while
    // lunar copies the input: the sandbox binds the live directory.
    let later = root.join(PLUGIN).join("later.py");
    let edit = later.clone();
    BEFORE.with(|b| {
        *b.borrow_mut() = Some(Box::new(move || {
            fs::write(&edit, "print('other')\n").unwrap();
        }))
    });
    let before = executed();
    let err = runner.run(&ask).unwrap_err();
    let (code, message) = code_and_message(&err);
    assert_eq!(code, "plugin.hook_failed", "{message}");
    assert!(
        message.contains("changed after lunar checked it"),
        "{message}"
    );
    assert_eq!(executed(), before + 1, "the plugin ran");
    // Its answer was not remembered: with the directory back as lunar
    // checked it, the same scan runs the plugin again.
    fs::remove_file(&later).unwrap();
    runner.run(&ask).unwrap();
    assert_eq!(executed(), before + 2);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_plugin_that_changed_before_a_memo_hit_fails_the_scan() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("changed-memo");
    // Bytes no other test hands the plugin, so the memo starts empty.
    write(&root, "core/b/lib.rs", "fn changed_memo() {}\n");
    let runner = runner(&root, &bwrap);
    let ask = request(&root, &["core/b"]);
    runner.run(&ask).unwrap();
    // The working tree's plugin edited after the run's own check, while
    // lunar copies the input of the same scan, which the memo answers.
    let later = root.join(PLUGIN).join("later.py");
    let edit = later.clone();
    BEFORE_MEMO.with(|b| {
        *b.borrow_mut() = Some(Box::new(move || {
            fs::write(&edit, "print('other')\n").unwrap();
        }))
    });
    let before = executed();
    let err = runner.run(&ask).unwrap_err();
    let (code, message) = code_and_message(&err);
    assert_eq!(code, "plugin.hook_failed", "{message}");
    assert!(
        message.contains("changed after lunar checked it"),
        "{message}"
    );
    assert_eq!(executed(), before, "nothing ran");
    // With the directory back as lunar checked it, the memo answers.
    fs::remove_file(&later).unwrap();
    runner.run(&ask).unwrap();
    assert_eq!(executed(), before);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_plugin_that_changed_after_a_memo_miss_answered_is_not_remembered() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("changed-miss");
    // Bytes no other test hands the plugin, so the scan misses the memo.
    write(&root, "core/b/lib.rs", "fn changed_miss() {}\n");
    let runner = runner(&root, &bwrap);
    let ask = request(&root, &["core/b"]);
    // The working tree's plugin edited after the plugin answered, just
    // before the scan checks its directory once more.
    let later = root.join(PLUGIN).join("later.py");
    let edit = later.clone();
    BEFORE_IDENTITY.with(|b| {
        *b.borrow_mut() = Some(Box::new(move || {
            fs::write(&edit, "print('other')\n").unwrap();
        }))
    });
    let before = executed();
    let err = runner.run(&ask).unwrap_err();
    let (code, message) = code_and_message(&err);
    assert_eq!(code, "plugin.hook_failed", "{message}");
    assert!(
        message.contains("changed after lunar checked it"),
        "{message}"
    );
    assert_eq!(executed(), before + 1, "the plugin ran");
    // Its answer was not remembered: with the directory back as lunar
    // checked it, the same scan runs the plugin again.
    fs::remove_file(&later).unwrap();
    runner.run(&ask).unwrap();
    assert_eq!(executed(), before + 2, "the memo has no entry for the scan");
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_kept_runner_checks_the_fetch_before_the_memo() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("fetch-kept");
    write(&root, "core/b/lib.rs", "fn fetch_kept() {}\n");
    // A Rust plugin whose built binary answers like the echo fixture.
    let dir = root.join(PLUGIN);
    let text = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        text.replace("exec = [\"echo.py\"]", "cargo = \"lunar-rust\""),
    )
    .unwrap();
    write(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"lunar-rust\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write(&dir, "Cargo.lock", "version = 4\n");
    let paths = super::super::cargo::plugin_paths(&home(&root), &locked(&root)).unwrap();
    fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
    fs::write(
        &paths.binary,
        format!(
            "#!/bin/sh\nexec python3 {}/echo.py \"$@\"\n",
            v2::SANDBOX_PLUGIN_DIR
        ),
    )
    .unwrap();
    fs::set_permissions(
        &paths.binary,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    fs::create_dir_all(paths.fetched.parent().unwrap()).unwrap();
    fs::write(&paths.fetched, "").unwrap();
    let runner = runner(&root, &bwrap);
    let ask = request(&root, &["core/b"]);
    runner.run(&ask).unwrap();
    // The second scan is the memo's.
    let before = executed();
    runner.run(&ask).unwrap();
    assert_eq!(executed(), before);
    // The fetch marker gone after setup: the kept runner neither answers
    // from the memo nor starts the binary it resolved.
    fs::remove_file(&paths.fetched).unwrap();
    let err = runner.run(&ask).unwrap_err();
    assert_eq!(explicit_code(&err), Some("plugin.not_fetched"), "{err:#}");
    assert_eq!(executed(), before);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_tree_without_a_runtime_provider_has_no_scan_plugin() {
    let root = scan_tree("no-runtime");
    write(&root, "rust/lunar/manifest.toml", FEATURE);
    let index = VendorIndex::from_dir(&root).unwrap();
    let message = format!("{:#}", runtime_of(&index).unwrap_err());
    assert!(
        message.starts_with("E-PROV no feature provides rust_runtime"),
        "{message}"
    );
    // One that breaks the rules is config.invalid.
    write(
        &root,
        "rust/lunar/manifest.toml",
        &format!(
            "{FEATURE}{}",
            RUNTIME.replace("::lunar::ffi", "$(shell id)")
        ),
    );
    let index = VendorIndex::from_dir(&root).unwrap();
    let err = runtime_of(&index).unwrap_err();
    assert_eq!(error_report(&err).code, "config.invalid");
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_working_tree_plugin_runs_with_the_gates_of_its_plugin_toml() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("working");
    let file = root.join(PLUGIN).join("plugin.toml");
    let text = fs::read_to_string(&file).unwrap();
    let gate = "  {\n    codes = [\n      \"W-RUST-ORDER\",\n    ],\n    id = \"rust-order\",\n    units = \"feature\",\n  },\n\n";
    assert!(text.contains(gate));
    fs::write(&file, text.replace(gate, "")).unwrap();
    let plugin = scan_plugin(&root, "lunar", "");
    let runner = runner_with(&root, Ok(bwrap), &[], found(plugin, None)).unwrap();
    let output = runner.run(&request(&root, &["core/b"])).unwrap();
    assert_eq!(output.origin, ScanOrigin::WorkingTree);
    assert_eq!(output.origin.label(), "working-tree");
    let gates: Vec<&str> = output.units[0]
        .answer
        .as_ref()
        .unwrap()
        .gates
        .iter()
        .map(|(g, _)| g.as_str())
        .collect();
    assert_eq!(
        gates,
        ["macro-style", "unsafe", "kernel-imports", "lunar-prefix"]
    );
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_plugin_answer_that_breaks_the_protocol_fails_the_hook() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("protocol");
    let ask = request(&root, &["core/a", "core/b", "core/c"]);
    // (knobs.json, answers by unit, what the error says)
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);
    let cases: &[Case] = &[
        (
            "{\"drop_unit\": \"core/b\"}",
            &[],
            "it does not answer for unit core/b",
        ),
        (
            "{\"extra_unit\": \"core/z\"}",
            &[],
            "it answers for unit core/z, which lunar did not hand it",
        ),
        (
            "{\"extra_unit\": \"core/c\"}",
            &[],
            "it answers for unit core/c, which lunar did not hand it",
        ),
        (
            "{\"extra_unit\": \"core/a\"}",
            &[],
            "it answers for unit core/a twice",
        ),
        (
            "{\"drop_gate\": \"unsafe\"}",
            &[],
            "it does not answer gate unsafe for unit core/a",
        ),
        (
            "{\"schema_version\": 3}",
            &[],
            "its result has schema_version 3",
        ),
        (
            "{\"extra_field\": true}",
            &[],
            "result.json is not a protocol v2 scan result",
        ),
        ("{\"crash\": true}", &[], "its entry exited with"),
        ("{\"huge\": true}", &[], "result.json"),
        (
            "{}",
            &[(
                "core/a",
                "{\"gates\": {\"kernel-imports\": {\"findings\": [{\"code\": \"W-RUST-ORDER\", \"file\": \"lib.rs\", \"message\": \"kernel::x\"}]}}}",
            )],
            "gate kernel-imports of unit core/a has a finding with code W-RUST-ORDER, which is not one of the gate's codes [W-CORE-FFI]",
        ),
        (
            "{}",
            &[(
                "core/b",
                "{\"gates\": {\"macro-style\": {\"findings\": [{\"code\": \"E-BUDGET\", \"message\": \"over\"}]}}}",
            )],
            "gate macro-style of unit core/b has a finding with code E-BUDGET",
        ),
        (
            "{}",
            &[(
                "core/a",
                "{\"gates\": {\"unsafe\": {\"findings\": [{\"code\": \"E-RUST\", \"message\": \"x\"}], \"failure\": {\"kind\": \"internal\", \"chain\": [\"x\"]}}}}",
            )],
            "has findings and a failure",
        ),
        (
            "{}",
            &[(
                "core/a",
                "{\"gates\": {\"unsafe\": {\"failure\": {\"kind\": \"unreadable\", \"chain\": []}}}}",
            )],
            "has a failure with an empty chain",
        ),
        (
            "{}",
            &[(
                "core/a",
                "{\"facts\": {\"macro_style\": {\"status\": \"unreadable\", \"chain\": []}}}",
            )],
            "fact macro_style of unit core/a is unreadable with an empty chain",
        ),
        (
            "{}",
            &[(
                "core/a",
                "{\"gates\": {\"unsafe\": {\"failure\": {\"kind\": \"internal\", \"chain\": [\"ok\", \"bell\\u0007\"]}}}}",
            )],
            "has control characters",
        ),
        (
            "{}",
            &[(
                "core/a",
                "{\"facts\": {\"facade_uses\": {\"status\": \"complete\", \"value\": {\"files\": [{\"path\": \"lib.rs\", \"uses\": []}]}}}}",
            )],
            "missing field `reach`",
        ),
        (
            "{}",
            &[(
                "core/a",
                "{\"facts\": {\"facade_table\": {\"status\": \"complete\", \"value\": {\"items\": [{\"krate\": \"lunar\", \"name\": \"x\", \"kind\": \"module\", \"file\": \"lib.rs\", \"line\": 1}]}}}}",
            )],
            "missing field `cfg`",
        ),
    ];
    for (knob, answers, expected) in cases {
        reset(&root);
        knobs(&root, knob);
        for (id, text) in *answers {
            answer(&root, id, text);
        }
        let err = runner(&root, &bwrap).run(&ask).unwrap_err();
        let (code, message) = code_and_message(&err);
        assert_eq!(code, "plugin.hook_failed", "{knob}: {message}");
        assert!(
            message.contains("plugin lunar-rust (vendor:lunar): the scan hook failed: ")
                && message.contains(expected),
            "{knob} {answers:?}: {message}"
        );
    }
    // A message over the text limit.
    reset(&root);
    let long = "x".repeat(SCAN_TEXT_LIMIT + 1);
    answer(
        &root,
        "core/a",
        &format!(
            "{{\"gates\": {{\"unsafe\": {{\"findings\": [{{\"code\": \"E-RUST\", \"message\": \"{long}\"}}]}}}}}}"
        ),
    );
    let err = runner(&root, &bwrap).run(&ask).unwrap_err();
    assert!(
        format!("{err:#}").contains("is longer than 65536 bytes"),
        "{err:#}"
    );
    // A plugin that does not finish within its timeout.
    reset(&root);
    knobs(&root, "{\"sleep\": 30}");
    let file = root.join(PLUGIN).join("plugin.toml");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        text.replace("schema = 1\n", "schema = 1\ntimeout = 1\n"),
    )
    .unwrap();
    let err = runner(&root, &bwrap).run(&ask).unwrap_err();
    assert!(
        format!("{err:#}").contains("did not finish within its timeout of 1 s"),
        "{err:#}"
    );
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

/// A [`StaticFacts`] over the tree whose answer `change` edits from
/// [`empty_answer`].
fn static_facts(
    root: &Path,
    change: fn(&mut ScanResult),
) -> StaticFacts<impl Fn(&ScanContext) -> ScanResult> {
    let plugin = locked(root);
    let gates = plugin
        .manifest
        .gates
        .as_ref()
        .unwrap()
        .of(Stage::Scan)
        .to_vec();
    StaticFacts {
        home: home(root),
        plugin,
        gates,
        runtime: ScanRuntime {
            feature: "rust/lunar".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
        },
        protected: vec!["allow".to_string()],
        answer: move |context: &ScanContext| {
            let mut result = empty_answer(context);
            change(&mut result);
            result
        },
    }
}

fn gate_of<'a>(result: &'a mut ScanResult, unit: usize, gate: &str) -> &'a mut GateResult {
    result.units[unit]
        .gates
        .iter_mut()
        .find(|g| g.gate == gate)
        .unwrap()
}

fn finding(code: &str, file: Option<&str>, line: Option<u32>) -> Finding {
    Finding {
        code: code.to_string(),
        file: file.map(str::to_string),
        line,
        message: "m".to_string(),
    }
}

#[test]
fn entries_and_facts_that_do_not_match_the_copy_are_malformed() {
    let root = scan_tree("malformed");
    let ask = request(&root, &["core/a"]);
    let one = |change: fn(&mut ScanResult)| {
        let output = static_facts(&root, change).facts(&ask).unwrap();
        output.units[0].answer.clone().unwrap()
    };
    // The answer of nothing found matches the copy.
    let clean = one(|_| {});
    assert!(clean.bad_facts.is_empty(), "{:?}", clean.bad_facts);
    assert_eq!(
        clean.gate("unsafe"),
        Some(&GateOutcome::Findings(Vec::new()))
    );
    // A finding on a file of the unit that lunar did not copy is fine; on
    // a file the unit does not have, or at line 0, the gate is malformed.
    let ok = one(|r| {
        gate_of(r, 0, "lunar-prefix").findings.push(finding(
            "W-LUNAR-PREFIX",
            Some("notes.txt"),
            Some(1),
        ))
    });
    assert!(matches!(ok.gate("lunar-prefix"), Some(GateOutcome::Findings(f)) if f.len() == 1));
    let answer = one(|r| {
        gate_of(r, 0, "unsafe")
            .findings
            .push(finding("E-RUST", Some("../core/b/lib.rs"), Some(1)))
    });
    assert_eq!(
        answer.gate("unsafe"),
        Some(&GateOutcome::Malformed(
            "a finding names ../core/b/lib.rs, which is not a file of core/a".to_string()
        ))
    );
    assert_eq!(
        answer.gate("macro-style"),
        Some(&GateOutcome::Findings(Vec::new()))
    );
    let answer = one(|r| {
        gate_of(r, 0, "rust-order")
            .findings
            .push(finding("W-RUST-ORDER", Some("lib.rs"), Some(0)))
    });
    assert!(
        matches!(answer.gate("rust-order"), Some(GateOutcome::Malformed(why)) if why.contains("line 0"))
    );
    // A control character in a finding (a source can put one in a
    // message) makes that gate malformed, not the whole scan, whichever
    // string holds it; the code is checked for it before it is checked
    // against the gate's codes, and the diagnostic shows it escaped.
    type Change = fn(&mut ScanResult);
    let cases: [(&str, Change, &str); 3] = [
        (
            "code",
            |r| {
                let found = finding("E-RUST\nE-FORGED", Some("lib.rs"), Some(1));
                gate_of(r, 0, "unsafe").findings.push(found);
            },
            "a finding has control characters: E-RUST\\u{a}E-FORGED",
        ),
        (
            "file",
            |r| {
                let found = finding("E-RUST", Some("lib\u{1b}[2J.rs"), Some(1));
                gate_of(r, 0, "unsafe").findings.push(found);
            },
            "a finding has control characters: lib\\u{1b}[2J.rs",
        ),
        (
            "message",
            |r| {
                let mut found = finding("E-RUST", Some("lib.rs"), Some(1));
                found.message = "a\u{1b}[2Jb".to_string();
                gate_of(r, 0, "unsafe").findings.push(found);
            },
            "a finding has control characters: a\\u{1b}[2Jb",
        ),
    ];
    for (field, change, expected) in cases {
        let answer = one(change);
        match answer.gate("unsafe") {
            Some(GateOutcome::Malformed(why)) => {
                assert!(why.contains(expected), "{field}: {why}");
                assert!(!why.chars().any(char::is_control), "{field}: {why:?}");
            }
            other => panic!("{field}: {other:?}"),
        }
        assert_eq!(
            answer.gate("macro-style"),
            Some(&GateOutcome::Findings(Vec::new())),
            "{field}"
        );
    }
    // A finding with a control character in its message beside one whose
    // clean code is outside the gate, in either order: the second still
    // fails the hook.
    let pairs: [Change; 2] = [
        |r| {
            let mut control = finding("E-RUST", Some("lib.rs"), Some(1));
            control.message = "a\u{1b}[2Jb".to_string();
            let gate = gate_of(r, 0, "unsafe");
            gate.findings.push(control);
            gate.findings
                .push(finding("W-RUST-ORDER", Some("lib.rs"), Some(1)));
        },
        |r| {
            let mut control = finding("E-RUST", Some("lib.rs"), Some(1));
            control.message = "a\u{1b}[2Jb".to_string();
            let gate = gate_of(r, 0, "unsafe");
            gate.findings
                .push(finding("W-RUST-ORDER", Some("lib.rs"), Some(1)));
            gate.findings.push(control);
        },
    ];
    // One finding with a code outside the gate and a control character in
    // its message or file is that malformed answer: the gate is malformed
    // and its neighbours stay usable.
    let doubles: [(&str, Change); 2] = [
        ("message", |r| {
            let mut found = finding("W-RUST-ORDER", Some("lib.rs"), Some(1));
            found.message = "a\u{1b}[2Jb".to_string();
            gate_of(r, 0, "unsafe").findings.push(found);
        }),
        ("file", |r| {
            gate_of(r, 0, "unsafe").findings.push(finding(
                "W-RUST-ORDER",
                Some("li\u{7}b.rs"),
                Some(1),
            ));
        }),
    ];
    for (field, change) in doubles {
        let answer = one(change);
        match answer.gate("unsafe") {
            Some(GateOutcome::Malformed(why)) => {
                assert!(
                    why.contains("a finding has control characters"),
                    "{field}: {why}"
                );
                assert!(!why.chars().any(char::is_control), "{field}: {why:?}");
            }
            other => panic!("{field}: {other:?}"),
        }
        assert_eq!(
            answer.gate("macro-style"),
            Some(&GateOutcome::Findings(Vec::new())),
            "{field}"
        );
    }
    for (order, change) in pairs.into_iter().enumerate() {
        let err = static_facts(&root, change).facts(&ask).unwrap_err();
        let (code, message) = code_and_message(&err);
        assert_eq!(code, "plugin.hook_failed", "order {order}: {message}");
        assert!(
            message.contains(
                "gate unsafe of unit core/a has a finding with code W-RUST-ORDER, which is not one of the gate's codes"
            ),
            "order {order}: {message}"
        );
    }
    // A failure is kept as it is.
    let answer = one(|r| {
        gate_of(r, 0, "unsafe").failure = Some(Failure {
            kind: FailureKind::Unreadable,
            chain: vec!["read lib.rs".to_string(), "denied".to_string()],
        })
    });
    assert!(matches!(
        answer.gate("unsafe"),
        Some(GateOutcome::Failure(f)) if f.kind == FailureKind::Unreadable
    ));
    // Facts: a missing kind, files that are not the copied .rs files, line 0.
    // (the change, the bad kind, why)
    type Case<'a> = (fn(&mut ScanResult), &'a str, &'a str);
    let cases: &[Case] = &[
        (
            |r| r.units[0].facts.kernel_paths = None,
            "kernel_paths",
            "the plugin did not answer it",
        ),
        (
            |r| {
                if let Some(Fact::Complete { value }) = &mut r.units[0].facts.raw_sites {
                    value.files.push(PathFile {
                        path: "a.c".to_string(),
                        sites: Vec::new(),
                    });
                }
            },
            "raw_sites",
            "it lists a.c, which is not a copied .rs file of the unit",
        ),
        (
            |r| {
                if let Some(Fact::Complete { value }) = &mut r.units[0].facts.core_ffi_paths {
                    value.files.pop();
                }
            },
            "core_ffi_paths",
            "it leaves out lib.rs",
        ),
        (
            |r| {
                if let Some(Fact::Complete { value }) = &mut r.units[0].facts.unstable_paths {
                    value.files.push(value.files[0].clone());
                }
            },
            "unstable_paths",
            "it lists ffi/mod.rs twice",
        ),
        (
            |r| {
                if let Some(Fact::Complete { value }) = &mut r.units[0].facts.public_kernel_paths {
                    value.files[0].sites.push(Site {
                        line: 0,
                        path: "kernel::x".to_string(),
                    });
                }
            },
            "public_kernel_paths",
            "a site of ffi/mod.rs is at line 0",
        ),
        (
            |r| {
                r.units[0].facts.unsafe_sites = Some(Fact::Complete {
                    value: UnsafeSites {
                        files: vec![UnsafeFile {
                            path: "ffi/mod.rs".to_string(),
                            ..UnsafeFile::default()
                        }],
                        stopped: None,
                    },
                })
            },
            "unsafe_sites",
            "it leaves out lib.rs",
        ),
        (
            |r| {
                r.units[0].facts.unsafe_sites = Some(Fact::Complete {
                    value: UnsafeSites {
                        files: Vec::new(),
                        stopped: Some("a.c".to_string()),
                    },
                })
            },
            "unsafe_sites",
            "it stopped at a.c, which is not a copied .rs file of the unit",
        ),
        (
            |r| {
                r.units[0].facts.unsafe_sites = Some(Fact::Complete {
                    value: UnsafeSites {
                        files: vec![
                            UnsafeFile {
                                path: "ffi/mod.rs".to_string(),
                                ..UnsafeFile::default()
                            },
                            UnsafeFile {
                                path: "lib.rs".to_string(),
                                ..UnsafeFile::default()
                            },
                        ],
                        stopped: Some("ffi/mod.rs".to_string()),
                    },
                })
            },
            "unsafe_sites",
            "it lists lib.rs, after ffi/mod.rs where it stopped",
        ),
        (
            |r| {
                if let Some(Fact::Complete { value }) = &mut r.units[0].facts.unsafe_sites {
                    value.files[1].undocumented.push(0);
                }
            },
            "unsafe_sites",
            "a site of lib.rs is at line 0",
        ),
        (
            |r| {
                let violation = |line| StyleViolation {
                    path: "lib.rs".to_string(),
                    line,
                    message: "m".to_string(),
                };
                r.units[0].facts.macro_style = Some(Fact::Complete {
                    value: MacroStyle {
                        violations: vec![violation(1), violation(2)],
                    },
                })
            },
            "macro_style",
            "lib.rs has more than one violation",
        ),
        (
            |r| {
                r.units[0].facts.macro_style = Some(Fact::Complete {
                    value: MacroStyle {
                        violations: vec![StyleViolation {
                            path: "notes.txt".to_string(),
                            line: 1,
                            message: "m".to_string(),
                        }],
                    },
                })
            },
            "macro_style",
            "a violation names notes.txt",
        ),
    ];
    for (change, kind, why) in cases {
        let answer = static_facts(&root, *change).facts(&ask).unwrap().units[0]
            .answer
            .clone()
            .unwrap();
        assert_eq!(
            answer.bad_facts.keys().copied().collect::<Vec<_>>(),
            [*kind],
            "{kind}"
        );
        assert!(
            answer.bad_facts[kind].contains(why),
            "{kind}: {:?}",
            answer.bad_facts
        );
    }
    // An unsafe count that stopped lists only the files up to that one.
    let stopped = one(|r| {
        r.units[0].facts.unsafe_sites = Some(Fact::Complete {
            value: UnsafeSites {
                files: vec![UnsafeFile {
                    path: "ffi/mod.rs".to_string(),
                    ..UnsafeFile::default()
                }],
                stopped: Some("lib.rs".to_string()),
            },
        })
    });
    assert!(stopped.bad_facts.is_empty(), "{:?}", stopped.bad_facts);
    // An unreadable fact with its chain is a fact, not a bad one.
    let unreadable = one(|r| {
        r.units[0].facts.kernel_paths = Some(Fact::Unreadable {
            chain: vec!["read lib.rs".to_string()],
        })
    });
    assert!(unreadable.bad_facts.is_empty());
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_request_without_units_to_hand_runs_nothing() {
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("nothing");
    // A plugin that would crash: it is never started for a unit that is
    // not handed.
    knobs(&root, "{\"crash\": true}");
    let before = executed();
    let output = runner(&root, &bwrap)
        .run(&request(&root, &["core/c"]))
        .unwrap();
    assert_eq!(executed(), before);
    assert!(output.units[0].answer.is_none());
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_unit_asked_twice_or_holding_exemption_entries_is_refused() {
    let root = scan_tree("asked");
    let source = static_facts(&root, |_| {});
    let err = source
        .facts(&request(&root, &["core/a", "core/a"]))
        .unwrap_err();
    assert!(format!("{err:#}").contains("asks for unit core/a twice"));
    // The vendor root's allow/ inside a unit (here the tree's root as a
    // unit would hold it): config.invalid, nothing copied.
    let mut source = static_facts(&root, |_| {});
    source.protected = vec!["core/a/allow".to_string()];
    let err = source.facts(&request(&root, &["core/a"])).unwrap_err();
    assert_eq!(error_report(&err).code, "config.invalid");
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_runner_protects_the_allow_directory_of_every_vendor_root() {
    let root = scan_tree("protected");
    let runner = runner_with(&root, Ok(no_bwrap()), &[], found(locked(&root), None)).unwrap();
    assert_eq!(runner.protected, ["allow"]);
    assert_eq!(runner.plugin().name, "lunar-rust");
    assert_eq!(runner.gates().len(), 5);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn a_runner_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<ScanRunner>();
}

/// The unit `core/r` of the tree `root`: a Rust root `main.rs` (whose
/// object takes `r.c` too), `util.rs`, `r.h`, a source in a hidden
/// directory and `notes.txt`.
fn rust_unit(root: &Path) {
    write(root, "core/r/manifest.toml", FEATURE);
    write(root, "core/r/README.md", "# R\n\nA scan fixture.\n");
    for (file, text) in [
        ("main.rs", "mod util;\n"),
        ("util.rs", "pub fn u() {}\n"),
        ("extra.c", "int r;\n"),
        ("r.h", "int r;\n"),
        (".hidden/x.rs", "fn x() {}\n"),
        ("notes.txt", "notes\n"),
    ] {
        write(root, &format!("core/r/{file}"), text);
    }
}

#[test]
fn the_context_takes_the_definitions_the_copy_read_and_a_linked_one_is_not_handed() {
    let root = scan_tree("definitions");
    rust_unit(&root);
    write(
        &root,
        "core/r/build.toml",
        "object = [{name = \"r\", sources = [\"util.rs\"], when = \"enable\"}]\n",
    );
    write(&root, "core/l/manifest.toml", FEATURE);
    write(&root, "core/l/main.rs", "fn l() {}\n");
    write(&root, "spare.toml", "");
    fs::hard_link(root.join("spare.toml"), root.join("core/l/build.toml")).unwrap();
    let output = static_facts(&root, |_| {})
        .facts(&request(&root, &["core/l", "core/r"]))
        .unwrap();
    let outcome = |id: &str| output.units.iter().find(|u| u.input.id == id).unwrap();
    let answer = outcome("core/r").answer.as_ref().unwrap();
    let Some(Fact::Complete { value }) = &answer.facts.native_exports else {
        panic!("no native_exports");
    };
    let roots: Vec<&str> = value.roots.iter().map(|r| r.root.as_str()).collect();
    assert_eq!(roots, ["util.rs"]);
    // The context took the bytes of the definition files: no outcome
    // holds them.
    assert!(
        output.units.iter().all(|u| u.input.definitions.is_empty()),
        "{:?}",
        output.units
    );
    // The build description of core/l has another link: lunar does not
    // read it, nor hand the unit to the plugin.
    let linked = outcome("core/l");
    assert!(linked.answer.is_none());
    let rejected: Vec<&str> = linked
        .input
        .rejected
        .iter()
        .map(|(p, _)| p.as_str())
        .collect();
    assert_eq!(rejected, ["build.toml"]);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_context_names_the_kernel_types_of_the_golden_with_or_without_bindgen() {
    let root = scan_tree("kernel-types");
    rust_unit(&root);
    write(
        &root,
        "core/r/abi/kernel-types.txt",
        &format!(
            "# {}\nandroid16-6.12\ttask_struct\nandroid17-6.18\trq\n",
            crate::kmi::kernel_types::MARKER
        ),
    );
    let base = static_facts(&root, |_| {});
    let seen = std::cell::RefCell::new(None);
    let source = StaticFacts {
        home: base.home.clone(),
        plugin: base.plugin.clone(),
        gates: base.gates.clone(),
        runtime: base.runtime.clone(),
        protected: base.protected.clone(),
        answer: |context: &ScanContext| {
            *seen.borrow_mut() = Some(context.clone());
            empty_answer(context)
        },
    };
    source.facts(&request(&root, &["core/r"])).unwrap();
    let context = seen.borrow_mut().take().unwrap();
    let unit = &context.units[0];
    // Without [rust.bindgen] nothing is generated, but the provider's
    // signatures may still name the golden's types.
    assert!(unit.bindgen_types.is_empty(), "{:?}", unit.bindgen_types);
    assert_eq!(unit.kernel_types, ["rq", "task_struct"]);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn fact_values_keep_the_control_characters_the_plugin_read() {
    use lunar_plugin_api::scan::{ParamFile, RustParam};
    /// A parameter description that decodes `"first\nsecond"`.
    const DESCRIPTION: &str = "first\nsecond";
    let root = scan_tree("raw-facts");
    rust_unit(&root);
    let output = static_facts(&root, |r| {
        let Some(Fact::Complete { value }) = &mut r.units[0].facts.params else {
            panic!("no params");
        };
        value.files.push(ParamFile {
            path: "main.rs".to_string(),
            declared: vec![RustParam {
                name: "level".to_string(),
                descriptions: vec![DESCRIPTION.to_string()],
                line: 1,
                ..RustParam::default()
            }],
            ..ParamFile::default()
        });
    })
    .facts(&request(&root, &["core/r"]))
    .unwrap();
    let answer = output.units[0].answer.as_ref().unwrap();
    assert!(answer.bad_facts.is_empty(), "{:?}", answer.bad_facts);
    let Some(Fact::Complete { value }) = &answer.facts.params else {
        panic!("no params");
    };
    assert_eq!(value.files[0].declared[0].descriptions, [DESCRIPTION]);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_context_names_the_rust_roots_and_the_answer_lists_the_files_of_each_kind() {
    let root = scan_tree("roots");
    rust_unit(&root);
    let output = static_facts(&root, |_| {})
        .facts(&request(&root, &["core/r"]))
        .unwrap();
    let answer = output.units[0].answer.as_ref().unwrap();
    assert!(answer.bad_facts.is_empty(), "{:?}", answer.bad_facts);
    let Some(Fact::Complete { value }) = &answer.facts.native_exports else {
        panic!("no native_exports");
    };
    let files: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(files, [".hidden/x.rs", "main.rs", "util.rs"]);
    let roots: Vec<&str> = value.roots.iter().map(|r| r.root.as_str()).collect();
    assert_eq!(roots, ["main.rs"]);
    let Some(Fact::Complete { value }) = &answer.facts.kernel_type_roots else {
        panic!("no kernel_type_roots");
    };
    let files: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(files, ["main.rs", "util.rs"]);
    let Some(Fact::Complete { value }) = &answer.facts.c_data_sites else {
        panic!("no c_data_sites");
    };
    assert_eq!(value.files.len(), 1);
    assert_eq!(value.files[0].path, "extra.c");
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn source_facts_that_do_not_follow_their_listing_rule_are_bad() {
    use lunar_plugin_api::scan::{
        AbiFile, FacadeFile, FacadeItem, HookFile, HookSite, ModuleFile, ModuleName, ParamFile,
        Parsed, PathAttr, PathAttrFile, TraceFile, TraceParse, TraceSystem,
    };
    let root = scan_tree("kinds");
    rust_unit(&root);
    let ask = request(&root, &["core/r"]);
    macro_rules! complete {
        ($result:expr, $kind:ident) => {
            match &mut $result.units[0].facts.$kind {
                Some(Fact::Complete { value }) => value,
                _ => panic!("not complete"),
            }
        };
    }
    // (the change, the bad kind, why)
    type Case<'a> = (fn(&mut ScanResult), &'a str, &'a str);
    let cases: &[Case] = &[
        (
            |r| r.units[0].facts.facade_table = None,
            "facade_table",
            "the plugin did not answer it",
        ),
        (
            |r| {
                complete!(r, native_exports).roots.clear();
            },
            "native_exports",
            "it lists the roots [], but the unit's are [main.rs]",
        ),
        (
            |r| {
                complete!(r, native_exports).files.pop();
            },
            "native_exports",
            "it leaves out util.rs",
        ),
        (
            |r| {
                complete!(r, header_refs).files.swap(1, 2);
            },
            "header_refs",
            "it lists main.rs after util.rs, out of the unit's order",
        ),
        (
            |r| {
                let file = &mut complete!(r, header_refs).files[1];
                file.lists = Parsed::Ok {
                    value: vec![vec![lunar_plugin_api::scan::HeaderRef {
                        header: "r.h".to_string(),
                        line: Some(0),
                    }]],
                };
            },
            "header_refs",
            "a fact of main.rs is at line 0",
        ),
        (
            |r| {
                complete!(r, c_data_sites).files.clear();
            },
            "c_data_sites",
            "it leaves out extra.c",
        ),
        (
            |r| {
                complete!(r, imports).files[2].bare_externs.push(0);
            },
            "imports",
            "a fact of util.rs is at line 0",
        ),
        (
            |r| {
                let files = &mut complete!(r, provider_index).files;
                files.push(files[2].clone());
            },
            "provider_index",
            "it lists util.rs twice",
        ),
        (
            |r| {
                let files = &mut complete!(r, kernel_type_roots).files;
                files.insert(
                    0,
                    lunar_plugin_api::scan::RootUses {
                        path: ".hidden/x.rs".to_string(),
                        ..Default::default()
                    },
                );
            },
            "kernel_type_roots",
            "it lists .hidden/x.rs, which is not a copied .rs file outside hidden directories",
        ),
        (
            |r| {
                complete!(r, modules).files.push(ModuleFile {
                    path: "extra.c".to_string(),
                    ..ModuleFile::default()
                });
            },
            "modules",
            "it lists extra.c, which is not a copied .rs file of the unit",
        ),
        (
            |r| {
                complete!(r, modules).files.push(ModuleFile {
                    path: "main.rs".to_string(),
                    lunar_name: Some(ModuleName {
                        name: "r".to_string(),
                        line: 0,
                    }),
                    ..ModuleFile::default()
                });
            },
            "modules",
            "a fact of main.rs is at line 0",
        ),
        (
            |r| {
                complete!(r, params).files.push(ParamFile {
                    path: "util.rs".to_string(),
                    blocks: vec![0],
                    ..ParamFile::default()
                });
            },
            "params",
            "a fact of util.rs is at line 0",
        ),
        (
            |r| {
                let files = &mut complete!(r, crates).roots[0].files;
                files.push("notes.txt".to_string());
            },
            "crates",
            "it names notes.txt, which is not a copied .rs file of the unit",
        ),
        (
            |r| {
                complete!(r, crates).roots[0].files.clear();
            },
            "crates",
            "main.rs reaches nothing, not even itself",
        ),
        (
            |r| {
                complete!(r, crates).roots[0]
                    .files
                    .insert(0, "util.rs".to_string());
            },
            "crates",
            "main.rs reaches util.rs before itself",
        ),
        (
            |r| {
                complete!(r, glue)
                    .roots
                    .push(lunar_plugin_api::scan::GlueScan {
                        root: "main.rs".to_string(),
                        ..Default::default()
                    });
            },
            "glue",
            "it lists the roots [main.rs], but the unit's are []",
        ),
        (
            |r| {
                complete!(r, hook_sites).files.push(HookFile {
                    path: "notes.txt".to_string(),
                    sites: Vec::new(),
                });
            },
            "hook_sites",
            "it lists notes.txt, which is not a copied .rs, .c or .h file of the unit",
        ),
        (
            |r| {
                complete!(r, hook_sites).files.push(HookFile {
                    path: "r.h".to_string(),
                    sites: vec![HookSite {
                        line: 0,
                        hook: "android_vh_x".to_string(),
                        ..HookSite::default()
                    }],
                });
            },
            "hook_sites",
            "a fact of r.h is at line 0",
        ),
        (
            |r| {
                complete!(r, abi).files.push(AbiFile {
                    path: "main.rs".to_string(),
                    ioctl_handler: Some(0),
                    ..AbiFile::default()
                });
            },
            "abi",
            "a fact of main.rs is at line 0",
        ),
        (
            |r| {
                complete!(r, path_attrs).files.push(PathAttrFile {
                    path: "main.rs".to_string(),
                    attrs: vec![PathAttr {
                        line: 0,
                        target: "x.rs".to_string(),
                        module: None,
                    }],
                });
            },
            "path_attrs",
            "a fact of main.rs is at line 0",
        ),
        (
            |r| {
                complete!(r, trace_decls).files.push(TraceFile {
                    path: "main.rs".to_string(),
                    parsed: TraceParse::Error { chain: Vec::new() },
                });
            },
            "trace_decls",
            "main.rs fails with an empty chain",
        ),
        (
            |r| {
                complete!(r, trace_decls).files.push(TraceFile {
                    path: "main.rs".to_string(),
                    parsed: TraceParse::System {
                        system: TraceSystem {
                            name: "../../escape".to_string(),
                            ..TraceSystem::default()
                        },
                    },
                });
            },
            "trace_decls",
            "main.rs: the trace system ../../escape is not named by an identifier",
        ),
        (
            |r| {
                complete!(r, trace_decls).files.push(TraceFile {
                    path: "main.rs".to_string(),
                    parsed: TraceParse::System {
                        system: TraceSystem {
                            name: "demo".to_string(),
                            headers: vec!["../outside.h".to_string()],
                            ..TraceSystem::default()
                        },
                    },
                });
            },
            "trace_decls",
            "main.rs: the trace system demo includes ../outside.h, which is not a relative path of plain parts",
        ),
        (
            |r| {
                let files = &mut complete!(r, facade_uses).files;
                for path in ["util.rs", "main.rs"] {
                    files.push(FacadeFile {
                        path: path.to_string(),
                        ..FacadeFile::default()
                    });
                }
            },
            "facade_uses",
            "it lists main.rs after util.rs, out of the unit's order",
        ),
        (
            |r| {
                complete!(r, facade_table).items.push(FacadeItem {
                    file: "notes.txt".to_string(),
                    line: 1,
                    ..FacadeItem::default()
                });
            },
            "facade_table",
            "it names notes.txt, which is not a copied .rs file of the unit",
        ),
    ];
    for (change, kind, why) in cases {
        let answer = static_facts(&root, *change).facts(&ask).unwrap().units[0]
            .answer
            .clone()
            .unwrap();
        assert_eq!(
            answer.bad_facts.keys().copied().collect::<Vec<_>>(),
            [*kind],
            "{kind}: {:?}",
            answer.bad_facts
        );
        assert!(
            answer.bad_facts[kind].contains(why),
            "{kind}: {:?}",
            answer.bad_facts
        );
    }
    // The plugin reads these facts from the copy itself: one it cannot
    // read, with or without a chain, breaks the protocol.
    type Unreadable<'a> = (fn(&mut ScanResult), &'a str);
    let unreadable: &[Unreadable] = &[
        (
            |r| {
                r.units[0].facts.glue = Some(Fact::Unreadable {
                    chain: vec!["read main.rs".to_string(), "denied".to_string()],
                })
            },
            "it cannot read fact glue of unit core/r: read main.rs: denied",
        ),
        (
            |r| r.units[0].facts.abi = Some(Fact::Unreadable { chain: Vec::new() }),
            "fact abi of unit core/r is unreadable with an empty chain",
        ),
    ];
    for (change, why) in unreadable {
        let err = static_facts(&root, *change).facts(&ask).unwrap_err();
        let (code, message) = code_and_message(&err);
        assert_eq!(code, "plugin.hook_failed", "{message}");
        assert!(message.contains(why), "{message}");
    }
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_generate_stage_runs_the_plugin_each_time_with_no_memo() {
    use lunar_plugin_api::generate::{
        FeatureRequest, GENERATE_SCHEMA_VERSION, GenerateContext, GenerateMode, GenerateRequest,
        GenerateUnit,
    };
    let Some(bwrap) = testing::bwrap("scan") else {
        return;
    };
    let root = scan_tree("generate");
    knobs(
        &root,
        r#"{"generate": {"core/a": {"files": [{"path": "a.gen.c", "text": "int a;\n"}]}}}"#,
    );
    let runner = runner(&root, &bwrap);
    let context = GenerateContext {
        schema_version: GENERATE_SCHEMA_VERSION,
        runtime: runner.provider().runtime.clone(),
        marker: "marker".to_string(),
        mode: GenerateMode::Builtin,
        units: vec![GenerateUnit {
            id: "core/a".to_string(),
            vendor: "lunar".to_string(),
            request: GenerateRequest::Feature(FeatureRequest::default()),
        }],
        ..GenerateContext::default()
    };
    let count = || super::super::provider::tests::GENERATED.with(std::cell::Cell::get);
    let before = count();
    for _ in 0..2 {
        let result = runner.provider().run_generate(context.clone()).unwrap();
        assert_eq!(result.units.len(), 1);
        assert_eq!(result.units[0].id, "core/a");
        assert_eq!(result.units[0].files[0].path, "a.gen.c");
    }
    assert_eq!(count(), before + 2, "each generate run starts the plugin");
    // A plugin that fails is the hook's failure. The knobs are in the
    // plugin's directory, so each change takes a new runner.
    knobs(&root, r#"{"crash": true}"#);
    let runner = self::runner(&root, &bwrap);
    let err = runner.provider().run_generate(context.clone()).unwrap_err();
    let (code, message) = code_and_message(&err);
    assert_eq!(code, "plugin.hook_failed", "{message}");
    assert!(message.contains("the generate hook failed"), "{message}");
    assert!(message.contains("its entry exited with"), "{message}");
    // A field the result may not have is named escaped: its name is the
    // plugin's text and cannot start a line of its own.
    knobs(
        &root,
        r#"{"generate": {"core/a": {"files": [], "bogus\nline": 1}}}"#,
    );
    let runner = self::runner(&root, &bwrap);
    let err = runner.provider().run_generate(context).unwrap_err();
    let (code, message) = code_and_message(&err);
    assert_eq!(code, "plugin.hook_failed", "{message}");
    assert!(
        message.contains("result.json is not a generate result"),
        "{message}"
    );
    assert!(message.contains("bogus\\u{a}line"), "{message}");
    assert!(!message.contains("bogus\nline"), "{message}");
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn the_provider_answers_inspect_from_the_copies_in_the_sandbox() {
    use lunar_plugin_api::inspect::{
        INSPECT_SCHEMA_VERSION, InspectBuild, InspectContext, InspectObject, InspectUnit, UnitKind,
    };

    use crate::plugin::inspect::{self, InspectSource};

    let Some(bwrap) = testing::bwrap("inspect") else {
        return;
    };
    let root = scan_tree("inspect");
    let out = root.parent().unwrap().join("out");
    write(&out, "lunar/core/a/a.o", "object");
    write(&out, "lunar/core/a/lunar_exports.gen.o", "object");
    write(&out, "lunar/core/g/leaf.o", "object");
    write(&out, "lunar/core/g/g_glue.gen.o", "object");
    write(&out, "vmlinux", "image");
    let scan = runner(&root, &bwrap);
    let provider = scan.provider();
    let gates: Vec<&str> = provider
        .inspect_gates()
        .iter()
        .map(|g| g.id.as_str())
        .collect();
    assert_eq!(
        gates,
        [
            "signature",
            "hooks",
            "slot-records",
            "legacy-list",
            "export-records"
        ]
    );
    assert_eq!(
        provider.inspect_table().markers.objects.sections[0],
        ".discard.lunar_data_layout"
    );
    let object =
        |name: &str, source: &str, member: &str, exports: bool, glue: bool| InspectObject {
            name: name.to_string(),
            sources: vec![source.to_string()],
            generated: vec![member.to_string()],
            exports,
            glue,
            ..InspectObject::default()
        };
    let ask_with = |provider: &crate::plugin::provider::ProviderPlugin, objects: &[&str]| {
        let objects: Vec<String> = objects.iter().map(|o| o.to_string()).collect();
        let glue = vec!["g_glue.gen.o".to_string(), "leaf.o".to_string()];
        let mut run = provider.prepare().unwrap();
        let dir = run
            .input
            .add_unit(0, &out, Path::new("lunar/core/a"), &objects)
            .unwrap();
        let glue_dir = run
            .input
            .add_unit(1, &out, Path::new("lunar/core/g"), &glue)
            .unwrap();
        let vmlinux = run.input.add_kernel(&out, "vmlinux").unwrap();
        let context = InspectContext {
            schema_version: INSPECT_SCHEMA_VERSION,
            gates: provider
                .inspect_gates()
                .iter()
                .map(|g| g.id.clone())
                .collect(),
            vmlinux,
            units: vec![
                InspectUnit {
                    id: "core/a".to_string(),
                    kind: UnitKind::Built,
                    dir,
                    objects,
                    build: Some(InspectBuild {
                        objects: vec![object("a", "a.rs", "lunar_exports.gen.c", true, false)],
                    }),
                    ..InspectUnit::default()
                },
                InspectUnit {
                    id: "core/g".to_string(),
                    kind: UnitKind::Built,
                    dir: glue_dir,
                    objects: glue,
                    build: Some(InspectBuild {
                        objects: vec![object("g", "leaf.rs", "g_glue.gen.c", false, true)],
                    }),
                    ..InspectUnit::default()
                },
                InspectUnit {
                    id: "image".to_string(),
                    kind: UnitKind::Image,
                    ..InspectUnit::default()
                },
            ],
            ..InspectContext::default()
        };
        inspect::inspect(provider, context, run)
    };
    let ask = |provider: &crate::plugin::provider::ProviderPlugin| {
        ask_with(provider, &["a.o", "lunar_exports.gen.o"])
    };
    let output = ask(provider).unwrap();
    assert_eq!(
        output.units.keys().collect::<Vec<_>>(),
        ["core/a", "core/g", "image"]
    );
    // The export facts follow the build description; an object they name
    // that the unit does not have fails gate export-records.
    let gate = output.units["core/a"].gate("export-records");
    assert_eq!(gate, Some(&inspect::GateOutcome::Findings(Vec::new())));
    let output = ask_with(provider, &["a.o"]).unwrap();
    assert!(matches!(
        output.units["core/a"].gate("export-records"),
        Some(inspect::GateOutcome::Failure(_))
    ));
    // A bad answer is plugin.hook_failed.
    for (knob, expected) in [
        (
            "{\"drop_unit\": \"image\"}",
            "it does not answer for unit image",
        ),
        (
            "{\"drop_gate\": \"hooks\"}",
            "it does not answer gate hooks for unit core/a",
        ),
        (
            "{\"drop_fact\": \"kcfi\"}",
            "fact kcfi of unit core/a is missing",
        ),
        (
            "{\"extra_unit\": \"outside/x\"}",
            "it answers for unit outside/x, which lunar did not hand it",
        ),
        (
            "{\"drop_record_object\": true}",
            "fact export_records of unit core/a lists the objects [], but the Rust roots of the unit are in [a.o]",
        ),
        (
            "{\"extra_marker\": \"b\"}",
            "fact export_markers of unit core/a has markers of b, which is not an object with native exports or glue",
        ),
        (
            "{\"drop_glue_owner\": true}",
            "fact glue_kcfi of unit core/g has no readings of the glue object g",
        ),
    ] {
        knobs(&root, knob);
        let err = ask(runner(&root, &bwrap).provider()).unwrap_err();
        let (code, message) = code_and_message(&err);
        assert_eq!(code, "plugin.hook_failed", "{knob}: {message}");
        assert!(message.contains(expected), "{knob}: {message}");
    }
    reset(&root);
    let _ = fs::remove_dir_all(root.parent().unwrap());
}
