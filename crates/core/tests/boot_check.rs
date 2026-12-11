// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::qemu::boot_check::{BootRecord, write_record};

fn read(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(dir.join("build.json")).unwrap()).unwrap()
}

#[test]
fn the_record_is_added_to_build_json() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("boot-check-record");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("build.json"),
        r#"{"build_id": "b", "package": {"name": "x.zip"}}"#,
    )
    .unwrap();
    write_record(&dir, &BootRecord::skipped("disabled by --no-qemu")).unwrap();
    let value = read(&dir);
    assert_eq!(value["build_id"], "b");
    assert_eq!(value["package"]["name"], "x.zip");
    assert_eq!(value["qemu_boot"]["status"], "skipped");
    assert_eq!(value["qemu_boot"]["reason"], "disabled by --no-qemu");
    assert!(value["qemu_boot"]["seconds"].is_null());
    assert_eq!(
        value["qemu_boot"]["failed_checks"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    write_record(&dir, &BootRecord::error("QEMU failed to start")).unwrap();
    let value = read(&dir);
    assert_eq!(value["qemu_boot"]["status"], "error");
    assert_eq!(value["qemu_boot"]["reason"], "QEMU failed to start");
    assert_eq!(value["package"]["name"], "x.zip");

    assert!(write_record(&dir.join("missing"), &BootRecord::skipped("x")).is_err());
}
