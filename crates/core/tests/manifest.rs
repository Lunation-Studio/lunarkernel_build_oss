// SPDX-License-Identifier: Apache-2.0
//! The v2 manifest parser and checker on the fixture vendor trees
//! (`tests/fixtures/vendor-v2`, `tests/fixtures/vendor-v2-stage4`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use lunar_core::build::index::VendorIndex;

mod support;
use lunar_core::build::manifest::manifest::RustRuntime;
use lunar_core::build::manifest::{self, CheckOptions, CheckReport, KernelCheck};
use lunar_core::build::problem::{Level, Problem};
use lunar_core::build::rust_runtime::Runtime;
use lunar_core::source::kconfig::KernelSymbols;
use lunar_core::source::version::Date;

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn fixture(name: &str) -> PathBuf {
    workspace().join("tests/fixtures").join(name)
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("manifest-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A copy of the main fixture tree to mutate.
fn copy(name: &str) -> PathBuf {
    let dir = tmp(name).join("vendor");
    copy_dir(&fixture("vendor-v2"), &dir);
    dir
}

fn options(kernel: KernelCheck<'_>) -> CheckOptions<'_> {
    CheckOptions {
        generate_modinfo: false,
        kernel,
        repo_wide: true,
        today: Date::today_utc(),
        review_after: None,
    }
}

fn check_dir(dir: &Path) -> CheckReport {
    let index = support::index(dir);
    manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap()
}

/// [`check_dir`] with the Rust runtime of lunar's vendor tree (`rust/lunar`,
/// whose extension areas `core/ext` provides) in the index: a stand-in for
/// its `[provides] rust_runtime`, which would also need the provider
/// vendor's scan plugin and a scan as the provider.
fn check_with_runtime(dir: &Path) -> CheckReport {
    let mut index = support::index(dir);
    index.runtime = Some(Runtime {
        feature: "rust/lunar".to_string(),
        vendor: "lunar".to_string(),
        declared: RustRuntime {
            plugin: "lunar-rust".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
            ctypes_prefix: "::lunar::ffi".to_string(),
            legacy_lookup: "lunar_symbol_get_legacy".to_string(),
            ext_feature: "core/ext".to_string(),
            ext_layout: "core/ext_layout.rs".to_string(),
        },
    });
    manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap()
}

fn rust_fixture(name: &str, build: &str) -> PathBuf {
    use lunar_core::build::manifest::BuildSpec;

    let dir = tmp(name);
    append(
        &dir,
        "rust/test/manifest.toml",
        "name = \"Rust test\"\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[preset]\nenable = \"m\"\n",
    );
    append(
        &dir,
        "rust/test/config.toml",
        "[enable]\n[optional]\ntype = \"tristate\"\n",
    );
    append(
        &dir,
        "rust/test/README.md",
        "# Rust test\n\nExercise test objects.\n",
    );
    append(&dir, "rust/test/build.toml", build);
    let parsed = BuildSpec::parse(build).unwrap();
    for source in parsed.object.iter().flat_map(|o| o.get_ref().all_sources()) {
        if !dir.join("rust/test").join(source).exists() {
            append(
                &dir,
                &format!("rust/test/{source}"),
                "// SPDX-License-Identifier: GPL-2.0\n",
            );
        }
    }
    append(
        &dir,
        "rust/test/child.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    append(
        &dir,
        "rust/lunar/manifest.toml",
        "name = \"Lunar crate\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n",
    );
    append(
        &dir,
        "rust/lunar/README.md",
        "# Lunar crate\n\nProvide the test Rust crate.\n",
    );
    append(&dir, "rust/lunar/config.toml", "[enable]\n");
    append(&dir, "rust/lunar/build.toml", "");
    dir
}

#[test]
fn module_kconfig_requires_module_support() {
    let dir = rust_fixture(
        "module-kconfig-mode",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n\n[flags]\nmodule_kconfig = true\n",
    );
    assert!(check_dir(&dir).problems.is_empty());
    let path = dir.join("rust/test/manifest.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        manifest.replace("[\"builtin\", \"module\"]", "[\"builtin\"]"),
    )
    .unwrap();
    assert!(check_dir(&dir).problems.iter().any(|problem| {
        problem.code == "E-MODE" && problem.message == "module_kconfig requires module support"
    }));
}

#[test]
fn rust_sources_and_mixed_objects_skip_modinfo_and_unlisted_children() {
    for (index, build) in [
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\", \"shim.c\"]\nwhen = \"enable\"\nmodinfo = \"none\"\n",
    ].iter().enumerate() {
        let dir = rust_fixture(&format!("rust-valid-{index}"), build);
        if dir.join("rust/test/shim.c").exists() {
            append(&dir, "rust/test/shim.c", "MODULE_LICENSE(\"GPL\");\n#define MODULE_INFO(a,b)\n");
        }
        let index = support::index(&dir);
        for generate_modinfo in [false, true] {
            let report = manifest::check(&index, None, &CheckOptions { generate_modinfo, ..options(KernelCheck::Skip) }).unwrap();
            assert!(report.problems.is_empty(), "{:?}", report.problems);
        }
    }
}

#[test]
fn rust_modules_live_in_directories_named_after_their_objects() {
    let build = "[[object]]\nname = \"first\"\nsources = [\"first/main.rs\"]\nwhen = \"enable\"\n\n[[object]]\nname = \"second\"\nsources = [\"second/main.rs\"]\nwhen = \"enable\"\n";
    let dir = rust_fixture("rust-module-dirs", build);
    append(
        &dir,
        "rust/test/first/main.rs",
        "// lunar::module! { name: \"not_this\" }\n// #[path = \"../other.rs\"]\n#[path = \"../common/mod.rs\"]\nmod common;\nlunar::module! {\n    type: First,\n    name: \"first\",\n}\n",
    );
    append(
        &dir,
        "rust/test/common/mod.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    append(
        &dir,
        "rust/test/other.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    let layout = |report: &CheckReport| {
        report
            .problems
            .iter()
            .filter(|p| p.code == "E-LAYOUT")
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    // Comments are not code: the commented module name and path are ignored.
    assert!(
        layout(&check_dir(&dir)).is_empty(),
        "{:?}",
        layout(&check_dir(&dir))
    );
    let fails = |file: &str, from: &str, to: &str, needle: &str| {
        edit(&dir, file, from, to);
        assert_problem(&check_dir(&dir), "E-LAYOUT", Some("rust/test"), needle);
        edit(&dir, file, to, from);
    };
    let first = "rust/test/first/main.rs";
    // The shared FFI boundary is common/ffi/; the root ffi/ is no module's to share.
    append(
        &dir,
        "rust/test/common/ffi/abi.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    append(
        &dir,
        "rust/test/ffi/abi.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    edit(
        &dir,
        first,
        "mod common;\n",
        "mod common;\n#[path = \"../common/ffi/abi.rs\"]\nmod abi;\n",
    );
    assert!(
        layout(&check_dir(&dir)).is_empty(),
        "{:?}",
        layout(&check_dir(&dir))
    );
    fails(
        first,
        "#[path = \"../common/ffi/abi.rs\"]",
        "#[path = \"../ffi/abi.rs\"]",
        "a module's own FFI boundary is first/ffi/, not the root ffi/",
    );
    fails(
        first,
        "#[path = \"../common/ffi/abi.rs\"]",
        "#[path = \"../common/ffi/../../ffi/abi.rs\"]",
        "leaves the module directory first/",
    );
    fails(
        first,
        "name: \"first\"",
        "name: \"other\"",
        // The index has no Rust runtime, so the macro has no crate path.
        "E-LAYOUT error rust/test/first/main.rs module! names \"other\"",
    );
    fails(
        first,
        "mod common;",
        "mod shared;",
        "leaves the module directory first/",
    );
    fails(
        first,
        "#[path = \"../common/mod.rs\"]",
        "#[path = \"../other.rs\"]",
        "leaves the module directory first/",
    );
    fails(
        first,
        "#[path = \"../common/mod.rs\"]",
        "#[cfg_attr(all(), path = \"../other.rs\")]",
        "leaves the module directory first/",
    );
    fails(
        first,
        "#[path = \"../common/mod.rs\"]",
        "#[path = \"../common/../common/mod.rs\"]",
        "leaves the module directory first/",
    );
    // A module directory is named after its object.
    fails(
        "rust/test/build.toml",
        "sources = [\"second/main.rs\"]",
        "sources = [\"two/main.rs\"]",
        "the module directory of object second is second/, not two/",
    );
    // Nothing else may build or name the object file of a staged root.
    append(
        &dir,
        "rust/test/first/first_main.c",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    fails(
        "rust/test/build.toml",
        "sources = [\"first/main.rs\"]",
        "sources = [\"first/main.rs\", \"first/first_main.c\"]",
        "source first/first_main.c builds first/first_main.o, the object file of the Rust root first/main.rs",
    );
    fails(
        "rust/test/build.toml",
        "[[object]]\nname = \"first\"",
        "[flags]\nkbuild_extra = \"$(obj)/first/main.o: $(src)/first/common.h\"\n\n[[object]]\nname = \"first\"",
        "names first/main.o, the object file of the Rust root first/main.rs of object first; the build stages the root as first/first_main.rs",
    );
}

#[test]
fn rust_modinfo_and_cflags_are_rejected() {
    let base = "[[object]]\nname = \"x\"\nsources = [\"main.rs\", \"shim.c\"]\nwhen = \"enable\"\n";
    for value in ["full", "tags"] {
        let build = format!("{base}modinfo = \"{value}\"\n");
        let error = lunar_core::build::manifest::BuildSpec::parse(&build).unwrap_err();
        assert!(error.0.contains("expected `none`"), "{error:?}");
    }
    let dir = rust_fixture(
        "rust-modinfo-into",
        &format!("{base}modinfo_into = \"shim.c\"\n"),
    );
    assert_problem(
        &check_dir(&dir),
        "E-MODINFO",
        Some("rust/test"),
        "writes its own modinfo",
    );
    for (index, extra) in [
        "cflags = [\"-O2\"]",
        "local_include_dirs = [\".\"]",
        "[[object.part]]\nsources = [\"part.rs\"]\nwhen = \"optional\"\ncflags = [\"-O2\"]",
        "[[object.part]]\nsources = [\"part.rs\"]\nwhen = \"optional\"\nlocal_include_dirs = [\".\"]",
    ].iter().enumerate() {
        let dir = rust_fixture(&format!("rust-cflags-{index}"), &format!("{base}{extra}\n"));
        assert_problem(&check_dir(&dir), "E-RUST", Some("rust/test"), "CFLAGS_ does not apply to rustc");
    }
    // Object flags also reach a Rust source in a part.
    let dir = rust_fixture(
        "rust-inherited-cflags",
        "[[object]]\nname = \"x\"\nsources = [\"shim.c\"]\nwhen = \"enable\"\ncflags = [\"-O2\"]\n[[object.part]]\nsources = [\"part.rs\"]\nwhen = \"optional\"\n",
    );
    assert_problem(
        &check_dir(&dir),
        "E-RUST",
        Some("rust/test"),
        "Rust source part.rs",
    );
}

#[test]
fn removed_definition_keys_are_parse_errors() {
    let object = "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n";
    for (key, path, from, to) in [
        (
            "schema",
            "rust/test/manifest.toml",
            "name =",
            "schema = 2\nname =",
        ),
        (
            "exports",
            "rust/test/manifest.toml",
            "[preset]",
            "[abi]\nexports = [\"demo\"]\n[preset]",
        ),
        (
            "extern",
            "rust/test/build.toml",
            "[[object]]",
            "[rust]\nextern = [\"lunar\"]\n[[object]]",
        ),
    ] {
        let dir = rust_fixture(&format!("removed-{key}"), object);
        edit(&dir, path, from, to);
        assert_problem(
            &check_dir(&dir),
            "E-PARSE",
            Some("rust/test"),
            &format!("unknown field `{key}`"),
        );
    }
    let dir = rust_fixture(
        "rust-table-without-rust-object",
        &format!("[rust]\n{}", object.replace("main.rs", "x.c")),
    );
    assert_problem(
        &check_dir(&dir),
        "E-RUST",
        Some("rust/test"),
        "feature builds no Rust object",
    );
}

#[test]
fn build_branches_must_be_supported_parseable_and_distinguishable() {
    let base = "[[object]]\nname = \"x\"\nsources = [\"x.c\"]\nwhen = \"enable\"\n";
    for (index, (branches, needle)) in [
        ("[]", "branches must not be empty"),
        ("[\"*\"]", "must be androidNN-major.minor"),
        ("[\"android-6.12\"]", "must be androidNN-major.minor"),
        ("[\"android16-6\"]", "must be androidNN-major.minor"),
        ("[\"android16-6.12.1\"]", "must be androidNN-major.minor"),
        (
            "[\"android16-6.12\", \"android17-6.12\"]",
            "Kbuild cannot distinguish them",
        ),
        (
            "[\"android16-6.12\", \"android16-6.12\"]",
            "Kbuild cannot distinguish them",
        ),
    ]
    .iter()
    .enumerate()
    {
        for part in [false, true] {
            let extra = if part {
                "[[object.part]]\nsources = [\"y.c\"]\nwhen = \"optional\"\n"
            } else {
                ""
            };
            let dir = rust_fixture(
                &format!("build-branches-{index}-{part}"),
                &format!("{base}{extra}branches = {branches}\n"),
            );
            assert_problem(&check_dir(&dir), "E-BRANCH", Some("rust/test"), needle);
        }
    }
    let dir = rust_fixture(
        "branches-supported",
        &format!("{base}branches = [\"android17-6.18\"]\n"),
    );
    assert!(check_dir(&dir).problems.is_empty());
    edit(
        &dir,
        "rust/test/manifest.toml",
        "branches = [\"*\"]",
        "branches = [\"android16-6.12\"]",
    );
    assert_problem(
        &check_dir(&dir),
        "E-BRANCH",
        Some("rust/test"),
        "not in support.branches",
    );
}

#[test]
fn object_paths_are_only_allowed_for_single_files_in_builtin_mode() {
    for (index, name) in ["v6.18/helpers", "V6.18/helper-name"].iter().enumerate() {
        let dir = rust_fixture(
            &format!("path-valid-{index}"),
            &format!(
                "[[object]]\nname = \"{name}\"\nsources = [\"{name}.c\"]\nwhen = \"enable\"\n"
            ),
        );
        assert_problem(
            &check_dir(&dir),
            "E-MODE",
            Some("rust/test"),
            "must not contain '/'",
        );
        edit(
            &dir,
            "rust/test/manifest.toml",
            "[\"builtin\", \"module\"]",
            "[\"builtin\"]",
        );
        edit(
            &dir,
            "rust/test/manifest.toml",
            "enable = \"m\"",
            "enable = true",
        );
        assert!(
            check_dir(&dir).problems.is_empty(),
            "{:?}",
            check_dir(&dir).problems
        );
    }
    for (index, name) in [
        "/abs",
        "../escape",
        "v6.18/../helpers",
        "v6.18//helpers",
        "v6.18/./helpers",
        "v6.18/a b",
        "v6.18/x$",
        "v6.18/x..y",
    ]
    .iter()
    .enumerate()
    {
        let dir = rust_fixture(
            &format!("path-invalid-{index}"),
            &format!("[[object]]\nname = \"{name}\"\nsources = [\"x.c\"]\nwhen = \"enable\"\n"),
        );
        assert_problem(
            &check_dir(&dir),
            "E-PARSE",
            Some("rust/test"),
            "object name",
        );
    }
    let dir = rust_fixture(
        "path-composite",
        "[[object]]\nname = \"v6.18/helpers\"\nsources = [\"a.c\", \"b.c\"]\nwhen = \"enable\"\n",
    );
    assert_problem(
        &check_dir(&dir),
        "E-PARSE",
        Some("rust/test"),
        "single-file object's relative path",
    );
}

#[test]
fn symbol_prefix_requires_an_identifier_and_c_sources_without_parts() {
    let base = "[[object]]\nname = \"x\"\nsources = [\"a.c\", \"b.c\"]\nwhen = \"enable\"\n";
    for (index, prefix) in ["lunar_rust_helper_", "_Prefix9"].iter().enumerate() {
        let dir = rust_fixture(
            &format!("prefix-valid-{index}"),
            &format!("{base}symbol_prefix = \"{prefix}\"\n"),
        );
        assert!(check_dir(&dir).problems.is_empty());
    }
    for (index, prefix) in ["", "1prefix", "a.b", "a-b", "a b", "a$", "a\\nb"]
        .iter()
        .enumerate()
    {
        let dir = rust_fixture(
            &format!("prefix-invalid-{index}"),
            &format!("{base}symbol_prefix = \"{prefix}\"\n"),
        );
        assert_problem(
            &check_dir(&dir),
            "E-PREFIX",
            Some("rust/test"),
            "must match",
        );
    }
    for (index, extra) in [
        base.replace("a.c", "a.rs"),
        format!("{base}[[object.part]]\nsources = [\"p.c\"]\nwhen = \"optional\"\n"),
    ]
    .iter()
    .enumerate()
    {
        // Insert before any part table so the prefix belongs to the object.
        let build = extra.replacen(
            "when = \"enable\"\n",
            "when = \"enable\"\nsymbol_prefix = \"test_\"\n",
            1,
        );
        let dir = rust_fixture(&format!("prefix-kind-{index}"), &build);
        assert_problem(
            &check_dir(&dir),
            "E-PREFIX",
            Some("rust/test"),
            "requires a C object without parts",
        );
    }
}

fn errors(report: &CheckReport) -> Vec<String> {
    report.errors().map(Problem::to_string).collect()
}

/// Declares the module-swap plugin's fixture (plan and embed hooks) in the
/// vendor copy `dir` and binds feature `id` to it: only the embed plugin
/// that a feature names writes its `generated` files.
fn bind_to_embed_plugin(dir: &Path, id: &str) {
    copy_dir(
        &fixture("embed/module-swap"),
        &dir.join("plugins/module-swap"),
    );
    edit(
        dir,
        "vendor.toml",
        "plugins = [\"plugins/module-blocklist\"]",
        "plugins = [\"plugins/module-blocklist\", \"plugins/module-swap\"]",
    );
    let manifest = format!("{id}/manifest.toml");
    edit(
        dir,
        &manifest,
        "authors = [\"LunarKernel Developers\"]\n",
        "authors = [\"LunarKernel Developers\"]\nplugin = \"module-swap\"\n",
    );
}

fn edit(dir: &Path, file: &str, from: &str, to: &str) {
    let path = dir.join(file);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{file} does not contain {from:?}");
    fs::write(&path, text.replacen(from, to, 1)).unwrap();
}

fn append(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    let mut old = fs::read_to_string(&path).unwrap_or_default();
    old.push_str(text);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, old).unwrap();
}

/// Asserts that `report` has a problem with `code` for feature `id`
/// (`None`: of the repository) whose line contains `needle`.
fn assert_problem(report: &CheckReport, code: &str, id: Option<&str>, needle: &str) {
    let found = report
        .problems
        .iter()
        .any(|p| p.code == code && p.feature.as_deref() == id && p.to_string().contains(needle));
    assert!(
        found,
        "no {code} for {id:?} containing {needle:?}; problems:\n{}",
        report
            .problems
            .iter()
            .map(|p| format!("  [{}] {p}", p.feature.as_deref().unwrap_or("")))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// An original feature may list the implementations it consulted; that
/// alone raises no origin problem.
#[test]
fn original_reference_checks_clean() {
    let dir = copy("origin-reference-clean");
    edit(
        &dir,
        "core/info/manifest.toml",
        "kind = \"original\"",
        "kind = \"original\"\nreference = [\"Linux mainline: zswap writeback, mm/zswap.c\"]",
    );
    let report = check_dir(&dir);
    let info: Vec<String> = report
        .problems
        .iter()
        .filter(|p| p.feature.as_deref() == Some("core/info"))
        .map(Problem::to_string)
        .collect();
    assert!(info.is_empty(), "{info:?}");
}

const TIERED: &str = "drivers/block/zram/tiered";
const EXTM: &str = "drivers/block/zram/extm";
const HOST: &str = "kernel/sched/demo";
const OEM: &str = "oems/acme/kernel/sched/demo";

#[test]
fn the_fixture_trees_check_without_errors() {
    let report = check_dir(&fixture("vendor-v2"));
    assert_eq!(errors(&report), Vec::<String>::new());
    let index = support::index(&fixture("vendor-v2"));
    assert_eq!(
        index.features.keys().collect::<Vec<_>>(),
        [
            "core/blocklist",
            "core/hooks",
            "core/info",
            EXTM,
            TIERED,
            "fs/f2fs/demo_prio",
            HOST,
            "mm/thp_compact",
            OEM,
        ]
    );
    let warnings: Vec<String> = report
        .problems
        .iter()
        .filter(|p| p.level != Level::Error)
        .map(Problem::to_string)
        .collect();
    assert!(warnings.is_empty(), "{warnings:?}");

    let report = check_dir(&fixture("vendor-v2-stage4"));
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}

#[test]
fn options_keep_the_order_of_the_original_kconfig() {
    let index = support::index(&fixture("vendor-v2"));
    let report = manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap();
    let symbols = |id: &str| -> Vec<String> {
        report.parsed[id]
            .options
            .as_ref()
            .unwrap()
            .list
            .iter()
            .map(|o| o.symbol.clone())
            .collect()
    };
    // The order of the `config` entries of lunar_demo_zram_tiered/Kconfig
    // in the vendor repository.
    assert_eq!(
        symbols(TIERED),
        [
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_DEF_COMP",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_BACKEND_LZO",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_BACKEND_LZ4",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_LZ4_NEON",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_BACKEND_ZSTD",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_CODEC_A",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_CODEC_B",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_WRITEBACK",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_TRACK_ENTRY_ACTIME",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_MEMORY_TRACKING",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_MULTI_COMP",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_DEDUP",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_QPACE",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_MEMCG",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_MEMCG_WRITEBACK",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_MEMCG_DEBUG",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_RECLAIM_WORKER",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_CACHE_LIMIT",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_ZSMALLOC_STAT",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_ZSMALLOC_CHAIN_SIZE",
            "LUNAR_DRIVERS_BLOCK_ZRAM_TIERED_ZSMALLOC_NO_ZONE_NORMAL",
        ]
    );
    // lunar_xiaomi_zram_extm/Kconfig: the choice (with its members in this
    // order) and its string symbol come right after LUNAR_DRIVERS_BLOCK_ZRAM_EXTM.
    assert_eq!(
        symbols(EXTM),
        [
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_ENTROPY",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_ENTROPY_THRESHOLD",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_WRITEBACK",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_MEMORY_TRACKING",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_MULTI_COMP",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_STATS",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_MEMORY_FREEZE",
        ]
    );
    let extm = report.parsed[EXTM].options.as_ref().unwrap();
    let members: Vec<&str> = extm
        .get("default_comp")
        .unwrap()
        .values
        .iter()
        .map(|v| v.symbol.as_str())
        .collect();
    assert_eq!(
        members,
        [
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_LZO",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_LZORLE",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_LZ4",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_LZ4HC",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_DEFLATE",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_842",
            "LUNAR_DRIVERS_BLOCK_ZRAM_EXTM_DEFAULT_COMP_ZSTD",
        ]
    );
    let preset: Vec<&str> = report.parsed[EXTM]
        .manifest
        .as_ref()
        .unwrap()
        .preset_in_order()
        .into_iter()
        .map(|(key, _)| key.as_str())
        .collect();
    assert_eq!(
        preset,
        [
            "enable",
            "default_comp",
            "writeback",
            "memory_tracking",
            "stats",
            "entropy",
            "multi_comp",
            "memory_freeze",
            "ZSMALLOC",
            "ZRAM"
        ]
    );
}

#[test]
fn a_commit_and_a_working_tree_check_the_same() {
    let dir = copy("commit");
    // One problem that needs a source's contents.
    edit(
        &dir,
        "core/info/manifest.toml",
        "[origin]",
        "[license]\nspdx = \"GPL-2.0-only\"\n\n[origin]",
    );
    edit(
        &dir,
        "core/info/lunar_info.c",
        "GPL-2.0",
        "GPL-2.0-or-later",
    );
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(&dir)
            .env("TMPDIR", env!("CARGO_TARGET_TMPDIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "fixture"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let from_commit =
        VendorIndex::from_commit(Path::new(env!("CARGO_TARGET_TMPDIR")), &dir, &commit).unwrap();
    let from_dir = VendorIndex::from_dir(&dir).unwrap();
    let opts = options(KernelCheck::Skip);
    let a = manifest::check(&from_commit, None, &opts).unwrap();
    let b = manifest::check(&from_dir, None, &opts).unwrap();
    assert_eq!(a.problems, b.problems);
    assert_problem(
        &a,
        "E-LIC",
        Some("core/info"),
        "core/info/lunar_info.c:1 SPDX header",
    );
}

/// One negative case per check code: a mutation of the fixture and the
/// problem it must produce.
struct Case {
    name: &'static str,
    mutate: fn(&Path),
    code: &'static str,
    id: Option<&'static str>,
    needle: &'static str,
}

fn run_cases(cases: &[Case]) {
    for case in cases {
        let dir = copy(case.name);
        (case.mutate)(&dir);
        let report = check_dir(&dir);
        assert_problem(&report, case.code, case.id, case.needle);
    }
}

/// A feature without objects at `misc/patch_only`: one patch for
/// android16-6.12 and nothing else to build.
fn patch_only(dir: &Path) {
    append(
        dir,
        "misc/patch_only/manifest.toml",
        "name = \"Patch only\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[preset]\nenable = true\n",
    );
    append(
        dir,
        "misc/patch_only/README.md",
        "# Patch only\n\nPatch the kernel.\n",
    );
    append(dir, "misc/patch_only/config.toml", "[enable]\n");
    append(
        dir,
        "misc/patch_only/patches/android16-6.12/0001-fixture.patch",
        "fixture\n",
    );
}

#[test]
fn derived_directory_keys_have_failing_cases() {
    run_cases(&[
        Case {
            name: "derived-patch-outside-a-branch-directory",
            mutate: |d| append(d, "mm/thp_compact/patches/0002-flat.patch", "fixture\n"),
            code: "E-LAYOUT",
            id: Some("mm/thp_compact"),
            needle: "patches/ holds one directory per KMI branch",
        },
        Case {
            name: "derived-patches-written-alike",
            mutate: |d| {
                append(
                    d,
                    "mm/thp_compact/manifest.toml",
                    "\n[integrate.patches]\n\"android16-6.12\" = [\"patches/android16-6.12/0001-mm-add-the-demo-compaction.patch\"]\n",
                )
            },
            code: "W-REDUNDANT",
            id: Some("mm/thp_compact"),
            needle: "`integrate.patches` is the value derived from",
        },
        Case {
            name: "derived-patches-written-otherwise",
            mutate: |d| {
                append(
                    d,
                    "mm/thp_compact/manifest.toml",
                    "\n[integrate.patches]\n\"android16-6.12\" = []\n",
                )
            },
            code: "E-DERIVED",
            id: Some("mm/thp_compact"),
            needle: "`integrate.patches` is",
        },
        Case {
            name: "derived-objects-need-branches",
            mutate: |d| {
                edit(
                    d,
                    "mm/thp_compact/manifest.toml",
                    "branches = [\"android16-6.12\"]\n",
                    "",
                )
            },
            code: "E-BRANCH",
            id: Some("mm/thp_compact"),
            needle: "a feature with objects writes the branches it supports",
        },
        Case {
            name: "derived-objects-need-modes",
            mutate: |d| {
                edit(
                    d,
                    "mm/thp_compact/manifest.toml",
                    "modes = [\"builtin\"]\n",
                    "",
                )
            },
            code: "E-MODE",
            id: Some("mm/thp_compact"),
            needle: "support.modes is missing",
        },
        Case {
            name: "derived-empty-modes-inline",
            mutate: |d| {
                let file = "mm/thp_compact/manifest.toml";
                edit(
                    d,
                    file,
                    "[support]\nbranches = [\"android16-6.12\"]\nmodes = [\"builtin\"]\n",
                    "",
                );
                edit(
                    d,
                    file,
                    "[origin]\n",
                    "support = { branches = [\"android16-6.12\"], modes = [] }\n\n[origin]\n",
                );
            },
            code: "E-MODE",
            id: Some("mm/thp_compact"),
            needle: "support.modes must not be empty",
        },
        Case {
            name: "derived-patch-only-branches-alike",
            mutate: |d| {
                patch_only(d);
                append(
                    d,
                    "misc/patch_only/manifest.toml",
                    "[support]\nbranches = [\"android16-6.12\"]\n",
                );
            },
            code: "W-REDUNDANT",
            id: Some("misc/patch_only"),
            needle: "`support.branches` is the value derived from directories of patches/",
        },
        Case {
            name: "derived-patch-only-branches-otherwise",
            mutate: |d| {
                patch_only(d);
                append(
                    d,
                    "misc/patch_only/manifest.toml",
                    "[support]\nbranches = [\"*\"]\n",
                );
            },
            code: "E-DERIVED",
            id: Some("misc/patch_only"),
            needle: "`support.branches` is",
        },
        Case {
            name: "derived-patch-only-modes-otherwise",
            mutate: |d| {
                patch_only(d);
                append(
                    d,
                    "misc/patch_only/manifest.toml",
                    "[support]\nmodes = [\"builtin\", \"module\"]\n",
                );
            },
            code: "E-DERIVED",
            id: Some("misc/patch_only"),
            needle: "`support.modes` is",
        },
        Case {
            name: "derived-patch-only-without-patches",
            mutate: |d| {
                patch_only(d);
                fs::remove_dir_all(d.join("misc/patch_only/patches")).unwrap();
            },
            code: "E-BRANCH",
            id: Some("misc/patch_only"),
            needle: "leaves it out only when it has patches/<branch>/ directories",
        },
        Case {
            name: "derived-header-written-alike",
            mutate: |d| {
                append(
                    d,
                    "core/info/include/info_api.h",
                    "/* SPDX-License-Identifier: GPL-2.0-only */\n",
                );
                append(
                    d,
                    "core/info/manifest.toml",
                    "\n[integrate.headers]\n\"include/lunar/info_api.h\" = \"include/info_api.h\"\n",
                );
            },
            code: "W-REDUNDANT",
            id: Some("core/info"),
            needle: "`integrate.headers.include/lunar/info_api.h` is the value derived from",
        },
        Case {
            name: "derived-origin-vendor-alike",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"\n",
                    "kind = \"backport\"\nvendor = \"mainline\"\nbasis = [\"v6.12 fixture\"]\n",
                )
            },
            code: "W-REDUNDANT",
            id: Some("core/info"),
            needle: "`origin.vendor` is the value derived from",
        },
        Case {
            name: "derived-origin-spec-gone",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"\n",
                    "kind = \"original\"\nspec = \"notes.md\"\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/info"),
            needle: "spec",
        },
        Case {
            name: "derived-tristate-preset-y",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "enable = true",
                    "enable = \"y\"",
                )
            },
            code: "E-TYPE",
            id: Some("core/info"),
            needle: "true, false or \"m\"",
        },
    ]);
}

#[test]
fn source_and_readme_keys_have_failing_cases() {
    run_cases(&[
        Case {
            name: "default-written-alike",
            mutate: |dir| source_param(dir, "default = 1, description = \"Set a flag.\"", ""),
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "`params.flag.default` is the value derived from source initializer",
        },
        Case {
            name: "default-written-otherwise",
            mutate: |dir| source_param(dir, "default = false, description = \"Set a flag.\"", ""),
            code: "E-DERIVED",
            id: Some("core/hooks"),
            needle: "`params.flag.default` is false, but source initializer gives true",
        },
        Case {
            name: "description-written-alike",
            mutate: |dir| {
                source_param(
                    dir,
                    "description = \"Set a flag.\"",
                    r#"MODULE_PARM_DESC(flag, "Set " "a flag.");"#,
                )
            },
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "`params.flag.description` is the value derived from source parameter description",
        },
        Case {
            name: "description-written-otherwise",
            mutate: |dir| {
                source_param(
                    dir,
                    "description = \"Change a flag.\"",
                    r#"MODULE_PARM_DESC(flag, "Set a flag.");"#,
                )
            },
            code: "E-DERIVED",
            id: Some("core/hooks"),
            needle: "`params.flag.description` is \"Change a flag.\", but source parameter description gives \"Set a flag.\"",
        },
        Case {
            name: "enable-help-written-alike",
            mutate: |dir| {
                written_help(
                    dir,
                    r#"description = "Prose with a link.\n\nIf unsure, say N.""#,
                )
            },
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "`enable.description` is the value derived from first paragraph of README.md",
        },
        Case {
            name: "enable-help-written-otherwise",
            mutate: |dir| written_help(dir, r#"description = "Different help.""#),
            code: "E-DERIVED",
            id: Some("core/hooks"),
            needle: "`enable.description` is Different help., but first paragraph of README.md gives Prose with a link.",
        },
        Case {
            name: "sub-option-depends-only-on-enable",
            mutate: |dir| sub_option(dir, "depends = { all = [\"enable\"] }\n"),
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "config.toml:8 `probe.depends` is the value derived from every sub-option depends on enable",
        },
        Case {
            name: "sub-option-depends-on-enable-and-other-symbols",
            mutate: |dir| {
                sub_option(
                    dir,
                    "depends = { all = [\n  \"SYSFS\",\n  \"enable\",\n] }\n",
                )
            },
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "config.toml:10 `probe.depends.all: enable` is the value derived from every sub-option depends on enable",
        },
        Case {
            name: "removed-manifest-description",
            mutate: |dir| {
                edit(
                    dir,
                    "core/hooks/manifest.toml",
                    "[origin]",
                    "description = \"Old format.\"\n[origin]",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "Write it as the first paragraph of README.md.",
        },
    ]);
}

fn source_param(dir: &Path, entry: &str, description: &str) {
    hooks_sections(dir, &format!("[params]\nflag = {{ {entry} }}\n"));
    append(
        dir,
        "core/hooks/lunar_hooks.c",
        &format!(
            "\nstatic bool boot_flag = 1;\nmodule_param_named(flag, boot_flag, bool, 0644);\n{description}\n"
        ),
    );
}

fn written_help(dir: &Path, description: &str) {
    fs::write(
        dir.join("core/hooks/README.md"),
        "# Hooks\n\nProse with [a link](./other.md).\n",
    )
    .unwrap();
    edit(
        dir,
        "core/hooks/config.toml",
        "[enable]\n",
        &format!("[enable]\n{description}\n"),
    );
}

fn sub_option(dir: &Path, depends: &str) {
    append(
        dir,
        "core/hooks/config.toml",
        &format!("\n[probe]\ntype = \"bool\"\n{depends}"),
    );
}

#[test]
fn source_and_readme_derivation_match_on_disk_and_in_the_index() {
    let dir = copy("source-and-readme-parity");
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "static bool boot_flag = 1;\nmodule_param_named(flag, boot_flag, bool, 0644);\n",
    );
    append(
        &dir,
        "core/hooks/params.inc",
        r#"MODULE_PARM_DESC(flag, "Set " "a flag.");"#,
    );
    fs::write(
        dir.join("core/hooks/README.md"),
        b"# Hooks\n\nEnable [hooks](./other.md) \xff.\n",
    )
    .unwrap();
    sub_option(&dir, "depends = { all = [\"SYSFS\"] }\n");
    let report = check_dir(&dir);
    let indexed = &report.parsed["core/hooks"];
    let disk = manifest::read_dir(
        &dir.join("core/hooks"),
        "core/hooks",
        manifest::Vendors::OnDisk { runtime: None },
        &facts_of(&dir, "core/hooks"),
    )
    .unwrap();
    assert_eq!(indexed.derived, disk.parsed.derived);
    for (key, rule) in [
        ("params.flag", "core/hooks/lunar_hooks.c:4"),
        ("params.flag.default", "source initializer"),
        ("params.flag.description", "source parameter description"),
        ("enable.description", "first paragraph of README.md"),
    ] {
        assert!(
            indexed
                .derived
                .iter()
                .any(|field| field.key == key && field.from.to_string() == rule)
        );
    }
    let manifest = indexed.manifest.clone().unwrap();
    let flag = manifest.params["flag"].get_ref();
    assert_eq!(flag.kind, Some(manifest::manifest::ParamType::Bool));
    assert_eq!(flag.perm, Some(0o644));
    assert_eq!(flag.object.as_deref(), Some("lunar_hooks"));
    assert_eq!(flag.default, Some(toml::Value::Boolean(true)));
    assert_eq!(flag.description.as_deref(), Some("Set a flag."));
    assert!(!flag.required);
    let options = indexed.options.clone().unwrap();
    let enable = options.get("enable").unwrap().symbol.clone();
    assert_eq!(
        options.get("enable").unwrap().spec.description.as_deref(),
        Some("Enable hooks �.\n\nIf unsure, say N.")
    );
    let rendered = manifest::V2Feature {
        id: "core/hooks".into(),
        manifest,
        options,
        build: indexed.build.clone().unwrap(),
        vendor: "lunar".to_string(),
        generate_modinfo: false,
        contributors: Vec::new(),
        facts: Default::default(),
    }
    .kconfig()
    .unwrap();
    assert!(
        rendered.contains(&format!("\tdepends on {enable}\n\tdepends on SYSFS\n")),
        "{rendered}"
    );
}

#[test]
fn required_parameters_and_disagreeing_initializers_get_no_default() {
    let dir = copy("default-fallbacks");
    source_param(&dir, "required = true, description = 'A flag.'", "");
    let report = check_dir(&dir);
    let flag = report.parsed["core/hooks"]
        .manifest
        .as_ref()
        .unwrap()
        .params["flag"]
        .get_ref();
    assert_eq!(flag.default, None);

    edit(
        &dir,
        "core/hooks/manifest.toml",
        "required = true, description = 'A flag.'",
        "default = false, description = 'A flag.'",
    );
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "\nstatic bool other_flag = false;\nmodule_param_named(flag, other_flag, bool, 0644);\n",
    );
    let report = check_dir(&dir);
    let parsed = &report.parsed["core/hooks"];
    let flag = parsed.manifest.as_ref().unwrap().params["flag"].get_ref();
    assert_eq!(flag.default, Some(toml::Value::Boolean(false)));
    assert!(
        !parsed
            .derived
            .iter()
            .any(|field| field.key == "params.flag.default")
    );
    assert!(
        !report
            .problems
            .iter()
            .any(|p| p.message.contains("`params.flag.default`"))
    );
}

#[test]
fn removing_the_old_description_preserves_independent_findings() {
    let dir = copy("old-description-source-check");
    source_param(&dir, "default = 1, description = 'A flag.'", "");
    edit(
        &dir,
        "core/hooks/manifest.toml",
        "[origin]",
        "description = \"\"\"Old feature summary.\nIt spans two lines.\"\"\"\n[origin]",
    );
    let report = check_dir(&dir);
    let id = Some("core/hooks");
    assert_problem(
        &report,
        "E-PARSE",
        id,
        "Write it as the first paragraph of README.md.",
    );
    assert_problem(
        &report,
        "W-REDUNDANT",
        id,
        "`params.flag.default` is the value derived from source initializer",
    );
    let text = fs::read_to_string(dir.join("core/hooks/manifest.toml")).unwrap();
    assert!(manifest::Manifest::parse(&text).is_err());
}

#[test]
fn each_check_code_has_a_failing_case() {
    run_cases(&[
        Case {
            name: "doc-missing",
            mutate: |dir| fs::remove_file(dir.join("core/hooks/README.md")).unwrap(),
            code: "E-DOC",
            id: Some("core/hooks"),
            needle: "write the feature description as the first paragraph after the title in README.md",
        },
        Case {
            name: "doc-no-paragraph",
            mutate: |dir| {
                fs::write(dir.join("core/hooks/README.md"), "# Hooks\n\n- A list.\n").unwrap()
            },
            code: "E-DOC",
            id: Some("core/hooks"),
            needle: "write the feature description as the first paragraph after the title in README.md",
        },
        Case {
            name: "parse-unknown-field",
            mutate: |d| {
                edit(
                    d,
                    "core/info/config.toml",
                    "[enable]\n",
                    "[enable]\nprompt = \"x\"\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/info"),
            needle: "core/info/config.toml:",
        },
        Case {
            name: "layout-handwritten-kconfig",
            mutate: |d| append(d, "core/info/Kconfig", "config LUNAR_CORE_INFO\n"),
            code: "E-LAYOUT",
            id: Some("core/info"),
            needle: "core/info/Kconfig a v2 feature has no hand-written Kconfig",
        },
        Case {
            name: "layout-missing-config",
            mutate: |d| fs::remove_file(d.join("core/hooks/config.toml")).unwrap(),
            code: "E-LAYOUT",
            id: Some("core/hooks"),
            needle: "config.toml is missing",
        },
        Case {
            name: "sym-dup",
            // The option default_comp_zstd derives the symbol of the value
            // zstd of default_comp.
            mutate: |d| {
                append(
                    d,
                    "drivers/block/zram/extm/config.toml",
                    "\n[default_comp_zstd]\ntype = \"bool\"\n",
                )
            },
            code: "E-SYM-DUP",
            id: Some(EXTM),
            needle: "is also defined by drivers/block/zram/extm (default_comp)",
        },
        Case {
            name: "ref-unknown-key",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/config.toml",
                    "\"default_comp=zstd\"",
                    "\"default_comp=zstdx\"",
                )
            },
            code: "E-REF",
            id: Some(EXTM),
            needle: "\"zstdx\" is not a value of enum option default_comp",
        },
        Case {
            name: "ref-preset",
            mutate: |d| append(d, "core/hooks/manifest.toml", "nope = true\n"),
            code: "E-REF",
            id: Some("core/hooks"),
            needle: "[preset] nope is not a key of config.toml",
        },
        Case {
            name: "ref-when",
            mutate: |d| {
                edit(
                    d,
                    "core/info/build.toml",
                    "when = \"enable\"",
                    "when = \"enabled\"",
                )
            },
            code: "E-REF",
            id: Some("core/info"),
            needle: "core/info/build.toml:2 object lunar_info: when = \"enabled\"",
        },
        Case {
            name: "type-preset",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "enable = true",
                    "enable = \"y\"",
                )
            },
            code: "E-TYPE",
            id: Some("core/info"),
            needle: "[preset] enable: \"y\" does not fit tristate option enable",
        },
        Case {
            name: "type-range",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/tiered/config.toml",
                    "default = 8\n",
                    "default = 32\n",
                )
            },
            code: "E-TYPE",
            id: Some(TIERED),
            needle: "zsmalloc_chain_size: default 32 is outside the range",
        },
        Case {
            name: "type-default-list",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/tiered/config.toml",
                    "    value = \"lzo-rle\",\n  },",
                    "    value = \"lzo-rle\",\n  },\n  { value = \"lz4\" },",
                )
            },
            code: "E-TYPE",
            id: Some(TIERED),
            needle: "only the last item of a default list may omit if",
        },
        Case {
            name: "enum-suffix",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/config.toml",
                    "  lz4hc = {",
                    "  \"lz-4\" = {},\n  lz4hc = {",
                )
            },
            code: "E-ENUM",
            id: Some(EXTM),
            needle: "both get the symbol suffix _LZ4",
        },
        Case {
            name: "enum-default",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/config.toml",
                    "default = \"lz4\"",
                    "default = \"lz5\"",
                )
            },
            code: "E-ENUM",
            id: Some(EXTM),
            needle: "default \"lz5\" is not one of its values",
        },
        Case {
            // The branch name also appears in an earlier string: the problem
            // is still reported at the support.branches key.
            name: "branch",
            mutate: |d| {
                edit(
                    d,
                    "mm/thp_compact/manifest.toml",
                    "name = \"Demo THP compaction\"",
                    "name = \"Demo THP compaction (not android15-6.6)\"",
                );
                append(
                    d,
                    "mm/thp_compact/patches/android15-6.6/extra.patch",
                    "fixture",
                )
            },
            code: "E-BRANCH",
            id: Some("mm/thp_compact"),
            needle: ":11 patches/android15-6.6/ is a branch that support.branches does not list",
        },
        Case {
            name: "src-missing",
            mutate: |d| {
                fs::remove_file(d.join("drivers/block/zram/tiered/acme/reclaim_worker.c")).unwrap()
            },
            code: "E-SRC",
            id: Some(TIERED),
            needle: "source acme/reclaim_worker.c of object zram does not exist",
        },
        Case {
            name: "src-twice",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/tiered/build.toml",
                    "\"page_reuse.c\",",
                    "\"page_reuse.c\", \"zcomp.c\",",
                )
            },
            code: "E-SRC",
            id: Some(TIERED),
            needle: "source zcomp.c is used by object zram and again by object zram",
        },
        Case {
            name: "src-self-composite",
            mutate: |d| {
                append(
                    d,
                    "core/info/lunar_info_extra.c",
                    "// SPDX-License-Identifier: GPL-2.0\n",
                );
                edit(
                    d,
                    "core/info/build.toml",
                    "\"lunar_info.c\",",
                    "\"lunar_info.c\", \"lunar_info_extra.c\",",
                );
            },
            code: "E-SRC",
            id: Some("core/info"),
            needle: "composite object lunar_info must not contain lunar_info.c",
        },
        Case {
            name: "src-subdir",
            mutate: |d| {
                fs::remove_file(d.join("drivers/block/zram/tiered/backend/codec_b/Makefile"))
                    .unwrap()
            },
            code: "E-SRC",
            id: Some(TIERED),
            needle: "subdir backend/codec_b has no Makefile or Kbuild",
        },
        Case {
            name: "derived-enable-type",
            mutate: |d| {
                edit(
                    d,
                    "core/info/config.toml",
                    "[enable]\n",
                    "[enable]\ntype = \"bool\"\n",
                )
            },
            code: "E-DERIVED",
            id: Some("core/info"),
            needle: "`enable.type` is bool, but support.modes of manifest.toml gives tristate",
        },
        Case {
            name: "lic-spdx",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/manifest.toml",
                    "[origin]",
                    "[license]\nspdx = \"MIT\"\n\n[origin]",
                )
            },
            code: "E-LIC",
            id: Some("core/hooks"),
            needle: "SPDX header \"GPL-2.0\" does not match the manifest's \"MIT\"",
        },
        Case {
            name: "lic-header",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/tiered/backend/codec_b/codec_b_private.c",
                    "GPL-2.0",
                    "MIT",
                )
            },
            code: "E-LIC",
            id: Some(TIERED),
            needle: "codec_b_private.c:1 SPDX header \"MIT\" does not match the manifest's \"GPL-2.0-only\"",
        },
        Case {
            name: "lic-files",
            mutate: |d| fs::remove_file(d.join("drivers/block/zram/extm/zcomp.h")).unwrap(),
            code: "E-LIC",
            id: Some(EXTM),
            needle: "license.files entry zcomp.h does not exist",
        },
        Case {
            name: "origin",
            mutate: |d| edit(d, "mm/thp_compact/manifest.toml", "vendor = \"acme\"\n", ""),
            code: "E-ORIGIN",
            id: Some("mm/thp_compact"),
            needle: "origin.vendor is required",
        },
        Case {
            name: "origin-decisions",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"",
                    "kind = \"original\"\ndecisions = [\"X-1\"]",
                )
            },
            code: "E-PARSE",
            id: Some("core/info"),
            needle: "unknown field `decisions`",
        },
        Case {
            name: "origin-reference-kind",
            mutate: |d| {
                edit(
                    d,
                    "mm/thp_compact/manifest.toml",
                    "vendor = \"acme\"\n",
                    "vendor = \"acme\"\nreference = [\"an example port\"]\n",
                )
            },
            code: "E-ORIGIN",
            id: Some("mm/thp_compact"),
            needle: "origin.reference is only for kind = \"original\"",
        },
        Case {
            name: "origin-original-basis",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"",
                    "kind = \"original\"\nbasis = [\"an example port\"]",
                )
            },
            code: "E-ORIGIN",
            id: Some("core/info"),
            needle: "origin.basis is not for kind = \"original\"",
        },
        Case {
            name: "origin-original-vendor",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"",
                    "kind = \"original\"\nvendor = \"acme\"",
                )
            },
            code: "E-ORIGIN",
            id: Some("core/info"),
            needle: "origin.vendor is not for kind = \"original\"",
        },
        Case {
            name: "origin-reference-blank",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"",
                    "kind = \"original\"\nreference = [\" \"]",
                )
            },
            code: "E-ORIGIN",
            id: Some("core/info"),
            needle: "each origin.reference entry names one implementation on one line",
        },
        Case {
            name: "origin-reference-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/info/manifest.toml",
                    "kind = \"original\"",
                    "kind = \"original\"\nreference = [\"an example\\nport\"]",
                )
            },
            code: "E-ORIGIN",
            id: Some("core/info"),
            needle: "each origin.reference entry names one implementation on one line",
        },
        Case {
            name: "rel",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/manifest.toml",
                    "conflicts = [\"drivers/block/zram/tiered\"]",
                    "conflicts = [\"drivers/block/zram/tierde\"]",
                )
            },
            code: "E-REL",
            id: Some(EXTM),
            needle: "relations.conflicts entry drivers/block/zram/tierde is not a feature",
        },
        Case {
            name: "kmi-format",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/manifest.toml",
                    "mem_cgroup.android_oem_data1[0]",
                    "mem_cgroup.android_oem_data1",
                )
            },
            code: "E-KMI",
            id: Some(EXTM),
            needle: "must look like <struct>.<field>[<index>]",
        },
        Case {
            name: "w-src",
            mutate: |d| {
                append(
                    d,
                    "mm/thp_compact/unused.c",
                    "// SPDX-License-Identifier: GPL-2.0\n",
                )
            },
            code: "W-SRC",
            id: Some("mm/thp_compact"),
            needle: "mm/thp_compact/unused.c unused.c is not a source of any object",
        },
        Case {
            name: "w-desc",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/config.toml",
                    "description = \"The compression algorithm of a new zram device.\"\n",
                    "",
                )
            },
            code: "W-DESC",
            id: Some(EXTM),
            needle: "default_comp has a title but no description",
        },
        Case {
            name: "w-expr",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/config.toml",
                    "all = [\"ANDROID_VENDOR_HOOKS\"],",
                    "all = [\"ANDROID_VENDOR_HOOKS\"],\n  expr = \"(A || B) && !C\",",
                )
            },
            code: "W-EXPR",
            id: Some("core/hooks"),
            needle: "W-EXPR error core/hooks/config.toml:1 enable.depends.expr is a raw Kconfig expression",
        },
        Case {
            name: "parse-empty-expr",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/config.toml",
                    "all = [\"ANDROID_VENDOR_HOOKS\"],",
                    "all = [\"ANDROID_VENDOR_HOOKS\"],\n  expr = \"  \",",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "enable.depends.expr is empty",
        },
        Case {
            name: "parse-empty-default-if-expr",
            mutate: |d| {
                edit(
                    d,
                    "core/blocklist/config.toml",
                    "default = \"\"\n",
                    "default = [{ value = \"a\", if = { expr = \"\" } }, { value = \"\" }]\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/blocklist"),
            needle: "names.default.if.expr is empty",
        },
        Case {
            name: "parse-title-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/config.toml",
                    "[enable]\n",
                    "[enable]\ntitle = \"LunarKernel\\nvendor hooks\"\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "enable: title must be one line",
        },
        Case {
            name: "parse-value-title-newline",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/extm/config.toml",
                    "  lzo = {\n",
                    "  lzo = {\n    title = \"LZO\\r\",\n",
                )
            },
            code: "E-PARSE",
            id: Some(EXTM),
            needle: "title of value \"lzo\" must be one line",
        },
        Case {
            name: "parse-string-default-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/blocklist/config.toml",
                    "default = \"\"\n",
                    "default = \"a\\nb\"\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/blocklist"),
            needle: "names: a string default must be one line",
        },
        Case {
            name: "parse-preset-string-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/blocklist/manifest.toml",
                    "enable = true\n",
                    "enable = true\nnames = \"a\\nb\"\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/blocklist"),
            needle: "[preset] names: the value must be one line",
        },
        Case {
            name: "parse-preset-symbol-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/manifest.toml",
                    "enable = true\n",
                    "enable = true\nANDROID_VENDOR_HOOKS = \"y\\n\"\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "[preset] ANDROID_VENDOR_HOOKS: the value must be one line",
        },
        Case {
            name: "parse-expr-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/config.toml",
                    "all = [\"ANDROID_VENDOR_HOOKS\"],",
                    "all = [\"ANDROID_VENDOR_HOOKS\"],\n  expr = \"MODULES &&\\nBLOCK\",",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "expr must be one line",
        },
        Case {
            name: "parse-subsystem-title-newline",
            mutate: |d| {
                edit(
                    d,
                    "core/subsystem.toml",
                    "title = \"Core infrastructure\"",
                    "title = \"Core\\ninfrastructure\"",
                )
            },
            code: "E-PARSE",
            id: None,
            needle: "core/subsystem.toml title must be one line",
        },
        Case {
            name: "parse-name-carriage-return",
            mutate: |d| {
                edit(
                    d,
                    "core/hooks/manifest.toml",
                    "name = \"LunarKernel vendor hooks\"",
                    "name = \"LunarKernel\\rvendor hooks\"",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "name must be 1 to 80 characters",
        },
        Case {
            name: "w-abi",
            mutate: |d| {
                append(
                    d,
                    "core/hooks/lunar_hooks.c",
                    "proc_create(variable, 0, NULL, NULL);\n",
                )
            },
            code: "W-ABI",
            id: Some("core/hooks"),
            needle: "core/hooks/lunar_hooks.c:3 the sources use proc_create but abi/surface.txt or [abi] proc is empty",
        },
        Case {
            name: "w-rvh-feature",
            mutate: |d| {
                append(
                    d,
                    "drivers/block/zram/tiered/acme/reclaim_worker.c",
                    "\tregister_trace_android_rvh_swap_read_folio_bdev_sync(reclaim_worker_read, NULL);\n",
                )
            },
            code: "W-RVH",
            id: Some(TIERED),
            needle: "android_rvh_swap_read_folio_bdev_sync is registered 2 times in this feature",
        },
        Case {
            name: "w-rvh-repo",
            mutate: |d| {
                for file in ["core/hooks/lunar_hooks.c", "core/info/lunar_info.c"] {
                    append(
                        d,
                        file,
                        "\tregister_trace_android_rvh_swap_read_folio_bdev_sync(f, NULL);\n",
                    );
                }
            },
            code: "W-RVH",
            id: Some("core/info"),
            needle: "registered by 3 features of the repository (core/hooks, core/info, drivers/block/zram/tiered)",
        },
        Case {
            name: "w-spdx",
            mutate: |d| {
                fs::write(d.join("core/info/lunar_info.c"), "/* no license line */\n").unwrap()
            },
            code: "W-SPDX",
            id: Some("core/info"),
            needle: "core/info/lunar_info.c no SPDX-License-Identifier",
        },
        Case {
            name: "subsystem",
            mutate: |d| append(d, "mm/subsystem.toml", "menu = true\n"),
            code: "E-PARSE",
            id: None,
            needle: "mm/subsystem.toml",
        },
    ]);
}

const INFO_C: &str = "core/info/lunar_info.c";
const INFO_M: &str = "core/info/manifest.toml";
const PROVIDER: &str = "#define PROVIDER \"panel_event_notifier\"\nstatic LUNAR_LATE_SYMBOL_LEGACY(slot, panel_event_notifier_register,\n\t\t\t\tPROVIDER);\n";

#[test]
fn legacy_export_listings_match_the_declarations() {
    // Declared and listed: no problem.
    let dir = copy("legacy-ok");
    append(&dir, INFO_C, PROVIDER);
    edit(
        &dir,
        INFO_M,
        "[abi]\n",
        "[abi]\nlegacy_symbol_get = [\"panel_event_notifier:panel_event_notifier_register\"]\nkcfi_typeid = { lunar_info_event = \"0x40116f97\" }\n",
    );
    let report = check_dir(&dir);
    assert_eq!(errors(&report), Vec::<String>::new());

    run_cases(&[
        Case {
            name: "legacy-undeclared",
            mutate: |d| append(d, INFO_C, PROVIDER),
            code: "E-LEGACY-GET",
            id: Some("core/info"),
            needle: "core/info/lunar_info.c:6 lists panel_event_notifier:panel_event_notifier_register for the legacy lookup, but [abi] legacy_symbol_get",
        },
        Case {
            name: "legacy-unlisted",
            mutate: |d| {
                edit(
                    d,
                    INFO_M,
                    "[abi]\n",
                    "[abi]\nlegacy_symbol_get = [\"m:sym\", \"m:sym\"]\n",
                );
                append(d, INFO_C, "LUNAR_SYMBOL_GET_ALLOW(sym, \"m\");\n");
            },
            code: "E-LEGACY-GET",
            id: Some("core/info"),
            needle: "declares m:sym 2 time(s), but the sources list it 1 time(s)",
        },
        Case {
            name: "legacy-malformed-entry",
            mutate: |d| {
                edit(
                    d,
                    INFO_M,
                    "[abi]\n",
                    "[abi]\nlegacy_symbol_get = [\"no_module\"]\n",
                )
            },
            code: "E-LEGACY-GET",
            id: Some("core/info"),
            needle: "entry \"no_module\" is not",
        },
        Case {
            name: "legacy-module-not-a-literal",
            mutate: |d| append(d, INFO_C, "LUNAR_SYMBOL_GET_ALLOW(sym, name);\n"),
            code: "E-LEGACY-GET",
            id: Some("core/info"),
            needle: "neither a string literal nor a macro",
        },
        Case {
            name: "legacy-hand-written-section",
            mutate: |d| {
                append(
                    d,
                    INFO_C,
                    "static const char *x[2] __section(\".lunar_symbol_get_allow\") = { \"a\", \"b\" };\n",
                )
            },
            code: "E-LEGACY-GET",
            id: Some("core/info"),
            needle: "core/info/lunar_info.c:5 .lunar_symbol_get_allow names the legacy export list",
        },
        Case {
            name: "legacy-section-in-a-patch",
            mutate: |d| {
                append(
                    d,
                    "mm/thp_compact/patches/android16-6.12/0001-mm-add-the-demo-compaction.patch",
                    "+extern const char __start___lunar_symbol_get_allow[];\n",
                )
            },
            code: "E-LEGACY-GET",
            id: Some("mm/thp_compact"),
            needle: "__lunar_symbol_get_allow names the legacy export list",
        },
        Case {
            name: "kcfi-typeid-format",
            mutate: |d| {
                edit(
                    d,
                    INFO_M,
                    "[abi]\n",
                    "[abi]\nkcfi_typeid = { lunar_info_event = \"0x40116F97\" }\n",
                )
            },
            code: "E-KMI",
            id: Some("core/info"),
            needle: "is not 0x and eight lower-case hex digits",
        },
    ]);
}

#[test]
fn source_modinfo_is_accepted_when_modinfo_is_generated() {
    let dir = copy("modinfo");
    append(&dir, "core/info/lunar_info.c", "MODULE_LICENSE(\"GPL\");\n");
    let index = support::index(&dir);
    let off = manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap();
    assert!(!off.problems.iter().any(|p| p.code == "E-MODINFO"));
    let on = manifest::check(
        &index,
        None,
        &CheckOptions {
            generate_modinfo: true,
            ..options(KernelCheck::Skip)
        },
    )
    .unwrap();
    assert!(!on.problems.iter().any(|p| p.code == "E-MODINFO"));
    // Existing module information is accepted for each object.
    append(
        &dir,
        "drivers/block/zram/tiered/zsmalloc.c",
        "MODULE_LICENSE(\"GPL\");\n",
    );
    let index = support::index(&dir);
    let on = manifest::check(
        &index,
        None,
        &CheckOptions {
            generate_modinfo: true,
            ..options(KernelCheck::Skip)
        },
    )
    .unwrap();
    assert!(
        !on.problems
            .iter()
            .any(|p| p.code == "E-MODINFO" && p.feature.as_deref() == Some(TIERED))
    );
}

#[test]
fn modinfo_into_must_not_redefine_the_modinfo_macros() {
    let dir = copy("modinfo-macros");
    let on = |dir: &Path| {
        let index = support::index(dir);
        manifest::check(
            &index,
            None,
            &CheckOptions {
                generate_modinfo: true,
                ..options(KernelCheck::Skip)
            },
        )
        .unwrap()
    };
    // Comments and other macros do not count.
    append(
        &dir,
        "core/info/lunar_info.c",
        "/* #undef MODULE_INFO */\n// #define MODULE_LICENSE x\n#define MODULE_INFO_X 1\n",
    );
    {
        let r = on(&dir);
        let m: Vec<String> = r
            .problems
            .iter()
            .filter(|p| p.code == "E-MODINFO")
            .map(|p| p.to_string())
            .collect();
        assert!(m.is_empty(), "{m:?}");
    }
    for line in [
        "#undef MODULE_INFO",
        "#  define MODULE_LICENSE(x)",
        "#define\tMODULE_AUTHOR(x)",
        "#undef MODULE_DESCRIPTION",
        "#define __MODULE_INFO(a, b, c)",
    ] {
        append(&dir, "core/info/lunar_info.c", &format!("{line}\n"));
        assert_problem(
            &on(&dir),
            "E-MODINFO",
            Some("core/info"),
            "redefines or undefines",
        );
        edit(&dir, "core/info/lunar_info.c", &format!("{line}\n"), "");
    }
    // Off without generate_modinfo.
    append(&dir, "core/info/lunar_info.c", "#undef MODULE_INFO\n");
    let index = support::index(&dir);
    let off = manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap();
    assert!(!off.problems.iter().any(|p| p.code == "E-MODINFO"));
}

/// A kernel tree with a few Kconfig files: everything the fixtures
/// reference except `BROKEN`, plus `LUNAR_CORE_INFO` (to collide) and `ZSMALLOC`
/// with a dependency (for `W-SELECT`).
fn kernel_tree(name: &str) -> PathBuf {
    let dir = tmp(name).join("kernel");
    let names = "BLOCK SYSFS MMU SWAP CRYPTO_LZO CRYPTO_LZ4 CRYPTO_LZ4HC CRYPTO_842 CRYPTO_ZSTD CRYPTO_DEFLATE \
         ZRAM ZPOOL LZO_COMPRESS LZO_DECOMPRESS LZ4_COMPRESS LZ4_DECOMPRESS ARM64 KERNEL_MODE_NEON \
         ZSTD_COMPRESS ZSTD_DECOMPRESS XXHASH DEBUG_FS CRC32 MEMCG ANDROID_VENDOR_HOOKS \
         BLK_INLINE_ENCRYPTION KEYS CRYPTO_SKCIPHER CRYPTO_XTS CRYPTO_AES MEMORY_HOTPLUG COMPACTION \
         F2FS_FS EROFS_FS EROFS_FS_ZIP F2FS_IOSTAT STACKTRACE LUNAR_CORE_INFO";
    let mut text = String::new();
    for name in names.split_whitespace() {
        text.push_str(&format!("config {name}\n\tbool \"{name}\"\n\n"));
    }
    append(&dir, "Kconfig", "source \"mm/Kconfig\"\n");
    append(&dir, "init/Kconfig", &text);
    append(
        &dir,
        "mm/Kconfig",
        "config ZSMALLOC\n\ttristate \"zsmalloc\"\n\tdepends on MMU\n",
    );
    dir
}

#[test]
fn kernel_symbols_are_checked_against_a_local_tree() {
    let kernel = KernelSymbols::from_dir(&kernel_tree("kernel-dir")).unwrap();
    let index = support::index(&fixture("vendor-v2"));
    let report = manifest::check(&index, None, &options(KernelCheck::Symbols(&kernel))).unwrap();
    assert_problem(
        &report,
        "E-REF",
        Some(EXTM),
        "extm/config.toml:115 multi_comp.depends: kernel symbol BROKEN does not exist",
    );
    assert_problem(
        &report,
        "E-SYM-DUP",
        Some("core/info"),
        "symbol LUNAR_CORE_INFO of option enable is also defined by the kernel",
    );
    assert_problem(
        &report,
        "W-SELECT",
        Some(EXTM),
        "enable.select: kernel symbol ZSMALLOC has dependencies",
    );
    // Upper-case references to v1 features of the repository resolve.
    assert!(
        !report
            .problems
            .iter()
            .any(|p| p.message.contains("LUNAR_CORE_HOOKS") || p.code == "N-UNCHECKED"),
        "{:?}",
        report.problems
    );
    // E-REF, E-SYM-DUP and the lint W-SELECT.
    assert_eq!(report.errors().count(), 3, "{:?}", errors(&report));

    let unchecked = manifest::check(
        &index,
        None,
        &options(KernelCheck::Unchecked(
            "no local tree of source android16-6.12",
        )),
    )
    .unwrap();
    assert_problem(
        &unchecked,
        "N-UNCHECKED",
        Some(TIERED),
        "kernel symbols were not checked: no local tree of source android16-6.12",
    );
    assert!(!unchecked.has_errors());
}

#[test]
fn kernel_symbols_are_read_from_git_objects() {
    let dir = kernel_tree("kernel-git");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(&dir)
            .env("TMPDIR", env!("CARGO_TARGET_TMPDIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "tree"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let from_git = KernelSymbols::from_commit(
        Path::new(env!("CARGO_TARGET_TMPDIR")),
        &dir.join(".git"),
        &commit,
    )
    .unwrap();
    let from_dir = KernelSymbols::from_dir(&dir).unwrap();
    assert_eq!(from_git.len(), from_dir.len());
    assert!(from_git.contains("ZSMALLOC") && from_git.has_depends("ZSMALLOC"));
    assert!(!from_git.has_depends("SYSFS"));
}

#[test]
fn selected_features_get_the_plan_time_checks() {
    let dir = copy("selected");
    // Both zram features claim mem_cgroup.android_oem_data1[0]; active
    // conflicts are checked after the final fragment requests are known.
    // a second registration of tiered's restricted hook in another feature
    // with private data is our own duplicate.
    append(&dir, "core/hooks/lunar_hooks.c", RVH_CALL_DATA);
    let index = support::index(&dir);
    let selected: Vec<String> = [TIERED, EXTM, "core/hooks"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let problems = manifest::check_selected(&index, &selected, false).unwrap();
    let lines: Vec<String> = problems.iter().map(Problem::to_string).collect();
    let has = |needle: &str| lines.iter().any(|l| l.contains(needle));
    assert!(
        has(
            "E-KMI error drivers/block/zram/extm/manifest.toml [kmi] slot mem_cgroup.android_oem_data1[0] is also claimed by drivers/block/zram/tiered"
        ),
        "{lines:#?}"
    );
    assert!(has("E-RVH error"), "{lines:#?}");
    assert!(
        has("android_rvh_swap_read_folio_bdev_sync is registered by 2 selected features"),
        "{lines:#?}"
    );

    let alone = vec!["mm/thp_compact".to_string()];
    assert!(
        manifest::check_selected(&index, &alone, false)
            .unwrap()
            .is_empty()
    );
}

const RVH_CALL: &str = "\tregister_trace_android_rvh_swap_read_folio_bdev_sync(f, NULL);\n";
const RVH_CALL_DATA: &str = "\tregister_trace_android_rvh_swap_read_folio_bdev_sync(f, &f_data);\n";

fn rvh_errors(dir: &Path, selected: &[&str]) -> Vec<String> {
    let index = support::index(dir);
    let selected: Vec<String> = selected.iter().map(|s| s.to_string()).collect();
    manifest::check_selected(&index, &selected, false)
        .unwrap()
        .iter()
        .filter(|p| p.code == "E-RVH")
        .map(Problem::to_string)
        .collect()
}

#[test]
fn restricted_hooks_are_checked_across_selected_features() {
    // tiered registers the hook once; a second registration inside tiered is
    // left to W-RVH, since exclusive #ifdef branches look the same.
    let same = copy("rvh-same");
    append(
        &same,
        "drivers/block/zram/tiered/acme/reclaim_worker.c",
        RVH_CALL,
    );
    assert!(rvh_errors(&same, &[TIERED]).is_empty());

    // Two features may share a restricted hook when both pass NULL data
    // (android_rvh_probe_register rejects data once the key is live).
    let shared = copy("rvh-shared-null");
    append(&shared, "core/hooks/lunar_hooks.c", RVH_CALL);
    assert!(rvh_errors(&shared, &[TIERED, "core/hooks"]).is_empty());

    let two = copy("rvh-two");
    append(&two, "core/hooks/lunar_hooks.c", RVH_CALL_DATA);
    let errors = rvh_errors(&two, &[TIERED, "core/hooks"]);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(
        errors[0].contains("registered by 2 selected features"),
        "{errors:#?}"
    );

    // A file listed in not_built is not counted.
    let unbuilt = copy("rvh-not-built");
    append(&unbuilt, "core/hooks/lunar_hooks.c", RVH_CALL);
    append(
        &unbuilt,
        "drivers/block/zram/tiered/backend/codec_a/lz4.c",
        RVH_CALL,
    );
    edit(
        &unbuilt,
        "drivers/block/zram/tiered/acme/pool_wb.c",
        "register_trace_android_rvh_swap_read_folio_bdev_sync",
        "pool_wb_register",
    );
    assert!(rvh_errors(&unbuilt, &[TIERED, "core/hooks"]).is_empty());

    assert!(rvh_errors(&two, &["core/hooks"]).is_empty());

    // A locked commit is checked the same way.
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(&two)
            .env("TMPDIR", env!("CARGO_TARGET_TMPDIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "fixture"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let index =
        VendorIndex::from_commit(Path::new(env!("CARGO_TARGET_TMPDIR")), &two, &commit).unwrap();
    let selected = vec![TIERED.to_string(), "core/hooks".to_string()];
    let problems = manifest::check_selected(&index, &selected, false).unwrap();
    assert_eq!(
        problems.iter().filter(|p| p.code == "E-RVH").count(),
        1,
        "{problems:#?}"
    );

    // Calls inside comments are not registrations.
    let commented = copy("rvh-comment");
    append(
        &commented,
        "core/hooks/lunar_hooks.c",
        "/* see register_trace_android_rvh_swap_read_folio_bdev_sync(f, NULL); */\n\
         // register_trace_android_rvh_swap_read_folio_bdev_sync(f, NULL);\n",
    );
    assert!(rvh_errors(&commented, &[TIERED, "core/hooks"]).is_empty());
}

#[test]
fn generated_entries_have_one_blob_directory_bound_to_an_incbin_macro() {
    let dir = copy("generated-blobs");
    bind_to_embed_plugin(&dir, "core/info");
    let build = "core/info/build.toml";
    edit(
        &dir,
        "core/info/manifest.toml",
        "modes = [\n  \"builtin\",\n  \"module\",\n]",
        "modes = [\"builtin\"]",
    );
    edit(
        &dir,
        build,
        "  },\n]\n",
        "  },\n  { name = \"blobs\", sources = [\"blobs.S\"], when = \"enable\", modinfo = \"none\" },\n]\n",
    );
    append(
        &dir,
        build,
        "\n[flags]\ngenerated = [\"blobs/\", \"blobs.S\", \"table.h\"]\nkbuild_extra = \"\"\"\nAFLAGS_blobs.o := -Ulinux -DBLOBS=$(srctree)/$(src)/blobs\n\"\"\"\n",
    );
    let errors = |dir: &Path| -> Vec<String> {
        check_dir(dir)
            .problems
            .iter()
            .filter(|p| p.feature.as_deref() == Some("core/info") && p.is_error())
            .map(|p| p.to_string())
            .collect()
    };
    assert!(errors(&dir).is_empty(), "{:?}", errors(&dir));
    // The macro on another object, or none at all.
    edit(&dir, build, "AFLAGS_blobs.o", "AFLAGS_lunar_info.o");
    assert_problem(
        &check_dir(&dir),
        "E-SRC",
        Some("core/info"),
        "no generated .S source",
    );
    edit(&dir, build, "AFLAGS_lunar_info.o", "AFLAGS_blobs.o");
    // Grammar: a '.' part, two directories, an entry inside another.
    for (from, to, wanted) in [
        ("\"table.h\"]", "\"./table.h\"]", "never empty, '.' or '..'"),
        (
            "\"table.h\"]",
            "\"table.h\", \"more/\"]",
            "a second directory",
        ),
        (
            "\"table.h\"]",
            "\"table.h\", \"blobs/x\"]",
            "lies inside the generated entry blobs",
        ),
    ] {
        edit(&dir, build, from, to);
        assert_problem(&check_dir(&dir), "E-SRC", Some("core/info"), wanted);
        edit(&dir, build, to, from);
    }
    // An entry inside, or holding, a file of the feature directory.
    append(&dir, "core/info/blobs/x.ko.zst", "x");
    assert_problem(
        &check_dir(&dir),
        "E-SRC",
        Some("core/info"),
        "generated entry blobs/ holds files of the feature directory",
    );
    fs::remove_dir_all(dir.join("core/info/blobs")).unwrap();
    edit(&dir, build, "\"table.h\"]", "\"README.md/x.h\"]");
    assert_problem(
        &check_dir(&dir),
        "E-SRC",
        Some("core/info"),
        "generated entry README.md/x.h lies inside README.md",
    );
    edit(&dir, build, "\"README.md/x.h\"]", "\"table.h\"]");
    append(&dir, "core/info/table.h", "#define X 1\n");
    assert_problem(
        &check_dir(&dir),
        "E-SRC",
        Some("core/info"),
        "generated entry table.h exists in the feature directory",
    );
    let _ = fs::remove_dir_all(tmp("generated-blobs"));
}

#[test]
fn generated_sources_and_kbuild_extra_are_checked() {
    let dir = copy("generated");
    bind_to_embed_plugin(&dir, "core/info");
    let build = "core/info/build.toml";
    edit(
        &dir,
        "core/info/manifest.toml",
        "modes = [\n  \"builtin\",\n  \"module\",\n]",
        "modes = [\"builtin\"]",
    );
    edit(
        &dir,
        build,
        "  },\n]\n",
        "  },\n  { name = \"blobs\", sources = [\"blobs.S\"], when = \"enable\", modinfo = \"none\" },\n]\n",
    );
    append(
        &dir,
        build,
        "\n[flags]\ngenerated = [\"blobs.S\"]\nkbuild_extra = \"\"\"\nAFLAGS_blobs.o := -DX=$(src)\n\"\"\"\n",
    );
    // A generated source does not exist in the vendor directory.
    let report = check_dir(&dir);
    let info: Vec<String> = report
        .problems
        .iter()
        .filter(|p| p.feature.as_deref() == Some("core/info") && p.is_error())
        .map(|p| p.to_string())
        .collect();
    assert!(info.is_empty(), "{info:?}");
    // It must not exist there.
    append(&dir, "core/info/blobs.S", "/* x */\n");
    assert_problem(
        &check_dir(&dir),
        "E-SRC",
        Some("core/info"),
        "generated entry blobs.S exists",
    );
    fs::remove_file(dir.join("core/info/blobs.S")).unwrap();
    // kbuild_extra takes whitelisted lines only.
    for line in [
        "obj-y += x.o",
        "obj${EMPTY}-y += x.o",
        "${eval obj-y := b.o}",
        "CFLAGS_blobs.o := $(call eval, obj-y := b.o a.o)",
        "blobs-y := a.o",
        "lunar_info-$(CONFIG_X) += b.o",
        "override obj-y := b.o",
        "export obj-m += b.o",
        "blobs-y:=b.o",
        "lunar_info-objs = b.o",
        "$(eval obj-y := b.o)",
        "$(eval $(call x))",
    ] {
        edit(
            &dir,
            build,
            "AFLAGS_blobs.o",
            &format!("{line}\nAFLAGS_blobs.o"),
        );
        assert_problem(
            &check_dir(&dir),
            "E-PARSE",
            Some("core/info"),
            "is not allowed",
        );
        edit(&dir, build, &format!("{line}\n"), "");
    }
    for line in [
        "$(obj)/blobs.o: foo-generated.h",
        "AFLAGS_blobs.o := -include foo-generated.h",
        "CFLAGS_blobs.o += -include foo-generated.h",
        "CFLAGS_blobs.o += -DX # obj-y is generated",
    ] {
        edit(
            &dir,
            build,
            "AFLAGS_blobs.o",
            &format!("{line}\nAFLAGS_blobs.o"),
        );
        let report = check_dir(&dir);
        assert!(
            !report
                .problems
                .iter()
                .any(|p| p.is_error() && p.feature.as_deref() == Some("core/info")),
            "{line:?}"
        );
        edit(&dir, build, &format!("{line}\n"), "");
    }
}

#[test]
fn rust_sources_in_parts_are_rejected() {
    let dir = rust_fixture(
        "rust-part",
        "[[object]]\nname = \"x\"\nsources = [\"shim.c\"]\nwhen = \"enable\"\n[[object.part]]\nsources = [\"main.rs\"]\nwhen = \"optional\"\n",
    );
    assert_problem(
        &check_dir(&dir),
        "E-RUST",
        Some("rust/test"),
        "is in a part",
    );
}

#[test]
fn flags_that_could_change_the_kbuild_line_are_rejected() {
    for (index, flags) in [
        "cflags = [\"-DOK\\nobj-y += unlisted.o\"]",
        "cflags = [\"${shell id}\"]",
        "cflags = [\"-DX # c\"]",
        "cflags = [\"-DX\\\\\"]",
        "include_dirs = [\"fs\\nobj-y += x.o\"]",
        "include_dirs = [\"fs/$(x)\"]",
    ]
    .iter()
    .enumerate()
    {
        let dir = rust_fixture(
            &format!("make-unsafe-{index}"),
            &format!(
                "[flags]\n{flags}\n[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n"
            ),
        );
        let report = check_dir(&dir);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.code == "E-PARSE" || p.code == "E-SRC"),
            "{flags}: {:?}",
            report.problems
        );
    }
}

#[test]
fn branches_that_share_a_kernel_version_with_another_supported_branch_are_rejected() {
    let dir = rust_fixture(
        "branch-collision",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\nbranches = [\"android16-6.12\"]\n",
    );
    let manifest = dir.join("rust/test/manifest.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "branches = [\"*\"]",
        "branches = [\"android16-6.12\", \"android17-6.12\"]",
    );
    std::fs::write(&manifest, text).unwrap();
    assert_problem(
        &check_dir(&dir),
        "E-BRANCH",
        Some("rust/test"),
        "same kernel version 6.12",
    );
}

#[test]
fn duplicate_capability_providers_are_index_errors() {
    use lunar_core::build::capability::Capability;
    use lunar_core::build::index::provider;
    let dir = copy("duplicate-providers");
    copy_dir(&dir.join("core/info"), &dir.join("x/info"));
    let index = support::index(&dir);
    assert!(
        index
            .problems
            .iter()
            .any(|p| p.code == "E-PROV" && p.message.contains("build_info"))
    );
    assert!(
        provider(&index, Capability::BuildInfo)
            .unwrap_err()
            .to_string()
            .contains("E-PROV")
    );
}

#[test]
fn a_task_vendor_area_provider_is_builtin_and_patches_every_branch() {
    let both = r#""android16-6.12" = ["patches/a.patch"], "android17-6.18" = ["patches/a.patch"]"#;
    let cases = [
        ("ok", "\"builtin\"", both, None),
        (
            "missing",
            "\"builtin\"",
            r#""android17-6.18" = ["patches/a.patch"]"#,
            Some("no integrate.patches for branch(es) android16-6.12;"),
        ),
        (
            "module",
            "\"module\"",
            both,
            Some("task_vendor_area provider must support builtin mode"),
        ),
        // Every branch by name: a build on a branch without patches would
        // reserve nothing.
        (
            "any",
            "\"builtin\"",
            r#""android16-6.12" = ["patches/a.patch"]"#,
            Some("no integrate.patches for branch(es) *;"),
        ),
    ];
    for (name, modes, patches, expected) in cases {
        let dir = tmp(&format!("task-area-{name}"));
        let branches = if name == "any" {
            r#""*""#
        } else {
            r#""android16-6.12", "android17-6.18""#
        };
        append(
            &dir,
            "core/area/manifest.toml",
            &format!(
                "name = \"Area\"\nlicense = {{ spdx = \"GPL-2.0\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [{modes}]\nbranches = [{branches}]\n[provides]\ntask_vendor_area = {{}}\n"
            ),
        );
        append(&dir, "core/area/config.toml", "[enable]\n");
        append(&dir, "core/area/build.toml", "");
        for branch in ["android16-6.12", "android17-6.18"] {
            if patches.contains(branch) {
                append(&dir, &format!("core/area/patches/{branch}/a.patch"), "");
            }
        }
        let report = check_dir(&dir);
        let found: Vec<String> = report
            .problems
            .iter()
            .filter(|p| p.code == "E-PROV")
            .map(ToString::to_string)
            .collect();
        match expected {
            None => assert!(found.is_empty(), "{name}: {found:?}"),
            Some(needle) => assert_problem(&report, "E-PROV", Some("core/area"), needle),
        }
    }
}

#[test]
fn builtin_capabilities_require_builtin_support() {
    let dir = copy("provider-supported-mode");
    edit(
        &dir,
        "core/blocklist/manifest.toml",
        "modes = [\"builtin\"]",
        "modes = [\"module\"]\n\n[provides]\ntask_vendor_area = {}",
    );
    assert!(
        check_dir(&dir)
            .problems
            .iter()
            .any(|p| p.code == "E-PROV" && p.message.contains("support builtin"))
    );
}

#[test]
fn unknown_capabilities_and_expect_selectors_are_parse_errors() {
    let dir = copy("unknown-capability");
    edit(
        &dir,
        "core/info/manifest.toml",
        "[provides]\n",
        "[provides]\nunknown_capability = {}\n",
    );
    assert!(
        check_dir(&dir)
            .problems
            .iter()
            .any(|p| p.code == "E-PARSE" && p.message.contains("unknown_capability"))
    );
    let dir = copy("unknown-selector");
    edit(
        &dir,
        "core/info/manifest.toml",
        "\"/sys/kernel/lunar/version\" = \"version\"",
        "\"/sys/kernel/lunar/version\" = \"unknown_selector\"",
    );
    assert!(
        check_dir(&dir)
            .problems
            .iter()
            .any(|p| p.code == "E-PARSE" && p.message.contains("unknown_selector"))
    );
    let dir = copy("unknown-provider-field");
    edit(
        &dir,
        "core/info/manifest.toml",
        "build_info = {}",
        "build_info = { unexpected = true }",
    );
    assert!(
        check_dir(&dir)
            .problems
            .iter()
            .any(|p| p.code == "E-PARSE" && p.message.contains("unexpected"))
    );
}

#[test]
fn runtime_test_contradictions_are_provider_errors() {
    for (name, declaration) in [
        (
            "equals-expect",
            "equals = { \"/sys/kernel/lunar/version\" = \"1\" }\n",
        ),
        (
            "absent-exists",
            "absent = [\"/sys/kernel/lunar/version\"]\n",
        ),
        ("absent-expect", "absent = [\"/sys/kernel/lunar/source\"]\n"),
        (
            "absent-equals",
            "absent = [\"/other\"]\nequals = { \"/other\" = \"1\" }\n",
        ),
    ] {
        let dir = copy(name);
        edit(
            &dir,
            "core/info/manifest.toml",
            "[test]\n",
            &format!("[test]\n{declaration}"),
        );
        assert!(
            check_dir(&dir)
                .problems
                .iter()
                .any(|p| p.code == "E-PROV" && p.message.contains("test path")),
            "{name}"
        );
    }
    // Exists plus a value assertion is deliberate: each produces its own check.
    let dir = copy("exists-and-expect");
    assert!(!check_dir(&dir).has_errors());
}

/// Replacements `(file, from, to)` in a copy of the fixture tree.
type Edits<'a> = &'a [(&'a str, &'a str, &'a str)];

/// Checks a copy of the fixture tree after replacing `from` with `to` in
/// each file (appending `to` when `from` is empty).
fn contribution_case(name: &str, edits: Edits<'_>) -> CheckReport {
    let dir = copy(name);
    for (file, from, to) in edits {
        if from.is_empty() {
            append(&dir, file, to);
        } else {
            edit(&dir, file, from, to);
        }
    }
    check_dir(&dir)
}

#[test]
fn contributions_are_checked_per_feature() {
    const HB: &str = "kernel/sched/demo/build.toml";
    const HM: &str = "kernel/sched/demo/manifest.toml";
    const HC: &str = "kernel/sched/demo/config.toml";
    const OM: &str = "oems/acme/kernel/sched/demo/manifest.toml";
    const OC: &str = "oems/acme/kernel/sched/demo/config.toml";
    const OB: &str = "oems/acme/kernel/sched/demo/build.toml";
    const HOST_KEY: &str = "host = \"kernel/sched/demo\",";
    const SOURCES: &str = "sources = [\n      \"demo_oem.c\",\n    ],";
    let cases: &[(&str, Edits, &str, &str, &str)] = &[
        (
            "host-include-escape",
            &[(
                OB,
                SOURCES,
                "sources = [\"demo_oem.c\"], host_include_dirs = [\"../demo\"],",
            )],
            OEM,
            "E-SRC",
            "host_include_dirs entry ../demo is not a directory of the feature",
        ),
        (
            "host-include-feature-directory",
            &[(
                OB,
                SOURCES,
                "sources = [\"demo_oem.c\"], host_include_dirs = [\".\"],",
            )],
            OEM,
            "E-SRC",
            "host_include_dirs entry . is not a directory of the feature",
        ),
        (
            "host-include-absolute",
            &[(
                OB,
                SOURCES,
                "sources = [\"demo_oem.c\"], host_include_dirs = [\"/tmp\"],",
            )],
            OEM,
            "E-SRC",
            "host_include_dirs entry /tmp is not a directory of the feature",
        ),
        (
            "host-include-make-expression",
            &[
                (
                    OB,
                    SOURCES,
                    "sources = [\"demo_oem.c\"], host_include_dirs = [\"$(src)\"],",
                ),
                (
                    "oems/acme/kernel/sched/demo/$(src)/local.h",
                    "",
                    "/* SPDX-License-Identifier: GPL-2.0-only */\n",
                ),
            ],
            OEM,
            "E-SRC",
            "host_include_dirs entry $(src) is not a directory of the feature",
        ),
        (
            "host-include-missing",
            &[(
                OB,
                SOURCES,
                "sources = [\"demo_oem.c\"], host_include_dirs = [\"missing\"],",
            )],
            OEM,
            "E-SRC",
            "host_include_dirs entry missing is not a directory of the feature",
        ),
        (
            "host-differs",
            &[(
                OB,
                "    when = \"enable\",\n  },\n]",
                "    when = \"enable\",\n  },\n  { host = \"core/info\", object = \"sched_demo\", sources = [\"demo_oem.c\"], when = \"enable\" },\n]",
            )],
            OEM,
            "E-REL",
            "contribute.host core/info differs from kernel/sched/demo, the host of the first entry; a feature contributes to one host",
        ),
        (
            "stock-replaces-own-without-objects",
            &[(OM, "", "\n[stock]\nreplaces = true\n")],
            OEM,
            "E-REL",
            "stock.replaces = true stands for the modules the feature builds, and it builds none; list the stock modules",
        ),
        (
            "ext-id",
            &[(OB, HOST_KEY, "host = \"Bad ID\",")],
            OEM,
            "E-REL",
            "contribute.host \"Bad ID\" is not a feature ID",
        ),
        (
            "reexports-require-contribute",
            &[(HM, "", "\n[abi]\nreexports = [\"host_state\"]\n")],
            HOST,
            "E-REL",
            "abi.reexports needs contribute entries in build.toml: only a contributor re-exports its host's symbols",
        ),
        (
            "ext-self",
            &[(OB, HOST_KEY, "host = \"oems/acme/kernel/sched/demo\",")],
            OEM,
            "E-REL",
            "contribute.host names the feature itself",
        ),
        (
            "ext-unknown-host",
            &[(OB, HOST_KEY, "host = \"kernel/sched/missing\",")],
            OEM,
            "E-REL",
            "contribute.host kernel/sched/missing is not a feature of the repository",
        ),
        (
            "ext-requires",
            &[(OM, "", "[relations]\noptional = [\"kernel/sched/demo\"]\n")],
            OEM,
            "E-REL",
            "contribute.host kernel/sched/demo must also be listed in relations.requires of manifest.toml",
        ),
        (
            "ext-missing",
            &[(OB, HOST_KEY, "")],
            OEM,
            "E-PARSE",
            "missing field `host`",
        ),
        (
            "ext-object",
            &[(
                OB,
                "",
                "\n[[object]]\nname = \"x\"\nsources = [\"demo_oem.c\"]\nwhen = \"enable\"\n",
            )],
            OEM,
            "E-PARSE",
            "must not have object",
        ),
        (
            "ext-flags",
            &[(
                OB,
                "",
                "\n[flags]\ngenerated = [\"g.c\"]\nkbuild_extra = \"# x\"\nmodule_kconfig = true\n",
            )],
            OEM,
            "E-PARSE",
            "must not have flags.kbuild_extra",
        ),
        (
            "ext-generated",
            &[(OB, "", "\n[flags]\ngenerated = [\"g.c\"]\n")],
            OEM,
            "E-PARSE",
            "must not have flags.generated",
        ),
        (
            "ext-module-kconfig",
            &[(OB, "", "\n[flags]\nmodule_kconfig = true\n")],
            OEM,
            "E-PARSE",
            "must not have flags.module_kconfig",
        ),
        (
            "hooks-symbol",
            &[(
                HC,
                "[oem_hooks]\n",
                "[oem_hooks]\nsymbol = \"LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\"\n",
            )],
            HOST,
            "E-PARSE",
            "symbol is derived from the feature ID and the option key; delete the key",
        ),
        (
            "hooks-type",
            &[(
                HC,
                "[oem_hooks]\ntype = \"bool\"",
                "[oem_hooks]\ntype = \"tristate\"",
            )],
            HOST,
            "E-PARSE",
            "oem_hooks must be a bool without title and default",
        ),
        (
            "hooks-title",
            &[(HC, "[oem_hooks]\n", "[oem_hooks]\ntitle = \"Hooks\"\n")],
            HOST,
            "E-PARSE",
            "oem_hooks must be a bool without title and default",
        ),
        (
            "hooks-default",
            &[(HC, "[oem_hooks]\n", "[oem_hooks]\ndefault = true\n")],
            HOST,
            "E-PARSE",
            "oem_hooks must be a bool without title and default",
        ),
        (
            "hooks-enable",
            &[(HC, "[enable]\n", "[on]\ntype = \"tristate\"\n")],
            HOST,
            "E-PARSE",
            "oem_hooks needs an enable option",
        ),
        (
            "hooks-suffix",
            &[(HC, "", "\n[my_oem_hooks]\ntype = \"bool\"\n")],
            HOST,
            "E-PARSE",
            "my_oem_hooks: symbol LUNAR_KERNEL_SCHED_DEMO_MY_OEM_HOOKS ends in _OEM_HOOKS",
        ),
        (
            "src-missing",
            &[(OB, SOURCES, "sources = [\"demo_oem.c\", \"nope.c\"],")],
            OEM,
            "E-SRC",
            "source nope.c does not exist",
        ),
        (
            "src-kind",
            &[(OB, SOURCES, "sources = [\"demo_oem.c\", \"demo.txt\"],")],
            OEM,
            "E-SRC",
            "source demo.txt must end in .c or .S",
        ),
        (
            "src-twice",
            &[(OB, SOURCES, "sources = [\"demo_oem.c\", \"demo_oem.c\"],")],
            OEM,
            "E-SRC",
            "source demo_oem.c is contributed more than once",
        ),
        (
            "src-include",
            &[(
                OB,
                SOURCES,
                "sources = [\"demo_oem.c\"],\nlocal_include_dirs = [\"inc\"],",
            )],
            OEM,
            "E-SRC",
            "local_include_dirs entry inc is not a directory of the feature",
        ),
        (
            "src-not-built",
            &[(OB, "", "\n[flags]\nnot_built = [\"x.c\"]\n")],
            OEM,
            "E-SRC",
            "not_built entry x.c does not exist",
        ),
        (
            "src-not-built-compiled",
            &[(OB, "", "\n[flags]\nnot_built = [\"demo_oem.c\"]\n")],
            OEM,
            "E-SRC",
            "not_built entry demo_oem.c is a source of object",
        ),
        (
            "src-rust",
            &[(OB, SOURCES, "sources = [\"demo_oem.c\", \"x.rs\"],")],
            OEM,
            "E-LAYOUT",
            "a Rust entry lists exactly [\"main.rs\"], the crate root",
        ),
        (
            "when-key",
            &[(OB, "when = \"enable\"", "when = \"nope\"")],
            OEM,
            "E-REF",
            "when = \"nope\" is not a key",
        ),
        (
            "when-mode",
            &[
                (OB, "when = \"enable\"", "when = \"flag\""),
                (OC, "", "\n[flag]\ntype = \"bool\"\n"),
            ],
            OEM,
            "E-MODE",
            "when = \"flag\" must be tristate",
        ),
        (
            "branch",
            &[(
                OB,
                SOURCES,
                "sources = [\"demo_oem.c\"],\nbranches = [\"android99\"],",
            )],
            OEM,
            "E-BRANCH",
            "branch \"android99\" must be androidNN-major.minor",
        ),
        (
            "modinfo",
            &[(
                "oems/acme/kernel/sched/demo/demo_oem.c",
                "",
                "MODULE_LICENSE(\"GPL\");\n",
            )],
            OEM,
            "E-MODINFO",
            "contributed source demo_oem.c has MODULE_LICENSE(",
        ),
        (
            "chain",
            &[
                (HM, "", "\n[relations]\nrequires = [\"core/info\"]\n"),
                (
                    HB,
                    "",
                    "\ncontribute = [{ host = \"core/info\", object = \"lunar_info\", sources = [\"core.c\"], when = \"enable\" }]\n",
                ),
            ],
            OEM,
            "E-REL",
            "oems/acme/kernel/sched/demo contributes to kernel/sched/demo, which contributes to core/info; a host does not contribute to another feature",
        ),
        (
            "object-unknown",
            &[(OB, "object = \"sched_demo\"", "object = \"nope\"")],
            OEM,
            "E-SRC",
            "contribute.object nope is not an object of kernel/sched/demo",
        ),
        (
            "object-single",
            &[
                (
                    "kernel/sched/demo/build.toml",
                    "name = \"sched_demo\",\n    sources = [\n      \"core.c\",\n      \"util.c\",\n    ]",
                    "name = \"core\",\n    sources = [\"core.c\"]",
                ),
                (OB, "object = \"sched_demo\"", "object = \"core\""),
            ],
            OEM,
            "E-SRC",
            "contribute.object core of kernel/sched/demo is a single-file object",
        ),
        (
            "modes",
            &[(
                HM,
                "modes = [\n  \"builtin\",\n  \"module\",\n]",
                "modes = [\"builtin\"]",
            )],
            OEM,
            "E-MODE",
            "support.modes has module, which kernel/sched/demo, the feature it contributes to, does not support",
        ),
        (
            "layout",
            &[(
                "kernel/sched/demo/contrib/x.h",
                "",
                "/* SPDX-License-Identifier: GPL-2.0 */\n",
            )],
            OEM,
            "E-LAYOUT",
            "kernel/sched/demo/contrib/x.h",
        ),
        (
            "hooks-preset",
            &[(HM, "enable = true", "enable = true\noem_hooks = true")],
            HOST,
            "E-PARSE",
            "[preset] oem_hooks: oem_hooks is set only by a contributor's select",
        ),
    ];
    for (name, edits, id, code, needle) in cases {
        let report = contribution_case(&format!("contribution-{name}"), edits);
        assert_problem(&report, code, Some(id), needle);
    }
    // An unused source of a contributor is reported like any other.
    let report = contribution_case(
        "contribution-unused",
        &[(
            "oems/acme/kernel/sched/demo/extra.c",
            "",
            "// SPDX-License-Identifier: GPL-2.0\n",
        )],
    );
    assert_problem(
        &report,
        "W-SRC",
        Some(OEM),
        "extra.c is not a source of any object",
    );
}

#[test]
fn a_host_contrib_directory_is_reported_once() {
    let dir = copy("contribution-layout-once");
    let from = dir.join("oems/acme/kernel/sched/demo");
    let to = dir.join("oems/acme/kernel/sched/demo2");
    // The copy derives its own symbols from its ID.
    copy_dir(&from, &to);
    edit(
        &dir,
        "oems/acme/kernel/sched/demo2/build.toml",
        "\"demo_oem.c\"",
        "\"demo_oem2.c\"",
    );
    fs::rename(to.join("demo_oem.c"), to.join("demo_oem2.c")).unwrap();
    append(
        &dir,
        "kernel/sched/demo/contrib/x.h",
        "/* SPDX-License-Identifier: GPL-2.0 */\n",
    );
    let report = check_dir(&dir);
    let layout: Vec<_> = report
        .problems
        .iter()
        .filter(|p| p.code == "E-LAYOUT")
        .collect();
    assert_eq!(layout.len(), 1, "{:?}", report.problems);
}

#[test]
fn kmi_facts_carry_the_entry_fields_and_pins_are_registered() {
    let manifest = format!("{TIERED}/manifest.toml");
    let kmi = |report: &CheckReport| -> Vec<String> {
        report
            .problems
            .iter()
            .filter(|p| p.feature.as_deref() == Some(TIERED))
            .filter(|p| p.code == "E-KMI" || p.code.starts_with("W-ALLOW"))
            .map(|p| format!("{} {p}", p.code))
            .collect()
    };
    let dir = copy("kmi-facts");
    assert!(
        kmi(&check_dir(&dir)).is_empty(),
        "{:?}",
        kmi(&check_dir(&dir))
    );

    // The old form names the new one.
    edit(
        &dir,
        &manifest,
        "  zs_malloc = {\n    crc = \"0x1234abcd\",",
        "  zs_malloc = \"0x1234abcd\",\n  old = {\n    crc = \"0x1234abcd\",",
    );
    let problems = kmi(&check_dir(&dir));
    assert!(
        problems
            .iter()
            .any(|p| p.contains("crc_overrides zs_malloc = \"0x1234abcd\" is the old form; write zs_malloc = { crc = \"0x1234abcd\"")),
        "{problems:?}"
    );

    // The pins of the C sources against the golden abi/crc-pins.txt.
    let dir = copy("kmi-pins");
    let pins = dir.join(TIERED).join("zram_pins.h");
    let header = "/* SPDX-License-Identifier: GPL-2.0 */\n#ifdef ANDROID_KABI_CRC_PIN\n/* The demo module links against this CRC. */\n";
    let tail = "#endif\n/* ANDROID_KABI_CRC_PIN(in_comment, 0x1); */\n#define PIN(s) ANDROID_KABI_CRC_PIN(s, 0x1)\nMY_ANDROID_KABI_CRC_PIN(other, 0x1);\n";
    let write_pins = |body: &str| fs::write(&pins, format!("{header}{body}{tail}")).unwrap();
    write_pins("ANDROID_KABI_CRC_PIN(zs_malloc,\n\t\t     0x1234abcd);\n");
    let golden = dir.join(TIERED).join("abi/crc-pins.txt");
    let today = Date::today_utc();
    let write_golden = |lines: &[&str]| {
        fs::create_dir_all(golden.parent().unwrap()).unwrap();
        let mut text = format!("# {}\n", lunar_core::kmi::crc_pins::MARKER);
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        fs::write(&golden, text).unwrap();
    };
    // Without a golden, the pin is reported.
    let problems = kmi(&check_dir(&dir));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].starts_with("E-KMI")
            && problems[0].contains("zram_pins.h:4")
            && problems[0].contains("ANDROID_KABI_CRC_PIN(zs_malloc, 0x1234abcd) is not in abi/crc-pins.txt; run \"lunar vendor bless\""),
        "{problems:?}"
    );
    let line = format!("0x1234abcd\tzs_malloc\t{today}");
    write_golden(&[&line]);
    assert!(
        kmi(&check_dir(&dir)).is_empty(),
        "{:?}",
        kmi(&check_dir(&dir))
    );
    // A line that no source pins, a changed value, a line deleted from the golden.
    let gone = format!("0x00000001\tgone\t{today}");
    write_golden(&[&gone, &line]);
    let problems = kmi(&check_dir(&dir));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].starts_with("E-KMI")
            && problems[0].contains("abi/crc-pins.txt:2")
            && problems[0].contains("gone 0x00000001: no C source of the feature pins it"),
        "{problems:?}"
    );
    write_golden(&[&line]);
    write_pins("ANDROID_KABI_CRC_PIN(zs_malloc,\n\t\t     0x1234abce);\n");
    let problems = kmi(&check_dir(&dir));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("ANDROID_KABI_CRC_PIN(zs_malloc, 0x1234abce) differs from abi/crc-pins.txt:2, which pins 0x1234abcd"),
        "{problems:?}"
    );
    write_pins("ANDROID_KABI_CRC_PIN(zs_malloc,\n\t\t     0x1234abcd);\n");
    write_golden(&[]);
    let problems = kmi(&check_dir(&dir));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("is not in abi/crc-pins.txt"),
        "{problems:?}"
    );
    // A golden without pins is no golden; a malformed line is an error.
    fs::write(&pins, "/* SPDX-License-Identifier: GPL-2.0 */\n").unwrap();
    let problems = kmi(&check_dir(&dir));
    assert!(
        problems.len() == 1 && problems[0].contains("abi/crc-pins.txt lists no pin"),
        "{problems:?}"
    );
    write_pins("ANDROID_KABI_CRC_PIN(zs_malloc,\n\t\t     0x1234abcd);\n");
    write_golden(&[&line, "0x1234abcd zs_malloc"]);
    let problems = kmi(&check_dir(&dir));
    assert!(
        problems.len() == 1 && problems[0].contains("abi/crc-pins.txt:3"),
        "{problems:?}"
    );
    // Every pin needs a comment above it; a CRC that is not a literal is refused.
    fs::write(
        &pins,
        "/* SPDX-License-Identifier: GPL-2.0 */\nint x;\n#ifdef ANDROID_KABI_CRC_PIN\nANDROID_KABI_CRC_PIN(zs_malloc, 0x1234abcd);\nANDROID_KABI_CRC_PIN(zs_free, ZS_FREE_CRC);\n#endif\n",
    )
    .unwrap();
    write_golden(&[&line]);
    let problems = kmi(&check_dir(&dir));
    assert_eq!(problems.len(), 3, "{problems:?}");
    assert!(
        problems.iter().any(|p| p.contains("zram_pins.h:4")
            && p.contains(
                "ANDROID_KABI_CRC_PIN(zs_malloc): the pin needs a comment that says why"
            )),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("zram_pins.h:5") && p.contains("write the CRC as a hex literal")),
        "{problems:?}"
    );
    // A line reviewed before review_after.
    write_pins("ANDROID_KABI_CRC_PIN(zs_malloc,\n\t\t     0x1234abcd);\n");
    write_golden(&["0x1234abcd\tzs_malloc\t2026-01-31"]);
    let index = support::index(&dir);
    let report = manifest::check(
        &index,
        None,
        &CheckOptions {
            review_after: Some("2026-02-01".parse().unwrap()),
            ..options(KernelCheck::Skip)
        },
    )
    .unwrap();
    let problems = kmi(&report);
    assert!(
        problems.len() == 1
            && problems[0].starts_with("W-ALLOW-REVIEW")
            && problems[0].contains("pin last reviewed 2026-01-31, before review_after 2026-02-01"),
        "{problems:?}"
    );
    // The manifest key is gone.
    edit(
        &dir,
        &manifest,
        "slots = [",
        "crc_pins = { zs_malloc = { expires = \"never\", reason = \"r\", permanent_reason = \"p\", reviewed = \"2026-12-04\" } }\nslots = [",
    );
    let report = check_dir(&dir);
    assert_problem(&report, "E-PARSE", Some(TIERED), "crc_pins");
}

/// A repository with `core/ext` and `tests/core/ext_test`, whose manifest
/// ends with `tail`; `ext_core` is appended to `core/ext`'s manifest.
fn ext_fixture(name: &str, modes: &str, tail: &str, ext_core: &str) -> PathBuf {
    let dir = tmp(name);
    for (id, extra) in [("core/ext", ext_core), ("tests/core/ext_test", tail)] {
        let modes = if id == "core/ext" {
            "[\"builtin\"]"
        } else {
            modes
        };
        append(
            &dir,
            &format!("{id}/manifest.toml"),
            &format!(
                "name = \"{id}\"\n[origin]\nkind = \"original\"\n[support]\nmodes = {modes}\nbranches = [\"*\"]\n{extra}"
            ),
        );
        append(&dir, &format!("{id}/config.toml"), "[enable]\n");
        append(
            &dir,
            &format!("{id}/README.md"),
            "# Extension\n\nAn extension fixture.\n",
        );
        append(
            &dir,
            &format!("{id}/build.toml"),
            "[[object]]\nname = \"x\"\nsources = [\"x.c\"]\nwhen = \"enable\"\n",
        );
        append(
            &dir,
            &format!("{id}/x.c"),
            "// SPDX-License-Identifier: GPL-2.0\n",
        );
    }
    dir
}

#[test]
fn ext_declarations_are_checked() {
    let builtin = "[\"builtin\"]";
    let both = "[\"builtin\", \"module\"]";
    let valid =
        "[ext]\ntask = {\n  size = 8,\n  fork = true,\n}\nrq = {\n  size = 64,\n  align = 64,\n}\n"
            .to_string();
    let report = check_with_runtime(&ext_fixture("ext-valid", builtin, &valid, ""));
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
    // A module-capable feature without callbacks is fine.
    let data = "[ext]\nsignal = {\n  size = 16,\n}\n".to_string();
    let report = check_with_runtime(&ext_fixture("ext-module-data", both, &data, ""));
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));

    let id = Some("tests/core/ext_test");
    for (index, (modes, tail, needle)) in [
        (
            builtin,
            "[relations]\noptional = [\"core/ext\"]\n[ext]\ntask = { size = 8 }\n".to_string(),
            "relations.requires",
        ),
        (both, valid.clone(), "support.modes = [\"builtin\"]"),
        (
            builtin,
            "[ext]\ntask = { size = 300 }\n".to_string(),
            "from 1 to 256",
        ),
        (
            builtin,
            "[ext]\ntask = { size = 8, align = 12 }\n".to_string(),
            "power of two",
        ),
        (
            builtin,
            "[ext]\nmm = { size = 8 }\n".to_string(),
            "unknown key \"mm\"",
        ),
        (
            builtin,
            "[ext]\nrq = { size = 8, exec = true }\n".to_string(),
            "unknown key \"exec\"",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let report =
            check_with_runtime(&ext_fixture(&format!("ext-bad-{index}"), modes, &tail, ""));
        assert_problem(&report, "E-EXT", id, needle);
    }
    let report = check_with_runtime(&ext_fixture(
        "ext-core",
        builtin,
        "",
        "[ext]\ntask = { size = 8 }\n",
    ));
    assert_problem(&report, "E-EXT", Some("core/ext"), "must not declare [ext]");
    // Without a Rust runtime nothing provides the extension areas.
    let report = check_dir(&ext_fixture("ext-no-runtime", builtin, &valid, ""));
    assert_problem(
        &report,
        "E-PROV",
        id,
        "a feature with [ext] needs the feature that provides the extension areas",
    );
}

#[test]
fn the_ffi_key_is_gone_and_bindgen_needs_the_boundary_of_its_header() {
    let base = "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n";
    let dir = rust_fixture("ffi-key", base);
    fs::write(
        dir.join("rust/test/build.toml"),
        format!("{base}\n[rust]\nffi = [\"ffi/\"]\n"),
    )
    .unwrap();
    assert_problem(
        &check_dir(&dir),
        "E-PARSE",
        Some("rust/test"),
        "rust.ffi is no longer a key: every ffi/ directory that holds a mod.rs is an FFI boundary; delete the key",
    );
    // A bindgen header in m/ffi/ binds to that boundary; without its mod.rs and without a
    // root ffi/mod.rs there is no boundary for the output.
    fs::write(
        dir.join("rust/test/build.toml"),
        format!("{base}\n[rust]\nbindgen = {{ functions = [\"x_read\"] }}\n"),
    )
    .unwrap();
    append(
        &dir,
        "rust/test/m/ffi/bindings.h",
        "/* SPDX-License-Identifier: GPL-2.0 */\nstruct x_state { int a; };\n",
    );
    let rust = |report: &CheckReport| {
        report
            .problems
            .iter()
            .filter(|p| p.code == "E-RUST")
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    assert_problem(
        &check_dir(&dir),
        "E-RUST",
        Some("rust/test"),
        "rust.bindgen needs an FFI boundary for its output: its header m/ffi/bindings.h is in no ffi/ directory that holds a mod.rs",
    );
    append(
        &dir,
        "rust/test/m/ffi/mod.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    assert!(
        rust(&check_dir(&dir)).is_empty(),
        "{:?}",
        rust(&check_dir(&dir))
    );
    // Bindings that a boundary supplies are refused.
    append(
        &dir,
        "rust/test/m/ffi/ffi_bindings.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    assert_problem(
        &check_dir(&dir),
        "E-RUST",
        Some("rust/test"),
        "m/ffi/ffi_bindings.rs must be generated from C headers, not supplied",
    );
}

#[test]
fn bindgen_allowlist_files_can_supply_only_functions_or_only_data() {
    for (fixture, header, flags) in [
        (
            "function-only",
            "int read_state(void);",
            "--generate functions --allowlist-function 'read_state'",
        ),
        (
            "data-only",
            "extern int state;",
            "--generate vars --allowlist-var 'state'",
        ),
    ] {
        let dir = rust_fixture(
            fixture,
            "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n\n[rust]\nbindgen = { allowlist_file = [\"ffi/bindings.h\"] }\n",
        );
        append(
            &dir,
            "rust/test/ffi/mod.rs",
            "// SPDX-License-Identifier: GPL-2.0\n",
        );
        append(
            &dir,
            "rust/test/ffi/bindings.h",
            &format!("/* SPDX-License-Identifier: GPL-2.0 */\n{header}\n"),
        );
        let report = check_dir(&dir);
        assert!(errors(&report).is_empty(), "{:?}", errors(&report));
        let staged = lunar_core::build::feature::load_v2(
            &dir.join("rust/test"),
            "rust/test",
            false,
            lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
            &facts_of(&dir, "rust/test"),
        )
        .unwrap_or_else(|problems| panic!("{problems:?}"));
        let kbuild = staged.v2.kbuild().unwrap();
        assert!(kbuild.contains(&format!("{flags} -o $@")), "{kbuild}");
    }
}

#[test]
fn loading_a_feature_derives_its_bindgen_names_from_the_rust_uses() {
    // ffi/bindings.h turns bindgen on; no name is written.
    let dir = rust_fixture("bindgen-derived-names", "");
    append(
        &dir,
        "rust/test/main.rs",
        "// SPDX-License-Identifier: GPL-2.0\nmod ffi;\n",
    );
    append(
        &dir,
        "rust/test/ffi/mod.rs",
        "// SPDX-License-Identifier: GPL-2.0\nmod generated {\n    include!(\"ffi_bindings.rs\");\n}\n\
         pub(crate) fn read() -> i32 {\n    unsafe { generated::x_read(0) }\n}\n",
    );
    append(
        &dir,
        "rust/test/ffi/bindings.h",
        "/* SPDX-License-Identifier: GPL-2.0 */\nint x_read(int cpu);\n",
    );
    let spec = lunar_core::build::feature::load_v2(
        &dir.join("rust/test"),
        "rust/test",
        false,
        lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
        &facts_of(&dir, "rust/test"),
    )
    .unwrap_or_else(|problems| panic!("{problems:?}"));
    let kbuild = spec.v2.kbuild().unwrap();
    assert!(kbuild.contains("--allowlist-function 'x_read'"), "{kbuild}");
}

#[test]
fn object_glue_headers_allowlist_files_and_the_feature_directory_are_checked() {
    let base = "[[object]]\nname = \"mixed\"\nsources = [\"shim.c\", \"main.rs\"]\nwhen = \"enable\"\nglue = true\n";
    let dir = rust_fixture(
        "glue-lists-ok",
        &format!(
            "{base}\n[flags]\nlocal_include_dirs = [\".\"]\n\n[rust]\nbindgen = {{ allowlist_file = [\"ffi/*.h\"] }}\n"
        ),
    );
    append(
        &dir,
        "rust/test/ffi/mod.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    append(
        &dir,
        "rust/test/ffi/bindings.h",
        "/* SPDX-License-Identifier: GPL-2.0 */\nstruct x_state { int a; };\nint x_read(int cpu);\n",
    );
    // The glue comes from the Rust definitions that a feature header declares.
    fs::write(
        dir.join("rust/test/main.rs"),
        "// SPDX-License-Identifier: GPL-2.0\n#[no_mangle]\nstatic mut counts: [u32; 2] = [0; 2];\n#[no_mangle]\nextern \"C\" fn run(_cpu: i32) {}\nfn tick(cpu: i32) {\n    unsafe { c::rust_do_trace_tick(cpu) };\n}\n",
    )
    .unwrap();
    append(
        &dir,
        "rust/test/glue.h",
        "/* SPDX-License-Identifier: GPL-2.0 */\nextern unsigned int counts[2];\nvoid run(int cpu);\nvoid rust_do_trace_tick(int cpu);\n",
    );
    let report = check_dir(&dir);
    assert!(
        !report
            .problems
            .iter()
            .any(|p| matches!(p.code, "E-SRC" | "E-PARSE" | "E-DECL")),
        "{:?}",
        errors(&report)
    );
    // Loading the feature for a build reads the headers into the allowlist.
    let spec = lunar_core::build::feature::load_v2(
        &dir.join("rust/test"),
        "rust/test",
        false,
        lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
        &facts_of(&dir, "rust/test"),
    )
    .unwrap_or_else(|problems| panic!("{problems:?}"));
    let kbuild = spec.v2.kbuild().unwrap();
    assert!(
        kbuild.contains(
            "--allowlist-type 'x_state' --allowlist-function 'x_read|rust_do_trace_tick'"
        ),
        "{kbuild}"
    );

    // The declarations that the glue needs must be single and agree.
    for (file, from, to, code, needle) in [
        (
            "rust/test/glue.h",
            "extern unsigned int counts[2];",
            "extern unsigned int counts[2], spare[2];",
            "E-DECL",
            "split the declaration, one name per statement",
        ),
        (
            "rust/test/ffi/bindings.h",
            "int x_read(int cpu);",
            "int x_read(int cpu);\nextern unsigned int counts[3];",
            "E-DECL",
            "make the declarations the same",
        ),
        (
            "rust/test/glue.h",
            "void rust_do_trace_tick(int cpu);",
            "void rust_do_trace_tock(int cpu);",
            "E-DECL",
            "the trace bridge rust_do_trace_tick of object mixed needs its C prototype",
        ),
        (
            "rust/test/build.toml",
            "\"ffi/*.h\"",
            "\"inc/*.h\"",
            "E-SRC",
            "matches no header",
        ),
        // `glue` is a flag; the old table and its keys are gone.
        (
            "rust/test/build.toml",
            "glue = true",
            "glue = { rust_leaf = \"main.rs\" }",
            "E-PARSE",
            "expected a boolean",
        ),
        (
            "rust/test/build.toml",
            "glue = true",
            "glue = {}",
            "E-PARSE",
            "expected a boolean",
        ),
        (
            "rust/test/build.toml",
            "glue = true",
            "[object.glue]\nheaders = [\"ffi/bindings.h\"]\nc_inline = []\nfragments = []",
            "E-PARSE",
            "expected a boolean",
        ),
        (
            "rust/test/build.toml",
            "glue = true",
            "glue = true\nrust_leaf = \"main.rs\"",
            "E-PARSE",
            "unknown field `rust_leaf`",
        ),
    ] {
        edit(&dir, file, from, to);
        assert_problem(&check_dir(&dir), code, Some("rust/test"), needle);
        edit(&dir, file, to, from);
    }
    // A header that is not UTF-8 text is reported by check and by loading.
    fs::write(dir.join("rust/test/ffi/bindings.h"), [0xff, 0xfe]).unwrap();
    assert_problem(
        &check_dir(&dir),
        "E-SRC",
        Some("rust/test"),
        "is not UTF-8 text; convert it",
    );
    let Err(problems) = lunar_core::build::feature::load_v2(
        &dir.join("rust/test"),
        "rust/test",
        false,
        lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
        &facts_of(&dir, "rust/test"),
    ) else {
        panic!("load_v2 accepts an unreadable header");
    };
    assert!(
        problems
            .iter()
            .any(|p| p.contains("cannot read the allowlist header ffi/bindings.h")),
        "{problems:?}"
    );
    fs::write(
        dir.join("rust/test/ffi/bindings.h"),
        "/* SPDX-License-Identifier: GPL-2.0 */\nstruct x_state { int a; };\nint x_read(int cpu);\n",
    )
    .unwrap();
    // Without a type in the headers and without a golden, the feature is still valid:
    // the build derives its kernel types.
    edit(
        &dir,
        "rust/test/ffi/bindings.h",
        "struct x_state { int a; };",
        "extern int x_limit;",
    );
    assert!(errors(&check_dir(&dir)).is_empty());
    // Written variables or functions, allowlist_file or nothing at all: none is an
    // error before the build derives the kernel types.
    let only_files = "bindgen = { allowlist_file = [\"ffi/*.h\"] }";
    for to in [
        "bindgen = { allowlist_file = [\"ffi/*.h\"], vars = [\"x_limit\"] }",
        "bindgen = { functions = [\"x_read\"] }",
        "bindgen = {}",
    ] {
        edit(&dir, "rust/test/build.toml", only_files, to);
        let report = check_dir(&dir);
        assert!(errors(&report).is_empty(), "{to}: {:?}", errors(&report));
        edit(&dir, "rust/test/build.toml", to, only_files);
    }
    // The kernel types golden names what to generate too, one command per branch.
    let golden = dir.join("rust/test/abi/kernel-types.txt");
    fs::create_dir_all(golden.parent().unwrap()).unwrap();
    let header = format!("# {}\n", lunar_core::kmi::kernel_types::MARKER);
    let rows = "android16-6.12\tbinder_proc\nandroid16-6.12\trq_flags\n";
    fs::write(&golden, format!("{header}{rows}")).unwrap();
    let bare = "bindgen = {}";
    edit(&dir, "rust/test/build.toml", only_files, bare);
    let report = check_dir(&dir);
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
    let spec = lunar_core::build::feature::load_v2(
        &dir.join("rust/test"),
        "rust/test",
        false,
        lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
        &facts_of(&dir, "rust/test"),
    )
    .unwrap_or_else(|problems| panic!("{problems:?}"));
    let kbuild = spec.v2.kbuild().unwrap();
    assert!(
        kbuild.contains("ifeq ($(VERSION).$(PATCHLEVEL),6.12)\ncmd_lunar_feature_bindgen = ")
            && kbuild.contains("--allowlist-type 'binder_proc|rq_flags' --allowlist-function"),
        "{kbuild}"
    );
    // A golden not laid out as bless writes it: no header, rows out of order or twice,
    // a bad branch, no rows.
    for (text, line) in [
        (rows.to_string(), 1),
        (
            format!("{header}android16-6.12\trq_flags\nandroid16-6.12\tbinder_proc\n"),
            3,
        ),
        (format!("{header}{rows}android16-6.12\trq_flags\n"), 4),
        (format!("{header}6.12\tbinder_proc\n"), 2),
        (header.clone(), 1),
    ] {
        fs::write(&golden, &text).unwrap();
        let report = check_dir(&dir);
        assert!(
            report.problems.iter().any(|p| p.code == "E-BINDGEN"
                && p.file == "rust/test/abi/kernel-types.txt"
                && p.line == Some(line)),
            "{text:?}: {:?}",
            report.problems
        );
        // Loading the feature for a build refuses it too.
        assert!(
            lunar_core::build::feature::load_v2(
                &dir.join("rust/test"),
                "rust/test",
                false,
                lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
                &facts_of(&dir, "rust/test"),
            )
            .is_err()
        );
    }
    fs::write(&golden, format!("{header}{rows}")).unwrap();
    // A golden without [rust.bindgen] and without ffi/bindings.h.
    edit(&dir, "rust/test/build.toml", &format!("\n{bare}"), "");
    let bindings = dir.join("rust/test/ffi/bindings.h");
    let renamed = dir.join("rust/test/ffi/x.h");
    fs::rename(&bindings, &renamed).unwrap();
    assert_problem(
        &check_dir(&dir),
        "E-BINDGEN",
        Some("rust/test"),
        "but runs no bindgen (bindgen runs only for a feature with Rust sources and ffi/bindings.h); delete the file",
    );
    fs::rename(&renamed, &bindings).unwrap();
    edit(
        &dir,
        "rust/test/build.toml",
        "\n[rust]\n",
        &format!("\n[rust]\n{bare}\n"),
    );
    // The hand-written list is gone.
    edit(
        &dir,
        "rust/test/build.toml",
        bare,
        "bindgen = { types = [\"binder_proc\"] }",
    );
    assert_problem(
        &check_dir(&dir),
        "E-PARSE",
        Some("rust/test"),
        "rust.bindgen.types is gone; lunar build derives the kernel types into abi/kernel-types.txt",
    );
    edit(
        &dir,
        "rust/test/build.toml",
        "bindgen = { types = [\"binder_proc\"] }",
        only_files,
    );
    fs::remove_file(&golden).unwrap();
    assert!(
        manifest::read_build(&dir.join("rust/test"), &facts_of(&dir, "rust/test"))
            .unwrap()
            .object
            .iter()
            .any(|object| object.get_ref().is_rust())
    );
}

#[test]
fn c_data_exports_of_the_c_sources_are_checked_before_the_build() {
    let base = "[[object]]\nname = \"mixed\"\nsources = [\"main.rs\", \"data.c\"]\nwhen = \"enable\"\n\n[flags]\nnot_built = [\"other.c\"]\n";
    let dir = rust_fixture("c-data-exports", base);
    append(
        &dir,
        "rust/test/main.rs",
        "#[lunar::export]\nfn x_level() -> i32 { 0 }\n",
    );
    let flag = "LUNAR_RUST_EXPORT_VAR_GPL(int, x_flag, 0);\n";
    append(&dir, "rust/test/data.c", flag);
    // A C file that no object builds defines nothing that is exported.
    append(
        &dir,
        "rust/test/other.c",
        "// SPDX-License-Identifier: GPL-2.0\nLUNAR_RUST_EXPORT_VAR(char, x_unbuilt, 0);\n",
    );
    append(
        &dir,
        "rust/test/abi/expected-exports.symvers",
        "0x12345678\tx_flag\t-\tEXPORT_SYMBOL_GPL\t\n",
    );
    let report = check_dir(&dir);
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
    // A C data export pinned to a stock CRC needs the vendor's c-data-export entry, which
    // only the build reads; its gate refuses the pin without one.
    for (to, needle) in [
        (
            "LUNAR_RUST_EXPORT_VAR_GPL(char, x_flag, 0);\n",
            "LUNAR_RUST_EXPORT_VAR x_flag: type char is none of bool, int, uint, long and ulong",
        ),
        (
            "LUNAR_RUST_EXPORT_VAR_GPL(int, x_flag, 0);\nLUNAR_RUST_EXPORT_VAR(int, x_flag, 1);\n",
            "LUNAR_RUST_EXPORT_VAR x_flag: the feature defines it twice",
        ),
        (
            "LUNAR_RUST_EXPORT_VAR_GPL(int, x_other, 0);\n",
            "LUNAR_RUST_EXPORT_VAR x_other is missing from the export golden abi/expected-exports.symvers",
        ),
    ] {
        edit(&dir, "rust/test/data.c", flag, to);
        assert_problem(&check_dir(&dir), "E-RUST", Some("rust/test"), needle);
        edit(&dir, "rust/test/data.c", to, flag);
    }
    // Without native exports the feature declares its C data otherwise.
    edit(
        &dir,
        "rust/test/data.c",
        flag,
        "LUNAR_RUST_EXPORT_VAR_GPL(int, x_other, 0);\n",
    );
    edit(
        &dir,
        "rust/test/main.rs",
        "#[lunar::export]\nfn x_level() -> i32 { 0 }\n",
        "",
    );
    let report = check_dir(&dir);
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
    // The former keys fail the parse with the way to say the same in the source.
    for (key, needle) in [
        (
            "export_c_data = [{ name = \"x_flag\", source = \"data.c\", size = 4 }]",
            "rust.export_c_data is no longer a key: the C data exports of a feature with native exports are the LUNAR_RUST_EXPORT_VAR* definitions of its C sources; delete the key",
        ),
        (
            "export_headers = [\"linux/types.h\"]",
            "rust.export_headers is no longer a key: the Rust root of the exporting object names the headers, in include order, through the Rust runtime; delete the key",
        ),
        (
            "export_ffi_structs = [\"x_state\"]",
            "rust.export_ffi_structs is no longer a key",
        ),
        (
            "export_ffi_typedefs = [\"x_fn_t\"]",
            "rust.export_ffi_typedefs is no longer a key",
        ),
    ] {
        fs::write(
            dir.join("rust/test/build.toml"),
            format!("{base}\n[rust]\n{key}\n"),
        )
        .unwrap();
        assert_problem(&check_dir(&dir), "E-PARSE", Some("rust/test"), needle);
    }
}

/// Puts `sections` before the `[preset]` of core/hooks.
fn hooks_sections(dir: &Path, sections: &str) {
    edit(
        dir,
        "core/hooks/manifest.toml",
        "[preset]\n",
        &format!("{sections}\n[preset]\n"),
    );
}

const LEVEL: &str = "type = \"uint\", perm = 0o644, description = \"The level.\"";

#[test]
fn params_boot_and_stock_have_a_failing_case_each() {
    run_cases(&[
        Case {
            name: "params-enum-values",
            mutate: |d| {
                hooks_sections(
                    d,
                    "[params]\nmode = { type = \"enum\", perm = 0, description = \"m\" }\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "manifest.toml:18 params.mode: an enum needs its values",
        },
        Case {
            name: "params-values-not-enum",
            mutate: |d| {
                hooks_sections(
                    d,
                    &format!("[params]\nlevel = {{ {LEVEL}, values = [\"a\"] }}\n"),
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "params.level: values is only for an enum, not a uint",
        },
        Case {
            name: "params-default-type",
            mutate: |d| {
                hooks_sections(
                    d,
                    &format!("[params]\nlevel = {{ {LEVEL}, default = -1 }}\n"),
                )
            },
            code: "E-TYPE",
            id: Some("core/hooks"),
            needle: "params.level: default -1 does not fit a uint",
        },
        Case {
            name: "params-default-array",
            mutate: |d| {
                hooks_sections(
                    d,
                    &format!("[params]\nlevel = {{ {LEVEL}, array = true, default = 1 }}\n"),
                )
            },
            code: "E-TYPE",
            id: Some("core/hooks"),
            needle: "params.level: default 1 does not fit a uint array",
        },
        Case {
            name: "params-perm",
            mutate: |d| {
                hooks_sections(
                    d,
                    "[params]\nlevel = { type = \"int\", perm = 0o1000, description = \"l\" }\n",
                )
            },
            code: "E-TYPE",
            id: Some("core/hooks"),
            needle: "params.level: perm 512 is not a permission",
        },
        Case {
            name: "params-perm-missing",
            mutate: |d| {
                hooks_sections(
                    d,
                    "[params]\nlevel = { type = \"int\", description = \"l\" }\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "params.level: give the perm the code declares it with",
        },
        Case {
            name: "params-required-default",
            mutate: |d| {
                hooks_sections(
                    d,
                    &format!("[params]\nlevel = {{ {LEVEL}, required = true, default = 1 }}\n"),
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "params.level: a required parameter has no default",
        },
        Case {
            name: "params-name",
            mutate: |d| hooks_sections(d, &format!("[params]\n\"lev-el\" = {{ {LEVEL} }}\n")),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "params.lev-el: a parameter name is a C identifier",
        },
        Case {
            name: "params-object",
            mutate: |d| {
                hooks_sections(
                    d,
                    &format!("[params]\nlevel = {{ {LEVEL}, object = \"nope\" }}\n"),
                )
            },
            code: "E-REF",
            id: Some("core/hooks"),
            needle: "params.level: object \"nope\" is not an object of build.toml (objects: lunar_hooks)",
        },
        Case {
            name: "params-object-needed",
            mutate: |d| {
                hooks_sections(d, &format!("[params]\nlevel = {{ {LEVEL} }}\n"));
                edit(
                    d,
                    "core/hooks/build.toml",
                    "object = [\n",
                    "object = [\n  { name = \"other\", sources = [\"lunar_hooks.c\"], when = \"enable\" },\n",
                );
            },
            code: "E-REF",
            id: Some("core/hooks"),
            needle: "params.level: the feature builds 2 objects; name the one with the parameter in object",
        },
        Case {
            name: "params-and-module-param",
            mutate: |d| {
                hooks_sections(
                    d,
                    &format!(
                        "[abi]\nmodule_param = [\"level\"]\n\n[params]\nlevel = {{ {LEVEL} }}\n"
                    ),
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "[abi] module_param and [params] cannot both be written",
        },
        Case {
            name: "module-param-deprecated",
            mutate: |d| {
                hooks_sections(d, "[abi]\nmodule_param = [\"level\"]\n");
                append(
                    d,
                    "core/hooks/lunar_hooks.c",
                    "module_param(level, uint, 0644);\nMODULE_PARM_DESC(level, \"Set the level.\");\n",
                );
            },
            code: "E-PARAM",
            id: Some("core/hooks"),
            needle: "[abi] module_param is deprecated: remove it",
        },
        Case {
            name: "boot-cmdline-one",
            mutate: |d| hooks_sections(d, "[boot]\ncmdline = { size = { min = 1, max = 2 } }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.cmdline.size: write exactly one of min, max, equals and present",
        },
        Case {
            name: "boot-cmdline-present-false",
            mutate: |d| hooks_sections(d, "[boot]\ncmdline = { quiet = { present = false } }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.cmdline.quiet: present = false is not a requirement",
        },
        Case {
            name: "boot-cmdline-key",
            mutate: |d| hooks_sections(d, "[boot]\ncmdline = { \"a b\" = { present = true } }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.cmdline: \"a b\" is not a command line parameter name",
        },
        Case {
            name: "boot-dt-empty",
            mutate: |d| hooks_sections(d, "[boot]\ndt_compatible = {}\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.dt_compatible: list compatible strings in all, any or not",
        },
        Case {
            name: "boot-dt-twice",
            mutate: |d| {
                hooks_sections(
                    d,
                    "[boot]\ndt_compatible = { any = [\"qcom,epss\"], not = [\"qcom,epss\"] }\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.dt_compatible lists \"qcom,epss\" more than once",
        },
        Case {
            name: "boot-stock-branches",
            mutate: |d| hooks_sections(d, "[boot]\nstock_branches = [\"6.1\"]\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.stock_branches entry \"6.1\" is not a KMI branch",
        },
        Case {
            name: "boot-stock-os",
            mutate: |d| hooks_sections(d, "[boot]\nstock_os = [\"hyperos3\"]\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.stock_os entry \"hyperos3\" must be <brand>/<os>",
        },
        Case {
            name: "boot-unknown-key",
            mutate: |d| hooks_sections(d, "[boot]\nprobes = []\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "unknown field `probes`",
        },
        Case {
            name: "boot-binds-none-and-ids",
            mutate: |d| {
                hooks_sections(
                    d,
                    "[boot]\nbinds = { none = \"reads only\", of = [\"a,b\"] }\n",
                )
            },
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.binds: none cannot be written together with of, i2c or spi",
        },
        Case {
            name: "boot-binds-empty",
            mutate: |d| hooks_sections(d, "[boot]\nbinds = { of = [] }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.binds: list the probed device IDs in of, i2c or spi",
        },
        Case {
            name: "boot-binds-none-empty",
            mutate: |d| hooks_sections(d, "[boot]\nbinds = { none = \" \" }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.binds.none: give the reason",
        },
        Case {
            name: "boot-binds-id",
            mutate: |d| hooks_sections(d, "[boot]\nbinds = { i2c = [\"a b\"] }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.binds.i2c: \"a b\" is not a device ID",
        },
        Case {
            name: "boot-binds-twice",
            mutate: |d| hooks_sections(d, "[boot]\nbinds = { spi = [\"x\", \"x\"] }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "boot.binds.spi lists \"x\" more than once",
        },
        Case {
            name: "boot-binds-unknown-bus",
            mutate: |d| hooks_sections(d, "[boot]\nbinds = { usb = [\"x\"] }\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "unknown field `usb`",
        },
        Case {
            name: "stock-uses-name",
            mutate: |d| hooks_sections(d, "[stock]\nuses = [\"a.ko\"]\n"),
            code: "E-REL",
            id: Some("core/hooks"),
            needle: "stock.uses entry \"a.ko\" must consist of letters, digits, '_' and '-'",
        },
        Case {
            name: "stock-uses-replaced",
            mutate: |d| hooks_sections(d, "[stock]\nreplaces = [\"hwid\"]\nuses = [\"hwid\"]\n"),
            code: "E-STOCK-PROVIDER",
            id: Some("core/hooks"),
            needle: "stock.uses names hwid, which the feature replaces: its exports are gone once the feature is loaded",
        },
        Case {
            name: "stock-uses-twice",
            mutate: |d| hooks_sections(d, "[stock]\nuses = [\"hwid\", \"hwid\"]\n"),
            code: "E-REL",
            id: Some("core/hooks"),
            needle: "stock.uses lists \"hwid\" more than once",
        },
        Case {
            name: "stock-replaces-name",
            mutate: |d| hooks_sections(d, "[stock]\nreplaces = [\"a.ko\"]\n"),
            code: "E-REL",
            id: Some("core/hooks"),
            needle: "stock.replaces entry \"a.ko\" must consist of letters, digits, '_' and '-'",
        },
        Case {
            name: "stock-replaces-type",
            mutate: |d| hooks_sections(d, "[stock]\nreplaces = \"lunar_hooks\"\n"),
            code: "E-PARSE",
            id: Some("core/hooks"),
            needle: "core/hooks/manifest.toml",
        },
        Case {
            name: "stock-replaces-false",
            mutate: |d| hooks_sections(d, "[stock]\nreplaces = false\n"),
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "`stock.replaces = false` is the default; remove it",
        },
        Case {
            name: "stock-replaces-empty",
            mutate: |d| hooks_sections(d, "[stock]\nreplaces = []\n"),
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "`stock.replaces = []` is the default; remove it",
        },
        Case {
            name: "stock-replaces-own-any-order",
            mutate: |d| {
                edit(
                    d,
                    "drivers/block/zram/tiered/manifest.toml",
                    "replaces = true",
                    "replaces = [\"zram\", \"zsmalloc\"]",
                )
            },
            code: "W-REDUNDANT",
            id: Some("drivers/block/zram/tiered"),
            needle: "`stock.replaces` lists the modules the feature builds (zsmalloc, zram); write `replaces = true`",
        },
        Case {
            name: "stock-replaces-own",
            mutate: |d| hooks_sections(d, "[stock]\nreplaces = [\"lunar_hooks\"]\n"),
            code: "W-REDUNDANT",
            id: Some("core/hooks"),
            needle: "`stock.replaces` lists the modules the feature builds (lunar_hooks); write `replaces = true`",
        },
    ]);
}

#[test]
fn well_formed_params_and_boot_check_clean() {
    let dir = copy("params-clean");
    hooks_sections(
        &dir,
        "[boot]\ncmdline = { android_arch_task_struct_size = { min = 720 }, quiet = { present = true } }\ndt_compatible = { any = [\"qcom,epss\", \"qcom,cpufreq-hw\"] }\nstock_branches = [\"android14-6.1\"]\nstock_os = [\"xiaomi/hyperos3\"]\n\n[params]\nlevel = { description = \"The level.\" }\nmode = { type = \"enum\", values = [\"a\", \"b\"], description = \"m\" }\nlist = { array = true, default = [1, -2], description = \"l\" }\nname = { required = true, description = \"n\" }\n",
    );
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "static unsigned int level = 3;\nmodule_param(level, uint, 0644);\nstatic char *mode = \"a\";\nmodule_param(mode, charp, 0);\nstatic int list[2];\nmodule_param_array(list, int, NULL, 0);\nstatic char *name;\nmodule_param(name, charp, 0444);\n",
    );
    append(
        &dir,
        "core/hooks/abi/surface.txt",
        "# @generated by lunar. Do not edit; run \"lunar vendor bless\" to regenerate.\nparam\tlevel\t0644\nparam\tlist\t0000\nparam\tmode\t0000\nparam\tname\t0444\n",
    );
    let report = check_dir(&dir);
    let hooks: Vec<_> = report
        .problems
        .iter()
        .filter(|p| p.feature.as_deref() == Some("core/hooks"))
        .collect();
    assert!(hooks.is_empty(), "{hooks:?}");
}

#[test]
fn a_macro_that_wraps_module_param_is_not_a_parameter() {
    let dir = copy("abi-define");
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "/* \u{2014} */\n#define HOOKS_PARAM(name, perm) \\\n\tmodule_param(name, int, perm)\n",
    );
    let report = check_dir(&dir);
    assert!(
        report.parsed["core/hooks"]
            .manifest
            .as_ref()
            .unwrap()
            .params
            .is_empty()
    );
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "HOOKS_PARAM(level, 0644);\nmodule_param(depth, int, 0);\n",
    );
    let report = check_dir(&dir);
    let params = &report.parsed["core/hooks"]
        .manifest
        .as_ref()
        .unwrap()
        .params;
    assert_eq!(
        params.keys().map(String::as_str).collect::<Vec<_>>(),
        ["depth"]
    );
}

#[test]
fn rust_sources_get_w_abi_until_the_golden_declares_the_kind() {
    let dir = rust_fixture(
        "w-abi-rust",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    append(
        &dir,
        "rust/test/main.rs",
        "fn init() {\n    let _ = KObj::new(c\"rt\", Parent::Kernel);\n}\n",
    );
    let report = check_dir(&dir);
    assert_problem(
        &report,
        "W-ABI",
        Some("rust/test"),
        "rust/test/main.rs:3 the sources use KObj::new but abi/surface.txt or [abi] sysfs is empty",
    );
    append(
        &dir,
        "rust/test/abi/surface.txt",
        "# @generated by lunar. Do not edit; run \"lunar vendor bless\" to regenerate.\nsysfs\tkernel/rt/\t-\n",
    );
    let report = check_dir(&dir);
    assert!(
        !report
            .problems
            .iter()
            .any(|p| p.code == "W-ABI" || p.code == "E-ABI"),
        "{:?}",
        report.problems
    );
}

/// The `W-ABI` problems of a check of `dir`, as text.
fn w_abi(dir: &Path) -> Vec<String> {
    check_dir(dir)
        .problems
        .iter()
        .filter(|p| p.code == "W-ABI")
        .map(|p| p.to_string())
        .collect()
}

#[test]
fn the_lunar_crate_is_exempt_from_w_abi_in_its_rust_sources_only() {
    let dir = rust_fixture(
        "w-abi-lunar-crate",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    // The wrappers themselves: no W-ABI for the provider of the Rust runtime.
    append(
        &dir,
        "rust/lunar/src/sysfs.rs",
        "// SPDX-License-Identifier: GPL-2.0\npub fn f() { let _ = KObj::new(name, parent); }\n",
    );
    let w_abi_with_runtime = |dir: &Path| -> Vec<String> {
        check_with_runtime(dir)
            .problems
            .iter()
            .filter(|p| p.code == "W-ABI")
            .map(|p| p.to_string())
            .collect()
    };
    assert_eq!(w_abi_with_runtime(&dir), Vec::<String>::new());
    // Without a runtime rust/lunar is a feature like any other.
    assert_eq!(
        w_abi(&dir),
        [
            "W-ABI error rust/lunar/src/sysfs.rs:2 the sources use KObj::new but abi/surface.txt or [abi] sysfs is empty"
        ]
    );
    append(
        &dir,
        "rust/lunar/csrc/proc.c",
        "// SPDX-License-Identifier: GPL-2.0\nproc_create(variable, 0, NULL, NULL);\n",
    );
    let found = w_abi_with_runtime(&dir);
    assert!(
        found.len() == 1
            && found[0].contains("rust/lunar/csrc/proc.c:2 the sources use proc_create"),
        "{found:?}"
    );
}

#[test]
fn a_rust_ioctl_handler_needs_an_ioctl_line_or_entry() {
    let dir = rust_fixture(
        "w-abi-rust-ioctl",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    // A handler that hands the command to a registry has no numbers of its own.
    append(
        &dir,
        "rust/test/main.rs",
        "fn perf_ioctl(cmd: u32) -> i32 {\n    TABLE.call(cmd)\n}\n",
    );
    assert_eq!(w_abi(&dir), Vec::<String>::new());
    append(
        &dir,
        "rust/test/main.rs",
        "fn fbt_ioctl(cmd: u32) -> i32 {\n    TABLE.call(cmd.wrapping_sub(BASE))\n}\n",
    );
    let found = w_abi(&dir);
    assert!(
        found.len() == 1
            && found[0].contains(
                "rust/test/main.rs:5 the sources use a Rust ioctl handler but abi/surface.txt or [abi] ioctl is empty"
            ),
        "{found:?}"
    );
    append(&dir, "rust/test/main.rs", "const SET: u32 = 0x4004_7801;\n");
    append(
        &dir,
        "rust/test/manifest.toml",
        "[abi]\nioctl = [{ name = \"SET\", on = \"/dev/perf\", value = \"0x40047801\" }]\n",
    );
    assert_eq!(w_abi(&dir), Vec::<String>::new());
}

#[test]
fn a_sysctl_line_does_not_declare_proc_nodes() {
    let dir = rust_fixture(
        "w-abi-sysctl-proc",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    append(
        &dir,
        "rust/test/main.rs",
        "fn init(name: &CStr) {\n    let _ = procfs::Dir::new(name);\n}\n",
    );
    append(
        &dir,
        "rust/test/abi/surface.txt",
        "# @generated by lunar. Do not edit; run \"lunar vendor bless\" to regenerate.\nsysctl\tlunar/test/\t-\n",
    );
    let found = w_abi(&dir);
    assert!(
        found.len() == 1
            && found[0]
                .contains("the sources use procfs:: but abi/surface.txt or [abi] proc is empty"),
        "{found:?}"
    );
}

/// core/hooks with `[params]` and a source that declares `declarations`.
fn hooks_params(dir: &Path, params: &str, declarations: &str) {
    hooks_sections(dir, &format!("[params]\n{params}"));
    append(dir, "core/hooks/lunar_hooks.c", declarations);
}

#[test]
fn a_prefixed_rust_param_has_an_implicit_entry_owned_by_its_crate() {
    let dir = rust_fixture(
        "implicit-param-glue",
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    append(&dir, "rust/test/main.rs", "mod parameters;\n");
    append(
        &dir,
        "rust/test/parameters.rs",
        "lunar::params! { LIMIT: i32 { prefix: override_x, perm: root_read, description: \"Set the limit.\" }, }\n",
    );
    let index = support::index(&dir);
    let parsed = manifest::parse_indexed(&index, &index.features["rust/test"]).unwrap();
    let manifest = parsed.manifest.unwrap();
    let param = manifest.params["limit"].get_ref();
    assert_eq!(param.object.as_deref(), Some("x"));
    assert_eq!(param.description.as_deref(), Some("Set the limit."));
}

#[test]
fn implicit_callback_params_need_a_type() {
    let dir = copy("implicit-param-needs-type");
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "module_param_cb(depth, &depth_ops, &hooks_depth, 0);\nMODULE_PARM_DESC(depth, \"Set the depth.\");\n",
    );
    assert_problem(
        &check_dir(&dir),
        "E-PARAM",
        Some("core/hooks"),
        "core/hooks/lunar_hooks.c:3 params.depth: the sources do not give one type. Write an entry in [params] with type",
    );
}

#[test]
fn implicit_params_need_a_description() {
    let dir = copy("implicit-param-needs-description");
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "static int depth;\nmodule_param(depth, int, 0);\n",
    );
    append(
        &dir,
        "core/hooks/params.rs",
        "lunar::params! { LEVEL: u32 { name: rust_level }, }\n",
    );
    let report = check_dir(&dir);
    for site in [
        "core/hooks/lunar_hooks.c:4 params.depth",
        "core/hooks/params.rs:1 params.rust_level",
    ] {
        assert_problem(
            &report,
            "E-PARAM",
            Some("core/hooks"),
            &format!(
                "{site}: add MODULE_PARM_DESC or a Rust parameter description in the source, or write description in [params]"
            ),
        );
    }
}

#[test]
fn implicit_array_params_need_the_array_field() {
    let dir = copy("implicit-param-needs-array");
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "module_param_array(depth, int, NULL, 0);\nMODULE_PARM_DESC(depth, \"List depths.\");\n",
    );
    assert_problem(
        &check_dir(&dir),
        "E-PARAM",
        Some("core/hooks"),
        "core/hooks/lunar_hooks.c:3 params.depth: array = false, but core/hooks/lunar_hooks.c:3 declares it with module_param_array. Write array = true in [params]",
    );
}

#[test]
fn params_are_checked_against_the_declarations_of_the_sources() {
    run_cases(&[
        Case {
            name: "param-not-declared",
            mutate: |d| {
                hooks_params(
                    d,
                    &format!("level = {{ {LEVEL} }}\ngone = {{ {LEVEL} }}\n"),
                    "module_param(level, uint, 0644);\n",
                )
            },
            code: "E-PARAM",
            id: Some("core/hooks"),
            needle: "params.gone: no source declares it",
        },
        Case {
            name: "param-perm",
            mutate: |d| {
                hooks_params(
                    d,
                    &format!("level = {{ {LEVEL} }}\n"),
                    "module_param(level, uint, 0444);\n",
                )
            },
            code: "E-DERIVED",
            id: Some("core/hooks"),
            needle: "`params.level.perm` is 0o644, but core/hooks/lunar_hooks.c:3 gives 0o444",
        },
        Case {
            name: "param-perm-unread",
            mutate: |d| {
                hooks_params(
                    d,
                    &format!("level = {{ {LEVEL} }}\n"),
                    "module_param(level, uint, S_IRUGO | S_IWUSR);\n",
                )
            },
            code: "E-PARAM",
            id: Some("core/hooks"),
            needle: "params.level: the perm S_IRUGO | S_IWUSR of core/hooks/lunar_hooks.c:3 is not a number",
        },
        Case {
            name: "param-type",
            mutate: |d| {
                hooks_params(
                    d,
                    &format!("level = {{ {LEVEL} }}\n"),
                    "module_param(level, bool, 0644);\n",
                )
            },
            code: "E-DERIVED",
            id: Some("core/hooks"),
            needle: "`params.level.type` is uint, but core/hooks/lunar_hooks.c:3 gives bool",
        },
        Case {
            name: "param-array",
            mutate: |d| {
                hooks_params(
                    d,
                    &format!("level = {{ {LEVEL} }}\n"),
                    "module_param_array(level, uint, NULL, 0644);\n",
                )
            },
            code: "E-PARAM",
            id: Some("core/hooks"),
            needle: "params.level: array = false, but core/hooks/lunar_hooks.c:3 declares it with module_param_array",
        },
    ]);
}

/// core/hooks with a second object, lunar_hooks_extra, whose source
/// declares `extra`, and `[params]` = `params`.
fn hooks_two_objects(dir: &Path, params: &str, declarations: &str, extra: &str) {
    edit(
        dir,
        "core/hooks/build.toml",
        "    when = \"enable\",\n  },\n]",
        "    when = \"enable\",\n  },\n  {\n    name = \"lunar_hooks_extra\",\n    sources = [\n      \"lunar_hooks_extra.c\",\n    ],\n    when = \"enable\",\n  },\n]",
    );
    append(
        dir,
        "core/hooks/lunar_hooks_extra.c",
        &format!("// SPDX-License-Identifier: GPL-2.0\n/* Second module. */\n{extra}"),
    );
    if params.is_empty() {
        append(dir, "core/hooks/lunar_hooks.c", declarations);
    } else {
        hooks_params(dir, params, declarations);
    }
}

fn hooks_param_problems(report: &CheckReport, code: &str) -> Vec<String> {
    report
        .problems
        .iter()
        .filter(|p| p.code == code && p.feature.as_deref() == Some("core/hooks"))
        .map(|p| p.to_string())
        .collect()
}

#[test]
fn a_params_entry_with_object_is_compared_with_that_objects_declarations() {
    // lunar_hooks.c sorts first and agrees; the object named is the other.
    let dir = copy("param-object-other");
    hooks_two_objects(
        &dir,
        &format!("level = {{ {LEVEL}, object = \"lunar_hooks_extra\" }}\n"),
        "module_param(level, uint, 0644);\n",
        "module_param(level, uint, 0444);\n",
    );
    let report = check_dir(&dir);
    assert_problem(
        &report,
        "E-DERIVED",
        Some("core/hooks"),
        "`params.level.perm` is 0o644, but core/hooks/lunar_hooks_extra.c:3 gives 0o444",
    );
    // The same name in the object not named is another module's parameter.
    let dir = copy("param-object-own");
    hooks_two_objects(
        &dir,
        &format!("level = {{ {LEVEL}, object = \"lunar_hooks\" }}\n"),
        "module_param(level, uint, 0644);\n",
        "module_param(level, uint, 0444);\n",
    );
    let report = check_dir(&dir);
    assert_eq!(
        hooks_param_problems(&report, "E-PARAM"),
        Vec::<String>::new()
    );
    // Declared only by the object not named.
    let dir = copy("param-object-missing");
    hooks_two_objects(
        &dir,
        &format!("level = {{ {LEVEL}, object = \"lunar_hooks\" }}\n"),
        "",
        "module_param(level, uint, 0644);\n",
    );
    let report = check_dir(&dir);
    assert_problem(
        &report,
        "E-PARAM",
        Some("core/hooks"),
        "params.level: no source declares it",
    );
}

#[test]
fn a_params_entry_without_object_is_compared_with_every_declaration() {
    let dir = copy("param-every-declaration");
    hooks_params(
        &dir,
        &format!("level = {{ {LEVEL} }}\n"),
        "#ifdef CONFIG_X\nmodule_param(level, uint, 0644);\n#else\nmodule_param(level, uint, 0444);\n#endif\n",
    );
    let report = check_dir(&dir);
    assert_eq!(
        hooks_param_problems(&report, "E-PARAM"),
        vec!["E-PARAM error core/hooks/manifest.toml:18 params.level: perm 0o644, but core/hooks/lunar_hooks.c:6 declares 0o444".to_string()]
    );
}

#[test]
fn an_implicit_param_declared_in_two_objects_needs_an_object() {
    let dir = copy("implicit-param-object");
    let declarations =
        "module_param(level, uint, 0);\nMODULE_PARM_DESC(level, \"Set the level.\");\n";
    hooks_two_objects(&dir, "", declarations, declarations);
    assert_problem(
        &check_dir(&dir),
        "E-PARAM",
        Some("core/hooks"),
        "core/hooks/lunar_hooks.c:3 params.level: the feature builds 2 objects. Write an entry in [params] with object",
    );
}

#[test]
fn a_declared_param_with_an_empty_entry_is_redundant() {
    let dir = copy("empty-param-entry");
    hooks_params(
        &dir,
        "flag = {}\nother = { required = false }\ngone = {}\n",
        "module_param(flag, bool, 0);\nMODULE_PARM_DESC(flag, \"Set the flag.\");\nmodule_param(other, int, 0);\nMODULE_PARM_DESC(other, \"Set the other value.\");\n",
    );
    let report = check_dir(&dir);
    assert_eq!(
        hooks_param_problems(&report, "W-REDUNDANT"),
        [
            "W-REDUNDANT error core/hooks/manifest.toml:18 leave the empty `params.flag` entry out because the sources already declare it"
        ],
    );
    assert_problem(
        &report,
        "E-PARAM",
        Some("core/hooks"),
        "params.gone: no source declares it",
    );
}

#[test]
fn module_params_are_reviewed_in_the_abi_surface() {
    let dir = copy("param-abi-surface");
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "static int depth;\nmodule_param(depth, int, 0);\nMODULE_PARM_DESC(depth, \"Set the depth.\");\n",
    );
    let report = check_dir(&dir);
    assert!(hooks_param_problems(&report, "W-ABI").is_empty());
    assert!(hooks_param_problems(&report, "E-PARAM").is_empty());
    assert!(!hooks_param_problems(&report, "E-ABI").is_empty());
}

#[test]
fn parameters_declared_in_an_inc_file_count() {
    let dir = copy("param-inc");
    hooks_sections(&dir, "[params]\nlevel = { description = \"The level.\" }\n");
    append(
        &dir,
        "core/hooks/lunar_hooks_params.inc",
        "module_param(level, uint, 0644);\n",
    );
    append(
        &dir,
        "core/hooks/lunar_hooks.c",
        "#include \"lunar_hooks_params.inc\"\n",
    );
    let report = check_dir(&dir);
    assert!(
        !report.problems.iter().any(|p| p.code == "E-PARAM"),
        "{:?}",
        report.problems
    );
}

/// Moves the fixture's `mm/thp_compact` to `hw/thp_compact`, a hardware
/// driver directory.
fn with_hw(name: &str) -> PathBuf {
    let dir = copy(name);
    fs::create_dir_all(dir.join("hw")).unwrap();
    fs::rename(dir.join("mm/thp_compact"), dir.join("hw/thp_compact")).unwrap();
    append(&dir, "hw/subsystem.toml", "title = \"Hardware drivers\"\n");
    dir
}

fn codes_of(report: &CheckReport, code: &str) -> Vec<String> {
    report
        .problems
        .iter()
        .filter(|p| p.code == code)
        .map(|p| format!("{} {p}", p.feature.as_deref().unwrap_or("-")))
        .collect()
}

#[test]
fn binds_outside_hw_are_reported_without_a_hw_directory_too() {
    // The placement rules do not depend on the vendor having a hw/ directory.
    let dir = copy("binds-no-hw");
    assert!(!dir.join("hw").exists());
    hooks_sections(
        &dir,
        "[boot]\nbinds = { of = [\"mdm,gpio-demo\"], i2c = [\"demo\"], spi = [\"demo\"] }\n",
    );
    let report = check_dir(&dir);
    let found = codes_of(&report, "E-HW-BINDS");
    assert!(
        matches!(&found[..], [one] if one.starts_with("core/hooks E-HW-BINDS error core/hooks/manifest.toml:")
            && one.ends_with("core/hooks writes [boot] binds outside a hw/ directory; move the driver into the hw/ directory of its vendor, or drop binds if it is not a driver")),
        "{found:?}"
    );
    let hooks: Vec<String> = report
        .problems
        .iter()
        .filter(|p| {
            p.feature.as_deref() == Some("core/hooks")
                && p.level == Level::Error
                && p.code != "E-HW-BINDS"
        })
        .map(ToString::to_string)
        .collect();
    assert!(hooks.is_empty(), "{hooks:?}");
}

#[test]
fn a_hw_driver_needs_binds_and_only_a_hw_driver_has_them() {
    let dir = with_hw("binds-hw");
    let report = check_dir(&dir);
    assert_eq!(
        codes_of(&report, "E-HW-BINDS"),
        [
            "hw/thp_compact E-HW-BINDS error hw/thp_compact/manifest.toml hw/thp_compact is a hardware driver under hw/ but has no [boot] binds; list the device IDs it probes, or write binds = { none = \"<reason>\" }"
        ]
    );
    hooks_sections(&dir, "[boot]\nbinds = { none = \"Probes nothing.\" }\n");
    edit(
        &dir,
        "hw/thp_compact/manifest.toml",
        "[preset]\n",
        "[boot]\nbinds = { of = [\"mdm,demo\"] }\n\n[preset]\n",
    );
    let report = check_dir(&dir);
    let found = codes_of(&report, "E-HW-BINDS");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("core/hooks E-HW-BINDS error core/hooks/manifest.toml:")
            && found[0].ends_with("core/hooks writes [boot] binds outside a hw/ directory; move the driver into the hw/ directory of its vendor, or drop binds if it is not a driver"),
        "{found:?}"
    );
    assert!(
        report
            .problems
            .iter()
            .all(|p| p.code != "E-HW-BINDS" || p.level == Level::Error)
    );
}

#[test]
fn a_crowded_misc_directory_gets_one_note() {
    let dir = copy("misc-crowded");
    for i in 1..=5 {
        copy_dir(&dir.join("core/info"), &dir.join(format!("misc/m{i}")));
    }
    assert!(codes_of(&check_dir(&dir), "N-MISC-CROWDED").is_empty());
    copy_dir(&dir.join("core/info"), &dir.join("misc/m6"));
    // A deeper directory that only mentions misc/ does not count.
    copy_dir(&dir.join("core/info"), &dir.join("core/misc/m7"));
    let report = check_dir(&dir);
    assert_eq!(
        codes_of(&report, "N-MISC-CROWDED"),
        [
            "- N-MISC-CROWDED note misc misc holds 6 features, more than 5: misc/ is for features that fit no category; move three or more of one kind into a new category"
        ]
    );
}

#[test]
fn subsystem_toml_may_leave_out_the_title() {
    let dir = copy("subsystem-title");
    fs::write(dir.join("core/subsystem.toml"), "description = \"Base.\"\n").unwrap();
    fs::write(dir.join("mm/subsystem.toml"), "title = \"Memory\"\n").unwrap();
    let report = check_dir(&dir);
    assert!(
        report
            .problems
            .iter()
            .all(|p| !p.file.ends_with("subsystem.toml")),
        "{:?}",
        report.problems
    );
    let list = lunar_core::build::vendor::list(&dir).unwrap();
    let title = |d: &str| {
        list.subsystems
            .iter()
            .find(|s| s.dir == d)
            .and_then(|s| s.title.clone())
    };
    assert_eq!(title("core").as_deref(), Some("core"));
    assert_eq!(title("mm").as_deref(), Some("Memory"));
}

/// The source facts of the feature `id` of the vendor tree `vendor`.
fn facts_of(vendor: &Path, id: &str) -> std::sync::Arc<lunar_core::build::facts::FeatureFacts> {
    let index = support::index(vendor);
    let mut facts = lunar_core::build::facts::by_id(&index).unwrap();
    facts.remove(id).unwrap()
}

/// A tree with the Rust host `rust/test` (object `x`, [`rust_fixture`]) and
/// the contributor `rust/qos`, whose `build.toml` is `build`, with the
/// crate root `main.rs` and `child.rs`.
fn rust_contribution_fixture(name: &str, build: &str) -> PathBuf {
    let dir = rust_fixture(
        name,
        "[[object]]\nname = \"x\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    append(
        &dir,
        "rust/test/config.toml",
        "[oem_hooks]\ntype = \"bool\"\n",
    );
    append(
        &dir,
        "rust/qos/manifest.toml",
        "name = \"Rust contribution\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n",
    );
    append(&dir, "rust/qos/config.toml", "[enable]\n");
    append(
        &dir,
        "rust/qos/README.md",
        "# Rust contribution\n\nImplement the host hooks in Rust.\n",
    );
    append(&dir, "rust/qos/build.toml", build);
    for file in ["main.rs", "child.rs"] {
        append(
            &dir,
            &format!("rust/qos/{file}"),
            "// SPDX-License-Identifier: GPL-2.0\n",
        );
    }
    dir
}

/// Checks the tree `dir` with the source facts of the contributor `id`
/// complete and empty but for what `edit` sets: the plugin never read
/// these sources. The other features take the recorded facts.
fn check_contributor_facts(
    dir: &Path,
    id: &str,
    edit: impl FnOnce(&mut lunar_plugin_api::scan::ScanFacts),
) -> CheckReport {
    use lunar_core::build::facts::{FactState, FeatureFacts};
    use lunar_core::build::index::BUILD_FILE;
    use lunar_core::plugin::scan_facts;
    let mut index = support::recorded::unrecorded(|| support::index(dir));
    let feature = index.features.get_mut(id).unwrap();
    let spec = scan_facts::unit_spec(
        id,
        &feature.paths,
        feature.texts.get(BUILD_FILE).map(String::as_str),
    );
    let unit = lunar_plugin_api::scan::ScanUnit {
        id: id.to_string(),
        files: feature.paths.clone(),
        rust_roots: spec
            .as_ref()
            .map(scan_facts::rust_roots)
            .unwrap_or_default(),
        ..Default::default()
    };
    let mut facts = scan_facts::empty_facts(&unit);
    edit(&mut facts);
    feature.facts = FactState::ready(FeatureFacts::of_answer(
        &facts,
        &std::collections::BTreeMap::new(),
    ));
    manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap()
}

/// A change to the facts of one feature.
type FactsEdit = dyn Fn(&mut lunar_plugin_api::scan::ScanFacts);

#[test]
fn a_contributor_compiles_one_rust_crate_into_a_rust_host() {
    use lunar_plugin_api::scan::{
        Declared, ExportItem, Fact, ModuleFile, ModuleName, ParamFile, Parsed, TraceFile,
        TraceParse,
    };
    const QOS: &str = "rust/qos";
    const ENTRY: &str = "contribute = [\n  {\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"main.rs\"],\n    when = \"enable\",\n  },\n]\n";
    let none = |_: &mut lunar_plugin_api::scan::ScanFacts| {};
    for (name, build) in [
        ("rust-contrib-plain", ENTRY.to_string()),
        (
            "rust-contrib-glue",
            ENTRY.replace("object = \"x\",", "object = \"x\",\n    glue = true,"),
        ),
    ] {
        let dir = rust_contribution_fixture(name, &build);
        let report = check_contributor_facts(&dir, QOS, none);
        assert!(errors(&report).is_empty(), "{name}: {:?}", errors(&report));
    }
    // Each rule of the entry and of the crate.
    let with = |name: &str, from: &str, to: &str, files: &[(&str, &str)]| {
        let dir = rust_contribution_fixture(name, &ENTRY.replace(from, to));
        for (file, text) in files {
            append(&dir, file, text);
        }
        dir
    };
    let c_entry = "\n  {\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"hook.c\"],\n    when = \"enable\",\n  },\n]\n";
    let hook = ("rust/qos/hook.c", "// SPDX-License-Identifier: GPL-2.0\n");
    let cases: &[(&str, PathBuf, &str, &str)] = &[
        (
            "root-name",
            with(
                "rust-contrib-root-name",
                "[\"main.rs\"]",
                "[\"child.rs\"]",
                &[],
            ),
            "E-LAYOUT",
            "a Rust entry lists exactly [\"main.rs\"], the crate root",
        ),
        (
            "mixed",
            with(
                "rust-contrib-mixed",
                "[\"main.rs\"]",
                "[\"main.rs\", \"hook.c\"]",
                &[hook],
            ),
            "E-LAYOUT",
            "a Rust entry lists exactly [\"main.rs\"], the crate root",
        ),
        (
            "two-roots",
            with(
                "rust-contrib-two-roots",
                "  },\n]\n",
                "  },\n  {\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"child.rs\"],\n    when = \"enable\",\n  },\n]\n",
                &[],
            ),
            "E-LAYOUT",
            "a contributor has at most one Rust entry",
        ),
        (
            "c-glue",
            with(
                "rust-contrib-c-glue",
                "\n]\n",
                &c_entry.replace("object = \"x\",", "object = \"x\",\n    glue = true,"),
                &[hook],
            ),
            "E-RUST",
            "glue = true needs the Rust entry",
        ),
        (
            "cflags",
            with(
                "rust-contrib-cflags",
                "when = \"enable\",",
                "when = \"enable\",\n    cflags = [\"-DX\"],",
                &[],
            ),
            "E-RUST",
            "per-file cflags/local_include_dirs apply to Rust source main.rs",
        ),
        (
            "rust-table",
            with("rust-contrib-rust-table", "\n]\n", "\n]\n\n[rust]\n", &[]),
            "E-PARSE",
            "a contributing feature must not have [rust]",
        ),
        (
            "bindgen",
            with(
                "rust-contrib-bindgen",
                "",
                "",
                &[(
                    "rust/qos/ffi/bindings.h",
                    "/* SPDX-License-Identifier: GPL-2.0 */\n",
                )],
            ),
            "E-RUST",
            "a contributor runs no bindgen, and ffi/bindings.h is a bindgen input",
        ),
    ];
    // The name says which rule; the fixture directory carries it too.
    for (_, dir, code, needle) in cases {
        let report = check_contributor_facts(dir, QOS, none);
        assert_problem(&report, code, Some(QOS), needle);
    }
    // What the crate holds, from the facts.
    let dir = rust_contribution_fixture("rust-contrib-facts", ENTRY);
    let fact_cases: Vec<(&str, &str, Box<FactsEdit>)> = vec![
        (
            "E-MODINFO",
            "main.rs has a module or driver macro",
            Box::new(|facts| {
                facts.modules = Some(Fact::Complete {
                    value: lunar_plugin_api::scan::RustModules {
                        files: vec![ModuleFile {
                            path: "main.rs".to_string(),
                            lunar_name: Some(ModuleName {
                                name: "qos".to_string(),
                                line: 2,
                            }),
                            stated: Default::default(),
                        }],
                    },
                });
            }),
        ),
        (
            "E-RUST",
            "child.rs declares module parameters with lunar::params!",
            Box::new(|facts| {
                facts.params = Some(Fact::Complete {
                    value: lunar_plugin_api::scan::RustParams {
                        files: vec![ParamFile {
                            path: "child.rs".to_string(),
                            blocks: vec![2],
                            nul_descriptions: Vec::new(),
                            declared: Vec::new(),
                        }],
                    },
                });
            }),
        ),
        (
            "E-RUST",
            "main.rs has #[lunar::export]",
            Box::new(|facts| {
                let Some(Fact::Complete { value }) = &mut facts.native_exports else {
                    panic!("complete empty facts");
                };
                let file = value
                    .files
                    .iter_mut()
                    .find(|f| f.path == "main.rs")
                    .unwrap();
                file.items.push(ExportItem::Native {
                    declared: Parsed::Ok {
                        value: Declared::default(),
                    },
                });
            }),
        ),
        (
            "E-RUST",
            "child.rs declares trace events",
            Box::new(|facts| {
                facts.trace_decls = Some(Fact::Complete {
                    value: lunar_plugin_api::scan::TraceDecls {
                        files: vec![TraceFile {
                            path: "child.rs".to_string(),
                            parsed: TraceParse::Error { chain: Vec::new() },
                        }],
                    },
                });
            }),
        ),
    ];
    for (code, needle, edit) in fact_cases {
        let report = check_contributor_facts(&dir, QOS, edit);
        assert_problem(&report, code, Some(QOS), needle);
    }
    // The glue of the entry is derived at check time as an object's: a
    // #[lunar::c_fn] needs the prototypes of the C hook and the target.
    let dir = rust_contribution_fixture(
        "rust-contrib-decl",
        &ENTRY.replace("object = \"x\",", "object = \"x\",\n    glue = true,"),
    );
    let callback = |facts: &mut lunar_plugin_api::scan::ScanFacts| {
        let Some(Fact::Complete { value }) = &mut facts.glue else {
            panic!("complete empty facts");
        };
        value.roots[0]
            .callbacks
            .push(lunar_plugin_api::scan::GlueCallback {
                c_name: "qos_level".to_string(),
                target: "qos_level_rs".to_string(),
                site: lunar_plugin_api::scan::GlueSite {
                    file: "main.rs".to_string(),
                    line: 2,
                },
            });
    };
    let report = check_contributor_facts(&dir, QOS, callback);
    assert_problem(&report, "E-DECL", Some(QOS), "qos_level");
    append(
        &dir,
        "rust/qos/qos.h",
        "/* SPDX-License-Identifier: GPL-2.0 */\nint qos_level(int level);\nint qos_level_rs(int level);\n",
    );
    let report = check_contributor_facts(&dir, QOS, callback);
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
}

#[test]
fn a_rust_contribution_needs_a_rust_host_and_a_crate_name_of_its_own() {
    const ENTRY: &str = "contribute = [\n  {\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"main.rs\"],\n    when = \"enable\",\n  },\n]\n";
    let none = |_: &mut lunar_plugin_api::scan::ScanFacts| {};
    // A C host: its Kbuild compiles no Rust.
    let dir = rust_contribution_fixture("rust-contrib-c-host", ENTRY);
    fs::write(
        dir.join("rust/test/build.toml"),
        "[[object]]\nname = \"x\"\nsources = [\"a.c\", \"b.c\"]\nwhen = \"enable\"\n",
    )
    .unwrap();
    for file in ["main.rs", "child.rs"] {
        fs::remove_file(dir.join("rust/test").join(file)).unwrap();
    }
    for file in ["a.c", "b.c"] {
        append(
            &dir,
            &format!("rust/test/{file}"),
            "// SPDX-License-Identifier: GPL-2.0\n",
        );
    }
    let report = check_contributor_facts(&dir, "rust/qos", none);
    assert_problem(
        &report,
        "E-RUST",
        Some("rust/qos"),
        "rust/qos contributes Rust to rust/test, which builds no Rust object",
    );
    // The last ID segment names the crate: not a host object's name ...
    let dir = rust_contribution_fixture("rust-contrib-object-name", ENTRY);
    copy_dir(&dir.join("rust/qos"), &dir.join("rust/x"));
    fs::remove_dir_all(dir.join("rust/qos")).unwrap();
    let report = check_contributor_facts(&dir, "rust/x", none);
    assert_problem(
        &report,
        "E-LAYOUT",
        Some("rust/x"),
        "rust/test has an object named x, the last segment of rust/x",
    );
    // ... nor another Rust contributor's, whatever host object either
    // feeds, and a check of one of them alone sees the other.
    let dir = rust_contribution_fixture("rust-contrib-same-name", ENTRY);
    copy_dir(&dir.join("rust/qos"), &dir.join("rust/oem/qos"));
    let needle =
        "the Rust crate of contributor rust/oem/qos is named qos_main, as a crate of rust/qos";
    let report = check_contributor_facts(&dir, "rust/oem/qos", none);
    assert_problem(&report, "E-LAYOUT", Some("rust/oem/qos"), needle);
    let index = support::index(&dir);
    let alone = ["rust/oem/qos".to_string()];
    let report = manifest::check(&index, Some(&alone), &options(KernelCheck::Skip)).unwrap();
    assert_problem(&report, "E-LAYOUT", Some("rust/oem/qos"), needle);
    // ... nor the crate of another feature's object.
    let dir = rust_contribution_fixture("rust-contrib-object-crate", ENTRY);
    append(
        &dir,
        "rust/other/manifest.toml",
        "name = \"Other\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n",
    );
    append(&dir, "rust/other/config.toml", "[enable]\n");
    append(
        &dir,
        "rust/other/README.md",
        "# Other\n\nAnother Rust feature.\n",
    );
    append(
        &dir,
        "rust/other/build.toml",
        "[[object]]\nname = \"qos\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
    );
    append(
        &dir,
        "rust/other/main.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    let report = check_contributor_facts(&dir, "rust/qos", none);
    assert_problem(
        &report,
        "E-LAYOUT",
        Some("rust/qos"),
        "the Rust crate of contributor rust/qos is named qos_main, as a crate of rust/other",
    );
    // A check of the other feature alone reports it there too.
    let index = support::index(&dir);
    let alone = ["rust/other".to_string()];
    let report = manifest::check(&index, Some(&alone), &options(KernelCheck::Skip)).unwrap();
    assert_problem(
        &report,
        "E-LAYOUT",
        Some("rust/other"),
        "rust/other has a Rust crate named qos_main, as Rust contributor rust/qos has",
    );
    // ... and a C identifier.
    let dir = rust_contribution_fixture("rust-contrib-digit", ENTRY);
    copy_dir(&dir.join("rust/qos"), &dir.join("rust/2d"));
    fs::remove_dir_all(dir.join("rust/qos")).unwrap();
    let report = check_contributor_facts(&dir, "rust/2d", none);
    assert_problem(
        &report,
        "E-LAYOUT",
        Some("rust/2d"),
        "the last segment 2d of rust/2d names the object and the crate (2d_main) of its Rust entry",
    );
}

#[test]
fn a_rust_contributor_keeps_the_object_files_of_its_crate_to_itself() {
    const QOS: &str = "rust/qos";
    const ENTRY: &str = "contribute = [\n  {\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"main.rs\"],\n    when = \"enable\",\n  },\n]\n";
    let glue = ENTRY.replace("object = \"x\",", "object = \"x\",\n    glue = true,");
    let none = |_: &mut lunar_plugin_api::scan::ScanFacts| {};
    let c_entry = |source: &str| {
        format!(
            "  {{\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"{source}\"],\n    when = \"enable\",\n  }},\n]\n"
        )
    };
    let spdx = "// SPDX-License-Identifier: GPL-2.0\n";
    // A C source that builds the root's object file.
    let dir = rust_contribution_fixture(
        "rust-contrib-stem",
        &ENTRY.replace("  },\n]\n", &format!("  }},\n{}", c_entry("qos_main.c"))),
    );
    append(&dir, "rust/qos/qos_main.c", spdx);
    let report = check_contributor_facts(&dir, QOS, none);
    assert_problem(
        &report,
        "E-LAYOUT",
        Some(QOS),
        "source qos_main.c builds qos_main.o, an object file of the Rust entry of rust/qos",
    );
    // A file or a directory under the root's staged name.
    for (name, file) in [
        ("rust-contrib-staged-name", "rust/qos/qos_main.rs"),
        ("rust-contrib-staged-dir", "rust/qos/qos_main.rs/data.rs"),
    ] {
        let dir = rust_contribution_fixture(name, ENTRY);
        append(&dir, file, spdx);
        let report = check_contributor_facts(&dir, QOS, none);
        assert_problem(
            &report,
            "E-LAYOUT",
            Some(QOS),
            "the build stages the Rust root main.rs of rust/qos as qos_main.rs, which already exists",
        );
    }
    // Without glue, C beside the crate is another entry's; with glue, the
    // object glue unit owns every source of the contributor.
    let with_c = ENTRY.replace("  },\n]\n", &format!("  }},\n{}", c_entry("hook.c")));
    let dir = rust_contribution_fixture("rust-contrib-c-beside", &with_c);
    append(&dir, "rust/qos/hook.c", spdx);
    let report = check_contributor_facts(&dir, QOS, none);
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
    let dir = rust_contribution_fixture(
        "rust-contrib-glue-c-entry",
        &glue.replace("  },\n]\n", &format!("  }},\n{}", c_entry("hook.c"))),
    );
    append(&dir, "rust/qos/hook.c", spdx);
    let report = check_contributor_facts(&dir, QOS, none);
    assert_problem(
        &report,
        "E-LAYOUT",
        Some(QOS),
        "a contributor with glue has no other contribute entry and no flags.not_built",
    );
    let dir = rust_contribution_fixture("rust-contrib-glue-stray-c", &glue);
    append(&dir, "rust/qos/tools/probe.c", spdx);
    let report = check_contributor_facts(&dir, QOS, none);
    assert_problem(
        &report,
        "E-LAYOUT",
        Some(QOS),
        "tools/probe.c is C beside the Rust entry with glue = true of rust/qos",
    );
    // The C scan for module information reads no Rust.
    let dir = rust_contribution_fixture("rust-contrib-rust-modinfo", ENTRY);
    fs::write(
        dir.join("rust/qos/main.rs"),
        format!("{spdx}//! Not module_init(x) or MODULE_LICENSE(y).\nfn module_exit() {{}}\n"),
    )
    .unwrap();
    let report = check_contributor_facts(&dir, QOS, none);
    assert!(errors(&report).is_empty(), "{:?}", errors(&report));
    // Trace declarations that could not be read are not "none".
    let dir = rust_contribution_fixture("rust-contrib-trace-unread", ENTRY);
    let report = check_contributor_facts(&dir, QOS, |facts| {
        facts.trace_decls = Some(lunar_plugin_api::scan::Fact::Unreadable {
            chain: vec!["cannot parse child.rs".to_string()],
        });
    });
    assert_problem(
        &report,
        "E-RUST",
        Some(QOS),
        "the trace declarations of the crate could not be read",
    );
}

#[test]
fn a_rust_contributor_derives_the_runtime_requirement() {
    const ENTRY: &str = "contribute = [\n  {\n    host = \"rust/test\",\n    object = \"x\",\n    sources = [\"main.rs\"],\n    when = \"enable\",\n  },\n]\n";
    let dir = rust_contribution_fixture("rust-contrib-redundant", ENTRY);
    append(
        &dir,
        "rust/qos/manifest.toml",
        "[relations]\nrequires = [\"rust/lunar\"]\n",
    );
    let mut index = support::recorded::unrecorded(|| support::index(&dir));
    index.runtime = Some(Runtime {
        feature: "rust/lunar".to_string(),
        vendor: "lunar".to_string(),
        declared: RustRuntime {
            plugin: "lunar-rust".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
            ctypes_prefix: "::lunar::ffi".to_string(),
            legacy_lookup: "lunar_symbol_get_legacy".to_string(),
            ext_feature: "core/ext".to_string(),
            ext_layout: "core/ext_layout.rs".to_string(),
        },
    });
    let report = manifest::check(&index, None, &options(KernelCheck::Skip)).unwrap();
    assert_problem(
        &report,
        "W-REDUNDANT",
        Some("rust/qos"),
        "`relations.requires` is the value derived from Rust sources of the feature",
    );
}
