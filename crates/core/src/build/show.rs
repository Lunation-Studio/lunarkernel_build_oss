// SPDX-License-Identifier: Apache-2.0
//! `lunar profile list` and `lunar profile show`: the profiles of a
//! project, a profile as written, or what a build of it would
//! use (features in build order, config fragment lines, the modules it
//! expects not to load), each
//! item with the layer it comes from. Nothing is built and no kernel source
//! is read; the vendor source is indexed and the selected features are
//! exported to a scratch directory to be planned like a build does.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::build::feature;
use crate::build::index::VendorIndex;
use crate::build::vendor::{self, VendorInput, VendorRecord};
use crate::build::{
    ResolvedFeatures, build_profile, levels, not_loaded, profile_fragments, resolve_features_with,
};
use crate::config::device::{
    Layer, ResolvedDevice, ResolvedFeature, ResolvedRelations, ResolvedSetting, profile_layer,
};
use crate::config::module_groups::{self, ResolvedGroup};
use crate::config::{FeatureMode, Profile, Project, Source};
use crate::device::boot::{self, BootArg};
use crate::infra::home::Home;
use crate::plugin::hook::BuildHooks;

pub const PROFILE_SCHEMA_VERSION: u32 = 1;

/// Where a resolved item comes from: a device layer (`soc`, `oem`,
/// `device`), `profile`, `feature` (a feature's `config`), `key` (a
/// feature that a key of the profile selects), `plugin` (a feature that a
/// plan hook selects, an option that a configure hook sets), or `auto`
/// (added by the build: a dependency or a capability provider).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemOrigin {
    pub layer: String,
    pub file: String,
    /// The line in `file`, with `profile show --origin` only. It is written
    /// as `file_line`: the items that flatten an origin have their own
    /// `line` (a fragment line's text).
    #[serde(rename = "file_line", skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownFeature {
    pub id: String,
    /// The vendor the feature belongs to.
    pub vendor: String,
    /// The lunar.toml entry ID of the repository the feature comes from;
    /// none for lunar's repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The name as written in its layer (an alias when it differs from
    /// `id`).
    pub name: String,
    pub mode: FeatureMode,
    #[serde(flatten)]
    pub origin: ItemOrigin,
    /// The layer that wrote the mode, with `profile show --origin` only;
    /// none for the default mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_origin: Option<ItemOrigin>,
    /// The merged `config` values the layers give the feature.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<ResolvedSetting>,
    /// The merged `params` values the layers give the feature.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ResolvedSetting>,
    /// Every reason the feature is in the plan: the layers first, then the
    /// keys, the plan hooks, and `auto` when there is no other. The
    /// feature's `layer` and `file` are those of the first.
    pub selected_by: Vec<Selection>,
}

/// One reason a feature is in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Selection {
    /// The profile or a board layer names it.
    Layer {
        layer: String,
        file: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<usize>,
    },
    /// A key of `plugin` whose value is not its default selects it;
    /// `origins` are the files that write the value (`file:line`).
    Key {
        key: String,
        plugin: String,
        origins: Vec<String>,
    },
    /// The plan hook of `plugin` (its plugin.toml is `file`) selects it.
    Plugin { plugin: String, file: String },
    /// The build adds it: a dependency or a capability provider.
    Auto { auto: bool },
}

impl Selection {
    /// The origin a feature shows for this reason.
    fn origin(&self) -> ItemOrigin {
        match self {
            Selection::Layer { layer, file, line } => ItemOrigin {
                layer: layer.clone(),
                file: file.clone(),
                line: *line,
            },
            Selection::Key { origins, .. } => {
                let first = origins.first().map_or("", String::as_str);
                let (file, line) = match first.rsplit_once(':') {
                    Some((file, line)) if line.parse::<usize>().is_ok() => {
                        (file.to_string(), line.parse().ok())
                    }
                    _ => (first.to_string(), None),
                };
                ItemOrigin {
                    layer: KEY_LAYER.to_string(),
                    file,
                    line,
                }
            }
            Selection::Plugin { file, .. } => ItemOrigin {
                layer: PLUGIN_LAYER.to_string(),
                file: file.clone(),
                line: None,
            },
            Selection::Auto { .. } => ItemOrigin {
                layer: AUTO_LAYER.to_string(),
                file: String::new(),
                line: None,
            },
        }
    }
}

/// The `layer` of a feature that a key selects.
pub const KEY_LAYER: &str = "key";
/// The `layer` of a feature that a plan hook selects, and of a config line
/// that a configure hook sets.
pub const PLUGIN_LAYER: &str = "plugin";
/// The `layer` of a feature that the build adds.
pub const AUTO_LAYER: &str = "auto";

#[derive(Debug, Clone, Serialize)]
pub struct ShownLine {
    /// The fragment the line is in, as the build names it.
    pub fragment: String,
    pub line: String,
    #[serde(flatten)]
    pub origin: ItemOrigin,
}

/// A value of a profile with `extends` that is not an item of its own
/// kind (features, config lines, command line), with the file
/// that writes it.
#[derive(Debug, Clone, Serialize)]
pub struct ShownValue {
    /// The dotted key, such as `source` or `package.ak3.image`.
    pub key: String,
    /// The value as TOML.
    pub value: String,
    #[serde(flatten)]
    pub origin: ItemOrigin,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShownDevice {
    pub device: String,
    pub branch: String,
}

/// The output of `lunar profile show --resolved`.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedProfile {
    pub schema_version: u32,
    pub profile: String,
    pub source: String,
    pub device: Option<ShownDevice>,
    /// The files of the profile's `extends` chain, the base first; left out
    /// without `extends`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    /// With `extends`: the other values the files write, each with the file
    /// it comes from (for `patches` and `exclude`, one
    /// item per entry).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<ShownValue>,
    /// The keys of plugins that the profile writes, checked against the
    /// plugins that register them: each value with the files that write it
    /// and the plugin. Left out when the profile writes none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<crate::plugin::keys::CheckedValue>,
    /// In build order, including the features that build hooks select.
    pub features: Vec<ShownFeature>,
    /// The config fragment lines in the order the build writes them. The
    /// `lunar-version` fragment (the release string) needs the kernel
    /// version and is left out.
    pub config: Vec<ShownLine>,
    /// The modules the build expects not to load, as the configure hooks
    /// of plugins report them.
    pub modules_not_loaded: Vec<String>,
    /// The origins of each name of `modules_not_loaded`, each as
    /// `<origin> (plugin <name>)`.
    pub modules_not_loaded_sources: BTreeMap<String, Vec<String>>,
    /// Additional constraints of the OEM and OEM OS version layers, including
    /// their source layers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<ResolvedRelations>,
    /// The merged kernel command line: the stock snapshot's, the `kernel.*`
    /// lines of its bootconfig, the layers' `cmdline` (the keys of one
    /// layer in alphabetical order), then the features' `params`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cmdline: Vec<BootArg>,
    /// The module groups the board layers select, with the selected
    /// features' values and replaced modules, and for a group of a source
    /// repository the commit `lunar.lock` pins. Left out without groups.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub module_groups: Vec<ResolvedGroup>,
    pub warnings: Vec<String>,
    /// The findings of `warnings` that the adjustments hid (code → count).
    pub suppressed: BTreeMap<String, usize>,
    /// The record of lunar's repository as the resolution staged it.
    pub vendor: Option<VendorRecord>,
}

/// The output of `lunar profile show`.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileShow {
    pub schema_version: u32,
    pub profile: Profile,
}

impl ProfileShow {
    /// The profile as TOML, for the human-readable output, laid out like a
    /// file of the project (one array item per line) in the order of its
    /// fields. Should the layout fail, the TOML comes as serialized.
    pub fn to_toml(&self) -> Result<String> {
        let text = toml::to_string(&self.profile)?;
        let options = lunar_style::Options {
            keep_order: true,
            ..lunar_style::Options::default()
        };
        Ok(lunar_style::fix_with_options(&text, &options).unwrap_or(text))
    }
}

/// The output of `lunar profile list`.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileList {
    pub schema_version: u32,
    pub profiles: Vec<ProfileEntry>,
}

/// One profile of `lunar profile list`, as the project loaded it.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileEntry {
    /// The path under `profiles/` without `.toml`.
    pub name: String,
    pub source: String,
    pub device: Option<String>,
    pub extends: Option<String>,
}

/// The profiles of the project in name order.
pub fn list(project: &Project) -> ProfileList {
    let profiles = project
        .profiles
        .values()
        .map(|profile| ProfileEntry {
            name: profile.name.clone(),
            source: profile.source.clone(),
            device: profile.device.clone(),
            extends: profile.extends.clone(),
        })
        .collect();
    ProfileList {
        schema_version: PROFILE_SCHEMA_VERSION,
        profiles,
    }
}

pub fn show(project: &Project, name: &str) -> Result<ProfileShow> {
    Ok(ProfileShow {
        schema_version: PROFILE_SCHEMA_VERSION,
        profile: project.profile(name)?.clone(),
    })
}

/// The code of the warning for a profile that writes `config`.
pub const CONFIG_DEPRECATED: &str = "config.deprecated";

/// The warning for a profile that writes a non-empty `config` array.
fn config_deprecated(file: &str) -> String {
    format!(
        "{CONFIG_DEPRECATED}: {file}: config is deprecated; write its CONFIG_ lines as a [defconfig] section (keys without CONFIG_, values as after '=') and a feature's options in its features table entry"
    )
}

impl ResolvedProfile {
    /// Drops the board file lines, which only `--origin` shows.
    fn strip_lines(&mut self) {
        for feature in &mut self.features {
            feature.mode_origin = None;
            for selection in &mut feature.selected_by {
                if let Selection::Layer { line, .. } = selection {
                    *line = None;
                }
            }
            for setting in feature.config.iter_mut().chain(&mut feature.params) {
                setting.line = None;
            }
        }
        let origins = self
            .features
            .iter_mut()
            .map(|f| &mut f.origin)
            .chain(self.config.iter_mut().map(|l| &mut l.origin));
        for origin in origins {
            origin.line = None;
        }
        for arg in &mut self.cmdline {
            arg.line = None;
        }
        module_groups::strip_lines(&mut self.module_groups);
    }
}

/// The file and line of a `[defconfig]` value of the profile, by its
/// fragment line.
fn profile_line(profile: &Profile, line: &str) -> Option<(String, Option<usize>)> {
    let (symbol, value) = line.strip_prefix("CONFIG_")?.split_once('=')?;
    let written = profile.defconfig.get(symbol)?;
    (written.get_ref() == value)
        .then(|| profile.defconfig_origin(symbol))
        .flatten()
}

fn profile_origin(profile: &Profile) -> ItemOrigin {
    ItemOrigin {
        layer: Layer::Profile.as_str().to_string(),
        file: profile.file(),
        line: None,
    }
}

/// The keys whose entries [`shown_values`] lists one by one.
const ENTRY_KEYS: &[&str] = &["exclude", "patches"];

/// The keys [`shown_values`] leaves out: the file's own, and those shown as
/// items of their own kind.
const ITEM_VALUE_KEYS: &[&str] = &[
    "name",
    "extends",
    "features",
    "defconfig",
    "cmdline",
    "config",
];

/// The values of a profile with `extends` with the file each comes from: a
/// scalar from the last file writing it, an entry of [`ENTRY_KEYS`] from the
/// first file listing it. Empty without `extends`.
fn shown_values(profile: &Profile) -> Vec<ShownValue> {
    let parts = profile.parts();
    if parts.len() < 2 {
        return Vec::new();
    }
    let Ok(toml::Value::Table(merged)) = toml::Value::try_from(profile) else {
        return Vec::new();
    };
    let lookup = |key: &str| {
        key.split('.')
            .try_fold(None::<&toml::Value>, |value, segment| match value {
                None => merged.get(segment).map(Some),
                Some(toml::Value::Table(table)) => table.get(segment).map(Some),
                Some(_) => None,
            })
            .flatten()
    };
    let keys: std::collections::BTreeSet<&str> = parts
        .iter()
        .flat_map(|part| part.written.keys().map(String::as_str))
        .filter(|key| !ITEM_VALUE_KEYS.contains(key) && !key.starts_with("defconfig."))
        .collect();
    let mut values = Vec::new();
    for key in keys {
        if ENTRY_KEYS.contains(&key) {
            let entries = match key {
                "exclude" => &profile.exclude,
                _ => &profile.patches,
            };
            for entry in entries {
                let file = parts
                    .iter()
                    .find(|part| {
                        let list = match key {
                            "exclude" => &part.exclude,
                            _ => &part.patches,
                        };
                        list.contains(entry)
                    })
                    .map_or_else(|| profile.file(), Profile::file);
                values.push(ShownValue {
                    key: key.to_string(),
                    value: toml::Value::String(entry.clone()).to_string(),
                    origin: file_origin(file, None),
                });
            }
            continue;
        }
        let Some(value) = lookup(key) else { continue };
        let writer = parts
            .iter()
            .rev()
            .find(|part| part.written.contains_key(key));
        if key == "source" && writer.is_some_and(|part| part.source != profile.source) {
            continue;
        }
        values.push(ShownValue {
            key: key.to_string(),
            value: value.to_string(),
            origin: file_origin(writer.map_or_else(|| profile.file(), Profile::file), None),
        });
    }
    values
}

/// The origin of an item of the profile's own files written in `file`.
fn file_origin(file: String, line: Option<usize>) -> ItemOrigin {
    ItemOrigin {
        layer: Layer::Profile.as_str().to_string(),
        file,
        line,
    }
}

/// The layer of a feature ID of the effective profile, with the line of
/// its entry.
fn feature_origin(profile: &Profile, device: Option<&ResolvedDevice>, id: &str) -> ItemOrigin {
    device
        .and_then(|d| d.features.iter().find(|f| f.name == id))
        .map(|f| ItemOrigin {
            layer: f.origin.layer.as_str().to_string(),
            file: f.origin.file.clone(),
            line: f.line,
        })
        .unwrap_or_else(|| match profile.feature_origin(id) {
            Some((file, line)) => file_origin(file, line),
            None => profile_origin(profile),
        })
}

/// Why feature `id` is in the plan of `resolved` ([`ShownFeature::selected_by`]):
/// `listed` when the profile or a board layer names it.
fn selections(
    project: &Project,
    profile: &Profile,
    device: Option<&ResolvedDevice>,
    resolved: &ResolvedFeatures,
    id: &str,
    listed: bool,
) -> Vec<Selection> {
    let mut out = Vec::new();
    if listed {
        let origin = feature_origin(profile, device, id);
        out.push(Selection::Layer {
            layer: origin.layer,
            file: origin.file,
            line: origin.line,
        });
    }
    if let Ok(keys) = profile.checked_keys() {
        for selection in keys
            .selections
            .iter()
            .filter(|s| s.features.iter().any(|f| f == id))
        {
            out.push(Selection::Key {
                key: selection.key.clone(),
                plugin: selection.plugin.clone(),
                origins: selection.origins.clone(),
            });
        }
    }
    for source in resolved.hook_selects.get(id).into_iter().flatten() {
        out.push(Selection::Plugin {
            plugin: source.plugin.clone(),
            file: plugin_file(project, &source.file),
        });
    }
    if out.is_empty() {
        out.push(Selection::Auto { auto: true });
    }
    out
}

/// The plugin.toml `file` of a hook ([`crate::plugin::hook::manifest_file`])
/// as the output shows it: in the project for the project's own plugins.
fn plugin_file(project: &Project, file: &str) -> String {
    Path::new(file)
        .strip_prefix(&project.root)
        .map_or_else(|_| file.to_string(), |p| p.display().to_string())
}

/// Resolves profile `name` like a build would, up to planning the features.
pub fn resolve(
    project: &Project,
    home: &Home,
    name: &str,
    input: &VendorInput,
) -> Result<ResolvedProfile> {
    resolve_inner(project, home, name, input, false, &mut |_| Ok(()))
}

/// [`resolve`] with the board file line of each item that has one, for
/// `lunar profile show --origin`.
pub fn resolve_with_origin(
    project: &Project,
    home: &Home,
    name: &str,
    input: &VendorInput,
) -> Result<ResolvedProfile> {
    resolve_inner(project, home, name, input, true, &mut |_| Ok(()))
}

/// What [`resolve_with`] hands its `inspect` callback while the selected
/// features are still exported to the scratch directory.
pub struct Inspect<'a> {
    pub profile: &'a Profile,
    pub source: &'a Source,
    pub device: Option<&'a ResolvedDevice>,
    pub index: Option<&'a VendorIndex>,
    pub resolved: Option<&'a ResolvedFeatures>,
}

/// [`resolve`] as `lunar build` resolves, with the module groups of the
/// device ([`crate::build::embed::ModuleGroups`]), calling `inspect` with
/// the resolution before the scratch export is removed.
pub fn resolve_with(
    project: &Project,
    home: &Home,
    name: &str,
    input: &VendorInput,
    inspect: &mut dyn FnMut(&Inspect<'_>) -> Result<()>,
) -> Result<ResolvedProfile> {
    resolve_inner(project, home, name, input, false, inspect)
}

fn resolve_inner(
    project: &Project,
    home: &Home,
    name: &str,
    input: &VendorInput,
    lines: bool,
    inspect: &mut dyn FnMut(&Inspect<'_>) -> Result<()>,
) -> Result<ResolvedProfile> {
    let (profile, device, mut index) = build_profile(project, name, &mut || {
        vendor::derivation_index(project, home, input)
    })?;
    let groups = crate::build::embed::ModuleGroups::of(device.as_ref());
    let source = project.source(&profile.source)?;
    let profile_config = profile_fragments(project, &profile, &BTreeMap::new())?;
    let staging_relative = Path::new("work").join(format!("profile-show-{}", std::process::id()));
    let staging = home.join(&staging_relative)?;
    let resolved = resolve_features_with(
        &profile,
        source,
        &profile_config,
        project.config.general.generate_modinfo,
        &groups,
        &mut BuildHooks::of_project(project, home),
        &mut || match &index {
            Some(loaded) => Ok(loaded.clone()),
            None => {
                let loaded = vendor::derivation_index(project, home, input)?;
                index = Some(loaded.clone());
                Ok(loaded)
            }
        },
        &mut |index, names| vendor::stage(project, home, input, index, names, &staging),
    );
    let result = resolved.and_then(|resolved| {
        inspect(&Inspect {
            profile: &profile,
            source,
            device: device.as_ref(),
            index: index.as_ref(),
            resolved: resolved.as_ref(),
        })?;
        let mut shown = ResolvedProfile {
            schema_version: PROFILE_SCHEMA_VERSION,
            profile: profile.name.clone(),
            source: profile.source.clone(),
            device: device.as_ref().map(|d| ShownDevice {
                device: d.device.clone(),
                branch: d.branch.clone(),
            }),
            extends: match profile.parts() {
                [_] => Vec::new(),
                parts => parts.iter().map(Profile::file).collect(),
            },
            values: shown_values(&profile),
            keys: profile.checked_keys()?.values.clone(),
            features: Vec::new(),
            config: Vec::new(),
            modules_not_loaded: Vec::new(),
            modules_not_loaded_sources: BTreeMap::new(),
            relations: profile.layer_relations.clone(),
            cmdline: Vec::new(),
            module_groups: resolved
                .as_ref()
                .map_or(&profile.layer_module_groups, |r| &r.module_groups)
                .clone(),
            warnings: device
                .as_ref()
                .map(|d| d.warnings.clone())
                .unwrap_or_default(),
            suppressed: BTreeMap::new(),
            vendor: None,
        };
        if !profile.config.is_empty() {
            shown.warnings.push(config_deprecated(
                &profile.config_entry_file(&profile.config[0]),
            ));
        }
        let mut extra = Vec::new();
        if let Some(resolved) = &resolved {
            // The name each ID was written as, from the same resolution the
            // build ran: the device merge for a profile with `device`, the
            // index for the profile's own list otherwise.
            let mut written: BTreeMap<String, String> = BTreeMap::new();
            if let Some(device) = &device {
                for feature in &device.features {
                    written.insert(
                        feature.name.clone(),
                        feature
                            .alias
                            .clone()
                            .unwrap_or_else(|| feature.name.clone()),
                    );
                }
            } else if let Some(index) = &index {
                let names: Vec<String> = profile.features.iter().map(|f| f.name.clone()).collect();
                for name in index.resolve(&names)?.names {
                    for id in name.ids {
                        written.entry(id).or_insert_with(|| name.name.clone());
                    }
                }
            }
            // The entries of a profile without `device`, for their mode
            // and values.
            let own: Vec<ResolvedFeature> = match &device {
                Some(_) => Vec::new(),
                None => profile_layer(&profile).1,
            };
            for planned in &resolved.planned {
                let id = planned.spec.name.clone();
                let entry = match &device {
                    Some(device) => device.features.iter().find(|f| f.name == id),
                    None => written
                        .get(&id)
                        .and_then(|name| own.iter().find(|f| &f.name == name)),
                };
                let name = written.get(&id).cloned().unwrap_or_else(|| id.clone());
                let selected_by = selections(
                    project,
                    &profile,
                    device.as_ref(),
                    resolved,
                    &id,
                    written.contains_key(&id),
                );
                let origin = match selected_by.first() {
                    Some(Selection::Auto { .. }) | None => ItemOrigin {
                        layer: AUTO_LAYER.to_string(),
                        file: format!("{id}/{}", feature::MANIFEST_FILE),
                        line: None,
                    },
                    Some(first) => first.origin(),
                };
                shown.features.push(ShownFeature {
                    vendor: index
                        .as_ref()
                        .map_or(crate::config::LUNAR_VENDOR, |i| i.vendor_of(&id))
                        .to_string(),
                    repository: index
                        .as_ref()
                        .and_then(|i| i.other_repository_of(&id))
                        .map(str::to_string),
                    id,
                    name,
                    mode: planned.mode,
                    origin,
                    mode_origin: entry.and_then(|f| f.mode_origin.as_ref()).map(
                        |(origin, line)| ItemOrigin {
                            layer: origin.layer.as_str().to_string(),
                            file: origin.file.clone(),
                            line: *line,
                        },
                    ),
                    config: entry.map(|f| f.config.clone()).unwrap_or_default(),
                    params: entry.map(|f| f.params.clone()).unwrap_or_default(),
                    selected_by,
                });
            }
            shown.warnings.extend(resolved.warnings.iter().cloned());
            if let Some(index) = &index {
                let report = match &device {
                    Some(device) => boot::check_merge(&project.devices, home, index, device)?,
                    None => boot::check_profile(&profile, index)?,
                };
                shown
                    .warnings
                    .extend(report.problems.iter().map(ToString::to_string));
                shown.cmdline = report.cmdline;
            }
            if let Some(device) = &device {
                let snapshot = boot::StockSnapshot::load(home, device);
                let stock = match (&snapshot.name, &snapshot.meta) {
                    (Some(name), Ok(meta)) => Ok(not_loaded::StockModules::of(name, meta)),
                    (_, Err(why)) => Err(why.as_str()),
                    (None, Ok(_)) => Err("no stock file is merged"),
                };
                shown.warnings.extend(
                    not_loaded::check_boot_only(
                        device.delivery,
                        &snapshot.file,
                        &source.kmi.branch,
                        &not_loaded::BootOnlyFeature::of(&resolved.planned),
                        &resolved.not_loaded,
                        stock.as_ref().map_err(|why| *why),
                    )
                    .iter()
                    .map(ToString::to_string),
                );
            }
            shown.modules_not_loaded = resolved.not_loaded.names.clone();
            shown.modules_not_loaded_sources = resolved.not_loaded.sources.clone();
            shown.vendor = resolved.records.first().map(|r| r.record.clone());
            for planned in &resolved.planned {
                let id = &planned.spec.name;
                let set_by = resolved.option_sources.get(id);
                for (key, line) in crate::build::feature::fragment_entries(planned) {
                    let origin = match set_by.and_then(|options| options.get(&key)) {
                        Some(source) => ItemOrigin {
                            layer: PLUGIN_LAYER.to_string(),
                            file: plugin_file(project, &source.file),
                            line: None,
                        },
                        None => ItemOrigin {
                            layer: "feature".to_string(),
                            file: format!("{id}/{}", feature::MANIFEST_FILE),
                            line: None,
                        },
                    };
                    extra.push((line, origin));
                }
            }
        }
        for (line, origin) in extra {
            shown.config.push(ShownLine {
                fragment: feature::FEATURES_FRAGMENT.to_string(),
                line,
                origin,
            });
        }
        // The profile's fragments without the release string, which needs
        // the kernel version.
        for fragment in profile_config.into_iter().skip(1) {
            for line in fragment.text.lines().filter(|l| !l.trim().is_empty()) {
                let origin = device
                    .as_ref()
                    .and_then(|d| {
                        d.defconfig
                            .iter()
                            .find(|v| v.origin.layer != Layer::Profile && v.line() == line)
                    })
                    .map(|v| ItemOrigin {
                        layer: v.origin.layer.as_str().to_string(),
                        file: v.origin.file.clone(),
                        line: v.line,
                    })
                    .unwrap_or_else(|| {
                        let file = fragment
                            .name
                            .strip_prefix("profile-")
                            .and_then(|n| n.parse::<usize>().ok())
                            .and_then(|n| profile.config.get(n - 1))
                            .cloned();
                        // A CONFIG_ line written inline in the deprecated
                        // `config` array comes from the file that lists it.
                        let inline = || {
                            profile
                                .config
                                .iter()
                                .find(|entry| entry.trim() == line)
                                .map(|entry| profile.config_entry_file(entry))
                        };
                        match (file, profile_line(&profile, line)) {
                            (Some(file), _) => file_origin(file, None),
                            (None, Some((file, line))) => file_origin(file, line),
                            (None, None) => inline().map_or_else(
                                || profile_origin(&profile),
                                |file| file_origin(file, None),
                            ),
                        }
                    });
                shown.config.push(ShownLine {
                    fragment: fragment.name.clone(),
                    line: line.to_string(),
                    origin,
                });
            }
        }
        levels::retain_lines(&mut shown.warnings, &mut shown.suppressed);
        if !lines {
            shown.strip_lines();
        }
        Ok(shown)
    });
    let _ = home.remove_tree(&staging_relative);
    result
}
