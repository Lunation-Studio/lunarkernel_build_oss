// SPDX-License-Identifier: Apache-2.0
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;
use crate::build::facts::{FactState, FeatureFacts};
use crate::build::manifest::{self, CheckOptions, KernelCheck};
use crate::build::problem::{Problem, codes};
use crate::kmi::abi_surface;
use crate::kmi::scan::tests::{attach_toy, runtime_vendor, toy};

/// [`super::bless`] with the toy fact source of the scan judgments' tests.
fn bless(root: &Path, ids: &[String], renew: &[String], today: Date) -> Result<Blessed> {
    super::bless(root, ids, renew, today, &|_, selected| {
        let ids: Vec<&str> = selected.iter().map(String::as_str).collect();
        toy(root, &ids)
    })
}

const MANIFEST: &str = "name = \"Demo\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n";
const HEADER: &str = "# Source-level unsafe budgets of the lunar vendor features (check = \"unsafe\").\n# \"lunar vendor bless\" writes the counts; review its diff.\n";
const PIN_C: &str = "// SPDX-License-Identifier: GPL-2.0-only\nint a;\n#ifdef ANDROID_KABI_CRC_PIN\n/* Stock DWARF is unavailable. */\nANDROID_KABI_CRC_PIN(a, 0x0000000A);\nANDROID_KABI_CRC_PIN(b, 0x0000000b);\n#endif\n";

fn today() -> Date {
    "2026-12-04".parse().unwrap()
}

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(root: &Path, file: &str) -> String {
    fs::read_to_string(root.join(file)).unwrap()
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
}

/// A vendor tree with `core/f` (Rust with an FFI boundary `ffi/`), `core/p` (Rust without one,
/// budgeted by hand) and `core/c` (C with two CRC pins).
fn tree(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lunar-bless-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    runtime_vendor(&root);
    for id in ["core/f", "core/p", "core/c"] {
        write(&root, &format!("{id}/manifest.toml"), MANIFEST);
    }
    write(&root, "core/f/main.rs", "#![deny(unsafe_code)]\nmod ffi;\n");
    write(
        &root,
        "core/f/ffi/mod.rs",
        "#![allow(unsafe_code)]\npub unsafe fn a() {}\n",
    );
    write(&root, "core/p/lib.rs", "pub unsafe fn raw() {}\n");
    write(&root, "core/c/a.c", PIN_C);
    write(
        &root,
        "allow/unsafe.toml",
        &format!(
            "{HEADER}\nbudget = [\n  {{\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {{\n      \"lib.rs\" = 1,\n    }},\n    permanent_reason = \"a hand-written constraint\",\n    reason = \"a hand-written reason\",\n    reviewed = \"2026-11-21\",\n    scope = \"core/p\",\n  }},\n\n  {{\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {{\n      \"ffi/mod.rs\" = 5,\n    }},\n    permanent_reason = \"{FFI_PERMANENT_REASON}\",\n    reason = \"{FFI_REASON}\",\n    reviewed = \"2026-11-21\",\n    scope = \"core/f\",\n  }},\n]\n"
        ),
    );
    root
}

/// The budget and pin problems of a check of `root`: the unsafe scan of every feature
/// against the entries, and the manifest check of the CRC pins.
fn problems(root: &Path) -> Vec<String> {
    let mut index = VendorIndex::from_dir(root).unwrap();
    attach_toy(root, &mut index);
    let owner_of = |id: &str| index.vendor_of(id).to_string();
    let (entries, mut found) = allow::vendor_entries(
        root,
        &allow::vendors_of(&index),
        &owner_of,
        allow::ProviderScope::of_index(&index),
        today(),
    )
    .unwrap();
    let ids: Vec<&str> = index.features.keys().map(String::as_str).collect();
    let scanned = toy(root, &ids).unwrap();
    for id in index.features.keys() {
        let budget = allow::find(&entries, UNSAFE, id);
        found.extend(scanned.unsafe_scan(id, budget).unwrap().problems);
        if let Some(entry) = budget {
            found.extend(crate::kmi::unsafe_source::entry_problems(entry, &root.join(id)).unwrap());
        }
    }
    let report = manifest::check(
        &index,
        None,
        &CheckOptions {
            generate_modinfo: false,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: today(),
            review_after: None,
        },
    )
    .unwrap();
    found.extend(report.problems);
    found
        .iter()
        .filter(|p| {
            [
                codes::E_ABI,
                codes::E_BUDGET,
                codes::E_KMI,
                codes::E_RUST,
                codes::E_ALLOW_SCHEMA,
            ]
            .contains(&p.code)
                || p.code.starts_with("W-ALLOW")
        })
        .map(Problem::to_string)
        .collect()
}

fn files(blessed: &Blessed) -> Vec<(&str, &str)> {
    blessed
        .changed
        .iter()
        .map(|c| (c.file.as_str(), c.action))
        .collect()
}

#[test]
fn bless_writes_what_the_sources_count_and_a_second_run_changes_nothing() {
    let root = tree("roundtrip");
    // Only a git working tree takes the goldens.
    let error = bless(&root, &[], &[], today()).unwrap_err();
    assert!(
        format!("{error:#}").contains("is not the top of a git working tree"),
        "{error:#}"
    );
    git(&root, &["init", "-q"]);
    let before = problems(&root);
    assert!(
        before
            .iter()
            .any(|p| p.contains("ffi/mod.rs: unsafe source count 2 is below the budget 5")),
        "{before:?}"
    );
    assert!(
        before
            .iter()
            .any(|p| p.contains("ANDROID_KABI_CRC_PIN(a, 0x0000000a) is not in abi/crc-pins.txt")),
        "{before:?}"
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(
        files(&blessed),
        [
            ("allow/unsafe.toml", "written"),
            ("core/c/abi/crc-pins.txt", "written"),
        ]
    );
    assert_eq!(
        blessed.features,
        ["core/c", "core/f", "core/p", "rust/lunar"]
    );
    // The standard sentences of the ffi/ feature are left out; the hand-written reasons,
    // the review dates and the header stay; entries are sorted by scope.
    assert_eq!(
        read(&root, "allow/unsafe.toml"),
        format!(
            "{HEADER}\nbudget = [\n  {{\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {{\n      \"ffi/mod.rs\" = 2,\n    }},\n    reviewed = \"2026-11-21\",\n    scope = \"core/f\",\n  }},\n\n  {{\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {{\n      \"lib.rs\" = 1,\n    }},\n    permanent_reason = \"a hand-written constraint\",\n    reason = \"a hand-written reason\",\n    reviewed = \"2026-11-21\",\n    scope = \"core/p\",\n  }},\n]\n"
        )
    );
    assert_eq!(
        read(&root, "core/c/abi/crc-pins.txt"),
        format!(
            "# {}\n0x0000000a\ta\t2026-12-04\n0x0000000b\tb\t2026-12-04\n",
            crc_pins::MARKER
        )
    );
    assert_eq!(problems(&root), Vec::<String>::new());
    let again = bless(&root, &[], &[], today()).unwrap();
    assert!(again.changed.is_empty(), "{:?}", again.changed);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn the_blessed_entry_file_is_in_the_house_style() {
    let root = tree("style");
    git(&root, &["init", "-q"]);
    write(&root, "core/g/manifest.toml", MANIFEST);
    write(&root, "core/g/main.rs", "#![deny(unsafe_code)]\nmod ffi;\n");
    write(
        &root,
        "core/g/ffi/mod.rs",
        "#![allow(unsafe_code)]\nmod x;\n",
    );
    write(&root, "core/g/ffi/x.rs", "pub fn safe() {}\n");
    bless(&root, &[], &[], today()).unwrap();
    let text = read(&root, "allow/unsafe.toml");
    assert_eq!(lunar_style::check(&text).unwrap(), Vec::new());
    // What scripts/fmt.sh and lunar fmt --check accept: lunar-style, tombi, lunar-style.
    if Command::new(crate::infra::toml_fmt::TOMBI)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tombi.toml"),
            root.join("tombi.toml"),
        )
        .unwrap();
        let file = root.join("allow/unsafe.toml");
        let outcome = crate::infra::toml_fmt::run(&[file], &root, true).unwrap();
        assert!(outcome.changed.is_empty(), "{text}");
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn guards_report_each_change_and_bless_clears_them() {
    let root = tree("guards");
    git(&root, &["init", "-q"]);
    bless(&root, &[], &[], today()).unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let golden = "core/c/abi/crc-pins.txt";

    // One more unsafe site, and a new ffi/ file: E-BUDGET until blessed.
    write(
        &root,
        "core/f/ffi/mod.rs",
        "#![allow(unsafe_code)]\nmod more;\npub unsafe fn a() {}\npub unsafe fn b() {}\n",
    );
    write(&root, "core/f/ffi/more.rs", "pub unsafe fn c() {}\n");
    let found = problems(&root);
    assert!(
        found.iter().any(|p| p.starts_with("E-BUDGET")
            && p.contains("ffi/mod.rs: unsafe source count 3 exceeds the budget 2")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|p| p.starts_with("E-BUDGET")
            && p.contains("ffi/more.rs is in the FFI boundary ffi/ but not in the unsafe budget")),
        "{found:?}"
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(files(&blessed), [("allow/unsafe.toml", "written")]);
    assert_eq!(problems(&root), Vec::<String>::new());
    // allow diff shows the raised count and the new file as loosened.
    let tmp = std::env::temp_dir();
    let diff = allow::diff::diff(&tmp, &root, &[String::new()], "HEAD").unwrap();
    let loosened: Vec<(&str, Option<&str>)> = diff
        .loosened
        .iter()
        .map(|c| (c.change, c.path.as_deref()))
        .collect();
    assert_eq!(
        loosened,
        [
            ("items", Some("ffi/mod.rs")),
            ("items-added", Some("ffi/more.rs"))
        ],
        "{diff:?}"
    );

    // A deleted golden line, a changed line: E-KMI until blessed.
    let original = read(&root, golden);
    write(
        &root,
        golden,
        &original.replace("0x0000000b\tb\t2026-12-04\n", ""),
    );
    let found = problems(&root);
    assert!(
        found.len() == 1
            && found[0].contains("ANDROID_KABI_CRC_PIN(b, 0x0000000b) is not in abi/crc-pins.txt"),
        "{found:?}"
    );
    write(&root, golden, &original.replace("0x0000000b", "0x0000000c"));
    let found = problems(&root);
    assert!(
        found.len() == 1 && found[0].contains("ANDROID_KABI_CRC_PIN(b, 0x0000000b) differs from abi/crc-pins.txt:3, which pins 0x0000000c"),
        "{found:?}"
    );
    bless(&root, &[], &[], today()).unwrap();
    assert_eq!(read(&root, golden), original);

    // A changed pin value in the source: E-KMI; bless dates only the changed pair today,
    // and --renew dates every pin of the feature.
    write(&root, golden, &original.replace("2026-12-04", "2026-11-01"));
    write(
        &root,
        "core/c/a.c",
        &PIN_C.replace("0x0000000b", "0x000000bb"),
    );
    let found = problems(&root);
    assert!(
        found.len() == 1 && found[0].contains("ANDROID_KABI_CRC_PIN(b, 0x000000bb) differs from"),
        "{found:?}"
    );
    bless(&root, &["core/c".to_string()], &[], today()).unwrap();
    assert_eq!(
        read(&root, golden),
        format!(
            "# {}\n0x0000000a\ta\t2026-11-01\n0x000000bb\tb\t2026-12-04\n",
            crc_pins::MARKER
        )
    );
    assert_eq!(problems(&root), Vec::<String>::new());
    let renewed = bless(&root, &[], &["core/c".to_string()], today()).unwrap();
    assert_eq!(files(&renewed), [(golden, "written")]);
    assert!(!read(&root, golden).contains("2026-11-01"));
    // A feature that no longer pins anything has no golden.
    write(
        &root,
        "core/c/a.c",
        "// SPDX-License-Identifier: GPL-2.0-only\nint a;\n",
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(files(&blessed), [(golden, "removed")]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bless_refuses_and_writes_nothing() {
    let root = tree("refuse");
    git(&root, &["init", "-q"]);
    let entries = read(&root, "allow/unsafe.toml");
    let refused = |root: &Path, needle: &str| {
        let error = format!("{:#}", bless(root, &[], &[], today()).unwrap_err());
        assert!(error.contains(needle), "{error}");
        assert_eq!(read(root, "allow/unsafe.toml"), entries);
        assert!(!root.join("core/c/abi/crc-pins.txt").exists());
    };
    // A scan that cannot count every source.
    write(&root, "core/f/ffi/ffi_bindings.rs", "fn supplied() {}\n");
    refused(&root, "core/f: the unsafe count is incomplete: E-RUST");
    fs::remove_file(root.join("core/f/ffi/ffi_bindings.rs")).unwrap();
    // A new budget for a feature without an FFI boundary needs a hand-written reason.
    write(&root, "core/q/manifest.toml", MANIFEST);
    write(&root, "core/q/lib.rs", "pub unsafe fn raw() {}\n");
    refused(
        &root,
        "core/q: has unsafe code (lib.rs = 1) but no unsafe budget entry and no FFI boundary (an ffi/ directory that holds a mod.rs); write its entry by hand",
    );
    fs::remove_dir_all(root.join("core/q")).unwrap();
    // A pin whose CRC is not a literal.
    write(&root, "core/c/a.c", &PIN_C.replace("0x0000000b", "CRC_B"));
    refused(&root, "does not write its CRC as a hex literal");
    write(&root, "core/c/a.c", PIN_C);
    // An entry file with other entries, or one that lunar cannot read.
    write(
        &root,
        "allow/unsafe.toml",
        &format!(
            "{entries}allow = [\n  {{\n    check = \"macro-style\",\n    expires = \"2027-01-01\",\n    reason = \"r\",\n    scope = \"core/p\",\n  }},\n]\n"
        ),
    );
    let error = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
    assert!(
        error.contains("holds a macro-style core/p entry besides the unsafe budgets"),
        "{error}"
    );
    write(
        &root,
        "allow/unsafe.toml",
        &entries.replace(
            "    reviewed = \"2026-11-21\",\n    scope = \"core/p\"",
            "    scope = \"core/p\"",
        ),
    );
    let error = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
    assert!(
        error.contains("has entries that lunar cannot read"),
        "{error}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_new_ffi_feature_gets_a_permanent_entry_without_reasons() {
    let root = tree("new");
    git(&root, &["init", "-q"]);
    fs::remove_file(root.join("allow/unsafe.toml")).unwrap();
    // core/p has unsafe code but no ffi/: give it its hand-written entry elsewhere.
    write(
        &root,
        "allow/hand.toml",
        "budget = [\n  {\n    check = \"unsafe\",\n    expires = \"2027-01-01\",\n    items = {\n      \"lib.rs\" = 3,\n    },\n    reason = \"a hand-written reason\",\n    scope = \"core/p\",\n  },\n]\n",
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(
        files(&blessed),
        [
            ("allow/hand.toml", "written"),
            ("allow/unsafe.toml", "written"),
            ("core/c/abi/crc-pins.txt", "written"),
        ]
    );
    // The entry stays in its own file, with its date.
    assert!(read(&root, "allow/hand.toml").contains("    expires = \"2027-01-01\",\n    items = {\n      \"lib.rs\" = 1,\n    },\n    reason = \"a hand-written reason\",\n"));
    assert_eq!(
        read(&root, "allow/unsafe.toml"),
        "# Source-level unsafe budgets of the lunar vendor features (check = \"unsafe\").\n# \"lunar vendor bless\" writes the counts; review its diff. Entry format and counting\n# rules: docs/en/spec/allow.md in the build repository.\n\nbudget = [\n  {\n    check = \"unsafe\",\n    expires = \"never\",\n    items = {\n      \"ffi/mod.rs\" = 2,\n    },\n    reviewed = \"2026-12-04\",\n    scope = \"core/f\",\n  },\n]\n"
    );
    assert_eq!(problems(&root), Vec::<String>::new());
    // A feature without unsafe code loses its entry; the file without entries goes.
    write(&root, "core/p/lib.rs", "pub fn safe() {}\n");
    let blessed = bless(&root, &["core/p".to_string()], &[], today()).unwrap();
    assert_eq!(files(&blessed), [("allow/hand.toml", "removed")]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn renew_without_ids_blesses_the_renewed_features_alone() {
    let root = tree("renew-scope");
    git(&root, &["init", "-q"]);
    // core/f's budget is stale (5, the source counts 2); renewing core/c leaves it.
    let entries = read(&root, "allow/unsafe.toml");
    let renewed = bless(&root, &[], &["core/c".to_string()], today()).unwrap();
    assert_eq!(renewed.features, ["core/c"]);
    assert_eq!(files(&renewed), [("core/c/abi/crc-pins.txt", "written")]);
    assert_eq!(read(&root, "allow/unsafe.toml"), entries);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bless_refuses_a_golden_whose_review_dates_are_unclear() {
    let root = tree("dates");
    git(&root, &["init", "-q"]);
    bless(&root, &[], &[], today()).unwrap();
    let golden = "core/c/abi/crc-pins.txt";
    let header = format!("# {}\n", crc_pins::MARKER);
    let entries = read(&root, "allow/unsafe.toml");
    // bless reads the golden as the check does and writes nothing on any error: it
    // cannot tell when a pin was reviewed from a date that does not parse or a pair
    // listed twice, and a row behind a `#` would otherwise come back with today's date.
    let (a, b) = ("0x0000000a\ta\t2026-11-01\n", "0x0000000b\tb\t2026-11-01\n");
    for (text, needle) in [
        (
            format!("{header}0x0000000a\ta\t2026-11-31\n{b}"),
            "core/c/abi/crc-pins.txt:2: reviewed \"2026-11-31\" is not a date YYYY-MM-DD; fix the line by hand",
        ),
        (
            format!("{header}{a}0x0000000a\ta\t2026-11-02\n{b}"),
            "core/c/abi/crc-pins.txt:3: a 0x0000000a is listed twice; fix the line by hand",
        ),
        (
            format!("{header}# {a}{b}"),
            "core/c/abi/crc-pins.txt:2: \"# 0x0000000a\\ta\\t2026-11-01\" is not a row",
        ),
        (
            format!("{b}{a}"),
            "core/c/abi/crc-pins.txt:1: the first line is not the generated header",
        ),
        (
            format!("{header}{b}{a}"),
            "core/c/abi/crc-pins.txt:3: a 0x0000000a is out of order",
        ),
    ] {
        write(&root, golden, &text);
        write(
            &root,
            "core/f/ffi/mod.rs",
            "#![allow(unsafe_code)]\npub unsafe fn a() {}\npub unsafe fn b() {}\n",
        );
        let error = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
        assert!(error.contains(needle), "{error}");
        assert_eq!(read(&root, golden), text);
        assert_eq!(read(&root, "allow/unsafe.toml"), entries);
    }
    // A golden laid out as the check reads it keeps its dates.
    write(&root, golden, &format!("{header}{a}{b}"));
    bless(&root, &["core/c".to_string()], &[], today()).unwrap();
    assert_eq!(read(&root, golden), format!("{header}{a}{b}"));
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn bless_writes_nothing_through_a_symbolic_link() {
    use std::os::unix::fs::symlink;
    let root = tree("links");
    git(&root, &["init", "-q"]);
    let outside = root.with_file_name(format!(
        "{}-outside",
        root.file_name().unwrap().to_string_lossy()
    ));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).unwrap();
    let entries = read(&root, "allow/unsafe.toml");
    let refused = |needle: &str| {
        let error = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
        assert!(error.contains(needle), "{error}");
        assert!(error.contains("is a symbolic link"), "{error}");
        assert!(!root.join("core/c/abi/crc-pins.txt").exists());
    };
    // allow/ is a link to a directory outside the tree: its stale budget is not written.
    fs::rename(root.join("allow"), outside.join("allow")).unwrap();
    symlink(outside.join("allow"), root.join("allow")).unwrap();
    refused("allow/unsafe.toml: allow is a symbolic link");
    assert_eq!(read(&outside, "allow/unsafe.toml"), entries);
    fs::remove_file(root.join("allow")).unwrap();
    // The destination file is a link: the loader skips it, and the new default entry
    // file of core/f would be written through it.
    let hand = entries.split("\n\n  {").next().unwrap().to_string() + "\n]\n";
    write(&root, "allow/hand.toml", &hand);
    fs::write(outside.join("target.toml"), "# outside\n").unwrap();
    symlink(outside.join("target.toml"), root.join("allow/unsafe.toml")).unwrap();
    refused("allow/unsafe.toml: allow/unsafe.toml is a symbolic link");
    assert_eq!(read(&outside, "target.toml"), "# outside\n");
    fs::remove_file(root.join("allow/unsafe.toml")).unwrap();
    // A linked abi/ of a feature, which the unsafe scan of the feature refuses too.
    write(
        &root,
        "allow/unsafe.toml",
        &entries.replace("\"ffi/mod.rs\" = 5", "\"ffi/mod.rs\" = 2"),
    );
    fs::remove_file(root.join("allow/hand.toml")).unwrap();
    fs::create_dir_all(outside.join("abi")).unwrap();
    symlink(outside.join("abi"), root.join("core/c/abi")).unwrap();
    let error = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
    assert!(error.contains("core/c/abi"), "{error}");
    assert!(!outside.join("abi/crc-pins.txt").exists());
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn bless_replaces_a_hard_link_and_leaves_the_other_name_alone() {
    let root = tree("hardlink");
    git(&root, &["init", "-q"]);
    let outside = root.with_file_name(format!(
        "{}-outside",
        root.file_name().unwrap().to_string_lossy()
    ));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).unwrap();
    // Both destinations are hard links of files outside the tree: the stale budget of
    // allow/unsafe.toml and an empty golden of core/c.
    let entries = read(&root, "allow/unsafe.toml");
    fs::rename(root.join("allow/unsafe.toml"), outside.join("unsafe.toml")).unwrap();
    fs::hard_link(outside.join("unsafe.toml"), root.join("allow/unsafe.toml")).unwrap();
    let header = format!("# {}\n", crc_pins::MARKER);
    fs::write(outside.join("crc-pins.txt"), &header).unwrap();
    fs::create_dir_all(root.join("core/c/abi")).unwrap();
    fs::hard_link(
        outside.join("crc-pins.txt"),
        root.join("core/c/abi/crc-pins.txt"),
    )
    .unwrap();
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(
        files(&blessed),
        [
            ("allow/unsafe.toml", "written"),
            ("core/c/abi/crc-pins.txt", "written"),
        ]
    );
    assert_ne!(read(&root, "allow/unsafe.toml"), entries);
    assert_eq!(read(&outside, "unsafe.toml"), entries);
    assert_eq!(read(&outside, "crc-pins.txt"), header);
    assert!(
        read(&root, "core/c/abi/crc-pins.txt").contains("0x0000000a\ta\t2026-12-04\n"),
        "{}",
        read(&root, "core/c/abi/crc-pins.txt")
    );
    // Nothing is left behind next to the destinations.
    let mut names: Vec<_> = fs::read_dir(root.join("allow"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["unsafe.toml"]);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn a_file_of_the_temporary_name_that_bless_did_not_create_survives_a_refusal() {
    let dir = tree("collision");
    let path = dir.join("allow/unsafe.toml");
    let before = read(&dir, "allow/unsafe.toml");
    let sibling = dir.join(format!("allow/unsafe.toml.bless-{}", std::process::id()));
    fs::write(&sibling, "not bless's\n").unwrap();
    let error = format!("{:#}", replace_file(&path, "new\n").unwrap_err());
    assert!(error.contains("cannot write"), "{error}");
    assert_eq!(fs::read_to_string(&sibling).unwrap(), "not bless's\n");
    assert_eq!(read(&dir, "allow/unsafe.toml"), before);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_replaced_file_keeps_its_mode_and_its_text_is_never_more_readable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tree("modes");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let path = dir.join("allow/unsafe.toml");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    replace_file(&path, "new\n").unwrap();
    assert_eq!(read(&dir, "allow/unsafe.toml"), "new\n");
    assert_eq!(mode(&path), 0o600);
    // The text is written to a file that only its owner can read, whatever the umask.
    let temporary = dir.join("allow/created");
    drop(create_temporary(&temporary).unwrap());
    assert_eq!(mode(&temporary), 0o600);
    // A new file gets the usual mode.
    let new = dir.join("allow/new.toml");
    replace_file(&new, "new\n").unwrap();
    assert_eq!(mode(&new), 0o644);
    let _ = fs::remove_dir_all(&dir);
}

/// A C source that creates a node of every kind the surface scan reads.
const SURFACE_C: &str = "// SPDX-License-Identifier: GPL-2.0-only
#define N_MAGIC 'N'
#define N_PROTO 30
struct n_req {
	u32 a;
	u32 b;
};
static_assert(sizeof(struct n_req) == 8);
#define N_IOC_GET _IOR(N_MAGIC, 1, struct n_req)
static int level;
module_param(level, int, 0644);
static struct proc_dir_entry *n_dir;
static struct ctl_table n_table[] = {
	{ .procname = \"knob\", .mode = 0644, },
};
static struct miscdevice n_misc = { .name = \"n_dev\", .mode = 0600, };
static struct cftype n_files[] = { { .name = \"n.weight\", }, {} };
static struct genl_family n_family = { .name = \"n_genl\", .version = 2, };
static DEVICE_ATTR_RW(n_attr);
static int __init n_init(void)
{
	n_dir = proc_mkdir(\"n\", NULL);
	proc_create(\"status\", 0444, n_dir, &n_ops);
	register_sysctl(\"lunar/core/n\", n_table);
	debugfs_create_file(\"trace\", 0400, NULL, NULL, &n_fops);
	kobject_create_and_add(\"n\", kernel_kobj);
	netlink_kernel_create(&init_net, N_PROTO, &cfg);
	return 0;
}
";

/// The problems of `root` with the given code.
fn coded(root: &Path, code: &str) -> Vec<String> {
    problems(root)
        .into_iter()
        .filter(|p| p.starts_with(code))
        .collect()
}

#[test]
fn abi_surface_guards_report_each_kind_and_bless_clears_them() {
    let root = tree("surface");
    write(
        &root,
        "core/n/manifest.toml",
        &format!("{MANIFEST}[abi]\nsysfs = [\"/sys/kernel/n/extra (0444)\"]\n"),
    );
    write(&root, "core/n/n.c", SURFACE_C);
    // The hand-written entry's leaf is written as a literal by a patch.
    write(
        &root,
        "core/n/patches/0001-extra.patch",
        "@@ -1,1 +1,2 @@\n \tint a;\n+\tsysfs_create_file(kobj, \"extra\");\n",
    );
    git(&root, &["init", "-q"]);
    let golden = "core/n/abi/surface.txt";
    assert!(
        coded(&root, "E-ABI")
            .iter()
            .any(|p| p.contains("interface nodes") && p.contains("has no abi/surface.txt")),
        "{:?}",
        problems(&root)
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    let surface: Vec<&ChangedFile> = blessed
        .changed
        .iter()
        .filter(|c| c.kind == "abi-surface")
        .collect();
    assert_eq!(surface.len(), 1);
    assert_eq!(
        (surface[0].file.as_str(), surface[0].action),
        (golden, "written")
    );
    let text = read(&root, golden);
    assert_eq!(
        text,
        format!(
            "# {}\n\
             cgroup\tn.weight\t-\n\
             debugfs\ttrace\t0400\n\
             dev\tn_dev\t0600\n\
             genl\tn_genl\tv2\n\
             ioctl\tN_IOC_GET\t0x80084e01\n\
             netlink\t30\t-\n\
             param\tlevel\t0644\n\
             proc\tn/\t-\n\
             proc\tn/status\t0444\n\
             sysctl\tlunar/core/n/knob\t0644\n\
             sysfs\t?/n_attr\trw\n\
             sysfs\tkernel/n/\t-\n",
            abi_surface::MARKER
        )
    );
    assert_eq!(coded(&root, "E-ABI"), Vec::<String>::new());
    // Deleting or changing any line of the golden, of every kind, is E-ABI.
    let rows: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(rows.len(), 12);
    for row in &rows {
        let kind = row.split('\t').next().unwrap();
        write(&root, golden, &text.replace(&format!("{row}\n"), ""));
        let found = coded(&root, "E-ABI");
        assert!(
            found.len() == 1 && found[0].contains("is not in abi/surface.txt"),
            "{kind}: {found:?}"
        );
        write(&root, golden, &text.replace(*row, &format!("{row}x")));
        let found = coded(&root, "E-ABI");
        assert!(
            found.len() == 1 && found[0].contains("differs from abi/surface.txt"),
            "{kind}: {found:?}"
        );
    }
    // A golden without its header, or with its rows out of order.
    write(
        &root,
        golden,
        &text.replacen(&format!("# {}\n", abi_surface::MARKER), "", 1),
    );
    assert!(
        coded(&root, "E-ABI")
            .iter()
            .any(|p| p.contains("the first line is not the generated header")),
        "{:?}",
        coded(&root, "E-ABI")
    );
    let mut swapped: Vec<&str> = text.lines().collect();
    swapped.swap(1, 2);
    write(&root, golden, &(swapped.join("\n") + "\n"));
    assert!(
        coded(&root, "E-ABI")
            .iter()
            .any(|p| p.contains("out of order")),
        "{:?}",
        coded(&root, "E-ABI")
    );
    write(&root, golden, &text);
    // A node's mode changed in the source: E-ABI until blessed; a second bless changes
    // nothing.
    write(
        &root,
        "core/n/n.c",
        &SURFACE_C.replace("\"status\", 0444", "\"status\", 0440"),
    );
    let found = coded(&root, "E-ABI");
    assert!(
        found.len() == 1 && found[0].contains("proc n/status 0440 differs from abi/surface.txt"),
        "{found:?}"
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(files(&blessed), [(golden, "written")]);
    assert_eq!(coded(&root, "E-ABI"), Vec::<String>::new());
    let again = bless(&root, &[], &[], today()).unwrap();
    assert!(again.changed.is_empty(), "{:?}", again.changed);
    // A hand-written entry whose leaf no source or patch writes, or an ioctl value no
    // source writes: E-ABI.
    write(
        &root,
        "core/n/manifest.toml",
        &format!(
            "{MANIFEST}[abi]\nsysfs = [\"/sys/kernel/n/missing (0444)\"]\nioctl = [{{ name = \"N_OTHER\", on = \"/dev/n_dev\", value = \"0x80084e02\" }}]\n"
        ),
    );
    let found = coded(&root, "E-ABI");
    assert!(
        found.len() == 2
            && found[0].contains("writes \"missing\" as a string literal")
            && found[1].contains("its value 0x80084e02 as a hex literal"),
        "{found:?}"
    );
    // A source without nodes left: bless removes the golden.
    write(&root, "core/n/manifest.toml", MANIFEST);
    write(
        &root,
        "core/n/n.c",
        "// SPDX-License-Identifier: GPL-2.0-only\nint a;\n",
    );
    let blessed = bless(&root, &[], &[], today()).unwrap();
    assert_eq!(files(&blessed), [(golden, "removed")]);
    assert!(fs::symlink_metadata(root.join(golden)).is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn hand_entries_need_a_literal_outside_comments_and_removed_patch_lines() {
    let root = tree("surface-evidence");
    write(&root, "core/n/n.c", SURFACE_C);
    let hand = |entry: &str, ioctl: &str| {
        write(
            &root,
            "core/n/manifest.toml",
            &format!("{MANIFEST}[abi]\n{entry}\n{ioctl}\n"),
        );
    };
    hand("", "");
    git(&root, &["init", "-q"]);
    bless(&root, &[], &[], today()).unwrap();
    let patch = "core/n/patches/0001-extra.patch";
    let entry = "sysfs = [\"/sys/kernel/n/extra (0444)\"]";
    let ioctl = "ioctl = [{ name = \"N_OTHER\", on = \"/dev/n_dev\", value = \"0x80084e02\" }]";
    hand(entry, ioctl);
    // Written by an added line of a patch and by a source: no E-ABI.
    write(
        &root,
        patch,
        "diff --git a/x.c b/x.c\n--- a/x.c\n+++ b/x.c\n@@ -1,1 +1,2 @@\n int a;\n+\tsysfs_create_file(kobj, \"extra\");\n",
    );
    write(
        &root,
        "core/n/n.c",
        &format!("{SURFACE_C}static const unsigned int n_other = 0x80084e02;\n"),
    );
    assert_eq!(coded(&root, "E-ABI"), Vec::<String>::new());
    // Only a removed line of the patch writes the leaf, only a comment the value.
    write(
        &root,
        patch,
        "diff --git a/x.c b/x.c\n--- a/x.c\n+++ b/x.c\n@@ -1,2 +1,1 @@\n int a;\n-\tsysfs_create_file(kobj, \"extra\");\n",
    );
    write(
        &root,
        "core/n/n.c",
        &format!("{SURFACE_C}/* N_OTHER was 0x80084e02 */\n// \"extra\"\n"),
    );
    let found = coded(&root, "E-ABI");
    assert!(
        found.len() == 2
            && found[0].contains("writes \"extra\" as a string literal")
            && found[1].contains("its value 0x80084e02 as a hex literal"),
        "{found:?}"
    );
    // A netlink protocol needs a string or integer literal; a word of prose is none.
    hand("netlink = [\"30 (n events)\"]", "");
    assert_eq!(coded(&root, "E-ABI"), Vec::<String>::new());
    hand("netlink = [\"events (the n protocol)\"]", "");
    write(
        &root,
        "core/n/n.c",
        &format!("{SURFACE_C}static int events;\n"),
    );
    let found = coded(&root, "E-ABI");
    assert!(
        found.len() == 1 && found[0].contains("as a string or integer literal"),
        "{found:?}"
    );
    // A number in a message is no protocol number.
    hand("netlink = [\"30 (n events)\"]", "");
    write(
        &root,
        "core/n/n.c",
        &format!(
            "{}static void n_log(void) {{ pr_info(\"retry after 30 seconds\"); }}\n",
            SURFACE_C.replace("N_PROTO 30", "N_PROTO 31")
        ),
    );
    // (The golden is stale as well; only the hand entry matters here.)
    let found: Vec<String> = coded(&root, "E-ABI")
        .into_iter()
        .filter(|f| f.contains("[abi]"))
        .collect();
    assert!(
        found.len() == 1 && found[0].contains("writes \"30\" as a string or integer literal"),
        "{found:?}"
    );
    // A comment on an added or a context line of a patch is no evidence either.
    write(&root, "core/n/n.c", SURFACE_C);
    hand(entry, ioctl);
    write(
        &root,
        patch,
        "diff --git a/x.c b/x.c\n--- a/x.c\n+++ b/x.c\n@@ -1,1 +1,2 @@\n int a; /* old node \"extra\" */\n+\t/* ioctl 0x80084e02 */\n",
    );
    let found = coded(&root, "E-ABI");
    assert!(
        found.len() == 2
            && found[0].contains("writes \"extra\" as a string literal")
            && found[1].contains("its value 0x80084e02 as a hex literal"),
        "{found:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

/// A Rust root that declares one sysctl knob with the runtime's macro.
const SYSCTL_RS: &str = "// SPDX-License-Identifier: GPL-2.0-only\nlunar::sysctl! {\n    TABLE {\n        path: (c\"core\", c\"r\"),\n        knob: u32 { default: 0, min: zero, max: int_max },\n    },\n}\n";

#[test]
fn bless_writes_the_rust_nodes_of_the_surface_from_the_scan() {
    let root = tree("surface-rust");
    write(&root, "core/r/manifest.toml", MANIFEST);
    write(&root, "core/r/main.rs", SYSCTL_RS);
    git(&root, &["init", "-q"]);
    let ids = ["core/r".to_string()];
    bless(&root, &ids, &[], today()).unwrap();
    assert_eq!(
        read(&root, "core/r/abi/surface.txt"),
        format!(
            "# {}\nsysctl\tlunar/core/r/knob\t0644\n",
            abi_surface::MARKER
        )
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_targeted_bless_reads_the_facade_table_of_the_runtime_provider() {
    use lunar_plugin_api::scan::{FacadeUse, Fact};
    let root = tree("facade-user");
    write(&root, "core/u/manifest.toml", MANIFEST);
    write(&root, "core/u/main.rs", SYSCTL_RS);
    // The provider has Rust sources: its facade table comes from the scan.
    write(&root, "rust/lunar/lib.rs", "pub fn state() {}\n");
    git(&root, &["init", "-q"]);
    // core/u uses a facade of the runtime; nothing else is selected.
    let ids = ["core/u".to_string()];
    super::bless(&root, &ids, &[], today(), &|_, read| {
        let ids: Vec<&str> = read.iter().map(String::as_str).collect();
        crate::kmi::scan::tests::toy_with(
            &root,
            &ids,
            lunar_plugin_api::scan::ScanView::Full,
            &|_, result| {
                for unit in result.units.iter_mut().filter(|u| u.id == "core/u") {
                    let Some(Fact::Complete { value }) = &mut unit.facts.facade_uses else {
                        panic!("no facade_uses");
                    };
                    let main = value
                        .files
                        .iter_mut()
                        .find(|file| file.path == "main.rs")
                        .expect("no main.rs entry");
                    main.reach = Some(Vec::new());
                    main.uses = vec![FacadeUse {
                        line: 2,
                        krate: "lunar_core".to_string(),
                        item: "state".to_string(),
                        gates: Vec::new(),
                    }];
                }
            },
        )
    })
    .unwrap();
    assert!(read(&root, "core/u/abi/surface.txt").contains("lunar/core/r/knob"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bless_refuses_a_dangling_or_undecodable_surface_golden() {
    let root = tree("surface-stale");
    write(
        &root,
        "core/n/n.c",
        "// SPDX-License-Identifier: GPL-2.0-only\nint a;\n",
    );
    write(&root, "core/n/manifest.toml", MANIFEST);
    git(&root, &["init", "-q"]);
    let golden = root.join("core/n/abi/surface.txt");
    fs::create_dir_all(golden.parent().unwrap()).unwrap();
    // A golden that is a dangling symbolic link: refused like any other link (the unsafe
    // scan of the feature refuses links in it as well).
    std::os::unix::fs::symlink(root.join("nowhere"), &golden).unwrap();
    // The golden step itself sees the link as a golden to remove. The scan refuses
    // the feature for the link, so it takes the complete empty facts of its C source.
    let index = VendorIndex::from_dir_report(&root).unwrap().unwrap();
    let mut feature = index.features["core/n"].clone();
    let facts = FeatureFacts::outside(&feature, "lunar");
    feature.facts = FactState::ready(facts);
    let mut problems = Vec::new();
    assert_eq!(surface_golden(&root, &feature, &mut problems), Some(None));
    assert!(problems.is_empty(), "{problems:?}");
    let err = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
    assert!(
        err.contains("is a symbolic link") || err.contains("does not support symlinks"),
        "{err}"
    );
    assert!(
        fs::symlink_metadata(&golden)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // A golden that is not UTF-8: an error, not taken for the missing file.
    fs::remove_file(&golden).unwrap();
    fs::write(&golden, [0xff, 0xfe, b'\n']).unwrap();
    let err = format!("{:#}", bless(&root, &[], &[], today()).unwrap_err());
    assert!(
        err.contains("core/n/abi/surface.txt: is not UTF-8 text"),
        "{err}"
    );
    assert_eq!(fs::read(&golden).unwrap(), [0xff, 0xfe, b'\n']);
    // A golden whose state cannot be read (a loop of links above it): a refusal, not
    // taken for the missing file.
    fs::remove_dir_all(golden.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("abi", golden.parent().unwrap()).unwrap();
    let mut problems = Vec::new();
    assert_eq!(surface_golden(&root, &feature, &mut problems), None);
    assert!(
        problems.len() == 1 && problems[0].starts_with("core/n/abi/surface.txt: "),
        "{problems:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bless_refuses_a_feature_whose_answer_left_out_a_kind_of_fact() {
    let root = tree("no-fact");
    git(&root, &["init", "-q"]);
    let before = read(&root, "allow/unsafe.toml");
    let ids = ["core/p".to_string()];
    let err = super::bless(&root, &ids, &[], today(), &|_, selected| {
        let ids: Vec<&str> = selected.iter().map(String::as_str).collect();
        crate::kmi::scan::tests::toy_with(
            &root,
            &ids,
            lunar_plugin_api::scan::ScanView::Full,
            &|_, result| {
                for unit in &mut result.units {
                    unit.facts.public_kernel_paths = None;
                }
            },
        )
    })
    .unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "core/p: cannot count the unsafe sources: plugin lunar-rust (vendor:lunar): scan on core/p: malformed: fact public_kernel_paths"
        ),
        "{err:#}"
    );
    assert_eq!(read(&root, "allow/unsafe.toml"), before);
    let _ = fs::remove_dir_all(&root);
}
