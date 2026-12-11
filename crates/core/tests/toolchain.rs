// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use lunar_core::config::Project;
use lunar_core::config::lock::{Lock, LockedSource, LockedToolchain};
use lunar_core::infra::error::ConfigError;
use lunar_core::infra::home::{self, Home};
use lunar_core::infra::remote::{FixtureFetcher, GitRef, TreeEntry};
use lunar_core::source::content::tree_hash;
use lunar_core::source::fetch::{self, repo_key};
use lunar_core::source::toolchain::{
    self, ComponentPlan, FetchOptions, Method, archive_url, dir_name, plan_components,
};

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

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("toolchain-tests")
        .join(name);
    if dir.exists() {
        home::remove_tree(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_tree(dir: &Path) {
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::create_dir_all(dir.join("lib/empty")).unwrap();
    fs::write(dir.join("bin/tool"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(dir.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("README"), "hello\n").unwrap();
    symlink("bin/tool", dir.join("link")).unwrap();
}

fn plan(id: &str) -> Vec<(String, String, String, String)> {
    let project = project();
    plan_components(&project.toolchains, &project.sources[id])
        .unwrap()
        .into_iter()
        .map(|p| (p.component, p.version, p.subdir, p.reference))
        .collect()
}

fn row(
    component: &str,
    version: &str,
    subdir: &str,
    reference: &str,
) -> (String, String, String, String) {
    (
        component.to_string(),
        version.to_string(),
        subdir.to_string(),
        reference.to_string(),
    )
}

#[test]
fn plans_for_all_sources() {
    let common = |clang: &str, reference: &str| {
        vec![
            row("clang", clang, &format!("clang-{clang}"), reference),
            row("build-tools", "", "linux-x86", reference),
            row("kernel-build-tools", "", "linux-x86", reference),
            row("host-sysroot", "", ".", reference),
        ]
    };
    assert_eq!(
        plan("android12-5.10"),
        common("r416183b", "master-kernel-build-2021")
    );
    assert_eq!(
        plan("android13-5.15"),
        common("r450784e", "master-kernel-build-2022")
    );
    assert_eq!(
        plan("android14-6.1"),
        common("r487747c", "main-kernel-build-2023")
    );
    assert_eq!(
        plan("android15-6.6"),
        common("r510928", "main-kernel-build-2024")
    );
    assert_eq!(
        plan("oneplus-sm8650-android14-6.1"),
        common("r487747c", "main-kernel-build-2023")
    );
    assert_eq!(
        plan("android16-6.12"),
        vec![
            row("clang", "r536225", "clang-r536225", "main-kernel-2025"),
            row("clang-tools", "", "linux-x86", "main-kernel-2025"),
            row(
                "rust",
                "1.82.0.p2",
                "linux-x86/1.82.0.p2",
                "main-kernel-2025"
            ),
            row("build-tools", "", "linux-x86", "main-kernel-2025"),
            row("kernel-build-tools", "", "linux-x86", "main-kernel-2025"),
            row("host-sysroot", "", ".", "main-kernel-2025"),
        ]
    );
    assert_eq!(
        plan("android17-6.18"),
        vec![
            row("clang", "r584948c", "clang-r584948c", "main-kernel-2026"),
            row("clang-tools", "", "linux-x86", "main-kernel-2026"),
            row(
                "rust-toolchain",
                "1.91.1.p3",
                "1.91.1.p3",
                "main-kernel-2026"
            ),
            row("build-tools", "", "linux-x86", "main-kernel-2026"),
            row(
                "kernel-build-tools",
                "",
                "linux_musl-x86",
                "main-kernel-2026"
            ),
            row("host-sysroot", "", ".", "main-kernel-2026"),
        ]
    );
}

#[test]
fn plan_repos_come_from_toolchains_toml() {
    let project = project();
    let plans = plan_components(&project.toolchains, &project.sources["android14-6.1"]).unwrap();
    assert_eq!(
        plans[0].repo,
        "https://android.googlesource.com/platform/prebuilts/clang/host/linux-x86"
    );
    assert_eq!(
        plans[2].repo,
        "https://android.googlesource.com/kernel/prebuilts/build-tools"
    );
}

#[test]
fn source_subdir_overrides_toolchains_toml() {
    let project = project();
    let mut source = project.sources["android16-6.12"].clone();
    source
        .toolchain
        .subdirs
        .insert("clang".to_string(), "prebuilt/clang-{version}".to_string());
    let plans = plan_components(&project.toolchains, &source).unwrap();
    assert_eq!(plans[0].subdir, "prebuilt/clang-r536225");
    assert_eq!(plans[1].subdir, "linux-x86");
}

#[test]
fn unpinned_versions_are_config_errors() {
    let project = project();
    let mut source = project.sources["android14-6.1"].clone();
    source.toolchain.clang = lunar_core::config::ClangSpec::Tree;
    let err = plan_components(&project.toolchains, &source).unwrap_err();
    assert!(err.to_string().contains("pinned version"), "{err}");
}

#[test]
fn directory_names_and_urls() {
    let commit = "382db94fa9597402b69e252c36bf9902cc283b82";
    assert_eq!(
        dir_name(commit, "clang-r487747c"),
        "382db94fa959-clang-r487747c"
    );
    assert_eq!(
        dir_name(commit, "linux-x86/1.82.0.p2"),
        "382db94fa959-linux-x86_1.82.0.p2"
    );
    assert_eq!(dir_name(commit, "."), "382db94fa959-root");
    assert_eq!(
        toolchain::toolchain_dir("clang", commit, "clang-r487747c"),
        Path::new("cache/toolchains/clang/382db94fa959-clang-r487747c")
    );
    let base = "https://android.googlesource.com/platform/prebuilts/build-tools";
    assert_eq!(
        archive_url(base, commit, "linux-x86"),
        format!("{base}/+archive/{commit}/linux-x86.tar.gz")
    );
    assert_eq!(
        archive_url(base, commit, "."),
        format!("{base}/+archive/{commit}.tar.gz")
    );
}

#[test]
fn repo_keys() {
    assert_eq!(
        repo_key("https://android.googlesource.com/kernel/common"),
        "android.googlesource.com_kernel_common"
    );
    assert_eq!(
        repo_key("https://github.com/OnePlusOSS/kernel_common.git/"),
        "github.com_OnePlusOSS_kernel_common"
    );
    assert_eq!(
        fetch::bare_repo_path("https://android.googlesource.com/kernel/common"),
        Path::new("cache/git/android.googlesource.com_kernel_common.git")
    );
}

#[test]
fn tag_glob_is_enforced_when_resolving_tags() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let fetcher = FixtureFetcher::new().with_tags(
        "https://android.googlesource.com/kernel/common",
        vec![
            "android14-6.1-2025-05_r3".to_string(),
            "android14-6.1-2025-06_r17".to_string(),
            "android14-6.1-2025-06_r2".to_string(),
            "android15-6.6-2025-06_r1".to_string(),
        ],
    );
    assert_eq!(
        fetch::resolve_tag(source, None, &fetcher).unwrap(),
        "android14-6.1-2025-06_r17"
    );
    assert_eq!(
        fetch::resolve_tag(source, Some("android14-6.1-2025-06_r17"), &fetcher).unwrap(),
        "android14-6.1-2025-06_r17"
    );
    let err = fetch::resolve_tag(source, Some("android15-6.6-2025-06_r1"), &fetcher).unwrap_err();
    assert!(err.chain().any(|c| c.is::<ConfigError>()));
    assert!(err.to_string().contains("tag_glob"), "{err}");
}

#[test]
fn unsupported_source_kinds_are_config_errors() {
    let project = project();
    let source = &project.sources["oneplus-sm8650-android14-6.1"];
    let fetcher = FixtureFetcher::new();
    let err = fetch::resolve_tag(source, None, &fetcher).unwrap_err();
    assert!(err.chain().any(|c| c.is::<ConfigError>()));
    assert!(err.to_string().contains("not supported yet"), "{err}");
}

#[test]
fn content_hash_is_deterministic_and_sensitive() {
    let a = tmp("hash-a");
    let b = tmp("hash-b");
    sample_tree(&a);
    sample_tree(&b);
    let base = tree_hash(&a).unwrap();
    assert_eq!(base.files, 3);
    assert_eq!(base, tree_hash(&b).unwrap());
    assert_eq!(base.sha256.len(), 64);

    fs::set_permissions(b.join("bin/tool"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(b.join("README"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        base,
        tree_hash(&b).unwrap(),
        "only the executable bit matters"
    );
    fs::remove_dir(b.join("lib/empty")).unwrap();
    assert_eq!(
        base,
        tree_hash(&b).unwrap(),
        "empty directories are ignored"
    );

    fs::write(b.join("README"), "hellp\n").unwrap();
    assert_ne!(base.sha256, tree_hash(&b).unwrap().sha256);
    fs::write(b.join("README"), "hello\n").unwrap();
    assert_eq!(base, tree_hash(&b).unwrap());

    fs::set_permissions(b.join("bin/tool"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_ne!(base.sha256, tree_hash(&b).unwrap().sha256, "exec bit");
    fs::set_permissions(b.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();

    fs::remove_file(b.join("link")).unwrap();
    symlink("README", b.join("link")).unwrap();
    assert_ne!(base.sha256, tree_hash(&b).unwrap().sha256, "symlink target");
    fs::remove_file(b.join("link")).unwrap();
    symlink("bin/tool", b.join("link")).unwrap();

    fs::rename(b.join("README"), b.join("README2")).unwrap();
    assert_ne!(base.sha256, tree_hash(&b).unwrap().sha256, "file name");
    fs::rename(b.join("README2"), b.join("README")).unwrap();

    fs::write(b.join("extra"), "").unwrap();
    assert_ne!(base.sha256, tree_hash(&b).unwrap().sha256, "extra file");
}

#[test]
fn read_only_trees_can_be_removed() {
    let dir = tmp("readonly");
    let tree = dir.join("tree");
    sample_tree(&tree);
    let before = tree_hash(&tree).unwrap();
    home::make_read_only(&tree).unwrap();
    let mode = fs::metadata(tree.join("bin")).unwrap().permissions().mode();
    assert_eq!(mode & 0o222, 0);
    assert_eq!(fs::metadata(&tree).unwrap().permissions().mode() & 0o222, 0);
    assert_eq!(before, tree_hash(&tree).unwrap());
    assert!(fs::write(tree.join("README"), "x").is_err());

    let home = Home::new(&dir);
    home.remove_tree("tree").unwrap();
    assert!(!tree.exists());
    home.remove_tree("tree").unwrap();
    assert!(home.remove_tree("../outside").is_err());
}

#[test]
fn missing_subdir_is_reported_with_the_repo_layout() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let plans = plan_components(&project.toolchains, source).unwrap();
    let plan: &ComponentPlan = &plans[1];
    let commit = "4649614b4030ad825f2e94401d04526651f44e88";
    let fetcher = FixtureFetcher::new()
        .with_ref(&plan.repo, &GitRef::Branch(plan.reference.clone()), commit)
        .with_tree(
            &plan.repo,
            ".",
            vec![TreeEntry {
                name: "darwin-x86".to_string(),
                kind: "tree".to_string(),
            }],
        );
    let dir = tmp("missing-subdir");
    let home = Home::new(&dir);
    let mut lock = Lock::default();
    let err = toolchain::fetch_component(
        &home,
        &mut lock,
        plan,
        &fetcher,
        FetchOptions {
            method: Method::Archive,
            update: false,
        },
    )
    .unwrap_err();
    assert!(err.chain().any(|c| c.is::<ConfigError>()), "{err:#}");
    let text = err.to_string();
    assert!(
        text.contains("linux-x86") && text.contains("darwin-x86"),
        "{text}"
    );
    assert!(lock.toolchains.is_empty());
}

#[test]
fn existing_directory_is_verified_against_the_lock() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let plans = plan_components(&project.toolchains, source).unwrap();
    let plan = &plans[1];
    let commit = "4649614b4030ad825f2e94401d04526651f44e88";
    let fetcher = FixtureFetcher::new();
    let dir = tmp("cached");
    let home = Home::new(&dir);
    let target = home
        .join(toolchain::toolchain_dir(
            &plan.component,
            commit,
            &plan.subdir,
        ))
        .unwrap();
    sample_tree(&target);
    let hash = tree_hash(&target).unwrap();
    home::make_read_only(&target).unwrap();

    let mut lock = Lock::default();
    lock.set_toolchain(LockedToolchain {
        component: plan.component.clone(),
        version: plan.version.clone(),
        repo: plan.repo.clone(),
        reference: plan.reference.clone(),
        commit: commit.to_string(),
        subdir: plan.subdir.clone(),
        content_sha256: hash.sha256.clone(),
    });
    let options = FetchOptions {
        method: Method::Auto,
        update: false,
    };
    let fetched = toolchain::fetch_component(&home, &mut lock, plan, &fetcher, options).unwrap();
    assert_eq!(fetched.method, "cached");
    assert_eq!(fetched.commit, commit);
    assert_eq!(fetched.content_sha256, hash.sha256);

    let rows = toolchain::list_installed(&home, &lock).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "installed");

    home::make_writable(&target).unwrap();
    fs::write(target.join("README"), "tampered\n").unwrap();
    let err = toolchain::fetch_component(&home, &mut lock, plan, &fetcher, options).unwrap_err();
    assert!(err.to_string().contains("lunar.lock"), "{err}");
}

#[test]
fn lock_file_is_saved_only_when_changed() {
    let dir = tmp("lock-file");
    assert_eq!(Lock::load(&dir).unwrap(), Lock::default());
    let mut lock = Lock::default();
    lock.set_source(LockedSource {
        id: "android14-6.1".to_string(),
        reference: "refs/tags/android14-6.1-2025-06_r17".to_string(),
        commit: "4649614b4030ad825f2e94401d04526651f44e88".to_string(),
    });
    lock.set_toolchain(LockedToolchain {
        component: "clang".to_string(),
        version: "r487747c".to_string(),
        repo: "https://example.com/clang".to_string(),
        reference: "main-kernel-build-2023".to_string(),
        commit: "382db94fa9597402b69e252c36bf9902cc283b82".to_string(),
        subdir: "clang-r487747c".to_string(),
        content_sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            .to_string(),
    });
    // A toolchain repository other than lunar's defaults must be trusted.
    lock.save(&dir).unwrap_err();
    fs::write(
        dir.join("trust.toml"),
        "schema = 1\ntrusted = [{ url = \"example.com/clang\" }]\n",
    )
    .unwrap();
    assert!(lock.save(&dir).unwrap());
    assert!(!lock.save(&dir).unwrap());
    assert_eq!(Lock::load(&dir).unwrap(), lock);
    let text = fs::read_to_string(dir.join("lunar.lock")).unwrap();
    assert!(text.starts_with(
        "# @generated by lunar. Do not edit; run a lunar fetch or lock command to regenerate.\n"
    ));
}
