// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use lunar_core::config::Ak3;
use lunar_core::config::lock::{Lock, LockedAk3};
use lunar_core::infra::home::{self, Home};
use lunar_core::infra::remote::{FixtureFetcher, GitRef};
use lunar_core::package::ak3;

fn git(dir: &Path, args: &[&str]) -> String {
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
    home: Home,
    repo: PathBuf,
    config: Ak3,
}

fn case(name: &str) -> Case {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ak3-tests")
        .join(name);
    if base.exists() {
        home::remove_tree(&base).unwrap();
    }
    let repo = base.join("upstream");
    fs::create_dir_all(repo.join("tools")).unwrap();
    fs::write(repo.join("LICENSE"), "license\n").unwrap();
    fs::write(repo.join("tools/ak3-core.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(
        repo.join("tools/ak3-core.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    git(&repo, &["init", "-q", "-b", "master"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let home = Home::new(base.join("home"));
    home.ensure().unwrap();
    let config = Ak3 {
        repo: repo.display().to_string(),
        reference: "master".to_string(),
    };
    Case { home, repo, config }
}

fn fetcher(case: &Case, commit: &str) -> FixtureFetcher {
    FixtureFetcher::new().with_ref(&case.config.repo, &GitRef::Branch("master".into()), commit)
}

#[test]
fn fetch_downloads_locks_and_reuses_the_cache() {
    let case = case("fetch");
    let commit = git(&case.repo, &["rev-parse", "HEAD"]);
    let mut lock = Lock::default();
    let first = ak3::fetch(
        &case.home,
        &mut lock,
        &case.config,
        &fetcher(&case, &commit),
        false,
    )
    .unwrap();
    assert_eq!(first.commit, commit);
    assert!(first.network && first.previous_commit.is_none());
    assert_eq!(first.files, 2);
    let dir = case.home.root().join("cache/ak3").join(&commit[..12]);
    assert!(dir.join("LICENSE").is_file());
    assert!(!dir.join(".git").exists());
    assert_eq!(
        fs::metadata(dir.join("tools/ak3-core.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    let locked = lock.ak3.clone().unwrap();
    assert_eq!(locked.commit, commit);
    assert_eq!(locked.content_sha256, first.content_sha256);
    assert_eq!(locked.reference, "master");

    let second = ak3::fetch(
        &case.home,
        &mut lock,
        &case.config,
        &FixtureFetcher::new(),
        false,
    )
    .unwrap();
    assert!(!second.network);
    assert_eq!(second.content_sha256, first.content_sha256);
    let installed = ak3::installed(&case.home, &lock, &case.config).unwrap();
    assert_eq!(installed.dir, dir);
    assert_eq!(installed.locked, locked);
}

#[test]
fn update_follows_the_branch_and_tampering_is_detected() {
    let case = case("update");
    let first_commit = git(&case.repo, &["rev-parse", "HEAD"]);
    let mut lock = Lock::default();
    ak3::fetch(
        &case.home,
        &mut lock,
        &case.config,
        &fetcher(&case, &first_commit),
        false,
    )
    .unwrap();

    fs::write(case.repo.join("LICENSE"), "license v2\n").unwrap();
    git(&case.repo, &["commit", "-q", "-a", "-m", "second"]);
    let second_commit = git(&case.repo, &["rev-parse", "HEAD"]);
    let fetcher = fetcher(&case, &second_commit);

    let pinned = ak3::fetch(&case.home, &mut lock, &case.config, &fetcher, false).unwrap();
    assert_eq!(pinned.commit, first_commit);

    let updated = ak3::fetch(&case.home, &mut lock, &case.config, &fetcher, true).unwrap();
    assert_eq!(updated.commit, second_commit);
    assert_eq!(
        updated.previous_commit.as_deref(),
        Some(first_commit.as_str())
    );
    assert!(updated.network);
    assert_eq!(lock.ak3.as_ref().unwrap().commit, second_commit);

    let dir = case
        .home
        .root()
        .join("cache/ak3")
        .join(&second_commit[..12]);
    home::make_writable(&dir).unwrap();
    fs::write(dir.join("LICENSE"), "tampered\n").unwrap();
    let err = ak3::fetch(&case.home, &mut lock, &case.config, &fetcher, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("content hash"), "{err}");
    let err = ak3::installed(&case.home, &lock, &case.config)
        .unwrap_err()
        .to_string();
    assert!(err.contains("content hash"), "{err}");
}

#[test]
fn installed_requires_a_matching_lock_entry_and_a_cached_tree() {
    let case = case("installed");
    let err = ak3::installed(&case.home, &Lock::default(), &case.config)
        .unwrap_err()
        .to_string();
    assert!(err.contains("lunar ak3 fetch"), "{err}");

    let mut lock = Lock::default();
    lock.set_ak3(LockedAk3 {
        repo: case.config.repo.clone(),
        reference: "other-branch".to_string(),
        commit: "a".repeat(40),
        content_sha256: "b".repeat(64),
    });
    let err = ak3::installed(&case.home, &lock, &case.config)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no [ak3] entry"), "{err}");

    lock.set_ak3(LockedAk3 {
        reference: "master".to_string(),
        ..lock.ak3.clone().unwrap()
    });
    let err = ak3::installed(&case.home, &lock, &case.config)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not in"), "{err}");
}
