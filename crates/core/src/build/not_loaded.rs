// SPDX-License-Identifier: Apache-2.0
//! The modules a build expects not to load: what the `configure` hooks of
//! plugins report as `expect.modules_not_loaded`, merged. lunar keeps the
//! generic checks on them: no selected feature may build one as a module,
//! the built module files may not hold one, and with `delivery =
//! "boot-only"` every stock module a selected feature replaces must be one
//! ([`check_boot_only`]).
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::build::feature::PlannedFeature;
use crate::build::problem::{Problem, codes};
use crate::config::FeatureMode;
use crate::config::device::Delivery;
use crate::device::modules;
use crate::infra::error::ConfigError;
use crate::plugin::hook::HookOutput;

/// The origin of names that `lunar verify --kernel-blocklist` adds.
pub const CLI_ORIGIN: &str = "cli";

/// Whether `name` is a module name: letters, digits, `_` and `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// A module name as the kernel compares it: `-` is `_`.
pub fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

/// `expect.modules_not_loaded` of build.json.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModulesNotLoaded {
    /// Sorted and normalized.
    #[serde(default)]
    pub names: Vec<String>,
    /// Name to its origins, each as `<origin> (plugin <name>)`.
    #[serde(default)]
    pub sources: BTreeMap<String, Vec<String>>,
    /// Name to the kernel log lines that say it was not loaded, each with
    /// one `{name}`: the `not_loaded_log` of each plugin that expects the
    /// name, in plugin order. A plugin's line says nothing about the names
    /// of another.
    #[serde(default)]
    pub logs: BTreeMap<String, Vec<String>>,
}

/// The log lines of `logs` (`expect.modules_not_loaded.logs`) for the
/// module `name`: those of the plugins that expect it not to load.
pub fn logs_of<'a>(logs: &'a BTreeMap<String, Vec<String>>, name: &str) -> &'a [String] {
    logs.get(&normalize(name)).map_or(&[], Vec::as_slice)
}

impl ModulesNotLoaded {
    /// The union of the `expect` of `outputs` (configure hooks, in plugin
    /// order); the runner already checked each name.
    pub fn of(outputs: &[HookOutput]) -> ModulesNotLoaded {
        let mut sources: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut logs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for output in outputs {
            let Some(expect) = &output.expect else {
                continue;
            };
            for item in &expect.modules_not_loaded {
                let name = normalize(&item.name);
                if let Some(log) = &expect.not_loaded_log {
                    let lines = logs.entry(name.clone()).or_default();
                    if !lines.contains(log) {
                        lines.push(log.clone());
                    }
                }
                sources
                    .entry(name)
                    .or_default()
                    .insert(format!("{} (plugin {})", item.origin, output.plugin));
            }
        }
        ModulesNotLoaded {
            names: sources.keys().cloned().collect(),
            sources: sources
                .into_iter()
                .map(|(name, origins)| (name, origins.into_iter().collect()))
                .collect(),
            logs,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Each name with its origins.
    pub fn describe(&self) -> Vec<String> {
        self.names
            .iter()
            .map(|name| match self.sources.get(name) {
                Some(origins) if !origins.is_empty() => format!("{name} ({})", origins.join(", ")),
                _ => name.clone(),
            })
            .collect()
    }

    /// No selected feature may build a module that the build expects not
    /// to load: the module would never load.
    pub fn check_built(&self, planned: &[PlannedFeature]) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        for feature in planned.iter().filter(|f| f.mode == FeatureMode::Module) {
            for built in built_modules(&feature.spec) {
                if self.names.contains(&built) {
                    let origins = self.sources.get(&built).cloned().unwrap_or_default();
                    problems.push(format!(
                        "the build expects module {built} ({}) not to load, but feature {} builds it as a module",
                        origins.join(", "),
                        feature.spec.name
                    ));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::many(problems).with_hint(
                "build the feature in builtin mode, or keep its module out of the modules a plugin reports as not loaded",
            ))
        }
    }

    /// No built module file may be one the build expects not to load.
    pub fn check_modules(&self, module_files: &[String]) -> Result<(), ConfigError> {
        let problems: Vec<String> = module_files
            .iter()
            .filter(|file| self.names.contains(&modules::module_name(file)))
            .map(|file| {
                format!(
                    "the build expects module {} not to load, but it produces it as {file}",
                    modules::module_name(file)
                )
            })
            .collect();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::many(problems)
                .with_hint("keep built modules out of the modules a plugin reports as not loaded"))
        }
    }
}

/// A selected feature, for [`check_boot_only`].
#[derive(Debug, Clone)]
pub struct BootOnlyFeature {
    pub id: String,
    pub mode: FeatureMode,
    /// `replaces_modules`, as written.
    pub replaces: Vec<String>,
    /// The modules it builds in module form, normalized.
    pub builds: Vec<String>,
}

impl BootOnlyFeature {
    pub fn of(planned: &[PlannedFeature]) -> Vec<Self> {
        planned
            .iter()
            .map(|feature| BootOnlyFeature {
                id: feature.spec.name.clone(),
                mode: feature.mode,
                replaces: feature.spec.replaces_modules.clone(),
                builds: match feature.mode {
                    FeatureMode::Module => built_modules(&feature.spec),
                    FeatureMode::Builtin => Vec::new(),
                },
            })
            .collect()
    }
}

/// The stock modules the boot-only check reads: the modules of a module
/// set's vendor_boot and vendor_dlkm, normalized.
#[derive(Debug, Clone)]
pub struct StockModules<'a> {
    pub name: &'a str,
    /// The KMI branch of the stock kernel, when the module set records it.
    pub kmi_branch: Option<&'a str>,
    pub modules: BTreeSet<String>,
}

impl<'a> StockModules<'a> {
    pub fn of(name: &'a str, meta: &'a crate::device::moduleset::ModuleSetMeta) -> Self {
        use crate::device::moduleset::Partition;
        let modules = [Partition::VendorBoot, Partition::VendorDlkm]
            .iter()
            .filter_map(|partition| meta.partitions.get(partition.as_str()))
            .flat_map(|partition| partition.module_sha256.keys())
            .filter(|file| file.ends_with(modules::MODULE_SUFFIX))
            .map(|file| modules::module_name(file))
            .collect();
        StockModules {
            name,
            kmi_branch: meta
                .kmi
                .as_deref()
                .map(|kmi| kmi.split(':').next().unwrap_or(kmi)),
            modules,
        }
    }
}

/// `E-BOOT-BLOCKLIST`: with `delivery = "boot-only"` (nothing is checked
/// for `full`) only the boot image is
/// replaced, so every stock module of vendor_boot and vendor_dlkm stays on
/// the phone and loads unless the build expects it not to load (a plugin
/// reports it in `expect.modules_not_loaded`). Each module a selected
/// feature replaces must therefore be among those names, or be built by
/// the feature itself in module form under the same name (names compared
/// with [`normalize`]). Such a name cannot be kept from loading (that
/// would keep the feature's own module out), and the kernel loads one module of a name only: a second
/// load returns -EEXIST. When the stock kernel is on another KMI branch
/// than the build, its module fails the version and CRC checks and cannot
/// load, so nothing is reported; on the same branch the stock module may
/// load first, which only the phone shows (`N-UNCHECKED`). `file` is the
/// board file the problems are reported for; `stock` is the snapshot, or
/// why there is none.
pub fn check_boot_only(
    delivery: Delivery,
    file: &str,
    branch: &str,
    features: &[BootOnlyFeature],
    not_loaded: &ModulesNotLoaded,
    stock: Result<&StockModules<'_>, &str>,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    if delivery != Delivery::BootOnly {
        return problems;
    }
    for feature in features {
        let mut unchecked = Vec::new();
        for replaced in &feature.replaces {
            let name = normalize(replaced);
            if not_loaded.names.contains(&name) {
                continue;
            }
            if feature.mode == FeatureMode::Module && feature.builds.contains(&name) {
                if let Ok(stock) = stock
                    && stock.kmi_branch == Some(branch)
                    && stock.modules.contains(&name)
                {
                    problems.push(Problem::new(
                            codes::N_UNCHECKED,
                            Some(&feature.id),
                            file,
                            format!(
                                "{}: boot-only: stock module {replaced} of module set {} is on {branch} like this build, and the feature builds a module of the same name, which cannot be kept from loading by name; the kernel loads one module of a name (a second load returns -EEXIST) and the stock one may load first: check on the phone which one is loaded",
                                feature.id, stock.name
                            ),
                        ));
                }
                continue;
            }
            match stock {
                Ok(stock) if stock.modules.contains(&name) => problems.push(Problem::new(
                    codes::E_BOOT_BLOCKLIST,
                    Some(&feature.id),
                    file,
                    format!(
                        "{} replaces stock module {replaced}, which module set {} has in vendor_boot or vendor_dlkm; with delivery = \"boot-only\" the stock module stays on the phone and loads: add {name} to the modules a plugin reports as not loaded",
                        feature.id, stock.name
                    ),
                )),
                Ok(_) => {}
                Err(_) => unchecked.push(replaced.as_str()),
            }
        }
        if let (false, Err(why)) = (unchecked.is_empty(), stock) {
            problems.push(Problem::new(
                codes::N_UNCHECKED,
                Some(&feature.id),
                file,
                format!(
                    "{}: boot-only check of the modules not loaded ({}) not checked: {why}",
                    feature.id,
                    unchecked.join(", ")
                ),
            ));
        }
    }
    problems
}

/// The modules a feature builds in module form: its objects (core/info
/// builds lunar_info.ko).
pub(crate) fn built_modules(spec: &crate::build::feature::FeatureSpec) -> Vec<String> {
    spec.v2.build.object_names().map(normalize).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::feature::tests::manifest_spec;
    use lunar_plugin_api::{HookExpect, NotLoaded};

    fn planned(name: &str, mode: FeatureMode, object: &str) -> PlannedFeature {
        let spec = manifest_spec(
            name,
            "[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n",
            "[enable]\ntype = \"tristate\"\n",
            &format!(
                "object = [{{ name = {object:?}, sources = [\"main.c\"], when = \"enable\" }}]\n"
            ),
        );
        PlannedFeature {
            spec,
            mode,
            layer_config: false,
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    pub(crate) fn output(plugin: &str, names: &[(&str, &str)], log: Option<&str>) -> HookOutput {
        HookOutput {
            plugin: plugin.to_string(),
            from: "vendor:lunar".to_string(),
            vendor: Some("lunar".to_string()),
            file: format!("plugins/{plugin}/plugin.toml"),
            stage: lunar_plugin_api::Stage::Configure,
            select: Vec::new(),
            options: BTreeMap::new(),
            expect: Some(HookExpect {
                modules_not_loaded: names
                    .iter()
                    .map(|(name, origin)| NotLoaded {
                        name: name.to_string(),
                        origin: origin.to_string(),
                    })
                    .collect(),
                not_loaded_log: log.map(str::to_string),
            }),
            record: None,
            warnings: Vec::new(),
        }
    }

    fn names(block: &[&str]) -> ModulesNotLoaded {
        ModulesNotLoaded {
            names: strings(block),
            ..ModulesNotLoaded::default()
        }
    }

    #[test]
    fn the_answers_of_every_plugin_are_merged_normalized_and_sorted() {
        assert!(ModulesNotLoaded::of(&[]).is_empty());
        let merged = ModulesNotLoaded::of(&[
            output(
                "b-plugin",
                &[("rdbg", "profile"), ("qcom-cpufreq-hw", "feature:sched/x")],
                Some("lunar: module {name} is blocked"),
            ),
            output("a-plugin", &[("rdbg", "list:debug")], None),
            output("c-plugin", &[], Some("lunar: module {name} is blocked")),
        ]);
        assert_eq!(merged.names, ["qcom_cpufreq_hw", "rdbg"]);
        assert_eq!(
            merged.sources["rdbg"],
            ["list:debug (plugin a-plugin)", "profile (plugin b-plugin)"]
        );
        // Each name has the lines of the plugins that expect it only.
        assert_eq!(
            merged.logs,
            BTreeMap::from([
                (
                    "qcom_cpufreq_hw".to_string(),
                    strings(&["lunar: module {name} is blocked"])
                ),
                (
                    "rdbg".to_string(),
                    strings(&["lunar: module {name} is blocked"])
                ),
            ])
        );
        assert_eq!(
            logs_of(&merged.logs, "qcom-cpufreq-hw"),
            ["lunar: module {name} is blocked"]
        );
        assert!(logs_of(&merged.logs, "other").is_empty());
        assert_eq!(
            merged.describe(),
            [
                "qcom_cpufreq_hw (feature:sched/x (plugin b-plugin))",
                "rdbg (list:debug (plugin a-plugin), profile (plugin b-plugin))"
            ]
        );
    }

    #[test]
    fn a_plugins_log_line_says_nothing_about_the_names_of_another() {
        use crate::qemu::modules::{Conclusion, RawResult, classify};
        // Plugin a expects a_mod not to load and has no log line; plugin b
        // expects b_mod with its own line, which the kernel also prints
        // for a_mod.
        let merged = ModulesNotLoaded::of(&[
            output("a", &[("a-mod", "profile")], None),
            output("b", &[("b_mod", "profile")], Some("gone: {name} stays out")),
        ]);
        assert!(logs_of(&merged.logs, "a_mod").is_empty());
        let raw = |name: &str| RawResult {
            rc: Some(0),
            insmod_message: None,
            lines: vec![format!("[    1.0] gone: {name} stays out")],
        };
        let outcome =
            |name: &str| classify(name, &raw(name), logs_of(&merged.logs, name)).conclusion;
        assert_eq!(outcome("a_mod"), Conclusion::Loaded);
        assert_eq!(outcome("b_mod"), Conclusion::Blocked);
        // The boot log keeps the line of b_mod only.
        let observed = crate::qemu::parse_log_with(
            "[    1.0] gone: a_mod stays out\n[    1.1] gone: b_mod stays out\n",
            &merged.logs,
        );
        assert_eq!(
            observed.module_messages,
            ["[    1.1] gone: b_mod stays out"]
        );
    }

    #[test]
    fn a_name_not_loaded_cannot_be_a_module_a_selected_feature_builds() {
        let not_loaded = ModulesNotLoaded::of(&[output("p", &[("lunar-info", "profile")], None)]);
        let module = [planned("core/info", FeatureMode::Module, "lunar_info")];
        let err = not_loaded.check_built(&module).unwrap_err().to_string();
        assert!(
            err.contains("lunar_info (profile (plugin p))") && err.contains("feature core/info"),
            "{err}"
        );
        let builtin = [planned("core/info", FeatureMode::Builtin, "lunar_info")];
        assert!(not_loaded.check_built(&builtin).is_ok());
        assert!(ModulesNotLoaded::default().check_built(&module).is_ok());
    }

    #[test]
    fn built_module_files_are_checked_after_the_build() {
        let not_loaded = names(&["lunar_info"]);
        assert!(not_loaded.check_modules(&strings(&["other.ko"])).is_ok());
        let err = not_loaded
            .check_modules(&strings(&["lunar_info.ko"]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("produces it as lunar_info.ko"), "{err}");
    }

    fn boot_only(
        id: &str,
        mode: FeatureMode,
        replaces: &[&str],
        builds: &[&str],
    ) -> BootOnlyFeature {
        BootOnlyFeature {
            id: id.to_string(),
            mode,
            replaces: strings(replaces),
            builds: builds.iter().map(|b| normalize(b)).collect(),
        }
    }

    fn stock<'a>(kmi: &'a str, modules: &[&str]) -> StockModules<'a> {
        StockModules {
            name: "d-1.0",
            kmi_branch: Some(kmi),
            modules: modules.iter().map(|m| normalize(m)).collect(),
        }
    }

    fn boot_only_problems(
        features: &[BootOnlyFeature],
        block: &[&str],
        stock: Result<&StockModules<'_>, &str>,
    ) -> Vec<String> {
        let not_loaded = names(block);
        check_boot_only(
            Delivery::BootOnly,
            "boards/device/d/stock/1.0.toml",
            "android17-6.18",
            features,
            &not_loaded,
            stock,
        )
        .iter()
        .map(ToString::to_string)
        .collect()
    }

    const STOCK: [&str; 4] = ["walt", "cpq", "old-gpio", "same"];

    #[test]
    fn boot_only_passes_replaced_modules_that_do_not_load() {
        let on_6_18 = stock("android17-6.18", &STOCK);
        let walt = [boot_only("w", FeatureMode::Builtin, &["walt"], &[])];
        assert!(boot_only_problems(&walt, &["walt"], Ok(&on_6_18)).is_empty());
        let renamed = [boot_only(
            "g",
            FeatureMode::Module,
            &["old-gpio"],
            &["new_gpio"],
        )];
        assert!(boot_only_problems(&renamed, &["old_gpio"], Ok(&on_6_18)).is_empty());
        // A name the stock set does not have: nothing to block.
        let absent = [boot_only("a", FeatureMode::Module, &["gone"], &["other"])];
        assert!(boot_only_problems(&absent, &[], Ok(&on_6_18)).is_empty());
    }

    #[test]
    fn boot_only_warns_of_a_stock_module_replaced_under_another_name() {
        let renamed = [boot_only(
            "g",
            FeatureMode::Module,
            &["old-gpio"],
            &["new_gpio"],
        )];
        assert_eq!(
            boot_only_problems(&renamed, &[], Ok(&stock("android14-6.1", &STOCK))),
            [
                "E-BOOT-BLOCKLIST error boards/device/d/stock/1.0.toml g replaces stock module old-gpio, which module set d-1.0 has in vendor_boot or vendor_dlkm; with delivery = \"boot-only\" the stock module stays on the phone and loads: add old_gpio to the modules a plugin reports as not loaded"
            ]
        );
    }

    #[test]
    fn boot_only_passes_a_module_of_the_same_name_with_a_note_on_the_same_branch() {
        let same = [boot_only(
            "s",
            FeatureMode::Module,
            &["cpq", "same"],
            &["cpq", "same"],
        )];
        assert!(boot_only_problems(&same, &[], Ok(&stock("android14-6.1", &STOCK))).is_empty());
        let notes = boot_only_problems(&same, &[], Ok(&stock("android17-6.18", &STOCK)));
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            notes[0],
            "N-UNCHECKED note boards/device/d/stock/1.0.toml s: boot-only: stock module cpq of module set d-1.0 is on android17-6.18 like this build, and the feature builds a module of the same name, which cannot be kept from loading by name; the kernel loads one module of a name (a second load returns -EEXIST) and the stock one may load first: check on the phone which one is loaded"
        );
    }

    #[test]
    fn boot_only_without_a_snapshot_leaves_only_unblocked_names_unchecked() {
        let features = [
            boot_only("w", FeatureMode::Builtin, &["walt"], &[]),
            boot_only("g", FeatureMode::Module, &["old-gpio"], &["new_gpio"]),
        ];
        assert_eq!(
            boot_only_problems(
                &features,
                &["walt"],
                Err("module set d-1.0 is not installed")
            ),
            [
                "N-UNCHECKED note boards/device/d/stock/1.0.toml g: boot-only check of the modules not loaded (old-gpio) not checked: module set d-1.0 is not installed"
            ]
        );
    }

    #[test]
    fn full_delivery_is_not_checked() {
        let renamed = [boot_only(
            "g",
            FeatureMode::Module,
            &["old-gpio"],
            &["new_gpio"],
        )];
        assert!(
            check_boot_only(
                Delivery::Full,
                "f",
                "android17-6.18",
                &renamed,
                &ModulesNotLoaded::default(),
                Ok(&stock("android14-6.1", &STOCK)),
            )
            .is_empty()
        );
    }

    #[test]
    fn stock_modules_are_read_from_vendor_boot_and_vendor_dlkm() {
        let meta = crate::device::moduleset::ModuleSetMeta::from_toml(
            "name = \"d-1.0\"\nflavor = \"gki\"\nextracted_at = \"x\"\ntool_version = \"0\"\nkmi = \"android14-6.1:11\"\nsources = []\n[partitions]\nvendor_boot = { modules = 1, load_lines = 1, module_sha256 = { \"gpio-a.ko\" = \"0\", \"modules.load\" = \"0\" }, list_sha256 = {} }\nvendor_dlkm = { modules = 1, load_lines = 1, module_sha256 = { \"b.ko\" = \"0\" }, list_sha256 = {} }\nsystem_dlkm = { modules = 1, load_lines = 1, module_sha256 = { \"gki.ko\" = \"0\" }, list_sha256 = {} }\n",
        )
        .unwrap();
        let stock = StockModules::of("d-1.0", &meta);
        assert_eq!(stock.kmi_branch, Some("android14-6.1"));
        assert_eq!(
            stock.modules,
            BTreeSet::from(["b".to_string(), "gpio_a".to_string()])
        );
    }

    #[test]
    fn the_aurora_6_18_features_pass_the_boot_only_check_against_the_stock_6_1_set() {
        // The features of aurora-android17-6.18 that replace stock modules
        // (vendor 07b990a: replaces_modules, then the build.toml objects),
        // and the stock module set aurora-OS3.0.305.0.WNACNXM (kmi
        // android14-6.1:11), which has every one of these names in
        // vendor_boot or vendor_dlkm. The data is copied from vendor 07b990a,
        // not read from the vendor repository, so this test stays green when
        // the vendor data changes; the plan comparison of the real profile
        // (no E-BOOT-BLOCKLIST with the module set installed) covers that.
        let module = |id: &str, replaces: &[&str], builds: &[&str]| {
            boot_only(id, FeatureMode::Module, replaces, builds)
        };
        let features = [
            boot_only("sched/walt", FeatureMode::Builtin, &["sched_walt"], &[]),
            module("oems/xiaomi/block/cpq_two_group", &["cpq"], &["cpq"]),
            module(
                "oems/xiaomi/block/io_stats",
                &["io_monitor"],
                &["io_monitor"],
            ),
            module(
                "oems/xiaomi/ipc/binder_prio",
                &["binder_prio"],
                &["binder_prio"],
            ),
            module(
                "oems/xiaomi/sched/mpam",
                &["mpam_arch", "mpam_policy"],
                &["mpam_arch", "mpam_policy"],
            ),
            module(
                "oems/xiaomi/sched/proc_exit",
                &["proc_exit"],
                &["proc_exit"],
            ),
            module(
                "oems/xiaomi/hw/jingshang",
                &["gpio-jingshang"],
                &["gpio_jingshang"],
            ),
            module("oems/xiaomi/hw/mi_t1", &["gpio-mi-t1"], &["gpio_mi_t1"]),
            module("oems/xiaomi/hw/stmvl53l5", &["stmvl53l5"], &["stmvl53l5"]),
            module(
                "oems/xiaomi/power/millet",
                &[
                    "millet_core",
                    "millet_binder",
                    "millet_hs",
                    "millet_oem_cgroup",
                    "millet_pkg",
                    "millet_sig",
                    "binder_gki",
                ],
                &[
                    "millet_core",
                    "binder_gki",
                    "millet_pkg",
                    "millet_binder",
                    "millet_hs",
                    "millet_sig",
                    "millet_oem_cgroup",
                ],
            ),
            module(
                "oems/xiaomi/mm/kshrink_slabd",
                &["kshrink_slabd"],
                &["kshrink_slabd"],
            ),
            module("oems/xiaomi/mm/lb", &["lb"], &["lb"]),
            module(
                "oems/xiaomi/net/miicmpfilter",
                &["miicmpfilter"],
                &["miicmpfilter"],
            ),
            module("oems/xiaomi/net/minet", &["minet"], &["minet"]),
            module("oems/xiaomi/net/miwill", &["miwill"], &["miwill"]),
            module("oems/xiaomi/net/sla", &["sla"], &["sla"]),
        ];
        let names: Vec<&str> = features
            .iter()
            .flat_map(|f| f.replaces.iter().map(String::as_str))
            .collect();
        assert_eq!(names.len(), 23);
        let set = stock("android14-6.1", &names);
        let problems = boot_only_problems(&features, &["sched_walt"], Ok(&set));
        assert!(problems.is_empty(), "{problems:#?}");
    }

    #[test]
    fn json_round_trips_and_tolerates_missing_fields() {
        let not_loaded =
            ModulesNotLoaded::of(&[output("p", &[("a", "profile")], Some("blocked {name}"))]);
        let text = serde_json::to_string(&not_loaded).unwrap();
        assert_eq!(
            text,
            r#"{"names":["a"],"sources":{"a":["profile (plugin p)"]},"logs":{"a":["blocked {name}"]}}"#
        );
        assert_eq!(
            serde_json::from_str::<ModulesNotLoaded>(&text).unwrap(),
            not_loaded
        );
        assert!(
            serde_json::from_str::<ModulesNotLoaded>("{}")
                .unwrap()
                .is_empty()
        );
    }
}
