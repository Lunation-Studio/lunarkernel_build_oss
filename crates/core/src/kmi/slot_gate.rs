// SPDX-License-Identifier: Apache-2.0
//! The reserved task fields a feature's objects use, against its `[kmi] slots`.
//!
//! `lunar::oem_slot!` records each reserved field it binds as a
//! NUL-terminated `<struct>.<field>[<index>]` string in the section
//! `.rodata.lunar_slots` of the object that uses it; the runtime
//! provider's plugin reads the records of the objects of a built unit
//! (`slot_records` of its inspect answer). Every record in the objects of
//! a feature's build directory must be listed in that feature's
//! `[kmi] slots`, so that the slot checks of the plan (`E-KMI`) and of
//! `lunar device gaps` (G-KMI-SLOT, G-SLOT) see the claim. A claim belongs
//! to the feature, so two objects of one feature may record the same slot.
use crate::build::feature::MANIFEST_FILE;
use crate::build::manifest::check::is_slot;
use crate::build::problem::codes;
use crate::build::rust_runtime;
use anyhow::{Result, ensure};
use lunar_plugin_api::inspect::SlotRecords;
use std::collections::{BTreeMap, BTreeSet};

/// The section `lunar::oem_slot!` writes its records to.
pub const SECTION: &str = ".rodata.lunar_slots";

/// Checks the slot records `found` of the objects of a feature's build
/// directory against `declared`, the feature's `[kmi] slots`. Returns the
/// number of distinct slots recorded. `krate` is the first crate of the
/// Rust runtime, for the message.
pub fn check(
    found: &SlotRecords,
    feature: &str,
    declared: &[String],
    krate: Option<&str>,
) -> Result<usize> {
    // Each slot to the objects that record it.
    let mut slots: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for object in &found.objects {
        for record in &object.records {
            slots.entry(record).or_default().insert(&object.object);
        }
    }
    let mut problems = Vec::new();
    for (slot, objects) in &slots {
        let objects = objects.iter().copied().collect::<Vec<_>>().join(", ");
        if !is_slot(slot) {
            problems.push(format!(
                "{} {feature}/{MANIFEST_FILE}: {objects} record {slot:?}, which is not <struct>.<field>[<index>]",
                codes::E_SLOT_UNDECLARED
            ));
        } else if !declared.iter().any(|d| d == slot) {
            problems.push(format!(
                "{} {feature}/{MANIFEST_FILE}: {objects} use {slot}, which [kmi] slots does not list",
                codes::E_SLOT_UNDECLARED
            ));
        }
    }
    ensure!(
        problems.is_empty(),
        "{feature}: slot gate failed (list every slot that {} binds in [kmi] slots):\n  {}",
        rust_runtime::item(krate, "oem_slot!"),
        problems.join("\n  ")
    );
    Ok(slots.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunar_plugin_api::inspect::ObjectSlots;

    fn records(objects: &[(&str, &[&str])]) -> SlotRecords {
        SlotRecords {
            objects: objects
                .iter()
                .map(|(object, records)| ObjectSlots {
                    object: object.to_string(),
                    records: records.iter().map(|r| r.to_string()).collect(),
                })
                .collect(),
        }
    }

    fn declared(slots: &[&str]) -> Vec<String> {
        slots.iter().map(|s| s.to_string()).collect()
    }

    const SLOT5: &str = "task_struct.android_oem_data1[5]";

    #[test]
    fn objects_of_one_feature_share_a_declared_slot() {
        let found = records(&[
            ("mpam_arch.o", &[SLOT5]),
            ("sub/mpam_policy.o", &[SLOT5, SLOT5]),
        ]);
        assert_eq!(
            check(&found, "f", &declared(&[SLOT5]), Some("lunar")).unwrap(),
            1
        );
        // Declared but unused slots are the plan checks' business, not this gate's.
        assert_eq!(
            check(
                &found,
                "f",
                &declared(&[SLOT5, "task_struct.android_oem_data1[6]"]),
                Some("lunar"),
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn a_feature_without_records_passes() {
        assert_eq!(check(&records(&[]), "f", &[], Some("lunar")).unwrap(), 0);
    }

    // Guard: this fails if the membership test against `[kmi] slots` is removed.
    #[test]
    fn an_undeclared_slot_fails_with_its_code_and_objects() {
        let found = records(&[("a.o", &[SLOT5]), ("sub/b.o", &[SLOT5])]);
        for slots in [
            declared(&[]),
            declared(&["task_struct.android_oem_data1[6]"]),
        ] {
            let err = format!(
                "{:#}",
                check(&found, "x/f", &slots, Some("lunar")).unwrap_err()
            );
            assert!(
                err.contains(&format!(
                    "E-SLOT-UNDECLARED x/f/manifest.toml: a.o, sub/b.o use {SLOT5}, which [kmi] slots does not list"
                )),
                "{err}"
            );
        }
    }

    #[test]
    fn a_malformed_record_fails() {
        let found = records(&[("a.o", &["task_struct.android_oem_data1"])]);
        let err = format!(
            "{:#}",
            check(&found, "f", &declared(&[SLOT5]), Some("lunar")).unwrap_err()
        );
        assert!(err.contains("E-SLOT-UNDECLARED f/manifest.toml: a.o record \"task_struct.android_oem_data1\", which is not"), "{err}");
    }
}
