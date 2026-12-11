// SPDX-License-Identifier: Apache-2.0
//! `lunar verify` reads a build from a vendor only with a scan record that
//! agrees with the build's vendor record and keeps the runtime provider
//! in its units, and a build without a vendor only when it planned no
//! features.
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::config::Project;
use lunar_core::device::verify;
use lunar_core::infra::home::Home;

/// The content key of a working tree's plugin directory.
const KEY: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
}

fn home(name: &str) -> Home {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("scan-record-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    let home = Home::new(dir);
    home.ensure().unwrap();
    home
}

/// A finished build `id` from `vendor` with the plugin records `plugins`,
/// which selected `core/a` as the Rust runtime provider.
fn write_build(home: &Home, id: &str, vendor: serde_json::Value, plugins: serde_json::Value) {
    write_build_with(
        home,
        id,
        vendor,
        plugins,
        serde_json::json!({"rust_runtime": {"provider": "core/a"}}),
    );
}

fn write_build_with(
    home: &Home,
    id: &str,
    vendor: serde_json::Value,
    plugins: serde_json::Value,
    capabilities: serde_json::Value,
) {
    write_build_of(home, id, vendor, plugins, capabilities, &["core/a"]);
}

/// The `vendors` rows of a build.json with only the lunar repository:
/// none for a null vendor, otherwise its row with the id `lunar`.
fn lunar_row(vendor: serde_json::Value) -> serde_json::Value {
    match vendor {
        serde_json::Value::Object(mut row) => {
            row.insert("id".into(), "lunar".into());
            serde_json::json!([row])
        }
        _ => serde_json::json!([]),
    }
}

fn write_build_of(
    home: &Home,
    id: &str,
    vendor: serde_json::Value,
    plugins: serde_json::Value,
    capabilities: serde_json::Value,
    features: &[&str],
) {
    let features: Vec<serde_json::Value> = features
        .iter()
        .map(|f| serde_json::json!({"name": f, "mode": "builtin"}))
        .collect();
    let dist = home.root().join("dist").join(id);
    fs::create_dir_all(&dist).unwrap();
    let record = serde_json::json!({
        "source": "android14-6.1",
        "kernel_release": "6.1.138-android14-11-lunar-1",
        "profile": "p",
        "unsafe": [],
        "vendors": lunar_row(vendor),
        "features": features,
        "plugins": plugins,
        "capabilities": capabilities,
    });
    fs::write(dist.join("build.json"), record.to_string()).unwrap();
    fs::write(
        dist.join("vmlinux.symvers"),
        "0x00000001\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n",
    )
    .unwrap();
}

fn scan(origin: &str, revision: &str) -> serde_json::Value {
    serde_json::json!({"lunar-rust": {"scan": {
        "schema_version": 1,
        "runtime": "core/a",
        "from": "vendor:lunar",
        "origin": origin,
        "revision": revision,
        "gates": ["unsafe"],
        "units": ["core/a"],
        "outside": [],
        "covered": 1,
        "inputs": "0".repeat(64),
        "findings": {"E-RUST": 0},
    }, "inspect": {
        "schema_version": 1,
        "origin": origin,
        "revision": revision,
        "gates": ["signature", "hooks", "slot-records", "legacy-list", "export-records"],
        "units": ["core/a", "image"],
        "counts": {
            "core/a": {"probes": 0, "signature_objects": 0, "slots": 0, "legacy_entries": 0},
            "image": {"probes": 0, "signature_objects": 0, "slots": 0, "legacy_entries": 0},
        },
        "pass": 1,
    }}})
}

#[test]
fn verify_refuses_a_locked_build_with_the_scan_record_of_a_working_tree() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("locked");
    let tree = serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v"});
    write_build(&home, "tree", tree.clone(), scan("working-tree", KEY));
    verify::load_build(&project, &home, "tree").unwrap();
    // A working tree's revision that is not a content key.
    for (id, revision) in [("no-revision", ""), ("odd-revision", "key")] {
        write_build(&home, id, tree.clone(), scan("working-tree", revision));
        let err = verify::load_build(&project, &home, id).unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!(
                "has revision {revision}, which is not the content key (a sha256) of the working tree's plugin directory"
            )),
            "{err:#}"
        );
    }
    let locked = serde_json::json!({"repo": "r", "commit": "c1", "dirty": false});
    write_build(&home, "mixed", locked, scan("working-tree", KEY));
    let err = verify::load_build(&project, &home, "mixed").unwrap_err();
    assert!(
        format!("{err:#}").contains(
            &format!("build.json records the locked vendor commit c1, but plugins.lunar-rust.scan of build.json records the plugin as working-tree {KEY}")
        ),
        "{err:#}"
    );
    write_build(&home, "bare", tree.clone(), serde_json::json!({}));
    let err = verify::load_build(&project, &home, "bare").unwrap_err();
    assert!(
        format!("{err:#}").contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    // A working tree of a vendor without a runtime provider has the
    // record that says so.
    write_build_with(
        &home,
        "plain-tree",
        tree.clone(),
        no_runtime(&["core/a"]),
        serde_json::json!({}),
    );
    verify::load_build(&project, &home, "plain-tree").unwrap();
}

/// The record of a build whose vendor has no runtime provider, of the
/// planned `features`.
fn no_runtime(features: &[&str]) -> serde_json::Value {
    serde_json::json!({"lunar": {"scan": {
        "schema_version": 1,
        "runtime": null,
        "gates": [],
        "units": [],
        "outside": features,
        "covered": 0,
        "findings": {},
    }}})
}

#[test]
fn verify_refuses_a_build_from_a_vendor_without_a_record_or_that_leaves_the_provider_out() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("provider");
    let tree = serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v"});
    let none = serde_json::json!({});
    // A C-only build of a vendor whose runtime provider was not selected:
    // its features were scanned, so verification requires the scan record.
    write_build_of(
        &home,
        "c-only",
        tree.clone(),
        none.clone(),
        none.clone(),
        &["core/b"],
    );
    let err = verify::load_build(&project, &home, "c-only").unwrap_err();
    assert!(
        format!("{err:#}").contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    // The selected provider moved outside with the other features, and a
    // record that scanned nothing.
    let mut outside = scan("working-tree", KEY);
    outside["lunar-rust"]["scan"]["units"] = serde_json::json!(["core/b"]);
    outside["lunar-rust"]["scan"]["outside"] = serde_json::json!(["core/a"]);
    let mut empty = no_runtime(&["core/a", "core/b"])["lunar"].clone();
    empty["scan"]["runtime"] = serde_json::json!("core/a");
    for (id, plugins) in [
        ("outside", outside),
        ("empty", serde_json::json!({"lunar-rust": empty})),
    ] {
        write_build_of(
            &home,
            id,
            tree.clone(),
            plugins,
            serde_json::json!({"rust_runtime": {"provider": "core/a"}}),
            &["core/a", "core/b"],
        );
        let err = verify::load_build(&project, &home, id).unwrap_err();
        assert!(
            format!("{err:#}").contains("does not list the runtime provider core/a in units"),
            "{id}: {err:#}"
        );
    }
    // The planned provider that the record names, left out of the
    // capabilities.
    write_build_with(
        &home,
        "unselected",
        tree.clone(),
        scan("working-tree", KEY),
        none,
    );
    let err = verify::load_build(&project, &home, "unselected").unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "build.json plans the runtime provider core/a that plugins.lunar-rust.scan of build.json records, but does not record it as the rust_runtime provider"
        ),
        "{err:#}"
    );
}

#[test]
fn verify_refuses_a_build_whose_vendor_and_scan_blocks_were_removed() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("stripped");
    write_build(
        &home,
        "stripped",
        serde_json::Value::Null,
        serde_json::json!({}),
    );
    let err = verify::load_build(&project, &home, "stripped").unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("build.json records core/a as the rust_runtime provider but no vendor"),
        "{err:#}"
    );
    // Without the provider too: the features name a vendor.
    write_build_with(
        &home,
        "unprovided",
        serde_json::Value::Null,
        serde_json::json!({}),
        serde_json::json!({}),
    );
    let err = verify::load_build(&project, &home, "unprovided").unwrap_err();
    assert!(
        format!("{err:#}").contains("build.json plans the features core/a but records no vendor"),
        "{err:#}"
    );
    // A build without a vendor plans no features, and loads.
    write_build_of(
        &home,
        "vendorless",
        serde_json::Value::Null,
        serde_json::json!({}),
        serde_json::json!({}),
        &[],
    );
    verify::load_build(&project, &home, "vendorless").unwrap();
    // An inspect record alone claims a passing inspection by a plugin
    // that never ran.
    let inspect = scan("working-tree", KEY)["lunar-rust"]["inspect"].clone();
    write_build_of(
        &home,
        "inspected-vendorless",
        serde_json::Value::Null,
        serde_json::json!({"lunar-rust": {"inspect": inspect}}),
        serde_json::json!({}),
        &[],
    );
    let err = verify::load_build(&project, &home, "inspected-vendorless").unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "build.json has an inspect record of plugin lunar-rust but no vendor and no scan record"
        ),
        "{err:#}"
    );
    // Features that cannot be read are no proof that none was planned.
    let file = home.root().join("dist/vendorless/build.json");
    let text = fs::read_to_string(&file).unwrap();
    for (id, features, problem) in [
        (
            "nameless",
            serde_json::json!([{}]),
            "features[0] of build.json has no name",
        ),
        (
            "unnamed",
            serde_json::json!([{"name": 1, "mode": "builtin"}]),
            "features[0] of build.json has no name",
        ),
        (
            "not-a-list",
            serde_json::json!({"core/a": "builtin"}),
            "features of build.json is not a list",
        ),
    ] {
        let mut record: serde_json::Value = serde_json::from_str(&text).unwrap();
        record["features"] = features;
        let dist = home.root().join("dist").join(id);
        fs::create_dir_all(&dist).unwrap();
        fs::write(dist.join("build.json"), record.to_string()).unwrap();
        fs::copy(
            file.with_file_name("vmlinux.symvers"),
            dist.join("vmlinux.symvers"),
        )
        .unwrap();
        let err = verify::load_build(&project, &home, id).unwrap_err();
        assert!(format!("{err:#}").contains(problem), "{id}: {err:#}");
    }
}

#[test]
fn verify_refuses_a_build_that_plans_a_feature_twice() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("twice");
    let tree = serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v"});
    let locked = serde_json::json!({"repo": "r", "commit": "c1", "dirty": false});
    for (id, vendor, origin, revision) in [
        ("twice-tree", tree, "working-tree", KEY),
        ("twice-locked", locked, "locked", "c1"),
    ] {
        write_build(&home, id, vendor, scan(origin, revision));
        // core/a planned again in another mode: one scan unit would cover
        // both while the build records two modes.
        let file = home.root().join("dist").join(id).join("build.json");
        let mut record: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        record["features"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": "core/a", "mode": "module"}));
        fs::write(&file, record.to_string()).unwrap();
        let err = verify::load_build(&project, &home, id).unwrap_err();
        assert!(
            format!("{err:#}").contains("features[1] of build.json repeats core/a"),
            "{id}: {err:#}"
        );
    }
}

#[test]
fn verify_refuses_a_working_tree_record_relabelled_as_locked() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("relabelled");
    // A working tree's record given the commit it was based on, with the
    // scan block's origin and revision to match: dirty and path remain.
    let vendor =
        serde_json::json!({"repo": "r", "commit": "c1", "dirty": true, "path": "/v", "head": "c1"});
    write_build(&home, "relabelled", vendor, scan("locked", "c1"));
    let err = verify::load_build(&project, &home, "relabelled").unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "build.json records the locked vendor commit c1, but its vendor record also sets dirty"
        ),
        "{err:#}"
    );
}

#[test]
fn verify_refuses_a_build_that_records_it_stopped_before_compiling() {
    let project = Project::load(&fixture_project()).unwrap();
    let home = home("stopped");
    // A finished build directory, Image and symvers present, whose
    // build.json claims it stopped after configure: the inspect record
    // that a stopped build may leave out is missing.
    let tree = serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v"});
    let mut plugins = scan("working-tree", KEY);
    plugins["lunar-rust"]
        .as_object_mut()
        .unwrap()
        .remove("inspect");
    write_build(&home, "stopped", tree, plugins);
    let dist = home.root().join("dist/stopped");
    fs::write(
        dist.join("Image"),
        b"Linux version 6.1.138-android14-11-lunar-1",
    )
    .unwrap();
    let file = dist.join("build.json");
    let mut record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    record["until"] = serde_json::json!("configure");
    fs::write(&file, record.to_string()).unwrap();
    let err = verify::load_build(&project, &home, "stopped").unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "records a build that stopped before anything was compiled (until \"configure\"); it is not a finished build"
        ),
        "{err:#}"
    );
}
