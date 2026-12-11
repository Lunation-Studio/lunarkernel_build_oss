use crate as core_api;

#[path = "../../../../tests/fixtures/dev.rs"]
mod fixture;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::infra::error::error_report;
use crate::infra::remote::FixtureFetcher;

use super::*;
use fixture::{
    ALPHA_END, ALPHA_START, BETA, BRANCH as KMI, Fixture, PROFILE, git, git_bytes, git_command,
    write,
};

fn start(fixture: &Fixture, profile: &str, names: &[&str]) -> StartReport {
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let report = Dev::new(&project, &home)
        .start(
            profile,
            &names
                .iter()
                .map(|name| (*name).to_string())
                .collect::<Vec<_>>(),
            None,
            &FixtureFetcher::new(),
        )
        .unwrap_or_else(|err| panic!("{err:#}"));
    git(&report.tree, &["config", "user.name", "Local Committer"]);
    git(
        &report.tree,
        &["config", "user.email", "local@example.invalid"],
    );
    git(&report.tree, &["config", "commit.gpgSign", "false"]);
    git(&report.tree, &["config", "core.hooksPath", "/dev/null"]);
    report
}

fn status(fixture: &Fixture, cwd: &Path) -> StatusReport {
    Dev::new(
        &Project::load(&fixture.project).unwrap(),
        &Home::new(&fixture.home),
    )
    .status(None, cwd)
    .unwrap_or_else(|err| panic!("{err:#}"))
}

fn export(fixture: &Fixture, renumber: bool, dry_run: bool) -> Result<ExportReport> {
    Dev::new(
        &Project::load(&fixture.project).unwrap(),
        &Home::new(&fixture.home),
    )
    .export(None, &fixture.project, renumber, dry_run)
}

fn remove(fixture: &Fixture, profile: Option<&str>, force: bool) -> Result<RemoveReport> {
    Dev::new(
        &Project::load(&fixture.project).unwrap(),
        &Home::new(&fixture.home),
    )
    .remove(profile, &fixture.project, force)
}

fn clean(report: &StatusReport) {
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert!(!report.dirty);
}

fn code<T: std::fmt::Debug>(result: Result<T>, expected: &str, exit: u8) -> anyhow::Error {
    let error = result.unwrap_err();
    let report = error_report(&error);
    assert_eq!(
        (report.code, report.exit_code),
        (expected, exit),
        "{error:#}"
    );
    assert!(
        report.hint.is_some() && !report.next.is_empty(),
        "{report:?}"
    );
    error
}

fn problems(fixture: &Fixture, expected: &str, text: &str) {
    let status = status(fixture, &fixture.project);
    assert!(
        status
            .problems
            .iter()
            .any(|problem| problem.code == expected && problem.message.contains(text)),
        "{:?}",
        status.problems
    );
}

fn new_change(tree: &Path, file: &str, message: &str) {
    write(tree, file, format!("test change in {file}\n"));
    git(tree, &["add", "--", file]);
    git(tree, &["commit", "-qm", message]);
}

fn rebase(tree: &Path, todo: &[&str]) {
    let file = tree.join(".git/test-rebase-todo");
    fs::write(&file, todo.join("\n") + "\n").unwrap();
    git_bytes(
        git_command(tree)
            .args(["rebase", "-i", "lunar-base"])
            .env("GIT_SEQUENCE_EDITOR", format!("cp '{}'", file.display()))
            .env("GIT_EDITOR", "true"),
    );
}

fn picks(report: &StatusReport) -> Vec<String> {
    report
        .commits
        .iter()
        .map(|commit| format!("pick {}", commit.commit))
        .collect()
}

fn rebase_picks(tree: &Path, picks: &[String]) {
    rebase(tree, &picks.iter().map(String::as_str).collect::<Vec<_>>());
}

#[test]
fn start_is_deterministic_and_an_independent_checkout() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    assert_eq!(
        (started.patches, started.commits, started.selected),
        (4, 4, None)
    );
    let first = status(&fixture, &started.tree);
    clean(&first);
    for (commit, path) in first
        .commits
        .iter()
        .zip([ALPHA_START, ALPHA_END, BETA, PROFILE])
    {
        assert_eq!(commit.path.as_deref(), Some(path));
        assert_eq!(commit.state, CommitState::Unchanged);
        let message = git(
            &started.tree,
            &["show", "-s", "--format=%B", &commit.commit],
        );
        assert!(
            message.contains(&format!(
                "Signed-off-by: Test Committer <committer@example.invalid>\nLunar-Patch: {path}"
            )),
            "{message}"
        );
    }
    let checksum = git(&started.tree, &["rev-parse", "HEAD"]);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    code(
        dev.start("demo", &[], None, &FixtureFetcher::new()),
        "dev.exists",
        4,
    );
    remove(&fixture, None, false).unwrap();
    start(&fixture, "demo", &[]);
    assert_eq!(git(&started.tree, &["rev-parse", "HEAD"]), checksum);
    fs::remove_dir_all(fixture.home.join("cache/git")).unwrap();
    assert!(!started.tree.join(".git/objects/info/alternates").exists());
    clean(&status(&fixture, &started.tree));
    assert_eq!(export(&fixture, false, false).unwrap().unchanged, 4);
}

#[test]
fn named_features_get_ordered_base_runs_and_aliases() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &["beta", "empty"]);
    assert_eq!(started.selected.unwrap(), ["beta", "empty"]);
    assert_eq!((started.patches, started.commits), (4, 3));
    let report = status(&fixture, &started.tree);
    clean(&report);
    let owners: Vec<_> = report
        .commits
        .iter()
        .map(|commit| commit.owner.as_str())
        .collect();
    assert_eq!(owners, ["base:run-1", "feature:beta", "base:run-2"]);
    let text = git(
        &started.tree,
        &["show", "-s", "--format=%B", &report.commits[0].commit],
    );
    assert!(
        text.contains(&format!("{ALPHA_START}\n{ALPHA_END}\n\nLunar-Base: run-1")),
        "{text}"
    );
    remove(&fixture, None, false).unwrap();
    let aliased = start(&fixture, "demo", &["old_alpha"]);
    assert_eq!(aliased.selected.unwrap(), ["alpha"]);
    let changed = status(&fixture, &aliased.tree);
    assert_eq!(changed.commits.last().unwrap().owner, "base:run-1");
    assert_eq!(
        changed.commits.last().unwrap().subject,
        "lunar dev: 2 patches of features not selected"
    );
}

#[test]
fn a_selected_feature_without_patches_splits_the_base_runs() {
    let fixture = Fixture::new();
    fixture.profile("split", &["alpha", "empty", "beta"], true);
    let started = start(&fixture, "split", &["empty"]);
    let report = status(&fixture, &started.tree);
    clean(&report);
    let owners: Vec<_> = report
        .commits
        .iter()
        .map(|commit| commit.owner.as_str())
        .collect();
    assert_eq!(owners, ["base:run-1", "base:run-2"]);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    write(&started.tree, "spare.txt", "new change\n");
    let new = dev
        .new_commit(None, &started.tree, "empty", Some("First patch"), true)
        .unwrap();
    assert!(!new.in_order);
    let mut todo = picks(&report);
    todo.insert(1, format!("pick {}", new.commit));
    rebase_picks(&started.tree, &todo);
    let exported = export(&fixture, false, false).unwrap();
    assert_eq!(
        exported.added,
        [format!("empty/patches/{KMI}/0001-First-patch.patch")]
    );
    clean(&status(&fixture, &started.tree));
}

#[test]
fn autosquash_changes_only_one_patch_even_when_offsets_move() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    let report = status(&fixture, &started.tree);
    let before = [ALPHA_END, BETA].map(|patch| fs::read(fixture.vendor.join(patch)).unwrap());
    let profile_before = fs::read(fixture.project.join(PROFILE)).unwrap();
    let content = fs::read_to_string(started.tree.join("alpha.txt")).unwrap();
    write(
        &started.tree,
        "alpha.txt",
        content.replace("alpha start\n", "alpha start\nanother line\n"),
    );
    git(&started.tree, &["add", "alpha.txt"]);
    git(
        &started.tree,
        &[
            "commit",
            "-q",
            &format!("--fixup={}", report.commits[0].commit),
        ],
    );
    git_bytes(
        git_command(&started.tree)
            .args(["rebase", "-i", "--autosquash", "lunar-base"])
            .env("GIT_SEQUENCE_EDITOR", "true")
            .env("GIT_EDITOR", "true"),
    );
    let report = status(&fixture, &started.tree);
    clean(&report);
    assert_eq!(
        report
            .commits
            .iter()
            .map(|commit| commit.state)
            .collect::<Vec<_>>(),
        [
            CommitState::Modified,
            CommitState::Unchanged,
            CommitState::Unchanged,
            CommitState::Unchanged
        ]
    );
    let first = fs::read(fixture.vendor.join(ALPHA_START)).unwrap();
    let planned = export(&fixture, false, true).unwrap();
    assert_eq!(planned.written, [ALPHA_START]);
    assert_eq!(fs::read(fixture.vendor.join(ALPHA_START)).unwrap(), first);
    let exported = export(&fixture, false, false).unwrap();
    assert_eq!(exported.written, [ALPHA_START]);
    assert_ne!(fs::read(fixture.vendor.join(ALPHA_START)).unwrap(), first);
    assert_eq!(
        [ALPHA_END, BETA].map(|patch| fs::read(fixture.vendor.join(patch)).unwrap()),
        before
    );
    assert_eq!(
        fs::read(fixture.project.join(PROFILE)).unwrap(),
        profile_before
    );
    assert!(export(&fixture, false, false).unwrap().written.is_empty());
    clean(&status(&fixture, &started.tree));
}

#[test]
fn message_only_changes_are_exported_and_profile_patches_can_be_edited() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    let head = git(&started.tree, &["rev-parse", "HEAD^{tree}"]);
    git(
        &started.tree,
        &[
            "commit",
            "--amend",
            "-qm",
            "Edited profile patch",
            "--trailer",
            &format!("Lunar-Patch: {PROFILE}"),
        ],
    );
    assert_eq!(git(&started.tree, &["rev-parse", "HEAD^{tree}"]), head);
    let report = status(&fixture, &started.tree);
    assert_eq!(report.commits.last().unwrap().state, CommitState::Modified);
    let result = export(&fixture, false, false).unwrap();
    assert_eq!(result.written, [PROFILE]);
    let bytes = fs::read_to_string(fixture.project.join(PROFILE)).unwrap();
    assert!(
        bytes.contains("Subject: [PATCH] Edited profile patch"),
        "{bytes}"
    );
    assert!(!bytes.contains("Lunar-Patch"));
}

#[test]
fn new_export_leaves_the_manifest_alone_and_removes_a_dropped_patch() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha", "beta"], false);
    let started = start(&fixture, "demo", &[]);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    // The patch list is the directory: a build applies what export writes
    // there, so export never edits the manifest.
    let manifest = fixture.vendor.join("beta/manifest.toml");
    let manifest_text = fs::read_to_string(&manifest).unwrap();
    write(&started.tree, "spare.txt", "new change\n");
    let new = dev
        .new_commit(
            None,
            &started.tree,
            "beta",
            Some("A new feature change"),
            true,
        )
        .unwrap();
    assert!(new.in_order);
    assert!(git(&started.tree, &["show", "-s", "--format=%B"]).ends_with("Lunar-Feature: beta"));
    let old_tree = git(&started.tree, &["rev-parse", "HEAD^{tree}"]);
    let planned = export(&fixture, false, true).unwrap();
    let name = &*format!("beta/patches/{KMI}/0002-A-new-feature-change.patch");
    assert_eq!(planned.added, [name]);
    assert!(!fixture.vendor.join(name).exists());
    let exported = export(&fixture, false, false).unwrap();
    assert_eq!(exported.added, [name]);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), manifest_text);
    assert_eq!(exported.commits_rewritten, 1);
    assert_eq!(git(&started.tree, &["rev-parse", "HEAD^{tree}"]), old_tree);
    assert!(
        git(&started.tree, &["show", "-s", "--format=%B"])
            .ends_with(&format!("Lunar-Patch: {name}"))
    );
    assert!(export(&fixture, false, false).unwrap().added.is_empty());
    let report = status(&fixture, &started.tree);
    let mut todo = picks(&report);
    todo.remove(2);
    rebase_picks(&started.tree, &todo);
    let exported = export(&fixture, false, false).unwrap();
    assert_eq!(exported.removed, [BETA]);
    assert!(!fixture.vendor.join(BETA).exists());
    let mut todo = picks(&status(&fixture, &started.tree));
    todo.pop();
    rebase_picks(&started.tree, &todo);
    assert_eq!(export(&fixture, false, false).unwrap().removed, [name]);
    assert_eq!(fs::read_to_string(manifest).unwrap(), manifest_text);
}

#[test]
fn renumber_allows_an_interleaved_new_patch_and_renames_in_order() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha"], false);
    let started = start(&fixture, "demo", &[]);
    new_change(
        &started.tree,
        "spare.txt",
        "Middle patch\n\nLunar-Feature: alpha",
    );
    let mut todo = picks(&status(&fixture, &started.tree));
    todo.swap(1, 2);
    rebase_picks(&started.tree, &todo);
    code(export(&fixture, false, false), "dev.order", 3);
    let result = export(&fixture, true, false).unwrap();
    assert_eq!(
        result.added,
        [format!("alpha/patches/{KMI}/0002-Middle-patch.patch")]
    );
    assert_eq!(
        result
            .renamed
            .iter()
            .map(|rename| (rename.from.as_str(), rename.to.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                ALPHA_START,
                &*format!("alpha/patches/{KMI}/0001-Alpha-start.patch")
            ),
            (
                ALPHA_END,
                &*format!("alpha/patches/{KMI}/0003-Alpha-end.patch")
            ),
        ]
    );
    assert_eq!(result.commits_rewritten, 3);
    assert!(!fixture.vendor.join(ALPHA_END).exists());
    let clean_status = status(&fixture, &started.tree);
    clean(&clean_status);
    assert_eq!(clean_status.commits.len(), 3);
}

#[test]
fn renumber_cannot_reorder_the_profiles_fixed_patch_list() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha"], true);
    let profile = fixture.project.join("profiles/demo.toml");
    let extra = "patches/0002-beta.patch";
    fs::write(
        &profile,
        fs::read_to_string(&profile).unwrap().replace(
            &format!("patches = [\"{PROFILE}\"]"),
            &format!("patches = [\"{PROFILE}\", \"{extra}\"]"),
        ),
    )
    .unwrap();
    let beta = fs::read(fixture.vendor.join(BETA)).unwrap();
    write(&fixture.project, extra, &beta);
    let started = start(&fixture, "demo", &[]);
    let mut todo = picks(&status(&fixture, &started.tree));
    todo.swap(2, 3);
    rebase_picks(&started.tree, &todo);
    code(export(&fixture, true, false), "dev.order", 3);
    assert_eq!(fs::read(fixture.project.join(extra)).unwrap(), beta);
    assert!(!started.tree.join(".git").join(PENDING).exists());
}

#[test]
fn malformed_ownership_and_generated_paths_are_problems() {
    for (trailer, expected, text) in [
        ("", "dev.unowned", "no Lunar-Patch"),
        (
            "\n\nLunar-Feature: alpha\nLunar-Base: run-1",
            "dev.commit_invalid",
            "more than one",
        ),
        ("\n\nLunar-Feature:", "dev.commit_invalid", "empty value"),
        (
            "\n\nLunar-Patch: missing.patch",
            "dev.commit_invalid",
            "unknown path",
        ),
        (
            "\n\nLunar-Feature: beta",
            "dev.commit_invalid",
            "not selected",
        ),
        ("\n\nLunar-Base: run-9", "dev.base_changed", "unknown base"),
    ] {
        let fixture = Fixture::new();
        let started = start(&fixture, "demo", &["alpha"]);
        new_change(
            &started.tree,
            "spare.txt",
            &format!("Unusual commit{trailer}"),
        );
        problems(&fixture, expected, text);
    }
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    new_change(
        &started.tree,
        "lunar/generated.txt",
        "Generated file\n\nLunar-Feature: empty",
    );
    problems(
        &fixture,
        "dev.commit_invalid",
        "generated files below lunar/",
    );
    new_change(
        &started.tree,
        "spare.txt",
        &format!("Duplicate\n\nLunar-Patch: {ALPHA_START}"),
    );
    problems(&fixture, "dev.commit_invalid", "claimed by more than one");
}

#[test]
fn start_refuses_failed_and_already_owned_patches_without_leaving_a_tree() {
    let fixture = Fixture::new();
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    let try_start = || dev.start("demo", &[], None, &FixtureFetcher::new());
    let patch = fs::read_to_string(fixture.vendor.join(ALPHA_START)).unwrap();
    write(
        &fixture.vendor,
        ALPHA_START,
        patch.replace(" line 01", " invalid context"),
    );
    let error = code(try_start(), "dev.patch_failed", 1);
    assert!(format!("{error:#}").contains(ALPHA_START));
    assert!(!fixture.project.join(".lunar/dev/demo").exists());
    write(
        &fixture.vendor,
        ALPHA_START,
        patch.replace("\n---\n", "\nLunar-Feature: alpha\n---\n"),
    );
    let error = code(try_start(), "dev.patch_failed", 1);
    assert!(format!("{error:#}").contains("already has"));
    assert!(!fixture.project.join(".lunar/dev/demo").exists());
    // The private directory that the tree was made in is gone too.
    let left = |dev: &Path| {
        fs::read_dir(dev)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".lock")
            .collect::<Vec<_>>()
    };
    let dev_dir = fixture.project.join(".lunar/dev");
    assert!(left(&dev_dir).is_empty(), "{:?}", left(&dev_dir));
    write(&fixture.vendor, ALPHA_START, &patch);
    let staging = fixture.project.join(".lunar/dev/staging");
    write(&staging, "tree.txt", "made\n");
    let target = fixture.project.join(".lunar/dev/demo");
    write(&target, "mine.txt", "kept\n");
    code(publish_tree(&staging, &target, "demo"), "dev.exists", 4);
    assert_eq!(
        fs::read_to_string(target.join("mine.txt")).unwrap(),
        "kept\n"
    );
    assert!(!target.join("tree.txt").exists());
}

#[test]
fn dirty_detached_and_vendor_changes_fail_validation() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    write(&started.tree, "spare.txt", "dirty\n");
    code(export(&fixture, false, false), "dev.dirty", 3);
    write(&started.tree, "spare.txt", "original\n");
    git(&started.tree, &["switch", "--detach", "HEAD"]);
    code(export(&fixture, false, false), "dev.history", 3);
    git(&started.tree, &["switch", "lunar-dev"]);
    let path = fixture.vendor.join(BETA);
    let before = fs::read(&path).unwrap();
    let mut edited = before.clone();
    edited.push(b'\n');
    fs::write(path, edited).unwrap();
    code(export(&fixture, false, false), "dev.vendor_changed", 3);
}

#[test]
fn remove_lists_untracked_stash_unmerged_ref_and_modified_commit() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    git(&started.tree, &["branch", "other"]);
    git(&started.tree, &["switch", "other"]);
    new_change(&started.tree, "spare.txt", "Other branch");
    git(&started.tree, &["update-ref", "refs/stash", "HEAD"]);
    git(&started.tree, &["switch", "lunar-dev"]);
    git(
        &started.tree,
        &[
            "commit",
            "--amend",
            "-qm",
            "New message",
            "--trailer",
            &format!("Lunar-Patch: {PROFILE}"),
        ],
    );
    write(&started.tree, "untracked.txt", "mine\n");
    let err = code(remove(&fixture, None, false), "dev.unexported", 3).to_string();
    for reason in [
        "untracked.txt",
        "has a stash",
        "branch other",
        "unexported commit",
    ] {
        assert!(err.contains(reason), "{err}");
    }
    assert!(started.tree.exists());
    assert_eq!(remove(&fixture, None, true).unwrap().removed, started.tree);
    assert!(!started.tree.exists());
}

#[test]
fn profile_resolution_uses_argument_cwd_only_tree_and_encoded_names() {
    let fixture = Fixture::new();
    fixture.profile("a", &["alpha"], false);
    fixture.profile("a/b", &["alpha"], false);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    code(dev.status(None, &fixture.project), "dev.not_started", 4);
    let short = start(&fixture, "a", &[]);
    assert_eq!(status(&fixture, &fixture.project).profile, "a");
    let nested = start(&fixture, "a/b", &[]);
    assert_eq!(short.tree.parent(), nested.tree.parent());
    assert!(nested.tree.ends_with("a+b"));
    let child = nested.tree.join("subfolder");
    fs::create_dir(&child).unwrap();
    assert_eq!(status(&fixture, &child).profile, "a/b");
    assert_eq!(dev.status(Some("a"), &child).unwrap().profile, "a");
    let err = code(dev.status(None, &fixture.project), "dev.ambiguous", 4);
    assert_eq!(
        error_report(&err).next,
        ["lunar dev status a", "lunar dev status a/b"]
    );
}

#[test]
fn changed_or_swapped_base_runs_and_crossed_owner_intervals_fail() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &["beta"]);
    let order = picks(&status(&fixture, &started.tree));
    let mut swapped = order.clone();
    swapped.swap(0, 2);
    rebase_picks(&started.tree, &swapped);
    problems(&fixture, "dev.order", "base commit");
    remove(&fixture, None, true).unwrap();
    let started = start(&fixture, "demo", &["alpha"]);
    let mut crossed = picks(&status(&fixture, &started.tree));
    crossed.swap(1, 2);
    rebase_picks(&started.tree, &crossed);
    problems(&fixture, "dev.order", "after profile");
    remove(&fixture, None, true).unwrap();
    let started = start(&fixture, "demo", &["alpha"]);
    write(&started.tree, "spare.txt", "extra in base\n");
    git(
        &started.tree,
        &[
            "commit",
            "-qam",
            "Edited base",
            "--amend",
            "--trailer",
            "Lunar-Base: run-1",
        ],
    );
    code(export(&fixture, false, false), "dev.base_changed", 3);
}

#[test]
fn protected_exports_are_the_first_commit_and_replay() {
    let fixture = Fixture::new();
    let path = fixture.project.join("lunar.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        config + "\n[policy]\nremove_protected_exports = true\n",
    )
    .unwrap();
    let started = start(&fixture, "demo", &[]);
    assert!(!started.tree.join("protected.txt").exists());
    let report = status(&fixture, &started.tree);
    clean(&report);
    assert_eq!(report.commits[0].owner, "base:protected-exports");
    assert_eq!(
        report.commits[0].subject,
        "lunar dev: delete protected exports"
    );
    assert_eq!(export(&fixture, false, false).unwrap().unchanged, 4);
}

#[test]
fn missing_date_and_crlf_patches_are_preserved_after_a_rebase() {
    let fixture = Fixture::new();
    let bytes = fs::read_to_string(fixture.vendor.join(BETA)).unwrap();
    let no_date = bytes
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("Date:"))
        .collect::<String>();
    let crlf = no_date.replace("\r\n", "\n").replace('\n', "\r\n");
    write(&fixture.vendor, BETA, &crlf);
    let started = start(&fixture, "demo", &[]);
    let first_head = git(&started.tree, &["rev-parse", "HEAD"]);
    remove(&fixture, None, false).unwrap();
    let started = start(&fixture, "demo", &[]);
    assert_eq!(git(&started.tree, &["rev-parse", "HEAD"]), first_head);
    let report = status(&fixture, &started.tree);
    let start = &report.commits[0].commit;
    new_change(
        &started.tree,
        "spare.txt",
        &format!("fixup! {}", report.commits[0].subject),
    );
    git_bytes(
        git_command(&started.tree)
            .args(["rebase", "-i", "--autosquash", "lunar-base"])
            .env("GIT_SEQUENCE_EDITOR", "true")
            .env("GIT_EDITOR", "true"),
    );
    let report = status(&fixture, &started.tree);
    clean(&report);
    assert_ne!(&report.commits[0].commit, start);
    assert_eq!(report.commits[2].state, CommitState::Unchanged);
    assert_eq!(
        export(&fixture, false, false).unwrap().written,
        [ALPHA_START]
    );
    assert_eq!(
        fs::read(fixture.vendor.join(BETA)).unwrap(),
        crlf.as_bytes()
    );
}

#[test]
fn recovery_finishes_all_new_discards_all_old_and_explains_the_rest() {
    for phase in [
        "new",
        "old",
        "mixed",
        "changed",
        "updated-ref",
        "moved-head",
        "other-branch",
    ] {
        let fixture = Fixture::new();
        let started = start(&fixture, "demo", &[]);
        let tree = &started.tree;
        let repo = Repo {
            dir: tree.clone(),
            tmp: Home::new(&fixture.home).tmp_dir().unwrap(),
        };
        let mut state = State::load(&repo, &fixture.project, "demo").unwrap();
        let old_head = git(tree, &["rev-parse", "HEAD"]);
        let parent = git(tree, &["rev-parse", "HEAD^"]);
        let tree_id = git(tree, &["rev-parse", "HEAD^{tree}"]);
        let new_head = git(
            tree,
            &[
                "commit-tree",
                &tree_id,
                "-p",
                &parent,
                "-m",
                "Updated profile message",
                "-m",
                &format!("Lunar-Patch: {PROFILE}"),
            ],
        );
        state.items.last_mut().unwrap().commit.clone_from(&new_head);
        let mut contents = Vec::new();
        let mut originals = Vec::new();
        let mut files = Vec::new();
        for entry in state.entries.iter_mut().take(2) {
            let file = entry.file();
            let path = fixture.vendor.join(&entry.path);
            let mut bytes = fs::read(&path).unwrap();
            originals.push(bytes.clone());
            bytes.push(b'\n');
            let new = sha(&bytes);
            files.push(state::FileChange {
                file,
                old: Some(entry.sha256.clone()),
                new: Some(new.clone()),
            });
            entry.sha256 = new;
            contents.push((path, bytes));
        }
        let pending = state::Pending {
            state,
            recovery: state::Recovery {
                branch: BRANCH.to_string(),
                old_head: old_head.clone(),
                new_head: new_head.clone(),
                files,
            },
        };
        pending.create(&repo).unwrap();
        pending.backup(&repo).unwrap();
        let mode = fs::metadata(repo.git_dir().join(state::BACKUP))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        let count = match phase {
            "new" | "updated-ref" | "moved-head" | "other-branch" => 2,
            "mixed" => 1,
            _ => 0,
        };
        for (path, bytes) in contents.iter().take(count) {
            fs::write(path, bytes).unwrap();
        }
        if phase == "changed" {
            fs::write(&contents[0].0, "changed by hand\n").unwrap();
        }
        if phase == "updated-ref" {
            git(tree, &["update-ref", BRANCH, &new_head, &old_head]);
        }
        if phase == "moved-head" {
            git(tree, &["commit", "-q", "--allow-empty", "-m", "Later work"]);
        }
        if phase == "other-branch" {
            git(tree, &["switch", "-q", "-c", "other"]);
        }
        let project = Project::load(&fixture.project).unwrap();
        let home = Home::new(&fixture.home);
        let dev = Dev::new(&project, &home);
        let pending_path = repo.git_dir().join(PENDING);
        let backup = repo.git_dir().join(state::BACKUP);
        if phase == "moved-head" {
            let err = code(dev.status(None, tree), "dev.history", 3);
            assert!(err.to_string().contains("HEAD moved"), "{err:#}");
            assert!(pending_path.exists() && backup.exists());
        } else if phase == "other-branch" {
            let err = code(dev.status(None, tree), "dev.history", 3);
            assert!(
                error_report(&err)
                    .hint
                    .unwrap()
                    .contains("git switch lunar-dev"),
                "{err:#}"
            );
            assert!(pending_path.exists() && backup.exists());
            git(tree, &["switch", "-q", "lunar-dev"]);
            clean(&status(&fixture, tree));
            assert!(!pending_path.exists());
        } else if matches!(phase, "mixed" | "changed") {
            let err = code(dev.status(None, tree), "dev.vendor_changed", 3);
            let hint = error_report(&err).hint.unwrap();
            assert!(hint.contains(pending_path.to_str().unwrap()), "{hint}");
            let text = err.to_string();
            let saved = backup.join(sha(&originals[0]));
            let expected = if phase == "mixed" {
                format!(
                    "{ALPHA_START}: written by the export; to undo, copy back {}",
                    saved.display()
                )
            } else {
                format!(
                    "{ALPHA_START}: changed since; its contents before the export are in {}",
                    saved.display()
                )
            };
            assert!(text.contains(&expected), "{text}");
            assert!(text.contains("unchanged by the export"), "{text}");
            assert_eq!(fs::read(saved).unwrap(), originals[0]);
            assert!(pending_path.exists());
            code(remove(&fixture, None, false), "dev.unexported", 3);
        } else {
            clean(&status(&fixture, tree));
            assert!(!pending_path.exists());
            assert!(!backup.exists());
            let old = phase == "old";
            assert_eq!(
                git(tree, &["rev-parse", "HEAD"]),
                if old { old_head } else { new_head }
            );
            for ((path, new), original) in contents.iter().zip(&originals) {
                assert_eq!(
                    &fs::read(path).unwrap(),
                    if old { original } else { new },
                    "{phase}"
                );
            }
        }
    }
}

#[test]
fn export_failure_keeps_the_files_state_and_head_intact() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    // Every file of patches/<branch>/ is a patch of the queue; an empty
    // directory (which git does not track) is not, and blocks the rename.
    let name = &*format!("alpha/patches/{KMI}/0001-Alpha-start.patch");
    fs::create_dir(fixture.vendor.join(name)).unwrap();
    let saved_state = started.tree.join(".git").join(STATE);
    let before = fs::read(&saved_state).unwrap();
    let head = git(&started.tree, &["rev-parse", "HEAD"]);
    let err = code(export(&fixture, true, false), "dev.export_failed", 1);
    assert!(err.to_string().contains(name));
    assert!(fixture.vendor.join(name).is_dir());
    assert!(fixture.vendor.join(ALPHA_START).is_file());
    assert_eq!(fs::read(saved_state).unwrap(), before);
    assert_eq!(git(&started.tree, &["rev-parse", "HEAD"]), head);
    assert!(!started.tree.join(".git").join(PENDING).exists());
}

#[test]
fn the_full_queue_includes_unsafe_key_features_and_a_feature_can_add_its_first_patch() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha", "empty"], true);
    let profile = fixture.project.join("profiles/demo.toml");
    fs::write(
        &profile,
        fs::read_to_string(&profile).unwrap() + "\n[unsafe]\nforce = true\n",
    )
    .unwrap();
    // A key-only vendor plugin registers the key, which selects a marked
    // feature with a patch; the feature's patch joins the queue.
    write(
        &fixture.vendor,
        "vendor.toml",
        include_str!("../../../../tests/fixtures/vendor-v2/vendor.toml").replacen(
            "plugins = [\"plugins/module-blocklist\"]",
            "plugins = [\"plugins/force\"]",
            1,
        ),
    );
    write(
        &fixture.vendor,
        "plugins/force/plugin.toml",
        "schema = 1\nname = \"force\"\nversion = \"1.0.0\"\n\n[keys.\"unsafe.force\"]\ntype = \"bool\"\ndescription = \"Synthetic key\"\nselects = [\"force\"]\nsuffix = \"force\"\neffects = [\"module_versions_ignored\"]\nsince = \"1.0.0\"\n",
    );
    fixture.feature("force");
    let manifest = fixture.vendor.join("force/manifest.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest).unwrap()
            + "\n[unsafe]\nkey = \"force\"\neffects = [\"module_versions_ignored\"]\n",
    )
    .unwrap();
    write(
        &fixture.vendor,
        &format!("force/patches/{KMI}/0001-beta.patch"),
        fs::read(fixture.vendor.join(BETA)).unwrap(),
    );
    let started = start(&fixture, "demo", &[]);
    let report = status(&fixture, &started.tree);
    clean(&report);
    assert_eq!(report.commits[2].owner, "feature:force");
    assert_eq!(report.commits[3].owner, "profile");
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    write(&started.tree, "spare.txt", "new change\n");
    let new = dev
        .new_commit(None, &started.tree, "empty", Some("First patch"), true)
        .unwrap();
    assert!(!new.in_order);
    let mut todo = picks(&report);
    todo.insert(2, format!("pick {}", new.commit));
    rebase_picks(&started.tree, &todo);
    let exported = export(&fixture, false, false).unwrap();
    assert_eq!(
        exported.added,
        [format!("empty/patches/{KMI}/0001-First-patch.patch")]
    );
    clean(&status(&fixture, &started.tree));
}

#[test]
fn remove_deletes_only_directories_that_start_marked_even_with_force() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    assert!(started.tree.join(".git/lunar-dev.lock").is_file());
    let stray = started.tree.parent().unwrap().join("stray");
    write(&stray, "keep.txt", "mine\n");
    code(remove(&fixture, Some("stray"), true), "dev.not_started", 4);
    fs::create_dir(stray.join(".git")).unwrap();
    write(&stray, ".git/lunar-dev.json", "{}");
    code(remove(&fixture, Some("stray"), true), "dev.not_started", 4);
    // A lock file of another project or profile is not this tree's marker.
    let marker = fs::read_to_string(started.tree.join(".git/lunar-dev.lock")).unwrap();
    assert!(marker.ends_with("\ndemo\n"), "{marker:?}");
    write(
        &stray,
        ".git/lunar-dev.lock",
        marker.replace("\ndemo\n", "\nstray-other\n"),
    );
    code(remove(&fixture, Some("stray"), true), "dev.not_started", 4);
    write(
        &stray,
        ".git/lunar-dev.lock",
        marker
            .replace("\ndemo\n", "\nstray\n")
            .replacen('/', "/elsewhere/", 1),
    );
    code(remove(&fixture, Some("stray"), true), "dev.not_started", 4);
    assert!(stray.join("keep.txt").is_file());
    let held = fs::File::open(started.tree.join(".git/lunar-dev.lock")).unwrap();
    held.try_lock().unwrap();
    code(remove(&fixture, Some("demo"), true), "dev.busy", 1);
    // Unlocked before it is closed: a child that another test forks at this
    // moment shares the open file description until it execs, and closing
    // this descriptor alone would leave the lock held through it.
    held.unlock().unwrap();
    drop(held);
    assert_eq!(
        remove(&fixture, Some("demo"), true).unwrap().removed,
        started.tree
    );
}

#[test]
fn changes_hidden_from_git_status_are_dirty_and_block_remove() {
    let fixture = Fixture::new();
    let started = start(&fixture, "demo", &[]);
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        git(&started.tree, &["update-index", flag, "spare.txt"]);
        write(&started.tree, "spare.txt", "hidden edit\n");
        problems(&fixture, "dev.dirty", "spare.txt");
        code(export(&fixture, false, false), "dev.dirty", 3);
        code(remove(&fixture, None, false), "dev.unexported", 3);
        assert_eq!(
            fs::read_to_string(started.tree.join("spare.txt")).unwrap(),
            "hidden edit\n"
        );
        let clear = flag.replacen("--", "--no-", 1);
        git(&started.tree, &["update-index", &clear, "spare.txt"]);
        write(&started.tree, "spare.txt", "original\n");
    }
    clean(&status(&fixture, &started.tree));
}

#[test]
fn a_message_that_does_not_survive_as_a_patch_is_refused() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha", "beta"], false);
    let started = start(&fixture, "demo", &[]);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    write(&started.tree, "spare.txt", "new change\n");
    Dev::new(&project, &home)
        .new_commit(
            None,
            &started.tree,
            "beta",
            Some("Cut message\n\nBefore\n---\nAfter"),
            true,
        )
        .unwrap();
    let err = code(export(&fixture, false, true), "dev.commit_invalid", 3);
    assert!(err.to_string().contains("a line \"---\""), "{err:#}");
    git(
        &started.tree,
        &[
            "commit",
            "--amend",
            "-qm",
            "Re: Fix  the build",
            "--trailer",
            "Lunar-Feature: beta",
        ],
    );
    let err = code(export(&fixture, false, true), "dev.commit_invalid", 3);
    assert!(
        err.to_string()
            .contains("subject reads back as \"Fix the build\""),
        "{err:#}"
    );
    git(
        &started.tree,
        &[
            "commit",
            "--amend",
            "-qm",
            "Whole message\n\nBefore\nAfter",
            "--trailer",
            "Lunar-Feature: beta",
        ],
    );
    assert_eq!(export(&fixture, false, false).unwrap().added.len(), 1);
}

#[test]
fn exports_ignore_local_format_settings_and_wait_for_other_exports() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha", "beta"], false);
    let started = start(&fixture, "demo", &[]);
    for (key, value) in [
        ("format.to", "someone@example.invalid"),
        ("format.headers", "X-Fixture: yes"),
        ("format.signOff", "true"),
        ("diff.noprefix", "true"),
    ] {
        git(&started.tree, &["config", key, value]);
    }
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    write(&started.tree, "spare.txt", "new change\n");
    Dev::new(&project, &home)
        .new_commit(None, &started.tree, "beta", Some("Fixture change"), true)
        .unwrap();
    let vendor = fs::File::open(&fixture.vendor).unwrap();
    vendor.try_lock().unwrap();
    let err = code(export(&fixture, false, false), "dev.busy", 1);
    assert!(
        format!("{err:#}").contains("another lunar dev export"),
        "{err:#}"
    );
    assert!(!started.tree.join(".git").join(PENDING).exists());
    assert!(
        !fixture
            .vendor
            .join(format!("beta/patches/{KMI}/0002-Fixture-change.patch"))
            .exists()
    );
    drop(vendor);
    let exported = export(&fixture, false, false).unwrap();
    let patch = fs::read_to_string(fixture.vendor.join(&exported.added[0])).unwrap();
    for text in ["someone@example.invalid", "X-Fixture", "Signed-off-by"] {
        assert!(!patch.contains(text), "{patch}");
    }
    assert!(patch.contains("--- a/spare.txt"), "{patch}");
}

#[test]
fn a_feature_without_objects_cannot_gain_its_first_patch_through_export() {
    // Its patch directories are its support.branches, which it writes only
    // while it has none; export does not edit manifests.
    let fixture = Fixture::new();
    fixture.feature("plain");
    fs::remove_file(fixture.vendor.join("plain/build.toml")).unwrap();
    let manifest = fixture.vendor.join("plain/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, text.replace("modes = [\"builtin\"]\n", "")).unwrap();
    fixture.profile("demo", &["alpha", "plain"], false);
    let started = start(&fixture, "demo", &[]);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    write(&started.tree, "spare.txt", "new change\n");
    dev.new_commit(None, &started.tree, "plain", Some("First patch"), true)
        .unwrap();
    let err = code(export(&fixture, false, false), "dev.commit_invalid", 3);
    assert!(
        err.to_string()
            .contains(&format!("add the first patch of plain/patches/{KMI}/")),
        "{err:#}"
    );
    assert!(!fixture.vendor.join("plain/patches").exists());
}

#[test]
fn a_feature_without_objects_cannot_lose_the_last_patch_of_a_branch_through_export() {
    // Another branch keeps its patch, so only this branch would drop out of
    // the derived support.branches.
    let fixture = Fixture::new();
    fixture.feature("twin");
    fs::remove_file(fixture.vendor.join("twin/build.toml")).unwrap();
    let manifest = fixture.vendor.join("twin/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    let text = text
        .replace("modes = [\"builtin\"]\n", "")
        .replace(&format!("branches = [\"{KMI}\"]\n"), "");
    fs::write(&manifest, text).unwrap();
    let beta = fs::read(fixture.vendor.join(BETA)).unwrap();
    let own = format!("twin/patches/{KMI}/0001-beta.patch");
    write(&fixture.vendor, &own, &beta);
    write(
        &fixture.vendor,
        "twin/patches/android15-6.6/0001-beta.patch",
        &beta,
    );
    fixture.profile("demo", &["alpha", "twin"], false);
    let started = start(&fixture, "demo", &[]);
    let report = status(&fixture, &started.tree);
    let twin = report
        .commits
        .iter()
        .position(|commit| commit.path.as_deref() == Some(own.as_str()))
        .unwrap();
    let mut todo = picks(&report);
    todo.remove(twin);
    rebase_picks(&started.tree, &todo);
    let err = code(export(&fixture, false, true), "dev.commit_invalid", 3);
    assert!(
        err.to_string()
            .contains(&format!("remove the last patch of twin/patches/{KMI}/")),
        "{err:#}"
    );
    assert!(fixture.vendor.join(&own).is_file());
}

#[test]
fn a_backport_cannot_lose_the_cherry_pick_line_its_basis_comes_from_through_export() {
    // origin.basis is left out and comes from the one patch that names the
    // commit it was cherry-picked from; the local adaptation names none.
    let fixture = Fixture::new();
    fixture.feature("port");
    let manifest = fixture.vendor.join("port/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("kind = \"original\"", "kind = \"backport\""),
    )
    .unwrap();
    let beta = fs::read_to_string(fixture.vendor.join(BETA)).unwrap();
    let picked = beta.replacen(
        "\n---\n",
        "\n(cherry picked from commit 0123456789abcdef0123456789abcdef01234567)\n---\n",
        1,
    );
    assert_ne!(picked, beta);
    let own = format!("port/patches/{KMI}/0001-beta.patch");
    write(&fixture.vendor, &own, &picked);
    fixture.profile("demo", &["alpha", "port"], false);
    let started = start(&fixture, "demo", &[]);
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    write(&started.tree, "local.txt", "local adaptation\n");
    git(&started.tree, &["add", "--", "local.txt"]);
    dev.new_commit(None, &started.tree, "port", Some("Local adaptation"), false)
        .unwrap();
    let report = status(&fixture, &started.tree);
    let port = report
        .commits
        .iter()
        .find(|commit| commit.path.as_deref() == Some(own.as_str()))
        .unwrap();
    let message = git(&started.tree, &["log", "-1", "--format=%B", &port.commit]);
    assert!(message.contains("cherry picked from commit"), "{message}");
    let reworded: String = message
        .lines()
        .filter(|line| !line.starts_with("(cherry picked from commit "))
        .map(|line| format!("{line}\n"))
        .collect();
    let file = started.tree.join(".git/test-reword-message");
    fs::write(&file, &reworded).unwrap();
    let todo: Vec<String> = picks(&report)
        .into_iter()
        .map(|pick| {
            if pick.ends_with(&port.commit) {
                format!("{pick}\nexec git commit --amend -q -F '{}'", file.display())
            } else {
                pick
            }
        })
        .collect();
    rebase_picks(&started.tree, &todo);
    let err = code(export(&fixture, false, true), "dev.commit_invalid", 3);
    assert!(
        err.to_string()
            .contains("origin.basis has no value: no patch carries a cherry-pick line"),
        "{err:#}"
    );
    assert_eq!(
        fs::read_to_string(fixture.vendor.join(&own)).unwrap(),
        picked
    );
}

#[test]
fn the_derived_basis_is_checked_again_under_the_export_lock() {
    // Each branch carries a cherry-pick line and this export rewords away
    // the one of its branch. Another export rewords away the other one
    // after this export was planned: publishing must see that and refuse
    // before writing.
    let fixture = Fixture::new();
    fixture.feature("port");
    let manifest = fixture.vendor.join("port/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    let text = text
        .replace("kind = \"original\"", "kind = \"backport\"")
        .replace(
            &format!("branches = [\"{KMI}\"]"),
            &format!("branches = [\"{KMI}\", \"android15-6.6\"]"),
        );
    fs::write(&manifest, text).unwrap();
    let beta = fs::read_to_string(fixture.vendor.join(BETA)).unwrap();
    let picked = beta.replacen(
        "\n---\n",
        "\n(cherry picked from commit 0123456789abcdef0123456789abcdef01234567)\n---\n",
        1,
    );
    let own = format!("port/patches/{KMI}/0001-beta.patch");
    write(&fixture.vendor, &own, &picked);
    let other = fixture
        .vendor
        .join("port/patches/android15-6.6/0001-beta.patch");
    write(
        &fixture.vendor,
        "port/patches/android15-6.6/0001-beta.patch",
        &picked,
    );
    fixture.profile("demo", &["alpha", "port"], false);
    let started = start(&fixture, "demo", &[]);
    let report = status(&fixture, &started.tree);
    let port = report
        .commits
        .iter()
        .find(|commit| commit.path.as_deref() == Some(own.as_str()))
        .unwrap();
    let message = git(&started.tree, &["log", "-1", "--format=%B", &port.commit]);
    let reworded: String = message
        .lines()
        .filter(|line| !line.starts_with("(cherry picked from commit "))
        .map(|line| format!("{line}\n"))
        .collect();
    let file = started.tree.join(".git/test-reword-message");
    fs::write(&file, &reworded).unwrap();
    let todo: Vec<String> = picks(&report)
        .into_iter()
        .map(|pick| {
            if pick.ends_with(&port.commit) {
                format!("{pick}\nexec git commit --amend -q -F '{}'", file.display())
            } else {
                pick
            }
        })
        .collect();
    rebase_picks(&started.tree, &todo);
    // Planned alone, the export keeps the other branch's line.
    export(&fixture, false, true).unwrap();
    export::BEFORE_PUBLISH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || fs::write(&other, &beta).unwrap()));
    });
    let err = code(export(&fixture, false, false), "dev.commit_invalid", 3);
    assert!(
        err.to_string()
            .contains("origin.basis has no value: no patch carries a cherry-pick line"),
        "{err:#}"
    );
    assert_eq!(
        fs::read_to_string(fixture.vendor.join(&own)).unwrap(),
        picked
    );
    assert!(!started.tree.join(".git").join(PENDING).exists());
}

#[test]
fn a_lowered_redundant_lint_lets_exports_make_or_keep_written_keys_redundant() {
    // The project lowers W-REDUNDANT, so the profile accepts a written list
    // that repeats a derived one, and export must accept it too.
    use crate::build::levels::{Levels, Setting, scoped};
    let lints = std::collections::BTreeMap::from([("W-REDUNDANT".to_string(), Setting::Warn)]);
    scoped(Levels::new(false).with_project(&lints).unwrap(), || {
        let fixture = Fixture::new();
        // support.branches names just the branch of its first patch.
        fixture.feature("plain");
        fs::remove_file(fixture.vendor.join("plain/build.toml")).unwrap();
        let manifest = fixture.vendor.join("plain/manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        fs::write(&manifest, text.replace("modes = [\"builtin\"]\n", "")).unwrap();
        // A backport whose written basis repeats its cherry-pick line.
        fixture.feature("port");
        let manifest = fixture.vendor.join("port/manifest.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        fs::write(
            &manifest,
            text.replace(
                "kind = \"original\"",
                "kind = \"backport\"\nbasis = [\"0123456789ab Beta\"]",
            ),
        )
        .unwrap();
        let beta = fs::read_to_string(fixture.vendor.join(BETA)).unwrap();
        let picked = beta.replacen(
            "\n---\n",
            "\n(cherry picked from commit 0123456789abcdef0123456789abcdef01234567)\n---\n",
            1,
        );
        write(
            &fixture.vendor,
            &format!("port/patches/{KMI}/0001-beta.patch"),
            &picked,
        );
        fixture.profile("demo", &["alpha", "port", "plain"], false);
        let started = start(&fixture, "demo", &[]);
        let project = Project::load(&fixture.project).unwrap();
        let home = Home::new(&fixture.home);
        let dev = Dev::new(&project, &home);
        write(&started.tree, "local.txt", "local adaptation\n");
        git(&started.tree, &["add", "--", "local.txt"]);
        dev.new_commit(None, &started.tree, "port", Some("Local adaptation"), false)
            .unwrap();
        write(&started.tree, "spare.txt", "new change\n");
        dev.new_commit(None, &started.tree, "plain", Some("First patch"), true)
            .unwrap();
        let report = export(&fixture, false, false).unwrap();
        assert_eq!(report.added.len(), 2, "{:?}", report.added);
        assert!(fixture.vendor.join(format!("plain/patches/{KMI}")).is_dir());
    });
}

#[test]
fn start_sweeps_directories_of_killed_starts_but_not_running_ones() {
    let fixture = Fixture::new();
    let dev = fixture.project.join(".lunar/dev");
    write(&dev, ".demo.start-1-0/.git/lunar-dev.lock", "anything\n");
    write(&dev, ".demo.start-1-0/kernel.txt", "abandoned\n");
    write(
        &dev,
        ".demo.start-1-1/kernel.txt",
        "killed before its lock\n",
    );
    write(&dev, ".other.start-2-0/.git/lunar-dev.lock", "running\n");
    write(&dev, ".keep/file.txt", "not a start\n");
    let running = fs::File::open(dev.join(".other.start-2-0/.git/lunar-dev.lock")).unwrap();
    running.try_lock().unwrap();
    let started = start(&fixture, "demo", &[]);
    assert!(!dev.join(".demo.start-1-0").exists());
    assert!(!dev.join(".demo.start-1-1").exists());
    assert!(dev.join(".other.start-2-0/.git/lunar-dev.lock").is_file());
    assert!(dev.join(".keep/file.txt").is_file());
    drop(running);
    clean(&status(&fixture, &started.tree));
}

#[test]
fn a_session_is_about_a_repository_with_features_of_lunar_toml() {
    let fixture = Fixture::new();
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let dev = Dev::new(&project, &home);
    code(
        dev.start_of("demo", &[], "qcom", None, &FixtureFetcher::new()),
        "vendor.unknown",
        4,
    );
    assert!(!fixture.project.join(".lunar/dev").exists());
    // lunar's session records no repository.
    let started = start(&fixture, "demo", &[]);
    assert_eq!(started.vendor, None);
    let state = fs::read_to_string(started.tree.join(".git").join(super::state::STATE)).unwrap();
    assert!(!state.contains("\"vendor\":"), "{state}");
}

const GAMMA: &str = "acme/gamma/patches/android16-6.12/0001-gamma.patch";

/// Adds the repository with features `acme` beside lunar's to `fixture`
/// and returns its local clone: its feature `acme/gamma` has the patch
/// `GAMMA`, both repositories are committed on `main` and locked, and
/// the profile `mixed` plans lunar's `alpha` and `acme/gamma`.
fn with_acme(fixture: &Fixture) -> PathBuf {
    let acme = fixture.root.join("acme");
    write(
        &acme,
        "vendor.toml",
        "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"private\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    write(
        &acme,
        "acme/gamma/manifest.toml",
        format!(
            "name = \"gamma\"\n\n[license]\nspdx = \"GPL-2.0-only\"\n\n[origin]\nkind = \"original\"\n\n[support]\nbranches = [\"{KMI}\"]\nmodes = [\"builtin\"]\n\n[preset]\nenable = true\n"
        ),
    );
    write(&acme, "acme/gamma/config.toml", "[enable]\n");
    write(
        &acme,
        "acme/gamma/README.md",
        "# gamma\n\nEnable the fixture.\n",
    );
    write(&acme, "acme/gamma/build.toml", "");
    let kernel = fixture.root.join("kernel");
    write(&kernel, "gamma.txt", "gamma\n");
    git(
        &kernel,
        &[
            "commit",
            "-qam",
            "Gamma",
            "-m",
            "Fixture body.",
            "--signoff",
        ],
    );
    write(
        &acme,
        GAMMA,
        git_bytes(git_command(&kernel).args(["format-patch", "-1", "--stdout", "--zero-commit"])),
    );
    let toml = fixture.project.join("lunar.toml");
    let text = fs::read_to_string(&toml).unwrap();
    let lunar =
        "{ id = \"lunar\", local = \"../vendor\", url = \"https://example.invalid/vendor\" }";
    assert!(text.contains(lunar));
    fs::write(
        &toml,
        text.replace(
            lunar,
            &format!(
                "{lunar}, {{ id = \"acme\", local = \"../acme\", url = \"https://example.invalid/acme\" }}"
            ),
        ),
    )
    .unwrap();
    let mut trust = crate::config::trust::Trust::load(&fixture.project).unwrap();
    trust.add_features("example.invalid/acme");
    trust.save(&fixture.project).unwrap();
    fixture.profile("mixed", &["alpha", "acme/gamma"], false);
    // lunar's fixture vendor lists a plugin it does not hold, which a
    // lock refuses.
    let vendor_toml = fixture.vendor.join("vendor.toml");
    let text = fs::read_to_string(&vendor_toml).unwrap();
    let plugins = "plugins = [\"plugins/module-blocklist\"]\n";
    assert!(text.contains(plugins));
    fs::write(&vendor_toml, text.replace(plugins, "")).unwrap();
    let mut remotes = crate::index::Remotes::default();
    for (url, repo) in [
        ("https://example.invalid/vendor", &fixture.vendor),
        ("https://example.invalid/acme", &acme),
    ] {
        git(repo, &["init", "-q", "--initial-branch=main"]);
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "Fixture"]);
        remotes.stand_in(url, repo);
    }
    let project = Project::load(&fixture.project).unwrap();
    crate::build::vendor::lock_with(&project, &Home::new(&fixture.home), None, &remotes)
        .unwrap_or_else(|err| panic!("{err:#}"));
    acme
}

/// [`start`] of a session about the repository `vendor`.
fn start_of(fixture: &Fixture, profile: &str, names: &[&str], vendor: &str) -> Result<StartReport> {
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    let report = Dev::new(&project, &home).start_of(
        profile,
        &names
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>(),
        vendor,
        None,
        &FixtureFetcher::new(),
    )?;
    for (key, value) in [
        ("user.name", "Local Committer"),
        ("user.email", "local@example.invalid"),
        ("commit.gpgSign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        git(&report.tree, &["config", key, value]);
    }
    Ok(report)
}

/// The owners of the commits of the dev tree `tree`, in order.
fn owners(fixture: &Fixture, tree: &Path) -> Vec<String> {
    let report = status(fixture, tree);
    clean(&report);
    report
        .commits
        .iter()
        .map(|commit| commit.owner.clone())
        .collect()
}

/// Commits a new patch of `feature` in `tree` and exports it, returning
/// the patch file added.
fn export_new(fixture: &Fixture, tree: &Path, feature: &str) -> String {
    let project = Project::load(&fixture.project).unwrap();
    let home = Home::new(&fixture.home);
    write(tree, "spare.txt", format!("change of {feature}\n"));
    Dev::new(&project, &home)
        .new_commit(None, tree, feature, Some("A new change"), true)
        .unwrap_or_else(|err| panic!("{err:#}"));
    let exported = export(fixture, false, false).unwrap_or_else(|err| panic!("{err:#}"));
    assert_eq!(exported.added.len(), 1, "{exported:?}");
    exported.added[0].clone()
}

#[test]
fn a_session_of_acme_applies_lunars_locked_patches_and_exports_only_into_acme() {
    let fixture = Fixture::new();
    let acme = with_acme(&fixture);
    let started = start_of(&fixture, "mixed", &[], "acme").unwrap_or_else(|err| panic!("{err:#}"));
    assert_eq!(started.vendor.as_deref(), Some("acme"));
    assert_eq!(started.patches, 3);
    // lunar's patches are applied in a base commit; only acme's feature
    // is edited.
    assert_eq!(
        owners(&fixture, &started.tree),
        ["base:run-1", "feature:acme/gamma"]
    );
    let state = fs::read_to_string(started.tree.join(".git").join(super::state::STATE)).unwrap();
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    assert_eq!(state["selected"], serde_json::json!(["feature:acme/gamma"]));
    let added = export_new(&fixture, &started.tree, "acme/gamma");
    assert_eq!(
        added,
        format!("acme/gamma/patches/{KMI}/0002-A-new-change.patch")
    );
    assert!(acme.join(&added).is_file());
    // lunar's tree is left as it was locked.
    assert_eq!(git(&fixture.vendor, &["status", "--porcelain"]), "");
    assert!(!fixture.vendor.join(&added).exists());
}

#[test]
fn a_session_of_lunar_applies_acmes_locked_patches_and_exports_nothing_into_acme() {
    let fixture = Fixture::new();
    let acme = with_acme(&fixture);
    // acme's patch comes first, so that a new patch of alpha goes last.
    fixture.profile("mixed", &["acme/gamma", "alpha"], false);
    let started = start_of(&fixture, "mixed", &[], crate::config::LUNAR_VENDOR)
        .unwrap_or_else(|err| panic!("{err:#}"));
    assert_eq!(started.patches, 3);
    assert_eq!(
        owners(&fixture, &started.tree),
        ["base:run-1", "feature:alpha", "feature:alpha"]
    );
    let added = export_new(&fixture, &started.tree, "alpha");
    assert!(fixture.vendor.join(&added).is_file(), "{added}");
    assert_eq!(git(&acme, &["status", "--porcelain"]), "");
    // acme's patch is read at its locked commit, not from its clone.
    fs::remove_file(acme.join(GAMMA)).unwrap();
    remove(&fixture, None, true).unwrap();
    start_of(&fixture, "mixed", &[], crate::config::LUNAR_VENDOR)
        .unwrap_or_else(|err| panic!("{err:#}"));
}

#[test]
fn a_session_of_acme_cannot_name_a_feature_of_lunar() {
    let fixture = Fixture::new();
    with_acme(&fixture);
    let err = start_of(&fixture, "mixed", &["alpha"], "acme").unwrap_err();
    assert_eq!(error_report(&err).code, "cli.argument_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("\"alpha\" does not resolve to planned features of mixed"),
        "{err:#}"
    );
    assert!(!fixture.project.join(".lunar/dev").join("mixed").exists());
    start_of(&fixture, "mixed", &["acme/gamma"], "acme").unwrap_or_else(|err| panic!("{err:#}"));
}
