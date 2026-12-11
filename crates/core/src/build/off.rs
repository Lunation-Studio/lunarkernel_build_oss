// SPDX-License-Identifier: Apache-2.0
//! Notes for features that relate to features of optional vendors the
//! project does not load: what stays off, and why.

use std::collections::{BTreeMap, BTreeSet};

use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{Target, VendorIndex};
use crate::build::manifest::ParsedFeature;
use crate::build::problem::{Problem, codes};
use crate::build::vendor_manifest::AbsentVendor;
use crate::config::{FeatureMode, is_feature_id};

pub(super) fn notes(
    index: &VendorIndex,
    parsed: &BTreeMap<String, ParsedFeature>,
    ids: Option<&[String]>,
) -> Vec<Problem> {
    if index.absent.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (id, feature) in parsed {
        if ids.is_some_and(|ids| !ids.contains(id)) {
            continue;
        }
        let Some(manifest) = &feature.manifest else {
            continue;
        };
        let mut push = |message| {
            out.push(Problem::new(
                codes::N_OFF,
                Some(id),
                format!("{id}/{MANIFEST_FILE}"),
                message,
            ));
        };
        let own = index.vendor_of(id);
        let module = manifest.support.modes.contains(&FeatureMode::Module);
        let rel = &manifest.relations;
        let host = feature.host();
        let hosts =
            host.and_then(|target| missing(index, id, target).map(|vendor| named(target, vendor)));
        let mut seen = BTreeSet::new();
        let needs: Vec<_> = rel
            .requires
            .iter()
            .chain(&rel.corequires)
            .filter(|target| host != Some(target.as_str()) && seen.insert(target.as_str()))
            .filter_map(|target| missing(index, id, target).map(|vendor| named(target, vendor)))
            .collect();
        let why = format!(
            "which {} not loaded (optional for vendor {own})",
            if needs.len() + usize::from(hosts.is_some()) == 1 {
                "is"
            } else {
                "are"
            }
        );
        if let Some(host) = hosts {
            let extra = if needs.is_empty() {
                String::new()
            } else {
                format!(" and needs {}", needs.join(", "))
            };
            push(format!(
                "feature {id} cannot be selected: it contributes to {host}{extra}, {why}"
            ));
        } else if !needs.is_empty() {
            push(format!(
                "feature {id} cannot be enabled: it needs {}, {why}",
                needs.join(", ")
            ));
        } else {
            let mut path = vec![id.as_str()];
            if let Some(vendor) = chain(index, parsed, id, &mut path, &mut BTreeSet::new()) {
                let mut message = format!(
                    "feature {id} may not be enabled: {} (vendor {} is not loaded)",
                    path.join(" -> "),
                    vendor.id
                );
                if module
                    && let Some(via) = path[1..path.len() - 1].iter().find(|via| {
                        parsed
                            .get(**via)
                            .is_some_and(|p| !p.replaced_modules().is_empty())
                    })
                {
                    message.push_str(&format!("; a stock module that {via} replaces can stand in for it in the module form"));
                }
                push(message);
            }
        }
        let mut soft = Vec::new();
        for (targets, effect) in [
            (
                &rel.optional,
                if module {
                    "is left out in the built-in form; the module form cannot be enabled"
                } else {
                    "is left out"
                },
            ),
            (&rel.after, "orders nothing"),
            (&rel.conflicts, "never conflicts"),
        ] {
            let mut seen = BTreeSet::new();
            for target in targets.iter().filter(|target| seen.insert(target.as_str())) {
                if let Some(vendor) = missing(index, id, target) {
                    soft.push(format!("{} {effect}", named(target, vendor)));
                }
            }
        }
        if !soft.is_empty() {
            push(format!("feature {id}: {}", soft.join("; ")));
        }
    }
    if ids.is_none() {
        for vendor in &index.vendors {
            let own = vendor.id();
            for dep in vendor.manifest.optional() {
                let id = &dep.id;
                if index.absent.iter().any(|v| v.id == *id) {
                    out.push(Problem::new(
                        codes::N_OFF,
                        None,
                        vendor.file(),
                        format!("vendor {own}: optional vendor {id} is not loaded: relations to its features count as never active, and references to its Kconfig symbols, headers and Rust exports are checked only in a project that loads it"),
                    ));
                }
            }
        }
    }
    out
}

fn named(target: &str, vendor: &AbsentVendor) -> String {
    format!("{target} (vendor {})", vendor.id)
}

fn missing<'a>(index: &'a VendorIndex, from: &str, id: &str) -> Option<&'a AbsentVendor> {
    match index.target(id) {
        Target::Absent(vendor)
            if is_feature_id(id) && index.may_depend(index.vendor_of(from), &vendor.id) =>
        {
            Some(vendor)
        }
        _ => None,
    }
}

fn chain<'a, 'p>(
    index: &'a VendorIndex,
    parsed: &'p BTreeMap<String, ParsedFeature>,
    from: &'p str,
    path: &mut Vec<&'p str>,
    seen: &mut BTreeSet<&'p str>,
) -> Option<&'a AbsentVendor> {
    if !seen.insert(from) {
        return None;
    }
    let manifest = parsed.get(from)?.manifest.as_ref()?;
    let rel = &manifest.relations;
    for id in rel.requires.iter().chain(&rel.corequires) {
        path.push(id);
        if let Some(vendor) = missing(index, from, id) {
            return Some(vendor);
        }
        if index.may_depend(index.vendor_of(from), index.vendor_of(id))
            && let Some(vendor) = chain(index, parsed, id, path, seen)
        {
            return Some(vendor);
        }
        path.pop();
    }
    None
}
