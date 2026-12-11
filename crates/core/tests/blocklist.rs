// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::config::Project;
use lunar_core::device::verify;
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

fn home(name: &str) -> Home {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("blocklist-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    let home = Home::new(dir);
    home.ensure().unwrap();
    home
}

fn write_build(home: &Home, id: &str, extra: &str) {
    let dist = home.root().join("dist").join(id);
    fs::create_dir_all(&dist).unwrap();
    fs::write(
        dist.join("build.json"),
        format!(
            "{{\"source\": \"android14-6.1\", \"kernel_release\": \"6.1.138-android14-11-lunar-1\", \"profile\": \"p\", \"built_at\": \"2026-10-24T00:00:00Z\", \"unsafe\": []{extra}}}"
        ),
    )
    .unwrap();
    fs::write(
        dist.join("vmlinux.symvers"),
        "0x00000001\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n",
    )
    .unwrap();
}

#[test]
fn a_build_record_supplies_the_modules_not_loaded_with_their_sources() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("record");
    write_build(
        &home,
        "with",
        ", \"expect\": {\"modules_not_loaded\": {\"names\": [\"cameralog\", \"rdbg\"], \"sources\": {\"cameralog\": [\"list:qcom-debug (plugin b)\"], \"rdbg\": [\"list:qcom-debug (plugin b)\", \"profile (plugin b)\"]}, \"logs\": {\"cameralog\": [\"blocked {name}\"], \"rdbg\": [\"blocked {name}\"]}}}",
    );
    let mut reference = verify::load_build(&project, &home, "with").unwrap();
    assert_eq!(
        reference.kernel_blocklist.iter().collect::<Vec<_>>(),
        ["cameralog", "rdbg"]
    );
    assert_eq!(
        reference.kernel_blocklist_sources["rdbg"],
        ["list:qcom-debug (plugin b)", "profile (plugin b)"]
    );

    reference.add_kernel_blocklist(&["rdbg", "extra-one"], "cli");
    let info = reference.info();
    assert_eq!(info.kernel_blocklist, ["cameralog", "extra_one", "rdbg"]);
    assert_eq!(
        info.kernel_blocklist_sources["rdbg"],
        ["cli", "list:qcom-debug (plugin b)", "profile (plugin b)"]
    );
    assert_eq!(info.kernel_blocklist_sources["extra_one"], ["cli"]);
    assert_eq!(
        info.kernel_blocklist_sources["cameralog"],
        ["list:qcom-debug (plugin b)"]
    );
}

#[test]
fn builds_without_the_field_or_with_an_empty_one_expect_every_module_to_load() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("old");
    write_build(&home, "old", "");
    let reference = verify::load_build(&project, &home, "old").unwrap();
    assert!(reference.kernel_blocklist.is_empty());
    assert!(reference.kernel_blocklist_sources.is_empty());

    write_build(
        &home,
        "empty",
        ", \"expect\": {\"modules_not_loaded\": {\"names\": [], \"sources\": {}, \"logs\": {}}}",
    );
    assert!(
        verify::load_build(&project, &home, "empty")
            .unwrap()
            .kernel_blocklist
            .is_empty()
    );

    write_build(&home, "bad", ", \"expect\": {\"modules_not_loaded\": 3}");
    let err = format!(
        "{:#}",
        verify::load_build(&project, &home, "bad").unwrap_err()
    );
    assert!(err.contains("expect.modules_not_loaded"), "{err}");
}
