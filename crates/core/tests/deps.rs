// SPDX-License-Identifier: Apache-2.0
//! The dependency convention checks of `lunar vendor check` (W-DEP-DUP,
//! E-SRC-CFGREF, E-OEM-LEAK, W-HDR-XFEAT, W-RUST-XFEAT) on small v2
//! fixtures.

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::build::manifest::{self, CheckOptions, KernelCheck};
use lunar_core::build::problem::{Level, Problem};

const CODES: [&str; 5] = [
    "W-DEP-DUP",
    "E-SRC-CFGREF",
    "E-OEM-LEAK",
    "W-HDR-XFEAT",
    "W-RUST-XFEAT",
];

fn fixture(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("deps")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes feature `id` with `[relations]` body `relations`, extra manifest
/// tables `manifest`, extra `config.toml` text and `build.toml` text.
fn feature(dir: &Path, id: &str, relations: &str, manifest: &str, config: &str, build: &str) {
    let root = dir.join(id);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("manifest.toml"),
        format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[relations]\n{relations}\n{manifest}"
        ),
    )
    .unwrap();
    fs::write(
        root.join("config.toml"),
        format!("[enable]\ndescription = \"A fixture.\"\n{config}"),
    )
    .unwrap();
    fs::write(root.join("build.toml"), build).unwrap();
}

fn source(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!("// SPDX-License-Identifier: GPL-2.0-only\n{text}"),
    )
    .unwrap();
}

fn plain(dir: &Path, id: &str, relations: &str) {
    feature(dir, id, relations, "", "", "");
}

/// Writes a root `vendor.toml` with the members `(id, namespace, requires)`
/// and theirs. An OEM is a member vendor.
fn members(dir: &Path, members: &[(&str, &str, &[&str])]) {
    let manifest = |id: &str, namespace: &str, requires: &[&str], members: &[&str]| {
        format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"private\"\nbranches = [\"*\"]\nmembers = {members:?}\nrequires = {requires:?}\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
        )
    };
    let dirs: Vec<&str> = members.iter().map(|(_, namespace, _)| *namespace).collect();
    fs::write(dir.join("vendor.toml"), manifest("lunar", "", &[], &dirs)).unwrap();
    for (id, namespace, requires) in members {
        fs::create_dir_all(dir.join(namespace)).unwrap();
        fs::write(
            dir.join(namespace).join("vendor.toml"),
            manifest(id, namespace, requires, &[]),
        )
        .unwrap();
    }
}

/// The member `lunar-acme` in `oems/acme`, which requires the root vendor.
fn acme(dir: &Path) {
    members(dir, &[("lunar-acme", "oems/acme", &["lunar"])]);
}

/// The problems with the codes under test, as (code, file, line).
fn found(dir: &Path) -> Vec<Problem> {
    let report = manifest::check(
        &support::index(dir),
        None,
        &CheckOptions {
            generate_modinfo: false,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: lunar_core::source::version::Date::today_utc(),
            review_after: None,
        },
    )
    .unwrap();
    report
        .problems
        .into_iter()
        .filter(|p| CODES.contains(&p.code))
        .collect()
}

fn places(problems: &[Problem], code: &str) -> Vec<(String, Option<usize>)> {
    problems
        .iter()
        .filter(|p| p.code == code)
        .map(|p| (p.file.clone(), p.line))
        .collect()
}

#[test]
fn a_config_reference_without_a_relation_is_an_error() {
    let dir = fixture("levels");
    plain(&dir, "b", "");
    plain(&dir, "a", "");
    source(&dir, "a/a.c", "#if IS_ENABLED(CONFIG_LUNAR_B)\n#endif\n");
    let problems = found(&dir);
    assert!(!problems.is_empty());
    assert!(
        problems
            .iter()
            .all(|p| p.code == "E-SRC-CFGREF" && p.level == Level::Error),
        "{problems:?}"
    );
}

#[test]
fn duplicate_depends_on_a_requires_target() {
    let dir = fixture("dep-dup");
    plain(&dir, "b", "");
    feature(
        &dir,
        "a",
        "requires = [\"b\"]",
        "",
        "depends = { all = [\"LUNAR_B\", \"SMP\"] }\n\n[extra]\ntype = \"bool\"\ntitle = \"Extra\"\ndescription = \"Extra.\"\ndepends = { all = [\"enable\", \"LUNAR_B\"] }\n\n[other]\ntype = \"bool\"\ntitle = \"Other\"\ndescription = \"Other.\"\ndepends = { all = [\"LUNAR_B\"] }\n",
        "",
    );
    let problems = found(&dir);
    let file = "a/config.toml".to_string();
    assert_eq!(
        places(&problems, "W-DEP-DUP"),
        [(file.clone(), Some(1)), (file, Some(5))],
        "{problems:?}"
    );
    assert!(problems[0].message.contains("enable symbol of b"));
}

#[test]
fn optional_target_in_depends_is_not_a_duplicate() {
    let dir = fixture("dep-optional");
    plain(&dir, "b", "");
    feature(
        &dir,
        "a",
        "optional = [\"b\"]",
        "",
        "depends = { expr = \"LUNAR_B || !LUNAR_B\" }\n",
        "",
    );
    assert!(places(&found(&dir), "W-DEP-DUP").is_empty());
}

#[test]
fn source_config_reference_needs_a_relation() {
    let dir = fixture("cfgref");
    plain(&dir, "b", "");
    plain(&dir, "c", "");
    plain(&dir, "d", "requires = [\"a\"]");
    plain(&dir, "a", "after = [\"c\"]");
    source(
        &dir,
        "a/a.c",
        "/* CONFIG_LUNAR_B in a comment does not count */\n#ifdef CONFIG_LUNAR_B_MODULE\n#endif\nint x = IS_ENABLED(CONFIG_LUNAR_B);\nint y = IS_ENABLED(CONFIG_LUNAR_C);\nint z = IS_ENABLED(CONFIG_LUNAR_D);\nint w = IS_ENABLED(CONFIG_LUNAR_A);\nconst char *s = \"CONFIG_LUNAR_B\";\n",
    );
    source(&dir, "a/ffi/mod.rs", "#[cfg(CONFIG_LUNAR_B)]\nfn f() {}\n");
    // A fault fixture may require the feature it tests, but production
    // code still never names the fixture.
    plain(&dir, "tests/fault", "requires = [\"a\"]");
    source(
        &dir,
        "a/fault.c",
        "int f = IS_ENABLED(CONFIG_LUNAR_TESTS_FAULT);\n",
    );
    source(
        &dir,
        "tests/fault/fault.c",
        "int g = IS_ENABLED(CONFIG_LUNAR_A);\n",
    );
    let problems = found(&dir);
    assert_eq!(
        places(&problems, "E-SRC-CFGREF"),
        [
            ("a/a.c".to_string(), Some(3)),
            ("a/a.c".to_string(), Some(5)),
            ("a/fault.c".to_string(), Some(2)),
            ("a/ffi/mod.rs".to_string(), Some(2)),
        ],
        "{problems:?}"
    );
}

#[test]
fn root_features_never_name_member_features() {
    let dir = fixture("oem-leak");
    acme(&dir);
    feature(
        &dir,
        "oems/acme/sched/boost",
        "requires = [\"kernel/host\"]",
        "[integrate]\nheaders = { \"include/lunar/acme/boost.h\" = \"boost.h\", \"include/lunar/boost_api.h\" = \"boost.h\", \"include/lunar/boostdir/x.h\" = \"boost.h\" }\n",
        "",
        "",
    );
    source(
        &dir,
        "oems/acme/sched/boost/boost.h",
        "int acme_boost(void);\n",
    );
    source(
        &dir,
        "oems/acme/sched/boost/boost.c",
        "#include <lunar/acme/boost.h>\nint acme_boost(void) { return IS_ENABLED(CONFIG_LUNAR_KERNEL_HOST); }\nEXPORT_SYMBOL_GPL(acme_boost);\n",
    );
    feature(
        &dir,
        "kernel/host",
        "optional = [\"oems/acme/sched/boost\"]",
        "",
        "depends = { all = [\"LUNAR_ACME_UNKNOWN\"] }\n",
        "",
    );
    source(
        &dir,
        "kernel/host/host.c",
        "#include <lunar/acme/boost.h>\nvoid f(void)\n{\n\tif (IS_ENABLED(CONFIG_LUNAR_ACME_SCHED_BOOST))\n\t\tacme_boost();\n}\n",
    );
    // An installed header outside the member's namespace segment, and a
    // header in a directory only the member installs into.
    plain(&dir, "kernel/reader", "");
    source(
        &dir,
        "kernel/reader/reader.c",
        "#include <lunar/boost_api.h>\n#include <lunar/boostdir/patched.h>\n",
    );
    // The root vendor's tests/ is root code too: it does not require the
    // member either.
    plain(
        &dir,
        "tests/acme_harness",
        "requires = [\"oems/acme/sched/boost\"]",
    );
    source(
        &dir,
        "tests/acme_harness/h.c",
        "int t(void) { return acme_boost(); }\n",
    );
    let problems = found(&dir);
    let leaks = places(&problems, "E-OEM-LEAK");
    assert_eq!(
        leaks,
        [
            // relation
            ("kernel/host/manifest.toml".to_string(), Some(9)),
            // option
            ("kernel/host/config.toml".to_string(), Some(1)),
            // CONFIG_ reference, exported symbol, <lunar/acme/...> header
            ("kernel/host/host.c".to_string(), Some(5)),
            ("kernel/host/host.c".to_string(), Some(6)),
            ("kernel/host/host.c".to_string(), Some(2)),
            // installed header, header directory of the member
            ("kernel/reader/reader.c".to_string(), Some(2)),
            ("kernel/reader/reader.c".to_string(), Some(3)),
            ("tests/acme_harness/manifest.toml".to_string(), Some(9)),
            ("tests/acme_harness/h.c".to_string(), Some(2)),
        ],
        "{problems:?}"
    );
    assert!(
        problems.iter().all(|p| !p.file.starts_with("oems/")),
        "{problems:?}"
    );
    let relation = problems
        .iter()
        .find(|p| p.code == "E-OEM-LEAK" && p.file == "kernel/host/manifest.toml")
        .unwrap();
    assert!(
        relation
            .message
            .contains("vendor lunar does not require vendor lunar-acme"),
        "{relation:?}"
    );

    // Without vendor.toml there is one vendor, and oems/ is a directory
    // like any other.
    fs::remove_file(dir.join("vendor.toml")).unwrap();
    fs::remove_file(dir.join("oems/acme/vendor.toml")).unwrap();
    assert_eq!(places(&found(&dir), "E-OEM-LEAK"), []);
}

#[test]
fn symbols_follow_the_vendor_that_defines_them() {
    let dir = fixture("oem-symbol");
    acme(&dir);
    // A root feature whose ID starts with the member's last namespace
    // segment derives symbols with the member's prefix: the option squat
    // of the root feature acme is LUNAR_ACME_SQUAT. A root feature that
    // requires it would name it without a leak.
    feature(&dir, "acme", "", "", "[squat]\ntype = \"bool\"\n", "");
    plain(&dir, "kernel/user", "requires = [\"acme\"]");
    source(
        &dir,
        "kernel/user/user.c",
        "int x = IS_ENABLED(CONFIG_LUNAR_ACME_SQUAT);\n",
    );
    // So do enum values: LUNAR_ACME_MODE with the values fast and slow is
    // LUNAR_ACME_MODE_FAST and LUNAR_ACME_MODE_SLOW.
    let path = dir.join("acme/config.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        format!("{text}[mode]\ntype = \"enum\"\nvalues = {{ fast = {{}}, slow = {{}} }}\n"),
    )
    .unwrap();
    let problems = found(&dir);
    assert_eq!(
        places(&problems, "E-OEM-LEAK"),
        [
            ("acme/config.toml".to_string(), Some(3)),
            ("acme/config.toml".to_string(), Some(5)),
            ("acme/config.toml".to_string(), Some(5)),
            ("acme/config.toml".to_string(), Some(5)),
        ],
        "{problems:?}"
    );
    let squat = problems
        .iter()
        .find(|p| p.file == "acme/config.toml")
        .unwrap();
    assert!(
        squat
            .message
            .contains("defines LUNAR_ACME_SQUAT, which has the symbol prefix of vendor lunar-acme"),
        "{squat:?}"
    );
}

#[test]
fn members_name_only_the_vendors_they_require() {
    let dir = fixture("member-leak");
    members(
        &dir,
        &[
            ("lunar-acme", "oems/acme", &["lunar"]),
            ("lunar-beta", "oems/beta", &["lunar"]),
            ("lunar-gamma", "brands/gamma", &["lunar", "lunar-acme"]),
        ],
    );
    plain(&dir, "kernel/host", "");
    plain(&dir, "oems/acme/boost", "requires = [\"kernel/host\"]");
    source(
        &dir,
        "oems/acme/boost/boost.c",
        "int x = IS_ENABLED(CONFIG_LUNAR_KERNEL_HOST);\n",
    );
    // Another member that does not require acme names it.
    plain(&dir, "oems/beta/user", "optional = [\"oems/acme/boost\"]");
    source(
        &dir,
        "oems/beta/user/user.c",
        "int y = IS_ENABLED(CONFIG_LUNAR_ACME_BOOST);\n",
    );
    // A member that requires acme may.
    plain(
        &dir,
        "brands/gamma/user",
        "requires = [\"oems/acme/boost\"]",
    );
    source(
        &dir,
        "brands/gamma/user/user.c",
        "int z = IS_ENABLED(CONFIG_LUNAR_ACME_BOOST);\n",
    );
    let problems = found(&dir);
    assert_eq!(
        places(&problems, "E-OEM-LEAK"),
        [
            ("oems/beta/user/manifest.toml".to_string(), Some(9)),
            ("oems/beta/user/user.c".to_string(), Some(2)),
        ],
        "{problems:?}"
    );
    assert!(
        problems.iter().filter(|p| p.code == "E-OEM-LEAK").all(|p| p
            .message
            .contains("vendor lunar-beta does not require vendor lunar-acme")),
        "{problems:?}"
    );
}

#[test]
fn oem_test_fixtures_standing_in_for_stock_providers_are_not_leaks() {
    let dir = fixture("oem-test-stand-in");
    acme(&dir);
    plain(&dir, "oems/acme/tests/panel_harness", "");
    source(
        &dir,
        "oems/acme/tests/panel_harness/h.c",
        "int stock_panel_register(void) { return 0; }\nEXPORT_SYMBOL(stock_panel_register);\nint acme_harness_poke(void) { return 0; }\nEXPORT_SYMBOL(acme_harness_poke);\n",
    );
    plain(&dir, "tests/panel_stand_in", "");
    source(
        &dir,
        "tests/panel_stand_in/p.c",
        "int stock_panel_register(void) { return 0; }\nEXPORT_SYMBOL(stock_panel_register);\n",
    );
    plain(&dir, "kernel/host", "");
    source(
        &dir,
        "kernel/host/host.c",
        "int stock_panel_register(void);\nint acme_harness_poke(void);\nint f(void) { return stock_panel_register(); }\nint g(void) { return acme_harness_poke(); }\n",
    );
    let problems = found(&dir);
    // The stock name has a stand-in the root vendor may name; the member
    // fixture's own helper is still member code.
    assert_eq!(
        places(&problems, "E-OEM-LEAK"),
        [("kernel/host/host.c".to_string(), Some(3))],
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.code == "E-OEM-LEAK" && p.message.starts_with("acme_harness_poke ")),
        "{problems:?}"
    );
}

#[test]
fn oem_reexports_allow_only_the_host_to_name_its_own_symbols() {
    let dir = fixture("oem-reexports");
    acme(&dir);
    plain(&dir, "kernel/host", "");
    feature(
        &dir,
        "oems/acme/sched/boost",
        "requires = [\"kernel/host\"]",
        "[abi]\nreexports = [\"host_state\"]\n",
        "",
        "contribute = [{ host = \"kernel/host\", object = \"host\", sources = [\"boost.c\"], when = \"enable\" }]\n",
    );
    source(
        &dir,
        "oems/acme/sched/boost/boost.c",
        "EXPORT_PER_CPU_SYMBOL_GPL(host_state);\nEXPORT_SYMBOL_GPL(oem_state);\n",
    );
    source(
        &dir,
        "kernel/host/host.c",
        "int host_state;\nint call(void) { return oem_state; }\n",
    );
    plain(&dir, "kernel/other", "");
    source(
        &dir,
        "kernel/other/other.c",
        "int call(void) { return host_state; }\n",
    );
    let problems = found(&dir);
    assert_eq!(
        places(&problems, "E-OEM-LEAK"),
        [
            ("kernel/host/host.c".to_string(), Some(3)),
            ("kernel/other/other.c".to_string(), Some(2)),
        ],
        "{problems:?}"
    );
}

#[test]
fn headers_of_other_features() {
    let dir = fixture("headers");
    feature(
        &dir,
        "b",
        "",
        "[integrate]\nheaders = { \"include/lunar/b.h\" = \"b.h\" }\n",
        "",
        "",
    );
    source(&dir, "b/b.h", "int b(void);\n");
    source(&dir, "b/internal.h", "int bi(void);\n");
    feature(
        &dir,
        "a",
        "",
        "",
        "",
        "[flags]\ninclude_dirs = [\n  \"kernel/sched\",\n  \"lunar/b\",\n]\n",
    );
    source(
        &dir,
        "a/a.c",
        "#include <linux/module.h>\n#include <lunar/b.h>\n#include \"../b/internal.h\"\n#include \"local.h\"\n",
    );
    source(
        &dir,
        "a/main.rs",
        "// lunar::export_headers!(\"lunar/b.h\"); in a comment does not count\nlunar::export_headers!(\n    \"linux/sched.h\",\n    \"lunar/b.h\",\n);\n",
    );
    source(&dir, "a/local.h", "int a(void);\n");
    plain(&dir, "c", "requires = [\"b\"]");
    source(&dir, "c/c.c", "#include <lunar/b.h>\n");
    let problems = found(&dir);
    assert_eq!(
        places(&problems, "W-HDR-XFEAT"),
        [
            ("a/build.toml".to_string(), Some(4)),
            ("a/a.c".to_string(), Some(3)),
            ("a/a.c".to_string(), Some(4)),
            ("a/main.rs".to_string(), Some(5)),
        ],
        "{problems:?}"
    );
}

#[test]
fn rust_imports_check_stock_collisions_and_symbol_lookup() {
    let dir = fixture("rust");
    plain(&dir, "b", "");
    source(
        &dir,
        "b/b.c",
        "int b_export(void) { return 0; }\nEXPORT_SYMBOL_GPL(b_export);\n",
    );
    plain(&dir, "tests/stub", "");
    source(
        &dir,
        "tests/stub/stub.c",
        "int stock_provider(void) { return 0; }\nEXPORT_SYMBOL(stock_provider);\n",
    );
    plain(&dir, "a", "requires = [\"b\"]");
    source(
        &dir,
        "a/ffi/mod.rs",
        "// extern \"C\" { fn b_export(); } in a comment does not count\nlunar::import! {\n    stock: \"provider\",\n    fn b_export() -> i32;\n    fn stock_provider() -> i32;\n    fn a_symbol_get(name: *const u8) -> *mut u8;\n}\n\nfn f() {\n    let _ = bindings::__symbol_get;\n    let _ = lunar::symbol_get!(Provider);\n}\n",
    );
    for id in ["a", "b", "tests/stub"] {
        fs::write(
            dir.join(id).join("README.md"),
            "# Fixture\n\nExercise dependency checks.\n",
        )
        .unwrap();
    }
    let report = manifest::check(
        &support::index(&dir),
        None,
        &CheckOptions {
            generate_modinfo: false,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: lunar_core::source::version::Date::today_utc(),
            review_after: None,
        },
    )
    .unwrap();
    let problems = report.problems;
    assert_eq!(
        places(&problems, "W-RUST-XFEAT"),
        [
            ("a/ffi/mod.rs".to_string(), Some(3)),
            ("a/ffi/mod.rs".to_string(), Some(11)),
        ],
        "{problems:?}"
    );
    let imports: Vec<_> = problems
        .iter()
        .filter(|problem| problem.code == "E-RUST" && problem.message.contains("stock: "))
        .collect();
    assert_eq!(imports.len(), 1, "{problems:?}");
    assert!(imports[0].message.contains("b_export"), "{imports:?}");
}

#[test]
fn selected_rust_imports_resolve_unselected_sources_and_header_types() {
    let dir = fixture("selected_imports");
    feature(
        &dir,
        "provider",
        "",
        "",
        "",
        "[rust.bindgen]\nheader = \"ffi/layout.h\"\nallowlist_file = [\"ffi/layout.h\"]\n",
    );
    source(
        &dir,
        "provider/ffi/layout.h",
        "struct state { int value; };\n",
    );
    source(
        &dir,
        "provider/main.rs",
        "#[lunar::export(gpl, symbol = sample_read)]\nfn read(state: *mut state) -> i32 { 0 }\n",
    );
    source(
        &dir,
        "provider/helper.c",
        "int sample_c(void) { return 0; }\nEXPORT_SYMBOL_GPL(sample_c);\n",
    );
    let golden = dir.join("provider/abi/expected-exports.symvers");
    fs::create_dir_all(golden.parent().unwrap()).unwrap();
    fs::write(golden, "0x00000000\tsample_read\t-\tEXPORT_SYMBOL_GPL\t\n").unwrap();
    plain(&dir, "consumer", "requires = [\"provider\"]");
    source(
        &dir,
        "consumer/ffi/mod.rs",
        "lunar::import! { from: \"provider\", fn sample_read(state: *mut crate::ffi::state) -> i32; }\nlunar::import! { stock: \"sample\", fn sample_c() -> i32; }\n",
    );
    for id in ["consumer", "provider"] {
        fs::write(
            dir.join(id).join("README.md"),
            "# Fixture\n\nExercise imports during selected-feature validation.\n",
        )
        .unwrap();
    }
    let report = manifest::check(
        &support::index(&dir),
        Some(&["consumer".to_string()]),
        &CheckOptions {
            generate_modinfo: false,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: lunar_core::source::version::Date::today_utc(),
            review_after: None,
        },
    )
    .unwrap();
    let imports: Vec<_> = report
        .problems
        .iter()
        .filter(|problem| problem.code == "E-RUST")
        .collect();
    assert_eq!(imports.len(), 1, "{:?}", report.problems);
    assert!(imports[0].message.contains("sample_c"), "{imports:?}");
}
