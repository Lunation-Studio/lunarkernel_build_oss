// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::kmi::scan::tests::{FEATURE, PLUGIN, feature, runtime_vendor, toy, write};
use crate::kmi::scan::{KERNEL_IMPORTS_GATE, SCAN_GATES};
use crate::plugin::gates::Gate;

/// The content key of a working tree's plugin directory.
const KEY: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

fn scratch(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("lunar-scan-record-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    root
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

/// A record of the units `units` and `outside` with the five gates, from
/// `origin` at `revision`.
fn record(units: &[&str], outside: &[&str], origin: &str, revision: &str) -> ScanRecord {
    let gates: Vec<String> = SCAN_GATES.iter().map(|g| g.to_string()).collect();
    ScanRecord {
        schema_version: RECORD_SCHEMA_VERSION,
        runtime: Some("rust/lunar".to_string()),
        from: Some("vendor:lunar".to_string()),
        origin: Some(origin.to_string()),
        revision: Some(revision.to_string()),
        covered: (units.len() * gates.len()) as u64,
        gates,
        units: units.iter().map(|s| s.to_string()).collect(),
        outside: outside.iter().map(|s| s.to_string()).collect(),
        inputs: Some("0".repeat(64)),
        findings: ["E-RUST", "W-CORE-FFI", "W-LUNAR-PREFIX", "W-RUST-ORDER"]
            .into_iter()
            .map(|code| (code.to_string(), 0))
            .collect(),
    }
}

fn locked(commit: &str) -> BuiltVendor {
    BuiltVendor {
        commit: Some(commit.to_string()),
        others: Vec::new(),
    }
}

fn working_tree() -> BuiltVendor {
    BuiltVendor {
        commit: None,
        others: Vec::new(),
    }
}

#[test]
fn a_record_lists_the_units_gates_and_findings_of_the_scan() {
    let root = scratch("of");
    runtime_vendor(&root);
    feature(&root, "core/o", FEATURE);
    write(&root, "core/o/main.rs", "fn a() {}\nORDER_FINDING\n");
    let ids = ["core/o", "rust/lunar"];
    let scanned = toy(&root, &ids).unwrap();
    let units = set(&ids);
    let record = ScanRecord::of(
        Some("rust/lunar"),
        &units,
        &set(&[]),
        scanned.output(),
        Some(KEY.into()),
    );
    assert_eq!(record.origin.as_deref(), Some(WORKING_TREE));
    assert_eq!(record.revision.as_deref(), Some(KEY));
    assert_eq!(record.from.as_deref(), Some("vendor:lunar"));
    assert_eq!(record.gates, SCAN_GATES);
    assert_eq!(record.covered, 10);
    assert_eq!(
        record.findings,
        BTreeMap::from([
            ("E-RUST".to_string(), 0),
            ("W-CORE-FFI".to_string(), 0),
            ("W-LUNAR-PREFIX".to_string(), 0),
            ("W-RUST-ORDER".to_string(), 1),
        ])
    );
    assert_eq!(
        record.inputs.as_deref(),
        Some(scanned.output().unwrap().digest.as_str())
    );
    assert!(
        record_problems(
            "lunar-rust",
            &record,
            &units,
            Some("rust/lunar"),
            &working_tree()
        )
        .is_empty()
    );
    // Without a runtime: only the features outside, and runtime null.
    let c_only = set(&["core/o"]);
    let none = ScanRecord::of(None, &set(&[]), &c_only, None, None);
    let text = serde_json::to_string(&none).unwrap();
    assert_eq!(
        text,
        r#"{"schema_version":1,"runtime":null,"gates":[],"units":[],"outside":["core/o"],"covered":0,"findings":{}}"#
    );
    assert!(record_problems(NO_RUNTIME_KEY, &none, &c_only, None, &locked("c")).is_empty());
    // The runtime key is required.
    let without = text.replace(r#""runtime":null,"#, "");
    let err = serde_json::from_str::<ScanRecord>(&without).unwrap_err();
    assert!(err.to_string().contains("missing field `runtime`"), "{err}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_record_must_add_up_and_agree_with_the_vendor_record() {
    let features = set(&["a", "b"]);
    let good = record(&["a"], &["b"], LOCKED, "c1");
    assert!(record_problems("p", &good, &features, None, &locked("c1")).is_empty());
    type Edit = fn(&mut ScanRecord);
    let cases: &[(Edit, &str)] = &[
        (
            |r| r.covered = 4,
            "says covered 4, but 1 units times 5 gates are 5",
        ),
        (
            |r| r.outside.clear(),
            "lists neither in units nor outside the planned feature b",
        ),
        (
            |r| r.outside.push("z".into()),
            "lists z, which the build did not plan",
        ),
        (
            |r| r.outside.push("a".into()),
            "lists a both in units and outside",
        ),
        (|r| r.units.push("a".into()), "lists a feature twice"),
        (|r| r.revision = None, "has units but no revision"),
        (
            |r| r.revision = Some("c2".into()),
            "records the plugin as locked c2",
        ),
        (
            |r| r.origin = Some(WORKING_TREE.into()),
            "build.json records the locked vendor commit c1, but plugins.p.scan of build.json records the plugin as working-tree c1",
        ),
        (|r| r.schema_version = 2, "has schema_version 2"),
        // A gate listed twice, which would make covered add up.
        (
            |r| {
                r.gates.push(KERNEL_IMPORTS_GATE.into());
                r.covered = 6;
            },
            "lists a gate twice",
        ),
        (
            |r| r.inputs = Some(String::new()),
            "has inputs , which is not the sha256 of the copied input",
        ),
        (
            |r| r.inputs = Some("0".into()),
            "has inputs 0, which is not the sha256",
        ),
        (
            |r| r.inputs = Some("A".repeat(64)),
            "which is not the sha256",
        ),
        (
            |r| {
                r.findings.insert("E-NOPE".into(), 0);
            },
            "counts findings of E-NOPE, which is no code of lunar",
        ),
    ];
    for (edit, expected) in cases {
        let mut changed = good.clone();
        edit(&mut changed);
        let found = record_problems("p", &changed, &features, None, &locked("c1")).join("\n");
        assert!(found.contains(expected), "{expected}: {found}");
    }
    // Without units nothing else may be set.
    let mut empty = ScanRecord::of(Some("rust/lunar"), &set(&[]), &features, None, None);
    assert!(record_problems("p", &empty, &features, None, &locked("c1")).is_empty());
    empty.gates.push(KERNEL_IMPORTS_GATE.into());
    let found = record_problems("p", &empty, &features, None, &locked("c1")).join("\n");
    assert!(found.contains("has no units but sets gates"), "{found}");
    // A working tree: the record says so, and the vendor is dirty.
    let tree = record(&["a"], &["b"], WORKING_TREE, KEY);
    assert!(record_problems("p", &tree, &features, None, &working_tree()).is_empty());
    let found = record_problems("p", &good, &features, None, &working_tree()).join("\n");
    assert!(
        found.contains("records a vendor working tree, but"),
        "{found}"
    );
    // Its revision is the content key of the plugin directory.
    for revision in [
        "",
        "key",
        &KEY[1..],
        &KEY.to_uppercase(),
        &format!("{KEY}0"),
    ] {
        let mut odd = tree.clone();
        odd.revision = Some(revision.to_string());
        let found = record_problems("p", &odd, &features, None, &working_tree()).join("\n");
        assert!(
            found.contains(&format!(
                "has revision {revision}, which is not the content key (a sha256) of the working tree's plugin directory"
            )),
            "{revision}: {found}"
        );
    }
}

#[test]
fn a_record_keeps_the_runtime_provider_in_its_units() {
    let features = set(&["core/a", "rust/lunar"]);
    let tree = working_tree();
    let found = |name: &str, record: &ScanRecord, provider: Option<&str>| {
        record_problems(name, record, &features, provider, &tree).join("\n")
    };
    let good = record(&["core/a", "rust/lunar"], &[], WORKING_TREE, KEY);
    assert_eq!(found("lunar-rust", &good, Some("rust/lunar")), "");
    // The planned provider that the record names, left out of the
    // capabilities: lunar records it for every build that plans it.
    let unselected = found("lunar-rust", &good, None);
    assert!(
        unselected.contains(
            "build.json plans the runtime provider rust/lunar that plugins.lunar-rust.scan of build.json records, but does not record it as the rust_runtime provider"
        ),
        "{unselected}"
    );
    // A provider that the build did not plan has no capability.
    let unplanned = record(&["core/a"], &[], WORKING_TREE, KEY);
    assert_eq!(
        record_problems("lunar-rust", &unplanned, &set(&["core/a"]), None, &tree).join("\n"),
        ""
    );
    // The provider outside the scope, with or without the other features,
    // selected or only planned: a build scans the provider.
    let moved = record(&["core/a"], &["rust/lunar"], WORKING_TREE, KEY);
    let none = ScanRecord::of(Some("rust/lunar"), &set(&[]), &features, None, None);
    for (record, provider) in [
        (&moved, Some("rust/lunar")),
        (&moved, None),
        (&none, Some("rust/lunar")),
        (&none, None),
    ] {
        let found = found("lunar-rust", record, provider);
        assert!(
            found.contains(
                "does not list the runtime provider rust/lunar in units; the provider is always in the runtime's scope"
            ),
            "{record:?} {provider:?}: {found}"
        );
    }
    // A selected provider that the record does not name.
    let found_other = found("lunar-rust", &good, Some("rust/other"));
    assert!(
        found_other.contains(
            "build.json records rust/other as the rust_runtime provider, but plugins.lunar-rust.scan of build.json records rust/lunar"
        ),
        "{found_other}"
    );
    // A record of a vendor without a runtime provider: under lunar's key,
    // with no units and no selected provider.
    let c_only = ScanRecord::of(None, &set(&[]), &features, None, None);
    assert_eq!(found(NO_RUNTIME_KEY, &c_only, None), "");
    let elsewhere = found("lunar-rust", &c_only, None);
    assert!(
        elsewhere.contains("records no runtime provider, but lunar writes the record of a vendor without one as plugins.lunar.scan"),
        "{elsewhere}"
    );
    let selected = found(NO_RUNTIME_KEY, &c_only, Some("rust/lunar"));
    assert!(
        selected.contains(
            "build.json records rust/lunar as the rust_runtime provider, but plugins.lunar.scan of build.json records a vendor without a runtime provider"
        ),
        "{selected}"
    );
    let mut scanned = good.clone();
    scanned.runtime = None;
    let units = found(NO_RUNTIME_KEY, &scanned, None);
    assert!(
        units.contains("has units but records no runtime provider"),
        "{units}"
    );
}

#[test]
fn a_vendor_record_is_locked_or_a_working_tree_never_both() {
    let vendor =
        |value: serde_json::Value| built_vendor(&serde_json::json!({ "vendors": rows(value) }));
    // What lunar writes.
    let locked = vendor(
        serde_json::json!({"repo": "r", "commit": "c1", "dirty": false, "path": null, "head": null}),
    );
    assert_eq!(locked.unwrap().unwrap().commit.as_deref(), Some("c1"));
    let tree = vendor(
        serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v", "head": "h"}),
    );
    assert_eq!(tree.unwrap().unwrap().commit, None);
    assert!(vendor(serde_json::Value::Null).unwrap().is_none());
    assert!(built_vendor(&serde_json::json!({})).unwrap().is_none());
    // A locked commit with what only a working tree has.
    for (value, field) in [
        (serde_json::json!({"commit": "c1", "dirty": true}), "dirty"),
        (serde_json::json!({"commit": "c1"}), "dirty"),
        (
            serde_json::json!({"commit": "c1", "dirty": false, "path": "/v"}),
            "path",
        ),
        (
            serde_json::json!({"commit": "c1", "dirty": false, "head": "c0"}),
            "head",
        ),
    ] {
        let found = vendor(value.clone()).err().expect("refused");
        assert!(
            found.contains(&format!(
                "build.json records the locked vendor commit c1, but its vendor record also sets {field}"
            )),
            "{value}: {found}"
        );
    }
    // No commit, but not a working tree; a commit that is not one.
    for value in [
        serde_json::json!({"commit": null, "dirty": false, "path": "/v"}),
        serde_json::json!({"commit": null, "dirty": true}),
        serde_json::json!({"dirty": true, "path": null}),
    ] {
        let found = vendor(value.clone()).err().expect("refused");
        assert!(
            found.contains("records a vendor without a commit, but not as a working tree"),
            "{value}: {found}"
        );
    }
    let found = vendor(serde_json::json!({"commit": "", "dirty": false}))
        .err()
        .expect("refused");
    assert!(found.contains("which is not a commit"), "{found}");
}

/// The fixture project with the `lunar` vendor's clone at `clone`.
fn project_with_clone(clone: &Path) -> Project {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project");
    let mut project = Project::load(&fixture).unwrap();
    for entry in &mut project.config.vendors {
        if entry.id == crate::config::LUNAR_VENDOR {
            entry.local = clone.display().to_string();
        }
    }
    project
}

fn git(dir: &Path, args: &[&str]) -> String {
    git::run_in(&std::env::temp_dir(), dir, args).unwrap()
}

fn commit_all(dir: &Path) -> String {
    git(dir, &["add", "-A"]);
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "t",
        ],
    );
    git(dir, &["rev-parse", "HEAD"]).trim().to_string()
}

/// The inspect gates of the fixture plugin.
fn inspect_gates() -> Vec<Gate> {
    crate::plugin::inspect::tests::lunar_gates()
}

/// The inspect record of a build whose scan record is `scan`: its units
/// and the image, inspected with the fixture plugin's gates.
fn inspect_record(scan: &ScanRecord) -> crate::plugin::inspect_record::InspectRecord {
    use crate::plugin::inspect_record::{IMAGE, InspectCounts, InspectRecord, Inspected};
    InspectRecord::of(
        scan,
        &inspect_gates(),
        Inspected {
            counts: scan
                .units
                .iter()
                .map(String::as_str)
                .chain([IMAGE])
                .map(|u| (u.to_string(), InspectCounts::default()))
                .collect(),
            contributors: BTreeSet::new(),
        },
    )
}

/// build.json of a build from vendor `vendor` that planned `features`, with
/// the plugin records `plugins`; a scan record with units gets the inspect
/// record of a build that inspected them, unless `plugins` has one.
fn build_json(
    vendor: serde_json::Value,
    features: &[&str],
    mut plugins: serde_json::Value,
) -> serde_json::Value {
    for stages in plugins
        .as_object_mut()
        .into_iter()
        .flat_map(|p| p.values_mut())
    {
        if stages
            .get(crate::plugin::inspect_record::RECORD_KEY)
            .is_none()
            && let Ok(scan) = ScanRecord::deserialize(&stages[RECORD_KEY])
            && !scan.units.is_empty()
        {
            stages[crate::plugin::inspect_record::RECORD_KEY] =
                serde_json::to_value(inspect_record(&scan)).unwrap();
        }
    }
    let features: Vec<serde_json::Value> = features
        .iter()
        .map(|f| serde_json::json!({"name": f, "mode": "builtin"}))
        .collect();
    // lunar records the runtime provider of a build that plans it.
    let capabilities = match features.iter().find(|f| f["name"] == "rust/lunar") {
        Some(_) => serde_json::json!({"rust_runtime": {"provider": "rust/lunar"}}),
        None => serde_json::json!({}),
    };
    serde_json::json!({"vendors": rows(vendor), "features": features, "plugins": plugins, "capabilities": capabilities})
}

/// The `vendors` of build.json with the row `vendor` of lunar's
/// repository; none for `null`.
fn rows(vendor: serde_json::Value) -> serde_json::Value {
    match vendor {
        serde_json::Value::Object(mut row) => {
            row.insert("id".to_string(), "lunar".into());
            serde_json::json!([row])
        }
        serde_json::Value::Null => serde_json::json!([]),
        other => other,
    }
}

fn message(err: &anyhow::Error) -> String {
    format!("{err:#}")
}

#[test]
fn a_locked_build_is_checked_against_the_vendor_clone_at_its_commit() {
    let clone = scratch("clone");
    let home = Home::new(scratch("home"));
    home.ensure().unwrap();
    runtime_vendor(&clone);
    feature(&clone, "core/a", FEATURE);
    // A vendor outside the runtime's scope.
    write(
        &clone,
        "oems/x/vendor.toml",
        "schema = 1\nid = \"lunar-x\"\nname = \"x\"\nnamespace = \"oems/x\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    );
    let text = fs::read_to_string(clone.join("vendor.toml")).unwrap();
    fs::write(
        clone.join("vendor.toml"),
        text.replace("plugins = ", "members = [\"oems/x\"]\nplugins = "),
    )
    .unwrap();
    feature(&clone, "oems/x/c", FEATURE);
    git(&clone, &["init", "-q"]);
    let commit = commit_all(&clone);
    let project = project_with_clone(&clone);
    let features = ["core/a", "oems/x/c", "rust/lunar"];
    let vendor = serde_json::json!({"repo": "r", "commit": commit, "dirty": false});
    let good = record(&["core/a", "rust/lunar"], &["oems/x/c"], LOCKED, &commit);
    let with = |record: &ScanRecord| {
        build_json(
            vendor.clone(),
            &features,
            serde_json::json!({"lunar-rust": {"scan": record}}),
        )
    };
    check(&project, &home, &with(&good)).unwrap();
    // Guards: a build whose scan record has units but no inspect record,
    // and one whose inspect record lists the gates otherwise than the
    // plugin.toml of the commit, are refused.
    let mut without = with(&good);
    without["plugins"]["lunar-rust"]
        .as_object_mut()
        .unwrap()
        .remove(crate::plugin::inspect_record::RECORD_KEY);
    let err = check(&project, &home, &without).unwrap_err();
    assert!(
        message(&err).contains("with units but no inspect record"),
        "{err:#}"
    );
    let mut shorter = with(&good);
    let gates =
        &mut shorter["plugins"]["lunar-rust"][crate::plugin::inspect_record::RECORD_KEY]["gates"];
    gates.as_array_mut().unwrap().swap(0, 1);
    let err = check(&project, &home, &shorter).unwrap_err();
    assert!(
        message(&err).contains("records the inspect gates [hooks, signature, slot-records, legacy-list, export-records], but plugin lunar-rust of vendor commit"),
        "{err:#}"
    );
    // A build whose lunar judged four inspect gates, without export-records,
    // is built again.
    let mut four = with(&good);
    four["plugins"]["lunar-rust"][crate::plugin::inspect_record::RECORD_KEY]["gates"]
        .as_array_mut()
        .unwrap()
        .retain(|gate| gate != "export-records");
    let err = check(&project, &home, &four).unwrap_err();
    assert!(
        message(&err).contains(
            "records the inspect gates [signature, hooks, slot-records, legacy-list], but"
        ),
        "{err:#}"
    );
    // A build without a vendor has nothing to check.
    check(&project, &home, &serde_json::json!({"vendors": []})).unwrap();
    // A shorter list of gates than the plugin.toml of the commit.
    let mut short = good.clone();
    short.gates.retain(|g| g != KERNEL_IMPORTS_GATE);
    short.covered = 8;
    let err = check(&project, &home, &with(&short)).unwrap_err();
    assert!(
        message(&err).contains(
            "records the gates [macro-style, unsafe, rust-order, lunar-prefix], but plugin lunar-rust of vendor commit"
        ),
        "{err:#}"
    );
    // A feature moved out of the scope.
    let moved = record(&["rust/lunar"], &["core/a", "oems/x/c"], LOCKED, &commit);
    let err = check(&project, &home, &with(&moved)).unwrap_err();
    assert!(
        message(&err).contains("records the units [rust/lunar], but vendor commit"),
        "{err:#}"
    );
    // The findings must count every code of the gates at the commit, and
    // no other.
    let mut uncounted = good.clone();
    uncounted.findings.remove("W-CORE-FFI");
    let err = check(&project, &home, &with(&uncounted)).unwrap_err();
    assert!(
        message(&err).contains(
            "counts the findings of [E-RUST, W-LUNAR-PREFIX, W-RUST-ORDER], but the gates of plugin lunar-rust of vendor commit"
        ),
        "{err:#}"
    );
    let mut undeclared = good.clone();
    undeclared.findings.insert("W-ALLOW-UNUSED".into(), 1);
    let err = check(&project, &home, &with(&undeclared)).unwrap_err();
    assert!(
        message(&err).contains("have the codes [E-RUST, W-CORE-FFI, W-LUNAR-PREFIX, W-RUST-ORDER]"),
        "{err:#}"
    );
    // The locked vendor record with a working-tree block.
    let tree = record(&["core/a", "rust/lunar"], &["oems/x/c"], WORKING_TREE, KEY);
    let err = check(&project, &home, &with(&tree)).unwrap_err();
    assert!(
        message(&err).contains(&format!("records the plugin as working-tree {KEY}")),
        "{err:#}"
    );
    // No block, a block of another plugin, two blocks.
    let none = build_json(vendor.clone(), &features, serde_json::json!({}));
    let err = check(&project, &home, &none).unwrap_err();
    assert!(
        message(&err).contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    // The record of a vendor without a runtime provider, for a commit
    // that has one.
    let c_only = ScanRecord::of(None, &set(&[]), &set(&features), None, None);
    let mut claimed = build_json(
        vendor.clone(),
        &features,
        serde_json::json!({"lunar": {"scan": c_only}}),
    );
    // Without the provider in capabilities, as such a build would have it.
    claimed["capabilities"] = serde_json::json!({});
    let err = check(&project, &home, &claimed).unwrap_err();
    assert!(
        message(&err).contains(
            "plugins.lunar.scan of build.json records none as the runtime provider, but rust/lunar of vendor commit"
        ),
        "{err:#}"
    );
    let other = build_json(
        vendor.clone(),
        &features,
        serde_json::json!({"other": {"scan": good}}),
    );
    let err = check(&project, &home, &other).unwrap_err();
    assert!(
        message(&err).contains("has the scan record of plugin other"),
        "{err:#}"
    );
    let two = build_json(
        vendor.clone(),
        &features,
        serde_json::json!({"lunar-rust": {"scan": good}, "other": {"scan": good}}),
    );
    let err = check(&project, &home, &two).unwrap_err();
    assert!(
        message(&err).contains("a scan record of each of the plugins"),
        "{err:#}"
    );
    // An unknown field.
    let mut value = serde_json::to_value(&good).unwrap();
    value["later"] = serde_json::json!(true);
    let odd = build_json(
        vendor.clone(),
        &features,
        serde_json::json!({"lunar-rust": {"scan": value}}),
    );
    let err = check(&project, &home, &odd).unwrap_err();
    assert!(message(&err).contains("cannot be read"), "{err:#}");
    // A commit the clone does not have.
    let gone = "0".repeat(40);
    let missing = build_json(
        serde_json::json!({"repo": "r", "commit": gone, "dirty": false}),
        &features,
        serde_json::json!({"lunar-rust": {"scan": record(&["core/a", "rust/lunar"], &["oems/x/c"], LOCKED, &gone)}}),
    );
    let err = check(&project, &home, &missing).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "vendor.commit_missing",
        "{err:#}"
    );
    // A locked commit with the path of a working tree, whatever the record.
    let both = build_json(
        serde_json::json!({"repo": "r", "commit": commit, "dirty": false, "path": "/v"}),
        &features,
        serde_json::json!({"lunar-rust": {"scan": good}}),
    );
    let err = check(&project, &home, &both).unwrap_err();
    assert!(
        message(&err).contains("but its vendor record also sets path"),
        "{err:#}"
    );
    // A working tree: the record is trusted, but it must be there.
    let tree_vendor = serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v"});
    check(
        &project,
        &home,
        &build_json(
            tree_vendor.clone(),
            &features,
            serde_json::json!({"lunar-rust": {"scan": tree}}),
        ),
    )
    .unwrap();
    // Without the record, whether the build selected the provider or not:
    // a C-only profile of a vendor with a runtime provider is scanned too.
    let mut bare = build_json(tree_vendor.clone(), &features, serde_json::json!({}));
    for capabilities in [
        serde_json::json!({"rust_runtime": {"provider": "rust/lunar"}}),
        serde_json::json!({}),
    ] {
        bare["capabilities"] = capabilities;
        let err = check(&project, &home, &bare).unwrap_err();
        assert!(
            message(&err).contains("build.json records a vendor but no scan record"),
            "{err:#}"
        );
    }
    let c_only_features = ["core/a", "oems/x/c"];
    let c_only = build_json(
        tree_vendor.clone(),
        &c_only_features,
        serde_json::json!({"lunar-rust": {"scan": record(&["core/a"], &["oems/x/c"], WORKING_TREE, KEY)}}),
    );
    check(&project, &home, &c_only).unwrap();
    let mut stripped = c_only.clone();
    stripped["plugins"] = serde_json::json!({});
    let err = check(&project, &home, &stripped).unwrap_err();
    assert!(
        message(&err).contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    // A working tree's record that puts the selected provider outside the
    // scope, or scans nothing at all.
    let mut selected = build_json(
        tree_vendor.clone(),
        &features,
        serde_json::json!({"lunar-rust": {"scan": record(&["core/a"], &["oems/x/c", "rust/lunar"], WORKING_TREE, KEY)}}),
    );
    selected["capabilities"] = serde_json::json!({"rust_runtime": {"provider": "rust/lunar"}});
    let err = check(&project, &home, &selected).unwrap_err();
    assert!(
        message(&err).contains("does not list the runtime provider rust/lunar in units"),
        "{err:#}"
    );
    selected["plugins"] = serde_json::json!({"lunar-rust": {"scan": ScanRecord::of(Some("rust/lunar"), &set(&[]), &set(&features), None, None)}});
    let err = check(&project, &home, &selected).unwrap_err();
    assert!(
        message(&err).contains("does not list the runtime provider rust/lunar in units"),
        "{err:#}"
    );
    // A working tree of a vendor without a runtime provider has the
    // record that says so.
    let plain = build_json(
        tree_vendor.clone(),
        &c_only_features,
        serde_json::json!({"lunar": {"scan": ScanRecord::of(None, &set(&[]), &set(&c_only_features), None, None)}}),
    );
    check(&project, &home, &plain).unwrap();
    // A tree whose scan record names a working tree block under a locked
    // vendor is checked as such: the contradiction of the vendor record
    // comes first.
    let mut contradicted = tree_vendor.clone();
    contradicted["commit"] = serde_json::json!(commit);
    let err = check(
        &project,
        &home,
        &build_json(
            contradicted,
            &features,
            serde_json::json!({"lunar-rust": {"scan": tree}}),
        ),
    )
    .unwrap_err();
    assert!(
        message(&err).contains(&format!(
            "build.json records the locked vendor commit {commit}, but its vendor record also sets dirty"
        )),
        "{err:#}"
    );
    // A commit without a runtime provider has the record that says so,
    // and no other.
    fs::write(clone.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    let plain = commit_all(&clone);
    let plain_vendor = serde_json::json!({"repo": "r", "commit": plain, "dirty": false});
    let no_runtime = ScanRecord::of(None, &set(&[]), &set(&c_only_features), None, None);
    check(
        &project,
        &home,
        &build_json(
            plain_vendor.clone(),
            &c_only_features,
            serde_json::json!({"lunar": {"scan": no_runtime}}),
        ),
    )
    .unwrap();
    let err = check(
        &project,
        &home,
        &build_json(
            plain_vendor.clone(),
            &c_only_features,
            serde_json::json!({}),
        ),
    )
    .unwrap_err();
    assert!(
        message(&err).contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    let claimed = ScanRecord::of(
        Some("rust/lunar"),
        &set(&[]),
        &set(&c_only_features),
        None,
        None,
    );
    let err = check(
        &project,
        &home,
        &build_json(
            plain_vendor,
            &c_only_features,
            serde_json::json!({"lunar-rust": {"scan": claimed}}),
        ),
    )
    .unwrap_err();
    assert!(
        message(&err).contains(
            "records rust/lunar as the runtime provider, but no feature of vendor commit"
        ),
        "{err:#}"
    );
    let _ = fs::remove_dir_all(&clone);
    let _ = fs::remove_dir_all(home.root());
}

/// lunar's repository, acme (a repository with features whose root vendor
/// requires lunar's and whose member requires acme alone) and plug (a
/// vendor without features), each committed to its clone, in a project
/// whose lunar.lock locks acme and plug at those commits.
struct TwoRepositories {
    clone: PathBuf,
    acme: PathBuf,
    plug: PathBuf,
    root: PathBuf,
    home: Home,
    project: Project,
    acme_url: String,
    plug_url: String,
    commit: String,
    acme_commit: String,
    plug_commit: String,
}

impl TwoRepositories {
    fn new(name: &str) -> TwoRepositories {
        let clone = scratch(&format!("clone-{name}"));
        let acme = scratch(&format!("acme-{name}"));
        let home = Home::new(scratch(&format!("home-{name}")));
        home.ensure().unwrap();
        runtime_vendor(&clone);
        feature(&clone, "core/a", FEATURE);
        git(&clone, &["init", "-q"]);
        let commit = commit_all(&clone);
        write(
            &acme,
            "vendor.toml",
            "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"private\"\nbranches = [\"*\"]\nmembers = [\"acme/oem\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
        );
        write(
            &acme,
            "acme/oem/vendor.toml",
            "schema = 1\nid = \"acme-oem\"\nname = \"Acme OEM\"\nnamespace = \"acme/oem\"\nvisibility = \"private\"\nbranches = [\"*\"]\nrequires = [\"acme\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
        );
        feature(&acme, "acme/drv/x", FEATURE);
        feature(&acme, "acme/oem/z", FEATURE);
        git(&acme, &["init", "-q"]);
        let acme_commit = commit_all(&acme);
        // A vendor without features: its root vendor.toml sets no namespace.
        let plug = scratch(&format!("plug-{name}"));
        write(
            &plug,
            "vendor.toml",
            "schema = 1\nid = \"plug\"\nname = \"Plug\"\nvisibility = \"public\"\n\n[license]\nspdx = \"Apache-2.0\"\n",
        );
        git(&plug, &["init", "-q"]);
        let plug_commit = commit_all(&plug);
        let mut project = project_with_clone(&clone);
        let acme_url = "https://git.example.com/acme".to_string();
        let plug_url = "https://git.example.com/plug".to_string();
        for (id, url, local) in [("acme", &acme_url, &acme), ("plug", &plug_url, &plug)] {
            project.config.vendors.push(crate::config::VendorEntry {
                id: id.to_string(),
                url: url.clone(),
                local: local.display().to_string(),
                reference: None,
                tag: None,
            });
        }
        let root = scratch(&format!("root-{name}"));
        fs::create_dir_all(&root).unwrap();
        // The fixture's trust.toml, which gives lunar's URL
        // `features = true`, gives acme's the same.
        let trust = fs::read_to_string(project.root.join("trust.toml")).unwrap();
        let acme_trust = r#"trusted = [
  {
    features = true,
    url = "git.example.com/acme",
  },

"#;
        assert!(trust.contains("trusted = [\n"));
        fs::write(
            root.join("trust.toml"),
            trust.replacen("trusted = [\n", acme_trust, 1),
        )
        .unwrap();
        let lock = crate::config::lock::Lock::load(&project.root).unwrap();
        project.root = root.clone();
        let two = TwoRepositories {
            clone,
            acme,
            plug,
            root,
            home,
            project,
            acme_url,
            plug_url,
            commit,
            acme_commit,
            plug_commit,
        };
        two.lock(lock, &two.acme_commit.clone());
        two
    }

    /// Writes lunar.lock `lock` with acme locked at `acme_commit` and plug
    /// at its commit.
    fn lock(&self, mut lock: crate::config::lock::Lock, acme_commit: &str) {
        let rows = [
            ("acme", &self.acme_url, acme_commit),
            ("plug", &self.plug_url, self.plug_commit.as_str()),
        ];
        for (id, url, commit) in rows {
            lock.set_vendor(crate::config::lock::LockedVendor {
                id: id.to_string(),
                url: url.clone(),
                commit: commit.to_string(),
                from: crate::config::lock::FROM_PROJECT.to_string(),
                branch: None,
                reference: None,
                tag: None,
            });
        }
        fs::write(
            crate::config::lock::Lock::path(&self.root),
            lock.to_toml().unwrap(),
        )
        .unwrap();
    }

    /// The `vendors` of build.json: lunar's row locked, then `others`.
    fn rows(&self, others: &[serde_json::Value]) -> serde_json::Value {
        let mut rows = vec![
            serde_json::json!({"id": "lunar", "repo": "r", "commit": self.commit, "dirty": false}),
        ];
        rows.extend(others.iter().cloned());
        serde_json::Value::Array(rows)
    }

    /// acme's row locked at `commit`.
    fn acme_at(&self, commit: &str) -> serde_json::Value {
        serde_json::json!({"id": "acme", "repo": self.acme_url, "commit": commit, "dirty": false})
    }

    fn locked_acme(&self) -> serde_json::Value {
        self.acme_at(&self.acme_commit)
    }

    /// acme's row read from a working tree.
    fn acme_tree(&self) -> serde_json::Value {
        serde_json::json!({"id": "acme", "repo": self.acme_url, "path": "/work/acme", "dirty": true})
    }

    /// Gives acme the URL `url` in lunar.toml and lunar.lock.
    fn move_acme(&mut self, url: &str) {
        self.acme_url = url.to_string();
        for entry in &mut self.project.config.vendors {
            if entry.id == "acme" {
                entry.url = url.to_string();
            }
        }
        let lock = crate::config::lock::Lock::load(&self.root).unwrap();
        self.lock(lock, &self.acme_commit.clone());
    }

    fn check(&self, build: &serde_json::Value) -> Result<()> {
        check(&self.project, &self.home, build)
    }
}

impl Drop for TwoRepositories {
    fn drop(&mut self) {
        for dir in [&self.clone, &self.acme, &self.plug, &self.root] {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// The planned features of the two repositories.
const TWO_FEATURES: [&str; 4] = ["acme/drv/x", "acme/oem/z", "core/a", "rust/lunar"];

/// build.json of a build of `rows` that planned the features of the two
/// repositories, each with its repository, with the scan record `record`.
fn two_build(rows: serde_json::Value, record: &ScanRecord) -> serde_json::Value {
    let mut build = build_json(
        rows,
        &TWO_FEATURES,
        serde_json::json!({"lunar-rust": {"scan": record}}),
    );
    for feature in build["features"].as_array_mut().unwrap() {
        let name = feature["name"].as_str().unwrap();
        let repository = if name.starts_with("acme/") {
            "acme"
        } else {
            "lunar"
        };
        feature["repository"] = repository.into();
    }
    build
}

#[test]
fn a_locked_build_of_two_repositories_is_checked_at_the_commit_of_each() {
    let two = TwoRepositories::new("two");
    let (project, home) = (&two.project, &two.home);
    let (commit, acme_commit, plug_commit) = (&two.commit, &two.acme_commit, &two.plug_commit);
    let (acme, root) = (&two.acme, &two.root);
    let rows = |acme_row: serde_json::Value| two.rows(&[acme_row]);
    let locked_acme = two.locked_acme();
    let with = two_build;
    // acme's root vendor requires lunar's: its feature is a unit beside
    // lunar's; its member's is outside.
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        commit,
    );
    check(project, home, &with(rows(locked_acme.clone()), &good)).unwrap();
    // A record that leaves acme's feature out of the scope is refused.
    let short = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        LOCKED,
        commit,
    );
    let err = check(project, home, &with(rows(locked_acme.clone()), &short)).unwrap_err();
    assert!(
        message(&err).contains("records the units [core/a, rust/lunar], but vendor commit")
            && message(&err)
                .contains("puts [acme/drv/x, core/a, rust/lunar] in the runtime's scope"),
        "{err:#}"
    );
    // acme's commit must be in its clone.
    let unknown = two.acme_at(&"0".repeat(40));
    let err = check(project, home, &with(rows(unknown), &good)).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "vendor.commit_missing",
        "{err:#}"
    );
    // A row of a repository that lunar.toml does not list is refused.
    let stranger =
        serde_json::json!({"id": "zeta", "repo": "z", "commit": acme_commit, "dirty": false});
    let err = check(project, home, &with(rows(stranger), &good)).unwrap_err();
    assert!(
        message(&err)
            .contains("build.json records repository zeta, which is no vendor of lunar.toml"),
        "{err:#}"
    );
    // So is a working tree of one: it must not turn the locked build
    // into one that is not computed again.
    let stranger =
        serde_json::json!({"id": "zeta", "repo": "z", "path": "/work/zeta", "dirty": true});
    let err = check(project, home, &with(rows(stranger), &short)).unwrap_err();
    assert!(
        message(&err)
            .contains("build.json records repository zeta, which is no vendor of lunar.toml"),
        "{err:#}"
    );
    // So is a row of a vendor without features, which a build never
    // stages: as a working tree it must not turn the locked build into one
    // that is not computed again, and locked it is no repository read.
    let featureless = [
        serde_json::json!({"id": "plug", "repo": two.plug_url, "path": "/work/plug", "dirty": true}),
        serde_json::json!({"id": "plug", "repo": two.plug_url, "commit": plug_commit, "dirty": false}),
    ];
    let why = [
        "build.json records repository plug, which lunar.lock does not lock as a repository with features",
        &format!(
            "build.json records repository plug at commit {plug_commit}, which is no repository with features there"
        ),
    ];
    for (row, why) in featureless.into_iter().zip(why) {
        let err = check(project, home, &with(rows(row), &short)).unwrap_err();
        assert!(message(&err).contains(why), "{err:#}");
    }
    // A repository whose kind cannot be read at the locked commit is
    // refused too: it may be no repository with features.
    let gone = scratch("acme-gone");
    fs::rename(acme, &gone).unwrap();
    let tree = two.acme_tree();
    let err = check(project, home, &with(rows(tree), &short)).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json records repository acme, whose kind at the commit lunar.lock locks cannot be read"
        ),
        "{err:#}"
    );
    fs::rename(&gone, acme).unwrap();
    // So is every row when lunar.lock cannot be read.
    let lock_path = crate::config::lock::Lock::path(root);
    let lock_text = fs::read_to_string(&lock_path).unwrap();
    fs::write(&lock_path, "version = [").unwrap();
    let tree = two.acme_tree();
    let err = check(project, home, &with(rows(tree), &short)).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json records the repositories acme, but lunar cannot tell whether lunar.lock locks each at the URL of lunar.toml"
        ),
        "{err:#}"
    );
    fs::write(&lock_path, lock_text).unwrap();
    // Rows without lunar's are no build without a vendor.
    let err = check(
        project,
        home,
        &with(serde_json::json!([locked_acme.clone()]), &good),
    )
    .unwrap_err();
    assert!(
        message(&err).contains("build.json records vendors rows but none of lunar's repository"),
        "{err:#}"
    );
    // A build that read acme from a working tree is trusted as far as its
    // record is consistent, as one of lunar's working tree.
    let tree = two.acme_tree();
    check(project, home, &with(rows(tree.clone()), &short)).unwrap();
    // A repository recorded twice is refused, whatever its rows say.
    let mut twice = rows(locked_acme.clone());
    twice.as_array_mut().unwrap().push(tree.clone());
    let err = check(project, home, &with(twice, &short)).unwrap_err();
    assert!(
        message(&err).contains("build.json records repository acme in two vendors rows"),
        "{err:#}"
    );
    let mut twice = rows(tree);
    twice.as_array_mut().unwrap().push(serde_json::json!(
        {"id": "lunar", "repo": "r", "path": "/work/lunar", "dirty": true}
    ));
    let err = check(project, home, &with(twice, &short)).unwrap_err();
    assert!(
        message(&err).contains("build.json records repository lunar in two vendors rows"),
        "{err:#}"
    );
    // A row in neither state is refused.
    let mut both = two.locked_acme();
    both["dirty"] = true.into();
    let err = check(project, home, &with(rows(both), &good)).unwrap_err();
    assert!(
        message(&err).contains("build.json records the locked repository acme commit"),
        "{err:#}"
    );
}

/// A locked row is classified and read at the commit build.json records
/// for it, whatever lunar.lock locks now: an older build verifies after
/// the lock moved to a commit that is not in the clone, and a commit at
/// which the repository has no features is refused though the lock's has.
#[test]
fn a_locked_build_of_two_repositories_is_classified_at_its_own_commits() {
    let two = TwoRepositories::new("history");
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let lock = || crate::config::lock::Lock::load(&two.root).unwrap();
    two.lock(lock(), &"1".repeat(40));
    two.check(&two_build(two.rows(&[two.locked_acme()]), &good))
        .unwrap();
    // A later commit at which acme has no features, which lunar.lock does
    // not lock.
    write(
        &two.acme,
        "vendor.toml",
        "schema = 1\nid = \"acme\"\nname = \"Acme\"\nvisibility = \"private\"\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    let plain = commit_all(&two.acme);
    two.lock(lock(), &two.acme_commit);
    let row = two.acme_at(&plain);
    let err = two.check(&two_build(two.rows(&[row]), &good)).unwrap_err();
    assert!(
        message(&err).contains(&format!(
            "build.json records repository acme at commit {plain}, which is no repository with features there"
        )),
        "{err:#}"
    );
    // Locked there, the build of the older commit still verifies.
    two.lock(lock(), &plain);
    two.check(&two_build(two.rows(&[two.locked_acme()]), &good))
        .unwrap();
    // A recorded commit that is not in the clone is refused, even beside
    // lunar's working tree, whose record is not computed again.
    let lunar_tree =
        serde_json::json!({"id": "lunar", "repo": "r", "path": "/work/lunar", "dirty": true});
    let in_tree = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        WORKING_TREE,
        KEY,
    );
    let mixed =
        |acme: serde_json::Value| two_build(serde_json::json!([lunar_tree, acme]), &in_tree);
    two.check(&mixed(two.locked_acme())).unwrap();
    let unknown = two.acme_at(&"0".repeat(40));
    let err = two.check(&mixed(unknown)).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "vendor.commit_missing",
        "{err:#}"
    );
}

/// A build of several repositories records the repository of every
/// planned feature, and a row of each: without them a feature of another
/// repository would be classified by its name in lunar's index alone,
/// where it has no definition and contributes to no host.
#[test]
fn a_build_of_several_repositories_records_the_repository_of_every_feature() {
    let two = TwoRepositories::new("owners");
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let build = two_build(two.rows(&[two.locked_acme()]), &good);
    two.check(&build).unwrap();
    let owned = |name: &str, repository: Option<&str>| {
        let mut build = build.clone();
        for feature in build["features"].as_array_mut().unwrap() {
            if feature["name"] == name {
                match repository {
                    Some(repository) => feature["repository"] = repository.into(),
                    None => {
                        feature.as_object_mut().unwrap().remove("repository");
                    }
                }
            }
        }
        build
    };
    let err = two.check(&owned("acme/drv/x", None)).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json records several repositories but not the repository of the planned feature acme/drv/x"
        ),
        "{err:#}"
    );
    // A feature of a repository without a row has no commit to be read at.
    let mut rowless = build.clone();
    rowless["vendors"] = two.rows(&[]);
    let err = two.check(&rowless).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json records the planned feature acme/drv/x from repository acme, but no vendors row of acme"
        ),
        "{err:#}"
    );
    // A working tree's record is trusted only with a row of every
    // repository it names.
    let tree = two.acme_tree();
    let mut stranger = owned("acme/drv/x", Some("zeta"));
    stranger["vendors"] = two.rows(&[tree]);
    let err = two.check(&stranger).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json records the planned feature acme/drv/x from repository zeta, but no vendors row of zeta"
        ),
        "{err:#}"
    );
    // The repository recorded is the one that defines the feature.
    let err = two.check(&owned("acme/drv/x", Some("lunar"))).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json records the planned feature acme/drv/x from repository lunar, but at the commits build.json records repository acme defines it"
        ),
        "{err:#}"
    );
    // Without acme's row and the repositories, the record looks like one
    // of lunar's repository alone. lunar's index puts acme's features in
    // its root vendor, in the runtime's scope, and has no definition of
    // them, so they would count as contributing to no host: the record
    // that lists them as units would agree with it.
    let all = record(
        &["acme/drv/x", "acme/oem/z", "core/a", "rust/lunar"],
        &[],
        LOCKED,
        &two.commit,
    );
    let mut alone = build_json(
        two.rows(&[]),
        &TWO_FEATURES,
        serde_json::json!({"lunar-rust": {"scan": all}}),
    );
    let err = two.check(&alone).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json plans the feature acme/drv/x, which no repository defines at the commits build.json records"
        ),
        "{err:#}"
    );
    // The features of lunar's repository alone verify as they always did.
    alone["features"] = serde_json::json!([
        {"name": "core/a", "mode": "builtin"},
        {"name": "rust/lunar", "mode": "builtin"},
    ]);
    let ours = record(&["core/a", "rust/lunar"], &[], LOCKED, &two.commit);
    alone["plugins"] = serde_json::json!({"lunar-rust": {
        "scan": ours,
        crate::plugin::inspect_record::RECORD_KEY: inspect_record(&ours),
    }});
    two.check(&alone).unwrap();
}

/// A row of another repository selects the trust of a working tree only
/// as a build stages it: its URL has `features = true` in trust.toml, as
/// a locked row's must.
#[test]
fn another_repository_is_read_only_with_features_in_trust_toml() {
    let mut two = TwoRepositories::new("trust");
    let short = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let lunar_tree =
        serde_json::json!({"id": "lunar", "repo": "r", "path": "/work/lunar", "dirty": true});
    let in_tree = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        WORKING_TREE,
        KEY,
    );
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    // acme's working tree; a locked row beside lunar's working tree, whose
    // record is trusted; and a locked build.
    let builds = |two: &TwoRepositories| {
        [
            two_build(two.rows(&[two.acme_tree()]), &short),
            two_build(serde_json::json!([lunar_tree, two.locked_acme()]), &in_tree),
            two_build(two.rows(&[two.locked_acme()]), &good),
        ]
    };
    for build in builds(&two) {
        two.check(&build).unwrap();
    }
    // The same builds of acme at a URL that trust.toml lists without
    // `features = true`, which lunar.toml, lunar.lock and build.json agree on.
    two.move_acme("https://git.example.com/src-qcom");
    for build in builds(&two) {
        let err = two.check(&build).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "trust.unconfirmed",
            "{err:#}"
        );
    }
}

/// A row of another repository stands only for the entry whose URL it
/// records, as a build records it: a row without the URL, or with another
/// one, is refused before it selects any trust, and so is a URL that
/// lunar.lock does not lock for the entry.
#[test]
fn a_row_of_another_repository_stands_only_for_the_url_of_its_entry() {
    let two = TwoRepositories::new("url");
    let short = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    // acme's working tree, whose record is trusted, and its locked commit.
    let builds = |repo: Option<&str>| {
        [(two.acme_tree(), &short), (two.locked_acme(), &good)].map(|(mut row, record)| {
            match repo {
                Some(repo) => row["repo"] = repo.into(),
                None => {
                    row.as_object_mut().unwrap().remove("repo");
                }
            }
            two_build(two.rows(&[row]), record)
        })
    };
    for build in builds(Some(&two.acme_url)) {
        two.check(&build).unwrap();
    }
    for build in builds(None) {
        let err = two.check(&build).unwrap_err();
        assert!(
            message(&err).contains("build.json records repository acme without its URL (repo)"),
            "{err:#}"
        );
    }
    // lunar's URL has `features = true` too, but is not acme's.
    let lunar_url = two.project.config.lunar_vendor().url.clone();
    for other in [lunar_url.as_str(), "a"] {
        for build in builds(Some(other)) {
            let err = two.check(&build).unwrap_err();
            assert!(
                message(&err).contains("build.json records repository acme from ")
                    && message(&err).contains(", but lunar.toml has "),
                "{err:#}"
            );
        }
    }
    // lunar.lock locks acme at lunar's URL.
    let mut lock = crate::config::lock::Lock::load(&two.root).unwrap();
    let mut row = lock.vendor("acme").unwrap().clone();
    row.url = lunar_url;
    lock.set_vendor(row);
    fs::write(
        crate::config::lock::Lock::path(&two.root),
        lock.to_toml().unwrap(),
    )
    .unwrap();
    for build in builds(Some(&two.acme_url)) {
        let err = two.check(&build).unwrap_err();
        assert!(
            message(&err).contains("build.json records repository acme from ")
                && message(&err).contains(", but lunar.lock locks it at "),
            "{err:#}"
        );
    }
}

/// A locked row beside lunar's working tree, whose record is not computed
/// again, is still read at a full commit ID of a commit of its clone whose
/// root vendor.toml is the entry's vendor.
#[test]
fn a_locked_row_beside_a_working_tree_is_a_commit_of_its_repository() {
    let two = TwoRepositories::new("objects");
    let lunar_tree =
        serde_json::json!({"id": "lunar", "repo": "r", "path": "/work/lunar", "dirty": true});
    let in_tree = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        WORKING_TREE,
        KEY,
    );
    let mixed = |commit: &str| {
        two_build(
            serde_json::json!([lunar_tree, two.acme_at(commit)]),
            &in_tree,
        )
    };
    two.check(&mixed(&two.acme_commit)).unwrap();
    // A ref and a short object ID name a commit only for now.
    for commit in ["HEAD", &two.acme_commit[..12]] {
        let err = two.check(&mixed(commit)).unwrap_err();
        assert!(
            message(&err).contains(&format!(
                "build.json records repository acme at {commit}, which is no full commit ID"
            )),
            "{err:#}"
        );
    }
    // The object ID of the commit's tree is no commit.
    let tree = git(&two.acme, &["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_string();
    let err = two.check(&mixed(&tree)).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "vendor.commit_missing",
        "{err:#}"
    );
    // A commit whose root vendor.toml, with features, is another vendor.
    let text = fs::read_to_string(two.acme.join("vendor.toml")).unwrap();
    fs::write(
        two.acme.join("vendor.toml"),
        text.replace("id = \"acme\"", "id = \"acme-two\""),
    )
    .unwrap();
    let renamed = commit_all(&two.acme);
    let err = two.check(&mixed(&renamed)).unwrap_err();
    assert!(
        message(&err).contains(&format!(
            "build.json records repository acme at commit {renamed}, whose root vendor.toml is vendor acme-two, not acme"
        )),
        "{err:#}"
    );
}

/// A build with a row of another repository needs lunar.lock: without the
/// file, lunar cannot tell whether it locks that repository at another
/// URL, also for a locked row read at its recorded commit.
#[test]
fn a_row_of_another_repository_needs_lunar_lock() {
    let two = TwoRepositories::new("no-lock");
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let short = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let builds = [
        two_build(two.rows(&[two.locked_acme()]), &good),
        two_build(two.rows(&[two.acme_tree()]), &short),
    ];
    for build in &builds {
        two.check(build).unwrap();
    }
    fs::remove_file(crate::config::lock::Lock::path(&two.root)).unwrap();
    for build in &builds {
        let err = two.check(build).unwrap_err();
        assert!(
            message(&err).contains(
                "build.json records the repositories acme, but lunar cannot tell whether lunar.lock locks each at the URL of lunar.toml (lunar.lock: cannot read: "
            ),
            "{err:#}"
        );
    }
}

/// Every row of lunar.lock for the ID of another repository binds its row
/// of build.json to the URL of lunar.toml, a row locked per KMI branch as
/// much as one locked at one commit.
#[test]
fn a_lock_row_per_kmi_branch_at_another_url_is_refused() {
    let two = TwoRepositories::new("branch-url");
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let short = record(
        &["core/a", "rust/lunar"],
        &["acme/drv/x", "acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    let mut lock = crate::config::lock::Lock::load(&two.root).unwrap();
    lock.vendors.retain(|row| row.id != "acme");
    // The row at acme's URL sorts first: the row at lunar's comes after it.
    let lunar_url = two.project.config.lunar_vendor().url.clone();
    for (branch, url) in [("a14", &two.acme_url), ("a15", &lunar_url)] {
        lock.set_vendor(crate::config::lock::LockedVendor {
            id: "acme".to_string(),
            url: url.clone(),
            commit: two.acme_commit.clone(),
            from: crate::config::lock::FROM_PROJECT.to_string(),
            branch: Some(branch.to_string()),
            reference: Some(format!("refs/heads/{branch}")),
            tag: None,
        });
    }
    fs::write(
        crate::config::lock::Lock::path(&two.root),
        lock.to_toml().unwrap(),
    )
    .unwrap();
    for build in [
        two_build(two.rows(&[two.locked_acme()]), &good),
        two_build(two.rows(&[two.acme_tree()]), &short),
    ] {
        let err = two.check(&build).unwrap_err();
        assert!(
            message(&err).contains("build.json records repository acme from ")
                && message(&err).contains(", but lunar.lock locks it at "),
            "{err:#}"
        );
    }
}

/// lunar's locked row beside another repository's working tree, which
/// leaves its record not computed again, is still a full commit ID of a
/// commit of lunar's clone.
#[test]
fn a_locked_row_of_lunar_beside_a_working_tree_is_a_commit_of_its_clone() {
    let two = TwoRepositories::new("lunar-objects");
    let mixed = |commit: &str| {
        let short = record(
            &["core/a", "rust/lunar"],
            &["acme/drv/x", "acme/oem/z"],
            LOCKED,
            commit,
        );
        let lunar =
            serde_json::json!({"id": "lunar", "repo": "r", "commit": commit, "dirty": false});
        two_build(serde_json::json!([lunar, two.acme_tree()]), &short)
    };
    two.check(&mixed(&two.commit)).unwrap();
    let err = two.check(&mixed("HEAD")).unwrap_err();
    assert!(
        message(&err)
            .contains("build.json records the vendor commit HEAD, which is no full commit ID"),
        "{err:#}"
    );
    let err = two.check(&mixed(&"0".repeat(40))).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "vendor.commit_missing",
        "{err:#}"
    );
}

/// A record of lunar's repository alone, in a project of lunar's
/// repository alone, verifies as it always did: a feature that the
/// commit does not define is outside the scope of a commit without a
/// runtime provider. Beside a row of another repository every feature
/// must be defined, also when lunar.lock does not lock that repository.
#[test]
fn a_feature_that_no_commit_defines_is_refused_only_beside_another_repository() {
    let clone = scratch("clone-legacy");
    let home = Home::new(scratch("home-legacy"));
    home.ensure().unwrap();
    runtime_vendor(&clone);
    feature(&clone, "core/a", FEATURE);
    // rust/lunar provides no runtime.
    fs::write(clone.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    git(&clone, &["init", "-q"]);
    let commit = commit_all(&clone);
    let project = project_with_clone(&clone);
    let features = ["core/a", "core/missing"];
    let no_runtime = ScanRecord::of(None, &set(&[]), &set(&features), None, None);
    let mut build = build_json(
        serde_json::json!({"repo": "r", "commit": commit, "dirty": false}),
        &features,
        serde_json::json!({"lunar": {"scan": no_runtime}}),
    );
    check(&project, &home, &build).unwrap();
    // With the repository of each feature, as lunar writes it now.
    for feature in build["features"].as_array_mut().unwrap() {
        feature["repository"] = "lunar".into();
    }
    check(&project, &home, &build).unwrap();
    let _ = fs::remove_dir_all(&clone);
    let _ = fs::remove_dir_all(home.root());
    // A feature of acme that its commit does not define, listed where its
    // name would put it, beside acme's row while lunar.lock locks a commit
    // that is not in acme's clone.
    let two = TwoRepositories::new("undefined");
    let lock = crate::config::lock::Lock::load(&two.root).unwrap();
    two.lock(lock, &"1".repeat(40));
    let good = record(
        &["acme/drv/x", "core/a", "rust/lunar"],
        &["acme/oem/z"],
        LOCKED,
        &two.commit,
    );
    two.check(&two_build(two.rows(&[two.locked_acme()]), &good))
        .unwrap();
    let units = ["acme/drv/none", "acme/drv/x", "core/a", "rust/lunar"];
    let wider = record(&units, &["acme/oem/z"], LOCKED, &two.commit);
    let mut build = two_build(two.rows(&[two.locked_acme()]), &wider);
    build["features"].as_array_mut().unwrap().push(
        serde_json::json!({"name": "acme/drv/none", "mode": "builtin", "repository": "acme"}),
    );
    let err = two.check(&build).unwrap_err();
    assert!(
        message(&err).contains(
            "build.json plans the feature acme/drv/none, which no repository defines at the commits build.json records"
        ),
        "{err:#}"
    );
}

/// The local clone of lunar's repository is read for the check only with
/// `features = true` for its URL in trust.toml.
#[test]
fn a_locked_build_is_checked_only_with_features_in_trust_toml() {
    let clone = scratch("clone-features");
    let home = Home::new(scratch("home-features"));
    home.ensure().unwrap();
    runtime_vendor(&clone);
    feature(&clone, "core/a", FEATURE);
    git(&clone, &["init", "-q"]);
    let commit = commit_all(&clone);
    let mut project = project_with_clone(&clone);
    let vendor = serde_json::json!({"repo": "r", "commit": commit, "dirty": false});
    let good = record(&["core/a", "rust/lunar"], &[], LOCKED, &commit);
    let build = build_json(
        vendor,
        &["core/a", "rust/lunar"],
        serde_json::json!({"lunar-rust": {"scan": good}}),
    );
    check(&project, &home, &build).unwrap();
    // The same project, whose trust.toml lacks the flag.
    let root = scratch("root-features");
    fs::create_dir_all(&root).unwrap();
    let trust = fs::read_to_string(project.root.join("trust.toml")).unwrap();
    let without = trust.replace("    features = true,\n", "");
    assert_ne!(without, trust);
    fs::write(root.join("trust.toml"), without).unwrap();
    project.root = root;
    let err = check(&project, &home, &build).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "trust.unconfirmed",
        "{err:#}"
    );
}

#[test]
fn a_build_with_a_runtime_provider_needs_a_scan_record_even_without_a_vendor() {
    let project = project_with_clone(&scratch("no-vendor-clone"));
    let home = Home::new(scratch("no-vendor-home"));
    let features = ["core/a", "rust/lunar"];
    let runtime = serde_json::json!({"rust_runtime": {"provider": "rust/lunar"}});
    // The vendor and scan blocks taken out of a build that selected the
    // runtime provider.
    let mut stripped = build_json(serde_json::Value::Null, &features, serde_json::json!({}));
    stripped["capabilities"] = runtime.clone();
    let err = check(&project, &home, &stripped).unwrap_err();
    assert!(
        message(&err)
            .contains("build.json records rust/lunar as the rust_runtime provider but no vendor"),
        "{err:#}"
    );
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "config.invalid"
    );
    stripped.as_object_mut().unwrap().remove("vendors");
    assert!(check(&project, &home, &stripped).is_err());
    // A scan record without a vendor.
    let scan = record(&["core/a", "rust/lunar"], &[], WORKING_TREE, KEY);
    let orphan = build_json(
        serde_json::Value::Null,
        &features,
        serde_json::json!({"lunar-rust": {"scan": scan}}),
    );
    let err = check(&project, &home, &orphan).unwrap_err();
    assert!(
        message(&err).contains("has a scan record of plugin lunar-rust but no vendor"),
        "{err:#}"
    );
    // Planned features without a vendor, with or without a provider:
    // lunar plans features only from a vendor.
    let mut planned = build_json(serde_json::Value::Null, &features, serde_json::json!({}));
    planned["capabilities"] = serde_json::json!({"build_info": {"provider": "core/info"}});
    let err = check(&project, &home, &planned).unwrap_err();
    assert!(
        message(&err)
            .contains("build.json plans the features core/a, rust/lunar but records no vendor"),
        "{err:#}"
    );
    // A build without a vendor plans no features and has nothing to check.
    let plain = build_json(serde_json::Value::Null, &[], serde_json::json!({}));
    check(&project, &home, &plain).unwrap();
}

/// The record that the build writes for the planned `ids` of the tree at
/// `root` (scanned by the toy plugin, from `origin`), in build.json's
/// plugin records.
fn written(root: &Path, ids: &[&str], origin: ScanOrigin) -> serde_json::Value {
    let index = VendorIndex::from_dir(root).unwrap();
    let units = crate::kmi::scan::Units::of(&index, ids.iter().copied()).unwrap();
    let scanned = toy(root, ids).unwrap();
    let output = scanned.output().cloned().map(|mut output| {
        output.origin = origin.clone();
        output
    });
    let revision = match &origin {
        ScanOrigin::Locked { commit } => commit.clone(),
        ScanOrigin::WorkingTree => crate::plugin::cargo::content_key(&root.join(PLUGIN)).unwrap(),
    };
    let record = ScanRecord::of(
        units.runtime.as_ref().map(|r| r.feature.as_str()),
        &units.inside.keys().cloned().collect(),
        &units.outside.keys().cloned().collect(),
        output.as_ref(),
        Some(revision),
    );
    let mut records = crate::build::PluginRecords::new();
    insert(
        &mut records,
        units.runtime.as_ref().map(|r| r.plugin()),
        &record,
    )
    .unwrap();
    // Through the JSON text, as build.json holds it.
    serde_json::from_str(&serde_json::to_string(&records).unwrap()).unwrap()
}

#[test]
fn the_record_a_build_writes_passes_the_check() {
    let clone = scratch("written");
    let home = Home::new(scratch("written-home"));
    home.ensure().unwrap();
    runtime_vendor(&clone);
    feature(&clone, "core/a", FEATURE);
    write(&clone, "core/a/main.rs", "fn a() {}\nORDER_FINDING\n");
    write(&clone, "rust/lunar/lib.rs", "pub fn f() {}\n");
    git(&clone, &["init", "-q"]);
    let commit = commit_all(&clone);
    let project = project_with_clone(&clone);
    let tree_vendor = serde_json::json!({"repo": "r", "commit": null, "dirty": true, "path": "/v"});
    let locked_vendor = serde_json::json!({"repo": "r", "commit": commit, "dirty": false});
    for ids in [&["core/a", "rust/lunar"][..], &["core/a"][..]] {
        let plugins = written(&clone, ids, ScanOrigin::WorkingTree);
        assert!(
            plugins["lunar-rust"]["scan"]["inputs"].is_string(),
            "{plugins}"
        );
        check(
            &project,
            &home,
            &build_json(tree_vendor.clone(), ids, plugins),
        )
        .unwrap();
        let plugins = written(
            &clone,
            ids,
            ScanOrigin::Locked {
                commit: commit.clone(),
            },
        );
        check(
            &project,
            &home,
            &build_json(locked_vendor.clone(), ids, plugins),
        )
        .unwrap();
    }
    // A vendor without a runtime provider.
    fs::write(clone.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
    let plain = commit_all(&clone);
    let plugins = written(&clone, &["core/a"], ScanOrigin::WorkingTree);
    assert_eq!(
        plugins,
        serde_json::json!({"lunar": {"scan": {"schema_version": 1, "runtime": null, "gates": [], "units": [], "outside": ["core/a"], "covered": 0, "findings": {}}}})
    );
    check(
        &project,
        &home,
        &build_json(tree_vendor, &["core/a"], plugins.clone()),
    )
    .unwrap();
    check(
        &project,
        &home,
        &build_json(
            serde_json::json!({"repo": "r", "commit": plain, "dirty": false}),
            &["core/a"],
            plugins,
        ),
    )
    .unwrap();
    let _ = fs::remove_dir_all(&clone);
    let _ = fs::remove_dir_all(home.root());
}

// Guard: in a locked build in which the plugin does not run, lunar looks
// for the markers of the lock row only while they are the [inspect] of
// the plugin.toml at the locked commit, and only when the row's table
// keeps the rules of [inspect].
#[test]
fn locked_markers_are_those_of_the_plugin_at_the_commit() {
    let clone = scratch("markers");
    runtime_vendor(&clone);
    git(&clone, &["init", "-q"]);
    let commit = commit_all(&clone);
    let tmp = scratch("markers-tmp");
    fs::create_dir_all(&tmp).unwrap();
    let index = VendorIndex::from_commit(&tmp, &clone, &commit).unwrap();
    let runtime = crate::kmi::scan::Units::of(&index, ["rust/lunar"])
        .unwrap()
        .runtime
        .unwrap();
    let text = fs::read_to_string(clone.join(PLUGIN).join("plugin.toml")).unwrap();
    let table = toml::from_str::<DeclaredAt>(&text)
        .unwrap()
        .inspect
        .unwrap();
    let row = |table: Option<crate::plugin::inspect_table::InspectTable>| {
        crate::config::lock::LockedPlugin {
            name: "lunar-rust".to_string(),
            from: "vendor:lunar".to_string(),
            path: PLUGIN.to_string(),
            commit: commit.clone(),
            permission: crate::plugin::Permission::Sandbox,
            scope: Vec::new(),
            hooks: Vec::new(),
            gates: None,
            inspect: table,
        }
    };
    let locked = |row: Option<&crate::config::lock::LockedPlugin>| {
        crate::plugin::inspect_table::locked_markers(row, &index, &runtime)
    };
    assert_eq!(locked(Some(&row(Some(table.clone())))).unwrap(), table);
    // One marker fewer than the plugin.toml of the commit.
    let mut fewer = table.clone();
    fewer.markers.objects.symbols.pop();
    let err = locked(Some(&row(Some(fewer)))).unwrap_err();
    assert_eq!(
        crate::infra::error::explicit_code(&err),
        Some("plugin.not_locked"),
        "{err:#}"
    );
    assert!(
        message(&err)
            .contains("lunar.lock locks plugin lunar-rust of vendor:lunar with [inspect] {dwarf: "),
        "{err:#}"
    );
    assert!(
        message(&err).contains(&format!(
            "but its plugin.toml at the locked commit {commit} declares [inspect] {}",
            table.describe()
        )),
        "{err:#}"
    );
    // A row without a table, or with one that breaks the rules.
    let err = locked(Some(&row(None))).unwrap_err();
    assert!(
        message(&err).contains("its row in lunar.lock has no [inspect]"),
        "{err:#}"
    );
    let mut no_dwarf = table.clone();
    no_dwarf.dwarf.symbols.clear();
    let err = locked(Some(&row(Some(no_dwarf)))).unwrap_err();
    assert!(
        message(&err).starts_with("E-PROV rust/lunar provides rust_runtime with plugin lunar-rust, but its row in lunar.lock breaks a rule of [inspect]: inspect.dwarf.symbols lists no symbol"),
        "{err:#}"
    );
    assert!(message(&locked(None).unwrap_err()).contains("lunar.lock does not lock it"));
    let _ = fs::remove_dir_all(&clone);
    let _ = fs::remove_dir_all(&tmp);
}

// Guard: verify and package recompute which planned features in scope
// contribute to a host from their definitions at the locked commit, so a
// build.json cannot pass a feature it never inspected off as a
// contributor, nor a contributor as a unit.
#[test]
fn a_locked_build_records_the_contributors_of_the_commit() {
    use crate::plugin::inspect_record::{IMAGE, InspectCounts, InspectRecord, Inspected};
    let clone = scratch("contributors");
    let home = Home::new(scratch("contributors-home"));
    home.ensure().unwrap();
    runtime_vendor(&clone);
    feature(&clone, "core/a", FEATURE);
    write(
        &clone,
        "core/a/build.toml",
        "[[object]]\nname = \"host\"\nsources = [\"main.c\"]\nwhen = \"enable\"\n",
    );
    write(&clone, "core/a/main.c", "int x;\n");
    feature(&clone, "core/b", FEATURE);
    write(
        &clone,
        "core/b/build.toml",
        "contribute = [\n  { host = \"core/a\", object = \"host\", sources = [\"callbacks.c\"], when = \"enable\" },\n]\n",
    );
    write(&clone, "core/b/callbacks.c", "int y;\n");
    feature(&clone, "core/c", FEATURE);
    git(&clone, &["init", "-q"]);
    let commit = commit_all(&clone);
    let project = project_with_clone(&clone);
    let features = ["core/a", "core/b", "core/c", "rust/lunar"];
    let vendor = serde_json::json!({"repo": "r", "commit": commit, "dirty": false});
    let scan = record(
        &["core/a", "core/b", "core/c", "rust/lunar"],
        &[],
        LOCKED,
        &commit,
    );
    let with = |units: &[&str], contributors: &[&str]| {
        let inspect = InspectRecord::of(
            &scan,
            &inspect_gates(),
            Inspected {
                counts: units
                    .iter()
                    .copied()
                    .chain([IMAGE])
                    .map(|u| (u.to_string(), InspectCounts::default()))
                    .collect(),
                contributors: contributors.iter().map(|c| c.to_string()).collect(),
            },
        );
        build_json(
            vendor.clone(),
            &features,
            serde_json::json!({"lunar-rust": {
                "scan": scan,
                crate::plugin::inspect_record::RECORD_KEY: inspect,
            }}),
        )
    };
    check(
        &project,
        &home,
        &with(&["core/a", "core/c", "rust/lunar"], &["core/b"]),
    )
    .unwrap();
    // A standalone feature passed off as a contributor, and a contributor
    // as a unit: the sets add up, the commit says otherwise.
    for (units, contributors) in [
        (&["core/a", "rust/lunar"][..], &["core/b", "core/c"][..]),
        (&["core/a", "core/b", "core/c", "rust/lunar"][..], &[][..]),
    ] {
        let err = check(&project, &home, &with(units, contributors)).unwrap_err();
        assert!(
            message(&err).contains(&format!(
                "records the contributors [{}], but at vendor commit {commit} the planned features in scope that contribute to a host are [core/b]",
                contributors.join(", ")
            )),
            "{err:#}"
        );
    }
    let _ = fs::remove_dir_all(&clone);
}
