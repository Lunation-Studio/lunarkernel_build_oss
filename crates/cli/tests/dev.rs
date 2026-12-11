use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use lunar_core as core_api;
use serde_json::Value;

#[path = "../../../tests/fixtures/dev.rs"]
mod fixture;

use fixture::{BETA, Fixture, TAG, git, write};

fn lunar(fixture: &Fixture, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lunar"))
        .current_dir(cwd)
        .args(["--json", "--project"])
        .arg(&fixture.project)
        .arg("--home")
        .arg(&fixture.home)
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_CONFIG_GLOBAL", fixture.root.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("LUNAR_DELEGATED")
        .output()
        .unwrap()
}

fn document(result: Output, exit: i32) -> Value {
    assert_eq!(
        result.status.code(),
        Some(exit),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["schema_version"], 1, "{value}");
    value
}

fn error(result: Output, code: &str, exit: i32) -> Value {
    let doc = document(result, exit);
    assert_eq!(doc["error"]["code"], code, "{doc}");
    assert_eq!(doc["error"]["exit_code"], exit, "{doc}");
    assert!(doc["error"]["hint"].is_string(), "{doc}");
    assert!(
        !doc["error"]["next"].as_array().unwrap().is_empty(),
        "{doc}"
    );
    doc
}

#[test]
fn dev_documents_start_status_new_export_and_remove() {
    let fixture = Fixture::new();
    fixture.profile("demo", &["alpha", "beta"], false);
    write(
        &fixture.root,
        "gitconfig",
        "[user]\nname = Test developer\nemail = developer@example.invalid\n[diff]\nnoprefix = true\n[format]\nsubjectPrefix = OTHER\n",
    );
    let start = document(
        lunar(
            &fixture,
            &fixture.project,
            &[
                "dev",
                "start",
                "demo",
                "--vendor-dir",
                &format!("lunar={}", fixture.vendor.display()),
            ],
        ),
        0,
    );
    assert_eq!(start["profile"], "demo");
    assert_eq!(start["tag"], TAG);
    assert_eq!(start["patches"], 3);
    assert_eq!(start["commits"], 3);
    assert!(start["selected"].is_null());
    let tree = Path::new(start["tree"].as_str().unwrap());
    let status = document(lunar(&fixture, tree, &["dev", "status"]), 0);
    assert_eq!(status["vendor_dir"], start["vendor_dir"]);
    assert_eq!(status["commits"][2]["state"], "unchanged");
    assert_eq!(status["commits"][2]["path"], BETA);
    assert_eq!(status["problems"], serde_json::json!([]));
    write(tree, "spare.txt", "new change\n");
    let new_output = lunar(
        &fixture,
        &fixture.project,
        &[
            "dev",
            "new",
            "beta",
            "--profile",
            "demo",
            "-a",
            "-m",
            "New change",
        ],
    );
    assert!(String::from_utf8_lossy(&new_output.stderr).contains("New change"));
    let new = document(new_output, 0);
    assert_eq!(new["feature"], "beta");
    assert_eq!(new["in_order"], true);
    assert_eq!(git(tree, &["show", "-s", "--format=%an"]), "Test developer");
    let export = document(lunar(&fixture, tree, &["dev", "export"]), 0);
    assert_eq!(export["commits_rewritten"], 1);
    assert_eq!(export["unchanged"], 3);
    let patch =
        fs::read_to_string(fixture.vendor.join(export["added"][0].as_str().unwrap())).unwrap();
    assert!(patch.contains("Subject: [PATCH] New change"));
    assert!(patch.contains("diff --git a/spare.txt b/spare.txt"));
    let remove = document(
        lunar(&fixture, &fixture.project, &["dev", "remove", "demo"]),
        0,
    );
    assert_eq!(remove["removed"], start["tree"]);
    assert!(!tree.exists());
}

#[test]
fn dev_errors_and_status_problems_keep_their_codes() {
    let fixture = Fixture::new();
    error(
        lunar(&fixture, &fixture.project, &["dev", "status"]),
        "dev.not_started",
        4,
    );
    let start = document(
        lunar(&fixture, &fixture.project, &["dev", "start", "demo"]),
        0,
    );
    let tree = Path::new(start["tree"].as_str().unwrap());
    write(tree, "spare.txt", "unowned\n");
    git(tree, &["commit", "-qam", "Unowned"]);
    let status = document(lunar(&fixture, tree, &["dev", "status"]), 0);
    assert_eq!(status["problems"][0]["code"], "dev.unowned");
    error(lunar(&fixture, tree, &["dev", "export"]), "dev.unowned", 3);
    git(
        tree,
        &[
            "commit",
            "-q",
            "--amend",
            "--no-edit",
            "--trailer",
            "Lunar-Feature: alpha",
        ],
    );
    let doc = error(lunar(&fixture, tree, &["dev", "export"]), "dev.order", 3);
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("profile")
    );
}
