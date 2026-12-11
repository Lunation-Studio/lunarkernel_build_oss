// SPDX-License-Identifier: Apache-2.0
//! Active feature relations and stable build ordering. Membership never
//! enables a feature: builtin values come from final requests or literal
//! Kconfig defaults, and module values come from the actual make arguments.

use std::collections::{BTreeMap, BTreeSet};

use crate::build::feature::{MANIFEST_FILE, PlannedFeature, module_config_args};
use crate::build::index::VendorIndex;
use crate::build::kconfig::{self, Requested};
use crate::build::manifest;
use crate::build::not_loaded::{self, ModulesNotLoaded};
use crate::build::problem::{Problem, codes};
use crate::config::FeatureMode;
use crate::config::device::ResolvedRelations;
use crate::infra::error::ConfigError;

fn problem(feature: &PlannedFeature, message: String) -> Problem {
    Problem::new(
        codes::E_REL,
        Some(&feature.spec.name),
        format!("{}/{}", feature.spec.name, MANIFEST_FILE),
        message,
    )
}

#[derive(Clone, Copy)]
struct RelationSource<'a> {
    feature: &'a PlannedFeature,
    file: Option<&'a str>,
}

impl RelationSource<'_> {
    fn problem(self, message: String) -> Problem {
        let mut result = problem(self.feature, message);
        if let Some(file) = self.file {
            result.file = file.to_string();
        }
        result
    }
}

/// Validates canonical IDs even when the relation's source is not selected.
pub(crate) fn validate_layers(
    index: &VendorIndex,
    layers: &[ResolvedRelations],
) -> Result<(), ConfigError> {
    let mut problems = Vec::new();
    for layer in layers {
        for id in std::iter::once(&layer.feature)
            .chain(&layer.relations.requires)
            .chain(&layer.relations.conflicts)
        {
            if !index.features.contains_key(id) {
                problems.push(
                    Problem::new(
                        codes::E_REL,
                        Some(&layer.feature),
                        &layer.origin.file,
                        format!(
                            "relations.{} names unknown feature ID {id}{}",
                            layer.feature,
                            index.target_suffix(id)
                        ),
                    )
                    .to_string(),
                );
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::many(problems)
            .with_hint("use existing feature IDs in the reported layer relations"))
    }
}

/// Sorts selected features by `requires`, `optional` and `after`. At each step the
/// earliest ready feature in the original order wins, so an already valid
/// profile retains its order. Only active optional targets contribute edges;
/// `corequires` never contributes an edge.
pub fn order(
    planned: Vec<PlannedFeature>,
    requested: &[Requested],
    layers: &[ResolvedRelations],
) -> Result<Vec<PlannedFeature>, ConfigError> {
    let active = active_features(&planned, requested)?;
    let positions: BTreeMap<&str, usize> = planned
        .iter()
        .enumerate()
        .map(|(i, f)| (f.spec.name.as_str(), i))
        .collect();
    let dependencies: Vec<BTreeSet<usize>> = planned
        .iter()
        .map(|f| {
            f.spec
                .requires
                .iter()
                .chain(
                    f.spec
                        .v2
                        .manifest
                        .relations
                        .optional
                        .iter()
                        .filter(|id| active.get(id.as_str()).copied().unwrap_or(false)),
                )
                .chain(&f.spec.v2.manifest.relations.after)
                .chain(
                    layers
                        .iter()
                        .filter(|r| r.feature == f.spec.name && active[f.spec.name.as_str()])
                        .flat_map(|r| &r.relations.requires),
                )
                .filter_map(|id| positions.get(id.as_str()).copied())
                .collect()
        })
        .collect();
    let mut remaining = dependencies.clone();
    let mut ready: BTreeSet<usize> = remaining
        .iter()
        .enumerate()
        .filter_map(|(i, deps)| deps.is_empty().then_some(i))
        .collect();
    let mut sorted = Vec::new();
    while let Some(i) = ready.pop_first() {
        sorted.push(i);
        for (next, deps) in remaining.iter_mut().enumerate() {
            if deps.remove(&i) && deps.is_empty() {
                ready.insert(next);
            }
        }
    }
    if sorted.len() != planned.len() {
        let cycle = find_cycle(&dependencies).expect("an unfinished topological sort has a cycle");
        let names: Vec<&str> = cycle
            .iter()
            .map(|&i| planned[i].spec.name.as_str())
            .collect();
        let files: BTreeSet<&str> = cycle
            .windows(2)
            .flat_map(|edge| {
                layers.iter().filter_map(|r| {
                    (r.feature == planned[edge[0]].spec.name
                        && active[r.feature.as_str()]
                        && r.relations.requires.contains(&planned[edge[1]].spec.name))
                    .then_some(r.origin.file.as_str())
                })
            })
            .collect();
        let source = RelationSource {
            feature: &planned[cycle[0]],
            file: files.first().copied(),
        };
        return Err(ConfigError::new(
            source.problem(
                format!(
                    "requires/optional/after dependency cycle: {}; use corequires for peers without ordering{}",
                    names.join(" -> "),
                    if files.is_empty() { String::new() } else {
                        format!(" (layer relations: {})", files.into_iter().collect::<Vec<_>>().join(", "))
                    }
                ),
            )
            .to_string(),
        )
        .with_hint("remove an ordering relation in the cycle or use corequires for unordered peers"));
    }
    Ok(sorted.into_iter().map(|i| planned[i].clone()).collect())
}

pub(crate) fn find_cycle(dependencies: &[BTreeSet<usize>]) -> Option<Vec<usize>> {
    fn visit(
        i: usize,
        dependencies: &[BTreeSet<usize>],
        path: &mut Vec<usize>,
        done: &mut BTreeSet<usize>,
    ) -> Option<Vec<usize>> {
        if let Some(start) = path.iter().position(|&p| p == i) {
            let mut cycle = path[start..].to_vec();
            cycle.push(i);
            return Some(cycle);
        }
        if done.contains(&i) {
            return None;
        }
        path.push(i);
        for &next in &dependencies[i] {
            if let Some(cycle) = visit(next, dependencies, path, done) {
                return Some(cycle);
            }
        }
        path.pop();
        done.insert(i);
        None
    }
    let mut done = BTreeSet::new();
    for i in 0..dependencies.len() {
        if let Some(cycle) = visit(i, dependencies, &mut Vec::new(), &mut done) {
            return Some(cycle);
        }
    }
    None
}

fn is_active(
    feature: &PlannedFeature,
    last: &BTreeMap<&str, &Requested>,
) -> Result<bool, Box<Problem>> {
    let Some(enable) = feature.spec.v2.options.get("enable") else {
        return Ok(true);
    };
    let symbol = format!("CONFIG_{}", enable.symbol);
    if feature.mode == FeatureMode::Module {
        return Ok(module_config_args(&feature.spec).iter().any(|arg| {
            kconfig::parse_line(arg).is_some_and(|r| r.symbol == symbol && r.value.is_some())
        }));
    }
    if let Some(request) = last.get(symbol.as_str()) {
        return Ok(request.value.is_some());
    }
    match enable.spec.default.as_ref() {
        None => Ok(false),
        Some(toml::Value::Boolean(value)) => Ok(*value),
        Some(toml::Value::String(value)) if matches!(value.as_str(), "y" | "m" | "n") => {
            Ok(value != "n")
        }
        Some(_) => Err(Box::new(problem(
            feature,
            format!(
                "{} enable {symbol}: the relation checker needs a literal default (y/m/n) or an explicit preset/profile request",
                feature.spec.name
            ),
        ))),
    }
}

/// The planned features whose final `enable` is on (a feature without
/// `enable` is): what the build has active. One whose activity cannot be
/// told (W-OFF) is left out.
pub fn active_names(planned: &[PlannedFeature], requested: &[Requested]) -> BTreeSet<String> {
    let last = kconfig::last_requested(requested);
    planned
        .iter()
        .filter(|f| is_active(f, &last).unwrap_or(false))
        .map(|f| f.spec.name.clone())
        .collect()
}

fn active_features<'a>(
    planned: &'a [PlannedFeature],
    requested: &[Requested],
) -> Result<BTreeMap<&'a str, bool>, ConfigError> {
    let last = kconfig::last_requested(requested);
    planned
        .iter()
        .map(|f| {
            is_active(f, &last)
                .map(|on| (f.spec.name.as_str(), on))
                .map_err(|p| {
                    ConfigError::new(p.to_string())
                        .with_at(crate::infra::error::location(
                            format!("{}/{}", f.spec.name, MANIFEST_FILE),
                            None,
                            None,
                        ))
                        .with_hint("set a literal enable default or request the option explicitly")
                })
        })
        .collect()
}

struct StockModules<'a> {
    index: &'a VendorIndex,
    not_loaded: &'a ModulesNotLoaded,
    layers: &'a [ResolvedRelations],
}

/// Checks active relations against the same final requests used for the
/// build's `.config` assertions, falling back to literal Kconfig defaults.
/// Features without a v2 enable option retain selection semantics; external
/// modules use their generated make arguments. Stock replacements from the
/// index must be available: none may be among the modules the build
/// expects not to load.
pub fn check(
    index: &VendorIndex,
    planned: &[PlannedFeature],
    requested: &[Requested],
    not_loaded: &ModulesNotLoaded,
) -> anyhow::Result<Vec<Problem>> {
    check_with_layers(index, planned, requested, not_loaded, &[])
}

/// Checks layer constraints through the same closure and stock-provider rules.
pub(crate) fn check_with_layers(
    index: &VendorIndex,
    planned: &[PlannedFeature],
    requested: &[Requested],
    not_loaded: &ModulesNotLoaded,
    layers: &[ResolvedRelations],
) -> anyhow::Result<Vec<Problem>> {
    let last = kconfig::last_requested(requested);
    let mut active = BTreeMap::new();
    let mut problems = Vec::new();
    // The relations need every feature's activity; W-OFF, a lint, does not
    // stop them.
    let mut unknown_activity = false;
    for feature in planned {
        let on = match is_active(feature, &last) {
            Ok(on) => on,
            Err(error) => {
                problems.push(*error);
                unknown_activity = true;
                continue;
            }
        };
        active.insert(feature.spec.name.as_str(), on);
        if !on {
            problems.push(Problem::new(
                codes::W_OFF,
                Some(&feature.spec.name),
                format!("{}/{}", feature.spec.name, MANIFEST_FILE),
                format!(
                    "{} is selected but its final enable is n",
                    feature.spec.name
                ),
            ));
        }
    }
    if unknown_activity {
        return Ok(problems);
    }
    let stock = StockModules {
        index,
        not_loaded,
        layers,
    };
    let selected: BTreeMap<&str, (&PlannedFeature, bool)> = planned
        .iter()
        .map(|f| (f.spec.name.as_str(), (f, active[f.spec.name.as_str()])))
        .collect();
    contributions(index, planned, &selected, &mut problems);
    for feature in planned {
        if !active[feature.spec.name.as_str()] {
            continue;
        }
        requires(
            RelationSource {
                feature,
                file: None,
            },
            feature,
            &selected,
            &stock,
            &mut vec![feature.spec.name.as_str()],
            &mut BTreeSet::new(),
            &mut problems,
        )?;
        let v2 = &feature.spec.v2;
        let mut left_out = BTreeSet::new();
        for target in &v2.manifest.relations.optional {
            if feature.mode == FeatureMode::Module {
                // Module builds keep stock hard imports; requires() checks
                // optional membership and stock availability for this form.
                continue;
            }
            if let Some(reason) = index.absent_reason(target)
                && left_out.insert(target.as_str())
            {
                let name = &feature.spec.name;
                problems.push(Problem::new(
                    codes::N_OFF,
                    Some(name),
                    format!("{name}/{MANIFEST_FILE}"),
                    format!("{name}: optional {target} is left out: {reason}"),
                ));
            }
            if let Some((next, true)) = selected.get(target.as_str())
                && feature.mode == FeatureMode::Builtin
                && next.mode == FeatureMode::Module
            {
                problems.push(problem(
                    feature,
                    format!(
                        "{} optional {target}: builtin {} cannot require module {target}",
                        feature.spec.name, feature.spec.name
                    ),
                ));
            }
        }
        for target in &v2.manifest.relations.corequires {
            if !active.get(target.as_str()).copied().unwrap_or(false) {
                if let Some(result) = stock_stand_in(
                    &stock,
                    RelationSource {
                        feature,
                        file: None,
                    },
                    target,
                    "corequires",
                )? {
                    problems.push(result);
                    continue;
                }
                let state = if selected.contains_key(target.as_str()) {
                    "selected but inactive (final enable is n)"
                } else {
                    "not selected"
                };
                problems.push(problem(
                    feature,
                    format!(
                        "{} corequires {target}, which is {state}{}",
                        feature.spec.name,
                        index.target_suffix(target)
                    ),
                ));
            }
        }
        for target in &v2.manifest.relations.conflicts {
            if active.get(target.as_str()).copied().unwrap_or(false) {
                problems.push(problem(
                    feature,
                    format!(
                        "{} conflicts with {target}, which is active too",
                        feature.spec.name
                    ),
                ));
            }
        }
        for layer in layers.iter().filter(|r| r.feature == feature.spec.name) {
            for target in &layer.relations.conflicts {
                if active.get(target.as_str()).copied().unwrap_or(false) {
                    problems.push(
                        RelationSource {
                            feature,
                            file: Some(&layer.origin.file),
                        }
                        .problem(format!(
                            "{} conflicts with {target}, which is active too",
                            feature.spec.name
                        )),
                    );
                }
            }
        }
    }
    Ok(problems)
}

/// A contributor builds into its host's object, so both must be selected in
/// the same mode; and one device carries the contributions of one OEM only,
/// so active contributors of a host that belong to two different member
/// vendors (an OEM is a member vendor) conflict, whatever vendor the host
/// belongs to. Contributors of the root vendor are not grouped. Requires
/// covers a host that is not selected or inactive.
fn contributions(
    index: &VendorIndex,
    planned: &[PlannedFeature],
    selected: &BTreeMap<&str, (&PlannedFeature, bool)>,
    problems: &mut Vec<Problem>,
) {
    let mut members: BTreeMap<&str, Vec<(&str, &PlannedFeature)>> = BTreeMap::new();
    for feature in planned {
        let Some(host) = feature.spec.host() else {
            continue;
        };
        let active = selected
            .get(feature.spec.name.as_str())
            .is_some_and(|(_, on)| *on);
        // No stock stand-in: the contributor's sources need the host's
        // object, whatever its own activity.
        let name = &feature.spec.name;
        let mode = feature.mode.as_str();
        let message = match selected.get(host) {
            None => Some(match index.absent_reason(host) {
                Some(reason) => {
                    format!("{name} contributes to {host}, which is not available: {reason}")
                }
                None => format!(
                    "{name} contributes to {host}, which is not selected; select it in {mode} mode"
                ),
            }),
            Some((target, _)) if target.mode != feature.mode => Some(format!(
                "{name} contributes to {host}: {mode} {name} cannot contribute to {} {host}; select both in the same mode",
                target.mode.as_str()
            )),
            Some((_, false)) if active => Some(format!(
                "{name} contributes to {host}, which is selected but inactive (final enable is n)"
            )),
            _ => None,
        };
        if let Some(message) = message {
            problems.push(problem(feature, message));
        }
        if let Some(vendor) = index
            .vendor_entry_of(name)
            .filter(|vendor| active && vendor.member_of.is_some())
        {
            members
                .entry(host)
                .or_default()
                .push((vendor.id(), feature));
        }
    }
    for (host, list) in members {
        let (first_vendor, first) = list[0];
        for (vendor, feature) in &list[1..] {
            if *vendor != first_vendor {
                problems.push(problem(
                    feature,
                    format!(
                        "{} and {} both contribute to {host} but belong to different member vendors ({vendor}, {first_vendor}); only one member vendor's contributions may be active",
                        feature.spec.name, first.spec.name
                    ),
                ));
            }
        }
    }
}

fn stock_stand_in(
    stock: &StockModules<'_>,
    source: RelationSource<'_>,
    target: &str,
    relation: &str,
) -> anyhow::Result<Option<Problem>> {
    let modules = replaced_modules(stock.index, target)?;
    if modules.is_empty() {
        return Ok(None);
    }
    let blocked: Vec<_> = modules
        .iter()
        .filter(|name| {
            stock
                .not_loaded
                .names
                .contains(&not_loaded::normalize(name))
        })
        .cloned()
        .collect();
    if !blocked.is_empty() {
        return Ok(Some(source.problem(format!(
            "{} {relation} {target}: stock module(s) {} are among the modules the build expects not to load",
            source.feature.spec.name,
            blocked.join(", ")
        ))));
    }
    Ok(Some(Problem::new(
        codes::N_STOCK,
        Some(&source.feature.spec.name),
        source
            .file
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}/{}", source.feature.spec.name, MANIFEST_FILE)),
        format!(
            "{} {relation} {target}: satisfied by stock module(s) {}",
            source.feature.spec.name,
            modules.join(", ")
        ),
    )))
}

/// Whether `target` can only be built in and replaces no stock module. A module
/// source's optional relation to such a target is no hard import: while the
/// target is inactive its symbol is unset and the source references nothing of
/// it, and while it is active its symbols are in vmlinux.
fn builtin_only(index: &VendorIndex, target: &str) -> anyhow::Result<bool> {
    let Some(indexed) = index.features.get(target) else {
        return Ok(false);
    };
    let parsed = manifest::parse(indexed, manifest::vendor_in(index, target), &mut Vec::new())?;
    Ok(parsed
        .manifest
        .as_ref()
        .is_some_and(|m| m.support.modes == [FeatureMode::Builtin])
        && !parsed.replaces_unresolved()
        && parsed.replaced_modules().is_empty())
}

/// The stock modules feature `target` of `index` replaces; empty when it is
/// not in the index.
fn replaced_modules(index: &VendorIndex, target: &str) -> anyhow::Result<Vec<String>> {
    let Some(indexed) = index.features.get(target) else {
        return Ok(Vec::new());
    };
    let parsed = manifest::parse(indexed, manifest::vendor_in(index, target), &mut Vec::new())?;
    Ok(parsed.replaced_modules())
}

fn requires<'a>(
    root: RelationSource<'a>,
    feature: &'a PlannedFeature,
    selected: &BTreeMap<&str, (&'a PlannedFeature, bool)>,
    stock: &StockModules<'a>,
    chain: &mut Vec<&'a str>,
    visited: &mut BTreeSet<(&'a str, Option<&'a str>)>,
    problems: &mut Vec<Problem>,
) -> anyhow::Result<()> {
    // A manifest path must not hide the provenance of a shared layer dependency.
    if !visited.insert((feature.spec.name.as_str(), root.file)) {
        return Ok(());
    }
    // Out-of-tree modules retain hard imports even for optional providers,
    // except built-in-only ones (see `builtin_only`).
    // The host of a contributor is checked by `contributions` alone.
    let host = feature.spec.host();
    for (relation, target, file) in feature
        .spec
        .requires
        .iter()
        .map(|id| ("requires", id))
        .chain(
            feature
                .spec
                .v2
                .manifest
                .relations
                .optional
                .iter()
                .filter(|_| feature.mode == FeatureMode::Module)
                .map(|id| ("optional", id)),
        )
        .map(|(relation, target)| (relation, target, None))
        .chain(
            stock
                .layers
                .iter()
                .filter(|r| r.feature == feature.spec.name)
                .flat_map(|r| {
                    r.relations
                        .requires
                        .iter()
                        .map(|id| ("requires", id, Some(r.origin.file.as_str())))
                }),
        )
    {
        if file.is_none() && host == Some(target.as_str()) {
            continue;
        }
        let root = RelationSource {
            file: file.or(root.file),
            ..root
        };
        if !selected.get(target.as_str()).is_some_and(|(_, on)| *on)
            && feature.mode == FeatureMode::Module
        {
            if relation == "optional" && builtin_only(stock.index, target)? {
                continue;
            }
            if let Some(result) = stock_stand_in(
                stock,
                RelationSource {
                    feature,
                    file: root.file,
                },
                target,
                relation,
            )? {
                problems.push(result);
                continue;
            }
        }
        chain.push(target);
        let path = chain.join(" -> ");
        match selected.get(target.as_str()) {
            None => problems.push(root.problem(match stock.index.absent_reason(target) {
                Some(reason) => {
                    format!("{relation} chain {path}: {target} is not available: {reason}")
                }
                None => format!("{relation} chain {path}: {target} is not selected"),
            })),
            Some((_, false)) => problems.push(root.problem(format!(
                "{relation} chain {path}: {target} is selected but inactive (final enable is n)"
            ))),
            Some((next, true)) => {
                if feature.mode == FeatureMode::Builtin && next.mode == FeatureMode::Module {
                    problems.push(root.problem(format!(
                        "requires chain {path}: builtin {} cannot require module {target}",
                        feature.spec.name
                    )));
                }
                requires(root, next, selected, stock, chain, visited, problems)?;
            }
        }
        chain.pop();
    }
    Ok(())
}
