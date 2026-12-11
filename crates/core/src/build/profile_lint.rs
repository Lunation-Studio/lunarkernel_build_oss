use std::collections::BTreeMap;

use anyhow::Result;

use crate::build::problem::{Problem, codes};
use crate::build::{feature, kconfig, show};
use crate::config::{FeatureMode, Profile, Project, Source, extends};
use crate::plugin::keys::{Merge, Registry};

#[derive(Default)]
pub(super) struct Audit {
    writes: BTreeMap<(String, String), Option<Problem>>,
    /// The plugin keys, read once from the first profile's vendor.
    registry: Option<Registry>,
}

impl Audit {
    pub(super) fn check(&mut self, project: &Project, build: &show::Inspect<'_>) -> Result<()> {
        let ids = |name: &str| {
            build
                .index
                .and_then(|index| index.ids_of(name))
                .unwrap_or_else(|| vec![name.to_owned()])
        };
        let mut modes = BTreeMap::new();
        let mut symbols = match build.resolved {
            Some(resolved) => feature::config_fragment(&resolved.planned, &[])
                .map(|fragment| kconfig::parse_config(&fragment.text))
                .unwrap_or_default(),
            None => BTreeMap::new(),
        };
        if let Some(device) = build.device {
            for layer in project.devices.layers_for(
                &device.device,
                &device.branch,
                build.profile.stock.as_deref(),
                None,
            )? {
                for entry in layer.listed.entries {
                    if let Some(mode) = entry.mode {
                        for id in ids(&entry.name) {
                            modes.insert(id, mode);
                        }
                    }
                }
                for value in layer.defconfig {
                    if let Some(request) =
                        kconfig::parse_line(&format!("CONFIG_{}={}", value.symbol, value.value))
                    {
                        symbols.insert(request.symbol, request.value);
                    }
                }
            }
        }
        if self.registry.is_none()
            && let Some(index) = build.index
        {
            self.registry = Some(Registry::for_build(project, index)?);
        }
        for part in build.profile.parts() {
            self.values(project, part, build.source);
            self.plugin_keys(part);
            self.modes(part, &ids, &mut modes);
            self.defconfig(part, &mut symbols);
        }
        Ok(())
    }

    fn values(&mut self, project: &Project, part: &Profile, source: &Source) {
        let merged = &project.profiles[&part.name];
        let parent = part.extends.as_ref().map(|name| &project.profiles[name]);
        let ak3 = parent.and_then(Profile::ak3);
        for (key, repeats) in [
            (
                "uname",
                parent
                    .map(|previous| &previous.uname)
                    .unwrap_or(&Default::default())
                    == &part.uname,
            ),
            (
                "flavor",
                part.flavor
                    == Some(
                        parent
                            .and_then(|previous| previous.flavor)
                            .unwrap_or(source.flavor),
                    ),
            ),
            (
                "targets",
                part.targets.as_ref()
                    == Some(
                        parent
                            .and_then(|previous| previous.targets.as_ref())
                            .unwrap_or(&source.build.targets),
                    ),
            ),
            (
                "tag",
                part.tag == parent.map_or("latest", |previous| &previous.tag),
            ),
            (
                "source",
                Some(part.source.as_str())
                    == extends::source_for_tag(&merged.tag, &project.sources)
                        .or_else(|| parent.map(|previous| previous.source.as_str())),
            ),
            ("features", part.features.is_empty()),
            ("exclude", part.exclude.is_empty()),
            ("patches", part.patches.is_empty()),
            ("config", part.config.is_empty()),
            (
                "package.ak3.image",
                part.ak3().is_some_and(|own| {
                    own.image == ak3.map(|previous| previous.image).unwrap_or_default()
                }),
            ),
            (
                "package.ak3.kernel_string",
                part.ak3().is_some_and(|own| {
                    ak3.is_some_and(|previous| own.kernel_string == previous.kernel_string)
                }),
            ),
        ] {
            self.written(part, key, repeats);
        }
        for (key, value) in &part.unsafe_keys {
            if value.get_ref().as_bool() == Some(false) {
                let previous = parent
                    .and_then(|parent| parent.unsafe_keys.get(key))
                    .and_then(|value| value.get_ref().as_bool())
                    .unwrap_or_default();
                self.written(part, &format!("unsafe.{key}"), !previous);
            }
        }
    }

    /// A plugin key whose entries append to the parent's repeats it when
    /// it is an empty list.
    fn plugin_keys(&mut self, part: &Profile) {
        let Some(registry) = &self.registry else {
            return;
        };
        let mut empty = Vec::new();
        for (table, entries) in &part.tables {
            for (name, value) in entries {
                let key = format!("{table}.{name}");
                if registry
                    .get(&key)
                    .is_some_and(|registered| registered.spec.merge() == Merge::Append)
                    && value.get_ref().as_array().is_some_and(Vec::is_empty)
                {
                    empty.push(key);
                }
            }
        }
        for key in empty {
            self.written(part, &key, true);
        }
    }

    fn modes(
        &mut self,
        part: &Profile,
        ids: &dyn Fn(&str) -> Vec<String>,
        modes: &mut BTreeMap<String, FeatureMode>,
    ) {
        for entry in part.features.entries() {
            let Some(mode) = entry.mode else { continue };
            let ids = ids(&entry.name);
            if mode == FeatureMode::Builtin {
                let key = format!("features.{}.mode", entry.name);
                let line = part.lines.line(entry.mode_offset);
                let repeats = ids
                    .iter()
                    .all(|id| modes.get(id) != Some(&FeatureMode::Module));
                let fix = if part.features.is_table() {
                    "omit mode from the feature's table entry".to_owned()
                } else {
                    format!("write {:?} as the feature entry", entry.name)
                };
                self.record(part, &key, line, repeats, &fix);
            }
            modes.extend(ids.into_iter().map(|id| (id, mode)));
        }
    }

    fn defconfig(&mut self, part: &Profile, symbols: &mut BTreeMap<String, Option<String>>) {
        for (symbol, value) in &part.defconfig {
            let request = kconfig::parse_line(&format!("CONFIG_{symbol}={}", value.get_ref()))
                .expect("validated symbol");
            let repeats = symbols.get(&request.symbol) == Some(&request.value);
            self.written(part, &format!("defconfig.{symbol}"), repeats);
            symbols.insert(request.symbol, request.value);
        }
    }

    fn written(&mut self, part: &Profile, key: &str, repeats: bool) {
        if let Some(line) = part.written_line(key) {
            self.record(part, key, Some(line), repeats, "omit the key");
        }
    }

    fn record(&mut self, part: &Profile, key: &str, line: Option<usize>, repeats: bool, fix: &str) {
        let file = part.file();
        let write = (file.clone(), key.to_owned());
        if repeats {
            self.writes.entry(write).or_insert_with(|| {
                Some(
                Problem::new(
                    codes::W_REDUNDANT,
                    None,
                    file,
                    format!(
                        "{key} repeats the value used when omitted. To simplify the profile, {fix}"
                    ),
                )
                .at_line(line),
            )
            });
        } else {
            self.writes.insert(write, None);
        }
    }

    pub(super) fn findings(self) -> impl Iterator<Item = Problem> {
        self.writes.into_values().flatten()
    }
}

#[cfg(test)]
#[path = "profile_lint_tests.rs"]
mod tests;
