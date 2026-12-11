// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::config::{ClangSpec, Generation, Project, RustSpec};
use lunar_core::infra::home::Home;
use lunar_core::infra::remote::FixtureFetcher;
use lunar_core::infra::report::{ItemStatus, Status, overall};
use lunar_core::source::version::{self, UnameRequest};
use lunar_core::source::{self, SyncStatus};

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn project() -> Project {
    Project::load(&fixture_project()).unwrap()
}

fn fetcher(project: &Project) -> FixtureFetcher {
    FixtureFetcher::for_sources(
        &workspace().join("tests/fixtures"),
        project.sources.values(),
    )
}

fn check(project: &Project, id: &str) -> source::SourceCheck {
    source::check_source(&project.sources[id], &fetcher(project), None)
}

#[test]
fn all_sources_pass_check() {
    let project = project();
    assert_eq!(project.sources.len(), 7);
    let fetcher = fetcher(&project);
    let selected: Vec<_> = project.sources.values().collect();
    let checks = source::check_sources(&selected, &fetcher, None);
    assert_eq!(checks.len(), 7);
    for check in &checks {
        let mismatches: Vec<_> = check.mismatches().collect();
        assert_eq!(
            check.status,
            Status::Ok,
            "{}: error={:?} mismatches={mismatches:?}",
            check.id,
            check.error
        );
    }
    let status = overall(checks.iter().map(|c| c.status));
    assert_eq!(status.exit_code(), 0);
}

#[test]
fn tree_values_come_from_the_right_files() {
    let project = project();

    let old = check(&project, "android12-5.10");
    let tree = old.tree.as_ref().unwrap();
    assert_eq!(tree.clang.as_deref(), Some("r416183b"));
    assert_eq!(tree.kmi_generation, Some(9));
    assert_eq!(tree.kernel_version.as_deref(), Some("5.10.269"));
    assert_eq!(
        tree.toolchain_manifest_revision.as_deref(),
        Some("master-kernel-build-2021")
    );

    let android15 = check(&project, "android15-6.6");
    let tree = android15.tree.as_ref().unwrap();
    assert_eq!(tree.branch.as_deref(), Some("android15-6.6"));
    assert_eq!(tree.kmi_generation, Some(8));

    let newest = check(&project, "android17-6.18");
    let tree = newest.tree.as_ref().unwrap();
    assert_eq!(tree.rust, "1.91.1.p3");
    assert_eq!(tree.kmi_generation, Some(5));
    assert!(tree.config_rust && tree.config_gendwarfksyms);

    let ogki = check(&project, "oneplus-sm8650-android14-6.1");
    let tree = ogki.tree.as_ref().unwrap();
    assert_eq!(
        tree.repo,
        "https://github.com/OnePlusOSS/android_kernel_common_oneplus_sm8650"
    );
    assert_eq!(
        tree.reference,
        "refs/heads/oneplus/sm8650_b_16.0.0_oneplus12"
    );
    assert_eq!(tree.kernel_version.as_deref(), Some("6.1.141"));
    assert!(ogki.items.iter().any(|i| i.name == "kernel_dir"
        && i.actual == "kernel_platform/common"
        && i.status == ItemStatus::Ok));
}

#[test]
fn wrong_clang_is_a_mismatch() {
    let mut project = project();
    project
        .sources
        .get_mut("android14-6.1")
        .unwrap()
        .toolchain
        .clang = ClangSpec::Version("r000000".into());
    let result = check(&project, "android14-6.1");
    assert_eq!(result.status, Status::Mismatch);
    assert_eq!(result.status.exit_code(), 4);
    let item = result.mismatches().find(|i| i.name == "clang").unwrap();
    assert_eq!(item.expected, "r000000");
    assert_eq!(item.actual, "r487747c");
}

#[test]
fn other_assertions_are_checked() {
    let mut project = project();
    {
        let source = project.sources.get_mut("android16-6.12").unwrap();
        source.kmi.generation = Generation::Value(7);
        source.toolchain.rust = RustSpec::Version("1.83.0".into());
        source.toolchain.prebuilts_ref = "main-kernel-2024".into();
        source.expect.gendwarfksyms = Some(false);
        source.kernel = "6.6".into();
    }
    let result = check(&project, "android16-6.12");
    let names: Vec<&str> = result.mismatches().map(|i| i.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "prebuilts_ref",
            "kmi_generation",
            "rust",
            "kernel",
            "CONFIG_GENDWARFKSYMS"
        ]
    );
}

#[test]
fn manifest_layout_is_checked() {
    let mut project = project();
    project
        .sources
        .get_mut("oneplus-sm8650-android14-6.1")
        .unwrap()
        .layout
        .kernel_dir = "kernel_platform/msm-kernel".into();
    let result = check(&project, "oneplus-sm8650-android14-6.1");
    assert_eq!(result.status, Status::Mismatch);
    let item = result.mismatches().next().unwrap();
    assert_eq!(item.name, "kernel_dir");
    assert_eq!(item.actual, "kernel_platform/common");
}

#[test]
fn missing_file_is_a_mismatch() {
    let mut project = project();
    project
        .sources
        .get_mut("android13-5.15")
        .unwrap()
        .layout
        .constants
        .file = "build.config.missing".into();
    let result = check(&project, "android13-5.15");
    assert_eq!(result.status, Status::Mismatch);
    assert!(result.mismatches().any(|i| i.name == "layout.constants"));
}

#[test]
fn tree_values_are_reported_not_asserted() {
    let mut project = project();
    {
        let source = project.sources.get_mut("android14-6.1").unwrap();
        source.kmi.generation = Generation::Tree;
        source.toolchain.clang = ClangSpec::Tree;
    }
    let result = check(&project, "android14-6.1");
    assert_eq!(result.status, Status::Ok);
    let clang = result.items.iter().find(|i| i.name == "clang").unwrap();
    assert_eq!(clang.status, ItemStatus::Info);
    assert_eq!(clang.actual, "r487747c");
}

#[test]
fn unreachable_sources_exit_1_but_mismatch_wins() {
    let project = project();
    let result = source::check_source(
        &project.sources["android14-6.1"],
        &FixtureFetcher::new(),
        None,
    );
    assert_eq!(result.status, Status::Unreachable);
    assert!(result.tree.is_none());
    assert_eq!(result.status.exit_code(), 1);
    assert_eq!(
        overall([Status::Unreachable, Status::Mismatch]).exit_code(),
        4
    );
}

#[test]
fn check_results_feed_uname() {
    let project = project();
    let home = Home::new(PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fixture-cache-home"));
    let _ = fs::remove_dir_all(home.root());

    let result = check(&project, "android14-6.1");
    let saved = result.save(&home).unwrap().unwrap();
    assert!(saved.starts_with(home.root()));
    assert!(
        home.root()
            .join("cache/sources/android14-6.1/head/files/kernel/build.config.constants")
            .is_file()
    );

    let tree = source::load_tree(&home, "android14-6.1", None)
        .unwrap()
        .unwrap();
    assert_eq!(tree.kernel_version.as_deref(), Some("6.1.177"));

    let profile = &project.profiles["gki-android14-6.1"];
    let uname = version::compute_uname(&UnameRequest {
        profile,
        source: &project.sources["android14-6.1"],
        name: profile.release_name(&project.config.release),
        version: "2026.10.1".parse().unwrap(),
        kernel_version: tree.kernel_version.as_deref(),
        build_sha: None,
        tree_generation: tree.kmi_generation,
        channel: None,
    })
    .unwrap();
    assert_eq!(
        uname.release.as_deref(),
        Some("6.1.177-android14-11-lunar-2026.10.1")
    );
}

#[test]
fn sync_reports_manifest_revisions() {
    let project = project();
    let selected: Vec<_> = project.sources.values().collect();
    let results = source::sync_sources(&selected, &fetcher(&project));
    for result in &results {
        let expected = if result.id.starts_with("oneplus") {
            SyncStatus::NoManifest
        } else {
            SyncStatus::UpToDate
        };
        assert_eq!(result.status, expected, "{}", result.id);
    }
    let android16 = results.iter().find(|r| r.id == "android16-6.12").unwrap();
    assert_eq!(
        android16.suggested_prebuilts_ref.as_deref(),
        Some("main-kernel-2025")
    );
}

#[test]
fn show_lists_manifest_projects() {
    let project = project();
    let result = source::show_source(
        &project.sources["oneplus-sm8650-android14-6.1"],
        &fetcher(&project),
    );
    assert_eq!(result.manifest_status, Status::Ok);
    assert_eq!(result.projects.len(), 2);
    let kernel = result.projects.iter().find(|p| p.kernel).unwrap();
    assert_eq!(kernel.path.as_deref(), Some("kernel_platform/common"));
    assert_eq!(
        kernel.revision.as_deref(),
        Some("oneplus/sm8650_b_16.0.0_oneplus12")
    );
    let modules = result.projects.iter().find(|p| !p.kernel).unwrap();
    assert_eq!(modules.path.as_deref(), Some("."));

    let offline = source::show_source(
        &project.sources["oneplus-sm8650-android14-6.1"],
        &FixtureFetcher::new(),
    );
    assert_eq!(offline.manifest_status, Status::Unreachable);
    assert!(offline.manifest_error.is_some());
}

#[test]
fn tags_are_filtered_and_sorted() {
    let project = project();
    let fetcher = FixtureFetcher::new().with_tags(
        "https://android.googlesource.com/kernel/common",
        vec![
            "android14-6.1-2025-01_r10".into(),
            "android14-6.1-2024-12_r3".into(),
            "android14-6.1-2025-01_r9".into(),
            "android15-6.6-2025-01_r1".into(),
        ],
    );
    let tags = source::list_tags(&project.sources["android14-6.1"], &fetcher).unwrap();
    assert_eq!(
        tags,
        [
            "android14-6.1-2024-12_r3",
            "android14-6.1-2025-01_r9",
            "android14-6.1-2025-01_r10"
        ]
    );
    assert!(source::list_tags(&project.sources["oneplus-sm8650-android14-6.1"], &fetcher).is_err());
}

#[test]
fn tag_option_is_validated() {
    let project = project();
    assert!(
        source::validate_tag(
            &project.sources["android14-6.1"],
            "android14-6.1-2025-01_r13"
        )
        .is_ok()
    );
    assert!(
        source::validate_tag(
            &project.sources["android14-6.1"],
            "android15-6.6-2025-01_r1"
        )
        .is_err()
    );
    assert!(source::validate_tag(&project.sources["oneplus-sm8650-android14-6.1"], "x").is_err());
}
