// SPDX-License-Identifier: Apache-2.0
//! Restricted hook capacity uses the same rules for C and Rust declarations.

use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::build::manifest::{self, CheckOptions, KernelCheck};
use lunar_core::build::problem::Problem;

mod support;

fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn fixture(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("rust-rvh")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    for id in ["a", "b", "c"] {
        write(
            &dir,
            &format!("{id}/manifest.toml"),
            &format!(
                "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
            ),
        );
        write(
            &dir,
            &format!("{id}/config.toml"),
            "[enable]\ndescription = \"A fixture.\"\n",
        );
        write(&dir, &format!("{id}/build.toml"), "");
    }
    dir
}

fn native(dir: &Path, id: &str) {
    write(
        dir,
        &format!("{id}/hook.rs"),
        &format!(
            "// SPDX-License-Identifier: GPL-2.0\n#[lunar::hook(android_rvh_shared, symbol = {id}_shared)]\nfn handler(data: &(), task: *mut T) {{}}\n"
        ),
    );
}

fn c_registration(dir: &Path, id: &str, data: &str) {
    write(
        dir,
        &format!("{id}/hook.c"),
        &format!(
            "// SPDX-License-Identifier: GPL-2.0\nregister_trace_android_rvh_shared(callback, {data});\n"
        ),
    );
}

fn selected(dir: &Path, ids: &[&str]) -> Vec<Problem> {
    let index = support::index(dir);
    manifest::check_selected(
        &index,
        &ids.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
        false,
    )
    .unwrap()
}

fn rvh_errors(problems: &[Problem]) -> Vec<&Problem> {
    problems.iter().filter(|p| p.code == "E-RVH").collect()
}

fn report(dir: &Path) -> manifest::CheckReport {
    manifest::check(
        &support::index(dir),
        None,
        &CheckOptions {
            generate_modinfo: false,
            kernel: KernelCheck::Skip,
            repo_wide: true,
            today: lunar_core::source::version::Date::today_utc(),
            review_after: None,
        },
    )
    .unwrap()
}

#[test]
fn native_rust_and_c_share_two_null_slots_but_a_third_is_rejected() {
    let dir = fixture("native");
    c_registration(&dir, "a", "NULL");
    native(&dir, "b");
    native(&dir, "c");
    assert!(rvh_errors(&selected(&dir, &["a", "b"])).is_empty());
    let problems = selected(&dir, &["a", "b", "c"]);
    let errors = rvh_errors(&problems);
    assert_eq!(errors.len(), 1, "{problems:?}");
    assert!(
        errors[0]
            .message
            .contains("registered by 3 selected features")
    );
    assert!(errors[0].message.contains("b/hook.rs:2") && errors[0].message.contains("c/hook.rs:2"));
}

#[test]
fn native_rust_cannot_share_with_a_non_null_c_registration() {
    let dir = fixture("private-data");
    c_registration(&dir, "a", "&private");
    native(&dir, "b");
    assert_eq!(rvh_errors(&selected(&dir, &["a", "b"])).len(), 1);
}

#[test]
fn legacy_c_rvh_macros_are_counted_conservatively() {
    let dir = fixture("legacy");
    c_registration(&dir, "a", "NULL");
    for declaration in [
        "LUNAR_RUST_RVH(android_rvh_shared, TP_PROTO(void *data, int value), TP_ARGS(data, value));",
        "LUNAR_RUST_RVH_AS(other, android_rvh_shared, TP_PROTO(void *data, int value), TP_ARGS(data, value));",
    ] {
        write(
            &dir,
            "b/bridge.c",
            &format!("// SPDX-License-Identifier: GPL-2.0\n{declaration}\n"),
        );
        assert_eq!(rvh_errors(&selected(&dir, &["a", "b"])).len(), 1);
    }
}

#[test]
fn legacy_rust_declaration_and_c_macro_own_one_site() {
    let dir = fixture("legacy-pair");
    write(
        &dir,
        "b/hook.rs",
        "// SPDX-License-Identifier: GPL-2.0\n#[lunar::hook(android_rvh_shared, symbol = other, abi)]\nfn handler(data: &(), value: i32) {}\n",
    );
    write(
        &dir,
        "b/bridge.c",
        "// SPDX-License-Identifier: GPL-2.0\nLUNAR_RUST_RVH_AS(other, android_rvh_shared, TP_PROTO(void *data, int value), TP_ARGS(data, value));\n",
    );
    let report = report(&dir);
    assert_eq!(report.rvh["b"]["shared"].len(), 1);
    assert!(!report.rvh["b"]["shared"][0].null_data);
    assert!(!report.problems.iter().any(|p| p.code == "W-RVH"));
}

#[test]
fn c_owned_rust_bridge_and_helper_do_not_double_count_explicit_null_registration() {
    let dir = fixture("bridge");
    c_registration(&dir, "a", "NULL");
    write(
        &dir,
        "b/hook.rs",
        "// SPDX-License-Identifier: GPL-2.0\n#[lunar::hook(android_rvh_shared, symbol = other, bridge)]\nfn handler(value: i32) {}\n",
    );
    write(
        &dir,
        "b/bridge.c",
        "// SPDX-License-Identifier: GPL-2.0\nLUNAR_RUST_RVH_AS(other, android_rvh_shared, TP_PROTO(void *data, int value), TP_ARGS(data, value));\nregister_trace_android_rvh_shared(lunar_rust_vh_probe_other, NULL);\n",
    );
    assert!(rvh_errors(&selected(&dir, &["a", "b"])).is_empty());
    let report = report(&dir);
    assert_eq!(report.rvh["b"]["shared"].len(), 1);
    assert!(report.rvh["b"]["shared"][0].null_data);
}

#[test]
fn rust_bridge_alone_does_not_register_a_hook() {
    let dir = fixture("bridge-only");
    write(
        &dir,
        "a/hook.rs",
        "// SPDX-License-Identifier: GPL-2.0\n#[lunar::hook(android_rvh_shared, symbol = other, bridge)]\nfn handler(value: i32) {}\n",
    );
    assert!(!report(&dir).rvh.contains_key("a"));
}

#[test]
fn rust_rvh_scanner_ignores_comments_literals_and_patches() {
    let dir = fixture("ignored");
    let declaration = "#[lunar::hook(android_rvh_shared)] fn handler(data: &(), task: *mut T) {}";
    write(
        &dir,
        "a/hook.rs",
        &format!(
            "// SPDX-License-Identifier: GPL-2.0\n// {declaration}\n/* outer /* nested */ {declaration} */\nconst DOC: &str = r###\"{declaration}\"###;\nconst TEXT: &str = \"#[lunar::hook(android_rvh_shared)] fn h(data: &(), task: *mut T) {{}}\";\n"
        ),
    );
    write(&dir, "a/patches/hook.rs", declaration);
    write(
        &dir,
        "a/bridge.c",
        "// SPDX-License-Identifier: GPL-2.0\n/* LUNAR_RUST_RVH(android_rvh_shared, x, y); */\n",
    );
    assert!(!report(&dir).rvh.contains_key("a"));
}

#[test]
fn rust_rvh_not_built_and_same_feature_repeats_follow_c_rules() {
    let dir = fixture("not-built");
    native(&dir, "a");
    native(&dir, "b");
    native(&dir, "c");
    write(&dir, "c/build.toml", "[flags]\nnot_built = [\"hook.rs\"]\n");
    assert!(rvh_errors(&selected(&dir, &["a", "b", "c"])).is_empty());
    let text = fs::read_to_string(dir.join("a/hook.rs")).unwrap();
    write(&dir, "a/second.rs", &text);
    assert!(rvh_errors(&selected(&dir, &["a"])).is_empty());
    assert!(
        report(&dir)
            .problems
            .iter()
            .any(|p| p.code == "W-RVH" && p.feature.as_deref() == Some("a"))
    );
    assert_eq!(rvh_errors(&selected(&dir, &["a", "b"])).len(), 1);
}

#[test]
fn not_built_registrations_are_not_counted_for_w_rvh() {
    let dir = fixture("not-built-w-rvh");
    write(&dir, "a/build.toml", "[flags]\nnot_built = [\"stats.c\"]\n");
    write(
        &dir,
        "a/stats.c",
        "// SPDX-License-Identifier: GPL-2.0\nregister_trace_android_rvh_shared(first, NULL);\nregister_trace_android_rvh_shared(second, NULL);\n",
    );
    let w_rvh = |report: &manifest::CheckReport| {
        report.problems.iter().filter(|p| p.code == "W-RVH").count()
    };
    let only_not_built = report(&dir);
    assert!(!only_not_built.rvh.contains_key("a"));
    assert_eq!(w_rvh(&only_not_built), 0, "{:?}", only_not_built.problems);

    // One built registration next to the not_built ones is no repeat.
    c_registration(&dir, "a", "NULL");
    let with_built = report(&dir);
    assert_eq!(with_built.rvh["a"]["shared"].len(), 1);
    assert_eq!(w_rvh(&with_built), 0, "{:?}", with_built.problems);

    // A feature whose registrations are all not_built is no third user of the hook.
    fs::remove_file(dir.join("a/hook.c")).unwrap();
    c_registration(&dir, "b", "NULL");
    c_registration(&dir, "c", "NULL");
    let repository = report(&dir);
    assert_eq!(w_rvh(&repository), 0, "{:?}", repository.problems);
}

#[test]
fn three_native_rust_registrations_exceed_restricted_hook_capacity() {
    let dir = fixture("three-native");
    for id in ["a", "b", "c"] {
        native(&dir, id);
    }
    assert_eq!(rvh_errors(&selected(&dir, &["a", "b", "c"])).len(), 1);
}

#[test]
fn excluded_c_alternative_cannot_suppress_a_built_legacy_helper() {
    let dir = fixture("excluded-alternative");
    c_registration(&dir, "a", "NULL");
    write(
        &dir,
        "b/build.toml",
        "[flags]\nnot_built = [\"alternative.c\"]\n",
    );
    write(
        &dir,
        "b/bridge.c",
        "// SPDX-License-Identifier: GPL-2.0\nLUNAR_RUST_RVH_AS(other, android_rvh_shared, proto, args);\n",
    );
    write(
        &dir,
        "b/alternative.c",
        "// SPDX-License-Identifier: GPL-2.0\nregister_trace_android_rvh_shared(lunar_rust_vh_probe_other, NULL);\n",
    );
    assert_eq!(rvh_errors(&selected(&dir, &["a", "b"])).len(), 1);
}

#[test]
fn test_fixtures_that_take_the_slots_on_purpose_are_not_counted() {
    let dir = fixture("test-fixture");
    for (path, text) in [
        (
            "tests/probe/manifest.toml",
            "name = \"probe\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n",
        ),
        (
            "tests/probe/config.toml",
            "[enable]\ndescription = \"A fixture.\"\n",
        ),
        ("tests/probe/build.toml", ""),
    ] {
        write(&dir, path, text);
    }
    c_registration(&dir, "a", "NULL");
    c_registration(&dir, "b", "NULL");
    c_registration(&dir, "tests/probe", "NULL");
    let problems = selected(&dir, &["a", "b", "tests/probe"]);
    assert!(rvh_errors(&problems).is_empty(), "{problems:?}");
    let report = report(&dir);
    assert!(report.rvh.contains_key("tests/probe"));
    assert!(
        !report.problems.iter().any(|p| p.code == "W-RVH"),
        "{:?}",
        report.problems
    );

    // A third feature that is no test fixture still exceeds the slots.
    c_registration(&dir, "c", "NULL");
    assert_eq!(rvh_errors(&selected(&dir, &["a", "b", "c"])).len(), 1);
    assert!(report_has_w_rvh(&dir));
}

fn report_has_w_rvh(dir: &Path) -> bool {
    report(dir).problems.iter().any(|p| p.code == "W-RVH")
}
