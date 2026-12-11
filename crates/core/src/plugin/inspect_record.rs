// SPDX-License-Identifier: Apache-2.0
//! The record of a build's inspect stage in build.json
//! (`plugins.<plugin>.inspect`) and the checks that `lunar verify` and
//! `lunar package` make of it, with the scan record's
//! ([`super::scan_record::check`]).
//!
//! A build whose runtime plugin scanned features (the scan record has
//! units) inspected the objects of those features and the image: its
//! record lists the built units (the planned features in the runtime's
//! scope with an object directory of their own) and `image`, the
//! contributors in scope (whose objects are in their host's unit), the
//! inspect gates the plugin answered, what the gates counted per unit
//! (probe definitions, objects whose signatures were checked, slots and
//! legacy list entries) and `pass = 1`, every gate having passed. Its
//! origin and revision are the scan record's: one plugin answered both.
//! A build stopped early (`until`) inspected nothing.
//! For a locked build the gates are computed again from the plugin.toml
//! at the locked commit, so a record cannot claim a shorter list; a
//! working tree's record is trusted as far as it is consistent.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::gates::Gate;
use super::scan_record::ScanRecord;

/// The key of the record among the stages of its plugin in build.json.
pub const RECORD_KEY: &str = "inspect";

/// The version of [`InspectRecord`].
pub const RECORD_SCHEMA_VERSION: u32 = 1;

/// The ID of the image unit.
pub const IMAGE: &str = "image";

/// What the gates of one unit counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectCounts {
    /// The probe and parameter definitions whose kCFI hash was checked.
    pub probes: u64,
    /// The objects whose C/Rust signatures were checked.
    pub signature_objects: u64,
    /// The distinct slots recorded.
    pub slots: u64,
    /// The entries of the legacy export list (the image unit).
    pub legacy_entries: u64,
}

/// What a build's inspect stage covered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectRecord {
    pub schema_version: u32,
    /// The scan record's `origin`.
    pub origin: String,
    /// The scan record's `revision`.
    pub revision: String,
    /// The inspect gates the plugin answered, in its order.
    pub gates: Vec<String>,
    /// The built units in the runtime's scope and `image`, sorted.
    pub units: Vec<String>,
    /// The planned features in the runtime's scope without a unit of
    /// their own: contributors, whose objects are in their host's unit;
    /// sorted.
    #[serde(default)]
    pub contributors: Vec<String>,
    /// What the gates counted, by unit.
    pub counts: BTreeMap<String, InspectCounts>,
    /// 1: every gate of every unit passed (a build whose gate fails has no
    /// build.json).
    pub pass: u32,
}

/// What the inspect stage of a build covered so far: the units it judged
/// with their counts, and the contributors in scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspected {
    pub counts: BTreeMap<String, InspectCounts>,
    pub contributors: BTreeSet<String>,
}

impl InspectRecord {
    /// The record of what `inspected` covered, the plugin having answered
    /// with the gates `gates`, for the scan record `scan`.
    pub fn of(scan: &ScanRecord, gates: &[Gate], inspected: Inspected) -> Self {
        InspectRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            origin: scan.origin.clone().unwrap_or_default(),
            revision: scan.revision.clone().unwrap_or_default(),
            gates: gates.iter().map(|g| g.id.clone()).collect(),
            units: inspected.counts.keys().cloned().collect(),
            contributors: inspected.contributors.into_iter().collect(),
            counts: inspected.counts,
            pass: 1,
        }
    }
}

/// Adds `record` to a build's plugin records `records`, under `plugin`.
pub fn insert(
    records: &mut crate::build::PluginRecords,
    plugin: &str,
    record: &InspectRecord,
) -> Result<()> {
    records
        .entry(plugin.to_string())
        .or_default()
        .insert(RECORD_KEY.to_string(), serde_json::to_value(record)?);
    Ok(())
}

/// The problems of the inspect record of build.json `build` against the
/// scan record `scan` of plugin `name`, checked on its own: one plugin's
/// record and no other; none without scan units or for a build stopped
/// early, which recorded no compiled outputs; otherwise a record whose origin and revision are the scan's,
/// whose units and contributors are the scan's units and `image`, each
/// once, every unit counted, with gates listed once and `pass = 1`.
/// Returns the record when it can be read.
pub fn record_problems(
    build: &serde_json::Value,
    name: &str,
    scan: &ScanRecord,
    out: &mut Vec<String>,
) -> Option<InspectRecord> {
    let blocks: Vec<(&str, &serde_json::Value)> = build["plugins"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(plugin, stages)| Some((plugin.as_str(), stages.get(RECORD_KEY)?)))
        .collect();
    if let Some((other, _)) = blocks.iter().find(|(plugin, _)| *plugin != name) {
        out.push(format!(
            "build.json has an inspect record of plugin {other}, but the scan record is plugin {name}'s; the plugin that scans inspects"
        ));
    }
    let at = format!("plugins.{name}.{RECORD_KEY} of build.json");
    let value = blocks
        .iter()
        .find(|(plugin, _)| *plugin == name)
        .map(|(_, v)| *v);
    let stopped = !build["until"].is_null();
    // A build that stopped before compiling recorded nothing it compiled.
    let compiled: Vec<&str> = [
        (
            "image_sha256",
            !build["image_sha256"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
        ),
        (
            "image_bytes",
            build["image_bytes"].as_u64().unwrap_or_default() > 0,
        ),
        (
            "modules",
            build["modules"].as_array().is_some_and(|m| !m.is_empty()),
        ),
    ]
    .into_iter()
    .filter_map(|(key, set)| set.then_some(key))
    .collect();
    if stopped && !compiled.is_empty() {
        out.push(format!(
            "build.json records that the build stopped before anything was compiled (until), but it records compiled outputs ({}); a stopped build has none",
            compiled.join(", ")
        ));
        return None;
    }
    if scan.units.is_empty() || stopped {
        if value.is_some() {
            out.push(format!(
                "build.json has {at}, but {}",
                if stopped {
                    "the build stopped before anything was compiled: it inspected nothing"
                } else {
                    "its scan record has no units: a build whose plugin scanned no feature inspects nothing"
                }
            ));
        }
        return None;
    }
    let Some(value) = value else {
        out.push(format!(
            "build.json has a scan record of plugin {name} with units but no inspect record ({at}); a build whose plugin scanned features inspected their objects, so what it checked in them is unknown"
        ));
        return None;
    };
    let record = match InspectRecord::deserialize(value) {
        Ok(record) => record,
        Err(err) => {
            out.push(format!("{at} cannot be read: {err}"));
            return None;
        }
    };
    if record.schema_version != RECORD_SCHEMA_VERSION {
        out.push(format!(
            "{at} has schema_version {}; lunar reads {RECORD_SCHEMA_VERSION}",
            record.schema_version
        ));
        return None;
    }
    if record.pass != 1 {
        out.push(format!(
            "{at} has pass {}; lunar writes the record of a build whose gates all passed, with pass 1",
            record.pass
        ));
    }
    if Some(&record.origin) != scan.origin.as_ref()
        || Some(&record.revision) != scan.revision.as_ref()
    {
        out.push(format!(
            "{at} records the plugin as {} {}, but the scan record as {} {}; one plugin answers both",
            record.origin,
            record.revision,
            scan.origin.as_deref().unwrap_or_default(),
            scan.revision.as_deref().unwrap_or_default()
        ));
    }
    let expected: BTreeSet<&str> = scan
        .units
        .iter()
        .map(String::as_str)
        .chain([IMAGE])
        .collect();
    let units: BTreeSet<&str> = record.units.iter().map(String::as_str).collect();
    let contributors: BTreeSet<&str> = record.contributors.iter().map(String::as_str).collect();
    if units.len() != record.units.len() || contributors.len() != record.contributors.len() {
        out.push(format!("{at} lists a unit or a contributor twice"));
    }
    if !units.is_disjoint(&contributors)
        || units.union(&contributors).copied().collect::<BTreeSet<_>>() != expected
        || !units.contains(IMAGE)
    {
        out.push(format!(
            "{at} records the units [{}] and the contributors [{}], but the build's scan record gives [{}] (its units and image)",
            record.units.join(", "),
            record.contributors.join(", "),
            expected.iter().copied().collect::<Vec<_>>().join(", ")
        ));
    }
    let counted: BTreeSet<&str> = record.counts.keys().map(String::as_str).collect();
    if counted != units {
        out.push(format!(
            "{at} counts the units [{}], but records the units [{}]",
            counted.iter().copied().collect::<Vec<_>>().join(", "),
            record.units.join(", ")
        ));
    }
    for (unit, counts) in &record.counts {
        let foreign = if unit == IMAGE {
            counts.probes + counts.signature_objects + counts.slots > 0
        } else {
            counts.legacy_entries > 0
        };
        if foreign && unit == IMAGE {
            out.push(format!(
                "{at} counts probes, signature objects or slots for {unit}; only built units have them"
            ));
        } else if foreign {
            out.push(format!(
                "{at} counts legacy entries for {unit}; only the image has them"
            ));
        }
    }
    let gates: BTreeSet<&str> = record.gates.iter().map(String::as_str).collect();
    let judged: BTreeSet<&str> = crate::build::inspect::GATES
        .iter()
        .map(|(id, _)| *id)
        .collect();
    if record.gates.is_empty() {
        out.push(format!("{at} has units but no gates"));
    } else if gates.len() != record.gates.len() {
        out.push(format!("{at} lists a gate twice"));
    } else if gates != judged {
        out.push(format!(
            "{at} records the inspect gates [{}], but lunar judges exactly [{}]",
            record.gates.join(", "),
            judged.iter().copied().collect::<Vec<_>>().join(", ")
        ));
    }
    Some(record)
}

/// The problems of `record` of plugin `name` against the inspect gates
/// `gates` of the plugin.toml at the locked `commit` and the planned
/// features in the runtime's scope that contribute to a host there,
/// `contributors`.
pub fn locked_problems(
    name: &str,
    record: &InspectRecord,
    gates: &[Gate],
    contributors: &BTreeSet<String>,
    commit: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let ids: Vec<String> = gates.iter().map(|g| g.id.clone()).collect();
    if record.gates != ids {
        out.push(format!(
            "plugins.{name}.{RECORD_KEY} of build.json records the inspect gates [{}], but plugin {name} of vendor commit {commit} declares [{}]",
            record.gates.join(", "),
            ids.join(", ")
        ));
    }
    let recorded: BTreeSet<&String> = record.contributors.iter().collect();
    if recorded != contributors.iter().collect() {
        out.push(format!(
            "plugins.{name}.{RECORD_KEY} of build.json records the contributors [{}], but at vendor commit {commit} the planned features in scope that contribute to a host are [{}]",
            record.contributors.join(", "),
            contributors.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(units: &[&str]) -> ScanRecord {
        ScanRecord {
            schema_version: 1,
            runtime: Some("rust/lunar".to_string()),
            from: Some("vendor:lunar".to_string()),
            origin: Some("locked".to_string()),
            revision: Some("0".repeat(40)),
            gates: vec!["unsafe".to_string()],
            units: units.iter().map(|u| u.to_string()).collect(),
            outside: Vec::new(),
            covered: units.len() as u64,
            inputs: Some("0".repeat(64)),
            findings: BTreeMap::new(),
        }
    }

    fn gates() -> Vec<Gate> {
        [
            "signature",
            "hooks",
            "slot-records",
            "legacy-list",
            "export-records",
        ]
        .into_iter()
        .map(|id| Gate {
            id: id.to_string(),
            codes: Vec::new(),
            units: "built".to_string(),
        })
        .collect()
    }

    fn record(scan: &ScanRecord) -> InspectRecord {
        let counts = scan
            .units
            .iter()
            .map(String::as_str)
            .chain([IMAGE])
            .map(|u| (u.to_string(), InspectCounts::default()))
            .collect();
        InspectRecord::of(
            scan,
            &gates(),
            Inspected {
                counts,
                contributors: BTreeSet::new(),
            },
        )
    }

    fn build(record: Option<&InspectRecord>) -> serde_json::Value {
        let mut records = crate::build::PluginRecords::new();
        if let Some(record) = record {
            insert(&mut records, "lunar-rust", record).unwrap();
        }
        serde_json::json!({"plugins": records})
    }

    fn problems(build: &serde_json::Value, scan: &ScanRecord) -> Vec<String> {
        let mut out = Vec::new();
        record_problems(build, "lunar-rust", scan, &mut out);
        out
    }

    #[test]
    fn a_record_of_the_scanned_units_and_the_image_is_whole() {
        let scan = scan(&["core/a", "rust/lunar"]);
        let record = record(&scan);
        assert_eq!(record.units, ["core/a", "image", "rust/lunar"]);
        assert!(problems(&build(Some(&record)), &scan).is_empty());
        assert!(locked_problems("lunar-rust", &record, &gates(), &BTreeSet::new(), "c").is_empty());
        // Without scan units there is none.
        assert!(problems(&build(None), &self::scan(&[])).is_empty());
    }

    // Guards: verify and package refuse a build without the record, and one
    // whose gates are fewer than the locked plugin's.
    #[test]
    fn a_missing_record_or_a_shorter_gate_list_is_refused() {
        let scan = scan(&["core/a"]);
        let got = problems(&build(None), &scan);
        assert!(
            got.iter()
                .any(|p| p.contains("with units but no inspect record")),
            "{got:?}"
        );
        let mut shorter = record(&scan);
        shorter.gates.pop();
        let got = locked_problems("lunar-rust", &shorter, &gates(), &BTreeSet::new(), "abc");
        assert!(
            got[0].contains("records the inspect gates [signature, hooks, slot-records, legacy-list], but plugin lunar-rust of vendor commit abc declares [signature, hooks, slot-records, legacy-list, export-records]"),
            "{got:?}"
        );
        for (change, expected) in [
            (
                Box::new(|r: &mut InspectRecord| r.units.retain(|u| u != IMAGE))
                    as Box<dyn Fn(&mut InspectRecord)>,
                "records the units [core/a] and the contributors [], but the build's scan record gives [core/a, image]",
            ),
            (
                Box::new(|r: &mut InspectRecord| r.revision = "1".repeat(40)),
                "but the scan record as locked",
            ),
            (Box::new(|r: &mut InspectRecord| r.pass = 0), "has pass 0"),
            (
                Box::new(|r: &mut InspectRecord| r.gates.clear()),
                "has units but no gates",
            ),
            (
                Box::new(|r: &mut InspectRecord| {
                    r.counts.remove("core/a");
                }),
                "counts the units [image]",
            ),
            (
                Box::new(|r: &mut InspectRecord| {
                    r.gates.retain(|g| g != "slot-records");
                }),
                "records the inspect gates [signature, hooks, legacy-list, export-records], but lunar judges exactly [export-records, hooks, legacy-list, signature, slot-records]",
            ),
            // The record of a build whose lunar judged four gates: such a
            // build is built again.
            (
                Box::new(|r: &mut InspectRecord| {
                    r.gates.retain(|g| g != "export-records");
                }),
                "records the inspect gates [signature, hooks, slot-records, legacy-list], but lunar judges exactly [export-records, hooks, legacy-list, signature, slot-records]",
            ),
            (
                Box::new(|r: &mut InspectRecord| {
                    r.gates[2] = "other".to_string();
                }),
                "records the inspect gates [signature, hooks, other, legacy-list, export-records]",
            ),
            (
                Box::new(|r: &mut InspectRecord| {
                    r.counts.get_mut(IMAGE).unwrap().slots = 1;
                }),
                "counts probes, signature objects or slots for image; only built units have them",
            ),
            (
                Box::new(|r: &mut InspectRecord| {
                    r.counts.get_mut("core/a").unwrap().legacy_entries = 1;
                }),
                "counts legacy entries for core/a; only the image has them",
            ),
        ] {
            let mut bad = record(&scan);
            change(&mut bad);
            let got = problems(&build(Some(&bad)), &scan);
            assert!(
                got.iter().any(|p| p.contains(expected)),
                "{expected}: {got:?}"
            );
        }
        // A record without scan units.
        let got = problems(&build(Some(&record(&scan))), &self::scan(&[]));
        assert!(got[0].contains("its scan record has no units"), "{got:?}");
    }

    #[test]
    fn a_contributor_stands_for_a_scanned_unit_and_a_stopped_build_has_none() {
        let scan = scan(&["core/a", "core/b"]);
        let mut contributed = record(&scan);
        contributed.counts.remove("core/b");
        contributed.units.retain(|u| u != "core/b");
        contributed.contributors.push("core/b".to_string());
        assert!(problems(&build(Some(&contributed)), &scan).is_empty());
        // Not both a unit and a contributor.
        let mut both = record(&scan);
        both.contributors.push("core/b".to_string());
        assert!(!problems(&build(Some(&both)), &scan).is_empty());
        // A build stopped early has no record and needs none.
        let mut stopped = build(None);
        stopped["until"] = serde_json::json!("configure");
        stopped["image_sha256"] = serde_json::json!("");
        stopped["image_bytes"] = serde_json::json!(0);
        stopped["modules"] = serde_json::json!([]);
        assert!(problems(&stopped, &scan).is_empty());
        // Guard: a build that compiled something cannot claim that.
        for (key, value) in [
            ("image_sha256", serde_json::json!("ab12")),
            ("image_bytes", serde_json::json!(1024)),
            ("modules", serde_json::json!([{"name": "m"}])),
        ] {
            let mut claimed = stopped.clone();
            claimed[key] = value;
            let found = problems(&claimed, &scan);
            assert_eq!(
                found,
                [format!(
                    "build.json records that the build stopped before anything was compiled (until), but it records compiled outputs ({key}); a stopped build has none"
                )],
                "{key}"
            );
        }
    }
}
