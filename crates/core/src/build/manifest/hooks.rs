// SPDX-License-Identifier: Apache-2.0
//! Rust hook handlers (`#[lunar::hook]`) and the legacy C bridge macros. Native restricted
//! registrations use NULL C data; legacy bridges retain their caller's data.

use std::collections::{BTreeMap, BTreeSet};

use lunar_plugin_api::scan::HookSites;

use crate::build::index::IndexedFeature;

use super::check::Site;

/// Finds declarations not already represented by a literal C registration,
/// from the hook sites `found` of `feature`'s sources: the Rust handlers and
/// the legacy C bridge macros.
/// A Rust `bridge` only exports a trampoline, so its C owner supplies the site.
pub(super) fn registrations(
    feature: &IndexedFeature,
    found: &HookSites,
    restricted: bool,
    direct_probes: &BTreeSet<(String, String, String)>,
) -> BTreeMap<String, Vec<Site>> {
    let prefix = if restricted {
        "android_rvh_"
    } else {
        "android_vh_"
    };
    let mut bridges: BTreeMap<(String, String), Vec<Site>> = BTreeMap::new();
    let mut rust = Vec::new();
    for found in &found.files {
        let file = feature.file(&found.path);
        if !found.path.ends_with(".rs") {
            for site in &found.sites {
                let Some(name) = site.hook.strip_prefix(prefix) else {
                    continue;
                };
                let id = site.symbol.as_deref().unwrap_or(&site.hook);
                bridges
                    .entry((name.to_string(), id.to_string()))
                    .or_default()
                    .push(Site {
                        file: file.clone(),
                        line: site.line as usize,
                        null_data: false,
                    });
            }
            continue;
        }
        // `#[lunar::hook(HOOK[, symbol = ID][, permanent | abi | bridge])]` on the handler. The
        // catalogue and permanent forms register with NULL C data; an abi hook keeps its
        // caller's data through the legacy C bridge; a bridge is registered by its C owner.
        for site in &found.sites {
            let Some(name) = site.hook.strip_prefix(prefix) else {
                continue;
            };
            if site.bridge {
                continue;
            }
            let id = site.symbol.as_deref().unwrap_or(&site.hook);
            rust.push((
                name.to_string(),
                id.to_string(),
                Site {
                    file: file.clone(),
                    line: site.line as usize,
                    null_data: !site.abi,
                },
            ));
        }
    }
    let mut hooks: BTreeMap<String, Vec<Site>> = BTreeMap::new();
    for (hook, id, site) in rust {
        if site.null_data || !bridges.contains_key(&(hook.clone(), id)) {
            hooks.entry(hook).or_default().push(site);
        }
    }
    for (key, sites) in bridges {
        // C may instantiate a helper but call its probe directly with NULL,
        // as some features do. Its static probe belongs to that C file;
        // a call in a not_built alternative must not suppress this helper.
        let sites = sites.into_iter().filter(|site| {
            !direct_probes.contains(&(key.0.clone(), key.1.clone(), site.file.clone()))
        });
        hooks.entry(key.0.clone()).or_default().extend(sites);
    }
    hooks
}

/// `hooks` without the sites in files that the feature lists in `[flags] not_built` (relative
/// to the feature), as the restricted hook capacity rule counts them; a hook left without sites
/// is dropped.
pub(super) fn without_not_built(
    feature: &IndexedFeature,
    hooks: BTreeMap<String, Vec<Site>>,
    not_built: &[String],
) -> BTreeMap<String, Vec<Site>> {
    hooks
        .into_iter()
        .filter_map(|(hook, mut sites)| {
            sites.retain(|site| !not_built.iter().any(|path| site.file == feature.file(path)));
            (!sites.is_empty()).then_some((hook, sites))
        })
        .collect()
}
