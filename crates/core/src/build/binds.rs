// SPDX-License-Identifier: Apache-2.0
//! `E-BIND` and `N-BIND`: the `[boot] binds` of the built features against
//! the device aliases of their modules. A loadable module carries its
//! aliases in the `.modinfo` section of its `.ko`; builtin code has them,
//! prefixed with the module name, in `modules.builtin.modinfo` of the
//! kernel build, which records only explicit `MODULE_ALIAS` entries before
//! Linux added the device-table aliases of builtin code there.
//!
//! Only the buses `binds` names are compared: OF (`of:N*T*C<compatible>`),
//! I2C (`i2c:<name>`) and SPI (`spi:<name>`). modpost writes each OF table
//! entry twice, once with a trailing `C*`; the pair counts once. `binds`
//! lists compatible strings, so an OF alias that matches on a node name or
//! type (`of:N<name>T<type>`) is reported whole, as one `binds` does not
//! list.
//!
//! A contributor's sources build into its host's objects, so `binds` is
//! written on the host feature, which owns the modules.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::build::feature::{self, FeatureRecord};
use crate::build::manifest::manifest::Binds;
use crate::build::pipeline::ModuleRecord;
use crate::build::problem::{Problem, codes};
use crate::config::FeatureMode;
use crate::kmi::KmiReport;
use crate::kmi::modcheck;

/// The file of the builtin modules' modinfo in a build's dist directory.
pub const BUILTIN_MODINFO: &str = "modules.builtin.modinfo";

/// The entries of `modules.builtin.modinfo` by module name: key and value.
pub type BuiltinModinfo = BTreeMap<String, Vec<(String, String)>>;

/// A device alias of a bus `binds` covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeviceAlias {
    /// `of`, `i2c` or `spi`.
    pub bus: &'static str,
    /// The compatible string or device name; for an OF alias that matches
    /// on a node name or type, the whole alias without a trailing `C*`.
    pub id: String,
}

/// The device alias of the bus `binds` covers that `alias` stands for.
pub fn device_alias(alias: &str) -> Option<DeviceAlias> {
    if alias.starts_with("of:") {
        let alias = alias.strip_suffix("C*").unwrap_or(alias);
        let id = alias.strip_prefix("of:N*T*C").unwrap_or(alias);
        return Some(DeviceAlias {
            bus: "of",
            id: id.to_string(),
        });
    }
    for bus in ["i2c", "spi"] {
        if let Some(name) = alias
            .strip_prefix(bus)
            .and_then(|rest| rest.strip_prefix(':'))
        {
            return Some(DeviceAlias {
                bus,
                id: name.to_string(),
            });
        }
    }
    None
}

/// The device aliases among `alias` values, sorted, each once.
pub fn device_aliases<'a>(aliases: impl Iterator<Item = &'a str>) -> Vec<DeviceAlias> {
    let mut found: Vec<DeviceAlias> = aliases.filter_map(device_alias).collect();
    found.sort();
    found.dedup();
    found
}

/// Compares `binds` of `feature` with the device aliases of its modules
/// (`modules`, for the messages). `file` is the file the aliases come from.
pub fn compare(
    feature: &str,
    binds: &Binds,
    modules: &str,
    aliases: &[DeviceAlias],
    file: &str,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    let problem =
        |code: &'static str, message: String| Problem::new(code, Some(feature), file, message);
    // A listed ID without an alias is a note: Android loads vendor modules from
    // its load lists, and a driver may keep the stock modinfo, which has no
    // device table for that bus. `none` lists no ID: every alias of the buses
    // is one it does not list.
    for (bus, ids) in binds.buses() {
        for id in ids {
            if !aliases.iter().any(|a| a.bus == bus && &a.id == id) {
                problems.push(problem(
                    codes::N_BIND,
                    format!(
                        "{feature} lists {id:?} in binds.{bus}, but {modules} has no {bus} alias for it, so the device loads it only from a load list"
                    ),
                ));
            }
        }
    }
    for alias in aliases {
        let listed = binds
            .buses()
            .iter()
            .any(|(bus, ids)| *bus == alias.bus && ids.iter().any(|id| id == &alias.id));
        if !listed {
            let written = if binds.none.is_some() {
                "binds = { none = ... } does not list it".to_string()
            } else {
                format!("which binds.{} does not list", alias.bus)
            };
            problems.push(problem(
                codes::E_BIND,
                format!(
                    "{modules} of {feature} carries the {} alias {:?}, {written}",
                    alias.bus, alias.id
                ),
            ));
        }
    }
    problems
}

/// Reads `modules.builtin.modinfo`.
pub fn parse_builtin(data: &[u8]) -> BuiltinModinfo {
    let mut modules = BuiltinModinfo::new();
    for (key, value) in modcheck::parse_modinfo(data) {
        if let Some((module, key)) = key.split_once('.') {
            modules
                .entry(module.to_string())
                .or_default()
                .push((key.to_string(), value));
        }
    }
    modules
}

/// The builtin modules of feature `id`: those whose `feature` is the
/// ID, or whose `file` lies in its staged directory and in no deeper
/// feature of `ids`.
fn builtin_modules_of<'a>(builtin: &'a BuiltinModinfo, id: &str, ids: &[&str]) -> Vec<&'a str> {
    let staged = |file: &str, id: &str| {
        file.strip_prefix(feature::LUNAR_DIR)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|rest| rest.strip_prefix(feature::tree_dir(id)))
            .is_some_and(|rest| rest.starts_with('/'))
    };
    builtin
        .iter()
        .filter(|(_, entries)| {
            entries.iter().any(|(key, value)| match key.as_str() {
                "feature" => value == id,
                "file" => {
                    staged(value, id)
                        && !ids
                            .iter()
                            .any(|other| other.len() > id.len() && staged(value, other))
                }
                _ => false,
            })
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

/// `E-BIND` errors and `N-BIND` and `N-UNCHECKED` notes for the features
/// of a build in `dist` that record `binds`: the loadable modules of
/// `modules` and the builtin code in `modules.builtin.modinfo`. A build
/// without such a feature reads nothing. What cannot be read is a note.
pub fn check(dist: &Path, features: &[FeatureRecord], modules: &[ModuleRecord]) -> Vec<Problem> {
    let mut problems = Vec::new();
    let with_binds: Vec<(&FeatureRecord, &Binds)> = features
        .iter()
        .filter_map(|f| f.binds.as_ref().map(|b| (f, b)))
        .collect();
    if with_binds.is_empty() {
        return problems;
    }
    let ids: Vec<&str> = features.iter().map(|f| f.name.as_str()).collect();
    let mut builtin: Option<Option<BuiltinModinfo>> = None;
    for (feature, binds) in with_binds {
        let id = feature.name.as_str();
        let unchecked = |why: String| {
            Problem::new(
                codes::N_UNCHECKED,
                Some(id),
                format!("{id}/manifest.toml"),
                format!("{id}: [boot] binds not checked: {why}"),
            )
        };
        match feature.mode {
            FeatureMode::Module => {
                let own: Vec<&ModuleRecord> = modules.iter().filter(|m| m.feature == id).collect();
                if own.is_empty() {
                    problems.push(unchecked("the build recorded no module of it".into()));
                    continue;
                }
                let mut values = Vec::new();
                let mut unreadable = None;
                for module in &own {
                    let read = fs::read(dist.join(&module.path))
                        .map_err(|err| err.to_string())
                        .and_then(|data| {
                            modcheck::parse_module(&data).map_err(|err| format!("{err:#}"))
                        });
                    match read {
                        Ok(info) => values.extend(
                            info.modinfo
                                .into_iter()
                                .filter(|(key, _)| key == "alias")
                                .map(|(_, value)| value),
                        ),
                        Err(err) => {
                            unreadable = Some(format!("cannot read {}: {err}", module.path));
                            break;
                        }
                    }
                }
                if let Some(why) = unreadable {
                    problems.push(unchecked(why));
                    continue;
                }
                let names: Vec<&str> = own.iter().map(|m| m.name.as_str()).collect();
                problems.extend(compare(
                    id,
                    binds,
                    &names.join(", "),
                    &device_aliases(values.iter().map(String::as_str)),
                    &own[0].path,
                ));
            }
            FeatureMode::Builtin => {
                let builtin = builtin.get_or_insert_with(|| {
                    fs::read(dist.join(BUILTIN_MODINFO))
                        .ok()
                        .map(|data| parse_builtin(&data))
                });
                let Some(builtin) = builtin.as_ref() else {
                    problems.push(unchecked(format!("the build has no {BUILTIN_MODINFO}")));
                    continue;
                };
                // An explicit MODULE_ALIAS("i2c:...") or ("spi:...") is common in
                // builtin code of any kernel; an "of:" alias comes from a device
                // table, which only a kernel that records them writes here.
                let has_device_aliases = builtin
                    .values()
                    .flatten()
                    .any(|(key, value)| key == "alias" && value.starts_with("of:"));
                if !has_device_aliases {
                    problems.push(unchecked(format!(
                        "{BUILTIN_MODINFO} of this kernel records no device table aliases of builtin code"
                    )));
                    continue;
                }
                let own = builtin_modules_of(builtin, id, &ids);
                if own.is_empty() {
                    problems.push(unchecked(format!(
                        "{BUILTIN_MODINFO} names no builtin module of it"
                    )));
                    continue;
                }
                let aliases = device_aliases(
                    own.iter()
                        .flat_map(|name| &builtin[*name])
                        .filter(|(key, _)| key == "alias")
                        .map(|(_, value)| value.as_str()),
                );
                problems.extend(compare(
                    id,
                    binds,
                    &format!("builtin {}", own.join(", ")),
                    &aliases,
                    BUILTIN_MODINFO,
                ));
            }
        }
    }
    problems
}

/// [`check`] for a finished build: `modules` is the `modules` value of its
/// `build.json`, read only when a feature records `binds`. A value that
/// does not parse leaves those features unchecked, with a note.
pub fn check_record(
    dist: &Path,
    features: &[FeatureRecord],
    modules: Option<&serde_json::Value>,
) -> Vec<Problem> {
    if features.iter().all(|f| f.binds.is_none()) {
        return Vec::new();
    }
    let parsed: Result<Vec<ModuleRecord>, String> = match modules {
        Some(value) => serde_json::from_value(value.clone()).map_err(|err| err.to_string()),
        None => Ok(Vec::new()),
    };
    match parsed {
        Ok(modules) => check(dist, features, &modules),
        Err(err) => features
            .iter()
            .filter(|f| f.binds.is_some())
            .map(|f| {
                let id = f.name.as_str();
                Problem::new(
                    codes::N_UNCHECKED,
                    Some(id),
                    format!("{id}/manifest.toml"),
                    format!("{id}: [boot] binds not checked: cannot parse the modules of build.json: {err}"),
                )
            })
            .collect(),
    }
}

/// Adds what [`check`] found to a KMI report ([`KmiReport::add_findings`]):
/// an `E-BIND` at error level fails the check; warnings go to `warnings`,
/// notes to `notes`, and hidden findings are only counted.
pub fn add_to(report: &mut KmiReport, problems: Vec<Problem>) {
    report.add_findings(problems.iter().map(ToString::to_string));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binds(of: &[&str], i2c: &[&str], spi: &[&str]) -> Binds {
        let list = |ids: &[&str]| ids.iter().map(ToString::to_string).collect();
        Binds {
            of: list(of),
            i2c: list(i2c),
            spi: list(spi),
            none: None,
        }
    }

    fn aliases(modinfo: &[u8]) -> Vec<DeviceAlias> {
        let entries = modcheck::parse_modinfo(modinfo);
        device_aliases(
            entries
                .iter()
                .filter(|(key, _)| key == "alias")
                .map(|(_, value)| value.as_str()),
        )
    }

    fn messages(problems: &[Problem]) -> Vec<String> {
        problems.iter().map(ToString::to_string).collect()
    }

    const OF_MODINFO: &[u8] = b"name=gpio_jingshang\0alias=of:N*T*Cmdm,gpio-jingshangC*\0alias=of:N*T*Cmdm,gpio-jingshang\0license=GPL\0";
    const BUS_MODINFO: &[u8] =
        b"alias=i2c:stmvl53l5\0alias=platform:stmvl53l5\0alias=spi:other\0name=stmvl53l5\0";

    #[test]
    fn aliases_of_the_three_buses_are_read_and_others_ignored() {
        assert_eq!(
            aliases(OF_MODINFO),
            vec![DeviceAlias {
                bus: "of",
                id: "mdm,gpio-jingshang".into()
            }]
        );
        let found = aliases(BUS_MODINFO);
        assert_eq!(
            found
                .iter()
                .map(|a| format!("{}:{}", a.bus, a.id))
                .collect::<Vec<_>>(),
            ["i2c:stmvl53l5", "spi:other"]
        );
        // A name or type entry: the pair counts once, reported whole.
        let pairs = device_aliases(
            ["of:NfooT*", "of:NfooT*C*", "of:N*TtypeCx", "of:N*TtypeCxC*"].into_iter(),
        );
        assert_eq!(
            pairs.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["of:N*TtypeCx", "of:NfooT*"]
        );
    }

    #[test]
    fn binds_that_match_the_aliases_are_clean() {
        let problems = compare(
            "a/gpio",
            &binds(&["mdm,gpio-jingshang"], &[], &[]),
            "gpio_jingshang.ko",
            &aliases(OF_MODINFO),
            "modules/gpio_jingshang.ko",
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn a_binds_id_without_an_alias_is_a_note() {
        let problems = compare(
            "a/tof",
            &binds(&[], &["stmvl53l5"], &["stmvl53l5", "other"]),
            "stmvl53l5.ko",
            &aliases(BUS_MODINFO),
            "modules/stmvl53l5.ko",
        );
        assert_eq!(
            messages(&problems),
            [
                "N-BIND note modules/stmvl53l5.ko a/tof lists \"stmvl53l5\" in binds.spi, but stmvl53l5.ko has no spi alias for it, so the device loads it only from a load list"
            ]
        );
    }

    #[test]
    fn an_alias_binds_does_not_list_is_reported() {
        let problems = compare(
            "a/tof",
            &binds(&[], &["stmvl53l5"], &[]),
            "stmvl53l5.ko",
            &aliases(BUS_MODINFO),
            "modules/stmvl53l5.ko",
        );
        assert_eq!(
            messages(&problems),
            [
                "E-BIND error modules/stmvl53l5.ko stmvl53l5.ko of a/tof carries the spi alias \"other\", which binds.spi does not list"
            ]
        );
        let none = Binds {
            none: Some("reads only".into()),
            ..Binds::default()
        };
        assert!(compare("a/m", &none, "m.ko", &[], "modules/m.ko").is_empty());
        assert_eq!(
            messages(&compare(
                "a/m",
                &none,
                "m.ko",
                &aliases(OF_MODINFO),
                "modules/m.ko"
            )),
            [
                "E-BIND error modules/m.ko m.ko of a/m carries the of alias \"mdm,gpio-jingshang\", binds = { none = ... } does not list it"
            ]
        );
    }

    fn record(name: &str, mode: FeatureMode, binds: Option<Binds>) -> FeatureRecord {
        FeatureRecord {
            name: name.into(),
            repository: "lunar".to_string(),
            mode,
            summary: String::new(),
            crc_overrides: BTreeMap::new(),
            binds,
            active: Some(true),
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/binds")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(modcheck::MODULES_DIR)).unwrap();
        dir
    }

    #[test]
    fn a_loadable_module_is_read_from_the_build_record() {
        use crate::kmi::modcheck::synth::{Synthetic, build};
        let dir = scratch("module");
        fs::write(
            dir.join("modules/gpio_mi_t1.ko"),
            build(&Synthetic {
                modinfo: vec![
                    "name=gpio_mi_t1",
                    "alias=of:N*T*Cmdm,mi_t1_chip",
                    "alias=of:N*T*Cmdm,mi_t1_chipC*",
                ],
                ..Synthetic::default()
            }),
        )
        .unwrap();
        let modules = [ModuleRecord {
            feature: "a/mi_t1".into(),
            name: "gpio_mi_t1.ko".into(),
            path: "modules/gpio_mi_t1.ko".into(),
            sha256: String::new(),
            size: 0,
            vermagic: None,
            signed: false,
        }];
        let good = [record(
            "a/mi_t1",
            FeatureMode::Module,
            Some(binds(&["mdm,mi_t1_chip"], &[], &[])),
        )];
        assert!(check(&dir, &good, &modules).is_empty());
        let bad = [record(
            "a/mi_t1",
            FeatureMode::Module,
            Some(binds(&[], &["mi_t1"], &[])),
        )];
        assert_eq!(
            messages(&check(&dir, &bad, &modules)),
            [
                "N-BIND note modules/gpio_mi_t1.ko a/mi_t1 lists \"mi_t1\" in binds.i2c, but gpio_mi_t1.ko has no i2c alias for it, so the device loads it only from a load list",
                "E-BIND error modules/gpio_mi_t1.ko gpio_mi_t1.ko of a/mi_t1 carries the of alias \"mdm,mi_t1_chip\", which binds.of does not list",
            ]
        );
        // A module that cannot be read is a note, and the others are still
        // checked.
        let gone = ModuleRecord {
            feature: "a/gone".into(),
            name: "gone.ko".into(),
            path: "modules/gone.ko".into(),
            ..modules[0].clone()
        };
        let both = [gone, modules[0].clone()];
        let features = [
            record("a/gone", FeatureMode::Module, Some(binds(&["x"], &[], &[]))),
            bad[0].clone(),
        ];
        let found = messages(&check(&dir, &features, &both));
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found[0].starts_with("N-UNCHECKED note a/gone/manifest.toml a/gone: [boot] binds not checked: cannot read modules/gone.ko: "),
            "{found:?}"
        );
        assert!(found[1].starts_with("N-BIND note modules/gpio_mi_t1.ko"));
        let missing = [record(
            "a/other",
            FeatureMode::Module,
            Some(binds(&["x"], &[], &[])),
        )];
        assert_eq!(
            messages(&check(&dir, &missing, &modules)),
            [
                "N-UNCHECKED note a/other/manifest.toml a/other: [boot] binds not checked: the build recorded no module of it"
            ]
        );
    }

    #[test]
    fn builtin_code_is_found_by_its_staged_file_and_compared() {
        let dir = scratch("builtin");
        let dir = dir.as_path();
        let data = b"gpio_jingshang.file=lunar/o/x/hw/jingshang/gpio_jingshang\0gpio_jingshang.alias=of:N*T*Cmdm,gpio-jingshang\0gpio_jingshang.alias=of:N*T*Cmdm,gpio-jingshangC*\0deep.file=lunar/o/x/hw/jingshang/sub/deep\0deep.alias=i2c:deep\0other.alias=of:N*T*Cother\0";
        fs::write(dir.join(BUILTIN_MODINFO), data).unwrap();
        let features = [
            record(
                "o/x/hw/jingshang",
                FeatureMode::Builtin,
                Some(binds(&["mdm,gpio-jingshang"], &[], &[])),
            ),
            record("o/x/hw/jingshang/sub", FeatureMode::Builtin, None),
        ];
        assert!(check(dir, &features, &[]).is_empty());
        let wrong = [record(
            "o/x/hw/jingshang",
            FeatureMode::Builtin,
            Some(binds(&["mdm,other"], &[], &[])),
        )];
        let found = messages(&check(dir, &wrong, &[]));
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found[0].starts_with(
            "N-BIND note modules.builtin.modinfo o/x/hw/jingshang lists \"mdm,other\" in binds.of"
        ));
        // Without the device aliases of builtin code the kernel cannot tell.
        fs::write(
            dir.join(BUILTIN_MODINFO),
            b"gpio_jingshang.file=lunar/o/x/hw/jingshang/gpio_jingshang\0gpio_jingshang.alias=crypto-x\0",
        )
        .unwrap();
        assert_eq!(
            messages(&check(dir, &wrong, &[])),
            [
                "N-UNCHECKED note o/x/hw/jingshang/manifest.toml o/x/hw/jingshang: [boot] binds not checked: modules.builtin.modinfo of this kernel records no device table aliases of builtin code"
            ]
        );
        // Explicit I2C and SPI aliases of other builtin code do not mean the
        // kernel records the device tables of builtin code.
        fs::write(
            dir.join(BUILTIN_MODINFO),
            b"gpio_jingshang.file=lunar/o/x/hw/jingshang/gpio_jingshang\0spidev.alias=spi:spidev\0",
        )
        .unwrap();
        let found = messages(&check(dir, &wrong, &[]));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("N-UNCHECKED"), "{found:?}");
    }

    #[test]
    fn the_modules_of_build_json_are_read_only_for_binds() {
        let dir = Path::new("/nonexistent");
        let bad = serde_json::json!([{ "feature": "a" }]);
        let without = [record("a", FeatureMode::Module, None)];
        assert!(check_record(dir, &without, Some(&bad)).is_empty());
        let with = [record(
            "a",
            FeatureMode::Module,
            Some(binds(&["x"], &[], &[])),
        )];
        let found = messages(&check_record(dir, &with, Some(&bad)));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("N-UNCHECKED note a/manifest.toml a: [boot] binds not checked: cannot parse the modules of build.json: "),
            "{found:?}"
        );
    }

    #[test]
    fn a_build_without_binds_reads_nothing() {
        let dir = Path::new("/nonexistent");
        let features = [record("a", FeatureMode::Module, None)];
        assert!(check(dir, &features, &[]).is_empty());
    }

    #[test]
    fn builtin_modules_are_found_by_their_feature_tag() {
        let builtin: BuiltinModinfo = [
            (
                "walt".to_string(),
                vec![("feature".to_string(), "sched/walt".to_string())],
            ),
            (
                "old".to_string(),
                vec![("lunar_feature".to_string(), "sched/walt".to_string())],
            ),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            builtin_modules_of(&builtin, "sched/walt", &["sched/walt"]),
            ["walt"]
        );
    }
}
