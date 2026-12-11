// SPDX-License-Identifier: Apache-2.0
//! `module_groups` of the board layers: the module groups a device builds,
//! and the kernel config values each group is built with.
//!
//! A layer (SoC, OEM, OEM OS version, device, stock; not a profile) writes
//! `module_groups = { "<group ID>" = { config = { CONFIG_X = "m" } } }`. A
//! group is selected when any layer lists it; a later layer's value of a
//! key wins, recording the values it replaces. A group ID is either a
//! directory of the vendor repository holding `group.toml` (lunar builds
//! it) or `groups/<vendor>/<directory>`, a group of a source repository
//! vendor that `lunar.lock` records for the device's KMI branch with the
//! commit and who builds it (lunar for a `group.toml` with `[msm]`, the
//! scripts otherwise). Loading the project checks the IDs only; the lock is
//! looked up where a device is merged ([`merge`]), so `lunar vendor lock`
//! still runs on a project whose lock lacks a group. The selected features
//! add their `[integrate]
//! module_group_config` to every group; a feature value that differs from a
//! layer's value of the same key is an error ([`CONFLICT`]).
//!
//! The output types ([`ResolvedGroup`] and its parts) are shared by `lunar
//! profile show --resolved` (`module_groups`) and `lunar device show
//! --resolved` (`module_group_configs`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use toml::Spanned;

use super::device::{Origin, ResolvedSkip};
use super::features::Lines;
use super::lock::{Lock, is_source_group_id};
use super::{Problems, ProjectConfig};
use crate::infra::error::ConfigError;

/// The start of every group ID of a source repository.
pub const SOURCE_GROUP_PREFIX: &str = "groups/";

/// The error code of a feature value that differs from a layer's value of
/// the same key of a group's config.
pub const CONFLICT: &str = "module_groups.conflict";

/// `module_groups` of one `[kernel."<branch>"]` table: group ID to entry.
pub type ModuleGroups = BTreeMap<String, GroupEntry>;

/// The entry of one group in a layer.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupEntry {
    /// Kernel config symbol (with `CONFIG_`) to value, as in a `.bzl`
    /// config dictionary.
    #[serde(default)]
    pub config: BTreeMap<String, Spanned<String>>,
}

/// A group of a source repository vendor as `lunar.lock` records it for
/// one KMI branch.
#[derive(Debug, Clone)]
pub struct SourceGroup {
    /// The vendor whose repository holds the group.
    pub vendor: String,
    /// The group's directory in that repository.
    pub path: String,
    /// The vendor's commit for the branch.
    pub commit: String,
    pub builder: BuiltBy,
    pub(crate) lock_mismatch: Option<ConfigError>,
}

/// The groups of source repository vendors, by group ID and KMI branch.
pub type SourceGroups = BTreeMap<(String, String), SourceGroup>;

/// The groups `lock` records.
pub fn source_groups(lock: &Lock, project: &ProjectConfig) -> SourceGroups {
    lock.groups
        .iter()
        .map(|group| {
            let lock_mismatch = lock
                .vendor_at(group.vendor(), &group.branch)
                .and_then(|row| row.branch_declaration(project).err());
            (
                (group.id.clone(), group.branch.clone()),
                SourceGroup {
                    vendor: group.vendor().to_string(),
                    path: group.path.clone(),
                    commit: group.commit.clone(),
                    builder: group.builder,
                    lock_mismatch,
                },
            )
        })
        .collect()
}

/// Whether `key` is a config key of a group: `CONFIG_` and upper-case
/// letters, digits and `_`.
pub fn is_config_key(key: &str) -> bool {
    key.strip_prefix("CONFIG_").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    })
}

/// The problem with `value` as a config value of a group, if any: it is
/// written into a `.config` fragment line, so it holds no control
/// character (a newline would start another line).
pub fn value_problem(value: &str) -> Option<&'static str> {
    value
        .chars()
        .any(char::is_control)
        .then_some("must not contain a newline or another control character")
}

/// Whether `id` names a directory of the vendor repository.
fn is_vendor_dir(id: &str) -> bool {
    !id.is_empty()
        && id
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Checks the `module_groups` of a layer's `[kernel."<branch>"]` table.
/// A group of a source repository vendor is checked for its ID only:
/// whether the lock has it is checked where a device is merged
/// ([`merge`]), so a stale lock does not stop the project from loading.
pub(crate) fn validate(branch: &str, groups: &ModuleGroups, p: &mut Problems) {
    for (id, entry) in groups {
        let key = format!("kernel.{branch}.module_groups.{id:?}");
        if id.starts_with(SOURCE_GROUP_PREFIX) {
            if !is_source_group_id(id) {
                p.push(format!(
                    "{key}: {id:?} must look like {SOURCE_GROUP_PREFIX}<vendor>/<directory> (letters, digits, '.', '_', '+' and '-' in each part)"
                ));
            }
        } else if !is_vendor_dir(id) {
            p.push(format!(
                "{key}: {id:?} is neither a directory of the vendor repository nor a group of a source repository vendor ({SOURCE_GROUP_PREFIX}<vendor>/<directory>)"
            ));
        }
        for (config, value) in &entry.config {
            if !is_config_key(config) {
                p.push(format!(
                    "{key}.config key {config:?} must be CONFIG_ followed by upper-case letters, digits and '_'"
                ));
            }
            if let Some(problem) = value_problem(value.get_ref()) {
                p.push(format!("{key}.config.{config}: the value {problem}"));
            }
        }
    }
}

/// One group of a layer, as written.
#[derive(Debug, Clone, Serialize)]
pub struct LayerGroup {
    pub id: String,
    /// In file order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<LayerGroupValue>,
}

/// One config value of a group in a layer.
#[derive(Debug, Clone, Serialize)]
pub struct LayerGroupValue {
    pub key: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// The groups of a layer in ID order, their values in file order.
pub fn layer_groups(groups: Option<&ModuleGroups>, lines: Option<&Lines>) -> Vec<LayerGroup> {
    groups
        .into_iter()
        .flatten()
        .map(|(id, entry)| {
            let mut config: Vec<_> = entry.config.iter().collect();
            config.sort_by_key(|(_, value)| value.span().start);
            LayerGroup {
                id: id.clone(),
                config: config
                    .into_iter()
                    .map(|(key, value)| LayerGroupValue {
                        key: key.clone(),
                        value: value.get_ref().clone(),
                        line: lines.and_then(|l| l.line(Some(value.span().start))),
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Who builds a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuiltBy {
    /// A group of the vendor repository, built by `lunar build`.
    Lunar,
    /// A group of a source repository, built by the scripts that read
    /// `lunar profile show --resolved`.
    Scripts,
}

/// Where a group is: a directory of the vendor repository (`vendor_dir`),
/// or the directory `path` of a source repository vendor at the commit
/// `lunar.lock` records for `branch`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GroupLocation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Where a value of a group comes from: a board layer (`soc`, `oem`, `os`,
/// `device`, `stock`) with its file, or `feature` with the feature's
/// manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValueOrigin {
    pub layer: String,
    pub file: String,
}

impl ValueOrigin {
    fn of(origin: &Origin) -> Self {
        Self {
            layer: origin.layer.as_str().to_string(),
            file: origin.file.clone(),
        }
    }

    fn feature(file: &str) -> Self {
        Self {
            layer: FEATURE_LAYER.to_string(),
            file: file.to_string(),
        }
    }
}

/// The `layer` of a value a feature gives.
pub const FEATURE_LAYER: &str = "feature";

/// A merged config value of a group.
#[derive(Debug, Clone, Serialize)]
pub struct GroupValue {
    pub key: String,
    pub value: String,
    #[serde(flatten)]
    pub origin: ValueOrigin,
    /// The line in `file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Earlier layers whose value this one replaces.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<ValueOrigin>,
}

/// A module a group does not build, and why.
#[derive(Debug, Clone, Serialize)]
pub struct GroupExclude {
    pub module: String,
    pub reason: String,
    #[serde(flatten)]
    pub origin: ValueOrigin,
}

/// A selected group with its merged config.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedGroup {
    pub id: String,
    pub location: GroupLocation,
    pub built_by: BuiltBy,
    /// One value per key, the last layer's (or a feature's), in first-seen
    /// order.
    pub config: Vec<GroupValue>,
    /// The `module_load.skip` entries of the layers, then the modules the
    /// selected builtin features replace (`[stock] replaces`).
    pub exclude_modules: Vec<GroupExclude>,
}

/// Where the group `id` of the layer in `file` is for `branch`, and who
/// builds it; a problem when it is a group of a source repository vendor
/// that `sources` (the groups of `lunar.lock`, or why they are not known)
/// does not have for `branch`.
fn locate(
    id: &str,
    file: &str,
    branch: &str,
    sources: Result<&SourceGroups, &str>,
) -> Result<(GroupLocation, BuiltBy), ConfigError> {
    if !id.starts_with(SOURCE_GROUP_PREFIX) {
        let location = GroupLocation {
            vendor_dir: Some(id.to_string()),
            ..GroupLocation::default()
        };
        return Ok((location, BuiltBy::Lunar));
    }
    let key = format!("{file}: kernel.{branch}.module_groups.{id:?}");
    let sources = sources.map_err(|why| {
        ConfigError::new(format!(
            "{key}: module group {id} is not known because {why}; run `lunar vendor lock`"
        ))
    })?;
    if let Some(source) = sources.get(&(id.to_string(), branch.to_string())) {
        if let Some(err) = &source.lock_mismatch {
            return Err(err.clone());
        }
        let location = GroupLocation {
            vendor: Some(source.vendor.clone()),
            branch: Some(branch.to_string()),
            path: Some(source.path.clone()),
            commit: Some(source.commit.clone()),
            ..GroupLocation::default()
        };
        return Ok((location, source.builder));
    }
    let others: Vec<(&str, &SourceGroup)> = sources
        .iter()
        .filter(|((other, _), _)| other == id)
        .map(|((_, b), source)| (b.as_str(), source))
        .collect();
    Err(ConfigError::new(match others.first() {
        Some((_, source)) => format!(
            "{key}: group {id} of vendor {} is locked for {}, not {branch}",
            source.vendor,
            others
                .iter()
                .map(|(b, _)| *b)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => format!(
            "{key}: no vendor locked for {branch} has module group {id}; run `lunar vendor lock`"
        ),
    }))
}

/// Merges the groups of the layers for `branch`, in layer order. `skips`
/// is the merged `module_load.skip`, which every group excludes. A group
/// of a source repository vendor is located in `sources`, the groups of
/// `lunar.lock` (`Err` says why they are not known); one it does not have
/// for `branch` is a problem of the second value, and has no location.
pub fn merge(
    layers: &[(&Origin, &[LayerGroup])],
    branch: &str,
    sources: Result<&SourceGroups, &str>,
    skips: &[ResolvedSkip],
) -> (Vec<ResolvedGroup>, Vec<ConfigError>) {
    let mut groups: BTreeMap<&str, ResolvedGroup> = BTreeMap::new();
    let mut problems = Vec::new();
    for (origin, listed) in layers {
        for group in *listed {
            let merged = groups.entry(&group.id).or_insert_with(|| {
                let (location, built_by) = match locate(&group.id, &origin.file, branch, sources) {
                    Ok(found) => found,
                    Err(problem) => {
                        problems.push(problem);
                        (GroupLocation::default(), BuiltBy::Scripts)
                    }
                };
                ResolvedGroup {
                    id: group.id.clone(),
                    location,
                    built_by,
                    config: Vec::new(),
                    exclude_modules: skips
                        .iter()
                        .map(|skip| GroupExclude {
                            module: skip.module.clone(),
                            reason: skip.reason.clone(),
                            origin: ValueOrigin::of(&skip.origin),
                        })
                        .collect(),
                }
            });
            for value in &group.config {
                let entry = GroupValue {
                    key: value.key.clone(),
                    value: value.value.clone(),
                    origin: ValueOrigin::of(origin),
                    line: value.line,
                    overrides: Vec::new(),
                };
                match merged.config.iter_mut().find(|v| v.key == value.key) {
                    Some(existing) => {
                        let mut overrides = std::mem::take(&mut existing.overrides);
                        overrides.push(existing.origin.clone());
                        *existing = GroupValue { overrides, ..entry };
                    }
                    None => merged.config.push(entry),
                }
            }
        }
    }
    (groups.into_values().collect(), problems)
}

/// What one selected feature gives every group: its `[integrate]
/// module_group_config` and, for a builtin feature, the modules it
/// replaces.
#[derive(Debug, Clone)]
pub struct FeatureContribution {
    pub id: String,
    /// The feature's manifest, relative to the vendor repository.
    pub file: String,
    /// Key, value and line in `file`, in file order.
    pub config: Vec<(String, String, Option<usize>)>,
    /// Empty for a feature in module mode.
    pub replaces_modules: Vec<String>,
}

/// `file:line`, or `file` without a line.
fn place(file: &str, line: Option<usize>) -> String {
    match line {
        Some(line) => format!("{file}:{line}"),
        None => file.to_string(),
    }
}

/// Adds the contributions of the selected features, in plan order, to every
/// group. A value equal to the one a group already has leaves it as it is;
/// a different one is a [`CONFLICT`] error naming both places.
pub fn apply_features(
    groups: &mut [ResolvedGroup],
    features: &[FeatureContribution],
) -> Result<(), ConfigError> {
    let mut problems = Vec::new();
    for group in groups.iter_mut() {
        for feature in features {
            for (key, value, line) in &feature.config {
                match group.config.iter().find(|v| &v.key == key) {
                    Some(existing) if &existing.value == value => {}
                    Some(existing) => problems.push(format!(
                        "{CONFLICT}: feature {} sets {key}={value} for module group {} ({}), but {} ({}) sets {key}={}",
                        feature.id,
                        group.id,
                        place(&feature.file, *line),
                        existing.origin.layer,
                        place(&existing.origin.file, existing.line),
                        existing.value
                    )),
                    None => group.config.push(GroupValue {
                        key: key.clone(),
                        value: value.clone(),
                        origin: ValueOrigin::feature(&feature.file),
                        line: *line,
                        overrides: Vec::new(),
                    }),
                }
            }
            for module in &feature.replaces_modules {
                if !group.exclude_modules.iter().any(|e| &e.module == module) {
                    group.exclude_modules.push(GroupExclude {
                        module: module.clone(),
                        reason: format!("replaced by the builtin feature {}", feature.id),
                        origin: ValueOrigin::feature(&feature.file),
                    });
                }
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(ConfigError::many(problems)
        .with_code(CONFLICT)
        .with_hint("remove the key from the board layer or stop selecting the feature: a feature's module_group_config and a layer may give a key of a module group the same value only")
        .with_next("lunar profile show <profile> --resolved --origin"))
}

/// The lines of the values of a resolved group, which only `--origin`
/// shows.
pub fn strip_lines(groups: &mut [ResolvedGroup]) {
    for value in groups.iter_mut().flat_map(|g| &mut g.config) {
        value.line = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::device::Layer;

    fn origin(layer: Layer, file: &str) -> Origin {
        Origin {
            layer,
            file: file.to_string(),
        }
    }

    fn group(id: &str, config: &[(&str, &str, usize)]) -> LayerGroup {
        LayerGroup {
            id: id.to_string(),
            config: config
                .iter()
                .map(|(key, value, line)| LayerGroupValue {
                    key: key.to_string(),
                    value: value.to_string(),
                    line: Some(*line),
                })
                .collect(),
        }
    }

    fn sources() -> SourceGroups {
        [(
            ("groups/v/soc".to_string(), "b".to_string()),
            SourceGroup {
                vendor: "v".to_string(),
                path: "soc".to_string(),
                commit: "c".repeat(40),
                builder: BuiltBy::Scripts,
                lock_mismatch: None,
            },
        )]
        .into()
    }

    fn merge_b(layers: &[(&Origin, &[LayerGroup])]) -> Vec<ResolvedGroup> {
        let (groups, problems) = merge(layers, "b", Ok(&sources()), &[]);
        assert!(problems.is_empty(), "{problems:?}");
        groups
    }

    #[test]
    fn config_keys_and_values() {
        assert!(is_config_key("CONFIG_SCHED_WALT"));
        assert!(is_config_key("CONFIG_A1_B"));
        for bad in [
            "SCHED_WALT",
            "CONFIG_",
            "CONFIG_sched",
            "CONFIG_A-B",
            "config_A",
        ] {
            assert!(!is_config_key(bad), "{bad}");
        }
        assert!(value_problem("m").is_none());
        assert!(value_problem("\"a b\"").is_none());
        assert!(value_problem("y\nCONFIG_X=y").is_some());
        assert!(value_problem("y\t").is_some());
    }

    #[test]
    fn groups_of_source_repositories_are_located_by_the_lock() {
        let soc = origin(Layer::Soc, "boards/soc/v/s.toml");
        let listed = [group("groups/v/soc", &[]), group("drivers/wlan", &[])];
        let merged = merge_b(&[(&soc, &listed)]);
        let ids: Vec<_> = merged.iter().map(|g| (g.id.as_str(), g.built_by)).collect();
        assert_eq!(
            ids,
            [
                ("drivers/wlan", BuiltBy::Lunar),
                ("groups/v/soc", BuiltBy::Scripts)
            ]
        );
        assert_eq!(
            merged[0].location.vendor_dir.as_deref(),
            Some("drivers/wlan")
        );
        assert_eq!(
            merged[1].location,
            GroupLocation {
                vendor_dir: None,
                vendor: Some("v".to_string()),
                branch: Some("b".to_string()),
                path: Some("soc".to_string()),
                commit: Some("c".repeat(40)),
            }
        );
    }

    #[test]
    fn a_group_the_lock_lacks_for_the_branch_is_a_problem() {
        let soc = origin(Layer::Soc, "boards/soc/v/s.toml");
        let listed = [group("groups/v/soc", &[]), group("groups/v/nfc", &[])];
        let (groups, problems) = merge(&[(&soc, &listed)], "other", Ok(&sources()), &[]);
        assert_eq!(
            problems.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "boards/soc/v/s.toml: kernel.other.module_groups.\"groups/v/soc\": group groups/v/soc of vendor v is locked for b, not other",
                "boards/soc/v/s.toml: kernel.other.module_groups.\"groups/v/nfc\": no vendor locked for other has module group groups/v/nfc; run `lunar vendor lock`",
            ]
        );
        assert!(
            groups
                .iter()
                .all(|g| g.location == GroupLocation::default())
        );
        // Without a readable lock no group of a source repository is known,
        // and the problem says why.
        let (_, problems) = merge(
            &[(&soc, &listed[..1])],
            "b",
            Err("lunar.lock does not exist"),
            &[],
        );
        assert_eq!(
            problems.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "boards/soc/v/s.toml: kernel.b.module_groups.\"groups/v/soc\": module group groups/v/soc is not known because lunar.lock does not exist; run `lunar vendor lock`"
            ]
        );
    }

    fn walt(value: &str) -> FeatureContribution {
        FeatureContribution {
            id: "sched/walt".to_string(),
            file: "sched/walt/manifest.toml".to_string(),
            config: vec![("CONFIG_SCHED_WALT".to_string(), value.to_string(), Some(40))],
            replaces_modules: vec!["sched_walt".to_string()],
        }
    }

    #[test]
    fn features_add_their_values_and_replaced_modules_to_every_group() {
        let soc = origin(Layer::Soc, "boards/soc/v/s.toml");
        let listed = [group("groups/v/soc", &[]), group("drivers/wlan", &[])];
        let mut merged = merge_b(&[(&soc, &listed)]);
        apply_features(&mut merged, &[walt("y")]).unwrap();
        for group in &merged {
            assert_eq!(group.config.len(), 1);
            assert_eq!(group.config[0].value, "y");
            assert_eq!(group.config[0].origin.layer, FEATURE_LAYER);
            assert_eq!(group.config[0].origin.file, "sched/walt/manifest.toml");
            assert_eq!(group.exclude_modules[0].module, "sched_walt");
        }
        // Without the feature the groups have neither.
        let unselected = merge_b(&[(&soc, &listed)]);
        assert!(unselected.iter().all(|g| g.config.is_empty()));
        assert!(unselected.iter().all(|g| g.exclude_modules.is_empty()));
    }

    #[test]
    fn a_feature_value_that_differs_from_a_layer_is_a_conflict() {
        let soc = origin(Layer::Soc, "boards/soc/v/s.toml");
        let listed = [group("groups/v/soc", &[("CONFIG_SCHED_WALT", "n", 12)])];
        let mut merged = merge_b(&[(&soc, &listed)]);
        let err = apply_features(&mut merged, &[walt("y")]).unwrap_err();
        assert_eq!(err.details.code, Some(CONFLICT));
        assert_eq!(
            err.problems,
            [
                "module_groups.conflict: feature sched/walt sets CONFIG_SCHED_WALT=y for module group groups/v/soc (sched/walt/manifest.toml:40), but soc (boards/soc/v/s.toml:12) sets CONFIG_SCHED_WALT=n"
            ]
        );
        // The same value is no conflict, and the layer's entry stays.
        let listed = [group("groups/v/soc", &[("CONFIG_SCHED_WALT", "y", 12)])];
        let mut merged = merge_b(&[(&soc, &listed)]);
        apply_features(&mut merged, &[walt("y")]).unwrap();
        assert_eq!(merged[0].config[0].origin.layer, "soc");
    }
}
