// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use lunar_core::config::StorageDriver;
use lunar_core::infra::clean::{CleanOptions, clean};
use lunar_core::infra::container::Podman;
use lunar_core::infra::home::{self, Home};

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("clean-tests")
        .join(name);
    if dir.exists() {
        home::remove_tree(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn populate(home: &Home) {
    for (path, text) in [
        ("work/b1/src/file", "x"),
        ("tmp/leftover", "x"),
        ("dist/b1/Image", "image"),
        ("cache/toolchains/clang/a/bin/clang", "x"),
        ("cache/baselines/t/h/build.json", "{}"),
        ("hostbin/abc/make", "x"),
        ("logs/a.log", "x"),
        ("keys/module_signing/signing_key.pem", "key"),
    ] {
        home.write(path, text).unwrap();
    }
    home::make_read_only(&home.join("cache/toolchains").unwrap()).unwrap();
}

#[test]
fn nothing_selected_is_an_error() {
    let root = tmp("none");
    let home = Home::new(root.join("home"));
    let podman = Podman::new(&home, StorageDriver::Overlay).unwrap();
    assert!(clean(&home, &podman, CleanOptions::default()).is_err());
}

#[test]
fn selected_targets_are_removed_and_keys_are_kept() {
    let root = tmp("targets");
    let home = Home::new(root.join("home"));
    let podman = Podman::new(&home, StorageDriver::Overlay).unwrap();
    populate(&home);
    let report = clean(
        &home,
        &podman,
        CleanOptions {
            work: true,
            dist: true,
            ..CleanOptions::default()
        },
    )
    .unwrap();
    assert!(!home.exists("work").unwrap());
    assert!(!home.exists("dist").unwrap());
    assert!(!home.exists("tmp/leftover").unwrap());
    assert!(home.exists("cache/baselines/t/h/build.json").unwrap());
    assert!(report.freed_bytes >= 7);

    let report = clean(
        &home,
        &podman,
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )
    .unwrap();
    assert!(!home.exists("cache").unwrap());
    assert!(!home.exists("hostbin").unwrap());
    assert!(!home.exists("logs").unwrap());
    assert!(home.exists("keys/module_signing/signing_key.pem").unwrap());
    assert_eq!(report.kept.len(), 1);
    let key = home.join("keys/module_signing/signing_key.pem").unwrap();
    assert!(fs::metadata(key).unwrap().permissions().mode() & 0o400 != 0);
}

#[test]
fn a_dry_run_lists_what_would_go_and_removes_nothing() {
    let root = tmp("dry-run");
    let home = Home::new(root.join("home"));
    let podman = Podman::new(&home, StorageDriver::Overlay).unwrap();
    populate(&home);
    // A real clean resets the container storage and prunes the worktree
    // records of the cached repositories: a dry run does neither.
    let storage = home.join("podman/storage/layer").unwrap();
    fs::create_dir_all(storage.parent().unwrap()).unwrap();
    fs::write(&storage, "x").unwrap();
    let bare = home.join("cache/git/x.git").unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&bare)
        .status()
        .unwrap();
    assert!(init.success());
    let stale = bare.join("worktrees/w");
    fs::create_dir_all(&stale).unwrap();
    fs::write(stale.join("gitdir"), "/nonexistent/w/.git\n").unwrap();
    let report = clean(
        &home,
        &podman,
        CleanOptions {
            all: true,
            dry_run: true,
            ..CleanOptions::default()
        },
    )
    .unwrap();
    assert!(report.dry_run);
    for path in ["work", "tmp/leftover", "dist", "cache", "hostbin", "logs"] {
        assert!(home.exists(path).unwrap(), "{path}");
        let listed = home.join(path).unwrap().display().to_string();
        assert!(
            report.removed.iter().any(|r| r.path == listed),
            "{path} is not listed"
        );
    }
    assert!(report.freed_bytes >= 7);
    assert_eq!(report.kept.len(), 1);
    assert!(storage.exists());
    assert!(stale.join("gitdir").exists());
}
