// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use lunar_core::build::branch_vendor;
use lunar_core::build::index::VendorIndex;
use lunar_core::build::staged::StagedView;
use lunar_core::build::vendor::{self, VendorInput};
use lunar_core::build::vendor_manifest::{Visibility, VisibilitySource};
use lunar_core::config::Project;
use lunar_core::config::lock::Lock;
use lunar_core::infra::home::Home;

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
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

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("TMPDIR", env!("CARGO_TARGET_TMPDIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

struct Case {
    project: Project,
    home: Home,
    repo: PathBuf,
    base: PathBuf,
}

/// Lets git reach the URL of the lunar vendor of each case through a
/// stand-in for ssh, which serves the case's `vendor-repo` (and its
/// `acme-repo` for the URL of the repository with features `acme`): a lock checks
/// that the commit of a repository with features is on the main branch of
/// its URL, and the tests never use the network. The stand-in finds the
/// case from the directory git runs it in, the temporary repository of
/// the check below the case's home.
fn serve_lunar_url() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vendor-tests");
        fs::create_dir_all(&dir).unwrap();
        let ssh = dir.join("ssh");
        let staging = dir.join(format!("ssh.{}", std::process::id()));
        fs::write(
            &staging,
            "#!/bin/sh
             case \"$2\" in
             \"git-upload-pack 'Lunation-Studio/lunarkernel_vendor_oss.git'\") repo=vendor-repo ;;
             \"git-upload-pack 'example/acme.git'\") repo=acme-repo ;;
             \"git-upload-pack 'example/zeta.git'\") repo=zeta-repo ;;
             *) echo \"unexpected: $2\" >&2; exit 1 ;;
             esac
             here=$(pwd -P)
             while [ \"$here\" != / ] && [ ! -d \"$here/vendor-repo\" ]; do here=$(dirname \"$here\"); done
             exec git upload-pack \"$here/$repo\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&staging, &ssh).unwrap();
        // SAFETY: set once, under `ONCE`, before this test binary locks a
        // vendor; its tests read the environment only through std, whose
        // functions and `Command` take the lock that `set_var` takes.
        unsafe {
            std::env::set_var("GIT_SSH_COMMAND", &ssh);
            std::env::set_var("GIT_SSH_VARIANT", "simple");
        }
    });
}

fn case(name: &str) -> Case {
    serve_lunar_url();
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("vendor-tests")
        .join(name);
    let _ = fs::remove_dir_all(&base);
    let root = base.join("project");
    fs::create_dir_all(&root).unwrap();
    let workspace = fixture_project();
    fs::copy(workspace.join("lunar.toml"), root.join("lunar.toml")).unwrap();
    fs::copy(
        workspace.join("toolchains.toml"),
        root.join("toolchains.toml"),
    )
    .unwrap();
    // The vendor of lunar.toml is trusted, so that `vendor::lock` may lock it.
    fs::copy(workspace.join("trust.toml"), root.join("trust.toml")).unwrap();
    for dir in ["sources", "profiles", "releases", "boards"] {
        copy_dir(&workspace.join(dir), &root.join(dir));
    }
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        lunar_vendor_only(&text).replace("../../../../lunarkernel_vendor_oss", "../vendor-repo"),
    )
    .unwrap();
    let repo = base.join("vendor-repo");
    fs::create_dir_all(repo.join("lunar_info")).unwrap();
    fs::write(repo.join("lunar_info/lunar_info.c"), "committed\n").unwrap();
    fs::write(repo.join("lunar_info/manifest.toml"), "# spec\n").unwrap();
    fs::write(repo.join("other.txt"), "not exported\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let home = Home::new(base.join("home"));
    home.ensure().unwrap();
    Case {
        project: Project::load(&root).unwrap(),
        home,
        repo,
        base,
    }
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

/// The result of `vendor lock` for the lunar vendor.
fn lunar_lock(case: &Case) -> vendor::VendorLockResult {
    match vendor::lock(&case.project, &case.home)
        .unwrap()
        .vendors
        .remove(0)
    {
        vendor::LockedVendorReport::Single(result) => result,
        other => panic!("not the lunar vendor: {other:?}"),
    }
}

#[test]
fn lock_records_the_main_commit_and_warns_when_dirty() {
    let case = case("lock");
    let first = git(&case.repo, &["rev-parse", "main"]);
    let result = lunar_lock(&case);
    assert_eq!(result.commit, first);
    assert!(result.previous.is_none() && result.changed && !result.dirty);
    assert!(result.warnings.is_empty());
    let lock = Lock::load(&case.project.root).unwrap();
    let locked = lock.vendor("lunar").unwrap();
    assert_eq!(locked.commit, first);
    assert_eq!(
        locked.url,
        "git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git"
    );
    assert!(
        fs::read_to_string(case.project.root.join("lunar.lock"))
            .unwrap()
            .contains("vendor = [\n  {\n")
    );

    let again = lunar_lock(&case);
    assert!(!again.changed);

    fs::write(case.repo.join("lunar_info/lunar_info.c"), "edited\n").unwrap();
    fs::write(case.repo.join("new.txt"), "x\n").unwrap();
    let dirty = lunar_lock(&case);
    assert!(dirty.dirty && dirty.dirty_files.len() == 2);
    assert!(
        dirty.warnings[0].contains("uncommitted"),
        "{:?}",
        dirty.warnings
    );
    assert_eq!(dirty.commit, first);

    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "second"]);
    let second = git(&case.repo, &["rev-parse", "main"]);
    let moved = lunar_lock(&case);
    assert!(moved.changed && !moved.dirty);
    assert_eq!(moved.previous.as_deref(), Some(first.as_str()));
    assert_eq!(moved.commit, second);
}

#[test]
fn show_reports_the_state() {
    let case = case("show");
    let state = |case: &Case| {
        let mut shown = vendor::show(&case.project, &case.home).unwrap().vendors;
        assert_eq!(shown.len(), 1);
        shown.remove(0)
    };
    let shown = state(&case);
    assert!(shown.local_exists && shown.locked_commit.is_none());
    assert!(shown.state.starts_with("not locked"), "{}", shown.state);

    vendor::lock(&case.project, &case.home).unwrap();
    let shown = state(&case);
    assert_eq!(shown.state, "in sync");
    assert_eq!(shown.locked_commit, shown.local_main);
    assert_eq!(shown.local_head, shown.local_main);
    assert!(shown.locked_commit_present && !shown.dirty);

    fs::write(case.repo.join("other.txt"), "changed\n").unwrap();
    let shown = state(&case);
    assert!(shown.dirty);
    assert!(
        shown.state.contains("working tree has changes"),
        "{}",
        shown.state
    );

    git(&case.repo, &["commit", "-q", "-a", "-m", "second"]);
    let shown = state(&case);
    assert_eq!(shown.state, "local main differs from the lock");
    assert_ne!(shown.locked_commit, shown.local_main);
}

#[test]
fn locked_stage_exports_the_committed_files_of_the_listed_features() {
    let case = case("stage-locked");
    let staging = case.base.join("work/vendor");
    let err = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &names(&["lunar_info"]),
        &staging,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("lunar vendor lock"), "{err}");

    vendor::lock(&case.project, &case.home).unwrap();
    fs::write(case.repo.join("lunar_info/lunar_info.c"), "uncommitted\n").unwrap();
    let staged = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &names(&["lunar_info"]),
        &staging,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(staged.view.join("lunar_info/lunar_info.c")).unwrap(),
        "committed\n"
    );
    assert!(!staged.view.join("other.txt").exists());
    assert!(!staging.with_extension("tar").exists());
    assert!(!staged.records[0].record.dirty && staged.records[0].record.path.is_none());
    assert_eq!(
        staged.records[0].record.commit.as_deref(),
        Some(git(&case.repo, &["rev-parse", "main"]).as_str())
    );

    let err = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &names(&["lunar_info", "missing"]),
        &staging,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("missing"), "{err:#}");
}

#[test]
fn locked_stage_rejects_symlinks_and_missing_commits() {
    let case = case("stage-symlink");
    std::os::unix::fs::symlink("lunar_info.c", case.repo.join("lunar_info/link.c")).unwrap();
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "link"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let staging = case.base.join("work/vendor");
    let err = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &names(&["lunar_info"]),
        &staging,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("symbolic link"), "{err}");

    let mut lock = Lock::load(&case.project.root).unwrap();
    lock.vendors[0].commit = "0".repeat(40);
    lock.save(&case.project.root).unwrap();
    let err = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &names(&["lunar_info"]),
        &staging,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("is not in"), "{err}");
}

#[test]
fn dir_stage_copies_the_working_tree_and_records_dirty() {
    let case = case("stage-dir");
    fs::write(case.repo.join("lunar_info/lunar_info.c"), "uncommitted\n").unwrap();
    let staging = case.base.join("work/vendor");
    let staged = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
        &VendorIndex::default(),
        &names(&["lunar_info"]),
        &staging,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(staged.view.join("lunar_info/lunar_info.c")).unwrap(),
        "uncommitted\n"
    );
    assert!(!staged.view.join("other.txt").exists());
    assert!(!staged.view.join("lunar_info").is_symlink());
    assert!(staged.records[0].record.dirty && staged.records[0].record.commit.is_none());
    assert_eq!(
        staged.records[0].record.path.as_deref(),
        Some(case.repo.to_str().unwrap())
    );
    assert_eq!(
        staged.records[0].record.head.as_deref(),
        Some(git(&case.repo, &["rev-parse", "HEAD"]).as_str())
    );

    let err = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
        &VendorIndex::default(),
        &names(&["nope"]),
        &staging,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("nope"), "{err}");
}

#[test]
fn single_files_such_as_blocklists_are_staged_from_the_tree_and_from_the_lock() {
    let case = case("stage-files");
    fs::create_dir_all(case.repo.join("blocklists")).unwrap();
    fs::write(case.repo.join("blocklists/a.toml"), "committed\n").unwrap();
    fs::write(case.repo.join("blocklists/b.toml"), "not requested\n").unwrap();
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "lists"]);
    vendor::lock(&case.project, &case.home).unwrap();
    fs::write(case.repo.join("blocklists/a.toml"), "uncommitted\n").unwrap();
    let staging = case.base.join("work/vendor");
    let wanted = names(&["lunar_info", "blocklists/a.toml"]);

    let staged = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &wanted,
        &staging,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(staged.view.join("blocklists/a.toml")).unwrap(),
        "committed\n"
    );
    assert!(!staged.view.join("blocklists/b.toml").exists());

    let staged = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
        &VendorIndex::default(),
        &wanted,
        &staging,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(staged.view.join("blocklists/a.toml")).unwrap(),
        "uncommitted\n"
    );
    assert!(!staged.view.join("blocklists/b.toml").exists());

    let err = vendor::stage(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
        &VendorIndex::default(),
        &names(&["blocklists/missing.toml"]),
        &staging,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("blocklists/missing.toml"), "{err}");
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Adds two v2 features split from one old feature (both list the alias
/// `lunar_demo_fs`), a v2 feature with one alias, a subsystem.toml and a
/// shared include directory to the case's vendor repository.
fn add_v2_features(repo: &Path) {
    write(
        &repo.join("fs/f2fs/demo_prio/manifest.toml"),
        "name = \"demo_prio\"\naliases = [\"lunar_demo_fs\"]\n",
    );
    write(&repo.join("fs/f2fs/demo_prio/config.toml"), "[demo_prio]\n");
    write(&repo.join("fs/f2fs/demo_prio/build.toml"), "[[object]]\n");
    write(
        &repo.join("fs/f2fs/demo_prio/demo_prio.c"),
        "int demo_prio;\n",
    );
    write(
        &repo.join("fs/erofs/demo_stats/manifest.toml"),
        "name = \"demo_stats\"\naliases = [\"lunar_demo_fs\"]\n[origin]\nkind = \"original\"\n",
    );
    write(
        &repo.join("fs/erofs/demo_stats/sub/demo_stats.c"),
        "int demo_stats;\n",
    );
    write(
        &repo.join("core/info/manifest.toml"),
        "aliases = [\"old_info\"]\n",
    );
    write(
        &repo.join("fs/subsystem.toml"),
        "title = \"File systems\"\n",
    );
    write(&repo.join("include/lunar/demo_stats.h"), "#define X 1\n");
    write(&repo.join("include/x/manifest.toml"), "not toml [\n");
}

fn check_index(index: &VendorIndex) {
    assert_eq!(
        index.features.keys().collect::<Vec<_>>(),
        [
            "core/info",
            "fs/erofs/demo_stats",
            "fs/f2fs/demo_prio",
            "lunar_info"
        ]
    );
    assert!(index.problems.is_empty(), "{:?}", index.problems);
    assert!(index.has_include);
    let prio = &index.features["fs/f2fs/demo_prio"];
    assert_eq!(
        prio.texts.keys().collect::<Vec<_>>(),
        ["build.toml", "config.toml", "manifest.toml"]
    );
    assert_eq!(prio.texts["config.toml"], "[demo_prio]\n");
    assert_eq!(
        prio.paths,
        ["build.toml", "config.toml", "demo_prio.c", "manifest.toml"]
    );
    assert_eq!(
        index.features["fs/erofs/demo_stats"].paths,
        ["manifest.toml", "sub/demo_stats.c"]
    );
    let info = &index.features["lunar_info"];
    assert_eq!(info.texts["manifest.toml"], "# spec\n");
    assert_eq!(info.paths, ["lunar_info.c", "manifest.toml"]);
    assert_eq!(
        index.subsystems.get("fs").map(String::as_str),
        Some("title = \"File systems\"\n")
    );
    assert_eq!(
        index.aliases["lunar_demo_fs"],
        ["fs/erofs/demo_stats", "fs/f2fs/demo_prio"]
    );
    assert_eq!(index.aliases["old_info"], ["core/info"]);
}

#[test]
fn the_index_reads_a_locked_commit_and_a_working_tree() {
    let case = case("index");
    add_v2_features(&case.repo);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "v2"]);
    vendor::lock(&case.project, &case.home).unwrap();
    // Uncommitted changes are seen by the working-tree index only.
    write(
        &case.repo.join("mm/x/manifest.toml"),
        "name = \"Incomplete\"\n",
    );

    let locked = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    check_index(&locked);

    let tree = vendor::index(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
    )
    .unwrap();
    assert!(tree.features.contains_key("mm/x"));
    fs::remove_dir_all(case.repo.join("mm")).unwrap();
    let tree = VendorIndex::from_dir(&case.repo).unwrap();
    check_index(&tree);
}

#[test]
fn every_read_of_a_repository_with_features_needs_features_in_trust_toml() {
    let case = case("read-features");
    write(&case.repo.join("vendor.toml"), VENDOR_TOML);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "vendor.toml"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let path = case.project.root.join("trust.toml");
    let trusted = fs::read_to_string(&path).unwrap();
    fs::write(&path, trusted.replace("    features = true,\n", "")).unwrap();
    let refused = |err: anyhow::Error| {
        assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
        let report = lunar_core::infra::error::error_report(&err);
        assert_eq!(report.at.as_deref(), Some("lunar.toml: vendor lunar"));
        assert_eq!(
            report.next,
            ["lunar trust add 'github.com/Lunation-Studio/lunarkernel_vendor_oss' --features"]
        );
        assert!(
            format!("{err:#}").contains(
                "github.com/Lunation-Studio/lunarkernel_vendor_oss puts code into the kernel build, but trust.toml has no features = true for it"
            ),
            "{err:#}"
        );
    };
    // The locked commit, a working tree of --vendor-dir (by the URL of its
    // lunar.toml entry), the local clone that `vendor list` and `check`
    // read, and the staging of a build.
    refused(vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap_err());
    refused(
        vendor::index(
            &case.project,
            &case.home,
            &VendorInput::dir(case.repo.clone()),
        )
        .unwrap_err(),
    );
    refused(vendor::tree_to_read(&case.project, None).unwrap_err());
    let staging = case.base.join("staging");
    for input in [VendorInput::locked(), VendorInput::dir(case.repo.clone())] {
        refused(
            vendor::stage(
                &case.project,
                &case.home,
                &input,
                &VendorIndex::default(),
                &[],
                &staging,
            )
            .unwrap_err(),
        );
    }
    // `vendor show` still shows the lock and the clone, but not what the
    // vendor.toml of the working tree says, and the command that adds it.
    let shown = vendor::show(&case.project, &case.home).unwrap().vendors;
    let lunar = shown.iter().find(|v| v.id == "lunar").unwrap();
    assert!(
        lunar.manifest.is_none() && lunar.error.is_none(),
        "{lunar:?}"
    );
    assert!(
        lunar.locked_commit.is_some() && lunar.local_exists,
        "{lunar:?}"
    );
    assert_eq!(
        lunar.state,
        "in sync; trust.toml has no features = true for \
         github.com/Lunation-Studio/lunarkernel_vendor_oss, so its vendor.toml is not read (lunar \
         trust add 'github.com/Lunation-Studio/lunarkernel_vendor_oss' --features)"
    );
    // With the flag every read passes.
    fs::write(&path, &trusted).unwrap();
    let shown = vendor::show(&case.project, &case.home).unwrap().vendors;
    let lunar = shown.iter().find(|v| v.id == "lunar").unwrap();
    assert!(
        lunar.manifest.is_some() && lunar.state == "in sync",
        "{lunar:?}"
    );
    vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    vendor::index(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
    )
    .unwrap();
    vendor::tree_to_read(&case.project, None).unwrap();
}

const VENDOR_TOML: &str = "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nskip = [\"prototype\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

#[test]
fn vendor_toml_skip_hides_top_level_directories_from_the_index() {
    let case = case("skip");
    write(
        &case.repo.join("prototype/x/manifest.toml"),
        "name = \"Incomplete\"\n",
    );
    write(&case.repo.join("vendor.toml"), VENDOR_TOML);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "skip"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let tree = VendorIndex::from_dir(&case.repo).unwrap();
    for index in [&locked, &tree] {
        assert_eq!(index.features.keys().collect::<Vec<_>>(), ["lunar_info"]);
        assert_eq!(index.vendor.as_ref().unwrap().skip, ["prototype"]);
    }
    // Without vendor.toml only the reserved directories are skipped.
    fs::remove_file(case.repo.join("vendor.toml")).unwrap();
    let tree = VendorIndex::from_dir(&case.repo).unwrap();
    assert!(tree.features.contains_key("prototype/x") && tree.vendor.is_none());
    // A broken vendor.toml stops the index.
    write(&case.repo.join("vendor.toml"), "schema = 1\n");
    let err = format!("{:#}", VendorIndex::from_dir(&case.repo).unwrap_err());
    assert!(
        err.contains("vendor.toml: ") && err.contains("missing field `id`"),
        "{err}"
    );
}

#[test]
fn vendor_check_reports_vendor_toml_problems() {
    let case = case("check-vendor");
    let codes = |case: &Case| -> Vec<String> {
        vendor::check(&case.project, &case.home, &case.repo, &[], None)
            .unwrap()
            .problems()
            .filter(|p| p.code == "E-VENDOR")
            .map(|p| p.message.clone())
            .collect()
    };
    assert_eq!(codes(&case).len(), 1, "missing");
    write(&case.repo.join("vendor.toml"), VENDOR_TOML);
    assert!(codes(&case).is_empty());
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("id = \"lunar\"", "id = \"qcom\""),
    );
    assert!(codes(&case)[0].contains("does not match"));
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"prototype\"", "\"include\""),
    );
    let found = codes(&case);
    assert!(found[0].contains("always skip"), "{found:?}");
}

#[test]
fn aliases_expand_to_every_listed_id_and_warn() {
    let case = case("aliases");
    add_v2_features(&case.repo);
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let resolved = index
        .resolve(&names(&[
            "lunar_info",
            "lunar_demo_fs",
            "old_info",
            "core/info",
        ]))
        .unwrap();
    assert_eq!(
        resolved.ids(),
        [
            "lunar_info",
            "fs/erofs/demo_stats",
            "fs/f2fs/demo_prio",
            "core/info",
            "core/info"
        ]
    );
    assert!(!resolved.names[0].is_alias() && resolved.names[1].is_alias());
    assert_eq!(resolved.warnings.len(), 2, "{:?}", resolved.warnings);
    assert!(
        resolved.warnings[0]
            .contains("lunar_demo_fs is an alias of fs/erofs/demo_stats, fs/f2fs/demo_prio"),
        "{:?}",
        resolved.warnings
    );
    assert!(
        index
            .resolve(&names(&["lunar_info"]))
            .unwrap()
            .warnings
            .is_empty()
    );

    let err = index
        .resolve(&names(&["lunar_inf", "info", "zzzzzzzz"]))
        .unwrap_err();
    assert_eq!(err.problems.len(), 3, "{err}");
    assert!(
        err.problems[0].contains("did you mean lunar_info?"),
        "{err}"
    );
    assert!(err.problems[1].contains("did you mean core/info"), "{err}");
    assert!(
        err.problems[2].ends_with("zzzzzzzz does not exist in the vendor source"),
        "{err}"
    );
}

#[test]
fn alias_collisions_are_relation_errors() {
    let case = case("alias-collisions");
    add_v2_features(&case.repo);
    write(
        &case.repo.join("core/hooks/manifest.toml"),
        "aliases = [\"lunar_info\", \"Bad-Name\", \"twice\", \"twice\", \"core/info\"]\n",
    );
    write(&case.repo.join("core/bad/manifest.toml"), "aliases = 3\n");
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let problems: Vec<String> = index.problems.iter().map(ToString::to_string).collect();
    let expected = [
        "E-PARSE error core/bad/manifest.toml:1 ",
        "E-REL error core/hooks/manifest.toml alias lunar_info is also the ID of a feature",
        "E-REL error core/hooks/manifest.toml alias \"Bad-Name\" is not an old feature name",
        "E-REL error core/hooks/manifest.toml alias twice is listed more than once",
        "E-REL error core/hooks/manifest.toml alias core/info is also the ID of a feature",
    ];
    assert_eq!(problems.len(), expected.len(), "{problems:#?}");
    for (problem, expected) in problems.iter().zip(expected) {
        assert!(problem.starts_with(expected), "{problem}");
    }
    assert!(index.problems.iter().all(|p| p.is_error()));
    assert_eq!(index.aliases["twice"], ["core/hooks"]);
    assert!(!index.aliases.contains_key("lunar_info"));
    // The ID wins over the colliding alias.
    let resolved = index.resolve(&names(&["lunar_info"])).unwrap();
    assert_eq!(resolved.ids(), ["lunar_info"]);
    // An unknown name mentions the manifests that could not be read.
    let err = index.resolve(&names(&["nothing_like_it"])).unwrap_err();
    assert!(
        err.to_string()
            .contains("1 manifest.toml file(s) could not be read"),
        "{err}"
    );
}

#[test]
fn nested_ids_and_the_include_directory_are_exported() {
    let case = case("stage-nested");
    add_v2_features(&case.repo);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "v2"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let staging = case.base.join("work/vendor");
    let wanted = names(&["fs/erofs/demo_stats", "lunar_info", "include"]);
    for input in [VendorInput::locked(), VendorInput::dir(case.repo.clone())] {
        let staged = vendor::stage(
            &case.project,
            &case.home,
            &input,
            &VendorIndex::default(),
            &wanted,
            &staging,
        )
        .unwrap();
        assert!(
            staged
                .view
                .join("fs/erofs/demo_stats/sub/demo_stats.c")
                .is_file()
        );
        assert!(
            staged
                .view
                .join("fs/erofs/demo_stats/manifest.toml")
                .is_file()
        );
        assert!(staged.view.join("lunar_info/lunar_info.c").is_file());
        assert!(staged.view.join("include/lunar/demo_stats.h").is_file());
        assert!(!staged.view.join("fs/f2fs").exists());
        assert!(!staged.view.join("fs/subsystem.toml").exists());
    }
}

const MEMBER_TOML: &str = "schema = 1\nid = \"lunar-x\"\nname = \"Member\"\nnamespace = \"oems/x\"\nvisibility = \"private\"\nbranches = [\"android14-6.1\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

/// A v2 feature at `id` with the given extra manifest lines and one bool
/// option.
fn v2_feature(repo: &Path, id: &str, manifest: &str) {
    let name = id.rsplit('/').next().unwrap();
    let mut text = format!("name = \"{name}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n");
    if !manifest.contains("[origin]") {
        text.push_str("[origin]\nkind = \"original\"\n");
    }
    if !manifest.contains("[support]") {
        text.push_str("[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n");
    }
    text.push_str(manifest);
    write(&repo.join(id).join("manifest.toml"), &text);
    write(
        &repo.join(id).join("config.toml"),
        "[enable]\ndescription = \"A fixture.\"\n",
    );
    write(&repo.join(id).join("build.toml"), "");
}

/// A public root vendor with the private member `lunar-x` at `oems/x`.
fn member_case(name: &str) -> Case {
    let case = case(name);
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/x\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(&case.repo.join("oems/x/vendor.toml"), MEMBER_TOML);
    case
}

fn problems_with(case: &Case, code: &str) -> Vec<String> {
    vendor::check(&case.project, &case.home, &case.repo, &[], None)
        .unwrap()
        .problems()
        .filter(|p| p.code == code)
        .map(|p| format!("{}: {}", p.file, p.message))
        .collect()
}

#[test]
fn features_belong_to_the_vendor_with_the_longest_directory() {
    let case = member_case("members-index");
    v2_feature(&case.repo, "core/a", "");
    v2_feature(&case.repo, "oems/x/mm/b", "");
    v2_feature(&case.repo, "oems/xy/c", "");
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    assert_eq!(
        index.vendors.iter().map(|v| v.id()).collect::<Vec<_>>(),
        ["lunar", "lunar-x"]
    );
    assert_eq!(index.vendor_of("core/a"), "lunar");
    assert_eq!(index.vendor_of("oems/x/mm/b"), "lunar-x");
    // A directory that merely shares the prefix is not inside the member.
    assert_eq!(index.vendor_of("oems/xy/c"), "lunar");
    assert!(index.may_depend("lunar-x", "lunar"));
    assert!(!index.may_depend("lunar", "lunar-x"));
}

#[test]
fn hard_relations_into_a_vendor_that_is_not_required_are_errors() {
    let case = member_case("members-rel");
    v2_feature(&case.repo, "oems/x/mm/b", "");
    for (id, relation) in [
        ("core/req", "requires"),
        ("core/coreq", "corequires"),
        ("core/after", "after"),
        ("core/opt", "optional"),
        ("core/conf", "conflicts"),
    ] {
        v2_feature(
            &case.repo,
            id,
            &format!("[relations]\n{relation} = [\"oems/x/mm/b\"]\n"),
        );
    }
    // The member requires lunar, so it may depend on lunar's features.
    v2_feature(
        &case.repo,
        "oems/x/mm/up",
        "[relations]\nrequires = [\"core/opt\"]\n",
    );
    let found: Vec<String> = problems_with(&case, "E-REL")
        .into_iter()
        .filter(|m| m.contains("does not require"))
        .collect();
    assert_eq!(found.len(), 3, "{found:?}");
    for id in ["core/req/", "core/coreq/", "core/after/"] {
        assert!(found.iter().any(|m| m.starts_with(id)), "{id}: {found:?}");
    }
    assert!(found[0].contains("vendor lunar-x, which vendor lunar does not require"));
}

#[test]
fn feature_branches_origin_and_symbols_are_checked_across_vendors() {
    let case = member_case("members-feature-rules");
    v2_feature(
        &case.repo,
        "oems/x/mm/b",
        "[support]\nmodes = [\"builtin\"]\nbranches = [\"android16-6.12\"]\n",
    );
    // A root feature whose ID derives the member feature's symbol
    // (LUNAR_X_MM_B).
    v2_feature(&case.repo, "x/mm/b", "");
    v2_feature(
        &case.repo,
        "core/rev",
        "[origin]\nkind = \"reverse\"\nvendor = \"xiaomi\"\nbasis = [\"stock image\"]\n",
    );
    let branch = problems_with(&case, "E-BRANCH");
    assert!(
        branch
            .iter()
            .any(|m| m.contains("outside the branches of vendor lunar-x")),
        "{branch:?}"
    );
    let origin = problems_with(&case, "E-ORIGIN");
    assert!(
        origin
            .iter()
            .any(|m| m.starts_with("core/rev/") && m.contains("its vendor lunar is")),
        "{origin:?}"
    );
    let dup = problems_with(&case, "E-SYM-DUP");
    assert!(
        dup.iter()
            .any(|m| m.contains("oems/x/mm/b (enable, vendor lunar-x)")),
        "{dup:?}"
    );
    // The member is private, so its reverse-engineered features are fine.
    write(
        &case.repo.join("vendor.toml"),
        &format!("{VENDOR_TOML}members = [\"oems/x\"]\n"),
    );
    assert!(problems_with(&case, "E-ORIGIN").is_empty());
}

/// Declares `visibility` at the top of the `manifest.toml` of `id`.
fn set_visibility(repo: &Path, id: &str, visibility: &str) {
    let path = repo.join(id).join("manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    write(&path, &format!("visibility = \"{visibility}\"\n{text}"));
}

#[test]
fn features_take_their_own_visibility_or_their_vendors() {
    let case = member_case("visibility-effective");
    for id in ["core/inherit", "core/own", "oems/x/inherit", "oems/x/own"] {
        v2_feature(&case.repo, id, "");
    }
    set_visibility(&case.repo, "core/own", "private");
    set_visibility(&case.repo, "oems/x/own", "public");
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    assert_eq!(
        index.visibility_of("core/inherit"),
        Some((Visibility::Public, VisibilitySource::Vendor))
    );
    assert_eq!(
        index.visibility_of("core/own"),
        Some((Visibility::Private, VisibilitySource::Feature))
    );
    assert_eq!(
        index.visibility_of("oems/x/inherit"),
        Some((Visibility::Private, VisibilitySource::Vendor))
    );
    assert_eq!(
        index.visibility_of("oems/x/own"),
        Some((Visibility::Public, VisibilitySource::Feature))
    );
    // The release gate goes by the same visibility.
    let private: Vec<String> = vendor::private_features(
        &index,
        ["core/inherit", "core/own", "oems/x/inherit", "oems/x/own"],
    )
    .into_iter()
    .map(|f| format!("{} {}", f.id, f.vendor))
    .collect();
    assert_eq!(private, ["core/own lunar", "oems/x/inherit lunar-x"]);
    // Any other value is a parse error of the manifest.
    set_visibility(&case.repo, "core/inherit", "secret");
    let parse = problems_with(&case, "E-PARSE");
    assert!(
        parse
            .iter()
            .any(|m| m.starts_with("core/inherit/") && m.contains("secret")),
        "{parse:?}"
    );
}

#[test]
fn reverse_features_must_not_inherit_public_visibility() {
    let case = member_case("visibility-origin");
    let reverse = "[origin]\nkind = \"reverse\"\nvendor = \"xiaomi\"\nbasis = [\"stock image\"]\n";
    v2_feature(&case.repo, "core/inherited", reverse);
    v2_feature(&case.repo, "core/declared", reverse);
    v2_feature(&case.repo, "oems/x/member", reverse);
    set_visibility(&case.repo, "core/declared", "public");
    let origin = problems_with(&case, "E-ORIGIN");
    assert_eq!(origin.len(), 1, "{origin:?}");
    assert!(
        origin[0].starts_with("core/inherited/")
            && origin[0].contains("its vendor lunar is")
            && origin[0].contains("declare visibility"),
        "{origin:?}"
    );
}

#[test]
fn public_features_must_not_need_private_ones() {
    let case = member_case("visibility-relations");
    v2_feature(&case.repo, "core/secret", "");
    set_visibility(&case.repo, "core/secret", "private");
    v2_feature(&case.repo, "core/open", "");
    for (id, relation) in [
        ("core/req", "requires"),
        ("core/coreq", "corequires"),
        ("core/opt", "optional"),
        ("core/after", "after"),
        ("core/conf", "conflicts"),
    ] {
        v2_feature(
            &case.repo,
            id,
            &format!("[relations]\n{relation} = [\"core/secret\", \"core/open\"]\n"),
        );
    }
    // A private feature may need another private one.
    v2_feature(
        &case.repo,
        "core/hidden",
        "[relations]\nrequires = [\"core/secret\"]\n",
    );
    set_visibility(&case.repo, "core/hidden", "private");
    // A public feature of the private member needs a feature that is
    // private through the member.
    v2_feature(&case.repo, "oems/x/inner", "");
    v2_feature(
        &case.repo,
        "oems/x/shown",
        "[relations]\nrequires = [\"oems/x/inner\"]\n",
    );
    set_visibility(&case.repo, "oems/x/shown", "public");
    let found = problems_with(&case, "E-VISIBILITY");
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(
        found[0].starts_with("core/coreq/")
            && found[0].contains(
                "relations.corequires entry core/secret is private (its manifest.toml says so)"
            ),
        "{found:?}"
    );
    assert!(found[1].starts_with("core/req/"), "{found:?}");
    assert!(
        found[2].starts_with("oems/x/shown/")
            && found[2].contains("oems/x/inner is private (its vendor lunar-x is)"),
        "{found:?}"
    );
    // Without the declaration the member's feature is private too.
    let path = case.repo.join("oems/x/shown/manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    write(&path, &text.replace("visibility = \"public\"\n", ""));
    assert_eq!(problems_with(&case, "E-VISIBILITY").len(), 2);
}

#[test]
fn member_namespaces_and_vendor_dependencies_stop_the_index() {
    let case = member_case("members-errors");
    v2_feature(&case.repo, "core/a", "");
    let stop = |case: &Case| -> (String, String) {
        let err = VendorIndex::from_dir(&case.repo).unwrap_err();
        let code = lunar_core::infra::error::error_report(&err)
            .code
            .to_string();
        (code, format!("{err:#}"))
    };
    let member = case.repo.join("oems/x/vendor.toml");

    write(&member, &MEMBER_TOML.replace("\"oems/x\"", "\"oems/y\""));
    let (code, err) = stop(&case);
    assert_eq!(code, "vendor.namespace_conflict", "{err}");
    assert!(err.contains("must be the member's directory"), "{err}");

    write(&member, MEMBER_TOML);
    write(&case.repo.join("soc/q/vendor.toml"), MEMBER_TOML);
    let (code, err) = stop(&case);
    assert_eq!(code, "vendor.namespace_conflict", "{err}");
    assert!(err.contains("does not list"), "{err}");
    fs::remove_dir_all(case.repo.join("soc")).unwrap();

    write(
        &member,
        &MEMBER_TOML.replace("[\"lunar\"]", "[\"lunar\", \"qcom\"]"),
    );
    let (code, err) = stop(&case);
    assert_eq!(code, "vendor.dependency_invalid", "{err}");
    assert!(
        err.contains("requires names vendor qcom, which is not loaded"),
        "{err}"
    );

    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/x\"]\nrequires = [\"lunar-x\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(&member, MEMBER_TOML);
    let (code, err) = stop(&case);
    assert_eq!(code, "vendor.dependency_invalid", "{err}");
    assert!(err.contains("cycle"), "{err}");

    write(
        &case.repo.join("vendor.toml"),
        &format!("{VENDOR_TOML}members = [\"oems/x\"]\n"),
    );
    write(&member, &MEMBER_TOML.replace("\"private\"", "\"public\""));
    let (code, err) = stop(&case);
    assert_eq!(code, "vendor.manifest_invalid", "{err}");
    assert!(err.contains("cannot be more visible"), "{err}");

    write(
        &member,
        &MEMBER_TOML.replace("android14-6.1", "android15-6.6"),
    );
    let ok = VendorIndex::from_dir(&case.repo);
    // The root vendor serves every branch, so any member branch is inside it.
    assert!(ok.is_ok(), "{:#}", ok.unwrap_err());
}

#[test]
fn the_hw_placement_rules_apply_to_every_vendor() {
    let case = member_case("members-hw");
    let binds = "[boot]\nbinds = { of = [\"acme,demo\"] }\n";
    // The root vendor has no hw/: its driver with binds is still reported.
    v2_feature(&case.repo, "drivers/gpio/root_drv", binds);
    // The member keeps its hardware drivers in oems/x/hw/.
    v2_feature(&case.repo, "oems/x/hw/moved", "");
    v2_feature(&case.repo, "oems/x/drivers/left", binds);
    let found = problems_with(&case, "E-HW-BINDS");
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(
        found.iter().any(
            |p| p.contains("drivers/gpio/root_drv writes [boot] binds outside a hw/ directory")
        ),
        "{found:?}"
    );
    assert!(
        found.iter().any(|p| p.contains(
            "oems/x/hw/moved is a hardware driver under oems/x/hw/ but has no [boot] binds"
        )),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|p| p.contains("oems/x/drivers/left writes [boot] binds outside a hw/ directory")),
        "{found:?}"
    );
}

const QCOM_URL: &str = "https://git.example.com/src-qcom";

/// [`case`] with the vendor `qcom`, a source repository at `src-qcom`
/// locked per KMI branch, whose `lunar/android14-6.1` branch holds a module
/// group of the scripts at `rf/tap`; `edit` changes lunar.toml.
fn branch_case(name: &str) -> (Case, PathBuf) {
    let mut case = case(name);
    let text = fs::read_to_string(case.project.root.join("lunar.toml")).unwrap();
    let text = text.replacen(
        "vendor = [\n",
        &format!(
            "vendor = [\n  {{ id = \"qcom\", local = \"../src-qcom\", ref = \"refs/heads/lunar/{{branch}}\", url = \"{QCOM_URL}\" }},\n"
        ),
        1,
    );
    fs::write(case.project.root.join("lunar.toml"), text).unwrap();
    case.project = Project::load(&case.project.root).unwrap();
    let src = case.base.join("src-qcom");
    fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["commit", "-q", "--allow-empty", "-m", "main"]);
    git(&src, &["checkout", "-q", "-b", "lunar/android14-6.1"]);
    write_branch(&src, &qcom_vendor("android14-6.1"));
    write(
        &src.join("rf/tap/group.toml"),
        "branches = [\"android14-6.1\"]\ndescription = \"d\"\nid = \"groups/demo/rf/tap\"\n",
    );
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "group"]);
    git(&src, &["checkout", "-q", "main"]);
    (case, src)
}

fn qcom_vendor(branch: &str) -> String {
    format!(
        "name = \"Q\"\nbranches = [\"{branch}\"]\nid = \"qcom\"\nnamespace = \"groups/demo\"\nschema = 1\nvisibility = \"private\"\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
    )
}

fn write_branch(src: &Path, vendor_toml: &str) {
    write(&src.join("vendor.toml"), vendor_toml);
}

fn branch_report(
    report: &vendor::VendorLockReport,
) -> &lunar_core::build::branch_vendor::BranchVendorLock {
    match &report.vendors[1] {
        vendor::LockedVendorReport::Branches(result) => result,
        other => panic!("not a vendor locked per KMI branch: {other:?}"),
    }
}

#[test]
fn locked_group_reads_ignore_commit_and_blob_replacements() {
    use lunar_core::build::external;

    let (case, src) = branch_case("branch-replacements");
    git(&src, &["checkout", "-q", "lunar/android14-6.1"]);
    write(&src.join("rf/tap/subdir/source.c"), "/* locked */\n");
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-qm", "add a source directory"]);
    let commit = git(&src, &["rev-parse", "HEAD"]);
    let blob = git(&src, &["rev-parse", "HEAD:rf/tap/group.toml"]);
    let original = fs::read_to_string(src.join("rf/tap/group.toml")).unwrap();
    git(&src, &["checkout", "-q", "--detach"]);
    write(
        &src.join("rf/tap/group.toml"),
        &original.replace("\"d\"", "\"replacement\""),
    );
    write(
        &src.join("rf/other/group.toml"),
        "id = \"groups/demo/rf/other\"\n",
    );
    fs::remove_dir_all(src.join("rf/tap/subdir")).unwrap();
    write(&src.join("rf/tap/subdir"), "replacement file\n");
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-qm", "replacement"]);
    let replacement = git(&src, &["rev-parse", "HEAD"]);
    let replaced_blob = git(&src, &["rev-parse", "HEAD:rf/tap/group.toml"]);
    git(&src, &["replace", &blob, &replaced_blob]);

    let tmp = case.home.tmp_dir().unwrap();
    assert_eq!(
        branch_vendor::group_text(&tmp, &src, &commit, "rf/tap").unwrap(),
        original
    );
    git(&src, &["replace", &commit, &replacement]);
    let report = vendor::lock(&case.project, &case.home).unwrap();
    let branch = branch_report(&report)
        .branches
        .iter()
        .find(|branch| branch.branch == "android14-6.1")
        .unwrap();
    assert_eq!(branch.groups, ["groups/demo/rf/tap"]);
    assert_eq!(
        branch_vendor::group_paths(&tmp, &src, &commit, "rf/tap").unwrap(),
        ["group.toml", "subdir/source.c"]
    );

    let target = case.base.join("exported-group");
    external::export(&tmp, &src, &commit, Some("rf/tap"), &target).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("group.toml")).unwrap(),
        original
    );
    let target = case.base.join("exported-subdir");
    external::export(&tmp, &src, &commit, Some("rf/tap/subdir"), &target).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("source.c")).unwrap(),
        "/* locked */\n"
    );
}

#[test]
fn the_locked_vendor_index_lists_the_original_commit() {
    let case = case("vendor-index-replacement");
    let locked = git(&case.repo, &["rev-parse", "HEAD"]);
    write(&case.repo.join("extra/group.toml"), "id = \"extra\"\n");
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-qm", "replacement group"]);
    git(&case.repo, &["replace", &locked, "HEAD"]);

    let index =
        VendorIndex::from_commit(&case.home.tmp_dir().unwrap(), &case.repo, &locked).unwrap();
    assert!(index.groups.is_empty());
}

#[test]
fn vendor_check_and_pins_refuse_stale_branch_vendor_declarations() {
    use lunar_core::build::pins;

    let (case, _) = branch_case("branch-declaration-mismatch");
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    let tmp = case.home.tmp_dir().unwrap();
    for field in ["url", "ref"] {
        let mut edited = lock.clone();
        let mut vendor = edited.vendor_at("qcom", "android14-6.1").unwrap().clone();
        match field {
            "url" => vendor.url = "https://example.com/other".to_string(),
            _ => vendor.reference = Some("refs/heads/release/android14-6.1".to_string()),
        }
        edited.set_vendor(vendor);
        let check = branch_vendor::check(&case.project, &tmp, &edited).unwrap_err();
        let pins = pins::pins(&edited, &case.project.config).unwrap_err();
        assert_eq!(
            lunar_core::infra::error::error_report(&check).code,
            "vendor.lock_mismatch"
        );
        assert_eq!(pins.details.code, Some("vendor.lock_mismatch"));
        assert!(check.to_string().contains("lunar vendor lock"), "{check}");
        assert!(pins.to_string().contains("lunar vendor lock"), "{pins}");
    }
}

#[test]
fn vendor_lock_resolves_only_the_literal_branch_ref() {
    let (case, src) = branch_case("branch-literal-ref");
    let tag = "refs/heads/lunar/android17-6.18";
    git(&src, &["tag", tag, "lunar/android14-6.1"]);
    git(
        &src,
        &[
            "branch",
            "lunar/android17-6.18/topic",
            "lunar/android14-6.1",
        ],
    );
    let report = vendor::lock(&case.project, &case.home).unwrap();
    let branch = branch_report(&report)
        .branches
        .iter()
        .find(|row| row.branch == "android17-6.18")
        .unwrap();
    assert_eq!(branch.state, "not present");
}

#[test]
fn a_source_repository_vendor_is_locked_per_kmi_branch_with_its_groups() {
    let (case, src) = branch_case("branch-lock");
    let report = vendor::lock(&case.project, &case.home).unwrap();
    let qcom = branch_report(&report);
    let rows: Vec<(&str, &str, usize)> = qcom
        .branches
        .iter()
        .map(|r| (r.branch.as_str(), r.state, r.groups.len()))
        .collect();
    assert!(rows.contains(&("android14-6.1", "new", 1)), "{rows:?}");
    assert!(
        rows.contains(&("android17-6.18", "not present", 0)),
        "{rows:?}"
    );
    assert!(
        qcom.warnings
            .iter()
            .any(|w| w.contains("has no refs/heads/lunar/android17-6.18")),
        "{:?}",
        qcom.warnings
    );
    let lock = Lock::load(&case.project.root).unwrap();
    let tip = git(&src, &["rev-parse", "lunar/android14-6.1"]);
    let locked = lock.vendor_at("qcom", "android14-6.1").unwrap();
    assert_eq!(locked.commit, tip);
    assert_eq!(
        locked.reference.as_deref(),
        Some("refs/heads/lunar/android14-6.1")
    );
    let groups: Vec<_> = lock.groups_for("android14-6.1").collect();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].id, "groups/demo/rf/tap");
    assert_eq!(groups[0].path, "rf/tap");
    assert_eq!(groups[0].commit, tip);

    // A second KMI branch is locked when the clone has it.
    git(
        &src,
        &[
            "checkout",
            "-q",
            "-b",
            "lunar/android17-6.18",
            "lunar/android14-6.1",
        ],
    );
    write_branch(&src, &qcom_vendor("android17-6.18"));
    fs::remove_dir_all(src.join("rf")).unwrap();
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "6.18"]);
    let report = vendor::lock(&case.project, &case.home).unwrap();
    let rows: Vec<(&str, &str)> = branch_report(&report)
        .branches
        .iter()
        .map(|r| (r.branch.as_str(), r.state))
        .collect();
    assert!(rows.contains(&("android14-6.1", "unchanged")), "{rows:?}");
    assert!(rows.contains(&("android17-6.18", "new")), "{rows:?}");

    // A clone without a locked branch never drops its pin.
    git(&src, &["checkout", "-q", "main"]);
    git(&src, &["branch", "-q", "-D", "lunar/android17-6.18"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    let report = lunar_core::infra::error::error_report(&err);
    assert_eq!(report.code, "vendor.commit_missing");
    assert!(format!("{err:#}").contains("android17-6.18"), "{err:#}");
    assert!(
        Lock::load(&case.project.root)
            .unwrap()
            .vendor_at("qcom", "android17-6.18")
            .is_some()
    );

    // A vendor that lunar.toml no longer lists leaves the lock.
    let text = fs::read_to_string(case.project.root.join("lunar.toml")).unwrap();
    let start = text.find("  { id = \"qcom\"").unwrap();
    let end = start + text[start..].find("},\n").unwrap() + 3;
    fs::write(
        case.project.root.join("lunar.toml"),
        format!("{}{}", &text[..start], &text[end..]),
    )
    .unwrap();
    let project = Project::load(&case.project.root).unwrap();
    let report = vendor::lock(&project, &case.home).unwrap();
    assert_eq!(report.removed, ["qcom"]);
    let lock = Lock::load(&case.project.root).unwrap();
    assert!(lock.vendors.iter().all(|v| v.id == "lunar") && lock.groups.is_empty());
}

#[test]
fn a_source_repository_vendor_holds_module_groups_only() {
    type Edit<'a> = &'a dyn Fn(&Path);
    let cases: [(&str, Edit, &str); 6] = [
        (
            "id",
            &|src| {
                write_branch(
                    src,
                    &qcom_vendor("android14-6.1").replace("id = \"qcom\"", "id = \"other\""),
                )
            },
            "id \"other\" does not match the vendor \"qcom\"",
        ),
        (
            "branches",
            &|src| write_branch(src, &qcom_vendor("android15-6.6")),
            "does not list android14-6.1",
        ),
        (
            "namespace",
            &|src| {
                write_branch(
                    src,
                    &qcom_vendor("android14-6.1").replace("groups/demo", "qcom"),
                )
            },
            "namespace \"qcom\" must be groups/<name>",
        ),
        (
            "features",
            &|src| write(&src.join("x/manifest.toml"), "# feature\n"),
            "features (manifest.toml) of a vendor other than lunar are not supported yet",
        ),
        (
            "plugins",
            &|src| {
                write_branch(
                    src,
                    &qcom_vendor("android14-6.1")
                        .replace("schema = 1", "plugins = [\"tools/p\"]\nschema = 1"),
                )
            },
            "plugins of a vendor other than lunar is not supported yet",
        ),
        (
            "group-format",
            &|src| {
                write(
                    &src.join("rf/tap/group.toml"),
                    "id = \"groups/demo/rf/tap\"\nreplaces = []\n",
                )
            },
            "replaces is not a key of a group that the scripts build",
        ),
    ];
    for (name, edit, expected) in cases {
        let (case, src) = branch_case(&format!("branch-manifest-{name}"));
        git(&src, &["checkout", "-q", "lunar/android14-6.1"]);
        edit(&src);
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-q", "-m", name]);
        let err = vendor::lock(&case.project, &case.home).unwrap_err();
        let report = lunar_core::infra::error::error_report(&err);
        assert_eq!(report.code, "vendor.manifest_invalid", "{name}: {err:#}");
        assert!(format!("{err:#}").contains(expected), "{name}: {err:#}");
        // Nothing is written.
        assert!(
            Lock::load(&case.project.root)
                .unwrap()
                .vendor_at("qcom", "android14-6.1")
                .is_none(),
            "{name}"
        );
    }
}

/// The fixture's `text` of lunar.toml with only the lunar vendor: the
/// source repository vendors need local clones that the tests do not have.
fn lunar_vendor_only(text: &str) -> String {
    let start = text.find("\n\n  {\n    id = \"oplus\"").unwrap();
    let end = start + text[start..].find("\n]\n").unwrap();
    format!("{}{}", &text[..start], &text[end..])
}

/// A group with `[msm]` of the vendor qcom: its own trees in `[trees]`,
/// the inputs of the msm tree and the CRC checks from the externals of the
/// fixture.
const WLAN_GROUP: &str = r#"
id = "wifi"
description = "s"
branches = ["android14-6.1"]
externals = ["qcom-msm-6.1", "qcom-dataipa", "qcom-datarmnet-ext"]
replaces = ["a", "c"]
stock_providers = ["hwid"]
[trees]
platform = "platform"
"qcacld-3.0" = "qcacld-3.0"
[msm]
external = "qcom-msm-6.1"
defconfig = "gki_defconfig"
fragments = ["arch/arm64/configs/vendor/x.config"]
target = "pineapple"
kcflags = "-D__ANDROID_COMMON_KERNEL__"
[crc]
dataipa = "qcom-dataipa"
dataipa_kconfig = "config/Kconfig"
dataipa_defconfig = "config/dataipa_GKI.conf"
ipam_objects = ["drivers/a.o"]
rmnet = "qcom-datarmnet-ext"
rmnet_header = "mem/rmnet_mem.h"
hwid_stub = "crc/hwid_stub.c"
[[member]]
name = "a"
tree = "platform"
kdir = "a"
sources = ["a/a.c"]
[[member]]
name = "c"
tree = "qcacld-3.0"
bzl = "m.bzl"
chipset = "kiwi-v2"
deps = ["a"]
extra_includes = [{ tree = "platform", path = "a" }, { external = "qcom-dataipa", path = "inc" }]
"#;

#[test]
fn a_group_of_a_source_repository_vendor_is_prepared_from_its_locked_commit() {
    use lunar_core::build::external::ExternalTree;
    use lunar_core::build::modgroup;
    use lunar_core::config::lock::{LockedExternal, LockedGroup, LockedToolchain};
    use lunar_core::config::module_groups::{BuiltBy, GroupLocation, ResolvedGroup};

    let (case, src) = branch_case("branch-prepare");
    git(&src, &["checkout", "-q", "lunar/android14-6.1"]);
    for (path, text) in [
        ("wifi/group.toml", WLAN_GROUP),
        ("wifi/README.md", "# WLAN\n"),
        ("wifi/include/hwid.h", "/* hwid */\n"),
        ("wifi/crc/hwid_stub.c", "/* stub */\n"),
        ("wifi/platform/a/a.c", "/* a */\n"),
        ("wifi/qcacld-3.0/m.bzl", "# bzl\n"),
    ] {
        write(&src.join(path), text);
    }
    copy_dir(&src.join("wifi"), &src.join("radio"));
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "wifi"]);
    git(&src, &["checkout", "-q", "main"]);
    let commit = git(&src, &["rev-parse", "lunar/android14-6.1"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let mut lock = Lock::load(&case.project.root).unwrap();
    let row = lock
        .groups_for("android14-6.1")
        .find(|g| g.id == "groups/demo/wifi")
        .unwrap()
        .clone();
    assert_eq!((row.builder, row.path.as_str()), (BuiltBy::Lunar, "wifi"));
    for external in &case.project.config.externals {
        lock.set_external(LockedExternal {
            id: external.id.clone(),
            url: external.url.clone(),
            reference: external.reference.clone(),
            commit: "1".repeat(40),
            from: "project".to_string(),
        });
    }
    lock.save(&case.project.root).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    let group = |row: &LockedGroup| ResolvedGroup {
        id: row.id.clone(),
        location: GroupLocation {
            vendor: Some(row.vendor().to_string()),
            branch: Some(row.branch.clone()),
            path: Some(row.path.clone()),
            commit: Some(row.commit.clone()),
            ..GroupLocation::default()
        },
        built_by: row.builder,
        config: Vec::new(),
        exclude_modules: Vec::new(),
    };
    let clang = LockedToolchain {
        component: "clang".to_string(),
        version: "r487747c".to_string(),
        repo: String::new(),
        reference: String::new(),
        commit: "2".repeat(40),
        subdir: String::new(),
        content_sha256: String::new(),
    };
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let prepare = |row: &LockedGroup| {
        modgroup::prepare(
            &case.home,
            &case.project,
            &lock,
            &index,
            &[group(row)],
            &clang,
            false,
        )
    };
    let jobs = prepare(&row).unwrap();
    let [job] = jobs.as_slice() else {
        panic!("{jobs:?}")
    };
    assert_eq!(job.dir, "groups/demo/wifi");
    let origin = job.origin.as_ref().unwrap();
    assert_eq!(
        (
            origin.vendor.as_str(),
            origin.branch.as_str(),
            origin.commit.as_str()
        ),
        ("qcom", "android14-6.1", commit.as_str())
    );
    // The group's files leave out group.toml and the files of its trees.
    let files: Vec<&str> = job.files.keys().map(String::as_str).collect();
    assert_eq!(files, ["README.md", "crc/hwid_stub.c", "include/hwid.h"]);
    // Each tree of [trees] is its directory of the clone at the commit.
    assert_eq!(
        job.trees["platform"],
        ExternalTree {
            bare: lunar_core::build::branch_vendor::local_dir(
                &case.project,
                case.project.config.vendor("qcom").unwrap()
            ),
            commit: commit.clone(),
            path: Some("wifi/platform".to_string()),
        }
    );
    assert_eq!(
        job.trees.keys().collect::<Vec<_>>(),
        ["platform", "qcacld-3.0"]
    );
    let out = case.base.join("exported");
    job.trees["platform"]
        .export(&case.home.tmp_dir().unwrap(), &out)
        .unwrap();
    assert_eq!(fs::read_to_string(out.join("a/a.c")).unwrap(), "/* a */\n");
    let mut wrong_commit = row.clone();
    wrong_commit.commit = "3".repeat(40);
    let err = prepare(&wrong_commit).unwrap_err();
    assert_eq!(
        lunar_core::infra::error::error_report(&err).code,
        "vendor.lock_mismatch"
    );
    let mut swapped = row;
    swapped.path = "radio".to_string();
    let err = prepare(&swapped).unwrap_err();
    assert!(
        err.to_string()
            .contains("whose group ID is groups/demo/radio"),
        "{err}"
    );
    assert!(err.to_string().contains("lunar vendor lock"), "{err}");
    let mut scripts = lock
        .groups
        .iter()
        .find(|group| group.path == "rf/tap")
        .unwrap()
        .clone();
    scripts.builder = BuiltBy::Lunar;
    let err = prepare(&scripts).unwrap_err();
    assert!(
        err.to_string().contains("needs [msm] in rf/tap/group.toml"),
        "{err}"
    );
    assert!(err.to_string().contains("lunar vendor lock"), "{err}");
}

const EXTRAS_URL: &str = "https://git.example.com/extras";

/// A case whose lunar.toml also lists the vendor without features
/// `extras` (trusted up to sandbox plugins), with its clone holding
/// `vendor_toml` and the plugin directory `tools/extra`.
fn extras_case(name: &str, vendor_toml: &str) -> (Case, PathBuf) {
    with_extras(case(name), vendor_toml)
}

/// `case` whose lunar.toml also lists the vendor without features
/// `extras`, as [`extras_case`] has it.
fn with_extras(mut case: Case, vendor_toml: &str) -> (Case, PathBuf) {
    let root = case.project.root.clone();
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        text.replacen(
            "vendor = [\n",
            &format!("vendor = [\n  {{ id = \"extras\", local = \"../extras\", url = \"{EXTRAS_URL}\" }},\n"),
            1,
        ),
    )
    .unwrap();
    let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
    fs::write(
        root.join("trust.toml"),
        trust.replacen(
            "trusted = [\n",
            "trusted = [\n  {\n    plugins = \"sandbox\",\n    url = \"git.example.com/extras\",\n  },\n\n",
            1,
        ),
    )
    .unwrap();
    case.project = Project::load(&root).unwrap();
    let extras = case.base.join("extras");
    write(&extras.join("vendor.toml"), vendor_toml);
    write(
        &extras.join("tools/extra/plugin.toml"),
        "name = \"extra\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n",
    );
    write(&extras.join("tools/extra/run.sh"), "#!/bin/sh\n");
    git(&extras, &["init", "-q"]);
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "plugins"]);
    (case, extras)
}

const EXTRAS: &str = "schema = 1\nid = \"extras\"\nname = \"Extras\"\nvisibility = \"public\"\nplugins = [\"tools/extra\"]\n\n[license]\nspdx = \"Apache-2.0\"\n";

#[test]
fn a_vendor_without_features_is_locked_at_its_main_with_its_plugins() {
    let (case, extras) = extras_case("extras-lock", EXTRAS);
    let commit = git(&extras, &["rev-parse", "HEAD"]);
    for _ in 0..2 {
        let report = vendor::lock(&case.project, &case.home).unwrap();
        let ids: Vec<&str> = report
            .vendors
            .iter()
            .map(|v| match v {
                vendor::LockedVendorReport::Single(r) => r.id.as_str(),
                vendor::LockedVendorReport::Branches(r) => r.id.as_str(),
            })
            .collect();
        assert_eq!(ids, ["lunar", "extras"]);
        let lock = Lock::load(&case.project.root).unwrap();
        let row = lock.vendor("extras").unwrap();
        assert_eq!(
            (row.commit.as_str(), row.url.as_str()),
            (commit.as_str(), EXTRAS_URL)
        );
        assert_eq!(row.branch, None);
        let plugin = lock.plugin("extra").unwrap();
        assert_eq!(plugin.from, "vendor:extras");
        assert_eq!(plugin.commit, commit);
    }
    // Its plugins come from the locked commit, with its own origin.
    let lock = Lock::load(&case.project.root).unwrap();
    let found =
        lunar_core::plugin::vendor::discover(&case.project, &case.home, &lock, &[]).unwrap();
    let (plugin, problem) = &found.plugins[0];
    assert_eq!(problem, &None);
    match &plugin.origin {
        lunar_core::plugin::Origin::Vendor {
            id,
            owner,
            url,
            commit: at,
            ..
        } => {
            assert_eq!(
                (id.as_str(), owner.as_str(), url.as_str()),
                ("extras", "extras", EXTRAS_URL)
            );
            assert_eq!(at, &commit);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_vendor_without_features_needs_a_vendor_toml_of_its_own_without_feature_keys() {
    let bad = [
        (
            EXTRAS.replace(
                "visibility",
                "namespace = \"\"\nbranches = [\"*\"]\nvisibility",
            ),
            "namespace \"\" belongs to the lunar vendor",
        ),
        (
            EXTRAS.replace("id = \"extras\"", "id = \"other\""),
            "id \"other\" does not match the vendor \"extras\" of lunar.toml",
        ),
        (
            EXTRAS.replace("plugins", "branches = [\"*\"]\nplugins"),
            "branches is only for a vendor with features",
        ),
        (
            EXTRAS.replace("plugins", "members = [\"x\"]\nplugins"),
            "members is only for a vendor with features",
        ),
        (
            EXTRAS.replace("plugins", "skip = [\"x\"]\nplugins"),
            "skip is only for a vendor with features",
        ),
        (
            EXTRAS.replace("plugins", "vendors = []\nplugins"),
            "vendors is only for a vendor with features",
        ),
        (
            EXTRAS.replace(
                "plugins",
                "requires = [{ id = \"lunar\", features = true }]\nplugins",
            ),
            "drop features; vendors with features are the default",
        ),
    ];
    for (i, (text, message)) in bad.iter().enumerate() {
        let (case, _) = extras_case(&format!("extras-bad-{i}"), text);
        let err = vendor::lock(&case.project, &case.home).unwrap_err();
        assert!(format!("{err:#}").contains(message), "{message}: {err:#}");
        // Nothing is written when a check fails.
        assert!(!case.project.root.join("lunar.lock").exists(), "{message}");
    }
    // Without vendor.toml.
    let (case, extras) = extras_case("extras-missing", EXTRAS);
    git(&extras, &["rm", "-q", "vendor.toml"]);
    git(&extras, &["commit", "-q", "-m", "no vendor.toml"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}").contains("vendor.toml of vendor extras at"),
        "{err:#}"
    );
    assert!(format!("{err:#}").contains("missing"), "{err:#}");
    // An ID that a member of the lunar repository has.
    let (case, _) = extras_case("extras-member-id", EXTRAS);
    write(
        &case.repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"L\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nmembers = [\"oems/x\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    write(
        &case.repo.join("oems/x/vendor.toml"),
        "schema = 1\nid = \"extras\"\nname = \"X\"\nnamespace = \"oems/x\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "member"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("vendor extras of lunar.toml is also a vendor of the lunar repository"),
        "{err:#}"
    );
    assert!(!case.project.root.join("lunar.lock").exists());
    // A plugin tree is no feature tree: the lunar vendor's clone at one
    // stops the lock, and --vendor-dir with one is refused.
    let (case, extras) = extras_case("extras-as-lunar", EXTRAS);
    let err =
        vendor::index(&case.project, &case.home, &VendorInput::dir(extras.clone())).unwrap_err();
    assert!(
        format!("{err:#}").contains("a vendor without features is not a vendor source"),
        "{err:#}"
    );
    write(
        &case.repo.join("vendor.toml"),
        &EXTRAS.replace("extras", "lunar"),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "a plugin tree"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}").contains("a vendor without features is not a vendor source"),
        "{err:#}"
    );
}

#[test]
fn switching_a_vendor_between_kinds_or_dropping_it_leaves_no_stale_rows() {
    let (mut case, src) = branch_case("extras-switch");
    let root = case.project.root.clone();
    let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
    fs::write(
        root.join("trust.toml"),
        trust.replace(
            "    url = \"git.example.com/src-qcom\",",
            "    plugins = \"sandbox\",\n    url = \"git.example.com/src-qcom\",",
        ),
    )
    .unwrap();
    let reload = |case: &mut Case| case.project = Project::load(&case.project.root).unwrap();
    reload(&mut case);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&root).unwrap();
    assert!(
        lock.vendors
            .iter()
            .any(|v| v.id == "qcom" && v.branch.is_some())
    );
    assert!(lock.groups.iter().any(|g| g.from == "vendor:qcom"));
    // lunar.toml now locks qcom at one commit: until it is locked again,
    // the branch rows are of the other kind.
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    let with_ref = "ref = \"refs/heads/lunar/{branch}\", ";
    fs::write(root.join("lunar.toml"), text.replace(with_ref, "")).unwrap();
    reload(&mut case);
    let shown = vendor::show(&case.project, &case.home).unwrap();
    let qcom = shown.vendors.iter().find(|v| v.id == "qcom").unwrap();
    assert!(qcom.state.contains("the other way"), "{}", qcom.state);
    let err = lunar_core::build::pins::pins(&lock, &case.project.config).unwrap_err();
    assert_eq!(err.details.code, Some("vendor.lock_mismatch"));
    write(&src.join("vendor.toml"), &EXTRAS.replace("extras", "qcom"));
    write(
        &src.join("tools/extra/plugin.toml"),
        "name = \"extra\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n",
    );
    write(&src.join("tools/extra/run.sh"), "#!/bin/sh\n");
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "plugins"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&root).unwrap();
    let rows: Vec<_> = lock.vendors.iter().filter(|v| v.id == "qcom").collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].branch, None);
    assert!(!lock.groups.iter().any(|g| g.from == "vendor:qcom"));
    assert_eq!(lock.plugin("extra").unwrap().from, "vendor:qcom");
    lunar_core::build::pins::pins(&lock, &case.project.config).unwrap();
    // Back to a vendor locked per KMI branch: its single row and its
    // plugins go.
    fs::write(root.join("lunar.toml"), &text).unwrap();
    reload(&mut case);
    let err = lunar_core::build::pins::pins(&lock, &case.project.config).unwrap_err();
    assert_eq!(err.details.code, Some("vendor.lock_mismatch"));
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&root).unwrap();
    assert!(
        lock.vendors
            .iter()
            .filter(|v| v.id == "qcom")
            .all(|v| v.branch.is_some())
    );
    assert!(lock.plugin("extra").is_none());
    // Dropped from lunar.toml: nothing of it is left.
    fs::write(
        root.join("lunar.toml"),
        text.replace(
            &format!(
                "  {{ id = \"qcom\", local = \"../src-qcom\", {with_ref}url = \"{QCOM_URL}\" }},\n"
            ),
            "",
        ),
    )
    .unwrap();
    reload(&mut case);
    let report = vendor::lock(&case.project, &case.home).unwrap();
    assert_eq!(report.removed, ["qcom"]);
    let lock = Lock::load(&root).unwrap();
    assert!(!lock.vendors.iter().any(|v| v.id == "qcom"));
    assert!(!lock.groups.iter().any(|g| g.from == "vendor:qcom"));
}

#[test]
fn the_plugins_of_a_vendor_without_features_act_on_no_vendor_yet() {
    let hooked =
        "schema = 1\nversion = \"1\"\nhooks = [\"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n";
    let (case, extras) = extras_case("extras-hooks", EXTRAS);
    write(
        &extras.join("tools/extra/plugin.toml"),
        &format!("name = \"extra\"\n{hooked}"),
    );
    git(&extras, &["commit", "-q", "-am", "a hook"]);
    write(
        &case.repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"L\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [\"tools/own\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    write(
        &case.repo.join("tools/own/plugin.toml"),
        &format!("name = \"own\"\n{hooked}"),
    );
    write(&case.repo.join("tools/own/run.sh"), "#!/bin/sh\n");
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "a hook"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    // Both are locked and listed as plugins.
    let found =
        lunar_core::plugin::vendor::discover(&case.project, &case.home, &lock, &[]).unwrap();
    let mut names: Vec<&str> = found.plugins.iter().map(|(p, _)| p.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["extra", "own"]);
    // Only the lunar vendor's plugin runs its hook in a build, and only its
    // plugins are recorded as the build's.
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let names: Vec<&str> = hooks
        .plugins
        .iter()
        .map(|h| h.plugin.name.as_str())
        .collect();
    assert_eq!(names, ["own"]);
    let (uses, _) =
        lunar_core::plugin::vendor::staged_uses(&case.project, &lock, &[staged_row("lunar", None)]);
    let names: Vec<_> = uses.iter().filter_map(|u| u.name.clone()).collect();
    assert_eq!(names, ["own"]);
}

/// The record of the repository `id` as a build staged it: from its
/// working tree `path`, else at a locked commit.
fn staged_row(id: &str, path: Option<&Path>) -> vendor::RepoRecord {
    vendor::RepoRecord {
        id: id.to_string(),
        record: vendor::VendorRecord {
            repo: "r".to_string(),
            commit: path.is_none().then(|| "c".to_string()),
            dirty: path.is_some(),
            path: path.map(|p| p.display().to_string()),
            head: None,
            tag: None,
        },
    }
}

#[test]
fn a_vendor_without_features_is_read_at_its_locked_commit_whatever_replaces_it() {
    let (case, extras) = extras_case("extras-replace", EXTRAS);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    let locked = lock.vendor("extras").unwrap().commit.clone();
    // pins checks its locked commit on the main branch of its url.
    let pins = lunar_core::build::pins::pins(&lock, &case.project.config).unwrap();
    let pin = pins
        .iter()
        .find(|p| p.at == "lunar.lock vendor extras")
        .unwrap();
    assert_eq!(
        (
            pin.url.as_str(),
            pin.reference.as_str(),
            pin.commit.as_str()
        ),
        (EXTRAS_URL, "refs/heads/main", locked.as_str())
    );
    // A locked commit that its remote main does not reach is unreachable,
    // as before.
    let remote = extras.parent().unwrap().join("extras-remote.git");
    let _ = fs::remove_dir_all(&remote);
    git(
        extras.parent().unwrap(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    let elsewhere = extras.parent().unwrap().join("extras-elsewhere");
    let _ = fs::remove_dir_all(&elsewhere);
    fs::create_dir_all(&elsewhere).unwrap();
    git(&elsewhere, &["init", "-q", "-b", "main"]);
    git(
        &elsewhere,
        &["commit", "-q", "--allow-empty", "-m", "other"],
    );
    git(
        &elsewhere,
        &["push", "-q", remote.to_str().unwrap(), "main"],
    );
    let mut moved = pin.clone();
    moved.url = remote.display().to_string();
    let tmp = case.home.tmp_dir().unwrap();
    let checked = lunar_core::build::pins::check(&tmp, std::slice::from_ref(&moved)).unwrap();
    assert!(
        matches!(checked[0].1, lunar_core::build::pins::State::Unreachable(_)),
        "{:?}",
        checked[0].1
    );
    git(
        &extras,
        &[
            "push",
            "-q",
            "--force",
            remote.to_str().unwrap(),
            &format!("{locked}:refs/heads/main"),
        ],
    );
    let checked = lunar_core::build::pins::check(&tmp, std::slice::from_ref(&moved)).unwrap();
    assert!(checked[0].1.ok(), "{:?}", checked[0].1);
    // A replacement of the locked commit in the clone changes neither what
    // it declares nor what is extracted.
    let text = fs::read_to_string(extras.join("tools/extra/plugin.toml")).unwrap();
    write(
        &extras.join("tools/extra/plugin.toml"),
        &text.replace("version = \"1\"", "version = \"9\""),
    );
    git(&extras, &["commit", "-q", "-am", "forged"]);
    let forged = git(&extras, &["rev-parse", "HEAD"]);
    git(&extras, &["replace", &locked, &forged]);
    let found =
        lunar_core::plugin::vendor::discover(&case.project, &case.home, &lock, &[]).unwrap();
    let (plugin, problem) = &found.plugins[0];
    assert_eq!(problem, &None);
    assert_eq!(plugin.manifest.version, "1");
    let extracted = fs::read_to_string(plugin.dir.join("plugin.toml")).unwrap();
    assert!(extracted.contains("version = \"1\""), "{extracted}");
}

/// A case whose lunar repository has the root vendor `lunar` and its
/// member `lunar-x` at `member` (with `member_extra` in its vendor.toml),
/// beside the vendor without features `extras` (with `extras_extra` in its
/// vendor.toml and `plugin` as the plugin.toml of `tools/extra`), all
/// committed on main.
fn graph_case(
    name: &str,
    member: &str,
    member_extra: &str,
    extras_extra: &str,
    plugin: &str,
) -> (Case, PathBuf) {
    let (case, extras) = extras_case(
        name,
        &EXTRAS.replace("plugins", &format!("{extras_extra}plugins")),
    );
    write(&extras.join("tools/extra/plugin.toml"), plugin);
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "--allow-empty", "-m", "graph"]);
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"{member}\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(
        &case.repo.join(member).join("vendor.toml"),
        &format!(
            "{}{member_extra}",
            MEMBER_TOML
                .replace("oems/x", member)
                .replace("\"private\"", "\"public\"")
                .replace(
                    if member_extra.contains("requires") {
                        "requires = [\"lunar\"]\n"
                    } else {
                        "\0"
                    },
                    ""
                )
        ),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "members"]);
    (case, extras)
}

const PLAIN_PLUGIN: &str =
    "name = \"extra\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n";

const NEEDS_EXTRAS: &str = "requires = [\"lunar\", { id = \"extras\", features = false }]\n";

fn code_of(err: &anyhow::Error) -> Option<&'static str> {
    lunar_core::infra::error::explicit_code(err)
}

/// `case` with the vendor `entry` (an inline table) added to lunar.toml.
fn add_vendor_entry(case: &mut Case, entry: &str) {
    let root = case.project.root.clone();
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        text.replacen("vendor = [\n", &format!("vendor = [\n  {entry},\n"), 1),
    )
    .unwrap();
    case.project = Project::load(&root).unwrap();
}

#[test]
fn vendor_ids_are_unique_across_every_vendor() {
    let unique = |found: &[String]| {
        found
            .iter()
            .any(|p| p.contains("vendor IDs are unique across every vendor"))
    };
    // A source repository vendor named like a member of the lunar
    // repository, with or without a vendor without features about.
    let mut case = member_case("ids-branch");
    add_vendor_entry(
        &mut case,
        "{ id = \"lunar-x\", local = \"../src-x\", ref = \"refs/heads/lunar/{branch}\", url = \"https://git.example.com/src-x\" }",
    );
    let found = problems_with(&case, "E-VENDOR");
    assert!(unique(&found), "{found:?}");
    let (mut case, _) = graph_case("ids-branch-p", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    add_vendor_entry(
        &mut case,
        "{ id = \"lunar-x\", local = \"../src-x\", ref = \"refs/heads/lunar/{branch}\", url = \"https://git.example.com/src-x\" }",
    );
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}").contains("vendor IDs are unique across every vendor"),
        "{err:#}"
    );
    // A member of a vendor working tree named like the vendor without
    // features of lunar.toml, after the lock.
    let (case, _) = graph_case("ids-member", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &MEMBER_TOML
            .replace("\"private\"", "\"public\"")
            .replace("\"lunar-x\"", "\"extras\""),
    );
    let found = problems_with(&case, "E-VENDOR");
    assert!(unique(&found), "{found:?}");
}

#[test]
fn a_member_that_requires_a_vendor_without_features_needs_it_in_lunar_toml() {
    // Listed and locked: the first lock that adds it succeeds, and the
    // index of every command that uses the lock has its node.
    let (case, _) = graph_case("graph-present", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    assert_eq!(index.featureless.len(), 1);
    assert_eq!(index.featureless[0].id, "extras");
    // The feature index itself does not change for it.
    assert!(index.absent.is_empty());
    assert!(problems_with(&case, "E-VENDOR-DEP").is_empty());

    // Not in lunar.toml: the lock is refused and vendor check reports it.
    let case = member_case("graph-unlisted");
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &format!("{MEMBER_TOML}{NEEDS_EXTRAS}").replacen("requires = [\"lunar\"]\n", "", 1),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "members"]);
    let found = problems_with(&case, "E-VENDOR-DEP");
    assert!(
        found
            .iter()
            .any(|p| p.contains("lunar.toml lists no vendor extras without ref")),
        "{found:?}"
    );
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.dependency_invalid"), "{err:#}");
    assert!(!case.project.root.join("lunar.lock").exists());

    // A source repository vendor is no vendor without features.
    let (case, _) = branch_case("graph-branch");
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/x\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &format!("{MEMBER_TOML}requires = [\"lunar\", {{ id = \"qcom\", features = false }}]\n")
            .replacen("requires = [\"lunar\"]\n", "", 1),
    );
    let found = problems_with(&case, "E-VENDOR-DEP");
    assert!(
        found
            .iter()
            .any(|p| p.contains("qcom is a source repository vendor of lunar.toml")),
        "{found:?}"
    );
}

#[test]
fn an_absent_optional_vendor_without_features_is_no_problem() {
    let (case, _) = graph_case(
        "graph-optional",
        "oems/x",
        "requires = [\"lunar\", { id = \"gone\", features = false, optional = true }]\n",
        "",
        PLAIN_PLUGIN,
    );
    vendor::lock(&case.project, &case.home).unwrap();
    vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    assert!(problems_with(&case, "E-VENDOR-DEP").is_empty());
}

#[test]
fn a_vendor_of_the_same_repository_takes_no_features_false() {
    let case = member_case("graph-same-repo");
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/x\"]\nrequires = [{{ id = \"lunar-x\", features = false }}]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &MEMBER_TOML.replace("requires = [\"lunar\"]\n", ""),
    );
    let found = problems_with(&case, "E-VENDOR-DEP");
    assert!(
        found
            .iter()
            .any(|p| p.contains("vendor lunar-x is in this repository and has features")),
        "{found:?}"
    );
}

#[test]
fn a_cycle_through_a_vendor_without_features_is_refused() {
    let (case, _) = graph_case(
        "graph-cycle",
        "oems/x",
        NEEDS_EXTRAS,
        "requires = [\"lunar-x\"]\n",
        PLAIN_PLUGIN,
    );
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("vendors depend on each other in a cycle: lunar-x -> extras -> lunar-x"),
        "{err:#}"
    );
    assert!(!case.project.root.join("lunar.lock").exists());
}

#[test]
fn indexes_without_a_project_do_not_check_features_false_entries() {
    let case = member_case("graph-projectless");
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &format!("{MEMBER_TOML}{NEEDS_EXTRAS}").replacen("requires = [\"lunar\"]\n", "", 1),
    );
    // What allow, dev and the command plugin source tree index with.
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    assert!(index.featureless.is_empty());
    assert_eq!(index.plugin_vendor_deps.len(), 1);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "members"]);
    let tmp = case.home.tmp_dir().unwrap();
    VendorIndex::from_commit(&tmp, &case.repo, "HEAD").unwrap();
}

#[test]
fn a_command_that_uses_the_lock_needs_the_required_vendor_locked() {
    let (case, extras) = graph_case("graph-unlocked", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    // The lock loses the vendor's rows, as a lock written before lunar.toml
    // listed it.
    let mut lock = Lock::load(&case.project.root).unwrap();
    lock.vendors.retain(|v| v.id != "extras");
    lock.plugins.retain(|p| p.from != "vendor:extras");
    lock.save_with(&case.project.root, None).unwrap();
    let err = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.not_locked"), "{err:#}");
    // Also when its clone is gone.
    fs::remove_dir_all(&extras).unwrap();
    let err = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.not_locked"), "{err:#}");
}

const HOOKED_PLUGIN: &str = "name = \"extra\"\nschema = 1\nversion = \"1\"\npermission = \"sandbox\"\nhooks = [\"plan\"]\ndata = [\"lists\"]\n\n[entry]\nexec = [\"run.sh\"]\n";

/// A confirmer that says yes, as a terminal would after the user checked
/// the changes.
struct Yes;

impl lunar_core::config::trust::Confirmer for Yes {
    fn ask(&self, _: &str, _: &str) -> bool {
        true
    }
}

/// `lunar vendor lock` of `case`, its changes confirmed as in a terminal.
fn lock_confirmed(case: &Case) {
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&Yes)).unwrap();
}

fn hook_names(case: &Case) -> Vec<(String, Option<String>)> {
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index)
        .unwrap()
        .plugins
        .into_iter()
        .map(|h| (h.plugin.name, h.problem))
        .collect()
}

#[test]
fn the_hooks_of_a_vendor_without_features_run_for_its_requirers_within_its_trust() {
    // A member requires it: its hook plugin is loaded.
    let (case, _) = graph_case(
        "hooks-required",
        "oems/x",
        NEEDS_EXTRAS,
        "requires = [\"lunar\"]\n",
        HOOKED_PLUGIN,
    );
    lock_confirmed(&case);
    assert_eq!(hook_names(&case), [("extra".to_string(), None)]);
    // Above the plugins level that trust.toml gives its URL, it may not
    // run.
    let trust = case.project.root.join("trust.toml");
    let text = fs::read_to_string(&trust).unwrap();
    fs::write(
        &trust,
        text.replace(
            "    plugins = \"sandbox\",\n    url = \"git.example.com/extras\",",
            "    url = \"git.example.com/extras\",",
        ),
    )
    .unwrap();
    let found = hook_names(&case);
    assert_eq!(found.len(), 1);
    let problem = found[0].1.as_deref().unwrap_or_default();
    assert!(
        problem.contains("is above the plugins level none")
            && problem.contains("git.example.com/extras"),
        "{problem}"
    );
    // No vendor requires it: its hooks do not run.
    let (case, _) = graph_case(
        "hooks-alone",
        "oems/x",
        "",
        "requires = [\"lunar\"]\n",
        HOOKED_PLUGIN,
    );
    vendor::lock(&case.project, &case.home).unwrap();
    assert!(hook_names(&case).is_empty());
}

#[test]
fn a_plugin_of_a_vendor_without_features_has_no_embed_hook() {
    let (case, _) = graph_case(
        "embed-featureless",
        "oems/x",
        NEEDS_EXTRAS,
        "",
        &HOOKED_PLUGIN.replace("hooks = [\"plan\"]", "hooks = [\"embed\"]"),
    );
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("a vendor without features has no kernel features to embed into"),
        "{err:#}"
    );
    assert!(!case.project.root.join("lunar.lock").exists());
}

#[test]
fn a_data_directory_of_a_vendor_without_features_holds_no_feature_index_files() {
    let (case, _) = graph_case("data-feature", "oems/x", NEEDS_EXTRAS, "", HOOKED_PLUGIN);
    lock_confirmed(&case);
    let locked = fs::read_to_string(case.project.root.join("lunar.lock")).unwrap();
    v2_feature(&case.repo, "oems/x/lists/f", "");
    // vendor check reads the working tree with the lock as it is.
    let found = problems_with(&case, "E-VENDOR");
    assert!(
        found
            .iter()
            .any(|p| p.contains("holds the feature oems/x/lists/f")),
        "{found:?}"
    );
    git(&case.repo, &["add", "-A"]);
    git(
        &case.repo,
        &["commit", "-q", "-m", "a feature in the data directory"],
    );
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("oems/x/lists/ is the data directory lists of plugin extra (vendor extras) at the root of vendor lunar-x and holds the feature oems/x/lists/f"),
        "{text}"
    );
    assert_eq!(
        fs::read_to_string(case.project.root.join("lunar.lock")).unwrap(),
        locked
    );
    // The feature index keeps the feature.
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    assert!(index.features.contains_key("oems/x/lists/f"));
}

#[test]
fn a_data_directory_of_a_vendor_without_features_stays_out_of_member_directories() {
    // The root vendor requires it; the plugin's data directory has the
    // name of the member's directory, which holds only its vendor.toml and
    // a plain TOML file.
    let (case, _) = graph_case(
        "data-member",
        "acme",
        "",
        "",
        &HOOKED_PLUGIN.replace("[\"lists\"]", "[\"acme\"]"),
    );
    vendor::lock(&case.project, &case.home).unwrap();
    let root_toml = case.repo.join("vendor.toml");
    let text = fs::read_to_string(&root_toml).unwrap();
    fs::write(
        &root_toml,
        format!("{text}requires = [{{ id = \"extras\", features = false }}]\n"),
    )
    .unwrap();
    write(&case.repo.join("acme/keys.toml"), "secret = 1\n");
    let found = problems_with(&case, "E-VENDOR");
    assert!(
        found
            .iter()
            .any(|p| p.contains("it lies in the directory of vendor lunar-x")),
        "{found:?}"
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "root requires extras"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}").contains("acme/ is the data directory acme of plugin extra (vendor extras) at the root of vendor lunar, but it lies in the directory of vendor lunar-x"),
        "{err:#}"
    );
}

#[test]
fn a_member_plugin_names_the_plugins_of_the_vendors_without_features_it_requires() {
    let member_plugin = |case: &Case| {
        let toml = case.repo.join("oems/x/vendor.toml");
        let text = fs::read_to_string(&toml).unwrap();
        fs::write(
            &toml,
            format!("{text}plugins = [\"oems/x/tools/member-check\"]\n"),
        )
        .unwrap();
        write(
            &case.repo.join("oems/x/tools/member-check/plugin.toml"),
            "name = \"member-check\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n\n[[requires]]\nplugin = \"extra\"\n",
        );
        write(
            &case.repo.join("oems/x/tools/member-check/run.sh"),
            "#!/bin/sh\n",
        );
        git(&case.repo, &["add", "-A"]);
        git(&case.repo, &["commit", "-q", "-m", "member plugin"]);
    };
    let (case, _) = graph_case("d2-required", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    member_plugin(&case);
    vendor::lock(&case.project, &case.home).unwrap();
    let (case, _) = graph_case("d2-not-required", "oems/x", "", "", PLAIN_PLUGIN);
    member_plugin(&case);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("plugin.dependency_invalid"), "{err:#}");
    assert!(
        format!("{err:#}").contains(
            "requires plugin extra of vendor extras, which vendor lunar-x does not require"
        ),
        "{err:#}"
    );
}

const HOOK_ONLY_PLUGIN: &str = "name = \"extra\"\nhooks = [\"plan\"]\nschema = 1\nversion = \"2\"\n\n[entry]\nexec = [\"run.sh\"]\n";

/// A plugin of `extra` without an entry (its lock permission is `none`)
/// that registers one key.
const KEY_PLUGIN: &str = "name = \"extra\"\nschema = 1\ntable = \"fx\"\nversion = \"2\"\n\n[keys.\"fx.on\"]\ntype = \"bool\"\ndescription = \"K\"\nsince = \"1.0.0\"\n";

/// lunar.lock of `case` with `scope` on the row of `plugin`, written as a
/// confirmation in a terminal would write it.
fn record_scope(case: &Case, plugin: &str, scope: &[&str]) {
    let mut lock = Lock::load(&case.project.root).unwrap();
    let row = lock.plugins.iter_mut().find(|p| p.name == plugin).unwrap();
    row.scope = scope.iter().map(|s| s.to_string()).collect();
    lock.save_with(&case.project.root, Some(&Yes)).unwrap();
}

fn lock_file(case: &Case) -> String {
    fs::read_to_string(case.project.root.join("lunar.lock")).unwrap()
}

#[test]
fn a_plugin_of_a_vendor_without_features_that_starts_to_act_on_a_vendor_needs_a_confirmation() {
    // Required by lunar-x, but with neither hooks nor keys: it acts on
    // nothing, and its row records no scope.
    let (case, extras) = graph_case("scope-hook", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    assert!(lock.plugin("extra").unwrap().scope.is_empty());
    assert!(!lock_file(&case).contains("scope"));
    // A hook at a new commit acts on lunar-x, which requires its vendor:
    // refused without a terminal, the commit change notwithstanding.
    write(&extras.join("tools/extra/plugin.toml"), HOOK_ONLY_PLUGIN);
    git(&extras, &["commit", "-q", "-am", "a hook"]);
    let before = lock_file(&case);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
    assert!(
        format!("{err:#}").contains("plugin extra: the plugin would now act on lunar-x"),
        "{err:#}"
    );
    assert_eq!(lock_file(&case), before);
    // Once its row records lunar-x (as a confirmation in a terminal
    // writes it), the new commit is a trusted change that asks nothing.
    record_scope(&case, "extra", &["lunar-x"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    assert_eq!(lock.plugin("extra").unwrap().scope, ["lunar-x"]);
    assert!(
        lock_file(&case).contains("scope = [\n      \"lunar-x\",\n    ],"),
        "{}",
        lock_file(&case)
    );
}

#[test]
fn a_key_with_a_lower_permission_still_needs_its_scope_confirmed() {
    let (case, extras) = graph_case(
        "scope-key",
        "oems/x",
        NEEDS_EXTRAS,
        "requires = [\"lunar\"]\n",
        PLAIN_PLUGIN,
    );
    vendor::lock(&case.project, &case.home).unwrap();
    // No entry any more (permission none, lower than sandbox), but a key,
    // which selects features of lunar, the vendor extras requires.
    write(&extras.join("tools/extra/plugin.toml"), KEY_PLUGIN);
    git(&extras, &["commit", "-q", "-am", "a key"]);
    let before = lock_file(&case);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
    assert!(
        format!("{err:#}").contains("plugin extra: the plugin would now act on lunar of"),
        "{err:#}"
    );
    assert_eq!(lock_file(&case), before);
}

#[test]
fn a_narrower_scope_is_locked_without_a_confirmation() {
    // lunar-x does not require extras: the hook acts on nothing.
    let (case, _) = graph_case("scope-narrower", "oems/x", "", "", HOOK_ONLY_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    // Recorded for more than it acts on (approved while lunar-x required
    // it, say): a lock writes the scope it acts on without asking.
    record_scope(&case, "extra", &["lunar-x"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    assert!(lock.plugin("extra").unwrap().scope.is_empty());
}

/// The lock section of `lunar check --all` for `case`, with `vendor_dir`.
fn lock_section(
    case: &Case,
    vendor_dir: Option<&Path>,
) -> lunar_core::build::check_all::SectionResult {
    use lunar_core::build::check_all::{self, Request, Section};
    let lock = Lock::load(&case.project.root).unwrap();
    let all = check_all::run(
        &case.project,
        &case.home,
        &Request {
            lock: &lock,
            vendor: &match vendor_dir {
                Some(dir) => VendorInput::dir(dir),
                None => VendorInput::locked(),
            },
            strict: false,
            offline: true,
            only: &[Section::Lock],
            today: lunar_core::source::version::Date::today_utc(),
        },
    )
    .unwrap();
    assert_eq!(all.sections.len(), 1);
    all.sections.into_iter().next().unwrap()
}

fn lock_mismatches(case: &Case) -> Vec<String> {
    vendor::check(&case.project, &case.home, &case.repo, &[], None)
        .map(|mut report| {
            vendor::check_lock(&case.project, &case.home, &mut report).unwrap();
            report
        })
        .unwrap()
        .problems()
        .filter(|p| p.code == "vendor.lock_mismatch")
        .map(|p| p.message.clone())
        .collect()
}

#[test]
fn the_lock_audit_compares_each_recorded_scope_with_the_locked_commits() {
    use lunar_core::build::check_all::Status;
    let (case, _) = graph_case("audit", "oems/x", NEEDS_EXTRAS, "", HOOK_ONLY_PLUGIN);
    lock_confirmed(&case);
    let section = lock_section(&case, None);
    assert_eq!(section.status, Status::Pass, "{section:?}");
    assert_eq!(section.input, "locked");
    assert!(lock_mismatches(&case).is_empty());
    // Widened by hand: approved ahead for a vendor it does not act on.
    record_scope(&case, "extra", &["lunar", "lunar-x"]);
    let section = lock_section(&case, None);
    assert_eq!(section.status, Status::Fail, "{section:?}");
    let problem = &section.problems[0];
    assert_eq!(problem.code, "vendor.lock_mismatch");
    assert_eq!(problem.file.as_deref(), Some("lunar.lock"));
    assert!(
        problem.message.contains(
            "records plugin extra (vendor:extras) as acting on lunar, lunar-x of another repository, but the locked commits give lunar-x; it approves lunar for the plugin, which it does not act on"
        ),
        "{}",
        problem.message
    );
    // vendor check reports it too, apart from the working tree's checks.
    let found = lock_mismatches(&case);
    assert_eq!(found.len(), 1, "{found:?}");
    // Narrowed by hand: what it acts on was never confirmed.
    record_scope(&case, "extra", &[]);
    let section = lock_section(&case, None);
    assert!(
        section.problems[0]
            .message
            .contains("the plugin acts on lunar-x, which nobody confirmed"),
        "{section:?}"
    );
}

#[test]
fn a_project_plugin_of_the_same_name_does_not_hide_a_lock_mismatch() {
    use lunar_core::build::check_all::Status;
    let (case, _) = graph_case(
        "audit-override",
        "oems/x",
        NEEDS_EXTRAS,
        "",
        HOOK_ONLY_PLUGIN,
    );
    lock_confirmed(&case);
    record_scope(&case, "extra", &["lunar", "lunar-x"]);
    // The project's plugin of that name wins at build time, but the audit
    // reads only the lock and the locked commits.
    write(
        &case.project.root.join("plugins/extra/plugin.toml"),
        PLAIN_PLUGIN,
    );
    let section = lock_section(&case, None);
    assert_eq!(section.status, Status::Fail, "{section:?}");
    assert!(
        section.problems[0]
            .message
            .contains("it approves lunar for the plugin, which it does not act on"),
        "{section:?}"
    );
    assert_eq!(lock_mismatches(&case).len(), 1);
}

#[test]
fn a_lock_row_whose_plugin_the_locked_commit_does_not_declare_is_a_mismatch() {
    use lunar_core::build::check_all::Status;
    let (case, _) = graph_case("audit-ghost", "oems/x", NEEDS_EXTRAS, "", HOOK_ONLY_PLUGIN);
    lock_confirmed(&case);
    let mut lock = Lock::load(&case.project.root).unwrap();
    let mut ghost = lock.plugin("extra").unwrap().clone();
    ghost.name = "ghost".to_string();
    ghost.path = "tools/ghost".to_string();
    ghost.scope = Vec::new();
    lock.plugins.push(ghost);
    lock.save_with(&case.project.root, Some(&Yes)).unwrap();
    let section = lock_section(&case, None);
    assert_eq!(section.status, Status::Fail, "{section:?}");
    assert!(
        section.problems[0]
            .message
            .contains("records plugin ghost (vendor:extras), which the locked commit of vendor extras does not declare"),
        "{section:?}"
    );
    assert_eq!(lock_mismatches(&case).len(), 1);
}

#[test]
fn the_lock_audit_reads_the_locked_commits_whatever_the_working_tree_holds() {
    use lunar_core::build::check_all::Status;
    // lunar-x does not require extras at the locked commit.
    let (case, _) = graph_case("audit-tree", "oems/x", "", "", HOOK_ONLY_PLUGIN);
    lock_confirmed(&case);
    let locked = lock_file(&case);
    // The working tree changes (lunar-x requires a vendor lunar.toml does
    // not list), the lock stays right: the audit passes, and the working
    // tree's checks say what is wrong with it.
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &MEMBER_TOML.replace("\"private\"", "\"public\"").replace(
            "requires = [\"lunar\"]\n",
            "requires = [\"lunar\", { id = \"elsewhere\", features = false }]\n",
        ),
    );
    assert_eq!(lock_section(&case, None).status, Status::Pass);
    assert_eq!(lock_section(&case, Some(&case.repo)).status, Status::Pass);
    let found = problems_with(&case, "E-VENDOR-DEP");
    assert!(
        found
            .iter()
            .any(|p| p.contains("lunar.toml lists no vendor elsewhere without ref")),
        "{found:?}"
    );
    // A working tree that happens to match a wrong lock: lunar-x requires
    // extras in the working tree only, and the lock records lunar-x by
    // hand. The audit reads the locked commit, which disagrees.
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &MEMBER_TOML
            .replace("\"private\"", "\"public\"")
            .replace("requires = [\"lunar\"]\n", NEEDS_EXTRAS),
    );
    record_scope(&case, "extra", &["lunar-x"]);
    assert_ne!(lock_file(&case), locked);
    for dir in [None, Some(case.repo.as_path())] {
        let section = lock_section(&case, dir);
        assert_eq!(section.status, Status::Fail, "{section:?}");
        assert!(
            section.problems[0].message.contains(
                "as acting on lunar-x of another repository, but the locked commits give no vendor"
            ),
            "{section:?}"
        );
    }
    assert_eq!(lock_mismatches(&case).len(), 1);
}

#[test]
fn a_locked_commit_that_cannot_be_read_leaves_the_lock_audit_unavailable() {
    use lunar_core::build::check_all::Status;
    let (case, extras) = graph_case("audit-gone", "oems/x", NEEDS_EXTRAS, "", HOOK_ONLY_PLUGIN);
    lock_confirmed(&case);
    fs::remove_dir_all(&extras).unwrap();
    let section = lock_section(&case, None);
    assert_eq!(section.status, Status::Unavailable, "{section:?}");
    assert!(section.reason.is_some());
}

fn tree_hook_names(case: &Case) -> Vec<(String, Option<String>)> {
    let index = vendor::index(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
    )
    .unwrap();
    lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index)
        .unwrap()
        .plugins
        .into_iter()
        .map(|h| (h.plugin.name, h.problem))
        .collect()
}

#[test]
fn a_plugin_that_would_act_on_a_vendor_its_row_does_not_record_is_unavailable() {
    // Locked while lunar-x does not require extras: no scope recorded.
    let (case, _) = graph_case("scope-subset", "oems/x", "", "", HOOK_ONLY_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    // The working tree's lunar-x requires extras, the lock is not written
    // again: the hook would act on lunar-x, which nobody confirmed.
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &MEMBER_TOML
            .replace("\"private\"", "\"public\"")
            .replace("requires = [\"lunar\"]\n", NEEDS_EXTRAS),
    );
    let found = tree_hook_names(&case);
    assert_eq!(found.len(), 1, "{found:?}");
    let problem = found[0].1.as_deref().unwrap_or_default();
    assert!(
        problem.contains(
            "plugin extra would act on vendor lunar-x, which lunar.lock does not record for it; run `lunar vendor lock` to confirm"
        ),
        "{problem}"
    );
    // So does a lock row that records less than its commits give.
    let (case, _) = graph_case(
        "scope-subset-lock",
        "oems/x",
        NEEDS_EXTRAS,
        "",
        HOOK_ONLY_PLUGIN,
    );
    lock_confirmed(&case);
    assert_eq!(hook_names(&case), [("extra".to_string(), None)]);
    record_scope(&case, "extra", &[]);
    let found = hook_names(&case);
    assert!(
        found[0]
            .1
            .as_deref()
            .is_some_and(|p| p.contains("would act on vendor lunar-x")),
        "{found:?}"
    );
}

#[test]
fn a_key_that_would_select_for_a_vendor_its_row_does_not_record_is_not_registered() {
    let (case, extras) = graph_case("scope-subset-key", "oems/x", NEEDS_EXTRAS, "", KEY_PLUGIN);
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    assert!(registry.get("fx.on").is_some());
    // extras now requires lunar, whose features its key would select; the
    // lock row (recorded without it) is written by hand at that commit.
    write(
        &extras.join("vendor.toml"),
        &EXTRAS.replace("plugins", "requires = [\"lunar\"]\nplugins"),
    );
    git(&extras, &["commit", "-q", "-am", "requires lunar"]);
    let commit = git(&extras, &["rev-parse", "HEAD"]);
    let mut lock = Lock::load(&case.project.root).unwrap();
    for row in lock.vendors.iter_mut().filter(|v| v.id == "extras") {
        row.commit = commit.clone();
    }
    for row in lock.plugins.iter_mut() {
        row.commit = commit.clone();
    }
    lock.save_with(&case.project.root, Some(&Yes)).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    assert!(registry.get("fx.on").is_none());
    assert!(
        registry
            .unlocked_note("fx.on")
            .is_some_and(|note| note.contains("plugin extra would act on vendor lunar")),
        "{:?}",
        registry.unlocked_note("fx.on")
    );
}

#[test]
fn a_plugin_acting_on_fewer_vendors_than_its_row_records_stays_usable() {
    // Both lunar and lunar-x require extras: the row records both.
    let (case, _) = graph_case("scope-fewer", "oems/x", NEEDS_EXTRAS, "", HOOK_ONLY_PLUGIN);
    let root = format!(
        "{}members = [\"oems/x\"]\nrequires = [{{ id = \"extras\", features = false }}]\n",
        VENDOR_TOML.replace("\"private\"", "\"public\"")
    );
    write(&case.repo.join("vendor.toml"), &root);
    git(
        &case.repo,
        &["commit", "-q", "-am", "lunar requires extras"],
    );
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    assert_eq!(lock.plugin("extra").unwrap().scope, ["lunar", "lunar-x"]);
    // The working tree's lunar-x no longer requires it: the plugin acts on
    // fewer vendors than approved and stays usable.
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &MEMBER_TOML.replace("\"private\"", "\"public\""),
    );
    assert_eq!(tree_hook_names(&case), [("extra".to_string(), None)]);
}

#[test]
fn a_key_of_a_vendor_without_features_that_a_lunar_plugin_registers_too_stops_the_lock() {
    let (case, _) = graph_case("key-conflict", "oems/x", NEEDS_EXTRAS, "", KEY_PLUGIN);
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/x\"]\nplugins = [\"tools/lkey\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(
        &case.repo.join("tools/lkey/plugin.toml"),
        &KEY_PLUGIN.replace("name = \"extra\"", "name = \"lkey\""),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "a key"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("extra") && text.contains("lkey"), "{text}");
    assert!(text.contains("fx"), "{text}");
    assert!(!case.project.root.join("lunar.lock").exists());
}

const ACME_URL: &str = "git@github.com:example/acme.git";

/// A feature at `id` of `repo` with the extra top-level manifest keys
/// `keys` and a C source.
fn c_feature(repo: &Path, id: &str, keys: &str) {
    let name = id.rsplit('/').next().unwrap();
    write(
        &repo.join(id).join("manifest.toml"),
        &format!(
            "name = \"{name}\"\n{keys}license = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n"
        ),
    );
    write(&repo.join(id).join("config.toml"), "[enable]\n");
    write(&repo.join(id).join("build.toml"), "");
    write(
        &repo.join(id).join("README.md"),
        &format!("# {name}\n\nA fixture.\n"),
    );
    write(&repo.join(id).join(format!("{name}.c")), "int x;\n");
}

/// The files of the repository with features `acme`: its root vendor
/// `acme` with namespace `acme` and the member `acme-oem`, a C feature
/// `acme/drv/x` with the alias `acme/old_x`, a feature of the member and
/// a header.
fn acme_files(repo: &Path) {
    write(
        &repo.join("vendor.toml"),
        "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nmembers = [\"acme/oem\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    );
    write(
        &repo.join("acme/oem/vendor.toml"),
        "schema = 1\nid = \"acme-oem\"\nname = \"Acme OEM\"\nnamespace = \"acme/oem\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"acme\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    );
    c_feature(repo, "acme/drv/x", "aliases = [\"acme/old_x\"]\n");
    c_feature(repo, "acme/oem/drv/y", "");
    write(&repo.join("include/acme/a.h"), "#define ACME 1\n");
}

/// A case whose project loads the repository with features `acme` beside
/// lunar's (whose root vendor.toml is `VENDOR_TOML`), both with
/// `features = true` in trust.toml; `change` edits acme's files before
/// its first commit. Nothing is locked yet.
fn acme_case(name: &str, change: impl FnOnce(&Path)) -> (Case, PathBuf) {
    let mut case = case(name);
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"private\"", "\"public\""),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "vendor.toml"]);
    add_vendor_entry(
        &mut case,
        &format!("{{ id = \"acme\", local = \"../acme-repo\", url = \"{ACME_URL}\" }}"),
    );
    trust_features(&case, "github.com/example/acme");
    let acme = case.base.join("acme-repo");
    acme_files(&acme);
    change(&acme);
    git(&acme, &["init", "-q"]);
    git(&acme, &["add", "-A"]);
    git(&acme, &["commit", "-q", "-m", "acme"]);
    (case, acme)
}

#[test]
fn an_entry_with_features_that_another_repository_declares_is_refused() {
    // acme's member takes the ID of lunar's entry.
    let (case, _) = acme_case("acme-ids", |repo| {
        let file = repo.join("acme/oem/vendor.toml");
        let text = fs::read_to_string(&file).unwrap();
        write(&file, &text.replace("id = \"acme-oem\"", "id = \"lunar\""));
    });
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "vendor lunar of lunar.toml is also a vendor of the acme repository; vendor IDs are unique across every vendor"
        ),
        "{err:#}"
    );
    let report = lunar_core::infra::error::error_report(&err);
    assert_eq!(
        report.hint.as_deref(),
        Some(
            "give each vendor an ID of its own, in the vendor.toml that declares it and, for an entry, in lunar.toml"
        )
    );
}

/// trust.toml of `case` with `features = true` for `url`.
fn trust_features(case: &Case, url: &str) {
    let file = case.project.root.join("trust.toml");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        text.replacen(
            "trusted = [\n",
            &format!("trusted = [\n  {{\n    features = true,\n    url = \"{url}\",\n  }},\n\n"),
            1,
        ),
    )
    .unwrap();
}

/// What `vendor lock` of `case` says when it fails: the error code and
/// the whole message.
fn lock_error(case: &Case) -> (Option<&'static str>, String) {
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert!(
        !case.project.root.join("lunar.lock").exists(),
        "nothing is written: {err:#}"
    );
    (code_of(&err), format!("{err:#}"))
}

#[test]
fn a_second_repository_with_features_joins_the_project_index() {
    let (case, acme) = acme_case("acme-joins", |_| {});
    let report = vendor::lock(&case.project, &case.home).unwrap();
    let ids: Vec<&str> = report
        .vendors
        .iter()
        .map(|v| match v {
            vendor::LockedVendorReport::Single(r) => r.id.as_str(),
            vendor::LockedVendorReport::Branches(r) => r.id.as_str(),
        })
        .collect();
    assert_eq!(ids, ["lunar", "acme"]);
    let lock = Lock::load(&case.project.root).unwrap();
    let commit = git(&acme, &["rev-parse", "HEAD"]);
    assert_eq!(lock.vendor("acme").unwrap().commit, commit);
    assert!(lock.vendor("lunar").is_some());
    // vendor show lists acme with its manifest.
    let shown = vendor::show(&case.project, &case.home).unwrap();
    let acme_shown = shown.vendors.iter().find(|v| v.id == "acme").unwrap();
    assert_eq!(acme_shown.error, None, "{acme_shown:?}");
    let manifest = acme_shown.manifest.as_ref().unwrap();
    assert!(manifest.features);
    assert_eq!(manifest.namespace, "acme");
    assert_eq!(manifest.members[0].id.as_deref(), Some("acme-oem"));
    // The project index holds both repositories.
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    for id in ["acme/drv/x", "acme/oem/drv/y", "lunar_info"] {
        assert!(index.features.contains_key(id), "{id}");
    }
    let resolved = index.resolve(&["acme/old_x".to_string()]).unwrap();
    assert_eq!(resolved.ids(), ["acme/drv/x"]);
    assert_eq!(index.vendor_of("acme/drv/x"), "acme");
    assert_eq!(index.vendor_of("acme/oem/drv/y"), "acme-oem");
    assert_eq!(index.local_id("acme/oem/drv/y"), "drv/y");
    assert_eq!(index.vendor_of("lunar_info"), "lunar");
    assert_eq!(index.repository_of("acme/drv/x"), "acme");
    let read = index
        .read_files(&names(&[
            "acme/drv/x/x.c",
            "include/acme/a.h",
            "lunar_info/lunar_info.c",
        ]))
        .unwrap();
    assert_eq!(read["acme/drv/x/x.c"], b"int x;\n");
    assert_eq!(read["include/acme/a.h"], b"#define ACME 1\n");
    assert_eq!(read["lunar_info/lunar_info.c"], b"committed\n");
    // A working tree of lunar's repository takes acme at its locked
    // commit all the same.
    let tree = vendor::index(
        &case.project,
        &case.home,
        &VendorInput::dir(case.repo.clone()),
    )
    .unwrap();
    assert!(tree.features.contains_key("acme/drv/x"));
    assert_eq!(
        tree.dir(),
        Some(case.repo.canonicalize().unwrap().as_path())
    );
}

#[test]
fn a_second_repository_with_features_keeps_to_its_own_namespace() {
    type Change = Box<dyn Fn(&Path)>;
    let cases: Vec<(&str, Change, &str, &str)> = vec![
        (
            "acme-root-ns",
            Box::new(|acme: &Path| {
                let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
                write(
                    &acme.join("vendor.toml"),
                    &text.replace("namespace = \"acme\"", "namespace = \"\""),
                );
            }),
            "vendor.namespace_conflict",
            "namespace \"\" belongs to the lunar vendor",
        ),
        (
            "acme-lunar-top",
            Box::new(|acme: &Path| {
                let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
                write(
                    &acme.join("vendor.toml"),
                    &text
                        .replace("namespace = \"acme\"", "namespace = \"lunar_info\"")
                        .replace("members = [\"acme/oem\"]\n", ""),
                );
                fs::remove_dir_all(acme.join("acme")).unwrap();
                fs::remove_dir_all(acme.join("include/acme")).unwrap();
                c_feature(acme, "lunar_info/drv", "");
            }),
            "vendor.namespace_conflict",
            "has the root namespace lunar_info, a top-level entry of repository lunar",
        ),
        (
            "acme-include",
            Box::new(|acme: &Path| write(&acme.join("include/other.h"), "#define O 1\n")),
            "vendor.namespace_conflict",
            "include path include/other.h of repository acme lies outside include/acme/",
        ),
        (
            "acme-outside",
            Box::new(|acme: &Path| c_feature(acme, "drv/q", "")),
            "vendor.namespace_conflict",
            "definition directory drv/q of repository acme is not below its root namespace acme/",
        ),
        (
            "acme-unknown",
            Box::new(|acme: &Path| {
                let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
                write(
                    &acme.join("vendor.toml"),
                    &text.replace("requires = [\"lunar\"]", "requires = [\"lunar\", \"nope\"]"),
                );
            }),
            "vendor.dependency_invalid",
            "requires names vendor nope, which is not loaded",
        ),
    ];
    for (name, change, code, message) in cases {
        let (case, _) = acme_case(name, change);
        let (found, text) = lock_error(&case);
        assert_eq!(found, Some(code), "{name}: {text}");
        assert!(text.contains(message), "{name}: {text}");
    }
}

#[test]
fn vendor_ids_are_unique_across_repositories_with_features() {
    let (case, _) = acme_case("acme-id-clash", |acme| {
        let text = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
        write(
            &acme.join("acme/oem/vendor.toml"),
            &text.replace("id = \"acme-oem\"", "id = \"lunar-x\""),
        );
    });
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/x\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(&case.repo.join("oems/x/vendor.toml"), MEMBER_TOML);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "member"]);
    let (found, text) = lock_error(&case);
    assert_eq!(found, Some("vendor.manifest_invalid"), "{text}");
    assert!(
        text.contains(
            "vendor lunar-x of repository acme has the ID of a vendor of repository lunar"
        ),
        "{text}"
    );
}

#[test]
fn a_root_id_that_nests_under_lunar_prefix_is_refused() {
    let (mut case, _) = acme_case("acme-prefix", |acme| {
        let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &text.replace("id = \"acme\"", "id = \"lunar-acme\""),
        );
        let member = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
        write(
            &acme.join("acme/oem/vendor.toml"),
            &member.replace("requires = [\"acme\"]", "requires = [\"lunar-acme\"]"),
        );
    });
    // The entry has the root vendor's ID.
    let root = case.project.root.clone();
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        text.replace("id = \"acme\"", "id = \"lunar-acme\""),
    )
    .unwrap();
    case.project = Project::load(&root).unwrap();
    let (found, text) = lock_error(&case);
    assert_eq!(found, Some("vendor.namespace_conflict"), "{text}");
    assert!(
        text.contains("vendor lunar-acme of repository lunar-acme has the Kconfig prefix LUNAR_ACME_, which is or nests with the prefix LUNAR_"),
        "{text}"
    );
}

#[test]
fn the_root_vendor_of_a_repository_with_features_has_the_id_of_its_entry() {
    let (case, acme) = acme_case("acme-root-id", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
    write(
        &acme.join("vendor.toml"),
        &text.replace("id = \"acme\"", "id = \"acme2\""),
    );
    let member = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
    write(
        &acme.join("acme/oem/vendor.toml"),
        &member.replace("requires = [\"acme\"]", "requires = [\"acme2\"]"),
    );
    git(&acme, &["commit", "-q", "-am", "renamed"]);
    // The lock that names the old commit still builds; the new commit is
    // refused, by the index and by the lock.
    vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.manifest_invalid"), "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("id \"acme2\" does not match the vendor \"acme\" of lunar.toml"),
        "{err:#}"
    );
}

#[test]
fn an_alias_that_is_a_feature_of_lunar_stops_the_lock() {
    let (case, _) = acme_case("acme-alias", |acme| {
        c_feature(acme, "acme/drv/x", "aliases = [\"lunar_info\"]\n");
    });
    let (found, text) = lock_error(&case);
    assert_eq!(found, Some("vendor.manifest_invalid"), "{text}");
    assert!(
        text.contains(
            "alias lunar_info of repository acme is the ID of a feature of repository lunar"
        ),
        "{text}"
    );
}

#[test]
fn repositories_with_features_cannot_require_each_other_in_a_cycle() {
    let (case, _) = acme_case("acme-cycle", |_| {});
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}requires = [\"acme\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    git(&case.repo, &["commit", "-q", "-am", "requires acme"]);
    let (found, text) = lock_error(&case);
    assert_eq!(found, Some("vendor.dependency_invalid"), "{text}");
    assert!(
        text.contains("vendors depend on each other in a cycle: lunar -> acme -> lunar"),
        "{text}"
    );
}

/// The features `ids` of `case`, under the profile `probe`, resolved
/// from `input` and staged below `staging`.
fn resolved_probe(
    case: &mut Case,
    ids: &[&str],
    input: &VendorInput,
    staging: &Path,
) -> anyhow::Result<lunar_core::build::ResolvedFeatures> {
    let features: Vec<String> = ids.iter().map(|id| format!("\"{id}\"")).collect();
    case.project.profiles.insert(
        "probe".into(),
        lunar_core::config::Profile::parse(&format!(
            "name = \"probe\"\nsource = \"android16-6.12\"\nfeatures = [{}]\n",
            features.join(", ")
        ))
        .unwrap(),
    );
    let (project, home) = (&case.project, &case.home);
    let (profile, _, index) = lunar_core::build::build_profile(project, "probe", &mut || {
        vendor::derivation_index(project, home, input)
    })?;
    let mut index = index;
    let resolved = lunar_core::build::resolve_features(
        &profile,
        project.source(&profile.source)?,
        &[],
        false,
        &mut lunar_core::plugin::hook::BuildHooks::None,
        &mut || match index.take() {
            Some(index) => Ok(index),
            None => vendor::derivation_index(project, home, input),
        },
        &mut |index, names| vendor::stage(project, home, input, index, names, staging),
    )?;
    Ok(resolved.expect("the profile selects features"))
}

#[test]
fn a_build_stages_each_repository_with_features_in_its_own_directory() {
    const SPDX: &str = "// SPDX-License-Identifier: GPL-2.0-only\n";
    // A C feature on by default whose license comes from the SPDX header
    // of its source.
    let headed = |repo: &Path, id: &str| {
        let name = id.rsplit('/').next().unwrap();
        let manifest = repo.join(id).join("manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        write(
            &manifest,
            &format!(
                "{}[preset]\nenable = true\n",
                text.replace("license = { spdx = \"GPL-2.0-only\" }\n", "")
            ),
        );
        write(
            &repo.join(id).join(format!("{name}.c")),
            &format!("{SPDX}int x;\n"),
        );
    };
    let (mut case, acme) = acme_case("acme-build", |acme| headed(acme, "acme/drv/x"));
    c_feature(&case.repo, "sched/demo", "");
    headed(&case.repo, "sched/demo");
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "demo"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let staging = case.base.join("work/vendor");
    let ids = ["sched/demo", "acme/drv/x"];
    let resolved = resolved_probe(&mut case, &ids, &VendorInput::locked(), &staging).unwrap();
    let planned: Vec<&str> = resolved
        .planned
        .iter()
        .map(|f| f.spec.name.as_str())
        .collect();
    assert_eq!(planned, ids);
    // lunar's files below vendor/lunar/, acme's below vendor/acme/, with
    // acme's include/ beside them.
    assert!(staging.join("lunar/sched/demo/demo.c").is_file());
    assert!(staging.join("acme/acme/drv/x/x.c").is_file());
    assert!(staging.join("acme/include/acme/a.h").is_file());
    assert!(!staging.join("lunar/acme").exists());
    assert!(!staging.join("acme/sched").exists());
    assert_eq!(
        resolved.view.join("acme/drv/x"),
        staging.join("acme/acme/drv/x")
    );
    assert_eq!(
        resolved.view.join("sched/demo"),
        staging.join("lunar/sched/demo")
    );
    let rows: Vec<(&str, Option<&str>, bool)> = resolved
        .records
        .iter()
        .map(|r| (r.id.as_str(), r.record.commit.as_deref(), r.record.dirty))
        .collect();
    let lunar_commit = git(&case.repo, &["rev-parse", "HEAD"]);
    let acme_commit = git(&acme, &["rev-parse", "HEAD"]);
    assert_eq!(
        rows,
        [
            ("lunar", Some(lunar_commit.as_str()), false),
            ("acme", Some(acme_commit.as_str()), false)
        ]
    );
    // With a working tree for acme, only acme is read from it.
    write(&acme.join("acme/drv/x/x.c"), &format!("{SPDX}int tree;\n"));
    write(
        &case.repo.join("sched/demo/demo.c"),
        &format!("{SPDX}int tree;\n"),
    );
    let input = VendorInput::locked().with_tree("acme", &acme);
    let resolved = resolved_probe(&mut case, &ids, &input, &staging).unwrap();
    assert_eq!(
        fs::read_to_string(staging.join("acme/acme/drv/x/x.c")).unwrap(),
        format!("{SPDX}int tree;\n")
    );
    assert_eq!(
        fs::read_to_string(staging.join("lunar/sched/demo/demo.c")).unwrap(),
        format!("{SPDX}int x;\n")
    );
    let acme_row = &resolved.records[1].record;
    assert_eq!(resolved.records[1].id, "acme");
    assert!(acme_row.dirty && acme_row.commit.is_none());
    assert_eq!(
        acme_row.path.as_deref(),
        Some(fs::canonicalize(&acme).unwrap().to_str().unwrap())
    );
    assert_eq!(
        resolved.records[0].record.commit.as_deref(),
        Some(lunar_commit.as_str())
    );
}

#[test]
fn staging_reads_the_commits_of_the_lock_the_index_was_built_from() {
    let (case, acme) = acme_case("acme-one-lock", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let input = VendorInput::locked();
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    let old = git(&acme, &["rev-parse", "HEAD"]).trim().to_string();
    // lunar.lock moves on to a new commit of acme after indexing.
    write(&acme.join("acme/drv/x/x.c"), "int changed;\n");
    git(&acme, &["commit", "-q", "-am", "change"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let staging = case.base.join("work/vendor");
    let names = ["acme/drv/x".to_string()];
    let staged =
        vendor::stage(&case.project, &case.home, &input, &index, &names, &staging).unwrap();
    let row = staged.records.iter().find(|r| r.id == "acme").unwrap();
    assert_eq!(row.record.commit.as_deref(), Some(old.as_str()));
    let text = fs::read_to_string(staging.join("acme/acme/drv/x/x.c")).unwrap();
    assert_eq!(text, "int x;\n");
}

#[test]
fn vendor_sources_keep_the_lock_of_the_project_that_read_it() {
    let first = case("one-lock-first");
    let second = case("one-lock-second");
    vendor::lock(&first.project, &first.home).unwrap();
    vendor::lock(&second.project, &second.home).unwrap();
    let input = VendorInput::locked();
    input.lock(&first.project).unwrap();
    let err = input.lock(&second.project).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("hold the lock of the project at"), "{text}");
    // A clone of the input shares the snapshot, and so the refusal.
    assert!(input.clone().lock(&second.project).is_err());
    assert!(input.lock(&first.project).is_ok());
}

#[test]
fn a_linked_directory_of_a_working_tree_is_not_staged() {
    let (case, acme) = acme_case("acme-linked-include", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    // acme's include/ is a link to a directory outside its tree.
    let elsewhere = case.base.join("elsewhere");
    fs::rename(acme.join("include"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, acme.join("include")).unwrap();
    let input = VendorInput::locked().with_tree("acme", &acme);
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    let staging = case.base.join("work/vendor");
    let names = ["acme/drv/x".to_string()];
    let err = vendor::stage(&case.project, &case.home, &input, &index, &names, &staging)
        .expect_err("a linked include/ is refused");
    let text = format!("{err:#}");
    assert!(text.contains("include is a symbolic link"), "{text}");
    assert!(!staging.join("acme/include").exists());
}

/// A case with lunar's C feature `sched/demo` and acme's `acme/drv/x`,
/// both repositories locked, and a profile `probe` that selects both.
/// Forward: vendor lunar requires acme (and acme not lunar), and
/// `sched/demo` takes headers from acme's unselected `acme/drv/h`
/// (`include/h.h`), and requires `acme/drv/x`. Otherwise acme requires
/// lunar, and `acme/drv/x` takes headers from lunar's unselected
/// `sched/lh` (`include/lh.h`) and requires `sched/demo`.
fn two_repository_case(name: &str, forward: bool) -> (Case, PathBuf) {
    // Feature `id` on by default, with an SPDX header in its C source,
    // which gives the license.
    let spdx = |repo: &Path, id: &str| {
        let name = id.rsplit('/').next().unwrap();
        let manifest = repo.join(id).join("manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        let license = "license = { spdx = \"GPL-2.0-only\" }\n";
        write(
            &manifest,
            &format!("{}[preset]\nenable = true\n", text.replace(license, "")),
        );
        write(
            &repo.join(id).join(format!("{name}.c")),
            "// SPDX-License-Identifier: GPL-2.0-only\nint x;\n",
        );
    };
    let (mut case, acme) = acme_case(name, |acme| {
        let file = acme.join("vendor.toml");
        let text = fs::read_to_string(&file).unwrap();
        if forward {
            write(&file, &text.replace("requires = [\"lunar\"]\n", ""));
        }
        let target = if forward {
            ""
        } else {
            "relations = { requires = [\"sched/demo\"], optional = [\"sched/lh\"] }\n"
        };
        let manifest = acme.join("acme/drv/x/manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        write(
            &manifest,
            &text.replace("license = ", &format!("{target}license = ")),
        );
        c_feature(acme, "acme/drv/h", "");
        write(&acme.join("acme/drv/h/include/h.h"), "#define H 1\n");
        for id in ["acme/drv/x", "acme/drv/h"] {
            spdx(acme, id);
        }
    });
    if forward {
        let file = case.repo.join("vendor.toml");
        let text = fs::read_to_string(&file).unwrap();
        write(
            &file,
            &text.replace("license = ", "requires = [\"acme\"]\nlicense = "),
        );
    }
    let target = if forward {
        "relations = { requires = [\"acme/drv/x\"], optional = [\"acme/drv/h\"] }\n"
    } else {
        ""
    };
    c_feature(&case.repo, "sched/demo", target);
    c_feature(&case.repo, "sched/lh", "");
    write(&case.repo.join("sched/lh/include/lh.h"), "#define LH 1\n");
    for id in ["sched/demo", "sched/lh"] {
        spdx(&case.repo, id);
    }
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "demo"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let profile = "name = \"probe\"\nsource = \"android16-6.12\"\nfeatures = [\"sched/demo\", \"acme/drv/x\"]\n";
    case.project.profiles.insert(
        "probe".into(),
        lunar_core::config::Profile::parse(profile).unwrap(),
    );
    (case, acme)
}

#[test]
fn two_repositories_integrate_into_one_kernel_tree() {
    for forward in [true, false] {
        let name = if forward {
            "acme-integrate"
        } else {
            "acme-integrate-back"
        };
        let (mut case, _) = two_repository_case(name, forward);
        let src = integrated(&mut case);
        assert!(src.join("lunar/sched/demo/demo.c").is_file());
        assert!(src.join("lunar/acme/drv/x/x.c").is_file());
        // The headers of the unselected target go below the root of its
        // own vendor: acme's below include/acme/, lunar's below
        // include/lunar/.
        let (path, text) = if forward {
            ("include/acme/h.h", "#define H 1\n")
        } else {
            ("include/lunar/lh.h", "#define LH 1\n")
        };
        assert_eq!(fs::read_to_string(src.join(path)).unwrap(), text, "{name}");
        // lunar's feature in the main menu, acme's in its submenu inside
        // it.
        let kconfig = fs::read_to_string(src.join("lunar/Kconfig")).unwrap();
        let menus = concat!(
            "menu \"Test\"\n\n",
            "source \"lunar/sched/demo/Kconfig\"\n",
            "\nmenu \"Acme\"\n\n",
            "source \"lunar/acme/drv/x/Kconfig\"\n",
            "\nendmenu\n",
            "\nendmenu\n",
        );
        assert!(kconfig.ends_with(menus), "{kconfig}");
        // The dependencies on the features of the other repository stay.
        let (feature, lines) = if forward {
            ("sched/demo", ["ACME_DRV_X", "(ACME_DRV_H || !ACME_DRV_H)"])
        } else {
            (
                "acme/drv/x",
                ["LUNAR_SCHED_DEMO", "(LUNAR_SCHED_LH || !LUNAR_SCHED_LH)"],
            )
        };
        let text = fs::read_to_string(src.join("lunar").join(feature).join("Kconfig")).unwrap();
        for symbol in lines {
            let line = format!("\tdepends on {symbol}\n");
            assert!(text.contains(&line), "{name}: {line}{text}");
        }
    }
}

#[test]
fn a_contributor_is_in_the_menu_of_its_own_repository() {
    for forward in [true, false] {
        let name = if forward {
            "acme-contrib"
        } else {
            "acme-contrib-back"
        };
        let (mut case, acme) = two_repository_case(name, forward);
        // Forward: lunar's sched/c contributes to acme's acme/drv/x;
        // otherwise acme's acme/drv/c to lunar's sched/demo.
        let (host_repo, host, object, repo, id, hooks) = if forward {
            (
                acme.clone(),
                "acme/drv/x",
                "x_all",
                case.repo.clone(),
                "sched/c",
                "ACME_DRV_X_OEM_HOOKS",
            )
        } else {
            (
                case.repo.clone(),
                "sched/demo",
                "demo_all",
                acme.clone(),
                "acme/drv/c",
                "LUNAR_SCHED_DEMO_OEM_HOOKS",
            )
        };
        let config = host_repo.join(host).join("config.toml");
        write(
            &config,
            "[enable]\n\n[oem_hooks]\ntype = \"bool\"\ndescription = \"Calls the contribution.\"\n",
        );
        // A contribution goes into an object of several files.
        let source = host.rsplit('/').next().unwrap();
        write(
            &host_repo.join(host).join("build.toml"),
            &format!(
                "object = [{{ name = \"{object}\", sources = [\"{source}.c\", \"util.c\"], when = \"enable\" }}]\n"
            ),
        );
        write(
            &host_repo.join(host).join("util.c"),
            "// SPDX-License-Identifier: GPL-2.0-only\nint u;\n",
        );
        c_feature(&repo, id, "");
        let file = id.rsplit('/').next().unwrap();
        let manifest = repo.join(id).join("manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        write(&manifest, &format!("{text}[preset]\nenable = true\n"));
        write(
            &repo.join(id).join(format!("{file}.c")),
            "// SPDX-License-Identifier: GPL-2.0-only\nint c;\n",
        );
        write(
            &repo.join(id).join("build.toml"),
            &format!(
                "contribute = [{{ host = \"{host}\", object = \"{object}\", sources = [\"{file}.c\"], when = \"enable\" }}]\n"
            ),
        );
        for dir in [&host_repo, &repo] {
            git(dir, &["add", "-A"]);
            git(dir, &["commit", "-q", "-m", "contribution"]);
        }
        vendor::lock(&case.project, &case.home).unwrap();
        let src = integrated_with(&mut case, &["sched/demo", "acme/drv/x", id]);
        let kconfig = fs::read_to_string(src.join("lunar/Kconfig")).unwrap();
        let sub = kconfig.find("menu \"Acme\"").expect("acme's submenu");
        let line = kconfig
            .lines()
            .find(|line| line.contains("/contrib/"))
            .expect("the contributor's Kconfig");
        let at = kconfig.find(line).unwrap();
        // lunar's contributor before acme's submenu, acme's inside it.
        assert_eq!(at > sub, !forward, "{name}: {kconfig}");
        // It selects the OEM hooks of its host in the other repository.
        let dir = line.trim_start_matches("source \"").trim_end_matches('"');
        let text = fs::read_to_string(src.join(dir)).unwrap();
        assert!(
            text.contains(&format!("\tselect {hooks}\n")),
            "{name}: {text}"
        );
    }
}

#[test]
fn what_a_build_writes_per_repository_follows_lunar_toml() {
    let (mut case, _) = two_repository_case("zeta-order", false);
    // zeta, written before acme in lunar.toml.
    let zeta = case.base.join("zeta-repo");
    write(
        &zeta.join("vendor.toml"),
        "schema = 1\nid = \"zeta\"\nname = \"Zeta\"\nnamespace = \"zeta\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    );
    c_feature(&zeta, "zeta/drv/z", "");
    let manifest = zeta.join("zeta/drv/z/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    let text = text.replace("license = { spdx = \"GPL-2.0-only\" }\n", "");
    write(&manifest, &format!("{text}[preset]\nenable = true\n"));
    write(
        &zeta.join("zeta/drv/z/z.c"),
        "// SPDX-License-Identifier: GPL-2.0-only\nint z;\n",
    );
    git(&zeta, &["init", "-q"]);
    git(&zeta, &["add", "-A"]);
    git(&zeta, &["commit", "-q", "-m", "zeta"]);
    add_vendor_entry(
        &mut case,
        "{ id = \"zeta\", local = \"../zeta-repo\", url = \"git@github.com:example/zeta.git\" }",
    );
    trust_features(&case, "github.com/example/zeta");
    vendor::lock(&case.project, &case.home).unwrap();
    let ids = ["sched/demo", "acme/drv/x", "zeta/drv/z"];
    let staging = case.base.join("work/vendor");
    let resolved = resolved_probe(&mut case, &ids, &VendorInput::locked(), &staging).unwrap();
    let rows: Vec<&str> = resolved.records.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(rows, ["lunar", "zeta", "acme"]);
    let repos: Vec<&str> = resolved
        .view
        .repos()
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(repos, ["lunar", "zeta", "acme"]);
    let titles: Vec<&str> = resolved
        .menu
        .subs
        .iter()
        .map(|s| s.title.as_str())
        .collect();
    assert_eq!(titles, ["Zeta", "Acme"]);
}

/// Stages the build of profile `probe` of `case` from the locked commits
/// and integrates it into a copy of the top level of a kernel tree,
/// which it returns.
fn integrated(case: &mut Case) -> PathBuf {
    integrated_with(case, &["sched/demo", "acme/drv/x"])
}

/// [`integrated`] of the features `ids`.
fn integrated_with(case: &mut Case, ids: &[&str]) -> PathBuf {
    use lunar_core::build::feature::{self, Macros};
    use lunar_core::build::generate::{Generator, Scope};

    let staging = case.base.join("work/vendor");
    let resolved = resolved_probe(case, ids, &VendorInput::locked(), &staging).unwrap();
    let top = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/android16-6.12/top");
    let src = case.base.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top.join(file)).unwrap(),
        );
    }
    let source = case.project.source("android16-6.12").unwrap();
    let flavor = lunar_core::config::Flavor::Gki;
    let macros = Macros::new(source, flavor, None, "2026.10.1").unwrap();
    let generator = Generator {
        runtime: None,
        scope: Scope::All("lunar"),
        source: None,
    };
    let record = feature::integrate(
        &src,
        &resolved.view,
        &resolved.planned,
        &macros,
        &resolved.menu,
        &lunar_core::kmi::pins::Pins::default(),
        &generator,
    )
    .unwrap();
    let mut features = record.features;
    features.sort();
    let mut ids = ids.to_vec();
    ids.sort();
    assert_eq!(features, ids);
    src
}

#[test]
fn features_of_another_repository_name_it() {
    use lunar_core::build::{explain, show};

    let (case, _) = two_repository_case("acme-marks", false);
    let input = VendorInput::locked();
    let shown = show::resolve(&case.project, &case.home, "probe", &input).unwrap();
    let marks: Vec<(&str, Option<&str>)> = shown
        .features
        .iter()
        .map(|f| (f.id.as_str(), f.repository.as_deref()))
        .collect();
    assert_eq!(marks, [("sched/demo", None), ("acme/drv/x", Some("acme"))]);
    let json = serde_json::to_value(&shown.features).unwrap();
    assert!(json[0].get("repository").is_none(), "{json}");
    assert_eq!(json[1]["repository"], "acme");
    let explained = |subject: &str| {
        let request = explain::Request {
            subject,
            kind: None,
            profile: Some("probe"),
            input: &input,
        };
        let explanation = explain::explain(&case.project, &case.home, &request).unwrap();
        serde_json::to_value(explanation).unwrap()
    };
    let acme = explained("acme/drv/x");
    assert_eq!(acme["definition"]["repository"], "acme");
    assert_eq!(acme["in_profile"]["features"][0]["repository"], "acme");
    let lunar = explained("sched/demo");
    assert!(lunar["definition"].get("repository").is_none(), "{lunar}");
    assert!(
        lunar["in_profile"]["features"][0]
            .get("repository")
            .is_none(),
        "{lunar}"
    );
}

/// A fetcher that a plan without a release channel never calls.
struct NoFetcher;

impl lunar_core::infra::remote::Fetcher for NoFetcher {
    fn fetch(
        &self,
        _: &str,
        _: &lunar_core::infra::remote::GitRef,
        _: &str,
    ) -> Result<String, lunar_core::infra::error::FetchError> {
        unreachable!("the plan fetches nothing")
    }
    fn tags(&self, _: &str, _: &str) -> Result<Vec<String>, lunar_core::infra::error::FetchError> {
        unreachable!("the plan fetches nothing")
    }
    fn resolve_ref(
        &self,
        _: &str,
        _: &lunar_core::infra::remote::GitRef,
    ) -> Result<String, lunar_core::infra::error::FetchError> {
        unreachable!("the plan fetches nothing")
    }
    fn tree_entries(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Vec<lunar_core::infra::remote::TreeEntry>, lunar_core::infra::error::FetchError>
    {
        unreachable!("the plan fetches nothing")
    }
}

#[test]
fn the_plan_names_the_repository_of_a_feature_of_another_one() {
    use lunar_core::build::plan::{self, PlanOptions};
    use lunar_core::source::version::{Date, ProductVersion};

    let (case, _) = two_repository_case("acme-plan", false);
    let options = PlanOptions {
        version: Some(ProductVersion::Nightly(Date::today_utc())),
        ..PlanOptions::default()
    };
    let built = plan::plan(
        &case.project,
        &case.home,
        &NoFetcher,
        "probe",
        &VendorInput::locked(),
        &options,
    )
    .unwrap();
    let json = serde_json::to_value(&built).unwrap();
    let features = json["features"].as_array().unwrap();
    let of = |id: &str| features.iter().find(|f| f["id"] == id).unwrap();
    assert_eq!(of("acme/drv/x")["repository"], "acme");
    assert!(of("sched/demo").get("repository").is_none(), "{json}");
}

/// The entry `id` of the project of `case`.
fn entry<'a>(case: &'a Case, id: &str) -> &'a lunar_core::config::VendorEntry {
    case.project.config.vendor(id).unwrap()
}

#[test]
fn a_working_tree_of_another_repository_is_read_for_it_alone() {
    let (case, acme) = acme_case("acme-tree", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    // A feature only the working tree has.
    c_feature(&acme, "acme/drv/z", "");
    let locked = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    assert!(!locked.features.contains_key("acme/drv/z"));
    let input = VendorInput::locked().with_tree("acme", &acme);
    let tree = vendor::index(&case.project, &case.home, &input).unwrap();
    assert!(tree.features.contains_key("acme/drv/z"));
    assert_eq!(tree.repository_of("acme/drv/z"), "acme");
    // lunar's part is still its locked commit.
    assert!(tree.commit().is_some());
    let dir = vendor::working_tree_of(&case.project, &case.home, entry(&case, "acme"), &acme);
    assert_eq!(dir.unwrap(), fs::canonicalize(&acme).unwrap());
}

#[test]
fn a_working_tree_of_another_repository_must_be_that_repository() {
    let (case, acme) = acme_case("acme-tree-root", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let acme_entry = entry(&case, "acme");
    let tree_error = |text: &str| {
        write(&acme.join("vendor.toml"), text);
        let err =
            vendor::working_tree_of(&case.project, &case.home, acme_entry, &acme).unwrap_err();
        (code_of(&err), format!("{err:#}"))
    };
    let manifest = fs::read_to_string(acme.join("vendor.toml")).unwrap();
    let (code, text) = tree_error(&manifest.replace("id = \"acme\"", "id = \"acme2\""));
    assert_eq!(code, Some("vendor.manifest_invalid"), "{text}");
    assert!(
        text.contains("id \"acme2\" does not match the vendor \"acme\" of lunar.toml"),
        "{text}"
    );
    let (code, text) = tree_error(&manifest.replace("namespace = \"acme\"\n", ""));
    assert_eq!(code, Some("vendor.manifest_invalid"), "{text}");
    let (code, text) = tree_error(&manifest.replace("namespace = \"acme\"", "namespace = \"\""));
    assert_eq!(code, Some("vendor.manifest_invalid"), "{text}");
    assert!(text.contains("sets an empty namespace"), "{text}");
    fs::remove_file(acme.join("vendor.toml")).unwrap();
    let err = vendor::working_tree_of(&case.project, &case.home, acme_entry, &acme).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.manifest_invalid"), "{err:#}");
    write(&acme.join("vendor.toml"), &manifest);
    // The index checks a tree it is given the same way.
    write(
        &acme.join("vendor.toml"),
        &manifest.replace("id = \"acme\"", "id = \"acme2\""),
    );
    let input = VendorInput::locked().with_tree("acme", &acme);
    let err = vendor::index(&case.project, &case.home, &input).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.manifest_invalid"), "{err:#}");
    write(&acme.join("vendor.toml"), &manifest);
    // A tree for an entry that is no repository with features of the
    // project is refused by the index.
    let input = VendorInput::locked().with_tree("elsewhere", &acme);
    let err = vendor::index(&case.project, &case.home, &input).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.unknown"), "{err:#}");
}

#[test]
fn a_working_tree_needs_a_repository_with_features_at_the_locked_commit() {
    let (case, acme) = acme_case("acme-tree-kind", |_| {});
    // acme's locked commit is a vendor without features.
    let manifest = fs::read_to_string(acme.join("vendor.toml")).unwrap();
    write(
        &acme.join("vendor.toml"),
        "schema = 1\nid = \"acme\"\nname = \"Acme\"\nvisibility = \"public\"\n\n[license]\nspdx = \"Apache-2.0\"\n",
    );
    git(&acme, &["commit", "-q", "-am", "no features"]);
    vendor::lock(&case.project, &case.home).unwrap();
    write(&acme.join("vendor.toml"), &manifest);
    let err = vendor::working_tree_of(&case.project, &case.home, entry(&case, "acme"), &acme)
        .unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.directory_invalid"), "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("vendor acme is a vendor without features at the commit lunar.lock locks"),
        "{err:#}"
    );
}

#[test]
fn the_rust_features_of_another_repository_are_in_the_scope_of_lunars_runtime() {
    let (case, _) = acme_case("acme-rust", |acme| {
        write(&acme.join("acme/drv/x/x.rs"), "fn f() {}\n");
    });
    // lunar's repository provides the Rust runtime.
    write(
        &case.repo.join("rust/lunar/manifest.toml"),
        "name = \"lunar\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n",
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "runtime"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    // acme requires lunar: lunar's plugins see acme's root vendor.
    let scope = lunar_core::plugin::hook::Scope::of_vendor(&index, "lunar");
    assert_eq!(
        scope.vendors,
        Some(vec!["lunar".to_string(), "acme".to_string()])
    );
    // The runtime's plugin reads acme's feature with lunar's, in one scan;
    // the feature of acme's member, which does not require lunar
    // directly, stays outside.
    let units = lunar_core::kmi::scan::Units::of(
        &index,
        ["acme/drv/x", "acme/oem/drv/y", "lunar_info", "rust/lunar"],
    )
    .unwrap();
    let inside: Vec<&str> = units.inside.keys().map(String::as_str).collect();
    assert_eq!(inside, ["acme/drv/x", "lunar_info", "rust/lunar"]);
    let outside: Vec<&str> = units.outside.keys().map(String::as_str).collect();
    assert_eq!(outside, ["acme/oem/drv/y"]);
}

#[test]
fn a_plugin_without_features_sees_the_vendors_of_every_repository_that_require_it() {
    // lunar's member and acme both require the vendor without features
    // `extras`; its plugins see both, and its row records both.
    let (mut case, _) = graph_case("acme-scope", "oems/x", NEEDS_EXTRAS, "", PLAIN_PLUGIN);
    add_vendor_entry(
        &mut case,
        &format!("{{ id = \"acme\", local = \"../acme-repo\", url = \"{ACME_URL}\" }}"),
    );
    trust_features(&case, "github.com/example/acme");
    let acme = case.base.join("acme-repo");
    acme_files(&acme);
    let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
    write(
        &acme.join("vendor.toml"),
        &root.replace(
            "requires = [\"lunar\"]",
            "requires = [\"lunar\", { id = \"extras\", features = false }]",
        ),
    );
    git(&acme, &["init", "-q"]);
    git(&acme, &["add", "-A"]);
    git(&acme, &["commit", "-q", "-m", "acme"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    assert!(index.vendor_by_id("acme").is_some());
    let scope = lunar_core::plugin::hook::Scope::of_vendor(&index, "extras");
    assert_eq!(
        scope.vendors,
        Some(vec![
            "extras".to_string(),
            "lunar-x".to_string(),
            "acme".to_string()
        ])
    );
}

/// A plugin.toml of plugin `name` with a plan hook, the data directory
/// `lists` and the `version` that tells two copies apart.
fn data_plugin(name: &str, version: &str) -> String {
    format!(
        "name = \"{name}\"\nschema = 1\nversion = \"{version}\"\npermission = \"sandbox\"\nhooks = [\"plan\"]\ndata = [\"lists\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
    )
}

/// The plugin.toml at `plugins/x` of lunar's repository in
/// [`acme_plugin_case`].
const LUNAR_X: &str = "name = \"x\"\nschema = 1\nversion = \"9\"\npermission = \"sandbox\"\nhooks = [\"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n";

/// An acme case whose root vendor declares the plugin `x` at `plugins/x`,
/// at the root of acme's repository, and whose member declares `y` at
/// `acme/oem/tools/y`; acme's root holds the data directory `lists`.
/// lunar's repository has a `plugins/x` and a `lists` of its own, which
/// none of its vendors declares, and its root vendor declares the plugin
/// `l` at `plugins/l`.
fn acme_plugin_case(name: &str) -> (Case, PathBuf) {
    let (case, acme) = acme_case(name, |acme| {
        let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &root.replace("members", "plugins = [\"plugins/x\"]\nmembers"),
        );
        let member = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
        write(
            &acme.join("acme/oem/vendor.toml"),
            &member.replace("license", "plugins = [\"acme/oem/tools/y\"]\nlicense"),
        );
        write(&acme.join("plugins/x/plugin.toml"), &data_plugin("x", "1"));
        write(&acme.join("plugins/x/run.sh"), "#!/bin/sh\necho acme\n");
        write(
            &acme.join("acme/oem/tools/y/plugin.toml"),
            &data_plugin("y", "1"),
        );
        write(&acme.join("acme/oem/tools/y/run.sh"), "#!/bin/sh\n");
        write(&acme.join("lists/a.toml"), "from = \"acme\"\n");
    });
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML
            .replace("\"private\"", "\"public\"")
            .replace("license", "plugins = [\"plugins/l\"]\nlicense"),
    );
    write(
        &case.repo.join("plugins/l/plugin.toml"),
        "name = \"l\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n",
    );
    write(&case.repo.join("plugins/l/run.sh"), "#!/bin/sh\n");
    write(&case.repo.join("plugins/x/plugin.toml"), LUNAR_X);
    write(
        &case.repo.join("plugins/x/run.sh"),
        "#!/bin/sh\necho lunar\n",
    );
    write(&case.repo.join("lists/b.toml"), "from = \"lunar\"\n");
    // A feature of lunar's at the path of acme's data directory.
    c_feature(&case.repo, "lists/f", "");
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "plugins"]);
    (case, acme)
}

/// The scope of a plugin of acme's root vendor that sees acme alone.
fn acme_scope() -> lunar_core::plugin::hook::Scope {
    lunar_core::plugin::hook::Scope {
        owner: Some("acme".to_string()),
        vendors: Some(vec!["acme".to_string()]),
        selects: Some(vec!["acme".to_string()]),
        without_features: false,
    }
}

/// The data that plugin `plugin` reads with [`acme_scope`], as
/// `(vendor, file, from)`.
fn acme_data(
    index: &VendorIndex,
    plugin: &lunar_core::plugin::Plugin,
) -> Vec<(String, String, String)> {
    lunar_core::plugin::hook::read_data(index, plugin, &acme_scope())
        .unwrap()
        .into_iter()
        .map(|d| {
            (
                d.vendor,
                d.file,
                d.value["from"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn the_trust_record_lists_the_plugins_of_every_staged_repository_under_its_own() {
    let (case, acme) = acme_plugin_case("acme-plugins-trust");
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    let row = staged_row;
    let plugins = |uses: &[lunar_core::config::trust::TrustUse]| -> Vec<(String, String, String)> {
        let mut out: Vec<(String, String, String)> = uses
            .iter()
            .filter(|u| u.kind == "plugin")
            .map(|u| (u.name.clone().unwrap(), u.from.clone(), u.url.clone()))
            .collect();
        out.sort();
        out
    };
    let lunar_url = case.project.config.vendor("lunar").unwrap().url.clone();
    let expected = [
        (
            "l".to_string(),
            "vendor:lunar".to_string(),
            lunar_url.clone(),
        ),
        (
            "x".to_string(),
            "vendor:acme".to_string(),
            ACME_URL.to_string(),
        ),
        (
            "y".to_string(),
            "vendor:acme".to_string(),
            ACME_URL.to_string(),
        ),
    ];
    // Both read at their locked commits: each plugin under its repository.
    let staged = [row("lunar", None), row("acme", None)];
    let (uses, warnings) = lunar_core::plugin::vendor::staged_uses(&case.project, &lock, &staged);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(plugins(&uses), expected);
    // acme read from its working tree: what the tree declares, with the
    // URL of acme's entry.
    let staged = [row("lunar", None), row("acme", Some(&acme))];
    let (uses, warnings) = lunar_core::plugin::vendor::staged_uses(&case.project, &lock, &staged);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(plugins(&uses), expected);
    // lunar's repository alone records lunar's plugins alone.
    let (uses, _) =
        lunar_core::plugin::vendor::staged_uses(&case.project, &lock, &[row("lunar", None)]);
    assert_eq!(plugins(&uses), expected[..1]);
}

#[test]
fn the_plugins_of_another_repository_are_read_from_it_at_its_locked_commit() {
    let (case, _) = acme_plugin_case("acme-plugins-locked");
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    for (name, path) in [("x", "plugins/x"), ("y", "acme/oem/tools/y")] {
        let row = lock.plugin(name).unwrap();
        assert_eq!(
            (row.from.as_str(), row.path.as_str()),
            ("vendor:acme", path)
        );
    }
    // Discovery: lunar's repository, then acme's.
    let found =
        lunar_core::plugin::vendor::discover(&case.project, &case.home, &lock, &[]).unwrap();
    let order: Vec<(&str, String)> = found
        .plugins
        .iter()
        .map(|(p, _)| match &p.origin {
            lunar_core::plugin::Origin::Vendor { id, owner, .. } => {
                (p.name.as_str(), format!("{id}/{owner}"))
            }
            lunar_core::plugin::Origin::Project | lunar_core::plugin::Origin::Global { .. } => {
                (p.name.as_str(), String::new())
            }
        })
        .collect();
    assert_eq!(
        order,
        [
            ("l", "lunar/lunar".to_string()),
            ("x", "acme/acme".to_string()),
            ("y", "acme/acme-oem".to_string()),
        ]
    );
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let x = hooks.plugins.iter().find(|h| h.plugin.name == "x").unwrap();
    assert_eq!(x.problem, None);
    // acme's x, not the plugins/x of lunar's repository.
    assert_eq!(x.plugin.manifest_text, data_plugin("x", "1"));
    assert_eq!(
        fs::read_to_string(x.plugin.dir.join("run.sh")).unwrap(),
        "#!/bin/sh\necho acme\n"
    );
    assert!(hooks.plugins.iter().any(|h| h.plugin.name == "y"));
    // The data directory at the root of acme's root vendor is acme's.
    assert_eq!(
        acme_data(&index, &x.plugin),
        [(
            "acme".to_string(),
            "lists/a.toml".to_string(),
            "acme".to_string()
        )]
    );
    // Keys and the probe for `requires` read acme's plugin.toml too.
    lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    // A locked plugin of another repository runs up to the level that
    // trust.toml gives its URL.
    cap_acme_plugins(&case);
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let x = hooks.plugins.iter().find(|h| h.plugin.name == "x").unwrap();
    let problem = x.problem.as_deref().unwrap_or_default();
    assert!(
        problem.contains("is above the plugins level none") && problem.contains("example/acme"),
        "{problem}"
    );
}

/// trust.toml of `case` without the plugins level of acme's URL.
fn cap_acme_plugins(case: &Case) {
    let file = case.project.root.join("trust.toml");
    let text = fs::read_to_string(&file).unwrap();
    let capped = text.replacen(
        "    features = true,\n    plugins = \"sandbox\",\n    url = \"github.com/example/acme\",",
        "    features = true,\n    url = \"github.com/example/acme\",",
        1,
    );
    assert_ne!(capped, text, "{text}");
    fs::write(&file, capped).unwrap();
}

#[test]
fn the_plugins_run_from_the_commits_of_every_repository_that_was_indexed() {
    let (case, acme) = acme_plugin_case("acme-plugins-relocked");
    lock_confirmed(&case);
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let indexed = Lock::load(&case.project.root).unwrap();
    // acme is locked again at a commit that leaves its plugins alone.
    write(&acme.join("acme/drv/x/x.c"), "int y;\n");
    git(&acme, &["commit", "-q", "-am", "x"]);
    lock_confirmed(&case);
    // The index holds the lock it was built from: its plugins run from
    // the commits that were indexed, not from the lock written since.
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let x = hooks.plugins.iter().find(|h| h.plugin.name == "x").unwrap();
    let lunar_core::plugin::Origin::Vendor { commit, .. } = &x.plugin.origin else {
        panic!("{x:?}");
    };
    assert_eq!(Some(commit), indexed.vendor("acme").map(|row| &row.commit));
}

#[test]
fn a_plugin_name_read_in_place_comes_from_no_other_repository() {
    let (case, acme) = acme_plugin_case("acme-plugins-tree-twice");
    lock_confirmed(&case);
    // lunar's working tree declares its own plugins/x, acme's locked
    // commit has one too.
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"private\"", "\"public\"").replace(
            "license",
            "plugins = [\"plugins/l\", \"plugins/x\"]\nlicense",
        ),
    );
    let load = |input: &VendorInput| {
        let index = vendor::index(&case.project, &case.home, input).unwrap();
        let err = lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index)
            .unwrap_err();
        assert_eq!(code_of(&err), Some("trust.conflict"), "{err:#}");
        format!("{err:#}")
    };
    let err = load(&VendorInput::dir(case.repo.clone()));
    assert!(
        err.contains(
            "plugin x is declared by the working tree of lunar and by acme at its locked commit"
        ),
        "{err}"
    );
    // Both in place: one path of two repositories is two directories.
    let err = load(&VendorInput::dir(case.repo.clone()).with_tree("acme", &acme));
    assert!(
        err.contains("plugin x is declared more than once in the vendor working trees: vendor lunar at plugins/x of lunar, vendor acme at plugins/x of acme"),
        "{err}"
    );
}

#[test]
fn the_plugins_of_a_working_tree_of_another_repository_are_read_in_place() {
    let (case, acme) = acme_plugin_case("acme-plugins-tree");
    lock_confirmed(&case);
    write(&acme.join("lists/a.toml"), "from = \"acme tree\"\n");
    let input = VendorInput::locked().with_tree("acme", &acme);
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    assert!(hooks.unusable().is_none());
    let x = hooks.plugins.iter().find(|h| h.plugin.name == "x").unwrap();
    let acme_dir = fs::canonicalize(&acme).unwrap();
    assert_eq!(x.plugin.dir, acme_dir.join("plugins/x"));
    assert!(x.plugin.extracted.is_none());
    assert_eq!(x.plugin.manifest_text, data_plugin("x", "1"));
    let y = hooks.plugins.iter().find(|h| h.plugin.name == "y").unwrap();
    assert_eq!(y.plugin.dir, acme_dir.join("acme/oem/tools/y"));
    // In place, a plugin runs up to the level that trust.toml gives the
    // URL of its own repository.
    assert_eq!(x.problem, None);
    assert_eq!(
        acme_data(&index, &x.plugin),
        [(
            "acme".to_string(),
            "lists/a.toml".to_string(),
            "acme tree".to_string()
        )]
    );
    cap_acme_plugins(&case);
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let x = hooks.plugins.iter().find(|h| h.plugin.name == "x").unwrap();
    let problem = x.problem.as_deref().unwrap_or_default();
    assert!(
        problem.contains("is above the plugins level none") && problem.contains("example/acme"),
        "{problem}"
    );
}

#[cfg(unix)]
#[test]
fn a_link_on_the_plugin_path_of_a_working_tree_of_another_repository_is_refused() {
    let (case, acme) = acme_plugin_case("acme-plugins-link");
    lock_confirmed(&case);
    let moved = case.base.join("x-elsewhere");
    fs::rename(acme.join("plugins/x"), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, acme.join("plugins/x")).unwrap();
    let input = VendorInput::locked().with_tree("acme", &acme);
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    // The index took no snapshot through the link.
    assert!(
        index
            .plugins
            .iter()
            .any(|p| p.name == "x" && p.bytes.is_none()),
        "{:?}",
        index.plugins
    );
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    assert!(!hooks.plugins.iter().any(|h| h.plugin.name == "x"));
    let err = format!("{:#}", hooks.unusable().unwrap());
    assert!(
        err.contains("plugins/x/plugin.toml") && err.contains("never through a link"),
        "{err}"
    );
}

#[test]
fn two_repositories_may_not_declare_one_plugin_name() {
    let (case, _) = acme_plugin_case("acme-plugins-twice");
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"private\"", "\"public\"").replace(
            "license",
            "plugins = [\"plugins/l\", \"plugins/x\"]\nlicense",
        ),
    );
    git(&case.repo, &["commit", "-q", "-am", "x"]);
    let err = vendor::lock_confirmed_by(&case.project, &case.home, Some(&Yes)).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.conflict"), "{err:#}");
    assert!(
        format!("{err:#}").contains("vendor:acme at plugins/x")
            && format!("{err:#}").contains("vendor:lunar at plugins/x"),
        "{err:#}"
    );
}

#[test]
fn a_repository_with_features_needs_features_in_trust_toml() {
    let (case, _) = acme_case("acme-trust", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let file = case.project.root.join("trust.toml");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        text.replacen(
            "  {\n    features = true,\n    url = \"github.com/example/acme\",\n  },\n\n",
            "  {\n    url = \"github.com/example/acme\",\n  },\n\n",
            1,
        ),
    )
    .unwrap();
    let err = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
    assert!(
        format!("{err:#}").contains("github.com/example/acme"),
        "{err:#}"
    );
    // A working tree of acme is checked against its entry's URL too.
    let acme = case.base.join("acme-repo");
    let err = vendor::working_tree_of(&case.project, &case.home, entry(&case, "acme"), &acme)
        .unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
    let input = VendorInput::locked().with_tree("acme", &acme);
    let err = vendor::index(&case.project, &case.home, &input).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
}

#[test]
fn a_repository_with_features_that_cannot_be_read_stops_the_index() {
    let (case, acme) = acme_case("acme-unreadable", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let moved = case.base.join("acme-moved");
    fs::rename(&acme, &moved).unwrap();
    let err = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.directory_invalid"), "{err:#}");
    assert!(
        format!("{err:#}").contains("the kind of vendor acme at its locked commit cannot be read"),
        "{err:#}"
    );
    // A clone without the locked commit stops it too.
    git(&case.base, &["init", "-q", "acme-repo"]);
    let err = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.commit_missing"), "{err:#}");
    let lock = Lock::load(&case.project.root).unwrap();
    let index =
        lunar_core::build::vendor_graph::locked_index(&case.project, &case.home, &lock).unwrap();
    assert!(index.is_err(), "{index:?}");
}

#[test]
fn the_lock_audit_stops_on_a_repository_with_features_that_cannot_be_read() {
    use lunar_core::build::check_all::Status;
    let (case, acme) = acme_case("acme-audit", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    assert!(lock.plugins.is_empty(), "{:?}", lock.plugins);
    assert_eq!(lock_section(&case, None).status, Status::Pass);
    fs::rename(&acme, case.base.join("acme-moved")).unwrap();
    let section = lock_section(&case, None);
    assert_eq!(section.status, Status::Unavailable, "{section:?}");
    let reason = section.reason.unwrap_or_default();
    assert!(
        reason.contains("the kind of vendor acme at its locked commit cannot be read"),
        "{reason}"
    );
    let mut report = vendor::check(&case.project, &case.home, &case.repo, &[], None).unwrap();
    vendor::check_lock(&case.project, &case.home, &mut report).unwrap();
    let unchecked: Vec<_> = report
        .problems()
        .filter(|p| p.code == "N-UNCHECKED")
        .map(|p| p.message.clone())
        .collect();
    // The lock audit's alone: with lunar's repository the only one known,
    // the check of lunar's tree is as it is with lunar's repository alone.
    assert_eq!(unchecked.len(), 1, "{unchecked:?}");
    assert!(
        unchecked[0].starts_with("the scopes of lunar.lock were not audited"),
        "{unchecked:?}"
    );
    // A known repository with features that cannot be read gets the note
    // of the check of lunar's tree composed with it.
    fs::rename(case.base.join("acme-moved"), &acme).unwrap();
    untrust_acme(&case);
    let report = vendor::check(&case.project, &case.home, &case.repo, &[], None).unwrap();
    let unchecked: Vec<_> = report
        .problems()
        .filter(|p| p.code == "N-UNCHECKED")
        .map(|p| p.message.clone())
        .collect();
    assert!(
        unchecked
            .iter()
            .any(|m| m.starts_with("repository acme cannot be read at its locked commit")),
        "{unchecked:?}"
    );
}

#[test]
fn a_lunar_allow_entry_stays_lunar_s_beside_another_repository() {
    let pin = |scope: &str| {
        format!(
            "[[pin]]\ncheck = \"crc-pin\"\nscope = \"{scope}\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = {{ x = \"0x00000001\" }}\n"
        )
    };
    let (case, acme) = acme_case("acme-allow", |acme| {
        write(&acme.join("allow/kmi.toml"), &pin("acme/drv/x"));
    });
    write(&case.repo.join("allow/kmi.toml"), &pin("lunar_info"));
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "allow"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let vendors = lunar_core::allow::vendors_of(&index);
    let ids: Vec<&str> = vendors.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(ids, ["lunar"]);
    let today = lunar_core::source::version::Date::today_utc();
    let provider = lunar_core::allow::ProviderScope::of_index(&index);
    // Each repository's root vendor has the directory "" in its own tree:
    // each owns the features of its own repository only.
    let view = StagedView::of(&index, |id| {
        if id == "acme" {
            acme.clone()
        } else {
            case.repo.clone()
        }
    });
    let (entries, problems) = lunar_core::allow::staged_entries(&view, provider, today).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let owners: Vec<(&str, Option<&str>)> = entries
        .iter()
        .map(|e| (e.scope.as_str(), e.vendor.as_deref()))
        .collect();
    assert_eq!(
        owners,
        [("lunar_info", Some("lunar")), ("acme/drv/x", Some("acme"))]
    );
    // An entry of acme's root for a feature of lunar's is not acme's.
    write(&acme.join("allow/kmi.toml"), &pin("lunar_info"));
    let (_, problems) = lunar_core::allow::staged_entries(&view, provider, today).unwrap();
    assert!(
        problems.iter().any(|p| p
            .message
            .contains("scope \"lunar_info\" belongs to vendor \"\"")),
        "{problems:?}"
    );
}

#[test]
fn a_module_group_of_another_repository_reaches_the_hooks_and_is_read_from_it() {
    use lunar_core::config::module_groups::{BuiltBy, GroupLocation, ResolvedGroup};
    let (case, _) = acme_case("acme-group", |acme| {
        write(&acme.join("acme/grp/group.toml"), "id = \"grp\"\n");
        write(&acme.join("acme/grp/a.c"), "int acme;\n");
    });
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    // The group is acme's, and its files are read from acme's repository.
    assert!(
        index.groups.contains_key("acme/grp"),
        "{:?}",
        index.groups.keys()
    );
    assert_eq!(index.repository_of("acme/grp"), "acme");
    let files = index.read_files(&["acme/grp/a.c".to_string()]).unwrap();
    assert_eq!(files["acme/grp/a.c"], b"int acme;\n");
    let group = |id: &str| ResolvedGroup {
        id: id.to_string(),
        location: GroupLocation {
            vendor_dir: Some(id.to_string()),
            ..GroupLocation::default()
        },
        built_by: BuiltBy::Lunar,
        config: Vec::new(),
        exclude_modules: Vec::new(),
    };
    let groups = lunar_core::build::embed::ModuleGroups {
        sets: Vec::new(),
        groups: vec![group("groups/bt"), group("acme/grp")],
    };
    let hooked: Vec<(String, String)> = groups
        .hook_groups(&index)
        .into_iter()
        .map(|g| (g.id, g.vendor))
        .collect();
    assert_eq!(
        hooked,
        [
            ("groups/bt".to_string(), "lunar".to_string()),
            ("acme/grp".to_string(), "acme".to_string())
        ]
    );
    // acme requires lunar: lunar's plugins see acme's group; a plugin of
    // acme's member, which does not require lunar, does not see lunar's.
    let lunar = lunar_core::plugin::hook::Scope::of_vendor(&index, "lunar");
    assert!(lunar.sees_group(&index, "acme") && lunar.sees_group(&index, "lunar"));
    assert!(!lunar.sees_group(&index, "acme-oem"));
    let oem = lunar_core::plugin::hook::Scope::of_vendor(&index, "acme-oem");
    assert!(oem.sees_group(&index, "acme") && !oem.sees_group(&index, "lunar"));
}

#[test]
fn a_key_of_a_vendor_plugin_selects_features_of_another_repository_as_its_row_records() {
    // extras requires acme: its key selects a feature of acme's.
    let plugin = KEY_PLUGIN.replace("since", "selects = [\"acme/drv/x\"]\nsince");
    let (mut case, _) = graph_case(
        "acme-key",
        "oems/x",
        NEEDS_EXTRAS,
        "requires = [\"acme\"]\n",
        &plugin,
    );
    add_vendor_entry(
        &mut case,
        &format!("{{ id = \"acme\", local = \"../acme-repo\", url = \"{ACME_URL}\" }}"),
    );
    trust_features(&case, "github.com/example/acme");
    let acme = case.base.join("acme-repo");
    acme_files(&acme);
    git(&acme, &["init", "-q"]);
    git(&acme, &["add", "-A"]);
    git(&acme, &["commit", "-q", "-m", "acme"]);
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    assert!(
        lock.plugin("extra")
            .unwrap()
            .scope
            .contains(&"acme".to_string()),
        "{lock:?}"
    );
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    assert!(registry.get("fx.on").is_some());
    // A row that does not record acme does not let it.
    let without: Vec<String> = lock
        .plugin("extra")
        .unwrap()
        .scope
        .iter()
        .filter(|id| *id != "acme")
        .cloned()
        .collect();
    let without: Vec<&str> = without.iter().map(String::as_str).collect();
    record_scope(&case, "extra", &without);
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    assert!(registry.get("fx.on").is_none());
    assert!(
        registry
            .unlocked_note("fx.on")
            .is_some_and(|note| note.contains(
                "plugin extra would act on vendor acme, which lunar.lock does not record for it"
            )),
        "{:?}",
        registry.unlocked_note("fx.on")
    );
}

#[test]
fn plugin_discovery_stops_on_requires_that_do_not_resolve() {
    let case = case("discover-requires");
    let root = VENDOR_TOML.replace("\"private\"", "\"public\"");
    write(&case.repo.join("vendor.toml"), &root);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "vendor.toml"]);
    vendor::lock(&case.project, &case.home).unwrap();
    // The locked commit of lunar requires a vendor that is not loaded.
    write(
        &case.repo.join("vendor.toml"),
        &format!("{root}requires = [\"nope\"]\n"),
    );
    git(&case.repo, &["commit", "-q", "-am", "requires nope"]);
    let commit = git(&case.repo, &["rev-parse", "HEAD"]);
    let mut lock = Lock::load(&case.project.root).unwrap();
    for row in lock.vendors.iter_mut().filter(|v| v.id == "lunar") {
        row.commit = commit.clone();
    }
    lock.save_with(&case.project.root, None).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    let err = lunar_core::plugin::vendor::discover(&case.project, &case.home, &lock, &[])
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("requires names vendor nope, which is not loaded"),
        "{err:#}"
    );
    // A vendor of another repository with features resolves it.
    let (mut case, _) = acme_case("discover-across", |acme| {
        let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &text.replace("requires = [\"lunar\"]\n", ""),
        );
    });
    write(
        &case.repo.join("vendor.toml"),
        &format!("{root}requires = [\"acme\"]\n"),
    );
    git(&case.repo, &["commit", "-q", "-am", "requires acme"]);
    case.project = Project::load(&case.project.root).unwrap();
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    lunar_core::plugin::vendor::discover(&case.project, &case.home, &lock, &[]).unwrap();
}

#[test]
fn another_repository_declares_no_optional_vendor_in_lunar_s_namespace() {
    let (case, _) = acme_case("acme-absent", |acme| {
        let text = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &text.replace(
                "requires = [\"lunar\"]",
                "requires = [\"lunar\", { id = \"lunar-zz\", namespace = \"oems/zz\", optional = true }]",
            ),
        );
    });
    let (found, text) = lock_error(&case);
    assert_eq!(found, Some("vendor.namespace_conflict"), "{text}");
    assert!(
        text.contains("optional vendor lunar-zz that repository acme declares has the namespace oems/zz, outside its root namespace acme/"),
        "{text}"
    );
}

#[test]
fn headers_stay_in_the_include_directory_of_their_repository() {
    let (case, _) = acme_case("acme-headers", |acme| {
        let file = acme.join("acme/drv/x/manifest.toml");
        let text = fs::read_to_string(&file).unwrap();
        write(
            &file,
            &format!("{text}[integrate.headers]\n\"include/linux/x.h\" = \"x.c\"\n"),
        );
        // A member whose ID derives its headers outside include/acme/.
        let member = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
        write(
            &acme.join("acme/oem/vendor.toml"),
            &member.replace("id = \"acme-oem\"", "id = \"oem-acme\""),
        );
        write(&acme.join("acme/oem/drv/y/include/y.h"), "#define Y 1\n");
    });
    c_feature(&case.repo, "sched/evil", "");
    let file = case.repo.join("sched/evil/manifest.toml");
    let text = fs::read_to_string(&file).unwrap();
    write(
        &file,
        &format!("{text}[integrate.headers]\n\"include/acme/evil.h\" = \"evil.c\"\n"),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "a header"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let ids = [
        "sched/evil".to_string(),
        "acme/drv/x".to_string(),
        "acme/oem/drv/y".to_string(),
    ];
    let problems = lunar_core::build::manifest::check_selected(&index, &ids, false).unwrap();
    let ns: Vec<&str> = problems
        .iter()
        .filter(|p| p.code == "E-VENDOR-NS")
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(ns.len(), 3, "{problems:?}");
    assert!(
        ns.iter().any(|m| m.contains(
            "repository acme installs header include/oem/acme/y.h outside include/acme/"
        )),
        "{ns:?}"
    );
    assert!(
        ns.iter().any(|m| m.contains("repository lunar installs header include/acme/evil.h into the include directory of repository acme")),
        "{ns:?}"
    );
    assert!(
        ns.iter().any(|m| m
            .contains("repository acme installs header include/linux/x.h outside include/acme/")),
        "{ns:?}"
    );
}

#[test]
fn unselected_header_targets_stay_out_of_another_repository_s_include_directory() {
    // The repository zeta has the namespace acme, so a lunar member whose
    // ID begins with acme- passes the prefix rule.
    let (mut case, _) = acme_case("acme-header-targets", |acme| {
        let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &root.replace("id = \"acme\"", "id = \"zeta\""),
        );
        let member = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
        write(
            &acme.join("acme/oem/vendor.toml"),
            &member.replace("requires = [\"acme\"]", "requires = [\"zeta\"]"),
        );
    });
    let root = case.project.root.clone();
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        text.replacen("id = \"acme\"", "id = \"zeta\"", 1),
    )
    .unwrap();
    case.project = Project::load(&root).unwrap();
    write(
        &case.repo.join("vendor.toml"),
        &format!(
            "{}members = [\"oems/ax\"]\n",
            VENDOR_TOML.replace("\"private\"", "\"public\"")
        ),
    );
    write(
        &case.repo.join("oems/ax/vendor.toml"),
        &MEMBER_TOML
            .replace("lunar-x", "acme-x")
            .replace("oems/x", "oems/ax")
            .replace("\"private\"", "\"public\"")
            .replace("\"android14-6.1\"", "\"*\""),
    );
    c_feature(
        &case.repo,
        "oems/ax/drv/a",
        "relations = { optional = [\"oems/ax/drv/z\"], after = [\"oems/ax/drv/w\"] }\n",
    );
    // Derived below include/acme/x/, the root of member acme-x.
    c_feature(&case.repo, "oems/ax/drv/z", "");
    write(
        &case.repo.join("oems/ax/drv/z/include/z.h"),
        "#define Z 1\n",
    );
    c_feature(&case.repo, "oems/ax/drv/w", "");
    let file = case.repo.join("oems/ax/drv/w/manifest.toml");
    let text = fs::read_to_string(&file).unwrap();
    write(
        &file,
        &format!("{text}[integrate.headers]\n\"include/acme/w.h\" = \"w.c\"\n"),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "header targets"]);
    vendor::lock(&case.project, &case.home).unwrap();
    case.project.profiles.insert(
        "probe".into(),
        lunar_core::config::Profile::parse(
            "name = \"probe\"\nsource = \"android16-6.12\"\nfeatures = [\"oems/ax/drv/a\"]\n",
        )
        .unwrap(),
    );
    let err = lunar_core::build::show::resolve(
        &case.project,
        &case.home,
        "probe",
        &VendorInput::locked(),
    )
    .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("repository lunar installs header include/acme/x/z.h into the include directory of repository zeta"),
        "{text}"
    );
    assert!(
        text.contains("repository lunar installs header include/acme/w.h into the include directory of repository zeta"),
        "{text}"
    );
}

#[test]
fn explain_derives_a_feature_with_rust_sources_of_another_repository_as_lunars() {
    let (case, _) = acme_case("acme-rust-facts", |acme| {
        write(&acme.join("acme/drv/x/x.rs"), "fn f() {}\n");
    });
    vendor::lock(&case.project, &case.home).unwrap();
    let request = lunar_core::build::explain::Request {
        subject: "acme/drv/x",
        kind: None,
        profile: None,
        input: &VendorInput::locked(),
    };
    // Without a Rust runtime its facts are the empty facts of any feature
    // outside a runtime's scope, as for a feature of lunar's: it derives.
    let explained =
        lunar_core::build::explain::explain(&case.project, &case.home, &request).unwrap();
    let json = serde_json::to_value(&explained).unwrap();
    assert_eq!(json["definition"]["repository"], "acme", "{json}");
    assert!(json["definition"]["derived"].is_object(), "{json}");
    // A feature of lunar is explained as before.
    let request = lunar_core::build::explain::Request {
        subject: "sched/y",
        ..request
    };
    c_feature(&case.repo, "sched/y", "");
    let tree = VendorInput::dir(case.repo.clone());
    let request = lunar_core::build::explain::Request {
        input: &tree,
        ..request
    };
    lunar_core::build::explain::explain(&case.project, &case.home, &request).unwrap();
}

/// A confirmer that answers yes and keeps what it was shown, counting the
/// questions.
#[derive(Default)]
struct Asked {
    shown: std::sync::Mutex<Vec<String>>,
}

impl Asked {
    fn count(&self) -> usize {
        self.shown.lock().unwrap().len()
    }

    /// The line of the table shown about plugin `name`.
    fn row(&self, name: &str) -> Option<String> {
        self.shown
            .lock()
            .unwrap()
            .iter()
            .flat_map(|table| table.lines())
            .find(|line| line.contains(&format!("{name} (")))
            .map(str::to_string)
    }
}

impl lunar_core::config::trust::Confirmer for Asked {
    fn ask(&self, shown: &str, _: &str) -> bool {
        self.shown.lock().unwrap().push(shown.to_string());
        true
    }
}

/// An acme case (acme requires lunar) whose lunar root vendor declares
/// the plugin `d` at `plugins/d` with a plan hook and the data directory
/// `data`; acme's root holds `lists/a.toml` and `data/a.toml`.
fn lunar_plugin_case(name: &str, data: &str) -> (Case, PathBuf) {
    let (case, acme) = acme_case(name, |acme| {
        write(&acme.join("lists/a.toml"), "from = \"acme\"\n");
    });
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML
            .replace("\"private\"", "\"public\"")
            .replace("license", "plugins = [\"plugins/d\"]\nlicense"),
    );
    write(
        &case.repo.join("plugins/d/plugin.toml"),
        &data_plugin("d", "1").replace("\"lists\"", &format!("\"{data}\"")),
    );
    write(&case.repo.join("plugins/d/run.sh"), "#!/bin/sh\n");
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "plugin d"]);
    (case, acme)
}

#[test]
fn a_plugin_of_lunar_records_the_vendors_of_another_repository_that_require_it() {
    let (case, _) = lunar_plugin_case("lunar-scope-acme", "lists");
    // Without a terminal the wider scope is refused, and nothing is written.
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("plugin d: the plugin would now act on acme of another repository"),
        "{err:#}"
    );
    let report = lunar_core::infra::error::error_report(&err);
    assert!(
        report
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("in a terminal")),
        "{report:?}"
    );
    assert!(!case.project.root.join("lunar.lock").exists());
    // A terminal is asked once; a yes writes the scope.
    let asked = Asked::default();
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&asked)).unwrap();
    assert_eq!(asked.count(), 1);
    let row = asked.row("d").unwrap_or_default();
    assert!(row.ends_with("now acts on acme"), "{row}");
    let lock = Lock::load(&case.project.root).unwrap();
    assert_eq!(lock.plugin("d").unwrap().scope, ["acme"]);
    // Locked again as it is: nothing to ask.
    let again = Asked::default();
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&again)).unwrap();
    assert_eq!(again.count(), 0);
    assert_eq!(Lock::load(&case.project.root).unwrap(), lock);
    // The plugin runs and reads the data at the root of acme's root
    // vendor, from acme's repository.
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let d = hooks.plugins.iter().find(|h| h.plugin.name == "d").unwrap();
    assert_eq!(d.problem, None);
    let scope = lunar_core::plugin::hook::Scope::of(&index, &d.plugin);
    let data: Vec<(String, String)> =
        lunar_core::plugin::hook::read_data(&index, &d.plugin, &scope)
            .unwrap()
            .into_iter()
            .map(|d| (d.vendor, d.value["from"].as_str().unwrap().to_string()))
            .collect();
    assert_eq!(data, [("acme".to_string(), "acme".to_string())]);
}

#[test]
fn a_repository_with_a_new_url_is_approved_again() {
    let (mut case, acme) = lunar_plugin_case("lunar-scope-url", "lists");
    lock_confirmed(&case);
    // acme is now fetched from another URL, at the same commit.
    git(
        &case.base,
        &[
            "clone",
            "-q",
            acme.to_str().unwrap(),
            case.base.join("zeta-repo").to_str().unwrap(),
        ],
    );
    let root = case.project.root.clone();
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        text.replace(ACME_URL, "git@github.com:example/zeta.git")
            .replace("../acme-repo", "../zeta-repo"),
    )
    .unwrap();
    trust_features(&case, "github.com/example/zeta");
    case.project = Project::load(&root).unwrap();
    let asked = Asked::default();
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&asked)).unwrap();
    let row = asked.row("d").unwrap_or_default();
    assert!(row.ends_with("now acts on acme"), "{row}");
}

#[test]
fn two_repositories_with_features_record_and_audit_their_scopes() {
    // No vendor without features: lunar's plugin acts on acme, which
    // requires lunar.
    let (case, acme) = lunar_plugin_case("lunar-scope-audit", "lists");
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    assert_eq!(lock.plugin("d").unwrap().scope, ["acme"]);
    let audit = |case: &Case| {
        let lock = Lock::load(&case.project.root).unwrap();
        lunar_core::build::vendor_graph::audit(&case.project, &case.home, &lock).unwrap()
    };
    assert_eq!(audit(&case), []);
    record_scope(&case, "d", &[]);
    let found = audit(&case);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].computed, ["acme"]);
    assert!(found[0].declared);
    // A row whose plugin the locked commit of its entry does not declare.
    record_scope(&case, "d", &["acme"]);
    let mut lock = Lock::load(&case.project.root).unwrap();
    let commit = git(&acme, &["rev-parse", "HEAD"]);
    let mut stale = lock.plugin("d").unwrap().clone();
    stale.name = "gone".to_string();
    stale.from = "vendor:acme".to_string();
    stale.path = "plugins/gone".to_string();
    stale.commit = commit;
    stale.scope = Vec::new();
    lock.plugins.push(stale);
    lock.save_with(&case.project.root, Some(&Yes)).unwrap();
    let found = audit(&case);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].plugin, "gone");
    assert!(!found[0].declared);
}

#[test]
fn a_key_of_another_repository_selects_a_feature_of_lunar_as_its_row_records() {
    let (case, _) = acme_case("acme-key-lunar", |acme| {
        let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &root.replace("members", "plugins = [\"plugins/k\"]\nmembers"),
        );
        write(
            &acme.join("plugins/k/plugin.toml"),
            &KEY_PLUGIN
                .replace("name = \"extra\"", "name = \"k\"")
                .replace("since", "selects = [\"drv/l\"]\nsince"),
        );
    });
    c_feature(&case.repo, "drv/l", "");
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"private\"", "\"public\""),
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "drv/l"]);
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    assert_eq!(lock.plugin("k").unwrap().scope, ["lunar"]);
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    assert!(registry.get("fx.on").is_some());
    record_scope(&case, "k", &[]);
    let index = vendor::index(&case.project, &case.home, &VendorInput::locked()).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&case.project, &index).unwrap();
    assert!(registry.get("fx.on").is_none());
    assert!(
        registry
            .unlocked_note("fx.on")
            .is_some_and(|note| note.contains(
                "plugin k would act on vendor lunar, which lunar.lock does not record for it"
            )),
        "{:?}",
        registry.unlocked_note("fx.on")
    );
}

#[test]
fn a_plugin_read_in_place_takes_no_row_of_another_repository() {
    let (case, acme) = acme_plugin_case("acme-tree-row");
    lock_confirmed(&case);
    // acme's row of y records acme, which a plugin y of lunar would act
    // on (acme requires lunar).
    record_scope(&case, "y", &["acme"]);
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"private\"", "\"public\"").replace(
            "license",
            "plugins = [\"plugins/l\", \"plugins/y\", \"plugins/z\"]\nlicense",
        ),
    );
    write(
        &case.repo.join("plugins/y/plugin.toml"),
        &LUNAR_X.replace("name = \"x\"", "name = \"y\""),
    );
    write(&case.repo.join("plugins/y/run.sh"), "#!/bin/sh\n");
    // z requires y, which does not run: the requirement is not met.
    write(
        &case.repo.join("plugins/z/plugin.toml"),
        &format!(
            "{}\n[[requires]]\nplugin = \"y\"\n",
            LUNAR_X.replace("name = \"x\"", "name = \"z\"")
        ),
    );
    write(&case.repo.join("plugins/z/run.sh"), "#!/bin/sh\n");
    // acme's working tree no longer declares y.
    let member = fs::read_to_string(acme.join("acme/oem/vendor.toml")).unwrap();
    write(
        &acme.join("acme/oem/vendor.toml"),
        &member.replace("plugins = [\"acme/oem/tools/y\"]\n", ""),
    );
    let input = VendorInput::dir(case.repo.clone()).with_tree("acme", &acme);
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let y = hooks.plugins.iter().find(|h| h.plugin.name == "y").unwrap();
    assert!(
        matches!(&y.plugin.origin, lunar_core::plugin::Origin::Vendor { id, .. } if id == "lunar")
    );
    let problem = y.problem.as_deref().unwrap_or_default();
    assert!(
        problem
            .contains("plugin y would act on vendor acme, which lunar.lock does not record for it"),
        "{problem}"
    );
    let requires = hooks.requires_of("z");
    assert_eq!(requires.len(), 1, "{requires:?}");
    assert_eq!(requires[0].plugin.as_deref(), Some("y"));
    assert_eq!(requires[0].met, Some(false), "{requires:?}");
}

/// A case whose lunar member `oemx` (at `oems/x`; a Kconfig prefix that
/// nests with no other) requires the vendor without features `extras`,
/// whose plugin has a plan hook, beside the repository with features
/// acme; locked and confirmed, so that the row of `extra` records `oemx`.
fn moving_member_case(name: &str) -> (Case, PathBuf) {
    let (mut case, _) = graph_case(name, "oems/x", NEEDS_EXTRAS, "", HOOK_ONLY_PLUGIN);
    let member = fs::read_to_string(case.repo.join("oems/x/vendor.toml")).unwrap();
    write(
        &case.repo.join("oems/x/vendor.toml"),
        &member.replace("id = \"lunar-x\"", "id = \"oemx\""),
    );
    git(&case.repo, &["commit", "-q", "-am", "oemx"]);
    add_vendor_entry(
        &mut case,
        &format!("{{ id = \"acme\", local = \"../acme-repo\", url = \"{ACME_URL}\" }}"),
    );
    trust_features(&case, "github.com/example/acme");
    let acme = case.base.join("acme-repo");
    acme_files(&acme);
    git(&acme, &["init", "-q"]);
    git(&acme, &["add", "-A"]);
    git(&acme, &["commit", "-q", "-m", "acme"]);
    lock_confirmed(&case);
    let lock = Lock::load(&case.project.root).unwrap();
    assert_eq!(lock.plugin("extra").unwrap().scope, ["oemx"]);
    (case, acme)
}

/// Moves the member `oemx` of `case` from lunar's repository to acme's
/// (`acme`), in both working trees; both repositories stay listed.
fn move_member(case: &Case, acme: &Path) {
    write(
        &case.repo.join("vendor.toml"),
        &VENDOR_TOML.replace("\"private\"", "\"public\""),
    );
    fs::remove_dir_all(case.repo.join("oems")).unwrap();
    let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
    write(
        &acme.join("vendor.toml"),
        &root.replace("[\"acme/oem\"]", "[\"acme/oem\", \"acme/x\"]"),
    );
    write(
        &acme.join("acme/x/vendor.toml"),
        &MEMBER_TOML
            .replace("id = \"lunar-x\"", "id = \"oemx\"")
            .replace("oems/x", "acme/x")
            .replace("\"private\"", "\"public\"")
            .replace("requires = [\"lunar\"]\n", NEEDS_EXTRAS),
    );
}

#[test]
fn a_member_moved_to_another_repository_in_a_working_tree_is_not_acted_on() {
    let (case, acme) = moving_member_case("member-moved-tree");
    assert_eq!(hook_names(&case), [("extra".to_string(), None)]);
    move_member(&case, &acme);
    let input = VendorInput::dir(case.repo.clone()).with_tree("acme", &acme);
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    assert_eq!(index.repository_of_vendor("oemx"), "acme");
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let extra = hooks
        .plugins
        .iter()
        .find(|h| h.plugin.name == "extra")
        .unwrap();
    let problem = extra.problem.as_deref().unwrap_or_default();
    assert!(
        problem.contains("plugin extra would act on vendor oemx, which lunar.lock records for it in another repository"),
        "{problem}"
    );
}

#[test]
fn a_member_moved_to_another_repository_is_approved_again() {
    let (case, acme) = moving_member_case("member-moved-lock");
    move_member(&case, &acme);
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "oemx moves"]);
    git(&acme, &["add", "-A"]);
    git(&acme, &["commit", "-q", "-m", "oemx arrives"]);
    let err = vendor::lock(&case.project, &case.home).unwrap_err();
    assert_eq!(code_of(&err), Some("trust.unconfirmed"), "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("plugin extra: the plugin would now act on oemx of another repository"),
        "{err:#}"
    );
    let asked = Asked::default();
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&asked)).unwrap();
    assert_eq!(asked.count(), 1);
    let row = asked.row("extra").unwrap_or_default();
    assert!(row.ends_with("now acts on oemx"), "{row}");
}

#[test]
fn an_old_commit_that_cannot_be_read_approves_nothing() {
    let (case, _) = moving_member_case("member-old-unread");
    // lunar is locked at a commit that then leaves its clone.
    write(&case.repo.join("other.txt"), "changed\n");
    git(&case.repo, &["commit", "-q", "-am", "gone soon"]);
    lock_confirmed(&case);
    git(&case.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    git(&case.repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&case.repo, &["gc", "-q", "--prune=now"]);
    let asked = Asked::default();
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&asked)).unwrap();
    let row = asked.row("extra").unwrap_or_default();
    assert!(row.ends_with("now acts on oemx"), "{row}");
}

#[test]
fn an_entry_whose_old_kind_cannot_be_read_approves_nothing() {
    // lunar's plugin d acts on acme; acme's locked commit then leaves its
    // clone, so neither its kind nor its vendors can be read there.
    let (case, acme) = lunar_plugin_case("acme-old-unread", "lists");
    write(&acme.join("acme/drv/x/x.c"), "int y;\n");
    git(&acme, &["commit", "-q", "-am", "gone soon"]);
    lock_confirmed(&case);
    git(&acme, &["reset", "-q", "--hard", "HEAD~1"]);
    git(&acme, &["reflog", "expire", "--expire=now", "--all"]);
    git(&acme, &["gc", "-q", "--prune=now"]);
    let asked = Asked::default();
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&asked)).unwrap();
    let row = asked.row("d").unwrap_or_default();
    assert!(row.ends_with("now acts on acme"), "{row}");
}

#[cfg(unix)]
#[test]
fn links_in_a_working_tree_of_another_repository_are_never_followed() {
    let (case, acme) = acme_plugin_case("acme-tree-links");
    lock_confirmed(&case);
    let input = VendorInput::locked().with_tree("acme", &acme);
    let index_error = |case: &Case| {
        format!(
            "{:#}",
            vendor::index(&case.project, &case.home, &input).unwrap_err()
        )
    };
    let link = |file: &str| {
        let moved = case.base.join(file.replace('/', "-"));
        fs::rename(acme.join(file), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, acme.join(file)).unwrap();
        moved
    };
    let unlink = |file: &str, moved: &Path| {
        fs::remove_file(acme.join(file)).unwrap();
        fs::rename(moved, acme.join(file)).unwrap();
    };
    for file in ["vendor.toml", "acme/oem/vendor.toml"] {
        let moved = link(file);
        let err = index_error(&case);
        assert!(
            err.contains(file) && err.contains("never through a link"),
            "{file}: {err}"
        );
        unlink(file, &moved);
    }
    // A plugin.toml: left out of the index's snapshot, refused in place.
    let moved = link("plugins/x/plugin.toml");
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    assert!(
        index
            .plugins
            .iter()
            .any(|p| p.name == "x" && p.bytes.is_none()),
        "{:?}",
        index.plugins
    );
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let err = format!("{:#}", hooks.unusable().unwrap());
    assert!(
        err.contains("plugins/x/plugin.toml") && err.contains("never through a link"),
        "{err}"
    );
    unlink("plugins/x/plugin.toml", &moved);
    // A data file: read through directories only.
    link("lists/a.toml");
    let index = vendor::index(&case.project, &case.home, &input).unwrap();
    let hooks =
        lunar_core::plugin::hook::HookPlugins::load(&case.project, &case.home, &index).unwrap();
    let x = hooks.plugins.iter().find(|h| h.plugin.name == "x").unwrap();
    let err = lunar_core::plugin::hook::read_data(&index, &x.plugin, &acme_scope()).unwrap_err();
    assert!(format!("{err:#}").contains("symbolic link"), "{err:#}");
}

#[test]
fn a_data_directory_in_another_repository_holds_none_of_its_features() {
    // lunar's plugin d sees acme's root vendor, whose root holds the
    // directory acme with acme's features.
    let (case, _) = lunar_plugin_case("lunar-data-acme", "acme");
    let err = vendor::lock_confirmed_by(&case.project, &case.home, Some(&Yes)).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "acme/ of repository acme is the data directory acme of plugin d (vendor lunar) at the root of vendor acme and holds the feature acme/drv/x"
        ),
        "{err:#}"
    );
}

/// The features of `index` in ID order.
fn feature_ids(index: &VendorIndex) -> Vec<&str> {
    index.features.keys().map(String::as_str).collect()
}

#[test]
fn a_command_of_one_repository_reads_the_repository_that_vendor_selects() {
    let (case, acme) = acme_case("acme-select", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = VendorInput::locked();
    let selected = vendor::select(&case.project, &case.home, &locked, "acme", None).unwrap();
    assert_eq!(
        selected.root.canonicalize().unwrap(),
        acme.canonicalize().unwrap()
    );
    assert!(!selected.given);
    // acme requires lunar: alone it does not index, selected it does,
    // with acme's features alone.
    assert!(VendorIndex::from_dir(&acme).is_err());
    let index = vendor::selected_index_checked(&case.project, &case.home, &selected).unwrap();
    assert_eq!(feature_ids(&index), ["acme/drv/x", "acme/oem/drv/y"]);
    assert_eq!(index.vendor_of("acme/oem/drv/y"), "acme-oem");
    let ids: Vec<String> = lunar_core::allow::vendors_of(&index)
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert_eq!(ids, ["acme", "acme-oem"]);
    let list = vendor::list_of(&selected.root, &index);
    let listed: Vec<&str> = list.features.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(listed, ["acme/drv/x", "acme/oem/drv/y"]);
    let rendered = vendor::render_indexed(
        &case.project,
        &case.home,
        &selected.root,
        index,
        "acme/old_x",
        false,
        &[],
    )
    .unwrap();
    assert!(
        rendered
            .iter()
            .any(|f| f.path == "lunar/acme/drv/x/Kconfig"),
        "{rendered:?}"
    );
    // lunar's repository stays the default.
    let lunar = vendor::select(&case.project, &case.home, &locked, "lunar", None).unwrap();
    assert_eq!(lunar.id(), "lunar");
    let index = vendor::selected_index_checked(&case.project, &case.home, &lunar).unwrap();
    assert!(index.features.contains_key("lunar_info"));
    assert!(!index.features.contains_key("acme/drv/x"));
    // A working tree is checked as the selected entry's.
    let given = vendor::select(&case.project, &case.home, &locked, "acme", Some(&acme)).unwrap();
    assert!(given.given);
    let err =
        vendor::select(&case.project, &case.home, &locked, "acme", Some(&case.repo)).unwrap_err();
    assert_eq!(code_of(&err), Some("vendor.manifest_invalid"), "{err:#}");
}

#[test]
fn vendor_selects_only_a_repository_with_features_of_lunar_toml() {
    let (case, acme) = acme_case("acme-select-unknown", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = VendorInput::locked();
    for id in ["qcom", "lunar-x"] {
        let err = vendor::select(&case.project, &case.home, &locked, id, None).unwrap_err();
        assert_eq!(code_of(&err), Some("vendor.unknown"), "{id}: {err:#}");
    }
    // Without its clone, acme's kind cannot be read: selecting it is
    // unknown, with or without a working tree, while lunar's repository
    // is read alone.
    let moved = acme.with_extension("moved");
    fs::rename(&acme, &moved).unwrap();
    for dir in [None, Some(moved.as_path())] {
        let err = vendor::select(&case.project, &case.home, &locked, "acme", dir).unwrap_err();
        assert_eq!(code_of(&err), Some("vendor.unknown"), "{err:#}");
    }
    let lunar = vendor::select(&case.project, &case.home, &locked, "lunar", None).unwrap();
    let index = vendor::selected_index_checked(&case.project, &case.home, &lunar).unwrap();
    assert!(index.features.contains_key("lunar_info"));
    fs::rename(&moved, &acme).unwrap();
}

#[test]
fn vendor_render_keeps_the_codes_of_the_index_beside_another_repository() {
    use lunar_core::infra::error::error_report;
    let (case, acme) = acme_case("acme-render-errors", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = VendorInput::locked();
    let selected = vendor::select(&case.project, &case.home, &locked, "acme", None).unwrap();
    let render = |name: &str| {
        vendor::render_selected(&case.project, &case.home, &selected, name, false, &[])
    };
    render("acme/old_x").unwrap();
    // A failure to render keeps its plain message.
    let err = render("acme/nope").unwrap_err();
    assert_eq!(error_report(&err).code, "runtime.failed", "{err:#}");
    // lunar's locked commit is not in its clone: the index's error keeps
    // its code, hint and next commands.
    fs::rename(&case.repo, case.base.join("lunar-old")).unwrap();
    git(&case.base, &["init", "-q", "vendor-repo"]);
    let err = render("acme/old_x").unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.commit_missing", "{err:#}");
    assert!(report.hint.is_some(), "{report:?}");
    assert!(!report.next.is_empty(), "{report:?}");
    drop(acme);
    // With lunar's repository alone, an index that cannot be built keeps
    // render's plain message, as it always had.
    let alone = crate::case("render-alone-errors");
    write(&alone.repo.join("vendor.toml"), "[broken\n");
    let lunar = vendor::select(&alone.project, &alone.home, &locked, "lunar", None).unwrap();
    let err = vendor::render_selected(
        &alone.project,
        &alone.home,
        &lunar,
        "lunar_info",
        false,
        &[],
    )
    .unwrap_err();
    assert_eq!(error_report(&err).code, "runtime.failed", "{err:#}");
}

#[test]
fn a_repository_that_requires_another_one_needs_it_to_index_alone() {
    let (case, acme) = acme_case("acme-select-needs", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let selected = vendor::select(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        "acme",
        None,
    )
    .unwrap();
    fs::rename(&case.repo, case.base.join("lunar-moved")).unwrap();
    let err = vendor::selected_index_checked(&case.project, &case.home, &selected).unwrap_err();
    assert!(
        format!("{err:#}").contains("repository acme requires vendors of other repositories with features, and repository lunar cannot be read at its locked commit"),
        "{err:#}"
    );
    drop(acme);
}

#[test]
fn a_repository_that_requires_no_other_one_is_still_checked_with_them() {
    let (case, acme) = acme_case("acme-select-independent", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    // acme's working tree requires nothing of lunar's, and gives its
    // feature an alias that is the ID of a feature of lunar's.
    let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
    write(
        &acme.join("vendor.toml"),
        &root.replace("requires = [\"lunar\"]\n", ""),
    );
    c_feature(&acme, "acme/drv/x", "aliases = [\"lunar_info\"]\n");
    let selected = vendor::select(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        "acme",
        None,
    )
    .unwrap();
    let err = vendor::selected_index_checked(&case.project, &case.home, &selected).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "alias lunar_info of repository acme is the ID of a feature of repository lunar"
        ),
        "{err:#}"
    );
    // lunar's repository is checked with acme's at its locked commit too:
    // a known repository with features that cannot be read stops it.
    let lunar = vendor::select(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        "lunar",
        None,
    )
    .unwrap();
    let trust = untrust_acme(&case);
    let err = vendor::selected_index_checked(&case.project, &case.home, &lunar).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "repository lunar is checked with the other repositories with features, and repository acme cannot be read at its locked commit"
        ),
        "{err:#}"
    );
    fs::write(case.project.root.join("trust.toml"), trust).unwrap();
    // An entry whose kind cannot be read does not stop it on its own:
    // lunar's repository is then the only one known.
    fs::rename(&acme, case.base.join("acme-moved")).unwrap();
    let index = vendor::selected_index_checked(&case.project, &case.home, &lunar).unwrap();
    assert!(index.features.contains_key("lunar_info"));
}

/// Takes `features = true` for acme's URL out of the trust.toml of
/// `case`, so acme stays a repository with features at its locked commit
/// that cannot be read; returns the trust.toml it had.
fn untrust_acme(case: &Case) -> String {
    let file = case.project.root.join("trust.toml");
    let text = fs::read_to_string(&file).unwrap();
    let without = text.replacen(
        "  {\n    features = true,\n    url = \"github.com/example/acme\",\n  },\n\n",
        "  {\n    url = \"github.com/example/acme\",\n  },\n\n",
        1,
    );
    assert_ne!(without, text);
    fs::write(&file, without).unwrap();
    text
}

#[test]
fn vendor_check_of_another_repository_composes_it_with_the_locked_others() {
    let (case, acme) = acme_case("acme-select-check", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = VendorInput::locked();
    let selected = vendor::select(&case.project, &case.home, &locked, "acme", None).unwrap();
    let (report, index) =
        vendor::check_selected(&case.project, &case.home, &locked, &selected, &[], None).unwrap();
    let ids: Vec<&str> = report
        .features
        .iter()
        .map(|f| f.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    assert_eq!(ids, ["acme/drv/x", "acme/oem/drv/y"]);
    assert!(index.unwrap().features.contains_key("lunar_info"));
    assert!(
        !report.problems().any(|p| p.code == "N-UNCHECKED"),
        "{:?}",
        report.problems().collect::<Vec<_>>()
    );
    // lunar's locked commit cannot be read: a note names it, and acme's
    // own checks run all the same.
    fs::rename(&case.repo, case.base.join("lunar-moved")).unwrap();
    let (report, _) =
        vendor::check_selected(&case.project, &case.home, &locked, &selected, &[], None).unwrap();
    let unchecked: Vec<String> = report
        .problems()
        .filter(|p| p.code == "N-UNCHECKED")
        .map(|p| p.message.clone())
        .collect();
    assert_eq!(unchecked.len(), 1, "{unchecked:?}");
    assert!(
        unchecked[0].starts_with(
            "repository lunar cannot be read at its locked commit, so the checks of acme across repositories with it are skipped"
        ),
        "{unchecked:?}"
    );
    let ids: Vec<&str> = report
        .features
        .iter()
        .map(|f| f.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    assert_eq!(ids, ["acme/drv/x", "acme/oem/drv/y"]);
    // The fixture's sources have no SPDX line; nothing else is wrong.
    assert!(
        !report.problems().any(|p| p.code == "E-VENDOR-DEP"
            || (p.level == lunar_core::build::problem::Level::Error && p.code != "W-SPDX")),
        "{:?}",
        report.problems().collect::<Vec<_>>()
    );
    drop(acme);
}

#[test]
fn named_features_of_vendor_check_resolve_in_the_selected_repository() {
    let (case, acme) = acme_case("acme-select-named", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = VendorInput::locked();
    let check = |id: &str, names: &[&str]| {
        let selected = vendor::select(&case.project, &case.home, &locked, id, None).unwrap();
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        vendor::check_selected(&case.project, &case.home, &locked, &selected, &names, None)
    };
    // An ID of lunar's and an alias of acme's, each named in the other
    // repository.
    for (id, name, owner) in [
        ("acme", "lunar_info", "lunar"),
        ("lunar", "acme/old_x", "acme"),
    ] {
        let err = check(id, &[name]).unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!(
                "feature {name} is a feature of repository {owner}, not of repository {id}"
            )),
            "{err:#}"
        );
        let report = lunar_core::infra::error::error_report(&err);
        assert!(
            report
                .hint
                .as_deref()
                .unwrap()
                .contains(&format!("--vendor {owner}")),
            "{report:?}"
        );
        assert_eq!(
            report.next,
            [format!("lunar vendor check --vendor {owner} {name}")]
        );
    }
    let (report, _) = check("acme", &["acme/old_x"]).unwrap();
    let ids: Vec<&str> = report.features.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, ["acme/drv/x"]);
    // A named check keeps the note that lunar's repository cannot be read.
    fs::rename(&case.repo, case.base.join("lunar-moved")).unwrap();
    let (report, _) = check("acme", &["acme/drv/x"]).unwrap();
    let unchecked: Vec<&str> = report
        .problems()
        .filter(|p| p.code == "N-UNCHECKED")
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(unchecked.len(), 1, "{unchecked:?}");
    assert!(
        unchecked[0].starts_with("repository lunar cannot be read at its locked commit"),
        "{unchecked:?}"
    );
    drop(acme);
}

#[test]
fn vendor_check_reads_no_vendor_toml_of_another_repository_through_a_link() {
    let (case, acme) = acme_case("acme-select-link", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let outside = case.base.join("outside.toml");
    write(&outside, "[broken\n");
    fs::remove_file(acme.join("vendor.toml")).unwrap();
    std::os::unix::fs::symlink(&outside, acme.join("vendor.toml")).unwrap();
    let locked = VendorInput::locked();
    let selected = vendor::select(&case.project, &case.home, &locked, "acme", None).unwrap();
    let err = vendor::check_selected(&case.project, &case.home, &locked, &selected, &[], None)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("never through a link"),
        "{err:#}"
    );
}

#[test]
fn vendor_bless_writes_into_the_tree_of_the_selected_repository() {
    let (case, acme) = acme_case("acme-select-bless", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let locked = VendorInput::locked();
    let selected = vendor::select(&case.project, &case.home, &locked, "acme", None).unwrap();
    let scan = |index: &VendorIndex, features: &std::collections::BTreeSet<String>| {
        lunar_core::kmi::scan::scan_tree(
            &case.project,
            &case.home,
            &selected.root,
            index,
            features.iter().map(String::as_str),
        )
    };
    let index = || vendor::selected_view(&case.project, &case.home, &locked, &selected);
    let blessed = lunar_core::build::bless::bless_with(
        &selected.root,
        selected.id(),
        &index,
        &[],
        &[],
        lunar_core::source::version::Date::today_utc(),
        &scan,
    )
    .unwrap();
    assert_eq!(blessed.features, ["acme/drv/x", "acme/oem/drv/y"]);
    assert_eq!(
        Path::new(&blessed.root).canonicalize().unwrap(),
        acme.canonicalize().unwrap()
    );
}

#[test]
fn a_rust_feature_of_another_repository_blesses_with_the_runtime_of_lunars() {
    let (case, acme) = acme_case("acme-bless-rust", |acme| {
        write(
            &acme.join("acme/drv/r/manifest.toml"),
            "name = \"R\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n",
        );
        write(
            &acme.join("acme/drv/r/README.md"),
            "# R\n\nA Rust feature.\n",
        );
        write(
            &acme.join("acme/drv/r/main.rs"),
            "#![deny(unsafe_code)]\nmod ffi;\n",
        );
        write(
            &acme.join("acme/drv/r/ffi/mod.rs"),
            "#![allow(unsafe_code)]\npub unsafe fn a() {} // ECHO_UNSAFE\n",
        );
    });
    // lunar's repository provides the Rust runtime, with the scan
    // fixture as its plugin.
    let text = fs::read_to_string(case.repo.join("vendor.toml")).unwrap();
    write(
        &case.repo.join("vendor.toml"),
        &format!("{text}plugins = [\"plugins/lunar-rust\"]\n"),
    );
    copy_dir(
        &workspace().join("crates/core/tests/fixtures/scan-plugins/lunar-rust-echo"),
        &case.repo.join("plugins/lunar-rust"),
    );
    write(
        &case.repo.join("plugins/lunar-rust/knobs.json"),
        "{\"unrecorded\": true}\n",
    );
    // lunar's runtime finds a macro style violation in acme's feature.
    write(
        &case
            .repo
            .join("plugins/lunar-rust/answers/acme__drv__r.json"),
        "{\"facts\": {\"macro_style\": {\"status\": \"complete\", \"value\": {\"violations\": [{\"path\": \"main.rs\", \"line\": 1, \"message\": \"m\"}]}}}}\n",
    );
    write(
        &case.repo.join("rust/lunar/manifest.toml"),
        "name = \"lunar\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n",
    );
    write(
        &case.repo.join("rust/lunar/README.md"),
        "# lunar\n\nThe runtime.\n",
    );
    write(&case.repo.join("rust/lunar/lib.rs"), "pub fn f() {}\n");
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "runtime"]);
    // lunar's plugin acts on acme, which requires lunar: confirmed.
    vendor::lock_confirmed_by(&case.project, &case.home, Some(&Yes)).unwrap();
    let locked = VendorInput::locked();
    let selected = vendor::select(&case.project, &case.home, &locked, "acme", None).unwrap();
    let scan = |index: &VendorIndex, features: &std::collections::BTreeSet<String>| {
        lunar_core::kmi::scan::scan_composed(
            &case.project,
            &case.home,
            &selected.root,
            selected.id(),
            index,
            features.iter().map(String::as_str),
        )
    };
    let index = || vendor::selected_view(&case.project, &case.home, &locked, &selected);
    let bless = |ids: &[String]| {
        lunar_core::build::bless::bless_with(
            &selected.root,
            selected.id(),
            &index,
            ids,
            &[],
            lunar_core::source::version::Date::today_utc(),
            &scan,
        )
    };
    // The unsafe count of acme's feature is complete: it is in the scope
    // of lunar's runtime, and its budget goes into acme's tree.
    let blessed = bless(&names(&["acme/drv/r"])).unwrap();
    assert_eq!(blessed.features, ["acme/drv/r"]);
    let budget = fs::read_to_string(acme.join("allow/unsafe.toml")).unwrap();
    assert!(budget.contains("scope = \"acme/drv/r\""), "{budget}");
    assert!(budget.contains("\"ffi/mod.rs\" = 1"), "{budget}");
    assert!(!case.repo.join("allow").exists());
    // The scan reads lunar's provider from lunar's locked commit, laid out
    // for as long as its answer is read.
    let view = index().unwrap().unwrap();
    let read: std::collections::BTreeSet<String> =
        ["acme/drv/r", "rust/lunar"].map(String::from).into();
    let scanned = scan(&view, &read).unwrap();
    assert!(scanned.unit_problem("rust/lunar").is_none());
    let provider = scanned.unsafe_scan("rust/lunar", None).unwrap();
    assert!(provider.complete, "{:?}", provider.problems);
    drop(scanned);
    // A feature of lunar's repository is blessed with its own --vendor.
    let err = bless(&names(&["rust/lunar"])).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "feature rust/lunar is a feature of repository lunar, not of repository acme"
        ),
        "{err:#}"
    );
    // `allow list` and the `allow` section judge acme's exemption with the
    // scan of lunar's locked runtime too: the violation it finds uses it.
    let expires = lunar_core::source::version::Date::today_utc().add_days(30);
    write(
        &acme.join("allow/rust.toml"),
        &format!(
            "allow = [\n  {{ check = \"macro-style\", scope = \"acme/drv/r\", reason = \"r\", expires = \"{expires}\" }},\n]\n"
        ),
    );
    let (collected, unread) = lunar_core::allow::read_all(
        &case.project,
        &case.home,
        &locked,
        lunar_core::source::version::Date::today_utc(),
    )
    .unwrap();
    assert_eq!(unread, None);
    assert!(
        collected
            .entries
            .iter()
            .any(|e| e.vendor.as_deref() == Some("acme") && e.check == "macro-style"),
        "{:?}",
        collected.entries
    );
    assert!(collected.problems.is_empty(), "{:?}", collected.problems);
}

#[test]
fn check_all_has_a_vendor_item_per_repository_and_composes_them() {
    use lunar_core::build::check_all::{self, Request, Section, Status};
    let (case, acme) = acme_case("acme-check-all", |_| {});
    vendor::lock(&case.project, &case.home).unwrap();
    let lock = Lock::load(&case.project.root).unwrap();
    let run = |input: &VendorInput| {
        check_all::run(
            &case.project,
            &case.home,
            &Request {
                lock: &lock,
                vendor: input,
                strict: false,
                offline: true,
                only: &[Section::Vendor],
                today: lunar_core::source::version::Date::today_utc(),
            },
        )
        .unwrap()
    };
    let all = run(&VendorInput::locked());
    let items: Vec<(&str, Option<&str>, &str)> = all
        .sections
        .iter()
        .map(|s| (s.name.as_str(), s.repository.as_deref(), s.input))
        .collect();
    assert_eq!(
        items,
        [
            ("vendor", Some("lunar"), "workdir"),
            ("vendor", Some("acme"), "workdir"),
            ("repositories", None, "workdir"),
        ]
    );
    let json = serde_json::to_value(&all).unwrap();
    assert_eq!(json["sections"][1]["repository"], "acme");
    assert!(json["sections"][2].get("repository").is_none(), "{json}");
    // acme's item checks acme's features alone.
    let subjects: std::collections::BTreeSet<&str> = all.sections[1]
        .problems
        .iter()
        .filter_map(|p| p.subject.as_deref())
        .collect();
    assert!(
        subjects.iter().all(|s| s.starts_with("acme/")),
        "{subjects:?}"
    );
    assert_eq!(
        all.sections[2].status,
        Status::Pass,
        "{:?}",
        all.sections[2]
    );
    // A working tree of acme is read in its item and in the composition.
    write(
        &acme.join("acme/drv/x/manifest.toml"),
        "name = \"x\"\n[broken\n",
    );
    let all = run(&VendorInput::locked().with_tree("acme", acme.clone()));
    assert_eq!(all.sections[1].input, "vendor-dir");
    assert_eq!(
        all.sections[1].status,
        Status::Fail,
        "{:?}",
        all.sections[1]
    );
    assert_eq!(all.sections[2].input, "vendor-dir");
}

/// `lunar check --all` of `case` with the sections `only`, its working
/// trees from `input`.
fn check_all_of(
    case: &Case,
    input: &VendorInput,
    only: &[lunar_core::build::check_all::Section],
) -> lunar_core::build::check_all::CheckAll {
    use lunar_core::build::check_all::{self, Request};
    let lock = Lock::load(&case.project.root).unwrap();
    check_all::run(
        &case.project,
        &case.home,
        &Request {
            lock: &lock,
            vendor: input,
            strict: false,
            offline: true,
            only,
            today: lunar_core::source::version::Date::today_utc(),
        },
    )
    .unwrap()
}

/// A C feature `id` of lunar's working tree in `case` whose option
/// depends on a kernel symbol, committed.
fn kernel_ref_feature(case: &Case, id: &str) {
    c_feature(&case.repo, id, "");
    write(
        &case.repo.join(id).join("config.toml"),
        "[enable]\ndepends = { all = [\"SYSFS\"] }\n",
    );
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "a kernel reference"]);
}

#[test]
fn check_all_of_lunar_beside_a_vendor_without_features_is_one_vendor_item() {
    use lunar_core::build::check_all::Section;
    let (case, _) = extras_case("extras-check-all", EXTRAS);
    kernel_ref_feature(&case, "drv/k");
    vendor::lock(&case.project, &case.home).unwrap();
    let all = check_all_of(&case, &VendorInput::locked(), &[Section::Vendor]);
    let items: Vec<(&str, Option<&str>)> = all
        .sections
        .iter()
        .map(|s| (s.name.as_str(), s.repository.as_deref()))
        .collect();
    assert_eq!(items, [("vendor", None)]);
    let json = serde_json::to_value(&all).unwrap();
    assert!(json["sections"][0].get("repository").is_none(), "{json}");
    // The notes of kernel symbols, which this check never reads, stay out
    // as with lunar's repository alone.
    assert!(
        !all.sections[0]
            .problems
            .iter()
            .any(|p| p.code == "N-UNCHECKED"),
        "{:?}",
        all.sections[0].problems
    );
    assert_eq!(all.sections[0].reason, None);
    // `vendor check` reads lunar's tree as one of lunar's repository
    // alone: a problem of no feature is reported once.
    write(&case.repo.join("subsystem.toml"), "");
    let selected = vendor::select(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        "lunar",
        None,
    )
    .unwrap();
    let (report, _) = vendor::check_selected(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        &selected,
        &[],
        None,
    )
    .unwrap();
    let root: Vec<&str> = report
        .problems()
        .filter(|p| p.message.contains("subsystem.toml at the repository root"))
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(root.len(), 1, "{root:?}");
    fs::remove_file(case.repo.join("subsystem.toml")).unwrap();
    // A tree that does not index has errors, and no reason of its own.
    write(
        &case.repo.join("vendor.toml"),
        &format!("{VENDOR_TOML}members = [\"oems/gone\"]\n"),
    );
    let all = check_all_of(&case, &VendorInput::locked(), &[Section::Vendor]);
    assert!(all.sections[0].errors > 0, "{:?}", all.sections[0]);
    assert_eq!(all.sections[0].reason, None);
}

#[test]
fn check_all_keeps_the_note_of_a_repository_that_cannot_be_read_beside_another() {
    use lunar_core::build::check_all::{Section, Status};
    let (case, acme) = acme_case("acme-check-all-notes", |_| {});
    kernel_ref_feature(&case, "drv/k");
    vendor::lock(&case.project, &case.home).unwrap();
    untrust_acme(&case);
    let all = check_all_of(&case, &VendorInput::locked(), &[Section::Vendor]);
    assert_eq!(all.sections[0].repository.as_deref(), Some("lunar"));
    let notes: Vec<&str> = all.sections[0]
        .problems
        .iter()
        .filter(|p| p.code == "N-UNCHECKED")
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("repository acme cannot be read at its locked commit"),
        "{notes:?}"
    );
    assert_eq!(all.sections[1].repository.as_deref(), Some("acme"));
    assert_eq!(all.sections[1].status, Status::Unavailable);
    drop(acme);
}

/// Leaves the clone of the vendor without features `extras` of `case`
/// without its locked commit, as a stale clone is: its kind cannot be
/// read at that commit.
fn stale_extras(case: &Case, extras: &Path) {
    fs::rename(extras, case.base.join("extras-old")).unwrap();
    git(&case.base, &["init", "-q", "extras"]);
}

/// What `case`'s check --all reports in the sections `only`: each item's
/// section, repository, status, reason and problems, without those of the
/// subject `left_out`.
fn sections_of(
    case: &Case,
    only: &[lunar_core::build::check_all::Section],
    left_out: &str,
) -> Vec<String> {
    check_all_of(case, &VendorInput::locked(), only)
        .sections
        .iter()
        .map(|s| {
            let problems: Vec<String> = s
                .problems
                .iter()
                .filter(|p| p.subject.as_deref() != Some(left_out))
                .map(|p| format!("{} {}", p.code, p.message))
                .collect();
            format!(
                "{:?} {:?} {:?} {:?} {problems:?}",
                s.name, s.repository, s.status, s.reason
            )
        })
        .collect()
}

/// [`sections_of`] of the check --all `all`, each item's notes that
/// contain `why` left out.
fn without_notes(all: &lunar_core::build::check_all::CheckAll, why: &str) -> Vec<String> {
    all.sections
        .iter()
        .map(|s| {
            let problems: Vec<String> = s
                .problems
                .iter()
                .filter(|p| !(p.code == "N-UNCHECKED" && p.message.contains(why)))
                .map(|p| format!("{} {}", p.code, p.message))
                .collect();
            format!(
                "{:?} {:?} {:?} {:?} {problems:?}",
                s.name, s.repository, s.status, s.reason
            )
        })
        .collect()
}

/// The number of notes that contain `why` in each item of `all`.
fn notes_in(all: &lunar_core::build::check_all::CheckAll, why: &str) -> Vec<usize> {
    all.sections
        .iter()
        .map(|s| {
            s.problems
                .iter()
                .filter(|p| p.code == "N-UNCHECKED" && p.message.contains(why))
                .count()
        })
        .collect()
}

#[test]
fn an_entry_whose_kind_cannot_be_read_leaves_lunar_s_repository_alone_as_it_was() {
    use lunar_core::build::check_all::Section;
    // With locked plugins, the vendor graph of `vendor check` needs the
    // vendor's commit, as it always did; without, every check is as it
    // was.
    let plain = EXTRAS.replace("plugins = [\"tools/extra\"]\n", "");
    for (name, toml, only) in [
        (
            "extras-unknown-plugins",
            EXTRAS,
            &[Section::Format, Section::Allow][..],
        ),
        (
            "extras-unknown-plain",
            plain.as_str(),
            &[Section::Vendor, Section::Format, Section::Allow][..],
        ),
    ] {
        let (case, extras) = extras_case(name, toml);
        vendor::lock(&case.project, &case.home).unwrap();
        let before = sections_of(&case, only, "");
        stale_extras(&case, &extras);
        // check --all reports what it did before: no item and no note of
        // extras.
        assert_eq!(sections_of(&case, only, ""), before, "{name}");
        let locked = VendorInput::locked();
        let lunar = vendor::select(&case.project, &case.home, &locked, "lunar", None).unwrap();
        let index = vendor::selected_index_checked(&case.project, &case.home, &lunar).unwrap();
        assert!(index.features.contains_key("lunar_info"), "{name}");
        let (collected, unread) = lunar_core::allow::read_all(
            &case.project,
            &case.home,
            &locked,
            lunar_core::source::version::Date::today_utc(),
        )
        .unwrap();
        assert_eq!(unread, None, "{name}");
        assert!(
            collected.problems.is_empty(),
            "{name}: {:?}",
            collected.problems
        );
        if toml == EXTRAS {
            continue;
        }
        let (report, _) =
            vendor::check_selected(&case.project, &case.home, &locked, &lunar, &[], None).unwrap();
        assert!(
            !report.problems().any(|p| p.code == "N-UNCHECKED"),
            "{name}: {:?}",
            report.problems().collect::<Vec<_>>()
        );
    }
}

#[test]
fn an_entry_whose_kind_cannot_be_read_is_a_note_beside_another_repository() {
    use lunar_core::build::check_all::{Section, Status};
    let (case, acme) = acme_case("acme-extras-unknown", |_| {});
    let (case, extras) = with_extras(case, EXTRAS);
    vendor::lock(&case.project, &case.home).unwrap();
    for root in [&case.project.root, &case.repo] {
        write(&root.join("scripts/fmt.sh"), "#!/bin/sh\nexit 0\n");
    }
    let format_before = sections_of(&case, &[Section::Format], "vendor extras");
    assert!(
        format_before[0].starts_with("Format None Pass None"),
        "{format_before:?}"
    );
    let why = "the kind of vendor extras at its locked commit cannot be read";
    let sections = [Section::Vendor, Section::Allow];
    let before = check_all_of(&case, &VendorInput::locked(), &sections);
    assert_eq!(notes_in(&before, why), [0, 0, 0, 0]);
    stale_extras(&case, &extras);
    // Each known repository is an item that names extras in a note; extras
    // is no item, and the composition goes on with the known ones.
    let all = check_all_of(&case, &VendorInput::locked(), &[Section::Vendor]);
    let items: Vec<(Section, Option<&str>)> = all
        .sections
        .iter()
        .map(|s| (s.name, s.repository.as_deref()))
        .collect();
    assert_eq!(
        items,
        [
            (Section::Vendor, Some("lunar")),
            (Section::Vendor, Some("acme")),
            (Section::Repositories, None),
        ]
    );
    for item in &all.sections {
        assert_ne!(item.status, Status::Unavailable, "{item:?}");
    }
    // Every item of the vendor and allow sections is as it was, with the
    // status it had, and one note more: the vendor graph, which needs
    // every repository and would find the locked plugin of extras without
    // its commit, is not checked.
    let after = check_all_of(&case, &VendorInput::locked(), &sections);
    assert_eq!(notes_in(&after, why), [1, 1, 1, 1]);
    assert_eq!(without_notes(&after, why), without_notes(&before, why));
    // The format section notes it and is otherwise as it was.
    let all = check_all_of(&case, &VendorInput::locked(), &[Section::Format]);
    let section = &all.sections[0];
    assert!(
        section.problems.iter().any(|p| p.code == "N-UNCHECKED"
            && p.subject.as_deref() == Some("vendor extras")
            && p.message.contains(why)),
        "{section:?}"
    );
    let without = sections_of(&case, &[Section::Format], "vendor extras");
    assert_eq!(without, format_before);
    // The allow section reads the known repositories and notes extras.
    let all = check_all_of(&case, &VendorInput::locked(), &[Section::Allow]);
    let section = &all.sections[0];
    assert_ne!(section.status, Status::Unavailable, "{section:?}");
    assert!(
        section.problems.iter().any(|p| p.code == "N-UNCHECKED"
            && p.vendor.as_deref() == Some("extras")
            && p.message.contains(why)),
        "{section:?}"
    );
    // The commands of one repository go on with the known repositories.
    let locked = VendorInput::locked();
    for id in ["lunar", "acme"] {
        let selected = vendor::select(&case.project, &case.home, &locked, id, None).unwrap();
        let index = vendor::selected_index_checked(&case.project, &case.home, &selected).unwrap();
        assert!(!index.features.is_empty(), "{id}");
        let (report, _) =
            vendor::check_selected(&case.project, &case.home, &locked, &selected, &[], None)
                .unwrap();
        assert!(
            report
                .problems()
                .any(|p| p.code == "N-UNCHECKED" && p.message.contains(why)),
            "{id}: {:?}",
            report.problems().collect::<Vec<_>>()
        );
    }
    drop(acme);
}

/// The `repositories` item composes the known repositories without an
/// entry whose kind cannot be read: acme's hard `requires` of zeta, whose
/// stale clone hides its kind, is left unchecked, and the vendor graph,
/// which needs every repository, is not run.
#[test]
fn the_repositories_item_leaves_a_requires_of_an_unknown_repository_unchecked() {
    use lunar_core::build::check_all::{CheckAll, Section, SectionResult, Status};
    let (mut case, acme) = acme_case("acme-zeta-unknown", |acme| {
        let root = fs::read_to_string(acme.join("vendor.toml")).unwrap();
        write(
            &acme.join("vendor.toml"),
            &root.replace("requires = [\"lunar\"]", "requires = [\"lunar\", \"zeta\"]"),
        );
    });
    let zeta = case.base.join("zeta-repo");
    write(
        &zeta.join("vendor.toml"),
        "schema = 1\nid = \"zeta\"\nname = \"Zeta\"\nnamespace = \"zeta\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    );
    c_feature(&zeta, "zeta/drv/z", "");
    git(&zeta, &["init", "-q"]);
    git(&zeta, &["add", "-A"]);
    git(&zeta, &["commit", "-q", "-m", "zeta"]);
    add_vendor_entry(
        &mut case,
        "{ id = \"zeta\", local = \"../zeta-repo\", url = \"git@github.com:example/zeta.git\" }",
    );
    trust_features(&case, "github.com/example/zeta");
    vendor::lock(&case.project, &case.home).unwrap();
    let item = |all: &CheckAll| -> SectionResult {
        all.sections
            .iter()
            .find(|s| s.name == Section::Repositories)
            .cloned()
            .unwrap()
    };
    let before = item(&check_all_of(
        &case,
        &VendorInput::locked(),
        &[Section::Vendor],
    ));
    assert_eq!(before.status, Status::Pass, "{before:?}");
    assert!(before.problems.is_empty(), "{before:?}");
    fs::rename(&zeta, case.base.join("zeta-old")).unwrap();
    git(&case.base, &["init", "-q", "zeta-repo"]);
    let after = item(&check_all_of(
        &case,
        &VendorInput::locked(),
        &[Section::Vendor],
    ));
    assert_eq!(after.status, Status::Pass, "{after:?}");
    let codes: Vec<&str> = after.problems.iter().map(|p| p.code.as_str()).collect();
    assert_eq!(codes, ["N-UNCHECKED"], "{after:?}");
    assert!(
        after.problems[0]
            .message
            .starts_with("repository zeta is not composed with the others"),
        "{after:?}"
    );
    drop(acme);
}

#[test]
fn check_all_runs_no_formatter_of_another_repository() {
    use lunar_core::build::check_all::{self, Request, Section, Status};
    let marker = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("vendor-tests")
        .join("acme-format-ran");
    let _ = fs::remove_file(&marker);
    let script = format!("#!/bin/sh\ntouch {}\n", marker.display());
    let (case, acme) = acme_case("acme-format", |acme| {
        write(&acme.join("scripts/fmt.sh"), &script);
    });
    vendor::lock(&case.project, &case.home).unwrap();
    for root in [&case.project.root, &case.repo] {
        write(&root.join("scripts/fmt.sh"), "#!/bin/sh\nexit 0\n");
    }
    let format = |case: &Case, strict: bool| {
        let lock = Lock::load(&case.project.root).unwrap();
        let all = check_all::run(
            &case.project,
            &case.home,
            &Request {
                lock: &lock,
                vendor: &VendorInput::locked(),
                strict,
                offline: true,
                only: &[Section::Format],
                today: lunar_core::source::version::Date::today_utc(),
            },
        )
        .unwrap();
        all.sections.into_iter().next().unwrap()
    };
    let notes = |section: &lunar_core::build::check_all::SectionResult| -> Vec<String> {
        section
            .problems
            .iter()
            .filter(|p| p.code == "N-UNCHECKED")
            .map(|p| format!("{}: {}", p.subject.as_deref().unwrap_or(""), p.message))
            .collect()
    };
    let expected = [
        "vendor acme: the formatter of repository acme is not run: lunar does not run the scripts of another repository".to_string(),
    ];
    let section = format(&case, true);
    assert_eq!(section.status, Status::Pass, "{section:?}");
    assert_eq!(section.reason, None);
    assert_eq!(notes(&section), expected);
    assert!(!marker.exists(), "acme's scripts/fmt.sh ran");
    // A repository that cannot be read leaves the section incomplete,
    // which a strict run does not pass.
    let trust = untrust_acme(&case);
    let section = format(&case, false);
    assert_eq!(section.status, Status::Unavailable, "{section:?}");
    assert!(
        section.reason.as_deref().unwrap().contains("vendor acme: "),
        "{section:?}"
    );
    assert_eq!(notes(&section), expected);
    assert_eq!(format(&case, true).status, Status::Fail);
    fs::write(case.project.root.join("trust.toml"), trust).unwrap();
    // An entry whose kind cannot be read does not on its own: with
    // lunar's repository the only one known, the section is as it is with
    // lunar's repository alone.
    fs::rename(&acme, case.base.join("acme-gone")).unwrap();
    let section = format(&case, true);
    assert_eq!(section.status, Status::Pass, "{section:?}");
    assert_eq!(section.reason, None);
    assert!(notes(&section).is_empty(), "{section:?}");
    fs::rename(case.base.join("acme-gone"), &acme).unwrap();
    // So does a project whose repositories cannot be listed.
    let lock = Lock::load(&case.project.root).unwrap();
    write(&case.project.root.join("lunar.lock"), "not a lock [\n");
    let all = check_all::run(
        &case.project,
        &case.home,
        &Request {
            lock: &lock,
            vendor: &VendorInput::locked(),
            strict: false,
            offline: true,
            only: &[Section::Format],
            today: lunar_core::source::version::Date::today_utc(),
        },
    )
    .unwrap();
    assert_eq!(all.sections[0].status, Status::Unavailable);
    assert!(
        all.sections[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("the repositories with features cannot be listed"),
        "{:?}",
        all.sections[0]
    );
    assert!(!marker.exists(), "acme's scripts/fmt.sh ran");
}

#[test]
fn allow_entries_of_every_repository_are_read() {
    let pin = |scope: &str| {
        format!(
            "[[pin]]\ncheck = \"crc-pin\"\nscope = \"{scope}\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = {{ x = \"0x00000001\" }}\n"
        )
    };
    let (case, _) = acme_case("acme-allow-all", |acme| {
        write(&acme.join("allow/kmi.toml"), &pin("acme/drv/x"));
    });
    write(&case.repo.join("allow/kmi.toml"), &pin("lunar_info"));
    git(&case.repo, &["add", "-A"]);
    git(&case.repo, &["commit", "-q", "-m", "allow"]);
    vendor::lock(&case.project, &case.home).unwrap();
    let (collected, unread) = lunar_core::allow::read_all(
        &case.project,
        &case.home,
        &VendorInput::locked(),
        lunar_core::source::version::Date::today_utc(),
    )
    .unwrap();
    assert_eq!(unread, None);
    let scopes: Vec<(Option<&str>, &str)> = collected
        .entries
        .iter()
        .map(|e| (e.vendor.as_deref(), e.scope.as_str()))
        .collect();
    assert!(
        scopes.contains(&(Some("lunar"), "lunar_info")),
        "{scopes:?}"
    );
    assert!(scopes.contains(&(Some("acme"), "acme/drv/x")), "{scopes:?}");
}
